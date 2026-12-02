//! 通用像素画中画（Pixel PiP）原生界面宿主适配层。
//!
//! 仅在 `vm.project_config.uses_pixel_ui()` 为真时启用，
//! 负责衔接 `PixelUiRuntime` 与 `saki_runtime` / `saki_renderer` / `saki_video` / `saki_app`：
//! - 三通道视频池：`bg_video`（主菜单配置驱动无缝循环）、`crt_video`（动态扫描线循环）、`glitch_video`（故障转场倍速播放）；
//! - 窗口壳动作执行、文件日志开关与 `.sks` 行尾主角表情标签安全回写；
//! - `save_thumb://` 存档缩略图纹理注册与含 UI 离屏缩略图捕获；
//! - 350ms / 8px 双击检测与键盘/光标/边缘缩放方向映射。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use saki_app::{AppAction, AppKey, AppResizeDirection, ResizeDirection};
use saki_assets::ProjectConfig;
use saki_renderer::{CrtOverlayParams, SakiRenderer, TextureKey};
use saki_ui_native::pixel_ui::{
    PixelCrtRequest, PixelFrameOutput, PixelGlitchRequest, PixelHostAction, PixelHostInput,
    PixelUiRuntime, ResizeEdge, compute_top_bar_height_px_with_dpi, stage_dialogue,
};
use saki_video::{VideoOpenOptions, VideoPlayer, VideoStatus, create_default_video_player};
use saki_vm::{GameVm, UiCommand, UiSoundKind};

/// 双击检测时间窗口（毫秒）与位移阈值（逻辑像素）。
const DOUBLE_CLICK_MAX_MS: u128 = 350;
const DOUBLE_CLICK_MAX_DIST: f32 = 8.0;
/// 宿主二次兜底重开循环视频的防抖冷却窗口（毫秒）。
const VIDEO_REOPEN_COOLDOWN_MS: u128 = 500;

/// 解析设置项 `vm.ui.settings.aspect_ratio` 为目标纵横比（`free` / 空 / 未识别返回 `None`）。
pub(crate) fn parse_aspect_ratio_setting(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("free")
        || trimmed.eq_ignore_ascii_case("auto")
    {
        return None;
    }
    match trimmed {
        "5:4" | "5_4" => return Some(5.0 / 4.0),
        "16:10" | "16_10" => return Some(16.0 / 10.0),
        "16:9" | "16_9" => return Some(16.0 / 9.0),
        _ => {}
    }
    let sep = if trimmed.contains(':') {
        ':'
    } else if trimmed.contains('_') {
        '_'
    } else {
        return None;
    };
    let (w_str, h_str) = trimmed.split_once(sep)?;
    let w: f32 = w_str.trim().parse().ok()?;
    let h: f32 = h_str.trim().parse().ok()?;
    if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
        let aspect = w / h;
        if aspect.is_finite() && aspect > 0.05 && aspect < 20.0 {
            return Some(aspect);
        }
    }
    None
}

/// 根据当前全屏状态、物理目标尺寸、顶栏物理高度与设置比例，计算当前帧动态逻辑画布 `(logical_w, logical_h)`。
///
/// - 全屏态：直接采用物理内容区真实比例 `target_w / content_h`（且顶栏高度固定按 0 处理），实现无黑边且零拉伸；
/// - 窗口态：优先解析 `aspect_ratio_setting`（如 `5:4` → `1.25`、`16:10` → `1.6`、`16:9` → `16/9`），
///   若为 `free`、空字符串或未识别，则回退到扣除顶栏后的真实内容区比例 `target_w / content_h`；
/// - `logical_w` 夹紧在 `[base_h * 0.5, base_h * 4.0]`。
pub(crate) fn compute_dynamic_logical_size(
    base_h: f32,
    target_w: u32,
    target_h: u32,
    top_inset_px: f32,
    is_fullscreen: bool,
    aspect_ratio_setting: &str,
) -> (f32, f32) {
    let base_h = if base_h.is_finite() && base_h >= 1.0 {
        base_h
    } else {
        1080.0
    };
    let tw = target_w.max(1) as f32;
    let th = target_h.max(1) as f32;
    let effective_top_inset = if is_fullscreen || !top_inset_px.is_finite() {
        0.0
    } else {
        top_inset_px.clamp(0.0, (th - 1.0).max(0.0))
    };
    let content_h = (th - effective_top_inset).max(1.0);
    let effective_aspect = if is_fullscreen {
        tw / content_h
    } else {
        parse_aspect_ratio_setting(aspect_ratio_setting).unwrap_or_else(|| tw / content_h)
    };
    let logical_w = (base_h * effective_aspect).clamp(base_h * 0.5, base_h * 4.0);
    (logical_w, base_h)
}

pub struct PixelUiRuntimeHost {
    pub ui: PixelUiRuntime,
    bg_video: Box<dyn VideoPlayer>,
    bg_video_open: bool,
    bg_video_ready: bool,
    bg_video_path: Option<String>,
    bg_video_last_seek_at: Option<Instant>,
    bg_video_last_reopen_at: Option<Instant>,
    bg_video_paused_by_occlusion: bool,
    crt_video: Box<dyn VideoPlayer>,
    crt_video_open: bool,
    crt_video_path: Option<String>,
    crt_video_last_reopen_at: Option<Instant>,
    crt_video_paused_by_occlusion: bool,
    glitch_video: Box<dyn VideoPlayer>,
    glitch_active: bool,
    glitch_elapsed: f32,
    glitch_duration: f32,
    glitch_last_nonce: u64,
    glitch_selector: u64,
    window_occluded: bool,
    last_wall_frame: Option<Instant>,
    pub cursor_visible: bool,
    pub is_maximized: bool,
    pub window_scale_factor: f32,
    pub window_resize_edge: Option<ResizeEdge>,
    pub shift_held: bool,
    last_left_click: Option<(Instant, [f32; 2])>,
    fps_smooth: f32,
    file_log_enabled: bool,
    file_log_path: PathBuf,
    project_root: PathBuf,
    is_dev_mode: bool,
    last_crt_top_inset: f32,
}

impl PixelUiRuntimeHost {
    pub fn new(
        vm: &GameVm,
        asset_roots: Vec<PathBuf>,
        project_root: PathBuf,
        saves_dir: &Path,
        is_dev_mode: bool,
        config: Arc<ProjectConfig>,
    ) -> Self {
        let mut ui = PixelUiRuntime::new(
            asset_roots,
            Some(vm.assets.clone()),
            project_root.clone(),
            config,
        );
        let (base_w, base_h) = ui.base_logical_size();
        let init_aspect = parse_aspect_ratio_setting(&vm.ui.settings.aspect_ratio)
            .unwrap_or_else(|| (base_w / base_h.max(1.0)).clamp(0.5, 4.0));
        let init_w = (base_h * init_aspect).clamp(base_h * 0.5, base_h * 4.0);
        ui.set_runtime_logical_size(init_w, base_h);
        let file_log_enabled = vm
            .ui
            .extended
            .as_ref()
            .map(|ext| ext.settings.windows_file_log)
            .unwrap_or(vm.ui.settings.file_logging);
        let file_log_path = saves_dir.join("runtime.log");
        let host = Self {
            ui,
            bg_video: create_default_video_player(),
            bg_video_open: false,
            bg_video_ready: false,
            bg_video_path: None,
            bg_video_last_seek_at: None,
            bg_video_last_reopen_at: None,
            bg_video_paused_by_occlusion: false,
            crt_video: create_default_video_player(),
            crt_video_open: false,
            crt_video_path: None,
            crt_video_last_reopen_at: None,
            crt_video_paused_by_occlusion: false,
            glitch_video: create_default_video_player(),
            glitch_active: false,
            glitch_elapsed: 0.0,
            glitch_duration: 0.15,
            glitch_last_nonce: 0,
            glitch_selector: 0,
            window_occluded: false,
            last_wall_frame: None,
            cursor_visible: false,
            is_maximized: false,
            window_scale_factor: 1.0,
            window_resize_edge: None,
            shift_held: false,
            last_left_click: None,
            fps_smooth: 60.0,
            file_log_enabled,
            file_log_path,
            project_root,
            is_dev_mode,
            last_crt_top_inset: 0.0,
        };
        if host.file_log_enabled {
            host.append_log("Pixel UI runtime host initialized");
        }
        host
    }

    pub fn window_aspect(&self, vm: &GameVm) -> Option<f32> {
        parse_aspect_ratio_setting(&vm.ui.settings.aspect_ratio)
    }

    /// 计算启动时窗口逻辑尺寸（内容区严格保持当前画面比例，并在非全屏态预先加上独立顶栏高度，
    /// 彻底消除启动首帧因顶栏压缩内容区高度导致的左右黑边）。
    pub fn initial_window_size(&self, vm: &GameVm) -> (u32, u32) {
        let (base_w, base_h) = self.ui.base_logical_size();
        let content_h = 720.0_f32;
        let aspect = self
            .window_aspect(vm)
            .unwrap_or_else(|| (base_w / base_h.max(1.0)).clamp(0.5, 4.0));
        let content_w = (content_h * aspect).round().max(800.0);
        let top_bar_dp = if vm.ui.settings.fullscreen {
            0.0
        } else {
            let ui_scale_dp = (content_h / base_h.max(1.0)).max(0.25);
            compute_top_bar_height_px_with_dpi(false, [ui_scale_dp, ui_scale_dp], 1.0)
        };
        (content_w as u32, (content_h + top_bar_dp).round() as u32)
    }

