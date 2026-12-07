use saki_vm::{ActiveScreen, UiCommand, UiSoundKind, UiState, parse_ui_action};

use crate::NativeUiRuntime;
use crate::bindings::{slider_model_to_command, toggle_model_to_command};
use crate::geom::point_in_rect;
use crate::theme::is_switch_class;
use crate::types::{ClickFlash, CustomUiData, DropdownMeta, HitTarget, OpenDropdown};

impl NativeUiRuntime {
    pub fn has_hovered_target(&self) -> bool {
        self.hovered_uid.is_some() || self.dragging_slider.is_some()
    }

    /// 取消进行中的滑块拖拽与按压态（供窗口失焦、切屏等兜底调用）。
    pub fn cancel_drag(&mut self) {
        self.dragging_slider = None;
        self.mouse_down = false;
        self.pressed_uid = None;
    }

    pub fn has_open_dropdown(&self) -> bool {
        self.open_dropdown.is_some()
    }

    /// 若当前有展开中的下拉菜单，将其收起并返回 `true`（供 Esc / 右键优先收起下拉框）。
    pub fn close_open_dropdown(&mut self) -> bool {
        if self.open_dropdown.take().is_some() {
            self.pressed_uid = None;
            true
        } else {
            false
        }
    }

    /// 取出待播放的 UI 按键/悬停/开关/滑块音效队列。
    pub fn take_ui_sounds(&mut self) -> Vec<UiSoundKind> {
        std::mem::take(&mut self.pending_sounds)
    }

    pub(crate) fn emit_hover_sound(&mut self) {
        let now = self.clock;
        if self
            .last_hover_sound_clock
            .is_some_and(|prev| (now - prev) >= 0.0 && (now - prev) < 0.080)
        {
            return;
        }
        self.last_hover_sound_clock = Some(now);
        self.pending_sounds.push(UiSoundKind::Hover);
    }

    pub(crate) fn emit_slider_sound(&mut self, force: bool) {
        let now = self.clock;
        if !force
            && self
                .last_slider_sound_clock
                .is_some_and(|prev| (now - prev) >= 0.0 && (now - prev) < 0.145)
        {
            return;
        }
        self.last_slider_sound_clock = Some(now);
        self.pending_sounds.push(UiSoundKind::Slider);
    }

    pub fn is_pointer_in_gallery_stage(&self, x: f32, y: f32) -> bool {
        self.gallery_stage_rect
            .is_some_and(|r| point_in_rect(x, y, r))
    }

    pub fn is_pointer_in_flowchart_canvas(&self, x: f32, y: f32) -> bool {
        self.flowchart_canvas_rect
            .is_some_and(|r| point_in_rect(x, y, r))
    }

    pub fn pan_flowchart(&mut self, dx: f32, dy: f32) {
        let z = self.flowchart_zoom.max(0.2);
        self.flowchart_pan[0] = (self.flowchart_pan[0] + dx / z).clamp(-20000.0, 20000.0);
        self.flowchart_pan[1] = (self.flowchart_pan[1] + dy / z).clamp(-20000.0, 20000.0);
    }

    pub fn zoom_flowchart(&mut self, delta: f32, anchor: [f32; 2]) {
        let old_zoom = self.flowchart_zoom.clamp(0.2, 3.5);
        let new_zoom = (old_zoom * (1.0 + delta)).clamp(0.2, 3.5);
        if (new_zoom - old_zoom).abs() < 1e-5 {
            return;
        }
        let origin = self
            .flowchart_canvas_rect
            .map(|r| [r[0], r[1]])
            .unwrap_or([0.0, 0.0]);
        let world_at_anchor = [
            (anchor[0] - origin[0]) / old_zoom - self.flowchart_pan[0],
            (anchor[1] - origin[1]) / old_zoom - self.flowchart_pan[1],
        ];
        self.flowchart_zoom = new_zoom;
        self.flowchart_pan = [
            ((anchor[0] - origin[0]) / new_zoom - world_at_anchor[0]).clamp(-20000.0, 20000.0),
            ((anchor[1] - origin[1]) / new_zoom - world_at_anchor[1]).clamp(-20000.0, 20000.0),
        ];
    }

