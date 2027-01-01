use std::cell::RefCell;
use std::mem::size_of;
use std::ptr::null_mut;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use rustpin_core::{CapturedFrame, MonitorInfo, PhysicalPoint, PhysicalRect};
use rustpin_platform::{
    collect_window_elements, read_clipboard_content, write_text_to_clipboard, ClipboardContent,
    SnapWindow,
};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::UpdateWindow;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EndPaint,
    GetDC, GetUpdateRect, InvalidateRect, ReleaseDC, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::Ime::{
    ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, ImmSetCandidateWindow,
    ImmSetCompositionWindow, CANDIDATEFORM, CFS_CANDIDATEPOS, CFS_POINT, COMPOSITIONFORM,
    GCS_COMPSTR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, RegisterHotKey, ReleaseCapture, SetCapture, SetFocus, UnregisterHotKey,
    HOT_KEY_MODIFIERS, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F2, VK_HOME,
    VK_LEFT, VK_NEXT, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_PRIOR, VK_RETURN, VK_RIGHT,
    VK_SHIFT, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetWindowLongPtrW, KillTimer,
    LoadCursorW, PostMessageW, RegisterClassW, SetCursor, SetCursorPos, SetForegroundWindow,
    SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, UpdateLayeredWindow, CS_DBLCLKS,
    GWLP_USERDATA, HWND_TOPMOST, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_IBEAM, IDC_SIZEALL,
    IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SW_HIDE, SW_SHOW, SW_SHOWNA, ULW_ALPHA, WM_CHAR, WM_ERASEBKGND, WM_HOTKEY, WM_IME_COMPOSITION,
    WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCDESTROY, WM_PAINT, WM_RBUTTONUP,
    WM_SETCURSOR, WM_TIMER, WM_USER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use crate::canvas::ToolKind;
use crate::color_picker::PickerHit;
use crate::config::AnnotationPrefs;

use crate::motion::{SnipAnimator, ToolbarAnimator, ToolbarMotionFrame};
use crate::render::{
    compose_snip_bar_into_dib, render_monitor_incremental, GlassCache, MonitorCache,
    MonitorRenderState, RenderVisuals, SnipBarCache,
};
use crate::session::compute_system_snip_visual_layout;
use crate::session::{
    ArrowHit, CaptureOutcome, CaptureSession, DragMode, HitTarget, PolylineHit, ResizeHandle,
    ShapeHit, SizeEditorClickResult, StyleAction, StylePopover, StyleWidget, SystemSnipAction,
    ToolbarAction, ToolbarMenu,
};
use crate::size_editor::SizeEditorHit;
use crate::text::FontSet;
use crate::theme::ToolbarTheme;

pub const WM_CAPTURE_DONE: u32 = WM_USER + 201;
const WM_SNAP_READY: u32 = WM_USER + 202;
const WM_QR_READY: u32 = WM_USER + 207;
const HOTKEY_ESC_OVERLAY: i32 = 0x5100;
const TIMER_UI_ANIM: usize = 77;
const WM_APP_FRAME: u32 = WM_USER + 210;
const FRAME_SLEEP_MIN_MS: u64 = 14;

const OVERLAY_CLASS: PCWSTR = w!("RustPin.OverlayWindow");
static REGISTER_CLASS: Once = Once::new();

struct BackBuffer {
    mem_dc: HDC,
    bitmap: HBITMAP,
    prev: HGDIOBJ,
    bits: *mut u8,
    byte_len: usize,
    width: i32,
    height: i32,
}

impl BackBuffer {
    fn new(width: i32, height: i32) -> Result<Self, windows::core::Error> {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        unsafe {
            let mem_dc = CreateCompatibleDC(HDC::default());
            if mem_dc.is_invalid() {
                return Err(windows::core::Error::from_win32());
            }
            let mut bits = null_mut();
            let bitmap = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let prev = SelectObject(mem_dc, bitmap);
            Ok(Self {
                mem_dc,
                bitmap,
                prev,
                bits: bits as *mut u8,
                byte_len: (width as usize) * (height as usize) * 4,
                width,
                height,
            })
        }
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.byte_len) }
    }
}

impl Drop for BackBuffer {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.prev);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

type PendingQrResult = Arc<Mutex<Option<(u64, Vec<rustpin_ocr::QrDetection>)>>>;

struct ShutterRun {
    start: Instant,
    frame: CapturedFrame,
    work_area: PhysicalRect,
}

struct SharedState {
    controller: HWND,
    session: CaptureSession,
    pin_viewport: Option<PinViewport>,
    windows: Vec<HWND>,
    self_invalidated: Vec<bool>,
    force_full_blit: Vec<bool>,
    render_epoch: u64,
    outcome: Option<CaptureOutcome>,
    snap_cancel: Arc<AtomicBool>,
    pending_elements: Arc<Mutex<Option<Vec<Vec<PhysicalRect>>>>>,
    qr_epoch: u64,
    pending_qr: PendingQrResult,
    shutter: Option<ShutterRun>,
    animator: ToolbarAnimator,
    snip_animator: Option<SnipAnimator>,
    snip_scale: f32,
    pressed_snip: Option<SystemSnipAction>,
    time_period_active: bool,
    glass_effect: bool,
    anim_timer_running: bool,
    frame_driver: Option<FrameDriver>,
    dwm_frame_unavailable: bool,
    last_anim_rect: Option<PhysicalRect>,
    snip_bar_hwnd: Option<HWND>,
}

struct FrameDriver {
    stop: Arc<AtomicBool>,
    pending: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<()>,
}

static DWM_BLOCK_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DWM_BLOCK_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn dwm_flush_avg_ms() -> f64 {
    let n = DWM_BLOCK_N.load(Ordering::Relaxed);
    if n == 0 {
        0.0
    } else {
        DWM_BLOCK_US.load(Ordering::Relaxed) as f64 / n as f64 / 1000.0
    }
}

fn frame_driver_loop(
    hwnd_raw: isize,
    stop: &AtomicBool,
    pending: &AtomicBool,
    failed: &AtomicBool,
) {
    while !stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        let td = Instant::now();
        let flush_res = unsafe { DwmFlush() };
        DWM_BLOCK_US.fetch_add(td.elapsed().as_micros() as u64, Ordering::Relaxed);
        DWM_BLOCK_N.fetch_add(1, Ordering::Relaxed);
        if flush_res.is_err() {
            DWM_FAIL_COUNT.fetch_add(1, Ordering::Relaxed);
            failed.store(true, Ordering::Relaxed);
            unsafe {
                let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_FRAME, WPARAM(0), LPARAM(0));
            }
            break;
        }
        if !stop.load(Ordering::Relaxed)
            && !pending.swap(true, Ordering::Relaxed)
            && unsafe { PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_FRAME, WPARAM(0), LPARAM(0)) }
                .is_err()
        {
            pending.store(false, Ordering::Relaxed);
            break;
        }
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        if elapsed_ms < 4 {
            std::thread::sleep(Duration::from_millis(FRAME_SLEEP_MIN_MS - elapsed_ms));
        }
    }
}

pub struct PinViewport {
    frame: CapturedFrame,
    screen_rect: PhysicalRect,
}

impl PinViewport {
    pub fn new(mut frame: CapturedFrame, monitor: &MonitorInfo) -> Self {
        let mb = monitor.bounds;
        let scale = monitor.scale_factor().clamp(1.0, 3.0);
        let side = ((16.0 * scale).round() as u32).min(mb.width / 8);
        let top = ((34.0 * scale).round() as u32).min(mb.height / 8);
        let bottom = ((124.0 * scale).round() as u32).min(mb.height / 3);
        let available_w = mb.width - side * 2;
        let available_h = mb.height - top - bottom;
        let width = frame.width().min(available_w);
        let height = frame.height().min(available_h);
        let x = mb.x + (side + (available_w - width) / 2) as i32;
        let y = mb.y + (top + (available_h - height) / 2) as i32;
        frame.bounds.x = x;
        frame.bounds.y = y;
        Self {
            frame,
            screen_rect: PhysicalRect::new(x, y, width, height),
        }
    }

    fn copy_visible_pixels(&self, snapshot: &mut CapturedFrame, visible: PhysicalRect) {
        let source_x = (visible.x - self.frame.bounds.x) as usize * 4;
        let source_y = (visible.y - self.frame.bounds.y) as usize;
        let dest_x = (visible.x - snapshot.bounds.x) as usize * 4;
        let dest_y = (visible.y - snapshot.bounds.y) as usize;
        let source_stride = self.frame.width() as usize * 4;
        let dest_stride = snapshot.width() as usize * 4;
        let row_bytes = visible.width as usize * 4;
        for row in 0..visible.height as usize {
            let src = (source_y + row) * source_stride + source_x;
            let dst = (dest_y + row) * dest_stride + dest_x;
            snapshot.bgra[dst..dst + row_bytes]
                .copy_from_slice(&self.frame.bgra[src..src + row_bytes]);
        }
    }
}

