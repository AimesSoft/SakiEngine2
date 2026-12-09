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

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use saki_assets::{AssetStore, LoadingPixelConfig, ProjectConfig};
use saki_renderer::{CrtOverlayParams, TextureKey, UiDrawCommand};
use saki_vm::{
    ActiveScreen, GraphicsBackendChoice, HiddenUiGestureAction, HiddenUiGestureState,
    SpecialPopupState, UiCommand, UiState,
};

pub use crate::pixel_ui::draw_helpers::PixelCursorKind;
use crate::pixel_ui::draw_helpers::{
    HitAction, PixelHitRegion, PixelThemePalette, point_in_rect, sfx,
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

/// 原生自定义光标与点击波纹 GIF 的屏幕逻辑点（dp）基准尺寸（对齐原版 Flutter 实现）。
pub const NATIVE_CURSOR_DP: f32 = 37.0;
pub const CLICK_GIF_W_DP: f32 = 49.0;
pub const CLICK_GIF_H_DP: f32 = 25.0;

/// GPU 自绘鼠标拖尾参数（对齐原版 Flutter：上限 7 帧、寿命 180ms、最小采样步距 3dp、最小采样间隔 16ms、起始透明度 0.5）。
pub const CURSOR_TRAIL_MAX_SAMPLES: usize = 7;
pub const CURSOR_TRAIL_LIFETIME_SECS: f32 = 0.18;
pub const CURSOR_TRAIL_MIN_DISTANCE_DP: f32 = 3.0;
pub const CURSOR_TRAIL_MIN_INTERVAL_SECS: f32 = 0.016;
pub const CURSOR_TRAIL_MAX_ALPHA: f32 = 0.5;

/// 单条 GPU 鼠标拖尾采样点（记录移动前的旧坐标、所在区域、光标形态与创建时间戳）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorTrailSample {
    pub x_v: f32,
    pub y_v: f32,
    pub x_dp: f32,
    pub y_dp: f32,
    pub in_top_bar: bool,
    pub kind: PixelCursorKind,
    pub created_at_secs: f32,
}

/// 判断当前是否应隐藏 OS 原生系统光标（仅在鼠标处于窗口内且处于 `TooltipOnly` 态时隐藏；
/// `Click` 态保留 OS 自定义主光标并由 GPU 仅在其右侧叠加循环 `mouse_click.gif`）。
#[inline]
pub(crate) fn cursor_hides_system_cursor(
    cursor_in_window: bool,
    cursor: PixelCursorKind,
) -> bool {
    cursor_in_window && matches!(cursor, PixelCursorKind::TooltipOnly)
}

/// 判断当前是否启用混合光标的悬停 GPU 动效叠层（`Click` 右侧叠加 `mouse_click.gif`，`TooltipOnly` 居中绘制 `mouse_click.gif` + 气泡）。
#[inline]
pub(crate) fn cursor_uses_gpu_hover_overlay(
    cursor_in_window: bool,
    cursor: PixelCursorKind,
) -> bool {
    cursor_in_window && matches!(cursor, PixelCursorKind::Click | PixelCursorKind::TooltipOnly)
}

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
    /// 虚拟画布上的目标作用矩形 `[x, y, w, h]`；`None` 表示全屏，`Some(rect)` 表示仅作用于该窗口矩形（如 `windowed` 菜单开关转场）。
    pub target_rect: Option<[f32; 4]>,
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
    /// 画中画舞台外挂 Chrome 绘制指令（左上地点徽标、右上状态 HUD、底部 `gui/say/line.png` 星点分割线），
    /// 由渲染器在舞台背景与破框立绘之间绘制，彻底避免星点分割线遮挡向下破框的角色立绘。
    pub stage_chrome_commands: Vec<UiDrawCommand>,
    /// 独立顶部自定义窗口标题栏绘制指令（绘制在游戏画布上方独立区域，全屏时为空）。
    pub top_bar_commands: Vec<UiDrawCommand>,
    /// 独立顶栏真实物理像素高度（窗口态 `30.0dp * sf` 钳位：96DPI 720p=30.0px / 144DPI 1080p=45.0px；全屏=0.0）。
    pub top_bar_height_px: f32,
    /// 独立顶栏指令对应的虚拟坐标高度（配合逻辑画布宽度传给 `renderer.set_top_bar_commands`）。
    pub top_bar_virtual_height: f32,
    pub vm_commands: Vec<UiCommand>,
    pub host_actions: Vec<PixelHostAction>,
    pub sounds: Vec<String>,
    /// 本帧一次性退场可驱逐的过渡纹理路径列表（如开场 Loading 的 `loading_background.png` / `LOGO2.gif`、
    /// 主菜单视频开场首帧垫图 `mainbackground2_first_frame.png`），供宿主通知渲染器释放显存。
    pub evict_textures: Vec<String>,
    pub stage_viewport_active: bool,
    pub stage_viewport_rect: Option<[f32; 4]>,
    /// 舞台框外围铺底资产（来自 `config.pixel_ui.stage_backdrop`）。
    pub stage_backdrop_asset: Option<String>,
    /// 舞台框外边框 `(frame_rect, border_width)`，由渲染器绘在舞台背景与破框立绘之间。
    pub stage_border: Option<([f32; 4], f32)>,
    /// 舞台框外边框颜色（来自 `self.palette.stage_border` / `saki.config.json`，消除宿主硬编码白色）。
    pub stage_border_color: [f32; 4],
    pub crt_params: PixelCrtRequest,
    pub want_bg_video: bool,
    pub want_bg_video_seek: Option<f32>,
    /// 本帧是否请求宿主将主菜单背景视频重新从 `0.0s` 起播（从局内返回主菜单或加载页释放同步时置 `true`）。
    pub want_bg_video_restart: bool,
    /// 本帧是否请求宿主在预热首帧后暂停主菜单背景视频在 `0.0s`（Startup Loading 遮盖期间为 `true`，待释放瞬间再正式起播）。
    pub want_bg_video_paused: bool,
    /// 本帧加载页是否正阻塞主菜单 BGM 起播（Startup 遮盖期间与 NewGame/Quit 加载期间为 `true`；Startup 淡出释放瞬间变 `false` 与背景视频同步起播）。
    pub want_main_menu_bgm_blocked: bool,
    pub want_glitch_trigger: Option<PixelGlitchRequest>,
    pub cursor_visible: bool,
    pub active_cursor: PixelCursorKind,
    pub needs_redraw: bool,
}

