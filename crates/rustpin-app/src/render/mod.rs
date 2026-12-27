//! 截图蒙层合成与增量脏区渲染调度模块。
//!
//! 职责划分：
//! - `mod.rs`：维护显示器原图/压暗底图缓存（[`MonitorCache`]）与跨帧 8 图层增量脏区引擎
//!   （[`render_monitor_incremental`]），通过不动点脏区传播与局部矩形合并，将 4K 拖拽单帧耗时降至亚毫秒级；
//! - [`surface`]：32 位 BGRA 软件像素画布与抗锯齿 SDF 基础绘图原语；
//! - [`toolbar`]：主工具栏、下拉切换菜单、二级样式条、滑块弹层及活动图形/折线控点；
//! - [`color_picker`]：PixPin 风格标注调色板浮窗（SV 方格、色相/透明度滑轨、吸管与格式输入）；
//! - [`overlays`]：选区边框/手柄/尺寸胶囊、自动避让快捷键提示卡、像素放大镜与屏幕像素标尺。

mod color_picker;
mod glass;
mod overlays;
mod surface;
mod toolbar;

pub(crate) use crate::icons::draw_toolbar_icon;
use crate::icons::draw_toolbar_icon_sized;
use crate::motion::{SnipRenderFrame, ToolbarMotionFrame};
pub(crate) use glass::GlassCache;
use glass::{glass_sample_bounds, GlassSource};
pub(crate) use overlays::compute_region_pill_local_rect;
pub(crate) use surface::Surface;
pub(crate) use toolbar::{draw_chevron, draw_toolbar_grip};

use rustpin_core::{CapturedFrame, MonitorInfo, PhysicalPoint, PhysicalRect, Rgba};

use crate::canvas::{
    ArrowStyle, LineStyle, MosaicEffect, ShapeKind, StepFormat, StrokeMode, ToolKind,
};
use crate::color_picker::{PickerColorFormat, PickerFocus, PickerHit};
use crate::floating_ui::{
    draw_toolbar_button_bg, draw_tooltip_card, measure_tooltip, toolbar_icon_color,
};
use crate::session::{
    compute_system_snip_visual_layout, ArrowHit, CaptureSession, ColorFormat, DragMode,
    PolylineHit, PopupLayout, ShapeHit, StylePopover, StyleWidget, SystemSnipAction,
    SystemSnipVisualLayout, ToolbarAction, ToolbarMenu,
};
use crate::size_editor::{SizeEditorHit, SizeField};
use crate::text::TextRun;
use crate::theme::{ToolbarTheme, TOOLBAR_ACTIVE, TOOLBAR_BG, TOOLBAR_BORDER};

use self::color_picker::{collect_color_picker_bounds, draw_color_picker};

use self::overlays::{
    collect_region_frame_bounds, collect_ruler_bounds, collect_size_editor_bounds,
    compute_shortcut_guide_layout, draw_magnifier, draw_pixel_ruler, draw_region_frame,
    draw_shortcut_guide, draw_shortcut_guide_with_layout, draw_size_editor, magnifier_panel_rect,
};
use self::toolbar::{
    collect_active_shape_bounds, collect_arrow_handle_bounds, collect_mosaic_rect_bounds,
    collect_polyline_handle_bounds, collect_style_bar_bounds, collect_toolbar_bounds,
    draw_active_shape_handles, draw_style_bar, draw_toolbar,
};
/// 预计算单块显示器的压暗底图，原始高亮像素直接从 `session.snapshot` 零拷贝读取，
/// 兼顾高刷屏拖拽纯 memcpy 流畅度与较低截屏峰值内存（省去一整份全屏原图副本）。
pub struct MonitorCache {
    veiled_bgra: Vec<u8>,
    src_x0: usize,
    src_y0: usize,
}

impl MonitorCache {
    pub fn build(snapshot: &CapturedFrame, monitor: &MonitorInfo) -> Self {
        let mb = monitor.bounds;
        let w = mb.width as usize;
        let h = mb.height as usize;
        let src_x0 = (mb.x - snapshot.bounds.x).max(0) as usize;
        let src_y0 = (mb.y - snapshot.bounds.y).max(0) as usize;
        let byte_len = w * h * 4;

        let mut veiled_bgra = vec![0u8; byte_len];

        for y in 0..h {
            let Some(src_row) = snapshot.row_bytes((src_y0 + y) as u32) else {
                continue;
            };
            let src_slice = &src_row[src_x0 * 4..(src_x0 + w) * 4];
            let dst_range = y * w * 4..(y + 1) * w * 4;
            for (&[b, g, r, _], d) in src_slice
                .as_chunks::<4>()
                .0
                .iter()
                .zip(veiled_bgra[dst_range].as_chunks_mut::<4>().0.iter_mut())
            {
                *d = [
                    ((b as u32 * 138) >> 8) as u8,
                    ((g as u32 * 138) >> 8) as u8,
                    ((r as u32 * 138) >> 8) as u8,
                    255,
                ];
            }
        }

        Self {
            veiled_bgra,
            src_x0,
            src_y0,
        }
    }
}

