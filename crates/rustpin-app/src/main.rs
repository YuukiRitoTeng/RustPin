#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod canvas;
mod color_picker;
mod config;
mod countdown;
mod floating_ui;
mod fullscreen_flight;
mod history;
mod history_ui;
mod icons;
mod image_editor;
mod logging;
mod memory;
mod motion;
mod overlay;
mod pin;
mod record_result;
mod record_ui;
mod render;
mod session;
mod settings_ui;
mod sha256;
mod size_editor;
mod stitch_ui;
mod text;
mod theme;
mod toast;
mod translate_ui;
mod update_schedule;
mod updater;

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use rustpin_capture::capture_desktop;
use rustpin_core::{CapturedFrame, PhysicalPoint, PhysicalRect};
use rustpin_platform::system_snip::HOTKEY_SYSTEM_SNIP_ID;
use rustpin_platform::{
    enable_per_monitor_v2, enumerate_monitors, enumerate_visible_windows, is_capture_hotkey_id,
    save_png_with_dialog, write_image_to_clipboard, write_text_to_clipboard, HotKeyRegistration,
    PlatformError, SingleInstance, TrayIcon, CAPTURE_DELAY_SECONDS, CMD_CAPTURE,
    CMD_DELAYED_CAPTURE_BASE, CMD_DISABLE_UPDATE_NOTIFY, CMD_EXIT, CMD_HISTORY, CMD_IGNORE_UPDATE,
    CMD_PIN_CLIPBOARD, CMD_RECENT_COLOR_BASE, CMD_RESTORE_PIN, CMD_SETTINGS, CMD_TOGGLE_PINS,
    CMD_UNTHRU_PINS, CMD_UPDATE, HOTKEY_DELAYED_CAPTURE_ID, HOTKEY_PIN_ID, HOTKEY_QUICK_COPY_ID,
    HOTKEY_TOGGLE_PINS_ID, WM_TRAY_ICON,
};
use tracing::{error, info, warn};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetTimer, SetWindowLongPtrW, TranslateMessage, GWLP_USERDATA, MSG,
    WM_COMMAND, WM_ENDSESSION, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_POWERBROADCAST, WM_QUERYENDSESSION,
    WM_RBUTTONUP, WM_TIMECHANGE, WM_TIMER, WM_USER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};

const TIMER_IDLE_MAINTENANCE: usize = 0x4101;
const IDLE_MAINTENANCE_MS: u32 = 60_000;
const TIMER_TRAY_RETRY: usize = 0x4104;
const TRAY_RETRY_INTERVAL_MS: u32 = 2000;
const MAX_TRAY_RETRY_ATTEMPTS: u32 = 30;
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static SHUTDOWN_SAVE_DONE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn taskbar_created_message_id() -> u32 {
    TASKBAR_CREATED_MSG.load(Ordering::Relaxed)
}

const TIMER_BG_UPDATE_CHECK: usize = 0x4102;
const TIMER_DELAYED_CAPTURE: usize = 0x4103;
const BG_UPDATE_CHECK_INTERVAL_MS: u32 = 60 * 60 * 1000;
const WM_BG_UPDATE_DONE: u32 = WM_USER + 140;
const WM_OPEN_UPDATE_SETTINGS: u32 = WM_USER + 141;

use crate::config::AppConfig;
use crate::history::HistoryStore;
use crate::overlay::{ActiveOverlay, OverlayOptions, PinViewport, WM_CAPTURE_DONE};
use crate::session::CaptureOutcome;
use crate::settings_ui::ActiveHotkeys;

struct AppController {
    hwnd: HWND,
    tray: Option<TrayIcon>,
    tray_retry_attempts: u32,
    system_snip_active: bool,
    capture_hotkey: Option<HotKeyRegistration>,
    capture_extra_hotkeys: Vec<Option<HotKeyRegistration>>,
    quick_copy_hotkey: Option<HotKeyRegistration>,
    delayed_capture_hotkey: Option<HotKeyRegistration>,
    pin_hotkey: Option<HotKeyRegistration>,
    toggle_pins_hotkey: Option<HotKeyRegistration>,
    overlay: Option<ActiveOverlay>,
    delayed_capture_at: Option<Instant>,
    overlay_quick_copy: bool,
    editing_pin: Option<HWND>,
    config: AppConfig,
    history: HistoryStore,
    update_in_flight: bool,
    update_notified_version: String,
}

fn update_interaction_active(c: &AppController) -> bool {
    c.overlay.is_some()
        || c.editing_pin.is_some()
        || c.delayed_capture_at.is_some()
        || record_ui::is_active()
        || image_editor::active_count() > 0
        || settings_ui::is_open()
}

fn maybe_notify_cached_update(hwnd: HWND, controller: &RefCell<AppController>) {
    let Ok(mut c) = controller.try_borrow_mut() else {
        return;
    };
    if update_interaction_active(&c) || !c.config.auto_check_update {
        return;
    }
    let Some(info) = updater::cached_available_update() else {
        return;
    };
    if update_schedule::should_suppress_version(&c.config.skipped_version, &info.latest)
        || c.update_notified_version == info.latest
    {
        return;
    }
    c.update_notified_version.clone_from(&info.latest);
    toast::show_action_toast(
        format!("RustPin 有新版本 {}", info.latest),
        format!(
            "来自 {} · 点击前往设置，右键托盘可关闭提醒",
            info.source.label()
        ),
        hwnd,
        WM_OPEN_UPDATE_SETTINGS,
    );
}

fn register_extra_capture_hotkeys(
    hwnd: HWND,
    specs: &[String],
) -> (Vec<Option<HotKeyRegistration>>, bool) {
    let mut regs = Vec::with_capacity(specs.len());
    let mut conflict = false;
    for (idx, spec) in specs.iter().enumerate() {
        match HotKeyRegistration::register_capture_extra(hwnd, idx, spec) {
            Ok(reg) => regs.push(Some(reg)),
            Err(err) => {
                warn!(index = idx, spec = %spec, "failed to bind extra capture hotkey: {err}");
                regs.push(None);
                conflict = true;
            }
        }
    }
    (regs, conflict)
}

fn format_capture_hotkey_summary(
    system_snip_active: bool,
    primary: Option<&HotKeyRegistration>,
    extras: &[Option<HotKeyRegistration>],
) -> String {
    let mut labels: Vec<&str> = Vec::with_capacity(2 + extras.len());
    if system_snip_active {
        labels.push("Win+Shift+S");
    }
    if let Some(p) = primary {
        labels.push(p.label());
    }
    for reg in extras.iter().flatten() {
        labels.push(reg.label());
    }
    match labels.as_slice() {
        [] => "未绑定".to_string(),
        [only] => (*only).to_string(),
        [first, second] => format!("{first} / {second}"),
        [first, rest @ ..] => format!("{first} (+{})", rest.len()),
    }
}

impl AppController {
    fn active_hotkeys(&self) -> ActiveHotkeys {
        ActiveHotkeys {
            system_snip: self.system_snip_active,
            capture: self
                .capture_hotkey
                .as_ref()
                .map(|h| h.label().to_string())
                .unwrap_or_else(|| "未绑定".into()),
            capture_extra: self
                .capture_extra_hotkeys
                .iter()
                .map(|reg| reg.as_ref().map(|h| h.label().to_string()))
                .collect(),
            quick_copy: self
                .quick_copy_hotkey
                .as_ref()
                .map(|h| h.label().to_string()),
            pin: self.pin_hotkey.as_ref().map(|h| h.label().to_string()),
            delayed_capture: self
                .delayed_capture_hotkey
                .as_ref()
                .map(|h| h.label().to_string()),
            toggle_pins: self
                .toggle_pins_hotkey
                .as_ref()
                .map(|h| h.label().to_string()),
        }
    }

