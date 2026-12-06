//! 统一菜单空间（Save / Load / Gallery / Settings / About / 独立 Log）像素级实现。
//!
//! - 全屏 / 可拖拽可 8 方向缩放窗口双模式外壳（`gui/menu_titlebar.png`、`gui/return.png`）；
//! - 左侧导航栏（`SAVE` / `LOAD` / `SETTINGS` / `ABOUT` / `GALLERY` + 局内 `MAIN MENU`）；
//! - 存档 / 读档 / 画廊 3×2 卡片网格、`save_background1..6` / `gallery_background1..6`、外挂锁/删按钮与 `A/Q/1..9` 分页；
//! - 设置面板 5 大区块（画面/语言/文字/音频/开发者）、像素进度滑块（`gui/bar_button.png`）与 4 语种实时打字机预览；
//! - 独立无侧栏历史记录（`LOG`）3 列布局、键盘/滚轮导航、600ms 底部 overscroll 关闭保护与确认跳转；
//! - 关于页（`ABOUT`）配置驱动双栏无框排版与可配置制作人员连点故障彩蛋。

use saki_assets::AboutStaffEntry;
use saki_renderer::{TextureKey, UiDrawCommand};
use saki_vm::{GraphicsBackendChoice, SaveSlotInfo, UiCommand, UiState};

use crate::pixel_ui::draw_helpers::{
    HitAction, PixelCursorKind, PixelHitRegion, TextShadowSpec, cover_uv_for_16x9,
    draw_stretch_scrollbar, lerp_rgba, point_in_rect, push_glowing_pixel_icon,
    push_nine_slice_pixel, push_pixel_image, push_pixel_text_styled, push_solid_rect,
    push_styled_image, sfx, with_alpha,
};
use crate::pixel_ui::l10n::{
    TooltipKey, UiLang, UiTextKey, format_delete_save_confirm, format_fps_limit,
    format_graphics_backend_auto_label, format_graphics_backend_name,
    format_switch_backend_confirm, format_transition_speed, format_typewriter_speed,
    lookup_i18n_str, resolve_staff_alias, tooltip, typewriter_preview_lines, ui_text,
};
use crate::pixel_ui::stage_dialogue::probe_texture_aspect;
use crate::pixel_ui::{
    ConfirmDialogMode, ConfirmTarget, MenuSpaceTab, PIXEL_LOGICAL_H, PIXEL_LOGICAL_W,
    PendingGlitchAction, PixelHostAction, PixelHostInput, PixelScrollbarDrag, PixelSliderDrag,
    PixelUiRuntime, ResizeEdge,
};

/// `gui/jump.png` 原始尺寸 46×34 对应的自然宽高比（用于 `BoxFit.contain` 兜底，防止横向拉伸）。
const LOG_JUMP_ICON_NATURAL_ASPECT: f32 = 46.0 / 34.0;

/// 窗口模式最小尺寸（`360 × 270`）。
pub const MENU_WINDOW_MIN_W: f32 = 360.0;
pub const MENU_WINDOW_MIN_H: f32 = 270.0;

/// 历史记录（LOG）打开后底部 overscroll 自动关闭防抖期（`600ms`）。
const LOG_BOTTOM_CLOSE_DEBOUNCE_SECS: f32 = 0.60;

/// 关于页制作人员彩蛋默认连点时间窗口与帧配置（1500ms 内连点 5 次，16 帧 × 75ms）。
const ABOUT_EASTER_EGG_WINDOW_SECS: f32 = 1.50;
const ABOUT_EASTER_EGG_CLICKS: usize = 5;
const ABOUT_GLITCH_FRAME_SECS: f32 = 0.075;
const ABOUT_GLITCH_TOTAL_FRAMES: usize = 16;
const ABOUT_GLITCH_TOTAL_SECS: f32 = ABOUT_GLITCH_FRAME_SECS * ABOUT_GLITCH_TOTAL_FRAMES as f32;

/// 存档页签完整顺序（11 页：`A`, `Q`, `1..=9`）。
const SAVE_PAGE_SEQUENCE: [&str; 11] = [
    "auto", "quick", "1", "2", "3", "4", "5", "6", "7", "8", "9",
];

// ============================================================================
// 统一菜单空间入口（6 个公开给 mod.rs 的交互/绘制函数）
// ============================================================================

pub(crate) fn draw_menu_space(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    host: &PixelHostInput,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let Some(tab) = rt.menu_space.active_tab else {
        return;
    };
    let standalone = rt.menu_space.standalone_log || tab == MenuSpaceTab::Log;
    let lang = UiLang::from_script_lang(&state.settings.script_language);
    let interactive =
        rt.loading.is_none() && rt.overlays.confirm_dialog.is_none() && !rt.glitch.active;

    // 推进设置页打字机预览与关于页故障彩蛋计时器
    if tab == MenuSpaceTab::Settings {
        tick_typewriter_preview(rt, state, lang);
    }
    if rt.menu_space.about_glitch_timer > 0.0 {
        rt.menu_space.about_glitch_timer =
            (rt.menu_space.about_glitch_timer - rt.last_dt).max(0.0);
        let elapsed = (ABOUT_GLITCH_TOTAL_SECS - rt.menu_space.about_glitch_timer).max(0.0);
        rt.menu_space.about_glitch_frame = ((elapsed / ABOUT_GLITCH_FRAME_SECS).floor() as usize)
            .min(ABOUT_GLITCH_TOTAL_FRAMES - 1);
    }

    // 顶栏已分离到独立区域 `top_bar_commands`，虚拟画布内 top_inset = 0
    let _ = host;
    let (lw, lh) = rt.logical_size();
    let is_windowed = rt.is_menu_windowed(state);

    let panel_rect = if is_windowed {
        rt.current_menu_window_rect()
    } else {
        [0.0, 0.0, lw, lh]
    };

    // 严格保留按比例加权缩放公式：
    // 在 1224×918 窗口下 scaleX=0.6375, scaleY=0.85 => ui_scale=0.78625, menu_scale=0.818125, text_scale=0.78625
    let sx = panel_rect[2] / lw.max(1.0);
    let sy = panel_rect[3] / lh.max(1.0);
    let ui_scale = if is_windowed {
        (sy * 0.7 + sx * 0.3).clamp(0.5, 2.0)
    } else {
        1.0
    };
    let menu_scale = if is_windowed {
        (sy * 0.85 + sx * 0.15).clamp(0.5, 2.0)
    } else {
        1.0
    };
    let text_scale = if is_windowed {
        (sy * 0.7 + sx * 0.3).clamp(0.1, 2.0)
    } else {
        1.0
    };
    let screen_ui_scale = (lw / PIXEL_LOGICAL_W)
        .min(lh / PIXEL_LOGICAL_H)
        .clamp(0.5, 2.0);
    let titlebar_visual_h = if is_windowed { 9.0f32 } else { 0.0f32 };

    // 1. 窗口模式外围投影（顶边对齐 panel_rect[1] + 3.0，避开 menu_titlebar.png 顶部 3 行透明区）
    if is_windowed {
        for (expand, alpha) in [(18.0, 0.06), (11.0, 0.09), (5.0, 0.14)] {
            let shadow_top = (panel_rect[1] + 8.0 - expand * 0.6).max(panel_rect[1] + 3.0);
            let shadow_bottom = panel_rect[1] + panel_rect[3] + 8.0 + expand;
            push_solid_rect(
                cmds,
                [
                    panel_rect[0] - expand,
                    shadow_top,
                    panel_rect[2] + expand * 2.0,
                    (shadow_bottom - shadow_top).max(0.0),
                ],
                [0.0, 0.0, 0.0, alpha],
            );
        }
    }

    // 2. 裁剪至菜单面板区域并绘制底色（仅铺 content_rect，严禁盖住 menu_titlebar.png 顶部 3 行透明区）+ 分 Tab 背景图
    cmds.push(UiDrawCommand::PushClip(panel_rect));
    let content_rect = [
        panel_rect[0],
        panel_rect[1] + titlebar_visual_h,
        panel_rect[2],
        (panel_rect[3] - titlebar_visual_h).max(60.0),
    ];
    push_solid_rect(cmds, content_rect, rt.palette.menu_fallback_bg);

    let bg_rel = match tab {
        MenuSpaceTab::Save | MenuSpaceTab::Load | MenuSpaceTab::Gallery => {
            "gui/save_load_gallery_background.png"
        }
        MenuSpaceTab::Settings => "gui/settings_background.png",
        MenuSpaceTab::About | MenuSpaceTab::Log => "gui/log_background.png",
    };
    let bg_tex = rt.resolve_tex(bg_rel);
    let bg_uv = cover_uv_for_16x9(content_rect[2], content_rect[3]);
    let bg_use_linear = is_windowed
        || (rt.pixel_scale[0] - 1.0).abs() > 0.01
        || (rt.pixel_scale[1] - 1.0).abs() > 0.01
        || (lw - PIXEL_LOGICAL_W).abs() > 0.5
        || (lh - PIXEL_LOGICAL_H).abs() > 0.5;
    push_styled_image(
        cmds,
        content_rect,
        bg_uv,
        rt.palette.white,
        bg_tex,
        Some(bg_use_linear),
        None,
        0.0,
    );

    // 3. 窗口模式顶部装饰条与拖拽/8向缩放热区（先注册拖拽区，保证内容按钮优先命中）
    if is_windowed {
        let bar_h = titlebar_visual_h;
        let titlebar_tex = rt.resolve_tex("gui/menu_titlebar.png");
        push_nine_slice_pixel(
            cmds,
            [panel_rect[0], panel_rect[1], panel_rect[2], bar_h],
            titlebar_tex,
            [1208.0, 9.0],
            [6.0, 0.0, 1196.0, 9.0],
            rt.palette.white,
        );

        if interactive {
            let corner = (20.0 * screen_ui_scale).clamp(14.0, 28.0);
            let drag_h = 72.0;
            rt.hit_regions.push(PixelHitRegion {
                id: "menu_window_drag".into(),
                rect: [
                    panel_rect[0] + corner,
                    panel_rect[1],
                    (panel_rect[2] - corner * 2.0).max(1.0),
                    drag_h,
                ],
                clip: Some(panel_rect),
                action: HitAction::MenuWindowDrag,
                cursor: PixelCursorKind::Move,
                tooltip: None,
                hover_sound: false,
                enabled: true,
            });
        }
    }

    // 4. 计算左右分栏区域（railWidth = (width * 0.22).clamp(220.0, 360.0)）
    let right_rect = if standalone {
        content_rect
    } else {
        let rail_w = (content_rect[2] * 0.22).clamp(220.0, 360.0);
        draw_left_tab_rail(
            rt,
            state,
            tab,
            [content_rect[0], content_rect[1], rail_w, content_rect[3]],
            content_rect,
            menu_scale,
            text_scale,
            interactive,
            cmds,
        );
        [
            content_rect[0] + rail_w,
            content_rect[1],
            (content_rect[2] - rail_w).max(160.0),
            content_rect[3],
        ]
    };

    // 5. 右侧顶部大标题（flex: 1 = 20% 高）+ 主体内容区（flex: 4 = 80% 高）
    let title_h = content_rect[3] * 0.20;
    let title_rect = [
        right_rect[0] + 30.0 * ui_scale,
        right_rect[1] + 8.0 * ui_scale,
        (right_rect[2] - 60.0 * ui_scale).max(80.0),
        (title_h - 16.0 * ui_scale).max(40.0),
    ];
    let body_rect = [
        right_rect[0],
        right_rect[1] + title_h,
        right_rect[2],
        (right_rect[3] - title_h).max(120.0),
    ];

    let title_str = resolve_page_title(tab, state);
    let title_glow = if tab == MenuSpaceTab::Log {
        rt.palette.log_glow_magenta
    } else {
        rt.palette.title_glow_blue
    };
    let title_shadows = [
        TextShadowSpec::glow(title_glow, 12.0, 0.0),
        TextShadowSpec::glow(title_glow, 22.0, 0.0),
    ];
    let menu_font = rt.menu_font_stack();
    push_pixel_text_styled(
        cmds,
        &mut rt.text,
        title_str,
        title_rect,
        &menu_font,
        75.0 * text_scale,
        400,
        1.0,
        1.2,
        "center",
        rt.palette.menu_text,
        &title_shadows,
        true,
        true,
        rt.pixel_scale,
        Some("en-US"),
    );

    // 6. 分页面主体绘制
    match tab {
        MenuSpaceTab::Save => draw_save_load_gallery_page(
            rt,
            state,
            GridMode::Save,
            body_rect,
            content_rect,
            ui_scale,
            text_scale,
            lang,
            interactive,
            cmds,
        ),
        MenuSpaceTab::Load => draw_save_load_gallery_page(
            rt,
            state,
            GridMode::Load,
            body_rect,
            content_rect,
            ui_scale,
            text_scale,
            lang,
            interactive,
            cmds,
        ),
        MenuSpaceTab::Gallery => draw_save_load_gallery_page(
            rt,
            state,
            GridMode::Gallery,
            body_rect,
            content_rect,
            ui_scale,
            text_scale,
            lang,
            interactive,
            cmds,
        ),
        MenuSpaceTab::Settings => draw_settings_page(
            rt,
            state,
            host,
            body_rect,
            content_rect,
            ui_scale,
            menu_scale,
            text_scale,
            lang,
            interactive,
            cmds,
        ),
        MenuSpaceTab::About => draw_about_page(
            rt,
            state,
            body_rect,
            content_rect,
            ui_scale,
            text_scale,
            lang,
            interactive,
            cmds,
        ),
        MenuSpaceTab::Log => draw_log_page(
            rt,
            state,
            body_rect,
            content_rect,
            ui_scale,
            menu_scale,
            text_scale,
            lang,
            interactive,
            cmds,
        ),
    }

    // 7. 返回按钮（gui/return.png 81×50 → 71×40 * ui_scale；普通菜单左下，独立 LOG 右下）
    draw_return_button(rt, content_rect, standalone, ui_scale, interactive, cmds);

    cmds.push(UiDrawCommand::PopClip);

    // 8. 窗口模式 8 方向边缘缩放热区（最晚注册，使用外层 screen_ui_scale 紧贴窗口内侧）
    if is_windowed && interactive {
        register_window_resize_regions(rt, panel_rect, screen_ui_scale);
    }
}