impl SharedState {
    fn finish(&mut self, outcome: CaptureOutcome) {
        if self.outcome.is_none() {
            self.outcome = Some(outcome);
            unsafe {
                let _ = PostMessageW(self.controller, WM_CAPTURE_DONE, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn invalidate_all(&mut self) {
        // 仅标记脏区异步重绘，避免高频鼠标移动期间同步触发 WM_PAINT 造成 RefCell 重入与多余渲染；
        // 同一帧合并多次事件时跳过重复 InvalidateRect，并在外部系统暴露脏区时回退全量 BitBlt。
        self.render_epoch = self.render_epoch.wrapping_add(1);
        for (i, &hwnd) in self.windows.iter().enumerate() {
            if !self.self_invalidated[i] {
                unsafe {
                    let mut existing = RECT::default();
                    if GetUpdateRect(hwnd, Some(&mut existing), false).as_bool() {
                        self.force_full_blit[i] = true;
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                }
                self.self_invalidated[i] = true;
            }
        }
    }

    fn bar_origin(&self) -> Option<(i32, i32)> {
        bar_origin_of(&self.session)
    }

    fn ensure_anim_timer(&mut self, hwnd: HWND) {
        let hwnd = self
            .snip_bar_hwnd
            .filter(|_| self.snip_animator.is_some() && self.shutter.is_none())
            .unwrap_or(hwnd);
        if !self.anim_timer_running && unsafe { SetTimer(hwnd, TIMER_UI_ANIM, 8, None) } != 0 {
            self.anim_timer_running = true;
            if !self.time_period_active {
                unsafe { timeBeginPeriod(1) };
                self.time_period_active = true;
            }
        }
    }

    fn ensure_anim_driver(&mut self, hwnd: HWND) {
        let hwnd = self
            .snip_bar_hwnd
            .filter(|_| self.snip_animator.is_some() && self.shutter.is_none())
            .unwrap_or(hwnd);
        if self
            .frame_driver
            .as_ref()
            .is_some_and(|d| d.handle.is_finished())
        {
            if let Some(d) = self.frame_driver.take() {
                let _ = d.handle.join();
                if d.failed.load(Ordering::Relaxed) {
                    self.dwm_frame_unavailable = true;
                }
            }
        }
        if self.dwm_frame_unavailable {
            TIMER_FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
            self.ensure_anim_timer(hwnd);
            return;
        }
        if self.anim_timer_running {
            unsafe {
                let _ = KillTimer(hwnd, TIMER_UI_ANIM);
            }
            self.anim_timer_running = false;
        }
        if self.frame_driver.is_some() {
            return;
        }
        if !self.time_period_active {
            unsafe { timeBeginPeriod(1) };
            self.time_period_active = true;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let pending = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let (s2, p2, f2) = (Arc::clone(&stop), Arc::clone(&pending), Arc::clone(&failed));
        let hwnd_raw = hwnd.0 as isize;
        let handle = std::thread::spawn(move || frame_driver_loop(hwnd_raw, &s2, &p2, &f2));
        self.frame_driver = Some(FrameDriver {
            stop,
            pending,
            failed,
            handle,
        });
    }

    fn stop_anim_driver(&mut self) {
        if let Some(d) = self.frame_driver.take() {
            d.stop.store(true, Ordering::Relaxed);
        }
        self.last_anim_rect = None;
        let hwnds = self.windows.clone();
        self.stop_anim_timer(hwnds.first().copied().unwrap_or(self.controller));
        for h in hwnds {
            unsafe {
                let _ = KillTimer(h, TIMER_UI_ANIM);
            }
        }
        self.anim_timer_running = false;
    }

    /// 非快门动画推进：仅失效上一帧与当前帧外包框并集，返回是否需要立即 UpdateWindow。
    fn tick_toolbar_anim(&mut self, hwnd: HWND) -> (bool, Vec<HWND>) {
        let (visuals, running) = self.current_visuals();
        if running {
            self.invalidate_anim_frame(visuals.motion, visuals.snip);
        } else {
            self.stop_anim_driver();
            if self.dwm_frame_unavailable {
                self.stop_anim_timer(hwnd);
            }
            self.invalidate_all();
        }
        (true, self.windows.clone())
    }

    fn stop_anim_timer(&mut self, hwnd: HWND) {
        if self.anim_timer_running {
            unsafe {
                let _ = KillTimer(hwnd, TIMER_UI_ANIM);
                if let Some(bh) = self.snip_bar_hwnd {
                    if bh.0 != hwnd.0 {
                        let _ = KillTimer(bh, TIMER_UI_ANIM);
                    }
                }
            }
            self.anim_timer_running = false;
        }
        if self.time_period_active {
            unsafe { timeEndPeriod(1) };
            self.time_period_active = false;
        }
    }

    fn current_visuals(&mut self) -> (RenderVisuals, bool) {
        if let Some(sh) = &self.shutter {
            let alpha = (crate::motion::shutter_alpha_at(sh.start.elapsed().as_secs_f64()) * 255.0)
                .round() as u8;
            return (
                RenderVisuals {
                    glass: self.glass_effect,
                    motion: None,
                    snip: None,
                    shutter_alpha: Some(alpha),
                    snip_bar_external: false,
                },
                true,
            );
        }
        if self.snip_animator.is_some() {
            if self.snip_bar_hwnd.is_some() {
                return (
                    RenderVisuals {
                        glass: self.glass_effect,
                        motion: None,
                        snip: None,
                        shutter_alpha: None,
                        snip_bar_external: true,
                    },
                    false,
                );
            }
            if let Some(bar) = self.session.system_snip_layout() {
                let theme = ToolbarTheme::for_scale(self.snip_scale);
                let cursor = self.session.cursor;
                let pressed = self.pressed_snip;
                if let Some(sn) = &mut self.snip_animator {
                    let (frame, running) = sn.sample_live(&bar, &theme, cursor, pressed);
                    return (
                        RenderVisuals {
                            glass: self.glass_effect,
                            motion: None,
                            snip: Some(frame),
                            shutter_alpha: None,
                            snip_bar_external: false,
                        },
                        running,
                    );
                }
            }
            return (
                RenderVisuals {
                    glass: self.glass_effect,
                    motion: None,
                    snip: None,
                    shutter_alpha: None,
                    snip_bar_external: false,
                },
                false,
            );
        }
        let origin = self.bar_origin();
        let (motion, running) = self.animator.sample(origin);
        (
            RenderVisuals {
                glass: self.glass_effect,
                motion,
                snip: None,
                shutter_alpha: None,
                snip_bar_external: false,
            },
            running,
        )
    }

    /// 动画 tick 只标记工具栏簇（旧位置与新位置并集）为待重绘，不触发整屏 BitBlt。
    fn invalidate_anim_frame(
        &mut self,
        motion: Option<ToolbarMotionFrame>,
        snip: Option<crate::motion::SnipRenderFrame>,
    ) {
        self.render_epoch = self.render_epoch.wrapping_add(1);
        let (dx, dy) = motion.map(|m| (m.dx, m.dy)).unwrap_or((0, 0));
        for (i, &win_hwnd) in self.windows.iter().enumerate() {
            let mb = self.session.monitors[i].bounds;
            let mon_local = PhysicalRect::new(0, 0, mb.width, mb.height);
            let mut base: Vec<PhysicalRect> = Vec::new();
            let mut push_bar = |r: PhysicalRect| {
                if let Some(inter) = r.intersect(&mb) {
                    let local = PhysicalRect::new(
                        inter.x - mb.x,
                        inter.y - mb.y,
                        inter.width,
                        inter.height,
                    );
                    base.push(PhysicalRect::new(
                        local.x - 56,
                        local.y - 56,
                        local.width + 112,
                        local.height + 112,
                    ));
                }
            };
            if let Some(bar) = self.session.system_snip_layout() {
                push_bar(bar.rect);
                if let Some(f) = snip {
                    let scales: [f32; 9] =
                        std::array::from_fn(|i| f32::from(f.scales_milli[i]) / 1000.0);
                    let vis = compute_system_snip_visual_layout(
                        &bar,
                        &ToolbarTheme::for_scale(self.snip_scale),
                        &scales,
                        f.bar_dy,
                    );
                    push_bar(vis.rect);
                }
            } else if let Some(l) = self.session.toolbar_layout() {
                push_bar(l.bar_rect);
            }
            if let Some(prev) = self.last_anim_rect {
                push_bar(prev);
            }
            if let Some(l) = self.session.style_bar_layout() {
                push_bar(l.bar_rect);
            }
            let mut union: Option<PhysicalRect> = None;
            for r in base {
                for cand in [r, PhysicalRect::new(r.x + dx, r.y + dy, r.width, r.height)] {
                    if let Some(c) = cand.intersect(&mon_local) {
                        union = Some(match union {
                            Some(u) => u.union(&c),
                            None => c,
                        });
                    }
                }
            }
            if let Some(u) = union {
                let rc = RECT {
                    left: u.x,
                    top: u.y,
                    right: u.right(),
                    bottom: u.bottom(),
                };
                unsafe {
                    let _ = InvalidateRect(win_hwnd, Some(&rc), false);
                }
            }
        }
        self.last_anim_rect = self.session.system_snip_layout().map(|bar| {
            let r = if let Some(f) = snip {
                let scales: [f32; 9] =
                    std::array::from_fn(|i| f32::from(f.scales_milli[i]) / 1000.0);
                compute_system_snip_visual_layout(
                    &bar,
                    &ToolbarTheme::for_scale(self.snip_scale),
                    &scales,
                    f.bar_dy,
                )
                .rect
            } else {
                bar.rect
            };
            PhysicalRect::new(r.x - 48, r.y - 48, r.width + 96, r.height + 96)
        });
    }

    fn pin_view_offset(&self) -> PhysicalPoint {
        if let Some((viewport, visible)) = self.pin_viewport.as_ref().zip(self.session.selection) {
            PhysicalPoint::new(
                visible.x - viewport.screen_rect.x,
                visible.y - viewport.screen_rect.y,
            )
        } else {
            PhysicalPoint::default()
        }
    }

    fn scroll_pin_view(&mut self, dx: i32, dy: i32) {
        if self.session.drag != DragMode::Idle || self.session.color_picker.is_some() {
            return;
        }
        let Some((viewport, visible)) = self.pin_viewport.as_ref().zip(self.session.selection)
        else {
            return;
        };
        let target = PhysicalRect::new(
            visible.x.saturating_add(dx),
            visible.y.saturating_add(dy),
            visible.width,
            visible.height,
        )
        .clamp_within(&viewport.frame.bounds);
        if visible == target {
            return;
        }

        // 保留画布坐标，只移动显示器的绘制原点和视口，标注在滚动前后始终指向同一原图像素。
        let (dx, dy) = (target.x - visible.x, target.y - visible.y);
        let session = &mut self.session;
        session.monitors[0].bounds = session.monitors[0].bounds.translated(dx, dy);
        session.snapshot.bounds = session.snapshot.bounds.translated(dx, dy);
        session.selection = Some(target);
        viewport.copy_visible_pixels(&mut session.snapshot, target);
        session.on_mouse_move(PhysicalPoint::new(
            session.cursor.x + dx,
            session.cursor.y + dy,
        ));
        self.invalidate_all();
    }

    /// 选区定型后异步裁剪选区像素并在后台线程扫描二维码，旧请求通过 `qr_epoch` 自动丢弃。
    fn schedule_qr_scan(&mut self) {
        self.qr_epoch = self.qr_epoch.wrapping_add(1);
        self.session.clear_qr();
        if self.session.quick_copy_mode || self.pin_viewport.is_some() || self.windows.is_empty() {
            return;
        }
        let Some(sel) = self.session.selection else {
            return;
        };
        if sel.width < 24 || sel.height < 24 {
            return;
        }
        let Some(cropped) = self.session.snapshot.crop_global(sel) else {
            return;
        };
        let epoch = self.qr_epoch;
        let pending = Arc::clone(&self.pending_qr);
        let cancel = Arc::clone(&self.snap_cancel);
        let notify_raw = self.windows[0].0 as isize;
        std::thread::spawn(move || {
            let results =
                rustpin_ocr::decode_qr_bgra(&cropped.bgra, cropped.width(), cropped.height());
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            if let Ok(mut guard) = pending.lock() {
                *guard = Some((epoch, results));
            }
            unsafe {
                let _ = PostMessageW(
                    HWND(notify_raw as *mut _),
                    WM_QR_READY,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
    }
}

struct WindowCtx {
    monitor_index: usize,
    shared: Rc<RefCell<SharedState>>,
    backbuffer: BackBuffer,
    cache: MonitorCache,
    fonts: FontSet,
    render_state: MonitorRenderState,
    last_monitor_bounds: PhysicalRect,
    last_rendered_epoch: u64,
    presented_once: bool,
    glass_cache: GlassCache,
}

struct OverlayInner {
    shared: Rc<RefCell<SharedState>>,
    // 使用定长堆切片确保各元素地址稳定，供 Win32 窗口的 GWLP_USERDATA 长期安全引用。
    ctxs: Box<[WindowCtx]>,
}

impl OverlayInner {
    fn destroy_windows(&mut self) {
        {
            let mut st = self.shared.borrow_mut();
            st.stop_anim_driver();
            if st.time_period_active {
                unsafe { timeEndPeriod(1) };
                st.time_period_active = false;
            }
        }
        let bar_hwnd = self.shared.borrow_mut().snip_bar_hwnd.take();
        if let Some(bh) = bar_hwnd {
            unsafe {
                let _ = DestroyWindow(bh);
            }
        }
        self.shared
            .borrow()
            .snap_cancel
            .store(true, Ordering::Relaxed);
        let hwnds = std::mem::take(&mut self.shared.borrow_mut().windows);
        for hwnd in hwnds {
            unsafe {
                let _ = KillTimer(hwnd, TIMER_UI_ANIM);
                let _ = UnregisterHotKey(hwnd, HOTKEY_ESC_OVERLAY);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                // 先立即隐藏再销毁，协助 Win10 DWM 尽快移除全屏蒙层，避免后续长截图首帧抓到残影。
                let _ = ShowWindow(hwnd, SW_HIDE);
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

/// 截图蒙层启动偏好与初始状态配置。
pub struct OverlayOptions {
    pub show_shortcut_guide: bool,
    pub default_window_snap: bool,
    pub quick_copy_mode: bool,
    pub system_snip_mode: bool,
    pub last_selection: Option<PhysicalRect>,
    pub initial_selection: Option<PhysicalRect>,
    pub annotation_prefs: AnnotationPrefs,
    pub pin_viewport: Option<PinViewport>,
    pub ui_animation: bool,
    pub glass_effect: bool,
    pub snip_lens_max: f32,
    pub snip_jelly_zeta: f32,
}

/// 为每块显示器独立创建物理像素 1:1 贴合的全屏无边框 Overlay，规避混合 DPI 跨屏模糊与错位。
fn bar_origin_of(session: &CaptureSession) -> Option<(i32, i32)> {
    session
        .system_snip_layout()
        .map(|b| (b.rect.x, b.rect.y))
        .or_else(|| {
            session
                .toolbar_layout()
                .map(|l| (l.bar_rect.x, l.bar_rect.y))
        })
}

pub struct ActiveOverlay {
    inner: Option<OverlayInner>,
}

impl ActiveOverlay {
    pub fn start(
        controller: HWND,
        monitors: Vec<MonitorInfo>,
        snapshot: CapturedFrame,
        snap_windows: Vec<SnapWindow>,
        options: OverlayOptions,
    ) -> Result<Self, windows::core::Error> {
        register_overlay_class();

        let mut cursor = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut cursor);
        }

        let uia_targets: Vec<(isize, PhysicalRect)> =
            snap_windows.iter().map(|w| (w.hwnd, w.bounds)).collect();
        let snap_cancel = Arc::new(AtomicBool::new(false));
        let pending_elements = Arc::new(Mutex::new(None));

        let mut session = CaptureSession::new(
            snapshot,
            monitors.clone(),
            snap_windows,
            PhysicalPoint::new(cursor.x, cursor.y),
        );
        session.apply_preferences(
            options.show_shortcut_guide,
            options.default_window_snap,
            options.last_selection,
        );
        session.quick_copy_mode = options.quick_copy_mode;
        if options.system_snip_mode {
            session.begin_system_snip();
            if let Some(bar) = session.system_snip_layout() {
                let tip_scale = monitors
                    .iter()
                    .find(|m| m.bounds.contains(session.cursor))
                    .map(|m| m.scale_factor().clamp(1.0, 3.0))
                    .unwrap_or(1.0);
                for (action, _) in bar.buttons {
                    let (label, keys) = action.tooltip_parts();
                    let _ = crate::floating_ui::measure_tooltip(label, keys, tip_scale);
                }
            }
        }
        session.apply_annotation_prefs(&options.annotation_prefs);
        if let Some(sel) = options.initial_selection {
            session.selection = Some(sel);
            session.hovered_snap = None;
        }
        if let Some(viewport) = &options.pin_viewport {
            session.pin_image_bounds = Some(viewport.frame.bounds);
            session.selection = Some(viewport.screen_rect);
            viewport.copy_visible_pixels(&mut session.snapshot, viewport.screen_rect);
        }

        let scale0 = monitors
            .first()
            .map(|m| m.scale_factor().clamp(1.0, 3.0))
            .unwrap_or(1.0);
        let anim_on = options.ui_animation && crate::motion::animations_enabled();
        let mut animator = ToolbarAnimator::new(anim_on, scale0);
        let mut snip_animator = if session.system_snip_layout().is_some() {
            let bar = session.system_snip_layout().unwrap();
            let scale = monitors
                .iter()
                .find(|m| m.bounds.contains(session.cursor))
                .map(|m| m.scale_factor().clamp(1.0, 3.0))
                .unwrap_or(1.0);
            Some(SnipAnimator::new(
                options.ui_animation && crate::motion::animations_enabled(),
                &bar,
                &ToolbarTheme::for_scale(scale),
                session.cursor,
                options.snip_lens_max,
                options.snip_jelly_zeta,
            ))
        } else {
            None
        };
        let snip_theme_scale = monitors
            .iter()
            .find(|m| {
                m.bounds
                    .contains(PhysicalPoint::new(session.cursor.x, session.cursor.y))
            })
            .map(|m| m.scale_factor().clamp(1.0, 3.0))
            .unwrap_or(1.0);
        let (init_snip, init_snip_running) =
            if let (Some(sn), Some(bar)) = (&mut snip_animator, session.system_snip_layout()) {
                let (f, r) = sn.sample_live(
                    &bar,
                    &ToolbarTheme::for_scale(snip_theme_scale),
                    session.cursor,
                    None,
                );
                (Some(f), r)
            } else {
                (None, false)
            };
        let (init_motion, init_running) = if snip_animator.is_some() {
            (None, false)
        } else {
            let (m, r) = animator.sample(bar_origin_of(&session));
            (m, r)
        };
        let glass_effect = options.glass_effect;

        let shared = Rc::new(RefCell::new(SharedState {
            controller,
            session,
            pin_viewport: options.pin_viewport,
            windows: Vec::with_capacity(monitors.len()),
            self_invalidated: vec![false; monitors.len()],
            force_full_blit: vec![false; monitors.len()],
            render_epoch: 0,
            outcome: None,
            snap_cancel: Arc::clone(&snap_cancel),
            pending_elements: Arc::clone(&pending_elements),
            qr_epoch: 0,
            pending_qr: Arc::new(Mutex::new(None)),
            shutter: None,
            animator,
            snip_animator,
            snip_scale: snip_theme_scale,
            pressed_snip: None,
            time_period_active: false,
            glass_effect,
            anim_timer_running: false,
            frame_driver: None,
            dwm_frame_unavailable: false,
            last_anim_rect: None,
            snip_bar_hwnd: None,
        }));

        let snip_external_init = shared.borrow().session.system_snip_layout().is_some();
        let mut ctx_vec = Vec::with_capacity(monitors.len());
        for (idx, monitor) in monitors.iter().enumerate() {
            let b = monitor.bounds;
            let mut backbuffer = BackBuffer::new(b.width as i32, b.height as i32)?;
            let cache = MonitorCache::build(&shared.borrow().session.snapshot, monitor);
            let fonts = FontSet::new(monitor.scale_factor().clamp(1.0, 3.0));
            let mut render_state = MonitorRenderState::default();
            let glass_cache = GlassCache::default();
            let output = render_monitor_incremental(
                &shared.borrow().session,
                monitor,
                &cache,
                backbuffer.pixels_mut(),
                &mut render_state,
                RenderVisuals {
                    glass: glass_effect,
                    motion: if snip_external_init {
                        None
                    } else {
                        init_motion
                    },
                    snip: if snip_external_init { None } else { init_snip },
                    shutter_alpha: None,
                    snip_bar_external: snip_external_init,
                },
                &glass_cache,
            );
            fonts.draw_runs(backbuffer.mem_dc, &output.texts);
            ctx_vec.push(WindowCtx {
                monitor_index: idx,
                shared: Rc::clone(&shared),
                backbuffer,
                cache,
                fonts,
                render_state,
                last_monitor_bounds: b,
                last_rendered_epoch: 0,
                presented_once: false,
                glass_cache,
            });
        }
        let mut ctxs = ctx_vec.into_boxed_slice();

        let hinstance = unsafe { GetModuleHandleW(None)? };
        let mut focus_hwnd = HWND::default();

        for (idx, monitor) in monitors.iter().enumerate() {
            let b = monitor.bounds;
            let ctx_ptr = &mut ctxs[idx] as *mut WindowCtx as isize;
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                    OVERLAY_CLASS,
                    w!("RustPin Overlay"),
                    WS_POPUP,
                    b.x,
                    b.y,
                    b.width as i32,
                    b.height as i32,
                    None,
                    None,
                    hinstance,
                    None,
                )?
            };

            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr);
                let _ = ShowWindow(hwnd, SW_SHOW);
            }

            if monitor
                .bounds
                .contains(PhysicalPoint::new(cursor.x, cursor.y))
                || focus_hwnd.0.is_null()
            {
                focus_hwnd = hwnd;
            }
            shared.borrow_mut().windows.push(hwnd);
        }

        if shared.borrow().session.system_snip_layout().is_some() {
            let (bar_rect, bscale) = {
                let st = shared.borrow();
                (st.session.system_snip_layout().unwrap().rect, st.snip_scale)
            };
            let s = bscale.clamp(1.0, 3.0);
            let theme = ToolbarTheme::for_scale(s);
            let bw = (bar_rect.width as f32 * 1.42 + 64.0 * s).round() as i32;
            let cx = bar_rect.x + bar_rect.width as i32 / 2;
            let wx = cx - bw / 2;
            let wy = bar_rect.y - (bar_rect.height as i32 + (28.0 * s).round() as i32);
            let wb =
                bar_rect.y + (theme.bar_h as f32 * 1.5).round() as i32 + (58.0 * s).round() as i32;
            let bounds = PhysicalRect::new(wx, wy, bw.max(64) as u32, (wb - wy).max(64) as u32);
            if let Ok(bctx) = BarWinCtx::new(Rc::clone(&shared), bounds, s) {
                let bctx_ptr = Box::into_raw(Box::new(bctx));
                register_snip_bar_class();
                let hinst = unsafe { GetModuleHandleW(None)? };
                let bhwnd = unsafe {
                    CreateWindowExW(
                        WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        SNIP_BAR_CLASS,
                        w!("RustPin Snip Bar"),
                        WS_POPUP,
                        bounds.x,
                        bounds.y,
                        bounds.width as i32,
                        bounds.height as i32,
                        None,
                        None,
                        hinst,
                        None,
                    )?
                };
                unsafe {
                    SetWindowLongPtrW(bhwnd, GWLP_USERDATA, bctx_ptr as isize);
                    let _ = SetWindowPos(
                        bhwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                    let _ = ShowWindow(bhwnd, SW_SHOWNA);
                }
                crate::floating_ui::exclude_window_from_capture(bhwnd);
                shared.borrow_mut().snip_bar_hwnd = Some(bhwnd);
                unsafe {
                    present_snip_bar_window(bhwnd, &mut *bctx_ptr);
                }
            }
        }

        if !focus_hwnd.0.is_null() {
            unsafe {
                let _ = RegisterHotKey(
                    focus_hwnd,
                    HOTKEY_ESC_OVERLAY,
                    HOT_KEY_MODIFIERS(0),
                    VK_ESCAPE.0 as u32,
                );
                let _ = SetForegroundWindow(focus_hwnd);
                let _ = SetFocus(focus_hwnd);
            }
            if let Some(bh) = shared.borrow().snip_bar_hwnd {
                raise_snip_bar_topmost(bh);
            }

            // 后台异步扫描可见窗口的 UIA 控件树，完成后通知主线程刷新最小单元吸附。
            let notify_raw = focus_hwnd.0 as isize;
            if !uia_targets.is_empty() {
                std::thread::spawn(move || {
                    let elements = collect_window_elements(&uia_targets, &snap_cancel);
                    if snap_cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    if let Ok(mut guard) = pending_elements.lock() {
                        *guard = Some(elements);
                    }
                    unsafe {
                        let _ = PostMessageW(
                            HWND(notify_raw as *mut _),
                            WM_SNAP_READY,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                });
            }
        }

        if (init_running || init_snip_running) && !focus_hwnd.0.is_null() {
            shared.borrow_mut().ensure_anim_driver(focus_hwnd);
        }

        if shared.borrow().session.selection.is_some() && shared.borrow().pin_viewport.is_none() {
            shared.borrow_mut().schedule_qr_scan();
        }

        Ok(Self {
            inner: Some(OverlayInner { shared, ctxs }),
        })
    }

    /// 确认复制当前选区（或当前悬停吸附区域 / 全屏）到剪贴板并结束蒙层。
    pub fn system_snip_bar_rect(&self) -> Option<PhysicalRect> {
        self.inner.as_ref().and_then(|i| {
            i.shared
                .borrow()
                .session
                .system_snip_layout()
                .map(|b| b.rect)
        })
    }

    pub fn confirm_copy(&self) -> bool {
        let Some(inner) = &self.inner else {
            return false;
        };
        let mut shared = inner.shared.borrow_mut();
        if let Some(outcome) = shared.session.confirm_copy() {
            shared.finish(outcome);
            true
        } else {
            false
        }
    }

    pub fn take_result(mut self) -> (CapturedFrame, Option<CaptureOutcome>, AnnotationPrefs) {
        let mut inner = self.inner.take().expect("active overlay already consumed");
        inner.destroy_windows();
        drop(inner.ctxs);
        let mut state = Rc::try_unwrap(inner.shared)
            .unwrap_or_else(|_| unreachable!("all overlay windows are destroyed"))
            .into_inner();
        let prefs = state.session.export_annotation_prefs();
        let mut snapshot = state
            .pin_viewport
            .map_or(state.session.snapshot, |view| view.frame);
        if !matches!(state.outcome, None | Some(CaptureOutcome::Cancelled)) {
            state.session.canvas.composite_onto_frame(&mut snapshot);
        }
        (snapshot, state.outcome, prefs)
    }
}

impl Drop for ActiveOverlay {
    fn drop(&mut self) {
        crate::record_ui::set_esc_suspended(false);
        crate::stitch_ui::set_esc_suspended(false);
        if let Some(mut inner) = self.inner.take() {
            inner.destroy_windows();
        }
    }
}

struct SnipBarVisibilityGuard(Rc<RefCell<SharedState>>);

impl Drop for SnipBarVisibilityGuard {
    fn drop(&mut self) {
        sync_snip_bar_visibility(&self.0);
    }
}

fn raise_snip_bar_topmost(hwnd: HWND) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// 同步外置顶栏窗口的显示状态：layout 为 None 立即 SW_HIDE，恢复 Some 时保证显示并置于蒙层之上。
fn sync_snip_bar_visibility(shared: &Rc<RefCell<SharedState>>) {
    let info = shared
        .try_borrow()
        .ok()
        .map(|st| (st.snip_bar_hwnd, st.session.system_snip_layout().is_some()));
    let Some((Some(bh), layout_some)) = info else {
        return;
    };
    let visible = unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(bh).as_bool() };
    if layout_some {
        if !visible {
            unsafe {
                let _ = ShowWindow(bh, SW_SHOWNA);
                let raw = GetWindowLongPtrW(bh, GWLP_USERDATA) as *mut BarWinCtx;
                if !raw.is_null() {
                    let _ = present_snip_bar_window(bh, &mut *raw);
                }
            }
        }
        raise_snip_bar_topmost(bh);
    } else if visible {
        unsafe {
            let _ = ShowWindow(bh, SW_HIDE);
        }
    }
}

fn register_overlay_class() {
    REGISTER_CLASS.call_once(|| unsafe {
        let Ok(hinstance) = GetModuleHandleW(None) else {
            return;
        };
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(overlay_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: OVERLAY_CLASS,
            ..Default::default()
        };
        RegisterClassW(&wc);
    });
}

// 跨屏拖拽时鼠标捕获窗可能收到负客户区坐标，必须先按 i16 符号扩展再换算为全局坐标。
fn lparam_to_global(ctx: &WindowCtx, lparam: LPARAM) -> PhysicalPoint {
    let lx = (lparam.0 & 0xFFFF) as i16 as i32;
    let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
    let mb = ctx.shared.borrow().session.monitors[ctx.monitor_index].bounds;
    PhysicalPoint::new(mb.x + lx, mb.y + ly)
}

fn cursor_for_hit(hit: HitTarget) -> PCWSTR {
    match hit {
        HitTarget::Outside => IDC_CROSS,
        HitTarget::Inside => IDC_SIZEALL,
        HitTarget::Handle(ResizeHandle::TopLeft | ResizeHandle::BottomRight) => IDC_SIZENWSE,
        HitTarget::Handle(ResizeHandle::TopRight | ResizeHandle::BottomLeft) => IDC_SIZENESW,
        HitTarget::Handle(ResizeHandle::Top | ResizeHandle::Bottom) => IDC_SIZENS,
        HitTarget::Handle(ResizeHandle::Left | ResizeHandle::Right) => IDC_SIZEWE,
    }
}

/// 将中文输入法的组合窗与候选词框定位到「已输入文字宽度 + 预上屏字符串宽度」之后。
/// 文字宽度用画布绘制标注文本时一致的 `rasterize_text_mask` 像素宽度测量。
fn position_overlay_ime(hwnd: HWND, ctx: &WindowCtx) {
    unsafe {
        let himc = ImmGetContext(hwnd);
        if himc.0.is_null() {
            return;
        }
        let mut preedit = String::new();
        let byte_len = ImmGetCompositionStringW(himc, GCS_COMPSTR, None, 0);
        if byte_len > 0 {
            let units = (byte_len as usize).div_ceil(2).max(1);
            let mut buf = vec![0u16; units];
            let got = ImmGetCompositionStringW(
                himc,
                GCS_COMPSTR,
                Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                (buf.len() * 2) as u32,
            );
            if got > 0 {
                let n = ((got as usize) / 2).min(buf.len());
                preedit = String::from_utf16_lossy(&buf[..n]);
            }
        }

        let ime_pos = {
            let shared = ctx.shared.borrow();
            let mb = shared.session.monitors[ctx.monitor_index].bounds;
            if let Some(edit) = &shared.session.canvas.editing_text {
                let base_line = edit.text.rsplit('\n').next().unwrap_or("");
                let full = format!("{base_line}{preedit}");
                let text_w = crate::text::rasterize_text_mask(
                    &full,
                    edit.font_size as i32,
                    edit.bold,
                    edit.italic,
                    false,
                )
                .map(|(_, mw, _)| mw as i32)
                .unwrap_or(0);
                Some(POINT {
                    x: edit.pos.x - mb.x + text_w,
                    y: edit.pos.y - mb.y + edit.font_size as i32 + 4,
                })
            } else if shared.session.canvas.editing_watermark {
                shared.session.style_bar_layout().and_then(|bar| {
                    bar.items
                        .iter()
                        .find(|it| it.widget == StyleWidget::WatermarkTextPill)
                        .map(|it| POINT {
                            x: it.rect.x - mb.x,
                            y: it.rect.bottom() - mb.y + 4,
                        })
                })
            } else {
                None
            }
        };

        if let Some(pos) = ime_pos {
            let cf = COMPOSITIONFORM {
                dwStyle: CFS_POINT,
                ptCurrentPos: pos,
                ..Default::default()
            };
            let _ = ImmSetCompositionWindow(himc, &cf);
            let cand = CANDIDATEFORM {
                dwIndex: 0,
                dwStyle: CFS_CANDIDATEPOS,
                ptCurrentPos: pos,
                ..Default::default()
            };
            let _ = ImmSetCandidateWindow(himc, &cand);
        }
        let _ = ImmReleaseContext(hwnd, himc);
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowCtx;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let ctx = &mut *ptr;
    let _snip_bar_guard = SnipBarVisibilityGuard(ctx.shared.clone());

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_SNAP_READY => {
            let mut state = ctx.shared.borrow_mut();
            let elements = state
                .pending_elements
                .lock()
                .ok()
                .and_then(|mut g| g.take());
            if let Some(elements) = elements {
                state.session.attach_snap_elements(elements);
                state.invalidate_all();
            }
            LRESULT(0)
        }
        WM_QR_READY => {
            let mut state = ctx.shared.borrow_mut();
            let ready = state.pending_qr.lock().ok().and_then(|mut g| g.take());
            if let Some((epoch, results)) = ready {
                if epoch == state.qr_epoch && state.session.selection.is_some() {
                    state.session.set_qr_results(results);
                    state.invalidate_all();
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_UI_ANIM => {
            let mut shared = ctx.shared.borrow_mut();
            if shared.snip_bar_hwnd.is_some() && shared.shutter.is_none() {
                return LRESULT(0);
            }
            if shared.shutter.is_some() {
                let finished = shared.shutter.as_ref().is_some_and(|s| {
                    s.start.elapsed().as_secs_f64() >= crate::motion::SHUTTER_DURATION_S
                });
                if finished {
                    if let Some(sh) = shared.shutter.take() {
                        shared.stop_anim_timer(hwnd);
                        shared.finish(CaptureOutcome::Cancelled);
                        let launch = Box::new(crate::fullscreen_flight::FlightLaunch {
                            frame: sh.frame,
                            work_area: sh.work_area,
                        });
                        unsafe {
                            let _ = PostMessageW(
                                shared.controller,
                                crate::fullscreen_flight::WM_FULLSCREEN_LAUNCH,
                                WPARAM(0),
                                LPARAM(Box::into_raw(launch) as isize),
                            );
                        }
                    }
                } else {
                    shared.render_epoch = shared.render_epoch.wrapping_add(1);
                    for &win_hwnd in &shared.windows {
                        unsafe {
                            let _ = InvalidateRect(win_hwnd, None, false);
                        }
                    }
                }
                return LRESULT(0);
            }
            let (_, windows) = shared.tick_toolbar_anim(hwnd);
            drop(shared);
            for w in windows {
                unsafe {
                    let _ = UpdateWindow(w);
                }
            }
            LRESULT(0)
        }
        WM_APP_FRAME => {
            let mut shared = ctx.shared.borrow_mut();
            if shared.snip_bar_hwnd.is_some() && shared.shutter.is_none() {
                if let Some(d) = &shared.frame_driver {
                    d.pending.store(false, Ordering::Relaxed);
                }
                return LRESULT(0);
            }
            if let Some(d) = &shared.frame_driver {
                d.pending.store(false, Ordering::Relaxed);
            }
            if shared.shutter.is_some() {
                return LRESULT(0);
            }
            if shared
                .frame_driver
                .as_ref()
                .is_some_and(|d| d.failed.load(Ordering::Relaxed))
            {
                shared.dwm_frame_unavailable = true;
                shared.ensure_anim_timer(hwnd);
            }
            let (_, windows) = shared.tick_toolbar_anim(hwnd);
            drop(shared);
            for w in windows {
                unsafe {
                    let _ = UpdateWindow(w);
                }
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let (was_self, force_full, dirty_rects, full_redraw) = {
                let mut shared = ctx.shared.borrow_mut();
                let idx = ctx.monitor_index;
                let was_self = shared.self_invalidated.get(idx).copied().unwrap_or(false);
                let force_full = shared.force_full_blit.get(idx).copied().unwrap_or(false);
                if let Some(slot) = shared.self_invalidated.get_mut(idx) {
                    *slot = false;
                }
                if let Some(slot) = shared.force_full_blit.get_mut(idx) {
                    *slot = false;
                }
                let epoch = shared.render_epoch;
                if ctx.last_rendered_epoch != epoch {
                    let (visuals, _) = shared.current_visuals();
                    let monitor = &shared.session.monitors[idx];
                    if ctx.last_monitor_bounds != monitor.bounds {
                        ctx.render_state = MonitorRenderState::default();
                        ctx.last_monitor_bounds = monitor.bounds;
                    }
                    let output = render_monitor_incremental(
                        &shared.session,
                        monitor,
                        &ctx.cache,
                        ctx.backbuffer.pixels_mut(),
                        &mut ctx.render_state,
                        visuals,
                        &ctx.glass_cache,
                    );
                    ctx.fonts.draw_runs(ctx.backbuffer.mem_dc, &output.texts);
                    ctx.last_rendered_epoch = epoch;
                    (was_self, force_full, output.dirty_rects, output.full_redraw)
                } else {
                    (was_self, force_full, Vec::new(), false)
                }
            };

            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !ctx.presented_once || !was_self || force_full || full_redraw {
                let x = ps.rcPaint.left.clamp(0, ctx.backbuffer.width);
                let y = ps.rcPaint.top.clamp(0, ctx.backbuffer.height);
                let r = ps.rcPaint.right.clamp(x, ctx.backbuffer.width);
                let b = ps.rcPaint.bottom.clamp(y, ctx.backbuffer.height);
                if r > x && b > y {
                    let _ = BitBlt(
                        hdc,
                        x,
                        y,
                        r - x,
                        b - y,
                        ctx.backbuffer.mem_dc,
                        x,
                        y,
                        SRCCOPY,
                    );
                }
            } else {
                for rect in &dirty_rects {
                    let _ = BitBlt(
                        hdc,
                        rect.x,
                        rect.y,
                        rect.width as i32,
                        rect.height as i32,
                        ctx.backbuffer.mem_dc,
                        rect.x,
                        rect.y,
                        SRCCOPY,
                    );
                }
            }
            let _ = EndPaint(hwnd, &ps);
            ctx.presented_once = true;
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let shared = ctx.shared.borrow();
            let offset = shared.pin_view_offset();
            let gp = PhysicalPoint::new(pt.x + offset.x, pt.y + offset.y);
            let cursor_id = if let Some(picker) = &shared.session.color_picker {
                if picker.eyedropper_active {
                    IDC_CROSS
                } else {
                    match picker.hit_test(gp) {
                        Some(PickerHit::TitleBar) => IDC_SIZEALL,
                        Some(PickerHit::SvBox) => IDC_CROSS,
                        Some(PickerHit::ColorInput | PickerHit::AlphaInput) => IDC_IBEAM,
                        Some(
                            PickerHit::CloseBtn
                            | PickerHit::EyedropperBtn
                            | PickerHit::HueTrack
                            | PickerHit::AlphaTrack
                            | PickerHit::FormatBtn
                            | PickerHit::FormatMenuItem(_)
                            | PickerHit::ConfirmBtn
                            | PickerHit::CancelBtn,
                        ) => IDC_HAND,
                        _ => IDC_ARROW,
                    }
                }
            } else if let Some(ed) = &shared.session.size_editor {
                match ed.hit_test(gp) {
                    Some(SizeEditorHit::Field(_)) => IDC_IBEAM,
                    Some(SizeEditorHit::ConfirmBtn) => IDC_HAND,
                    _ => IDC_ARROW,
                }
            } else if shared
                .session
                .system_snip_layout()
                .is_some_and(|bar| bar.action_at(gp).is_some())
                || shared.session.hit_toolbar(gp).is_some()
                || shared.session.hit_style_bar(gp).is_some()
                || shared.session.hit_size_badge(gp).is_some()
            {
                IDC_HAND
            } else if shared.session.point_in_toolbar_menu(gp) {
                IDC_ARROW
            } else if let Some(hit) = shared
                .session
                .hit_active_shape(gp)
                .or_else(|| shared.session.hit_active_mosaic_rect(gp))
            {
                match hit {
                    ShapeHit::CornerRadius => IDC_HAND,
                    ShapeHit::Handle(h) => cursor_for_hit(HitTarget::Handle(h)),
                    ShapeHit::Inside => IDC_SIZEALL,
                }
            } else if let Some(hit) = shared.session.hit_active_arrow(gp) {
                match hit {
                    ArrowHit::Start | ArrowHit::End | ArrowHit::CurveControl => IDC_HAND,
                    ArrowHit::Shaft => IDC_SIZEALL,
                }
            } else if let Some(hit) = shared.session.hit_active_polyline(gp) {
                match hit {
                    PolylineHit::Vertex(_) | PolylineHit::CurveControl(_) => IDC_HAND,
                    PolylineHit::Segment => IDC_SIZEALL,
                }
            } else if shared.session.canvas.active_tool == Some(ToolKind::Text)
                && shared.session.hit_test(gp) == HitTarget::Inside
            {
                IDC_IBEAM
            } else if shared.session.canvas.active_tool == Some(ToolKind::Watermark)
                && shared.session.hit_test(gp) == HitTarget::Inside
            {
                IDC_SIZEALL
            } else if shared.session.canvas.active_tool.is_some()
                && shared.session.hit_test(gp) == HitTarget::Inside
            {
                IDC_CROSS
            } else {
                cursor_for_hit(shared.session.hit_test(gp))
            };
            if let Ok(cursor) = LoadCursorW(None, cursor_id) {
                SetCursor(cursor);
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let pt = lparam_to_global(ctx, lparam);
            let mut shared = ctx.shared.borrow_mut();
            shared.session.shift_down = GetKeyState(VK_SHIFT.0 as i32) < 0;
            let bar_clickable = shared
                .snip_bar_hwnd
                .map(|bh| unsafe {
                    windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(bh).as_bool()
                })
                .unwrap_or(true);
            if let Some(bar) = shared
                .session
                .system_snip_layout()
                .filter(|bar| bar_clickable && bar.rect.contains(pt))
            {
                if let Some(action) = bar.action_at(pt) {
                    shared.pressed_snip = Some(action);
                    shared.session.on_mouse_move(pt);
                    SetCapture(hwnd);
                    shared.ensure_anim_driver(hwnd);
                    shared.invalidate_all();
                }
                return LRESULT(0);
            }
            if shared.session.color_picker.is_some() {
                if shared.session.color_picker_left_down(pt) {
                    SetCapture(hwnd);
                }
                let _ = SetFocus(hwnd);
                shared.invalidate_all();
                return LRESULT(0);
            }
            if shared.session.size_editor.is_some() {
                match shared.session.size_editor_left_down(pt) {
                    SizeEditorClickResult::DragText => {
                        SetCapture(hwnd);
                    }
                    SizeEditorClickResult::Confirmed { changed } => {
                        if changed {
                            shared.schedule_qr_scan();
                        }
                    }
                    SizeEditorClickResult::Handled => {}
                }
                let _ = SetFocus(hwnd);
                shared.invalidate_all();
                return LRESULT(0);
            }
            if shared.session.toolbar_menu != ToolbarMenu::None {
                if let Some(action) = shared.session.hit_toolbar(pt) {
                    execute_toolbar_action(&mut shared, action);
                    return LRESULT(0);
                }
                if shared.session.point_in_toolbar_menu(pt) {
                    return LRESULT(0);
                }
                shared.session.toolbar_menu = ToolbarMenu::None;
            }
            if let Some(action) = shared.session.hit_style_bar(pt) {
                if matches!(action, StyleAction::DragSlider(_)) {
                    SetCapture(hwnd);
                }
                shared.session.trigger_style_action(action, pt);
                shared.invalidate_all();
                return LRESULT(0);
            }
            shared.session.style_popover = StylePopover::None;
            if let Some(action) = shared.session.hit_toolbar(pt) {
                execute_toolbar_action(&mut shared, action);
                return LRESULT(0);
            }
            if let Some(badge_rect) = shared.session.hit_size_badge(pt) {
                shared.session.open_size_editor(badge_rect);
                let _ = SetFocus(hwnd);
                shared.invalidate_all();
                return LRESULT(0);
            }
            SetCapture(hwnd);
            let _ = SetFocus(hwnd);
            shared.session.on_left_down(pt);
            shared.invalidate_all();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let pt = lparam_to_global(ctx, lparam);
            let shift_down = GetKeyState(VK_SHIFT.0 as i32) < 0;
            let mut shared = ctx.shared.borrow_mut();
            if pt == shared.session.cursor && shift_down == shared.session.shift_down {
                return LRESULT(0);
            }
            shared.session.shift_down = shift_down;
            shared.session.on_mouse_move(pt);
            if shared
                .snip_animator
                .as_ref()
                .is_some_and(|sn| sn.is_enabled())
            {
                if let Some(bar) = shared.session.system_snip_layout() {
                    let pad =
                        (crate::motion::LENS_HYSTERESIS_DP * shared.snip_scale).round() as i32 + 32;
                    let near = bar.rect.x - pad <= pt.x
                        && pt.x <= bar.rect.right() + pad
                        && bar.rect.y - pad <= pt.y
                        && pt.y <= bar.rect.bottom() + pad;
                    if near || shared.frame_driver.is_some() {
                        shared.ensure_anim_driver(hwnd);
                        return LRESULT(0);
                    }
                }
            }
            shared.invalidate_all();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let pt = lparam_to_global(ctx, lparam);
            let _ = ReleaseCapture();
            let mut shared = ctx.shared.borrow_mut();
            if shared.pressed_snip.is_some() {
                let pressed = shared.pressed_snip.take();
                shared.session.on_mouse_move(pt);
                if let (Some(action), Some(bar)) = (pressed, shared.session.system_snip_layout()) {
                    if bar.action_at(pt) == Some(action) {
                        run_snip_action(hwnd, &mut shared, action, pt);
                    } else {
                        shared.ensure_anim_driver(hwnd);
                        shared.invalidate_all();
                    }
                }
                return LRESULT(0);
            }
            if shared.session.size_editor.is_some() {
                shared.session.size_editor_left_up();
                shared.invalidate_all();
                return LRESULT(0);
            }
            let prev_drag = shared.session.drag;
            shared.session.shift_down = GetKeyState(VK_SHIFT.0 as i32) < 0;
            shared.session.on_left_up(pt);
            if let Some(outcome) = shared.session.finish_selected_action_if_ready() {
                shared.finish(outcome);
                return LRESULT(0);
            }
            if matches!(
                prev_drag,
                DragMode::Creating { .. } | DragMode::Moving { .. } | DragMode::Resizing { .. }
            ) {
                shared.schedule_qr_scan();
            }
            shared.invalidate_all();
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let pt = lparam_to_global(ctx, lparam);
            let mut shared = ctx.shared.borrow_mut();
            if shared.session.color_picker.is_some() {
                let _ = shared.session.color_picker_left_down(pt);
                shared.invalidate_all();
                return LRESULT(0);
            }
            if shared.session.size_editor.is_some() {
                if let SizeEditorClickResult::Confirmed { changed: true } =
                    shared.session.size_editor_double_click(pt)
                {
                    shared.schedule_qr_scan();
                }
                shared.invalidate_all();
                return LRESULT(0);
            }
            if let Some(outcome) = shared.session.on_double_click(pt) {
                shared.finish(outcome);
            } else {
                shared.invalidate_all();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let mut shared = ctx.shared.borrow_mut();
            if let Some(outcome) = shared.session.on_right_click() {
                shared.finish(outcome);
            } else {
                shared.invalidate_all();
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            if delta == 0 {
                return LRESULT(0);
            }
            let mut shared = ctx.shared.borrow_mut();
            let step = delta.signum();
            let ctrl_down = GetKeyState(VK_CONTROL.0 as i32) < 0;
            if shared.pin_viewport.is_some() && shared.session.color_picker.is_none() && !ctrl_down
            {
                let scale = shared.session.monitors[0].scale_factor().clamp(1.0, 3.0);
                let pixels = (delta as f32 * scale * 0.8).round() as i32;
                if msg == WM_MOUSEHWHEEL {
                    shared.scroll_pin_view(pixels, 0);
                } else if GetKeyState(VK_SHIFT.0 as i32) < 0 {
                    shared.scroll_pin_view(-pixels, 0);
                } else {
                    shared.scroll_pin_view(0, -pixels);
                }
            } else if msg == WM_MOUSEWHEEL && shared.session.handle_wheel(step) {
                shared.invalidate_all();
            }
            LRESULT(0)
        }
        WM_IME_STARTCOMPOSITION | WM_IME_COMPOSITION => {
            position_overlay_ime(hwnd, ctx);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CHAR => {
            if let Some(ch) = char::from_u32(wparam.0 as u32) {
                let mut shared = ctx.shared.borrow_mut();
                if let Some(picker) = shared.session.color_picker.as_mut() {
                    if !picker.eyedropper_active && picker.push_char(ch) {
                        shared.session.sync_color_picker_preview();
                        shared.invalidate_all();
                    }
                    return LRESULT(0);
                }
                if let Some(ed) = shared.session.size_editor.as_mut() {
                    if ed.push_char(ch) {
                        shared.invalidate_all();
                    }
                    return LRESULT(0);
                }
                if shared.session.canvas.push_text_char(ch) {
                    shared.invalidate_all();
                    return LRESULT(0);
                }
            }
            LRESULT(0)
        }
        WM_HOTKEY if wparam.0 == HOTKEY_ESC_OVERLAY as usize => {
            handle_key_down(ctx, VK_ESCAPE.0);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            handle_key_down(ctx, wparam.0 as u16);
            LRESULT(0)
        }
        WM_KEYUP if wparam.0 as u16 == VK_SHIFT.0 => {
            let mut shared = ctx.shared.borrow_mut();
            if shared.session.shift_down {
                shared.session.shift_down = false;
                if shared.session.canvas.is_drawing_polyline() {
                    let pt = shared.session.cursor;
                    shared.session.on_mouse_move(pt);
                    shared.invalidate_all();
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn run_snip_action(
    hwnd: HWND,
    shared: &mut SharedState,
    action: SystemSnipAction,
    pt: PhysicalPoint,
) {
    match action {
        SystemSnipAction::Cancel => {
            shared.finish(CaptureOutcome::Cancelled);
        }
        SystemSnipAction::FullScreen => {
            if let Some(outcome) = shared.session.trigger_system_snip_fullscreen() {
                let anim_info = match &outcome {
                    CaptureOutcome::CopyImage(r) if crate::motion::animations_enabled() => {
                        Some((*r, false))
                    }
                    CaptureOutcome::SaveImage(r) if crate::motion::animations_enabled() => {
                        Some((*r, true))
                    }
                    _ => None,
                };
                if let Some((rect, is_save)) = anim_info {
                    if let Some(frame) = shared.session.snapshot.crop_global(rect) {
                        let work_area = crate::floating_ui::work_area_for_rect(rect);
                        let early = Box::new(crate::fullscreen_flight::EarlyCopySave {
                            frame: frame.clone(),
                            rect,
                            is_save,
                        });
                        unsafe {
                            let _ = PostMessageW(
                                shared.controller,
                                crate::fullscreen_flight::WM_FULLSCREEN_EARLY_ACTION,
                                WPARAM(0),
                                LPARAM(Box::into_raw(early) as isize),
                            );
                        }
                        shared.shutter = Some(ShutterRun {
                            start: Instant::now(),
                            frame,
                            work_area,
                        });
                        shared.pressed_snip = None;
                        shared.ensure_anim_driver(hwnd);
                        shared.invalidate_all();
                    } else {
                        shared.finish(outcome);
                    }
                } else {
                    shared.finish(outcome);
                }
            } else {
                shared.session.on_mouse_move(pt);
                shared.invalidate_all();
            }
        }
        _ => {
            shared.session.choose_system_snip_action(action);
            shared.session.on_mouse_move(pt);
            shared.ensure_anim_driver(hwnd);
            shared.invalidate_all();
        }
    }
}

fn execute_toolbar_action(shared: &mut SharedState, action: ToolbarAction) {
    match action {
        ToolbarAction::QrCopy => {
            if let Some(qr) = shared.session.current_qr() {
                if write_text_to_clipboard(&qr.text).is_ok() {
                    shared.session.qr_copied = true;
                }
            }
            shared.invalidate_all();
        }
        ToolbarAction::QrOpenUrl => {
            if let Some(qr) = shared.session.current_qr() {
                if qr.is_url && rustpin_ocr::is_safe_http_url(&qr.text) {
                    let _ = std::process::Command::new("explorer.exe")
                        .arg(&qr.text)
                        .spawn();
                    shared.finish(CaptureOutcome::Cancelled);
                    return;
                }
            }
            shared.invalidate_all();
        }
        other => {
            if matches!(other, ToolbarAction::RecordScreen) && crate::record_ui::is_active() {
                crate::toast::show_pill_toast("正在录屏".into());
                shared.invalidate_all();
                return;
            }
            if matches!(other, ToolbarAction::LongScreenshot) && crate::stitch_ui::is_active() {
                crate::toast::show_pill_toast("长截图进行中".into());
                shared.invalidate_all();
                return;
            }
            if let Some(outcome) = shared.session.trigger_toolbar(other) {
                shared.finish(outcome);
            } else {
                shared.invalidate_all();
            }
        }
    }
}

fn handle_key_down(ctx: &WindowCtx, vk: u16) {
    let ctrl_down = unsafe { GetKeyState(VK_CONTROL.0 as i32) < 0 };
    let shift_down = unsafe { GetKeyState(VK_SHIFT.0 as i32) < 0 };
    let mut shared = ctx.shared.borrow_mut();
    shared.session.shift_down = shift_down;

    // 调色板弹窗打开时优先拦截键盘输入（吸管模式仅放行 Esc 与 Shift 切换颜色格式）。
    if shared.session.color_picker.is_some() {
        if shared.session.is_color_picker_eyedropper() {
            if vk == VK_ESCAPE.0 {
                if let Some(picker) = shared.session.color_picker.as_mut() {
                    picker.eyedropper_active = false;
                }
                shared.invalidate_all();
            } else if vk == VK_SHIFT.0 {
                shared.session.toggle_color_format();
                shared.invalidate_all();
            }
            return;
        }
        match vk {
            x if x == VK_ESCAPE.0 => {
                let close_menu = shared
                    .session
                    .color_picker
                    .as_ref()
                    .is_some_and(|p| p.format_menu_open);
                if close_menu {
                    if let Some(picker) = shared.session.color_picker.as_mut() {
                        picker.format_menu_open = false;
                    }
                } else {
                    shared.session.cancel_color_picker();
                }
                shared.invalidate_all();
            }
            x if x == VK_RETURN.0 => {
                shared.session.confirm_color_picker();
                shared.invalidate_all();
            }
            x if x == VK_BACK.0 => {
                let changed = shared
                    .session
                    .color_picker
                    .as_mut()
                    .is_some_and(|p| p.backspace());
                if changed {
                    shared.session.sync_color_picker_preview();
                    shared.invalidate_all();
                }
            }
            x if x == b'A' as u16 && ctrl_down => {
                if let Some(picker) = shared.session.color_picker.as_mut() {
                    picker.select_all_focused();
                    shared.invalidate_all();
                }
            }
            x if x == b'V' as u16 && ctrl_down => {
                if let Ok(Some(ClipboardContent::Text(text))) = read_clipboard_content() {
                    let changed = shared
                        .session
                        .color_picker
                        .as_mut()
                        .is_some_and(|p| p.paste_text(&text));
                    if changed {
                        shared.session.sync_color_picker_preview();
                        shared.invalidate_all();
                    }
                }
            }
            _ => {}
        }
        return;
    }

    // 选区尺寸与坐标内联编辑条打开时优先拦截键盘输入（支持全选、左右/Home/End 光标与选区、Ctrl+C/V、Tab 切换、上下步进、Enter 确认、Esc 回滚）。
    if shared.session.size_editor.is_some() {
        match vk {
            x if x == VK_ESCAPE.0 => {
                shared.session.cancel_size_editor();
                shared.invalidate_all();
            }
            x if x == VK_RETURN.0 => {
                if shared.session.confirm_size_editor() {
                    shared.schedule_qr_scan();
                }
                shared.invalidate_all();
            }
            x if x == VK_TAB.0 => {
                shared.session.sync_size_editor_preview();
                if let Some(ed) = shared.session.size_editor.as_mut() {
                    ed.cycle_focus(shift_down);
                }
                shared.invalidate_all();
            }
            x if x == VK_BACK.0 => {
                if shared
                    .session
                    .size_editor
                    .as_mut()
                    .is_some_and(|e| e.backspace())
                {
                    shared.invalidate_all();
                }
            }
            x if x == VK_DELETE.0 => {
                if shared
                    .session
                    .size_editor
                    .as_mut()
                    .is_some_and(|e| e.delete())
                {
                    shared.invalidate_all();
                }
            }
            x if x == VK_LEFT.0 => {
                if shared
                    .session
                    .size_editor
                    .as_mut()
                    .is_some_and(|e| e.move_caret_left(shift_down))
                {
                    shared.invalidate_all();
                }
            }
            x if x == VK_RIGHT.0 => {
                if shared
                    .session
                    .size_editor
                    .as_mut()
                    .is_some_and(|e| e.move_caret_right(shift_down))
                {
                    shared.invalidate_all();
                }
            }
            x if x == VK_HOME.0 => {
                if shared
                    .session
                    .size_editor
                    .as_mut()
                    .is_some_and(|e| e.move_caret_home(shift_down))
                {
                    shared.invalidate_all();
                }
            }
            x if x == VK_END.0 => {
                if shared
                    .session
                    .size_editor
                    .as_mut()
                    .is_some_and(|e| e.move_caret_end(shift_down))
                {
                    shared.invalidate_all();
                }
            }
            x if x == b'A' as u16 && ctrl_down => {
                if let Some(ed) = shared.session.size_editor.as_mut() {
                    ed.select_all();
                }
                shared.invalidate_all();
            }
            x if x == b'C' as u16 && ctrl_down => {
                if let Some(ed) = &shared.session.size_editor {
                    let text = ed.copy_text();
                    if !text.is_empty() {
                        let _ = write_text_to_clipboard(&text);
                    }
                }
            }
            x if x == b'V' as u16 && ctrl_down => {
                if let Ok(Some(ClipboardContent::Text(text))) = read_clipboard_content() {
                    if shared
                        .session
                        .size_editor
                        .as_mut()
                        .is_some_and(|e| e.paste_text(&text))
                    {
                        shared.session.sync_size_editor_preview();
                        shared.invalidate_all();
                    }
                }
            }
            x if x == VK_UP.0 => {
                let step = if shift_down { 10 } else { 1 };
                if shared
                    .session
                    .size_editor
                    .as_mut()
                    .is_some_and(|e| e.step_focused(step))
                {
                    shared.session.sync_size_editor_preview();
                    shared.invalidate_all();
                }
            }
            x if x == VK_DOWN.0 => {
                let step = if shift_down { -10 } else { -1 };
                if shared
                    .session
                    .size_editor
                    .as_mut()
                    .is_some_and(|e| e.step_focused(step))
                {
                    shared.session.sync_size_editor_preview();
                    shared.invalidate_all();
                }
            }
            _ => {}
        }
        return;
    }

    // 正在输入文字时，屏蔽单键快捷键，Esc 仅结束本次文字输入。
    if shared.session.canvas.is_editing_text() {
        if vk == VK_ESCAPE.0 {
            shared.session.canvas.commit_text();
            shared.invalidate_all();
        }
        return;
    }

    // 正在连续绘制折线时：Enter 结束提交、Esc 取消草稿、Backspace 撤回上一个折点。
    if shared.session.canvas.is_drawing_polyline() {
        match vk {
            x if x == VK_ESCAPE.0 => {
                shared.session.canvas.cancel_polyline();
                shared.invalidate_all();
                return;
            }
            x if x == VK_RETURN.0 => {
                shared.session.canvas.commit_polyline();
                shared.invalidate_all();
                return;
            }
            x if x == VK_BACK.0 => {
                shared.session.canvas.pop_polyline_vertex();
                shared.invalidate_all();
                return;
            }
            x if x == VK_SHIFT.0 => {
                let pt = shared.session.cursor;
                shared.session.on_mouse_move(pt);
                shared.invalidate_all();
                return;
            }
            _ => {}
        }
    }

    if shared.pin_viewport.is_some() {
        let view = shared
            .session
            .selection
            .expect("pin viewport has a selection");
        let (page_x, page_y) = (view.width as i32 * 9 / 10, view.height as i32 * 9 / 10);
        let (dx, dy) = match vk {
            x if x == VK_PRIOR.0 => {
                if shift_down {
                    (-page_x, 0)
                } else {
                    (0, -page_y)
                }
            }
            x if x == VK_NEXT.0 => {
                if shift_down {
                    (page_x, 0)
                } else {
                    (0, page_y)
                }
            }
            x if x == VK_HOME.0 => (i32::MIN, i32::MIN),
            x if x == VK_END.0 => (i32::MAX, i32::MAX),
            _ => (0, 0),
        };
        if dx != 0 || dy != 0 {
            shared.scroll_pin_view(dx, dy);
            return;
        }
    }

    match vk {
        x if x == VK_ESCAPE.0 => {
            if shared.session.toolbar_menu != ToolbarMenu::None {
                shared.session.toolbar_menu = ToolbarMenu::None;
                shared.invalidate_all();
            } else {
                shared.finish(CaptureOutcome::Cancelled);
            }
        }
        x if x == b'2' as u16 && shift_down && !ctrl_down && shared.session.selection.is_some() => {
            shared.session.select_arrow_group_tool(ToolKind::Polyline);
            shared.invalidate_all();
        }
        x if x == b'3' as u16 && shift_down && !ctrl_down && shared.session.selection.is_some() => {
            shared.session.select_arrow_group_tool(ToolKind::Arrow);
            shared.invalidate_all();
        }
        x if x == b'8' as u16 && shift_down && !ctrl_down && shared.session.selection.is_some() => {
            shared.session.select_text_group_tool(ToolKind::Text);
            shared.invalidate_all();
        }
        x if x == VK_OEM_MINUS.0
            && shift_down
            && !ctrl_down
            && shared.session.selection.is_some() =>
        {
            shared.session.select_text_group_tool(ToolKind::Watermark);
            shared.invalidate_all();
        }
        x if x == VK_RETURN.0 => {
            if let Some(outcome) = shared.session.confirm_copy() {
                shared.finish(outcome);
            }
        }
        x if x == VK_F2.0 => {
            if let Some(outcome) = shared.session.confirm_pin() {
                shared.finish(outcome);
            }
        }
        x if x == b'T' as u16 && !ctrl_down => {
            if let Some(outcome) = shared.session.confirm_translate() {
                shared.finish(outcome);
            }
        }
        x if x == b'L' as u16 && !ctrl_down => {
            if let Some(outcome) = shared.session.confirm_long_screenshot() {
                shared.finish(outcome);
            }
        }
        x if x == b'G' as u16 && !ctrl_down => {
            if let Some(outcome) = shared.session.confirm_record_screen() {
                shared.finish(outcome);
            }
        }
        x if x == VK_TAB.0 && !ctrl_down => {
            if shared.session.toggle_snap_mode() {
                shared.invalidate_all();
            }
        }
        x if x == b'Z' as u16 && ctrl_down => {
            if shared.session.canvas.undo() {
                shared.invalidate_all();
            }
        }
        x if x == b'Y' as u16 && ctrl_down => {
            if shared.session.canvas.redo() {
                shared.invalidate_all();
            }
        }
        x if x == VK_SHIFT.0 => {
            shared.session.toggle_color_format();
            shared.invalidate_all();
        }
        x if x == b'C' as u16 => {
            if ctrl_down {
                if let Some(outcome) = shared.session.confirm_copy() {
                    shared.finish(outcome);
                }
            } else if let Some(outcome) = shared.session.confirm_copy_color() {
                shared.finish(outcome);
            }
        }
        x if x == b'S' as u16 && ctrl_down => {
            if let Some(outcome) = shared.session.confirm_save() {
                shared.finish(outcome);
            }
        }
        x if x == b'A' as u16 && ctrl_down => {
            shared.session.select_all();
            if let Some(outcome) = shared.session.finish_selected_action_if_ready() {
                shared.finish(outcome);
                return;
            }
            shared.schedule_qr_scan();
            shared.invalidate_all();
        }
        x if x == b'R' as u16 && !ctrl_down => {
            if shift_down {
                if let Some(outcome) = shared.session.repeat_last_selection() {
                    shared.finish(outcome);
                }
            } else if shared.session.restore_last_selection().is_some() {
                if let Some(outcome) = shared.session.finish_selected_action_if_ready() {
                    shared.finish(outcome);
                    return;
                }
                shared.schedule_qr_scan();
                shared.invalidate_all();
            }
        }
        x if (x == VK_OEM_COMMA.0 || x == VK_OEM_PERIOD.0) && !ctrl_down => {
            shared.finish(CaptureOutcome::OpenHistory);
        }
        x if x == b'M' as u16 && !ctrl_down => {
            shared.session.toggle_ruler();
            shared.invalidate_all();
        }
        // WASD 逐像素微调光标位置，便于精准取色与对齐。
        x if x == b'W' as u16 && !ctrl_down => nudge_cursor(&mut shared, 0, -1),
        x if x == b'S' as u16 && !ctrl_down => nudge_cursor(&mut shared, 0, 1),
        x if x == b'A' as u16 && !ctrl_down => nudge_cursor(&mut shared, -1, 0),
        x if x == b'D' as u16 && !ctrl_down => nudge_cursor(&mut shared, 1, 0),
        x if x == VK_LEFT.0 => adjust_selection_by_key(&mut shared, -1, 0, ctrl_down, shift_down),
        x if x == VK_RIGHT.0 => adjust_selection_by_key(&mut shared, 1, 0, ctrl_down, shift_down),
        x if x == VK_UP.0 => adjust_selection_by_key(&mut shared, 0, -1, ctrl_down, shift_down),
        x if x == VK_DOWN.0 => adjust_selection_by_key(&mut shared, 0, 1, ctrl_down, shift_down),
        _ => {}
    }
}

fn nudge_cursor(shared: &mut SharedState, dx: i32, dy: i32) {
    let bounds = shared.session.desktop_bounds();
    let nx =
        crate::floating_ui::safe_clamp(shared.session.cursor.x + dx, bounds.x, bounds.right() - 1);
    let ny =
        crate::floating_ui::safe_clamp(shared.session.cursor.y + dy, bounds.y, bounds.bottom() - 1);
    let offset = shared.pin_view_offset();
    unsafe {
        let _ = SetCursorPos(nx - offset.x, ny - offset.y);
    }
    shared.session.on_mouse_move(PhysicalPoint::new(nx, ny));
    shared.invalidate_all();
}

fn adjust_selection_by_key(shared: &mut SharedState, dx: i32, dy: i32, fast: bool, resize: bool) {
    let step = if fast { 10 } else { 1 };
    if shared.session.selection.is_some() {
        if resize {
            shared.session.resize_by(dx * step, dy * step);
        } else {
            shared.session.nudge(dx * step, dy * step);
        }
        shared.schedule_qr_scan();
        shared.invalidate_all();
    } else {
        nudge_cursor(shared, dx * step, dy * step);
    }
}

const SNIP_BAR_CLASS: PCWSTR = w!("RustPin.SnipBarWindow");
static REGISTER_BAR_CLASS: Once = Once::new();
static SNIP_BENCH_ACTIVE: AtomicBool = AtomicBool::new(false);
static SNIP_BENCH_ROWS: Mutex<Vec<(f64, f64)>> = Mutex::new(Vec::new());
static SNIP_BENCH_SEGS: Mutex<Vec<[f64; 4]>> = Mutex::new(Vec::new());
static DWM_FAIL_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static TIMER_FALLBACK_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn start_snip_bar_frame_log() {
    if let Ok(mut rows) = SNIP_BENCH_ROWS.lock() {
        rows.clear();
    }
    if let Ok(mut segs) = SNIP_BENCH_SEGS.lock() {
        segs.clear();
    }
    DWM_FAIL_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
    TIMER_FALLBACK_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
    SNIP_BENCH_ACTIVE.store(true, Ordering::Relaxed);
}

type SnipBenchOut = (Vec<(f64, f64)>, Vec<[f64; 4]>, usize, usize);

pub(crate) fn stop_snip_bar_frame_log() -> SnipBenchOut {
    SNIP_BENCH_ACTIVE.store(false, Ordering::Relaxed);
    let rows = SNIP_BENCH_ROWS
        .lock()
        .map(|mut rows| std::mem::take(&mut *rows))
        .unwrap_or_default();
    let segs = SNIP_BENCH_SEGS
        .lock()
        .map(|mut s| std::mem::take(&mut *s))
        .unwrap_or_default();
    (
        rows,
        segs,
        DWM_FAIL_COUNT.load(std::sync::atomic::Ordering::Relaxed),
        TIMER_FALLBACK_COUNT.load(std::sync::atomic::Ordering::Relaxed),
    )
}

fn register_snip_bar_class() {
    REGISTER_BAR_CLASS.call_once(|| unsafe {
        if let Ok(hinstance) = GetModuleHandleW(None) {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(snip_bar_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: SNIP_BAR_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        }
    });
}

struct BarWinCtx {
    shared: Rc<RefCell<SharedState>>,
    bounds: PhysicalRect,
    w: i32,
    h: i32,
    scale: f32,
    back_dc: HDC,
    bmp: HBITMAP,
    prev: HGDIOBJ,
    bits: *mut u8,
    screen_dc: HDC,
    fonts: FontSet,
    glass_cache: GlassCache,
    bar_cache: SnipBarCache,
    last_present: Option<Instant>,
    tracking: bool,
}

impl BarWinCtx {
    fn new(
        shared: Rc<RefCell<SharedState>>,
        bounds: PhysicalRect,
        scale: f32,
    ) -> Result<Self, windows::core::Error> {
        let w = bounds.width as i32;
        let h = bounds.height as i32;
        unsafe {
            let screen_dc = GetDC(None);
            let back_dc = CreateCompatibleDC(screen_dc);
            if back_dc.is_invalid() {
                ReleaseDC(None, screen_dc);
                return Err(windows::core::Error::from_win32());
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = null_mut();
            let bmp = CreateDIBSection(back_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let prev = SelectObject(back_dc, bmp);
            Ok(Self {
                shared,
                bounds,
                w,
                h,
                scale,
                back_dc,
                bmp,
                prev,
                bits: bits as *mut u8,
                screen_dc,
                fonts: FontSet::new(scale),
                glass_cache: GlassCache::default(),
                bar_cache: SnipBarCache::default(),
                last_present: None,
                tracking: false,
            })
        }
    }
}

impl Drop for BarWinCtx {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.back_dc, self.prev);
            let _ = DeleteObject(self.bmp);
            let _ = DeleteDC(self.back_dc);
            ReleaseDC(None, self.screen_dc);
        }
    }
}

fn present_snip_bar_window(hwnd: HWND, bctx: &mut BarWinCtx) -> bool {
    let (frame_opt, running, glass_on) = {
        let mut st = match bctx.shared.try_borrow_mut() {
            Ok(g) => g,
            Err(_) => return true,
        };
        let Some(bar) = st.session.system_snip_layout() else {
            return false;
        };
        let theme = ToolbarTheme::for_scale(bctx.scale);
        let cursor = st.session.cursor;
        let pressed = st.pressed_snip;
        let gon = st.glass_effect;
        if let Some(sn) = st.snip_animator.as_mut() {
            let (f, r) = sn.sample_live(&bar, &theme, cursor, pressed);
            (Some(f), r, gon)
        } else {
            (None, false, gon)
        }
    };
    let byte_len = (bctx.w as usize) * (bctx.h as usize) * 4;
    if bctx.bits.is_null() {
        return running;
    }
    let buf = unsafe { std::slice::from_raw_parts_mut(bctx.bits, byte_len) };
    let t0 = Instant::now();
    let seg = {
        let st = bctx.shared.borrow();
        compose_snip_bar_into_dib(
            &st.session,
            bctx.scale,
            bctx.bounds,
            frame_opt,
            glass_on,
            &bctx.glass_cache,
            &bctx.fonts,
            bctx.back_dc,
            buf,
            &mut bctx.bar_cache,
        )
    };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let dst_pos = POINT {
        x: bctx.bounds.x,
        y: bctx.bounds.y,
    };
    let win_size = SIZE {
        cx: bctx.w,
        cy: bctx.h,
    };
    let src_pt = POINT { x: 0, y: 0 };
    let t_ulw0 = Instant::now();
    unsafe {
        let _ = UpdateLayeredWindow(
            hwnd,
            bctx.screen_dc,
            Some(&dst_pos),
            Some(&win_size),
            bctx.back_dc,
            Some(&src_pt),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
    }
    let ulw_ms = t_ulw0.elapsed().as_secs_f64() * 1000.0;
    if SNIP_BENCH_ACTIVE.load(Ordering::Relaxed) {
        if let Ok(mut s) = SNIP_BENCH_SEGS.lock() {
            s.push([seg[0], seg[1], seg[2], ulw_ms]);
        }
    }
    let now = Instant::now();
    if let Some(prev) = bctx.last_present {
        if SNIP_BENCH_ACTIVE.load(Ordering::Relaxed) {
            let interval = (now - prev).as_secs_f64() * 1000.0;
            let cost = now.duration_since(t0).as_secs_f64() * 1000.0;
            if let Ok(mut rows) = SNIP_BENCH_ROWS.lock() {
                rows.push((interval, cost));
            }
        }
    }
    bctx.last_present = Some(now);
    running
}

fn bar_tick_and_drive(hwnd: HWND, bctx: &mut BarWinCtx) {
    if bctx.shared.borrow().session.system_snip_layout().is_none() {
        bctx.shared.borrow_mut().stop_anim_driver();
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return;
    }
    let running = present_snip_bar_window(hwnd, bctx);
    let mut st = bctx.shared.borrow_mut();
    if running {
        st.ensure_anim_driver(hwnd);
    } else {
        st.stop_anim_driver();
    }
}

unsafe extern "system" fn snip_bar_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BarWinCtx;
    if raw.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let bctx = &mut *raw;
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
            let _ = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
            let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_APP_FRAME => {
            {
                let mut st = bctx.shared.borrow_mut();
                if let Some(d) = &st.frame_driver {
                    d.pending.store(false, Ordering::Relaxed);
                }
                if st
                    .frame_driver
                    .as_ref()
                    .is_some_and(|d| d.failed.load(Ordering::Relaxed))
                {
                    st.dwm_frame_unavailable = true;
                    st.ensure_anim_timer(hwnd);
                }
            }
            bar_tick_and_drive(hwnd, bctx);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_UI_ANIM => {
            bar_tick_and_drive(hwnd, bctx);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let hand = bctx
                .shared
                .borrow()
                .session
                .system_snip_layout()
                .is_some_and(|bar| bar.action_at(PhysicalPoint::new(pt.x, pt.y)).is_some());
            let id = if hand { IDC_HAND } else { IDC_ARROW };
            if let Ok(c) = LoadCursorW(None, id) {
                SetCursor(c);
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let gpt = PhysicalPoint::new(pt.x, pt.y);
            let anim_enabled = bctx
                .shared
                .borrow()
                .snip_animator
                .as_ref()
                .is_some_and(|sn| sn.is_enabled());
            {
                let mut st = bctx.shared.borrow_mut();
                st.session.cursor = gpt;
                if !bctx.tracking {
                    crate::floating_ui::track_mouse_leave(hwnd);
                    bctx.tracking = true;
                }
                if anim_enabled {
                    st.ensure_anim_driver(hwnd);
                }
            }
            if !anim_enabled {
                let _ = present_snip_bar_window(hwnd, bctx);
            }
            LRESULT(0)
        }
        crate::floating_ui::WM_MOUSELEAVE => {
            bctx.tracking = false;
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            {
                let mut st = bctx.shared.borrow_mut();
                st.session.on_mouse_move(PhysicalPoint::new(pt.x, pt.y));
                st.invalidate_all();
                if st.snip_animator.as_ref().is_some_and(|sn| sn.is_enabled()) {
                    st.ensure_anim_driver(hwnd);
                }
            }
            let _ = present_snip_bar_window(hwnd, bctx);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let gpt = PhysicalPoint::new(pt.x, pt.y);
            if unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd).as_bool() } {
                if let Ok(mut st) = bctx.shared.try_borrow_mut() {
                    if let Some(bar) = st.session.system_snip_layout() {
                        if let Some(action) = bar.action_at(gpt) {
                            st.pressed_snip = Some(action);
                            st.session.cursor = gpt;
                            SetCapture(hwnd);
                            st.ensure_anim_driver(hwnd);
                        }
                    }
                }
            }
            bar_tick_and_drive(hwnd, bctx);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let gpt = PhysicalPoint::new(pt.x, pt.y);
            let mut hide_bar = false;
            {
                let mut st = bctx.shared.borrow_mut();
                if let Some(pressed) = st.pressed_snip.take() {
                    st.session.cursor = gpt;
                    let matched = st
                        .session
                        .system_snip_layout()
                        .filter(|bar| bar.action_at(gpt) == Some(pressed));
                    if matched.is_some() {
                        let is_fs = pressed == SystemSnipAction::FullScreen;
                        let target = if is_fs {
                            st.windows.first().copied().unwrap_or(hwnd)
                        } else {
                            hwnd
                        };
                        run_snip_action(target, &mut st, pressed, gpt);
                        if st.shutter.is_some() {
                            st.stop_anim_driver();
                            st.ensure_anim_timer(target);
                            hide_bar = true;
                        } else if st.session.system_snip_layout().is_none() {
                            st.stop_anim_driver();
                            hide_bar = true;
                        }
                    }
                }
            }
            if hide_bar || bctx.shared.borrow().session.system_snip_layout().is_none() {
                bctx.shared.borrow_mut().stop_anim_driver();
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            } else {
                let running = present_snip_bar_window(hwnd, bctx);
                if running {
                    bctx.shared.borrow_mut().ensure_anim_driver(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = Box::from_raw(raw);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpin_core::Rgba;

    struct TestTopmostWindows(Vec<HWND>);

    impl Drop for TestTopmostWindows {
        fn drop(&mut self) {
            for &hwnd in &self.0 {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    }

    fn is_above(upper: HWND, lower: HWND) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{GetWindow, GW_HWNDNEXT};
        let mut cur = unsafe { GetWindow(upper, GW_HWNDNEXT) };
        for _ in 0..64 {
            let Ok(h) = cur else {
                return false;
            };
            if h.is_invalid() {
                return false;
            }
            if h == lower {
                return true;
            }
            cur = unsafe { GetWindow(h, GW_HWNDNEXT) };
        }
        false
    }

    #[test]
    fn snip_bar_topmost_raise_keeps_bar_above_overlay() {
        let hinstance = unsafe { GetModuleHandleW(None) }.unwrap();
        let mut hwnds = Vec::new();
        for _ in 0..2 {
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    windows::core::w!("Static"),
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    64,
                    64,
                    None,
                    None,
                    hinstance,
                    None,
                )
            }
            .unwrap();
            hwnds.push(hwnd);
        }
        let _guard = TestTopmostWindows(hwnds.clone());
        let overlay = hwnds[0];
        let bar = hwnds[1];
        unsafe {
            let _ = ShowWindow(bar, SW_SHOWNA);
            let _ = ShowWindow(overlay, SW_SHOWNA);
            // 模拟 SetForegroundWindow(overlay) 后主屏蒙层被抬到顶栏上方。
            let _ = SetWindowPos(
                bar,
                overlay,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        assert!(is_above(overlay, bar));

        raise_snip_bar_topmost(bar);
        assert!(is_above(bar, overlay));
        assert!(!is_above(overlay, bar));
    }

    #[test]
    fn annotates_the_last_pixels_of_a_scrolled_pin_without_cropping() {
        let monitor = MonitorInfo {
            id: 0,
            name: String::new(),
            bounds: PhysicalRect::new(-320, 40, 320, 240),
            dpi: 96,
            is_primary: false,
        };
        let white = [255; 4];
        let marker = [17, 25, 29, 255];
        let mut frame = CapturedFrame {
            bounds: PhysicalRect::new(0, 0, 400, 900),
            bgra: white.repeat(400 * 900),
        };
        frame.bgra[400 * 900 * 4 - 4..].copy_from_slice(&marker);

        let viewport = PinViewport::new(frame, &monitor);
        let image_bounds = viewport.frame.bounds;
        let screen_rect = viewport.screen_rect;
        let mut session = CaptureSession::new(
            CapturedFrame {
                bounds: monitor.bounds,
                bgra: vec![0; 320 * 240 * 4],
            },
            vec![monitor],
            Vec::new(),
            PhysicalPoint::new(screen_rect.x + 10, screen_rect.y + 10),
        );
        session.pin_image_bounds = Some(image_bounds);
        session.selection = Some(screen_rect);
        viewport.copy_visible_pixels(&mut session.snapshot, screen_rect);
        let mut state = SharedState {
            controller: HWND::default(),
            session,
            pin_viewport: Some(viewport),
            windows: Vec::new(),
            self_invalidated: Vec::new(),
            force_full_blit: Vec::new(),
            render_epoch: 0,
            outcome: None,
            snap_cancel: Arc::new(AtomicBool::new(false)),
            pending_elements: Arc::new(Mutex::new(None)),
            qr_epoch: 0,
            pending_qr: Arc::new(Mutex::new(None)),
            shutter: None,
            animator: ToolbarAnimator::new(false, 1.0),
            snip_animator: None,
            snip_scale: 1.0,
            pressed_snip: None,
            time_period_active: false,
            glass_effect: false,
            anim_timer_running: false,
            frame_driver: None,
            dwm_frame_unavailable: false,
            last_anim_rect: None,
            snip_bar_hwnd: None,
        };

        let start = state.session.cursor;
        state.session.canvas.toggle_tool(ToolKind::Pen);
        state.session.canvas.set_color(Rgba::new(255, 0, 0, 255));
        state.session.on_left_down(start);
        state
            .session
            .on_left_up(PhysicalPoint::new(start.x + 16, start.y));

        state.scroll_pin_view(i32::MAX, i32::MAX);
        let view = state.session.selection.unwrap();
        assert_eq!(view.right(), image_bounds.right());
        assert_eq!(view.bottom(), image_bounds.bottom());
        assert_eq!(
            state
                .session
                .snapshot
                .pixel_at_global(PhysicalPoint::new(view.right() - 1, view.bottom() - 1)),
            Some(Rgba::from_bgra(marker))
        );
        let end = PhysicalPoint::new(view.right() - 32, view.bottom() - 8);
        state.session.on_left_down(end);
        state
            .session
            .on_left_up(PhysicalPoint::new(end.x + 16, end.y));
        assert!(
            matches!(state.session.confirm_copy(), Some(CaptureOutcome::CopyImage(rect)) if rect == image_bounds)
        );

        let mut exported = state.pin_viewport.take().unwrap().frame;
        state.session.canvas.composite_onto_frame(&mut exported);
        assert_eq!(exported.bounds, image_bounds);
        for point in [start, end] {
            let color = exported
                .pixel_at_global(PhysicalPoint::new(point.x + 8, point.y))
                .unwrap();
            assert!(color.g < 200, "missing pen stroke at {point:?}");
        }
        assert_eq!(exported.bgra[exported.bgra.len() - 4..], marker);
    }
}

#[cfg(test)]
mod frame_pacing_tests {
    use super::*;
    use std::cell::RefCell;
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, EndPaint, GetDC, InvalidateRect, ReleaseDC, UpdateWindow, BITMAPINFO,
        BITMAPINFOHEADER, PAINTSTRUCT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, RegisterClassW, TranslateMessage, CS_HREDRAW, CS_VREDRAW,
        MSG, PM_REMOVE, SW_SHOW, WNDCLASSW, WS_OVERLAPPED,
    };

    struct BenchFrame {
        t: Instant,
        render_ms: f64,
    }

    struct BenchState {
        back_dc: HDC,
        back_bmp: HBITMAP,
        prev_obj: windows::Win32::Graphics::Gdi::HGDIOBJ,
        bgra: Vec<u8>,
        session: CaptureSession,
        cache: MonitorCache,
        render_state: MonitorRenderState,
        glass_cache: GlassCache,
        fonts: FontSet,
        animator: SnipAnimator,
        base_bar: crate::session::SystemSnipLayout,
        theme: ToolbarTheme,
        cursor: PhysicalPoint,
        frames: Vec<BenchFrame>,
    }

    thread_local! {
        static BENCH: RefCell<Option<BenchState>> = const { RefCell::new(None) };
        static BENCH_PENDING: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    }

    unsafe extern "system" fn bench_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_APP_FRAME => {
                BENCH_PENDING.with(|p| {
                    if let Some(flag) = p.borrow().as_ref() {
                        flag.store(false, Ordering::Relaxed);
                    }
                });
                unsafe {
                    let _ = InvalidateRect(hwnd, None, false);
                    let _ = UpdateWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                BENCH.with(|slot| {
                    if let Ok(mut g) = slot.try_borrow_mut() {
                        if let Some(st) = g.as_mut() {
                            let (f, _) =
                                st.animator
                                    .sample_live(&st.base_bar, &st.theme, st.cursor, None);
                            let t0 = Instant::now();
                            let out = render_monitor_incremental(
                                &st.session,
                                &st.session.monitors[0],
                                &st.cache,
                                &mut st.bgra,
                                &mut st.render_state,
                                RenderVisuals {
                                    glass: true,
                                    motion: None,
                                    snip: Some(f),
                                    shutter_alpha: None,
                                    snip_bar_external: false,
                                },
                                &st.glass_cache,
                            );
                            let ms = t0.elapsed().as_secs_f64() * 1000.0;
                            st.fonts.draw_runs(st.back_dc, &out.texts);
                            let _ = BitBlt(hdc, 0, 0, 1920, 1080, st.back_dc, 0, 0, SRCCOPY);
                            st.frames.push(BenchFrame {
                                t: Instant::now(),
                                render_ms: ms,
                            });
                        }
                    }
                });
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    #[test]
    #[ignore = "snip lens frame interval benchmark run explicitly on Wine/Windows"]
    fn snip_lens_frame_interval_benchmark() {
        unsafe {
            let _ = timeBeginPeriod(1);
            let hinst = GetModuleHandleW(None).unwrap();
            let class = w!("RustPin.FramePacingBench");
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(bench_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: class,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                Default::default(),
                class,
                w!("frame bench"),
                WS_OVERLAPPED,
                0,
                0,
                1920,
                1080,
                None,
                None,
                hinst,
                None,
            )
            .unwrap();
            let _ = ShowWindow(hwnd, SW_SHOW);

            let monitor = MonitorInfo {
                id: 0,
                name: "bench".into(),
                bounds: PhysicalRect::new(0, 0, 1920, 1080),
                dpi: 96,
                is_primary: true,
            };
            let frame = CapturedFrame {
                bounds: monitor.bounds,
                bgra: vec![0x80; 1920 * 1080 * 4],
            };
            let mut session = CaptureSession::new(
                frame,
                vec![monitor],
                Vec::new(),
                PhysicalPoint::new(960, 36),
            );
            session.begin_system_snip();
            let base_bar = session.system_snip_layout().unwrap();
            let theme = ToolbarTheme::for_scale(1.0);

            let screen_dc = GetDC(None);
            let mem_dc = CreateCompatibleDC(screen_dc);
            let mut bits = std::ptr::null_mut();
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: 1920,
                    biHeight: -1080,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let bmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let prev_obj = SelectObject(mem_dc, bmp);
            let cache = MonitorCache::build(&session.snapshot, &session.monitors[0]);
            let anim = SnipAnimator::new(true, &base_bar, &theme, session.cursor, 1.30, 0.671);
            BENCH.with(|slot| {
                *slot.borrow_mut() = Some(BenchState {
                    back_dc: mem_dc,
                    back_bmp: bmp,
                    prev_obj,
                    bgra: vec![0u8; 1920 * 1080 * 4],
                    session,
                    cache,
                    render_state: MonitorRenderState::default(),
                    glass_cache: GlassCache::default(),
                    fonts: FontSet::new(1.0),
                    animator: anim,
                    base_bar,
                    theme,
                    cursor: PhysicalPoint::new(960, 36),
                    frames: Vec::new(),
                });
            });

            let stop = Arc::new(AtomicBool::new(false));
            let pending = Arc::new(AtomicBool::new(false));
            let failed = Arc::new(AtomicBool::new(false));
            BENCH_PENDING.with(|p| *p.borrow_mut() = Some(Arc::clone(&pending)));
            let (s2, p2, f2) = (Arc::clone(&stop), Arc::clone(&pending), Arc::clone(&failed));
            let hwnd_raw = hwnd.0 as isize;
            let handle = std::thread::spawn(move || frame_driver_loop(hwnd_raw, &s2, &p2, &f2));

            let start = Instant::now();
            let bar = BENCH.with(|s| {
                let g = s.borrow();
                let b = &g.as_ref().unwrap().base_bar;
                crate::session::SystemSnipLayout {
                    rect: b.rect,
                    buttons: b.buttons,
                    selected: b.selected,
                }
            });
            let mut msg = MSG::default();
            while start.elapsed().as_secs_f64() < 2.05 {
                let t = start.elapsed().as_secs_f64();
                let phase = ((t * 3.0).sin() * 0.5 + 0.5) as f32;
                let cx = bar.rect.x + 20 + (phase * (bar.rect.width as f32 - 40.0)) as i32;
                let cy = bar.rect.y + bar.rect.height as i32 / 2;
                BENCH.with(|s| {
                    if let Ok(mut g) = s.try_borrow_mut() {
                        if let Some(st) = g.as_mut() {
                            st.cursor = PhysicalPoint::new(cx, cy);
                        }
                    }
                });
                while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            stop.store(true, Ordering::Relaxed);
            let _ = handle.join();

            let (intervals_raw, renders, failed_flag) = BENCH.with(|s| {
                let g = s.borrow();
                let st = g.as_ref().unwrap();
                let times: Vec<Instant> = st
                    .frames
                    .iter()
                    .filter(|f| {
                        f.t >= start + Duration::from_millis(150)
                            && f.t <= start + Duration::from_millis(2000)
                    })
                    .map(|f| f.t)
                    .collect();
                let intervals: Vec<f64> = times
                    .windows(2)
                    .map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0)
                    .collect();
                let renders: Vec<f64> = st.frames.iter().map(|f| f.render_ms).collect();
                (intervals, renders, failed.load(Ordering::Relaxed))
            });
            let mut intervals = intervals_raw;
            intervals.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let mean = intervals.iter().sum::<f64>() / intervals.len().max(1) as f64;
            let max = intervals.last().copied().unwrap_or(0.0);
            let long_frames = intervals.iter().filter(|v| **v > 33.0).count();
            let r_avg = renders.iter().sum::<f64>() / renders.len().max(1) as f64;
            let mut r_sorted = renders;
            r_sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let r_p95 = r_sorted
                .get((r_sorted.len() as f32 * 0.95) as usize)
                .copied()
                .unwrap_or(0.0);
            println!(
                "SNIP_FRAME_BENCH frames={} mean_interval_ms={:.3} max_interval_ms={:.3} over_33ms={} render_avg_ms={:.3} render_p95_ms={:.3} dwm_failed={}",
                intervals.len(), mean, max, long_frames, r_avg, r_p95, failed_flag
            );

            BENCH.with(|s| {
                let mut g = s.borrow_mut();
                if let Some(st) = g.take() {
                    let _ = SelectObject(st.back_dc, st.prev_obj);
                    let _ = DeleteObject(st.back_bmp);
                    let _ = DeleteDC(st.back_dc);
                }
            });
            ReleaseDC(None, screen_dc);
            let _ = DestroyWindow(hwnd);
            let _ = timeEndPeriod(1);
        }
    }
}