    fn capture_summary_label(&self) -> String {
        format_capture_hotkey_summary(
            self.system_snip_active,
            self.capture_hotkey.as_ref(),
            &self.capture_extra_hotkeys,
        )
    }

    fn visible_available_update(&self) -> Option<String> {
        if !self.config.auto_check_update {
            return None;
        }
        let info = updater::cached_available_update()?;
        if update_schedule::should_suppress_version(&self.config.skipped_version, &info.latest) {
            return None;
        }
        Some(info.latest)
    }

    fn build_tray_tooltip(&self) -> String {
        let cap = self.capture_summary_label();
        let base = match self.pin_hotkey.as_ref().map(|h| h.label()) {
            Some(p) => format!("RustPin ({cap} / {p})"),
            None => format!("RustPin ({cap})"),
        };
        match self.visible_available_update() {
            Some(latest) => format!("{base} · 有新版本 {latest}"),
            None => base,
        }
    }

    fn refresh_tray_tooltip(&self) {
        let tooltip = self.build_tray_tooltip();
        if let Some(tray) = &self.tray {
            tray.update_tooltip(&tooltip);
        }
    }

    /// 释放旧热键并按当前配置重新注册全局热键，返回冲突提示（如有）。
    fn rebind_hotkeys(&mut self) -> Option<String> {
        self.capture_hotkey = None;
        self.capture_extra_hotkeys.clear();
        self.quick_copy_hotkey = None;
        self.delayed_capture_hotkey = None;
        self.pin_hotkey = None;
        self.toggle_pins_hotkey = None;

        let mut any_conflict = false;
        match HotKeyRegistration::register_capture(self.hwnd, &self.config.hotkey_capture) {
            Ok(reg) => self.capture_hotkey = reg,
            Err(err) => {
                warn!("failed to bind capture hotkey: {err}");
                any_conflict = true;
            }
        }
        let (extra_regs, extra_conflict) =
            register_extra_capture_hotkeys(self.hwnd, &self.config.hotkey_capture_extra);
        self.capture_extra_hotkeys = extra_regs;
        any_conflict |= extra_conflict;

        match HotKeyRegistration::register_quick_copy(self.hwnd, &self.config.hotkey_quick_copy) {
            Ok(reg) => self.quick_copy_hotkey = reg,
            Err(err) => {
                warn!("failed to bind quick-copy hotkey: {err}");
                any_conflict = true;
            }
        }
        match HotKeyRegistration::register_delayed_capture(
            self.hwnd,
            &self.config.hotkey_delayed_capture,
        ) {
            Ok(reg) => self.delayed_capture_hotkey = reg,
            Err(err) => {
                warn!("failed to bind delayed-capture hotkey: {err}");
                any_conflict = true;
            }
        }
        match HotKeyRegistration::register_pin(self.hwnd, &self.config.hotkey_pin) {
            Ok(reg) => self.pin_hotkey = reg,
            Err(err) => {
                warn!("failed to bind pin hotkey: {err}");
                any_conflict = true;
            }
        }
        match HotKeyRegistration::register_toggle_pins(self.hwnd, &self.config.hotkey_toggle_pins) {
            Ok(reg) => self.toggle_pins_hotkey = reg,
            Err(err) => {
                warn!("failed to bind toggle-pins hotkey: {err}");
                any_conflict = true;
            }
        }

        self.refresh_tray_tooltip();

        any_conflict.then(|| "部分快捷键被占用，请在设置中更换".to_string())
    }

