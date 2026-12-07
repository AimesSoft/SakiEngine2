//! 画中画舞台外挂 Chrome、320×180×6 像素网格对话框、分支选项菜单与播控状态指示器。

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Mutex, OnceLock};

use saki_assets::DialogueExtConfig;
use saki_renderer::{TextureKey, UiDrawCommand};
use saki_vm::UiState;

use crate::pixel_ui::draw_helpers::{
    HitAction, PixelCursorKind, PixelHitRegion, TextShadowSpec, ease_in_out_cubic, lerp_rgba,
    parse_hex_rgba, push_glowing_pixel_icon, push_glowing_pixel_icon_with_sigmas, push_pixel_image,
    push_pixel_text_styled, push_solid_rect, push_styled_image, with_alpha,
};
use crate::pixel_ui::l10n::{
    STATUS_WAVE_DOTS, TooltipKey, UiLang, format_top_right_status, read_tag_label,
    status_indicator_label, tooltip,
};
use crate::pixel_ui::PixelUiRuntime;

/// 对话框设计画布逻辑宽（`320`）与高（`180`），底条设计高度（`55`）。
pub const DIALOGUE_DESIGN_W: f32 = 320.0;
pub const DIALOGUE_DESIGN_H: f32 = 180.0;
pub const DIALOGUE_STRIP_H: f32 = 55.0;
/// 对话框 1080p 基准设计网格倍率：`320×180 × 6 = 1920×1080`。
pub const DIALOGUE_GRID_SCALE: f32 = 6.0;
/// 对话框 1080p 基准底条贴底起始 Y = `1080 - 330 = 750px`。
pub const DIALOGUE_BAR_TOP: f32 = 750.0;

/// 计算任意逻辑画布尺寸下 `320×180` 像素网格对话框的统一缩放倍率 `min(w/320, h/180)`。
#[inline]
pub fn compute_dialogue_grid_scale(logical_w: f32, logical_h: f32) -> f32 {
    if !logical_w.is_finite() || !logical_h.is_finite() || logical_w <= 0.0 || logical_h <= 0.0 {
        return 0.0;
    }
    (logical_w / DIALOGUE_DESIGN_W).min(logical_h / DIALOGUE_DESIGN_H)
}

/// 将 `320×55` 对话框设计网格坐标按给定原点与倍率映射到逻辑画布绝对坐标。
#[inline]
const fn dialogue_grid_rect_with(
    origin_x: f32,
    origin_y: f32,
    grid_scale: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) -> [f32; 4] {
    [
        origin_x + x * grid_scale,
        origin_y + y * grid_scale,
        w * grid_scale,
        h * grid_scale,
    ]
}

/// 将 `320×55` 对话框设计网格坐标映射到 `1920×1080` 逻辑绝对坐标。
#[inline]
pub const fn dialogue_grid_rect(x: f32, y: f32, w: f32, h: f32) -> [f32; 4] {
    dialogue_grid_rect_with(0.0, DIALOGUE_BAR_TOP, DIALOGUE_GRID_SCALE, x, y, w, h)
}

/// 现行 `320×180` 对话框全部 18 个元素的逻辑画布坐标表（支持 1080p 基准与任意动态比例画布）。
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

    /// 按当前动态逻辑画布尺寸生成贴底、水平居中的像素网格对话框布局（`1920×1080` 下与 `STANDARD` 逐像素一致）。
    pub fn for_canvas(logical_w: f32, logical_h: f32) -> Self {
        let grid_scale = compute_dialogue_grid_scale(logical_w, logical_h);
        let bar_w = DIALOGUE_DESIGN_W * grid_scale;
        let bar_h = DIALOGUE_STRIP_H * grid_scale;
        let origin_x = (logical_w - bar_w) * 0.5;
        let origin_y = logical_h - bar_h;
        let g = |x: f32, y: f32, w: f32, h: f32| {
            dialogue_grid_rect_with(origin_x, origin_y, grid_scale, x, y, w, h)
        };
        Self {
            background: g(73.0, 0.0, 195.0, 50.0),
            avatar: g(25.0, 0.0, 47.0, 50.0),
            line: g(10.0, 0.0, 300.0, 50.0),
            text_viewport_ordinary: g(77.0, 11.0, 187.0, 30.45),
            text_viewport_authored: g(77.0, 11.0, 187.0, 37.0),
            namebox: g(73.0, 0.0, 47.0, 8.0),
            read_tag: g(252.0, 0.0, 16.0, 8.0),
            auto: g(268.0, 0.0, 13.0, 21.0),
            skip: g(282.0, 0.0, 13.0, 21.0),
            pause: g(268.0, 22.0, 27.0, 20.0),
            lock: g(268.0, 43.0, 13.0, 7.0),
            other: g(282.0, 43.0, 13.0, 7.0),
            dontsee: g(12.0, 14.0, 9.0, 7.0),
            quicksave: g(11.0, 27.0, 11.0, 11.0),
            quickload: g(11.0, 39.0, 11.0, 11.0),
            save: g(297.0, 14.0, 12.0, 11.0),
            load: g(297.0, 26.0, 12.0, 11.0),
            settings: g(297.0, 38.0, 12.0, 12.0),
            hidden_line: g(11.0, 49.0, 287.0, 1.0),
            hidden_toggle: g(12.0, 43.0, 9.0, 7.0),
        }
    }
}

