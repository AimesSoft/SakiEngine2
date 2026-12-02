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
    ConfirmDialogMode, ConfirmTarget, LoadingKind, PIXEL_TOP_BAR_HEIGHT, PendingGlitchAction,
    PixelConfirmState, PixelHostAction, PixelHostInput, PixelUiRuntime, ResizeEdge,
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
    let full_x = close_x - btn_gap - btn_w;
    let min_x = full_x - btn_gap - btn_w;

    let toggle_icon = if host.is_fullscreen || host.is_maximized {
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
            "topbar_fullscreen",
            full_x,
            toggle_icon,
            HitAction::TopBarToggleFullscreen,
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
// 8. 9-Slice 像素 Tooltip 与自定义像素鼠标 / 残影拖尾 / 单次点击 GIF
// ============================================================================

/// 根据光标状态解析主贴图路径、旋转角（弧度）与是否居中热点。
fn resolve_cursor_sprite(kind: PixelCursorKind) -> (&'static str, f32, bool) {
    match kind {
        PixelCursorKind::ResizeNS => ("gui/mouse_updown.png", 0.0, true),
        PixelCursorKind::ResizeEW => ("gui/mouse_updown.png", FRAC_PI_2, true),
        PixelCursorKind::ResizeNESW => ("gui/mouse_leftdown2righttop.png", 0.0, true),
        PixelCursorKind::ResizeNWSE => ("gui/mouse_lefttop2rightdown.png", 0.0, true),
        _ => ("gui/mouse.png", 0.0, false),
    }
}

/// Layer 11：九宫格跟随 Tooltip 与自定义像素鼠标（残影拖尾 + 四向缩放光标 + 单次 `mouse_click.gif`）。
pub(crate) fn draw_tooltip_and_cursor(
    rt: &mut PixelUiRuntime,
    host: &PixelHostInput,
    top_bar_h: f32,
    cmds: &mut Vec<UiDrawCommand>,
    top_bar_cmds: &mut Vec<UiDrawCommand>,
) {
    const CURSOR_SIZE: f32 = 37.0;
    const CLICK_GIF_W: f32 = 49.0;
    const CLICK_GIF_H: f32 = 25.0;
    const TRAIL_LIFETIME: f32 = 0.18;

    let (logical_w, logical_h) = rt.logical_size();
    let pal = rt.palette;
    let [mx, my] = rt.mouse_pos;
    let cursor_kind = if let Some(edge) = host.window_resize_edge {
        PixelCursorKind::from_resize_edge(edge)
    } else {
        rt.active_cursor
    };

    let is_resize = matches!(
        cursor_kind,
        PixelCursorKind::ResizeNS
            | PixelCursorKind::ResizeEW
            | PixelCursorKind::ResizeNESW
            | PixelCursorKind::ResizeNWSE
    );
    let tooltip_text = if is_resize {
        None
    } else {
        rt.active_tooltip
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let show_tooltip = tooltip_text.is_some();
    let show_click_adornment =
        !show_tooltip && !is_resize && cursor_kind == PixelCursorKind::Click;

    let (primary_rel, primary_rot, center_hotspot) = resolve_cursor_sprite(cursor_kind);
    let primary_tex = rt.resolve_tex(primary_rel);
    let click_gif_tex = rt.resolve_tex("gui/mouse_click.gif");

    // 1. 鼠标残影拖尾（非 Tooltip 时绘制，生命周期 180ms；每条残影按采样时的光标形态/热点/旋转绘制）
    if !show_tooltip && !rt.overlays.cursor_trail.is_empty() {
        let trail = rt.overlays.cursor_trail.clone();
        for sample in &trail {
            let alpha = (0.5 * (1.0 - sample.age / TRAIL_LIFETIME)).clamp(0.0, 0.5);
            if alpha <= 0.005 {
                continue;
            }
            let (sample_rel, sample_rot, sample_center) = resolve_cursor_sprite(sample.kind);
            let sample_tex = rt.resolve_tex(sample_rel);
            let hotspot = if sample_center {
                CURSOR_SIZE * 0.5
            } else {
                0.0
            };
            let sy = sample.pos[1] - hotspot;
            push_styled_image(
                cmds,
                [sample.pos[0] - hotspot, sy, CURSOR_SIZE, CURSOR_SIZE],
                [0.0, 0.0, 1.0, 1.0],
                [1.0, 1.0, 1.0, alpha],
                sample_tex.clone(),
                Some(false),
                None,
                sample_rot,
            );
            if top_bar_h > 0.5 && sy < 0.0 {
                push_styled_image(
                    top_bar_cmds,
                    [
                        sample.pos[0] - hotspot,
                        sy + top_bar_h,
                        CURSOR_SIZE,
                        CURSOR_SIZE,
                    ],
                    [0.0, 0.0, 1.0, 1.0],
                    [1.0, 1.0, 1.0, alpha],
                    sample_tex,
                    Some(false),
                    None,
                    sample_rot,
                );
            }
        }
    }

    // 2. 九宫格像素 Tooltip（Assets/gui/tooltips.png 88×34, centerSlice = [28, 10, 32, 14]）
    if let Some(tip) = tooltip_text {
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

        let cursor_left = mx - CLICK_GIF_W * 0.5;
        let cursor_top = my - CLICK_GIF_H * 0.5;

        let pref_right = cursor_left + CLICK_GIF_W + gap;
        let pref_left = cursor_left - gap - tip_w;
        let tip_x = if pref_right + tip_w <= logical_w {
            pref_right
        } else if pref_left >= 0.0 {
            pref_left
        } else {
            pref_right.clamp(0.0, (logical_w - tip_w).max(0.0))
        };
        let tip_y = (cursor_top + (CLICK_GIF_H - tip_h) * 0.5)
            .clamp(0.0, (logical_h - tip_h).max(0.0));

        let tip_tex = rt.resolve_tex("gui/tooltips.png");
        push_nine_slice_pixel(
            cmds,
            [tip_x, tip_y, tip_w, tip_h],
            tip_tex,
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

        push_styled_image(
            cmds,
            [cursor_left, cursor_top, CLICK_GIF_W, CLICK_GIF_H],
            [0.0, 0.0, 1.0, 1.0],
            pal.white,
            click_gif_tex,
            Some(false),
            Some(rt.overlays.cursor_click_gif_elapsed),
            0.0,
        );
        return;
    }

    // 3. 主像素光标 + 可点击/点击态右侧单次 `mouse_click.gif`
    let hotspot = if center_hotspot {
        CURSOR_SIZE * 0.5
    } else {
        0.0
    };
    let cursor_left = mx - hotspot;
    let cursor_top = my - hotspot;

    push_styled_image(
        cmds,
        [cursor_left, cursor_top, CURSOR_SIZE, CURSOR_SIZE],
        [0.0, 0.0, 1.0, 1.0],
        pal.white,
        primary_tex.clone(),
        Some(false),
        None,
        primary_rot,
    );
    if top_bar_h > 0.5 && cursor_top < 0.0 {
        push_styled_image(
            top_bar_cmds,
            [cursor_left, cursor_top + top_bar_h, CURSOR_SIZE, CURSOR_SIZE],
            [0.0, 0.0, 1.0, 1.0],
            pal.white,
            primary_tex,
            Some(false),
            None,
            primary_rot,
        );
    }

    if show_click_adornment {
        let gif_x = cursor_left + CURSOR_SIZE;
        let gif_y = cursor_top + (CURSOR_SIZE - CLICK_GIF_H) * 0.5;
        push_styled_image(
            cmds,
            [gif_x, gif_y, CLICK_GIF_W, CLICK_GIF_H],
            [0.0, 0.0, 1.0, 1.0],
            pal.white,
            click_gif_tex.clone(),
            Some(false),
            Some(rt.overlays.cursor_click_gif_elapsed),
            0.0,
        );
        if top_bar_h > 0.5 && gif_y < 0.0 {
            push_styled_image(
                top_bar_cmds,
                [gif_x, gif_y + top_bar_h, CLICK_GIF_W, CLICK_GIF_H],
                [0.0, 0.0, 1.0, 1.0],
                pal.white,
                click_gif_tex,
                Some(false),
                Some(rt.overlays.cursor_click_gif_elapsed),
                0.0,
            );
        }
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
        HitAction::TopBarToggleFullscreen => {
            rt.push_sound(sfx::ADJUST);
            rt.push_host_action(PixelHostAction::ToggleFullscreen);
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
                    ConfirmTarget::ReturnToMainMenu => rt.push_vm_cmd(UiCommand::ReturnToTitle),
                    ConfirmTarget::OverwriteSaveSlot(slot_id) => {
                        rt.push_vm_cmd(UiCommand::SaveSlot(slot_id));
                    }
                    ConfirmTarget::DeleteSaveSlot(slot_id) => {
                        rt.push_vm_cmd(UiCommand::DeleteSlot(slot_id));
                    }
                    ConfirmTarget::HistoryJump(idx) => {
                        rt.push_vm_cmd(UiCommand::HistoryJump(idx));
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
        // 最大化窗口态显示还原图标 windows.png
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
        // 恢复普通窗口帧供下方热区检查
        let _ = rt.build_frame(&state, &host);
        assert!(rt.hit_regions.iter().any(|r| r.action == HitAction::TopBarDrag));
        assert!(rt.hit_regions.iter().any(|r| r.action == HitAction::TopBarMinimize));
        assert!(
            rt.hit_regions
                .iter()
                .any(|r| r.action == HitAction::TopBarToggleFullscreen)
        );
        assert!(rt.hit_regions.iter().any(|r| r.action == HitAction::TopBarClose));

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
        assert!(out.commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::StyledQuad {
                texture: Some(TextureKey::Asset(p)),
                rotation_rad,
                ..
            } if p.contains("mouse_updown.png") && (*rotation_rad - FRAC_PI_2).abs() < 0.01
        )));

        // 点击 `neutral_then_shy` 发出 WritePlayerExpressionTag 并预览 split_preview[1] ("shy")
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
}

