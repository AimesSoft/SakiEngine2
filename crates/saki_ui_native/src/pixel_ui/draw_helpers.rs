//! 像素画中画界面精确绘制辅助、可覆写调色板、9-slice 像素拉伸、多层光晕文字与通用滚动条组件。

use std::collections::BTreeMap;

use saki_renderer::{GlyphQuad, TextureKey, UiDrawCommand};

use crate::pixel_ui::ResizeEdge;
use crate::text::{PixelTextMetrics, TextEngine};

/// 像素画中画界面默认深紫粉调色板（可通过 `ProjectConfig.pixel_ui.palette` 按语义键覆写）。
pub mod palette {
    pub const BACKDROP: [f32; 4] = hex_const(0xFF120040);
    pub const THEME_PINK: [f32; 4] = hex_const(0xFFFF71DC);
    pub const MENU_TEXT: [f32; 4] = hex_const(0xFFE7D1E6);
    pub const MENU_GLOW_HOVER: [f32; 4] = hex_const(0xFFEAD5EA);
    pub const MENU_GLOW_DEFAULT: [f32; 4] = hex_const(0xFF9A16BB);
    pub const TITLE_GLOW_BLUE: [f32; 4] = hex_const(0xFF5316F9);
    pub const TITLE_GLOW_SECTION: [f32; 4] = hex_const(0xB35316F9);
    pub const LOG_GLOW_MAGENTA: [f32; 4] = hex_const(0xFFD732D6);
    pub const LOG_PROTAG_TEXT: [f32; 4] = hex_const(0xFFCEC2D0);
    pub const LOG_PROTAG_GLOW: [f32; 4] = hex_const(0xFF6320EC);
    pub const DIALOGUE_BODY: [f32; 4] = hex_const(0xFF6636C5);
    pub const DIALOGUE_KNOWLEDGE: [f32; 4] = hex_const(0xFF7356A7);
    pub const DIALOGUE_GLOW_INNER: [f32; 4] = hex_const(0xE6FEEFFE);
    pub const DIALOGUE_GLOW_OUTER: [f32; 4] = hex_const(0x80FEEFFE);
    pub const BRAND_PURPLE_LOADING: [f32; 4] = hex_const(0xFF6019FA);
    pub const BRAND_PURPLE_TRACK: [f32; 4] = hex_const(0xB36019F9);
    pub const BRAND_PURPLE_SCROLL: [f32; 4] = hex_const(0xFF6017FA);
    pub const BRAND_PURPLE_SCROLL_BG: [f32; 4] = hex_const(0x1A6017FA);
    pub const BRAND_PURPLE_SPEAKER: [f32; 4] = hex_const(0xFF5B16FA);
    pub const HEROINE_SPEAKER_TEXT: [f32; 4] = hex_const(0xFFEBD5EA);
    pub const READ_TAG_TEXT: [f32; 4] = hex_const(0xFFF6F3F5);
    pub const CHOICE_TEXT: [f32; 4] = hex_const(0xFF5718FD);
    pub const CHOICE_OUTLINE: [f32; 4] = hex_const(0xFFF2EAF9);
    pub const CHOICE_GLOW_DEFAULT: [f32; 4] = hex_const(0xFFE639D7);
    pub const NEON_MAGENTA_TOP: [f32; 4] = hex_const(0xFFE73DD8);
    pub const NEON_MAGENTA_LOADING: [f32; 4] = hex_const(0xFFE739D8);
    pub const QUIT_NORMAL: [f32; 4] = hex_const(0xFFE639D7);
    pub const QUIT_HOVER: [f32; 4] = hex_const(0xFFEA42DD);
    pub const STAGE_BORDER: [f32; 4] = hex_const(0xC0FFFFFF);
    pub const SCENE_HUD_TEXT: [f32; 4] = hex_const(0xFFEAD4EB);
    pub const SCENE_HUD_GLOW: [f32; 4] = hex_const(0xFFAD4AE2);
    pub const INDICATOR_OUTLINE: [f32; 4] = hex_const(0xFFECDFF5);
    pub const INDICATOR_GLOW: [f32; 4] = hex_const(0xAAECDFF5);
    pub const DEAD_END_BG: [f32; 4] = hex_const(0xFFF67FFF);
    pub const DEAD_END_TEXT: [f32; 4] = hex_const(0xFFFF00A8);
    pub const COUNTDOWN_FLASH: [f32; 4] = hex_const(0x33F10083);
    pub const SLIDER_FILL: [f32; 4] = hex_const(0xFFEED9EC);
    pub const MENU_FALLBACK_BG: [f32; 4] = hex_const(0xFF0B0711);
    pub const TOPBAR_BTN_GLOW: [f32; 4] = hex_const(0xFFD06AFF);
    pub const WHITE: [f32; 4] = [1.0, 1.0, 1.0, 1.0];

    pub const fn hex_const(argb: u32) -> [f32; 4] {
        let a = ((argb >> 24) & 0xFF) as f32 / 255.0;
        let r = ((argb >> 16) & 0xFF) as f32 / 255.0;
        let g = ((argb >> 8) & 0xFF) as f32 / 255.0;
        let b = (argb & 0xFF) as f32 / 255.0;
        [r, g, b, a]
    }
}

