//! 通用像素画中画（Pixel PiP）原生 UI 运行时模块（默认 `1920 × 1080` 逻辑画布，由 `ProjectConfig` 全量驱动）。
//!
//! - 11 层总 Z-Order 渲染编排；
//! - 4 语种本地化词典与配置驱动像素字体回退链；
//! - 分段拼片加载页与主菜单视频时间轴；
//! - 25.5:9 画中画舞台外挂 Chrome、像素网格对话框、分支选项与播控指示器；
//! - 统一菜单空间（Save / Load / Gallery / Settings / About / Log）与顶栏/弹窗/Canvas/光标覆盖层。

pub mod draw_helpers;
pub mod l10n;
pub mod main_menu;
pub(crate) mod menu_space;
pub(crate) mod overlays;
pub mod stage_dialogue;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use saki_assets::{AssetStore, LoadingPixelConfig, ProjectConfig};
use saki_renderer::{CrtOverlayParams, TextureKey, UiDrawCommand};
use saki_vm::{ActiveScreen, SpecialPopupState, UiCommand, UiState};

use crate::pixel_ui::draw_helpers::{
    HitAction, PixelCursorKind, PixelHitRegion, PixelThemePalette, point_in_rect, sfx,
};
use crate::pixel_ui::l10n::{
    UiLang, UiTextKey, resolve_font_stack, resolve_font_stack_exact, ui_text,
};
use crate::text::{AtlasUpload, TextEngine};

/// 像素界面默认逻辑画布基准宽高（`1920 × 1080`）。
pub const PIXEL_LOGICAL_W: f32 = 1920.0;
pub const PIXEL_LOGICAL_H: f32 = 1080.0;

/// 顶部自定义窗口标题栏默认逻辑高度（1080p 非全屏 `39.0 * 0.84 = 32.76px`）。
pub const PIXEL_TOP_BAR_HEIGHT: f32 = 32.76;

/// 窗口边缘缩放方向（供无边框窗口拖拽与光标切换）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResizeEdge {
    North,
    South,
    East,
    West,
    NorthEast,
    NorthWest,
    SouthEast,
    SouthWest,
}

/// 每帧由宿主（`saki_runtime`）传入的实时上下文。
#[derive(Debug, Clone)]
pub struct PixelHostInput {
    pub bg_video_pos_secs: f32,
    pub bg_video_ready: bool,
    pub glitch_active: bool,
    pub glitch_progress: f32,
    pub is_fullscreen: bool,
    pub is_maximized: bool,
    pub window_resize_edge: Option<ResizeEdge>,
    pub fps: f32,
    pub dt: f32,
    /// 真实墙钟帧间隔（秒，未受 `sim_dt` 钳位；`<= 0.0` 时由 FPS 统计自动回退 `dt`）。
    pub frame_interval_secs: f32,
    pub is_dev_mode: bool,
    pub pixel_scale: [f32; 2],
    /// 宿主窗口 DPI 缩放因子（Windows 100%=1.0 / 150%(144 DPI)=1.5 / macOS Retina=2.0）。
    pub window_scale_factor: f32,
}

impl Default for PixelHostInput {
    fn default() -> Self {
        Self {
            bg_video_pos_secs: 0.0,
            bg_video_ready: false,
            glitch_active: false,
            glitch_progress: 0.0,
            is_fullscreen: false,
            is_maximized: false,
            window_resize_edge: None,
            fps: 60.0,
            dt: 1.0 / 60.0,
            frame_interval_secs: 0.0,
            is_dev_mode: false,
            pixel_scale: [1.0, 1.0],
            window_scale_factor: 1.0,
        }
    }
}

/// 输出给宿主的 CRT 扫描线双层覆层配置（可直接映射至 `saki_renderer::CrtOverlayParams`）。
#[derive(Debug, Clone, PartialEq)]
pub struct PixelCrtRequest {
    pub enabled: bool,
    pub static_opacity: f32,
    pub dynamic_opacity: f32,
    pub static_texture: Option<TextureKey>,
    pub top_inset: f32,
}

impl Default for PixelCrtRequest {
    fn default() -> Self {
        Self {
            enabled: false,
            static_opacity: 0.0,
            dynamic_opacity: 0.0,
            static_texture: None,
            top_inset: 0.0,
        }
    }
}

impl PixelCrtRequest {
    pub fn to_renderer_params(&self) -> CrtOverlayParams {
        CrtOverlayParams {
            enabled: self.enabled,
            dynamic_opacity: self.dynamic_opacity,
            static_opacity: self.static_opacity,
            static_texture: self.static_texture.clone(),
        }
    }
}

/// 故障视频转场触发请求。
#[derive(Debug, Clone, PartialEq)]
pub struct PixelGlitchRequest {
    pub video_path: String,
    pub playback_rate: f32,
    pub duration_ms: u32,
    pub nonce: u64,
}

/// 由像素 UI 发给宿主窗口/文件系统层的动作指令。
#[derive(Debug, Clone, PartialEq)]
pub enum PixelHostAction {
    DragWindow,
    DragResizeWindow(ResizeEdge),
    MinimizeWindow,
    ToggleMaximizeWindow,
    ToggleFullscreen,
    ForceQuit,
    SetKeepAspect(bool),
    SetWindowsFileLog(bool),
    WritePlayerExpressionTag {
        script_path: String,
        line: usize,
        tag: String,
    },
}

/// 计算当前窗口物理像素缩放与 DPI 下的自定义无边框顶栏真实物理像素高度：
/// 逻辑 dp 高度 `(39.0 * uiScale_dp * 0.84).clamp(30.0, 58.0)` 再乘以 `window_scale_factor`；全屏时为 `0.0`。
pub fn compute_top_bar_height_px_with_dpi(
    is_fullscreen: bool,
    pixel_scale: [f32; 2],
    window_scale_factor: f32,
) -> f32 {
    if is_fullscreen {
        return 0.0;
    }
    let sf = window_scale_factor.max(0.5);
    let ui_scale_dp = (pixel_scale[0] / sf).min(pixel_scale[1] / sf).max(0.25);
    (39.0 * ui_scale_dp * 0.84).clamp(30.0, 58.0) * sf
}

/// 兼容默认 1.0 DPI 的顶栏高度计算入口。
pub fn compute_top_bar_height_px(is_fullscreen: bool, pixel_scale: [f32; 2]) -> f32 {
    compute_top_bar_height_px_with_dpi(is_fullscreen, pixel_scale, 1.0)
}

/// 将顶栏真实物理像素高度换算为逻辑画布宽度下的等比顶栏虚拟高度（使顶栏纵横比严格 1:1 无拉伸）。
pub fn compute_top_bar_logical_height_with_dpi(
    is_fullscreen: bool,
    pixel_scale: [f32; 2],
    window_scale_factor: f32,
) -> f32 {
    let px = compute_top_bar_height_px_with_dpi(is_fullscreen, pixel_scale, window_scale_factor);
    if px <= 0.0 {
        return 0.0;
    }
    (px / pixel_scale[0].max(0.25)).clamp(PIXEL_TOP_BAR_HEIGHT, 64.0)
}

/// 兼容默认 1.0 DPI 的顶栏虚拟高度计算入口。
pub fn compute_top_bar_logical_height(is_fullscreen: bool, pixel_scale: [f32; 2]) -> f32 {
    compute_top_bar_logical_height_with_dpi(is_fullscreen, pixel_scale, 1.0)
}

/// 每帧 `PixelUiRuntime::build_frame` 产出给宿主的完整绘制与动作结果。
#[derive(Debug, Clone)]
pub struct PixelFrameOutput {
    pub commands: Vec<UiDrawCommand>,
    /// 独立顶部自定义窗口标题栏绘制指令（绘制在游戏画布上方独立区域，全屏时为空）。
    pub top_bar_commands: Vec<UiDrawCommand>,
    /// 独立顶栏真实物理像素高度（窗口态 `30.0dp * sf` 钳位：96DPI 720p=30.0px / 144DPI 1080p=45.0px；全屏=0.0）。
    pub top_bar_height_px: f32,
    /// 独立顶栏指令对应的虚拟坐标高度（配合逻辑画布宽度传给 `renderer.set_top_bar_commands`）。
    pub top_bar_virtual_height: f32,
    pub vm_commands: Vec<UiCommand>,
    pub host_actions: Vec<PixelHostAction>,
    pub sounds: Vec<String>,
    pub stage_viewport_active: bool,
    pub stage_viewport_rect: Option<[f32; 4]>,
    /// 舞台框外围铺底资产（来自 `config.pixel_ui.stage_backdrop`）。
    pub stage_backdrop_asset: Option<String>,
    /// 舞台框外边框 `(frame_rect, border_width)`，由渲染器绘在舞台背景与破框立绘之间。
    pub stage_border: Option<([f32; 4], f32)>,
    pub crt_params: PixelCrtRequest,
    pub want_bg_video: bool,
    pub want_bg_video_seek: Option<f32>,
    pub want_glitch_trigger: Option<PixelGlitchRequest>,
    pub cursor_visible: bool,
    pub needs_redraw: bool,
}

