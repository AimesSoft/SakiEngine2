//! 启动器工作台嵌入式实时游戏会话（60fps 离屏渲染到 `TextureKey::Named("editor_game_view")`）。
//!
//! 直接复用 `GameVm` + `NativeUiRuntime` / `PixelUiRuntime` + `liberika` 多路视频 + `ProjectFileWatcher` 全资产热重载，
//! 并将工作台中央视口的键鼠坐标 1:1 映射到当前工程的逻辑画布空间（默认 `1280×720`，`pixel_pip` 为 `1920×1080`）。

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use saki_app::{AppKey, AppModifiers, PointerButton};
use saki_assets::{LocalSaveStorage, ProjectMeta};
use saki_devtools::{AssetChange, DevToolsState, ProjectFileWatcher};
use saki_renderer::{CrtOverlayParams, SakiRenderer, TextureKey};
use saki_scene::{VIRTUAL_HEIGHT, VIRTUAL_WIDTH};
use saki_ui_compiler::{
    BakeOptions, bake_ui, find_chrome_binary, find_manifest_path_in_dir, has_missing_baked_skins,
    load_manifest_from_dir, ui_check,
};
use saki_ui_native::pixel_ui::{
    NATIVE_CURSOR_DP, PixelCrtRequest, PixelCursorKind, PixelGlitchRequest, PixelHostInput,
    PixelUiRuntime,
};
use saki_ui_native::{CustomUiData, NativeUiRuntime};
use saki_video::{VideoOpenOptions, VideoPlayer, VideoStatus, create_default_video_player};
use saki_vm::{
    ActiveScreen, GameVm, HiddenUiGestureAction, HiddenUiGestureState, UiCommand, UiEvent,
    UiSoundKind,
};

pub const VIEWPORT_TEX_NAME: &str = "editor_game_view";

const DOUBLE_CLICK_MAX_MS: u128 = 350;
const DOUBLE_CLICK_MAX_DIST: f32 = 8.0;

pub enum EmbeddedUi {
    Native(NativeUiRuntime),
    Pixel(Box<EmbeddedPixelUiHost>),
}

/// 文件监听器轮询结果，供工作台同步资源面板、缓存失效与日志提示。
#[derive(Debug, Default)]
pub struct FileWatcherPollResult {
    pub notices: Vec<String>,
    pub script_reloaded: bool,
    pub image_changed: bool,
    pub audio_changed: bool,
}

/// 工作台专用的轻量像素画中画 UI 宿主（复用 `PixelUiRuntime`，不耦合独立无边框窗口壳）。
pub struct EmbeddedPixelUiHost {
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
    pub active_cursor: PixelCursorKind,
    pub shift_held: bool,
    last_left_click: Option<(Instant, [f32; 2])>,
    synced_save_thumb_keys: HashSet<String>,
}

impl EmbeddedPixelUiHost {
    fn new(ui: PixelUiRuntime) -> Self {
        Self {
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
            active_cursor: PixelCursorKind::Default,
            shift_held: false,
            last_left_click: None,
            synced_save_thumb_keys: HashSet::new(),
        }
    }

    fn stop_all_videos(&mut self) {
        if self.bg_video_open {
            self.bg_video.stop();
            self.bg_video_open = false;
            self.bg_video_ready = false;
            self.bg_video_last_seek_at = None;
        }
        if self.crt_video_open {
            self.crt_video.stop();
            self.crt_video_open = false;
        }
        if self.glitch_active {
            self.glitch_video.stop();
            self.glitch_active = false;
            self.glitch_elapsed = 0.0;
        }
    }

    fn sync_save_thumbnail_textures(&mut self, vm: &GameVm, renderer: &mut SakiRenderer) {
        let mut pending: Vec<(TextureKey, Vec<u8>)> = Vec::new();
        for slot in &vm.ui.save_slots {
            if let Some(png) = &slot.thumbnail_png {
                if !png.is_empty() {
                    let key_str = format!("save_thumb://{}:{}", slot.slot_id, slot.timestamp);
                    if !self.synced_save_thumb_keys.contains(&key_str) {
                        pending.push((TextureKey::Asset(key_str.clone()), png.clone()));
                        self.synced_save_thumb_keys.insert(key_str);
                    }
                }
            }
        }
        if !pending.is_empty() {
            renderer.prefetch_png_bytes(pending);
        }
    }

