//! 现代化自绘设置中心窗口模块。
//!
//! 职责划分：
//! - `mod.rs`：窗口生命周期、Win32 消息循环、滚动条拖拽、热键录制、定时器（提示淡出与重置二次确认）、
//!   模态文件/目录浏览与配置导入导出调度，以及单行原生 `EDIT` 子类化；
//! - [`controls`]：复选框/下拉/输入框/只读路径预览公共表单控件、吸顶标题栏、现代半透明滚动条与下拉浮层绘制；
//! - [`pages`]：8 个侧边栏分页（系统、截图与贴图、标注、保存、文字识别、快捷键、配置迁移、关于）的内容布局与绘制。

mod controls;
mod kit;
mod pages;

use std::cell::RefCell;
use std::mem::size_of;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::sync::OnceLock;
use std::time::Instant;

use rustpin_core::{CapturedFrame, PhysicalPoint, PhysicalRect, Rgba};
use rustpin_ocr::{detect_local_ocr_paths, AiVisionOcrEngine};
use rustpin_platform::{
    format_hotkey, parse_hotkey, pick_file_dialog, pick_folder_dialog, save_file_dialog,
    PlatformError, MAX_EXTRA_CAPTURE_HOTKEYS,
};
use tracing::{error, info};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, ERROR_SUCCESS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW,
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_WINDOW_CORNER_PREFERENCE, DWM_SYSTEMBACKDROP_TYPE,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateCompatibleDC, CreateFontW, CreateSolidBrush, DeleteDC, DeleteObject,
    EndPaint, GetMonitorInfoW, GetTextFaceW, InvalidateRect, MonitorFromWindow, ScreenToClient,
    SelectObject, SetBkColor, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DEFAULT_PITCH, FF_DONTCARE, FW_NORMAL, HBRUSH, HDC, HFONT, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::Controls::{
    BeginBufferedPaint, BufferedPaintSetAlpha, EndBufferedPaint, BPBF_TOPDOWNDIB, MARGINS,
};
use windows::Win32::UI::Input::Ime::ImmGetVirtualKey;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, MapVirtualKeyW, ReleaseCapture, SetCapture, SetFocus, MAPVK_VSC_TO_VK, VK_CONTROL,
    VK_ESCAPE, VK_MENU, VK_PROCESSKEY, VK_RETURN, VK_SHIFT, VK_SNAPSHOT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, CreateWindowExW, DefWindowProcW, GetClientRect, GetParent, GetSystemMetrics,
    GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, IsZoomed, KillTimer, MessageBoxW,
    MoveWindow, PostMessageW, PostQuitMessage, RegisterClassW, SendMessageW, SetForegroundWindow,
    SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, CS_HREDRAW, CS_VREDRAW,
    EN_CHANGE, EN_KILLFOCUS, ES_AUTOHSCROLL, GWLP_USERDATA, GWLP_WNDPROC, GWL_STYLE, HTBOTTOM,
    HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTMAXBUTTON, HTMINBUTTON, HTRIGHT,
    HTTOP, HTTOPLEFT, HTTOPRIGHT, IDYES, MB_ICONWARNING, MB_YESNO, MINMAXINFO, SM_CXSCREEN,
    SM_CYSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE,
    SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, WM_CHAR, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT,
    WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_GETMINMAXINFO, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCACTIVATE, WM_NCCALCSIZE,
    WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_PAINT, WM_SETCURSOR, WM_SETFONT,
    WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_USER, WNDCLASSW, WNDPROC, WS_CAPTION,
    WS_CHILD, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use crate::canvas::COLOR_PALETTE;
use crate::config::{apply_auto_start, AnnotationPrefs, AppConfig, DataDirSwitchOutcome};
use crate::floating_ui::{
    apply_cursor, apply_window_app_icon, mouse_point, track_mouse_leave, window_scale_factor,
    CursorKind, WM_MOUSELEAVE,
};
use crate::icons::{draw_settings_icon, SettingsIconKind};
use crate::render::Surface;
use crate::text::{FontSet, TextAlign, TextRun, TextStyle};
use crate::theme::{PanelTheme, WHITE};
use crate::updater::{
    cached_available_update, check_latest_release, download_and_install,
    set_cached_available_update, sync_cached_from_check_result, DownloadProgress, ReleaseCheck,
    UpdateCheckResult, UpdateSource, UpdateSourcePref,
};

use self::controls::{draw_overlay_layer, OverlaySnapshot, PageCtx};
use self::pages::{render_active_tab, TabView};

const SETTINGS_CLASS: windows::core::PCWSTR = w!("RustPin.SettingsWindow");
const WM_AI_TEST_DONE: u32 = WM_USER + 61;
/// 设置页内检查更新导致新版本状态变化时，通知主控制器刷新托盘提示。
pub const WM_UPDATE_STATE_CHANGED: u32 = WM_USER + 142;
pub const WM_SETTINGS_UPDATE_CHECKED: u32 = WM_USER + 218;
const TIMER_UPDATE: usize = 103;
const EM_SETSEL: u32 = 0x00B1;
const EM_SETCUEBANNER: u32 = WM_USER + 1;
const EM_SETPASSWORDCHAR: u32 = 0x00CC;
const TIMER_NOTICE_HIDE: usize = 101;
const TIMER_RESET_CONFIRM: usize = 102;
const TIMER_SEARCH_HIGHLIGHT: usize = 104;
const TIMER_TOGGLE_ANIM: usize = 105;
const TIMER_SCROLLBAR: usize = 106;
const NOTICE_DURATION_MS: u32 = 3500;
const RESET_CONFIRM_DURATION_MS: u32 = 3500;
const UPDATE_BADGE_RED: Rgba = Rgba::new(0xEF, 0x44, 0x44, 0xFF);

pub(super) const UPDATE_INTERVAL_OPTIONS: [(&str, &str); 3] =
    [("daily", "每天"), ("weekly", "每周"), ("manual", "仅手动")];

pub(super) const UPDATE_SOURCE_OPTIONS: [(&str, &str); 1] = [("fork", "GitHub（Fork）")];

pub(super) const SETTINGS_THEME_OPTIONS: [(&str, &str); 3] =
    [("dark", "深色"), ("light", "浅色"), ("system", "跟随系统")];

enum UpdateEvent {
    Checked(ReleaseCheck),
    Progress(DownloadProgress),
    Installed(Result<(), String>),
}

pub(super) const AI_PROTOCOL_OPTIONS: [(&str, &str); 3] = [
    ("openai", "OpenAI 兼容协议（/chat/completions）"),
    ("ollama", "Ollama 原生协议（/api/chat）"),
    ("anthropic", "Anthropic 协议（/v1/messages）"),
];

pub(super) const HISTORY_LIMIT_OPTIONS: [(usize, &str); 4] = [
    (20, "保留 20 条"),
    (50, "保留 50 条（推荐）"),
    (100, "保留 100 条"),
    (200, "保留 200 条"),
];

pub(super) const SNAP_MODE_OPTIONS: [(bool, &str); 2] = [
    (false, "智能最小 UI 元素（推荐）"),
    (true, "仅检测顶层窗口"),
];

pub(super) const PIN_CARD_STYLE_OPTIONS: [(&str, &str); 2] = [
    ("elevated", "主题色光晕（推荐）"),
    ("minimal", "极简柔和灰影"),
];

pub(super) const PIN_DBLCLK_OPTIONS: [(&str, &str); 3] = [
    ("close", "关闭贴图（默认）"),
    ("reset", "还原 100% 原始尺寸"),
    ("none", "无动作"),
];

pub(super) const SAVE_NAME_FORMAT_OPTIONS: [(&str, &str); 2] = [
    ("datetime", "日期时间（2026-12-12_01-32-00）"),
    ("timestamp", "Unix 时间戳（1733900000）"),
];

pub(super) const ANNO_THICKNESS_OPTIONS: [(u32, &str); 5] = [
    (2, "2 px（极细）"),
    (4, "4 px（偏细）"),
    (6, "6 px（推荐）"),
    (10, "10 px（偏粗）"),
    (16, "16 px（醒目）"),
];

pub(super) const ANNO_TEXT_SIZE_OPTIONS: [(u32, &str); 5] = [
    (16, "16 px"),
    (22, "22 px"),
    (36, "36 px"),
    (50, "50 px（默认）"),
    (64, "64 px"),
];

pub(super) const ANNO_CORNER_RADIUS_OPTIONS: [(u32, &str); 4] = [
    (0, "0 px（直角）"),
    (6, "6 px（微圆角）"),
    (12, "12 px（柔圆角）"),
    (24, "24 px（大圆角）"),
];

pub(super) const WATERMARK_ANGLE_OPTIONS: [(i32, &str); 4] = [
    (-30, "-30°（推荐）"),
    (-45, "-45°"),
    (0, "0°（水平）"),
    (30, "30°"),
];

pub(super) const WATERMARK_OPACITY_OPTIONS: [(u8, &str); 4] = [
    (15, "15%（极淡）"),
    (28, "28%（推荐）"),
    (45, "45%（适中）"),
    (65, "65%（清晰）"),
];

