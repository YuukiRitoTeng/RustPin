//! 桌面悬浮贴图窗口模块。
//!
//! 采用 Win32 逐像素透明分层窗口（`UpdateLayeredWindow` + 预乘 BGRA）渲染：
//! - 默认采用紧贴截图边缘的 `1px` 主题色边框和柔和光晕，
//!   零多余白边留白，在深色代码编辑器与浅色网页上均能清晰浮出原画面，
//!   同时保证复制/保存/OCR/二次标注始终输出 100% 原始像素；
//! - 支持滚轮平滑缩放（20%–500%）、右键菜单或 `Ctrl+滚轮` 调透明度、右键旋转/镜像/折叠/置顶/鼠标穿透，
//!   以及与设置中心联动的「外观风格 / 双击行为 / 默认置顶」偏好配置。

use std::cell::RefCell;
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Once;

use rustpin_core::pin_compose::{self, aspect_min_display_size, PinChromeColors, PinChromeMetrics};
#[cfg(test)]
use rustpin_core::pin_compose::{alpha_blend_over, sample_box_bgra, should_use_box_downscale};
use rustpin_core::{CapturedFrame, PhysicalPoint, PhysicalRect, Rgba};
use rustpin_platform::{
    read_clipboard_content, save_png_with_dialog, write_image_to_clipboard,
    write_text_to_clipboard, ClipboardContent,
};
use tracing::{error, info};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateSolidBrush, DeleteDC, DeleteObject, FillRect,
    GetDC, ReleaseDC, SelectObject, SetStretchBltMode, StretchBlt, AC_SRC_ALPHA, AC_SRC_OVER,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, COLORONCOLOR, DIB_RGB_COLORS, HALFTONE,
    HBITMAP, HDC, HGDIOBJ, SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, VK_CONTROL, VK_ESCAPE, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetCursorPos, GetWindowLongPtrW, GetWindowLongW, GetWindowRect, IsWindow, IsWindowVisible,
    KillTimer, LoadCursorW, PostMessageW, RegisterClassW, SendMessageW, SetForegroundWindow,
    SetTimer, SetWindowLongPtrW, SetWindowLongW, SetWindowPos, ShowWindow, TrackPopupMenu,
    UpdateLayeredWindow, CS_DBLCLKS, GWLP_USERDATA, GWL_EXSTYLE, HMENU, HTCAPTION, HTCLIENT,
    HTTRANSPARENT, HWND_NOTOPMOST, HWND_TOPMOST, IDC_SIZEALL, MF_CHECKED, MF_POPUP, MF_SEPARATOR,
    MF_STRING, MF_UNCHECKED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_SHOW, SW_SHOWNA,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, ULW_ALPHA, WM_ERASEBKGND,
    WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCDESTROY,
    WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_RBUTTONUP, WM_TIMER, WM_USER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::floating_ui::{scale_for_point, track_mouse_leave, WM_MOUSELEAVE};
use crate::text::{draw_multiline_text, measure_multiline_text};
use crate::theme::{ACCENT, ACCENT_ON_DARK, FLOATING_BG, TEXT_HINT, TEXT_SECONDARY, TOOLBAR_ICON};

pub const WM_PIN_ANNOTATE: u32 = WM_USER + 205;

const PIN_CLASS: PCWSTR = w!("RustPin.PinWindow");
const MAX_HISTORY: usize = 16;
const THUMBNAIL_MAX_PX: i32 = 84;
const TIMER_WHEEL_SETTLE: usize = 92;
const WM_PIN_WHEEL_PAINT: u32 = WM_USER + 209;
const WHEEL_SETTLE_MS: u32 = 120;

const CMD_PIN_COPY: u32 = 2001;
const CMD_PIN_SAVE: u32 = 2002;
const CMD_PIN_OCR: u32 = 2003;
const CMD_PIN_QR: u32 = 2016;
const CMD_PIN_ANNOTATE: u32 = 2015;
const CMD_PIN_ROTATE_CW: u32 = 2004;
const CMD_PIN_ROTATE_CCW: u32 = 2005;
const CMD_PIN_FLIP_H: u32 = 2006;
const CMD_PIN_FLIP_V: u32 = 2007;
const CMD_PIN_RESET_VIEW: u32 = 2008;
const CMD_PIN_TOPMOST: u32 = 2009;
const CMD_PIN_COLLAPSE: u32 = 2010;
const CMD_PIN_CLICK_THROUGH: u32 = 2011;
const CMD_PIN_RESTORE_LAST: u32 = 2012;
const CMD_PIN_HIDE_ALL: u32 = 2013;
const CMD_PIN_CLOSE: u32 = 2014;
const CMD_PIN_OPACITY_BASE: u32 = 2100;
const MIN_PIN_OPACITY: u8 = 20;
const MAX_PIN_OPACITY: u8 = 100;
const PIN_OPACITY_STEP: u8 = 10;

static REGISTER_PIN_CLASS: Once = Once::new();
static CONTROLLER_HWND: AtomicIsize = AtomicIsize::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PinDoubleClick {
    Close,
    Reset,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PinPrefs {
    elevated_card: bool,
    double_click: PinDoubleClick,
    default_topmost: bool,
}

impl Default for PinPrefs {
    fn default() -> Self {
        Self {
            elevated_card: true,
            double_click: PinDoubleClick::Close,
            default_topmost: true,
        }
    }
}

/// 绑定主控制器窗口句柄，供贴图发起「二次标注」消息通知。
pub fn set_controller_hwnd(hwnd: HWND) {
    CONTROLLER_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
}

/// 同步设置中心的贴图偏好（外观卡片背景、双击行为、默认置顶），并实时刷新所有已打开的贴图外观。
pub fn apply_pin_preferences(card_style: &str, double_click: &str, default_topmost: bool) {
    let next = PinPrefs {
        elevated_card: card_style != "minimal",
        double_click: match double_click {
            "reset" => PinDoubleClick::Reset,
            "none" => PinDoubleClick::None,
            _ => PinDoubleClick::Close,
        },
        default_topmost,
    };
    let prev = PIN_PREFS.with(|slot| {
        let mut guard = slot.borrow_mut();
        let old = *guard;
        *guard = next;
        old
    });

    if prev.elevated_card != next.elevated_card {
        let hwnds: Vec<HWND> = ACTIVE_PINS.with(|v| v.borrow().clone());
        for hwnd in hwnds {
            unsafe {
                if !IsWindow(hwnd).as_bool() {
                    continue;
                }
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PinState;
                if ptr.is_null() {
                    continue;
                }
                let state = &mut *ptr;
                let old_m = PinChromeMetrics::for_style(state.elevated_card);
                let new_m = PinChromeMetrics::for_style(next.elevated_card);
                let mut rc = RECT::default();
                let next_pos = if GetWindowRect(hwnd, &mut rc).is_ok() {
                    let img_x = rc.left + old_m.img_offset_x();
                    let img_y = rc.top + old_m.img_offset_y();
                    Some(POINT {
                        x: img_x - new_m.img_offset_x(),
                        y: img_y - new_m.img_offset_y(),
                    })
                } else {
                    None
                };
                state.elevated_card = next.elevated_card;
                present_layered_pin(hwnd, state, next_pos);
            }
        }
    }
}

/// 用二次标注后的新图像原位更新贴图；窗口已关闭时归还待显示的图像。
pub fn replace_pin_frame(hwnd: HWND, new_frame: CapturedFrame) -> Result<(), CapturedFrame> {
    unsafe {
        if !IsWindow(hwnd).as_bool() {
            return Err(new_frame);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PinState;
        if ptr.is_null() {
            return Err(new_frame);
        }
        let state = &mut *ptr;
        state.frame = new_frame;
        state.note_frame_pixels_changed();
        if !state.collapsed {
            resize_centered(hwnd, state);
        } else {
            present_layered_pin(hwnd, state, None);
        }
        let _ = ShowWindow(hwnd, SW_SHOWNA);
        Ok(())
    }
}

/// 已关闭贴图的 PNG 压缩归档（较未压缩 BGRA 节省 10×–30× 常驻内存）。
struct ArchivedPin {
    origin: PhysicalPoint,
    png_bytes: Vec<u8>,
}

thread_local! {
    static ACTIVE_PINS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
    static CLOSED_HISTORY: RefCell<Vec<ArchivedPin>> = const { RefCell::new(Vec::new()) };
    static CLICK_THROUGH_HWNDS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
    static PIN_PREFS: RefCell<PinPrefs> = RefCell::new(PinPrefs::default());
}

/// 返回当前处于打开状态的贴图窗口数量（供空闲内存回收判断）。
pub fn active_pin_count() -> usize {
    ACTIVE_PINS.with(|v| v.borrow().len())
}

struct ChromeCacheEntry {
    img_w: i32,
    img_h: i32,
    elevated_card: bool,
    topmost: bool,
    hovered: bool,
    bgra: Vec<u8>,
}

struct SourceDib {
    dc: HDC,
    bmp: HBITMAP,
    prev: HGDIOBJ,
}

impl SourceDib {
    unsafe fn from_frame(frame: &CapturedFrame) -> Option<Self> {
        let bmi = pin_bitmap_info(frame.width() as i32, frame.height() as i32);
        let screen_dc = GetDC(HWND::default());
        let dc = CreateCompatibleDC(screen_dc);
        let mut bits = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            let _ = ReleaseDC(HWND::default(), screen_dc);
            return None;
        };
        let prev = SelectObject(dc, bmp);
        std::ptr::copy_nonoverlapping(frame.bgra.as_ptr(), bits as *mut u8, frame.bgra.len());
        let _ = ReleaseDC(HWND::default(), screen_dc);
        Some(Self { dc, bmp, prev })
    }
}

impl Drop for SourceDib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.prev);
            let _ = DeleteObject(self.bmp);
            let _ = DeleteDC(self.dc);
        }
    }
}