/// 像素加载页类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadingKind {
    Startup,
    NewGame,
    Quit,
}

/// 分段拼片加载页状态机。
#[derive(Debug, Clone)]
pub struct LoadingOverlayState {
    pub kind: LoadingKind,
    pub elapsed: f32,
    pub duration: f32,
    pub piece_count: usize,
    pub controlled_completion: bool,
    pub pending_progress_cap: f32,
    pub min_display_secs: f32,
    pub completion_duration_secs: f32,
    pub ready_to_complete: bool,
    pub completion_elapsed: Option<f32>,
    pub fade_out_elapsed: Option<f32>,
    pub completed: bool,
    pub quit_dispatched: bool,
}

impl LoadingOverlayState {
    pub fn startup_from_config(cfg: &LoadingPixelConfig) -> Self {
        let dur = if cfg.startup_secs > 0.0 {
            cfg.startup_secs
        } else {
            2.0
        };
        let pieces = if cfg.segment_count > 0 {
            cfg.segment_count
        } else {
            54
        };
        Self {
            kind: LoadingKind::Startup,
            elapsed: 0.0,
            duration: dur,
            piece_count: pieces,
            controlled_completion: false,
            pending_progress_cap: 0.95,
            min_display_secs: dur,
            completion_duration_secs: 0.2,
            ready_to_complete: false,
            completion_elapsed: None,
            fade_out_elapsed: None,
            completed: false,
            quit_dispatched: false,
        }
    }

    pub fn new_game_from_config(cfg: &LoadingPixelConfig) -> Self {
        let dur = if cfg.new_game_secs > 0.0 {
            cfg.new_game_secs
        } else {
            4.0
        };
        let pieces = if cfg.segment_count > 0 {
            cfg.segment_count
        } else {
            54
        };
        Self {
            kind: LoadingKind::NewGame,
            elapsed: 0.0,
            duration: dur,
            piece_count: pieces,
            controlled_completion: true,
            pending_progress_cap: 0.92,
            min_display_secs: (dur * 0.35).min(1.4),
            completion_duration_secs: 0.36,
            ready_to_complete: false,
            completion_elapsed: None,
            fade_out_elapsed: None,
            completed: false,
            quit_dispatched: false,
        }
    }

    pub fn quit_from_config(cfg: &LoadingPixelConfig) -> Self {
        let dur = if cfg.quit_secs > 0.0 {
            cfg.quit_secs
        } else {
            2.0
        };
        let pieces = if cfg.segment_count > 0 {
            cfg.segment_count
        } else {
            54
        };
        Self {
            kind: LoadingKind::Quit,
            elapsed: 0.0,
            duration: dur,
            piece_count: pieces,
            controlled_completion: false,
            pending_progress_cap: 1.0,
            min_display_secs: dur,
            completion_duration_secs: 0.0,
            ready_to_complete: true,
            completion_elapsed: None,
            fade_out_elapsed: None,
            completed: false,
            quit_dispatched: false,
        }
    }

    pub fn startup() -> Self {
        Self::startup_from_config(&LoadingPixelConfig::default())
    }

    pub fn new_game() -> Self {
        Self::new_game_from_config(&LoadingPixelConfig::default())
    }

    pub fn quit() -> Self {
        Self::quit_from_config(&LoadingPixelConfig::default())
    }
}

/// 主菜单视频时间轴与交互状态。
#[derive(Debug, Clone, Default)]
pub struct MainMenuState {
    pub intro_skipped: bool,
    pub show_first_frame_fallback: bool,
    pub pending_video_seek: Option<f32>,
    pub bgm_started: bool,
    pub last_video_pos: f32,
    pub last_click_at: f32,
    pub last_click_pos: [f32; 2],
}

/// 对话框与分支选项交互状态。
#[derive(Debug, Clone)]
pub struct DialogueUiState {
    pub last_text_key: String,
    pub fade_in_elapsed: f32,
    pub scroll_offset: f32,
    pub max_scroll: f32,
    pub content_height: f32,
    pub viewport_height: f32,
    pub dragging_scrollbar: bool,
    pub scrollbar_track_rect: [f32; 4],
    pub auto_scroll_chars: f32,
    pub last_visible_chars: usize,
    pub selected_choice: Option<usize>,
    pub last_auto_mode: bool,
    pub pause_flash_timer: f32,
    pub next_choice_flash_timer: f32,
    pub stage_frame_rect: Option<[f32; 4]>,
    pub last_scrollbar_click_at: f32,
}

impl Default for DialogueUiState {
    fn default() -> Self {
        Self {
            last_text_key: String::new(),
            fade_in_elapsed: 1.0,
            scroll_offset: 0.0,
            max_scroll: 0.0,
            content_height: 0.0,
            viewport_height: 182.7,
            dragging_scrollbar: false,
            scrollbar_track_rect: [0.0; 4],
            auto_scroll_chars: 0.0,
            last_visible_chars: 0,
            selected_choice: None,
            last_auto_mode: false,
            pause_flash_timer: 0.0,
            next_choice_flash_timer: 0.0,
            stage_frame_rect: None,
            last_scrollbar_click_at: -10.0,
        }
    }
}

/// 故障转场完成后要执行的延迟动作。
#[derive(Debug, Clone, PartialEq)]
pub enum PendingGlitchAction {
    OpenMenuTab(MenuSpaceTab),
    CloseMenuSpace,
    SubmitVmCommand(UiCommand),
}

/// 故障视频转场状态机。
#[derive(Debug, Clone, Default)]
pub struct GlitchTransitionState {
    pub active: bool,
    pub nonce: u64,
    pub video_selector: u64,
    pub elapsed: f32,
    pub duration_secs: f32,
    pub fallback_timeout_secs: f32,
    pub pending_action: Option<PendingGlitchAction>,
    pub pending_request: Option<PixelGlitchRequest>,
}

/// 统一菜单空间 Tab 标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuSpaceTab {
    Save,
    Load,
    Settings,
    About,
    Gallery,
    Log,
}

impl MenuSpaceTab {
    pub fn from_screen(screen: ActiveScreen) -> Option<Self> {
        match screen {
            ActiveScreen::Save => Some(Self::Save),
            ActiveScreen::Load => Some(Self::Load),
            ActiveScreen::Settings => Some(Self::Settings),
            ActiveScreen::Help => Some(Self::About),
            ActiveScreen::Gallery => Some(Self::Gallery),
            ActiveScreen::History => Some(Self::Log),
            _ => None,
        }
    }

    pub fn to_screen(self) -> ActiveScreen {
        match self {
            Self::Save => ActiveScreen::Save,
            Self::Load => ActiveScreen::Load,
            Self::Settings => ActiveScreen::Settings,
            Self::About => ActiveScreen::Help,
            Self::Gallery => ActiveScreen::Gallery,
            Self::Log => ActiveScreen::History,
        }
    }
}

/// 菜单空间像素滑块拖拽状态。
#[derive(Debug, Clone)]
pub struct PixelSliderDrag {
    pub key: String,
    pub track_rect: [f32; 4],
    pub min: f32,
    pub max: f32,
    pub steps: u32,
    pub last_applied_value: f32,
}

/// 菜单空间像素滚动条拖拽状态。
#[derive(Debug, Clone)]
pub struct PixelScrollbarDrag {
    pub id: String,
    pub track_rect: [f32; 4],
    pub thumb_h: f32,
    pub max_scroll: f32,
    pub reverse: bool,
}

/// 按 `max_w = lw * 0.85, max_h = lh * 0.85` 动态计算内接 4:3 居中菜单窗口矩形（1080p 下 `1224×918` 居中）。
pub(crate) fn compute_default_menu_window_rect(lw: f32, lh: f32) -> [f32; 4] {
    let max_w = (lw * 0.85).max(1.0);
    let max_h = (lh * 0.85).max(1.0);
    let (mut w, mut h) = if max_w / max_h > 4.0 / 3.0 {
        (max_h * (4.0 / 3.0), max_h)
    } else {
        (max_w, max_w * (3.0 / 4.0))
    };
    w = w.min(lw).max(menu_space::MENU_WINDOW_MIN_W.min(lw));
    h = h.min(lh).max(menu_space::MENU_WINDOW_MIN_H.min(lh));
    let x = ((lw - w) * 0.5).max(0.0);
    let y = ((lh - h) * 0.5).max(0.0);
    [x, y, w, h]
}

