//! 区域录屏会话协调模块（MP4 H.264+AAC / GIF）。
//!
//! 分层架构：
//! - [`layout`]：工具栏与选项弹层的几何布局、提示文案与自绘渲染；
//! - [`hud_state`]：`WH_KEYBOARD_LL` / `WH_MOUSE_LL` 低级全局钩子与键鼠提示状态机；
//! - [`hud_render`]：实时透明点击穿透屏幕 HUD 浮窗与视频帧统一合成渲染器；
//! - [`worker`]：独立后台采集/编码线程（复用 GDI 缓冲、合成鼠标光标、无阻塞落盘）；
//! - `mod.rs`：会话生命周期管理、Win32 工具栏/弹层消息分发与各层协作编排。

mod hud_render;
mod hud_state;
mod layout;
mod worker;

use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use rustpin_core::{PhysicalPoint, PhysicalRect};
use rustpin_platform::hotkey::parse_hotkey;
use rustpin_platform::PlatformError;
use rustpin_recorder::{AudioSource, RecordFormat};
use tracing::{info, warn};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, SetFocus, UnregisterHotKey, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowRect, KillTimer, RegisterClassW,
    SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, CS_HREDRAW, CS_VREDRAW, HWND_TOPMOST,
    SWP_NOACTIVATE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, WM_DESTROY, WM_ERASEBKGND, WM_HOTKEY,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_MOVE, WM_PAINT, WM_SETCURSOR, WM_TIMER, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};

use crate::floating_ui::{
    apply_cursor, apply_rounded_window_region, begin_window_drag,
    compute_bar_pos_outside_selection, compute_floating_bar_pos, compute_popover_placement,
    exclude_window_from_capture, mouse_point, track_mouse_leave, window_scale_factor, CursorKind,
    FloatingTooltip, GlobalEscGuard, HollowFrameWindow, PopoverPlacement, WM_MOUSELEAVE,
};
use crate::text::FontSet;
use crate::theme::{ACCENT, DANGER};

use self::hud_render::{HudGlyphCache, InputHudOverlay};
use self::hud_state::{InputHudShared, LowLevelInputHook};
use self::layout::{
    render_record_bar, render_record_popup, RecordBarLayout, RecordBarRenderView, RecordBtn,
    RecordPhase, RecordPopupKind, DELAY_PRESETS, FPS_PRESETS,
};
use self::worker::{RecorderWorker, WorkerParams};

pub use self::worker::{RecordFinishNotice, WM_RECORD_FINISHED};

const RECORD_BAR_CLASS: windows::core::PCWSTR = w!("RustPin.RecordBarWindow");
const RECORD_POPUP_CLASS: windows::core::PCWSTR = w!("RustPin.RecordMenuPopupWindow");

const TIMER_HUD: usize = 1;
const TIMER_TICK: usize = 2;
const TIMER_ESC_FALLBACK: usize = 3;
const HOTKEY_ESC_RECORD: i32 = 0x5102;
const HOTKEY_STOP_RECORD: i32 = 0x5103;
const HUD_REFRESH_MS: u32 = 16;

static CONTROLLER_HWND: AtomicIsize = AtomicIsize::new(0);
pub const WM_RECORD_PREFS_CHANGED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_USER + 216;

/// 绑定主控制器窗口句柄，供后台录屏保存完成后通过 `WM_RECORD_FINISHED` 推送非阻塞通知。
pub fn set_controller_hwnd(hwnd: HWND) {
    CONTROLLER_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
}

struct RecordSessionState {
    rect: PhysicalRect,
    frame: HollowFrameWindow,
    bar_hwnd: HWND,
    popup_hwnd: HWND,
    tooltip: FloatingTooltip,
    esc_guard: GlobalEscGuard,
    stop_hotkey_registered: bool,
    stop_hotkey_spec: String,
    stop_hotkey_label: String,
    stop_hotkey_warned: bool,
    layout: RecordBarLayout,
    fonts: FontSet,
    bar_bgra: Vec<u8>,
    phase: RecordPhase,
    delay_idx: usize,
    format_idx: usize,
    fps_idx: usize,
    audio_idx: usize,
    show_input_hud: bool,
    hud_shared: Arc<InputHudShared>,
    hud_glyphs: Arc<HudGlyphCache>,
    _hud_hook: LowLevelInputHook,
    hud_overlay: Option<InputHudOverlay>,
    elapsed_secs: u32,
    worker: Option<RecorderWorker>,
    hovered: Option<RecordBtn>,
    hovering_grip: bool,
    tracking_bar: bool,
    active_popup: Option<RecordPopupKind>,
    popup_placement: Option<PopoverPlacement>,
    popup_hovered: Option<usize>,
    tracking_popup: bool,
}

