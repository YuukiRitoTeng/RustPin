/// 解析纯 hex 数字颜色（不含 `#` 前缀，长度 3/6/8）。
/// 先做 ASCII 与 hex 合法性检查，保证任何 UTF-8 边界下切片都不会 panic。
pub fn parse_hex_digits(hex: &str) -> Option<(u8, u8, u8, Option<u8>)> {
    if !hex.is_ascii() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            Some((r, g, b, None))
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some((r, g, b, None))
        }
        8 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
            Some((r, g, b, Some(a)))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn from_bgra(bytes: [u8; 4]) -> Self {
        Self {
            r: bytes[2],
            g: bytes[1],
            b: bytes[0],
            a: bytes[3],
        }
    }

    pub fn to_hex(&self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }

    pub fn to_rgb_string(&self) -> String {
        format!("rgb({}, {}, {})", self.r, self.g, self.b)
    }
}

/// 将 IEEE-754 半精度浮点 (FP16) 解码为 f32，用于解析 HDR 帧缓冲。
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = ((bits >> 10) & 0x1F) as u32;
    let mant = (bits & 0x03FF) as u32;

    match exp {
        0 => {
            if mant == 0 {
                f32::from_bits(sign)
            } else {
                let value = (mant as f32) * (1.0 / 16_777_216.0);
                if sign != 0 {
                    -value
                } else {
                    value
                }
            }
        }
        31 => 0.0,
        _ => f32::from_bits(sign | ((exp + 112) << 23) | (mant << 13)),
    }
}

/// 使用 Narkowicz ACES 电影级色调映射将线性 HDR (scRGB) 亮度压缩到标准 sRGB。
pub fn linear_hdr_to_srgb_u8(linear: f32) -> u8 {
    let x = linear.max(0.0);
    let mapped = (x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14);
    let clamped = mapped.clamp(0.0, 1.0);
    let srgb = if clamped <= 0.003_130_8 {
        12.92 * clamped
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0).round().clamp(0.0, 255.0) as u8
}

pub fn f16_hdr_to_srgb_u8(bits: u16) -> u8 {
    linear_hdr_to_srgb_u8(f16_to_f32(bits))
}

/// 将 HDR 桌面还原为适合普通截图、剪贴板和 PNG 的 sRGB。
/// 参考 HDR Snip 的系统 SDR 白点归一化思路，而不是对 SDR 内容套用电影曲线。
/// <https://github.com/Junior774/hdr-snip/blob/main/src/capture.rs>
pub struct SdrWhiteMapper {
    inv_white: f32,
    srgb_lut: &'static [u8; 16385],
    /// 非负半精度下满足 0 <= v*inv_white <= 1 的最大 half 位模式上界（开区间）。
    fast_max_bits: u16,
    fast_ch: &'static [u8; 65536],
}

impl SdrWhiteMapper {
    /// scRGB 中 1.0 = 80 nit；white_scale 是系统 SDR 白点相对 80 nit 的倍率。
    pub fn new(white_scale: f32) -> Option<Self> {
        if !white_scale.is_finite() || white_scale <= 0.0 {
            return None;
        }
        static LUT: std::sync::OnceLock<[u8; 16385]> = std::sync::OnceLock::new();
        let srgb_lut = LUT.get_or_init(|| {
            std::array::from_fn(|i| {
                let linear = i as f32 / 16384.0;
                let srgb = if linear <= 0.003_130_8 {
                    12.92 * linear
                } else {
                    1.055 * linear.powf(1.0 / 2.4) - 0.055
                };
                (srgb * 255.0).round() as u8
            })
        });
        let inv_white = white_scale.recip();
        let (fast_max_bits, fast_ch) = fast_channel_table(white_scale, inv_white, srgb_lut);
        Some(Self {
            inv_white,
            srgb_lut,
            fast_max_bits,
            fast_ch,
        })
    }

    #[inline]
    fn map_fast_px(&self, r: u16, g: u16, b: u16) -> u32 {
        let maxb = self.fast_max_bits;
        if (r < maxb) & (g < maxb) & (b < maxb) {
            let ch = self.fast_ch.as_ptr();
            unsafe {
                let rv = *ch.add(r as usize) as u32;
                let gv = *ch.add(g as usize) as u32;
                let bv = *ch.add(b as usize) as u32;
                bv | (gv << 8) | (rv << 16) | (255u32 << 24)
            }
        } else {
            let lut = f16_lut();
            let [r, g, b] = self.map_linear([lut[r as usize], lut[g as usize], lut[b as usize]]);
            u32::from_le_bytes([b, g, r, 255])
        }
    }