/// 菜单空间共享状态。
#[derive(Debug, Clone)]
pub struct MenuSpaceState {
    pub active_tab: Option<MenuSpaceTab>,
    pub standalone_log: bool,
    /// 窗口模式矩形（按 `0.85 * canvas` 内接 4:3 居中，1080p 默认 `1224 × 918` 居中，最小 `360 × 270`）。
    pub window_rect: [f32; 4],
    pub last_canvas_size: [f32; 2],
    pub dragging_window_offset: Option<[f32; 2]>,
    pub resizing_window: Option<(ResizeEdge, [f32; 2], [f32; 4])>,
    pub settings_scroll: f32,
    pub settings_max_scroll: f32,
    pub log_scroll: f32,
    pub log_max_scroll: f32,
    pub about_scroll: f32,
    pub about_max_scroll: f32,
    pub dragging_scrollbar: Option<PixelScrollbarDrag>,
    pub dragging_slider: Option<PixelSliderDrag>,
    pub log_selected_index: Option<usize>,
    pub log_opened_at: f32,
    pub typewriter_preview_line: usize,
    pub typewriter_preview_chars: usize,
    pub typewriter_preview_accum: f32,
    pub typewriter_preview_hold: f32,
    pub about_click_times: Vec<f32>,
    pub about_glitch_timer: f32,
    pub about_glitch_frame: usize,
}

impl Default for MenuSpaceState {
    fn default() -> Self {
        Self {
            active_tab: None,
            standalone_log: false,
            window_rect: compute_default_menu_window_rect(PIXEL_LOGICAL_W, PIXEL_LOGICAL_H),
            last_canvas_size: [PIXEL_LOGICAL_W, PIXEL_LOGICAL_H],
            dragging_window_offset: None,
            resizing_window: None,
            settings_scroll: 0.0,
            settings_max_scroll: 0.0,
            log_scroll: 0.0,
            log_max_scroll: 0.0,
            about_scroll: 0.0,
            about_max_scroll: 0.0,
            dragging_scrollbar: None,
            dragging_slider: None,
            log_selected_index: None,
            log_opened_at: 0.0,
            typewriter_preview_line: 0,
            typewriter_preview_chars: 0,
            typewriter_preview_accum: 0.0,
            typewriter_preview_hold: 0.0,
            about_click_times: Vec::new(),
            about_glitch_timer: 0.0,
            about_glitch_frame: 0,
        }
    }
}

/// 二次确认弹窗按钮模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmDialogMode {
    YesNo,
    NoNo,
    Ok,
}

/// 二次确认弹窗动作目标。
#[derive(Debug, Clone, PartialEq)]
pub enum ConfirmTarget {
    QuitGame,
    ReturnToMainMenu,
    OverwriteSaveSlot(String),
    DeleteSaveSlot(String),
    HistoryJump(usize),
    VmConfirm,
}

/// 二次确认弹窗状态。
#[derive(Debug, Clone)]
pub struct PixelConfirmState {
    pub message: String,
    pub mode: ConfirmDialogMode,
    pub content_color: [f32; 4],
    pub show_overlay_background: bool,
    pub target: ConfirmTarget,
}

/// 鼠标残影拖尾采样点。
#[derive(Debug, Clone, Copy)]
pub struct CursorTrailSample {
    pub pos: [f32; 2],
    pub age: f32,
    pub kind: PixelCursorKind,
}

/// 顶栏、弹窗、Canvas、FPS、Shift+H 编辑器与自定义光标共享状态。
#[derive(Debug, Clone)]
pub struct OverlaysState {
    pub confirm_dialog: Option<PixelConfirmState>,
    pub countdown_opening_elapsed: f32,
    pub countdown_last_label: String,
    pub dead_end_elapsed: f32,
    pub dead_end_last_label: String,
    pub dead_end_sfx_fired: bool,
    pub fps_samples: Vec<f32>,
    pub fps_display: Option<f32>,
    pub fps_last_commit: f32,
    pub cursor_trail: Vec<CursorTrailSample>,
    pub cursor_last_sample_at: f32,
    pub cursor_last_sample_pos: [f32; 2],
    pub cursor_click_gif_elapsed: f32,
    pub expr_editor_open: bool,
    pub expr_editor_preview: Option<String>,
    pub expr_editor_hovered: Option<String>,
    pub expr_editor_status: Option<String>,
    pub expr_editor_script_path: Option<String>,
    pub expr_editor_line: Option<usize>,
}

impl Default for OverlaysState {
    fn default() -> Self {
        Self {
            confirm_dialog: None,
            countdown_opening_elapsed: 0.0,
            countdown_last_label: String::new(),
            dead_end_elapsed: 0.0,
            dead_end_last_label: String::new(),
            dead_end_sfx_fired: false,
            fps_samples: Vec::with_capacity(32),
            fps_display: None,
            fps_last_commit: 0.0,
            cursor_trail: Vec::with_capacity(8),
            cursor_last_sample_at: -1.0,
            cursor_last_sample_pos: [PIXEL_LOGICAL_W * 0.5, PIXEL_LOGICAL_H * 0.5],
            cursor_click_gif_elapsed: 0.0,
            expr_editor_open: false,
            expr_editor_preview: None,
            expr_editor_hovered: None,
            expr_editor_status: None,
            expr_editor_script_path: None,
            expr_editor_line: None,
        }
    }
}

/// 通用像素画中画原生 UI 完整运行时。
pub struct PixelUiRuntime {
    pub text: TextEngine,
    pub asset_roots: Vec<PathBuf>,
    pub asset_store: Option<Arc<dyn AssetStore>>,
    pub project_root: PathBuf,
    pub config: Arc<ProjectConfig>,
    pub palette: PixelThemePalette,
    pub(crate) tex_cache: HashMap<String, TextureKey>,

    pub(crate) clock: f32,
    pub(crate) last_dt: f32,
    pub(crate) frame_seq: u64,
    pub(crate) runtime_logical_size: [f32; 2],
    pub(crate) pixel_scale: [f32; 2],
    pub(crate) window_scale_factor: f32,

    pub(crate) mouse_pos: [f32; 2],
    pub(crate) mouse_down: bool,
    pub(crate) hovered_id: Option<String>,
    pub(crate) pressed_id: Option<String>,
    pub(crate) hover_blend: HashMap<String, f32>,
    pub(crate) hit_regions: Vec<PixelHitRegion>,
    pub(crate) active_cursor: PixelCursorKind,
    pub(crate) active_tooltip: Option<String>,

    pub(crate) pending_vm_commands: Vec<UiCommand>,
    pub(crate) pending_host_actions: Vec<PixelHostAction>,
    pub(crate) pending_sounds: Vec<String>,
    pub(crate) last_hover_sound_at: f32,
    pub(crate) last_slider_sound_at: f32,

    pub(crate) loading: Option<LoadingOverlayState>,
    pub(crate) main_menu: MainMenuState,
    pub(crate) dialogue: DialogueUiState,
    pub(crate) glitch: GlitchTransitionState,
    pub(crate) menu_space: MenuSpaceState,
    pub(crate) overlays: OverlaysState,
}

impl PixelUiRuntime {
    pub fn new(
        asset_roots: Vec<PathBuf>,
        asset_store: Option<Arc<dyn AssetStore>>,
        project_root: PathBuf,
        config: Arc<ProjectConfig>,
    ) -> Self {
        let mut text = TextEngine::new();
        text.register_project_fonts(&asset_roots, asset_store.as_ref(), &config.pixel_ui.fonts);
        let fallbacks = if let Some(fb) = config
            .pixel_ui
            .font_stacks
            .get("fallback")
            .filter(|v| !v.is_empty())
        {
            fb.clone()
        } else {
            config
                .pixel_ui
                .fonts
                .iter()
                .filter_map(|f| f.aliases.first().cloned())
                .collect()
        };
        text.set_pixel_font_fallbacks(fallbacks);

        let palette = PixelThemePalette::from_overrides(&config.pixel_ui.palette);
        let (lw, lh) = if config.canvas_size.is_some() {
            config.virtual_canvas_size()
        } else {
            (PIXEL_LOGICAL_W, PIXEL_LOGICAL_H)
        };
        let loading = Some(LoadingOverlayState::startup_from_config(
            &config.pixel_ui.loading,
        ));
        let mut menu_space = MenuSpaceState::default();
        menu_space.window_rect = compute_default_menu_window_rect(lw, lh);
        menu_space.last_canvas_size = [lw, lh];
        let mut overlays = OverlaysState::default();
        overlays.cursor_last_sample_pos = [lw * 0.5, lh * 0.5];

        Self {
            text,
            asset_roots,
            asset_store,
            project_root,
            config,
            palette,
            tex_cache: HashMap::new(),
            clock: 0.0,
            last_dt: 1.0 / 60.0,
            frame_seq: 0,
            runtime_logical_size: [lw, lh],
            pixel_scale: [1.0, 1.0],
            window_scale_factor: 1.0,
            mouse_pos: [lw * 0.5, lh * 0.5],
            mouse_down: false,
            hovered_id: None,
            pressed_id: None,
            hover_blend: HashMap::new(),
            hit_regions: Vec::with_capacity(64),
            active_cursor: PixelCursorKind::Default,
            active_tooltip: None,
            pending_vm_commands: Vec::new(),
            pending_host_actions: Vec::new(),
            pending_sounds: Vec::new(),
            last_hover_sound_at: -1.0,
            last_slider_sound_at: -1.0,
            loading,
            main_menu: MainMenuState::default(),
            dialogue: DialogueUiState::default(),
            glitch: GlitchTransitionState::default(),
            menu_space,
            overlays,
        }
    }