    fn apply_config(&mut self, next: AppConfig) -> (ActiveHotkeys, Option<String>) {
        let auto_check_changed = self.config.update_check_interval != next.update_check_interval;
        let update_source_changed = self.config.update_source != next.update_source;
        let old_hotkeys = (
            self.config.hotkey_capture.clone(),
            self.config.hotkey_capture_extra.clone(),
            self.config.hotkey_quick_copy.clone(),
            self.config.hotkey_delayed_capture.clone(),
            self.config.hotkey_pin.clone(),
            self.config.hotkey_toggle_pins.clone(),
        );
        self.config.merge_settings_edits(&next);
        let hotkeys_changed = old_hotkeys.0 != self.config.hotkey_capture
            || old_hotkeys.1 != self.config.hotkey_capture_extra
            || old_hotkeys.2 != self.config.hotkey_quick_copy
            || old_hotkeys.3 != self.config.hotkey_delayed_capture
            || old_hotkeys.4 != self.config.hotkey_pin
            || old_hotkeys.5 != self.config.hotkey_toggle_pins;

        let expected_history_dir = AppConfig::app_data_dir().join("history");
        if self.history.root() != expected_history_dir {
            self.history = HistoryStore::open(expected_history_dir);
            history_ui::refresh_if_open();
        }
        pin::apply_pin_preferences(
            &self.config.pin_card_style,
            &self.config.pin_double_click,
            self.config.pin_default_topmost,
        );
        motion::set_ui_animation_enabled(self.config.ui_animation);
        if update_source_changed {
            self.config.update_etag.clear();
            updater::set_cached_available_update(None);
        }
        if !self.config.auto_check_update {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_BG_UPDATE_CHECK);
            }
            updater::set_cached_available_update(None);
        } else if auto_check_changed || update_source_changed {
            let delay = 60_000 + (update_schedule::unix_now() % 60_001) as u32;
            unsafe {
                let _ = SetTimer(self.hwnd, TIMER_BG_UPDATE_CHECK, delay, None);
            }
        }
        let mut warning = if hotkeys_changed {
            self.rebind_hotkeys()
        } else {
            if auto_check_changed {
                self.refresh_tray_tooltip();
            }
            None
        };
        // 主线程统一把合并后的最新配置写盘（用户在设置页主动修改，merge_settings_edits 已解除保护标志）。
        if let Err(err) = self.config.save() {
            warn!("failed to save merged settings config: {err}");
            warning = Some(format!("保存配置失败：{err}"));
        }
        (self.active_hotkeys(), warning)
    }

    fn remember_selection(&mut self, rect: PhysicalRect) {
        if self.config.last_selection != Some(rect) {
            self.config.last_selection = Some(rect);
            if let Err(err) = self.config.save() {
                warn!("failed to persist last selection: {err}");
            }
        }
    }

    fn archive_capture(&mut self, frame: &CapturedFrame, kind: &str, auto_save: bool) {
        if let Err(err) = self
            .history
            .record_frame(frame, kind, self.config.history_limit)
        {
            error!("failed to record capture history: {err}");
        }
        if auto_save && self.config.auto_save {
            let dir = PathBuf::from(&self.config.save_dir);
            if std::fs::create_dir_all(&dir).is_ok() {
                if let Ok(bytes) = frame.encode_png() {
                    match crate::config::write_unique_png(
                        &dir,
                        &self.config.format_auto_save_filename(),
                        &bytes,
                    ) {
                        Ok(path) => info!(path = %path.display(), "auto-saved screenshot"),
                        Err(err) => error!("auto-save PNG failed: {err}"),
                    }
                }
            }
        }
    }

    /// 一键框选复制到剪贴板：若当前正处于截图蒙层中，直接将当前选区/悬停区域复制到剪贴板；
    /// 否则进入直拷选区蒙层，框选/点选松手后立即复制到剪贴板且不弹出工具栏。
    fn trigger_quick_copy_capture(&mut self) {
        if let Some(overlay) = &self.overlay {
            if overlay.confirm_copy() {
                self.overlay_quick_copy = true;
            }
            return;
        }
        self.start_capture_with_mode(true, false);
    }

    fn start_capture(&mut self) {
        self.start_capture_with_mode(false, false);
    }

    /// 延时结束后再采集桌面，给用户留出打开目标菜单或弹窗的时间。
    fn schedule_delayed_capture(&mut self, seconds: u32) {
        if self.overlay.is_some() {
            return;
        }
        let duration = Duration::from_secs(u64::from(seconds));
        let deadline = Instant::now() + duration;
        if unsafe { SetTimer(self.hwnd, TIMER_DELAYED_CAPTURE, 32, None) } == 0 {
            error!("failed to schedule delayed capture");
            return;
        }
        self.delayed_capture_at = Some(deadline);
        toast::hide_capture_feedback();
        toast::show_capture_delay(deadline, duration);
    }

    fn start_capture_with_mode(&mut self, quick_copy_mode: bool, system_snip_mode: bool) {
        if self.delayed_capture_at.take().is_some() {
            let _ = unsafe { KillTimer(self.hwnd, TIMER_DELAYED_CAPTURE) };
        }
        if toast::hide_capture_feedback() {
            // 等待桌面合成移除浮层，再采集屏幕。
            let _ = unsafe { DwmFlush() };
        }
        if self.overlay.is_some() {
            return;
        }

        let started = Instant::now();
        let monitors = match enumerate_monitors() {
            Ok(m) if !m.is_empty() => m,
            Ok(_) => {
                warn!("no display monitors detected");
                return;
            }
            Err(err) => {
                error!("monitor enumeration failed: {err}");
                return;
            }
        };

        // 在创建 Overlay 之前先采集可见窗口轮廓并冻结桌面帧，防止抢占焦点导致悬浮弹窗消失。
        let snapshot = match capture_desktop(&monitors) {
            Ok(frame) => frame,
            Err(err) => {
                error!("desktop capture failed: {err}");
                return;
            }
        };
        let snap_rects = enumerate_visible_windows(snapshot.bounds);

        match ActiveOverlay::start(
            self.hwnd,
            monitors,
            snapshot,
            snap_rects,
            OverlayOptions {
                show_shortcut_guide: self.config.show_shortcut_guide,
                default_window_snap: self.config.default_window_snap,
                quick_copy_mode,
                system_snip_mode,
                last_selection: self.config.last_selection,
                initial_selection: None,
                annotation_prefs: self.config.annotation.clone(),
                pin_viewport: None,
                ui_animation: self.config.ui_animation,
                glass_effect: self.config.glass_effect,
                snip_lens_max: self.config.snip_lens_max_factor(),
                snip_jelly_zeta: self.config.snip_jelly_zeta() as f32,
            },
        ) {
            Ok(overlay) => {
                self.editing_pin = None;
                self.overlay_quick_copy = quick_copy_mode || system_snip_mode;
                self.overlay = Some(overlay);
                crate::record_ui::set_esc_suspended(true);
                crate::stitch_ui::set_esc_suspended(true);
                info!(
                    elapsed_ms = started.elapsed().as_millis(),
                    quick_copy_mode, system_snip_mode, "capture overlay ready"
                );
            }
            Err(err) => error!("failed to open capture overlays: {err}"),
        }
    }

    /// 打开贴图二次标注：将原分辨率贴图合成到桌面画布并预选中该区域，复用完整矢量标注工具栏。
    fn start_pin_annotate(&mut self, pin_hwnd: HWND, pin_frame: CapturedFrame) {
        if self.overlay.is_some() {
            return;
        }
        let mut monitors = match enumerate_monitors() {
            Ok(m) if !m.is_empty() => m,
            _ => return,
        };

        let origin = PhysicalPoint::new(pin_frame.bounds.x, pin_frame.bounds.y);
        let monitor_index = monitors
            .iter()
            .position(|monitor| monitor.bounds.contains(origin))
            .or_else(|| monitors.iter().position(|monitor| monitor.is_primary))
            .unwrap_or(0);
        let bounds = monitors[monitor_index].bounds;
        let (snapshot, initial_selection, pin_viewport) = if pin_hwnd.0.is_null()
            || pin_frame.width() > bounds.width
            || pin_frame.height() > bounds.height
        {
            monitors = vec![monitors.swap_remove(monitor_index)];
            let viewport = PinViewport::new(pin_frame, &monitors[0]);
            let snapshot = CapturedFrame {
                bounds,
                bgra: [38, 32, 30, 255].repeat(bounds.width as usize * bounds.height as usize),
            };
            (snapshot, None, Some(viewport))
        } else {
            let mut snapshot = match capture_desktop(&monitors) {
                Ok(frame) => frame,
                Err(err) => {
                    error!("desktop capture failed for pin annotate: {err}");
                    return;
                }
            };
            let placed = place_frame_onto_snapshot(&mut snapshot, &pin_frame);
            (snapshot, Some(placed), None)
        };
        match ActiveOverlay::start(
            self.hwnd,
            monitors,
            snapshot,
            Vec::new(),
            OverlayOptions {
                show_shortcut_guide: false,
                default_window_snap: true,
                quick_copy_mode: false,
                system_snip_mode: false,
                last_selection: self.config.last_selection,
                initial_selection,
                annotation_prefs: self.config.annotation.clone(),
                pin_viewport,
                ui_animation: self.config.ui_animation,
                glass_effect: self.config.glass_effect,
                snip_lens_max: self.config.snip_lens_max_factor(),
                snip_jelly_zeta: self.config.snip_jelly_zeta() as f32,
            },
        ) {
            Ok(overlay) => {
                self.editing_pin = Some(pin_hwnd);
                self.overlay_quick_copy = false;
                self.overlay = Some(overlay);
                crate::record_ui::set_esc_suspended(true);
                crate::stitch_ui::set_esc_suspended(true);
                info!("opened vector annotation editor for pinned image");
            }
            Err(err) => error!("failed to open pin annotation overlay: {err}"),
        }
    }

    fn complete_capture(&mut self) -> Option<CapturedFrame> {
        let overlay = self.overlay.take()?;
        let editing_pin = self.editing_pin.take();
        let quick_copy = self.overlay_quick_copy;
        self.overlay_quick_copy = false;

        // 先销毁所有全屏置顶 Overlay，再持久化标注样式偏好并执行剪贴板/保存/贴图动作。
        let (snapshot, outcome, next_prefs) = overlay.take_result();
        if self.config.annotation != next_prefs {
            self.config.annotation = next_prefs;
            if let Err(err) = self.config.save() {
                warn!("failed to persist annotation prefs: {err}");
            }
        }
        let pending_save = outcome.and_then(|outcome| {
            self.handle_capture_outcome(snapshot, outcome, editing_pin, quick_copy)
        });
        memory::reclaim_with_overlay_state(false);
        pending_save
    }

    fn run_early_fullscreen_action(
        &mut self,
        frame: CapturedFrame,
        rect: PhysicalRect,
        is_save: bool,
    ) -> Option<CapturedFrame> {
        self.remember_selection(rect);
        if is_save {
            Some(frame)
        } else {
            self.archive_capture(&frame, "复制", true);
            match write_image_to_clipboard(&frame) {
                Ok(()) => info!("fullscreen flight copied screenshot to clipboard"),
                Err(err) => error!("fullscreen flight clipboard write failed: {err}"),
            }
            None
        }
    }

    fn handle_capture_outcome(
        &mut self,
        snapshot: CapturedFrame,
        outcome: CaptureOutcome,
        editing_pin: Option<HWND>,
        quick_copy: bool,
    ) -> Option<CapturedFrame> {
        match outcome {
            CaptureOutcome::Cancelled => info!("capture cancelled"),
            CaptureOutcome::OpenHistory => {
                if let Err(err) = history_ui::open_history_window() {
                    error!("failed to open history window from overlay: {err}");
                }
            }
            CaptureOutcome::CopyColor(color) => match write_text_to_clipboard(&color) {
                Ok(()) => {
                    self.config.push_recent_color(&color);
                    let _ = self.config.save();
                    info!(%color, "copied color to clipboard");
                }
                Err(err) => error!("failed to copy color: {err}"),
            },
            CaptureOutcome::CopyImage(rect) => {
                if editing_pin.is_none() {
                    self.remember_selection(rect);
                }
                let cropped = capture_image(snapshot, rect)?;
                self.archive_capture(&cropped, "复制", true);
                match write_image_to_clipboard(&cropped) {
                    Ok(()) => {
                        if quick_copy {
                            toast::show_capture_copied();
                        }
                        info!(
                            width = cropped.width(),
                            height = cropped.height(),
                            quick_copy,
                            "copied screenshot to clipboard"
                        );
                    }
                    Err(err) => {
                        error!("clipboard write failed: {err}");
                        if quick_copy {
                            toast::show_pill_toast("写入剪贴板失败".into());
                        }
                    }
                }
            }
            CaptureOutcome::SaveImage(rect) => {
                if editing_pin.is_none() {
                    self.remember_selection(rect);
                }
                return capture_image(snapshot, rect);
            }
            CaptureOutcome::PinImage(rect) => {
                if editing_pin.is_none() {
                    self.remember_selection(rect);
                }
                let cropped = capture_image(snapshot, rect)?;
                self.archive_capture(&cropped, "贴图", true);
                if let Some(pin_hwnd) = editing_pin {
                    match pin::replace_pin_frame(pin_hwnd, cropped) {
                        Ok(()) => {
                            info!("updated pinned image with annotations");
                            return None;
                        }
                        Err(frame) => {
                            self.spawn_pin(frame);
                            return None;
                        }
                    }
                }
                self.spawn_pin(cropped);
            }
            CaptureOutcome::TranslateImage(rect) => {
                if editing_pin.is_none() {
                    self.remember_selection(rect);
                }
                let cropped = capture_image(snapshot, rect)?;
                let ocr_cfg = self.config.to_ocr_config();
                match translate_ui::spawn_translate_window(cropped, ocr_cfg) {
                    Ok(()) => info!("opened screenshot translation window"),
                    Err(err) => error!("failed to open translation window: {err}"),
                }
            }
            CaptureOutcome::LongScreenshot(rect) => {
                self.remember_selection(rect);
                match stitch_ui::spawn_stitch_session(rect) {
                    Ok(()) => info!("started long screenshot session"),
                    Err(err) => error!("failed to start long screenshot: {err}"),
                }
            }
            CaptureOutcome::RecordScreen(rect) => {
                self.remember_selection(rect);
                match record_ui::spawn_record_session(rect) {
                    Ok(()) => info!("started screen recording session"),
                    Err(err) => error!("failed to start screen recording: {err}"),
                }
            }
        }
        None
    }

    fn spawn_pin(&self, frame: CapturedFrame) {
        match pin::spawn_pin_window(frame) {
            Ok(()) => info!("pinned screenshot to desktop"),
            Err(err) => error!("failed to spawn pin window: {err}"),
        }
    }
}

