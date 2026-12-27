//! 设置中心自研组件绘制层：标题栏、搜索框、导航、卡片、行、开关、分段按钮、下拉、滑块、弹层。
//! 所有参数取自 `docs/winc-ui-spec.md` 的设计事实，绘制代码完全独立编写。

use rustpin_core::{PhysicalRect, Rgba};

use crate::floating_ui::{ButtonStyle, ButtonVariant};
use crate::render::Surface;
use crate::text::{measure_text_width, TextAlign, TextRun, TextStyle};
use crate::theme::{PanelTheme, WHITE};

use super::super::{ControlId, DropdownId, HitItem};
use super::KitTokens;

pub fn lerp_rgba(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    let ch = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Rgba::new(ch(a.r, b.r), ch(a.g, b.g), ch(a.b, b.b), ch(a.a, b.a))
}

pub fn with_alpha(c: Rgba, a: u8) -> Rgba {
    Rgba::new(c.r, c.g, c.b, a)
}

pub fn with_opacity(c: Rgba, factor: f32) -> Rgba {
    let a = (f32::from(c.a) * factor.clamp(0.0, 1.0))
        .round()
        .clamp(0.0, 255.0) as u8;
    Rgba::new(c.r, c.g, c.b, a)
}

/// 直接覆盖写入预乘像素（不做二次 alpha 叠加），用于面包屑顶带与内容底色严格同色同 alpha。
pub fn overwrite_premul_rect(surface: &mut Surface<'_>, r: PhysicalRect, color: Rgba) {
    let sw = surface.width();
    let sh = surface.height();
    let x0 = r.x.max(0) as usize;
    let y0 = r.y.max(0) as usize;
    let x1 = r.right().min(sw as i32).max(0) as usize;
    let y1 = r.bottom().min(sh as i32).max(0) as usize;
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let a = u32::from(color.a);
    let pb = ((u32::from(color.b) * a + 127) / 255) as u8;
    let pg = ((u32::from(color.g) * a + 127) / 255) as u8;
    let pr = ((u32::from(color.r) * a + 127) / 255) as u8;
    let buf = surface.pixels_mut();
    for py in y0..y1 {
        let row = &mut buf[(py * sw + x0) * 4..(py * sw + x1) * 4];
        for px in row.as_chunks_mut::<4>().0 {
            *px = [pb, pg, pr, color.a];
        }
    }
}

pub fn search_box_rect(scale: f32, side_w: i32) -> PhysicalRect {
    let t = KitTokens::new(scale, true);
    let x = t.px(10.0);
    let w = (side_w - x - t.px(10.0)).max(80);
    PhysicalRect::new(x, t.px(12.0), w as u32, t.px(28.0) as u32)
}