/// 存档缩略图离屏渲染拆分后的双通道 UI 绘制指令。
#[derive(Debug, Clone, Default)]
pub struct SaveThumbnailUiCommands {
    /// 绘在舞台背景与破框立绘之间的外挂 Chrome（左上地点徽标、右上状态 HUD、底部 `gui/say/line.png` 星点分割线）。
    pub stage_chrome_commands: Vec<UiDrawCommand>,
    /// 绘在破框立绘之上的前景 UI（持续 Canvas、全屏文字、对话框）。
    pub commands: Vec<UiDrawCommand>,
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
    pub start_game_dispatched: bool,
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
            start_game_dispatched: false,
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
            start_game_dispatched: false,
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
            start_game_dispatched: false,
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
    pub first_frame_evicted: bool,
    pub pending_video_seek: Option<f32>,
    pub pending_video_restart: bool,
    pub loading_released_restarted: bool,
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
    /// 当前故障转场的作用矩形（虚拟画布 `[x, y, w, h]`；`None` 表示全屏）。
    pub target_rect: Option<[f32; 4]>,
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
    SwitchGraphicsBackend(GraphicsBackendChoice),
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

/// 顶栏、弹窗、Canvas、FPS 与 Shift+H 编辑器共享状态。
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
    pub cursor_click_gif_elapsed: f32,
    pub expr_editor_open: bool,
    pub expr_editor_preview: Option<String>,
    pub expr_editor_hovered: Option<String>,
    pub expr_editor_status: Option<String>,
    pub expr_editor_script_path: Option<String>,
    pub expr_editor_line: Option<usize>,
    pub toast_last_message: String,
    pub toast_last_remaining: f32,
    pub toast_elapsed: f32,
    pub toast_fade_out_message: Option<String>,
    pub toast_fade_out_elapsed: f32,
    pub toast_fade_out_start_alpha: f32,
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
            cursor_click_gif_elapsed: 0.0,
            expr_editor_open: false,
            expr_editor_preview: None,
            expr_editor_hovered: None,
            expr_editor_status: None,
            expr_editor_script_path: None,
            expr_editor_line: None,
            toast_last_message: String::new(),
            toast_last_remaining: 0.0,
            toast_elapsed: 0.0,
            toast_fade_out_message: None,
            toast_fade_out_elapsed: 0.0,
            toast_fade_out_start_alpha: 0.0,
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
    pub(crate) raw_pixel_scale: [f32; 2],
    pub(crate) window_scale_factor: f32,
    pub(crate) cursor_content_dp: Option<[f32; 2]>,
    pub(crate) native_cursor_dp: f32,
    pub(crate) last_top_bar_height_px: f32,
    pub(crate) last_top_bar_virtual_height: f32,
    pub(crate) last_window_resize_edge: Option<ResizeEdge>,

    pub(crate) mouse_pos: [f32; 2],
    pub(crate) has_pointer_pos: bool,
    pub(crate) cursor_in_window: bool,
    pub(crate) mouse_down: bool,
    pub(crate) hovered_id: Option<String>,
    pub(crate) pressed_id: Option<String>,
    pub(crate) hover_blend: HashMap<String, f32>,
    pub(crate) hit_regions: Vec<PixelHitRegion>,
    pub(crate) active_cursor: PixelCursorKind,
    pub(crate) active_tooltip: Option<String>,
    pub(crate) cursor_trail: VecDeque<CursorTrailSample>,

    pub(crate) pending_vm_commands: Vec<UiCommand>,
    pub(crate) pending_host_actions: Vec<PixelHostAction>,
    pub(crate) pending_sounds: Vec<String>,
    pub(crate) pending_evict_textures: Vec<String>,
    pub(crate) last_hover_sound_at: f32,
    pub(crate) last_slider_sound_at: f32,

    pub(crate) loading: Option<LoadingOverlayState>,
    pub(crate) main_menu: MainMenuState,
    pub(crate) dialogue: DialogueUiState,
    pub(crate) glitch: GlitchTransitionState,
    pub(crate) menu_space: MenuSpaceState,
    pub(crate) overlays: OverlaysState,
    /// 隐藏 UI 舞台缩放/拖拽手势状态机（与声明式 UI 共用同一逻辑）。
    pub(crate) hidden_ui_gesture: HiddenUiGestureState,
    /// 隐藏 UI 舞台缩放倍率角标 160ms 平滑淡入/淡出进度（0.0..=1.0）。
    pub(crate) zoom_indicator_t: f32,
    /// 最近一次有效舞台缩放倍率值（供淡出期间保持数值稳定）。
    pub(crate) zoom_indicator_last_value: f32,
    /// 记录上一帧 `state.in_game`，用于捕获所有从局内返回主菜单的迁移并完整重播加载页与主菜单入场动画。
    pub(crate) was_in_game: bool,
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
        let overlays = OverlaysState::default();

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
            raw_pixel_scale: [1.0, 1.0],
            window_scale_factor: 1.0,
            cursor_content_dp: None,
            native_cursor_dp: NATIVE_CURSOR_DP,
            last_top_bar_height_px: 0.0,
            last_top_bar_virtual_height: 0.0,
            last_window_resize_edge: None,
            mouse_pos: [lw * 0.5, lh * 0.5],
            has_pointer_pos: false,
            cursor_in_window: true,
            mouse_down: false,
            hovered_id: None,
            pressed_id: None,
            hover_blend: HashMap::new(),
            hit_regions: Vec::with_capacity(64),
            active_cursor: PixelCursorKind::Default,
            active_tooltip: None,
            cursor_trail: VecDeque::with_capacity(CURSOR_TRAIL_MAX_SAMPLES),
            pending_vm_commands: Vec::new(),
            pending_host_actions: Vec::new(),
            pending_sounds: Vec::new(),
            pending_evict_textures: Vec::new(),
            last_hover_sound_at: -1.0,
            last_slider_sound_at: -1.0,
            loading,
            main_menu: MainMenuState::default(),
            dialogue: DialogueUiState::default(),
            glitch: GlitchTransitionState::default(),
            menu_space,
            overlays,
            hidden_ui_gesture: HiddenUiGestureState::new(),
            zoom_indicator_t: 0.0,
            zoom_indicator_last_value: 1.0,
            was_in_game: false,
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

    /// 由宿主同步当前游戏内容区屏幕逻辑尺寸（dp）与 OS 原生自定义光标逻辑尺寸（dp，默认 `37.0`），
    /// 彻底根治不同窗口尺寸 / DPI 下悬浮 Click GIF 与光标拖尾随窗口缩水的问题。
    pub fn set_cursor_dp_metrics(
        &mut self,
        content_w_dp: f32,
        content_h_dp: f32,
        native_cursor_dp: f32,
    ) {
        if content_w_dp.is_finite()
            && content_h_dp.is_finite()
            && content_w_dp >= 1.0
            && content_h_dp >= 1.0
        {
            self.cursor_content_dp = Some([content_w_dp, content_h_dp]);
        }
        if native_cursor_dp.is_finite() && native_cursor_dp > 0.0 {
            self.native_cursor_dp = native_cursor_dp;
        }
    }

    /// 单独更新 OS 原生自定义光标的屏幕逻辑点尺寸（dp，默认 `37.0`）。
    pub fn set_native_cursor_dp(&mut self, dp: f32) {
        if dp.is_finite() && dp > 0.0 {
            self.native_cursor_dp = dp;
        }
    }

    /// 返回当前生效的原生自定义光标屏幕逻辑尺寸（dp）。
    #[inline]
    pub fn native_cursor_dp(&self) -> f32 {
        self.native_cursor_dp
    }

    /// 计算当前内容区「每 1 屏幕逻辑点（dp）对应的虚拟画布坐标跨度」`(dp_to_virtual_x, dp_to_virtual_y)`。
    ///
    /// 若宿主已通过 `set_cursor_dp_metrics` 传入精确内容区 dp 宽高，则直接使用 `logical / content_dp`；
    /// 否则回退由当前帧未钳位 `raw_pixel_scale` 与 `window_scale_factor` 精确反算 `sf / pixel_scale`。
    #[inline]
    pub fn cursor_dp_to_virtual(&self) -> (f32, f32) {
        let (lw, lh) = self.logical_size();
        if let Some([cw, ch]) = self.cursor_content_dp {
            return (lw / cw.max(1.0), lh / ch.max(1.0));
        }
        let sf = self.window_scale_factor.max(0.5);
        let sx = self.raw_pixel_scale[0].max(1e-4);
        let sy = self.raw_pixel_scale[1].max(1e-4);
        (sf / sx, sf / sy)
    }