fn prepare_shutdown_recording_save() {
    if SHUTDOWN_SAVE_DONE.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    record_ui::finish_active_record_for_exit(Duration::from_secs(10));
}

/// 在不持有控制器借用的情况下弹出保存对话框；保存结束后再重新借用归档与刷新历史窗口。
fn run_save_dialog_outside_borrow(
    hwnd: HWND,
    controller: &RefCell<AppController>,
    frame: CapturedFrame,
    kind: &'static str,
) {
    match save_png_with_dialog(hwnd, &frame) {
        Ok(Some(path)) => info!(path = %path.display(), kind, "saved screenshot via dialog"),
        Ok(None) => info!("save dialog dismissed"),
        Err(err) => error!(kind, "failed to save PNG: {err}"),
    }
    let mut attempts = 0u32;
    loop {
        match controller.try_borrow_mut() {
            Ok(mut c) => {
                c.archive_capture(&frame, kind, false);
                drop(c);
                history_ui::refresh_if_open();
                break;
            }
            Err(_) if attempts < 100 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(_) => {
                warn!("controller busy after save dialog; skipped post-save archive");
                break;
            }
        }
    }
}

fn apply_config_via_ptr(ctrl_addr: usize, next: AppConfig) -> (ActiveHotkeys, Option<String>) {
    let cell = unsafe { &*(ctrl_addr as *const RefCell<AppController>) };
    if let Ok(mut c) = cell.try_borrow_mut() {
        c.apply_config(next)
    } else {
        warn!("settings apply_config deferred: controller currently borrowed");
        (
            ActiveHotkeys::default(),
            Some("控制器正忙，请稍后重试".to_string()),
        )
    }
}

