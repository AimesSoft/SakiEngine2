use std::sync::Arc;

use saki_renderer::{SakiRenderer, TextureKey, UiDrawCommand};
use saki_ui_compiler::{CompiledScreen, UiManifest};
use saki_vm::{ActiveScreen, UiState};

use crate::anim::{ease_in_out_cubic, ease_out_cubic, sample_dialogue_shake};
use crate::bindings::{
    canonical_screen_id, screen_has_opaque_ov_panel, screen_has_particle_slot,
    screen_tab_cache_key,
};
use crate::geom::lerp_color;
use crate::screens;
use crate::types::{
    CustomUiData, DialogueVisualMode, LeavingNvl, LeavingScreen, RenderCtx, UiFrameOutput,
    THEME_ICON_SECS, THEME_TRANSITION_SECS,
};
use crate::NativeUiRuntime;

struct FrameTransitionState {
    active_id: String,
    choices_visible: bool,
    splash_blocking: bool,
    confirm_visible: bool,
}

fn find_screen<'a>(manifest: &'a UiManifest, sid: &str) -> Option<&'a CompiledScreen> {
    let canon = canonical_screen_id(sid);
    manifest
        .screens
        .iter()
        .find(|s| s.id == sid || canonical_screen_id(&s.id) == canon)
}

fn is_overlay_id(sid: &str) -> bool {
    matches!(
        sid,
        "settings" | "save" | "load" | "history" | "help" | "gallery" | "flowchart"
    )
}

fn is_windowed_scaffold(state: &UiState, sid: &str) -> bool {
    state.is_sks_project
        && state.settings.menu_display_mode == "windowed"
        && matches!(
            sid,
            "save_load" | "save" | "load" | "settings" | "history" | "gallery" | "flowchart"
        )
}

fn dark_sks_t_for(state: &UiState, theme_blend_t: f32, sid: &str) -> f32 {
    if state.is_sks_project && theme_blend_t > 0.001 && sid != "main_menu" {
        theme_blend_t
    } else {
        0.0
    }
}

#[allow(clippy::too_many_arguments)]
fn root_render_ctx(
    offset: [f32; 2],
    alpha_mul: f32,
    anim_elapsed: f32,
    interactive: bool,
    dark_sks_t: f32,
    skip_root_particles: bool,
    windowed_overlay: bool,
    pixel_scale: [f32; 2],
    full_rect: [f32; 4],
) -> RenderCtx {
    RenderCtx {
        offset,
        origin: [0.0, 0.0],
        scale: [1.0, 1.0],
        clip: None,
        alpha_mul,
        anim_elapsed,
        stagger_index: 0,
        interactive,
        dark_sks: dark_sks_t > 0.001,
        dark_sks_t,
        skip_root_particles,
        in_mm_theme_btn: false,
        windowed_overlay,
        inherited_hover_t: 0.0,
        inherited_hover_color: None,
        inherited_hover_text_glow: None,
        inherited_hover_invert_clip: None,
        inherited_selected: false,
        inherited_active_color: None,
        inherited_active_text_glow: None,
        sibling_hover_t: 0.0,
        pixel_scale,
        pill_width_override: None,
        item_height_override: None,
        full_rect,
        in_quick_menu: false,
        thumb_max_dim: None,
    }
}

impl NativeUiRuntime {
    /// 设置运行期声明式 UI 语义色重映射表（传 `None` 恢复原烘焙样式配色）。
    pub fn set_custom_color_remap(&mut self, remap: Option<crate::CustomColorRemap>) {
        self.custom_color_remap = remap;
    }

    /// 获取当前已激活的运行期自定义色表重映射配置。
    pub fn custom_color_remap(&self) -> Option<&crate::CustomColorRemap> {
        self.custom_color_remap.as_ref()
    }

    /// 是否仍有打字机逐字淡入/去模糊尾动画在进行中（包括标点停顿期与句尾 95ms 尾动画）。
    pub fn has_active_typewriter_fade(&self) -> bool {
        self.dialogue_tw_fade.has_active_fade(self.clock)
            || self.tw_preview_fade.has_active_fade(self.clock)
    }

    /// 是否仍有需要持续重绘的原生 UI 活跃动效（入场错峰、切屏转场、脚本 Canvas、呼吸方块光标等）。
    pub fn has_active_animations(&self, state: &UiState) -> bool {
        self.screen_elapsed < 1.25
            || self.tab_elapsed < 1.25
            || self.leaving_screen.is_some()
            || self.curtain_timer.is_some()
            || self.matrix_wipe_timer.is_some()
            || self.leaving_nvl.is_some()
            || self.leaving_choice.is_some()
            || self.leaving_confirm.is_some()
            || self.theme_anim_elapsed < THEME_TRANSITION_SECS
            || self.theme_icon_elapsed < THEME_ICON_SECS
            || self.dialogue_shake_elapsed < 0.40
            || self.nvl_float_elapsed < 0.60
            || self.speaker_wipe_t < 0.999
            || self.has_active_typewriter_fade()
            || self.inline_block_cursor_active
            || state.script_canvas.is_some()
            || state.is_splash_blocking()
            || self.hover_blend.values().any(|&v| v > 0.005 && v < 0.995)
            || self
                .toggle_anim
                .values()
                .any(|&(cur, _, _)| cur > 0.005 && cur < 0.995)
    }

    /// 每帧更新进/出转场、分页错峰动效、悬停插值、鼠标追随柔光与粒子，生成全部 `UiDrawCommand`。
    pub fn build_frame(
        &mut self,
        dt: f32,
        target_size: (u32, u32),
        state: &UiState,
        custom: &CustomUiData,
        renderer: &mut SakiRenderer,
    ) -> UiFrameOutput {
        let vt = renderer.current_viewport_transform(target_size.0, target_size.1);
        let pixel_scale = [vt.scale_x, vt.scale_y];
        let full_rect = vt.full_target_virtual_rect();

        self.advance_frame_timers_and_theme(dt, state);
        self.warmup_active_resources(target_size, pixel_scale, state, renderer);
        let trans = self.advance_screen_and_overlay_transitions(dt, state);

        let mut cmds = Vec::new();
        let manifest = Arc::clone(&self.manifest);

        self.render_base_and_leaving_screens(
            &manifest,
            dt,
            pixel_scale,
            full_rect,
            &trans,
            state,
            custom,
            renderer,
            &mut cmds,
        );
        self.render_global_popups_and_hud(
            &manifest,
            pixel_scale,
            full_rect,
            &trans,
            state,
            custom,
            renderer,
            &mut cmds,
        );

        // 8. 将本帧新增字形上传至 GPU 2048×2048 图集
        for up in self.text.take_uploads() {
            renderer.update_glyph_atlas_region(up.x, up.y, up.w, up.h, &up.rgba);
        }

        // 9. 应用运行期自定义主题色表重映射（如启动器深色 / Misarin 黑白灰模式）
        if let Some(remap) = &self.custom_color_remap {
            remap.apply_to_draw_commands(&mut cmds);
        }

        UiFrameOutput {
            draw_commands: cmds,
            commands: Vec::new(),
            input_changes: Vec::new(),
        }
    }

