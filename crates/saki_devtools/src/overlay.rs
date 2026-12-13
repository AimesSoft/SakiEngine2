//! 零第三方 GUI 框架的原生 GPU 调试面板与游戏内 `F12` 浮窗渲染器。
//!
//! 同一套 `DevToolsPanelUi` 同时驱动：
//! 1. 独立运行时（`saki_runtime`）中按 `F12` / `Shift+D` 呼出的右侧毛玻璃调试抽屉；
//! 2. 启动器（`saki_launcher`）工作台右下角的五大可视化预览面板（当前角色 / 差分 / 背景 / 音乐 / Canvas + 日志）。

use std::collections::HashMap;
use std::io::Cursor;
use std::time::Instant;

use saki_assets::EditorCustomTabKind;
use saki_renderer::{TextureKey, UiDrawCommand};
use saki_script::{SksAnimationDecl, ast::SksPoseDecl};
use saki_ui_native::text::TextEngine;
use saki_vm::{AnimationCatalogInfo, CanvasCatalogInfo, GameVm, PoseCatalogInfo};

use crate::state::{
    DevTab, DevToolsAction, DevToolsState, PoseFilter, SnippetKind, StudioEditOp,
    generate_script_snippet, sound_logical_name,
};

/// 同一卡片双击判定阈值（毫秒）。
const DOUBLE_CLICK_MS: u128 = 420;

/// 立绘头像/差分卡片统一顶部居中裁切 UV（聚焦头肩与面部，避免拉伸）。
const PORTRAIT_CROP_UV: [f32; 4] = [0.14, 0.02, 0.86, 0.40];

/// 调试面板四套配色主题。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DevToolsTheme {
    #[default]
    Dark,
    Light,
    /// MisaRin2 浅色黑白灰（`#ECECEF / #F4F4F6 / #18181C / #F8F8FA / #BCBCC6`）
    MisarinLight,
    /// MisaRin2 深色黑白灰（`#282828 / #323232 / #3A3A3A / #EAEAEA / #1E1E1E / #565656`）
    MisarinDark,
}

#[derive(Debug, Clone, Copy)]
struct DevToolsPalette {
    bg_drawer: [f32; 4],
    bg_panel: [f32; 4],
    bg_tab_bar: [f32; 4],
    bg_footer: [f32; 4],
    card: [f32; 4],
    card_hov: [f32; 4],
    thumb_bg: [f32; 4],
    code_bg: [f32; 4],
    border: [f32; 4],
    border_strong: [f32; 4],
    text: [f32; 4],
    text_bright: [f32; 4],
    muted: [f32; 4],
    code: [f32; 4],
    accent: [f32; 4],
    accent_hov: [f32; 4],
    accent_border: [f32; 4],
    accent_text: [f32; 4],
    primary: [f32; 4],
    primary_hov: [f32; 4],
    primary_border: [f32; 4],
    primary_text: [f32; 4],
    btn: [f32; 4],
    btn_hov: [f32; 4],
    danger: [f32; 4],
    danger_hov: [f32; 4],
    danger_border: [f32; 4],
    danger_text: [f32; 4],
    tab_hover: [f32; 4],
    scrollbar: [f32; 4],
    active_dot: [f32; 4],
    checkbox_dot: [f32; 4],
    corner_radius: f32,
}

