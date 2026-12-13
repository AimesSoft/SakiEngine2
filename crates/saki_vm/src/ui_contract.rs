//! 强类型 UI 数据契约：`UiState` / `UiCommand` / `UiEvent`。
//! 供 `saki_vm`、`saki_ui_native` 与 `saki_ui_compiler` 共享同一份编译期检查的契约。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::extended::ExtendedUiState;
use crate::gallery::GalleryState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveScreen {
    MainMenu,
    Dialogue,
    Settings,
    Save,
    Load,
    History,
    Help,
    Gallery,
    Flowchart,
    MusicRoom,
    VideoCutscene,
    Launcher,
}

impl ActiveScreen {
    pub fn as_str(&self) -> &'static str {
        match self {
            ActiveScreen::MainMenu => "main_menu",
            ActiveScreen::Dialogue => "dialogue",
            ActiveScreen::Settings => "settings",
            ActiveScreen::Save => "save",
            ActiveScreen::Load => "load",
            ActiveScreen::History => "history",
            ActiveScreen::Help => "help",
            ActiveScreen::Gallery => "gallery",
            ActiveScreen::Flowchart => "flowchart",
            ActiveScreen::MusicRoom => "music_room",
            ActiveScreen::VideoCutscene => "video_cutscene",
            ActiveScreen::Launcher => "launcher",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlowchartNodeKind {
    Chapter,
    #[default]
    Branch,
    Option,
    Merge,
    Ending,
}

fn default_flowchart_layout() -> String {
    "graph".into()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowchartChapterOption {
    pub id: String,
    pub label: String,
    #[serde(default = "default_flowchart_layout")]
    pub layout: String,
    #[serde(default)]
    pub macro_tag: String,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub index_padded: String,
    #[serde(default)]
    pub selected: bool,
}

pub type FlowchartChapterView = FlowchartChapterOption;

/// 未解锁流程图节点的无剧透加密占位文本（绝不暴露未玩章节/分支/结局名）。
pub const LOCKED_FLOWCHART_PLACEHOLDER: &str = "LOCKED // ----";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FlowchartNodeView {
    pub id: String,
    pub kind: FlowchartNodeKind,
    pub display_name: String,
    pub type_label: String,
    pub chapter_id: String,
    pub target_label: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub unlocked: bool,
    pub is_current: bool,
    pub clickable: bool,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub kicker: String,
    #[serde(default)]
    pub recap: String,
    #[serde(default)]
    pub node_tag: String,
    #[serde(default)]
    pub preview_kind: Option<String>,
    #[serde(default)]
    pub preview_image: Option<String>,
    #[serde(default)]
    pub preview_lines: Vec<String>,
    #[serde(default)]
    pub preview_badge: Option<String>,
    #[serde(default)]
    pub is_selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowchartEdgeView {
    pub from_id: String,
    pub to_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowchartState {
    #[serde(default = "default_flowchart_chapter")]
    pub chapter: String, // "prologue" | "chapter1" | ...
    #[serde(default)]
    pub reset_counter: u64,
    #[serde(default = "default_flowchart_unlocked_nodes")]
    pub unlocked_nodes: Vec<String>,
    #[serde(default)]
    pub chapters: Vec<FlowchartChapterOption>,
    #[serde(default)]
    pub current_node_id: Option<String>,
    #[serde(default)]
    pub nodes: Vec<FlowchartNodeView>,
    #[serde(default)]
    pub edges: Vec<FlowchartEdgeView>,
    #[serde(default = "default_flowchart_layout")]
    pub active_layout: String,
    #[serde(default)]
    pub active_macro_text: String,
    #[serde(default)]
    pub selected_node_id: Option<String>,
    #[serde(default)]
    pub selected_code: String,
    #[serde(default)]
    pub selected_state: String,
    #[serde(default)]
    pub selected_title: String,
    #[serde(default)]
    pub selected_recap: String,
    #[serde(default)]
    pub selected_can_jump: bool,
    #[serde(default)]
    pub unlocked_count: usize,
    #[serde(default)]
    pub total_count: usize,
    #[serde(default)]
    pub progress_unlocked_padded: String,
    #[serde(default)]
    pub progress_total_padded: String,
}

pub type FlowchartView = FlowchartState;

fn default_flowchart_chapter() -> String {
    "prologue".into()
}

fn default_flowchart_unlocked_nodes() -> Vec<String> {
    vec!["prologue".into()]
}

impl Default for FlowchartState {
    fn default() -> Self {
        Self {
            chapter: default_flowchart_chapter(),
            reset_counter: 0,
            unlocked_nodes: default_flowchart_unlocked_nodes(),
            chapters: Vec::new(),
            current_node_id: None,
            nodes: Vec::new(),
            edges: Vec::new(),
            active_layout: default_flowchart_layout(),
            active_macro_text: "#[cfg(arc = \"prologue\")]".into(),
            selected_node_id: None,
            selected_code: "--".into(),
            selected_state: "LOCKED".into(),
            selected_title: String::new(),
            selected_recap: String::new(),
            selected_can_jump: false,
            unlocked_count: 0,
            total_count: 0,
            progress_unlocked_padded: "00".into(),
            progress_total_padded: "00".into(),
        }
    }
}

impl FlowchartState {
    pub fn chapter_label(&self) -> String {
        if let Some(opt) = self.chapters.iter().find(|c| c.id == self.chapter) {
            return opt.label.clone();
        }
        crate::flowchart::chapter_label_for_id(&self.chapter)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphicsBackendChoice {
    Auto,
    Metal,
    Vulkan,
    Dx12,
    Opengl,
}

impl GraphicsBackendChoice {
    pub fn label(&self) -> &'static str {
        match self {
            GraphicsBackendChoice::Auto => "自动（推荐）",
            GraphicsBackendChoice::Metal => "Metal",
            GraphicsBackendChoice::Vulkan => "Vulkan",
            GraphicsBackendChoice::Dx12 => "DirectX 12",
            GraphicsBackendChoice::Opengl => "OpenGL",
        }
    }

    pub fn slug(&self) -> &'static str {
        match self {
            GraphicsBackendChoice::Auto => "auto",
            GraphicsBackendChoice::Metal => "metal",
            GraphicsBackendChoice::Vulkan => "vulkan",
            GraphicsBackendChoice::Dx12 => "dx12",
            GraphicsBackendChoice::Opengl => "opengl",
        }
    }

    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "metal" => Self::Metal,
            "vulkan" | "vk" => Self::Vulkan,
            "dx12" | "d3d12" => Self::Dx12,
            "opengl" | "gl" => Self::Opengl,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NvlEntry {
    pub who: String,
    #[serde(default)]
    pub speaker_id: String,
    pub who_color: String,
    pub text: String,
    #[serde(default)]
    pub rich_text: String,
    pub visible_chars: usize,
    pub is_current: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DialogueState {
    #[serde(default)]
    pub visible: bool,
    pub speaker: String,
    #[serde(default)]
    pub speaker_id: String,
    pub speaker_color: String,
    pub text: String,
    pub full_text: String,
    /// 已解析语言但保留 `[size=...]` 标记的富文本串（供 `saki_ui_native` 做局部字号缩放排版）。
    #[serde(default)]
    pub rich_text: String,
    pub visible_chars: usize,
    pub typewriter_done: bool,
    pub is_read: bool,
    pub nvl_mode: Option<String>,
    pub nvl_entries: Vec<NvlEntry>,
    /// `nvl2` / `nvl6` 块预扫描得到的全部完整台词，供第一句起即按最终整块高度垂直居中（不跳动）。
    #[serde(default)]
    pub nvl_expected_lines: Vec<String>,
    #[serde(default)]
    pub nvl_expected_line_count: usize,
    pub web_text: Option<String>,
    pub web_text_preset: Option<String>,
    #[serde(default)]
    pub web_text_duration: f32,
    #[serde(default)]
    pub web_text_elapsed: f32,
    #[serde(default)]
    pub dialogue_shake_nonce: u64,
    #[serde(default)]
    pub nvl_float_seed: u64,
    pub hidden: bool,
    pub auto_mode: bool,
    pub skip_mode: bool,
    pub can_rollback: bool,
    /// 对话框等待指示箭头样式（`true` = 默认右箭头，常用于旁白/系统角色；`false` = 循环箭头，常用于一般角色；可通过 `dialogue_speaker_styles` 覆写）。
    #[serde(default = "default_true")]
    pub use_default_arrow: bool,
    /// 行尾非角色控制标签列表（透传 `SksSayStmt.dialogue_tags`）。
    #[serde(default)]
    pub dialogue_tags: Vec<String>,
    /// 对白播放模式：`"normal"` / `"cinematic_auto"` / `"cinematic_manual"` / `"dense_fast"` / `"knowledge_notice"`。
    #[serde(default = "default_playback_mode")]
    pub playback_mode: String,
    /// 主角实时表情标签（如 `"normal"` / `"happy"` / `"shy"`）。
    #[serde(default)]
    pub protagonist_expression: Option<String>,
    /// 次级主角表情标签（用于打字机行中自动切换表情）。
    #[serde(default)]
    pub protagonist_secondary_expression: Option<String>,
    /// 隐藏 UI 舞台缩放倍率角标是否可见（不进存档）。
    #[serde(skip)]
    pub scene_zoom_indicator_visible: bool,
    /// 隐藏 UI 舞台缩放倍率角标显示值（不进存档）。
    #[serde(skip, default = "default_zoom_one")]
    pub scene_zoom_indicator_value: f32,
    /// 隐藏 UI 舞台缩放倍率角标自动隐藏倒计时（秒，不进存档）。
    #[serde(skip)]
    pub scene_zoom_indicator_timer: f32,
}

fn default_zoom_one() -> f32 {
    1.0
}

fn default_playback_mode() -> String {
    "normal".into()
}

impl Default for DialogueState {
    fn default() -> Self {
        Self {
            visible: false,
            speaker: String::new(),
            speaker_id: String::new(),
            speaker_color: "#f2d896".into(),
            text: String::new(),
            full_text: String::new(),
            rich_text: String::new(),
            visible_chars: 0,
            typewriter_done: true,
            is_read: false,
            nvl_mode: None,
            nvl_entries: Vec::new(),
            nvl_expected_lines: Vec::new(),
            nvl_expected_line_count: 0,
            web_text: None,
            web_text_preset: None,
            web_text_duration: 0.0,
            web_text_elapsed: 0.0,
            dialogue_shake_nonce: 0,
            nvl_float_seed: 0,
            hidden: false,
            auto_mode: false,
            skip_mode: false,
            can_rollback: false,
            use_default_arrow: true,
            dialogue_tags: Vec::new(),
            playback_mode: default_playback_mode(),
            protagonist_expression: None,
            protagonist_secondary_expression: None,
            scene_zoom_indicator_visible: false,
            scene_zoom_indicator_value: 1.0,
            scene_zoom_indicator_timer: 0.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChoiceItem {
    pub index: usize,
    pub caption: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub index: usize,
    pub speaker: String,
    pub text: String,
    pub voice: Option<String>,
    pub can_jump: bool,
    #[serde(default)]
    pub time_label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveSlotInfo {
    pub slot_id: String,
    pub page: usize,
    pub index_in_page: usize,
    pub exists: bool,
    pub save_name: String,
    pub excerpt: String,
    pub timestamp: String,
    pub thumbnail_path: Option<String>,
    /// 从 `.save` ZIP 中提取的 `screenshot.png` 原始字节（按内容哈希键上传 GPU，避免磁盘临时文件且覆盖存档即时刷新）。
    #[serde(skip)]
    pub thumbnail_png: Option<Vec<u8>>,
    pub is_legacy: bool,
    #[serde(default)]
    pub is_locked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingsState {
    pub mouse_wheel_mode: String, // "history" | "rollback"
    pub fullscreen: bool,
    pub mouse_parallax: bool,
    pub dialogue_background: bool,
    pub typewriter_blur: bool,
    pub text_cps: f32,            // 0 或 200 = 瞬间, 10..=200 字/秒
    #[serde(default = "default_dialog_opacity")]
    pub dialog_opacity: f32,      // 0.3..=1.0，默认 0.9
    #[serde(default = "default_true")]
    pub punctuation_pause: bool,  // 默认 true
    pub auto_forward_enabled: bool,
    pub auto_forward_time: f32,   // 0.5..=30 秒（默认 1.5 秒，对齐原版 AutoPlayManager）
    pub skip_after_choices: bool,
    pub skip_unseen: bool,
    pub master_volume: f32,
    pub music_volume: f32,
    pub sound_volume: f32,
    pub voice_volume: f32,
    pub voice_sustain: bool,
    pub wait_voice: bool,
    pub all_muted: bool,
    pub graphics_backend: GraphicsBackendChoice,
    pub active_backend_name: String,
    pub supported_backends: Vec<GraphicsBackendChoice>,
    pub backend_restart_pending: bool,
    pub settings_tab: String,
    pub help_tab: String,
    /// 当前剧本显示语言标签（`zhs` / `zhc` / `en` / `jp` / `ko`）。
    #[serde(default = "default_script_lang")]
    pub script_language: String,
    /// 项目配置的默认回退脚本语言（来自 `configs/configs.sks` 的 `script_default_language`）。
    #[serde(default = "default_script_lang")]
    pub default_script_language: String,
    /// 对话文字字体（`source_han_sans` | `chill_jinshu`）。
    #[serde(default = "default_dialogue_font")]
    pub dialogue_font: String,
    /// 菜单页面显示范围模式（`fullscreen` | `windowed`）。
    #[serde(default = "default_menu_display_mode")]
    pub menu_display_mode: String,
    /// 固定画面比例（`16:9` | `16:10` | `5:4`）。
    #[serde(default = "default_aspect_ratio")]
    pub aspect_ratio: String,
    /// 快进按钮模式（`read` | `force`）。
    #[serde(default = "default_fast_forward_mode")]
    pub fast_forward_mode: String,
    /// 说话人擦除显示动画开关。
    #[serde(default = "default_true")]
    pub speaker_animation: bool,
    /// 自动隐藏快捷菜单开关。
    #[serde(default)]
    pub auto_hide_quick_menu: bool,
    /// 背景音乐开关（false 时静音 BGM）。
    #[serde(default = "default_true")]
    pub music_enabled: bool,
    /// 开发者 FPS 显示开关。
    #[serde(default)]
    pub show_fps: bool,
    /// 开发者文件日志开关。
    #[serde(default)]
    pub file_logging: bool,
    /// 角色独立语音音量（key 为角色 ID，未配置的默认 1.0）。
    #[serde(default)]
    pub char_voice_volumes: BTreeMap<String, f32>,
}

impl SettingsState {
    pub fn char_voice_volume(&self, id: &str) -> f32 {
        let key = id.trim().to_ascii_lowercase();
        let key = key.strip_prefix("voice_").unwrap_or(&key);
        self.char_voice_volumes
            .get(key)
            .copied()
            .unwrap_or(1.0)
            .clamp(0.0, 1.0)
    }

    pub fn set_char_voice_volume(&mut self, id: &str, value: f32) {
        let key = id.trim().to_ascii_lowercase();
        let key = key.strip_prefix("voice_").unwrap_or(&key);
        if !key.is_empty() {
            self.char_voice_volumes
                .insert(key.to_string(), value.clamp(0.0, 1.0));
        }
    }
}

fn default_script_lang() -> String {
    "zhs".into()
}

fn default_dialogue_font() -> String {
    "source_han_sans".into()
}

fn default_menu_display_mode() -> String {
    "fullscreen".into()
}

fn default_aspect_ratio() -> String {
    "16:9".into()
}

fn default_fast_forward_mode() -> String {
    "read".into()
}

fn default_dialog_opacity() -> f32 {
    0.9
}

fn default_true() -> bool {
    true
}

impl Default for SettingsState {
    fn default() -> Self {
        Self {
            mouse_wheel_mode: "rollback".into(),
            fullscreen: false,
            mouse_parallax: true,
            dialogue_background: true,
            typewriter_blur: true,
            text_cps: 50.0,
            dialog_opacity: 0.9,
            punctuation_pause: true,
            auto_forward_enabled: false,
            auto_forward_time: 1.5,
            skip_after_choices: false,
            skip_unseen: false,
            master_volume: 1.0,
            music_volume: 0.8,
            sound_volume: 1.0,
            voice_volume: 1.0,
            voice_sustain: false,
            wait_voice: true,
            all_muted: false,
            graphics_backend: GraphicsBackendChoice::Auto,
            active_backend_name: "Metal".into(),
            supported_backends: vec![GraphicsBackendChoice::Metal],
            backend_restart_pending: false,
            settings_tab: "system".into(),
            help_tab: "controls".into(),
            script_language: "zhs".into(),
            default_script_language: "zhs".into(),
            dialogue_font: "source_han_sans".into(),
            menu_display_mode: "fullscreen".into(),
            aspect_ratio: "16:9".into(),
            fast_forward_mode: "read".into(),
            speaker_animation: true,
            auto_hide_quick_menu: false,
            music_enabled: true,
            show_fps: false,
            file_logging: false,
            char_voice_volumes: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConfirmModal {
    #[serde(default)]
    pub title: String,
    pub message: String,
    #[serde(default)]
    pub detail: String,
    pub confirm_action: String,
}

pub type ConfirmState = ConfirmModal;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiSoundKind {
    Button,
    Hover,
    Switch,
    Slider,
    Confirm,
    Cancel,
    Toast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplashPhase {
    Showing,
    FadingOut,
    Leaving,
}

/// 开场工作室 Logo 状态（支持展示时长、淡入淡出、揭幕过渡与双击跳过，可通过 `ProjectConfig.splash` 配置）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudioSplashState {
    pub logo_path: String,
    pub phase: SplashPhase,
    pub elapsed: f32,
    pub fade_duration: f32,
    pub fade_start_alpha: f32,
    pub logo_alpha: f32,
    pub bg_alpha: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScriptCanvasView {
    pub id: String,
    pub elapsed: f32,
    pub duration: f32,
    pub progress: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToastNotice {
    pub message: String,
    pub remaining_secs: f32,
}

/// 每一帧推送给原生 UI 层与开发预览沙盒的完整状态快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiState {
    pub game_title: String,
    pub chapter_title: String,
    pub screen: ActiveScreen,
    pub return_screen: ActiveScreen,
    pub in_game: bool,
    pub has_continue_save: bool,
    pub dialogue: DialogueState,
    pub choices: Vec<ChoiceItem>,
    pub history: Vec<HistoryEntry>,
    /// 回顾页筛选模式：`"all"`（默认，全部记录）| `"dialogue"`（仅看对白）。
    #[serde(default = "default_history_filter")]
    pub history_filter: String,
    pub save_page: usize,
    /// 存读档总页数（默认 5，供 `save.total_pages_padded` / `save.page_counter` 展示）。
    #[serde(default = "default_save_total_pages")]
    pub save_total_pages: usize,
    pub save_slots: Vec<SaveSlotInfo>,
    pub settings: SettingsState,
    /// 设置页打字机预览示例台词（由 `ProjectConfig.preview_samples` 注入）。
    #[serde(default)]
    pub preview_samples: Vec<String>,
    /// 设置页打字机预览重播序号（点击「重播试看」时递增，触发渲染器切换下一句并从第 0 字重播）。
    #[serde(default)]
    pub preview_replay_seq: u64,
    pub confirm: Option<ConfirmModal>,
    pub toast: Option<ToastNotice>,
    #[serde(default)]
    pub splash: Option<StudioSplashState>,
    #[serde(default)]
    pub script_canvas: Option<ScriptCanvasView>,
    pub video_playing: bool,
    #[serde(default)]
    pub video_skip_hint: Option<String>,
    #[serde(default)]
    pub main_menu_theme_unlocked: bool,
    #[serde(default)]
    pub main_menu_theme_light: bool,
    #[serde(default)]
    pub gallery: GalleryState,
    #[serde(default)]
    pub flowchart: FlowchartState,
    /// 启动器或游戏自定义扩展键值（供 `data-saki-bind="custom.<key>"` 读取）
    pub custom: BTreeMap<String, String>,
    pub custom_bools: BTreeMap<String, bool>,
    /// `.sks` 脚本项目标记（用于区分 SKS 存档网格/鉴赏交互布局与 RPY 默认布局）
    #[serde(default)]
    pub is_sks_project: bool,
    /// 项目级对话说话人样式配置（由 `ProjectConfig.dialogue_speaker_styles` 注入）
    #[serde(skip)]
    pub speaker_styles: BTreeMap<String, saki_assets::DialogueSpeakerStyleConfig>,
    /// 当前脚本布尔变量快照（由 `GameVm` 同步，供条件对话样式规则求值）
    #[serde(skip)]
    pub script_bool_vars: BTreeMap<String, bool>,
    /// 当前所在脚本 `label`（由 `GameVm` 同步，供条件对话样式规则求值）
    #[serde(skip)]
    pub current_label: Option<String>,
    /// 通用扩展运行时 UI 真值状态（启用像素界面或扩展配置的项目为 `Some`，标准项目为 `None`）
    #[serde(default)]
    pub extended: Option<ExtendedUiState>,
    /// 原生 UI 切屏转场风格（透传 `ProjectConfig.ui_transition`，如 `"matrix_wipe"`）
    #[serde(default)]
    pub ui_transition: Option<String>,
}

fn default_history_filter() -> String {
    "all".into()
}

fn default_save_total_pages() -> usize {
    5
}

fn normalize_backend_upper(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "directx 12" | "directx12" | "d3d12" | "dx12" => "DX12".to_string(),
        "opengl" | "gl" => "OPENGL".to_string(),
        "vulkan" | "vk" => "VULKAN".to_string(),
        "metal" => "METAL".to_string(),
        "" => "AUTO".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            game_title: String::new(),
            chapter_title: "第一章".into(),
            screen: ActiveScreen::MainMenu,
            return_screen: ActiveScreen::MainMenu,
            in_game: false,
            has_continue_save: false,
            dialogue: DialogueState::default(),
            choices: Vec::new(),
            history: Vec::new(),
            history_filter: default_history_filter(),
            save_page: 1,
            save_total_pages: default_save_total_pages(),
            save_slots: Vec::new(),
            settings: SettingsState::default(),
            preview_samples: Vec::new(),
            preview_replay_seq: 0,
            confirm: None,
            toast: None,
            splash: None,
            script_canvas: None,
            video_playing: false,
            video_skip_hint: None,
            main_menu_theme_unlocked: false,
            main_menu_theme_light: false,
            gallery: GalleryState::default(),
            flowchart: FlowchartState::default(),
            custom: BTreeMap::new(),
            custom_bools: BTreeMap::new(),
            is_sks_project: false,
            speaker_styles: BTreeMap::new(),
            script_bool_vars: BTreeMap::new(),
            current_label: None,
            extended: None,
            ui_transition: None,
        }
    }
}

impl UiState {
    /// 开场工作室 Logo 处于显示或淡出阶段时拦截底层主菜单交互（进入 `Leaving` 揭幕后即放开交互）。
    pub fn is_splash_blocking(&self) -> bool {
        self.splash
            .as_ref()
            .is_some_and(|s| matches!(s.phase, SplashPhase::Showing | SplashPhase::FadingOut))
    }

    /// 生成供 `saki_cli ui-dev` 实时预览沙盒使用的演示状态（含中文对白、存档位、历史记录）。
    pub fn sample_mock() -> Self {
        let mut s = Self::default();
        s.game_title = "示例作品 · 第一章".into();
        s.chapter_title = "第一章".into();
        s.has_continue_save = true;
        s.dialogue = DialogueState {
            visible: true,
            speaker: "主角".into(),
            speaker_id: "heroine".into(),
            speaker_color: "#f2d896".into(),
            text: "欢迎使用 SakiEngine2 视觉小说引擎，这是一段界面预览对白。".into(),
            full_text: "欢迎使用 SakiEngine2 视觉小说引擎，这是一段界面预览对白。".into(),
            rich_text: "欢迎使用 SakiEngine2 视觉小说引擎，这是一段界面预览对白。".into(),
            visible_chars: 32,
            typewriter_done: true,
            is_read: true,
            nvl_mode: None,
            nvl_entries: vec![
                NvlEntry {
                    who: "主角".into(),
                    speaker_id: "heroine".into(),
                    who_color: "#f2d896".into(),
                    text: "欢迎使用 SakiEngine2 视觉小说引擎。".into(),
                    rich_text: "欢迎使用 SakiEngine2 视觉小说引擎。".into(),
                    visible_chars: 20,
                    is_current: false,
                },
                NvlEntry {
                    who: "主角".into(),
                    speaker_id: "heroine".into(),
                    who_color: "#f2d896".into(),
                    text: "这是一段界面预览对白。".into(),
                    rich_text: "这是一段界面预览对白。".into(),
                    visible_chars: 11,
                    is_current: true,
                },
            ],
            nvl_expected_lines: vec![
                "欢迎使用 SakiEngine2 视觉小说引擎。".into(),
                "这是一段界面预览对白。".into(),
            ],
            nvl_expected_line_count: 2,
            web_text: None,
            web_text_preset: None,
            web_text_duration: 0.0,
            web_text_elapsed: 0.0,
            dialogue_shake_nonce: 0,
            nvl_float_seed: 0,
            hidden: false,
            auto_mode: false,
            skip_mode: false,
            can_rollback: true,
            use_default_arrow: compute_use_default_arrow("heroine", "主角"),
            dialogue_tags: Vec::new(),
            playback_mode: default_playback_mode(),
            protagonist_expression: None,
            protagonist_secondary_expression: None,
            scene_zoom_indicator_visible: false,
            scene_zoom_indicator_value: 1.0,
            scene_zoom_indicator_timer: 0.0,
        };
        s.history = vec![
            HistoryEntry {
                index: 0,
                speaker: "".into(),
                text: "清晨的微风拂过窗台，新的故事即将开始。".into(),
                voice: None,
                can_jump: true,
                time_label: "1分钟前".into(),
            },
            HistoryEntry {
                index: 1,
                speaker: "主角".into(),
                text: "欢迎使用 SakiEngine2 视觉小说引擎，这是一段界面预览对白。".into(),
                voice: Some("assets/voice/sample_001.ogg".into()),
                can_jump: true,
                time_label: "刚刚".into(),
            },
        ];
        s.save_slots = (1..=6)
            .map(|i| SaveSlotInfo {
                slot_id: format!("1-{i}"),
                page: 1,
                index_in_page: i,
                exists: i <= 2,
                save_name: if i == 1 {
                    "第一章 · 序幕".into()
                } else if i == 2 {
                    "第一章 · 教室".into()
                } else {
                    "空档位".into()
                },
                excerpt: if i == 1 {
                    "清晨的微风拂过窗台，新的故事即将开始……".into()
                } else if i == 2 {
                    "欢迎使用 SakiEngine2 视觉小说引擎，这是一段界面预览对白。".into()
                } else {
                    "点击保存当前进度".into()
                },
                timestamp: if i <= 2 {
                    "2026-11-20 00:30".into()
                } else {
                    String::new()
                },
                thumbnail_path: None,
                thumbnail_png: None,
                is_legacy: false,
                is_locked: false,
            })
            .collect();
        s
    }

    /// 按当前 `history_filter` 计算筛选后的回顾条数。
    pub fn filtered_history_count(&self) -> usize {
        if self.history_filter == "dialogue" {
            self.history
                .iter()
                .filter(|h| !h.speaker.trim().is_empty())
                .count()
        } else {
            self.history.len()
        }
    }

    /// 编译期契约白名单：判断某个 `data-saki-bind` 路径是否合法。
    pub fn is_valid_bind_path(path: &str) -> bool {
        if path.starts_with("custom.") || path.starts_with("gallery.") {
            return path.split_once('.').is_some_and(|(_, r)| !r.is_empty());
        }
        matches!(
            path,
            "game.title"
                | "game.chapter"
                | "screen"
                | "in_game"
                | "has_continue_save"
                | "main_menu.theme_unlocked"
                | "main_menu.is_light"
                | "main_menu.is_dark"
                | "dialogue.visible"
                | "dialogue.speaker"
                | "dialogue.binary_id"
                | "dialogue.text"
                | "dialogue.rich_text"
                | "dialogue.is_read"
                | "dialogue.is_unread"
                | "dialogue.has_speaker"
                | "dialogue.is_nvl"
                | "dialogue.is_nvl_veil"
                | "dialogue.is_nvl2"
                | "dialogue.is_nvln"
                | "dialogue.is_nvlm"
                | "dialogue.is_nvl_float"
                | "dialogue.is_adv"
                | "dialogue.show_bg"
                | "dialogue.show_cue"
                | "dialogue.nvl_mode"
                | "dialogue.web_text"
                | "dialogue.auto_mode"
                | "dialogue.skip_mode"
                | "dialogue.can_rollback"
                | "dialogue.hidden"
                | "dialogue.use_default_arrow"
                | "flowchart.chapter"
                | "flowchart.chapter_label"
                | "flowchart.reset_counter"
                | "flowchart.active_layout"
                | "flowchart.active_macro_text"
                | "flowchart.selected_node_id"
                | "flowchart.selected_code"
                | "flowchart.selected_state"
                | "flowchart.selected_title"
                | "flowchart.selected_recap"
                | "flowchart.selected_can_jump"
                | "flowchart.unlocked_count"
                | "flowchart.total_count"
                | "flowchart.progress_unlocked_padded"
                | "flowchart.progress_total_padded"
                | "flowchart.progress_label"
                | "choices.visible"
                | "confirm.visible"
                | "confirm.title"
                | "confirm.message"
                | "confirm.detail"
                | "confirm.has_detail"
                | "toast.visible"
                | "toast.message"
                | "save.page"
                | "save.page_label"
                | "save.page_padded"
                | "save.total_pages_padded"
                | "save.page_counter"
                | "save.eyebrow"
                | "save.mode_title"
                | "save.footer_hint"
                | "history.count_label"
                | "history.filter"
                | "history.is_all"
                | "history.is_dialogue"
                | "history.filtered_count_padded"
                | "history.entries_label"
                | "history.macro_text"
                | "settings.mouse_wheel_mode"
                | "settings.fullscreen"
                | "settings.mouse_parallax"
                | "settings.dialogue_background"
                | "settings.typewriter_blur"
                | "settings.text_cps"
                | "settings.text_cps_short"
                | "settings.text_speed_short"
                | "settings.text_cps_num"
                | "settings.dialog_opacity"
                | "settings.dialog_opacity_label"
                | "settings.dialog_opacity_num"
                | "settings.punctuation_pause"
                | "settings.punct_pause_label"
                | "settings.preview_telemetry"
                | "settings.auto_forward_enabled"
                | "settings.auto_forward_time"
                | "settings.auto_forward_time_short"
                | "settings.auto_speed_short"
                | "settings.auto_forward_num"
                | "settings.skip_after_choices"
                | "settings.skip_unseen"
                | "settings.master_volume"
                | "settings.music_volume"
                | "settings.sound_volume"
                | "settings.voice_volume"
                | "settings.master_volume_num"
                | "settings.music_volume_num"
                | "settings.sound_volume_num"
                | "settings.voice_volume_num"
                | "settings.voice_sustain"
                | "settings.wait_voice"
                | "settings.all_muted"
                | "settings.not_all_muted"
                | "settings.audio_bus_status"
                | "settings.display_mode_short"
                | "settings.display_mode_tag"
                | "settings.graphics_backend"
                | "settings.active_backend_name"
                | "settings.active_backend_upper"
                | "settings.backend_tag"
                | "settings.backend_active_label"
                | "settings.has_backend_switch"
                | "settings.supports_metal"
                | "settings.supports_vulkan"
                | "settings.supports_dx12"
                | "settings.supports_opengl"
                | "settings.backend_is_auto"
                | "settings.backend_is_metal"
                | "settings.backend_is_vulkan"
                | "settings.backend_is_dx12"
                | "settings.backend_is_opengl"
                | "settings.backend_restart_pending"
                | "settings.tab"
                | "settings.help_tab"
                | "settings.script_language"
                | "settings.script_language_label"
                | "settings.mouse_wheel_mode_label"
                | "settings.dialogue_font"
                | "settings.dialogue_font_label"
                | "settings.menu_display_mode"
                | "settings.menu_display_mode_label"
                | "settings.aspect_ratio"
                | "settings.resolution_by_aspect"
                | "settings.parallax_tag"
                | "settings.fps_hud_tag"
                | "settings.fast_forward_mode"
                | "settings.fast_forward_mode_label"
                | "settings.speaker_animation"
                | "settings.auto_hide_quick_menu"
                | "settings.music_enabled"
                | "settings.show_fps"
                | "settings.file_logging"
                | "canvas.active"
                | "canvas.id"
                | "video.playing"
                | "video.skip_hint"
                | "video.has_skip_hint"
        ) || path.starts_with("settings.char_voice_")
    }

    pub fn resolve_string(&self, path: &str) -> String {
        if let Some(key) = path.strip_prefix("custom.") {
            if let Some(v) = self.custom.get(key) {
                return v.clone();
            }
            if let Some(cid) = key.strip_prefix("voice_") {
                return format!(
                    "{}%",
                    (self.settings.char_voice_volume(cid) * 100.0).round() as i32
                );
            }
            return match key {
                "flowchart_chapter" => self.flowchart.chapter_label().to_string(),
                _ => String::new(),
            };
        }
        if let Some(gkey) = path.strip_prefix("gallery.") {
            let g = &self.gallery;
            return match gkey {
                "tab" => g.tab.clone(),
                "footer_hint" => {
                    if self.is_sks_project {
                        match g.tab.as_str() {
                            "characters" => {
                                let expr_total: usize =
                                    g.catalog.characters.iter().map(|c| c.expressions.len()).sum();
                                format!(
                                    "{} 角色立绘  •  {} 个差分",
                                    g.catalog.characters.len(),
                                    expr_total
                                )
                            }
                            "stickers" => format!(
                                "{} 表情包  •  GIF",
                                g.catalog.stickers.len()
                            ),
                            "cgs" => {
                                let diff_total: usize = g
                                    .catalog
                                    .cgs
                                    .iter()
                                    .map(|c| c.variants.len().max(1))
                                    .sum();
                                format!(
                                    "{} CG  •  {} 个差分",
                                    g.catalog.cgs.len(),
                                    diff_total
                                )
                            }
                            "backgrounds" => format!(
                                "{} 背景  •  {} 个差分",
                                g.catalog.backgrounds.len(),
                                g.total_background_variants()
                            ),
                            "music" => format!(
                                "{} 音乐",
                                g.catalog.music.len()
                            ),
                            "films" => format!(
                                "{} 影片",
                                g.catalog.films.len()
                            ),
                            _ => {
                                if self.game_title.is_empty() {
                                    "鉴赏档案".into()
                                } else {
                                    format!("《{}》鉴赏档案", self.game_title)
                                }
                            }
                        }
                    } else {
                        match g.tab.as_str() {
                            "characters" => "滚轮缩放 · 拖动位置 · 双击复原".into(),
                            "cgs" => "点击全屏预览 · 右键隐藏 UI 后滚轮缩放 · ← → 切差分".into(),
                            "music" => "点击曲目聆听 · 拖动进度条跳转 · 支持音色切换".into(),
                            "films" => "选择影片播放 · 支持拖动进度 · Esc 关闭预览".into(),
                            _ => "选择一份记忆，重新靠近。".into(),
                        }
                    }
                }
                "char_pose" => g
                    .active_character()
                    .map(|c| c.title.clone())
                    .unwrap_or_default(),
                "char_outfit" => g
                    .active_character()
                    .and_then(|c| c.outfits.get(g.char_outfit).or_else(|| c.outfits.first()))
                    .map(|o| o.title.clone())
                    .unwrap_or_default(),
                "char_expression" => {
                    if let Some(ch) = g.active_character() {
                        let expr_title = ch
                            .expressions
                            .get(g.char_expression)
                            .or_else(|| ch.expressions.first())
                            .map(|e| e.title.as_str())
                            .unwrap_or_default();
                        if self.is_sks_project {
                            let pose_title = ch
                                .outfits
                                .get(g.char_outfit)
                                .or_else(|| ch.outfits.first())
                                .map(|o| o.title.as_str())
                                .unwrap_or_default();
                            if !pose_title.is_empty() && !expr_title.is_empty() {
                                format!("{pose_title} · {expr_title}")
                            } else {
                                expr_title.to_string()
                            }
                        } else {
                            expr_title.to_string()
                        }
                    } else {
                        String::new()
                    }
                }
                "char_time" => g.char_time.clone(),
                "char_scene" => g
                    .char_scene
                    .and_then(|i| g.catalog.scenes.get(i))
                    .map(|s| s.title.clone())
                    .unwrap_or_else(|| "无场景 · 纯色背景".into()),
                "char_scene_variant" => g
                    .active_character_scene_variant()
                    .map(|v| v.title.clone())
                    .unwrap_or_else(|| "默认".into()),
                "char_scene_blur_label" => format!("{}%", g.char_scene_blur.round() as i32),
                "char_scene_blur_style_label" => {
                    if g.char_scene_blur_style == "frosted" {
                        "压花玻璃".into()
                    } else {
                        "高斯模糊".into()
                    }
                }
                "char_zoom_pct" => format!("{}%", (g.char_zoom * 100.0).round() as i32),
                "viewer_zoom_pct" => {
                    format!("{}%", ((g.char_zoom * g.viewer_zoom) * 100.0).round() as i32)
                }
                "char_motion" => match g.char_motion.as_str() {
                    "vertical" => "上下晃动".into(),
                    "horizontal" => "左右晃动".into(),
                    "breath" => "轻轻呼吸".into(),
                    _ => "静止".into(),
                },
                "char_detail" => g
                    .active_character()
                    .and_then(|c| c.details.iter().find(|d| d.id == g.char_detail))
                    .map(|d| d.title.clone())
                    .unwrap_or_else(|| "默认".into()),
                "char_distance_label" => {
                    if g.char_zoom > 1.05 {
                        "全身视图".into()
                    } else {
                        "近景视图".into()
                    }
                }
                "cg_count_label" => {
                    let avail = g
                        .catalog
                        .cgs
                        .iter()
                        .filter(|c| !c.locked && !c.base.is_empty())
                        .count();
                    format!("{avail:02} / {} 组画面", g.catalog.cgs.len())
                }
                "cg_page_label" => {
                    let total = ((g.catalog.cgs.len().max(1) - 1) / GalleryState::PAGE_SIZE) + 1;
                    format!("第 {} / {total} 页", g.cg_page + 1)
                }
                "cg_range_label" => {
                    let count = g.catalog.cgs.len();
                    let start = g.cg_page * GalleryState::PAGE_SIZE;
                    let end = (start + GalleryState::PAGE_SIZE).min(count);
                    format!("ARCHIVE / {}–{}  共 {count} 组", if count > 0 { start + 1 } else { 0 }, end)
                }
                "music_summary" => {
                    let mins = (g.catalog.music.iter().map(|m| m.duration).sum::<f32>() / 60.0).round() as u32;
                    format!("{} 首曲目 · 约 {mins} 分钟", g.catalog.music.len())
                }
                "music_filter" => g.music_filter.clone(),
                "music_track_title" => g
                    .active_music_entry()
                    .map(|t| t.title.clone())
                    .unwrap_or_else(|| "选择一首音乐".into()),
                "music_track_subtitle" | "track_subtitle" => {
                    if self.is_sks_project {
                        g.active_music_entry()
                            .map(|entry| entry.id.clone())
                            .unwrap_or_default()
                    } else {
                        g.active_music_path_and_label()
                            .map(|(_, sub, _)| sub)
                            .unwrap_or_else(|| {
                                if self.game_title.is_empty() {
                                    "SOUNDTRACK".into()
                                } else {
                                    self.game_title.clone()
                                }
                            })
                    }
                }
                "music_mix_label" => g
                    .active_music_entry()
                    .and_then(|t| t.mixes.get(g.music_mix))
                    .map(|m| format!("音色：{}", m.label))
                    .unwrap_or_default(),
                "music_time" => GalleryState::format_time(g.music_position),
                "music_duration" => GalleryState::format_time(g.music_duration),
                "music_play_label" => if g.music_playing { "暂停".into() } else { "播放".into() },
                "music_repeat_label" => match g.music_repeat.as_str() {
                    "one" => "单曲循环".into(),
                    "off" => "顺序播放".into(),
                    _ => "列表循环".into(),
                },
                "film_count_label" => format!("{} 段影像", g.catalog.films.len()),
                "film_time" => GalleryState::format_time(g.film_position),
                "film_duration" => GalleryState::format_time(g.film_duration),
                "film_play_label" => if g.film_playing { "暂停".into() } else { "播放".into() },
                "viewer_title" => match g.viewer_kind.as_deref() {
                    Some("cg") => g
                        .active_viewer_cg()
                        .map(|c| c.title.clone())
                        .unwrap_or_default(),
                    Some("portrait") => {
                        if self.is_sks_project {
                            g.active_character()
                                .map(|c| format!("{} · 角色立绘", c.title))
                                .unwrap_or_else(|| "角色立绘".into())
                        } else {
                            g.active_character()
                                .map(|c| format!("{} · 立绘与场景", c.title))
                                .unwrap_or_else(|| "立绘与场景".into())
                        }
                    }
                    Some("sticker") => g
                        .active_viewer_sticker()
                        .map(|s| format!("{} (#{})", s.title, s.id))
                        .unwrap_or_default(),
                    Some("background") => g
                        .active_viewer_background()
                        .map(|b| {
                            if let Some(v) = g.active_viewer_background_variant() {
                                if b.variants.len() > 1 && v.title != b.title {
                                    format!("{} · {}", b.title, v.title)
                                } else {
                                    v.title.clone()
                                }
                            } else {
                                format!("{} · {}", b.title, b.id)
                            }
                        })
                        .unwrap_or_default(),
                    Some("film") => g
                        .catalog
                        .films
                        .get(g.viewer_index)
                        .map(|f| f.title.clone())
                        .unwrap_or_default(),
                    _ => String::new(),
                },
                "viewer_diff_label" => {
                    let total = g.active_viewer_variant_count();
                    if total > 0 {
                        let idx = g.viewer_variant % total;
                        format!("{} / {}", idx + 1, total)
                    } else {
                        String::new()
                    }
                }
                _ => String::new(),
            };
        }
        match path {
            "game.title" => self.game_title.clone(),
            "game.chapter" => self.chapter_title.clone(),
            "screen" => self.screen.as_str().to_string(),
            "dialogue.speaker" => {
                if self.dialogue.visible {
                    self.dialogue.speaker.clone()
                } else {
                    String::new()
                }
            }
            "dialogue.binary_id" => compute_dialogue_binary_id_with_context(
                &self.dialogue.speaker_id,
                &self.dialogue.speaker,
                &self.speaker_styles,
                &self.script_bool_vars,
                self.current_label.as_deref(),
            ),
            "dialogue.text" => {
                if self.dialogue.visible {
                    self.dialogue.text.clone()
                } else {
                    String::new()
                }
            }
            "dialogue.rich_text" => {
                if self.dialogue.visible {
                    self.dialogue.rich_text.clone()
                } else {
                    String::new()
                }
            }
            "dialogue.nvl_mode" => self.dialogue.nvl_mode.clone().unwrap_or_default(),
            "dialogue.web_text" => self.dialogue.web_text.clone().unwrap_or_default(),
            "confirm.title" => self
                .confirm
                .as_ref()
                .map(|c| {
                    if c.title.is_empty() {
                        "确认".to_string()
                    } else {
                        c.title.clone()
                    }
                })
                .unwrap_or_default(),
            "confirm.message" => self
                .confirm
                .as_ref()
                .map(|c| c.message.clone())
                .unwrap_or_default(),
            "confirm.detail" => self
                .confirm
                .as_ref()
                .map(|c| c.detail.clone())
                .unwrap_or_default(),
            "toast.message" => self
                .toast
                .as_ref()
                .map(|t| t.message.clone())
                .unwrap_or_default(),
            "save.page" => self.save_page.to_string(),
            "save.page_label" => format!("第 {} 页", self.save_page),
            "save.page_padded" => format!("{:02}", self.save_page),
            "save.total_pages_padded" => {
                format!("{:02}", self.save_total_pages.max(self.save_page).max(1))
            }
            "save.page_counter" => format!(
                "{:02} / {:02}",
                self.save_page,
                self.save_total_pages.max(self.save_page).max(1)
            ),
            "save.eyebrow" => {
                if self.screen == ActiveScreen::Save {
                    "SAVE ARCHIVE".into()
                } else {
                    "LOAD ARCHIVE".into()
                }
            }
            "save.mode_title" => {
                if self.is_sks_project {
                    if self.screen == ActiveScreen::Save {
                        "保存进度".into()
                    } else {
                        "读取进度".into()
                    }
                } else if self.screen == ActiveScreen::Save {
                    "存档".into()
                } else {
                    "读档".into()
                }
            }
            "save.footer_hint" => {
                if self.screen == ActiveScreen::Save {
                    "选择一个栏位以覆盖进度".into()
                } else {
                    "选择一个栏位以读取进度".into()
                }
            }
            "history.count_label" => format!("{} 段记录", self.history.len()),
            "history.filter" => self.history_filter.clone(),
            "history.filtered_count_padded" => format!("{:02}", self.filtered_history_count()),
            "history.entries_label" => format!("{:02} ENTRIES", self.filtered_history_count()),
            "history.macro_text" => {
                if self.history_filter == "dialogue" {
                    "#[cfg(filter = \"dialogue\")]".into()
                } else {
                    "#[cfg(filter = \"all\")]".into()
                }
            }
            "settings.mouse_wheel_mode" => self.settings.mouse_wheel_mode.clone(),
            "settings.master_volume" => format!("{}%", (self.settings.master_volume * 100.0).round() as i32),
            "settings.music_volume" => format!("{}%", (self.settings.music_volume * 100.0).round() as i32),
            "settings.sound_volume" => format!("{}%", (self.settings.sound_volume * 100.0).round() as i32),
            "settings.voice_volume" => format!("{}%", (self.settings.voice_volume * 100.0).round() as i32),
            "settings.master_volume_num" => format!("{}", (self.settings.master_volume * 100.0).round() as i32),
            "settings.music_volume_num" => format!("{}", (self.settings.music_volume * 100.0).round() as i32),
            "settings.sound_volume_num" => format!("{}", (self.settings.sound_volume * 100.0).round() as i32),
            "settings.voice_volume_num" => format!("{}", (self.settings.voice_volume * 100.0).round() as i32),
            "settings.text_cps" => {
                let v = self.settings.text_cps.round() as i32;
                if v <= 0 || v >= 200 {
                    "当前速度: 瞬间".into()
                } else {
                    format!("当前速度: {v} 字符/秒")
                }
            }
            "settings.text_cps_short" | "settings.text_speed_short" => {
                let v = self.settings.text_cps.round() as i32;
                if v <= 0 || v >= 200 {
                    "瞬间".into()
                } else {
                    format!("{v} cps")
                }
            }
            "settings.text_cps_num" => {
                let v = self.settings.text_cps.round() as i32;
                if v <= 0 || v >= 200 {
                    "MAX".into()
                } else {
                    v.to_string()
                }
            }
            "settings.dialog_opacity" => {
                format!("{}%", (self.settings.dialog_opacity * 100.0).round() as i32)
            }
            "settings.dialog_opacity_label" => {
                format!(
                    "当前透明度: {}%",
                    (self.settings.dialog_opacity * 100.0).round() as i32
                )
            }
            "settings.dialog_opacity_num" => {
                format!("{}", (self.settings.dialog_opacity * 100.0).round() as i32)
            }
            "settings.punct_pause_label" => {
                if self.settings.punctuation_pause {
                    "ON".into()
                } else {
                    "OFF".into()
                }
            }
            "settings.preview_telemetry" => {
                let v = self.settings.text_cps.round() as i32;
                let cps_part = if v <= 0 || v >= 200 {
                    "MAX".to_string()
                } else {
                    format!("{v} CPS")
                };
                let pause_part = if self.settings.punctuation_pause {
                    "ON"
                } else {
                    "OFF"
                };
                format!("LIVE PREVIEW · {cps_part} · PAUSE: {pause_part}")
            }
            "settings.audio_bus_status" => {
                if self.settings.all_muted {
                    "MUTED".into()
                } else {
                    "ACTIVE".into()
                }
            }
            "settings.display_mode_short" => {
                if self.settings.fullscreen {
                    "FULL".into()
                } else {
                    "WIN".into()
                }
            }
            "settings.display_mode_tag" => {
                if self.settings.fullscreen {
                    "FULLSCREEN".into()
                } else {
                    "WINDOWED".into()
                }
            }
            "settings.auto_forward_time" => {
                let v = self.settings.auto_forward_time;
                if (v - v.round()).abs() < 0.05 {
                    format!("{} 秒", v.round() as i32)
                } else {
                    format!("{:.1} 秒", v)
                }
            }
            "settings.auto_forward_time_short" | "settings.auto_speed_short" => {
                format!("{:.1} s", self.settings.auto_forward_time)
            }
            "settings.auto_forward_num" => format!("{:.1}", self.settings.auto_forward_time),
            "settings.graphics_backend" => self.settings.graphics_backend.label().into(),
            "settings.active_backend_name" => self.settings.active_backend_name.clone(),
            "settings.active_backend_upper" => {
                normalize_backend_upper(&self.settings.active_backend_name)
            }
            "settings.backend_tag" => {
                let active_upper = normalize_backend_upper(&self.settings.active_backend_name);
                format!("BACKEND: {active_upper}")
            }
            "settings.backend_active_label" => {
                let active_upper = normalize_backend_upper(&self.settings.active_backend_name);
                match self.settings.graphics_backend {
                    GraphicsBackendChoice::Auto => format!("ACTIVE :: AUTO ({active_upper})"),
                    GraphicsBackendChoice::Metal => "ACTIVE :: METAL".into(),
                    GraphicsBackendChoice::Vulkan => "ACTIVE :: VULKAN".into(),
                    GraphicsBackendChoice::Dx12 => "ACTIVE :: DX12".into(),
                    GraphicsBackendChoice::Opengl => "ACTIVE :: OPENGL".into(),
                }
            }
            "settings.tab" => self.settings.settings_tab.clone(),
            "settings.help_tab" => self.settings.help_tab.clone(),
            "settings.script_language" => self.settings.script_language.clone(),
            "settings.script_language_label" => match self.settings.script_language.as_str() {
                "zhc" => "繁體中文".into(),
                "en" => "English".into(),
                "jp" => "日本語".into(),
                "ko" => "한국어".into(),
                _ => "简体中文".into(),
            },
            "settings.mouse_wheel_mode_label" => {
                if self.settings.mouse_wheel_mode == "rollback" {
                    "回退剧情".into()
                } else {
                    "打开观看记录".into()
                }
            }
            "settings.dialogue_font" => self.settings.dialogue_font.clone(),
            "settings.dialogue_font_label" => {
                if self.settings.dialogue_font == "chill_jinshu" {
                    "寒蝉锦书宋".into()
                } else {
                    "思源黑体".into()
                }
            }
            "settings.menu_display_mode" => self.settings.menu_display_mode.clone(),
            "settings.menu_display_mode_label" => {
                if self.settings.menu_display_mode == "windowed" {
                    "窗口".into()
                } else {
                    "铺满".into()
                }
            }
            "settings.aspect_ratio" => self.settings.aspect_ratio.clone(),
            "settings.resolution_by_aspect" => match self.settings.aspect_ratio.as_str() {
                "16:10" => "1280 × 800".into(),
                "5:4" => "1280 × 1024".into(),
                _ => "1280 × 720".into(),
            },
            "settings.parallax_tag" => {
                if self.settings.mouse_parallax {
                    "PARALLAX: ON".into()
                } else {
                    "PARALLAX: OFF".into()
                }
            }
            "settings.fps_hud_tag" => {
                if self.settings.show_fps {
                    "FPS HUD: ON".into()
                } else {
                    "FPS HUD: OFF".into()
                }
            }
            "settings.fast_forward_mode" => self.settings.fast_forward_mode.clone(),
            "settings.fast_forward_mode_label" => {
                if self.settings.fast_forward_mode == "force" {
                    "强制".into()
                } else {
                    "已读".into()
                }
            }
            "flowchart.chapter" => self.flowchart.chapter.clone(),
            "flowchart.chapter_label" => self.flowchart.chapter_label().to_string(),
            "flowchart.reset_counter" => self.flowchart.reset_counter.to_string(),
            "flowchart.active_layout" => self.flowchart.active_layout.clone(),
            "flowchart.active_macro_text" => self.flowchart.active_macro_text.clone(),
            "flowchart.selected_node_id" => {
                self.flowchart.selected_node_id.clone().unwrap_or_default()
            }
            "flowchart.selected_code" => self.flowchart.selected_code.clone(),
            "flowchart.selected_state" => self.flowchart.selected_state.clone(),
            "flowchart.selected_title" => self.flowchart.selected_title.clone(),
            "flowchart.selected_recap" => self.flowchart.selected_recap.clone(),
            "flowchart.unlocked_count" => self.flowchart.unlocked_count.to_string(),
            "flowchart.total_count" => self.flowchart.total_count.to_string(),
            "flowchart.progress_unlocked_padded" => self.flowchart.progress_unlocked_padded.clone(),
            "flowchart.progress_total_padded" => self.flowchart.progress_total_padded.clone(),
            "flowchart.progress_label" => format!(
                "{} / {}",
                self.flowchart.progress_unlocked_padded, self.flowchart.progress_total_padded
            ),
            "canvas.id" => self
                .script_canvas
                .as_ref()
                .map(|c| c.id.clone())
                .unwrap_or_default(),
            "video.skip_hint" => self.video_skip_hint.clone().unwrap_or_default(),
            other => {
                if let Some(cid) = other.strip_prefix("settings.char_voice_") {
                    format!(
                        "{}%",
                        (self.settings.char_voice_volume(cid) * 100.0).round() as i32
                    )
                } else {
                    String::new()
                }
            }
        }
    }

    pub fn resolve_bool(&self, expr: &str) -> bool {
        let trimmed = expr.trim();
        if let Some(neg) = trimmed.strip_prefix('!') {
            return !self.resolve_bool(neg);
        }
        if let Some((lhs, rhs)) = trimmed.split_once("==") {
            return self.resolve_string(lhs.trim()) == rhs.trim().trim_matches('\'').trim_matches('"');
        }
        if let Some((lhs, rhs)) = trimmed.split_once("!=") {
            return self.resolve_string(lhs.trim()) != rhs.trim().trim_matches('\'').trim_matches('"');
        }
        if let Some(key) = trimmed.strip_prefix("custom.") {
            match key {
                "speaker_anim" => return self.settings.speaker_animation,
                "autohide_qm" => return self.settings.auto_hide_quick_menu,
                "music_enabled" => return self.settings.music_enabled,
                "show_fps" => return self.settings.show_fps,
                "file_log" => return self.settings.file_logging,
                "use_default_arrow" => return self.dialogue.use_default_arrow,
                _ => {}
            }
            if let Some(b) = self.custom_bools.get(key) {
                return *b;
            }
            return self.custom.get(key).is_some_and(|v| !v.is_empty() && v != "false" && v != "0");
        }
        if let Some(gkey) = trimmed.strip_prefix("gallery.") {
            let g = &self.gallery;
            return match gkey {
                "unlocked" => g.unlocked,
                "has_scene" => g.char_scene.is_some(),
                "has_scene_variants" => g
                    .char_scene
                    .and_then(|i| g.catalog.scenes.get(i))
                    .is_some_and(|s| s.variants.len() > 1),
                "is_scene_blurred" => g.char_scene.is_some() && g.char_scene_blur > 0.5,
                "blur_is_gaussian" => g.char_scene_blur_style != "frosted",
                "blur_is_frosted" => g.char_scene_blur_style == "frosted",
                "has_mixes" => g
                    .active_music_entry()
                    .is_some_and(|t| t.mixes.len() > 1),
                "extra_blush" => g.char_extras.iter().any(|e| e == "blush"),
                "extra_tears" => g.char_extras.iter().any(|e| e == "tears" || e == "tears_1"),
                "extra_tears_2" => g.char_extras.iter().any(|e| e == "tears_2"),
                "has_tears_2" => g
                    .active_character()
                    .is_some_and(|c| c.extras.iter().any(|e| e.id == "tears_2")),
                "music_playing" => g.music_playing,
                "music_shuffle" => g.music_shuffle,
                "music_repeat_active" => g.music_repeat != "off",
                "film_playing" => g.film_playing,
                "film_repeat" => g.film_repeat,
                "viewer_open" => g.viewer_kind.is_some(),
                "viewer_is_cg" => g.viewer_kind.as_deref() == Some("cg"),
                "viewer_is_portrait" => g.viewer_kind.as_deref() == Some("portrait"),
                "viewer_is_sticker" => g.viewer_kind.as_deref() == Some("sticker"),
                "viewer_is_background" => g.viewer_kind.as_deref() == Some("background"),
                "viewer_is_film" => g.viewer_kind.as_deref() == Some("film"),
                "viewer_has_variants" => {
                    matches!(g.viewer_kind.as_deref(), Some("cg" | "background"))
                        && g.active_viewer_variant_count() > 1
                }
                "viewer_ui_visible" => g.viewer_kind.is_some() && !g.viewer_ui_hidden,
                _ => false,
            };
        }
        match trimmed {
            "in_game" => self.in_game,
            "has_continue_save" => self.has_continue_save,
            "main_menu.theme_unlocked" => self.main_menu_theme_unlocked,
            "main_menu.is_light" => self.main_menu_theme_unlocked && self.main_menu_theme_light,
            "main_menu.is_dark" => !(self.main_menu_theme_unlocked && self.main_menu_theme_light),
            "dialogue.visible" => self.dialogue.visible,
            "dialogue.is_read" => self.dialogue.is_read,
            "dialogue.is_unread" => !self.dialogue.is_read,
            "dialogue.has_speaker" => {
                self.dialogue.visible && !self.dialogue.speaker.is_empty()
            }
            "dialogue.is_nvl" => {
                self.dialogue.visible
                    && self.dialogue.nvl_mode.is_some()
                    && !self.dialogue.nvl_entries.is_empty()
            }
            "dialogue.is_nvl_veil" => {
                self.dialogue.visible
                    && self.dialogue.nvl_mode.is_some()
                    && !matches!(
                        self.dialogue.nvl_mode.as_deref(),
                        Some("nvl2" | "nvl6" | "nvln" | "nvlm" | "nvl3" | "nvl4" | "nvl5")
                    )
                    && !self.dialogue.nvl_entries.is_empty()
            }
            "dialogue.is_nvl2" => {
                self.dialogue.visible
                    && matches!(
                        self.dialogue.nvl_mode.as_deref(),
                        Some("nvl2" | "nvl6" | "nvln")
                    )
                    && !self.dialogue.nvl_entries.is_empty()
            }
            "dialogue.is_nvln" => {
                self.dialogue.visible
                    && self.dialogue.nvl_mode.as_deref() == Some("nvln")
                    && !self.dialogue.nvl_entries.is_empty()
            }
            "dialogue.is_nvlm" => {
                self.dialogue.visible
                    && self.dialogue.nvl_mode.as_deref() == Some("nvlm")
                    && !self.dialogue.nvl_entries.is_empty()
            }
            "dialogue.is_nvl_float" => {
                self.dialogue.visible
                    && matches!(
                        self.dialogue.nvl_mode.as_deref(),
                        Some("nvl3" | "nvl4" | "nvl5")
                    )
                    && !self.dialogue.nvl_entries.is_empty()
            }
            "dialogue.is_adv" => self.dialogue.visible && self.dialogue.nvl_mode.is_none(),
            "dialogue.show_bg" => self.settings.dialogue_background,
            "dialogue.show_cue" => {
                self.dialogue.visible
                    && self.dialogue.typewriter_done
                    && self.dialogue.nvl_mode.is_none()
            }
            "dialogue.auto_mode" => self.dialogue.auto_mode,
            "dialogue.skip_mode" => self.dialogue.skip_mode,
            "dialogue.can_rollback" => self.dialogue.can_rollback,
            "dialogue.hidden" => self.dialogue.hidden,
            "dialogue.use_default_arrow" => self.dialogue.use_default_arrow,
            "choices.visible" => !self.choices.is_empty(),
            "confirm.visible" => self.confirm.is_some(),
            "confirm.has_detail" => self
                .confirm
                .as_ref()
                .is_some_and(|c| !c.detail.trim().is_empty()),
            "flowchart.selected_can_jump" => self.flowchart.selected_can_jump,
            "history.is_all" => self.history_filter != "dialogue",
            "history.is_dialogue" => self.history_filter == "dialogue",
            "toast.visible" => self.toast.is_some(),
            "settings.fullscreen" => self.settings.fullscreen,
            "settings.mouse_parallax" => self.settings.mouse_parallax,
            "settings.dialogue_background" => self.settings.dialogue_background,
            "settings.typewriter_blur" => self.settings.typewriter_blur,
            "settings.punctuation_pause" => self.settings.punctuation_pause,
            "settings.auto_forward_enabled" => self.settings.auto_forward_enabled,
            "settings.skip_after_choices" => self.settings.skip_after_choices,
            "settings.skip_unseen" => self.settings.skip_unseen,
            "settings.voice_sustain" => self.settings.voice_sustain,
            "settings.wait_voice" => self.settings.wait_voice,
            "settings.all_muted" => self.settings.all_muted,
            "settings.not_all_muted" => !self.settings.all_muted,
            "settings.has_backend_switch" => self.settings.supported_backends.len() > 1,
            "settings.supports_metal" => self.settings.supported_backends.contains(&GraphicsBackendChoice::Metal),
            "settings.supports_vulkan" => self.settings.supported_backends.contains(&GraphicsBackendChoice::Vulkan),
            "settings.supports_dx12" => self.settings.supported_backends.contains(&GraphicsBackendChoice::Dx12),
            "settings.supports_opengl" => self.settings.supported_backends.contains(&GraphicsBackendChoice::Opengl),
            "settings.backend_is_auto" => self.settings.graphics_backend == GraphicsBackendChoice::Auto,
            "settings.backend_is_metal" => self.settings.graphics_backend == GraphicsBackendChoice::Metal,
            "settings.backend_is_vulkan" => self.settings.graphics_backend == GraphicsBackendChoice::Vulkan,
            "settings.backend_is_dx12" => self.settings.graphics_backend == GraphicsBackendChoice::Dx12,
            "settings.backend_is_opengl" => self.settings.graphics_backend == GraphicsBackendChoice::Opengl,
            "settings.backend_restart_pending" => self.settings.backend_restart_pending,
            "settings.speaker_animation" => self.settings.speaker_animation,
            "settings.auto_hide_quick_menu" => self.settings.auto_hide_quick_menu,
            "settings.music_enabled" => self.settings.music_enabled,
            "settings.show_fps" => self.settings.show_fps,
            "settings.file_logging" => self.settings.file_logging,
            "canvas.active" => self.script_canvas.is_some(),
            "video.playing" => self.video_playing,
            "video.has_skip_hint" => self.video_skip_hint.is_some(),
            _ => false,
        }
    }

    pub fn resolve_f32(&self, path: &str) -> f32 {
        if let Some(cid) = path
            .strip_prefix("settings.char_voice_")
            .or_else(|| path.strip_prefix("custom.voice_"))
        {
            return self.settings.char_voice_volume(cid);
        }
        match path {
            "settings.master_volume" => self.settings.master_volume,
            "settings.music_volume" => self.settings.music_volume,
            "settings.sound_volume" => self.settings.sound_volume,
            "settings.voice_volume" => self.settings.voice_volume,
            "settings.text_cps" => {
                if self.settings.text_cps <= 0.5 || self.settings.text_cps >= 200.0 {
                    1.0
                } else {
                    ((self.settings.text_cps - 10.0) / 190.0).clamp(0.0, 1.0)
                }
            }
            "settings.dialog_opacity" => ((self.settings.dialog_opacity - 0.3) / 0.7).clamp(0.0, 1.0),
            "settings.auto_forward_time" => ((self.settings.auto_forward_time - 1.0) / 29.0).clamp(0.0, 1.0),
            "gallery.scene_blur" => (self.gallery.char_scene_blur / 100.0).clamp(0.0, 1.0),
            "gallery.music_seek" => {
                if self.gallery.music_duration > 0.1 {
                    (self.gallery.music_position / self.gallery.music_duration).clamp(0.0, 1.0)
                } else {
                    0.0
                }
            }
            "gallery.music_volume" => self.gallery.music_volume.clamp(0.0, 1.0),
            "gallery.film_seek" => {
                if self.gallery.film_duration > 0.1 {
                    (self.gallery.film_position / self.gallery.film_duration).clamp(0.0, 1.0)
                } else {
                    0.0
                }
            }
            "gallery.film_volume" => self.gallery.film_volume.clamp(0.0, 1.0),
            _ => 0.0,
        }
    }
}

/// UI 控件触发的强类型命令枚举（零脚本注入）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum UiCommand {
    StartGame,
    ContinueGame,
    Advance,
    Rollback,
    Choose(usize),
    ToggleAuto,
    ToggleSkip,
    SetHoldSkip(bool),
    JumpToNextChoice,
    ToggleHideUi,
    ExitHiddenUi,
    HiddenUiScroll { x: f32, y: f32, delta_y: f32 },
    HiddenUiPinch {
        x: f32,
        y: f32,
        scale_factor: f32,
        pan_dx: f32,
        pan_dy: f32,
    },
    HiddenUiDrag { dx: f32, dy: f32 },
    HiddenUiFling { vx: f32, vy: f32 },
    HiddenUiCancelFling,
    QuickSave,
    QuickLoad,
    OpenScreen(ActiveScreen),
    CloseOverlay,
    ReturnToTitle,
    RequestReturnToTitle,
    QuitGame,
    RequestQuit,
    ConfirmAccept,
    ConfirmCancel,
    SaveSlot(String),
    LoadSlot(String),
    ClickSaveSlot(String),
    MoveSaveSlot { slot_id: String, dir: String },
    ToggleLockSlot(String),
    RequestDeleteSlot(String),
    DeleteSlot(String),
    SetSavePage(usize),
    SavePageDelta(i32),
    RequestHistoryJump(usize),
    HistoryJump(usize),
    SetHistoryFilter(String),
    ReplayVoice(String),
    ReplayTypewriterPreview,
    PreviewClockShift,
    ToggleMainMenuTheme,
    SetSettingsTab(String),
    SetHelpTab(String),
    SetMouseWheelMode(String),
    RequestResetSettings,
    ResetSettings,
    SetVolume { channel: String, value: f32 },
    SetTextCps(f32),
    SetDialogOpacity(f32),
    SetPunctuationPause(bool),
    SetAutoForwardEnabled(bool),
    SetAutoForwardTime(f32),
    SetSkipAfterChoices(bool),
    SetFullscreen(bool),
    SetSkipUnseen(bool),
    SetMouseParallax(bool),
    SetDialogueBackground(bool),
    SetTypewriterBlur(bool),
    SetVoiceSustain(bool),
    SetWaitVoice(bool),
    SetAllMuted(bool),
    SetScriptLanguage(String),
    SetDialogueFont(String),
    SetMenuDisplayMode(String),
    SetAspectRatio(String),
    SetFastForwardMode(String),
    SetSpeakerAnimation(bool),
    SetAutoHideQuickMenu(bool),
    SetMusicEnabled(bool),
    SetShowFps(bool),
    SetFileLogging(bool),
    SetCharVoice { character: String, value: f32 },
    PreviewCharVoice(String),
    FlowchartSetChapter(String),
    FlowchartSelectChapter(String),
    FlowchartSelectNode(String),
    FlowchartJumpSelected,
    FlowchartRequestJump(String),
    FlowchartJumpNow(String),
    FlowchartResetView,
    RequestGraphicsBackend(GraphicsBackendChoice),
    SetGraphicsBackend(GraphicsBackendChoice),
    SkipSplash,
    SkipVideo,
    PlayOpVideo,
    // 鉴赏档案（Gallery）全套交互命令
    GallerySetTab(String),
    GallerySelectChar(String),
    GallerySelectPose(String),
    GallerySelectExpr(String),
    GalleryOpenSticker(usize),
    GalleryOpenBackground(usize),
    GalleryStepPose(i32),
    GalleryStepOutfit(i32),
    GalleryStepExpression(i32),
    GallerySetTime(String),
    GalleryStepScene(i32),
    GallerySelectScene(Option<usize>),
    GalleryStepSceneVariant(i32),
    GallerySelectSceneVariant(usize),
    GallerySetSceneBlur(f32),
    GalleryToggleSceneBlur,
    GallerySetSceneBlurStyle(String),
    GalleryToggleSceneBlurStyle,
    GalleryStepMotion(i32),
    GalleryToggleExtra(String),
    GalleryStepDetail(i32),
    GalleryToggleDistance,
    GalleryOpenPortraitFullscreen,
    GalleryResetCharacter,
    GalleryCgPageDelta(i32),
    GalleryOpenCg(usize),
    GalleryCgDiffDelta(i32),
    GalleryMusicFilter(String),
    GalleryMusicPlayTrack(usize),
    GalleryMusicPlayAll,
    GalleryMusicShuffleAll,
    GalleryMusicTogglePause,
    GalleryMusicNext,
    GalleryMusicPrev,
    GalleryMusicToggleShuffle,
    GalleryMusicCycleRepeat,
    GalleryMusicSeek(f32),
    GalleryMusicVolume(f32),
    GalleryMusicStepMix(i32),
    GalleryFilmPageDelta(i32),
    GalleryOpenFilm(usize),
    GalleryFilmTogglePause,
    GalleryFilmSeek(f32),
    GalleryFilmVolume(f32),
    GalleryFilmToggleRepeat,
    GalleryCloseViewer,
    GalleryToggleViewerUi,
    GalleryZoomCamera(f32),
    GalleryPanCamera(f32, f32),
    GalleryResetCamera,
    // 通用扩展运行时命令
    PopupConfirm,
    FullscreenTextAdvance,
    CanvasComplete,
    SetExtendedSetting { key: String, value: String },
    TriggerPopupSfx,
    SetSaveTab(String),
    TogglePlaybackLock,
    Custom { action: String, arg: Option<String> },
}

/// 校验并解析 HTML `data-saki-action="..."` 声明。
pub fn parse_ui_action(raw: &str) -> Option<UiCommand> {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix("custom:") {
        let (action, arg) = match rest.split_once(':') {
            Some((a, b)) => (a.to_string(), Some(b.to_string())),
            None => (rest.to_string(), None),
        };
        if action.is_empty() {
            return None;
        }
        return Some(UiCommand::Custom { action, arg });
    }
    if let Some(arg) = s.strip_prefix("open:") {
        let scr = match arg {
            "main_menu" => ActiveScreen::MainMenu,
            "dialogue" => ActiveScreen::Dialogue,
            "settings" => ActiveScreen::Settings,
            "save" => ActiveScreen::Save,
            "load" => ActiveScreen::Load,
            "history" => ActiveScreen::History,
            "help" => ActiveScreen::Help,
            "gallery" => ActiveScreen::Gallery,
            "flowchart" => ActiveScreen::Flowchart,
            "music_room" => ActiveScreen::MusicRoom,
            _ => return None,
        };
        return Some(UiCommand::OpenScreen(scr));
    }
    if let Some(ch) = s.strip_prefix("flowchart_chapter:") {
        let ch = ch.trim();
        if !ch.is_empty() {
            return Some(UiCommand::FlowchartSelectChapter(ch.to_string()));
        }
        return None;
    }
    if let Some(node_id) = s.strip_prefix("flowchart_select:") {
        let node_id = node_id.trim();
        if !node_id.is_empty() {
            return Some(UiCommand::FlowchartSelectNode(node_id.to_string()));
        }
        return None;
    }
    if let Some(node_id) = s.strip_prefix("flowchart_jump:") {
        let node_id = node_id.trim();
        if !node_id.is_empty() {
            return Some(UiCommand::FlowchartRequestJump(node_id.to_string()));
        }
        return None;
    }
    if let Some(label) = s.strip_prefix("flowchart_jump_now:") {
        let label = label.trim();
        if !label.is_empty() {
            return Some(UiCommand::FlowchartJumpNow(label.to_string()));
        }
        return None;
    }
    if let Some(ch) = s.strip_prefix("preview_char_voice:") {
        let ch = ch.trim();
        if !ch.is_empty() {
            return Some(UiCommand::PreviewCharVoice(ch.to_string()));
        }
        return None;
    }
    if let Some(tab) = s.strip_prefix("settings_tab:") {
        return Some(UiCommand::SetSettingsTab(tab.to_string()));
    }
    if let Some(tab) = s.strip_prefix("help_tab:") {
        return Some(UiCommand::SetHelpTab(tab.to_string()));
    }
    if let Some(mode) = s.strip_prefix("set_mouse_mode:") {
        return Some(UiCommand::SetMouseWheelMode(mode.to_string()));
    }
    if let Some(val) = s.strip_prefix("set_fullscreen:") {
        return Some(UiCommand::SetFullscreen(val == "true" || val == "fullscreen"));
    }
    if let Some(val) = s.strip_prefix("set_mouse_parallax:") {
        return Some(UiCommand::SetMouseParallax(val == "true"));
    }
    if let Some(val) = s.strip_prefix("set_dialogue_bg:") {
        return Some(UiCommand::SetDialogueBackground(val == "true"));
    }
    if let Some(val) = s.strip_prefix("set_typewriter_blur:") {
        return Some(UiCommand::SetTypewriterBlur(val == "true"));
    }
    if let Some(val) = s.strip_prefix("set_dialog_opacity:") {
        return val
            .trim()
            .parse::<f32>()
            .ok()
            .map(|v| UiCommand::SetDialogOpacity(v.clamp(0.3, 1.0)));
    }
    if let Some(val) = s.strip_prefix("set_punctuation_pause:") {
        return Some(UiCommand::SetPunctuationPause(val == "true"));
    }
    if let Some(val) = s.strip_prefix("set_auto_forward:") {
        return Some(UiCommand::SetAutoForwardEnabled(val == "true"));
    }
    if let Some(val) = s.strip_prefix("set_skip_after_choices:") {
        return Some(UiCommand::SetSkipAfterChoices(val == "true"));
    }
    if let Some(val) = s.strip_prefix("set_voice_sustain:") {
        return Some(UiCommand::SetVoiceSustain(val == "true"));
    }
    if let Some(val) = s.strip_prefix("set_wait_voice:") {
        return Some(UiCommand::SetWaitVoice(val == "true"));
    }
    if let Some(val) = s.strip_prefix("set_all_muted:") {
        return Some(UiCommand::SetAllMuted(val == "true"));
    }
    if let Some(backend) = s.strip_prefix("set_backend:") {
        return Some(UiCommand::RequestGraphicsBackend(
            GraphicsBackendChoice::from_str_loose(backend),
        ));
    }
    if let Some(backend) = s.strip_prefix("set_backend_now:") {
        return Some(UiCommand::SetGraphicsBackend(
            GraphicsBackendChoice::from_str_loose(backend),
        ));
    }
    if let Some(page) = s.strip_prefix("save_page:") {
        return page.parse::<usize>().ok().map(UiCommand::SetSavePage);
    }
    if let Some(delta) = s.strip_prefix("save_page_delta:") {
        return delta.parse::<i32>().ok().map(UiCommand::SavePageDelta);
    }
    if let Some(slot) = s.strip_prefix("click_save_slot:") {
        return Some(UiCommand::ClickSaveSlot(slot.to_string()));
    }
    if let Some(rest) = s.strip_prefix("move_save_slot:") {
        if let Some((dir, slot_id)) = rest.split_once(':') {
            let dir = dir.trim();
            let slot_id = slot_id.trim();
            if matches!(dir, "up" | "down" | "left" | "right") && !slot_id.is_empty() {
                return Some(UiCommand::MoveSaveSlot {
                    slot_id: slot_id.to_string(),
                    dir: dir.to_string(),
                });
            }
        }
        return None;
    }
    if let Some(slot) = s.strip_prefix("toggle_lock_slot:") {
        let slot = slot.trim();
        if !slot.is_empty() {
            return Some(UiCommand::ToggleLockSlot(slot.to_string()));
        }
        return None;
    }
    if let Some(slot) = s.strip_prefix("request_delete_slot:") {
        let slot = slot.trim();
        if !slot.is_empty() {
            return Some(UiCommand::RequestDeleteSlot(slot.to_string()));
        }
        return None;
    }
    if let Some(slot) = s.strip_prefix("delete_slot:") {
        let slot = slot.trim();
        if !slot.is_empty() {
            return Some(UiCommand::DeleteSlot(slot.to_string()));
        }
        return None;
    }
    if let Some(lang) = s.strip_prefix("set_script_language:") {
        return Some(UiCommand::SetScriptLanguage(lang.trim().to_string()));
    }
    if let Some(font) = s.strip_prefix("set_dialogue_font:") {
        let norm = match font.trim() {
            "chill_jinshu" | "song" => "chill_jinshu",
            "source_han_sans" | "sans" => "source_han_sans",
            _ => return None,
        };
        return Some(UiCommand::SetDialogueFont(norm.to_string()));
    }
    if let Some(mode) = s
        .strip_prefix("set_menu_display_mode:")
        .or_else(|| s.strip_prefix("set_menu_display:"))
    {
        let norm = match mode.trim() {
            "windowed" => "windowed",
            "fullscreen" => "fullscreen",
            _ => return None,
        };
        return Some(UiCommand::SetMenuDisplayMode(norm.to_string()));
    }
    if let Some(ratio) = s
        .strip_prefix("set_aspect_ratio:")
        .or_else(|| s.strip_prefix("settings_set:aspect_ratio:"))
    {
        let norm = match ratio.trim() {
            "16:9" | "16_9" => "16:9",
            "16:10" | "16_10" => "16:10",
            "5:4" | "5_4" => "5:4",
            _ => return None,
        };
        return Some(UiCommand::SetAspectRatio(norm.to_string()));
    }
    if let Some(mode) = s
        .strip_prefix("set_fast_forward_mode:")
        .or_else(|| s.strip_prefix("set_ff_mode:"))
    {
        let norm = match mode.trim() {
            "force" => "force",
            "read" => "read",
            _ => return None,
        };
        return Some(UiCommand::SetFastForwardMode(norm.to_string()));
    }
    if let Some(val) = s.strip_prefix("set_speaker_animation:") {
        return Some(UiCommand::SetSpeakerAnimation(val.trim() == "true"));
    }
    if let Some(val) = s.strip_prefix("set_auto_hide_quick_menu:") {
        return Some(UiCommand::SetAutoHideQuickMenu(val.trim() == "true"));
    }
    if let Some(val) = s.strip_prefix("set_music_enabled:") {
        return Some(UiCommand::SetMusicEnabled(val.trim() == "true"));
    }
    if let Some(val) = s.strip_prefix("set_show_fps:") {
        return Some(UiCommand::SetShowFps(val.trim() == "true"));
    }
    if let Some(val) = s.strip_prefix("set_file_logging:") {
        return Some(UiCommand::SetFileLogging(val.trim() == "true"));
    }
    if let Some(rest) = s.strip_prefix("set_char_voice:") {
        if let Some((id, val_str)) = rest.split_once(':') {
            let id = id.trim();
            if !id.is_empty() {
                if let Ok(v) = val_str.trim().parse::<f32>() {
                    return Some(UiCommand::SetCharVoice {
                        character: id.to_string(),
                        value: v.clamp(0.0, 1.0),
                    });
                }
            }
        }
        return None;
    }
    if let Some(slot) = s.strip_prefix("save_slot:") {
        return Some(UiCommand::SaveSlot(slot.to_string()));
    }
    if let Some(slot) = s.strip_prefix("load_slot:") {
        return Some(UiCommand::LoadSlot(slot.to_string()));
    }
    if let Some(idx) = s.strip_prefix("choose:") {
        return idx.parse::<usize>().ok().map(UiCommand::Choose);
    }
    if let Some(idx) = s.strip_prefix("history_jump:") {
        return idx.parse::<usize>().ok().map(UiCommand::RequestHistoryJump);
    }
    if let Some(idx) = s.strip_prefix("history_jump_now:") {
        return idx.parse::<usize>().ok().map(UiCommand::HistoryJump);
    }
    if let Some(filter) = s.strip_prefix("history_filter:") {
        let norm = match filter.trim() {
            "dialogue" => "dialogue",
            "all" => "all",
            _ => return None,
        };
        return Some(UiCommand::SetHistoryFilter(norm.to_string()));
    }
    if let Some(rest) = s.strip_prefix("gallery:") {
        if let Some(tab) = rest.strip_prefix("tab:") {
            return Some(UiCommand::GallerySetTab(tab.to_string()));
        }
        if let Some(id) = rest.strip_prefix("char:") {
            return Some(UiCommand::GallerySelectChar(id.trim().to_string()));
        }
        if let Some(id) = rest.strip_prefix("pose_id:") {
            return Some(UiCommand::GallerySelectPose(id.trim().to_string()));
        }
        if let Some(id) = rest.strip_prefix("expr_id:") {
            return Some(UiCommand::GallerySelectExpr(id.trim().to_string()));
        }
        if let Some(idx) = rest.strip_prefix("open_sticker:") {
            return idx.parse::<usize>().ok().map(UiCommand::GalleryOpenSticker);
        }
        if let Some(idx) = rest.strip_prefix("open_bg:") {
            return idx.parse::<usize>().ok().map(UiCommand::GalleryOpenBackground);
        }
        if let Some(d) = rest.strip_prefix("pose:") {
            return d.parse::<i32>().ok().map(UiCommand::GalleryStepPose);
        }
        if let Some(d) = rest.strip_prefix("outfit:") {
            return d.parse::<i32>().ok().map(UiCommand::GalleryStepOutfit);
        }
        if let Some(d) = rest.strip_prefix("expression:") {
            return d.parse::<i32>().ok().map(UiCommand::GalleryStepExpression);
        }
        if let Some(t) = rest.strip_prefix("time:") {
            return Some(UiCommand::GallerySetTime(t.to_string()));
        }
        if let Some(d) = rest.strip_prefix("scene:") {
            return d.parse::<i32>().ok().map(UiCommand::GalleryStepScene);
        }
        if let Some(d) = rest.strip_prefix("scene_variant:") {
            return d.parse::<i32>().ok().map(UiCommand::GalleryStepSceneVariant);
        }
        if let Some(d) = rest.strip_prefix("motion:") {
            return d.parse::<i32>().ok().map(UiCommand::GalleryStepMotion);
        }
        if let Some(ex) = rest.strip_prefix("extra:") {
            return Some(UiCommand::GalleryToggleExtra(ex.to_string()));
        }
        if let Some(d) = rest.strip_prefix("detail:") {
            return d.parse::<i32>().ok().map(UiCommand::GalleryStepDetail);
        }
        if let Some(d) = rest.strip_prefix("cg_page:") {
            return d.parse::<i32>().ok().map(UiCommand::GalleryCgPageDelta);
        }
        if let Some(idx) = rest.strip_prefix("open_cg:") {
            return idx.parse::<usize>().ok().map(UiCommand::GalleryOpenCg);
        }
        if let Some(d) = rest.strip_prefix("cg_diff:") {
            return d.parse::<i32>().ok().map(UiCommand::GalleryCgDiffDelta);
        }
        if let Some(f) = rest.strip_prefix("music_filter:") {
            return Some(UiCommand::GalleryMusicFilter(f.to_string()));
        }
        if let Some(idx) = rest.strip_prefix("music_track:") {
            return idx
                .parse::<usize>()
                .ok()
                .map(UiCommand::GalleryMusicPlayTrack);
        }
        if let Some(d) = rest.strip_prefix("music_mix:") {
            return d.parse::<i32>().ok().map(UiCommand::GalleryMusicStepMix);
        }
        if let Some(d) = rest.strip_prefix("film_page:") {
            return d.parse::<i32>().ok().map(UiCommand::GalleryFilmPageDelta);
        }
        if let Some(idx) = rest.strip_prefix("open_film:") {
            return idx.parse::<usize>().ok().map(UiCommand::GalleryOpenFilm);
        }
        if let Some(d) = rest.strip_prefix("zoom:") {
            if let Ok(delta) = d.trim().parse::<f32>() {
                if delta.is_finite() && delta.abs() > 0.0 {
                    return Some(UiCommand::GalleryZoomCamera(delta));
                }
            }
            return None;
        }
        return match rest {
            "distance" => Some(UiCommand::GalleryToggleDistance),
            "portrait_fullscreen" => Some(UiCommand::GalleryOpenPortraitFullscreen),
            "reset_character" => Some(UiCommand::GalleryResetCharacter),
            "toggle_scene_blur" => Some(UiCommand::GalleryToggleSceneBlur),
            "blur_style:gaussian" => Some(UiCommand::GallerySetSceneBlurStyle("gaussian".into())),
            "blur_style:frosted" => Some(UiCommand::GallerySetSceneBlurStyle("frosted".into())),
            "toggle_blur_style" => Some(UiCommand::GalleryToggleSceneBlurStyle),
            "music_play_all" => Some(UiCommand::GalleryMusicPlayAll),
            "music_shuffle_all" => Some(UiCommand::GalleryMusicShuffleAll),
            "music_play_pause" => Some(UiCommand::GalleryMusicTogglePause),
            "music_next" => Some(UiCommand::GalleryMusicNext),
            "music_prev" => Some(UiCommand::GalleryMusicPrev),
            "music_shuffle" => Some(UiCommand::GalleryMusicToggleShuffle),
            "music_repeat" => Some(UiCommand::GalleryMusicCycleRepeat),
            "film_play_pause" => Some(UiCommand::GalleryFilmTogglePause),
            "film_repeat" => Some(UiCommand::GalleryFilmToggleRepeat),
            "close_viewer" => Some(UiCommand::GalleryCloseViewer),
            "toggle_viewer_ui" => Some(UiCommand::GalleryToggleViewerUi),
            "reset_camera" => Some(UiCommand::GalleryResetCamera),
            _ => None,
        };
    }

    if let Some(rest) = s
        .strip_prefix("set_extended_setting:")
        .or_else(|| s.strip_prefix("extended_set_setting:"))
    {
        if let Some((k, v)) = rest.split_once(':') {
            let k = k.trim();
            if !k.is_empty() {
                return Some(UiCommand::SetExtendedSetting {
                    key: k.to_string(),
                    value: v.trim().to_string(),
                });
            }
        }
        return None;
    }
    if let Some(tab) = s
        .strip_prefix("save_tab:")
        .or_else(|| s.strip_prefix("set_save_tab:"))
    {
        let tab = tab.trim();
        if !tab.is_empty() {
            return Some(UiCommand::SetSaveTab(tab.to_string()));
        }
        return None;
    }

    match s {
        "start_game" => Some(UiCommand::StartGame),
        "continue_game" => Some(UiCommand::ContinueGame),
        "advance" => Some(UiCommand::Advance),
        "rollback" => Some(UiCommand::Rollback),
        "toggle_auto" => Some(UiCommand::ToggleAuto),
        "toggle_skip" => Some(UiCommand::ToggleSkip),
        "jump_to_next_choice" | "next_choice" | "skip_to_next_choice" => {
            Some(UiCommand::JumpToNextChoice)
        }
        "toggle_hide_ui" => Some(UiCommand::ToggleHideUi),
        "quick_save" => Some(UiCommand::QuickSave),
        "quick_load" => Some(UiCommand::QuickLoad),
        "close_overlay" => Some(UiCommand::CloseOverlay),
        "return_to_title" => Some(UiCommand::RequestReturnToTitle),
        "return_to_title_now" => Some(UiCommand::ReturnToTitle),
        "quit_game" => Some(UiCommand::RequestQuit),
        "quit_game_now" => Some(UiCommand::QuitGame),
        "confirm_accept" => Some(UiCommand::ConfirmAccept),
        "confirm_cancel" => Some(UiCommand::ConfirmCancel),
        "reset_settings" => Some(UiCommand::RequestResetSettings),
        "reset_settings_now" => Some(UiCommand::ResetSettings),
        "flowchart_reset_view" => Some(UiCommand::FlowchartResetView),
        "flowchart_jump_selected" => Some(UiCommand::FlowchartJumpSelected),
        "replay_preview" => Some(UiCommand::ReplayTypewriterPreview),
        "preview_clock_shift" => Some(UiCommand::PreviewClockShift),
        "skip_splash" => Some(UiCommand::SkipSplash),
        "skip_video" => Some(UiCommand::SkipVideo),
        "play_op_video" => Some(UiCommand::PlayOpVideo),
        "toggle_main_menu_theme" => Some(UiCommand::ToggleMainMenuTheme),
        "popup_confirm" => Some(UiCommand::PopupConfirm),
        "fullscreen_text_advance" => Some(UiCommand::FullscreenTextAdvance),
        "canvas_complete" => Some(UiCommand::CanvasComplete),
        "trigger_popup_sfx" => Some(UiCommand::TriggerPopupSfx),
        "toggle_playback_lock" => Some(UiCommand::TogglePlaybackLock),
        _ => None,
    }
}

/// 通知外层 App（窗口/渲染器/退出/重启切后端/双视频通道）的事件。
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    QuitRequested,
    ToggleFullscreen(bool),
    SetAspectRatio(String),
    RequestBackendSwitch(GraphicsBackendChoice),
    PlayVideo { path: String, looping: bool },
    PauseVideo,
    ResumeVideo,
    SeekVideo(f64),
    SetVideoLooping(bool),
    StopVideo,
    PlayCinematicVideo {
        path: String,
        looping: bool,
        start_secs: f64,
        playback_rate: f64,
        nonce: u64,
    },
    StopCinematicVideo,
    PlayAnimeVideo {
        path: String,
        looping: bool,
        keep: bool,
        nonce: u64,
    },
    StopAnimeVideo,
}

fn matches_label_prefix(label: &str, prefixes: &[String]) -> bool {
    prefixes
        .iter()
        .any(|prefix| !prefix.is_empty() && label.starts_with(prefix.as_str()))
}

fn resolve_speaker_style_fields<'a>(
    speaker_id: &str,
    speaker_name: &str,
    styles: &'a BTreeMap<String, saki_assets::DialogueSpeakerStyleConfig>,
    bool_vars: &BTreeMap<String, bool>,
    current_label: Option<&str>,
) -> (Option<&'a str>, Option<bool>) {
    let alias = speaker_id.trim().to_ascii_lowercase();
    let name = speaker_name.trim();
    let Some(cfg) = styles.get(&alias).or_else(|| styles.get(name)) else {
        return (None, None);
    };

    let base_binary_tag = cfg.binary_tag.as_deref().filter(|s| !s.is_empty());
    let base_arrow = cfg.use_default_arrow;

    for rule in &cfg.rules {
        let vars_ok = rule.when_vars.iter().all(|(k, expected)| {
            bool_vars.get(k).copied().unwrap_or(false) == *expected
        });
        if !vars_ok {
            continue;
        }
        if !rule.when_label_prefixes.is_empty() {
            let Some(label) = current_label else {
                continue;
            };
            if !matches_label_prefix(label, &rule.when_label_prefixes) {
                continue;
            }
        }
        if !rule.exclude_label_prefixes.is_empty() {
            if let Some(label) = current_label {
                if matches_label_prefix(label, &rule.exclude_label_prefixes) {
                    continue;
                }
            }
        }
        let binary_tag = rule
            .binary_tag
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(base_binary_tag);
        let use_default_arrow = rule.use_default_arrow.or(base_arrow);
        return (binary_tag, use_default_arrow);
    }

    (base_binary_tag, base_arrow)
}

/// 将角色身份编码为 ASCII 二进制符号串（`1 -> '-'`, `0 -> '\\'`）：
/// - 无说话人 / 旁白（`""` / `nr` / `n` / `narrator` / `unknown`）-> `"system"`
/// - 其他角色默认 -> `"ai"`（可在 `saki.config.json` 的 `dialogue_speaker_styles` 中自定义 `binary_tag`）
pub fn compute_dialogue_binary_id(speaker_id: &str, speaker_name: &str) -> String {
    compute_dialogue_binary_id_with_styles(speaker_id, speaker_name, &BTreeMap::new())
}

/// 按项目配置的 `dialogue_speaker_styles` 将角色身份编码为 ASCII 二进制符号串。
pub fn compute_dialogue_binary_id_with_styles(
    speaker_id: &str,
    speaker_name: &str,
    styles: &BTreeMap<String, saki_assets::DialogueSpeakerStyleConfig>,
) -> String {
    compute_dialogue_binary_id_with_context(
        speaker_id,
        speaker_name,
        styles,
        &BTreeMap::new(),
        None,
    )
}

/// 按项目配置的 `dialogue_speaker_styles` 与运行时脚本上下文（布尔变量与当前 label）将角色身份编码为 ASCII 二进制符号串。
pub fn compute_dialogue_binary_id_with_context(
    speaker_id: &str,
    speaker_name: &str,
    styles: &BTreeMap<String, saki_assets::DialogueSpeakerStyleConfig>,
    bool_vars: &BTreeMap<String, bool>,
    current_label: Option<&str>,
) -> String {
    let alias = speaker_id.trim().to_ascii_lowercase();
    let name = speaker_name.trim();
    let (configured, _) =
        resolve_speaker_style_fields(speaker_id, speaker_name, styles, bool_vars, current_label);
    let tag = if let Some(custom) = configured {
        custom
    } else if (alias.is_empty() && name.is_empty())
        || matches!(alias.as_str(), "nr" | "n" | "narrator" | "unknown")
    {
        "system"
    } else {
        "ai"
    };

    let mut out = String::with_capacity(tag.len() * 8);
    for &b in tag.as_bytes() {
        for bit in (0..8).rev() {
            if (b >> bit) & 1 == 1 {
                out.push('-');
            } else {
                out.push('\\');
            }
        }
    }
    out
}

/// 计算对话等待箭头样式（`true` = 默认右箭头，`false` = 循环箭头）：
/// - 旁白（空 / `nr` / `n` / `narrator` / `unknown`）-> `true`；
/// - 其余说话人默认 -> `false`（可在 `saki.config.json` 的 `dialogue_speaker_styles` 中自定义 `use_default_arrow`）。
pub fn compute_use_default_arrow(speaker_id: &str, speaker_name: &str) -> bool {
    compute_use_default_arrow_with_styles(speaker_id, speaker_name, &BTreeMap::new())
}

/// 按项目配置的 `dialogue_speaker_styles` 计算对话等待箭头样式。
pub fn compute_use_default_arrow_with_styles(
    speaker_id: &str,
    speaker_name: &str,
    styles: &BTreeMap<String, saki_assets::DialogueSpeakerStyleConfig>,
) -> bool {
    compute_use_default_arrow_with_context(
        speaker_id,
        speaker_name,
        styles,
        &BTreeMap::new(),
        None,
    )
}

/// 按项目配置的 `dialogue_speaker_styles` 与运行时脚本上下文（布尔变量与当前 label）计算对话等待箭头样式。
pub fn compute_use_default_arrow_with_context(
    speaker_id: &str,
    speaker_name: &str,
    styles: &BTreeMap<String, saki_assets::DialogueSpeakerStyleConfig>,
    bool_vars: &BTreeMap<String, bool>,
    current_label: Option<&str>,
) -> bool {
    let alias = speaker_id.trim().to_ascii_lowercase();
    let name = speaker_name.trim();
    let (_, configured) =
        resolve_speaker_style_fields(speaker_id, speaker_name, styles, bool_vars, current_label);
    if let Some(custom) = configured {
        return custom;
    }
    (alias.is_empty() && name.is_empty())
        || matches!(alias.as_str(), "nr" | "n" | "narrator" | "unknown")
}

/// 隐藏 UI 状态下区分单击恢复与拖拽平移的逻辑像素阈值。
pub const HIDDEN_UI_DRAG_THRESHOLD_PX: f32 = 2.0;

/// 隐藏 UI 舞台手势状态机产出的动作。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HiddenUiGestureAction {
    None,
    Pan { dx: f32, dy: f32 },
    Fling { vx: f32, vy: f32 },
    ExitHiddenUi,
}

/// 跨三端（`saki_runtime` / `saki_launcher` / `saki_web_runtime` / `pixel_ui`）共享的隐藏 UI 指针手势状态机：
/// - 左键按下不立即恢复 UI，记录起点并清空速度样本；
/// - 移动超过 `2.0` 逻辑像素后进入拖拽态并持续输出 `Pan { dx, dy }`；
/// - 左键松开时若未触发拖拽（位移 `<= 2.0 px`）输出 `ExitHiddenUi`，否则按近期移动速度输出 `Fling { vx, vy }` 并保持隐藏态。
#[derive(Debug, Clone, Default)]
pub struct HiddenUiGestureState {
    pointer_down: bool,
    down_pos: [f32; 2],
    last_pos: [f32; 2],
    dragging: bool,
    clock_secs: f64,
    velocity_samples: Vec<(f64, [f32; 2])>,
}

impl HiddenUiGestureState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 推进内部单调时钟（供惯性速度估算使用，不依赖 `Instant` 以兼容 WASM 与确定性测试）。
    pub fn tick(&mut self, dt: f32) {
        if dt.is_finite() && dt > 0.0 {
            self.clock_secs += dt as f64;
        }
    }

    pub fn is_pointer_down(&self) -> bool {
        self.pointer_down
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    /// 中断并重置当前手势追踪（例如退出隐藏态、窗口失焦或按下右键/键盘）。
    pub fn reset(&mut self) {
        self.pointer_down = false;
        self.dragging = false;
        self.velocity_samples.clear();
    }

    pub fn on_pointer_down(&mut self, pos: [f32; 2]) {
        self.pointer_down = true;
        self.down_pos = pos;
        self.last_pos = pos;
        self.dragging = false;
        self.velocity_samples.clear();
        self.velocity_samples.push((self.clock_secs, pos));
    }

    pub fn on_pointer_move(&mut self, pos: [f32; 2]) -> HiddenUiGestureAction {
        if !self.pointer_down {
            return HiddenUiGestureAction::None;
        }
        let dx = pos[0] - self.last_pos[0];
        let dy = pos[1] - self.last_pos[1];
        if !self.dragging
            && (pos[0] - self.down_pos[0]).hypot(pos[1] - self.down_pos[1])
                > HIDDEN_UI_DRAG_THRESHOLD_PX
        {
            self.dragging = true;
        }
        self.last_pos = pos;
        if self.dragging {
            self.push_sample(pos);
            HiddenUiGestureAction::Pan { dx, dy }
        } else {
            HiddenUiGestureAction::None
        }
    }

    pub fn on_pointer_up(&mut self, pos: [f32; 2]) -> HiddenUiGestureAction {
        if !self.pointer_down {
            return HiddenUiGestureAction::None;
        }
        if !self.dragging
            && (pos[0] - self.down_pos[0]).hypot(pos[1] - self.down_pos[1])
                > HIDDEN_UI_DRAG_THRESHOLD_PX
        {
            self.dragging = true;
        }
        let was_dragging = self.dragging;
        if was_dragging {
            let [vx, vy] = self.estimate_release_velocity(pos);
            self.reset();
            HiddenUiGestureAction::Fling { vx, vy }
        } else {
            self.reset();
            HiddenUiGestureAction::ExitHiddenUi
        }
    }

    fn push_sample(&mut self, pos: [f32; 2]) {
        let now = self.clock_secs;
        self.velocity_samples.push((now, pos));
        // 仅保留最近 140ms 内的位移样本（至少保留末尾 2 个）
        let cutoff = now - 0.14;
        while self.velocity_samples.len() > 2 && self.velocity_samples[0].0 < cutoff {
            self.velocity_samples.remove(0);
        }
        if self.velocity_samples.len() > 16 {
            let drain = self.velocity_samples.len() - 16;
            self.velocity_samples.drain(0..drain);
        }
    }

    fn estimate_release_velocity(&self, end_pos: [f32; 2]) -> [f32; 2] {
        let Some(&(last_t, last_p)) = self.velocity_samples.last() else {
            return [0.0, 0.0];
        };
        // 若松手前已静止停顿超过 80ms，不再注入惯性
        if self.clock_secs - last_t > 0.08 {
            return [0.0, 0.0];
        }
        let window_start = self.clock_secs - 0.10;
        let anchor = self
            .velocity_samples
            .iter()
            .find(|(t, _)| *t >= window_start)
            .copied()
            .unwrap_or((last_t, last_p));
        let dt = (self.clock_secs - anchor.0).max(last_t - anchor.0) as f32;
        if dt < 0.004 {
            return [0.0, 0.0];
        }
        let vx = (end_pos[0] - anchor.1[0]) / dt;
        let vy = (end_pos[1] - anchor.1[1]) / dt;
        if vx.is_finite() && vy.is_finite() {
            [vx, vy]
        } else {
            [0.0, 0.0]
        }
    }
}

/// 跨端统一的触摸阶段（映射 winit `TouchPhase` 与 Web `PointerEvent`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPhaseKind {
    Started,
    Moved,
    Ended,
    Cancelled,
}

/// 共享多点触控追踪器输出给宿主/运行时的手势动作。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MultiTouchAction {
    None,
    /// 单指按下（尚未进入多指捏合会话）
    PointerDown { pos: [f32; 2] },
    /// 单指移动（尚未进入多指捏合会话）
    PointerMove { pos: [f32; 2] },
    /// 单指抬起（未曾进入多指捏合会话，允许触发单击或惯性）
    PointerUp { pos: [f32; 2] },
    /// 取消未完成的单指状态（例如第二指落下进入双指捏合，或系统取消触控）
    CancelPointer,
    /// 双指捏合缩放 + 双指中心同步平移（或捏合中抬起一指后单指延续平移，此时 `scale_factor == 1.0`）
    Pinch {
        anchor: [f32; 2],
        scale_factor: f32,
        pan_dx: f32,
        pan_dy: f32,
    },
}

const MULTI_TOUCH_MIN_PINCH_DIST_PX: f32 = 4.0;

/// 跨端（桌面 `saki_app` / Web `saki_web_runtime`）共享的触屏多点触控追踪器：
/// - 单指透明映射为 `PointerDown / PointerMove / PointerUp`，保持按钮点击与隐藏 UI 单指拖拽/单击退出兼容；
/// - 第二根手指按下时立即发出 `CancelPointer` 清掉未完成的单指状态（绝不误触单击恢复 UI），并进入双指捏合会话；
/// - 双指移动时按两指中心点与距离比计算精确 `Pinch { anchor, scale_factor, pan_dx, pan_dy }`；
/// - 捏合会话期间抬起其中一指可无跳变单指延续平移，直到全部手指离开才结束捏合会话且绝不误触发单击退出。
#[derive(Debug, Clone, Default)]
pub struct MultiTouchTracker {
    touches: Vec<(u64, [f32; 2])>,
    pinch_session: bool,
    single_pointer_active: bool,
    last_pinch_pair: Option<([f32; 2], f32)>,
}

impl MultiTouchTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active_count(&self) -> usize {
        self.touches.len()
    }

    pub fn is_in_pinch_session(&self) -> bool {
        self.pinch_session
    }

    /// 失焦或中断时重置追踪器；若之前存在未结束的单指按下态则返回 `true` 提示宿主取消单指手势。
    pub fn reset(&mut self) -> bool {
        let had_single = self.single_pointer_active;
        self.touches.clear();
        self.pinch_session = false;
        self.single_pointer_active = false;
        self.last_pinch_pair = None;
        had_single
    }

    fn current_pair(&self) -> Option<([f32; 2], f32)> {
        if self.touches.len() < 2 {
            return None;
        }
        let p0 = self.touches[0].1;
        let p1 = self.touches[1].1;
        let center = [(p0[0] + p1[0]) * 0.5, (p0[1] + p1[1]) * 0.5];
        let dist = (p1[0] - p0[0]).hypot(p1[1] - p0[1]);
        Some((center, dist))
    }

    pub fn on_touch(
        &mut self,
        id: u64,
        phase: TouchPhaseKind,
        pos: [f32; 2],
    ) -> MultiTouchAction {
        if !pos[0].is_finite() || !pos[1].is_finite() {
            return MultiTouchAction::None;
        }
        match phase {
            TouchPhaseKind::Started => {
                if let Some(entry) = self.touches.iter_mut().find(|(tid, _)| *tid == id) {
                    entry.1 = pos;
                } else {
                    self.touches.push((id, pos));
                }
                if self.touches.len() == 1 && !self.pinch_session {
                    self.single_pointer_active = true;
                    self.last_pinch_pair = None;
                    MultiTouchAction::PointerDown { pos }
                } else if self.touches.len() >= 2 {
                    self.pinch_session = true;
                    self.last_pinch_pair = self.current_pair();
                    if self.single_pointer_active {
                        self.single_pointer_active = false;
                        MultiTouchAction::CancelPointer
                    } else {
                        MultiTouchAction::None
                    }
                } else {
                    MultiTouchAction::None
                }
            }
            TouchPhaseKind::Moved => {
                let Some(idx) = self.touches.iter().position(|(tid, _)| *tid == id) else {
                    return MultiTouchAction::None;
                };
                let prev_pos = self.touches[idx].1;
                self.touches[idx].1 = pos;

                if self.touches.len() >= 2 {
                    self.pinch_session = true;
                    if self.single_pointer_active {
                        self.single_pointer_active = false;
                        self.last_pinch_pair = self.current_pair();
                        return MultiTouchAction::CancelPointer;
                    }
                    let Some((new_center, new_dist)) = self.current_pair() else {
                        return MultiTouchAction::None;
                    };
                    let Some((old_center, old_dist)) = self.last_pinch_pair else {
                        self.last_pinch_pair = Some((new_center, new_dist));
                        return MultiTouchAction::None;
                    };
                    let pan_dx = new_center[0] - old_center[0];
                    let pan_dy = new_center[1] - old_center[1];
                    let scale_factor = if old_dist >= MULTI_TOUCH_MIN_PINCH_DIST_PX
                        && new_dist >= MULTI_TOUCH_MIN_PINCH_DIST_PX
                    {
                        self.last_pinch_pair = Some((new_center, new_dist));
                        (new_dist / old_dist).clamp(0.25, 4.0)
                    } else {
                        let keep_dist = if new_dist >= MULTI_TOUCH_MIN_PINCH_DIST_PX {
                            new_dist
                        } else {
                            old_dist
                        };
                        self.last_pinch_pair = Some((new_center, keep_dist));
                        1.0
                    };
                    if (scale_factor - 1.0).abs() < 1e-5
                        && pan_dx.abs() < 1e-4
                        && pan_dy.abs() < 1e-4
                    {
                        MultiTouchAction::None
                    } else {
                        MultiTouchAction::Pinch {
                            anchor: old_center,
                            scale_factor,
                            pan_dx,
                            pan_dy,
                        }
                    }
                } else if self.touches.len() == 1 {
                    if self.pinch_session {
                        let dx = pos[0] - prev_pos[0];
                        let dy = pos[1] - prev_pos[1];
                        if dx.abs() < 1e-4 && dy.abs() < 1e-4 {
                            MultiTouchAction::None
                        } else {
                            MultiTouchAction::Pinch {
                                anchor: prev_pos,
                                scale_factor: 1.0,
                                pan_dx: dx,
                                pan_dy: dy,
                            }
                        }
                    } else if self.single_pointer_active {
                        MultiTouchAction::PointerMove { pos }
                    } else {
                        MultiTouchAction::None
                    }
                } else {
                    MultiTouchAction::None
                }
            }
            TouchPhaseKind::Ended => {
                if let Some(idx) = self.touches.iter().position(|(tid, _)| *tid == id) {
                    self.touches.remove(idx);
                }
                if self.touches.is_empty() {
                    let emit_up = self.single_pointer_active && !self.pinch_session;
                    self.single_pointer_active = false;
                    self.pinch_session = false;
                    self.last_pinch_pair = None;
                    if emit_up {
                        MultiTouchAction::PointerUp { pos }
                    } else {
                        MultiTouchAction::None
                    }
                } else {
                    self.last_pinch_pair = self.current_pair();
                    MultiTouchAction::None
                }
            }
            TouchPhaseKind::Cancelled => {
                if let Some(idx) = self.touches.iter().position(|(tid, _)| *tid == id) {
                    self.touches.remove(idx);
                }
                if self.touches.is_empty() {
                    let had_single = self.single_pointer_active;
                    self.single_pointer_active = false;
                    self.pinch_session = false;
                    self.last_pinch_pair = None;
                    if had_single {
                        MultiTouchAction::CancelPointer
                    } else {
                        MultiTouchAction::None
                    }
                } else {
                    self.last_pinch_pair = self.current_pair();
                    MultiTouchAction::None
                }
            }
        }
    }
}