/// 计算画中画 `25.5:9` 舞台容器矩形与 `unifiedScale`（1080p 下精确等于 `[75.96, 88.94, 1768.08, 624.03]`）。
pub fn compute_stage_frame_rect(
    canvas_w: f32,
    canvas_h: f32,
    has_top_chrome: bool,
) -> ([f32; 4], f32) {
    let full_w = canvas_w.max(1.0);
    let full_h = canvas_h.max(1.0);
    let screen_scale_x = (full_w / 1920.0).clamp(0.5, 2.0);
    let screen_scale_y = (full_h / 1080.0).clamp(0.5, 2.0);
    let horizontal_padding = 12.0 * screen_scale_x;
    let bottom_padding = 60.0 * screen_scale_y;
    let max_available_width = (full_w - horizontal_padding * 2.0).max(1.0);
    let max_available_height = (full_h - bottom_padding).max(1.0);

    let dialog_base_w = 1252.0_f32;
    let dialog_base_h = 274.0_f32;
    let controls_base_w = 226.0_f32; // max(142, max(74+8+80, 70+8+148))
    let controls_base_h = 316.0_f32; // max(124,130) + 8 + 106 + 8 + max(52,64)
    let controls_overlap = 22.0_f32;
    let group_width_base = (dialog_base_w - controls_overlap + controls_base_w).max(dialog_base_w); // 1456.0

    let desired_scale = (max_available_width * 0.72) / group_width_base;
    let min_scale_by_dialog_w = 320.0 / dialog_base_w;
    let max_scale_by_dialog_w = 700.0 / dialog_base_w;
    let max_scale_by_avail_w = max_available_width / group_width_base;
    let max_scale_by_dialog_h = (max_available_height * 0.32) / dialog_base_h;
    let max_scale_by_controls_h = (max_available_height * 0.26) / controls_base_h;
    let max_allowed_scale = max_scale_by_avail_w.min(max_scale_by_dialog_h.min(max_scale_by_controls_h));

    let mut u_scale = desired_scale.clamp(min_scale_by_dialog_w, max_scale_by_dialog_w);
    if max_allowed_scale.is_finite() && max_allowed_scale > 0.0 {
        u_scale = u_scale.min(max_allowed_scale);
    }
    if !u_scale.is_finite() || u_scale <= 0.0 {
        u_scale = 0.001;
    }
    let ui_scale_mul = 1.5_f32;
    let manual_scale = 1.3 * (dialog_base_h / 262.0) * ui_scale_mul; // 2.03931298
    u_scale *= manual_scale; // 1080p = 1.1401909

    // 精确溢出补偿公式，与原版画中画外挂舞台布局在 16:9 / 16:10 / 5:4 / 超宽屏完全一致
    let dialog_width = dialog_base_w * u_scale;
    let group_width = group_width_base * u_scale;
    let group_left = (max_available_width - group_width) * 0.5;
    let dialog_right = group_left + dialog_width;
    let desired_settings_right = dialog_right + 340.0 * u_scale;

    let inset_width_factor = ((full_w - 960.0) / (1920.0 - 960.0)).clamp(0.0, 1.0);
    let action_col_right_inset = 60.0 * inset_width_factor;
    let desired_settings_right_limit =
        (full_w - action_col_right_inset - horizontal_padding).clamp(0.0, max_available_width);
    let settings_overflow_right = (desired_settings_right - desired_settings_right_limit).max(0.0);

    let base_frame_w = 1700.0 * u_scale;
    let scene_frame_h_inset = 60.0 * inset_width_factor;
    let max_frame_w_by_inset = (full_w - scene_frame_h_inset * 2.0).max(1.0);
    let desired_by_scale = (base_frame_w - 2.0 * settings_overflow_right).max(1.0);
    let desired_by_inset = (max_frame_w_by_inset - 2.0 * settings_overflow_right).max(1.0);
    let frame_w = desired_by_scale
        .max(desired_by_inset)
        .min(max_frame_w_by_inset);
    let frame_h = frame_w / (25.5 / 9.0);
    let frame_left = (full_w - frame_w) * 0.5;

    let scene_top_outside = if has_top_chrome {
        (52.0 * u_scale).clamp(1.0, frame_h) - 4.0 * u_scale
    } else {
        0.0
    };
    let bottom_line_h = (14.0 * u_scale).clamp(1.0 * ui_scale_mul, 48.0 * ui_scale_mul);
    let bottom_line_outside = 6.0 * u_scale + bottom_line_h;

    let is_portrait = full_h > full_w;
    let desired_frame_top = if is_portrait {
        (full_h - frame_h) * 0.5
    } else {
        let top_inset_factor = (full_h / 1080.0).clamp(0.0, 1.0);
        let scene_frame_top_inset = 30.0 * u_scale * top_inset_factor;
        scene_frame_top_inset + scene_top_outside
    };
    let min_frame_top = scene_top_outside;
    let max_frame_top = full_h - frame_h - bottom_line_outside;
    let mut frame_top = desired_frame_top;
    if frame_top > max_frame_top {
        frame_top = max_frame_top;
    }
    if frame_top < min_frame_top {
        frame_top = min_frame_top;
    }

    ([frame_left, frame_top, frame_w, frame_h], u_scale)
}

/// 返回指定逻辑画布尺寸下的对白正文裁剪视口矩形。
pub fn dialogue_text_viewport_rect_for_canvas(
    state: &UiState,
    logical_w: f32,
    logical_h: f32,
) -> [f32; 4] {
    let layout = DialogueLayout1080p::for_canvas(logical_w, logical_h);
    if is_authored_playback(&state.dialogue.playback_mode) {
        layout.text_viewport_authored
    } else {
        layout.text_viewport_ordinary
    }
}