struct SourceDibEntry {
    gen: u64,
    dib: SourceDib,
}

struct PinState {
    frame: CapturedFrame,
    frame_gen: u64,
    frame_opaque: bool,
    scale: f32,
    opacity: u8,
    collapsed: bool,
    topmost: bool,
    elevated_card: bool,
    hovered: bool,
    tracking_mouse: bool,
    wheel_present_queued: bool,
    wheel_cursor: (i32, i32),
    chrome_cache: std::cell::RefCell<Option<ChromeCacheEntry>>,
    src_cache: std::cell::RefCell<Option<SourceDibEntry>>,
}

impl PinState {
    fn new(frame: CapturedFrame, prefs: PinPrefs) -> Self {
        let frame_opaque = frame_is_opaque(&frame);
        Self {
            frame,
            frame_gen: 0,
            frame_opaque,
            scale: 1.0,
            opacity: MAX_PIN_OPACITY,
            collapsed: false,
            topmost: prefs.default_topmost,
            elevated_card: prefs.elevated_card,
            hovered: false,
            tracking_mouse: false,
            wheel_present_queued: false,
            wheel_cursor: (0, 0),
            chrome_cache: std::cell::RefCell::new(None),
            src_cache: std::cell::RefCell::new(None),
        }
    }

    fn note_frame_pixels_changed(&mut self) {
        self.frame_gen = self.frame_gen.wrapping_add(1);
        self.frame_opaque = frame_is_opaque(&self.frame);
    }

    fn display_image_size(&self) -> (i32, i32) {
        self.display_image_size_at(self.scale)
    }

    fn display_image_size_at(&self, scale: f32) -> (i32, i32) {
        let fw = self.frame.width() as f32;
        let fh = self.frame.height() as f32;
        if self.collapsed {
            let ratio = (THUMBNAIL_MAX_PX as f32 / fw.max(fh)).min(1.0);
            aspect_min_display_size(fw * ratio, fh * ratio, 24.0, THUMBNAIL_MAX_PX as f32)
        } else {
            let w0 = fw * scale;
            let h0 = fh * scale;
            aspect_min_display_size(w0, h0, 24.0, (w0.max(h0) * 4.0).max(1920.0))
        }
    }

    fn metrics(&self) -> PinChromeMetrics {
        PinChromeMetrics::for_style(self.elevated_card)
    }
}

fn frame_is_opaque(frame: &CapturedFrame) -> bool {
    frame.bgra.as_chunks::<4>().0.iter().all(|px| px[3] == 255)
}

fn pin_bitmap_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// 创建独立悬浮贴图窗口（默认采用柔和阴影与浅珠光卡片底座，清晰区分原画面）。
const PIN_MAX_SOURCE_W: u32 = 16384;
const PIN_MAX_SOURCE_H: u32 = 65535;
const PIN_MAX_SOURCE_BYTES: u64 = 1024 * 1024 * 1024;

pub(crate) fn frame_too_large_for_pin(frame: &CapturedFrame) -> bool {
    let w = frame.width();
    let h = frame.height();
    w == 0
        || h == 0
        || w > PIN_MAX_SOURCE_W
        || h > PIN_MAX_SOURCE_H
        || (w as u64) * (h as u64) * 4 > PIN_MAX_SOURCE_BYTES
}

pub fn spawn_pin_window(frame: CapturedFrame) -> Result<(), windows::core::Error> {
    if frame_too_large_for_pin(&frame) {
        crate::toast::show_pill_toast("图片过大，无法贴图".to_string());
        return Err(windows::core::Error::from_win32());
    }
    register_pin_class();

    let prefs = PIN_PREFS.with(|slot| *slot.borrow());
    let metrics = PinChromeMetrics::for_style(prefs.elevated_card);
    let hinstance = unsafe { GetModuleHandleW(None)? };
    let b = frame.bounds;
    let init_x = b.x - metrics.img_offset_x();
    let init_y = b.y - metrics.img_offset_y();
    let init_w = metrics.total_w(b.width as i32);
    let init_h = metrics.total_h(b.height as i32);

    let state = Box::new(PinState::new(frame, prefs));
    let state_ptr = Box::into_raw(state);

    let ex_style = if prefs.default_topmost {
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED
    } else {
        WS_EX_TOOLWINDOW | WS_EX_LAYERED
    };

    let hwnd = match unsafe {
        CreateWindowExW(
            ex_style,
            PIN_CLASS,
            w!("RustPin"),
            WS_POPUP,
            init_x,
            init_y,
            init_w,
            init_h,
            None,
            None,
            hinstance,
            None,
        )
    } {
        Ok(h) => h,
        Err(err) => {
            unsafe { drop(Box::from_raw(state_ptr)) };
            return Err(err);
        }
    };

    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        present_layered_pin(
            hwnd,
            &*state_ptr,
            Some(POINT {
                x: init_x,
                y: init_y,
            }),
        );
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    ACTIVE_PINS.with(|v| v.borrow_mut().push(hwnd));

    Ok(())
}

/// 将剪贴板中的图片、纯文本或 HEX 颜色值一键贴图到当前鼠标位置。
pub fn pin_from_clipboard() -> Result<bool, windows::core::Error> {
    let content = match read_clipboard_content() {
        Ok(Some(c)) => c,
        Ok(None) => return Ok(false),
        Err(err) => {
            error!("failed to read clipboard for pin: {err}");
            return Ok(false);
        }
    };

    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let card_scale = scale_for_point(PhysicalPoint::new(pt.x, pt.y));
    let mut frame = match content {
        ClipboardContent::Image(f) => f,
        ClipboardContent::Text(text) => {
            if let Some(color) = parse_hex_color(text.trim()) {
                render_color_card(color, card_scale)
            } else {
                render_text_card(text.trim(), card_scale)
            }
        }
    };
    frame.bounds.x = pt.x - (frame.width() as i32) / 2;
    frame.bounds.y = pt.y - (frame.height() as i32) / 2;
    spawn_pin_window(frame)?;
    Ok(true)
}

