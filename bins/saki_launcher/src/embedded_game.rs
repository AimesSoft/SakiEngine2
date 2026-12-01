//! 启动器工作台嵌入式实时游戏会话（60fps 离屏渲染到 `TextureKey::Named("editor_game_view")`）。
//!
//! 直接复用 `GameVm` + `NativeUiRuntime` + `liberika` 双路视频 + `ProjectFileWatcher` 全资产热重载，
//! 并将工作台中央视口的键鼠坐标 1:1 映射到 `1280×720` 游戏逻辑空间。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use saki_app::{AppKey, AppModifiers, PointerButton};
use saki_assets::{LocalSaveStorage, ProjectMeta};
use saki_devtools::{AssetChange, DevToolsState, ProjectFileWatcher};
use saki_renderer::SakiRenderer;
use saki_scene::{VIRTUAL_HEIGHT, VIRTUAL_WIDTH};
use saki_ui_compiler::{
    BakeOptions, bake_ui, find_chrome_binary, find_manifest_path_in_dir, load_manifest_from_dir,
    ui_check,
};
use saki_ui_native::{CustomUiData, NativeUiRuntime};
use saki_video::{VideoOpenOptions, VideoPlayer, VideoStatus, create_default_video_player};
use saki_vm::{ActiveScreen, GameVm, UiCommand, UiEvent};

pub const VIEWPORT_TEX_NAME: &str = "editor_game_view";

pub struct EmbeddedGameSession {
    #[allow(dead_code)]
    pub project: ProjectMeta,
    pub vm: GameVm,
    pub ui: NativeUiRuntime,
    pub custom_ui: CustomUiData,
    pub video: Box<dyn VideoPlayer>,
    pub cinematic_video: Box<dyn VideoPlayer>,
    pub cinematic_active: bool,
    pub last_cinematic_nonce: u64,
    pub file_watcher: Option<ProjectFileWatcher>,
    pub paused: bool,
    pub pending_commands: Vec<UiCommand>,
    pub last_prefetched_pc: Option<(bool, usize)>,
    pub pointer_game: [f32; 2],
    pub last_splash_click: Option<Instant>,
}

fn is_saki1_migration_disabled() -> bool {
    std::env::var("SAKI_DISABLE_SAKI1_MIGRATION")
        .ok()
        .is_some_and(|v| {
            let trimmed = v.trim();
            trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
        })
}

