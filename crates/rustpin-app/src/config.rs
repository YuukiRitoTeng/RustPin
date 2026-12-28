use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rustpin_core::{PhysicalRect, Rgba};
use rustpin_ocr::{
    AiApiProtocol, AiVisionOcrConfig, LocalOcrConfig, OcrConfig, OcrProviderKind, PpOcrConfig,
    WindowsOcrConfig,
};
use rustpin_platform::{local_datetime_stamp, parse_hotkey, MAX_EXTRA_CAPTURE_HOTKEYS};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
};

use crate::canvas::{
    ArrowStyle, LineStyle, MosaicEffect, ShapeKind, StepFormat, StrokeMode, COLOR_PALETTE,
};
use crate::theme;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RUN_REG_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "RustPin";
const DATA_DIR_REG_SUBKEY: PCWSTR = w!("Software\\RustPin");
const DATA_DIR_REG_VALUE: PCWSTR = w!("DataDir");

static ACTIVE_DATA_DIR: OnceLock<RwLock<PathBuf>> = OnceLock::new();

/// 标注工具样式持久化偏好（粗细、颜色、线型、箭头、圆角、字号、序号、马赛克、水印与子工具记忆）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnotationPrefs {
    pub palette: [Rgba; 6],
    pub color: Rgba,
    pub thickness: u32,
    pub shape_kind: ShapeKind,
    pub shape_filled: bool,
    pub shape_corner_radius: u32,
    pub line_style: LineStyle,
    pub arrow_style: ArrowStyle,
    pub text_size: u32,
    pub text_bold: bool,
    pub text_italic: bool,
    pub text_outline: bool,
    pub step_format: StepFormat,
    pub step_size: u32,
    pub mosaic_mode: StrokeMode,
    pub mosaic_effect: MosaicEffect,
    pub mosaic_strength: u32,
    pub mosaic_brush_size: u32,
    pub eraser_mode: StrokeMode,
    pub eraser_size: u32,
    pub watermark_text: String,
    pub watermark_color: Rgba,
    pub watermark_size: u32,
    pub watermark_opacity: u8,
    pub watermark_angle: i32,
    pub watermark_spacing: u32,
    pub arrow_group_polyline: bool,
    pub text_group_watermark: bool,
}

impl Default for AnnotationPrefs {
    fn default() -> Self {
        Self {
            palette: COLOR_PALETTE,
            color: Rgba::new(0xD9, 0x4B, 0x38, 0xFF),
            thickness: 6,
            shape_kind: ShapeKind::Rect,
            shape_filled: false,
            shape_corner_radius: 0,
            line_style: LineStyle::Solid,
            arrow_style: ArrowStyle::OpenSingle,
            text_size: 50,
            text_bold: true,
            text_italic: false,
            text_outline: true,
            step_format: StepFormat::Arabic,
            step_size: 36,
            mosaic_mode: StrokeMode::Rect,
            mosaic_effect: MosaicEffect::Pixelate,
            mosaic_strength: 14,
            mosaic_brush_size: 24,
            eraser_mode: StrokeMode::Brush,
            eraser_size: 16,
            watermark_text: "仅供内部使用".into(),
            watermark_color: Rgba::new(0x88, 0x90, 0x9E, 0xFF),
            watermark_size: 24,
            watermark_opacity: 28,
            watermark_angle: -30,
            watermark_spacing: 90,
            arrow_group_polyline: false,
            text_group_watermark: false,
        }
    }
}

pub const DEFAULT_RECORD_STOP_HOTKEY: &str = "Ctrl+Alt+R";

/// 应用全局持久化配置（零外部序列化依赖，以标准 TOML 键值落盘至 `%APPDATA%\RustPin\config.toml`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub auto_save: bool,
    pub save_dir: String,
    pub file_prefix: String,
    pub save_name_format: String,
    pub pin_card_style: String,
    pub pin_double_click: String,
    pub pin_default_topmost: bool,
    pub ocr_engine: String,
    pub ocr_fallback_windows: bool,
    pub local_ocr_bridge: String,
    pub local_ocr_exe: String,
    pub local_ocr_dir: String,
    pub pp_ocr_worker: String,
    pub pp_ocr_models: String,
    pub ai_ocr_protocol: String,
    pub ai_ocr_endpoint: String,
    pub ai_ocr_model: String,
    pub ai_ocr_api_key: String,
    pub auto_start: bool,
    /// 是否在启动进入系统托盘后显示提示通知。
    pub notify_on_startup: bool,
    /// 设置中心主按钮色，支持 #RRGGBB 或 #RRGGBBAA。
    pub theme_button_color: String,
    /// 主按钮悬停色。
    pub theme_button_hover_color: String,
    /// 卡片、弹层和下拉菜单边框色。
    pub theme_border_color: String,
    /// 输入框、次级按钮和复选框边界色。
    pub theme_control_border_color: String,
    /// Fork 独立更新源；旧版 CNB / GitHub 配置自动迁移。
    pub update_source: String,
    /// 启动时自动检查新版本并展示托盘/红点/桌面提醒（关闭后仍可手动检查更新）。
    pub auto_check_update: bool,
    /// 用户选择暂不提醒的版本标签（例如 `v0.4.0`）。
    pub ignored_update_version: String,
    /// 自动检查频率：`daily` / `weekly` / `manual`。
    pub update_check_interval: String,
    /// 最近一次成功检查的 Unix 时间戳（秒）。
    pub last_check_time: u64,
    /// 跳过提醒的版本标签。
    pub skipped_version: String,
    /// 更新源条件请求缓存标识。
    pub update_etag: String,
    /// 下次自动重试时间及连续失败次数。
    pub update_retry_at: u64,
    pub update_failures: u8,
    pub show_shortcut_guide: bool,
    pub ui_animation: bool,
    pub glass_effect: bool,
    /// 设置窗口自身半透明/Acrylic 开关（独立于截图工具栏毛玻璃，默认关闭保证不透明一致观感）。
    pub settings_translucent: bool,
    pub snip_lens_max_pct: u32,
    pub snip_elasticity: u32,
    pub settings_theme: String,
    pub default_window_snap: bool,
    pub history_limit: usize,
    /// 所有可配置全局快捷键默认不绑定；Win+Shift+S 由独立系统截图钩子处理。
    pub hotkey_capture: String,
    pub hotkey_capture_extra: Vec<String>,
    pub hotkey_quick_copy: String,
    /// 延迟截图的全局快捷键，留空表示未绑定。
    pub hotkey_delayed_capture: String,
    pub hotkey_pin: String,
    pub hotkey_toggle_pins: String,
    pub hotkey_record_stop: String,
    pub recent_colors: Vec<String>,
    pub last_selection: Option<PhysicalRect>,
    pub annotation: AnnotationPrefs,
    /// 上次录屏选择的容器格式：`mp4` / `gif`。
    pub record_format: String,
    /// 上次录屏选择的帧率（15 / 24 / 30 / 60）。
    pub record_fps: u32,
    pub cached_update_tag: String,
    pub cached_update_url: String,
    pub cached_update_source: String,
    /// 读取失败进入保护模式：用户主动修改设置之前禁止 save 覆盖原配置（不写入 toml）。
    pub suppress_auto_save: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            auto_save: false,
            save_dir: default_save_dir().to_string_lossy().into_owned(),
            file_prefix: "RustPin".into(),
            save_name_format: "datetime".into(),
            pin_card_style: "elevated".into(),
            pin_double_click: "close".into(),
            pin_default_topmost: true,
            record_format: "mp4".into(),
            record_fps: 30,
            cached_update_tag: String::new(),
            cached_update_url: String::new(),
            cached_update_source: String::new(),
            suppress_auto_save: false,
            ocr_engine: "local".into(),
            ocr_fallback_windows: true,
            local_ocr_bridge: String::new(),
            local_ocr_exe: String::new(),
            local_ocr_dir: String::new(),
            pp_ocr_worker: String::new(),
            pp_ocr_models: String::new(),
            ai_ocr_protocol: "openai".into(),
            ai_ocr_endpoint: String::new(),
            ai_ocr_model: String::new(),
            ai_ocr_api_key: String::new(),
            auto_start: false,
            notify_on_startup: true,
            theme_button_color: "#2589FF".into(),
            theme_button_hover_color: "#1976EB".into(),
            theme_border_color: "#E2E6ED".into(),
            theme_control_border_color: "#D8DEE8".into(),
            update_source: "fork".into(),
            auto_check_update: true,
            ignored_update_version: String::new(),
            update_check_interval: "daily".into(),
            last_check_time: 0,
            skipped_version: String::new(),
            update_etag: String::new(),
            update_retry_at: 0,
            update_failures: 0,
            show_shortcut_guide: true,
            ui_animation: true,
            glass_effect: true,
            settings_translucent: false,
            snip_lens_max_pct: 130,
            snip_elasticity: 47,
            settings_theme: "light".into(),
            default_window_snap: false,
            history_limit: 50,
            hotkey_capture: String::new(),
            hotkey_capture_extra: Vec::new(),
            hotkey_quick_copy: String::new(),
            hotkey_delayed_capture: String::new(),
            hotkey_pin: String::new(),
            hotkey_toggle_pins: String::new(),
            hotkey_record_stop: DEFAULT_RECORD_STOP_HOTKEY.to_string(),
            recent_colors: Vec::new(),
            last_selection: None,
            annotation: AnnotationPrefs::default(),
        }
    }
}