/// 恢复最近一次关闭的贴图窗口。
pub fn restore_last_pin() -> Result<bool, windows::core::Error> {
    let last = CLOSED_HISTORY.with(|h| h.borrow_mut().pop());
    match last.and_then(|a| CapturedFrame::decode_png(a.origin, &a.png_bytes)) {
        Some(frame) => {
            spawn_pin_window(frame)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// 解除所有处于鼠标穿透状态的贴图窗口。
pub fn disable_all_click_through() {
    let hwnds: Vec<HWND> = CLICK_THROUGH_HWNDS.with(|v| std::mem::take(&mut *v.borrow_mut()));
    for hwnd in hwnds {
        unsafe {
            if !IsWindow(hwnd).as_bool() {
                continue;
            }
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (ex & WS_EX_TRANSPARENT.0) != 0 {
                SetWindowLongW(hwnd, GWL_EXSTYLE, (ex & !WS_EX_TRANSPARENT.0) as i32);
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PinState;
                if !ptr.is_null() {
                    present_layered_pin(hwnd, &*ptr, None);
                }
            }
        }
    }
}

/// 当前所有活动贴图是否均处于隐藏状态。
/// 当前桌面上是否有打开的贴图窗口（用于更新/退出前提示未保存风险）。
pub fn has_open_pins() -> bool {
    ACTIVE_PINS.with(|v| v.try_borrow().map(|list| !list.is_empty()).unwrap_or(false))
}

pub fn are_pins_hidden() -> bool {
    ACTIVE_PINS.with(|v| {
        let pins = v.borrow();
        !pins.is_empty()
            && pins
                .iter()
                .all(|&h| unsafe { !IsWindowVisible(h).as_bool() })
    })
}

/// 一键隐藏或恢复当前所有桌面贴图窗口（任意贴图可见时全部隐藏，否则全部恢复）。
pub fn toggle_all_pins_visibility() -> bool {
    let hwnds: Vec<HWND> = ACTIVE_PINS.with(|v| v.borrow().clone());
    if hwnds.is_empty() {
        return false;
    }
    let any_visible = hwnds
        .iter()
        .any(|&h| unsafe { IsWindowVisible(h).as_bool() });
    let cmd = if any_visible { SW_HIDE } else { SW_SHOWNA };
    for hwnd in hwnds {
        unsafe {
            let _ = ShowWindow(hwnd, cmd);
        }
    }
    any_visible
}

fn register_pin_class() {
    REGISTER_PIN_CLASS.call_once(|| unsafe {
        let Ok(hinstance) = GetModuleHandleW(None) else {
            return;
        };
        let cursor = LoadCursorW(None, IDC_SIZEALL).unwrap_or_default();
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(pin_wnd_proc),
            hInstance: hinstance.into(),
            hCursor: cursor,
            lpszClassName: PIN_CLASS,
            ..Default::default()
        };
        RegisterClassW(&wc);
    });
}

unsafe extern "system" fn pin_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PinState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    if msg == WM_RBUTTONUP {
        show_pin_context_menu(hwnd, ptr);
        return LRESULT(0);
    }
    let state = &mut *ptr;

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_NCHITTEST => {
            // 外围柔和投影区透明穿透，仅在贴图卡片本体内响应悬停与拖拽。
            let gx = (lparam.0 & 0xFFFF) as i16 as i32;
            let gy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut rc = RECT::default();
            if GetWindowRect(hwnd, &mut rc).is_ok() {
                let lx = gx - rc.left;
                let ly = gy - rc.top;
                let m = state.metrics();
                let (img_w, img_h) = state.display_image_size();
                let card_x1 = m.shadow_x + img_w + m.mat_pad * 2;
                let card_y1 = m.shadow_top + img_h + m.mat_pad * 2;
                if lx >= m.shadow_x && lx < card_x1 && ly >= m.shadow_top && ly < card_y1 {
                    return LRESULT(HTCLIENT as isize);
                }
                return LRESULT(HTTRANSPARENT as isize);
            }
            LRESULT(HTCLIENT as isize)
        }
        WM_MOUSEMOVE => {
            if !state.tracking_mouse {
                track_mouse_leave(hwnd);
                state.tracking_mouse = true;
            }
            if !state.hovered {
                state.hovered = true;
                present_layered_pin(hwnd, state, None);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            state.tracking_mouse = false;
            if state.hovered {
                state.hovered = false;
                present_layered_pin(hwnd, state, None);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let _ = ReleaseCapture();
            SendMessageW(
                hwnd,
                WM_NCLBUTTONDOWN,
                WPARAM(HTCAPTION as usize),
                LPARAM(0),
            );
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let action = PIN_PREFS.with(|slot| slot.borrow().double_click);
            match action {
                PinDoubleClick::Close => {
                    let _ = DestroyWindow(hwnd);
                }
                PinDoubleClick::Reset => {
                    reset_pin_view(hwnd, state);
                }
                PinDoubleClick::None => {}
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_WHEEL_SETTLE => {
            let _ = KillTimer(hwnd, TIMER_WHEEL_SETTLE);
            present_layered_pin(hwnd, state, None);
            LRESULT(0)
        }
        WM_PIN_WHEEL_PAINT => {
            state.wheel_present_queued = false;
            let (gx, gy) = state.wheel_cursor;
            let m = state.metrics();
            let mut rc = RECT::default();
            let pos = if GetWindowRect(hwnd, &mut rc).is_ok() {
                let chrome_w = (m.shadow_x + m.mat_pad) * 2;
                let chrome_h = m.shadow_top + m.shadow_bottom + m.mat_pad * 2;
                let cur_img_w = ((rc.right - rc.left - chrome_w).max(1)) as f32;
                let cur_img_h = ((rc.bottom - rc.top - chrome_h).max(1)) as f32;
                let u = (gx as f32 - (rc.left + m.img_offset_x()) as f32) / cur_img_w;
                let v = (gy as f32 - (rc.top + m.img_offset_y()) as f32) / cur_img_h;
                let (img_w, img_h) = state.display_image_size();
                Some(POINT {
                    x: gx - (u * img_w as f32).round() as i32 - m.img_offset_x(),
                    y: gy - (v * img_h as f32).round() as i32 - m.img_offset_y(),
                })
            } else {
                None
            };
            present_layered_pin_mode(hwnd, state, pos, false);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            if delta == 0 {
                return LRESULT(0);
            }
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            if ctrl {
                let opacity = if delta > 0 {
                    (state.opacity + PIN_OPACITY_STEP).min(MAX_PIN_OPACITY)
                } else {
                    (state.opacity - PIN_OPACITY_STEP).max(MIN_PIN_OPACITY)
                };
                set_pin_opacity(hwnd, state, opacity);
            } else if !state.collapsed {
                let factor = if delta > 0 { 1.1 } else { 1.0 / 1.1 };
                state.scale = (state.scale * factor).clamp(0.2, 5.0);
                let gx = (lparam.0 & 0xFFFF) as i16 as i32;
                let gy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                state.wheel_cursor = (gx, gy);
                let _ = KillTimer(hwnd, TIMER_WHEEL_SETTLE);
                SetTimer(hwnd, TIMER_WHEEL_SETTLE, WHEEL_SETTLE_MS, None);
                if !state.wheel_present_queued {
                    state.wheel_present_queued = true;
                    let _ = PostMessageW(hwnd, WM_PIN_WHEEL_PAINT, WPARAM(0), LPARAM(0));
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
            match vk {
                x if x == VK_ESCAPE.0 => {
                    let _ = DestroyWindow(hwnd);
                }
                x if x == b'C' as u16 && ctrl => copy_pin(state),
                x if x == b'S' as u16 && ctrl => save_pin(hwnd, state),
                x if x == b'T' as u16 && !ctrl => ocr_pin(state),
                x if x == b'Q' as u16 && !ctrl => scan_pin_qr(state),
                x if x == b'E' as u16 && !ctrl => request_annotate_pin(hwnd, state),
                x if x == b'R' as u16 && shift => rotate_pin_ccw(hwnd, state),
                x if x == b'R' as u16 => rotate_pin_cw(hwnd, state),
                x if x == b'H' as u16 => flip_pin_horizontal(hwnd, state),
                x if x == b'V' as u16 => flip_pin_vertical(hwnd, state),
                x if x == b'0' as u16 => reset_pin_view(hwnd, state),
                _ => {}
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let _ = KillTimer(hwnd, TIMER_WHEEL_SETTLE);
            let m = state.metrics();
            let mut rc = RECT::default();
            if GetWindowRect(hwnd, &mut rc).is_ok() {
                state.frame.bounds.x = rc.left + m.img_offset_x();
                state.frame.bounds.y = rc.top + m.img_offset_y();
            }
            if let Ok(png_bytes) = state.frame.encode_png() {
                let archived = ArchivedPin {
                    origin: PhysicalPoint::new(state.frame.bounds.x, state.frame.bounds.y),
                    png_bytes,
                };
                CLOSED_HISTORY.with(|h| {
                    let mut hist = h.borrow_mut();
                    if hist.len() >= MAX_HISTORY {
                        hist.remove(0);
                    }
                    hist.push(archived);
                });
            }
            ACTIVE_PINS.with(|v| v.borrow_mut().retain(|&h| h != hwnd));
            CLICK_THROUGH_HWNDS.with(|v| v.borrow_mut().retain(|&h| h != hwnd));

            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            crate::memory::reclaim_after_transient_close();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn show_pin_context_menu(hwnd: HWND, ptr: *mut PinState) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };

    let (collapsed, topmost, opacity) = {
        let state = &*ptr;
        (state.collapsed, state.topmost, state.opacity)
    };
    let collapse_label = if collapsed {
        w!("展开原尺寸")
    } else {
        w!("折叠为缩略图")
    };
    let topmost_flag = if topmost {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING | MF_UNCHECKED
    };

    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_PIN_COPY as usize,
        w!("复制图片 (Ctrl+C)"),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_PIN_SAVE as usize,
        w!("保存为 PNG (Ctrl+S)"),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_PIN_OCR as usize,
        w!("识别文字 / 翻译 (T)"),
    );
    let _ = AppendMenuW(menu, MF_STRING, CMD_PIN_QR as usize, w!("识别二维码 (Q)"));
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_PIN_ANNOTATE as usize,
        w!("编辑标注 (E)"),
    );
    append_image_processing_menu(menu, opacity);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, topmost_flag, CMD_PIN_TOPMOST as usize, w!("窗口置顶"));
    let _ = AppendMenuW(menu, MF_STRING, CMD_PIN_COLLAPSE as usize, collapse_label);
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_PIN_CLICK_THROUGH as usize,
        w!("鼠标穿透 (托盘可恢复)"),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let has_history = CLOSED_HISTORY.with(|h| !h.borrow().is_empty());
    if has_history {
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_PIN_RESTORE_LAST as usize,
            w!("恢复上次关闭的贴图"),
        );
    }
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_PIN_HIDE_ALL as usize,
        w!("隐藏全部贴图"),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_PIN_CLOSE as usize,
        w!("关闭贴图 (Esc)"),
    );

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    )
    .0 as u32;
    let _ = DestroyMenu(menu);

    // 菜单的消息循环可能关闭贴图，处理命令前确认原窗口状态仍然有效。
    if cmd == 0 || GetWindowLongPtrW(hwnd, GWLP_USERDATA) != ptr as isize {
        return;
    }
    let state = &mut *ptr;
    match cmd {
        cmd if (CMD_PIN_OPACITY_BASE + u32::from(MIN_PIN_OPACITY)
            ..=CMD_PIN_OPACITY_BASE + u32::from(MAX_PIN_OPACITY))
            .contains(&cmd) =>
        {
            set_pin_opacity(hwnd, state, (cmd - CMD_PIN_OPACITY_BASE) as u8);
        }
        CMD_PIN_COPY => copy_pin(state),
        CMD_PIN_SAVE => save_pin(hwnd, state),
        CMD_PIN_OCR => ocr_pin(state),
        CMD_PIN_QR => scan_pin_qr(state),
        CMD_PIN_ANNOTATE => request_annotate_pin(hwnd, state),
        CMD_PIN_ROTATE_CW => rotate_pin_cw(hwnd, state),
        CMD_PIN_ROTATE_CCW => rotate_pin_ccw(hwnd, state),
        CMD_PIN_FLIP_H => flip_pin_horizontal(hwnd, state),
        CMD_PIN_FLIP_V => flip_pin_vertical(hwnd, state),
        CMD_PIN_RESET_VIEW => reset_pin_view(hwnd, state),
        CMD_PIN_TOPMOST => toggle_pin_topmost(hwnd, state),
        CMD_PIN_COLLAPSE => toggle_collapse(hwnd, state),
        CMD_PIN_CLICK_THROUGH => enable_click_through(hwnd, state),
        CMD_PIN_RESTORE_LAST => {
            let _ = restore_last_pin();
        }
        CMD_PIN_HIDE_ALL => {
            let _ = toggle_all_pins_visibility();
        }
        CMD_PIN_CLOSE => {
            let _ = DestroyWindow(hwnd);
        }
        _ => {}
    }
}

unsafe fn append_image_processing_menu(parent: HMENU, opacity: u8) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    for (command, label) in [
        (CMD_PIN_ROTATE_CW, w!("顺时针旋转 90° (R)")),
        (CMD_PIN_ROTATE_CCW, w!("逆时针旋转 90° (Shift+R)")),
        (CMD_PIN_FLIP_H, w!("水平镜像 (H)")),
        (CMD_PIN_FLIP_V, w!("垂直镜像 (V)")),
    ] {
        let _ = AppendMenuW(menu, MF_STRING, command as usize, label);
    }
    if let Ok(opacity_menu) = CreatePopupMenu() {
        for percent in (MIN_PIN_OPACITY..=MAX_PIN_OPACITY)
            .step_by(PIN_OPACITY_STEP.into())
            .rev()
        {
            let label = HSTRING::from(format!("{percent}%"));
            let checked = if percent == opacity {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            let _ = AppendMenuW(
                opacity_menu,
                MF_STRING | checked,
                (CMD_PIN_OPACITY_BASE + u32::from(percent)) as usize,
                &label,
            );
        }
        let label = HSTRING::from(format!("不透明度 {opacity}%（Ctrl + 滚轮）"));
        if AppendMenuW(menu, MF_POPUP, opacity_menu.0 as usize, &label).is_err() {
            let _ = DestroyMenu(opacity_menu);
        }
    }
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_PIN_RESET_VIEW as usize,
        w!("还原缩放与不透明度 (0)"),
    );
    if AppendMenuW(parent, MF_POPUP, menu.0 as usize, w!("图像处理")).is_err() {
        let _ = DestroyMenu(menu);
    }
}

fn ocr_pin(state: &PinState) {
    let ocr_cfg = crate::config::AppConfig::load().to_ocr_config();
    match crate::translate_ui::spawn_translate_window(state.frame.clone(), ocr_cfg) {
        Ok(()) => info!("opened OCR window from pinned image"),
        Err(err) => error!("failed to open OCR window for pin: {err}"),
    }
}

fn scan_pin_qr(state: &PinState) {
    let results =
        rustpin_ocr::decode_qr_bgra(&state.frame.bgra, state.frame.width(), state.frame.height());
    if results.is_empty() {
        crate::toast::show_pill_toast("未检测到二维码".into());
        return;
    }
    let copied = if results.len() == 1 {
        results[0].text.clone()
    } else {
        results
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    if let Err(err) = write_text_to_clipboard(&copied) {
        error!("failed to copy pin QR text: {err}");
        crate::toast::show_pill_toast("复制二维码内容失败".into());
        return;
    }
    let preview: String = copied
        .replace(['\r', '\n', '\t'], " ")
        .chars()
        .take(48)
        .collect();
    let title = if results.len() == 1 {
        "已识别并复制二维码".to_string()
    } else {
        format!("已识别 {} 个二维码并复制", results.len())
    };
    crate::toast::show_toast(title, preview, None);
    info!(
        count = results.len(),
        "decoded QR code(s) from pinned image"
    );
}

unsafe fn request_annotate_pin(hwnd: HWND, state: &PinState) {
    let m = state.metrics();
    let mut frame = state.frame.clone();
    let mut rc = RECT::default();
    if GetWindowRect(hwnd, &mut rc).is_ok() {
        frame.bounds.x = rc.left + m.img_offset_x();
        frame.bounds.y = rc.top + m.img_offset_y();
    }
    if let Err(err) = post_annotation_request(hwnd, frame) {
        error!("failed to open pin annotation editor: {err}");
    }
}

pub fn post_annotation_request(hwnd: HWND, frame: CapturedFrame) -> windows::core::Result<()> {
    let controller = HWND(CONTROLLER_HWND.load(Ordering::Relaxed) as *mut _);
    if controller.0.is_null() {
        return Err(windows::core::Error::from_hresult(
            windows::Win32::Foundation::E_HANDLE,
        ));
    }
    let payload = Box::into_raw(Box::new((hwnd, frame)));
    unsafe {
        let result = PostMessageW(
            controller,
            WM_PIN_ANNOTATE,
            WPARAM(0),
            LPARAM(payload as isize),
        );
        if result.is_err() {
            drop(Box::from_raw(payload));
        }
        result
    }
}

unsafe fn reset_pin_view(hwnd: HWND, state: &mut PinState) {
    let _ = KillTimer(hwnd, TIMER_WHEEL_SETTLE);
    state.wheel_present_queued = false;
    state.scale = 1.0;
    state.opacity = MAX_PIN_OPACITY;
    state.collapsed = false;
    resize_centered(hwnd, state);
}

unsafe fn set_pin_opacity(hwnd: HWND, state: &mut PinState, opacity: u8) {
    if state.opacity != opacity {
        state.opacity = opacity;
        present_layered_pin(hwnd, state, None);
    }
}

unsafe fn toggle_pin_topmost(hwnd: HWND, state: &mut PinState) {
    state.topmost = !state.topmost;
    let insert_after = if state.topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    let _ = SetWindowPos(
        hwnd,
        insert_after,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
    );
    present_layered_pin(hwnd, state, None);
}

fn copy_pin(state: &PinState) {
    match write_image_to_clipboard(&state.frame) {
        Ok(()) => info!("copied pinned image to clipboard"),
        Err(err) => error!("clipboard write failed: {err}"),
    }
}

fn save_pin(hwnd: HWND, state: &PinState) {
    match save_png_with_dialog(hwnd, &state.frame) {
        Ok(Some(path)) => info!(path = %path.display(), "saved pinned image"),
        Ok(None) => {}
        Err(err) => error!("failed to save pinned image: {err}"),
    }
}

unsafe fn enable_click_through(hwnd: HWND, state: &mut PinState) {
    let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    SetWindowLongW(hwnd, GWL_EXSTYLE, (ex | WS_EX_TRANSPARENT.0) as i32);
    state.hovered = false;
    present_layered_pin(hwnd, state, None);
    CLICK_THROUGH_HWNDS.with(|v| v.borrow_mut().push(hwnd));
}

unsafe fn toggle_collapse(hwnd: HWND, state: &mut PinState) {
    state.collapsed = !state.collapsed;
    let mut rc = RECT::default();
    let pos = if GetWindowRect(hwnd, &mut rc).is_ok() {
        Some(POINT {
            x: rc.left,
            y: rc.top,
        })
    } else {
        None
    };
    present_layered_pin(hwnd, state, pos);
}

fn rotate_frame_cw(frame: &CapturedFrame) -> Option<CapturedFrame> {
    let w = frame.width() as usize;
    let h = frame.height() as usize;
    let mut rotated = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let src = (y * w + x) * 4;
            let dst_x = h - 1 - y;
            let dst_y = x;
            let dst = (dst_y * h + dst_x) * 4;
            rotated[dst..dst + 4].copy_from_slice(&frame.bgra[src..src + 4]);
        }
    }
    let bounds = PhysicalRect::new(frame.bounds.x, frame.bounds.y, h as u32, w as u32);
    CapturedFrame::new(bounds, rotated).ok()
}