impl RecordSessionState {
    fn sync_hud_exclusions(&self) {
        let bar_rect = hwnd_screen_rect(self.bar_hwnd);
        let popup_rect = if self.active_popup.is_some() {
            hwnd_screen_rect(self.popup_hwnd)
        } else {
            PhysicalRect::default()
        };
        self.hud_shared.set_excluded_rects(bar_rect, popup_rect);
    }

    fn render_view(&self) -> RecordBarRenderView {
        RecordBarRenderView {
            phase: self.phase,
            delay_idx: self.delay_idx,
            format_idx: self.format_idx,
            fps_idx: self.fps_idx,
            audio_idx: self.audio_idx,
            show_input_hud: self.show_input_hud,
            elapsed_secs: self.elapsed_secs,
            hovered: self.hovered,
            active_popup: self.active_popup,
        }
    }
}

thread_local! {
    static ACTIVE_RECORD: RefCell<Option<RecordSessionState>> = const { RefCell::new(None) };
}

/// 当前是否存在正在进行的区域录屏会话。
pub fn is_active() -> bool {
    ACTIVE_RECORD.with(|slot| slot.borrow().is_some())
}

/// 启动区域录屏悬浮框、实时键鼠提示浮窗与自绘白底圆角工具栏。
pub fn spawn_record_session(rect: PhysicalRect) -> Result<(), PlatformError> {
    let old_recording = ACTIVE_RECORD.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|st| matches!(st.phase, RecordPhase::Recording | RecordPhase::Paused))
    });
    if old_recording {
        stop_or_close_active_record();
    } else {
        close_active_record();
    }

    let frame = HollowFrameWindow::new(rect, ACCENT)?;
    let scale = window_scale_factor(frame.hwnd());
    let layout = RecordBarLayout::compute(scale);
    let (bar_x, bar_y) = compute_floating_bar_pos(rect, layout.width, layout.m.bar_h, scale);

    let hinstance = unsafe { GetModuleHandleW(None)? };
    let bar_wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(bar_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: RECORD_BAR_CLASS,
        ..Default::default()
    };
    let popup_wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(record_popup_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: RECORD_POPUP_CLASS,
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&bar_wc);
        RegisterClassW(&popup_wc);
    }

    let bar_hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            RECORD_BAR_CLASS,
            w!("RustPin 区域录屏"),
            WS_POPUP | WS_VISIBLE,
            bar_x,
            bar_y,
            layout.width,
            layout.m.bar_h,
            None,
            None,
            hinstance,
            None,
        )?
    };
    apply_rounded_window_region(
        bar_hwnd,
        layout.width,
        layout.m.bar_h,
        layout.m.bar_radius.round() as i32,
    );

    let popup_hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            RECORD_POPUP_CLASS,
            w!(""),
            WS_POPUP,
            bar_x,
            bar_y,
            1,
            1,
            None,
            None,
            hinstance,
            None,
        )?
    };

    let esc_guard = GlobalEscGuard::new_inactive(bar_hwnd, HOTKEY_ESC_RECORD);

    let show_input_hud = true;
    let hud_shared = InputHudShared::new(rect, show_input_hud);
    let hud_glyphs = HudGlyphCache::new();
    let hud_hook = LowLevelInputHook::install(&hud_shared);
    let hud_overlay = InputHudOverlay::new(rect, scale);

    let tooltip = FloatingTooltip::new(scale)?;
    // A3：把录屏工具栏、弹窗与提示气泡从抓屏中排除；不支持 WDA_EXCLUDEFROMCAPTURE
    // （Win10 2004 之前）或设置失败时，将工具栏放到选区外部避免被录进视频。
    let bar_excluded = exclude_window_from_capture(bar_hwnd);
    exclude_window_from_capture(popup_hwnd);
    exclude_window_from_capture(tooltip.hwnd());
    if !bar_excluded {
        let (nx, ny) = compute_bar_pos_outside_selection(rect, layout.width, layout.m.bar_h, scale);
        unsafe {
            let _ = SetWindowPos(
                bar_hwnd,
                HWND_TOPMOST,
                nx,
                ny,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
    let bar_bgra = vec![0u8; (layout.width as usize) * (layout.m.bar_h as usize) * 4];
    let fonts = FontSet::new(scale);

    // 恢复上次选择的容器格式与帧率（首次运行默认 MP4 / 30FPS）。
    let saved = crate::config::AppConfig::load();
    let stop_hotkey_spec = saved.hotkey_record_stop.clone();
    let stop_hotkey_label = parse_hotkey(&stop_hotkey_spec)
        .map(|p| p.label)
        .unwrap_or_else(|| stop_hotkey_spec.clone());
    let saved_format_idx = usize::from(saved.record_format == "gif");
    // 帧率只记一套（MP4/GIF 共用）；GIF 的实际采集帧率在 worker 里按上限压到 15。
    let saved_fps_idx = FPS_PRESETS
        .iter()
        .position(|&f| f == saved.record_fps)
        .unwrap_or(2);

    let state = RecordSessionState {
        rect,
        frame,
        bar_hwnd,
        popup_hwnd,
        tooltip,
        esc_guard,
        stop_hotkey_registered: false,
        stop_hotkey_spec,
        stop_hotkey_label,
        stop_hotkey_warned: false,
        layout,
        fonts,
        bar_bgra,
        phase: RecordPhase::Idle,
        delay_idx: 3, // 默认 3 秒倒计时（DELAY_PRESETS[3] = 3），给用户准备时间
        format_idx: saved_format_idx,
        fps_idx: saved_fps_idx,
        audio_idx: 1, // 默认采集系统声音
        show_input_hud,
        hud_shared,
        hud_glyphs,
        _hud_hook: hud_hook,
        hud_overlay,
        elapsed_secs: 0,
        worker: None,
        hovered: None,
        hovering_grip: false,
        tracking_bar: false,
        active_popup: None,
        popup_placement: None,
        popup_hovered: None,
        tracking_popup: false,
    };
    state.sync_hud_exclusions();

    ACTIVE_RECORD.with(|slot| *slot.borrow_mut() = Some(state));
    sync_phase_hotkeys();

    unsafe {
        SetTimer(bar_hwnd, TIMER_HUD, HUD_REFRESH_MS, None);
        let _ = InvalidateRect(bar_hwnd, None, false);
    }

    info!(
        width = rect.width,
        height = rect.height,
        "opened screen recorder overlay"
    );
    Ok(())
}

/// 录制区域中心（屏幕物理像素），倒计时浮窗的锚点。
fn record_rect_center(state: &RecordSessionState) -> PhysicalPoint {
    PhysicalPoint::new(
        state.rect.x + state.rect.width as i32 / 2,
        state.rect.y + state.rect.height as i32 / 2,
    )
}

/// 把当前选择的格式与帧率写回配置，下次打开录屏沿用。
fn save_record_prefs(state: &RecordSessionState) {
    let format = if RecordFormat::ALL[state.format_idx] == RecordFormat::Gif {
        "gif"
    } else {
        "mp4"
    };
    let fps = FPS_PRESETS[state.fps_idx];
    let raw = CONTROLLER_HWND.load(Ordering::Relaxed);
    if raw == 0 {
        return;
    }
    let payload = Box::into_raw(Box::new((format.to_string(), fps)));
    unsafe {
        if windows::Win32::UI::WindowsAndMessaging::PostMessageW(
            HWND(raw as *mut _),
            WM_RECORD_PREFS_CHANGED,
            windows::Win32::Foundation::WPARAM(0),
            windows::Win32::Foundation::LPARAM(payload as isize),
        )
        .is_err()
        {
            drop(Box::from_raw(payload));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscAction {
    CloseOnly,
    StopAndSave,
}

fn esc_action(phase: RecordPhase) -> EscAction {
    match phase {
        RecordPhase::Idle | RecordPhase::Countdown(_) => EscAction::CloseOnly,
        RecordPhase::Recording | RecordPhase::Paused => EscAction::StopAndSave,
    }
}

/// 返回当前阶段是否应全局注册 (Esc, 停止录屏热键)。
fn phase_hotkey_registration(phase: RecordPhase) -> (bool, bool) {
    match phase {
        RecordPhase::Idle | RecordPhase::Countdown(_) => (true, false),
        RecordPhase::Recording | RecordPhase::Paused => (false, true),
    }
}

/// 按阶段同步录屏工具栏的全局 Esc 与“停止录屏并保存”热键（幂等，阶段切换后调用）。
fn sync_phase_hotkeys() {
    let mut warn_toast: Option<String> = None;
    ACTIVE_RECORD.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            if let Some(state) = guard.as_mut() {
                let (esc_want, stop_want) = phase_hotkey_registration(state.phase);
                state.esc_guard.set_phase_enabled(esc_want);
                unsafe {
                    if esc_want && !state.esc_guard.is_hotkey_registered() {
                        let _ = SetTimer(state.bar_hwnd, TIMER_ESC_FALLBACK, 80, None);
                    } else {
                        let _ = KillTimer(state.bar_hwnd, TIMER_ESC_FALLBACK);
                    }
                }

                if stop_want && !state.stop_hotkey_registered {
                    let registered = parse_hotkey(&state.stop_hotkey_spec)
                        .and_then(|p| unsafe {
                            RegisterHotKey(
                                state.bar_hwnd,
                                HOTKEY_STOP_RECORD,
                                p.modifiers,
                                p.vk,
                            )
                            .ok()
                        })
                        .is_some();
                    state.stop_hotkey_registered = registered;
                    if !registered {
                        warn!(spec = %state.stop_hotkey_spec, "record stop hotkey registration failed");
                        if !state.stop_hotkey_warned {
                            state.stop_hotkey_warned = true;
                            warn_toast = Some(state.stop_hotkey_label.clone());
                        }
                    }
                } else if !stop_want && state.stop_hotkey_registered {
                    unsafe {
                        let _ = UnregisterHotKey(state.bar_hwnd, HOTKEY_STOP_RECORD);
                    }
                    state.stop_hotkey_registered = false;
                }
            }
        }
    });
    if let Some(label) = warn_toast {
        warn!(hotkey = %label, "record stop hotkey occupied, continue recording");
        crate::toast::show_pill_toast_ms("停止录屏快捷键被占用，可在设置中修改".into(), 6_000);
    }
}

/// Esc 统一入口：录制/暂停中停止并保存（与工具栏停止按钮同一套路径），未开始/倒计时中直接退出。
fn stop_or_close_active_record() {
    let (action, worker) = ACTIVE_RECORD.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some(state) = guard.as_mut() {
            let action = esc_action(state.phase);
            let worker = if action == EscAction::StopAndSave {
                state.worker.take()
            } else {
                None
            };
            (action, worker)
        } else {
            (EscAction::CloseOnly, None)
        }
    });
    // worker.take() 已在 with 内完成；close / toast / stop_and_save 放到借用作用域外避免同步重入。
    close_active_record();
    if action == EscAction::StopAndSave {
        if let Some(worker) = worker {
            crate::toast::show_pill_toast_ms("正在保存…".into(), 15_000);
            worker.stop_and_save();
        }
    }
}