    /// 计算当前独立顶栏区（`top_bar_commands`，由 `ViewportFit::Stretch` 映射）每 1 屏幕 dp 对应的顶栏虚拟坐标跨度。
    #[inline]
    pub(crate) fn cursor_dp_to_top_bar(
        &self,
        top_bar_height_px: f32,
        top_bar_virtual_height: f32,
    ) -> (f32, f32) {
        let (dp_to_vx, dp_to_vy) = self.cursor_dp_to_virtual();
        if top_bar_height_px > 0.5 && top_bar_virtual_height > 0.5 {
            let top_bar_h_dp = (top_bar_height_px / self.window_scale_factor.max(0.5)).max(1.0);
            (dp_to_vx, top_bar_virtual_height / top_bar_h_dp)
        } else {
            (dp_to_vx, dp_to_vy)
        }
    }

    /// 将统一 UI 虚拟坐标（`y < 0` 位于独立顶栏区，`y >= 0` 位于内容区）换算为统一屏幕逻辑点（dp，内容区顶边为 `y = 0`）。
    #[inline]
    pub(crate) fn virtual_to_unified_dp(&self, pos: [f32; 2]) -> [f32; 2] {
        let (dp_to_vx, dp_to_vy) = self.cursor_dp_to_virtual();
        let x_dp = pos[0] / dp_to_vx.max(1e-4);
        let y_dp = if pos[1] < 0.0
            && self.last_top_bar_height_px > 0.5
            && self.last_top_bar_virtual_height > 0.5
        {
            let (_, dp_to_bar_y) = self.cursor_dp_to_top_bar(
                self.last_top_bar_height_px,
                self.last_top_bar_virtual_height,
            );
            pos[1] / dp_to_bar_y.max(1e-4)
        } else {
            pos[1] / dp_to_vy.max(1e-4)
        };
        [x_dp, y_dp]
    }

    /// 返回当前主题配置中的画中画舞台边框颜色（来自 `self.palette.stage_border` / `saki.config.json`）。
    #[inline]
    pub fn stage_border_color(&self) -> [f32; 4] {
        self.palette.stage_border
    }