    fn sync_bg_video(
        &mut self,
        vm: &GameVm,
        renderer: &mut SakiRenderer,
        want_bg: bool,
        want_seek: Option<f32>,
        want_restart: bool,
        want_paused: bool,
    ) {
        if want_bg {
            let mut just_opened = false;
            if !self.bg_video_open {
                if let Some(bg_rel) = self.ui.main_menu_bg_video().map(str::to_string) {
                    if let Some(path) = resolve_video_disk_path(vm, &bg_rel) {
                        let opts = VideoOpenOptions {
                            looping: true,
                            start_secs: 0.0,
                            playback_rate: 1.0,
                            muted: true,
                        };
                        if self.bg_video.open_with_options(&path, opts).is_ok() {
                            let loop_start =
                                self.ui.config.pixel_ui.main_menu.loop_start_secs.max(0.0);
                            self.bg_video.set_loop_start_secs(loop_start as f64);
                            self.bg_video_open = true;
                            self.bg_video_ready = false;
                            self.bg_video_last_seek_at = None;
                            just_opened = true;
                        }
                    }
                }
            }
            if self.bg_video_open {
                if want_paused {
                    if self.bg_video_ready {
                        self.bg_video.pause();
                    }
                } else {
                    if matches!(self.bg_video.status(), VideoStatus::Paused) {
                        self.bg_video.resume();
                    }
                    if want_restart && !just_opened {
                        self.bg_video.seek_secs(0.0);
                        self.bg_video_last_seek_at = Some(Instant::now());
                    } else if let Some(target) = want_seek {
                        let debounced = self
                            .bg_video_last_seek_at
                            .is_some_and(|t| t.elapsed().as_millis() < 180);
                        if !debounced {
                            self.bg_video.seek_secs(target as f64);
                            self.bg_video_last_seek_at = Some(Instant::now());
                        }
                    }
                }
                renderer.set_bg_video_visible(true);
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
        renderer.set_crt_top_inset(0.0);
        let want_dyn = crt.enabled && crt.dynamic_opacity > 0.001;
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
                            if self.crt_video.open_with_options(&path, opts).is_ok() {
                                self.crt_video_open = true;
                            }
                        }
                    }
                }
            } else if self.crt_video_open {
                self.crt_video.stop();
                self.crt_video_open = false;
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
            if self.glitch_video.open_with_options(&path, opts).is_ok() {
                self.glitch_active = true;
                self.glitch_elapsed = 0.0;
                self.glitch_duration = duration_secs;
                renderer.set_glitch_video_opacity(1.0);
                return;
            }
        }
        self.glitch_active = false;
        renderer.set_glitch_video_opacity(0.0);
        renderer.clear_glitch_video_frame();
    }

    fn tick_glitch_video(&mut self, dt: f32, renderer: &mut SakiRenderer) {
        if !self.glitch_active {
            return;
        }
        self.glitch_elapsed += dt;
        if let Some(frame) = self.glitch_video.poll_video_frame() {
            renderer.upload_glitch_video_frame(&frame);
            self.glitch_video.recycle_video_frame(frame);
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
}

impl Drop for EmbeddedPixelUiHost {
    fn drop(&mut self) {
        self.stop_all_videos();
    }
}

pub struct EmbeddedGameSession {
    #[allow(dead_code)]
    pub project: ProjectMeta,
    pub vm: GameVm,
    pub ui: EmbeddedUi,
    pub custom_ui: CustomUiData,
    pub video: Box<dyn VideoPlayer>,
    pub cinematic_video: Box<dyn VideoPlayer>,
    pub cinematic_active: bool,
    pub last_cinematic_nonce: u64,
    pub anime_video: Box<dyn VideoPlayer>,
    pub anime_video_active: bool,
    pub anime_video_keep: bool,
    pub anime_video_has_frame: bool,
    pub last_anime_video_nonce: u64,
    pub file_watcher: Option<ProjectFileWatcher>,
    pub paused: bool,
    /// 工作台暂停态下由「动画」调试页触发的一次性实时舞台动画演示标记。
    pub anim_preview_active: bool,
    pub pending_commands: Vec<UiCommand>,
    pub last_prefetched_pc: Option<(bool, usize)>,
    pub pointer_game: [f32; 2],
    pub hidden_ui_gesture: HiddenUiGestureState,
    pub last_splash_click: Option<Instant>,
    pub ctrl_held: bool,
    pub super_held: bool,
    hold_skip_sent: bool,
    /// 启动时已快速复用磁盘上的旧版/待升级 `ui_baked`，进入工作台后应立即在后台非阻塞原子重烘并自动热重载。
    pub needs_background_ui_rebake: bool,
}

fn is_workbench_saki1_migration_enabled() -> bool {
    let disabled = std::env::var("SAKI_DISABLE_SAKI1_MIGRATION")
        .ok()
        .is_some_and(|v| {
            let trimmed = v.trim();
            trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
        });
    if disabled {
        return false;
    }
    // Studio 创作工作台面向开发者编辑工程，不应在打开编辑器时默认扫描用户的 `~/Documents`
    // 与 `~/Library/Containers` 执行一代玩家存档自动迁移（既会误触发 macOS 文稿权限弹窗，
    // 也会将个人游玩存档写入开发工程的 `saves/` 目录）。
    // 玩家侧独立运行时 `saki_runtime` 仍保持默认自动迁移；工作台仅在显式开启时执行。
    std::env::var("SAKI_ENABLE_WORKBENCH_SAKI1_MIGRATION")
        .ok()
        .is_some_and(|v| {
            let trimmed = v.trim();
            trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
        })
}

fn maybe_auto_migrate_saki1_saves(vm: &mut GameVm) {
    if !is_workbench_saki1_migration_enabled() {
        return;
    }
    let report = vm.auto_migrate_saki1_saves();
    if !report.has_any_changes() && report.warnings.is_empty() {
        return;
    }
    let dirs = if report.discovered_dirs.is_empty() {
        "无".to_string()
    } else {
        report
            .discovered_dirs
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!(
        "[saki_launcher] SakiEngine 一代存档自动迁移完成 | 目录: [{}] | 手动档: {} | 快存: {} | 流程图自动档: {} | 已读节点: {} | 流程图节点: {} | 变量: {} | 设置: {} | 跳过已有槽位: {}",
        dirs,
        report.migrated_manual_slots,
        if report.migrated_quicksave { "是" } else { "否" },
        report.migrated_story_autosaves,
        report.migrated_read_nodes,
        report.migrated_flowchart_nodes,
        report.migrated_vars,
        if report.migrated_settings { "是" } else { "否" },
        report.skipped_existing_slots,
    );
    for warn in &report.warnings {
        eprintln!("[saki_launcher] 一代存档迁移警告: {warn}");
    }
}

fn app_key_to_pixel_ui_str(key: &AppKey) -> Option<&str> {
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
    if let Some(resolved) =
        saki_assets::resolve_audio_path_in_store(vm.assets.as_ref(), key, &["sound"])
    {
        let _ = vm
            .audio
            .play_ui_sound_from_store(vm.assets.as_ref(), &resolved, 1.0);
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn resolve_video_disk_path(vm: &GameVm, rel: &str) -> Option<String> {
    let resolved = saki_assets::resolve_video_path_in_store(vm.assets.as_ref(), rel)?;
    if let Some(p) = vm.assets.resolve_disk_path(&resolved) {
        if p.is_file() {
            return Some(p.to_string_lossy().into_owned());
        }
    }
    if let Ok(bytes) = vm.assets.read_bytes(&resolved) {
        let cache_dir = std::env::temp_dir().join("saki_pixel_ui_video_cache");
        let _ = fs::create_dir_all(&cache_dir);
        let hash = fnv1a_64(&bytes);
        let ext = std::path::Path::new(&resolved)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty())
            .unwrap_or("bin");
        let stem = std::path::Path::new(&resolved)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video")
            .replace(['/', '\\', ':', ' '], "_");
        let out_path = cache_dir.join(format!("{stem}_{hash:016x}.{ext}"));
        let need_write = fs::metadata(&out_path)
            .map(|m| m.len() != bytes.len() as u64)
            .unwrap_or(true);
        if !need_write || fs::write(&out_path, &bytes).is_ok() {
            return Some(out_path.to_string_lossy().into_owned());
        }
    }
    None
}

fn startup_timing_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("SAKI_STARTUP_TIMING")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
    })
}