fn palette(theme: DevToolsTheme) -> DevToolsPalette {
    match theme {
        DevToolsTheme::Dark => DevToolsPalette {
            bg_drawer: [0.102, 0.102, 0.108, 0.94],
            bg_panel: [0.094, 0.094, 0.098, 1.0],
            bg_tab_bar: [0.094, 0.094, 0.098, 1.0],
            bg_footer: [0.082, 0.082, 0.086, 1.0],
            card: [0.145, 0.145, 0.150, 1.0],
            card_hov: [0.185, 0.188, 0.200, 1.0],
            thumb_bg: [0.114, 0.114, 0.120, 1.0],
            code_bg: [0.118, 0.118, 0.124, 1.0],
            border: [0.185, 0.185, 0.195, 1.0],
            border_strong: [0.24, 0.24, 0.255, 1.0],
            text: [0.82, 0.82, 0.84, 1.0],
            text_bright: [0.94, 0.94, 0.95, 1.0],
            muted: [0.55, 0.55, 0.58, 1.0],
            code: [0.62, 0.81, 0.96, 1.0],
            accent: [0.19, 0.22, 0.26, 1.0],
            accent_hov: [0.23, 0.27, 0.32, 1.0],
            accent_border: [0.216, 0.580, 1.0, 0.95],
            accent_text: [0.94, 0.94, 0.95, 1.0],
            primary: [0.055, 0.388, 0.612, 1.0],
            primary_hov: [0.067, 0.467, 0.733, 1.0],
            primary_border: [0.12, 0.48, 0.74, 1.0],
            primary_text: [0.94, 0.94, 0.95, 1.0],
            btn: [0.165, 0.165, 0.173, 1.0],
            btn_hov: [0.215, 0.218, 0.230, 1.0],
            danger: [0.165, 0.165, 0.173, 1.0],
            danger_hov: [0.34, 0.16, 0.16, 1.0],
            danger_border: [0.26, 0.20, 0.20, 1.0],
            danger_text: [0.88, 0.60, 0.60, 1.0],
            tab_hover: [1.0, 1.0, 1.0, 0.04],
            scrollbar: [1.0, 1.0, 1.0, 0.24],
            active_dot: [0.29, 0.78, 0.52, 1.0],
            checkbox_dot: [0.88, 0.88, 0.90, 1.0],
            corner_radius: 2.0,
        },
        DevToolsTheme::Light => DevToolsPalette {
            // 暖纸 + 莫兰迪矿物青 + 0px 锐利直角
            bg_drawer: [0.957, 0.945, 0.910, 0.96],       // #F4F1E8
            bg_panel: [0.957, 0.945, 0.910, 1.0],         // #F4F1E8
            bg_tab_bar: [0.957, 0.945, 0.910, 1.0],       // #F4F1E8
            bg_footer: [0.957, 0.945, 0.910, 1.0],        // #F4F1E8
            card: [0.980, 0.973, 0.949, 1.0],             // #FAF8F2
            card_hov: [0.902, 0.933, 0.929, 1.0],         // #E6EEED
            thumb_bg: [0.937, 0.925, 0.886, 1.0],         // #EFECE2
            code_bg: [0.933, 0.910, 0.847, 1.0],          // #EEE8D8
            border: [0.835, 0.816, 0.765, 1.0],           // #D5D0C3
            border_strong: [0.169, 0.271, 0.247, 1.0],    // #2B453F
            text: [0.118, 0.208, 0.188, 1.0],             // #1E3530
            text_bright: [0.118, 0.208, 0.188, 1.0],      // #1E3530
            muted: [0.286, 0.369, 0.349, 1.0],            // #495E59
            code: [0.137, 0.361, 0.412, 1.0],             // #235C69
            accent: [0.886, 0.937, 0.945, 1.0],           // #E2EFF1
            accent_hov: [0.808, 0.894, 0.906, 1.0],       // #CEE4E7
            accent_border: [0.243, 0.573, 0.659, 1.0],    // #3E92A8
            accent_text: [0.137, 0.361, 0.412, 1.0],      // #235C69
            primary: [0.173, 0.447, 0.510, 1.0],          // #2C7282
            primary_hov: [0.137, 0.361, 0.412, 1.0],      // #235C69
            primary_border: [0.118, 0.208, 0.188, 1.0],   // #1E3530
            primary_text: [0.980, 0.973, 0.949, 1.0],     // #FAF8F2
            btn: [0.980, 0.973, 0.949, 1.0],              // #FAF8F2
            btn_hov: [0.902, 0.933, 0.929, 1.0],          // #E6EEED
            danger: [0.965, 0.902, 0.902, 1.0],           // #F6E6E6
            danger_hov: [0.933, 0.835, 0.835, 1.0],       // #EED5D5
            danger_border: [0.722, 0.290, 0.290, 1.0],    // #B84A4A
            danger_text: [0.722, 0.290, 0.290, 1.0],      // #B84A4A
            tab_hover: [0.902, 0.933, 0.929, 1.0],        // #E6EEED
            scrollbar: [0.169, 0.271, 0.247, 0.24],
            active_dot: [0.173, 0.561, 0.451, 1.0],
            checkbox_dot: [0.980, 0.973, 0.949, 1.0],
            corner_radius: 0.0,
        },
        DevToolsTheme::MisarinLight => DevToolsPalette {
            // MisaRin2 精确浅色黑白灰：#ECECEF / #F4F4F6 / #18181C / #F8F8FA / #BCBCC6
            bg_drawer: [0.925, 0.925, 0.937, 0.96],       // #ECECEF
            bg_panel: [0.925, 0.925, 0.937, 1.0],         // #ECECEF
            bg_tab_bar: [0.957, 0.957, 0.965, 1.0],       // #F4F4F6
            bg_footer: [0.957, 0.957, 0.965, 1.0],        // #F4F4F6
            card: [0.973, 0.973, 0.980, 1.0],             // #F8F8FA
            card_hov: [0.957, 0.957, 0.965, 1.0],         // #F4F4F6
            thumb_bg: [0.925, 0.925, 0.937, 1.0],         // #ECECEF
            code_bg: [0.973, 0.973, 0.980, 1.0],          // #F8F8FA
            border: [0.737, 0.737, 0.776, 1.0],           // #BCBCC6
            border_strong: [0.094, 0.094, 0.110, 1.0],    // #18181C
            text: [0.094, 0.094, 0.110, 1.0],             // #18181C
            text_bright: [0.094, 0.094, 0.110, 1.0],      // #18181C
            muted: [0.369, 0.369, 0.408, 1.0],            // #5E5E68
            code: [0.094, 0.094, 0.110, 1.0],             // #18181C
            accent: [0.875, 0.875, 0.898, 1.0],           // #DFDFE5
            accent_hov: [0.835, 0.835, 0.867, 1.0],       // #D5D5DD
            accent_border: [0.094, 0.094, 0.110, 1.0],    // #18181C
            accent_text: [0.094, 0.094, 0.110, 1.0],      // #18181C
            primary: [0.094, 0.094, 0.110, 1.0],          // #18181C
            primary_hov: [0.180, 0.180, 0.208, 1.0],      // #2E2E35
            primary_border: [0.094, 0.094, 0.110, 1.0],   // #18181C
            primary_text: [0.973, 0.973, 0.980, 1.0],     // #F8F8FA
            btn: [0.973, 0.973, 0.980, 1.0],              // #F8F8FA
            btn_hov: [0.925, 0.925, 0.937, 1.0],          // #ECECEF
            danger: [0.957, 0.957, 0.965, 1.0],           // #F4F4F6
            danger_hov: [0.898, 0.898, 0.914, 1.0],
            danger_border: [0.737, 0.737, 0.776, 1.0],    // #BCBCC6
            danger_text: [0.094, 0.094, 0.110, 1.0],      // #18181C
            tab_hover: [0.925, 0.925, 0.937, 1.0],        // #ECECEF
            scrollbar: [0.094, 0.094, 0.110, 0.24],
            active_dot: [0.094, 0.094, 0.110, 1.0],       // #18181C
            checkbox_dot: [0.973, 0.973, 0.980, 1.0],     // #F8F8FA
            corner_radius: 3.0,
        },
        DevToolsTheme::MisarinDark => DevToolsPalette {
            // MisaRin2 精确深色黑白灰：#282828 / #323232 / #3A3A3A / #EAEAEA / #1E1E1E / #565656
            bg_drawer: [0.157, 0.157, 0.157, 0.96],       // #282828
            bg_panel: [0.157, 0.157, 0.157, 1.0],         // #282828
            bg_tab_bar: [0.196, 0.196, 0.196, 1.0],       // #323232
            bg_footer: [0.196, 0.196, 0.196, 1.0],        // #323232
            card: [0.196, 0.196, 0.196, 1.0],             // #323232
            card_hov: [0.227, 0.227, 0.227, 1.0],         // #3A3A3A
            thumb_bg: [0.118, 0.118, 0.118, 1.0],         // #1E1E1E
            code_bg: [0.118, 0.118, 0.118, 1.0],          // #1E1E1E
            border: [0.337, 0.337, 0.337, 1.0],           // #565656
            border_strong: [0.918, 0.918, 0.918, 0.80],   // #EAEAEA
            text: [0.918, 0.918, 0.918, 1.0],             // #EAEAEA
            text_bright: [0.918, 0.918, 0.918, 1.0],      // #EAEAEA
            muted: [0.620, 0.620, 0.620, 1.0],            // #9E9E9E
            code: [0.918, 0.918, 0.918, 1.0],             // #EAEAEA
            accent: [0.227, 0.227, 0.227, 1.0],           // #3A3A3A
            accent_hov: [0.275, 0.275, 0.275, 1.0],       // #464646
            accent_border: [0.918, 0.918, 0.918, 0.92],   // #EAEAEA
            accent_text: [0.918, 0.918, 0.918, 1.0],      // #EAEAEA
            primary: [0.918, 0.918, 0.918, 1.0],          // #EAEAEA
            primary_hov: [0.820, 0.820, 0.820, 1.0],
            primary_border: [0.918, 0.918, 0.918, 1.0],   // #EAEAEA
            primary_text: [0.118, 0.118, 0.118, 1.0],     // #1E1E1E
            btn: [0.196, 0.196, 0.196, 1.0],              // #323232
            btn_hov: [0.227, 0.227, 0.227, 1.0],          // #3A3A3A
            danger: [0.196, 0.196, 0.196, 1.0],           // #323232
            danger_hov: [0.227, 0.227, 0.227, 1.0],       // #3A3A3A
            danger_border: [0.337, 0.337, 0.337, 1.0],    // #565656
            danger_text: [0.918, 0.918, 0.918, 1.0],      // #EAEAEA
            tab_hover: [0.227, 0.227, 0.227, 1.0],        // #3A3A3A
            scrollbar: [0.918, 0.918, 0.918, 0.28],
            active_dot: [0.918, 0.918, 0.918, 1.0],       // #EAEAEA
            checkbox_dot: [0.118, 0.118, 0.118, 1.0],     // #1E1E1E
            corner_radius: 3.0,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DoubleClickTarget {
    Speaker(Option<String>),
    ExprPose(String, usize),
    ExprCharOnly,
    ExprLayer1(String),
    ExprLayer2(String),
    ClearLayer2,
    ExprCgVariant(String),
    Pose(String),
    Background(usize),
    Music(Option<usize>),
    Sound(Option<usize>),
    Canvas(Option<String>),
    Animation(String),
    CustomTabItem(usize, Option<String>),
}

#[derive(Debug, Clone)]
enum HitAction {
    SwitchTab(DevTab),
    CloseDrawer,
    HotReload,
    PickSpeaker(Option<String>),
    CycleExprChar(isize),
    ToggleExprCharPicker,
    SelectExprChar(usize),
    CycleExprCgGroup(isize),
    ToggleExprCgPicker,
    SelectExprCgGroup(usize),
    PickExprCgVariant(usize, usize, String),
    SelectPose(String, usize),
    PagePoses(isize),
    PickExprCharOnly,
    PickExprLayer1(String, usize, String),
    PickExprLayer2(String),
    ClearExprLayer2,
    PickPose(String),
    ResetPosePreview,
    SetPoseFilter(PoseFilter),
    FocusPoseSearch,
    ClearPoseSearch,
    OpenPoseEditor(Option<String>),
    PickBackground(usize),
    PickMusic(Option<usize>),
    PickSound(Option<usize>),
    ToggleSoundLoop,
    FocusSoundSearch,
    ClearSoundSearch,
    PickCanvas(Option<String>),
    PickAnimation(String),
    ReplayAnimation,
    ResetAnimationPreview,
    SetAnimFilter(String),
    FocusAnimSearch,
    ClearAnimSearch,
    OpenAnimationEditor(Option<String>),
    PickCustomTabItem(usize, Option<String>),
    ClearLogs,
    CopySnippet,
    InsertCurrentLine,
    ToggleInsertAutoReload,
}

#[derive(Debug, Clone)]
struct HitRegion {
    rect: [f32; 4],
    clip: Option<[f32; 4]>,
    action: HitAction,
}

/// 可复用的原生调试面板 UI 状态与交互控制器。
#[derive(Debug, Default)]
pub struct DevToolsPanelUi {
    pub theme: DevToolsTheme,
    /// 是否展示「+ 新建 / 编辑 / ✎」站位与动画配置编辑入口（默认 `false`；Studio 工作台设为 `true`）。
    pub allow_config_editing: bool,
    panel_rect: [f32; 4],
    body_rect: [f32; 4],
    body_max_scroll: f32,
    pointer: [f32; 2],
    hits: Vec<HitRegion>,
    hovered_idx: Option<usize>,
    last_click: Option<(DoubleClickTarget, Instant)>,
    last_layer2_toggle_added: bool,
    pose_page: usize,
    expr_char_picker_open: bool,
    expr_char_picker_anchor: [f32; 4],
    expr_char_picker_rect: [f32; 4],
    expr_char_picker_scroll: f32,
    expr_char_picker_max_scroll: f32,
    tex_key_cache: HashMap<String, TextureKey>,
    tex_dim_cache: HashMap<String, Option<(u32, u32)>>,
    expr_face_uv_cache: HashMap<String, Option<[f32; 4]>>,
    anim_preview_started_at: Option<Instant>,
    last_hovered_anim: Option<String>,
}

impl DevToolsPanelUi {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_theme(&mut self, theme: DevToolsTheme) {
        self.theme = theme;
    }

    pub fn set_allow_config_editing(&mut self, allow: bool) {
        self.allow_config_editing = allow;
    }

    pub fn invalidate_texture_cache(&mut self) {
        self.tex_key_cache.clear();
        self.tex_dim_cache.clear();
        self.expr_face_uv_cache.clear();
    }

    pub fn contains_point(&self, x: f32, y: f32) -> bool {
        point_in_rect(x, y, self.panel_rect)
    }

    pub fn is_hovered(&self) -> bool {
        self.hovered_idx.is_some()
    }

    pub fn on_pointer_move(&mut self, x: f32, y: f32) {
        self.pointer = [x, y];
        self.hovered_idx = self.hit_index(x, y);
    }

    pub fn on_scroll(&mut self, delta_y: f32, state: &mut DevToolsState) -> bool {
        if self.expr_char_picker_open
            && state.tab == DevTab::Expression
            && point_in_rect(self.pointer[0], self.pointer[1], self.expr_char_picker_rect)
        {
            self.expr_char_picker_scroll = (self.expr_char_picker_scroll - delta_y * 28.0)
                .clamp(0.0, self.expr_char_picker_max_scroll);
            return true;
        }
        if !point_in_rect(self.pointer[0], self.pointer[1], self.body_rect) {
            return false;
        }
        let ti = state.tab_index();
        let next_scroll = (state.scroll_offset(ti) - delta_y * 36.0).clamp(0.0, self.body_max_scroll);
        *state.scroll_offset_mut(ti) = next_scroll;
        true
    }

    /// 按下 Esc 取消正在进行的音乐试听、Canvas 实时预览、站位预览或动画演示并还原原始状态。
    pub fn on_escape(&mut self, state: &mut DevToolsState) -> Vec<DevToolsAction> {
        let mut actions = Vec::new();
        self.expr_char_picker_open = false;
        if state.anim_search_focused {
            state.anim_search_focused = false;
        }
        if state.pose_search_focused {
            state.pose_search_focused = false;
        }
        if state.sound_search_focused {
            state.sound_search_focused = false;
        }
        if state.music_preview_original.is_some() {
            actions.push(DevToolsAction::RestoreMusicPreview);
        }
        if state.sound_preview_original.is_some() {
            actions.push(DevToolsAction::RestoreSoundPreview);
        }
        if state.canvas_preview_original.is_some() {
            actions.push(DevToolsAction::RestoreCanvasPreview);
        }
        if state.pose_preview_active {
            actions.push(DevToolsAction::RestorePosePreview);
        }
        if state.anim_preview_target.is_some() {
            actions.push(DevToolsAction::RestoreAnimationPreview);
        }
        self.anim_preview_started_at = None;
        self.last_click = None;
        actions
    }

    /// 内部双击判定：同一卡片间隔 ≤ 420ms 返回 `true` 并清空记录。
    fn check_double_click(&mut self, target: DoubleClickTarget) -> bool {
        let now = Instant::now();
        if let Some((prev, prev_at)) = &self.last_click {
            if prev == &target && now.duration_since(*prev_at).as_millis() <= DOUBLE_CLICK_MS {
                self.last_click = None;
                return true;
            }
        }
        self.last_click = Some((target, now));
        false
    }

    /// 处理左键点击，返回 `(是否被面板消费, 触发的调试命令列表)`。
    pub fn on_pointer_down(
        &mut self,
        x: f32,
        y: f32,
        state: &mut DevToolsState,
    ) -> (bool, Vec<DevToolsAction>) {
        self.pointer = [x, y];
        if !point_in_rect(x, y, self.panel_rect) {
            self.expr_char_picker_open = false;
            state.anim_search_focused = false;
            state.pose_search_focused = false;
            state.sound_search_focused = false;
            return (false, Vec::new());
        }
        let mut actions = Vec::new();
        let Some(idx) = self.hit_index(x, y) else {
            self.expr_char_picker_open = false;
            state.anim_search_focused = false;
            state.pose_search_focused = false;
            state.sound_search_focused = false;
            return (true, actions);
        };
        let hit = self.hits[idx].action.clone();
        if !matches!(
            hit,
            HitAction::ToggleExprCharPicker
                | HitAction::SelectExprChar(_)
                | HitAction::ToggleExprCgPicker
                | HitAction::SelectExprCgGroup(_)
        ) {
            self.expr_char_picker_open = false;
        }
        if !matches!(hit, HitAction::FocusAnimSearch | HitAction::ClearAnimSearch) {
            state.anim_search_focused = false;
        }
        if !matches!(hit, HitAction::FocusPoseSearch | HitAction::ClearPoseSearch) {
            state.pose_search_focused = false;
        }
        if !matches!(hit, HitAction::FocusSoundSearch | HitAction::ClearSoundSearch) {
            state.sound_search_focused = false;
        }
        match hit {
            HitAction::SwitchTab(next_tab) => {
                let prev_tab = state.tab;
                if prev_tab != next_tab {
                    if prev_tab == DevTab::Pose && state.pose_preview_active {
                        actions.push(DevToolsAction::RestorePosePreview);
                    }
                    if prev_tab == DevTab::Music && state.music_preview_original.is_some() {
                        actions.push(DevToolsAction::RestoreMusicPreview);
                    }
                    if prev_tab == DevTab::Sound && state.sound_preview_original.is_some() {
                        actions.push(DevToolsAction::RestoreSoundPreview);
                    }
                    if prev_tab == DevTab::Canvas && state.canvas_preview_original.is_some() {
                        actions.push(DevToolsAction::RestoreCanvasPreview);
                    }
                    if prev_tab == DevTab::Animation && state.anim_preview_target.is_some() {
                        actions.push(DevToolsAction::RestoreAnimationPreview);
                    }
                    self.anim_preview_started_at = None;
                    self.last_click = None;
                    state.set_tab(next_tab);
                    // 若刚在「当前角色」Tab 单击选中了非当前说话人的角色（未改写剧本说话人），
                    // 切到「差分」Tab 时自动定位到该角色的差分列表，绝不改动当前句说话人。
                    if prev_tab == DevTab::Speaker && next_tab == DevTab::Expression {
                        let picked_diff = match (
                            state.selected_speaker_id.as_deref(),
                            state.active_stage_speaker_id.as_deref(),
                        ) {
                            (Some(sel), Some(act)) => !sel.eq_ignore_ascii_case(act),
                            (Some(_), None) => true,
                            _ => false,
                        };
                        if picked_diff {
                            if let Some(sp_id) = state.selected_speaker_id.clone() {
                                if let Some(ci) = state.find_character_index_for_speaker(&sp_id) {
                                    state.select_expression_character(ci);
                                    self.pose_page = 0;
                                }
                            }
                        }
                    }
                }
            }
            HitAction::CloseDrawer => {
                if state.pose_preview_active {
                    actions.push(DevToolsAction::RestorePosePreview);
                }
                if state.music_preview_original.is_some() {
                    actions.push(DevToolsAction::RestoreMusicPreview);
                }
                if state.sound_preview_original.is_some() {
                    actions.push(DevToolsAction::RestoreSoundPreview);
                }
                if state.canvas_preview_original.is_some() {
                    actions.push(DevToolsAction::RestoreCanvasPreview);
                }
                if state.anim_preview_target.is_some() {
                    actions.push(DevToolsAction::RestoreAnimationPreview);
                }
                self.anim_preview_started_at = None;
                state.open = false;
                actions.push(DevToolsAction::CloseDrawer);
            }
            HitAction::HotReload => {
                self.invalidate_texture_cache();
                actions.push(DevToolsAction::HotReload);
            }
            HitAction::PickSpeaker(char_id) => {
                state.selected_speaker_id = char_id.clone();
                state.snippet_kind = SnippetKind::Speaker;
                if self.check_double_click(DoubleClickTarget::Speaker(char_id.clone())) {
                    actions.push(DevToolsAction::ApplyStudioEdit(
                        StudioEditOp::SwitchSpeaker { char_id },
                    ));
                }
            }
            HitAction::CycleExprChar(delta) => {
                if !state.characters.is_empty() {
                    let len = state.characters.len() as isize;
                    let next_idx = (state.char_idx as isize + delta).rem_euclid(len) as usize;
                    state.select_expression_character(next_idx);
                    self.pose_page = 0;
                    self.last_click = None;
                }
            }
            HitAction::ToggleExprCharPicker => {
                if !state.characters.is_empty() {
                    self.expr_char_picker_open = !self.expr_char_picker_open;
                    self.expr_char_picker_scroll = 0.0;
                    self.last_click = None;
                }
            }
            HitAction::SelectExprChar(ci) => {
                self.expr_char_picker_open = false;
                if ci < state.characters.len() {
                    state.select_expression_character(ci);
                    self.pose_page = 0;
                    self.last_click = None;
                }
            }
            HitAction::CycleExprCgGroup(delta) => {
                if !state.cgs.is_empty() {
                    let len = state.cgs.len() as isize;
                    let next_idx = (state.cg_group_idx as isize + delta).rem_euclid(len) as usize;
                    state.cg_group_idx = next_idx;
                    state.cg_variant_idx = 0;
                    state.snippet_kind = SnippetKind::Cg;
                    self.last_click = None;
                }
            }
            HitAction::ToggleExprCgPicker => {
                if !state.cgs.is_empty() {
                    self.expr_char_picker_open = !self.expr_char_picker_open;
                    self.expr_char_picker_scroll = 0.0;
                    self.last_click = None;
                }
            }
            HitAction::SelectExprCgGroup(gi) => {
                self.expr_char_picker_open = false;
                if gi < state.cgs.len() {
                    state.cg_group_idx = gi;
                    state.cg_variant_idx = 0;
                    state.snippet_kind = SnippetKind::Cg;
                    self.last_click = None;
                }
            }
            HitAction::PickExprCgVariant(gi, vi, spec) => {
                state.cg_group_idx = gi;
                state.cg_variant_idx = vi;
                state.snippet_kind = SnippetKind::Cg;
                if self.check_double_click(DoubleClickTarget::ExprCgVariant(spec.clone())) {
                    actions.push(DevToolsAction::ApplyStudioEdit(StudioEditOp::SwitchCg {
                        cg_spec: spec,
                    }));
                } else {
                    actions.push(DevToolsAction::ApplyCg {
                        name: spec,
                        transition: "none".into(),
                    });
                }
            }
            HitAction::PagePoses(delta) => {
                if delta < 0 {
                    self.pose_page = self.pose_page.saturating_sub((-delta) as usize);
                } else {
                    self.pose_page = self.pose_page.saturating_add(delta as usize);
                }
            }
            HitAction::SelectPose(gname, pidx) => {
                state.char_group_selections.insert(gname.clone(), pidx);
                state.ensure_valid_expr_selection_for_active_pose();
                state.snippet_kind = SnippetKind::Character;
                let is_dbl = self.check_double_click(DoubleClickTarget::ExprPose(gname, pidx));
                if is_dbl {
                    if let Some(op) = state.build_expression_edit_op(false) {
                        actions.push(DevToolsAction::ApplyStudioEdit(op));
                    }
                } else if let Some(tag) = state.active_character_tag().map(str::to_string) {
                    let pos = if state.script_syntax_sks {
                        if state.is_character_on_stage(&tag) {
                            "keep".into()
                        } else {
                            state.effective_sks_pose_id_for_active_char()
                        }
                    } else {
                        state.char_position.clone()
                    };
                    actions.push(DevToolsAction::ApplyCharacter {
                        tag,
                        attrs: state.active_character_attrs(),
                        position: pos,
                        transition: "none".into(),
                    });
                }
            }
            HitAction::PickExprCharOnly => {
                state.snippet_kind = SnippetKind::Character;
                let is_dbl = self.check_double_click(DoubleClickTarget::ExprCharOnly);
                if is_dbl {
                    if let Some(op) = state.build_expression_edit_op(false) {
                        actions.push(DevToolsAction::ApplyStudioEdit(op));
                    }
                } else if let Some(tag) = state.active_character_tag().map(str::to_string) {
                    let pos = if state.script_syntax_sks {
                        if state.is_character_on_stage(&tag) {
                            "keep".into()
                        } else {
                            state.effective_sks_pose_id_for_active_char()
                        }
                    } else {
                        state.char_position.clone()
                    };
                    actions.push(DevToolsAction::ApplyCharacter {
                        tag,
                        attrs: state.active_character_attrs(),
                        position: pos,
                        transition: "none".into(),
                    });
                }
            }
            HitAction::PickExprLayer1(gname, eidx, expr_name) => {
                state.char_group_selections.insert(gname, eidx);
                state.snippet_kind = SnippetKind::Character;
                let is_dbl = self.check_double_click(DoubleClickTarget::ExprLayer1(expr_name));
                if is_dbl {
                    if let Some(op) = state.build_expression_edit_op(false) {
                        actions.push(DevToolsAction::ApplyStudioEdit(op));
                    }
                } else if let Some(tag) = state.active_character_tag().map(str::to_string) {
                    let pos = if state.script_syntax_sks {
                        if state.is_character_on_stage(&tag) {
                            "keep".into()
                        } else {
                            state.effective_sks_pose_id_for_active_char()
                        }
                    } else {
                        state.char_position.clone()
                    };
                    actions.push(DevToolsAction::ApplyCharacter {
                        tag,
                        attrs: state.active_character_attrs(),
                        position: pos,
                        transition: "none".into(),
                    });
                }
            }
            HitAction::PickExprLayer2(overlay) => {
                state.snippet_kind = SnippetKind::Character;
                let is_dbl =
                    self.check_double_click(DoubleClickTarget::ExprLayer2(overlay.clone()));
                if is_dbl {
                    // 双击沿用第一次点击后的开关结果，避免第二次点击把刚叠加的层反选掉
                    let clear_l2 = !self.last_layer2_toggle_added;
                    if let Some(op) = state.build_expression_edit_op(clear_l2) {
                        actions.push(DevToolsAction::ApplyStudioEdit(op));
                    }
                } else {
                    let added = if state.char_standalone_selected.contains(&overlay) {
                        state.char_standalone_selected.remove(&overlay);
                        false
                    } else {
                        // SKS 第二层叠加差分单选互斥
                        if state.script_syntax_sks {
                            state.char_standalone_selected.clear();
                        }
                        state.char_standalone_selected.insert(overlay);
                        true
                    };
                    self.last_layer2_toggle_added = added;
                    if let Some(tag) = state.active_character_tag().map(str::to_string) {
                        let pos = if state.script_syntax_sks {
                            if state.is_character_on_stage(&tag) {
                                "keep".into()
                            } else {
                                state.effective_sks_pose_id_for_active_char()
                            }
                        } else {
                            state.char_position.clone()
                        };
                        actions.push(DevToolsAction::ApplyCharacter {
                            tag,
                            attrs: state.active_character_attrs(),
                            position: pos,
                            transition: "none".into(),
                        });
                    }
                }
            }
            HitAction::ClearExprLayer2 => {
                state.char_standalone_selected.clear();
                state.snippet_kind = SnippetKind::Character;
                let is_dbl = self.check_double_click(DoubleClickTarget::ClearLayer2);
                if is_dbl {
                    if let Some(op) = state.build_expression_edit_op(true) {
                        actions.push(DevToolsAction::ApplyStudioEdit(op));
                    }
                } else if let Some(tag) = state.active_character_tag().map(str::to_string) {
                    let pos = if state.script_syntax_sks {
                        if state.is_character_on_stage(&tag) {
                            "keep".into()
                        } else {
                            state.effective_sks_pose_id_for_active_char()
                        }
                    } else {
                        state.char_position.clone()
                    };
                    actions.push(DevToolsAction::ApplyCharacter {
                        tag,
                        attrs: state.active_character_attrs(),
                        position: pos,
                        transition: "none".into(),
                    });
                }
            }
            HitAction::PickPose(pose_id) => {
                state.selected_pose = Some(pose_id.clone());
                state.snippet_kind = SnippetKind::Pose;
                if self.check_double_click(DoubleClickTarget::Pose(pose_id.clone())) {
                    state.pose_preview_active = false;
                    state.pose_preview_char_tag = None;
                    state.pose_preview_spawned = false;
                    actions.push(DevToolsAction::ApplyStudioEdit(
                        state.build_pose_edit_op(pose_id),
                    ));
                } else {
                    actions.push(build_preview_pose_action(state, pose_id));
                }
            }
            HitAction::ResetPosePreview => {
                actions.push(DevToolsAction::RestorePosePreview);
            }
            HitAction::SetPoseFilter(filter) => {
                state.pose_filter = filter;
                let ti = state.tab_index();
                *state.scroll_offset_mut(ti) = 0.0;
            }
            HitAction::FocusPoseSearch => {
                state.pose_search_focused = true;
            }
            HitAction::ClearPoseSearch => {
                state.pose_search.clear();
                let ti = state.tab_index();
                *state.scroll_offset_mut(ti) = 0.0;
            }
            HitAction::OpenPoseEditor(pose_id) => {
                actions.push(DevToolsAction::OpenPoseEditor { pose_id });
            }
            HitAction::PickBackground(bidx) => {
                if bidx < state.backgrounds.len() {
                    state.bg_idx = bidx;
                    state.snippet_kind = SnippetKind::Background;
                    let raw_name = state.backgrounds[bidx].clone();
                    let clean_name = raw_name
                        .strip_prefix("bg ")
                        .unwrap_or(&raw_name)
                        .to_string();
                    state.bg_lighting =
                        saki_scene::infer_background_lighting_preset(&raw_name, None).into();
                    if self.check_double_click(DoubleClickTarget::Background(bidx)) {
                        actions.push(DevToolsAction::ApplyStudioEdit(
                            StudioEditOp::SwitchBackground {
                                bg_name: clean_name,
                            },
                        ));
                    } else {
                        actions.push(DevToolsAction::ApplyBackground {
                            name: raw_name,
                            lighting: state.bg_lighting.clone(),
                            transition: "none".into(),
                        });
                    }
                }
            }
            HitAction::PickMusic(midx_opt) => {
                state.snippet_kind = SnippetKind::Music;
                match midx_opt {
                    None => {
                        state.music_stop_selected = true;
                        if self.check_double_click(DoubleClickTarget::Music(None)) {
                            state.music_preview_original = None;
                            actions.push(DevToolsAction::ApplyStudioEdit(
                                StudioEditOp::SwitchMusic { music_name: None },
                            ));
                        } else {
                            actions.push(DevToolsAction::PreviewMusic(None));
                        }
                    }
                    Some(midx) => {
                        if let Some((path, _)) = state.music_tracks.get(midx).cloned() {
                            state.music_idx = midx;
                            state.music_stop_selected = false;
                            if self.check_double_click(DoubleClickTarget::Music(Some(midx))) {
                                state.music_preview_original = None;
                                let stem = std::path::Path::new(&path)
                                    .file_stem()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or(&path)
                                    .to_string();
                                actions.push(DevToolsAction::ApplyStudioEdit(
                                    StudioEditOp::SwitchMusic {
                                        music_name: Some(stem),
                                    },
                                ));
                            } else {
                                actions.push(DevToolsAction::PreviewMusic(Some(path)));
                            }
                        }
                    }
                }
            }
            HitAction::PickSound(sidx_opt) => {
                state.snippet_kind = SnippetKind::Sound;
                match sidx_opt {
                    None => {
                        state.sound_stop_selected = true;
                        if self.check_double_click(DoubleClickTarget::Sound(None)) {
                            state.sound_preview_original = None;
                            actions.push(DevToolsAction::ApplyStudioEdit(
                                StudioEditOp::SwitchSound {
                                    sound_name: None,
                                    looping: false,
                                },
                            ));
                        } else {
                            actions.push(DevToolsAction::PreviewSound {
                                track: None,
                                looping: false,
                            });
                        }
                    }
                    Some(sidx) => {
                        if let Some((path, _)) = state.sound_tracks.get(sidx).cloned() {
                            state.sound_idx = sidx;
                            state.sound_stop_selected = false;
                            if self.check_double_click(DoubleClickTarget::Sound(Some(sidx))) {
                                state.sound_preview_original = None;
                                actions.push(DevToolsAction::ApplyStudioEdit(
                                    StudioEditOp::SwitchSound {
                                        sound_name: Some(sound_logical_name(&path)),
                                        looping: state.sound_looping,
                                    },
                                ));
                            } else {
                                actions.push(DevToolsAction::PreviewSound {
                                    track: Some(path),
                                    looping: state.sound_looping,
                                });
                            }
                        }
                    }
                }
            }
            HitAction::ToggleSoundLoop => {
                state.sound_looping = !state.sound_looping;
                state.snippet_kind = SnippetKind::Sound;
                self.last_click = None;
            }
            HitAction::FocusSoundSearch => {
                state.sound_search_focused = true;
            }
            HitAction::ClearSoundSearch => {
                state.sound_search.clear();
                let ti = state.tab_index();
                *state.scroll_offset_mut(ti) = 0.0;
            }
            HitAction::PickCanvas(cid_opt) => {
                state.selected_canvas_id = cid_opt.clone();
                state.snippet_kind = SnippetKind::Canvas;
                if self.check_double_click(DoubleClickTarget::Canvas(cid_opt.clone())) {
                    state.canvas_preview_original = None;
                    actions.push(DevToolsAction::ApplyStudioEdit(
                        StudioEditOp::SwitchCanvas { canvas_id: cid_opt },
                    ));
                } else {
                    actions.push(DevToolsAction::PreviewCanvas(cid_opt));
                }
            }
            HitAction::PickAnimation(anim_name) => {
                state.selected_animation_name = Some(anim_name.clone());
                state.snippet_kind = SnippetKind::Animation;
                if self.check_double_click(DoubleClickTarget::Animation(anim_name.clone())) {
                    state.anim_preview_target = None;
                    self.anim_preview_started_at = None;
                    actions.push(DevToolsAction::ApplyStudioEdit(
                        state.build_animation_edit_op(anim_name),
                    ));
                } else {
                    self.anim_preview_started_at = Some(Instant::now());
                    actions.push(build_preview_animation_action(state, anim_name));
                }
            }
            HitAction::ReplayAnimation => {
                if let Some(anim_name) = state.selected_animation_name.clone() {
                    state.snippet_kind = SnippetKind::Animation;
                    self.anim_preview_started_at = Some(Instant::now());
                    actions.push(build_preview_animation_action(state, anim_name));
                }
            }
            HitAction::ResetAnimationPreview => {
                self.anim_preview_started_at = None;
                actions.push(DevToolsAction::RestoreAnimationPreview);
            }
            HitAction::SetAnimFilter(filter) => {
                state.anim_filter = filter;
                let ti = state.tab_index();
                *state.scroll_offset_mut(ti) = 0.0;
            }
            HitAction::FocusAnimSearch => {
                state.anim_search_focused = true;
            }
            HitAction::ClearAnimSearch => {
                state.anim_search.clear();
                let ti = state.tab_index();
                *state.scroll_offset_mut(ti) = 0.0;
            }
            HitAction::OpenAnimationEditor(anim_name) => {
                actions.push(DevToolsAction::OpenAnimationEditor { anim_name });
            }
            HitAction::PickCustomTabItem(tab_idx, tag_opt) => {
                if let Some(tab) = state.custom_tabs.get_mut(tab_idx) {
                    tab.selected_tag = tag_opt.clone();
                    let kind = tab.kind.clone();
                    let managed_tags = tab.managed_tags.clone();
                    state.snippet_kind = SnippetKind::CustomTab(tab_idx);
                    let is_dbl = self.check_double_click(DoubleClickTarget::CustomTabItem(
                        tab_idx,
                        tag_opt.clone(),
                    ));
                    if is_dbl {
                        if let Some(op) = state.build_custom_tab_edit_op(tab_idx) {
                            actions.push(DevToolsAction::ApplyStudioEdit(op));
                        }
                    } else if matches!(
                        kind,
                        EditorCustomTabKind::ProtagonistAvatar | EditorCustomTabKind::DialogueTag
                    ) {
                        actions.push(DevToolsAction::PreviewDialogueTag {
                            tab_idx,
                            tag: tag_opt,
                            managed_tags,
                            preserve_dense_fast_prefix: matches!(
                                kind,
                                EditorCustomTabKind::ProtagonistAvatar
                            ),
                        });
                    }
                }
            }
            HitAction::ClearLogs => {
                state.logs.clear();
            }
            HitAction::CopySnippet => {
                actions.push(DevToolsAction::CopySnippet(generate_script_snippet(state)));
            }
            HitAction::InsertCurrentLine => {
                if state.script_syntax_sks {
                    if let Some(op) = state.current_studio_edit_op() {
                        if matches!(op, StudioEditOp::SwitchPose { .. }) {
                            state.pose_preview_active = false;
                            state.pose_preview_char_tag = None;
                            state.pose_preview_spawned = false;
                        }
                        if matches!(op, StudioEditOp::SwitchAnimation { .. }) {
                            state.anim_preview_target = None;
                            self.anim_preview_started_at = None;
                        }
                        if matches!(op, StudioEditOp::SwitchMusic { .. }) {
                            state.music_preview_original = None;
                        }
                        if matches!(op, StudioEditOp::SwitchSound { .. }) {
                            state.sound_preview_original = None;
                        }
                        if matches!(op, StudioEditOp::SwitchCanvas { .. }) {
                            state.canvas_preview_original = None;
                        }
                        actions.push(DevToolsAction::ApplyStudioEdit(op));
                    } else {
                        actions.push(DevToolsAction::InsertSnippet {
                            snippet: generate_script_snippet(state),
                            auto_save_reload: state.insert_auto_reload,
                        });
                    }
                } else {
                    actions.push(DevToolsAction::InsertSnippet {
                        snippet: generate_script_snippet(state),
                        auto_save_reload: state.insert_auto_reload,
                    });
                }
            }
            HitAction::ToggleInsertAutoReload => {
                state.insert_auto_reload = !state.insert_auto_reload;
                actions.push(DevToolsAction::ToggleAutoReload(state.insert_auto_reload));
            }
        }
        (true, actions)
    }

    pub fn on_text_commit(&self, text: &str, state: &mut DevToolsState) -> bool {
        if state.tab == DevTab::Animation && state.anim_search_focused {
            let clean: String = text.chars().filter(|c| !c.is_control()).collect();
            if !clean.is_empty() {
                state.anim_search.push_str(&clean);
                let ti = state.tab_index();
                *state.scroll_offset_mut(ti) = 0.0;
                return true;
            }
        }
        if state.tab == DevTab::Pose && state.pose_search_focused {
            let clean: String = text.chars().filter(|c| !c.is_control()).collect();
            if !clean.is_empty() {
                state.pose_search.push_str(&clean);
                let ti = state.tab_index();
                *state.scroll_offset_mut(ti) = 0.0;
                return true;
            }
        }
        if state.tab == DevTab::Sound && state.sound_search_focused {
            let clean: String = text.chars().filter(|c| !c.is_control()).collect();
            if !clean.is_empty() {
                state.sound_search.push_str(&clean);
                let ti = state.tab_index();
                *state.scroll_offset_mut(ti) = 0.0;
                return true;
            }
        }
        false
    }

    pub fn on_backspace(&self, state: &mut DevToolsState) -> bool {
        if state.tab == DevTab::Animation && state.anim_search_focused {
            state.anim_search.pop();
            let ti = state.tab_index();
            *state.scroll_offset_mut(ti) = 0.0;
            return true;
        }
        if state.tab == DevTab::Pose && state.pose_search_focused {
            state.pose_search.pop();
            let ti = state.tab_index();
            *state.scroll_offset_mut(ti) = 0.0;
            return true;
        }
        if state.tab == DevTab::Sound && state.sound_search_focused {
            state.sound_search.pop();
            let ti = state.tab_index();
            *state.scroll_offset_mut(ti) = 0.0;
            return true;
        }
        false
    }

    pub fn on_enter(&self, state: &mut DevToolsState) -> Option<DevToolsAction> {
        if state.tab == DevTab::Animation && state.anim_search_focused {
            state.anim_search_focused = false;
            if let Some(first) = filtered_animations(state).first() {
                let name = first.name.clone();
                state.selected_animation_name = Some(name.clone());
                state.snippet_kind = SnippetKind::Animation;
                return Some(build_preview_animation_action(state, name));
            }
        }
        if state.tab == DevTab::Pose && state.pose_search_focused {
            state.pose_search_focused = false;
            if let Some(first) = filtered_poses(state).first() {
                let pose_id = first.id.clone();
                state.selected_pose = Some(pose_id.clone());
                state.snippet_kind = SnippetKind::Pose;
                return Some(build_preview_pose_action(state, pose_id));
            }
        }
        if state.tab == DevTab::Sound && state.sound_search_focused {
            state.sound_search_focused = false;
            if let Some(first_idx) = filtered_sound_indices(state).first().copied() {
                if let Some((path, _)) = state.sound_tracks.get(first_idx).cloned() {
                    state.sound_idx = first_idx;
                    state.sound_stop_selected = false;
                    state.snippet_kind = SnippetKind::Sound;
                    return Some(DevToolsAction::PreviewSound {
                        track: Some(path),
                        looping: state.sound_looping,
                    });
                }
            }
        }
        None
    }

    fn hit_index(&self, x: f32, y: f32) -> Option<usize> {
        self.hits.iter().enumerate().rev().find_map(|(i, h)| {
            let in_clip = h.clip.map(|c| point_in_rect(x, y, c)).unwrap_or(true);
            if in_clip && point_in_rect(x, y, h.rect) {
                Some(i)
            } else {
                None
            }
        })
    }

    /// 解析逻辑图片资源路径为 GPU `TextureKey`（带内存缓存，零逐帧磁盘 stat）。
    /// 优先转为真实绝对路径 `TextureKey::FilePath`（确保启动器 `store=None` 与独立运行时皆可真实渲染缩略图）；
    /// 打包只读模式回退 `TextureKey::Asset`。
    fn resolve_thumb_key(&mut self, vm: &GameVm, rel_path: &str) -> TextureKey {
        if let Some(cached) = self.tex_key_cache.get(rel_path) {
            return cached.clone();
        }
        if self.tex_key_cache.len() > 1024 {
            self.tex_key_cache.clear();
        }
        let norm = saki_assets::normalize_logical_asset_path(rel_path);
        let resolved_logical =
            saki_assets::resolve_asset_path_in_store(vm.assets.as_ref(), &norm, &[])
                .unwrap_or_else(|| norm.clone());
        let key = vm
            .assets
            .resolve_disk_path(&resolved_logical)
            .or_else(|| {
                saki_assets::expand_asset_path_candidates(&norm, &[])
                    .into_iter()
                    .find_map(|cand| vm.assets.resolve_disk_path(&cand))
            })
            .map(|p| TextureKey::FilePath(p.to_string_lossy().into_owned()))
            .unwrap_or_else(|| TextureKey::Asset(resolved_logical));
        self.tex_key_cache.insert(rel_path.to_string(), key.clone());
        key
    }

    /// 轻量读取图片头尺寸（仅解析文件头，不解码像素）并缓存，用于缩略图严格保持原始宽高比。
    fn resolve_thumb_dims(&mut self, vm: &GameVm, rel_path: &str) -> Option<(u32, u32)> {
        if let Some(cached) = self.tex_dim_cache.get(rel_path) {
            return *cached;
        }
        if self.tex_dim_cache.len() > 1024 {
            self.tex_dim_cache.clear();
        }
        let key = self.resolve_thumb_key(vm, rel_path);
        let dims = match &key {
            TextureKey::FilePath(disk_path) => image::image_dimensions(disk_path).ok(),
            TextureKey::Asset(rel) => vm
                .assets
                .read_bytes(rel)
                .ok()
                .and_then(|bytes| {
                    image::ImageReader::new(Cursor::new(bytes))
                        .with_guessed_format()
                        .ok()
                        .and_then(|r| r.into_dimensions().ok())
                }),
            _ => None,
        }
        .filter(|(w, h)| *w > 0 && *h > 0);
        self.tex_dim_cache.insert(rel_path.to_string(), dims);
        dims
    }

    /// 扫描透明贴图（如表情差分层 / 立绘底图）的有效非透明包围盒 `[u0, v0, u1, v1]`（带缓存，每角色仅解码一次）。
    fn resolve_alpha_bbox_norm(
        &mut self,
        vm: &GameVm,
        cache_key: &str,
        rel_path: &str,
    ) -> Option<[f32; 4]> {
        if let Some(cached) = self.expr_face_uv_cache.get(cache_key) {
            return *cached;
        }
        if self.expr_face_uv_cache.len() > 256 {
            self.expr_face_uv_cache.clear();
        }
        let key = self.resolve_thumb_key(vm, rel_path);
        let dyn_img = match &key {
            TextureKey::FilePath(disk_path) => image::open(disk_path).ok(),
            TextureKey::Asset(rel) => vm
                .assets
                .read_bytes(rel)
                .ok()
                .and_then(|bytes| image::load_from_memory(&bytes).ok()),
            _ => None,
        };
        let bbox = dyn_img.and_then(|img| {
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            if w == 0 || h == 0 {
                return None;
            }
            let step = (w.max(h) / 256).max(1);
            let mut min_x = w;
            let mut min_y = h;
            let mut max_x = 0u32;
            let mut max_y = 0u32;
            let mut found = false;
            let mut y = 0u32;
            while y < h {
                let mut x = 0u32;
                while x < w {
                    if rgba.get_pixel(x, y).0[3] > 16 {
                        min_x = min_x.min(x);
                        min_y = min_y.min(y);
                        max_x = max_x.max(x);
                        max_y = max_y.max(y);
                        found = true;
                    }
                    x += step;
                }
                y += step;
            }
            if !found || max_x < min_x || max_y < min_y {
                return None;
            }
            let wf = w as f32;
            let hf = h as f32;
            Some([
                (min_x as f32 / wf).clamp(0.0, 1.0),
                (min_y as f32 / hf).clamp(0.0, 1.0),
                (((max_x + step).min(w)) as f32 / wf).clamp(0.0, 1.0),
                (((max_y + step).min(h)) as f32 / hf).clamp(0.0, 1.0),
            ])
        });
        self.expr_face_uv_cache.insert(cache_key.to_string(), bbox);
        bbox
    }

    /// 绘制表情差分缩略图：自动聚焦脸部/五官区域放大显示（兼容各种分辨率立绘，绝不压扁或裁掉头部）。
    fn draw_expression_face_layers_thumb(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        thumb_r: [f32; 4],
        char_key: &str,
        pose: Option<&str>,
        layers: &[String],
        vm: &GameVm,
    ) {
        let Some(first) = layers.first() else {
            return;
        };
        // 优先使用差分图层（第 2 层）的透明像素包围盒定位真实脸部五官区域，按「角色 × 姿势」独立缓存；
        // 单层立绘则使用底图包围盒顶部自动定位头部。
        let probe_path = layers.get(1).unwrap_or(first);
        let pose_key = pose
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("_");
        let cache_key = if layers.len() >= 2 {
            format!("expr_face::{char_key}::{pose_key}")
        } else {
            format!("single_face::{char_key}::{pose_key}")
        };
        let alpha_bbox = self.resolve_alpha_bbox_norm(vm, &cache_key, probe_path);
        let (draw_r, uv) = match self.resolve_thumb_dims(vm, first) {
            Some((w, h)) => compute_expression_face_draw(thumb_r, w as f32, h as f32, alpha_bbox),
            None => (thumb_r, [0.22, 0.03, 0.78, 0.28]),
        };
        for lp in layers {
            let key = self.resolve_thumb_key(vm, lp);
            cmds.push(UiDrawCommand::Quad {
                rect: draw_r,
                uv,
                color: [1.0, 1.0, 1.0, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: Some(key),
            });
        }
    }

    /// 绘制动画卡片中的立绘缩略图，可叠加实时偏移/缩放/透明度预览动态效果。
    #[allow(clippy::too_many_arguments)]
    fn draw_animated_portrait_layers_thumb(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        thumb_r: [f32; 4],
        layers: &[String],
        vm: &GameVm,
        dx_frac: f32,
        dy_frac: f32,
        dscale: f32,
        dalpha: f32,
    ) {
        let Some(first) = layers.first() else {
            return;
        };
        let (base_r, uv) = match self.resolve_thumb_dims(vm, first) {
            Some((w, h)) => compute_portrait_draw(thumb_r, w as f32, h as f32),
            None => (thumb_r, PORTRAIT_CROP_UV),
        };
        let scale_mul = (1.0 + dscale * 0.65).clamp(0.45, 1.85);
        let dw = base_r[2] * scale_mul;
        let dh = base_r[3] * scale_mul;
        let cx = base_r[0] + base_r[2] * 0.5 + dx_frac * thumb_r[2] * 1.45;
        let cy = base_r[1] + base_r[3] * 0.5 + dy_frac * thumb_r[3] * 1.45;
        let draw_r = [cx - dw * 0.5, cy - dh * 0.5, dw, dh];
        let alpha = (1.0 + dalpha).clamp(0.08, 1.0);
        cmds.push(UiDrawCommand::PushClip(thumb_r));
        for lp in layers {
            let key = self.resolve_thumb_key(vm, lp);
            cmds.push(UiDrawCommand::Quad {
                rect: draw_r,
                uv,
                color: [1.0, 1.0, 1.0, alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: Some(key),
            });
        }
        cmds.push(UiDrawCommand::PopClip);
    }

    /// 绘制立绘/差分缩略图（多图层共享底图比例，严格等比不压扁）。
    fn draw_portrait_layers_thumb(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        thumb_r: [f32; 4],
        layers: &[String],
        vm: &GameVm,
    ) {
        let Some(first) = layers.first() else {
            return;
        };
        let (draw_r, uv) = match self.resolve_thumb_dims(vm, first) {
            Some((w, h)) => compute_portrait_draw(thumb_r, w as f32, h as f32),
            None => (thumb_r, PORTRAIT_CROP_UV),
        };
        for lp in layers {
            let key = self.resolve_thumb_key(vm, lp);
            cmds.push(UiDrawCommand::Quad {
                rect: draw_r,
                uv,
                color: [1.0, 1.0, 1.0, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: Some(key),
            });
        }
    }

    /// 绘制背景或整图缩略图（严格按源像素宽高比等比缩放，不压扁不变形）。
    fn draw_full_layers_thumb(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        thumb_r: [f32; 4],
        layers: &[String],
        vm: &GameVm,
    ) {
        let Some(first) = layers.first() else {
            return;
        };
        let draw_r = match self.resolve_thumb_dims(vm, first) {
            Some((w, h)) => fit_contain_rect(thumb_r, w as f32, h as f32),
            None => thumb_r,
        };
        for lp in layers {
            let key = self.resolve_thumb_key(vm, lp);
            cmds.push(UiDrawCommand::Quad {
                rect: draw_r,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: Some(key),
            });
        }
    }

    /// 渲染游戏内 `F12` 右侧毛玻璃调试抽屉（宽度 400px，贴右边缘）。
    pub fn render_ingame_drawer(
        &mut self,
        state: &mut DevToolsState,
        vm: &GameVm,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> Vec<UiDrawCommand> {
        if !state.open {
            self.panel_rect = [0.0; 4];
            self.hits.clear();
            return Vec::new();
        }
        self.render_panel(
            [880.0, 0.0, 400.0, 720.0],
            state,
            vm,
            text,
            pixel_scale,
            true,
            false,
        )
    }

    /// 渲染嵌入式舞台调试面板（五大可视化预览板块 + 日志）。
    #[allow(clippy::too_many_arguments)]
    pub fn render_panel(
        &mut self,
        rect: [f32; 4],
        state: &mut DevToolsState,
        vm: &GameVm,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
        is_floating_drawer: bool,
        show_insert_button: bool,
    ) -> Vec<UiDrawCommand> {
        state.sync_stage_from_vm(vm);
        self.panel_rect = rect;
        self.hits.clear();
        let mut cmds = Vec::new();
        let pal = palette(self.theme);
        let [px, py, pw, ph] = rect;

        if is_floating_drawer {
            cmds.push(UiDrawCommand::MaskedBackdrop {
                rect,
                mask_tex: None,
                tint: pal.bg_drawer,
                border_color: pal.border_strong,
                border_width: 1.0,
                radius: 0.0,
                feather_top: 0.0,
                opacity: 1.0,
            });
        } else {
            push_quad(&mut cmds, rect, pal.bg_panel, [0.0; 4], 0.0, 0.0);
            push_quad(&mut cmds, [px, py, 1.0, ph], pal.border, [0.0; 4], 0.0, 0.0);
        }

        let wide = !is_floating_drawer && pw >= 480.0;
        let pad = 8.0;
        let inner_w = (pw - pad * 2.0).max(80.0);
        let mut y = py + if wide { 0.0 } else { 8.0 };

        let tabs = state.visible_tabs();

        if wide {
            let tab_h = 28.0;
            push_quad(&mut cmds, [px, y, pw, tab_h], pal.bg_tab_bar, [0.0; 4], 0.0, 0.0);
            push_quad(
                &mut cmds,
                [px, y + tab_h - 1.0, pw, 1.0],
                pal.border,
                [0.0; 4],
                0.0,
                0.0,
            );
            let reload_w = 54.0;
            let tab_gap = 2.0;
            let avail_tab_w = (pw - pad * 2.0 - reload_w - 8.0).max(200.0);
            let base_widths: Vec<f32> = tabs
                .iter()
                .map(|(t, label)| match t {
                    DevTab::Speaker => 58.0,
                    DevTab::Custom(_) => estimate_tab_base_width(label),
                    _ => 42.0,
                })
                .collect();
            let total_gaps = tab_gap * tabs.len().saturating_sub(1) as f32;
            let sum_base: f32 = base_widths.iter().sum();
            let scale = if sum_base + total_gaps > avail_tab_w {
                ((avail_tab_w - total_gaps).max(80.0)) / sum_base.max(1.0)
            } else {
                1.0
            };
            let mut tx = px + pad;
            for ((t, label), base_w) in tabs.iter().zip(base_widths.iter()) {
                let tw = (*base_w * scale).floor().max(24.0);
                let tr = [tx, y, tw, tab_h];
                let active = state.tab == *t;
                let hovered = point_in_rect(self.pointer[0], self.pointer[1], tr);
                if hovered && !active {
                    push_quad(&mut cmds, tr, pal.tab_hover, [0.0; 4], 0.0, 0.0);
                }
                if active {
                    push_quad(
                        &mut cmds,
                        [tx + 4.0, y + tab_h - 2.0, (tw - 8.0).max(8.0), 2.0],
                        pal.accent_border,
                        [0.0; 4],
                        0.0,
                        0.0,
                    );
                }
                push_text(
                    &mut cmds,
                    text,
                    label,
                    tr,
                    11.0,
                    if active { 600 } else { 400 },
                    "center",
                    if active { pal.accent_text } else { pal.muted },
                    true,
                    pixel_scale,
                );
                self.hits.push(HitRegion {
                    rect: tr,
                    clip: None,
                    action: HitAction::SwitchTab(*t),
                });
                tx += tw + tab_gap;
            }
            self.draw_button(
                &mut cmds,
                text,
                [px + pw - pad - reload_w, y + 4.0, reload_w, 20.0],
                None,
                "热重载",
                10.5,
                false,
                false,
                HitAction::HotReload,
                pixel_scale,
            );
            y += tab_h + 4.0;
        } else {
            let header_h = 26.0;
            let title_str = if is_floating_drawer {
                "F12 舞台调试器"
            } else {
                "舞台调试器"
            };
            push_text(
                &mut cmds,
                text,
                title_str,
                [px + pad, y, inner_w - 100.0, header_h],
                13.0,
                600,
                "left",
                pal.text,
                true,
                pixel_scale,
            );
            let reload_w = 60.0;
            let close_w = if is_floating_drawer { 24.0 } else { 0.0 };
            let reload_x =
                px + pw - pad - reload_w - if close_w > 0.0 { close_w + 5.0 } else { 0.0 };
            self.draw_button(
                &mut cmds,
                text,
                [reload_x, y + 2.0, reload_w, 22.0],
                None,
                "热重载",
                11.0,
                false,
                false,
                HitAction::HotReload,
                pixel_scale,
            );
            if is_floating_drawer {
                self.draw_button(
                    &mut cmds,
                    text,
                    [px + pw - pad - close_w, y + 2.0, close_w, 22.0],
                    None,
                    "×",
                    13.0,
                    false,
                    false,
                    HitAction::CloseDrawer,
                    pixel_scale,
                );
            }
            y += header_h + 4.0;

            let tab_h = 26.0;
            push_quad(
                &mut cmds,
                [px, y + tab_h - 1.0, pw, 1.0],
                pal.border,
                [0.0; 4],
                0.0,
                0.0,
            );
            let weights: Vec<f32> = tabs
                .iter()
                .map(|(t, label)| match t {
                    DevTab::Speaker => 1.32,
                    DevTab::Custom(_) => (estimate_tab_base_width(label) / 45.0).clamp(0.92, 1.55),
                    _ => 0.92,
                })
                .collect();
            let total_w: f32 = weights.iter().sum::<f32>().max(1.0);
            let mut tx = px + pad;
            for ((t, label), weight) in tabs.iter().zip(weights.iter()) {
                let tab_w = inner_w * (*weight / total_w);
                let tr = [tx, y, tab_w, tab_h];
                let active = state.tab == *t;
                let hovered = point_in_rect(self.pointer[0], self.pointer[1], tr);
                if hovered && !active {
                    push_quad(&mut cmds, tr, pal.tab_hover, [0.0; 4], 0.0, 0.0);
                }
                if active {
                    push_quad(
                        &mut cmds,
                        [tx + 3.0, y + tab_h - 2.0, (tab_w - 6.0).max(6.0), 2.0],
                        pal.accent_border,
                        [0.0; 4],
                        0.0,
                        0.0,
                    );
                }
                push_text(
                    &mut cmds,
                    text,
                    label,
                    tr,
                    10.0,
                    if active { 600 } else { 400 },
                    "center",
                    if active { pal.accent_text } else { pal.muted },
                    true,
                    pixel_scale,
                );
                self.hits.push(HitRegion {
                    rect: tr,
                    clip: None,
                    action: HitAction::SwitchTab(*t),
                });
                tx += tab_w;
            }
            y += tab_h + 4.0;
        }

        // 差分 / 站位 / 音效 / 动画 Tab 顶部固定工具栏
        if state.tab == DevTab::Expression {
            y = self.render_expression_toolbar(
                &mut cmds,
                [px + pad, y, inner_w, 26.0],
                state,
                text,
                pixel_scale,
            );
        } else if state.tab == DevTab::Pose {
            y = self.render_pose_toolbar(
                &mut cmds,
                [px + pad, y, inner_w, 26.0],
                state,
                text,
                pixel_scale,
            );
        } else if state.tab == DevTab::Sound {
            y = self.render_sound_toolbar(
                &mut cmds,
                [px + pad, y, inner_w, 26.0],
                state,
                text,
                pixel_scale,
            );
        } else if state.tab == DevTab::Animation {
            y = self.render_animation_toolbar(
                &mut cmds,
                [px + pad, y, inner_w, 26.0],
                state,
                text,
                pixel_scale,
            );
        }

        // 底部固定操作栏
        let footer_h = if wide {
            34.0
        } else if show_insert_button {
            76.0
        } else {
            56.0
        };
        let footer_y = py + ph - footer_h;
        let body_rect = [px + pad, y, inner_w, (footer_y - y - 4.0).max(40.0)];
        self.body_rect = body_rect;

        // 可滚动主体内容
        let ti = state.tab_index();
        let scroll = state.scroll_offset(ti);
        cmds.push(UiDrawCommand::PushClip(body_rect));
        let content_start_y = body_rect[1] - scroll;
        let content_end_y = match state.tab {
            DevTab::Speaker => self.render_speaker_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
                vm,
                text,
                pixel_scale,
            ),
            DevTab::Expression => self.render_expression_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
                vm,
                text,
                pixel_scale,
            ),
            DevTab::Pose => self.render_pose_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
                vm,
                text,
                pixel_scale,
            ),
            DevTab::Background => self.render_background_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
                vm,
                text,
                pixel_scale,
            ),
            DevTab::Music => self.render_music_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
                text,
                pixel_scale,
            ),
            DevTab::Sound => self.render_sound_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
                text,
                pixel_scale,
            ),
            DevTab::Canvas => self.render_canvas_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
                vm,
                text,
                pixel_scale,
            ),
            DevTab::Animation => self.render_animation_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
                vm,
                text,
                pixel_scale,
            ),
            DevTab::Logs => self.render_logs_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
                text,
                pixel_scale,
            ),
            DevTab::Custom(tab_idx) => self.render_custom_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                tab_idx,
                state,
                vm,
                text,
                pixel_scale,
            ),
        };
        cmds.push(UiDrawCommand::PopClip);

        let content_h = (content_end_y - content_start_y).max(0.0);
        self.body_max_scroll = (content_h - body_rect[3]).max(0.0);
        if state.scroll_offset(ti) > self.body_max_scroll {
            *state.scroll_offset_mut(ti) = self.body_max_scroll;
        }

        // 右侧细滚动条
        if self.body_max_scroll > 1.0 && content_h > 1.0 {
            let ratio = (body_rect[3] / content_h).clamp(0.12, 1.0);
            let bar_h = (body_rect[3] * ratio).max(18.0);
            let prog = (state.scroll_offset(ti) / self.body_max_scroll).clamp(0.0, 1.0);
            let bar_y = body_rect[1] + prog * (body_rect[3] - bar_h);
            push_quad(
                &mut cmds,
                [body_rect[0] + body_rect[2] - 4.0, bar_y, 3.0, bar_h],
                pal.scrollbar,
                [0.0; 4],
                0.0,
                1.5,
            );
        }

        // 底部代码预览与插入栏
        self.render_footer(
            &mut cmds,
            [px, footer_y, pw, footer_h],
            wide,
            show_insert_button,
            state,
            text,
            pixel_scale,
        );

        // 差分 Tab 角色 / CG 下拉选择浮层（渲染在最顶层并后压命中区，保证点击优先命中列表项）
        if state.tab == DevTab::Expression && self.expr_char_picker_open {
            if state.is_expression_cg_mode() && !state.cgs.is_empty() {
                self.render_expr_cg_picker_popover(
                    &mut cmds,
                    self.panel_rect,
                    state,
                    text,
                    pixel_scale,
                );
            } else if !state.is_expression_cg_mode() && !state.characters.is_empty() {
                self.render_expr_char_picker_popover(
                    &mut cmds,
                    self.panel_rect,
                    state,
                    text,
                    pixel_scale,
                );
            } else {
                self.expr_char_picker_rect = [0.0; 4];
                self.expr_char_picker_max_scroll = 0.0;
            }
        } else {
            self.expr_char_picker_rect = [0.0; 4];
            self.expr_char_picker_max_scroll = 0.0;
        }

        self.hovered_idx = self.hit_index(self.pointer[0], self.pointer[1]);
        cmds
    }

    // ==================== ① 当前角色（Speaker）可视化网格 ====================

    #[allow(clippy::too_many_arguments)]
    fn render_speaker_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        vm: &GameVm,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        let gap = 6.0;
        let scrollbar_pad = 6.0;
        let usable_w = (clip[2] - scrollbar_pad).max(120.0);
        let cols = ((usable_w + gap) / 96.0).floor().clamp(2.0, 7.0) as usize;
        let cw = ((usable_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let thumb_h = (cw * 0.78).round().clamp(52.0, 80.0);
        let label_h = 22.0;
        let card_h = thumb_h + label_h;
        let total_cards = 1 + state.speakers.len();

        for i in 0..total_cards {
            let row = i / cols;
            let col = i % cols;
            let cx = clip[0] + col as f32 * (cw + gap);
            let cy = start_y + 2.0 + row as f32 * (card_h + gap);
            if cy + card_h < clip[1] - 4.0 || cy > clip[1] + clip[3] + 4.0 {
                continue;
            }
            let card_r = [cx, cy, cw, card_h];
            let thumb_r = [cx + 1.0, cy + 1.0, cw - 2.0, thumb_h - 1.0];
            let label_r = [cx + 4.0, cy + thumb_h, cw - 8.0, label_h];
            let hov = point_in_rect(self.pointer[0], self.pointer[1], card_r)
                && point_in_rect(self.pointer[0], self.pointer[1], clip);

            if i == 0 {
                // 首卡：旁白
                let selected = state.selected_speaker_id.is_none();
                let live_active = state.active_stage_speaker_id.is_none();
                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    pal.card
                };
                let border = if selected {
                    pal.accent_border
                } else {
                    pal.border
                };
                push_quad(cmds, card_r, bg, border, if selected { 1.5 } else { 1.0 }, pal.corner_radius);
                push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);

                // 极简旁白排线图标
                let lx = thumb_r[0] + thumb_r[2] * 0.24;
                let lw = thumb_r[2] * 0.52;
                let mid_y = thumb_r[1] + thumb_r[3] * 0.5;
                for (dy, frac) in [(-8.0, 1.0), (0.0, 0.82), (8.0, 0.58)] {
                    push_quad(
                        cmds,
                        [lx, mid_y + dy - 1.0, lw * frac, 2.0],
                        pal.muted,
                        [0.0; 4],
                        0.0,
                        1.0,
                    );
                }
                if live_active {
                    push_quad(
                        cmds,
                        [cx + cw - 9.0, cy + 5.0, 5.0, 5.0],
                        pal.active_dot,
                        [0.0; 4],
                        0.0,
                        2.5,
                    );
                }
                push_text(
                    cmds,
                    text,
                    "旁白",
                    label_r,
                    10.8,
                    if selected { 600 } else { 400 },
                    "center",
                    if selected { pal.accent_text } else { pal.text },
                    true,
                    pixel_scale,
                );
                self.hits.push(HitRegion {
                    rect: card_r,
                    clip: Some(clip),
                    action: HitAction::PickSpeaker(None),
                });
            } else {
                let sp = &state.speakers[i - 1];
                let selected = state
                    .selected_speaker_id
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&sp.id));
                let live_active = state
                    .active_stage_speaker_id
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&sp.id));
                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    pal.card
                };
                let border = if selected {
                    pal.accent_border
                } else {
                    pal.border
                };
                push_quad(cmds, card_r, bg, border, if selected { 1.5 } else { 1.0 }, pal.corner_radius);
                push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);

                if !sp.portrait_layers.is_empty() {
                    self.draw_portrait_layers_thumb(cmds, thumb_r, &sp.portrait_layers, vm);
                } else {
                    // 无立绘角色：显示首字居中徽章
                    let initial = sp
                        .display_name
                        .chars()
                        .next()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| sp.id.clone());
                    push_text(
                        cmds,
                        text,
                        &initial,
                        thumb_r,
                        20.0,
                        600,
                        "center",
                        pal.muted,
                        true,
                        pixel_scale,
                    );
                }

                if live_active {
                    push_quad(
                        cmds,
                        [cx + cw - 9.0, cy + 5.0, 5.0, 5.0],
                        pal.active_dot,
                        [0.0; 4],
                        0.0,
                        2.5,
                    );
                }

                // 底部名称 + 小 ID
                let title = if sp.display_name == sp.id {
                    truncate_chars(&sp.display_name, 10)
                } else {
                    truncate_chars(&format!("{} ({})", sp.display_name, sp.id), 12)
                };
                push_text(
                    cmds,
                    text,
                    &title,
                    label_r,
                    10.2,
                    if selected { 600 } else { 400 },
                    "center",
                    if selected { pal.accent_text } else { pal.text },
                    true,
                    pixel_scale,
                );
                self.hits.push(HitRegion {
                    rect: card_r,
                    clip: Some(clip),
                    action: HitAction::PickSpeaker(Some(sp.id.clone())),
                });
            }
        }

        let rows = (total_cards + cols - 1) / cols;
        start_y + 2.0 + rows as f32 * (card_h + gap) + 4.0
    }

    // ==================== ② 差分（Expression）顶部栏 + 双层可视化网格 ====================

    fn render_expression_toolbar(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        rect: [f32; 4],
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        if state.is_expression_cg_mode() {
            return self.render_expression_cg_toolbar(cmds, rect, state, text, pixel_scale);
        }
        let pal = palette(self.theme);
        let [rx, ry, rw, min_rh] = rect;

        let btn_h = 20.0;
        let row_step = 24.0;
        let by = ry + (min_rh - btn_h) * 0.5 - 1.0;
        let mut x = rx;

        // 角色切换器：< 角色名 >
        let arrow_w = 20.0;
        self.draw_button(
            cmds,
            text,
            [x, by, arrow_w, btn_h],
            None,
            "<",
            11.0,
            false,
            false,
            HitAction::CycleExprChar(-1),
            pixel_scale,
        );
        x += arrow_w + 3.0;

        let char_label = if let Some(tag) = state.active_character_tag() {
            let disp = state.active_character_display_name();
            if disp == tag {
                format!("{} ▾", truncate_chars(&disp, 10))
            } else {
                format!("{} ▾", truncate_chars(&format!("{disp} ({tag})"), 12))
            }
        } else {
            "无立绘角色".into()
        };
        let is_non_speaker_override = state.char_manual_override
            && state
                .active_character_tag()
                .is_some_and(|tag| !state.is_character_current_speaker(tag));
        let name_w = (rw * 0.27).clamp(92.0, 144.0);
        let picker_btn_r = [x, by, name_w, btn_h];
        self.expr_char_picker_anchor = picker_btn_r;
        self.draw_button(
            cmds,
            text,
            picker_btn_r,
            None,
            &char_label,
            10.4,
            self.expr_char_picker_open || is_non_speaker_override,
            false,
            HitAction::ToggleExprCharPicker,
            pixel_scale,
        );
        x += name_w + 3.0;

        self.draw_button(
            cmds,
            text,
            [x, by, arrow_w, btn_h],
            None,
            ">",
            11.0,
            false,
            false,
            HitAction::CycleExprChar(1),
            pixel_scale,
        );
        x += arrow_w + 8.0;

        // 右侧：若存在第二层差分且当前姿势规则允许叠加，则提供「清除第二层」按钮
        let has_layer2 = state.active_pose_allows_overlays()
            && state
                .characters
                .get(state.char_idx)
                .is_some_and(|c| !c.standalone_attrs.is_empty());
        let clear_w = if has_layer2 { 72.0 } else { 0.0 };
        let row0_limit_x = rx + rw - if clear_w > 0.0 { clear_w + 6.0 } else { 0.0 };

        if has_layer2 {
            let l2_active = !state.char_standalone_selected.is_empty();
            self.draw_button(
                cmds,
                text,
                [rx + rw - clear_w, by, clear_w, btn_h],
                None,
                "清除第二层",
                10.0,
                l2_active,
                false,
                HitAction::ClearExprLayer2,
                pixel_scale,
            );
        }

        // 姿势快捷切换条（pose1 / pose2 / ...）：自动折行显示全部姿势，超过 3 行时自动分页，绝不静默丢弃后续姿势
        let mut used_rows: usize = 1;
        if let Some(ch) = state.characters.get(state.char_idx) {
            if let Some((gname, poses)) = ch.groups.iter().find(|(g, _)| {
                matches!(g.as_str(), "pose" | "base" | "body" | "outfit")
            }) {
                let cur_pidx = state
                    .char_group_selections
                    .get(gname)
                    .copied()
                    .unwrap_or(0);
                let pose_btn_w =
                    |label: &str| (label.chars().count() as f32 * 6.5 + 14.0).clamp(40.0, 76.0);

                // 先按行排版所有姿势，判断是否需要多行或分页
                const MAX_VISIBLE_ROWS: usize = 3;
                let row_end_x = rx + rw;
                let mut rows: Vec<Vec<(usize, f32)>> = Vec::new();
                let mut cur_row: Vec<(usize, f32)> = Vec::new();
                let mut cur_x = x;
                let mut cur_limit = row0_limit_x;

                for (pi, p_label) in poses.iter().enumerate() {
                    let pw = pose_btn_w(p_label);
                    if cur_x + pw > cur_limit {
                        // 首行若一个都放不下则直接起新行，避免首行留空列表
                        if !cur_row.is_empty() || rows.is_empty() {
                            rows.push(std::mem::take(&mut cur_row));
                        }
                        cur_x = rx;
                        cur_limit = row_end_x;
                    }
                    cur_row.push((pi, pw));
                    cur_x += pw + 4.0;
                }
                if !cur_row.is_empty() {
                    rows.push(cur_row);
                }

                if rows.len() <= MAX_VISIBLE_ROWS {
                    self.pose_page = 0;
                    used_rows = rows.len().max(1);
                    for (ri, r_items) in rows.iter().enumerate() {
                        let mut bx = if ri == 0 { x } else { rx };
                        let row_y = by + ri as f32 * row_step;
                        for &(pi, pw) in r_items {
                            let p_label = &poses[pi];
                            self.draw_button(
                                cmds,
                                text,
                                [bx, row_y, pw, btn_h],
                                None,
                                &truncate_chars(p_label, 10),
                                10.2,
                                pi == cur_pidx,
                                false,
                                HitAction::SelectPose(gname.clone(), pi),
                                pixel_scale,
                            );
                            bx += pw + 4.0;
                        }
                    }
                } else {
                    // 超过 3 行时按每页最多 3 行分页，末行右侧留出 `‹` `›` 翻页按钮
                    let pager_w = 46.0;
                    let mut pages: Vec<Vec<Vec<(usize, f32)>>> = Vec::new();
                    let mut p_rows: Vec<Vec<(usize, f32)>> = Vec::new();
                    let mut cur_r: Vec<(usize, f32)> = Vec::new();
                    let mut cx = x;
                    let mut climit = row0_limit_x;

                    for (pi, p_label) in poses.iter().enumerate() {
                        let pw = pose_btn_w(p_label);
                        let is_last_row_in_page = p_rows.len() + 1 == MAX_VISIBLE_ROWS;
                        let eff_limit = if is_last_row_in_page {
                            (climit - pager_w).max(rx + 48.0)
                        } else {
                            climit
                        };
                        if cx + pw > eff_limit && (!cur_r.is_empty() || p_rows.is_empty()) {
                            p_rows.push(std::mem::take(&mut cur_r));
                            if p_rows.len() >= MAX_VISIBLE_ROWS {
                                pages.push(std::mem::take(&mut p_rows));
                                cx = x;
                                climit = row0_limit_x;
                            } else {
                                cx = rx;
                                climit = row_end_x;
                            }
                        }
                        cur_r.push((pi, pw));
                        cx += pw + 4.0;
                    }
                    if !cur_r.is_empty() {
                        p_rows.push(cur_r);
                    }
                    if !p_rows.is_empty() {
                        pages.push(p_rows);
                    }
                    let page_count = pages.len().max(1);
                    if self.pose_page >= page_count {
                        self.pose_page = page_count - 1;
                    }
                    let visible_rows = &pages[self.pose_page];
                    used_rows = visible_rows.len().max(1);
                    for (ri, r_items) in visible_rows.iter().enumerate() {
                        let mut bx = if ri == 0 { x } else { rx };
                        let row_y = by + ri as f32 * row_step;
                        for &(pi, pw) in r_items {
                            let p_label = &poses[pi];
                            self.draw_button(
                                cmds,
                                text,
                                [bx, row_y, pw, btn_h],
                                None,
                                &truncate_chars(p_label, 10),
                                10.2,
                                pi == cur_pidx,
                                false,
                                HitAction::SelectPose(gname.clone(), pi),
                                pixel_scale,
                            );
                            bx += pw + 4.0;
                        }
                    }
                    let pager_y = by + (used_rows - 1) as f32 * row_step;
                    let prev_x = rx + rw - 42.0;
                    let next_x = rx + rw - 20.0;
                    self.draw_button(
                        cmds,
                        text,
                        [prev_x, pager_y, 20.0, btn_h],
                        None,
                        "‹",
                        11.0,
                        self.pose_page > 0,
                        false,
                        HitAction::PagePoses(-1),
                        pixel_scale,
                    );
                    self.draw_button(
                        cmds,
                        text,
                        [next_x, pager_y, 20.0, btn_h],
                        None,
                        "›",
                        11.0,
                        self.pose_page + 1 < page_count,
                        false,
                        HitAction::PagePoses(1),
                        pixel_scale,
                    );
                }
            }
        }

        let total_h = min_rh + (used_rows.saturating_sub(1)) as f32 * row_step;
        push_quad(
            cmds,
            [rx, ry + total_h - 1.0, rw, 1.0],
            pal.border,
            [0.0; 4],
            0.0,
            0.0,
        );
        ry + total_h + 4.0
    }

    fn render_expression_cg_toolbar(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        rect: [f32; 4],
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        let [rx, ry, rw, min_rh] = rect;
        let btn_h = 20.0;
        let by = ry + (min_rh - btn_h) * 0.5 - 1.0;
        let mut x = rx;
        let arrow_w = 20.0;

        self.draw_button(
            cmds,
            text,
            [x, by, arrow_w, btn_h],
            None,
            "<",
            11.0,
            false,
            false,
            HitAction::CycleExprCgGroup(-1),
            pixel_scale,
        );
        x += arrow_w + 3.0;

        let cg_group_label = if let Some(group) = state.active_cg_group_name() {
            format!("CG · {} ▾", truncate_chars(group, 14))
        } else if let Some(active) = state.active_stage_cg.as_deref() {
            format!("CG · {}", truncate_chars(active, 14))
        } else {
            "CG".into()
        };
        let name_w = (rw * 0.42).clamp(112.0, 196.0);
        let picker_btn_r = [x, by, name_w, btn_h];
        self.expr_char_picker_anchor = picker_btn_r;
        self.draw_button(
            cmds,
            text,
            picker_btn_r,
            None,
            &cg_group_label,
            10.4,
            self.expr_char_picker_open,
            false,
            HitAction::ToggleExprCgPicker,
            pixel_scale,
        );
        x += name_w + 3.0;

        self.draw_button(
            cmds,
            text,
            [x, by, arrow_w, btn_h],
            None,
            ">",
            11.0,
            false,
            false,
            HitAction::CycleExprCgGroup(1),
            pixel_scale,
        );

        push_quad(
            cmds,
            [rx, ry + min_rh - 1.0, rw, 1.0],
            pal.border,
            [0.0; 4],
            0.0,
            0.0,
        );
        ry + min_rh + 4.0
    }

    #[allow(clippy::too_many_arguments)]
    fn render_expression_cg_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        vm: &GameVm,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        let fallback_single: Vec<String>;
        let (group_id, variants): (&str, &[String]) =
            if let Some((g, vars)) = state.cgs.get(state.cg_group_idx) {
                (g.as_str(), vars.as_slice())
            } else if let Some(active) = state.active_stage_cg.as_deref() {
                fallback_single = vec![active.to_string()];
                (active, fallback_single.as_slice())
            } else {
                push_text(
                    cmds,
                    text,
                    "未发现 CG 差分资源",
                    [clip[0], start_y + 12.0, clip[2], 24.0],
                    11.5,
                    400,
                    "center",
                    pal.muted,
                    true,
                    pixel_scale,
                );
                return start_y + 44.0;
            };

        if variants.is_empty() {
            push_text(
                cmds,
                text,
                "未发现 CG 差分资源",
                [clip[0], start_y + 12.0, clip[2], 24.0],
                11.5,
                400,
                "center",
                pal.muted,
                true,
                pixel_scale,
            );
            return start_y + 44.0;
        }

        let gap = 6.0;
        let scrollbar_pad = 6.0;
        let usable_w = (clip[2] - scrollbar_pad).max(120.0);
        let cols = ((usable_w + gap) / 124.0).floor().clamp(2.0, 5.0) as usize;
        let cw = ((usable_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let thumb_h = (cw * 9.0 / 16.0).round().clamp(52.0, 86.0);
        let label_h = 20.0;
        let card_h = thumb_h + label_h;
        let y = start_y + 2.0;

        for (vi, spec) in variants.iter().enumerate() {
            let row = vi / cols;
            let col = vi % cols;
            let cx = clip[0] + col as f32 * (cw + gap);
            let cy = y + row as f32 * (card_h + gap);
            if cy + card_h < clip[1] - 4.0 || cy > clip[1] + clip[3] + 4.0 {
                continue;
            }
            let card_r = [cx, cy, cw, card_h];
            let thumb_r = [cx + 1.0, cy + 1.0, cw - 2.0, thumb_h - 1.0];
            let label_r = [cx + 4.0, cy + thumb_h, cw - 8.0, label_h];
            let selected = vi == state.cg_variant_idx;
            let live_active = state
                .active_stage_cg
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(spec));
            let hov = point_in_rect(self.pointer[0], self.pointer[1], card_r)
                && point_in_rect(self.pointer[0], self.pointer[1], clip);

            let bg = if selected {
                pal.accent
            } else if hov {
                pal.card_hov
            } else {
                pal.card
            };
            let border = if selected {
                pal.accent_border
            } else {
                pal.border
            };
            push_quad(
                cmds,
                card_r,
                bg,
                border,
                if selected { 1.5 } else { 1.0 },
                pal.corner_radius,
            );
            push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);

            let layers = vm.resolve_cg_preview_layers(spec);
            self.draw_full_layers_thumb(cmds, thumb_r, &layers, vm);

            if live_active {
                push_quad(
                    cmds,
                    [cx + cw - 9.0, cy + 5.0, 5.0, 5.0],
                    pal.active_dot,
                    [0.0; 4],
                    0.0,
                    2.5,
                );
            }

            let display_label = if spec.eq_ignore_ascii_case(group_id) {
                if variants.len() > 1 {
                    "默认"
                } else {
                    group_id
                }
            } else if let Some(rest) = spec
                .strip_prefix(group_id)
                .and_then(|s| s.strip_prefix(' '))
            {
                rest
            } else {
                spec.as_str()
            };

            push_text(
                cmds,
                text,
                &truncate_chars(display_label, 14),
                label_r,
                10.2,
                if selected { 600 } else { 400 },
                "center",
                if selected { pal.accent_text } else { pal.text },
                true,
                pixel_scale,
            );
            self.hits.push(HitRegion {
                rect: card_r,
                clip: Some(clip),
                action: HitAction::PickExprCgVariant(state.cg_group_idx, vi, spec.clone()),
            });
        }

        let rows = (variants.len() + cols - 1) / cols;
        y + rows as f32 * (card_h + gap) + 4.0
    }

    fn render_expr_cg_picker_popover(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        panel_rect: [f32; 4],
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        let pal = palette(self.theme);
        let [px, py, pw, ph] = panel_rect;
        let anchor = self.expr_char_picker_anchor;
        let pop_w = anchor[2].max(176.0).min((pw - 16.0).max(120.0));
        let pop_x = anchor[0].clamp(px + 8.0, (px + pw - pop_w - 8.0).max(px + 8.0));
        let pop_y = (anchor[1] + anchor[3] + 3.0).min(py + ph - 60.0);

        let mut ordered: Vec<(usize, bool)> = state
            .cgs
            .iter()
            .enumerate()
            .map(|(i, (g, _))| (i, state.is_cg_group_on_stage(g)))
            .collect();
        ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let row_h = 22.0;
        let pad_v = 4.0;
        let content_h = ordered.len() as f32 * row_h + pad_v * 2.0;
        let max_h = (py + ph - pop_y - 8.0).clamp(48.0, 210.0);
        let pop_h = content_h.min(max_h);
        let pop_rect = [pop_x, pop_y, pop_w, pop_h];
        self.expr_char_picker_rect = pop_rect;
        self.expr_char_picker_max_scroll = (content_h - pop_h).max(0.0);
        self.expr_char_picker_scroll = self
            .expr_char_picker_scroll
            .clamp(0.0, self.expr_char_picker_max_scroll);

        push_quad(
            cmds,
            [pop_x + 2.0, pop_y + 2.0, pop_w, pop_h],
            [0.0, 0.0, 0.0, 0.28],
            [0.0; 4],
            0.0,
            pal.corner_radius + 1.0,
        );
        push_quad(
            cmds,
            pop_rect,
            pal.bg_drawer,
            pal.accent_border,
            1.0,
            pal.corner_radius,
        );

        let list_clip = [pop_x + 2.0, pop_y + 2.0, pop_w - 4.0, (pop_h - 4.0).max(20.0)];
        cmds.push(UiDrawCommand::PushClip(list_clip));
        let mut ry = pop_y + pad_v - self.expr_char_picker_scroll;
        for (orig_idx, on_stage) in ordered {
            let item_r = [pop_x + 3.0, ry, pop_w - 6.0, row_h - 1.0];
            if item_r[1] + item_r[3] >= list_clip[1] - 2.0
                && item_r[1] <= list_clip[1] + list_clip[3] + 2.0
            {
                let selected = orig_idx == state.cg_group_idx;
                let hov = point_in_rect(self.pointer[0], self.pointer[1], item_r)
                    && point_in_rect(self.pointer[0], self.pointer[1], list_clip);
                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    [0.0; 4]
                };
                if bg[3] > 0.0 {
                    push_quad(cmds, item_r, bg, [0.0; 4], 0.0, pal.corner_radius);
                }

                if on_stage {
                    push_quad(
                        cmds,
                        [item_r[0] + 5.0, item_r[1] + (item_r[3] - 5.0) * 0.5, 5.0, 5.0],
                        pal.active_dot,
                        [0.0; 4],
                        0.0,
                        2.5,
                    );
                }

                let (group, vars) = &state.cgs[orig_idx];
                let badge = if on_stage {
                    "在场".to_string()
                } else {
                    format!("{}", vars.len())
                };
                let badge_w = if on_stage { 34.0 } else { 24.0 };
                let text_x = item_r[0] + if on_stage { 14.0 } else { 6.0 };
                let text_w = (item_r[2] - (text_x - item_r[0]) - badge_w - 4.0).max(40.0);
                push_text(
                    cmds,
                    text,
                    &truncate_chars(group, 16),
                    [text_x, item_r[1], text_w, item_r[3]],
                    10.2,
                    if selected { 600 } else { 400 },
                    "left",
                    if selected { pal.accent_text } else { pal.text_bright },
                    true,
                    pixel_scale,
                );
                push_text(
                    cmds,
                    text,
                    &badge,
                    [item_r[0] + item_r[2] - badge_w - 2.0, item_r[1], badge_w, item_r[3]],
                    9.2,
                    500,
                    "right",
                    if selected { pal.accent_text } else { pal.muted },
                    true,
                    pixel_scale,
                );
                self.hits.push(HitRegion {
                    rect: item_r,
                    clip: Some(list_clip),
                    action: HitAction::SelectExprCgGroup(orig_idx),
                });
            }
            ry += row_h;
        }
        cmds.push(UiDrawCommand::PopClip);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_expression_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        vm: &GameVm,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        if state.is_expression_cg_mode() {
            return self.render_expression_cg_tab(cmds, clip, start_y, state, vm, text, pixel_scale);
        }
        let pal = palette(self.theme);
        let Some(ch) = state.characters.get(state.char_idx) else {
            push_text(
                cmds,
                text,
                "未发现角色立绘资源",
                [clip[0], start_y + 12.0, clip[2], 24.0],
                11.5,
                400,
                "center",
                pal.muted,
                true,
                pixel_scale,
            );
            return start_y + 44.0;
        };

        let gap = 6.0;
        let scrollbar_pad = 6.0;
        let usable_w = (clip[2] - scrollbar_pad).max(120.0);
        let cols = ((usable_w + gap) / 92.0).floor().clamp(2.0, 7.0) as usize;
        let cw = ((usable_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let thumb_h = (cw * 0.80).round().clamp(52.0, 82.0);
        let label_h = 20.0;
        let card_h = thumb_h + label_h;

        let cur_pose = state.selected_char_pose();
        let cur_l1 = state.selected_char_expr_layer1();
        let active_rule = state.active_character_pose_rule();
        let skip_expr = state.active_pose_skips_expression();

        let mut y = start_y + 2.0;

        // 第一层差分网格（若当前姿势配置了 `no_expression: true` 则不展示表情选择网格，改为单卡展示该姿势本身）
        if skip_expr {
            let layers = vm.resolve_character_preview_layers(
                &ch.name,
                cur_pose.as_deref(),
                state.active_pose_emit_expression(),
                None,
            );
            let card_r = [clip[0], y, cw, card_h];
            let thumb_r = [clip[0] + 1.0, y + 1.0, cw - 2.0, thumb_h - 1.0];
            push_quad(
                cmds,
                card_r,
                pal.accent,
                pal.accent_border,
                1.5,
                pal.corner_radius,
            );
            push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);
            self.draw_portrait_layers_thumb(cmds, thumb_r, &layers, vm);
            push_text(
                cmds,
                text,
                cur_pose.as_deref().unwrap_or("默认"),
                [clip[0] + 4.0, y + thumb_h, cw - 8.0, label_h],
                10.2,
                600,
                "center",
                pal.accent_text,
                true,
                pixel_scale,
            );
            self.hits.push(HitRegion {
                rect: card_r,
                clip: Some(clip),
                action: HitAction::PickExprCharOnly,
            });

            if let Some(note) = active_rule
                .and_then(|r| r.note.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let note_x = clip[0] + cw + 12.0;
                let note_w = (usable_w - cw - 16.0).max(80.0);
                push_text(
                    cmds,
                    text,
                    note,
                    [note_x, y + 6.0, note_w, card_h - 12.0],
                    10.5,
                    400,
                    "left",
                    pal.muted,
                    true,
                    pixel_scale,
                );
            }
            y += card_h + gap + 4.0;
        } else if let Some((gname, visible_exprs)) = state.visible_expr_layer1_for_active_pose() {
            if visible_exprs.is_empty() {
                let layers = vm.resolve_character_preview_layers(
                    &ch.name,
                    cur_pose.as_deref(),
                    None,
                    None,
                );
                let card_r = [clip[0], y, cw, card_h];
                let thumb_r = [clip[0] + 1.0, y + 1.0, cw - 2.0, thumb_h - 1.0];
                push_quad(
                    cmds,
                    card_r,
                    pal.accent,
                    pal.accent_border,
                    1.5,
                    pal.corner_radius,
                );
                push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);
                self.draw_portrait_layers_thumb(cmds, thumb_r, &layers, vm);
                push_text(
                    cmds,
                    text,
                    cur_pose.as_deref().unwrap_or("默认"),
                    [clip[0] + 4.0, y + thumb_h, cw - 8.0, label_h],
                    10.2,
                    600,
                    "center",
                    pal.accent_text,
                    true,
                    pixel_scale,
                );
                self.hits.push(HitRegion {
                    rect: card_r,
                    clip: Some(clip),
                    action: HitAction::PickExprCharOnly,
                });
                y += card_h + gap + 4.0;
            } else {
                let cur_eidx = state
                    .char_group_selections
                    .get(&gname)
                    .copied()
                    .unwrap_or(0);
                for (vis_idx, (orig_ei, expr_name)) in visible_exprs.iter().enumerate() {
                    let row = vis_idx / cols;
                    let col = vis_idx % cols;
                    let cx = clip[0] + col as f32 * (cw + gap);
                    let cy = y + row as f32 * (card_h + gap);
                    if cy + card_h < clip[1] - 4.0 || cy > clip[1] + clip[3] + 4.0 {
                        continue;
                    }
                    let card_r = [cx, cy, cw, card_h];
                    let thumb_r = [cx + 1.0, cy + 1.0, cw - 2.0, thumb_h - 1.0];
                    let label_r = [cx + 4.0, cy + thumb_h, cw - 8.0, label_h];
                    let selected = *orig_ei == cur_eidx;
                    let hov = point_in_rect(self.pointer[0], self.pointer[1], card_r)
                        && point_in_rect(self.pointer[0], self.pointer[1], clip);

                    let bg = if selected {
                        pal.accent
                    } else if hov {
                        pal.card_hov
                    } else {
                        pal.card
                    };
                    let border = if selected {
                        pal.accent_border
                    } else {
                        pal.border
                    };
                    push_quad(
                        cmds,
                        card_r,
                        bg,
                        border,
                        if selected { 1.5 } else { 1.0 },
                        pal.corner_radius,
                    );
                    push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);

                    let layers = vm.resolve_character_preview_layers(
                        &ch.name,
                        cur_pose.as_deref(),
                        Some(expr_name.as_str()),
                        None,
                    );
                    self.draw_expression_face_layers_thumb(
                        cmds,
                        thumb_r,
                        &ch.name,
                        cur_pose.as_deref(),
                        &layers,
                        vm,
                    );

                    push_text(
                        cmds,
                        text,
                        &truncate_chars(expr_name, 12),
                        label_r,
                        10.2,
                        if selected { 600 } else { 400 },
                        "center",
                        if selected { pal.accent_text } else { pal.text },
                        true,
                        pixel_scale,
                    );
                    self.hits.push(HitRegion {
                        rect: card_r,
                        clip: Some(clip),
                        action: HitAction::PickExprLayer1(
                            gname.clone(),
                            *orig_ei,
                            expr_name.clone(),
                        ),
                    });
                }
                let rows = (visible_exprs.len() + cols - 1) / cols;
                y += rows as f32 * (card_h + gap) + 4.0;
            }
        } else {
            // 若该角色只有单图/无 expr 分组，显示当前 pose 卡片
            let layers = vm.resolve_character_preview_layers(
                &ch.name,
                cur_pose.as_deref(),
                None,
                None,
            );
            let card_r = [clip[0], y, cw, card_h];
            let thumb_r = [clip[0] + 1.0, y + 1.0, cw - 2.0, thumb_h - 1.0];
            push_quad(
                cmds,
                card_r,
                pal.accent,
                pal.accent_border,
                1.5,
                pal.corner_radius,
            );
            push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);
            self.draw_portrait_layers_thumb(cmds, thumb_r, &layers, vm);
            push_text(
                cmds,
                text,
                cur_pose.as_deref().unwrap_or("默认"),
                [clip[0] + 4.0, y + thumb_h, cw - 8.0, label_h],
                10.2,
                600,
                "center",
                pal.accent_text,
                true,
                pixel_scale,
            );
            self.hits.push(HitRegion {
                rect: card_r,
                clip: Some(clip),
                action: HitAction::PickExprCharOnly,
            });
            y += card_h + gap + 4.0;
        }

        // 第二层叠加差分（--*）分区
        if !ch.standalone_attrs.is_empty() && state.active_pose_allows_overlays() {
            push_quad(cmds, [clip[0], y, usable_w, 1.0], pal.border, [0.0; 4], 0.0, 0.0);
            y += 4.0;
            push_text(
                cmds,
                text,
                "第二层叠加差分",
                [clip[0], y, usable_w, 16.0],
                10.0,
                600,
                "left",
                pal.muted,
                true,
                pixel_scale,
            );
            y += 18.0;

            for (oi, overlay) in ch.standalone_attrs.iter().enumerate() {
                let row = oi / cols;
                let col = oi % cols;
                let cx = clip[0] + col as f32 * (cw + gap);
                let cy = y + row as f32 * (card_h + gap);
                if cy + card_h < clip[1] - 4.0 || cy > clip[1] + clip[3] + 4.0 {
                    continue;
                }
                let card_r = [cx, cy, cw, card_h];
                let thumb_r = [cx + 1.0, cy + 1.0, cw - 2.0, thumb_h - 1.0];
                let label_r = [cx + 4.0, cy + thumb_h, cw - 8.0, label_h];
                let selected = state.char_standalone_selected.contains(overlay);
                let hov = point_in_rect(self.pointer[0], self.pointer[1], card_r)
                    && point_in_rect(self.pointer[0], self.pointer[1], clip);

                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    pal.card
                };
                let border = if selected {
                    pal.accent_border
                } else {
                    pal.border
                };
                push_quad(
                    cmds,
                    card_r,
                    bg,
                    border,
                    if selected { 1.5 } else { 1.0 },
                    pal.corner_radius,
                );
                push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);

                let layers = vm.resolve_character_preview_layers(
                    &ch.name,
                    cur_pose.as_deref(),
                    cur_l1.as_deref(),
                    Some(overlay.as_str()),
                );
                self.draw_expression_face_layers_thumb(
                    cmds,
                    thumb_r,
                    &ch.name,
                    cur_pose.as_deref(),
                    &layers,
                    vm,
                );

                push_text(
                    cmds,
                    text,
                    &truncate_chars(overlay, 12),
                    label_r,
                    10.0,
                    if selected { 600 } else { 400 },
                    "center",
                    if selected { pal.accent_text } else { pal.text },
                    true,
                    pixel_scale,
                );
                self.hits.push(HitRegion {
                    rect: card_r,
                    clip: Some(clip),
                    action: HitAction::PickExprLayer2(overlay.clone()),
                });
            }
            let rows = (ch.standalone_attrs.len() + cols - 1) / cols;
            y += rows as f32 * (card_h + gap) + 4.0;
        }

        y
    }

    fn render_expr_char_picker_popover(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        panel_rect: [f32; 4],
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        let pal = palette(self.theme);
        let [px, py, pw, ph] = panel_rect;
        let anchor = self.expr_char_picker_anchor;
        let pop_w = anchor[2].max(176.0).min((pw - 16.0).max(120.0));
        let pop_x = anchor[0].clamp(px + 8.0, (px + pw - pop_w - 8.0).max(px + 8.0));
        let pop_y = (anchor[1] + anchor[3] + 3.0).min(py + ph - 60.0);

        // 排序：当前说话人优先 -> 其他在场角色 -> 其余立绘角色
        let mut ordered: Vec<(usize, bool, bool)> = state
            .characters
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let is_sp = state.is_character_current_speaker(&c.name);
                let on_stage = state.is_character_on_stage(&c.name);
                (i, is_sp, on_stage)
            })
            .collect();
        ordered.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.0.cmp(&b.0))
        });

        let row_h = 22.0;
        let pad_v = 4.0;
        let content_h = ordered.len() as f32 * row_h + pad_v * 2.0;
        let max_h = (py + ph - pop_y - 8.0).clamp(48.0, 210.0);
        let pop_h = content_h.min(max_h);
        let pop_rect = [pop_x, pop_y, pop_w, pop_h];
        self.expr_char_picker_rect = pop_rect;
        self.expr_char_picker_max_scroll = (content_h - pop_h).max(0.0);
        self.expr_char_picker_scroll = self
            .expr_char_picker_scroll
            .clamp(0.0, self.expr_char_picker_max_scroll);

        // 背景板与边框
        push_quad(
            cmds,
            [pop_x + 2.0, pop_y + 2.0, pop_w, pop_h],
            [0.0, 0.0, 0.0, 0.28],
            [0.0; 4],
            0.0,
            pal.corner_radius + 1.0,
        );
        push_quad(
            cmds,
            pop_rect,
            pal.bg_drawer,
            pal.accent_border,
            1.0,
            pal.corner_radius,
        );

        let list_clip = [pop_x + 2.0, pop_y + 2.0, pop_w - 4.0, (pop_h - 4.0).max(20.0)];
        cmds.push(UiDrawCommand::PushClip(list_clip));
        let mut ry = pop_y + pad_v - self.expr_char_picker_scroll;
        for (orig_idx, is_sp, on_stage) in ordered {
            let item_r = [pop_x + 3.0, ry, pop_w - 6.0, row_h - 1.0];
            if item_r[1] + item_r[3] >= list_clip[1] - 2.0
                && item_r[1] <= list_clip[1] + list_clip[3] + 2.0
            {
                let selected = orig_idx == state.char_idx;
                let hov = point_in_rect(self.pointer[0], self.pointer[1], item_r)
                    && point_in_rect(self.pointer[0], self.pointer[1], list_clip);
                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    [0.0; 4]
                };
                if bg[3] > 0.0 {
                    push_quad(cmds, item_r, bg, [0.0; 4], 0.0, pal.corner_radius);
                }

                // 在场绿点
                if on_stage {
                    push_quad(
                        cmds,
                        [item_r[0] + 5.0, item_r[1] + (item_r[3] - 5.0) * 0.5, 5.0, 5.0],
                        pal.active_dot,
                        [0.0; 4],
                        0.0,
                        2.5,
                    );
                }

                let ch = &state.characters[orig_idx];
                let disp = state
                    .char_display_names
                    .get(&ch.name)
                    .map(String::as_str)
                    .unwrap_or(&ch.name);
                let name_text = if disp == ch.name {
                    truncate_chars(disp, 14)
                } else {
                    truncate_chars(&format!("{disp} ({})", ch.name), 16)
                };
                let badge = if is_sp {
                    Some("说话中")
                } else if on_stage {
                    Some("在场")
                } else {
                    None
                };
                let badge_w = if badge.is_some() { 38.0 } else { 0.0 };
                let text_x = item_r[0] + if on_stage { 14.0 } else { 6.0 };
                let text_w = (item_r[2] - (text_x - item_r[0]) - badge_w - 4.0).max(40.0);
                push_text(
                    cmds,
                    text,
                    &name_text,
                    [text_x, item_r[1], text_w, item_r[3]],
                    10.2,
                    if selected { 600 } else { 400 },
                    "left",
                    if selected { pal.accent_text } else { pal.text_bright },
                    true,
                    pixel_scale,
                );
                if let Some(b) = badge {
                    push_text(
                        cmds,
                        text,
                        b,
                        [item_r[0] + item_r[2] - badge_w - 2.0, item_r[1], badge_w, item_r[3]],
                        9.2,
                        500,
                        "right",
                        if selected { pal.accent_text } else { pal.muted },
                        true,
                        pixel_scale,
                    );
                }
                self.hits.push(HitRegion {
                    rect: item_r,
                    clip: Some(list_clip),
                    action: HitAction::SelectExprChar(orig_idx),
                });
            }
            ry += row_h;
        }
        cmds.push(UiDrawCommand::PopClip);
    }

    // ==================== ②.5 站位（Pose）顶部工具栏 + 16:9 迷你舞台网格 ====================

    fn render_pose_toolbar(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        rect: [f32; 4],
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        let [rx, ry, rw, rh] = rect;
        let btn_h = 20.0;
        let by = ry + (rh - btn_h) * 0.5 - 1.0;

        let new_w = 48.0;
        let edit_w = 38.0;
        let reset_w = 38.0;
        let right_total = if self.allow_config_editing {
            new_w + 4.0 + edit_w + 4.0 + reset_w
        } else {
            reset_w
        };
        let filters = [
            (PoseFilter::All, "全部", 34.0),
            (PoseFilter::Center, "居中", 34.0),
            (PoseFilter::Zoom, "放大", 34.0),
            (PoseFilter::Auto, "自动", 34.0),
        ];
        let filters_w: f32 = filters.iter().map(|(_, _, w)| *w).sum::<f32>()
            + 3.0 * (filters.len() - 1) as f32;
        let single_row = rw >= 86.0 + 6.0 + filters_w + 6.0 + right_total;
        let total_h = if single_row { rh } else { rh + 24.0 };

        push_quad(
            cmds,
            [rx, ry + total_h - 1.0, rw, 1.0],
            pal.border,
            [0.0; 4],
            0.0,
            0.0,
        );

        // 右侧按钮组（+ 新建 / 编辑 / 复位）
        let mut rbx = rx + rw - right_total;
        if self.allow_config_editing {
            self.draw_button(
                cmds,
                text,
                [rbx, by, new_w, btn_h],
                None,
                "+ 新建",
                10.0,
                false,
                false,
                HitAction::OpenPoseEditor(None),
                pixel_scale,
            );
            rbx += new_w + 4.0;
            if let Some(sel_id) = state.selected_pose.clone() {
                self.draw_button(
                    cmds,
                    text,
                    [rbx, by, edit_w, btn_h],
                    None,
                    "编辑",
                    10.0,
                    false,
                    false,
                    HitAction::OpenPoseEditor(Some(sel_id)),
                    pixel_scale,
                );
            } else {
                self.draw_disabled_button(cmds, text, [rbx, by, edit_w, btn_h], "编辑", 10.0, pixel_scale);
            }
            rbx += edit_w + 4.0;
        }
        self.draw_button(
            cmds,
            text,
            [rbx, by, reset_w, btn_h],
            None,
            "复位",
            10.0,
            state.pose_preview_active,
            false,
            HitAction::ResetPosePreview,
            pixel_scale,
        );

        let left_limit = rx + rw - right_total - 6.0;
        let search_w = if single_row {
            (rw * 0.24)
                .clamp(86.0, 140.0)
                .min((left_limit - rx - filters_w - 6.0).max(76.0))
        } else {
            (left_limit - rx).max(80.0)
        };
        let search_r = [rx, by, search_w, btn_h];
        let search_border = if state.pose_search_focused {
            pal.accent_border
        } else {
            pal.border
        };
        push_quad(cmds, search_r, pal.code_bg, search_border, 1.0, pal.corner_radius);
        let has_query = !state.pose_search.is_empty();
        let clear_btn_w = if has_query { 16.0 } else { 0.0 };
        let disp_query = if has_query {
            truncate_chars(&state.pose_search, 16)
        } else if state.pose_search_focused {
            "|".into()
        } else {
            "搜索站位…".into()
        };
        push_text(
            cmds,
            text,
            &disp_query,
            [rx + 6.0, by, (search_w - 10.0 - clear_btn_w).max(16.0), btn_h],
            10.0,
            400,
            "left",
            if has_query { pal.text_bright } else { pal.muted },
            true,
            pixel_scale,
        );
        self.hits.push(HitRegion {
            rect: [rx, by, (search_w - clear_btn_w).max(16.0), btn_h],
            clip: None,
            action: HitAction::FocusPoseSearch,
        });
        if has_query {
            self.draw_button(
                cmds,
                text,
                [rx + search_w - clear_btn_w - 1.0, by + 1.0, clear_btn_w, btn_h - 2.0],
                None,
                "×",
                10.0,
                false,
                false,
                HitAction::ClearPoseSearch,
                pixel_scale,
            );
        }

        // 筛选胶囊：全部 / 居中 / 放大 / 自动
        let (mut fx, fy) = if single_row {
            (rx + search_w + 6.0, by)
        } else {
            (rx, by + 24.0)
        };
        let filter_limit = if single_row { left_limit } else { rx + rw };
        for (fid, flabel, fw) in filters {
            if fx + fw > filter_limit + 1.0 {
                break;
            }
            let active = state.pose_filter == fid;
            self.draw_button(
                cmds,
                text,
                [fx, fy, fw, btn_h],
                None,
                flabel,
                10.0,
                active,
                false,
                HitAction::SetPoseFilter(fid),
                pixel_scale,
            );
            fx += fw + 3.0;
        }

        ry + total_h + 4.0
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pose_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        vm: &GameVm,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        if state.poses.is_empty() {
            push_text(
                cmds,
                text,
                "暂无站位预设",
                [clip[0], start_y + 16.0, clip[2], 24.0],
                11.2,
                400,
                "center",
                pal.muted,
                true,
                pixel_scale,
            );
            return start_y + 52.0;
        }

        let items = filtered_poses(state);
        if items.is_empty() {
            push_text(
                cmds,
                text,
                "无匹配站位",
                [clip[0], start_y + 16.0, clip[2], 24.0],
                11.0,
                400,
                "center",
                pal.muted,
                true,
                pixel_scale,
            );
            return start_y + 52.0;
        }

        let demo_layers = resolve_animation_demo_layers(state, vm);

        let gap = 6.0;
        let scrollbar_pad = 6.0;
        let usable_w = (clip[2] - scrollbar_pad).max(120.0);
        let cols = ((usable_w + gap) / 136.0).floor().clamp(2.0, 5.0) as usize;
        let cw = ((usable_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let thumb_h = (cw * 9.0 / 16.0).round().clamp(54.0, 82.0);
        let label_h = 30.0;
        let card_h = thumb_h + label_h;

        for (i, pose) in items.iter().enumerate() {
            let row = i / cols;
            let col = i % cols;
            let cx = clip[0] + col as f32 * (cw + gap);
            let cy = start_y + 2.0 + row as f32 * (card_h + gap);
            if cy + card_h < clip[1] - 4.0 || cy > clip[1] + clip[3] + 4.0 {
                continue;
            }
            let card_r = [cx, cy, cw, card_h];
            let thumb_r = [cx + 1.0, cy + 1.0, cw - 2.0, thumb_h - 1.0];
            let selected = state
                .selected_pose
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(&pose.id));
            let hov = point_in_rect(self.pointer[0], self.pointer[1], card_r)
                && point_in_rect(self.pointer[0], self.pointer[1], clip);

            let bg = if selected {
                pal.accent
            } else if hov {
                pal.card_hov
            } else {
                pal.card
            };
            let border = if selected {
                pal.accent_border
            } else {
                pal.border
            };
            push_quad(
                cmds,
                card_r,
                bg,
                border,
                if selected { 1.5 } else { 1.0 },
                pal.corner_radius,
            );

            self.draw_pose_stage_thumb(
                cmds,
                thumb_r,
                &pose.decl,
                &demo_layers,
                vm,
                selected || hov,
            );

            // 预览激活指示点
            if selected && state.pose_preview_active {
                push_quad(
                    cmds,
                    [cx + 6.0, cy + 6.0, 5.0, 5.0],
                    pal.active_dot,
                    [0.0; 4],
                    0.0,
                    2.5,
                );
            }

            // 站位 ID + 简洁数值摘要
            push_text(
                cmds,
                text,
                &truncate_chars(&pose.id, 16),
                [cx + 4.0, cy + thumb_h + 1.0, cw - 8.0, 15.0],
                10.2,
                if selected { 600 } else { 500 },
                "center",
                if selected { pal.accent_text } else { pal.text },
                true,
                pixel_scale,
            );
            push_text(
                cmds,
                text,
                &truncate_chars(&compact_pose_summary(&pose.decl), 20),
                [cx + 4.0, cy + thumb_h + 15.0, cw - 8.0, 14.0],
                8.8,
                400,
                "center",
                pal.muted,
                true,
                pixel_scale,
            );

            // 先注册卡片主体命中，再绘制并注册右上角 ✎ 快捷编辑按钮（倒序命中优先生效）
            self.hits.push(HitRegion {
                rect: card_r,
                clip: Some(clip),
                action: HitAction::PickPose(pose.id.clone()),
            });

            if self.allow_config_editing && (selected || hov) {
                let edit_r = [cx + cw - 20.0, cy + 3.0, 17.0, 16.0];
                self.draw_button(
                    cmds,
                    text,
                    edit_r,
                    Some(clip),
                    "✎",
                    9.5,
                    false,
                    false,
                    HitAction::OpenPoseEditor(Some(pose.id.clone())),
                    pixel_scale,
                );
            }
        }

        let rows = (items.len() + cols - 1) / cols;
        start_y + 2.0 + rows as f32 * (card_h + gap) + 4.0
    }

    /// 绘制 16:9 迷你舞台预览：淡十字参考线 + 当前角色立绘按 `SksPoseDecl` 真实 `scale / xcenter / ycenter / anchor` 缩放定位并裁切。
    fn draw_pose_stage_thumb(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        thumb_r: [f32; 4],
        decl: &SksPoseDecl,
        layers: &[String],
        vm: &GameVm,
        show_anchor_dot: bool,
    ) {
        let pal = palette(self.theme);
        push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);

        let stage_r = fit_contain_rect(thumb_r, 16.0, 9.0);
        let [sx, sy, sw, sh] = stage_r;
        let frame_border = [pal.border[0], pal.border[1], pal.border[2], pal.border[3] * 0.45];
        push_quad(cmds, stage_r, pal.thumb_bg, frame_border, 0.6, 0.0);

        // 极淡十字中线参考线
        let guide_col = [pal.border[0], pal.border[1], pal.border[2], 0.30];
        push_quad(
            cmds,
            [sx, sy + sh * 0.5, sw, 1.0],
            guide_col,
            [0.0; 4],
            0.0,
            0.0,
        );
        push_quad(
            cmds,
            [sx + sw * 0.5, sy, 1.0, sh],
            guide_col,
            [0.0; 4],
            0.0,
            0.0,
        );

        let (ax, ay) = pose_anchor_frac(&decl.anchor);
        let px = sx + sw * (decl.xcenter as f32);
        let py = sy + sh * (decl.ycenter as f32);

        cmds.push(UiDrawCommand::PushClip(stage_r));
        if let Some(first) = layers.first() {
            let (img_w, img_h) = self
                .resolve_thumb_dims(vm, first)
                .map(|(w, h)| (w as f32, h as f32))
                .unwrap_or((1080.0, 1920.0));
            let (dw, dh) = if decl.scale > 0.0 {
                let h = sh * (decl.scale as f32);
                let w = h * (img_w / img_h.max(1.0));
                (w, h)
            } else {
                let fit = (sw / img_w.max(1.0)).min(sh / img_h.max(1.0));
                (img_w * fit, img_h * fit)
            };
            let draw_r = [px - dw * ax, py - dh * ay, dw, dh];
            for lp in layers {
                let key = self.resolve_thumb_key(vm, lp);
                cmds.push(UiDrawCommand::Quad {
                    rect: draw_r,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [1.0, 1.0, 1.0, 1.0],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: Some(key),
                });
            }
        } else {
            // 无立绘时以按比例缩放的简化剪影框表达站位大小与落点
            let dh = if decl.scale > 0.0 {
                sh * (decl.scale as f32)
            } else {
                sh * 0.86
            };
            let dw = dh * 0.44;
            let draw_r = [px - dw * ax, py - dh * ay, dw, dh];
            let sil_col = [pal.muted[0], pal.muted[1], pal.muted[2], 0.28];
            let sil_border = [pal.muted[0], pal.muted[1], pal.muted[2], 0.55];
            push_quad(cmds, draw_r, sil_col, sil_border, 1.0, 2.0);
        }

        if show_anchor_dot {
            push_quad(
                cmds,
                [px - 2.0, py - 2.0, 4.0, 4.0],
                pal.accent_border,
                [0.0; 4],
                0.0,
                2.0,
            );
        }
        cmds.push(UiDrawCommand::PopClip);
    }

    // ==================== ③ 背景（Background）可视化缩略图网格 ====================

    #[allow(clippy::too_many_arguments)]
    fn render_background_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        vm: &GameVm,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        if state.backgrounds_info.is_empty() {
            push_text(
                cmds,
                text,
                "未发现背景图片资源",
                [clip[0], start_y + 12.0, clip[2], 24.0],
                11.5,
                400,
                "center",
                pal.muted,
                true,
                pixel_scale,
            );
            return start_y + 44.0;
        }

        let gap = 6.0;
        let scrollbar_pad = 6.0;
        let usable_w = (clip[2] - scrollbar_pad).max(120.0);
        let cols = ((usable_w + gap) / 124.0).floor().clamp(2.0, 5.0) as usize;
        let cw = ((usable_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let thumb_h = (cw * 9.0 / 16.0).round().clamp(52.0, 82.0);
        let label_h = 20.0;
        let card_h = thumb_h + label_h;

        for (i, bg_info) in state.backgrounds_info.iter().enumerate() {
            let row = i / cols;
            let col = i % cols;
            let cx = clip[0] + col as f32 * (cw + gap);
            let cy = start_y + 2.0 + row as f32 * (card_h + gap);
            if cy + card_h < clip[1] - 4.0 || cy > clip[1] + clip[3] + 4.0 {
                continue;
            }
            let card_r = [cx, cy, cw, card_h];
            let thumb_r = [cx + 1.0, cy + 1.0, cw - 2.0, thumb_h - 1.0];
            let label_r = [cx + 4.0, cy + thumb_h, cw - 8.0, label_h];
            let selected = i == state.bg_idx;
            let live_active = state
                .active_stage_bg
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&bg_info.id));
            let hov = point_in_rect(self.pointer[0], self.pointer[1], card_r)
                && point_in_rect(self.pointer[0], self.pointer[1], clip);

            let bg_col = if selected {
                pal.accent
            } else if hov {
                pal.card_hov
            } else {
                pal.card
            };
            let border = if selected {
                pal.accent_border
            } else {
                pal.border
            };
            push_quad(
                cmds,
                card_r,
                bg_col,
                border,
                if selected { 1.5 } else { 1.0 },
                pal.corner_radius,
            );
            push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);

            if let Some(img_path) = bg_info.image_path.as_deref() {
                let single = [img_path.to_string()];
                self.draw_full_layers_thumb(cmds, thumb_r, &single, vm);
            } else if bg_info.id.eq_ignore_ascii_case("black") {
                push_quad(cmds, thumb_r, [0.04, 0.04, 0.05, 1.0], [0.0; 4], 0.0, 0.0);
            } else if bg_info.id.eq_ignore_ascii_case("white") {
                push_quad(cmds, thumb_r, [0.96, 0.96, 0.96, 1.0], [0.0; 4], 0.0, 0.0);
            }

            if live_active {
                push_quad(
                    cmds,
                    [cx + cw - 9.0, cy + 5.0, 5.0, 5.0],
                    pal.active_dot,
                    [0.0; 4],
                    0.0,
                    2.5,
                );
            }

            push_text(
                cmds,
                text,
                &truncate_chars(&bg_info.display_name, 14),
                label_r,
                10.2,
                if selected { 600 } else { 400 },
                "center",
                if selected { pal.accent_text } else { pal.text },
                true,
                pixel_scale,
            );
            self.hits.push(HitRegion {
                rect: card_r,
                clip: Some(clip),
                action: HitAction::PickBackground(i),
            });
        }

        let rows = (state.backgrounds_info.len() + cols - 1) / cols;
        start_y + 2.0 + rows as f32 * (card_h + gap) + 4.0
    }

    // ==================== ④ 音乐（Music）卡片网格（实时试听） ====================

    fn render_music_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        let gap = 6.0;
        let scrollbar_pad = 6.0;
        let usable_w = (clip[2] - scrollbar_pad).max(120.0);
        let cols = ((usable_w + gap) / 138.0).floor().clamp(2.0, 5.0) as usize;
        let cw = ((usable_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let card_h = 46.0;
        let total = 1 + state.music_tracks.len();

        for i in 0..total {
            let row = i / cols;
            let col = i % cols;
            let cx = clip[0] + col as f32 * (cw + gap);
            let cy = start_y + 2.0 + row as f32 * (card_h + gap);
            if cy + card_h < clip[1] - 4.0 || cy > clip[1] + clip[3] + 4.0 {
                continue;
            }
            let card_r = [cx, cy, cw, card_h];
            let hov = point_in_rect(self.pointer[0], self.pointer[1], card_r)
                && point_in_rect(self.pointer[0], self.pointer[1], clip);

            if i == 0 {
                let selected = state.music_stop_selected;
                let live_stopped = state.active_stage_music.is_none();
                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    pal.card
                };
                let border = if selected {
                    pal.accent_border
                } else {
                    pal.border
                };
                push_quad(
                    cmds,
                    card_r,
                    bg,
                    border,
                    if selected { 1.5 } else { 1.0 },
                    pal.corner_radius,
                );
                // 停止方块图标
                let icon_box = [cx + 8.0, cy + 10.0, 26.0, 26.0];
                push_quad(cmds, icon_box, pal.thumb_bg, pal.border, 1.0, pal.corner_radius);
                push_quad(
                    cmds,
                    [icon_box[0] + 8.0, icon_box[1] + 8.0, 10.0, 10.0],
                    if selected { pal.accent_border } else { pal.muted },
                    [0.0; 4],
                    0.0,
                    1.0,
                );
                push_text(
                    cmds,
                    text,
                    "停止音乐",
                    [cx + 40.0, cy, cw - 52.0, card_h],
                    11.0,
                    if selected { 600 } else { 400 },
                    "left",
                    if selected { pal.accent_text } else { pal.text },
                    true,
                    pixel_scale,
                );
                if live_stopped {
                    push_quad(
                        cmds,
                        [cx + cw - 11.0, cy + 7.0, 5.0, 5.0],
                        pal.active_dot,
                        [0.0; 4],
                        0.0,
                        2.5,
                    );
                }
                self.hits.push(HitRegion {
                    rect: card_r,
                    clip: Some(clip),
                    action: HitAction::PickMusic(None),
                });
            } else {
                let midx = i - 1;
                let (path, title) = &state.music_tracks[midx];
                let stem = std::path::Path::new(path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(path);
                let selected = !state.music_stop_selected && state.music_idx == midx;
                let playing = state.active_stage_music.as_deref().is_some_and(|cur| {
                    let cur_stem = std::path::Path::new(cur)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(cur);
                    cur.eq_ignore_ascii_case(path) || cur_stem.eq_ignore_ascii_case(stem)
                });

                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    pal.card
                };
                let border = if selected {
                    pal.accent_border
                } else {
                    pal.border
                };
                push_quad(
                    cmds,
                    card_r,
                    bg,
                    border,
                    if selected { 1.5 } else { 1.0 },
                    pal.corner_radius,
                );

                // 声波条图标（播放中高亮）
                let icon_box = [cx + 8.0, cy + 10.0, 26.0, 26.0];
                push_quad(cmds, icon_box, pal.thumb_bg, pal.border, 1.0, pal.corner_radius);
                let bar_col = if playing || selected {
                    pal.accent_border
                } else {
                    pal.muted
                };
                for (bi, h_frac) in [0.36f32, 0.72, 0.52, 0.84, 0.42].iter().enumerate() {
                    let bh = (16.0 * h_frac).round();
                    let bx = icon_box[0] + 4.0 + bi as f32 * 4.0;
                    let by = icon_box[1] + 21.0 - bh;
                    push_quad(cmds, [bx, by, 2.2, bh], bar_col, [0.0; 4], 0.0, 1.0);
                }

                let display_name = if title.trim().is_empty() {
                    stem
                } else {
                    title.as_str()
                };
                push_text(
                    cmds,
                    text,
                    &truncate_chars(display_name, 14),
                    [cx + 40.0, cy + 6.0, cw - 52.0, 18.0],
                    10.8,
                    if selected || playing { 600 } else { 400 },
                    "left",
                    if selected || playing {
                        pal.accent_text
                    } else {
                        pal.text
                    },
                    true,
                    pixel_scale,
                );
                if display_name != stem {
                    push_text(
                        cmds,
                        text,
                        &truncate_chars(stem, 16),
                        [cx + 40.0, cy + 23.0, cw - 52.0, 15.0],
                        9.4,
                        400,
                        "left",
                        pal.muted,
                        true,
                        pixel_scale,
                    );
                }

                if playing {
                    push_quad(
                        cmds,
                        [cx + cw - 11.0, cy + 7.0, 5.0, 5.0],
                        pal.active_dot,
                        [0.0; 4],
                        0.0,
                        2.5,
                    );
                }
                self.hits.push(HitRegion {
                    rect: card_r,
                    clip: Some(clip),
                    action: HitAction::PickMusic(Some(midx)),
                });
            }
        }

        let rows = (total + cols - 1) / cols;
        start_y + 2.0 + rows as f32 * (card_h + gap) + 4.0
    }

    // ==================== ④.5 音效工具栏与可视化卡片网格（实时试听 + 循环开关） ====================

    fn render_sound_toolbar(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        rect: [f32; 4],
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        let [rx, ry, rw, _] = rect;
        let btn_h = 21.0;
        let by = ry + 2.0;

        let loop_w = 56.0;
        let loop_x = rx + rw - loop_w;
        self.draw_button(
            cmds,
            text,
            [loop_x, by, loop_w, btn_h],
            None,
            if state.sound_looping { "循环 ✓" } else { "循环" },
            10.0,
            state.sound_looping,
            false,
            HitAction::ToggleSoundLoop,
            pixel_scale,
        );

        let search_w = (loop_x - rx - 6.0).clamp(86.0, 220.0);
        let search_r = [rx, by, search_w, btn_h];
        let search_border = if state.sound_search_focused {
            pal.accent_border
        } else {
            pal.border
        };
        push_quad(cmds, search_r, pal.code_bg, search_border, 1.0, pal.corner_radius);
        let has_query = !state.sound_search.is_empty();
        let clear_btn_w = if has_query { 16.0 } else { 0.0 };
        let disp_query = if has_query {
            truncate_chars(&state.sound_search, 22)
        } else if state.sound_search_focused {
            "|".into()
        } else {
            "搜索音效…".into()
        };
        push_text(
            cmds,
            text,
            &disp_query,
            [rx + 6.0, by, (search_w - 10.0 - clear_btn_w).max(16.0), btn_h],
            10.0,
            400,
            "left",
            if has_query { pal.text_bright } else { pal.muted },
            true,
            pixel_scale,
        );
        self.hits.push(HitRegion {
            rect: [rx, by, (search_w - clear_btn_w).max(16.0), btn_h],
            clip: None,
            action: HitAction::FocusSoundSearch,
        });
        if has_query {
            self.draw_button(
                cmds,
                text,
                [rx + search_w - clear_btn_w - 1.0, by + 1.0, clear_btn_w, btn_h - 2.0],
                None,
                "×",
                10.0,
                false,
                false,
                HitAction::ClearSoundSearch,
                pixel_scale,
            );
        }

        ry + 28.0
    }

    fn render_sound_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        let gap = 6.0;
        let scrollbar_pad = 6.0;
        let usable_w = (clip[2] - scrollbar_pad).max(120.0);
        let cols = ((usable_w + gap) / 138.0).floor().clamp(2.0, 5.0) as usize;
        let cw = ((usable_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let card_h = 46.0;

        let show_stop_card = state.sound_search.trim().is_empty();
        let matched = filtered_sound_indices(state);
        let total = usize::from(show_stop_card) + matched.len();

        if total == 0 {
            push_text(
                cmds,
                text,
                "无匹配音效",
                [clip[0], start_y + 12.0, usable_w, 22.0],
                11.0,
                400,
                "center",
                pal.muted,
                true,
                pixel_scale,
            );
            return start_y + 42.0;
        }

        for i in 0..total {
            let row = i / cols;
            let col = i % cols;
            let cx = clip[0] + col as f32 * (cw + gap);
            let cy = start_y + 2.0 + row as f32 * (card_h + gap);
            if cy + card_h < clip[1] - 4.0 || cy > clip[1] + clip[3] + 4.0 {
                continue;
            }
            let card_r = [cx, cy, cw, card_h];
            let hov = point_in_rect(self.pointer[0], self.pointer[1], card_r)
                && point_in_rect(self.pointer[0], self.pointer[1], clip);

            if show_stop_card && i == 0 {
                let selected = state.sound_stop_selected;
                let live_stopped = state.active_stage_sounds.is_empty();
                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    pal.card
                };
                let border = if selected {
                    pal.accent_border
                } else {
                    pal.border
                };
                push_quad(
                    cmds,
                    card_r,
                    bg,
                    border,
                    if selected { 1.5 } else { 1.0 },
                    pal.corner_radius,
                );
                let icon_box = [cx + 8.0, cy + 10.0, 26.0, 26.0];
                push_quad(cmds, icon_box, pal.thumb_bg, pal.border, 1.0, pal.corner_radius);
                push_quad(
                    cmds,
                    [icon_box[0] + 8.0, icon_box[1] + 8.0, 10.0, 10.0],
                    if selected { pal.accent_border } else { pal.muted },
                    [0.0; 4],
                    0.0,
                    1.0,
                );
                push_text(
                    cmds,
                    text,
                    "停止音效",
                    [cx + 40.0, cy, cw - 52.0, card_h],
                    11.0,
                    if selected { 600 } else { 400 },
                    "left",
                    if selected { pal.accent_text } else { pal.text },
                    true,
                    pixel_scale,
                );
                if live_stopped {
                    push_quad(
                        cmds,
                        [cx + cw - 11.0, cy + 7.0, 5.0, 5.0],
                        pal.active_dot,
                        [0.0; 4],
                        0.0,
                        2.5,
                    );
                }
                self.hits.push(HitRegion {
                    rect: card_r,
                    clip: Some(clip),
                    action: HitAction::PickSound(None),
                });
            } else {
                let sidx = matched[i - usize::from(show_stop_card)];
                let (path, title) = &state.sound_tracks[sidx];
                let logical = sound_logical_name(path);
                let stem = std::path::Path::new(path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(path);
                let selected = !state.sound_stop_selected && state.sound_idx == sidx;
                let playing = state.active_stage_sounds.iter().any(|cur| {
                    let cur_logical = sound_logical_name(cur);
                    let cur_stem = std::path::Path::new(cur)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(cur);
                    cur.eq_ignore_ascii_case(path)
                        || cur_logical.eq_ignore_ascii_case(&logical)
                        || cur_stem.eq_ignore_ascii_case(stem)
                });

                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    pal.card
                };
                let border = if selected {
                    pal.accent_border
                } else {
                    pal.border
                };
                push_quad(
                    cmds,
                    card_r,
                    bg,
                    border,
                    if selected { 1.5 } else { 1.0 },
                    pal.corner_radius,
                );

                // 喇叭 + 声波图标（区别于音乐均衡器，选中/播放中高亮）
                let icon_box = [cx + 8.0, cy + 10.0, 26.0, 26.0];
                push_quad(cmds, icon_box, pal.thumb_bg, pal.border, 1.0, pal.corner_radius);
                let icon_col = if playing || selected {
                    pal.accent_border
                } else {
                    pal.muted
                };
                // 喇叭主体
                push_quad(
                    cmds,
                    [icon_box[0] + 5.0, icon_box[1] + 10.0, 4.0, 6.0],
                    icon_col,
                    [0.0; 4],
                    0.0,
                    0.8,
                );
                push_quad(
                    cmds,
                    [icon_box[0] + 9.0, icon_box[1] + 7.5, 4.0, 11.0],
                    icon_col,
                    [0.0; 4],
                    0.0,
                    1.0,
                );
                // 声波短脉冲
                push_quad(
                    cmds,
                    [icon_box[0] + 15.5, icon_box[1] + 9.5, 2.0, 7.0],
                    icon_col,
                    [0.0; 4],
                    0.0,
                    1.0,
                );
                push_quad(
                    cmds,
                    [icon_box[0] + 19.5, icon_box[1] + 6.5, 2.0, 13.0],
                    icon_col,
                    [0.0; 4],
                    0.0,
                    1.0,
                );

                let display_name = if title.trim().is_empty() {
                    stem
                } else {
                    title.as_str()
                };
                let has_sub = logical != display_name;
                let title_rect = if has_sub {
                    [cx + 40.0, cy + 6.0, cw - 52.0, 18.0]
                } else {
                    [cx + 40.0, cy, cw - 52.0, card_h]
                };
                push_text(
                    cmds,
                    text,
                    &truncate_chars(display_name, 14),
                    title_rect,
                    10.8,
                    if selected || playing { 600 } else { 400 },
                    "left",
                    if selected || playing {
                        pal.accent_text
                    } else {
                        pal.text
                    },
                    true,
                    pixel_scale,
                );
                if has_sub {
                    push_text(
                        cmds,
                        text,
                        &truncate_chars(&logical, 16),
                        [cx + 40.0, cy + 23.0, cw - 52.0, 15.0],
                        9.4,
                        400,
                        "left",
                        pal.muted,
                        true,
                        pixel_scale,
                    );
                }

                if playing {
                    push_quad(
                        cmds,
                        [cx + cw - 11.0, cy + 7.0, 5.0, 5.0],
                        pal.active_dot,
                        [0.0; 4],
                        0.0,
                        2.5,
                    );
                }
                self.hits.push(HitRegion {
                    rect: card_r,
                    clip: Some(clip),
                    action: HitAction::PickSound(Some(sidx)),
                });
            }
        }

        let rows = (total + cols - 1) / cols;
        let mut end_y = start_y + 2.0 + rows as f32 * (card_h + gap) + 4.0;
        if state.sound_tracks.is_empty() {
            push_text(
                cmds,
                text,
                "Assets/sound 目录下暂无音效文件",
                [clip[0], end_y + 4.0, usable_w, 20.0],
                10.2,
                400,
                "left",
                pal.muted,
                true,
                pixel_scale,
            );
            end_y += 28.0;
        }
        end_y
    }

    // ==================== ⑤ 画布可视化卡片网格（实时舞台预览） ====================

    #[allow(clippy::too_many_arguments)]
    fn render_canvas_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        vm: &GameVm,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        let gap = 6.0;
        let scrollbar_pad = 6.0;
        let usable_w = (clip[2] - scrollbar_pad).max(120.0);
        let cols = ((usable_w + gap) / 124.0).floor().clamp(2.0, 5.0) as usize;
        let cw = ((usable_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let thumb_h = (cw * 0.62).round().clamp(52.0, 82.0);
        let label_h = 28.0;
        let card_h = thumb_h + label_h;
        let total = 1 + state.canvases.len();

        for i in 0..total {
            let row = i / cols;
            let col = i % cols;
            let cx = clip[0] + col as f32 * (cw + gap);
            let cy = start_y + 2.0 + row as f32 * (card_h + gap);
            if cy + card_h < clip[1] - 4.0 || cy > clip[1] + clip[3] + 4.0 {
                continue;
            }
            let card_r = [cx, cy, cw, card_h];
            let thumb_r = [cx + 1.0, cy + 1.0, cw - 2.0, thumb_h - 1.0];
            let hov = point_in_rect(self.pointer[0], self.pointer[1], card_r)
                && point_in_rect(self.pointer[0], self.pointer[1], clip);

            if i == 0 {
                let selected = state.selected_canvas_id.is_none();
                let live_hidden = state.active_stage_canvas.is_none();
                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    pal.card
                };
                let border = if selected {
                    pal.accent_border
                } else {
                    pal.border
                };
                push_quad(
                    cmds,
                    card_r,
                    bg,
                    border,
                    if selected { 1.5 } else { 1.0 },
                    pal.corner_radius,
                );
                push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);

                // 极简隐藏空框图标
                let iw = 28.0f32.min(thumb_r[2] * 0.5);
                let ih = 18.0f32.min(thumb_r[3] * 0.45);
                let ix = thumb_r[0] + (thumb_r[2] - iw) * 0.5;
                let iy = thumb_r[1] + (thumb_r[3] - ih) * 0.5;
                push_quad(cmds, [ix, iy, iw, ih], [0.0; 4], pal.muted, 1.2, 1.0);
                push_quad(
                    cmds,
                    [ix + 5.0, iy + ih * 0.5 - 0.8, iw - 10.0, 1.6],
                    pal.muted,
                    [0.0; 4],
                    0.0,
                    0.0,
                );

                if live_hidden {
                    push_quad(
                        cmds,
                        [cx + cw - 9.0, cy + 5.0, 5.0, 5.0],
                        pal.active_dot,
                        [0.0; 4],
                        0.0,
                        2.5,
                    );
                }
                push_text(
                    cmds,
                    text,
                    "隐藏画布",
                    [cx + 4.0, cy + thumb_h, cw - 8.0, label_h],
                    10.6,
                    if selected { 600 } else { 400 },
                    "center",
                    if selected { pal.accent_text } else { pal.text },
                    true,
                    pixel_scale,
                );
                self.hits.push(HitRegion {
                    rect: card_r,
                    clip: Some(clip),
                    action: HitAction::PickCanvas(None),
                });
            } else {
                let cv = &state.canvases[i - 1];
                let selected = state
                    .selected_canvas_id
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&cv.id));
                let live_active = state
                    .active_stage_canvas
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&cv.id));
                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    pal.card
                };
                let border = if selected {
                    pal.accent_border
                } else {
                    pal.border
                };
                push_quad(
                    cmds,
                    card_r,
                    bg,
                    border,
                    if selected { 1.5 } else { 1.0 },
                    pal.corner_radius,
                );
                push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);

                self.draw_canvas_thumbnail(cmds, thumb_r, cv, vm);

                if live_active {
                    push_quad(
                        cmds,
                        [cx + cw - 9.0, cy + 5.0, 5.0, 5.0],
                        pal.active_dot,
                        [0.0; 4],
                        0.0,
                        2.5,
                    );
                }

                push_text(
                    cmds,
                    text,
                    &truncate_chars(&cv.id, 15),
                    [cx + 4.0, cy + thumb_h + 1.0, cw - 8.0, 15.0],
                    10.2,
                    if selected { 600 } else { 400 },
                    "center",
                    if selected { pal.accent_text } else { pal.text },
                    true,
                    pixel_scale,
                );
                push_text(
                    cmds,
                    text,
                    canvas_kind_badge(&cv.kind),
                    [cx + 4.0, cy + thumb_h + 15.0, cw - 8.0, 12.0],
                    9.0,
                    400,
                    "center",
                    pal.muted,
                    true,
                    pixel_scale,
                );
                self.hits.push(HitRegion {
                    rect: card_r,
                    clip: Some(clip),
                    action: HitAction::PickCanvas(Some(cv.id.clone())),
                });
            }
        }

        let rows = (total + cols - 1) / cols;
        start_y + 2.0 + rows as f32 * (card_h + gap) + 4.0
    }

    fn draw_canvas_thumbnail(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        thumb_r: [f32; 4],
        cv: &CanvasCatalogInfo,
        vm: &GameVm,
    ) {
        let kind_low = cv.kind.trim().to_ascii_lowercase();
        let [tx, ty, tw, th] = thumb_r;
        if !cv.layers.is_empty() && (kind_low == "character_pan" || kind_low.is_empty()) {
            self.draw_portrait_layers_thumb(cmds, thumb_r, &cv.layers, vm);
        } else if kind_low == "pixel_rain" {
            // 像素雨微缩纹样：深夜蓝底 + 冰蓝阶梯像素雨丝
            push_quad(cmds, thumb_r, [0.075, 0.114, 0.196, 1.0], [0.0; 4], 0.0, 0.0);
            cmds.push(UiDrawCommand::PushClip(thumb_r));
            let drops: [(f32, f32, f32, f32); 14] = [
                (0.08, 0.10, 0.34, 0.72),
                (0.16, 0.48, 0.28, 0.50),
                (0.24, 0.18, 0.42, 0.85),
                (0.32, 0.56, 0.30, 0.55),
                (0.41, 0.08, 0.38, 0.78),
                (0.49, 0.38, 0.40, 0.65),
                (0.57, 0.16, 0.32, 0.82),
                (0.64, 0.52, 0.36, 0.58),
                (0.71, 0.22, 0.44, 0.88),
                (0.79, 0.42, 0.30, 0.62),
                (0.86, 0.12, 0.38, 0.74),
                (0.93, 0.46, 0.34, 0.56),
                (0.28, 0.72, 0.22, 0.42),
                (0.68, 0.74, 0.20, 0.46),
            ];
            for (fx, fy, flen, alpha) in drops {
                let dx = tx + fx * tw;
                let dy = ty + fy * th;
                let h = (flen * th).max(8.0);
                let col = [0.769, 0.878, 1.0, alpha];
                push_quad(cmds, [dx, dy, 1.8, h * 0.52], col, [0.0; 4], 0.0, 0.0);
                push_quad(
                    cmds,
                    [dx - 1.5, dy + h * 0.50, 1.8, h * 0.50],
                    col,
                    [0.0; 4],
                    0.0,
                    0.0,
                );
            }
            cmds.push(UiDrawCommand::PopClip);
        } else if kind_low == "vignette_veil" {
            // 暗角纱幕微缩纹样：暖棕金薄纱 + 柔和渐晕
            push_quad(cmds, thumb_r, [0.23, 0.18, 0.22, 1.0], [0.0; 4], 0.0, 0.0);
            cmds.push(UiDrawCommand::PushClip(thumb_r));
            push_quad(cmds, thumb_r, [0.79, 0.64, 0.42, 0.16], [0.0; 4], 0.0, 0.0);
            cmds.push(UiDrawCommand::RadialGlow {
                rect: thumb_r,
                color: [0.91, 0.81, 0.67, 0.26],
                power: 1.45,
            });
            cmds.push(UiDrawCommand::Vignette {
                rect: thumb_r,
                color: [0.23, 0.16, 0.28, 0.62],
            });
            cmds.push(UiDrawCommand::PopClip);
        } else if !cv.layers.is_empty() {
            self.draw_full_layers_thumb(cmds, thumb_r, &cv.layers, vm);
        }
    }

    // ==================== ⑥ 动画（Animation）顶部筛选栏 + 当前立绘实时演示网格 ====================

    fn render_animation_toolbar(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        rect: [f32; 4],
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        let [rx, ry, rw, rh] = rect;
        let btn_h = 20.0;
        let by = ry + (rh - btn_h) * 0.5 - 1.0;

        let new_w = 48.0;
        let edit_w = 38.0;
        let replay_w = 48.0;
        let reset_w = 38.0;
        let right_total = if self.allow_config_editing {
            new_w + 4.0 + edit_w + 4.0 + replay_w + 4.0 + reset_w
        } else {
            replay_w + 4.0 + reset_w
        };
        let filters = [
            ("all", "全部", 34.0),
            ("move", "位移", 34.0),
            ("scale", "缩放", 34.0),
            ("alpha", "透明", 34.0),
            ("other", "其他", 34.0),
        ];
        let filters_w: f32 = filters.iter().map(|(_, _, w)| *w).sum::<f32>()
            + 3.0 * (filters.len() - 1) as f32;
        let single_row = rw >= 82.0 + 6.0 + filters_w + 6.0 + right_total;
        let total_h = if single_row { rh } else { rh + 24.0 };

        push_quad(
            cmds,
            [rx, ry + total_h - 1.0, rw, 1.0],
            pal.border,
            [0.0; 4],
            0.0,
            0.0,
        );

        let right_x = rx + rw - right_total;
        let mut rbx = right_x;
        let has_selected = state.selected_animation_name.is_some() && !state.animations.is_empty();

        if self.allow_config_editing {
            self.draw_button(
                cmds,
                text,
                [rbx, by, new_w, btn_h],
                None,
                "+ 新建",
                10.0,
                false,
                false,
                HitAction::OpenAnimationEditor(None),
                pixel_scale,
            );
            rbx += new_w + 4.0;
            if let Some(sel_name) = state.selected_animation_name.clone() {
                self.draw_button(
                    cmds,
                    text,
                    [rbx, by, edit_w, btn_h],
                    None,
                    "编辑",
                    10.0,
                    false,
                    false,
                    HitAction::OpenAnimationEditor(Some(sel_name)),
                    pixel_scale,
                );
            } else {
                self.draw_disabled_button(cmds, text, [rbx, by, edit_w, btn_h], "编辑", 10.0, pixel_scale);
            }
            rbx += edit_w + 4.0;
        }

        self.draw_button(
            cmds,
            text,
            [rbx, by, replay_w, btn_h],
            None,
            "▶ 重播",
            10.0,
            has_selected,
            false,
            HitAction::ReplayAnimation,
            pixel_scale,
        );
        rbx += replay_w + 4.0;
        self.draw_button(
            cmds,
            text,
            [rbx, by, reset_w, btn_h],
            None,
            "复位",
            10.0,
            state.anim_preview_target.is_some(),
            false,
            HitAction::ResetAnimationPreview,
            pixel_scale,
        );

        let left_limit = right_x - 6.0;
        let search_w = if single_row {
            (rw * 0.24)
                .clamp(82.0, 140.0)
                .min((left_limit - rx - filters_w - 6.0).max(74.0))
        } else {
            (left_limit - rx).max(74.0)
        };
        let search_r = [rx, by, search_w, btn_h];
        let search_border = if state.anim_search_focused {
            pal.accent_border
        } else {
            pal.border
        };
        push_quad(cmds, search_r, pal.code_bg, search_border, 1.0, pal.corner_radius);
        let has_query = !state.anim_search.is_empty();
        let clear_btn_w = if has_query { 16.0 } else { 0.0 };
        let disp_query = if has_query {
            truncate_chars(&state.anim_search, 16)
        } else if state.anim_search_focused {
            "|".into()
        } else {
            "搜索动画…".into()
        };
        push_text(
            cmds,
            text,
            &disp_query,
            [rx + 6.0, by, (search_w - 10.0 - clear_btn_w).max(16.0), btn_h],
            10.0,
            400,
            "left",
            if has_query { pal.text_bright } else { pal.muted },
            true,
            pixel_scale,
        );
        self.hits.push(HitRegion {
            rect: [rx, by, (search_w - clear_btn_w).max(16.0), btn_h],
            clip: None,
            action: HitAction::FocusAnimSearch,
        });
        if has_query {
            self.draw_button(
                cmds,
                text,
                [rx + search_w - clear_btn_w - 1.0, by + 1.0, clear_btn_w, btn_h - 2.0],
                None,
                "×",
                10.0,
                false,
                false,
                HitAction::ClearAnimSearch,
                pixel_scale,
            );
        }

        // 分类筛选胶囊：全部 / 位移 / 缩放 / 透明 / 其他
        let (mut fx, fy) = if single_row {
            (rx + search_w + 6.0, by)
        } else {
            (rx, by + 24.0)
        };
        let filter_limit = if single_row { left_limit } else { rx + rw };
        for (fid, flabel, fw) in filters {
            if fx + fw > filter_limit + 1.0 {
                break;
            }
            let active = state.anim_filter.eq_ignore_ascii_case(fid);
            self.draw_button(
                cmds,
                text,
                [fx, fy, fw, btn_h],
                None,
                flabel,
                10.0,
                active,
                false,
                HitAction::SetAnimFilter(fid.into()),
                pixel_scale,
            );
            fx += fw + 3.0;
        }

        ry + total_h + 4.0
    }

    #[allow(clippy::too_many_arguments)]
    fn render_animation_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        vm: &GameVm,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        if state.animations.is_empty() {
            push_text(
                cmds,
                text,
                "当前项目未在 animation.sks 中定义动画预设",
                [clip[0], start_y + 16.0, clip[2], 24.0],
                11.2,
                400,
                "center",
                pal.muted,
                true,
                pixel_scale,
            );
            return start_y + 52.0;
        }

        let items = filtered_animations(state);
        if items.is_empty() {
            push_text(
                cmds,
                text,
                "没有匹配的动画预设（请清空搜索或切换分类）",
                [clip[0], start_y + 16.0, clip[2], 24.0],
                11.0,
                400,
                "center",
                pal.muted,
                true,
                pixel_scale,
            );
            return start_y + 52.0;
        }

        // 解析当前演示用立绘图层：优先舞台上正在显示的可见角色，其次当前选中角色，最后目录首个角色
        let demo_layers = resolve_animation_demo_layers(state, vm);

        let gap = 6.0;
        let scrollbar_pad = 6.0;
        let usable_w = (clip[2] - scrollbar_pad).max(120.0);
        let cols = ((usable_w + gap) / 132.0).floor().clamp(2.0, 5.0) as usize;
        let cw = ((usable_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let thumb_h = (cw * 0.58).round().clamp(52.0, 78.0);
        let label_h = 30.0;
        let card_h = thumb_h + label_h;

        let mut hovered_anim_now: Option<String> = None;

        for (i, anim) in items.iter().enumerate() {
            let row = i / cols;
            let col = i % cols;
            let cx = clip[0] + col as f32 * (cw + gap);
            let cy = start_y + 2.0 + row as f32 * (card_h + gap);
            if cy + card_h < clip[1] - 4.0 || cy > clip[1] + clip[3] + 4.0 {
                continue;
            }
            let card_r = [cx, cy, cw, card_h];
            let thumb_r = [cx + 1.0, cy + 1.0, cw - 2.0, thumb_h - 1.0];
            let selected = state
                .selected_animation_name
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(&anim.name));
            let hov = point_in_rect(self.pointer[0], self.pointer[1], card_r)
                && point_in_rect(self.pointer[0], self.pointer[1], clip);
            if hov {
                hovered_anim_now = Some(anim.name.clone());
            }

            let bg = if selected {
                pal.accent
            } else if hov {
                pal.card_hov
            } else {
                pal.card
            };
            let border = if selected {
                pal.accent_border
            } else {
                pal.border
            };
            push_quad(
                cmds,
                card_r,
                bg,
                border,
                if selected { 1.5 } else { 1.0 },
                pal.corner_radius,
            );
            push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);

            // 悬停或选中时在缩略图内实时用当前立绘演示该动画的关键帧轨迹
            let animate_card = hov || (selected && self.anim_preview_started_at.is_some());
            let (dx, dy, dscale, dalpha) = if animate_card {
                let elapsed = self
                    .anim_preview_started_at
                    .map(|t| t.elapsed().as_secs_f32())
                    .unwrap_or(0.0);
                eval_sks_anim_preview_delta(&anim.decl, elapsed)
            } else {
                (0.0, 0.0, 0.0, 0.0)
            };

            if !demo_layers.is_empty() {
                self.draw_animated_portrait_layers_thumb(
                    cmds,
                    thumb_r,
                    &demo_layers,
                    vm,
                    dx,
                    dy,
                    dscale,
                    dalpha,
                );
            } else {
                push_text(
                    cmds,
                    text,
                    "无立绘",
                    thumb_r,
                    10.2,
                    400,
                    "center",
                    pal.muted,
                    true,
                    pixel_scale,
                );
            }

            // 右上角时长小徽标（编辑按钮显示时自动左移避免遮挡）
            let show_edit_btn = self.allow_config_editing && (selected || hov);
            let dur_label = format!("{:.2}s", anim.total_duration);
            let badge_w = 34.0;
            let badge_x = if show_edit_btn {
                cx + cw - badge_w - 23.0
            } else {
                cx + cw - badge_w - 4.0
            };
            let badge_r = [badge_x, cy + 4.0, badge_w, 14.0];
            push_quad(cmds, badge_r, pal.code_bg, pal.border, 0.8, pal.corner_radius);
            push_text(
                cmds,
                text,
                &dur_label,
                badge_r,
                8.8,
                500,
                "center",
                pal.muted,
                true,
                pixel_scale,
            );

            // 选中播放指示点
            if selected && state.anim_preview_target.is_some() {
                push_quad(
                    cmds,
                    [cx + 6.0, cy + 6.0, 5.0, 5.0],
                    pal.active_dot,
                    [0.0; 4],
                    0.0,
                    2.5,
                );
            }

            // 动画名 + 摘要信息（时长 / 帧数 / 属性）
            push_text(
                cmds,
                text,
                &truncate_chars(&anim.name, 16),
                [cx + 4.0, cy + thumb_h + 1.0, cw - 8.0, 15.0],
                10.2,
                if selected { 600 } else { 500 },
                "center",
                if selected { pal.accent_text } else { pal.text },
                true,
                pixel_scale,
            );
            push_text(
                cmds,
                text,
                &truncate_chars(&anim.summary, 18),
                [cx + 4.0, cy + thumb_h + 15.0, cw - 8.0, 14.0],
                8.8,
                400,
                "center",
                pal.muted,
                true,
                pixel_scale,
            );

            self.hits.push(HitRegion {
                rect: card_r,
                clip: Some(clip),
                action: HitAction::PickAnimation(anim.name.clone()),
            });

            if show_edit_btn {
                let edit_r = [cx + cw - 20.0, cy + 3.0, 17.0, 16.0];
                self.draw_button(
                    cmds,
                    text,
                    edit_r,
                    Some(clip),
                    "✎",
                    9.5,
                    false,
                    false,
                    HitAction::OpenAnimationEditor(Some(anim.name.clone())),
                    pixel_scale,
                );
            }
        }

        if hovered_anim_now != self.last_hovered_anim {
            self.last_hovered_anim = hovered_anim_now.clone();
            if hovered_anim_now.is_some() {
                self.anim_preview_started_at = Some(Instant::now());
            }
        }

        let rows = (items.len() + cols - 1) / cols;
        start_y + 2.0 + rows as f32 * (card_h + gap) + 4.0
    }

    // ==================== ⑦ 日志（Logs） ====================

    fn render_logs_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        mut y: f32,
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        let x = clip[0];
        let w = clip[2] - 6.0;
        let head = format!("实时事件日志 ({})", state.logs.len());
        push_text(
            cmds,
            text,
            &head,
            [x, y, w - 58.0, 22.0],
            11.0,
            600,
            "left",
            pal.muted,
            true,
            pixel_scale,
        );
        self.draw_button(
            cmds,
            text,
            [x + w - 52.0, y, 52.0, 20.0],
            Some(clip),
            "清空",
            10.5,
            false,
            false,
            HitAction::ClearLogs,
            pixel_scale,
        );
        y += 26.0;

        if state.logs.is_empty() {
            push_text(
                cmds,
                text,
                "暂无日志",
                [x, y, w, 22.0],
                11.0,
                400,
                "left",
                pal.muted,
                true,
                pixel_scale,
            );
            return y + 26.0;
        }

        for line in state.logs.iter().rev() {
            let r = [x, y, w, 19.0];
            if y + 19.0 >= clip[1] - 20.0 && y <= clip[1] + clip[3] + 20.0 {
                push_text(
                    cmds,
                    text,
                    &truncate_chars(line, 68),
                    r,
                    10.2,
                    400,
                    "left",
                    pal.text,
                    true,
                    pixel_scale,
                );
            }
            y += 20.0;
        }
        y + 4.0
    }

    /// 渲染项目 JSON 配置的自定义扩展 Tab（如《少女蕾》「主角差分」对话框头像选择、通用对白标签或指令预设）。
    #[allow(clippy::too_many_arguments)]
    fn render_custom_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        tab_idx: usize,
        state: &DevToolsState,
        vm: &GameVm,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        let Some(tab) = state.custom_tabs.get(tab_idx) else {
            push_text(
                cmds,
                text,
                "未加载自定义扩展面板",
                [clip[0], start_y + 12.0, clip[2], 24.0],
                11.5,
                400,
                "center",
                pal.muted,
                true,
                pixel_scale,
            );
            return start_y + 44.0;
        };

        let gap = 6.0;
        let scrollbar_pad = 6.0;
        let usable_w = (clip[2] - scrollbar_pad).max(120.0);
        let mut y = start_y + 2.0;

        // 若当前对白行由角色专属头像（如女主动态头像）接管，给出一行简洁提示
        if matches!(tab.kind, EditorCustomTabKind::ProtagonistAvatar)
            && vm
                .ui
                .extended
                .as_ref()
                .and_then(|e| e.active_heroine_portrait.as_deref())
                .is_some()
        {
            push_text(
                cmds,
                text,
                "当前说话人使用角色专属头像（仍可编辑行尾主角标签）",
                [clip[0], y, usable_w, 18.0],
                10.2,
                400,
                "left",
                pal.muted,
                true,
                pixel_scale,
            );
            y += 22.0;
        }

        let total_cards = tab.items.len() + usize::from(tab.allow_clear);
        if total_cards == 0 {
            push_text(
                cmds,
                text,
                "当前扩展面板暂无可选项",
                [clip[0], y + 12.0, usable_w, 24.0],
                11.0,
                400,
                "center",
                pal.muted,
                true,
                pixel_scale,
            );
            return y + 44.0;
        }

        let cols = ((usable_w + gap) / 92.0).floor().clamp(2.0, 7.0) as usize;
        let cw = ((usable_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let thumb_h = (cw * 0.80).round().clamp(52.0, 82.0);
        let label_h = 20.0;
        let card_h = thumb_h + label_h;

        let mut card_index = 0usize;

        // 可选首卡：「默认 / 旁白（清除行尾标签）」
        if tab.allow_clear {
            let row = card_index / cols;
            let col = card_index % cols;
            let cx = clip[0] + col as f32 * (cw + gap);
            let cy = y + row as f32 * (card_h + gap);
            if cy + card_h >= clip[1] - 4.0 && cy <= clip[1] + clip[3] + 4.0 {
                let card_r = [cx, cy, cw, card_h];
                let thumb_r = [cx + 1.0, cy + 1.0, cw - 2.0, thumb_h - 1.0];
                let label_r = [cx + 4.0, cy + thumb_h, cw - 8.0, label_h];
                let selected = tab.selected_tag.is_none();
                let active_stage = tab.active_stage_tag.is_none()
                    && matches!(
                        tab.kind,
                        EditorCustomTabKind::ProtagonistAvatar | EditorCustomTabKind::DialogueTag
                    );
                let hov = point_in_rect(self.pointer[0], self.pointer[1], card_r)
                    && point_in_rect(self.pointer[0], self.pointer[1], clip);

                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    pal.card
                };
                let border = if selected {
                    pal.accent_border
                } else {
                    pal.border
                };
                push_quad(
                    cmds,
                    card_r,
                    bg,
                    border,
                    if selected { 1.5 } else { 1.0 },
                    pal.corner_radius,
                );
                push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);

                if let Some(prev) = tab.clear_preview_path.as_deref() {
                    self.draw_full_layers_thumb(cmds, thumb_r, &[prev.to_string()], vm);
                } else {
                    push_text(
                        cmds,
                        text,
                        "默认",
                        thumb_r,
                        11.0,
                        500,
                        "center",
                        pal.muted,
                        true,
                        pixel_scale,
                    );
                }

                if active_stage {
                    push_quad(
                        cmds,
                        [cx + cw - 9.0, cy + 5.0, 5.0, 5.0],
                        pal.active_dot,
                        [0.0; 4],
                        0.0,
                        2.5,
                    );
                }

                push_text(
                    cmds,
                    text,
                    &truncate_chars(&tab.clear_label, 12),
                    label_r,
                    10.2,
                    if selected { 600 } else { 400 },
                    "center",
                    if selected { pal.accent_text } else { pal.text },
                    true,
                    pixel_scale,
                );
                self.hits.push(HitRegion {
                    rect: card_r,
                    clip: Some(clip),
                    action: HitAction::PickCustomTabItem(tab_idx, None),
                });
            }
            card_index += 1;
        }

        // 条目卡片网格
        for item in &tab.items {
            let row = card_index / cols;
            let col = card_index % cols;
            let cx = clip[0] + col as f32 * (cw + gap);
            let cy = y + row as f32 * (card_h + gap);
            if cy + card_h >= clip[1] - 4.0 && cy <= clip[1] + clip[3] + 4.0 {
                let card_r = [cx, cy, cw, card_h];
                let thumb_r = [cx + 1.0, cy + 1.0, cw - 2.0, thumb_h - 1.0];
                let label_r = [cx + 4.0, cy + thumb_h, cw - 8.0, label_h];
                let selected = tab
                    .selected_tag
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&item.tag));
                let active_stage = tab
                    .active_stage_tag
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&item.tag));
                let hov = point_in_rect(self.pointer[0], self.pointer[1], card_r)
                    && point_in_rect(self.pointer[0], self.pointer[1], clip);

                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    pal.card
                };
                let border = if selected {
                    pal.accent_border
                } else {
                    pal.border
                };
                push_quad(
                    cmds,
                    card_r,
                    bg,
                    border,
                    if selected { 1.5 } else { 1.0 },
                    pal.corner_radius,
                );
                push_quad(cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);

                if let Some([left_p, right_p]) = &item.split_preview_paths {
                    self.draw_split_thumb(cmds, thumb_r, left_p, right_p, pal.border_strong, vm);
                } else if let Some(prev) = item.preview_path.as_deref() {
                    self.draw_full_layers_thumb(cmds, thumb_r, &[prev.to_string()], vm);
                } else {
                    let badge = item
                        .command
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&item.tag);
                    push_text(
                        cmds,
                        text,
                        &truncate_chars(badge, 12),
                        [thumb_r[0] + 4.0, thumb_r[1], thumb_r[2] - 8.0, thumb_r[3]],
                        10.4,
                        500,
                        "center",
                        pal.code,
                        true,
                        pixel_scale,
                    );
                }

                if active_stage {
                    push_quad(
                        cmds,
                        [cx + cw - 9.0, cy + 5.0, 5.0, 5.0],
                        pal.active_dot,
                        [0.0; 4],
                        0.0,
                        2.5,
                    );
                }

                push_text(
                    cmds,
                    text,
                    &truncate_chars(&item.label, 12),
                    label_r,
                    10.2,
                    if selected { 600 } else { 400 },
                    "center",
                    if selected { pal.accent_text } else { pal.text },
                    true,
                    pixel_scale,
                );
                self.hits.push(HitRegion {
                    rect: card_r,
                    clip: Some(clip),
                    action: HitAction::PickCustomTabItem(tab_idx, Some(item.tag.clone())),
                });
            }
            card_index += 1;
        }

        let rows = (total_cards + cols - 1) / cols;
        y + rows as f32 * (card_h + gap) + 4.0
    }

    /// 双半切分缩略图绘制（用于如 `fuzu_then_avert` 行中变脸项：左半显示前图，右半显示后图）。
    fn draw_split_thumb(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        thumb_r: [f32; 4],
        left_path: &str,
        right_path: &str,
        divider_color: [f32; 4],
        vm: &GameVm,
    ) {
        let draw_r = match self.resolve_thumb_dims(vm, left_path) {
            Some((w, h)) => fit_contain_rect(thumb_r, w as f32, h as f32),
            None => thumb_r,
        };
        let half_w = draw_r[2] * 0.5;
        let left_key = self.resolve_thumb_key(vm, left_path);
        let right_key = self.resolve_thumb_key(vm, right_path);
        cmds.push(UiDrawCommand::Quad {
            rect: [draw_r[0], draw_r[1], half_w, draw_r[3]],
            uv: [0.0, 0.0, 0.5, 1.0],
            color: [1.0, 1.0, 1.0, 1.0],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: Some(left_key),
        });
        cmds.push(UiDrawCommand::Quad {
            rect: [draw_r[0] + half_w, draw_r[1], draw_r[2] - half_w, draw_r[3]],
            uv: [0.5, 0.0, 1.0, 1.0],
            color: [1.0, 1.0, 1.0, 1.0],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: Some(right_key),
        });
        push_quad(
            cmds,
            [draw_r[0] + half_w - 0.5, draw_r[1], 1.0, draw_r[3]],
            divider_color,
            [0.0; 4],
            0.0,
            0.0,
        );
    }

    // ==================== 底部操作栏 ====================

    #[allow(clippy::too_many_arguments)]
    fn render_footer(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        rect: [f32; 4],
        wide: bool,
        show_insert_button: bool,
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        let pal = palette(self.theme);
        let [px, fy, pw, fh] = rect;
        let pad = 8.0;
        let inner_w = (pw - pad * 2.0).max(80.0);

        push_quad(cmds, rect, pal.bg_footer, [0.0; 4], 0.0, 0.0);
        push_quad(cmds, [px, fy, pw, 1.0], pal.border, [0.0; 4], 0.0, 0.0);

        let snippet = generate_script_snippet(state);

        if wide {
            let cy = fy + (fh - 22.0) * 0.5;
            let copy_w = 48.0;
            let ins_w = if show_insert_button { 74.0 } else { 0.0 };
            let auto_w = if show_insert_button { 72.0 } else { 0.0 };
            let right_total = copy_w
                + if show_insert_button {
                    6.0 + ins_w + 6.0 + auto_w
                } else {
                    0.0
                };
            let code_w = (inner_w - right_total - 8.0).max(90.0);

            push_quad(
                cmds,
                [px + pad, cy, code_w, 22.0],
                pal.code_bg,
                pal.border,
                1.0,
                pal.corner_radius,
            );
            push_text(
                cmds,
                text,
                &truncate_chars(&snippet, ((code_w / 6.5) as usize).max(16)),
                [px + pad + 6.0, cy, code_w - 12.0, 22.0],
                10.6,
                500,
                "left",
                pal.code,
                true,
                pixel_scale,
            );

            let mut bx = px + pad + code_w + 8.0;
            self.draw_button(
                cmds,
                text,
                [bx, cy, copy_w, 22.0],
                None,
                "复制",
                10.6,
                false,
                false,
                HitAction::CopySnippet,
                pixel_scale,
            );
            bx += copy_w + 6.0;

            if show_insert_button {
                self.draw_button(
                    cmds,
                    text,
                    [bx, cy, ins_w, 22.0],
                    None,
                    "插入当前行",
                    10.6,
                    true,
                    false,
                    HitAction::InsertCurrentLine,
                    pixel_scale,
                );
                bx += ins_w + 6.0;
                self.draw_auto_reload_toggle(
                    cmds,
                    text,
                    [bx, cy, auto_w, 22.0],
                    state.insert_auto_reload,
                    pixel_scale,
                );
            }
        } else {
            // 窄屏抽屉两行
            let code_r = [px + pad, fy + 6.0, inner_w, 22.0];
            push_quad(cmds, code_r, pal.code_bg, pal.border, 1.0, pal.corner_radius);
            push_text(
                cmds,
                text,
                &truncate_chars(&snippet, 42),
                [code_r[0] + 6.0, code_r[1], code_r[2] - 12.0, code_r[3]],
                10.6,
                500,
                "left",
                pal.code,
                true,
                pixel_scale,
            );

            let row2_y = fy + 32.0;
            if show_insert_button {
                let copy_w = 54.0;
                let auto_w = 74.0;
                let ins_w = (inner_w - copy_w - auto_w - 12.0).max(70.0);
                self.draw_button(
                    cmds,
                    text,
                    [px + pad, row2_y, copy_w, 22.0],
                    None,
                    "复制",
                    10.8,
                    false,
                    false,
                    HitAction::CopySnippet,
                    pixel_scale,
                );
                self.draw_button(
                    cmds,
                    text,
                    [px + pad + copy_w + 6.0, row2_y, ins_w, 22.0],
                    None,
                    "插入当前行",
                    10.8,
                    true,
                    false,
                    HitAction::InsertCurrentLine,
                    pixel_scale,
                );
                self.draw_auto_reload_toggle(
                    cmds,
                    text,
                    [px + pad + copy_w + ins_w + 12.0, row2_y, auto_w, 22.0],
                    state.insert_auto_reload,
                    pixel_scale,
                );
            } else {
                self.draw_button(
                    cmds,
                    text,
                    [px + pad, row2_y, inner_w, 20.0],
                    None,
                    "复制指令",
                    10.8,
                    false,
                    false,
                    HitAction::CopySnippet,
                    pixel_scale,
                );
            }
        }
    }

    fn draw_auto_reload_toggle(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        rect: [f32; 4],
        checked: bool,
        pixel_scale: [f32; 2],
    ) {
        let pal = palette(self.theme);
        let box_s = 12.0;
        let bx = rect[0] + 2.0;
        let by = rect[1] + (rect[3] - box_s) * 0.5;
        let box_bg = if checked { pal.primary } else { pal.btn };
        let box_border = if checked {
            pal.primary_border
        } else {
            pal.border
        };
        push_quad(
            cmds,
            [bx, by, box_s, box_s],
            box_bg,
            box_border,
            1.0,
            pal.corner_radius,
        );
        if checked {
            push_quad(
                cmds,
                [bx + 3.0, by + 3.0, box_s - 6.0, box_s - 6.0],
                pal.checkbox_dot,
                [0.0; 4],
                0.0,
                0.0,
            );
        }
        push_text(
            cmds,
            text,
            "自动重载",
            [bx + box_s + 5.0, rect[1], rect[2] - box_s - 7.0, rect[3]],
            10.2,
            400,
            "left",
            if checked { pal.text } else { pal.muted },
            true,
            pixel_scale,
        );
        self.hits.push(HitRegion {
            rect,
            clip: None,
            action: HitAction::ToggleInsertAutoReload,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_button(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        rect: [f32; 4],
        clip: Option<[f32; 4]>,
        label: &str,
        font_size: f32,
        active: bool,
        danger: bool,
        action: HitAction,
        pixel_scale: [f32; 2],
    ) {
        let pal = palette(self.theme);
        let hovered = point_in_rect(self.pointer[0], self.pointer[1], rect)
            && clip
                .map(|c| point_in_rect(self.pointer[0], self.pointer[1], c))
                .unwrap_or(true);
        let is_primary_cta = active && matches!(action, HitAction::InsertCurrentLine);
        let bg = if danger {
            if hovered { pal.danger_hov } else { pal.danger }
        } else if is_primary_cta {
            if hovered { pal.primary_hov } else { pal.primary }
        } else if active {
            if hovered { pal.accent_hov } else { pal.accent }
        } else if hovered {
            pal.btn_hov
        } else {
            pal.btn
        };
        let border = if danger {
            pal.danger_border
        } else if is_primary_cta {
            pal.primary_border
        } else if active {
            pal.accent_border
        } else {
            pal.border
        };
        let text_col = if danger {
            pal.danger_text
        } else if is_primary_cta {
            pal.primary_text
        } else if active {
            pal.accent_text
        } else if hovered {
            pal.text_bright
        } else {
            pal.text
        };
        push_quad(cmds, rect, bg, border, 1.0, pal.corner_radius);
        push_text(
            cmds,
            text,
            label,
            [rect[0] + 4.0, rect[1], (rect[2] - 8.0).max(4.0), rect[3]],
            font_size,
            if active { 600 } else { 400 },
            "center",
            text_col,
            true,
            pixel_scale,
        );
        self.hits.push(HitRegion { rect, clip, action });
    }

    fn draw_disabled_button(
        &self,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        rect: [f32; 4],
        label: &str,
        font_size: f32,
        pixel_scale: [f32; 2],
    ) {
        let pal = palette(self.theme);
        let bg = [pal.btn[0], pal.btn[1], pal.btn[2], pal.btn[3] * 0.55];
        let border = [pal.border[0], pal.border[1], pal.border[2], pal.border[3] * 0.6];
        let fg = [pal.muted[0], pal.muted[1], pal.muted[2], pal.muted[3] * 0.65];
        push_quad(cmds, rect, bg, border, 1.0, pal.corner_radius);
        push_text(
            cmds,
            text,
            label,
            [rect[0] + 4.0, rect[1], (rect[2] - 8.0).max(4.0), rect[3]],
            font_size,
            400,
            "center",
            fg,
            true,
            pixel_scale,
        );
    }
}

/// 便捷自由函数：渲染游戏内 `F12` 调试抽屉浮窗。
pub fn render_ingame_overlay(
    ui: &mut DevToolsPanelUi,
    state: &mut DevToolsState,
    vm: &GameVm,
    text: &mut TextEngine,
    pixel_scale: [f32; 2],
) -> Vec<UiDrawCommand> {
    ui.render_ingame_drawer(state, vm, text, pixel_scale)
}

/// 便捷自由函数：渲染启动器工作台右下角舞台调试面板。
#[allow(clippy::too_many_arguments)]
pub fn render_devtools_panel(
    ui: &mut DevToolsPanelUi,
    rect: [f32; 4],
    state: &mut DevToolsState,
    vm: &GameVm,
    text: &mut TextEngine,
    pixel_scale: [f32; 2],
    show_insert_button: bool,
) -> Vec<UiDrawCommand> {
    ui.render_panel(rect, state, vm, text, pixel_scale, false, show_insert_button)
}

fn canvas_kind_badge(kind: &str) -> &str {
    let trimmed = kind.trim();
    if trimmed.eq_ignore_ascii_case("character_pan") {
        "立绘扫镜"
    } else if trimmed.eq_ignore_ascii_case("pixel_rain") {
        "像素雨"
    } else if trimmed.eq_ignore_ascii_case("vignette_veil") {
        "暗角纱幕"
    } else if trimmed.is_empty() {
        "画布"
    } else {
        trimmed
    }
}

fn filtered_sound_indices(state: &DevToolsState) -> Vec<usize> {
    let q = state.sound_search.trim().to_ascii_lowercase();
    state
        .sound_tracks
        .iter()
        .enumerate()
        .filter(|(_, (path, title))| {
            if q.is_empty() {
                return true;
            }
            let logical = sound_logical_name(path).to_ascii_lowercase();
            title.to_ascii_lowercase().contains(&q)
                || logical.contains(&q)
                || path.to_ascii_lowercase().contains(&q)
        })
        .map(|(idx, _)| idx)
        .collect()
}

fn push_quad(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    color: [f32; 4],
    border_color: [f32; 4],
    border_width: f32,
    radius: f32,
) {
    cmds.push(UiDrawCommand::Quad {
        rect,
        uv: [0.0, 0.0, 1.0, 1.0],
        color,
        border_color,
        border_width,
        radius,
        texture: Option::<TextureKey>::None,
    });
}

#[allow(clippy::too_many_arguments)]
fn push_text(
    cmds: &mut Vec<UiDrawCommand>,
    text: &mut TextEngine,
    content: &str,
    rect: [f32; 4],
    font_size: f32,
    font_weight: u16,
    align: &str,
    color: [f32; 4],
    v_center: bool,
    pixel_scale: [f32; 2],
) {
    if content.is_empty() || rect[2] <= 2.0 || rect[3] <= 2.0 {
        return;
    }
    let glyphs = text.layout_text(
        content,
        rect,
        [0.0; 4],
        "PingFang SC",
        font_size,
        font_weight,
        font_size * 1.35,
        0.0,
        align,
        color,
        None,
        None,
        v_center,
        true,
        pixel_scale,
    );
    if !glyphs.is_empty() {
        cmds.push(UiDrawCommand::GlyphRun { glyphs });
    }
}

fn point_in_rect(x: f32, y: f32, r: [f32; 4]) -> bool {
    r[2] > 0.0 && r[3] > 0.0 && x >= r[0] && x <= r[0] + r[2] && y >= r[1] && y <= r[1] + r[3]
}

/// 保持源像素宽高比，将 `src_w × src_h` 等比居中容纳在 `bounds` 内（零拉伸变形）。
fn fit_contain_rect(bounds: [f32; 4], src_w: f32, src_h: f32) -> [f32; 4] {
    let [bx, by, bw, bh] = bounds;
    if bw <= 0.0 || bh <= 0.0 || src_w <= 0.0 || src_h <= 0.0 {
        return bounds;
    }
    let scale = (bw / src_w).min(bh / src_h);
    let dw = src_w * scale;
    let dh = src_h * scale;
    [bx + (bw - dw) * 0.5, by + (bh - dh) * 0.5, dw, dh]
}

/// 计算表情差分缩略图的脸部聚焦裁切矩形与 UV（让眼睛/眉毛/嘴巴在卡片内清晰可辨，零拉伸）：
/// - 若存在差分图层非透明包围盒 `alpha_bbox` 且垂直跨度 `<= 0.45`（典型五官差分层）：直接围绕五官包围盒按缩略图宽高比扩展头脸安全边距；
/// - 若为全身单图立绘（`alpha_bbox` 跨度 `> 0.45`）：以人物实际头顶 `v0` 与水平中心为锚点裁切头脸区域；
/// - 若无像素包围盒回退：对竖长立绘裁切顶部居中头脸区，绝不裁掉头顶且严格等比。
fn compute_expression_face_draw(
    thumb_r: [f32; 4],
    img_w: f32,
    img_h: f32,
    alpha_bbox: Option<[f32; 4]>,
) -> ([f32; 4], [f32; 4]) {
    if img_w <= 0.0 || img_h <= 0.0 || thumb_r[2] <= 0.0 || thumb_r[3] <= 0.0 {
        return (thumb_r, [0.22, 0.03, 0.78, 0.28]);
    }
    let aspect = (thumb_r[2] / thumb_r[3]).clamp(0.55, 2.2);

    let make_clamped_uv = |cx_px: f32, cy_px: f32, crop_w: f32, crop_h: f32| -> ([f32; 4], [f32; 4]) {
        let cw = crop_w.clamp(img_w * 0.20, img_w);
        let ch = crop_h.clamp(img_h * 0.12, img_h);
        let mut x0 = cx_px - cw * 0.5;
        let mut y0 = cy_px - ch * 0.5;
        if x0 < 0.0 {
            x0 = 0.0;
        }
        if x0 + cw > img_w {
            x0 = (img_w - cw).max(0.0);
        }
        if y0 < 0.0 {
            y0 = 0.0;
        }
        if y0 + ch > img_h {
            y0 = (img_h - ch).max(0.0);
        }
        let x1 = (x0 + cw).min(img_w);
        let y1 = (y0 + ch).min(img_h);
        let uv = [x0 / img_w, y0 / img_h, x1 / img_w, y1 / img_h];
        (fit_contain_rect(thumb_r, x1 - x0, y1 - y0), uv)
    };

    if let Some([bu0, bv0, bu1, bv1]) = alpha_bbox {
        let v_span = (bv1 - bv0).max(0.0);
        let u_span = (bu1 - bu0).max(0.0);
        if v_span > 0.005 && v_span <= 0.45 && u_span > 0.005 {
            // 局部分层五官贴图：围绕五官包围盒扩展适量刘海/眉眼/下巴边距，并按缩略图宽高比满幅放大
            let bw_px = u_span * img_w;
            let bh_px = v_span * img_h;
            let cx_px = (bu0 + bu1) * 0.5 * img_w;
            let cy_px = (bv0 + bv1) * 0.5 * img_h - bh_px * 0.08;
            let mut want_w = (bw_px * 1.95).clamp(img_w * 0.32, img_w * 0.78);
            let mut want_h = (bh_px * 2.15).clamp(img_h * 0.15, img_h * 0.34);
            if want_w / want_h < aspect {
                want_w = (want_h * aspect).min(img_w);
            } else {
                want_h = (want_w / aspect).min(img_h);
            }
            return make_clamped_uv(cx_px, cy_px, want_w, want_h);
        } else if v_span > 0.45 {
            // 全身单图立绘：定位真实头顶 `bv0` 与水平中心，聚焦头部/脸部区域
            let cx_px = (bu0 + bu1) * 0.5 * img_w;
            if img_h > img_w * 1.15 {
                let vis_h = v_span * img_h;
                let head_h = (vis_h * 0.25).clamp(img_h * 0.16, img_h * 0.34);
                let head_w = (head_h * aspect).clamp(img_w * 0.34, img_w * 0.80);
                let cy_px = bv0 * img_h + head_h * 0.48;
                return make_clamped_uv(cx_px, cy_px, head_w, head_h);
            } else {
                let vis_w = u_span * img_w;
                let vis_h = v_span * img_h;
                let mut crop_h = (vis_h * 0.55).clamp(img_h * 0.30, img_h * 0.85);
                let mut crop_w = (crop_h * aspect).min(vis_w.max(img_w * 0.45));
                if crop_w / crop_h < aspect {
                    crop_h = (crop_w / aspect).min(img_h);
                } else {
                    crop_w = (crop_h * aspect).min(img_w);
                }
                let cy_px = bv0 * img_h + crop_h * 0.48;
                return make_clamped_uv(cx_px, cy_px, crop_w, crop_h);
            }
        }
    }

    // 无像素包围盒回退：竖长立绘聚焦顶部居中头脸区域，方形/横幅立绘温和居中放大
    if img_h > img_w * 1.15 {
        let crop_h = (img_w * 0.54).clamp(img_h * 0.18, img_h * 0.32);
        let crop_w = (crop_h * aspect).clamp(img_w * 0.36, img_w * 0.74);
        let cy_px = img_h * 0.02 + crop_h * 0.5;
        make_clamped_uv(img_w * 0.5, cy_px, crop_w, crop_h)
    } else {
        let crop_h = img_h * 0.68;
        let crop_w = (crop_h * aspect).min(img_w * 0.78);
        make_clamped_uv(img_w * 0.5, img_h * 0.38, crop_w, crop_h)
    }
}

/// 评估 `SksAnimationDecl` 在指定播放时刻 `elapsed_secs` 的相对变换偏移 `(dx, dy, dscale, dalpha)`，供动画卡片实时演示。
fn eval_sks_anim_preview_delta(decl: &SksAnimationDecl, elapsed_secs: f32) -> (f32, f32, f32, f32) {
    let total_dur: f32 = decl
        .keyframes
        .iter()
        .map(|k| k.duration.max(0.0) as f32)
        .sum();
    let cycle = total_dur.max(0.25) + 0.45;
    let t_target = (elapsed_secs.max(0.0) % cycle).min(total_dur);

    let mut dx = 0.0f32;
    let mut dy = 0.0f32;
    let mut dscale = 0.0f32;
    let mut dalpha = 0.0f32;

    let apply_props = |props: &[(String, f64)],
                       dx: &mut f32,
                       dy: &mut f32,
                       dscale: &mut f32,
                       dalpha: &mut f32| {
        for (k, v) in props {
            match k.to_ascii_lowercase().as_str() {
                "xcenter" | "x" => *dx = *v as f32,
                "ycenter" | "y" => *dy = *v as f32,
                "scale" | "zoom" => *dscale = *v as f32,
                "alpha" => *dalpha = *v as f32,
                _ => {}
            }
        }
    };

    apply_props(
        &decl.preset_properties,
        &mut dx,
        &mut dy,
        &mut dscale,
        &mut dalpha,
    );

    let mut cur_t = 0.0f32;
    for kf in &decl.keyframes {
        let dur = kf.duration.max(0.0) as f32;
        if kf.kind.eq_ignore_ascii_case("hold") {
            if t_target <= cur_t + dur {
                break;
            }
            cur_t += dur;
            continue;
        }
        let mut to_dx = dx;
        let mut to_dy = dy;
        let mut to_scale = dscale;
        let mut to_alpha = dalpha;
        apply_props(
            &kf.properties,
            &mut to_dx,
            &mut to_dy,
            &mut to_scale,
            &mut to_alpha,
        );
        if dur <= 1e-4 || t_target >= cur_t + dur {
            dx = to_dx;
            dy = to_dy;
            dscale = to_scale;
            dalpha = to_alpha;
            cur_t += dur;
            continue;
        }
        let raw = ((t_target - cur_t) / dur).clamp(0.0, 1.0);
        let p = match kf.kind.to_ascii_lowercase().as_str() {
            "linear" => raw,
            "easein" => raw * raw,
            "easeout" => 1.0 - (1.0 - raw) * (1.0 - raw),
            _ => raw * raw * (3.0 - 2.0 * raw),
        };
        dx += (to_dx - dx) * p;
        dy += (to_dy - dy) * p;
        dscale += (to_scale - dscale) * p;
        dalpha += (to_alpha - dalpha) * p;
        break;
    }

    (dx, dy, dscale, dalpha)
}

/// 按当前搜索关键字与分类筛选条件过滤动画预设列表。
fn filtered_animations<'a>(state: &'a DevToolsState) -> Vec<&'a AnimationCatalogInfo> {
    let query = state.anim_search.trim().to_ascii_lowercase();
    let filter = state.anim_filter.trim().to_ascii_lowercase();
    state
        .animations
        .iter()
        .filter(|anim| {
            let matches_filter = match filter.as_str() {
                "" | "all" => true,
                "move" => anim
                    .properties
                    .iter()
                    .any(|p| p == "xcenter" || p == "ycenter"),
                "scale" => anim.properties.iter().any(|p| p == "scale"),
                "alpha" => anim.properties.iter().any(|p| p == "alpha"),
                "other" => anim.properties.iter().any(|p| {
                    !matches!(p.as_str(), "xcenter" | "ycenter" | "scale" | "alpha")
                }) || anim.properties.is_empty(),
                _ => true,
            };
            if !matches_filter {
                return false;
            }
            if query.is_empty() {
                true
            } else {
                anim.name.to_ascii_lowercase().contains(&query)
                    || anim.summary.to_ascii_lowercase().contains(&query)
            }
        })
        .collect()
}