pub fn search_box_inner_rect(scale: f32, side_w: i32) -> PhysicalRect {
    let t = KitTokens::new(scale, true);
    let b = search_box_rect(scale, side_w);
    let h = t.px(20.0).max(16);
    let y = b.y + (b.height as i32 - h) / 2;
    PhysicalRect::new(
        b.x + t.px(26.0),
        y,
        (b.width as i32 - t.px(26.0) - t.px(8.0)).max(40) as u32,
        h as u32,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn draw_search_box(
    surface: &mut Surface<'_>,
    texts: &mut Vec<TextRun>,
    rect: PhysicalRect,
    show_placeholder: bool,
    focused: bool,
    _s: f32,
    t: &KitTokens,
) {
    let bg = if focused { t.editor_bg } else { t.search_fill };
    surface.fill_rounded_rect(rect, t.pf(6.0), bg);
    if focused {
        surface.stroke_rounded_rect(rect, t.pf(6.0), t.pf(1.0).max(1.0), t.accent);
    }
    let mg_cx = rect.x as f32 + t.pf(14.0);
    let mg_cy = rect.y as f32 + rect.height as f32 * 0.5;
    surface.stroke_circle(mg_cx, mg_cy, t.pf(4.3), t.pf(1.25).max(1.0), t.text_dim);
    surface.draw_line_aa(
        mg_cx + t.pf(3.0),
        mg_cy + t.pf(3.0),
        mg_cx + t.pf(5.4),
        mg_cy + t.pf(5.4),
        t.pf(1.25).max(1.0),
        t.text_dim,
    );
    if show_placeholder {
        texts.push(TextRun {
            x: rect.x + t.px(26.0),
            y: rect.y,
            width: (rect.width as i32 - t.px(34.0)).max(40),
            height: rect.height as i32,
            text: "搜索设置".to_string(),
            style: TextStyle::UiRegular,
            align: TextAlign::LeftEllipsis,
            color: t.text_dim,
        });
    }
}

pub fn window_button_rects(width: i32, s: f32) -> [(ControlId, PhysicalRect); 3] {
    let t = KitTokens::new(s, true);
    let bw = t.px(28.0).max(20);
    let bh = t.px(28.0).max(20);
    let gap = t.px(2.0);
    let margin = t.px(12.0);
    let y = t.px(12.0);
    let close_x = width - margin - bw;
    let max_x = close_x - gap - bw;
    let min_x = max_x - gap - bw;
    [
        (
            ControlId::WinMin,
            PhysicalRect::new(min_x, y, bw as u32, bh as u32),
        ),
        (
            ControlId::WinMax,
            PhysicalRect::new(max_x, y, bw as u32, bh as u32),
        ),
        (
            ControlId::WinClose,
            PhysicalRect::new(close_x, y, bw as u32, bh as u32),
        ),
    ]
}

#[allow(clippy::too_many_arguments)]
pub fn draw_window_controls(
    surface: &mut Surface<'_>,
    _texts: &mut Vec<TextRun>,
    width: i32,
    s: f32,
    t: &KitTokens,
    hovered: Option<ControlId>,
    hits: &mut Vec<HitItem>,
) {
    for (id, rc) in window_button_rects(width, s) {
        let is_hov = hovered == Some(id);
        if is_hov {
            let bg = if id == ControlId::WinClose {
                t.error
            } else {
                t.hover
            };
            surface.fill_rounded_rect(rc, t.pf(6.0), bg);
        }
        let col = if id == ControlId::WinClose && is_hov {
            WHITE
        } else {
            t.text_muted
        };
        let cx = rc.x as f32 + rc.width as f32 * 0.5;
        let cy = rc.y as f32 + rc.height as f32 * 0.5;
        let lw = t.pf(1.25).max(1.0);
        match id {
            ControlId::WinMin => {
                surface.draw_line_aa(cx - t.pf(5.0), cy, cx + t.pf(5.0), cy, lw, col);
            }
            ControlId::WinMax => {
                surface.stroke_rounded_rect(
                    PhysicalRect::new(
                        (cx - t.pf(5.0)).round() as i32,
                        (cy - t.pf(5.0)).round() as i32,
                        t.px(10.0).max(6) as u32,
                        t.px(10.0).max(6) as u32,
                    ),
                    1.0,
                    lw,
                    col,
                );
            }
            _ => {
                surface.draw_line_aa(
                    cx - t.pf(4.5),
                    cy - t.pf(4.5),
                    cx + t.pf(4.5),
                    cy + t.pf(4.5),
                    lw,
                    col,
                );
                surface.draw_line_aa(
                    cx + t.pf(4.5),
                    cy - t.pf(4.5),
                    cx - t.pf(4.5),
                    cy + t.pf(4.5),
                    lw,
                    col,
                );
            }
        }
        hits.push(HitItem { id, rect: rc });
    }
}

pub fn draw_card_panel(surface: &mut Surface<'_>, rect: PhysicalRect, pt: PanelTheme) {
    surface.fill_rounded_rect(rect, pt.card_radius, pt.card_bg);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_button(
    surface: &mut Surface<'_>,
    rect: PhysicalRect,
    label: &str,
    style: ButtonStyle,
    pt: PanelTheme,
    texts: &mut Vec<TextRun>,
) {
    let dark = pt.text_primary.r < 0x80;
    let accent_fill = if dark {
        Rgba::new(0x3D, 0x6F, 0xC4, 0xFF)
    } else {
        Rgba::new(0x2B, 0x66, 0xD2, 0xFF)
    };
    let (bg, fg) = match style.variant {
        ButtonVariant::Primary => {
            if style.disabled {
                (pt.hover_bg, pt.text_hint)
            } else if style.hovered {
                (lerp_rgba(accent_fill, pt.card_bg, 0.15), WHITE)
            } else {
                (accent_fill, WHITE)
            }
        }
        ButtonVariant::Secondary => {
            if style.disabled {
                (pt.hover_bg, pt.text_hint)
            } else if style.hovered {
                (pt.nav_active_bg, pt.text_primary)
            } else {
                (pt.hover_bg, pt.text_primary)
            }
        }
        ButtonVariant::Danger => {
            let err = if dark {
                Rgba::new(0xF0, 0x7F, 0x7F, 0xFF)
            } else {
                Rgba::new(0xC2, 0x37, 0x3A, 0xFF)
            };
            if style.disabled {
                (pt.hover_bg, pt.text_hint)
            } else {
                (err, WHITE)
            }
        }
    };
    surface.fill_rounded_rect(rect, pt.ctrl_radius.min(rect.height as f32 * 0.5), bg);
    texts.push(TextRun {
        x: rect.x + (6.0 * pt.scale).round() as i32,
        y: rect.y,
        width: (rect.width as i32 - (12.0 * pt.scale).round() as i32).max(12),
        height: rect.height as i32,
        text: label.to_string(),
        style: TextStyle::UiRegular,
        align: TextAlign::Center,
        color: fg,
    });
}

pub fn draw_input(
    surface: &mut Surface<'_>,
    rect: PhysicalRect,
    value: &str,
    focused: bool,
    _hovered: bool,
    pt: PanelTheme,
    texts: &mut Vec<TextRun>,
) {
    let bg = if focused { pt.canvas_bg } else { pt.input_bg };
    surface.fill_rounded_rect(rect, pt.ctrl_radius, bg);
    if focused {
        surface.stroke_rounded_rect(rect, pt.ctrl_radius, (1.2 * pt.scale).max(1.0), pt.accent);
    }
    if !focused {
        let pad = (10.0 * pt.scale).round() as i32;
        texts.push(TextRun {
            x: rect.x + pad,
            y: rect.y,
            width: (rect.width as i32 - pad * 2).max(20),
            height: rect.height as i32,
            text: value.to_string(),
            style: TextStyle::UiRegular,
            align: TextAlign::LeftEllipsis,
            color: pt.text_primary,
        });
    }
}

pub fn draw_group_title(
    texts: &mut Vec<TextRun>,
    x: i32,
    y: i32,
    w: i32,
    title: &str,
    s: f32,
    t: &KitTokens,
) {
    texts.push(TextRun {
        x,
        y,
        width: w.max(40),
        height: (26.0 * s).round() as i32,
        text: title.to_string(),
        style: TextStyle::UiSmall,
        align: TextAlign::Left,
        color: t.text_dim,
    });
}

#[allow(clippy::too_many_arguments)]
pub fn draw_row_label(
    texts: &mut Vec<TextRun>,
    x: i32,
    row_y: i32,
    w: i32,
    label: &str,
    enabled: bool,
    s: f32,
    t: &KitTokens,
) {
    texts.push(TextRun {
        x,
        y: row_y + (5.0 * s).round() as i32,
        width: w.max(40),
        height: (26.0 * s).round() as i32,
        text: label.to_string(),
        style: TextStyle::UiRegular,
        align: TextAlign::Left,
        color: if enabled {
            t.text_primary
        } else {
            t.text_muted
        },
    });
}

#[allow(clippy::too_many_arguments)]
pub fn draw_row_hint(
    texts: &mut Vec<TextRun>,
    x: i32,
    y: i32,
    w: i32,
    text: &str,
    s: f32,
    t: &KitTokens,
) {
    texts.push(TextRun {
        x,
        y,
        width: w.max(40),
        height: (20.0 * s).round() as i32,
        text: text.to_string(),
        style: TextStyle::UiSmall,
        align: TextAlign::LeftEllipsis,
        color: t.text_muted,
    });
}

pub fn draw_row_divider(surface: &mut Surface<'_>, x: i32, y: i32, w: i32, _s: f32, t: &KitTokens) {
    surface.fill_rect(x, y - 1, w, 1, t.divider);
}

pub fn draw_toggle(
    surface: &mut Surface<'_>,
    rect: PhysicalRect,
    frac: f32,
    s: f32,
    t: &KitTokens,
) {
    let frac = frac.clamp(0.0, 1.0);
    surface.fill_rounded_rect(
        rect,
        rect.height as f32 * 0.5,
        lerp_rgba(t.switch_off, t.accent, frac),
    );
    let margin = 2.0 * s;
    let kr = 7.0 * s;
    let cx = rect.x as f32 + margin + kr + frac * (rect.width as f32 - 2.0 * (margin + kr));
    surface.fill_circle(cx, rect.y as f32 + rect.height as f32 * 0.5, kr, t.thumb);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_slider_track_thumb(
    surface: &mut Surface<'_>,
    track_x: i32,
    track_w: i32,
    cy: i32,
    frac: f32,
    enabled: bool,
    s: f32,
    t: &KitTokens,
) {
    let frac = frac.clamp(0.0, 1.0);
    let track_h = (4.0 * s).round().max(2.0) as i32;
    let ty = cy - track_h / 2;
    surface.fill_rounded_rect(
        PhysicalRect::new(track_x, ty, track_w.max(1) as u32, track_h as u32),
        track_h as f32 * 0.5,
        t.switch_off,
    );
    let fill_w = (frac * track_w as f32).round() as i32;
    if fill_w > 0 {
        surface.fill_rounded_rect(
            PhysicalRect::new(track_x, ty, fill_w as u32, track_h as u32),
            track_h as f32 * 0.5,
            if enabled { t.accent } else { t.text_dim },
        );
    }
    let thumb_x = track_x as f32 + frac * track_w as f32;
    surface.fill_circle(
        thumb_x,
        cy as f32,
        5.0 * s,
        if enabled { t.accent } else { t.text_dim },
    );
}

pub fn theme_segment_rects(
    inner_r: i32,
    row_y: i32,
    row_h: i32,
    s: f32,
) -> (PhysicalRect, [PhysicalRect; 3]) {
    let t = KitTokens::new(s, true);
    let widths = [t.px(68.0), t.px(44.0), t.px(44.0)];
    let pad = t.px(2.0);
    let gap = t.px(2.0);
    let total_w = widths.iter().sum::<i32>() + gap * 2 + pad * 2;
    let outer_h = t.px(28.0).max(20);
    let ox = inner_r - total_w;
    let oy = row_y + (row_h - outer_h) / 2;
    let outer = PhysicalRect::new(ox, oy, total_w as u32, outer_h as u32);
    let inner_h = (outer_h - pad * 2).max(12);
    let iy = oy + pad;
    let x0 = ox + pad;
    let x1 = x0 + widths[0] + gap;
    let x2 = x1 + widths[1] + gap;
    let segs = [
        PhysicalRect::new(x0, iy, widths[0].max(10) as u32, inner_h as u32),
        PhysicalRect::new(x1, iy, widths[1].max(10) as u32, inner_h as u32),
        PhysicalRect::new(x2, iy, widths[2].max(10) as u32, inner_h as u32),
    ];
    (outer, segs)
}

#[allow(clippy::too_many_arguments)]
pub fn draw_segmented_visual(
    surface: &mut Surface<'_>,
    texts: &mut Vec<TextRun>,
    outer: PhysicalRect,
    segs: &[PhysicalRect; 3],
    labels: [&str; 3],
    selected_idx: usize,
    hovered: Option<ControlId>,
    seg_ids: [ControlId; 3],
    s: f32,
    t: &KitTokens,
) {
    surface.fill_rounded_rect(outer, t.pf(8.0), t.seg_track);
    for (i, rc) in segs.iter().enumerate() {
        let is_sel = i == selected_idx;
        let is_hov = hovered == Some(seg_ids[i]);
        if is_sel {
            surface.fill_rounded_rect(*rc, t.pf(6.0), t.seg_thumb);
            surface.stroke_rounded_rect(*rc, t.pf(6.0), (0.5 * s).max(0.8), t.seg_thumb_border);
        } else if is_hov {
            surface.fill_rounded_rect(*rc, t.pf(6.0), t.hover);
        }
        texts.push(TextRun {
            x: rc.x,
            y: rc.y,
            width: rc.width as i32,
            height: rc.height as i32,
            text: labels[i].to_string(),
            style: TextStyle::UiSmall,
            align: TextAlign::Center,
            color: if is_sel || is_hov {
                t.text_primary
            } else {
                t.text_muted
            },
        });
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_dropdown_control(
    surface: &mut Surface<'_>,
    texts: &mut Vec<TextRun>,
    inner_r: i32,
    cy: i32,
    val_label: &str,
    active_bg: bool,
    s: f32,
    t: &KitTokens,
) {
    let max_tw = t.px(134.0).max(40);
    let full_tw = measure_text_width(val_label, TextStyle::UiRegular, s).ceil() as i32;
    let tw = full_tw.min(max_tw).max(12);
    let text_right = inner_r - t.px(16.0);
    let val_x = text_right - tw;
    if active_bg {
        let hrc = PhysicalRect::new(
            val_x - t.px(8.0),
            cy - t.px(14.0),
            (inner_r + t.px(8.0) - (val_x - t.px(8.0))).max(24) as u32,
            t.px(28.0) as u32,
        );
        surface.fill_rounded_rect(hrc, t.pf(6.0), t.hover);
    }
    let cx = inner_r as f32 - 4.0 * s;
    let lw = t.pf(1.2).max(1.0);
    surface.draw_line_aa(
        cx - t.pf(3.2),
        cy as f32 - t.pf(1.8),
        cx,
        cy as f32 - t.pf(4.8),
        lw,
        t.text_dim,
    );
    surface.draw_line_aa(
        cx,
        cy as f32 - t.pf(4.8),
        cx + t.pf(3.2),
        cy as f32 - t.pf(1.8),
        lw,
        t.text_dim,
    );
    surface.draw_line_aa(
        cx - t.pf(3.2),
        cy as f32 + t.pf(1.8),
        cx,
        cy as f32 + t.pf(4.8),
        lw,
        t.text_dim,
    );
    surface.draw_line_aa(
        cx,
        cy as f32 + t.pf(4.8),
        cx + t.pf(3.2),
        cy as f32 + t.pf(1.8),
        lw,
        t.text_dim,
    );

    texts.push(TextRun {
        x: val_x,
        y: cy - t.px(10.0),
        width: tw,
        height: t.px(20.0).max(16),
        text: val_label.to_string(),
        style: TextStyle::UiRegular,
        align: TextAlign::LeftEllipsis,
        color: if active_bg {
            t.text_primary
        } else {
            t.text_muted
        },
    });
}

#[allow(clippy::too_many_arguments)]
pub fn popup_options_view(
    surface: &mut Surface<'_>,
    texts: &mut Vec<TextRun>,
    hits: &mut Vec<HitItem>,
    dd_id: DropdownId,
    labels: &[&str],
    selected_idx: usize,
    anchor: PhysicalRect,
    win_w: i32,
    win_h: i32,
    hovered: Option<ControlId>,
    _s: f32,
    t: &KitTokens,
) {
    let n = labels.len() as i32;
    if n == 0 {
        return;
    }
    let pad_y = t.px(5.0);
    let row_h = t.px(24.0).max(16);
    let pop_w = anchor.width.min(t.px(420.0) as u32).max(t.px(160.0) as u32) as i32;
    let pop_h = pad_y * 2 + row_h * n;
    let pop_y = if anchor.bottom() + t.px(4.0) + pop_h <= win_h - t.px(8.0) {
        anchor.bottom() + t.px(4.0)
    } else {
        (anchor.y - t.px(4.0) - pop_h).max(t.px(8.0))
    };
    let pop_x =
        (anchor.right() - pop_w).clamp(t.px(8.0), (win_w - pop_w - t.px(8.0)).max(t.px(8.0)));
    let pop_rect = PhysicalRect::new(pop_x, pop_y, pop_w as u32, pop_h as u32);
    surface.draw_soft_shadow(pop_rect, t.pf(8.0), t.px(4.0));
    surface.fill_rounded_rect(pop_rect, t.pf(8.0), t.popup_bg);
    surface.stroke_rounded_rect(pop_rect, t.pf(8.0), 1.0, t.popup_border);

    for (i, label) in labels.iter().enumerate() {
        let opt_row = PhysicalRect::new(
            pop_rect.x + t.px(4.0),
            pop_rect.y + pad_y + i as i32 * row_h,
            (pop_rect.width as i32 - t.px(8.0)).max(20) as u32,
            row_h as u32,
        );
        let id = ControlId::DropdownOption(dd_id, i);
        let is_hov = hovered == Some(id);
        if is_hov {
            let hl = PhysicalRect::new(
                opt_row.x + t.px(4.0),
                opt_row.y + t.px(1.0),
                (opt_row.width as i32 - t.px(8.0)).max(12) as u32,
                (opt_row.height as i32 - t.px(2.0)).max(10) as u32,
            );
            surface.fill_rounded_rect(hl, t.pf(6.0), t.accent_fill);
        }
        let text_col = if is_hov { WHITE } else { t.text_primary };
        if i == selected_idx {
            let mx = opt_row.x as f32 + t.pf(13.0);
            let my = opt_row.y as f32 + opt_row.height as f32 * 0.5;
            let lw = t.pf(1.5).max(1.0);
            surface.draw_line_aa(
                mx - t.pf(3.4),
                my,
                mx - t.pf(0.8),
                my + t.pf(2.6),
                lw,
                text_col,
            );
            surface.draw_line_aa(
                mx - t.pf(0.8),
                my + t.pf(2.6),
                mx + t.pf(4.2),
                my - t.pf(3.0),
                lw,
                text_col,
            );
        }
        let tx = opt_row.x + t.px(28.0);
        texts.push(TextRun {
            x: tx,
            y: opt_row.y,
            width: (opt_row.right() - t.px(12.0) - tx).max(20),
            height: row_h,
            text: (*label).to_string(),
            style: TextStyle::UiRegular,
            align: TextAlign::LeftEllipsis,
            color: text_col,
        });
        hits.push(HitItem { id, rect: opt_row });
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_title_bar(
    surface: &mut Surface<'_>,
    texts: &mut Vec<TextRun>,
    hits: &mut Vec<HitItem>,
    width: i32,
    side_w: i32,
    header_h: i32,
    crumb_current: &str,
    crumb_bg: Rgba,
    s: f32,
    t: &KitTokens,
    hovered: Option<ControlId>,
) {
    overwrite_premul_rect(
        surface,
        PhysicalRect::new(
            side_w + 1,
            0,
            (width - side_w - 1).max(0) as u32,
            header_h as u32,
        ),
        crumb_bg,
    );
    let bx = side_w + t.px(20.0);
    let bw = measure_text_width("设置", TextStyle::UiRegular, s).ceil() as i32;
    let crumb_y = (header_h - t.px(20.0)) / 2;
    let th = t.px(20.0).max(16);
    texts.push(TextRun {
        x: bx,
        y: crumb_y,
        width: (bw + t.px(4.0)).max(24),
        height: th,
        text: "设置".to_string(),
        style: TextStyle::UiRegular,
        align: TextAlign::Left,
        color: t.text_muted,
    });
    let acx = bx as f32 + bw as f32 + t.pf(10.0);
    let acy = header_h as f32 * 0.5;
    let lw = t.pf(1.2).max(1.0);
    surface.draw_line_aa(
        acx - t.pf(2.4),
        acy - t.pf(3.2),
        acx + t.pf(1.6),
        acy,
        lw,
        t.text_dim,
    );
    surface.draw_line_aa(
        acx + t.pf(1.6),
        acy,
        acx - t.pf(2.4),
        acy + t.pf(3.2),
        lw,
        t.text_dim,
    );
    let px = bx + bw + t.px(20.0);
    texts.push(TextRun {
        x: px,
        y: crumb_y,
        width: (width - t.px(108.0) - px).max(80),
        height: th,
        text: crumb_current.to_string(),
        style: TextStyle::UiRegular,
        align: TextAlign::LeftEllipsis,
        color: t.text_primary,
    });
    draw_window_controls(surface, texts, width, s, t, hovered, hits);
}
