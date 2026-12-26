//! 桌面贴图卡片的纯 CPU 外框光晕与图像重采样合成（供 Win32 渲染与原生基准共用）。

use crate::{CapturedFrame, Rgba};

#[derive(Debug, Clone, Copy)]
pub struct PinChromeColors {
    pub accent_on_dark: Rgba,
    pub accent: Rgba,
    pub text_hint: Rgba,
    pub text_secondary: Rgba,
    pub floating_bg: Rgba,
    pub toolbar_icon: Rgba,
}

#[derive(Debug, Clone, Copy)]
pub struct PinChromeMetrics {
    pub shadow_x: i32,
    pub shadow_top: i32,
    pub shadow_bottom: i32,
    pub mat_pad: i32,
    pub card_radius: f32,
}

impl PinChromeMetrics {
    pub const fn for_style(elevated: bool) -> Self {
        if elevated {
            // 紧贴原图的主题色边框和光晕无需额外白边。
            Self {
                shadow_x: 12,
                shadow_top: 12,
                shadow_bottom: 12,
                mat_pad: 1,
                card_radius: 1.0,
            }
        } else {
            Self {
                shadow_x: 6,
                shadow_top: 6,
                shadow_bottom: 8,
                mat_pad: 1,
                card_radius: 0.5,
            }
        }
    }

    pub const fn img_offset_x(self) -> i32 {
        self.shadow_x + self.mat_pad
    }

    pub const fn img_offset_y(self) -> i32 {
        self.shadow_top + self.mat_pad
    }

    pub const fn total_w(self, img_w: i32) -> i32 {
        img_w + (self.shadow_x + self.mat_pad) * 2
    }

    pub const fn total_h(self, img_h: i32) -> i32 {
        img_h + self.shadow_top + self.shadow_bottom + self.mat_pad * 2
    }
}

pub fn render_pin_chrome(
    img_w: i32,
    img_h: i32,
    elevated_card: bool,
    topmost: bool,
    hovered: bool,
    colors: PinChromeColors,
) -> (i32, i32, Vec<u8>) {
    let m = PinChromeMetrics::for_style(elevated_card);
    let win_w = m.total_w(img_w);
    let win_h = m.total_h(img_h);
    let w_usize = win_w as usize;
    let h_usize = win_h as usize;
    let mut buf = vec![0u8; w_usize * h_usize * 4];

    let m = PinChromeMetrics::for_style(elevated_card);
    let win_w = m.total_w(img_w);
    let win_h = m.total_h(img_h);
    let w_usize = win_w as usize;
    let h_usize = win_h as usize;
    let mut buf = vec![0u8; w_usize * h_usize * 4];

    let card_x = m.shadow_x;
    let card_y = m.shadow_top;
    let card_w = img_w + m.mat_pad * 2;
    let card_h = img_h + m.mat_pad * 2;
    let card_cx = card_x as f32 + card_w as f32 * 0.5;
    let card_cy = card_y as f32 + card_h as f32 * 0.5;
    let card_hx = card_w as f32 * 0.5 - m.card_radius;
    let card_hy = card_h as f32 * 0.5 - m.card_radius;

    let img_x = m.img_offset_x();
    let img_y = m.img_offset_y();

    let use_accent_glow = elevated_card && topmost;
    let (border, border_alpha) = if hovered {
        (colors.accent_on_dark, 0.98)
    } else if use_accent_glow {
        (colors.accent, 0.94)
    } else if topmost {
        (colors.text_hint, 0.80)
    } else {
        (colors.text_secondary, 0.72)
    };

    let (glow, glow_peak, glow_sigma) = if use_accent_glow {
        if hovered {
            (colors.accent_on_dark, 0.60, 5.1)
        } else {
            (colors.accent, 0.48, 4.7)
        }
    } else if elevated_card {
        (colors.floating_bg, 0.28, 4.8)
    } else {
        (colors.toolbar_icon, 0.20, 3.4)
    };
    let dark_ambient_peak = if use_accent_glow { 0.14f32 } else { 0.0f32 };

    // 第一阶段：绘制外圈柔和外发光投影与紧贴截图的 1px 精致边框（跳过内部截图区，零多余开销）。
    for py in 0..win_h {
        let fy = py as f32 + 0.5;
        let dy_card = (fy - card_cy).abs() - card_hy;
        let dy_amb = (fy - (card_cy + 1.5)).abs() - card_hy;
        let row_off = py as usize * w_usize;
        let in_img_y = py >= img_y && py < img_y + img_h;

        for px in 0..win_w {
            if in_img_y && px >= img_x && px < img_x + img_w {
                continue;
            }
            let fx = px as f32 + 0.5;
            let dx_card = (fx - card_cx).abs() - card_hx;
            let d_card = sd_rounded_box(dx_card, dy_card, m.card_radius);
            let card_cov = (0.5 - d_card).clamp(0.0, 1.0);

            let mut dst_r = 0.0f32;
            let mut dst_g = 0.0f32;
            let mut dst_b = 0.0f32;
            let mut dst_a = 0.0f32;

            if card_cov < 1.0 {
                let d_out = d_card.max(0.0);
                // 先铺一层极淡的深色环境影，确保贴在纯白底色网页上也能保持轻盈层次感。
                if dark_ambient_peak > 0.0 {
                    let d_amb = sd_rounded_box(dx_card, dy_amb, m.card_radius).max(0.0);
                    let aa = dark_ambient_peak * (-(d_amb / 4.2).powf(1.6)).exp();
                    if aa > 0.002 {
                        dst_r = f32::from(colors.floating_bg.r) * aa;
                        dst_g = f32::from(colors.floating_bg.g) * aa;
                        dst_b = f32::from(colors.floating_bg.b) * aa;
                        dst_a = aa;
                    }
                }
                // 再叠加主题光晕或中性投影。
                let ga = glow_peak * (-(d_out / glow_sigma).powf(1.55)).exp();
                if ga > 0.002 {
                    let inv = 1.0 - ga;
                    dst_r = f32::from(glow.r) * ga + dst_r * inv;
                    dst_g = f32::from(glow.g) * ga + dst_g * inv;
                    dst_b = f32::from(glow.b) * ga + dst_b * inv;
                    dst_a = ga + dst_a * inv;
                }
            }

            if card_cov > 0.0 {
                let ba = border_alpha * card_cov;
                let inv_b = 1.0 - ba;
                dst_r = f32::from(border.r) * ba + dst_r * inv_b;
                dst_g = f32::from(border.g) * ba + dst_g * inv_b;
                dst_b = f32::from(border.b) * ba + dst_b * inv_b;
                dst_a = ba + dst_a * inv_b;
            }

            if dst_a > 0.001 {
                let idx = (row_off + px as usize) * 4;
                let a_u8 = (dst_a * 255.0).round().clamp(0.0, 255.0) as u8;
                buf[idx] = dst_b.round().clamp(0.0, a_u8 as f32) as u8;
                buf[idx + 1] = dst_g.round().clamp(0.0, a_u8 as f32) as u8;
                buf[idx + 2] = dst_r.round().clamp(0.0, a_u8 as f32) as u8;
                buf[idx + 3] = a_u8;
            }
        }
    }

    (win_w, win_h, buf)
}