    pub fn reset_flowchart_view(&mut self) {
        self.flowchart_view_initialized = false;
    }

    pub fn on_pointer_move(&mut self, x: f32, y: f32, out_cmds: &mut Vec<UiCommand>) {
        self.mouse_pos = [x, y];
        if let Some((_, model, rect, is_matrix)) = self.dragging_slider.clone() {
            if !self.mouse_down {
                self.cancel_drag();
            } else {
                let ratio = slider_ratio_from_x(x, rect, is_matrix);
                if (ratio - self.last_slider_ratio).abs() > 0.004 {
                    self.last_slider_ratio = ratio;
                    self.emit_slider_sound(false);
                }
                if (ratio - self.last_slider_cmd_ratio).abs() > 1e-3 {
                    self.last_slider_cmd_ratio = ratio;
                    if let Some(cmd) = slider_model_to_command(&model, ratio) {
                        out_cmds.push(cmd);
                    }
                }
            }
        }
        let prev_hovered = self.hovered_uid.clone();
        let next_hit = self.hit_test(x, y).cloned();
        let next_uid = next_hit
            .as_ref()
            .filter(|h| h.widget.as_deref() != Some("dropdown_panel"))
            .map(|t| t.node_uid.clone());
        if next_uid.is_some() && next_uid != prev_hovered {
            if let Some(hit) = next_hit.as_ref() {
                if should_play_hover_sound(hit) {
                    self.emit_hover_sound();
                }
            }
        }
        self.hovered_uid = next_uid;
    }

    pub fn on_pointer_down(&mut self, x: f32, y: f32, out_cmds: &mut Vec<UiCommand>) -> bool {
        self.mouse_pos = [x, y];
        self.mouse_down = true;
        self.focused_input_model = None;
        if let Some(open) = self.open_dropdown.clone() {
            if let Some(hit) = self.hit_test(x, y).cloned() {
                if hit.widget.as_deref() == Some("dropdown_option")
                    || hit.node_uid == open.uid
                {
                    self.pressed_uid = Some(hit.node_uid);
                    return true;
                }
                if hit.widget.as_deref() == Some("dropdown_panel")
                    || point_in_rect(x, y, open.menu_rect)
                {
                    return true;
                }
            }
            // 点击下拉菜单外部任意区域：自动收起并吞掉本次点击，防止误触底层控件
            self.open_dropdown = None;
            self.pressed_uid = None;
            return true;
        }
        if let Some(hit) = self.hit_test(x, y).cloned() {
            self.pressed_uid = Some(hit.node_uid.clone());
            if hit.widget.as_deref() == Some("slider") {
                if let Some(model) = hit.model.clone() {
                    let is_matrix = hit.classes.iter().any(|c| c == "slider-matrix");
                    let ratio = slider_ratio_from_x(x, hit.rect, is_matrix);
                    self.last_slider_ratio = ratio;
                    self.last_slider_cmd_ratio = ratio;
                    self.emit_slider_sound(true);
                    if let Some(cmd) = slider_model_to_command(&model, ratio) {
                        out_cmds.push(cmd);
                    }
                    self.dragging_slider = Some((hit.node_uid, model, hit.rect, is_matrix));
                    return true;
                }
            }
            if hit.widget.as_deref() == Some("input") {
                self.focused_input_model = hit.model;
                return true;
            }
            if let Some((key_code, action_desc)) = self.keycap_targets.get(&hit.node_uid).cloned() {
                self.trigger_keycap_test(&key_code, &action_desc);
                self.pending_sounds.push(UiSoundKind::Button);
                return true;
            }
            return hit.action.is_some() || hit.widget.is_some();
        }
        false
    }