/// 增量渲染输出：本帧需要绘制的 GDI 文本列表，以及本帧实际发生像素变化的显示器局部脏区列表。
pub struct RenderOutput {
    pub texts: Vec<TextRun>,
    pub dirty_rects: Vec<PhysicalRect>,
    pub full_redraw: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RenderVisuals {
    pub glass: bool,
    pub motion: Option<ToolbarMotionFrame>,
    pub snip: Option<SnipRenderFrame>,
    pub shutter_alpha: Option<u8>,
    pub snip_bar_external: bool,
}

fn active_motion_of(visuals: RenderVisuals) -> Option<ToolbarMotionFrame> {
    visuals.motion.filter(|m| !m.is_identity())
}

const LAYER_COUNT: usize = 10;
const LAYER_CANVAS: usize = 0;
const LAYER_REGION: usize = 1;
const LAYER_SHAPE_HANDLES: usize = 2;
const LAYER_TOOLBAR: usize = 3;
const LAYER_STYLE_BAR: usize = 4;
const LAYER_RULER: usize = 5;
const LAYER_GUIDE: usize = 6;
const LAYER_MAGNIFIER: usize = 7;
const LAYER_COLOR_PICKER: usize = 8;
const LAYER_SIZE_EDITOR: usize = 9;

#[derive(Debug, Clone, PartialEq, Eq)]
enum LayerKey {
    None,
    Canvas {
        selection_local: PhysicalRect,
        fingerprint: u64,
    },
    Region {
        rect: PhysicalRect,
        with_handles: bool,
        badge_highlighted: bool,
        show_pill: bool,
    },
    ShapeHandles {
        kind: ShapeKind,
        rect: PhysicalRect,
        corner_radius_bits: u32,
        dragging: bool,
        hovering_corner: bool,
    },
    MosaicRectHandles {
        rect: PhysicalRect,
    },
    ArrowHandles {
        start: PhysicalPoint,
        end: PhysicalPoint,
        control: Option<PhysicalPoint>,
        hovering_curve: bool,
    },
    PolylineHandles {
        points: Vec<PhysicalPoint>,
        controls: Vec<Option<PhysicalPoint>>,
        is_draft: bool,
        hovering_curve: Option<usize>,
    },
    SystemSnip {
        rect: PhysicalRect,
        selected: SystemSnipAction,
        hovered: Option<SystemSnipAction>,
        motion: Option<ToolbarMotionFrame>,
        snip: Option<SnipRenderFrame>,
    },
    Toolbar {
        motion: Option<ToolbarMotionFrame>,
        bar_rect: PhysicalRect,
        active_tool: Option<ToolKind>,
        arrow_group_tool: ToolKind,
        text_group_tool: ToolKind,
        toolbar_menu: ToolbarMenu,
        hovered_action: Option<ToolbarAction>,
        can_undo: bool,
        has_qr: bool,
        qr_text: String,
        qr_is_url: bool,
        qr_index: usize,
        qr_total: usize,
        qr_copied: bool,
    },
    StyleBar {
        motion: Option<ToolbarMotionFrame>,
        bar_rect: PhysicalRect,
        tool: ToolKind,
        hovered_style: Option<StyleWidget>,
        popover: StylePopover,
        palette: [Rgba; 6],
        color: Rgba,
        thickness_bits: u32,
        shape_kind: ShapeKind,
        shape_filled: bool,
        shape_corner_radius: u32,
        line_style: LineStyle,
        arrow_style: ArrowStyle,
        text_size: u32,
        text_bold: bool,
        text_italic: bool,
        text_outline: bool,
        watermark_text: String,
        watermark_size: u32,
        watermark_opacity: u8,
        watermark_angle: i32,
        watermark_spacing: u32,
        editing_watermark: bool,
        step_format: StepFormat,
        step_size: u32,
        next_step: u32,
        mosaic_mode: StrokeMode,
        mosaic_effect: MosaicEffect,
        mosaic_strength: u32,
        mosaic_brush_size: u32,
        eraser_mode: StrokeMode,
        eraser_size: u32,
        preset_hover_idx: Option<usize>,
        active_shape_max_r: u32,
    },
    Ruler {
        selection_local: Option<PhysicalRect>,
        cursor_local: Option<PhysicalPoint>,
    },
    Guide {
        panel_rect: PhysicalRect,
        snap_window_only: bool,
    },
    Magnifier {
        panel_rect: PhysicalRect,
        cursor: PhysicalPoint,
        color_format: ColorFormat,
    },
    ColorPicker {
        origin: PhysicalPoint,
        hue_bits: u32,
        sat_bits: u32,
        val_bits: u32,
        alpha: u8,
        format: PickerColorFormat,
        format_menu_open: bool,
        focus: PickerFocus,
        color_text: String,
        alpha_text: String,
        select_all_pending: bool,
        hovered: Option<PickerHit>,
    },
    SizeEditor {
        panel_rect: PhysicalRect,
        w_text: String,
        h_text: String,
        x_text: String,
        y_text: String,
        focus: SizeField,
        sel_anchor: usize,
        caret: usize,
        hovered: Option<SizeEditorHit>,
    },
}

/// 单块显示器的跨帧增量渲染状态：记录上一帧高光区域与各叠加层的外包矩形和内容指纹，
/// 仅恢复与重绘真正变化或被波及的区域，消除高分屏选区拖拽时的全屏拷贝与全屏 BitBlt 掉帧。
pub struct MonitorRenderState {
    initialized: bool,
    prev_highlight: Option<PhysicalRect>,
    prev_keys: [LayerKey; LAYER_COUNT],
    prev_rects: [Vec<PhysicalRect>; LAYER_COUNT],
}

impl Default for MonitorRenderState {
    fn default() -> Self {
        Self {
            initialized: false,
            prev_highlight: None,
            prev_keys: std::array::from_fn(|_| LayerKey::None),
            prev_rects: std::array::from_fn(|_| Vec::new()),
        }
    }
}

/// 工具栏运动簇的局部外包矩形（包含未偏移与偏移后位置，供离屏副本与脏区裁剪共用）。
fn toolbar_motion_union(
    session: &CaptureSession,
    mb: PhysicalRect,
    scale: f32,
    motion: ToolbarMotionFrame,
) -> Option<PhysicalRect> {
    let mon_local = PhysicalRect::new(0, 0, mb.width, mb.height);
    let mut base: Vec<PhysicalRect> = Vec::new();
    if let Some(bar) = session.system_snip_layout() {
        if bar.rect.intersect(&mb).is_some() {
            push_clamped(
                &mut base,
                shadow_bounds(
                    PhysicalRect::new(
                        bar.rect.x - mb.x,
                        bar.rect.y - mb.y,
                        bar.rect.width,
                        bar.rect.height,
                    ),
                    (3.0 * scale).round() as i32,
                ),
                mon_local,
            );
            if let Some((tip_rect, _)) = system_snip_tooltip(session, mb, scale) {
                push_clamped(
                    &mut base,
                    shadow_bounds(tip_rect, (2.5 * scale).round() as i32),
                    mon_local,
                );
            }
        }
    } else if session.selection.is_some() {
        if let Some(layout) = session.toolbar_layout() {
            if layout.bar_rect.intersect(&mb).is_some() {
                collect_toolbar_bounds(session, &layout, mb, scale, mon_local, &mut base);
            }
        }
        if let Some(layout) = session.style_bar_layout() {
            if layout.bar_rect.intersect(&mb).is_some() {
                collect_style_bar_bounds(
                    &layout,
                    session.popup_layout().as_ref(),
                    mb,
                    scale,
                    mon_local,
                    &mut base,
                );
            }
        }
    }
    let mut result: Option<PhysicalRect> = None;
    for r in base {
        for cand in [
            r,
            PhysicalRect::new(r.x + motion.dx, r.y + motion.dy, r.width, r.height),
        ] {
            if let Some(c) = cand.intersect(&mon_local) {
                result = Some(match result {
                    Some(u) => u.union(&c),
                    None => c,
                });
            }
        }
    }
    result
}

/// 统一绘制截图工具栏簇（样式条 + 主工具栏，或 Win+Shift+S 顶栏）。
/// 有运动偏移/透明度时在干净底图的离屏副本上绘制后整体淡入合成，保证全量与增量像素一致。
#[allow(clippy::too_many_arguments)]
fn draw_toolbar_cluster(
    surface: &mut Surface<'_>,
    session: &CaptureSession,
    mb: PhysicalRect,
    scale: f32,
    motion: Option<ToolbarMotionFrame>,
    snip: Option<SnipRenderFrame>,
    snip_bar_external: bool,
    texts: &mut Vec<TextRun>,
) {
    let Some(m) = motion.filter(|m| !m.is_identity()) else {
        if session.selection.is_some() {
            // 先画样式条再画主工具栏，保持原遮挡与文字顺序。
            draw_style_bar(surface, session, mb, scale, texts);
            draw_toolbar(surface, session, mb, scale, texts);
        }
        if !snip_bar_external {
            draw_system_snip_toolbar(surface, session, mb, scale, snip, texts);
        }
        return;
    };
    let Some(region) = toolbar_motion_union(session, mb, scale, m) else {
        return;
    };
    let (w, h) = (surface.width, surface.height);
    let rx = region.x.max(0) as usize;
    let ry = region.y.max(0) as usize;
    let rw = (region.width as usize).min(w.saturating_sub(rx));
    let rh = (region.height as usize).min(h.saturating_sub(ry));
    if rw == 0 || rh == 0 {
        return;
    }
    let mut scratch = vec![0u8; w * h * 4];
    for row in 0..rh {
        let src_off = ((ry + row) * w + rx) * 4;
        scratch[src_off..src_off + rw * 4]
            .copy_from_slice(&surface.bgra[src_off..src_off + rw * 4]);
    }
    {
        let mut ps = Surface {
            width: w,
            height: h,
            bgra: &mut scratch,
            glass: surface.glass,
        };
        let shifted_mb = PhysicalRect::new(mb.x - m.dx, mb.y - m.dy, mb.width, mb.height);
        let mut ptexts = Vec::with_capacity(8);
        if session.system_snip_layout().is_some() {
            draw_system_snip_toolbar(&mut ps, session, shifted_mb, scale, None, &mut ptexts);
        } else if session.selection.is_some() {
            draw_style_bar(&mut ps, session, shifted_mb, scale, &mut ptexts);
            draw_toolbar(&mut ps, session, shifted_mb, scale, &mut ptexts);
        }
        for mut run in ptexts {
            run.color.a = ((u32::from(run.color.a) * u32::from(m.alpha) + 127) / 255) as u8;
            texts.push(run);
        }
    }
    let inv = 255u32 - u32::from(m.alpha);
    let a = u32::from(m.alpha);
    for row in 0..rh {
        let off = ((ry + row) * w + rx) * 4;
        for i in (0..rw * 4).step_by(4) {
            let d = &mut surface.bgra[off + i..off + i + 4];
            let s = &scratch[off + i..off + i + 4];
            d[0] = ((u32::from(s[0]) * a + u32::from(d[0]) * inv + 127) / 255) as u8;
            d[1] = ((u32::from(s[1]) * a + u32::from(d[1]) * inv + 127) / 255) as u8;
            d[2] = ((u32::from(s[2]) * a + u32::from(d[2]) * inv + 127) / 255) as u8;
            d[3] = 255;
        }
    }
}

fn render_shutter_frame(
    session: &CaptureSession,
    monitor: &MonitorInfo,
    dst_bgra: &mut [u8],
    alpha_u8: u8,
) {
    let mb = monitor.bounds;
    let w = mb.width as usize;
    let h = mb.height as usize;
    let snap = &session.snapshot;
    let snap_w = snap.width() as usize;
    for y in 0..h {
        let gy = (mb.y - snap.bounds.y).max(0) as usize + y;
        if gy >= snap.height() as usize {
            break;
        }
        let src_x = ((mb.x - snap.bounds.x).max(0) as usize * 4).min(snap_w * 4);
        let src_row = &snap.bgra[gy * snap_w * 4 + src_x..(gy + 1) * snap_w * 4];
        let dst_row = &mut dst_bgra[y * w * 4..(y + 1) * w * 4];
        let n = src_row.len().min(dst_row.len()) & !3;
        dst_row[..n].copy_from_slice(&src_row[..n]);
    }
    let inv = 255u32 - u32::from(alpha_u8);
    for px in dst_bgra.as_chunks_mut::<4>().0 {
        px[0] = ((u32::from(px[0]) * inv + 127) / 255) as u8;
        px[1] = ((u32::from(px[1]) * inv + 127) / 255) as u8;
        px[2] = ((u32::from(px[2]) * inv + 127) / 255) as u8;
        px[3] = 255;
    }
}

pub fn render_monitor(
    session: &CaptureSession,
    monitor: &MonitorInfo,
    cache: &MonitorCache,
    dst_bgra: &mut [u8],
    visuals: RenderVisuals,
    glass_cache: &GlassCache,
) -> Vec<TextRun> {
    if let Some(sa) = visuals.shutter_alpha {
        render_shutter_frame(session, monitor, dst_bgra, sa);
        return Vec::new();
    }
    let active_motion = active_motion_of(visuals);
    let mb = monitor.bounds;
    let w = mb.width as usize;
    let h = mb.height as usize;
    let scale = monitor.scale_factor().clamp(1.0, 3.0);

    blit_cached_background(session, mb, cache, dst_bgra);

    if let Some(sel) = session.selection {
        // 与增量绘制一致：空标注画布不经过 Direct2D 的像素拷贝。
        if session.canvas.has_renderables() {
            session.render_annotations(dst_bgra, mb, sel);
        }
    }

    let glass_src = visuals.glass.then(|| GlassSource {
        snapshot: &session.snapshot,
        sample_bounds: glass_sample_bounds(&session.snapshot, mb),
        view_origin: rustpin_core::PhysicalPoint::new(mb.x, mb.y),
        cache: glass_cache,
    });
    let mut surface = Surface {
        width: w,
        height: h,
        bgra: dst_bgra,
        glass: glass_src,
    };
    let mut texts = Vec::with_capacity(5);

    if let Some((rect, with_handles)) = session.region_frame() {
        let show_pill = session.size_editor.is_none();
        let badge_highlighted = with_handles && session.hovered_size_badge && show_pill;
        draw_region_frame(
            &mut surface,
            rect,
            mb,
            scale,
            with_handles,
            badge_highlighted,
            show_pill,
            &session.region_label(rect),
            &mut texts,
        );
    }
    if session.selection.is_some() {
        draw_active_shape_handles(&mut surface, session, mb, scale, &mut texts);
    }
    draw_toolbar_cluster(
        &mut surface,
        session,
        mb,
        scale,
        active_motion,
        visuals.snip,
        visuals.snip_bar_external,
        &mut texts,
    );

    if session.show_ruler {
        draw_pixel_ruler(&mut surface, session, mb, scale, &mut texts);
    }

    let magnifier_rect = if session.show_magnifier() && mb.contains(session.cursor) {
        Some(magnifier_panel_rect(session, mb, scale))
    } else {
        None
    };

    if session.show_shortcut_guide() && mb.contains(session.cursor) {
        draw_shortcut_guide(&mut surface, session, mb, scale, magnifier_rect, &mut texts);
    }

    let lower_text_count = texts.len();
    if let Some(panel_rect) = magnifier_rect {
        draw_magnifier(&mut surface, session, mb, panel_rect, scale, &mut texts);
    }

    if let Some(picker) = &session.color_picker {
        draw_color_picker(&mut surface, picker, mb, &mut texts);
    }

    if let Some(editor) = &session.size_editor {
        draw_size_editor(&mut surface, editor, mb, &mut texts);
    }

    let occluders = floating_panel_local_rects(session, mb, magnifier_rect);
    drop_occluded_lower_texts(&mut texts, lower_text_count, &occluders);
    texts
}

fn max_snip_glass_local_rect(static_local: PhysicalRect) -> PhysicalRect {
    let w = (static_local.width as f32 * 1.6).round() as i32;
    let h = (static_local.height as f32 * 2.0).round() as i32;
    let center2 = static_local.x * 2 + static_local.width as i32;
    PhysicalRect::new(
        (center2 - w) / 2,
        static_local.y,
        w.max(1) as u32,
        h.max(1) as u32,
    )
}

fn system_snip_tooltip(
    session: &CaptureSession,
    mb: PhysicalRect,
    scale: f32,
) -> Option<(PhysicalRect, SystemSnipAction)> {
    system_snip_tooltip_visual(session, mb, scale, None)
}

fn system_snip_tooltip_visual(
    session: &CaptureSession,
    mb: PhysicalRect,
    scale: f32,
    visual: Option<&SystemSnipVisualLayout>,
) -> Option<(PhysicalRect, SystemSnipAction)> {
    let bar = session.system_snip_layout()?;
    bar.rect.intersect(&mb)?;
    let idx = bar
        .buttons
        .iter()
        .position(|(_, r)| r.contains(session.cursor))?;
    let action = bar.buttons[idx].0;
    let (label, keys) = action.tooltip_parts();
    let (tip_w, tip_h, _, _) = measure_tooltip(label, keys, scale);
    let gap = ToolbarTheme::for_scale(scale).tooltip_gap;
    if let Some(vis) = visual {
        let vb = vis.buttons[idx].1;
        let tip_x = (vb.x - mb.x + vb.width as i32 / 2 - tip_w / 2)
            .clamp(8, (mb.width as i32 - tip_w - 8).max(8));
        let below_y = vb.bottom() - mb.y + gap;
        let tip_y = if below_y + tip_h <= mb.height as i32 - 4 {
            below_y
        } else {
            (vis.rect.y - mb.y - gap - tip_h).max(4)
        };
        return Some((
            PhysicalRect::new(tip_x, tip_y, tip_w as u32, tip_h as u32),
            action,
        ));
    }
    let button = bar.buttons[idx].1;
    let tip_x = (button.x - mb.x + button.width as i32 / 2 - tip_w / 2)
        .clamp(8, (mb.width as i32 - tip_w - 8).max(8));
    let y = bar.rect.y - mb.y;
    let tip_y = if y - gap - tip_h >= 4 {
        y - gap - tip_h
    } else {
        (bar.rect.bottom() - mb.y + gap).min((mb.height as i32 - tip_h - 4).max(4))
    };
    Some((
        PhysicalRect::new(tip_x, tip_y, tip_w as u32, tip_h as u32),
        action,
    ))
}

fn system_snip_visual_layout(
    bar: &crate::session::SystemSnipLayout,
    theme: &ToolbarTheme,
    snip: Option<SnipRenderFrame>,
) -> (SystemSnipVisualLayout, [f32; 9]) {
    let scales: [f32; 9] = match snip {
        Some(f) => std::array::from_fn(|i| f32::from(f.scales_milli[i]) / 1000.0),
        None => [1.0; 9],
    };
    let dy = snip.map(|f| f.bar_dy).unwrap_or(0);
    (
        compute_system_snip_visual_layout(bar, theme, &scales, dy),
        scales,
    )
}

fn draw_system_snip_toolbar(
    surface: &mut Surface<'_>,
    session: &CaptureSession,
    mb: PhysicalRect,
    scale: f32,
    snip: Option<SnipRenderFrame>,
    texts: &mut Vec<TextRun>,
) {
    let Some(bar) = session
        .system_snip_layout()
        .filter(|bar| bar.rect.intersect(&mb).is_some())
    else {
        return;
    };
    let theme = ToolbarTheme::for_scale(scale);
    let local = |rect: PhysicalRect| {
        PhysicalRect::new(rect.x - mb.x, rect.y - mb.y, rect.width, rect.height)
    };
    let (vis, scales) = system_snip_visual_layout(&bar, &theme, snip);
    let static_local = local(bar.rect);
    let max_local = max_snip_glass_local_rect(static_local);
    let rect = local(vis.rect);
    surface.draw_soft_shadow(rect, theme.bar_radius, (3.0 * scale).round() as i32);
    surface.fill_panel_bg_cropped(rect, max_local, theme.bar_radius, 12.0 * scale, TOOLBAR_BG);
    surface.stroke_rounded_rect(rect, theme.bar_radius, theme.border_width, TOOLBAR_BORDER);
    draw_toolbar_grip(
        surface,
        rect.x as f32 + 12.0 * scale,
        rect.y as f32 + rect.height as f32 * 0.5,
        scale,
    );

    let sel_local = match snip {
        Some(f) => local(f.sel_rect),
        None => local(
            bar.buttons
                .iter()
                .find(|(a, _)| *a == bar.selected)
                .map(|(_, r)| *r)
                .unwrap_or(bar.buttons[0].1),
        ),
    };
    surface.fill_rounded_rect(sel_local, theme.btn_radius, TOOLBAR_ACTIVE);

    let hovered = bar.action_at(session.cursor);
    for (i, (action, btn_rect)) in vis.buttons.into_iter().enumerate() {
        let b_local = local(btn_rect);
        draw_toolbar_button_bg(
            surface,
            b_local,
            false,
            hovered == Some(action),
            false,
            theme,
        );
        let alpha = snip.map(|f| f.alpha[i]).unwrap_or(255);
        if alpha == 0 {
            continue;
        }
        let mut color = toolbar_icon_color(action == bar.selected, false);
        color.a = ((u32::from(color.a) * u32::from(alpha) + 127) / 255) as u8;
        let box_px = 20.0 * theme.icon_scale * scales[i];
        draw_toolbar_icon_sized(
            surface,
            action.icon_action(),
            b_local.x as f32 + b_local.width as f32 * 0.5,
            b_local.y as f32 + b_local.height as f32 * 0.5,
            box_px,
            color,
        );
    }
    if let Some((tip_rect, action)) = system_snip_tooltip_visual(session, mb, scale, Some(&vis)) {
        let (label, keys) = action.tooltip_parts();
        if snip.is_some() {
            // Q 弹动画期间气泡位置逐帧移动，使用原白底避免按新矩形重算模糊。
            let saved_glass = surface.glass.take();
            draw_tooltip_card(surface, tip_rect, label, keys, scale, true, texts);
            surface.glass = saved_glass;
        } else {
            draw_tooltip_card(surface, tip_rect, label, keys, scale, true, texts);
        }
    }
}

/// 增量脏区渲染入口：首帧执行全屏绘制并建立图层状态，后续帧仅更新高光差集与发生变更/被波及的叠加层，
/// 返回本帧需要绘制的 GDI 文本及局部 `BitBlt` 脏区列表，像素输出与全量渲染完全一致。
pub fn render_monitor_incremental(
    session: &CaptureSession,
    monitor: &MonitorInfo,
    cache: &MonitorCache,
    dst_bgra: &mut [u8],
    state: &mut MonitorRenderState,
    visuals: RenderVisuals,
    glass_cache: &GlassCache,
) -> RenderOutput {
    if let Some(sa) = visuals.shutter_alpha {
        render_shutter_frame(session, monitor, dst_bgra, sa);
        state.initialized = false;
        return RenderOutput {
            texts: Vec::new(),
            dirty_rects: vec![PhysicalRect::new(
                0,
                0,
                monitor.bounds.width,
                monitor.bounds.height,
            )],
            full_redraw: true,
        };
    }
    let active_motion = active_motion_of(visuals);
    let mb = monitor.bounds;
    let w = mb.width as usize;
    let h = mb.height as usize;
    let mon_local = PhysicalRect::new(0, 0, mb.width, mb.height);
    let scale = monitor.scale_factor().clamp(1.0, 3.0);

    let curr_highlight = session
        .active_highlight()
        .and_then(|s| s.intersect(&mb))
        .map(|s| PhysicalRect::new(s.x - mb.x, s.y - mb.y, s.width, s.height));

    let magnifier_rect = if session.show_magnifier() && mb.contains(session.cursor) {
        Some(magnifier_panel_rect(session, mb, scale))
    } else {
        None
    };

    let guide_layout = if session.show_shortcut_guide() && mb.contains(session.cursor) {
        compute_shortcut_guide_layout(session, mb, scale, magnifier_rect)
    } else {
        None
    };

    let mut curr_keys: [LayerKey; LAYER_COUNT] = std::array::from_fn(|_| LayerKey::None);
    let mut curr_rects: [Vec<PhysicalRect>; LAYER_COUNT] = std::array::from_fn(|_| Vec::new());

    // 0: 标注画布层
    if let Some(sel) = session.selection {
        if session.canvas.has_renderables() {
            if let Some(inter) = sel.intersect(&mb) {
                let sel_local =
                    PhysicalRect::new(inter.x - mb.x, inter.y - mb.y, inter.width, inter.height);
                curr_keys[LAYER_CANVAS] = LayerKey::Canvas {
                    selection_local: sel_local,
                    fingerprint: session.canvas.render_fingerprint(),
                };
                curr_rects[LAYER_CANVAS].push(sel_local);
            }
        }
    }

    // 1: 选区/吸附边框、8 点手柄与尺寸胶囊层
    let region_target = session.region_frame();
    if let Some((rect, with_handles)) = region_target {
        let show_pill = session.size_editor.is_none();
        let badge_highlighted = with_handles && session.hovered_size_badge && show_pill;
        curr_keys[LAYER_REGION] = LayerKey::Region {
            rect,
            with_handles,
            badge_highlighted,
            show_pill,
        };
        collect_region_frame_bounds(
            rect,
            mb,
            scale,
            with_handles,
            show_pill,
            &session.region_label(rect),
            mon_local,
            &mut curr_rects[LAYER_REGION],
        );
    }

    // 2: 活动图形缩放与圆角控点层 / 折线顶点控点层
    if session.selection.is_some() {
        if let Some((kind, rect, corner_radius)) = session.canvas.active_shape() {
            if rect.intersect(&mb).is_some() {
                let dragging = session.drag == DragMode::AdjustingCornerRadius;
                let hovering_corner = kind == ShapeKind::Rect
                    && (dragging
                        || session.hit_active_shape(session.cursor)
                            == Some(ShapeHit::CornerRadius));
                curr_keys[LAYER_SHAPE_HANDLES] = LayerKey::ShapeHandles {
                    kind,
                    rect,
                    corner_radius_bits: corner_radius.to_bits(),
                    dragging,
                    hovering_corner,
                };
                collect_active_shape_bounds(
                    session,
                    kind,
                    rect,
                    corner_radius,
                    mb,
                    scale,
                    mon_local,
                    &mut curr_rects[LAYER_SHAPE_HANDLES],
                );
            }
        } else if let Some(mrect) = session.canvas.active_mosaic_rect() {
            if mrect.intersect(&mb).is_some() {
                curr_keys[LAYER_SHAPE_HANDLES] = LayerKey::MosaicRectHandles { rect: mrect };
                collect_mosaic_rect_bounds(
                    mrect,
                    mb,
                    scale,
                    mon_local,
                    &mut curr_rects[LAYER_SHAPE_HANDLES],
                );
            }
        } else if let Some((start, end, control)) = session.canvas.active_arrow() {
            let hovering_curve = session.drag == DragMode::BendingArrow
                || session.hit_active_arrow(session.cursor) == Some(ArrowHit::CurveControl);
            curr_keys[LAYER_SHAPE_HANDLES] = LayerKey::ArrowHandles {
                start,
                end,
                control,
                hovering_curve,
            };
            collect_arrow_handle_bounds(
                start,
                end,
                control,
                mb,
                scale,
                mon_local,
                &mut curr_rects[LAYER_SHAPE_HANDLES],
            );
        } else if let Some(pd) = &session.canvas.polyline_draft {
            curr_keys[LAYER_SHAPE_HANDLES] = LayerKey::PolylineHandles {
                points: pd.points.clone(),
                controls: Vec::new(),
                is_draft: true,
                hovering_curve: None,
            };
            collect_polyline_handle_bounds(
                &pd.points,
                &[],
                true,
                mb,
                scale,
                mon_local,
                &mut curr_rects[LAYER_SHAPE_HANDLES],
            );
        } else if let Some((pts, ctrls)) = session.canvas.active_polyline_with_controls() {
            let hovering_curve = match session.drag {
                DragMode::BendingPolylineSegment { seg_index } => Some(seg_index),
                _ => match session.hit_active_polyline(session.cursor) {
                    Some(PolylineHit::CurveControl(idx)) => Some(idx),
                    _ => None,
                },
            };
            curr_keys[LAYER_SHAPE_HANDLES] = LayerKey::PolylineHandles {
                points: pts.to_vec(),
                controls: ctrls.to_vec(),
                is_draft: false,
                hovering_curve,
            };
            collect_polyline_handle_bounds(
                pts,
                ctrls,
                false,
                mb,
                scale,
                mon_local,
                &mut curr_rects[LAYER_SHAPE_HANDLES],
            );
        }
    }

    // 3: 主工具栏 + 悬浮气泡 / 下拉切换菜单层
    if let Some(bar) = session
        .system_snip_layout()
        .filter(|bar| !visuals.snip_bar_external && bar.rect.intersect(&mb).is_some())
    {
        curr_keys[LAYER_TOOLBAR] = LayerKey::SystemSnip {
            motion: active_motion,
            snip: visuals.snip,
            rect: bar.rect,
            selected: bar.selected,
            hovered: bar.action_at(session.cursor),
        };
        let theme = ToolbarTheme::for_scale(scale);
        let (vis, _) = system_snip_visual_layout(&bar, &theme, visuals.snip);
        let vis_local = PhysicalRect::new(
            vis.rect.x - mb.x,
            vis.rect.y - mb.y,
            vis.rect.width,
            vis.rect.height,
        );
        let pad_vis = PhysicalRect::new(
            vis_local.x - 16,
            vis_local.y - 16,
            vis_local.width + 32,
            vis_local.height + 32,
        );
        push_clamped(&mut curr_rects[LAYER_TOOLBAR], pad_vis, mon_local);
        if let Some((tip_rect, _)) = system_snip_tooltip_visual(session, mb, scale, Some(&vis)) {
            push_clamped(
                &mut curr_rects[LAYER_TOOLBAR],
                PhysicalRect::new(
                    tip_rect.x - 16,
                    tip_rect.y - 16,
                    tip_rect.width + 32,
                    tip_rect.height + 32,
                ),
                mon_local,
            );
        }
    } else if session.selection.is_some() {
        if let Some(layout) = session.toolbar_layout() {
            if layout.bar_rect.intersect(&mb).is_some() {
                let (qr_text, qr_is_url, qr_index, qr_total, qr_copied) =
                    if session.toolbar_menu == ToolbarMenu::Qr {
                        session
                            .current_qr()
                            .map(|qr| {
                                (
                                    qr.text.clone(),
                                    qr.is_url,
                                    session.qr_index,
                                    session.qr_results.len(),
                                    session.qr_copied,
                                )
                            })
                            .unwrap_or_default()
                    } else {
                        Default::default()
                    };
                curr_keys[LAYER_TOOLBAR] = LayerKey::Toolbar {
                    motion: active_motion,
                    bar_rect: layout.bar_rect,
                    active_tool: session.canvas.active_tool,
                    arrow_group_tool: session.arrow_group_tool,
                    text_group_tool: session.text_group_tool,
                    toolbar_menu: session.toolbar_menu,
                    hovered_action: session.hovered_action,
                    can_undo: session.canvas.can_undo(),
                    has_qr: layout.qr_button.is_some(),
                    qr_text,
                    qr_is_url,
                    qr_index,
                    qr_total,
                    qr_copied,
                };
                collect_toolbar_bounds(
                    session,
                    &layout,
                    mb,
                    scale,
                    mon_local,
                    &mut curr_rects[LAYER_TOOLBAR],
                );
            }
        }
    }

    // 4: 二级样式条 + 样式弹层
    if session.selection.is_some() {
        if let Some(tool) = session.canvas.active_tool {
            if let Some(layout) = session.style_bar_layout() {
                if layout.bar_rect.intersect(&mb).is_some() {
                    let pop = session.popup_layout();
                    let preset_hover_idx = match &pop {
                        Some(PopupLayout::Slider { presets, .. }) => presets
                            .iter()
                            .position(|&(_, _, pr)| pr.contains(session.cursor)),
                        _ => None,
                    };
                    let active_shape_max_r = session
                        .canvas
                        .active_shape()
                        .filter(|(k, _, _)| *k == ShapeKind::Rect)
                        .map(|(_, r, _)| (r.width.min(r.height) / 2).clamp(1, 200))
                        .unwrap_or(100);
                    let c = &session.canvas;
                    curr_keys[LAYER_STYLE_BAR] = LayerKey::StyleBar {
                        motion: active_motion,
                        bar_rect: layout.bar_rect,
                        tool,
                        hovered_style: session.hovered_style,
                        popover: session.style_popover,
                        palette: c.palette,
                        color: c.active_display_color(),
                        thickness_bits: c.thickness.to_bits(),
                        shape_kind: c.shape_kind,
                        shape_filled: c.shape_filled,
                        shape_corner_radius: c.shape_corner_radius,
                        line_style: c.line_style,
                        arrow_style: c.arrow_style,
                        text_size: c.text_size,
                        text_bold: c.text_bold,
                        text_italic: c.text_italic,
                        text_outline: c.text_outline,
                        watermark_text: c.watermark_text.clone(),
                        watermark_size: c.watermark_size,
                        watermark_opacity: c.watermark_opacity,
                        watermark_angle: c.watermark_angle,
                        watermark_spacing: c.watermark_spacing,
                        editing_watermark: c.editing_watermark,
                        step_format: c.step_format,
                        step_size: c.step_size,
                        next_step: c.next_step,
                        mosaic_mode: c.mosaic_mode,
                        mosaic_effect: c.mosaic_effect,
                        mosaic_strength: c.mosaic_strength,
                        mosaic_brush_size: c.mosaic_brush_size,
                        eraser_mode: c.eraser_mode,
                        eraser_size: c.eraser_size,
                        preset_hover_idx,
                        active_shape_max_r,
                    };
                    collect_style_bar_bounds(
                        &layout,
                        pop.as_ref(),
                        mb,
                        scale,
                        mon_local,
                        &mut curr_rects[LAYER_STYLE_BAR],
                    );
                }
            }
        }
    }

    // 5: 像素标尺层
    if session.show_ruler {
        if let Some(sel) = session.selection.and_then(|s| s.intersect(&mb)) {
            let sel_local = PhysicalRect::new(sel.x - mb.x, sel.y - mb.y, sel.width, sel.height);
            curr_keys[LAYER_RULER] = LayerKey::Ruler {
                selection_local: Some(sel_local),
                cursor_local: None,
            };
            collect_ruler_bounds(
                Some(sel_local),
                None,
                mb,
                scale,
                mon_local,
                &mut curr_rects[LAYER_RULER],
            );
        } else if mb.contains(session.cursor) {
            let cur_local = PhysicalPoint::new(session.cursor.x - mb.x, session.cursor.y - mb.y);
            curr_keys[LAYER_RULER] = LayerKey::Ruler {
                selection_local: None,
                cursor_local: Some(cur_local),
            };
            collect_ruler_bounds(
                None,
                Some(cur_local),
                mb,
                scale,
                mon_local,
                &mut curr_rects[LAYER_RULER],
            );
        }
    }

    // 6: 全局快捷键提示卡层
    if let Some(gl) = &guide_layout {
        curr_keys[LAYER_GUIDE] = LayerKey::Guide {
            panel_rect: gl.panel_rect,
            snap_window_only: session.snap_window_only,
        };
        if let Some(r) =
            shadow_bounds(gl.panel_rect, (4.0 * scale).round() as i32).intersect(&mon_local)
        {
            curr_rects[LAYER_GUIDE].push(r);
        }
    }

    // 7: 像素放大镜层
    if let Some(panel_rect) = magnifier_rect {
        curr_keys[LAYER_MAGNIFIER] = LayerKey::Magnifier {
            panel_rect,
            cursor: session.cursor,
            color_format: session.color_format,
        };
        if let Some(r) =
            shadow_bounds(panel_rect, (4.0 * scale).round() as i32).intersect(&mon_local)
        {
            curr_rects[LAYER_MAGNIFIER].push(r);
        }
    }

    // 8: 标注调色板浮窗层
    if let Some(picker) = &session.color_picker {
        if !picker.eyedropper_active && picker.layout().panel_rect.intersect(&mb).is_some() {
            curr_keys[LAYER_COLOR_PICKER] = LayerKey::ColorPicker {
                origin: picker.origin,
                hue_bits: picker.hue.to_bits(),
                sat_bits: picker.sat.to_bits(),
                val_bits: picker.val.to_bits(),
                alpha: picker.alpha,
                format: picker.format,
                format_menu_open: picker.format_menu_open,
                focus: picker.focus,
                color_text: picker.color_text.clone(),
                alpha_text: picker.alpha_text.clone(),
                select_all_pending: picker.select_all_pending,
                hovered: picker.hovered,
            };
            collect_color_picker_bounds(picker, mb, mon_local, &mut curr_rects[LAYER_COLOR_PICKER]);
        }
    }

    // 9: 选区尺寸与坐标内联编辑条
    if let Some(editor) = &session.size_editor {
        let panel_rect = editor.layout().panel_rect;
        if panel_rect.intersect(&mb).is_some() {
            curr_keys[LAYER_SIZE_EDITOR] = LayerKey::SizeEditor {
                panel_rect,
                w_text: editor.w_text.clone(),
                h_text: editor.h_text.clone(),
                x_text: editor.x_text.clone(),
                y_text: editor.y_text.clone(),
                focus: editor.focus,
                sel_anchor: editor.sel_anchor,
                caret: editor.caret,
                hovered: editor.hovered,
            };
            collect_size_editor_bounds(editor, mb, mon_local, &mut curr_rects[LAYER_SIZE_EDITOR]);
        }
    }

    if let Some(m) = active_motion {
        if let Some(u) = toolbar_motion_union(session, mb, scale, m) {
            push_clamped(&mut curr_rects[LAYER_TOOLBAR], u, mon_local);
        }
    }

    // 首帧未初始化时执行一次全屏渲染并保存状态。
    if !state.initialized {
        let texts = render_monitor(session, monitor, cache, dst_bgra, visuals, glass_cache);
        state.initialized = true;
        state.prev_highlight = curr_highlight;
        state.prev_keys = curr_keys;
        state.prev_rects = curr_rects;
        return RenderOutput {
            texts,
            dirty_rects: vec![mon_local],
            full_redraw: true,
        };
    }

    // Step A: 计算底图高光区域差集（旧高光\新高光 恢复暗底，新高光\旧高光 恢复原图）。
    let mut dirty: Vec<PhysicalRect> = Vec::with_capacity(24);
    let mut to_veil = [PhysicalRect::default(); 4];
    let mut to_veil_len = 0usize;
    let mut to_raw = [PhysicalRect::default(); 4];
    let mut to_raw_len = 0usize;

    if state.prev_highlight != curr_highlight {
        match (state.prev_highlight, curr_highlight) {
            (Some(prev), Some(curr)) => {
                to_veil_len = rect_subtract_stack(prev, curr, &mut to_veil);
                to_raw_len = rect_subtract_stack(curr, prev, &mut to_raw);
            }
            (Some(prev), None) => {
                to_veil[0] = prev;
                to_veil_len = 1;
            }
            (None, Some(curr)) => {
                to_raw[0] = curr;
                to_raw_len = 1;
            }
            (None, None) => {}
        }
        for &r in &to_veil[..to_veil_len] {
            dirty.push(r);
        }
        for &r in &to_raw[..to_raw_len] {
            dirty.push(r);
        }
    }

    // Step B: 标记内容发生变化的图层，并通过不动点传播所有与脏区相交的未变图层，保证严格画家顺序。
    let mut redraw = [false; LAYER_COUNT];
    for i in 0..LAYER_COUNT {
        if curr_keys[i] != state.prev_keys[i] {
            redraw[i] = true;
            dirty.extend_from_slice(&state.prev_rects[i]);
            dirty.extend_from_slice(&curr_rects[i]);
        }
    }

    loop {
        let mut expanded = false;
        for i in 0..LAYER_COUNT {
            if redraw[i] || state.prev_rects[i].is_empty() {
                continue;
            }
            if rects_any_intersect(&state.prev_rects[i], &dirty) {
                redraw[i] = true;
                dirty.extend_from_slice(&state.prev_rects[i]);
                dirty.extend_from_slice(&curr_rects[i]);
                expanded = true;
            }
        }
        if !expanded {
            break;
        }
    }

    if dirty.is_empty() {
        return RenderOutput {
            texts: Vec::new(),
            dirty_rects: Vec::new(),
            full_redraw: false,
        };
    }

    // Step C: 先同步底图高光差集，再把所有待重绘图层的旧区域恢复为本帧干净底图。
    for &r in &to_veil[..to_veil_len] {
        copy_rect_from_slice(dst_bgra, &cache.veiled_bgra, w, r);
    }
    for &r in &to_raw[..to_raw_len] {
        copy_rect_from_snapshot(dst_bgra, &session.snapshot, cache, w, r);
    }
    for i in 0..LAYER_COUNT {
        if redraw[i] {
            for &r in &state.prev_rects[i] {
                restore_base_rect(dst_bgra, &session.snapshot, cache, w, curr_highlight, r);
            }
        }
    }

    // Step D: 按严格画家顺序 0..LAYER_COUNT 仅重绘标记为 redraw 的图层。
    let mut texts = Vec::with_capacity(8);

    if redraw[LAYER_CANVAS] {
        if let Some(sel) = session.selection {
            if session.canvas.has_renderables() {
                session.render_annotations(dst_bgra, mb, sel);
            }
        }
    }

    let glass_src = visuals.glass.then(|| GlassSource {
        snapshot: &session.snapshot,
        sample_bounds: glass_sample_bounds(&session.snapshot, mb),
        view_origin: rustpin_core::PhysicalPoint::new(mb.x, mb.y),
        cache: glass_cache,
    });
    let mut surface = Surface {
        width: w,
        height: h,
        bgra: dst_bgra,
        glass: glass_src,
    };

    if redraw[LAYER_REGION] {
        if let Some((rect, with_handles)) = region_target {
            let show_pill = session.size_editor.is_none();
            let badge_highlighted = with_handles && session.hovered_size_badge && show_pill;
            draw_region_frame(
                &mut surface,
                rect,
                mb,
                scale,
                with_handles,
                badge_highlighted,
                show_pill,
                &session.region_label(rect),
                &mut texts,
            );
        }
    }
    if redraw[LAYER_SHAPE_HANDLES] && session.selection.is_some() {
        draw_active_shape_handles(&mut surface, session, mb, scale, &mut texts);
    }
    if active_motion.is_some() {
        if redraw[LAYER_STYLE_BAR] || redraw[LAYER_TOOLBAR] {
            if let Some(m) = active_motion {
                if let Some(u) = toolbar_motion_union(session, mb, scale, m) {
                    push_clamped(&mut dirty, u, mon_local);
                }
            }
            draw_toolbar_cluster(
                &mut surface,
                session,
                mb,
                scale,
                active_motion,
                visuals.snip,
                visuals.snip_bar_external,
                &mut texts,
            );
        }
    } else {
        if redraw[LAYER_STYLE_BAR] && session.selection.is_some() {
            draw_style_bar(&mut surface, session, mb, scale, &mut texts);
        }
        if redraw[LAYER_TOOLBAR] {
            if session.selection.is_some() {
                draw_toolbar(&mut surface, session, mb, scale, &mut texts);
            }
            if !visuals.snip_bar_external {
                draw_system_snip_toolbar(
                    &mut surface,
                    session,
                    mb,
                    scale,
                    visuals.snip,
                    &mut texts,
                );
            }
        }
    }
    if redraw[LAYER_RULER] && session.show_ruler {
        draw_pixel_ruler(&mut surface, session, mb, scale, &mut texts);
    }
    if redraw[LAYER_GUIDE] {
        if let Some(gl) = &guide_layout {
            draw_shortcut_guide_with_layout(&mut surface, gl, scale, &mut texts);
        }
    }
    let lower_text_count = texts.len();
    if redraw[LAYER_MAGNIFIER] {
        if let Some(panel_rect) = magnifier_rect {
            draw_magnifier(&mut surface, session, mb, panel_rect, scale, &mut texts);
        }
    }
    if redraw[LAYER_COLOR_PICKER] {
        if let Some(picker) = &session.color_picker {
            draw_color_picker(&mut surface, picker, mb, &mut texts);
        }
    }
    if redraw[LAYER_SIZE_EDITOR] {
        if let Some(editor) = &session.size_editor {
            draw_size_editor(&mut surface, editor, mb, &mut texts);
        }
    }
    let occluders = floating_panel_local_rects(session, mb, magnifier_rect);
    drop_occluded_lower_texts(&mut texts, lower_text_count, &occluders);

    state.prev_highlight = curr_highlight;
    state.prev_keys = curr_keys;
    state.prev_rects = curr_rects;

    let dirty_rects = coalesce_dirty_rects(dirty, mon_local);
    let full_redraw = dirty_rects.len() == 1 && dirty_rects[0] == mon_local;

    RenderOutput {
        texts,
        dirty_rects,
        full_redraw,
    }
}

#[inline]
fn shadow_bounds(r: PhysicalRect, offset_y: i32) -> PhysicalRect {
    let left = r.x - 8;
    let top = (r.y + offset_y - 4).min(r.y - 2);
    let right = r.right() + 8;
    let bottom = (r.bottom() + offset_y + 10).max(r.bottom() + 2);
    PhysicalRect::new(
        left,
        top,
        (right - left).max(0) as u32,
        (bottom - top).max(0) as u32,
    )
}

#[inline]
fn push_clamped(out: &mut Vec<PhysicalRect>, r: PhysicalRect, bounds: PhysicalRect) {
    if let Some(inter) = r.intersect(&bounds) {
        if inter.width > 0 && inter.height > 0 {
            out.push(inter);
        }
    }
}

/// 收集当前显示器局部坐标系下的高层浮窗遮挡区域（放大镜、调色板面板、尺寸编辑面板）。
fn floating_panel_local_rects(
    session: &CaptureSession,
    mb: PhysicalRect,
    magnifier_local: Option<PhysicalRect>,
) -> Vec<PhysicalRect> {
    let mut out = Vec::with_capacity(3);
    if let Some(r) = magnifier_local {
        out.push(r);
    }
    if let Some(picker) = session
        .color_picker
        .as_ref()
        .filter(|p| !p.eyedropper_active)
    {
        let pr = picker.layout().panel_rect;
        if pr.intersect(&mb).is_some() {
            out.push(PhysicalRect::new(
                pr.x - mb.x,
                pr.y - mb.y,
                pr.width,
                pr.height,
            ));
        }
    }
    if let Some(editor) = session.size_editor.as_ref() {
        let pr = editor.layout().panel_rect;
        if pr.intersect(&mb).is_some() {
            out.push(PhysicalRect::new(
                pr.x - mb.x,
                pr.y - mb.y,
                pr.width,
                pr.height,
            ));
        }
    }
    out
}

/// 只过滤前 `lower_count` 条低层文字中与高层浮窗矩形相交的项，高层浮窗自身的文字保持原样追加在后面。
fn drop_occluded_lower_texts(
    texts: &mut Vec<TextRun>,
    lower_count: usize,
    occluders: &[PhysicalRect],
) {
    if lower_count == 0 || occluders.is_empty() || lower_count > texts.len() {
        return;
    }
    let tail = texts.split_off(lower_count);
    texts.retain(|run| {
        let r = PhysicalRect::new(
            run.x,
            run.y,
            run.width.max(0) as u32,
            run.height.max(0) as u32,
        );
        !occluders.iter().any(|o| o.intersect(&r).is_some())
    });
    texts.extend(tail);
}

#[inline]
fn copy_rect_from_slice(dst: &mut [u8], src: &[u8], width_px: usize, r: PhysicalRect) {
    if r.width == 0 || r.height == 0 {
        return;
    }
    let stride = width_px * 4;
    let x0 = r.x as usize * 4;
    let x1 = r.right() as usize * 4;
    for y in r.y as usize..r.bottom() as usize {
        let off = y * stride;
        dst[off + x0..off + x1].copy_from_slice(&src[off + x0..off + x1]);
    }
}

/// 计算矩形差集 `a \ b`，最多产生 4 个互不重叠的子矩形（零堆分配）。
fn rect_subtract_stack(a: PhysicalRect, b: PhysicalRect, out: &mut [PhysicalRect; 4]) -> usize {
    let Some(inter) = a.intersect(&b) else {
        if a.width > 0 && a.height > 0 {
            out[0] = a;
            return 1;
        }
        return 0;
    };
    let mut n = 0;
    if inter.y > a.y {
        out[n] = PhysicalRect::new(a.x, a.y, a.width, (inter.y - a.y) as u32);
        n += 1;
    }
    if a.bottom() > inter.bottom() {
        out[n] = PhysicalRect::new(
            a.x,
            inter.bottom(),
            a.width,
            (a.bottom() - inter.bottom()) as u32,
        );
        n += 1;
    }
    if inter.x > a.x {
        out[n] = PhysicalRect::new(a.x, inter.y, (inter.x - a.x) as u32, inter.height);
        n += 1;
    }
    if a.right() > inter.right() {
        out[n] = PhysicalRect::new(
            inter.right(),
            inter.y,
            (a.right() - inter.right()) as u32,
            inter.height,
        );
        n += 1;
    }
    n
}

#[inline]
fn copy_rect_from_snapshot(
    dst: &mut [u8],
    snapshot: &CapturedFrame,
    cache: &MonitorCache,
    dst_width_px: usize,
    r: PhysicalRect,
) {
    if r.width == 0 || r.height == 0 {
        return;
    }
    let dst_stride = dst_width_px * 4;
    let src_stride = snapshot.width() as usize * 4;
    let dst_x0 = r.x as usize * 4;
    let src_x0 = (cache.src_x0 + r.x as usize) * 4;
    let row_bytes = r.width as usize * 4;
    for y in r.y as usize..r.bottom() as usize {
        let dst_off = y * dst_stride + dst_x0;
        let src_off = (cache.src_y0 + y) * src_stride + src_x0;
        dst[dst_off..dst_off + row_bytes]
            .copy_from_slice(&snapshot.bgra[src_off..src_off + row_bytes]);
    }
}

fn restore_base_rect(
    dst: &mut [u8],
    snapshot: &CapturedFrame,
    cache: &MonitorCache,
    width_px: usize,
    curr_highlight: Option<PhysicalRect>,
    r: PhysicalRect,
) {
    if let Some(hl) = curr_highlight {
        if let Some(inter) = r.intersect(&hl) {
            copy_rect_from_snapshot(dst, snapshot, cache, width_px, inter);
        }
        let mut strips = [PhysicalRect::default(); 4];
        let n = rect_subtract_stack(r, hl, &mut strips);
        for &s in &strips[..n] {
            copy_rect_from_slice(dst, &cache.veiled_bgra, width_px, s);
        }
    } else {
        copy_rect_from_slice(dst, &cache.veiled_bgra, width_px, r);
    }
}

#[inline]
fn rects_any_intersect(a: &[PhysicalRect], b: &[PhysicalRect]) -> bool {
    for ra in a {
        for rb in b {
            if ra.intersect(rb).is_some() {
                return true;
            }
        }
    }
    false
}

#[inline]
fn rect_union(a: PhysicalRect, b: PhysicalRect) -> PhysicalRect {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = a.right().max(b.right());
    let y1 = a.bottom().max(b.bottom());
    PhysicalRect::new(x0, y0, (x1 - x0) as u32, (y1 - y0) as u32)
}

/// 合并重叠或紧邻的局部脏区，减少 `BitBlt` 调用次数，同时避免将远距离小块错误合并为全屏大块。
fn coalesce_dirty_rects(raw: Vec<PhysicalRect>, bounds: PhysicalRect) -> Vec<PhysicalRect> {
    let mut list: Vec<PhysicalRect> = Vec::with_capacity(raw.len());
    for r in raw {
        if let Some(clamped) = r.intersect(&bounds) {
            if clamped.width > 0 && clamped.height > 0 {
                list.push(clamped);
            }
        }
    }
    if list.len() <= 1 {
        return list;
    }

    // 贪心合并：仅当两个矩形重叠，或合并后新增浪费面积很小（<= 8192 px）时合并。
    let mut changed = true;
    while changed && list.len() > 1 {
        changed = false;
        'outer: for i in 0..list.len() {
            for j in (i + 1)..list.len() {
                let a = list[i];
                let b = list[j];
                let u = rect_union(a, b);
                let ua = u.width as u64 * u.height as u64;
                let sa = a.width as u64 * a.height as u64 + b.width as u64 * b.height as u64;
                if a.intersect(&b).is_some() || ua <= sa + 8192 {
                    list[i] = u;
                    list.swap_remove(j);
                    changed = true;
                    break 'outer;
                }
            }
        }
    }

