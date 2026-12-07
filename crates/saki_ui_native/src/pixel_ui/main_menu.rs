//! 分段拼片像素加载过渡页与配置驱动视频主菜单。

use saki_assets::MainMenuPixelConfig;
use saki_renderer::UiDrawCommand;
use saki_vm::{ActiveScreen, UiCommand, UiState};

use crate::pixel_ui::draw_helpers::{
    HitAction, PixelCursorKind, PixelHitRegion, TextShadowSpec, cover_uv_centered,
    cover_uv_top_left, ease_out_cubic, lerp_rgba, push_pixel_image, push_pixel_image_flip_y,
    push_pixel_text_styled, push_solid_rect, push_styled_image, sfx, with_alpha,
};
use crate::pixel_ui::stage_dialogue::probe_texture_aspect;
use crate::pixel_ui::{
    LoadingKind, LoadingOverlayState, MenuSpaceTab, PendingGlitchAction, PixelHostAction,
    PixelHostInput, PixelUiRuntime,
};

/// 加载条高亮拖尾节数。
pub const LOADING_TRAIL_LENGTH: usize = 9;
/// 加载完成后的淡出时长（秒）。
const LOADING_FADE_OUT_SECS: f32 = 0.26;

/// 拼片进度条单节排布结果（便于绘制与单元测试断言）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoadingBarPieceLayout {
    pub index: usize,
    pub variant: u8, // 1 | 2 | 3
    pub flip_y: bool,
    pub rect: [f32; 4],
}

/// 纯函数：计算加载页当前归一化进度 `0.0..=1.0`。
pub fn compute_loading_progress(state: &LoadingOverlayState) -> f32 {
    if state.completed {
        return 1.0;
    }
    let dur = state.duration.max(0.01);
    if state.controlled_completion {
        let base_t = (state.elapsed / dur).clamp(0.0, 1.0);
        let pending = ease_out_cubic(base_t) * state.pending_progress_cap;
        if let Some(comp_t) = state.completion_elapsed {
            let p = (comp_t / state.completion_duration_secs.max(0.01)).clamp(0.0, 1.0);
            (pending + (1.0 - pending) * p).clamp(0.0, 1.0)
        } else {
            pending.clamp(0.0, state.pending_progress_cap)
        }
    } else {
        let raw = (state.elapsed / dur).clamp(0.0, 1.0);
        if state.kind == LoadingKind::Startup && !state.ready_to_complete {
            raw.min(state.pending_progress_cap)
        } else {
            raw
        }
    }
}

/// 纯函数：计算分段拼片进度条中每一节的精确矩形与翻转属性（居中于 `center_x`）。
///
/// 6 节一周期：`[bar1(33×28), bar2(39×30), bar3(37×30), bar1(flipY), bar2(flipY), bar3(flipY)]`；
/// 重叠量：`bar1→bar2 = -5px`, `bar2→bar3 = -7px`, `bar3→bar1 = -4px`。
pub fn compute_loading_bar_pieces(
    piece_count: usize,
    center_x: f32,
    top_y: f32,
) -> Vec<LoadingBarPieceLayout> {
    if piece_count == 0 {
        return Vec::new();
    }
    let dims = |variant: u8| -> (f32, f32) {
        match variant {
            1 => (33.0, 28.0),
            2 => (39.0, 30.0),
            _ => (37.0, 30.0),
        }
    };
    let overlap_after = |variant: u8| -> f32 {
        match variant {
            1 => -5.0,
            2 => -7.0,
            _ => -4.0,
        }
    };

    let mut raw_x = Vec::with_capacity(piece_count);
    let mut cursor_x = 0.0f32;
    let mut total_w = 0.0f32;
    for i in 0..piece_count {
        let cycle = i % 6;
        let variant = (cycle % 3) as u8 + 1;
        let (w, _h) = dims(variant);
        raw_x.push(cursor_x);
        total_w = total_w.max(cursor_x + w);
        cursor_x += w + overlap_after(variant);
    }

    let start_x = center_x - total_w * 0.5;
    let mut out = Vec::with_capacity(piece_count);
    for (i, rx) in raw_x.into_iter().enumerate() {
        let cycle = i % 6;
        let variant = (cycle % 3) as u8 + 1;
        let flip_y = cycle >= 3;
        let (w, h) = dims(variant);
        // 30px 槽高垂直居中对齐
        let py = top_y + (30.0 - h) * 0.5;
        out.push(LoadingBarPieceLayout {
            index: i,
            variant,
            flip_y,
            rect: [start_x + rx, py, w, h],
        });
    }
    out
}

