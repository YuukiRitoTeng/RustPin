//! 纯 Rust 阻尼弹簧动画模型（基于阻尼谐振子解析解，无平台依赖）。

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spring {
    pub omega: f64,
    pub zeta: f64,
}

/// 弹出回弹：omega=20, zeta=0.72，轻微过冲后约 0.35s 收敛。
pub const POP: Spring = Spring {
    omega: 20.0,
    zeta: 0.72,
};
/// 贴手过渡：omega=28, zeta=0.9，快速到位且几乎无过冲。
pub const SNAPPY: Spring = Spring {
    omega: 28.0,
    zeta: 0.90,
};
/// 平缓移动：omega=14, zeta=1.0，临界阻尼无过冲。
pub const GENTLE: Spring = Spring {
    omega: 14.0,
    zeta: 1.0,
};

pub const FOLLOW: Spring = Spring {
    omega: 24.0,
    zeta: 0.72,
};
pub const JELLY: Spring = Spring {
    omega: 26.0,
    zeta: 0.42,
};
pub const DROP: Spring = Spring {
    omega: 18.0,
    zeta: 0.55,
};
pub const PRESS: Spring = Spring {
    omega: 30.0,
    zeta: 0.35,
};
pub const LAND: Spring = Spring {
    omega: 16.0,
    zeta: 0.68,
};

impl Spring {
    pub const POP: Spring = POP;
    pub const SNAPPY: Spring = SNAPPY;
    pub const GENTLE: Spring = GENTLE;
    pub const FOLLOW: Spring = FOLLOW;
    pub const JELLY: Spring = JELLY;
    pub const DROP: Spring = DROP;
    pub const PRESS: Spring = PRESS;
    pub const LAND: Spring = LAND;

