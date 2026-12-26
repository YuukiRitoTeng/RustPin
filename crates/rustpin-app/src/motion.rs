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

use rustpin_core::PhysicalPoint;
use rustpin_motion::Spring;

use crate::session::SystemSnipLayout;
use crate::theme::ToolbarTheme;

pub(crate) const LENS_SIGMA: f32 = 1.1;
pub(crate) const LENS_HYSTERESIS_DP: f32 = 24.0;
pub(crate) const PRESS_SCALE_MUL: f64 = 0.86;
pub(crate) const WAVE_DELAY_PER_INDEX_S: f64 = 0.018;
pub(crate) const WAVE_START_SCALE: f64 = 0.4;

pub(crate) const FOLLOW_SPRING: Spring = Spring {
    omega: 24.0,
    zeta: 0.72,
};
pub(crate) const JELLY_SPRING: Spring = Spring {
    omega: 26.0,
    zeta: 0.42,
};
pub(crate) const DROP_SPRING: Spring = Spring {
    omega: 18.0,
    zeta: 0.55,
};
pub(crate) const PRESS_SPRING: Spring = Spring {
    omega: 30.0,
    zeta: 0.35,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SnipRenderFrame {
    pub scales_milli: [u16; 9],
    pub alpha: [u8; 9],
    pub bar_dy: i32,
    pub sel_x: i32,
    pub sel_w: i32,
}

pub(crate) struct SnipAnimator {
    enabled: bool,
    start: Instant,
    lens_max: f32,
    jelly: Spring,
    drop_top: Animated,
    lens_x: Animated,
    scales: [Animated; 9],
    sel_x: Animated,
    sel_w: Animated,
    delays: [f64; 9],
    press_until: [f64; 9],
    lens_inside: bool,
    last_pressed: Option<crate::session::SystemSnipAction>,
}

impl SnipAnimator {
    pub fn new(
        enabled: bool,
        base: &SystemSnipLayout,
        theme: &ToolbarTheme,
        cursor: PhysicalPoint,
        lens_max: f32,
        jelly_zeta: f32,
    ) -> Self {
        let cursor_idx = base
            .buttons
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                let ca = (a.1.x as f64 + a.1.width as f64 * 0.5 - f64::from(cursor.x)).abs();
                let cb = (b.1.x as f64 + b.1.width as f64 * 0.5 - f64::from(cursor.x)).abs();
                ca.partial_cmp(&cb).unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(i, _)| i)
            .unwrap_or(0);
        let delays =
            std::array::from_fn(|i| WAVE_DELAY_PER_INDEX_S * (i as f64 - cursor_idx as f64).abs());
        let jelly = Spring {
            omega: JELLY_SPRING.omega,
            zeta: f64::from(jelly_zeta).clamp(0.1, 1.0),
        };
        let scales =
            std::array::from_fn(|i| Animated::new(WAVE_START_SCALE, 1.0, jelly, delays[i]));
        let sel_rect = base
            .buttons
            .iter()
            .find(|(a, _)| *a == base.selected)
            .map(|(_, r)| *r)
            .unwrap_or(base.buttons[0].1);
        Self {
            enabled,
            start: Instant::now(),
            lens_max: lens_max.clamp(1.0, 2.0),
            jelly,
            drop_top: Animated::new(
                -f64::from(theme.bar_h + theme.margin),
                f64::from(theme.margin),
                DROP_SPRING,
                0.0,
            ),
            lens_x: Animated::new(f64::from(cursor.x), f64::from(cursor.x), FOLLOW_SPRING, 0.0),
            scales,
            sel_x: Animated::new(
                f64::from(sel_rect.x),
                f64::from(sel_rect.x),
                FOLLOW_SPRING,
                0.0,
            ),
            sel_w: Animated::new(
                f64::from(sel_rect.width),
                f64::from(sel_rect.width),
                FOLLOW_SPRING,
                0.0,
            ),
            delays,
            press_until: [0.0; 9],
            lens_inside: base.rect.contains(cursor),
            last_pressed: None,
        }
    }

    pub fn sample_live(
        &mut self,
        base: &SystemSnipLayout,
        theme: &ToolbarTheme,
        cursor: PhysicalPoint,
        pressed: Option<crate::session::SystemSnipAction>,
    ) -> (SnipRenderFrame, bool) {
        let now = self.start.elapsed().as_secs_f64();
        self.sample_at(now, base, theme, cursor, pressed)
    }

    pub fn sample_at(
        &mut self,
        now: f64,
        base: &SystemSnipLayout,
        theme: &ToolbarTheme,
        cursor: PhysicalPoint,
        pressed: Option<crate::session::SystemSnipAction>,
    ) -> (SnipRenderFrame, bool) {
        let bar_y_local = f64::from(theme.margin);
        if !self.enabled {
            let mut scales_milli = [1000u16; 9];
            for (i, (a, r)) in base.buttons.iter().enumerate() {
                let inside = base.rect.contains(cursor);
                let s = if inside {
                    let cx = f64::from(r.x) + f64::from(r.width) * 0.5;
                    let d = (f64::from(cursor.x) - cx) / f64::from(r.width).max(1.0);
                    let mut target = 1.0
                        + f64::from(self.lens_max - 1.0)
                            * (-(d / f64::from(LENS_SIGMA)).powi(2) * 0.5).exp();
                    if pressed == Some(*a) {
                        target *= PRESS_SCALE_MUL;
                    }
                    target
                } else {
                    1.0
                };
                scales_milli[i] = (s * 1000.0).round() as u16;
            }
            let sel_rect = base
                .buttons
                .iter()
                .find(|(a, _)| *a == base.selected)
                .map(|(_, r)| *r)
                .unwrap_or(base.buttons[0].1);
            return (
                SnipRenderFrame {
                    scales_milli,
                    alpha: [255; 9],
                    bar_dy: 0,
                    sel_x: sel_rect.x,
                    sel_w: sel_rect.width as i32,
                },
                false,
            );
        }

        // 滞回：在栏内时外扩 24dp 才判定离开；在栏外需回到静止栏内才进入透镜。
        let hyst = (f64::from(LENS_HYSTERESIS_DP) * f64::from(theme.scale)).round() as i32;
        self.lens_inside = if self.lens_inside {
            cursor.x >= base.rect.x - hyst
                && cursor.x <= base.rect.right() + hyst
                && cursor.y >= base.rect.y - hyst
                && cursor.y <= base.rect.bottom() + hyst
        } else {
            base.rect.contains(cursor)
        };

        if self.lens_inside && (self.lens_x.target() - f64::from(cursor.x)).abs() > 1e-3 {
            self.lens_x.retarget(f64::from(cursor.x), now);
        }

        let sel_rect = base
            .buttons
            .iter()
            .find(|(a, _)| *a == base.selected)
            .map(|(_, r)| *r)
            .unwrap_or(base.buttons[0].1);
        if (self.sel_x.target() - f64::from(sel_rect.x)).abs() > 1e-3 {
            self.sel_x.retarget(f64::from(sel_rect.x), now);
        }
        if (self.sel_w.target() - f64::from(sel_rect.width)).abs() > 1e-3 {
            self.sel_w.retarget(f64::from(sel_rect.width), now);
        }

        let press_changed = pressed != self.last_pressed;
        self.last_pressed = pressed;
        if press_changed {
            self.press_until.fill(now + 0.25);
        }

        let lx = self.lens_x.value(now);
        let mut alpha = [255u8; 9];
        let mut running = false;
        let mut scales_milli = [1000u16; 9];
        for i in 0..9 {
            let r = base.buttons[i].1;
            let cx = f64::from(r.x) + f64::from(r.width) * 0.5;
            let mut target = 1.0;
            if self.lens_inside {
                let d = (lx - cx) / f64::from(r.width).max(1.0);
                target = 1.0
                    + f64::from(self.lens_max - 1.0)
                        * (-(d / f64::from(LENS_SIGMA)).powi(2) * 0.5).exp();
            }
            if pressed == Some(base.buttons[i].0) {
                target *= PRESS_SCALE_MUL;
            }
            if (self.scales[i].target() - target).abs() > 1e-4 {
                let spring = if now < self.press_until[i] {
                    PRESS_SPRING
                } else {
                    self.jelly
                };
                self.scales[i].retarget_with(target, now, spring);
            }
            let s = self.scales[i].value(now).clamp(0.1, 2.5);
            scales_milli[i] = (s * 1000.0).round() as u16;
            if !self.scales[i].settled_with(now, 0.0005, 0.01) {
                running = true;
            }
            let local_t = (now - self.delays[i]).max(0.0);
            alpha[i] = (JELLY_SPRING
                .sample(0.0, 0.0, 1.0, local_t)
                .0
                .clamp(0.0, 1.0)
                * 255.0)
                .round() as u8;
            if local_t < 0.6 {
                running = true;
            }
        }

        let drop_top = self.drop_top.value(now);
        if !self.drop_top.settled_with(now, 0.05, 1.0)
            || !self.sel_x.settled_with(now, 0.25, 2.0)
            || !self.sel_w.settled_with(now, 0.25, 2.0)
            || !self.lens_x.settled_with(now, 0.05, 0.5)
        {
            running = true;
        }

        (
            SnipRenderFrame {
                scales_milli,
                alpha,
                bar_dy: (drop_top - bar_y_local).round() as i32,
                sel_x: self.sel_x.value(now).round() as i32,
                sel_w: self.sel_w.value(now).round().max(1.0) as i32,
            },
            running,
        )
    }
}