    pub fn on_pointer_up(
        &mut self,
        x: f32,
        y: f32,
        state: &UiState,
        out_cmds: &mut Vec<UiCommand>,
    ) -> bool {
        self.mouse_pos = [x, y];
        self.mouse_down = false;
        if let Some((_, model, _, _)) = self.dragging_slider.take() {
            let preview_char = model
                .strip_prefix("settings.char_voice_")
                .or_else(|| model.strip_prefix("custom.voice_"))
                .filter(|s| !s.is_empty());
            if let Some(ch) = preview_char {
                out_cmds.push(UiCommand::PreviewCharVoice(ch.to_string()));
                self.pressed_uid = None;
                return true;
            }
        }
        let pressed = self.pressed_uid.take();
        let Some(hit) = self.hit_test(x, y).cloned() else {
            return false;
        };
        if pressed.as_deref() != Some(hit.node_uid.as_str()) {
            return false;
        }
        if hit.widget.as_deref() == Some("dropdown") {
            let same_open = self
                .open_dropdown
                .as_ref()
                .is_some_and(|d| d.uid == hit.node_uid);
            if same_open {
                self.open_dropdown = None;
            } else if let Some(model) = hit.model.clone() {
                let meta = hit.dropdown_meta.clone().unwrap_or(DropdownMeta {
                    font_family: "FeiHua Song Ti, PingFang SC".into(),
                    font_size: 13.0,
                    font_weight: 400,
                    border_radius: 2.0,
                    background: [0.0; 4],
                    border_color: [0.0; 4],
                    color: [0.95, 0.95, 0.97, 1.0],
                    hover_color: None,
                    active_color: None,
                });
                self.open_dropdown = Some(OpenDropdown {
                    uid: hit.node_uid.clone(),
                    model,
                    trigger_rect: hit.rect,
                    menu_rect: [hit.rect[0], hit.rect[1] + hit.rect[3] + 4.0, hit.rect[2], 0.0],
                    meta,
                    open_elapsed: 0.0,
                    seen_this_frame: true,
                });
            }
            self.pending_sounds.push(UiSoundKind::Switch);
            return true;
        }
        if hit.widget.as_deref() == Some("dropdown_option") {
            self.open_dropdown = None;
            self.pending_sounds.push(UiSoundKind::Switch);
            if !hit.selected {
                if let Some(raw_act) = &hit.action {
                    if let Some(cmd) = parse_ui_action(raw_act) {
                        out_cmds.push(cmd);
                    }
                }
            }
            return true;
        }
        if matches!(hit.widget.as_deref(), Some("toggle") | Some("checkbox")) {
            if let Some(model) = &hit.model {
                let next_val = !state.resolve_bool(model);
                if let Some(cmd) = toggle_model_to_command(model, next_val) {
                    self.pending_sounds.push(UiSoundKind::Switch);
                    out_cmds.push(cmd);
                    return true;
                }
            }
        }
        if self.keycap_targets.contains_key(&hit.node_uid) {
            return true;
        }
        if let Some(raw_act) = &hit.action {
            if let Some((key_code, action_desc)) = parse_keycap_spec(raw_act) {
                self.trigger_keycap_test(&key_code, &action_desc);
                self.pending_sounds.push(UiSoundKind::Button);
                return true;
            }
            if let Some(cmd) = parse_ui_action(raw_act) {
                if hit.classes.iter().any(|c| c == "hover-invert-sweep") {
                    self.click_flashes.push(ClickFlash {
                        rect: hit.rect,
                        elapsed: 0.0,
                        duration: 0.26,
                    });
                }
                let kind = match &cmd {
                    UiCommand::ConfirmAccept => UiSoundKind::Confirm,
                    UiCommand::ConfirmCancel | UiCommand::CloseOverlay => UiSoundKind::Cancel,
                    _ if is_switch_target(&hit) => UiSoundKind::Switch,
                    _ => UiSoundKind::Button,
                };
                self.pending_sounds.push(kind);
                out_cmds.push(cmd);
                return true;
            }
        }
        false
    }