/// 运行时像素主题调色板（默认采用深紫粉预设，并支持由 `ProjectConfig.pixel_ui.palette` 按键覆写）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PixelThemePalette {
    pub backdrop: [f32; 4],
    pub theme_pink: [f32; 4],
    pub menu_text: [f32; 4],
    pub menu_glow_hover: [f32; 4],
    pub menu_glow_default: [f32; 4],
    pub title_glow_blue: [f32; 4],
    pub title_glow_section: [f32; 4],
    pub log_glow_magenta: [f32; 4],
    pub log_protag_text: [f32; 4],
    pub log_protag_glow: [f32; 4],
    pub dialogue_body: [f32; 4],
    pub dialogue_knowledge: [f32; 4],
    pub dialogue_glow_inner: [f32; 4],
    pub dialogue_glow_outer: [f32; 4],
    pub brand_purple_loading: [f32; 4],
    pub brand_purple_track: [f32; 4],
    pub brand_purple_scroll: [f32; 4],
    pub brand_purple_scroll_bg: [f32; 4],
    pub brand_purple_speaker: [f32; 4],
    pub heroine_speaker_text: [f32; 4],
    pub read_tag_text: [f32; 4],
    pub choice_text: [f32; 4],
    pub choice_outline: [f32; 4],
    pub choice_glow_default: [f32; 4],
    pub neon_magenta_top: [f32; 4],
    pub neon_magenta_loading: [f32; 4],
    pub quit_normal: [f32; 4],
    pub quit_hover: [f32; 4],
    pub stage_border: [f32; 4],
    pub scene_hud_text: [f32; 4],
    pub scene_hud_glow: [f32; 4],
    pub indicator_outline: [f32; 4],
    pub indicator_glow: [f32; 4],
    pub dead_end_bg: [f32; 4],
    pub dead_end_text: [f32; 4],
    pub countdown_flash: [f32; 4],
    pub slider_fill: [f32; 4],
    pub menu_fallback_bg: [f32; 4],
    pub topbar_btn_glow: [f32; 4],
    pub white: [f32; 4],
}

impl Default for PixelThemePalette {
    fn default() -> Self {
        Self {
            backdrop: palette::BACKDROP,
            theme_pink: palette::THEME_PINK,
            menu_text: palette::MENU_TEXT,
            menu_glow_hover: palette::MENU_GLOW_HOVER,
            menu_glow_default: palette::MENU_GLOW_DEFAULT,
            title_glow_blue: palette::TITLE_GLOW_BLUE,
            title_glow_section: palette::TITLE_GLOW_SECTION,
            log_glow_magenta: palette::LOG_GLOW_MAGENTA,
            log_protag_text: palette::LOG_PROTAG_TEXT,
            log_protag_glow: palette::LOG_PROTAG_GLOW,
            dialogue_body: palette::DIALOGUE_BODY,
            dialogue_knowledge: palette::DIALOGUE_KNOWLEDGE,
            dialogue_glow_inner: palette::DIALOGUE_GLOW_INNER,
            dialogue_glow_outer: palette::DIALOGUE_GLOW_OUTER,
            brand_purple_loading: palette::BRAND_PURPLE_LOADING,
            brand_purple_track: palette::BRAND_PURPLE_TRACK,
            brand_purple_scroll: palette::BRAND_PURPLE_SCROLL,
            brand_purple_scroll_bg: palette::BRAND_PURPLE_SCROLL_BG,
            brand_purple_speaker: palette::BRAND_PURPLE_SPEAKER,
            heroine_speaker_text: palette::HEROINE_SPEAKER_TEXT,
            read_tag_text: palette::READ_TAG_TEXT,
            choice_text: palette::CHOICE_TEXT,
            choice_outline: palette::CHOICE_OUTLINE,
            choice_glow_default: palette::CHOICE_GLOW_DEFAULT,
            neon_magenta_top: palette::NEON_MAGENTA_TOP,
            neon_magenta_loading: palette::NEON_MAGENTA_LOADING,
            quit_normal: palette::QUIT_NORMAL,
            quit_hover: palette::QUIT_HOVER,
            stage_border: palette::STAGE_BORDER,
            scene_hud_text: palette::SCENE_HUD_TEXT,
            scene_hud_glow: palette::SCENE_HUD_GLOW,
            indicator_outline: palette::INDICATOR_OUTLINE,
            indicator_glow: palette::INDICATOR_GLOW,
            dead_end_bg: palette::DEAD_END_BG,
            dead_end_text: palette::DEAD_END_TEXT,
            countdown_flash: palette::COUNTDOWN_FLASH,
            slider_fill: palette::SLIDER_FILL,
            menu_fallback_bg: palette::MENU_FALLBACK_BG,
            topbar_btn_glow: palette::TOPBAR_BTN_GLOW,
            white: palette::WHITE,
        }
    }
}