    /// 在 GPU 渲染器就绪时应用像素画中画管线配置（动态虚拟画布尺寸、底色、最近邻采样与独立顶栏 CRT 对齐）。
    pub fn configure_renderer(&mut self, vm: &mut GameVm, renderer: &mut SakiRenderer) {
        let cfg = &vm.project_config;
        let (base_w, base_h) = self.ui.base_logical_size();
        let init_aspect = self
            .window_aspect(vm)
            .unwrap_or_else(|| (base_w / base_h.max(1.0)).clamp(0.5, 4.0));
        let init_w = (base_h * init_aspect).clamp(base_h * 0.5, base_h * 4.0);
        self.ui.set_runtime_logical_size(init_w, base_h);
        renderer.set_virtual_canvas_size(init_w, base_h);
        vm.scene.set_virtual_canvas_size(init_w, base_h);
        let init_top_inset_px = if vm.ui.settings.fullscreen {
            0.0
        } else {
            let sf = self.window_scale_factor.max(0.5);
            let init_scale = (720.0 * sf / base_h.max(1.0)).max(0.5);
            compute_top_bar_height_px_with_dpi(false, [init_scale, init_scale], sf)
        };
        renderer.set_content_top_inset_px(init_top_inset_px);
        renderer.set_clear_color(cfg.effective_clear_color());
        renderer.set_nearest_sampling(cfg.nearest_sampling);
        // 独立顶栏改由 content_top_inset_px + Pass 5 精确隔离，legacy crt_top_inset 归零防止双重偏移
        renderer.set_crt_top_inset(0.0);
        self.last_crt_top_inset = 0.0;
    }

    pub fn keep_window_aspect(&self, vm: &GameVm) -> Option<f32> {
        let mode = vm
            .ui
            .extended
            .as_ref()
            .map(|ext| ext.settings.window_resize_mode.as_str())
            .unwrap_or("keep_aspect");
        if mode.eq_ignore_ascii_case("keep_aspect") {
            self.window_aspect(vm)
        } else {
            None
        }
    }

    pub fn borderless_resize_exclusion_rect(&self) -> [f32; 4] {
        // 覆盖独立顶栏右上角 3 颗窗口控制按钮（统一坐标系中顶栏位于 y ∈ [-bar_h, 0)）
        let (lw, _) = self.ui.logical_size();
        [lw - 280.0, -64.0, 280.0, 100.0]
    }

    pub fn on_window_resized_edge_cursor(&mut self, edge: Option<ResizeDirection>) {
        self.window_resize_edge = edge.map(map_winit_resize_edge);
    }

    /// 响应系统窗口遮挡状态变化：遮挡时暂停活跃的 `bg_video` / `crt_video` 并清空墙钟帧间隔基线；
    /// 恢复可见时清空墙钟基线并按需恢复/安全重开先前因遮挡暂停的视频流。
    pub fn on_occluded_changed(&mut self, occluded: bool) {
        self.window_occluded = occluded;
        self.last_wall_frame = None;
        if occluded {
            if self.bg_video_open
                && matches!(
                    self.bg_video.status(),
                    VideoStatus::Playing | VideoStatus::Opening
                )
            {
                self.bg_video.pause();
                self.bg_video_paused_by_occlusion = true;
            }
            if self.crt_video_open
                && matches!(
                    self.crt_video.status(),
                    VideoStatus::Playing | VideoStatus::Opening
                )
            {
                self.crt_video.pause();
                self.crt_video_paused_by_occlusion = true;
            }
        } else {
            if self.bg_video_paused_by_occlusion {
                self.bg_video_paused_by_occlusion = false;
                if self.bg_video_open {
                    self.bg_video.resume();
                    if matches!(self.bg_video.status(), VideoStatus::Error | VideoStatus::Ended) {
                        let _ = self.reopen_bg_video_from_loop_start(true);
                    }
                }
            }
            if self.crt_video_paused_by_occlusion {
                self.crt_video_paused_by_occlusion = false;
                if self.crt_video_open {
                    self.crt_video.resume();
                    if matches!(self.crt_video.status(), VideoStatus::Error | VideoStatus::Ended) {
                        let _ = self.reopen_crt_video(true);
                    }
                }
            }
        }
    }

    /// 采样真实墙钟帧间隔（秒，首次或遮挡刚恢复后为 `0.0`）并更新平滑 FPS。
    pub(crate) fn sample_wall_frame_interval(&mut self, now: Instant, fallback_dt: f32) -> f32 {
        let frame_interval_secs = match self.last_wall_frame {
            Some(prev) => now.saturating_duration_since(prev).as_secs_f32(),
            None => 0.0,
        };
        self.last_wall_frame = Some(now);

        let sample_dt = if frame_interval_secs.is_finite()
            && (0.0001..2.0).contains(&frame_interval_secs)
        {
            Some(frame_interval_secs)
        } else if fallback_dt.is_finite() && (0.0001..2.0).contains(&fallback_dt) {
            Some(fallback_dt)
        } else {
            None
        };
        if let Some(dt_secs) = sample_dt {
            let inst_fps = (1.0 / dt_secs).clamp(0.5, 9999.0);
            self.fps_smooth = self.fps_smooth * 0.9 + inst_fps * 0.1;
        }
        frame_interval_secs
    }

    /// 宿主二次兜底：前台可见时若 `bg_video` 意外进入 `Ended` / `Error`，先尝试 `seek(loop_start)` + `resume()`，
    /// 仍失败则带防抖安全重开并直接从 `loop_start_secs` 起播（避免重播开场片段）。
    pub(crate) fn recover_bg_video_if_needed(&mut self) {
        if self.window_occluded || !self.bg_video_open {
            return;
        }
        if matches!(self.bg_video.status(), VideoStatus::Ended | VideoStatus::Error) {
            let loop_start = self.ui.config.pixel_ui.main_menu.loop_start_secs.max(0.0);
            self.bg_video.seek_secs(loop_start as f64);
            self.bg_video.resume();
            self.bg_video_last_seek_at = Some(Instant::now());
            if matches!(self.bg_video.status(), VideoStatus::Ended | VideoStatus::Error) {
                let _ = self.reopen_bg_video_from_loop_start(false);
            }
        }
    }

    /// 宿主二次兜底：前台可见时若 `crt_video` 意外进入 `Ended` / `Error`，带防抖安全重开循环播放。
    pub(crate) fn recover_crt_video_if_needed(&mut self) {
        if self.window_occluded || !self.crt_video_open {
            return;
        }
        if matches!(self.crt_video.status(), VideoStatus::Ended | VideoStatus::Error) {
            let _ = self.reopen_crt_video(false);
        }
    }

    fn reopen_bg_video_from_loop_start(&mut self, force: bool) -> bool {
        if !force
            && self
                .bg_video_last_reopen_at
                .is_some_and(|t| t.elapsed().as_millis() < VIDEO_REOPEN_COOLDOWN_MS)
        {
            return false;
        }
        let Some(path) = self.bg_video_path.clone() else {
            return false;
        };
        let loop_start = self.ui.config.pixel_ui.main_menu.loop_start_secs.max(0.0);
        let opts = VideoOpenOptions {
            looping: true,
            start_secs: loop_start as f64,
            playback_rate: 1.0,
            muted: true,
        };
        let now = Instant::now();
        self.bg_video_last_reopen_at = Some(now);
        match self.bg_video.open_with_options(&path, opts) {
            Ok(()) => {
                self.bg_video.set_loop_start_secs(loop_start as f64);
                self.bg_video_open = true;
                self.bg_video_last_seek_at = Some(now);
                self.append_log(&format!("bg_video reopened at {loop_start:.2}s: {path}"));
                true
            }
            Err(e) => {
                eprintln!("[saki_runtime] 重开主菜单背景视频失败: {e}");
                self.append_log(&format!("bg_video reopen error: {e}"));
                false
            }
        }
    }

    fn reopen_crt_video(&mut self, force: bool) -> bool {
        if !force
            && self
                .crt_video_last_reopen_at
                .is_some_and(|t| t.elapsed().as_millis() < VIDEO_REOPEN_COOLDOWN_MS)
        {
            return false;
        }
        let Some(path) = self.crt_video_path.clone() else {
            return false;
        };
        let opts = VideoOpenOptions {
            looping: true,
            start_secs: 0.0,
            playback_rate: 1.0,
            muted: true,
        };
        self.crt_video_last_reopen_at = Some(Instant::now());
        match self.crt_video.open_with_options(&path, opts) {
            Ok(()) => {
                self.crt_video_open = true;
                self.append_log(&format!("crt_video reopened: {path}"));
                true
            }
            Err(e) => {
                eprintln!("[saki_runtime] 重开 CRT 动态扫描线视频失败: {e}");
                self.append_log(&format!("crt_video reopen error: {e}"));
                false
            }
        }
    }