    /// 动态更新当前运行时的像素逻辑画布尺寸（仅在正有限值且有实际变化时更新，避免无意义抖动）。
    pub fn set_runtime_logical_size(&mut self, w: f32, h: f32) {
        if !w.is_finite() || !h.is_finite() || w < 1.0 || h < 1.0 {
            return;
        }
        if (self.runtime_logical_size[0] - w).abs() > 0.01
            || (self.runtime_logical_size[1] - h).abs() > 0.01
        {
            self.runtime_logical_size = [w, h];
        }
    }

    /// 返回配置中的基准像素逻辑画布尺寸（配置了 `canvas_size` 时尊重 `config.virtual_canvas_size()`，缺省为 `1920 × 1080`）。
    #[inline]
    pub fn base_logical_size(&self) -> (f32, f32) {
        if self.config.canvas_size.is_some() {
            self.config.virtual_canvas_size()
        } else {
            (PIXEL_LOGICAL_W, PIXEL_LOGICAL_H)
        }
    }

    /// 返回当前生效的动态像素逻辑画布尺寸（默认等于 `base_logical_size()`，可随窗口真实内容区比例动态更新）。
    #[inline]
    pub fn logical_size(&self) -> (f32, f32) {
        (self.runtime_logical_size[0], self.runtime_logical_size[1])
    }