pub(crate) fn handle_menu_space_action(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    action: &HitAction,
) -> bool {
    let lang = UiLang::from_script_lang(&state.settings.script_language);

    match action {
        HitAction::MenuClose => {
            let _ = handle_menu_space_pointer_up(rt);
            rt.push_sound(sfx::BACK);
            rt.trigger_menu_glitch(state, Some(PendingGlitchAction::CloseMenuSpace));
            true
        }
        HitAction::MenuTab(target_tab) => {
            let _ = handle_menu_space_pointer_up(rt);
            if *target_tab == MenuSpaceTab::Save && !state.in_game {
                return true;
            }
            if rt.menu_space.active_tab != Some(*target_tab) {
                rt.push_sound(sfx::CLICK);
                rt.menu_space.active_tab = Some(*target_tab);
                rt.menu_space.standalone_log = *target_tab == MenuSpaceTab::Log;
                if *target_tab == MenuSpaceTab::Log {
                    rt.menu_space.log_opened_at = rt.clock;
                    rt.menu_space.log_selected_index = state.history.len().checked_sub(1);
                    rt.menu_space.log_scroll = 0.0;
                }
                rt.push_vm_cmd(UiCommand::OpenScreen(target_tab.to_screen()));
            }
            true
        }
        HitAction::MenuReturnToMainMenu => {
            rt.push_sound(sfx::BACK);
            rt.open_confirm_dialog(
                ui_text(UiTextKey::ConfirmReturnMainMenu, lang).to_string(),
                ConfirmDialogMode::YesNo,
                rt.palette.brand_purple_speaker,
                true,
                ConfirmTarget::ReturnToMainMenu,
            );
            true
        }
        HitAction::MenuWindowDrag => {
            let r = rt.menu_space.window_rect;
            rt.menu_space.dragging_window_offset =
                Some([rt.mouse_pos[0] - r[0], rt.mouse_pos[1] - r[1]]);
            true
        }
        HitAction::MenuWindowResize(edge) => {
            rt.menu_space.resizing_window =
                Some((*edge, rt.mouse_pos, rt.menu_space.window_rect));
            true
        }
        HitAction::SaveSlotClick {
            slot_id,
            is_save_mode,
        } => {
            let slot_opt = state.save_slots.iter().find(|s| s.slot_id == *slot_id);
            if *is_save_mode {
                let current_tab = current_save_page_tab(state);
                if !state.in_game || current_tab == "auto" {
                    rt.push_sound(sfx::BACK);
                    return true;
                }
                if current_tab == "quick" {
                    let is_slot_zero = state
                        .save_slots
                        .first()
                        .map(|s| s.slot_id == *slot_id)
                        .unwrap_or(false)
                        || slot_id == "quick-1"
                        || slot_id.eq_ignore_ascii_case("quick");
                    if is_slot_zero {
                        rt.push_sound(sfx::CLICK);
                        rt.push_vm_cmd(UiCommand::QuickSave);
                    } else {
                        rt.push_sound(sfx::BACK);
                    }
                    return true;
                }
                if slot_opt.is_some_and(|s| s.is_locked) {
                    rt.push_sound(sfx::BACK);
                    return true;
                }
                rt.push_sound(sfx::CLICK);
                if slot_opt.is_some_and(|s| s.exists) {
                    rt.open_confirm_dialog(
                        format_overwrite_save_confirm(slot_id, lang),
                        ConfirmDialogMode::YesNo,
                        rt.palette.brand_purple_speaker,
                        true,
                        ConfirmTarget::OverwriteSaveSlot(slot_id.clone()),
                    );
                } else {
                    rt.push_vm_cmd(UiCommand::SaveSlot(slot_id.clone()));
                }
            } else if slot_opt.is_some_and(|s| s.exists) {
                rt.push_sound(sfx::CLICK);
                rt.trigger_glitch(
                    state,
                    Some(PendingGlitchAction::SubmitVmCommand(UiCommand::LoadSlot(
                        slot_id.clone(),
                    ))),
                );
            }
            true
        }
        HitAction::SaveSlotToggleLock(slot_id) => {
            rt.push_sound(sfx::ADJUST);
            rt.push_vm_cmd(UiCommand::ToggleLockSlot(slot_id.clone()));
            true
        }
        HitAction::SaveSlotRequestDelete(slot_id) => {
            rt.push_sound(sfx::CLICK);
            rt.open_confirm_dialog(
                format_delete_save_confirm(slot_id, lang),
                ConfirmDialogMode::YesNo,
                rt.palette.brand_purple_speaker,
                true,
                ConfirmTarget::DeleteSaveSlot(slot_id.clone()),
            );
            true
        }
        HitAction::SavePageTab(tab_key) => {
            rt.push_sound(sfx::CLICK);
            if rt.menu_space.active_tab == Some(MenuSpaceTab::Gallery) {
                if let Ok(page) = tab_key.parse::<usize>() {
                    rt.push_vm_cmd(UiCommand::SetSavePage(page.clamp(1, 9)));
                }
            } else {
                rt.push_vm_cmd(UiCommand::SetSaveTab(tab_key.clone()));
            }
            true
        }
        HitAction::SavePageStep(delta) => {
            rt.push_sound(sfx::CLICK);
            if rt.menu_space.active_tab == Some(MenuSpaceTab::Gallery) {
                let cur = state.save_page.clamp(1, 9) as i32;
                let next = (cur + *delta).clamp(1, 9) as usize;
                rt.push_vm_cmd(UiCommand::SetSavePage(next));
            } else {
                let cur_tab = current_save_page_tab(state);
                let cur_idx = SAVE_PAGE_SEQUENCE
                    .iter()
                    .position(|k| *k == cur_tab)
                    .unwrap_or(2) as i32;
                let next_idx =
                    (cur_idx + *delta).clamp(0, (SAVE_PAGE_SEQUENCE.len() - 1) as i32) as usize;
                rt.push_vm_cmd(UiCommand::SetSaveTab(
                    SAVE_PAGE_SEQUENCE[next_idx].to_string(),
                ));
            }
            true
        }
        HitAction::SettingsOption { key, value } => {
            if key == "graphics_backend" {
                let choice = GraphicsBackendChoice::from_str_loose(value);
                if choice != state.settings.graphics_backend {
                    rt.push_sound(sfx::CLICK);
                    let lang = UiLang::from_script_lang(&state.settings.script_language);
                    let color = rt.palette.brand_purple_speaker;
                    rt.open_confirm_dialog(
                        format_switch_backend_confirm(choice, state.in_game, lang),
                        ConfirmDialogMode::YesNo,
                        color,
                        true,
                        ConfirmTarget::SwitchGraphicsBackend(choice),
                    );
                }
            } else {
                rt.push_sound(sfx::ADJUST);
                apply_settings_option(rt, key, value);
            }
            true
        }
        HitAction::SettingsSlider {
            key,
            track_rect,
            min,
            max,
            steps,
        } => {
            let mut drag = PixelSliderDrag {
                key: key.clone(),
                track_rect: *track_rect,
                min: *min,
                max: *max,
                steps: *steps,
                last_applied_value: f32::NAN,
            };
            let raw = compute_slider_value(&drag, rt.mouse_pos[0]);
            let val = quantize_slider_value(&drag.key, raw, drag.steps);
            drag.last_applied_value = val;
            rt.push_sound(sfx::ADJUST);
            rt.last_slider_sound_at = rt.clock;
            apply_settings_slider(rt, &drag.key, val);
            rt.menu_space.dragging_slider = Some(drag);
            true
        }
        HitAction::LogJump(idx) => {
            rt.push_sound(sfx::CLICK);
            rt.open_confirm_dialog(
                ui_text(UiTextKey::ConfirmLogJump, lang).to_string(),
                ConfirmDialogMode::YesNo,
                rt.palette.brand_purple_speaker,
                true,
                ConfirmTarget::HistoryJump(*idx),
            );
            true
        }
        HitAction::AboutDeveloperEasterEgg => {
            handle_about_developer_click(rt);
            true
        }
        HitAction::ScrollbarStep {
            id,
            delta,
            max_scroll,
        } => {
            rt.push_sound(sfx::ADJUST);
            apply_scrollbar_delta(rt, id, *delta, *max_scroll);
            true
        }
        HitAction::ScrollbarTrack {
            id,
            track_rect,
            thumb_h,
            max_scroll,
            reverse,
        } => {
            let drag = PixelScrollbarDrag {
                id: id.clone(),
                track_rect: *track_rect,
                thumb_h: *thumb_h,
                max_scroll: *max_scroll,
                reverse: *reverse,
            };
            apply_scrollbar_pointer(rt, &drag, rt.mouse_pos[1]);
            rt.menu_space.dragging_scrollbar = Some(drag);
            true
        }
        _ => false,
    }
}

pub(crate) fn handle_menu_space_pointer_move(
    rt: &mut PixelUiRuntime,
    pos: [f32; 2],
    state: &UiState,
) -> bool {
    // 强状态守卫：松手、菜单关闭、存在弹窗或故障转场中立即终止全部菜单拖拽态
    if !rt.mouse_down
        || rt.menu_space.active_tab.is_none()
        || rt.overlays.confirm_dialog.is_some()
        || state.confirm.is_some()
        || rt.glitch.active
    {
        handle_menu_space_pointer_up(rt);
        return false;
    }

    // 设置滑块仅允许在 Settings 标签页激活时拖拽，离开即强制终止
    if rt.menu_space.dragging_slider.is_some()
        && rt.menu_space.active_tab != Some(MenuSpaceTab::Settings)
    {
        handle_menu_space_pointer_up(rt);
        return false;
    }

    let (lw, lh) = rt.logical_size();
    // 1. 窗口拖拽位移
    if let Some(off) = rt.menu_space.dragging_window_offset {
        let mut r = rt.menu_space.window_rect;
        r[0] = pos[0] - off[0];
        r[1] = pos[1] - off[1];
        rt.menu_space.window_rect = clamp_window_rect_in(r, 0.0, lw, lh);
        return true;
    }

    // 2. 窗口 8 方向边缘缩放
    if let Some((edge, start_pos, start_rect)) = rt.menu_space.resizing_window {
        rt.menu_space.window_rect =
            apply_window_resize_in(edge, start_pos, start_rect, pos, 0.0, lw, lh);
        return true;
    }

    // 3. 像素滑块实时拖拽（按步进量化去重 + 独立滑块音效节流）
    if let Some(drag) = rt.menu_space.dragging_slider.clone() {
        let raw = compute_slider_value(&drag, pos[0]);
        let val = quantize_slider_value(&drag.key, raw, drag.steps);
        let changed = drag.last_applied_value.is_nan()
            || (val - drag.last_applied_value).abs() > 1e-4;
        if changed {
            if let Some(active) = rt.menu_space.dragging_slider.as_mut() {
                active.last_applied_value = val;
            }
            apply_settings_slider(rt, &drag.key, val);
            if rt.clock - rt.last_slider_sound_at >= 0.09 {
                rt.push_sound(sfx::ADJUST);
                rt.last_slider_sound_at = rt.clock;
            }
        }
        return true;
    }

    // 4. 自定义像素滚动条拖拽
    if let Some(drag) = rt.menu_space.dragging_scrollbar.clone() {
        apply_scrollbar_pointer(rt, &drag, pos[1]);
        return true;
    }

    false
}

pub(crate) fn handle_menu_space_pointer_up(rt: &mut PixelUiRuntime) -> bool {
    let had = rt.menu_space.dragging_window_offset.is_some()
        || rt.menu_space.resizing_window.is_some()
        || rt.menu_space.dragging_scrollbar.is_some()
        || rt.menu_space.dragging_slider.is_some();
    rt.menu_space.dragging_window_offset = None;
    rt.menu_space.resizing_window = None;
    rt.menu_space.dragging_scrollbar = None;
    rt.menu_space.dragging_slider = None;
    had
}

pub(crate) fn handle_menu_space_scroll(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    delta_y: f32,
) -> bool {
    let Some(tab) = rt.menu_space.active_tab else {
        return false;
    };
    match tab {
        MenuSpaceTab::Settings => {
            if rt.menu_space.settings_max_scroll > 0.5 {
                rt.menu_space.settings_scroll = (rt.menu_space.settings_scroll - delta_y * 64.0)
                    .clamp(0.0, rt.menu_space.settings_max_scroll);
            }
            true
        }
        MenuSpaceTab::About => {
            if rt.menu_space.about_max_scroll > 0.5 {
                rt.menu_space.about_scroll = (rt.menu_space.about_scroll - delta_y * 64.0)
                    .clamp(0.0, rt.menu_space.about_max_scroll);
            }
            true
        }
        MenuSpaceTab::Log => {
            // 反向滚动：log_scroll == 0 表示贴底（最新条目），delta_y > 0 向上翻旧条目
            if delta_y < 0.0
                && rt.menu_space.log_scroll <= 1.0
                && rt.clock - rt.menu_space.log_opened_at >= LOG_BOTTOM_CLOSE_DEBOUNCE_SECS
            {
                rt.push_sound(sfx::BACK);
                rt.trigger_menu_glitch(state, Some(PendingGlitchAction::CloseMenuSpace));
                return true;
            }
            rt.menu_space.log_scroll = (rt.menu_space.log_scroll + delta_y * 64.0)
                .clamp(0.0, rt.menu_space.log_max_scroll);
            true
        }
        MenuSpaceTab::Save | MenuSpaceTab::Load | MenuSpaceTab::Gallery => true,
    }
}

pub(crate) fn handle_menu_space_key(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    key: &str,
) -> bool {
    let Some(tab) = rt.menu_space.active_tab else {
        return false;
    };
    if key == "Escape" {
        let _ = handle_menu_space_pointer_up(rt);
        rt.push_sound(sfx::BACK);
        rt.trigger_menu_glitch(state, Some(PendingGlitchAction::CloseMenuSpace));
        return true;
    }

    if tab == MenuSpaceTab::Log {
        let len = state.history.len();
        let lang = UiLang::from_script_lang(&state.settings.script_language);
        match key {
            "ArrowUp" | "Up" => {
                if len > 0 {
                    let cur = rt.menu_space.log_selected_index.unwrap_or(len - 1);
                    let next = cur.saturating_sub(1);
                    rt.menu_space.log_selected_index = Some(next);
                    sync_log_scroll_to_selected(rt, next, len);
                    rt.push_sound(sfx::HOVER);
                }
                return true;
            }
            "ArrowDown" | "Down" => {
                if len == 0 {
                    rt.push_sound(sfx::BACK);
                    rt.trigger_menu_glitch(state, Some(PendingGlitchAction::CloseMenuSpace));
                    return true;
                }
                let cur = rt.menu_space.log_selected_index.unwrap_or(len - 1);
                if cur + 1 >= len {
                    // 已在最新条按 ↓ 自动关闭 LOG
                    rt.push_sound(sfx::BACK);
                    rt.trigger_menu_glitch(state, Some(PendingGlitchAction::CloseMenuSpace));
                } else {
                    let next = cur + 1;
                    rt.menu_space.log_selected_index = Some(next);
                    sync_log_scroll_to_selected(rt, next, len);
                    rt.push_sound(sfx::HOVER);
                }
                return true;
            }
            "PageUp" => {
                if len > 0 {
                    let cur = rt.menu_space.log_selected_index.unwrap_or(len - 1);
                    let next = cur.saturating_sub(5);
                    rt.menu_space.log_selected_index = Some(next);
                    rt.menu_space.log_scroll = (rt.menu_space.log_scroll + 320.0)
                        .clamp(0.0, rt.menu_space.log_max_scroll);
                    rt.push_sound(sfx::HOVER);
                }
                return true;
            }
            "PageDown" => {
                if len > 0 {
                    let cur = rt.menu_space.log_selected_index.unwrap_or(len - 1);
                    let next = (cur + 5).min(len - 1);
                    rt.menu_space.log_selected_index = Some(next);
                    rt.menu_space.log_scroll = (rt.menu_space.log_scroll - 320.0)
                        .clamp(0.0, rt.menu_space.log_max_scroll);
                    rt.push_sound(sfx::HOVER);
                }
                return true;
            }
            "Enter" | "NumpadEnter" => {
                if let Some(sel) = rt.menu_space.log_selected_index {
                    if let Some(entry) = state.history.get(sel) {
                        if entry.can_jump {
                            rt.push_sound(sfx::CLICK);
                            rt.open_confirm_dialog(
                                ui_text(UiTextKey::ConfirmLogJump, lang).to_string(),
                                ConfirmDialogMode::YesNo,
                                rt.palette.brand_purple_speaker,
                                true,
                                ConfirmTarget::HistoryJump(entry.index),
                            );
                        }
                    }
                }
                return true;
            }
            _ => {}
        }
    }

    false
}

// ============================================================================
// 1. 左侧导航栏、返回按钮与窗口边缘缩放
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn draw_left_tab_rail(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    active_tab: MenuSpaceTab,
    rail_rect: [f32; 4],
    panel_rect: [f32; 4],
    menu_scale: f32,
    text_scale: f32,
    interactive: bool,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let btn_left = panel_rect[0] + panel_rect[2] * 0.035;
    let mut btn_y = panel_rect[1] + panel_rect[3] * 0.40;
    let font_size = 40.0 * text_scale;
    let btn_h = font_size + 4.0 * menu_scale;
    let btn_gap = 27.0 * menu_scale;
    let max_text_w = (rail_rect[0] + rail_rect[2] - btn_left - 16.0 * menu_scale).max(80.0);
    let menu_font = rt.menu_font_stack();

    let tabs: &[(&str, &str, MenuSpaceTab, bool)] = &[
        ("ms_tab_save", "SAVE", MenuSpaceTab::Save, state.in_game),
        ("ms_tab_load", "LOAD", MenuSpaceTab::Load, true),
        ("ms_tab_settings", "SETTINGS", MenuSpaceTab::Settings, true),
        ("ms_tab_about", "ABOUT", MenuSpaceTab::About, true),
        ("ms_tab_gallery", "GALLERY", MenuSpaceTab::Gallery, true),
    ];

    for &(id, label, tab, enabled) in tabs {
        let is_selected = tab == active_tab;
        let ht = if enabled {
            if is_selected { 1.0 } else { rt.hover_t(id) }
        } else {
            0.0
        };
        let alpha = if enabled { 1.0 } else { 0.35 };
        let glow_col = lerp_rgba(rt.palette.menu_glow_default, rt.palette.menu_glow_hover, ht);
        let text_col = with_alpha(rt.palette.menu_text, alpha);
        let shadows = [
            TextShadowSpec::glow(with_alpha(glow_col, alpha), 6.0, 0.0),
            TextShadowSpec::glow(with_alpha(glow_col, alpha), 6.0, 0.0),
        ];
        let draw_rect = [btn_left, btn_y, max_text_w, btn_h];
        let metrics = push_pixel_text_styled(
            cmds,
            &mut rt.text,
            label,
            draw_rect,
            &menu_font,
            font_size,
            400,
            1.0,
            1.2,
            "left",
            text_col,
            &shadows,
            true,
            true,
            rt.pixel_scale,
            Some("en-US"),
        );

        if interactive && enabled {
            let hit_w = (metrics.max_line_width.max(90.0 * menu_scale) + 18.0 * menu_scale)
                .min(max_text_w + 12.0 * menu_scale);
            rt.hit_regions.push(PixelHitRegion {
                id: id.into(),
                rect: [btn_left - 6.0 * menu_scale, btn_y, hit_w, btn_h],
                clip: Some(panel_rect),
                action: HitAction::MenuTab(tab),
                cursor: PixelCursorKind::Click,
                tooltip: None,
                hover_sound: true,
                enabled: true,
            });
        }
        btn_y += btn_h + btn_gap;
    }

    // 局内额外显示 MAIN MENU 按钮（点击二次确认后返回主菜单）
    if state.in_game {
        let id = "ms_tab_main_menu";
        let ht = rt.hover_t(id);
        let glow_col = lerp_rgba(rt.palette.menu_glow_default, rt.palette.menu_glow_hover, ht);
        let text_col = rt.palette.menu_text;
        let shadows = [
            TextShadowSpec::glow(glow_col, 6.0, 0.0),
            TextShadowSpec::glow(glow_col, 6.0, 0.0),
        ];
        let draw_rect = [btn_left, btn_y, max_text_w, btn_h];
        let metrics = push_pixel_text_styled(
            cmds,
            &mut rt.text,
            "MAIN MENU",
            draw_rect,
            &menu_font,
            font_size,
            400,
            1.0,
            1.2,
            "left",
            text_col,
            &shadows,
            true,
            true,
            rt.pixel_scale,
            Some("en-US"),
        );
        if interactive {
            let hit_w = (metrics.max_line_width.max(120.0 * menu_scale) + 18.0 * menu_scale)
                .min(max_text_w + 12.0 * menu_scale);
            rt.hit_regions.push(PixelHitRegion {
                id: id.into(),
                rect: [btn_left - 6.0 * menu_scale, btn_y, hit_w, btn_h],
                clip: Some(panel_rect),
                action: HitAction::MenuReturnToMainMenu,
                cursor: PixelCursorKind::Click,
                tooltip: None,
                hover_sound: true,
                enabled: true,
            });
        }
    }
}

fn draw_return_button(
    rt: &mut PixelUiRuntime,
    panel_rect: [f32; 4],
    on_right: bool,
    ui_scale: f32,
    interactive: bool,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let btn_w = 71.0 * ui_scale;
    let btn_h = 40.0 * ui_scale;
    let btn_x = if on_right {
        panel_rect[0] + panel_rect[2] - 64.0 * ui_scale - btn_w
    } else {
        panel_rect[0] + 64.0 * ui_scale
    };
    let btn_y = panel_rect[1] + panel_rect[3] - 65.0 * ui_scale - btn_h;
    let rect = [btn_x, btn_y, btn_w, btn_h];

    // return.png 源图 81:50 在 71×40 * ui_scale 框内 BoxFit.contain 居中（64.8×40 * ui_scale）
    let img_h = btn_h;
    let img_w = (img_h * (81.0 / 50.0)).min(btn_w);
    let img_rect = [
        btn_x + (btn_w - img_w) * 0.5,
        btn_y + (btn_h - img_h) * 0.5,
        img_w,
        img_h,
    ];

    let id = "menu_return_btn";
    let ht = rt.hover_t(id);
    let pressed = rt.pressed_id.as_deref() == Some(id);
    let glow_t = if pressed { 1.0 } else { ht };

    let tex = rt.resolve_tex("gui/return.png");
    push_glowing_pixel_icon(
        cmds,
        img_rect,
        tex,
        rt.palette.white,
        rt.palette.menu_glow_hover,
        0.75 * glow_t,
        0.45 * glow_t,
        1.0 + 0.08 * glow_t,
        1.0 + 0.16 * glow_t,
        Some(false),
    );

    if interactive {
        rt.hit_regions.push(PixelHitRegion {
            id: id.into(),
            rect,
            clip: Some(panel_rect),
            action: HitAction::MenuClose,
            cursor: PixelCursorKind::Click,
            tooltip: None,
            hover_sound: true,
            enabled: true,
        });
    }
}