    /// 操作页（`settings.tab == "controls"`）真实按键测试回显：
    /// 响应 `Space` / `H` / `L` / `Control` / `A`（不拦截 `Escape` 退出键），
    /// 触发对应键帽卡 `190ms` 整卡反相按压态并更新 `controls_key_echo`。
    pub fn on_key_press(&mut self, key: &str, state: &UiState) -> bool {
        if state.screen != ActiveScreen::Settings || state.settings.settings_tab != "controls" {
            return false;
        }
        let norm = normalize_keycap_name(key);
        if norm.is_empty() || norm == "ESC" {
            return false;
        }
        let matched = self
            .keycap_targets
            .values()
            .find(|(k, _)| normalize_keycap_name(k) == norm)
            .cloned()
            .or_else(|| default_controls_keycap_action(&norm).map(|act| (norm.clone(), act.to_string())));
        if let Some((k, action_desc)) = matched {
            self.trigger_keycap_test(&k, &action_desc);
            self.pending_sounds.push(UiSoundKind::Button);
            return true;
        }
        false
    }

    pub(crate) fn trigger_keycap_test(&mut self, key: &str, action: &str) {
        let norm = normalize_keycap_name(key);
        let display_key = if norm.is_empty() {
            key.trim().to_ascii_uppercase()
        } else {
            norm
        };
        let clean_action = action.trim();
        self.controls_key_echo = format!("KEY_EVENT :: {display_key} -> {clean_action}");
        self.keycap_flash.insert(display_key, 0.0001);
    }

    pub fn on_scroll(&mut self, delta_y: f32) {
        self.open_dropdown = None;
        let [mx, my] = self.mouse_pos;
        for (uid, rect, max_scroll) in self.scroll_regions.iter().rev() {
            if point_in_rect(mx, my, *rect) {
                let entry = self.scroll_offsets.entry(uid.clone()).or_insert(0.0);
                *entry = (*entry - delta_y * 34.0).clamp(0.0, *max_scroll);
                return;
            }
        }
    }

    /// 供键盘上下键在履历/设置等页面滚动当前最顶层可滚动区域（不依赖鼠标悬停）。
    pub fn on_scroll_first(&mut self, delta_y: f32) {
        self.open_dropdown = None;
        if let Some((uid, _, max_scroll)) = self.scroll_regions.last() {
            let entry = self.scroll_offsets.entry(uid.clone()).or_insert(0.0);
            *entry = (*entry - delta_y * 34.0).clamp(0.0, *max_scroll);
        }
    }

    pub fn on_text_input(
        &mut self,
        text: &str,
        custom: &mut CustomUiData,
    ) -> Option<(String, String)> {
        let model = self.focused_input_model.clone()?;
        let entry = custom.inputs.entry(model.clone()).or_default();
        entry.push_str(text);
        self.ime_preedit.clear();
        Some((model, entry.clone()))
    }

    pub fn on_ime_preedit(&mut self, preedit: &str) {
        self.ime_preedit = preedit.to_string();
    }

    pub fn on_backspace(&mut self, custom: &mut CustomUiData) -> Option<(String, String)> {
        let model = self.focused_input_model.clone()?;
        let entry = custom.inputs.entry(model.clone()).or_default();
        entry.pop();
        Some((model, entry.clone()))
    }

    pub fn is_input_focused(&self) -> bool {
        self.focused_input_model.is_some()
    }

    /// 清除当前输入框焦点与未提交的 IME 预编辑文本（供点击游戏视口等非 NativeUi 区域时调用）。
    pub fn clear_focus(&mut self) {
        self.focused_input_model = None;
        self.ime_preedit.clear();
    }

    pub(crate) fn hit_test(&self, x: f32, y: f32) -> Option<&HitTarget> {
        self.hit_targets.iter().rev().find(|t| {
            let in_clip = t.clip.map(|c| point_in_rect(x, y, c)).unwrap_or(true);
            in_clip && point_in_rect(x, y, t.rect)
        })
    }
}

pub(crate) fn normalize_keycap_name(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "space" | " " | "spacebar" | "enter / space" | "space / enter" => "SPACE".into(),
        "h" | "keyh" => "H".into(),
        "l" | "keyl" => "L".into(),
        "ctrl" | "control" | "controlleft" | "controlright" | "lctrl" | "rctrl" => "CTRL".into(),
        "a" | "keya" => "A".into(),
        "esc" | "escape" => "ESC".into(),
        other if !other.is_empty() => other.to_ascii_uppercase(),
        _ => String::new(),
    }
}