/// 暂停或恢复录屏工具栏注册的全局 Esc 热键。
pub fn set_esc_suspended(suspended: bool) {
    ACTIVE_RECORD.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            if let Some(state) = guard.as_mut() {
                state.esc_guard.set_suspended(suspended);
            }
        }
    });
}

/// 当前是否有正在录制或已暂停的录屏会话（区别于仅打开未开始的工具栏）。
pub fn is_recording_or_paused() -> bool {
    ACTIVE_RECORD.with(|slot| {
        slot.try_borrow()
            .ok()
            .and_then(|g| {
                g.as_ref()
                    .map(|st| matches!(st.phase, RecordPhase::Recording | RecordPhase::Paused))
            })
            .unwrap_or(false)
    })
}

/// 退出/关机前收尾：对录制中或暂停中的会话走保存路径，限时等待编码线程结束（最多 `max_wait`）。
pub fn finish_active_record_for_exit(max_wait: std::time::Duration) -> bool {
    let worker = ACTIVE_RECORD.with(|slot| {
        slot.try_borrow_mut().ok().and_then(|mut g| {
            g.as_mut().and_then(|st| {
                if matches!(st.phase, RecordPhase::Recording | RecordPhase::Paused) {
                    st.worker.take()
                } else {
                    None
                }
            })
        })
    });
    let has_work = worker.is_some() || worker::pending_worker_threads() > 0;
    close_active_record();
    if !has_work {
        return false;
    }
    crate::toast::show_pill_toast_ms("正在保存录屏…".into(), 12_000);
    if let Some(w) = worker {
        if let Some(join) = w.stop_and_save_join_handle() {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = join.join();
                let _ = tx.send(());
            });
            let _ = rx.recv_timeout(max_wait);
        }
    }
    let deadline = std::time::Instant::now() + max_wait;
    while worker::pending_worker_threads() > 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    true
}