impl PixelThemePalette {
    /// 基于默认预设应用配置表中的 Hex 语义色覆写（键名不区分大小写）。
    pub fn from_overrides(overrides: &BTreeMap<String, String>) -> Self {
        let mut p = Self::default();
        for (k, raw) in overrides {
            let key = k.trim().to_ascii_lowercase();
            let slot: Option<&mut [f32; 4]> = match key.as_str() {
                "backdrop" => Some(&mut p.backdrop),
                "theme_pink" => Some(&mut p.theme_pink),
                "menu_text" => Some(&mut p.menu_text),
                "menu_glow_hover" => Some(&mut p.menu_glow_hover),
                "menu_glow_default" => Some(&mut p.menu_glow_default),
                "title_glow_blue" => Some(&mut p.title_glow_blue),
                "title_glow_section" => Some(&mut p.title_glow_section),
                "log_glow_magenta" => Some(&mut p.log_glow_magenta),
                "log_protag_text" => Some(&mut p.log_protag_text),
                "log_protag_glow" => Some(&mut p.log_protag_glow),
                "dialogue_body" => Some(&mut p.dialogue_body),
                "dialogue_knowledge" => Some(&mut p.dialogue_knowledge),
                "dialogue_glow_inner" => Some(&mut p.dialogue_glow_inner),
                "dialogue_glow_outer" => Some(&mut p.dialogue_glow_outer),
                "brand_purple_loading" => Some(&mut p.brand_purple_loading),
                "brand_purple_track" => Some(&mut p.brand_purple_track),
                "brand_purple_scroll" => Some(&mut p.brand_purple_scroll),
                "brand_purple_scroll_bg" => Some(&mut p.brand_purple_scroll_bg),
                "brand_purple_speaker" => Some(&mut p.brand_purple_speaker),
                "heroine_speaker_text" => Some(&mut p.heroine_speaker_text),
                "read_tag_text" => Some(&mut p.read_tag_text),
                "choice_text" => Some(&mut p.choice_text),
                "choice_outline" => Some(&mut p.choice_outline),
                "choice_glow_default" => Some(&mut p.choice_glow_default),
                "neon_magenta_top" => Some(&mut p.neon_magenta_top),
                "neon_magenta_loading" => Some(&mut p.neon_magenta_loading),
                "quit_normal" => Some(&mut p.quit_normal),
                "quit_hover" => Some(&mut p.quit_hover),
                "stage_border" => Some(&mut p.stage_border),
                "scene_hud_text" => Some(&mut p.scene_hud_text),
                "scene_hud_glow" => Some(&mut p.scene_hud_glow),
                "indicator_outline" => Some(&mut p.indicator_outline),
                "indicator_glow" => Some(&mut p.indicator_glow),
                "dead_end_bg" => Some(&mut p.dead_end_bg),
                "dead_end_text" => Some(&mut p.dead_end_text),
                "countdown_flash" => Some(&mut p.countdown_flash),
                "slider_fill" => Some(&mut p.slider_fill),
                "menu_fallback_bg" => Some(&mut p.menu_fallback_bg),
                "topbar_btn_glow" => Some(&mut p.topbar_btn_glow),
                "white" => Some(&mut p.white),
                _ => None,
            };
            if let Some(target) = slot {
                *target = parse_hex_rgba(raw, *target);
            }
        }
        p
    }
}

/// 标准 UI 音效语义键（供宿主映射到 `Assets/sound/{key}.mp3` 或 `ProjectConfig.audio.ui_sounds`）。
pub mod sfx {
    pub const HOVER: &str = "ui_hover";
    pub const CLICK: &str = "ui_click";
    pub const BACK: &str = "ui_back";
    pub const ADJUST: &str = "ui_adjust";
}

/// 解析 `#RGB` / `#RRGGBB` / `#AARRGGBB`（兼容 `0x...` 前缀）为线性 RGBA `[f32; 4]`。
pub fn parse_hex_rgba(raw: &str, fallback: [f32; 4]) -> [f32; 4] {
    let s = raw
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X")
        .trim_start_matches('#');
    match s.len() {
        3 => {
            let r = u8::from_str_radix(&s[0..1], 16).ok();
            let g = u8::from_str_radix(&s[1..2], 16).ok();
            let b = u8::from_str_radix(&s[2..3], 16).ok();
            if let (Some(r), Some(g), Some(b)) = (r, g, b) {
                [
                    ((r << 4) | r) as f32 / 255.0,
                    ((g << 4) | g) as f32 / 255.0,
                    ((b << 4) | b) as f32 / 255.0,
                    1.0,
                ]
            } else {
                fallback
            }
        }
        6 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok();
            let g = u8::from_str_radix(&s[2..4], 16).ok();
            let b = u8::from_str_radix(&s[4..6], 16).ok();
            if let (Some(r), Some(g), Some(b)) = (r, g, b) {
                [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0]
            } else {
                fallback
            }
        }
        8 => {
            // 与 Flutter / SakiEngine 规范一致：`#AARRGGBB`
            let a = u8::from_str_radix(&s[0..2], 16).ok();
            let r = u8::from_str_radix(&s[2..4], 16).ok();
            let g = u8::from_str_radix(&s[4..6], 16).ok();
            let b = u8::from_str_radix(&s[6..8], 16).ok();
            if let (Some(a), Some(r), Some(g), Some(b)) = (a, r, g, b) {
                [
                    r as f32 / 255.0,
                    g as f32 / 255.0,
                    b as f32 / 255.0,
                    a as f32 / 255.0,
                ]
            } else {
                fallback
            }
        }
        _ => fallback,
    }
}

#[inline]
pub fn with_alpha(color: [f32; 4], alpha_mul: f32) -> [f32; 4] {
    [color[0], color[1], color[2], (color[3] * alpha_mul).clamp(0.0, 1.0)]
}

#[inline]
pub fn lerp_rgba(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
        a[3] + (b[3] - a[3]) * t,
    ]
}

#[inline]
pub fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

#[inline]
pub fn ease_in_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * t
}

#[inline]
pub fn ease_in_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) * 0.5
    }
}

