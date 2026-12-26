//! CPU 盒式模糊与毛玻璃底板合成：3 遍可分离滑窗盒式滤波近似高斯，O(像素数) 与半径无关。

/// 输入外扩后的 BGRA 图块，做 3 遍水平+垂直盒式模糊后裁出内框，并做饱和度增强与白纱叠加。
/// `crop` 为 `(x0, y0, w, h)`，返回值大小为 `w*h*4` 的不透明 BGRA。
pub fn frosted_blur_bgra(
    src: &[u8],
    pw: usize,
    ph: usize,
    crop: (usize, usize, usize, usize),
    radius: u32,
    saturation: f32,
    white_alpha: f32,
) -> Vec<u8> {
    let (cx, cy, cw, ch) = crop;
    if pw == 0 || ph == 0 || cw == 0 || ch == 0 || src.len() < pw * ph * 4 {
        return vec![0u8; cw * ch * 4];
    }
    let n = pw * ph;
    let mut sb_plane = vec![0u8; n];
    let mut sg_plane = vec![0u8; n];
    let mut sr_plane = vec![0u8; n];
    for i in 0..n {
        sb_plane[i] = src[i * 4];
        sg_plane[i] = src[i * 4 + 1];
        sr_plane[i] = src[i * 4 + 2];
    }
    let mut tb = vec![0u8; n];
    let mut tg = vec![0u8; n];
    let mut tr = vec![0u8; n];
    let r = radius as i32;
    let win = (2 * r + 1) as u32;
    let recip = (1u64 << 32).div_ceil(u64::from(win));
    let shr = |sum: u32| ((u64::from(sum) * recip) >> 32) as u8;
    let r_us = radius as usize;

    let out_x: Vec<usize> = (0..pw).map(|x| (x as i32 - r).max(0) as usize).collect();
    let in_x: Vec<usize> = (0..pw)
        .map(|x| (x as i32 + r + 1).clamp(0, pw as i32 - 1) as usize)
        .collect();
    let out_y: Vec<usize> = (0..ph).map(|y| (y as i32 - r).max(0) as usize).collect();
    let in_y: Vec<usize> = (0..ph)
        .map(|y| (y as i32 + r + 1).clamp(0, ph as i32 - 1) as usize)
        .collect();

    for _ in 0..3 {
        for (s, t) in [
            (&sb_plane, &mut tb),
            (&sg_plane, &mut tg),
            (&sr_plane, &mut tr),
        ] {
            for y in 0..ph {
                let row = y * pw;
                let src_row = &s[row..row + pw];
                let dst_row = &mut t[row..row + pw];
                let mut sum = u32::from(src_row[0]) * (r_us as u32 + 1);
                for p in src_row.iter().take(r_us.min(pw - 1) + 1).skip(1) {
                    sum += u32::from(*p);
                }
                for x in 0..pw {
                    dst_row[x] = shr(sum);
                    sum = (sum + u32::from(src_row[in_x[x]])) - u32::from(src_row[out_x[x]]);
                }
            }
        }
        // 垂直滑窗按行推进，列和常驻 L1
        let mut sums_b = vec![0u32; pw];
        let mut sums_g = vec![0u32; pw];
        let mut sums_r = vec![0u32; pw];
        for k in 0..=r_us.min(ph - 1) {
            let wrow = if k == 0 { (r_us + 1) as u32 } else { 1 };
            let idx = k * pw;
            for x in 0..pw {
                sums_b[x] += u32::from(tb[idx + x]) * wrow;
                sums_g[x] += u32::from(tg[idx + x]) * wrow;
                sums_r[x] += u32::from(tr[idx + x]) * wrow;
            }
        }
        for y in 0..ph {
            let base = y * pw;
            let a = in_y[y] * pw;
            let b = out_y[y] * pw;
            for x in 0..pw {
                sb_plane[base + x] = shr(sums_b[x]);
                sg_plane[base + x] = shr(sums_g[x]);
                sr_plane[base + x] = shr(sums_r[x]);
                sums_b[x] = (sums_b[x] + u32::from(tb[a + x])) - u32::from(tb[b + x]);
                sums_g[x] = (sums_g[x] + u32::from(tg[a + x])) - u32::from(tg[b + x]);
                sums_r[x] = (sums_r[x] + u32::from(tr[a + x])) - u32::from(tr[b + x]);
            }
        }
    }

    let mut out = vec![0u8; cw * ch * 4];
    let wa = white_alpha.clamp(0.0, 1.0);
    let bg_w = 1.0 - wa;
    for y in 0..ch {
        for x in 0..cw {
            let pi = (cy + y) * pw + (cx + x);
            let (b, g, r) = (sb_plane[pi], sg_plane[pi], sr_plane[pi]);
            let luma = 0.114 * b as f32 + 0.587 * g as f32 + 0.299 * r as f32;
            let sat = |c: u8| (luma + (c as f32 - luma) * saturation).clamp(0.0, 255.0);
            let i = (y * cw + x) * 4;
            out[i] = (sat(b) * bg_w + 255.0 * wa).round().clamp(0.0, 255.0) as u8;
            out[i + 1] = (sat(g) * bg_w + 255.0 * wa).round().clamp(0.0, 255.0) as u8;
            out[i + 2] = (sat(r) * bg_w + 255.0 * wa).round().clamp(0.0, 255.0) as u8;
            out[i + 3] = 255;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn uniform_color_stays_uniform() {
        let src = vec![100u8, 150, 200, 255]
            .into_iter()
            .cycle()
            .take(40 * 40 * 4)
            .collect::<Vec<_>>();
        let out = frosted_blur_bgra(&src, 40, 40, (4, 4, 20, 20), 6, 1.0, 0.0);
        for px in out.as_chunks::<4>().0 {
            assert_eq!(&px[..3], &[100, 150, 200]);
        }
    }

    #[test]
    fn frosted_toolbar_release_benchmark() {
        let (w, h) = (1920usize, 1080usize);
        let mut frame = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                frame[i] = (x % 256) as u8;
                frame[i + 1] = (y % 256) as u8;
                frame[i + 2] = ((x + y) % 256) as u8;
                frame[i + 3] = 255;
            }
        }
        let (bw, bh) = (600usize, 56usize);
        let r = 14usize;
        let (pw, ph) = (bw + 4 * r, bh + 4 * r);
        let mut patch = vec![0u8; pw * ph * 4];
        for y in 0..ph {
            let sy = (y + 100).min(h - 1);
            for x in 0..pw {
                let sx = (x + 200).min(w - 1);
                let si = (sy * w + sx) * 4;
                let di = (y * pw + x) * 4;
                patch[di..di + 4].copy_from_slice(&frame[si..si + 4]);
            }
        }
        // 预热
        let _ = frosted_blur_bgra(&patch, pw, ph, (2 * r, 2 * r, bw, bh), r as u32, 1.25, 0.72);
        let start = Instant::now();
        let mut iterations = 0;
        while start.elapsed().as_millis() < 150 {
            let _ = frosted_blur_bgra(&patch, pw, ph, (2 * r, 2 * r, bw, bh), r as u32, 1.25, 0.72);
            iterations += 1;
        }
        let avg = start.elapsed().as_secs_f64() * 1000.0 / iterations as f64;
        println!("toolbar blur 600x56 r={r}: avg {avg:.3} ms over {iterations} iters");
        if !cfg!(debug_assertions) {
            assert!(avg < 4.0, "release blur too slow: {avg:.3} ms");
        }
    }
}