    fn advance_frame_timers_and_theme(&mut self, dt: f32, state: &UiState) {
        self.clock += dt;
        self.last_frame_dt = dt;
        self.frame_seq = self.frame_seq.wrapping_add(1);
        self.particles_emitted_this_frame = false;
        self.gallery_viewer_rendered_this_frame = false;
        self.inline_block_cursor_active = false;
        if state.screen != ActiveScreen::Gallery {
            self.gal_char_trans.reset();
            self.gal_stage_bg_trans.reset();
            self.gal_viewer_trans.reset();
            self.gal_music_cover_trans.reset();
        } else if state.gallery.viewer_kind.is_none() {
            self.gal_viewer_trans.reset();
        }
        if dt > 0.0001 && dt < 1.0 {
            let inst_fps = (1.0 / dt).clamp(1.0, 999.0);
            self.ema_fps = self.ema_fps * 0.90 + inst_fps * 0.10;
        }

        // 深浅色主题切换平滑过渡状态机（450ms ease_in_out_cubic 背景/控件交叉淡入，400ms 图标 360° 旋转）
        if !self.theme_initialized {
            self.theme_initialized = true;
            self.theme_is_light = state.main_menu_theme_light;
            let target = if state.main_menu_theme_light { 0.0 } else { 1.0 };
            self.theme_anim_from = target;
            self.theme_anim_to = target;
            self.theme_anim_elapsed = THEME_TRANSITION_SECS;
            self.theme_blend_t = target;
            self.theme_icon_elapsed = THEME_ICON_SECS;
            self.theme_icon_to_dark = !state.main_menu_theme_light;
        } else if state.main_menu_theme_light != self.theme_is_light {
            self.theme_is_light = state.main_menu_theme_light;
            self.theme_anim_from = self.theme_blend_t;
            self.theme_anim_to = if state.main_menu_theme_light { 0.0 } else { 1.0 };
            self.theme_anim_elapsed = 0.0;
            self.theme_icon_elapsed = 0.0;
            self.theme_icon_to_dark = !state.main_menu_theme_light;
        }
        let theme_dt = dt.max(0.0);
        if self.theme_anim_elapsed < THEME_TRANSITION_SECS {
            self.theme_anim_elapsed = (self.theme_anim_elapsed + theme_dt).min(THEME_TRANSITION_SECS);
            let p = (self.theme_anim_elapsed / THEME_TRANSITION_SECS).clamp(0.0, 1.0);
            let eased = ease_in_out_cubic(p);
            self.theme_blend_t =
                self.theme_anim_from + (self.theme_anim_to - self.theme_anim_from) * eased;
        } else {
            self.theme_blend_t = self.theme_anim_to;
        }
        if self.theme_icon_elapsed < THEME_ICON_SECS {
            self.theme_icon_elapsed = (self.theme_icon_elapsed + theme_dt).min(THEME_ICON_SECS);
        }

        self.sync_dialogue_typewriter_fade(dt, state);
    }

    fn sync_dialogue_typewriter_fade(&mut self, dt: f32, state: &UiState) {
        if !state.in_game || !state.dialogue.visible {
            self.dialogue_tw_fade.reset();
            return;
        }
        let enabled = state.settings.typewriter_blur;
        let skip_mode = state.dialogue.skip_mode;
        let done = state.dialogue.typewriter_done;

        if let Some(mode) = state.dialogue.nvl_mode.as_deref() {
            if let Some(last) = state.dialogue.nvl_entries.last() {
                let key = if !last.text.is_empty() {
                    last.text.as_str()
                } else {
                    state.dialogue.full_text.as_str()
                };
                self.dialogue_tw_fade.sync(
                    key,
                    10_000 + state.dialogue.nvl_entries.len(),
                    last.visible_chars,
                    done,
                    skip_mode,
                    enabled,
                    self.clock,
                    dt,
                );
            } else if mode == "nvlm" {
                let key = if !state.dialogue.full_text.is_empty() {
                    state.dialogue.full_text.as_str()
                } else {
                    state.dialogue.text.as_str()
                };
                let vis = if state.dialogue.visible_chars > 0 || !state.dialogue.full_text.is_empty()
                {
                    state.dialogue.visible_chars
                } else {
                    state.dialogue.text.chars().count()
                };
                self.dialogue_tw_fade.sync(
                    key,
                    2,
                    vis,
                    done,
                    skip_mode,
                    enabled,
                    self.clock,
                    dt,
                );
            } else {
                self.dialogue_tw_fade.reset();
            }
        } else {
            let key = if !state.dialogue.full_text.is_empty() {
                state.dialogue.full_text.as_str()
            } else {
                state.dialogue.text.as_str()
            };
            let vis = if state.dialogue.visible_chars > 0 || !state.dialogue.full_text.is_empty() {
                state.dialogue.visible_chars
            } else {
                state.dialogue.text.chars().count()
            };
            self.dialogue_tw_fade.sync(
                key,
                1,
                vis,
                done,
                skip_mode,
                enabled,
                self.clock,
                dt,
            );
        }
    }