pub(super) const OCR_OPTIONS: [(&str, &str); 4] = [
    ("local", "本地 OCR（默认）"),
    ("windows", "Windows 原生 OCR"),
    ("pp_ocr", "PP-OCR 离线引擎"),
    ("ai", "AI 多模态 OCR"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NoticeKind {
    Success,
    Warning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsTab {
    System,
    Capture,
    Annotation,
    Save,
    Ocr,
    Shortcuts,
    About,
}

impl SettingsTab {
    const ALL: [Self; 7] = [
        Self::System,
        Self::Capture,
        Self::Annotation,
        Self::Save,
        Self::Ocr,
        Self::Shortcuts,
        Self::About,
    ];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::System => "通用",
            Self::Capture => "截图与贴图",
            Self::Annotation => "标注",
            Self::Save => "保存与数据",
            Self::Ocr => "文字识别",
            Self::Shortcuts => "快捷键",
            Self::About => "关于与更新",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DropdownId {
    #[allow(dead_code)]
    SettingsTheme,
    UpdateInterval,
    UpdateSource,
    HistoryLimit,
    SnapMode,
    PinCardStyle,
    PinDoubleClick,
    SaveNameFormat,
    AnnoThickness,
    AnnoTextSize,
    AnnoCornerRadius,
    WatermarkAngle,
    WatermarkOpacity,
    OcrEngine,
    AiProtocol,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InputId {
    FilePrefix,
    WatermarkText,
    AiOcrEndpoint,
    AiOcrModel,
    AiOcrApiKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PathField {
    SaveDir,
    LocalOcrBridge,
    LocalOcrExe,
    LocalOcrDir,
    PpOcrWorker,
    PpOcrModels,
}

#[derive(Debug, Clone, Default)]
pub struct ActiveHotkeys {
    pub system_snip: bool,
    pub capture: String,
    pub capture_extra: Vec<Option<String>>,
    pub quick_copy: Option<String>,
    pub delayed_capture: Option<String>,
    pub pin: Option<String>,
    pub toggle_pins: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HotkeyTarget {
    Capture,
    CaptureExtra(usize),
    NewCaptureExtra,
    QuickCopy,
    DelayedCapture,
    Pin,
    TogglePins,
    RecordStop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SliderId {
    LensMax,
    Elasticity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlId {
    WinMin,
    WinMax,
    WinClose,
    SearchResult(usize),
    Tab(SettingsTab),
    ResetDefaults,
    CheckAutoStart,
    CheckStartupNotification,
    CheckAutoSave,
    CheckShowGuide,
    CheckUiAnimation,
    CheckGlassEffect,
    CheckSettingsTranslucent,
    Slider(SliderId),
    CheckPinTopmost,
    CheckTextOutline,
    CheckOcrFallback,
    Dropdown(DropdownId),
    ThemeSegment(usize),
    DropdownOption(DropdownId, usize),
    Input(InputId),
    BrowseFolder(PathField),
    BrowseFile(PathField),
    ClearPath(PathField),
    BrowseDataDir,
    ResetDataDir,
    ToggleAiKeyVisibility,
    RecordHotkey(HotkeyTarget),
    ResetHotkey(HotkeyTarget),
    AddCaptureHotkey,
    RemoveCaptureHotkey(usize),
    ResetPalette,
    ResetAnnotationPrefs,
    ExportConfig,
    ImportConfig,
    ExportLog,
    OpenConfigDir,
    OpenSaveDir,
    OpenRepository,
    OpenIssue,
    AutoDetectLocalOcr,
    TestAiOcr,
    CheckUpdate,
    ScrollbarTrack,
    ScrollbarThumb,
}

fn input_field_mut(cfg: &mut AppConfig, id: InputId) -> &mut String {
    match id {
        InputId::FilePrefix => &mut cfg.file_prefix,
        InputId::WatermarkText => &mut cfg.annotation.watermark_text,
        InputId::AiOcrEndpoint => &mut cfg.ai_ocr_endpoint,
        InputId::AiOcrModel => &mut cfg.ai_ocr_model,
        InputId::AiOcrApiKey => &mut cfg.ai_ocr_api_key,
    }
}

fn path_field_mut(cfg: &mut AppConfig, field: PathField) -> &mut String {
    match field {
        PathField::SaveDir => &mut cfg.save_dir,
        PathField::LocalOcrBridge => &mut cfg.local_ocr_bridge,
        PathField::LocalOcrExe => &mut cfg.local_ocr_exe,
        PathField::LocalOcrDir => &mut cfg.local_ocr_dir,
        PathField::PpOcrWorker => &mut cfg.pp_ocr_worker,
        PathField::PpOcrModels => &mut cfg.pp_ocr_models,
    }
}

enum ModalDialogAction {
    CheckOrInstallUpdate {
        installing: bool,
    },
    BrowseFolder {
        field: PathField,
        title: &'static str,
        initial: Option<PathBuf>,
    },
    BrowseFile {
        field: PathField,
        title: &'static str,
        filter: &'static str,
        initial: Option<PathBuf>,
    },
    BrowseDataDir {
        initial: Option<PathBuf>,
    },
    ResetDataDir,
    ExportConfig {
        toml: String,
    },
    ImportConfig,
    ExportLog {
        config: Box<AppConfig>,
    },
}

#[derive(Clone, Copy)]
pub(super) struct HitItem {
    pub id: ControlId,
    pub rect: PhysicalRect,
}

fn settings_font_family() -> &'static str {
    static FAMILY: OnceLock<String> = OnceLock::new();
    FAMILY.get_or_init(|| {
        let wide: Vec<u16> = "Segoe UI Variable Text"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let hf = CreateFontW(
                -18,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                CLEARTYPE_QUALITY.0 as u32,
                (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                PCWSTR(wide.as_ptr()),
            );
            if hf.0.is_null() {
                return "Segoe UI".to_string();
            }
            let hdc = CreateCompatibleDC(HDC::default());
            if hdc.0.is_null() {
                let _ = DeleteObject(hf);
                return "Segoe UI".to_string();
            }
            let prev = SelectObject(hdc, hf);
            let mut buf = [0u16; 64];
            let n = GetTextFaceW(hdc, Some(&mut buf));
            SelectObject(hdc, prev);
            let _ = DeleteObject(hf);
            let _ = DeleteDC(hdc);
            let face = String::from_utf16_lossy(&buf[..n as usize]);
            if face.contains("Segoe UI Variable") {
                "Segoe UI Variable Text".to_string()
            } else {
                "Segoe UI".to_string()
            }
        }
    })
}

fn create_edit_font(scale: f32) -> HFONT {
    let wide: Vec<u16> = settings_font_family()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        CreateFontW(
            -(13.0 * scale).round() as i32,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR(wide.as_ptr()),
        )
    }
}

fn system_apps_light_theme() -> bool {
    unsafe {
        let mut val: u32 = 1;
        let mut size: u32 = 4;
        let st = RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut val as *mut u32).cast()),
            Some(&mut size),
        );
        if st == ERROR_SUCCESS {
            val != 0
        } else {
            false
        }
    }
}

fn settings_dark_mode(mode: &str) -> bool {
    match mode {
        "light" => false,
        "system" => !system_apps_light_theme(),
        _ => true,
    }
}

fn settings_panel_theme(scale: f32, cfg: &AppConfig) -> PanelTheme {
    kit::KitTokens::new(scale, settings_dark_mode(&cfg.settings_theme)).to_panel_theme()
}

fn colorref_of(c: Rgba) -> COLORREF {
    COLORREF(u32::from(c.r) | (u32::from(c.g) << 8) | (u32::from(c.b) << 16))
}

fn search_box_rect(scale: f32) -> PhysicalRect {
    kit::search_box_rect(scale, (200.0 * scale).round() as i32)
}

fn search_edit_inner_rect(scale: f32) -> PhysicalRect {
    kit::search_box_inner_rect(scale, (200.0 * scale).round() as i32)
}

pub(super) const SEARCH_CATALOG: &[(SettingsTab, &str, &str, ControlId)] = &[
    (
        SettingsTab::System,
        "开机自动启动",
        "登录后台自动运行 启动 自启",
        ControlId::CheckAutoStart,
    ),
    (
        SettingsTab::System,
        "启动时显示通知",
        "启动完成后托盘就绪提示 通知",
        ControlId::CheckStartupNotification,
    ),
    (
        SettingsTab::System,
        "毛玻璃效果（截图工具栏）",
        "模糊 半透明 毛玻璃 截图工具栏 背景",
        ControlId::CheckGlassEffect,
    ),
    (
        SettingsTab::System,
        "界面弹簧动画",
        "Q 弹 弹性 动画 回弹 动效",
        ControlId::CheckUiAnimation,
    ),
    (
        SettingsTab::System,
        "顶栏放大幅度",
        "指针滑过图标放大 透镜 lens",
        ControlId::Slider(SliderId::LensMax),
    ),
    (
        SettingsTab::System,
        "顶栏弹性",
        "回弹 阻尼 Q 弹",
        ControlId::Slider(SliderId::Elasticity),
    ),
    (
        SettingsTab::System,
        "设置窗口主题",
        "深色 浅色 跟随系统 外观 配色 暗黑",
        ControlId::ThemeSegment(0),
    ),
    (
        SettingsTab::Capture,
        "默认元素吸附模式",
        "窗口 最小 UI 元素 吸附 截图",
        ControlId::Dropdown(DropdownId::SnapMode),
    ),
    (
        SettingsTab::Capture,
        "显示快捷键提示卡",
        "快捷键提示 说明卡 截图交互",
        ControlId::CheckShowGuide,
    ),
    (
        SettingsTab::Capture,
        "贴图边框与光晕",
        "主题色光晕 极简灰影 贴图边框",
        ControlId::Dropdown(DropdownId::PinCardStyle),
    ),
    (
        SettingsTab::Capture,
        "双击贴图操作",
        "关闭 还原 双击行为 贴图",
        ControlId::Dropdown(DropdownId::PinDoubleClick),
    ),
    (
        SettingsTab::Capture,
        "新建贴图默认置顶",
        "置顶 桌面贴图 总在最前",
        ControlId::CheckPinTopmost,
    ),
    (
        SettingsTab::Annotation,
        "默认线宽",
        "画笔 粗细 标注 线宽",
        ControlId::Dropdown(DropdownId::AnnoThickness),
    ),
    (
        SettingsTab::Annotation,
        "默认文本字号",
        "字号 文字大小 标注",
        ControlId::Dropdown(DropdownId::AnnoTextSize),
    ),
    (
        SettingsTab::Annotation,
        "矩形默认圆角",
        "圆角 直角 矩形",
        ControlId::Dropdown(DropdownId::AnnoCornerRadius),
    ),
    (
        SettingsTab::Annotation,
        "文本抗锯齿描边",
        "描边 文字抗锯齿 标注",
        ControlId::CheckTextOutline,
    ),
    (
        SettingsTab::Annotation,
        "默认水印文案",
        "平铺 水印 文字",
        ControlId::Input(InputId::WatermarkText),
    ),
    (
        SettingsTab::Annotation,
        "水印倾斜角度",
        "水印 角度 平铺",
        ControlId::Dropdown(DropdownId::WatermarkAngle),
    ),
    (
        SettingsTab::Annotation,
        "水印不透明度",
        "水印 透明度 浓度",
        ControlId::Dropdown(DropdownId::WatermarkOpacity),
    ),
    (
        SettingsTab::Annotation,
        "恢复标注默认参数",
        "重置 标注偏好 默认参数",
        ControlId::ResetAnnotationPrefs,
    ),
    (
        SettingsTab::Save,
        "自动保存截图",
        "截图自动保存 保存规则",
        ControlId::CheckAutoSave,
    ),
    (
        SettingsTab::Save,
        "默认保存目录",
        "截图目录 文件夹 保存位置",
        ControlId::BrowseFolder(PathField::SaveDir),
    ),
    (
        SettingsTab::Save,
        "文件命名格式",
        "日期时间 Unix 时间戳 文件名",
        ControlId::Dropdown(DropdownId::SaveNameFormat),
    ),
    (
        SettingsTab::Save,
        "文件名前缀",
        "前缀 命名",
        ControlId::Input(InputId::FilePrefix),
    ),
    (
        SettingsTab::Save,
        "截图历史保留条数",
        "历史记录 条数 保存历史",
        ControlId::Dropdown(DropdownId::HistoryLimit),
    ),
    (
        SettingsTab::Save,
        "配置与数据目录",
        "数据目录 迁移 存储位置",
        ControlId::BrowseDataDir,
    ),
    (
        SettingsTab::Save,
        "导出当前配置",
        "备份 配置导出",
        ControlId::ExportConfig,
    ),
    (
        SettingsTab::Save,
        "导入配置文件",
        "恢复 配置导入",
        ControlId::ImportConfig,
    ),
    (
        SettingsTab::Ocr,
        "默认识别引擎",
        "OCR 本地 微软 PP-OCR AI 引擎",
        ControlId::Dropdown(DropdownId::OcrEngine),
    ),
    (
        SettingsTab::Ocr,
        "不可用时回退系统 OCR",
        "回退 Windows OCR 识别失败",
        ControlId::CheckOcrFallback,
    ),
    (
        SettingsTab::Ocr,
        "桥接程序路径",
        "本地 OCR 路径 高级",
        ControlId::BrowseFile(PathField::LocalOcrBridge),
    ),
    (
        SettingsTab::Ocr,
        "OCR 组件路径",
        "本地 OCR 路径 高级",
        ControlId::BrowseFile(PathField::LocalOcrExe),
    ),
    (
        SettingsTab::Ocr,
        "运行库目录",
        "本地 OCR 目录 高级",
        ControlId::BrowseFolder(PathField::LocalOcrDir),
    ),
    (
        SettingsTab::Ocr,
        "接口协议",
        "OpenAI Ollama Anthropic 协议",
        ControlId::Dropdown(DropdownId::AiProtocol),
    ),
    (
        SettingsTab::Ocr,
        "API Endpoint",
        "接口地址 端点 AI OCR",
        ControlId::Input(InputId::AiOcrEndpoint),
    ),
    (
        SettingsTab::Ocr,
        "视觉模型名称",
        "模型 model AI",
        ControlId::Input(InputId::AiOcrModel),
    ),
    (
        SettingsTab::Ocr,
        "API Key",
        "密钥 令牌 token 秘钥",
        ControlId::Input(InputId::AiOcrApiKey),
    ),
    (
        SettingsTab::Shortcuts,
        "全局截图快捷键",
        "热键 快捷键 截图 录制 自定义",
        ControlId::RecordHotkey(HotkeyTarget::Capture),
    ),
    (
        SettingsTab::Shortcuts,
        "贴图快捷键",
        "快捷键 贴图 置顶切换 热键",
        ControlId::RecordHotkey(HotkeyTarget::Pin),
    ),
    (
        SettingsTab::About,
        "自动检查更新",
        "更新 检查频率 新版本",
        ControlId::Dropdown(DropdownId::UpdateInterval),
    ),
    (
        SettingsTab::About,
        "更新源",
        "GitHub 更新来源 版本",
        ControlId::Dropdown(DropdownId::UpdateSource),
    ),
    (
        SettingsTab::About,
        "导出诊断日志",
        "日志 诊断 反馈",
        ControlId::ExportLog,
    ),
    (
        SettingsTab::About,
        "打开配置目录",
        "目录 诊断 配置",
        ControlId::OpenConfigDir,
    ),
    (
        SettingsTab::System,
        "设置窗口半透明",
        "设置窗口 半透明 模糊 亚克力 Acrylic 背景",
        ControlId::CheckSettingsTranslucent,
    ),
];

struct SettingsState {
    hwnd: HWND,
    inline_edit: HWND,
    search_edit: HWND,
    edit_brush: HBRUSH,
    edit_brush_dark: Option<bool>,
    search_brush: HBRUSH,
    search_query: String,
    search_focused: bool,
    mouse_pos: PhysicalPoint,
    last_scroll_at: Option<Instant>,
    highlight_row: Option<(ControlId, Instant)>,
    pending_scroll_to: Option<ControlId>,
    toggle_anim: Option<(ControlId, bool, Instant)>,
    inline_edit_font: HFONT,
    syncing_edit: bool,
    scale: f32,
    width: i32,
    height: i32,
    fonts: FontSet,
    bgra: Vec<u8>,
    config: AppConfig,
    active_hotkeys: ActiveHotkeys,
    recording_hotkey: Option<HotkeyTarget>,
    tab: SettingsTab,
    scroll_y: i32,
    max_scroll: i32,
    scrollbar_track: Option<PhysicalRect>,
    scrollbar_thumb: Option<PhysicalRect>,
    dragging_scrollbar: Option<(i32, i32)>,
    dragging_slider: Option<(SliderId, i32, i32)>,
    acrylic_active: bool,
    acrylic_synced_cfg: Option<bool>,
    hovered: Option<ControlId>,
    open_dropdown: Option<(DropdownId, PhysicalRect)>,
    focused_input: Option<InputId>,
    tracking: bool,
    confirm_reset: bool,
    show_ai_api_key: bool,
    saved_notice: Option<(NoticeKind, String)>,
    ai_testing: bool,
    ai_test_status: Option<(bool, String)>,
    update_checking: bool,
    update_status: Option<(bool, String, Option<String>)>,
    update_available: Option<(String, UpdateSource)>,
    update_installing: bool,
    download_progress: Option<DownloadProgress>,
    update_events: Option<Receiver<UpdateEvent>>,
    hits: Vec<HitItem>,
    on_saved: Box<dyn Fn(AppConfig) -> (ActiveHotkeys, Option<String>)>,
}

thread_local! {
    static SETTINGS_WIN: RefCell<Option<SettingsState>> = const { RefCell::new(None) };
    static CONTROLLER_HWND: RefCell<HWND> = const { RefCell::new(HWND(std::ptr::null_mut())) };
}

/// 绑定主控制器窗口句柄，用于更新状态变更后同步刷新托盘提示。
pub fn set_controller_hwnd(hwnd: HWND) {
    CONTROLLER_HWND.with(|slot| *slot.borrow_mut() = hwnd);
}

fn notify_controller_update_state() {
    let target = CONTROLLER_HWND.with(|slot| *slot.borrow());
    if !target.0.is_null() {
        unsafe {
            let _ = PostMessageW(target, WM_UPDATE_STATE_CHANGED, WPARAM(0), LPARAM(0));
        }
    }
}

/// 后台静默发现新版本后，若设置窗口已打开，立刻同步红点与“关于”页提示。
pub fn refresh_update_badge() {
    let cached = cached_available_update();
    let hwnd_opt = SETTINGS_WIN.with(|slot| {
        let mut guard = slot.borrow_mut();
        let st = guard.as_mut()?;
        if !st.update_checking && !st.update_installing {
            if st.config.auto_check_update {
                if let Some(info) = cached {
                    st.update_available = Some((info.latest.clone(), info.source));
                    if st.update_status.is_none() {
                        st.update_status = Some((
                            true,
                            format!(
                                "发现新版本 {}（{}），点击右侧按钮一键更新",
                                info.latest,
                                info.source.label()
                            ),
                            Some(info.url),
                        ));
                    }
                } else {
                    st.update_available = None;
                }
            } else {
                st.update_available = None;
            }
        }
        Some(st.hwnd)
    });
    if let Some(hwnd) = hwnd_opt {
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// 当用户在托盘菜单中忽略或关闭更新提醒时，若设置窗口已打开则同步刷新配置与红点。
pub fn sync_external_update_prefs(auto_check_update: bool, ignored_version: &str) {
    let hwnd_opt = SETTINGS_WIN.with(|slot| {
        let mut guard = slot.borrow_mut();
        let st = guard.as_mut()?;
        st.config.auto_check_update = auto_check_update;
        st.config.ignored_update_version = ignored_version.to_string();
        st.config.skipped_version = ignored_version.to_string();
        if !auto_check_update {
            st.config.update_check_interval = "manual".into();
        }
        if !st.update_checking && !st.update_installing {
            st.update_available = None;
            st.update_status = None;
        }
        Some(st.hwnd)
    });
    if let Some(hwnd) = hwnd_opt {
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// 由主线程同步后台检查元数据，避免设置页的旧副本覆盖新时间戳。
pub fn sync_update_metadata(config: &AppConfig) {
    SETTINGS_WIN.with(|slot| {
        if let Ok(mut g) = slot.try_borrow_mut() {
            if let Some(st) = g.as_mut() {
                if st.config.update_source == config.update_source {
                    st.config.copy_update_metadata(config);
                }
            }
        }
    });
}

pub fn update_is_busy() -> bool {
    SETTINGS_WIN.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|st| st.update_checking || st.update_installing)
    })
}

/// 当前设置中心窗口是否处于打开状态。
pub fn is_open() -> bool {
    SETTINGS_WIN.with(|slot| slot.borrow().is_some())
}

/// 当前设置中心是否正在录制全局快捷键。
pub fn is_recording_hotkey() -> bool {
    SETTINGS_WIN.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|st| st.recording_hotkey.is_some())
    })
}

/// 打开或前置统一主题自绘的现代化设置中心窗口。
pub fn open_settings_window(
    current: &AppConfig,
    active_hotkeys: ActiveHotkeys,
    on_saved: impl Fn(AppConfig) -> (ActiveHotkeys, Option<String>) + 'static,
) -> Result<(), PlatformError> {
    open_settings_window_inner(current, active_hotkeys, None, false, on_saved)
}

/// 打开设置中心并直接定位至“关于”页；`auto_start_update = true` 时立即开始一键下载更新。
pub fn open_settings_about(
    current: &AppConfig,
    active_hotkeys: ActiveHotkeys,
    auto_start_update: bool,
    on_saved: impl Fn(AppConfig) -> (ActiveHotkeys, Option<String>) + 'static,
) -> Result<(), PlatformError> {
    open_settings_window_inner(
        current,
        active_hotkeys,
        Some(SettingsTab::About),
        auto_start_update,
        on_saved,
    )
}

fn open_settings_window_inner(
    current: &AppConfig,
    active_hotkeys: ActiveHotkeys,
    initial_tab: Option<SettingsTab>,
    auto_start_update: bool,
    on_saved: impl Fn(AppConfig) -> (ActiveHotkeys, Option<String>) + 'static,
) -> Result<(), PlatformError> {
    let existing = SETTINGS_WIN.with(|s| s.borrow().as_ref().map(|st| st.hwnd));
    if let Some(hwnd) = existing {
        SETTINGS_WIN.with(|s| {
            if let Some(st) = s.borrow_mut().as_mut() {
                st.config = current.clone();
                st.active_hotkeys = active_hotkeys;
                st.recording_hotkey = None;
                st.confirm_reset = false;
                st.saved_notice = None;
                if let Some(tab) = initial_tab {
                    st.tab = tab;
                    st.scroll_y = 0;
                    st.open_dropdown = None;
                }
                sync_cached_update_into_state(st);
                if auto_start_update {
                    start_check_or_install_update(hwnd, st);
                }
            }
        });
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
        }
        return Ok(());
    }

    let hinst = unsafe { GetModuleHandleW(None)? };
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(settings_wnd_proc),
        hInstance: hinst.into(),
        lpszClassName: SETTINGS_CLASS,
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&wc);
    }

    let sx = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let sy = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let scale = window_scale_factor(HWND::default());
    let win_w = ((800.0 * scale).round() as i32).min(sx - 64).max(720);
    let win_h = ((560.0 * scale).round() as i32).min(sy - 80).max(520);
    let x = ((sx - win_w) / 2).max(16);
    let y = ((sy - win_h) / 2).max(16);

    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            SETTINGS_CLASS,
            w!("RustPin 配置"),
            windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
                WS_OVERLAPPEDWINDOW.0 & !WS_CAPTION.0,
            ) | WS_CLIPCHILDREN
                | WS_VISIBLE,
            x,
            y,
            win_w,
            win_h,
            None,
            None,
            hinst,
            None,
        )?
    };
    unsafe {
        let cur_style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        SetWindowLongPtrW(hwnd, GWL_STYLE, cur_style & !(WS_CAPTION.0 as isize));
        let _ = SetWindowPos(
            hwnd,
            HWND::default(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
    apply_window_app_icon(hwnd);
    unsafe {
        let pref: u32 = 2;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&pref as *const u32).cast(),
            size_of::<u32>() as u32,
        );
    }

    let scale = window_scale_factor(hwnd);
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let cw = (rc.right - rc.left).max(1);
    let ch = (rc.bottom - rc.top).max(1);

    let inline_edit_font = create_edit_font(scale);
    let (inline_edit, _) = unsafe {
        let edit_style =
            WS_CHILD | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32);
        let ed = CreateWindowExW(
            Default::default(),
            w!("EDIT"),
            w!(""),
            edit_style,
            0,
            0,
            100,
            24,
            hwnd,
            None,
            hinst,
            None,
        )?;
        SendMessageW(
            ed,
            WM_SETFONT,
            WPARAM(inline_edit_font.0 as usize),
            LPARAM(1),
        );
        let orig_proc = SetWindowLongPtrW(ed, GWLP_WNDPROC, inline_edit_proc as *const () as isize);
        SetWindowLongPtrW(ed, GWLP_USERDATA, orig_proc);
        (ed, inline_edit_font)
    };

    let search_edit = unsafe {
        let sb = search_edit_inner_rect(scale);
        let edit_style =
            WS_CHILD | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32);
        let sed = CreateWindowExW(
            Default::default(),
            w!("EDIT"),
            w!(""),
            edit_style,
            sb.x,
            sb.y,
            sb.width as i32,
            sb.height as i32,
            hwnd,
            None,
            hinst,
            None,
        )?;
        SendMessageW(
            sed,
            WM_SETFONT,
            WPARAM(inline_edit_font.0 as usize),
            LPARAM(1),
        );
        let mut cue: Vec<u16> = "搜索设置"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let _ = SendMessageW(
            sed,
            EM_SETCUEBANNER,
            WPARAM(1),
            LPARAM(cue.as_mut_ptr() as isize),
        );
        let orig_sed = SetWindowLongPtrW(sed, GWLP_WNDPROC, inline_edit_proc as *const () as isize);
        SetWindowLongPtrW(sed, GWLP_USERDATA, orig_sed);
        let _ = ShowWindow(sed, SW_HIDE);
        sed
    };

    SETTINGS_WIN.with(|slot| {
        *slot.borrow_mut() = Some(SettingsState {
            hwnd,
            inline_edit,
            search_edit,
            edit_brush: HBRUSH::default(),
            edit_brush_dark: None,
            search_brush: HBRUSH::default(),
            search_query: String::new(),
            search_focused: false,
            mouse_pos: PhysicalPoint::new(-10000, -10000),
            last_scroll_at: None,
            highlight_row: None,
            pending_scroll_to: None,
            toggle_anim: None,
            inline_edit_font,
            syncing_edit: false,
            scale,
            width: cw,
            height: ch,
            fonts: FontSet::new_ui_family(scale, settings_font_family()),
            bgra: vec![0u8; (cw as usize) * (ch as usize) * 4],
            config: current.clone(),
            active_hotkeys,
            recording_hotkey: None,
            tab: initial_tab.unwrap_or(SettingsTab::System),
            scroll_y: 0,
            max_scroll: 0,
            scrollbar_track: None,
            scrollbar_thumb: None,
            dragging_scrollbar: None,
            dragging_slider: None,
            acrylic_active: false,
            acrylic_synced_cfg: None,
            hovered: None,
            open_dropdown: None,
            focused_input: None,
            tracking: false,
            confirm_reset: false,
            show_ai_api_key: false,
            saved_notice: None,
            ai_testing: false,
            ai_test_status: None,
            update_checking: false,
            update_status: None,
            update_available: None,
            update_installing: false,
            download_progress: None,
            update_events: None,
            hits: Vec::with_capacity(36),
            on_saved: Box::new(on_saved),
        });
        if let Some(st) = slot.borrow_mut().as_mut() {
            sync_cached_update_into_state(st);
            if auto_start_update {
                start_check_or_install_update(hwnd, st);
            }
        }
    });

    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
    Ok(())
}

