//! 画中画舞台外挂 Chrome、320×180×6 像素网格对话框、分支选项菜单与播控状态指示器。

use saki_assets::DialogueExtConfig;
use saki_renderer::UiDrawCommand;
use saki_vm::UiState;

use crate::pixel_ui::draw_helpers::{
    HitAction, PixelCursorKind, PixelHitRegion, TextShadowSpec, ease_in_out_cubic, lerp_rgba,
    parse_hex_rgba, push_glowing_pixel_icon, push_pixel_image, push_pixel_text_styled,
    push_rect_outline, push_solid_rect, push_styled_image, with_alpha,
};
use crate::pixel_ui::l10n::{
    STATUS_WAVE_DOTS, TooltipKey, UiLang, format_top_right_status, read_tag_label,
    status_indicator_label, tooltip,
};
use crate::pixel_ui::PixelUiRuntime;

/// 对话框设计网格倍率：`320×180 × 6 = 1920×1080`。
pub const DIALOGUE_GRID_SCALE: f32 = 6.0;
/// 对话框逻辑底条总高：`55 × 6 = 330px`，贴底起始 Y = `1080 - 330 = 750px`。
pub const DIALOGUE_BAR_TOP: f32 = 750.0;

/// 将 `320×55` 对话框设计网格坐标映射到 `1920×1080` 逻辑绝对坐标。
#[inline]
pub const fn dialogue_grid_rect(x: f32, y: f32, w: f32, h: f32) -> [f32; 4] {
    [
        x * DIALOGUE_GRID_SCALE,
        DIALOGUE_BAR_TOP + y * DIALOGUE_GRID_SCALE,
        w * DIALOGUE_GRID_SCALE,
        h * DIALOGUE_GRID_SCALE,
    ]
}

/// 现行 `320×180 × 6` 对话框全部 18 个元素的精确 1080p 坐标表（便于绘制与单元测试逐项校验）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DialogueLayout1080p {
    pub background: [f32; 4],
    pub avatar: [f32; 4],
    pub line: [f32; 4],
    pub text_viewport_ordinary: [f32; 4],
    pub text_viewport_authored: [f32; 4],
    pub namebox: [f32; 4],
    pub read_tag: [f32; 4],
    pub auto: [f32; 4],
    pub skip: [f32; 4],
    pub pause: [f32; 4],
    pub lock: [f32; 4],
    pub other: [f32; 4],
    pub dontsee: [f32; 4],
    pub quicksave: [f32; 4],
    pub quickload: [f32; 4],
    pub save: [f32; 4],
    pub load: [f32; 4],
    pub settings: [f32; 4],
    pub hidden_line: [f32; 4],
    pub hidden_toggle: [f32; 4],
}

impl DialogueLayout1080p {
    pub const STANDARD: Self = Self {
        background: dialogue_grid_rect(73.0, 0.0, 195.0, 50.0),
        avatar: dialogue_grid_rect(25.0, 0.0, 47.0, 50.0),
        line: dialogue_grid_rect(10.0, 0.0, 300.0, 50.0),
        text_viewport_ordinary: dialogue_grid_rect(77.0, 11.0, 187.0, 30.45),
        text_viewport_authored: dialogue_grid_rect(77.0, 11.0, 187.0, 37.0),
        namebox: dialogue_grid_rect(73.0, 0.0, 47.0, 8.0),
        read_tag: dialogue_grid_rect(252.0, 0.0, 16.0, 8.0),
        auto: dialogue_grid_rect(268.0, 0.0, 13.0, 21.0),
        skip: dialogue_grid_rect(282.0, 0.0, 13.0, 21.0),
        pause: dialogue_grid_rect(268.0, 22.0, 27.0, 20.0),
        lock: dialogue_grid_rect(268.0, 43.0, 13.0, 7.0),
        other: dialogue_grid_rect(282.0, 43.0, 13.0, 7.0),
        dontsee: dialogue_grid_rect(12.0, 14.0, 9.0, 7.0),
        quicksave: dialogue_grid_rect(11.0, 27.0, 11.0, 11.0),
        quickload: dialogue_grid_rect(11.0, 39.0, 11.0, 11.0),
        save: dialogue_grid_rect(297.0, 14.0, 12.0, 11.0),
        load: dialogue_grid_rect(297.0, 26.0, 12.0, 11.0),
        settings: dialogue_grid_rect(297.0, 38.0, 12.0, 12.0),
        hidden_line: dialogue_grid_rect(11.0, 49.0, 287.0, 1.0),
        hidden_toggle: dialogue_grid_rect(12.0, 43.0, 9.0, 7.0),
    };
}

/// 计算画中画 `25.5:9` 舞台容器矩形与 `unifiedScale`（1080p 下精确等于 `[75.96, 88.94, 1768.08, 624.03]`）。
pub fn compute_stage_frame_rect(
    canvas_w: f32,
    canvas_h: f32,
    has_top_chrome: bool,
) -> ([f32; 4], f32) {
    let base_dialog_scale = 700.0 / 1252.0; // 0.55910543
    let manual_scale = 1.3 * (274.0 / 262.0) * 1.5; // 2.03931298
    let canvas_scale = (canvas_w / 1920.0).min(canvas_h / 1080.0).max(0.1);
    let u_scale = base_dialog_scale * manual_scale * canvas_scale; // 1080p = 1.1401909

    let h_margin = (60.0 * canvas_scale).clamp(0.0, 60.0);
    let max_avail_w = (canvas_w - h_margin * 2.0).max(160.0);

    // 精确溢出补偿公式，保证 1080p 下画中画与底部对话框视觉对齐
    let horizontal_padding = 12.0 * canvas_scale;
    let max_available_dialog_w = (canvas_w - horizontal_padding * 2.0).max(160.0);
    let dialog_width = 1252.0 * u_scale;
    let group_width = 1456.0 * u_scale;
    let group_left = (max_available_dialog_w - group_width) * 0.5;
    let dialog_right = group_left + dialog_width;
    let desired_settings_right = dialog_right + 340.0 * u_scale;
    let desired_settings_right_limit = (canvas_w - h_margin - horizontal_padding)
        .clamp(0.0, max_available_dialog_w);
    let settings_overflow_right = (desired_settings_right - desired_settings_right_limit).max(0.0);

    let base_frame_w = 1700.0 * u_scale;
    let desired_by_scale = base_frame_w - 2.0 * settings_overflow_right;
    let desired_by_inset = max_avail_w - 2.0 * settings_overflow_right;
    let frame_w = desired_by_scale.max(desired_by_inset).min(max_avail_w).max(160.0);
    let frame_h = frame_w / (25.5 / 9.0);
    let frame_left = (canvas_w - frame_w) * 0.5;

    let top_inset_factor = (canvas_h / 1080.0).clamp(0.0, 1.0);
    let scene_frame_top_inset = 30.0 * u_scale * top_inset_factor;
    let scene_top_outside = if has_top_chrome {
        (52.0 - 4.0) * u_scale
    } else {
        0.0
    };
    let bottom_line_outside = (6.0 + 14.0) * u_scale;

    let mut frame_top = if canvas_w >= canvas_h {
        scene_frame_top_inset + scene_top_outside
    } else {
        (canvas_h - frame_h) * 0.5
    };
    frame_top = frame_top
        .min((canvas_h - frame_h - bottom_line_outside).max(scene_top_outside))
        .max(scene_top_outside);

    ([frame_left, frame_top, frame_w, frame_h], u_scale)
}