/// 返回 1080p 基准对白正文裁剪视口矩形（普通 3 行模式 `182.7px`，特殊演出模式 `222px`）。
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

    // 1. 舞台边框（主渲染路径交由 saki_renderer 绘在舞台背景与破框立绘之间；
    //    当舞台已存在背景图时对齐 Flutter `DecoratedBox(position: background)` 被不透明背景覆盖的效果，绝不绘制前景白边）
    let has_stage_bg = !state.video_playing
        && state
            .extended
            .as_ref()
            .is_some_and(|ext| ext.should_use_stage_viewport());
    if draw_border && !has_stage_bg {
        let bw = (2.0 * u_scale)
            .clamp(1.5, 6.0)
            .min(frame_rect[2] * 0.5)
            .min(frame_rect[3] * 0.5);
        if bw > 0.0 && pal.stage_border[3] > 0.001 {
            let [sx, sy, sw, sh] = frame_rect;
            let inner_h = (sh - 2.0 * bw).max(0.0);
            let strips = [
                [sx, sy, sw, bw],
                [sx, sy + sh - bw, sw, bw],
                [sx, sy + bw, bw, inner_h],
                [sx + sw - bw, sy + bw, bw, inner_h],
            ];
            for strip in strips {
                push_solid_rect(cmds, strip, pal.stage_border);
            }
        }
    }

    let hud_h = 52.0 * u_scale; // 59.29px
    let hud_top = frame_rect[1] - 48.0 * u_scale;
    let hud_font_size = (hud_h * 0.7).clamp(6.0, 54.0); // 41.50px
    let hud_shadows = [
        TextShadowSpec::glow(pal.scene_hud_glow, 4.0, 0.0),
        TextShadowSpec::glow(pal.scene_hud_glow, 8.0, 0.0),
    ];

    // 2. 左上角地点徽标（图标 gui/say/pos.png + VM 解析后的 location_display_text）
    let loc_text: Option<&str> = state.extended.as_ref().and_then(|ext| {
        ext.location_display_text
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                ext.location_key
                    .as_deref()
                    .filter(|s| !s.trim().is_empty() && !s.trim().starts_with('#'))
            })
    });

    if let Some(loc) = loc_text {
        let pos_left = frame_rect[0] - 3.0 * u_scale;
        let icon_h = 44.0 * u_scale;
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

        let text_left = pos_left + icon_w;
        let max_loc_w = frame_rect[2] * 0.44;
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            loc,
            [text_left, hud_top, max_loc_w, hud_h],
            &hud_font,
            hud_font_size,
            400,
            1.0,
            0.0,
            "left",
            pal.scene_hud_text,
            &hud_shadows,
            true,
            true,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
    }

    // 3. 右上角状态 HUD（数字与 `%`/`％` 单独用 hud_number 字体栈与强调色，与中文同字号）
    let status_text: Cow<'_, str> = state
        .extended
        .as_ref()
        .map(|ext| {
            if !ext.status_display_text.trim().is_empty() {
                Cow::Borrowed(ext.status_display_text.as_str())
            } else {
                Cow::Owned(format_top_right_status(
                    &rt.config.hud,
                    ext.remaining_days,
                    ext.progress_percent,
                    lang,
                ))
            }
        })
        .unwrap_or_else(|| {
            Cow::Owned(format_top_right_status(&rt.config.hud, None, None, lang))
        });

    if !status_text.is_empty() {
        let runs = split_status_number_run_slices(&status_text);
        let mut widths = Vec::with_capacity(runs.len());
        let mut total_w = 0.0f32;
        for &(seg, is_num) in &runs {
            let stack = if is_num {
                num_font.as_str()
            } else {
                hud_font.as_str()
            };
            let m = rt.text.measure_pixel_text_wrapped(
                seg,
                f32::INFINITY,
                stack,
                hud_font_size,
                400,
                1.0,
                0.0,
                rt.pixel_scale,
                Some(lang.bcp47()),
            );
            widths.push(m.max_line_width);
            total_w += m.max_line_width;
        }
        let max_status_w = frame_rect[2] * 0.52;
        let right_edge = frame_rect[0] + frame_rect[2] + 3.0 * u_scale;
        let mut cur_x = right_edge - total_w.min(max_status_w);

        for (&(seg, is_num), &seg_w) in runs.iter().zip(widths.iter()) {
            let (stack, color) = if is_num {
                (num_font.as_str(), pal.brand_purple_scroll)
            } else {
                (hud_font.as_str(), pal.scene_hud_text)
            };
            push_pixel_text_styled(
                cmds,
                &mut rt.text,
                seg,
                [cur_x, hud_top, seg_w + 10.0, hud_h],
                stack,
                hud_font_size,
                400,
                1.0,
                0.0,
                "left",
                color,
                &hud_shadows[..],
                true,
                true,
                rt.pixel_scale,
                Some(lang.bcp47()),
            );
            cur_x += seg_w;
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

/// 零分配切分右上角状态文案为半角/全角数字及 `%`/`％` 切片与普通文字切片。
fn split_status_number_run_slices(text: &str) -> Vec<(&str, bool)> {
    let mut runs: Vec<(&str, bool)> = Vec::new();
    let mut start_byte = 0usize;
    let mut cur_is_num: Option<bool> = None;
    for (byte_idx, ch) in text.char_indices() {
        let is_num = ch.is_ascii_digit() || matches!(ch, '０'..='９' | '%' | '％');
        match cur_is_num {
            Some(prev) if prev == is_num => {}
            Some(prev) => {
                runs.push((&text[start_byte..byte_idx], prev));
                start_byte = byte_idx;
                cur_is_num = Some(is_num);
            }
            None => {
                start_byte = byte_idx;
                cur_is_num = Some(is_num);
            }
        }
    }
    if let Some(prev) = cur_is_num {
        runs.push((&text[start_byte..], prev));
    }
    runs
}

/// 将右上角状态文案按半角/全角数字及 `%`/`％` 与普通文字拆分为渲染段。
pub fn split_status_number_runs(text: &str) -> Vec<(String, bool)> {
    split_status_number_run_slices(text)
        .into_iter()
        .map(|(s, is_num)| (s.to_string(), is_num))
        .collect()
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

/// 绘制 `320×180` 动态像素网格对话框（含 18 个元素、3 行滚动视口、CTC 与 11 颗功能键）。
pub(crate) fn draw_dialogue_box(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let (logical_w, logical_h) = rt.logical_size();
    let grid_scale = compute_dialogue_grid_scale(logical_w, logical_h);
    if !grid_scale.is_finite() || grid_scale <= 0.0 {
        return;
    }
    let layout = DialogueLayout1080p::for_canvas(logical_w, logical_h);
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

    // 隐藏态：仅绘制底部细线、左下恢复按钮与（缩放时的）左上角倍率角标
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
        draw_hidden_ui_zoom_indicator(rt, cmds, logical_w, logical_h, &dlg_font);
        return;
    }
    if rt.zoom_indicator_t > 0.005 {
        draw_hidden_ui_zoom_indicator(rt, cmds, logical_w, logical_h, &dlg_font);
    }

    // 换句淡入（260ms easeInOut）与滚动状态重置（零分配比对，仅真正换句时才构造 key）
    let same_dialogue = rt
        .dialogue
        .last_text_key
        .strip_prefix(state.dialogue.speaker_id.as_str())
        .and_then(|s| s.strip_prefix("::"))
        .and_then(|s| s.strip_prefix(state.dialogue.speaker.as_str()))
        .and_then(|s| s.strip_prefix("::"))
        == Some(state.dialogue.full_text.as_str());
    if !same_dialogue {
        rt.dialogue.last_text_key.clear();
        rt.dialogue.last_text_key.reserve(
            state.dialogue.speaker_id.len()
                + state.dialogue.speaker.len()
                + state.dialogue.full_text.len()
                + 4,
        );
        rt.dialogue.last_text_key.push_str(&state.dialogue.speaker_id);
        rt.dialogue.last_text_key.push_str("::");
        rt.dialogue.last_text_key.push_str(&state.dialogue.speaker);
        rt.dialogue.last_text_key.push_str("::");
        rt.dialogue.last_text_key.push_str(&state.dialogue.full_text);
        rt.dialogue.fade_in_elapsed = if state.dialogue.skip_mode { 0.26 } else { 0.0 };
        rt.dialogue.scroll_offset = 0.0;
        rt.dialogue.max_scroll = 0.0;
        rt.dialogue.auto_scroll_chars = 0.0;
        rt.dialogue.last_visible_chars = 0;
    } else if state.dialogue.skip_mode {
        rt.dialogue.fade_in_elapsed = 0.26;
    } else {
        rt.dialogue.fade_in_elapsed = (rt.dialogue.fade_in_elapsed + rt.last_dt).min(0.26);
    }
    let body_fade = if state.dialogue.skip_mode {
        1.0
    } else {
        ease_in_out_cubic((rt.dialogue.fade_in_elapsed / 0.26).clamp(0.0, 1.0))
    };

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

        let speaker_font_size = 5.6 * grid_scale; // 1080p: 33.6px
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
            0.016 * grid_scale,
            "center",
            nb_color,
            &[],
            true,
            true,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
    }

    // 5. 已读徽标 read_tag（严格原框居中）
    if state.dialogue.is_read {
        let rt_tex = rt.resolve_tex("gui/say/read_tag.png");
        push_pixel_image(cmds, layout.read_tag, rt_tex, 1.0);
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            read_tag_label(lang),
            layout.read_tag,
            &dlg_font,
            4.0 * grid_scale, // 1080p: 24px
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
    draw_dialogue_body(rt, state, lang, layout, grid_scale, body_fade, interactive, cmds);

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

    // 播控区 5 颗（auto/skip/pause/other 受锁定控制；快进/自动播放激活时点亮按钮发光态）
    draw_dialogue_icon_btn_stateful(
        rt,
        cmds,
        "dlg_auto",
        layout.auto,
        "gui/say/auto.png",
        HitAction::DialogueFastForward,
        Some(tooltip(TooltipKey::FastForward, lang)),
        !locked,
        state.dialogue.skip_mode,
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
    draw_dialogue_icon_btn_stateful(
        rt,
        cmds,
        "dlg_pause",
        layout.pause,
        pause_asset,
        HitAction::DialogueToggleAuto,
        Some(tooltip(TooltipKey::AutoPlay, lang)),
        !locked,
        state.dialogue.auto_mode,
        interactive,
    );
    let (lock_asset, lock_tip) = if locked {
        ("gui/say/lock.png", TooltipKey::Unlock)
    } else {
        ("gui/say/unlock.png", TooltipKey::Lock)
    };
    draw_dialogue_icon_btn(
        rt,
        cmds,
        "dlg_lock",
        layout.lock,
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

fn image_dim_cache() -> &'static Mutex<HashMap<String, Option<(u32, u32)>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<(u32, u32)>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn parse_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG: 8-byte signature + IHDR chunk (width/height at bytes 16..24)
    if bytes.len() >= 24 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // GIF: GIF87a / GIF89a
    if bytes.len() >= 10 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // WebP: RIFF....WEBP (VP8X / VP8 / VP8L)
    if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        match &bytes[12..16] {
            b"VP8X" => {
                let w = 1
                    + (bytes[24] as u32
                        | ((bytes[25] as u32) << 8)
                        | ((bytes[26] as u32) << 16));
                let h = 1
                    + (bytes[27] as u32
                        | ((bytes[28] as u32) << 8)
                        | ((bytes[29] as u32) << 16));
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            b"VP8 " if bytes[23..26] == [0x9d, 0x01, 0x2a] => {
                let w = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF) as u32;
                let h = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF) as u32;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            b"VP8L" if bytes[20] == 0x2f => {
                let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
                let w = (bits & 0x3FFF) + 1;
                let h = ((bits >> 14) & 0x3FFF) + 1;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            _ => {}
        }
    }
    // JPEG: scan SOF markers
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 1 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            while i < bytes.len() && bytes[i] == 0xFF {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
                continue;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            if matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            ) && seg_len >= 7
            {
                let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
                let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            i += seg_len;
        }
    }
    None
}

fn read_header_dimensions_from_file(path: &std::path::Path) -> Option<(u32, u32)> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 64];
    let n = file.read(&mut buf).ok()?;
    if let Some(dims) = parse_image_dimensions(&buf[..n]) {
        return Some(dims);
    }
    // JPEG 等含大头信息格式补充读取前 64KB
    if n >= 2 && buf[0] == 0xFF && buf[1] == 0xD8 {
        let mut full = Vec::with_capacity(65536);
        full.extend_from_slice(&buf[..n]);
        let mut rest = vec![0u8; 65536usize.saturating_sub(n)];
        if let Ok(m) = file.read(&mut rest) {
            full.extend_from_slice(&rest[..m]);
        }
        return parse_image_dimensions(&full);
    }
    None
}

pub(crate) fn probe_texture_aspect(rt: &PixelUiRuntime, tex: &TextureKey) -> Option<f32> {
    let cache_key = match tex {
        TextureKey::FilePath(p) => format!("file:{p}"),
        TextureKey::Asset(a) | TextureKey::AssetThumb { path: a, .. } => {
            format!("asset:{}:{a}", rt.project_root.to_string_lossy())
        }
        TextureKey::GlyphAtlas | TextureKey::Named(_) => return None,
    };
    if let Ok(guard) = image_dim_cache().lock() {
        if let Some(cached) = guard.get(&cache_key) {
            return cached.map(|(w, h)| w as f32 / (h as f32).max(1.0));
        }
    }
    let dims = match tex {
        TextureKey::FilePath(path) => read_header_dimensions_from_file(std::path::Path::new(path)),
        TextureKey::Asset(logical) | TextureKey::AssetThumb { path: logical, .. } => {
            rt.asset_store.as_ref().and_then(|store| {
                if let Some(disk_path) = store.resolve_disk_path(logical) {
                    read_header_dimensions_from_file(&disk_path)
                } else {
                    store
                        .read_bytes(logical)
                        .ok()
                        .and_then(|bytes| parse_image_dimensions(&bytes))
                }
            })
        }
        TextureKey::GlyphAtlas | TextureKey::Named(_) => None,
    };
    if let Ok(mut guard) = image_dim_cache().lock() {
        guard.insert(cache_key, dims);
    }
    dims.map(|(w, h)| w as f32 / (h as f32).max(1.0))
}

/// 按 `BoxFit.cover + Alignment.topCenter` 在已裁剪的 `avatar_rect` 内绘制非 GIF 头像，避免横向压扁。
fn draw_avatar_cover_top_center(
    rt: &PixelUiRuntime,
    avatar_rect: [f32; 4],
    tex: TextureKey,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let aspect = probe_texture_aspect(rt, &tex).unwrap_or(246.0 / 253.0);
    let [rx, ry, rw, rh] = avatar_rect;
    let box_aspect = (rw / rh.max(1.0)).max(0.01);
    let (draw_w, draw_h) = if aspect >= box_aspect {
        (rh * aspect, rh)
    } else {
        (rw, rw / aspect.max(0.01))
    };
    let draw_x = rx + (rw - draw_w) * 0.5;
    let draw_y = ry;
    push_pixel_image(cmds, [draw_x, draw_y, draw_w, draw_h], tex, 1.0);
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
        draw_avatar_cover_top_center(rt, avatar_rect, p_tex, cmds);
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
        } else if asset.to_ascii_lowercase().ends_with(".gif") {
            push_pixel_image(cmds, avatar_rect, gif_tex, 1.0);
        } else {
            draw_avatar_cover_top_center(rt, avatar_rect, gif_tex, cmds);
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
            if path.to_ascii_lowercase().ends_with(".gif") {
                push_pixel_image(cmds, avatar_rect, p_tex, 1.0);
            } else {
                draw_avatar_cover_top_center(rt, avatar_rect, p_tex, cmds);
            }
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
    if fallback_avatar.to_ascii_lowercase().ends_with(".gif") {
        push_pixel_image(cmds, avatar_rect, narr_tex, 1.0);
    } else {
        draw_avatar_cover_top_center(rt, avatar_rect, narr_tex, cmds);
    }
    cmds.push(UiDrawCommand::PopClip);
}

#[allow(clippy::too_many_arguments)]
fn draw_dialogue_body(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    lang: UiLang,
    layout: DialogueLayout1080p,
    grid_scale: f32,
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
    let scale_ratio = (grid_scale / DIALOGUE_GRID_SCALE).max(0.1);
    let body_shadows = [
        TextShadowSpec::glow(
            with_alpha(pal.dialogue_glow_inner, fade_alpha),
            3.0 * scale_ratio,
            0.0,
        ),
        TextShadowSpec::glow(
            with_alpha(pal.dialogue_glow_outer, fade_alpha),
            7.0 * scale_ratio,
            0.0,
        ),
    ];

    let vp = if is_authored_playback(mode) {
        layout.text_viewport_authored
    } else {
        layout.text_viewport_ordinary
    };
    let base_font_size = 7.0 * grid_scale; // 1080p: 42.0px
    let letter_spacing = 0.025 * grid_scale; // 1080p: 0.15px
    // 快进模式下绕过逐字打字机进度：首帧即完整显示整句对话正文，杜绝快进期间对话区空白
    let effective_text: &str = if state.dialogue.skip_mode && !state.dialogue.full_text.is_empty() {
        state.dialogue.full_text.as_str()
    } else {
        state.dialogue.text.as_str()
    };
    let effective_done = state.dialogue.typewriter_done || state.dialogue.skip_mode;

    // A. cinematic_auto / cinematic_manual：字号 ×1.35，line_height = 1.45，
    //    cinematic_manual 句尾附加行内静态 ` ▾`（U+25BE，不闪烁）
    if matches!(mode, "cinematic_auto" | "cinematic_manual") {
        let display: Cow<'_, str> =
            if mode == "cinematic_manual" && effective_done && !effective_text.is_empty() {
                Cow::Owned(format!("{effective_text} \u{25BE}"))
            } else {
                Cow::Borrowed(effective_text)
            };
        cmds.push(UiDrawCommand::PushClip(vp));
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            &display,
            vp,
            &dlg_font,
            base_font_size * 1.35,
            400,
            1.45,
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

    // B. dense_fast*：18 次二分搜索让整段文本 + 行内静态 ` ▾` 塞进视口框
    if mode == "dense" || mode.starts_with("dense_fast") {
        let full_probe = format!("{} \u{25BE}", state.dialogue.full_text);
        let min_fit_size = (10.0 * scale_ratio).max(4.0);
        let fit_size = fit_dense_dialogue_font_size(
            &mut rt.text,
            &full_probe,
            vp[2],
            vp[3],
            min_fit_size,
            base_font_size,
            &dlg_font,
            letter_spacing,
            rt.pixel_scale,
            lang.bcp47(),
        );
        let display: Cow<'_, str> = if effective_done && !effective_text.is_empty() {
            Cow::Owned(format!("{effective_text} \u{25BE}"))
        } else {
            Cow::Borrowed(effective_text)
        };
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

    // C. 普通 3 行滚动视口（1080p: 42px, line_height=1.45 => 60.9px/行, 3 行 = 182.7px）
    let line_h = base_font_size * 1.45;
    let scrollbar_w = 1.0 * grid_scale; // 1080p: 6.0px
    let scrollbar_gap = 2.0 * grid_scale; // 1080p: 12.0px
    let text_max_w = (vp[2] - scrollbar_w - scrollbar_gap).max(16.0);

    // 超过 3 行时，即使处于瞬间显示模式也按 200 chars/s 渐进显字滚动，防止错过前文（快进模式直接全量显示）
    let full_metrics = rt.text.measure_pixel_text_wrapped(
        effective_text,
        text_max_w,
        &dlg_font,
        base_font_size,
        400,
        line_h,
        letter_spacing,
        rt.pixel_scale,
        Some(lang.bcp47()),
    );
    let total_chars = effective_text.chars().count();
    let (shown_text, shown_chars): (&str, usize) = if full_metrics.total_height > vp[3] + 1.0
        && effective_done
        && !state.dialogue.skip_mode
    {
        if rt.dialogue.auto_scroll_chars < total_chars as f32 {
            rt.dialogue.auto_scroll_chars =
                (rt.dialogue.auto_scroll_chars + 200.0 * rt.last_dt).min(total_chars as f32);
        }
        let take_n = (rt.dialogue.auto_scroll_chars.ceil() as usize).clamp(1, total_chars);
        if take_n >= total_chars {
            (effective_text, total_chars)
        } else {
            let end_byte = effective_text
                .char_indices()
                .nth(take_n)
                .map(|(i, _)| i)
                .unwrap_or(effective_text.len());
            (&effective_text[..end_byte], take_n)
        }
    } else {
        rt.dialogue.auto_scroll_chars = total_chars as f32;
        (effective_text, total_chars)
    };

    let cur_metrics = if shown_text.len() == effective_text.len() {
        full_metrics
    } else {
        rt.text.measure_pixel_text_wrapped(
            shown_text,
            text_max_w,
            &dlg_font,
            base_font_size,
            400,
            line_h,
            letter_spacing,
            rt.pixel_scale,
            Some(lang.bcp47()),
        )
    };
    let total_h = cur_metrics.total_height;
    let max_scroll = compute_dialogue_max_scroll(total_h, vp[3]);
    let grew = shown_chars > rt.dialogue.last_visible_chars;
    rt.dialogue.last_visible_chars = shown_chars;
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
        vp[1] - rt.dialogue.scroll_offset,
        text_max_w,
        total_h.max(vp[3]),
    ];
    let metrics = push_pixel_text_styled(
        cmds,
        &mut rt.text,
        shown_text,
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

    // 句尾 CTC 闪烁贴图 gui/say/ctc.png（按 grid_scale 等比缩放：1080p 下 24.5×29.4px，gapX=1.98, offsetY=1.98）
    if effective_done && !shown_text.is_empty() && shown_chars >= total_chars {
        if let Some([cx, cy, ch]) = metrics.last_caret {
            let phase = (rt.clock / 0.62) % 2.0;
            let ping_pong = if phase <= 1.0 { phase } else { 2.0 - phase };
            let ctc_alpha = (1.0 - (1.0 - 0.18) * ease_in_out_cubic(ping_pong)) * fade_alpha;
            let ctc_w = 24.5_f32 * scale_ratio;
            let ctc_h = 29.4_f32 * scale_ratio;
            let ctc_gap_x = 1.98_f32 * scale_ratio;
            let ctc_offset_y = 1.98_f32 * scale_ratio;
            let ctc_x = (cx + ctc_gap_x).min(vp[0] + text_max_w - ctc_w);
            let ctc_y = cy + (ch - ctc_h) * 0.5 + ctc_offset_y;
            let ctc_tex = rt.resolve_tex("gui/say/ctc.png");
            push_pixel_image(cmds, [ctc_x, ctc_y, ctc_w, ctc_h], ctc_tex, ctc_alpha);
        }
    }
    cmds.push(UiDrawCommand::PopClip);

    // 右侧 1 设计像素（1080p: 6px）简易像素滚动条
    if max_scroll > 0.5 {
        let track_rect = [vp[0] + vp[2] - scrollbar_w, vp[1], scrollbar_w, vp[3]];
        rt.dialogue.scrollbar_track_rect = track_rect;
        push_solid_rect(cmds, track_rect, pal.brand_purple_scroll_bg);

        let min_thumb_h = line_h.min(vp[3]);
        let thumb_h = ((vp[3] / total_h.max(1.0)) * vp[3]).clamp(min_thumb_h, vp[3]);
        let frac = (rt.dialogue.scroll_offset / max_scroll).clamp(0.0, 1.0);
        let thumb_y = track_rect[1] + frac * (vp[3] - thumb_h);
        push_solid_rect(
            cmds,
            [track_rect[0], thumb_y, scrollbar_w, thumb_h],
            pal.brand_purple_scroll,
        );

        if interactive {
            let hit_pad = 1.0 * grid_scale;
            rt.hit_regions.push(PixelHitRegion {
                id: "dlg_scrollbar".into(),
                rect: [
                    track_rect[0] - hit_pad,
                    track_rect[1],
                    scrollbar_w + hit_pad * 2.0,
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
    min_font_size: f32,
    max_font_size: f32,
    font_stack: &str,
    letter_spacing: f32,
    pixel_scale: [f32; 2],
    bcp47: &str,
) -> f32 {
    let mut lo = min_font_size.max(4.0);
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
    draw_dialogue_icon_btn_stateful(
        rt,
        cmds,
        id,
        rect,
        asset_rel,
        action,
        tip,
        enabled,
        false,
        interactive,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_dialogue_icon_btn_stateful(
    rt: &mut PixelUiRuntime,
    cmds: &mut Vec<UiDrawCommand>,
    id: &str,
    rect: [f32; 4],
    asset_rel: &str,
    action: HitAction,
    tip: Option<&str>,
    enabled: bool,
    active: bool,
    interactive: bool,
) {
    let pal = rt.palette;
    let ht = if enabled { rt.hover_t(id) } else { 0.0 };
    let visual_t = if active { ht.max(0.85) } else { ht };
    let glow_col = lerp_rgba(pal.brand_purple_loading, pal.menu_glow_hover, visual_t);
    let inner_a = if active { 0.36_f32 } else { 0.25_f32 };
    let outer_a = if active { 0.18_f32 } else { 0.1267_f32 };
    let inner_scale = 1.0 + 0.01 * (1.0 + 0.3 * visual_t) / 3.0;
    let outer_scale = 1.0 + 0.02 * (1.0 + 0.3 * visual_t) / 3.0;
    let tex = rt.resolve_tex(asset_rel);
    push_glowing_pixel_icon(
        cmds,
        rect,
        tex,
        [1.0, 1.0, 1.0, 1.0],
        glow_col,
        inner_a,
        outer_a,
        inner_scale,
        outer_scale,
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

    let avail_w = (logical_w - 32.0).max(266.0);
    let options_width = (avail_w * 0.4 * 1.1_f32)
        .clamp(266.0 * 1.1, 1062.0 * 1.1)
        .min(avail_w); // 1080p: 830.72px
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

    // 垂直先居中，若底边超过 12 + (logical_h - 24) * 2/3 (716px) 则整体上移避让对话框；超过最大视口高 654.72 时裁剪保护
    let bottom_line = 12.0 + (logical_h - 24.0) * (2.0 / 3.0); // 716.0
    let max_viewport_h = 654.72_f32.min((bottom_line - 12.0).max(80.0));
    let effective_h = total_h.min(max_viewport_h);
    let mut start_y = (logical_h - effective_h) * 0.5;
    if start_y + effective_h > bottom_line {
        start_y = (bottom_line - effective_h).max(12.0);
    }
    let start_x = (logical_w - options_width) * 0.5;
    let clip_rect = if total_h > max_viewport_h {
        Some([0.0, start_y, logical_w, max_viewport_h])
    } else {
        None
    };

    if let Some(clip) = clip_rect {
        cmds.push(UiDrawCommand::PushClip(clip));
    }

    let outline_shadows = [TextShadowSpec::outline(pal.choice_outline, 0.5)];
    let glow_scale = (options_width / 830.72).clamp(0.5, 2.0);
    let mut cur_y = start_y;

    for (idx, (item, (asset_rel, btn_h))) in state.choices.iter().zip(heights.iter()).enumerate() {
        let btn_id = format!("branch_choice_{}", item.index);
        let kb_selected = rt.dialogue.selected_choice == Some(idx);
        let ht = if kb_selected {
            1.0
        } else {
            rt.hover_t(&btn_id)
        };
        let stroke_scale = 1.0 + 0.3 * ht; // 原版 MenheraBranchChoiceMenu._hoverStrokeScale = 1.3
        let glow_col = lerp_rgba(pal.choice_glow_default, pal.menu_glow_hover, ht);
        let btn_rect = [start_x, cur_y, options_width, *btn_h];
        let tex = rt.resolve_tex(asset_rel);
        // 对齐原版双层外发光变色与悬停扩张（默认洋红 #FFE639D7 → 悬停浅粉白 #FFEAD5EA，描边 ×1.3）；
        // 使用显式 sigma（随 stroke_scale 同步放大）并补足浅色悬停态不透明度，避免高 sigma 稀释导致悬停阴影在背景上消失。
        let inner_scale = 1.0 + (0.004 + 0.004 * ht);
        let outer_scale = 1.0 + (0.008 + 0.008 * ht);
        let inner_sigma = 2.0 * stroke_scale * glow_scale;
        let outer_sigma = 4.4 * stroke_scale * glow_scale;
        let inner_alpha = 0.36 + 0.46 * ht;
        let outer_alpha = 0.18 + 0.28 * ht;

        push_glowing_pixel_icon_with_sigmas(
            cmds,
            btn_rect,
            tex,
            pal.white,
            glow_col,
            inner_alpha,
            outer_alpha,
            inner_scale,
            outer_scale,
            inner_sigma,
            outer_sigma,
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
                clip: clip_rect,
                action: HitAction::BranchChoice(item.index),
                cursor: PixelCursorKind::Click,
                tooltip: None,
                hover_sound: true,
                enabled: true,
            });
        }

        cur_y += *btn_h + btn_gap;
    }

    if clip_rect.is_some() {
        cmds.push(UiDrawCommand::PopClip);
    }
}

/// 绘制播控状态指示器（严格按优先级与 160ms 波浪点动画绘制）。
pub(crate) fn draw_status_indicator(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let active_kind = if rt.dialogue.next_choice_flash_timer > 0.0 {
        Some(("next_choice", "gui/indicator/next_choice.png", 32.0_f32 / 36.0))
    } else if rt.dialogue.pause_flash_timer > 0.0 {
        Some(("pause", "gui/indicator/pause.png", 36.0_f32 / 36.0))
    } else if state.dialogue.skip_mode {
        Some(("fast_forward", "gui/indicator/fast_forward.png", 32.0_f32 / 36.0))
    } else if state.dialogue.auto_mode {
        Some(("auto_play", "gui/indicator/auto_play.png", 28.0_f32 / 36.0))
    } else {
        None
    };

    let Some((kind, icon_asset, icon_aspect)) = active_kind else {
        return;
    };

    let (_logical_w, logical_h) = rt.logical_size();
    let lang = UiLang::from_script_lang(&state.settings.script_language);
    let pal = rt.palette;
    let indicator_font = rt.dialogue_font_stack_cjk();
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

    // 图标：在 (29, 15, 18, 18) 盒内按各贴图真实宽高比 BoxFit.contain 居中绘制
    let box_x = left + 58.0 * scale;
    let box_y = top + 30.0 * scale;
    let box_w = 36.0 * scale; // 18.0
    let box_h = 36.0 * scale; // 18.0
    let (icon_w, icon_h) = if icon_aspect >= box_w / box_h {
        (box_w, box_w / icon_aspect)
    } else {
        (box_h * icon_aspect, box_h)
    };
    let icon_rect = [
        box_x + (box_w - icon_w) * 0.5,
        box_y + (box_h - icon_h) * 0.5,
        icon_w,
        icon_h,
    ];
    let icon_tex = rt.resolve_tex(icon_asset);
    push_pixel_image(cmds, icon_rect, icon_tex, 1.0);

    // 文案 + 160ms 循环 4 帧波浪点（无中间空格），FittedBox(scaleDown) 限制最大宽 151.0
    let wave_idx = ((rt.clock / 0.16).floor() as usize) % STATUS_WAVE_DOTS.len();
    let label = format!(
        "{}{}",
        status_indicator_label(kind, lang),
        STATUS_WAVE_DOTS[wave_idx]
    );
    let max_text_w = (468.0 - 118.0 - 48.0) * scale; // 151.0
    let text_rect = [left + 118.0 * scale, top, max_text_w, h];
    let base_font_size = 34.0 * scale; // 17px
    let measured = rt.text.measure_pixel_text_wrapped(
        &label,
        f32::INFINITY,
        &indicator_font,
        base_font_size,
        700,
        1.0,
        0.0,
        rt.pixel_scale,
        Some(lang.bcp47()),
    );
    let font_size = if measured.max_line_width > max_text_w && measured.max_line_width > 1.0 {
        (base_font_size * (max_text_w / measured.max_line_width)).max(8.0)
    } else {
        base_font_size
    };

    // 阴影顺序：先 4 向 #FFECDFF5 硬描边 0.5px，后 #AAECDFF5 blur=2.5 柔和光晕（spread=0.0）
    let shadows = [
        TextShadowSpec::outline(pal.indicator_outline, 0.5),
        TextShadowSpec::glow(pal.indicator_glow, 2.5, 0.0),
    ];
    push_pixel_text_styled(
        cmds,
        &mut rt.text,
        &label,
        text_rect,
        &indicator_font,
        font_size,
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
    // 轻度 0.4px 水平加粗重绘补偿，确保 w700 文案与波浪点清晰锐利不发虚
    push_pixel_text_styled(
        cmds,
        &mut rt.text,
        &label,
        [text_rect[0] + 0.4, text_rect[1], text_rect[2], text_rect[3]],
        &indicator_font,
        font_size,
        700,
        1.0,
        0.0,
        "left",
        pal.brand_purple_speaker,
        &[],
        true,
        true,
        rt.pixel_scale,
        Some(lang.bcp47()),
    );
}

/// 像素 UI 隐藏态舞台缩放左上角倍率角标（纯视觉不注册热区，160ms 平滑进出）。
fn draw_hidden_ui_zoom_indicator(
    rt: &mut PixelUiRuntime,
    cmds: &mut Vec<UiDrawCommand>,
    logical_w: f32,
    logical_h: f32,
    font_stack: &str,
) {
    let t = rt.zoom_indicator_t.clamp(0.0, 1.0);
    if t <= 0.005 {
        return;
    }
    let eased = 1.0 - (1.0 - t).powi(3);
    let alpha = eased;
    let s_ui = (logical_w / 1920.0).min(logical_h / 1080.0).max(0.5);
    let scale = 0.88 + 0.12 * eased + (eased * std::f32::consts::PI).sin() * 0.025 * (1.0 - eased);

    let base_w = 152.0 * s_ui;
    let base_h = 48.0 * s_ui;
    let base_x = 100.0 * s_ui;
    let base_y = 20.0 * s_ui;
    let w = base_w * scale;
    let h = base_h * scale;
    let x = base_x + (base_w - w) * 0.5;
    let y = base_y + (base_h - h) * 0.5;
    let radius = 10.0 * s_ui * scale;

    // 柔和阴影
    cmds.push(UiDrawCommand::Quad {
        rect: [x, y + 4.0 * s_ui * scale, w, h],
        uv: [0.0, 0.0, 1.0, 1.0],
        color: [0.0, 0.0, 0.0, 0.18 * alpha],
        border_color: [0.0; 4],
        border_width: 0.0,
        radius,
        texture: None,
    });
    // 半透明主题胶囊 + 1px 细边框
    cmds.push(UiDrawCommand::Quad {
        rect: [x, y, w, h],
        uv: [0.0, 0.0, 1.0, 1.0],
        color: [0.97, 0.96, 0.94, 0.90 * alpha],
        border_color: [0.28, 0.36, 0.56, 0.30 * alpha],
        border_width: (1.0 * s_ui).max(1.0),
        radius,
        texture: None,
    });

    // 左侧放大镜矢量图标
    let icon_color = [0.14, 0.18, 0.28, 0.88 * alpha];
    let lens_d = 16.0 * s_ui * scale;
    let lens_x = x + 18.0 * s_ui * scale;
    let lens_y = y + (h - lens_d) * 0.5 - 1.5 * s_ui * scale;
    cmds.push(UiDrawCommand::Quad {
        rect: [lens_x, lens_y, lens_d, lens_d],
        uv: [0.0, 0.0, 1.0, 1.0],
        color: [0.0; 4],
        border_color: icon_color,
        border_width: (2.2 * s_ui * scale).max(1.4),
        radius: lens_d * 0.5,
        texture: None,
    });
    let handle_len = 7.5 * s_ui * scale;
    let handle_thick = (2.2 * s_ui * scale).max(1.4);
    cmds.push(UiDrawCommand::RotatedQuad {
        rect: [
            lens_x + lens_d * 0.86,
            lens_y + lens_d * 0.86,
            handle_len,
            handle_thick,
        ],
        uv: [0.0, 0.0, 1.0, 1.0],
        color: icon_color,
        rotation_rad: std::f32::consts::FRAC_PI_4,
        texture: None,
    });

    let zoom_val = if rt.zoom_indicator_last_value.is_finite() && rt.zoom_indicator_last_value > 0.0
    {
        rt.zoom_indicator_last_value
    } else {
        1.0
    };
    let label = format!("{zoom_val:.2}×");
    let text_rect = [
        x + 40.0 * s_ui * scale,
        y,
        w - 48.0 * s_ui * scale,
        h,
    ];
    push_pixel_text_styled(
        cmds,
        &mut rt.text,
        &label,
        text_rect,
        font_stack,
        (21.0 * s_ui * scale).max(11.0),
        600,
        1.1,
        0.4,
        "center",
        [0.14, 0.18, 0.28, 0.96 * alpha],
        &[],
        true,
        true,
        rt.pixel_scale,
        None,
    );
}