    fn warmup_active_resources(
        &mut self,
        target_size: (u32, u32),
        pixel_scale: [f32; 2],
        state: &UiState,
        renderer: &mut SakiRenderer,
    ) {
        // 0. 按屏按需预热：默认仅加载当前活跃屏（以及弹出中的选择/确认覆盖层）皮肤与字形，
        //    避免冷启动一次性把 9 屏 2560x1440 烘焙图全部塞进内存；显式调用 `start_warmup` 时再走全量预热。
        let active_screen_id = state.screen.as_str();
        self.warm_screen_textures(active_screen_id, Some(state), renderer);
        if active_screen_id == "main_menu" && self.clock > 0.6 {
            let mut opp_state = state.clone();
            opp_state.main_menu_theme_light = !state.main_menu_theme_light;
            self.warm_screen_textures("main_menu", Some(&opp_state), renderer);
            self.warm_screen_textures("save_load", Some(state), renderer);
            self.warm_screen_textures("settings", Some(state), renderer);
        }
        if state.confirm.is_some() {
            self.warm_screen_textures("confirm", Some(state), renderer);
        }
        if !state.choices.is_empty() {
            self.warm_screen_textures("choice", Some(state), renderer);
        }

        // 0.5 仅在打开存读档界面时按需后台异步加载 `.save` 动态缩略图，避免主菜单/剧情期无意义占用显存或阻塞主线程
        let on_save_load = matches!(state.screen, ActiveScreen::Save | ActiveScreen::Load);
        if on_save_load {
            let mut pending_thumbs: Vec<(TextureKey, Vec<u8>)> = Vec::new();
            for slot in &state.save_slots {
                if let (Some(key_str), Some(png)) = (&slot.thumbnail_path, &slot.thumbnail_png) {
                    if key_str.starts_with("save_thumb://") {
                        let key = TextureKey::Named(key_str.clone());
                        if !renderer.has_texture(&key) {
                            pending_thumbs.push((key, png.clone()));
                        }
                    }
                }
            }
            if !pending_thumbs.is_empty() {
                renderer.prefetch_png_bytes(pending_thumbs);
            }
        }

        renderer.pump_prefetched_textures_budget(5.0);
        if self.textures_prefetched {
            self.warmup_next_screen_glyphs(target_size, pixel_scale);
        } else {
            if target_size != self.warmed_glyph_target_size {
                self.warmed_glyph_screens.clear();
                self.warmed_glyph_target_size = target_size;
            }
            let glyph_key = screen_tab_cache_key(active_screen_id, Some(state));
            if !self.warmed_glyph_screens.contains(&glyph_key) {
                self.warmup_screen_glyphs(active_screen_id, Some(state), pixel_scale);
            }
        }
    }

    fn advance_screen_and_overlay_transitions(
        &mut self,
        dt: f32,
        state: &UiState,
    ) -> FrameTransitionState {
        // 1. 界面切换：触发离场退出动效 + 主菜单/剧情间黑幕转场（对齐 .screen-transition 220ms）
        let active_id = state.screen.as_str().to_string();
        if active_id != self.last_screen {
            self.open_dropdown = None;
            self.hovered_uid = None;
            if !self.last_screen.is_empty() {
                let use_matrix_wipe = state
                    .ui_transition
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("matrix_wipe"));
                let is_major_cut = (self.last_screen == "main_menu" && active_id == "dialogue")
                    || (self.last_screen == "dialogue" && active_id == "main_menu");
                if use_matrix_wipe {
                    self.matrix_wipe_timer = Some((0.0, 0.34));
                    self.curtain_timer = None;
                    self.leaving_screen = Some(LeavingScreen {
                        screen_id: self.last_screen.clone(),
                        elapsed: 0.0,
                        duration: 0.18,
                    });
                } else if is_major_cut {
                    self.curtain_timer = Some((0.0, 0.44));
                    self.leaving_screen = Some(LeavingScreen {
                        screen_id: self.last_screen.clone(),
                        elapsed: 0.0,
                        duration: 0.22,
                    });
                } else {
                    self.leaving_screen = Some(LeavingScreen {
                        screen_id: self.last_screen.clone(),
                        elapsed: 0.0,
                        duration: 0.26,
                    });
                }
            }
            let is_first_screen = self.last_screen.is_empty();
            self.last_screen = active_id.clone();
            self.screen_elapsed = if is_first_screen { dt.max(0.0) } else { 0.0 };
            self.tab_elapsed = if is_first_screen { dt.max(0.0) } else { 0.0 };
            if active_id == "history" {
                self.history_pending_scroll_bottom = true;
            }
        } else {
            self.screen_elapsed += dt;
        }

        // 更新离场屏与黑幕转场计时
        if let Some(lv) = self.leaving_screen.as_mut() {
            lv.elapsed += dt;
            if lv.elapsed >= lv.duration {
                self.leaving_screen = None;
            }
        }
        if let Some((el, dur)) = self.curtain_timer.as_mut() {
            *el += dt;
            if *el >= *dur {
                self.curtain_timer = None;
            }
        }
        if let Some((el, dur)) = self.matrix_wipe_timer.as_mut() {
            *el += dt;
            if *el >= *dur {
                self.matrix_wipe_timer = None;
            }
        }

        // 设置/帮助/鉴赏分页切换时重播错峰进场动效
        if state.settings.settings_tab != self.last_settings_tab
            || state.settings.help_tab != self.last_help_tab
            || state.gallery.tab != self.last_gallery_tab
        {
            self.open_dropdown = None;
            self.hovered_uid = None;
            self.last_settings_tab = state.settings.settings_tab.clone();
            self.last_help_tab = state.settings.help_tab.clone();
            self.last_gallery_tab = state.gallery.tab.clone();
            self.tab_elapsed = 0.0;
        } else {
            self.tab_elapsed += dt;
        }

        // 对话框独立震颤计时（dialogue_shake，360ms 8 关键帧）
        if state.dialogue.dialogue_shake_nonce != self.last_dialogue_shake_nonce {
            self.last_dialogue_shake_nonce = state.dialogue.dialogue_shake_nonce;
            self.dialogue_shake_elapsed = 0.0;
        } else {
            self.dialogue_shake_elapsed = (self.dialogue_shake_elapsed + dt).min(10.0);
        }

        // nvl3 / nvl4 / nvl5 随机位置单句淡入计时
        if state.dialogue.nvl_float_seed != self.last_nvl_float_seed {
            self.last_nvl_float_seed = state.dialogue.nvl_float_seed;
            self.nvl_float_elapsed = 0.0;
        } else {
            self.nvl_float_elapsed = (self.nvl_float_elapsed + dt).min(10.0);
        }