fn run_snip_bar_bench(seconds: f64, out_csv: &str) -> Result<String, String> {
    use std::time::Duration;
    use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, MOUSEINPUT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetSystemMetrics, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };

    unsafe { timeBeginPeriod(1) };
    let monitors = enumerate_monitors().map_err(|e| format!("monitors: {e}"))?;
    if monitors.is_empty() {
        return Err("no monitors".into());
    }
    let snapshot = capture_desktop(&monitors).map_err(|e| format!("capture: {e}"))?;
    let snap_rects = enumerate_visible_windows(snapshot.bounds);
    let cfg = crate::config::AppConfig::default();
    let options = OverlayOptions {
        show_shortcut_guide: cfg.show_shortcut_guide,
        default_window_snap: cfg.default_window_snap,
        quick_copy_mode: true,
        system_snip_mode: true,
        last_selection: None,
        initial_selection: None,
        annotation_prefs: cfg.annotation.clone(),
        pin_viewport: None,
        ui_animation: true,
        glass_effect: cfg.glass_effect,
        snip_lens_max: cfg.snip_lens_max_factor(),
        snip_jelly_zeta: cfg.snip_jelly_zeta() as f32,
    };
    let overlay = ActiveOverlay::start(
        windows::Win32::Foundation::HWND::default(),
        monitors,
        snapshot,
        snap_rects,
        options,
    )
    .map_err(|e| format!("overlay start: {e}"))?;
    let bar_rect = overlay
        .system_snip_bar_rect()
        .ok_or_else(|| "system snip bar layout missing".to_string())?;

    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        let move_to = |x: i32, y: i32| {
            let nx = (((x - vx) as i64 * 65535) / i64::from(vw.max(1) - 1).max(1)) as i32;
            let ny = (((y - vy) as i64 * 65535) / i64::from(vh.max(1) - 1).max(1)) as i32;
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: nx,
                        dy: ny,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            let _ = SendInput(&[input], size_of::<INPUT>() as i32);
        };

        let start = Instant::now();
        let total_secs = seconds + 0.45;
        let amp = (bar_rect.width as f32 * 0.46).round() as i32;
        let cx = bar_rect.x + bar_rect.width as i32 / 2;
        let cy = bar_rect.y + bar_rect.height as i32 / 2;
        let mut msg = MSG::default();
        let mut started_log = false;
        let mut last_move = Instant::now();
        while start.elapsed().as_secs_f64() < total_secs {
            let t = start.elapsed().as_secs_f64();
            if !started_log && t >= 0.45 {
                crate::overlay::start_snip_bar_frame_log();
                started_log = true;
            }
            if last_move.elapsed().as_millis() >= 3 {
                let phase = t * std::f64::consts::PI * 2.0 * 2.2;
                let x = cx + (phase.sin() * amp as f64).round() as i32;
                move_to(x, cy);
                last_move = Instant::now();
            }
            while PeekMessageW(
                &mut msg,
                windows::Win32::Foundation::HWND::default(),
                0,
                0,
                PM_REMOVE,
            )
            .as_bool()
            {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let (rows, segs, dwm_fails, timer_fb) = crate::overlay::stop_snip_bar_frame_log();

        let mut csv = String::from("interval_ms,compose_ms\n");
        let mut intervals: Vec<f64> = Vec::new();
        let mut costs: Vec<f64> = Vec::new();
        for (iv, c) in &rows {
            csv.push_str(&format!("{iv:.3},{c:.3}\n"));
            intervals.push(*iv);
            costs.push(*c);
        }
        std::fs::write(out_csv, csv).map_err(|e| format!("write csv: {e}"))?;
        // CSV 已写完，保持光标静止并再驱动 2.5s 供外部抓稳定帧截图
        let hold_start = Instant::now();
        let hold_cx = bar_rect.x + bar_rect.width as i32 / 2;
        let hold_cy = bar_rect.y + bar_rect.height as i32 / 2;
        move_to(hold_cx, hold_cy);
        while hold_start.elapsed().as_secs_f64() < 2.5 {
            while PeekMessageW(
                &mut msg,
                windows::Win32::Foundation::HWND::default(),
                0,
                0,
                PM_REMOVE,
            )
            .as_bool()
            {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(overlay);
        timeEndPeriod(1);
        let mut seg_avg = [0.0f64; 4];
        for s in &segs {
            for k in 0..4 {
                seg_avg[k] += s[k];
            }
        }
        let sn = segs.len().max(1) as f64;
        for v in &mut seg_avg {
            *v /= sn;
        }
        intervals.sort_by(|a, b| a.partial_cmp(b).unwrap());
        costs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let n = intervals.len().max(1);
        let median = intervals.get(n / 2).copied().unwrap_or(0.0);
        let max_iv = intervals.last().copied().unwrap_or(0.0);
        let over33 = intervals.iter().filter(|v| **v > 33.0).count();
        let avg_cost = costs.iter().sum::<f64>() / n as f64;
        let p95_cost = costs
            .get((n as f32 * 0.95) as usize)
            .copied()
            .unwrap_or(0.0);
        let max_cost = costs.last().copied().unwrap_or(0.0);
        Ok(format!(
            "BENCH_SUMMARY frames={} median_interval_ms={:.3} mean_interval_ms={:.3} max_interval_ms={:.3} over_33ms={} avg_compose_ms={:.3} p95_compose_ms={:.3} max_compose_ms={:.3} seg_sdf={:.3} seg_draw={:.3} seg_text={:.3} seg_ulw={:.3} dwm_avg_ms={:.3} dwm_fails={} timer_fallback={} csv={}",
            rows.len(), median, intervals.iter().sum::<f64>() / n as f64, max_iv, over33, avg_cost, p95_cost, max_cost, seg_avg[0], seg_avg[1], seg_avg[2], seg_avg[3], crate::overlay::dwm_flush_avg_ms(), dwm_fails, timer_fb, out_csv
        ))
    }
}

fn main() {
    logging::init_logging();
    enable_per_monitor_v2();

    let args: Vec<String> = std::env::args().collect();
    let _instance = match SingleInstance::acquire() {
        Ok(lock) => lock,
        Err(PlatformError::AlreadyRunning) => {
            if matches!(
                args.get(1).map(String::as_str),
                Some("--render-settings" | "--bench-snipbar")
            ) {
                eprintln!("RustPin 主实例已在运行，调试参数已拒绝启动（避免绕过单实例锁）");
                std::process::exit(2);
            }
            warn!("RustPin is already running");
            return;
        }
        Err(err) => {
            error!("single-instance lock failed: {err}");
            return;
        }
    };
    if args.get(1).map(String::as_str) == Some("--render-settings") {
        let tab = args.get(2).map(String::as_str).unwrap_or("通用");
        let theme = args.get(3).map(String::as_str).unwrap_or("light");
        let scale = args
            .get(4)
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(1.25);
        let out = args.get(5).map(String::as_str).unwrap_or("settings.png");
        match settings_ui::render_settings_to_png(tab, theme, scale, out) {
            Ok(()) => {
                println!("RENDER_OK {out}");
                std::process::exit(0);
            }
            Err(err) => {
                eprintln!("RENDER_ERR {err}");
                std::process::exit(2);
            }
        }
    }
    if args.get(1).map(String::as_str) == Some("--bench-snipbar") {
        let secs = args
            .get(2)
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(3.0);
        let out = args.get(3).map(String::as_str).unwrap_or("snip-bench.csv");
        match run_snip_bar_bench(secs, out) {
            Ok(summary) => {
                println!("{summary}");
                std::process::exit(0);
            }
            Err(err) => {
                eprintln!("BENCH_ERR {err}");
                std::process::exit(3);
            }
        }
    }

    updater::cleanup_stale_update_files();
    if let Err(err) = run_app() {
        error!("fatal error: {err}");
    }
}

fn run_app() -> Result<(), PlatformError> {
    let hinstance = unsafe { GetModuleHandleW(None)? };
    let class_name = w!("RustPin.ControllerWindow");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(controller_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&wc);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name,
            w!("RustPin"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )?
    };

    let config = AppConfig::load();
    updater::restore_cached_from_config(&config);
    pin::apply_pin_preferences(
        &config.pin_card_style,
        &config.pin_double_click,
        config.pin_default_topmost,
    );
    motion::set_ui_animation_enabled(config.ui_animation);
    let capture_hotkey = HotKeyRegistration::register_capture(hwnd, &config.hotkey_capture)
        .ok()
        .flatten();
    let (capture_extra_hotkeys, _) =
        register_extra_capture_hotkeys(hwnd, &config.hotkey_capture_extra);
    let quick_copy_hotkey =
        HotKeyRegistration::register_quick_copy(hwnd, &config.hotkey_quick_copy)
            .ok()
            .flatten();
    let delayed_capture_hotkey =
        HotKeyRegistration::register_delayed_capture(hwnd, &config.hotkey_delayed_capture)
            .ok()
            .flatten();
    let pin_hotkey = HotKeyRegistration::register_pin(hwnd, &config.hotkey_pin)
        .ok()
        .flatten();
    let toggle_pins_hotkey =
        HotKeyRegistration::register_toggle_pins(hwnd, &config.hotkey_toggle_pins)
            .ok()
            .flatten();

    let capture_label =
        format_capture_hotkey_summary(false, capture_hotkey.as_ref(), &capture_extra_hotkeys);
    let tooltip = match pin_hotkey.as_ref().map(|h| h.label()) {
        Some(p) => format!("RustPin ({capture_label} / {p})"),
        None => format!("RustPin ({capture_label})"),
    };
    let tray = TrayIcon::create(hwnd, &tooltip).ok();
    if tray.is_none() {
        warn!("initial tray icon creation failed; will retry in background");
    }
    TASKBAR_CREATED_MSG.store(
        unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        Ordering::Relaxed,
    );

    let auto_check_update = config.auto_check_update;
    let controller = Box::new(RefCell::new(AppController {
        hwnd,
        tray,
        tray_retry_attempts: 0,
        system_snip_active: false,
        capture_hotkey,
        capture_extra_hotkeys,
        quick_copy_hotkey,
        delayed_capture_hotkey,
        pin_hotkey,
        toggle_pins_hotkey,
        overlay: None,
        delayed_capture_at: None,
        overlay_quick_copy: false,
        editing_pin: None,
        config,
        history: HistoryStore::open_default(),
        update_in_flight: false,
        update_notified_version: String::new(),
    }));
    pin::set_controller_hwnd(hwnd);
    record_ui::set_controller_hwnd(hwnd);
    settings_ui::set_controller_hwnd(hwnd);
    history_ui::set_controller_hwnd(hwnd);
    rustpin_platform::clipboard::set_clipboard_notify_hwnd(hwnd);
    let controller_ptr = Box::into_raw(controller);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, controller_ptr as isize);
        SetTimer(hwnd, TIMER_IDLE_MAINTENANCE, IDLE_MAINTENANCE_MS, None);
        if auto_check_update {
            let delay = 60_000 + (update_schedule::unix_now() % 60_001) as u32;
            SetTimer(hwnd, TIMER_BG_UPDATE_CHECK, delay, None);
        }
        if (*controller_ptr)
            .try_borrow()
            .ok()
            .is_some_and(|c| c.tray.is_none())
        {
            SetTimer(hwnd, TIMER_TRAY_RETRY, TRAY_RETRY_INTERVAL_MS, None);
        }
    }
    {
        let controller = unsafe { &*controller_ptr }.borrow();
        if controller.config.notify_on_startup
            && controller.tray.as_ref().is_some_and(|t| {
                !t.show_notification("RustPin 已启动", "RustPin 正在系统托盘运行。")
            })
        {
            warn!("failed to send RustPin startup notification");
        }
    }
    // 默认接管 Win+Shift+S；安装失败时保留系统原行为及显式配置的其他热键。
    let system_snip = match rustpin_platform::system_snip::SystemSnipHotkey::install(hwnd) {
        Ok(hook) => Some(hook),
        Err(err) => {
            warn!("system snip hotkey unavailable: {err}");
            None
        }
    };

    {
        let mut controller = unsafe { &*controller_ptr }
            .try_borrow_mut()
            .expect("startup controller borrow");
        controller.system_snip_active = system_snip.is_some();
        controller.refresh_tray_tooltip();
        info!(hotkey = %controller.capture_summary_label(), "RustPin ready in system tray");
    }

    // 启动完成后立即修剪初始工作集，压低常驻内存基线。
    rustpin_platform::trim_working_set();

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // 先卸载截图钩子，防止退出期间继续向控制窗口投递消息。
        drop(system_snip);
        let _ = KillTimer(hwnd, TIMER_IDLE_MAINTENANCE);
        let _ = KillTimer(hwnd, TIMER_BG_UPDATE_CHECK);
        let _ = KillTimer(hwnd, TIMER_DELAYED_CAPTURE);
        let _ = KillTimer(hwnd, TIMER_TRAY_RETRY);
        toast::hide_capture_feedback();
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let _ = DestroyWindow(hwnd);
        drop(Box::from_raw(controller_ptr));
    }

    Ok(())
}