/// GIF 达到帧数上限自动保存后，关闭残留的工具栏窗口（编码线程已自行结束）。
pub fn close_for_auto_stop() {
    close_active_record();
}

fn close_active_record() {
    crate::countdown::hide();
    let old = ACTIVE_RECORD.with(|slot| slot.borrow_mut().take());
    if let Some(state) = old {
        unsafe {
            let _ = KillTimer(state.bar_hwnd, TIMER_HUD);
            let _ = KillTimer(state.bar_hwnd, TIMER_TICK);
            let _ = KillTimer(state.bar_hwnd, TIMER_ESC_FALLBACK);
            if state.stop_hotkey_registered {
                let _ = UnregisterHotKey(state.bar_hwnd, HOTKEY_STOP_RECORD);
            }
            let _ = DestroyWindow(state.popup_hwnd);
            let _ = DestroyWindow(state.bar_hwnd);
        }
        drop(state);
        crate::memory::reclaim_after_transient_close();
    }
}

fn hwnd_screen_rect(hwnd: HWND) -> PhysicalRect {
    let mut rc = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rc) }.is_ok() {
        PhysicalRect::from_ltrb(rc.left, rc.top, rc.right, rc.bottom)
    } else {
        PhysicalRect::default()
    }
}

fn render_active_popup(state: &RecordSessionState) {
    let (Some(kind), Some(placement)) = (state.active_popup, state.popup_placement.as_ref()) else {
        return;
    };
    let selected = match kind {
        RecordPopupKind::Delay => state.delay_idx,
        RecordPopupKind::Format => state.format_idx,
        RecordPopupKind::Fps => state.fps_idx,
        RecordPopupKind::Audio => state.audio_idx,
    };
    render_record_popup(
        state.popup_hwnd,
        kind,
        placement,
        selected,
        state.popup_hovered,
        &state.fonts,
        state.layout.m.scale,
    );
}