fn sync_cached_update_into_state(st: &mut SettingsState) {
    if st.update_checking || st.update_installing {
        return;
    }
    if !st.config.auto_check_update {
        st.update_available = None;
        return;
    }
    if let Some(info) = cached_available_update() {
        if crate::update_schedule::should_suppress_version(&st.config.skipped_version, &info.latest)
        {
            st.update_available = None;
            return;
        }
        st.update_available = Some((info.latest.clone(), info.source));
        if st.update_status.is_none() {
            st.update_status = Some((
                true,
                format!(
                    "发现新版本 {}（{}），点击右侧按钮一键更新",
                    info.latest,
                    info.source.label()
                ),
                Some(info.url),
            ));
        }
    }
}

/// “检查更新”只呈现结果；已发现版本时，用户点击“立即更新”才下载安装。
fn start_check_or_install_update(hwnd: HWND, st: &mut SettingsState) {
    if st.update_checking || st.update_installing {
        return;
    }
    let pref = UpdateSourcePref::from_key(&st.config.update_source);
    let desired_source = UpdateSource::GitHub;

    if let Some((tag, source)) = st.update_available.clone() {
        if source == desired_source {
            st.update_installing = true;
            st.download_progress = None;
            st.update_status = Some((
                true,
                format!("正在通过 {} 下载新版本 {tag}...", source.label()),
                None,
            ));
            let (tx, rx) = mpsc::channel();
            st.update_events = Some(rx);
            unsafe {
                let _ = SetTimer(hwnd, TIMER_UPDATE, 150, None);
            }
            std::thread::spawn(move || {
                let result = download_and_install(&tag, source, &mut |p| {
                    let _ = tx.send(UpdateEvent::Progress(p));
                });
                let _ = tx.send(UpdateEvent::Installed(result));
            });
            return;
        }
    }

    st.update_checking = true;
    st.update_installing = false;
    st.update_status = Some((true, "正在检查新版本...".into(), None));
    st.update_available = None;
    st.download_progress = None;
    let (tx, rx) = mpsc::channel();
    st.update_events = Some(rx);
    unsafe {
        let _ = SetTimer(hwnd, TIMER_UPDATE, 150, None);
    }
    std::thread::spawn(move || {
        let check = check_latest_release(pref);
        let _ = tx.send(UpdateEvent::Checked(check));
    });
}

fn set_notice(st: &mut SettingsState, kind: NoticeKind, msg: impl Into<String>, auto_hide: bool) {
    st.saved_notice = Some((kind, msg.into()));
    unsafe {
        if auto_hide {
            let _ = SetTimer(st.hwnd, TIMER_NOTICE_HIDE, NOTICE_DURATION_MS, None);
        } else {
            let _ = KillTimer(st.hwnd, TIMER_NOTICE_HIDE);
        }
    }
}

fn clear_reset_confirm(st: &mut SettingsState) {
    if st.confirm_reset {
        st.confirm_reset = false;
        unsafe {
            let _ = KillTimer(st.hwnd, TIMER_RESET_CONFIRM);
        }
    }
}

fn persist_config(st: &mut SettingsState, notice: &str, sync_autostart: bool) {
    // 不在这里直接 config.save()：统一交给主线程把可编辑字段合并到最新配置后落盘。
    if sync_autostart {
        if let Err(err) = apply_auto_start(st.config.auto_start) {
            error!("failed to sync auto-start registry: {err}");
        }
    }
    let (active, warning) = (st.on_saved)(st.config.clone());
    st.active_hotkeys = active;
    if let Some(warn_msg) = warning {
        set_notice(st, NoticeKind::Warning, warn_msg, true);
    } else {
        set_notice(st, NoticeKind::Success, notice, true);
    }
    info!(notice, "settings persisted");
}

fn draw_tab_icon(surface: &mut Surface<'_>, tab: SettingsTab, cx: f32, cy: f32, s: f32, c: Rgba) {
    let kind = match tab {
        SettingsTab::System => SettingsIconKind::System,
        SettingsTab::Capture => SettingsIconKind::Capture,
        SettingsTab::Annotation => SettingsIconKind::Annotation,
        SettingsTab::Save => SettingsIconKind::Save,
        SettingsTab::Ocr => SettingsIconKind::Ocr,
        SettingsTab::Shortcuts => SettingsIconKind::Shortcuts,
        SettingsTab::About => SettingsIconKind::About,
    };
    draw_settings_icon(surface, kind, cx, cy, s, c);
}

fn apply_settings_acrylic(hwnd: HWND, active: bool) {
    if hwnd.0.is_null() {
        return;
    }
    let active = active && crate::floating_ui::supports_acrylic_backdrop();
    unsafe {
        let margins = if active {
            MARGINS {
                cxLeftWidth: -1,
                cxRightWidth: -1,
                cyTopHeight: -1,
                cyBottomHeight: -1,
            }
        } else {
            MARGINS {
                cxLeftWidth: 0,
                cxRightWidth: 0,
                cyTopHeight: 1,
                cyBottomHeight: 0,
            }
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let backdrop: DWM_SYSTEMBACKDROP_TYPE = if active {
            DWMSBT_TRANSIENTWINDOW
        } else {
            DWMSBT_NONE
        };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&backdrop as *const DWM_SYSTEMBACKDROP_TYPE).cast(),
            size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32,
        );
    }
}

fn sync_acrylic(st: &mut SettingsState) {
    let want = st.config.settings_translucent && crate::floating_ui::supports_acrylic_backdrop();
    if st.acrylic_synced_cfg != Some(st.config.settings_translucent) {
        apply_settings_acrylic(st.hwnd, want);
        st.acrylic_active = want;
        st.acrylic_synced_cfg = Some(st.config.settings_translucent);
        unsafe {
            let _ = InvalidateRect(st.inline_edit, None, false);
            let _ = InvalidateRect(st.search_edit, None, false);
            let _ = InvalidateRect(st.hwnd, None, false);
        }
    }
}

fn fill_premul_region(buf: &mut [u8], width: i32, height: i32, r: PhysicalRect, color: Rgba) {
    let x0 = r.x.max(0);
    let y0 = r.y.max(0);
    let x1 = r.right().min(width);
    let y1 = r.bottom().min(height);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let a = u32::from(color.a);
    let pb = ((u32::from(color.b) * a + 127) / 255) as u8;
    let pg = ((u32::from(color.g) * a + 127) / 255) as u8;
    let pr = ((u32::from(color.r) * a + 127) / 255) as u8;
    for py in y0..y1 {
        let row = &mut buf[(py as usize * width as usize + x0 as usize) * 4
            ..(py as usize * width as usize + x1 as usize) * 4];
        for px in row.as_chunks_mut::<4>().0 {
            *px = [pb, pg, pr, color.a];
        }
    }
}

fn slider_value_from_x(
    st: &mut SettingsState,
    id: SliderId,
    tx: i32,
    tw: i32,
    px: i32,
) -> (i32, i32, i32) {
    let frac = ((px - tx) as f32 / tw.max(1) as f32).clamp(0.0, 1.0);
    match id {
        SliderId::LensMax => {
            let pct = (100.0 + frac * 100.0).round() as u32;
            st.config.snip_lens_max_pct = pct.clamp(100, 200);
            (100, 200, st.config.snip_lens_max_pct as i32)
        }
        SliderId::Elasticity => {
            let pct = (frac * 100.0).round() as u32;
            st.config.snip_elasticity = pct.min(100);
            (0, 100, st.config.snip_elasticity as i32)
        }
    }
}

fn offscreen_settings_state(
    scale: f32,
    w: i32,
    h: i32,
    cfg: AppConfig,
    tab: SettingsTab,
) -> SettingsState {
    SettingsState {
        hwnd: HWND::default(),
        inline_edit: HWND::default(),
        search_edit: HWND::default(),
        edit_brush: HBRUSH::default(),
        edit_brush_dark: None,
        search_brush: HBRUSH::default(),
        search_query: String::new(),
        search_focused: false,
        mouse_pos: PhysicalPoint::new(-10000, -10000),
        last_scroll_at: None,
        highlight_row: None,
        pending_scroll_to: None,
        toggle_anim: None,
        inline_edit_font: windows::Win32::Graphics::Gdi::HFONT::default(),
        syncing_edit: false,
        scale,
        width: w,
        height: h,
        fonts: FontSet::new_ui_family(scale, settings_font_family()),
        bgra: vec![0u8; (w as usize) * (h as usize) * 4],
        config: cfg,
        active_hotkeys: ActiveHotkeys {
            system_snip: true,
            capture: "F1".into(),
            capture_extra: Vec::new(),
            quick_copy: None,
            delayed_capture: None,
            pin: None,
            toggle_pins: None,
        },
        recording_hotkey: None,
        tab,
        scroll_y: 0,
        max_scroll: 0,
        scrollbar_track: None,
        scrollbar_thumb: None,
        dragging_scrollbar: None,
        dragging_slider: None,
        acrylic_active: false,
        acrylic_synced_cfg: Some(false),
        hovered: None,
        open_dropdown: None,
        focused_input: None,
        tracking: false,
        confirm_reset: false,
        show_ai_api_key: false,
        saved_notice: None,
        ai_testing: false,
        ai_test_status: None,
        update_checking: false,
        update_status: None,
        update_available: None,
        update_installing: false,
        download_progress: None,
        update_events: None,
        hits: Vec::new(),
        on_saved: Box::new(|_| {
            (
                ActiveHotkeys {
                    system_snip: true,
                    capture: String::new(),
                    capture_extra: Vec::new(),
                    quick_copy: None,
                    delayed_capture: None,
                    pin: None,
                    toggle_pins: None,
                },
                None,
            )
        }),
    }
}