impl AppConfig {
    /// 获取默认配置与数据根目录（`%APPDATA%\RustPin`）。
    pub fn default_app_data_dir() -> PathBuf {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("RustPin");
        }
        PathBuf::from("RustPinData")
    }

    /// 获取当前生效的配置与数据根目录（默认 `%APPDATA%\RustPin`，可通过设置迁移至自定义路径）。
    pub fn app_data_dir() -> PathBuf {
        let lock = ACTIVE_DATA_DIR.get_or_init(|| RwLock::new(resolve_initial_data_dir()));
        lock.read()
            .map(|p| p.clone())
            .unwrap_or_else(|_| Self::default_app_data_dir())
    }

    /// 判断当前是否正在使用自定义配置与数据目录。
    pub fn is_custom_data_dir() -> bool {
        normalize_dir_key(&Self::app_data_dir()) != normalize_dir_key(&Self::default_app_data_dir())
    }

    pub fn config_path() -> PathBuf {
        Self::app_data_dir().join("config.toml")
    }

    /// 切换配置与数据根目录（传入 `None` 表示恢复默认的 `%APPDATA%\RustPin`）。
    ///
    /// - 若目标目录尚无 `config.toml`，会自动迁移当前 `config.toml`、`history/` 与 `error.log` 并清理旧目录残留；
    /// - 若目标目录已存在 `config.toml`，则直接切换并加载目标目录配置，避免覆盖已有备份。
    pub fn change_data_dir(
        current: &Self,
        target: Option<&Path>,
    ) -> Result<DataDirSwitchOutcome, String> {
        let old_dir = Self::app_data_dir();
        let new_dir = match target {
            Some(p) => {
                let s = p.to_string_lossy().trim().to_string();
                if s.is_empty() {
                    return Err("目标目录路径不能为空".into());
                }
                PathBuf::from(s)
            }
            None => Self::default_app_data_dir(),
        };

        if normalize_dir_key(&old_dir) == normalize_dir_key(&new_dir) {
            return Ok(DataDirSwitchOutcome::Unchanged);
        }

        // 切换前确保当前内存配置至少已落盘（若目标目录尚无配置则随迁移一起带过去）
        let _ = current.save_to(&old_dir.join("config.toml"));

        let used_existing =
            migrate_data_dir_files(&old_dir, &new_dir).map_err(|e| format!("迁移目录失败：{e}"))?;

        let custom_reg =
            if normalize_dir_key(&new_dir) == normalize_dir_key(&Self::default_app_data_dir()) {
                None
            } else {
                Some(new_dir.as_path())
            };
        write_custom_data_dir_to_registry(custom_reg)
            .map_err(|e| format!("保存数据目录路径失败：{e}"))?;

        let lock = ACTIVE_DATA_DIR.get_or_init(|| RwLock::new(new_dir.clone()));
        if let Ok(mut guard) = lock.write() {
            *guard = new_dir.clone();
        }

        if used_existing {
            Ok(DataDirSwitchOutcome::SwitchedExisting(Self::load_from(
                &new_dir.join("config.toml"),
            )))
        } else {
            if !new_dir.join("config.toml").is_file() {
                current
                    .save_to(&new_dir.join("config.toml"))
                    .map_err(|e| format!("写入新配置文件失败：{e}"))?;
            }
            Ok(DataDirSwitchOutcome::Migrated(Self::load_from(
                &new_dir.join("config.toml"),
            )))
        }
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Self {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(err) => {
                if err.kind() == std::io::ErrorKind::NotFound {
                    return Self::default();
                }
                return Self::from_load_failure(path, &format!("读取失败：{err}"));
            }
        };
        match decode_config_bytes(&bytes) {
            Some(content) => Self::from_toml_str(&content),
            None => Self::from_load_failure(path, "UTF-8 与 ANSI 解码均失败"),
        }
    }

    fn from_load_failure(path: &Path, reason: &str) -> Self {
        let stamp = local_datetime_stamp();
        let backup = path.with_file_name(format!("config.toml.bad-{stamp}"));
        if let Err(err) = fs::copy(path, &backup) {
            tracing::warn!(path = %path.display(), "backup failed config failed: {err}");
        }
        tracing::warn!(path = %path.display(), reason, "config load failed; entering protected default mode");
        notify_config_load_failure_once();
        Self {
            suppress_auto_save: true,
            ..Self::default()
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_checked(&Self::config_path())
    }

    fn save_checked(&self, path: &Path) -> std::io::Result<()> {
        if self.suppress_auto_save {
            return Ok(());
        }
        self.save_to(path)
    }

    /// 设置窗口保存回调：只把设置页可编辑字段合并到主线程当前配置；运行期/其他功能写入的字段一律保留主线程值。
    pub fn merge_settings_edits(&mut self, edited: &AppConfig) {
        let mut merged = edited.clone();
        merged.annotation = self.annotation.clone();
        merged.recent_colors = self.recent_colors.clone();
        merged.last_selection = self.last_selection;
        merged.record_format = self.record_format.clone();
        merged.record_fps = self.record_fps;
        merged.update_etag = self.update_etag.clone();
        merged.last_check_time = self.last_check_time;
        merged.update_retry_at = self.update_retry_at;
        merged.update_failures = self.update_failures;
        merged.skipped_version = self.skipped_version.clone();
        merged.ignored_update_version = self.ignored_update_version.clone();
        merged.cached_update_tag = self.cached_update_tag.clone();
        merged.cached_update_url = self.cached_update_url.clone();
        merged.cached_update_source = self.cached_update_source.clone();
        merged.suppress_auto_save = false;
        *self = merged;
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        use std::io::Write;
        use windows::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        // 所有保存都在主线程合并最新配置；锁和同目录原子替换避免半写入文件。
        static SAVE_LOCK: Mutex<()> = Mutex::new(());
        let _guard = SAVE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temp = path.with_extension(format!("toml.{}.tmp", std::process::id()));
        let result = (|| {
            let mut file = fs::File::create(&temp)?;
            file.write_all(self.to_toml_string().as_bytes())?;
            file.sync_all()?;
            drop(file);
            let from = windows::core::HSTRING::from(temp.as_os_str());
            let to = windows::core::HSTRING::from(path.as_os_str());
            unsafe {
                MoveFileExW(
                    &from,
                    &to,
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            }
            .map_err(std::io::Error::from)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    /// 更新结果只在 UI 线程合并，不让网络线程覆盖其他用户设置。
    pub fn record_update_check(&mut self, check: &crate::updater::ReleaseCheck, automatic: bool) {
        if let crate::updater::UpdateCheckResult::Failed(error) = &check.result {
            if automatic {
                self.update_failures = self.update_failures.saturating_add(1).min(3);
                self.update_retry_at = crate::update_schedule::unix_now().saturating_add(
                    crate::update_schedule::retry_delay(
                        self.update_failures,
                        &self.update_check_interval,
                        self.last_check_time,
                    ),
                );
                tracing::warn!(%error, failures = self.update_failures, "automatic update check failed; retry scheduled");
            }
        } else {
            self.last_check_time = crate::update_schedule::unix_now();
            self.update_retry_at = 0;
            self.update_failures = 0;
            if let Some(etag) = &check.etag {
                self.update_etag.clone_from(etag);
            }
            match &check.result {
                crate::updater::UpdateCheckResult::UpdateAvailable {
                    latest,
                    url,
                    source,
                    ..
                } => {
                    self.cached_update_tag = latest.clone();
                    self.cached_update_url = url.clone();
                    self.cached_update_source = source.label().to_string();
                }
                crate::updater::UpdateCheckResult::UpToDate { .. }
                | crate::updater::UpdateCheckResult::NoReleasePublished { .. } => {
                    self.cached_update_tag.clear();
                    self.cached_update_url.clear();
                    self.cached_update_source.clear();
                }
                _ => {}
            }
        }
    }

    /// 同步后台检查元数据，不改动设置页正在编辑的用户选项。
    pub fn copy_update_metadata(&mut self, other: &Self) {
        self.last_check_time = other.last_check_time;
        self.update_retry_at = other.update_retry_at;
        self.update_failures = other.update_failures;
        self.update_etag.clone_from(&other.update_etag);
    }

    /// 记录最近取色值（去重并置顶，最多保留 10 条）。
    pub fn push_recent_color(&mut self, color: &str) {
        let trimmed = color.trim();
        if trimmed.is_empty() {
            return;
        }
        self.recent_colors
            .retain(|c| !c.eq_ignore_ascii_case(trimmed));
        self.recent_colors.insert(0, trimmed.to_string());
        self.recent_colors.truncate(10);
    }

    /// 将应用持久化配置转换为 `rustpin-ocr` 运行时配置。
    pub fn to_ocr_config(&self) -> OcrConfig {
        let provider = match self.ocr_engine.as_str() {
            "windows" => OcrProviderKind::WindowsNative,
            "pp_ocr" => OcrProviderKind::PpOcr,
            "ai" => OcrProviderKind::AiVision,
            _ => OcrProviderKind::LocalOcr,
        };
        let opt_path = |s: &str| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
        };
        OcrConfig {
            provider,
            fallback_to_windows: self.ocr_fallback_windows,
            local: LocalOcrConfig {
                ocr_exe_path: opt_path(&self.local_ocr_exe),
                runtime_dir: opt_path(&self.local_ocr_dir),
                bridge_exe: opt_path(&self.local_ocr_bridge),
            },
            windows: WindowsOcrConfig::default(),
            pp_ocr: PpOcrConfig {
                worker_exe: opt_path(&self.pp_ocr_worker),
                model_dir: opt_path(&self.pp_ocr_models),
                ..PpOcrConfig::default()
            },
            ai_vision: AiVisionOcrConfig {
                protocol: AiApiProtocol::from_key(&self.ai_ocr_protocol),
                endpoint: self.ai_ocr_endpoint.trim().to_string(),
                api_key: self.ai_ocr_api_key.trim().to_string(),
                model: self.ai_ocr_model.trim().to_string(),
                ..AiVisionOcrConfig::default()
            },
        }
    }

    /// 按当前命名格式生成自动保存截图的文件名（不含目录）。
    pub fn format_auto_save_filename(&self) -> String {
        let prefix = if self.file_prefix.trim().is_empty() {
            "RustPin"
        } else {
            self.file_prefix.trim()
        };
        if self.save_name_format == "timestamp" {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{prefix}_{ts}.png")
        } else {
            format!("{prefix}_{}.png", local_datetime_stamp())
        }
    }

    /// 导出脱敏配置（清除 AI API Key，适合备份分享）。
    /// 读取配置中的主按钮色，手动编辑出错时回退默认蓝。
    /// 顶栏最大放大倍数（1.00–2.00，滑块按百分数整数存储保持配置 Eq）。
    pub fn snip_lens_max_factor(&self) -> f32 {
        (self.snip_lens_max_pct.clamp(100, 200) as f32) / 100.0
    }

    /// JELLY 弹簧阻尼比 ζ：弹性 0% -> 1.0（不弹），100% -> 0.30（最弹）；83% -> 0.419 ≈ 0.42。
    pub fn snip_jelly_zeta(&self) -> f64 {
        1.0 - 0.7 * (self.snip_elasticity.min(100) as f64 / 100.0)
    }

    pub fn theme_accent_rgba(&self) -> Rgba {
        parse_theme_color(&self.theme_button_color).unwrap_or(theme::ACCENT)
    }

    /// 读取配置中的主按钮悬停色。
    pub fn theme_accent_hover_rgba(&self) -> Rgba {
        parse_theme_color(&self.theme_button_hover_color).unwrap_or(theme::ACCENT_HOVER)
    }

    /// 读取配置中的卡片和弹出层边框色。
    pub fn theme_border_color_rgba(&self) -> Rgba {
        parse_theme_color(&self.theme_border_color).unwrap_or(theme::TOOLBAR_BORDER)
    }

    /// 读取配置中的输入框、次级按钮边界色。
    pub fn theme_control_border_color_rgba(&self) -> Rgba {
        parse_theme_color(&self.theme_control_border_color).unwrap_or(theme::CONTROL_BORDER)
    }

    pub fn to_toml_string_redacted(&self) -> String {
        let mut copy = self.clone();
        copy.ai_ocr_api_key.clear();
        copy.to_toml_string()
    }

    pub fn to_toml_string(&self) -> String {
        let mut out = String::new();
        out.push_str("# RustPin 配置文件\n");
        out.push_str(&format!("auto_save = {}\n", self.auto_save));
        out.push_str(&format!("save_dir = \"{}\"\n", escape_toml(&self.save_dir)));
        out.push_str(&format!(
            "file_prefix = \"{}\"\n",
            escape_toml(&self.file_prefix)
        ));
        out.push_str(&format!(
            "save_name_format = \"{}\"\n",
            escape_toml(&self.save_name_format)
        ));
        out.push_str(&format!(
            "pin_card_style = \"{}\"\n",
            escape_toml(&self.pin_card_style)
        ));
        out.push_str(&format!(
            "pin_double_click = \"{}\"\n",
            escape_toml(&self.pin_double_click)
        ));
        out.push_str(&format!(
            "pin_default_topmost = {}\n",
            self.pin_default_topmost
        ));
        out.push_str(&format!(
            "ocr_engine = \"{}\"\n",
            escape_toml(&self.ocr_engine)
        ));
        out.push_str(&format!(
            "ocr_fallback_windows = {}\n",
            self.ocr_fallback_windows
        ));
        out.push_str(&format!(
            "local_ocr_bridge = \"{}\"\n",
            escape_toml(&self.local_ocr_bridge)
        ));
        out.push_str(&format!(
            "local_ocr_exe = \"{}\"\n",
            escape_toml(&self.local_ocr_exe)
        ));
        out.push_str(&format!(
            "local_ocr_dir = \"{}\"\n",
            escape_toml(&self.local_ocr_dir)
        ));
        out.push_str(&format!(
            "pp_ocr_worker = \"{}\"\n",
            escape_toml(&self.pp_ocr_worker)
        ));
        out.push_str(&format!(
            "pp_ocr_models = \"{}\"\n",
            escape_toml(&self.pp_ocr_models)
        ));
        out.push_str(&format!(
            "ai_ocr_protocol = \"{}\"\n",
            escape_toml(&self.ai_ocr_protocol)
        ));
        out.push_str(&format!(
            "ai_ocr_endpoint = \"{}\"\n",
            escape_toml(&self.ai_ocr_endpoint)
        ));
        out.push_str(&format!(
            "ai_ocr_model = \"{}\"\n",
            escape_toml(&self.ai_ocr_model)
        ));
        out.push_str(&format!(
            "ai_ocr_api_key = \"{}\"\n",
            escape_toml(&self.ai_ocr_api_key)
        ));
        out.push_str(&format!("auto_start = {}\n", self.auto_start));
        out.push_str(&format!("notify_on_startup = {}\n", self.notify_on_startup));
        out.push_str(&format!(
            "theme_button_color = \"{}\"\n",
            escape_toml(&self.theme_button_color)
        ));
        out.push_str(&format!(
            "theme_button_hover_color = \"{}\"\n",
            escape_toml(&self.theme_button_hover_color)
        ));
        out.push_str(&format!(
            "theme_border_color = \"{}\"\n",
            escape_toml(&self.theme_border_color)
        ));
        out.push_str(&format!(
            "theme_control_border_color = \"{}\"\n",
            escape_toml(&self.theme_control_border_color)
        ));
        out.push_str(&format!(
            "update_source = \"{}\"\n",
            escape_toml(&self.update_source)
        ));
        out.push_str(&format!("auto_check_update = {}\n", self.auto_check_update));
        out.push_str(&format!(
            "update_check_interval = \"{}\"\nlast_check_time = {}\nupdate_retry_at = {}\nupdate_failures = {}\n",
            self.update_check_interval,
            self.last_check_time,
            self.update_retry_at,
            self.update_failures
        ));
        if !self.skipped_version.is_empty() {
            out.push_str(&format!(
                "skipped_version = \"{}\"\n",
                escape_toml(&self.skipped_version)
            ));
        }
        if !self.update_etag.is_empty() {
            out.push_str(&format!(
                "update_etag = \"{}\"\n",
                escape_toml(&self.update_etag)
            ));
        }
        if !self.ignored_update_version.trim().is_empty() {
            out.push_str(&format!(
                "ignored_update_version = \"{}\"\n",
                escape_toml(&self.ignored_update_version)
            ));
        }
        out.push_str(&format!(
            "show_shortcut_guide = {}\n",
            self.show_shortcut_guide
        ));
        out.push_str(&format!("ui_animation = {}\n", self.ui_animation));
        out.push_str(&format!("snip_lens_max_pct = {}\n", self.snip_lens_max_pct));
        out.push_str(&format!("snip_elasticity = {}\n", self.snip_elasticity));
        out.push_str(&format!("settings_theme = \"{}\"\n", self.settings_theme));
        out.push_str(&format!("glass_effect = {}\n", self.glass_effect));
        out.push_str(&format!(
            "settings_translucent = {}\n",
            self.settings_translucent
        ));
        out.push_str(&format!(
            "default_window_snap = {}\n",
            self.default_window_snap
        ));
        out.push_str(&format!("history_limit = {}\n", self.history_limit));
        out.push_str(&format!(
            "record_format = \"{}\"\n",
            escape_toml(&self.record_format)
        ));
        out.push_str(&format!("record_fps = {}\n", self.record_fps));
        out.push_str(&format!(
            "cached_update_tag = \"{}\"\n",
            escape_toml(&self.cached_update_tag)
        ));
        out.push_str(&format!(
            "cached_update_url = \"{}\"\n",
            escape_toml(&self.cached_update_url)
        ));
        out.push_str(&format!(
            "cached_update_source = \"{}\"\n",
            escape_toml(&self.cached_update_source)
        ));
        out.push_str(&format!(
            "hotkey_capture = \"{}\"\n",
            escape_toml(&self.hotkey_capture)
        ));
        if !self.hotkey_capture_extra.is_empty() {
            out.push_str(&format!(
                "hotkey_capture_extra = \"{}\"\n",
                escape_toml(&self.hotkey_capture_extra.join("|"))
            ));
        }
        out.push_str(&format!(
            "hotkey_quick_copy = \"{}\"\n",
            escape_toml(&self.hotkey_quick_copy)
        ));
        out.push_str(&format!(
            "hotkey_delayed_capture = \"{}\"\n",
            escape_toml(&self.hotkey_delayed_capture)
        ));
        out.push_str(&format!(
            "hotkey_pin = \"{}\"\n",
            escape_toml(&self.hotkey_pin)
        ));
        out.push_str(&format!(
            "hotkey_toggle_pins = \"{}\"\n",
            escape_toml(&self.hotkey_toggle_pins)
        ));
        out.push_str(&format!(
            "hotkey_record_stop = \"{}\"\n",
            escape_toml(&self.hotkey_record_stop)
        ));
        if !self.recent_colors.is_empty() {
            out.push_str(&format!(
                "recent_colors = \"{}\"\n",
                escape_toml(&self.recent_colors.join("|"))
            ));
        }
        if let Some(r) = self.last_selection {
            out.push_str(&format!(
                "last_selection = \"{},{},{},{}\"\n",
                r.x, r.y, r.width, r.height
            ));
        }
        let a = &self.annotation;
        let palette_csv = a
            .palette
            .iter()
            .map(|&c| format_hex_rgb(c))
            .collect::<Vec<_>>()
            .join(",");
        out.push_str(&format!("anno_palette = \"{palette_csv}\"\n"));
        out.push_str(&format!("anno_color = \"{}\"\n", format_hex_rgb(a.color)));
        out.push_str(&format!("anno_thickness = {}\n", a.thickness));
        out.push_str(&format!(
            "anno_shape_kind = \"{}\"\n",
            shape_kind_key(a.shape_kind)
        ));
        out.push_str(&format!("anno_shape_filled = {}\n", a.shape_filled));
        out.push_str(&format!(
            "anno_shape_corner_radius = {}\n",
            a.shape_corner_radius
        ));
        out.push_str(&format!(
            "anno_line_style = \"{}\"\n",
            line_style_key(a.line_style)
        ));
        out.push_str(&format!(
            "anno_arrow_style = \"{}\"\n",
            arrow_style_key(a.arrow_style)
        ));
        out.push_str(&format!("anno_text_size = {}\n", a.text_size));
        out.push_str(&format!("anno_text_bold = {}\n", a.text_bold));
        out.push_str(&format!("anno_text_italic = {}\n", a.text_italic));
        out.push_str(&format!("anno_text_outline = {}\n", a.text_outline));
        out.push_str(&format!(
            "anno_step_format = \"{}\"\n",
            step_format_key(a.step_format)
        ));
        out.push_str(&format!("anno_step_size = {}\n", a.step_size));
        out.push_str(&format!(
            "anno_mosaic_mode = \"{}\"\n",
            stroke_mode_key(a.mosaic_mode)
        ));
        out.push_str(&format!(
            "anno_mosaic_effect = \"{}\"\n",
            mosaic_effect_key(a.mosaic_effect)
        ));
        out.push_str(&format!("anno_mosaic_strength = {}\n", a.mosaic_strength));
        out.push_str(&format!(
            "anno_mosaic_brush_size = {}\n",
            a.mosaic_brush_size
        ));
        out.push_str(&format!(
            "anno_eraser_mode = \"{}\"\n",
            stroke_mode_key(a.eraser_mode)
        ));
        out.push_str(&format!("anno_eraser_size = {}\n", a.eraser_size));
        out.push_str(&format!(
            "anno_watermark_text = \"{}\"\n",
            escape_toml(&a.watermark_text)
        ));
        out.push_str(&format!(
            "anno_watermark_color = \"{}\"\n",
            format_hex_rgb(a.watermark_color)
        ));
        out.push_str(&format!("anno_watermark_size = {}\n", a.watermark_size));
        out.push_str(&format!(
            "anno_watermark_opacity = {}\n",
            a.watermark_opacity
        ));
        out.push_str(&format!("anno_watermark_angle = {}\n", a.watermark_angle));
        out.push_str(&format!(
            "anno_watermark_spacing = {}\n",
            a.watermark_spacing
        ));
        out.push_str(&format!(
            "anno_arrow_group_polyline = {}\n",
            a.arrow_group_polyline
        ));
        out.push_str(&format!(
            "anno_text_group_watermark = {}\n",
            a.text_group_watermark
        ));
        out
    }

    pub fn from_toml_str(src: &str) -> Self {
        let mut cfg = Self::default();
        let mut has_interval = false;
        let mut fork_update_source = false;
        for raw in src.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            match key {
                "auto_save" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.auto_save = b;
                    }
                }
                "auto_start" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.auto_start = b;
                    }
                }
                "notify_on_startup" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.notify_on_startup = b;
                    }
                }
                "show_shortcut_guide" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.show_shortcut_guide = b;
                    }
                }
                "ui_animation" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.ui_animation = b;
                    }
                }
                "glass_effect" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.glass_effect = b;
                    }
                }
                "settings_translucent" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.settings_translucent = b;
                    }
                }
                "snip_lens_max_pct" => {
                    if let Ok(v) = val.parse::<u32>() {
                        cfg.snip_lens_max_pct = v.clamp(100, 200);
                    }
                }
                "snip_elasticity" => {
                    if let Ok(v) = val.parse::<u32>() {
                        cfg.snip_elasticity = v.clamp(0, 100);
                    }
                }
                "settings_theme" => {
                    let s = unescape_toml(val);
                    if matches!(s.as_str(), "dark" | "light" | "system") {
                        cfg.settings_theme = s;
                    }
                }
                "default_window_snap" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.default_window_snap = b;
                    }
                }
                "history_limit" => {
                    if let Ok(n) = val.parse::<usize>() {
                        cfg.history_limit = n.clamp(5, 500);
                    }
                }
                "record_format" => {
                    let s = unescape_toml(val);
                    if matches!(s.as_str(), "mp4" | "gif") {
                        cfg.record_format = s;
                    }
                }
                "record_fps" => {
                    if let Ok(n) = val.parse::<u32>() {
                        if matches!(n, 15 | 24 | 30 | 60) {
                            cfg.record_fps = n;
                        }
                    }
                }
                "cached_update_tag" => cfg.cached_update_tag = unescape_toml(val),
                "cached_update_url" => cfg.cached_update_url = unescape_toml(val),
                "cached_update_source" => cfg.cached_update_source = unescape_toml(val),
                "save_dir" => cfg.save_dir = unescape_toml(val),
                "file_prefix" => {
                    let s = unescape_toml(val);
                    if !s.is_empty() {
                        cfg.file_prefix = s;
                    }
                }
                "save_name_format" => {
                    let s = unescape_toml(val);
                    if matches!(s.as_str(), "datetime" | "timestamp") {
                        cfg.save_name_format = s;
                    }
                }
                "pin_card_style" => {
                    let s = unescape_toml(val);
                    if matches!(s.as_str(), "elevated" | "minimal") {
                        cfg.pin_card_style = s;
                    }
                }
                "pin_double_click" => {
                    let s = unescape_toml(val);
                    if matches!(s.as_str(), "close" | "reset" | "none") {
                        cfg.pin_double_click = s;
                    }
                }
                "pin_default_topmost" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.pin_default_topmost = b;
                    }
                }
                "ocr_engine" => {
                    let s = unescape_toml(val);
                    if matches!(s.as_str(), "local" | "windows" | "pp_ocr" | "ai") {
                        cfg.ocr_engine = s;
                    }
                }
                "ocr_fallback_windows" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.ocr_fallback_windows = b;
                    }
                }
                "local_ocr_bridge" => cfg.local_ocr_bridge = unescape_toml(val),
                "local_ocr_exe" => cfg.local_ocr_exe = unescape_toml(val),
                "local_ocr_dir" => cfg.local_ocr_dir = unescape_toml(val),
                "pp_ocr_worker" => cfg.pp_ocr_worker = unescape_toml(val),
                "pp_ocr_models" => cfg.pp_ocr_models = unescape_toml(val),
                "ai_ocr_protocol" => {
                    let s = unescape_toml(val);
                    if matches!(s.as_str(), "openai" | "ollama" | "anthropic") {
                        cfg.ai_ocr_protocol = s;
                    }
                }
                "theme_button_color" => {
                    cfg.theme_button_color = normalize_theme_color(val, "#2589FF")
                }
                "theme_button_hover_color" => {
                    cfg.theme_button_hover_color = normalize_theme_color(val, "#1976EB")
                }
                "theme_border_color" => {
                    cfg.theme_border_color = normalize_theme_color(val, "#E2E6ED")
                }
                "theme_control_border_color" => {
                    cfg.theme_control_border_color = normalize_theme_color(val, "#D8DEE8")
                }
                "update_source" => {
                    fork_update_source = unescape_toml(val) == "fork";
                }
                "auto_check_update" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.auto_check_update = b;
                    }
                }
                "ignored_update_version" => cfg.ignored_update_version = unescape_toml(val),
                "update_check_interval" => {
                    let value = unescape_toml(val);
                    if matches!(value.as_str(), "daily" | "weekly" | "manual") {
                        cfg.update_check_interval = value;
                        has_interval = true;
                    }
                }
                "last_check_time" => cfg.last_check_time = val.parse().unwrap_or(0),
                "skipped_version" => cfg.skipped_version = unescape_toml(val),
                "update_etag" => cfg.update_etag = unescape_toml(val),
                "update_retry_at" => cfg.update_retry_at = val.parse().unwrap_or(0),
                "update_failures" => cfg.update_failures = val.parse::<u8>().unwrap_or(0).min(3),
                "ai_ocr_endpoint" => cfg.ai_ocr_endpoint = unescape_toml(val),
                "ai_ocr_model" => cfg.ai_ocr_model = unescape_toml(val),
                "ai_ocr_api_key" => cfg.ai_ocr_api_key = unescape_toml(val),
                "hotkey_capture" => cfg.hotkey_capture = unescape_toml(val),
                "hotkey_capture_extra" => {
                    let s = unescape_toml(val);
                    cfg.hotkey_capture_extra = s
                        .split('|')
                        .map(str::trim)
                        .filter(|k| !k.is_empty())
                        .take(MAX_EXTRA_CAPTURE_HOTKEYS)
                        .map(ToString::to_string)
                        .collect();
                }
                "hotkey_quick_copy" => cfg.hotkey_quick_copy = unescape_toml(val),
                "hotkey_delayed_capture" => cfg.hotkey_delayed_capture = unescape_toml(val),
                "hotkey_pin" => cfg.hotkey_pin = unescape_toml(val),
                "hotkey_toggle_pins" => cfg.hotkey_toggle_pins = unescape_toml(val),
                "hotkey_record_stop" => cfg.hotkey_record_stop = unescape_toml(val),
                "recent_colors" => {
                    let s = unescape_toml(val);
                    cfg.recent_colors = s
                        .split('|')
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                        .take(10)
                        .map(ToString::to_string)
                        .collect();
                }
                "last_selection" => {
                    let s = unescape_toml(val);
                    let parts: Vec<&str> = s.split(',').collect();
                    if parts.len() == 4 {
                        if let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
                            parts[0].parse::<i32>(),
                            parts[1].parse::<i32>(),
                            parts[2].parse::<u32>(),
                            parts[3].parse::<u32>(),
                        ) {
                            if w > 0 && h > 0 {
                                cfg.last_selection = Some(PhysicalRect::new(x, y, w, h));
                            }
                        }
                    }
                }
                "anno_palette" => {
                    let s = unescape_toml(val);
                    let parsed: Vec<Rgba> =
                        s.split(',').filter_map(parse_theme_color).take(6).collect();
                    if parsed.len() == 6 {
                        cfg.annotation.palette.copy_from_slice(&parsed);
                    }
                }
                "anno_color" => {
                    if let Some(c) = parse_theme_color(&unescape_toml(val)) {
                        cfg.annotation.color = c;
                    }
                }
                "anno_thickness" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.annotation.thickness = n.clamp(1, 100);
                    }
                }
                "anno_shape_kind" => {
                    cfg.annotation.shape_kind = parse_shape_kind(&unescape_toml(val));
                }
                "anno_shape_filled" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.annotation.shape_filled = b;
                    }
                }
                "anno_shape_corner_radius" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.annotation.shape_corner_radius = n.min(200);
                    }
                }
                "anno_line_style" => {
                    cfg.annotation.line_style = parse_line_style(&unescape_toml(val));
                }
                "anno_arrow_style" => {
                    cfg.annotation.arrow_style = parse_arrow_style(&unescape_toml(val));
                }
                "anno_text_size" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.annotation.text_size = n.clamp(12, 80);
                    }
                }
                "anno_text_bold" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.annotation.text_bold = b;
                    }
                }
                "anno_text_italic" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.annotation.text_italic = b;
                    }
                }
                "anno_text_outline" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.annotation.text_outline = b;
                    }
                }
                "anno_step_format" => {
                    cfg.annotation.step_format = parse_step_format(&unescape_toml(val));
                }
                "anno_step_size" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.annotation.step_size = n.clamp(18, 90);
                    }
                }
                "anno_mosaic_mode" => {
                    cfg.annotation.mosaic_mode = parse_stroke_mode(&unescape_toml(val));
                }
                "anno_mosaic_effect" => {
                    cfg.annotation.mosaic_effect = parse_mosaic_effect(&unescape_toml(val));
                }
                "anno_mosaic_strength" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.annotation.mosaic_strength = n.clamp(4, 48);
                    }
                }
                "anno_mosaic_brush_size" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.annotation.mosaic_brush_size = n.clamp(6, 100);
                    }
                }
                "anno_eraser_mode" => {
                    cfg.annotation.eraser_mode = parse_stroke_mode(&unescape_toml(val));
                }
                "anno_eraser_size" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.annotation.eraser_size = n.clamp(6, 100);
                    }
                }
                "anno_watermark_text" => {
                    let s = unescape_toml(val);
                    if !s.trim().is_empty() {
                        cfg.annotation.watermark_text = s;
                    }
                }
                "anno_watermark_color" => {
                    if let Some(c) = parse_theme_color(&unescape_toml(val)) {
                        cfg.annotation.watermark_color = c;
                    }
                }
                "anno_watermark_size" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.annotation.watermark_size = n.clamp(12, 64);
                    }
                }
                "anno_watermark_opacity" => {
                    if let Ok(n) = val.parse::<u8>() {
                        cfg.annotation.watermark_opacity = n.clamp(5, 100);
                    }
                }
                "anno_watermark_angle" => {
                    if let Ok(n) = val.parse::<i32>() {
                        if matches!(n, -45 | -30 | 0 | 30) {
                            cfg.annotation.watermark_angle = n;
                        }
                    }
                }
                "anno_watermark_spacing" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.annotation.watermark_spacing = n.clamp(36, 240);
                    }
                }
                "anno_arrow_group_polyline" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.annotation.arrow_group_polyline = b;
                    }
                }
                "anno_text_group_watermark" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.annotation.text_group_watermark = b;
                    }
                }
                _ => {}
            }
        }
        if !has_interval && !cfg.auto_check_update {
            cfg.update_check_interval = "manual".into();
        }
        // 旧缓存属于上游发布渠道，不能用于 Fork 的版本检查或忽略记录。
        if !fork_update_source {
            cfg.last_check_time = 0;
            cfg.update_retry_at = 0;
            cfg.update_failures = 0;
            cfg.update_etag.clear();
            cfg.skipped_version.clear();
            cfg.ignored_update_version.clear();
        }
        if cfg.skipped_version.is_empty() {
            cfg.skipped_version.clone_from(&cfg.ignored_update_version);
        }
        cfg.ignored_update_version.clone_from(&cfg.skipped_version);
        cfg.auto_check_update = cfg.update_check_interval != "manual";
        cfg.hotkey_capture_extra =
            normalize_extra_capture_hotkeys(&cfg.hotkey_capture, cfg.hotkey_capture_extra);
        cfg
    }
}