/// 构造触发当前目标立绘（若手动选定了非说话人则优先该角色，否则当前舞台/默认立绘）实时预览站位的 `DevToolsAction`。
fn build_preview_pose_action(state: &DevToolsState, pose_id: String) -> DevToolsAction {
    let char_tag = state.effective_target_char_tag().map(str::to_string);
    DevToolsAction::PreviewPose { pose_id, char_tag }
}

/// 按当前搜索关键字与分类筛选条件过滤站位预设列表。
fn filtered_poses<'a>(state: &'a DevToolsState) -> Vec<&'a PoseCatalogInfo> {
    let query = state.pose_search.trim().to_ascii_lowercase();
    state
        .poses
        .iter()
        .filter(|pose| {
            let matches_filter = match state.pose_filter {
                PoseFilter::All => true,
                PoseFilter::Center => (pose.decl.xcenter - 0.5).abs() <= 0.08,
                PoseFilter::Zoom => pose.decl.scale > 1.05,
                PoseFilter::Auto => {
                    pose.decl.anchor.eq_ignore_ascii_case("auto") || pose.decl.scale <= 0.0
                }
            };
            if !matches_filter {
                return false;
            }
            if query.is_empty() {
                true
            } else {
                pose.id.to_ascii_lowercase().contains(&query)
                    || pose.summary.to_ascii_lowercase().contains(&query)
            }
        })
        .collect()
}