    /// 从起点 `(x0, v0)` 向 `target` 运动 `t` 秒后的 `(位置, 速度)` 解析解。
    pub fn sample(&self, x0: f64, v0: f64, target: f64, t: f64) -> (f64, f64) {
        if t <= 0.0 || !t.is_finite() {
            return (x0, v0);
        }
        let omega = self.omega.max(1e-4);
        let zeta = self.zeta.max(0.0);
        let d0 = x0 - target;
        let decay = (-zeta * omega * t).exp();

        if (zeta - 1.0).abs() < 1e-4 {
            let b = v0 + omega * d0;
            let x = target + decay * (d0 + b * t);
            let v = decay * (v0 - omega * b * t);
            return (x, v);
        }

        if zeta < 1.0 {
            let wd = omega * (1.0 - zeta * zeta).sqrt();
            let a = d0;
            let b = (v0 + zeta * omega * d0) / wd;
            let (sin, cos) = (wd * t).sin_cos();
            let x = target + decay * (a * cos + b * sin);
            let v = decay * ((b * wd - a * zeta * omega) * cos - (a * wd + b * zeta * omega) * sin);
            return (x, v);
        }

        let s = omega * (zeta * zeta - 1.0).sqrt();
        let r1 = -zeta * omega + s;
        let r2 = -zeta * omega - s;
        let c1 = (v0 - r2 * d0) / (r1 - r2);
        let c2 = d0 - c1;
        let e1 = (r1 * t).exp();
        let e2 = (r2 * t).exp();
        let x = target + c1 * e1 + c2 * e2;
        let v = c1 * r1 * e1 + c2 * r2 * e2;
        (x, v)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Animated {
    spring: Spring,
    x0: f64,
    v0: f64,
    target: f64,
    start_time: f64,
}

impl Animated {
    pub fn new(x0: f64, target: f64, spring: Spring, now: f64) -> Self {
        Self {
            spring,
            x0,
            v0: 0.0,
            target,
            start_time: now,
        }
    }

    pub fn target(&self) -> f64 {
        self.target
    }

    pub fn sample(&self, now: f64) -> (f64, f64) {
        self.spring.sample(
            self.x0,
            self.v0,
            self.target,
            (now - self.start_time).max(0.0),
        )
    }

    pub fn value(&self, now: f64) -> f64 {
        self.sample(now).0
    }

    pub fn velocity(&self, now: f64) -> f64 {
        self.sample(now).1
    }

    /// 中途改目标时以当前位置与速度续接，保证位置与速度均连续。
    pub fn retarget(&mut self, new_target: f64, now: f64) {
        let (x, v) = self.sample(now);
        self.x0 = x;
        self.v0 = v;
        self.target = new_target;
        self.start_time = now;
    }

    pub fn retarget_with(&mut self, new_target: f64, now: f64, spring: Spring) {
        let (x, v) = self.sample(now);
        self.spring = spring;
        self.x0 = x;
        self.v0 = v;
        self.target = new_target;
        self.start_time = now;
    }

    pub fn settled(&self, now: f64) -> bool {
        self.settled_with(now, 0.001, 0.01)
    }

    pub fn settled_with(&self, now: f64, pos_eps: f64, vel_eps: f64) -> bool {
        let (x, v) = self.sample(now);
        (x - self.target).abs() < pos_eps && v.abs() < vel_eps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t0_returns_start() {
        for s in [POP, SNAPPY, GENTLE] {
            assert_eq!(s.sample(3.0, 7.0, 100.0, 0.0), (3.0, 7.0));
        }
    }

    #[test]
    fn converges_to_target() {
        for s in [POP, SNAPPY, GENTLE] {
            let (x, v) = s.sample(0.0, 0.0, 50.0, 5.0);
            assert!((x - 50.0).abs() < 1e-4, "{s:?} -> {x}");
            assert!(v.abs() < 1e-3, "{s:?} v={v}");
        }
    }

    #[test]
    fn underdamped_overshoots() {
        let mut overshot = false;
        for i in 1..200 {
            if POP.sample(0.0, 0.0, 1.0, i as f64 * 0.005).0 > 1.0 {
                overshot = true;
                break;
            }
        }
        assert!(overshot);
        assert!(GENTLE.sample(0.0, 0.0, 1.0, 0.2).0 < 1.0);
    }

    #[test]
    fn retarget_keeps_position_and_velocity_continuous() {
        let mut a = Animated::new(0.0, 100.0, POP, 0.0);
        let before_t = 0.12;
        let (xb, vb) = a.sample(before_t);
        a.retarget(20.0, before_t);
        let (xa, va) = a.sample(before_t);
        assert!((xa - xb).abs() < 1e-10, "{xa} vs {xb}");
        assert!((va - vb).abs() < 1e-8, "{va} vs {vb}");
        assert!((a.value(before_t) - a.value(before_t)).abs() < f64::EPSILON);
    }

    #[test]
    fn all_damping_regimes_finite() {
        for zeta in [0.3, 1.0, 2.5] {
            let s = Spring { omega: 18.0, zeta };
            for t in [0.0, 0.01, 0.5, 10.0, 1e4] {
                let (x, v) = s.sample(-20.0, 300.0, 80.0, t);
                assert!(x.is_finite() && v.is_finite(), "zeta={zeta} t={t}");
            }
        }
    }

    #[test]
    fn jelly_and_follow_overshoot_profiles() {
        let peak = |sp: Spring| {
            (1..2000)
                .map(|i| sp.sample(0.0, 0.0, 1.0, i as f64 * 0.0005).0)
                .fold(0.0f64, f64::max)
                - 1.0
        };
        let jelly = peak(JELLY);
        let follow = peak(FOLLOW);
        assert!((0.15..=0.30).contains(&jelly), "jelly overshoot {jelly:.4}");
        assert!(follow < 0.08, "follow overshoot {follow:.4}");
        let all = [POP, SNAPPY, GENTLE, FOLLOW, JELLY, DROP, PRESS, LAND];
        for sp in all {
            let mut a = Animated::new(0.0, 100.0, sp, 0.0);
            assert!(
                a.settled_with(1.2, 0.01, 0.05),
                "{sp:?} not settled by 1.2s: {:?}",
                a.sample(1.2)
            );
        }
    }
}