fn log_timing(label: &str, start: std::time::Instant) {
    if startup_timing_enabled() {
        eprintln!(
            "[saki_timing] {label}: {:.1} ms",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }
}

impl EmbeddedGameSession {
    pub fn load(project: &ProjectMeta, saves_dir_override: Option<PathBuf>) -> Result<Self> {
        let t_total = std::time::Instant::now();
        let saves_dir = saves_dir_override.unwrap_or_else(|| project.game_dir.join("saves"));
        let save_storage = Box::new(LocalSaveStorage::new(saves_dir)?);
        let t_vm = std::time::Instant::now();
        let mut vm = GameVm::load_project(project.path.clone(), save_storage)?;
        log_timing("embedded.vm_load_project", t_vm);
        let t_saki1 = std::time::Instant::now();
        maybe_auto_migrate_saki1_saves(&mut vm);
        log_timing("embedded.saki1_migrate", t_saki1);

        let mut asset_roots = vec![
            project.ui_src_dir.clone(),
            project.game_dir.clone(),
            project.path.clone(),
        ];
        asset_roots.extend(project.extra_asset_roots.clone());

        let t_ui = std::time::Instant::now();
        let mut needs_background_ui_rebake = false;
        let ui = if vm.project_config.uses_pixel_ui() {
            // 像素画中画原生界面预设（`ui_profile == "pixel_pip"`）：完全绕过声明式 HTML UI 烘焙与加载
            let mut pixel_ui = PixelUiRuntime::new(
                asset_roots,
                Some(vm.assets.clone()),
                project.path.clone(),
                Arc::new(vm.project_config.clone()),
            );
            // 工作台启动直接进入实时舞台预览，不被开场 2 秒加载页遮挡
            pixel_ui.dismiss_loading_for_test();
            vm.set_external_loading_blocking(false);
            EmbeddedUi::Pixel(Box::new(EmbeddedPixelUiHost::new(pixel_ui)))
        } else {
            // 标准声明式 UI：
            // 1. 若尚未存在任何烘焙清单（全新工程），才在加载阶段执行一次首次烘焙；
            // 2. 若已存在可用清单（即便清单版本落后、源码变更或旧版中断导致 skins/ 残缺），
            //    绝不在工作台启动关键路径里同步阻塞等待长达数十秒的 Chrome 2x 重烘（避免整个编辑器长时间卡在空状态），
            //    而是立即复用现有清单秒开工作台，并交由后台非阻塞原子重烘任务完成后通过 `check_hot_reload` 自动热重载。
            let t_check = std::time::Instant::now();
            if find_manifest_path_in_dir(&project.ui_baked_dir).is_none()
                && project.ui_src_dir.is_dir()
            {
                let mut extra_roots = vec![project.game_dir.clone(), project.path.clone()];
                extra_roots.extend(project.extra_asset_roots.clone());
                let _ = bake_ui(&BakeOptions {
                    ui_src_dir: project.ui_src_dir.clone(),
                    out_baked_dir: project.ui_baked_dir.clone(),
                    out_rs_path: None,
                    extra_asset_roots: extra_roots,
                    use_chrome: find_chrome_binary().is_some(),
                });
            } else if project.ui_src_dir.is_dir() {
                let chrome_available = find_chrome_binary().is_some();
                if let (Ok(rep), Ok((m, _))) = (
                    ui_check(&project.ui_src_dir),
                    load_manifest_from_dir(&project.ui_baked_dir),
                ) {
                    if rep.ok
                        && (m.needs_rebake(&rep.source_hash, chrome_available)
                            || (chrome_available
                                && has_missing_baked_skins(&m, &project.ui_baked_dir)))
                    {
                        needs_background_ui_rebake = true;
                    }
                }
            }
            log_timing("embedded.ui_check_or_bake", t_check);

            let t_native = std::time::Instant::now();
            let mut native = if find_manifest_path_in_dir(&project.ui_baked_dir).is_some() {
                NativeUiRuntime::load(project.ui_baked_dir.clone(), asset_roots)?
            } else {
                NativeUiRuntime::load_from_store(vm.assets.as_ref(), "ui_baked")?
            };
            native.attach_asset_store(vm.assets.clone());
            log_timing("embedded.native_ui_load", t_native);
            EmbeddedUi::Native(native)
        };
        log_timing("embedded.ui_total", t_ui);

        let t_watch = std::time::Instant::now();
        let file_watcher = ProjectFileWatcher::start(
            &project.path,
            &project.game_dir,
            &project.ui_src_dir,
            &project.extra_asset_roots,
        )
        .ok();
        log_timing("embedded.file_watcher", t_watch);
        log_timing("embedded.session_load_total", t_total);

        let (init_w, init_h) = match &ui {
            EmbeddedUi::Native(_) => (VIRTUAL_WIDTH, VIRTUAL_HEIGHT),
            EmbeddedUi::Pixel(p) => p.ui.logical_size(),
        };

        Ok(Self {
            project: project.clone(),
            vm,
            ui,
            custom_ui: CustomUiData::default(),
            video: create_default_video_player(),
            cinematic_video: create_default_video_player(),
            cinematic_active: false,
            last_cinematic_nonce: 0,
            anime_video: create_default_video_player(),
            anime_video_active: false,
            anime_video_keep: false,
            anime_video_has_frame: false,
            last_anime_video_nonce: 0,
            file_watcher,
            paused: false,
            anim_preview_active: false,
            pending_commands: Vec::new(),
            last_prefetched_pc: None,
            pointer_game: [init_w * 0.5, init_h * 0.5],
            hidden_ui_gesture: HiddenUiGestureState::new(),
            last_splash_click: None,
            ctrl_held: false,
            super_held: false,
            hold_skip_sent: false,
            needs_background_ui_rebake,
        })
    }

    pub fn uses_pixel_ui(&self) -> bool {
        matches!(self.ui, EmbeddedUi::Pixel(_))
    }

    pub fn logical_size(&self) -> (f32, f32) {
        match &self.ui {
            EmbeddedUi::Native(_) => (VIRTUAL_WIDTH, VIRTUAL_HEIGHT),
            EmbeddedUi::Pixel(p) => p.ui.logical_size(),
        }
    }

    pub fn has_hovered_target(&self) -> bool {
        match &self.ui {
            EmbeddedUi::Native(ui) => ui.has_hovered_target(),
            EmbeddedUi::Pixel(p) => p.active_cursor != PixelCursorKind::Default,
        }
    }

    pub fn clear_transient_dialogue_transitions(&mut self) {
        match &mut self.ui {
            EmbeddedUi::Native(ui) => ui.clear_transient_dialogue_transitions(&self.vm.ui),
            EmbeddedUi::Pixel(p) => {
                if self.vm.ui.in_game {
                    p.ui.dismiss_loading_for_test();
                    self.vm.set_external_loading_blocking(false);
                }
            }
        }
    }

    #[cfg(test)]
    pub fn native_ui_mut(&mut self) -> Option<&mut NativeUiRuntime> {
        match &mut self.ui {
            EmbeddedUi::Native(ui) => Some(ui),
            EmbeddedUi::Pixel(_) => None,
        }
    }

    #[cfg(test)]
    pub fn build_native_frame_for_test(
        &mut self,
        dt: f32,
        viewport: (u32, u32),
        renderer: &mut SakiRenderer,
    ) -> Option<saki_ui_native::UiFrameOutput> {
        match &mut self.ui {
            EmbeddedUi::Native(ui) => {
                Some(ui.build_frame(dt, viewport, &self.vm.ui, &self.custom_ui, renderer))
            }
            EmbeddedUi::Pixel(_) => None,
        }
    }

    #[cfg(test)]
    pub fn warm_native_screen_textures_for_test(&mut self, renderer: &mut SakiRenderer) {
        if let EmbeddedUi::Native(ui) = &mut self.ui {
            ui.warm_screen_textures(self.vm.ui.screen.as_str(), Some(&self.vm.ui), renderer);
        }
    }

    pub fn poll_file_watcher(
        &mut self,
        renderer: &mut SakiRenderer,
        dev_state: &mut DevToolsState,
    ) -> FileWatcherPollResult {
        let mut result = FileWatcherPollResult::default();
        let changes = self
            .file_watcher
            .as_mut()
            .map(|w| w.poll_changes())
            .unwrap_or_default();
        for ch in changes {
            match ch {
                AssetChange::ScriptChanged(_) => {
                    match self.vm.reload_scripts_preserving_position() {
                        Ok(rep) => {
                            dev_state.sync_from_vm(&self.vm);
                            result.script_reloaded = true;
                            let msg = format!(
                                "热重载剧本成功（{} 个文件，{}）",
                                rep.reloaded_files, rep.matched_by
                            );
                            dev_state.push_log(msg.clone());
                            result.notices.push(msg);
                        }
                        Err(e) => {
                            let msg = format!("剧本语法错误: {e}");
                            dev_state.push_log(msg.clone());
                            result.notices.push(msg);
                        }
                    }
                }
                AssetChange::ImageChanged(rel) => {
                    match self.vm.refresh_sks_asset_index() {
                        Ok(()) => {
                            renderer.invalidate_asset_texture(&rel);
                            dev_state.sync_from_vm(&self.vm);
                            result.image_changed = true;
                            let msg = format!("图片已热重载: {rel}");
                            dev_state.push_log(msg.clone());
                            result.notices.push(msg);
                        }
                        Err(e) => {
                            let full_err = format!("{e:#}");
                            eprintln!("[saki_launcher] 图片热重载校验失败 ({rel}): {full_err}");
                            dev_state.push_log(format!("图片热重载校验失败 ({rel}): {full_err}"));
                            let brief = summarize_error_for_toast(&full_err, 140);
                            result.notices.push(format!("图片资源冲突（{rel}）：{brief}"));
                        }
                    }
                }
                AssetChange::AudioChanged(rel) => {
                    self.vm.audio.invalidate_cache(&rel);
                    let _ = self.vm.refresh_sks_asset_index();
                    dev_state.sync_from_vm(&self.vm);
                    result.audio_changed = true;
                    let msg = format!("音频缓存已热重载: {rel}");
                    dev_state.push_log(msg.clone());
                    result.notices.push(msg);
                }
                AssetChange::UiSrcChanged(_) => {
                    if !self.uses_pixel_ui() {
                        result
                            .notices
                            .push("检测到 ui_src/ 变更（可在「依赖与发布」点击重新烘焙）".into());
                    }
                }
            }
        }
        result
    }

    pub fn pump_vm_events(&mut self) {
        let events = self.vm.take_events();
        for ev in events {
            match ev {
                UiEvent::PlayVideo { path, looping } => {
                    self.vm.audio.clear_video_pcm();
                    let opts = VideoOpenOptions {
                        looping,
                        start_secs: 0.0,
                        playback_rate: 1.0,
                        muted: false,
                    };
                    if self.video.open_with_options(&path, opts).is_err() {
                        self.vm.on_video_ended();
                    }
                }
                UiEvent::PauseVideo => self.video.pause(),
                UiEvent::ResumeVideo => self.video.resume(),
                UiEvent::SeekVideo(secs) => {
                    self.video.seek(secs);
                    self.vm.audio.clear_video_pcm();
                }
                UiEvent::SetVideoLooping(l) => self.video.set_looping(l),
                UiEvent::StopVideo => {
                    self.video.stop();
                    self.vm.audio.clear_video_pcm();
                }
                UiEvent::PlayCinematicVideo {
                    path,
                    looping,
                    start_secs,
                    playback_rate,
                    nonce,
                } => {
                    if self.cinematic_active && self.last_cinematic_nonce == nonce {
                        continue;
                    }
                    let opts = VideoOpenOptions {
                        looping,
                        start_secs,
                        playback_rate,
                        muted: true,
                    };
                    if self.cinematic_video.open_with_options(&path, opts).is_ok() {
                        self.cinematic_active = true;
                        self.last_cinematic_nonce = nonce;
                    } else {
                        self.cinematic_active = false;
                    }
                }
                UiEvent::StopCinematicVideo => {
                    self.cinematic_video.stop();
                    self.cinematic_active = false;
                }
                UiEvent::PlayAnimeVideo {
                    path,
                    looping,
                    keep,
                    nonce,
                } => {
                    if self.anime_video_active && self.last_anime_video_nonce == nonce {
                        continue;
                    }
                    self.anime_video_keep = keep;
                    self.anime_video_has_frame = false;
                    let opts = VideoOpenOptions {
                        looping,
                        start_secs: 0.0,
                        playback_rate: 1.0,
                        muted: true,
                    };
                    if self.anime_video.open_with_options(&path, opts).is_ok() {
                        self.anime_video_active = true;
                        self.last_anime_video_nonce = nonce;
                    } else {
                        self.anime_video_active = false;
                    }
                }
                UiEvent::StopAnimeVideo => {
                    self.anime_video.stop();
                    self.anime_video_active = false;
                    self.anime_video_keep = false;
                    self.anime_video_has_frame = false;
                }
                UiEvent::QuitRequested
                | UiEvent::ToggleFullscreen(_)
                | UiEvent::SetAspectRatio(_)
                | UiEvent::RequestBackendSwitch(_) => {}
            }
        }
    }

    /// 推进一帧嵌入式游戏并通过独立字形图集槽位 `1` 离屏渲染到 `TextureKey::Named("editor_game_view")`。
    pub fn tick_and_render_into_viewport(&mut self, dt: f32, renderer: &mut SakiRenderer) {
        self.hidden_ui_gesture.tick(if self.paused { 0.0 } else { dt });
        if !self.vm.ui.dialogue.hidden || self.vm.ui.screen != ActiveScreen::Dialogue {
            self.hidden_ui_gesture.reset();
        }
        if let EmbeddedUi::Native(ui) = &mut self.ui {
            ui.check_hot_reload(renderer);
        }
        if let EmbeddedUi::Pixel(p) = &mut self.ui {
            self.pending_commands.extend(p.ui.take_pending_vm_commands());
        }

        let queued = std::mem::take(&mut self.pending_commands);
        let had_queued = !queued.is_empty();
        for cmd in queued {
            self.vm.dispatch(cmd, None);
        }
        self.pump_vm_events();
        if self.paused && had_queued {
            self.vm.scene.settle_for_snapshot();
            self.clear_transient_dialogue_transitions();
        }

        let eff_dt = if self.paused { 0.0 } else { dt };

        if self.vm.scene.cinematic_video.is_none() {
            if self.cinematic_active {
                self.cinematic_video.stop();
                self.cinematic_active = false;
            }
            renderer.clear_cinematic_video_frame();
        }

        let wants_anime_video = self
            .vm
            .scene
            .anime_overlay
            .as_ref()
            .is_some_and(|a| a.is_video && !a.finished);
        if !wants_anime_video {
            if self.anime_video_active {
                self.anime_video.stop();
                self.anime_video_active = false;
                self.anime_video_keep = false;
                self.anime_video_has_frame = false;
            }
            renderer.clear_anime_video_frame();
        } else if self.paused && self.anime_video_active && !self.anime_video_has_frame {
            // 工作台暂停态跳转至含 `anime` 视频的脚本行时，至少拉取首帧供舞台预览显示
            if let Some(frame) = self.anime_video.poll_video_frame() {
                renderer.upload_anime_video_frame(&frame);
                self.anime_video.recycle_video_frame(frame);
                self.anime_video_has_frame = true;
            }
            let _ = self.anime_video.poll_audio_chunks();
        }

        if !self.paused {
            let gallery_film_open = self.vm.ui.screen == ActiveScreen::Gallery
                && self.vm.ui.gallery.viewer_kind.as_deref() == Some("film");
            if self.vm.ui.video_playing || gallery_film_open {
                if let Some(frame) = self.video.poll_video_frame() {
                    renderer.upload_video_frame(&frame);
                    self.video.recycle_video_frame(frame);
                }
                for chunk in self.video.poll_audio_chunks() {
                    self.vm
                        .audio
                        .push_video_pcm(&chunk.samples, chunk.sample_rate, chunk.channels);
                }
                if gallery_film_open {
                    let status = self.video.status();
                    self.vm.update_gallery_film_progress(
                        self.video.position_secs() as f32,
                        self.video.duration_secs() as f32,
                        matches!(status, VideoStatus::Playing),
                    );
                }
                if matches!(self.video.status(), VideoStatus::Ended | VideoStatus::Error) {
                    if !gallery_film_open {
                        renderer.clear_video_frame();
                    }
                    self.vm.on_video_ended();
                }
            }

            if self.cinematic_active && self.vm.scene.cinematic_video.is_some() {
                if let Some(frame) = self.cinematic_video.poll_video_frame() {
                    renderer.upload_cinematic_video_frame(&frame);
                    self.cinematic_video.recycle_video_frame(frame);
                }
                let _ = self.cinematic_video.poll_audio_chunks();
            }

            if self.anime_video_active && wants_anime_video {
                if let Some(frame) = self.anime_video.poll_video_frame() {
                    renderer.upload_anime_video_frame(&frame);
                    self.anime_video.recycle_video_frame(frame);
                    self.anime_video_has_frame = true;
                }
                let _ = self.anime_video.poll_audio_chunks();
                if matches!(
                    self.anime_video.status(),
                    VideoStatus::Ended | VideoStatus::Error
                ) && !self.anime_video_keep
                {
                    self.anime_video.stop();
                    self.anime_video_active = false;
                    self.anime_video_has_frame = false;
                    renderer.clear_anime_video_frame();
                }
            }

            self.vm.tick(eff_dt);
            self.pump_vm_events();
            self.sync_hold_skip();
        } else if self.anim_preview_active {
            // 暂停态下允许「动画」面板触发的立绘 ATL 动画实时播完，但不推进剧情与自动播放
            self.anim_preview_active = self.vm.tick_scene_animations_only(dt);
        }

        if self.vm.ui.in_game {
            let prefetch_key = (self.vm.ui.in_game, self.vm.current_pc());
            if self.last_prefetched_pc != Some(prefetch_key) {
                self.last_prefetched_pc = Some(prefetch_key);
                let upcoming = self.vm.upcoming_scene_asset_paths(16);
                let store: Arc<dyn saki_assets::AssetStore> = self.vm.assets.clone();
                renderer.prefetch_asset_textures(store, upcoming);
            }
        }

        match &mut self.ui {
            EmbeddedUi::Native(ui) => {
                // 切换到独立字形图集槽位 1，彻底隔离游戏字体与启动器/工作台字体
                renderer.clear_stage_layout_cache();
                renderer.set_active_glyph_atlas(1);
                let frame = ui.build_frame(
                    eff_dt.max(0.001),
                    (1280, 720),
                    &self.vm.ui,
                    &self.custom_ui,
                    renderer,
                );
                renderer.render_game_into_named_texture(
                    VIEWPORT_TEX_NAME,
                    (1280, 720),
                    Some(&self.vm.scene),
                    Some(self.vm.assets.as_ref()),
                    self.vm.ui.video_playing,
                    &frame.draw_commands,
                );
                renderer.set_active_glyph_atlas(0);
            }
            EmbeddedUi::Pixel(p) => {
                // 保存启动器主窗口全部共享渲染状态，确保 pixel_pip 离屏渲染对工作台外壳零污染
                let prev_virtual = renderer.virtual_canvas_size();
                let prev_nearest = renderer.nearest_sampling();
                let prev_clear = renderer.clear_color();
                let prev_stage_vp = renderer.stage_viewport();
                let prev_stage_backdrop = renderer.stage_backdrop_texture().cloned();
                let prev_stage_border = renderer.stage_border();
                let prev_crt = renderer.crt_overlay().clone();
                let prev_top_inset = renderer.content_top_inset_px();

                let pixel_dt = eff_dt.max(0.001);
                if !self.paused || p.glitch_active {
                    p.tick_glitch_video(dt.max(0.001), renderer);
                }
                if !self.paused {
                    if p.bg_video_open {
                        if let Some(frame) = p.bg_video.poll_video_frame() {
                            renderer.upload_bg_video_frame(&frame);
                            p.bg_video.recycle_video_frame(frame);
                            p.bg_video_ready = true;
                        }
                        let _ = p.bg_video.poll_audio_chunks();
                    }
                    if p.crt_video_open {
                        if let Some(frame) = p.crt_video.poll_video_frame() {
                            renderer.upload_crt_video_frame(&frame);
                            p.crt_video.recycle_video_frame(frame);
                        }
                        let _ = p.crt_video.poll_audio_chunks();
                    }
                }

                let (lw, lh) = p.ui.base_logical_size();
                let offscreen_size = (lw.round().max(1.0) as u32, lh.round().max(1.0) as u32);

                renderer.set_active_glyph_atlas(1);
                p.ui.set_runtime_logical_size(lw, lh);
                renderer.set_virtual_canvas_size(lw, lh);
                self.vm.scene.set_virtual_canvas_size(lw, lh);
                renderer.set_nearest_sampling(self.vm.project_config.nearest_sampling);
                renderer.set_clear_color(self.vm.project_config.effective_clear_color());
                renderer.set_content_top_inset_px(0.0);
                renderer.clear_top_bar_commands();
                p.ui.set_cursor_dp_metrics(lw, lh, NATIVE_CURSOR_DP);

                let glitch_progress = if p.glitch_active {
                    (p.glitch_elapsed / p.glitch_duration.max(0.05)).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let bg_pos_secs = if p.bg_video_open {
                    p.bg_video.position_secs() as f32
                } else {
                    0.0
                };
                let host_input = PixelHostInput {
                    bg_video_pos_secs: bg_pos_secs,
                    bg_video_ready: p.bg_video_ready,
                    glitch_active: p.glitch_active,
                    glitch_progress,
                    // 工作台嵌入式视口固定隐藏独立无边框顶栏与窗口缩放热区
                    is_fullscreen: true,
                    is_maximized: false,
                    window_resize_edge: None,
                    fps: if dt > 0.0001 {
                        (1.0 / dt).clamp(1.0, 240.0)
                    } else {
                        60.0
                    },
                    dt: pixel_dt,
                    frame_interval_secs: dt.max(0.0),
                    is_dev_mode: true,
                    pixel_scale: [1.0, 1.0],
                    window_scale_factor: 1.0,
                };

                let mut out = p.ui.build_frame(&self.vm.ui, &host_input);
                p.active_cursor = out.active_cursor;

                for key in &out.evict_textures {
                    renderer.evict_texture(key);
                }
                for up in p.ui.take_text_uploads() {
                    renderer.update_glyph_atlas_region(up.x, up.y, up.w, up.h, &up.rgba);
                }
                p.sync_save_thumbnail_textures(&self.vm, renderer);
                renderer.pump_prefetched_textures_budget(5.0);

                renderer.set_stage_backdrop_texture(
                    out.stage_backdrop_asset
                        .as_deref()
                        .map(|path| TextureKey::Asset(path.to_string())),
                );
                if let Some((_, border_w)) = out.stage_border {
                    if out.stage_border_color[3] > 0.001 {
                        renderer.set_stage_border(Some(out.stage_border_color), border_w);
                    } else {
                        renderer.set_stage_border(None, 0.0);
                    }
                } else {
                    renderer.set_stage_border(None, 0.0);
                }
                renderer.set_stage_chrome_commands(std::mem::take(&mut out.stage_chrome_commands));
                let stage_vp = if out.stage_viewport_active {
                    out.stage_viewport_rect
                        .or(self.vm.project_config.stage_viewport)
                } else {
                    None
                };
                renderer.set_stage_viewport(stage_vp);

                self.vm
                    .set_external_loading_blocking(out.want_main_menu_bgm_blocked);
                p.sync_bg_video(
                    &self.vm,
                    renderer,
                    out.want_bg_video,
                    out.want_bg_video_seek,
                    out.want_bg_video_restart,
                    out.want_bg_video_paused,
                );
                if let Some(req) = &out.want_glitch_trigger {
                    p.trigger_glitch_video(&self.vm, renderer, req);
                }
                renderer.set_glitch_video_opacity(if p.glitch_active { 1.0 } else { 0.0 });
                p.sync_crt_overlay(&self.vm, renderer, &out.crt_params);

                renderer.render_game_into_named_texture(
                    VIEWPORT_TEX_NAME,
                    offscreen_size,
                    Some(&self.vm.scene),
                    Some(self.vm.assets.as_ref()),
                    self.vm.ui.video_playing,
                    &out.commands,
                );

                // 严格恢复主窗口渲染器状态，防止工作台 UI 缩放错乱或被 CRT/视频覆层污染
                renderer.set_active_glyph_atlas(0);
                renderer.set_virtual_canvas_size(prev_virtual[0], prev_virtual[1]);
                renderer.set_nearest_sampling(prev_nearest);
                renderer.set_clear_color(prev_clear);
                renderer.set_stage_viewport(prev_stage_vp);
                renderer.set_stage_backdrop_texture(prev_stage_backdrop);
                renderer.set_stage_border(prev_stage_border.0, prev_stage_border.1);
                renderer.clear_stage_chrome_commands();
                renderer.set_crt_overlay(prev_crt);
                renderer.set_crt_top_inset(0.0);
                renderer.set_bg_video_visible(false);
                renderer.set_glitch_video_opacity(0.0);
                renderer.set_content_top_inset_px(prev_top_inset);
                renderer.clear_top_bar_commands();

                for sfx in &out.sounds {
                    play_pixel_ui_sound(&self.vm, sfx);
                }
                self.pending_commands.extend(out.vm_commands);
            }
        }
    }

    fn flush_ui_sounds(&mut self) {
        if let EmbeddedUi::Native(ui) = &mut self.ui {
            for sfx in ui.take_ui_sounds() {
                self.vm.play_ui_sound(sfx);
            }
        }
    }

    pub fn on_viewport_pointer_move(&mut self, gx: f32, gy: f32) {
        self.pointer_game = [gx, gy];
        if self.vm.ui.is_splash_blocking() {
            return;
        }
        let (lw, lh) = self.logical_size();
        let nx = (gx / lw.max(1.0)) * 2.0 - 1.0;
        let ny = (gy / lh.max(1.0)) * 2.0 - 1.0;
        self.vm.scene.set_mouse_position(nx, ny);
        match &mut self.ui {
            EmbeddedUi::Native(ui) => {
                if self.vm.ui.screen == ActiveScreen::Dialogue
                    && self.vm.ui.dialogue.hidden
                    && self.hidden_ui_gesture.is_pointer_down()
                {
                    if let HiddenUiGestureAction::Pan { dx, dy } =
                        self.hidden_ui_gesture.on_pointer_move([gx, gy])
                    {
                        self.vm.handle_hidden_ui_drag(dx, dy);
                    }
                    return;
                }
                ui.on_pointer_move(gx, gy, &mut self.pending_commands);
                self.flush_ui_sounds();
            }
            EmbeddedUi::Pixel(p) => {
                p.ui.set_cursor_in_window(true);
                p.ui.handle_pointer_move([gx, gy], &self.vm.ui);
                self.pending_commands.extend(p.ui.take_pending_vm_commands());
            }
        }
    }

    pub fn on_viewport_pointer_leave(&mut self) {
        if let EmbeddedUi::Pixel(p) = &mut self.ui {
            p.ui.set_cursor_in_window(false);
            p.ui.clear_cursor_trail();
            p.active_cursor = PixelCursorKind::Default;
        }
    }

    pub fn sync_hold_skip(&mut self) {
        let in_dialogue_ctx = self.vm.ui.screen == ActiveScreen::Dialogue
            && self.vm.ui.confirm.is_none()
            && !self.vm.ui.video_playing
            && !self.vm.ui.dialogue.hidden;
        let want_skip = (self.ctrl_held || self.super_held) && in_dialogue_ctx;
        if want_skip != self.hold_skip_sent {
            self.hold_skip_sent = want_skip;
            self.pending_commands.push(UiCommand::SetHoldSkip(want_skip));
        }
    }

    pub fn on_viewport_modifiers_changed(&mut self, modifiers: AppModifiers) {
        let ctrl_newly_pressed = modifiers.ctrl && !self.ctrl_held;
        self.ctrl_held = modifiers.ctrl;
        self.super_held = modifiers.super_key;
        if let EmbeddedUi::Pixel(p) = &mut self.ui {
            p.shift_held = modifiers.shift;
        }
        self.sync_hold_skip();
        if ctrl_newly_pressed
            && !self.vm.ui.is_splash_blocking()
            && self.vm.ui.confirm.is_none()
            && self.vm.ui.screen == ActiveScreen::Settings
            && self.vm.ui.settings.settings_tab == "controls"
        {
            let triggered = match &mut self.ui {
                EmbeddedUi::Native(ui) => ui.on_key_press("ControlLeft", &self.vm.ui),
                EmbeddedUi::Pixel(_) => false,
            };
            if triggered {
                self.flush_ui_sounds();
            }
        }
    }

    pub fn on_viewport_focus_lost(&mut self) {
        self.ctrl_held = false;
        self.super_held = false;
        self.hold_skip_sent = false;
        self.hidden_ui_gesture.reset();
        match &mut self.ui {
            EmbeddedUi::Native(ui) => {
                ui.cancel_drag();
            }
            EmbeddedUi::Pixel(p) => {
                p.shift_held = false;
                p.ui.cancel_all_drags();
            }
        }
        self.pending_commands.push(UiCommand::SetHoldSkip(false));
    }

    pub fn on_viewport_pointer_down(&mut self, gx: f32, gy: f32, button: PointerButton) {
        self.pointer_game = [gx, gy];
        if self.vm.ui.is_splash_blocking() {
            if button == PointerButton::Left {
                let now = Instant::now();
                let doubled = self
                    .last_splash_click
                    .is_some_and(|prev| now.duration_since(prev).as_millis() < 400);
                self.last_splash_click = Some(now);
                if doubled {
                    self.pending_commands.push(UiCommand::SkipSplash);
                }
            }
            return;
        }
        match &mut self.ui {
            EmbeddedUi::Native(ui) => match button {
                PointerButton::Left => {
                    if self.vm.ui.screen == ActiveScreen::Dialogue
                        && self.vm.ui.dialogue.hidden
                        && self.vm.ui.confirm.is_none()
                        && !self.vm.ui.video_playing
                    {
                        self.vm.cancel_hidden_ui_fling();
                        self.hidden_ui_gesture.on_pointer_down([gx, gy]);
                        return;
                    }
                    let consumed = ui.on_pointer_down(gx, gy, &mut self.pending_commands);
                    self.flush_ui_sounds();
                    if !consumed && self.vm.ui.screen == ActiveScreen::Dialogue {
                        self.pending_commands.push(UiCommand::Advance);
                    } else if !consumed && self.vm.ui.video_playing {
                        self.pending_commands.push(UiCommand::SkipVideo);
                    }
                }
                PointerButton::Right => {
                    if ui.close_open_dropdown() {
                        return;
                    }
                    if self.vm.ui.confirm.is_some() {
                        self.vm.play_ui_sound(UiSoundKind::Cancel);
                        self.pending_commands.push(UiCommand::ConfirmCancel);
                    } else if self.vm.ui.screen == ActiveScreen::Dialogue {
                        self.hidden_ui_gesture.reset();
                        if self.vm.ui.dialogue.hidden {
                            self.pending_commands.push(UiCommand::ExitHiddenUi);
                        } else {
                            self.pending_commands.push(UiCommand::ToggleHideUi);
                        }
                    } else if self.vm.ui.screen != ActiveScreen::MainMenu {
                        self.vm.play_ui_sound(UiSoundKind::Cancel);
                        self.pending_commands.push(UiCommand::CloseOverlay);
                    }
                }
                PointerButton::Middle => {}
            },
            EmbeddedUi::Pixel(p) => {
                p.ui.set_cursor_in_window(true);
                match button {
                    PointerButton::Left => {
                        let now = Instant::now();
                        let pos = [gx, gy];
                        let is_double = p.last_left_click.is_some_and(|(prev_t, prev_pos)| {
                            now.duration_since(prev_t).as_millis() <= DOUBLE_CLICK_MAX_MS
                                && (pos[0] - prev_pos[0]).hypot(pos[1] - prev_pos[1])
                                    <= DOUBLE_CLICK_MAX_DIST
                        });
                        if is_double {
                            p.last_left_click = None;
                            p.ui.handle_double_click(pos, &self.vm.ui);
                        } else {
                            p.last_left_click = Some((now, pos));
                            p.ui.handle_pointer_down(pos, false, &self.vm.ui);
                        }
                        self.pending_commands.extend(p.ui.take_pending_vm_commands());
                    }
                    PointerButton::Right => {
                        p.last_left_click = None;
                        p.ui.handle_pointer_down([gx, gy], true, &self.vm.ui);
                        self.pending_commands.extend(p.ui.take_pending_vm_commands());
                    }
                    PointerButton::Middle => {}
                }
            }
        }
    }

    pub fn on_viewport_pointer_up(&mut self, gx: f32, gy: f32, button: PointerButton) {
        self.pointer_game = [gx, gy];
        if self.vm.ui.is_splash_blocking() {
            return;
        }
        if button == PointerButton::Left {
            match &mut self.ui {
                EmbeddedUi::Native(ui) => {
                    if self.hidden_ui_gesture.is_pointer_down() {
                        match self.hidden_ui_gesture.on_pointer_up([gx, gy]) {
                            HiddenUiGestureAction::ExitHiddenUi => {
                                self.pending_commands.push(UiCommand::ExitHiddenUi);
                            }
                            HiddenUiGestureAction::Fling { vx, vy } => {
                                self.vm.handle_hidden_ui_fling(vx, vy);
                            }
                            HiddenUiGestureAction::Pan { .. } | HiddenUiGestureAction::None => {}
                        }
                        return;
                    }
                    ui.on_pointer_up(gx, gy, &self.vm.ui, &mut self.pending_commands);
                    self.flush_ui_sounds();
                }
                EmbeddedUi::Pixel(p) => {
                    if gx < 0.0 || gy < 0.0 {
                        p.ui.cancel_all_drags();
                    } else {
                        p.ui.handle_pointer_up([gx, gy], &self.vm.ui);
                    }
                    self.pending_commands.extend(p.ui.take_pending_vm_commands());
                }
            }
        }
    }

    pub fn on_viewport_scroll(&mut self, delta_y: f32) {
        if self.vm.ui.is_splash_blocking() {
            return;
        }
        match &mut self.ui {
            EmbeddedUi::Native(ui) => {
                if self.vm.ui.screen == ActiveScreen::Dialogue
                    && self.vm.ui.confirm.is_none()
                    && !self.vm.ui.video_playing
                    && self.vm.ui.dialogue.hidden
                {
                    self.vm.handle_hidden_ui_scroll(
                        self.pointer_game[0],
                        self.pointer_game[1],
                        delta_y,
                    );
                    return;
                }
                if self.vm.ui.screen == ActiveScreen::Dialogue
                    && self.vm.ui.confirm.is_none()
                    && !self.vm.ui.video_playing
                    && !self.vm.ui.dialogue.hidden
                {
                    if delta_y > 0.2 {
                        if self.vm.ui.settings.mouse_wheel_mode == "rollback" {
                            self.pending_commands.push(UiCommand::Rollback);
                        } else {
                            self.pending_commands
                                .push(UiCommand::OpenScreen(ActiveScreen::History));
                        }
                    } else if delta_y < -0.2 {
                        self.pending_commands.push(UiCommand::Advance);
                    }
                } else {
                    ui.on_scroll(delta_y);
                }
            }
            EmbeddedUi::Pixel(p) => {
                p.ui.handle_scroll(delta_y, &self.vm.ui);
                self.pending_commands.extend(p.ui.take_pending_vm_commands());
            }
        }
    }

    pub fn on_viewport_pinch(
        &mut self,
        gx: f32,
        gy: f32,
        scale_factor: f32,
        pan_dx: f32,
        pan_dy: f32,
    ) {
        self.pointer_game = [gx, gy];
        if self.vm.ui.is_splash_blocking() {
            return;
        }
        match &mut self.ui {
            EmbeddedUi::Native(_) => {
                if self.vm.ui.screen == ActiveScreen::Dialogue
                    && self.vm.ui.confirm.is_none()
                    && !self.vm.ui.video_playing
                    && self.vm.ui.dialogue.hidden
                {
                    self.hidden_ui_gesture.reset();
                    self.vm
                        .handle_hidden_ui_pinch(gx, gy, scale_factor, pan_dx, pan_dy);
                }
            }
            EmbeddedUi::Pixel(p) => {
                p.ui.handle_pinch([gx, gy], scale_factor, [pan_dx, pan_dy], &self.vm.ui);
                self.pending_commands.extend(p.ui.take_pending_vm_commands());
            }
        }
    }

    pub fn on_viewport_pointer_cancel(&mut self) {
        self.hidden_ui_gesture.reset();
        match &mut self.ui {
            EmbeddedUi::Native(ui) => ui.cancel_drag(),
            EmbeddedUi::Pixel(p) => {
                p.last_left_click = None;
                p.ui.cancel_all_drags();
            }
        }
    }

    pub fn on_viewport_key_event(&mut self, key: AppKey, pressed: bool, modifiers: AppModifiers) {
        match key {
            AppKey::Control => {
                let newly_pressed = pressed && !self.ctrl_held;
                self.ctrl_held = pressed;
                self.sync_hold_skip();
                if newly_pressed
                    && !self.vm.ui.is_splash_blocking()
                    && self.vm.ui.confirm.is_none()
                    && self.vm.ui.screen == ActiveScreen::Settings
                    && self.vm.ui.settings.settings_tab == "controls"
                {
                    let triggered = match &mut self.ui {
                        EmbeddedUi::Native(ui) => ui.on_key_press("ControlLeft", &self.vm.ui),
                        EmbeddedUi::Pixel(_) => false,
                    };
                    if triggered {
                        self.flush_ui_sounds();
                    }
                }
                return;
            }
            AppKey::Super => {
                self.super_held = pressed;
                self.sync_hold_skip();
                return;
            }
            _ => {}
        }

        if !pressed || self.vm.ui.is_splash_blocking() {
            return;
        }

        let has_cmd_mod = modifiers.ctrl || modifiers.super_key || modifiers.alt;
        if !has_cmd_mod
            && self.vm.ui.confirm.is_none()
            && self.vm.ui.screen == ActiveScreen::Settings
            && self.vm.ui.settings.settings_tab == "controls"
        {
            let controls_key = match &key {
                AppKey::Space => Some("Space"),
                AppKey::Char(c) if c.eq_ignore_ascii_case("h") => Some("KeyH"),
                AppKey::Char(c) if c.eq_ignore_ascii_case("l") => Some("KeyL"),
                AppKey::Char(c) if c.eq_ignore_ascii_case("a") => Some("KeyA"),
                _ => None,
            };
            if let Some(key_name) = controls_key {
                let triggered = match &mut self.ui {
                    EmbeddedUi::Native(ui) => ui.on_key_press(key_name, &self.vm.ui),
                    EmbeddedUi::Pixel(_) => false,
                };
                if triggered {
                    self.flush_ui_sounds();
                    return;
                }
            }
        }
        match &mut self.ui {
            EmbeddedUi::Native(ui) => match key {
                AppKey::Space | AppKey::Enter if !has_cmd_mod => {
                    if self.vm.ui.video_playing {
                        self.pending_commands.push(UiCommand::SkipVideo);
                    } else if self.vm.ui.confirm.is_some() {
                        self.vm.play_ui_sound(UiSoundKind::Confirm);
                        self.pending_commands.push(UiCommand::ConfirmAccept);
                    } else if self.vm.ui.screen == ActiveScreen::Gallery {
                        if self.vm.ui.gallery.viewer_kind.as_deref() == Some("film") {
                            self.pending_commands.push(UiCommand::GalleryFilmTogglePause);
                        } else if self.vm.ui.gallery.tab == "music" {
                            self.pending_commands.push(UiCommand::GalleryMusicTogglePause);
                        }
                    } else if self.vm.ui.screen == ActiveScreen::Dialogue {
                        if self.vm.ui.dialogue.hidden {
                            self.hidden_ui_gesture.reset();
                            self.pending_commands.push(UiCommand::ExitHiddenUi);
                        } else {
                            self.pending_commands.push(UiCommand::Advance);
                        }
                    }
                }
                AppKey::Left if !has_cmd_mod => {
                    if self.vm.ui.screen == ActiveScreen::Gallery {
                        match self.vm.ui.gallery.viewer_kind.as_deref() {
                            Some("cg" | "background") => {
                                self.pending_commands.push(UiCommand::GalleryCgDiffDelta(-1));
                            }
                            Some("portrait") => {
                                self.pending_commands
                                    .push(UiCommand::GalleryStepExpression(-1));
                            }
                            Some("film") => {
                                let dur = self.vm.ui.gallery.film_duration.max(1.0);
                                let next = ((self.vm.ui.gallery.film_position - 5.0) / dur)
                                    .clamp(0.0, 1.0);
                                self.pending_commands.push(UiCommand::GalleryFilmSeek(next));
                            }
                            _ => {}
                        }
                    }
                }
                AppKey::Right if !has_cmd_mod => {
                    if self.vm.ui.screen == ActiveScreen::Gallery {
                        match self.vm.ui.gallery.viewer_kind.as_deref() {
                            Some("cg" | "background") => {
                                self.pending_commands.push(UiCommand::GalleryCgDiffDelta(1));
                            }
                            Some("portrait") => {
                                self.pending_commands
                                    .push(UiCommand::GalleryStepExpression(1));
                            }
                            Some("film") => {
                                let dur = self.vm.ui.gallery.film_duration.max(1.0);
                                let next = ((self.vm.ui.gallery.film_position + 5.0) / dur)
                                    .clamp(0.0, 1.0);
                                self.pending_commands.push(UiCommand::GalleryFilmSeek(next));
                            }
                            _ => {}
                        }
                    }
                }
                AppKey::Down if !has_cmd_mod => {
                    if self.vm.ui.confirm.is_some() || self.vm.ui.video_playing {
                        return;
                    }
                    if self.vm.ui.screen == ActiveScreen::Dialogue {
                        self.pending_commands.push(UiCommand::Advance);
                    } else {
                        ui.on_scroll_first(-2.5);
                    }
                }
                AppKey::Up if !has_cmd_mod => {
                    if self.vm.ui.confirm.is_some() || self.vm.ui.video_playing {
                        return;
                    }
                    if self.vm.ui.screen == ActiveScreen::Dialogue {
                        if self.vm.ui.settings.mouse_wheel_mode == "history" {
                            self.pending_commands
                                .push(UiCommand::OpenScreen(ActiveScreen::History));
                        } else {
                            self.pending_commands.push(UiCommand::Rollback);
                        }
                    } else {
                        ui.on_scroll_first(2.5);
                    }
                }
                AppKey::PageUp if !has_cmd_mod => {
                    if self.vm.ui.screen == ActiveScreen::Dialogue
                        && self.vm.ui.confirm.is_none()
                        && !self.vm.ui.video_playing
                    {
                        self.pending_commands.push(UiCommand::Rollback);
                    }
                }
                AppKey::Tab if !has_cmd_mod => {
                    if self.vm.ui.screen == ActiveScreen::Dialogue
                        && self.vm.ui.confirm.is_none()
                        && !self.vm.ui.video_playing
                    {
                        self.pending_commands.push(UiCommand::ToggleSkip);
                    }
                }
                AppKey::Escape => {
                    if ui.close_open_dropdown() {
                        return;
                    }
                    if self.vm.ui.video_playing {
                        self.pending_commands.push(UiCommand::SkipVideo);
                    } else if self.vm.ui.confirm.is_some() {
                        self.vm.play_ui_sound(UiSoundKind::Cancel);
                        self.pending_commands.push(UiCommand::ConfirmCancel);
                    } else if self.vm.ui.screen == ActiveScreen::Dialogue {
                        if self.vm.ui.dialogue.hidden {
                            self.hidden_ui_gesture.reset();
                            self.pending_commands.push(UiCommand::ExitHiddenUi);
                        } else {
                            self.pending_commands
                                .push(UiCommand::OpenScreen(ActiveScreen::Settings));
                        }
                    } else if self.vm.ui.screen != ActiveScreen::MainMenu {
                        self.vm.play_ui_sound(UiSoundKind::Cancel);
                        self.pending_commands.push(UiCommand::CloseOverlay);
                    }
                }
                AppKey::F5 => {
                    if self.vm.ui.in_game {
                        self.pending_commands.push(UiCommand::QuickSave);
                    }
                }
                AppKey::F9 => {
                    self.pending_commands.push(UiCommand::QuickLoad);
                }
                AppKey::Char(ref c) if !has_cmd_mod && c.eq_ignore_ascii_case("a") => {
                    if self.vm.ui.screen == ActiveScreen::Dialogue
                        && self.vm.ui.confirm.is_none()
                        && !self.vm.ui.video_playing
                    {
                        self.pending_commands.push(UiCommand::ToggleAuto);
                    }
                }
                AppKey::Char(ref c) if !has_cmd_mod && c.eq_ignore_ascii_case("l") => {
                    if self.vm.ui.screen == ActiveScreen::Dialogue
                        && self.vm.ui.confirm.is_none()
                        && !self.vm.ui.video_playing
                    {
                        self.pending_commands
                            .push(UiCommand::OpenScreen(ActiveScreen::History));
                    }
                }
                AppKey::Char(ref c) if !has_cmd_mod && c.eq_ignore_ascii_case("h") => {
                    if self.vm.ui.screen == ActiveScreen::Dialogue {
                        self.hidden_ui_gesture.reset();
                        self.pending_commands.push(UiCommand::ToggleHideUi);
                    } else if self.vm.ui.screen == ActiveScreen::Gallery
                        && self.vm.ui.gallery.viewer_kind.is_some()
                    {
                        self.pending_commands.push(UiCommand::GalleryToggleViewerUi);
                    }
                }
                _ => {}
            },
            EmbeddedUi::Pixel(p) => {
                if has_cmd_mod {
                    return;
                }
                let shift = modifiers.shift || p.shift_held;
                match key {
                    AppKey::F5 => {
                        if self.vm.ui.in_game {
                            self.pending_commands.push(UiCommand::QuickSave);
                        }
                    }
                    AppKey::F9 => {
                        self.pending_commands.push(UiCommand::QuickLoad);
                    }
                    _ => {
                        if let Some(key_str) = app_key_to_pixel_ui_str(&key) {
                            p.ui.handle_key_down(key_str, shift, &self.vm.ui, true);
                            self.pending_commands.extend(p.ui.take_pending_vm_commands());
                        }
                    }
                }
            }
        }
    }

    pub fn on_viewport_key(&mut self, key: AppKey, modifiers: AppModifiers) {
        self.on_viewport_key_event(key, true, modifiers);
    }
}

/// 提取多行错误的首两行关键信息并安全截断，供 Toast 清晰展示而不溢出。
pub(crate) fn summarize_error_for_toast(err: &str, max_chars: usize) -> String {
    let joined = err
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    let mut out = String::new();
    for (idx, ch) in joined.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "未知错误".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saki_ui_compiler::{
        CompiledScreen, UiManifest, write_manifest_to_dir,
    };

    #[test]
    fn workbench_saki1_migration_is_disabled_by_default() {
        // 默认未设置 SAKI_ENABLE_WORKBENCH_SAKI1_MIGRATION 时，工作台不得扫描 ~/Documents 触发系统文稿权限弹窗
        if std::env::var_os("SAKI_ENABLE_WORKBENCH_SAKI1_MIGRATION").is_none() {
            assert!(!is_workbench_saki1_migration_enabled());
        }
    }

    #[test]
    fn embedded_load_reuses_stale_v1_manifest_without_blocking_and_flags_background_rebake() {
        let root = std::env::temp_dir().join(format!(
            "saki_embedded_nonblocking_rebake_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let script_dir = root.join("GameScript/labels");
        let ui_src = root.join("ui_src");
        let ui_baked = root.join("ui_baked");
        fs::create_dir_all(&script_dir).unwrap();
        fs::create_dir_all(&ui_src).unwrap();
        fs::create_dir_all(ui_baked.join("skins")).unwrap();

        fs::write(
            root.join("project.json"),
            r#"{"name":"TestProj","display_name":"TestProj","engine":"saki_engine2","start_label":"start"}"#,
        )
        .unwrap();
        fs::write(script_dir.join("start.sks"), "label start\n\"hello\"\n").unwrap();
        fs::write(
            ui_src.join("screens.saki.html"),
            r#"<section data-saki-screen="main_menu"><div class="box">Hi</div></section>
<section data-saki-screen="dialogue"><div data-saki-bind="dialogue.text"></div></section>"#,
        )
        .unwrap();
        fs::write(ui_src.join("style.css"), ".box { width: 100px; height: 40px; }").unwrap();

        let rep = ui_check(&ui_src).unwrap();
        assert!(rep.ok);

        // 写入一个过时的 v1 manifest（与最新 v2 版本不匹配）
        let stale_manifest = UiManifest {
            version: 1,
            canvas: [1280, 720],
            source_hash: rep.source_hash.clone(),
            baked_with_chrome: true,
            fonts: Vec::new(),
            screens: vec![
                CompiledScreen {
                    id: "main_menu".into(),
                    source_file: "screens.saki.html".into(),
                    nodes: Vec::new(),
                },
                CompiledScreen {
                    id: "dialogue".into(),
                    source_file: "screens.saki.html".into(),
                    nodes: Vec::new(),
                },
            ],
        };
        write_manifest_to_dir(&ui_baked, &stale_manifest).unwrap();

        let meta = ProjectMeta::load(&root).expect("load temp project");
        let t0 = Instant::now();
        let session = EmbeddedGameSession::load(&meta, Some(root.join("saves")))
            .expect("embedded session load should succeed without blocking on chrome rebake");
        let elapsed = t0.elapsed();

        // 不应在启动路径同步拉起 Chrome（应远小于 Chrome 烘焙耗时）
        assert!(
            elapsed.as_secs_f32() < 5.0,
            "EmbeddedGameSession::load 不应被 Chrome 重烘阻塞，实际耗时: {elapsed:?}"
        );
        if find_chrome_binary().is_some() {
            assert!(
                session.needs_background_ui_rebake,
                "检测到旧版 v1 清单且本机有 Chrome 时应标记后台非阻塞重烘"
            );
        }
        // 磁盘上的旧清单应保持未被同步覆盖，交给后台任务原子更新
        let (on_disk, _) = load_manifest_from_dir(&ui_baked).unwrap();
        assert_eq!(on_disk.version, 1);

        let _ = fs::remove_dir_all(&root);
    }
}