        // 对白隐藏/恢复平滑进出（对齐 .dialogue-panel 340ms 下滑隐去 / 420ms 上浮显现）
        let hide_target = if active_id == "dialogue" && state.dialogue.hidden {
            1.0
        } else {
            0.0
        };
        let hide_speed = if hide_target > 0.5 { dt / 0.30 } else { dt / 0.36 };
        self.dialogue_hide_t += (hide_target - self.dialogue_hide_t) * hide_speed.clamp(0.0, 1.0);
        if (self.dialogue_hide_t - hide_target).abs() < 0.004 {
            self.dialogue_hide_t = hide_target;
        }

        // NVL / NVL2 / NVL6 / ADV 切换淡入淡出状态机（nvl-panel-enter 560ms / exit 500ms）
        if !state.in_game {
            self.last_dialogue_mode = DialogueVisualMode::Hidden;
            self.dialogue_mode_elapsed = 0.0;
            self.nvl_cached_entries.clear();
            self.nvl_cached_expected_lines.clear();
            self.leaving_nvl = None;
            self.adv_delay_after_nvl = 0.0;
        } else if active_id == "dialogue" {
            let cur_mode = DialogueVisualMode::from_state(state);
            if state.dialogue.skip_mode {
                self.leaving_nvl = None;
                self.adv_delay_after_nvl = 0.0;
                self.dialogue_mode_elapsed = 10.0;
                self.last_dialogue_mode = cur_mode;
                if cur_mode.is_nvl() {
                    self.nvl_cached_entries = state.dialogue.nvl_entries.clone();
                    self.nvl_cached_expected_lines = state.dialogue.nvl_expected_lines.clone();
                }
            } else {
                if cur_mode != self.last_dialogue_mode {
                    if self.last_dialogue_mode.is_nvl() && !self.nvl_cached_entries.is_empty() {
                        self.leaving_nvl = Some(LeavingNvl {
                            mode: self.last_dialogue_mode,
                            entries: self.nvl_cached_entries.clone(),
                            expected_lines: self.nvl_cached_expected_lines.clone(),
                            elapsed: 0.0,
                            duration: 0.50,
                        });
                        if cur_mode == DialogueVisualMode::Adv {
                            self.adv_delay_after_nvl = 0.24;
                        } else {
                            self.adv_delay_after_nvl = 0.0;
                        }
                    } else if cur_mode.is_nvl() {
                        if self
                            .leaving_nvl
                            .as_ref()
                            .is_some_and(|lv| lv.mode == cur_mode)
                        {
                            self.leaving_nvl = None;
                        }
                        self.adv_delay_after_nvl = 0.0;
                    }
                    self.last_dialogue_mode = cur_mode;
                    self.dialogue_mode_elapsed = 0.0;
                } else {
                    self.dialogue_mode_elapsed += dt;
                }

                if cur_mode.is_nvl() {
                    self.nvl_cached_entries = state.dialogue.nvl_entries.clone();
                    self.nvl_cached_expected_lines = state.dialogue.nvl_expected_lines.clone();
                }

                if let Some(lv) = self.leaving_nvl.as_mut() {
                    lv.elapsed += dt;
                    if lv.elapsed >= lv.duration {
                        self.leaving_nvl = None;
                    }
                }
                if self.adv_delay_after_nvl > 0.0 {
                    self.adv_delay_after_nvl = (self.adv_delay_after_nvl - dt).max(0.0);
                    if self.adv_delay_after_nvl <= 0.0 {
                        self.dialogue_mode_elapsed = 0.0;
                    }
                }
            }
        }

        // 分支选项独立进/出动效计时
        let choices_visible = !state.choices.is_empty() && active_id == "dialogue";
        if choices_visible && !self.was_choices_visible {
            self.choice_elapsed = 0.0;
            self.leaving_choice = None;
        } else if !choices_visible && self.was_choices_visible {
            self.leaving_choice = Some((0.0, 0.22));
        } else if choices_visible {
            self.choice_elapsed += dt;
        }
        self.was_choices_visible = choices_visible;
        if let Some((el, dur)) = self.leaving_choice.as_mut() {
            *el += dt;
            if *el >= *dur {
                self.leaving_choice = None;
            }
        }

        // 开场工作室 Logo 状态同步：阻塞期间禁止底层交互；开始揭幕瞬间重置主菜单入场动效计时
        let splash_blocking = state.is_splash_blocking();
        if splash_blocking {
            self.open_dropdown = None;
            self.hovered_uid = None;
            self.pressed_uid = None;
        } else if self.was_splash_blocking {
            self.screen_elapsed = 0.0;
        }
        self.was_splash_blocking = splash_blocking;

        // 确认弹窗独立进/出动效计时
        let confirm_visible = state.confirm.is_some();
        if confirm_visible {
            self.open_dropdown = None;
        }
        if confirm_visible && !self.was_confirm_visible {
            self.confirm_elapsed = 0.0;
            self.leaving_confirm = None;
        } else if !confirm_visible && self.was_confirm_visible {
            self.leaving_confirm = Some((0.0, 0.22));
        } else if confirm_visible {
            self.confirm_elapsed += dt;
        }
        self.was_confirm_visible = confirm_visible;
        if let Some((el, dur)) = self.leaving_confirm.as_mut() {
            *el += dt;
            if *el >= *dur {
                self.leaving_confirm = None;
            }
        }

        // QuickMenu 自动隐藏收缩状态机（左缘热区 x<72, y<480；离开 0.5s 后 200ms 平滑收起）
        if active_id == "dialogue" && state.settings.auto_hide_quick_menu {
            let in_hotzone = self.mouse_pos[0] < 72.0 && self.mouse_pos[1] < 480.0;
            if in_hotzone {
                self.qm_hide_timer = 0.0;
                self.qm_slide_t = (self.qm_slide_t - dt / 0.20).clamp(0.0, 1.0);
            } else {
                self.qm_hide_timer += dt;
                if self.qm_hide_timer >= 0.50 {
                    self.qm_slide_t = (self.qm_slide_t + dt / 0.20).clamp(0.0, 1.0);
                }
            }
        } else {
            self.qm_hide_timer = 0.0;
            self.qm_slide_t = 0.0;
        }