    /// 返回配置的主菜单背景视频逻辑路径（若未配置则为 `None`）。
    pub fn main_menu_bg_video(&self) -> Option<&str> {
        self.config
            .pixel_ui
            .main_menu
            .bg_video
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// 返回配置的 CRT 动态扫描线视频路径（若未配置则为 `None`）。
    pub fn crt_dynamic_video(&self) -> Option<&str> {
        self.config
            .pixel_ui
            .crt
            .dynamic_video
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub(crate) fn dialogue_font_stack(&self, lang: UiLang) -> String {
        resolve_font_stack(&self.config.pixel_ui, "dialogue", lang)
    }

    pub(crate) fn dialogue_font_stack_cjk(&self) -> String {
        resolve_font_stack_exact(&self.config.pixel_ui, "dialogue")
    }

    pub(crate) fn scene_hud_font_stack(&self, lang: UiLang) -> String {
        resolve_font_stack(&self.config.pixel_ui, "hud", lang)
    }

    pub(crate) fn scene_number_font_stack(&self) -> String {
        resolve_font_stack_exact(&self.config.pixel_ui, "hud_number")
    }

    pub(crate) fn fullscreen_text_font_stack(&self, lang: UiLang) -> String {
        resolve_font_stack(&self.config.pixel_ui, "fullscreen_text", lang)
    }

    pub(crate) fn menu_font_stack(&self) -> String {
        resolve_font_stack_exact(&self.config.pixel_ui, "ui")
    }

    pub(crate) fn settings_body_font_stack(&self, lang: UiLang) -> String {
        resolve_font_stack(&self.config.pixel_ui, "settings_body", lang)
    }

    pub(crate) fn log_font_stack(&self) -> String {
        resolve_font_stack_exact(&self.config.pixel_ui, "log")
    }

    /// 取出本帧 `TextEngine` 新光栅化的字形图集上传块（由宿主写入 GPU Atlas）。
    pub fn take_text_uploads(&mut self) -> Vec<AtlasUpload> {
        self.text.take_uploads()
    }

    /// 跳过启动加载页（测试或快速调试使用）。
    pub fn dismiss_loading_for_test(&mut self) {
        self.loading = None;
    }

    /// 取消全部进行中的拖拽状态（滑块、滚动条、菜单窗口拖拽/缩放，供宿主失焦等场景调用）。
    pub fn cancel_all_drags(&mut self) {
        self.mouse_down = false;
        self.pressed_id = None;
        self.dialogue.dragging_scrollbar = false;
        let _ = menu_space::handle_menu_space_pointer_up(self);
    }

    /// 返回当前是否正在拖拽设置滑块（供宿主层防抖 CRT 动态视频重建等场景查询）。
    pub fn is_dragging_slider(&self) -> bool {
        self.menu_space.dragging_slider.is_some()
    }

    /// 取出输入处理阶段（`handle_pointer_*` / `handle_key_down` 等）暂存的待派发 VM 命令，
    /// 供宿主在每帧 `vm.dispatch` 之前提前消费，消除滑块拖动等操作的 1 帧视觉滞后。
    pub fn take_pending_vm_commands(&mut self) -> Vec<UiCommand> {
        std::mem::take(&mut self.pending_vm_commands)
    }

    /// 触发指定类型的加载过渡页（时长与分段数来自 `config.pixel_ui.loading`）。
    pub fn start_loading(&mut self, kind: LoadingKind) {
        self.cancel_all_drags();
        let cfg = &self.config.pixel_ui.loading;
        self.loading = Some(match kind {
            LoadingKind::Startup => LoadingOverlayState::startup_from_config(cfg),
            LoadingKind::NewGame => LoadingOverlayState::new_game_from_config(cfg),
            LoadingKind::Quit => LoadingOverlayState::quit_from_config(cfg),
        });
    }

    /// 解析相对资产路径（如 `"gui/say/saybox_background.png"` 或 `"Assets/gui/crt1.png"`）为 `TextureKey`，带内存缓存。
    pub(crate) fn resolve_tex(&mut self, rel: &str) -> TextureKey {
        if let Some(cached) = self.tex_cache.get(rel) {
            return cached.clone();
        }
        let clean = rel.trim().replace('\\', "/");
        let trimmed = clean.trim_start_matches('/');
        let stripped = trimmed
            .strip_prefix("Assets/")
            .or_else(|| trimmed.strip_prefix("assets/"))
            .unwrap_or(trimmed);
        let fallback_asset = if trimmed.starts_with("Assets/") || trimmed.starts_with("assets/") {
            trimmed.to_string()
        } else {
            format!("Assets/{stripped}")
        };
        let candidates = [
            trimmed.to_string(),
            stripped.to_string(),
            format!("Assets/{stripped}"),
            format!("assets/{stripped}"),
        ];
        let key = if let Some(store) = &self.asset_store {
            let mut found = None;
            for cand in &candidates {
                if store.exists(cand) {
                    found = Some(TextureKey::Asset(cand.clone()));
                    break;
                }
            }
            found.unwrap_or_else(|| TextureKey::Asset(fallback_asset.clone()))
        } else {
            let mut found = None;
            for root in &self.asset_roots {
                for cand in &candidates {
                    let full = root.join(cand);
                    if full.is_file() {
                        found = Some(TextureKey::FilePath(full.to_string_lossy().into_owned()));
                        break;
                    }
                }
                if found.is_some() {
                    break;
                }
            }
            found.unwrap_or_else(|| TextureKey::Asset(fallback_asset))
        };
        self.tex_cache.insert(rel.to_string(), key.clone());
        key
    }

    /// 查询当前 hover 插值（`0.0..=1.0`，120ms 平滑过渡）。
    pub(crate) fn hover_t(&self, id: &str) -> f32 {
        self.hover_blend.get(id).copied().unwrap_or(0.0)
    }

    pub(crate) fn push_sound(&mut self, sound_key: &str) {
        self.pending_sounds.push(sound_key.to_string());
    }

    pub(crate) fn push_vm_cmd(&mut self, cmd: UiCommand) {
        self.pending_vm_commands.push(cmd);
    }

    pub(crate) fn push_host_action(&mut self, action: PixelHostAction) {
        self.pending_host_actions.push(action);
    }

    /// 触发故障视频转场，并在结束时执行延迟动作（从 `config.pixel_ui.glitch_videos` 选片；未配置时立即执行动作）。
    pub(crate) fn trigger_glitch(
        &mut self,
        state: &UiState,
        pending_action: Option<PendingGlitchAction>,
    ) {
        self.dialogue.dragging_scrollbar = false;
        let _ = menu_space::handle_menu_space_pointer_up(self);
        if self.config.pixel_ui.glitch_videos.is_empty() {
            if let Some(act) = pending_action {
                self.execute_pending_glitch_action(act);
            }
            return;
        }
        let (duration_ms, playback_rate) = state
            .extended
            .as_ref()
            .map(|ext| {
                (
                    ext.settings.glitch_transition_duration_ms(),
                    ext.settings.glitch_playback_rate(),
                )
            })
            .unwrap_or((150, 16.0));
        self.glitch.nonce = self.glitch.nonce.wrapping_add(1).max(1);
        self.glitch.video_selector = self.glitch.video_selector.wrapping_add(1);
        let len = self.config.pixel_ui.glitch_videos.len();
        let idx = ((self.glitch.video_selector ^ self.frame_seq) as usize) % len;
        let video_path = self.config.pixel_ui.glitch_videos[idx].clone();
        self.glitch.active = true;
        self.glitch.elapsed = 0.0;
        self.glitch.duration_secs = duration_ms as f32 / 1000.0;
        self.glitch.fallback_timeout_secs = 1.5;
        self.glitch.pending_action = pending_action;
        self.glitch.pending_request = Some(PixelGlitchRequest {
            video_path,
            playback_rate,
            duration_ms,
            nonce: self.glitch.nonce,
        });
    }

    /// 打开统一退出确认弹窗（供顶栏关闭键与主菜单 `QUIT` 复用）。
    pub(crate) fn open_exit_confirm(&mut self, state: &UiState) {
        let lang = UiLang::from_script_lang(&state.settings.script_language);
        let msg = if state.in_game {
            ui_text(UiTextKey::ConfirmExitWithProgress, lang)
        } else {
            ui_text(UiTextKey::ConfirmExitSimple, lang)
        };
        let color = self.palette.brand_purple_speaker;
        self.open_confirm_dialog(
            msg.to_string(),
            ConfirmDialogMode::YesNo,
            color,
            true,
            ConfirmTarget::QuitGame,
        );
    }

    /// 打开自定义确认弹窗（供菜单空间/日志跳转/删除存档复用）。
    pub(crate) fn open_confirm_dialog(
        &mut self,
        message: String,
        mode: ConfirmDialogMode,
        content_color: [f32; 4],
        show_overlay_background: bool,
        target: ConfirmTarget,
    ) {
        self.dialogue.dragging_scrollbar = false;
        let _ = menu_space::handle_menu_space_pointer_up(self);
        self.overlays.confirm_dialog = Some(PixelConfirmState {
            message,
            mode,
            content_color,
            show_overlay_background,
            target,
        });
    }

    /// 同步 VM 的 `state.screen` 到 `menu_space.active_tab`（保证热键或外部切屏时 UI 同步）。
    fn sync_menu_space_from_screen(&mut self, state: &UiState) {
        if let Some(tab) = MenuSpaceTab::from_screen(state.screen) {
            if self.menu_space.active_tab != Some(tab) {
                let _ = menu_space::handle_menu_space_pointer_up(self);
                self.menu_space.active_tab = Some(tab);
                self.menu_space.standalone_log = tab == MenuSpaceTab::Log;
                if tab == MenuSpaceTab::Log {
                    self.menu_space.log_opened_at = self.clock;
                    self.menu_space.log_selected_index =
                        state.history.len().checked_sub(1);
                }
            }
        } else if matches!(state.screen, ActiveScreen::MainMenu | ActiveScreen::Dialogue) {
            if self.menu_space.active_tab.is_some() {
                let _ = menu_space::handle_menu_space_pointer_up(self);
            }
            self.menu_space.active_tab = None;
            self.menu_space.standalone_log = false;
        }
    }

    /// 每帧更新计时器、悬停插值、加载页与故障转场状态。
    fn tick_timers(&mut self, state: &UiState, host: &PixelHostInput) {
        let dt = host.dt.clamp(0.0, 0.1);
        self.last_dt = dt;
        self.clock += dt;
        self.frame_seq = self.frame_seq.wrapping_add(1);
        self.pixel_scale = [
            host.pixel_scale[0].max(0.5),
            host.pixel_scale[1].max(0.5),
        ];
        self.window_scale_factor = host.window_scale_factor.max(0.5);

        // 同步 OpenType Locale
        let lang = UiLang::from_script_lang(&state.settings.script_language);
        self.text.set_locale(lang.bcp47());

        // 悬停插值（120ms 过渡）
        let step = dt / 0.12;
        let hovered_now = self.hovered_id.clone();
        self.hover_blend.retain(|id, val| {
            if hovered_now.as_deref() == Some(id.as_str()) {
                *val = (*val + step).min(1.0);
                true
            } else {
                *val = (*val - step).max(0.0);
                *val > 0.001
            }
        });
        if let Some(hid) = hovered_now {
            let entry = self.hover_blend.entry(hid).or_insert(0.0);
            *entry = (*entry + step).min(1.0);
        }

        // 鼠标残影衰减（生命周期 180ms）
        for s in &mut self.overlays.cursor_trail {
            s.age += dt;
        }
        self.overlays.cursor_trail.retain(|s| s.age < 0.18);

        // 点击态 GIF 计时
        if matches!(
            self.active_cursor,
            PixelCursorKind::Click | PixelCursorKind::TooltipOnly
        ) {
            self.overlays.cursor_click_gif_elapsed += dt;
        } else {
            self.overlays.cursor_click_gif_elapsed = 0.0;
        }

        // 播控闪现计时器（暂停 / 下一选项各 1200ms）
        if self.dialogue.last_auto_mode && !state.dialogue.auto_mode {
            self.dialogue.pause_flash_timer = 1.2;
        }
        self.dialogue.last_auto_mode = state.dialogue.auto_mode;
        if self.dialogue.pause_flash_timer > 0.0 {
            self.dialogue.pause_flash_timer = (self.dialogue.pause_flash_timer - dt).max(0.0);
        }
        if self.dialogue.next_choice_flash_timer > 0.0 {
            self.dialogue.next_choice_flash_timer =
                (self.dialogue.next_choice_flash_timer - dt).max(0.0);
        }

        // 推进加载页状态机
        main_menu::tick_loading(self, state, host, dt);

        // 推进故障转场状态机
        if self.glitch.active {
            self.glitch.elapsed += dt;
            let done_by_host =
                !host.glitch_active && self.glitch.elapsed >= self.glitch.duration_secs;
            let done_by_progress = host.glitch_active && host.glitch_progress >= 0.999;
            let done_by_timeout = self.glitch.elapsed >= self.glitch.fallback_timeout_secs;
            if done_by_host || done_by_progress || done_by_timeout {
                self.glitch.active = false;
                if let Some(act) = self.glitch.pending_action.take() {
                    self.execute_pending_glitch_action(act);
                }
            }
        }
    }

    fn execute_pending_glitch_action(&mut self, action: PendingGlitchAction) {
        match action {
            PendingGlitchAction::OpenMenuTab(tab) => {
                self.dialogue.dragging_scrollbar = false;
                let _ = menu_space::handle_menu_space_pointer_up(self);
                self.menu_space.active_tab = Some(tab);
                self.menu_space.standalone_log = tab == MenuSpaceTab::Log;
                self.push_vm_cmd(UiCommand::OpenScreen(tab.to_screen()));
            }
            PendingGlitchAction::CloseMenuSpace => {
                self.dialogue.dragging_scrollbar = false;
                let _ = menu_space::handle_menu_space_pointer_up(self);
                self.menu_space.active_tab = None;
                self.menu_space.standalone_log = false;
                self.push_vm_cmd(UiCommand::CloseOverlay);
            }
            PendingGlitchAction::SubmitVmCommand(cmd) => {
                self.push_vm_cmd(cmd);
            }
        }
    }

    /// 构造整帧 `UiDrawCommand`（按 11 层总 Z-Order 编排）。
    pub fn build_frame(
        &mut self,
        state: &UiState,
        host: &PixelHostInput,
    ) -> PixelFrameOutput {
        self.tick_timers(state, host);
        self.sync_menu_space_from_screen(state);

        self.hit_regions.clear();
        let mut cmds: Vec<UiDrawCommand> = Vec::with_capacity(256);
        let (logical_w, logical_h) = self.logical_size();
        if (self.menu_space.last_canvas_size[0] - logical_w).abs() > 0.5
            || (self.menu_space.last_canvas_size[1] - logical_h).abs() > 0.5
        {
            self.menu_space.window_rect = compute_default_menu_window_rect(logical_w, logical_h);
            self.menu_space.last_canvas_size = [logical_w, logical_h];
        }

        let is_main_menu = state.screen == ActiveScreen::MainMenu && !state.in_game;
        let top_bar_height_px = compute_top_bar_height_px_with_dpi(
            host.is_fullscreen,
            self.pixel_scale,
            self.window_scale_factor,
        );
        let top_bar_virtual_height = compute_top_bar_logical_height_with_dpi(
            host.is_fullscreen,
            self.pixel_scale,
            self.window_scale_factor,
        );

        // 决定当前是否处于画中画舞台模式（游戏内非主菜单且有场景背景）
        let has_stage_bg = state.in_game
            && state.screen != ActiveScreen::MainMenu
            && !state.video_playing
            && state
                .extended
                .as_ref()
                .and_then(|ext| ext.location_key.as_deref())
                .is_some_and(|k| !k.trim().is_empty() && !k.trim().starts_with('#'));

        let (stage_rect, stage_border) = if has_stage_bg {
            let (rect, u_scale) =
                stage_dialogue::compute_stage_frame_rect(logical_w, logical_h, true);
            self.dialogue.stage_frame_rect = Some(rect);
            let border_w = (2.0 * u_scale).clamp(1.5, 6.0);
            (Some(rect), Some((rect, border_w)))
        } else {
            self.dialogue.stage_frame_rect = None;
            (None, None)
        };

        let is_countdown_popup = matches!(
            state.extended.as_ref().and_then(|ext| ext.popup.as_ref()),
            Some(SpecialPopupState::Countdown { .. })
        );
        let stage_backdrop_asset = if stage_rect.is_some()
            || (state.in_game && !is_main_menu && !state.video_playing && is_countdown_popup)
        {
            self.config
                .pixel_ui
                .stage_backdrop
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            None
        };

        // ========== Layer 1: 底层背景（主菜单视频或场景外围底图） ==========
        // 未进入局内时（含从主菜单打开的窗口态 LOAD/SETTINGS/ABOUT/GALLERY）保持主菜单视频透出底层
        let mut want_bg_video = false;
        let mut want_bg_video_seek = None;
        if !state.in_game {
            want_bg_video = self.main_menu_bg_video().is_some();
            want_bg_video_seek = main_menu::draw_main_menu(self, state, host, &mut cmds);
        }

        // ========== Layer 2: 画中画舞台外挂 Chrome（地点/状态/星点分割线；外边框由渲染器绘在立绘下） ==========
        if let Some(frame_rect) = stage_rect {
            stage_dialogue::draw_stage_chrome(self, state, frame_rect, false, &mut cmds);
        }

        // ========== Layer 3: 持续性 ScriptCanvas 层（pixel_rain / vignette_veil） ==========
        if state.in_game {
            overlays::draw_persistent_canvas(self, state, &mut cmds);
        }

        // ========== Layer 4: 全屏文字演出覆层（stage.fullscreen_text） ==========
        if state.in_game {
            overlays::draw_fullscreen_text(self, state, &mut cmds);
        }

        // ========== Layer 5: 对话框 + 分支选项菜单 + 播控状态指示器 ==========
        if state.in_game && !is_main_menu {
            let show_dialogue = state.dialogue.visible
                && state
                    .extended
                    .as_ref()
                    .and_then(|ext| ext.fullscreen_text.as_ref())
                    .is_none();
            if show_dialogue {
                stage_dialogue::draw_dialogue_box(self, state, &mut cmds);
            }
            if !state.choices.is_empty()
                && state
                    .extended
                    .as_ref()
                    .and_then(|ext| ext.popup.as_ref())
                    .is_none()
            {
                stage_dialogue::draw_branch_choices(self, state, &mut cmds);
            }
            stage_dialogue::draw_status_indicator(self, state, &mut cmds);
        }

        // ========== Layer 6: 阻塞式 ScriptCanvas 层（character_pan 等） ==========
        if state.in_game {
            overlays::draw_blocking_canvas(self, state, &mut cmds);
        }

        // ========== Layer 7: 统一菜单空间（Save / Load / Gallery / Settings / About / Log） ==========
        if self.menu_space.active_tab.is_some() {
            menu_space::draw_menu_space(self, state, host, &mut cmds);
        }

        // ========== Layer 8: 倒计时/DeadEnd 特殊弹窗 & 二次确认弹窗 ==========
        overlays::draw_special_popups(self, state, &mut cmds);
        overlays::draw_confirm_dialog(self, state, &mut cmds);

        // ========== Layer 9: 分段加载过渡页 & 故障视频转场 ==========
        if self.loading.is_some() {
            main_menu::draw_loading_screen(self, &mut cmds);
        }
        if self.glitch.active || host.glitch_active {
            cmds.push(UiDrawCommand::GlitchVideo {
                rect: [0.0, 0.0, logical_w, logical_h],
                opacity: 1.0,
            });
        }

        // ========== Layer 10: 独立顶部自定义窗口标题栏 + FPS 浮层 + Shift+H 表情编辑器 ==========
        let mut top_bar_cmds: Vec<UiDrawCommand> = Vec::with_capacity(24);
        if !host.is_fullscreen {
            overlays::draw_top_bar(self, state, host, top_bar_virtual_height, &mut top_bar_cmds);
        }
        overlays::draw_fps_overlay(self, state, host, &mut cmds);
        overlays::draw_expression_editor(self, state, host, &mut cmds);

        // 刷新当前光标与 Tooltip 命中
        self.refresh_hover_and_cursor(host);

        // ========== Layer 11: 全局最顶层九宫格 Tooltip + 自定义像素鼠标与残影 ==========
        overlays::draw_tooltip_and_cursor(
            self,
            host,
            top_bar_virtual_height,
            &mut cmds,
            &mut top_bar_cmds,
        );

        // 计算 CRT 双层扫描线参数
        let crt_params = self.build_crt_request(state, top_bar_virtual_height);
        let want_glitch_trigger = self.glitch.pending_request.take();

        let needs_redraw = !state.in_game
            || self.loading.is_some()
            || self.glitch.active
            || host.glitch_active
            || self.menu_space.active_tab == Some(MenuSpaceTab::Settings)
            || self.menu_space.about_glitch_timer > 0.0
            || !self.overlays.cursor_trail.is_empty()
            || self.dialogue.fade_in_elapsed < 0.26
            || self.dialogue.pause_flash_timer > 0.0
            || self.dialogue.next_choice_flash_timer > 0.0
            || state.dialogue.visible
            || state
                .extended
                .as_ref()
                .is_some_and(|ext| {
                    ext.active_canvas.is_some()
                        || ext.fullscreen_text.is_some()
                        || ext.popup.is_some()
                        || ext.settings.crt_animated_level > 0
                });

        PixelFrameOutput {
            commands: cmds,
            top_bar_commands: top_bar_cmds,
            top_bar_height_px,
            top_bar_virtual_height,
            vm_commands: std::mem::take(&mut self.pending_vm_commands),
            host_actions: std::mem::take(&mut self.pending_host_actions),
            sounds: std::mem::take(&mut self.pending_sounds),
            stage_viewport_active: stage_rect.is_some(),
            stage_viewport_rect: stage_rect,
            stage_backdrop_asset,
            stage_border,
            crt_params,
            want_bg_video,
            want_bg_video_seek,
            want_glitch_trigger,
            cursor_visible: false, // 由自定义像素鼠标接管
            needs_redraw,
        }
    }

    /// 生成不含菜单空间、弹窗、顶栏与鼠标光标的纯「画中画舞台外挂 Chrome + 对话框」UI 绘制指令，
    /// 供 `save_thumbnail_include_ui == true` 时离屏截取存档缩略图使用。
    pub fn build_save_thumbnail_commands(&mut self, state: &UiState) -> Vec<UiDrawCommand> {
        let mut cmds: Vec<UiDrawCommand> = Vec::with_capacity(128);
        if !state.in_game {
            return cmds;
        }
        let saved_hits = std::mem::take(&mut self.hit_regions);
        let saved_stage_rect = self.dialogue.stage_frame_rect;
        let (logical_w, logical_h) = self.logical_size();

        let has_stage_bg = !state.video_playing
            && state
                .extended
                .as_ref()
                .and_then(|ext| ext.location_key.as_deref())
                .is_some_and(|k| !k.trim().is_empty() && !k.trim().starts_with('#'));
        if has_stage_bg {
            let (rect, _uscale) =
                stage_dialogue::compute_stage_frame_rect(logical_w, logical_h, true);
            self.dialogue.stage_frame_rect = Some(rect);
            stage_dialogue::draw_stage_chrome(self, state, rect, true, &mut cmds);
        } else {
            self.dialogue.stage_frame_rect = None;
        }

        overlays::draw_persistent_canvas(self, state, &mut cmds);
        overlays::draw_fullscreen_text(self, state, &mut cmds);

        let show_dialogue = state.dialogue.visible
            && state
                .extended
                .as_ref()
                .and_then(|ext| ext.fullscreen_text.as_ref())
                .is_none();
        if show_dialogue {
            stage_dialogue::draw_dialogue_box(self, state, &mut cmds);
        }

        self.hit_regions = saved_hits;
        self.dialogue.stage_frame_rect = saved_stage_rect;
        cmds
    }

    fn build_crt_request(&mut self, state: &UiState, top_inset: f32) -> PixelCrtRequest {
        let (static_level, anim_level) = state
            .extended
            .as_ref()
            .map(|ext| (ext.settings.crt_level, ext.settings.crt_animated_level))
            .unwrap_or((10, 10));
        let static_mult = (static_level.min(10) as f32 / 10.0) * 0.75;
        let anim_mult = (anim_level.min(10) as f32 / 10.0) * 0.75;
        let static_opacity = (0.10 * static_mult).clamp(0.0, 1.0);
        let dynamic_opacity = (0.20 * anim_mult).clamp(0.0, 1.0);
        let enabled = static_level > 0 || anim_level > 0;
        let static_path = self
            .config
            .pixel_ui
            .crt
            .static_texture
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let static_texture = if static_level > 0 {
            static_path.map(|p| self.resolve_tex(&p))
        } else {
            None
        };
        PixelCrtRequest {
            enabled,
            static_opacity,
            dynamic_opacity,
            static_texture,
            top_inset,
        }
    }

    /// 命中测试顶层控件，更新 `hovered_id`、`active_cursor`、`active_tooltip` 与 hover 音效。
    fn refresh_hover_and_cursor(&mut self, host: &PixelHostInput) {
        let mut hit_found: Option<&PixelHitRegion> = None;
        for region in self.hit_regions.iter().rev() {
            if region.contains(self.mouse_pos) {
                hit_found = Some(region);
                break;
            }
        }

        let new_hovered_id = hit_found.map(|r| r.id.clone());
        let new_tooltip = hit_found.and_then(|r| r.tooltip.clone());
        let want_hover_sfx = hit_found.is_some_and(|r| r.hover_sound);
        let new_cursor = if let Some(edge) = host.window_resize_edge {
            PixelCursorKind::from_resize_edge(edge)
        } else if let Some(r) = hit_found {
            if r.tooltip.is_some() {
                PixelCursorKind::TooltipOnly
            } else {
                r.cursor
            }
        } else {
            PixelCursorKind::Default
        };

        if new_hovered_id != self.hovered_id {
            if new_hovered_id.is_some()
                && want_hover_sfx
                && self.clock - self.last_hover_sound_at >= 0.045
            {
                self.pending_sounds.push(sfx::HOVER.to_string());
                self.last_hover_sound_at = self.clock;
            }
            self.hovered_id = new_hovered_id;
        }
        self.active_cursor = new_cursor;
        self.active_tooltip = new_tooltip;
    }

    // ==================== 外部事件输入入口 ====================

    pub fn handle_pointer_move(&mut self, pos: [f32; 2], state: &UiState) {
        self.mouse_pos = pos;
        let dx = pos[0] - self.overlays.cursor_last_sample_pos[0];
        let dy = pos[1] - self.overlays.cursor_last_sample_pos[1];
        if (dx * dx + dy * dy).sqrt() >= 3.0
            && self.clock - self.overlays.cursor_last_sample_at >= 0.016
            && self.active_tooltip.is_none()
        {
            self.overlays.cursor_last_sample_pos = pos;
            self.overlays.cursor_last_sample_at = self.clock;
            if self.overlays.cursor_trail.len() >= 7 {
                self.overlays.cursor_trail.remove(0);
            }
            self.overlays.cursor_trail.push(CursorTrailSample {
                pos,
                age: 0.0,
                kind: self.active_cursor,
            });
        }

        // 对话框简易滚动条拖拽
        if self.dialogue.dragging_scrollbar {
            if !self.mouse_down
                || self.menu_space.active_tab.is_some()
                || self.overlays.confirm_dialog.is_some()
                || state.confirm.is_some()
                || self.glitch.active
            {
                self.dialogue.dragging_scrollbar = false;
            } else if self.dialogue.max_scroll > 0.5 {
                let tr = self.dialogue.scrollbar_track_rect;
                let frac = ((pos[1] - tr[1]) / tr[3].max(1.0)).clamp(0.0, 1.0);
                self.dialogue.scroll_offset = frac * self.dialogue.max_scroll;
                return;
            }
        }

        // 委托给菜单空间处理窗口拖拽/缩放、滑块与滚动条拖拽
        let _ = menu_space::handle_menu_space_pointer_move(self, pos, state);
    }

    pub fn handle_pointer_down(&mut self, pos: [f32; 2], right_button: bool, state: &UiState) {
        self.mouse_pos = pos;

        // 加载页或故障转场中拦截全部鼠标点击
        if self.loading.is_some() || self.glitch.active {
            return;
        }

        // 右键逻辑：关闭菜单空间或关闭表情编辑器或隐藏对话栏
        if right_button {
            self.dialogue.dragging_scrollbar = false;
            let _ = menu_space::handle_menu_space_pointer_up(self);
            if self.overlays.expr_editor_open {
                self.overlays.expr_editor_open = false;
                self.overlays.expr_editor_preview = None;
                return;
            }
            if self.overlays.confirm_dialog.is_some() {
                self.overlays.confirm_dialog = None;
                self.push_sound(sfx::BACK);
                return;
            }
            if self.menu_space.active_tab.is_some() {
                self.push_sound(sfx::BACK);
                self.trigger_glitch(state, Some(PendingGlitchAction::CloseMenuSpace));
                return;
            }
            if state.in_game && state.screen == ActiveScreen::Dialogue {
                self.push_vm_cmd(UiCommand::ToggleHideUi);
            }
            return;
        }

        self.mouse_down = true;
        let hit = self
            .hit_regions
            .iter()
            .rev()
            .find(|r| r.contains(pos))
            .cloned();

        if let Some(region) = hit {
            self.pressed_id = Some(region.id.clone());
            self.dispatch_hit_action(&region.action, pos, state);
            return;
        }

        // 无命中控件时，若处于游戏对白界面且无弹窗/菜单，左键推进对白
        if state.in_game
            && state.screen == ActiveScreen::Dialogue
            && self.menu_space.active_tab.is_none()
            && self.overlays.confirm_dialog.is_none()
            && state.choices.is_empty()
            && state
                .extended
                .as_ref()
                .and_then(|ext| ext.popup.as_ref())
                .is_none()
        {
            if state.dialogue.hidden {
                self.push_vm_cmd(UiCommand::ToggleHideUi);
            } else {
                self.push_vm_cmd(UiCommand::Advance);
            }
        }
    }

    pub fn handle_pointer_up(&mut self, pos: [f32; 2], _state: &UiState) {
        self.mouse_pos = pos;
        self.cancel_all_drags();
    }

    pub fn handle_double_click(&mut self, pos: [f32; 2], state: &UiState) {
        self.mouse_pos = pos;
        if self.loading.is_some() || self.glitch.active {
            return;
        }

        // 优先查询当前命中热区：仅当命中顶栏空白拖拽区（TopBarDrag）且非全屏时切换窗口等比最大化/还原，
        // 严格排除右上角 3 颗按钮与 8 方向缩放边缘，且绝不切入原生全屏。
        let hit_action = self
            .hit_regions
            .iter()
            .rev()
            .find(|r| r.contains(pos))
            .map(|r| r.action.clone());
        if matches!(hit_action, Some(HitAction::TopBarDrag)) {
            if !state.settings.fullscreen {
                self.push_host_action(PixelHostAction::ToggleMaximizeWindow);
            }
            return;
        }
        if matches!(
            hit_action,
            Some(
                HitAction::TopBarMinimize
                    | HitAction::TopBarToggleFullscreen
                    | HitAction::TopBarClose
                    | HitAction::WindowResizeEdge(_)
            )
        ) {
            return;
        }

        // 主菜单双击跳过开场直接跳转到配置的循环起点
        if state.screen == ActiveScreen::MainMenu
            && !state.in_game
            && self.menu_space.active_tab.is_none()
            && self.overlays.confirm_dialog.is_none()
        {
            if main_menu::try_skip_main_menu_intro(self) {
                return;
            }
        }
        // 对话框滚动条区域双击回到底部（须在无菜单空间/无确认弹窗的局内对话界面生效）
        if self.menu_space.active_tab.is_none()
            && self.overlays.confirm_dialog.is_none()
            && state.in_game
            && state.screen == ActiveScreen::Dialogue
            && self.dialogue.max_scroll > 0.5
            && point_in_rect(pos, self.dialogue.scrollbar_track_rect)
        {
            self.dialogue.scroll_offset = self.dialogue.max_scroll;
            return;
        }
        // 未命中任何专用双击热区时，回落为普通左键点击（防止快速连点推进剧情被双击吞掉）
        self.handle_pointer_down(pos, false, state);
    }

    pub fn handle_scroll(&mut self, delta_y: f32, state: &UiState) {
        if self.loading.is_some() || self.glitch.active || self.overlays.confirm_dialog.is_some() {
            return;
        }
        if self.menu_space.active_tab.is_some() {
            let _ = menu_space::handle_menu_space_scroll(self, state, delta_y);
            return;
        }
        // 游戏内对话界面：先优先滚动超过 3 行的当前对白正文；否则执行滚轮回退/打开日志或推进
        if state.in_game && state.screen == ActiveScreen::Dialogue && state.dialogue.visible {
            let (lw, lh) = self.logical_size();
            let vp = stage_dialogue::dialogue_text_viewport_rect_for_canvas(state, lw, lh);
            if self.dialogue.max_scroll > 0.5 && point_in_rect(self.mouse_pos, vp) {
                let next = (self.dialogue.scroll_offset - delta_y * 36.0)
                    .clamp(0.0, self.dialogue.max_scroll);
                self.dialogue.scroll_offset = next;
                return;
            }
            if delta_y > 0.0 {
                if state.settings.mouse_wheel_mode == "history" {
                    self.trigger_glitch(
                        state,
                        Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Log)),
                    );
                } else {
                    self.push_vm_cmd(UiCommand::Rollback);
                }
            } else if delta_y < 0.0 && state.choices.is_empty() {
                self.push_vm_cmd(UiCommand::Advance);
            }
        }
    }