/// 返回当前对白正文裁剪视口矩形（普通 3 行模式 `182.7px`，特殊演出模式 `222px`）。
pub fn dialogue_text_viewport_rect(state: &UiState) -> [f32; 4] {
    if is_authored_playback(&state.dialogue.playback_mode) {
        DialogueLayout1080p::STANDARD.text_viewport_authored
    } else {
        DialogueLayout1080p::STANDARD.text_viewport_ordinary
    }
}

fn is_authored_playback(mode: &str) -> bool {
    matches!(
        mode,
        "cinematic_auto" | "cinematic_manual" | "dense_fast" | "dense"
    ) || mode.starts_with("dense_fast")
}

/// 绘制画中画舞台外挂 Chrome（可选边框、左上本地化地点徽标、右上天数/进度 HUD、底部星点分割线）。
pub(crate) fn draw_stage_chrome(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    frame_rect: [f32; 4],
    draw_border: bool,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let (logical_w, logical_h) = rt.logical_size();
    let (_rect, u_scale) = compute_stage_frame_rect(logical_w, logical_h, true);
    let lang = UiLang::from_script_lang(&state.settings.script_language);
    let pal = rt.palette;
    let hud_font = rt.scene_hud_font_stack(lang);
    let num_font = rt.scene_number_font_stack();

    // 1. 舞台边框（主渲染路径交由 saki_renderer 绘在舞台背景与破框立绘之间，缩略图等离屏场景可选内嵌绘制）
    if draw_border {
        let border_w = (2.0 * u_scale).clamp(1.5, 6.0);
        push_rect_outline(cmds, frame_rect, border_w, pal.stage_border);
    }

    let hud_h = 52.0 * u_scale; // 59.29px
    let hud_top = frame_rect[1] - 48.0 * u_scale;
    let hud_font_size = (hud_h * 0.7).clamp(6.0, 54.0); // 41.50px
    // 放大右上 HUD 数字至匹配 55×30px @ 720p，保持克制发光防紫块
    let hud_num_font_size = (hud_font_size * 1.48).clamp(8.0, 72.0);
    let hud_loc_font_size = (hud_h * 0.62).clamp(6.0, 48.0);
    let hud_text_shadows = [TextShadowSpec::glow(
        with_alpha(pal.scene_hud_glow, 0.72),
        5.0,
        0.0,
    )];
    let hud_num_shadows = [TextShadowSpec::glow(
        with_alpha(pal.scene_hud_glow, 0.28),
        2.8,
        0.0,
    )];

    // 2. 左上角地点徽标（图标 gui/say/pos.png + VM 解析后的 location_display_text）
    let loc_text = state.extended.as_ref().and_then(|ext| {
        ext.location_display_text
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                ext.location_key
                    .as_deref()
                    .filter(|s| !s.trim().is_empty() && !s.trim().starts_with('#'))
            })
            .map(str::to_string)
    });

    if let Some(loc) = loc_text {
        let pos_left = frame_rect[0] - 3.0 * u_scale;
        let icon_h = 54.0 * u_scale; // 61.57px（扣除素材留白后 720p 视觉 27×32px）
        let icon_w = icon_h * (37.0 / 52.0);
        let icon_y = hud_top + (hud_h - icon_h) * 0.5;
        let pos_tex = rt.resolve_tex("gui/say/pos.png");
        push_styled_image(
            cmds,
            [pos_left, icon_y, icon_w, icon_h],
            [0.0, 0.0, 1.0, 1.0],
            pal.white,
            pos_tex,
            Some(true),
            None,
            0.0,
        );

        let text_left = pos_left + icon_w + 1.0 * u_scale;
        let max_loc_w = frame_rect[2] * 0.44;
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            &loc,
            [text_left, hud_top, max_loc_w, hud_h],
            &hud_font,
            hud_loc_font_size,
            400,
            1.0,
            -0.6,
            "left",
            pal.scene_hud_text,
            &hud_text_shadows,
            true,
            true,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
    }

    // 3. 右上角状态 HUD（数字与 `%` 单独用 hud_number 字体栈与强调色）
    let status_text = state
        .extended
        .as_ref()
        .map(|ext| {
            if !ext.status_display_text.trim().is_empty() {
                ext.status_display_text.clone()
            } else {
                format_top_right_status(
                    &rt.config.hud,
                    ext.remaining_days,
                    ext.progress_percent,
                    lang,
                )
            }
        })
        .unwrap_or_else(|| format_top_right_status(&rt.config.hud, None, None, lang));

    if !status_text.is_empty() {
        let raw_runs = split_status_number_runs(&status_text);
        let mut runs: Vec<(String, bool, f32)> = Vec::with_capacity(raw_runs.len());
        for (idx, (seg, is_num)) in raw_runs.into_iter().enumerate() {
            let prev_is_num = idx > 0 && runs[idx - 1].1;
            let trimmed = if !is_num && prev_is_num && seg.starts_with(" 天") {
                seg.trim_start_matches(' ').to_string()
            } else {
                seg
            };
            let lead_gap = if is_num
                && idx > 0
                && !runs[idx - 1].0.ends_with(' ')
                && !runs[idx - 1].0.ends_with('：')
            {
                4.0
            } else if !is_num && prev_is_num && trimmed.starts_with('天') {
                3.0
            } else {
                0.0
            };
            runs.push((trimmed, is_num, lead_gap));
        }

        let mut widths = Vec::with_capacity(runs.len());
        let mut total_w = 0.0f32;
        for (seg, is_num, lead_gap) in &runs {
            let (stack, fs) = if *is_num {
                (num_font.as_str(), hud_num_font_size)
            } else {
                (hud_font.as_str(), hud_font_size)
            };
            let m = rt.text.measure_pixel_text_wrapped(
                seg,
                f32::INFINITY,
                stack,
                fs,
                400,
                1.0,
                0.0,
                rt.pixel_scale,
                Some(lang.bcp47()),
            );
            widths.push(m.max_line_width);
            total_w += *lead_gap + m.max_line_width;
        }
        let max_status_w = frame_rect[2] * 0.52;
        let right_edge = frame_rect[0] + frame_rect[2] + 3.0 * u_scale;
        let mut cur_x = right_edge - total_w.min(max_status_w);

        for ((seg, is_num, lead_gap), seg_w) in runs.iter().zip(widths.iter()) {
            cur_x += *lead_gap;
            let (stack, fs, color, shadows, y_off) = if *is_num {
                (
                    num_font.as_str(),
                    hud_num_font_size,
                    pal.brand_purple_scroll,
                    &hud_num_shadows[..],
                    -2.0,
                )
            } else {
                (
                    hud_font.as_str(),
                    hud_font_size,
                    pal.scene_hud_text,
                    &hud_text_shadows[..],
                    0.0,
                )
            };
            push_pixel_text_styled(
                cmds,
                &mut rt.text,
                seg,
                [cur_x, hud_top + y_off, *seg_w + 10.0, hud_h],
                stack,
                fs,
                400,
                1.0,
                0.0,
                "left",
                color,
                shadows,
                true,
                true,
                rt.pixel_scale,
                Some(lang.bcp47()),
            );
            cur_x += *seg_w;
        }
    }

    // 4. 底部星点分割线：gui/say/line.png（正方形 14*uScale, 间距 4*uScale，水平居中重复整数个不裁剪）
    let star_size = 14.0 * u_scale; // 15.96px
    let star_gap = 4.0 * u_scale; // 4.56px
    let star_top = frame_rect[1] + frame_rect[3] + 6.0 * u_scale;
    let step = star_size + star_gap;
    let count = ((frame_rect[2] + star_gap) / step).floor().max(0.0) as usize;
    if count > 0 {
        let total_stars_w =
            count as f32 * star_size + (count.saturating_sub(1)) as f32 * star_gap;
        let start_x = frame_rect[0] + (frame_rect[2] - total_stars_w) * 0.5;
        let star_tex = rt.resolve_tex("gui/say/line.png");
        for i in 0..count {
            let sx = start_x + i as f32 * step;
            push_styled_image(
                cmds,
                [sx, star_top, star_size, star_size],
                [0.0, 0.0, 1.0, 1.0],
                pal.white,
                star_tex.clone(),
                Some(true),
                None,
                0.0,
            );
        }
    }
}