/// 纯函数：计算第 `piece_index` 节在拖尾中的高亮填充透明度（不在拖尾内返回 `None`）。
pub fn loading_piece_trail_alpha(
    piece_index: usize,
    anchor_index: usize,
    trail_len: usize,
) -> Option<f32> {
    if trail_len == 0 || piece_index > anchor_index {
        return None;
    }
    let offset = anchor_index - piece_index;
    if offset >= trail_len {
        return None;
    }
    let denom = (trail_len.saturating_sub(1)).max(1) as f32;
    let alpha = (1.0 - 0.8 * (offset as f32 / denom)).clamp(0.2, 1.0);
    Some(alpha)
}

/// 纯函数：根据 `MainMenuPixelConfig` 时间轴、视频播放位置与是否跳过开场，计算 `(主按钮组透明度, QUIT 透明度)`。
pub fn compute_main_menu_opacities(
    cfg: &MainMenuPixelConfig,
    pos_secs: f32,
    intro_skipped: bool,
) -> (f32, f32) {
    if intro_skipped {
        return (1.0, 1.0);
    }
    let start = cfg.buttons_fade_start_secs.max(0.0);
    let end = cfg.buttons_fade_end_secs.max(start);
    let main_alpha = if end <= start + 1e-4 {
        if pos_secs >= start { 1.0 } else { 0.0 }
    } else {
        ((pos_secs - start) / (end - start)).clamp(0.0, 1.0)
    };
    let quit_delay = cfg.quit_fade_delay_secs.max(0.0);
    let quit_alpha = if quit_delay <= 1e-4 {
        main_alpha
    } else {
        ((pos_secs - end) / quit_delay).clamp(0.0, 1.0)
    };
    (main_alpha, quit_alpha)
}

/// 每帧推进加载页状态机；退出加载完毕自动发出 `PixelHostAction::ForceQuit`。
pub(crate) fn tick_loading(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    host: &PixelHostInput,
    dt: f32,
) {
    let mut should_clear = false;
    let mut should_start_game = false;
    let mut should_force_quit = false;
    let has_bg_video = rt.main_menu_bg_video().is_some();

    if let Some(loading) = rt.loading.as_mut() {
        loading.elapsed += dt;

        match loading.kind {
            LoadingKind::Startup => {
                // 等待主菜单视频就绪（无视频或超过 4.5s 超时保底放行），至少完整展示配置的启动加载时长
                if !has_bg_video || host.bg_video_ready || loading.elapsed >= 4.5 {
                    loading.ready_to_complete = true;
                }
                if loading.ready_to_complete && loading.elapsed >= loading.duration {
                    loading.completed = true;
                    let fade = loading.fade_out_elapsed.get_or_insert(0.0);
                    *fade += dt;
                    if *fade >= LOADING_FADE_OUT_SECS {
                        should_clear = true;
                    }
                }
            }
            LoadingKind::NewGame => {
                if (state.in_game && state.screen == ActiveScreen::Dialogue)
                    || loading.elapsed >= loading.min_display_secs
                {
                    loading.ready_to_complete = true;
                }
                if loading.ready_to_complete && loading.elapsed >= loading.min_display_secs {
                    let comp = loading.completion_elapsed.get_or_insert(0.0);
                    *comp += dt;
                    if *comp >= loading.completion_duration_secs {
                        if !state.in_game && !loading.start_game_dispatched {
                            // 进度满格时再派发 `StartGame`，本帧保持遮罩不透明，待下帧首场画面就绪后再淡出揭幕
                            loading.start_game_dispatched = true;
                            should_start_game = true;
                        } else if state.in_game || loading.elapsed >= loading.duration {
                            loading.completed = true;
                            let fade = loading.fade_out_elapsed.get_or_insert(0.0);
                            *fade += dt;
                            if *fade >= LOADING_FADE_OUT_SECS {
                                should_clear = true;
                            }
                        }
                    }
                }
            }
            LoadingKind::Quit => {
                if loading.elapsed >= loading.duration {
                    loading.completed = true;
                    if !loading.quit_dispatched {
                        loading.quit_dispatched = true;
                        should_force_quit = true;
                    }
                }
            }
        }
    }

    if should_start_game {
        rt.push_vm_cmd(UiCommand::StartGame);
    }
    if should_force_quit {
        rt.push_host_action(PixelHostAction::ForceQuit);
    }
    if should_clear {
        rt.loading = None;
        rt.push_evict_texture_rel("gui/loading_background.png");
        if let Some(logo_path) = rt
            .config
            .pixel_ui
            .loading
            .logo_image
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        {
            rt.push_evict_texture_rel(&logo_path);
        }
    }
}

