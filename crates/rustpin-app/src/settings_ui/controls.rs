//! 设置中心通用表单控件与顶层浮层绘制模块。
//!
//! 职责划分：
//! - [`PageCtx`]：封装当前页渲染上下文（像素画布、文本队列、命中列表、面板主题与交互状态），
//!   提供高复用的复选框行、下拉选择行、只读路径预览行、右侧操作按钮行、带小眼睛扩展的输入框行以及分组标题；
//! - [`draw_overlay_layer`]：在第二阶段覆盖绘制吸顶标题栏、分色自动淡出提示胶囊、
//!   现代半透明滚动条及全部下拉浮层菜单，彻底杜绝滚动文字穿透。

use rustpin_core::{PhysicalRect, Rgba};

use crate::config::AppConfig;
use crate::floating_ui::{ButtonStyle, ButtonVariant};
use crate::icons::{draw_eye_icon, draw_file_icon, draw_folder_icon};
use crate::render::Surface;
use crate::text::{measure_text_width, TextAlign, TextRun, TextStyle};
use crate::theme::{PanelTheme, DANGER, DANGER_SOFT, SUCCESS_SOFT, SUCCESS_TEXT, WHITE};

use super::kit::{self, KitTokens};
use super::kit::{draw_button as draw_modern_button, draw_input as draw_modern_input};
use super::{
    ControlId, DropdownId, HitItem, InputId, NoticeKind, AI_PROTOCOL_OPTIONS,
    ANNO_CORNER_RADIUS_OPTIONS, ANNO_TEXT_SIZE_OPTIONS, ANNO_THICKNESS_OPTIONS,
    HISTORY_LIMIT_OPTIONS, OCR_OPTIONS, PIN_CARD_STYLE_OPTIONS, PIN_DBLCLK_OPTIONS,
    SAVE_NAME_FORMAT_OPTIONS, SETTINGS_THEME_OPTIONS, SNAP_MODE_OPTIONS, UPDATE_INTERVAL_OPTIONS,
    UPDATE_SOURCE_OPTIONS, WATERMARK_ANGLE_OPTIONS, WATERMARK_OPACITY_OPTIONS,
};

/// 输入框行右侧可选附属控件（目前仅用于 API Key 明文显示/隐藏切换）。
#[derive(Debug, Clone, Copy)]
pub(super) enum InputAccessory {
    None,
    EyeToggle { visible: bool, id: ControlId },
}

/// 路径预览控件对应的目标类型（区分目录与文件图标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PathKind {
    Folder,
    File,
}

/// 路径预览行右上角操作按钮描述。
#[derive(Debug, Clone, Copy)]
pub(super) struct PathAction {
    pub label: &'static str,
    pub id: ControlId,
    pub variant: ButtonVariant,
    pub disabled: bool,
    pub width_dp: f32,
}

/// 表单行共享上下文，消除各分页重复传递 10+ 绘图参数的样板代码。
pub(super) struct PageCtx<'a, 'b> {
    pub surface: &'a mut Surface<'b>,
    pub texts: &'a mut Vec<TextRun>,
    pub hits: &'a mut Vec<HitItem>,
    pub pt: PanelTheme,
    pub content_x: i32,
    pub content_w: i32,
    pub hovered: Option<ControlId>,
    pub open_dropdown: Option<(DropdownId, PhysicalRect)>,
    pub focused_input: Option<InputId>,
    pub toggle_anim: Option<(ControlId, f32)>,
}

impl PageCtx<'_, '_> {
    #[inline]
    pub fn scale(&self) -> f32 {
        self.pt.scale
    }

    #[inline]
    pub fn inner_x(&self) -> i32 {
        self.content_x + self.pt.card_pad_x
    }

    #[inline]
    pub fn inner_w(&self) -> i32 {
        self.content_w - self.pt.card_pad_x * 2
    }

    /// 两行式只读路径预览控件的总行高（顶部标题+按钮，底部全宽柔和预览槽）。
    pub fn path_row_height(&self) -> i32 {
        let s = self.scale();
        (8.0 * s).round() as i32
            + (32.0 * s).round() as i32
            + (8.0 * s).round() as i32
            + (34.0 * s).round() as i32
            + (22.0 * s).round() as i32
    }