    /// 取出并清空当前队列中待驱逐的过渡纹理路径列表（亦同步导出于 `PixelFrameOutput::evict_textures`）。
    pub fn take_evict_textures(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_evict_textures)
    }

    /// 立即清空 GPU 鼠标拖尾采样队列。
    pub fn clear_cursor_trail(&mut self) {
        self.cursor_trail.clear();
    }

    /// 返回当前主菜单视频开场首帧垫图逻辑路径（若未配置则为 `None`）。
    pub(crate) fn main_menu_first_frame_image(&self) -> Option<String> {
        self.config
            .pixel_ui
            .main_menu
            .first_frame_image
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// 将指定相对资产路径解析为规范纹理路径并一次性压入待驱逐列表（自动去重）。
    pub(crate) fn push_evict_texture_rel(&mut self, rel: &str) {
        let trimmed = rel.trim();
        if trimmed.is_empty() {
            return;
        }
        let key = self.resolve_tex(trimmed);
        let path = match key {
            TextureKey::Asset(p) | TextureKey::FilePath(p) | TextureKey::Named(p) => p,
            TextureKey::AssetThumb { path, .. } => path,
            TextureKey::GlyphAtlas => return,
        };
        if !self.pending_evict_textures.iter().any(|p| p == &path) {
            self.pending_evict_textures.push(path);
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
        self.hidden_ui_gesture.reset();
        let _ = menu_space::handle_menu_space_pointer_up(self);
    }

    /// 同步鼠标当前是否处于活跃窗口内（移出窗口或窗口失焦时传 `false`，立即清空拖尾、复位悬停 GIF 计时并恢复原生光标）。
    pub fn set_cursor_in_window(&mut self, in_window: bool) {
        self.cursor_in_window = in_window;
        if !in_window {
            self.has_pointer_pos = false;
            self.cursor_trail.clear();
            self.overlays.cursor_click_gif_elapsed = 0.0;
        }
    }

    /// 返回当前是否认为鼠标位于活跃窗口内。
    #[inline]
    pub fn cursor_in_window(&self) -> bool {
        self.cursor_in_window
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

    /// 从局内返回主菜单时的完整状态重置：
    /// 1. 关闭菜单空间/确认弹窗/故障转场，复位对白状态；
    /// 2. 完整重置 `main_menu`（清除 `intro_skipped`/`first_frame_evicted`，并请求主菜单背景视频从 `0.0s` 重播）；
    /// 3. 重新启动完整 `LoadingKind::Startup` 加载过渡页（并撤回待驱逐队列中可能残留的加载页纹理）。
    pub(crate) fn reset_for_return_to_main_menu(&mut self) {
        self.cancel_all_drags();
        self.menu_space.active_tab = None;
        self.menu_space.standalone_log = false;
        self.overlays.confirm_dialog = None;
        self.glitch.active = false;
        self.glitch.pending_action = None;
        self.glitch.pending_request = None;
        self.glitch.target_rect = None;
        self.dialogue = DialogueUiState::default();
        self.main_menu = MainMenuState {
            pending_video_seek: Some(0.0),
            pending_video_restart: true,
            ..MainMenuState::default()
        };
        let logo_rel = self
            .config
            .pixel_ui
            .loading
            .logo_image
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self.pending_evict_textures.retain(|p| {
            !p.ends_with("loading_background.png")
                && logo_rel.as_deref().is_none_or(|logo| !p.ends_with(logo))
        });
        self.start_loading(LoadingKind::Startup);
    }

    /// 解析相对资产路径（如 `"gui/say/saybox_background.png"` 或 `"Assets/gui/crt1.png"`）为 `TextureKey`，带内存缓存。
    pub(crate) fn resolve_tex(&mut self, rel: &str) -> TextureKey {
        let norm_rel = saki_assets::normalize_logical_asset_path(rel);
        let cache_key = if norm_rel.is_empty() {
            rel.to_string()
        } else {
            norm_rel.clone()
        };
        if let Some(cached) = self.tex_cache.get(&cache_key) {
            return cached.clone();
        }
        let stripped = saki_assets::strip_assets_root_prefix(&norm_rel);
        let fallback_asset = if norm_rel.is_empty() {
            String::new()
        } else if stripped != norm_rel {
            norm_rel.clone()
        } else {
            format!("Assets/{stripped}")
        };
        let key = if let Some(store) = &self.asset_store {
            saki_assets::resolve_asset_path_in_store(store.as_ref(), &norm_rel, &["web_overlay"])
                .map(|hit| TextureKey::asset(&hit))
                .unwrap_or_else(|| TextureKey::asset(&fallback_asset))
        } else {
            let candidates =
                saki_assets::expand_asset_path_candidates(&norm_rel, &["web_overlay"]);
            let mut found = None;
            'outer: for root in &self.asset_roots {
                for cand in &candidates {
                    let full = root.join(cand);
                    if full.is_file() {
                        found = Some(TextureKey::FilePath(full.to_string_lossy().into_owned()));
                        break 'outer;
                    }
                }
            }
            found.unwrap_or_else(|| TextureKey::asset(&fallback_asset))
        };
        self.tex_cache.insert(cache_key, key.clone());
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

    /// 当前 `menu_display_mode` 是否为窗口模式（`windowed`）。
    pub(crate) fn is_menu_windowed(&self, state: &UiState) -> bool {
        let mode = state
            .extended
            .as_ref()
            .map(|ext| ext.settings.menu_display_mode.as_str())
            .unwrap_or(state.settings.menu_display_mode.as_str());
        mode.eq_ignore_ascii_case("windowed")
    }

    /// 同步画布变更并获取当前菜单窗口矩形（与 `draw_menu_space` 100% 同源，含拖拽/缩放与边界钳位）。
    pub(crate) fn current_menu_window_rect(&mut self) -> [f32; 4] {
        let (lw, lh) = self.logical_size();
        if (self.menu_space.last_canvas_size[0] - lw).abs() > 0.5
            || (self.menu_space.last_canvas_size[1] - lh).abs() > 0.5
        {
            self.menu_space.window_rect = compute_default_menu_window_rect(lw, lh);
            self.menu_space.last_canvas_size = [lw, lh];
        }
        self.menu_space.window_rect =
            menu_space::clamp_window_rect_in(self.menu_space.window_rect, 0.0, lw, lh);
        self.menu_space.window_rect
    }

    /// 计算菜单开/关转场的作用矩形：`windowed` 模式返回 `Some(menu_window_rect)`，全屏模式返回 `None`。
    pub(crate) fn menu_glitch_target_rect(&mut self, state: &UiState) -> Option<[f32; 4]> {
        if self.is_menu_windowed(state) {
            Some(self.current_menu_window_rect())
        } else {
            None
        }
    }

    /// 触发全屏故障视频转场，并在结束时执行延迟动作（兼容 `overlays.rs` 等全屏调用方）。
    pub(crate) fn trigger_glitch(
        &mut self,
        state: &UiState,
        pending_action: Option<PendingGlitchAction>,
    ) {
        self.trigger_glitch_in_rect(state, pending_action, None);
    }

    /// 触发菜单开关专用故障视频转场：`windowed` 模式下仅作用在菜单窗口矩形内，全屏模式下作用全屏。
    pub(crate) fn trigger_menu_glitch(
        &mut self,
        state: &UiState,
        pending_action: Option<PendingGlitchAction>,
    ) {
        let target_rect = self.menu_glitch_target_rect(state);
        self.trigger_glitch_in_rect(state, pending_action, target_rect);
    }

    /// 触发指定矩形（或全屏）故障视频转场，并在结束时执行延迟动作（从 `config.pixel_ui.glitch_videos` 选片；未配置时立即执行动作）。
    pub(crate) fn trigger_glitch_in_rect(
        &mut self,
        state: &UiState,
        pending_action: Option<PendingGlitchAction>,
        target_rect: Option<[f32; 4]>,
    ) {
        self.dialogue.dragging_scrollbar = false;
        let _ = menu_space::handle_menu_space_pointer_up(self);
        if self.config.pixel_ui.glitch_videos.is_empty() {
            self.glitch.target_rect = None;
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
        self.glitch.target_rect = target_rect;
        self.glitch.pending_action = pending_action;
        self.glitch.pending_request = Some(PixelGlitchRequest {
            video_path,
            playback_rate,
            duration_ms,
            nonce: self.glitch.nonce,
            target_rect,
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
        self.text.begin_frame();
        self.pixel_scale = [
            host.pixel_scale[0].max(0.5),
            host.pixel_scale[1].max(0.5),
        ];
        self.raw_pixel_scale = [
            if host.pixel_scale[0].is_finite() && host.pixel_scale[0] > 0.0 {
                host.pixel_scale[0].max(1e-4)
            } else {
                1.0
            },
            if host.pixel_scale[1].is_finite() && host.pixel_scale[1] > 0.0 {
                host.pixel_scale[1].max(1e-4)
            } else {
                1.0
            },
        ];
        self.window_scale_factor = host.window_scale_factor.max(0.5);
        self.last_window_resize_edge = host.window_resize_edge;

        // 清理已超过 180ms 寿命的鼠标拖尾样本
        let now = self.clock;
        self.cursor_trail.retain(|sample| {
            let age = now - sample.created_at_secs;
            age >= 0.0 && age < CURSOR_TRAIL_LIFETIME_SECS
        });

        // 同步 OpenType Locale
        let lang = UiLang::from_script_lang(&state.settings.script_language);
        self.text.set_locale(lang.bcp47());

        // 捕获任意路径从局内返回主菜单（确认返回主菜单、脚本结束回标题或外部 ReturnToTitle），
        // 重新启动完整 Loading 界面并重置主菜单左侧按钮入场延迟与背景视频 0.0s 重播信号
        if self.was_in_game && !state.in_game {
            self.reset_for_return_to_main_menu();
        }
        self.was_in_game = state.in_game;

        // 推进左上角系统提示淡入 / 淡出状态机
        overlays::tick_toast(self, state, dt);

        // 推进隐藏 UI 舞台手势时钟与 160ms 倍率角标进出动画
        self.hidden_ui_gesture.tick(dt);
        if !state.dialogue.hidden || state.screen != ActiveScreen::Dialogue {
            self.hidden_ui_gesture.reset();
        }
        let zoom_step = (dt / 0.16).clamp(0.0, 1.0);
        if state.screen == ActiveScreen::Dialogue && state.dialogue.scene_zoom_indicator_visible {
            if state.dialogue.scene_zoom_indicator_value.is_finite()
                && state.dialogue.scene_zoom_indicator_value > 0.0
            {
                self.zoom_indicator_last_value = state.dialogue.scene_zoom_indicator_value;
            }
            self.zoom_indicator_t = (self.zoom_indicator_t + zoom_step).min(1.0);
        } else {
            self.zoom_indicator_t = (self.zoom_indicator_t - zoom_step).max(0.0);
        }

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

        // 悬停可点击控件 / Tooltip 时的动态点击提示 GIF 计时（离开悬停态或移出窗口时立即清零，零常驻开销）
        if cursor_uses_gpu_hover_overlay(self.cursor_in_window, self.active_cursor) {
            self.overlays.cursor_click_gif_elapsed += dt;
        } else {
            self.overlays.cursor_click_gif_elapsed = 0.0;
        }

        // 播控闪现计时器（暂停 / 下一选项各 1200ms；重新开启自动播放或快进时立即清除残留暂停提示）
        if state.dialogue.auto_mode || state.dialogue.skip_mode {
            self.dialogue.pause_flash_timer = 0.0;
        } else if self.dialogue.last_auto_mode && !state.dialogue.auto_mode {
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
        let _ = self.current_menu_window_rect();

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
        self.last_top_bar_height_px = top_bar_height_px;
        self.last_top_bar_virtual_height = top_bar_virtual_height;

        // 决定当前是否处于画中画舞台模式（游戏内非主菜单、非视频且当前真实场景为普通非 CG 背景图）
        let has_stage_bg = state.in_game
            && state.screen != ActiveScreen::MainMenu
            && !state.video_playing
            && state
                .extended
                .as_ref()
                .is_some_and(|ext| ext.should_use_stage_viewport());

        let stage_border_color = self.palette.stage_border;
        let (stage_rect, stage_border) = if has_stage_bg {
            let (rect, u_scale) =
                stage_dialogue::compute_stage_frame_rect(logical_w, logical_h, true);
            self.dialogue.stage_frame_rect = Some(rect);
            let border_w = (2.0 * u_scale).clamp(1.5, 6.0);
            let border = if stage_border_color[3] > 0.001 {
                Some((rect, border_w))
            } else {
                None
            };
            (Some(rect), border)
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
        let mut want_bg_video_restart = false;
        if !state.in_game {
            want_bg_video = self.main_menu_bg_video().is_some();
            let (seek_req, restart_req) = main_menu::draw_main_menu(self, state, host, &mut cmds);
            want_bg_video_seek = seek_req;
            want_bg_video_restart = restart_req;
        } else if !self.main_menu.first_frame_evicted {
            if let Some(fb_path) = self.main_menu_first_frame_image() {
                self.push_evict_texture_rel(&fb_path);
            }
            self.main_menu.first_frame_evicted = true;
        }

        // ========== Layer 2: 画中画舞台外挂 Chrome（地点/状态/星点分割线；独立输出至 stage_chrome_commands，由渲染器绘在舞台背景与破框立绘之间） ==========
        let mut stage_chrome_cmds: Vec<UiDrawCommand> = Vec::new();
        if let Some(frame_rect) = stage_rect {
            stage_dialogue::draw_stage_chrome(self, state, frame_rect, false, &mut stage_chrome_cmds);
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
            let glitch_rect = self
                .glitch
                .target_rect
                .unwrap_or([0.0, 0.0, logical_w, logical_h]);
            cmds.push(UiDrawCommand::GlitchVideo {
                rect: glitch_rect,
                opacity: 1.0,
            });
        } else {
            self.glitch.target_rect = None;
        }

        // ========== Layer 10: 独立顶部自定义窗口标题栏 + FPS 浮层 + Shift+H 表情编辑器 + 左上角 Toast 提示 ==========
        let mut top_bar_cmds: Vec<UiDrawCommand> = Vec::with_capacity(24);
        if !host.is_fullscreen {
            overlays::draw_top_bar(self, state, host, top_bar_virtual_height, &mut top_bar_cmds);
        }
        overlays::draw_fps_overlay(self, state, host, &mut cmds);
        overlays::draw_expression_editor(self, state, host, &mut cmds);
        overlays::draw_toast_overlay(self, state, host, &mut cmds);

        // 刷新当前光标与 Tooltip 命中
        self.refresh_hover_and_cursor(host);

        // ========== Layer 11: 混合光标（拖尾 + Click 仅叠加循环 mouse_click.gif + TooltipOnly 隐藏系统光标绘气泡与波纹） ==========
        overlays::draw_tooltip_and_cursor(
            self,
            host,
            top_bar_height_px,
            top_bar_virtual_height,
            &mut cmds,
            &mut top_bar_cmds,
        );

        // 计算 CRT 双层扫描线参数
        let crt_params = self.build_crt_request(state, top_bar_virtual_height);
        let want_glitch_trigger = self.glitch.pending_request.take();
        let gpu_hover_cursor =
            cursor_uses_gpu_hover_overlay(self.cursor_in_window, self.active_cursor);
        let hide_system_cursor =
            cursor_hides_system_cursor(self.cursor_in_window, self.active_cursor);

        let needs_redraw = !state.in_game
            || self.loading.is_some()
            || self.glitch.active
            || host.glitch_active
            || gpu_hover_cursor
            || !self.cursor_trail.is_empty()
            || self.menu_space.active_tab == Some(MenuSpaceTab::Settings)
            || self.menu_space.about_glitch_timer > 0.0
            || self.dialogue.fade_in_elapsed < 0.26
            || self.dialogue.pause_flash_timer > 0.0
            || self.dialogue.next_choice_flash_timer > 0.0
            || state.toast.is_some()
            || self.overlays.toast_fade_out_message.is_some()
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

        let want_bg_video_paused = !state.in_game
            && self
                .loading
                .as_ref()
                .is_some_and(|l| l.kind == LoadingKind::Startup && l.fade_out_elapsed.is_none());
        let want_main_menu_bgm_blocked = self.loading.as_ref().is_some_and(|l| match l.kind {
            LoadingKind::Startup => l.fade_out_elapsed.is_none(),
            LoadingKind::NewGame | LoadingKind::Quit => true,
        });

        PixelFrameOutput {
            commands: cmds,
            stage_chrome_commands: stage_chrome_cmds,
            top_bar_commands: top_bar_cmds,
            top_bar_height_px,
            top_bar_virtual_height,
            vm_commands: std::mem::take(&mut self.pending_vm_commands),
            host_actions: std::mem::take(&mut self.pending_host_actions),
            sounds: std::mem::take(&mut self.pending_sounds),
            evict_textures: std::mem::take(&mut self.pending_evict_textures),
            stage_viewport_active: stage_rect.is_some(),
            stage_viewport_rect: stage_rect,
            stage_backdrop_asset,
            stage_border,
            stage_border_color,
            crt_params,
            want_bg_video,
            want_bg_video_seek,
            want_bg_video_restart,
            want_bg_video_paused,
            want_main_menu_bgm_blocked,
            want_glitch_trigger,
            cursor_visible: !hide_system_cursor,
            active_cursor: self.active_cursor,
            needs_redraw,
        }
    }

    /// 生成拆分双通道的存档缩略图 UI 绘制指令（`stage_chrome_commands` 绘在舞台背景与破框立绘之间，
    /// `commands` 绘在破框立绘之上），供 `saki_runtime` 离屏截取存档缩略图时避免底部星点分割线遮挡立绘。
    ///
    /// 当舞台存在背景图时不绘制前景白边（对齐 Flutter `DecoratedBox(position: background)` 被不透明背景覆盖的效果）。
    pub fn build_save_thumbnail_layers(&mut self, state: &UiState) -> SaveThumbnailUiCommands {
        let mut stage_chrome_commands: Vec<UiDrawCommand> = Vec::new();
        let mut cmds: Vec<UiDrawCommand> = Vec::with_capacity(128);
        if !state.in_game {
            return SaveThumbnailUiCommands {
                stage_chrome_commands,
                commands: cmds,
            };
        }
        let saved_hits = std::mem::take(&mut self.hit_regions);
        let saved_stage_rect = self.dialogue.stage_frame_rect;
        let (logical_w, logical_h) = self.logical_size();

        let has_stage_bg = !state.video_playing
            && state
                .extended
                .as_ref()
                .is_some_and(|ext| ext.should_use_stage_viewport());
        if has_stage_bg {
            let (rect, _uscale) =
                stage_dialogue::compute_stage_frame_rect(logical_w, logical_h, true);
            self.dialogue.stage_frame_rect = Some(rect);
            stage_dialogue::draw_stage_chrome(
                self,
                state,
                rect,
                false,
                &mut stage_chrome_commands,
            );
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
        SaveThumbnailUiCommands {
            stage_chrome_commands,
            commands: cmds,
        }
    }

    /// 生成不含菜单空间、弹窗、顶栏与鼠标光标的纯「画中画舞台外挂 Chrome + 对话框」UI 绘制指令（向后兼容单通道入口），
    /// 新接入方应优先使用 [`Self::build_save_thumbnail_layers`] 以将 `stage_chrome_commands` 绘在破框立绘之下。
    pub fn build_save_thumbnail_commands(&mut self, state: &UiState) -> Vec<UiDrawCommand> {
        let mut layers = self.build_save_thumbnail_layers(state);
        layers.stage_chrome_commands.extend(layers.commands);
        layers.stage_chrome_commands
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

    /// 根据最近一帧的命中热区与当前鼠标位置即时计算原生光标形态（零帧延迟、无副作用）。
    pub fn current_cursor(&self, window_resize_edge: Option<ResizeEdge>) -> PixelCursorKind {
        if let Some(edge) = window_resize_edge {
            return PixelCursorKind::from_resize_edge(edge);
        }
        if let Some((edge, _, _)) = self.menu_space.resizing_window {
            return PixelCursorKind::from_resize_edge(edge);
        }
        if !self.cursor_in_window {
            return PixelCursorKind::Default;
        }
        if let Some(r) = self.hit_regions.iter().rev().find(|r| r.contains(self.mouse_pos)) {
            if r.tooltip.as_deref().is_some_and(|t| !t.trim().is_empty()) {
                PixelCursorKind::TooltipOnly
            } else {
                r.cursor
            }
        } else {
            PixelCursorKind::Default
        }
    }

    /// 根据最近一帧的命中热区与当前鼠标位置即时计算 OS 原生光标是否应可见（零帧延迟、无副作用）。
    ///
    /// 仅当鼠标位于活跃窗口内且处于 Tooltip 态（`TooltipOnly`）时返回 `false`（隐藏系统主箭头，
    /// 由 GPU 居中绘制循环 `mouse_click.gif` 与九宫格 Tooltip 气泡）；
    /// `Click` 态与其余全部状态保持 `true`（由 OS 原生自定义光标零延迟显示主指针，`Click` 态由 GPU 仅在右侧叠加 `mouse_click.gif`）。
    pub fn current_cursor_visible(&self, window_resize_edge: Option<ResizeEdge>) -> bool {
        !cursor_hides_system_cursor(
            self.cursor_in_window,
            self.current_cursor(window_resize_edge),
        )
    }

    /// 命中测试顶层控件，更新 `hovered_id`、`active_cursor`、`active_tooltip` 与 hover 音效。
    fn refresh_hover_and_cursor(&mut self, host: &PixelHostInput) {
        let mut hit_found: Option<&PixelHitRegion> = None;
        if self.cursor_in_window {
            for region in self.hit_regions.iter().rev() {
                if region.contains(self.mouse_pos) {
                    hit_found = Some(region);
                    break;
                }
            }
        }

        let new_hovered_id = hit_found.map(|r| r.id.clone());
        let new_tooltip = hit_found
            .and_then(|r| r.tooltip.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let want_hover_sfx = hit_found.is_some_and(|r| r.hover_sound);
        let new_cursor = if let Some(edge) = host.window_resize_edge {
            PixelCursorKind::from_resize_edge(edge)
        } else if let Some((edge, _, _)) = self.menu_space.resizing_window {
            PixelCursorKind::from_resize_edge(edge)
        } else if let Some(r) = hit_found {
            if new_tooltip.is_some() {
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
        if !self.cursor_in_window || self.active_cursor == PixelCursorKind::TooltipOnly {
            self.cursor_trail.clear();
        }
        if !cursor_uses_gpu_hover_overlay(self.cursor_in_window, self.active_cursor) {
            self.overlays.cursor_click_gif_elapsed = 0.0;
        }
    }

    // ==================== 外部事件输入入口 ====================

    fn record_cursor_trail(&mut self, next_pos: [f32; 2]) {
        if !self.cursor_in_window {
            self.cursor_trail.clear();
            return;
        }
        let prev_cursor = self.current_cursor(self.last_window_resize_edge);
        if self.active_cursor == PixelCursorKind::TooltipOnly
            || prev_cursor == PixelCursorKind::TooltipOnly
        {
            self.cursor_trail.clear();
            return;
        }
        if !self.has_pointer_pos {
            return;
        }
        let old_pos = self.mouse_pos;
        let old_dp = self.virtual_to_unified_dp(old_pos);
        let new_dp = self.virtual_to_unified_dp(next_pos);
        let dist_dp = (new_dp[0] - old_dp[0]).hypot(new_dp[1] - old_dp[1]);
        if dist_dp < CURSOR_TRAIL_MIN_DISTANCE_DP {
            return;
        }
        if let Some(last) = self.cursor_trail.back() {
            if self.clock - last.created_at_secs < CURSOR_TRAIL_MIN_INTERVAL_SECS {
                return;
            }
        }
        self.cursor_trail.push_back(CursorTrailSample {
            x_v: old_pos[0],
            y_v: old_pos[1],
            x_dp: old_dp[0],
            y_dp: old_dp[1],
            in_top_bar: old_pos[1] < 0.0,
            kind: prev_cursor,
            created_at_secs: self.clock,
        });
        while self.cursor_trail.len() > CURSOR_TRAIL_MAX_SAMPLES {
            self.cursor_trail.pop_front();
        }
    }

    pub fn handle_pointer_move(&mut self, pos: [f32; 2], state: &UiState) {
        self.record_cursor_trail(pos);
        self.mouse_pos = pos;
        if self.cursor_in_window {
            self.has_pointer_pos = true;
            if self.current_cursor(self.last_window_resize_edge) == PixelCursorKind::TooltipOnly {
                self.cursor_trail.clear();
            }
        }

        // 隐藏 UI 舞台左键拖拽平移
        if state.in_game
            && state.screen == ActiveScreen::Dialogue
            && state.dialogue.hidden
            && self.hidden_ui_gesture.is_pointer_down()
        {
            if let HiddenUiGestureAction::Pan { dx, dy } = self.hidden_ui_gesture.on_pointer_move(pos)
            {
                self.push_vm_cmd(UiCommand::HiddenUiDrag { dx, dy });
            }
            return;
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
                self.trigger_menu_glitch(state, Some(PendingGlitchAction::CloseMenuSpace));
                return;
            }
            if state.in_game && state.screen == ActiveScreen::Dialogue {
                self.hidden_ui_gesture.reset();
                if state.dialogue.hidden {
                    self.push_vm_cmd(UiCommand::ExitHiddenUi);
                } else {
                    self.push_vm_cmd(UiCommand::ToggleHideUi);
                }
            }
            return;
        }

        self.mouse_down = true;
        let hit = self
            .hit_regions
            .iter()
            .rev()
            .find(|r| r.contains_geometry(pos))
            .cloned();

        if let Some(region) = hit {
            if region.enabled {
                self.pressed_id = Some(region.id.clone());
                self.dispatch_hit_action(&region.action, pos, state);
            }
            // 即使命中处于禁用态的控件（如播控锁定时的 Auto/Skip/NextChoice/Log 键），也吞掉本次点击，
            // 严禁穿透触发底层 `UiCommand::Advance` 误推进剧情或取消自动播放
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
                self.push_vm_cmd(UiCommand::HiddenUiCancelFling);
                self.hidden_ui_gesture.on_pointer_down(pos);
            } else {
                self.push_vm_cmd(UiCommand::Advance);
            }
        }
    }

    pub fn handle_pointer_up(&mut self, pos: [f32; 2], _state: &UiState) {
        self.mouse_pos = pos;
        if self.hidden_ui_gesture.is_pointer_down() {
            match self.hidden_ui_gesture.on_pointer_up(pos) {
                HiddenUiGestureAction::ExitHiddenUi => {
                    self.push_vm_cmd(UiCommand::ExitHiddenUi);
                }
                HiddenUiGestureAction::Fling { vx, vy } => {
                    self.push_vm_cmd(UiCommand::HiddenUiFling { vx, vy });
                }
                HiddenUiGestureAction::Pan { .. } | HiddenUiGestureAction::None => {}
            }
        }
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
                    | HitAction::TopBarToggleMaximize
                    | HitAction::TopBarClose
                    | HitAction::WindowResizeEdge(_)
            )
        ) {
            return;
        }

        // 主菜单双击跳过开场直接跳转到配置的循环起点
        if state.screen == ActiveScreen::MainMenu
            && !state.in_game
            && self.loading.is_none()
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

    pub fn handle_pinch(
        &mut self,
        pos: [f32; 2],
        scale_factor: f32,
        pan_delta: [f32; 2],
        state: &UiState,
    ) {
        if self.loading.is_some()
            || self.glitch.active
            || self.overlays.confirm_dialog.is_some()
            || self.menu_space.active_tab.is_some()
        {
            return;
        }
        if state.in_game
            && state.screen == ActiveScreen::Dialogue
            && state.dialogue.hidden
            && state.confirm.is_none()
            && !state.video_playing
        {
            self.mouse_pos = pos;
            self.hidden_ui_gesture.reset();
            self.push_vm_cmd(UiCommand::HiddenUiPinch {
                x: pos[0],
                y: pos[1],
                scale_factor,
                pan_dx: pan_delta[0],
                pan_dy: pan_delta[1],
            });
        }
    }

    pub fn handle_scroll(&mut self, delta_y: f32, state: &UiState) {
        if self.loading.is_some() || self.glitch.active || self.overlays.confirm_dialog.is_some() {
            return;
        }
        if self.menu_space.active_tab.is_some() {
            let _ = menu_space::handle_menu_space_scroll(self, state, delta_y);
            return;
        }
        // 隐藏 UI 模式下滚轮专属舞台放大/缩小，绝不触发日志/回滚/推进
        if state.in_game
            && state.screen == ActiveScreen::Dialogue
            && state.dialogue.hidden
            && state.confirm.is_none()
            && !state.video_playing
        {
            self.push_vm_cmd(UiCommand::HiddenUiScroll {
                x: self.mouse_pos[0],
                y: self.mouse_pos[1],
                delta_y,
            });
            return;
        }
        // 游戏内对话界面：先优先滚动超过 3 行的当前对白正文；否则执行滚轮回退/打开日志或推进
        if state.in_game
            && state.screen == ActiveScreen::Dialogue
            && state.dialogue.visible
            && !state.dialogue.hidden
        {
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
                    self.trigger_menu_glitch(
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
        // 优先交覆盖层（Shift+H、弹窗、全屏文字、阻塞式 ScriptCanvas）
        if overlays::handle_overlay_key(self, state, is_dev_mode, key, shift) {
            return;
        }
        // 若 VM 已处于历史/设置等菜单界面但尚未经由 build_frame 同步 active_tab，按需对齐
        if self.menu_space.active_tab.is_none() {
            if let Some(tab) = MenuSpaceTab::from_screen(state.screen) {
                self.menu_space.active_tab = Some(tab);
                self.menu_space.standalone_log = tab == MenuSpaceTab::Log;
                if tab == MenuSpaceTab::Log {
                    self.menu_space.log_opened_at = self.clock;
                    self.menu_space.log_selected_index = state.history.len().checked_sub(1);
                }
            }
        }
        // 菜单空间按键（Esc 关闭、LOG 上下键/PageUp/PageDown/Enter，以及 Settings/About 上下键滚动）
        if self.menu_space.active_tab.is_some() {
            if menu_space::handle_menu_space_key(self, state, key) {
                return;
            }
            match key {
                "ArrowUp" | "Up" => {
                    let _ = menu_space::handle_menu_space_scroll(self, state, 2.5);
                }
                "ArrowDown" | "Down" => {
                    let _ = menu_space::handle_menu_space_scroll(self, state, -2.5);
                }
                _ => {}
            }
            return;
        }

        // 游戏内分支选项与对白快捷键
        if state.in_game && state.screen == ActiveScreen::Dialogue {
            if state.dialogue.hidden && state.confirm.is_none() && !state.video_playing {
                match key {
                    "Escape" | "Enter" | "NumpadEnter" | "Space" => {
                        self.hidden_ui_gesture.reset();
                        self.push_vm_cmd(UiCommand::ExitHiddenUi);
                        return;
                    }
                    "h" | "H" if !shift => {
                        self.hidden_ui_gesture.reset();
                        self.push_vm_cmd(UiCommand::ToggleHideUi);
                        return;
                    }
                    _ => {}
                }
            }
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
                let can_story_nav = state.confirm.is_none() && !state.video_playing;
                match key {
                    "Enter" | "NumpadEnter" | "Space" => {
                        if state.video_playing {
                            self.push_vm_cmd(UiCommand::SkipVideo);
                        } else {
                            self.push_vm_cmd(UiCommand::Advance);
                        }
                        return;
                    }
                    "ArrowUp" | "Up" if can_story_nav => {
                        if state.settings.mouse_wheel_mode == "history" {
                            self.trigger_menu_glitch(
                                state,
                                Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Log)),
                            );
                        } else {
                            self.push_vm_cmd(UiCommand::Rollback);
                        }
                        return;
                    }
                    "PageUp" if can_story_nav => {
                        self.push_vm_cmd(UiCommand::Rollback);
                        return;
                    }
                    "ArrowDown" | "Down" if can_story_nav => {
                        self.push_vm_cmd(UiCommand::Advance);
                        return;
                    }
                    "Tab" if can_story_nav => {
                        if !state.dialogue.skip_mode {
                            self.dialogue.pause_flash_timer = 0.0;
                        }
                        self.push_vm_cmd(UiCommand::ToggleSkip);
                        return;
                    }
                    "Escape" => {
                        if state.video_playing {
                            self.push_vm_cmd(UiCommand::SkipVideo);
                        } else {
                            self.push_sound(sfx::CLICK);
                            self.trigger_menu_glitch(
                                state,
                                Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Settings)),
                            );
                        }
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

    /// 快捷菜单「下一个选项」统一派发入口：向 VM 发送 `UiCommand::JumpToNextChoice` 并触发「下一选项」状态指示器。
    pub(crate) fn dispatch_next_choice(&mut self, state: &UiState) {
        self.push_sound(sfx::CLICK);
        if !state.choices.is_empty() {
            return;
        }
        self.dialogue.pause_flash_timer = 0.0;
        self.dialogue.next_choice_flash_timer = 1.2;
        self.push_vm_cmd(UiCommand::JumpToNextChoice);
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
                // 延迟到 NewGame 加载进度条满格即将淡出揭幕时再派发 `UiCommand::StartGame`，
                // 避免在加载遮盖期间提前触发剧本开场音效/BGM。
                self.start_loading(LoadingKind::NewGame);
            }
            HitAction::MainMenuLoad => {
                self.push_sound(sfx::CLICK);
                self.trigger_menu_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Load)),
                );
            }
            HitAction::MainMenuSettings => {
                self.push_sound(sfx::CLICK);
                self.trigger_menu_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Settings)),
                );
            }
            HitAction::MainMenuAbout => {
                self.push_sound(sfx::CLICK);
                self.trigger_menu_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::About)),
                );
            }
            HitAction::MainMenuGallery => {
                self.push_sound(sfx::CLICK);
                self.trigger_menu_glitch(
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
                self.trigger_menu_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Save)),
                );
            }
            HitAction::DialogueLoad => {
                self.push_sound(sfx::CLICK);
                self.trigger_menu_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Load)),
                );
            }
            HitAction::DialogueSettings => {
                self.push_sound(sfx::CLICK);
                self.trigger_menu_glitch(
                    state,
                    Some(PendingGlitchAction::OpenMenuTab(MenuSpaceTab::Settings)),
                );
            }
            HitAction::DialogueFastForward => {
                self.push_sound(sfx::CLICK);
                if !state.dialogue.skip_mode {
                    self.dialogue.pause_flash_timer = 0.0;
                }
                self.push_vm_cmd(UiCommand::ToggleSkip);
            }
            HitAction::DialogueNextChoice => {
                self.dispatch_next_choice(state);
            }
            HitAction::DialogueToggleAuto => {
                self.push_sound(sfx::CLICK);
                if !state.dialogue.auto_mode {
                    self.dialogue.pause_flash_timer = 0.0;
                }
                self.push_vm_cmd(UiCommand::ToggleAuto);
            }
            HitAction::DialogueToggleLock => {
                self.push_sound(sfx::ADJUST);
                self.push_vm_cmd(UiCommand::TogglePlaybackLock);
            }
            HitAction::DialogueOpenLog => {
                self.push_sound(sfx::CLICK);
                self.trigger_menu_glitch(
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

#[cfg(test)]
mod key_input_tests {
    use super::*;
    use saki_vm::{ChoiceItem, ExtendedUiState, HistoryEntry, ScriptCanvasState};

    fn new_dialogue_runtime() -> (PixelUiRuntime, UiState) {
        let mut rt = PixelUiRuntime::new(
            Vec::new(),
            None,
            PathBuf::new(),
            Arc::new(ProjectConfig::default()),
        );
        rt.dismiss_loading_for_test();
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::Dialogue;
        state.dialogue.visible = true;
        state.settings.mouse_wheel_mode = "rollback".into();
        (rt, state)
    }

    #[test]
    fn dialogue_keys_handle_up_down_pageup_and_tab() {
        let (mut rt, mut state) = new_dialogue_runtime();

        // 1. mouse_wheel_mode = "rollback" -> ArrowUp 触发 Rollback
        rt.handle_key_down("ArrowUp", false, &state, false);
        assert_eq!(rt.take_pending_vm_commands(), vec![UiCommand::Rollback]);

        // 2. mouse_wheel_mode = "history" -> ArrowUp 打开历史履历
        state.settings.mouse_wheel_mode = "history".into();
        rt.handle_key_down("ArrowUp", false, &state, false);
        assert_eq!(rt.menu_space.active_tab, Some(MenuSpaceTab::Log));
        assert_eq!(
            rt.take_pending_vm_commands(),
            vec![UiCommand::OpenScreen(ActiveScreen::History)]
        );
        // 重置回对话态继续测试其他键
        rt.menu_space.active_tab = None;
        rt.menu_space.standalone_log = false;

        // 3. PageUp 无论 mouse_wheel_mode 如何均触发 Rollback
        rt.handle_key_down("PageUp", false, &state, false);
        assert_eq!(rt.take_pending_vm_commands(), vec![UiCommand::Rollback]);

        // 4. ArrowDown 触发 Advance
        rt.handle_key_down("ArrowDown", false, &state, false);
        assert_eq!(rt.take_pending_vm_commands(), vec![UiCommand::Advance]);

        // 5. Tab 触发 ToggleSkip
        rt.handle_key_down("Tab", false, &state, false);
        assert_eq!(rt.take_pending_vm_commands(), vec![UiCommand::ToggleSkip]);
    }

    #[test]
    fn history_and_settings_scroll_with_arrow_keys() {
        let (mut rt, mut state) = new_dialogue_runtime();
        state.screen = ActiveScreen::History;
        state.history = (0..6)
            .map(|i| HistoryEntry {
                index: i,
                speaker: "角色".into(),
                text: format!("第 {i} 句"),
                can_jump: true,
                voice: None,
                time_label: String::new(),
            })
            .collect();
        rt.menu_space.log_max_scroll = 500.0;
        rt.menu_space.log_scroll = 0.0;

        // 在 ActiveScreen::History 下按 ArrowUp 自动选中上一条并向上滚动
        rt.handle_key_down("ArrowUp", false, &state, false);
        assert_eq!(rt.menu_space.active_tab, Some(MenuSpaceTab::Log));
        assert_eq!(rt.menu_space.log_selected_index, Some(4));
        assert!(rt.menu_space.log_scroll > 0.0);

        // 按 ArrowDown 返回最新条并滚回底部
        rt.handle_key_down("ArrowDown", false, &state, false);
        assert_eq!(rt.menu_space.log_selected_index, Some(5));
        assert!(rt.menu_space.log_scroll.abs() < 1e-3);

        // Settings 界面按 ArrowDown / ArrowUp 滚动列表
        state.screen = ActiveScreen::Settings;
        rt.menu_space.active_tab = Some(MenuSpaceTab::Settings);
        rt.menu_space.settings_max_scroll = 400.0;
        rt.menu_space.settings_scroll = 0.0;
        rt.handle_key_down("ArrowDown", false, &state, false);
        assert!(rt.menu_space.settings_scroll > 0.0);
        let after_down = rt.menu_space.settings_scroll;
        rt.handle_key_down("ArrowUp", false, &state, false);
        assert!(rt.menu_space.settings_scroll < after_down);
    }

    #[test]
    fn choice_and_blocking_canvas_keep_existing_key_behavior() {
        let (mut rt, mut state) = new_dialogue_runtime();
        state.choices = vec![
            ChoiceItem {
                index: 0,
                caption: "选项 A".into(),
            },
            ChoiceItem {
                index: 1,
                caption: "选项 B".into(),
            },
        ];

        // 分支选项态：ArrowDown/ArrowUp 切换选中项而非推进或回退
        rt.handle_key_down("ArrowDown", false, &state, false);
        assert_eq!(rt.dialogue.selected_choice, Some(0));
        assert!(rt.take_pending_vm_commands().is_empty());

        rt.handle_key_down("ArrowDown", false, &state, false);
        assert_eq!(rt.dialogue.selected_choice, Some(1));
        rt.handle_key_down("Enter", false, &state, false);
        assert_eq!(rt.take_pending_vm_commands(), vec![UiCommand::Choose(1)]);

        // 阻塞式 ScriptCanvas 态拦截上下键，仅 Enter/Space/Escape 触发 CanvasComplete
        state.choices.clear();
        let mut ext = ExtendedUiState::default();
        ext.active_canvas = Some(ScriptCanvasState {
            id: "blocking_test_canvas".into(),
            blocking: true,
            ..Default::default()
        });
        state.extended = Some(ext);

        rt.handle_key_down("ArrowUp", false, &state, false);
        rt.handle_key_down("ArrowDown", false, &state, false);
        assert!(rt.take_pending_vm_commands().is_empty());

        rt.handle_key_down("Space", false, &state, false);
        assert_eq!(
            rt.take_pending_vm_commands(),
            vec![UiCommand::CanvasComplete]
        );
    }
}
