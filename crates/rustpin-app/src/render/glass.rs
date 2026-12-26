//! 截图蒙层毛玻璃：从冻结截图按当前屏范围采样，外扩区域做 3 遍盒式模糊并缓存结果。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use rustpin_core::{CapturedFrame, PhysicalPoint, PhysicalRect};

type GlassKey = (i32, i32, i32, i32, u32, u32, u32);

#[derive(Default)]
pub(crate) struct GlassCache {
    map: RefCell<HashMap<GlassKey, Rc<Vec<u8>>>>,
}

#[derive(Clone, Copy)]
pub(crate) struct GlassSource<'a> {
    pub snapshot: &'a CapturedFrame,
    pub sample_bounds: PhysicalRect,
    /// 当前绘制 Surface 局部 (0,0) 对应的全局屏幕坐标（毛玻璃采样位置）。
    pub view_origin: PhysicalPoint,
    pub cache: &'a GlassCache,
}

pub(crate) fn glass_sample_bounds(snapshot: &CapturedFrame, mb: PhysicalRect) -> PhysicalRect {
    mb.intersect(&snapshot.bounds).unwrap_or(mb)
}

impl GlassSource<'_> {
    pub fn patch(&self, local_rect: PhysicalRect, radius_px: u32) -> Rc<Vec<u8>> {
        let gx = self.view_origin.x + local_rect.x;
        let gy = self.view_origin.y + local_rect.y;
        let (w, h) = (local_rect.width as usize, local_rect.height as usize);
        let r = radius_px.max(1);
        let sb = self.sample_bounds;
        let key = (sb.x, sb.y, gx, gy, local_rect.width, local_rect.height, r);
        if let Some(hit) = self.cache.map.borrow().get(&key) {
            return Rc::clone(hit);
        }

        let margin = 2 * r as i32;
        let (pw, ph) = (w + 4 * r as usize, h + 4 * r as usize);
        let sx0 = gx - margin;
        let sy0 = gy - margin;
        let min_x = sb.x;
        let max_x = (sb.right() - 1).max(min_x);
        let min_y = sb.y;
        let max_y = (sb.bottom() - 1).max(min_y);

        let src_x: Vec<i32> = (0..pw)
            .map(|i| (sx0 + i as i32).clamp(min_x, max_x) - self.snapshot.bounds.x)
            .collect();
        let mut expanded = vec![0u8; pw * ph * 4];
        let snap_w = self.snapshot.width() as usize;
        for py in 0..ph {
            let gy_px = (sy0 + py as i32).clamp(min_y, max_y) - self.snapshot.bounds.y;
            let row_base = gy_px as usize * snap_w * 4;
            let dst_row = &mut expanded[py * pw * 4..(py + 1) * pw * 4];
            for (px, &rx) in src_x.iter().enumerate() {
                let si = row_base + rx as usize * 4;
                dst_row[px * 4..px * 4 + 4].copy_from_slice(&self.snapshot.bgra[si..si + 4]);
            }
        }
        let patch = Rc::new(rustpin_core::blur::frosted_blur_bgra(
            &expanded,
            pw,
            ph,
            (2 * r as usize, 2 * r as usize, w, h),
            r,
            1.25,
            0.72,
        ));
        let mut map = self.cache.map.borrow_mut();
        if map.len() >= 96 {
            map.clear();
        }
        map.insert(key, Rc::clone(&patch));
        patch
    }
}