    pub fn slider_row(
        &mut self,
        row_y: i32,
        label: &str,
        value_text: String,
        frac: f32,
        enabled: bool,
        id: ControlId,
    ) {
        let s = self.scale();
        let t = KitTokens::new(s, self.pt.canvas_bg.r < 128);
        let ix = self.inner_x();
        let iw = self.inner_w();
        let row_h = self.pt.row_h;
        let track_pad = t.px(10.0);
        let label_w = t.px(190.0).min(iw / 2).max(80);
        let value_w = t.px(56.0);
        let track_x = ix + label_w;
        let track_w = (iw - label_w - value_w - t.px(12.0)).max(40);
        let cy = row_y + row_h / 2;

        kit::draw_row_label(
            self.texts,
            ix,
            row_y,
            (track_x - ix - t.px(10.0)).max(40),
            label,
            enabled,
            s,
            &t,
        );
        let tw_px = measure_text_width(&value_text, TextStyle::UiRegular, s).ceil() as i32;
        let val_w = tw_px.min(value_w).max(12);
        self.texts.push(TextRun {
            x: ix + iw - val_w,
            y: cy - t.px(10.0),
            width: val_w,
            height: t.px(20.0).max(16),
            text: value_text,
            style: TextStyle::UiRegular,
            align: TextAlign::LeftEllipsis,
            color: if enabled { t.text_muted } else { t.text_dim },
        });

        kit::draw_slider_track_thumb(self.surface, track_x, track_w, cy, frac, enabled, s, &t);
        let hit_rect = PhysicalRect::new(
            track_x - track_pad,
            cy - t.px(14.0),
            (track_w + track_pad * 2) as u32,
            t.px(28.0) as u32,
        );
        self.hits.push(HitItem { id, rect: hit_rect });
        self.draw_row_divider(row_y, row_h);
    }

    pub fn draw_row_divider(&mut self, row_y: i32, row_h: i32) {
        let s = self.scale();
        let t = KitTokens::new(s, self.pt.canvas_bg.r < 128);
        kit::draw_row_divider(
            self.surface,
            self.inner_x(),
            row_y + row_h,
            self.inner_w(),
            s,
            &t,
        );
    }

    pub fn draw_section_title(&mut self, y: i32, title: &str) {
        let s = self.scale();
        let t = KitTokens::new(s, self.pt.canvas_bg.r < 128);
        kit::draw_group_title(self.texts, self.content_x, y, self.content_w, title, s, &t);
    }