pub fn render_settings_to_png(
    tab_label: &str,
    theme: &str,
    scale: f32,
    out_path: &str,
) -> Result<(), String> {
    let tab = SettingsTab::ALL
        .into_iter()
        .find(|t| t.label() == tab_label)
        .or(match tab_label {
            "system" | "general" => Some(SettingsTab::System),
            "capture" => Some(SettingsTab::Capture),
            "annotation" => Some(SettingsTab::Annotation),
            "save" => Some(SettingsTab::Save),
            "ocr" => Some(SettingsTab::Ocr),
            "shortcuts" => Some(SettingsTab::Shortcuts),
            "about" => Some(SettingsTab::About),
            _ => None,
        })
        .ok_or_else(|| format!("未知设置页: {tab_label}"))?;
    let s = scale.clamp(0.5, 3.0);
    let w = (800.0 * s).round() as i32;
    let h = (560.0 * s).round() as i32;
    let cfg = AppConfig {
        settings_theme: theme.to_string(),
        ..AppConfig::default()
    };
    let mut st = offscreen_settings_state(s, w, h, cfg, tab);
    st.acrylic_active = false;
    unsafe {
        let screen_dc = windows::Win32::Graphics::Gdi::GetDC(HWND::default());
        let mem_dc = CreateCompatibleDC(screen_dc);
        let mut bits = std::ptr::null_mut();
        let bmi = windows::Win32::Graphics::Gdi::BITMAPINFO {
            bmiHeader: windows::Win32::Graphics::Gdi::BITMAPINFOHEADER {
                biSize: size_of::<windows::Win32::Graphics::Gdi::BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: windows::Win32::Graphics::Gdi::BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let bmp = windows::Win32::Graphics::Gdi::CreateDIBSection(
            mem_dc,
            &bmi,
            windows::Win32::Graphics::Gdi::DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )
        .map_err(|e| e.to_string())?;
        let prev = windows::Win32::Graphics::Gdi::SelectObject(mem_dc, bmp);
        render_settings_inner(&mut st, mem_dc);
        let px = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
        let frame = CapturedFrame {
            bounds: PhysicalRect::new(0, 0, w as u32, h as u32),
            bgra: px.to_vec(),
        };
        let png = frame.encode_png().map_err(|e| e.to_string())?;
        std::fs::write(out_path, png).map_err(|e| e.to_string())?;
        windows::Win32::Graphics::Gdi::SelectObject(mem_dc, prev);
        let _ = windows::Win32::Graphics::Gdi::DeleteObject(bmp);
        let _ = DeleteDC(mem_dc);
        let _ = windows::Win32::Graphics::Gdi::ReleaseDC(HWND::default(), screen_dc);
    }
    Ok(())
}

fn render_settings(st: &mut SettingsState, hdc: HDC) {
    sync_acrylic(st);
    render_settings_inner(st, hdc);
}

struct SettingsBaseFrame {
    w: i32,
    h: i32,
    s: f32,
    side_w: i32,
    header_h: i32,
    canvas_bg: Rgba,
    texts: Vec<TextRun>,
}

struct SettingsPaintDib {
    dc: windows::Win32::Graphics::Gdi::HDC,
    bmp: windows::Win32::Graphics::Gdi::HBITMAP,
    prev: windows::Win32::Graphics::Gdi::HGDIOBJ,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl Drop for SettingsPaintDib {
    fn drop(&mut self) {
        unsafe {
            use windows::Win32::Graphics::Gdi::{DeleteDC, DeleteObject, SelectObject};
            SelectObject(self.dc, self.prev);
            let _ = DeleteObject(self.bmp);
            let _ = DeleteDC(self.dc);
        }
    }
}

thread_local! {
    static SETTINGS_PAINT_DIB: RefCell<Option<SettingsPaintDib>> = const { RefCell::new(None) };
    static PAINT_LOG_PATH: std::sync::OnceLock<Option<String>> = const { std::sync::OnceLock::new() };
}

#[allow(clippy::too_many_arguments)]
fn compose_settings_frame<F>(
    bgra: &[u8],
    fonts: &crate::text::FontSet,
    scale: f32,
    width: i32,
    height: i32,
    hdc: HDC,
    base_texts: &[TextRun],
    draw_overlay: F,
) where
    F: FnOnce(&mut Surface<'_>, &mut Vec<TextRun>),
{
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, SelectObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
    };
    let w = width;
    let h = height;
    if w <= 0 || h <= 0 {
        return;
    }
    SETTINGS_PAINT_DIB.with(|slot| {
        let mut guard = slot.borrow_mut();
        let need_new = match guard.as_ref() {
            Some(d) => d.w != w || d.h != h,
            None => true,
        };
        if need_new {
            *guard = None;
            unsafe {
                let dc = CreateCompatibleDC(hdc);
                if dc.is_invalid() {
                    return;
                }
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: w,
                        biHeight: -h,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits = std::ptr::null_mut();
                match CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                    Ok(bmp) if !bits.is_null() => {
                        let prev = SelectObject(dc, bmp);
                        *guard = Some(SettingsPaintDib {
                            dc,
                            bmp,
                            prev,
                            bits: bits as *mut u8,
                            w,
                            h,
                        });
                    }
                    _ => {
                        let _ = DeleteDC(dc);
                        return;
                    }
                }
            }
        }
        let Some(dib) = guard.as_mut() else {
            return;
        };
        let len = (w as usize) * (h as usize) * 4;
        let dst = unsafe { std::slice::from_raw_parts_mut(dib.bits, len) };
        dst[..len].copy_from_slice(&bgra[..len]);
        let mut overlay_texts = Vec::with_capacity(24);
        {
            let mut surface = Surface::new(w as usize, h as usize, dst);
            draw_overlay(&mut surface, &mut overlay_texts);
        }
        let side_w = (200.0 * scale).round() as i32;
        let header_h = (52.0 * scale).round() as i32;
        let mut all_texts = Vec::with_capacity(base_texts.len() + overlay_texts.len());
        for run in base_texts {
            if run.x < side_w || run.y >= header_h {
                all_texts.push(run.clone());
            }
        }
        all_texts.extend(overlay_texts);
        fonts.draw_runs_single_bind(dib.dc, &all_texts);
        unsafe {
            let _ = BitBlt(hdc, 0, 0, w, h, dib.dc, 0, 0, SRCCOPY);
        }
    });
}

fn render_settings_inner(st: &mut SettingsState, hdc: HDC) {
    let frame = render_settings_base(st);
    let SettingsBaseFrame {
        w,
        h,
        s,
        side_w,
        header_h,
        canvas_bg,
        texts,
    } = frame;
    let pt = settings_panel_theme(s, &st.config);
    let crumb_current = if st.search_query.trim().is_empty() {
        st.tab.label().to_string()
    } else {
        format!("搜索：{}", st.search_query.trim())
    };
    let snap = OverlaySnapshot {
        width: w,
        height: h,
        side_w,
        header_h,
        scale: s,
        breadcrumb: crumb_current,
        canvas_bg,
        pt,
        saved_notice: st.saved_notice.clone(),
        scrollbar_track: st.scrollbar_track,
        scrollbar_thumb: st.scrollbar_thumb,
        scrollbar_alpha: scrollbar_opacity(st),
        dragging_sb: st.dragging_scrollbar.is_some(),
        scrolled: st.scroll_y > 0,
        open_dropdown: st.open_dropdown,
        hovered: st.hovered,
        config: &st.config,
    };
    let mut overlay_hits: Vec<HitItem> = Vec::new();
    compose_settings_frame(
        &st.bgra,
        &st.fonts,
        st.scale,
        st.width,
        st.height,
        hdc,
        &texts,
        |overlay_surface, overlay_texts| {
            draw_overlay_layer(&snap, overlay_surface, overlay_texts, &mut overlay_hits);
        },
    );
    st.hits.extend(overlay_hits);
}

fn scrollbar_in_hot_zone(st: &SettingsState) -> bool {
    let w = st.width as f32;
    st.max_scroll > 0
        && st.mouse_pos.x as f32 >= w - st.scale * 12.0
        && st.mouse_pos.x as f32 <= w
        && (st.mouse_pos.y as f32) > st.scale * 52.0
        && st.mouse_pos.y < st.height
}

fn scrollbar_opacity(st: &SettingsState) -> f32 {
    if st.max_scroll <= 0 {
        return 0.0;
    }
    if st.dragging_scrollbar.is_some()
        || matches!(
            st.hovered,
            Some(ControlId::ScrollbarThumb | ControlId::ScrollbarTrack)
        )
    {
        return 1.0;
    }
    if scrollbar_in_hot_zone(st) {
        return 1.0;
    }
    let Some(t0) = st.last_scroll_at else {
        return 0.0;
    };
    let ms = t0.elapsed().as_secs_f32() * 1000.0;
    if ms < 800.0 {
        1.0
    } else if ms < 1100.0 {
        (1.0 - (ms - 800.0) / 300.0).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn render_settings_base(st: &mut SettingsState) -> SettingsBaseFrame {
    let w = st.width;
    let h = st.height;
    if w <= 0 || h <= 0 {
        return SettingsBaseFrame {
            w,
            h,
            s: st.scale,
            side_w: 0,
            header_h: 0,
            canvas_bg: Rgba::new(0, 0, 0, 0),
            texts: Vec::new(),
        };
    }
    let need_bytes = (w as usize) * (h as usize) * 4;
    if st.bgra.len() != need_bytes {
        st.bgra.resize(need_bytes, 0);
    }

    let dark = settings_dark_mode(&st.config.settings_theme);
    let pt = settings_panel_theme(st.scale, &st.config);
    let s = pt.scale;
    let tokens = kit::KitTokens::new(s, dark);
    let side_w = pt.sidebar_w;
    let header_h = (52.0 * s).round() as i32;
    let avail_w = (w - side_w).max(0);
    let min_margin = tokens.px(20.0);
    let content_w = (avail_w - min_margin * 2)
        .min(tokens.px(680.0))
        .max(240)
        .min(avail_w.max(240));
    let slack = (avail_w - content_w).max(0);
    let left_gap = slack / 2;
    let content_x = side_w + left_gap.max(0).min(slack);

    st.hits.clear();
    let bg_alpha: u8 = if st.acrylic_active {
        if dark {
            218
        } else {
            216
        }
    } else {
        255
    };
    let canvas_base = kit::with_alpha(tokens.canvas_bg, bg_alpha);
    let mut texts = Vec::with_capacity(56);
    let mut rescroll = false;

    {
        let mut surface = Surface::new(w as usize, h as usize, &mut st.bgra);

        // 1. 左右两栏底色与分隔线（Acrylic 时底色 alpha 210–225，面包屑顶带同源覆盖）
        let side_base = kit::with_alpha(tokens.sidebar_bg, bg_alpha);
        if st.acrylic_active {
            fill_premul_region(
                surface.pixels_mut(),
                w,
                h,
                PhysicalRect::new(0, 0, side_w as u32, h as u32),
                side_base,
            );
            fill_premul_region(
                surface.pixels_mut(),
                w,
                h,
                PhysicalRect::new(side_w, 0, (w - side_w).max(0) as u32, h as u32),
                canvas_base,
            );
        } else {
            surface.fill_rect(0, 0, side_w, h, side_base);
            surface.fill_rect(side_w, 0, w - side_w, h, canvas_base);
        }
        surface.fill_rect(side_w, 0, 1, h, tokens.divider);

        let sb = search_box_rect(s);
        kit::draw_search_box(
            &mut surface,
            &mut texts,
            sb,
            st.search_query.is_empty(),
            st.search_focused,
            s,
            &tokens,
        );

        // 2. 左侧导航菜单项
        let nav_pad = tokens.px(10.0);
        let nav_h = tokens.px(28.0);
        let nav_gap = tokens.px(3.0);
        let nav_w = (side_w - nav_pad * 2).max(60);
        let mut ny = sb.bottom() + (8.0 * s).round() as i32;
        let has_update_badge = st.config.auto_check_update
            && (st.update_available.is_some() || cached_available_update().is_some());
        for tab in SettingsTab::ALL {
            let rect = PhysicalRect::new(nav_pad, ny, nav_w as u32, nav_h as u32);
            let active = st.tab == tab;
            let hovered = st.hovered == Some(ControlId::Tab(tab));
            if active {
                surface.fill_rounded_rect(rect, tokens.pf(8.0), tokens.nav_selected);
            } else if hovered {
                surface.fill_rounded_rect(rect, tokens.pf(8.0), tokens.hover);
            }
            let fg = pt.text_primary;
            draw_tab_icon(
                &mut surface,
                tab,
                rect.x as f32 + 16.0 * s,
                rect.y as f32 + rect.height as f32 * 0.5,
                0.75 * s,
                fg,
            );
            texts.push(TextRun {
                x: rect.x + (32.0 * s).round() as i32,
                y: rect.y,
                width: (nav_w - (40.0 * s).round() as i32).max(40),
                height: nav_h,
                text: tab.label().into(),
                style: TextStyle::UiRegular,
                align: TextAlign::Left,
                color: fg,
            });
            if tab == SettingsTab::About && has_update_badge {
                let dot_cx = rect.right() as f32 - 16.0 * s;
                let dot_cy = rect.y as f32 + rect.height as f32 * 0.5;
                let dot_r = 4.2 * s;
                if active {
                    surface.fill_circle(dot_cx, dot_cy, dot_r + 1.5 * s, WHITE);
                }
                surface.fill_circle(dot_cx, dot_cy, dot_r, UPDATE_BADGE_RED);
            }
            st.hits.push(HitItem {
                id: ControlId::Tab(tab),
                rect,
            });
            ny += nav_h + nav_gap;
        }

        // 3. 右侧可滚动内容区（按分页分发渲染）
        let start_y = header_h - st.scroll_y;
        let content_hit_start = st.hits.len();
        let tab = st.tab;
        let search_q = st.search_query.trim().to_string();
        let view = TabView {
            config: &st.config,
            active_hotkeys: &st.active_hotkeys,
            recording_hotkey: st.recording_hotkey,
            show_ai_api_key: st.show_ai_api_key,
            ai_testing: st.ai_testing,
            ai_test_status: st.ai_test_status.as_ref(),
            update_checking: st.update_checking,
            update_installing: st.update_installing,
            update_available: st.update_available.as_ref().map(|(tag, _)| tag.as_str()),
            download_progress: st.download_progress,
            update_status: st.update_status.as_ref(),
        };
        let cy = {
            let mut ctx = PageCtx {
                surface: &mut surface,
                texts: &mut texts,
                hits: &mut st.hits,
                pt,
                content_x,
                content_w,
                hovered: st.hovered,
                open_dropdown: st.open_dropdown,
                focused_input: st.focused_input,
                toggle_anim: st.toggle_anim.map(|(cid, target, start)| {
                    let t = (start.elapsed().as_secs_f32() / 0.12).clamp(0.0, 1.0);
                    let eased = 1.0 - (1.0 - t) * (1.0 - t);
                    (cid, if target { eased } else { 1.0 - eased })
                }),
            };
            if !search_q.is_empty() {
                render_search_results(&mut ctx, &search_q, start_y)
            } else {
                render_active_tab(tab, &mut ctx, &view, start_y)
            }
        };

        let total_content_h = cy + st.scroll_y + tokens.px(24.0);
        st.max_scroll = (total_content_h - h).max(0);
        if st.scroll_y > st.max_scroll {
            st.scroll_y = st.max_scroll;
        }

        if let Some(target) = st.pending_scroll_to.take() {
            if let Some(hit) = st.hits[content_hit_start..]
                .iter()
                .find(|h| h.id == target)
                .copied()
            {
                let unscrolled_y = hit.rect.y + st.scroll_y;
                let want = (unscrolled_y - header_h - (12.0 * s).round() as i32).max(0);
                let clamped = want.min(st.max_scroll);
                if clamped != st.scroll_y {
                    st.scroll_y = clamped;
                    rescroll = true;
                }
            }
        }
        if let Some((target, start)) = st.highlight_row {
            if start.elapsed().as_secs_f32() < 1.0 {
                if let Some(hit) = st.hits[content_hit_start..].iter().find(|h| h.id == target) {
                    surface.stroke_rounded_rect(hit.rect, 6.0 * s, 2.0 * s, pt.accent);
                }
            }
        }

        // 将可滚动内容区的命中矩形裁切至吸顶标题栏下方视口，防止滚出顶部的控件被误点。
        let clip_vp = PhysicalRect::new(
            side_w + 1,
            header_h,
            (w - side_w - 1).max(0) as u32,
            (h - header_h).max(0) as u32,
        );
        let mut idx = content_hit_start;
        while idx < st.hits.len() {
            if let Some(inter) = st.hits[idx].rect.intersect(&clip_vp) {
                st.hits[idx].rect = inter;
                idx += 1;
            } else {
                st.hits.remove(idx);
            }
        }

        // 覆盖式滚动条：4dp 宽、距右缘 3–7dp，几何常驻供拖拽，透明度按自动隐藏逻辑绘制
        if st.max_scroll > 0 {
            let sb_w = tokens.px(4.0).max(3);
            let sb_x = w - tokens.px(7.0);
            let sb_y = header_h + tokens.px(4.0);
            let sb_h = (h - tokens.px(4.0) - sb_y).max(32);
            let viewport_h = (h - header_h).max(1) as f32;
            let total_h = (viewport_h + st.max_scroll as f32).max(viewport_h);
            let thumb_h = ((viewport_h / total_h) * sb_h as f32)
                .round()
                .clamp((24.0 * s).round(), sb_h as f32) as i32;
            let travel = (sb_h - thumb_h).max(1);
            let frac = (st.scroll_y as f32 / st.max_scroll.max(1) as f32).clamp(0.0, 1.0);
            let thumb_y = sb_y + (frac * travel as f32).round() as i32;
            st.scrollbar_track = Some(PhysicalRect::new(
                sb_x - tokens.px(4.0),
                sb_y,
                (sb_w + tokens.px(8.0)) as u32,
                sb_h as u32,
            ));
            st.scrollbar_thumb = Some(PhysicalRect::new(
                sb_x,
                thumb_y,
                sb_w as u32,
                thumb_h as u32,
            ));
        } else {
            st.scrollbar_track = None;
            st.scrollbar_thumb = None;
            st.dragging_scrollbar = None;
        }
    }

    if rescroll {
        return render_settings_base(st);
    }
    SettingsBaseFrame {
        w,
        h,
        s,
        side_w,
        header_h,
        canvas_bg: canvas_base,
        texts,
    }
}

pub(super) fn search_settings(query: &str) -> Vec<(usize, SettingsTab, &'static str, ControlId)> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    SEARCH_CATALOG
        .iter()
        .enumerate()
        .filter(|(_, (_, label, desc, _))| {
            label.to_lowercase().contains(&q) || desc.to_lowercase().contains(&q)
        })
        .map(|(i, (t, label, _, id))| (i, *t, *label, *id))
        .collect()
}

fn render_search_results(ctx: &mut PageCtx<'_, '_>, query: &str, start_y: i32) -> i32 {
    let s = ctx.scale();
    let results = search_settings(query);
    ctx.draw_section_title(start_y, &format!("搜索结果（{} 项）", results.len()));
    let cy = start_y + (30.0 * s).round() as i32;
    if results.is_empty() {
        ctx.texts.push(TextRun {
            x: ctx.content_x,
            y: cy,
            width: ctx.content_w,
            height: (40.0 * s).round() as i32,
            text: "未找到匹配的设置项，换个关键词试试".into(),
            style: TextStyle::UiBody,
            align: TextAlign::Left,
            color: ctx.pt.text_hint,
        });
        return cy + (48.0 * s).round() as i32;
    }
    let pad = ctx.pt.card_pad_y;
    let row_h = (66.0 * s).round() as i32;
    let card_h = pad * 2 + row_h * results.len() as i32;
    ctx.surface.fill_rounded_rect(
        PhysicalRect::new(ctx.content_x, cy, ctx.content_w as u32, card_h as u32),
        ctx.pt.card_radius,
        ctx.pt.card_bg,
    );
    let mut ry = cy + pad;
    for (pos, (cat_idx, tab, label, _)) in results.iter().enumerate() {
        let rect = PhysicalRect::new(ctx.inner_x(), ry, ctx.inner_w() as u32, row_h as u32);
        ctx.texts.push(TextRun {
            x: rect.x,
            y: ry,
            width: rect.width as i32,
            height: (38.0 * s).round() as i32,
            text: format!("{} › {}", tab.label(), label),
            style: TextStyle::UiBody,
            align: TextAlign::Left,
            color: ctx.pt.text_primary,
        });
        ctx.texts.push(TextRun {
            x: rect.x,
            y: ry + (36.0 * s).round() as i32,
            width: rect.width as i32,
            height: (22.0 * s).round() as i32,
            text: "点击跳转并定位到该项".into(),
            style: TextStyle::UiCaption,
            align: TextAlign::Left,
            color: ctx.pt.text_hint,
        });
        if pos + 1 < results.len() {
            ctx.surface
                .fill_rect(rect.x, ry + row_h - 1, rect.width as i32, 1, ctx.pt.divider);
        }
        ctx.hits.push(HitItem {
            id: ControlId::SearchResult(*cat_idx),
            rect: PhysicalRect::new(
                ctx.content_x,
                ry - pad / 2,
                ctx.content_w as u32,
                (row_h + pad / 2) as u32,
            ),
        });
        ry += row_h;
    }
    cy + card_h
}

fn hit_control(hits: &[HitItem], pt: PhysicalPoint) -> Option<ControlId> {
    hits.iter()
        .rev()
        .find(|h| h.rect.contains(pt))
        .map(|h| h.id)
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_NCCALCSIZE if wparam.0 != 0 => LRESULT(0),
        WM_NCACTIVATE => LRESULT(1),
        WM_NCLBUTTONDOWN
            if wparam.0 == HTMAXBUTTON as usize || wparam.0 == HTMINBUTTON as usize =>
        {
            unsafe {
                if wparam.0 == HTMINBUTTON as usize {
                    let _ = ShowWindow(hwnd, SW_MINIMIZE);
                } else if IsZoomed(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                } else {
                    let _ = ShowWindow(hwnd, SW_MAXIMIZE);
                }
            }
            LRESULT(0)
        }
        WM_NCHITTEST => {
            let (s, w, h, zoomed, interactive) = SETTINGS_WIN.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .map(|st| {
                        let mut pt = POINT {
                            x: (lparam.0 & 0xFFFF) as i16 as i32,
                            y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                        };
                        let _ = unsafe { ScreenToClient(hwnd, &mut pt) };
                        let cpt = PhysicalPoint::new(pt.x, pt.y);
                        let sb = search_box_rect(st.scale);
                        let inter =
                            sb.contains(cpt) || st.hits.iter().any(|hit| hit.rect.contains(cpt));
                        (
                            st.scale,
                            st.width,
                            st.height,
                            unsafe { IsZoomed(hwnd).as_bool() },
                            inter,
                        )
                    })
                    .unwrap_or((1.0, 800, 560, false, false))
            });
            let mut pt = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            unsafe {
                let _ = ScreenToClient(hwnd, &mut pt);
            }
            if !zoomed {
                let b = (4.0 * s).round() as i32;
                let left = pt.x < b;
                let right = pt.x >= w - b;
                let top = pt.y < b && pt.y >= 0;
                let bottom = pt.y >= h - b;
                if left && top {
                    return LRESULT(HTTOPLEFT as isize);
                }
                if right && top {
                    return LRESULT(HTTOPRIGHT as isize);
                }
                if left && bottom {
                    return LRESULT(HTBOTTOMLEFT as isize);
                }
                if right && bottom {
                    return LRESULT(HTBOTTOMRIGHT as isize);
                }
                if left {
                    return LRESULT(HTLEFT as isize);
                }
                if right {
                    return LRESULT(HTRIGHT as isize);
                }
                if bottom {
                    return LRESULT(HTBOTTOM as isize);
                }
                if top {
                    return LRESULT(HTTOP as isize);
                }
            }
            if pt.y < (52.0 * s).round() as i32 {
                for (id, rc) in kit::window_button_rects(w, s) {
                    let left_ok = pt.x >= rc.x;
                    let right_ok = if zoomed && id == ControlId::WinClose {
                        pt.x < w
                    } else {
                        pt.x < rc.right()
                    };
                    let in_y = if zoomed {
                        pt.y >= 0 && pt.y < rc.bottom()
                    } else {
                        pt.y >= rc.y && pt.y < rc.bottom()
                    };
                    if left_ok && right_ok && in_y {
                        if id == ControlId::WinMax {
                            return LRESULT(HTMAXBUTTON as isize);
                        }
                        if id == ControlId::WinMin {
                            return LRESULT(HTMINBUTTON as isize);
                        }
                        return LRESULT(HTCLIENT as isize);
                    }
                }
                if interactive {
                    return LRESULT(HTCLIENT as isize);
                }
                return LRESULT(HTCAPTION as isize);
            }
            LRESULT(HTCLIENT as isize)
        }
        WM_NCLBUTTONDBLCLK if wparam.0 == HTCAPTION as usize => {
            unsafe {
                if IsZoomed(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                } else {
                    let _ = ShowWindow(hwnd, SW_MAXIMIZE);
                }
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            if lparam.0 != 0 {
                let sug = &*(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    HWND::default(),
                    sug.left,
                    sug.top,
                    sug.right - sug.left,
                    sug.bottom - sug.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    st.scale = window_scale_factor(hwnd);
                    st.fonts = FontSet::new_ui_family(st.scale, settings_font_family());
                    let new_font = create_edit_font(st.scale);
                    for ed in [st.inline_edit, st.search_edit] {
                        SendMessageW(ed, WM_SETFONT, WPARAM(new_font.0 as usize), LPARAM(1));
                        let _ = InvalidateRect(ed, None, false);
                    }
                    let sb = search_edit_inner_rect(st.scale);
                    let _ = MoveWindow(
                        st.search_edit,
                        sb.x,
                        sb.y,
                        sb.width as i32,
                        sb.height as i32,
                        true,
                    );
                    let _ = DeleteObject(st.inline_edit_font);
                    st.inline_edit_font = new_font;
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    st.width = (rc.right - rc.left).max(1);
                    st.height = (rc.bottom - rc.top).max(1);
                    st.open_dropdown = None;
                    st.edit_brush_dark = None;
                }
            });
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut _);
            let ctrl_hwnd = HWND(lparam.0 as *mut _);
            let mut brush = HBRUSH::default();
            SETTINGS_WIN.with(|slot| {
                if let Ok(mut guard) = slot.try_borrow_mut() {
                    if let Some(st) = guard.as_mut() {
                        let dark = settings_dark_mode(&st.config.settings_theme);
                        let pt = settings_panel_theme(st.scale, &st.config);
                        if st.edit_brush_dark != Some(dark) || st.edit_brush.0.is_null() {
                            if !st.edit_brush.0.is_null() {
                                let _ = DeleteObject(st.edit_brush);
                            }
                            st.edit_brush = CreateSolidBrush(colorref_of(pt.input_bg));
                            st.edit_brush_dark = Some(dark);
                        }
                        if ctrl_hwnd == st.search_edit {
                            let scol = if st.search_focused {
                                pt.canvas_bg
                            } else {
                                pt.input_bg
                            };
                            if !st.search_brush.0.is_null() {
                                let _ = DeleteObject(st.search_brush);
                            }
                            st.search_brush = CreateSolidBrush(colorref_of(scol));
                            SetBkColor(hdc, colorref_of(scol));
                            SetTextColor(hdc, colorref_of(pt.text_primary));
                            brush = st.search_brush;
                        } else {
                            SetBkColor(hdc, colorref_of(pt.input_bg));
                            SetTextColor(hdc, colorref_of(pt.text_primary));
                            brush = st.edit_brush;
                        }
                    }
                }
            });
            if brush.0.is_null() {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            LRESULT(brush.0 as isize)
        }
        WM_COMMAND => {
            let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
            let ctrl = HWND(lparam.0 as *mut _);
            let mut hide_edit: Option<HWND> = None;
            let mut hide_search: Option<HWND> = None;
            SETTINGS_WIN.with(|slot| {
                let Ok(mut guard) = slot.try_borrow_mut() else {
                    return;
                };
                if let Some(st) = guard.as_mut() {
                    if ctrl == st.inline_edit {
                        if code == EN_CHANGE && !st.syncing_edit {
                            if let Some(inp) = st.focused_input {
                                apply_edit_text(st, inp);
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                        } else if code == EN_KILLFOCUS && !st.syncing_edit {
                            if let Some(inp) = st.focused_input.take() {
                                apply_edit_text(st, inp);
                                hide_edit = Some(st.inline_edit);
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                        }
                    } else if ctrl == st.search_edit && !st.syncing_edit {
                        if code == EN_CHANGE {
                            st.search_query = read_edit_text(st.search_edit);
                            st.scroll_y = 0;
                            st.search_focused = true;
                            let _ = InvalidateRect(hwnd, None, false);
                        } else if code == EN_KILLFOCUS {
                            st.search_focused = false;
                            if st.search_query.is_empty() {
                                hide_search = Some(st.search_edit);
                            }
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    }
                }
            });
            if let Some(ed) = hide_edit {
                let _ = ShowWindow(ed, SW_HIDE);
            }
            if let Some(ed) = hide_search {
                let _ = ShowWindow(ed, SW_HIDE);
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
            let s = SETTINGS_WIN
                .with(|slot| slot.borrow().as_ref().map(|st| st.scale))
                .unwrap_or(1.0);
            mmi.ptMinTrackSize.x = (740.0 * s).round() as i32;
            mmi.ptMinTrackSize.y = (520.0 * s).round() as i32;
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(mon, &mut mi).as_bool() {
                mmi.ptMaxPosition.x = mi.rcWork.left - mi.rcMonitor.left;
                mmi.ptMaxPosition.y = mi.rcWork.top - mi.rcMonitor.top;
                mmi.ptMaxSize.x = mi.rcWork.right - mi.rcWork.left;
                mmi.ptMaxSize.y = mi.rcWork.bottom - mi.rcWork.top;
            }
            LRESULT(0)
        }
        WM_SIZE => {
            let nw = (lparam.0 & 0xFFFF) as i16 as i32;
            let nh = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut hide_edit: Option<HWND> = None;
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    if nw > 0 && nh > 0 {
                        st.width = nw;
                        st.height = nh;
                        st.open_dropdown = None;
                        if let Some(inp) = st.focused_input.take() {
                            apply_edit_text(st, inp);
                            hide_edit = Some(st.inline_edit);
                        }
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            });
            if let Some(ed) = hide_edit {
                let _ = ShowWindow(ed, SW_HIDE);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let t0 = std::time::Instant::now();
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    render_settings(st, hdc);
                }
            });
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let _ = EndPaint(hwnd, &ps);
            PAINT_LOG_PATH.with(|cell| {
                let path = cell.get_or_init(|| std::env::var("RP_SETTINGS_PAINT_LOG").ok());
                if let Some(p) = path {
                    use std::io::Write as _;
                    if let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(p)
                    {
                        let _ = writeln!(f, "{ms:.3}");
                    }
                }
            });
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let pt = mouse_point(lparam);
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    st.mouse_pos = pt;
                    if !st.tracking {
                        track_mouse_leave(hwnd);
                        st.tracking = true;
                    }
                    if let Some((sid, tx, tw)) = st.dragging_slider {
                        slider_value_from_x(st, sid, tx, tw, pt.x);
                        let _ = InvalidateRect(hwnd, None, false);
                        return;
                    }
                    if let Some((grab_y, start_scroll)) = st.dragging_scrollbar {
                        st.last_scroll_at = Some(Instant::now());
                        if let (Some(track), Some(thumb)) = (st.scrollbar_track, st.scrollbar_thumb)
                        {
                            let travel = (track.height as i32 - thumb.height as i32).max(1);
                            let delta_scroll = ((pt.y - grab_y) as f32 / travel as f32
                                * st.max_scroll as f32)
                                .round() as i32;
                            let next = (start_scroll + delta_scroll).clamp(0, st.max_scroll);
                            if next != st.scroll_y {
                                st.scroll_y = next;
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                        }
                        return;
                    }
                    let next = hit_control(&st.hits, pt);
                    if next != st.hovered {
                        st.hovered = next;
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let mut released = false;
            let mut persist_slider = false;
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    if st.dragging_slider.take().is_some() {
                        released = true;
                        persist_slider = true;
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                    if st.dragging_scrollbar.take().is_some() {
                        released = true;
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            });
            if persist_slider {
                SETTINGS_WIN.with(|slot| {
                    if let Some(st) = slot.borrow_mut().as_mut() {
                        persist_config(st, "顶栏手感已保存（下次 Win+Shift+S 生效）", false);
                    }
                });
            }
            if released {
                let _ = ReleaseCapture();
            }
            LRESULT(0)
        }
        WM_TIMER => {
            let timer_id = wparam.0;
            if timer_id == TIMER_UPDATE {
                return poll_update_events(hwnd);
            }
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    if timer_id == TIMER_NOTICE_HIDE {
                        let _ = KillTimer(hwnd, TIMER_NOTICE_HIDE);
                        if st.recording_hotkey.is_none() && st.saved_notice.take().is_some() {
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    } else if timer_id == TIMER_RESET_CONFIRM {
                        let _ = KillTimer(hwnd, TIMER_RESET_CONFIRM);
                        if st.confirm_reset {
                            st.confirm_reset = false;
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    } else if timer_id == TIMER_SEARCH_HIGHLIGHT {
                        let _ = KillTimer(hwnd, TIMER_SEARCH_HIGHLIGHT);
                        st.highlight_row = None;
                        let _ = InvalidateRect(hwnd, None, false);
                    } else if timer_id == TIMER_TOGGLE_ANIM {
                        let keep = st
                            .toggle_anim
                            .is_some_and(|(_, _, start)| start.elapsed().as_secs_f32() < 0.12);
                        if !keep {
                            st.toggle_anim = None;
                            let _ = KillTimer(hwnd, TIMER_TOGGLE_ANIM);
                        }
                        let _ = InvalidateRect(hwnd, None, false);
                    } else if timer_id == TIMER_SCROLLBAR {
                        let keep = scrollbar_in_hot_zone(st)
                            || st.dragging_scrollbar.is_some()
                            || matches!(
                                st.hovered,
                                Some(ControlId::ScrollbarThumb | ControlId::ScrollbarTrack)
                            )
                            || st
                                .last_scroll_at
                                .is_some_and(|t| t.elapsed().as_millis() < 1100);
                        if !keep {
                            let _ = KillTimer(hwnd, TIMER_SCROLLBAR);
                        }
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            });
            let sb_on = SETTINGS_WIN.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .map(|st| scrollbar_opacity(st) > 0.0)
                    .unwrap_or(false)
            });
            if sb_on {
                let _ = unsafe { SetTimer(hwnd, TIMER_SCROLLBAR, 40, None) };
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    st.tracking = false;
                    st.mouse_pos = PhysicalPoint::new(-10000, -10000);
                    st.hovered = None;
                    let _ = InvalidateRect(hwnd, None, false);
                }
            });
            LRESULT(0)
        }
        WM_AI_TEST_DONE => {
            if lparam.0 != 0 {
                let res = Box::from_raw(lparam.0 as *mut Result<String, String>);
                SETTINGS_WIN.with(|slot| {
                    if let Some(st) = slot.borrow_mut().as_mut() {
                        st.ai_testing = false;
                        st.ai_test_status = Some(match *res {
                            Ok(reply) => {
                                let preview: String = reply.chars().take(24).collect();
                                (true, format!("✓ 连接成功（模型响应：{preview}）"))
                            }
                            Err(err) => (false, format!("✗ {err}")),
                        });
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                });
            }
            LRESULT(0)
        }
        WM_CLOSE
            if SETTINGS_WIN.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .is_some_and(|st| st.update_installing)
            }) =>
        {
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let hit_test = (lparam.0 & 0xFFFF) as u32;
            if wparam.0 == hwnd.0 as usize && hit_test == HTCLIENT {
                let kind = SETTINGS_WIN.with(|slot| {
                    slot.borrow().as_ref().map(|st| match st.hovered {
                        Some(ControlId::Input(_)) => CursorKind::IBeam,
                        Some(_) => CursorKind::Hand,
                        None => CursorKind::Arrow,
                    })
                });
                if let Some(k) = kind {
                    if apply_cursor(k) {
                        return LRESULT(1);
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            let mut hide_edit: Option<HWND> = None;
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    if st.open_dropdown.is_some() {
                        st.open_dropdown = None;
                    }
                    let step = (44.0 * st.scale).round() as i32;
                    let next = (st.scroll_y - delta.signum() * step).clamp(0, st.max_scroll);
                    if next != st.scroll_y {
                        if let Some(inp) = st.focused_input.take() {
                            apply_edit_text(st, inp);
                            hide_edit = Some(st.inline_edit);
                        }
                        st.scroll_y = next;
                    }
                    st.last_scroll_at = Some(Instant::now());
                    let _ = SetTimer(hwnd, TIMER_SCROLLBAR, 40, None);
                    let _ = InvalidateRect(hwnd, None, false);
                }
            });
            if let Some(ed) = hide_edit {
                let _ = ShowWindow(ed, SW_HIDE);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let pt = mouse_point(lparam);
            let search_click = SETTINGS_WIN.with(|slot| {
                slot.borrow().as_ref().and_then(|st| {
                    if search_box_rect(st.scale).contains(pt) {
                        Some((st.search_edit, search_edit_inner_rect(st.scale)))
                    } else {
                        None
                    }
                })
            });
            if let Some((sed, sr)) = search_click {
                SETTINGS_WIN.with(|slot| {
                    if let Some(st) = slot.borrow_mut().as_mut() {
                        st.search_focused = true;
                        st.open_dropdown = None;
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                });
                unsafe {
                    let _ = MoveWindow(sed, sr.x, sr.y, sr.width as i32, sr.height as i32, true);
                    let _ = ShowWindow(sed, SW_SHOW);
                    let _ = SetFocus(sed);
                }
                return LRESULT(0);
            }
            let mut blur_search = false;
            let mut open_edit: Option<(HWND, String, PhysicalRect, f32, bool)> = None;
            let mut hide_edit: Option<HWND> = None;
            let mut modal_action: Option<ModalDialogAction> = None;
            let mut start_sb_capture = false;
            let mut win_minimize = false;
            let mut win_maximize = false;
            let mut refocus_search_edit = false;
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    let hit = st.hits.iter().rev().find(|h| h.rect.contains(pt)).copied();
                    if st.search_focused {
                        blur_search = true;
                    }
                    if let Some(prev_inp) = st.focused_input.take() {
                        apply_edit_text(st, prev_inp);
                        hide_edit = Some(st.inline_edit);
                    }
                    if !matches!(
                        hit.map(|h| h.id),
                        Some(ControlId::RecordHotkey(_) | ControlId::AddCaptureHotkey)
                    ) {
                        st.recording_hotkey = None;
                    }
                    if !matches!(hit.map(|h| h.id), Some(ControlId::ResetDefaults)) {
                        clear_reset_confirm(st);
                    }

                    let pre_cfg = st.config.clone();
                    match hit.map(|h| (h.id, h.rect)) {
                        Some((ControlId::Slider(sid), rect)) => {
                            st.open_dropdown = None;
                            if st.config.ui_animation {
                                let pad = (10.0 * st.scale).round() as i32;
                                let tx = rect.x + pad;
                                let tw = (rect.width as i32 - pad * 2).max(1);
                                slider_value_from_x(st, sid, tx, tw, pt.x);
                                st.dragging_slider = Some((sid, tx, tw));
                                start_sb_capture = true;
                            }
                        }
                        Some((ControlId::ScrollbarThumb, _)) => {
                            st.open_dropdown = None;
                            st.last_scroll_at = Some(Instant::now());
                            st.dragging_scrollbar = Some((pt.y, st.scroll_y));
                            start_sb_capture = true;
                        }
                        Some((ControlId::ScrollbarTrack, _)) => {
                            st.open_dropdown = None;
                            st.last_scroll_at = Some(Instant::now());
                            if let (Some(track), Some(thumb)) =
                                (st.scrollbar_track, st.scrollbar_thumb)
                            {
                                let travel = (track.height as i32 - thumb.height as i32).max(1);
                                let rel =
                                    (pt.y - track.y - thumb.height as i32 / 2).clamp(0, travel);
                                st.scroll_y = ((rel as f32 / travel as f32) * st.max_scroll as f32)
                                    .round() as i32;
                                st.dragging_scrollbar = Some((pt.y, st.scroll_y));
                                start_sb_capture = true;
                            }
                        }
                        Some((ControlId::DropdownOption(dd_id, idx), _)) => {
                            st.open_dropdown = None;
                            apply_dropdown_choice(st, dd_id, idx);
                        }
                        Some((ControlId::ThemeSegment(idx), _)) => {
                            if let Some(key) = ["system", "light", "dark"].get(idx).copied() {
                                st.open_dropdown = None;
                                st.config.settings_theme = key.to_string();
                                st.edit_brush_dark = None;
                                persist_config(st, "设置窗口主题已保存", false);
                            }
                        }
                        Some((ControlId::Dropdown(dd_id), rect)) => {
                            if st.open_dropdown.is_some_and(|(cur, _)| cur == dd_id) {
                                st.open_dropdown = None;
                            } else {
                                st.open_dropdown = Some((dd_id, rect));
                            }
                        }
                        Some((ControlId::SearchResult(idx), _)) => {
                            if let Some(&(tab, _, _, ctrl)) = SEARCH_CATALOG.get(idx) {
                                st.open_dropdown = None;
                                st.tab = tab;
                                st.scroll_y = 0;
                                st.search_query.clear();
                                st.highlight_row = Some((ctrl, Instant::now()));
                                st.pending_scroll_to = Some(ctrl);
                                refocus_search_edit = true;
                            }
                        }
                        Some((ControlId::WinMin, _)) => {
                            win_minimize = true;
                        }
                        Some((ControlId::WinMax, _)) => {
                            win_maximize = true;
                        }
                        Some((ControlId::WinClose, _)) => {
                            let _ = unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) };
                        }
                        Some((ControlId::Tab(tab), _)) => {
                            st.open_dropdown = None;
                            if st.tab != tab {
                                st.tab = tab;
                                st.scroll_y = 0;
                            }
                        }
                        Some((ControlId::CheckAutoStart, _)) => {
                            st.open_dropdown = None;
                            st.config.auto_start = !st.config.auto_start;
                            persist_config(st, "设置已自动保存", true);
                        }
                        Some((ControlId::CheckStartupNotification, _)) => {
                            st.open_dropdown = None;
                            st.config.notify_on_startup = !st.config.notify_on_startup;
                            persist_config(st, "设置已自动保存", false);
                        }
                        Some((ControlId::CheckAutoSave, _)) => {
                            st.open_dropdown = None;
                            st.config.auto_save = !st.config.auto_save;
                            persist_config(st, "设置已自动保存", false);
                        }
                        Some((ControlId::CheckShowGuide, _)) => {
                            st.open_dropdown = None;
                            st.config.show_shortcut_guide = !st.config.show_shortcut_guide;
                            persist_config(st, "设置已自动保存", false);
                        }
                        Some((ControlId::CheckUiAnimation, _)) => {
                            st.open_dropdown = None;
                            st.config.ui_animation = !st.config.ui_animation;
                            persist_config(st, "界面动画设置已保存", false);
                        }
                        Some((ControlId::CheckGlassEffect, _)) => {
                            st.open_dropdown = None;
                            st.config.glass_effect = !st.config.glass_effect;
                            sync_acrylic(st);
                            persist_config(st, "毛玻璃效果设置已保存", false);
                        }
                        Some((ControlId::CheckSettingsTranslucent, _)) => {
                            st.open_dropdown = None;
                            st.config.settings_translucent = !st.config.settings_translucent;
                            sync_acrylic(st);
                            persist_config(st, "设置窗口半透明设置已保存", false);
                        }
                        Some((ControlId::CheckPinTopmost, _)) => {
                            st.open_dropdown = None;
                            st.config.pin_default_topmost = !st.config.pin_default_topmost;
                            persist_config(st, "贴图默认置顶设置已保存", false);
                        }
                        Some((ControlId::CheckTextOutline, _)) => {
                            st.open_dropdown = None;
                            st.config.annotation.text_outline = !st.config.annotation.text_outline;
                            persist_config(st, "文本描边默认设置已保存", false);
                        }
                        Some((ControlId::CheckOcrFallback, _)) => {
                            st.open_dropdown = None;
                            st.config.ocr_fallback_windows = !st.config.ocr_fallback_windows;
                            persist_config(st, "设置已自动保存", false);
                        }
                        Some((ControlId::ToggleAiKeyVisibility, _)) => {
                            st.open_dropdown = None;
                            st.show_ai_api_key = !st.show_ai_api_key;
                        }
                        Some((ControlId::ResetPalette, _)) => {
                            st.open_dropdown = None;
                            if st.config.annotation.palette != COLOR_PALETTE {
                                st.config.annotation.palette = COLOR_PALETTE;
                                persist_config(st, "已恢复默认 6 格色板", false);
                            }
                        }
                        Some((ControlId::ResetAnnotationPrefs, _)) => {
                            st.open_dropdown = None;
                            if st.config.annotation != AnnotationPrefs::default() {
                                st.config.annotation = AnnotationPrefs::default();
                                persist_config(st, "已重置标注偏好", false);
                            }
                        }
                        Some((ControlId::BrowseFolder(field), _)) => {
                            st.open_dropdown = None;
                            let cur = path_field_mut(&mut st.config, field).trim().to_string();
                            let initial = (!cur.is_empty()).then(|| PathBuf::from(cur));
                            let title = match field {
                                PathField::SaveDir => "选择截图默认保存目录",
                                PathField::LocalOcrDir => "选择本地 OCR 运行库目录",
                                PathField::PpOcrModels => "选择 PP-OCR 模型文件目录",
                                _ => "选择文件夹",
                            };
                            modal_action = Some(ModalDialogAction::BrowseFolder {
                                field,
                                title,
                                initial,
                            });
                        }
                        Some((ControlId::BrowseFile(field), _)) => {
                            st.open_dropdown = None;
                            let cur = path_field_mut(&mut st.config, field).trim().to_string();
                            let initial = (!cur.is_empty()).then(|| PathBuf::from(cur));
                            let (title, filter) = match field {
                                PathField::LocalOcrBridge => (
                                    "选择本地 OCR 桥接程序",
                                    "可执行文件 (*.exe)\0*.exe\0所有文件 (*.*)\0*.*\0\0",
                                ),
                                PathField::LocalOcrExe => (
                                    "选择本地 OCR 组件",
                                    "OCR 组件 (*.exe;*.bin)\0*.exe;*.bin\0所有文件 (*.*)\0*.*\0\0",
                                ),
                                _ => (
                                    "选择 PP-OCR 推理子进程",
                                    "可执行文件 (*.exe)\0*.exe\0所有文件 (*.*)\0*.*\0\0",
                                ),
                            };
                            modal_action = Some(ModalDialogAction::BrowseFile {
                                field,
                                title,
                                filter,
                                initial,
                            });
                        }
                        Some((ControlId::ClearPath(field), _)) => {
                            st.open_dropdown = None;
                            let slot = path_field_mut(&mut st.config, field);
                            if !slot.is_empty() {
                                slot.clear();
                                persist_config(st, "路径已清除", false);
                            }
                        }
                        Some((ControlId::ExportConfig, _)) => {
                            st.open_dropdown = None;
                            modal_action = Some(ModalDialogAction::ExportConfig {
                                toml: st.config.to_toml_string(),
                            });
                        }
                        Some((ControlId::ImportConfig, _)) => {
                            st.open_dropdown = None;
                            modal_action = Some(ModalDialogAction::ImportConfig);
                        }
                        Some((ControlId::ExportLog, _)) => {
                            st.open_dropdown = None;
                            modal_action = Some(ModalDialogAction::ExportLog {
                                config: Box::new(st.config.clone()),
                            });
                        }
                        Some((ControlId::Input(inp), rect)) => {
                            st.open_dropdown = None;
                            st.focused_input = Some(inp);
                            st.syncing_edit = true;
                            hide_edit = None;
                            let val = input_field_mut(&mut st.config, inp).clone();
                            let mask = inp == InputId::AiOcrApiKey && !st.show_ai_api_key;
                            open_edit = Some((st.inline_edit, val, rect, st.scale, mask));
                        }
                        Some((ControlId::RecordHotkey(target), _)) => {
                            st.open_dropdown = None;
                            if st.recording_hotkey == Some(target) {
                                st.recording_hotkey = None;
                                st.saved_notice = None;
                            } else {
                                st.recording_hotkey = Some(target);
                                set_notice(
                                    st,
                                    NoticeKind::Success,
                                    "请按下新的全局快捷键（Esc 取消）",
                                    false,
                                );
                            }
                        }
                        Some((ControlId::AddCaptureHotkey, _)) => {
                            st.open_dropdown = None;
                            if st.recording_hotkey == Some(HotkeyTarget::NewCaptureExtra) {
                                st.recording_hotkey = None;
                                st.saved_notice = None;
                            } else if st.config.hotkey_capture_extra.len()
                                < MAX_EXTRA_CAPTURE_HOTKEYS
                            {
                                st.recording_hotkey = Some(HotkeyTarget::NewCaptureExtra);
                                set_notice(
                                    st,
                                    NoticeKind::Success,
                                    "请按下要添加的全局截图快捷键（Esc 取消）",
                                    false,
                                );
                            }
                        }
                        Some((ControlId::RemoveCaptureHotkey(idx), _)) => {
                            st.open_dropdown = None;
                            st.recording_hotkey = None;
                            if idx < st.config.hotkey_capture_extra.len() {
                                st.config.hotkey_capture_extra.remove(idx);
                                persist_config(st, "已移除附加截图快捷键", false);
                            }
                        }
                        Some((ControlId::ResetHotkey(target), _)) => {
                            st.open_dropdown = None;
                            st.recording_hotkey = None;
                            match target {
                                HotkeyTarget::Capture => {
                                    if !st.config.hotkey_capture.is_empty() {
                                        st.config.hotkey_capture.clear();
                                        persist_config(st, "已清除全局快捷键", false);
                                    }
                                }
                                HotkeyTarget::DelayedCapture => {
                                    if !st.config.hotkey_delayed_capture.is_empty() {
                                        st.config.hotkey_delayed_capture.clear();
                                        persist_config(st, "已清除延迟截图快捷键", false);
                                    }
                                }
                                HotkeyTarget::QuickCopy => {
                                    if !st.config.hotkey_quick_copy.is_empty() {
                                        st.config.hotkey_quick_copy.clear();
                                        persist_config(st, "已清除全局快捷键", false);
                                    }
                                }
                                HotkeyTarget::Pin => {
                                    if !st.config.hotkey_pin.is_empty() {
                                        st.config.hotkey_pin.clear();
                                        persist_config(st, "已清除全局快捷键", false);
                                    }
                                }
                                HotkeyTarget::TogglePins => {
                                    if !st.config.hotkey_toggle_pins.is_empty() {
                                        st.config.hotkey_toggle_pins.clear();
                                        persist_config(st, "已清除全局快捷键", false);
                                    }
                                }
                                HotkeyTarget::RecordStop => {
                                    let def = crate::config::DEFAULT_RECORD_STOP_HOTKEY;
                                    if st.config.hotkey_record_stop != def {
                                        st.config.hotkey_record_stop = def.to_string();
                                        persist_config(st, "已恢复默认停止录屏快捷键", false);
                                    }
                                }
                                HotkeyTarget::CaptureExtra(idx) => {
                                    if idx < st.config.hotkey_capture_extra.len() {
                                        st.config.hotkey_capture_extra.remove(idx);
                                        persist_config(st, "已移除附加截图快捷键", false);
                                    }
                                }
                                HotkeyTarget::NewCaptureExtra => {}
                            }
                        }
                        Some((ControlId::BrowseDataDir, _)) => {
                            st.open_dropdown = None;
                            modal_action = Some(ModalDialogAction::BrowseDataDir {
                                initial: Some(AppConfig::app_data_dir()),
                            });
                        }
                        Some((ControlId::ResetDataDir, _)) => {
                            st.open_dropdown = None;
                            if AppConfig::is_custom_data_dir() {
                                modal_action = Some(ModalDialogAction::ResetDataDir);
                            }
                        }
                        Some((ControlId::CheckUpdate, _)) => {
                            st.open_dropdown = None;
                            let installing = st.update_available.is_some()
                                && !st.update_checking
                                && !st.update_installing;
                            modal_action =
                                Some(ModalDialogAction::CheckOrInstallUpdate { installing });
                        }
                        Some((ControlId::OpenConfigDir, _)) => {
                            st.open_dropdown = None;
                            let dir = AppConfig::app_data_dir();
                            let _ = std::fs::create_dir_all(&dir);
                            let _ = Command::new("explorer").arg(dir).spawn();
                        }
                        Some((ControlId::OpenSaveDir, _)) => {
                            st.open_dropdown = None;
                            let dir = PathBuf::from(&st.config.save_dir);
                            let _ = std::fs::create_dir_all(&dir);
                            let _ = Command::new("explorer").arg(dir).spawn();
                        }
                        Some((ControlId::OpenIssue, _)) => {
                            st.open_dropdown = None;
                            let _ = Command::new("explorer")
                                .arg("https://github.com/just4pepsi/RustPin/issues")
                                .spawn();
                        }
                        Some((ControlId::OpenRepository, _)) => {
                            st.open_dropdown = None;
                            let _ = Command::new("explorer")
                                .arg("https://github.com/just4pepsi/RustPin")
                                .spawn();
                        }
                        Some((ControlId::AutoDetectLocalOcr, _)) => {
                            st.open_dropdown = None;
                            let detected = detect_local_ocr_paths();
                            let mut found_any = false;
                            if let Some(p) = detected.bridge_exe {
                                st.config.local_ocr_bridge = p.to_string_lossy().into_owned();
                                found_any = true;
                            }
                            if let Some(p) = detected.ocr_exe_path {
                                st.config.local_ocr_exe = p.to_string_lossy().into_owned();
                                found_any = true;
                            }
                            if let Some(p) = detected.runtime_dir {
                                st.config.local_ocr_dir = p.to_string_lossy().into_owned();
                                found_any = true;
                            }
                            if found_any {
                                persist_config(st, "已自动填充检测路径", false);
                            } else {
                                set_notice(st, NoticeKind::Warning, "未检测到本地组件", true);
                            }
                        }
                        Some((ControlId::TestAiOcr, _)) => {
                            st.open_dropdown = None;
                            let ocr_cfg = st.config.to_ocr_config();
                            let engine = AiVisionOcrEngine::new(ocr_cfg.ai_vision);
                            if !st.ai_testing && rustpin_ocr::OcrEngine::is_available(&engine) {
                                st.ai_testing = true;
                                st.ai_test_status = None;
                                let hwnd_raw = hwnd.0 as isize;
                                std::thread::spawn(move || {
                                    let res = engine.test_connection().map_err(|e| e.to_string());
                                    let payload = Box::into_raw(Box::new(res));
                                    unsafe {
                                        let _ = PostMessageW(
                                            HWND(hwnd_raw as *mut _),
                                            WM_AI_TEST_DONE,
                                            WPARAM(0),
                                            LPARAM(payload as isize),
                                        );
                                    }
                                });
                            }
                        }
                        Some((ControlId::ResetDefaults, _)) => {
                            st.open_dropdown = None;
                            if st.confirm_reset {
                                clear_reset_confirm(st);
                                st.config = AppConfig::default();
                                st.ai_test_status = None;
                                persist_config(st, "已恢复全部默认设置", true);
                            } else {
                                st.confirm_reset = true;
                                let _ = SetTimer(
                                    hwnd,
                                    TIMER_RESET_CONFIRM,
                                    RESET_CONFIRM_DURATION_MS,
                                    None,
                                );
                                set_notice(
                                    st,
                                    NoticeKind::Warning,
                                    "请再次点击「恢复默认设置」按钮确认恢复",
                                    true,
                                );
                            }
                        }
                        None => {
                            st.open_dropdown = None;
                        }
                    }
                    if st.config.ui_animation {
                        let toggled = [
                            (
                                ControlId::CheckAutoStart,
                                pre_cfg.auto_start,
                                st.config.auto_start,
                            ),
                            (
                                ControlId::CheckStartupNotification,
                                pre_cfg.notify_on_startup,
                                st.config.notify_on_startup,
                            ),
                            (
                                ControlId::CheckAutoSave,
                                pre_cfg.auto_save,
                                st.config.auto_save,
                            ),
                            (
                                ControlId::CheckShowGuide,
                                pre_cfg.show_shortcut_guide,
                                st.config.show_shortcut_guide,
                            ),
                            (
                                ControlId::CheckUiAnimation,
                                pre_cfg.ui_animation,
                                st.config.ui_animation,
                            ),
                            (
                                ControlId::CheckGlassEffect,
                                pre_cfg.glass_effect,
                                st.config.glass_effect,
                            ),
                            (
                                ControlId::CheckSettingsTranslucent,
                                pre_cfg.settings_translucent,
                                st.config.settings_translucent,
                            ),
                            (
                                ControlId::CheckPinTopmost,
                                pre_cfg.pin_default_topmost,
                                st.config.pin_default_topmost,
                            ),
                            (
                                ControlId::CheckTextOutline,
                                pre_cfg.annotation.text_outline,
                                st.config.annotation.text_outline,
                            ),
                            (
                                ControlId::CheckOcrFallback,
                                pre_cfg.ocr_fallback_windows,
                                st.config.ocr_fallback_windows,
                            ),
                        ]
                        .into_iter()
                        .find(|(cid, old, new)| old != new && hit.is_some_and(|h| h.id == *cid));
                        if let Some((cid, _, new_v)) = toggled {
                            st.toggle_anim = Some((cid, new_v, Instant::now()));
                            let _ = SetTimer(hwnd, TIMER_TOGGLE_ANIM, 16, None);
                        }
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                }
            });
            if win_minimize {
                let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
            }
            if win_maximize {
                unsafe {
                    if IsZoomed(hwnd).as_bool() {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                    } else {
                        let _ = ShowWindow(hwnd, SW_MAXIMIZE);
                    }
                }
            }
            if refocus_search_edit {
                if let Some(sed) =
                    SETTINGS_WIN.with(|slot| slot.borrow().as_ref().map(|st| st.search_edit))
                {
                    unsafe {
                        let _ = SetWindowTextW(sed, &HSTRING::from(""));
                        let _ = SetFocus(hwnd);
                    }
                    SETTINGS_WIN.with(|slot| {
                        if let Some(st) = slot.borrow_mut().as_mut() {
                            st.syncing_edit = false;
                        }
                    });
                    unsafe {
                        let _ = SetTimer(hwnd, TIMER_SEARCH_HIGHLIGHT, 1000, None);
                    }
                }
            }
            if start_sb_capture {
                SetCapture(hwnd);
            }
            if let Some(ed) = hide_edit {
                let _ = ShowWindow(ed, SW_HIDE);
            }
            if let Some(action) = modal_action {
                run_modal_dialog(hwnd, action);
            }
            if blur_search {
                let _ = unsafe { SetFocus(hwnd) };
            }
            if let Some((ed, val, rect, scale, mask)) = open_edit {
                let pad_x = (10.0 * scale).round() as i32;
                let edit_h = (20.0 * scale).round() as i32;
                let edit_y = rect.y + ((rect.height as i32 - edit_h) / 2).max(2);
                SendMessageW(
                    ed,
                    EM_SETPASSWORDCHAR,
                    WPARAM(if mask { 0x2022 } else { 0 }),
                    LPARAM(0),
                );
                let _ = SetWindowTextW(ed, &HSTRING::from(val));
                let _ = MoveWindow(
                    ed,
                    rect.x + pad_x,
                    edit_y,
                    (rect.width as i32 - pad_x * 2).max(20),
                    edit_h,
                    true,
                );
                let _ = ShowWindow(ed, SW_SHOW);
                let _ = SetFocus(ed);
                SendMessageW(ed, EM_SETSEL, WPARAM(0), LPARAM(-1));
                SETTINGS_WIN.with(|slot| {
                    if let Some(st) = slot.borrow_mut().as_mut() {
                        st.syncing_edit = false;
                    }
                });
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let raw_vk = wparam.0 as u16;
            // 中文输入法激活时按下字母或 ~ 会收到 VK_PROCESSKEY (0xE5)，需还原真实物理虚拟键码。
            let vk = if raw_vk == VK_PROCESSKEY.0 {
                let imm_vk = ImmGetVirtualKey(hwnd);
                if imm_vk != 0 && imm_vk != VK_PROCESSKEY.0 as u32 {
                    imm_vk as u16
                } else {
                    let scan = ((lparam.0 >> 16) & 0xFF) as u32;
                    let mapped = MapVirtualKeyW(scan, MAPVK_VSC_TO_VK);
                    if mapped != 0 {
                        mapped as u16
                    } else {
                        raw_vk
                    }
                }
            } else {
                raw_vk
            };
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let alt = GetKeyState(VK_MENU.0 as i32) < 0;
            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
            let handled = handle_settings_key(hwnd, vk, ctrl, alt, shift);
            if handled {
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        // Windows 下 PrintScreen (VK_SNAPSHOT) 仅触发 WM_KEYUP / WM_SYSKEYUP，不会触发 WM_KEYDOWN。
        WM_KEYUP | WM_SYSKEYUP if wparam.0 as u16 == VK_SNAPSHOT.0 => {
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let alt = GetKeyState(VK_MENU.0 as i32) < 0;
            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
            let handled = SETTINGS_WIN.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .is_some_and(|st| st.recording_hotkey.is_some())
            }) && handle_settings_key(hwnd, VK_SNAPSHOT.0, ctrl, alt, shift);
            if handled {
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_DESTROY => {
            let _ = KillTimer(hwnd, TIMER_UPDATE);
            let _ = KillTimer(hwnd, TIMER_NOTICE_HIDE);
            let _ = KillTimer(hwnd, TIMER_RESET_CONFIRM);
            let _ = KillTimer(hwnd, TIMER_SEARCH_HIGHLIGHT);
            let _ = KillTimer(hwnd, TIMER_TOGGLE_ANIM);
            let _ = KillTimer(hwnd, TIMER_SCROLLBAR);
            let cleanup = SETTINGS_WIN.with(|slot| {
                slot.borrow_mut()
                    .take()
                    .map(|st| (st.inline_edit_font, st.edit_brush, st.search_brush))
            });
            if let Some((f, brush, sbrush)) = cleanup {
                let _ = DeleteObject(f);
                if !brush.0.is_null() {
                    let _ = DeleteObject(brush);
                }
                if !sbrush.0.is_null() {
                    let _ = DeleteObject(sbrush);
                }
            }
            crate::memory::reclaim_after_transient_close();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn handle_settings_key(hwnd: HWND, vk: u16, ctrl: bool, alt: bool, shift: bool) -> bool {
    let mut handled = false;
    SETTINGS_WIN.with(|slot| {
        if let Some(st) = slot.borrow_mut().as_mut() {
            if let Some(target) = st.recording_hotkey {
                handled = true;
                if vk == VK_ESCAPE.0 {
                    st.recording_hotkey = None;
                    st.saved_notice = None;
                } else if let Some(formatted) = format_hotkey(ctrl, alt, shift, vk) {
                    if is_hotkey_taken(&st.config, &formatted, target) {
                        set_notice(
                            st,
                            NoticeKind::Warning,
                            format!("{formatted} 已被其他全局快捷键使用，请换一个组合"),
                            true,
                        );
                    } else {
                        match target {
                            HotkeyTarget::Capture => st.config.hotkey_capture = formatted,
                            HotkeyTarget::CaptureExtra(idx) => {
                                if let Some(slot) = st.config.hotkey_capture_extra.get_mut(idx) {
                                    *slot = formatted;
                                }
                            }
                            HotkeyTarget::NewCaptureExtra => {
                                if st.config.hotkey_capture_extra.len() < MAX_EXTRA_CAPTURE_HOTKEYS
                                {
                                    st.config.hotkey_capture_extra.push(formatted);
                                }
                            }
                            HotkeyTarget::QuickCopy => st.config.hotkey_quick_copy = formatted,
                            HotkeyTarget::DelayedCapture => st.config.hotkey_delayed_capture = formatted,
                            HotkeyTarget::Pin => st.config.hotkey_pin = formatted,
                            HotkeyTarget::TogglePins => st.config.hotkey_toggle_pins = formatted,
                            HotkeyTarget::RecordStop => st.config.hotkey_record_stop = formatted,
                        }
                        st.recording_hotkey = None;
                        persist_config(st, "全局快捷键已生效", false);
                    }
                } else if !matches!(vk as u32, 0x10 | 0x11 | 0x12 | 0xA0..=0xA5 | 0x5B | 0x5C) {
                    set_notice(
                        st,
                        NoticeKind::Warning,
                        "字母/数字键需搭配 Ctrl / Alt / Shift 组合使用（单键支持 ~ / F1~F24 / PrintScreen / 小键盘）",
                        false,
                    );
                }
                unsafe {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            } else if vk == VK_ESCAPE.0 {
                handled = true;
                st.open_dropdown = None;
                clear_reset_confirm(st);
                unsafe {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
        }
    });
    handled
}

unsafe fn poll_update_events(hwnd: HWND) -> LRESULT {
    let mut installed = false;
    let mut state_changed = false;
    SETTINGS_WIN.with(|slot| {
        if let Some(st) = slot.borrow_mut().as_mut() {
            let mut finished = false;
            if let Some(rx) = &st.update_events {
                for event in rx.try_iter() {
                    match event {
                        UpdateEvent::Checked(check) => {
                            st.config.record_update_check(&check, false);
                            sync_cached_from_check_result(&check.result);
                            let target = CONTROLLER_HWND.with(|slot| *slot.borrow());
                            if !target.0.is_null() {
                                let payload =
                                    Box::into_raw(Box::new(crate::updater::ReleaseCheck {
                                        result: check.result.clone(),
                                        etag: check.etag.clone(),
                                    }));
                                if PostMessageW(
                                    target,
                                    WM_SETTINGS_UPDATE_CHECKED,
                                    WPARAM(0),
                                    LPARAM(payload as isize),
                                )
                                .is_err()
                                {
                                    drop(Box::from_raw(payload));
                                }
                            }
                            (st.active_hotkeys, _) = (st.on_saved)(st.config.clone());
                            let res = check.result;
                            finished = true;
                            state_changed = true;
                            st.update_checking = false;
                            st.update_available = None;
                            st.update_status = Some(match res {
                                UpdateCheckResult::UpToDate { current, source } => (
                                    true,
                                    format!("✓ 当前已是最新版本 (v{current} · {})", source.label()),
                                    None,
                                ),
                                UpdateCheckResult::UpdateAvailable {
                                    current,
                                    latest,
                                    url,
                                    source,
                                } => {
                                    st.update_available = Some((latest.clone(), source));
                                    (
                                        true,
                                        format!(
                                            "发现新版本 {latest}（当前 v{current} · {}）",
                                            source.label()
                                        ),
                                        Some(url),
                                    )
                                }
                                UpdateCheckResult::NoReleasePublished { current } => (
                                    true,
                                    format!("暂未发布线上 Release（当前 v{current}）"),
                                    None,
                                ),
                                UpdateCheckResult::NotModified => {
                                    (true, "检查完成，更新清单未变化".into(), None)
                                }
                                UpdateCheckResult::Failed(err) => (false, format!("✗ {err}"), None),
                            });
                        }
                        UpdateEvent::Progress(p) => {
                            st.download_progress = Some(p);
                            let tag_prefix = st
                                .update_available
                                .as_ref()
                                .map(|(tag, _)| format!("正在更新至 {tag}："))
                                .unwrap_or_else(|| "正在下载并校验：".to_string());
                            let message = match p.total {
                                Some(total) => format!(
                                    "{tag_prefix}{}%",
                                    (p.received.saturating_mul(100) / total.max(1)).min(100)
                                ),
                                None => {
                                    format!("{tag_prefix}{} MB", p.received / (1024 * 1024))
                                }
                            };
                            st.update_status = Some((
                                true,
                                message,
                                st.update_status.as_ref().and_then(|s| s.2.clone()),
                            ));
                        }
                        UpdateEvent::Installed(Ok(())) => {
                            installed = true;
                            finished = true;
                        }
                        UpdateEvent::Installed(Err(err)) => {
                            st.update_status = Some((false, format!("更新失败：{err}"), None));
                            finished = true;
                        }
                    }
                }
            }
            if finished {
                st.update_checking = false;
                st.update_installing = false;
                st.update_events = None;
                let _ = KillTimer(hwnd, TIMER_UPDATE);
            }
            let _ = InvalidateRect(hwnd, None, false);
        }
    });
    if state_changed {
        notify_controller_update_state();
    }
    if installed {
        PostQuitMessage(0);
    }
    LRESULT(0)
}

fn apply_dropdown_choice(st: &mut SettingsState, dd_id: DropdownId, idx: usize) {
    match dd_id {
        DropdownId::SettingsTheme => {
            if let Some(&(key, _)) = SETTINGS_THEME_OPTIONS.get(idx) {
                st.config.settings_theme = key.to_string();
                st.edit_brush_dark = None;
                persist_config(st, "设置窗口主题已保存", false);
                let _ = unsafe { InvalidateRect(st.inline_edit, None, false) };
                let _ = unsafe { InvalidateRect(st.search_edit, None, false) };
            }
        }
        DropdownId::HistoryLimit => {
            if let Some(&(v, _)) = HISTORY_LIMIT_OPTIONS.get(idx) {
                st.config.history_limit = v;
                persist_config(st, "设置已自动保存", false);
            }
        }
        DropdownId::SnapMode => {
            if let Some(&(v, _)) = SNAP_MODE_OPTIONS.get(idx) {
                st.config.default_window_snap = v;
                persist_config(st, "设置已自动保存", false);
            }
        }
        DropdownId::PinCardStyle => {
            if let Some(&(k, _)) = PIN_CARD_STYLE_OPTIONS.get(idx) {
                st.config.pin_card_style = k.to_string();
                persist_config(st, "贴图光晕外观已实时更新", false);
            }
        }
        DropdownId::PinDoubleClick => {
            if let Some(&(k, _)) = PIN_DBLCLK_OPTIONS.get(idx) {
                st.config.pin_double_click = k.to_string();
                persist_config(st, "贴图双击操作已保存", false);
            }
        }
        DropdownId::SaveNameFormat => {
            if let Some(&(k, _)) = SAVE_NAME_FORMAT_OPTIONS.get(idx) {
                st.config.save_name_format = k.to_string();
                persist_config(st, "文件命名格式已保存", false);
            }
        }
        DropdownId::AnnoThickness => {
            if let Some(&(v, _)) = ANNO_THICKNESS_OPTIONS.get(idx) {
                st.config.annotation.thickness = v;
                persist_config(st, "默认线宽已保存", false);
            }
        }
        DropdownId::AnnoTextSize => {
            if let Some(&(v, _)) = ANNO_TEXT_SIZE_OPTIONS.get(idx) {
                st.config.annotation.text_size = v;
                persist_config(st, "默认字号已保存", false);
            }
        }
        DropdownId::AnnoCornerRadius => {
            if let Some(&(v, _)) = ANNO_CORNER_RADIUS_OPTIONS.get(idx) {
                st.config.annotation.shape_corner_radius = v;
                persist_config(st, "默认圆角已保存", false);
            }
        }
        DropdownId::WatermarkAngle => {
            if let Some(&(v, _)) = WATERMARK_ANGLE_OPTIONS.get(idx) {
                st.config.annotation.watermark_angle = v;
                persist_config(st, "水印角度已保存", false);
            }
        }
        DropdownId::WatermarkOpacity => {
            if let Some(&(v, _)) = WATERMARK_OPACITY_OPTIONS.get(idx) {
                st.config.annotation.watermark_opacity = v;
                persist_config(st, "水印不透明度已保存", false);
            }
        }
        DropdownId::OcrEngine => {
            if let Some(&(k, _)) = OCR_OPTIONS.get(idx) {
                st.config.ocr_engine = k.to_string();
                persist_config(st, "OCR 引擎已保存", false);
            }
        }
        DropdownId::AiProtocol => {
            if let Some(&(k, _)) = AI_PROTOCOL_OPTIONS.get(idx) {
                st.config.ai_ocr_protocol = k.to_string();
                st.ai_test_status = None;
                persist_config(st, "接口协议已保存", false);
            }
        }
        DropdownId::UpdateInterval => {
            if let Some(&(key, _)) = UPDATE_INTERVAL_OPTIONS.get(idx) {
                st.config.update_check_interval = key.into();
                st.config.auto_check_update = key != "manual";
                if key == "manual" {
                    crate::toast::close_toast();
                }
                persist_config(st, "检查频率已保存", false);
                notify_controller_update_state();
            }
        }
        DropdownId::UpdateSource => {
            if st.update_checking || st.update_installing {
                return;
            }
            if let Some(&(key, _)) = UPDATE_SOURCE_OPTIONS.get(idx) {
                st.config.update_source = key.to_string();
                st.config.update_etag.clear();
                st.config.last_check_time = 0;
                st.config.update_retry_at = 0;
                st.config.update_failures = 0;
                set_cached_available_update(None);
                st.update_available = None;
                st.update_status = None;
                persist_config(st, "更新源已保存", false);
            }
        }
    }
}

/// 在释放 `SETTINGS_WIN` 借用后执行模态系统文件/目录对话框，彻底规避嵌套消息循环重入 panic。
fn run_modal_dialog(hwnd: HWND, action: ModalDialogAction) {
    match action {
        ModalDialogAction::CheckOrInstallUpdate { installing } => {
            if installing
                && (crate::record_ui::is_recording_or_paused() || crate::pin::has_open_pins())
            {
                let msg: Vec<u16> =
                    "当前正在录屏或存在未保存的贴图，继续更新重启可能导致丢失。确定继续更新吗？\0"
                        .encode_utf16()
                        .collect();
                let title: Vec<u16> = "确认更新\0".encode_utf16().collect();
                let r = unsafe {
                    MessageBoxW(
                        hwnd,
                        PCWSTR(msg.as_ptr()),
                        PCWSTR(title.as_ptr()),
                        MB_YESNO | MB_ICONWARNING,
                    )
                };
                if r != IDYES {
                    return;
                }
            }
            // 在借用外只短暂借用一次更新判断（消息循环期间不能持有借用）：
            // start_check_or_install_update 仅依赖 st 做更新状态字段读写；用 try_borrow_mut 执行即可，若期间弹出的确认框已结束、当前无嵌套消息。
            SETTINGS_WIN.with(|slot| {
                if let Ok(mut g) = slot.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        start_check_or_install_update(hwnd, st);
                    }
                }
            });
        }
        ModalDialogAction::BrowseFolder {
            field,
            title,
            initial,
        } => {
            let Some(chosen) = pick_folder_dialog(hwnd, title, initial.as_deref()) else {
                return;
            };
            let path_str = chosen.to_string_lossy().into_owned();
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    *path_field_mut(&mut st.config, field) = path_str;
                    persist_config(st, "目录路径已更新", false);
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            });
        }
        ModalDialogAction::BrowseFile {
            field,
            title,
            filter,
            initial,
        } => {
            let Some(chosen) = pick_file_dialog(hwnd, title, filter, initial.as_deref()) else {
                return;
            };
            let path_str = chosen.to_string_lossy().into_owned();
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    *path_field_mut(&mut st.config, field) = path_str;
                    persist_config(st, "文件路径已更新", false);
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            });
        }
        ModalDialogAction::BrowseDataDir { initial } => {
            let Some(chosen) = pick_folder_dialog(
                hwnd,
                "选择程序配置与数据目录（存放配置、截图历史与日志）",
                initial.as_deref(),
            ) else {
                return;
            };
            switch_data_dir(hwnd, Some(chosen.as_path()));
        }
        ModalDialogAction::ResetDataDir => {
            switch_data_dir(hwnd, None);
        }
        ModalDialogAction::ExportConfig { toml } => {
            let Some(dest) = save_file_dialog(
                hwnd,
                "导出配置文件",
                "TOML 配置文件 (*.toml)\0*.toml\0所有文件 (*.*)\0*.*\0\0",
                "toml",
                "RustPin_config.toml",
                Some(&AppConfig::app_data_dir()),
            ) else {
                return;
            };
            let write_res = std::fs::write(&dest, toml);
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    match write_res {
                        Ok(()) => set_notice(st, NoticeKind::Success, "配置文件已导出", true),
                        Err(err) => {
                            set_notice(st, NoticeKind::Warning, format!("导出失败：{err}"), true);
                        }
                    }
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            });
        }
        ModalDialogAction::ImportConfig => {
            let Some(src) = pick_file_dialog(
                hwnd,
                "选择要导入的 RustPin 配置文件",
                "TOML 配置文件 (*.toml)\0*.toml\0所有文件 (*.*)\0*.*\0\0",
                Some(&AppConfig::app_data_dir()),
            ) else {
                return;
            };
            let read_res = std::fs::read_to_string(&src);
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    match read_res {
                        Ok(content) => {
                            st.config = AppConfig::from_toml_str(&content);
                            st.ai_test_status = None;
                            persist_config(st, "配置文件已导入并生效", true);
                        }
                        Err(err) => {
                            set_notice(st, NoticeKind::Warning, format!("读取失败：{err}"), true);
                        }
                    }
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            });
        }
        ModalDialogAction::ExportLog { config } => {
            let default_name = crate::logging::default_export_log_filename();
            let initial_dir = crate::logging::default_export_log_dir();
            let Some(dest) = save_file_dialog(
                hwnd,
                "导出诊断日志",
                "日志文件 (*.log)\0*.log\0文本文件 (*.txt)\0*.txt\0所有文件 (*.*)\0*.*\0\0",
                "log",
                &default_name,
                Some(&initial_dir),
            ) else {
                return;
            };
            let report = crate::logging::build_diagnostic_log(&config);
            let write_res = std::fs::write(&dest, report);
            SETTINGS_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    match write_res {
                        Ok(()) => set_notice(st, NoticeKind::Success, "诊断日志已导出", true),
                        Err(err) => {
                            set_notice(
                                st,
                                NoticeKind::Warning,
                                format!("导出日志失败：{err}"),
                                true,
                            );
                        }
                    }
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            });
        }
    }
}

