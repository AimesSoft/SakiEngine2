//! 顶栏、ScriptCanvas、全屏文字、倒计时/结局/确认弹窗、FPS、Shift+H 编辑器与像素光标/Tooltip 模块。

use std::f32::consts::{FRAC_PI_2, PI};
use std::path::Path;
use std::sync::OnceLock;

use saki_assets::CanvasPresetConfig;
use saki_renderer::{GlyphQuad, TextureKey, UiDrawCommand};
use saki_vm::{
    FullscreenTextState, ScriptCanvasState, SpecialPopupState, UiCommand, UiState,
};

use crate::pixel_ui::draw_helpers::{
    HitAction, PixelCursorKind, PixelHitRegion, TextShadowSpec, cover_uv_for_16x9, ease_in_cubic,
    ease_out_cubic, palette, parse_hex_rgba, push_bordered_rect,
    push_glowing_pixel_icon_with_sigmas, push_nine_slice_pixel, push_pixel_image,
    push_pixel_image_flip_y, push_pixel_text_styled, push_solid_rect, push_styled_image,
    push_vertical_pixel_stretch, sfx, smoothstep, with_alpha,
};
use crate::pixel_ui::l10n::{UiLang, format_countdown_content, window_title};
use crate::pixel_ui::stage_dialogue::format_protagonist_avatar_path;
use crate::pixel_ui::{
    CLICK_GIF_H_DP, CLICK_GIF_W_DP, CURSOR_TRAIL_LIFETIME_SECS, CURSOR_TRAIL_MAX_ALPHA,
    ConfirmDialogMode, ConfirmTarget, CursorTrailSample, LoadingKind, PIXEL_TOP_BAR_HEIGHT,
    PendingGlitchAction, PixelConfirmState, PixelHostAction, PixelHostInput, PixelUiRuntime,
    ResizeEdge,
};

// ============================================================================
// 1. 顶部自定义无边框像素标题栏（独立输出到 `top_bar_commands`，非全屏 `min=30px` 钳位）
// ============================================================================

/// 绘制无边框自定义顶栏与窗口边缘 8px 缩放热区（非全屏模式显示，按 `bar_h` 等比缩放所有元素）。
pub(crate) fn draw_top_bar(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    host: &PixelHostInput,
    bar_h: f32,
    cmds: &mut Vec<UiDrawCommand>,
) {
    if host.is_fullscreen || bar_h <= 0.5 {
        return;
    }

    let (logical_w, logical_h) = rt.logical_size();
    let pal = rt.palette;
    let scale_ratio = (bar_h / PIXEL_TOP_BAR_HEIGHT).clamp(1.0, 2.0);
    let lang = UiLang::from_script_lang(&state.settings.script_language);

    // 1. 顶栏空白区域拖拽热区先注册（位于 8 向缩放边缘与右侧 3 颗按钮下方，保证边缘与按钮优先命中）
    rt.hit_regions.push(PixelHitRegion {
        id: "topbar_drag".into(),
        rect: [0.0, -bar_h, logical_w, (bar_h - 0.05).max(0.5)],
        clip: None,
        action: HitAction::TopBarDrag,
        cursor: PixelCursorKind::Default,
        tooltip: None,
        hover_sound: false,
        enabled: true,
    });

    // 2. 窗口外缘 8px 缩放热区（高于顶栏拖拽区、低于顶栏 3 颗按钮；顶边位于 -bar_h 与顶栏坐标系对齐）
    register_window_resize_edges(rt, bar_h, logical_w, logical_h);

    // 3. 顶栏像素拉伸背景（gui/windows/bar.png: 1920×39, topCap=20, bottomCap=1）
    let bar_tex = rt.resolve_tex("gui/windows/bar.png");
    push_vertical_pixel_stretch(
        cmds,
        [0.0, 0.0, logical_w, bar_h],
        bar_tex,
        1920.0,
        39.0,
        20.0,
        1.0,
        1.0,
    );

    // 3. 左侧 3 节装饰条 + 标题文本（按 bar_h 等比放大）
    let item_h = (bar_h * 0.72).clamp(16.0, 34.0 * scale_ratio);
    let item_top = (8.0 * scale_ratio).clamp(2.0, 10.0 * scale_ratio);
    let item_gap = 2.0 * scale_ratio;
    let mut cursor_x = 8.0 * scale_ratio;

    // bar1_fill (165×140)
    let w1 = item_h * (165.0 / 140.0);
    let tex_bar1 = rt.resolve_tex("gui/loading_bar/bar1_fill.png");
    push_pixel_image(cmds, [cursor_x, item_top, w1, item_h], tex_bar1, 1.0);
    cursor_x += w1 + item_gap;

    // bar2_fill (195×150, 垂直翻转 scaleY = -1)
    let w2 = item_h * (195.0 / 150.0);
    let tex_bar2 = rt.resolve_tex("gui/loading_bar/bar2_fill.png");
    push_pixel_image_flip_y(cmds, [cursor_x, item_top, w2, item_h], tex_bar2, 1.0);
    cursor_x += w2 + item_gap;

    // bar3_fill (185×150)
    let w3 = item_h * (185.0 / 150.0);
    let tex_bar3 = rt.resolve_tex("gui/loading_bar/bar3_fill.png");
    push_pixel_image(cmds, [cursor_x, item_top, w3, item_h], tex_bar3, 1.0);
    cursor_x += w3 + item_gap * 3.0;

    // 左侧标题文本（从 config.pixel_ui.window_title 与 font_stacks 解析）
    let title = window_title(&rt.config.pixel_ui, lang);
    let title_font = rt.dialogue_font_stack_cjk();
    let title_font_size = 15.0 * scale_ratio;
    let title_rect = [cursor_x, item_top - 3.0 * scale_ratio, 640.0, item_h];
    push_pixel_text_styled(
        cmds,
        &mut rt.text,
        &title,
        title_rect,
        &title_font,
        title_font_size,
        700,
        1.0,
        0.0,
        "left",
        pal.neon_magenta_top,
        &[],
        true,
        true,
        rt.pixel_scale,
        Some(lang.bcp47()),
    );

    // 4. 右侧 3 颗像素窗口控制按钮（buttonGap=35*scale_ratio, rightPadding=20*scale_ratio）
    let btn_h = (bar_h * (27.0 / 39.0)).clamp(18.0, 42.0);
    let btn_w = btn_h * (33.0 / 27.0);
    let btn_gap = 35.0 * scale_ratio;
    let right_pad = 20.0 * scale_ratio;
    let btn_top = (bar_h - btn_h) * 0.5;

    let close_x = logical_w - right_pad - btn_w;
    let max_x = close_x - btn_gap - btn_w;
    let min_x = max_x - btn_gap - btn_w;

    let toggle_icon = if host.is_maximized {
        "gui/windows/windows.png"
    } else {
        "gui/windows/fullscreen.png"
    };

    let buttons: [(&str, f32, &str, HitAction); 3] = [
        (
            "topbar_minimize",
            min_x,
            "gui/windows/minscreen.png",
            HitAction::TopBarMinimize,
        ),
        (
            "topbar_maximize",
            max_x,
            toggle_icon,
            HitAction::TopBarToggleMaximize,
        ),
        (
            "topbar_close",
            close_x,
            "gui/windows/closescreen.png",
            HitAction::TopBarClose,
        ),
    ];

    let bg_tex = rt.resolve_tex("gui/windows/backgrounds.png");
    let glow_sigma_core = (btn_h * 0.06).clamp(0.6 * scale_ratio, 1.6 * scale_ratio);
    let glow_sigma_soft = (btn_h * 0.12).clamp(1.2 * scale_ratio, 3.2 * scale_ratio);
    for (id, bx, icon_rel, action) in buttons {
        let btn_rect = [bx, btn_top, btn_w, btn_h];
        let hover_t = rt.hover_t(id);
        let bg_alpha = 1.0 - 0.08 * hover_t;
        let icon_alpha = 1.0 - 0.05 * hover_t;

        push_pixel_image(cmds, btn_rect, bg_tex.clone(), bg_alpha);

        let icon_rect = [bx + (btn_w - btn_h) * 0.5, btn_top, btn_h, btn_h];
        let icon_tex = rt.resolve_tex(icon_rel);
        push_glowing_pixel_icon_with_sigmas(
            cmds,
            icon_rect,
            icon_tex,
            [1.0, 1.0, 1.0, icon_alpha],
            pal.topbar_btn_glow,
            hover_t,
            hover_t * 0.9,
            1.07,
            1.14,
            glow_sigma_core,
            glow_sigma_soft,
            Some(false),
        );

        let hit_y = btn_top - bar_h;
        let hit_h = btn_h.min((-0.05 - hit_y).max(0.5));
        rt.hit_regions.push(PixelHitRegion {
            id: id.into(),
            rect: [bx, hit_y, btn_w, hit_h],
            clip: None,
            action,
            cursor: PixelCursorKind::Click,
            tooltip: None,
            hover_sound: true,
            enabled: true,
        });
    }
}

fn register_window_resize_edges(
    rt: &mut PixelUiRuntime,
    bar_h: f32,
    logical_w: f32,
    logical_h: f32,
) {
    let e = 8.0f32;
    let c = 14.0f32;
    let w = logical_w;
    let h = logical_h;
    let top_y = -bar_h;
    let total_h = h + bar_h;

    let strips: [(&str, [f32; 4], ResizeEdge); 8] = [
        ("win_resize_n", [c, top_y, w - c * 2.0, e], ResizeEdge::North),
        ("win_resize_s", [c, h - e, w - c * 2.0, e], ResizeEdge::South),
        ("win_resize_w", [0.0, top_y + c, e, total_h - c * 2.0], ResizeEdge::West),
        ("win_resize_e", [w - e, top_y + c, e, total_h - c * 2.0], ResizeEdge::East),
        ("win_resize_nw", [0.0, top_y, c, c], ResizeEdge::NorthWest),
        ("win_resize_ne", [w - c, top_y, c, c], ResizeEdge::NorthEast),
        ("win_resize_sw", [0.0, h - c, c, c], ResizeEdge::SouthWest),
        ("win_resize_se", [w - c, h - c, c, c], ResizeEdge::SouthEast),
    ];

    for (id, rect, edge) in strips {
        rt.hit_regions.push(PixelHitRegion {
            id: id.into(),
            rect,
            clip: None,
            action: HitAction::WindowResizeEdge(edge),
            cursor: PixelCursorKind::from_resize_edge(edge),
            tooltip: None,
            hover_sound: false,
            enabled: true,
        });
    }
}

// ============================================================================
// 2. 配置驱动通用 ScriptCanvas 特效（持续前景层 + 阻塞立绘扫镜层）
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct PixelRainDrop {
    x: f32,
    phase: f32,
    length: usize,
    cycles: f32,
    opacity: f32,
}

/// 确定性种子 `0x5A4B1` 生成 190 条像素雨丝。
fn pixel_rain_drops() -> &'static [PixelRainDrop] {
    static DROPS: OnceLock<Vec<PixelRainDrop>> = OnceLock::new();
    DROPS.get_or_init(|| {
        let mut seed: u64 = 0x5A4B1;
        let next_u32 = |s: &mut u64| -> u32 {
            *s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (*s >> 32) as u32
        };
        let next_f32 = |s: &mut u64| -> f32 {
            (next_u32(s) as f64 / (u32::MAX as f64 + 1.0)) as f32
        };

        let mut drops = Vec::with_capacity(190);
        for _ in 0..190 {
            let depth = next_f32(&mut seed);
            let x = next_f32(&mut seed);
            let phase = next_f32(&mut seed);
            let length = 7 + (next_u32(&mut seed) % 13) as usize; // 7..=19
            let cycles = (3 + (next_u32(&mut seed) % 4)) as f32; // 3..=6
            let opacity = 0.20 + depth * 0.48; // 0.20..=0.68
            drops.push(PixelRainDrop {
                x,
                phase,
                length,
                cycles,
                opacity,
            });
        }
        drops
    })
}

fn active_canvas<'a>(state: &'a UiState) -> Option<&'a ScriptCanvasState> {
    state.extended.as_ref().and_then(|ext| ext.active_canvas.as_ref())
}

fn resolve_canvas_preset<'a>(
    rt: &'a PixelUiRuntime,
    id: &str,
) -> Option<&'a CanvasPresetConfig> {
    let key = id.trim();
    if key.is_empty() {
        return None;
    }
    rt.config
        .script_extensions
        .canvases
        .get(key)
        .or_else(|| {
            rt.config
                .script_extensions
                .canvases
                .iter()
                .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))
                .map(|(_, v)| v)
        })
}

fn is_canvas_blocking(rt: &PixelUiRuntime, canvas: &ScriptCanvasState) -> bool {
    canvas.blocking
        || resolve_canvas_preset(rt, &canvas.id).is_some_and(|p| {
            p.blocking || p.kind.trim().eq_ignore_ascii_case("character_pan")
        })
}

/// Layer 3：持续性 ScriptCanvas（按 `script_extensions.canvases[id].kind` 分发 `pixel_rain` / `vignette_veil`）。
pub(crate) fn draw_persistent_canvas(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let Some(canvas) = active_canvas(state) else {
        return;
    };
    if is_canvas_blocking(rt, canvas) {
        return;
    }

    let (logical_w, logical_h) = rt.logical_size();
    let bounds = rt
        .dialogue
        .stage_frame_rect
        .unwrap_or([0.0, 0.0, logical_w, logical_h]);

    let preset = resolve_canvas_preset(rt, &canvas.id);
    let kind = preset
        .map(|p| p.kind.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty())
        .unwrap_or_else(|| canvas.id.trim().to_ascii_lowercase());

    match kind.as_str() {
        "pixel_rain" => {
            let elapsed = if canvas.elapsed > 0.0 {
                canvas.elapsed
            } else {
                rt.clock
            };
            let cycle = if canvas.duration > 0.0 {
                canvas.duration
            } else if let Some(dur) = preset.map(|p| p.duration_secs).filter(|&d| d > 0.0) {
                dur
            } else {
                4.0
            };
            let progress = ((elapsed / cycle) % 1.0 + 1.0) % 1.0;
            draw_pixel_rain(cmds, bounds, progress);
        }
        "vignette_veil" => {
            draw_vignette_veil(cmds, bounds);
        }
        _ => {}
    }
}

fn draw_pixel_rain(cmds: &mut Vec<UiDrawCommand>, bounds: [f32; 4], progress: f32) {
    let [bx, by, bw, bh] = bounds;
    if bw <= 1.0 || bh <= 1.0 {
        return;
    }

    const PARTICLE_SIZE: f32 = 2.0;
    const BASE_R: f32 = 196.0 / 255.0;
    const BASE_G: f32 = 224.0 / 255.0;
    const BASE_B: f32 = 255.0 / 255.0;

    cmds.push(UiDrawCommand::PushClip(bounds));

    for drop in pixel_rain_drops() {
        let streak_len = drop.length as f32 * PARTICLE_SIZE;
        let travel = bh + streak_len + 96.0;
        let distance = (drop.phase * travel + progress * travel * drop.cycles).rem_euclid(travel);
        let head_y = distance - streak_len - 48.0;
        let base_x = drop.x * (bw + 48.0) - 24.0;
        let color = [BASE_R, BASE_G, BASE_B, drop.opacity];

        let mut p = 0usize;
        while p < drop.length {
            let shift = (p / 4) as f32;
            let seg_end = ((p / 4 + 1) * 4).min(drop.length);
            let seg_count = seg_end - p;
            let local_x = (base_x - shift).floor();
            let local_y = (head_y + p as f32 * PARTICLE_SIZE).floor();
            let seg_h = seg_count as f32 * PARTICLE_SIZE;

            if local_x >= -PARTICLE_SIZE
                && local_x <= bw
                && local_y + seg_h >= 0.0
                && local_y <= bh
            {
                push_solid_rect(cmds, [bx + local_x, by + local_y, PARTICLE_SIZE, seg_h], color);
            }
            p = seg_end;
        }
    }

    cmds.push(UiDrawCommand::PopClip);
}

fn draw_vignette_veil(cmds: &mut Vec<UiDrawCommand>, bounds: [f32; 4]) {
    let [bx, by, bw, bh] = bounds;
    if bw <= 1.0 || bh <= 1.0 {
        return;
    }

    cmds.push(UiDrawCommand::PushClip(bounds));

    // 层 1：全屏暖棕金薄纱 `#18C9A36A`
    push_solid_rect(cmds, bounds, palette::hex_const(0x18C9A36A));

    // 层 2：归一化椭圆柔边渐晕
    cmds.push(UiDrawCommand::RadialGlow {
        rect: [bx, by - bh * 0.05, bw, bh],
        color: palette::hex_const(0x0CE7CFAC),
        power: 1.45,
    });
    cmds.push(UiDrawCommand::Vignette {
        rect: bounds,
        color: palette::hex_const(0x523B2847),
    });

    cmds.push(UiDrawCommand::PopClip);
}

/// Layer 6：阻塞式 ScriptCanvas（按 `script_extensions.canvases[id]` 驱动 `character_pan` 立绘扫镜）。
pub(crate) fn draw_blocking_canvas(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let Some(canvas) = active_canvas(state) else {
        return;
    };
    if !is_canvas_blocking(rt, canvas) {
        return;
    }
    let Some(preset) = resolve_canvas_preset(rt, &canvas.id).cloned() else {
        return;
    };

    let (logical_w, logical_h) = rt.logical_size();
    let duration = if canvas.duration > 0.0 {
        canvas.duration
    } else if preset.duration_secs > 0.0 {
        preset.duration_secs
    } else {
        4.8
    };
    let progress = if canvas.progress > 0.0 {
        canvas.progress.clamp(0.0, 1.0)
    } else {
        (canvas.elapsed / duration).clamp(0.0, 1.0)
    };

    // 播放结束自动提交完成信号
    if progress >= 0.999 || canvas.elapsed >= duration {
        rt.push_vm_cmd(UiCommand::CanvasComplete);
    }

    // 吸收全屏指针事件（点击可跳过/结束阻塞扫镜）
    rt.hit_regions.push(PixelHitRegion {
        id: "blocking_canvas_absorb".into(),
        rect: [0.0, 0.0, logical_w, logical_h],
        clip: None,
        action: HitAction::FullscreenTextAdvance,
        cursor: PixelCursorKind::Default,
        tooltip: None,
        hover_sound: false,
        enabled: true,
    });

    if !preset.kind.trim().eq_ignore_ascii_case("character_pan") || preset.layers.is_empty() {
        return;
    }

    let aspect_ratio = preset.aspect_ratio.filter(|&v| v > 0.01).unwrap_or(0.4);
    let height_factor = preset.height_factor.filter(|&v| v > 0.01).unwrap_or(2.7);
    let start_center_y = preset.start_center_y.unwrap_or(0.2);
    let end_center_y = preset.end_center_y.unwrap_or(1.42);

    let fade_in_end = 0.08f32;
    let pan_end = 0.82f32;
    let opacity = (progress / fade_in_end).clamp(0.0, 1.0);
    let pan_t = (progress / pan_end).clamp(0.0, 1.0);
    let eased_pan = smoothstep(pan_t);

    let center_y_norm = start_center_y + (end_center_y - start_center_y) * eased_pan;
    let target_h = logical_h * height_factor;
    let target_w = target_h * aspect_ratio;
    let cx = logical_w * 0.5;
    let cy = logical_h * center_y_norm;
    let dst_rect = [cx - target_w * 0.5, cy - target_h * 0.5, target_w, target_h];
    let tint = [1.0, 1.0, 1.0, opacity];

    cmds.push(UiDrawCommand::PushClip([0.0, 0.0, logical_w, logical_h]));
    for layer_path in &preset.layers {
        let trimmed = layer_path.trim();
        if trimmed.is_empty() {
            continue;
        }
        let tex = rt.resolve_tex(trimmed);
        push_styled_image(
            cmds,
            dst_rect,
            [0.0, 0.0, 1.0, 1.0],
            tint,
            tex,
            Some(false),
            None,
            0.0,
        );
    }
    cmds.push(UiDrawCommand::PopClip);
}

