//! 通用数据驱动扩展运行时（Extended Runtime）：
//! - 通用扩展 Script API（`stage.fullscreen_text*`、`stage.status*` / `stage.scene_status*`、
//!   `stage.affection.*` / `stat.*`、`stage.mask*`、`stage.fx*`、`canvas.play` / `canvas.clear`）
//!   及基于 `project_config.script_extensions.api_namespace_aliases` 的命名空间别名路由；
//! - 配置驱动的特殊菜单弹窗拦截（倒计时弹窗与结局弹窗）及已完成分支话题自动隐藏过滤；
//! - 对白播控（`cinematic_auto` / `cinematic_manual` / `dense_fast*` / `knowledge_notice`）
//!   与基于 `project_config.dialogue_ext` 的主角表情、行中自动切表情、动态头像/裁剪框、名牌与色值；
//! - 基于 `project_config.hud` 的右上状态模板、地名与时段多语种解析；
//! - 基于 `project_config.script_extensions.canvases` 的自定义画布预设同步；
//! - 通用持久化设置（`saki.*` 键 + `project_config.legacy_save.persistent_key_aliases` 历史键别名兼容）；
//! - 像素画中画存档 3×2 分页（`AUTO` / `QUICK` / `1..=9`）与 `legacy_save.scene_slot_migrations` 内存读档修复。
//!
//! 仅当项目启用了像素界面预设或声明了 HUD / 对话扩展 / 脚本扩展配置时自动激活，
//! 对标准引擎项目保持零侵入、完全向后兼容。

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use saki_assets::{
    AssetStore, CanvasPresetConfig, DialogueExtConfig, HudConfig, MidlineSwitchConfig,
    OpeningEchoConfig, PopupInterceptorConfig, SceneSlotMigrationConfig, ScriptExtensionsConfig,
    VisitedChoiceFilterConfig,
};
use saki_audio::AudioChannel;
use saki_scene::{
    FilterAnimKind, LayerSource, SceneFilterKind, SceneFilterState, SceneObject,
    inspect_sks_layers_info, layers_have_cg, layers_have_pip_stage_background, parse_hex_color,
};
use saki_script::{
    MapEvalContext, MenuItem, Stmt, Value, eval_expr, normalize_language_tag,
    resolve_localized_text,
};

use crate::GameVm;
use crate::save::{self, SaveSnapshot};
use crate::ui_contract::{ActiveScreen, SaveSlotInfo, UiEvent};

pub const DEFAULT_SILHOUETTE_HEX: &str = "#FF66CC";
pub const DEFAULT_SILHOUETTE_RGBA: [f32; 4] = [1.0, 0.4, 0.8, 1.0];
pub const EXTENDED_CINEMATIC_CPS: f32 = 18.0;
pub const EXTENDED_CINEMATIC_AUTO_DELAY_SECS: f32 = 0.9;
pub const EXTENDED_SLOTS_PER_PAGE: usize = 6;
pub const EXTENDED_MAX_NUMBERED_PAGES: usize = 9;

// 存入 `vm.vars` 的通用内部键名（随存档与回滚自动保存恢复）
pub const VAR_EXT_REMAINING_DAYS: &str = "_saki_ext_remaining_days";
pub const VAR_EXT_PROGRESS_PERCENT: &str = "_saki_ext_progress_percent";
pub const VAR_EXT_STATUS_TEXT_OVERRIDE: &str = "_saki_ext_status_text_override";
pub const VAR_EXT_LOCATION_KEY: &str = "_saki_ext_location_key";
pub const VAR_EXT_ACTIVE_CANVAS: &str = "_saki_ext_active_canvas";

// 通用持久化设置键名（旧键兼容由 `project_config.legacy_save.persistent_key_aliases` 驱动）
pub const KEY_TRANSITION_SPEED: &str = "saki.transition.speed";
pub const KEY_CRT_STATIC_LEVEL: &str = "saki.crt.static_level";
pub const KEY_CRT_STATIC_LEVEL_LEGACY5: &str = "saki.crt.static_level_legacy5";
pub const KEY_CRT_STATIC_DISABLED_LEGACY: &str = "saki.crt.static_disabled_legacy";
pub const KEY_CRT_ANIMATED_LEVEL: &str = "saki.crt.animated_level";
pub const KEY_CRT_ANIMATED_LEVEL_LEGACY5: &str = "saki.crt.animated_level_legacy5";
pub const KEY_CRT_ANIMATED_HALF_LEGACY: &str = "saki.crt.animated_half_legacy";
pub const KEY_CRT_ALL_DISABLED_LEGACY: &str = "saki.crt.all_disabled_legacy";
pub const KEY_DEVELOPER_FILE_LOGGING: &str = "saki.developer.file_logging";
pub const KEY_SHOW_FPS_OVERLAY: &str = "saki.display.show_fps_overlay";
pub const KEY_ENGINE_SHOW_FPS_OVERLAY: &str = "sakiengine.showFpsOverlay";
pub const KEY_FRAME_RATE_LIMIT: &str = "saki.display.frame_rate_limit";
pub const KEY_EASTER_EGG_STAGE: &str = "saki.about.easter_egg_stage";
pub const KEY_EASTER_EGG_LEGACY_BOOL: &str = "saki.about.easter_egg_legacy_bool";
pub const KEY_MENU_DISPLAY_MODE: &str = "saki.display.menu_mode";
pub const KEY_WINDOW_RESIZE_MODE: &str = "saki.display.window_resize_mode";
pub const KEY_BGM_DEFAULT_APPLIED: &str = "saki.audio.bgm_default_applied";

fn default_one_f32() -> f32 {
    1.0
}

fn default_center() -> String {
    "center".into()
}

fn default_horizontal() -> String {
    "horizontal".into()
}

fn default_tw_sfx_interval() -> f32 {
    0.08
}

fn default_crt_level() -> u8 {
    10
}

fn default_transition_speed() -> String {
    "fast".into()
}

fn default_extended_menu_display_mode() -> String {
    "fullscreen".into()
}

fn default_window_resize_mode() -> String {
    "keep_aspect".into()
}

fn default_extended_save_page_tab() -> String {
    "1".into()
}

/// 单个角色的数值/好感度运行时状态快照（用于调试与状态透传）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StatAffectionState {
    #[serde(default)]
    pub score: i32,
    #[serde(default)]
    pub rounds: i32,
    #[serde(default)]
    pub failed: bool,
    #[serde(default)]
    pub passed: bool,
}

/// 开场级联回声弹窗单个节点描述（来自 `PopupInterceptorConfig.opening_echoes`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpeningEchoSpec {
    #[serde(default)]
    pub days: i32,
    #[serde(default)]
    pub dx: f32,
    #[serde(default)]
    pub dy: f32,
}

impl From<&OpeningEchoConfig> for OpeningEchoSpec {
    fn from(cfg: &OpeningEchoConfig) -> Self {
        Self {
            days: cfg.days,
            dx: cfg.dx,
            dy: cfg.dy,
        }
    }
}

/// `stage.fullscreen_text` 全参数结构化状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FullscreenTextState {
    #[serde(default)]
    pub revision: u64,
    /// 原始含多语言标记的文本
    #[serde(default)]
    pub raw_text: String,
    /// 按当前语言解析后的正文
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub bg: String,
    #[serde(default)]
    pub color: String,
    /// `"screen"` | `"cover"` | `"width"` | `"none"`
    #[serde(default)]
    pub fit: String,
    #[serde(default)]
    pub plain: bool,
    /// `"fade"` | `"none"` | `"zoom"` | `"slideup"` | `"glitch"` | `"statusgrow"` | `"pageflip"`
    #[serde(default)]
    pub anim: String,
    #[serde(default)]
    pub duration: Option<f32>,
    #[serde(default)]
    pub elapsed: f32,
    #[serde(default)]
    pub wait: bool,
    #[serde(default)]
    pub gap_bg: Option<String>,
    #[serde(default = "default_one_f32")]
    pub font_scale: f32,
    #[serde(default = "default_one_f32")]
    pub stretch_x: f32,
    /// `"left"` | `"center"` | `"right"`
    #[serde(default = "default_center")]
    pub align: String,
    /// `"top"` | `"center"` | `"bottom"`
    #[serde(default = "default_center")]
    pub valign: String,
    #[serde(default)]
    pub typewriter: bool,
    #[serde(default)]
    pub typewriter_duration: bool,
    #[serde(default)]
    pub typewriter_sfx: Option<String>,
    #[serde(default = "default_tw_sfx_interval")]
    pub typewriter_sfx_interval: f32,
    /// 当前打字机已显字符数
    #[serde(default)]
    pub visible_chars: usize,
    #[serde(default)]
    pub post_wait: f32,
    #[serde(default)]
    pub sfx: Option<String>,
    #[serde(default)]
    pub loop_sfx: bool,
    /// `"horizontal"` | `"vertical-rl"` | `"vertical-lr"`
    #[serde(default = "default_horizontal")]
    pub direction: String,
    #[serde(default)]
    pub stroke: Option<String>,
    #[serde(default)]
    pub stroke_width: f32,
    #[serde(default)]
    pub line_widths: Vec<f32>,
    #[serde(default)]
    pub line_stretch: bool,
}

impl Default for FullscreenTextState {
    fn default() -> Self {
        Self {
            revision: 0,
            raw_text: String::new(),
            text: String::new(),
            bg: "#CC120040".into(),
            color: "#FFFFFFFF".into(),
            fit: "screen".into(),
            plain: false,
            anim: "fade".into(),
            duration: None,
            elapsed: 0.0,
            wait: false,
            gap_bg: None,
            font_scale: 1.0,
            stretch_x: 1.0,
            align: "center".into(),
            valign: "center".into(),
            typewriter: false,
            typewriter_duration: false,
            typewriter_sfx: None,
            typewriter_sfx_interval: 0.08,
            visible_chars: 0,
            post_wait: 0.0,
            sfx: None,
            loop_sfx: false,
            direction: "horizontal".into(),
            stroke: None,
            stroke_width: 0.0,
            line_widths: Vec::new(),
            line_stretch: false,
        }
    }
}

impl FullscreenTextState {
    /// 计算打字机总时长（秒）；非打字机模式返回 `0.0`。
    pub fn typewriter_total_secs(&self) -> f32 {
        if !self.typewriter {
            return 0.0;
        }
        if self.typewriter_duration {
            if let Some(dur) = self.duration {
                if dur > 0.0 {
                    return dur;
                }
            }
        }
        let runes = self.text.chars().count();
        if runes == 0 {
            return 0.0;
        }
        ((runes as f32 / 130.0) * 1000.0).round().clamp(220.0, 18000.0) / 1000.0
    }

    /// 计算总等待时长（`duration + post_wait`，钳制 `0..=120` 秒）。
    pub fn total_wait_secs(&self) -> f32 {
        (self.duration.unwrap_or(0.0).max(0.0) + self.post_wait.max(0.0)).clamp(0.0, 120.0)
    }

    /// 构造等待结束后的 `gapBg` 纯色幕布状态。
    pub fn into_gap_backdrop(&self, gap_bg: String, revision: u64) -> Self {
        Self {
            revision,
            raw_text: "\u{200B}".into(),
            text: "\u{200B}".into(),
            bg: gap_bg,
            color: "#FFFFFFFF".into(),
            fit: "screen".into(),
            plain: true,
            anim: "none".into(),
            duration: None,
            elapsed: 0.0,
            wait: false,
            gap_bg: None,
            font_scale: 1.0,
            stretch_x: 1.0,
            align: "center".into(),
            valign: "center".into(),
            typewriter: false,
            typewriter_duration: false,
            typewriter_sfx: None,
            typewriter_sfx_interval: 0.08,
            visible_chars: 1,
            post_wait: 0.0,
            sfx: None,
            loop_sfx: false,
            direction: "horizontal".into(),
            stroke: None,
            stroke_width: 0.0,
            line_widths: Vec::new(),
            line_stretch: false,
        }
    }
}

/// 特殊菜单拦截弹窗状态（由 `script_extensions.popup_interceptors` 配置驱动）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpecialPopupState {
    Countdown {
        #[serde(default)]
        days: i32,
        #[serde(default)]
        progress: i32,
        #[serde(default)]
        seq: i32,
        #[serde(default)]
        label: String,
        #[serde(default)]
        target_label: String,
        #[serde(default)]
        echo_count: usize,
        #[serde(default)]
        is_opening: bool,
        #[serde(default)]
        opening_echoes: Vec<OpeningEchoSpec>,
    },
    DeadEnd {
        #[serde(default)]
        raw_caption: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        subtitle: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        target_label: String,
        #[serde(default)]
        seq: i32,
        #[serde(default)]
        sfx_path: Option<String>,
    },
}

impl SpecialPopupState {
    pub fn target_label(&self) -> &str {
        match self {
            Self::Countdown { target_label, .. } | Self::DeadEnd { target_label, .. } => {
                target_label.as_str()
            }
        }
    }

    pub fn sfx_path(&self) -> Option<&str> {
        match self {
            Self::DeadEnd { sfx_path, .. } => sfx_path.as_deref(),
            Self::Countdown { .. } => None,
        }
    }
}

/// 自定义 ScriptCanvas 视图状态（循环、阻塞与默认时长由 `script_extensions.canvases` 配置驱动）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ScriptCanvasState {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub started_at_secs: f32,
    #[serde(default)]
    pub elapsed: f32,
    #[serde(default)]
    pub duration: f32,
    #[serde(default)]
    pub blocking: bool,
    #[serde(default)]
    pub looping: bool,
    #[serde(default)]
    pub progress: f32,
    #[serde(default)]
    pub revision: u64,
}

/// 扩展运行时持久化设置状态（CRT 扫描线、转场速度、显示模式、窗口缩放、FPS、日志与关于页彩蛋）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtendedSettingsState {
    /// 静态扫描线不透明度档位 `0..=10`（默认 `10`）
    #[serde(default = "default_crt_level")]
    pub crt_level: u8,
    /// 动态扫描线不透明度档位 `0..=10`（默认 `10`）
    #[serde(default = "default_crt_level")]
    pub crt_animated_level: u8,
    /// 故障/场景转场速度：`"fast"` | `"medium"` | `"slow"`（默认 `"fast"`）
    #[serde(default = "default_transition_speed")]
    pub transition_speed: String,
    /// 菜单页面显示模式：`"fullscreen"` | `"windowed"`（默认 `"fullscreen"`）
    #[serde(default = "default_extended_menu_display_mode")]
    pub menu_display_mode: String,
    /// 游戏窗口缩放模式：`"keep_aspect"` | `"free"`（默认 `"keep_aspect"`）
    #[serde(default = "default_window_resize_mode")]
    pub window_resize_mode: String,
    /// 项目专用 FPS 浮层开关（默认 `false`）
    #[serde(default)]
    pub show_fps_overlay: bool,
    /// 实时写入文件日志开关（默认 `false`）
    #[serde(default)]
    pub windows_file_log: bool,
    /// 帧率限制：`0` 跑满 / `60` / `30` / `20` / `10`（默认 `0`）
    #[serde(default)]
    pub frame_rate_limit: u32,
    /// 关于页制作人员连点彩蛋阶段（默认 `0`）
    #[serde(default)]
    pub developer_alias_stage: u8,
}

impl Default for ExtendedSettingsState {
    fn default() -> Self {
        Self {
            crt_level: default_crt_level(),
            crt_animated_level: default_crt_level(),
            transition_speed: default_transition_speed(),
            menu_display_mode: default_extended_menu_display_mode(),
            window_resize_mode: default_window_resize_mode(),
            show_fps_overlay: false,
            windows_file_log: false,
            frame_rate_limit: 0,
            developer_alias_stage: 0,
        }
    }
}

impl ExtendedSettingsState {
    /// 故障视频转场目标时长（毫秒）：`fast` = 150ms，`medium` = 300ms，`slow` = 500ms。
    pub fn glitch_transition_duration_ms(&self) -> u32 {
        match self.transition_speed.as_str() {
            "medium" => 300,
            "slow" => 500,
            _ => 150,
        }
    }

    /// 故障视频播放倍率：`fast` = 16.0x，`medium` = 8.0x，`slow` = 4.8x。
    pub fn glitch_playback_rate(&self) -> f32 {
        match self.transition_speed.as_str() {
            "medium" => 8.0,
            "slow" => 4.8,
            _ => 16.0,
        }
    }

    /// 场景转场速度倍率（同步到 `SceneState::set_transition_speed_multiplier`）。
    pub fn scene_transition_speed_multiplier(&self) -> f32 {
        match self.transition_speed.as_str() {
            "medium" => 1.0,
            "slow" => 0.6,
            _ => 2.0,
        }
    }
}

/// 暴露给 UI / 渲染层的通用扩展运行时结构化状态（未启用扩展配置的项目在 `UiState.extended` 中为 `None`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtendedUiState {
    #[serde(default)]
    pub remaining_days: Option<i32>,
    #[serde(default)]
    pub progress_percent: Option<i32>,
    #[serde(default)]
    pub status_text_override: Option<String>,
    #[serde(default)]
    pub status_display_text: String,
    #[serde(default)]
    pub location_key: Option<String>,
    #[serde(default)]
    pub location_display_text: Option<String>,
    #[serde(default)]
    pub fullscreen_text: Option<FullscreenTextState>,
    #[serde(default)]
    pub popup: Option<SpecialPopupState>,
    #[serde(default)]
    pub active_canvas: Option<ScriptCanvasState>,
    #[serde(default)]
    pub settings: ExtendedSettingsState,
    #[serde(default)]
    pub affection_debug: BTreeMap<String, StatAffectionState>,
    #[serde(default)]
    pub active_heroine_portrait: Option<String>,
    #[serde(default)]
    pub active_portrait_crop: Option<[f32; 4]>,
    #[serde(default)]
    pub active_namebox: Option<String>,
    #[serde(default)]
    pub active_namebox_color: Option<String>,
    #[serde(default)]
    pub active_player_avatar: Option<String>,
    #[serde(default)]
    pub is_protagonist_speaking: bool,
    #[serde(default)]
    pub midline_switch_trigger_chars: Vec<String>,
    /// 存档页签：`"auto"` | `"quick"` | `"1"`..`"9"`
    #[serde(default = "default_extended_save_page_tab")]
    pub save_page_tab: String,
    /// 对话栏播控区锁定标志（锁定后屏蔽 auto / skip / pause / other）
    #[serde(default)]
    pub playback_controls_locked: bool,
    /// 当前视觉帧是否应启用 25.5:9 画中画舞台裁剪（与 HUD 地点文本 `location_key` 解耦）：
    /// - `Some(true)`：普通非纯色、非 CG 背景图场景；
    /// - `Some(false)`：纯色场景（`#RRGGBB`）、全屏 CG 场景或无背景场景（全画布展示，不裁切、不画白边）；
    /// - `None`：未由 VM 同步（仅兼容外部单测/旧快照，按 `location_key` 兜底）。
    #[serde(default)]
    pub stage_viewport_active: Option<bool>,
    /// 当前视觉帧是否存在激活的全屏 CG。
    #[serde(default)]
    pub has_active_cg: bool,
}

impl Default for ExtendedUiState {
    fn default() -> Self {
        Self {
            remaining_days: None,
            progress_percent: None,
            status_text_override: None,
            status_display_text: String::new(),
            location_key: None,
            location_display_text: None,
            fullscreen_text: None,
            popup: None,
            active_canvas: None,
            settings: ExtendedSettingsState::default(),
            affection_debug: BTreeMap::new(),
            active_heroine_portrait: None,
            active_portrait_crop: None,
            active_namebox: None,
            active_namebox_color: None,
            active_player_avatar: None,
            is_protagonist_speaking: false,
            midline_switch_trigger_chars: Vec::new(),
            save_page_tab: default_extended_save_page_tab(),
            playback_controls_locked: false,
            stage_viewport_active: None,
            has_active_cg: false,
        }
    }
}

impl ExtendedUiState {
    /// 判定当前扩展状态是否应启用 25.5:9 画中画舞台裁剪（纯色背景或全屏 CG 一律返回 `false`）。
    pub fn should_use_stage_viewport(&self) -> bool {
        if self.has_active_cg {
            return false;
        }
        if let Some(active) = self.stage_viewport_active {
            return active;
        }
        self.location_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty() && !k.trim().starts_with('#'))
    }
}

/// VM 内部扩展运行时状态（不直接序列化到 `UiState`，仅用于计时器与修订号）。
#[derive(Debug, Clone, Default)]
pub struct ExtendedRuntime {
    pub waiting_fullscreen_text: bool,
    pub fullscreen_text_revision: u64,
    pub fullscreen_text_sfx_timer: f32,
    pub cinematic_auto_timer: f32,
    pub clock_secs: f32,
    pub last_canvas_revision: u64,
    pub last_canvas_started_at: f32,
}

// ==================== 参数、本地化与命名空间解析辅助函数 ====================

pub fn parse_bool_loose(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn find_param<'a>(params: &'a [(String, String)], keys: &[&str]) -> Option<&'a str> {
    for (k, v) in params {
        let lower = k.trim().to_ascii_lowercase();
        if keys.iter().any(|&want| lower == want) {
            return Some(v.as_str());
        }
    }
    None
}

fn normalize_hex_color_string(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    let prefixed = if let Some(h) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        format!("#{h}")
    } else if trimmed.starts_with('#') {
        trimmed.to_string()
    } else {
        format!("#{trimmed}")
    };
    if parse_hex_color(&prefixed).is_some() {
        prefixed.to_ascii_uppercase()
    } else {
        fallback.to_string()
    }
}

pub fn parse_extended_color(raw: &str, fallback: [f32; 4]) -> [f32; 4] {
    let trimmed = raw.trim();
    let prefixed = if let Some(h) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        format!("#{h}")
    } else if trimmed.starts_with('#') {
        trimmed.to_string()
    } else {
        format!("#{trimmed}")
    };
    parse_hex_color(&prefixed).unwrap_or(fallback)
}