/// 将右上角状态文案按数字/`%`与普通文字拆分为渲染段。
pub fn split_status_number_runs(text: &str) -> Vec<(String, bool)> {
    let mut runs: Vec<(String, bool)> = Vec::new();
    for ch in text.chars() {
        let is_num = ch.is_ascii_digit() || ch == '%';
        if let Some((buf, last_is_num)) = runs.last_mut() {
            if *last_is_num == is_num {
                buf.push(ch);
                continue;
            }
        }
        runs.push((ch.to_string(), is_num));
    }
    runs
}

/// 用 `DialogueExtConfig.protagonist_avatar_template` 将表情标签格式化为头像资源路径。
pub fn format_protagonist_avatar_path(cfg: &DialogueExtConfig, expr: &str) -> String {
    let trimmed = expr.trim();
    if let Some(tpl) = cfg
        .protagonist_avatar_template
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if tpl.contains("{expr}") {
            return tpl.replace("{expr}", trimmed);
        }
        return format!("{}{trimmed}.png", tpl.trim_end_matches('/'));
    }
    format!("gui/player/{trimmed}.png")
}

/// 根据 `DialogueExtConfig` 的行中切表情规则与对白标签解析主角实时表情 ID。
pub fn resolve_protagonist_avatar_expr(
    cfg: &DialogueExtConfig,
    dialogue_tags: &[String],
    protagonist_expression: Option<&str>,
    full_text: &str,
    displayed_text: &str,
    trigger_chars_override: &[String],
) -> Option<String> {
    for sw in &cfg.midline_expression_switches {
        if dialogue_tags
            .iter()
            .any(|t| t.trim().eq_ignore_ascii_case(sw.tag.trim()))
        {
            let triggers: &[String] = if !trigger_chars_override.is_empty() {
                trigger_chars_override
            } else {
                &sw.trigger_chars
            };
            let boundary = full_text.chars().position(|c| {
                triggers
                    .iter()
                    .any(|tc| tc.chars().next().is_some_and(|want| want == c))
            });
            if let Some(b) = boundary {
                if displayed_text.chars().count() > b && !sw.to_expr.trim().is_empty() {
                    return Some(sw.to_expr.trim().to_string());
                }
            }
            if !sw.from_expr.trim().is_empty() {
                return Some(sw.from_expr.trim().to_string());
            }
        }
    }

    if let Some(expr) = protagonist_expression {
        let e = expr.trim();
        if !e.is_empty()
            && !matches!(
                e,
                "cinematic_auto" | "cinematic_manual" | "dense_fast" | "knowledge_notice"
            )
        {
            if let Some(sub) = e.strip_prefix("dense_fast_") {
                if !sub.is_empty() {
                    return Some(sub.to_string());
                }
            } else {
                return Some(e.to_string());
            }
        }
    }

    for tag in dialogue_tags {
        let t = tag.trim();
        if let Some(sub) = t.strip_prefix("dense_fast_") {
            if !sub.is_empty() {
                return Some(sub.to_string());
            }
        } else if !t.is_empty()
            && !matches!(
                t,
                "cinematic_auto" | "cinematic_manual" | "dense_fast" | "knowledge_notice"
            )
        {
            return Some(t.to_string());
        }
    }

    cfg.protagonist_default_expression
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn find_midline_switch_expr(
    cfg: &DialogueExtConfig,
    dialogue_tags: &[String],
    full_text: &str,
    displayed_text: &str,
    trigger_chars_override: &[String],
) -> Option<String> {
    for sw in &cfg.midline_expression_switches {
        if dialogue_tags
            .iter()
            .any(|t| t.trim().eq_ignore_ascii_case(sw.tag.trim()))
        {
            let triggers: &[String] = if !trigger_chars_override.is_empty() {
                trigger_chars_override
            } else {
                &sw.trigger_chars
            };
            let boundary = full_text.chars().position(|c| {
                triggers
                    .iter()
                    .any(|tc| tc.chars().next().is_some_and(|want| want == c))
            });
            if let Some(b) = boundary {
                if displayed_text.chars().count() > b && !sw.to_expr.trim().is_empty() {
                    return Some(sw.to_expr.trim().to_string());
                }
            }
            if !sw.from_expr.trim().is_empty() {
                return Some(sw.from_expr.trim().to_string());
            }
        }
    }
    None
}

/// 解析当前对白名牌贴图路径与文字色（优先消费 `UiState.extended`，缺省按 `DialogueExtConfig` 匹配）。
pub fn resolve_namebox_for_state(rt: &PixelUiRuntime, state: &UiState) -> (String, [f32; 4]) {
    let default_color = rt.palette.brand_purple_speaker;
    let default_asset = rt
        .config
        .dialogue_ext
        .default_namebox
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("gui/say/namebox.png");

    if let Some(ext) = state.extended.as_ref() {
        if let Some(asset) = ext
            .active_namebox
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let col = ext
                .active_namebox_color
                .as_deref()
                .map(|hex| parse_hex_rgba(hex, default_color))
                .unwrap_or(default_color);
            return (asset.to_string(), col);
        }
    }

    let sid = state.dialogue.speaker_id.trim();
    if !sid.is_empty() {
        for nb in &rt.config.dialogue_ext.nameboxes {
            if nb.speakers.iter().any(|s| s.trim().eq_ignore_ascii_case(sid))
                && !nb.asset.trim().is_empty()
            {
                let col = nb
                    .text_color
                    .as_deref()
                    .map(|hex| parse_hex_rgba(hex, rt.palette.heroine_speaker_text))
                    .unwrap_or(rt.palette.heroine_speaker_text);
                return (nb.asset.trim().to_string(), col);
            }
        }
    }

    (default_asset.to_string(), default_color)
}