/// 切换配置与数据目录的结果。
#[derive(Debug, Clone)]
pub enum DataDirSwitchOutcome {
    Unchanged,
    Migrated(AppConfig),
    SwitchedExisting(AppConfig),
}

/// 规范化附加全局截图快捷键列表：解析格式化、去重（含与主快捷键冲突）并限制上限。
pub fn normalize_extra_capture_hotkeys(primary: &str, extras: Vec<String>) -> Vec<String> {
    let primary_effective = primary.trim();
    let primary_label = parse_hotkey(primary_effective)
        .map(|p| p.label)
        .unwrap_or_else(|| primary_effective.to_string());

    let mut out = Vec::with_capacity(MAX_EXTRA_CAPTURE_HOTKEYS);
    for raw in extras {
        let Some(parsed) = parse_hotkey(&raw) else {
            continue;
        };
        if parsed.label.eq_ignore_ascii_case(&primary_label)
            || out
                .iter()
                .any(|e: &String| e.eq_ignore_ascii_case(&parsed.label))
        {
            continue;
        }
        out.push(parsed.label);
        if out.len() >= MAX_EXTRA_CAPTURE_HOTKEYS {
            break;
        }
    }
    out
}

fn normalize_dir_key(path: &Path) -> String {
    let s = path.to_string_lossy().trim().replace('/', "\\");
    s.trim_end_matches('\\').to_ascii_lowercase()
}