        // 说话人名块从左到右擦除动画（150ms）
        if active_id == "dialogue" {
            if state.dialogue.speaker != self.last_speaker_text {
                self.last_speaker_text = state.dialogue.speaker.clone();
                self.speaker_wipe_t =
                    if state.dialogue.speaker.is_empty() || !state.settings.speaker_animation {
                        1.0
                    } else {
                        0.0
                    };
            } else if self.speaker_wipe_t < 1.0 {
                self.speaker_wipe_t = (self.speaker_wipe_t + dt / 0.15).clamp(0.0, 1.0);
            }
        }

        // 设置页 TypewriterPreview 实时循环打字机预览（8 条 quotes.preview.1..8，含标点 0.16s 停顿与 2.2s 停留）
        if active_id == "settings" {
            self.tick_typewriter_preview(dt, state);
        }

        // 鼠标追随柔光平滑追踪（对齐 .settings-hover-light）
        let light_lerp = (dt * 12.0).clamp(0.0, 1.0);
        self.hover_light_pos[0] += (self.mouse_pos[0] - self.hover_light_pos[0]) * light_lerp;
        self.hover_light_pos[1] += (self.mouse_pos[1] - self.hover_light_pos[1]) * light_lerp;
        let light_wanted = matches!(
            active_id.as_str(),
            "settings" | "save" | "load" | "history" | "help" | "gallery" | "flowchart"
        ) || confirm_visible;
        let light_target_a = if light_wanted { 1.0 } else { 0.0 };
        self.hover_light_alpha +=
            (light_target_a - self.hover_light_alpha) * (dt / 0.18).clamp(0.0, 1.0);

        // 160ms 悬停平滑插值权重（对齐原版 140-180ms ease）
        let rate = (dt / 0.14).clamp(0.0, 1.0);
        let hovered_now = self.hovered_uid.clone();
        for (uid, val) in self.hover_blend.iter_mut() {
            let target = if hovered_now.as_deref() == Some(uid.as_str()) {
                1.0
            } else {
                0.0
            };
            *val += (target - *val) * rate;
        }
        if let Some(h) = &hovered_now {
            self.hover_blend.entry(h.clone()).or_insert(rate);
        }
        self.hover_blend
            .retain(|k, v| *v > 0.003 || hovered_now.as_deref() == Some(k.as_str()));

        // 推进开关 280ms 平滑滑动动画计时器
        for (_, elapsed, _) in self.toggle_anim.values_mut() {
            if *elapsed < 0.28 {
                *elapsed = (*elapsed + dt).min(0.28);
            }
        }

        self.hit_targets.clear();
        self.scroll_regions.clear();
        self.deferred_tooltips.clear();
        self.gallery_stage_rect = None;
        self.flowchart_canvas_rect = None;
        if state.screen == ActiveScreen::Flowchart
            && (!self.flowchart_view_initialized
                || state.flowchart.reset_counter != self.flowchart_last_reset_counter
                || state.flowchart.chapter != self.flowchart_last_chapter)
        {
            self.flowchart_view_initialized = false;
            self.flowchart_zoom = 1.25;
        }
        self.text
            .set_locale(saki_script::bcp47_locale_for_lang(&state.settings.script_language));
        if let Some(open) = self.open_dropdown.as_mut() {
            open.seen_this_frame = false;
            open.open_elapsed += dt;
        }