pub fn composite_pin_image(
    buf: &mut [u8],
    frame: &CapturedFrame,
    img_w: i32,
    img_h: i32,
    elevated_card: bool,
    allow_box: bool,
) {
    let m = PinChromeMetrics::for_style(elevated_card);
    let w_usize = m.total_w(img_w) as usize;
    let img_x = m.img_offset_x();
    let img_y = m.img_offset_y();
    // 第二阶段：将截图原像素完整绘制进内框（1:1 原尺寸走高速直拷，缩放走双线性插值），零裁切零留白。
    let src_w = frame.width() as usize;
    let src_h = frame.height() as usize;
    let is_identity = src_w as i32 == img_w && src_h as i32 == img_h;
    let scale_x = src_w as f32 / img_w.max(1) as f32;
    let scale_y = src_h as f32 / img_h.max(1) as f32;

    for iy in 0..img_h {
        let py = img_y + iy;
        let row_dst = py as usize * w_usize;
        if is_identity {
            let src_row = &frame.bgra[iy as usize * src_w * 4..(iy as usize + 1) * src_w * 4];
            for (ix, s) in src_row.as_chunks::<4>().0.iter().enumerate() {
                let idx = (row_dst + img_x as usize + ix) * 4;
                alpha_blend_over(&mut buf[idx..idx + 4], [s[0], s[1], s[2], s[3]]);
            }
        } else if allow_box && should_use_box_downscale(src_w, src_h, img_w, img_h) {
            // 缩小到原尺寸 0.5 倍以下时先用盒式区域平均抑制摩尔纹与文字断笔，再做 alpha 混合。
            for ix in 0..img_w {
                let (sb, sg, sr, sa) =
                    sample_box_bgra(&frame.bgra, src_w, src_h, ix, iy, scale_x, scale_y);
                let idx = (row_dst + (img_x + ix) as usize) * 4;
                alpha_blend_over(&mut buf[idx..idx + 4], [sb, sg, sr, sa]);
            }
        } else {
            for ix in 0..img_w {
                let (sb, sg, sr, sa) =
                    sample_bilinear_bgra(&frame.bgra, src_w, src_h, ix, iy, scale_x, scale_y);
                let idx = (row_dst + (img_x + ix) as usize) * 4;
                alpha_blend_over(&mut buf[idx..idx + 4], [sb, sg, sr, sa]);
            }
        }
    }
}

#[inline]
fn sd_rounded_box(dx: f32, dy: f32, radius: f32) -> f32 {
    let ox = dx.max(0.0);
    let oy = dy.max(0.0);
    let outside = (ox * ox + oy * oy).sqrt();
    let inside = dx.max(dy).min(0.0);
    outside + inside - radius
}