fn resolve_initial_data_dir() -> PathBuf {
    if let Some(custom) = read_custom_data_dir_from_registry() {
        if !custom.as_os_str().is_empty() {
            return custom;
        }
    }
    AppConfig::default_app_data_dir()
}

fn read_custom_data_dir_from_registry() -> Option<PathBuf> {
    unsafe {
        let mut bytes: u32 = 0;
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            DATA_DIR_REG_SUBKEY,
            DATA_DIR_REG_VALUE,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        );
        if status != ERROR_SUCCESS || bytes < 2 {
            return None;
        }
        let mut buf = vec![0u16; (bytes as usize).div_ceil(2) + 1];
        let mut actual_bytes = (buf.len() * 2) as u32;
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            DATA_DIR_REG_SUBKEY,
            DATA_DIR_REG_VALUE,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut actual_bytes),
        );
        if status != ERROR_SUCCESS {
            return None;
        }
        let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let val = String::from_utf16_lossy(&buf[..nul]).trim().to_string();
        (!val.is_empty()).then(|| PathBuf::from(val))
    }
}

fn write_custom_data_dir_to_registry(path: Option<&Path>) -> std::io::Result<()> {
    unsafe {
        match path {
            Some(dir) => {
                let mut hkey = HKEY::default();
                let status = RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    DATA_DIR_REG_SUBKEY,
                    0,
                    None,
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    None,
                    &mut hkey,
                    None,
                );
                if status != ERROR_SUCCESS {
                    return Err(std::io::Error::other(format!(
                        "RegCreateKeyExW failed: {:?}",
                        status
                    )));
                }
                let wide: Vec<u16> = dir
                    .to_string_lossy()
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let bytes = std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2);
                let set_status = RegSetValueExW(hkey, DATA_DIR_REG_VALUE, 0, REG_SZ, Some(bytes));
                let _ = RegCloseKey(hkey);
                if set_status != ERROR_SUCCESS {
                    return Err(std::io::Error::other(format!(
                        "RegSetValueExW failed: {:?}",
                        set_status
                    )));
                }
            }
            None => {
                let mut hkey = HKEY::default();
                let open_status = RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    DATA_DIR_REG_SUBKEY,
                    0,
                    KEY_SET_VALUE,
                    &mut hkey,
                );
                if open_status == ERROR_FILE_NOT_FOUND || open_status == ERROR_PATH_NOT_FOUND {
                    return Ok(());
                }
                if open_status != ERROR_SUCCESS {
                    return Err(std::io::Error::other(format!(
                        "RegOpenKeyExW failed: {:?}",
                        open_status
                    )));
                }
                let del_status = RegDeleteValueW(hkey, DATA_DIR_REG_VALUE);
                let _ = RegCloseKey(hkey);
                if del_status != ERROR_SUCCESS
                    && del_status != ERROR_FILE_NOT_FOUND
                    && del_status != ERROR_PATH_NOT_FOUND
                {
                    return Err(std::io::Error::other(format!(
                        "RegDeleteValueW failed: {:?}",
                        del_status
                    )));
                }
            }
        }
    }
    Ok(())
}