fn register_window_resize_regions(
    rt: &mut PixelUiRuntime,
    r: [f32; 4],
    screen_ui_scale: f32,
) {
    let e = (8.0 * screen_ui_scale).clamp(6.0, 14.0);
    let c = (20.0 * screen_ui_scale).clamp(14.0, 28.0);
    let inner_w = (r[2] - c * 2.0).max(1.0);
    let inner_h = (r[3] - c * 2.0).max(1.0);

    // 严格内贴 panel_rect 内侧 [0, e] / [0, c]
    let edges: &[(&str, [f32; 4], ResizeEdge)] = &[
        ("ms_resize_n", [r[0] + c, r[1], inner_w, e], ResizeEdge::North),
        (
            "ms_resize_s",
            [r[0] + c, r[1] + r[3] - e, inner_w, e],
            ResizeEdge::South,
        ),
        ("ms_resize_w", [r[0], r[1] + c, e, inner_h], ResizeEdge::West),
        (
            "ms_resize_e",
            [r[0] + r[2] - e, r[1] + c, e, inner_h],
            ResizeEdge::East,
        ),
        ("ms_resize_nw", [r[0], r[1], c, c], ResizeEdge::NorthWest),
        (
            "ms_resize_ne",
            [r[0] + r[2] - c, r[1], c, c],
            ResizeEdge::NorthEast,
        ),
        (
            "ms_resize_sw",
            [r[0], r[1] + r[3] - c, c, c],
            ResizeEdge::SouthWest,
        ),
        (
            "ms_resize_se",
            [r[0] + r[2] - c, r[1] + r[3] - c, c, c],
            ResizeEdge::SouthEast,
        ),
    ];

    for &(id, rect, edge) in edges {
        rt.hit_regions.push(PixelHitRegion {
            id: id.into(),
            rect,
            clip: None,
            action: HitAction::MenuWindowResize(edge),
            cursor: PixelCursorKind::from_resize_edge(edge),
            tooltip: None,
            hover_sound: false,
            enabled: true,
        });
    }
}

// ============================================================================
// 2. 存档 / 读档 / 画廊（3×2 卡片网格 + A / Q / 1..9 分页）
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GridMode {
    Save,
    Load,
    Gallery,
}