fn rotate_frame_ccw(frame: &CapturedFrame) -> Option<CapturedFrame> {
    let w = frame.width() as usize;
    let h = frame.height() as usize;
    let mut rotated = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let src = (y * w + x) * 4;
            let dst_x = y;
            let dst_y = w - 1 - x;
            let dst = (dst_y * h + dst_x) * 4;
            rotated[dst..dst + 4].copy_from_slice(&frame.bgra[src..src + 4]);
        }
    }
    let bounds = PhysicalRect::new(frame.bounds.x, frame.bounds.y, h as u32, w as u32);
    CapturedFrame::new(bounds, rotated).ok()
}

fn flip_frame_horizontal(frame: &mut CapturedFrame) {
    let w = frame.width() as usize;
    let h = frame.height() as usize;
    for y in 0..h {
        let row = &mut frame.bgra[y * w * 4..(y + 1) * w * 4];
        let pixels = row.as_chunks_mut::<4>().0;
        pixels.reverse();
    }
}

fn flip_frame_vertical(frame: &mut CapturedFrame) {
    let stride = frame.width() as usize * 4;
    let h = frame.height() as usize;
    for y in 0..(h / 2) {
        let top = y * stride;
        let bot = (h - 1 - y) * stride;
        let (head, tail) = frame.bgra.split_at_mut(bot);
        head[top..top + stride].swap_with_slice(&mut tail[..stride]);
    }
}