fn canonical_hotkey_label(spec: &str) -> String {
    let trimmed = spec.trim();
    parse_hotkey(trimmed)
        .map(|p| p.label)
        .unwrap_or_else(|| trimmed.to_string())
}

fn is_hotkey_taken(cfg: &AppConfig, candidate: &str, exclude: HotkeyTarget) -> bool {
    if exclude != HotkeyTarget::Capture
        && canonical_hotkey_label(&cfg.hotkey_capture).eq_ignore_ascii_case(candidate)
    {
        return true;
    }
    for (idx, extra) in cfg.hotkey_capture_extra.iter().enumerate() {
        if exclude != HotkeyTarget::CaptureExtra(idx) && extra.eq_ignore_ascii_case(candidate) {
            return true;
        }
    }
    if exclude != HotkeyTarget::QuickCopy
        && canonical_hotkey_label(&cfg.hotkey_quick_copy).eq_ignore_ascii_case(candidate)
    {
        return true;
    }
    if exclude != HotkeyTarget::DelayedCapture
        && canonical_hotkey_label(&cfg.hotkey_delayed_capture).eq_ignore_ascii_case(candidate)
    {
        return true;
    }
    if exclude != HotkeyTarget::Pin
        && canonical_hotkey_label(&cfg.hotkey_pin).eq_ignore_ascii_case(candidate)
    {
        return true;
    }
    if exclude != HotkeyTarget::TogglePins
        && canonical_hotkey_label(&cfg.hotkey_toggle_pins).eq_ignore_ascii_case(candidate)
    {
        return true;
    }
    if exclude != HotkeyTarget::RecordStop
        && canonical_hotkey_label(&cfg.hotkey_record_stop).eq_ignore_ascii_case(candidate)
    {
        return true;
    }
    false
}