#[allow(clippy::too_many_arguments)]
fn draw_save_load_gallery_page(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    mode: GridMode,
    body_rect: [f32; 4],
    panel_rect: [f32; 4],
    ui_scale: f32,
    text_scale: f32,
    lang: UiLang,
    interactive: bool,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let is_gallery = mode == GridMode::Gallery;
    let is_save = mode == GridMode::Save;
    let cur_tab = current_save_page_tab(state);
    let is_numbered_page = !is_gallery && cur_tab != "auto" && cur_tab != "quick";
    let numbered_page = state.save_page.clamp(1, 9);
    let menu_font = rt.menu_font_stack();
    let settings_font = rt.settings_body_font_stack(lang);

    // 1. 3×2 网格尺寸计算（外边距 24, 列距 36, 行距 72, 比例 384:218, slotSizeScale = 0.8）
    let pager_bottom_pad = 60.0 * ui_scale;
    let pager_h = 54.0 * ui_scale;
    let margin = 24.0 * ui_scale;
    let col_gap = 36.0 * ui_scale;
    let row_gap = 72.0 * ui_scale;

    let grid_area = [
        body_rect[0] + margin,
        body_rect[1] + margin,
        (body_rect[2] - margin * 2.0).max(160.0),
        (body_rect[3] - pager_bottom_pad - pager_h - margin * 2.0).max(120.0),
    ];

    let card_aspect = 384.0 / 218.0;
    let max_w_by_x = ((grid_area[2] - 2.0 * col_gap) / 3.0).max(40.0);
    let max_h_by_y = ((grid_area[3] - row_gap) / 2.0).max(30.0);
    let max_w_by_y = max_h_by_y * card_aspect;
    let item_w = max_w_by_x.min(max_w_by_y) * 0.8;
    let item_h = item_w / card_aspect;
    let slot_scale = item_w / 384.0;

    let total_grid_w = 3.0 * item_w + 2.0 * col_gap;
    let total_grid_h = 2.0 * item_h + row_gap;
    let start_x = grid_area[0] + (grid_area[2] - total_grid_w) * 0.5;
    let start_y = grid_area[1] + (grid_area[3] - total_grid_h) * 0.5;

    let tex_line = rt.resolve_tex("gui/save/save_line.png");
    let tex_hover = rt.resolve_tex("gui/save/save_hover.png");
    let tex_locked = rt.resolve_tex("gui/save/locked.png");
    let tex_unlock = rt.resolve_tex("gui/save/unlock.png");
    let tex_delete = rt.resolve_tex("gui/save/delete.png");

    for i in 0..6usize {
        let row = (i / 3) as f32;
        let col = (i % 3) as f32;
        let card_rect = [
            start_x + col * (item_w + col_gap),
            start_y + row * (item_h + row_gap),
            item_w,
            item_h,
        ];

        let slot: Option<&SaveSlotInfo> = if is_gallery {
            None
        } else {
            state.save_slots.get(i)
        };
        let slot_id = slot
            .map(|s| s.slot_id.clone())
            .unwrap_or_else(|| match cur_tab.as_str() {
                "auto" => format!("auto-{}", i + 1),
                "quick" => format!("quick-{}", i + 1),
                _ => format!("{numbered_page}-{}", i + 1),
            });
        let slot_exists = slot.is_some_and(|s| s.exists);
        let slot_locked = slot.is_some_and(|s| s.is_locked);

        // Quick 页仅第 0 格有效（Save 模式允许点击第 0 格触发 QuickSave）；Auto 页只读
        let slot_clickable = if is_gallery {
            false
        } else if is_save {
            state.in_game
                && ((is_numbered_page && !slot_locked) || (cur_tab == "quick" && i == 0))
        } else {
            slot_exists && (cur_tab != "quick" || i == 0)
        };

        let card_id = format!("save_slot_card_{i}");
        let lock_id = format!("save_slot_lock_{i}");
        let del_id = format!("save_slot_del_{i}");

        let icon_w = 76.0 * slot_scale;
        let icon_h = 64.0 * slot_scale;
        let icon_y = card_rect[1] + item_h - 10.0 * slot_scale;
        let lock_rect = [card_rect[0] + 14.0 * slot_scale, icon_y, icon_w, icon_h];
        let del_rect = [
            card_rect[0] + item_w - icon_w - 14.0 * slot_scale,
            icon_y,
            icon_w,
            icon_h,
        ];

        // 画廊模式禁用 hover；Save/Load 模式收紧 hover 判定为 card_rect 或当前已 hover 卡片的锁/删按钮矩形
        let can_show_aux = !is_gallery && is_numbered_page && slot_exists;
        let was_hovered = rt.hovered_id.as_deref() == Some(card_id.as_str())
            || rt.hovered_id.as_deref() == Some(lock_id.as_str())
            || rt.hovered_id.as_deref() == Some(del_id.as_str())
            || rt.hover_t(&card_id) > 0.01;
        let in_card_rect = interactive && point_in_rect(rt.mouse_pos, card_rect);
        let in_aux_rect = interactive
            && can_show_aux
            && was_hovered
            && (point_in_rect(rt.mouse_pos, lock_rect)
                || (!slot_locked && point_in_rect(rt.mouse_pos, del_rect)));
        let in_card_group = !is_gallery && (in_card_rect || in_aux_rect);
        let ht = if is_gallery {
            0.0
        } else if in_card_group {
            1.0
        } else {
            rt.hover_t(&card_id)
        };

        // Hover 白色提亮底层（Colors.white @ 0.06），位于卡片背景与截图下方（画廊模式禁用）
        if !is_gallery && ht > 0.01 {
            push_solid_rect(cmds, card_rect, [1.0, 1.0, 1.0, 0.06 * ht]);
        }

        // 背景底图（1..=6）
        let bg_rel = if is_gallery {
            format!("gui/gallery/gallery_background{}.png", i + 1)
        } else {
            format!("gui/save/save_background{}.png", i + 1)
        };
        let card_bg_tex = rt.resolve_tex(&bg_rel);
        push_pixel_image(cmds, card_rect, card_bg_tex, 1.0);

        // 截图缩略图层（有存档时覆盖卡片，按 384:218 与 16:9 比例做 BoxFit.cover UV 裁剪）
        if let Some(s) = slot.filter(|s| s.exists) {
            if let Some(thumb_key) = resolve_save_thumbnail_key(s) {
                let thumb_uv = cover_uv_for_16x9(card_rect[2], card_rect[3]);
                push_styled_image(
                    cmds,
                    card_rect,
                    thumb_uv,
                    rt.palette.white,
                    thumb_key,
                    Some(true),
                    None,
                    0.0,
                );
            } else {
                // 无截图占位：白 @ 0.08 + 摘要文字
                push_solid_rect(cmds, card_rect, [1.0, 1.0, 1.0, 0.08]);
                let summary = if !s.excerpt.trim().is_empty() {
                    s.excerpt.trim()
                } else {
                    s.save_name.trim()
                };
                if !summary.is_empty() {
                    let pad = 12.0 * slot_scale;
                    push_pixel_text_styled(
                        cmds,
                        &mut rt.text,
                        summary,
                        [
                            card_rect[0] + pad,
                            card_rect[1] + pad,
                            (item_w - pad * 2.0).max(20.0),
                            (item_h - pad * 2.0).max(20.0),
                        ],
                        &settings_font,
                        (20.0 * slot_scale).max(11.0),
                        400,
                        1.35,
                        0.0,
                        "left",
                        with_alpha(rt.palette.menu_text, 0.9),
                        &[TextShadowSpec::drop([0.0, 0.0, 0.0, 0.7], [1.0, 1.0], 3.0)],
                        false,
                        false,
                        rt.pixel_scale,
                        Some(lang.bcp47()),
                    );
                }
            }
        }

        // 外挂层 1：常驻外框线 save_line.png（alpha=1.0）+ Hover 框 save_hover.png（Save/Load 全 6 格均支持，画廊禁用）
        let frame_rect = [
            card_rect[0] - 14.0 * slot_scale,
            card_rect[1] - 14.0 * slot_scale,
            409.0 * slot_scale,
            244.0 * slot_scale,
        ];
        push_pixel_image(cmds, frame_rect, tex_line.clone(), 1.0);
        if !is_gallery && ht > 0.01 {
            push_styled_image(
                cmds,
                frame_rect,
                [0.0, 0.0, 1.0, 1.0],
                [1.0, 1.0, 1.0, ht],
                tex_hover.clone(),
                Some(false),
                None,
                0.0,
            );
        }

        // 外挂层 2：存档日期（位于卡片上方 left+30, top-30，24px，继承全局主题像素字体 menu_font，单层柔和黑影托底）
        if let Some(s) = slot.filter(|s| s.exists) {
            let date_label = format_pixel_save_date(&s.timestamp);
            if !date_label.is_empty() {
                let (text_alpha, shadow_spec) = save_slot_date_style(ht);
                let date_rect = [
                    card_rect[0] + 30.0 * ui_scale,
                    card_rect[1] - 30.0 * ui_scale,
                    item_w,
                    28.0 * ui_scale,
                ];
                let shadow = [shadow_spec];
                push_pixel_text_styled(
                    cmds,
                    &mut rt.text,
                    &date_label,
                    date_rect,
                    &menu_font,
                    24.0 * ui_scale,
                    100,
                    1.0,
                    0.0,
                    "left",
                    with_alpha(rt.palette.menu_text, text_alpha),
                    &shadow,
                    false,
                    true,
                    rt.pixel_scale,
                    Some("en-US"),
                );
            }
        }

        // 先注册卡片主点击热区（位于锁/删图标下方）
        if interactive && !is_gallery && slot_clickable {
            rt.hit_regions.push(PixelHitRegion {
                id: card_id,
                rect: card_rect,
                clip: Some(panel_rect),
                action: HitAction::SaveSlotClick {
                    slot_id: slot_id.clone(),
                    is_save_mode: is_save,
                },
                cursor: PixelCursorKind::Click,
                tooltip: None,
                hover_sound: true,
                enabled: true,
            });
        }

        // 外挂层 3：锁定 & 删除像素图标按钮（仅编号页有档且处于 hover 组内显示）
        if can_show_aux && in_card_group {
            let lock_tex = if slot_locked {
                tex_locked.clone()
            } else {
                tex_unlock.clone()
            };
            push_styled_image(
                cmds,
                lock_rect,
                [0.0, 0.0, 1.0, 1.0],
                rt.palette.white,
                lock_tex,
                Some(true),
                None,
                0.0,
            );

            if interactive {
                let lock_tip = tooltip(
                    if slot_locked {
                        TooltipKey::Unlock
                    } else {
                        TooltipKey::Lock
                    },
                    lang,
                );
                rt.hit_regions.push(PixelHitRegion {
                    id: lock_id,
                    rect: lock_rect,
                    clip: Some(panel_rect),
                    action: HitAction::SaveSlotToggleLock(slot_id.clone()),
                    cursor: PixelCursorKind::Click,
                    tooltip: Some(lock_tip.to_string()),
                    hover_sound: true,
                    enabled: true,
                });

                // 仅未锁定时显示删除按钮
                if !slot_locked {
                    push_styled_image(
                        cmds,
                        del_rect,
                        [0.0, 0.0, 1.0, 1.0],
                        rt.palette.white,
                        tex_delete.clone(),
                        Some(true),
                        None,
                        0.0,
                    );
                    rt.hit_regions.push(PixelHitRegion {
                        id: del_id,
                        rect: del_rect,
                        clip: Some(panel_rect),
                        action: HitAction::SaveSlotRequestDelete(slot_id),
                        cursor: PixelCursorKind::Click,
                        tooltip: Some(tooltip(TooltipKey::Delete, lang).to_string()),
                        hover_sound: true,
                        enabled: true,
                    });
                }
            }
        }
    }

    // 2. 底部分页条（< A Q 1..9 >；画廊模式仅 < 1..9 >）
    draw_grid_pagination(
        rt,
        state,
        is_gallery,
        body_rect,
        panel_rect,
        ui_scale,
        text_scale,
        interactive,
        cmds,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_grid_pagination(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    is_gallery: bool,
    body_rect: [f32; 4],
    panel_rect: [f32; 4],
    ui_scale: f32,
    text_scale: f32,
    interactive: bool,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let font_size = 46.0 * text_scale;
    let item_h = 52.0 * ui_scale;
    let pager_y = body_rect[1] + body_rect[3] - 60.0 * ui_scale - item_h;
    let menu_font = rt.menu_font_stack();

    let active_key = if is_gallery {
        state.save_page.clamp(1, 9).to_string()
    } else {
        current_save_page_tab(state)
    };

    // 构造条目列表：(id, display_label, gap_after, is_selected, enabled, action)
    let mut entries: Vec<(String, &'static str, f32, bool, bool, HitAction)> = Vec::with_capacity(13);
    let can_prev = if is_gallery {
        state.save_page > 1
    } else {
        active_key != "auto"
    };
    let can_next = active_key != "9";

    entries.push((
        "pager_prev".into(),
        "<",
        40.0 * ui_scale,
        false,
        can_prev,
        HitAction::SavePageStep(-1),
    ));
    if !is_gallery {
        entries.push((
            "pager_auto".into(),
            "A",
            28.0 * ui_scale,
            active_key == "auto",
            true,
            HitAction::SavePageTab("auto".into()),
        ));
        entries.push((
            "pager_quick".into(),
            "Q",
            36.0 * ui_scale,
            active_key == "quick",
            true,
            HitAction::SavePageTab("quick".into()),
        ));
    }
    let digits = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];
    for (idx, d) in digits.iter().enumerate() {
        let gap = if idx == 8 {
            40.0 * ui_scale
        } else {
            40.0 * ui_scale
        };
        entries.push((
            format!("pager_{d}"),
            *d,
            gap,
            active_key == *d,
            true,
            HitAction::SavePageTab((*d).to_string()),
        ));
    }
    entries.push((
        "pager_next".into(),
        ">",
        0.0,
        false,
        can_next,
        HitAction::SavePageStep(1),
    ));

    // 测量每项宽度并自适应压缩间距以防极窄窗口溢出
    let mut widths: Vec<f32> = Vec::with_capacity(entries.len());
    let mut sum_w = 0.0f32;
    let mut sum_gaps = 0.0f32;
    for (_, label, gap, _, _, _) in &entries {
        let m = rt.text.measure_pixel_text_wrapped(
            label,
            200.0,
            &menu_font,
            font_size,
            400,
            1.0,
            0.0,
            rt.pixel_scale,
            Some("en-US"),
        );
        let w = m.max_line_width.max(22.0 * ui_scale);
        widths.push(w);
        sum_w += w;
        sum_gaps += *gap;
    }

    let max_bar_w = (body_rect[2] - 48.0 * ui_scale).max(160.0);
    let gap_scale = if sum_w + sum_gaps > max_bar_w && sum_gaps > 1.0 {
        ((max_bar_w - sum_w) / sum_gaps).clamp(0.18, 1.0)
    } else {
        1.0
    };
    let total_w = sum_w + sum_gaps * gap_scale;
    let mut cursor_x = body_rect[0] + (body_rect[2] - total_w) * 0.5;

    for ((id, label, gap, is_selected, enabled, action), item_w) in
        entries.into_iter().zip(widths.into_iter())
    {
        let ht = if enabled {
            if is_selected { 1.0 } else { rt.hover_t(&id) }
        } else {
            0.0
        };
        let (fg_alpha, sh_alpha) = pagination_item_alphas(enabled, ht);
        let shadows = [
            TextShadowSpec::glow(
                with_alpha(rt.palette.menu_glow_default, sh_alpha),
                6.0,
                0.0,
            ),
            TextShadowSpec::glow(
                with_alpha(rt.palette.menu_glow_default, sh_alpha),
                6.0,
                0.0,
            ),
        ];
        let rect = [cursor_x, pager_y, item_w, item_h];
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            label,
            rect,
            &menu_font,
            font_size,
            400,
            1.0,
            0.0,
            "center",
            with_alpha(rt.palette.menu_text, fg_alpha),
            &shadows,
            true,
            true,
            rt.pixel_scale,
            Some("en-US"),
        );

        if interactive && enabled {
            let pad = 8.0 * ui_scale;
            rt.hit_regions.push(PixelHitRegion {
                id,
                rect: [
                    cursor_x - pad,
                    pager_y - 4.0 * ui_scale,
                    item_w + pad * 2.0,
                    item_h + 8.0 * ui_scale,
                ],
                clip: Some(panel_rect),
                action,
                cursor: PixelCursorKind::Click,
                tooltip: None,
                hover_sound: true,
                enabled: true,
            });
        }
        cursor_x += item_w + gap * gap_scale;
    }
}

// ============================================================================
// 3. 设置面板（全部 5 大区块 + 像素滑块 + 4 语种实时打字机预览）
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn draw_settings_page(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    host: &PixelHostInput,
    body_rect: [f32; 4],
    panel_rect: [f32; 4],
    ui_scale: f32,
    menu_scale: f32,
    text_scale: f32,
    lang: UiLang,
    interactive: bool,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let bottom_pad = 100.0 * ui_scale;
    let vp_rect = [
        body_rect[0],
        body_rect[1],
        body_rect[2],
        (body_rect[3] - bottom_pad).max(100.0),
    ];

    let sb_right = body_rect[2] * 0.05;
    let sb_track = [
        body_rect[0] + body_rect[2] - sb_right - 19.0,
        vp_rect[1] + 12.0 * ui_scale,
        19.0,
        (vp_rect[3] - 24.0 * ui_scale).max(40.0),
    ];

    let content_x = vp_rect[0] + 32.0 * ui_scale;
    let content_w = (vp_rect[2] - 32.0 * ui_scale - sb_right - 36.0 * ui_scale).max(200.0);
    let stacked = content_w < 630.0 * ui_scale;

    let label_indent = 28.0 * ui_scale;
    let label_col_w = 360.0 * ui_scale;
    let col_gap = 22.0 * ui_scale;
    let ctrl_x = if stacked {
        content_x + label_indent
    } else {
        content_x + label_indent + label_col_w + col_gap
    };
    let ctrl_w = if stacked {
        (content_w - label_indent).max(160.0)
    } else {
        (content_w - label_indent - label_col_w - col_gap).max(160.0)
    };

    let ext_set = state.extended.as_ref().map(|e| &e.settings);
    let menu_display_mode = ext_set
        .map(|s| s.menu_display_mode.as_str())
        .unwrap_or(state.settings.menu_display_mode.as_str());
    let transition_speed = ext_set
        .map(|s| s.transition_speed.as_str())
        .unwrap_or("fast");
    let crt_static_level = ext_set.map(|s| s.crt_level).unwrap_or(10);
    let crt_anim_level = ext_set.map(|s| s.crt_animated_level).unwrap_or(10);
    let fps_limit = ext_set.map(|s| s.frame_rate_limit).unwrap_or(0);
    let show_fps = ext_set
        .map(|s| s.show_fps_overlay)
        .unwrap_or(state.settings.show_fps);
    let file_log = ext_set
        .map(|s| s.windows_file_log)
        .unwrap_or(state.settings.file_logging);

    let scroll = rt.menu_space.settings_scroll;
    cmds.push(UiDrawCommand::PushClip(vp_rect));

    let settings_font = rt.settings_body_font_stack(lang);
    let menu_font = rt.menu_font_stack();
    let ctx = SettingsLayoutCtx {
        vp_rect,
        panel_w: panel_rect[2],
        content_x,
        content_w,
        label_indent,
        label_col_w,
        ctrl_x,
        ctrl_w,
        stacked,
        ui_scale,
        menu_scale,
        text_scale,
        lang,
        settings_font,
        menu_font,
        interactive,
    };

    let start_y = vp_rect[1] + 28.0 * ui_scale - scroll;
    let mut y = start_y;

    // ---------- 区块 1：画面设置（5 项） ----------
    y = draw_settings_section_title(rt, &ctx, y, ui_text(UiTextKey::SettingsVideo, lang), cmds);

    y = draw_settings_option_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::MenuDisplayTitle, lang),
        "menu_display_mode",
        menu_display_mode,
        &[
            ("windowed", ui_text(UiTextKey::MenuDisplayWindow, lang)),
            ("fullscreen", ui_text(UiTextKey::MenuDisplayFill, lang)),
        ],
        cmds,
    );

    let fs_cur = if state.settings.fullscreen || host.is_fullscreen {
        "true"
    } else {
        "false"
    };
    y = draw_settings_option_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::FullscreenTitle, lang),
        "fullscreen",
        fs_cur,
        &[
            ("false", ui_text(UiTextKey::FullscreenOff, lang)),
            ("true", ui_text(UiTextKey::FullscreenOn, lang)),
        ],
        cmds,
    );

    if !host.is_fullscreen {
        y = draw_settings_option_row(
            rt,
            &ctx,
            y,
            ui_text(UiTextKey::AspectRatioTitle, lang),
            "aspect_ratio",
            state.settings.aspect_ratio.as_str(),
            &[("5:4", "5:4"), ("16:10", "16:10"), ("16:9", "16:9")],
            cmds,
        );
    }

    let dlg_op = state.settings.dialog_opacity.clamp(0.0, 1.0);
    let dlg_op_label = format!("{}%", (dlg_op * 100.0).round() as i32);
    y = draw_settings_slider_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::DialogOpacityTitle, lang),
        "dialog_opacity",
        dlg_op,
        0.0,
        1.0,
        100,
        &dlg_op_label,
        cmds,
    );

    y = draw_settings_option_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::MouseParallaxTitle, lang),
        "mouse_parallax",
        if state.settings.mouse_parallax {
            "true"
        } else {
            "false"
        },
        &[
            ("true", ui_text(UiTextKey::ToggleOn, lang)),
            ("false", ui_text(UiTextKey::ToggleOff, lang)),
        ],
        cmds,
    );

    // 仅在支持多渲染后端的平台（Windows: DX12/Vulkan/OpenGL, Linux: Vulkan/OpenGL）显示切换项
    if state.settings.supported_backends.len() > 1 {
        let auto_label = format_graphics_backend_auto_label(
            state.settings.graphics_backend == GraphicsBackendChoice::Auto,
            &state.settings.active_backend_name,
            lang,
        );
        let mut backend_opts: Vec<(&'static str, String)> =
            Vec::with_capacity(state.settings.supported_backends.len() + 1);
        backend_opts.push(("auto", auto_label));
        for &choice in &state.settings.supported_backends {
            if choice == GraphicsBackendChoice::Auto {
                continue;
            }
            let slug = choice.slug();
            if !backend_opts.iter().any(|(s, _)| *s == slug) {
                backend_opts.push((slug, format_graphics_backend_name(choice, lang).to_string()));
            }
        }
        let backend_opt_refs: Vec<(&str, &str)> = backend_opts
            .iter()
            .map(|(slug, disp)| (*slug, disp.as_str()))
            .collect();
        y = draw_settings_option_row(
            rt,
            &ctx,
            y,
            ui_text(UiTextKey::GraphicsBackendTitle, lang),
            "graphics_backend",
            state.settings.graphics_backend.slug(),
            &backend_opt_refs,
            cmds,
        );
    }

    y += 28.0 * ui_scale;

    // ---------- 区块 2：界面语言 ----------
    y = draw_settings_section_title(rt, &ctx, y, ui_text(UiTextKey::SettingsLanguage, lang), cmds);
    y = draw_settings_option_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::SettingsLanguage, lang),
        "script_language",
        lang.script_code(),
        &[
            ("en", "English"),
            ("zhs", "简体中文"),
            ("zhc", "繁體中文"),
            ("jp", "日本語"),
        ],
        cmds,
    );

    y += 28.0 * ui_scale;

    // ---------- 区块 3：文字设置（首屏可见文字显示速度 + 实时预览） ----------
    y = draw_settings_section_title(rt, &ctx, y, ui_text(UiTextKey::SettingsText, lang), cmds);

    let cps_slider_val = if state.settings.text_cps <= 0.5 || state.settings.text_cps >= 200.0 {
        200.0
    } else {
        state.settings.text_cps.clamp(10.0, 200.0)
    };
    let cps_label = format_typewriter_speed(state.settings.text_cps, lang);
    y = draw_settings_slider_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::TypewriterSpeedTitle, lang),
        "text_cps",
        cps_slider_val,
        10.0,
        200.0,
        190,
        &cps_label,
        cmds,
    );

    // 实时 4 语种双句打字机预览区（双行固定高度防抖动）
    y = draw_typewriter_preview_row(rt, &ctx, y, cmds);

    y = draw_settings_option_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::PunctuationPauseTitle, lang),
        "punctuation_pause",
        if state.settings.punctuation_pause {
            "true"
        } else {
            "false"
        },
        &[
            ("true", ui_text(UiTextKey::ToggleOn, lang)),
            ("false", ui_text(UiTextKey::ToggleOff, lang)),
        ],
        cmds,
    );

    let ff_mode = if state.settings.fast_forward_mode == "force" || state.settings.skip_unseen {
        "force"
    } else {
        "read"
    };
    y = draw_settings_option_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::FastForwardTitle, lang),
        "fast_forward_mode",
        ff_mode,
        &[
            ("read", ui_text(UiTextKey::FastForwardRead, lang)),
            ("force", ui_text(UiTextKey::FastForwardForce, lang)),
        ],
        cmds,
    );

    let wheel_mode = if state.settings.mouse_wheel_mode == "history" {
        "history"
    } else {
        "rollback"
    };
    y = draw_settings_option_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::MouseRollbackTitle, lang),
        "mouse_wheel_mode",
        wheel_mode,
        &[
            ("rollback", ui_text(UiTextKey::MouseRollbackRewind, lang)),
            ("history", ui_text(UiTextKey::MouseRollbackHistory, lang)),
        ],
        cmds,
    );

    y += 28.0 * ui_scale;

    // ---------- 区块 4：音频设置（背景音乐开关、音乐音量、音效音量） ----------
    y = draw_settings_section_title(rt, &ctx, y, ui_text(UiTextKey::SettingsAudio, lang), cmds);

    y = draw_settings_option_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::MusicEnabledTitle, lang),
        "music_enabled",
        if state.settings.music_enabled {
            "true"
        } else {
            "false"
        },
        &[
            ("true", ui_text(UiTextKey::ToggleOn, lang)),
            ("false", ui_text(UiTextKey::ToggleOff, lang)),
        ],
        cmds,
    );

    let music_vol = state.settings.music_volume.clamp(0.0, 1.0);
    let music_label = format!("{}%", (music_vol * 100.0).round() as i32);
    y = draw_settings_slider_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::MusicVolumeTitle, lang),
        "music_volume",
        music_vol,
        0.0,
        1.0,
        20,
        &music_label,
        cmds,
    );

    let sound_vol = state.settings.sound_volume.clamp(0.0, 1.0);
    let sound_label = format!("{}%", (sound_vol * 100.0).round() as i32);
    y = draw_settings_slider_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::SoundVolumeTitle, lang),
        "sound_volume",
        sound_vol,
        0.0,
        1.0,
        20,
        &sound_label,
        cmds,
    );

    y += 28.0 * ui_scale;

    // ---------- 区块 5：开发者设置 ----------
    y = draw_settings_section_title(rt, &ctx, y, ui_text(UiTextKey::SettingsDeveloper, lang), cmds);

    let speed_fast = format_transition_speed("fast", lang);
    let speed_med = format_transition_speed("medium", lang);
    let speed_slow = format_transition_speed("slow", lang);
    y = draw_settings_option_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::TransitionSpeedTitle, lang),
        "transition_speed",
        transition_speed,
        &[
            ("fast", speed_fast.as_str()),
            ("medium", speed_med.as_str()),
            ("slow", speed_slow.as_str()),
        ],
        cmds,
    );

    y = draw_settings_option_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::FpsOverlayTitle, lang),
        "show_fps_overlay",
        if show_fps { "true" } else { "false" },
        &[
            ("true", ui_text(UiTextKey::ToggleOn, lang)),
            ("false", ui_text(UiTextKey::ToggleOff, lang)),
        ],
        cmds,
    );

    y = draw_settings_option_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::LiveLogTitle, lang),
        "windows_file_log",
        if file_log { "true" } else { "false" },
        &[
            ("true", ui_text(UiTextKey::ToggleOn, lang)),
            ("false", ui_text(UiTextKey::ToggleOff, lang)),
        ],
        cmds,
    );

    let static_crt_label = format!("{}%", crt_static_level.min(10) as i32 * 10);
    y = draw_settings_slider_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::StaticScanlineTitle, lang),
        "crt_level",
        crt_static_level.min(10) as f32,
        0.0,
        10.0,
        10,
        &static_crt_label,
        cmds,
    );

    let anim_crt_label = format!("{}%", crt_anim_level.min(10) as i32 * 10);
    y = draw_settings_slider_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::AnimatedScanlineTitle, lang),
        "crt_animated_level",
        crt_anim_level.min(10) as f32,
        0.0,
        10.0,
        10,
        &anim_crt_label,
        cmds,
    );

    let fps_0 = format_fps_limit(0, lang);
    let fps_60 = format_fps_limit(60, lang);
    let fps_30 = format_fps_limit(30, lang);
    let fps_20 = format_fps_limit(20, lang);
    let fps_10 = format_fps_limit(10, lang);
    let fps_cur = fps_limit.to_string();
    y = draw_settings_option_row(
        rt,
        &ctx,
        y,
        ui_text(UiTextKey::FrameRateLimitTitle, lang),
        "frame_rate_limit",
        fps_cur.as_str(),
        &[
            ("0", fps_0.as_str()),
            ("60", fps_60.as_str()),
            ("30", fps_30.as_str()),
            ("20", fps_20.as_str()),
            ("10", fps_10.as_str()),
        ],
        cmds,
    );

    let total_content_h = (y - start_y) + 48.0 * ui_scale + 28.0 * ui_scale;
    rt.menu_space.settings_max_scroll = (total_content_h - vp_rect[3]).max(0.0);
    rt.menu_space.settings_scroll = rt
        .menu_space
        .settings_scroll
        .clamp(0.0, rt.menu_space.settings_max_scroll);

    cmds.push(UiDrawCommand::PopClip);

    // 绘制右侧自定义像素滚动条（在内容裁剪之外、面板裁剪之内）
    let _ = panel_rect;
    let tex_sb_bg = rt.resolve_tex("gui/scroll_bar_background.png");
    let tex_sb_thumb = rt.resolve_tex("gui/scroll_bar.png");
    let tex_sb_head = rt.resolve_tex("gui/scroll_bar_head.png");
    let mut sb_hits = Vec::new();
    draw_stretch_scrollbar(
        cmds,
        &mut sb_hits,
        "settings",
        sb_track,
        vp_rect[3],
        total_content_h,
        rt.menu_space.settings_scroll,
        false,
        tex_sb_bg,
        tex_sb_thumb,
        tex_sb_head,
    );
    if interactive {
        rt.hit_regions.extend(sb_hits);
    }
}

struct SettingsLayoutCtx {
    vp_rect: [f32; 4],
    panel_w: f32,
    content_x: f32,
    content_w: f32,
    label_indent: f32,
    label_col_w: f32,
    ctrl_x: f32,
    ctrl_w: f32,
    stacked: bool,
    ui_scale: f32,
    menu_scale: f32,
    text_scale: f32,
    lang: UiLang,
    settings_font: String,
    menu_font: String,
    interactive: bool,
}

fn draw_settings_section_title(
    rt: &mut PixelUiRuntime,
    ctx: &SettingsLayoutCtx,
    y: f32,
    title: &str,
    cmds: &mut Vec<UiDrawCommand>,
) -> f32 {
    let s = ctx.ui_scale;
    let ts = ctx.text_scale;
    let h = 44.0 * ts;
    let visible = y + h >= ctx.vp_rect[1] - 40.0 && y <= ctx.vp_rect[1] + ctx.vp_rect[3] + 40.0;
    if visible {
        let title_font = if ctx.lang == UiLang::ZhCn {
            &ctx.settings_font
        } else {
            &ctx.menu_font
        };
        let shadows = [
            TextShadowSpec::glow(rt.palette.title_glow_section, 6.0, 0.0),
            TextShadowSpec::glow(rt.palette.title_glow_section, 6.0, 0.0),
        ];
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            title,
            [ctx.content_x, y, ctx.content_w, h],
            title_font,
            40.0 * ts,
            400,
            1.1,
            1.2,
            "left",
            rt.palette.menu_text,
            &shadows,
            true,
            true,
            rt.pixel_scale,
            Some(ctx.lang.bcp47()),
        );
    }
    y + h + 16.0 * s
}

