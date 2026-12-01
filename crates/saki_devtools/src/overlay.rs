//! 零第三方 GUI 框架的原生 GPU 调试面板与游戏内 `F12` 浮窗渲染器。
//!
//! 同一套 `DevToolsPanelUi` 同时驱动：
//! 1. 独立运行时（`saki_runtime`）中按 `F12` / `Shift+D` 呼出的右侧毛玻璃调试抽屉；
//! 2. 启动器（`saki_launcher`）Unity 式工作台右侧的「舞台调试器」检查面板。

use saki_renderer::{TextureKey, UiDrawCommand};
use saki_ui_native::text::TextEngine;
use saki_vm::GameVm;

use crate::state::{DevTab, DevToolsAction, DevToolsState, SnippetKind, generate_script_snippet};

/// 调试面板配色主题。
///
/// 游戏内 `F12` 浮窗默认使用 `Dark`；启动器工作台可切换为暖纸+莫兰迪矿物青浅色主题 `Light`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DevToolsTheme {
    #[default]
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy)]
struct DevToolsPalette {
    bg_drawer: [f32; 4],
    bg_panel: [f32; 4],
    bg_tab_bar: [f32; 4],
    bg_footer: [f32; 4],
    card: [f32; 4],
    code_bg: [f32; 4],
    input_bg: [f32; 4],
    border: [f32; 4],
    border_strong: [f32; 4],
    text: [f32; 4],
    text_bright: [f32; 4],
    muted: [f32; 4],
    code: [f32; 4],
    accent: [f32; 4],
    accent_hov: [f32; 4],
    accent_border: [f32; 4],
    accent_btn_border: [f32; 4],
    accent_text: [f32; 4],
    seg_active_border: [f32; 4],
    seg_active_border_w: f32,
    primary: [f32; 4],
    primary_hov: [f32; 4],
    primary_border: [f32; 4],
    primary_text: [f32; 4],
    gold_bg: [f32; 4],
    gold_border: [f32; 4],
    btn: [f32; 4],
    btn_hov: [f32; 4],
    danger: [f32; 4],
    danger_hov: [f32; 4],
    danger_border: [f32; 4],
    danger_text: [f32; 4],
    danger_text_hov: [f32; 4],
    tab_hover: [f32; 4],
    seg_hover: [f32; 4],
    scrollbar: [f32; 4],
    checkbox_dot: [f32; 4],
    corner_radius: f32,
}

fn palette(theme: DevToolsTheme) -> DevToolsPalette {
    match theme {
        DevToolsTheme::Dark => DevToolsPalette {
            // VS Code Dark Modern + Godot Inspector 护眼扁平色板（低对比、无底噪、零刺眼蓝块）
            bg_drawer: [0.102, 0.102, 0.108, 0.94],
            bg_panel: [0.094, 0.094, 0.098, 1.0], // #181818
            bg_tab_bar: [0.094, 0.094, 0.098, 1.0],
            bg_footer: [0.082, 0.082, 0.086, 1.0],
            card: [0.145, 0.145, 0.150, 1.0], // #252526 一体化属性槽底
            code_bg: [0.118, 0.118, 0.124, 1.0],
            input_bg: [0.05, 0.06, 0.085, 1.0],
            border: [0.185, 0.185, 0.195, 1.0], // #2f2f32 极淡细边
            border_strong: [0.24, 0.24, 0.255, 1.0],
            text: [0.82, 0.82, 0.84, 1.0], // #d1d1d6 护眼柔白
            text_bright: [0.94, 0.94, 0.95, 1.0],
            muted: [0.55, 0.55, 0.58, 1.0], // #8c8c94
            code: [0.62, 0.81, 0.96, 1.0],
            accent: [0.22, 0.225, 0.245, 1.0], // 低调选中灰（绝不刺眼）
            accent_hov: [0.27, 0.275, 0.30, 1.0],
            accent_border: [0.216, 0.580, 1.0, 0.92], // #3794ff 仅用于 2px 细指示线
            accent_btn_border: [0.185, 0.185, 0.195, 1.0],
            accent_text: [0.94, 0.94, 0.95, 1.0],
            seg_active_border: [0.0; 4],
            seg_active_border_w: 0.0,
            primary: [0.055, 0.388, 0.612, 1.0], // #0e639c VS Code 克制主蓝
            primary_hov: [0.067, 0.467, 0.733, 1.0], // #1177bb
            primary_border: [0.12, 0.48, 0.74, 1.0],
            primary_text: [0.94, 0.94, 0.95, 1.0],
            gold_bg: [0.19, 0.20, 0.22, 1.0],
            gold_border: [0.216, 0.580, 1.0, 0.65],
            btn: [0.165, 0.165, 0.173, 1.0], // #2a2a2c 扁平微灰
            btn_hov: [0.215, 0.218, 0.230, 1.0],
            danger: [0.165, 0.165, 0.173, 1.0],
            danger_hov: [0.34, 0.16, 0.16, 1.0],
            danger_border: [0.26, 0.20, 0.20, 1.0],
            danger_text: [0.82, 0.82, 0.84, 1.0],
            danger_text_hov: [0.94, 0.94, 0.95, 1.0],
            tab_hover: [1.0, 1.0, 1.0, 0.04],
            seg_hover: [1.0, 1.0, 1.0, 0.05],
            scrollbar: [1.0, 1.0, 1.0, 0.24],
            checkbox_dot: [0.82, 0.82, 0.84, 1.0],
            corner_radius: 2.0,
        },
        DevToolsTheme::Light => DevToolsPalette {
            // 暖纸 + 莫兰迪矿物青 + 0px 锐利直角浅色主题
            bg_drawer: [0.957, 0.945, 0.910, 0.96],       // #F4F1E8
            bg_panel: [0.957, 0.945, 0.910, 1.0],         // #F4F1E8
            bg_tab_bar: [0.957, 0.945, 0.910, 1.0],       // #F4F1E8
            bg_footer: [0.957, 0.945, 0.910, 1.0],        // #F4F1E8
            card: [0.980, 0.973, 0.949, 1.0],             // #FAF8F2
            code_bg: [0.933, 0.910, 0.847, 1.0],          // #EEE8D8
            input_bg: [0.980, 0.973, 0.949, 1.0],         // #FAF8F2
            border: [0.835, 0.816, 0.765, 1.0],           // #D5D0C3 内部分割暖石线
            border_strong: [0.169, 0.271, 0.247, 1.0],    // #2B453F 主框架边框
            text: [0.118, 0.208, 0.188, 1.0],             // #1E3530 主文字
            text_bright: [0.118, 0.208, 0.188, 1.0],      // #1E3530
            muted: [0.286, 0.369, 0.349, 1.0],            // #495E59 次要文字
            code: [0.137, 0.361, 0.412, 1.0],             // #235C69 深青代码字
            accent: [0.886, 0.937, 0.945, 1.0],           // #E2EFF1 高亮选中底
            accent_hov: [0.808, 0.894, 0.906, 1.0],       // #CEE4E7
            accent_border: [0.243, 0.573, 0.659, 1.0],    // #3E92A8
            accent_btn_border: [0.243, 0.573, 0.659, 1.0], // #3E92A8
            accent_text: [0.137, 0.361, 0.412, 1.0],      // #235C69 深青字
            seg_active_border: [0.243, 0.573, 0.659, 1.0], // #3E92A8
            seg_active_border_w: 1.0,
            primary: [0.173, 0.447, 0.510, 1.0],          // #2C7282 主 CTA
            primary_hov: [0.137, 0.361, 0.412, 1.0],      // #235C69
            primary_border: [0.118, 0.208, 0.188, 1.0],   // #1E3530
            primary_text: [0.980, 0.973, 0.949, 1.0],     // #FAF8F2 纯暖白字
            gold_bg: [0.886, 0.937, 0.945, 1.0],          // #E2EFF1
            gold_border: [0.243, 0.573, 0.659, 0.85],     // #3E92A8
            btn: [0.980, 0.973, 0.949, 1.0],              // #FAF8F2
            btn_hov: [0.902, 0.933, 0.929, 1.0],          // #E6EEED
            danger: [0.965, 0.902, 0.902, 1.0],           // #F6E6E6
            danger_hov: [0.933, 0.835, 0.835, 1.0],       // #EED5D5
            danger_border: [0.722, 0.290, 0.290, 1.0],    // #B84A4A
            danger_text: [0.722, 0.290, 0.290, 1.0],      // #B84A4A
            danger_text_hov: [0.580, 0.196, 0.196, 1.0],  // #943232
            tab_hover: [0.902, 0.933, 0.929, 1.0],        // #E6EEED
            seg_hover: [0.902, 0.933, 0.929, 1.0],        // #E6EEED
            scrollbar: [0.169, 0.271, 0.247, 0.24],       // rgba(43, 69, 63, 0.24)
            checkbox_dot: [0.980, 0.973, 0.949, 1.0],     // #FAF8F2
            corner_radius: 0.0,
        },
    }
}