        FrameTransitionState {
            active_id,
            choices_visible,
            splash_blocking,
            confirm_visible,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_base_and_leaving_screens(
        &mut self,
        manifest: &UiManifest,
        dt: f32,
        pixel_scale: [f32; 2],
        full_rect: [f32; 4],
        trans: &FrameTransitionState,
        state: &UiState,
        custom: &CustomUiData,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let active_id = trans.active_id.as_str();
        let theme_blend_t = self.theme_blend_t;

        // 2. 先渲染被遮挡的底屏或正在离场的底层界面
        let base_screen_id = if state.in_game { "dialogue" } else { "main_menu" };
        let active_opaque_fullscreen = state.is_sks_project
            && matches!(
                active_id,
                "settings" | "save" | "load" | "history" | "help" | "gallery"
            )
            && !is_windowed_scaffold(state, active_id)
            && !trans.confirm_visible
            && self.leaving_screen.is_none()
            && self.screen_elapsed >= 0.35
            && find_screen(manifest, active_id).is_some_and(screen_has_opaque_ov_panel);
        let show_underlying_base = is_overlay_id(active_id) && !active_opaque_fullscreen;
        if show_underlying_base {
            if let Some(base_scr) = find_screen(manifest, base_screen_id) {
                let base_is_magnetic = base_screen_id == "dialogue"
                    && screens::script_canvas::is_exclusive_script_canvas(state);
                if base_is_magnetic {
                    self.render_script_canvas(state, pixel_scale, full_rect, cmds);
                } else {
                    if state.is_sks_project
                        && base_screen_id == "dialogue"
                        && state.in_game
                        && state.dialogue.visible
                        && !state.dialogue.hidden
                        && !state.dialogue.nvl_entries.is_empty()
                    {
                        if let Some(nvl_mode) = state
                            .dialogue
                            .nvl_mode
                            .as_deref()
                            .filter(|m| matches!(*m, "nvl" | "nvlm" | "nvln"))
                        {
                            self.render_sks_nvl_overlay(
                                nvl_mode,
                                state,
                                pixel_scale,
                                full_rect,
                                renderer,
                                cmds,
                            );
                        }
                    }
                    let base_dark_t = dark_sks_t_for(state, theme_blend_t, &base_scr.id);
                    let base_ctx = root_render_ctx(
                        [0.0, 0.0],
                        1.0,
                        10.0,
                        false,
                        base_dark_t,
                        screen_has_particle_slot(base_scr, state.is_sks_project),
                        false,
                        pixel_scale,
                        full_rect,
                    );
                    for root in &base_scr.nodes {
                        self.render_node(
                            root,
                            &format!("under/{}", base_scr.id),
                            base_ctx,
                            state,
                            custom,
                            None,
                            false,
                            renderer,
                            cmds,
                        );
                    }
                }
            }
        }

        let leaving_clone = self.leaving_screen.clone();
        let mut draw_leaving_on_top = false;
        if let Some(lv) = &leaving_clone {
            if is_overlay_id(&lv.screen_id) && !is_overlay_id(active_id) {
                // 关闭覆盖层返回主菜单/对白：先绘新主屏，再把离场覆盖层叠加在上方做渐隐滑出
                draw_leaving_on_top = true;
            } else if !(show_underlying_base && lv.screen_id == base_screen_id) {
                if let Some(scr) = find_screen(manifest, &lv.screen_id) {
                    let p = (lv.elapsed / lv.duration).clamp(0.0, 1.0);
                    let ease = ease_out_cubic(p);
                    let exit_alpha = (1.0 - ease).clamp(0.0, 1.0);
                    if exit_alpha > 0.01 {
                        let lv_dark_t = dark_sks_t_for(state, theme_blend_t, &scr.id);
                        let ctx = root_render_ctx(
                            [0.0, ease * 10.0],
                            exit_alpha,
                            10.0, // 离场时保持静止终态，仅做整体退场
                            false,
                            lv_dark_t,
                            false,
                            is_windowed_scaffold(state, &scr.id),
                            pixel_scale,
                            full_rect,
                        );
                        for root in &scr.nodes {
                            self.render_node(
                                root,
                                &format!("leave/{}", scr.id),
                                ctx,
                                state,
                                custom,
                                None,
                                false,
                                renderer,
                                cmds,
                            );
                        }
                    }
                }
            }
        }

        // 2.5 开场画布演出（独占脚本画布）：纯净呈现画布演出，不叠画 ADV 对话框与 QuickMenu
        let is_magnetic_wait =
            active_id == "dialogue" && screens::script_canvas::is_exclusive_script_canvas(state);
        if is_magnetic_wait {
            self.render_script_canvas(state, pixel_scale, full_rect, cmds);
        }

        // 2.8 `.sks` 工程原版级累积式 NVL / NVLM / NVLN 渲染（位于对话屏节点 / QuickMenu 下方，绝不遮挡左上角快捷栏）
        let sks_nvl_mode = if state.is_sks_project
            && active_id == "dialogue"
            && state.in_game
            && state.dialogue.visible
            && !state.dialogue.hidden
            && !state.dialogue.nvl_entries.is_empty()
            && !is_magnetic_wait
        {
            state
                .dialogue
                .nvl_mode
                .as_deref()
                .filter(|m| matches!(*m, "nvl" | "nvlm" | "nvln"))
        } else {
            None
        };
        if let Some(nvl_mode) = sks_nvl_mode {
            self.render_sks_nvl_overlay(nvl_mode, state, pixel_scale, full_rect, renderer, cmds);
        }

        // 3. 渲染当前活跃主屏
        if !is_magnetic_wait {
            if let Some(scr) = find_screen(manifest, active_id) {
                let has_child_particle_slot = screen_has_particle_slot(scr, state.is_sks_project);
                if !has_child_particle_slot {
                    if let Some(preset) = scr
                        .nodes
                        .first()
                        .and_then(|n| n.binding.particles.as_deref())
                    {
                        self.tick_and_emit_particles(preset, dt, cmds);
                    }
                }

                let dialogue_alpha = if active_id == "dialogue" {
                    (1.0 - ease_out_cubic(self.dialogue_hide_t)).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let dialogue_dy = if active_id == "dialogue" {
                    ease_out_cubic(self.dialogue_hide_t) * 36.0
                } else {
                    0.0
                };
                let shake_off = if active_id == "dialogue" && self.dialogue_shake_elapsed < 0.36 {
                    sample_dialogue_shake(self.dialogue_shake_elapsed / 0.36)
                } else {
                    [0.0, 0.0]
                };

                if dialogue_alpha > 0.008 {
                    let scr_dark_t = dark_sks_t_for(state, theme_blend_t, &scr.id);
                    let ctx = root_render_ctx(
                        [shake_off[0], dialogue_dy + shake_off[1]],
                        dialogue_alpha,
                        self.screen_elapsed,
                        dialogue_alpha > 0.5 && !trans.splash_blocking,
                        scr_dark_t,
                        has_child_particle_slot,
                        is_windowed_scaffold(state, &scr.id),
                        pixel_scale,
                        full_rect,
                    );
                    for root in &scr.nodes {
                        self.render_node(
                            root, &scr.id, ctx, state, custom, None, false, renderer, cmds,
                        );
                    }
                }
            }
        }

        // 3.1 鉴赏全屏查看器兜底：若当前打开了 CG/背景/表情包/影片查看器但皮肤未声明独立 gallery-viewer-canvas 节点，自动叠加原生全屏查看器
        if active_id == "gallery"
            && state.gallery.viewer_kind.is_some()
            && !self.gallery_viewer_rendered_this_frame
        {
            self.render_gallery_viewer_canvas(
                [0.0, 0.0, 1280.0, 720.0],
                1.0,
                state,
                renderer,
                cmds,
            );
        }

        // 3.2 剧情特殊浮现层：nvl3/nvl4/nvl5 随机位置单句、非 SKS nvlm 影院黑边字幕 & web text (whisper/near/shout) & 影片跳过提示
        if active_id == "dialogue" && state.in_game && !state.dialogue.hidden && !is_magnetic_wait {
            if !state.is_sks_project {
                self.render_nvlm_cinema_overlay(state, pixel_scale, full_rect, cmds);
            }
            self.render_nvl_float_overlay(state, pixel_scale, cmds);
            self.render_web_text_overlay(state, pixel_scale, cmds);
        }
        if active_id == "video_cutscene" {
            if let Some(hint) = state.video_skip_hint.as_deref().filter(|s| !s.is_empty()) {
                let rect = [920.0, 650.0, 324.0, 38.0];
                cmds.push(UiDrawCommand::Quad {
                    rect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [0.03, 0.04, 0.07, 0.72],
                    border_color: [0.95, 0.90, 0.75, 0.36],
                    border_width: 1.0,
                    radius: 2.0,
                    texture: None,
                });
                let glyphs = self.text.layout_text(
                    hint,
                    rect,
                    [0.0, 14.0, 0.0, 14.0],
                    "FeiHua Song Ti, PingFang SC",
                    15.0,
                    400,
                    22.0,
                    0.8,
                    "center",
                    [0.97, 0.96, 0.92, 0.94],
                    Some([0.0, 0.0, 0.0, 0.65]),
                    None,
                    true,
                    true,
                    pixel_scale,
                );
                if !glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs });
                }
            }
        }