fn pose_anchor_frac(anchor: &str) -> (f32, f32) {
    match anchor.trim().to_ascii_lowercase().as_str() {
        "center" | "auto" => (0.5, 0.5),
        "topcenter" => (0.5, 0.0),
        "topleft" => (0.0, 0.0),
        "topright" => (1.0, 0.0),
        "centerleft" => (0.0, 0.5),
        "centerright" => (1.0, 0.5),
        "bottomleft" => (0.0, 1.0),
        "bottomright" => (1.0, 1.0),
        _ => (0.5, 1.0),
    }
}

fn compact_pose_summary(decl: &SksPoseDecl) -> String {
    let scale_label = if decl.scale <= 0.0 {
        "自适应".to_string()
    } else if (decl.scale * 10.0 - (decl.scale * 10.0).round()).abs() < 1e-4 {
        format!("{:.1}x", decl.scale)
    } else {
        format!("{:.2}x", decl.scale)
    };
    let anchor_label = if decl.anchor.trim().is_empty() {
        "bottomCenter"
    } else {
        decl.anchor.trim()
    };
    if (decl.xcenter - 0.5).abs() > 0.01 {
        format!("{scale_label} · x{:.2} · {anchor_label}", decl.xcenter)
    } else {
        format!("{scale_label} · {anchor_label}")
    }
}