#[allow(clippy::too_many_arguments)]
fn draw_settings_option_row(
    rt: &mut PixelUiRuntime,
    ctx: &SettingsLayoutCtx,
    y: f32,
    label: &str,
    key: &str,
    current_val: &str,
    options: &[(&str, &str)],
    cmds: &mut Vec<UiDrawCommand>,
) -> f32 {
    let s = ctx.ui_scale;
    let ms = ctx.menu_scale;
    let ts = ctx.text_scale;
    let label_font = 28.8 * ts;
    let opt_font = 32.8 * ts;
    let line_h = 38.0 * ts;
    let spacing = 80.0 * ms;
    let run_spacing = 10.0 * ms;

    let label_x = ctx.content_x + ctx.label_indent;
    let label_w = if ctx.stacked {
        ctx.ctrl_w
    } else {
        ctx.label_col_w
    };

    // 预排选项折行位置
    let mut placed: Vec<(f32, f32, f32, &str, &str)> = Vec::with_capacity(options.len());
    let mut ox = 0.0f32;
    let mut oy = 0.0f32;
    for &(val, disp) in options {
        let m = rt.text.measure_pixel_text_wrapped(
            disp,
            ctx.ctrl_w,
            &ctx.settings_font,
            opt_font,
            400,
            1.1,
            1.2,
            rt.pixel_scale,
            Some(ctx.lang.bcp47()),
        );
        let ow = m.max_line_width.max(36.0 * s);
        if ox > 0.5 && ox + ow > ctx.ctrl_w {
            ox = 0.0;
            oy += line_h + run_spacing;
        }
        placed.push((ox, oy, ow, val, disp));
        ox += ow + spacing;
    }
    let ctrl_total_h = (oy + line_h).max(line_h);
    let ctrl_top = if ctx.stacked { y + 36.0 * s } else { y };
    let row_h = if ctx.stacked {
        36.0 * s + ctrl_total_h
    } else {
        ctrl_total_h.max(line_h)
    };
    let label_box_h = if ctx.stacked { line_h } else { row_h };

    let visible =
        y + row_h >= ctx.vp_rect[1] - 40.0 && y <= ctx.vp_rect[1] + ctx.vp_rect[3] + 40.0;
    if visible {
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            label,
            [label_x, y, label_w, label_box_h],
            &ctx.settings_font,
            label_font,
            400,
            1.1,
            1.2,
            "left",
            with_alpha(rt.palette.menu_text, 0.74),
            &[
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
            ],
            true,
            true,
            rt.pixel_scale,
            Some(ctx.lang.bcp47()),
        );

        for (px, py, ow, val, disp) in placed {
            let id = format!("set_opt_{key}_{val}");
            let selected = current_val.eq_ignore_ascii_case(val);
            let ht = if selected { 1.0 } else { rt.hover_t(&id) };
            let alpha = 0.50 + 0.50 * ht;
            let shadows = [
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
            ];
            let opt_rect = [ctx.ctrl_x + px, ctrl_top + py, ow + 8.0 * s, line_h];
            push_pixel_text_styled(
                cmds,
                &mut rt.text,
                disp,
                opt_rect,
                &ctx.settings_font,
                opt_font,
                400,
                1.1,
                1.2,
                "left",
                with_alpha(rt.palette.menu_text, alpha),
                &shadows,
                true,
                true,
                rt.pixel_scale,
                Some(ctx.lang.bcp47()),
            );

            if ctx.interactive {
                rt.hit_regions.push(PixelHitRegion {
                    id,
                    rect: [
                        opt_rect[0] - 6.0 * s,
                        opt_rect[1],
                        ow + 16.0 * s,
                        line_h,
                    ],
                    clip: Some(ctx.vp_rect),
                    action: HitAction::SettingsOption {
                        key: key.to_string(),
                        value: val.to_string(),
                    },
                    cursor: PixelCursorKind::Click,
                    tooltip: None,
                    hover_sound: true,
                    enabled: true,
                });
            }
        }
    }

    y + row_h + if ctx.stacked { 22.0 * s } else { 18.0 * s }
}

#[allow(clippy::too_many_arguments)]
fn draw_settings_slider_row(
    rt: &mut PixelUiRuntime,
    ctx: &SettingsLayoutCtx,
    y: f32,
    label: &str,
    key: &str,
    value: f32,
    min: f32,
    max: f32,
    steps: u32,
    value_label: &str,
    cmds: &mut Vec<UiDrawCommand>,
) -> f32 {
    let s = ctx.ui_scale;
    let ts = ctx.text_scale;
    let label_font = 28.8 * ts;
    let slider_h = 38.0 * ts;
    let label_x = ctx.content_x + ctx.label_indent;
    let label_w = if ctx.stacked {
        ctx.ctrl_w
    } else {
        ctx.label_col_w
    };
    let ctrl_top = if ctx.stacked { y + 36.0 * s } else { y };
    let row_h = if ctx.stacked {
        36.0 * s + slider_h
    } else {
        slider_h
    };
    let label_box_h = if ctx.stacked { slider_h } else { row_h };

    let visible =
        y + row_h >= ctx.vp_rect[1] - 40.0 && y <= ctx.vp_rect[1] + ctx.vp_rect[3] + 40.0;
    if visible {
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            label,
            [label_x, y, label_w, label_box_h],
            &ctx.settings_font,
            label_font,
            400,
            1.1,
            1.2,
            "left",
            with_alpha(rt.palette.menu_text, 0.74),
            &[
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
            ],
            true,
            true,
            rt.pixel_scale,
            Some(ctx.lang.bcp47()),
        );

        // 1:1 复刻像素进度滑块（sizeMultiplier = 2.0, thumbSizeMultiplier = 1.5）：
        // 两端 6*s 方块 + 三段断轨（4*s 实段 / 4*s 缺口 / 中段 / 4*s 缺口 / 4*s 实段，粗 2*s）
        // + 6*s 填充条 + 12*s×24*s 指针（止于右侧断轨缺口内侧）+ 36*s 垂直居中热区
        let sw = (ctx.panel_w * 0.36)
            .clamp(180.0, 360.0)
            .min((ctx.ctrl_w - 110.0 * s).max(120.0));
        let sx = ctx.ctrl_x;
        let cy = ctrl_top + slider_h * 0.5;
        let norm = ((value - min) / (max - min).max(1e-5)).clamp(0.0, 1.0);

        let cap = 6.0 * s;
        push_solid_rect(cmds, [sx, cy - cap * 0.5, cap, cap], rt.palette.slider_fill);
        push_solid_rect(
            cmds,
            [sx + sw - cap, cy - cap * 0.5, cap, cap],
            rt.palette.slider_fill,
        );

        let track_left = sx + cap;
        let track_right = (sx + sw - cap).max(track_left);
        let seg_len = 4.0 * s;
        let gap_len = 4.0 * s;
        let track_h = 2.0 * s;
        let track_y = cy - track_h * 0.5;

        // 左实段 4*s
        let left_seg_w = seg_len.min(track_right - track_left).max(0.0);
        if left_seg_w > 0.1 {
            push_solid_rect(
                cmds,
                [track_left, track_y, left_seg_w, track_h],
                rt.palette.brand_purple_track,
            );
        }
        // 右实段 4*s
        let right_seg_x = (track_right - seg_len).max(track_left);
        let right_seg_w = (track_right - right_seg_x).max(0.0);
        if right_seg_w > 0.1 {
            push_solid_rect(
                cmds,
                [right_seg_x, track_y, right_seg_w, track_h],
                rt.palette.brand_purple_track,
            );
        }
        // 中段（位于左右 4*s 实段 + 4*s 缺口之间）
        let mid_left = track_left + seg_len + gap_len;
        let right_breakpoint_x = (track_right - seg_len - gap_len).max(track_left);
        let mid_w = (right_breakpoint_x - mid_left).max(0.0);
        if mid_w > 0.1 {
            push_solid_rect(
                cmds,
                [mid_left, track_y, mid_w, track_h],
                rt.palette.brand_purple_track,
            );
        }

        // 指针 12*s × 24*s，行程止于右侧断轨缺口内侧 right_breakpoint_x - thumb_w
        let thumb_w = 12.0 * s;
        let thumb_h = 24.0 * s;
        let max_thumb_left = (right_breakpoint_x - thumb_w).max(track_left);
        let thumb_travel = (max_thumb_left - track_left).max(0.0);
        let thumb_left = track_left + thumb_travel * norm;

        // 填充条高 6*s，宽 (thumb_left - track_left).max(0.0)
        let fill_w = (thumb_left - track_left).max(0.0);
        if fill_w > 0.5 {
            push_solid_rect(
                cmds,
                [track_left, cy - 3.0 * s, fill_w, 6.0 * s],
                rt.palette.slider_fill,
            );
        }

        let thumb_tex = rt.resolve_tex("gui/bar_button.png");
        push_pixel_image(
            cmds,
            [thumb_left, cy - thumb_h * 0.5, thumb_w, thumb_h],
            thumb_tex,
            1.0,
        );

        let val_rect = [
            sx + sw + 14.0 * s,
            ctrl_top,
            (ctx.ctrl_w - sw - 14.0 * s).max(80.0 * s),
            slider_h,
        ];
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            value_label,
            val_rect,
            &ctx.menu_font,
            18.0 * ts,
            400,
            1.0,
            0.0,
            "left",
            with_alpha(rt.palette.menu_text, 0.92),
            &[TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0)],
            true,
            true,
            rt.pixel_scale,
            Some(ctx.lang.bcp47()),
        );

        if ctx.interactive {
            let hit_h = 36.0 * s;
            let hit_y = cy - hit_h * 0.5;
            rt.hit_regions.push(PixelHitRegion {
                id: format!("set_slider_{key}"),
                rect: [sx, hit_y, sw, hit_h],
                clip: Some(ctx.vp_rect),
                action: HitAction::SettingsSlider {
                    key: key.to_string(),
                    track_rect: [
                        track_left + thumb_w * 0.5,
                        hit_y,
                        thumb_travel.max(1.0),
                        hit_h,
                    ],
                    min,
                    max,
                    steps,
                },
                cursor: PixelCursorKind::Click,
                tooltip: None,
                hover_sound: false,
                enabled: true,
            });
        }
    }

    y + row_h + if ctx.stacked { 22.0 * s } else { 18.0 * s }
}

fn draw_typewriter_preview_row(
    rt: &mut PixelUiRuntime,
    ctx: &SettingsLayoutCtx,
    y: f32,
    cmds: &mut Vec<UiDrawCommand>,
) -> f32 {
    let s = ctx.ui_scale;
    let ts = ctx.text_scale;
    let label_font = 28.8 * ts;
    let preview_font = 32.8 * ts;
    let line_h = preview_font * 1.18;
    // 双行固定占位防抖动（最多 2 行裁剪）
    let preview_box_h = line_h * 2.0;

    let label_x = ctx.content_x + ctx.label_indent;
    let label_w = if ctx.stacked {
        ctx.ctrl_w
    } else {
        ctx.label_col_w
    };
    let ctrl_top = if ctx.stacked { y + 36.0 * s } else { y };
    let row_h = if ctx.stacked {
        36.0 * s + preview_box_h
    } else {
        preview_box_h
    };
    let label_box_h = if ctx.stacked { 38.0 * ts } else { row_h };

    let visible =
        y + row_h >= ctx.vp_rect[1] - 40.0 && y <= ctx.vp_rect[1] + ctx.vp_rect[3] + 40.0;
    if visible {
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            ui_text(UiTextKey::TypewriterPreviewTitle, ctx.lang),
            [label_x, y, label_w, label_box_h],
            &ctx.settings_font,
            label_font,
            400,
            1.1,
            1.2,
            "left",
            with_alpha(rt.palette.menu_text, 0.74),
            &[
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
            ],
            true,
            true,
            rt.pixel_scale,
            Some(ctx.lang.bcp47()),
        );

        let lines = typewriter_preview_lines(&rt.config.dialogue_ext, ctx.lang);
        let full_line = lines
            .get(rt.menu_space.typewriter_preview_line % lines.len().max(1))
            .map(String::as_str)
            .unwrap_or("");
        let shown: String = full_line
            .chars()
            .take(rt.menu_space.typewriter_preview_chars)
            .collect();

        cmds.push(UiDrawCommand::PushClip([
            ctx.ctrl_x - 8.0 * s,
            ctrl_top - 4.0 * s,
            ctx.ctrl_w + 16.0 * s,
            preview_box_h + 4.0 * s,
        ]));
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            &shown,
            [ctx.ctrl_x, ctrl_top, ctx.ctrl_w, preview_box_h],
            &ctx.settings_font,
            preview_font,
            400,
            1.18,
            1.2,
            "left",
            rt.palette.menu_text,
            &[
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
            ],
            false,
            false,
            rt.pixel_scale,
            Some(ctx.lang.bcp47()),
        );
        cmds.push(UiDrawCommand::PopClip);
    }

    y + row_h + if ctx.stacked { 22.0 * s } else { 18.0 * s }
}

fn tick_typewriter_preview(rt: &mut PixelUiRuntime, state: &UiState, lang: UiLang) {
    let dt = rt.last_dt.clamp(0.0, 0.1);
    let lines = typewriter_preview_lines(&rt.config.dialogue_ext, lang);
    if lines.is_empty() {
        return;
    }
    let line_count = lines.len();
    let line_idx = rt.menu_space.typewriter_preview_line % line_count;
    let total_chars = lines[line_idx].chars().count();
    let cps = state.settings.text_cps;

    if cps <= 0.5 || cps >= 200.0 {
        rt.menu_space.typewriter_preview_chars = total_chars;
        rt.menu_space.typewriter_preview_hold += dt;
        if rt.menu_space.typewriter_preview_hold >= 1.5 {
            rt.menu_space.typewriter_preview_hold = 0.0;
            rt.menu_space.typewriter_preview_line = (line_idx + 1) % line_count;
            rt.menu_space.typewriter_preview_chars =
                lines[rt.menu_space.typewriter_preview_line].chars().count();
        }
        return;
    }

    if rt.menu_space.typewriter_preview_chars >= total_chars {
        // 播完停顿 650ms 循环重打
        rt.menu_space.typewriter_preview_hold += dt;
        if rt.menu_space.typewriter_preview_hold >= 0.65 {
            rt.menu_space.typewriter_preview_hold = 0.0;
            rt.menu_space.typewriter_preview_accum = 0.0;
            rt.menu_space.typewriter_preview_chars = 0;
            rt.menu_space.typewriter_preview_line = (line_idx + 1) % line_count;
        }
        return;
    }

    if rt.menu_space.typewriter_preview_hold > 0.0 {
        rt.menu_space.typewriter_preview_hold =
            (rt.menu_space.typewriter_preview_hold - dt).max(0.0);
        return;
    }

    rt.menu_space.typewriter_preview_accum += dt * cps.clamp(10.0, 199.0);
    while rt.menu_space.typewriter_preview_accum >= 1.0
        && rt.menu_space.typewriter_preview_chars < total_chars
    {
        rt.menu_space.typewriter_preview_accum -= 1.0;
        let next_ch = lines[line_idx]
            .chars()
            .nth(rt.menu_space.typewriter_preview_chars);
        rt.menu_space.typewriter_preview_chars += 1;
        if state.settings.punctuation_pause
            && next_ch.is_some_and(|c| matches!(c, '，' | '。' | '、' | '！' | '？' | ',' | '.' | '—'))
        {
            rt.menu_space.typewriter_preview_hold = 0.16;
            break;
        }
    }
}