fn update_active_popup_placement(state: &mut RecordSessionState) -> bool {
    let Some(kind) = state.active_popup else {
        state.popup_placement = None;
        return false;
    };
    let scale = state.layout.m.scale;
    let card_w = (kind.card_width_base() * scale).round() as i32;
    let anchor = state.layout.button_rect(kind.trigger_button());
    state.popup_placement =
        compute_popover_placement(state.bar_hwnd, anchor, card_w, kind.items().len(), scale);
    state.popup_placement.is_some()
}

fn set_active_popup(state: &mut RecordSessionState, next: Option<RecordPopupKind>) {
    if state.active_popup == next {
        return;
    }
    state.active_popup = next;
    state.popup_hovered = None;
    if next.is_some() {
        state.tooltip.hide();
        if update_active_popup_placement(state) {
            render_active_popup(state);
            unsafe {
                let _ = ShowWindow(state.popup_hwnd, SW_SHOWNOACTIVATE);
            }
        }
    } else {
        state.popup_placement = None;
        unsafe {
            let _ = ShowWindow(state.popup_hwnd, SW_HIDE);
        }
    }
    state.sync_hud_exclusions();
    unsafe {
        let _ = InvalidateRect(state.bar_hwnd, None, false);
    }
}

fn begin_recording_now(state: &mut RecordSessionState) {
    set_active_popup(state, None);
    state.hud_shared.reset();
    if let Some(overlay) = state.hud_overlay.as_mut() {
        overlay.hide();
    }

    let burn_hud = state
        .hud_overlay
        .as_ref()
        .is_none_or(InputHudOverlay::should_burn_into_frames);
    let worker = RecorderWorker::spawn(WorkerParams {
        rect: state.rect,
        fps: FPS_PRESETS[state.fps_idx],
        delay_secs: DELAY_PRESETS[state.delay_idx],
        format: RecordFormat::ALL[state.format_idx],
        audio: AudioSource::ALL[state.audio_idx],
        scale: state.layout.m.scale,
        burn_hud,
        hud: Arc::clone(&state.hud_shared),
        glyphs: Arc::clone(&state.hud_glyphs),
        controller_hwnd: CONTROLLER_HWND.load(Ordering::Relaxed),
    });

    state.worker = Some(worker);
    state.phase = RecordPhase::Recording;
    state.elapsed_secs = 0;
    state.frame.set_color(DANGER);
    unsafe {
        SetTimer(state.bar_hwnd, TIMER_TICK, 1000, None);
        let _ = InvalidateRect(state.bar_hwnd, None, false);
    }
}