unsafe extern "system" fn controller_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<AppController>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let controller = &*ptr;

    if msg == taskbar_created_message_id() {
        if let Ok(mut c) = controller.try_borrow_mut() {
            let readded = c.tray.as_ref().is_some_and(|t| t.readd());
            if !readded {
                let tip = c.build_tray_tooltip();
                if let Ok(tray) = TrayIcon::create(hwnd, &tip) {
                    c.tray = Some(tray);
                }
            }
            c.refresh_tray_tooltip();
        }
        return LRESULT(0);
    }

    match msg {
        WM_HOTKEY => {
            if settings_ui::is_recording_hotkey() {
                return LRESULT(0);
            }
            match wparam.0 as i32 {
                id if is_capture_hotkey_id(id) => {
                    if let Ok(mut c) = controller.try_borrow_mut() {
                        c.start_capture();
                    } else {
                        let _ = PostMessageW(hwnd, msg, wparam, lparam);
                    }
                }
                HOTKEY_QUICK_COPY_ID => {
                    if let Ok(mut c) = controller.try_borrow_mut() {
                        c.trigger_quick_copy_capture();
                    } else {
                        let _ = PostMessageW(hwnd, msg, wparam, lparam);
                    }
                }
                HOTKEY_SYSTEM_SNIP_ID => {
                    if let Ok(mut c) = controller.try_borrow_mut() {
                        c.start_capture_with_mode(false, true);
                    } else {
                        let _ = PostMessageW(hwnd, msg, wparam, lparam);
                    }
                }
                HOTKEY_DELAYED_CAPTURE_ID => {
                    if let Ok(mut c) = controller.try_borrow_mut() {
                        c.schedule_delayed_capture(CAPTURE_DELAY_SECONDS[0]);
                    } else {
                        let _ = PostMessageW(hwnd, msg, wparam, lparam);
                    }
                }
                HOTKEY_PIN_ID => {
                    if let Err(err) = crate::pin::pin_from_clipboard() {
                        error!("failed to pin clipboard: {err}");
                    }
                }
                HOTKEY_TOGGLE_PINS_ID => {
                    let _ = crate::pin::toggle_all_pins_visibility();
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CAPTURE_DONE => {
            let pending = match controller.try_borrow_mut() {
                Ok(mut c) => c.complete_capture(),
                Err(_) => {
                    let _ = PostMessageW(hwnd, msg, wparam, lparam);
                    return LRESULT(0);
                }
            };
            if let Some(frame) = pending {
                run_save_dialog_outside_borrow(hwnd, controller, frame, "保存");
            }
            LRESULT(0)
        }
        fullscreen_flight::WM_FULLSCREEN_EARLY_ACTION => {
            let pending = if lparam.0 != 0 {
                let mut c = match controller.try_borrow_mut() {
                    Ok(c) => c,
                    Err(_) => {
                        let _ = PostMessageW(hwnd, msg, wparam, lparam);
                        return LRESULT(0);
                    }
                };
                let payload = Box::from_raw(lparam.0 as *mut fullscreen_flight::EarlyCopySave);
                c.run_early_fullscreen_action(payload.frame, payload.rect, payload.is_save)
            } else {
                None
            };
            if let Some(frame) = pending {
                run_save_dialog_outside_borrow(hwnd, controller, frame, "保存");
            }
            LRESULT(0)
        }
        fullscreen_flight::WM_FULLSCREEN_LAUNCH => {
            if lparam.0 != 0 {
                let payload = Box::from_raw(lparam.0 as *mut fullscreen_flight::FlightLaunch);
                if let Err(err) = fullscreen_flight::start_flight(payload.frame, payload.work_area)
                {
                    error!("failed to start fullscreen flight animation: {err}");
                }
            }
            LRESULT(0)
        }
        pin::WM_PIN_ANNOTATE => {
            if lparam.0 != 0 {
                let mut c = match controller.try_borrow_mut() {
                    Ok(c) => c,
                    Err(_) => {
                        let _ = PostMessageW(hwnd, msg, wparam, lparam);
                        return LRESULT(0);
                    }
                };
                let payload = Box::from_raw(lparam.0 as *mut (HWND, CapturedFrame));
                let (pin_hwnd, frame) = *payload;
                c.start_pin_annotate(pin_hwnd, frame);
            }
            LRESULT(0)
        }
        record_ui::WM_RECORD_FINISHED => {
            if lparam.0 != 0 {
                toast::hide_pill();
                let mut notice = Box::from_raw(lparam.0 as *mut record_ui::RecordFinishNotice);
                if notice.gif_limit_reached {
                    record_ui::close_for_auto_stop();
                    toast::show_pill_toast(notice.title.clone());
                }
                match notice.saved_path.clone() {
                    Some(path) => record_result::show(record_result::RecordResult {
                        path,
                        duration_ms: notice.duration_ms,
                        bytes: notice.bytes,
                        frames: notice.frames,
                        dropped: notice.dropped,
                        thumbnail: notice.thumbnail.take(),
                    }),
                    None => toast::show_toast(notice.title, notice.subtitle, None),
                }
                memory::reclaim_after_transient_close();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_TRAY_RETRY => {
            if let Ok(mut c) = controller.try_borrow_mut() {
                if c.tray.is_none() {
                    c.tray_retry_attempts += 1;
                    let tip = c.build_tray_tooltip();
                    if let Ok(tray) = TrayIcon::create(hwnd, &tip) {
                        c.tray = Some(tray);
                        c.refresh_tray_tooltip();
                        c.tray_retry_attempts = 0;
                        let _ = KillTimer(hwnd, TIMER_TRAY_RETRY);
                    } else if c.tray_retry_attempts >= MAX_TRAY_RETRY_ATTEMPTS {
                        let _ = KillTimer(hwnd, TIMER_TRAY_RETRY);
                        warn!("tray icon retry stopped after {MAX_TRAY_RETRY_ATTEMPTS} attempts");
                    }
                } else {
                    let _ = KillTimer(hwnd, TIMER_TRAY_RETRY);
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_DELAYED_CAPTURE => {
            if let Ok(mut c) = controller.try_borrow_mut() {
                if let Some(deadline) = c.delayed_capture_at {
                    if Instant::now() >= deadline {
                        c.start_capture();
                    } else {
                        toast::refresh_capture_delay();
                    }
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_IDLE_MAINTENANCE => {
            let has_overlay = controller
                .try_borrow()
                .map(|c| c.overlay.is_some())
                .unwrap_or(false);
            memory::periodic_idle_maintenance(has_overlay);
            maybe_notify_cached_update(hwnd, controller);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_BG_UPDATE_CHECK => {
            let (enabled, due, source_key, etag, started_at, already_running) = {
                let Ok(mut c) = controller.try_borrow_mut() else {
                    return LRESULT(0);
                };
                let enabled = c.config.update_check_interval != "manual";
                let now = update_schedule::unix_now();
                let due = update_schedule::is_due(
                    now,
                    c.config.last_check_time,
                    c.config.update_retry_at,
                    &c.config.update_check_interval,
                );
                let already_running = c.update_in_flight || settings_ui::update_is_busy();
                if enabled && due && !already_running {
                    c.update_in_flight = true;
                }
                (
                    enabled,
                    due,
                    c.config.update_source.clone(),
                    c.config.update_etag.clone(),
                    now,
                    already_running,
                )
            };
            if enabled {
                let _ = SetTimer(
                    hwnd,
                    TIMER_BG_UPDATE_CHECK,
                    BG_UPDATE_CHECK_INTERVAL_MS,
                    None,
                );
            } else {
                let _ = KillTimer(hwnd, TIMER_BG_UPDATE_CHECK);
            }
            if !enabled || !due || already_running {
                return LRESULT(0);
            }
            let pref = updater::UpdateSourcePref::from_key(&source_key);
            let hwnd_raw = hwnd.0 as isize;
            std::thread::spawn(move || {
                let res = updater::check_latest_release_cached(pref, &etag);
                let payload = Box::into_raw(Box::new((source_key, started_at, res)));
                if PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_BG_UPDATE_DONE,
                    WPARAM(0),
                    LPARAM(payload as isize),
                )
                .is_err()
                {
                    drop(Box::from_raw(payload));
                }
            });
            LRESULT(0)
        }
        WM_BG_UPDATE_DONE => {
            if lparam.0 != 0 {
                let (source_key, started_at, check) =
                    *Box::from_raw(lparam.0 as *mut (String, u64, updater::ReleaseCheck));
                let snapshot = controller.try_borrow_mut().ok().and_then(|mut c| {
                    c.update_in_flight = false;
                    if c.config.update_source != source_key || c.config.last_check_time > started_at
                    {
                        return None;
                    }
                    c.config.record_update_check(&check, true);
                    if let Err(err) = c.config.save() {
                        warn!("failed to persist update check schedule: {err}");
                    }
                    Some((
                        c.config.auto_check_update,
                        c.config.skipped_version.clone(),
                        c.config.clone(),
                    ))
                });
                let Some((enabled, ignored, config)) = snapshot else {
                    return LRESULT(0);
                };
                settings_ui::sync_update_metadata(&config);
                let res = check.result;
                if !enabled {
                    return LRESULT(0);
                }
                if let updater::UpdateCheckResult::UpdateAvailable {
                    ref latest, source, ..
                } = res
                {
                    if update_schedule::should_suppress_version(&ignored, latest) {
                        return LRESULT(0);
                    }
                    updater::sync_cached_from_check_result(&res);
                    if matches!(res, updater::UpdateCheckResult::NotModified) {
                        updater::restore_cached_from_config(&config);
                    }
                    if let Ok(c) = controller.try_borrow() {
                        c.refresh_tray_tooltip();
                    }
                    settings_ui::refresh_update_badge();
                    info!(latest = %latest, source = source.label(), "background update available");
                    maybe_notify_cached_update(hwnd, controller);
                } else {
                    updater::sync_cached_from_check_result(&res);
                    if matches!(res, updater::UpdateCheckResult::NotModified) {
                        updater::restore_cached_from_config(&config);
                    }
                    if let Ok(c) = controller.try_borrow() {
                        c.refresh_tray_tooltip();
                    }
                    settings_ui::refresh_update_badge();
                }
            }
            LRESULT(0)
        }
        WM_TIMECHANGE | WM_POWERBROADCAST => {
            let auto_check = controller
                .try_borrow()
                .map(|c| c.config.auto_check_update)
                .unwrap_or(false);
            if (msg == WM_TIMECHANGE || matches!(wparam.0, 7 | 18)) && auto_check {
                let _ = SetTimer(hwnd, TIMER_BG_UPDATE_CHECK, 60_000, None);
            }
            LRESULT(0)
        }
        settings_ui::WM_UPDATE_STATE_CHANGED => {
            if let Ok(c) = controller.try_borrow() {
                c.refresh_tray_tooltip();
            }
            LRESULT(0)
        }
        WM_OPEN_UPDATE_SETTINGS => {
            let snapshot_cfg = controller
                .try_borrow()
                .ok()
                .map(|c| (c.config.clone(), c.active_hotkeys()));
            if let Some((current, active)) = snapshot_cfg {
                let ctrl_addr = ptr as usize;
                if let Err(err) =
                    settings_ui::open_settings_about(&current, active, false, move |next| {
                        apply_config_via_ptr(ctrl_addr, next)
                    })
                {
                    error!("failed to open settings about tab: {err}");
                }
            }
            LRESULT(0)
        }
        WM_TRAY_ICON => {
            match lparam.0 as u32 {
                WM_LBUTTONDBLCLK => {
                    if let Ok(mut c) = controller.try_borrow_mut() {
                        c.start_capture();
                    } else {
                        let _ = PostMessageW(hwnd, msg, wparam, lparam);
                    }
                }
                WM_RBUTTONUP => {
                    let menu_data = controller.try_borrow().ok().map(|c| {
                        (
                            c.capture_summary_label(),
                            c.active_hotkeys(),
                            c.config.recent_colors.clone(),
                            c.visible_available_update(),
                        )
                    });
                    if let Some((capture_summary, active, colors, available_tag)) = menu_data {
                        TrayIcon::show_context_menu(
                            hwnd,
                            &capture_summary,
                            active.pin.as_deref(),
                            active.toggle_pins.as_deref(),
                            crate::pin::are_pins_hidden(),
                            &colors,
                            available_tag.as_deref(),
                        );
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wparam.0 & 0xFFFF;
            match cmd {
                CMD_CAPTURE => {
                    if let Ok(mut c) = controller.try_borrow_mut() {
                        c.start_capture();
                    } else {
                        let _ = PostMessageW(hwnd, msg, wparam, lparam);
                    }
                }
                c if (CMD_DELAYED_CAPTURE_BASE
                    ..CMD_DELAYED_CAPTURE_BASE + CAPTURE_DELAY_SECONDS.len())
                    .contains(&c) =>
                {
                    let seconds = CAPTURE_DELAY_SECONDS[c - CMD_DELAYED_CAPTURE_BASE];
                    if let Ok(mut c) = controller.try_borrow_mut() {
                        c.schedule_delayed_capture(seconds);
                    }
                }
                CMD_PIN_CLIPBOARD => {
                    if let Err(err) = crate::pin::pin_from_clipboard() {
                        error!("failed to pin clipboard: {err}");
                    }
                }
                CMD_TOGGLE_PINS => {
                    let _ = crate::pin::toggle_all_pins_visibility();
                }
                CMD_RESTORE_PIN => {
                    if let Err(err) = crate::pin::restore_last_pin() {
                        error!("failed to restore closed pin: {err}");
                    }
                }
                CMD_UNTHRU_PINS => crate::pin::disable_all_click_through(),
                c if (CMD_RECENT_COLOR_BASE..CMD_RECENT_COLOR_BASE + 10).contains(&c) => {
                    let idx = c - CMD_RECENT_COLOR_BASE;
                    let color = controller
                        .try_borrow()
                        .ok()
                        .and_then(|c| c.config.recent_colors.get(idx).cloned());
                    if let Some(color) = color {
                        if let Err(err) = write_text_to_clipboard(&color) {
                            error!("failed to copy recent color: {err}");
                        }
                    }
                }
                CMD_HISTORY => {
                    if let Err(err) = history_ui::open_history_window() {
                        error!("failed to open history window: {err}");
                    }
                }
                CMD_SETTINGS => {
                    let snap = controller
                        .try_borrow()
                        .ok()
                        .map(|c| (c.config.clone(), c.active_hotkeys()));
                    if let Some((current, active)) = snap {
                        let ctrl_addr = ptr as usize;
                        if let Err(err) =
                            settings_ui::open_settings_window(&current, active, move |next| {
                                apply_config_via_ptr(ctrl_addr, next)
                            })
                        {
                            error!("failed to open settings window: {err}");
                        }
                    }
                }
                CMD_UPDATE => {
                    let snap = controller
                        .try_borrow()
                        .ok()
                        .map(|c| (c.config.clone(), c.active_hotkeys()));
                    if let Some((current, active)) = snap {
                        let ctrl_addr = ptr as usize;
                        if let Err(err) =
                            settings_ui::open_settings_about(&current, active, false, move |next| {
                                apply_config_via_ptr(ctrl_addr, next)
                            })
                        {
                            error!("failed to open settings for update: {err}");
                        }
                    }
                }
                CMD_IGNORE_UPDATE => {
                    if let Some(info) = updater::cached_available_update() {
                        if let Ok(mut c) = controller.try_borrow_mut() {
                            c.config.ignored_update_version = info.latest;
                            c.config.skipped_version = c.config.ignored_update_version.clone();
                            if let Err(err) = c.config.save() {
                                warn!("failed to persist ignored update version: {err}");
                            }
                            updater::set_cached_available_update(None);
                            toast::close_toast();
                            c.refresh_tray_tooltip();
                            settings_ui::sync_external_update_prefs(
                                c.config.auto_check_update,
                                &c.config.ignored_update_version,
                            );
                        }
                    }
                }
                CMD_DISABLE_UPDATE_NOTIFY => {
                    if let Ok(mut c) = controller.try_borrow_mut() {
                        c.config.auto_check_update = false;
                        c.config.update_check_interval = "manual".into();
                        if let Err(err) = c.config.save() {
                            warn!("failed to persist auto_check_update=false: {err}");
                        }
                        let _ = KillTimer(hwnd, TIMER_BG_UPDATE_CHECK);
                        updater::set_cached_available_update(None);
                        toast::close_toast();
                        c.refresh_tray_tooltip();
                        settings_ui::sync_external_update_prefs(
                            false,
                            &c.config.ignored_update_version,
                        );
                    }
                }
                CMD_EXIT => {
                    prepare_shutdown_recording_save();
                    PostQuitMessage(0);
                }
                _ => {}
            }
            LRESULT(0)
        }
        record_ui::WM_RECORD_PREFS_CHANGED => {
            let mut c = match controller.try_borrow_mut() {
                Ok(c) => c,
                Err(_) => {
                    let _ = PostMessageW(hwnd, msg, wparam, lparam);
                    return LRESULT(0);
                }
            };
            if lparam.0 != 0 {
                let payload = Box::from_raw(lparam.0 as *mut (String, u32));
                c.config.record_format = payload.0.clone();
                c.config.record_fps = payload.1;
                c.config.suppress_auto_save = false;
                if let Err(err) = c.config.save() {
                    warn!("failed to persist record prefs: {err}");
                }
            }
            LRESULT(0)
        }
        history_ui::WM_HISTORY_MUTATE => {
            let mut c = match controller.try_borrow_mut() {
                Ok(c) => c,
                Err(_) => {
                    let _ = PostMessageW(hwnd, msg, wparam, lparam);
                    return LRESULT(0);
                }
            };
            if lparam.0 != 0 {
                let op = Box::from_raw(lparam.0 as *mut history_ui::HistoryMutate);
                match *op {
                    history_ui::HistoryMutate::Clear => c.history.clear(),
                    history_ui::HistoryMutate::Delete(id) => c.history.delete(id),
                }
            }
            drop(c);
            history_ui::refresh_if_open();
            LRESULT(0)
        }
        settings_ui::WM_SETTINGS_UPDATE_CHECKED => {
            if lparam.0 == 0 {
                return LRESULT(0);
            }
            let updated_cfg = {
                let mut c = match controller.try_borrow_mut() {
                    Ok(c) => c,
                    Err(_) => {
                        let _ = PostMessageW(hwnd, msg, wparam, lparam);
                        return LRESULT(0);
                    }
                };
                let check = Box::from_raw(lparam.0 as *mut updater::ReleaseCheck);
                c.config.record_update_check(&check, false);
                updater::sync_cached_from_check_result(&check.result);
                if let Err(err) = c.config.save() {
                    warn!("failed to persist manual update metadata: {err}");
                }
                c.config.clone()
            };
            settings_ui::sync_update_metadata(&updated_cfg);
            LRESULT(0)
        }
        rustpin_platform::clipboard::WM_CLIPBOARD_BUSY => {
            toast::show_pill_toast("复制失败：剪贴板被占用".into());
            LRESULT(0)
        }
        WM_QUERYENDSESSION => {
            prepare_shutdown_recording_save();
            LRESULT(1)
        }
        WM_ENDSESSION if wparam.0 != 0 => {
            prepare_shutdown_recording_save();
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn capture_image(snapshot: CapturedFrame, rect: PhysicalRect) -> Option<CapturedFrame> {
    if snapshot.bounds == rect {
        Some(snapshot)
    } else {
        snapshot.crop_global(rect)
    }
}

/// 将贴图原分辨率画面贴合到桌面快照中（尽量保持原位置并限制在虚拟桌面内），返回预选区域。
fn place_frame_onto_snapshot(snapshot: &mut CapturedFrame, pin: &CapturedFrame) -> PhysicalRect {
    let sb = snapshot.bounds;
    let w = pin.width().min(sb.width);
    let h = pin.height().min(sb.height);
    let max_x = sb.right() - w as i32;
    let max_y = sb.bottom() - h as i32;
    let gx = crate::floating_ui::safe_clamp(pin.bounds.x, sb.x, max_x);
    let gy = crate::floating_ui::safe_clamp(pin.bounds.y, sb.y, max_y);

    let dst_x0 = (gx - sb.x) as usize;
    let dst_y0 = (gy - sb.y) as usize;
    let dst_w = sb.width as usize;
    let src_w = pin.width() as usize;
    let copy_bytes = w as usize * 4;

    for y in 0..h as usize {
        let src_off = y * src_w * 4;
        let dst_off = ((dst_y0 + y) * dst_w + dst_x0) * 4;
        snapshot.bgra[dst_off..dst_off + copy_bytes]
            .copy_from_slice(&pin.bgra[src_off..src_off + copy_bytes]);
    }
    PhysicalRect::new(gx, gy, w, h)
}