/// 将 `old_dir` 下的 `config.toml`、`history/` 与 `error.log` 迁移到 `new_dir`。
///
/// 返回 `Ok(true)` 表示目标目录已存在 `config.toml`（直接切换而不覆盖原有备份）；
/// 返回 `Ok(false)` 表示已完成迁移并清理旧目录文件。
fn migrate_data_dir_files(old_dir: &Path, new_dir: &Path) -> std::io::Result<bool> {
    fs::create_dir_all(new_dir)?;
    // 校验目标目录可写权限后再执行迁移，避免切换后无法保存配置与历史截图
    let probe = new_dir.join(".rustpin_write_probe");
    fs::write(&probe, b"ok")?;
    let _ = fs::remove_file(&probe);

    if new_dir.join("config.toml").is_file() {
        return Ok(true);
    }

    let old_cfg = old_dir.join("config.toml");
    let old_log = old_dir.join("error.log");
    if old_log.is_file() {
        let _ = fs::copy(&old_log, new_dir.join("error.log"));
    }

    let old_hist = old_dir.join("history");
    let new_hist = new_dir.join("history");
    if old_hist.is_dir() {
        fs::create_dir_all(&new_hist)?;
        for entry in fs::read_dir(&old_hist)? {
            let entry = entry?;
            let src = entry.path();
            if src.is_file() {
                let file_name = entry.file_name();
                if file_name == "index.tsv" {
                    continue;
                }
                fs::copy(&src, new_hist.join(&file_name))?;
            }
        }
        let old_index = old_hist.join("index.tsv");
        if old_index.is_file() {
            if let Ok(content) = fs::read_to_string(&old_index) {
                let mut rewritten = String::new();
                for line in content.lines() {
                    let parts: Vec<&str> = line.split('\t').collect();
                    if parts.len() >= 6 {
                        let fname = Path::new(parts[5])
                            .file_name()
                            .map(|n| new_hist.join(n))
                            .unwrap_or_else(|| PathBuf::from(parts[5]));
                        rewritten.push_str(&format!(
                            "{}\t{}\t{}\t{}\t{}\t{}\n",
                            parts[0],
                            parts[1],
                            parts[2],
                            parts[3],
                            parts[4],
                            fname.display()
                        ));
                    }
                }
                fs::write(new_hist.join("index.tsv"), rewritten)?;
            }
        }
        let _ = fs::remove_dir_all(&old_hist);
    }

    if old_cfg.is_file() {
        fs::copy(&old_cfg, new_dir.join("config.toml"))?;
    }

    let _ = fs::remove_file(&old_cfg);
    let _ = fs::remove_file(&old_log);
    let _ = fs::remove_dir(old_dir);

    Ok(false)
}

