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
        Some(Self {
            inv_white: white_scale.recip(),
            srgb_lut,
        })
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
        let [r, g, b] = self.map_linear([f16_to_f32(r), f16_to_f32(g), f16_to_f32(b)]);
        [b, g, r, 255]
    }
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
}
