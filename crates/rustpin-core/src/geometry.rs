/// 全局物理像素坐标（跨多屏统一坐标系，原点位于主屏左上角）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PhysicalPoint {
    pub x: i32,
    pub y: i32,
}

impl PhysicalPoint {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PhysicalRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl PhysicalRect {
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn from_points(a: PhysicalPoint, b: PhysicalPoint) -> Self {
        let min_x = a.x.min(b.x);
        let min_y = a.y.min(b.y);
        let max_x = a.x.max(b.x);
        let max_y = a.y.max(b.y);
        Self {
            x: min_x,
            y: min_y,
            width: max_x.abs_diff(min_x),
            height: max_y.abs_diff(min_y),
        }
    }

    /// 拖拽框选专用：包含光标当前所在像素（宽高 +1），不改变 `from_points` 的通用语义。
    pub fn from_drag_points(a: PhysicalPoint, b: PhysicalPoint) -> Self {
        let left = a.x.min(b.x) as i64;
        let top = a.y.min(b.y) as i64;
        let right = (a.x.max(b.x) as i64).saturating_add(1);
        let bottom = (a.y.max(b.y) as i64).saturating_add(1);
        Self::new(
            left as i32,
            top as i32,
            (right - left).clamp(0, u32::MAX as i64) as u32,
            (bottom - top).clamp(0, u32::MAX as i64) as u32,
        )
    }

    pub fn from_ltrb(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        let width = (right - left).max(0) as u32;
        let height = (bottom - top).max(0) as u32;
        Self::new(left, top, width, height)
    }

    pub const fn right(&self) -> i32 {
        self.x + self.width as i32
    }

    pub const fn bottom(&self) -> i32 {
        self.y + self.height as i32
    }

    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub const fn contains(&self, pt: PhysicalPoint) -> bool {
        pt.x >= self.x && pt.x < self.right() && pt.y >= self.y && pt.y < self.bottom()
    }

    pub fn intersect(&self, other: &Self) -> Option<Self> {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right <= left || bottom <= top {
            return None;
        }
        Some(Self::from_ltrb(left, top, right, bottom))
    }

    pub fn union(&self, other: &Self) -> Self {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Self::from_ltrb(left, top, right, bottom)
    }

    pub fn clamp_within(&self, bounds: &Self) -> Self {
        let width = self.width.min(bounds.width);
        let height = self.height.min(bounds.height);
        let max_x = bounds.right() - width as i32;
        let max_y = bounds.bottom() - height as i32;
        Self {
            x: self.x.clamp(bounds.x, max_x),
            y: self.y.clamp(bounds.y, max_y),
            width,
            height,
        }
    }

    pub const fn translated(&self, dx: i32, dy: i32) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
            width: self.width,
            height: self.height,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub id: usize,
    pub name: String,
    pub bounds: PhysicalRect,
    pub dpi: u32,
    pub is_primary: bool,
}

impl MonitorInfo {
    pub fn scale_factor(&self) -> f32 {
        (self.dpi.max(96) as f32) / 96.0
    }
}

pub fn virtual_bounds(monitors: &[MonitorInfo]) -> Option<PhysicalRect> {
    monitors
        .iter()
        .map(|m| m.bounds)
        .reduce(|acc, r| acc.union(&r))
}

#[cfg(test)]
mod tests {
    use super::{PhysicalPoint, PhysicalRect};

    #[test]
    fn drag_points_include_cursor_pixel_and_reverse_drag() {
        let r =
            PhysicalRect::from_drag_points(PhysicalPoint::new(10, 20), PhysicalPoint::new(30, 50));
        assert_eq!(r, PhysicalRect::new(10, 20, 21, 31));
        assert!(r.contains(PhysicalPoint::new(30, 50)));

        let rev =
            PhysicalRect::from_drag_points(PhysicalPoint::new(30, 50), PhysicalPoint::new(10, 20));
        assert_eq!(rev, r);
    }

    #[test]
    fn drag_points_single_pixel_and_saturation_are_safe() {
        let single =
            PhysicalRect::from_drag_points(PhysicalPoint::new(5, 5), PhysicalPoint::new(5, 5));
        assert_eq!(single, PhysicalRect::new(5, 5, 1, 1));
        let full = PhysicalRect::from_drag_points(
            PhysicalPoint::new(0, 0),
            PhysicalPoint::new(i32::MAX, i32::MAX),
        );
        assert_eq!(full.width, i32::MAX as u32 + 1);
        assert_eq!(full.height, i32::MAX as u32 + 1);
    }
}