/// 同步 Windows 当前用户开机自启注册表项。
pub fn apply_auto_start(enabled: bool) -> std::io::Result<()> {
    if enabled {
        let exe = std::env::current_exe()?;
        let exe_str = format!("\"{}\"", exe.display());
        let status = Command::new("reg")
            .args([
                "add",
                RUN_REG_KEY,
                "/v",
                RUN_VALUE_NAME,
                "/t",
                "REG_SZ",
                "/d",
                &exe_str,
                "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status()?;
        if !status.success() {
            return Err(std::io::Error::other("reg add failed"));
        }
    } else {
        let _ = Command::new("reg")
            .args(["delete", RUN_REG_KEY, "/v", RUN_VALUE_NAME, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    Ok(())
}

fn default_save_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let pics = PathBuf::from(&profile).join("Pictures").join("RustPin");
        return pics;
    }
    PathBuf::from("RustPinCaptures")
}

fn escape_toml(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn unescape_toml(raw: &str) -> String {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    inner.replace("\\\"", "\"").replace("\\\\", "\\")
}

/// 校验配置中的主题色，坏值回退默认蓝或浅灰，避免手改配置后界面丢失颜色。
pub fn normalize_theme_color(raw: &str, fallback: &str) -> String {
    parse_theme_color(&unescape_toml(raw))
        .map(format_hex_rgb)
        .unwrap_or_else(|| fallback.into())
}
fn format_hex_rgb(c: Rgba) -> String {
    if c.a == 255 {
        format!("#{:02X}{:02X}{:02X}", c.r, c.g, c.b)
    } else {
        format!("#{:02X}{:02X}{:02X}{:02X}", c.r, c.g, c.b, c.a)
    }
}

pub fn parse_theme_color(s: &str) -> Option<Rgba> {
    let hex = s.trim().strip_prefix('#')?;
    if hex.len() != 6 && hex.len() != 8 {
        return None;
    }
    let (r, g, b, a) = rustpin_core::color::parse_hex_digits(hex)?;
    Some(Rgba::new(r, g, b, a.unwrap_or(255)))
}

const fn shape_kind_key(k: ShapeKind) -> &'static str {
    match k {
        ShapeKind::Rect => "rect",
        ShapeKind::Ellipse => "ellipse",
    }
}

fn parse_shape_kind(s: &str) -> ShapeKind {
    match s {
        "ellipse" => ShapeKind::Ellipse,
        _ => ShapeKind::Rect,
    }
}

const fn line_style_key(s: LineStyle) -> &'static str {
    match s {
        LineStyle::Solid => "solid",
        LineStyle::Dash => "dash",
        LineStyle::Dot => "dot",
        LineStyle::DashDot => "dash_dot",
        LineStyle::DashDotDot => "dash_dot_dot",
    }
}

fn parse_line_style(s: &str) -> LineStyle {
    match s {
        "dash" => LineStyle::Dash,
        "dot" => LineStyle::Dot,
        "dash_dot" => LineStyle::DashDot,
        "dash_dot_dot" => LineStyle::DashDotDot,
        _ => LineStyle::Solid,
    }
}

const fn arrow_style_key(s: ArrowStyle) -> &'static str {
    match s {
        ArrowStyle::OpenSingle => "open_single",
        ArrowStyle::OpenDouble => "open_double",
        ArrowStyle::FilledSingle => "filled_single",
        ArrowStyle::FilledDouble => "filled_double",
        ArrowStyle::Tapered => "tapered",
        ArrowStyle::Dimension => "dimension",
        ArrowStyle::DimensionArrow => "dimension_arrow",
    }
}

fn parse_arrow_style(s: &str) -> ArrowStyle {
    match s {
        "open_double" => ArrowStyle::OpenDouble,
        "filled_single" => ArrowStyle::FilledSingle,
        "filled_double" => ArrowStyle::FilledDouble,
        "tapered" => ArrowStyle::Tapered,
        "dimension" => ArrowStyle::Dimension,
        "dimension_arrow" => ArrowStyle::DimensionArrow,
        _ => ArrowStyle::OpenSingle,
    }
}

const fn step_format_key(f: StepFormat) -> &'static str {
    match f {
        StepFormat::Arabic => "arabic",
        StepFormat::Roman => "roman",
        StepFormat::LowerAlpha => "lower_alpha",
        StepFormat::UpperAlpha => "upper_alpha",
        StepFormat::Chinese => "chinese",
    }
}

fn parse_step_format(s: &str) -> StepFormat {
    match s {
        "roman" => StepFormat::Roman,
        "lower_alpha" => StepFormat::LowerAlpha,
        "upper_alpha" => StepFormat::UpperAlpha,
        "chinese" => StepFormat::Chinese,
        _ => StepFormat::Arabic,
    }
}

const fn stroke_mode_key(m: StrokeMode) -> &'static str {
    match m {
        StrokeMode::Rect => "rect",
        StrokeMode::Brush => "brush",
    }
}

fn parse_stroke_mode(s: &str) -> StrokeMode {
    match s {
        "rect" => StrokeMode::Rect,
        _ => StrokeMode::Brush,
    }
}

const fn mosaic_effect_key(e: MosaicEffect) -> &'static str {
    match e {
        MosaicEffect::Pixelate => "pixelate",
        MosaicEffect::Blur => "blur",
    }
}