        // 3.5 若是从覆盖层（设置/存读档/履历/帮助）退出返回，把离场覆盖层叠加在上方做完整退出动画
        if draw_leaving_on_top {
            if let Some(lv) = &leaving_clone {
                if let Some(scr) = find_screen(manifest, &lv.screen_id) {
                    let p = (lv.elapsed / lv.duration).clamp(0.0, 1.0);
                    let ease = ease_out_cubic(p);
                    let exit_alpha = (1.0 - ease).clamp(0.0, 1.0);
                    if exit_alpha > 0.01 {
                        let lv_dark_t = dark_sks_t_for(state, theme_blend_t, &scr.id);
                        let ctx = root_render_ctx(
                            [0.0, ease * 18.0],
                            exit_alpha,
                            10.0,
                            false,
                            lv_dark_t,
                            false,
                            is_windowed_scaffold(state, &scr.id),
                            pixel_scale,
                            full_rect,
                        );
                        for root in &scr.nodes {
                            self.render_node(
                                root,
                                &format!("leave/{}", scr.id),
                                ctx,
                                state,
                                custom,
                                None,
                                false,
                                renderer,
                                cmds,
                            );
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_global_popups_and_hud(
        &mut self,
        manifest: &UiManifest,
        pixel_scale: [f32; 2],
        full_rect: [f32; 4],
        trans: &FrameTransitionState,
        state: &UiState,
        custom: &CustomUiData,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let screens = &manifest.screens;
        let theme_blend_t = self.theme_blend_t;

        // 4. 叠加全局浮层：`choice`、`confirm`、`toast`（均支持独立进/出动画）
        if trans.choices_visible {
            if let Some(scr) = screens.iter().find(|s| s.id == "choice") {
                let ch_dark_t = dark_sks_t_for(state, theme_blend_t, &scr.id);
                let ctx = root_render_ctx(
                    [0.0, 0.0],
                    1.0,
                    self.choice_elapsed,
                    true,
                    ch_dark_t,
                    false,
                    false,
                    pixel_scale,
                    full_rect,
                );
                for root in &scr.nodes {
                    self.render_node(
                        root, &scr.id, ctx, state, custom, None, false, renderer, cmds,
                    );
                }
            }
        } else if let Some((el, dur)) = self.leaving_choice {
            if let Some(scr) = screens.iter().find(|s| s.id == "choice") {
                let ease = ease_out_cubic((el / dur).clamp(0.0, 1.0));
                let a = (1.0 - ease).clamp(0.0, 1.0);
                if a > 0.01 {
                    let ch_dark_t = dark_sks_t_for(state, theme_blend_t, &scr.id);
                    let ctx = root_render_ctx(
                        [0.0, ease * 14.0],
                        a,
                        10.0,
                        false,
                        ch_dark_t,
                        false,
                        false,
                        pixel_scale,
                        full_rect,
                    );
                    for root in &scr.nodes {
                        self.render_node(
                            root,
                            "leave/choice",
                            ctx,
                            state,
                            custom,
                            None,
                            false,
                            renderer,
                            cmds,
                        );
                    }
                }
            }
        }

        if trans.confirm_visible {
            if let Some(scr) = screens.iter().find(|s| s.id == "confirm") {
                let cf_dark_t = dark_sks_t_for(state, theme_blend_t, &scr.id);
                let ctx = root_render_ctx(
                    [0.0, 0.0],
                    1.0,
                    self.confirm_elapsed,
                    true,
                    cf_dark_t,
                    false,
                    false,
                    pixel_scale,
                    full_rect,
                );
                for root in &scr.nodes {
                    self.render_node(
                        root, &scr.id, ctx, state, custom, None, false, renderer, cmds,
                    );
                }
            }
        } else if let Some((el, dur)) = self.leaving_confirm {
            if let Some(scr) = screens.iter().find(|s| s.id == "confirm") {
                let ease = ease_out_cubic((el / dur).clamp(0.0, 1.0));
                let a = (1.0 - ease).clamp(0.0, 1.0);
                if a > 0.01 {
                    let cf_dark_t = dark_sks_t_for(state, theme_blend_t, &scr.id);
                    let ctx = root_render_ctx(
                        [0.0, ease * 16.0],
                        a,
                        10.0,
                        false,
                        cf_dark_t,
                        false,
                        false,
                        pixel_scale,
                        full_rect,
                    );
                    for root in &scr.nodes {
                        self.render_node(
                            root,
                            "leave/confirm",
                            ctx,
                            state,
                            custom,
                            None,
                            false,
                            renderer,
                            cmds,
                        );
                    }
                }
            }
        }

        // 4.5 顶层原生下拉菜单浮层与延迟悬浮提示气泡（盖在当前屏所有控件上方，并保证命中优先级最高）
        if !trans.confirm_visible && !trans.splash_blocking {
            self.render_open_dropdown(state, pixel_scale, cmds);
            if !self.deferred_tooltips.is_empty() {
                cmds.append(&mut self.deferred_tooltips);
            }
        } else {
            self.deferred_tooltips.clear();
        }

        // 5. 鼠标追随柔光光斑（.settings-hover-light，380×380px 柔光；`.sks` 工程禁用冷蓝白光斑）
        if !state.is_sks_project && self.hover_light_alpha > 0.01 && trans.active_id != "launcher" {
            let sz = 380.0;
            cmds.push(UiDrawCommand::RadialGlow {
                rect: [
                    self.hover_light_pos[0] - sz * 0.5,
                    self.hover_light_pos[1] - sz * 0.5,
                    sz,
                    sz,
                ],
                color: [1.0, 1.0, 1.0, 0.14 * self.hover_light_alpha],
                power: 2.3,
            });
            let inner_sz = 150.0;
            cmds.push(UiDrawCommand::RadialGlow {
                rect: [
                    self.hover_light_pos[0] - inner_sz * 0.5,
                    self.hover_light_pos[1] - inner_sz * 0.5,
                    inner_sz,
                    inner_sz,
                ],
                color: [0.85, 0.90, 1.0, 0.08 * self.hover_light_alpha],
                power: 2.0,
            });
        }

        // 6. Toast 通知
        if state.toast.is_some() {
            if let Some(scr) = screens.iter().find(|s| s.id == "toast") {
                let t_dark_t = dark_sks_t_for(state, theme_blend_t, &scr.id);
                let ctx = root_render_ctx(
                    [0.0, 0.0],
                    1.0,
                    self.screen_elapsed,
                    false,
                    t_dark_t,
                    false,
                    false,
                    pixel_scale,
                    full_rect,
                );
                for root in &scr.nodes {
                    self.render_node(
                        root, &scr.id, ctx, state, custom, None, false, renderer, cmds,
                    );
                }
            } else if let Some(toast) = &state.toast {
                let rect = [430.0, 28.0, 420.0, 40.0];
                let (bg_c, bd_c, bar_c, txt_c, glow_c) = if state.is_sks_project {
                    let t = self.theme_blend_t;
                    (
                        lerp_color([0.97, 0.95, 0.92, 0.95], [0.094, 0.102, 0.106, 0.95], t),
                        lerp_color([0.541, 0.392, 0.325, 0.45], [0.349, 0.467, 0.518, 0.55], t),
                        lerp_color([0.541, 0.392, 0.325, 0.85], [0.561, 0.663, 0.706, 0.90], t),
                        lerp_color([0.32, 0.24, 0.20, 0.96], [0.890, 0.906, 0.910, 0.96], t),
                        None,
                    )
                } else {
                    (
                        [0.02, 0.03, 0.06, 0.84],
                        [0.50, 0.60, 1.0, 0.42],
                        [0.49, 0.60, 1.0, 0.82],
                        [0.96, 0.97, 1.0, 0.94],
                        Some([0.49, 0.60, 1.0, 0.25]),
                    )
                };
                cmds.push(UiDrawCommand::Quad {
                    rect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: bg_c,
                    border_color: bd_c,
                    border_width: 1.0,
                    radius: if state.is_sks_project { 0.0 } else { 2.0 },
                    texture: None,
                });
                cmds.push(UiDrawCommand::Quad {
                    rect: [rect[0], rect[1], 2.5, rect[3]],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: bar_c,
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
                let glyphs = self.text.layout_text(
                    &toast.message,
                    rect,
                    [0.0, 16.0, 0.0, 16.0],
                    "FeiHua Song Ti, PingFang SC",
                    14.0,
                    400,
                    20.0,
                    0.3,
                    "center",
                    txt_c,
                    glow_c,
                    None,
                    true,
                    true,
                    pixel_scale,
                );
                if !glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs });
                }
            }
        }

        // 6.5 实时 FPS 徽章（设置页开发者开关 settings.show_fps 控制，右上角安全区）
        if state.settings.show_fps {
            let fps_rect = [1184.0, 10.0, 84.0, 26.0];
            let fps_label = format!("FPS: {}", self.ema_fps.round() as u32);
            cmds.push(UiDrawCommand::Quad {
                rect: fps_rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.06, 0.08, 0.10, 0.78],
                border_color: [0.56, 0.78, 0.68, 0.45],
                border_width: 1.0,
                radius: 0.0,
                texture: None,
            });
            let glyphs = self.text.layout_text(
                &fps_label,
                fps_rect,
                [0.0, 4.0, 0.0, 4.0],
                "SourceHanSansCN-Bold, PingFang SC",
                12.5,
                600,
                16.0,
                0.2,
                "center",
                [0.66, 0.94, 0.78, 0.96],
                None,
                None,
                true,
                true,
                pixel_scale,
            );
            if !glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs });
            }
        }

        // 7. 切屏转场：支持 20×12 方块矩阵波浪全局转场（ui_transition == "matrix_wipe"）或默认黑幕转场（.screen-transition）
        if let Some((el, dur)) = self.matrix_wipe_timer {
            let cols = 20usize;
            let rows = 12usize;
            let [fx, fy, fw, fh] = full_rect;
            let cw = fw / cols as f32;
            let ch = fh / rows as f32;
            let mid = dur * 0.48;
            let wipe_hash = |a: i32, b: i32| -> f32 {
                let mut x = (a as u32)
                    .wrapping_mul(374_761_393)
                    .wrapping_add((b as u32).wrapping_mul(668_265_263));
                x = (x ^ (x >> 13)).wrapping_mul(1_274_126_177);
                x ^= x >> 16;
                (x & 0x00FF_FFFF) as f32 / 16_777_216.0
            };
            for r in 0..rows {
                for c in 0..cols {
                    let diag = (c as f32 / (cols - 1) as f32) * 0.65
                        + (r as f32 / (rows - 1) as f32) * 0.35;
                    let jitter = wipe_hash(c as i32 * 3, r as i32 * 5) * 0.14;
                    let phase_offset = (diag + jitter) * 0.115;
                    let local = if el < mid {
                        ((el - phase_offset * 0.6) / 0.095).clamp(0.0, 1.0)
                    } else {
                        1.0 - (((el - mid) - phase_offset * 0.6) / 0.105).clamp(0.0, 1.0)
                    };
                    if local <= 0.01 {
                        continue;
                    }
                    let size_w = cw * local;
                    let size_h = ch * local;
                    let x = fx + c as f32 * cw + (cw - size_w) * 0.5;
                    let y = fy + r as f32 * ch + (ch - size_h) * 0.5;
                    let is_flash = local > 0.25
                        && local < 0.72
                        && wipe_hash(c as i32 + 19, r as i32 + 47) > 0.82;
                    let color = if is_flash {
                        [1.0, 1.0, 1.0, 1.0]
                    } else {
                        [0.0, 0.0, 0.0, 1.0]
                    };
                    cmds.push(UiDrawCommand::Quad {
                        rect: [x.floor(), y.floor(), size_w.ceil() + 1.0, size_h.ceil() + 1.0],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color,
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                }
            }
        } else if let Some((el, dur)) = self.curtain_timer {
            let half = dur * 0.5;
            let a = if el < half {
                ease_out_cubic((el / half).clamp(0.0, 1.0))
            } else {
                1.0 - ease_out_cubic(((el - half) / half).clamp(0.0, 1.0))
            };
            if a > 0.005 {
                cmds.push(UiDrawCommand::Quad {
                    rect: full_rect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [0.0, 0.0, 0.0, a * 0.92],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
            }
        }

        // 7.5 开场工作室 Logo（.studio-splash，z-index 485：黑底 + object-fit: contain Logo 淡入淡出 + 黑幕揭开）
        self.render_studio_splash(state, full_rect, renderer, cmds);
    }
}