    let total_area: u64 = list.iter().map(|r| r.width as u64 * r.height as u64).sum();
    let full_area = bounds.width as u64 * bounds.height as u64;
    if total_area * 100 >= full_area * 65 {
        return vec![bounds];
    }
    list
}

fn blit_cached_background(
    session: &CaptureSession,
    mb: PhysicalRect,
    cache: &MonitorCache,
    dst_bgra: &mut [u8],
) {
    dst_bgra.copy_from_slice(&cache.veiled_bgra);

    let Some(sel) = session.active_highlight().and_then(|s| s.intersect(&mb)) else {
        return;
    };

    let local = PhysicalRect::new(sel.x - mb.x, sel.y - mb.y, sel.width, sel.height);
    copy_rect_from_snapshot(dst_bgra, &session.snapshot, cache, mb.width as usize, local);
}

/// 顶栏独立 layered 窗口合成缓存：阴影 LUT 与 9 个气泡精灵只算一次，稳态每帧零 DirectWrite。
type TipSprite = (i32, i32, i32, Vec<u8>);

pub(crate) struct SnipBarCache {
    shadow_lut: Vec<u8>,
    shadow_lut_scale: u32,
    tips: Vec<Option<TipSprite>>,
}

impl Default for SnipBarCache {
    fn default() -> Self {
        Self {
            shadow_lut: Vec::new(),
            shadow_lut_scale: 0,
            tips: vec![None; 9],
        }
    }
}