// ============================================================================
// 3. 全屏/角落/竖排文字演出（`stage.fullscreen_text`）
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct FullscreenAnimTransform {
    bg_alpha_mul: f32,
    text_alpha_mul: f32,
    scale_x: f32,
    scale_y: f32,
    offset_x: f32,
    offset_y: f32,
    pivot_left: bool,
}

fn eval_fullscreen_text_anim(ft: &FullscreenTextState) -> FullscreenAnimTransform {
    let mut tr = FullscreenAnimTransform {
        bg_alpha_mul: 1.0,
        text_alpha_mul: 1.0,
        scale_x: 1.0,
        scale_y: 1.0,
        offset_x: 0.0,
        offset_y: 0.0,
        pivot_left: false,
    };

    match ft.anim.trim().to_ascii_lowercase().as_str() {
        "none" | "static" => {}
        "zoom" | "zoomin" | "zoom_in" => {
            let raw = (ft.elapsed / 0.52).clamp(0.0, 1.0);
            let t = ease_out_cubic(raw);
            let s = 1.12 - 0.12 * t;
            tr.text_alpha_mul = t;
            tr.scale_x = s;
            tr.scale_y = s;
        }
        "slideup" | "slide_up" => {
            let raw = (ft.elapsed / 0.52).clamp(0.0, 1.0);
            let t = ease_out_cubic(raw);
            tr.text_alpha_mul = t;
            tr.offset_y = (1.0 - t) * 42.0;
        }
        "glitch" | "glitchin" | "glitch_in" => {
            let raw = (ft.elapsed / 0.52).clamp(0.0, 1.0);
            let t = ease_out_cubic(raw);
            let jitter = (1.0 - t) * 16.0;
            let s = 1.04 - 0.04 * t;
            tr.text_alpha_mul = t;
            tr.scale_x = s;
            tr.scale_y = s;
            tr.offset_x = (raw * 68.0).sin() * jitter;
            tr.offset_y = (raw * 51.0).cos() * jitter * 0.2;
        }
        "statusgrow" | "status_grow" => {
            let total = ft.duration.unwrap_or(6.0).max(0.1);
            let fade_out_dur = 1.5f32.min(total);
            let visible_dur = (total - fade_out_dur).max(0.001);
            let grow_p = (ft.elapsed / visible_dur).clamp(0.0, 1.0);
            let eased = ease_out_cubic(grow_p);
            let s = 0.8 + 0.2 * eased;
            let mut op = (grow_p / 0.5).clamp(0.0, 1.0);
            if ft.elapsed > visible_dur {
                let fo = ((ft.elapsed - visible_dur) / fade_out_dur.max(0.001)).clamp(0.0, 1.0);
                op *= 1.0 - fo;
            }
            tr.text_alpha_mul = op.clamp(0.0, 1.0);
            tr.scale_x = s;
            tr.scale_y = s;
        }
        "pageflip" | "book" | "bookflip" | "book_flip" | "page" | "page_flip" | "pageturn"
        | "page_turn" => {
            tr.pivot_left = true;
            if let Some(total) = ft.duration.filter(|&d| d > 0.0) {
                let phase_dur = (total * 0.28).clamp(0.12, 0.32);
                if ft.elapsed < phase_dur {
                    let p = ease_out_cubic((ft.elapsed / phase_dur).clamp(0.0, 1.0));
                    let rot_y = (1.0 - p) * (-0.42 * PI);
                    let base_s = 0.985 + 0.015 * p;
                    tr.scale_x = base_s * rot_y.cos().abs().max(0.08);
                    tr.scale_y = base_s;
                    tr.offset_x = (1.0 - p) * 18.0;
                    tr.bg_alpha_mul = (0.35 + 0.65 * p).clamp(0.0, 1.0);
                    tr.text_alpha_mul = (1.0 - (1.0 - p) * 0.55).clamp(0.35, 1.0);
                } else if ft.elapsed > total - phase_dur {
                    let p =
                        ease_in_cubic(((ft.elapsed - (total - phase_dur)) / phase_dur).clamp(0.0, 1.0));
                    let rot_y = p * (0.44 * PI);
                    let base_s = 1.0 - 0.02 * p;
                    tr.scale_x = base_s * rot_y.cos().abs().max(0.08);
                    tr.scale_y = base_s;
                    tr.offset_x = -16.0 * p;
                    tr.bg_alpha_mul = (1.0 - 0.88 * p).clamp(0.0, 1.0);
                    tr.text_alpha_mul = (1.0 - 0.58 * p).clamp(0.32, 1.0);
                }
            } else {
                let p = ease_out_cubic((ft.elapsed / 0.68).clamp(0.0, 1.0));
                let rot_y = (1.0 - p) * (-0.42 * PI);
                let base_s = 0.985 + 0.015 * p;
                tr.scale_x = base_s * rot_y.cos().abs().max(0.08);
                tr.scale_y = base_s;
                tr.offset_x = (1.0 - p) * 18.0;
                tr.bg_alpha_mul = (0.35 + 0.65 * p).clamp(0.0, 1.0);
                tr.text_alpha_mul = (1.0 - (1.0 - p) * 0.55).clamp(0.35, 1.0);
            }
        }
        _ => {
            // 默认 fade（520ms）
            let raw = (ft.elapsed / 0.52).clamp(0.0, 1.0);
            tr.text_alpha_mul = ease_out_cubic(raw);
        }
    }

    tr
}

fn transform_glyphs(
    glyphs: &mut [GlyphQuad],
    pivot: [f32; 2],
    scale: [f32; 2],
    offset: [f32; 2],
    alpha_mul: f32,
) {
    for g in glyphs.iter_mut() {
        g.rect[0] = pivot[0] + (g.rect[0] - pivot[0]) * scale[0] + offset[0];
        g.rect[1] = pivot[1] + (g.rect[1] - pivot[1]) * scale[1] + offset[1];
        g.rect[2] *= scale[0];
        g.rect[3] *= scale[1];
        g.color[3] = (g.color[3] * alpha_mul).clamp(0.0, 1.0);
    }
}

fn emit_glyphs_with_stroke_and_shadow(
    cmds: &mut Vec<UiDrawCommand>,
    shadow_quads: Vec<GlyphQuad>,
    fg_quads: Vec<GlyphQuad>,
    stroke: Option<([f32; 4], f32)>,
) {
    if fg_quads.is_empty() {
        return;
    }

    if !shadow_quads.is_empty() {
        cmds.push(UiDrawCommand::GlyphRun {
            glyphs: shadow_quads,
        });
    }

    if let Some((sc, sw)) = stroke {
        if sw > 0.05 && sc[3] > 0.004 {
            let mut stroke_out = Vec::with_capacity(fg_quads.len() * 8);
            let diag = sw * 0.7071;
            let offsets = [
                (-sw, 0.0),
                (sw, 0.0),
                (0.0, -sw),
                (0.0, sw),
                (-diag, -diag),
                (diag, -diag),
                (-diag, diag),
                (diag, diag),
            ];
            for (ox, oy) in offsets {
                for g in &fg_quads {
                    let a = (sc[3] * g.color[3]).clamp(0.0, 1.0);
                    if a <= 0.004 {
                        continue;
                    }
                    stroke_out.push(GlyphQuad {
                        rect: [g.rect[0] + ox, g.rect[1] + oy, g.rect[2], g.rect[3]],
                        uv: g.uv,
                        color: [sc[0], sc[1], sc[2], a],
                        blur: 0.0,
                    });
                }
            }
            if !stroke_out.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs: stroke_out });
            }
        }
    }

    cmds.push(UiDrawCommand::GlyphRun { glyphs: fg_quads });
}

fn measure_vertical_bbox(text: &str, font_size: f32, plain: bool, avail_h: f32) -> [f32; 2] {
    let col_gap = (font_size * 0.02).clamp(0.0, 8.0);
    let char_gap = if plain {
        0.0
    } else {
        (font_size * 0.06).clamp(0.0, 12.0)
    };
    let step_y = (font_size + char_gap).max(1.0);
    let max_rows = ((avail_h + char_gap) / step_y).floor().max(1.0) as usize;

    let mut col_count = 0usize;
    let mut max_col_len = 0usize;
    for raw_line in text.split('\n') {
        let count = raw_line.trim_end_matches('\r').chars().count();
        if count == 0 {
            col_count += 1;
            continue;
        }
        let cols = (count + max_rows - 1) / max_rows;
        col_count += cols;
        max_col_len = max_col_len.max(count.min(max_rows));
    }
    if col_count == 0 {
        return [0.0, 0.0];
    }
    let total_w = col_count as f32 * font_size + (col_count.saturating_sub(1)) as f32 * col_gap;
    let total_h =
        max_col_len as f32 * font_size + (max_col_len.saturating_sub(1)) as f32 * char_gap;
    [total_w, total_h]
}