/// 绘制 `320×180 × 6 = 1920×1080` 像素网格对话框（含 18 个元素、3 行滚动视口、CTC 与 11 颗功能键）。
pub(crate) fn draw_dialogue_box(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let layout = DialogueLayout1080p::STANDARD;
    let lang = UiLang::from_script_lang(&state.settings.script_language);
    let pal = rt.palette;
    let dlg_font = rt.dialogue_font_stack(lang);
    let interactive = rt.loading.is_none()
        && rt.menu_space.active_tab.is_none()
        && rt.overlays.confirm_dialog.is_none()
        && state
            .extended
            .as_ref()
            .and_then(|ext| ext.popup.as_ref())
            .is_none();

    // 隐藏态：仅绘制底部细线与左下恢复按钮
    if state.dialogue.hidden {
        let line_tex = rt.resolve_tex("gui/say/textbox_dontsee.png");
        push_pixel_image(cmds, layout.hidden_line, line_tex, 1.0);
        draw_dialogue_icon_btn(
            rt,
            cmds,
            "dlg_show",
            layout.hidden_toggle,
            "gui/say/dontsee2.png",
            HitAction::DialogueShow,
            Some(tooltip(TooltipKey::ShowDialogue, lang)),
            true,
            interactive,
        );
        return;
    }

    // 换句淡入（260ms easeInOut）与滚动状态重置
    let text_key = format!(
        "{}::{}::{}",
        state.dialogue.speaker_id, state.dialogue.speaker, state.dialogue.full_text
    );
    if rt.dialogue.last_text_key != text_key {
        rt.dialogue.last_text_key = text_key;
        rt.dialogue.fade_in_elapsed = 0.0;
        rt.dialogue.scroll_offset = 0.0;
        rt.dialogue.max_scroll = 0.0;
        rt.dialogue.auto_scroll_chars = 0.0;
        rt.dialogue.last_visible_chars = 0;
    } else {
        rt.dialogue.fade_in_elapsed = (rt.dialogue.fade_in_elapsed + rt.last_dt).min(0.26);
    }
    let body_fade = ease_in_out_cubic((rt.dialogue.fade_in_elapsed / 0.26).clamp(0.0, 1.0));

    // 1. 底板 background（受 dialogOpacity 控制）
    let bg_tex = rt.resolve_tex("gui/say/saybox_background.png");
    let bg_alpha = state.settings.dialog_opacity.clamp(0.0, 1.0);
    push_pixel_image(cmds, layout.background, bg_tex, bg_alpha);

    // 2. 左侧头像框 avatar（ClipRect 裁剪）
    draw_dialogue_avatar(rt, state, layout.avatar, cmds);

    // 3. 框线覆层 line（IgnorePointer）
    let line_tex = rt.resolve_tex("gui/say/saybox_line.png");
    push_pixel_image(cmds, layout.line, line_tex, 1.0);

    // 4. 说话人名牌 namebox（仅当 speaker 非空）
    if !state.dialogue.speaker.trim().is_empty() {
        let (nb_asset, nb_color) = resolve_namebox_for_state(rt, state);
        let nb_tex = rt.resolve_tex(&nb_asset);
        push_pixel_image(cmds, layout.namebox, nb_tex, 1.0);

        let speaker_font_size = 5.6 * DIALOGUE_GRID_SCALE; // 33.6px
        let inner_w = layout.namebox[2] * 0.88;
        let inner_x = layout.namebox[0] + (layout.namebox[2] - inner_w) * 0.5;
        let y_nudge = if lang.is_chinese() {
            0.12 * speaker_font_size
        } else {
            0.0
        };
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            &state.dialogue.speaker,
            [inner_x, layout.namebox[1] + y_nudge, inner_w, layout.namebox[3]],
            &dlg_font,
            speaker_font_size,
            400,
            1.0,
            0.016 * DIALOGUE_GRID_SCALE,
            "center",
            nb_color,
            &[],
            true,
            true,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
    }

    // 5. 已读徽标 read_tag（视觉居中微调 +3px，避免「已读」二字偏左贴框）
    if state.dialogue.is_read {
        let rt_tex = rt.resolve_tex("gui/say/read_tag.png");
        push_pixel_image(cmds, layout.read_tag, rt_tex, 1.0);
        let tag_text_rect = [
            layout.read_tag[0] + 3.0,
            layout.read_tag[1],
            layout.read_tag[2] - 3.0,
            layout.read_tag[3],
        ];
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            read_tag_label(lang),
            tag_text_rect,
            &dlg_font,
            4.0 * DIALOGUE_GRID_SCALE, // 24px
            700,
            1.0,
            0.0,
            "center",
            pal.read_tag_text,
            &[],
            true,
            true,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
    }

    // 6. 正文视口（3 行滚动 / 特殊演出 / 密集二分字号 + 双层光晕 + CTC 闪烁箭头）
    draw_dialogue_body(rt, state, lang, body_fade, interactive, cmds);

    // 7. 全部 11 颗内置功能按钮（精确坐标 + Hover 发光 + Tooltip + 播控锁）
    let locked = state
        .extended
        .as_ref()
        .is_some_and(|ext| ext.playback_controls_locked);

    // 左侧 3 颗
    draw_dialogue_icon_btn(
        rt,
        cmds,
        "dlg_dontsee",
        layout.dontsee,
        "gui/say/dontsee.png",
        HitAction::DialogueHide,
        Some(tooltip(TooltipKey::HideDialogue, lang)),
        true,
        interactive,
    );
    draw_dialogue_icon_btn(
        rt,
        cmds,
        "dlg_qsave",
        layout.quicksave,
        "gui/say/quicksave.png",
        HitAction::DialogueQuickSave,
        Some(tooltip(TooltipKey::QuickSave, lang)),
        true,
        interactive,
    );
    draw_dialogue_icon_btn(
        rt,
        cmds,
        "dlg_qload",
        layout.quickload,
        "gui/say/quickload.png",
        HitAction::DialogueQuickLoad,
        Some(tooltip(TooltipKey::QuickLoad, lang)),
        true,
        interactive,
    );

    // 播控区 5 颗（auto/skip/pause/other 受锁定控制）
    draw_dialogue_icon_btn(
        rt,
        cmds,
        "dlg_auto",
        layout.auto,
        "gui/say/auto.png",
        HitAction::DialogueFastForward,
        Some(tooltip(TooltipKey::FastForward, lang)),
        !locked,
        interactive,
    );
    draw_dialogue_icon_btn(
        rt,
        cmds,
        "dlg_skip",
        layout.skip,
        "gui/say/skip.png",
        HitAction::DialogueNextChoice,
        Some(tooltip(TooltipKey::NextChoice, lang)),
        !locked,
        interactive,
    );
    let pause_asset = if state.dialogue.auto_mode {
        "gui/say/pause.png"
    } else {
        "gui/say/play.png"
    };
    draw_dialogue_icon_btn(
        rt,
        cmds,
        "dlg_pause",
        layout.pause,
        pause_asset,
        HitAction::DialogueToggleAuto,
        Some(tooltip(TooltipKey::AutoPlay, lang)),
        !locked,
        interactive,
    );
    let (lock_asset, lock_tip) = if locked {
        ("gui/say/lock.png", TooltipKey::Unlock)
    } else {
        ("gui/say/unlock.png", TooltipKey::Lock)
    };
    // P2-3: 挂锁微调 +3px 下移、+4px 高度，对齐原版 720p y=681..699
    let lock_draw_rect = [
        layout.lock[0],
        layout.lock[1] + 3.0,
        layout.lock[2],
        layout.lock[3] + 4.0,
    ];
    draw_dialogue_icon_btn(
        rt,
        cmds,
        "dlg_lock",
        lock_draw_rect,
        lock_asset,
        HitAction::DialogueToggleLock,
        Some(tooltip(lock_tip, lang)),
        true,
        interactive,
    );
    draw_dialogue_icon_btn(
        rt,
        cmds,
        "dlg_other",
        layout.other,
        "gui/say/other.png",
        HitAction::DialogueOpenLog,
        Some(tooltip(TooltipKey::Review, lang)),
        !locked,
        interactive,
    );

    // 右侧 3 颗
    draw_dialogue_icon_btn(
        rt,
        cmds,
        "dlg_save",
        layout.save,
        "gui/say/save.png",
        HitAction::DialogueSave,
        Some(tooltip(TooltipKey::Save, lang)),
        true,
        interactive,
    );
    draw_dialogue_icon_btn(
        rt,
        cmds,
        "dlg_load",
        layout.load,
        "gui/say/load.png",
        HitAction::DialogueLoad,
        Some(tooltip(TooltipKey::Load, lang)),
        true,
        interactive,
    );
    draw_dialogue_icon_btn(
        rt,
        cmds,
        "dlg_settings",
        layout.settings,
        "gui/say/settings.png",
        HitAction::DialogueSettings,
        Some(tooltip(TooltipKey::Settings, lang)),
        true,
        interactive,
    );
}