unsafe extern "system" fn record_popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEMOVE => {
            let pt = mouse_point(lparam);
            ACTIVE_RECORD.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    if !state.tracking_popup {
                        track_mouse_leave(hwnd);
                        state.tracking_popup = true;
                    }
                    let next = state.popup_placement.as_ref().and_then(|p| p.hit_item(pt));
                    if next != state.popup_hovered {
                        state.popup_hovered = next;
                        render_active_popup(state);
                    }
                }
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            ACTIVE_RECORD.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.tracking_popup = false;
                    if state.popup_hovered.take().is_some() {
                        render_active_popup(state);
                    }
                }
            });
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let over = ACTIVE_RECORD.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .is_some_and(|s| s.popup_hovered.is_some())
            });
            if apply_cursor(if over {
                CursorKind::Hand
            } else {
                CursorKind::Arrow
            }) {
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN => {
            let pt = mouse_point(lparam);
            ACTIVE_RECORD.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    let hit = state.popup_placement.as_ref().and_then(|p| p.hit_item(pt));
                    if let (Some(kind), Some(idx)) = (state.active_popup, hit) {
                        match kind {
                            RecordPopupKind::Delay => state.delay_idx = idx,
                            RecordPopupKind::Format => {
                                state.format_idx = idx;
                                if RecordFormat::ALL[idx] == RecordFormat::Gif && state.fps_idx > 1
                                {
                                    state.fps_idx = 0; // GIF 默认回落至 15FPS 控体积
                                }
                            }
                            RecordPopupKind::Fps => state.fps_idx = idx,
                            RecordPopupKind::Audio => state.audio_idx = idx,
                        }
                        set_active_popup(state, None);
                    }
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn bar_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            ACTIVE_RECORD.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    let view = state.render_view();
                    render_record_bar(&state.layout, &view, &mut state.bar_bgra, &state.fonts, hdc);
                }
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_MOVE => {
            ACTIVE_RECORD.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.tooltip.hide();
                    if state.active_popup.is_some() && update_active_popup_placement(state) {
                        render_active_popup(state);
                    }
                    state.sync_hud_exclusions();
                }
            });
            LRESULT(0)
        }
        WM_HOTKEY if wparam.0 == HOTKEY_ESC_RECORD as usize => {
            stop_or_close_active_record();
            LRESULT(0)
        }
        WM_HOTKEY if wparam.0 == HOTKEY_STOP_RECORD as usize => {
            if matches!(
                ACTIVE_RECORD.with(|slot| {
                    slot.try_borrow()
                        .ok()
                        .and_then(|g| g.as_ref().map(|st| st.phase))
                }),
                Some(RecordPhase::Recording | RecordPhase::Paused)
            ) {
                stop_or_close_active_record();
            }
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 == VK_ESCAPE.0 as usize => {
            stop_or_close_active_record();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let pt = mouse_point(lparam);
            ACTIVE_RECORD.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    if !state.tracking_bar {
                        track_mouse_leave(hwnd);
                        state.tracking_bar = true;
                    }
                    let hit = state.layout.hit_button(pt);
                    let next = hit.map(|b| b.kind);
                    state.hovering_grip = state.layout.grip_rect.contains(pt);
                    if next != state.hovered {
                        state.hovered = next;
                        if let Some(btn) = hit {
                            let popup_matches = state
                                .active_popup
                                .is_some_and(|k| k.trigger_button() == btn.kind);
                            if popup_matches {
                                state.tooltip.hide();
                            } else {
                                if btn.kind == RecordBtn::RecordToggle
                                    && matches!(
                                        state.phase,
                                        RecordPhase::Recording | RecordPhase::Paused
                                    )
                                {
                                    let stop_key = state.stop_hotkey_label.clone();
                                    state.tooltip.show_for_button(
                                        hwnd,
                                        btn.rect,
                                        "停止并保存",
                                        &[stop_key.as_str()],
                                    );
                                } else {
                                    let (label, keys) = btn.kind.tooltip_parts(
                                        state.phase,
                                        RecordFormat::ALL[state.format_idx],
                                        AudioSource::ALL[state.audio_idx],
                                        state.show_input_hud,
                                    );
                                    state.tooltip.show_for_button(hwnd, btn.rect, label, keys);
                                }
                            }
                        } else {
                            state.tooltip.hide();
                        }
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            ACTIVE_RECORD.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.tracking_bar = false;
                    state.hovering_grip = false;
                    state.tooltip.hide();
                    if state.hovered.take().is_some() {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            });
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let kind = ACTIVE_RECORD.with(|slot| {
                slot.borrow().as_ref().map(|s| {
                    let clickable = match s.hovered {
                        Some(RecordBtn::TimerDelay | RecordBtn::Format | RecordBtn::Fps) => {
                            s.phase == RecordPhase::Idle
                        }
                        Some(RecordBtn::Audio) => {
                            s.phase == RecordPhase::Idle
                                && RecordFormat::ALL[s.format_idx] == RecordFormat::Mp4
                        }
                        Some(RecordBtn::KeyMouseHud) => true,
                        Some(RecordBtn::PauseToggle) => {
                            matches!(s.phase, RecordPhase::Recording | RecordPhase::Paused)
                        }
                        Some(RecordBtn::RecordToggle | RecordBtn::Cancel) => true,
                        None => false,
                    };
                    if clickable {
                        CursorKind::Hand
                    } else if s.hovering_grip {
                        CursorKind::Move
                    } else {
                        CursorKind::Arrow
                    }
                })
            });
            if let Some(k) = kind {
                if apply_cursor(k) {
                    return LRESULT(1);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN => {
            handle_bar_click(hwnd, mouse_point(lparam));
            LRESULT(0)
        }
        WM_TIMER => {
            handle_bar_timer(wparam.0);
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn handle_bar_click(hwnd: HWND, pt: rustpin_core::PhysicalPoint) {
    unsafe {
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(hwnd);
    }
    let clicked = ACTIVE_RECORD.with(|slot| {
        let state = slot.borrow();
        let s = state.as_ref()?;
        if s.layout.grip_rect.contains(pt) {
            return Some(Err(()));
        }
        s.layout.hit_button(pt).map(|b| Ok(b.kind))
    });

    match clicked {
        Some(Err(())) => {
            ACTIVE_RECORD.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.tooltip.hide();
                    set_active_popup(state, None);
                }
            });
            begin_window_drag(hwnd);
        }
        Some(Ok(RecordBtn::TimerDelay)) => toggle_popup(RecordPopupKind::Delay, true),
        Some(Ok(RecordBtn::Format)) => toggle_popup(RecordPopupKind::Format, true),
        Some(Ok(RecordBtn::Fps)) => toggle_popup(RecordPopupKind::Fps, true),
        Some(Ok(RecordBtn::Audio)) => toggle_popup(RecordPopupKind::Audio, false),
        Some(Ok(RecordBtn::KeyMouseHud)) => {
            ACTIVE_RECORD.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.show_input_hud = !state.show_input_hud;
                    state.hud_shared.set_enabled(state.show_input_hud);
                    if !state.show_input_hud {
                        if let Some(overlay) = state.hud_overlay.as_mut() {
                            overlay.hide();
                        }
                    }
                    if let Some(btn) = state
                        .layout
                        .buttons
                        .iter()
                        .find(|b| b.kind == RecordBtn::KeyMouseHud)
                    {
                        let (label, keys) = RecordBtn::KeyMouseHud.tooltip_parts(
                            state.phase,
                            RecordFormat::ALL[state.format_idx],
                            AudioSource::ALL[state.audio_idx],
                            state.show_input_hud,
                        );
                        state.tooltip.show_for_button(hwnd, btn.rect, label, keys);
                    }
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            });
        }
        Some(Ok(RecordBtn::RecordToggle)) => {
            let mut request_stop_save = false;
            let mut pending_countdown: Option<(u32, PhysicalPoint)> = None;
            ACTIVE_RECORD.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    set_active_popup(state, None);
                    match state.phase {
                        RecordPhase::Idle => {
                            save_record_prefs(state);
                            let delay = DELAY_PRESETS[state.delay_idx];
                            if delay == 0 {
                                begin_recording_now(state);
                            } else {
                                state.phase = RecordPhase::Countdown(delay);
                                // 窗口创建放到 RefCell 借用之外，避免同步消息重入状态。
                                pending_countdown = Some((delay, record_rect_center(state)));
                                unsafe {
                                    SetTimer(state.bar_hwnd, TIMER_TICK, 1000, None);
                                    let _ = InvalidateRect(state.bar_hwnd, None, false);
                                }
                            }
                        }
                        RecordPhase::Countdown(_) => {
                            unsafe {
                                let _ = KillTimer(state.bar_hwnd, TIMER_TICK);
                            }
                            state.phase = RecordPhase::Idle;
                            unsafe {
                                let _ = InvalidateRect(state.bar_hwnd, None, false);
                            }
                        }
                        RecordPhase::Recording | RecordPhase::Paused => {
                            request_stop_save = true;
                        }
                    }
                }
            });
            sync_phase_hotkeys();
            if let Some((remaining, center)) = pending_countdown {
                crate::countdown::show(remaining, center);
            }
            if request_stop_save {
                stop_or_close_active_record();
            }
        }
        Some(Ok(RecordBtn::PauseToggle)) => {
            ACTIVE_RECORD.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    match state.phase {
                        RecordPhase::Recording => {
                            state.phase = RecordPhase::Paused;
                            if let Some(w) = &state.worker {
                                w.set_paused(true);
                            }
                            state.frame.set_color(ACCENT);
                            unsafe {
                                let _ = InvalidateRect(state.bar_hwnd, None, false);
                            }
                        }
                        RecordPhase::Paused => {
                            state.phase = RecordPhase::Recording;
                            if let Some(w) = &state.worker {
                                w.set_paused(false);
                            }
                            state.frame.set_color(DANGER);
                            unsafe {
                                let _ = InvalidateRect(state.bar_hwnd, None, false);
                            }
                        }
                        _ => {}
                    }
                }
            });
            sync_phase_hotkeys();
        }
        Some(Ok(RecordBtn::Cancel)) => close_active_record(),
        None => {}
    }
}