fn maybe_auto_migrate_saki1_saves(vm: &mut GameVm) {
    if is_saki1_migration_disabled() {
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

impl EmbeddedGameSession {
    pub fn load(project: &ProjectMeta, saves_dir_override: Option<PathBuf>) -> Result<Self> {
        // 确保纯数据 UI 清单存在（优先复用已有 ui_baked，避免在无 Chrome 机器上阻塞加载）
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
        } else if project.ui_src_dir.is_dir() && find_chrome_binary().is_some() {
            if let (Ok(rep), Ok((m, _))) = (
                ui_check(&project.ui_src_dir),
                load_manifest_from_dir(&project.ui_baked_dir),
            ) {
                if rep.ok && (m.source_hash != rep.source_hash || !m.baked_with_chrome) {
                    let mut extra_roots = vec![project.game_dir.clone(), project.path.clone()];
                    extra_roots.extend(project.extra_asset_roots.clone());
                    if let Err(e) = bake_ui(&BakeOptions {
                        ui_src_dir: project.ui_src_dir.clone(),
                        out_baked_dir: project.ui_baked_dir.clone(),
                        out_rs_path: None,
                        extra_asset_roots: extra_roots,
                        use_chrome: true,
                    }) {
                        eprintln!(
                            "[saki_launcher] 重烘嵌入项目 UI 失败 ({}): {e:#}",
                            project.ui_src_dir.display()
                        );
                    }
                }
            }
        }

        let saves_dir = saves_dir_override.unwrap_or_else(|| project.game_dir.join("saves"));
        let save_storage = Box::new(LocalSaveStorage::new(saves_dir)?);
        let mut vm = GameVm::load_project(project.path.clone(), save_storage)?;
        maybe_auto_migrate_saki1_saves(&mut vm);

        let ui = if find_manifest_path_in_dir(&project.ui_baked_dir).is_some() {
            let mut asset_roots = vec![
                project.ui_src_dir.clone(),
                project.game_dir.clone(),
                project.path.clone(),
            ];
            asset_roots.extend(project.extra_asset_roots.clone());
            NativeUiRuntime::load(project.ui_baked_dir.clone(), asset_roots)?
        } else {
            let mut u = NativeUiRuntime::load_from_store(vm.assets.as_ref(), "ui_baked")?;
            u.attach_asset_store(vm.assets.clone());
            u
        };

        let file_watcher = ProjectFileWatcher::start(
            &project.path,
            &project.game_dir,
            &project.ui_src_dir,
            &project.extra_asset_roots,
        )
        .ok();

        Ok(Self {
            project: project.clone(),
            vm,
            ui,
            custom_ui: CustomUiData::default(),
            video: create_default_video_player(),
            cinematic_video: create_default_video_player(),
            cinematic_active: false,
            last_cinematic_nonce: 0,
            file_watcher,
            paused: false,
            pending_commands: Vec::new(),
            last_prefetched_pc: None,
            pointer_game: [640.0, 360.0],
            last_splash_click: None,
        })
    }

    pub fn poll_file_watcher(
        &mut self,
        renderer: &mut SakiRenderer,
        dev_state: &mut DevToolsState,
    ) -> Vec<String> {
        let mut notices = Vec::new();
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
                            let msg = format!(
                                "热重载剧本成功（{} 个文件，{}）",
                                rep.reloaded_files, rep.matched_by
                            );
                            dev_state.push_log(msg.clone());
                            notices.push(msg);
                        }
                        Err(e) => {
                            let msg = format!("剧本语法错误: {e}");
                            dev_state.push_log(msg.clone());
                            notices.push(msg);
                        }
                    }
                }
                AssetChange::ImageChanged(rel) => {
                    renderer.invalidate_asset_texture(&rel);
                    let msg = format!("图片已热重载: {rel}");
                    dev_state.push_log(msg.clone());
                    notices.push(msg);
                }
                AssetChange::AudioChanged(rel) => {
                    self.vm.audio.invalidate_cache(&rel);
                    let msg = format!("音频缓存已热重载: {rel}");
                    dev_state.push_log(msg.clone());
                    notices.push(msg);
                }
                AssetChange::UiSrcChanged(_) => {
                    notices.push("检测到 ui_src/ 变更（可在「依赖与发布」点击重新烘焙）".into());
                }
            }
        }
        notices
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
                UiEvent::QuitRequested
                | UiEvent::ToggleFullscreen(_)
                | UiEvent::SetAspectRatio(_)
                | UiEvent::RequestBackendSwitch(_) => {}
            }
        }
    }

    /// 推进一帧嵌入式游戏并通过独立字形图集槽位 `1` 离屏渲染到 `TextureKey::Named("editor_game_view")`（1280×720）。
    pub fn tick_and_render_into_viewport(&mut self, dt: f32, renderer: &mut SakiRenderer) {
        self.ui.check_hot_reload(renderer);

        let queued = std::mem::take(&mut self.pending_commands);
        let had_queued = !queued.is_empty();
        for cmd in queued {
            self.vm.dispatch(cmd, None);
        }
        self.pump_vm_events();
        if self.paused && had_queued {
            self.vm.scene.settle_for_snapshot();
            self.ui.clear_transient_dialogue_transitions(&self.vm.ui);
        }

        let eff_dt = if self.paused { 0.0 } else { dt };

        if self.vm.scene.cinematic_video.is_none() {
            if self.cinematic_active {
                self.cinematic_video.stop();
                self.cinematic_active = false;
            }
            renderer.clear_cinematic_video_frame();
        }

        if !self.paused {
            let gallery_film_open = self.vm.ui.screen == ActiveScreen::Gallery
                && self.vm.ui.gallery.viewer_kind.as_deref() == Some("film");
            if self.vm.ui.video_playing || gallery_film_open {
                if let Some(frame) = self.video.poll_video_frame() {
                    renderer.upload_video_frame(&frame);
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
                }
                let _ = self.cinematic_video.poll_audio_chunks();
            }

            self.vm.tick(eff_dt);
            self.pump_vm_events();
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

        // 切换到独立字形图集槽位 1，彻底隔离游戏字体与启动器/工作台字体
        renderer.set_active_glyph_atlas(1);
        let frame =
            self.ui
                .build_frame(eff_dt.max(0.001), (1280, 720), &self.vm.ui, &self.custom_ui, renderer);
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

    fn flush_ui_sounds(&mut self) {
        for sfx in self.ui.take_ui_sounds() {
            self.vm.play_ui_sound(sfx);
        }
    }

    pub fn on_viewport_pointer_move(&mut self, gx: f32, gy: f32) {
        self.pointer_game = [gx, gy];
        if self.vm.ui.is_splash_blocking() {
            return;
        }
        let nx = (gx / VIRTUAL_WIDTH) * 2.0 - 1.0;
        let ny = (gy / VIRTUAL_HEIGHT) * 2.0 - 1.0;
        self.vm.scene.set_mouse_position(nx, ny);
        self.ui.on_pointer_move(gx, gy, &mut self.pending_commands);
        self.flush_ui_sounds();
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
        match button {
            PointerButton::Left => {
                let consumed = self.ui.on_pointer_down(gx, gy, &mut self.pending_commands);
                self.flush_ui_sounds();
                if !consumed && self.vm.ui.screen == ActiveScreen::Dialogue {
                    self.pending_commands.push(UiCommand::Advance);
                } else if !consumed && self.vm.ui.video_playing {
                    self.pending_commands.push(UiCommand::SkipVideo);
                }
            }
            PointerButton::Right => {
                if self.ui.close_open_dropdown() {
                    return;
                }
                if self.vm.ui.screen == ActiveScreen::Dialogue {
                    self.pending_commands.push(UiCommand::ToggleHideUi);
                } else if self.vm.ui.screen != ActiveScreen::MainMenu {
                    self.pending_commands.push(UiCommand::CloseOverlay);
                }
            }
            PointerButton::Middle => {}
        }
    }

    pub fn on_viewport_pointer_up(&mut self, gx: f32, gy: f32, button: PointerButton) {
        self.pointer_game = [gx, gy];
        if self.vm.ui.is_splash_blocking() {
            return;
        }
        if button == PointerButton::Left {
            self.ui
                .on_pointer_up(gx, gy, &self.vm.ui, &mut self.pending_commands);
            self.flush_ui_sounds();
        }
    }

    pub fn on_viewport_scroll(&mut self, delta_y: f32) {
        if self.vm.ui.is_splash_blocking() {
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
            self.ui.on_scroll(delta_y);
        }
    }

    pub fn on_viewport_key(&mut self, key: AppKey, modifiers: AppModifiers) {
        if modifiers.ctrl || modifiers.super_key || modifiers.alt || self.vm.ui.is_splash_blocking()
        {
            return;
        }
        match key {
            AppKey::Space | AppKey::Enter | AppKey::Down => {
                if self.vm.ui.screen == ActiveScreen::Dialogue {
                    self.pending_commands.push(UiCommand::Advance);
                }
            }
            AppKey::Up | AppKey::PageUp => {
                if self.vm.ui.screen == ActiveScreen::Dialogue {
                    self.pending_commands.push(UiCommand::Rollback);
                }
            }
            AppKey::Escape => {
                if self.ui.close_open_dropdown() {
                    return;
                }
                if self.vm.ui.screen != ActiveScreen::MainMenu
                    && self.vm.ui.screen != ActiveScreen::Dialogue
                {
                    self.pending_commands.push(UiCommand::CloseOverlay);
                }
            }
            _ => {}
        }
    }
}