#[inline]
fn bar_sdf(px: f32, py: f32, r: PhysicalRect, rad: f32) -> f32 {
    let cx = r.x as f32 + r.width as f32 * 0.5;
    let cy = r.y as f32 + r.height as f32 * 0.5;
    let dx = (px - cx).abs() - (r.width as f32 * 0.5 - rad);
    let dy = (py - cy).abs() - (r.height as f32 * 0.5 - rad);
    let dxp = dx.max(0.0);
    let dyp = dy.max(0.0);
    (dxp * dxp + dyp * dyp).sqrt() + dx.max(dy).min(0.0) - rad
}

const SNIP_TIP_ACTIONS: [SystemSnipAction; 9] = [
    SystemSnipAction::Copy,
    SystemSnipAction::FullScreen,
    SystemSnipAction::Save,
    SystemSnipAction::Pin,
    SystemSnipAction::Translate,
    SystemSnipAction::LongScreenshot,
    SystemSnipAction::RecordScreen,
    SystemSnipAction::Edit,
    SystemSnipAction::Cancel,
];

/// 在独立一次性 DIB 上首次 BindDC 绘制气泡卡片与文字，避免 D2D 主 DIB 纹理缓存与 CPU 写入互相覆盖。
fn build_tooltip_sprite(
    action: SystemSnipAction,
    tw: i32,
    th: i32,
    tpad: i32,
    scale: f32,
    theme: &ToolbarTheme,
) -> Option<TipSprite> {
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    let spw = (tw + tpad * 2).max(1);
    let sph = (th + tpad * 2).max(1);
    unsafe {
        let tmp_dc = CreateCompatibleDC(None);
        if tmp_dc.is_invalid() {
            return None;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: tw.max(1),
                biHeight: -th.max(1),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(tmp_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        let Ok(bmp) = bmp else {
            let _ = DeleteDC(tmp_dc);
            return None;
        };
        let prev = SelectObject(tmp_dc, bmp);
        if bits.is_null() {
            SelectObject(tmp_dc, prev);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(tmp_dc);
            return None;
        }
        let card_bytes = (tw.max(1) * th.max(1) * 4) as usize;
        let card_buf = std::slice::from_raw_parts_mut(bits as *mut u8, card_bytes);
        card_buf.fill(0);
        let mut texts = Vec::with_capacity(4);
        {
            let mut surface = Surface::new(tw.max(1) as usize, th.max(1) as usize, card_buf);
            let (label, keys) = action.tooltip_parts();
            let local_rect = PhysicalRect::new(0, 0, tw.max(1) as u32, th.max(1) as u32);
            draw_tooltip_card(
                &mut surface,
                local_rect,
                label,
                keys,
                scale,
                false,
                &mut texts,
            );
        }
        let gdi_fonts = crate::text::FontSet::new(scale).with_gdi_only();
        gdi_fonts.draw_runs(tmp_dc, &texts);
        let _ = windows::Win32::Graphics::Gdi::GdiFlush();

        let trad = theme.tooltip_radius.max(1.0);
        let card_r = PhysicalRect::new(0, 0, tw.max(1) as u32, th.max(1) as u32);
        let mut sprite = vec![0u8; spw as usize * sph as usize * 4];
        for sy in 0..sph {
            for sx in 0..spw {
                let sidx = (sy as usize * spw as usize + sx as usize) * 4;
                let d = bar_sdf(
                    sx as f32 + 0.5 - tpad as f32,
                    sy as f32 + 0.5 - tpad as f32,
                    card_r,
                    trad,
                );
                if d < -0.5 {
                    continue;
                }
                let t = d.max(0.0) / (4.5 * scale);
                sprite[sidx + 3] = (36.0 * (-0.5 * t * t).exp()).round() as u8;
            }
        }
        for cy in 0..th {
            for cx in 0..tw {
                let cov =
                    (0.5 - bar_sdf(cx as f32 + 0.5, cy as f32 + 0.5, card_r, trad)).clamp(0.0, 1.0);
                let sidx = ((cy + tpad) as usize * spw as usize + (cx + tpad) as usize) * 4;
                let didx = (cy as usize * tw as usize + cx as usize) * 4;
                let bg = f32::from(sprite[sidx + 3]) * (1.0 - cov);
                for c in 0..3 {
                    sprite[sidx + c] = (f32::from(card_buf[didx + c]) * cov).round() as u8;
                }
                sprite[sidx + 3] = (cov * 255.0 + bg).round().clamp(0.0, 255.0) as u8;
            }
        }
        SelectObject(tmp_dc, prev);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(tmp_dc);
        Some((spw, sph, tpad, sprite))
    }
}

/// 顶栏独立 layered 窗口的单帧合成：毛玻璃仅画在圆角栏内，栏与气泡外为预乘阴影（alpha 渐变为 0）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn compose_snip_bar_into_dib(
    session: &CaptureSession,
    scale: f32,
    win_bounds: PhysicalRect,
    frame: Option<SnipRenderFrame>,
    glass_on: bool,
    glass_cache: &GlassCache,
    _fonts: &crate::text::FontSet,
    _mem_dc: windows::Win32::Graphics::Gdi::HDC,
    dst_bgra: &mut [u8],
    cache: &mut SnipBarCache,
) -> [f64; 3] {
    let Some(bar) = session.system_snip_layout() else {
        dst_bgra.fill(0);
        return [0.0; 3];
    };
    let (w, h) = (win_bounds.width as usize, win_bounds.height as usize);
    if w == 0 || h == 0 || dst_bgra.len() < w * h * 4 {
        return [0.0; 3];
    }
    let theme = ToolbarTheme::for_scale(scale);
    let (vis, scales) = system_snip_visual_layout(&bar, &theme, frame);
    let to_local = |r: PhysicalRect| {
        PhysicalRect::new(r.x - win_bounds.x, r.y - win_bounds.y, r.width, r.height)
    };
    let bar_local = to_local(vis.rect);
    let tip_visual = system_snip_tooltip_visual(session, win_bounds, scale, Some(&vis));

    dst_bgra[..w * h * 4].fill(0);
    if cache.shadow_lut_scale != scale.to_bits() || cache.shadow_lut.is_empty() {
        let mut lut = vec![0u8; 65];
        for (i, slot) in lut.iter_mut().enumerate() {
            let t = (i as f32) / (4.5 * scale);
            *slot = (46.0 * (-0.5 * t * t).exp()).round() as u8;
        }
        cache.shadow_lut = lut;
        cache.shadow_lut_scale = scale.to_bits();
    }

    let t_draw0 = std::time::Instant::now();
    {
        let mut surface = Surface::new(w, h, &mut dst_bgra[..w * h * 4]);
        if glass_on {
            surface.glass = Some(GlassSource {
                snapshot: &session.snapshot,
                sample_bounds: glass_sample_bounds(&session.snapshot, win_bounds),
                view_origin: rustpin_core::PhysicalPoint::new(win_bounds.x, win_bounds.y),
                cache: glass_cache,
            });
        }
        let rect = bar_local;
        let max_local = max_snip_glass_local_rect(to_local(bar.rect));
        if surface.glass.is_some() {
            surface.fill_panel_bg_cropped(
                rect,
                max_local,
                theme.bar_radius,
                12.0 * scale,
                TOOLBAR_BG,
            );
        } else {
            surface.fill_rounded_rect(rect, theme.bar_radius, TOOLBAR_BG);
        }
        surface.stroke_rounded_rect(rect, theme.bar_radius, theme.border_width, TOOLBAR_BORDER);
        draw_toolbar_grip(
            &mut surface,
            rect.x as f32 + 12.0 * scale,
            rect.y as f32 + rect.height as f32 * 0.5,
            scale,
        );
        let sel_local = match frame {
            Some(f) => to_local(f.sel_rect),
            None => to_local(
                bar.buttons
                    .iter()
                    .find(|(a, _)| *a == bar.selected)
                    .map(|(_, r)| *r)
                    .unwrap_or(bar.buttons[0].1),
            ),
        };
        surface.fill_rounded_rect(sel_local, theme.btn_radius, TOOLBAR_ACTIVE);
        let hovered = bar.action_at(session.cursor);
        for (i, (action, btn_rect)) in vis.buttons.iter().enumerate() {
            let b_local = to_local(*btn_rect);
            draw_toolbar_button_bg(
                &mut surface,
                b_local,
                false,
                hovered == Some(*action),
                false,
                theme,
            );
            let alpha = frame.map(|f| f.alpha[i]).unwrap_or(255);
            if alpha == 0 {
                continue;
            }
            let mut color = toolbar_icon_color(*action == bar.selected, false);
            color.a = ((u32::from(color.a) * u32::from(alpha) + 127) / 255) as u8;
            let box_px = 20.0 * theme.icon_scale * scales[i];
            draw_toolbar_icon_sized(
                &mut surface,
                action.icon_action(),
                b_local.x as f32 + b_local.width as f32 * 0.5,
                b_local.y as f32 + b_local.height as f32 * 0.5,
                box_px,
                color,
            );
        }
    }

    // 仅遍历栏矩形外接框：内部不透明，边缘预乘，外部写预乘黑阴影（颜色恒为 0）。
    let radius = theme.bar_radius.max(1.0);
    let lut = &cache.shadow_lut;
    let shadow_span = (12.0 * scale) as i32;
    let x_lo = (bar_local.x - shadow_span).max(0);
    let x_hi = bar_local.right().min(w as i32);
    let y_lo = (bar_local.y - shadow_span).max(0);
    let y_hi = bar_local.bottom().min(h as i32);
    for py in y_lo..y_hi {
        for px_x in x_lo..x_hi {
            let d = bar_sdf(px_x as f32 + 0.5, py as f32 + 0.5, bar_local, radius);
            let idx = (py as usize * w + px_x as usize) * 4;
            if d < -0.5 {
                dst_bgra[idx + 3] = 255;
                continue;
            }
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov <= 0.0 {
                let li = (d - 1.5 * scale) as i32;
                let sa = if li < 0 {
                    lut[0]
                } else if li as usize >= lut.len() {
                    0
                } else {
                    lut[li as usize]
                };
                dst_bgra[idx] = 0;
                dst_bgra[idx + 1] = 0;
                dst_bgra[idx + 2] = 0;
                dst_bgra[idx + 3] = sa;
            } else {
                let a = (cov * 255.0 + 0.5) as u32;
                dst_bgra[idx] = ((u32::from(dst_bgra[idx]) * a + 127) / 255) as u8;
                dst_bgra[idx + 1] = ((u32::from(dst_bgra[idx + 1]) * a + 127) / 255) as u8;
                dst_bgra[idx + 2] = ((u32::from(dst_bgra[idx + 2]) * a + 127) / 255) as u8;
                dst_bgra[idx + 3] = a as u8;
            }
        }
    }
    let draw_ms = t_draw0.elapsed().as_secs_f64() * 1000.0;

    let t_text0 = std::time::Instant::now();
    if let Some((tip_rect, action)) = tip_visual {
        let tw = tip_rect.width as i32;
        let th = tip_rect.height as i32;
        let aidx = SNIP_TIP_ACTIONS
            .iter()
            .position(|a| *a == action)
            .unwrap_or(0);
        if cache.tips[aidx].is_none() {
            let tpad = (8.0 * scale).round() as i32 + 2;
            if let Some(sp) = build_tooltip_sprite(action, tw, th, tpad, scale, &theme) {
                cache.tips[aidx] = Some(sp);
            }
        }
        if let Some((spw, sph, tpad, sprite)) = &cache.tips[aidx] {
            let ox = tip_rect.x - *tpad;
            let oy = tip_rect.y - *tpad;
            for sy in 0..*sph {
                let dy = oy + sy;
                if dy < 0 || dy >= h as i32 {
                    continue;
                }
                let sx0 = (-ox).max(0);
                let sx1 = (*spw).min(w as i32 - ox);
                if sx1 <= sx0 {
                    continue;
                }
                let src_row = &sprite[(sy as usize * *spw as usize + sx0 as usize) * 4..]
                    [..(sx1 - sx0) as usize * 4];
                let dst_row = &mut dst_bgra[(dy as usize * w + (ox + sx0) as usize) * 4..]
                    [..(sx1 - sx0) as usize * 4];
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    let sa = u32::from(s[3]);
                    if sa == 0 {
                        continue;
                    }
                    if sa == 255 {
                        *d = [s[0], s[1], s[2], 255];
                    } else {
                        let inv = 255 - sa;
                        for c in 0..3 {
                            d[c] = ((u32::from(s[c]) + u32::from(d[c]) * inv + 127) / 255) as u8;
                        }
                        let da = u32::from(d[3]);
                        d[3] = (sa + (da * inv + 127) / 255).min(255) as u8;
                    }
                }
            }
        }
    }
    let text_ms = t_text0.elapsed().as_secs_f64() * 1000.0;
    [0.0, draw_ms, text_ms]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_snip_toolbar_incremental_render_matches_full_render() {
        let bounds = PhysicalRect::new(0, 0, 1280, 800);
        let frame = CapturedFrame::new(bounds, vec![0x80; 1280 * 800 * 4]).unwrap();
        let monitor = MonitorInfo {
            id: 0,
            name: "Test".into(),
            bounds,
            dpi: 120,
            is_primary: true,
        };
        let mut session = CaptureSession::new(
            frame,
            vec![monitor.clone()],
            Vec::new(),
            PhysicalPoint::new(300, 300),
        );
        let cache = MonitorCache::build(&session.snapshot, &monitor);
        let mut inc = vec![0u8; 1280 * 800 * 4];
        let mut full = vec![0u8; 1280 * 800 * 4];
        let mut state = MonitorRenderState::default();
        let glass_cache = GlassCache::default();
        let mut check = |step: &str, session: &CaptureSession| {
            let _ = render_monitor_incremental(
                session,
                &monitor,
                &cache,
                &mut inc,
                &mut state,
                RenderVisuals::default(),
                &glass_cache,
            );
            let _ = render_monitor(
                session,
                &monitor,
                &cache,
                &mut full,
                RenderVisuals::default(),
                &glass_cache,
            );
            if let Some(index) = inc.iter().zip(&full).position(|(a, b)| a != b) {
                panic!(
                    "{step}: mismatch at pixel ({}, {}), channel {}: {} != {}",
                    index / 4 % 1280,
                    index / 4 / 1280,
                    index % 4,
                    inc[index],
                    full[index]
                );
            }
        };

        session.begin_system_snip();
        assert!(system_snip_tooltip(&session, bounds, 1.25).is_none());
        check("initial", &session);
        let button = session
            .system_snip_layout()
            .unwrap()
            .buttons
            .iter()
            .find(|(a, _)| *a == SystemSnipAction::Edit)
            .unwrap()
            .1;
        session.on_mouse_move(PhysicalPoint::new(button.x + 2, button.y + 2));
        assert_eq!(
            system_snip_tooltip(&session, bounds, 1.25).map(|(_, action)| action),
            Some(SystemSnipAction::Edit)
        );
        check("hover", &session);
        session.choose_system_snip_action(SystemSnipAction::Edit);
        check("select-edit", &session);
        session.on_mouse_move(PhysicalPoint::new(300, 300));
        session.on_left_down(PhysicalPoint::new(300, 300));
        check("drag-start", &session);
        session.on_mouse_move(PhysicalPoint::new(700, 500));
        check("drag", &session);
        session.on_left_up(PhysicalPoint::new(700, 500));
        assert_eq!(session.finish_selected_action_if_ready(), None);
        check("enter-editor", &session);
    }

    #[test]
    fn incremental_render_matches_full_render_pixel_for_pixel() {
        use rustpin_platform::SnapWindow;
        let bounds = PhysicalRect::new(0, 0, 1280, 800);
        let mut pixels = vec![0u8; 1280 * 800 * 4];
        for y in 0..800usize {
            for x in 0..1280usize {
                let off = (y * 1280 + x) * 4;
                pixels[off] = (x % 251) as u8;
                pixels[off + 1] = (y % 241) as u8;
                pixels[off + 2] = ((x + y) % 233) as u8;
                pixels[off + 3] = 255;
            }
        }
        let frame = CapturedFrame::new(bounds, pixels).unwrap();
        let monitor = MonitorInfo {
            id: 0,
            name: "Test".into(),
            bounds,
            dpi: 120,
            is_primary: true,
        };
        let mut session = CaptureSession::new(
            frame,
            vec![monitor.clone()],
            vec![SnapWindow {
                hwnd: 1,
                bounds: PhysicalRect::new(120, 80, 900, 620),
                elements: vec![
                    PhysicalRect::new(140, 100, 320, 400),
                    PhysicalRect::new(500, 120, 460, 460),
                ],
            }],
            PhysicalPoint::new(600, 300),
        );
        let cache = MonitorCache::build(&session.snapshot, &monitor);
        let mut inc_buf = vec![0u8; 1280 * 800 * 4];
        let mut ref_buf = vec![0u8; 1280 * 800 * 4];
        let mut state = MonitorRenderState::default();
        let glass_cache = GlassCache::default();

        let assert_step = |step: &str,
                           session: &CaptureSession,
                           inc_buf: &mut [u8],
                           ref_buf: &mut [u8],
                           state: &mut MonitorRenderState| {
            let prev_snapshot = inc_buf.to_vec();
            let out = render_monitor_incremental(
                session,
                &monitor,
                &cache,
                inc_buf,
                state,
                RenderVisuals::default(),
                &glass_cache,
            );
            let _ = render_monitor(
                session,
                &monitor,
                &cache,
                ref_buf,
                RenderVisuals::default(),
                &glass_cache,
            );
            assert_eq!(inc_buf, ref_buf, "pixel mismatch at step: {step}");

            // 验证每一颗实际发生变化的像素均落入返回的 dirty_rects 中，保证局部 BitBlt 无残影。
            for y in 0..800i32 {
                let row = y as usize * 1280 * 4;
                if inc_buf[row..row + 1280 * 4] == prev_snapshot[row..row + 1280 * 4] {
                    continue;
                }
                for x in 0..1280i32 {
                    let off = row + x as usize * 4;
                    if inc_buf[off..off + 4] != prev_snapshot[off..off + 4] {
                        let pt = PhysicalPoint::new(x, y);
                        assert!(
                            out.dirty_rects.iter().any(|r| r.contains(pt)),
                            "changed pixel ({x}, {y}) missing from dirty_rects at step: {step}"
                        );
                    }
                }
            }
        };

        // 1. 首帧 + 悬停在吸附区域间切换 + 触发快捷键卡避让
        assert_step("initial", &session, &mut inc_buf, &mut ref_buf, &mut state);
        session.on_mouse_move(PhysicalPoint::new(620, 310));
        assert_step(
            "hover-same-snap",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.on_mouse_move(PhysicalPoint::new(200, 200));
        assert_step(
            "hover-other-snap",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.on_mouse_move(PhysicalPoint::new(80, 740));
        assert_step(
            "guide-dodge-up",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.toggle_snap_mode();
        assert_step(
            "toggle-snap-mode",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );

        // 2. 拖拽创建选区（扩张 & 收缩）
        session.on_left_down(PhysicalPoint::new(300, 200));
        assert_step(
            "drag-down",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        for &(x, y) in &[(420, 310), (760, 520), (650, 440), (920, 580)] {
            session.on_mouse_move(PhysicalPoint::new(x, y));
            assert_step(
                "drag-create",
                &session,
                &mut inc_buf,
                &mut ref_buf,
                &mut state,
            );
        }
        session.on_left_up(PhysicalPoint::new(920, 580));
        assert_step(
            "drag-up-toolbar",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );

        // 3. 选区后悬停空白与工具栏按钮（触发气泡出现、切换、消失）
        session.on_mouse_move(PhysicalPoint::new(500, 350));
        assert_step(
            "idle-inside-sel",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        let toolbar = session.toolbar_layout().expect("toolbar should exist");
        for btn in [toolbar.buttons[0], toolbar.buttons[11], toolbar.buttons[14]] {
            session.on_mouse_move(PhysicalPoint::new(
                btn.rect.x + btn.rect.width as i32 / 2,
                btn.rect.y + btn.rect.height as i32 / 2,
            ));
            assert_step(
                "toolbar-hover",
                &session,
                &mut inc_buf,
                &mut ref_buf,
                &mut state,
            );
        }
        session.on_mouse_move(PhysicalPoint::new(100, 100));
        assert_step(
            "toolbar-leave",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );

        // 4. 移动选区与缩放选区
        session.on_left_down(PhysicalPoint::new(500, 350));
        session.on_mouse_move(PhysicalPoint::new(540, 380));
        assert_step(
            "move-selection",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.on_left_up(PhysicalPoint::new(540, 380));
        assert_step(
            "move-selection-up",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );

        // 5. 激活形状工具（二级样式条 + 滑块弹层 + 活动图形控点 + 标注层）
        let _ = session.trigger_toolbar(ToolbarAction::Tool(ToolKind::Shape));
        assert_step(
            "activate-shape",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.on_left_down(PhysicalPoint::new(400, 280));
        session.on_mouse_move(PhysicalPoint::new(620, 420));
        assert_step(
            "draw-shape-draft",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.on_left_up(PhysicalPoint::new(620, 420));
        assert_step(
            "draw-shape-commit",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );

        let style_bar = session.style_bar_layout().expect("style bar should exist");
        let corner_btn = style_bar
            .items
            .iter()
            .find(|it| it.widget == StyleWidget::CornerRadiusBtn)
            .unwrap();
        session.on_mouse_move(PhysicalPoint::new(
            corner_btn.rect.x + corner_btn.rect.width as i32 / 2,
            corner_btn.rect.y + corner_btn.rect.height as i32 / 2,
        ));
        assert_step(
            "style-slider-popover",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );

        // 5.5 箭头/折线组合下拉菜单 + 折线实时绘制与顶点控点增量渲染校验
        let _ = session.trigger_toolbar(ToolbarAction::ToggleArrowMenu);
        assert_step(
            "arrow-polyline-dropdown-open",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        let _ = session.trigger_toolbar(ToolbarAction::SelectArrowGroupTool(ToolKind::Polyline));
        assert_step(
            "activate-polyline",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.on_left_down(PhysicalPoint::new(410, 300));
        session.on_left_up(PhysicalPoint::new(410, 300));
        session.on_mouse_move(PhysicalPoint::new(560, 390));
        assert_step(
            "polyline-draft-preview",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.on_left_down(PhysicalPoint::new(560, 390));
        session.on_left_up(PhysicalPoint::new(560, 390));
        let _ = session.on_double_click(PhysicalPoint::new(560, 390));
        assert_step(
            "polyline-committed-handles",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );

        // 5.6 文本/水印下拉菜单 + 倾斜平铺水印与样式条增量渲染校验
        let _ = session.trigger_toolbar(ToolbarAction::ToggleTextMenu);
        assert_step(
            "text-watermark-dropdown-open",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        let _ = session.trigger_toolbar(ToolbarAction::SelectTextGroupTool(ToolKind::Watermark));
        assert_step(
            "activate-watermark-tiled",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );

        // 5.7 标注调色板浮窗弹出、拖拽 SV、展开格式菜单与确认关闭的增量渲染校验
        session.open_color_picker(Some(0), PhysicalRect::new(420, 520, 30, 30));
        assert_step(
            "color-picker-open",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        let sv_center = {
            let l = session.color_picker.as_ref().unwrap().layout();
            PhysicalPoint::new(
                l.sv_rect.x + l.sv_rect.width as i32 * 3 / 4,
                l.sv_rect.y + l.sv_rect.height as i32 / 3,
            )
        };
        let _ = session.color_picker_left_down(sv_center);
        session.on_left_up(sv_center);
        if let Some(p) = session.color_picker.as_mut() {
            p.format_menu_open = true;
        }
        assert_step(
            "color-picker-sv-and-format-menu",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.confirm_color_picker();
        assert_step(
            "color-picker-confirmed-closed",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );

        // 5.8 工具栏二维码图标出现、点击展开悬浮菜单、切换与复制反馈及收起增量渲染校验
        session.set_qr_results(vec![
            rustpin_ocr::QrDetection {
                text: "https://github.com/just4pepsi/RustPin".into(),
                is_url: true,
            },
            rustpin_ocr::QrDetection {
                text: "RustPin 二维码纯文本内容".into(),
                is_url: false,
            },
        ]);
        assert_step(
            "qr-toolbar-icon-shown",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        let _ = session.trigger_toolbar(ToolbarAction::QrCode);
        assert_step(
            "qr-toolbar-menu-open",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.step_qr(1);
        session.qr_copied = true;
        assert_step(
            "qr-toolbar-menu-next-copied",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.clear_qr();
        assert_step(
            "qr-toolbar-icon-cleared",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );

        // 5.9 马赛克框选拖拽实时虚线框线与二次调整控点增量渲染校验
        let _ = session.trigger_toolbar(ToolbarAction::Tool(ToolKind::Mosaic));
        session.canvas.mosaic_mode = StrokeMode::Rect;
        session.on_left_down(PhysicalPoint::new(380, 260));
        session.on_mouse_move(PhysicalPoint::new(520, 340));
        assert_step(
            "mosaic-rect-draft-outline",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.on_left_up(PhysicalPoint::new(520, 340));
        assert!(session.canvas.active_mosaic_rect().is_some());
        assert_step(
            "mosaic-rect-active-handles",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );

        // 5.10 箭头绘制、中点拖拽弯曲与句柄增量渲染校验
        let _ = session.trigger_toolbar(ToolbarAction::SelectArrowGroupTool(ToolKind::Arrow));
        session.on_left_down(PhysicalPoint::new(380, 420));
        session.on_mouse_move(PhysicalPoint::new(600, 420));
        session.on_left_up(PhysicalPoint::new(600, 420));
        assert!(session.canvas.active_arrow().is_some());
        assert_step(
            "arrow-straight-handles",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.on_left_down(PhysicalPoint::new(490, 420));
        session.on_mouse_move(PhysicalPoint::new(490, 350));
        assert_step(
            "arrow-bent-curve-dragging",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.on_left_up(PhysicalPoint::new(490, 350));
        assert!(session.canvas.active_arrow().unwrap().2.is_some());
        assert_step(
            "arrow-bent-curve-committed",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );

        // 5.11 点击选区左上角尺寸徽标弹出位置与宽高编辑器并确认更新选区
        let badge_rect = {
            let sel = session.selection.unwrap();
            let scale = monitor.scale_factor().clamp(1.0, 3.0);
            let local = compute_region_pill_local_rect(
                sel,
                monitor.bounds,
                scale,
                &session.region_label(sel),
            )
            .expect("size badge should exist");
            PhysicalRect::new(
                monitor.bounds.x + local.x,
                monitor.bounds.y + local.y,
                local.width,
                local.height,
            )
        };
        session.open_size_editor(badge_rect);
        assert_step(
            "size-editor-open",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        if let Some(ed) = session.size_editor.as_mut() {
            let _ = ed.push_char('3');
            let _ = ed.push_char('6');
            let _ = ed.push_char('0');
            ed.cycle_focus(false);
        }
        assert_step(
            "size-editor-typed",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        assert!(session.confirm_size_editor());
        assert_step(
            "size-editor-confirmed",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );

        // 6. 像素标尺开关 + 取消选区
        session.toggle_ruler();
        assert_step(
            "ruler-on-with-sel",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        let _ = session.on_right_click();
        assert_step(
            "cancel-to-hover-with-ruler",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.on_mouse_move(PhysicalPoint::new(450, 260));
        assert_step(
            "ruler-crosshair-move",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
        session.toggle_ruler();
        assert_step(
            "ruler-off",
            &session,
            &mut inc_buf,
            &mut ref_buf,
            &mut state,
        );
    }

    #[test]
    fn occluded_lower_texts_drop_under_panels_but_keep_panel_texts() {
        use crate::text::{TextAlign, TextStyle};
        let run = |x: i32, tag: &str| TextRun {
            x,
            y: 10,
            width: 60,
            height: 14,
            text: tag.to_string(),
            style: TextStyle::UiRegular,
            align: TextAlign::Left,
            color: rustpin_core::Rgba::new(255, 255, 255, 255),
        };
        // 0: 与面板不相交的低层文字；1: 被放大镜遮住一部分的低层文字；2: 面板自己的文字
        let mut texts = vec![
            run(0, "lower-visible"),
            run(95, "lower-covered"),
            run(100, "panel-own"),
        ];
        drop_occluded_lower_texts(&mut texts, 2, &[PhysicalRect::new(100, 0, 100, 40)]);
        assert_eq!(texts.len(), 2);
        assert_eq!(texts[0].text, "lower-visible");
        assert_eq!(texts[1].text, "panel-own");
    }

    #[test]
    fn glass_and_toolbar_motion_incremental_matches_full_render() {
        let bounds = PhysicalRect::new(0, 0, 1280, 800);
        let mut pixels = vec![0u8; 1280 * 800 * 4];
        for y in 0..800usize {
            for x in 0..1280usize {
                let i = (y * 1280 + x) * 4;
                pixels[i] = (x.wrapping_mul(7) % 251) as u8;
                pixels[i + 1] = (y.wrapping_mul(11) % 239) as u8;
                pixels[i + 2] = ((x + y) % 233) as u8;
                pixels[i + 3] = 255;
            }
        }
        let frame = CapturedFrame::new(bounds, pixels).unwrap();
        let monitor = MonitorInfo {
            id: 0,
            name: "Glass".into(),
            bounds,
            dpi: 120,
            is_primary: true,
        };
        let mut session = CaptureSession::new(
            frame,
            vec![monitor.clone()],
            Vec::new(),
            PhysicalPoint::new(300, 300),
        );
        session.selection = Some(PhysicalRect::new(180, 180, 760, 420));
        session.canvas.active_tool = Some(ToolKind::Shape);
        let cache = MonitorCache::build(&session.snapshot, &monitor);
        let glass_cache = GlassCache::default();
        let mut inc = vec![0u8; 1280 * 800 * 4];
        let mut full = vec![0u8; 1280 * 800 * 4];
        let mut state = MonitorRenderState::default();

        let steps = [
            ToolbarMotionFrame {
                dx: 0,
                dy: 10,
                alpha: 40,
            },
            ToolbarMotionFrame {
                dx: 3,
                dy: 4,
                alpha: 180,
            },
            ToolbarMotionFrame {
                dx: 0,
                dy: 0,
                alpha: 255,
            },
        ];
        for (idx, m) in steps.into_iter().enumerate() {
            let visuals = RenderVisuals {
                glass: true,
                motion: Some(m),
                snip: None,
                shutter_alpha: None,
                snip_bar_external: false,
            };
            let prev = inc.clone();
            let out = render_monitor_incremental(
                &session,
                &monitor,
                &cache,
                &mut inc,
                &mut state,
                visuals,
                &glass_cache,
            );
            let _ = render_monitor(&session, &monitor, &cache, &mut full, visuals, &glass_cache);
            assert_eq!(inc, full, "glass/motion pixel mismatch at step {idx}");
            for y in 0..800i32 {
                for x in 0..1280i32 {
                    let o = (y as usize * 1280 + x as usize) * 4;
                    if inc[o..o + 4] != prev[o..o + 4] {
                        assert!(
                            out.dirty_rects
                                .iter()
                                .any(|r| r.contains(PhysicalPoint::new(x, y))),
                            "step {idx}: changed pixel ({x},{y}) outside dirty_rects {:?}",
                            out.dirty_rects
                        );
                    }
                }
            }
        }

        let plain = RenderVisuals {
            glass: false,
            motion: None,
            snip: None,
            shutter_alpha: None,
            snip_bar_external: false,
        };
        let mut no_glass = vec![0u8; 1280 * 800 * 4];
        let _ = render_monitor(
            &session,
            &monitor,
            &cache,
            &mut no_glass,
            plain,
            &glass_cache,
        );
        assert_ne!(inc, no_glass, "glass enabled should change toolbar pixels");
    }

    #[test]
    fn qb_lens_and_entrance_incremental_matches_full_render() {
        let bounds = PhysicalRect::new(0, 0, 1280, 800);
        let mut pixels = vec![0u8; 1280 * 800 * 4];
        for y in 0..800usize {
            for x in 0..1280usize {
                let i = (y * 1280 + x) * 4;
                pixels[i] = (x.wrapping_mul(3) % 251) as u8;
                pixels[i + 1] = (y.wrapping_mul(7) % 239) as u8;
                pixels[i + 2] = ((x + y) % 233) as u8;
                pixels[i + 3] = 255;
            }
        }
        let frame = CapturedFrame::new(bounds, pixels).unwrap();
        let monitor = MonitorInfo {
            id: 0,
            name: "QB".into(),
            bounds,
            dpi: 120,
            is_primary: true,
        };
        let mut session = CaptureSession::new(
            frame,
            vec![monitor.clone()],
            Vec::new(),
            PhysicalPoint::new(420, 36),
        );
        session.begin_system_snip();
        let bar = session.system_snip_layout().unwrap();
        let theme = ToolbarTheme::for_scale(120.0 / 96.0);
        let base = crate::motion::SnipAnimator::new(true, &bar, &theme, session.cursor, 1.55, 0.42);
        let mut animator = base;
        let cache = MonitorCache::build(&session.snapshot, &monitor);
        let glass_cache = GlassCache::default();
        let mut inc = vec![0u8; 1280 * 800 * 4];
        let mut full = vec![0u8; 1280 * 800 * 4];
        let mut state = MonitorRenderState::default();

        let ts = [0.03f64, 0.11, 0.35, 0.55];
        for (idx, t) in ts.into_iter().enumerate() {
            let cursor = PhysicalPoint::new(bar.buttons[3].1.x + 10, bar.rect.y + 10);
            let (frame, _) = animator.sample_at(t, &bar, &theme, cursor, None);
            let visuals = RenderVisuals {
                glass: true,
                motion: None,
                snip: Some(frame),
                shutter_alpha: None,
                snip_bar_external: false,
            };
            let prev = inc.clone();
            let out = render_monitor_incremental(
                &session,
                &monitor,
                &cache,
                &mut inc,
                &mut state,
                visuals,
                &glass_cache,
            );
            let _ = render_monitor(&session, &monitor, &cache, &mut full, visuals, &glass_cache);
            assert_eq!(inc, full, "qb pixel mismatch at step {idx}");
            let mut checked_changes = 0usize;
            for y in 0..240i32 {
                for x in 0..1280i32 {
                    let o = (y as usize * 1280 + x as usize) * 4;
                    if inc[o..o + 4] != prev[o..o + 4] {
                        checked_changes += 1;
                        assert!(
                            out.dirty_rects
                                .iter()
                                .any(|r| r.contains(PhysicalPoint::new(x, y))),
                            "step {idx}: changed pixel ({x},{y}) outside dirty_rects {:?}",
                            out.dirty_rects
                        );
                    }
                }
            }
            if idx > 0 {
                assert!(
                    checked_changes > 100,
                    "expected visible qb changes at step {idx}"
                );
            }
        }
    }

    #[test]
    #[ignore = "qb frame benchmark run explicitly"]
    fn qb_toolbar_frame_benchmark() {
        use std::time::Instant;
        for (w, h, dpi) in [
            (1920u32, 1080u32, 96u32),
            (3840, 2160, 144),
            (3840, 2160, 96),
        ] {
            let bounds = PhysicalRect::new(0, 0, w, h);
            let pixels = vec![180u8; (w as usize) * (h as usize) * 4];
            let frame = CapturedFrame::new(bounds, pixels).unwrap();
            let monitor = MonitorInfo {
                id: 0,
                name: "Bench".into(),
                bounds,
                dpi,
                is_primary: true,
            };
            for case in ["sweep", "entrance", "press"] {
                let mut session = CaptureSession::new(
                    frame.clone(),
                    vec![monitor.clone()],
                    Vec::new(),
                    PhysicalPoint::new(
                        bounds.width as i32 / 2,
                        (bounds.height as f32 * 0.25) as i32,
                    ),
                );
                session.begin_system_snip();
                let bar = session.system_snip_layout().unwrap();
                let theme = ToolbarTheme::for_scale(monitor.scale_factor());
                let mut animator = crate::motion::SnipAnimator::new(
                    true,
                    &bar,
                    &theme,
                    session.cursor,
                    1.55,
                    0.42,
                );
                let cache = MonitorCache::build(&session.snapshot, &monitor);
                let glass_cache = GlassCache::default();
                let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
                let mut state = MonitorRenderState::default();

                // 预热毛玻璃缓存与增量层状态（模拟入场已结束后的稳态，另单独测入场）
                let t_base = if case == "entrance" { 0.0 } else { 2.0 };
                let cursor0 =
                    PhysicalPoint::new(bar.rect.x + bar.rect.width as i32 / 2, bar.rect.y + 12);
                session.on_mouse_move(cursor0);
                let (f0, _) = animator.sample_at(t_base, &bar, &theme, cursor0, None);
                let vis0 = RenderVisuals {
                    glass: true,
                    motion: None,
                    snip: Some(f0),
                    shutter_alpha: None,
                    snip_bar_external: false,
                };
                let _ = render_monitor_incremental(
                    &session,
                    &monitor,
                    &cache,
                    &mut buf,
                    &mut state,
                    vis0,
                    &glass_cache,
                );
                // 预推进弹簧到该场景初始相位（并暖绘制缓存）
                for k in 0..40 {
                    let tt = t_base - 0.33 + k as f64 / 120.0;
                    let cx = if case == "sweep" {
                        f64::from(bar.rect.x)
                            + f64::from(bar.rect.width) * 0.3
                            + f64::from(bar.rect.width) * 0.4 * (tt - 1.7)
                    } else {
                        f64::from(cursor0.x)
                    };
                    let cur = PhysicalPoint::new(cx.round() as i32, bar.rect.y + 12);
                    let pressed = if case == "press" && tt > t_base - 0.1 {
                        Some(SystemSnipAction::Copy)
                    } else {
                        None
                    };
                    let (f, _) = animator.sample_at(tt.max(0.0), &bar, &theme, cur, pressed);
                    let v = RenderVisuals {
                        glass: true,
                        motion: None,
                        snip: Some(f),
                        shutter_alpha: None,
                        snip_bar_external: false,
                    };
                    session.on_mouse_move(cur);
                    let _ = render_monitor_incremental(
                        &session,
                        &monitor,
                        &cache,
                        &mut buf,
                        &mut state,
                        v,
                        &glass_cache,
                    );
                }

                let frames = 60usize;
                let start = Instant::now();
                for i in 0..frames {
                    let tt = t_base + i as f64 / 120.0;
                    let cur = if case == "sweep" {
                        let span = f64::from(bar.rect.width) * 0.7;
                        let x = f64::from(bar.rect.x)
                            + f64::from(bar.rect.width) * 0.15
                            + span * ((i as f64 * 0.035).sin() * 0.5 + 0.5);
                        PhysicalPoint::new(x.round() as i32, bar.rect.y + 12)
                    } else {
                        PhysicalPoint::new(bar.rect.x + bar.rect.width as i32 / 2, bar.rect.y + 12)
                    };
                    session.on_mouse_move(cur);
                    let pressed = if case == "press" {
                        Some(SystemSnipAction::Copy)
                    } else {
                        None
                    };
                    let (frame, _) = animator.sample_at(tt, &bar, &theme, cur, pressed);
                    let visuals = RenderVisuals {
                        glass: true,
                        motion: None,
                        snip: Some(frame),
                        shutter_alpha: None,
                        snip_bar_external: false,
                    };
                    let _ = render_monitor_incremental(
                        &session,
                        &monitor,
                        &cache,
                        &mut buf,
                        &mut state,
                        visuals,
                        &glass_cache,
                    );
                }
                let avg = start.elapsed().as_secs_f64() * 1000.0 / frames as f64;
                println!("QB_BENCH {w}x{h} {case}: avg {avg:.3} ms/frame (60 frames, excl BitBlt)");
                if !cfg!(debug_assertions) {
                    assert!(avg < 4.0, "qb frame budget exceeded: {avg:.3} ms");
                }
            }
        }
    }
}