    /// 供左键按下时做 350ms / 8px 双击检测并路由到 `PixelUiRuntime`。
    pub fn on_pointer_down(&mut self, pos: [f32; 2], right_button: bool, vm: &GameVm) {
        if !right_button {
            let now = Instant::now();
            let is_double = self.last_left_click.is_some_and(|(prev_at, prev_pos)| {
                let dx = pos[0] - prev_pos[0];
                let dy = pos[1] - prev_pos[1];
                now.duration_since(prev_at).as_millis() <= DOUBLE_CLICK_MAX_MS
                    && (dx * dx + dy * dy).sqrt() <= DOUBLE_CLICK_MAX_DIST
            });
            if is_double {
                self.last_left_click = None;
                self.ui.handle_double_click(pos, &vm.ui);
                return;
            }
            self.last_left_click = Some((now, pos));
        }
        self.ui.handle_pointer_down(pos, right_button, &vm.ui);
    }

    /// 左键松开时通知 `PixelUiRuntime` 结束交互/拖拽，并立即落盘防抖中的持久化设置。
    pub fn on_pointer_up(&mut self, pos: [f32; 2], vm: &mut GameVm) {
        self.ui.handle_pointer_up(pos, &vm.ui);
        vm.flush_persistent_settings();
    }

    /// 提前取出输入阶段在 `PixelUiRuntime` 内堆积的 VM 命令，
    /// 供 `main.rs` 在每帧 `vm.dispatch` 前消费，彻底消除滑块 1 帧视觉滞后。
    pub fn drain_pending_vm_commands(&mut self) -> Vec<UiCommand> {
        self.ui.take_pending_vm_commands()
    }

    /// 捕获存档缩略图：若 `save_thumbnail_include_ui == true`，生成不含顶栏、菜单空间与光标的
    /// 纯「外围底图 + 画中画舞台背景/边框 + 破框立绘 + 对话框」UI 绘制指令并离屏渲染 640×360 PNG。
    pub fn capture_save_thumbnail(
        &mut self,
        vm: &GameVm,
        renderer: &mut SakiRenderer,
    ) -> Option<Vec<u8>> {
        let prev_crt = renderer.crt_overlay().clone();
        let prev_vp = renderer.stage_viewport();
        let prev_backdrop = renderer.stage_backdrop_texture().cloned();
        let prev_border = renderer.stage_border();
        let prev_top_inset = renderer.content_top_inset_px();
        let prev_glitch_op = if self.glitch_active { 1.0 } else { 0.0 };

        renderer.set_crt_overlay(CrtOverlayParams::default());
        renderer.set_glitch_video_opacity(0.0);
        renderer.set_content_top_inset_px(0.0);
        renderer.clear_top_bar_commands();

        let has_stage_bg = vm.ui.in_game
            && !vm.ui.video_playing
            && vm
                .ui
                .extended
                .as_ref()
                .and_then(|ext| ext.location_key.as_deref())
                .is_some_and(|k| !k.trim().is_empty() && !k.trim().starts_with('#'));
        if has_stage_bg {
            let (lw, lh) = self.ui.logical_size();
            let (rect, u_scale) = stage_dialogue::compute_stage_frame_rect(lw, lh, true);
            renderer.set_stage_viewport(Some(rect));
            let backdrop_tex = self
                .ui
                .config
                .pixel_ui
                .stage_backdrop
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|p| TextureKey::Asset(p.to_string()));
            renderer.set_stage_backdrop_texture(backdrop_tex);
            renderer.set_stage_border(
                Some([1.0, 1.0, 1.0, 0.7529412]),
                (2.0 * u_scale).clamp(1.5, 6.0),
            );
        } else {
            renderer.set_stage_viewport(None);
            renderer.set_stage_backdrop_texture(None);
            renderer.set_stage_border(None, 0.0);
        }

        let ui_cmds = if vm.project_config.save_thumbnail_include_ui {
            let cmds = self.ui.build_save_thumbnail_commands(&vm.ui);
            self.flush_text_uploads(renderer);
            cmds
        } else {
            Vec::new()
        };

        let png = renderer
            .render_offscreen_png(
                640,
                360,
                Some(&vm.scene),
                Some(vm.assets.as_ref()),
                &ui_cmds,
            )
            .ok();