unsafe fn rotate_pin_cw(hwnd: HWND, state: &mut PinState) {
    if let Some(new_frame) = rotate_frame_cw(&state.frame) {
        state.frame = new_frame;
        state.note_frame_pixels_changed();
        if !state.collapsed {
            resize_centered(hwnd, state);
        } else {
            present_layered_pin(hwnd, state, None);
        }
    }
}

unsafe fn rotate_pin_ccw(hwnd: HWND, state: &mut PinState) {
    if let Some(new_frame) = rotate_frame_ccw(&state.frame) {
        state.frame = new_frame;
        state.note_frame_pixels_changed();
        if !state.collapsed {
            resize_centered(hwnd, state);
        } else {
            present_layered_pin(hwnd, state, None);
        }
    }
}

unsafe fn flip_pin_horizontal(hwnd: HWND, state: &mut PinState) {
    flip_frame_horizontal(&mut state.frame);
    state.note_frame_pixels_changed();
    present_layered_pin(hwnd, state, None);
}

unsafe fn flip_pin_vertical(hwnd: HWND, state: &mut PinState) {
    flip_frame_vertical(&mut state.frame);
    state.note_frame_pixels_changed();
    present_layered_pin(hwnd, state, None);
}

unsafe fn resize_centered(hwnd: HWND, state: &PinState) {
    let mut rc = RECT::default();
    if GetWindowRect(hwnd, &mut rc).is_err() {
        present_layered_pin(hwnd, state, None);
        return;
    }
    let m = state.metrics();
    let (img_w, img_h) = state.display_image_size();
    let new_w = m.total_w(img_w);
    let new_h = m.total_h(img_h);
    let cx = (rc.left + rc.right) / 2;
    let cy = (rc.top + rc.bottom) / 2;
    present_layered_pin(
        hwnd,
        state,
        Some(POINT {
            x: cx - new_w / 2,
            y: cy - new_h / 2,
        }),
    );
}

/// 常规重绘：缩小 <0.5 时使用高质量盒式滤波，直接呈现目标尺寸。
unsafe fn present_layered_pin(hwnd: HWND, state: &PinState, pos: Option<POINT>) {
    present_layered_pin_mode(hwnd, state, pos, true);
}

/// 只把外框的非图像环带（上/下整行 + 中段左右窄条）拷入目标 DIB，内框留给 StretchBlt 直接覆盖。
fn copy_chrome_ring(
    dst: &mut [u8],
    chrome: &[u8],
    win_w: usize,
    win_h: usize,
    inner: PhysicalRect,
) {
    let (img_x, img_y) = (inner.x.max(0) as usize, inner.y.max(0) as usize);
    let (img_w, img_h) = (inner.width as usize, inner.height as usize);
    let row_bytes = win_w * 4;
    let top_bytes = img_y * row_bytes;
    dst[..top_bytes].copy_from_slice(&chrome[..top_bytes]);
    let bottom_start = (img_y + img_h) * row_bytes;
    let bottom_end = win_h * row_bytes;
    dst[bottom_start..bottom_end].copy_from_slice(&chrome[bottom_start..bottom_end]);

    let l_start = 0;
    let l_end = img_x * 4;
    let r_start = (img_x + img_w) * 4;
    let r_end = row_bytes;
    for py in img_y..img_y + img_h {
        let off = py * row_bytes;
        dst[off + l_start..off + l_end].copy_from_slice(&chrome[off + l_start..off + l_end]);
        dst[off + r_start..off + r_end].copy_from_slice(&chrome[off + r_start..off + r_end]);
    }
}

