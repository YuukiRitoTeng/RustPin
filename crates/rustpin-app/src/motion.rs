//! 界面弹簧动画开关（配置 + 系统 SPI）与截图工具栏动画状态。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rustpin_motion::{Animated, POP, SNAPPY};
use windows::Win32::Foundation::BOOL;
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

static UI_ANIMATION_CFG: AtomicBool = AtomicBool::new(true);

pub(crate) fn set_ui_animation_enabled(on: bool) {
    UI_ANIMATION_CFG.store(on, Ordering::Relaxed);
}

/// 用户开关开启且 Windows「客户端区域动画」未关闭时才播放动画。
pub(crate) fn animations_enabled() -> bool {
    if !UI_ANIMATION_CFG.load(Ordering::Relaxed) {
        return false;
    }
    let mut value = BOOL(1);
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut value as *mut BOOL).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    !ok || value.as_bool()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ToolbarMotionFrame {
    pub dx: i32,
    pub dy: i32,
    pub alpha: u8,
}

impl ToolbarMotionFrame {
    pub fn is_identity(&self) -> bool {
        self.dx == 0 && self.dy == 0 && self.alpha == 255
    }
}

pub(crate) struct ToolbarAnimator {
    enabled: bool,
    start: Instant,
    offset_y: Animated,
    alpha: Animated,
    pos_x: Option<Animated>,
    pos_y: Option<Animated>,
}

impl ToolbarAnimator {
    pub fn new(enabled: bool, scale: f32) -> Self {
        Self {
            enabled,
            start: Instant::now(),
            offset_y: Animated::new(f64::from(8.0 * scale), 0.0, POP, 0.0),
            alpha: Animated::new(0.0, 1.0, SNAPPY, 0.0),
            pos_x: None,
            pos_y: None,
        }
    }

    fn sync_bar_target(&mut self, now: f64, bar_origin: Option<(i32, i32)>) {
        let Some((tx, ty)) = bar_origin else {
            return;
        };
        let (tx, ty) = (f64::from(tx), f64::from(ty));
        match (&mut self.pos_x, &mut self.pos_y) {
            (Some(sx), Some(sy)) => {
                if sx.target() != tx {
                    sx.retarget(tx, now);
                }
                if sy.target() != ty {
                    sy.retarget(ty, now);
                }
            }
            _ => {
                self.pos_x = Some(Animated::new(tx, tx, SNAPPY, now));
                self.pos_y = Some(Animated::new(ty, ty, SNAPPY, now));
            }
        }
    }

    /// 返回 `(当前帧变换, 是否仍在运动)`；静止或动画关闭时返回 `None` 变换。
    pub fn sample(&mut self, bar_origin: Option<(i32, i32)>) -> (Option<ToolbarMotionFrame>, bool) {
        if !self.enabled {
            return (None, false);
        }
        let now = self.start.elapsed().as_secs_f64();
        self.sync_bar_target(now, bar_origin);
        let move_settled = self
            .pos_x
            .as_ref()
            .is_none_or(|s| s.settled_with(now, 0.25, 1.0))
            && self
                .pos_y
                .as_ref()
                .is_none_or(|s| s.settled_with(now, 0.25, 1.0));
        let running = !(self.offset_y.settled_with(now, 0.05, 1.0)
            && self.alpha.settled_with(now, 0.001, 0.01)
            && move_settled);
        if !running {
            return (None, false);
        }
        let mut dx = 0.0;
        let mut dy = self.offset_y.value(now);
        if let (Some(sx), Some(sy)) = (&self.pos_x, &self.pos_y) {
            dx = sx.value(now) - sx.target();
            dy += sy.value(now) - sy.target();
        }
        let alpha = (self.alpha.value(now).clamp(0.0, 1.0) * 255.0).round() as u8;
        let frame = ToolbarMotionFrame {
            dx: dx.round() as i32,
            dy: dy.round() as i32,
            alpha,
        };
        let visible = if frame.is_identity() {
            None
        } else {
            Some(frame)
        };
        (visible, true)
    }
}