/// 按多语种映射表查询当前语言对应的本地化条目（兼容 `zhs`/`zh_cn`、`zhc`/`zh_tw`、`jp`/`ja`、`en`、`ko`、`default`）。
pub fn lookup_localized_entry<'a>(
    map: &'a BTreeMap<String, String>,
    lang: &str,
) -> Option<&'a str> {
    if map.is_empty() {
        return None;
    }
    let raw_lower = lang.trim().to_ascii_lowercase();
    if let Some(v) = map.get(&raw_lower) {
        return Some(v.as_str());
    }
    let norm = normalize_language_tag(lang).unwrap_or("zhs");
    let candidates: &[&str] = match norm {
        "zhc" => &["zh_tw", "zhc", "zh-tw", "zh_hk", "default", "zh_cn", "zhs", "en"],
        "jp" => &["ja", "jp", "ja_jp", "default", "en", "zh_cn", "zhs"],
        "en" => &["en", "en_us", "default", "zh_cn", "zhs"],
        "ko" => &["ko", "kr", "ko_kr", "default", "en", "zh_cn", "zhs"],
        _ => &["zh_cn", "zhs", "zh-cn", "zh", "default", "en"],
    };
    for &key in candidates {
        if let Some(v) = map.get(key) {
            return Some(v.as_str());
        }
    }
    map.values().next().map(String::as_str)
}

/// 按 `script_extensions.api_namespace_aliases` 对 `<ns>.<rest>` 执行命名空间别名重写，
/// 返回规范化后的小写 API 名称。
pub fn resolve_script_api_name(cfg: &ScriptExtensionsConfig, raw_name: &str) -> String {
    let lower = raw_name.trim().to_ascii_lowercase();
    if let Some((ns, rest)) = lower.split_once('.') {
        if let Some(mapped) = cfg
            .api_namespace_aliases
            .iter()
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(ns))
            .map(|(_, v)| v.trim().to_ascii_lowercase())
        {
            if !mapped.is_empty() {
                return format!("{mapped}.{rest}");
            }
        }
    }
    lower
}

/// 判断规范化后的 API 名称是否属于回放阶段需重建状态的数据类 API（HUD 状态 / 数值统计）。
pub fn is_replayable_state_api(canonical: &str) -> bool {
    matches!(
        canonical,
        "stage.status"
            | "stage.scene_status"
            | "stage.scene.status"
            | "stage.scenestatus"
            | "stage.status.clear"
            | "stage.clear_status"
            | "stage.scene_status.clear"
            | "stage.scene.status.clear"
            | "stage.clear_scene_status"
            | "stage.affection.reset"
            | "stage.affection.add"
            | "stage.affection.evaluate"
            | "stat.reset"
            | "stat.add"
            | "stat.evaluate"
    )
}

/// 判断规范化后的 API 名称是否属于回放阶段仅在当前舞台段重建的视觉类 API（角色剪影遮罩 / 场景滤镜）。
pub fn is_replayable_stage_api(canonical: &str) -> bool {
    matches!(
        canonical,
        "stage.mask"
            | "mask"
            | "stage.character.mask"
            | "stage.char.mask"
            | "stage.charmask"
            | "stage.mask.clear"
            | "stage.character.mask.clear"
            | "stage.char.mask.clear"
            | "stage.fx"
            | "stage.filter"
            | "stage.scene_fx"
            | "stage.scene.filter"
            | "stage.fx.clear"
            | "stage.filter.clear"
            | "stage.clear_fx"
            | "stage.scene_fx.clear"
            | "stage.scene.filter.clear"
    )
}

/// 归一化音效资源路径：
/// 无扩展名优先在 `AssetStore` 中探测 `.mp3` / `.wav` / `.ogg`（默认回退 `.mp3`）；
/// 以 `Assets/` 开头原样返回；以 `sound/` 开头补 `Assets/`；其余补 `Assets/sound/`。
pub fn normalize_extended_sound_path(raw: &str, assets: &dyn AssetStore) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return String::new();
    }
    let has_ext = trimmed
        .rsplit('/')
        .next()
        .is_some_and(|file| file.contains('.'));
    let with_prefix = |base: &str| -> String {
        if base.starts_with("Assets/") || base.starts_with("assets/") {
            base.to_string()
        } else if base.starts_with("sound/") {
            format!("Assets/{base}")
        } else {
            format!("Assets/sound/{base}")
        }
    };
    if has_ext {
        let p = with_prefix(&trimmed);
        if assets.exists(&p) {
            return p;
        }
        let no_prefix = trimmed.strip_prefix("Assets/").unwrap_or(&trimmed);
        if assets.exists(no_prefix) {
            return no_prefix.to_string();
        }
        return p;
    }
    for ext in ["mp3", "wav", "ogg"] {
        let cand = with_prefix(&format!("{trimmed}.{ext}"));
        if assets.exists(&cand) {
            return cand;
        }
        let no_prefix = cand.strip_prefix("Assets/").unwrap_or(&cand);
        if assets.exists(no_prefix) {
            return no_prefix.to_string();
        }
    }
    with_prefix(&format!("{trimmed}.mp3"))
}

fn parse_fullscreen_text_params(
    params: &[(String, String)],
    revision: u64,
    lang: &str,
    default_lang: &str,
    assets: &dyn AssetStore,
) -> Option<FullscreenTextState> {
    if find_param(params, &["clear", "off", "disable"]).and_then(parse_bool_loose) == Some(true) {
        return None;
    }

    let raw_text = find_param(params, &["text"]).unwrap_or("").to_string();
    let text = resolve_localized_text(&raw_text, lang, default_lang);

    let bg = find_param(params, &["bg", "background"])
        .map(|s| normalize_hex_color_string(s, "#D8000000"))
        .unwrap_or_else(|| "#CC120040".into());

    let color = find_param(params, &["color", "textcolor", "text_color"])
        .map(|s| normalize_hex_color_string(s, "#FFFFFFFF"))
        .unwrap_or_else(|| "#FFFFFFFF".into());

    let stretch_x = find_param(params, &["stretchx", "stretch", "stretch_x"])
        .and_then(|s| s.trim().parse::<f32>().ok())
        .unwrap_or(1.0)
        .clamp(0.2, 4.0);

    let raw_anim = find_param(params, &["anim", "animation"])
        .unwrap_or("fade")
        .trim()
        .to_ascii_lowercase();
    let anim = match raw_anim.as_str() {
        "none" | "static" => "none",
        "zoom" | "zoomin" | "zoom_in" => "zoom",
        "slideup" | "slide_up" => "slideup",
        "glitch" | "glitchin" | "glitch_in" => "glitch",
        "statusgrow" | "status_grow" => "statusgrow",
        "pageflip" | "book" | "bookflip" | "book_flip" | "page" | "page_flip" | "pageturn"
        | "page_turn" => "pageflip",
        _ => "fade",
    }
    .to_string();

    let fit = match find_param(params, &["fit", "size"])
        .unwrap_or("screen")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "screen" | "fullscreen" | "fill" | "full" => "screen",
        "cover" | "crop" => "cover",
        "width" | "widest" | "longest" | "line" | "horizontal" => "width",
        "none" | "" => "none",
        _ => "screen",
    }
    .to_string();

    let font_scale = find_param(params, &["fontscale", "font_scale"])
        .and_then(|s| s.trim().parse::<f32>().ok())
        .unwrap_or(1.0)
        .clamp(0.1, 4.0);

    let mut duration = find_param(params, &["duration", "time", "hold"])
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|&d| d.is_finite() && d > 0.0);
    if duration.is_none() && anim == "statusgrow" {
        duration = Some(6.0);
    }

    let post_wait = find_param(
        params,
        &[
            "postwait",
            "post_wait",
            "linger",
            "lingerseconds",
            "linger_seconds",
            "afterwait",
            "after_wait",
        ],
    )
    .and_then(|s| s.trim().parse::<f32>().ok())
    .unwrap_or(0.0)
    .clamp(0.0, 120.0);

    let wait = find_param(params, &["wait", "blocking"])
        .and_then(parse_bool_loose)
        .unwrap_or_else(|| duration.unwrap_or(0.0) > 0.0 || post_wait > 0.0);

    let gap_bg = find_param(
        params,
        &["gapbg", "gap_bg", "interbg", "inter_bg", "betweenbg"],
    )
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(|s| normalize_hex_color_string(s, "#FF120040"));

    let align = match find_param(
        params,
        &[
            "align",
            "textalign",
            "text_align",
            "halign",
            "horizontal_align",
        ],
    )
    .unwrap_or("center")
    .trim()
    .to_ascii_lowercase()
    .as_str()
    {
        "left" | "start" => "left",
        "right" | "end" => "right",
        _ => "center",
    }
    .to_string();

    let valign = match find_param(
        params,
        &["valign", "verticalalign", "vertical_align", "v_align"],
    )
    .unwrap_or("center")
    .trim()
    .to_ascii_lowercase()
    .as_str()
    {
        "top" | "start" => "top",
        "bottom" | "end" => "bottom",
        _ => "center",
    }
    .to_string();

    let mut stroke = find_param(
        params,
        &[
            "outline",
            "stroke",
            "strokecolor",
            "stroke_color",
            "border",
            "bordercolor",
            "border_color",
        ],
    )
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(|s| normalize_hex_color_string(s, "#FFFEFEFE"));

    let mut stroke_width = find_param(
        params,
        &[
            "outlinewidth",
            "outline_width",
            "strokewidth",
            "stroke_width",
            "borderwidth",
            "border_width",
        ],
    )
    .and_then(|s| s.trim().parse::<f32>().ok())
    .unwrap_or(0.0)
    .clamp(0.0, 24.0);

    if anim == "statusgrow" && stroke.is_none() {
        stroke = Some("#FFFEFEFE".into());
        if stroke_width <= 0.0 {
            stroke_width = 3.0;
        }
    } else if stroke.is_some() && stroke_width <= 0.0 {
        stroke_width = 2.5;
    }

    let direction = match find_param(
        params,
        &[
            "direction",
            "writing",
            "writingmode",
            "writing_mode",
            "layout",
            "flow",
            "vertical",
        ],
    )
    .unwrap_or("horizontal")
    .trim()
    .to_ascii_lowercase()
    .as_str()
    {
        "true" | "1" | "yes" | "on" | "vertical" | "v" | "tategaki" | "vertical-rl" | "vrl"
        | "rl" | "right-to-left" | "rtl" => "vertical-rl",
        "vertical-lr" | "vlr" | "lr" | "left-to-right" | "ltr" => "vertical-lr",
        _ => "horizontal",
    }
    .to_string();

    let mut typewriter = false;
    let mut typewriter_force_duration = false;
    if let Some(raw_tw) = find_param(params, &["typewriter", "typing", "tw"]) {
        let lower = raw_tw.trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "duration" | "timeline") {
            typewriter = true;
            typewriter_force_duration = true;
        } else if let Some(b) = parse_bool_loose(&lower) {
            typewriter = b;
        }
    }

    let typewriter_duration = find_param(
        params,
        &[
            "typewriterduration",
            "typewriter_duration",
            "typingbyduration",
            "typing_by_duration",
            "typing_duration",
            "typeduration",
            "type_duration",
        ],
    )
    .and_then(parse_bool_loose)
    .unwrap_or_else(|| typewriter_force_duration || (typewriter && duration.unwrap_or(0.0) > 0.0));

    let typewriter_sfx = find_param(
        params,
        &[
            "typewritersfx",
            "typewriter_sfx",
            "typingsfx",
            "typing_sfx",
            "twsfx",
            "tw_sfx",
        ],
    )
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(|s| normalize_extended_sound_path(s, assets));

    let typewriter_sfx_interval = find_param(
        params,
        &[
            "typewritersfxinterval",
            "typewriter_sfx_interval",
            "typingsfxinterval",
            "typing_sfx_interval",
            "twsfxinterval",
            "tw_sfx_interval",
        ],
    )
    .and_then(|s| s.trim().parse::<f32>().ok())
    .unwrap_or(0.08)
    .clamp(0.02, 2.0);

    let plain = find_param(params, &["plain"])
        .and_then(parse_bool_loose)
        .unwrap_or(false);

    let line_widths: Vec<f32> =
        find_param(params, &["linewidths", "linewidth", "line_widths", "widths"])
            .map(|csv| {
                csv.split(',')
                    .filter_map(|p| p.trim().parse::<f32>().ok())
                    .filter(|v| v.is_finite())
                    .map(|v| v.clamp(0.1, 2.0))
                    .collect()
            })
            .unwrap_or_default();

    let line_stretch = find_param(
        params,
        &[
            "linestretch",
            "line_stretch",
            "stretchline",
            "stretch_each_line",
        ],
    )
    .and_then(parse_bool_loose)
    .unwrap_or(false);

    let sfx = find_param(params, &["sfx", "se", "sound"])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| normalize_extended_sound_path(s, assets));

    let loop_sfx = find_param(params, &["loop"])
        .and_then(parse_bool_loose)
        .unwrap_or(false);

    let initial_visible = if typewriter { 0 } else { text.chars().count() };

    Some(FullscreenTextState {
        revision,
        raw_text,
        text,
        bg,
        color,
        fit,
        plain,
        anim,
        duration,
        elapsed: 0.0,
        wait,
        gap_bg,
        font_scale,
        stretch_x,
        align,
        valign,
        typewriter,
        typewriter_duration,
        typewriter_sfx,
        typewriter_sfx_interval,
        visible_chars: initial_visible,
        post_wait,
        sfx,
        loop_sfx,
        direction,
        stroke,
        stroke_width,
        line_widths,
        line_stretch,
    })
}

// ==================== HUD 状态模板、地名与时段解析（100% 配置驱动） ====================

/// 格式化场景右上状态展示文本（完全读取 `HudConfig` 模板与默认值，未配置时回落通用中性格式）。
pub fn format_top_right_status(
    hud: &HudConfig,
    days: Option<i32>,
    progress: Option<i32>,
    custom_text: Option<&str>,
    lang: &str,
    default_lang: &str,
) -> String {
    if let Some(raw) = custom_text.map(str::trim).filter(|s| !s.is_empty()) {
        if raw.contains('/') {
            return resolve_localized_text(raw, lang, default_lang);
        }
        // 若自定义文本里恰好包含数字天数和百分比则仍按语言模板格式化；否则原样返回
        if let Some((d, p)) = extract_days_and_progress(raw) {
            return format_status_template(hud, d, p, lang);
        }
        return raw.to_string();
    }
    let d = days
        .or(hud.default_remaining_days)
        .unwrap_or(0)
        .clamp(0, 999);
    let p = progress
        .or(hud.default_progress_percent)
        .unwrap_or(0)
        .clamp(0, 999);
    format_status_template(hud, d, p, lang)
}

fn format_status_template(hud: &HudConfig, days: i32, progress: i32, lang: &str) -> String {
    let d = format!("{:03}", days.clamp(0, 999));
    let p = format!("{:03}", progress.clamp(0, 999));
    if let Some(tpl) = lookup_localized_entry(&hud.status_templates, lang) {
        return tpl.replace("{days}", &d).replace("{progress}", &p);
    }
    match normalize_language_tag(lang).unwrap_or("zhs") {
        "zhc" => format!("剩餘 {d} · 進度 {p}%"),
        "jp" => format!("残り {d} · 進行 {p}%"),
        "en" => format!("{d} Left · {p}%"),
        _ => format!("剩余 {d} · 进度 {p}%"),
    }
}

fn extract_days_and_progress(raw: &str) -> Option<(i32, i32)> {
    let mut nums = Vec::new();
    let mut cur = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_digit() {
            cur.push(ch);
        } else if !cur.is_empty() {
            if let Ok(n) = cur.parse::<i32>() {
                nums.push(n);
            }
            cur.clear();
        }
    }
    if !cur.is_empty() {
        if let Ok(n) = cur.parse::<i32>() {
            nums.push(n);
        }
    }
    if nums.len() >= 2 && raw.contains('%') {
        Some((nums[0], nums[1]))
    } else {
        None
    }
}

/// 格式化倒计时弹窗主文案（读取 `HudConfig.countdown_templates`，未配置时回落中性通用格式）。
pub fn format_countdown_popup_label(
    hud: &HudConfig,
    days: i32,
    progress: i32,
    lang: &str,
) -> String {
    let d = days.to_string();
    let p = progress.to_string();
    if let Some(tpl) = lookup_localized_entry(&hud.countdown_templates, lang) {
        return tpl.replace("{days}", &d).replace("{progress}", &p);
    }
    match normalize_language_tag(lang).unwrap_or("zhs") {
        "zhc" => format!("剩餘：{d}\n進度：{p}%"),
        "jp" => format!("残り：{d}\n進行：{p}%"),
        "en" => format!("Left: {d}\nProgress: {p}%"),
        _ => format!("剩余：{d}\n进度：{p}%"),
    }
}

/// 从背景名推导地点 key（纯色 `#...` 或 CG 不作为地点名）。
pub fn resolve_location_key_from_bg(bg: Option<&str>) -> Option<String> {
    let raw = bg?.trim();
    if raw.is_empty() || raw.starts_with('#') {
        return None;
    }
    let file = raw.rsplit('/').next().unwrap_or(raw);
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s).trim();
    if stem.is_empty() {
        return None;
    }
    let lower = stem.to_ascii_lowercase();
    if lower.starts_with("cg") && lower.len() >= 3 && lower.as_bytes()[2].is_ascii_digit() {
        return None;
    }
    Some(lower)
}

/// 将背景地点 key（如 `"station-night"` / `"room_on"`）按 `HudConfig` 解析为对应语种的显示名称。
pub fn resolve_location_display_name(
    hud: &HudConfig,
    location_key: &str,
    lang: &str,
) -> Option<String> {
    let raw = location_key.trim().to_ascii_lowercase();
    if raw.is_empty() || raw.starts_with('#') {
        return None;
    }

    // 收集配置时段 key（按长度降序，避免短后缀抢先匹配）
    let mut period_keys: Vec<String> = hud
        .time_of_day
        .keys()
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty())
        .collect();
    period_keys.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let mut base = raw.as_str();
    let mut time_tag: Option<String> = None;

    // 1. 优先剥离带连字符/下划线的时段后缀
    'sep_period: for period in &period_keys {
        for sep in ['-', '_'] {
            let suffix = format!("{sep}{period}");
            if let Some(stripped) = base.strip_suffix(&suffix) {
                base = stripped;
                time_tag = Some(period.clone());
                break 'sep_period;
            }
        }
    }

    // 2. 若未命中时段后缀，尝试剥离通用开关后缀 `-on`/`_on`/`-off`/`_off`
    if time_tag.is_none() {
        for suffix in ["-on", "_on", "-off", "_off"] {
            if let Some(stripped) = base.strip_suffix(suffix) {
                base = stripped;
                break;
            }
        }
    }

    // 3. 若仍未命中时段后缀，尝试剥离无分隔符的紧贴时段后缀（需剥离后候选地名在表中存在）
    if time_tag.is_none() {
        for period in &period_keys {
            if base.len() > period.len() && base.ends_with(period.as_str()) {
                let candidate = &base[..base.len() - period.len()];
                if lookup_location_name(hud, candidate, lang).is_some() {
                    base = candidate;
                    time_tag = Some(period.clone());
                    break;
                }
            }
        }
    }

    let place =
        lookup_location_name(hud, base, lang).or_else(|| lookup_location_name(hud, &raw, lang))?;

    if let Some(period) = time_tag {
        if let Some(period_label) = lookup_time_label(hud, &period, lang) {
            return Some(format!("{place}・{period_label}"));
        }
    }
    Some(place)
}

fn lookup_time_label(hud: &HudConfig, period: &str, lang: &str) -> Option<String> {
    let entry = hud.time_of_day.get(period).or_else(|| {
        hud.time_of_day
            .iter()
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(period))
            .map(|(_, v)| v)
    })?;
    lookup_localized_entry(entry, lang).map(str::to_string)
}

fn lookup_location_name(hud: &HudConfig, stem: &str, lang: &str) -> Option<String> {
    if hud.locations.is_empty() {
        return None;
    }
    let compact: String = stem.chars().filter(|c| *c != '_' && *c != ' ').collect();
    if let Some(entry) = hud.locations.get(stem).or_else(|| hud.locations.get(&compact)) {
        return lookup_localized_entry(entry, lang).map(str::to_string);
    }
    for (key, entry) in &hud.locations {
        let key_lower = key.trim().to_ascii_lowercase();
        if key_lower == stem || key_lower == compact {
            return lookup_localized_entry(entry, lang).map(str::to_string);
        }
    }
    None
}

// ==================== 特殊菜单弹窗拦截与已访问分支话题过滤 ====================

pub fn menu_item_target_label(item: &MenuItem) -> Option<&str> {
    item.body.iter().find_map(|node| match &node.stmt {
        Stmt::Jump { target, .. } => Some(target.as_str()),
        _ => None,
    })
}

/// 按单个 `VisitedChoiceFilterConfig` 规则解析选项目标标签对应的完成状态变量名：
/// 目标格式 `{label_prefix}{group}_topic_{index}` -> 变量 `{var_prefix}{group}_topic_{index}`。
pub fn visited_choice_var_for_label(
    target_label: &str,
    filter: &VisitedChoiceFilterConfig,
) -> Option<String> {
    let rest = target_label.strip_prefix(&filter.label_prefix)?;
    for group in &filter.groups {
        let group_trim = group.trim();
        if group_trim.is_empty() {
            continue;
        }
        let pattern = format!("{group_trim}_topic_");
        if let Some(num_str) = rest.strip_prefix(&pattern) {
            if !num_str.is_empty() && num_str.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(num) = num_str.parse::<u32>() {
                    if num >= filter.min_index && num <= filter.max_index {
                        return Some(format!("{}{group_trim}_topic_{num}", filter.var_prefix));
                    }
                }
            }
        }
    }
    None
}

