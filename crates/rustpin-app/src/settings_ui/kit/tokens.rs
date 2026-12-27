//! 设置中心 UI kit 设计令牌：来自 `docs/winc-ui-spec.md` 的客观颜色/尺寸参数（独立实现，无外部代码）。
//! 深色正文统一柔和 `#D4D8DF`，浅色 `#24272E`，字重除特别标注外均为常规 400。

use crate::theme::PanelTheme;
use rustpin_core::Rgba;

#[derive(Debug, Clone, Copy)]
pub struct KitTokens {
    pub scale: f32,
    pub canvas_bg: Rgba,
    pub sidebar_bg: Rgba,
    pub card_bg: Rgba,
    pub popup_bg: Rgba,
    pub nav_selected: Rgba,
    pub hover: Rgba,
    pub search_fill: Rgba,
    pub editor_bg: Rgba,
    pub seg_track: Rgba,
    pub seg_thumb: Rgba,
    pub seg_thumb_border: Rgba,
    pub text_primary: Rgba,
    pub text_muted: Rgba,
    pub text_dim: Rgba,
    pub divider: Rgba,
    pub border: Rgba,
    pub popup_border: Rgba,
    pub accent: Rgba,
    pub accent_fill: Rgba,
    pub error: Rgba,
    pub switch_off: Rgba,
    pub thumb: Rgba,
    pub scrollbar: Rgba,
    pub scrollbar_active: Rgba,
}

#[inline]
fn hex(r: u8, g: u8, b: u8) -> Rgba {
    Rgba::new(r, g, b, 0xFF)
}

impl KitTokens {
    pub fn new(scale: f32, dark: bool) -> Self {
        let s = scale.clamp(1.0, 3.0);
        if dark {
            Self {
                scale: s,
                canvas_bg: hex(0x1B, 0x1E, 0x24),
                sidebar_bg: hex(0x23, 0x26, 0x2C),
                card_bg: hex(0x23, 0x26, 0x2C),
                popup_bg: hex(0x23, 0x27, 0x2E),
                nav_selected: hex(0x36, 0x39, 0x3E),
                hover: Rgba::new(0xFF, 0xFF, 0xFF, 13),
                search_fill: hex(0x2E, 0x31, 0x37),
                editor_bg: hex(0x1B, 0x1E, 0x24),
                seg_track: hex(0x2E, 0x31, 0x37),
                seg_thumb: hex(0x41, 0x44, 0x49),
                seg_thumb_border: hex(0x4B, 0x4E, 0x53),
                text_primary: hex(0xD4, 0xD8, 0xDF),
                text_muted: hex(0x95, 0x9C, 0xA8),
                text_dim: hex(0x65, 0x6C, 0x78),
                divider: Rgba::new(0xFF, 0xFF, 0xFF, 15),
                border: hex(0x2B, 0x2E, 0x33),
                popup_border: hex(0x37, 0x3A, 0x41),
                accent: hex(0x78, 0xAE, 0xF2),
                accent_fill: hex(0x3D, 0x6F, 0xC4),
                error: hex(0xF0, 0x7F, 0x7F),
                switch_off: Rgba::new(0xFF, 0xFF, 0xFF, 41),
                thumb: hex(0xFF, 0xFF, 0xFF),
                scrollbar: Rgba::new(0xFF, 0xFF, 0xFF, 41),
                scrollbar_active: Rgba::new(0xFF, 0xFF, 0xFF, 82),
            }
        } else {
            Self {
                scale: s,
                canvas_bg: hex(0xFB, 0xFB, 0xFC),
                sidebar_bg: hex(0xF3, 0xF3, 0xF4),
                card_bg: hex(0xF3, 0xF3, 0xF4),
                popup_bg: hex(0xFF, 0xFF, 0xFF),
                nav_selected: hex(0xE9, 0xE9, 0xEA),
                hover: Rgba::new(0x00, 0x00, 0x00, 11),
                search_fill: hex(0xE8, 0xE8, 0xE9),
                editor_bg: hex(0xFB, 0xFB, 0xFC),
                seg_track: hex(0xE8, 0xE8, 0xE9),
                seg_thumb: hex(0xFE, 0xFE, 0xFE),
                seg_thumb_border: hex(0xD5, 0xD5, 0xD6),
                text_primary: hex(0x24, 0x27, 0x2E),
                text_muted: hex(0x5C, 0x63, 0x70),
                text_dim: hex(0x9A, 0xA0, 0xAB),
                divider: Rgba::new(0x00, 0x00, 0x00, 18),
                border: hex(0xE4, 0xE4, 0xE5),
                popup_border: hex(0xEB, 0xEB, 0xEB),
                accent: hex(0x2B, 0x66, 0xD2),
                accent_fill: hex(0x2B, 0x66, 0xD2),
                error: hex(0xC2, 0x37, 0x3A),
                switch_off: Rgba::new(0x00, 0x00, 0x00, 36),
                thumb: hex(0xFF, 0xFF, 0xFF),
                scrollbar: Rgba::new(0x00, 0x00, 0x00, 46),
                scrollbar_active: Rgba::new(0x00, 0x00, 0x00, 92),
            }
        }
    }

    #[inline]
    pub fn px(&self, dp: f32) -> i32 {
        (dp * self.scale).round() as i32
    }

    #[inline]
    pub fn pf(&self, dp: f32) -> f32 {
        dp * self.scale
    }

    pub fn to_panel_theme(self) -> PanelTheme {
        let s = self.scale;
        let mut pt =
            crate::floating_ui::panel_theme_for_config(s, &crate::config::AppConfig::default());
        pt.sidebar_w = self.px(200.0);
        pt.content_pad = self.px(20.0);
        pt.card_radius = self.pf(12.0);
        pt.card_pad_x = self.px(14.0);
        pt.card_pad_y = 0;
        pt.row_h = self.px(54.0);
        pt.ctrl_radius = self.pf(6.0);
        pt.btn_h = self.px(28.0);
        pt.dropdown_w = self.px(150.0);
        pt.dropdown_h = self.px(28.0);
        pt.accent = self.accent;
        pt.accent_hover = self.accent_fill;
        pt.border = self.border;
        pt.control_border = self.border;
        pt.card_bg = self.card_bg;
        pt.canvas_bg = self.canvas_bg;
        pt.input_bg = self.search_fill;
        pt.text_primary = self.text_primary;
        pt.text_muted = self.text_muted;
        pt.text_hint = self.text_dim;
        pt.divider = self.divider;
        pt.hover_bg = self.hover;
        pt.nav_active_bg = self.nav_selected;
        pt.toggle_off_bg = self.switch_off;
        pt.key_bg = self.search_fill;
        pt
    }
}