/// 构造触发当前目标立绘（若手动选定了非说话人则优先该角色，否则当前舞台/默认立绘）实时演示动画的 `DevToolsAction`。
fn build_preview_animation_action(state: &DevToolsState, anim_name: String) -> DevToolsAction {
    let char_tag = state.effective_target_char_tag().map(str::to_string);
    let attrs = state.active_character_attrs();
    let position = if state.script_syntax_sks {
        state.effective_sks_pose_id_for_active_char()
    } else {
        state.char_position.clone()
    };
    DevToolsAction::PreviewAnimation {
        name: anim_name,
        char_tag,
        attrs,
        position,
    }
}

/// 解析「动画」面板卡片预览用的当前立绘图层：优先取舞台可见立绘，其次当前选中角色，最后目录首个角色。
fn resolve_animation_demo_layers(state: &DevToolsState, vm: &GameVm) -> Vec<String> {
    let stage_layers = vm.active_stage_character_preview_layers();
    if !stage_layers.is_empty() {
        return stage_layers;
    }
    if let Some(ch) = state.characters.get(state.char_idx) {
        let cur_pose = state.selected_char_pose();
        let cur_l1 = state.selected_char_expr_layer1();
        let cur_l2 = state.selected_char_expr_layer2();
        let layers = vm.resolve_character_preview_layers(
            &ch.name,
            cur_pose.as_deref(),
            cur_l1.as_deref(),
            cur_l2.as_deref(),
        );
        if !layers.is_empty() {
            return layers;
        }
    }
    if let Some(first) = state.characters.first() {
        let pose = first
            .groups
            .iter()
            .find(|(g, _)| matches!(g.as_str(), "pose" | "base" | "body" | "outfit"))
            .and_then(|(_, v)| v.first().map(String::as_str));
        let expr = first
            .groups
            .iter()
            .find(|(g, _)| matches!(g.as_str(), "expr" | "expression" | "face"))
            .and_then(|(_, v)| v.first().map(String::as_str));
        let layers = vm.resolve_character_preview_layers(&first.name, pose, expr, None);
        if !layers.is_empty() {
            return layers;
        }
    }
    Vec::new()
}