/// 查找命中当前菜单全部选项的已访问分支过滤规则（菜单非空且全部选项均匹配同一规则时生效）。
pub fn find_matching_visited_choice_filter<'a>(
    items: &[MenuItem],
    filters: &'a [VisitedChoiceFilterConfig],
) -> Option<&'a VisitedChoiceFilterConfig> {
    if items.is_empty() {
        return None;
    }
    filters.iter().find(|filter| {
        !filter.groups.is_empty()
            && items.iter().all(|it| {
                menu_item_target_label(it)
                    .and_then(|t| visited_choice_var_for_label(t, filter))
                    .is_some()
            })
    })
}

/// 按 `script_extensions.popup_interceptors` 检测倒计时状态弹窗：
/// - 严格 2 项且两项 `caption.trim()` 均为 `"NO"`；
/// - 两项 `target_label` 相同且匹配某条 `kind == "countdown"` 规则的 `{label_prefix}<route>_d<days>_p<progress>_<seq>`。
pub fn detect_countdown_popup(
    items: &[MenuItem],
    interceptors: &[PopupInterceptorConfig],
    hud: &HudConfig,
    lang: &str,
) -> Option<SpecialPopupState> {
    if items.len() != 2 {
        return None;
    }
    if items[0].caption.trim() != "NO" || items[1].caption.trim() != "NO" {
        return None;
    }
    let t0 = menu_item_target_label(&items[0])?;
    let t1 = menu_item_target_label(&items[1])?;
    if t0 != t1 {
        return None;
    }
    for interceptor in interceptors {
        if !interceptor.kind.trim().eq_ignore_ascii_case("countdown") {
            continue;
        }
        let prefix = interceptor.label_prefix.trim();
        if prefix.is_empty() || !t0.starts_with(prefix) {
            continue;
        }
        let Some((days, progress, seq)) = parse_countdown_target_label(t0, prefix) else {
            continue;
        };
        let is_opening = interceptor
            .opening_label
            .as_deref()
            .map(str::trim)
            .is_some_and(|ol| !ol.is_empty() && ol == t0);
        let opening_echoes: Vec<OpeningEchoSpec> = if is_opening {
            interceptor
                .opening_echoes
                .iter()
                .map(OpeningEchoSpec::from)
                .collect()
        } else {
            Vec::new()
        };
        let echo_count = opening_echoes.len();
        let label = format_countdown_popup_label(hud, days, progress, lang);
        return Some(SpecialPopupState::Countdown {
            days,
            progress,
            seq,
            label,
            target_label: t0.to_string(),
            echo_count,
            is_opening,
            opening_echoes,
        });
    }
    None
}

fn parse_countdown_target_label(target: &str, prefix: &str) -> Option<(i32, i32, i32)> {
    let rest = target.strip_prefix(prefix)?;
    let parts: Vec<&str> = rest.split('_').collect();
    if parts.len() < 4 {
        return None;
    }
    let seq_str = *parts.last()?;
    let p_str = parts[parts.len() - 2].strip_prefix('p')?;
    let d_str = parts[parts.len() - 3].strip_prefix('d')?;
    let route_parts = &parts[..parts.len() - 3];
    if route_parts.is_empty()
        || !route_parts.iter().all(|seg| {
            !seg.is_empty()
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
    {
        return None;
    }
    if d_str.is_empty() || p_str.is_empty() || seq_str.is_empty() {
        return None;
    }
    if !d_str.bytes().all(|b| b.is_ascii_digit())
        || !p_str.bytes().all(|b| b.is_ascii_digit())
        || !seq_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let days = d_str.parse::<i32>().ok()?;
    let progress = p_str.parse::<i32>().ok()?;
    let seq = seq_str.parse::<i32>().ok()?;
    Some((days, progress, seq))
}

/// 按 `script_extensions.popup_interceptors` 检测结局（Dead End）弹窗：
/// - 严格 2 项且两项 `target_label` 相同；
/// - 匹配某条 `kind == "dead_end"` 规则的 `{label_prefix}<route>_<seq>`；
/// - 两项 `caption.trim()` 相同且以 `"NO|"` 开头，按当前语言解析后去掉 `"NO|"` 非空。
pub fn detect_dead_end_popup(
    items: &[MenuItem],
    interceptors: &[PopupInterceptorConfig],
    lang: &str,
    default_lang: &str,
) -> Option<SpecialPopupState> {
    if items.len() != 2 {
        return None;
    }
    let t0 = menu_item_target_label(&items[0])?;
    let t1 = menu_item_target_label(&items[1])?;
    if t0 != t1 {
        return None;
    }
    let c0 = items[0].caption.trim();
    let c1 = items[1].caption.trim();
    if c0 != c1 || !c0.starts_with("NO|") {
        return None;
    }
    for interceptor in interceptors {
        if !interceptor.kind.trim().eq_ignore_ascii_case("dead_end") {
            continue;
        }
        let prefix = interceptor.label_prefix.trim();
        if prefix.is_empty() || !t0.starts_with(prefix) {
            continue;
        }
        let Some(seq) = parse_dead_end_target_label(t0, prefix) else {
            continue;
        };
        let (title, subtitle, body) = parse_dead_end_localized(c0, lang, default_lang)?;
        let sfx_path = interceptor
            .sfx
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return Some(SpecialPopupState::DeadEnd {
            raw_caption: c0.to_string(),
            title,
            subtitle,
            body,
            target_label: t0.to_string(),
            seq,
            sfx_path,
        });
    }
    None
}

fn parse_dead_end_target_label(target: &str, prefix: &str) -> Option<i32> {
    let rest = target.strip_prefix(prefix)?;
    let (route, seq_str) = rest.rsplit_once('_')?;
    if route.is_empty()
        || !route
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    if seq_str.is_empty() || !seq_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    seq_str.parse::<i32>().ok()
}

pub fn parse_dead_end_localized(
    raw_caption: &str,
    lang: &str,
    default_lang: &str,
) -> Option<(String, String, String)> {
    let localized = resolve_localized_text(raw_caption, lang, default_lang);
    let trimmed = localized.trim();
    let stripped = trimmed
        .strip_prefix("NO|")
        .or_else(|| trimmed.strip_prefix("no|"))
        .unwrap_or(trimmed)
        .trim();
    if stripped.is_empty() {
        return None;
    }
    let (title, subtitle) = split_dead_end_caption(stripped);
    Some((title, subtitle, stripped.to_string()))
}

pub fn split_dead_end_caption(body: &str) -> (String, String) {
    let s = body.trim();
    if let Some((lhs, rhs)) = s.split_once('：').or_else(|| s.split_once(':')) {
        return (lhs.trim().to_string(), rhs.trim().to_string());
    }
    let upper = s.to_ascii_uppercase();
    if upper.starts_with("DEAD END") {
        let mut split_at = "DEAD END".len();
        let bytes = s.as_bytes();
        let mut cursor = split_at;
        while cursor < bytes.len() && bytes[cursor] == b' ' {
            cursor += 1;
        }
        let digit_start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
        if cursor > digit_start {
            split_at = cursor;
        }
        if split_at < s.len() {
            let lhs = s[..split_at].trim();
            let rhs = s[split_at..].trim();
            if !rhs.is_empty() {
                return (lhs.to_string(), rhs.to_string());
            }
        }
    }
    (s.to_string(), String::new())
}

// ==================== 对白播控、主角表情与视觉资产映射（100% 配置驱动） ====================

/// 查找当前对白标签命中的行中自动切表情规则。
pub fn find_active_midline_switch<'a>(
    cfg: &'a DialogueExtConfig,
    tags: &[String],
) -> Option<&'a MidlineSwitchConfig> {
    for raw in tags {
        let tag = raw.trim();
        if tag.is_empty() {
            continue;
        }
        if let Some(sw) = cfg
            .midline_expression_switches
            .iter()
            .find(|s| !s.tag.trim().is_empty() && s.tag.trim().eq_ignore_ascii_case(tag))
        {
            return Some(sw);
        }
    }
    None
}

/// 解析对白标签的播放模式、初始主角表情与次级主角表情（完全基于 `DialogueExtConfig`）。
pub fn resolve_dialogue_playback_and_expression(
    cfg: &DialogueExtConfig,
    speaker_id: &str,
    tags: &[String],
) -> (String, Option<String>, Option<String>) {
    let mut playback_mode = "normal".to_string();
    let mut primary_expr: Option<String> = None;
    let mut secondary_expr: Option<String> = None;

    for raw in tags {
        let tag = raw.trim();
        if tag.is_empty() {
            continue;
        }
        let lower = tag.to_ascii_lowercase();
        if lower == "cinematic_auto" {
            playback_mode = "cinematic_auto".into();
        } else if lower == "cinematic_manual" {
            playback_mode = "cinematic_manual".into();
        } else if lower == "dense_fast" {
            playback_mode = "dense_fast".into();
        } else if let Some(expr) = lower.strip_prefix("dense_fast_") {
            playback_mode = "dense_fast".into();
            if !expr.is_empty() && primary_expr.is_none() {
                primary_expr = Some(expr.to_string());
            }
        } else if lower == "knowledge_notice" {
            if playback_mode == "normal" {
                playback_mode = "knowledge_notice".into();
            }
        } else if let Some(sw) = cfg
            .midline_expression_switches
            .iter()
            .find(|s| !s.tag.trim().is_empty() && s.tag.trim().eq_ignore_ascii_case(tag))
        {
            let from = sw.from_expr.trim();
            let to = sw.to_expr.trim();
            if !from.is_empty() {
                primary_expr = Some(from.to_string());
            }
            if !to.is_empty() {
                secondary_expr = Some(to.to_string());
            }
        } else if lower.starts_with("shake") {
            // 震动控制标签，非主角表情
        } else if primary_expr.is_none() {
            primary_expr = Some(lower);
        }
    }

    if primary_expr.is_none() {
        let is_protag_id = cfg
            .protagonist_speaker_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|pid| speaker_id.trim().eq_ignore_ascii_case(pid));
        if is_protag_id {
            primary_expr = cfg
                .protagonist_default_expression
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
    }

    (playback_mode, primary_expr, secondary_expr)
}

/// 行中变脸边界检测：按配置的 `trigger_chars` 顺序查找全文首个命中字符（或子串）的字符索引。
pub fn find_midline_boundary_char_index(
    full_text: &str,
    trigger_chars: &[String],
) -> Option<usize> {
    for trigger in trigger_chars {
        let mut chars = trigger.chars();
        let Some(first) = chars.next() else {
            continue;
        };
        if chars.next().is_none() {
            if let Some(idx) = full_text.chars().position(|c| c == first) {
                return Some(idx);
            }
        } else if let Some(byte_idx) = full_text.find(trigger.as_str()) {
            return Some(full_text[..byte_idx].chars().count());
        }
    }
    None
}

/// 判断当前对白是否为主角发言（依据 `protagonist_speaker_id` 与 `protagonist_display_names`）。
pub fn is_protagonist_speaking(
    cfg: &DialogueExtConfig,
    speaker_id: &str,
    speaker_name: &str,
) -> bool {
    let name = speaker_name.trim();
    if name.is_empty() {
        return false;
    }
    if let Some(pid) = cfg
        .protagonist_speaker_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if speaker_id.trim().eq_ignore_ascii_case(pid) {
            return true;
        }
    }
    cfg.protagonist_display_names
        .iter()
        .any(|n| !n.trim().is_empty() && n.trim() == name)
}

/// 按 `DialogueExtConfig.portraits` 解析角色头像路径及裁剪框 `[left, top, right, bottom]`。
pub fn resolve_speaker_portrait(
    cfg: &DialogueExtConfig,
    speaker_id: &str,
    speaker_name: &str,
) -> (Option<String>, Option<[f32; 4]>) {
    if speaker_name.trim().is_empty() {
        return (None, None);
    }
    let sid = speaker_id.trim();
    for entry in &cfg.portraits {
        if entry
            .speakers
            .iter()
            .any(|s| s.trim().eq_ignore_ascii_case(sid))
        {
            let asset = entry.asset.trim();
            if !asset.is_empty() {
                return (Some(asset.to_string()), entry.crop_ltrb);
            }
        }
    }
    (None, None)
}

/// 按 `DialogueExtConfig.nameboxes` 与 `default_namebox` 解析姓名框底图与文字色。
pub fn resolve_speaker_namebox(
    cfg: &DialogueExtConfig,
    speaker_id: &str,
    speaker_name: &str,
) -> (Option<String>, Option<String>) {
    if speaker_name.trim().is_empty() {
        return (None, None);
    }
    let sid = speaker_id.trim();
    for entry in &cfg.nameboxes {
        if entry
            .speakers
            .iter()
            .any(|s| s.trim().eq_ignore_ascii_case(sid))
        {
            let asset = entry
                .asset
                .trim()
                .is_empty()
                .then(|| cfg.default_namebox.clone())
                .unwrap_or_else(|| Some(entry.asset.trim().to_string()));
            let color = entry
                .text_color
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            return (asset, color);
        }
    }
    let default_nb = cfg
        .default_namebox
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (default_nb, None)
}

fn format_protagonist_avatar(cfg: &DialogueExtConfig, expr: &str) -> Option<String> {
    let tpl = cfg
        .protagonist_avatar_template
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(tpl.replace("{expr}", expr))
}

/// 左侧头像资产路径映射（角色动态头像 -> 主角表情模板 -> 旁白附带主角表情 -> 旁白默认头像）。
pub fn resolve_player_avatar_asset(
    cfg: &DialogueExtConfig,
    speaker_id: &str,
    speaker_name: &str,
    protagonist_expr: Option<&str>,
) -> Option<String> {
    if let (Some(portrait), _) = resolve_speaker_portrait(cfg, speaker_id, speaker_name) {
        return Some(portrait);
    }
    let is_protag_id = cfg
        .protagonist_speaker_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|pid| speaker_id.trim().eq_ignore_ascii_case(pid));
    if is_protag_id && !speaker_name.trim().is_empty() {
        let expr = protagonist_expr
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                cfg.protagonist_default_expression
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        if let Some(e) = expr {
            if let Some(path) = format_protagonist_avatar(cfg, e) {
                return Some(path);
            }
        }
    }
    if speaker_name.trim().is_empty() {
        if let Some(expr) = protagonist_expr.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(path) = format_protagonist_avatar(cfg, expr) {
                return Some(path);
            }
        }
    }
    cfg.narrator_avatar
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

// ==================== 通用读档内存槽位兼容迁移 ====================

fn scene_bg_matches_hex(snap: &SaveSnapshot, target_hex: &str) -> bool {
    let target_rgba = parse_hex_color(target_hex);
    let target_upper = target_hex.trim().to_ascii_uppercase();
    let Some(objs) = snap.scene.layers.get("master") else {
        return false;
    };
    objs.iter().any(|o| {
        if !o.is_scene_bg {
            return false;
        }
        if o.tag.eq_ignore_ascii_case(target_hex.trim()) {
            return true;
        }
        o.layers.iter().any(|l| match &l.source {
            LayerSource::Solid(c) => target_rgba.is_some_and(|rgba| {
                (c[0] - rgba[0]).abs() < 0.02
                    && (c[1] - rgba[1]).abs() < 0.02
                    && (c[2] - rgba[2]).abs() < 0.02
            }),
            LayerSource::Image(p) => p.to_ascii_uppercase().contains(&target_upper),
            _ => false,
        })
    })
}

fn object_slot_key(obj: &SceneObject) -> &str {
    obj.alias.as_deref().unwrap_or(obj.tag.as_str())
}

fn is_slot_match(obj: &SceneObject, name: &str) -> bool {
    let k = object_slot_key(obj);
    k.eq_ignore_ascii_case(name) || k.eq_ignore_ascii_case(&format!("slot:{name}"))
}

/// 仅在读档瞬间在内存中按 `legacy_save.scene_slot_migrations` 规则迁移旧场景槽位，绝不改写磁盘存档。
pub fn prepare_snapshot_for_load(
    snap: &mut SaveSnapshot,
    migrations: &[SceneSlotMigrationConfig],
) {
    for rule in migrations {
        let to_slot = rule.to_slot.trim();
        if rule.from_slots.is_empty() || to_slot.is_empty() {
            continue;
        }
        if let Some(bg_hex) = rule
            .match_bg_color
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !scene_bg_matches_hex(snap, bg_hex) {
                continue;
            }
        }
        let Some(objs) = snap.scene.layers.get_mut("master") else {
            continue;
        };

        let source_opt = rule
            .from_slots
            .iter()
            .find_map(|from_slot| {
                let fs = from_slot.trim();
                if fs.is_empty() {
                    return None;
                }
                objs.iter()
                    .find(|o| !o.is_scene_bg && !o.is_cg && is_slot_match(o, fs))
            })
            .cloned();

        let Some(source) = source_opt else {
            continue;
        };

        let existing_target = objs
            .iter()
            .find(|o| !o.is_scene_bg && !o.is_cg && is_slot_match(o, to_slot))
            .cloned();

        let mut actor = existing_target.unwrap_or_else(|| {
            let mut cloned = source.clone();
            cloned.tag = to_slot.to_string();
            cloned.alias = Some(to_slot.to_string());
            cloned
        });

        if rule.clear_silhouette {
            actor.set_silhouette_color(None);
        } else {
            let already_revealed = actor.transform.mask_reveal >= 1.0
                || (actor.transform.silhouette_color.is_none()
                    && (actor.attributes.iter().any(|a| a.eq_ignore_ascii_case("pose"))
                        || (actor.transform.xpos.as_f32_raw() - 0.5).abs() < 0.02));
            if !already_revealed && actor.transform.silhouette_color.is_none() {
                actor.set_silhouette_color(source.transform.silhouette_color);
            }
        }

        objs.retain(|o| {
            if o.is_scene_bg || o.is_cg {
                return true;
            }
            if is_slot_match(o, to_slot) {
                return false;
            }
            !rule
                .from_slots
                .iter()
                .any(|fs| !fs.trim().is_empty() && is_slot_match(o, fs.trim()))
        });
        objs.push(actor);
    }
}

// ==================== GameVm 扩展运行时集成方法 ====================

impl GameVm {
    /// 判断当前项目是否启用扩展运行时（像素界面预设、HUD、对话扩展或脚本扩展任一已配置）。
    pub fn uses_extended_runtime(&self) -> bool {
        let cfg = &self.project_config;
        cfg.uses_pixel_ui()
            || cfg.hud.default_remaining_days.is_some()
            || cfg.hud.default_progress_percent.is_some()
            || !cfg.hud.status_templates.is_empty()
            || !cfg.hud.countdown_templates.is_empty()
            || !cfg.hud.locations.is_empty()
            || !cfg.hud.time_of_day.is_empty()
            || cfg.dialogue_ext.protagonist_speaker_id.is_some()
            || cfg.dialogue_ext.protagonist_default_expression.is_some()
            || cfg.dialogue_ext.protagonist_avatar_template.is_some()
            || cfg.dialogue_ext.narrator_avatar.is_some()
            || !cfg.dialogue_ext.midline_expression_switches.is_empty()
            || !cfg.dialogue_ext.portraits.is_empty()
            || !cfg.dialogue_ext.nameboxes.is_empty()
            || cfg.dialogue_ext.default_namebox.is_some()
            || !cfg.script_extensions.api_namespace_aliases.is_empty()
            || cfg.script_extensions.stat_var_prefix.is_some()
            || !cfg.script_extensions.popup_interceptors.is_empty()
            || !cfg.script_extensions.visited_choice_filters.is_empty()
            || !cfg.script_extensions.canvases.is_empty()
    }

    /// 返回数值/好感度统计变量前缀（读取 `script_extensions.stat_var_prefix`，默认 `"saki"`）。
    pub fn stat_var_prefix(&self) -> &str {
        self.project_config
            .script_extensions
            .stat_var_prefix
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("saki")
    }

    /// 查询持久化键值：先读通用规范键 `canonical`，未命中时按 `legacy_save.persistent_key_aliases` 回退读取。
    pub(crate) fn get_persistent_with_aliases(&self, canonical: &str) -> Option<&Value> {
        if let Some(v) = self.persistent.data.get(canonical) {
            return Some(v);
        }
        if let Some(aliases) = self
            .project_config
            .legacy_save
            .persistent_key_aliases
            .get(canonical)
        {
            for alias in aliases {
                if let Some(v) = self.persistent.data.get(alias) {
                    return Some(v);
                }
            }
        }
        None
    }

    /// 检查持久化层是否已存在该规范键或其任一配置别名。
    pub(crate) fn has_persistent_with_aliases(&self, canonical: &str) -> bool {
        self.get_persistent_with_aliases(canonical).is_some()
    }