/// 绘制分段拼片像素加载过渡页。
pub(crate) fn draw_loading_screen(rt: &mut PixelUiRuntime, cmds: &mut Vec<UiDrawCommand>) {
    let Some(loading) = rt.loading.clone() else {
        return;
    };

    let fade_alpha = match loading.fade_out_elapsed {
        Some(f) => (1.0 - f / LOADING_FADE_OUT_SECS).clamp(0.0, 1.0),
        None => 1.0,
    };
    if fade_alpha <= 0.002 {
        return;
    }

    let (logical_w, logical_h) = rt.logical_size();
    let pal = rt.palette;
    let menu_font = rt.menu_font_stack();

    // 1. 底色 + loading_background.png（按图片真实宽高比或默认 16:9 做居中 BoxFit.cover，严禁拉伸）
    push_solid_rect(
        cmds,
        [0.0, 0.0, logical_w, logical_h],
        with_alpha(pal.brand_purple_loading, fade_alpha),
    );
    let bg_tex = rt.resolve_tex("gui/loading_background.png");
    let bg_aspect = probe_texture_aspect(rt, &bg_tex).unwrap_or(16.0 / 9.0);
    let bg_uv = cover_uv_centered(bg_aspect, logical_w, logical_h);
    push_styled_image(
        cmds,
        [0.0, 0.0, logical_w, logical_h],
        bg_uv,
        [1.0, 1.0, 1.0, fade_alpha.clamp(0.0, 1.0)],
        bg_tex,
        Some(false),
        None,
        0.0,
    );

    // 2. 正中垂直居列：LOADING... (34px) + 16px 间距 + 分段拼片进度条 (30px 高)
    let dots = ((loading.elapsed / 0.32).floor() as usize) % 3 + 1;
    let loading_label = match dots {
        1 => "LOADING.",
        2 => "LOADING..",
        _ => "LOADING...",
    };
    let group_h = 34.0 + 16.0 + 30.0;
    let group_top = (logical_h - group_h) * 0.5;

    let label_rect = [0.0, group_top, logical_w, 34.0];
    push_pixel_text_styled(
        cmds,
        &mut rt.text,
        loading_label,
        label_rect,
        &menu_font,
        34.0,
        400,
        1.0,
        1.0,
        "center",
        with_alpha(pal.neon_magenta_loading, fade_alpha),
        &[],
        true,
        true,
        rt.pixel_scale,
        Some("en-US"),
    );

    // 3. 分段拼片进度条
    let progress = compute_loading_progress(&loading);
    let bar_top = group_top + 34.0 + 16.0;
    let pieces = compute_loading_bar_pieces(loading.piece_count, logical_w * 0.5, bar_top);
    let anchor_index: Option<usize> = if progress <= 0.0 || pieces.is_empty() {
        None
    } else {
        let start_x = pieces.first().map(|p| p.rect[0]).unwrap_or(0.0);
        let end_x = pieces
            .iter()
            .map(|p| p.rect[0] + p.rect[2])
            .fold(start_x, f32::max);
        let total_w = (end_x - start_x).max(0.0);
        let target_x = start_x + total_w * progress.clamp(0.0, 1.0);
        Some(
            pieces
                .iter()
                .position(|p| p.rect[0] + p.rect[2] >= target_x)
                .unwrap_or(pieces.len() - 1),
        )
    };

    let base_tex = [
        rt.resolve_tex("gui/loading_bar/bar1.png"),
        rt.resolve_tex("gui/loading_bar/bar2.png"),
        rt.resolve_tex("gui/loading_bar/bar3.png"),
    ];
    let fill_tex = [
        rt.resolve_tex("gui/loading_bar/bar1_fill.png"),
        rt.resolve_tex("gui/loading_bar/bar2_fill.png"),
        rt.resolve_tex("gui/loading_bar/bar3_fill.png"),
    ];

    for p in &pieces {
        let idx = (p.variant.saturating_sub(1) as usize).min(2);
        // 底层 0.3 透明度
        if p.flip_y {
            push_pixel_image_flip_y(cmds, p.rect, base_tex[idx].clone(), 0.3 * fade_alpha);
        } else {
            push_pixel_image(cmds, p.rect, base_tex[idx].clone(), 0.3 * fade_alpha);
        }
        // 高亮拖尾
        if let Some(anchor) = anchor_index {
            if let Some(trail_a) =
                loading_piece_trail_alpha(p.index, anchor, LOADING_TRAIL_LENGTH)
            {
                let a = trail_a * fade_alpha;
                if p.flip_y {
                    push_pixel_image_flip_y(cmds, p.rect, fill_tex[idx].clone(), a);
                } else {
                    push_pixel_image(cmds, p.rect, fill_tex[idx].clone(), a);
                }
            }
        }
    }

    // 4. 右下角动态徽标（读取 config.pixel_ui.loading.logo_image 与 logo_size）
    let logo_cfg = rt
        .config
        .pixel_ui
        .loading
        .logo_image
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(logo_path) = logo_cfg {
        let sz = rt.config.pixel_ui.loading.logo_size;
        let logo_w = if sz[0] > 0.0 { sz[0] } else { 304.0 };
        let logo_h = if sz[1] > 0.0 { sz[1] } else { 152.0 };
        let logo_rect = [
            logical_w - 38.4 - logo_w,
            logical_h - 21.6 - logo_h,
            logo_w,
            logo_h,
        ];
        let logo_tex = rt.resolve_tex(&logo_path);
        push_pixel_image(cmds, logo_rect, logo_tex, fade_alpha);
    }
}