#[inline]
pub fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
pub fn point_in_rect(pos: [f32; 2], rect: [f32; 4]) -> bool {
    pos[0] >= rect[0]
        && pos[0] <= rect[0] + rect[2]
        && pos[1] >= rect[1]
        && pos[1] <= rect[1] + rect[3]
}

/// 自定义像素鼠标状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PixelCursorKind {
    #[default]
    Default,
    Click,
    TooltipOnly,
    Move,
    ResizeNS,
    ResizeEW,
    ResizeNESW,
    ResizeNWSE,
}

impl PixelCursorKind {
    pub fn from_resize_edge(edge: ResizeEdge) -> Self {
        match edge {
            ResizeEdge::North | ResizeEdge::South => Self::ResizeNS,
            ResizeEdge::East | ResizeEdge::West => Self::ResizeEW,
            ResizeEdge::NorthEast | ResizeEdge::SouthWest => Self::ResizeNESW,
            ResizeEdge::NorthWest | ResizeEdge::SouthEast => Self::ResizeNWSE,
        }
    }
}

/// 所有可交互区域触发的强类型动作（覆盖主菜单、对话、选项、菜单空间与覆盖层）。
#[derive(Debug, Clone, PartialEq)]
pub enum HitAction {
    // 顶部自定义窗口标题栏
    TopBarDrag,
    TopBarMinimize,
    TopBarToggleFullscreen,
    TopBarClose,
    WindowResizeEdge(ResizeEdge),

    // 主菜单
    MainMenuStart,
    MainMenuLoad,
    MainMenuSettings,
    MainMenuAbout,
    MainMenuGallery,
    MainMenuQuit,
    MainMenuBackdrop,

    // 对话框与播控
    DialogueAdvance,
    DialogueHide,
    DialogueShow,
    DialogueQuickSave,
    DialogueQuickLoad,
    DialogueSave,
    DialogueLoad,
    DialogueSettings,
    DialogueFastForward,
    DialogueNextChoice,
    DialogueToggleAuto,
    DialogueToggleLock,
    DialogueOpenLog,
    DialogueScrollbarTrack { track_rect: [f32; 4] },

    // 分支选项
    BranchChoice(usize),

    // 统一菜单空间
    MenuTab(crate::pixel_ui::MenuSpaceTab),
    MenuReturnToMainMenu,
    MenuClose,
    MenuWindowDrag,
    MenuWindowResize(ResizeEdge),
    SaveSlotClick { slot_id: String, is_save_mode: bool },
    SaveSlotToggleLock(String),
    SaveSlotRequestDelete(String),
    SavePageTab(String),
    SavePageStep(i32),
    SettingsOption { key: String, value: String },
    SettingsSlider {
        key: String,
        track_rect: [f32; 4],
        min: f32,
        max: f32,
        steps: u32,
    },
    LogJump(usize),
    AboutDeveloperEasterEgg,
    ScrollbarTrack {
        id: String,
        track_rect: [f32; 4],
        thumb_h: f32,
        max_scroll: f32,
        reverse: bool,
    },
    ScrollbarStep {
        id: String,
        delta: f32,
        max_scroll: f32,
    },

    // 弹窗与覆盖层（阶段 5 实现完整交互）
    ConfirmAccept,
    ConfirmCancel,
    PopupNo,
    FullscreenTextAdvance,
    ExprEditorSelect(String),
    ExprEditorClose,
}

/// 注册到当前帧的可点击/可悬停控件。
#[derive(Debug, Clone)]
pub struct PixelHitRegion {
    pub id: String,
    pub rect: [f32; 4],
    pub clip: Option<[f32; 4]>,
    pub action: HitAction,
    pub cursor: PixelCursorKind,
    pub tooltip: Option<String>,
    pub hover_sound: bool,
    pub enabled: bool,
}

impl PixelHitRegion {
    pub fn contains(&self, pos: [f32; 2]) -> bool {
        if !self.enabled {
            return false;
        }
        if let Some(clip) = self.clip {
            if !point_in_rect(pos, clip) {
                return false;
            }
        }
        point_in_rect(pos, self.rect)
    }
}

/// 绘制实心矩形（默认像素对齐）。
pub fn push_solid_rect(cmds: &mut Vec<UiDrawCommand>, rect: [f32; 4], color: [f32; 4]) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 || color[3] <= 0.001 {
        return;
    }
    cmds.push(UiDrawCommand::StyledQuad {
        rect,
        uv: [0.0, 0.0, 1.0, 1.0],
        color,
        border_color: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        texture: None,
        use_linear: Some(false),
        anim_elapsed_secs: None,
        rotation_rad: 0.0,
    });
}

/// 绘制带边框与圆角的矩形。
pub fn push_bordered_rect(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    color: [f32; 4],
    border_color: [f32; 4],
    border_width: f32,
    radius: f32,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    cmds.push(UiDrawCommand::StyledQuad {
        rect,
        uv: [0.0, 0.0, 1.0, 1.0],
        color,
        border_color,
        border_width,
        radius,
        texture: None,
        use_linear: Some(false),
        anim_elapsed_secs: None,
        rotation_rad: 0.0,
    });
}