        renderer.set_crt_overlay(prev_crt);
        renderer.set_stage_viewport(prev_vp);
        renderer.set_stage_backdrop_texture(prev_backdrop);
        renderer.set_stage_border(prev_border.0, prev_border.1);
        renderer.set_content_top_inset_px(prev_top_inset);
        renderer.set_glitch_video_opacity(prev_glitch_op);
        png
    }

    /// 确保当前 `vm.ui.save_slots` 中的 `save_thumb://...` 缩略图都已异步/同步注册到 GPU 纹理池。
    pub fn sync_save_thumbnail_textures(&self, vm: &GameVm, renderer: &mut SakiRenderer) {
        let mut pending: Vec<(TextureKey, Vec<u8>)> = Vec::new();
        for slot in &vm.ui.save_slots {
            if let (Some(key_str), Some(png)) = (&slot.thumbnail_path, &slot.thumbnail_png) {
                if key_str.starts_with("save_thumb://") {
                    let key = TextureKey::Named(key_str.clone());
                    if !renderer.has_texture(&key) {
                        pending.push((key, png.clone()));
                    }
                }
            }
        }
        if !pending.is_empty() {
            renderer.prefetch_png_bytes(pending);
        }
        renderer.pump_prefetched_textures_budget(5.0);
    }

    /// 每帧构建像素 UI 帧、同步三路视频池、推送字形、音效、舞台视口、VM 命令与宿主动作。
    pub fn build_and_sync_frame(
        &mut self,
        dt: f32,
        target_size: (u32, u32),
        vm: &mut GameVm,
        renderer: &mut SakiRenderer,
        pending_commands: &mut Vec<UiCommand>,
        app_actions: &mut Vec<AppAction>,
    ) -> PixelFrameOutput {
        // 1. 采样真实墙钟帧间隔、更新平滑 FPS 与故障视频进度
        let frame_interval_secs = self.sample_wall_frame_interval(Instant::now(), dt);
        self.tick_glitch_video(dt, renderer);

        // 2. 推进主菜单背景视频帧（若处于打开态）
        if self.bg_video_open {
            if let Some(frame) = self.bg_video.poll_video_frame() {
                renderer.upload_bg_video_frame(&frame);
                self.bg_video_ready = true;
            }
            let _ = self.bg_video.poll_audio_chunks();
            self.recover_bg_video_if_needed();
        }

        // 3. 推进 CRT 动态扫描线视频帧（若处于打开态）
        if self.crt_video_open {
            if let Some(frame) = self.crt_video.poll_video_frame() {
                renderer.upload_crt_video_frame(&frame);
            }
            let _ = self.crt_video.poll_audio_chunks();
            self.recover_crt_video_if_needed();
        }

        // 4. 先同步顶栏物理高度，再计算当前帧动态逻辑画布并写入三方唯一真相，最后从 ui_vt 提取等比 pixel_scale
        let target_w = target_size.0.max(1);
        let target_h = target_size.1.max(1);
        let is_fullscreen = vm.ui.settings.fullscreen;
        let (_, base_h) = self.ui.base_logical_size();

        let mut top_inset_px = if is_fullscreen {
            0.0
        } else {
            let est_aspect = parse_aspect_ratio_setting(&vm.ui.settings.aspect_ratio)
                .unwrap_or_else(|| target_w as f32 / target_h as f32);
            let est_w = (base_h * est_aspect).clamp(base_h * 0.5, base_h * 4.0);
            let est_scale = (target_w as f32 / est_w)
                .min(target_h as f32 / base_h)
                .max(0.5);
            compute_top_bar_height_px_with_dpi(
                false,
                [est_scale, est_scale],
                self.window_scale_factor,
            )
        };
        renderer.set_content_top_inset_px(top_inset_px);

        let (mut logical_w, mut logical_h) = compute_dynamic_logical_size(
            base_h,
            target_w,
            target_h,
            top_inset_px,
            is_fullscreen,
            &vm.ui.settings.aspect_ratio,
        );
        self.ui.set_runtime_logical_size(logical_w, logical_h);
        renderer.set_virtual_canvas_size(logical_w, logical_h);
        vm.scene.set_virtual_canvas_size(logical_w, logical_h);

        let mut ui_vt = renderer.ui_viewport_transform(target_w, target_h);
        let mut pixel_scale = [ui_vt.scale_x.max(0.5), ui_vt.scale_y.max(0.5)];

        // 窗口态下若扣除顶栏后的等比缩放使顶栏物理高度产生轻微变化，做一次确定性收敛以消除任何误差或帧间抖动
        if !is_fullscreen {
            let refined_top_inset =
                compute_top_bar_height_px_with_dpi(false, pixel_scale, self.window_scale_factor);
            if (refined_top_inset - top_inset_px).abs() > 0.05 {
                top_inset_px = refined_top_inset;
                renderer.set_content_top_inset_px(top_inset_px);
                let (w2, h2) = compute_dynamic_logical_size(
                    base_h,
                    target_w,
                    target_h,
                    top_inset_px,
                    false,
                    &vm.ui.settings.aspect_ratio,
                );
                logical_w = w2;
                logical_h = h2;
                self.ui.set_runtime_logical_size(logical_w, logical_h);
                renderer.set_virtual_canvas_size(logical_w, logical_h);
                vm.scene.set_virtual_canvas_size(logical_w, logical_h);
                ui_vt = renderer.ui_viewport_transform(target_w, target_h);
                pixel_scale = [ui_vt.scale_x.max(0.5), ui_vt.scale_y.max(0.5)];
            }
        }

        let glitch_progress = if self.glitch_active {
            (self.glitch_elapsed / self.glitch_duration.max(0.05)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let host_input = PixelHostInput {
            bg_video_pos_secs: if self.bg_video_open {
                self.bg_video.position_secs() as f32
            } else {
                0.0
            },
            bg_video_ready: self.bg_video_ready,
            glitch_active: self.glitch_active,
            glitch_progress,
            is_fullscreen,
            is_maximized: self.is_maximized,
            window_resize_edge: self.window_resize_edge,
            fps: self.fps_smooth,
            dt,
            frame_interval_secs,
            is_dev_mode: self.is_dev_mode,
            pixel_scale,
            window_scale_factor: self.window_scale_factor,
        };

        let mut out = self.ui.build_frame(&vm.ui, &host_input);
        self.cursor_visible = out.cursor_visible;

        // 5. 上传字形图集与存档缩略图纹理
        self.flush_text_uploads(renderer);
        self.sync_save_thumbnail_textures(vm, renderer);

        // 6. 同步独立无边框顶栏与内容区分离（全屏时置零并清空顶栏）
        if !vm.ui.settings.fullscreen
            && out.top_bar_height_px > 0.0
            && !out.top_bar_commands.is_empty()
        {
            renderer.set_content_top_inset_px(out.top_bar_height_px);
            renderer.set_top_bar_commands(
                std::mem::take(&mut out.top_bar_commands),
                [logical_w, out.top_bar_virtual_height.max(1.0)],
            );
        } else {
            renderer.set_content_top_inset_px(0.0);
            renderer.clear_top_bar_commands();
        }

        // 7. 同步外围底图、舞台边框（#C0FFFFFF）与画中画舞台视口
        renderer.set_stage_backdrop_texture(
            out.stage_backdrop_asset
                .as_deref()
                .map(|p| TextureKey::Asset(p.to_string())),
        );
        if let Some((_, border_w)) = out.stage_border {
            renderer.set_stage_border(Some([1.0, 1.0, 1.0, 0.7529412]), border_w);
        } else {
            renderer.set_stage_border(None, 0.0);
        }
        let stage_vp = if out.stage_viewport_active {
            out.stage_viewport_rect.or(vm.project_config.stage_viewport)
        } else {
            None
        };
        renderer.set_stage_viewport(stage_vp);

        // 8. 同步三通道视频池状态（bg_video / crt_video / glitch_video）
        self.sync_bg_video(vm, renderer, out.want_bg_video, out.want_bg_video_seek);
        self.sync_crt_overlay(vm, renderer, &out.crt_params);
        if let Some(ref req) = out.want_glitch_trigger {
            self.trigger_glitch_video(vm, renderer, req);
        }

        // 9. 播放 UI 音效
        for sound_key in &out.sounds {
            play_pixel_ui_sound(vm, sound_key);
        }

        // 10. 派发 VM 命令与宿主动作
        if !out.vm_commands.is_empty() {
            pending_commands.extend(out.vm_commands.iter().cloned());
        }
        self.execute_host_actions(&out.host_actions, vm, app_actions);

        out
    }

    pub fn flush_text_uploads(&mut self, renderer: &mut SakiRenderer) {
        for up in self.ui.take_text_uploads() {
            renderer.update_glyph_atlas_region(up.x, up.y, up.w, up.h, &up.rgba);
        }
    }

    fn sync_bg_video(
        &mut self,
        vm: &GameVm,
        renderer: &mut SakiRenderer,
        want_bg: bool,
        want_seek: Option<f32>,
    ) {
        if want_bg {
            if !self.bg_video_open {
                if let Some(bg_rel) = self.ui.main_menu_bg_video().map(str::to_string) {
                    if let Some(path) = resolve_video_disk_path(vm, &bg_rel) {
                        let opts = VideoOpenOptions {
                            looping: true,
                            start_secs: 0.0,
                            playback_rate: 1.0,
                            muted: true,
                        };
                        match self.bg_video.open_with_options(&path, opts) {
                            Ok(()) => {
                                let loop_start =
                                    self.ui.config.pixel_ui.main_menu.loop_start_secs.max(0.0);
                                self.bg_video.set_loop_start_secs(loop_start as f64);
                                self.bg_video_open = true;
                                self.bg_video_ready = false;
                                self.bg_video_path = Some(path.clone());
                                self.bg_video_last_seek_at = None;
                                self.bg_video_last_reopen_at = None;
                                self.bg_video_paused_by_occlusion = false;
                                renderer.set_bg_video_visible(true);
                                self.append_log(&format!("bg_video opened: {path}"));
                            }
                            Err(e) => {
                                eprintln!("[saki_runtime] 打开主菜单背景视频失败: {e}");
                                self.append_log(&format!("bg_video open error: {e}"));
                            }
                        }
                    } else {
                        eprintln!("[saki_runtime] 未找到主菜单视频资源: {bg_rel}");
                    }
                }
            }
            if let Some(target_secs) = want_seek {
                let debounced = self
                    .bg_video_last_seek_at
                    .is_some_and(|t| t.elapsed().as_millis() < 180);
                if self.bg_video_open && !debounced {
                    self.bg_video.seek_secs(target_secs as f64);
                    self.bg_video_last_seek_at = Some(Instant::now());
                }
            }
        } else if self.bg_video_open {
            self.bg_video.stop();
            self.bg_video_open = false;
            self.bg_video_ready = false;
            self.bg_video_path = None;
            self.bg_video_last_seek_at = None;
            self.bg_video_last_reopen_at = None;
            self.bg_video_paused_by_occlusion = false;
            renderer.clear_bg_video_frame();
        }
    }

    fn sync_crt_overlay(
        &mut self,
        vm: &GameVm,
        renderer: &mut SakiRenderer,
        crt: &PixelCrtRequest,
    ) {
        // 独立顶栏已由 content_top_inset_px 物理隔离（且 Pass 5 在 CRT 之后绘制），
        // 故 legacy crt_top_inset 保持 0.0，确保 CRT content_uv 严格覆盖内容区无双重偏移。
        if self.last_crt_top_inset.abs() > 0.01 {
            renderer.set_crt_top_inset(0.0);
            self.last_crt_top_inset = 0.0;
        }

        let want_dyn = crt.enabled && crt.dynamic_opacity > 0.001;
        // 滑块拖动防抖：拖动期间不立刻在渲染线程同步 stop() / open_with_options() 重建视频解码器，
        // 仅即时调整 renderer 的 dynamic_opacity；待松手结束拖动后再真正启停 CRT 动态视频流。
        if !self.ui.is_dragging_slider() {
            if want_dyn {
                if !self.crt_video_open {
                    if let Some(crt_rel) = self.ui.crt_dynamic_video().map(str::to_string) {
                        if let Some(path) = resolve_video_disk_path(vm, &crt_rel) {
                            let opts = VideoOpenOptions {
                                looping: true,
                                start_secs: 0.0,
                                playback_rate: 1.0,
                                muted: true,
                            };
                            match self.crt_video.open_with_options(&path, opts) {
                                Ok(()) => {
                                    self.crt_video_open = true;
                                    self.crt_video_path = Some(path.clone());
                                    self.crt_video_last_reopen_at = None;
                                    self.crt_video_paused_by_occlusion = false;
                                    self.append_log(&format!("crt_video opened: {path}"));
                                }
                                Err(e) => {
                                    eprintln!("[saki_runtime] 打开 CRT 动态扫描线视频失败: {e}");
                                    self.append_log(&format!("crt_video open error: {e}"));
                                }
                            }
                        }
                    }
                }
            } else if self.crt_video_open {
                self.crt_video.stop();
                self.crt_video_open = false;
                self.crt_video_path = None;
                self.crt_video_last_reopen_at = None;
                self.crt_video_paused_by_occlusion = false;
                renderer.clear_crt_video_frame();
            }
        }

        if crt.enabled {
            let mut params = crt.to_renderer_params();
            if !want_dyn || !self.crt_video_open {
                params.dynamic_opacity = 0.0;
            }
            if params.static_opacity > 0.001 && params.static_texture.is_none() {
                if let Some(static_tex) = self
                    .ui
                    .config
                    .pixel_ui
                    .crt
                    .static_texture
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    params.static_texture = Some(TextureKey::Asset(static_tex.to_string()));
                }
            }
            renderer.set_crt_overlay(params);
        } else {
            renderer.set_crt_overlay(CrtOverlayParams::default());
        }
    }

    fn trigger_glitch_video(
        &mut self,
        vm: &GameVm,
        renderer: &mut SakiRenderer,
        req: &PixelGlitchRequest,
    ) {
        if req.nonce != 0 && req.nonce == self.glitch_last_nonce {
            return;
        }
        self.glitch_last_nonce = req.nonce;
        self.glitch_selector = self.glitch_selector.wrapping_add(1);

        let chosen_rel = if !req.video_path.trim().is_empty() {
            req.video_path.clone()
        } else {
            let candidates = &self.ui.config.pixel_ui.glitch_videos;
            if candidates.is_empty() {
                self.glitch_active = false;
                renderer.set_glitch_video_opacity(0.0);
                renderer.clear_glitch_video_frame();
                return;
            }
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64)
                .unwrap_or(0);
            candidates[((self.glitch_selector ^ nanos) as usize) % candidates.len()].clone()
        };

        let duration_secs = (req.duration_ms as f32 / 1000.0).max(0.05);
        let playback_rate = req.playback_rate.clamp(0.1, 16.0);

        if let Some(path) = resolve_video_disk_path(vm, &chosen_rel) {
            let opts = VideoOpenOptions {
                looping: false,
                start_secs: 0.0,
                playback_rate: playback_rate as f64,
                muted: true,
            };
            match self.glitch_video.open_with_options(&path, opts) {
                Ok(()) => {
                    self.glitch_active = true;
                    self.glitch_elapsed = 0.0;
                    self.glitch_duration = duration_secs;
                    renderer.set_glitch_video_opacity(1.0);
                    self.append_log(&format!(
                        "glitch_video triggered: {chosen_rel} ({}ms @ {:.1}x)",
                        req.duration_ms, playback_rate
                    ));
                }
                Err(e) => {
                    eprintln!("[saki_runtime] 打开故障转场视频失败 ({chosen_rel}): {e}");
                    self.append_log(&format!("glitch_video open error: {e}"));
                    self.glitch_active = false;
                    renderer.set_glitch_video_opacity(0.0);
                    renderer.clear_glitch_video_frame();
                }
            }
        } else {
            self.glitch_active = false;
            renderer.set_glitch_video_opacity(0.0);
            renderer.clear_glitch_video_frame();
        }
    }

    fn tick_glitch_video(&mut self, dt: f32, renderer: &mut SakiRenderer) {
        if !self.glitch_active {
            return;
        }
        self.glitch_elapsed += dt;
        if let Some(frame) = self.glitch_video.poll_video_frame() {
            renderer.upload_glitch_video_frame(&frame);
        }
        let _ = self.glitch_video.poll_audio_chunks();

        let status = self.glitch_video.status();
        let finished = self.glitch_elapsed >= self.glitch_duration
            || self.glitch_elapsed >= 1.5
            || matches!(status, VideoStatus::Error)
            || (matches!(status, VideoStatus::Ended) && self.glitch_elapsed >= 0.03);
        if finished {
            self.glitch_video.stop();
            self.glitch_active = false;
            self.glitch_elapsed = 0.0;
            renderer.set_glitch_video_opacity(0.0);
            renderer.clear_glitch_video_frame();
        }
    }

    fn execute_host_actions(
        &mut self,
        actions: &[PixelHostAction],
        vm: &mut GameVm,
        app_actions: &mut Vec<AppAction>,
    ) {
        for act in actions {
            match act {
                PixelHostAction::DragWindow => {
                    app_actions.push(AppAction::DragWindow);
                }
                PixelHostAction::DragResizeWindow(edge) => {
                    app_actions.push(AppAction::DragResizeWindow(map_pixel_ui_resize_dir(*edge)));
                }
                PixelHostAction::MinimizeWindow => {
                    app_actions.push(AppAction::MinimizeWindow);
                }
                PixelHostAction::ToggleMaximizeWindow => {
                    app_actions.push(AppAction::ToggleMaximizeWindow);
                }
                PixelHostAction::ToggleFullscreen => {
                    let next = !vm.ui.settings.fullscreen;
                    // 仅经由 VM 派发 SetFullscreen，由 UiEvent::ToggleFullscreen 在 main.rs 统一推一次
                    // AppAction::SetFullscreen，避免双重推送导致全屏状态抖动。
                    vm.dispatch(UiCommand::SetFullscreen(next), None);
                }
                PixelHostAction::ForceQuit => {
                    self.append_log("ForceQuit requested after quit loading transition");
                    vm.flush_persistent_settings();
                    vm.flush_persistent();
                    app_actions.push(AppAction::ForceQuit);
                }
                PixelHostAction::SetKeepAspect(keep) => {
                    app_actions.push(AppAction::SetKeepAspect(if *keep {
                        self.window_aspect(vm)
                    } else {
                        None
                    }));
                }
                PixelHostAction::SetWindowsFileLog(enabled) => {
                    if *enabled && !self.file_log_enabled {
                        self.file_log_enabled = true;
                        self.append_log("File logging enabled by user");
                    } else if !*enabled && self.file_log_enabled {
                        self.append_log("File logging disabled by user");
                        self.file_log_enabled = false;
                    }
                }
                PixelHostAction::WritePlayerExpressionTag {
                    script_path,
                    line,
                    tag,
                } => {
                    let allowed_tags: Vec<&str> = self
                        .ui
                        .config
                        .dialogue_ext
                        .protagonist_expressions
                        .iter()
                        .map(|e| e.tag.trim())
                        .filter(|t| !t.is_empty())
                        .collect();
                    match write_player_expression_tag(
                        &self.project_root,
                        script_path,
                        *line,
                        tag,
                        &allowed_tags,
                    ) {
                        Ok(written_path) => {
                            let msg = format!(
                                "已写回主角表情标签 `{tag}` -> {}:{}",
                                written_path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or(script_path),
                                line
                            );
                            self.append_log(&msg);
                            vm.show_toast(&msg);
                        }
                        Err(e) => {
                            let msg = format!("写回主角表情标签失败: {e}");
                            eprintln!("[saki_runtime] {msg}");
                            self.append_log(&msg);
                            vm.show_toast(&msg);
                        }
                    }
                }
            }
        }
    }

    pub fn append_log(&self, line: &str) {
        if !self.file_log_enabled {
            return;
        }
        if let Some(parent) = self.file_log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file_log_path)
        {
            let _ = writeln!(f, "[{secs}] {line}");
        }
    }
}

