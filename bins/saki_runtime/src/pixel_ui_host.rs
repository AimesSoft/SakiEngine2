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
    PIXEL_LOGICAL_H, PIXEL_LOGICAL_W, PixelCrtRequest, PixelFrameOutput, PixelGlitchRequest,
    PixelHostAction, PixelHostInput, PixelUiRuntime, ResizeEdge,
    compute_top_bar_height_px_with_dpi, stage_dialogue,
};
use saki_video::{VideoOpenOptions, VideoPlayer, VideoStatus, create_default_video_player};
use saki_vm::{GameVm, UiCommand, UiSoundKind};

/// 双击检测时间窗口（毫秒）与位移阈值（逻辑像素）。
const DOUBLE_CLICK_MAX_MS: u128 = 350;
const DOUBLE_CLICK_MAX_DIST: f32 = 8.0;
/// 像素画中画界面默认 16:9 锁定纵横比。
pub const PIXEL_UI_WINDOW_ASPECT: f32 = PIXEL_LOGICAL_W / PIXEL_LOGICAL_H;

pub struct PixelUiRuntimeHost {
    pub ui: PixelUiRuntime,
    bg_video: Box<dyn VideoPlayer>,
    bg_video_open: bool,
    bg_video_ready: bool,
    bg_video_last_seek_at: Option<Instant>,
    crt_video: Box<dyn VideoPlayer>,
    crt_video_open: bool,
    glitch_video: Box<dyn VideoPlayer>,
    glitch_active: bool,
    glitch_elapsed: f32,
    glitch_duration: f32,
    glitch_last_nonce: u64,
    glitch_selector: u64,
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
        let ui = PixelUiRuntime::new(
            asset_roots,
            Some(vm.assets.clone()),
            project_root.clone(),
            config,
        );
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
            bg_video_last_seek_at: None,
            crt_video: create_default_video_player(),
            crt_video_open: false,
            glitch_video: create_default_video_player(),
            glitch_active: false,
            glitch_elapsed: 0.0,
            glitch_duration: 0.15,
            glitch_last_nonce: 0,
            glitch_selector: 0,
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

    fn window_aspect(&self) -> f32 {
        if self.ui.config.canvas_size.is_some() {
            let (lw, lh) = self.ui.logical_size();
            if lh > 0.0 {
                return lw / lh;
            }
        }
        PIXEL_UI_WINDOW_ASPECT
    }

    /// 在 GPU 渲染器就绪时应用像素画中画管线配置（虚拟画布尺寸、底色、最近邻采样与独立顶栏 CRT 对齐）。
    pub fn configure_renderer(&mut self, vm: &GameVm, renderer: &mut SakiRenderer) {
        let cfg = &vm.project_config;
        let (vw, vh) = cfg.virtual_canvas_size();
        renderer.set_virtual_canvas_size(vw, vh);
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
            Some(self.window_aspect())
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
        // 1. 更新平滑 FPS 与故障视频进度
        if dt > 0.0005 {
            let inst_fps = (1.0 / dt).clamp(1.0, 240.0);
            self.fps_smooth = self.fps_smooth * 0.9 + inst_fps * 0.1;
        }
        self.tick_glitch_video(dt, renderer);

        // 2. 推进主菜单背景视频帧（若处于打开态）
        if self.bg_video_open {
            if let Some(frame) = self.bg_video.poll_video_frame() {
                renderer.upload_bg_video_frame(&frame);
                self.bg_video_ready = true;
            }
            let _ = self.bg_video.poll_audio_chunks();
            if matches!(self.bg_video.status(), VideoStatus::Ended) {
                let loop_start = self.ui.config.pixel_ui.main_menu.loop_start_secs.max(0.0);
                self.bg_video.seek_secs(loop_start as f64);
            }
        }

        // 3. 推进 CRT 动态扫描线视频帧（若处于打开态）
        if self.crt_video_open {
            if let Some(frame) = self.crt_video.poll_video_frame() {
                renderer.upload_crt_video_frame(&frame);
            }
            let _ = self.crt_video.poll_audio_chunks();
        }

        // 4. 构造本帧宿主上下文并运行 `PixelUiRuntime::build_frame`
        // 使用完整窗口物理尺寸推算基准像素缩放，彻底避免与 content_top_inset_px 产生帧间反馈抖动
        let (logical_w, logical_h) = self.ui.logical_size();
        let win_scale = [
            (target_size.0.max(1) as f32 / logical_w).max(0.5),
            (target_size.1.max(1) as f32 / logical_h).max(0.5),
        ];
        let expected_top_inset = compute_top_bar_height_px_with_dpi(
            vm.ui.settings.fullscreen,
            win_scale,
            self.window_scale_factor,
        );
        renderer.set_content_top_inset_px(expected_top_inset);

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
            is_fullscreen: vm.ui.settings.fullscreen,
            is_maximized: self.is_maximized,
            window_resize_edge: self.window_resize_edge,
            fps: self.fps_smooth,
            dt,
            is_dev_mode: self.is_dev_mode,
            pixel_scale: win_scale,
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
                                self.bg_video_last_seek_at = None;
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
            self.bg_video_last_seek_at = None;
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
            renderer.clear_crt_video_frame();
        }

        if crt.enabled {
            let mut params = crt.to_renderer_params();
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
                PixelHostAction::ToggleFullscreen => {
                    let next = !vm.ui.settings.fullscreen;
                    vm.dispatch(UiCommand::SetFullscreen(next), None);
                    app_actions.push(AppAction::SetFullscreen(next));
                }
                PixelHostAction::ForceQuit => {
                    self.append_log("ForceQuit requested after quit loading transition");
                    vm.flush_persistent();
                    app_actions.push(AppAction::ForceQuit);
                }
                PixelHostAction::SetKeepAspect(keep) => {
                    app_actions.push(AppAction::SetKeepAspect(if *keep {
                        Some(self.window_aspect())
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
}