pub(crate) const SHUTTER_DURATION_S: f64 = 0.16;
pub(crate) const SHUTTER_PEAK_ALPHA: f32 = 0.38;
pub(crate) const FLIGHT_LAND: Spring = Spring {
    omega: 16.0,
    zeta: 0.68,
};
pub(crate) const FLIGHT_EXIT: Spring = Spring {
    omega: 14.0,
    zeta: 1.0,
};
pub(crate) const FLIGHT_THUMB_WIDTH_RATIO: f32 = 0.18;
pub(crate) const FLIGHT_MARGIN_DP: f32 = 16.0;
pub(crate) const FLIGHT_CORNER_DP: f32 = 10.0;
pub(crate) const FLIGHT_STAY_MS: u32 = 1800;

/// 快门黑纱曲线：0–80ms ease-out 升到峰值，80–160ms 平滑回落到 0。
pub(crate) fn shutter_alpha_at(t: f64) -> f32 {
    let half = SHUTTER_DURATION_S * 0.5;
    if t <= 0.0 {
        return 0.0;
    }
    if t < half {
        let u = (t / half) as f32;
        SHUTTER_PEAK_ALPHA * (1.0 - (1.0 - u) * (1.0 - u))
    } else if t < SHUTTER_DURATION_S {
        let u = ((t - half) / half) as f32;
        SHUTTER_PEAK_ALPHA * (1.0 - u) * (1.0 - u)
    } else {
        0.0
    }
}