fn draw_dialogue_avatar(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    avatar_rect: [f32; 4],
    cmds: &mut Vec<UiDrawCommand>,
) {
    cmds.push(UiDrawCommand::PushClip(avatar_rect));

    // 底图 portrait_background.png
    let bg_tex = rt.resolve_tex("gui/player/portrait_background.png");
    push_pixel_image(cmds, avatar_rect, bg_tex, 1.0);

    // 1. Shift+H 调试预览优先
    if let Some(preview_id) = rt.overlays.expr_editor_preview.clone() {
        let asset_path = format_protagonist_avatar_path(&rt.config.dialogue_ext, &preview_id);
        let p_tex = rt.resolve_tex(&asset_path);
        push_pixel_image(cmds, avatar_rect, p_tex, 1.0);
        cmds.push(UiDrawCommand::PopClip);
        return;
    }

    let ext = state.extended.as_ref();

    // 2. 角色动态头像（优先消费 VM 填充的 active_heroine_portrait / active_portrait_crop，缺省按配置回退）
    let portrait_spec: Option<(String, Option<[f32; 4]>)> = ext
        .and_then(|e| {
            e.active_heroine_portrait
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|a| (a.to_string(), e.active_portrait_crop))
        })
        .or_else(|| {
            if state.dialogue.speaker.trim().is_empty() {
                return None;
            }
            let sid = state.dialogue.speaker_id.trim();
            if sid.is_empty() {
                return None;
            }
            rt.config.dialogue_ext.portraits.iter().find_map(|p| {
                if p.speakers.iter().any(|s| s.trim().eq_ignore_ascii_case(sid))
                    && !p.asset.trim().is_empty()
                {
                    Some((p.asset.trim().to_string(), p.crop_ltrb))
                } else {
                    None
                }
            })
        });

    if let Some((asset, crop_opt)) = portrait_spec {
        let gif_tex = rt.resolve_tex(&asset);
        if let Some([l, t, r, b]) = crop_opt {
            let bounds_w = (r - l).max(1.0);
            let bounds_h = (b - t).max(1.0);
            let scale =
                ((avatar_rect[2] * 0.96) / bounds_w).min((avatar_rect[3] * 0.96) / bounds_h);
            let draw_w = 1000.0 * scale;
            let draw_h = 1000.0 * scale;
            let crop_cx = (l + r) * 0.5 * scale;
            let crop_cy = (t + b) * 0.5 * scale;
            let draw_x = avatar_rect[0] + avatar_rect[2] * 0.5 - crop_cx;
            let draw_y = avatar_rect[1] + avatar_rect[3] * 0.5 - crop_cy;
            push_pixel_image(cmds, [draw_x, draw_y, draw_w, draw_h], gif_tex, 1.0);
        } else {
            push_pixel_image(cmds, avatar_rect, gif_tex, 1.0);
        }
        cmds.push(UiDrawCommand::PopClip);
        return;
    }

    // 3. 主角表情头像（支持配置驱动行中跨字符切表情 + VM active_player_avatar）
    let dlg_cfg = &rt.config.dialogue_ext;
    let is_protag = ext.is_some_and(|e| e.is_protagonist_speaking)
        || (!state.dialogue.speaker.trim().is_empty()
            && dlg_cfg
                .protagonist_speaker_id
                .as_deref()
                .is_some_and(|id| state.dialogue.speaker_id.trim().eq_ignore_ascii_case(id.trim())));

    if is_protag {
        let triggers = ext
            .map(|e| e.midline_switch_trigger_chars.as_slice())
            .unwrap_or(&[]);
        let asset_path = if let Some(mid_expr) = find_midline_switch_expr(
            dlg_cfg,
            &state.dialogue.dialogue_tags,
            &state.dialogue.full_text,
            &state.dialogue.text,
            triggers,
        ) {
            Some(format_protagonist_avatar_path(dlg_cfg, &mid_expr))
        } else if let Some(vm_avatar) = ext
            .and_then(|e| e.active_player_avatar.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(vm_avatar.to_string())
        } else {
            resolve_protagonist_avatar_expr(
                dlg_cfg,
                &state.dialogue.dialogue_tags,
                state.dialogue.protagonist_expression.as_deref(),
                &state.dialogue.full_text,
                &state.dialogue.text,
                triggers,
            )
            .map(|expr| format_protagonist_avatar_path(dlg_cfg, &expr))
        };
        if let Some(path) = asset_path {
            let p_tex = rt.resolve_tex(&path);
            push_pixel_image(cmds, avatar_rect, p_tex, 1.0);
            cmds.push(UiDrawCommand::PopClip);
            return;
        }
    }

    // 4. 旁白 / 其他角色回退：优先 VM active_player_avatar，再读 config.dialogue_ext.narrator_avatar
    let fallback_avatar = ext
        .and_then(|e| e.active_player_avatar.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            dlg_cfg
                .narrator_avatar
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("gui/player/narrator.png")
        .to_string();
    let narr_tex = rt.resolve_tex(&fallback_avatar);
    push_pixel_image(cmds, avatar_rect, narr_tex, 1.0);
    cmds.push(UiDrawCommand::PopClip);
}