fn switch_data_dir(hwnd: HWND, target: Option<&std::path::Path>) {
    let current = SETTINGS_WIN.with(|slot| slot.borrow().as_ref().map(|st| st.config.clone()));
    let Some(current) = current else {
        return;
    };
    let result = AppConfig::change_data_dir(&current, target);
    SETTINGS_WIN.with(|slot| {
        if let Some(st) = slot.borrow_mut().as_mut() {
            match result {
                Ok(DataDirSwitchOutcome::Unchanged) => {
                    set_notice(st, NoticeKind::Success, "当前已使用该配置目录", true);
                }
                Ok(DataDirSwitchOutcome::Migrated(loaded)) => {
                    st.config = loaded;
                    let (active, warn_msg) = (st.on_saved)(st.config.clone());
                    st.active_hotkeys = active;
                    if let Some(w) = warn_msg {
                        set_notice(st, NoticeKind::Warning, w, true);
                    } else {
                        set_notice(
                            st,
                            NoticeKind::Success,
                            "已迁移配置、截图历史与日志到新目录",
                            true,
                        );
                    }
                }
                Ok(DataDirSwitchOutcome::SwitchedExisting(loaded)) => {
                    st.config = loaded;
                    let (active, warn_msg) = (st.on_saved)(st.config.clone());
                    st.active_hotkeys = active;
                    if let Some(w) = warn_msg {
                        set_notice(st, NoticeKind::Warning, w, true);
                    } else {
                        set_notice(
                            st,
                            NoticeKind::Success,
                            "已切换至目标目录中的已有配置",
                            true,
                        );
                    }
                }
                Err(err) => {
                    set_notice(st, NoticeKind::Warning, err, true);
                }
            }
            unsafe {
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
    });
}

fn read_edit_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let written = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..written as usize])
    }
}