#[inline]
pub fn sample_bilinear_bgra(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dx: i32,
    dy: i32,
    scale_x: f32,
    scale_y: f32,
) -> (u8, u8, u8, u8) {
    let fx = ((dx as f32 + 0.5) * scale_x - 0.5).clamp(0.0, (src_w - 1) as f32);
    let fy = ((dy as f32 + 0.5) * scale_y - 0.5).clamp(0.0, (src_h - 1) as f32);
    let x0 = fx.floor() as usize;
    let y0 = fy.floor() as usize;
    let x1 = (x0 + 1).min(src_w - 1);
    let y1 = (y0 + 1).min(src_h - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;
    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;

    let i00 = (y0 * src_w + x0) * 4;
    let i10 = (y0 * src_w + x1) * 4;
    let i01 = (y1 * src_w + x0) * 4;
    let i11 = (y1 * src_w + x1) * 4;

    let b = src[i00] as f32 * w00
        + src[i10] as f32 * w10
        + src[i01] as f32 * w01
        + src[i11] as f32 * w11;
    let g = src[i00 + 1] as f32 * w00
        + src[i10 + 1] as f32 * w10
        + src[i01 + 1] as f32 * w01
        + src[i11 + 1] as f32 * w11;
    let r = src[i00 + 2] as f32 * w00
        + src[i10 + 2] as f32 * w10
        + src[i01 + 2] as f32 * w01
        + src[i11 + 2] as f32 * w11;
    let a = src[i00 + 3] as f32 * w00
        + src[i10 + 3] as f32 * w10
        + src[i01 + 3] as f32 * w01
        + src[i11 + 3] as f32 * w11;
    (
        b.round().clamp(0.0, 255.0) as u8,
        g.round().clamp(0.0, 255.0) as u8,
        r.round().clamp(0.0, 255.0) as u8,
        a.round().clamp(0.0, 255.0) as u8,
    )
}

pub fn should_use_box_downscale(src_w: usize, src_h: usize, dst_w: i32, dst_h: i32) -> bool {
    (dst_w.max(1) as usize).saturating_mul(2) < src_w
        || (dst_h.max(1) as usize).saturating_mul(2) < src_h
}

/// 盒式区域平均滤波：对目标像素对应的源像素区域按预乘 alpha 求均值，避免透明边缘混入黑边。
pub fn sample_box_bgra(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dx: i32,
    dy: i32,
    scale_x: f32,
    scale_y: f32,
) -> (u8, u8, u8, u8) {
    let max_x = src_w.saturating_sub(1) as i32;
    let max_y = src_h.saturating_sub(1) as i32;
    let x0 = ((dx as f32 * scale_x).floor() as i32).clamp(0, max_x);
    let x1 = (((dx + 1) as f32 * scale_x).ceil() as i32).clamp(x0 + 1, src_w as i32);
    let y0 = ((dy as f32 * scale_y).floor() as i32).clamp(0, max_y);
    let y1 = (((dy + 1) as f32 * scale_y).ceil() as i32).clamp(y0 + 1, src_h as i32);
    let mut sb = 0u64;
    let mut sg = 0u64;
    let mut sr = 0u64;
    let mut sa = 0u64;
    let mut count = 0u64;
    for py in y0..y1 {
        for px in x0..x1 {
            let i = (py as usize * src_w + px as usize) * 4;
            let a = src[i + 3] as u64;
            sb += src[i] as u64 * a;
            sg += src[i + 1] as u64 * a;
            sr += src[i + 2] as u64 * a;
            sa += a;
            count += 1;
        }
    }
    let avg_a = sa / count.max(1);
    let b = sb.checked_div(sa).map(|v| v as u8).unwrap_or(0);
    let g = sg.checked_div(sa).map(|v| v as u8).unwrap_or(0);
    let r = sr.checked_div(sa).map(|v| v as u8).unwrap_or(0);
    (b, g, r, avg_a.min(255) as u8)
}

pub fn alpha_blend_over(dst: &mut [u8], src: [u8; 4]) {
    let sa = src[3] as u32;
    if sa == 255 {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
        dst[3] = 255;
        return;
    }
    if sa == 0 {
        return;
    }
    let inv = 255 - sa;
    dst[0] = ((src[0] as u32 * sa + dst[0] as u32 * inv) / 255) as u8;
    dst[1] = ((src[1] as u32 * sa + dst[1] as u32 * inv) / 255) as u8;
    dst[2] = ((src[2] as u32 * sa + dst[2] as u32 * inv) / 255) as u8;
    dst[3] = 255;
}

/// 在保持宽高比不变的前提下满足最小短边尺寸（若超长边触及 max_long 则整体等比收敛，绝不拉伸）。
pub fn aspect_min_display_size(w0: f32, h0: f32, min_short: f32, max_long: f32) -> (i32, i32) {
    let w = w0.max(1.0);
    let h = h0.max(1.0);
    let mut factor = (min_short / w.min(h)).max(1.0);
    if w.max(h) * factor > max_long.max(1.0) {
        factor = factor.min(max_long.max(1.0) / w.max(h));
    }
    (
        (w * factor).round().max(1.0) as i32,
        (h * factor).round().max(1.0) as i32,
    )
}