    pub fn checkbox_row(
        &mut self,
        row_y: i32,
        label: &str,
        _bold: bool,
        checked: bool,
        id: ControlId,
        divider_below: bool,
    ) {
        let s = self.scale();
        let t = KitTokens::new(s, self.pt.canvas_bg.r < 128);
        let ix = self.inner_x();
        let iw = self.inner_w();
        let row_h = self.pt.row_h;
        let row_rect = PhysicalRect::new(ix, row_y, iw as u32, row_h as u32);
        let sw_w = t.px(32.0);
        let sw_h = t.px(18.0);
        let inner_r = self.content_x + self.content_w - self.pt.card_pad_x;
        kit::draw_row_label(
            self.texts,
            ix,
            row_y,
            (inner_r - sw_w - t.px(24.0) - ix).max(80),
            label,
            true,
            s,
            &t,
        );
        let frac = self
            .toggle_anim
            .and_then(|(aid, f)| if aid == id { Some(f) } else { None })
            .unwrap_or(if checked { 1.0 } else { 0.0 })
            .clamp(0.0, 1.0);
        let sx = inner_r - sw_w;
        let sy = row_y + (row_h - sw_h) / 2;
        kit::draw_toggle(
            self.surface,
            PhysicalRect::new(sx, sy, sw_w as u32, sw_h as u32),
            frac,
            s,
            &t,
        );
        self.hits.push(HitItem { id, rect: row_rect });
        if divider_below {
            self.draw_row_divider(row_y, row_h);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn dropdown_row(
        &mut self,
        row_y: i32,
        label: &str,
        val_label: &str,
        dd_id: DropdownId,
        divider_below: bool,
        hint_below: bool,
    ) {
        let s = self.scale();
        let t = KitTokens::new(s, self.pt.canvas_bg.r < 128);
        let ix = self.inner_x();
        let iw = self.inner_w();
        let row_h = self.pt.row_h;
        let inner_r = self.content_x + self.content_w - self.pt.card_pad_x;
        let dd_w = t.px(150.0).min(iw / 2).max(80);
        let dd_x = inner_r - dd_w;
        let cy = row_y + row_h / 2;
        if hint_below {
            kit::draw_row_label(
                self.texts,
                ix,
                row_y,
                (dd_x - ix - t.px(16.0)).max(60),
                label,
                true,
                s,
                &t,
            );
        } else {
            self.texts.push(TextRun {
                x: ix,
                y: cy - t.px(10.0),
                width: (dd_x - ix - t.px(16.0)).max(60),
                height: t.px(20.0).max(16),
                text: label.into(),
                style: TextStyle::UiRegular,
                align: TextAlign::Left,
                color: t.text_primary,
            });
        }
        let is_open = self.open_dropdown.is_some_and(|(id, _)| id == dd_id);
        let is_hov = self.hovered == Some(ControlId::Dropdown(dd_id));
        kit::draw_dropdown_control(
            self.surface,
            self.texts,
            inner_r,
            cy,
            val_label,
            is_hov || is_open,
            s,
            &t,
        );
        self.hits.push(HitItem {
            id: ControlId::Dropdown(dd_id),
            rect: PhysicalRect::new(dd_x, row_y, dd_w as u32, row_h as u32),
        });
        if divider_below {
            self.draw_row_divider(row_y, row_h);
        }
    }

    pub fn theme_segmented_row(&mut self, row_y: i32, current_key: &str, divider_below: bool) {
        let s = self.scale();
        let t = KitTokens::new(s, self.pt.canvas_bg.r < 128);
        let ix = self.inner_x();
        let row_h = self.pt.row_h;
        let inner_r = self.content_x + self.content_w - self.pt.card_pad_x;
        let (outer, segs) = kit::theme_segment_rects(inner_r, row_y, row_h, s);
        kit::draw_row_label(
            self.texts,
            ix,
            row_y,
            (outer.x - ix - t.px(16.0)).max(80),
            "设置窗口主题",
            true,
            s,
            &t,
        );
        let selected_idx = match current_key {
            "system" => 0,
            "dark" => 2,
            _ => 1,
        };
        let seg_ids = [
            ControlId::ThemeSegment(0),
            ControlId::ThemeSegment(1),
            ControlId::ThemeSegment(2),
        ];
        kit::draw_segmented_visual(
            self.surface,
            self.texts,
            outer,
            &segs,
            ["跟随系统", "浅色", "深色"],
            selected_idx,
            self.hovered,
            seg_ids,
            s,
            &t,
        );
        for (i, rc) in segs.iter().enumerate() {
            self.hits.push(HitItem {
                id: seg_ids[i],
                rect: *rc,
            });
        }
        if divider_below {
            self.draw_row_divider(row_y, row_h);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn action_row(
        &mut self,
        row_y: i32,
        label: &str,
        btn_label: &str,
        btn_width_dp: f32,
        variant: ButtonVariant,
        disabled: bool,
        id: ControlId,
        divider_below: bool,
        hint_below: bool,
    ) {
        let s = self.scale();
        let ix = self.inner_x();
        let btn_w = (btn_width_dp * s).round() as i32;
        let btn_x = self.content_x + self.content_w - self.pt.card_pad_x - btn_w;
        let btn_rc = PhysicalRect::new(
            btn_x,
            row_y + (self.pt.row_h - self.pt.btn_h) / 2,
            btn_w as u32,
            self.pt.btn_h as u32,
        );
        let (ty, th) = if hint_below {
            (row_y + (5.0 * s).round() as i32, (26.0 * s).round() as i32)
        } else {
            (row_y, self.pt.row_h)
        };
        self.texts.push(TextRun {
            x: ix,
            y: ty,
            width: (btn_x - ix - (12.0 * s).round() as i32).max(80),
            height: th,
            text: label.into(),
            style: TextStyle::UiRegular,
            align: TextAlign::Left,
            color: self.pt.text_primary,
        });
        draw_modern_button(
            self.surface,
            btn_rc,
            btn_label,
            ButtonStyle {
                variant,
                hovered: self.hovered == Some(id),
                disabled,
            },
            self.pt,
            self.texts,
        );
        if !disabled {
            self.hits.push(HitItem { id, rect: btn_rc });
        }
        if divider_below {
            let dh = self.pt.row_h
                + if hint_below {
                    (20.0 * s).round() as i32
                } else {
                    0
                };
            self.draw_row_divider(row_y, dh);
        }
    }

    /// 两行式只读路径预览控件：上排为标签与右侧操作按钮，下排为全宽灰底带图标的只读路径预览槽。
    #[allow(clippy::too_many_arguments)]
    pub fn path_preview_row(
        &mut self,
        row_y: i32,
        label: &str,
        kind: PathKind,
        value: &str,
        placeholder: &str,
        actions: &[PathAction],
        divider_below: bool,
    ) -> i32 {
        let s = self.scale();
        let ix = self.inner_x();
        let iw = self.inner_w();
        let top_pad = (8.0 * s).round() as i32;
        let header_h = (32.0 * s).round() as i32;
        let mid_gap = (8.0 * s).round() as i32;
        let well_h = (34.0 * s).round() as i32;
        let total_h = self.path_row_height();

        let btn_gap = (8.0 * s).round() as i32;
        let mut total_btns_w = 0i32;
        for (i, act) in actions.iter().enumerate() {
            if i > 0 {
                total_btns_w += btn_gap;
            }
            total_btns_w += (act.width_dp * s).round() as i32;
        }
        let header_y = row_y + top_pad;
        let btns_start_x = ix + iw - total_btns_w;

        self.texts.push(TextRun {
            x: ix,
            y: header_y,
            width: (btns_start_x - ix - (12.0 * s).round() as i32).max(80),
            height: header_h,
            text: label.into(),
            style: TextStyle::UiRegular,
            align: TextAlign::Left,
            color: self.pt.text_primary,
        });

        let mut bx = btns_start_x;
        for act in actions {
            let bw = (act.width_dp * s).round() as i32;
            let brc = PhysicalRect::new(bx, header_y, bw as u32, header_h as u32);
            draw_modern_button(
                self.surface,
                brc,
                act.label,
                ButtonStyle {
                    variant: act.variant,
                    hovered: self.hovered == Some(act.id),
                    disabled: act.disabled,
                },
                self.pt,
                self.texts,
            );
            if !act.disabled {
                self.hits.push(HitItem {
                    id: act.id,
                    rect: brc,
                });
            }
            bx += bw + btn_gap;
        }

        // 下排：不可编辑的柔和浅灰底路径预览槽 + 左侧文件夹/文档图标
        let well_y = header_y + header_h + mid_gap;
        let well_rc = PhysicalRect::new(ix, well_y, iw as u32, well_h as u32);
        self.surface
            .fill_rounded_rect(well_rc, self.pt.ctrl_radius, self.pt.input_bg);
        self.surface
            .stroke_rounded_rect(well_rc, self.pt.ctrl_radius, 1.0, self.pt.border);

        let trimmed = value.trim();
        let is_empty = trimmed.is_empty();
        let icon_color = if is_empty {
            self.pt.text_hint
        } else {
            self.pt.text_muted
        };
        let icon_cx = ix as f32 + 18.0 * s;
        let icon_cy = well_y as f32 + well_h as f32 * 0.5;
        match kind {
            PathKind::Folder => draw_folder_icon(self.surface, icon_cx, icon_cy, s, icon_color),
            PathKind::File => draw_file_icon(self.surface, icon_cx, icon_cy, s, icon_color),
        }

        let text_x = ix + (34.0 * s).round() as i32;
        self.texts.push(TextRun {
            x: text_x,
            y: well_y,
            width: (ix + iw - text_x - (12.0 * s).round() as i32).max(60),
            height: well_h,
            text: if is_empty {
                placeholder.to_string()
            } else {
                trimmed.to_string()
            },
            style: if is_empty {
                TextStyle::UiCaption
            } else {
                TextStyle::UiRegular
            },
            align: TextAlign::LeftEllipsis,
            color: if is_empty {
                self.pt.text_hint
            } else {
                self.pt.text_muted
            },
        });

        if divider_below {
            self.draw_row_divider(row_y, total_h);
        }
        total_h
    }

    #[allow(clippy::too_many_arguments)]
    pub fn input_row(
        &mut self,
        row_y: i32,
        label: &str,
        value: &str,
        placeholder: &str,
        masked: bool,
        inp_id: InputId,
        accessory: InputAccessory,
        divider_below: bool,
        hint_below: bool,
    ) {
        let s = self.scale();
        let ix = self.inner_x();
        let lbl_w = (150.0 * s).round() as i32;
        let (acc_w, gap) = match accessory {
            InputAccessory::None => (0, 0),
            InputAccessory::EyeToggle { .. } => {
                ((24.0 * s).round() as i32, (8.0 * s).round() as i32)
            }
        };
        let inp_w = (self.inner_w() - lbl_w - acc_w - gap).max(140);
        let inp_h = (28.0 * s).round() as i32;
        self.texts.push(TextRun {
            x: ix,
            y: if hint_below {
                row_y + (6.0 * s).round() as i32
            } else {
                row_y
            },
            width: lbl_w,
            height: if hint_below {
                (24.0 * s).round() as i32
            } else {
                self.pt.row_h
            },
            text: label.into(),
            style: TextStyle::UiRegular,
            align: TextAlign::Left,
            color: self.pt.text_primary,
        });
        let inp_rc = PhysicalRect::new(
            ix + lbl_w,
            row_y + (self.pt.row_h - inp_h) / 2,
            inp_w as u32,
            inp_h as u32,
        );
        let is_foc = self.focused_input == Some(inp_id);
        let is_hov = self.hovered == Some(ControlId::Input(inp_id));
        let display = if value.is_empty() && !is_foc {
            placeholder.to_string()
        } else if masked && !is_foc && !value.is_empty() {
            "•".repeat(value.chars().count().min(20))
        } else {
            value.to_string()
        };
        draw_modern_input(
            self.surface,
            inp_rc,
            &display,
            is_foc,
            is_hov,
            self.pt,
            self.texts,
        );
        if value.is_empty() && !is_foc {
            if let Some(last) = self.texts.last_mut() {
                last.color = self.pt.text_hint;
            }
        }
        self.hits.push(HitItem {
            id: ControlId::Input(inp_id),
            rect: inp_rc,
        });

        match accessory {
            InputAccessory::None => {}
            InputAccessory::EyeToggle { visible, id } => {
                let erc =
                    PhysicalRect::new(inp_rc.right() + gap, inp_rc.y, acc_w as u32, inp_h as u32);
                let is_hov = self.hovered == Some(id);
                let bg = if is_hov {
                    self.pt.hover_bg
                } else {
                    self.pt.input_bg
                };
                let border = if is_hov || visible {
                    self.pt.accent
                } else {
                    self.pt.control_border
                };
                self.surface.fill_rounded_rect(erc, self.pt.ctrl_radius, bg);
                self.surface
                    .stroke_rounded_rect(erc, self.pt.ctrl_radius, 1.0, border);
                draw_eye_icon(
                    self.surface,
                    erc.x as f32 + erc.width as f32 * 0.5,
                    erc.y as f32 + erc.height as f32 * 0.5,
                    s,
                    visible,
                    if visible || is_hov {
                        self.pt.accent
                    } else {
                        self.pt.text_primary
                    },
                );
                self.hits.push(HitItem { id, rect: erc });
            }
        }

        if divider_below {
            self.draw_row_divider(row_y, self.pt.row_h);
        }
    }
}

/// 顶层覆盖合成所需快照参数（供 `blit_surface_with_overlay` 回调安全读取）。
pub(super) struct OverlaySnapshot<'a> {
    pub width: i32,
    pub height: i32,
    pub side_w: i32,
    pub header_h: i32,
    pub scale: f32,
    pub breadcrumb: String,
    pub canvas_bg: Rgba,
    pub pt: PanelTheme,
    pub saved_notice: Option<(NoticeKind, String)>,
    pub scrollbar_track: Option<PhysicalRect>,
    pub scrollbar_thumb: Option<PhysicalRect>,
    pub scrollbar_alpha: f32,
    pub dragging_sb: bool,
    pub scrolled: bool,
    pub open_dropdown: Option<(DropdownId, PhysicalRect)>,
    pub hovered: Option<ControlId>,
    pub config: &'a AppConfig,
}

/// 第二阶段顶层合成：吸顶标题带、自动隐藏覆盖滚动条与悬浮下拉菜单。
pub(super) fn draw_overlay_layer(
    snap: &OverlaySnapshot<'_>,
    overlay_surface: &mut Surface<'_>,
    overlay_texts: &mut Vec<TextRun>,
    overlay_hits: &mut Vec<HitItem>,
) {
    let s = snap.scale;
    let t = KitTokens::new(s, snap.pt.canvas_bg.r < 128);
    kit::draw_title_bar(
        overlay_surface,
        overlay_texts,
        overlay_hits,
        snap.width,
        snap.side_w,
        snap.header_h,
        &snap.breadcrumb,
        snap.canvas_bg,
        s,
        &t,
        snap.hovered,
    );
    if snap.scrolled {
        overlay_surface.fill_rect(
            snap.side_w + 1,
            snap.header_h - 1,
            (snap.width - snap.side_w - 1).max(0),
            1,
            t.divider,
        );
    }
    if let Some((kind, notice)) = snap.saved_notice.as_ref() {
        let nw = (268.0 * s)
            .round()
            .min((snap.width - snap.side_w) as f32 * 0.56) as i32;
        let nh = t.px(28.0).max(22);
        let nr = PhysicalRect::new(
            snap.width - nw - t.px(112.0),
            (snap.header_h - nh) / 2,
            nw.max(80) as u32,
            nh as u32,
        );
        let (bg, fg, prefix) = match kind {
            NoticeKind::Success => (SUCCESS_SOFT, SUCCESS_TEXT, "✓"),
            NoticeKind::Warning => (DANGER_SOFT, DANGER, "!"),
        };
        overlay_surface.fill_rounded_rect(nr, nh as f32 * 0.5, bg);
        overlay_texts.push(TextRun {
            x: nr.x + t.px(10.0),
            y: nr.y,
            width: (nw - t.px(20.0)).max(40),
            height: nh,
            text: format!("{prefix} {notice}"),
            style: TextStyle::UiSmall,
            align: TextAlign::Center,
            color: fg,
        });
    }

    if snap.scrollbar_alpha > 0.01 {
        if let (Some(track), Some(thumb)) = (snap.scrollbar_track, snap.scrollbar_thumb) {
            let active_sb = snap.dragging_sb
                || matches!(
                    snap.hovered,
                    Some(ControlId::ScrollbarThumb | ControlId::ScrollbarTrack)
                );
            let col = if active_sb {
                t.scrollbar_active
            } else {
                t.scrollbar
            };
            overlay_surface.fill_rounded_rect(
                thumb,
                thumb.width as f32 * 0.5,
                kit::with_opacity(col, snap.scrollbar_alpha),
            );
            overlay_hits.push(HitItem {
                id: ControlId::ScrollbarTrack,
                rect: track,
            });
            let hit_thumb = PhysicalRect::new(
                (thumb.x - t.px(4.0)).max(0),
                thumb.y,
                ((thumb.width as i32) + t.px(8.0)) as u32,
                thumb.height,
            );
            overlay_hits.push(HitItem {
                id: ControlId::ScrollbarThumb,
                rect: hit_thumb,
            });
        }
    }

    let Some((dd_id, anchor)) = snap.open_dropdown else {
        return;
    };
    let cfg = snap.config;
    let (labels, selected_idx): (Vec<&str>, usize) = match dd_id {
        DropdownId::SettingsTheme => (
            SETTINGS_THEME_OPTIONS.iter().map(|(_, l)| *l).collect(),
            SETTINGS_THEME_OPTIONS
                .iter()
                .position(|(k, _)| *k == cfg.settings_theme)
                .unwrap_or(0),
        ),
        DropdownId::HistoryLimit => (
            HISTORY_LIMIT_OPTIONS.iter().map(|(_, l)| *l).collect(),
            HISTORY_LIMIT_OPTIONS
                .iter()
                .position(|(v, _)| *v == cfg.history_limit)
                .unwrap_or(1),
        ),
        DropdownId::SnapMode => (
            SNAP_MODE_OPTIONS.iter().map(|(_, l)| *l).collect(),
            usize::from(cfg.default_window_snap),
        ),
        DropdownId::PinCardStyle => (
            PIN_CARD_STYLE_OPTIONS.iter().map(|(_, l)| *l).collect(),
            PIN_CARD_STYLE_OPTIONS
                .iter()
                .position(|(k, _)| *k == cfg.pin_card_style)
                .unwrap_or(0),
        ),
        DropdownId::PinDoubleClick => (
            PIN_DBLCLK_OPTIONS.iter().map(|(_, l)| *l).collect(),
            PIN_DBLCLK_OPTIONS
                .iter()
                .position(|(k, _)| *k == cfg.pin_double_click)
                .unwrap_or(0),
        ),
        DropdownId::SaveNameFormat => (
            SAVE_NAME_FORMAT_OPTIONS.iter().map(|(_, l)| *l).collect(),
            SAVE_NAME_FORMAT_OPTIONS
                .iter()
                .position(|(k, _)| *k == cfg.save_name_format)
                .unwrap_or(0),
        ),
        DropdownId::AnnoThickness => (
            ANNO_THICKNESS_OPTIONS.iter().map(|(_, l)| *l).collect(),
            ANNO_THICKNESS_OPTIONS
                .iter()
                .position(|(v, _)| *v == cfg.annotation.thickness)
                .unwrap_or(2),
        ),
        DropdownId::AnnoTextSize => (
            ANNO_TEXT_SIZE_OPTIONS.iter().map(|(_, l)| *l).collect(),
            ANNO_TEXT_SIZE_OPTIONS
                .iter()
                .position(|(v, _)| *v == cfg.annotation.text_size)
                .unwrap_or(1),
        ),
        DropdownId::AnnoCornerRadius => (
            ANNO_CORNER_RADIUS_OPTIONS.iter().map(|(_, l)| *l).collect(),
            ANNO_CORNER_RADIUS_OPTIONS
                .iter()
                .position(|(v, _)| *v == cfg.annotation.shape_corner_radius)
                .unwrap_or(0),
        ),
        DropdownId::WatermarkAngle => (
            WATERMARK_ANGLE_OPTIONS.iter().map(|(_, l)| *l).collect(),
            WATERMARK_ANGLE_OPTIONS
                .iter()
                .position(|(v, _)| *v == cfg.annotation.watermark_angle)
                .unwrap_or(0),
        ),
        DropdownId::WatermarkOpacity => (
            WATERMARK_OPACITY_OPTIONS.iter().map(|(_, l)| *l).collect(),
            WATERMARK_OPACITY_OPTIONS
                .iter()
                .position(|(v, _)| *v == cfg.annotation.watermark_opacity)
                .unwrap_or(1),
        ),
        DropdownId::OcrEngine => (
            OCR_OPTIONS.iter().map(|(_, l)| *l).collect(),
            OCR_OPTIONS
                .iter()
                .position(|(k, _)| *k == cfg.ocr_engine)
                .unwrap_or(0),
        ),
        DropdownId::AiProtocol => (
            AI_PROTOCOL_OPTIONS.iter().map(|(_, l)| *l).collect(),
            AI_PROTOCOL_OPTIONS
                .iter()
                .position(|(k, _)| *k == cfg.ai_ocr_protocol)
                .unwrap_or(0),
        ),
        DropdownId::UpdateInterval => (
            UPDATE_INTERVAL_OPTIONS
                .iter()
                .map(|(_, label)| *label)
                .collect(),
            UPDATE_INTERVAL_OPTIONS
                .iter()
                .position(|(key, _)| *key == cfg.update_check_interval)
                .unwrap_or(0),
        ),
        DropdownId::UpdateSource => (
            UPDATE_SOURCE_OPTIONS
                .iter()
                .map(|(_, label)| *label)
                .collect(),
            UPDATE_SOURCE_OPTIONS
                .iter()
                .position(|(key, _)| *key == cfg.update_source)
                .unwrap_or(0),
        ),
    };

    kit::popup_options_view(
        overlay_surface,
        overlay_texts,
        overlay_hits,
        dd_id,
        &labels,
        selected_idx,
        anchor,
        snap.width,
        snap.height,
        snap.hovered,
        s,
        &t,
    );
}

/// 在圆角小色块底部绘制轻量棋盘格（用于展示半透明自定义色板颜色）。
pub(super) fn draw_mini_checkerboard(surface: &mut Surface<'_>, rect: PhysicalRect, scale: f32) {
    let cell = (4.0 * scale).round().max(3.0) as i32;
    let dark = Rgba::new(0xD4, 0xD8, 0xE2, 0xFF);
    let mut y = rect.y;
    let mut row = 0;
    while y < rect.bottom() {
        let ch = (rect.bottom() - y).min(cell);
        let mut x = rect.x;
        let mut col = 0;
        while x < rect.right() {
            let cw = (rect.right() - x).min(cell);
            let c = if (row + col) % 2 == 0 { WHITE } else { dark };
            surface.fill_rect(x, y, cw, ch, c);
            x += cell;
            col += 1;
        }
        y += cell;
        row += 1;
    }
}