/// 将 `winit::window::ResizeDirection` 映射到 `PixelUiRuntime` 的 `ResizeEdge`。
pub fn map_winit_resize_edge(dir: ResizeDirection) -> ResizeEdge {
    match dir {
        ResizeDirection::North => ResizeEdge::North,
        ResizeDirection::South => ResizeEdge::South,
        ResizeDirection::East => ResizeEdge::East,
        ResizeDirection::West => ResizeEdge::West,
        ResizeDirection::NorthEast => ResizeEdge::NorthEast,
        ResizeDirection::NorthWest => ResizeEdge::NorthWest,
        ResizeDirection::SouthEast => ResizeEdge::SouthEast,
        ResizeDirection::SouthWest => ResizeEdge::SouthWest,
    }
}

/// 将像素界面 `ResizeEdge` 映射到 `saki_app::AppResizeDirection`。
pub fn map_pixel_ui_resize_dir(edge: ResizeEdge) -> AppResizeDirection {
    match edge {
        ResizeEdge::North => AppResizeDirection::North,
        ResizeEdge::South => AppResizeDirection::South,
        ResizeEdge::East => AppResizeDirection::East,
        ResizeEdge::West => AppResizeDirection::West,
        ResizeEdge::NorthEast => AppResizeDirection::NorthEast,
        ResizeEdge::NorthWest => AppResizeDirection::NorthWest,
        ResizeEdge::SouthEast => AppResizeDirection::SouthEast,
        ResizeEdge::SouthWest => AppResizeDirection::SouthWest,
    }
}

/// 将 `AppKey` 映射为 `PixelUiRuntime::handle_key_down` 期望的按键名称。
pub fn app_key_to_pixel_ui_str(key: &AppKey) -> Option<&str> {
    match key {
        AppKey::Enter => Some("Enter"),
        AppKey::Space => Some("Space"),
        AppKey::Escape => Some("Escape"),
        AppKey::Backspace => Some("Backspace"),
        AppKey::Delete => Some("Delete"),
        AppKey::Tab => Some("Tab"),
        AppKey::Up => Some("ArrowUp"),
        AppKey::Down => Some("ArrowDown"),
        AppKey::Left => Some("ArrowLeft"),
        AppKey::Right => Some("ArrowRight"),
        AppKey::Home => Some("Home"),
        AppKey::End => Some("End"),
        AppKey::PageUp => Some("PageUp"),
        AppKey::PageDown => Some("PageDown"),
        AppKey::F5 => Some("F5"),
        AppKey::F9 => Some("F9"),
        AppKey::F11 => Some("F11"),
        AppKey::F12 => Some("F12"),
        AppKey::Char(s) => Some(s.as_str()),
        AppKey::Control | AppKey::Super => None,
    }
}

/// 播放像素 UI 音效（优先映射至 `saki.config.json` 配置的 `UiSoundKind`，否则直接回落资产存储）。
fn play_pixel_ui_sound(vm: &GameVm, sound_key: &str) {
    if vm.ui.settings.all_muted {
        return;
    }
    let key = sound_key.trim();
    if key.is_empty() {
        return;
    }
    let played = match key {
        "ui_click" | "click" | "button" => vm.play_ui_sound(UiSoundKind::Button),
        "ui_hover" | "hover" => vm.play_ui_sound(UiSoundKind::Hover),
        "ui_back" | "back" | "switch" => vm.play_ui_sound(UiSoundKind::Switch),
        "ui_adjust" | "adjust" | "slider" => vm.play_ui_sound(UiSoundKind::Slider),
        _ => false,
    };
    if played {
        return;
    }
    let candidates = [
        key.to_string(),
        format!("Assets/{}", key.trim_start_matches('/')),
        format!("Assets/sound/{key}"),
        format!("Assets/sound/{key}.mp3"),
        format!("Assets/sound/{key}.wav"),
    ];
    for cand in &candidates {
        if vm.assets.exists(cand) {
            let _ = vm
                .audio
                .play_ui_sound_from_store(vm.assets.as_ref(), cand, 1.0);
            return;
        }
    }
}