    pub fn handle_key_down(&mut self, key: &str, shift: bool, state: &UiState, is_dev_mode: bool) {
        if self.loading.is_some() || self.glitch.active {
            return;
        }
        // 优先交覆盖层（Shift+H、弹窗、全屏文字）
        if overlays::handle_overlay_key(self, state, is_dev_mode, key, shift) {
            return;
        }
        // 菜单空间按键（Esc 关闭、LOG 上下键/Enter）
        if self.menu_space.active_tab.is_some() {
            if menu_space::handle_menu_space_key(self, state, key) {
                return;
            }
        }

        // 游戏内分支选项与对白快捷键
        if state.in_game && state.screen == ActiveScreen::Dialogue {
            if !state.choices.is_empty()
                && state
                    .extended
                    .as_ref()
                    .and_then(|ext| ext.popup.as_ref())
                    .is_none()
            {
                let count = state.choices.len();
                match key {
                    "ArrowUp" | "Up" => {
                        let next = match self.dialogue.selected_choice {
                            Some(i) if i > 0 => i - 1,
                            _ => count.saturating_sub(1),
                        };
                        self.dialogue.selected_choice = Some(next);
                        self.push_sound(sfx::HOVER);
                        return;
                    }
                    "ArrowDown" | "Down" => {
                        let next = match self.dialogue.selected_choice {
                            Some(i) => (i + 1) % count,
                            None => 0,
                        };
                        self.dialogue.selected_choice = Some(next);
                        self.push_sound(sfx::HOVER);
                        return;
                    }
                    "Enter" | "NumpadEnter" | "Space" => {
                        let idx = self.dialogue.selected_choice.unwrap_or(0).min(count - 1);
                        if let Some(item) = state.choices.get(idx) {
                            self.push_sound(sfx::CLICK);
                            self.push_vm_cmd(UiCommand::Choose(item.index));
                            self.dialogue.selected_choice = None;
                        }
                        return;
                    }
                    _ => {}
                }
            } else {
                match key {
                    "Enter" | "NumpadEnter" | "Space" => {
                        self.push_vm_cmd(UiCommand::Advance);
                        return;
                    }
                    "Escape" => {
                        self.push_sound(sfx::CLICK);
                        self.trigger_glitch(
                            state,
                            Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Settings)),
                        );
                        return;
                    }
                    "h" | "H" if !shift => {
                        self.push_vm_cmd(UiCommand::ToggleHideUi);
                        return;
                    }
                    _ => {}
                }
            }
        }
    }

    /// 宿主窗口关闭请求（Alt+F4 / Cmd+Q / 系统关闭按钮）统一走退出确认弹窗。
    pub fn handle_close_requested(&mut self, state: &UiState) {
        self.cancel_all_drags();
        if self.loading.as_ref().is_some_and(|l| l.kind == LoadingKind::Quit) {
            return;
        }
        self.push_sound(sfx::BACK);
        self.open_exit_confirm(state);
    }

    fn dispatch_hit_action(&mut self, action: &HitAction, pos: [f32; 2], state: &UiState) {
        if overlays::handle_overlay_action(self, state, action) {
            return;
        }
        if menu_space::handle_menu_space_action(self, state, action) {
            return;
        }

        match action {
            HitAction::MainMenuStart => {
                self.push_sound(sfx::CLICK);
                self.start_loading(LoadingKind::NewGame);
                self.push_vm_cmd(UiCommand::StartGame);
            }
            HitAction::MainMenuLoad => {
                self.push_sound(sfx::CLICK);
                self.trigger_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Load)),
                );
            }
            HitAction::MainMenuSettings => {
                self.push_sound(sfx::CLICK);
                self.trigger_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Settings)),
                );
            }
            HitAction::MainMenuAbout => {
                self.push_sound(sfx::CLICK);
                self.trigger_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::About)),
                );
            }
            HitAction::MainMenuGallery => {
                self.push_sound(sfx::CLICK);
                self.trigger_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Gallery)),
                );
            }
            HitAction::MainMenuQuit => {
                self.push_sound(sfx::BACK);
                self.open_exit_confirm(state);
            }
            HitAction::MainMenuBackdrop => {
                // 双击检测兜底（若宿主未单独调 handle_double_click）
                let dt = self.clock - self.main_menu.last_click_at;
                let dx = pos[0] - self.main_menu.last_click_pos[0];
                let dy = pos[1] - self.main_menu.last_click_pos[1];
                if dt > 0.0 && dt <= 0.35 && (dx * dx + dy * dy).sqrt() <= 24.0 {
                    let _ = main_menu::try_skip_main_menu_intro(self);
                }
                self.main_menu.last_click_at = self.clock;
                self.main_menu.last_click_pos = pos;
            }
            HitAction::DialogueAdvance => {
                self.push_vm_cmd(UiCommand::Advance);
            }
            HitAction::DialogueHide | HitAction::DialogueShow => {
                self.push_sound(sfx::CLICK);
                self.push_vm_cmd(UiCommand::ToggleHideUi);
            }
            HitAction::DialogueQuickSave => {
                self.push_sound(sfx::CLICK);
                self.push_vm_cmd(UiCommand::QuickSave);
            }
            HitAction::DialogueQuickLoad => {
                self.push_sound(sfx::CLICK);
                self.trigger_glitch(
                    state,
                    Some(PendingGlitchAction::SubmitVmCommand(UiCommand::QuickLoad)),
                );
            }
            HitAction::DialogueSave => {
                self.push_sound(sfx::CLICK);
                self.trigger_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Save)),
                );
            }
            HitAction::DialogueLoad => {
                self.push_sound(sfx::CLICK);
                self.trigger_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Load)),
                );
            }
            HitAction::DialogueSettings => {
                self.push_sound(sfx::CLICK);
                self.trigger_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Settings)),
                );
            }
            HitAction::DialogueFastForward => {
                self.push_sound(sfx::CLICK);
                self.push_vm_cmd(UiCommand::ToggleSkip);
            }
            HitAction::DialogueNextChoice => {
                self.push_sound(sfx::CLICK);
                self.dialogue.next_choice_flash_timer = 1.2;
                self.push_vm_cmd(UiCommand::ToggleSkip);
            }
            HitAction::DialogueToggleAuto => {
                self.push_sound(sfx::CLICK);
                self.push_vm_cmd(UiCommand::ToggleAuto);
            }
            HitAction::DialogueToggleLock => {
                self.push_sound(sfx::ADJUST);
                self.push_vm_cmd(UiCommand::TogglePlaybackLock);
            }
            HitAction::DialogueOpenLog => {
                self.push_sound(sfx::CLICK);
                self.trigger_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Log)),
                );
            }
            HitAction::DialogueScrollbarTrack { track_rect } => {
                let dt = self.clock - self.dialogue.last_scrollbar_click_at;
                self.dialogue.last_scrollbar_click_at = self.clock;
                if dt > 0.0 && dt <= 0.35 {
                    self.dialogue.scroll_offset = self.dialogue.max_scroll;
                } else if self.dialogue.max_scroll > 0.5 {
                    self.dialogue.dragging_scrollbar = true;
                    self.dialogue.scrollbar_track_rect = *track_rect;
                    let frac = ((pos[1] - track_rect[1]) / track_rect[3].max(1.0)).clamp(0.0, 1.0);
                    self.dialogue.scroll_offset = frac * self.dialogue.max_scroll;
                }
            }
            HitAction::BranchChoice(choice_index) => {
                self.push_sound(sfx::CLICK);
                self.dialogue.selected_choice = None;
                self.push_vm_cmd(UiCommand::Choose(*choice_index));
            }
            _ => {}
        }
    }
}