// ============================================================================
// 4. 历史记录（LOG）3 列布局 + 键盘/滚轮导航 + 自定义滚动条
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn draw_log_page(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    body_rect: [f32; 4],
    _panel_rect: [f32; 4],
    _ui_scale: f32,
    menu_scale: f32,
    text_scale: f32,
    lang: UiLang,
    interactive: bool,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let ms = menu_scale;
    let log_font = rt.log_font_stack();
    let vp_x = body_rect[0] + 44.0 * ms;
    let vp_y = body_rect[1] - 40.0 * ms;
    let vp_w = (body_rect[2] - (44.0 + 120.0) * ms).max(200.0);
    let vp_bottom = ((body_rect[1] + body_rect[3]) - 130.0 * ms).max(vp_y + 120.0);
    let vp_h = (vp_bottom - vp_y).max(120.0);
    let vp_rect = [vp_x, vp_y, vp_w, vp_h];

    let sb_track = [
        vp_x + vp_w - 8.0 - 19.0,
        vp_y + 8.0,
        19.0,
        (vp_h - 16.0).max(40.0),
    ];

    if state.history.is_empty() {
        rt.menu_space.log_max_scroll = 0.0;
        rt.menu_space.log_scroll = 0.0;
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            ui_text(UiTextKey::NoLogYet, lang),
            vp_rect,
            &log_font,
            24.0 * text_scale,
            400,
            1.2,
            1.2,
            "center",
            [1.0, 1.0, 1.0, 0.75],
            &[],
            true,
            true,
            rt.pixel_scale,
            Some("en-US"),
        );
        return;
    }

    let font_size = 30.0 * text_scale;
    let speaker_w = (210.0 * ms).min(vp_w * 0.28);
    let jump_w = 66.0 * ms;
    let jump_h = 30.0 * ms;
    let list_right_pad = 22.0 * ms;
    let body_w = (vp_w - speaker_w - jump_w - list_right_pad).max(100.0);
    let entry_gap = 10.0 * ms;
    let entry_vpad = 4.0 * ms;

    // 预测量所有条目的高度
    let mut row_heights: Vec<f32> = Vec::with_capacity(state.history.len());
    let mut total_h = 0.0f32;
    for (idx, entry) in state.history.iter().enumerate() {
        let m = rt.text.measure_pixel_text_wrapped(
            &entry.text,
            body_w,
            &log_font,
            font_size,
            400,
            1.45,
            0.0,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
        let h = m.total_height.max(font_size * 1.45) + entry_vpad * 2.0;
        row_heights.push(h);
        total_h += h;
        if idx + 1 < state.history.len() {
            total_h += entry_gap;
        }
    }

    let max_scroll = (total_h - vp_h).max(0.0);
    rt.menu_space.log_max_scroll = max_scroll;
    rt.menu_space.log_scroll = rt.menu_space.log_scroll.clamp(0.0, max_scroll);

    // 反向滚动：log_scroll = 0 时最底端（最新条）贴齐 vp_rect 底边
    let scroll_from_top = if total_h > vp_h {
        max_scroll - rt.menu_space.log_scroll
    } else {
        0.0
    };

    let tex_jump = rt.resolve_tex("gui/jump.png");
    let jump_natural_aspect = probe_texture_aspect(rt, &tex_jump).unwrap_or(LOG_JUMP_ICON_NATURAL_ASPECT);
    let mouse_in_vp = interactive && point_in_rect(rt.mouse_pos, vp_rect);

    cmds.push(UiDrawCommand::PushClip(vp_rect));

    let mut row_y = vp_y - scroll_from_top;
    for (idx, (entry, &row_h)) in state.history.iter().zip(row_heights.iter()).enumerate() {
        let visible = row_y + row_h >= vp_y - 40.0 && row_y <= vp_y + vp_h + 40.0;
        if visible {
            let row_rect = [vp_x, row_y, vp_w - list_right_pad, row_h];
            let jump_x = vp_x + speaker_w;
            let body_x = jump_x + jump_w;
            let body_col_rect = [body_x, row_y, body_w, row_h];
            let is_selected = rt.menu_space.log_selected_index == Some(idx);
            let jump_id = format!("log_jump_{idx}");
            let jump_hovered = rt.hovered_id.as_deref() == Some(jump_id.as_str());
            let row_hovered = mouse_in_vp && point_in_rect(rt.mouse_pos, body_col_rect);
            let active = is_selected || row_hovered || jump_hovered;

            // 键盘选中行底色
            if is_selected {
                push_solid_rect(cmds, row_rect, with_alpha(rt.palette.menu_text, 0.08));
            }

            // 列 1：说话人（右对齐 "$speaker:"，主角使用 log_protag_text / log_protag_glow，其余使用 menu_text / log_glow_magenta）
            let sp = entry.speaker.trim();
            if !sp.is_empty() {
                let is_protag = if !rt.config.dialogue_ext.protagonist_display_names.is_empty() {
                    rt.config
                        .dialogue_ext
                        .protagonist_display_names
                        .iter()
                        .any(|n| n.trim() == sp)
                } else {
                    state
                        .extended
                        .as_ref()
                        .is_some_and(|e| e.is_protagonist_speaking)
                        && state.dialogue.speaker.trim() == sp
                };
                let (sp_col, sp_glow) = if is_protag {
                    (rt.palette.log_protag_text, rt.palette.log_protag_glow)
                } else {
                    (rt.palette.menu_text, rt.palette.log_glow_magenta)
                };
                let sp_shadows = [
                    TextShadowSpec::glow(sp_glow, 12.0, 0.0),
                    TextShadowSpec::glow(sp_glow, 22.0, 0.0),
                ];
                let sp_label = format!("{sp}:");
                push_pixel_text_styled(
                    cmds,
                    &mut rt.text,
                    &sp_label,
                    [vp_x, row_y + entry_vpad, speaker_w, font_size * 1.45],
                    &log_font,
                    font_size,
                    400,
                    1.45,
                    0.0,
                    "right",
                    sp_col,
                    &sp_shadows,
                    false,
                    true,
                    rt.pixel_scale,
                    Some(lang.bcp47()),
                );
            }

            // 列 2：跳转图标按钮（外层点击槽 66×30 * ms，顶偏移 8*ms，与左右列紧邻；图标按 gui/jump.png 自然宽高比 46:34 做 BoxFit.contain 居中绘制，彻底消除横向拉伸）
            let jump_y = row_y + entry_vpad + 8.0 * ms;
            let jump_slot_rect = [jump_x, jump_y, jump_w, jump_h];
            let jump_draw_rect = contain_rect_centered(jump_slot_rect, jump_natural_aspect);
            if entry.can_jump {
                let jump_alpha =
                    if jump_hovered || rt.pressed_id.as_deref() == Some(jump_id.as_str()) {
                        1.0
                    } else if active {
                        0.5
                    } else {
                        0.0
                    };
                if jump_alpha > 0.01 {
                    push_pixel_image(cmds, jump_draw_rect, tex_jump.clone(), jump_alpha);
                }
                if interactive {
                    rt.hit_regions.push(PixelHitRegion {
                        id: jump_id,
                        rect: jump_slot_rect,
                        clip: Some(vp_rect),
                        action: HitAction::LogJump(entry.index),
                        cursor: PixelCursorKind::Click,
                        tooltip: None,
                        hover_sound: true,
                        enabled: true,
                    });
                }
            }

            // 列 3：对白正文（严格对齐原版：常态 0.50 / Hover 或选中 1.0，无阴影，letter_spacing = 0.0）
            let text_alpha = if active { 1.0 } else { 0.50 };
            push_pixel_text_styled(
                cmds,
                &mut rt.text,
                &entry.text,
                [body_x, row_y + entry_vpad, body_w, row_h - entry_vpad * 2.0],
                &log_font,
                font_size,
                400,
                1.45,
                0.0,
                "left",
                with_alpha(rt.palette.menu_text, text_alpha),
                &[],
                false,
                false,
                rt.pixel_scale,
                Some(lang.bcp47()),
            );
        }
        row_y += row_h + entry_gap;
    }

    cmds.push(UiDrawCommand::PopClip);

    // 自定义像素滚动条（reverse = true）
    let tex_sb_bg = rt.resolve_tex("gui/scroll_bar_background.png");
    let tex_sb_thumb = rt.resolve_tex("gui/scroll_bar.png");
    let tex_sb_head = rt.resolve_tex("gui/scroll_bar_head.png");
    let mut sb_hits = Vec::new();
    draw_stretch_scrollbar(
        cmds,
        &mut sb_hits,
        "log",
        sb_track,
        vp_h,
        total_h,
        rt.menu_space.log_scroll,
        true,
        tex_sb_bg,
        tex_sb_thumb,
        tex_sb_head,
    );
    if interactive {
        rt.hit_regions.extend(sb_hits);
    }
}

// ============================================================================
// 5. 关于页（ABOUT）配置驱动双栏无框排版 + 制作人员连点故障彩蛋
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn draw_about_page(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    body_rect: [f32; 4],
    _panel_rect: [f32; 4],
    ui_scale: f32,
    text_scale: f32,
    lang: UiLang,
    interactive: bool,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let s = text_scale;
    let bottom_pad = 100.0 * ui_scale;
    let vp_rect = [
        body_rect[0],
        body_rect[1],
        body_rect[2],
        (body_rect[3] - bottom_pad).max(100.0),
    ];

    let side_margin = (36.0 * s).min(vp_rect[2] * 0.08);
    let container_w = (vp_rect[2] - side_margin * 2.0).max(200.0).min(1240.0 * s);
    let container_x = vp_rect[0] + (vp_rect[2] - container_w) * 0.5;
    let two_col = container_w >= 760.0 * s;
    let col_gap = 32.0 * s;
    let col_w = if two_col {
        (container_w - col_gap) * 0.5
    } else {
        container_w
    };

    let scroll = rt.menu_space.about_scroll;
    cmds.push(UiDrawCommand::PushClip(vp_rect));

    let top_y = vp_rect[1] - scroll;
    let left_x = container_x;
    let right_x = if two_col {
        container_x + col_w + col_gap
    } else {
        container_x
    };

    let about = rt.config.pixel_ui.about.clone();
    let settings_font = rt.settings_body_font_stack(lang);
    let stage = state
        .extended
        .as_ref()
        .map(|ext| ext.settings.developer_alias_stage)
        .unwrap_or(0);

    // ----- 左栏：STAFF -----
    let mut ly = top_y;
    ly = draw_about_section_header(
        rt,
        left_x,
        ly,
        col_w,
        "STAFF",
        ui_text(UiTextKey::AboutStaffSubtitle, lang),
        vp_rect,
        s,
        lang,
        cmds,
    );

    for entry in &about.staff {
        let role = lookup_i18n_str(&entry.role_i18n, lang).unwrap_or(entry.role.as_str());
        if entry.easter_egg.is_some() {
            ly = draw_about_developer_easter_egg(
                rt,
                left_x,
                ly,
                col_w,
                role,
                entry,
                stage,
                vp_rect,
                s,
                lang,
                interactive,
                cmds,
            );
        } else {
            ly = draw_about_role_entry(
                rt,
                left_x,
                ly,
                col_w,
                role,
                &entry.name,
                vp_rect,
                s,
                lang,
                cmds,
            );
        }
    }

    for group in &about.credit_groups {
        let base_title =
            lookup_i18n_str(&group.title_i18n, lang).unwrap_or(group.title.as_str());
        let heading = match group.subtitle.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            Some(sub) => format!("{base_title} / {sub}"),
            None => base_title.to_string(),
        };
        ly = draw_about_credit_chips(
            rt,
            left_x,
            ly,
            col_w,
            &heading,
            &group.items,
            vp_rect,
            s,
            lang,
            cmds,
        );
    }

    // ----- 右栏：PROJECT / ENGINE -----
    let mut ry = if two_col { top_y } else { ly + 24.0 * s };
    ry = draw_about_section_header(
        rt,
        right_x,
        ry,
        col_w,
        "PROJECT / ENGINE",
        ui_text(UiTextKey::AboutProjectSubtitle, lang),
        vp_rect,
        s,
        lang,
        cmds,
    );

    let pad_x = 32.0 * s;
    let inner_w = (col_w - pad_x * 2.0).max(120.0);
    let muted_about_col = with_alpha(rt.palette.menu_text, 0.74);
    let muted_about_shadows = [
        TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
        TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
    ];
    let body_about_shadows = [
        TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
        TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
    ];

    let project_title = about
        .project_title
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| crate::pixel_ui::l10n::window_title(&rt.config.pixel_ui, lang));
    let project_subtitle = about
        .project_subtitle
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);

    if ry + 96.0 * s >= vp_rect[1] - 40.0 && ry <= vp_rect[1] + vp_rect[3] + 40.0 {
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            &project_title,
            [right_x + pad_x, ry, inner_w, 40.0 * s],
            &settings_font,
            32.8 * s,
            400,
            1.1,
            1.2,
            "left",
            rt.palette.menu_text,
            &body_about_shadows,
            false,
            true,
            rt.pixel_scale,
            Some("en-US"),
        );
        if let Some(sub) = &project_subtitle {
            push_pixel_text_styled(
                cmds,
                &mut rt.text,
                sub,
                [right_x + pad_x, ry + 42.0 * s, inner_w, 30.0 * s],
                &settings_font,
                24.0 * s,
                400,
                1.1,
                1.2,
                "left",
                muted_about_col,
                &muted_about_shadows,
                false,
                true,
                rt.pixel_scale,
                Some(lang.bcp47()),
            );
        }
    }
    ry += if project_subtitle.is_some() {
        98.0 * s
    } else {
        64.0 * s
    };

    ry = draw_about_info_entry(
        rt,
        right_x,
        ry,
        col_w,
        ui_text(UiTextKey::AboutProjectName, lang),
        &project_title,
        vp_rect,
        s,
        lang,
        cmds,
    );

    let engine_ver = about
        .engine_label
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("SakiEngine2")
        .to_string();
    ry = draw_about_info_entry(
        rt,
        right_x,
        ry,
        col_w,
        ui_text(UiTextKey::AboutGameEngine, lang),
        &engine_ver,
        vp_rect,
        s,
        lang,
        cmds,
    );

    // 版权行（18px，上方间距 28*s）
    let copyright_text = about
        .copyright
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| {
            rt.config
                .copyright
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
        })
        .map(str::to_string);
    if let Some(copy) = copyright_text {
        ry += 28.0 * s;
        if ry + 28.0 * s >= vp_rect[1] - 40.0 && ry <= vp_rect[1] + vp_rect[3] + 40.0 {
            push_pixel_text_styled(
                cmds,
                &mut rt.text,
                &copy,
                [right_x + pad_x, ry, inner_w, 28.0 * s],
                &settings_font,
                18.0 * s,
                400,
                1.1,
                1.2,
                "left",
                muted_about_col,
                &muted_about_shadows,
                false,
                true,
                rt.pixel_scale,
                Some("en-US"),
            );
        }
        ry += 38.0 * s;
    }

    // ----- 居中页脚（自然位于折叠线下，滚动可见） -----
    let footer_text = about
        .footer
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| ui_text(UiTextKey::AboutFooter, lang))
        .to_string();
    let footer_y = ly.max(ry) + 52.0 * s;
    let footer_h = 34.0 * s;
    if footer_y + footer_h >= vp_rect[1] - 40.0 && footer_y <= vp_rect[1] + vp_rect[3] + 40.0 {
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            &footer_text,
            [container_x, footer_y, container_w, footer_h],
            &settings_font,
            22.0 * s,
            400,
            1.1,
            1.2,
            "center",
            rt.palette.menu_text,
            &body_about_shadows,
            true,
            true,
            rt.pixel_scale,
            Some("en-US"),
        );
    }

    let total_content_h = (footer_y + footer_h - top_y) + 48.0 * ui_scale;
    rt.menu_space.about_max_scroll = (total_content_h - vp_rect[3]).max(0.0);
    rt.menu_space.about_scroll = rt
        .menu_space
        .about_scroll
        .clamp(0.0, rt.menu_space.about_max_scroll);

    cmds.push(UiDrawCommand::PopClip);
}

#[allow(clippy::too_many_arguments)]
fn draw_about_section_header(
    rt: &mut PixelUiRuntime,
    x: f32,
    y: f32,
    col_w: f32,
    title: &str,
    subtitle: &str,
    vp_rect: [f32; 4],
    s: f32,
    lang: UiLang,
    cmds: &mut Vec<UiDrawCommand>,
) -> f32 {
    let pad_x = 32.0 * s;
    let inner_w = (col_w - pad_x * 2.0).max(120.0);
    let top_pad = 20.0 * s;
    let title_h = 44.0 * s;
    let sub_h = 28.0 * s;
    let block_h = top_pad + title_h + 8.0 * s + sub_h + 18.0 * s + 26.0 * s;
    let muted_about_col = with_alpha(rt.palette.menu_text, 0.74);
    let menu_font = rt.menu_font_stack();
    let settings_font = rt.settings_body_font_stack(lang);

    if y + block_h >= vp_rect[1] - 40.0 && y <= vp_rect[1] + vp_rect[3] + 40.0 {
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            title,
            [x + pad_x, y + top_pad, inner_w, title_h],
            &menu_font,
            40.0 * s,
            400,
            1.05,
            1.2,
            "left",
            rt.palette.menu_text,
            &[
                TextShadowSpec::glow(rt.palette.title_glow_section, 6.0, 0.0),
                TextShadowSpec::glow(rt.palette.title_glow_section, 6.0, 0.0),
            ],
            false,
            true,
            rt.pixel_scale,
            Some("en-US"),
        );
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            subtitle,
            [x + pad_x, y + top_pad + title_h + 8.0 * s, inner_w, sub_h],
            &settings_font,
            22.0 * s,
            400,
            1.1,
            1.2,
            "left",
            muted_about_col,
            &[
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
            ],
            false,
            true,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
    }

    y + block_h
}

#[allow(clippy::too_many_arguments)]
fn draw_about_role_entry(
    rt: &mut PixelUiRuntime,
    x: f32,
    y: f32,
    col_w: f32,
    role: &str,
    name: &str,
    vp_rect: [f32; 4],
    s: f32,
    lang: UiLang,
    cmds: &mut Vec<UiDrawCommand>,
) -> f32 {
    draw_about_labeled_entry(rt, x, y, col_w, role, name, 6.0 * s, 24.0 * s, vp_rect, s, lang, cmds)
}

#[allow(clippy::too_many_arguments)]
fn draw_about_info_entry(
    rt: &mut PixelUiRuntime,
    x: f32,
    y: f32,
    col_w: f32,
    label: &str,
    value: &str,
    vp_rect: [f32; 4],
    s: f32,
    lang: UiLang,
    cmds: &mut Vec<UiDrawCommand>,
) -> f32 {
    draw_about_labeled_entry(rt, x, y, col_w, label, value, 4.0 * s, 20.0 * s, vp_rect, s, lang, cmds)
}

#[allow(clippy::too_many_arguments)]
fn draw_about_labeled_entry(
    rt: &mut PixelUiRuntime,
    x: f32,
    y: f32,
    col_w: f32,
    role: &str,
    name: &str,
    label_gap: f32,
    bottom_gap: f32,
    vp_rect: [f32; 4],
    s: f32,
    lang: UiLang,
    cmds: &mut Vec<UiDrawCommand>,
) -> f32 {
    let pad_x = 32.0 * s;
    let inner_w = (col_w - pad_x * 2.0).max(120.0);
    let role_h = 34.0 * s;
    let name_h = 40.0 * s;
    let block_h = role_h + label_gap + name_h + bottom_gap;
    let muted_about_col = with_alpha(rt.palette.menu_text, 0.74);
    let settings_font = rt.settings_body_font_stack(lang);

    if y + block_h >= vp_rect[1] - 40.0 && y <= vp_rect[1] + vp_rect[3] + 40.0 {
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            role,
            [x + pad_x, y, inner_w, role_h],
            &settings_font,
            28.8 * s,
            400,
            1.1,
            1.2,
            "left",
            muted_about_col,
            &[
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
            ],
            false,
            true,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            name,
            [x + pad_x, y + role_h + label_gap, inner_w, name_h],
            &settings_font,
            32.8 * s,
            400,
            1.1,
            1.2,
            "left",
            rt.palette.menu_text,
            &[
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
            ],
            false,
            true,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
    }

    y + block_h
}

#[allow(clippy::too_many_arguments)]
fn draw_about_developer_easter_egg(
    rt: &mut PixelUiRuntime,
    x: f32,
    y: f32,
    col_w: f32,
    role: &str,
    entry: &AboutStaffEntry,
    stage: u8,
    vp_rect: [f32; 4],
    s: f32,
    lang: UiLang,
    interactive: bool,
    cmds: &mut Vec<UiDrawCommand>,
) -> f32 {
    let pad_x = 32.0 * s;
    let inner_w = (col_w - pad_x * 2.0).max(120.0);
    let role_h = 34.0 * s;
    let name_h = 40.0 * s;
    let block_h = role_h + 6.0 * s + name_h + 24.0 * s;
    let muted_about_col = with_alpha(rt.palette.menu_text, 0.74);
    let settings_font = rt.settings_body_font_stack(lang);

    if y + block_h >= vp_rect[1] - 40.0 && y <= vp_rect[1] + vp_rect[3] + 40.0 {
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            role,
            [x + pad_x, y, inner_w, role_h],
            &settings_font,
            28.8 * s,
            400,
            1.1,
            1.2,
            "left",
            muted_about_col,
            &[
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
            ],
            false,
            true,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );

        let target_name = resolve_staff_alias(entry, stage);
        let glitching = rt.menu_space.about_glitch_timer > 0.0;
        let display_name = if glitching {
            glitch_scramble_text(target_name, rt.menu_space.about_glitch_frame)
        } else {
            target_name.to_string()
        };

        let shadows = [
            TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
            TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
        ];

        let name_rect = [x + pad_x, y + role_h + 6.0 * s, inner_w, name_h];
        let metrics = push_pixel_text_styled(
            cmds,
            &mut rt.text,
            &display_name,
            name_rect,
            &settings_font,
            32.8 * s,
            400,
            1.1,
            1.2,
            "left",
            rt.palette.menu_text,
            &shadows,
            false,
            true,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );

        if interactive {
            let hit_w = (metrics.max_line_width.max(120.0 * s) + 16.0 * s).min(inner_w);
            rt.hit_regions.push(PixelHitRegion {
                id: "about_dev_easter_egg".into(),
                rect: [x + pad_x - 4.0 * s, y + role_h + 6.0 * s, hit_w, name_h],
                clip: Some(vp_rect),
                action: HitAction::AboutDeveloperEasterEgg,
                cursor: PixelCursorKind::Click,
                tooltip: None,
                hover_sound: false,
                enabled: true,
            });
        }
    }

    y + block_h
}