/// 绘制矩形空心像素边框（4 条边，绝不遮挡内部画面，专供画中画舞台外框）。
pub fn push_rect_outline(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    thickness: f32,
    color: [f32; 4],
) {
    let t = thickness.max(1.0);
    if rect[2] <= 0.0 || rect[3] <= 0.0 || color[3] <= 0.001 {
        return;
    }
    // 顶
    push_solid_rect(cmds, [rect[0] - t, rect[1] - t, rect[2] + t * 2.0, t], color);
    // 底
    push_solid_rect(cmds, [rect[0] - t, rect[1] + rect[3], rect[2] + t * 2.0, t], color);
    // 左
    push_solid_rect(cmds, [rect[0] - t, rect[1], t, rect[3]], color);
    // 右
    push_solid_rect(cmds, [rect[0] + rect[2], rect[1], t, rect[3]], color);
}

/// 绘制最近邻像素纹理（`FilterQuality.none`）。
pub fn push_pixel_image(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    texture: TextureKey,
    alpha: f32,
) {
    push_styled_image(
        cmds,
        rect,
        [0.0, 0.0, 1.0, 1.0],
        [1.0, 1.0, 1.0, alpha.clamp(0.0, 1.0)],
        texture,
        Some(false),
        None,
        0.0,
    );
}

/// 绘制垂直翻转的最近邻像素纹理（用于进度条偶周期 `bar1/2/3` 及滚动条底端装饰头）。
pub fn push_pixel_image_flip_y(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    texture: TextureKey,
    alpha: f32,
) {
    push_styled_image(
        cmds,
        rect,
        [0.0, 1.0, 1.0, 0.0],
        [1.0, 1.0, 1.0, alpha.clamp(0.0, 1.0)],
        texture,
        Some(false),
        None,
        0.0,
    );
}

/// 完整参数 `StyledQuad` 图片绘制封装。
#[allow(clippy::too_many_arguments)]
pub fn push_styled_image(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    uv: [f32; 4],
    color: [f32; 4],
    texture: TextureKey,
    use_linear: Option<bool>,
    anim_elapsed_secs: Option<f32>,
    rotation_rad: f32,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 || color[3] <= 0.001 {
        return;
    }
    cmds.push(UiDrawCommand::StyledQuad {
        rect,
        uv,
        color,
        border_color: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        texture: Some(texture),
        use_linear,
        anim_elapsed_secs,
        rotation_rad,
    });
}

/// 绘制带双层柔光外扩的像素图标（对应 Flutter `ImageFiltered + ColorFiltered + Transform.scale` 发光按钮）。
#[allow(clippy::too_many_arguments)]
pub fn push_glowing_pixel_icon(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    texture: TextureKey,
    tint: [f32; 4],
    glow_color: [f32; 4],
    inner_glow_alpha: f32,
    outer_glow_alpha: f32,
    inner_scale: f32,
    outer_scale: f32,
    use_linear: Option<bool>,
) {
    let scale_rect = |s: f32| -> [f32; 4] {
        let nw = rect[2] * s;
        let nh = rect[3] * s;
        [
            rect[0] - (nw - rect[2]) * 0.5,
            rect[1] - (nh - rect[3]) * 0.5,
            nw,
            nh,
        ]
    };

    if outer_glow_alpha > 0.01 && glow_color[3] > 0.01 {
        let r_out = scale_rect(outer_scale);
        let c = with_alpha(glow_color, outer_glow_alpha * tint[3]);
        for (ox, oy) in [(-1.5, 0.0), (1.5, 0.0), (0.0, -1.5), (0.0, 1.5)] {
            push_styled_image(
                cmds,
                [r_out[0] + ox, r_out[1] + oy, r_out[2], r_out[3]],
                [0.0, 0.0, 1.0, 1.0],
                with_alpha(c, 0.45),
                texture.clone(),
                Some(true),
                None,
                0.0,
            );
        }
    }
    if inner_glow_alpha > 0.01 && glow_color[3] > 0.01 {
        let r_in = scale_rect(inner_scale);
        push_styled_image(
            cmds,
            r_in,
            [0.0, 0.0, 1.0, 1.0],
            with_alpha(glow_color, inner_glow_alpha * tint[3]),
            texture.clone(),
            Some(true),
            None,
            0.0,
        );
    }
    push_styled_image(
        cmds,
        rect,
        [0.0, 0.0, 1.0, 1.0],
        tint,
        texture,
        use_linear,
        None,
        0.0,
    );
}