fn toggle_popup(kind: RecordPopupKind, allow_gif: bool) {
    ACTIVE_RECORD.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            let fmt_ok = allow_gif || RecordFormat::ALL[state.format_idx] == RecordFormat::Mp4;
            if state.phase == RecordPhase::Idle && fmt_ok {
                let next = if state.active_popup == Some(kind) {
                    None
                } else {
                    Some(kind)
                };
                set_active_popup(state, next);
            }
        }
    });
}

fn handle_bar_timer(timer_id: usize) {
    let mut should_close = false;
    let mut pending_countdown: Option<(u32, PhysicalPoint)> = None;
    let mut hide_countdown = false;
    ACTIVE_RECORD.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if timer_id == TIMER_ESC_FALLBACK {
                if state.esc_guard.poll_fallback_pressed() {
                    should_close = true;
                }
            } else if timer_id == TIMER_HUD {
                if let Some(overlay) = state.hud_overlay.as_mut() {
                    if state.show_input_hud {
                        let now = Instant::now();
                        let snap = state.hud_shared.snapshot(now);
                        overlay.sync(&snap, &state.hud_glyphs, now);
                    } else {
                        overlay.hide();
                    }
                }
            } else if timer_id == TIMER_TICK {
                match state.phase {
                    RecordPhase::Countdown(sec) if sec > 1 => {
                        state.phase = RecordPhase::Countdown(sec - 1);
                        pending_countdown = Some((sec - 1, record_rect_center(state)));
                        unsafe {
                            let _ = InvalidateRect(state.bar_hwnd, None, false);
                        }
                    }
                    RecordPhase::Countdown(_) => {
                        hide_countdown = true;
                        unsafe {
                            let _ = KillTimer(state.bar_hwnd, TIMER_TICK);
                        }
                        begin_recording_now(state);
                    }
                    RecordPhase::Recording => {
                        state.elapsed_secs += 1;
                        unsafe {
                            let _ = InvalidateRect(state.bar_hwnd, None, false);
                        }
                    }
                    _ => {}
                }
            }
        }
    });
    if hide_countdown {
        crate::countdown::hide();
    } else if let Some((remaining, center)) = pending_countdown {
        crate::countdown::show(remaining, center);
    }
    sync_phase_hotkeys();
    if should_close {
        stop_or_close_active_record();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_action_closes_only_when_idle_or_countdown_and_saves_when_active() {
        assert_eq!(esc_action(RecordPhase::Idle), EscAction::CloseOnly);
        assert_eq!(esc_action(RecordPhase::Countdown(3)), EscAction::CloseOnly);
        assert_eq!(esc_action(RecordPhase::Recording), EscAction::StopAndSave);
        assert_eq!(esc_action(RecordPhase::Paused), EscAction::StopAndSave);
    }

    #[test]
    fn phase_hotkey_registration_follows_record_phase() {
        for phase in [
            RecordPhase::Idle,
            RecordPhase::Countdown(3),
            RecordPhase::Countdown(1),
        ] {
            assert_eq!(phase_hotkey_registration(phase), (true, false));
        }
        for phase in [RecordPhase::Recording, RecordPhase::Paused] {
            assert_eq!(phase_hotkey_registration(phase), (false, true));
        }
    }
}