#[allow(clippy::too_many_arguments)]
fn draw_about_credit_chips(
    rt: &mut PixelUiRuntime,
    x: f32,
    y: f32,
    col_w: f32,
    heading: &str,
    items: &[String],
    vp_rect: [f32; 4],
    s: f32,
    lang: UiLang,
    cmds: &mut Vec<UiDrawCommand>,
) -> f32 {
    let pad_x = 32.0 * s;
    let inner_w = (col_w - pad_x * 2.0).max(120.0);
    let heading_h = 34.0 * s;
    let chip_font = 24.0 * s;
    let chip_h = 30.0 * s;
    let chip_gap_x = 14.0 * s;
    let chip_gap_y = 4.0 * s;
    let muted_about_col = with_alpha(rt.palette.menu_text, 0.74);
    let settings_font = rt.settings_body_font_stack(lang);

    // 预排自动折行
    let mut placed: Vec<(f32, f32, f32, String)> = Vec::with_capacity(items.len());
    let mut cx = 0.0f32;
    let mut cy = 0.0f32;
    for raw in items {
        let text = format!("· {raw}");
        let m = rt.text.measure_pixel_text_wrapped(
            &text,
            inner_w,
            &settings_font,
            chip_font,
            400,
            1.1,
            1.2,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
        let w = m.max_line_width.max(40.0 * s);
        if cx > 0.5 && cx + w > inner_w {
            cx = 0.0;
            cy += chip_h + chip_gap_y;
        }
        placed.push((cx, cy, w, text));
        cx += w + chip_gap_x;
    }

    let chips_total_h = if placed.is_empty() { 0.0 } else { cy + chip_h };
    let block_h = heading_h + 6.0 * s + chips_total_h + 24.0 * s;

    if y + block_h >= vp_rect[1] - 40.0 && y <= vp_rect[1] + vp_rect[3] + 40.0 {
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            heading,
            [x + pad_x, y, inner_w, heading_h],
            &settings_font,
            28.8 * s,
            400,
            1.1,
            1.2,
            "left",
            muted_about_col,
            &[
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
                TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
            ],
            false,
            true,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );

        let chips_top = y + heading_h + 6.0 * s;
        for (px, py, w, text) in placed {
            push_pixel_text_styled(
                cmds,
                &mut rt.text,
                &text,
                [x + pad_x + px, chips_top + py, w + 6.0 * s, chip_h],
                &settings_font,
                chip_font,
                400,
                1.1,
                1.2,
                "left",
                rt.palette.menu_text,
                &[
                    TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
                    TextShadowSpec::glow(rt.palette.menu_glow_default, 6.0, 0.0),
                ],
                false,
                true,
                rt.pixel_scale,
                Some(lang.bcp47()),
            );
        }
    }

    y + block_h
}

fn handle_about_developer_click(rt: &mut PixelUiRuntime) {
    let (window_secs, required_clicks) = rt
        .config
        .pixel_ui
        .about
        .staff
        .iter()
        .find_map(|entry| entry.easter_egg.as_ref())
        .map(|egg| {
            let win = (egg.window_ms.max(100) as f32) / 1000.0;
            let clicks = (egg.clicks.max(1)) as usize;
            (win, clicks)
        })
        .unwrap_or((ABOUT_EASTER_EGG_WINDOW_SECS, ABOUT_EASTER_EGG_CLICKS));

    let now = rt.clock;
    rt.menu_space.about_click_times.push(now);
    rt.menu_space
        .about_click_times
        .retain(|&t| now - t <= window_secs && now >= t);

    if rt.menu_space.about_click_times.len() >= required_clicks {
        rt.menu_space.about_click_times.clear();
        rt.menu_space.about_glitch_timer = ABOUT_GLITCH_TOTAL_SECS;
        rt.menu_space.about_glitch_frame = 0;
        rt.push_vm_cmd(UiCommand::SetExtendedSetting {
            key: "developer_alias_stage".into(),
            value: "next".into(),
        });
    }
}

/// 生成 16 帧故障乱码字符串（前 12 帧强烈乱码，后 4 帧逐字收敛至目标别名）。
fn glitch_scramble_text(target: &str, frame: usize) -> String {
    const GLYPHS: &[char] = &[
        '#', '@', '%', '$', '!', '?', '*', '&', '0', '1', '/', '\\', '_', '=', '▓', '▒', '░',
    ];
    let chars: Vec<char> = target.chars().collect();
    let len = chars.len().max(4);
    let mut out = String::with_capacity(len * 3);
    for i in 0..len {
        let reveal_frame = 10 + (i * 5) / len.max(1);
        if frame >= reveal_frame {
            if let Some(&ch) = chars.get(i) {
                out.push(ch);
            }
        } else {
            let seed = (frame.wrapping_mul(31) ^ i.wrapping_mul(17) ^ 0x5A) % GLYPHS.len();
            out.push(GLYPHS[seed]);
        }
    }
    out
}

// ============================================================================
// 辅助函数：设置分派、滑块/滚动条换算、窗口边界钳制、日期/文案格式化
// ============================================================================

fn apply_settings_option(rt: &mut PixelUiRuntime, key: &str, value: &str) {
    match key {
        "menu_display_mode" => {
            rt.push_vm_cmd(UiCommand::SetMenuDisplayMode(value.to_string()));
            rt.push_vm_cmd(UiCommand::SetExtendedSetting {
                key: "menu_display_mode".into(),
                value: value.to_string(),
            });
        }
        "fullscreen" => {
            let fs = value == "true";
            rt.push_vm_cmd(UiCommand::SetFullscreen(fs));
        }
        "aspect_ratio" => {
            rt.push_vm_cmd(UiCommand::SetAspectRatio(value.to_string()));
        }
        "window_resize_mode" => {
            let keep_aspect = value != "free";
            rt.push_vm_cmd(UiCommand::SetExtendedSetting {
                key: "window_resize_mode".into(),
                value: if keep_aspect {
                    "keep_aspect".into()
                } else {
                    "free".into()
                },
            });
            rt.push_host_action(PixelHostAction::SetKeepAspect(keep_aspect));
        }
        "mouse_parallax" => {
            rt.push_vm_cmd(UiCommand::SetMouseParallax(value == "true"));
        }
        "script_language" => {
            rt.push_vm_cmd(UiCommand::SetScriptLanguage(value.to_string()));
        }
        "punctuation_pause" => {
            rt.push_vm_cmd(UiCommand::SetPunctuationPause(value == "true"));
        }
        "fast_forward_mode" => {
            rt.push_vm_cmd(UiCommand::SetFastForwardMode(value.to_string()));
        }
        "mouse_wheel_mode" => {
            rt.push_vm_cmd(UiCommand::SetMouseWheelMode(value.to_string()));
        }
        "music_enabled" => {
            rt.push_vm_cmd(UiCommand::SetMusicEnabled(value == "true"));
        }
        "transition_speed" => {
            rt.push_vm_cmd(UiCommand::SetExtendedSetting {
                key: "transition_speed".into(),
                value: value.to_string(),
            });
        }
        "show_fps_overlay" => {
            let on = value == "true";
            rt.push_vm_cmd(UiCommand::SetShowFps(on));
            rt.push_vm_cmd(UiCommand::SetExtendedSetting {
                key: "show_fps_overlay".into(),
                value: if on { "true".into() } else { "false".into() },
            });
        }
        "windows_file_log" => {
            let on = value == "true";
            rt.push_vm_cmd(UiCommand::SetFileLogging(on));
            rt.push_vm_cmd(UiCommand::SetExtendedSetting {
                key: "windows_file_log".into(),
                value: if on { "true".into() } else { "false".into() },
            });
            rt.push_host_action(PixelHostAction::SetWindowsFileLog(on));
        }
        "frame_rate_limit" => {
            rt.push_vm_cmd(UiCommand::SetExtendedSetting {
                key: "frame_rate_limit".into(),
                value: value.to_string(),
            });
        }
        _ => {}
    }
}

fn compute_slider_value(drag: &PixelSliderDrag, mouse_x: f32) -> f32 {
    let frac = ((mouse_x - drag.track_rect[0]) / drag.track_rect[2].max(1.0)).clamp(0.0, 1.0);
    let stepped = if drag.steps > 0 {
        (frac * drag.steps as f32).round() / drag.steps as f32
    } else {
        frac
    };
    drag.min + (drag.max - drag.min) * stepped
}

pub(crate) fn quantize_slider_value(key: &str, value: f32, steps: u32) -> f32 {
    match key {
        "crt_level" | "crt_animated_level" => value.round().clamp(0.0, 10.0),
        "music_volume" | "sound_volume" | "master_volume" => {
            let divs = if steps == 20 { 20.0 } else { 100.0 };
            (value.clamp(0.0, 1.0) * divs).round() / divs
        }
        "text_cps" => ((value / 5.0).round() * 5.0).clamp(10.0, 200.0),
        "dialog_opacity" => (value.clamp(0.0, 1.0) * 100.0).round() / 100.0,
        "auto_forward_time" => value.round().clamp(1.0, 30.0),
        _ => value,
    }
}

/// 计算分页条 `< A Q 1..9 >` 条目的 `(前景色透明度, 阴影透明度)`。
/// 禁用态对齐原版 `(0.35, 0.35)`；常态 `(0.50, 1.0)`；选中/悬停 `(1.0, 1.0)`。
pub(crate) fn pagination_item_alphas(enabled: bool, ht: f32) -> (f32, f32) {
    if !enabled {
        (0.35, 0.35)
    } else {
        ((0.50 + 0.50 * ht).clamp(0.0, 1.0), 1.0)
    }
}

/// 计算存档卡片顶部日期时间戳的前景透明度与单层柔和黑影参数（常态 0.50、悬停 1.0）。
pub(crate) fn save_slot_date_style(ht: f32) -> (f32, TextShadowSpec) {
    let text_alpha = (0.5 + 0.5 * ht).clamp(0.0, 1.0);
    let shadow_alpha = ((0xAA as f32 / 255.0) * text_alpha).clamp(0.0, 1.0);
    (
        text_alpha,
        TextShadowSpec::glow([0.0, 0.0, 0.0, shadow_alpha], 4.0, 0.0),
    )
}

fn apply_settings_slider(rt: &mut PixelUiRuntime, key: &str, value: f32) {
    match key {
        "dialog_opacity" => {
            rt.push_vm_cmd(UiCommand::SetDialogOpacity(value.clamp(0.0, 1.0)));
        }
        "text_cps" => {
            let v = value.round().clamp(10.0, 200.0);
            rt.push_vm_cmd(UiCommand::SetTextCps(v));
        }
        "auto_forward_time" => {
            rt.push_vm_cmd(UiCommand::SetAutoForwardTime(value.round().clamp(1.0, 30.0)));
        }
        "master_volume" => {
            rt.push_vm_cmd(UiCommand::SetVolume {
                channel: "master".into(),
                value: value.clamp(0.0, 1.0),
            });
        }
        "music_volume" => {
            rt.push_vm_cmd(UiCommand::SetVolume {
                channel: "music".into(),
                value: value.clamp(0.0, 1.0),
            });
        }
        "sound_volume" => {
            rt.push_vm_cmd(UiCommand::SetVolume {
                channel: "sound".into(),
                value: value.clamp(0.0, 1.0),
            });
        }
        "crt_level" => {
            let lv = value.round().clamp(0.0, 10.0) as u8;
            rt.push_vm_cmd(UiCommand::SetExtendedSetting {
                key: "crt_level".into(),
                value: lv.to_string(),
            });
        }
        "crt_animated_level" => {
            let lv = value.round().clamp(0.0, 10.0) as u8;
            rt.push_vm_cmd(UiCommand::SetExtendedSetting {
                key: "crt_animated_level".into(),
                value: lv.to_string(),
            });
        }
        _ => {}
    }
}

fn apply_scrollbar_delta(rt: &mut PixelUiRuntime, id: &str, delta: f32, max_scroll: f32) {
    match id {
        "settings" => {
            rt.menu_space.settings_scroll =
                (rt.menu_space.settings_scroll + delta).clamp(0.0, max_scroll);
        }
        "log" => {
            rt.menu_space.log_scroll = (rt.menu_space.log_scroll + delta).clamp(0.0, max_scroll);
        }
        "about" => {
            rt.menu_space.about_scroll =
                (rt.menu_space.about_scroll + delta).clamp(0.0, max_scroll);
        }
        _ => {}
    }
}

fn apply_scrollbar_pointer(rt: &mut PixelUiRuntime, drag: &PixelScrollbarDrag, mouse_y: f32) {
    if drag.track_rect[3] <= drag.thumb_h + 1e-3 {
        return;
    }
    let travel = (drag.track_rect[3] - drag.thumb_h).max(1.0);
    let raw = ((mouse_y - (drag.track_rect[1] + drag.thumb_h * 0.5)) / travel).clamp(0.0, 1.0);
    let frac = if drag.reverse { 1.0 - raw } else { raw };
    let next = (frac * drag.max_scroll).clamp(0.0, drag.max_scroll);
    match drag.id.as_str() {
        "settings" => rt.menu_space.settings_scroll = next,
        "log" => rt.menu_space.log_scroll = next,
        "about" => rt.menu_space.about_scroll = next,
        _ => {}
    }
}

fn sync_log_scroll_to_selected(rt: &mut PixelUiRuntime, selected: usize, total: usize) {
    if total <= 1 || rt.menu_space.log_max_scroll <= 1.0 {
        return;
    }
    // 反向滚动：index 0 在最顶（log_scroll = max），index total-1 在最底（log_scroll = 0）
    let frac_from_bottom = 1.0 - (selected as f32 / (total - 1) as f32);
    let target = (frac_from_bottom * rt.menu_space.log_max_scroll)
        .clamp(0.0, rt.menu_space.log_max_scroll);
    rt.menu_space.log_scroll = target;
}

/// 按 `BoxFit.contain` 在容器矩形内居中适配目标宽高比，彻底避免非等比拉伸。
fn contain_rect_centered(container: [f32; 4], natural_aspect: f32) -> [f32; 4] {
    let [x, y, w, h] = container;
    if w <= 0.0 || h <= 0.0 || !natural_aspect.is_finite() || natural_aspect <= 0.0 {
        return container;
    }
    let box_aspect = w / h;
    let (draw_w, draw_h) = if natural_aspect >= box_aspect {
        (w, w / natural_aspect)
    } else {
        (h * natural_aspect, h)
    };
    [
        x + (w - draw_w) * 0.5,
        y + (h - draw_h) * 0.5,
        draw_w,
        draw_h,
    ]
}

pub(crate) fn clamp_window_rect_in(r: [f32; 4], top_inset: f32, lw: f32, lh: f32) -> [f32; 4] {
    let avail_h = (lh - top_inset).max(MENU_WINDOW_MIN_H);
    let w = r[2].clamp(MENU_WINDOW_MIN_W, lw.max(MENU_WINDOW_MIN_W));
    let h = r[3].clamp(MENU_WINDOW_MIN_H, avail_h);
    let x = r[0].clamp(0.0, (lw - w).max(0.0));
    let y = r[1].clamp(top_inset, (lh - h).max(top_inset));
    [x, y, w, h]
}

#[allow(dead_code)]
pub(crate) fn clamp_window_rect(r: [f32; 4], top_inset: f32) -> [f32; 4] {
    clamp_window_rect_in(r, top_inset, PIXEL_LOGICAL_W, PIXEL_LOGICAL_H)
}

pub(crate) fn apply_window_resize_in(
    edge: ResizeEdge,
    start_pos: [f32; 2],
    start_rect: [f32; 4],
    cur_pos: [f32; 2],
    top_inset: f32,
    lw: f32,
    lh: f32,
) -> [f32; 4] {
    let dx = cur_pos[0] - start_pos[0];
    let dy = cur_pos[1] - start_pos[1];
    let right = start_rect[0] + start_rect[2];
    let bottom = start_rect[1] + start_rect[3];

    let mut x = start_rect[0];
    let mut y = start_rect[1];
    let mut w = start_rect[2];
    let mut h = start_rect[3];

    match edge {
        ResizeEdge::West | ResizeEdge::NorthWest | ResizeEdge::SouthWest => {
            let max_w = right.max(MENU_WINDOW_MIN_W);
            w = (start_rect[2] - dx).clamp(MENU_WINDOW_MIN_W, max_w);
            x = right - w;
        }
        ResizeEdge::East | ResizeEdge::NorthEast | ResizeEdge::SouthEast => {
            let max_w = (lw - start_rect[0]).max(MENU_WINDOW_MIN_W);
            w = (start_rect[2] + dx).clamp(MENU_WINDOW_MIN_W, max_w);
        }
        _ => {}
    }

    match edge {
        ResizeEdge::North | ResizeEdge::NorthWest | ResizeEdge::NorthEast => {
            let max_h = (bottom - top_inset).max(MENU_WINDOW_MIN_H);
            h = (start_rect[3] - dy).clamp(MENU_WINDOW_MIN_H, max_h);
            y = bottom - h;
        }
        ResizeEdge::South | ResizeEdge::SouthWest | ResizeEdge::SouthEast => {
            let max_h = (lh - start_rect[1]).max(MENU_WINDOW_MIN_H);
            h = (start_rect[3] + dy).clamp(MENU_WINDOW_MIN_H, max_h);
        }
        _ => {}
    }

    clamp_window_rect_in([x, y, w, h], top_inset, lw, lh)
}

#[allow(dead_code)]
pub(crate) fn apply_window_resize(
    edge: ResizeEdge,
    start_pos: [f32; 2],
    start_rect: [f32; 4],
    cur_pos: [f32; 2],
    top_inset: f32,
) -> [f32; 4] {
    apply_window_resize_in(
        edge,
        start_pos,
        start_rect,
        cur_pos,
        top_inset,
        PIXEL_LOGICAL_W,
        PIXEL_LOGICAL_H,
    )
}