/// 像素级 9-slice 拉伸（用 9 个最近邻 `StyledQuad` 精确切片，零渗色，专供 Tooltip `88×34` 与窗口顶条）。
/// `center_slice`: `[left, top, width, height]`（源图逻辑像素）。
pub fn push_nine_slice_pixel(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    texture: TextureKey,
    tex_size: [f32; 2],
    center_slice: [f32; 4],
    color: [f32; 4],
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 || tex_size[0] <= 0.0 || tex_size[1] <= 0.0 {
        return;
    }
    let tw = tex_size[0];
    let th = tex_size[1];
    let l = center_slice[0].clamp(0.0, tw);
    let t = center_slice[1].clamp(0.0, th);
    let cw = center_slice[2].clamp(0.0, tw - l);
    let ch = center_slice[3].clamp(0.0, th - t);
    let r = (tw - l - cw).max(0.0);
    let b = (th - t - ch).max(0.0);

    // 垂直等比缩放角帽（保持四角像素锐利不畸变）
    let cap_scale = if t + b > 0.0 && rect[3] < th {
        rect[3] / th
    } else if rect[3] > th && ch <= 0.0 {
        rect[3] / th
    } else {
        (rect[3] / th).min(1.0).max(rect[3] / th).min(2.0)
    };
    let dl = (l * cap_scale).min(rect[2] * 0.45);
    let dr = (r * cap_scale).min(rect[2] * 0.45);
    let dt = (t * cap_scale).min(rect[3] * 0.45);
    let db = (b * cap_scale).min(rect[3] * 0.45);
    let dmw = (rect[2] - dl - dr).max(0.0);
    let dmh = (rect[3] - dt - db).max(0.0);

    let xs = [rect[0], rect[0] + dl, rect[0] + dl + dmw, rect[0] + rect[2]];
    let ys = [rect[1], rect[1] + dt, rect[1] + dt + dmh, rect[1] + rect[3]];
    let us = [0.0, l / tw, (l + cw) / tw, 1.0];
    let vs = [0.0, t / th, (t + ch) / th, 1.0];

    for row in 0..3 {
        let h = ys[row + 1] - ys[row];
        if h <= 0.05 || (vs[row + 1] - vs[row]).abs() < 1e-5 {
            continue;
        }
        for col in 0..3 {
            let w = xs[col + 1] - xs[col];
            if w <= 0.05 || (us[col + 1] - us[col]).abs() < 1e-5 {
                continue;
            }
            push_styled_image(
                cmds,
                [xs[col], ys[row], w, h],
                [us[col], vs[row], us[col + 1], vs[row + 1]],
                color,
                texture.clone(),
                Some(false),
                None,
                0.0,
            );
        }
    }
}

/// 垂直三段像素拉伸（专供窗口顶栏 `bar.png`、`scroll_bar_background.png`、`scroll_bar.png`）。
#[allow(clippy::too_many_arguments)]
pub fn push_vertical_pixel_stretch(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    texture: TextureKey,
    tex_w: f32,
    tex_h: f32,
    top_cap: f32,
    bottom_cap: f32,
    alpha: f32,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 || tex_w <= 0.0 || tex_h <= 0.0 {
        return;
    }
    let scale = rect[2] / tex_w;
    let dst_top = (top_cap * scale).min(rect[3] * 0.5);
    let dst_bot = (bottom_cap * scale).min(rect[3] - dst_top);
    let dst_mid = (rect[3] - dst_top - dst_bot).max(0.0);

    let v_top = (top_cap / tex_h).clamp(0.0, 1.0);
    let v_bot = ((tex_h - bottom_cap) / tex_h).clamp(v_top, 1.0);
    let color = [1.0, 1.0, 1.0, alpha.clamp(0.0, 1.0)];

    if dst_top > 0.05 && v_top > 0.0 {
        push_styled_image(
            cmds,
            [rect[0], rect[1], rect[2], dst_top],
            [0.0, 0.0, 1.0, v_top],
            color,
            texture.clone(),
            Some(false),
            None,
            0.0,
        );
    }
    if dst_mid > 0.05 && v_bot > v_top {
        push_styled_image(
            cmds,
            [rect[0], rect[1] + dst_top, rect[2], dst_mid],
            [0.0, v_top, 1.0, v_bot],
            color,
            texture.clone(),
            Some(false),
            None,
            0.0,
        );
    }
    if dst_bot > 0.05 && v_bot < 1.0 {
        push_styled_image(
            cmds,
            [rect[0], rect[1] + dst_top + dst_mid, rect[2], dst_bot],
            [0.0, v_bot, 1.0, 1.0],
            color,
            texture,
            Some(false),
            None,
            0.0,
        );
    }
}

/// 文字阴影/光晕/描边层规格。
#[derive(Debug, Clone, Copy)]
pub struct TextShadowSpec {
    pub color: [f32; 4],
    pub offset: [f32; 2],
    pub blur: f32,
    /// 若 `> 0.0`，按 4 方向扩张模拟像素光晕/描边。
    pub spread: f32,
}

impl TextShadowSpec {
    pub const fn glow(color: [f32; 4], blur: f32, spread: f32) -> Self {
        Self {
            color,
            offset: [0.0, 0.0],
            blur,
            spread,
        }
    }

    pub const fn outline(color: [f32; 4], width: f32) -> Self {
        Self {
            color,
            offset: [0.0, 0.0],
            blur: 0.0,
            spread: width,
        }
    }

    pub const fn drop(color: [f32; 4], offset: [f32; 2], blur: f32) -> Self {
        Self {
            color,
            offset,
            blur,
            spread: 0.0,
        }
    }
}