fn apply_edit_text(st: &mut SettingsState, inp: InputId) {
    let mut text = read_edit_text(st.inline_edit);
    if inp == InputId::FilePrefix {
        text.retain(|ch| !matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'));
    }
    let trimmed = text.trim_matches('"').to_string();
    let slot = input_field_mut(&mut st.config, inp);
    if *slot != trimmed {
        *slot = trimmed;
        if matches!(
            inp,
            InputId::AiOcrEndpoint | InputId::AiOcrModel | InputId::AiOcrApiKey
        ) {
            st.ai_test_status = None;
        }
        persist_config(st, "设置已自动保存", false);
    }
}

/// 单行原生 EDIT 子类过程：补齐 Ctrl+A 全选，并拦截 Enter/Esc 结束编辑且消除系统提示音。
unsafe extern "system" fn inline_edit_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_PAINT {
        let empty_search = SETTINGS_WIN.with(|s| {
            s.try_borrow().ok().and_then(|guard| {
                let st = guard.as_ref()?;
                if hwnd == st.search_edit && st.search_query.is_empty() {
                    Some((
                        st.inline_edit_font,
                        st.scale,
                        settings_dark_mode(&st.config.settings_theme),
                    ))
                } else {
                    None
                }
            })
        });
        if let Some((hfont, _scale, dark)) = empty_search {
            unsafe {
                use windows::Win32::Graphics::Gdi::{
                    DrawTextW, SetBkMode, DT_LEFT, DT_SINGLELINE, DT_VCENTER, TRANSPARENT,
                };
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let orig_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
                let orig_proc: WNDPROC = std::mem::transmute::<isize, WNDPROC>(orig_ptr);
                CallWindowProcW(orig_proc, hwnd, WM_PAINT, WPARAM(hdc.0 as usize), LPARAM(0));
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                rc.left = 1;
                let dim = if dark {
                    Rgba::new(0x65, 0x6C, 0x78, 0xFF)
                } else {
                    Rgba::new(0x9A, 0xA0, 0xAB, 0xFF)
                };
                let _ = SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, colorref_of(dim));
                let prev_f = SelectObject(hdc, hfont);
                let mut wide: Vec<u16> = "搜索设置".encode_utf16().collect();
                DrawTextW(
                    hdc,
                    &mut wide,
                    &mut rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                SelectObject(hdc, prev_f);
                let _ = EndPaint(hwnd, &ps);
            }
            return LRESULT(0);
        }
    }
    match msg {
        WM_PAINT
            if SETTINGS_WIN.with(|s| {
                s.try_borrow()
                    .map(|g| g.as_ref().is_some_and(|st| st.acrylic_active))
                    .unwrap_or(false)
            }) =>
        {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            rc.left = 0;
            rc.top = 0;
            let orig_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            let orig_proc: WNDPROC = std::mem::transmute::<isize, WNDPROC>(orig_ptr);
            let mut target_dc = HDC::default();
            let hbp = BeginBufferedPaint(hdc, &rc, BPBF_TOPDOWNDIB, None, &mut target_dc);
            if hbp != 0 {
                CallWindowProcW(
                    orig_proc,
                    hwnd,
                    WM_PAINT,
                    WPARAM(target_dc.0 as usize),
                    LPARAM(0),
                );
                let _ = BufferedPaintSetAlpha(hbp, Some(&rc), 255);
                let _ = EndBufferedPaint(hbp, true);
            } else {
                CallWindowProcW(orig_proc, hwnd, WM_PAINT, wparam, lparam);
            }
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == b'A' as u16 && GetKeyState(VK_CONTROL.0 as i32) < 0 {
                SendMessageW(hwnd, EM_SETSEL, WPARAM(0), LPARAM(-1));
                return LRESULT(0);
            }
            if vk == VK_RETURN.0 || vk == VK_ESCAPE.0 {
                if let Ok(parent) = GetParent(hwnd) {
                    let _ = SetFocus(parent);
                }
                return LRESULT(0);
            }
        }
        WM_CHAR => {
            if matches!(wparam.0, 0x01 | 0x0D | 0x1B) {
                return LRESULT(0);
            }
        }
        _ => {}
    }
    let orig_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    let orig_proc: WNDPROC = std::mem::transmute::<isize, WNDPROC>(orig_ptr);
    CallWindowProcW(orig_proc, hwnd, msg, wparam, lparam)
}

