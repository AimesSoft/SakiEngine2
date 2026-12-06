//! 零第三方 GUI 框架的原生 GPU 调试面板与游戏内 `F12` 浮窗渲染器。
//!
//! 同一套 `DevToolsPanelUi` 同时驱动：
//! 1. 独立运行时（`saki_runtime`）中按 `F12` / `Shift+D` 呼出的右侧毛玻璃调试抽屉；
//! 2. 启动器（`saki_launcher`）工作台右下角的五大可视化预览面板（当前角色 / 差分 / 背景 / 音乐 / Canvas + 日志）。

use std::collections::HashMap;
use std::io::Cursor;
use std::time::Instant;

use saki_renderer::{TextureKey, UiDrawCommand};
use saki_ui_native::text::TextEngine;
use saki_vm::{CanvasCatalogInfo, GameVm};

use crate::state::{
    DevTab, DevToolsAction, DevToolsState, SnippetKind, StudioEditOp, generate_script_snippet,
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
    ExprLayer1(String),
    ExprLayer2(String),
    ClearLayer2,
    Background(usize),
    Music(Option<usize>),
    Canvas(Option<String>),
}

#[derive(Debug, Clone)]
enum HitAction {
    SwitchTab(DevTab),
    CloseDrawer,
    HotReload,
    PickSpeaker(Option<String>),
    CycleExprChar(isize),
    SelectPose(String, usize),
    PickExprLayer1(String, usize, String),
    PickExprLayer2(String),
    ClearExprLayer2,
    PickBackground(usize),
    PickMusic(Option<usize>),
    PickCanvas(Option<String>),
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
    panel_rect: [f32; 4],
    body_rect: [f32; 4],
    body_max_scroll: f32,
    pointer: [f32; 2],
    hits: Vec<HitRegion>,
    hovered_idx: Option<usize>,
    last_click: Option<(DoubleClickTarget, Instant)>,
    last_layer2_toggle_added: bool,
    tex_key_cache: HashMap<String, TextureKey>,
    tex_dim_cache: HashMap<String, Option<(u32, u32)>>,
}

impl DevToolsPanelUi {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_theme(&mut self, theme: DevToolsTheme) {
        self.theme = theme;
    }

    pub fn invalidate_texture_cache(&mut self) {
        self.tex_key_cache.clear();
        self.tex_dim_cache.clear();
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
        if !point_in_rect(self.pointer[0], self.pointer[1], self.body_rect) {
            return false;
        }
        let ti = state.tab_index();
        state.scroll_offsets[ti] =
            (state.scroll_offsets[ti] - delta_y * 36.0).clamp(0.0, self.body_max_scroll);
        true
    }