/// 在干净外框缓存上合成图像像素到目标 DIB；不透明图走 GDI StretchBlt，透明 PNG 与 <0.5 落定帧走原软件混合。
unsafe fn compose_pin_into_dib(
    state: &PinState,
    img_w: i32,
    img_h: i32,
    allow_box: bool,
    mem_dc: HDC,
    bits: *mut u8,
) -> (i32, i32) {
    let m = state.metrics();
    let (win_w, win_h) = (m.total_w(img_w), m.total_h(img_h));
    let dst = std::slice::from_raw_parts_mut(bits, (win_w as usize) * (win_h as usize) * 4);

    let need_software =
        !state.frame_opaque || (allow_box && img_w as f32 * 2.0 < state.frame.width() as f32);
    if need_software {
        {
            let cache = state.chrome_cache.borrow();
            if cache.as_ref().is_none_or(|c| {
                c.img_w != img_w
                    || c.img_h != img_h
                    || c.elevated_card != state.elevated_card
                    || c.topmost != state.topmost
                    || c.hovered != state.hovered
            }) {
                drop(cache);
                let (ww, wh, bgra) = pin_compose::render_pin_chrome(
                    img_w,
                    img_h,
                    state.elevated_card,
                    state.topmost,
                    state.hovered,
                    pin_chrome_colors(),
                );
                *state.chrome_cache.borrow_mut() = Some(ChromeCacheEntry {
                    img_w,
                    img_h,
                    elevated_card: state.elevated_card,
                    topmost: state.topmost,
                    hovered: state.hovered,
                    bgra: {
                        debug_assert_eq!((ww, wh), (win_w, win_h));
                        bgra
                    },
                });
            }
        }
        let mut buf = state
            .chrome_cache
            .borrow()
            .as_ref()
            .expect("chrome cache populated")
            .bgra
            .clone();
        pin_compose::composite_pin_image(
            &mut buf,
            &state.frame,
            img_w,
            img_h,
            state.elevated_card,
            allow_box,
        );
        dst.copy_from_slice(&buf);
        return (win_w, win_h);
    }

    // 不透明快速路径：先把缓存的外框/阴影/光晕拷进 DIB，再把源图 StretchBlt 进内框。
    {
        let mut cache = state.chrome_cache.borrow_mut();
        if cache.as_ref().is_none_or(|c| {
            c.img_w != img_w
                || c.img_h != img_h
                || c.elevated_card != state.elevated_card
                || c.topmost != state.topmost
                || c.hovered != state.hovered
        }) {
            let (_, _, bgra) = pin_compose::render_pin_chrome(
                img_w,
                img_h,
                state.elevated_card,
                state.topmost,
                state.hovered,
                pin_chrome_colors(),
            );
            *cache = Some(ChromeCacheEntry {
                img_w,
                img_h,
                elevated_card: state.elevated_card,
                topmost: state.topmost,
                hovered: state.hovered,
                bgra,
            });
        }
        copy_chrome_ring(
            dst,
            &cache.as_ref().unwrap().bgra,
            win_w as usize,
            win_h as usize,
            PhysicalRect::new(
                m.img_offset_x(),
                m.img_offset_y(),
                img_w as u32,
                img_h as u32,
            ),
        );
    }

    let mut src_guard = state.src_cache.borrow_mut();
    if src_guard.as_ref().is_none_or(|c| c.gen != state.frame_gen) {
        *src_guard = SourceDib::from_frame(&state.frame).map(|dib| SourceDibEntry {
            gen: state.frame_gen,
            dib,
        });
    }
    let scale_ratio = img_w as f32 / state.frame.width().max(1) as f32;
    let mode = if scale_ratio >= 1.0 {
        COLORONCOLOR
    } else {
        HALFTONE
    };
    SetStretchBltMode(mem_dc, mode);
    if let Some(entry) = src_guard.as_ref() {
        let _ = StretchBlt(
            mem_dc,
            m.img_offset_x(),
            m.img_offset_y(),
            img_w,
            img_h,
            entry.dib.dc,
            0,
            0,
            state.frame.width() as i32,
            state.frame.height() as i32,
            SRCCOPY,
        );
    }

    // COLORONCOLOR 直拷 32bpp 源图 alpha=255；HALFTONE 缩小按行补齐 alpha=255 防驱动丢 alpha。
    if scale_ratio < 1.0 {
        let w_usize = win_w as usize;
        let img_x = m.img_offset_x() as usize;
        let img_y = m.img_offset_y() as usize;
        for py in img_y..img_y + img_h as usize {
            let row = &mut dst[py * w_usize * 4..(py + 1) * w_usize * 4];
            for px in row[img_x * 4..(img_x + img_w as usize) * 4]
                .as_chunks_mut::<4>()
                .0
            {
                px[3] = 255;
            }
        }
    }
    (win_w, win_h)
}

unsafe fn present_layered_pin_mode(
    hwnd: HWND,
    state: &PinState,
    pos: Option<POINT>,
    allow_box: bool,
) {
    let (img_w, img_h) = state.display_image_size();
    let m = state.metrics();
    let win_w = m.total_w(img_w);
    let win_h = m.total_h(img_h);
    let bmi = pin_bitmap_info(win_w, win_h);

    let screen_dc = GetDC(HWND::default());
    let mem_dc = CreateCompatibleDC(screen_dc);
    let mut bits = std::ptr::null_mut();
    if let Ok(bmp) = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
        let prev = SelectObject(mem_dc, bmp);
        let (win_w, win_h) =
            compose_pin_into_dib(state, img_w, img_h, allow_box, mem_dc, bits as *mut u8);

        let dst_pos = pos.unwrap_or_else(|| {
            let mut rc = RECT::default();
            if GetWindowRect(hwnd, &mut rc).is_ok() {
                POINT {
                    x: rc.left,
                    y: rc.top,
                }
            } else {
                POINT::default()
            }
        });
        let win_size = SIZE {
            cx: win_w,
            cy: win_h,
        };
        let src_pt = POINT { x: 0, y: 0 };
        let click_through = (GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0) != 0;
        let opacity = if click_through {
            state.opacity.min(70)
        } else {
            state.opacity
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (u16::from(opacity) * 255 / 100) as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            hwnd,
            screen_dc,
            Some(&dst_pos),
            Some(&win_size),
            mem_dc,
            Some(&src_pt),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );

        SelectObject(mem_dc, prev);
        let _ = DeleteObject(bmp);
    }
    let _ = DeleteDC(mem_dc);
    let _ = ReleaseDC(HWND::default(), screen_dc);
}

fn pin_chrome_colors() -> PinChromeColors {
    PinChromeColors {
        accent_on_dark: ACCENT_ON_DARK,
        accent: ACCENT,
        text_hint: TEXT_HINT,
        text_secondary: TEXT_SECONDARY,
        floating_bg: FLOATING_BG,
        toolbar_icon: TOOLBAR_ICON,
    }
}

#[cfg(test)]
fn compose_pin_card_premul(
    frame: &CapturedFrame,
    img_w: i32,
    img_h: i32,
    elevated_card: bool,
    topmost: bool,
    hovered: bool,
    force_bilinear: bool,
) -> (i32, i32, Vec<u8>) {
    let (ww, wh, mut buf) = pin_compose::render_pin_chrome(
        img_w,
        img_h,
        elevated_card,
        topmost,
        hovered,
        pin_chrome_colors(),
    );
    pin_compose::composite_pin_image(
        &mut buf,
        frame,
        img_w,
        img_h,
        elevated_card,
        !force_bilinear,
    );
    (ww, wh, buf)
}

fn parse_hex_color(s: &str) -> Option<Rgba> {
    let hex = s.strip_prefix('#')?;
    let (r, g, b, a) = rustpin_core::color::parse_hex_digits(hex)?;
    if a.is_some() {
        return None;
    }
    Some(Rgba::new(r, g, b, 255))
}