/// 解析视频资产到可供 `liberika` 打开的本地磁盘路径（支持开发散文件与 `.sakipak` 临时解包缓存）。
fn resolve_video_disk_path(vm: &GameVm, rel: &str) -> Option<String> {
    let trimmed = rel.trim().trim_start_matches('/');
    let stripped = trimmed
        .strip_prefix("Assets/")
        .or_else(|| trimmed.strip_prefix("assets/"))
        .unwrap_or(trimmed);
    let candidates = [
        trimmed.to_string(),
        format!("Assets/{stripped}"),
        stripped.to_string(),
    ];

    for cand in &candidates {
        if let Some(p) = vm.assets.resolve_disk_path(cand) {
            if p.is_file() {
                return Some(p.to_string_lossy().into_owned());
            }
        }
    }

    // Standalone `.sakipak` 封包回退：将视频提取到临时缓存目录供 liberika 流式读取
    for cand in &candidates {
        if let Ok(bytes) = vm.assets.read_bytes(cand) {
            let cache_dir = std::env::temp_dir().join("saki_pixel_ui_video_cache");
            let _ = fs::create_dir_all(&cache_dir);
            let safe_name = cand.replace(['/', '\\', ':'], "_");
            let out_path = cache_dir.join(safe_name);
            let need_write = fs::metadata(&out_path)
                .map(|m| m.len() != bytes.len() as u64)
                .unwrap_or(true);
            if !need_write || fs::write(&out_path, &bytes).is_ok() {
                return Some(out_path.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// 安全将主角表情标签写回 `.sks` 指定行末尾（仅允许写入工程目录内 `.sks` 文件）。
pub fn write_player_expression_tag(
    project_root: &Path,
    script_path: &str,
    line_1based: usize,
    tag: &str,
    allowed_tags: &[&str],
) -> anyhow::Result<PathBuf> {
    let clean_tag = tag.trim();
    if clean_tag.is_empty() || !allowed_tags.contains(&clean_tag) {
        anyhow::bail!("非法主角表情标签: {clean_tag}");
    }
    if line_1based == 0 {
        anyhow::bail!("无效行号: 0");
    }

    let raw_path = Path::new(script_path);
    let resolved = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        project_root.join(raw_path)
    };
    let canon_root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let canon_target = resolved.canonicalize().map_err(|e| {
        anyhow::anyhow!("脚本文件不存在 ({}): {e}", resolved.display())
    })?;
    if !canon_target.starts_with(&canon_root) {
        anyhow::bail!(
            "拒绝写入工程目录以外的文件: {}",
            canon_target.display()
        );
    }
    if canon_target.extension().and_then(|s| s.to_str()) != Some("sks") {
        anyhow::bail!("仅允许回写 .sks 剧本文件: {}", canon_target.display());
    }

    let content = fs::read_to_string(&canon_target)?;
    let line_ending = if content.contains("\r\n") { "\r\n" } else { "\n" };
    let trailing_newline = content.ends_with('\n');
    let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
    let idx = line_1based - 1;
    if idx >= lines.len() {
        anyhow::bail!(
            "行号 {} 超出文件总行数 {}",
            line_1based,
            lines.len()
        );
    }

    lines[idx] = update_sks_line_expression_tag(&lines[idx], clean_tag, allowed_tags);
    let mut out = lines.join(line_ending);
    if trailing_newline {
        out.push_str(line_ending);
    }
    fs::write(&canon_target, out)?;
    Ok(canon_target)
}

/// 在单行 `.sks` 对白末尾安全追加或替换主角表情标签，保留行尾 `//` 注释。
pub fn update_sks_line_expression_tag(
    raw_line: &str,
    new_tag: &str,
    allowed_tags: &[&str],
) -> String {
    let (code_part, comment_part) = split_sks_trailing_comment(raw_line);
    let trimmed_end = code_part.trim_end();

    // 查找最后一个闭合双引号（跳过引号内字符串内容）
    let updated_code = if let Some(last_quote) = trimmed_end.rfind('"') {
        let before_and_quote = &trimmed_end[..=last_quote];
        let after_quote = trimmed_end[last_quote + 1..].trim();
        let mut tokens: Vec<&str> = after_quote.split_whitespace().collect();
        if let Some(pos) = tokens
            .iter()
            .rposition(|tok| allowed_tags.contains(tok))
        {
            tokens[pos] = new_tag;
        } else {
            tokens.push(new_tag);
        }
        format!("{before_and_quote} {}", tokens.join(" "))
    } else {
        let mut tokens: Vec<&str> = trimmed_end.split_whitespace().collect();
        if let Some(last) = tokens.last_mut() {
            if allowed_tags.contains(last) {
                *last = new_tag;
                tokens.join(" ")
            } else {
                format!("{trimmed_end} {new_tag}")
            }
        } else {
            new_tag.to_string()
        }
    };

    if let Some(comment) = comment_part {
        format!("{updated_code} {comment}")
    } else {
        updated_code
    }
}

fn split_sks_trailing_comment(line: &str) -> (&str, Option<&str>) {
    let mut in_quotes = false;
    let mut escape = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if escape {
            escape = false;
            i += 1;
            continue;
        }
        if b == b'\\' && in_quotes {
            escape = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }
        if !in_quotes && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return (&line[..i], Some(line[i..].trim_start()));
        }
        i += 1;
    }
    (line, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TAGS: &[&str] = &["neutral", "neutral_then_away", "happy", "sad"];

    #[test]
    fn sks_expression_tag_append_replace_and_comment_preserved() {
        assert_eq!(
            update_sks_line_expression_tag(r#""窗外下起了小雨。/jp /""#, "neutral", TEST_TAGS),
            r#""窗外下起了小雨。/jp /" neutral"#
        );
        assert_eq!(
            update_sks_line_expression_tag(
                r#""今天天气真不错。/jp /" neutral"#,
                "happy",
                TEST_TAGS
            ),
            r#""今天天气真不错。/jp /" happy"#
        );
        assert_eq!(
            update_sks_line_expression_tag(
                r#"me "稍等一下，我马上过来。" sad // 调试注释"#,
                "neutral_then_away",
                TEST_TAGS
            ),
            r#"me "稍等一下，我马上过来。" neutral_then_away // 调试注释"#
        );
    }

    #[test]
    fn write_expression_tag_modifies_target_line_safely() {
        let dir = std::env::temp_dir().join(format!(
            "saki_expr_tag_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sks = dir.join("test_label.sks");
        fs::write(&sks, "label start\n\"测试台词\" neutral\n\"第二句\"\n").unwrap();

        write_player_expression_tag(&dir, "test_label.sks", 2, "happy", TEST_TAGS).unwrap();
        let after = fs::read_to_string(&sks).unwrap();
        assert_eq!(after, "label start\n\"测试台词\" happy\n\"第二句\"\n");

        // 拒绝非法标签与越界路径
        assert!(
            write_player_expression_tag(&dir, "test_label.sks", 2, "evil_tag", TEST_TAGS).is_err()
        );
        assert!(
            write_player_expression_tag(&dir, "../outside.sks", 1, "neutral", TEST_TAGS).is_err()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_aspect_ratio_setting_handles_presets_custom_and_free() {
        assert!((parse_aspect_ratio_setting("16:9").unwrap() - (16.0 / 9.0)).abs() < 1e-5);
        assert!((parse_aspect_ratio_setting("16_9").unwrap() - (16.0 / 9.0)).abs() < 1e-5);
        assert!((parse_aspect_ratio_setting("16:10").unwrap() - 1.6).abs() < 1e-5);
        assert!((parse_aspect_ratio_setting("16_10").unwrap() - 1.6).abs() < 1e-5);
        assert!((parse_aspect_ratio_setting("5:4").unwrap() - 1.25).abs() < 1e-5);
        assert!((parse_aspect_ratio_setting("5_4").unwrap() - 1.25).abs() < 1e-5);
        assert!((parse_aspect_ratio_setting("4:3").unwrap() - (4.0 / 3.0)).abs() < 1e-5);
        assert!(parse_aspect_ratio_setting("free").is_none());
        assert!(parse_aspect_ratio_setting("FREE").is_none());
        assert!(parse_aspect_ratio_setting("auto").is_none());
        assert!(parse_aspect_ratio_setting("").is_none());
        assert!(parse_aspect_ratio_setting("   ").is_none());
        assert!(parse_aspect_ratio_setting("invalid").is_none());
        assert!(parse_aspect_ratio_setting("0:9").is_none());
    }

    #[test]
    fn dynamic_logical_size_fullscreen_and_windowed_modes() {
        // 1. 全屏 16:10（2560x1600）：即使传入旧顶栏高度或窗口比例设置，也按真实物理屏比例 16:10 输出无黑边零拉伸画布
        let (fs_16_10_w, fs_16_10_h) =
            compute_dynamic_logical_size(1080.0, 2560, 1600, 64.0, true, "16:9");
        assert!((fs_16_10_w - 1728.0).abs() < 1e-3);
        assert!((fs_16_10_h - 1080.0).abs() < 1e-3);

        // 2. 全屏刘海屏（例如 3024x1964 与 3024x1890）：精确匹配物理宽高比，绝不硬编码 16:9
        let (notch_w, notch_h) =
            compute_dynamic_logical_size(1080.0, 3024, 1964, 0.0, true, "5:4");
        let expected_notch_w = 1080.0 * (3024.0 / 1964.0);
        assert!((notch_w - expected_notch_w).abs() < 1e-2);
        assert!((notch_h - 1080.0).abs() < 1e-3);

        let (notch_safe_w, notch_safe_h) =
            compute_dynamic_logical_size(1080.0, 3024, 1890, 0.0, true, "16:9");
        assert!((notch_safe_w - 1728.0).abs() < 1e-3);
        assert!((notch_safe_h - 1080.0).abs() < 1e-3);

        // 3. 窗口态 16:9 / 16:10 / 5:4 预设比例
        let (w_16_9, h_16_9) =
            compute_dynamic_logical_size(1080.0, 1280, 756, 36.0, false, "16:9");
        assert!((w_16_9 - 1920.0).abs() < 1e-3);
        assert!((h_16_9 - 1080.0).abs() < 1e-3);

        let (w_16_10, h_16_10) =
            compute_dynamic_logical_size(1080.0, 1280, 836, 36.0, false, "16:10");
        assert!((w_16_10 - 1728.0).abs() < 1e-3);
        assert!((h_16_10 - 1080.0).abs() < 1e-3);

        let (w_5_4, h_5_4) =
            compute_dynamic_logical_size(1080.0, 1000, 836, 36.0, false, "5:4");
        assert!((w_5_4 - 1350.0).abs() < 1e-3);
        assert!((h_5_4 - 1080.0).abs() < 1e-3);

        // 4. 窗口态 free / 空 / 未识别：按扣除顶栏后的真实内容区比例 target_w / (target_h - top_inset_px)
        let (w_free, h_free) =
            compute_dynamic_logical_size(1080.0, 1400, 1040, 40.0, false, "free");
        assert!((w_free - 1080.0 * 1.4).abs() < 1e-3);
        assert!((h_free - 1080.0).abs() < 1e-3);

        let (w_empty, _) = compute_dynamic_logical_size(1080.0, 1400, 1040, 40.0, false, "");
        assert!((w_empty - 1080.0 * 1.4).abs() < 1e-3);

        let (w_unknown, _) =
            compute_dynamic_logical_size(1080.0, 1400, 1040, 40.0, false, "unknown");
        assert!((w_unknown - 1080.0 * 1.4).abs() < 1e-3);

        // 5. 极端纵横比夹紧至 [base_h * 0.5, base_h * 4.0]
        let (w_narrow, _) =
            compute_dynamic_logical_size(1080.0, 200, 1000, 0.0, true, "16:9");
        assert!((w_narrow - 540.0).abs() < 1e-3);

        let (w_wide, _) =
            compute_dynamic_logical_size(1080.0, 6000, 1000, 0.0, true, "16:9");
        assert!((w_wide - 4320.0).abs() < 1e-3);
    }

    #[test]
    fn pixel_ui_host_window_aspect_follows_vm_settings_dynamically() {
        let dir = std::env::temp_dir().join(format!(
            "saki_pixel_host_aspect_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let game_dir = dir.join("game");
        let saves_dir = dir.join("saves");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&saves_dir).unwrap();
        fs::write(game_dir.join("start.sks"), "label start\n\"测试对白\"\n").unwrap();

        let storage = Box::new(saki_assets::LocalSaveStorage::new(saves_dir.clone()).unwrap());
        let mut vm = GameVm::load_project(dir.clone(), storage).unwrap();
        let host = PixelUiRuntimeHost::new(
            &vm,
            vec![game_dir.clone()],
            dir.clone(),
            &saves_dir,
            false,
            Arc::new(vm.project_config.clone()),
        );

        // 默认 16:9
        vm.ui.settings.aspect_ratio = "16:9".into();
        assert!((host.window_aspect(&vm).unwrap() - (16.0 / 9.0)).abs() < 1e-5);
        assert!((host.keep_window_aspect(&vm).unwrap() - (16.0 / 9.0)).abs() < 1e-5);

        // 动态切换到 16:10 / 5:4，不再写死 16:9
        vm.ui.settings.aspect_ratio = "16:10".into();
        assert!((host.window_aspect(&vm).unwrap() - 1.6).abs() < 1e-5);
        assert!((host.keep_window_aspect(&vm).unwrap() - 1.6).abs() < 1e-5);

        vm.ui.settings.aspect_ratio = "5:4".into();
        assert!((host.window_aspect(&vm).unwrap() - 1.25).abs() < 1e-5);
        assert!((host.keep_window_aspect(&vm).unwrap() - 1.25).abs() < 1e-5);

        // free 模式解除比例锁
        vm.ui.settings.aspect_ratio = "free".into();
        assert!(host.window_aspect(&vm).is_none());
        assert!(host.keep_window_aspect(&vm).is_none());

        // 若 extended.window_resize_mode == "free"，即使比例为 16:10 也解除窗口比例锁
        vm.ui.settings.aspect_ratio = "16:10".into();
        if let Some(ext) = vm.ui.extended.as_mut() {
            ext.settings.window_resize_mode = "free".into();
            assert!((host.window_aspect(&vm).unwrap() - 1.6).abs() < 1e-5);
            assert!(host.keep_window_aspect(&vm).is_none());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[derive(Default)]
    struct MockVideoState {
        status: VideoStatus,
        resume_result_status: Option<VideoStatus>,
        seek_result_status: Option<VideoStatus>,
        pause_count: usize,
        resume_count: usize,
        seek_calls: Vec<f64>,
        open_calls: Vec<(String, VideoOpenOptions)>,
        loop_start_calls: Vec<f64>,
    }

    struct MockVideoPlayer {
        state: Arc<std::sync::Mutex<MockVideoState>>,
    }

    impl MockVideoPlayer {
        fn new(initial_status: VideoStatus) -> (Self, Arc<std::sync::Mutex<MockVideoState>>) {
            let state = Arc::new(std::sync::Mutex::new(MockVideoState {
                status: initial_status,
                ..MockVideoState::default()
            }));
            (
                Self {
                    state: Arc::clone(&state),
                },
                state,
            )
        }
    }

    impl VideoPlayer for MockVideoPlayer {
        fn open(&mut self, uri: &str, looping: bool) -> anyhow::Result<()> {
            self.open_with_options(
                uri,
                VideoOpenOptions {
                    looping,
                    ..VideoOpenOptions::default()
                },
            )
        }

        fn open_with_options(
            &mut self,
            uri: &str,
            options: VideoOpenOptions,
        ) -> anyhow::Result<()> {
            let mut st = self.state.lock().unwrap();
            st.open_calls.push((uri.to_string(), options));
            st.status = VideoStatus::Playing;
            Ok(())
        }

        fn pause(&mut self) {
            let mut st = self.state.lock().unwrap();
            st.pause_count += 1;
            st.status = VideoStatus::Paused;
        }

        fn resume(&mut self) {
            let mut st = self.state.lock().unwrap();
            st.resume_count += 1;
            st.status = st.resume_result_status.unwrap_or(VideoStatus::Playing);
        }

        fn stop(&mut self) {
            let mut st = self.state.lock().unwrap();
            st.status = VideoStatus::Idle;
        }

        fn seek(&mut self, secs: f64) {
            let mut st = self.state.lock().unwrap();
            st.seek_calls.push(secs);
            if let Some(next) = st.seek_result_status {
                st.status = next;
            }
        }

        fn set_loop_start_secs(&mut self, secs: f64) {
            let mut st = self.state.lock().unwrap();
            st.loop_start_calls.push(secs);
        }

        fn status(&self) -> VideoStatus {
            self.state.lock().unwrap().status
        }

        fn poll_video_frame(&mut self) -> Option<saki_video::VideoFrameData> {
            None
        }

        fn poll_audio_chunks(&mut self) -> Vec<saki_video::VideoAudioChunk> {
            Vec::new()
        }
    }

    fn build_test_pixel_host(test_tag: &str, loop_start_secs: f32) -> (PathBuf, PixelUiRuntimeHost) {
        let dir = std::env::temp_dir().join(format!(
            "saki_pixel_host_{test_tag}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let game_dir = dir.join("game");
        let saves_dir = dir.join("saves");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&saves_dir).unwrap();
        fs::write(game_dir.join("start.sks"), "label start\n\"测试对白\"\n").unwrap();

        let storage = Box::new(saki_assets::LocalSaveStorage::new(saves_dir.clone()).unwrap());
        let vm = GameVm::load_project(dir.clone(), storage).unwrap();
        let mut cfg = vm.project_config.clone();
        cfg.pixel_ui.main_menu.loop_start_secs = loop_start_secs;
        let host = PixelUiRuntimeHost::new(
            &vm,
            vec![game_dir],
            dir.clone(),
            &saves_dir,
            false,
            Arc::new(cfg),
        );
        (dir, host)
    }

    #[test]
    fn wall_frame_interval_and_occlusion_reset_support_high_and_low_fps() {
        let (dir, mut host) = build_test_pixel_host("wall_interval", 4.5);
        let t0 = Instant::now();

        // 1. 首帧返回 0.0，不伪造首帧墙钟间隔
        assert_eq!(host.sample_wall_frame_interval(t0, 1.0 / 60.0), 0.0);

        // 2. 连续 500 FPS 墙钟间隔（2ms）：不应被旧 240 FPS 封顶截断
        let mut t = t0;
        for _ in 0..80 {
            t += std::time::Duration::from_millis(2);
            let interval = host.sample_wall_frame_interval(t, 0.016);
            assert!((interval - 0.002).abs() < 1e-4);
        }
        assert!(
            host.fps_smooth > 350.0,
            "fps_smooth 应突破旧 240 上限并逼近真实 500 FPS，实测 {}",
            host.fps_smooth
        );

        // 3. 遮挡与恢复均清空 last_wall_frame，恢复首帧 frame_interval_secs 必须归零
        host.on_occluded_changed(true);
        assert!(host.window_occluded);
        assert!(host.last_wall_frame.is_none());

        host.on_occluded_changed(false);
        assert!(!host.window_occluded);
        assert!(host.last_wall_frame.is_none());

        let t_resume = t + std::time::Duration::from_secs(10);
        assert_eq!(host.sample_wall_frame_interval(t_resume, 0.016), 0.0);
        let t_after = t_resume + std::time::Duration::from_millis(100);
        let next_interval = host.sample_wall_frame_interval(t_after, 0.016);
        assert!((next_interval - 0.1).abs() < 1e-3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn occlusion_pauses_and_safely_recovers_bg_and_crt_videos() {
        let (dir, mut host) = build_test_pixel_host("occlusion_recover", 6.25);
        let (bg_player, bg_state) = MockVideoPlayer::new(VideoStatus::Playing);
        let (crt_player, crt_state) = MockVideoPlayer::new(VideoStatus::Opening);

        host.bg_video = Box::new(bg_player);
        host.bg_video_open = true;
        host.bg_video_path = Some("/tmp/fake_bg.mp4".to_string());
        host.crt_video = Box::new(crt_player);
        host.crt_video_open = true;
        host.crt_video_path = Some("/tmp/fake_crt.mp4".to_string());

        // 遮挡时应暂停正在播放/打开的 bg_video 与 crt_video 并记录标记
        host.on_occluded_changed(true);
        assert!(host.bg_video_paused_by_occlusion);
        assert!(host.crt_video_paused_by_occlusion);
        assert_eq!(bg_state.lock().unwrap().pause_count, 1);
        assert_eq!(crt_state.lock().unwrap().pause_count, 1);

        // 模拟后台挂起期间底层会话失效，resume() 后仍停留在 Error / Ended
        bg_state.lock().unwrap().resume_result_status = Some(VideoStatus::Error);
        crt_state.lock().unwrap().resume_result_status = Some(VideoStatus::Ended);

        // 切回前台：先 resume()，若仍为 Error/Ended 则安全重开（bg_video 从 loop_start_secs 起播）
        host.on_occluded_changed(false);
        assert!(!host.bg_video_paused_by_occlusion);
        assert!(!host.crt_video_paused_by_occlusion);
        {
            let bg = bg_state.lock().unwrap();
            assert_eq!(bg.resume_count, 1);
            assert_eq!(bg.open_calls.len(), 1);
            assert_eq!(bg.open_calls[0].0, "/tmp/fake_bg.mp4");
            assert!(bg.open_calls[0].1.looping);
            assert!((bg.open_calls[0].1.start_secs - 6.25).abs() < 1e-6);
            assert_eq!(bg.status, VideoStatus::Playing);
        }
        {
            let crt = crt_state.lock().unwrap();
            assert_eq!(crt.resume_count, 1);
            assert_eq!(crt.open_calls.len(), 1);
            assert_eq!(crt.open_calls[0].0, "/tmp/fake_crt.mp4");
            assert!(crt.open_calls[0].1.looping);
            assert!((crt.open_calls[0].1.start_secs - 0.0).abs() < 1e-6);
            assert_eq!(crt.status, VideoStatus::Playing);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_fallback_recovers_ended_or_error_with_debounce_and_skips_when_occluded() {
        let (dir, mut host) = build_test_pixel_host("fallback_recover", 8.5);
        let (bg_player, bg_state) = MockVideoPlayer::new(VideoStatus::Error);
        let (crt_player, crt_state) = MockVideoPlayer::new(VideoStatus::Error);

        host.bg_video = Box::new(bg_player);
        host.bg_video_open = true;
        host.bg_video_path = Some("/tmp/fake_bg_loop.mp4".to_string());
        host.crt_video = Box::new(crt_player);
        host.crt_video_open = true;
        host.crt_video_path = Some("/tmp/fake_crt_loop.mp4".to_string());

        // 1. 遮挡态下不触发宿主兜底重开
        host.window_occluded = true;
        host.recover_bg_video_if_needed();
        host.recover_crt_video_if_needed();
        assert!(bg_state.lock().unwrap().seek_calls.is_empty());
        assert!(bg_state.lock().unwrap().open_calls.is_empty());
        assert!(crt_state.lock().unwrap().open_calls.is_empty());

        // 2. 前台可见且 bg_video 处于 Error：seek + resume 仍失败 -> 触发从 loop_start_secs 安全重开
        host.window_occluded = false;
        bg_state.lock().unwrap().seek_result_status = Some(VideoStatus::Error);
        bg_state.lock().unwrap().resume_result_status = Some(VideoStatus::Error);
        host.recover_bg_video_if_needed();
        {
            let bg = bg_state.lock().unwrap();
            assert_eq!(bg.seek_calls.len(), 1);
            assert!((bg.seek_calls[0] - 8.5).abs() < 1e-6);
            assert_eq!(bg.resume_count, 1);
            assert_eq!(bg.open_calls.len(), 1);
            assert!((bg.open_calls[0].1.start_secs - 8.5).abs() < 1e-6);
            assert_eq!(bg.status, VideoStatus::Playing);
        }

        // 3. 冷却窗口内再次异常不会立刻刷屏重开（防抖生效）
        bg_state.lock().unwrap().status = VideoStatus::Ended;
        host.recover_bg_video_if_needed();
        assert_eq!(bg_state.lock().unwrap().open_calls.len(), 1);

        // 4. 前台可见且 crt_video 处于 Error -> 安全重开一次，冷却窗口内再次异常被防抖拦截
        host.recover_crt_video_if_needed();
        assert_eq!(crt_state.lock().unwrap().open_calls.len(), 1);
        assert_eq!(crt_state.lock().unwrap().status, VideoStatus::Playing);
        crt_state.lock().unwrap().status = VideoStatus::Error;
        host.recover_crt_video_if_needed();
        assert_eq!(crt_state.lock().unwrap().open_calls.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn initial_window_size_reserves_top_bar_and_eliminates_startup_pillarbox() {
        let dir = std::env::temp_dir().join(format!(
            "saki_pixel_host_init_size_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let game_dir = dir.join("game");
        let saves_dir = dir.join("saves");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&saves_dir).unwrap();
        fs::write(game_dir.join("start.sks"), "label start\n\"测试对白\"\n").unwrap();

        let storage = Box::new(saki_assets::LocalSaveStorage::new(saves_dir.clone()).unwrap());
        let mut vm = GameVm::load_project(dir.clone(), storage).unwrap();
        let host = PixelUiRuntimeHost::new(
            &vm,
            vec![game_dir.clone()],
            dir.clone(),
            &saves_dir,
            false,
            Arc::new(vm.project_config.clone()),
        );

        // 16:9 窗口态：内容区 1280×720 + 顶栏 30dp = 1280×750，左右黑边为 0
        vm.ui.settings.fullscreen = false;
        vm.ui.settings.aspect_ratio = "16:9".into();
        let (w169, h169) = host.initial_window_size(&vm);
        assert_eq!((w169, h169), (1280, 750));
        let top_2x = compute_top_bar_height_px_with_dpi(false, [720.0 * 2.0 / 1080.0; 2], 2.0);
        let content_h_2x = (h169 as f32 * 2.0) - top_2x;
        let content_w_2x = w169 as f32 * 2.0;
        assert!(
            ((content_w_2x / content_h_2x) - (16.0 / 9.0)).abs() < 1e-4,
            "2x DPI 启动内容区应严格匹配 16:9，无任何左右黑边"
        );

        // 16:10 与 5:4 窗口态同样精确预留顶栏高度
        vm.ui.settings.aspect_ratio = "16:10".into();
        assert_eq!(host.initial_window_size(&vm), (1152, 750));
        vm.ui.settings.aspect_ratio = "5:4".into();
        assert_eq!(host.initial_window_size(&vm), (900, 750));

        // 全屏态不预留顶栏高度
        vm.ui.settings.fullscreen = true;
        vm.ui.settings.aspect_ratio = "16:9".into();
        assert_eq!(host.initial_window_size(&vm), (1280, 720));

        let _ = fs::remove_dir_all(&dir);
    }
}