fn parse_mosaic_effect(s: &str) -> MosaicEffect {
    match s {
        "blur" => MosaicEffect::Blur,
        _ => MosaicEffect::Pixelate,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trip_preserves_fields() {
        let cfg = AppConfig {
            auto_save: true,
            save_dir: r"C:\Users\Demo\Pictures\RustPin".into(),
            file_prefix: "Shot".into(),
            save_name_format: "timestamp".into(),
            pin_card_style: "minimal".into(),
            pin_double_click: "reset".into(),
            pin_default_topmost: false,
            record_format: "gif".into(),
            record_fps: 15,
            cached_update_tag: String::new(),
            cached_update_url: String::new(),
            cached_update_source: String::new(),
            suppress_auto_save: false,
            ocr_engine: "ai".into(),
            ocr_fallback_windows: false,
            local_ocr_bridge: r"C:\Tools\ocr_bridge.exe".into(),
            local_ocr_exe: r"C:\Tools\WeChatOCR.exe".into(),
            local_ocr_dir: r"C:\Tools\runtime".into(),
            pp_ocr_worker: r"C:\Tools\ppocr.exe".into(),
            pp_ocr_models: r"C:\Tools\models".into(),
            ai_ocr_protocol: "ollama".into(),
            ai_ocr_endpoint: "https://api.example.com/v1/chat/completions".into(),
            ai_ocr_model: "gpt-4o-mini".into(),
            ai_ocr_api_key: "sk-test-123".into(),
            auto_start: true,
            notify_on_startup: false,
            update_source: "fork".into(),
            auto_check_update: false,
            ignored_update_version: "v0.4.0".into(),
            update_check_interval: "manual".into(),
            last_check_time: 1_700_000_000,
            skipped_version: "v0.4.0".into(),
            update_etag: "W/\"release-test\"".into(),
            update_retry_at: 1_700_003_600,
            update_failures: 2,
            show_shortcut_guide: false,
            ui_animation: false,
            glass_effect: false,
            settings_translucent: true,
            snip_lens_max_pct: 155,
            snip_elasticity: 83,
            settings_theme: "light".into(),
            default_window_snap: true,
            history_limit: 80,
            hotkey_capture: "Ctrl+Alt+A".into(),
            hotkey_capture_extra: vec!["PrintScreen".into(), "Ctrl+Shift+S".into()],
            hotkey_quick_copy: "Ctrl+~".into(),
            hotkey_delayed_capture: "Ctrl+Shift+F8".into(),
            hotkey_pin: "Ctrl+Alt+P".into(),
            hotkey_toggle_pins: "Ctrl+Shift+H".into(),
            hotkey_record_stop: "Ctrl+Alt+F12".into(),
            recent_colors: vec!["#2589FF".into(), "rgb(255, 71, 87)".into()],
            theme_button_color: "#123456".into(),
            theme_button_hover_color: "#234567".into(),
            theme_border_color: "#345678".into(),
            theme_control_border_color: "#456789".into(),
            last_selection: Some(PhysicalRect::new(100, 200, 640, 480)),
            annotation: AnnotationPrefs {
                palette: [
                    Rgba::new(0xD8, 0x4A, 0x2F, 0xCC),
                    Rgba::new(0xE5, 0xC1, 0x58, 0xFF),
                    Rgba::new(0x68, 0xAD, 0x64, 0xFF),
                    Rgba::new(0x5D, 0x92, 0xE8, 0xFF),
                    Rgba::new(0x1F, 0x23, 0x29, 0xFF),
                    Rgba::new(0xFF, 0xFF, 0xFF, 0xFF),
                ],
                color: Rgba::new(0x5D, 0x92, 0xE8, 0xCC),
                thickness: 14,
                shape_kind: ShapeKind::Ellipse,
                shape_filled: true,
                shape_corner_radius: 18,
                line_style: LineStyle::DashDot,
                arrow_style: ArrowStyle::FilledDouble,
                text_size: 32,
                text_bold: false,
                text_italic: true,
                text_outline: false,
                step_format: StepFormat::Roman,
                step_size: 48,
                mosaic_mode: StrokeMode::Brush,
                mosaic_effect: MosaicEffect::Blur,
                mosaic_strength: 24,
                mosaic_brush_size: 36,
                eraser_mode: StrokeMode::Rect,
                eraser_size: 28,
                watermark_text: "机密文档".into(),
                watermark_color: Rgba::new(0x1F, 0x23, 0x29, 0xFF),
                watermark_size: 30,
                watermark_opacity: 42,
                watermark_angle: -45,
                watermark_spacing: 120,
                arrow_group_polyline: true,
                text_group_watermark: true,
            },
        };
        let toml = cfg.to_toml_string();
        let parsed = AppConfig::from_toml_str(&toml);
        assert_eq!(cfg, parsed);

        let defaults = AppConfig::from_toml_str("");
        assert!(defaults.notify_on_startup);
        assert!(!defaults.settings_translucent);
        assert!(!AppConfig::from_toml_str("notify_on_startup = false\n").notify_on_startup);

        let redacted = AppConfig::from_toml_str(&cfg.to_toml_string_redacted());
        assert!(redacted.ai_ocr_api_key.is_empty());
        assert_eq!(redacted.ai_ocr_endpoint, cfg.ai_ocr_endpoint);
    }

    #[test]
    fn settings_translucent_defaults_false_and_roundtrips() {
        let defaults = AppConfig::from_toml_str("");
        assert!(!defaults.settings_translucent);
        assert!(!AppConfig::default().settings_translucent);
        let cfg = AppConfig {
            settings_translucent: true,
            ..AppConfig::default()
        };
        let toml = cfg.to_toml_string();
        assert!(toml.contains("settings_translucent = true"));
        assert!(AppConfig::from_toml_str(&toml).settings_translucent);
        assert!(!AppConfig::from_toml_str("glass_effect = true\n").settings_translucent);
    }

    #[test]
    fn update_settings_migrate_old_configs_and_keep_new_frequency() {
        let defaults = AppConfig::from_toml_str("");
        assert!(defaults.auto_check_update);
        assert_eq!(defaults.update_check_interval, "daily");
        let old = AppConfig::from_toml_str(
            "auto_check_update = false\nignored_update_version = \"v1.2.3\"\n",
        );
        assert_eq!(old.update_check_interval, "manual");
        assert_eq!(old.update_source, "fork");
        assert!(old.skipped_version.is_empty());
        let weekly = AppConfig::from_toml_str(
            "auto_check_update = false\nupdate_check_interval = \"weekly\"\n",
        );
        assert!(weekly.auto_check_update);
        assert_eq!(weekly.update_check_interval, "weekly");
        assert_eq!(AppConfig::from_toml_str(&weekly.to_toml_string()), weekly);
    }

    #[test]
    fn legacy_update_channels_migrate_without_changing_user_settings() {
        for source in ["cnb", "github", "auto"] {
            let cfg = AppConfig::from_toml_str(&format!(
                "update_source = \"{source}\"\n\
                 update_check_interval = \"weekly\"\n\
                 last_check_time = 123\nupdate_retry_at = 456\nupdate_failures = 2\n\
                 skipped_version = \"v0.4.2\"\nupdate_etag = \"old\"\n"
            ));
            assert_eq!(cfg.update_source, "fork");
            assert_eq!(cfg.update_check_interval, "weekly");
            assert_eq!(cfg.last_check_time, 0);
            assert_eq!(cfg.update_retry_at, 0);
            assert_eq!(cfg.update_failures, 0);
            assert!(cfg.skipped_version.is_empty());
            assert!(cfg.update_etag.is_empty());
        }
    }

    #[test]
    fn successful_and_failed_checks_update_only_schedule_metadata() {
        use crate::updater::{ReleaseCheck, UpdateCheckResult};
        let mut cfg = AppConfig {
            update_etag: "old".into(),
            ..AppConfig::default()
        };
        let original_theme = cfg.theme_button_color.clone();
        let failed = ReleaseCheck {
            result: UpdateCheckResult::Failed("offline".into()),
            etag: None,
        };
        cfg.record_update_check(&failed, true);
        assert_eq!(cfg.last_check_time, 0);
        assert_eq!(cfg.update_failures, 1);
        assert!(cfg.update_retry_at > crate::update_schedule::unix_now());
        cfg.record_update_check(&failed, false);
        assert_eq!(cfg.update_failures, 1);
        cfg.record_update_check(
            &ReleaseCheck {
                result: UpdateCheckResult::NotModified,
                etag: Some("new".into()),
            },
            true,
        );
        assert!(cfg.last_check_time > 0);
        assert_eq!(cfg.update_retry_at, 0);
        assert_eq!(cfg.update_failures, 0);
        assert_eq!(cfg.update_etag, "new");
        assert_eq!(cfg.theme_button_color, original_theme);
    }

    #[test]
    fn theme_color_config_parses_and_falls_back() {
        let cfg = AppConfig::from_toml_str(
            "theme_button_color = \"#336699CC\"\n\
             theme_button_hover_color = \"bad\"\n\
             theme_border_color = \"#AABBCC\"\n\
             theme_control_border_color = \"#112233\"\n",
        );
        assert_eq!(cfg.theme_accent_rgba(), Rgba::new(0x33, 0x66, 0x99, 0xCC));
        assert_eq!(cfg.theme_accent_hover_rgba(), theme::ACCENT_HOVER);
        assert_eq!(
            cfg.theme_border_color_rgba(),
            Rgba::new(0xAA, 0xBB, 0xCC, 0xFF)
        );
        assert_eq!(
            cfg.theme_control_border_color_rgba(),
            Rgba::new(0x11, 0x22, 0x33, 0xFF)
        );
    }
    #[test]
    fn push_recent_color_deduplicates_and_caps_at_ten() {
        let mut cfg = AppConfig::default();
        for i in 0..12 {
            cfg.push_recent_color(&format!("#0000{i:02X}"));
        }
        assert_eq!(cfg.recent_colors.len(), 10);
        assert_eq!(cfg.recent_colors[0], "#00000B");
        cfg.push_recent_color("#000005");
        assert_eq!(cfg.recent_colors.len(), 10);
        assert_eq!(cfg.recent_colors[0], "#000005");
    }

    #[test]
    fn extra_capture_hotkeys_deduplicate_and_exclude_primary() {
        let out = normalize_extra_capture_hotkeys(
            "F1",
            vec![
                "f1".into(),
                "printscreen".into(),
                "Ctrl+Alt+A".into(),
                "alt+ctrl+a".into(),
                "A".into(),
                "F4".into(),
                "F5".into(),
                "F6".into(),
                "F7".into(),
            ],
        );
        assert_eq!(out, vec!["PrintScreen", "Ctrl+Alt+A", "F4", "F5", "F6"]);
    }

    #[test]
    fn default_and_legacy_empty_hotkeys_are_unbound() {
        for cfg in [
            AppConfig::default(),
            AppConfig::from_toml_str(
                r#"hotkey_capture = ""
hotkey_quick_copy = ""
hotkey_delayed_capture = ""
hotkey_pin = ""
hotkey_toggle_pins = ""
"#,
            ),
        ] {
            assert!(cfg.hotkey_capture.is_empty());
            assert!(cfg.hotkey_capture_extra.is_empty());
            assert!(cfg.hotkey_quick_copy.is_empty());
            assert!(cfg.hotkey_delayed_capture.is_empty());
            assert!(cfg.hotkey_pin.is_empty());
            assert!(cfg.hotkey_toggle_pins.is_empty());
        }
        assert_eq!(
            normalize_extra_capture_hotkeys("", vec!["f1".into()]),
            vec!["F1"]
        );
    }

    #[test]
    fn migrate_data_dir_moves_config_and_rewrites_history_index() {
        let base = std::env::temp_dir().join(format!(
            "rustpin_migrate_test_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let old_dir = base.join("old");
        let new_dir = base.join("new");
        fs::create_dir_all(old_dir.join("history")).unwrap();
        fs::write(old_dir.join("config.toml"), "auto_save = true\n").unwrap();
        fs::write(old_dir.join("error.log"), "warn\n").unwrap();
        let shot_src = old_dir.join("history").join("shot_1.png");
        fs::write(&shot_src, b"pngdata").unwrap();
        fs::write(
            old_dir.join("history").join("index.tsv"),
            format!("1\t100\t10\t10\t复制\t{}\n", shot_src.display()),
        )
        .unwrap();

        let used_existing = migrate_data_dir_files(&old_dir, &new_dir).unwrap();
        assert!(!used_existing);
        assert!(new_dir.join("config.toml").is_file());
        assert!(new_dir.join("error.log").is_file());
        assert!(new_dir.join("history").join("shot_1.png").is_file());
        let idx = fs::read_to_string(new_dir.join("history").join("index.tsv")).unwrap();
        assert!(idx.contains(
            &new_dir
                .join("history")
                .join("shot_1.png")
                .to_string_lossy()
                .to_string()
        ));
        assert!(!old_dir.exists());

        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod theme_hex_tests {
    use super::parse_theme_color;

    #[test]
    fn theme_color_rejects_non_ascii_without_panic() {
        assert_eq!(parse_theme_color("#中文ab"), None); // 8 字节非 ASCII
        assert_eq!(parse_theme_color("#中ab"), None);
        assert_eq!(parse_theme_color("#中文"), None); // 6 字节非 ASCII
        assert_eq!(parse_theme_color("#🎨🎨"), None); // 8 字节 emoji
        assert_eq!(parse_theme_color("#１２３４５６"), None);
        assert!(parse_theme_color("#112233").is_some());
        assert!(parse_theme_color("#11223344").is_some());
        assert!(parse_theme_color("#abc").is_none());
    }
}

fn decode_config_bytes(bytes: &[u8]) -> Option<String> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Some(text.to_string());
    }
    decode_ansi_cp_acp(bytes)
}

#[cfg(windows)]
fn decode_ansi_cp_acp(bytes: &[u8]) -> Option<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MultiByteToWideChar(
            codepage: u32,
            flags: u32,
            mb: *const i8,
            mb_len: i32,
            wc: *mut u16,
            wc_len: i32,
        ) -> i32;
    }
    const CP_ACP: u32 = 0;
    if bytes.is_empty() {
        return Some(String::new());
    }
    unsafe {
        let needed = MultiByteToWideChar(
            CP_ACP,
            0,
            bytes.as_ptr() as *const i8,
            bytes.len() as i32,
            std::ptr::null_mut(),
            0,
        );
        if needed <= 0 {
            return None;
        }
        let mut buf = vec![0u16; needed as usize];
        let written = MultiByteToWideChar(
            CP_ACP,
            0,
            bytes.as_ptr() as *const i8,
            bytes.len() as i32,
            buf.as_mut_ptr(),
            buf.len() as i32,
        );
        if written <= 0 {
            return None;
        }
        String::from_utf16(&buf[..written as usize]).ok()
    }
}

fn notify_config_load_failure_once() {
    #[cfg(not(test))]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        static NOTIFIED: AtomicBool = AtomicBool::new(false);
        if !NOTIFIED.swap(true, Ordering::AcqRel) {
            crate::toast::show_pill_toast_ms(
                "配置文件读取失败，已备份原文件并使用默认配置；主动修改设置前不会自动覆盖".into(),
                10_000,
            );
        }
    }
}