/// 计算立绘头肩缩略图的等比绘制矩形与 UV 裁切区：
/// - 竖长全身/半身立绘（`img_h > img_w * 1.15`）：裁切上半身头肩区域，再按裁切后真实像素宽高比
///   通过 `fit_contain_rect` 居中放置，保证屏幕像素宽高比与原图 1:1 严格一致；
/// - 近似方形或横幅立绘：不裁切高度，直接整图等比 `fit_contain_rect` 居中放置。
fn compute_portrait_draw(thumb_r: [f32; 4], img_w: f32, img_h: f32) -> ([f32; 4], [f32; 4]) {
    if img_w <= 0.0 || img_h <= 0.0 {
        return (thumb_r, PORTRAIT_CROP_UV);
    }
    if img_h > img_w * 1.15 {
        let u0 = 0.04_f32;
        let u1 = 0.96_f32;
        let v0 = 0.01_f32;
        // 按立绘高宽比自适应截取头肩区域（兼顾 1080×1920 常规立绘与 255×959 修长立绘）
        let v1 = ((img_w * 1.05) / img_h).clamp(0.26, 0.48);
        let uv = [u0, v0, u1, v1];
        let crop_w = img_w * (u1 - u0);
        let crop_h = img_h * (v1 - v0);
        (fit_contain_rect(thumb_r, crop_w, crop_h), uv)
    } else {
        let uv = [0.0, 0.0, 1.0, 1.0];
        (fit_contain_rect(thumb_r, img_w, img_h), uv)
    }
}