    /// 按下 Esc 取消正在进行的音乐试听或 Canvas 实时预览并还原原始状态。
    pub fn on_escape(&mut self, state: &mut DevToolsState) -> Vec<DevToolsAction> {
        let mut actions = Vec::new();
        if state.music_preview_original.is_some() {
            actions.push(DevToolsAction::RestoreMusicPreview);
        }
        if state.canvas_preview_original.is_some() {
            actions.push(DevToolsAction::RestoreCanvasPreview);
        }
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
            return (false, Vec::new());
        }
        let mut actions = Vec::new();
        let Some(idx) = self.hit_index(x, y) else {
            return (true, actions);
        };
        let hit = self.hits[idx].action.clone();
        match hit {
            HitAction::SwitchTab(next_tab) => {
                let prev_tab = state.tab;
                if prev_tab != next_tab {
                    if prev_tab == DevTab::Music && state.music_preview_original.is_some() {
                        actions.push(DevToolsAction::RestoreMusicPreview);
                    }
                    if prev_tab == DevTab::Canvas && state.canvas_preview_original.is_some() {
                        actions.push(DevToolsAction::RestoreCanvasPreview);
                    }
                    self.last_click = None;
                    state.set_tab(next_tab);
                }
            }
            HitAction::CloseDrawer => {
                if state.music_preview_original.is_some() {
                    actions.push(DevToolsAction::RestoreMusicPreview);
                }
                if state.canvas_preview_original.is_some() {
                    actions.push(DevToolsAction::RestoreCanvasPreview);
                }
                state.open = false;
                actions.push(DevToolsAction::CloseDrawer);
            }
            HitAction::HotReload => {
                self.tex_key_cache.clear();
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
                    state.char_idx = (state.char_idx as isize + delta).rem_euclid(len) as usize;
                    state.char_manual_override = true;
                    state.normalize_char_group_selections();
                    if state.script_syntax_sks {
                        state.char_position = state.default_pose_for_active_char().to_string();
                    }
                    state.snippet_kind = SnippetKind::Character;
                    self.last_click = None;
                }
            }
            HitAction::SelectPose(gname, pidx) => {
                state.char_group_selections.insert(gname, pidx);
                state.snippet_kind = SnippetKind::Character;
                self.last_click = None;
                if let Some(tag) = state.active_character_tag().map(str::to_string) {
                    let pos = if state.script_syntax_sks {
                        state.effective_sks_pose_id_for_active_char()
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
                        state.effective_sks_pose_id_for_active_char()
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
                            state.effective_sks_pose_id_for_active_char()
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
                        state.effective_sks_pose_id_for_active_char()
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
            HitAction::PickBackground(bidx) => {
                if bidx < state.backgrounds.len() {
                    state.bg_idx = bidx;
                    state.snippet_kind = SnippetKind::Background;
                    let raw_name = state.backgrounds[bidx].clone();
                    let clean_name = raw_name
                        .strip_prefix("bg ")
                        .unwrap_or(&raw_name)
                        .to_string();
                    let low = raw_name.to_ascii_lowercase();
                    state.bg_lighting = if low.ends_with("-yuu") || low.ends_with(" dusk") {
                        "dusk".into()
                    } else if low.ends_with("-yoru") || low.ends_with(" night") {
                        "night".into()
                    } else {
                        "none".into()
                    };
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
            HitAction::ClearLogs => {
                state.logs.clear();
            }
            HitAction::CopySnippet => {
                actions.push(DevToolsAction::CopySnippet(generate_script_snippet(state)));
            }
            HitAction::InsertCurrentLine => {
                if state.script_syntax_sks {
                    if let Some(op) = state.current_studio_edit_op() {
                        if matches!(op, StudioEditOp::SwitchMusic { .. }) {
                            state.music_preview_original = None;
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

    pub fn on_text_commit(&self, _text: &str, _state: &mut DevToolsState) -> bool {
        false
    }

    pub fn on_backspace(&self, _state: &mut DevToolsState) -> bool {
        false
    }

    pub fn on_enter(&self, _state: &mut DevToolsState) -> Option<DevToolsAction> {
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
        let cleaned = rel_path.trim().trim_start_matches('/');
        let key = vm
            .assets
            .resolve_disk_path(cleaned)
            .or_else(|| {
                if !cleaned.to_ascii_lowercase().starts_with("assets/") {
                    vm.assets.resolve_disk_path(&format!("Assets/{cleaned}"))
                } else {
                    None
                }
            })
            .map(|p| TextureKey::FilePath(p.to_string_lossy().into_owned()))
            .unwrap_or_else(|| TextureKey::Asset(cleaned.to_string()));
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
            });
        } else {
            push_quad(&mut cmds, rect, pal.bg_panel, [0.0; 4], 0.0, 0.0);
            push_quad(&mut cmds, [px, py, 1.0, ph], pal.border, [0.0; 4], 0.0, 0.0);
        }

        let wide = !is_floating_drawer && pw >= 480.0;
        let pad = 8.0;
        let inner_w = (pw - pad * 2.0).max(80.0);
        let mut y = py + if wide { 0.0 } else { 8.0 };

        let tabs = [
            (DevTab::Speaker, "当前角色"),
            (DevTab::Expression, "差分"),
            (DevTab::Background, "背景"),
            (DevTab::Music, "音乐"),
            (DevTab::Canvas, "Canvas"),
            (DevTab::Logs, "日志"),
        ];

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
            let reload_w = 58.0;
            let avail_tab_w = (pw - pad * 2.0 - reload_w - 8.0).max(200.0);
            let mut tx = px + pad;
            for (t, label) in tabs.iter() {
                let base_w: f32 = match *t {
                    DevTab::Speaker => 66.0,
                    DevTab::Canvas => 60.0,
                    _ => 48.0,
                };
                let tw = base_w.min(avail_tab_w / tabs.len() as f32 + 12.0);
                let tr = [tx, y, tw, tab_h];
                let active = state.tab == *t;
                let hovered = point_in_rect(self.pointer[0], self.pointer[1], tr);
                if hovered && !active {
                    push_quad(&mut cmds, tr, pal.tab_hover, [0.0; 4], 0.0, 0.0);
                }
                if active {
                    push_quad(
                        &mut cmds,
                        [tx + 5.0, y + tab_h - 2.0, (tw - 10.0).max(8.0), 2.0],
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
                tx += tw + 2.0;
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
            let tab_w = inner_w / tabs.len() as f32;
            for (i, (t, label)) in tabs.iter().enumerate() {
                let tx = px + pad + i as f32 * tab_w;
                let tr = [tx, y, tab_w, tab_h];
                let active = state.tab == *t;
                let hovered = point_in_rect(self.pointer[0], self.pointer[1], tr);
                if hovered && !active {
                    push_quad(&mut cmds, tr, pal.tab_hover, [0.0; 4], 0.0, 0.0);
                }
                if active {
                    push_quad(
                        &mut cmds,
                        [tx + 4.0, y + tab_h - 2.0, (tab_w - 8.0).max(6.0), 2.0],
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
                    10.5,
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
            }
            y += tab_h + 4.0;
        }

        // 差分 Tab 顶部固定紧凑角色+姿势切换栏
        if state.tab == DevTab::Expression {
            y = self.render_expression_toolbar(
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
        let scroll = state.scroll_offsets[ti];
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
            DevTab::Canvas => self.render_canvas_tab(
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
        };
        cmds.push(UiDrawCommand::PopClip);

        let content_h = (content_end_y - content_start_y).max(0.0);
        self.body_max_scroll = (content_h - body_rect[3]).max(0.0);
        if state.scroll_offsets[ti] > self.body_max_scroll {
            state.scroll_offsets[ti] = self.body_max_scroll;
        }

        // 右侧细滚动条
        if self.body_max_scroll > 1.0 && content_h > 1.0 {
            let ratio = (body_rect[3] / content_h).clamp(0.12, 1.0);
            let bar_h = (body_rect[3] * ratio).max(18.0);
            let prog = (state.scroll_offsets[ti] / self.body_max_scroll).clamp(0.0, 1.0);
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
        let pal = palette(self.theme);
        let [rx, ry, rw, rh] = rect;
        push_quad(
            cmds,
            [rx, ry + rh - 1.0, rw, 1.0],
            pal.border,
            [0.0; 4],
            0.0,
            0.0,
        );

        let btn_h = 20.0;
        let by = ry + (rh - btn_h) * 0.5 - 1.0;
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
                truncate_chars(&disp, 12)
            } else {
                truncate_chars(&format!("{disp} ({tag})"), 14)
            }
        } else {
            "无立绘角色".into()
        };
        let name_w = (rw * 0.28).clamp(84.0, 140.0);
        push_quad(
            cmds,
            [x, by, name_w, btn_h],
            pal.card,
            pal.border,
            1.0,
            pal.corner_radius,
        );
        push_text(
            cmds,
            text,
            &char_label,
            [x + 4.0, by, name_w - 8.0, btn_h],
            10.6,
            600,
            "center",
            pal.text_bright,
            true,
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

        // 右侧：若存在第二层差分则提供「清除第二层」按钮
        let has_layer2 = state
            .characters
            .get(state.char_idx)
            .is_some_and(|c| !c.standalone_attrs.is_empty());
        let clear_w = if has_layer2 { 72.0 } else { 0.0 };
        let pose_limit_x = rx + rw - if clear_w > 0.0 { clear_w + 6.0 } else { 0.0 };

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

        // 中部：姿势快捷切换条（pose1 / pose2 / ...）
        if let Some(ch) = state.characters.get(state.char_idx) {
            if let Some((gname, poses)) = ch.groups.iter().find(|(g, _)| {
                matches!(g.as_str(), "pose" | "base" | "body" | "outfit")
            }) {
                let cur_pidx = state
                    .char_group_selections
                    .get(gname)
                    .copied()
                    .unwrap_or(0);
                for (pi, p_label) in poses.iter().enumerate() {
                    let pw = (p_label.chars().count() as f32 * 6.5 + 14.0).clamp(40.0, 76.0);
                    if x + pw > pose_limit_x {
                        break;
                    }
                    self.draw_button(
                        cmds,
                        text,
                        [x, by, pw, btn_h],
                        None,
                        &truncate_chars(p_label, 10),
                        10.2,
                        pi == cur_pidx,
                        false,
                        HitAction::SelectPose(gname.clone(), pi),
                        pixel_scale,
                    );
                    x += pw + 4.0;
                }
            }
        }

        ry + rh + 4.0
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

        let mut y = start_y + 2.0;

        // 第一层差分网格
        let expr_group = ch
            .groups
            .iter()
            .find(|(g, _)| matches!(g.as_str(), "expr" | "expression" | "face"));

        if let Some((gname, exprs)) = expr_group {
            let cur_eidx = state
                .char_group_selections
                .get(gname)
                .copied()
                .unwrap_or(0);
            for (ei, expr_name) in exprs.iter().enumerate() {
                let row = ei / cols;
                let col = ei % cols;
                let cx = clip[0] + col as f32 * (cw + gap);
                let cy = y + row as f32 * (card_h + gap);
                if cy + card_h < clip[1] - 4.0 || cy > clip[1] + clip[3] + 4.0 {
                    continue;
                }
                let card_r = [cx, cy, cw, card_h];
                let thumb_r = [cx + 1.0, cy + 1.0, cw - 2.0, thumb_h - 1.0];
                let label_r = [cx + 4.0, cy + thumb_h, cw - 8.0, label_h];
                let selected = ei == cur_eidx;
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
                self.draw_portrait_layers_thumb(cmds, thumb_r, &layers, vm);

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
                    action: HitAction::PickExprLayer1(gname.clone(), ei, expr_name.clone()),
                });
            }
            let rows = (exprs.len() + cols - 1) / cols;
            y += rows as f32 * (card_h + gap) + 4.0;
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
            y += card_h + gap + 4.0;
        }

        // 第二层叠加差分（--*）分区
        if !ch.standalone_attrs.is_empty() {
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
                self.draw_portrait_layers_thumb(cmds, thumb_r, &layers, vm);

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

    // ==================== ⑤ Canvas 可视化卡片网格（实时舞台预览） ====================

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
                    "隐藏 Canvas",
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

    // ==================== ⑥ 日志（Logs） ====================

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
        "Canvas"
    } else {
        trimmed
    }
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
}