fn render_color_card(color: Rgba, scale: f32) -> CapturedFrame {
    let s = scale.clamp(1.0, 3.0);
    let label = format!("{}\n{}", color.to_hex(), color.to_rgb_string());
    let w = (240.0 * s).round() as i32;
    let h = (112.0 * s).round() as i32;
    render_card_bitmap(w, h, Some(color), &label, s)
}

fn render_text_card(text: &str, scale: f32) -> CapturedFrame {
    let s = scale.clamp(1.0, 3.0);
    let clipped: String = text.chars().take(600).collect();
    let max_w = (420.0 * s).round() as i32;
    let pad = (16.0 * s).round() as i32;

    let (tw, th) = measure_multiline_text(&clipped, (max_w - pad * 2) as f32, 15.0 * s, false);
    let w = (tw + pad * 2).clamp((160.0 * s).round() as i32, max_w);
    let h = (th + pad * 2).clamp((56.0 * s).round() as i32, (360.0 * s).round() as i32);

    render_card_bitmap(w, h, None, &clipped, s)
}

fn render_card_bitmap(
    w: i32,
    h: i32,
    swatch: Option<Rgba>,
    text: &str,
    scale: f32,
) -> CapturedFrame {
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

    let mut bgra = vec![255u8; (w as usize) * (h as usize) * 4];
    unsafe {
        let dc = CreateCompatibleDC(HDC::default());
        let mut bits = null_mut();
        if let Ok(bmp) = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            let prev_bmp = SelectObject(dc, bmp);
            let bg_brush = CreateSolidBrush(COLORREF(0x00FF_FFFF));
            let full_rc = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            FillRect(dc, &full_rc, bg_brush);
            let _ = DeleteObject(bg_brush);

            let text_left = if let Some(c) = swatch {
                let sw_brush = CreateSolidBrush(COLORREF(
                    (c.r as u32) | ((c.g as u32) << 8) | ((c.b as u32) << 16),
                ));
                let sw_rc = RECT {
                    left: (14.0 * scale).round() as i32,
                    top: (14.0 * scale).round() as i32,
                    right: (88.0 * scale).round() as i32,
                    bottom: h - (14.0 * scale).round() as i32,
                };
                FillRect(dc, &sw_rc, sw_brush);
                let _ = DeleteObject(sw_brush);
                (104.0 * scale).round() as i32
            } else {
                (16.0 * scale).round() as i32
            };

            let text_top = if swatch.is_some() {
                (32.0 * scale).round() as i32
            } else {
                (14.0 * scale).round() as i32
            };
            let margin = (14.0 * scale).round() as i32;
            let text_rect = PhysicalRect::new(
                text_left,
                text_top,
                (w - margin - text_left).max(0) as u32,
                (h - margin - text_top).max(0) as u32,
            );
            draw_multiline_text(
                dc,
                text_rect,
                text,
                if swatch.is_some() { 14.5 } else { 15.0 } * scale,
                swatch.is_some(),
                Rgba::new(0x1F, 0x23, 0x29, 0xFF),
            );

            let slice = std::slice::from_raw_parts(bits as *const u8, bgra.len());
            bgra.copy_from_slice(slice);
            for px in bgra.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }

            SelectObject(dc, prev_bmp);
            let _ = DeleteObject(bmp);
        }
        let _ = DeleteDC(dc);
    }

    CapturedFrame::new(PhysicalRect::new(0, 0, w as u32, h as u32), bgra)
        .expect("card dimensions are valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_2x3_frame() -> CapturedFrame {
        // 2x3 图像，每个像素 B 通道写入 1..=6 便于验证变换坐标。
        let bgra = vec![
            1, 0, 0, 255, 2, 0, 0, 255, // y=0: [1, 2]
            3, 0, 0, 255, 4, 0, 0, 255, // y=1: [3, 4]
            5, 0, 0, 255, 6, 0, 0, 255, // y=2: [5, 6]
        ];
        CapturedFrame::new(PhysicalRect::new(10, 20, 2, 3), bgra).unwrap()
    }

    fn blue_grid(frame: &CapturedFrame) -> Vec<u8> {
        frame.bgra.as_chunks::<4>().0.iter().map(|p| p[0]).collect()
    }

    #[test]
    fn rotate_cw_and_ccw_are_inverses() {
        let f = sample_2x3_frame();
        let cw = rotate_frame_cw(&f).unwrap();
        assert_eq!((cw.width(), cw.height()), (3, 2));
        // 顺时针 90° 后：行 0 = [5, 3, 1]，行 1 = [6, 4, 2]
        assert_eq!(blue_grid(&cw), vec![5, 3, 1, 6, 4, 2]);

        let back = rotate_frame_ccw(&cw).unwrap();
        assert_eq!((back.width(), back.height()), (2, 3));
        assert_eq!(blue_grid(&back), vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn flip_horizontal_and_vertical() {
        let mut f = sample_2x3_frame();
        flip_frame_horizontal(&mut f);
        assert_eq!(blue_grid(&f), vec![2, 1, 4, 3, 6, 5]);
        flip_frame_vertical(&mut f);
        assert_eq!(blue_grid(&f), vec![6, 5, 4, 3, 2, 1]);
    }

    #[test]
    fn elevated_pin_card_keeps_premul_invariant_and_theme_glow_border() {
        // 模拟深色截图（例如 VS Code 编辑器区域）
        let w = 64u32;
        let h = 48u32;
        let mut dark = vec![0u8; (w * h * 4) as usize];
        for px in dark.as_chunks_mut::<4>().0 {
            *px = [30, 28, 26, 255];
        }
        let frame = CapturedFrame::new(PhysicalRect::new(0, 0, w, h), dark).unwrap();
        let (win_w, win_h, buf) =
            compose_pin_card_premul(&frame, w as i32, h as i32, true, true, false, false);
        let m = PinChromeMetrics::for_style(true);
        assert_eq!(win_w, m.total_w(w as i32));
        assert_eq!(win_h, m.total_h(h as i32));

        // 1. 全图满足预乘 Alpha 约束（B/G/R <= A），避免 UpdateLayeredWindow 边缘发亮伪影
        for px in buf.as_chunks::<4>().0 {
            assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
        }

        // 2. 紧贴原图的边框使用主题蓝。
        let border_idx = (m.shadow_top as usize * win_w as usize + (win_w / 2) as usize) * 4;
        assert!(buf[border_idx + 3] > 200);
        assert!(buf[border_idx] > buf[border_idx + 2] + 100);

        // 3. 外圈存在柔和的蓝色投影。
        let glow_idx = ((m.shadow_top - 4) as usize * win_w as usize + (win_w / 2) as usize) * 4;
        assert!(
            buf[glow_idx + 3] > 15 && buf[glow_idx + 3] < 160,
            "expected soft theme glow alpha, got {}",
            buf[glow_idx + 3]
        );
        assert!(buf[glow_idx] > buf[glow_idx + 2]);

        // 4. 截图四角与中心像素 1:1 原样保留（无白边裁切）
        let top_left_img =
            (m.img_offset_y() as usize * win_w as usize + m.img_offset_x() as usize) * 4;
        assert_eq!(&buf[top_left_img..top_left_img + 4], &[30, 28, 26, 255]);
    }

    #[test]
    fn c1_min_size_preserves_aspect_ratio_for_thin_strips() {
        // 未折叠：200×10 短边不足 24 时整体等比放大到 480×24，宽高比不变
        assert_eq!(
            super::aspect_min_display_size(200.0, 10.0, 24.0, 1000.0),
            (480, 24)
        );
        // 折叠长条：短边远小于 24，但受缩略图最大边长 84 限制，等比不拉伸
        assert_eq!(
            super::aspect_min_display_size(84.0, 3.36, 24.0, 84.0),
            (84, 3)
        );
        let (w, h) = super::aspect_min_display_size(84.0, 21.0, 24.0, 84.0);
        assert_eq!((w, h), (84, 21));
    }

    #[test]
    fn c2_box_downscale_rule_and_checkerboard_averaging() {
        assert!(super::should_use_box_downscale(100, 100, 49, 49));
        assert!(!super::should_use_box_downscale(100, 100, 50, 50));
        assert!(!super::should_use_box_downscale(100, 100, 200, 200));

        // 2×2 棋盘格黑白像素缩小到 1×1：盒式平均得到灰色 ~127 而非黑白摩尔点
        let mut src = Vec::new();
        for [b, g, r, a] in [
            [0, 0, 0, 255],
            [255, 255, 255, 255],
            [255, 255, 255, 255],
            [0, 0, 0, 255],
        ] {
            src.extend_from_slice(&[b, g, r, a]);
        }
        let out = super::sample_box_bgra(&src, 2, 2, 0, 0, 2.0, 2.0);
        assert!(out.0 > 120 && out.0 < 135);
        assert_eq!(out.3, 255);
    }

    #[test]
    fn c7_alpha_blend_over_keeps_transparent_background_intact() {
        let mut bg = [200u8, 100u8, 50u8, 255];
        super::alpha_blend_over(&mut bg, [0, 0, 0, 0]);
        assert_eq!(bg, [200, 100, 50, 255]);
        super::alpha_blend_over(&mut bg, [0, 0, 0, 255]);
        assert_eq!(bg, [0, 0, 0, 255]);
        let mut half = [200u8, 200u8, 200u8, 255];
        super::alpha_blend_over(&mut half, [0, 0, 0, 128]);
        assert!(half[0] > 95 && half[0] < 105);
    }

    #[test]
    #[ignore = "performance benchmark run explicitly"]
    fn pin_stretch_blt_benchmark() {
        use std::time::Instant;
        let bounds = PhysicalRect::new(0, 0, 1920, 1080);
        let mut pixels = vec![255u8; 1920 * 1080 * 4];
        for y in 0..1080usize {
            for x in 0..1920usize {
                let i = (y * 1920 + x) * 4;
                pixels[i] = (x % 251) as u8;
                pixels[i + 1] = (y % 239) as u8;
                pixels[i + 2] = ((x + y) % 233) as u8;
                pixels[i + 3] = 255;
            }
        }
        let frame = CapturedFrame::new(bounds, pixels).unwrap();
        let prefs = PinPrefs {
            elevated_card: true,
            double_click: PinDoubleClick::Close,
            default_topmost: true,
        };
        for scale in [1.0f32, 2.0, 0.4] {
            let mut state = PinState::new(frame.clone(), prefs);
            state.scale = scale;
            let (img_w, img_h) = state.display_image_size();
            let m = state.metrics();
            let (win_w, win_h) = (m.total_w(img_w), m.total_h(img_h));
            let bmi = pin_bitmap_info(win_w, win_h);
            unsafe {
                let screen_dc = GetDC(HWND::default());
                let mem_dc = CreateCompatibleDC(screen_dc);
                let mut bits = std::ptr::null_mut();
                let bmp =
                    CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
                let prev = SelectObject(mem_dc, bmp);

                // 预热外框与源图缓存
                let _ = compose_pin_into_dib(&state, img_w, img_h, false, mem_dc, bits as *mut u8);
                let iters = 12;
                let t0 = Instant::now();
                for _ in 0..iters {
                    let _ =
                        compose_pin_into_dib(&state, img_w, img_h, false, mem_dc, bits as *mut u8);
                }
                let new_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;

                // 落定后（含 <0.5 盒式分支）
                let t1 = Instant::now();
                for _ in 0..iters {
                    let _ =
                        compose_pin_into_dib(&state, img_w, img_h, true, mem_dc, bits as *mut u8);
                }
                let settle_ms = t1.elapsed().as_secs_f64() * 1000.0 / iters as f64;

                // 修改前：完整 CPU 外框 + 双线性（v1.0.2 滚动中间帧路径）与盒式路径
                let t2 = Instant::now();
                for _ in 0..iters {
                    let _ = compose_pin_card_premul(
                        &state.frame,
                        img_w,
                        img_h,
                        true,
                        true,
                        false,
                        true,
                    );
                }
                let old_bilinear_ms = t2.elapsed().as_secs_f64() * 1000.0 / iters as f64;
                let t3 = Instant::now();
                for _ in 0..iters {
                    let _ = compose_pin_card_premul(
                        &state.frame,
                        img_w,
                        img_h,
                        true,
                        true,
                        false,
                        false,
                    );
                }
                let old_box_ms = t3.elapsed().as_secs_f64() * 1000.0 / iters as f64;

                println!(
                    "PIN_BENCH scale={scale:.1} dst={img_w}x{img_h} | 修改前(bilinear滚动帧)={old_bilinear_ms:.3}ms 修改前(盒式)={old_box_ms:.3}ms | 修改后(滚动帧)={new_ms:.3}ms 修改后(落定帧)={settle_ms:.3}ms"
                );
                if (scale - 2.0).abs() < 1e-4 {
                    assert!(new_ms < 16.0, "2.0x frame too slow: {new_ms:.3}ms");
                }
                let alpha_idx = ((m.img_offset_y() + img_h / 2) as usize * win_w as usize
                    + (m.img_offset_x() + img_w / 2) as usize)
                    * 4
                    + 3;
                assert_eq!((*((bits as *const u8).add(alpha_idx))), 255);

                SelectObject(mem_dc, prev);
                let _ = DeleteObject(bmp);
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(HWND::default(), screen_dc);
            }
        }
    }

    #[test]
    fn pin_stretch_blt_preserves_opaque_inner_alpha() {
        let frame = CapturedFrame::new(
            PhysicalRect::new(0, 0, 8, 8),
            [10u8, 40, 200, 255].repeat(64),
        )
        .unwrap();
        let prefs = PinPrefs {
            elevated_card: true,
            double_click: PinDoubleClick::Close,
            default_topmost: true,
        };
        let mut state = PinState::new(frame, prefs);
        state.scale = 4.0;
        let (img_w, img_h) = state.display_image_size();
        let m = state.metrics();
        let (win_w, win_h) = (m.total_w(img_w), m.total_h(img_h));
        let bmi = pin_bitmap_info(win_w, win_h);
        unsafe {
            let screen_dc = GetDC(HWND::default());
            let mem_dc = CreateCompatibleDC(screen_dc);
            let mut bits = std::ptr::null_mut();
            let bmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let prev = SelectObject(mem_dc, bmp);
            let dst = std::slice::from_raw_parts_mut(
                bits as *mut u8,
                win_w as usize * win_h as usize * 4,
            );
            dst.fill(0xAA);
            let _ = compose_pin_into_dib(&state, img_w, img_h, false, mem_dc, bits as *mut u8);
            let cx = m.img_offset_x() as usize + img_w as usize / 2;
            let cy = m.img_offset_y() as usize + img_h as usize / 2;
            let o = (cy * win_w as usize + cx) * 4;
            assert_eq!(
                dst[o + 3],
                255,
                "center alpha must stay opaque after StretchBlt"
            );
            assert_eq!(&dst[o..o + 3], &[10, 40, 200]);
            SelectObject(mem_dc, prev);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(HWND::default(), screen_dc);
        }
    }
}

#[cfg(test)]
mod pin_hex_size_tests {
    use super::*;

    #[test]
    fn pin_hex_color_rejects_non_ascii_and_alpha() {
        assert_eq!(parse_hex_color("#中文"), None); // 6 字节中文
        assert_eq!(parse_hex_color("#中"), None);
        assert_eq!(parse_hex_color("#😀"), None);
        assert_eq!(
            parse_hex_color("#abc"),
            Some(Rgba::new(0xAA, 0xBB, 0xCC, 255))
        );
        assert_eq!(parse_hex_color("#11223344"), None);
        assert_eq!(parse_hex_color("abc"), None);
    }

    #[test]
    fn oversized_pin_frame_is_rejected_without_panic() {
        let huge = CapturedFrame {
            bounds: PhysicalRect::new(0, 0, 20000, 100),
            bgra: vec![],
        };
        assert!(frame_too_large_for_pin(&huge));
        let huge_h = CapturedFrame {
            bounds: PhysicalRect::new(0, 0, 100, 70000),
            bgra: vec![],
        };
        assert!(frame_too_large_for_pin(&huge_h));
        let ok = CapturedFrame {
            bounds: PhysicalRect::new(0, 0, 800, 600),
            bgra: vec![],
        };
        assert!(!frame_too_large_for_pin(&ok));
    }
}