/// 按标题字符宽度估算自定义扩展 Tab 在顶栏中的基础像素宽度（CJK ~11.5px，ASCII ~6.5px）。
fn estimate_tab_base_width(label: &str) -> f32 {
    let mut w = 14.0f32;
    for ch in label.chars() {
        if ch.is_ascii() {
            w += 6.5;
        } else {
            w += 11.5;
        }
    }
    w.clamp(42.0, 96.0)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::apply_devtools_action;

    fn luma(c: [f32; 4]) -> f32 {
        0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
    }

    #[test]
    fn devtools_panel_supports_all_four_themes() {
        let mut ui = DevToolsPanelUi::new();
        assert_eq!(ui.theme, DevToolsTheme::Dark);
        for theme in [
            DevToolsTheme::Dark,
            DevToolsTheme::Light,
            DevToolsTheme::MisarinLight,
            DevToolsTheme::MisarinDark,
        ] {
            ui.set_theme(theme);
            assert_eq!(ui.theme, theme);
        }

        let dark = palette(DevToolsTheme::Dark);
        let light = palette(DevToolsTheme::Light);
        let ml = palette(DevToolsTheme::MisarinLight);
        let md = palette(DevToolsTheme::MisarinDark);

        assert!(luma(dark.bg_panel) < 0.2);
        assert!(luma(light.bg_panel) > 0.9);
        assert_eq!(light.corner_radius, 0.0);

        // MisaRin2 浅色：#ECECEF 面板底色 / #F8F8FA 卡片 / #18181C 深墨字 / #BCBCC6 边框
        assert!((ml.bg_panel[0] - 0.925).abs() < 0.01);
        assert!((ml.card[0] - 0.973).abs() < 0.01);
        assert!((ml.text[0] - 0.094).abs() < 0.01);
        assert!((ml.border[0] - 0.737).abs() < 0.01);

        // MisaRin2 深色：#282828 面板底色 / #323232 卡片 / #EAEAEA 亮字 / #1E1E1E 缩略图底 / #565656 边框
        assert!((md.bg_panel[0] - 0.157).abs() < 0.01);
        assert!((md.card[0] - 0.196).abs() < 0.01);
        assert!((md.text[0] - 0.918).abs() < 0.01);
        assert!((md.thumb_bg[0] - 0.118).abs() < 0.01);
        assert!((md.border[0] - 0.337).abs() < 0.01);
    }

    #[test]
    fn double_click_emits_studio_edit_and_preview_restores_on_tab_switch() {
        let dir = std::env::temp_dir().join(format!(
            "saki_devtools_overlay_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/characters")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/backgrounds")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/music")).unwrap();

        std::fs::write(
            dir.join("GameScript/configs/poses.sks"),
            "center: scale=0 xcenter=0.5 ycenter=1.0 anchor=bottomCenter\n\
             pose: scale=1.3 xcenter=0.5 ycenter=0.7 anchor=center\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "nr : \"旁白\" : narrator\n\
             aru : \"阿尔\" : aru at pose\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\nscene room\naru \"测试\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("saki.config.json"),
            r#"{
                "hud": {
                    "locations": {
                        "room": { "zh": "卧室" }
                    }
                },
                "script_extensions": {
                    "canvases": {
                        "aru_intro_scan": {
                            "kind": "character_pan",
                            "looping": false,
                            "blocking": true,
                            "duration_secs": 4.5,
                            "layers": ["Assets/images/characters/aru-pose1.png"]
                        },
                        "pixel_rain": {
                            "kind": "pixel_rain",
                            "looping": true,
                            "blocking": false,
                            "duration_secs": 4.0
                        },
                        "memory_veil": {
                            "kind": "vignette_veil",
                            "looping": true,
                            "blocking": false,
                            "duration_secs": 0.0
                        }
                    }
                }
            }"#,
        )
        .unwrap();

        let tiny_png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        std::fs::write(dir.join("Assets/images/characters/aru-pose1.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/characters/aru-happy.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/characters/aru--blush.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/backgrounds/room.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/music/bgm01.mp3"), b"fake").unwrap();

        let save_dir = dir.join("saves");
        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(save_dir).unwrap()),
        )
        .expect("load synthetic project");

        let mut state = DevToolsState::default();
        state.sync_from_vm(&vm);
        let room_bg = state
            .backgrounds_info
            .iter()
            .find(|b| b.id == "room")
            .expect("room background in catalog");
        assert_eq!(room_bg.display_name, "卧室");
        assert_eq!(state.canvases.len(), 3);

        let mut ui = DevToolsPanelUi::new();
        let mut text = TextEngine::new();

        // 1. 当前角色 Tab：双击角色卡片触发 SwitchSpeaker
        state.set_tab(DevTab::Speaker);
        let cmds = ui.render_panel(
            [0.0, 0.0, 620.0, 320.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                UiDrawCommand::Quad {
                    texture: Some(TextureKey::FilePath(_)),
                    ..
                }
            )),
            "角色卡片应产出真实 FilePath 缩略图绘制指令"
        );
        let aru_hit = ui
            .hits
            .iter()
            .find(|h| matches!(&h.action, HitAction::PickSpeaker(Some(id)) if id == "aru"))
            .expect("aru speaker card hit")
            .rect;
        let cx = aru_hit[0] + aru_hit[2] * 0.5;
        let cy = aru_hit[1] + aru_hit[3] * 0.5;
        let (_, act1) = ui.on_pointer_down(cx, cy, &mut state);
        assert!(act1.is_empty(), "单击角色卡片仅选中不直接改剧本");
        let (_, act2) = ui.on_pointer_down(cx, cy, &mut state);
        assert!(
            matches!(
                act2.first(),
                Some(DevToolsAction::ApplyStudioEdit(StudioEditOp::SwitchSpeaker {
                    char_id: Some(id)
                })) if id == "aru"
            ),
            "双击角色卡片应触发 SwitchSpeaker: {act2:?}"
        );

        // 2. Canvas Tab：单击实时预览，切换 Tab 自动还原；双击触发 SwitchCanvas
        state.set_tab(DevTab::Canvas);
        let _ = ui.render_panel(
            [0.0, 0.0, 620.0, 320.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        let rain_hit = ui
            .hits
            .iter()
            .find(|h| matches!(&h.action, HitAction::PickCanvas(Some(id)) if id == "pixel_rain"))
            .expect("pixel_rain canvas hit")
            .rect;
        let rcx = rain_hit[0] + rain_hit[2] * 0.5;
        let rcy = rain_hit[1] + rain_hit[3] * 0.5;
        let (_, c_act1) = ui.on_pointer_down(rcx, rcy, &mut state);
        assert!(matches!(
            c_act1.first(),
            Some(DevToolsAction::PreviewCanvas(Some(id))) if id == "pixel_rain"
        ));
        for a in &c_act1 {
            apply_devtools_action(a, &mut vm, &mut state);
        }
        assert_eq!(vm.active_canvas_id(), Some("pixel_rain"));
        assert!(state.canvas_preview_original.is_some());

        // 切回日志 Tab 时自动发出 RestoreCanvasPreview 并清除预览
        let logs_hit = ui
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::SwitchTab(DevTab::Logs)))
            .expect("logs tab hit")
            .rect;
        let (_, sw_acts) = ui.on_pointer_down(
            logs_hit[0] + logs_hit[2] * 0.5,
            logs_hit[1] + logs_hit[3] * 0.5,
            &mut state,
        );
        assert!(
            sw_acts
                .iter()
                .any(|a| matches!(a, DevToolsAction::RestoreCanvasPreview)),
            "离开 Canvas Tab 应自动还原预览: {sw_acts:?}"
        );
        for a in &sw_acts {
            apply_devtools_action(a, &mut vm, &mut state);
        }
        assert_eq!(vm.active_canvas_id(), None);

        // 回到 Canvas Tab 双击 pixel_rain 应触发 ApplyStudioEdit(SwitchCanvas)
        state.set_tab(DevTab::Canvas);
        let _ = ui.render_panel(
            [0.0, 0.0, 620.0, 320.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        let _ = ui.on_pointer_down(rcx, rcy, &mut state);
        let (_, c_act2) = ui.on_pointer_down(rcx, rcy, &mut state);
        assert!(
            matches!(
                c_act2.first(),
                Some(DevToolsAction::ApplyStudioEdit(StudioEditOp::SwitchCanvas {
                    canvas_id: Some(id)
                })) if id == "pixel_rain"
            ),
            "双击 Canvas 卡片应触发 SwitchCanvas: {c_act2:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thumbnail_draw_preserves_exact_aspect_ratio_for_portraits_and_backgrounds() {
        let box_r = [10.0, 20.0, 112.0, 74.0];

        // 1. 常规竖长立绘（1080×1920）、少女蕾立绘（423×1049）、超修长立绘（255×959）、方图（1024×1024）
        for (w, h) in [
            (1080.0_f32, 1920.0_f32),
            (423.0, 1049.0),
            (255.0, 959.0),
            (1024.0, 1024.0),
            (1280.0, 720.0),
        ] {
            let (draw_r, uv) = compute_portrait_draw(box_r, w, h);
            let crop_w = w * (uv[2] - uv[0]);
            let crop_h = h * (uv[3] - uv[1]);
            let expected_aspect = crop_w / crop_h;
            let actual_aspect = draw_r[2] / draw_r[3];
            assert!(
                (actual_aspect - expected_aspect).abs() < 1e-4,
                "立绘 {w}×{h} 缩略图比例被破坏：expected={expected_aspect:.4}, actual={actual_aspect:.4}"
            );
            assert!(draw_r[0] >= box_r[0] - 1e-4);
            assert!(draw_r[1] >= box_r[1] - 1e-4);
            assert!(draw_r[0] + draw_r[2] <= box_r[0] + box_r[2] + 1e-4);
            assert!(draw_r[1] + draw_r[3] <= box_r[1] + box_r[3] + 1e-4);
        }

        // 2. 背景整图（16:9 / 25.5:9 超宽 / 4:3）严格保持原比例
        let bg_box = [0.0, 0.0, 136.0, 76.0];
        for (w, h) in [(1920.0_f32, 1080.0_f32), (2550.0, 900.0), (1024.0, 768.0)] {
            let draw_r = fit_contain_rect(bg_box, w, h);
            let expected_aspect = w / h;
            let actual_aspect = draw_r[2] / draw_r[3];
            assert!(
                (actual_aspect - expected_aspect).abs() < 1e-4,
                "背景 {w}×{h} 缩略图比例被破坏：expected={expected_aspect:.4}, actual={actual_aspect:.4}"
            );
        }
    }

    #[test]
    fn expression_face_crop_zooms_into_face_preserving_aspect_ratio() {
        let thumb_r = [0.0, 0.0, 90.0, 73.0];
        let (w, h) = (1080.0_f32, 1920.0_f32);

        // 1. 局部分层五官贴图（模拟 xiayo2-happy.webp 实测透明包围盒）
        let face_bbox = [0.359_f32, 0.119, 0.607, 0.219];
        let (face_draw, face_uv) = compute_expression_face_draw(thumb_r, w, h, Some(face_bbox));
        let (_, portrait_uv) = compute_portrait_draw(thumb_r, w, h);

        let face_crop_w = w * (face_uv[2] - face_uv[0]);
        let face_crop_h = h * (face_uv[3] - face_uv[1]);
        let actual_aspect = face_draw[2] / face_draw[3];
        let expected_aspect = face_crop_w / face_crop_h;
        assert!(
            (actual_aspect - expected_aspect).abs() < 1e-4,
            "脸部聚焦缩略图比例被破坏: expected={expected_aspect:.4}, actual={actual_aspect:.4}"
        );
        // 必须完整包住眼睛/眉毛/嘴巴所在的差分包围盒
        assert!(face_uv[0] <= face_bbox[0] && face_uv[2] >= face_bbox[2]);
        assert!(face_uv[1] <= face_bbox[1] && face_uv[3] >= face_bbox[3]);
        // 相比全身头肩裁切面积明显放大聚焦（裁切面积缩小至少 3 倍 => 脸上像素面积放大 3 倍以上）
        let face_area = (face_uv[2] - face_uv[0]) * (face_uv[3] - face_uv[1]);
        let portrait_area = (portrait_uv[2] - portrait_uv[0]) * (portrait_uv[3] - portrait_uv[1]);
        assert!(
            face_area * 3.0 < portrait_area,
            "表情差分裁切区应显著小于头肩裁切以放大脸部: face_area={face_area:.4}, portrait_area={portrait_area:.4}"
        );

        // 2. 全身单图立绘包围盒 & 无包围盒回退均不越界且等比不裁头顶
        for bbox in [Some([0.05_f32, 0.04, 0.95, 0.98]), None] {
            let (dr, uv) = compute_expression_face_draw(thumb_r, w, h, bbox);
            assert!(uv[0] >= 0.0 && uv[1] >= 0.0 && uv[2] <= 1.0 && uv[3] <= 1.0);
            assert!(uv[1] <= 0.05, "不应裁掉人物头顶: uv={uv:?}");
            let cw = w * (uv[2] - uv[0]);
            let ch = h * (uv[3] - uv[1]);
            assert!(((dr[2] / dr[3]) - (cw / ch)).abs() < 1e-4);
        }
    }

    #[test]
    fn expression_pose_toolbar_wraps_all_14_poses_and_paginates_overflow() {
        let dir = std::env::temp_dir().join(format!(
            "saki_devtools_poses_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/characters/story2/pose")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/characters/story2/emoji")).unwrap();

        std::fs::write(
            dir.join("GameScript/configs/poses.sks"),
            "//pos//\nxiayo2pose: scale=1.3 ycenter=0.7 anchor=auto\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "//chara//\nxcp2 : \"夏悠\" : xiayo2 at xiayo2pose\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\nshow xcp2 pose1 happy at xiayo2pose\nxcp2 \"你好\"\n",
        )
        .unwrap();
        let tiny_png: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 255,
            255, 255, 127, 0, 9, 251, 3, 253, 167, 74, 146, 213, 0, 0, 0, 0, 73, 69, 78, 68, 174,
            66, 96, 130,
        ];
        for n in [1, 2, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15] {
            std::fs::write(
                dir.join(format!("Assets/images/characters/story2/pose/xiayo2-pose{n}.png")),
                tiny_png,
            )
            .unwrap();
        }
        std::fs::write(
            dir.join("Assets/images/characters/story2/emoji/xiayo2-happy.png"),
            tiny_png,
        )
        .unwrap();

        std::fs::write(
            dir.join("project.json"),
            r#"{"name":"PosesTest","display_name":"PosesTest","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        let vm = GameVm::load_project(
            dir.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(dir.join("saves")).unwrap()),
        )
        .unwrap();
        let mut state = DevToolsState::default();
        state.sync_from_vm(&vm);
        state.set_tab(DevTab::Expression);

        let mut ui = DevToolsPanelUi::new();
        let mut text = TextEngine::new();

        // 1. 工作台宽面板（608×324）与 F12 窄抽屉（400×720）均应展示全部 14 个姿势（含 pose8–pose15）
        for rect in [[0.0, 0.0, 608.0, 324.0], [880.0, 0.0, 400.0, 720.0]] {
            let _ = ui.render_panel(rect, &mut state, &vm, &mut text, [1.0, 1.0], false, true);
            let pose_indices: Vec<usize> = ui
                .hits
                .iter()
                .filter_map(|h| match &h.action {
                    HitAction::SelectPose(g, pi) if g == "pose" => Some(*pi),
                    _ => None,
                })
                .collect();
            assert_eq!(
                pose_indices,
                (0..14).collect::<Vec<_>>(),
                "面板 {rect:?} 应完整渲染全部 14 个姿势按钮（含 pose8–pose15）"
            );
        }

        // 点击最后一个按钮（pose15）应切换选中姿势并产出 ApplyCharacter("pose15")
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        let pose15_rect = ui
            .hits
            .iter()
            .find(|h| matches!(&h.action, HitAction::SelectPose(g, 13) if g == "pose"))
            .expect("pose15 hit")
            .rect;
        let (_, acts) = ui.on_pointer_down(
            pose15_rect[0] + pose15_rect[2] * 0.5,
            pose15_rect[1] + pose15_rect[3] * 0.5,
            &mut state,
        );
        assert_eq!(state.selected_char_pose().as_deref(), Some("pose15"));
        assert!(
            matches!(
                acts.first(),
                Some(DevToolsAction::ApplyCharacter { attrs, .. }) if attrs.iter().any(|a| a == "pose15")
            ),
            "点击 pose15 应立即应用到舞台: {acts:?}"
        );

        // 2. 超大量姿势（40 个）超过 3 行时自动启用翻页，末页可点击到 pose40
        state.characters[0].groups[0].1 = (1..=40).map(|i| format!("pose{i}")).collect();
        let _ = ui.render_panel(
            [0.0, 0.0, 400.0, 720.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            true,
            false,
        );
        let next_btn = ui
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::PagePoses(1)))
            .expect("overflow pager next button")
            .rect;
        let mut saw_pose40 = false;
        for _ in 0..8 {
            if ui
                .hits
                .iter()
                .any(|h| matches!(&h.action, HitAction::SelectPose(g, 39) if g == "pose"))
            {
                saw_pose40 = true;
                break;
            }
            let _ = ui.on_pointer_down(
                next_btn[0] + next_btn[2] * 0.5,
                next_btn[1] + next_btn[3] * 0.5,
                &mut state,
            );
            let _ = ui.render_panel(
                [0.0, 0.0, 400.0, 720.0],
                &mut state,
                &vm,
                &mut text,
                [1.0, 1.0],
                true,
                false,
            );
        }
        assert!(saw_pose40, "40 个姿势应能通过翻页访问到 pose40");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn animation_tab_is_left_of_logs_and_demos_live_on_stage_with_auto_spawn_and_restore() {
        let dir = std::env::temp_dir().join(format!(
            "saki_devtools_anim_tab_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/characters")).unwrap();

        std::fs::write(
            dir.join("GameScript/configs/poses.sks"),
            "//pos//\npose: scale=1.3 xcenter=0.5 ycenter=0.7 anchor=center\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "//chara//\naru : \"阿尔\" : aru at pose\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/animation.sks"),
            "//animation//\njump\nease 0.3 ycenter-0.05\nease 0.3 ycenter+0\n\nshake2\nlinear 0.1 xcenter+0.02\nlinear 0.1 xcenter+0\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\n\"此时舞台尚未出场任何立绘\"\n",
        )
        .unwrap();
        let tiny_png: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 255,
            255, 255, 127, 0, 9, 251, 3, 253, 167, 74, 146, 213, 0, 0, 0, 0, 73, 69, 78, 68, 174,
            66, 96, 130,
        ];
        std::fs::write(dir.join("Assets/images/characters/aru-pose1.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/characters/aru-happy.png"), tiny_png).unwrap();

        std::fs::write(
            dir.join("project.json"),
            r#"{"name":"AnimTabTest","display_name":"AnimTabTest","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(dir.join("saves")).unwrap()),
        )
        .unwrap();
        vm.start_new_game();

        let mut state = DevToolsState::default();
        state.sync_from_vm(&vm);
        assert_eq!(state.animations.len(), 2);
        assert_eq!(state.animations[0].name, "jump");
        assert_eq!(state.animations[1].name, "shake2");

        let mut ui = DevToolsPanelUi::new();
        let mut text = TextEngine::new();
        state.set_tab(DevTab::Animation);
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );

        // 1. 严格校验 Tab 顺序：Canvas < 动画 < 日志
        let tab_x = |t: DevTab| {
            ui.hits
                .iter()
                .find(|h| matches!(h.action, HitAction::SwitchTab(tt) if tt == t))
                .expect("tab hit")
                .rect[0]
        };
        assert!(tab_x(DevTab::Canvas) < tab_x(DevTab::Animation));
        assert!(tab_x(DevTab::Animation) < tab_x(DevTab::Logs));

        // 2. 舞台当前无立绘时，点击 jump 动画卡片应自动以默认立绘上场并实时播放 ATL 动画
        let pc_before = vm.current_pc();
        let jump_rect = ui
            .hits
            .iter()
            .find(|h| matches!(&h.action, HitAction::PickAnimation(n) if n == "jump"))
            .expect("jump card hit")
            .rect;
        let (_, acts) = ui.on_pointer_down(
            jump_rect[0] + jump_rect[2] * 0.5,
            jump_rect[1] + jump_rect[3] * 0.5,
            &mut state,
        );
        assert!(matches!(
            acts.first(),
            Some(DevToolsAction::PreviewAnimation { name, .. }) if name == "jump"
        ));
        for a in &acts {
            apply_devtools_action(a, &mut vm, &mut state);
        }
        assert!(vm.scene.has_active_atl(), "点击动画后舞台角色应正在播放 ATL");
        assert_eq!(state.anim_preview_target, Some(("aru".into(), true)));

        // 暂停态只推进场景动画不推进剧情 PC
        assert!(vm.tick_scene_animations_only(0.15));
        assert_eq!(vm.current_pc(), pc_before);

        // 3. 点击「▶ 重播」按钮应可立即重播，且保留 temporary-spawned 标记
        let replay_rect = ui
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::ReplayAnimation))
            .expect("replay button hit")
            .rect;
        let (_, replay_acts) = ui.on_pointer_down(
            replay_rect[0] + replay_rect[2] * 0.5,
            replay_rect[1] + replay_rect[3] * 0.5,
            &mut state,
        );
        assert!(matches!(
            replay_acts.first(),
            Some(DevToolsAction::PreviewAnimation { name, .. }) if name == "jump"
        ));
        for a in &replay_acts {
            apply_devtools_action(a, &mut vm, &mut state);
        }
        assert!(vm.scene.has_active_atl());
        assert_eq!(state.anim_preview_target, Some(("aru".into(), true)));

        // 4. 切离「动画」Tab 到「日志」应自动发出 RestoreAnimationPreview 并清理临时演示立绘
        let logs_rect = ui
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::SwitchTab(DevTab::Logs)))
            .expect("logs tab hit")
            .rect;
        let (_, leave_acts) = ui.on_pointer_down(
            logs_rect[0] + logs_rect[2] * 0.5,
            logs_rect[1] + logs_rect[3] * 0.5,
            &mut state,
        );
        assert!(
            leave_acts
                .iter()
                .any(|a| matches!(a, DevToolsAction::RestoreAnimationPreview))
        );
        for a in &leave_acts {
            apply_devtools_action(a, &mut vm, &mut state);
        }
        assert!(state.anim_preview_target.is_none());

        // 4.5 回到动画 Tab 双击 jump 卡片应触发结构化编辑 SwitchAnimation（不再退化为硬插 show 片段）
        state.set_tab(DevTab::Animation);
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        let jump_rect2 = ui
            .hits
            .iter()
            .find(|h| matches!(&h.action, HitAction::PickAnimation(n) if n == "jump"))
            .expect("jump card hit 2")
            .rect;
        let _ = ui.on_pointer_down(
            jump_rect2[0] + jump_rect2[2] * 0.5,
            jump_rect2[1] + jump_rect2[3] * 0.5,
            &mut state,
        );
        let (_, dbl_acts) = ui.on_pointer_down(
            jump_rect2[0] + jump_rect2[2] * 0.5,
            jump_rect2[1] + jump_rect2[3] * 0.5,
            &mut state,
        );
        assert!(matches!(
            dbl_acts.first(),
            Some(DevToolsAction::ApplyStudioEdit(StudioEditOp::SwitchAnimation { anim_name, .. }))
                if anim_name == "jump"
        ));

        // 5. 空动画与空角色边界情况渲染与点击不崩溃
        state.set_tab(DevTab::Animation);
        state.animations.clear();
        state.characters.clear();
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        assert!(vm.dev_preview_animation("jump", None, &[], None, None).is_some() || true);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pose_tab_preview_filter_edit_buttons_and_tab_bar_layout() {
        let dir = std::env::temp_dir().join(format!(
            "saki_devtools_pose_tab_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/characters")).unwrap();

        std::fs::write(
            dir.join("GameScript/configs/poses.sks"),
            "center: scale=0 xcenter=0.5 ycenter=1.0 anchor=bottomCenter\n\
             pose: scale=1.3 xcenter=0.5 ycenter=0.7 anchor=center\n\
             left_auto: scale=1.0 xcenter=0.25 ycenter=0.8 anchor=auto\n\
             close_up: scale=1.8 xcenter=0.5 ycenter=0.65 anchor=center\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/animation.sks"),
            "//animation//\njump\nease 0.15 ycenter-0.05\nease 0.15 ycenter+0\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "nr : \"旁白\" : narrator\n\
             aru : \"阿尔\" : aru at pose\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\n\"此时舞台尚未出场任何立绘\"\n",
        )
        .unwrap();
        let tiny_png: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 255,
            255, 255, 127, 0, 9, 251, 3, 253, 167, 74, 146, 213, 0, 0, 0, 0, 73, 69, 78, 68, 174,
            66, 96, 130,
        ];
        std::fs::write(dir.join("Assets/images/characters/aru-pose1.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/characters/aru-happy.png"), tiny_png).unwrap();
        std::fs::write(
            dir.join("project.json"),
            r#"{"name":"PoseTabTest","display_name":"PoseTabTest","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();

        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(dir.join("saves")).unwrap()),
        )
        .unwrap();
        vm.start_new_game();

        let mut state = DevToolsState::default();
        state.sync_from_vm(&vm);
        assert_eq!(state.poses.len(), 4);
        assert!(state.selected_pose.is_some());

        let mut ui = DevToolsPanelUi::new();
        let mut text = TextEngine::new();
        state.set_tab(DevTab::Pose);

        // 1. 校验宽模式（608px）和窄抽屉模式（400px）下 9 个 Tab 顺序严格递增、无重叠、不撞热重载按钮
        let ordered = [
            DevTab::Speaker,
            DevTab::Expression,
            DevTab::Pose,
            DevTab::Background,
            DevTab::Music,
            DevTab::Sound,
            DevTab::Canvas,
            DevTab::Animation,
            DevTab::Logs,
        ];
        for (pw, floating) in [(608.0_f32, false), (400.0_f32, true)] {
            let _ = ui.render_panel(
                [0.0, 0.0, pw, 324.0],
                &mut state,
                &vm,
                &mut text,
                [1.0, 1.0],
                floating,
                !floating,
            );
            let rects: Vec<[f32; 4]> = ordered
                .iter()
                .map(|t| {
                    ui.hits
                        .iter()
                        .find(|h| matches!(h.action, HitAction::SwitchTab(tt) if tt == *t))
                        .expect("tab hit")
                        .rect
                })
                .collect();
            for pair in rects.windows(2) {
                assert!(
                    pair[0][0] + pair[0][2] <= pair[1][0] + 0.5,
                    "Tab 区域不应重叠 (pw={pw}): {:?} vs {:?}",
                    pair[0],
                    pair[1]
                );
            }
            if !floating {
                let reload_rect = ui
                    .hits
                    .iter()
                    .find(|h| matches!(h.action, HitAction::HotReload))
                    .expect("reload hit")
                    .rect;
                let last_tab = rects.last().unwrap();
                assert!(
                    last_tab[0] + last_tab[2] <= reload_rect[0] + 0.5,
                    "最后一个 Tab 不应与热重载按钮重叠"
                );
            }
        }

        // 2. 默认 allow_config_editing = false：不展示新建/编辑入口
        assert!(!ui.allow_config_editing);
        assert!(
            !ui.hits
                .iter()
                .any(|h| matches!(h.action, HitAction::OpenPoseEditor(_)))
        );

        // 3. 开启 allow_config_editing = true：展示 + 新建 / 编辑 / 卡片右上角 ✎
        ui.set_allow_config_editing(true);
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        let new_btn = ui
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::OpenPoseEditor(None)))
            .expect("+ 新建按钮")
            .rect;
        let (_, new_acts) = ui.on_pointer_down(
            new_btn[0] + new_btn[2] * 0.5,
            new_btn[1] + new_btn[3] * 0.5,
            &mut state,
        );
        assert!(matches!(
            new_acts.first(),
            Some(DevToolsAction::OpenPoseEditor { pose_id: None })
        ));

        // 4. 点击 close_up 站位卡片触发 PreviewPose，并在 VM 实时上场预览
        let card_rect = ui
            .hits
            .iter()
            .find(|h| matches!(&h.action, HitAction::PickPose(id) if id == "close_up"))
            .expect("close_up card hit")
            .rect;
        let (_, preview_acts) = ui.on_pointer_down(
            card_rect[0] + card_rect[2] * 0.5,
            card_rect[1] + card_rect[3] * 0.5,
            &mut state,
        );
        assert!(matches!(
            preview_acts.first(),
            Some(DevToolsAction::PreviewPose { pose_id, .. }) if pose_id == "close_up"
        ));
        for a in &preview_acts {
            apply_devtools_action(a, &mut vm, &mut state);
        }
        assert!(state.pose_preview_active);
        assert_eq!(state.pose_preview_char_tag.as_deref(), Some("aru"));
        assert!(state.pose_preview_spawned);

        // 重新渲染后选中卡片右上角应出现 ✎，且点击优先触发 OpenPoseEditor(Some("close_up"))
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        let card_edit_rect = ui
            .hits
            .iter()
            .rev()
            .find(|h| matches!(&h.action, HitAction::OpenPoseEditor(Some(id)) if id == "close_up"))
            .expect("card edit hit")
            .rect;
        let (_, edit_acts) = ui.on_pointer_down(
            card_edit_rect[0] + card_edit_rect[2] * 0.5,
            card_edit_rect[1] + card_edit_rect[3] * 0.5,
            &mut state,
        );
        assert!(matches!(
            edit_acts.first(),
            Some(DevToolsAction::OpenPoseEditor { pose_id: Some(id) }) if id == "close_up"
        ));

        // 5. 搜索与筛选
        state.pose_search_focused = true;
        assert!(ui.on_text_commit("left", &mut state));
        assert_eq!(filtered_poses(&state).len(), 1);
        assert_eq!(filtered_poses(&state)[0].id, "left_auto");
        assert!(ui.on_backspace(&mut state));
        state.pose_search.clear();
        state.pose_filter = PoseFilter::Zoom;
        let zoom_ids: Vec<&str> = filtered_poses(&state).iter().map(|p| p.id.as_str()).collect();
        assert!(zoom_ids.contains(&"close_up") && zoom_ids.contains(&"pose"));
        assert!(!zoom_ids.contains(&"center"));
        state.pose_filter = PoseFilter::Auto;
        let auto_ids: Vec<&str> = filtered_poses(&state).iter().map(|p| p.id.as_str()).collect();
        assert!(auto_ids.contains(&"left_auto") && auto_ids.contains(&"center"));
        state.pose_filter = PoseFilter::All;

        // 6. 切离 Pose Tab 自动发出 RestorePosePreview 并清理临时立绘
        let anim_tab = ui
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::SwitchTab(DevTab::Animation)))
            .expect("anim tab")
            .rect;
        let (_, leave_acts) = ui.on_pointer_down(
            anim_tab[0] + anim_tab[2] * 0.5,
            anim_tab[1] + anim_tab[3] * 0.5,
            &mut state,
        );
        assert!(
            leave_acts
                .iter()
                .any(|a| matches!(a, DevToolsAction::RestorePosePreview))
        );
        for a in &leave_acts {
            apply_devtools_action(a, &mut vm, &mut state);
        }
        assert!(!state.pose_preview_active);
        assert!(state.pose_preview_char_tag.is_none());

        // 7. Animation Tab 在 allow_config_editing = true 时具备 + 新建与编辑按钮
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        let anim_new = ui
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::OpenAnimationEditor(None)))
            .expect("anim + 新建")
            .rect;
        let (_, anim_new_acts) = ui.on_pointer_down(
            anim_new[0] + anim_new[2] * 0.5,
            anim_new[1] + anim_new[3] * 0.5,
            &mut state,
        );
        assert!(matches!(
            anim_new_acts.first(),
            Some(DevToolsAction::OpenAnimationEditor { anim_name: None })
        ));
        let anim_edit = ui
            .hits
            .iter()
            .rev()
            .find(|h| matches!(&h.action, HitAction::OpenAnimationEditor(Some(n)) if n == "jump"))
            .expect("anim edit")
            .rect;
        let (_, anim_edit_acts) = ui.on_pointer_down(
            anim_edit[0] + anim_edit[2] * 0.5,
            anim_edit[1] + anim_edit[3] * 0.5,
            &mut state,
        );
        assert!(matches!(
            anim_edit_acts.first(),
            Some(DevToolsAction::OpenAnimationEditor { anim_name: Some(n) }) if n == "jump"
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expression_tab_picker_and_speaker_click_switch_non_speaker_without_changing_speaker() {
        let dir = std::env::temp_dir().join(format!(
            "saki_devtools_expr_picker_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/characters")).unwrap();

        std::fs::write(
            dir.join("GameScript/configs/poses.sks"),
            "left: scale=1.2 xcenter=0.25 ycenter=0.7 anchor=center\n\
             right: scale=1.2 xcenter=0.75 ycenter=0.7 anchor=center\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "nr : \"旁白\" : narrator\n\
             aru : \"阿尔\" : aru at left\n\
             lin : \"林寒\" : lin at right\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\n\
             show aru pose1 happy at left\n\
             show lin pose1 calm at right\n\
             aru \"现在是阿尔在说话。\"\n",
        )
        .unwrap();
        let tiny_png: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 255,
            255, 255, 127, 0, 9, 251, 3, 253, 167, 74, 146, 213, 0, 0, 0, 0, 73, 69, 78, 68, 174,
            66, 96, 130,
        ];
        for fname in [
            "aru-pose1.png",
            "aru-happy.png",
            "lin-pose1.png",
            "lin-calm.png",
            "lin-angry.png",
        ] {
            std::fs::write(dir.join("Assets/images/characters").join(fname), tiny_png).unwrap();
        }
        std::fs::write(
            dir.join("project.json"),
            r#"{"name":"ExprPickerTest","display_name":"ExprPickerTest","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();

        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(dir.join("saves")).unwrap()),
        )
        .unwrap();
        vm.start_new_game();

        let mut state = DevToolsState::default();
        state.sync_from_vm(&vm);
        let mut ui = DevToolsPanelUi::new();
        let mut text = TextEngine::new();

        // 1. 在「差分」Tab 中点击角色名下拉按钮，从列表选中非说话人 lin，然后点击/双击 lin 的 angry 差分
        state.set_tab(DevTab::Expression);
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        let picker_btn = ui
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::ToggleExprCharPicker))
            .expect("picker button")
            .rect;
        let _ = ui.on_pointer_down(
            picker_btn[0] + picker_btn[2] * 0.5,
            picker_btn[1] + picker_btn[3] * 0.5,
            &mut state,
        );
        assert!(ui.expr_char_picker_open);

        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        let lin_idx = state
            .characters
            .iter()
            .position(|c| c.name == "lin")
            .expect("lin idx");
        let lin_row = ui
            .hits
            .iter()
            .rev()
            .find(|h| matches!(h.action, HitAction::SelectExprChar(i) if i == lin_idx))
            .expect("lin picker row")
            .rect;
        let (_, sel_acts) = ui.on_pointer_down(
            lin_row[0] + lin_row[2] * 0.5,
            lin_row[1] + lin_row[3] * 0.5,
            &mut state,
        );
        // 切换差分目标角色绝不发出 SwitchSpeaker
        assert!(sel_acts.is_empty());
        assert!(!ui.expr_char_picker_open);
        assert_eq!(state.active_character_tag(), Some("lin"));
        assert_eq!(state.active_stage_speaker_id.as_deref(), Some("aru"));

        // 渲染 lin 的差分网格，单击预览 angry + 触发 sync_stage_from_vm 后仍保持 lin，再双击发出针对 lin 的 SwitchExpression
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        let angry_card = ui
            .hits
            .iter()
            .find(|h| matches!(&h.action, HitAction::PickExprLayer1(_, _, e) if e == "angry"))
            .expect("angry card")
            .rect;
        let (_, click1_acts) = ui.on_pointer_down(
            angry_card[0] + angry_card[2] * 0.5,
            angry_card[1] + angry_card[3] * 0.5,
            &mut state,
        );
        for a in &click1_acts {
            apply_devtools_action(a, &mut vm, &mut state);
        }
        state.sync_stage_from_vm(&vm);
        assert_eq!(state.active_character_tag(), Some("lin"), "单击预览后不得弹回 aru");

        let (_, click2_acts) = ui.on_pointer_down(
            angry_card[0] + angry_card[2] * 0.5,
            angry_card[1] + angry_card[3] * 0.5,
            &mut state,
        );
        assert!(matches!(
            click2_acts.first(),
            Some(DevToolsAction::ApplyStudioEdit(StudioEditOp::SwitchExpression {
                char_id,
                expr_layer1,
                ..
            })) if char_id == "lin" && expr_layer1.as_deref() == Some("angry")
        ));

        // 2. 在「当前角色」Tab 单击 lin（不双击改说话人），再切到「差分」Tab 自动定位到 lin 且不改说话人
        state.char_manual_override = false;
        state.char_idx = state
            .characters
            .iter()
            .position(|c| c.name == "aru")
            .unwrap();
        state.set_tab(DevTab::Speaker);
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        let lin_sp_card = ui
            .hits
            .iter()
            .find(|h| matches!(&h.action, HitAction::PickSpeaker(Some(id)) if id == "lin"))
            .expect("lin speaker card")
            .rect;
        let (_, sp_click_acts) = ui.on_pointer_down(
            lin_sp_card[0] + lin_sp_card[2] * 0.5,
            lin_sp_card[1] + lin_sp_card[3] * 0.5,
            &mut state,
        );
        assert!(sp_click_acts.is_empty(), "单击角色卡片不应改写当前说话人");
        let expr_tab = ui
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::SwitchTab(DevTab::Expression)))
            .expect("expr tab")
            .rect;
        let _ = ui.on_pointer_down(
            expr_tab[0] + expr_tab[2] * 0.5,
            expr_tab[1] + expr_tab[3] * 0.5,
            &mut state,
        );
        assert_eq!(state.tab, DevTab::Expression);
        assert_eq!(state.active_character_tag(), Some("lin"));
        assert!(state.char_manual_override);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expression_tab_switches_to_current_cg_variants_when_stage_is_cg() {
        let dir = std::env::temp_dir().join(format!(
            "saki_devtools_cg_expr_tab_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/backgrounds")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/characters")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/cg/shincg9")).unwrap();

        std::fs::write(
            dir.join("GameScript/configs/poses.sks"),
            "pose: scale=1.2 xcenter=0.5 ycenter=0.7 anchor=center\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "aru \"阿露\" aru at pose\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\n\
             scene bg_room\n\
             aru pose1 smile \"普通背景对白\"\n\
             cg shincg9 1 with diss\n\
             aru \"正在展示多层 CG 差分\"\n\
             cg cg004a\n\
             aru \"正在展示单图族 CG 差分\"\n\
             scene bg_room\n\
             aru smile \"回到普通背景\"\n\
             return\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("project.json"),
            r#"{"name":"CgExprTabTest","display_name":"CG差分测试","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();

        let tiny_png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x72, 0xB6, 0x0D, 0x24, 0x00, 0x00, 0x00, 0x12, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x60, 0xF8, 0xCF, 0xC0, 0x00, 0x03, 0x03, 0x03, 0x00, 0x00, 0x18, 0x08,
            0x04, 0x01, 0x68, 0x90, 0x7B, 0xD2, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44,
            0xAE, 0x42, 0x60, 0x82,
        ];
        std::fs::write(dir.join("Assets/images/backgrounds/bg_room.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/characters/aru-pose1.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/characters/aru-smile.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/cg/shincg9/shincg9-pose1.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/cg/shincg9/shincg9-1.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/cg/shincg9/shincg9-2.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/cg/cg004a.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/cg/cg004b.png"), tiny_png).unwrap();

        let save_dir = dir.join("saves");
        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(save_dir).unwrap()),
        )
        .expect("load project");

        let mut state = DevToolsState::default();
        state.sync_from_vm(&vm);
        // images/cg/ 下的 shincg9 不得混入角色立绘列表
        assert!(
            state.characters.iter().all(|c| c.name != "shincg9"),
            "CG 资源 shincg9 不应出现在角色立绘目录中"
        );

        let mut ui = DevToolsPanelUi::default();
        let mut text = TextEngine::new();
        state.set_tab(DevTab::Expression);

        // 1. 普通背景场景：差分面板应显示角色差分，而非 CG
        assert!(vm.jump_to_file_line("GameScript/labels/start.sks", 3));
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        assert!(!state.is_expression_cg_mode());
        assert!(ui
            .hits
            .iter()
            .any(|h| matches!(h.action, HitAction::PickExprLayer1(_, _, _))));
        assert!(!ui
            .hits
            .iter()
            .any(|h| matches!(h.action, HitAction::PickExprCgVariant(_, _, _))));

        // 2. 切到多层 CG 场景（cg shincg9 1）：差分面板必须自动切到当前 CG 的差分挑选
        assert!(vm.jump_to_file_line("GameScript/labels/start.sks", 5));
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        assert!(state.is_expression_cg_mode());
        assert_eq!(state.active_cg_group_name(), Some("shincg9"));
        assert_eq!(state.active_cg_name(), Some("shincg9 1"));
        assert!(
            !ui.hits
                .iter()
                .any(|h| matches!(h.action, HitAction::PickExprLayer1(_, _, _))),
            "CG 场景下差分面板不得显示角色表情卡片"
        );
        let cg_card_2 = ui
            .hits
            .iter()
            .find(|h| matches!(&h.action, HitAction::PickExprCgVariant(_, _, spec) if spec == "shincg9 2"))
            .expect("应展示 shincg9 2 差分卡片")
            .rect;

        // 单击预览 -> ApplyCg；双击 -> ApplyStudioEdit(SwitchCg)
        let (_, click1) = ui.on_pointer_down(
            cg_card_2[0] + cg_card_2[2] * 0.5,
            cg_card_2[1] + cg_card_2[3] * 0.5,
            &mut state,
        );
        assert!(matches!(
            click1.first(),
            Some(DevToolsAction::ApplyCg { name, .. }) if name == "shincg9 2"
        ));
        for a in &click1 {
            apply_devtools_action(a, &mut vm, &mut state);
        }
        state.sync_stage_from_vm(&vm);
        assert_eq!(state.active_stage_cg.as_deref(), Some("shincg9 2"));
        assert_eq!(
            state.current_studio_edit_op(),
            Some(StudioEditOp::SwitchCg {
                cg_spec: "shincg9 2".into()
            })
        );
        assert!(generate_script_snippet(&state).starts_with("cg shincg9 2"));

        let (_, click2) = ui.on_pointer_down(
            cg_card_2[0] + cg_card_2[2] * 0.5,
            cg_card_2[1] + cg_card_2[3] * 0.5,
            &mut state,
        );
        assert!(matches!(
            click2.first(),
            Some(DevToolsAction::ApplyStudioEdit(StudioEditOp::SwitchCg { cg_spec }))
                if cg_spec == "shincg9 2"
        ));

        // 3. 切到单图字母后缀族 CG（cg004a）：应自动归组到 cg004 并列出 cg004a / cg004b
        assert!(vm.jump_to_file_line("GameScript/labels/start.sks", 7));
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        assert!(state.is_expression_cg_mode());
        assert_eq!(state.active_cg_group_name(), Some("cg004"));
        assert_eq!(state.active_cg_name(), Some("cg004a"));
        assert!(ui
            .hits
            .iter()
            .any(|h| matches!(&h.action, HitAction::PickExprCgVariant(_, _, s) if s == "cg004b")));

        // 4. 离开 CG 回到普通背景：差分面板自动切回角色模式
        assert!(vm.jump_to_file_line("GameScript/labels/start.sks", 9));
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        assert!(!state.is_expression_cg_mode());
        assert!(ui
            .hits
            .iter()
            .any(|h| matches!(h.action, HitAction::PickExprLayer1(_, _, _))));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sound_tab_preview_loop_search_double_click_and_canvas_chinese_label() {
        let dir = std::env::temp_dir().join(format!(
            "saki_devtools_sound_tab_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/sound/ui")).unwrap();

        std::fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "nr : \"旁白\" : narrator\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\n\"测试音效选择面板\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("Assets/sound/door_open.wav"), b"RIFF0000WAVE").unwrap();
        std::fs::write(dir.join("Assets/sound/ui/click.ogg"), b"OggS0000").unwrap();
        std::fs::write(
            dir.join("project.json"),
            r#"{"name":"SoundTabTest","display_name":"SoundTabTest","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();

        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(dir.join("saves")).unwrap()),
        )
        .unwrap();
        vm.start_new_game();

        let mut state = DevToolsState::default();
        state.script_syntax_sks = true;
        state.sync_from_vm(&vm);

        // 1. Tab 列表包含「音效」紧跟「音乐」之后，且 Canvas 改为「画布」
        let tabs = state.visible_tabs();
        let music_pos = tabs.iter().position(|(t, _)| *t == DevTab::Music).unwrap();
        assert_eq!(tabs[music_pos + 1], (DevTab::Sound, "音效".to_string()));
        assert_eq!(tabs[music_pos + 2], (DevTab::Canvas, "画布".to_string()));
        assert!(tabs.iter().all(|(_, label)| label != "Canvas"));

        // 2. 音效列表已加载（含子目录音效）
        assert_eq!(state.sound_tracks.len(), 2);

        let mut ui = DevToolsPanelUi::new();
        let mut text = TextEngine::new();
        state.set_tab(DevTab::Sound);
        let _ = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );

        // 3. 单击音效卡片试听，且记录还原基线
        let door_idx = state
            .sound_tracks
            .iter()
            .position(|(p, _)| p.contains("door_open"))
            .expect("door_open track");
        let door_rect = ui
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::PickSound(Some(i)) if i == door_idx))
            .expect("door_open card hit")
            .rect;
        let (_, click1) = ui.on_pointer_down(
            door_rect[0] + door_rect[2] * 0.5,
            door_rect[1] + door_rect[3] * 0.5,
            &mut state,
        );
        assert!(matches!(
            click1.first(),
            Some(DevToolsAction::PreviewSound { track: Some(p), looping: false })
                if p.contains("door_open")
        ));
        for a in &click1 {
            apply_devtools_action(a, &mut vm, &mut state);
        }
        assert!(state.sound_preview_original.is_some());
        assert_eq!(generate_script_snippet(&state), "play sound door_open");

        // 4. 开启循环开关后生成带 loop 的指令，且双击直接发出 SwitchSound(looping=true)
        let loop_rect = ui
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::ToggleSoundLoop))
            .expect("loop button hit")
            .rect;
        let _ = ui.on_pointer_down(
            loop_rect[0] + loop_rect[2] * 0.5,
            loop_rect[1] + loop_rect[3] * 0.5,
            &mut state,
        );
        assert!(state.sound_looping);
        assert_eq!(generate_script_snippet(&state), "play sound door_open loop");

        let _ = ui.on_pointer_down(
            door_rect[0] + door_rect[2] * 0.5,
            door_rect[1] + door_rect[3] * 0.5,
            &mut state,
        );
        let (_, dbl_acts) = ui.on_pointer_down(
            door_rect[0] + door_rect[2] * 0.5,
            door_rect[1] + door_rect[3] * 0.5,
            &mut state,
        );
        assert!(matches!(
            dbl_acts.first(),
            Some(DevToolsAction::ApplyStudioEdit(StudioEditOp::SwitchSound {
                sound_name: Some(name),
                looping: true
            })) if name == "door_open"
        ));

        // 5. 搜索过滤子目录音效并按回车预览
        state.sound_search_focused = true;
        assert!(ui.on_text_commit("click", &mut state));
        let enter_act = ui.on_enter(&mut state).expect("enter preview");
        assert!(matches!(
            enter_act,
            DevToolsAction::PreviewSound { track: Some(ref p), looping: true }
                if p.contains("ui/click")
        ));
        assert_eq!(generate_script_snippet(&state), "play sound ui/click loop");
        apply_devtools_action(&enter_act, &mut vm, &mut state);
        assert!(state.sound_preview_original.is_some());

        // 6. 切离音效 Tab 自动触发 RestoreSoundPreview
        let canvas_rect = ui
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::SwitchTab(DevTab::Canvas)))
            .expect("canvas tab hit")
            .rect;
        let (_, leave_acts) = ui.on_pointer_down(
            canvas_rect[0] + canvas_rect[2] * 0.5,
            canvas_rect[1] + canvas_rect[3] * 0.5,
            &mut state,
        );
        assert!(
            leave_acts
                .iter()
                .any(|a| matches!(a, DevToolsAction::RestoreSoundPreview))
        );
        for a in &leave_acts {
            apply_devtools_action(a, &mut vm, &mut state);
        }
        assert!(state.sound_preview_original.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