pub(crate) fn parse_keycap_spec(raw: &str) -> Option<(String, String)> {
    let body = raw
        .strip_prefix("keycap_test:")
        .or_else(|| raw.strip_prefix("custom:keycap:"))
        .or_else(|| raw.strip_prefix("keycap:"))?;
    let (k, act) = body.split_once(':')?;
    let k = k.trim();
    let act = act.trim();
    if k.is_empty() {
        return None;
    }
    Some((normalize_keycap_name(k), act.to_string()))
}

fn default_controls_keycap_action(norm_key: &str) -> Option<&'static str> {
    match norm_key {
        "SPACE" => Some("推进对话 / 确认"),
        "H" => Some("隐藏 / 显示界面"),
        "L" => Some("打开历史回顾"),
        "CTRL" => Some("按住快进"),
        "A" => Some("切换自动推进"),
        _ => None,
    }
}

fn slider_ratio_from_x(x: f32, rect: [f32; 4], is_matrix: bool) -> f32 {
    if is_matrix {
        let track_w = rect[2].max(1.0);
        return ((x - rect[0]) / track_w).clamp(0.0, 1.0);
    }
    let half = 15.0f32.min(rect[2] * 0.25);
    let track_x = rect[0] + half;
    let track_w = (rect[2] - half * 2.0).max(1.0);
    ((x - track_x) / track_w).clamp(0.0, 1.0)
}

fn should_play_hover_sound(hit: &HitTarget) -> bool {
    if matches!(
        hit.widget.as_deref(),
        Some("slider" | "input" | "dropdown_panel")
    ) {
        return false;
    }
    hit.action.is_some()
        || matches!(
            hit.widget.as_deref(),
            Some("button" | "toggle" | "checkbox" | "dropdown" | "dropdown_option")
        )
}

fn is_switch_target(hit: &HitTarget) -> bool {
    if matches!(
        hit.widget.as_deref(),
        Some("toggle" | "checkbox" | "dropdown" | "dropdown_option")
    ) {
        return true;
    }
    if is_switch_class(&hit.classes) {
        return true;
    }
    if let Some(act) = hit.action.as_deref() {
        return act.starts_with("settings_tab:")
            || act.starts_with("help_tab:")
            || act.starts_with("gallery:tab:")
            || act.starts_with("set_mouse_mode:")
            || act.starts_with("set_fullscreen:")
            || act.starts_with("set_mouse_parallax:")
            || act.starts_with("set_dialogue_bg:")
            || act.starts_with("set_typewriter_blur:")
            || act.starts_with("set_auto_forward:")
            || act.starts_with("set_skip_after_choices:")
            || act.starts_with("set_voice_sustain:")
            || act.starts_with("set_wait_voice:")
            || act.starts_with("set_all_muted:")
            || act.starts_with("set_script_language:")
            || act.starts_with("set_dialogue_font:")
            || act.starts_with("set_menu_display_mode:")
            || act.starts_with("set_aspect_ratio:")
            || act.starts_with("set_fast_forward_mode:")
            || act.starts_with("set_speaker_animation:")
            || act.starts_with("set_auto_hide_quick_menu:")
            || act.starts_with("set_music_enabled:")
            || act.starts_with("set_show_fps:")
            || act.starts_with("set_file_logging:")
            || act.starts_with("flowchart_chapter:")
            || act.starts_with("set_backend:");
    }
    false
}

#[cfg(test)]
mod focus_tests {
    use super::*;

    #[test]
    fn clear_focus_resets_focused_input_and_ime_preedit() {
        let mut ui = NativeUiRuntime::empty(Vec::new());
        let mut custom = CustomUiData::default();
        ui.focused_input_model = Some("wb_search_query".into());
        ui.on_ime_preedit("ni");
        assert!(ui.is_input_focused());

        ui.clear_focus();
        assert!(!ui.is_input_focused());
        assert!(ui.ime_preedit.is_empty());
        assert!(
            ui.on_text_input("hello", &mut custom).is_none(),
            "清除焦点后文本输入不应再被旧输入框吞掉"
        );
    }
}