/// 在 `cmds` 中发射带多层光晕/描边的像素文字并返回布局度量。
#[allow(clippy::too_many_arguments)]
pub fn push_pixel_text_styled(
    cmds: &mut Vec<UiDrawCommand>,
    text_engine: &mut TextEngine,
    text: &str,
    rect: [f32; 4],
    font_stack: &str,
    font_size: f32,
    font_weight: u16,
    line_height: f32,
    letter_spacing: f32,
    text_align: &str,
    color: [f32; 4],
    shadows: &[TextShadowSpec],
    v_center: bool,
    no_wrap: bool,
    pixel_scale: [f32; 2],
    locale_override: Option<&str>,
) -> PixelTextMetrics {
    if text.is_empty() || color[3] <= 0.002 {
        return PixelTextMetrics::default();
    }
    let (fg_quads, metrics) = text_engine.layout_pixel_text(
        text,
        rect,
        font_stack,
        font_size,
        font_weight,
        line_height,
        letter_spacing,
        text_align,
        color,
        v_center,
        no_wrap,
        pixel_scale,
        locale_override,
    );
    if fg_quads.is_empty() {
        return metrics;
    }

    if shadows.is_empty() {
        cmds.push(UiDrawCommand::GlyphRun { glyphs: fg_quads });
        return metrics;
    }

    let mut combined: Vec<GlyphQuad> = Vec::with_capacity(fg_quads.len() * (1 + shadows.len() * 16));
    // saki_renderer 的 mode=1 字形着色器已升级为「9-tap 各向同性高斯柔光 + 单字形图集 UV 钳制」，
    // 绝不会串采邻字，因此可安全使用更高 blur 值获得丝滑均匀的霓虹柔光与暗投影托底。
    const MAX_SOFT_GLOW_BLUR: f32 = 1.15;
    const RING8: [(f32, f32); 8] = [
        (1.0, 0.0),
        (-1.0, 0.0),
        (0.0, 1.0),
        (0.0, -1.0),
        (0.7071, 0.7071),
        (-0.7071, 0.7071),
        (0.7071, -0.7071),
        (-0.7071, -0.7071),
    ];

    for sh in shadows {
        // 严格对齐 Flutter `Shadow.color`：阴影透明度独立于前景文字透明度，绝不二次乘 `color[3]`
        // （否则分页 2–9 / 设置未选中项 / 禁用 `<` 等半透文字背后的深紫暗影会被砍半导致融底或反白）。
        let eff_alpha = sh.color[3].clamp(0.0, 1.0);
        if eff_alpha <= 0.005 {
            continue;
        }
        let has_offset = sh.offset[0].abs() > 0.01 || sh.offset[1].abs() > 0.01;
        if sh.blur <= 0.01 && sh.spread > 0.01 {
            // Crisp 4-way pixel outline (used by branch choice buttons & status indicator).
            let d = sh.spread;
            let dc = [sh.color[0], sh.color[1], sh.color[2], eff_alpha];
            for &(ox, oy) in &[(-d, 0.0), (d, 0.0), (0.0, -d), (0.0, d)] {
                for g in &fg_quads {
                    combined.push(GlyphQuad {
                        rect: [
                            g.rect[0] + sh.offset[0] + ox,
                            g.rect[1] + sh.offset[1] + oy,
                            g.rect[2],
                            g.rect[3],
                        ],
                        uv: g.uv,
                        color: dc,
                        blur: 0.0,
                    });
                }
            }
        } else if has_offset || (sh.blur <= 0.01 && sh.spread <= 0.01) {
            // Directional drop shadow.
            let safe_blur = (sh.blur * 0.14).clamp(0.0, MAX_SOFT_GLOW_BLUR);
            let sc = [
                sh.color[0],
                sh.color[1],
                sh.color[2],
                if sh.blur > 0.01 {
                    (eff_alpha * 0.78).clamp(0.0, 1.0)
                } else {
                    eff_alpha
                },
            ];
            for g in &fg_quads {
                combined.push(GlyphQuad {
                    rect: [
                        g.rect[0] + sh.offset[0],
                        g.rect[1] + sh.offset[1],
                        g.rect[2],
                        g.rect[3],
                    ],
                    uv: g.uv,
                    color: sc,
                    blur: safe_blur,
                });
            }
        } else {
            // 9-tap 高斯柔光 + 多圈径向扩撒：兼顾小字锐度（HUD/正文低 alpha 不糊块）与
            // 大标题 / 选中高亮 / QUIT 蓝紫发光 / 粉底深紫暗投影的饱满对比度。
            let inner_blur = (sh.blur * 0.11).clamp(0.45, 0.85);
            let max_inner_r = (font_size * 0.068).clamp(1.1, 3.8);
            let inner_r = if sh.spread > 0.01 {
                sh.spread.min(max_inner_r)
            } else {
                (sh.blur * 0.24).clamp(0.85, max_inner_r)
            };
            let inner_alpha = (eff_alpha * 0.25).clamp(0.0, 0.30);
            let inner_col = [sh.color[0], sh.color[1], sh.color[2], inner_alpha];
            for &(dx, dy) in &RING8 {
                let ox = dx * inner_r;
                let oy = dy * inner_r;
                for g in &fg_quads {
                    combined.push(GlyphQuad {
                        rect: [g.rect[0] + ox, g.rect[1] + oy, g.rect[2], g.rect[3]],
                        uv: g.uv,
                        color: inner_col,
                        blur: inner_blur,
                    });
                }
            }
            if sh.blur >= 4.5 {
                let max_outer_r = (font_size * 0.145).clamp(2.2, 8.0);
                let outer_r = (sh.blur * 0.50).clamp(inner_r + 1.0, max_outer_r);
                let outer_alpha = (eff_alpha * 0.115).clamp(0.0, 0.145);
                let outer_col = [sh.color[0], sh.color[1], sh.color[2], outer_alpha];
                for &(dx, dy) in &RING8 {
                    let ox = dx * outer_r;
                    let oy = dy * outer_r;
                    for g in &fg_quads {
                        combined.push(GlyphQuad {
                            rect: [g.rect[0] + ox, g.rect[1] + oy, g.rect[2], g.rect[3]],
                            uv: g.uv,
                            color: outer_col,
                            blur: MAX_SOFT_GLOW_BLUR,
                        });
                    }
                }
            }
            if sh.blur >= 13.0 {
                let max_far_r = (font_size * 0.22).clamp(4.0, 12.0);
                let far_r = (sh.blur * 0.72).clamp(inner_r + 2.4, max_far_r);
                let far_alpha = (eff_alpha * 0.055).clamp(0.0, 0.07);
                let far_col = [sh.color[0], sh.color[1], sh.color[2], far_alpha];
                for &(dx, dy) in &RING8 {
                    let ox = dx * far_r;
                    let oy = dy * far_r;
                    for g in &fg_quads {
                        combined.push(GlyphQuad {
                            rect: [g.rect[0] + ox, g.rect[1] + oy, g.rect[2], g.rect[3]],
                            uv: g.uv,
                            color: far_col,
                            blur: MAX_SOFT_GLOW_BLUR,
                        });
                    }
                }
            }
        }
    }
    combined.extend(fg_quads);
    cmds.push(UiDrawCommand::GlyphRun { glyphs: combined });
    metrics
}