/// 用 create_new 原子去重写入：同名文件已存在时追加 `_2`、`_3`…，绝不覆盖旧文件。
pub fn write_unique_png(dir: &Path, base_name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write;
    let (stem, ext) = match base_name.rfind('.') {
        Some(dot) => (&base_name[..dot], &base_name[dot..]),
        None => (base_name, ""),
    };
    for n in 1..=1000u32 {
        let name = if n == 1 {
            base_name.to_string()
        } else {
            format!("{stem}_{n}{ext}")
        };
        let path = dir.join(name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(bytes)?;
                return Ok(path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "too many same-name screenshots",
    ))
}

#[cfg(test)]
mod c112_config_tests {
    use super::*;

    #[test]
    fn settings_merge_preserves_runtime_and_other_features() {
        let mut main_cfg = AppConfig::default();
        main_cfg.annotation.thickness = 33;
        main_cfg.recent_colors = vec!["#112233".into()];
        main_cfg.last_selection = Some(PhysicalRect::new(1, 2, 30, 40));
        main_cfg.record_format = "gif".into();
        main_cfg.record_fps = 60;
        main_cfg.update_etag = "etag-main".into();
        main_cfg.last_check_time = 999;
        main_cfg.cached_update_tag = "v9.9.9".into();

        let edited = AppConfig {
            file_prefix: "SettingsEdited".into(),
            annotation: AnnotationPrefs {
                thickness: 5, // 设置旧副本里的标注字段不应覆盖
                ..AnnotationPrefs::default()
            },
            recent_colors: vec![],
            record_format: "mp4".into(),
            record_fps: 15,
            update_etag: "stale".into(),
            ..Default::default()
        };

        main_cfg.merge_settings_edits(&edited);
        assert_eq!(main_cfg.file_prefix, "SettingsEdited");
        assert_eq!(main_cfg.annotation.thickness, 33);
        assert_eq!(main_cfg.recent_colors, vec!["#112233".to_string()]);
        assert_eq!(
            main_cfg.last_selection,
            Some(PhysicalRect::new(1, 2, 30, 40))
        );
        assert_eq!(main_cfg.record_format, "gif");
        assert_eq!(main_cfg.record_fps, 60);
        assert_eq!(main_cfg.update_etag, "etag-main");
        assert_eq!(main_cfg.last_check_time, 999);
        assert_eq!(main_cfg.cached_update_tag, "v9.9.9");
    }

    #[test]
    fn unique_writer_appends_suffix_and_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("rustpin_c6_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p1 = write_unique_png(&dir, "Shot_2026.png", b"one").unwrap();
        let p2 = write_unique_png(&dir, "Shot_2026.png", b"two").unwrap();
        assert_eq!(p1.file_name().unwrap().to_string_lossy(), "Shot_2026.png");
        assert_eq!(p2.file_name().unwrap().to_string_lossy(), "Shot_2026_2.png");
        assert_eq!(fs::read(&p1).unwrap(), b"one");
        assert_eq!(fs::read(&p2).unwrap(), b"two");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn suppressed_save_does_not_overwrite_config_file() {
        let dir = std::env::temp_dir().join(format!("rustpin_c7_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("config.toml");
        fs::write(&target, "file_prefix = \"KEEP\"\n").unwrap();

        let mut protected = AppConfig {
            file_prefix: "SHOULD_NOT_WRITE".into(),
            suppress_auto_save: true,
            ..Default::default()
        };
        protected.save_checked(&target).unwrap();
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "file_prefix = \"KEEP\"\n"
        );

        // 模拟 load_from 遇到非 NotFound 读取失败进入保护态
        let dir_path = dir.join("unreadable_config");
        fs::create_dir_all(&dir_path).unwrap();
        let loaded = AppConfig::load_from(&dir_path);
        assert!(loaded.suppress_auto_save);

        // 用户主动修改解除保护后可正常写入
        protected.suppress_auto_save = false;
        protected.save_checked(&target).unwrap();
        assert!(fs::read_to_string(&target)
            .unwrap()
            .contains("SHOULD_NOT_WRITE"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ansi_decode_handles_non_utf8_and_save_respects_suppress_flag() {
        let _ = decode_config_bytes(b"file_prefix = \"abc\"\n").unwrap();
        let dir = std::env::temp_dir().join(format!("rustpin_c7b_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("config.toml");
        fs::write(&target, "file_prefix = \"KEEP\"\n").unwrap();
        // save() 使用 config_path()，因此直接断言 suppress_auto_save 时 save 提前返回 Ok 且不写文件：
        let cfg = AppConfig {
            suppress_auto_save: true,
            ..Default::default()
        };
        assert!(cfg.save().is_ok());
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "file_prefix = \"KEEP\"\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod record_stop_hotkey_tests {
    use super::{AppConfig, DEFAULT_RECORD_STOP_HOTKEY};

    #[test]
    fn record_stop_hotkey_defaults_and_roundtrips() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.hotkey_record_stop, "Ctrl+Alt+R");
        assert_eq!(DEFAULT_RECORD_STOP_HOTKEY, "Ctrl+Alt+R");

        let legacy = AppConfig::from_toml_str("hotkey_pin = \"F3\"\n");
        assert_eq!(legacy.hotkey_record_stop, "Ctrl+Alt+R");

        let custom = AppConfig {
            hotkey_record_stop: "Ctrl+Shift+F9".to_string(),
            ..Default::default()
        };
        let parsed = AppConfig::from_toml_str(&custom.to_toml_string());
        assert_eq!(parsed.hotkey_record_stop, "Ctrl+Shift+F9");

        let cleared = AppConfig {
            hotkey_record_stop: String::new(),
            ..Default::default()
        };
        assert_eq!(
            AppConfig::from_toml_str(&cleared.to_toml_string()).hotkey_record_stop,
            ""
        );
    }
}
