//! 仅接管系统的 Win+Shift+S 截图快捷键，不改变其他全局热键。

use std::cell::Cell;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use tracing::warn;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PeekMessageW, PostMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG,
    PM_NOREMOVE, WH_KEYBOARD_LL, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN,
    WM_SYSKEYUP,
};

use crate::error::PlatformError;
/// 独立入口 ID，避免改变原有截图及 F4 直拷快捷键。
pub const HOTKEY_SYSTEM_SNIP_ID: i32 = 6;

const KEY_S: u32 = b'S' as u32;

#[derive(Clone, Copy, Default)]
struct CaptureKeyState {
    pressed: bool,
    suppressed: bool,
}

impl CaptureKeyState {
    /// 只拦截匹配组合键的首次按下及对应的连发、松开事件。
    fn on_s(&mut self, down: bool, exact_chord: bool, trigger: impl FnOnce() -> bool) -> bool {
        if !down {
            let suppressed = self.suppressed;
            *self = Self::default();
            return suppressed;
        }
        if !self.pressed {
            self.pressed = true;
            // 消息投递失败时不吞键，让系统原有快捷键仍有机会执行。
            self.suppressed = exact_chord && trigger();
        }
        self.suppressed
    }
}

fn is_target_chord(win: bool, shift: bool, ctrl: bool, alt: bool) -> bool {
    win && shift && !ctrl && !alt
}

thread_local! {
    static CAPTURE_CONTEXT: Cell<(isize, CaptureKeyState)> = const {
        Cell::new((0, CaptureKeyState { pressed: false, suppressed: false }))
    };
}

unsafe extern "system" fn capture_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let key = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let message = wparam.0 as u32;
        if key.vkCode == KEY_S
            && matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP)
        {
            let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
            // 当前事件只会改变 S 的状态；其余修饰键已由系统处理。
            let exact_chord = down
                && is_target_chord(
                    GetAsyncKeyState(i32::from(VK_LWIN.0)) < 0
                        || GetAsyncKeyState(i32::from(VK_RWIN.0)) < 0,
                    GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0,
                    GetAsyncKeyState(i32::from(VK_CONTROL.0)) < 0,
                    GetAsyncKeyState(i32::from(VK_MENU.0)) < 0,
                );
            let suppressed = CAPTURE_CONTEXT.with(|context| {
                let (target, mut state) = context.get();
                let handled = state.on_s(down, exact_chord, || {
                    PostMessageW(
                        HWND(target as *mut _),
                        WM_HOTKEY,
                        WPARAM(HOTKEY_SYSTEM_SNIP_ID as usize),
                        LPARAM(0),
                    )
                    .is_ok()
                });
                context.set((target, state));
                handled
            });
            if suppressed {
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

struct HookGuard(HHOOK);

impl Drop for HookGuard {
    fn drop(&mut self) {
        let _ = unsafe { UnhookWindowsHookEx(self.0) };
    }
}

/// 独立消息线程中的截图键盘钩子。释放守卫后卸载，恢复系统行为。
pub struct SystemSnipHotkey {
    thread_id: u32,
    worker: Option<JoinHandle<()>>,
}

impl SystemSnipHotkey {
    pub fn install(hwnd: HWND) -> Result<Self, PlatformError> {
        let target = hwnd.0 as isize;
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("rustpin-system-snip".into())
            .spawn(move || {
                let thread_id = unsafe { GetCurrentThreadId() };
                let mut msg = MSG::default();
                // 先建立消息队列，保证退出消息可以投递。
                unsafe {
                    let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
                }
                CAPTURE_CONTEXT.with(|context| {
                    context.set((
                        target,
                        CaptureKeyState {
                            pressed: unsafe { GetAsyncKeyState(KEY_S as i32) } < 0,
                            suppressed: false,
                        },
                    ));
                });
                let hook =
                    unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(capture_hook), None, 0) };
                let _hook = match hook {
                    Ok(hook) => HookGuard(hook),
                    Err(err) => {
                        warn!("failed to install system snip hook: {err}");
                        let _ = ready_tx.send(None);
                        return;
                    }
                };
                if ready_tx.send(Some(thread_id)).is_ok() {
                    // 钩子线程不运行截图或 UI，只异步投递已有 WM_HOTKEY 消息。
                    unsafe {
                        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                }
            })?;

        match ready_rx.recv() {
            Ok(Some(thread_id)) => Ok(Self {
                thread_id,
                worker: Some(worker),
            }),
            _ => {
                let _ = worker.join();
                Err(PlatformError::HotkeyRegistrationFailed)
            }
        }
    }
}

impl Drop for SystemSnipHotkey {
    fn drop(&mut self) {
        let Some(worker) = self.worker.take() else {
            return;
        };
        if unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok() {
            let _ = worker.join();
        } else if !worker.is_finished() {
            warn!("failed to stop system snip hook thread");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_win_shift_s_modifiers() {
        assert!(is_target_chord(true, true, false, false));
        assert!(!is_target_chord(true, false, false, false));
        assert!(!is_target_chord(false, true, false, false));
        assert!(!is_target_chord(true, true, true, false));
        assert!(!is_target_chord(true, true, false, true));
    }

    #[test]
    fn triggers_once_and_suppresses_matching_release() {
        let mut state = CaptureKeyState::default();
        assert!(state.on_s(true, true, || true));
        assert!(state.on_s(true, true, || panic!("repeat must not trigger")));
        assert!(state.on_s(true, false, || panic!("repeat must not trigger")));
        assert!(state.on_s(false, false, || panic!("release must not trigger")));
        assert!(state.on_s(true, true, || true));
    }

    #[test]
    fn ordinary_s_and_unmatched_repeats_pass_through() {
        let mut state = CaptureKeyState::default();
        assert!(!state.on_s(true, false, || panic!("ordinary S")));
        assert!(!state.on_s(true, true, || panic!("already held S")));
        assert!(!state.on_s(false, false, || panic!("release")));
    }

    #[test]
    fn failed_dispatch_does_not_suppress_system_shortcut() {
        let mut state = CaptureKeyState::default();
        assert!(!state.on_s(true, true, || false));
        assert!(!state.on_s(true, true, || panic!("repeat")));
        assert!(!state.on_s(false, false, || panic!("release")));
    }
}