fn current_save_page_tab(state: &UiState) -> String {
    state
        .extended
        .as_ref()
        .map(|ext| ext.save_page_tab.clone())
        .unwrap_or_else(|| state.save_page.clamp(1, 9).to_string())
}

fn resolve_page_title(tab: MenuSpaceTab, state: &UiState) -> &'static str {
    let page_tab = current_save_page_tab(state);
    match tab {
        MenuSpaceTab::Save => match page_tab.as_str() {
            "auto" => "AUTO SAVE",
            "quick" => "QUICK SAVE",
            _ => "SAVE",
        },
        MenuSpaceTab::Load => match page_tab.as_str() {
            "auto" => "AUTO LOAD",
            "quick" => "QUICK LOAD",
            _ => "LOAD",
        },
        MenuSpaceTab::Gallery => "GALLERY",
        MenuSpaceTab::Settings => "SETTINGS",
        MenuSpaceTab::About => "ABOUT",
        MenuSpaceTab::Log => "LOG",
    }
}

fn resolve_save_thumbnail_key(slot: &SaveSlotInfo) -> Option<TextureKey> {
    let raw = slot.thumbnail_path.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("save_thumb://") {
        Some(TextureKey::Named(raw.to_string()))
    } else {
        Some(TextureKey::FilePath(raw.to_string()))
    }
}

fn current_utc_year() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // Howard Hinnant civil-from-days algorithm
    let z = secs.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    y + if m <= 2 { 1 } else { 0 }
}

/// 输出 `YYYY/MM/DD` 存档日期（兼容 `YYYY-MM-DD HH:MM`、`YYYY/MM/DD` 及旧格式 `MM-DD HH:MM`）。
pub(crate) fn format_pixel_save_date(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let first = trimmed.split_whitespace().next().unwrap_or(trimmed);
    let normalized = first.replace('-', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    if parts.len() == 3
        && parts[0].len() == 4
        && parts[0].chars().all(|c| c.is_ascii_digit())
    {
        if let (Ok(m), Ok(d)) = (parts[1].parse::<u32>(), parts[2].parse::<u32>()) {
            return format!("{}/{m:02}/{d:02}", parts[0]);
        }
        return normalized;
    }
    if parts.len() == 2 {
        if let (Ok(m), Ok(d)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
            let year = current_utc_year();
            return format!("{year:04}/{m:02}/{d:02}");
        }
    }
    normalized
}

/// 存档覆盖二次确认的 4 语种提示文案。
pub(crate) fn format_overwrite_save_confirm(slot_id: &str, lang: UiLang) -> String {
    match lang {
        UiLang::ZhCn => format!("确定要覆盖档位 {slot_id} 的存档吗？"),
        UiLang::ZhTw => format!("確定要覆蓋檔位 {slot_id} 的存檔嗎？"),
        UiLang::Ja => format!("スロット {slot_id} のセーブデータを上書きしますか？"),
        UiLang::En => format!("Overwrite save data in slot {slot_id}?"),
    }
}

// ============================================================================
// 单元测试（仅位于本文件内，覆盖全部 5 大功能域）
// ============================================================================

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use saki_assets::{AboutCreditGroup, AboutStaffEntry, ClickEasterEggConfig, ProjectConfig};
    use saki_vm::{ActiveScreen, ExtendedUiState, HistoryEntry, SaveSlotInfo, UiCommand, UiState};

    use crate::pixel_ui::PIXEL_TOP_BAR_HEIGHT;

    use super::*;

    fn make_runtime() -> PixelUiRuntime {
        let mut cfg = ProjectConfig::default();
        cfg.pixel_ui.glitch_videos = vec!["Assets/gui/test_glitch_transition.webm".into()];
        cfg.pixel_ui.about.project_title = Some("Sample VN".into());
        cfg.pixel_ui.about.project_subtitle = Some("Demo Edition".into());
        cfg.pixel_ui.about.engine_label = Some("SakiEngine2 / Test".into());
        cfg.pixel_ui.about.copyright = Some("© SAMPLE STUDIO.".into());
        cfg.pixel_ui.about.staff = vec![
            AboutStaffEntry {
                role: "Direction".into(),
                role_i18n: Default::default(),
                name: "Dev One".into(),
                easter_egg: Some(ClickEasterEggConfig {
                    clicks: 5,
                    window_ms: 1500,
                    aliases: vec!["Dev One".into(), "Dev Alt".into(), "Dev Secret".into()],
                }),
            },
        ];
        cfg.pixel_ui.about.credit_groups = vec![AboutCreditGroup {
            title: "Music".into(),
            title_i18n: Default::default(),
            subtitle: Some("Library".into()),
            items: vec!["Composer A".into(), "Composer B".into()],
        }];
        cfg.dialogue_ext.protagonist_display_names = vec!["Hero".into(), "Me".into()];

        let mut rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), Arc::new(cfg));
        rt.dismiss_loading_for_test();
        rt
    }

    #[test]
    fn menu_space_windowed_drag_and_8way_resize_clamp() {
        let mut rt = make_runtime();
        let mut state = UiState::default();
        state.screen = ActiveScreen::Load;
        let mut ext = ExtendedUiState::default();
        ext.settings.menu_display_mode = "windowed".into();
        state.extended = Some(ext);

        // 拖拽测试：拖出左上角被钳制到 [0, top_inset]
        rt.menu_space.active_tab = Some(MenuSpaceTab::Load);
        rt.mouse_down = true;
        rt.menu_space.window_rect = [348.0, 81.0, 1224.0, 918.0];
        rt.mouse_pos = [500.0, 100.0];
        assert!(handle_menu_space_action(
            &mut rt,
            &state,
            &HitAction::MenuWindowDrag
        ));
        assert!(handle_menu_space_pointer_move(&mut rt, [-200.0, -50.0], &state));
        assert_eq!(rt.menu_space.window_rect[0], 0.0);
        assert_eq!(rt.menu_space.window_rect[1], 0.0);
        assert!(handle_menu_space_pointer_up(&mut rt));

        // 8 方向缩放最小尺寸钳制（360×270）
        let resized = apply_window_resize(
            ResizeEdge::SouthEast,
            [1000.0, 800.0],
            [200.0, 100.0, 800.0, 600.0],
            [250.0, 150.0],
            PIXEL_TOP_BAR_HEIGHT,
        );
        assert_eq!(resized[2], MENU_WINDOW_MIN_W);
        assert_eq!(resized[3], MENU_WINDOW_MIN_H);
    }

    #[test]
    fn save_load_lock_delete_confirm_and_load_glitch() {
        let mut rt = make_runtime();
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::Load;
        state.extended = Some(ExtendedUiState::default());
        state.save_slots = vec![SaveSlotInfo {
            slot_id: "1-1".into(),
            page: 1,
            index_in_page: 1,
            exists: true,
            save_name: "第一章".into(),
            excerpt: "测试摘要".into(),
            timestamp: "2026-04-06 12:00".into(),
            thumbnail_path: Some("save_thumb://1-1#abcd".into()),
            thumbnail_png: None,
            is_legacy: false,
            is_locked: false,
        }];

        // 删除触发二次确认弹窗
        assert!(handle_menu_space_action(
            &mut rt,
            &state,
            &HitAction::SaveSlotRequestDelete("1-1".into())
        ));
        let dlg = rt
            .overlays
            .confirm_dialog
            .as_ref()
            .expect("delete must open confirm dialog");
        assert_eq!(dlg.target, ConfirmTarget::DeleteSaveSlot("1-1".into()));

        // 覆盖已有未锁定槽位弹出二次确认弹窗，确认后派发 SaveSlot
        rt.overlays.confirm_dialog = None;
        rt.pending_vm_commands.clear();
        assert!(handle_menu_space_action(
            &mut rt,
            &state,
            &HitAction::SaveSlotClick {
                slot_id: "1-1".into(),
                is_save_mode: true,
            }
        ));
        let overwrite_dlg = rt
            .overlays
            .confirm_dialog
            .as_ref()
            .expect("overwriting existing slot must open confirm dialog");
        assert_eq!(
            overwrite_dlg.target,
            ConfirmTarget::OverwriteSaveSlot("1-1".into())
        );
        assert!(crate::pixel_ui::overlays::handle_overlay_action(
            &mut rt,
            &state,
            &HitAction::ConfirmAccept
        ));
        assert!(
            rt.pending_vm_commands
                .contains(&UiCommand::SaveSlot("1-1".into()))
        );

        // 读档触发故障转场并排队 LoadSlot 命令
        rt.overlays.confirm_dialog = None;
        assert!(handle_menu_space_action(
            &mut rt,
            &state,
            &HitAction::SaveSlotClick {
                slot_id: "1-1".into(),
                is_save_mode: false,
            }
        ));
        assert!(rt.glitch.active);
        assert_eq!(
            rt.glitch.pending_action,
            Some(PendingGlitchAction::SubmitVmCommand(UiCommand::LoadSlot(
                "1-1".into()
            )))
        );

        // 分页切换：A / Q / 步进
        assert!(handle_menu_space_action(
            &mut rt,
            &state,
            &HitAction::SavePageTab("auto".into())
        ));
        assert!(rt
            .pending_vm_commands
            .contains(&UiCommand::SetSaveTab("auto".into())));
        assert_eq!(format_pixel_save_date("2026-04-06 12:00"), "2026/04/06");
    }

    #[test]
    fn settings_options_host_actions_and_sliders() {
        let mut rt = make_runtime();
        let mut state = UiState::default();
        state.screen = ActiveScreen::Settings;
        state.extended = Some(ExtendedUiState::default());

        // 窗口缩放模式发出 PixelHostAction::SetKeepAspect
        assert!(handle_menu_space_action(
            &mut rt,
            &state,
            &HitAction::SettingsOption {
                key: "window_resize_mode".into(),
                value: "free".into(),
            }
        ));
        assert!(rt
            .pending_host_actions
            .contains(&PixelHostAction::SetKeepAspect(false)));

        // Windows 文件日志开关发出 PixelHostAction::SetWindowsFileLog
        assert!(handle_menu_space_action(
            &mut rt,
            &state,
            &HitAction::SettingsOption {
                key: "windows_file_log".into(),
                value: "true".into(),
            }
        ));
        assert!(rt
            .pending_host_actions
            .contains(&PixelHostAction::SetWindowsFileLog(true)));

        // 像素滑块点击与拖拽
        rt.menu_space.active_tab = Some(MenuSpaceTab::Settings);
        rt.mouse_down = true;
        rt.mouse_pos = [580.0, 300.0];
        assert!(handle_menu_space_action(
            &mut rt,
            &state,
            &HitAction::SettingsSlider {
                key: "crt_level".into(),
                track_rect: [400.0, 280.0, 360.0, 36.0],
                min: 0.0,
                max: 10.0,
                steps: 10,
            }
        ));
        assert!(rt.pending_vm_commands.contains(&UiCommand::SetExtendedSetting {
            key: "crt_level".into(),
            value: "5".into(),
        }));
        assert!(handle_menu_space_pointer_move(&mut rt, [760.0, 300.0], &state));
        assert!(rt.pending_vm_commands.contains(&UiCommand::SetExtendedSetting {
            key: "crt_level".into(),
            value: "10".into(),
        }));
    }

    #[test]
    fn log_keyboard_navigation_and_overscroll_debounce() {
        let mut rt = make_runtime();
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::History;
        state.history = vec![
            HistoryEntry {
                index: 0,
                speaker: "Hero".into(),
                text: "第一句".into(),
                voice: None,
                can_jump: true,
                time_label: String::new(),
            },
            HistoryEntry {
                index: 1,
                speaker: "Partner".into(),
                text: "第二句".into(),
                voice: None,
                can_jump: true,
                time_label: String::new(),
            },
        ];

        let host = PixelHostInput::default();
        let _ = rt.build_frame(&state, &host);
        assert_eq!(rt.menu_space.active_tab, Some(MenuSpaceTab::Log));
        assert_eq!(rt.menu_space.log_selected_index, Some(1));

        // 600ms 防抖期内向下滚轮不应关闭
        rt.clock = rt.menu_space.log_opened_at + 0.2;
        assert!(handle_menu_space_scroll(&mut rt, &state, -1.0));
        assert!(!rt.glitch.active);

        // 上键移至第 0 条，Enter 弹出历史跳转确认弹窗
        assert!(handle_menu_space_key(&mut rt, &state, "ArrowUp"));
        assert_eq!(rt.menu_space.log_selected_index, Some(0));
        assert!(handle_menu_space_key(&mut rt, &state, "Enter"));
        assert_eq!(
            rt.overlays.confirm_dialog.as_ref().map(|d| &d.target),
            Some(&ConfirmTarget::HistoryJump(0))
        );
        rt.overlays.confirm_dialog = None;

        // 过 600ms 防抖期后在底部向下滚轮触发故障关闭
        rt.clock = rt.menu_space.log_opened_at + 0.7;
        assert!(handle_menu_space_scroll(&mut rt, &state, -1.0));
        assert!(rt.glitch.active);
        assert_eq!(
            rt.glitch.pending_action,
            Some(PendingGlitchAction::CloseMenuSpace)
        );
    }

    #[test]
    fn about_developer_five_clicks_easter_egg() {
        let mut rt = make_runtime();
        let mut state = UiState::default();
        state.screen = ActiveScreen::Help;
        state.extended = Some(ExtendedUiState::default());

        // 间隔超过 1.5s 的旧点击会被清理，不会误触发
        rt.clock = 1.0;
        handle_menu_space_action(&mut rt, &state, &HitAction::AboutDeveloperEasterEgg);
        rt.clock = 3.0;
        for step in 0..4 {
            rt.clock = 3.0 + step as f32 * 0.2;
            handle_menu_space_action(&mut rt, &state, &HitAction::AboutDeveloperEasterEgg);
        }
        assert_eq!(rt.menu_space.about_glitch_timer, 0.0);

        // 第 5 次在 1.5s 窗口内触发故障动画并推进 developer_alias_stage
        rt.clock = 3.8;
        handle_menu_space_action(&mut rt, &state, &HitAction::AboutDeveloperEasterEgg);
        assert!(rt.menu_space.about_glitch_timer > 1.0);
        assert!(rt.pending_vm_commands.contains(&UiCommand::SetExtendedSetting {
            key: "developer_alias_stage".into(),
            value: "next".into(),
        }));
    }

    #[test]
    fn settings_graphics_backend_visibility_and_confirm_flow() {
        let host = PixelHostInput::default();

        // 1. 单后端平台（如 macOS 仅 Metal）不渲染渲染后端设置行
        let mut rt = make_runtime();
        let mut state = UiState::default();
        state.screen = ActiveScreen::Settings;
        state.settings.supported_backends = vec![GraphicsBackendChoice::Metal];
        state.settings.graphics_backend = GraphicsBackendChoice::Auto;
        state.settings.active_backend_name = "Metal".into();
        let _ = rt.build_frame(&state, &host);
        let backend_hits_single: Vec<_> = rt
            .hit_regions
            .iter()
            .filter(|r| matches!(&r.action, HitAction::SettingsOption { key, .. } if key == "graphics_backend"))
            .collect();
        assert!(backend_hits_single.is_empty());

        // 2. 多后端平台（如 Windows: DX12 / Vulkan / OpenGL）渲染 auto + 支持的 3 个后端
        state.settings.supported_backends = vec![
            GraphicsBackendChoice::Dx12,
            GraphicsBackendChoice::Vulkan,
            GraphicsBackendChoice::Opengl,
        ];
        state.settings.active_backend_name = "Dx12".into();
        let _ = rt.build_frame(&state, &host);
        let backend_values: Vec<String> = rt
            .hit_regions
            .iter()
            .filter_map(|r| match &r.action {
                HitAction::SettingsOption { key, value } if key == "graphics_backend" => {
                    Some(value.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(backend_values, vec!["auto", "dx12", "vulkan", "opengl"]);

        // 3. 格式化标签：Auto 模式下规范化显示当前激活后端
        assert_eq!(
            format_graphics_backend_auto_label(true, "Dx12", UiLang::ZhCn),
            "自动（DirectX 12）"
        );
        assert_eq!(
            format_graphics_backend_auto_label(true, "Gl", UiLang::En),
            "Auto (OpenGL)"
        );
        assert_eq!(
            format_graphics_backend_auto_label(false, "Dx12", UiLang::ZhCn),
            "自动"
        );

        // 4. 点击当前已选中的后端不弹确认框
        assert!(handle_menu_space_action(
            &mut rt,
            &state,
            &HitAction::SettingsOption {
                key: "graphics_backend".into(),
                value: "auto".into(),
            }
        ));
        assert!(rt.overlays.confirm_dialog.is_none());

        // 5. 点击 Vulkan 弹出带重启提示的确认框；取消关闭弹窗且不派发命令
        state.in_game = true;
        assert!(handle_menu_space_action(
            &mut rt,
            &state,
            &HitAction::SettingsOption {
                key: "graphics_backend".into(),
                value: "vulkan".into(),
            }
        ));
        let dlg = rt
            .overlays
            .confirm_dialog
            .as_ref()
            .expect("should open graphics backend confirm dialog");
        assert_eq!(
            dlg.target,
            ConfirmTarget::SwitchGraphicsBackend(GraphicsBackendChoice::Vulkan)
        );
        assert!(dlg.message.contains("Vulkan"));
        assert!(dlg.message.contains("未保存"));
        assert!(crate::pixel_ui::overlays::handle_overlay_action(
            &mut rt,
            &state,
            &HitAction::ConfirmCancel
        ));
        assert!(rt.overlays.confirm_dialog.is_none());
        assert!(rt.pending_vm_commands.is_empty());

        // 6. 再次点击 OpenGL 并确认，派发 UiCommand::SetGraphicsBackend(Opengl)
        assert!(handle_menu_space_action(
            &mut rt,
            &state,
            &HitAction::SettingsOption {
                key: "graphics_backend".into(),
                value: "opengl".into(),
            }
        ));
        assert!(crate::pixel_ui::overlays::handle_overlay_action(
            &mut rt,
            &state,
            &HitAction::ConfirmAccept
        ));
        assert!(rt.overlays.confirm_dialog.is_none());
        assert!(
            rt.pending_vm_commands
                .contains(&UiCommand::SetGraphicsBackend(GraphicsBackendChoice::Opengl))
        );
    }
}