/// 绘制通用的像素纵向拉伸滚动条（供设置页、日志页、关于页复用）。
///
/// 布局规格：
/// - 槽图 `gui/scroll_bar_background.png`（`9×807`, `topCap=16, bottomCap=16`）
/// - 滑块 `gui/scroll_bar.png`（`19×103`, `topCap=50, bottomCap=50`, 最小滑块高 `100`）
/// - 顶/底装饰头 `gui/scroll_bar_head.png`（`25×22`, 顶头 `top = track_y - 5`, 底头 `flipY`）
/// - 支持点击轨道跳转、拖拽滑块与上下端点微调按钮。
#[allow(clippy::too_many_arguments)]
pub fn draw_stretch_scrollbar(
    cmds: &mut Vec<UiDrawCommand>,
    hits: &mut Vec<PixelHitRegion>,
    id: &str,
    track_rect: [f32; 4],
    viewport_h: f32,
    content_h: f32,
    scroll_offset: f32,
    reverse: bool,
    tex_bg: TextureKey,
    tex_thumb: TextureKey,
    tex_head: TextureKey,
) {
    let max_scroll = (content_h - viewport_h).max(0.0);
    if max_scroll <= 1.0 || track_rect[3] < 40.0 {
        return;
    }

    let cx = track_rect[0] + track_rect[2] * 0.5;
    // 槽图宽 9px，上下各外延 8px
    let bg_rect = [cx - 4.5, track_rect[1] - 8.0, 9.0, track_rect[3] + 16.0];
    push_vertical_pixel_stretch(cmds, bg_rect, tex_bg, 9.0, 807.0, 16.0, 16.0, 1.0);

    // 顶/底装饰头（25×22）作为上下微调按钮
    let top_head = [cx - 12.5, track_rect[1] - 5.0, 25.0, 22.0];
    let bot_head = [cx - 12.5, track_rect[1] + track_rect[3] - 17.0, 25.0, 22.0];
    push_pixel_image(cmds, top_head, tex_head.clone(), 1.0);
    push_pixel_image_flip_y(cmds, bot_head, tex_head, 1.0);

    // 滑块尺寸与锚点行程
    let usable_h = (track_rect[3] - 18.0).max(100.0);
    let ratio = (viewport_h / content_h.max(1.0)).clamp(0.05, 1.0);
    let thumb_h = (usable_h * ratio).clamp(100.0, usable_h);
    let travel = (usable_h - thumb_h).max(0.0);
    let raw_frac = (scroll_offset / max_scroll).clamp(0.0, 1.0);
    let frac = if reverse { 1.0 - raw_frac } else { raw_frac };
    let thumb_y = track_rect[1] + 9.0 + travel * frac;
    let thumb_rect = [cx - 9.5, thumb_y, 19.0, thumb_h];
    push_vertical_pixel_stretch(cmds, thumb_rect, tex_thumb, 19.0, 103.0, 50.0, 50.0, 1.0);

    let step = (viewport_h * 0.25).max(48.0);
    hits.push(PixelHitRegion {
        id: format!("scrollbar_up_{id}"),
        rect: top_head,
        clip: None,
        action: HitAction::ScrollbarStep {
            id: id.to_string(),
            delta: if reverse { step } else { -step },
            max_scroll,
        },
        cursor: PixelCursorKind::Click,
        tooltip: None,
        hover_sound: false,
        enabled: true,
    });
    hits.push(PixelHitRegion {
        id: format!("scrollbar_down_{id}"),
        rect: bot_head,
        clip: None,
        action: HitAction::ScrollbarStep {
            id: id.to_string(),
            delta: if reverse { -step } else { step },
            max_scroll,
        },
        cursor: PixelCursorKind::Click,
        tooltip: None,
        hover_sound: false,
        enabled: true,
    });
    hits.push(PixelHitRegion {
        id: format!("scrollbar_track_{id}"),
        rect: [cx - 14.0, track_rect[1] + 17.0, 28.0, (track_rect[3] - 34.0).max(1.0)],
        clip: None,
        action: HitAction::ScrollbarTrack {
            id: id.to_string(),
            track_rect: [cx - 14.0, track_rect[1] + 9.0, 28.0, usable_h],
            thumb_h,
            max_scroll,
            reverse,
        },
        cursor: PixelCursorKind::Click,
        tooltip: None,
        hover_sound: false,
        enabled: true,
    });
}