/// 尝试双击跳过主菜单开场动画，跳转到配置的 `loop_start_secs` 并立即显示全部按钮。
pub(crate) fn try_skip_main_menu_intro(rt: &mut PixelUiRuntime) -> bool {
    let loop_start = rt.config.pixel_ui.main_menu.loop_start_secs.max(0.0);
    if rt.main_menu.intro_skipped && rt.main_menu.last_video_pos >= loop_start {
        return false;
    }
    rt.push_sound(sfx::CLICK);
    rt.main_menu.intro_skipped = true;
    rt.main_menu.show_first_frame_fallback = true;
    if loop_start > 0.0 {
        rt.main_menu.pending_video_seek = Some(loop_start);
    }
    true
}

/// 绘制主菜单（背景视频 + 双击跳过 + 配置时间轴渐显菜单按钮 + 可选版权图）。
/// 返回 `(want_bg_video_seek, want_bg_video_restart)`：
/// - `want_bg_video_seek`：本帧是否请求宿主对背景视频执行 `seek`（用于返回主菜单重播到 `0.0s`、双击跳过或播到尾部循环到 `loop_start_secs`）；
/// - `want_bg_video_restart`：本帧是否请求宿主将主菜单背景视频从 `0.0s` 重新起播（用于从局内返回主菜单或启动加载页释放瞬间与开场动画 100% 同步）。
pub(crate) fn draw_main_menu(
    rt: &mut PixelUiRuntime,
    state: &UiState,
    host: &PixelHostInput,
    cmds: &mut Vec<UiDrawCommand>,
) -> (Option<f32>, bool) {
    let mm_cfg = rt.config.pixel_ui.main_menu.clone();
    let loop_start = mm_cfg.loop_start_secs.max(0.0);
    let loop_end = mm_cfg.loop_end_secs.max(0.0);
    let (logical_w, logical_h) = rt.logical_size();
    let pal = rt.palette;
    let menu_font = rt.menu_font_stack();

    let is_loading_covering = rt
        .loading
        .as_ref()
        .is_some_and(|l| l.fade_out_elapsed.is_none());
    let is_startup_releasing = rt
        .loading
        .as_ref()
        .is_some_and(|l| l.kind == LoadingKind::Startup && l.fade_out_elapsed.is_some());

    let raw_pos = host.bg_video_pos_secs.max(0.0);
    let mut want_restart = std::mem::take(&mut rt.main_menu.pending_video_restart);
    let mut seek_req = rt.main_menu.pending_video_seek.take();

    // 启动加载页刚进入淡出释放的瞬间：只要未跳过开场，无条件通知宿主将背景视频从 0.0s 恢复起播并清零旧 PTS，
    // 确保左侧按钮享有完整入场延迟与淡入动画。
    if is_startup_releasing && !rt.main_menu.loading_released_restarted {
        rt.main_menu.loading_released_restarted = true;
        if !rt.main_menu.intro_skipped {
            want_restart = true;
            if seek_req.is_none() {
                seek_req = Some(0.0);
            }
        }
    }

    let pos = if is_loading_covering || want_restart || seek_req == Some(0.0) {
        0.0
    } else {
        raw_pos
    };
    rt.main_menu.last_video_pos = pos;

    // 仅在加载页未全屏遮盖、且本帧未发起重播/跳帧时，才允许按播放进度翻转为已过开场（防止返回主菜单首帧残留旧 pos 误标 intro_skipped）
    if !is_loading_covering
        && !want_restart
        && seek_req.is_none()
        && loop_start > 0.0
        && pos >= loop_start
    {
        rt.main_menu.show_first_frame_fallback = false;
        rt.main_menu.intro_skipped = true;
    }

    // 视频接近尾部无缝循环回 loop_start
    if !is_loading_covering
        && !want_restart
        && seek_req.is_none()
        && host.bg_video_ready
        && loop_end > loop_start
        && pos >= loop_end
    {
        seek_req = Some(loop_start);
        rt.main_menu.show_first_frame_fallback = true;
    }

    // 1. 底层全屏背景视频（未配置视频时铺设主题兜底底色）
    if mm_cfg
        .bg_video
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        cmds.push(UiDrawCommand::BgVideo {
            rect: [0.0, 0.0, logical_w, logical_h],
            alpha: 1.0,
            cover: true,
        });
    } else {
        push_solid_rect(cmds, [0.0, 0.0, logical_w, logical_h], pal.menu_fallback_bg);
    }

    // 双击跳帧瞬间垫图防闪烁（来自 config.pixel_ui.main_menu.first_frame_image，
    // 按 Alignment.topLeft + BoxFit.cover 裁剪，与背景视频零拉伸无缝衔接）
    let mut drew_first_frame = false;
    if rt.main_menu.show_first_frame_fallback && (loop_start <= 0.0 || pos < loop_start) {
        if let Some(fb_path) = mm_cfg
            .first_frame_image
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let fb = rt.resolve_tex(fb_path);
            let fb_aspect = probe_texture_aspect(rt, &fb).unwrap_or(16.0 / 9.0);
            let fb_uv = cover_uv_top_left(fb_aspect, logical_w, logical_h);
            push_styled_image(
                cmds,
                [0.0, 0.0, logical_w, logical_h],
                fb_uv,
                [1.0, 1.0, 1.0, 1.0],
                fb,
                Some(true),
                None,
                0.0,
            );
            drew_first_frame = true;
            rt.main_menu.first_frame_evicted = false;
        }
    }

    // 主菜单背景视频已正常就绪播放且当前无需首帧垫图后，一次性驱逐首帧垫图纹理（若后续跳帧再用到可按需重载）
    if !drew_first_frame
        && !rt.main_menu.first_frame_evicted
        && host.bg_video_ready
        && rt.loading.is_none()
        && !rt.main_menu.show_first_frame_fallback
        && seek_req.is_none()
    {
        if let Some(fb_path) = rt.main_menu_first_frame_image() {
            rt.push_evict_texture_rel(&fb_path);
        }
        rt.main_menu.first_frame_evicted = true;
    }

    // 启动加载页覆盖期间不提前渲染按钮与版权图（仅后台预热主菜单视频）
    if is_loading_covering {
        return (seek_req, want_restart);
    }

    // 注册底层双击跳过命中区（位于所有菜单按钮下方）
    let menu_interactive = rt.loading.is_none()
        && rt.menu_space.active_tab.is_none()
        && rt.overlays.confirm_dialog.is_none();
    if menu_interactive {
        rt.hit_regions.push(PixelHitRegion {
            id: "main_menu_backdrop".into(),
            rect: [0.0, 0.0, logical_w, logical_h],
            clip: None,
            action: HitAction::MainMenuBackdrop,
            cursor: PixelCursorKind::Default,
            tooltip: None,
            hover_sound: false,
            enabled: true,
        });
    }

    // 2. 计算主按钮组与 QUIT 透明度
    let (main_alpha, quit_alpha) =
        compute_main_menu_opacities(&mm_cfg, pos, rt.main_menu.intro_skipped);

    // 3. 左侧主按钮列：left=67.2 (3.5%), top=432.0 (40%), 字号 40px, 按钮高 44px, 项间距 27px (步距 71px)
    let items: &[(&str, &str, HitAction, Option<MenuSpaceTab>)] = &[
        ("mm_start", "START", HitAction::MainMenuStart, None),
        (
            "mm_load",
            "LOAD",
            HitAction::MainMenuLoad,
            Some(MenuSpaceTab::Load),
        ),
        (
            "mm_settings",
            "SETTINGS",
            HitAction::MainMenuSettings,
            Some(MenuSpaceTab::Settings),
        ),
        (
            "mm_about",
            "ABOUT",
            HitAction::MainMenuAbout,
            Some(MenuSpaceTab::About),
        ),
        (
            "mm_gallery",
            "GALLERY",
            HitAction::MainMenuGallery,
            Some(MenuSpaceTab::Gallery),
        ),
    ];

    let pending_open_tab = match rt.glitch.pending_action {
        Some(PendingGlitchAction::OpenMenuTab(tab)) if rt.glitch.active => Some(tab),
        _ => None,
    };
    let effective_menu_tab = rt.menu_space.active_tab.or(pending_open_tab);
    let is_windowed_menu_open = effective_menu_tab.is_some() && rt.is_menu_windowed(state);

    let btn_left = logical_w * 0.035; // 67.2
    let mut btn_y = logical_h * 0.40; // 432.0
    let btn_h = 44.0;
    let btn_gap = 27.0;

    if main_alpha > 0.002 {
        for (id, label, action, tab_opt) in items {
            let is_active_tab =
                is_windowed_menu_open && tab_opt.is_some_and(|tab| effective_menu_tab == Some(tab));
            let ht = if is_active_tab { 1.0 } else { rt.hover_t(id) };
            let glow_col = lerp_rgba(pal.menu_glow_default, pal.menu_glow_hover, ht);
            let text_col = with_alpha(pal.menu_text, main_alpha);
            let shadows = [
                TextShadowSpec::glow(with_alpha(glow_col, main_alpha), 6.0, 0.0),
                TextShadowSpec::glow(with_alpha(glow_col, main_alpha), 6.0, 0.0),
            ];
            let draw_rect = [btn_left, btn_y, 380.0, btn_h];
            let metrics = push_pixel_text_styled(
                cmds,
                &mut rt.text,
                label,
                draw_rect,
                &menu_font,
                40.0,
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
            let hit_w = metrics.max_line_width.max(120.0) + 20.0;
            if menu_interactive && main_alpha > 0.05 {
                rt.hit_regions.push(PixelHitRegion {
                    id: (*id).to_string(),
                    rect: [btn_left - 6.0, btn_y, hit_w, btn_h],
                    clip: None,
                    action: action.clone(),
                    cursor: PixelCursorKind::Click,
                    tooltip: None,
                    hover_sound: true,
                    enabled: true,
                });
            }
            btn_y += btn_h + btn_gap;
        }
    }

    // 4. 左下角 QUIT 按钮：left=67.2, bottom=64.8 (6%)
    if quit_alpha > 0.002 {
        let id = "mm_quit";
        let ht = rt.hover_t(id);
        let text_col = with_alpha(lerp_rgba(pal.quit_normal, pal.quit_hover, ht), quit_alpha);
        let glow_col = lerp_rgba(pal.brand_purple_loading, pal.menu_glow_hover, ht);
        let shadows = [
            TextShadowSpec::glow(with_alpha(glow_col, quit_alpha), 6.0, 0.0),
            TextShadowSpec::glow(with_alpha(glow_col, quit_alpha), 6.0, 0.0),
        ];
        let quit_y = logical_h - logical_h * 0.06 - btn_h;
        let draw_rect = [btn_left, quit_y, 260.0, btn_h];
        let metrics = push_pixel_text_styled(
            cmds,
            &mut rt.text,
            "QUIT",
            draw_rect,
            &menu_font,
            40.0,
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
        let hit_w = metrics.max_line_width.max(110.0) + 20.0;
        if menu_interactive && quit_alpha > 0.05 {
            rt.hit_regions.push(PixelHitRegion {
                id: id.to_string(),
                rect: [btn_left - 6.0, quit_y, hit_w, btn_h],
                clip: None,
                action: HitAction::MainMenuQuit,
                cursor: PixelCursorKind::Click,
                tooltip: None,
                hover_sound: true,
                enabled: true,
            });
        }
    }

    // 5. 右下角版权图（读取 config.pixel_ui.main_menu.copyright_image 与 copyright_size）
    if let Some(copy_path) = mm_cfg
        .copyright_image
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let copy_w = if mm_cfg.copyright_size[0] > 0.0 {
            mm_cfg.copyright_size[0]
        } else {
            606.0 * (2.0 / 3.0)
        };
        let copy_h = if mm_cfg.copyright_size[1] > 0.0 {
            mm_cfg.copyright_size[1]
        } else {
            40.0 * (2.0 / 3.0)
        };
        let copy_rect = [
            logical_w - logical_w * 0.018 - copy_w,
            logical_h - logical_h * 0.018 - copy_h,
            copy_w,
            copy_h,
        ];
        let copy_tex = rt.resolve_tex(copy_path);
        push_pixel_image(cmds, copy_rect, copy_tex, 1.0);
    }

    (seek_req, want_restart)
}