fn draw_dialogue_body(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    lang: UiLang,
    fade_alpha: f32,
    interactive: bool,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let pal = rt.palette;
    let dlg_font = rt.dialogue_font_stack(lang);
    let mode = state.dialogue.playback_mode.as_str();
    let is_knowledge = mode == "knowledge_notice"
        || state
            .dialogue
            .dialogue_tags
            .iter()
            .any(|t| t.eq_ignore_ascii_case("knowledge_notice"));
    let body_color = with_alpha(
        if is_knowledge {
            pal.dialogue_knowledge
        } else {
            pal.dialogue_body
        },
        fade_alpha,
    );
    let body_shadows = [
        TextShadowSpec::glow(with_alpha(pal.dialogue_glow_inner, 0.22), 2.6, 0.0),
        TextShadowSpec::glow(with_alpha(pal.dialogue_glow_outer, 0.11), 4.6, 0.0),
    ];

    let vp = dialogue_text_viewport_rect(state);
    let base_font_size = 7.0 * DIALOGUE_GRID_SCALE; // 42.0px
    let letter_spacing = 0.65;
    let ctc_size = 4.6 * DIALOGUE_GRID_SCALE; // 固定基准 CTC 尺寸 27.6px (720p 下 15×16px)

    // A. cinematic_auto / cinematic_manual：字号 ×1.35，垂直微调 +15px，
    //    句尾 `▼` 独立按固定基准 ctc_size 绘制，严禁随大字放大 2 倍！
    if matches!(mode, "cinematic_auto" | "cinematic_manual") {
        let display = state.dialogue.text.as_str();
        let text_rect = [vp[0], vp[1] + 15.0, vp[2], (vp[3] - 15.0).max(40.0)];
        cmds.push(UiDrawCommand::PushClip(vp));
        let metrics = push_pixel_text_styled(
            cmds,
            &mut rt.text,
            display,
            text_rect,
            &dlg_font,
            base_font_size * 1.35,
            400,
            1.35,
            letter_spacing,
            "left",
            body_color,
            &body_shadows,
            false,
            false,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
        if mode == "cinematic_manual" && state.dialogue.typewriter_done && !display.is_empty() {
            if let Some([cx, cy, ch]) = metrics.last_caret {
                let phase = (rt.clock / 0.62) % 2.0;
                let ping_pong = if phase <= 1.0 { phase } else { 2.0 - phase };
                let ctc_alpha = (1.0 - 0.70 * ease_in_out_cubic(ping_pong)) * fade_alpha;
                let ctc_w = ctc_size * 1.15;
                let ctc_x = (cx + 1.0 * DIALOGUE_GRID_SCALE).min(vp[0] + vp[2] - ctc_w);
                let ctc_y = cy + (ch - ctc_size) * 0.5 + 1.0 * DIALOGUE_GRID_SCALE;
                let ctc_color = with_alpha(
                    if is_knowledge {
                        pal.dialogue_knowledge
                    } else {
                        pal.dialogue_body
                    },
                    ctc_alpha,
                );
                let ctc_glow_scale = ctc_alpha * ctc_alpha;
                let ctc_shadows = [
                    TextShadowSpec::glow(
                        with_alpha(pal.dialogue_glow_inner, 0.22 * ctc_glow_scale),
                        2.6,
                        0.0,
                    ),
                    TextShadowSpec::glow(
                        with_alpha(pal.dialogue_glow_outer, 0.11 * ctc_glow_scale),
                        4.6,
                        0.0,
                    ),
                ];
                push_pixel_text_styled(
                    cmds,
                    &mut rt.text,
                    "▼",
                    [ctc_x, ctc_y, ctc_w, ctc_size],
                    &dlg_font,
                    ctc_size,
                    400,
                    1.0,
                    0.0,
                    "left",
                    ctc_color,
                    &ctc_shadows,
                    true,
                    true,
                    rt.pixel_scale,
                    Some(lang.bcp47()),
                );
            }
        }
        cmds.push(UiDrawCommand::PopClip);
        rt.dialogue.max_scroll = 0.0;
        return;
    }

    // B. dense_fast*：18 次二分搜索让整段文本+▼ 塞进 1122×222 框
    if mode == "dense" || mode.starts_with("dense_fast") {
        let full_probe = format!("{} ▼", state.dialogue.full_text);
        let fit_size = fit_dense_dialogue_font_size(
            &mut rt.text,
            &full_probe,
            vp[2],
            vp[3],
            base_font_size,
            &dlg_font,
            letter_spacing,
            rt.pixel_scale,
            lang.bcp47(),
        );
        let mut display = state.dialogue.text.clone();
        if state.dialogue.typewriter_done && !display.is_empty() {
            display.push_str(" ▼");
        }
        cmds.push(UiDrawCommand::PushClip(vp));
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            &display,
            vp,
            &dlg_font,
            fit_size,
            400,
            1.25,
            letter_spacing,
            "left",
            body_color,
            &body_shadows,
            false,
            false,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
        cmds.push(UiDrawCommand::PopClip);
        rt.dialogue.max_scroll = 0.0;
        return;
    }

    // C. 普通 3 行滚动视口（42px, line_height=1.45 => 60.9px/行, 3 行 = 182.7px）
    let line_h = base_font_size * 1.45; // 60.9px
    let scrollbar_w = 1.0 * DIALOGUE_GRID_SCALE; // 6.0px
    let text_max_w = vp[2] - scrollbar_w - 6.0;

    // 超过 3 行时，即使处于瞬间显示模式也按 200 chars/s 渐进显字滚动，防止错过前文
    let full_metrics = rt.text.measure_pixel_text_wrapped(
        &state.dialogue.text,
        text_max_w,
        &dlg_font,
        base_font_size,
        400,
        line_h,
        letter_spacing,
        rt.pixel_scale,
        Some(lang.bcp47()),
    );
    let shown_text: String = if full_metrics.total_height > vp[3] + 1.0
        && state.dialogue.typewriter_done
        && !state.dialogue.skip_mode
    {
        let total_chars = state.dialogue.text.chars().count();
        if rt.dialogue.auto_scroll_chars < total_chars as f32 {
            rt.dialogue.auto_scroll_chars =
                (rt.dialogue.auto_scroll_chars + 200.0 * rt.last_dt).min(total_chars as f32);
        }
        let take_n = (rt.dialogue.auto_scroll_chars.ceil() as usize).clamp(1, total_chars);
        state.dialogue.text.chars().take(take_n).collect()
    } else {
        rt.dialogue.auto_scroll_chars = state.dialogue.text.chars().count() as f32;
        state.dialogue.text.clone()
    };

    let cur_metrics = rt.text.measure_pixel_text_wrapped(
        &shown_text,
        text_max_w,
        &dlg_font,
        base_font_size,
        400,
        line_h,
        letter_spacing,
        rt.pixel_scale,
        Some(lang.bcp47()),
    );
    let total_h = cur_metrics.total_height;
    let max_scroll = compute_dialogue_max_scroll(total_h, vp[3]);
    let grew = shown_text.chars().count() > rt.dialogue.last_visible_chars;
    rt.dialogue.last_visible_chars = shown_text.chars().count();
    rt.dialogue.content_height = total_h;
    rt.dialogue.viewport_height = vp[3];
    rt.dialogue.max_scroll = max_scroll;
    if grew && !rt.dialogue.dragging_scrollbar {
        // 自动贴底滚动
        rt.dialogue.scroll_offset = max_scroll;
    } else {
        rt.dialogue.scroll_offset = rt.dialogue.scroll_offset.clamp(0.0, max_scroll);
    }

    cmds.push(UiDrawCommand::PushClip(vp));
    let text_rect = [
        vp[0],
        vp[1] + 4.5 - rt.dialogue.scroll_offset,
        text_max_w,
        total_h.max(vp[3]),
    ];
    let metrics = push_pixel_text_styled(
        cmds,
        &mut rt.text,
        &shown_text,
        text_rect,
        &dlg_font,
        base_font_size,
        400,
        line_h,
        letter_spacing,
        "left",
        body_color,
        &body_shadows,
        false,
        false,
        rt.pixel_scale,
        Some(lang.bcp47()),
    );

    // 句尾 CTC 闪烁单倒三角 `▼`（620ms 往复 1.0 ↔ 0.30，带二次衰减柔和光晕）
    if state.dialogue.typewriter_done
        && !shown_text.is_empty()
        && shown_text.chars().count() >= state.dialogue.text.chars().count()
    {
        if let Some([cx, cy, ch]) = metrics.last_caret {
            let phase = (rt.clock / 0.62) % 2.0;
            let ping_pong = if phase <= 1.0 { phase } else { 2.0 - phase };
            let ctc_alpha = (1.0 - 0.70 * ease_in_out_cubic(ping_pong)) * fade_alpha;
            let ctc_size = 4.6 * DIALOGUE_GRID_SCALE; // 27.6px
            let ctc_w = ctc_size * 1.15;
            let ctc_x = (cx + 0.6 * DIALOGUE_GRID_SCALE).min(vp[0] + text_max_w - ctc_w);
            let ctc_y = cy + (ch - ctc_size) * 0.5 + 0.35 * DIALOGUE_GRID_SCALE;
            let ctc_color = with_alpha(
                if is_knowledge {
                    pal.dialogue_knowledge
                } else {
                    pal.dialogue_body
                },
                ctc_alpha,
            );
            let ctc_glow_scale = ctc_alpha * ctc_alpha;
            let ctc_shadows = [
                TextShadowSpec::glow(
                    with_alpha(pal.dialogue_glow_inner, 0.22 * ctc_glow_scale),
                    2.6,
                    0.0,
                ),
                TextShadowSpec::glow(
                    with_alpha(pal.dialogue_glow_outer, 0.11 * ctc_glow_scale),
                    4.6,
                    0.0,
                ),
            ];
            push_pixel_text_styled(
                cmds,
                &mut rt.text,
                "▼",
                [ctc_x, ctc_y, ctc_w, ctc_size],
                &dlg_font,
                ctc_size,
                400,
                1.0,
                0.0,
                "left",
                ctc_color,
                &ctc_shadows,
                true,
                true,
                rt.pixel_scale,
                Some(lang.bcp47()),
            );
        }
    }
    cmds.push(UiDrawCommand::PopClip);

    // 右侧 1 设计像素（6px）简易像素滚动条
    if max_scroll > 0.5 {
        let track_rect = [vp[0] + vp[2] - scrollbar_w, vp[1], scrollbar_w, vp[3]];
        rt.dialogue.scrollbar_track_rect = track_rect;
        push_solid_rect(cmds, track_rect, pal.brand_purple_scroll_bg);

        let thumb_h = ((vp[3] / total_h.max(1.0)) * vp[3]).clamp(24.0, vp[3]);
        let frac = (rt.dialogue.scroll_offset / max_scroll).clamp(0.0, 1.0);
        let thumb_y = track_rect[1] + frac * (vp[3] - thumb_h);
        push_solid_rect(
            cmds,
            [track_rect[0], thumb_y, scrollbar_w, thumb_h],
            pal.brand_purple_scroll,
        );

        if interactive {
            rt.hit_regions.push(PixelHitRegion {
                id: "dlg_scrollbar".into(),
                rect: [
                    track_rect[0] - 6.0,
                    track_rect[1],
                    scrollbar_w + 12.0,
                    track_rect[3],
                ],
                clip: None,
                action: HitAction::DialogueScrollbarTrack { track_rect },
                cursor: PixelCursorKind::Click,
                tooltip: None,
                hover_sound: false,
                enabled: true,
            });
        }
    } else {
        rt.dialogue.scrollbar_track_rect = [0.0; 4];
    }
}

/// 纯函数：计算对话框 3 行滚动视口的最大可滚动像素距离。
pub fn compute_dialogue_max_scroll(content_height: f32, viewport_height: f32) -> f32 {
    (content_height - viewport_height).max(0.0)
}

/// 18 次二分搜索，将密集对白适配至 `max_w × max_h`。
#[allow(clippy::too_many_arguments)]
fn fit_dense_dialogue_font_size(
    text_engine: &mut crate::text::TextEngine,
    text: &str,
    max_w: f32,
    max_h: f32,
    max_font_size: f32,
    font_stack: &str,
    letter_spacing: f32,
    pixel_scale: [f32; 2],
    bcp47: &str,
) -> f32 {
    let mut lo = 10.0f32;
    let mut hi = max_font_size.max(lo);
    let mut best = lo;
    for _ in 0..18 {
        let mid = (lo + hi) * 0.5;
        let m = text_engine.measure_pixel_text_wrapped(
            text,
            max_w,
            font_stack,
            mid,
            400,
            1.25,
            letter_spacing,
            pixel_scale,
            Some(bcp47),
        );
        if m.total_height <= max_h + 0.5 {
            best = mid;
            lo = mid;
        } else {
            hi = mid;
        }
    }
    best
}

#[allow(clippy::too_many_arguments)]
fn draw_dialogue_icon_btn(
    rt: &mut PixelUiRuntime,
    cmds: &mut Vec<UiDrawCommand>,
    id: &str,
    rect: [f32; 4],
    asset_rel: &str,
    action: HitAction,
    tip: Option<&str>,
    enabled: bool,
    interactive: bool,
) {
    let pal = rt.palette;
    let ht = if enabled { rt.hover_t(id) } else { 0.0 };
    let alpha = if enabled { 1.0 } else { 0.38 };
    let glow_col = lerp_rgba(pal.brand_purple_loading, pal.menu_glow_hover, ht);
    let inner_a = 0.25 + ht * 0.20;
    let outer_a = 0.127 + ht * 0.14;
    let tex = rt.resolve_tex(asset_rel);
    push_glowing_pixel_icon(
        cmds,
        rect,
        tex,
        [1.0, 1.0, 1.0, alpha],
        glow_col,
        inner_a,
        outer_a,
        1.0033 + ht * 0.02,
        1.0067 + ht * 0.04,
        Some(false),
    );

    if interactive {
        rt.hit_regions.push(PixelHitRegion {
            id: id.to_string(),
            rect,
            clip: None,
            action,
            cursor: if enabled {
                PixelCursorKind::Click
            } else {
                PixelCursorKind::Default
            },
            tooltip: tip.map(str::to_string),
            hover_sound: enabled,
            enabled,
        });
    }
}

/// 纯函数：根据选项文本行数返回对应按钮贴图路径与 1080p 像素高度。
pub fn branch_button_asset_and_height(lines: usize) -> (&'static str, f32) {
    match lines {
        0 | 1 => ("gui/say/branch_button1.png", 86.21),
        2 => ("gui/say/branch_button2.png", 156.74),
        _ => ("gui/say/branch_button3.png", 227.27),
    }
}

/// 绘制分支选项菜单（按 1–3 行自动选底图、`2/3` 底线避让对话框、支持键盘上下/回车与悬停发光）。
pub(crate) fn draw_branch_choices(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    cmds: &mut Vec<UiDrawCommand>,
) {
    if state.choices.is_empty() {
        return;
    }
    let (logical_w, logical_h) = rt.logical_size();
    let lang = UiLang::from_script_lang(&state.settings.script_language);
    let pal = rt.palette;
    let dlg_font = rt.dialogue_font_stack(lang);
    let interactive = rt.loading.is_none()
        && rt.menu_space.active_tab.is_none()
        && rt.overlays.confirm_dialog.is_none();

    let options_width = (1888.0 * 0.4 * 1.1_f32).clamp(266.0 * 1.1, 1062.0 * 1.1); // 830.72px
    let btn_gap = options_width / 106.0; // 7.837px
    let font_size = (28.0 * 1.2 * 1.1_f32).clamp(4.0, 42.0); // 36.96px
    let text_max_w = (options_width - 30.8).max(80.0);

    let mut heights: Vec<(&'static str, f32)> = Vec::with_capacity(state.choices.len());
    let mut total_h = 0.0f32;
    for (i, item) in state.choices.iter().enumerate() {
        let m = rt.text.measure_pixel_text_wrapped(
            &item.caption,
            text_max_w,
            &dlg_font,
            font_size,
            400,
            1.15,
            0.1,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
        let (asset, h) = branch_button_asset_and_height(m.line_count.clamp(1, 3));
        heights.push((asset, h));
        total_h += h;
        if i > 0 {
            total_h += btn_gap;
        }
    }

    // 垂直先居中，若底边超过屏高 2/3 (720px) 则整体上移避让对话框
    let bottom_line = logical_h * (2.0 / 3.0); // 720.0
    let mut start_y = (logical_h - total_h) * 0.5;
    if start_y + total_h > bottom_line {
        start_y = (bottom_line - total_h).max(12.0);
    }
    let start_x = (logical_w - options_width) * 0.5;

    let outline_shadows = [TextShadowSpec::outline(pal.choice_outline, 0.7)];
    let mut cur_y = start_y;

    for (idx, (item, (asset_rel, btn_h))) in state.choices.iter().zip(heights.iter()).enumerate() {
        let btn_id = format!("branch_choice_{}", item.index);
        let kb_selected = rt.dialogue.selected_choice == Some(idx);
        let ht = if kb_selected {
            1.0
        } else {
            rt.hover_t(&btn_id)
        };
        let glow_col = lerp_rgba(pal.choice_glow_default, pal.menu_glow_hover, ht);
        let btn_rect = [start_x, cur_y, options_width, *btn_h];
        let tex = rt.resolve_tex(asset_rel);

        push_glowing_pixel_icon(
            cmds,
            btn_rect,
            tex,
            pal.white,
            glow_col,
            0.247 + ht * 0.18,
            0.113 + ht * 0.12,
            1.003 + ht * 0.008,
            1.006 + ht * 0.015,
            Some(false),
        );

        let text_rect = [
            btn_rect[0] + 15.4,
            btn_rect[1] + 4.0,
            text_max_w,
            (*btn_h - 8.0).max(12.0),
        ];
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            &item.caption,
            text_rect,
            &dlg_font,
            font_size,
            400,
            1.15,
            0.1,
            "center",
            pal.choice_text,
            &outline_shadows,
            true,
            false,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );

        if interactive {
            rt.hit_regions.push(PixelHitRegion {
                id: btn_id,
                rect: btn_rect,
                clip: None,
                action: HitAction::BranchChoice(item.index),
                cursor: PixelCursorKind::Click,
                tooltip: None,
                hover_sound: true,
                enabled: true,
            });
        }

        cur_y += *btn_h + btn_gap;
    }
}

/// 绘制播控状态指示器（严格按优先级与 160ms 波浪点动画绘制）。
pub(crate) fn draw_status_indicator(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let active_kind = if rt.dialogue.next_choice_flash_timer > 0.0 {
        Some(("next_choice", "gui/indicator/next_choice.png"))
    } else if rt.dialogue.pause_flash_timer > 0.0 {
        Some(("pause", "gui/indicator/pause.png"))
    } else if state.dialogue.skip_mode {
        Some(("fast_forward", "gui/indicator/fast_forward.png"))
    } else if state.dialogue.auto_mode {
        Some(("auto_play", "gui/indicator/auto_play.png"))
    } else {
        None
    };

    let Some((kind, icon_asset)) = active_kind else {
        return;
    };

    let (_logical_w, logical_h) = rt.logical_size();
    let lang = UiLang::from_script_lang(&state.settings.script_language);
    let pal = rt.palette;
    let body_font = rt.settings_body_font_stack(lang);
    // 1080p 渲染尺寸 234×48（468×96 × 0.5），left 对齐舞台左缘，top = 1080*0.1 - 24 = 84
    let scale = 0.5f32;
    let w = 468.0 * scale; // 234.0
    let h = 96.0 * scale; // 48.0
    let left = rt
        .dialogue
        .stage_frame_rect
        .map(|r| r[0])
        .unwrap_or(0.0);
    let top = logical_h * 0.1 - h * 0.5; // 84.0

    let bg_tex = rt.resolve_tex("gui/indicator/background.png");
    push_pixel_image(cmds, [left, top, w, h], bg_tex, 1.0);

    // 图标：(58, 30, 36, 36) * 0.5 = (29, 15, 18, 18)
    let icon_rect = [
        left + 58.0 * scale,
        top + 30.0 * scale,
        36.0 * scale,
        36.0 * scale,
    ];
    let icon_tex = rt.resolve_tex(icon_asset);
    push_pixel_image(cmds, icon_rect, icon_tex, 1.0);

    // 文案 + 160ms 循环 4 帧波浪点
    let wave_idx = ((rt.clock / 0.16).floor() as usize) % STATUS_WAVE_DOTS.len();
    let label = format!(
        "{} {}",
        status_indicator_label(kind, lang),
        STATUS_WAVE_DOTS[wave_idx]
    );
    let text_rect = [
        left + 118.0 * scale,
        top,
        (468.0 - 118.0 - 48.0) * scale,
        h,
    ];
    let shadows = [
        TextShadowSpec::glow(pal.indicator_glow, 2.5, 0.8),
        TextShadowSpec::outline(pal.indicator_outline, 0.6),
    ];
    push_pixel_text_styled(
        cmds,
        &mut rt.text,
        &label,
        text_rect,
        &body_font,
        34.0 * scale, // 17px
        700,
        1.0,
        0.0,
        "left",
        pal.brand_purple_speaker,
        &shadows,
        true,
        true,
        rt.pixel_scale,
        Some(lang.bcp47()),
    );
}