/// Layer 4：`stage.fullscreen_text` 全屏/角落/竖排文字演出与 7 种动画。
pub(crate) fn draw_fullscreen_text(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let Some(ft) = state
        .extended
        .as_ref()
        .and_then(|ext| ext.fullscreen_text.as_ref())
    else {
        return;
    };

    let (logical_w, logical_h) = rt.logical_size();
    let pal = rt.palette;
    let viewport = [0.0, 0.0, logical_w, logical_h];
    let bg_color = parse_hex_rgba(&ft.bg, palette::hex_const(0xD8000000));
    let text_color = parse_hex_rgba(&ft.color, pal.white);
    let anim_tr = eval_fullscreen_text_anim(ft);

    // 点击全屏区域推进/结束全屏演出
    let interactive = rt.loading.is_none()
        && rt.menu_space.active_tab.is_none()
        && rt.overlays.confirm_dialog.is_none();
    if interactive {
        rt.hit_regions.push(PixelHitRegion {
            id: "fullscreen_text_advance".into(),
            rect: viewport,
            clip: None,
            action: HitAction::FullscreenTextAdvance,
            cursor: PixelCursorKind::Default,
            tooltip: None,
            hover_sound: false,
            enabled: true,
        });
    }

    // 1. 绘制背景幕布（含 gapBg 纯色过渡幕布）
    push_solid_rect(cmds, viewport, with_alpha(bg_color, anim_tr.bg_alpha_mul));

    // 纯色 gapBg 幕布（`\u{200B}` 或空串）无需文字排版
    let full_text = ft.text.as_str();
    if full_text.trim().is_empty() || full_text == "\u{200B}" {
        return;
    }

    // 打字机逐字揭示（按 full_text 计算字号，渲染 visible_chars 前缀防字号跳动）
    let display_text: String = if ft.typewriter {
        full_text.chars().take(ft.visible_chars).collect()
    } else {
        full_text.to_string()
    };
    if display_text.is_empty() || anim_tr.text_alpha_mul <= 0.002 {
        return;
    }

    let lang = UiLang::from_script_lang(&state.settings.script_language);
    let font_stack = rt.fullscreen_text_font_stack(lang);
    let stretch_x = ft.stretch_x.clamp(0.2, 4.0);
    let line_height_mult = if ft.plain { 1.0 } else { 1.2 };
    let font_weight: u16 = if ft.plain { 400 } else { 600 };
    let letter_spacing = if ft.plain { 0.0 } else { 0.6 };

    let drop_shadow = if ft.plain {
        None
    } else {
        Some(TextShadowSpec::drop(
            palette::hex_const(0xAA000000),
            [0.0, 2.0],
            10.0,
        ))
    };
    let stroke_spec = ft.stroke.as_deref().and_then(|hex| {
        if ft.stroke_width > 0.01 {
            Some((
                parse_hex_rgba(hex, palette::hex_const(0xFFFEFEFE)),
                ft.stroke_width.clamp(0.5, 24.0),
            ))
        } else {
            None
        }
    });

    let pivot = if anim_tr.pivot_left {
        [0.0, logical_h * 0.5]
    } else {
        [logical_w * 0.5, logical_h * 0.5]
    };

    let dir = ft.direction.trim().to_ascii_lowercase();
    let is_vertical = matches!(dir.as_str(), "vertical" | "vertical-rl" | "vertical-lr");

    cmds.push(UiDrawCommand::PushClip(viewport));

    if is_vertical {
        let rtl = dir != "vertical-lr";
        let avail_w = (logical_w * 0.94) / stretch_x;
        let avail_h = logical_h * 0.94;
        let fit = ft.fit.trim().to_ascii_lowercase();

        let target_fs = match fit.as_str() {
            "none" | "" => {
                (logical_h * 0.08).clamp(20.0, 64.0) * ft.font_scale.clamp(0.1, 4.0)
            }
            "cover" | "crop" => {
                let mut lo = 6.0f32;
                let mut hi = 1024.0f32;
                for _ in 0..18 {
                    let mid = (lo + hi) * 0.5;
                    let [tw, th] = measure_vertical_bbox(full_text, mid, ft.plain, avail_h);
                    if tw < avail_w && th < avail_h {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                lo * 1.08
            }
            _ => {
                let mut lo = 6.0f32;
                let mut hi = 1024.0f32;
                for _ in 0..18 {
                    let mid = (lo + hi) * 0.5;
                    let [tw, th] = measure_vertical_bbox(full_text, mid, ft.plain, avail_h);
                    if tw <= avail_w && th <= avail_h {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                lo
            }
        };

        let raster_fs = target_fs.clamp(8.0, 256.0);
        let extra_scale = target_fs / raster_fs;
        let col_gap = (raster_fs * 0.02).clamp(0.0, 8.0);
        let char_gap = if ft.plain {
            0.0
        } else {
            (raster_fs * 0.06).clamp(0.0, 12.0)
        };
        let layout_w = logical_w / (stretch_x * extra_scale);
        let layout_h = logical_h / extra_scale;
        let layout_rect = [
            (logical_w - layout_w) * 0.5,
            (logical_h - layout_h) * 0.5,
            layout_w,
            layout_h,
        ];

        let mut shadow_quads = if let Some(sh) = drop_shadow {
            let (mut sq, _) = rt.text.layout_vertical_text_with_blur(
                &display_text,
                layout_rect,
                &font_stack,
                raster_fs,
                font_weight,
                col_gap,
                char_gap,
                rtl,
                &ft.align,
                &ft.valign,
                sh.color,
                (sh.blur / extra_scale).max(0.5),
                rt.pixel_scale,
                Some(lang.bcp47()),
            );
            transform_glyphs(
                &mut sq,
                pivot,
                [
                    stretch_x * extra_scale * anim_tr.scale_x,
                    extra_scale * anim_tr.scale_y,
                ],
                [anim_tr.offset_x + sh.offset[0], anim_tr.offset_y + sh.offset[1]],
                anim_tr.text_alpha_mul,
            );
            sq
        } else {
            Vec::new()
        };
        let (mut quads, _) = rt.text.layout_vertical_text(
            &display_text,
            layout_rect,
            &font_stack,
            raster_fs,
            font_weight,
            col_gap,
            char_gap,
            rtl,
            &ft.align,
            &ft.valign,
            text_color,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
        transform_glyphs(
            &mut quads,
            pivot,
            [
                stretch_x * extra_scale * anim_tr.scale_x,
                extra_scale * anim_tr.scale_y,
            ],
            [anim_tr.offset_x, anim_tr.offset_y],
            anim_tr.text_alpha_mul,
        );
        if quads.is_empty() {
            shadow_quads.clear();
        }
        emit_glyphs_with_stroke_and_shadow(cmds, shadow_quads, quads, stroke_spec);
    } else if !ft.line_widths.is_empty() {
        let full_lines: Vec<&str> = full_text.split('\n').collect();
        let disp_lines: Vec<&str> = display_text.split('\n').collect();
        let line_count = full_lines.len().max(1);

        let mut lo = 8.0f32;
        let mut hi = 1024.0f32;
        for _ in 0..18 {
            let mid = (lo + hi) * 0.5;
            let gap = (mid * 0.12).clamp(2.0, 18.0);
            let total_h = line_count as f32 * mid * line_height_mult
                + (line_count.saturating_sub(1)) as f32 * gap;
            if total_h <= logical_h * 0.94 {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let target_fs = if ft.fit == "none" {
            (logical_h * 0.08).clamp(20.0, 64.0) * ft.font_scale.clamp(0.1, 4.0)
        } else {
            lo
        };
        let raster_fs = target_fs.clamp(8.0, 256.0);
        let y_scale = target_fs / raster_fs;
        let line_h = target_fs * line_height_mult;
        let line_gap = (target_fs * 0.12).clamp(2.0, 18.0);
        let total_block_h =
            line_count as f32 * line_h + (line_count.saturating_sub(1)) as f32 * line_gap;

        let start_y = match ft.valign.trim().to_ascii_lowercase().as_str() {
            "top" | "start" => 24.0,
            "bottom" | "end" => (logical_h - total_block_h - 24.0).max(0.0),
            _ => (logical_h - total_block_h) * 0.5,
        };

        let mut all_shadow_quads: Vec<GlyphQuad> = Vec::new();
        let mut all_quads: Vec<GlyphQuad> = Vec::new();
        for (i, line_str) in disp_lines.iter().enumerate() {
            if line_str.is_empty() {
                continue;
            }
            let ratio = ft
                .line_widths
                .get(i)
                .or_else(|| ft.line_widths.last())
                .copied()
                .unwrap_or(1.0)
                .clamp(0.1, 2.0);
            let target_line_w = logical_w * ratio;
            let line_y = start_y + i as f32 * (line_h + line_gap);

            let line_rect = [0.0, line_y, logical_w * 4.0, line_h / y_scale];
            let mut lsq = if let Some(sh) = drop_shadow {
                rt.text
                    .layout_pixel_text_with_blur(
                        line_str,
                        line_rect,
                        &font_stack,
                        raster_fs,
                        font_weight,
                        line_height_mult,
                        letter_spacing,
                        "left",
                        sh.color,
                        (sh.blur / y_scale).max(0.5),
                        [0.0, 0.0],
                        true,
                        true,
                        rt.pixel_scale,
                        Some(lang.bcp47()),
                    )
                    .0
            } else {
                Vec::new()
            };
            let (mut lq, metrics) = rt.text.layout_pixel_text(
                line_str,
                line_rect,
                &font_stack,
                raster_fs,
                font_weight,
                line_height_mult,
                letter_spacing,
                "left",
                text_color,
                true,
                true,
                rt.pixel_scale,
                Some(lang.bcp47()),
            );
            if lq.is_empty() {
                continue;
            }
            let measured_w = metrics.max_line_width.max(1.0);
            let x_scale = if ft.line_stretch {
                target_line_w / measured_w
            } else {
                (target_line_w / measured_w).min(y_scale) * stretch_x
            };
            let final_w = measured_w * x_scale;
            let target_x = match ft.align.trim().to_ascii_lowercase().as_str() {
                "left" | "start" => 24.0,
                "right" | "end" => (logical_w - final_w - 24.0).max(0.0),
                _ => (logical_w - final_w) * 0.5,
            };

            let line_mid_y = line_y + (line_h / y_scale) * 0.5;
            let dst_mid_y = line_y + line_h * 0.5;
            for g in &mut lsq {
                g.rect[0] = target_x + g.rect[0] * x_scale;
                g.rect[1] = dst_mid_y + (g.rect[1] - line_mid_y) * y_scale;
                g.rect[2] *= x_scale;
                g.rect[3] *= y_scale;
            }
            for g in &mut lq {
                g.rect[0] = target_x + g.rect[0] * x_scale;
                g.rect[1] = dst_mid_y + (g.rect[1] - line_mid_y) * y_scale;
                g.rect[2] *= x_scale;
                g.rect[3] *= y_scale;
            }
            all_shadow_quads.extend(lsq);
            all_quads.extend(lq);
        }

        if let Some(sh) = drop_shadow {
            transform_glyphs(
                &mut all_shadow_quads,
                pivot,
                [anim_tr.scale_x, anim_tr.scale_y],
                [anim_tr.offset_x + sh.offset[0], anim_tr.offset_y + sh.offset[1]],
                anim_tr.text_alpha_mul,
            );
        }
        transform_glyphs(
            &mut all_quads,
            pivot,
            [anim_tr.scale_x, anim_tr.scale_y],
            [anim_tr.offset_x, anim_tr.offset_y],
            anim_tr.text_alpha_mul,
        );
        emit_glyphs_with_stroke_and_shadow(cmds, all_shadow_quads, all_quads, stroke_spec);
    } else {
        let fit = ft.fit.trim().to_ascii_lowercase();
        let no_wrap = matches!(fit.as_str(), "width" | "cover" | "crop");
        let max_avail_w = if fit == "none" || fit.is_empty() {
            (logical_w * 0.88) / stretch_x
        } else {
            (logical_w * 0.94) / stretch_x
        };
        let max_avail_h = logical_h * 0.92;

        let target_fs = match fit.as_str() {
            "none" | "" => {
                (logical_h * 0.08).clamp(20.0, 64.0) * ft.font_scale.clamp(0.1, 4.0)
            }
            "width" => {
                let mut lo = 8.0f32;
                let mut hi = 512.0f32;
                for _ in 0..18 {
                    let mid = (lo + hi) * 0.5;
                    let m = rt.text.measure_pixel_text_wrapped(
                        full_text,
                        f32::INFINITY,
                        &font_stack,
                        mid.min(256.0),
                        font_weight,
                        line_height_mult,
                        letter_spacing,
                        rt.pixel_scale,
                        Some(lang.bcp47()),
                    );
                    let scale = mid / mid.min(256.0);
                    if m.max_line_width * scale <= max_avail_w {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                lo
            }
            "cover" | "crop" => {
                let m = rt.text.measure_pixel_text_wrapped(
                    full_text,
                    f32::INFINITY,
                    &font_stack,
                    128.0,
                    font_weight,
                    line_height_mult,
                    letter_spacing,
                    rt.pixel_scale,
                    Some(lang.bcp47()),
                );
                let sx = (logical_w / stretch_x) / m.max_line_width.max(1.0);
                let sy = logical_h / m.total_height.max(1.0);
                (128.0 * sx.max(sy)).clamp(12.0, 1024.0)
            }
            _ => {
                let mut lo = 8.0f32;
                let mut hi = 512.0f32;
                for _ in 0..18 {
                    let mid = (lo + hi) * 0.5;
                    let sample_fs = mid.min(256.0);
                    let scale = mid / sample_fs;
                    let m = rt.text.measure_pixel_text_wrapped(
                        full_text,
                        max_avail_w / scale,
                        &font_stack,
                        sample_fs,
                        font_weight,
                        line_height_mult,
                        letter_spacing,
                        rt.pixel_scale,
                        Some(lang.bcp47()),
                    );
                    if m.max_line_width * scale <= max_avail_w
                        && m.total_height * scale <= max_avail_h
                    {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                lo
            }
        };

        let raster_fs = target_fs.clamp(8.0, 256.0);
        let extra_scale = target_fs / raster_fs;
        let box_w = max_avail_w / extra_scale;
        let box_h = logical_h / extra_scale;
        let box_x = match ft.align.trim().to_ascii_lowercase().as_str() {
            "left" | "start" => 48.0,
            "right" | "end" => (logical_w - box_w - 48.0).max(0.0),
            _ => (logical_w - box_w) * 0.5,
        };
        let v_center = !matches!(
            ft.valign.trim().to_ascii_lowercase().as_str(),
            "top" | "start" | "bottom" | "end"
        );
        let box_y = match ft.valign.trim().to_ascii_lowercase().as_str() {
            "top" | "start" => 36.0,
            "bottom" | "end" => {
                let m = rt.text.measure_pixel_text_wrapped(
                    &display_text,
                    if no_wrap { f32::INFINITY } else { box_w },
                    &font_stack,
                    raster_fs,
                    font_weight,
                    line_height_mult,
                    letter_spacing,
                    rt.pixel_scale,
                    Some(lang.bcp47()),
                );
                (logical_h - m.total_height - 36.0).max(0.0)
            }
            _ => (logical_h - box_h) * 0.5,
        };

        let mut shadow_quads = if let Some(sh) = drop_shadow {
            let (mut sq, _) = rt.text.layout_pixel_text_with_blur(
                &display_text,
                [box_x, box_y, box_w, box_h],
                &font_stack,
                raster_fs,
                font_weight,
                line_height_mult,
                letter_spacing,
                &ft.align,
                sh.color,
                (sh.blur / extra_scale).max(0.5),
                [0.0, 0.0],
                v_center,
                no_wrap,
                rt.pixel_scale,
                Some(lang.bcp47()),
            );
            transform_glyphs(
                &mut sq,
                pivot,
                [
                    stretch_x * extra_scale * anim_tr.scale_x,
                    extra_scale * anim_tr.scale_y,
                ],
                [anim_tr.offset_x + sh.offset[0], anim_tr.offset_y + sh.offset[1]],
                anim_tr.text_alpha_mul,
            );
            sq
        } else {
            Vec::new()
        };
        let (mut quads, _) = rt.text.layout_pixel_text(
            &display_text,
            [box_x, box_y, box_w, box_h],
            &font_stack,
            raster_fs,
            font_weight,
            line_height_mult,
            letter_spacing,
            &ft.align,
            text_color,
            v_center,
            no_wrap,
            rt.pixel_scale,
            Some(lang.bcp47()),
        );
        transform_glyphs(
            &mut quads,
            pivot,
            [
                stretch_x * extra_scale * anim_tr.scale_x,
                extra_scale * anim_tr.scale_y,
            ],
            [anim_tr.offset_x, anim_tr.offset_y],
            anim_tr.text_alpha_mul,
        );
        if quads.is_empty() {
            shadow_quads.clear();
        }
        emit_glyphs_with_stroke_and_shadow(cmds, shadow_quads, quads, stroke_spec);
    }

    cmds.push(UiDrawCommand::PopClip);
}

// ============================================================================
// 4 & 5. 通用像素确认弹窗 + 倒计时级联回声弹窗 + 结局弹窗
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChoiceBtnVariant {
    Yes,
    No,
    Ok,
}

impl ChoiceBtnVariant {
    fn visual_width(self, scale: f32) -> f32 {
        match self {
            Self::Yes | Self::No => 133.0 * scale,
            Self::Ok => 174.0 * scale,
        }
    }

    fn asset_rel(self, hovered: bool) -> &'static str {
        match (self, hovered) {
            (Self::Yes, true) => "gui/choice_button/yes.png",
            (Self::Yes, false) => "gui/choice_button/yes_unhover.png",
            (Self::No, true) => "gui/choice_button/no.png",
            (Self::No, false) => "gui/choice_button/no_unhover.png",
            (Self::Ok, true) => "gui/choice_button/ok.png",
            (Self::Ok, false) => "gui/choice_button/ok_unhover.png",
        }
    }
}

/// 绘制像素确认弹窗核心框体：
/// - 1080p 视觉尺寸 `768.0 × 286.03px`（960 × 357.53 × 0.8）；
/// - 精确 UV 切片实现底部按钮挖孔裁剪，杜绝下边框穿透按钮底缘；
/// - 支持 `YesNo` / `NoNo` / `Ok` 三种按钮组合与悬停切换。
#[allow(clippy::too_many_arguments)]
fn draw_choice_dialog_box(
    rt: &mut PixelUiRuntime,
    cmds: &mut Vec<UiDrawCommand>,
    lang: UiLang,
    center_offset: [f32; 2],
    message: &str,
    mode: ConfirmDialogMode,
    content_color: [f32; 4],
    interactive: bool,
    id_prefix: &str,
    primary_action: Option<HitAction>,
    secondary_action: Option<HitAction>,
) {
    const VISUAL_SCALE: f32 = 0.8;
    const TEXTURE_ASPECT: f32 = 827.0 / 308.0;

    let (logical_w, logical_h) = rt.logical_size();
    let dlg_font = rt.dialogue_font_stack(lang);

    let vis_w = 960.0 * VISUAL_SCALE; // 768.0
    let vis_h = (960.0 / TEXTURE_ASPECT) * VISUAL_SCALE; // 286.0266

    let box_x = (logical_w - vis_w) * 0.5 + center_offset[0];
    let box_y = (logical_h - vis_h) * 0.5 + center_offset[1];

    let h_pad = vis_w * 0.08;
    let top_pad = vis_h * 0.14;
    let bot_pad = vis_h * 0.05;
    let btn_top_gap = vis_h * 0.04;
    let btn_gap = if mode == ConfirmDialogMode::Ok {
        vis_w * 0.025
    } else {
        vis_w * 0.15
    };
    let btn_h = 76.0 * VISUAL_SCALE; // 60.8px

    let btn_specs: Vec<(ChoiceBtnVariant, String, Option<HitAction>)> = match mode {
        ConfirmDialogMode::Ok => vec![(
            ChoiceBtnVariant::Ok,
            format!("{id_prefix}_ok"),
            primary_action,
        )],
        ConfirmDialogMode::YesNo => vec![
            (
                ChoiceBtnVariant::Yes,
                format!("{id_prefix}_yes"),
                primary_action,
            ),
            (
                ChoiceBtnVariant::No,
                format!("{id_prefix}_no"),
                secondary_action,
            ),
        ],
        ConfirmDialogMode::NoNo => vec![
            (
                ChoiceBtnVariant::No,
                format!("{id_prefix}_no_l"),
                primary_action,
            ),
            (
                ChoiceBtnVariant::No,
                format!("{id_prefix}_no_r"),
                secondary_action,
            ),
        ],
    };

    let group_w: f32 = btn_specs
        .iter()
        .map(|(v, _, _)| v.visual_width(VISUAL_SCALE))
        .sum::<f32>()
        + btn_gap * (btn_specs.len().saturating_sub(1) as f32);
    let content_w = vis_w - h_pad * 2.0;
    let group_left = box_x + h_pad + (content_w - group_w) * 0.5;
    let btn_bottom_y = box_y + vis_h - bot_pad;
    let btn_y = btn_bottom_y - btn_h;

    let cutout_inset = 11.0 * VISUAL_SCALE;
    let cutout_top = (btn_bottom_y - 6.0 * VISUAL_SCALE).clamp(box_y, box_y + vis_h);
    let mut btn_rects: Vec<[f32; 4]> = Vec::with_capacity(btn_specs.len());
    let mut cutouts: Vec<[f32; 2]> = Vec::with_capacity(btn_specs.len());
    let mut cur_x = group_left;
    for (variant, _, _) in &btn_specs {
        let bw = variant.visual_width(VISUAL_SCALE);
        btn_rects.push([cur_x, btn_y, bw, btn_h]);
        let cl = (cur_x + cutout_inset).clamp(box_x, box_x + vis_w);
        let cr = (cur_x + bw - cutout_inset).clamp(cl, box_x + vis_w);
        if cr > cl + 0.5 {
            cutouts.push([cl, cr]);
        }
        cur_x += bw + btn_gap;
    }

    // 1. 绘制 `gui/choice.png`（严格按挖孔区间 UV 切分绘制，像素级零透边）
    let frame_tex = rt.resolve_tex("gui/choice.png");
    draw_choice_frame_with_cutouts(
        cmds,
        [box_x, box_y, vis_w, vis_h],
        frame_tex,
        cutout_top,
        &cutouts,
    );

    // 2. 绘制居中正文文案（fontSize = 43.4 * 0.8 = 34.72px, height = 1.25）
    let text_top = box_y + top_pad;
    let text_h = (btn_y - btn_top_gap - text_top).max(24.0);
    let text_rect = [box_x + h_pad, text_top, content_w, text_h];
    let font_size = (28.0f32 * 1.55).clamp(4.0, 56.0) * VISUAL_SCALE; // 34.72px
    push_pixel_text_styled(
        cmds,
        &mut rt.text,
        message,
        text_rect,
        &dlg_font,
        font_size,
        400,
        1.25,
        0.0,
        "center",
        content_color,
        &[],
        true,
        false,
        rt.pixel_scale,
        Some(lang.bcp47()),
    );

    // 3. 绘制底部按钮与交互热区
    for ((variant, btn_id, action_opt), rect) in btn_specs.into_iter().zip(btn_rects) {
        let hovered = interactive && rt.hovered_id.as_deref() == Some(btn_id.as_str());
        let btn_tex = rt.resolve_tex(variant.asset_rel(hovered));
        push_pixel_image(cmds, rect, btn_tex, 1.0);

        if interactive {
            if let Some(action) = action_opt {
                rt.hit_regions.push(PixelHitRegion {
                    id: btn_id,
                    rect,
                    clip: None,
                    action,
                    cursor: PixelCursorKind::Click,
                    tooltip: None,
                    hover_sound: true,
                    enabled: true,
                });
            }
        }
    }
}

/// 将 `gui/choice.png` 拆为「顶部完整带 + 底部避让挖孔的水平条带」发射 UV 切片。
fn draw_choice_frame_with_cutouts(
    cmds: &mut Vec<UiDrawCommand>,
    frame_rect: [f32; 4],
    texture: TextureKey,
    cutout_top: f32,
    cutouts: &[[f32; 2]],
) {
    let [fx, fy, fw, fh] = frame_rect;
    if fw <= 0.5 || fh <= 0.5 {
        return;
    }
    let v_cut = ((cutout_top - fy) / fh).clamp(0.0, 1.0);
    let top_h = (cutout_top - fy).clamp(0.0, fh);
    let bot_h = (fh - top_h).max(0.0);

    if top_h > 0.05 && v_cut > 0.0 {
        push_styled_image(
            cmds,
            [fx, fy, fw, top_h],
            [0.0, 0.0, 1.0, v_cut],
            palette::WHITE,
            texture.clone(),
            Some(false),
            None,
            0.0,
        );
    }

    if bot_h > 0.05 && v_cut < 1.0 {
        let mut cursor = fx;
        let end_x = fx + fw;
        for &[cl, cr] in cutouts {
            let seg_l = cursor.max(fx);
            let seg_r = cl.min(end_x);
            if seg_r > seg_l + 0.05 {
                let u0 = (seg_l - fx) / fw;
                let u1 = (seg_r - fx) / fw;
                push_styled_image(
                    cmds,
                    [seg_l, cutout_top, seg_r - seg_l, bot_h],
                    [u0, v_cut, u1, 1.0],
                    palette::WHITE,
                    texture.clone(),
                    Some(false),
                    None,
                    0.0,
                );
            }
            cursor = cursor.max(cr);
        }
        if cursor < end_x - 0.05 {
            let u0 = (cursor - fx) / fw;
            push_styled_image(
                cmds,
                [cursor, cutout_top, end_x - cursor, bot_h],
                [u0, v_cut, 1.0, 1.0],
                palette::WHITE,
                texture,
                Some(false),
                None,
                0.0,
            );
        }
    }
}

/// 判定开场倒计时状态机当前阶段：`(可见回声数 0..=echo_count, 是否闪烁红遮罩, 是否显示居中主弹窗)`。
fn compute_countdown_opening_stage(
    is_opening: bool,
    echo_count: usize,
    skip_mode: bool,
    elapsed: f32,
) -> (usize, bool, bool) {
    if !is_opening || echo_count == 0 {
        return (0, false, true);
    }
    if skip_mode {
        return (echo_count, false, true);
    }
    // 1.5s 初始延迟 + echo_count × 0.75s 回声弹出 + 4 × 0.75s 红粉闪烁 + 居中主弹窗
    if elapsed < 1.50 {
        return (0, false, false);
    }
    let step = ((elapsed - 1.50) / 0.75).floor() as usize;
    if step < echo_count {
        return (step + 1, false, false);
    }
    let warn_step = step - echo_count;
    if warn_step < 4 {
        return (echo_count, warn_step % 2 == 0, false);
    }
    (echo_count, false, true)
}

/// Layer 8A：倒计时状态弹窗（消费 `opening_echoes` 级联与闪烁）与结局弹窗。
pub(crate) fn draw_special_popups(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let Some(popup) = state.extended.as_ref().and_then(|ext| ext.popup.clone()) else {
        rt.overlays.countdown_last_label.clear();
        rt.overlays.countdown_opening_elapsed = 0.0;
        rt.overlays.dead_end_last_label.clear();
        rt.overlays.dead_end_elapsed = 0.0;
        rt.overlays.dead_end_sfx_fired = false;
        return;
    };

    let (logical_w, logical_h) = rt.logical_size();
    let pal = rt.palette;
    let lang = UiLang::from_script_lang(&state.settings.script_language);
    let can_interact = rt.loading.is_none()
        && !rt.glitch.active
        && rt.overlays.confirm_dialog.is_none()
        && rt.menu_space.active_tab.is_none();

    match popup {
        SpecialPopupState::Countdown {
            days,
            progress,
            target_label,
            is_opening,
            opening_echoes,
            ..
        } => {
            if rt.overlays.countdown_last_label != target_label {
                rt.overlays.countdown_last_label = target_label;
                rt.overlays.countdown_opening_elapsed = 0.0;
            }
            // 加载过渡页期间冻结开场倒计时计时，确保加载结束后从 0s 起演
            if rt.loading.is_none() {
                rt.overlays.countdown_opening_elapsed += rt.last_dt;
            }

            // 当无画中画场景底图时（如开场倒计时），铺设粉紫底色与配置的 stage_backdrop
            if rt.dialogue.stage_frame_rect.is_none() {
                push_solid_rect(
                    cmds,
                    [0.0, 0.0, logical_w, logical_h],
                    palette::hex_const(0xFFD87BE1),
                );
                if let Some(backdrop_path) = rt
                    .config
                    .pixel_ui
                    .stage_backdrop
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                {
                    let bg_tex = rt.resolve_tex(&backdrop_path);
                    push_styled_image(
                        cmds,
                        [0.0, 0.0, logical_w, logical_h],
                        [0.0, 0.0, 1.0, 1.0],
                        pal.white,
                        bg_tex,
                        Some(true),
                        None,
                        0.0,
                    );
                }
            }

            let (visible_echoes, show_flash, show_center) = compute_countdown_opening_stage(
                is_opening,
                opening_echoes.len(),
                state.dialogue.skip_mode,
                rt.overlays.countdown_opening_elapsed,
            );

            // 1. 开场级联回声弹窗（直接消费 SpecialPopupState::Countdown.opening_echoes）
            if is_opening {
                for (idx, echo) in opening_echoes.iter().take(visible_echoes).enumerate() {
                    let msg = format_countdown_content(&rt.config.hud, echo.days, 0, lang);
                    draw_choice_dialog_box(
                        rt,
                        cmds,
                        lang,
                        [echo.dx * logical_w, echo.dy * logical_h],
                        &msg,
                        ConfirmDialogMode::NoNo,
                        pal.brand_purple_speaker,
                        false,
                        &format!("countdown_echo_{idx}"),
                        None,
                        None,
                    );
                }
            }

            // 2. 4 步闪烁全屏红粉遮罩
            if show_flash {
                push_solid_rect(cmds, [0.0, 0.0, logical_w, logical_h], pal.countdown_flash);
            }

            // 3. 居中主弹窗（两颗 [NO] 按钮）
            if show_center {
                let msg = format_countdown_content(&rt.config.hud, days, progress, lang);
                draw_choice_dialog_box(
                    rt,
                    cmds,
                    lang,
                    [0.0, 0.0],
                    &msg,
                    ConfirmDialogMode::NoNo,
                    pal.brand_purple_speaker,
                    can_interact,
                    "countdown_main",
                    Some(HitAction::PopupNo),
                    Some(HitAction::PopupNo),
                );
            }
        }
        SpecialPopupState::DeadEnd {
            raw_caption,
            title,
            subtitle,
            body,
            target_label,
            ..
        } => {
            if rt.overlays.dead_end_last_label != target_label {
                rt.overlays.dead_end_last_label = target_label;
                rt.overlays.dead_end_elapsed = 0.0;
                rt.overlays.dead_end_sfx_fired = false;
            }

            // 首次进入立即触发配置弹窗音效与开场故障转场
            if !rt.overlays.dead_end_sfx_fired {
                rt.overlays.dead_end_sfx_fired = true;
                rt.push_vm_cmd(UiCommand::TriggerPopupSfx);
                if !state.dialogue.skip_mode {
                    rt.trigger_glitch(state, None);
                }
            }
            if rt.loading.is_none() {
                rt.overlays.dead_end_elapsed += rt.last_dt;
            }

            // 全屏粉底按转场速度淡入
            let fade_dur = state
                .extended
                .as_ref()
                .map(|ext| ext.settings.glitch_transition_duration_ms() as f32 / 1000.0)
                .unwrap_or(0.15)
                .max(0.05);
            let bg_alpha = if state.dialogue.skip_mode {
                1.0
            } else {
                (rt.overlays.dead_end_elapsed / fade_dur).clamp(0.0, 1.0)
            };
            push_solid_rect(
                cmds,
                [0.0, 0.0, logical_w, logical_h],
                with_alpha(pal.dead_end_bg, bg_alpha),
            );

            // 故障转场播完后弹出结局 `[NO] / [NO]` 弹窗
            if !rt.glitch.active || state.dialogue.skip_mode {
                let mut parts: Vec<&str> = Vec::with_capacity(3);
                for s in [title.trim(), subtitle.trim(), body.trim()] {
                    if !s.is_empty() {
                        parts.push(s);
                    }
                }
                let content = if !parts.is_empty() {
                    parts.join("\n")
                } else {
                    raw_caption
                        .trim()
                        .strip_prefix("NO|")
                        .unwrap_or(raw_caption.trim())
                        .trim()
                        .to_string()
                };

                draw_choice_dialog_box(
                    rt,
                    cmds,
                    lang,
                    [0.0, 0.0],
                    &content,
                    ConfirmDialogMode::NoNo,
                    pal.dead_end_text,
                    can_interact,
                    "dead_end_main",
                    Some(HitAction::PopupNo),
                    Some(HitAction::PopupNo),
                );
            }
        }
    }
}

/// Layer 8B：自定义二次确认弹窗（含 `choice_background.png` 遮罩与按钮挖孔）。
pub(crate) fn draw_confirm_dialog(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let pal = rt.palette;
    let (logical_w, logical_h) = rt.logical_size();

    // 同步 VM 主动弹出的 `state.confirm`
    if let Some(vm_modal) = &state.confirm {
        let already_vm = rt
            .overlays
            .confirm_dialog
            .as_ref()
            .is_some_and(|d| matches!(d.target, ConfirmTarget::VmConfirm));
        if rt.overlays.confirm_dialog.is_none()
            || (already_vm
                && rt
                    .overlays
                    .confirm_dialog
                    .as_ref()
                    .is_some_and(|d| d.message != vm_modal.message))
        {
            rt.overlays.confirm_dialog = Some(PixelConfirmState {
                message: vm_modal.message.clone(),
                mode: ConfirmDialogMode::YesNo,
                content_color: pal.brand_purple_speaker,
                show_overlay_background: true,
                target: ConfirmTarget::VmConfirm,
            });
        }
    } else if rt
        .overlays
        .confirm_dialog
        .as_ref()
        .is_some_and(|d| matches!(d.target, ConfirmTarget::VmConfirm))
    {
        rt.overlays.confirm_dialog = None;
    }

    let Some(dialog) = rt.overlays.confirm_dialog.clone() else {
        return;
    };

    let lang = UiLang::from_script_lang(&state.settings.script_language);

    // 1. 半透明遮罩底图 `gui/choice_background.png`（opacity = 0.5, BoxFit.cover UV）
    if dialog.show_overlay_background {
        let bg_tex = rt.resolve_tex("gui/choice_background.png");
        let uv = cover_uv_for_16x9(logical_w, logical_h);
        push_styled_image(
            cmds,
            [0.0, 0.0, logical_w, logical_h],
            uv,
            [1.0, 1.0, 1.0, 0.5],
            bg_tex,
            Some(false),
            None,
            0.0,
        );
    }

    // 拦截下层菜单/舞台点击（点击空白遮罩等同取消）
    rt.hit_regions.push(PixelHitRegion {
        id: "confirm_backdrop".into(),
        rect: [0.0, 0.0, logical_w, logical_h],
        clip: None,
        action: HitAction::ConfirmCancel,
        cursor: PixelCursorKind::Default,
        tooltip: None,
        hover_sound: false,
        enabled: true,
    });

    let secondary = match dialog.mode {
        ConfirmDialogMode::YesNo => Some(HitAction::ConfirmCancel),
        ConfirmDialogMode::NoNo => Some(HitAction::ConfirmAccept),
        ConfirmDialogMode::Ok => None,
    };

    draw_choice_dialog_box(
        rt,
        cmds,
        lang,
        [0.0, 0.0],
        &dialog.message,
        dialog.mode,
        dialog.content_color,
        true,
        "confirm",
        Some(HitAction::ConfirmAccept),
        secondary,
    );
}

// ============================================================================
// 6. 自定义 FPS 浮层
// ============================================================================

/// Layer 10B：基于真实墙钟帧间隔累计窗口耗时并在满足条件时刷新 `'FPS XX.X'`，使用 `tooltips.png` 底图。
pub(crate) fn draw_fps_overlay(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    host: &PixelHostInput,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let show = state
        .extended
        .as_ref()
        .map(|ext| ext.settings.show_fps_overlay)
        .unwrap_or(false)
        || state.settings.show_fps;
    if !show {
        rt.overlays.fps_samples.clear();
        return;
    }

    let sample_dt = if host.frame_interval_secs > 0.0 {
        host.frame_interval_secs
    } else {
        host.dt
    };
    if sample_dt.is_finite() && sample_dt > 0.0001 && sample_dt <= 2.0 {
        rt.overlays.fps_samples.push(sample_dt);
        if rt.overlays.fps_samples.len() > 480 {
            rt.overlays.fps_samples.remove(0);
        }
    }

    let sample_count = rt.overlays.fps_samples.len();
    let sum: f64 = rt.overlays.fps_samples.iter().map(|&v| v as f64).sum();
    if (sample_count >= 10 && sum >= 0.5) || (sample_count >= 4 && sum >= 0.95) {
        let next_fps = if sum > 0.0001 {
            (sample_count as f64 / sum) as f32
        } else {
            host.fps
        };
        rt.overlays.fps_display = Some(next_fps);
        rt.overlays.fps_samples.clear();
        rt.overlays.fps_last_commit = rt.clock;
    }

    let label = match rt.overlays.fps_display {
        Some(fps) if fps > 0.0 => format!("FPS {fps:.1}"),
        _ if host.fps > 0.0 && rt.overlays.fps_samples.len() >= 10 => {
            format!("FPS {:.1}", host.fps)
        }
        _ => "FPS --".to_string(),
    };

    let (logical_w, _logical_h) = rt.logical_size();
    let pal = rt.palette;
    let menu_font = rt.menu_font_stack();
    let w = 88.0f32;
    let h = 34.0f32;
    let x = logical_w - 12.0 - w;
    let y = if host.is_fullscreen { 12.0 } else { 8.0 };

    let tex = rt.resolve_tex("gui/tooltips.png");
    push_pixel_image(cmds, [x, y, w, h], tex, 1.0);

    let inner_w = w - 16.0;
    let base_fs = 11.0f32;
    let measured = rt.text.measure_pixel_text_wrapped(
        &label,
        f32::INFINITY,
        &menu_font,
        base_fs,
        700,
        1.0,
        0.0,
        rt.pixel_scale,
        None,
    );
    let font_size = if measured.max_line_width > inner_w && measured.max_line_width > 0.1 {
        (base_fs * (inner_w / measured.max_line_width)).max(6.0)
    } else {
        base_fs
    };

    let shadow = [TextShadowSpec::drop(
        palette::hex_const(0xCCFFFFFF),
        [0.5, 0.5],
        0.0,
    )];
    push_pixel_text_styled(
        cmds,
        &mut rt.text,
        &label,
        [x + 8.0, y, inner_w, h],
        &menu_font,
        font_size,
        700,
        1.0,
        0.0,
        "center",
        pal.neon_magenta_top,
        &shadow,
        true,
        true,
        rt.pixel_scale,
        None,
    );
}

// ============================================================================
// 6B. 左上角系统提示浮层（对齐原版 Flutter `NotificationOverlay`）
// ============================================================================

/// 原版 `NotificationOverlay` 淡入与提前消失淡出时长（50ms）。
pub const TOAST_FADE_IN_SECS: f32 = 0.05;
/// 剩余时间尾部平滑淡出窗口（120ms）。
pub const TOAST_TAIL_FADE_OUT_SECS: f32 = 0.12;
/// 提前被 VM 清空时的平滑淡出时长（50ms）。
pub const TOAST_DISMISS_FADE_OUT_SECS: f32 = 0.05;

/// 按原版 `ThemeColors.fromPrimary(primary).background`（HSL: `(h, s * 0.3, 0.95)`）推导浅色主题提示框底色。
fn theme_light_bg_from_primary(primary: [f32; 4]) -> [f32; 4] {
    let r = primary[0].clamp(0.0, 1.0);
    let g = primary[1].clamp(0.0, 1.0);
    let b = primary[2].clamp(0.0, 1.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let l = (max + min) * 0.5;
    let s = if d <= 1e-6 {
        0.0
    } else {
        d / (1.0 - (2.0 * l - 1.0).abs()).max(1e-6)
    };
    let h = if d <= 1e-6 {
        0.0
    } else if (max - r).abs() <= 1e-6 {
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if (max - g).abs() <= 1e-6 {
        60.0 * (((b - r) / d) + 2.0)
    } else {
        60.0 * (((r - g) / d) + 4.0)
    };

    let target_s = (s * 0.3).clamp(0.0, 1.0);
    let target_l = 0.95_f32;
    let c = (1.0 - (2.0 * target_l - 1.0).abs()) * target_s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = target_l - c * 0.5;
    let sector = (h / 60.0).floor() as i32;
    let (r1, g1, b1) = match sector.rem_euclid(6) {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    [
        (r1 + m).clamp(0.0, 1.0),
        (g1 + m).clamp(0.0, 1.0),
        (b1 + m).clamp(0.0, 1.0),
        1.0,
    ]
}

#[inline]
fn active_toast_alpha(elapsed: f32, remaining_secs: f32) -> f32 {
    let fade_in = (elapsed / TOAST_FADE_IN_SECS).clamp(0.0, 1.0);
    let fade_out = if remaining_secs <= 0.0 {
        0.0
    } else {
        (remaining_secs / TOAST_TAIL_FADE_OUT_SECS).clamp(0.0, 1.0)
    };
    (fade_in * fade_out).clamp(0.0, 1.0)
}

/// 每帧推进左上角 Toast 提示淡入 / 停留 / 淡出状态机。
pub(crate) fn tick_toast(rt: &mut PixelUiRuntime, state: &UiState, dt: f32) {
    let active_notice = state
        .toast
        .as_ref()
        .filter(|t| !t.message.trim().is_empty() && t.remaining_secs > 0.0);

    if let Some(notice) = active_notice {
        let is_new_or_refreshed = notice.message != rt.overlays.toast_last_message
            || notice.remaining_secs > rt.overlays.toast_last_remaining + 0.05;
        if is_new_or_refreshed {
            rt.overlays.toast_last_message = notice.message.clone();
            // 保证首次出现帧（即使测试传入 dt == 0.0）也立即可见，随后 50ms 平滑淡入至 1.0
            rt.overlays.toast_elapsed = dt.max(0.016);
        } else {
            rt.overlays.toast_elapsed = (rt.overlays.toast_elapsed + dt).min(10.0);
        }
        rt.overlays.toast_last_remaining = notice.remaining_secs;
        rt.overlays.toast_fade_out_message = None;
        rt.overlays.toast_fade_out_elapsed = 0.0;
        rt.overlays.toast_fade_out_start_alpha = 0.0;
    } else {
        if !rt.overlays.toast_last_message.is_empty() {
            let prev_alpha = active_toast_alpha(
                rt.overlays.toast_elapsed,
                rt.overlays.toast_last_remaining,
            );
            let prev_msg = std::mem::take(&mut rt.overlays.toast_last_message);
            if prev_alpha > 0.02 {
                rt.overlays.toast_fade_out_message = Some(prev_msg);
                rt.overlays.toast_fade_out_elapsed = 0.0;
                rt.overlays.toast_fade_out_start_alpha = prev_alpha;
            }
            rt.overlays.toast_last_remaining = 0.0;
            rt.overlays.toast_elapsed = 0.0;
        }
        if rt.overlays.toast_fade_out_message.is_some() {
            rt.overlays.toast_fade_out_elapsed += dt;
            if rt.overlays.toast_fade_out_elapsed >= TOAST_DISMISS_FADE_OUT_SECS {
                rt.overlays.toast_fade_out_message = None;
                rt.overlays.toast_fade_out_elapsed = 0.0;
                rt.overlays.toast_fade_out_start_alpha = 0.0;
            }
        }
    }
}

/// Layer 10C：左上角系统提示框（快速存档/快速读档/存档操作提示）。
///
/// 严格对齐原版 `NotificationOverlay`（`notification_overlay.dart` + `configs.sks`）：
/// - 左上角定位：`left = 18 * ui_scale`，`top = 14 * ui_scale`；
/// - 约束与内边距：`maxWidth = 560 * ui_scale`，`horizontal = 16 * ui_scale`，`vertical = 10 * ui_scale`；
/// - 配色：`background.withAlpha(0.90)`、`1px` 边框 `primary.withAlpha(0.42)`、文字色 `primary`、投影 `black @ 0.22`；
/// - 字号：`45 * 0.52 * ui_scale = 23.4 * ui_scale`（支持中/日/英多语言像素字体栈）；
/// - 完全 `IgnorePointer`（不注册命中区），绘制层级高于舞台/对话框/菜单/弹窗、低于鼠标光标与 Tooltip。
pub(crate) fn draw_toast_overlay(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    _host: &PixelHostInput,
    cmds: &mut Vec<UiDrawCommand>,
) {
    let (message, alpha): (String, f32) = if let Some(notice) = state
        .toast
        .as_ref()
        .filter(|t| !t.message.trim().is_empty() && t.remaining_secs > 0.0)
    {
        let a = active_toast_alpha(rt.overlays.toast_elapsed, notice.remaining_secs);
        (notice.message.clone(), a)
    } else if let Some(ref fading_msg) = rt.overlays.toast_fade_out_message {
        let t = (rt.overlays.toast_fade_out_elapsed / TOAST_DISMISS_FADE_OUT_SECS).clamp(0.0, 1.0);
        let a = (rt.overlays.toast_fade_out_start_alpha * (1.0 - t)).clamp(0.0, 1.0);
        (fading_msg.clone(), a)
    } else {
        return;
    };

    if alpha <= 0.002 || message.trim().is_empty() {
        return;
    }

    let (logical_w, logical_h) = rt.logical_size();
    let ui_scale = ((logical_h / 1080.0) * 0.7 + (logical_w / 1920.0) * 0.3).clamp(0.5, 2.0);
    let left = 18.0 * ui_scale;
    let top = 14.0 * ui_scale;
    let pad_x = 16.0 * ui_scale;
    let pad_y = 10.0 * ui_scale;
    let max_box_w = (560.0 * ui_scale).min((logical_w - left * 2.0).max(120.0));
    let max_text_w = (max_box_w - pad_x * 2.0).max(48.0);
    let font_size = (45.0 * 0.52 * ui_scale).clamp(10.0, 48.0); // 1080p: 23.4px
    let line_height = 1.25_f32;

    let lang = UiLang::from_script_lang(&state.settings.script_language);
    let toast_font = rt.dialogue_font_stack(lang);
    let measured = rt.text.measure_pixel_text_wrapped(
        &message,
        max_text_w,
        &toast_font,
        font_size,
        400,
        line_height,
        0.0,
        rt.pixel_scale,
        Some(lang.bcp47()),
    );
    let text_w = measured.max_line_width.clamp(1.0, max_text_w);
    let text_h = measured.total_height.max(font_size * line_height);
    let box_w = (text_w + pad_x * 2.0).clamp(64.0 * ui_scale, max_box_w);
    let box_h = (text_h + pad_y * 2.0).max(32.0 * ui_scale);

    let primary = rt.palette.theme_pink;
    let bg_base = theme_light_bg_from_primary(primary);
    let bg_color = with_alpha(bg_base, 0.90 * alpha);
    let border_color = with_alpha(primary, 0.42 * alpha);
    let shadow_color = [0.0, 0.0, 0.0, 0.22 * alpha];
    let text_color = with_alpha(primary, alpha);

    // 1. 柔和底投影（对齐 BoxShadow offset=(0, 2*scale), black @ 0.22）
    push_solid_rect(
        cmds,
        [left, top + 2.0 * ui_scale, box_w, box_h],
        shadow_color,
    );
    // 2. 浅色半透明背景框 + 1px 主题色边框（直角像素风，baseWindowBorder = 0）
    push_bordered_rect(
        cmds,
        [left, top, box_w, box_h],
        bg_color,
        border_color,
        (1.0 * ui_scale).max(1.0),
        0.0,
    );
    // 3. 提示正文
    push_pixel_text_styled(
        cmds,
        &mut rt.text,
        &message,
        [
            left + pad_x,
            top + pad_y,
            (box_w - pad_x * 2.0).max(16.0),
            (box_h - pad_y * 2.0).max(16.0),
        ],
        &toast_font,
        font_size,
        400,
        line_height,
        0.0,
        "left",
        text_color,
        &[],
        true,
        false,
        rt.pixel_scale,
        Some(lang.bcp47()),
    );
}

// ============================================================================
// 7. `Shift+H` 主角表情可视化编辑器（完全由 `config.dialogue_ext.protagonist_expressions` 驱动）
// ============================================================================

fn current_protagonist_expr_id<'a>(rt: &'a PixelUiRuntime, state: &'a UiState) -> &'a str {
    let cfg = &rt.config.dialogue_ext;
    let exprs = &cfg.protagonist_expressions;

    // 1. 优先匹配对白标签中配置的复合/特例表情（如带 split_preview 的行中切表情标签）
    for tag in &state.dialogue.dialogue_tags {
        let t = tag.trim();
        if let Some(found) = exprs.iter().find(|e| e.tag.trim().eq_ignore_ascii_case(t)) {
            return found.tag.as_str();
        }
    }

    // 2. 匹配当前 VM 激活的主角表情
    if let Some(expr) = state.dialogue.protagonist_expression.as_deref() {
        let e = expr.trim();
        if let Some(found) = exprs.iter().find(|item| item.tag.trim().eq_ignore_ascii_case(e)) {
            return found.tag.as_str();
        }
    }

    // 3. 若当前是主角发言，回退配置的默认表情或列表首项
    let is_protag = state
        .extended
        .as_ref()
        .is_some_and(|ext| ext.is_protagonist_speaking)
        || cfg
            .protagonist_speaker_id
            .as_deref()
            .is_some_and(|id| state.dialogue.speaker_id.trim().eq_ignore_ascii_case(id.trim()))
        || cfg
            .protagonist_display_names
            .iter()
            .any(|n| !n.trim().is_empty() && n.trim() == state.dialogue.speaker.trim());

    if is_protag {
        if let Some(def) = cfg
            .protagonist_default_expression
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return def;
        }
        return exprs.first().map(|e| e.tag.as_str()).unwrap_or("");
    }

    exprs.last().map(|e| e.tag.as_str()).unwrap_or("")
}

/// 尝试在 `GameScript/labels/*.sks` 中定位当前简体中文主角对白行（供 `Shift+H` 安全回写）。
fn try_locate_protagonist_source(rt: &PixelUiRuntime, state: &UiState) -> Option<(String, usize)> {
    // 优先使用 VM/宿主注入的源码定位键
    let custom_file = state
        .custom
        .get("source_script_file")
        .or_else(|| state.custom.get("script_file"))
        .map(String::as_str);
    let custom_line = state
        .custom
        .get("source_line")
        .or_else(|| state.custom.get("script_line"))
        .and_then(|s| s.trim().parse::<usize>().ok());
    if let (Some(f), Some(l)) = (custom_file, custom_line) {
        if !f.trim().is_empty() && l > 0 {
            return Some((f.trim().to_string(), l));
        }
    }

    let dialogue = state.dialogue.full_text.trim();
    if dialogue.is_empty() {
        return None;
    }

    let speaker_prefix = rt
        .config
        .dialogue_ext
        .protagonist_speaker_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|id| format!("{id} "))?;

    let labels_dir = rt.project_root.join("GameScript").join("labels");
    if !labels_dir.is_dir() {
        return None;
    }

    let quoted = format!("\"{dialogue}\"");
    let entries = std::fs::read_dir(&labels_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("sks") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        for (idx, raw_line) in content.lines().enumerate() {
            let trimmed = raw_line.trim_start_matches('\u{FEFF}').trim();
            if trimmed.starts_with(&speaker_prefix) && trimmed.contains(&quoted) {
                return Some((path.to_string_lossy().into_owned(), idx + 1));
            }
        }
    }
    None
}

fn open_expression_editor(rt: &mut PixelUiRuntime, state: &UiState) {
    let lang = UiLang::from_script_lang(&state.settings.script_language);
    rt.overlays.expr_editor_open = true;
    rt.overlays.expr_editor_hovered = None;
    rt.overlays.expr_editor_preview = None;

    if lang != UiLang::ZhCn {
        rt.overlays.expr_editor_script_path = None;
        rt.overlays.expr_editor_line = None;
        rt.overlays.expr_editor_status = Some("切换简体中文后可保存".into());
        return;
    }

    if let Some((path, line)) = try_locate_protagonist_source(rt, state) {
        let short_name = Path::new(&path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&path);
        rt.overlays.expr_editor_status = Some(format!("{short_name}:{line}"));
        rt.overlays.expr_editor_script_path = Some(path);
        rt.overlays.expr_editor_line = Some(line);
    } else if let (Some(path), Some(line)) = (
        rt.overlays.expr_editor_script_path.clone(),
        rt.overlays.expr_editor_line,
    ) {
        let short_name = Path::new(&path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&path);
        rt.overlays.expr_editor_status = Some(format!("{short_name}:{line}"));
    } else {
        rt.overlays.expr_editor_status = Some("无法定位当前对白源码，仅预览".into());
    }
}

/// Layer 10C：`Shift+H` 主角表情可视化编辑器浮层（右上角 `540×620`，配置驱动网格）。
pub(crate) fn draw_expression_editor(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    host: &PixelHostInput,
    cmds: &mut Vec<UiDrawCommand>,
) {
    if !rt.overlays.expr_editor_open {
        return;
    }

    let exprs = rt.config.dialogue_ext.protagonist_expressions.clone();
    let dlg_cfg = rt.config.dialogue_ext.clone();
    let (logical_w, _logical_h) = rt.logical_size();
    let pal = rt.palette;
    let body_font_zh = rt.settings_body_font_stack(UiLang::ZhCn);
    let menu_font = rt.menu_font_stack();

    // 同步当前悬停项到实时头像预览（若配置了 `split_preview: Some([a, b])`，每 0.8s 交替）
    let mut hovered_entry: Option<(String, Option<[String; 2]>)> = None;
    if let Some(hid) = rt.hovered_id.as_deref() {
        if let Some(id) = hid.strip_prefix("expr_cell_") {
            hovered_entry = exprs
                .iter()
                .find(|e| e.tag == id)
                .map(|e| (e.tag.clone(), e.split_preview.clone()));
        }
    }
    if let Some((id, split_opt)) = hovered_entry {
        rt.overlays.expr_editor_hovered = Some(id.clone());
        let preview_png = if let Some([left, right]) = split_opt {
            if ((rt.clock / 0.8) as u64) % 2 == 0 {
                left
            } else {
                right
            }
        } else {
            id
        };
        rt.overlays.expr_editor_preview = Some(preview_png);
    } else if rt.overlays.expr_editor_hovered.is_some() {
        rt.overlays.expr_editor_hovered = None;
        rt.overlays.expr_editor_preview = None;
    }

    let panel_w = 540.0f32;
    let panel_h = 620.0f32;
    let panel_x = logical_w - panel_w - 20.0;
    let panel_y = if host.is_fullscreen { 20.0 } else { 16.0 };
    let panel_rect = [panel_x, panel_y, panel_w, panel_h];

    // 面板底框（深紫黑半透明 + 主题粉边框）
    push_bordered_rect(
        cmds,
        panel_rect,
        palette::hex_const(0xF0140826),
        pal.theme_pink,
        2.0,
        0.0,
    );

    // 标题栏
    let source_hint = rt
        .overlays
        .expr_editor_status
        .as_deref()
        .unwrap_or("Preview Only");
    let title = format!("主角表情 · Shift+H · {source_hint}");
    let writable = rt.overlays.expr_editor_script_path.is_some()
        && rt.overlays.expr_editor_line.is_some();
    let sub_hint = if writable {
        "Click To Apply · Esc To Close"
    } else {
        "Preview Only · Esc To Close"
    };

    push_pixel_text_styled(
        cmds,
        &mut rt.text,
        &title,
        [panel_x + 14.0, panel_y + 10.0, panel_w - 52.0, 22.0],
        &body_font_zh,
        15.0,
        700,
        1.0,
        0.0,
        "left",
        pal.menu_text,
        &[TextShadowSpec::glow(pal.title_glow_blue, 4.0, 0.0)],
        true,
        true,
        rt.pixel_scale,
        Some("zh-Hans-CN"),
    );

    push_pixel_text_styled(
        cmds,
        &mut rt.text,
        sub_hint,
        [panel_x + 14.0, panel_y + 34.0, panel_w - 52.0, 18.0],
        &menu_font,
        12.0,
        400,
        1.0,
        0.0,
        "left",
        with_alpha(pal.menu_text, 0.72),
        &[],
        true,
        true,
        rt.pixel_scale,
        None,
    );

    // 关闭按钮
    let close_rect = [panel_x + panel_w - 34.0, panel_y + 10.0, 24.0, 24.0];
    let close_hover = rt.hover_t("expr_editor_close");
    push_bordered_rect(
        cmds,
        close_rect,
        with_alpha(pal.brand_purple_speaker, 0.35 + 0.45 * close_hover),
        pal.menu_glow_hover,
        1.0,
        0.0,
    );
    push_pixel_text_styled(
        cmds,
        &mut rt.text,
        "X",
        close_rect,
        &menu_font,
        14.0,
        700,
        1.0,
        0.0,
        "center",
        pal.menu_text,
        &[],
        true,
        true,
        rt.pixel_scale,
        None,
    );
    rt.hit_regions.push(PixelHitRegion {
        id: "expr_editor_close".into(),
        rect: close_rect,
        clip: None,
        action: HitAction::ExprEditorClose,
        cursor: PixelCursorKind::Click,
        tooltip: None,
        hover_sound: true,
        enabled: true,
    });

    // 分割线
    push_solid_rect(
        cmds,
        [panel_x + 12.0, panel_y + 58.0, panel_w - 24.0, 1.0],
        with_alpha(pal.theme_pink, 0.55),
    );

    if exprs.is_empty() {
        return;
    }

    // 4 列网格动态展示配置的全部表情项
    let cols = 4usize;
    let rows = exprs.len().div_ceil(cols).max(1);
    let grid_x = panel_x + 14.0;
    let grid_y = panel_y + 68.0;
    let grid_w = panel_w - 28.0;
    let grid_h = panel_h - 82.0;
    let gap = 10.0f32;
    let cell_w = (grid_w - gap * (cols - 1) as f32) / cols as f32;
    let cell_h = (grid_h - gap * (rows - 1) as f32) / rows as f32;

    let current_id = current_protagonist_expr_id(rt, state).to_string();
    let portrait_bg = rt.resolve_tex("gui/player/portrait_background.png");

    for (idx, expr) in exprs.iter().enumerate() {
        let expr_id = expr.tag.as_str();
        let zh_label = if expr.label.trim().is_empty() {
            expr_id
        } else {
            expr.label.as_str()
        };
        let col = idx % cols;
        let row = idx / cols;
        let cx = grid_x + col as f32 * (cell_w + gap);
        let cy = grid_y + row as f32 * (cell_h + gap);
        let cell_rect = [cx, cy, cell_w, cell_h];
        let hit_id = format!("expr_cell_{expr_id}");
        let is_current = current_id == expr_id;
        let is_hovered = rt.hovered_id.as_deref() == Some(hit_id.as_str());

        let border_col = if is_hovered {
            pal.menu_glow_hover
        } else if is_current {
            pal.theme_pink
        } else {
            with_alpha(pal.brand_purple_speaker, 0.6)
        };
        let fill_col = if is_hovered {
            with_alpha(pal.theme_pink, 0.22)
        } else if is_current {
            with_alpha(pal.brand_purple_speaker, 0.28)
        } else {
            palette::hex_const(0xCC1E1038)
        };

        push_bordered_rect(
            cmds,
            cell_rect,
            fill_col,
            border_col,
            if is_hovered || is_current { 2.0 } else { 1.0 },
            0.0,
        );

        let thumb_area_h = (cell_h - 34.0).max(32.0);
        let thumb_s = (cell_w - 12.0).min(thumb_area_h - 6.0).max(24.0);
        let thumb_rect = [
            cx + (cell_w - thumb_s) * 0.5,
            cy + 4.0 + (thumb_area_h - thumb_s) * 0.5,
            thumb_s,
            thumb_s,
        ];

        push_pixel_image(cmds, thumb_rect, portrait_bg.clone(), 0.95);
        if let Some([left_expr, right_expr]) = &expr.split_preview {
            let left_tex = rt.resolve_tex(&format_protagonist_avatar_path(&dlg_cfg, left_expr));
            let right_tex = rt.resolve_tex(&format_protagonist_avatar_path(&dlg_cfg, right_expr));
            let half_w = thumb_s * 0.5;
            push_styled_image(
                cmds,
                [thumb_rect[0], thumb_rect[1], half_w, thumb_s],
                [0.0, 0.0, 0.5, 1.0],
                pal.white,
                left_tex,
                Some(false),
                None,
                0.0,
            );
            push_styled_image(
                cmds,
                [thumb_rect[0] + half_w, thumb_rect[1], half_w, thumb_s],
                [0.5, 0.0, 1.0, 1.0],
                pal.white,
                right_tex,
                Some(false),
                None,
                0.0,
            );
        } else {
            let expr_tex = rt.resolve_tex(&format_protagonist_avatar_path(&dlg_cfg, expr_id));
            push_pixel_image(cmds, thumb_rect, expr_tex, 1.0);
        }

        let label_text = format!("{zh_label} · {expr_id}");
        push_pixel_text_styled(
            cmds,
            &mut rt.text,
            &label_text,
            [cx + 3.0, cy + cell_h - 30.0, cell_w - 6.0, 26.0],
            &body_font_zh,
            11.0,
            if is_current { 700 } else { 400 },
            1.1,
            0.0,
            "center",
            if is_current || is_hovered {
                pal.white
            } else {
                pal.menu_text
            },
            &[],
            true,
            false,
            rt.pixel_scale,
            Some("zh-Hans-CN"),
        );

        rt.hit_regions.push(PixelHitRegion {
            id: hit_id,
            rect: cell_rect,
            clip: None,
            action: HitAction::ExprEditorSelect(expr_id.to_string()),
            cursor: PixelCursorKind::Click,
            tooltip: None,
            hover_sound: true,
            enabled: true,
        });
    }
}

// ============================================================================
// 8. 混合光标与 9-Slice 像素 Tooltip（平时原生 OS 光标；悬停 Click / Tooltip 时 GPU 自绘 + mouse_click.gif）
// ============================================================================

/// 按屏幕逻辑点（dp）坐标与尺寸将像素风光标/动效精灵拆分绘制到内容区（`cmds`）与独立顶栏（`top_bar_cmds`），
/// 在两个坐标系下各自按精确 `dp -> virtual` 换算，保证任何窗口尺寸与 DPI 下均零拉伸、零缩水且跨顶栏接缝完全对齐。
#[allow(clippy::too_many_arguments)]
fn push_dp_sprite_split(
    cmds: &mut Vec<UiDrawCommand>,
    top_bar_cmds: &mut Vec<UiDrawCommand>,
    left_dp: f32,
    top_dp: f32,
    w_dp: f32,
    h_dp: f32,
    dp_to_v: (f32, f32),
    top_bar_h_dp: f32,
    dp_to_bar: (f32, f32),
    color: [f32; 4],
    texture: TextureKey,
    anim_elapsed_secs: Option<f32>,
    rotation_rad: f32,
) {
    let has_top_bar = top_bar_h_dp > 0.5;
    if !has_top_bar || top_dp + h_dp > 0.0 {
        push_styled_image(
            cmds,
            [
                left_dp * dp_to_v.0,
                top_dp * dp_to_v.1,
                w_dp * dp_to_v.0,
                h_dp * dp_to_v.1,
            ],
            [0.0, 0.0, 1.0, 1.0],
            color,
            texture.clone(),
            Some(false),
            anim_elapsed_secs,
            rotation_rad,
        );
    }
    if has_top_bar && top_dp < 0.0 {
        push_styled_image(
            top_bar_cmds,
            [
                left_dp * dp_to_bar.0,
                (top_dp + top_bar_h_dp) * dp_to_bar.1,
                w_dp * dp_to_bar.0,
                h_dp * dp_to_bar.1,
            ],
            [0.0, 0.0, 1.0, 1.0],
            color,
            texture,
            Some(false),
            anim_elapsed_secs,
            rotation_rad,
        );
    }
}

/// 按屏幕逻辑点（dp）坐标、尺寸与高斯半径将纯色剪影二维高斯柔影（`UiDrawCommand::IconGlow`）
/// 拆分绘制到内容区（`cmds`）与独立顶栏（`top_bar_cmds`），确保跨顶栏接缝与任意 DPI 下半径一致。
#[allow(clippy::too_many_arguments)]
fn push_dp_icon_glow_split(
    cmds: &mut Vec<UiDrawCommand>,
    top_bar_cmds: &mut Vec<UiDrawCommand>,
    left_dp: f32,
    top_dp: f32,
    w_dp: f32,
    h_dp: f32,
    dp_to_v: (f32, f32),
    top_bar_h_dp: f32,
    dp_to_bar: (f32, f32),
    color: [f32; 4],
    sigma_dp: f32,
    texture: TextureKey,
) {
    if color[3] <= 0.001 || w_dp <= 0.0 || h_dp <= 0.0 {
        return;
    }
    let has_top_bar = top_bar_h_dp > 0.5;
    let pad_dp = if sigma_dp > 0.01 {
        (sigma_dp * 3.0).ceil().max(2.0)
    } else {
        0.0
    };
    if !has_top_bar || top_dp + h_dp + pad_dp > 0.0 {
        let sigma_v = sigma_dp.max(0.0) * ((dp_to_v.0 + dp_to_v.1) * 0.5);
        cmds.push(UiDrawCommand::IconGlow {
            rect: [
                left_dp * dp_to_v.0,
                top_dp * dp_to_v.1,
                w_dp * dp_to_v.0,
                h_dp * dp_to_v.1,
            ],
            color,
            sigma: sigma_v,
            texture: texture.clone(),
        });
    }
    if has_top_bar && top_dp - pad_dp < 0.0 {
        let sigma_bar = sigma_dp.max(0.0) * ((dp_to_bar.0 + dp_to_bar.1) * 0.5);
        top_bar_cmds.push(UiDrawCommand::IconGlow {
            rect: [
                left_dp * dp_to_bar.0,
                (top_dp + top_bar_h_dp) * dp_to_bar.1,
                w_dp * dp_to_bar.0,
                h_dp * dp_to_bar.1,
            ],
            color,
            sigma: sigma_bar,
            texture,
        });
    }
}

/// 悬停游戏内快捷菜单控件时，为纯 GIF 光标（`gui/mouse_click.gif`）叠加的真二维高斯柔和阴影：
/// 按 `gui/mouse.png`（`30×30` 源图最近邻缩放至 `37×37 dp`）逐像素拟合的 0 偏移柔雾阴影
/// （`shaders.wgsl` 7×7 `IconGlow` 核拟合 RMSE = 0.013，直通色 `#150534`、透明度 `0.66`、半径 `2.59 dp`）。
const QUICK_MENU_CURSOR_GIF_SHADOW_COLOR: [f32; 4] =
    [21.0 / 255.0, 5.0 / 255.0, 52.0 / 255.0, 0.66];
const QUICK_MENU_CURSOR_GIF_SHADOW_SIGMA_DP: f32 = 2.59;

/// 判断当前悬停控件是否为游戏内对话框四周的快捷菜单按钮（严格排除菜单空间存档锁/删除等非快捷菜单控件）。
fn is_in_game_quick_menu_hovered(rt: &PixelUiRuntime) -> bool {
    if rt.menu_space.active_tab.is_some()
        || rt.loading.is_some()
        || rt.overlays.confirm_dialog.is_some()
    {
        return false;
    }
    matches!(
        rt.hovered_id.as_deref(),
        Some(
            "dlg_show"
                | "dlg_dontsee"
                | "dlg_qsave"
                | "dlg_qload"
                | "dlg_auto"
                | "dlg_skip"
                | "dlg_pause"
                | "dlg_lock"
                | "dlg_other"
                | "dlg_save"
                | "dlg_load"
                | "dlg_settings"
        )
    )
}

/// 返回指定光标形态对应的静态拖尾纹理、顺时针旋转角（弧度）与是否居中热点（缩放双箭头）。
#[inline]
fn trail_cursor_visual(kind: PixelCursorKind) -> (&'static str, f32, bool) {
    match kind {
        PixelCursorKind::ResizeNS => ("gui/mouse_updown.png", 0.0, true),
        PixelCursorKind::ResizeEW => ("gui/mouse_updown.png", FRAC_PI_2, true),
        PixelCursorKind::ResizeNESW => ("gui/mouse_leftdown2righttop.png", 0.0, true),
        PixelCursorKind::ResizeNWSE => ("gui/mouse_lefttop2rightdown.png", 0.0, true),
        PixelCursorKind::Default
        | PixelCursorKind::Click
        | PixelCursorKind::TooltipOnly
        | PixelCursorKind::Move => ("gui/mouse.png", 0.0, false),
    }
}

/// Layer 11：混合模式像素光标拖尾、点击循环 GIF 与九宫格跟随 Tooltip。
///
/// - 所有非 `TooltipOnly` 状态在移动时于底层绘制 GPU 光标拖尾（最多 7 帧，寿命 180ms，透明度 `0.5 → 0.0`，
///   按屏幕逻辑点 `native_cursor_dp × native_cursor_dp` 换算，最近邻采样）；
/// - `Click`（鼠标在窗内、无 Tooltip）：保持 OS 原生自定义主光标可见（不重复绘 `mouse.png` 防重影），
///   GPU 仅在主光标右侧紧贴（`gap = 0`，垂直居中）叠加无限循环播放的 `gui/mouse_click.gif`（`49×25 dp`）；
/// - `TooltipOnly`（鼠标在窗内、有非空 Tooltip）：隐藏系统主光标并清空拖尾，绘制九宫格 `gui/tooltips.png` 气泡，
///   并以光标点为中心绘制无限循环的 `gui/mouse_click.gif`（`49×25 dp`）；
/// - 其余状态（`Default` / `Move` / `Resize*`）：主光标由 OS 原生光标零延迟负责，GPU 仅负责淡出拖尾。
pub(crate) fn draw_tooltip_and_cursor(
    rt: &mut PixelUiRuntime,
    host: &PixelHostInput,
    top_bar_height_px: f32,
    top_bar_virtual_height: f32,
    cmds: &mut Vec<UiDrawCommand>,
    top_bar_cmds: &mut Vec<UiDrawCommand>,
) {
    if !rt.cursor_in_window {
        return;
    }

    let (logical_w, logical_h) = rt.logical_size();
    let pal = rt.palette;
    let [mx, my] = rt.mouse_pos;
    let dp_to_v = rt.cursor_dp_to_virtual();
    let top_bar_h_dp = if top_bar_height_px > 0.5 && top_bar_virtual_height > 0.5 {
        top_bar_height_px / rt.window_scale_factor.max(0.5)
    } else {
        0.0
    };
    let dp_to_bar = rt.cursor_dp_to_top_bar(top_bar_height_px, top_bar_virtual_height);
    let ptr_x_dp = mx / dp_to_v.0.max(1e-4);
    let ptr_y_dp = if my < 0.0 && top_bar_h_dp > 0.5 {
        my / dp_to_bar.1.max(1e-4)
    } else {
        my / dp_to_v.1.max(1e-4)
    };
    let cursor_dp = rt.native_cursor_dp();

    let cursor_kind = if let Some(edge) = host.window_resize_edge {
        PixelCursorKind::from_resize_edge(edge)
    } else {
        rt.active_cursor
    };

    // 1. 鼠标移动拖尾（位于 Click GIF / Tooltip 下方；TooltipOnly 态不绘制）
    if cursor_kind != PixelCursorKind::TooltipOnly && !rt.cursor_trail.is_empty() {
        let samples: Vec<CursorTrailSample> = rt.cursor_trail.iter().copied().collect();
        let now = rt.clock;
        for sample in samples {
            let age = (now - sample.created_at_secs).max(0.0);
            if age >= CURSOR_TRAIL_LIFETIME_SECS {
                continue;
            }
            let opacity = (CURSOR_TRAIL_MAX_ALPHA * (1.0 - age / CURSOR_TRAIL_LIFETIME_SECS))
                .clamp(0.0, CURSOR_TRAIL_MAX_ALPHA);
            if opacity <= 0.001 {
                continue;
            }
            let (asset_rel, rot_rad, is_resize) = trail_cursor_visual(sample.kind);
            let tex = rt.resolve_tex(asset_rel);
            let half_dp = if is_resize { cursor_dp * 0.5 } else { 0.0 };
            push_dp_sprite_split(
                cmds,
                top_bar_cmds,
                sample.x_dp - half_dp,
                sample.y_dp - half_dp,
                cursor_dp,
                cursor_dp,
                dp_to_v,
                top_bar_h_dp,
                dp_to_bar,
                [1.0, 1.0, 1.0, opacity],
                tex,
                None,
                rot_rad,
            );
        }
    }

    match cursor_kind {
        PixelCursorKind::TooltipOnly => {
            let Some(tip) = rt
                .active_tooltip
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            else {
                return;
            };

            let tip_font = rt.menu_font_stack();
            let measured = rt.text.measure_pixel_text_wrapped(
                &tip,
                f32::INFINITY,
                &tip_font,
                12.0,
                700,
                1.0,
                0.0,
                rt.pixel_scale,
                None,
            );
            let tip_h = 34.0f32;
            let tip_w = 88.0f32.max(measured.max_line_width + 24.0);
            let gap = 8.0f32;

            let gif_left_dp = ptr_x_dp - CLICK_GIF_W_DP * 0.5;
            let gif_top_dp = ptr_y_dp - CLICK_GIF_H_DP * 0.5;
            let click_gif_w_v = CLICK_GIF_W_DP * dp_to_v.0;
            let click_gif_h_v = CLICK_GIF_H_DP * dp_to_v.1;
            let cursor_left = gif_left_dp * dp_to_v.0;
            let cursor_top = gif_top_dp * dp_to_v.1;

            let pref_right = cursor_left + click_gif_w_v + gap;
            let pref_left = cursor_left - gap - tip_w;
            let tip_x = if pref_right + tip_w <= logical_w {
                pref_right
            } else if pref_left >= 0.0 {
                pref_left
            } else {
                pref_right.clamp(0.0, (logical_w - tip_w).max(0.0))
            };
            let min_tip_y = if top_bar_virtual_height > 0.5 {
                -top_bar_virtual_height
            } else {
                0.0
            };
            let tip_y = (cursor_top + (click_gif_h_v - tip_h) * 0.5)
                .clamp(min_tip_y, (logical_h - tip_h).max(min_tip_y));

            let tip_tex = rt.resolve_tex("gui/tooltips.png");
            let click_gif_tex = rt.resolve_tex("gui/mouse_click.gif");

            // 九宫格像素 Tooltip（Assets/gui/tooltips.png 88×34, centerSlice = [28, 10, 32, 14]）
            push_nine_slice_pixel(
                cmds,
                [tip_x, tip_y, tip_w, tip_h],
                tip_tex.clone(),
                [88.0, 34.0],
                [28.0, 10.0, 32.0, 14.0],
                pal.white,
            );
            push_pixel_text_styled(
                cmds,
                &mut rt.text,
                &tip,
                [tip_x + 6.0, tip_y, tip_w - 12.0, tip_h],
                &tip_font,
                12.0,
                700,
                1.0,
                0.0,
                "center",
                pal.neon_magenta_top,
                &[],
                true,
                true,
                rt.pixel_scale,
                None,
            );
            if top_bar_virtual_height > 0.5 && tip_y < 0.0 {
                let bar_tip_y = tip_y + top_bar_virtual_height;
                push_nine_slice_pixel(
                    top_bar_cmds,
                    [tip_x, bar_tip_y, tip_w, tip_h],
                    tip_tex,
                    [88.0, 34.0],
                    [28.0, 10.0, 32.0, 14.0],
                    pal.white,
                );
                push_pixel_text_styled(
                    top_bar_cmds,
                    &mut rt.text,
                    &tip,
                    [tip_x + 6.0, bar_tip_y, tip_w - 12.0, tip_h],
                    &tip_font,
                    12.0,
                    700,
                    1.0,
                    0.0,
                    "center",
                    pal.neon_magenta_top,
                    &[],
                    true,
                    true,
                    rt.pixel_scale,
                    None,
                );
            }

            // 仅悬停游戏内快捷菜单控件时，先于主 GIF 下方绘制与 `gui/mouse.png` 一致的 0 偏移真二维高斯柔和阴影
            // （`IconGlow` 直接采样当前全局无限循环 GIF 动画帧，按 dp 跨顶栏拆分）
            if is_in_game_quick_menu_hovered(rt) {
                push_dp_icon_glow_split(
                    cmds,
                    top_bar_cmds,
                    gif_left_dp,
                    gif_top_dp,
                    CLICK_GIF_W_DP,
                    CLICK_GIF_H_DP,
                    dp_to_v,
                    top_bar_h_dp,
                    dp_to_bar,
                    QUICK_MENU_CURSOR_GIF_SHADOW_COLOR,
                    QUICK_MENU_CURSOR_GIF_SHADOW_SIGMA_DP,
                    click_gif_tex.clone(),
                );
            }

            // Tooltip 态居中绘制无限循环 `gui/mouse_click.gif`（按 dp 精确换算，跨顶栏自动拆分）
            push_dp_sprite_split(
                cmds,
                top_bar_cmds,
                gif_left_dp,
                gif_top_dp,
                CLICK_GIF_W_DP,
                CLICK_GIF_H_DP,
                dp_to_v,
                top_bar_h_dp,
                dp_to_bar,
                pal.white,
                click_gif_tex,
                None,
                0.0,
            );
        }
        PixelCursorKind::Click => {
            // 保留 OS 原生自定义主光标可见（不再 GPU 重复绘 mouse.png 避免重影），
            // 仅在主光标右侧紧贴（gap = 0，垂直居中）叠加无限循环 `gui/mouse_click.gif`（49×25 dp）
            let click_gif_tex = rt.resolve_tex("gui/mouse_click.gif");
            let gif_left_dp = ptr_x_dp + cursor_dp;
            let gif_top_dp = ptr_y_dp + (cursor_dp - CLICK_GIF_H_DP) * 0.5;
            push_dp_sprite_split(
                cmds,
                top_bar_cmds,
                gif_left_dp,
                gif_top_dp,
                CLICK_GIF_W_DP,
                CLICK_GIF_H_DP,
                dp_to_v,
                top_bar_h_dp,
                dp_to_bar,
                pal.white,
                click_gif_tex,
                None,
                0.0,
            );
        }
        PixelCursorKind::Default
        | PixelCursorKind::Move
        | PixelCursorKind::ResizeNS
        | PixelCursorKind::ResizeEW
        | PixelCursorKind::ResizeNESW
        | PixelCursorKind::ResizeNWSE => {}
    }
}

// ============================================================================
// 9 & 10. 覆盖层点击与键盘事件分发
// ============================================================================

pub(crate) fn handle_overlay_action(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    action: &HitAction,
) -> bool {
    match action {
        HitAction::TopBarDrag => {
            rt.push_host_action(PixelHostAction::DragWindow);
            true
        }
        HitAction::WindowResizeEdge(edge) => {
            rt.push_host_action(PixelHostAction::DragResizeWindow(*edge));
            true
        }
        HitAction::TopBarMinimize => {
            rt.push_sound(sfx::CLICK);
            rt.push_host_action(PixelHostAction::MinimizeWindow);
            true
        }
        HitAction::TopBarToggleMaximize => {
            rt.push_sound(sfx::ADJUST);
            rt.push_host_action(PixelHostAction::ToggleMaximizeWindow);
            true
        }
        HitAction::TopBarClose => {
            rt.push_sound(sfx::BACK);
            rt.open_exit_confirm(state);
            true
        }
        HitAction::ConfirmAccept => {
            rt.push_sound(sfx::CLICK);
            if let Some(dialog) = rt.overlays.confirm_dialog.take() {
                match dialog.target {
                    ConfirmTarget::QuitGame => rt.start_loading(LoadingKind::Quit),
                    ConfirmTarget::ReturnToMainMenu => {
                        rt.menu_space.active_tab = None;
                        rt.menu_space.standalone_log = false;
                        rt.push_vm_cmd(UiCommand::ReturnToTitle);
                    }
                    ConfirmTarget::OverwriteSaveSlot(slot_id) => {
                        rt.push_vm_cmd(UiCommand::SaveSlot(slot_id));
                    }
                    ConfirmTarget::DeleteSaveSlot(slot_id) => {
                        rt.push_vm_cmd(UiCommand::DeleteSlot(slot_id));
                    }
                    ConfirmTarget::HistoryJump(idx) => {
                        rt.push_vm_cmd(UiCommand::HistoryJump(idx));
                    }
                    ConfirmTarget::SwitchGraphicsBackend(choice) => {
                        rt.push_vm_cmd(UiCommand::SetGraphicsBackend(choice));
                    }
                    ConfirmTarget::VmConfirm => rt.push_vm_cmd(UiCommand::ConfirmAccept),
                }
            }
            true
        }
        HitAction::ConfirmCancel => {
            rt.push_sound(sfx::BACK);
            if let Some(dialog) = rt.overlays.confirm_dialog.take() {
                if matches!(dialog.target, ConfirmTarget::VmConfirm) {
                    rt.push_vm_cmd(UiCommand::ConfirmCancel);
                }
            }
            true
        }
        HitAction::PopupNo => {
            rt.push_sound(sfx::CLICK);
            let is_countdown = matches!(
                state.extended.as_ref().and_then(|ext| ext.popup.as_ref()),
                Some(SpecialPopupState::Countdown { .. })
            );
            if is_countdown && !state.dialogue.skip_mode {
                rt.trigger_glitch(
                    state,
                    Some(PendingGlitchAction::SubmitVmCommand(UiCommand::PopupConfirm)),
                );
            } else {
                rt.push_vm_cmd(UiCommand::PopupConfirm);
            }
            true
        }
        HitAction::FullscreenTextAdvance => {
            let blocking = active_canvas(state).is_some_and(|c| is_canvas_blocking(rt, c));
            if blocking {
                rt.push_vm_cmd(UiCommand::CanvasComplete);
            } else {
                rt.push_vm_cmd(UiCommand::FullscreenTextAdvance);
            }
            true
        }
        HitAction::ExprEditorSelect(tag) => {
            rt.push_sound(sfx::CLICK);
            let preview_png = rt
                .config
                .dialogue_ext
                .protagonist_expressions
                .iter()
                .find(|e| e.tag == *tag)
                .and_then(|e| e.split_preview.as_ref().map(|[_, right]| right.clone()))
                .unwrap_or_else(|| tag.clone());
            rt.overlays.expr_editor_preview = Some(preview_png);
            if let (Some(script_path), Some(line)) = (
                rt.overlays.expr_editor_script_path.clone(),
                rt.overlays.expr_editor_line,
            ) {
                rt.push_host_action(PixelHostAction::WritePlayerExpressionTag {
                    script_path,
                    line,
                    tag: tag.clone(),
                });
                rt.overlays.expr_editor_status = Some(format!("已写入: {tag}"));
            } else {
                rt.overlays.expr_editor_status = Some(format!("仅预览: {tag}"));
            }
            true
        }
        HitAction::ExprEditorClose => {
            rt.push_sound(sfx::BACK);
            rt.overlays.expr_editor_open = false;
            rt.overlays.expr_editor_preview = None;
            rt.overlays.expr_editor_hovered = None;
            true
        }
        _ => false,
    }
}

pub(crate) fn handle_overlay_key(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    is_dev_mode: bool,
    key: &str,
    shift: bool,
) -> bool {
    // 1. 开发模式 `Shift+H` 切换主角表情编辑器
    if is_dev_mode
        && shift
        && (key.eq_ignore_ascii_case("h") || key == "KeyH")
        && state.in_game
        && state.dialogue.visible
    {
        if rt.overlays.expr_editor_open {
            rt.overlays.expr_editor_open = false;
            rt.overlays.expr_editor_preview = None;
            rt.overlays.expr_editor_hovered = None;
            rt.push_sound(sfx::BACK);
        } else {
            open_expression_editor(rt, state);
            rt.push_sound(sfx::CLICK);
        }
        return true;
    }

    // 2. 表情编辑器 Esc 关闭
    if rt.overlays.expr_editor_open && key == "Escape" {
        rt.overlays.expr_editor_open = false;
        rt.overlays.expr_editor_preview = None;
        rt.overlays.expr_editor_hovered = None;
        rt.push_sound(sfx::BACK);
        return true;
    }

    // 3. 自定义确认弹窗键盘左右切换 + Enter 确认 + Esc 取消
    if let Some(dialog) = rt.overlays.confirm_dialog.clone() {
        match key {
            "Escape" => {
                return handle_overlay_action(rt, state, &HitAction::ConfirmCancel);
            }
            "ArrowLeft" | "Left" => {
                if dialog.mode == ConfirmDialogMode::YesNo {
                    rt.hovered_id = Some("confirm_yes".into());
                    rt.push_sound(sfx::HOVER);
                }
                return true;
            }
            "ArrowRight" | "Right" => {
                if dialog.mode == ConfirmDialogMode::YesNo {
                    rt.hovered_id = Some("confirm_no".into());
                    rt.push_sound(sfx::HOVER);
                }
                return true;
            }
            "Enter" | "NumpadEnter" | "Space" => {
                let act = if dialog.mode == ConfirmDialogMode::YesNo
                    && rt.hovered_id.as_deref() == Some("confirm_no")
                {
                    HitAction::ConfirmCancel
                } else {
                    HitAction::ConfirmAccept
                };
                return handle_overlay_action(rt, state, &act);
            }
            _ => return true,
        }
    }

    // 4. 倒计时 / 结局特殊弹窗按键拦截与确认
    if let Some(popup) = state.extended.as_ref().and_then(|ext| ext.popup.as_ref()) {
        match key {
            "Enter" | "NumpadEnter" | "Space" => {
                if let SpecialPopupState::Countdown {
                    is_opening,
                    opening_echoes,
                    ..
                } = popup
                {
                    let (_, _, show_center) = compute_countdown_opening_stage(
                        *is_opening,
                        opening_echoes.len(),
                        state.dialogue.skip_mode,
                        rt.overlays.countdown_opening_elapsed,
                    );
                    if !show_center {
                        // 快进开场级联回声直接展示居中主弹窗
                        rt.overlays.countdown_opening_elapsed =
                            1.50 + (opening_echoes.len() as f32 + 5.0) * 0.75;
                        return true;
                    }
                }
                return handle_overlay_action(rt, state, &HitAction::PopupNo);
            }
            _ => return true,
        }
    }

    // 5. 阻塞式 ScriptCanvas 按键跳过/结束
    if active_canvas(state).is_some_and(|c| is_canvas_blocking(rt, c)) {
        if matches!(key, "Enter" | "NumpadEnter" | "Space" | "Escape") {
            rt.push_vm_cmd(UiCommand::CanvasComplete);
        }
        return true;
    }

    // 6. 全屏文字演出按键推进
    if state
        .extended
        .as_ref()
        .and_then(|ext| ext.fullscreen_text.as_ref())
        .is_some()
    {
        if matches!(key, "Enter" | "NumpadEnter" | "Space") {
            rt.push_vm_cmd(UiCommand::FullscreenTextAdvance);
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use saki_assets::{CanvasPresetConfig, ProjectConfig, ProtagonistExpressionConfig};
    use saki_renderer::{TextureKey, UiDrawCommand};
    use saki_vm::{
        ActiveScreen, ExtendedSettingsState, ExtendedUiState, FullscreenTextState,
        OpeningEchoSpec, ScriptCanvasState, SpecialPopupState, UiCommand, UiState,
    };

    use super::*;

    fn sample_overlay_config() -> ProjectConfig {
        let mut cfg = ProjectConfig::default();
        cfg.canvas_size = Some([1920, 1080]);
        cfg.pixel_ui.stage_backdrop = Some("Assets/gui/title_background.png".into());
        cfg.pixel_ui.glitch_videos = vec![
            "Assets/gui/glitch_a.webm".into(),
            "Assets/gui/glitch_b.webm".into(),
        ];
        cfg.dialogue_ext.protagonist_speaker_id = Some("protag".into());
        cfg.dialogue_ext.protagonist_display_names = vec!["主角".into(), "Protag".into()];
        cfg.dialogue_ext.protagonist_default_expression = Some("neutral".into());
        cfg.dialogue_ext.protagonist_avatar_template = Some("Assets/gui/player/{expr}.png".into());
        cfg.dialogue_ext.protagonist_expressions = vec![
            ProtagonistExpressionConfig {
                tag: "neutral".into(),
                label: "平常".into(),
                split_preview: None,
            },
            ProtagonistExpressionConfig {
                tag: "happy".into(),
                label: "开心".into(),
                split_preview: None,
            },
            ProtagonistExpressionConfig {
                tag: "sad".into(),
                label: "难过".into(),
                split_preview: None,
            },
            ProtagonistExpressionConfig {
                tag: "neutral_then_shy".into(),
                label: "平常→害羞".into(),
                split_preview: Some(["neutral".into(), "shy".into()]),
            },
        ];
        cfg.script_extensions.canvases.insert(
            "rain_fx".into(),
            CanvasPresetConfig {
                kind: "pixel_rain".into(),
                looping: true,
                blocking: false,
                duration_secs: 4.0,
                layers: Vec::new(),
                aspect_ratio: None,
                height_factor: None,
                start_center_y: None,
                end_center_y: None,
            },
        );
        cfg.script_extensions.canvases.insert(
            "veil_fx".into(),
            CanvasPresetConfig {
                kind: "vignette_veil".into(),
                looping: false,
                blocking: false,
                duration_secs: 0.0,
                layers: Vec::new(),
                aspect_ratio: None,
                height_factor: None,
                start_center_y: None,
                end_center_y: None,
            },
        );
        cfg.script_extensions.canvases.insert(
            "heroine_pan".into(),
            CanvasPresetConfig {
                kind: "character_pan".into(),
                looping: false,
                blocking: true,
                duration_secs: 4.8,
                layers: vec![
                    "Assets/images/characters/alice/pose1.png".into(),
                    "Assets/images/characters/alice/smile.png".into(),
                ],
                aspect_ratio: Some(0.4),
                height_factor: Some(2.7),
                start_center_y: Some(0.2),
                end_center_y: Some(1.42),
            },
        );
        cfg
    }

    fn test_runtime() -> PixelUiRuntime {
        let mut rt = PixelUiRuntime::new(
            Vec::new(),
            None,
            PathBuf::new(),
            Arc::new(sample_overlay_config()),
        );
        rt.dismiss_loading_for_test();
        rt
    }

    #[test]
    fn top_bar_renders_buttons_and_triggers_actions() {
        let mut rt = test_runtime();
        let mut state = UiState::default();
        state.screen = ActiveScreen::MainMenu;
        let host = PixelHostInput {
            is_fullscreen: false,
            ..Default::default()
        };

        let out = rt.build_frame(&state, &host);
        assert!(out.top_bar_height_px >= 30.0);
        assert!(out.top_bar_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::StyledQuad {
                texture: Some(TextureKey::Asset(p)),
                ..
            } if p.contains("gui/windows/bar.png")
        )));
        assert!(out.top_bar_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::StyledQuad {
                texture: Some(TextureKey::Asset(p)),
                ..
            } if p.contains("gui/windows/fullscreen.png")
        )));
        // 最大化窗口态显示还原图标 windows.png，且点击中间按钮发射 ToggleMaximizeWindow 还原窗口
        let host_max = PixelHostInput {
            is_fullscreen: false,
            is_maximized: true,
            ..Default::default()
        };
        let out_max = rt.build_frame(&state, &host_max);
        assert!(out_max.top_bar_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::StyledQuad {
                texture: Some(TextureKey::Asset(p)),
                ..
            } if p.contains("gui/windows/windows.png")
        )));
        let max_btn_max_state = rt
            .hit_regions
            .iter()
            .find(|r| r.id == "topbar_maximize" && r.action == HitAction::TopBarToggleMaximize)
            .expect("最大化态应注册 topbar_maximize 热区")
            .rect;
        rt.pending_host_actions.clear();
        rt.handle_pointer_down(
            [
                max_btn_max_state[0] + max_btn_max_state[2] * 0.5,
                max_btn_max_state[1] + max_btn_max_state[3] * 0.5,
            ],
            false,
            &state,
        );
        assert_eq!(
            rt.pending_host_actions,
            vec![PixelHostAction::ToggleMaximizeWindow]
        );
        assert!(
            !rt.pending_host_actions
                .contains(&PixelHostAction::ToggleFullscreen)
        );

        // 恢复普通窗口帧供下方热区检查
        let _ = rt.build_frame(&state, &host);
        assert!(rt.hit_regions.iter().any(|r| r.action == HitAction::TopBarDrag));
        assert!(rt.hit_regions.iter().any(|r| r.action == HitAction::TopBarMinimize));
        assert!(
            rt.hit_regions
                .iter()
                .any(|r| r.id == "topbar_maximize" && r.action == HitAction::TopBarToggleMaximize)
        );
        assert!(rt.hit_regions.iter().any(|r| r.action == HitAction::TopBarClose));

        let max_rect = rt
            .hit_regions
            .iter()
            .find(|r| r.action == HitAction::TopBarToggleMaximize)
            .unwrap()
            .rect;
        rt.pending_host_actions.clear();
        rt.handle_pointer_down(
            [
                max_rect[0] + max_rect[2] * 0.5,
                max_rect[1] + max_rect[3] * 0.5,
            ],
            false,
            &state,
        );
        assert_eq!(
            rt.pending_host_actions,
            vec![PixelHostAction::ToggleMaximizeWindow]
        );
        assert!(
            !rt.pending_host_actions
                .contains(&PixelHostAction::ToggleFullscreen)
        );

        let close_rect = rt
            .hit_regions
            .iter()
            .find(|r| r.action == HitAction::TopBarClose)
            .unwrap()
            .rect;
        rt.handle_pointer_down(
            [close_rect[0] + 4.0, close_rect[1] + 4.0],
            false,
            &state,
        );
        assert!(rt.overlays.confirm_dialog.is_some());
    }

    #[test]
    fn script_canvases_rain_veil_and_character_pan() {
        assert_eq!(pixel_rain_drops().len(), 190);

        let mut rt = test_runtime();
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::Dialogue;

        // 1. pixel_rain via preset kind
        state.extended = Some(ExtendedUiState {
            active_canvas: Some(ScriptCanvasState {
                id: "rain_fx".into(),
                started_at_secs: 0.0,
                elapsed: 1.2,
                duration: 4.0,
                blocking: false,
                looping: true,
                progress: 0.3,
                revision: 1,
            }),
            ..Default::default()
        });
        let out_rain = rt.build_frame(&state, &PixelHostInput::default());
        assert!(
            out_rain
                .commands
                .iter()
                .filter(|c| matches!(c, UiDrawCommand::StyledQuad { texture: None, .. }))
                .count()
                > 100
        );

        // 2. vignette_veil via preset kind
        state.extended.as_mut().unwrap().active_canvas = Some(ScriptCanvasState {
            id: "veil_fx".into(),
            started_at_secs: 0.0,
            elapsed: 0.0,
            duration: 0.0,
            blocking: false,
            looping: false,
            progress: 0.0,
            revision: 2,
        });
        let out_veil = rt.build_frame(&state, &PixelHostInput::default());
        assert!(
            out_veil
                .commands
                .iter()
                .any(|c| matches!(c, UiDrawCommand::Vignette { .. }))
        );

        // 3. character_pan 到 4.8s 自动发 CanvasComplete
        state.extended.as_mut().unwrap().active_canvas = Some(ScriptCanvasState {
            id: "heroine_pan".into(),
            started_at_secs: 0.0,
            elapsed: 4.8,
            duration: 4.8,
            blocking: true,
            looping: false,
            progress: 1.0,
            revision: 3,
        });
        let out_scan = rt.build_frame(&state, &PixelHostInput::default());
        assert!(out_scan.vm_commands.contains(&UiCommand::CanvasComplete));
    }

    #[test]
    fn fullscreen_text_vertical_and_advance() {
        let mut rt = test_runtime();
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::Dialogue;
        state.extended = Some(ExtendedUiState {
            fullscreen_text: Some(FullscreenTextState {
                text: "六月\n盛夏".into(),
                direction: "vertical-rl".into(),
                anim: "statusgrow".into(),
                duration: Some(6.0),
                elapsed: 2.0,
                stroke: Some("#FFFEFEFE".into()),
                stroke_width: 3.0,
                typewriter: true,
                visible_chars: 3,
                ..Default::default()
            }),
            ..Default::default()
        });

        let out = rt.build_frame(&state, &PixelHostInput::default());
        assert!(
            out.commands
                .iter()
                .any(|c| matches!(c, UiDrawCommand::GlyphRun { glyphs } if !glyphs.is_empty()))
        );

        rt.handle_key_down("Enter", false, &state, false);
        let out2 = rt.build_frame(&state, &PixelHostInput::default());
        assert!(
            out2.vm_commands
                .contains(&UiCommand::FullscreenTextAdvance)
        );
    }

    #[test]
    fn countdown_opening_echoes_and_dead_end_sfx() {
        assert_eq!(compute_countdown_opening_stage(true, 7, false, 0.5), (0, false, false));
        assert_eq!(compute_countdown_opening_stage(true, 7, false, 1.55), (1, false, false));
        assert_eq!(compute_countdown_opening_stage(true, 7, false, 6.8), (7, true, false));
        assert_eq!(compute_countdown_opening_stage(true, 7, false, 7.6), (7, false, false));
        assert_eq!(compute_countdown_opening_stage(true, 7, false, 10.0), (7, false, true));
        assert_eq!(compute_countdown_opening_stage(true, 7, true, 0.0), (7, false, true));

        let mut rt = test_runtime();
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::Dialogue;
        state.extended = Some(ExtendedUiState {
            popup: Some(SpecialPopupState::Countdown {
                days: 30,
                progress: 10,
                target_label: "status_popup_opening".into(),
                label: "剩余30天".into(),
                is_opening: true,
                echo_count: 2,
                opening_echoes: vec![
                    OpeningEchoSpec {
                        days: 100,
                        dx: -0.2,
                        dy: -0.2,
                    },
                    OpeningEchoSpec {
                        days: 50,
                        dx: 0.2,
                        dy: 0.2,
                    },
                ],
                seq: 1,
            }),
            ..Default::default()
        });
        let _ = rt.build_frame(&state, &PixelHostInput::default());

        state.extended = Some(ExtendedUiState {
            popup: Some(SpecialPopupState::DeadEnd {
                raw_caption: "NO|DEAD END".into(),
                title: "DEAD END".into(),
                subtitle: "无法逃离".into(),
                body: String::new(),
                target_label: "dead_end_popup_1".into(),
                seq: 1,
                sfx_path: Some("Assets/sound/dead_end.wav".into()),
            }),
            ..Default::default()
        });

        let out = rt.build_frame(&state, &PixelHostInput::default());
        assert!(out.vm_commands.contains(&UiCommand::TriggerPopupSfx));

        // 确认结局弹窗发送 PopupConfirm
        rt.glitch.active = false;
        rt.handle_key_down("Enter", false, &state, false);
        let out2 = rt.build_frame(&state, &PixelHostInput::default());
        assert!(out2.vm_commands.contains(&UiCommand::PopupConfirm));
    }

    #[test]
    fn fps_overlay_expression_editor_and_cursor_tooltip() {
        let mut rt = test_runtime();
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::Dialogue;
        state.dialogue.visible = true;
        state.dialogue.speaker = "主角".into();
        state.dialogue.speaker_id = "protag".into();
        state.extended = Some(ExtendedUiState {
            settings: ExtendedSettingsState {
                show_fps_overlay: true,
                ..Default::default()
            },
            is_protagonist_speaking: true,
            ..Default::default()
        });

        // 1. Shift+H 打开配置的 4 项表情编辑器并回写标签
        rt.overlays.expr_editor_script_path = Some("GameScript/labels/chapter_01.sks".into());
        rt.overlays.expr_editor_line = Some(42);
        rt.handle_key_down("H", true, &state, true);
        assert!(rt.overlays.expr_editor_open);

        let host = PixelHostInput {
            is_dev_mode: true,
            window_resize_edge: Some(ResizeEdge::East),
            dt: 1.0 / 60.0,
            fps: 60.0,
            ..Default::default()
        };
        let out = rt.build_frame(&state, &host);
        let expr_cells = rt
            .hit_regions
            .iter()
            .filter(|r| matches!(r.action, HitAction::ExprEditorSelect(_)))
            .count();
        assert_eq!(expr_cells, 4);
        // 混合光标模式：四向缩放边缘时保持原生 OS 光标（cursor_visible == true）且零 GPU 光标自绘
        assert!(out.cursor_visible);
        assert!(rt.current_cursor_visible(host.window_resize_edge));
        assert_eq!(out.active_cursor, PixelCursorKind::ResizeEW);
        let find_cursor_quad = |cmds: &[UiDrawCommand], needle: &str| {
            cmds.iter().find_map(|c| match c {
                UiDrawCommand::StyledQuad {
                    rect,
                    texture: Some(TextureKey::Asset(p) | TextureKey::FilePath(p)),
                    anim_elapsed_secs,
                    ..
                } if p.contains(needle) => Some((*rect, *anim_elapsed_secs)),
                _ => None,
            })
        };
        let has_gpu_cursor_sprite = |cmds: &[UiDrawCommand]| {
            cmds.iter().any(|c| match c {
                UiDrawCommand::StyledQuad {
                    texture: Some(TextureKey::Asset(p) | TextureKey::FilePath(p)),
                    ..
                }
                | UiDrawCommand::Quad {
                    texture: Some(TextureKey::Asset(p) | TextureKey::FilePath(p)),
                    ..
                }
                | UiDrawCommand::RotatedQuad {
                    texture: Some(TextureKey::Asset(p) | TextureKey::FilePath(p)),
                    ..
                } => {
                    p.contains("mouse.png")
                        || p.contains("mouse_updown.png")
                        || p.contains("mouse_left")
                        || p.contains("mouse_click.gif")
                }
                _ => false,
            })
        };
        assert!(!has_gpu_cursor_sprite(&out.commands));
        assert!(!has_gpu_cursor_sprite(&out.top_bar_commands));

        // 2. 验证 4 向缩放边缘、Default / Move / Click / TooltipOnly 混合光标状态与 GPU 绘制指令
        let mut edge_host = host.clone();
        for (edge, expected) in [
            (ResizeEdge::North, PixelCursorKind::ResizeNS),
            (ResizeEdge::South, PixelCursorKind::ResizeNS),
            (ResizeEdge::West, PixelCursorKind::ResizeEW),
            (ResizeEdge::NorthEast, PixelCursorKind::ResizeNESW),
            (ResizeEdge::SouthWest, PixelCursorKind::ResizeNESW),
            (ResizeEdge::NorthWest, PixelCursorKind::ResizeNWSE),
            (ResizeEdge::SouthEast, PixelCursorKind::ResizeNWSE),
        ] {
            edge_host.window_resize_edge = Some(edge);
            let o = rt.build_frame(&state, &edge_host);
            assert!(o.cursor_visible);
            assert!(rt.current_cursor_visible(Some(edge)));
            assert_eq!(o.active_cursor, expected);
            assert!(!has_gpu_cursor_sprite(&o.commands));
            assert!(!has_gpu_cursor_sprite(&o.top_bar_commands));
        }

        // 无缩放边缘且鼠标在空白处 -> Default（cursor_visible == true 且零 GPU 光标指令）
        edge_host.window_resize_edge = None;
        rt.handle_pointer_move([50.0, 50.0], &state);
        assert!(rt.current_cursor_visible(None));
        let out_default = rt.build_frame(&state, &edge_host);
        assert!(out_default.cursor_visible);
        assert_eq!(out_default.active_cursor, PixelCursorKind::Default);
        assert!(!has_gpu_cursor_sprite(&out_default.commands));
        assert!(!has_gpu_cursor_sprite(&out_default.top_bar_commands));

        // 悬停在表情编辑器可选格子（Click）-> 保留系统自定义光标（cursor_visible == true），
        // GPU 不再重复绘主箭头 mouse.png，仅在右侧紧贴绘制 49×25 dp 无限循环 mouse_click.gif
        let cell_rect = rt
            .hit_regions
            .iter()
            .find(|r| matches!(r.action, HitAction::ExprEditorSelect(_)))
            .expect("expr editor cell")
            .rect;
        let click_pos = [
            cell_rect[0] + cell_rect[2] * 0.5,
            cell_rect[1] + cell_rect[3] * 0.5,
        ];
        rt.clear_cursor_trail();
        rt.handle_pointer_move(click_pos, &state);
        assert!(rt.current_cursor_visible(None));
        let out_click_1 = rt.build_frame(&state, &edge_host);
        assert!(out_click_1.cursor_visible);
        assert_eq!(out_click_1.active_cursor, PixelCursorKind::Click);
        assert!(out_click_1.needs_redraw);
        // Click 态不于当前光标位置重复绘制主箭头 mouse.png（拖尾位于旧位置 [50, 50]）
        assert!(
            !out_click_1.commands.iter().any(|c| matches!(
                c,
                UiDrawCommand::StyledQuad {
                    rect,
                    texture: Some(TextureKey::Asset(p) | TextureKey::FilePath(p)),
                    ..
                } if p.contains("mouse.png")
                    && (rect[0] - click_pos[0]).abs() < 1e-2
                    && (rect[1] - click_pos[1]).abs() < 1e-2
            )),
            "Click 态不得在当前光标位置重复绘制主指针 mouse.png"
        );
        let (gif_rect_1, gif_t1) = find_cursor_quad(&out_click_1.commands, "mouse_click.gif")
            .expect("Click 应绘制 gui/mouse_click.gif");
        assert!((gif_rect_1[0] - (click_pos[0] + 37.0)).abs() < 1e-3);
        assert!((gif_rect_1[1] - (click_pos[1] + (37.0 - 25.0) * 0.5)).abs() < 1e-3);
        assert!((gif_rect_1[2] - 49.0).abs() < 1e-3);
        assert!((gif_rect_1[3] - 25.0).abs() < 1e-3);
        assert_eq!(gif_t1, None, "mouse_click.gif 应传 None 走全局无限循环播放");

        // 持续悬停下一帧：`mouse_click.gif` 维持 None 无限循环不卡末帧
        let out_click_2 = rt.build_frame(&state, &edge_host);
        let (_, gif_t2) = find_cursor_quad(&out_click_2.commands, "mouse_click.gif")
            .expect("Click 第二帧应继续绘制 gui/mouse_click.gif");
        assert_eq!(gif_t2, None);

        // 悬停在顶部无边框栏按钮（y < 0）：同步输出到 top_bar_commands 避免在顶栏上消失
        let topbar_close_rect = rt
            .hit_regions
            .iter()
            .find(|r| r.action == HitAction::TopBarClose)
            .expect("topbar close button")
            .rect;
        rt.clear_cursor_trail();
        rt.handle_pointer_move(
            [
                topbar_close_rect[0] + topbar_close_rect[2] * 0.5,
                topbar_close_rect[1] + topbar_close_rect[3] * 0.5,
            ],
            &state,
        );
        let out_topbar_click = rt.build_frame(&state, &edge_host);
        assert!(out_topbar_click.cursor_visible);
        assert_eq!(out_topbar_click.active_cursor, PixelCursorKind::Click);
        let (_, topbar_gif_t) = find_cursor_quad(&out_topbar_click.top_bar_commands, "mouse_click.gif")
            .expect("顶栏 Click 按钮应于 top_bar_commands 绘制 mouse_click.gif");
        assert_eq!(topbar_gif_t, None);

        // 鼠标移出窗口时立即恢复系统光标可见并清空拖尾与计时
        rt.set_cursor_in_window(false);
        assert!(rt.current_cursor_visible(None));
        let out_outside = rt.build_frame(&state, &edge_host);
        assert!(out_outside.cursor_visible);
        assert_eq!(rt.overlays.cursor_click_gif_elapsed, 0.0);
        assert!(rt.cursor_trail.is_empty());
        assert!(!has_gpu_cursor_sprite(&out_outside.commands));
        assert!(!has_gpu_cursor_sprite(&out_outside.top_bar_commands));
        rt.set_cursor_in_window(true);

        // 打开窗口态菜单空间并悬停标题栏拖拽区 -> Move（原生光标可见、无 mouse_click.gif、GIF 计时清零）
        rt.overlays.expr_editor_open = false;
        rt.menu_space.active_tab = Some(crate::pixel_ui::MenuSpaceTab::Settings);
        state.screen = saki_vm::ActiveScreen::Settings;
        let _ = rt.build_frame(&state, &edge_host);
        if let Some(drag_region) = rt
            .hit_regions
            .iter()
            .find(|r| r.cursor == PixelCursorKind::Move)
        {
            let dr = drag_region.rect;
            rt.handle_pointer_move([dr[0] + dr[2] * 0.5, dr[1] + dr[3] * 0.5], &state);
            assert!(rt.current_cursor_visible(None));
            let out_move = rt.build_frame(&state, &edge_host);
            assert!(out_move.cursor_visible);
            assert_eq!(out_move.active_cursor, PixelCursorKind::Move);
            assert_eq!(rt.overlays.cursor_click_gif_elapsed, 0.0);
            assert!(find_cursor_quad(&out_move.commands, "mouse_click.gif").is_none());
        }

        // 切回对话界面，验证带 Tooltip 控件触发 TooltipOnly：隐藏系统光标、清空拖尾，绘制九宫格 tooltips.png + 循环 mouse_click.gif
        rt.menu_space.active_tab = None;
        state.screen = saki_vm::ActiveScreen::Dialogue;
        let _ = rt.build_frame(&state, &edge_host);
        let tip_region = rt
            .hit_regions
            .iter()
            .find(|r| r.tooltip.as_deref().is_some_and(|t| !t.trim().is_empty()))
            .cloned()
            .expect("dialogue control with tooltip");
        rt.handle_pointer_move(
            [
                tip_region.rect[0] + tip_region.rect[2] * 0.5,
                tip_region.rect[1] + tip_region.rect[3] * 0.5,
            ],
            &state,
        );
        assert!(!rt.current_cursor_visible(None));
        let out_tip = rt.build_frame(&state, &edge_host);
        assert!(!out_tip.cursor_visible);
        assert_eq!(out_tip.active_cursor, PixelCursorKind::TooltipOnly);
        assert!(rt.cursor_trail.is_empty());
        assert!(find_cursor_quad(&out_tip.commands, "mouse.png").is_none());
        let (_, tip_gif_t) = find_cursor_quad(&out_tip.commands, "mouse_click.gif")
            .expect("TooltipOnly 应绘制居中 gui/mouse_click.gif");
        assert_eq!(tip_gif_t, None);
        assert!(out_tip.commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::StyledQuad {
                texture: Some(TextureKey::Asset(p) | TextureKey::FilePath(p)),
                ..
            } if p.contains("tooltips.png")
        )));

        // 恢复表情编辑器并点击 `neutral_then_shy` 发出 WritePlayerExpressionTag 并预览 split_preview[1] ("shy")
        rt.overlays.expr_editor_open = true;
        let handled = handle_overlay_action(
            &mut rt,
            &state,
            &HitAction::ExprEditorSelect("neutral_then_shy".into()),
        );
        assert!(handled);
        assert_eq!(rt.overlays.expr_editor_preview.as_deref(), Some("shy"));
        let out2 = rt.build_frame(&state, &host);
        assert!(
            out2.host_actions
                .contains(&PixelHostAction::WritePlayerExpressionTag {
                    script_path: "GameScript/labels/chapter_01.sks".into(),
                    line: 42,
                    tag: "neutral_then_shy".into(),
                })
        );
    }

    #[test]
    fn quick_menu_tooltip_cursor_gif_draws_dark_offset_shadow_only_for_quick_menu() {
        let mut rt = test_runtime();
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::Dialogue;
        state.dialogue.visible = true;
        state.dialogue.text = "测试对白".into();
        state.dialogue.full_text = "测试对白".into();
        state.choices = vec![saki_vm::ChoiceItem {
            index: 0,
            caption: "选项A".into(),
        }];

        let host = PixelHostInput {
            dt: 1.0 / 60.0,
            ..Default::default()
        };
        let _ = rt.build_frame(&state, &host);

        let collect_click_gif_quads =
            |cmds: &[UiDrawCommand]| -> Vec<(usize, [f32; 4], [f32; 4], Option<f32>)> {
                cmds.iter()
                    .enumerate()
                    .filter_map(|(idx, c)| match c {
                        UiDrawCommand::StyledQuad {
                            rect,
                            color,
                            texture: Some(TextureKey::Asset(p) | TextureKey::FilePath(p)),
                            anim_elapsed_secs,
                            ..
                        } if p.contains("mouse_click.gif") => {
                            Some((idx, *rect, *color, *anim_elapsed_secs))
                        }
                        _ => None,
                    })
                    .collect()
            };
        let collect_click_gif_glows =
            |cmds: &[UiDrawCommand]| -> Vec<(usize, [f32; 4], [f32; 4], f32)> {
                cmds.iter()
                    .enumerate()
                    .filter_map(|(idx, c)| match c {
                        UiDrawCommand::IconGlow {
                            rect,
                            color,
                            sigma,
                            texture: TextureKey::Asset(p) | TextureKey::FilePath(p),
                        } if p.contains("mouse_click.gif") => Some((idx, *rect, *color, *sigma)),
                        _ => None,
                    })
                    .collect()
            };

        // 1. 悬停游戏内快捷菜单按钮（如 dlg_qsave）-> TooltipOnly：
        //    在主白色 gui/mouse_click.gif 之前应先绘制 1 层与 gui/mouse.png 一致的 0 偏移真二维高斯柔影（IconGlow）
        let qsave_rect = rt
            .hit_regions
            .iter()
            .find(|r| r.id == "dlg_qsave")
            .expect("应注册游戏内快捷菜单 dlg_qsave 热区")
            .rect;
        rt.handle_pointer_move(
            [
                qsave_rect[0] + qsave_rect[2] * 0.5,
                qsave_rect[1] + qsave_rect[3] * 0.5,
            ],
            &state,
        );
        let out_quick = rt.build_frame(&state, &host);
        assert_eq!(out_quick.active_cursor, PixelCursorKind::TooltipOnly);
        let quick_gifs = collect_click_gif_quads(&out_quick.commands);
        let quick_glows = collect_click_gif_glows(&out_quick.commands);
        assert_eq!(
            quick_gifs.len(),
            1,
            "悬停游戏内快捷菜单应只输出 1 个主白色 mouse_click.gif Quad，实际={quick_gifs:?}"
        );
        assert_eq!(
            quick_glows.len(),
            1,
            "悬停游戏内快捷菜单应输出 1 层 IconGlow 二维高斯柔影，实际={quick_glows:?}"
        );
        let (main_idx, main_rect, main_col, main_anim) = quick_gifs[0];
        let (glow_idx, glow_rect, glow_col, glow_sigma) = quick_glows[0];
        assert!(
            glow_idx < main_idx,
            "高斯阴影 IconGlow 必须位于主白色 mouse_click.gif 之前"
        );
        assert_eq!(main_col, rt.palette.white, "主 mouse_click.gif 应为白色主体");
        assert_eq!(main_anim, None);
        assert_eq!(
            glow_col, QUICK_MENU_CURSOR_GIF_SHADOW_COLOR,
            "阴影色应严格对齐 gui/mouse.png 拟合的柔和深紫色 #150534@0.66，实际={glow_col:?}"
        );
        let dp_to_v = rt.cursor_dp_to_virtual();
        let expected_sigma =
            QUICK_MENU_CURSOR_GIF_SHADOW_SIGMA_DP * ((dp_to_v.0 + dp_to_v.1) * 0.5);
        assert!(
            (glow_sigma - expected_sigma).abs() < 1e-3,
            "高斯阴影 sigma 应按 dp 精确换算为 {expected_sigma}，实际={glow_sigma}"
        );
        for i in 0..4 {
            assert!(
                (glow_rect[i] - main_rect[i]).abs() < 1e-3,
                "0 偏移对称高斯阴影矩形应与主 GIF 完全重合，glow={glow_rect:?}, main={main_rect:?}"
            );
        }

        // 2. 悬停普通 Click 按钮（如游戏内分支选项 branch_choice_0）-> 不应额外输出高斯阴影
        let choice_rect = rt
            .hit_regions
            .iter()
            .find(|r| r.id == "branch_choice_0")
            .expect("应注册 branch_choice_0 热区")
            .rect;
        rt.handle_pointer_move(
            [
                choice_rect[0] + choice_rect[2] * 0.5,
                choice_rect[1] + choice_rect[3] * 0.5,
            ],
            &state,
        );
        let out_click = rt.build_frame(&state, &host);
        assert_eq!(out_click.active_cursor, PixelCursorKind::Click);
        let click_gifs = collect_click_gif_quads(&out_click.commands);
        let click_glows = collect_click_gif_glows(&out_click.commands);
        assert_eq!(
            click_gifs.len(),
            1,
            "普通 Click 悬停应仅输出 1 个主 mouse_click.gif"
        );
        assert!(
            click_glows.is_empty(),
            "普通 Click 悬停不应额外输出快捷菜单高斯阴影，实际={click_glows:?}"
        );
        assert_eq!(click_gifs[0].2, rt.palette.white);

        // 3. 打开菜单空间（存档页）并悬停非快捷菜单的带 Tooltip 控件（如存档槽锁按钮）->
        //    即使处于 TooltipOnly，也绝不应额外输出快捷菜单阴影
        state.screen = ActiveScreen::Save;
        rt.menu_space.active_tab = Some(crate::pixel_ui::MenuSpaceTab::Save);
        state.save_slots = vec![saki_vm::SaveSlotInfo {
            slot_id: "1".into(),
            page: 1,
            index_in_page: 0,
            exists: true,
            save_name: "存档1".into(),
            excerpt: "测试存档".into(),
            timestamp: "2026-01-01 12:00".into(),
            thumbnail_path: None,
            thumbnail_png: None,
            is_legacy: false,
            is_locked: false,
        }];
        let _ = rt.build_frame(&state, &host);
        // 先悬停到存档卡片上触发 in_card_group，使锁定/删除两个非快捷菜单 Tooltip 按钮出现
        let slot_card_rect = rt
            .hit_regions
            .iter()
            .find(|r| matches!(r.action, HitAction::SaveSlotClick { .. }))
            .expect("存档菜单应注册 SaveSlotClick 卡片热区")
            .rect;
        rt.handle_pointer_move(
            [
                slot_card_rect[0] + slot_card_rect[2] * 0.5,
                slot_card_rect[1] + slot_card_rect[3] * 0.5,
            ],
            &state,
        );
        let _ = rt.build_frame(&state, &host);
        let _ = rt.build_frame(&state, &host);
        let slot_tip_region = rt
            .hit_regions
            .iter()
            .find(|r| {
                r.tooltip.as_deref().is_some_and(|t| !t.trim().is_empty())
                    && !r.id.starts_with("dlg_")
            })
            .cloned()
            .expect("存档菜单应注册非快捷菜单的带 Tooltip 控件（锁/删除）");
        rt.handle_pointer_move(
            [
                slot_tip_region.rect[0] + slot_tip_region.rect[2] * 0.5,
                slot_tip_region.rect[1] + slot_tip_region.rect[3] * 0.5,
            ],
            &state,
        );
        let out_menu_tip = rt.build_frame(&state, &host);
        assert_eq!(out_menu_tip.active_cursor, PixelCursorKind::TooltipOnly);
        let menu_tip_gifs = collect_click_gif_quads(&out_menu_tip.commands);
        let menu_tip_glows = collect_click_gif_glows(&out_menu_tip.commands);
        assert_eq!(
            menu_tip_gifs.len(),
            1,
            "非快捷菜单的 TooltipOnly 控件应仅输出 1 个主 mouse_click.gif，实际={menu_tip_gifs:?}"
        );
        assert!(
            menu_tip_glows.is_empty(),
            "非快捷菜单的 TooltipOnly 控件不应额外绘制快捷菜单高斯阴影，实际={menu_tip_glows:?}"
        );
        assert_eq!(menu_tip_gifs[0].2, rt.palette.white);
    }

    #[test]
    fn branch_choice_hover_keeps_and_recolors_glow_shadow() {
        let mut rt = test_runtime();
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::Dialogue;
        state.dialogue.visible = true;
        state.choices = vec![
            saki_vm::ChoiceItem {
                index: 0,
                caption: "选项一".into(),
            },
            saki_vm::ChoiceItem {
                index: 1,
                caption: "选项二".into(),
            },
        ];

        let host = PixelHostInput {
            dt: 0.2,
            ..Default::default()
        };

        let collect_choice_glows = |cmds: &[UiDrawCommand]| -> Vec<([f32; 4], [f32; 4], f32)> {
            cmds.iter()
                .filter_map(|c| match c {
                    UiDrawCommand::IconGlow {
                        rect,
                        color,
                        sigma,
                        texture: TextureKey::Asset(p) | TextureKey::FilePath(p),
                    } if p.contains("branch_button") => Some((*rect, *color, *sigma)),
                    _ => None,
                })
                .collect()
        };

        // 1. 默认态（未悬停）：每个选项均绘制 2 层 IconGlow（共 4 层），颜色为 choice_glow_default (#FFE639D7)
        rt.handle_pointer_move([10.0, 10.0], &state);
        let out_default = rt.build_frame(&state, &host);
        let default_glows = collect_choice_glows(&out_default.commands);
        assert_eq!(
            default_glows.len(),
            4,
            "2 个选项默认态应各输出 2 层 IconGlow 阴影"
        );
        let def_rgb = rt.palette.choice_glow_default;
        let hov_rgb = rt.palette.menu_glow_hover;
        for &(_, col, sig) in &default_glows[..2] {
            assert!((col[0] - def_rgb[0]).abs() < 1e-3);
            assert!((col[1] - def_rgb[1]).abs() < 1e-3);
            assert!((col[2] - def_rgb[2]).abs() < 1e-3);
            assert!(col[3] > 0.15, "默认态阴影透明度应清晰可见，实际={}", col[3]);
            assert!(sig > 0.5);
        }
        let default_outer_sigma = default_glows[0].2;
        let default_inner_sigma = default_glows[1].2;

        // 2. 悬停第 1 个选项并推进 200ms 完成 120ms 悬停插值（ht = 1.0）：
        //    阴影必须保留（仍是 2 层 IconGlow），颜色变为 menu_glow_hover (#FFEAD5EA)，
        //    sigma 按原版 _hoverStrokeScale (1.3×) 扩张且不透明度保持清晰可见（绝不消失）
        let choice0_rect = rt
            .hit_regions
            .iter()
            .find(|r| r.id == "branch_choice_0")
            .expect("应注册 branch_choice_0 热区")
            .rect;
        rt.handle_pointer_move(
            [
                choice0_rect[0] + choice0_rect[2] * 0.5,
                choice0_rect[1] + choice0_rect[3] * 0.5,
            ],
            &state,
        );
        let _ = rt.build_frame(&state, &host);
        // 单帧 dt 钳位上限 0.1s，需推进 2 帧完成 120ms 悬停插值使 ht 达到 1.0
        let _ = rt.build_frame(&state, &host);
        let out_hover = rt.build_frame(&state, &host);
        let hover_glows = collect_choice_glows(&out_hover.commands);
        assert_eq!(
            hover_glows.len(),
            4,
            "悬停选项时阴影不得消失，2 个选项仍应输出 4 层 IconGlow"
        );

        // 第 1 个选项（前 2 层：outer、inner）已完全变色为 hover 色 (#FFEAD5EA) 且清晰可见
        let (hov_outer_col, hov_outer_sig) = (hover_glows[0].1, hover_glows[0].2);
        let (hov_inner_col, hov_inner_sig) = (hover_glows[1].1, hover_glows[1].2);
        for col in [hov_outer_col, hov_inner_col] {
            assert!(
                (col[0] - hov_rgb[0]).abs() < 1e-3
                    && (col[1] - hov_rgb[1]).abs() < 1e-3
                    && (col[2] - hov_rgb[2]).abs() < 1e-3,
                "悬停态阴影 RGB 应变为原版悬停色 #FFEAD5EA ({hov_rgb:?})，实际={col:?}"
            );
        }
        assert!(
            hov_inner_col[3] >= 0.7 && hov_outer_col[3] >= 0.4,
            "悬停态浅色阴影不透明度应清晰可见，实际 inner={}, outer={}",
            hov_inner_col[3],
            hov_outer_col[3]
        );
        assert!(
            (hov_outer_sig / default_outer_sigma - 1.3).abs() < 1e-2
                && (hov_inner_sig / default_inner_sigma - 1.3).abs() < 1e-2,
            "悬停态阴影 sigma 应按原版 _hoverStrokeScale=1.3 扩张，默认=({default_outer_sigma}, {default_inner_sigma})，悬停=({hov_outer_sig}, {hov_inner_sig})"
        );

        // 第 2 个选项（后 2 层）保持默认色 #FFE639D7
        for &(_, col, _) in &hover_glows[2..4] {
            assert!((col[0] - def_rgb[0]).abs() < 1e-3);
            assert!((col[1] - def_rgb[1]).abs() < 1e-3);
            assert!((col[2] - def_rgb[2]).abs() < 1e-3);
        }
    }
}