    fn resolve_persistent_setting_key<'a>(&'a self, raw_key: &'a str) -> String {
        let trimmed = raw_key.trim();
        let lower = trimmed.to_ascii_lowercase();
        for (canonical, aliases) in &self.project_config.legacy_save.persistent_key_aliases {
            if canonical.eq_ignore_ascii_case(trimmed)
                || aliases.iter().any(|a| a.eq_ignore_ascii_case(trimmed))
            {
                return canonical.to_ascii_lowercase();
            }
        }
        lower
    }

    pub(crate) fn lookup_canvas_preset(&self, id: &str) -> Option<&CanvasPresetConfig> {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return None;
        }
        self.project_config
            .script_extensions
            .canvases
            .get(trimmed)
            .or_else(|| {
                self.project_config
                    .script_extensions
                    .canvases
                    .iter()
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case(trimmed))
                    .map(|(_, v)| v)
            })
    }

    fn configured_easter_egg_alias_count(&self) -> usize {
        self.project_config
            .pixel_ui
            .about
            .staff
            .iter()
            .filter_map(|s| s.easter_egg.as_ref())
            .map(|egg| egg.aliases.len())
            .find(|&n| n > 0)
            .unwrap_or(3)
    }

    /// 通用项目配置同步到 `SceneState`（任何项目生效；未配置字段走默认值）。
    pub(crate) fn apply_project_config_to_scene(&mut self) {
        let (cw, ch) = self.project_config.virtual_canvas_size();
        self.scene.set_virtual_canvas_size(cw, ch);
        self.scene.set_stage_viewport(self.project_config.stage_viewport);
        self.scene
            .set_default_transition(self.project_config.default_scene_transition.clone());
        self.scene
            .set_cg_diff_dissolve_duration(self.project_config.cg_diff_dissolve_duration);
        self.scene
            .set_auto_lighting_config(self.project_config.auto_lighting.clone());
        if let Some(ext) = self.ui.extended.as_ref() {
            self.scene
                .set_transition_speed_multiplier(ext.settings.scene_transition_speed_multiplier());
        }
    }

    /// 启动初始化扩展运行时状态、默认设置与历史持久化键迁移。
    pub(crate) fn init_extended_module(&mut self) {
        if !self.uses_extended_runtime() {
            self.ui.extended = None;
            return;
        }

        let mut settings = self.load_extended_settings_from_persistent();

        // 消费 `configs.sks` 中的 `settings_defaults`（仅在未持久化覆盖时生效）
        if let Some(defaults_line) = self.sks_configs.get("settings_defaults").cloned() {
            for token in defaults_line.split_whitespace() {
                if let Some((k, v)) = token.split_once('=') {
                    match k.trim().to_ascii_lowercase().as_str() {
                        "menu_display_mode" => {
                            if !self.has_persistent_with_aliases(KEY_MENU_DISPLAY_MODE)
                                && self.persistent.settings_saved.is_none()
                            {
                                settings.menu_display_mode = if v.trim() == "windowed" {
                                    "windowed".into()
                                } else {
                                    "fullscreen".into()
                                };
                            }
                        }
                        "game_window_resize_mode" => {
                            if !self.has_persistent_with_aliases(KEY_WINDOW_RESIZE_MODE) {
                                settings.window_resize_mode = if v.trim() == "free" {
                                    "free".into()
                                } else {
                                    "keep_aspect".into()
                                };
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        // 首次启动 `default_bgm_volume`（如 0.5）：若尚未应用且音乐音量仍为默认 0.8，自动降为项目默认值
        if let Some(default_bgm) = self.project_config.default_bgm_volume {
            let applied = self
                .get_persistent_with_aliases(KEY_BGM_DEFAULT_APPLIED)
                .is_some_and(Value::is_truthy);
            if !applied {
                if self.persistent.settings_saved.is_none()
                    || (self.ui.settings.music_volume - 0.8).abs() <= 0.0001
                {
                    self.ui.settings.music_volume = default_bgm.clamp(0.0, 1.0);
                }
                self.persistent
                    .data
                    .insert(KEY_BGM_DEFAULT_APPLIED.into(), Value::Bool(true));
            }
        }

        // 同步共用 SettingsState 字段
        self.ui.settings.menu_display_mode = settings.menu_display_mode.clone();
        self.ui.settings.show_fps = settings.show_fps_overlay;
        self.ui.settings.file_logging = settings.windows_file_log;

        // 锁定浅色主题
        if self.project_config.lock_light_mode {
            self.ui.main_menu_theme_light = true;
        }

        let mut state = ExtendedUiState::default();
        state.settings = settings;
        state.status_display_text = format_top_right_status(
            &self.project_config.hud,
            None,
            None,
            None,
            &self.ui.settings.script_language,
            &self.ui.settings.default_script_language,
        );
        self.ui.extended = Some(state);

        self.apply_project_config_to_scene();
        self.sync_extended_ui_state();
    }

    fn load_extended_settings_from_persistent(&mut self) -> ExtendedSettingsState {
        let mut s = ExtendedSettingsState::default();

        if let Some(Value::Str(speed)) = self.get_persistent_with_aliases(KEY_TRANSITION_SPEED) {
            let lower = speed.trim().to_ascii_lowercase();
            if matches!(lower.as_str(), "fast" | "medium" | "slow") {
                s.transition_speed = lower;
            }
        }

        // 静态扫描线：优先读新档位，其次按别名迁移旧 5 档与更早开关
        if let Some(v) = self
            .get_persistent_with_aliases(KEY_CRT_STATIC_LEVEL)
            .and_then(Value::as_i64)
        {
            s.crt_level = v.clamp(0, 10) as u8;
        } else if let Some(v) = self
            .get_persistent_with_aliases(KEY_CRT_STATIC_LEVEL_LEGACY5)
            .and_then(Value::as_i64)
        {
            s.crt_level = (v.clamp(0, 5) * 2) as u8;
        } else if self
            .get_persistent_with_aliases(KEY_CRT_ALL_DISABLED_LEGACY)
            .is_some_and(Value::is_truthy)
            || self
                .get_persistent_with_aliases(KEY_CRT_STATIC_DISABLED_LEGACY)
                .is_some_and(Value::is_truthy)
        {
            s.crt_level = 0;
        }

        // 动态扫描线：优先读新档位，其次按别名迁移旧键
        if let Some(v) = self
            .get_persistent_with_aliases(KEY_CRT_ANIMATED_LEVEL)
            .and_then(Value::as_i64)
        {
            s.crt_animated_level = v.clamp(0, 10) as u8;
        } else if let Some(v) = self
            .get_persistent_with_aliases(KEY_CRT_ANIMATED_LEVEL_LEGACY5)
            .and_then(Value::as_i64)
        {
            s.crt_animated_level = (v.clamp(0, 5) * 2) as u8;
        } else if self
            .get_persistent_with_aliases(KEY_CRT_ALL_DISABLED_LEGACY)
            .is_some_and(Value::is_truthy)
        {
            s.crt_animated_level = 0;
        } else if self
            .get_persistent_with_aliases(KEY_CRT_ANIMATED_HALF_LEGACY)
            .is_some_and(Value::is_truthy)
        {
            s.crt_animated_level = 5;
        }

        if let Some(Value::Str(mode)) = self.get_persistent_with_aliases(KEY_MENU_DISPLAY_MODE) {
            s.menu_display_mode = if mode.trim() == "windowed" {
                "windowed".into()
            } else {
                "fullscreen".into()
            };
        } else if self.persistent.settings_saved.is_some() {
            s.menu_display_mode = self.ui.settings.menu_display_mode.clone();
        }

        if let Some(Value::Str(mode)) = self.get_persistent_with_aliases(KEY_WINDOW_RESIZE_MODE) {
            s.window_resize_mode = if mode.trim() == "free" {
                "free".into()
            } else {
                "keep_aspect".into()
            };
        }

        // FPS 浮层单向迁入：优先读规范键及项目别名；若仅引擎键为 true，迁入规范键并关闭引擎键
        let explicit_fps = self.persistent.data.get(KEY_SHOW_FPS_OVERLAY).or_else(|| {
            self.project_config
                .legacy_save
                .persistent_key_aliases
                .get(KEY_SHOW_FPS_OVERLAY)
                .and_then(|aliases| {
                    aliases
                        .iter()
                        .filter(|a| a.as_str() != KEY_ENGINE_SHOW_FPS_OVERLAY)
                        .find_map(|a| self.persistent.data.get(a))
                })
        });
        if let Some(v) = explicit_fps {
            s.show_fps_overlay = v.is_truthy();
        } else if self
            .persistent
            .data
            .get(KEY_ENGINE_SHOW_FPS_OVERLAY)
            .is_some_and(Value::is_truthy)
            || self.ui.settings.show_fps
        {
            s.show_fps_overlay = true;
            self.persistent
                .data
                .insert(KEY_SHOW_FPS_OVERLAY.into(), Value::Bool(true));
            self.persistent
                .data
                .insert(KEY_ENGINE_SHOW_FPS_OVERLAY.into(), Value::Bool(false));
        }

        if let Some(v) = self.get_persistent_with_aliases(KEY_DEVELOPER_FILE_LOGGING) {
            s.windows_file_log = v.is_truthy();
        } else {
            s.windows_file_log = self.ui.settings.file_logging;
        }

        if let Some(v) = self
            .get_persistent_with_aliases(KEY_FRAME_RATE_LIMIT)
            .and_then(Value::as_i64)
        {
            s.frame_rate_limit = match v {
                60 => 60,
                30 => 30,
                20 => 20,
                10 => 10,
                _ => 0,
            };
        }

        let max_stage = self
            .configured_easter_egg_alias_count()
            .saturating_sub(1)
            .max(2) as i64;
        if let Some(v) = self
            .get_persistent_with_aliases(KEY_EASTER_EGG_STAGE)
            .and_then(Value::as_i64)
        {
            s.developer_alias_stage = v.clamp(0, max_stage) as u8;
        } else if self
            .get_persistent_with_aliases(KEY_EASTER_EGG_LEGACY_BOOL)
            .is_some_and(Value::is_truthy)
        {
            s.developer_alias_stage = 1;
        }

        s
    }

    /// 将扩展设置同步到内存中的 `self.persistent.data`（纯内存更新，不触发磁盘 I/O）。
    pub(crate) fn sync_extended_settings_to_persistent_data(&mut self) {
        let Some(s) = self.ui.extended.as_ref().map(|m| m.settings.clone()) else {
            return;
        };
        self.persistent.data.insert(
            KEY_TRANSITION_SPEED.into(),
            Value::Str(s.transition_speed.clone()),
        );
        self.persistent
            .data
            .insert(KEY_CRT_STATIC_LEVEL.into(), Value::Int(s.crt_level as i64));
        self.persistent.data.insert(
            KEY_CRT_ANIMATED_LEVEL.into(),
            Value::Int(s.crt_animated_level as i64),
        );
        self.persistent.data.insert(
            KEY_MENU_DISPLAY_MODE.into(),
            Value::Str(s.menu_display_mode.clone()),
        );
        self.persistent.data.insert(
            KEY_WINDOW_RESIZE_MODE.into(),
            Value::Str(s.window_resize_mode.clone()),
        );
        self.persistent
            .data
            .insert(KEY_SHOW_FPS_OVERLAY.into(), Value::Bool(s.show_fps_overlay));
        self.persistent
            .data
            .insert(KEY_ENGINE_SHOW_FPS_OVERLAY.into(), Value::Bool(false));
        self.persistent.data.insert(
            KEY_DEVELOPER_FILE_LOGGING.into(),
            Value::Bool(s.windows_file_log),
        );
        self.persistent.data.insert(
            KEY_FRAME_RATE_LIMIT.into(),
            Value::Int(s.frame_rate_limit as i64),
        );
        self.persistent.data.insert(
            KEY_EASTER_EGG_STAGE.into(),
            Value::Int(s.developer_alias_stage as i64),
        );
    }

    pub(crate) fn persist_extended_settings(&mut self) {
        if self.ui.extended.is_none() {
            return;
        }
        self.persist_settings();
    }

    /// 新游戏或返回标题时清空扩展局内瞬态（保留持久化设置与页签）。
    pub(crate) fn reset_extended_in_game_state(&mut self) {
        self.extended_rt.waiting_fullscreen_text = false;
        self.extended_rt.fullscreen_text_sfx_timer = 0.0;
        self.extended_rt.cinematic_auto_timer = 0.0;
        self.vars.remove(VAR_EXT_REMAINING_DAYS);
        self.vars.remove(VAR_EXT_PROGRESS_PERCENT);
        self.vars.remove(VAR_EXT_STATUS_TEXT_OVERRIDE);
        self.vars.remove(VAR_EXT_LOCATION_KEY);
        self.vars.remove(VAR_EXT_ACTIVE_CANVAS);
        let default_avatar = self
            .project_config
            .dialogue_ext
            .narrator_avatar
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(ext) = self.ui.extended.as_mut() {
            ext.remaining_days = None;
            ext.progress_percent = None;
            ext.status_text_override = None;
            ext.location_key = None;
            ext.location_display_text = None;
            ext.fullscreen_text = None;
            ext.popup = None;
            ext.active_canvas = None;
            ext.affection_debug.clear();
            ext.active_heroine_portrait = None;
            ext.active_portrait_crop = None;
            ext.active_namebox = None;
            ext.active_namebox_color = None;
            ext.active_player_avatar = default_avatar;
            ext.is_protagonist_speaking = false;
            ext.midline_switch_trigger_chars.clear();
            ext.playback_controls_locked = false;
            ext.stage_viewport_active = Some(false);
            ext.has_active_cg = false;
        }
        self.sync_extended_ui_state();
    }

    pub(crate) fn ensure_extended_ui_state(&mut self) {
        if self.ui.extended.is_none() {
            self.ui.extended = Some(ExtendedUiState::default());
        }
    }

    /// 将当前 `vars` / `scene` / `dialogue` / `settings` 的真值同步至 `ui.extended`。
    pub(crate) fn sync_extended_ui_state(&mut self) {
        if !self.uses_extended_runtime() && self.ui.extended.is_none() {
            return;
        }
        self.ensure_extended_ui_state();

        let lang = self.ui.settings.script_language.clone();
        let default_lang = self.ui.settings.default_script_language.clone();

        // 1. 剩余天数 & 进度 & 右上状态文本
        let remaining_days = self
            .vars
            .get(VAR_EXT_REMAINING_DAYS)
            .and_then(Value::as_i64)
            .map(|n| n as i32);
        let progress_percent = self
            .vars
            .get(VAR_EXT_PROGRESS_PERCENT)
            .and_then(Value::as_i64)
            .map(|n| n as i32);
        let status_override = self.vars.get(VAR_EXT_STATUS_TEXT_OVERRIDE).and_then(|v| {
            match v {
                Value::Str(s) if !s.trim().is_empty() => Some(s.clone()),
                _ => None,
            }
        });
        let status_display = format_top_right_status(
            &self.project_config.hud,
            remaining_days,
            progress_percent,
            status_override.as_deref(),
            &lang,
            &default_lang,
        );

        // 2. 地点推导与真实画中画舞台判定解耦：
        // - `vars[VAR_EXT_LOCATION_KEY]` 始终追踪逻辑场景最近一次普通背景地点，供存档与回归普通场景复用；
        // - `stage_viewport_active` / `has_active_cg` 严格依据当前视觉帧真实场景内容判定（纯色背景或 CG 一律为 false）；
        // - 转场前半段（`render_old_scene_only`）依据旧场景快照推导视觉布局与地点文本，避免切换瞬间闪跳。
        let (_, cur_has_cg, scene_bg) = self.scene.current_sks_scene_info();
        if !cur_has_cg {
            if let Some(loc_key) = resolve_location_key_from_bg(scene_bg.as_deref()) {
                self.vars
                    .insert(VAR_EXT_LOCATION_KEY.into(), Value::Str(loc_key));
            }
        }
        let stored_location_key = self.vars.get(VAR_EXT_LOCATION_KEY).and_then(|v| match v {
            Value::Str(s) if !s.trim().is_empty() => Some(s.clone()),
            _ => None,
        });
        let render_old_only = self.scene.transition_effects().render_old_scene_only;
        let visual_layers = self.scene.visual_master_layers();
        let has_active_cg = visual_layers.is_some_and(layers_have_cg);
        let stage_viewport_active = Some(visual_layers.is_some_and(layers_have_pip_stage_background));
        let location_key = if render_old_only {
            visual_layers
                .and_then(|objs| resolve_location_key_from_bg(inspect_sks_layers_info(objs).2.as_deref()))
                .or(stored_location_key)
        } else {
            stored_location_key
        };
        let location_display = location_key.as_deref().and_then(|k| {
            resolve_location_display_name(&self.project_config.hud, k, &lang)
                .or_else(|| Some(k.to_string()))
        });

        // 3. Canvas 同步（循环、默认时长由 `script_extensions.canvases` 驱动；含读档/回滚恢复兜底）
        if let Some(c) = self.scene.active_canvas.as_ref() {
            if !c.wait {
                self.vars
                    .insert(VAR_EXT_ACTIVE_CANVAS.into(), Value::Str(c.id.clone()));
            }
            if c.revision != self.extended_rt.last_canvas_revision {
                self.extended_rt.last_canvas_revision = c.revision;
                self.extended_rt.last_canvas_started_at = self.extended_rt.clock_secs;
            }
        } else {
            self.vars.remove(VAR_EXT_ACTIVE_CANVAS);
        }
        let active_canvas = self.scene.active_canvas.as_ref().map(|c| {
            let preset = self.lookup_canvas_preset(&c.id);
            let looping = preset.is_some_and(|p| p.looping);
            let eff_duration = if c.duration > 0.0 {
                c.duration
            } else if let Some(p) = preset.filter(|p| p.duration_secs > 0.0) {
                p.duration_secs
            } else if looping {
                4.0
            } else {
                0.0
            };
            let progress = if eff_duration > 0.0 {
                if looping {
                    (c.elapsed / eff_duration).fract()
                } else {
                    (c.elapsed / eff_duration).clamp(0.0, 1.0)
                }
            } else {
                0.0
            };
            ScriptCanvasState {
                id: c.id.clone(),
                started_at_secs: self.extended_rt.last_canvas_started_at,
                elapsed: c.elapsed,
                duration: eff_duration,
                blocking: c.wait,
                looping,
                progress,
                revision: c.revision,
            }
        });

        // 4. 好感度/数值统计快照
        let affection_debug = self.collect_extended_affection_debug();

        // 5. 说话人头像 / 裁剪框 / 姓名框 / 文字色 / 主角状态 / 行中切表情触发字符
        let speaker_id = self.ui.dialogue.speaker_id.clone();
        let speaker_name = self.ui.dialogue.speaker.clone();
        let protagonist_expr = self.ui.dialogue.protagonist_expression.clone();
        let dlg_cfg = &self.project_config.dialogue_ext;
        let (active_heroine_portrait, active_portrait_crop) =
            resolve_speaker_portrait(dlg_cfg, &speaker_id, &speaker_name);
        let (active_namebox, active_namebox_color) =
            resolve_speaker_namebox(dlg_cfg, &speaker_id, &speaker_name);
        let active_player_avatar = resolve_player_avatar_asset(
            dlg_cfg,
            &speaker_id,
            &speaker_name,
            protagonist_expr.as_deref(),
        );
        let is_protag = is_protagonist_speaking(dlg_cfg, &speaker_id, &speaker_name);
        let midline_triggers = find_active_midline_switch(dlg_cfg, &self.ui.dialogue.dialogue_tags)
            .map(|sw| sw.trigger_chars.clone())
            .unwrap_or_default();

        let hud_cfg = self.project_config.hud.clone();
        if let Some(ext) = self.ui.extended.as_mut() {
            ext.remaining_days = remaining_days;
            ext.progress_percent = progress_percent;
            ext.status_text_override = status_override;
            ext.status_display_text = status_display;
            ext.location_key = location_key;
            ext.location_display_text = location_display;
            ext.active_canvas = active_canvas;
            ext.affection_debug = affection_debug;
            ext.active_heroine_portrait = active_heroine_portrait;
            ext.active_portrait_crop = active_portrait_crop;
            ext.active_namebox = active_namebox;
            ext.active_namebox_color = active_namebox_color;
            ext.active_player_avatar = active_player_avatar;
            ext.is_protagonist_speaking = is_protag;
            ext.midline_switch_trigger_chars = midline_triggers;
            ext.stage_viewport_active = stage_viewport_active;
            ext.has_active_cg = has_active_cg;

            // 语言切换时刷新当前全屏文本与弹窗文案
            if let Some(ft) = ext.fullscreen_text.as_mut() {
                let localized = resolve_localized_text(&ft.raw_text, &lang, &default_lang);
                if ft.text != localized {
                    ft.text = localized;
                    let total = ft.text.chars().count();
                    if !ft.typewriter || ft.visible_chars > total {
                        ft.visible_chars = total;
                    }
                }
            }
            if let Some(popup) = ext.popup.as_mut() {
                match popup {
                    SpecialPopupState::Countdown {
                        days,
                        progress,
                        label,
                        ..
                    } => {
                        *label = format_countdown_popup_label(&hud_cfg, *days, *progress, &lang);
                    }
                    SpecialPopupState::DeadEnd {
                        raw_caption,
                        title,
                        subtitle,
                        body,
                        ..
                    } => {
                        if let Some((t, sub, b)) =
                            parse_dead_end_localized(raw_caption, &lang, &default_lang)
                        {
                            *title = t;
                            *subtitle = sub;
                            *body = b;
                        }
                    }
                }
            }
        }
    }

    /// 读档或回滚后，从 `vars` 兜底恢复常驻 Canvas 并刷新 `ui.extended`。
    pub(crate) fn restore_extended_state_after_load_or_rollback(&mut self) {
        if !self.uses_extended_runtime() && self.ui.extended.is_none() {
            return;
        }
        self.extended_rt.waiting_fullscreen_text = false;
        self.extended_rt.fullscreen_text_sfx_timer = 0.0;
        self.extended_rt.cinematic_auto_timer = 0.0;
        if let Some(ext) = self.ui.extended.as_mut() {
            ext.popup = None;
            ext.fullscreen_text = None;
        }
        if self.scene.active_canvas.is_none() {
            if let Some(Value::Str(cid)) = self.vars.get(VAR_EXT_ACTIVE_CANVAS).cloned() {
                let trimmed = cid.trim();
                if !trimmed.is_empty() {
                    self.scene.apply_sks_canvas(Some(trimmed));
                }
            }
        }
        self.sync_script_canvas_view();
        self.sync_extended_ui_state();
    }

    fn collect_extended_affection_debug(&self) -> BTreeMap<String, StatAffectionState> {
        let stat_prefix = self.stat_var_prefix();
        let key_head = format!("{stat_prefix}_");
        let mut ids: HashSet<String> = HashSet::new();
        for key in self.vars.keys() {
            if let Some(rest) = key.strip_prefix(&key_head) {
                for suffix in [
                    "_affection_score",
                    "_affection_rounds",
                    "_affection_failed",
                    "_affection_passed",
                ] {
                    if let Some(id) = rest.strip_suffix(suffix) {
                        if !id.is_empty() {
                            ids.insert(id.to_string());
                        }
                    }
                }
            }
        }
        let mut map = BTreeMap::new();
        for id in ids {
            let prefix = format!("{stat_prefix}_{id}_affection");
            let score = self
                .vars
                .get(&format!("{prefix}_score"))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
            let rounds = self
                .vars
                .get(&format!("{prefix}_rounds"))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
            let failed = self
                .vars
                .get(&format!("{prefix}_failed"))
                .is_some_and(Value::is_truthy);
            let passed = self
                .vars
                .get(&format!("{prefix}_passed"))
                .is_some_and(Value::is_truthy);
            map.insert(
                id,
                StatAffectionState {
                    score,
                    rounds,
                    failed,
                    passed,
                },
            );
        }
        map
    }

    // ==================== 通用扩展 Script API 分发（支持命名空间别名） ====================

    /// 尝试执行扩展 Script API（先经 `api_namespace_aliases` 重写为通用命名空间）。
    /// 返回 `Some(should_wait)` 表示已命中并处理；`None` 表示交由其他通用逻辑处理。
    pub(crate) fn try_exec_extended_api_call(
        &mut self,
        name: &str,
        params: &[(String, String)],
    ) -> Option<bool> {
        let canonical = resolve_script_api_name(&self.project_config.script_extensions, name);
        match canonical.as_str() {
            // 1 & 2. fullscreen_text & clear
            "stage.fullscreen_text.clear"
            | "stage.fullscreen_text_clear"
            | "stage.clear_fullscreen_text" => {
                self.clear_extended_fullscreen_text();
                Some(false)
            }
            "stage.fullscreen_text" | "stage.fullscreen-text" | "stage.fullscreentext" => {
                Some(self.exec_extended_fullscreen_text(params))
            }

            // 3. status / scene_status & clear
            "stage.status.clear"
            | "stage.clear_status"
            | "stage.scene_status.clear"
            | "stage.scene.status.clear"
            | "stage.clear_scene_status" => {
                self.clear_extended_scene_status();
                Some(false)
            }
            "stage.status" | "stage.scene_status" | "stage.scene.status" | "stage.scenestatus" => {
                self.exec_extended_scene_status(params);
                Some(false)
            }

            // 4, 5, 6. affection / stat .{reset, add, evaluate}
            "stage.affection.reset" | "stat.reset" => {
                self.exec_extended_affection("reset", params);
                Some(false)
            }
            "stage.affection.add" | "stat.add" => {
                self.exec_extended_affection("add", params);
                Some(false)
            }
            "stage.affection.evaluate" | "stat.evaluate" => {
                self.exec_extended_affection("evaluate", params);
                Some(false)
            }

            // 7 & 8. mask & mask.clear
            "stage.mask.clear" | "stage.character.mask.clear" | "stage.char.mask.clear" => {
                self.exec_extended_mask(params, true);
                Some(false)
            }
            "stage.mask" | "stage.character.mask" | "stage.char.mask" | "stage.charmask" => {
                self.exec_extended_mask(params, false);
                Some(false)
            }
            "mask" if self.uses_extended_runtime() => {
                self.exec_extended_mask(params, false);
                Some(false)
            }

            // 9 & 10. fx & fx.clear
            "stage.fx.clear"
            | "stage.filter.clear"
            | "stage.clear_fx"
            | "stage.scene_fx.clear"
            | "stage.scene.filter.clear" => {
                self.scene.scene_filter = None;
                Some(false)
            }
            "stage.fx" | "stage.filter" | "stage.scene_fx" | "stage.scene.filter" => {
                self.exec_extended_fx(params);
                Some(false)
            }

            // 11 & 12. canvas.play & canvas.clear（读取 `script_extensions.canvases` 预设参数）
            other if other == "canvas.play" || other.ends_with(".canvas.play") => {
                Some(self.exec_extended_canvas_play(params))
            }
            other
                if other == "canvas.clear"
                    || other == "canvas.stop"
                    || other == "canvas.hide"
                    || other.ends_with(".canvas.clear")
                    || other.ends_with(".canvas.stop") =>
            {
                let prev_id = self
                    .scene
                    .active_canvas
                    .as_ref()
                    .map(|c| c.id.clone())
                    .or_else(|| self.ui.script_canvas.as_ref().map(|c| c.id.clone()));
                self.scene.clear_script_canvas();
                self.clear_script_canvas_custom_params(prev_id.as_deref());
                self.waiting_canvas = false;
                self.sync_script_canvas_view();
                Some(false)
            }

            // 13. 剧本打开 UI 浮层屏（如结局收口菜单打开读档/流程图，关闭后自动续行）
            "ui.open_load" | "ui.load" => {
                if self.is_fast_traversing() || self.after_rollback {
                    return Some(false);
                }
                self.dispatch(crate::UiCommand::OpenScreen(ActiveScreen::Load), None);
                self.waiting_overlay_close = true;
                Some(true)
            }
            "ui.open_flowchart" | "ui.flowchart" => {
                if self.is_fast_traversing() || self.after_rollback {
                    return Some(false);
                }
                self.dispatch(crate::UiCommand::OpenScreen(ActiveScreen::Flowchart), None);
                self.waiting_overlay_close = true;
                Some(true)
            }
            "ui.open_screen" => {
                if self.is_fast_traversing() || self.after_rollback {
                    return Some(false);
                }
                let raw = params
                    .iter()
                    .find(|(k, _)| matches!(k.to_ascii_lowercase().as_str(), "screen" | "id" | "name"))
                    .map(|(_, v)| v.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                let target = match raw.as_str() {
                    "load" => Some(ActiveScreen::Load),
                    "save" => Some(ActiveScreen::Save),
                    "flowchart" => Some(ActiveScreen::Flowchart),
                    "settings" => Some(ActiveScreen::Settings),
                    "history" => Some(ActiveScreen::History),
                    "gallery" => Some(ActiveScreen::Gallery),
                    _ => None,
                };
                if let Some(screen) = target {
                    self.dispatch(crate::UiCommand::OpenScreen(screen), None);
                    self.waiting_overlay_close = true;
                    Some(true)
                } else {
                    Some(false)
                }
            }

            _ => None,
        }
    }

    pub(crate) fn clear_script_canvas_custom_params(&mut self, canvas_id: Option<&str>) {
        if let Some(id) = canvas_id.map(str::trim).filter(|s| !s.is_empty()) {
            let prefix = format!("canvas.{id}.");
            self.ui.custom.retain(|k, _| !k.starts_with(&prefix));
        } else {
            self.ui.custom.retain(|k, _| !k.starts_with("canvas."));
        }
    }

    pub(crate) fn exec_extended_canvas_play(&mut self, params: &[(String, String)]) -> bool {
        let parse_bool = |v: &str| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "on"
            )
        };
        let is_control_key = |k_lower: &str| {
            matches!(
                k_lower,
                "id" | "canvas"
                    | "name"
                    | "duration"
                    | "seconds"
                    | "time"
                    | "wait"
                    | "blocking"
                    | "clear"
                    | "clear_on_end"
                    | "auto_clear"
                    | "keep"
                    | "loop"
                    | "looping"
            )
        };
        let mut positional_id = false;
        let id = params
            .iter()
            .find(|(k, _)| matches!(k.to_ascii_lowercase().as_str(), "id" | "canvas" | "name"))
            .map(|(_, v)| v.clone())
            .or_else(|| {
                params
                    .iter()
                    .find(|(k, v)| v == "true" && !is_control_key(&k.to_ascii_lowercase()))
                    .map(|(k, _)| {
                        positional_id = true;
                        k.clone()
                    })
            })
            .unwrap_or_default();

        if id.trim().is_empty() {
            return false;
        }

        let preset = self.lookup_canvas_preset(&id).cloned();
        let is_looping = preset.as_ref().is_some_and(|p| p.looping);

        let explicit_duration = params
            .iter()
            .find(|(k, _)| {
                matches!(
                    k.to_ascii_lowercase().as_str(),
                    "duration" | "time" | "seconds"
                )
            })
            .and_then(|(_, v)| v.trim().parse::<f32>().ok())
            .filter(|d| d.is_finite() && *d >= 0.0);

        let wait = params
            .iter()
            .find(|(k, _)| matches!(k.to_ascii_lowercase().as_str(), "wait" | "blocking"))
            .map(|(_, v)| parse_bool(v))
            .unwrap_or_else(|| preset.as_ref().is_some_and(|p| p.blocking));

        let explicit_clear = params
            .iter()
            .find(|(k, _)| {
                matches!(
                    k.to_ascii_lowercase().as_str(),
                    "clear" | "clear_on_end" | "auto_clear"
                )
            })
            .map(|(_, v)| parse_bool(v))
            .or_else(|| {
                params
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("keep"))
                    .map(|(_, v)| !parse_bool(v))
            });

        // 循环非阻塞画布在 SceneState 中保持 duration=0 以免被截断，其周期由 ExtendedUiState 读取 preset.duration_secs
        let duration = if is_looping && !wait && explicit_clear != Some(true) {
            0.0
        } else {
            explicit_duration
                .or_else(|| preset.as_ref().map(|p| p.duration_secs).filter(|&d| d > 0.0))
                .unwrap_or(0.0)
                .max(0.0)
        };

        let clear_on_end = explicit_clear.unwrap_or(duration > 0.0 && !is_looping);

        // 先清理同画布旧前缀残留键，再透传本次自定义参数到 `self.ui.custom["canvas.<id>.<key>"]`
        self.clear_script_canvas_custom_params(Some(&id));
        for (k, v) in params {
            let k_lower = k.trim().to_ascii_lowercase();
            if k_lower.is_empty() || is_control_key(&k_lower) {
                continue;
            }
            if positional_id && k == &id && v == "true" {
                continue;
            }
            self.ui
                .custom
                .insert(format!("canvas.{id}.{k_lower}"), v.clone());
        }

        if self.is_fast_traversing() && wait {
            if clear_on_end {
                self.scene.clear_script_canvas();
                self.clear_script_canvas_custom_params(Some(&id));
            } else {
                self.scene.start_script_canvas(&id, duration, false, false);
                self.scene.finish_script_canvas();
            }
            self.waiting_canvas = false;
            self.sync_script_canvas_view();
            return false;
        }
        let should_wait = wait && duration > 0.0;
        self.scene
            .start_script_canvas(&id, duration, should_wait, clear_on_end);
        self.sync_script_canvas_view();
        if should_wait {
            self.ui.dialogue.visible = false;
            self.waiting_canvas = true;
            return true;
        }
        false
    }

    fn clear_extended_fullscreen_text(&mut self) {
        self.extended_rt.fullscreen_text_revision =
            self.extended_rt.fullscreen_text_revision.saturating_add(1);
        self.extended_rt.waiting_fullscreen_text = false;
        self.extended_rt.fullscreen_text_sfx_timer = 0.0;
        if let Some(ext) = self.ui.extended.as_mut() {
            ext.fullscreen_text = None;
        }
    }

    fn exec_extended_fullscreen_text(&mut self, params: &[(String, String)]) -> bool {
        self.ensure_extended_ui_state();
        self.extended_rt.fullscreen_text_revision =
            self.extended_rt.fullscreen_text_revision.saturating_add(1);
        let rev = self.extended_rt.fullscreen_text_revision;
        let lang = self.ui.settings.script_language.clone();
        let default_lang = self.ui.settings.default_script_language.clone();
        let parsed =
            parse_fullscreen_text_params(params, rev, &lang, &default_lang, self.assets.as_ref());

        let Some(state) = parsed else {
            self.clear_extended_fullscreen_text();
            return false;
        };

        // 触发全屏文本时清空当前对白与说话人展示
        self.ui.dialogue.visible = false;
        self.ui.dialogue.speaker.clear();
        self.ui.dialogue.speaker_id.clear();
        self.ui.dialogue.text.clear();
        self.ui.dialogue.full_text.clear();
        self.ui.dialogue.rich_text.clear();
        self.ui.dialogue.typewriter_done = true;

        if !self.seeking_next_choice {
            if let Some(ref sfx_path) = state.sfx {
                let fade = if state.loop_sfx { 0.16 } else { 0.0 };
                let _ = self.audio.play_from_store(
                    self.assets.as_ref(),
                    AudioChannel::Sound,
                    sfx_path,
                    state.loop_sfx,
                    fade,
                    0.0,
                    1.0,
                );
                if state.loop_sfx {
                    self.record_active_looping_sound(sfx_path);
                }
            }
        }

        let should_wait = state.wait;
        let gap_bg = state.gap_bg.clone();

        if self.is_fast_traversing() && should_wait {
            self.extended_rt.waiting_fullscreen_text = false;
            self.extended_rt.fullscreen_text_sfx_timer = 0.0;
            if let Some(ext) = self.ui.extended.as_mut() {
                if let Some(gbg) = gap_bg {
                    self.extended_rt.fullscreen_text_revision =
                        self.extended_rt.fullscreen_text_revision.saturating_add(1);
                    ext.fullscreen_text = Some(
                        state.into_gap_backdrop(gbg, self.extended_rt.fullscreen_text_revision),
                    );
                } else {
                    ext.fullscreen_text = None;
                }
            }
            return false;
        }

        self.extended_rt.fullscreen_text_sfx_timer = 0.0;
        if let Some(ext) = self.ui.extended.as_mut() {
            ext.fullscreen_text = Some(state);
        }
        if should_wait {
            self.extended_rt.waiting_fullscreen_text = true;
            true
        } else {
            self.extended_rt.waiting_fullscreen_text = false;
            false
        }
    }

    /// 在 `GameVm::tick(dt)` 中驱动全屏演出文本时间轴、打字机音效与自动完成。
    /// 返回 `true` 表示当前处于阻塞态并已拦截本帧脚本推进。
    pub(crate) fn tick_extended_fullscreen_text(&mut self, dt: f32) -> bool {
        if !self.uses_extended_runtime() && self.ui.extended.is_none() {
            return false;
        }
        let has_ft = self
            .ui
            .extended
            .as_ref()
            .and_then(|m| m.fullscreen_text.as_ref())
            .is_some();
        if !has_ft {
            if self.extended_rt.waiting_fullscreen_text {
                self.extended_rt.waiting_fullscreen_text = false;
                self.step_until_wait();
                return true;
            }
            return false;
        }

        if self.extended_rt.waiting_fullscreen_text && self.is_skipping() {
            self.complete_extended_fullscreen_text_wait();
            return true;
        }

        let mut tw_sfx_to_play: Option<String> = None;
        let mut wait_finished = false;

        if let Some(ft) = self
            .ui
            .extended
            .as_mut()
            .and_then(|m| m.fullscreen_text.as_mut())
        {
            ft.elapsed += dt;
            let total_chars = ft.text.chars().count();
            if ft.typewriter && total_chars > 0 && ft.visible_chars < total_chars {
                let tw_dur = ft.typewriter_total_secs();
                let next_vis = if tw_dur > 0.0 {
                    (((ft.elapsed / tw_dur).clamp(0.0, 1.0)) * total_chars as f32).floor() as usize
                } else {
                    total_chars
                };
                if next_vis > ft.visible_chars {
                    ft.visible_chars = next_vis.min(total_chars);
                    if let Some(ref sfx) = ft.typewriter_sfx {
                        self.extended_rt.fullscreen_text_sfx_timer += dt;
                        if self.extended_rt.fullscreen_text_sfx_timer >= ft.typewriter_sfx_interval
                            || ft.visible_chars == 1
                        {
                            self.extended_rt.fullscreen_text_sfx_timer = 0.0;
                            tw_sfx_to_play = Some(sfx.clone());
                        }
                    }
                }
            } else if ft.typewriter && ft.visible_chars < total_chars {
                ft.visible_chars = total_chars;
            }

            if self.extended_rt.waiting_fullscreen_text {
                let total_wait = ft.total_wait_secs();
                if total_wait > 0.0 && ft.elapsed >= total_wait {
                    wait_finished = true;
                }
            }
        }

        if let Some(sfx) = tw_sfx_to_play {
            let _ = self.audio.play_from_store(
                self.assets.as_ref(),
                AudioChannel::Sound,
                &sfx,
                false,
                0.0,
                0.0,
                1.0,
            );
        }

        if wait_finished {
            self.complete_extended_fullscreen_text_wait();
            return true;
        }

        self.extended_rt.waiting_fullscreen_text
    }

    pub(crate) fn complete_extended_fullscreen_text_wait(&mut self) {
        self.extended_rt.waiting_fullscreen_text = false;
        self.extended_rt.fullscreen_text_sfx_timer = 0.0;
        if let Some(ext) = self.ui.extended.as_mut() {
            if let Some(ft) = ext.fullscreen_text.take() {
                if let Some(gap_bg) = ft.gap_bg.clone() {
                    self.extended_rt.fullscreen_text_revision =
                        self.extended_rt.fullscreen_text_revision.saturating_add(1);
                    ext.fullscreen_text = Some(
                        ft.into_gap_backdrop(gap_bg, self.extended_rt.fullscreen_text_revision),
                    );
                }
            }
        }
        self.step_until_wait();
    }

    fn clear_extended_scene_status(&mut self) {
        self.vars.remove(VAR_EXT_REMAINING_DAYS);
        self.vars.remove(VAR_EXT_PROGRESS_PERCENT);
        self.vars.remove(VAR_EXT_STATUS_TEXT_OVERRIDE);
        self.sync_extended_ui_state();
    }

    fn exec_extended_scene_status(&mut self, params: &[(String, String)]) {
        self.ensure_extended_ui_state();
        if find_param(params, &["clear", "off", "disable"]).and_then(parse_bool_loose) == Some(true)
        {
            self.clear_extended_scene_status();
            return;
        }
        if let Some(text) = find_param(params, &["text", "status"]) {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                self.vars.remove(VAR_EXT_STATUS_TEXT_OVERRIDE);
            } else {
                self.vars.insert(
                    VAR_EXT_STATUS_TEXT_OVERRIDE.into(),
                    Value::Str(trimmed.to_string()),
                );
                if let Some((d, p)) = extract_days_and_progress(trimmed) {
                    self.vars
                        .insert(VAR_EXT_REMAINING_DAYS.into(), Value::Int(d as i64));
                    self.vars
                        .insert(VAR_EXT_PROGRESS_PERCENT.into(), Value::Int(p as i64));
                }
            }
        }
        let mut updated_numeric = false;
        if let Some(d_str) = find_param(params, &["days", "day"]) {
            if let Ok(d) = d_str.trim().parse::<f64>() {
                let days = (d.round() as i32).clamp(0, 999);
                self.vars
                    .insert(VAR_EXT_REMAINING_DAYS.into(), Value::Int(days as i64));
                updated_numeric = true;
            }
        }
        if let Some(p_str) = find_param(params, &["progress", "percent"]) {
            if let Ok(p) = p_str.trim().parse::<f64>() {
                let progress = (p.round() as i32).clamp(0, 999);
                self.vars
                    .insert(VAR_EXT_PROGRESS_PERCENT.into(), Value::Int(progress as i64));
                updated_numeric = true;
            }
        }
        if updated_numeric && find_param(params, &["text", "status"]).is_none() {
            self.vars.remove(VAR_EXT_STATUS_TEXT_OVERRIDE);
        }
        self.sync_extended_ui_state();
    }

    fn exec_extended_affection(&mut self, action: &str, params: &[(String, String)]) {
        let Some(raw_id) = find_param(params, &["id"]) else {
            return;
        };
        let id = raw_id.trim().to_ascii_lowercase();
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return;
        }
        let stat_prefix = self.stat_var_prefix().to_string();
        let prefix = format!("{stat_prefix}_{id}_affection");
        let k_score = format!("{prefix}_score");
        let k_rounds = format!("{prefix}_rounds");
        let k_failed = format!("{prefix}_failed");
        let k_passed = format!("{prefix}_passed");

        match action {
            "reset" => {
                self.vars.insert(k_score, Value::Int(0));
                self.vars.insert(k_rounds, Value::Int(0));
                self.vars.insert(k_failed, Value::Bool(false));
                self.vars.insert(k_passed, Value::Bool(false));
            }
            "add" => {
                let cur_score = self.vars.get(&k_score).and_then(Value::as_i64).unwrap_or(0);
                let cur_rounds = self
                    .vars
                    .get(&k_rounds)
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let delta = find_param(params, &["delta"])
                    .and_then(|s| s.trim().parse::<i64>().ok())
                    .unwrap_or(0);
                self.vars.insert(k_score, Value::Int(cur_score + delta));
                self.vars.insert(k_rounds, Value::Int(cur_rounds + 1));
            }
            "evaluate" => {
                let score = self.vars.get(&k_score).and_then(Value::as_i64).unwrap_or(0);
                let rounds = self
                    .vars
                    .get(&k_rounds)
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let minimum = find_param(params, &["min"])
                    .and_then(|s| s.trim().parse::<i64>().ok())
                    .unwrap_or(0);
                let target = find_param(params, &["target"])
                    .and_then(|s| s.trim().parse::<i64>().ok())
                    .unwrap_or(5);
                let max_rounds = find_param(params, &["rounds"])
                    .and_then(|s| s.trim().parse::<i64>().ok())
                    .unwrap_or(3);
                let mode = find_param(params, &["mode"])
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();

                let is_finished = rounds >= max_rounds;
                let rounds_only = mode == "rounds";
                let failed = !rounds_only && (score < minimum || (is_finished && score < target));
                let passed = if rounds_only {
                    is_finished
                } else {
                    !failed && score >= target
                };
                self.vars.insert(k_failed, Value::Bool(failed));
                self.vars.insert(k_passed, Value::Bool(passed));
            }
            _ => {}
        }
        self.sync_extended_ui_state();
    }

    fn exec_extended_mask(&mut self, params: &[(String, String)], force_clear: bool) {
        let is_clear = force_clear
            || find_param(params, &["clear", "off", "disable"]).and_then(parse_bool_loose)
                == Some(true);
        let Some(target) = find_param(
            params,
            &[
                "target_key",
                "render_key",
                "target",
                "character",
                "speakeralias",
                "speaker_alias",
                "resource_id",
            ],
        ) else {
            return;
        };
        if is_clear {
            self.scene
                .set_sks_silhouette_color(target, None, &self.catalog);
            return;
        }
        let mode = find_param(params, &["mode", "type"])
            .unwrap_or("silhouette")
            .trim()
            .to_ascii_lowercase();
        if mode != "silhouette" {
            return;
        }
        let color = find_param(params, &["color", "fill", "value"])
            .map(|c| parse_extended_color(c, DEFAULT_SILHOUETTE_RGBA))
            .unwrap_or(DEFAULT_SILHOUETTE_RGBA);
        self.scene
            .set_sks_silhouette_color(target, Some(color), &self.catalog);
    }

    fn exec_extended_fx(&mut self, params: &[(String, String)]) {
        if find_param(params, &["clear", "off", "disable"]).and_then(parse_bool_loose) == Some(true)
        {
            self.scene.scene_filter = None;
            return;
        }
        let Some(raw_type) = find_param(params, &["type", "filter", "name"]) else {
            return;
        };
        let kind = match raw_type.trim().to_ascii_lowercase().as_str() {
            "dreamy" => SceneFilterKind::Dreamy,
            "blur" => SceneFilterKind::Blur,
            "nostalgic" => SceneFilterKind::Nostalgic,
            "snowmosaic" | "snow_mosaic" | "snow" => SceneFilterKind::SnowMosaic,
            "none" | "clear" => {
                self.scene.scene_filter = None;
                return;
            }
            _ => return,
        };
        let intensity = find_param(params, &["intensity"])
            .and_then(|s| s.trim().parse::<f32>().ok())
            .unwrap_or(0.5)
            .clamp(0.0, 1.0);
        let animation = match find_param(params, &["animation", "anim"])
            .unwrap_or("none")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "pulse" => FilterAnimKind::Pulse,
            "fade" => FilterAnimKind::Fade,
            "wave" => FilterAnimKind::Wave,
            _ => FilterAnimKind::None,
        };
        let duration = find_param(params, &["duration", "time"])
            .and_then(|s| s.trim().parse::<f32>().ok())
            .unwrap_or(3.0)
            .clamp(0.01, 120.0);
        let color = find_param(params, &["color", "basecolor", "base_color"])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|c| {
                let prefixed =
                    if let Some(h) = c.strip_prefix("0x").or_else(|| c.strip_prefix("0X")) {
                        format!("#{h}")
                    } else if c.starts_with('#') {
                        c.to_string()
                    } else {
                        format!("#{c}")
                    };
                parse_hex_color(&prefixed)
            });

        self.scene.scene_filter = Some(SceneFilterState {
            kind,
            intensity,
            animation,
            duration,
            color,
            elapsed: 0.0,
        });
    }

    // ==================== 特殊菜单弹窗拦截与已访问话题过滤 ====================

    /// 尝试按 `script_extensions.popup_interceptors` 把 `Stmt::Menu` 拦截为倒计时或结局弹窗；命中返回 `true`。
    pub(crate) fn try_intercept_extended_menu(&mut self, items: &[MenuItem]) -> bool {
        let interceptors = &self.project_config.script_extensions.popup_interceptors;
        if interceptors.is_empty() {
            return false;
        }
        let lang = self.ui.settings.script_language.clone();
        let default_lang = self.ui.settings.default_script_language.clone();

        if let Some(dead_end) = detect_dead_end_popup(items, interceptors, &lang, &default_lang) {
            self.stop_auto_mode();
            self.ensure_extended_ui_state();
            self.ui.choices.clear();
            if let Some(ext) = self.ui.extended.as_mut() {
                ext.popup = Some(dead_end);
            }
            self.trigger_extended_popup_sfx();
            self.waiting_click = true;
            return true;
        }

        if let Some(countdown) =
            detect_countdown_popup(items, interceptors, &self.project_config.hud, &lang)
        {
            self.stop_auto_mode();
            self.ensure_extended_ui_state();
            self.ui.choices.clear();
            if let Some(ext) = self.ui.extended.as_mut() {
                ext.popup = Some(countdown);
            }
            self.waiting_click = true;
            return true;
        }

        false
    }

    /// 过滤菜单可见项：先评估常规 `condition`，再按 `script_extensions.visited_choice_filters` 隐藏已完成话题。
    pub(crate) fn filter_visible_menu_items<'a>(
        &self,
        items: &'a [MenuItem],
        ctx: &mut MapEvalContext,
    ) -> Vec<&'a MenuItem> {
        let matched_filter = find_matching_visited_choice_filter(
            items,
            &self.project_config.script_extensions.visited_choice_filters,
        );
        items
            .iter()
            .filter(|it| {
                let cond_ok = it
                    .condition
                    .as_ref()
                    .and_then(|c| eval_expr(c, ctx).ok())
                    .map(|v| v.is_truthy())
                    .unwrap_or(true);
                if !cond_ok {
                    return false;
                }
                if let Some(filter) = matched_filter {
                    if let Some(var_name) = menu_item_target_label(it)
                        .and_then(|t| visited_choice_var_for_label(t, filter))
                    {
                        let completed = self
                            .vars
                            .get(&var_name)
                            .or_else(|| self.persistent.data.get(&var_name))
                            .is_some_and(Value::is_truthy);
                        if completed {
                            return false;
                        }
                    }
                }
                true
            })
            .collect()
    }

    // ==================== 扩展命令处理 ====================

    pub(crate) fn trigger_extended_popup_sfx(&mut self) {
        let raw_sfx = self
            .ui
            .extended
            .as_ref()
            .and_then(|ext| ext.popup.as_ref())
            .and_then(SpecialPopupState::sfx_path)
            .map(str::to_string)
            .or_else(|| {
                self.project_config
                    .script_extensions
                    .popup_interceptors
                    .iter()
                    .filter(|p| p.kind.trim().eq_ignore_ascii_case("dead_end"))
                    .find_map(|p| {
                        p.sfx
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
            });
        let Some(raw) = raw_sfx else {
            return;
        };
        let path = normalize_extended_sound_path(&raw, self.assets.as_ref());
        if path.is_empty() {
            return;
        }
        let _ = self.audio.play_from_store(
            self.assets.as_ref(),
            AudioChannel::Sound,
            &path,
            false,
            0.0,
            0.0,
            1.0,
        );
    }

    pub(crate) fn handle_extended_popup_confirm(&mut self) {
        let popup = self.ui.extended.as_mut().and_then(|ext| ext.popup.take());
        let Some(popup) = popup else {
            return;
        };
        let target_label = popup.target_label().to_string();
        if !self.ui.settings.skip_after_choices {
            self.toggle_skip_mode = false;
            self.sync_skip_mode();
        }
        self.waiting_click = false;
        self.after_rollback = false;
        if let Some(&dest) = self.labels.get(&target_label) {
            self.unlock_flowchart_for_label(&target_label);
            self.pc = dest;
            self.step_until_wait();
        } else {
            self.return_to_main_menu_clean(Some(&format!(
                "目标段落 {target_label} 未找到，已返回主菜单"
            )));
        }
    }

    pub(crate) fn handle_extended_fullscreen_text_advance(&mut self) {
        if !self.uses_extended_runtime() && self.ui.extended.is_none() {
            return;
        }
        if self.extended_rt.waiting_fullscreen_text {
            self.complete_extended_fullscreen_text_wait();
        } else if let Some(ext) = self.ui.extended.as_mut() {
            ext.fullscreen_text = None;
        }
    }

    pub(crate) fn handle_extended_canvas_complete(&mut self) {
        if !self.uses_extended_runtime() && !self.waiting_canvas {
            return;
        }
        if self.waiting_canvas {
            self.scene.finish_script_canvas();
            self.waiting_canvas = false;
            self.sync_script_canvas_view();
            self.step_until_wait();
        }
    }

    pub(crate) fn handle_extended_set_setting(&mut self, key: &str, value: &str) {
        if !self.uses_extended_runtime() {
            return;
        }
        self.ensure_extended_ui_state();
        let resolved_key = self.resolve_persistent_setting_key(key);
        let v = value.trim();
        let alias_count = self.configured_easter_egg_alias_count().max(1);
        let max_stage = alias_count.saturating_sub(1).max(2) as i32;

        let mut need_persist = false;
        let mut need_deferred_persist = false;
        let mut need_scene_sync = false;
        let mut need_dev_log_sync = false;

        if let Some(ext) = self.ui.extended.as_mut() {
            match resolved_key.as_str() {
                "crt_level"
                | "crt_static_level"
                | "saki.crt.static_level"
                | "saki.crt.staticlevel" => {
                    if let Ok(n) = v.parse::<i32>() {
                        ext.settings.crt_level = n.clamp(0, 10) as u8;
                        need_deferred_persist = true;
                    }
                }
                "crt_animated_level"
                | "saki.crt.animated_level"
                | "saki.crt.animatedlevel" => {
                    if let Ok(n) = v.parse::<i32>() {
                        ext.settings.crt_animated_level = n.clamp(0, 10) as u8;
                        need_deferred_persist = true;
                    }
                }
                "transition_speed" | "saki.transition.speed" => {
                    let norm = match v.to_ascii_lowercase().as_str() {
                        "medium" => "medium",
                        "slow" => "slow",
                        _ => "fast",
                    };
                    ext.settings.transition_speed = norm.to_string();
                    need_persist = true;
                    need_scene_sync = true;
                }
                "menu_display_mode"
                | "saki.display.menu_mode"
                | "saki.ui.menudisplaymode" => {
                    let norm = if v.eq_ignore_ascii_case("windowed") {
                        "windowed"
                    } else {
                        "fullscreen"
                    };
                    ext.settings.menu_display_mode = norm.to_string();
                    self.ui.settings.menu_display_mode = norm.to_string();
                    need_persist = true;
                }
                "window_resize_mode"
                | "game_window_resize_mode"
                | "saki.display.window_resize_mode" => {
                    let norm = if v.eq_ignore_ascii_case("free") {
                        "free"
                    } else {
                        "keep_aspect"
                    };
                    ext.settings.window_resize_mode = norm.to_string();
                    need_persist = true;
                }
                "show_fps_overlay" | "saki.display.show_fps_overlay" => {
                    if let Some(b) = parse_bool_loose(v) {
                        ext.settings.show_fps_overlay = b;
                        self.ui.settings.show_fps = b;
                        need_persist = true;
                    }
                }
                "windows_file_log" | "file_logging" | "saki.developer.file_logging" => {
                    if let Some(b) = parse_bool_loose(v) {
                        ext.settings.windows_file_log = b;
                        self.ui.settings.file_logging = b;
                        need_persist = true;
                        need_dev_log_sync = true;
                    }
                }
                "frame_rate_limit"
                | "saki.display.frame_rate_limit"
                | "sakiengine.frameratelimit" => {
                    if let Ok(n) = v.parse::<u32>() {
                        ext.settings.frame_rate_limit = match n {
                            60 => 60,
                            30 => 30,
                            20 => 20,
                            10 => 10,
                            _ => 0,
                        };
                        need_persist = true;
                    }
                }
                "developer_alias_stage"
                | "easter_egg_stage"
                | "saki.about.easter_egg_stage"
                | "saki.about.eastereggstage" => {
                    if let Ok(n) = v.parse::<i32>() {
                        ext.settings.developer_alias_stage = n.clamp(0, max_stage) as u8;
                        need_persist = true;
                    } else if v.eq_ignore_ascii_case("next") {
                        ext.settings.developer_alias_stage =
                            ((ext.settings.developer_alias_stage as usize + 1) % alias_count) as u8;
                        need_persist = true;
                    }
                }
                "aspect_ratio" => {
                    let norm = match v {
                        "16:10" | "16_10" => "16:10",
                        "5:4" | "5_4" => "5:4",
                        _ => "16:9",
                    };
                    self.ui.settings.aspect_ratio = norm.to_string();
                    self.pending_events
                        .push(UiEvent::SetAspectRatio(norm.to_string()));
                    need_persist = true;
                }
                _ => {}
            }
        }

        if need_scene_sync {
            self.apply_project_config_to_scene();
        }
        if need_dev_log_sync {
            self.sync_dev_log_file_path();
        }
        if need_persist {
            self.persist_extended_settings();
        } else if need_deferred_persist {
            self.sync_extended_settings_to_persistent_data();
            self.mark_persistent_dirty();
        }
    }

    pub(crate) fn handle_extended_set_save_tab(&mut self, tab: &str) {
        if !self.project_config.uses_pixel_ui() {
            return;
        }
        let lower = tab.trim().to_ascii_lowercase();
        let norm = match lower.as_str() {
            "a" | "auto" => "auto".to_string(),
            "q" | "quick" => "quick".to_string(),
            other => {
                if let Ok(p) = other.parse::<usize>() {
                    let clamped = p.clamp(1, EXTENDED_MAX_NUMBERED_PAGES);
                    self.ui.save_page = clamped;
                    clamped.to_string()
                } else {
                    return;
                }
            }
        };
        if let Some(ext) = self.ui.extended.as_mut() {
            ext.save_page_tab = norm;
        }
        // 翻页/切页签前先释放上一页缓存的缩略图，内存中仅保留当前可见页
        self.save_slot_cache.clear();
        self.refresh_save_slots_for_current_screen();
    }

    pub(crate) fn handle_extended_toggle_playback_lock(&mut self) {
        if let Some(ext) = self.ui.extended.as_mut() {
            ext.playback_controls_locked = !ext.playback_controls_locked;
        }
    }

    /// 像素界面存档分页刷新：`AUTO`（6 格） / `QUICK`（第 1 格 `quick-1` + 5 空占位） / `1..=9`（每页 6 格）。
    pub(crate) fn refresh_extended_save_slots(&mut self, include_thumbnails: bool) {
        let tab = self
            .ui
            .extended
            .as_ref()
            .map(|m| m.save_page_tab.clone())
            .unwrap_or_else(|| {
                self.ui
                    .save_page
                    .clamp(1, EXTENDED_MAX_NUMBERED_PAGES)
                    .to_string()
            });

        match tab.as_str() {
            "auto" => {
                let mut slots = Vec::with_capacity(EXTENDED_SLOTS_PER_PAGE);
                for idx in 1..=EXTENDED_SLOTS_PER_PAGE {
                    let slot_id = format!("auto-{idx}");
                    slots.push(self.inspect_single_save_slot(&slot_id, 0, idx, include_thumbnails));
                }
                self.ui.save_slots = slots;
            }
            "quick" => {
                let mut slots = Vec::with_capacity(EXTENDED_SLOTS_PER_PAGE);
                slots.push(self.inspect_single_save_slot("quick-1", 0, 1, include_thumbnails));
                for idx in 2..=EXTENDED_SLOTS_PER_PAGE {
                    slots.push(SaveSlotInfo {
                        slot_id: format!("quick-{idx}"),
                        page: 0,
                        index_in_page: idx,
                        exists: false,
                        save_name: "空存档位".into(),
                        excerpt: String::new(),
                        timestamp: String::new(),
                        thumbnail_path: None,
                        thumbnail_png: None,
                        is_legacy: false,
                        is_locked: false,
                    });
                }
                self.ui.save_slots = slots;
            }
            _ => {
                let page = tab
                    .parse::<usize>()
                    .unwrap_or(self.ui.save_page)
                    .clamp(1, EXTENDED_MAX_NUMBERED_PAGES);
                self.ui.save_page = page;
                let mut slots = save::list_page_slots_cached_with_thumbnails(
                    self.save_storage.as_ref(),
                    page,
                    EXTENDED_SLOTS_PER_PAGE,
                    &self.persistent.locked_slots,
                    &mut self.save_slot_cache,
                    include_thumbnails,
                );
                for slot in &mut slots {
                    if slot.exists {
                        slot.save_name = save::wrap_save_name(&slot.save_name);
                    }
                }
                self.ui.save_slots = slots;
            }
        }
    }

    fn inspect_single_save_slot(
        &mut self,
        slot_id: &str,
        page: usize,
        idx: usize,
        include_thumbnails: bool,
    ) -> SaveSlotInfo {
        let is_locked = self.persistent.locked_slots.contains(slot_id);
        let existing: HashSet<String> = self
            .save_storage
            .list_files()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let normal = format!("{slot_id}.save");
        let saki1 = save::saki1_slot_filename_for_page_slot(slot_id);
        let exists =
            existing.contains(&normal) || saki1.as_ref().is_some_and(|f| existing.contains(f));
        if !exists {
            return SaveSlotInfo {
                slot_id: slot_id.to_string(),
                page,
                index_in_page: idx,
                exists: false,
                save_name: "空存档位".into(),
                excerpt: String::new(),
                timestamp: String::new(),
                thumbnail_path: None,
                thumbnail_png: None,
                is_legacy: false,
                is_locked,
            };
        }
        let mut info = SaveSlotInfo {
            slot_id: slot_id.to_string(),
            page,
            index_in_page: idx,
            exists: true,
            save_name: "存档".into(),
            excerpt: String::new(),
            timestamp: String::new(),
            thumbnail_path: None,
            thumbnail_png: None,
            is_legacy: false,
            is_locked,
        };
        let use_ymd_hm = self.project_config.save_timestamp_format.as_deref() == Some("ymd_hm");
        if let Ok(loaded) = save::read_save_slot_with_cg_tags(
            self.save_storage.as_ref(),
            slot_id,
            &self.project_config.legacy_save.legacy_cg_tags,
        ) {
            match loaded {
                save::LoadedSave::Native(snap) => {
                    info.save_name = save::wrap_save_name(&snap.save_name);
                    info.excerpt = snap.excerpt;
                    info.timestamp = snap.timestamp;
                    if include_thumbnails {
                        if let Ok(bytes) = self.save_storage.read_file(&normal) {
                            if let Ok(mut zip) = zip::ZipArchive::new(std::io::Cursor::new(&bytes))
                            {
                                if let Ok(mut shot_f) = zip.by_name("screenshot.png") {
                                    let mut png = Vec::new();
                                    use std::io::Read as _;
                                    if shot_f.read_to_end(&mut png).is_ok() && !png.is_empty() {
                                        let hash = save::fnv1a_64(&png);
                                        info.thumbnail_path = Some(format!(
                                            "save_thumb://{slot_id}#{hash:016x}"
                                        ));
                                        info.thumbnail_png = Some(png);
                                    }
                                }
                            }
                        }
                    }
                }
                save::LoadedSave::LegacySaki1(s1) => {
                    info.is_legacy = true;
                    info.is_locked = is_locked || s1.is_locked;
                    info.save_name = save::format_sks_save_name(
                        "",
                        Some(&s1.current_script),
                        &s1.current_script,
                    );
                    info.excerpt = s1.dialogue_preview.unwrap_or_default();
                    info.timestamp = if use_ymd_hm {
                        save::format_epoch_ms_ymd_hm_timestamp(s1.save_time_ms)
                    } else {
                        save::format_epoch_ms_timestamp(s1.save_time_ms)
                    };
                    if include_thumbnails {
                        if let Some(png) = s1.screenshot_png {
                            if !png.is_empty() {
                                let hash = save::fnv1a_64(&png);
                                info.thumbnail_path =
                                    Some(format!("save_thumb://{slot_id}#{hash:016x}"));
                                info.thumbnail_png = Some(png);
                            }
                        }
                    }
                }
                save::LoadedSave::Legacy(_) => {
                    info.is_legacy = true;
                }
            }
        }
        info
    }

    /// 检查当前是否被特殊弹窗阻塞。
    pub(crate) fn is_extended_popup_active(&self) -> bool {
        self.ui
            .extended
            .as_ref()
            .is_some_and(|m| m.popup.is_some())
    }

    /// 对白打字机推进后检查配置的 `midline_expression_switches` 是否跨过触发字符边界，实时更新表情与头像。
    pub(crate) fn update_extended_mid_line_expression(&mut self) {
        if !self.uses_extended_runtime() {
            return;
        }
        let Some(sw) = find_active_midline_switch(
            &self.project_config.dialogue_ext,
            &self.ui.dialogue.dialogue_tags,
        )
        .cloned() else {
            return;
        };
        let secondary = self
            .ui
            .dialogue
            .protagonist_secondary_expression
            .clone()
            .or_else(|| {
                let t = sw.to_expr.trim();
                (!t.is_empty()).then(|| t.to_string())
            });
        let Some(secondary) = secondary else {
            return;
        };
        let from_expr = sw.from_expr.trim().to_string();
        if let Some(boundary) =
            find_midline_boundary_char_index(&self.ui.dialogue.full_text, &sw.trigger_chars)
        {
            if self.ui.dialogue.visible_chars > boundary {
                if self.ui.dialogue.protagonist_expression.as_deref() != Some(secondary.as_str()) {
                    self.ui.dialogue.protagonist_expression = Some(secondary);
                    self.sync_extended_ui_state();
                }
            } else if !from_expr.is_empty()
                && self.ui.dialogue.protagonist_expression.as_deref() != Some(from_expr.as_str())
            {
                self.ui.dialogue.protagonist_expression = Some(from_expr);
                self.sync_extended_ui_state();
            }
        }
    }

    /// 当前处于 `ActiveScreen::Dialogue` 时，供 `tick(dt)` 计算扩展对白播控覆盖参数：
    /// 返回 `(effective_cps, allow_instant, allow_punctuation_pause)`。
    pub(crate) fn extended_effective_typewriter_params(&self) -> (f32, bool, bool) {
        if !self.uses_extended_runtime() {
            let allow_instant =
                self.ui.settings.text_cps <= 0.5 || self.ui.settings.text_cps >= 199.5;
            return (
                self.ui.settings.text_cps.max(5.0),
                allow_instant,
                self.ui.settings.punctuation_pause,
            );
        }
        match self.ui.dialogue.playback_mode.as_str() {
            "cinematic_auto" | "cinematic_manual" => (EXTENDED_CINEMATIC_CPS, false, false),
            "dense_fast" => {
                let normal = if self.ui.settings.text_cps <= 0.5
                    || self.ui.settings.text_cps >= 199.5
                {
                    50.0
                } else {
                    self.ui.settings.text_cps
                };
                let speed = (normal * 2.0).clamp(2.0, 199.0);
                (speed, false, false)
            }
            _ => {
                let allow_instant =
                    self.ui.settings.text_cps <= 0.5 || self.ui.settings.text_cps >= 199.5;
                (
                    self.ui.settings.text_cps.max(5.0),
                    allow_instant,
                    self.ui.settings.punctuation_pause,
                )
            }
        }
    }

    /// 返回当前对白是否屏蔽普通 Auto 自动推进（`cinematic_auto` 走独立 900ms 定时，`cinematic_manual` / `dense_fast` 强制手动）。
    pub(crate) fn extended_blocks_regular_auto(&self) -> bool {
        self.uses_extended_runtime()
            && matches!(
                self.ui.dialogue.playback_mode.as_str(),
                "cinematic_auto" | "cinematic_manual" | "dense_fast"
            )
    }

    /// `cinematic_auto` 900ms 自动推进计时。
    pub(crate) fn tick_extended_cinematic_auto(&mut self, dt: f32) {
        if !self.uses_extended_runtime() {
            return;
        }
        if self.ui.screen != ActiveScreen::Dialogue
            || self.ui.dialogue.playback_mode != "cinematic_auto"
            || !self.waiting_click
            || !self.ui.dialogue.typewriter_done
            || !self.ui.choices.is_empty()
            || self.is_extended_popup_active()
            || self.extended_rt.waiting_fullscreen_text
        {
            self.extended_rt.cinematic_auto_timer = 0.0;
            return;
        }
        self.extended_rt.cinematic_auto_timer += dt;
        if self.extended_rt.cinematic_auto_timer >= EXTENDED_CINEMATIC_AUTO_DELAY_SECS {
            self.extended_rt.cinematic_auto_timer = 0.0;
            self.handle_advance_automated();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use saki_assets::{
        AboutConfig, AboutStaffEntry, ClickEasterEggConfig, MemoryAssetStore, MemorySaveStorage,
        ProjectConfig, SharedMemorySaveStorage, SpeakerNameboxConfig, SpeakerPortraitConfig,
    };
    use saki_audio::AudioEngine;
    use saki_scene::{PosCoord, ResolvedLayer, SceneObject, TransformState};
    use saki_script::{Node, SksSayStmt, SourceSpan};

    use crate::ui_contract::{DialogueState, UiCommand, UiState};

    fn make_neutral_extended_config() -> ProjectConfig {
        let mut cfg = ProjectConfig::default();
        cfg.ui_profile = Some("pixel_pip".into());
        cfg.save_timestamp_format = Some("ymd_hm".into());
        cfg.canvas_size = Some([1920, 1080]);
        cfg.stage_viewport = Some([76.0, 88.0, 1768.0, 624.0]);
        cfg.default_scene_transition = Some("pixel".into());
        cfg.default_bgm_volume = Some(0.5);
        cfg.lock_light_mode = true;

        // 关于页彩蛋配置（3 个别名）
        cfg.pixel_ui.about = AboutConfig {
            staff: vec![AboutStaffEntry {
                role: "Program".into(),
                name: "DevA".into(),
                easter_egg: Some(ClickEasterEggConfig {
                    clicks: 5,
                    window_ms: 1500,
                    aliases: vec!["DevA".into(), "DevB".into(), "DevC".into()],
                }),
                ..AboutStaffEntry::default()
            }],
            ..AboutConfig::default()
        };

        // HUD 模板、地名与时段
        cfg.hud.default_remaining_days = Some(30);
        cfg.hud.default_progress_percent = Some(5);
        cfg.hud.status_templates.insert(
            "zh_cn".into(),
            "剩余时间{days} 天 现有进度：{progress}%".into(),
        );
        cfg.hud.status_templates.insert(
            "zh_tw".into(),
            "剩餘時間{days}天 現有進度：{progress}%".into(),
        );
        cfg.hud
            .status_templates
            .insert("ja".into(), "あと{days} 日 進行状況：{progress}%".into());
        cfg.hud.status_templates.insert(
            "en".into(),
            "{days} Days Left {progress}% Complete".into(),
        );

        cfg.hud
            .countdown_templates
            .insert("zh_cn".into(), "剩余：{days}天\n进度：{progress}%".into());
        cfg.hud
            .countdown_templates
            .insert("zh_tw".into(), "剩餘：{days}天\n進度：{progress}%".into());
        cfg.hud
            .countdown_templates
            .insert("ja".into(), "あと{days}日\n進行状況：{progress}%".into());
        cfg.hud.countdown_templates.insert(
            "en".into(),
            "Days left: {days}\nProgress: {progress}%".into(),
        );

        let mut night_map = BTreeMap::new();
        night_map.insert("zh_cn".into(), "夜晚".into());
        night_map.insert("zh_tw".into(), "夜晚".into());
        night_map.insert("ja".into(), "夜".into());
        night_map.insert("en".into(), "Night".into());
        cfg.hud.time_of_day.insert("night".into(), night_map);

        let mut day_map = BTreeMap::new();
        day_map.insert("zh_cn".into(), "晨".into());
        day_map.insert("zh_tw".into(), "晨".into());
        day_map.insert("ja".into(), "朝".into());
        day_map.insert("en".into(), "Morning".into());
        cfg.hud.time_of_day.insert("day".into(), day_map);

        let mut square_loc = BTreeMap::new();
        square_loc.insert("zh_cn".into(), "中央广场".into());
        square_loc.insert("zh_tw".into(), "中央廣場".into());
        square_loc.insert("ja".into(), "中央広場".into());
        square_loc.insert("en".into(), "Central Square".into());
        cfg.hud.locations.insert("central-square".into(), square_loc);

        // 对话扩展（主角、表情、行中切表情、动态头像与裁剪框、名牌）
        cfg.dialogue_ext.protagonist_speaker_id = Some("protag".into());
        cfg.dialogue_ext.protagonist_display_names = vec!["我".into(), "Me".into()];
        cfg.dialogue_ext.protagonist_default_expression = Some("neutral".into());
        cfg.dialogue_ext.protagonist_avatar_template =
            Some("Assets/gui/player/{expr}.png".into());
        cfg.dialogue_ext.narrator_avatar = Some("Assets/gui/player/narrator.png".into());
        cfg.dialogue_ext
            .midline_expression_switches
            .push(MidlineSwitchConfig {
                tag: "neutral_then_shy".into(),
                from_expr: "neutral".into(),
                to_expr: "shy".into(),
                trigger_chars: vec!["啊".into(), "あ".into()],
            });
        cfg.dialogue_ext.portraits.push(SpeakerPortraitConfig {
            speakers: vec!["alice".into(), "alice_voice".into()],
            asset: "Assets/gui/player/portrait_alice.gif".into(),
            crop_ltrb: Some([10.0, 20.0, 210.0, 220.0]),
        });
        cfg.dialogue_ext.nameboxes.push(SpeakerNameboxConfig {
            speakers: vec!["alice".into(), "alice_voice".into()],
            asset: "Assets/gui/say/namebox_alice.png".into(),
            text_color: Some("#FFEBD5EA".into()),
        });
        cfg.dialogue_ext.default_namebox = Some("Assets/gui/say/namebox.png".into());

        // 脚本扩展（命名空间别名、统计变量前缀、弹窗拦截、话题过滤、画布预设）
        cfg.script_extensions
            .api_namespace_aliases
            .insert("legacyns".into(), "stage".into());
        cfg.script_extensions.stat_var_prefix = Some("customgame".into());
        cfg.script_extensions
            .popup_interceptors
            .push(PopupInterceptorConfig {
                kind: "countdown".into(),
                label_prefix: "demo_status_popup_".into(),
                opening_label: Some("demo_status_popup_common_d62_p0_1".into()),
                sfx: None,
                opening_echoes: vec![
                    OpeningEchoConfig {
                        days: 100,
                        dx: -0.2,
                        dy: 0.1,
                    },
                    OpeningEchoConfig {
                        days: 63,
                        dx: 0.15,
                        dy: -0.1,
                    },
                ],
            });
        cfg.script_extensions
            .popup_interceptors
            .push(PopupInterceptorConfig {
                kind: "dead_end".into(),
                label_prefix: "demo_dead_end_popup_".into(),
                opening_label: None,
                sfx: Some("Assets/sound/dead_end_fx.wav".into()),
                opening_echoes: Vec::new(),
            });
        cfg.script_extensions
            .visited_choice_filters
            .push(VisitedChoiceFilterConfig {
                label_prefix: "common_".into(),
                var_prefix: "customgame_".into(),
                groups: vec!["alice".into(), "bob".into()],
                min_index: 1,
                max_index: 4,
            });
        cfg.script_extensions.canvases.insert(
            "rain_fx".into(),
            CanvasPresetConfig {
                kind: "pixel_rain".into(),
                looping: true,
                blocking: false,
                duration_secs: 4.0,
                ..CanvasPresetConfig::default()
            },
        );
        cfg.script_extensions.canvases.insert(
            "veil_fx".into(),
            CanvasPresetConfig {
                kind: "vignette_veil".into(),
                looping: false,
                blocking: false,
                duration_secs: 0.0,
                ..CanvasPresetConfig::default()
            },
        );
        cfg.script_extensions.canvases.insert(
            "hero_pan".into(),
            CanvasPresetConfig {
                kind: "character_pan".into(),
                looping: false,
                blocking: true,
                duration_secs: 4.8,
                ..CanvasPresetConfig::default()
            },
        );

        // 旧持久化键别名与读档内存槽位迁移
        cfg.legacy_save.persistent_key_aliases.insert(
            KEY_TRANSITION_SPEED.into(),
            vec!["oldgame.transition.speed".into()],
        );
        cfg.legacy_save.persistent_key_aliases.insert(
            KEY_CRT_STATIC_LEVEL.into(),
            vec!["oldgame.crt.staticV2".into()],
        );
        cfg.legacy_save.persistent_key_aliases.insert(
            KEY_CRT_STATIC_LEVEL_LEGACY5.into(),
            vec!["oldgame.crt.staticLegacy5".into()],
        );
        cfg.legacy_save.persistent_key_aliases.insert(
            KEY_CRT_ANIMATED_LEVEL.into(),
            vec!["oldgame.crt.animatedV2".into()],
        );
        cfg.legacy_save.persistent_key_aliases.insert(
            KEY_MENU_DISPLAY_MODE.into(),
            vec!["oldgame.menuDisplayMode".into()],
        );
        cfg.legacy_save.persistent_key_aliases.insert(
            KEY_EASTER_EGG_LEGACY_BOOL.into(),
            vec!["oldgame.about.secretUnlocked".into()],
        );
        cfg.legacy_save
            .scene_slot_migrations
            .push(SceneSlotMigrationConfig {
                match_bg_color: Some("#210A4F".into()),
                from_slots: vec!["alice_shadow_1".into(), "alice_shadow_2".into()],
                to_slot: "alice".into(),
                clear_silhouette: false,
            });

        cfg
    }

    fn build_synthetic_vm(
        cfg: &ProjectConfig,
        script_src: &str,
        storage: Arc<MemorySaveStorage>,
    ) -> GameVm {
        let mut store = MemoryAssetStore::new();
        let cfg_bytes = serde_json::to_vec(cfg).expect("serialize config");
        store.insert_bytes("saki.config.json", cfg_bytes).unwrap();
        store
            .insert_bytes(
                "GameScript/configs/characters.sks",
                b"protag = \"\xE6\x88\x91\" resource=protag\nalice = \"Alice\" resource=alice\n"
                    .to_vec(),
            )
            .unwrap();
        store
            .insert_bytes(
                "GameScript/configs/configs.sks",
                b"settings_defaults menu_display_mode=fullscreen game_window_resize_mode=keep_aspect\n"
                    .to_vec(),
            )
            .unwrap();
        store
            .insert_bytes("GameScript/labels/start.sks", script_src.as_bytes().to_vec())
            .unwrap();
        GameVm::load_from_store(
            Arc::new(store),
            Box::new(SharedMemorySaveStorage(storage)),
            AudioEngine::new(),
        )
        .expect("load synthetic extended VM")
    }

    #[test]
    fn extended_boot_defaults_aliases_and_settings_persistence() {
        let cfg = make_neutral_extended_config();
        let storage = Arc::new(MemorySaveStorage::default());

        // 预先在 persistent.json 中写入旧版别名键，验证自动兼容读取
        let mut init_persistent = crate::save::PersistentStore::default();
        init_persistent.data.insert(
            "oldgame.transition.speed".into(),
            Value::Str("medium".into()),
        );
        init_persistent
            .data
            .insert("oldgame.crt.staticLegacy5".into(), Value::Int(3));
        init_persistent
            .data
            .insert("oldgame.about.secretUnlocked".into(), Value::Bool(true));
        init_persistent.save(storage.as_ref()).unwrap();

        let mut vm = build_synthetic_vm(&cfg, "label start\n\"hello\"\nreturn\n", Arc::clone(&storage));
        assert!(vm.uses_extended_runtime());
        assert!(vm.project_config.uses_pixel_ui());
        assert_eq!(vm.scene.virtual_canvas_size, [1920.0, 1080.0]);
        assert_eq!(vm.scene.stage_viewport, Some([76.0, 88.0, 1768.0, 624.0]));
        assert_eq!(vm.scene.default_transition.as_deref(), Some("pixel"));
        assert!((vm.ui.settings.music_volume - 0.5).abs() < 1e-4);
        assert!(vm.ui.main_menu_theme_light);
        vm.dispatch(UiCommand::ToggleMainMenuTheme, None);
        assert!(vm.ui.main_menu_theme_light);

        let ext = vm.ui.extended.as_ref().expect("extended state");
        assert_eq!(ext.settings.transition_speed, "medium");
        assert_eq!(ext.settings.crt_level, 6, "旧 5 档 3 应映射到 6");
        assert_eq!(ext.settings.developer_alias_stage, 1, "旧彩蛋布尔键应映射到阶段 1");

        // 通过通用 UiCommand 修改设置并验证持久化到 saki.* 规范键
        vm.dispatch(
            UiCommand::SetExtendedSetting {
                key: "transition_speed".into(),
                value: "slow".into(),
            },
            None,
        );
        vm.dispatch(
            UiCommand::SetExtendedSetting {
                key: "oldgame.crt.staticV2".into(),
                value: "4".into(),
            },
            None,
        );
        vm.dispatch(
            UiCommand::SetExtendedSetting {
                key: "window_resize_mode".into(),
                value: "free".into(),
            },
            None,
        );
        vm.dispatch(
            UiCommand::SetExtendedSetting {
                key: "show_fps_overlay".into(),
                value: "true".into(),
            },
            None,
        );
        vm.dispatch(
            UiCommand::SetExtendedSetting {
                key: "easter_egg_stage".into(),
                value: "next".into(),
            },
            None,
        );
        assert!((vm.scene.transition_speed_multiplier - 0.6).abs() < 1e-4);
        let ext = vm.ui.extended.as_ref().unwrap();
        assert_eq!(ext.settings.crt_level, 4);
        assert_eq!(ext.settings.window_resize_mode, "free");
        assert!(ext.settings.show_fps_overlay);
        assert_eq!(ext.settings.developer_alias_stage, 2);

        // 重载 VM，验证全部规范设置完整恢复
        let vm2 = build_synthetic_vm(&cfg, "label start\n\"hello\"\nreturn\n", storage);
        let ext2 = vm2.ui.extended.as_ref().unwrap();
        assert_eq!(ext2.settings.transition_speed, "slow");
        assert_eq!(ext2.settings.crt_level, 4);
        assert_eq!(ext2.settings.window_resize_mode, "free");
        assert!(ext2.settings.show_fps_overlay);
        assert_eq!(ext2.settings.developer_alias_stage, 2);
        assert!((vm2.scene.transition_speed_multiplier - 0.6).abs() < 1e-4);
    }

    #[test]
    fn reset_settings_respects_project_default_bgm_volume() {
        let mut cfg = make_neutral_extended_config();
        cfg.default_bgm_volume = Some(0.5);
        let storage = Arc::new(MemorySaveStorage::default());
        let mut vm = build_synthetic_vm(&cfg, "label start\n\"hello\"\nreturn\n", storage);

        // 首次启动已应用项目默认音乐音量 0.5
        assert!((vm.ui.settings.music_volume - 0.5).abs() < 1e-4);

        // 玩家将音乐音量调到 0.95 后执行恢复默认设置
        vm.dispatch(
            UiCommand::SetVolume {
                channel: "music".into(),
                value: 0.95,
            },
            None,
        );
        assert!((vm.ui.settings.music_volume - 0.95).abs() < 1e-4);
        assert!((vm.audio.volumes().music - 0.95).abs() < 1e-4);

        vm.dispatch(UiCommand::ResetSettings, None);
        assert!(
            (vm.ui.settings.music_volume - 0.5).abs() < 1e-4,
            "ResetSettings 应恢复为项目配置的 default_bgm_volume=0.5，实际 {}",
            vm.ui.settings.music_volume
        );
        assert!(
            (vm.audio.volumes().music - 0.5).abs() < 1e-4,
            "ResetSettings 后音频引擎音量应同步为 0.5，实际 {}",
            vm.audio.volumes().music
        );

        // 未配置 default_bgm_volume 时恢复到全局默认 0.8
        let mut cfg_none = make_neutral_extended_config();
        cfg_none.default_bgm_volume = None;
        let storage_none = Arc::new(MemorySaveStorage::default());
        let mut vm_none =
            build_synthetic_vm(&cfg_none, "label start\n\"hello\"\nreturn\n", storage_none);
        vm_none.dispatch(
            UiCommand::SetVolume {
                channel: "music".into(),
                value: 0.25,
            },
            None,
        );
        vm_none.dispatch(UiCommand::ResetSettings, None);
        assert!((vm_none.ui.settings.music_volume - 0.8).abs() < 1e-4);
        assert!((vm_none.audio.volumes().music - 0.8).abs() < 1e-4);
    }

    #[test]
    fn extended_popups_playback_modes_location_and_canvas_presets() {
        let cfg = make_neutral_extended_config();
        let script = r#"
label start
api legacyns.scene_status days=62 progress=0
menu
    "NO" demo_status_popup_common_d62_p0_1
    "NO" demo_status_popup_common_d62_p0_1
endmenu

label demo_status_popup_common_d62_p0_1
"第一句自动推进" cinematic_auto
"第二句必须手动》" cinematic_manual
"第三句双倍快显" dense_fast
scene central-square-night
api canvas.play id=hero_pan
menu
    "NO|DEAD END 1：错失信号/jp NO|DEAD END 1：信号喪失//zhc NO|DEAD END 1：錯失信號//en NO|DEAD END 1: Lost Signal/" demo_dead_end_popup_routea_1
    "NO|DEAD END 1：错失信号/jp NO|DEAD END 1：信号喪失//zhc NO|DEAD END 1：錯失信號//en NO|DEAD END 1: Lost Signal/" demo_dead_end_popup_routea_1
endmenu

label demo_dead_end_popup_routea_1
return
"#;
        let storage = Arc::new(MemorySaveStorage::default());
        let mut vm = build_synthetic_vm(&cfg, script, storage);
        vm.dispatch(UiCommand::StartGame, None);

        // 1. 倒计时弹窗拦截（含 2 个开场回声）
        let ext = vm.ui.extended.as_ref().unwrap();
        assert_eq!(ext.remaining_days, Some(62));
        assert_eq!(ext.progress_percent, Some(0));
        assert!(vm.ui.choices.is_empty());
        match ext.popup.as_ref().expect("countdown popup") {
            SpecialPopupState::Countdown {
                days,
                progress,
                seq,
                echo_count,
                is_opening,
                opening_echoes,
                target_label,
                label,
            } => {
                assert_eq!((*days, *progress, *seq), (62, 0, 1));
                assert_eq!(*echo_count, 2);
                assert_eq!(opening_echoes.len(), 2);
                assert_eq!(opening_echoes[0].days, 100);
                assert!(*is_opening);
                assert_eq!(target_label, "demo_status_popup_common_d62_p0_1");
                assert!(label.contains("62") && label.contains("0%"));
            }
            other => panic!("expected Countdown popup, got {other:?}"),
        }

        // 普通 Advance 不得误关弹窗
        vm.dispatch(UiCommand::Advance, None);
        assert!(vm.ui.extended.as_ref().unwrap().popup.is_some());

        // 确认弹窗进入正式剧情 -> 命中 cinematic_auto
        vm.dispatch(UiCommand::PopupConfirm, None);
        assert!(vm.ui.extended.as_ref().unwrap().popup.is_none());
        assert_eq!(vm.ui.dialogue.playback_mode, "cinematic_auto");
        vm.ui.settings.text_cps = 200.0;
        let mut ticks = 0;
        while !vm.ui.dialogue.typewriter_done && ticks < 30 {
            vm.tick(0.05);
            ticks += 1;
        }
        assert!(vm.ui.dialogue.typewriter_done);
        // 0.5s < 0.9s 仍停在 cinematic_auto
        for _ in 0..5 {
            vm.tick(0.1);
        }
        assert_eq!(vm.ui.dialogue.playback_mode, "cinematic_auto");
        // 超过 0.9s 自动推进到 cinematic_manual
        for _ in 0..5 {
            vm.tick(0.1);
        }
        assert_eq!(vm.ui.dialogue.playback_mode, "cinematic_manual");
        // 打完 cinematic_manual 并验证屏蔽普通 Auto
        for _ in 0..20 {
            vm.tick(0.1);
        }
        assert!(vm.ui.dialogue.typewriter_done);
        assert!(vm.ui.dialogue.text.ends_with('》'));
        vm.ui.settings.auto_forward_time = 1.0;
        vm.ui.dialogue.auto_mode = true;
        for _ in 0..20 {
            vm.tick(0.1);
        }
        assert_eq!(vm.ui.dialogue.playback_mode, "cinematic_manual");
        vm.ui.dialogue.auto_mode = false;

        // 推进到 dense_fast
        vm.dispatch(UiCommand::Advance, None);
        assert_eq!(vm.ui.dialogue.playback_mode, "dense_fast");
        vm.dispatch(UiCommand::Advance, None);
        vm.dispatch(UiCommand::Advance, None);

        // 跳过场景转场 -> 命中地点推导与预设阻塞画布 hero_pan（未传 duration/wait，自动读取 preset）
        for _ in 0..20 {
            if vm.is_waiting_transition() {
                vm.tick(0.1);
            }
        }
        let ext = vm.ui.extended.as_ref().unwrap();
        assert_eq!(ext.location_key.as_deref(), Some("central-square-night"));
        assert_eq!(ext.location_display_text.as_deref(), Some("中央广场・夜晚"));
        let canvas = ext.active_canvas.as_ref().expect("hero_pan active");
        assert_eq!(canvas.id, "hero_pan");
        assert!(canvas.blocking);
        assert!((canvas.duration - 4.8).abs() < 1e-3);

        // 语言切换实时刷新地点与右上状态
        vm.dispatch(UiCommand::SetScriptLanguage("jp".into()), None);
        assert_eq!(
            vm.ui.extended.as_ref().unwrap().location_display_text.as_deref(),
            Some("中央広場・夜")
        );
        assert!(vm.ui.extended.as_ref().unwrap().status_display_text.contains("あと062"));
        vm.dispatch(UiCommand::SetScriptLanguage("en".into()), None);
        assert_eq!(
            vm.ui.extended.as_ref().unwrap().location_display_text.as_deref(),
            Some("Central Square・Night")
        );

        // 结束画布 -> 命中 Dead End 弹窗并带配置 SFX 路径
        vm.dispatch(UiCommand::CanvasComplete, None);
        match vm.ui.extended.as_ref().unwrap().popup.as_ref().expect("dead end popup") {
            SpecialPopupState::DeadEnd {
                title,
                subtitle,
                body,
                seq,
                sfx_path,
                ..
            } => {
                assert_eq!(*seq, 1);
                assert!(!body.starts_with("NO|"));
                assert_eq!(title, "DEAD END 1");
                assert_eq!(subtitle, "Lost Signal");
                assert_eq!(sfx_path.as_deref(), Some("Assets/sound/dead_end_fx.wav"));
            }
            other => panic!("expected DeadEnd popup, got {other:?}"),
        }
        vm.dispatch(UiCommand::TriggerPopupSfx, None);
    }

    #[test]
    fn extended_stat_affection_aliases_and_visited_choice_filtering() {
        let cfg = make_neutral_extended_config();
        let script = r#"
label start
api stat.reset id=alice
jump topic_menu

label topic_menu
menu
    "话题一" common_alice_topic_1
    "话题二" common_alice_topic_2
    "话题三" common_alice_topic_3
endmenu

label common_alice_topic_1
bool customgame_alice_topic_1 true
api legacyns.affection.add id=alice delta=3
api stage.affection.evaluate id=alice min=0 target=5 rounds=2
jump passed_end if customgame_alice_affection_passed true
jump topic_menu

label common_alice_topic_2
bool customgame_alice_topic_2 true
api stat.add id=alice delta=2
api stat.evaluate id=alice min=0 target=5 rounds=2
jump passed_end if customgame_alice_affection_passed true
jump topic_menu

label common_alice_topic_3
bool customgame_alice_topic_3 true
jump topic_menu

label passed_end
"通过判定"
return
"#;
        let storage = Arc::new(MemorySaveStorage::default());
        let mut vm = build_synthetic_vm(&cfg, script, storage);
        vm.dispatch(UiCommand::StartGame, None);

        // 初始 3 个话题均可见
        assert_eq!(vm.ui.choices.len(), 3);
        vm.dispatch(UiCommand::Choose(0), None);
        // 选完话题 1 后，只剩 2 个话题可见
        assert_eq!(vm.ui.choices.len(), 2);
        assert_eq!(vm.vars.get("customgame_alice_affection_score"), Some(&Value::Int(3)));
        assert_eq!(vm.vars.get("customgame_alice_affection_rounds"), Some(&Value::Int(1)));

        // 选话题 2 -> 累计 5 分达到 target，自动跳转 passed_end
        vm.dispatch(UiCommand::Choose(0), None);
        assert_eq!(vm.vars.get("customgame_alice_affection_score"), Some(&Value::Int(5)));
        assert_eq!(vm.vars.get("customgame_alice_affection_passed"), Some(&Value::Bool(true)));
        assert_eq!(vm.vars.get("customgame_alice_affection_failed"), Some(&Value::Bool(false)));
        assert_eq!(vm.ui.dialogue.full_text, "通过判定");

        // 直接测试失败判定分支
        vm.try_exec_extended_api_call("stat.reset", &[("id".into(), "bob".into())]);
        vm.try_exec_extended_api_call(
            "stat.add",
            &[("id".into(), "bob".into()), ("delta".into(), "-2".into())],
        );
        vm.try_exec_extended_api_call(
            "stat.evaluate",
            &[
                ("id".into(), "bob".into()),
                ("min".into(), "0".into()),
                ("target".into(), "5".into()),
                ("rounds".into(), "3".into()),
            ],
        );
        assert_eq!(
            vm.vars.get("customgame_bob_affection_failed"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            vm.vars.get("customgame_bob_affection_passed"),
            Some(&Value::Bool(false))
        );
    }

    #[test]
    fn extended_fullscreen_text_mask_fx_midline_switch_and_portraits() {
        let cfg = make_neutral_extended_config();
        let storage = Arc::new(MemorySaveStorage::default());
        let mut vm = build_synthetic_vm(
            &cfg,
            "label start\n\"init\"\n\"after\"\nreturn\n",
            storage,
        );
        vm.dispatch(UiCommand::StartGame, None);

        // 1. 全屏演出文本（含别名命名空间、打字机与 gapBg）
        let wait = vm.try_exec_extended_api_call(
            "legacyns.fullscreen_text",
            &[
                ("text".into(), "找·到·你·了。/en Found·you./".into()),
                ("bg".into(), "#120040".into()),
                ("color".into(), "#EAD5EA".into()),
                ("fontScale".into(), "0.45".into()),
                ("anim".into(), "glitchIn".into()),
                ("typewriter".into(), "true".into()),
                ("typewriterDuration".into(), "true".into()),
                ("duration".into(), "1.6".into()),
                ("postWait".into(), "0.35".into()),
                ("wait".into(), "true".into()),
                ("gapBg".into(), "#120040".into()),
            ],
        );
        assert_eq!(wait, Some(true));
        assert!(vm.extended_rt.waiting_fullscreen_text);
        for _ in 0..8 {
            vm.tick(0.1);
        }
        assert!(
            vm.ui
                .extended
                .as_ref()
                .unwrap()
                .fullscreen_text
                .as_ref()
                .unwrap()
                .visible_chars
                > 0
        );
        vm.dispatch(UiCommand::FullscreenTextAdvance, None);
        assert!(!vm.extended_rt.waiting_fullscreen_text);
        let gap = vm
            .ui
            .extended
            .as_ref()
            .unwrap()
            .fullscreen_text
            .as_ref()
            .expect("gapBg backdrop");
        assert_eq!(gap.bg, "#120040");
        assert_eq!(gap.text, "\u{200B}");
        vm.try_exec_extended_api_call("stage.fullscreen_text.clear", &[]);
        assert!(vm.ui.extended.as_ref().unwrap().fullscreen_text.is_none());

        // 2. 滤镜 FX 与清除
        vm.try_exec_extended_api_call(
            "stage.fx",
            &[
                ("type".into(), "snowmosaic".into()),
                ("intensity".into(), "0.9".into()),
                ("animation".into(), "wave".into()),
                ("duration".into(), "0.5".into()),
                ("color".into(), "#210A4F".into()),
            ],
        );
        let fx = vm.scene.scene_filter.as_ref().expect("scene_filter set");
        assert_eq!(fx.kind, SceneFilterKind::SnowMosaic);
        assert_eq!(fx.animation, FilterAnimKind::Wave);
        vm.try_exec_extended_api_call("stage.fx.clear", &[]);
        assert!(vm.scene.scene_filter.is_none());

        // 3. 角色头像、裁剪框、名牌与色值真值透传
        vm.ui.dialogue = DialogueState {
            visible: true,
            speaker: "Alice".into(),
            speaker_id: "alice".into(),
            full_text: "你好！".into(),
            text: "你好！".into(),
            typewriter_done: true,
            ..DialogueState::default()
        };
        vm.sync_extended_ui_state();
        let ext = vm.ui.extended.as_ref().unwrap();
        assert_eq!(
            ext.active_heroine_portrait.as_deref(),
            Some("Assets/gui/player/portrait_alice.gif")
        );
        assert_eq!(ext.active_portrait_crop, Some([10.0, 20.0, 210.0, 220.0]));
        assert_eq!(
            ext.active_namebox.as_deref(),
            Some("Assets/gui/say/namebox_alice.png")
        );
        assert_eq!(ext.active_namebox_color.as_deref(), Some("#FFEBD5EA"));
        assert!(!ext.is_protagonist_speaking);

        // 4. 主角行中跨字符自动切换表情
        let tags = vec!["neutral_then_shy".to_string()];
        let (mode, primary, secondary) =
            resolve_dialogue_playback_and_expression(&cfg.dialogue_ext, "protag", &tags);
        assert_eq!(mode, "normal");
        assert_eq!(primary.as_deref(), Some("neutral"));
        assert_eq!(secondary.as_deref(), Some("shy"));

        vm.ui.dialogue = DialogueState {
            visible: true,
            speaker: "我".into(),
            speaker_id: "protag".into(),
            full_text: "等等！啊，原来如此。".into(),
            rich_text: "等等！啊，原来如此。".into(),
            visible_chars: 2,
            text: "等等".into(),
            typewriter_done: false,
            dialogue_tags: tags,
            playback_mode: mode,
            protagonist_expression: primary,
            protagonist_secondary_expression: secondary,
            ..DialogueState::default()
        };
        vm.sync_extended_ui_state();
        vm.update_extended_mid_line_expression();
        let ext = vm.ui.extended.as_ref().unwrap();
        assert!(ext.is_protagonist_speaking);
        assert_eq!(ext.midline_switch_trigger_chars, vec!["啊", "あ"]);
        assert_eq!(
            ext.active_player_avatar.as_deref(),
            Some("Assets/gui/player/neutral.png")
        );

        vm.ui.dialogue.visible_chars = 5;
        vm.update_extended_mid_line_expression();
        assert_eq!(
            vm.ui.dialogue.protagonist_expression.as_deref(),
            Some("shy")
        );
        assert_eq!(
            vm.ui.extended.as_ref().unwrap().active_player_avatar.as_deref(),
            Some("Assets/gui/player/shy.png")
        );
    }

    #[test]
    fn extended_save_load_roundtrip_pagination_timestamp_and_slot_migration() {
        let cfg = make_neutral_extended_config();
        let storage = Arc::new(MemorySaveStorage::default());
        let mut vm = build_synthetic_vm(&cfg, "label start\n\"line1\"\n\"line2\"\nreturn\n", storage);
        vm.dispatch(UiCommand::StartGame, None);

        vm.try_exec_extended_api_call(
            "stage.status",
            &[("days".into(), "45".into()), ("progress".into(), "30".into())],
        );
        let mut ctx = vm.eval_ctx();
        vm.scene.apply_sks_scene(
            "central-square-night",
            &[],
            None,
            None,
            &vm.catalog,
            &mut ctx,
        );
        vm.try_exec_extended_api_call("canvas.play", &[("id".into(), "rain_fx".into())]);
        vm.try_exec_extended_api_call(
            "stat.add",
            &[("id".into(), "alice".into()), ("delta".into(), "4".into())],
        );
        vm.sync_extended_ui_state();

        // 验证 ymd_hm 时间戳格式
        let snap = vm.build_save_snapshot_at(vm.pc);
        let date_part = snap.timestamp.split_whitespace().next().unwrap_or("");
        assert_eq!(date_part.len(), 10);
        assert_eq!(&date_part[4..5], "/");
        assert_eq!(&date_part[7..8], "/");

        // 存档、3x2 分页、AUTO/QUICK 页签、锁定/防删与读档还原
        vm.save_to_slot("1-1", None).expect("save 1-1");
        vm.dispatch(UiCommand::SetSaveTab("1".into()), None);
        assert_eq!(vm.ui.save_slots.len(), 6);
        assert!(vm.ui.save_slots[0].exists);
        vm.dispatch(UiCommand::ToggleLockSlot("1-1".into()), None);
        assert!(vm.ui.save_slots[0].is_locked);
        vm.dispatch(UiCommand::DeleteSlot("1-1".into()), None);
        assert!(vm.slot_exists("1-1"));
        vm.dispatch(UiCommand::ToggleLockSlot("1-1".into()), None);

        vm.dispatch(UiCommand::SetSaveTab("auto".into()), None);
        assert_eq!(vm.ui.save_slots[0].slot_id, "auto-1");
        vm.dispatch(UiCommand::SetSaveTab("quick".into()), None);
        assert_eq!(vm.ui.save_slots[0].slot_id, "quick-1");

        vm.reset_extended_in_game_state();
        vm.scene.clear_in_game_effects();
        vm.load_from_slot("1-1").expect("load 1-1");
        let ext = vm.ui.extended.as_ref().unwrap();
        assert_eq!(ext.remaining_days, Some(45));
        assert_eq!(ext.progress_percent, Some(30));
        assert_eq!(ext.location_key.as_deref(), Some("central-square-night"));
        let canvas = ext.active_canvas.as_ref().expect("rain_fx restored");
        assert_eq!(canvas.id, "rain_fx");
        assert!(canvas.looping);
        assert_eq!(ext.affection_debug.get("alice").map(|a| a.score), Some(4));

        // 内存读档槽位迁移测试（#210A4F + alice_shadow_1 -> alice）
        let mut legacy_snap = vm.build_save_snapshot_at(0);
        legacy_snap.scene.layers.insert(
            "master".into(),
            vec![
                SceneObject {
                    tag: "#210A4F".into(),
                    alias: None,
                    attributes: Vec::new(),
                    layers: vec![ResolvedLayer {
                        source: LayerSource::Solid(parse_hex_color("#210A4F").unwrap()),
                        blend: saki_scene::BlendMode::Normal,
                        zoom: 1.0,
                        fit_to_viewport: true,
                        crop: None,
                        matrixcolor: saki_scene::MatrixColor::default(),
                    }],
                    transform: TransformState::scene_default(),
                    base_transform: None,
                    atl: None,
                    zorder: -100,
                    is_scene_bg: true,
                    parallax_depth: 0.0,
                    previous_layers: None,
                    local_dissolve_elapsed: 0.0,
                    local_dissolve_duration: 0.0,
                    hiding: false,
                    auto_position: false,
                    is_cg: false,
                    sks_resource_id: None,
                    sks_pose: None,
                    sks_expression: None,
                    sks_pose_id: None,
                    pose_tween: None,
                    opacity_tween: None,
                    auto_lighting_mc: saki_scene::MatrixColor::default(),
                },
                SceneObject {
                    tag: "alice_shadow_1".into(),
                    alias: Some("alice_shadow_1".into()),
                    attributes: vec!["stage_right".into()],
                    layers: Vec::new(),
                    transform: TransformState {
                        xpos: PosCoord::Fraction(0.58),
                        silhouette_color: Some(DEFAULT_SILHOUETTE_RGBA),
                        ..TransformState::default()
                    },
                    base_transform: None,
                    atl: None,
                    zorder: 0,
                    is_scene_bg: false,
                    parallax_depth: 0.0,
                    previous_layers: None,
                    local_dissolve_elapsed: 0.0,
                    local_dissolve_duration: 0.0,
                    hiding: false,
                    auto_position: false,
                    is_cg: false,
                    sks_resource_id: Some("alice".into()),
                    sks_pose: Some("pose1".into()),
                    sks_expression: Some("neutral".into()),
                    sks_pose_id: None,
                    pose_tween: None,
                    opacity_tween: None,
                    auto_lighting_mc: saki_scene::MatrixColor::default(),
                },
            ],
        );
        prepare_snapshot_for_load(&mut legacy_snap, &cfg.legacy_save.scene_slot_migrations);
        let fixed_master = legacy_snap.scene.layers.get("master").unwrap();
        assert!(!fixed_master
            .iter()
            .any(|o| object_slot_key(o) == "alice_shadow_1"));
        let migrated = fixed_master
            .iter()
            .find(|o| object_slot_key(o) == "alice")
            .expect("migrated to alice slot");
        assert_eq!(migrated.silhouette_color(), Some(DEFAULT_SILHOUETTE_RGBA));
    }

    #[test]
    fn non_extended_project_keeps_extended_state_none() {
        let mut store = MemoryAssetStore::new();
        store
            .insert_bytes(
                "GameScript/labels/start.sks",
                b"label start\n\"hello\"\nreturn\n".to_vec(),
            )
            .unwrap();
        let vm = GameVm::load_from_store(
            Arc::new(store),
            Box::new(MemorySaveStorage::default()),
            AudioEngine::new(),
        )
        .expect("load plain project");
        assert!(!vm.uses_extended_runtime());
        assert!(vm.ui.extended.is_none());

        let json = serde_json::to_string(&UiState::default()).unwrap();
        let back: UiState = serde_json::from_str(&json).unwrap();
        assert!(back.extended.is_none());
        assert_eq!(back.dialogue.playback_mode, "normal");
        let _ = Node {
            id: String::new(),
            span: SourceSpan {
                file: String::new(),
                line: 0,
            },
            stmt: Stmt::SksSay(SksSayStmt::default()),
        };
    }

    #[test]
    fn solid_color_and_cg_scenes_disable_stage_viewport_and_restore_on_bg() {
        let cfg = make_neutral_extended_config();
        let storage = Arc::new(MemorySaveStorage::default());
        let script = r#"label start
scene central-square-night
"普通背景图场景"
scene #120040 with fade
"深紫纯色场景"
scene #FFFFFF with none
"纯白场景"
scene central-square-night with none
"恢复普通背景图"
cg cg001 with none
"全屏 CG 场景"
hide cg immediate
"隐藏 CG 后恢复背景图"
return
"#;
        let mut vm = build_synthetic_vm(&cfg, script, storage);
        vm.dispatch(UiCommand::StartGame, None);

        let advance_to_next = |vm: &mut GameVm| {
            if vm.ui.dialogue.visible && !vm.ui.dialogue.typewriter_done {
                vm.dispatch(UiCommand::Advance, None);
            }
            vm.dispatch(UiCommand::Advance, None);
        };

        // 1) 普通背景图：stage_viewport_active == Some(true)
        let ext = vm.ui.extended.as_ref().expect("extended state");
        assert_eq!(ext.location_key.as_deref(), Some("central-square-night"));
        assert_eq!(ext.stage_viewport_active, Some(true));
        assert!(!ext.has_active_cg);
        assert!(ext.should_use_stage_viewport());

        // 2) 切到纯色场景 #120040 with fade：
        //    转场前半段 (render_old_scene_only) 保留旧 PiP 布局避免闪跳，过中点/完成后自动关闭 stage_viewport
        advance_to_next(&mut vm);
        assert!(vm.is_waiting_transition());
        let ext_fade_start = vm.ui.extended.as_ref().unwrap();
        assert!(
            ext_fade_start.should_use_stage_viewport(),
            "Fade 前半段应保持旧 PiP 舞台布局不闪跳"
        );
        for _ in 0..20 {
            if vm.is_waiting_transition() {
                vm.tick(0.1);
            }
        }
        let ext_solid1 = vm.ui.extended.as_ref().unwrap();
        assert_eq!(ext_solid1.stage_viewport_active, Some(false));
        assert!(
            !ext_solid1.should_use_stage_viewport(),
            "纯色场景 #120040 即使存在旧 location_key 也不得激活 25.5:9 长条框"
        );

        // 3) 再切纯白 #FFFFFF：保持关闭
        advance_to_next(&mut vm);
        let ext_solid2 = vm.ui.extended.as_ref().unwrap();
        assert_eq!(ext_solid2.stage_viewport_active, Some(false));
        assert!(!ext_solid2.should_use_stage_viewport());

        // 4) 切回普通背景图：立即恢复 stage_viewport_active == Some(true)
        advance_to_next(&mut vm);
        let ext_restored = vm.ui.extended.as_ref().unwrap();
        assert_eq!(ext_restored.stage_viewport_active, Some(true));
        assert!(ext_restored.should_use_stage_viewport());

        // 5) 全屏 CG（cg cg001）：has_active_cg == true，stage_viewport_active == Some(false)
        advance_to_next(&mut vm);
        let ext_cg = vm.ui.extended.as_ref().unwrap();
        assert!(ext_cg.has_active_cg);
        assert_eq!(ext_cg.stage_viewport_active, Some(false));
        assert!(
            !ext_cg.should_use_stage_viewport(),
            "全屏 CG 场景不得激活 25.5:9 长条框"
        );

        // 6) hide cg immediate：立即恢复下方普通背景图的 stage_viewport_active == Some(true)
        advance_to_next(&mut vm);
        let ext_after_hide = vm.ui.extended.as_ref().unwrap();
        assert!(!ext_after_hide.has_active_cg);
        assert_eq!(ext_after_hide.stage_viewport_active, Some(true));
        assert!(ext_after_hide.should_use_stage_viewport());
    }
}
