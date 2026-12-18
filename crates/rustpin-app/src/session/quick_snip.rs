//! Win+Shift+S 专用：先选操作、再框选；使用原有捕获结果处理路径。

use rustpin_core::{PhysicalPoint, PhysicalRect};

use crate::canvas::ToolKind;
use crate::theme::ToolbarTheme;

use super::{CaptureOutcome, CaptureSession, DragMode, ToolbarAction};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemSnipAction {
    Copy,
    Save,
    Pin,
    Translate,
    LongScreenshot,
    RecordScreen,
    Edit,
    Cancel,
}

impl SystemSnipAction {
    const ALL: [Self; 8] = [
        Self::Copy,
        Self::Save,
        Self::Pin,
        Self::Translate,
        Self::LongScreenshot,
        Self::RecordScreen,
        Self::Edit,
        Self::Cancel,
    ];

    /// 复用原截图工具栏的图标，不增加新的图标资源。
    pub const fn icon_action(self) -> ToolbarAction {
        match self {
            Self::Copy => ToolbarAction::Copy,
            Self::Save => ToolbarAction::Save,
            Self::Pin => ToolbarAction::Pin,
            Self::Translate => ToolbarAction::Translate,
            Self::LongScreenshot => ToolbarAction::LongScreenshot,
            Self::RecordScreen => ToolbarAction::RecordScreen,
            Self::Edit => ToolbarAction::Tool(ToolKind::Pen),
            Self::Cancel => ToolbarAction::Cancel,
        }
    }

    pub const fn tooltip_parts(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::Edit => ("编辑", &[]),
            _ => self.icon_action().tooltip_parts(),
        }
    }
}

pub(super) struct SystemSnipState {
    anchor: PhysicalPoint,
    action: SystemSnipAction,
}

pub struct SystemSnipLayout {
    pub rect: PhysicalRect,
    pub buttons: [(SystemSnipAction, PhysicalRect); 8],
    pub selected: SystemSnipAction,
}

impl SystemSnipLayout {
    pub fn action_at(&self, point: PhysicalPoint) -> Option<SystemSnipAction> {
        self.buttons
            .iter()
            .find(|(_, rect)| rect.contains(point))
            .map(|(action, _)| *action)
    }
}

impl CaptureSession {
    /// 固定在启动截图时光标所在显示器，避免跨屏移动时工具栏跳动。
    pub fn begin_system_snip(&mut self) {
        self.system_snip = Some(SystemSnipState {
            anchor: self.cursor,
            action: SystemSnipAction::Copy,
        });
        if self
            .system_snip_layout()
            .is_some_and(|bar| bar.rect.contains(self.cursor))
        {
            self.hovered_snap = None;
        }
    }

    pub fn system_snip_layout(&self) -> Option<SystemSnipLayout> {
        let state = self.system_snip.as_ref()?;
        if self.selection.is_some() || self.drag != DragMode::Idle {
            return None;
        }
        let monitor = self.monitor_for(state.anchor)?;
        let mb = monitor.bounds;
        let theme = ToolbarTheme::for_scale(monitor.scale_factor());
        let count = SystemSnipAction::ALL.len() as i32;
        let gap = theme.gap;
        let pad = theme.pad_x;
        let available =
            mb.width as i32 - 2 * theme.margin - 2 * pad - theme.grip_w - gap * (count - 1);
        let max_button = available / count;
        let button_w = theme.btn_size.min(max_button).max(1);
        let bar_w = 2 * pad + theme.grip_w + button_w * count + gap * (count - 1);
        let bar_x = mb.x + mb.width as i32 / 2 - bar_w / 2;
        let bar_y = mb.y + theme.margin;
        let rect = PhysicalRect::new(bar_x, bar_y, bar_w as u32, theme.bar_h as u32);
        let buttons = std::array::from_fn(|i| {
            (
                SystemSnipAction::ALL[i],
                PhysicalRect::new(
                    bar_x + pad + theme.grip_w + i as i32 * (button_w + gap),
                    bar_y + theme.pad_y,
                    button_w as u32,
                    theme.btn_size as u32,
                ),
            )
        });
        Some(SystemSnipLayout {
            rect,
            buttons,
            selected: state.action,
        })
    }

    pub fn choose_system_snip_action(&mut self, action: SystemSnipAction) {
        if let Some(state) = self.system_snip.as_mut() {
            if action != SystemSnipAction::Cancel {
                state.action = action;
            }
        }
    }

    /// 已有 F4 直拷继续沿用原逻辑；Win+Shift+S 按预选操作处理完成的选区。
    pub fn finish_selected_action_if_ready(&mut self) -> Option<CaptureOutcome> {
        if self.system_snip.is_none() {
            return self.finish_quick_copy_if_ready();
        }
        let rect = self.selection.filter(|rect| !rect.is_empty())?;
        let action = self.system_snip.take()?.action;
        match action {
            SystemSnipAction::Copy => Some(CaptureOutcome::CopyImage(rect)),
            SystemSnipAction::Save => Some(CaptureOutcome::SaveImage(rect)),
            SystemSnipAction::Pin => Some(CaptureOutcome::PinImage(rect)),
            SystemSnipAction::Translate => Some(CaptureOutcome::TranslateImage(rect)),
            SystemSnipAction::LongScreenshot => Some(CaptureOutcome::LongScreenshot(rect)),
            SystemSnipAction::RecordScreen => Some(CaptureOutcome::RecordScreen(rect)),
            // 恢复完整截图交互：保留选区，随后展示已有标注工具栏。
            SystemSnipAction::Edit => None,
            SystemSnipAction::Cancel => Some(CaptureOutcome::Cancelled),
        }
    }
}