#[cfg(test)]
mod polish_tests {
    use super::*;
    use std::time::Instant;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };

    #[test]
    fn seven_settings_tabs_render_without_panic() {
        assert_eq!(SettingsTab::ALL.len(), 7);
        for tab in SettingsTab::ALL {
            let mut st = bench_state(1.5, 1350, 975);
            st.tab = tab;
            let frame = render_settings_base(&mut st);
            assert!(
                !frame.texts.is_empty(),
                "{:?} produced no text",
                tab.label()
            );
        }
    }

    #[test]
    fn settings_theme_and_three_modes_render_all_seven_tabs_across_dpi() {
        assert_eq!(AppConfig::default().settings_theme, "light");
        for mode in ["dark", "light", "system"] {
            for tab in SettingsTab::ALL {
                let mut st = bench_state(1.5, 1350, 975);
                st.config.settings_theme = mode.into();
                st.tab = tab;
                let f = render_settings_base(&mut st);
                assert!(
                    !f.texts.is_empty(),
                    "{mode} {:?} produced no text",
                    tab.label()
                );
                assert_eq!(f.side_w, 300);
                for hit in &st.hits {
                    assert!(hit.rect.right() <= st.width && hit.rect.bottom() <= st.height);
                }
            }
        }
        for scale in [1.0f32, 1.5, 2.0] {
            for dark in [true, false] {
                for tab in SettingsTab::ALL {
                    let w = (1200.0 * scale) as i32;
                    let h = (760.0 * scale) as i32;
                    let mut st = bench_state(scale, w, h);
                    st.acrylic_active = false;
                    st.config.settings_theme = if dark { "dark" } else { "light" }.into();
                    st.tab = tab;
                    let f = render_settings_base(&mut st);
                    assert!(!f.texts.is_empty());
                    for hit in &st.hits {
                        assert!(hit.rect.x >= 0 && hit.rect.y >= 0);
                    }
                }
            }
        }
    }

    #[test]
    fn search_settings_pure_function_matches_labels_and_descriptions() {
        assert!(search_settings("").is_empty());
        assert!(search_settings("   ").is_empty());
        let m = search_settings("毛玻璃");
        assert!(m.iter().any(|(_, _, label, _)| label.contains("毛玻璃")));
        assert!(search_settings("OCR")
            .iter()
            .any(|(_, t, _, _)| *t == SettingsTab::Ocr));
        assert!(search_settings("ocr").len() >= search_settings("OCR").len() / 2);
        let themes = search_settings("主题");
        assert!(themes
            .iter()
            .any(|(_, _, label, _)| *label == "设置窗口主题"));
    }

    #[test]
    fn snip_slider_mapping_formulas_match_spec() {
        let mut cfg = AppConfig::default();
        assert!((cfg.snip_lens_max_factor() - 1.30).abs() < 1e-6);
        assert!((cfg.snip_jelly_zeta() - 0.671).abs() < 0.002);
        cfg.snip_elasticity = 0;
        assert!((cfg.snip_jelly_zeta() - 1.0).abs() < 1e-9);
        cfg.snip_elasticity = 100;
        assert!((cfg.snip_jelly_zeta() - 0.30).abs() < 1e-9);
        cfg.snip_lens_max_pct = 175;
        assert!((cfg.snip_lens_max_factor() - 1.75).abs() < 1e-6);
    }

    fn bench_state(scale: f32, w: i32, h: i32) -> SettingsState {
        let mut st = offscreen_settings_state(scale, w, h, AppConfig::default(), SettingsTab::Save);
        st.max_scroll = 400;
        st.acrylic_active = true;
        st.acrylic_synced_cfg = Some(true);
        st
    }

    #[test]
    #[ignore = "settings draw benchmark run explicitly"]
    fn settings_acrylic_draw_benchmark() {
        unsafe {
            let screen_dc = windows::Win32::Graphics::Gdi::GetDC(HWND::default());
            let mem_dc = CreateCompatibleDC(screen_dc);
            let mut bits = std::ptr::null_mut();
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: 1600,
                    biHeight: -1200,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let bmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let prev = SelectObject(mem_dc, bmp);
            let mut st = bench_state(1.5, 1350, 975);
            for acrylic in [true, false] {
                st.acrylic_active = acrylic;
                let _ = render_settings_base(&mut st);
                let iters = 60usize;
                let t0 = Instant::now();
                for i in 0..iters {
                    st.scroll_y = (i as i32 * 13) % st.max_scroll.max(1);
                    st.width = if i % 2 == 0 { 1350 } else { 1344 };
                    let _ = render_settings_base(&mut st);
                }
                let base_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;
                let t1 = Instant::now();
                for i in 0..iters {
                    st.scroll_y = (i as i32 * 13) % st.max_scroll.max(1);
                    render_settings_inner(&mut st, mem_dc);
                }
                let full_ms = t1.elapsed().as_secs_f64() * 1000.0 / iters as f64;
                println!("SETTINGS_BENCH acrylic={acrylic} 1350x975@1.5x: base_pixels {base_ms:.3} ms, with_wine_d2d_text_and_blit {full_ms:.3} ms");
                if !cfg!(debug_assertions) {
                    assert!(
                        base_ms < 8.0,
                        "settings base pixel frame too slow: {base_ms:.3}ms"
                    );
                }
            }
            SelectObject(mem_dc, prev);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(mem_dc);
            let _ = windows::Win32::Graphics::Gdi::ReleaseDC(HWND::default(), screen_dc);
        }
    }

    #[test]
    #[ignore = "export dark settings PNG screenshot"]
    fn export_dark_settings_screenshot_png() {
        unsafe {
            let screen_dc = windows::Win32::Graphics::Gdi::GetDC(HWND::default());
            let mem_dc = CreateCompatibleDC(screen_dc);
            let mut bits = std::ptr::null_mut();
            let (w, h) = (1350i32, 900i32);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let bmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let prev = SelectObject(mem_dc, bmp);
            for (name, tab, theme) in [
                ("dark_system", SettingsTab::System, "dark"),
                ("dark_capture", SettingsTab::Capture, "dark"),
                ("light_system", SettingsTab::System, "light"),
            ] {
                let mut st = bench_state(1.5, w, h);
                st.config.settings_theme = theme.into();
                st.acrylic_active = false;
                st.tab = tab;
                st.fonts = FontSet::new_ui_family(1.5, "WenQuanYi Micro Hei").with_gdi_only();
                std::fs::create_dir_all("C:/v106-shot").ok();
                render_settings_inner(&mut st, mem_dc);
                let px = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
                let frame = rustpin_core::CapturedFrame {
                    bounds: PhysicalRect::new(0, 0, w as u32, h as u32),
                    bgra: px.to_vec(),
                };
                let png = frame.encode_png().expect("encode png");
                let path = format!("C:/v106-shot/{name}.png");
                std::fs::write(&path, &png).expect("write png");
                println!("WROTE_PNG {path}");
            }
            SelectObject(mem_dc, prev);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(mem_dc);
            let _ = windows::Win32::Graphics::Gdi::ReleaseDC(HWND::default(), screen_dc);
        }
    }
}

#[cfg(test)]
mod hotkey_tests {
    use super::*;

    #[test]
    fn unbound_shortcuts_do_not_reserve_former_defaults() {
        let mut cfg = AppConfig::default();
        for key in ["F1", "F3", "F4", "Shift+F3"] {
            assert!(!is_hotkey_taken(&cfg, key, HotkeyTarget::NewCaptureExtra));
        }
        cfg.hotkey_pin = "F3".into();
        assert!(is_hotkey_taken(&cfg, "F3", HotkeyTarget::NewCaptureExtra));
        assert!(!is_hotkey_taken(&cfg, "F3", HotkeyTarget::Pin));
    }
}

#[cfg(test)]
mod record_stop_settings_tests {
    use super::{is_hotkey_taken, AppConfig, HotkeyTarget};
    use crate::config::DEFAULT_RECORD_STOP_HOTKEY;

    #[test]
    fn record_stop_default_participates_in_conflict_check() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.hotkey_record_stop, DEFAULT_RECORD_STOP_HOTKEY);
        assert!(!is_hotkey_taken(
            &cfg,
            "Ctrl+Alt+R",
            HotkeyTarget::RecordStop
        ));
        assert!(is_hotkey_taken(&cfg, "Ctrl+Alt+R", HotkeyTarget::Pin));

        let mut custom = cfg;
        custom.hotkey_pin = "Ctrl+Alt+P".into();
        assert!(is_hotkey_taken(
            &custom,
            "Ctrl+Alt+P",
            HotkeyTarget::RecordStop
        ));
    }
}