#[derive(Debug, Clone)]
enum HitAction {
    SwitchTab(DevTab),
    CloseDrawer,
    HotReload,
    CycleChar(isize),
    CycleCharGroup(String, isize),
    ToggleExtra(String),
    SetPosition(String),
    SetTransition(String),
    ApplyChar,
    ClearAllChars,
    CycleBg(isize),
    SetLighting(String),
    #[allow(dead_code)]
    ApplyBg,
    CycleCgGroup(isize),
    CycleCgVariant(isize),
    ApplyCg,
    ApplyCinematic(Option<String>),
    SelectAndPlayMusic(usize),
    StopMusic,
    JumpLabel(String),
    SelectVar(String, String),
    FocusVarInput,
    CommitVarEdit,
    ClearLogs,
    CopySnippet,
    InsertSnippet,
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
}

impl DevToolsPanelUi {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_theme(&mut self, theme: DevToolsTheme) {
        self.theme = theme;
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
            (state.scroll_offsets[ti] - delta_y * 32.0).clamp(0.0, self.body_max_scroll);
        true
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
            state.var_input_focused = false;
            return (false, Vec::new());
        }
        let mut actions = Vec::new();
        let Some(idx) = self.hit_index(x, y) else {
            state.var_input_focused = false;
            return (true, actions);
        };
        let hit = self.hits[idx].action.clone();
        if !matches!(hit, HitAction::FocusVarInput) {
            state.var_input_focused = false;
        }
        match hit {
            HitAction::SwitchTab(t) => {
                state.tab = t;
            }
            HitAction::CloseDrawer => {
                state.open = false;
                actions.push(DevToolsAction::CloseDrawer);
            }
            HitAction::HotReload => {
                actions.push(DevToolsAction::HotReload);
            }
            HitAction::CycleChar(delta) => {
                if !state.characters.is_empty() {
                    let len = state.characters.len() as isize;
                    state.char_idx = (state.char_idx as isize + delta).rem_euclid(len) as usize;
                    state.normalize_char_group_selections();
                    state.snippet_kind = SnippetKind::Character;
                    if let Some(tag) = state.active_character_tag().map(str::to_string) {
                        actions.push(DevToolsAction::ApplyCharacter {
                            tag,
                            attrs: state.active_character_attrs(),
                            position: state.char_position.clone(),
                            transition: state.transition.clone(),
                        });
                    }
                }
            }
            HitAction::CycleCharGroup(gname, delta) => {
                if let Some(ch) = state.characters.get(state.char_idx) {
                    if let Some((_, attrs)) = ch.groups.iter().find(|(g, _)| g == &gname) {
                        if !attrs.is_empty() {
                            let cur = state.char_group_selections.get(&gname).copied().unwrap_or(0);
                            let next =
                                (cur as isize + delta).rem_euclid(attrs.len() as isize) as usize;
                            state.char_group_selections.insert(gname, next);
                            state.snippet_kind = SnippetKind::Character;
                            if let Some(tag) = state.active_character_tag().map(str::to_string) {
                                actions.push(DevToolsAction::ApplyCharacter {
                                    tag,
                                    attrs: state.active_character_attrs(),
                                    position: state.char_position.clone(),
                                    transition: state.transition.clone(),
                                });
                            }
                        }
                    }
                }
            }
            HitAction::ToggleExtra(extra) => {
                if !state.char_standalone_selected.remove(&extra) {
                    state.char_standalone_selected.insert(extra);
                }
                state.snippet_kind = SnippetKind::Character;
                if let Some(tag) = state.active_character_tag().map(str::to_string) {
                    actions.push(DevToolsAction::ApplyCharacter {
                        tag,
                        attrs: state.active_character_attrs(),
                        position: state.char_position.clone(),
                        transition: state.transition.clone(),
                    });
                }
            }
            HitAction::SetPosition(pos) => {
                state.char_position = pos;
                state.snippet_kind = SnippetKind::Character;
                if let Some(tag) = state.active_character_tag().map(str::to_string) {
                    actions.push(DevToolsAction::ApplyCharacter {
                        tag,
                        attrs: state.active_character_attrs(),
                        position: state.char_position.clone(),
                        transition: state.transition.clone(),
                    });
                }
            }
            HitAction::SetTransition(tr) => {
                state.transition = tr;
            }
            HitAction::ApplyChar => {
                state.snippet_kind = SnippetKind::Character;
                if let Some(tag) = state.active_character_tag().map(str::to_string) {
                    actions.push(DevToolsAction::ApplyCharacter {
                        tag,
                        attrs: state.active_character_attrs(),
                        position: state.char_position.clone(),
                        transition: state.transition.clone(),
                    });
                }
            }
            HitAction::ClearAllChars => {
                actions.push(DevToolsAction::ClearCharacter(None));
            }
            HitAction::CycleBg(delta) => {
                if !state.backgrounds.is_empty() {
                    let len = state.backgrounds.len() as isize;
                    state.bg_idx = (state.bg_idx as isize + delta).rem_euclid(len) as usize;
                    state.snippet_kind = SnippetKind::Background;
                    if let Some(name) = state.active_background_name().map(str::to_string) {
                        let low = name.to_ascii_lowercase();
                        state.bg_lighting = if low.ends_with("-yuu") || low.ends_with(" dusk") {
                            "dusk".into()
                        } else if low.ends_with("-yoru") || low.ends_with(" night") {
                            "night".into()
                        } else {
                            "none".into()
                        };
                        actions.push(DevToolsAction::ApplyBackground {
                            name,
                            lighting: state.bg_lighting.clone(),
                            transition: state.transition.clone(),
                        });
                    }
                }
            }
            HitAction::SetLighting(l) => {
                state.bg_lighting = l;
                state.snippet_kind = SnippetKind::Background;
                if let Some(name) = state.active_background_name().map(str::to_string) {
                    actions.push(DevToolsAction::ApplyBackground {
                        name,
                        lighting: state.bg_lighting.clone(),
                        transition: state.transition.clone(),
                    });
                }
            }
            HitAction::ApplyBg => {
                state.snippet_kind = SnippetKind::Background;
                if let Some(name) = state.active_background_name().map(str::to_string) {
                    actions.push(DevToolsAction::ApplyBackground {
                        name,
                        lighting: state.bg_lighting.clone(),
                        transition: state.transition.clone(),
                    });
                }
            }
            HitAction::CycleCgGroup(delta) => {
                if !state.cgs.is_empty() {
                    let len = state.cgs.len() as isize;
                    state.cg_group_idx =
                        (state.cg_group_idx as isize + delta).rem_euclid(len) as usize;
                    state.cg_variant_idx = 0;
                    state.snippet_kind = SnippetKind::Cg;
                    if let Some(name) = state.active_cg_name().map(str::to_string) {
                        actions.push(DevToolsAction::ApplyCg {
                            name,
                            transition: state.transition.clone(),
                        });
                    }
                }
            }
            HitAction::CycleCgVariant(delta) => {
                if let Some((_, vars)) = state.cgs.get(state.cg_group_idx) {
                    if !vars.is_empty() {
                        let len = vars.len() as isize;
                        state.cg_variant_idx =
                            (state.cg_variant_idx as isize + delta).rem_euclid(len) as usize;
                        state.snippet_kind = SnippetKind::Cg;
                        if let Some(name) = state.active_cg_name().map(str::to_string) {
                            actions.push(DevToolsAction::ApplyCg {
                                name,
                                transition: state.transition.clone(),
                            });
                        }
                    }
                }
            }
            HitAction::ApplyCg => {
                state.snippet_kind = SnippetKind::Cg;
                if let Some(name) = state.active_cg_name().map(str::to_string) {
                    actions.push(DevToolsAction::ApplyCg {
                        name,
                        transition: state.transition.clone(),
                    });
                }
            }
            HitAction::ApplyCinematic(clip) => {
                state.active_cinematic = clip.clone();
                state.snippet_kind = SnippetKind::Cinematic;
                actions.push(DevToolsAction::ApplyCinematic {
                    clip_id: clip,
                    opacity: state.cinematic_opacity,
                });
            }
            HitAction::SelectAndPlayMusic(midx) => {
                if let Some((path, _)) = state.music_tracks.get(midx) {
                    state.music_idx = midx;
                    state.snippet_kind = SnippetKind::Music;
                    actions.push(DevToolsAction::PlayMusic(path.clone()));
                }
            }
            HitAction::StopMusic => {
                state.snippet_kind = SnippetKind::Music;
                actions.push(DevToolsAction::StopMusic);
            }
            HitAction::JumpLabel(lbl) => {
                actions.push(DevToolsAction::JumpLabel(lbl));
            }
            HitAction::SelectVar(k, v) => {
                state.selected_var_key = Some(k);
                state.var_edit_buf = v;
                state.var_input_focused = true;
            }
            HitAction::FocusVarInput => {
                state.var_input_focused = true;
            }
            HitAction::CommitVarEdit => {
                if let Some(key) = state.selected_var_key.clone() {
                    actions.push(DevToolsAction::SetVar {
                        key,
                        value: state.var_edit_buf.clone(),
                    });
                }
            }
            HitAction::ClearLogs => {
                state.logs.clear();
            }
            HitAction::CopySnippet => {
                actions.push(DevToolsAction::CopySnippet(generate_script_snippet(state)));
            }
            HitAction::InsertSnippet => {
                actions.push(DevToolsAction::InsertSnippet {
                    snippet: generate_script_snippet(state),
                    auto_save_reload: state.insert_auto_reload,
                });
            }
            HitAction::ToggleInsertAutoReload => {
                state.insert_auto_reload = !state.insert_auto_reload;
            }
        }
        (true, actions)
    }

    pub fn on_text_commit(&self, text: &str, state: &mut DevToolsState) -> bool {
        if !state.var_input_focused {
            return false;
        }
        state.var_edit_buf.push_str(text);
        true
    }

    pub fn on_backspace(&self, state: &mut DevToolsState) -> bool {
        if !state.var_input_focused {
            return false;
        }
        state.var_edit_buf.pop();
        true
    }

    pub fn on_enter(&self, state: &mut DevToolsState) -> Option<DevToolsAction> {
        if !state.var_input_focused {
            return None;
        }
        let key = state.selected_var_key.clone()?;
        state.var_input_focused = false;
        Some(DevToolsAction::SetVar {
            key,
            value: state.var_edit_buf.clone(),
        })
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

    /// 渲染游戏内 `F12` 右侧毛玻璃调试抽屉（宽度 380px，贴右边缘）。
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
            [900.0, 0.0, 380.0, 720.0],
            state,
            vm,
            text,
            pixel_scale,
            true,
            false,
        )
    }

    /// 渲染嵌入式右侧舞台调试面板（供工作台或浮窗复用）。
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

        // 面板底板：独立 F12 抽屉画毛玻璃；嵌入工作台时使用当前主题面板底色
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

        let wide = !is_floating_drawer && pw >= 520.0;
        let pad = 10.0;
        let inner_w = (pw - pad * 2.0).max(80.0);
        let mut y = py + if wide { 0.0 } else { 8.0 };

        let tabs = [
            (DevTab::Stage, "舞台"),
            (DevTab::Media, "滤镜/BGM"),
            (DevTab::Jump, "跳转"),
            (DevTab::Vars, "变量"),
            (DevTab::Logs, "日志"),
        ];

        if wide {
            // 宽屏嵌入式（工作台下方 Dock）：单行紧凑子分页栏（左侧 5 个无框下划线 Tab + 右侧热重载）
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
            let mut tx = px + 8.0;
            for (t, label) in tabs.iter() {
                let tw = (label.chars().count() as f32 * 9.5 + 22.0).clamp(52.0, 84.0);
                let tr = [tx, y, tw, tab_h];
                let active = state.tab == *t;
                let hovered = point_in_rect(self.pointer[0], self.pointer[1], tr);
                if hovered && !active {
                    push_quad(&mut cmds, tr, pal.tab_hover, [0.0; 4], 0.0, 0.0);
                }
                if active {
                    push_quad(
                        &mut cmds,
                        [tx + 6.0, y + tab_h - 2.0, (tw - 12.0).max(8.0), 2.0],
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
            let reload_w = 64.0;
            self.draw_button(
                &mut cmds,
                text,
                [px + pw - pad - reload_w, y + 4.0, reload_w, 20.0],
                None,
                "热重载",
                10.8,
                false,
                false,
                HitAction::HotReload,
                pixel_scale,
            );
            y += tab_h + 6.0;
        } else {
            // 1. 顶部标题栏（窄屏抽屉）
            let header_h = 28.0;
            let title_str = if is_floating_drawer {
                "F12 舞台调试器"
            } else {
                "舞台调试器"
            };
            push_text(
                &mut cmds,
                text,
                title_str,
                [px + pad, y, inner_w - 110.0, header_h],
                13.5,
                600,
                "left",
                pal.text,
                true,
                pixel_scale,
            );

            let reload_w = if is_floating_drawer { 68.0 } else { 72.0 };
            let close_w = if is_floating_drawer { 26.0 } else { 0.0 };
            let reload_x =
                px + pw - pad - reload_w - if close_w > 0.0 { close_w + 6.0 } else { 0.0 };
            self.draw_button(
                &mut cmds,
                text,
                [reload_x, y + 2.0, reload_w, 24.0],
                None,
                "热重载",
                11.5,
                false,
                false,
                HitAction::HotReload,
                pixel_scale,
            );
            if is_floating_drawer {
                self.draw_button(
                    &mut cmds,
                    text,
                    [px + pw - pad - close_w, y + 2.0, close_w, 24.0],
                    None,
                    "×",
                    13.0,
                    false,
                    false,
                    HitAction::CloseDrawer,
                    pixel_scale,
                );
            }
            y += header_h + 6.0;

            // 2. 分页栏（5 个无框纯文字下划线 Tab，对标 VS Code / Godot Inspector）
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
                        [tx + 6.0, y + tab_h - 2.0, (tab_w - 12.0).max(8.0), 2.0],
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
            }
            y += tab_h + 6.0;
        }

        // 3. 底部固定栏（宽屏单行紧凑栏 34px，窄屏两行栏）
        let footer_h = if wide {
            34.0
        } else if show_insert_button {
            86.0
        } else {
            66.0
        };
        let footer_y = py + ph - footer_h;
        let body_rect = [px + pad, y, inner_w, (footer_y - y - 6.0).max(40.0)];
        self.body_rect = body_rect;

        // 4. 可滚动主体内容
        let ti = state.tab_index();
        let scroll = state.scroll_offsets[ti];
        cmds.push(UiDrawCommand::PushClip(body_rect));
        let content_start_y = body_rect[1] - scroll;
        let content_end_y = match state.tab {
            DevTab::Stage if wide => self.render_stage_tab_wide(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
                text,
                pixel_scale,
            ),
            DevTab::Stage => self.render_stage_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
                text,
                pixel_scale,
            ),
            DevTab::Media => self.render_media_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
                text,
                pixel_scale,
            ),
            DevTab::Jump => self.render_jump_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
                vm,
                text,
                pixel_scale,
            ),
            DevTab::Vars => self.render_vars_tab(
                &mut cmds,
                body_rect,
                content_start_y,
                state,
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
        state.scroll_offsets[ti] = state.scroll_offsets[ti].clamp(0.0, self.body_max_scroll);

        // 滚动条指示细线
        if self.body_max_scroll > 1.0 {
            let ratio = (body_rect[3] / content_h).clamp(0.12, 1.0);
            let thumb_h = body_rect[3] * ratio;
            let frac = state.scroll_offsets[ti] / self.body_max_scroll;
            let thumb_y = body_rect[1] + (body_rect[3] - thumb_h) * frac;
            push_quad(
                &mut cmds,
                [px + pw - 5.0, thumb_y, 3.0, thumb_h],
                pal.scrollbar,
                [0.0; 4],
                0.0,
                pal.corner_radius * 0.75,
            );
        }

        // 5. 渲染底部固定栏（宽屏单行操作条 / 窄屏双行操作条）
        push_quad(
            &mut cmds,
            [px, footer_y, pw, footer_h],
            pal.bg_footer,
            [0.0; 4],
            0.0,
            0.0,
        );
        push_quad(&mut cmds, [px, footer_y, pw, 1.0], pal.border, [0.0; 4], 0.0, 0.0);
        let snippet = generate_script_snippet(state);

        if wide {
            let right_w = if show_insert_button { 222.0 } else { 86.0 };
            let code_w = (inner_w - right_w - 8.0).max(120.0);
            let code_rect = [px + pad, footer_y + 6.0, code_w, 22.0];
            push_quad(
                &mut cmds,
                code_rect,
                pal.code_bg,
                pal.border,
                1.0,
                pal.corner_radius,
            );
            push_text(
                &mut cmds,
                text,
                &truncate_chars(&snippet, 46),
                [code_rect[0] + 6.0, code_rect[1], code_rect[2] - 12.0, code_rect[3]],
                10.5,
                400,
                "left",
                pal.code,
                true,
                pixel_scale,
            );
            let mut bx = code_rect[0] + code_w + 8.0;
            if show_insert_button {
                self.draw_button(
                    &mut cmds,
                    text,
                    [bx, footer_y + 6.0, 44.0, 22.0],
                    None,
                    "复制",
                    10.8,
                    false,
                    false,
                    HitAction::CopySnippet,
                    pixel_scale,
                );
                bx += 48.0;
                self.draw_button(
                    &mut cmds,
                    text,
                    [bx, footer_y + 6.0, 88.0, 22.0],
                    None,
                    "插入当前行",
                    10.8,
                    true,
                    false,
                    HitAction::InsertSnippet,
                    pixel_scale,
                );
                bx += 92.0;
                let chk_rect = [bx, footer_y + 6.0, 82.0, 22.0];
                self.draw_button(
                    &mut cmds,
                    text,
                    chk_rect,
                    None,
                    "    自动重载",
                    10.3,
                    false,
                    false,
                    HitAction::ToggleInsertAutoReload,
                    pixel_scale,
                );
                let box_rect = [bx + 7.0, footer_y + 12.0, 10.0, 10.0];
                push_quad(
                    &mut cmds,
                    box_rect,
                    if state.insert_auto_reload {
                        pal.primary
                    } else {
                        pal.card
                    },
                    if state.insert_auto_reload {
                        pal.primary_border
                    } else {
                        pal.border
                    },
                    1.0,
                    pal.corner_radius,
                );
                if state.insert_auto_reload {
                    push_quad(
                        &mut cmds,
                        [box_rect[0] + 2.5, box_rect[1] + 2.5, 5.0, 5.0],
                        pal.checkbox_dot,
                        [0.0; 4],
                        0.0,
                        pal.corner_radius * 0.5,
                    );
                }
            } else {
                let copy_label = if state.script_syntax_sks {
                    "复制 .sks"
                } else {
                    "复制 .rpy"
                };
                self.draw_button(
                    &mut cmds,
                    text,
                    [bx, footer_y + 6.0, 86.0, 22.0],
                    None,
                    copy_label,
                    10.8,
                    true,
                    false,
                    HitAction::CopySnippet,
                    pixel_scale,
                );
            }
        } else {
            let code_rect = [px + pad, footer_y + 7.0, inner_w, 22.0];
            push_quad(
                &mut cmds,
                code_rect,
                pal.code_bg,
                pal.border,
                1.0,
                pal.corner_radius,
            );
            push_text(
                &mut cmds,
                text,
                &truncate_chars(&snippet, 42),
                [code_rect[0] + 6.0, code_rect[1], code_rect[2] - 12.0, code_rect[3]],
                10.5,
                400,
                "left",
                pal.code,
                true,
                pixel_scale,
            );

            let copy_cmd_label = if state.script_syntax_sks {
                "复制 .sks 指令"
            } else {
                "复制 .rpy 指令"
            };
            let btn_y = footer_y + 36.0;
            if show_insert_button {
                let bw = (inner_w - 6.0) * 0.5;
                self.draw_button(
                    &mut cmds,
                    text,
                    [px + pad, btn_y, bw, 24.0],
                    None,
                    copy_cmd_label,
                    11.5,
                    false,
                    false,
                    HitAction::CopySnippet,
                    pixel_scale,
                );
                self.draw_button(
                    &mut cmds,
                    text,
                    [px + pad + bw + 6.0, btn_y, bw, 24.0],
                    None,
                    "插入当前剧本行",
                    11.5,
                    true,
                    false,
                    HitAction::InsertSnippet,
                    pixel_scale,
                );
                let chk_rect = [px + pad, btn_y + 28.0, inner_w, 18.0];
                self.draw_button(
                    &mut cmds,
                    text,
                    chk_rect,
                    None,
                    "     插入后自动保存并热重载",
                    10.5,
                    false,
                    false,
                    HitAction::ToggleInsertAutoReload,
                    pixel_scale,
                );
                let box_rect = [px + pad + 10.0, btn_y + 32.0, 10.0, 10.0];
                push_quad(
                    &mut cmds,
                    box_rect,
                    if state.insert_auto_reload {
                        pal.primary
                    } else {
                        pal.card
                    },
                    if state.insert_auto_reload {
                        pal.primary_border
                    } else {
                        pal.border
                    },
                    1.0,
                    pal.corner_radius * 1.25,
                );
                if state.insert_auto_reload {
                    push_quad(
                        &mut cmds,
                        [box_rect[0] + 2.5, box_rect[1] + 2.5, 5.0, 5.0],
                        pal.checkbox_dot,
                        [0.0; 4],
                        0.0,
                        pal.corner_radius * 0.5,
                    );
                }
            } else {
                self.draw_button(
                    &mut cmds,
                    text,
                    [px + pad, btn_y, inner_w, 24.0],
                    None,
                    copy_cmd_label,
                    11.5,
                    true,
                    false,
                    HitAction::CopySnippet,
                    pixel_scale,
                );
            }
        }

        cmds
    }

    /// 宽屏横向双列舞台调试布局（适配工作台下方 `608×296` Dock：左列立绘参数，右列站位/背景/CG）。
    fn render_stage_tab_wide(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let gap = 14.0;
        let col_w = ((clip[2] - gap) * 0.5).floor();
        let lx = clip[0];
        let rx = clip[0] + col_w + gap;

        // 细竖向分割线
        let pal = palette(self.theme);
        push_quad(
            cmds,
            [clip[0] + col_w + gap * 0.5, clip[1], 1.0, clip[3]],
            pal.border,
            [0.0; 4],
            0.0,
            0.0,
        );

        // ---- 左列：立绘角色与各图层属性 ----
        let mut ly = start_y;
        ly = self.draw_section_header_with_h(
            cmds,
            text,
            lx,
            ly,
            col_w,
            "立绘属性",
            15.0,
            5.0,
            pixel_scale,
        );
        let char_label = format_char_stage_label(state, 10);
        ly = self.draw_cycler_row_with_h(
            cmds,
            text,
            clip,
            lx,
            ly,
            col_w,
            "角色",
            &char_label,
            HitAction::CycleChar(-1),
            HitAction::CycleChar(1),
            20.0,
            3.5,
            pixel_scale,
        );
        if let Some(ch) = state.characters.get(state.char_idx) {
            for (gname, attrs) in &ch.groups {
                if attrs.is_empty() {
                    continue;
                }
                let sel = state
                    .char_group_selections
                    .get(gname)
                    .copied()
                    .unwrap_or(0)
                    .min(attrs.len() - 1);
                let val_str = format!("{} ({}/{})", attrs[sel], sel + 1, attrs.len());
                ly = self.draw_cycler_row_with_h(
                    cmds,
                    text,
                    clip,
                    lx,
                    ly,
                    col_w,
                    friendly_group_name(gname),
                    &val_str,
                    HitAction::CycleCharGroup(gname.clone(), -1),
                    HitAction::CycleCharGroup(gname.clone(), 1),
                    20.0,
                    3.5,
                    pixel_scale,
                );
            }
            if !ch.standalone_attrs.is_empty() {
                let chip_h = 20.0;
                let cols = 3usize;
                let cw = (col_w - 8.0) / cols as f32;
                for (i, ex) in ch.standalone_attrs.iter().enumerate() {
                    let row = i / cols;
                    let col = i % cols;
                    let cx = lx + col as f32 * (cw + 4.0);
                    let cy = ly + row as f32 * (chip_h + 4.0);
                    let active = state.char_standalone_selected.contains(ex);
                    self.draw_button(
                        cmds,
                        text,
                        [cx, cy, cw, chip_h],
                        Some(clip),
                        ex,
                        10.2,
                        active,
                        false,
                        HitAction::ToggleExtra(ex.clone()),
                        pixel_scale,
                    );
                }
                let rows = ch.standalone_attrs.len().div_ceil(cols);
                ly += rows as f32 * (chip_h + 4.0) + 2.0;
            }
        }

        // ---- 右列：站位转场 + 背景 + CG ----
        let mut ry = start_y;
        ry = self.draw_section_header_with_h(
            cmds,
            text,
            rx,
            ry,
            col_w,
            "站位与转场",
            15.0,
            5.0,
            pixel_scale,
        );
        ry = self.draw_segmented_row_with_h(
            cmds,
            text,
            clip,
            rx,
            ry,
            col_w,
            "站位",
            &[
                ("default", "默认", HitAction::SetPosition("default".into())),
                ("left", "左", HitAction::SetPosition("left".into())),
                ("center", "中", HitAction::SetPosition("center".into())),
                ("right", "右", HitAction::SetPosition("right".into())),
            ],
            &state.char_position,
            20.0,
            3.5,
            pixel_scale,
        );
        ry = self.draw_segmented_row_with_h(
            cmds,
            text,
            clip,
            rx,
            ry,
            col_w,
            "转场",
            &[
                ("none", "无转场", HitAction::SetTransition("none".into())),
                ("dissolve", "溶解", HitAction::SetTransition("dissolve".into())),
                ("fade", "黑场", HitAction::SetTransition("fade".into())),
            ],
            &state.transition,
            20.0,
            3.5,
            pixel_scale,
        );
        let half_w = (col_w - 6.0) * 0.5;
        self.draw_button(
            cmds,
            text,
            [rx, ry, half_w, 20.0],
            Some(clip),
            "刷新立绘",
            10.8,
            false,
            false,
            HitAction::ApplyChar,
            pixel_scale,
        );
        self.draw_button(
            cmds,
            text,
            [rx + half_w + 6.0, ry, half_w, 20.0],
            Some(clip),
            "清空立绘",
            10.8,
            false,
            true,
            HitAction::ClearAllChars,
            pixel_scale,
        );
        ry += 24.0;

        ry = self.draw_section_header_with_h(
            cmds,
            text,
            rx,
            ry,
            col_w,
            "背景",
            15.0,
            5.0,
            pixel_scale,
        );
        let bg_label = state
            .active_background_name()
            .map(|b| format!("{} ({}/{})", truncate_chars(b, 16), state.bg_idx + 1, state.backgrounds.len()))
            .unwrap_or_else(|| "无背景".into());
        ry = self.draw_cycler_row_with_h(
            cmds,
            text,
            clip,
            rx,
            ry,
            col_w,
            "场景",
            &bg_label,
            HitAction::CycleBg(-1),
            HitAction::CycleBg(1),
            20.0,
            3.5,
            pixel_scale,
        );
        ry = self.draw_segmented_row_with_h(
            cmds,
            text,
            clip,
            rx,
            ry,
            col_w,
            "光照",
            &[
                ("none", "日间", HitAction::SetLighting("none".into())),
                ("dusk", "黄昏", HitAction::SetLighting("dusk".into())),
                ("night", "夜晚", HitAction::SetLighting("night".into())),
            ],
            &state.bg_lighting,
            20.0,
            3.5,
            pixel_scale,
        );

        ry = self.draw_section_header_with_h(
            cmds,
            text,
            rx,
            ry,
            col_w,
            "CG 与差分",
            15.0,
            5.0,
            pixel_scale,
        );
        let cg_grp_label = format_cg_group_stage_label(state, 10);
        ry = self.draw_cycler_row_with_h(
            cmds,
            text,
            clip,
            rx,
            ry,
            col_w,
            "分组",
            &cg_grp_label,
            HitAction::CycleCgGroup(-1),
            HitAction::CycleCgGroup(1),
            20.0,
            3.5,
            pixel_scale,
        );
        let cg_var_label = state
            .active_cg_name()
            .map(|v| {
                let total = state
                    .cgs
                    .get(state.cg_group_idx)
                    .map(|(_, list)| list.len())
                    .unwrap_or(1);
                format!("{} ({}/{})", truncate_chars(v, 15), state.cg_variant_idx + 1, total)
            })
            .unwrap_or_else(|| "-".into());
        ry = self.draw_cycler_row_with_h(
            cmds,
            text,
            clip,
            rx,
            ry,
            col_w,
            "差分",
            &cg_var_label,
            HitAction::CycleCgVariant(-1),
            HitAction::CycleCgVariant(1),
            20.0,
            3.5,
            pixel_scale,
        );
        self.draw_button(
            cmds,
            text,
            [rx, ry, col_w, 20.0],
            Some(clip),
            "刷新 CG",
            10.8,
            false,
            false,
            HitAction::ApplyCg,
            pixel_scale,
        );
        ry += 22.0;

        ly.max(ry)
    }

    fn render_stage_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let x = clip[0];
        let w = clip[2];
        let mut y = start_y;

        // ---- 区块 1：立绘 ----
        y = self.draw_section_header(cmds, text, x, y, w, "立绘", pixel_scale);
        let char_label = format_char_stage_label(state, 12);
        y = self.draw_cycler_row(
            cmds,
            text,
            clip,
            x,
            y,
            w,
            "角色",
            &char_label,
            HitAction::CycleChar(-1),
            HitAction::CycleChar(1),
            pixel_scale,
        );

        if let Some(ch) = state.characters.get(state.char_idx) {
            for (gname, attrs) in &ch.groups {
                if attrs.is_empty() {
                    continue;
                }
                let sel = state
                    .char_group_selections
                    .get(gname)
                    .copied()
                    .unwrap_or(0)
                    .min(attrs.len() - 1);
                let val_str = format!("{} ({}/{})", attrs[sel], sel + 1, attrs.len());
                let display_gname = friendly_group_name(gname);
                y = self.draw_cycler_row(
                    cmds,
                    text,
                    clip,
                    x,
                    y,
                    w,
                    display_gname,
                    &val_str,
                    HitAction::CycleCharGroup(gname.clone(), -1),
                    HitAction::CycleCharGroup(gname.clone(), 1),
                    pixel_scale,
                );
            }
            if !ch.standalone_attrs.is_empty() {
                let chip_h = 22.0;
                let cols = 3usize;
                let cw = (w - 8.0) / cols as f32;
                for (i, ex) in ch.standalone_attrs.iter().enumerate() {
                    let row = i / cols;
                    let col = i % cols;
                    let cx = x + col as f32 * (cw + 4.0);
                    let cy = y + row as f32 * (chip_h + 4.0);
                    let active = state.char_standalone_selected.contains(ex);
                    self.draw_button(
                        cmds,
                        text,
                        [cx, cy, cw, chip_h],
                        Some(clip),
                        ex,
                        10.5,
                        active,
                        false,
                        HitAction::ToggleExtra(ex.clone()),
                        pixel_scale,
                    );
                }
                let rows = ch.standalone_attrs.len().div_ceil(cols);
                y += rows as f32 * (chip_h + 4.0) + 2.0;
            }
        }

        // 站位（一体化扁平分段条，零圆角按钮堆砌）
        y = self.draw_segmented_row(
            cmds,
            text,
            clip,
            x,
            y,
            w,
            "站位",
            &[
                ("default", "默认", HitAction::SetPosition("default".into())),
                ("left", "左", HitAction::SetPosition("left".into())),
                ("center", "中", HitAction::SetPosition("center".into())),
                ("right", "右", HitAction::SetPosition("right".into())),
            ],
            &state.char_position,
            pixel_scale,
        );

        // 转场（一体化扁平分段条）
        y = self.draw_segmented_row(
            cmds,
            text,
            clip,
            x,
            y,
            w,
            "转场",
            &[
                ("none", "无转场", HitAction::SetTransition("none".into())),
                ("dissolve", "溶解", HitAction::SetTransition("dissolve".into())),
                ("fade", "黑场", HitAction::SetTransition("fade".into())),
            ],
            &state.transition,
            pixel_scale,
        );

        let half_w = (w - 6.0) * 0.5;
        self.draw_button(
            cmds,
            text,
            [x, y, half_w, 22.0],
            Some(clip),
            "刷新立绘",
            11.0,
            false,
            false,
            HitAction::ApplyChar,
            pixel_scale,
        );
        self.draw_button(
            cmds,
            text,
            [x + half_w + 6.0, y, half_w, 22.0],
            Some(clip),
            "清空立绘",
            11.0,
            false,
            true,
            HitAction::ClearAllChars,
            pixel_scale,
        );
        y += 28.0;

        // ---- 区块 2：背景与时段光照 ----
        y = self.draw_section_header(cmds, text, x, y, w, "背景", pixel_scale);
        let bg_label = state
            .active_background_name()
            .map(|b| format!("{} ({}/{})", truncate_chars(b, 20), state.bg_idx + 1, state.backgrounds.len()))
            .unwrap_or_else(|| "无背景".into());
        y = self.draw_cycler_row(
            cmds,
            text,
            clip,
            x,
            y,
            w,
            "场景",
            &bg_label,
            HitAction::CycleBg(-1),
            HitAction::CycleBg(1),
            pixel_scale,
        );
        y = self.draw_segmented_row(
            cmds,
            text,
            clip,
            x,
            y,
            w,
            "光照",
            &[
                ("none", "日间", HitAction::SetLighting("none".into())),
                ("dusk", "黄昏", HitAction::SetLighting("dusk".into())),
                ("night", "夜晚", HitAction::SetLighting("night".into())),
            ],
            &state.bg_lighting,
            pixel_scale,
        );
        y += 4.0;

        // ---- 区块 3：CG 与差分 ----
        y = self.draw_section_header(cmds, text, x, y, w, "CG", pixel_scale);
        let cg_grp_label = format_cg_group_stage_label(state, 12);
        y = self.draw_cycler_row(
            cmds,
            text,
            clip,
            x,
            y,
            w,
            "分组",
            &cg_grp_label,
            HitAction::CycleCgGroup(-1),
            HitAction::CycleCgGroup(1),
            pixel_scale,
        );
        let cg_var_label = state
            .active_cg_name()
            .map(|v| {
                let total = state
                    .cgs
                    .get(state.cg_group_idx)
                    .map(|(_, list)| list.len())
                    .unwrap_or(1);
                format!("{} ({}/{})", truncate_chars(v, 18), state.cg_variant_idx + 1, total)
            })
            .unwrap_or_else(|| "-".into());
        y = self.draw_cycler_row(
            cmds,
            text,
            clip,
            x,
            y,
            w,
            "差分",
            &cg_var_label,
            HitAction::CycleCgVariant(-1),
            HitAction::CycleCgVariant(1),
            pixel_scale,
        );
        self.draw_button(
            cmds,
            text,
            [x, y, w, 22.0],
            Some(clip),
            "刷新 CG",
            11.0,
            false,
            false,
            HitAction::ApplyCg,
            pixel_scale,
        );
        y += 28.0;
        y
    }

    fn render_media_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let x = clip[0];
        let w = clip[2];
        let mut y = start_y;

        y = self.draw_section_header(cmds, text, x, y, w, "后期视频滤镜", pixel_scale);
        let col_w = (w - 4.0) * 0.5;
        let row_h = 24.0;
        for (i, (clip_id, label)) in state.cinematics.iter().enumerate() {
            let row = i / 2;
            let col = i % 2;
            let cx = x + col as f32 * (col_w + 4.0);
            let cy = y + row as f32 * (row_h + 4.0);
            let active = state.active_cinematic.as_deref() == Some(clip_id.as_str());
            self.draw_button(
                cmds,
                text,
                [cx, cy, col_w, row_h],
                Some(clip),
                &truncate_chars(label, 14),
                10.5,
                active,
                false,
                HitAction::ApplyCinematic(Some(clip_id.clone())),
                pixel_scale,
            );
        }
        let rows = state.cinematics.len().div_ceil(2);
        y += rows as f32 * (row_h + 4.0) + 2.0;
        self.draw_button(
            cmds,
            text,
            [x, y, w, 24.0],
            Some(clip),
            "关闭滤镜",
            11.0,
            state.active_cinematic.is_none(),
            true,
            HitAction::ApplyCinematic(None),
            pixel_scale,
        );
        y += 32.0;

        y = self.draw_section_header(cmds, text, x, y, w, "BGM 曲目", pixel_scale);
        self.draw_button(
            cmds,
            text,
            [x, y, w, 24.0],
            Some(clip),
            "停止 BGM",
            11.0,
            false,
            true,
            HitAction::StopMusic,
            pixel_scale,
        );
        y += 28.0;

        for (i, (path, title)) in state.music_tracks.iter().enumerate() {
            let active = state.music_idx == i;
            let disp = if title.is_empty() {
                path.as_str()
            } else {
                title.as_str()
            };
            self.draw_button(
                cmds,
                text,
                [x, y, w, 24.0],
                Some(clip),
                &truncate_chars(disp, 28),
                11.0,
                active,
                false,
                HitAction::SelectAndPlayMusic(i),
                pixel_scale,
            );
            y += 27.0;
        }
        y + 8.0
    }

    fn render_jump_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        vm: &GameVm,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let x = clip[0];
        let w = clip[2];
        let mut y = start_y;

        let pal = palette(self.theme);
        let loc = match vm.current_source_location() {
            Some((f, l, Some(lb))) => format!("{f}:{l}  |  {lb}"),
            Some((f, l, None)) => format!("{f}:{l}"),
            None => "主菜单".into(),
        };
        push_quad(
            cmds,
            [x, y, w, 26.0],
            pal.gold_bg,
            pal.gold_border,
            1.0,
            pal.corner_radius * 2.0,
        );
        push_text(
            cmds,
            text,
            &truncate_chars(&loc, 38),
            [x + 8.0, y, w - 16.0, 26.0],
            11.0,
            500,
            "left",
            pal.text,
            true,
            pixel_scale,
        );
        y += 34.0;

        y = self.draw_section_header(
            cmds,
            text,
            x,
            y,
            w,
            &format!("Label 目录 ({})", state.labels.len()),
            pixel_scale,
        );
        let cur_lbl = vm.current_source_location().and_then(|(_, _, lb)| lb);
        for (name, file, line) in &state.labels {
            let active = cur_lbl.as_deref() == Some(name.as_str());
            let short_file = std::path::Path::new(file)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(file);
            let label_str = format!("{}  ({short_file}:{line})", truncate_chars(name, 20));
            self.draw_button(
                cmds,
                text,
                [x, y, w, 24.0],
                Some(clip),
                &label_str,
                11.0,
                active,
                false,
                HitAction::JumpLabel(name.clone()),
                pixel_scale,
            );
            y += 27.0;
        }
        y + 8.0
    }

    fn render_vars_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let x = clip[0];
        let w = clip[2];
        let mut y = start_y;

        let pal = palette(self.theme);
        // 编辑条
        let key_disp = state
            .selected_var_key
            .as_deref()
            .unwrap_or("点击下方变量修改");
        push_text(
            cmds,
            text,
            &truncate_chars(key_disp, 34),
            [x, y, w, 18.0],
            11.0,
            600,
            "left",
            pal.muted,
            true,
            pixel_scale,
        );
        y += 20.0;

        let input_w = w - 58.0;
        let input_rect = [x, y, input_w, 26.0];
        let border = if state.var_input_focused {
            pal.accent_border
        } else {
            pal.border_strong
        };
        push_quad(
            cmds,
            input_rect,
            pal.input_bg,
            border,
            1.0,
            pal.corner_radius * 2.0,
        );
        let disp_val = if state.var_input_focused {
            format!("{}|", state.var_edit_buf)
        } else {
            state.var_edit_buf.clone()
        };
        push_text(
            cmds,
            text,
            &truncate_chars(&disp_val, 30),
            [input_rect[0] + 6.0, input_rect[1], input_rect[2] - 12.0, input_rect[3]],
            11.5,
            400,
            "left",
            pal.text,
            true,
            pixel_scale,
        );
        self.hits.push(HitRegion {
            rect: input_rect,
            clip: Some(clip),
            action: HitAction::FocusVarInput,
        });

        self.draw_button(
            cmds,
            text,
            [x + input_w + 6.0, y, 52.0, 26.0],
            Some(clip),
            "写入",
            11.5,
            true,
            false,
            HitAction::CommitVarEdit,
            pixel_scale,
        );
        y += 34.0;

        y = self.draw_section_header(
            cmds,
            text,
            x,
            y,
            w,
            &format!("运行时变量 ({})", state.vars.len()),
            pixel_scale,
        );
        for (k, v) in &state.vars {
            let active = state.selected_var_key.as_deref() == Some(k.as_str());
            let row_str = format!("{} = {}", truncate_chars(k, 18), truncate_chars(v, 16));
            self.draw_button(
                cmds,
                text,
                [x, y, w, 23.0],
                Some(clip),
                &row_str,
                10.8,
                active,
                false,
                HitAction::SelectVar(k.clone(), v.clone()),
                pixel_scale,
            );
            y += 26.0;
        }
        y + 8.0
    }

    fn render_logs_tab(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        clip: [f32; 4],
        start_y: f32,
        state: &DevToolsState,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let x = clip[0];
        let w = clip[2];
        let mut y = start_y;

        self.draw_button(
            cmds,
            text,
            [x, y, 80.0, 22.0],
            Some(clip),
            "清空日志",
            11.0,
            false,
            false,
            HitAction::ClearLogs,
            pixel_scale,
        );
        y += 28.0;

        let pal = palette(self.theme);
        for line in state.logs.iter().rev() {
            push_quad(
                cmds,
                [x, y, w, 22.0],
                pal.card,
                pal.border,
                1.0,
                pal.corner_radius * 1.5,
            );
            push_text(
                cmds,
                text,
                &truncate_chars(line, 44),
                [x + 6.0, y, w - 12.0, 22.0],
                10.5,
                400,
                "left",
                pal.text,
                true,
                pixel_scale,
            );
            y += 25.0;
        }
        y + 8.0
    }

    fn draw_section_header(
        &self,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        x: f32,
        y: f32,
        w: f32,
        title: &str,
        pixel_scale: [f32; 2],
    ) -> f32 {
        self.draw_section_header_with_h(cmds, text, x, y, w, title, 18.0, 5.0, pixel_scale)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_section_header_with_h(
        &self,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        x: f32,
        y: f32,
        w: f32,
        title: &str,
        title_h: f32,
        after_gap: f32,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        push_text(
            cmds,
            text,
            title,
            [x, y, w, title_h],
            11.5,
            600,
            "left",
            pal.muted,
            true,
            pixel_scale,
        );
        push_quad(
            cmds,
            [x, y + title_h, w, 1.0],
            pal.border,
            [0.0; 4],
            0.0,
            0.0,
        );
        y + title_h + after_gap
    }

    /// Godot / Blender Inspector 风格一体化扁平属性步进槽（左右无框步进区 + 中间值，彻底告别每行 3 个圆角框）。
    #[allow(clippy::too_many_arguments)]
    fn draw_cycler_row(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        clip: [f32; 4],
        x: f32,
        y: f32,
        w: f32,
        label: &str,
        value: &str,
        prev_act: HitAction,
        next_act: HitAction,
        pixel_scale: [f32; 2],
    ) -> f32 {
        self.draw_cycler_row_with_h(
            cmds,
            text,
            clip,
            x,
            y,
            w,
            label,
            value,
            prev_act,
            next_act,
            22.0,
            4.0,
            pixel_scale,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_cycler_row_with_h(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        clip: [f32; 4],
        x: f32,
        y: f32,
        w: f32,
        label: &str,
        value: &str,
        prev_act: HitAction,
        next_act: HitAction,
        row_h: f32,
        gap: f32,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        let lbl_w = 50.0;
        let arrow_w = 22.0;
        push_text(
            cmds,
            text,
            &truncate_chars(label, 8),
            [x, y, lbl_w, row_h],
            11.0,
            400,
            "left",
            pal.muted,
            true,
            pixel_scale,
        );
        let box_x = x + lbl_w;
        let box_w = (w - lbl_w).max(80.0);
        let box_rect = [box_x, y, box_w, row_h];
        push_quad(cmds, box_rect, pal.card, pal.border, 1.0, pal.corner_radius);

        let left_r = [box_x + 1.0, y + 1.0, arrow_w, row_h - 2.0];
        let right_r = [box_x + box_w - arrow_w - 1.0, y + 1.0, arrow_w, row_h - 2.0];
        let in_clip = point_in_rect(self.pointer[0], self.pointer[1], clip);
        let hov_l = in_clip && point_in_rect(self.pointer[0], self.pointer[1], left_r);
        let hov_r = in_clip && point_in_rect(self.pointer[0], self.pointer[1], right_r);
        if hov_l {
            push_quad(
                cmds,
                left_r,
                pal.btn_hov,
                [0.0; 4],
                0.0,
                pal.corner_radius * 0.5,
            );
        }
        if hov_r {
            push_quad(
                cmds,
                right_r,
                pal.btn_hov,
                [0.0; 4],
                0.0,
                pal.corner_radius * 0.5,
            );
        }

        push_text(
            cmds,
            text,
            "<",
            left_r,
            11.0,
            500,
            "center",
            if hov_l { pal.text_bright } else { pal.muted },
            true,
            pixel_scale,
        );
        push_text(
            cmds,
            text,
            value,
            [box_x + arrow_w + 4.0, y, (box_w - arrow_w * 2.0 - 8.0).max(20.0), row_h],
            11.0,
            400,
            "center",
            pal.text,
            true,
            pixel_scale,
        );
        push_text(
            cmds,
            text,
            ">",
            right_r,
            11.0,
            500,
            "center",
            if hov_r { pal.text_bright } else { pal.muted },
            true,
            pixel_scale,
        );
        self.hits.push(HitRegion {
            rect: left_r,
            clip: Some(clip),
            action: prev_act,
        });
        self.hits.push(HitRegion {
            rect: right_r,
            clip: Some(clip),
            action: next_act,
        });
        y + row_h + gap
    }

    /// 一体化扁平分段条（Segmented Bar），选中项用柔和亮灰或青色高亮。
    #[allow(clippy::too_many_arguments)]
    fn draw_segmented_row(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        clip: [f32; 4],
        x: f32,
        y: f32,
        w: f32,
        label: &str,
        options: &[(&str, &str, HitAction)],
        current: &str,
        pixel_scale: [f32; 2],
    ) -> f32 {
        self.draw_segmented_row_with_h(
            cmds,
            text,
            clip,
            x,
            y,
            w,
            label,
            options,
            current,
            22.0,
            4.0,
            pixel_scale,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_segmented_row_with_h(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        clip: [f32; 4],
        x: f32,
        y: f32,
        w: f32,
        label: &str,
        options: &[(&str, &str, HitAction)],
        current: &str,
        row_h: f32,
        gap: f32,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let pal = palette(self.theme);
        let lbl_w = 50.0;
        push_text(
            cmds,
            text,
            label,
            [x, y, lbl_w, row_h],
            11.0,
            400,
            "left",
            pal.muted,
            true,
            pixel_scale,
        );
        let bar_x = x + lbl_w;
        let bar_w = (w - lbl_w).max(80.0);
        push_quad(
            cmds,
            [bar_x, y, bar_w, row_h],
            pal.card,
            pal.border,
            1.0,
            pal.corner_radius,
        );

        let n = options.len().max(1) as f32;
        let seg_w = (bar_w - 2.0) / n;
        let in_clip = point_in_rect(self.pointer[0], self.pointer[1], clip);
        for (i, (key, lbl, act)) in options.iter().enumerate() {
            let sr = [bar_x + 1.0 + i as f32 * seg_w, y + 1.0, seg_w, row_h - 2.0];
            let active = *key == current;
            let hov = in_clip && point_in_rect(self.pointer[0], self.pointer[1], sr);
            if active {
                push_quad(
                    cmds,
                    sr,
                    pal.accent,
                    pal.seg_active_border,
                    pal.seg_active_border_w,
                    pal.corner_radius * 0.75,
                );
            } else if hov {
                push_quad(
                    cmds,
                    sr,
                    pal.seg_hover,
                    [0.0; 4],
                    0.0,
                    pal.corner_radius * 0.75,
                );
            }
            push_text(
                cmds,
                text,
                lbl,
                sr,
                10.8,
                if active { 600 } else { 400 },
                "center",
                if active { pal.accent_text } else { pal.muted },
                true,
                pixel_scale,
            );
            self.hits.push(HitRegion {
                rect: sr,
                clip: Some(clip),
                action: act.clone(),
            });
        }
        y + row_h + gap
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
        let is_primary_cta = active
            && matches!(
                action,
                HitAction::InsertSnippet | HitAction::CopySnippet | HitAction::CommitVarEdit
            );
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
            if hovered { pal.accent_btn_border } else { pal.accent_btn_border }
        } else if hovered {
            pal.border_strong
        } else {
            pal.border
        };
        let text_col = if danger {
            if hovered {
                pal.danger_text_hov
            } else {
                pal.danger_text
            }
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
            [rect[0] + 5.0, rect[1], (rect[2] - 10.0).max(4.0), rect[3]],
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

/// 便捷自由函数：渲染启动器工作台右侧舞台调试面板。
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

fn friendly_group_name(raw: &str) -> &str {
    match raw {
        "base" | "body" | "outfit" => "服装",
        "expression" | "face" | "expr" => "表情",
        "detail" | "details" => "细节",
        "blush" => "腮红",
        "tears" | "tear" => "眼泪",
        "lighting" | "light" => "光照",
        "effect" | "fx" => "特效",
        "pose" => "姿势",
        "hair" => "发型",
        other => other,
    }
}

fn format_char_stage_label(state: &DevToolsState, max_chars: usize) -> String {
    match state.active_character_tag() {
        None => "无立绘目录".into(),
        Some(t) => {
            let status = if state.active_stage_char.is_some() {
                "在场"
            } else {
                "未上场"
            };
            format!(
                "{} [{status}] ({}/{})",
                truncate_chars(t, max_chars),
                state.char_idx + 1,
                state.characters.len()
            )
        }
    }
}

fn format_cg_group_stage_label(state: &DevToolsState, max_chars: usize) -> String {
    match state.cgs.get(state.cg_group_idx) {
        None => "无 CG 目录".into(),
        Some((g, _)) => {
            let status = if state.active_stage_cg.is_some() {
                "在场"
            } else {
                "未上场"
            };
            format!(
                "{} [{status}] ({}/{})",
                truncate_chars(g, max_chars),
                state.cg_group_idx + 1,
                state.cgs.len()
            )
        }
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

    fn luma(c: [f32; 4]) -> f32 {
        0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
    }

    #[test]
    fn devtools_panel_defaults_to_dark_and_switches_theme() {
        let mut ui = DevToolsPanelUi::new();
        assert_eq!(ui.theme, DevToolsTheme::Dark);
        ui.set_theme(DevToolsTheme::Light);
        assert_eq!(ui.theme, DevToolsTheme::Light);
    }

    #[test]
    fn light_palette_has_light_surfaces_and_dark_text() {
        let dark = palette(DevToolsTheme::Dark);
        let light = palette(DevToolsTheme::Light);

        assert!(luma(dark.bg_panel) < 0.2);
        assert!(dark.corner_radius > 0.0);

        // 暖纸底色（非纯白，R > G > B）与 0px 锐利直角
        assert!(luma(light.bg_panel) > 0.9);
        assert!(light.bg_panel[0] > light.bg_panel[1] && light.bg_panel[1] > light.bg_panel[2]);
        assert!(light.bg_panel[2] < 0.95);
        assert!(luma(light.bg_tab_bar) > 0.9);
        assert!(luma(light.card) > 0.9);
        assert!(light.card[0] > light.card[2] && light.card[2] < 0.98);
        assert!(light.code_bg[0] > light.code_bg[2]);
        assert_eq!(light.corner_radius, 0.0);

        assert!(luma(light.text) < 0.2);
        assert!(luma(light.primary_text) > 0.95);
        assert!(light.accent_text[2] > light.accent_text[0]);
        assert!(light.danger_text[0] > light.danger_text[1]);
        assert!(light.scrollbar[0] < 0.2 && light.scrollbar[3] > 0.15);
    }

    #[test]
    fn wide_stage_tab_fits_inside_608x324_dock_without_scroll() {
        let Some(raw) = std::env::var_os("SAKI_TEST_SKS_PROJECT") else {
            return;
        };
        let project = std::path::PathBuf::from(raw);
        if !project.join("GameScript").is_dir() {
            return;
        }
        let save_dir =
            std::env::temp_dir().join(format!("saki_overlay_dock_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&save_dir);
        let vm = GameVm::load_project(
            project,
            Box::new(saki_assets::LocalSaveStorage::new(save_dir.clone()).unwrap()),
        )
        .expect("load SKS project");

        let mut state = DevToolsState::default();
        state.sync_from_vm(&vm);

        let mut ui = DevToolsPanelUi::new();
        let mut text = TextEngine::new();
        let _cmds = ui.render_panel(
            [0.0, 0.0, 608.0, 324.0],
            &mut state,
            &vm,
            &mut text,
            [1.0, 1.0],
            false,
            true,
        );
        assert_eq!(
            ui.body_max_scroll, 0.0,
            "608x324 工作台 Dock 右列刷新 CG 按钮应完整可见、无需滚动 (max_scroll={})",
            ui.body_max_scroll
        );
        let has_refresh_cg_hit = ui
            .hits
            .iter()
            .any(|h| matches!(h.action, HitAction::ApplyCg) && h.rect[1] + h.rect[3] <= ui.body_rect[1] + ui.body_rect[3]);
        assert!(has_refresh_cg_hit, "刷新 CG 按钮点击区域应完全处于可视区内");

        let _ = std::fs::remove_dir_all(&save_dir);
    }
}