    fn map_linear(&self, rgb: [f32; 3]) -> [u8; 3] {
        let mut rgb = rgb.map(|c| c * self.inv_white);
        // 普通 SDR 像素不改动，只对超出 sRGB 色域的像素做统一的色度压缩。
        let min = rgb[0].min(rgb[1]).min(rgb[2]);
        if min < 0.0 {
            let y = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
            if y <= 0.0 {
                return [0; 3];
            }
            let chroma = y / (y - min);
            rgb = rgb.map(|c| y + (c - y) * chroma);
        }
        // 高光超出 SDR 白点时统一缩放 RGB，而不是逐通道压缩造成偏色。
        // SDR 白点保持纯白，因此不能同时保留所有 HDR 高光亮度层次。
        let peak = rgb[0].max(rgb[1]).max(rgb[2]).max(1.0);
        let scale = 16384.0 / peak;
        rgb.map(|c| self.srgb_lut[(c * scale + 0.5).clamp(0.0, 16384.0) as usize])
    }

    pub fn map_fp16_to_bgra(&self, r: u16, g: u16, b: u16) -> [u8; 4] {
        self.map_fast_px(r, g, b).to_le_bytes()
    }

    /// 将一段连续 R16G16B16A16_FLOAT（每像素 8 字节）映射为 BGRA8。
    pub fn map_fp16_row(&self, src: &[u8], dst: &mut [u8]) {
        let n = (src.len() / 8).min(dst.len() / 4);
        let ch = self.fast_ch.as_ptr();
        let maxb = self.fast_max_bits as usize;
        unsafe {
            let sp = src.as_ptr() as *const u16;
            let dp = dst.as_mut_ptr() as *mut u32;
            for i in 0..n {
                let r = std::ptr::read_unaligned(sp.add(i * 4)) as usize;
                let g = std::ptr::read_unaligned(sp.add(i * 4 + 1)) as usize;
                let b = std::ptr::read_unaligned(sp.add(i * 4 + 2)) as usize;
                let word = if (r < maxb) & (g < maxb) & (b < maxb) {
                    *ch.add(b) as u32
                        | ((*ch.add(g) as u32) << 8)
                        | ((*ch.add(r) as u32) << 16)
                        | (255u32 << 24)
                } else {
                    self.map_fp16_slow(r as u16, g as u16, b as u16)
                };
                std::ptr::write_unaligned(dp.add(i), word.to_le());
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn map_fp16_slow(&self, r: u16, g: u16, b: u16) -> u32 {
        let lut = f16_lut();
        let [r, g, b] = self.map_linear([lut[r as usize], lut[g as usize], lut[b as usize]]);
        u32::from_le_bytes([b, g, r, 255])
    }

    /// 将源缓冲中宽 `width`、高 `height` 的 FP16 子区域转换进 `dst`（BGRA8）。
    /// 面积达到 1920×1080 时按行分块用 scoped thread 并行，线程数不超过 min(3, 可用核数)。
    pub fn map_fp16_region(
        &self,
        src: &[u8],
        dst: &mut [u8],
        src_pitch: usize,
        dst_pitch: usize,
        width: usize,
        height: usize,
    ) {
        let row_src_bytes = width * 8;
        let row_dst_bytes = width * 4;
        if width == 0 || height == 0 {
            return;
        }
        let pixels = width * height;
        let workers = if pixels >= 1920 * 1080 {
            let n = std::thread::available_parallelism()
                .map(|v| v.get())
                .unwrap_or(1)
                .min(3);
            n.min(height.max(1))
        } else {
            1
        };
        if workers <= 1 {
            for row in 0..height {
                let s = &src[row * src_pitch..row * src_pitch + row_src_bytes];
                let d = &mut dst[row * dst_pitch..row * dst_pitch + row_dst_bytes];
                self.map_fp16_row(s, d);
            }
            return;
        }

        let chunk_rows = height.div_ceil(workers);
        std::thread::scope(|scope| {
            for (chunk_idx, dst_chunk) in dst.chunks_mut(chunk_rows * dst_pitch).enumerate() {
                let start_row = chunk_idx * chunk_rows;
                let rows_in_chunk = dst_chunk.len() / dst_pitch;
                scope.spawn(move || {
                    for row in 0..rows_in_chunk {
                        let src_off = (start_row + row) * src_pitch;
                        let dst_off = row * dst_pitch;
                        self.map_fp16_row(
                            &src[src_off..src_off + row_src_bytes],
                            &mut dst_chunk[dst_off..dst_off + row_dst_bytes],
                        );
                    }
                });
            }
        });
    }
}

fn f16_lut() -> &'static [f32] {
    static LUT: std::sync::OnceLock<Vec<f32>> = std::sync::OnceLock::new();
    LUT.get_or_init(|| (0..=u16::MAX).map(f16_to_f32).collect())
}

fn fast_channel_table(
    white_scale: f32,
    inv_white: f32,
    srgb_lut: &'static [u8; 16385],
) -> (u16, &'static [u8; 65536]) {
    type TableCache = std::sync::OnceLock<std::sync::Mutex<Vec<(u32, u16, &'static [u8; 65536])>>>;
    static CACHE: TableCache = TableCache::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    if let Ok(entries) = cache.lock() {
        if let Some(&(_, maxb, table)) = entries
            .iter()
            .find(|(bits, _, _)| *bits == white_scale.to_bits())
        {
            return (maxb, table);
        }
    }
    let mut lo = 0usize;
    let mut hi = 0x7C00usize;
    while lo < hi {
        let mid = (lo + hi) / 2;
        if f16_to_f32(mid as u16) * inv_white > 1.0 {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let maxb = lo as u16;
    let table: &'static [u8; 65536] = Box::leak(Box::new({
        let mut table = [0u8; 65536];
        for (i, slot) in table.iter_mut().enumerate().take(lo) {
            let sv = f16_to_f32(i as u16) * inv_white;
            let idx = (sv * 16384.0 + 0.5).clamp(0.0, 16384.0) as usize;
            *slot = srgb_lut[idx];
        }
        table
    }));
    if let Ok(mut entries) = cache.lock() {
        if entries.len() >= 16 {
            entries.clear();
        }
        entries.push((white_scale.to_bits(), maxb, table));
    }
    (maxb, table)
}

#[cfg(test)]
mod hdr_tests {
    use super::SdrWhiteMapper;

    #[test]
    fn desktop_white_and_gray_follow_each_monitors_sdr_white_level() {
        for (scale, white, half_white) in [
            (1.0, 0x3c00, 0x3800),
            (2.0, 0x4000, 0x3c00),
            (3.0, 0x4200, 0x3e00),
        ] {
            let mapper = SdrWhiteMapper::new(scale).unwrap();
            assert_eq!(mapper.map_fp16_to_bgra(white, white, white), [255; 4]);
            assert_eq!(
                mapper.map_fp16_to_bgra(half_white, half_white, half_white),
                [188, 188, 188, 255]
            );
            assert_eq!(mapper.map_fp16_to_bgra(white, 0, 0), [0, 0, 255, 255]);
            assert_eq!(mapper.map_fp16_to_bgra(0, 0, 0), [0, 0, 0, 255]);
        }
    }

    #[test]
    fn preserves_sdr_colors_and_compresses_hdr_highlights_without_channel_clipping() {
        let mapper = SdrWhiteMapper::new(2.0).unwrap();
        assert_eq!(mapper.map_linear([0.36, 1.0, 2.0]), [118, 188, 255]);
        assert_eq!(mapper.map_linear([8.0, 4.0, 2.0]), [255, 188, 137]);
        assert_eq!(mapper.map_linear([8.0; 3]), [255; 3]);
        let [r, g, b] = mapper.map_linear([-0.2, 0.8, 1.2]);
        assert_eq!(r, 0);
        assert!(g > r && b > g);
    }

    #[test]
    fn rejects_invalid_reference_white() {
        for scale in [0.0, -1.0, f32::INFINITY, f32::NAN] {
            assert!(SdrWhiteMapper::new(scale).is_none());
        }
    }

    #[test]
    fn f16_lut_covers_all_65536_patterns() {
        let lut = super::f16_lut();
        assert_eq!(lut.len(), 65536);
        for i in 0..=u16::MAX {
            assert_eq!(
                lut[i as usize].to_bits(),
                super::f16_to_f32(i).to_bits(),
                "bits={i:#06x}"
            );
        }
    }

    #[test]
    fn map_fp16_row_matches_scalar_and_handles_extremes() {
        let mut inputs = Vec::new();
        for i in 0..=u16::MAX {
            inputs.push(i);
        }
        let specials: [u16; 12] = [
            0x0000, 0x8000, 0x7BFF, 0x7C00, 0xFC00, 0x7C01, 0xFE00, 0xBC00, 0xFC00, 0x3C00, 0x4000,
            0xC200,
        ];
        let mut src = Vec::with_capacity((inputs.len() + specials.len()) * 8);
        for (i, &bits) in inputs.iter().chain(specials.iter()).enumerate() {
            let g = inputs[(i * 7 + 0x8000) % inputs.len()];
            let b = inputs[(i * 13 + 0x3C00) % inputs.len()];
            src.extend_from_slice(&bits.to_le_bytes());
            src.extend_from_slice(&g.to_le_bytes());
            src.extend_from_slice(&b.to_le_bytes());
            src.extend_from_slice(&0x3C00u16.to_le_bytes());
        }
        let mut dst = vec![0u8; (src.len() / 8) * 4];
        for scale in [1.0, 2.5, 3.4] {
            let mapper = SdrWhiteMapper::new(scale).unwrap();
            mapper.map_fp16_row(&src, &mut dst);
            for (idx, chunk) in src.as_chunks::<8>().0.iter().enumerate() {
                let r = u16::from_le_bytes([chunk[0], chunk[1]]);
                let g = u16::from_le_bytes([chunk[2], chunk[3]]);
                let b = u16::from_le_bytes([chunk[4], chunk[5]]);
                assert_eq!(
                    &dst[idx * 4..idx * 4 + 4],
                    &mapper.map_fp16_to_bgra(r, g, b),
                    "mismatch idx={idx} scale={scale}"
                );
            }
        }
    }

    #[test]
    fn map_fp16_region_parallel_matches_single_thread() {
        let (w, h) = (2048usize, 1024usize);
        let src_pitch = w * 8 + 32;
        let mut src = vec![0u8; src_pitch * h];
        for (i, byte) in src.iter_mut().enumerate() {
            *byte = ((i.wrapping_mul(131) >> 3) & 0xFF) as u8;
        }
        let mapper = SdrWhiteMapper::new(2.5).unwrap();
        let mut par = vec![0u8; w * 4 * h];
        mapper.map_fp16_region(&src[16..], &mut par, src_pitch, w * 4, w, h);
        let mut seq = vec![0u8; w * 4 * h];
        for row in 0..h {
            mapper.map_fp16_row(
                &src[row * src_pitch + 16..row * src_pitch + 16 + w * 8],
                &mut seq[row * w * 4..(row + 1) * w * 4],
            );
        }
        assert_eq!(par, seq);
    }

    #[test]
    #[ignore = "release benchmark"]
    fn bench_map_fp16_region_release() {
        for (w, h) in [(3840usize, 2160usize), (1920, 1080)] {
            // 模拟真实桌面 scRGB：95% 通道亮度在 0..1（SDR 网页/界面），5% 高光在 1..3.25。
            let mut src = vec![0u8; w * h * 8];
            let mut state = 0x1234_5678_9abc_def0u64;
            for px in src.as_chunks_mut::<8>().0.iter_mut() {
                for off in [0usize, 2, 4] {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let r = (state >> 33) as usize % 1000;
                    let bits = if r < 950 {
                        (state as usize % 0x3C00) as u16
                    } else {
                        (0x3C00 + state as usize % 0x500) as u16
                    };
                    px[off..off + 2].copy_from_slice(&bits.to_le_bytes());
                }
                px[6..8].copy_from_slice(&0x3C00u16.to_le_bytes());
            }
            let mut dst = vec![0u8; w * h * 4];
            let mapper = SdrWhiteMapper::new(3.4).unwrap();
            mapper.map_fp16_region(&src, &mut dst, w * 8, w * 4, w, h);
            let mut times = Vec::new();
            for _ in 0..60 {
                let t0 = std::time::Instant::now();
                mapper.map_fp16_region(&src, &mut dst, w * 8, w * 4, w, h);
                times.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            times.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let mean = times.iter().sum::<f64>() / times.len() as f64;
            println!(
                "BENCH {w}x{h}: mean={mean:.3}ms median={:.3}ms p95={:.3}ms min={:.3}ms",
                times[times.len() / 2],
                times[(times.len() as f64 * 0.95) as usize - 1],
                times[0]
            );
        }
    }
    #[test]
    fn hex_digits_reject_multibyte_and_validate_lengths() {
        use super::parse_hex_digits;
        assert_eq!(parse_hex_digits("中"), None); // 3 字节非 ASCII，旧代码在此 panic
        assert_eq!(parse_hex_digits("中文"), None); // 6 字节非 ASCII
        assert_eq!(parse_hex_digits("中文ab"), None); // 8 字节非 ASCII
        assert_eq!(parse_hex_digits("你"), None);
        assert_eq!(parse_hex_digits("🎨"), None); // 4 字节 emoji
        assert_eq!(parse_hex_digits("ab🎨c"), None);
        assert_eq!(parse_hex_digits("＃123456"), None); // 全角井号
        assert_eq!(parse_hex_digits("GG"), None);
        assert_eq!(parse_hex_digits("12G"), None);
        assert_eq!(parse_hex_digits("12345"), None);
        assert_eq!(parse_hex_digits("1234567"), None);
        assert_eq!(parse_hex_digits(""), None);
        assert_eq!(parse_hex_digits("abc"), Some((0xAA, 0xBB, 0xCC, None)));
        assert_eq!(parse_hex_digits("1A2b3C"), Some((0x1A, 0x2B, 0x3C, None)));
        assert_eq!(
            parse_hex_digits("11223344"),
            Some((0x11, 0x22, 0x33, Some(0x44)))
        );
    }
}
