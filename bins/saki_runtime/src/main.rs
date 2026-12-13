//! SakiEngine2 纯 Rust 游戏运行时（零 Python / 零 CEF / 零 JS）。
//!
//! 支持双轨启动模式：
//! - **Standalone 独立发布模式**：未传 `--project` 时自动探测同包内嵌的 `game.sakipak` 或 `game/`，
//!   跳过 `ui_src/` 与 Chrome 烘焙，完全通过 `AssetStore` 加载纯数据 UI 与脚本，存档写入系统用户数据目录，
//!   且默认关闭 `F12` 调试浮窗（除非显式传入 `--devtools`）。
//! - **开发工程模式**：自动增量检测 `ui_src/` 变更并 2x 烘焙纯数据皮肤，启用热重载与游戏内 `F12` 调试器。

#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

mod pixel_ui_host;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Result, anyhow};
use pixel_ui_host::{
    PixelUiRuntimeHost, app_key_to_pixel_ui_str, parse_aspect_ratio_setting,
};
use saki_app::{
    AppAction, AppController, AppCursor, AppKey, AppMenu, AppMenuBar, AppMenuEntry,
    AppMenuItemState, AppMenuShortcut, AppModifiers, CursorIcon, CustomCursorId, NativeCursorImage,
    PointerButton, ResizeDirection, copy_to_clipboard, resize_dir_cursor_icon, run_app,
    update_native_menu_states,
};
use saki_assets::{LocalSaveStorage, ProjectMeta};
use saki_devtools::{
    AssetChange, DevToolsAction, DevToolsPanelUi, DevToolsState, ProjectFileWatcher,
    apply_devtools_action, render_ingame_overlay,
};
use saki_renderer::SakiRenderer;
use saki_scene::{VIRTUAL_HEIGHT, VIRTUAL_WIDTH};
use saki_ui_compiler::{
    BakeOptions, UI_MANIFEST_COMPACT_FILE, bake_ui, find_manifest_path_in_dir,
    load_manifest_from_dir, ui_check,
};
use saki_ui_native::{CustomUiData, NativeUiRuntime};
use saki_video::{VideoOpenOptions, VideoPlayer, VideoStatus, create_default_video_player};
use saki_vm::{
    ActiveScreen, GameVm, GraphicsBackendChoice, HiddenUiGestureAction, HiddenUiGestureState,
    UiCommand, UiEvent,
};

const SAKI_RUNTIME_STAMP: &str = concat!(
    "SAKI_RUNTIME_STAMP_V1{ver=",
    env!("CARGO_PKG_VERSION"),
    ";src=",
    env!("SAKI_ENGINE_SRC_HASH"),
    ";git=",
    env!("SAKI_ENGINE_GIT_REV"),
    "}"
);

fn default_brand_name() -> &'static str {
    option_env!("SAKI_BRAND_NAME")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("SakiEngine2")
}

#[allow(dead_code)]
fn default_brand_bundle_id() -> &'static str {
    option_env!("SAKI_BRAND_BUNDLE_ID")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("com.aimessoft.sakiengine2")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RuntimeMenuSnapshot {
    splash_blocking: bool,
    in_game: bool,
    has_continue_save: bool,
    in_dialogue: bool,
    in_gallery_viewer: bool,
    video_playing: bool,
    auto_mode: bool,
    skip_mode: bool,
    ui_hidden: bool,
    fullscreen: bool,
    dark_theme: bool,
    all_muted: bool,
    show_fps: bool,
    has_flowchart: bool,
    devtools_open: bool,
}

struct RuntimeController {
    vm: GameVm,
    /// 旧版声明式 UI 运行时；当 `uses_pixel_ui == true` 时保持 `None`，避免重复初始化
    /// `TextEngine` 与系统字体扫描（仅在非 pixel_ui 路径或需要回退时按需初始化）。
    ui: Option<NativeUiRuntime>,
    pixel_ui: Option<PixelUiRuntimeHost>,
    custom_ui: CustomUiData,
    video: Box<dyn VideoPlayer>,
    cinematic_video: Box<dyn VideoPlayer>,
    cinematic_active: bool,
    last_cinematic_nonce: u64,
    anime_video: Box<dyn VideoPlayer>,
    anime_video_active: bool,
    anime_video_keep: bool,
    last_anime_video_nonce: u64,
    window_occluded: bool,
    video_paused_by_occlusion: bool,
    cinematic_paused_by_occlusion: bool,
    anime_video_paused_by_occlusion: bool,
    preferred_backend: GraphicsBackendChoice,
    backend_settings_path: PathBuf,
    app_actions: Vec<AppAction>,
    pending_commands: Vec<UiCommand>,
    initial_screen: Option<ActiveScreen>,
    auto_start: bool,
    skip_splash: bool,
    auto_advance_steps: usize,
    ctrl_held: bool,
    super_held: bool,
    hold_skip_sent: bool,
    last_prefetched_pc: Option<(bool, usize)>,
    pointer_pos: [f32; 2],
    hidden_ui_gesture: HiddenUiGestureState,
    gallery_dragging: bool,
    gallery_last_ptr: [f32; 2],
    last_stage_click: Option<Instant>,
    flowchart_dragging: bool,
    flowchart_last_ptr: [f32; 2],
    last_flowchart_click: Option<Instant>,
    last_splash_click: Option<Instant>,
    standalone_mode: bool,
    devtools_enabled: bool,
    devtools_state: DevToolsState,
    devtools_ui: DevToolsPanelUi,
    pending_dev_actions: Vec<DevToolsAction>,
    file_watcher: Option<ProjectFileWatcher>,
    ui_rebaking: Arc<std::sync::atomic::AtomicBool>,
    dev_project_root: PathBuf,
    dev_project_meta: ProjectMeta,
    saves_dir: PathBuf,
    last_menu_state: Option<RuntimeMenuSnapshot>,
}

impl Drop for RuntimeController {
    fn drop(&mut self) {
        self.vm.flush_persistent_settings();
        self.vm.flush_persistent();
    }
}

impl RuntimeController {
    /// 仅在非 `pixel_ui` 路径或需要回退到声明式 UI 时按需初始化 `NativeUiRuntime`。
    fn ensure_native_ui(&mut self) -> &mut NativeUiRuntime {
        if self.ui.is_none() {
            let mut rt = NativeUiRuntime::empty(Vec::new());
            rt.attach_asset_store(self.vm.assets.clone());
            self.ui = Some(rt);
        }
        self.ui.as_mut().expect("NativeUiRuntime initialized")
    }

    fn flush_ui_sounds(&mut self) {
        let Some(ui) = self.ui.as_mut() else {
            return;
        };
        for sfx in ui.take_ui_sounds() {
            self.vm.play_ui_sound(sfx);
        }
    }

    fn sync_hold_skip(&mut self) {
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

    fn resolved_app_name(&self) -> String {
        [
            self.vm.ui.game_title.as_str(),
            self.vm.project_meta.display_name.as_str(),
            self.vm.project_meta.name.as_str(),
        ]
        .into_iter()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or(default_brand_name())
        .to_string()
    }

    fn has_ui_screen(&self, screen_id: &str) -> bool {
        self.ui
            .as_ref()
            .is_some_and(|ui| ui.manifest.screens.iter().any(|s| s.id == screen_id))
    }

    fn build_game_menu_bar(&self) -> AppMenuBar {
        let app_name = self.resolved_app_name();
        let has_settings = self.has_ui_screen("settings");
        let has_save = self.has_ui_screen("save_load") || self.has_ui_screen("save");
        let has_load = self.has_ui_screen("save_load") || self.has_ui_screen("load");
        let has_history = self.has_ui_screen("history");
        let has_flowchart = self.has_ui_screen("flowchart");
        let has_gallery = self.has_ui_screen("gallery");
        let has_help = self.has_ui_screen("help");

        let mut menus = Vec::new();
        if has_settings {
            menus.push(AppMenu::app_menu_extras(vec![AppMenuEntry::item(
                "app.settings",
                "偏好设置…",
                Some(AppMenuShortcut::cmd(",")),
            )]));
        }

        let mut game_entries = vec![
            AppMenuEntry::item("game.start", "开始新游戏", Some(AppMenuShortcut::cmd("n"))),
            AppMenuEntry::item(
                "game.continue",
                "继续游戏",
                Some(AppMenuShortcut::cmd_shift("n")),
            ),
        ];
        if has_save || has_load {
            game_entries.push(AppMenuEntry::Separator);
            if has_save {
                game_entries.push(AppMenuEntry::item(
                    "game.save",
                    "保存游戏…",
                    Some(AppMenuShortcut::cmd("s")),
                ));
            }
            if has_load {
                game_entries.push(AppMenuEntry::item(
                    "game.load",
                    "读取存档…",
                    Some(AppMenuShortcut::cmd("o")),
                ));
            }
        }
        game_entries.push(AppMenuEntry::Separator);
        game_entries.push(AppMenuEntry::item(
            "game.quick_save",
            "快速存档",
            Some(AppMenuShortcut::cmd_shift("s")),
        ));
        game_entries.push(AppMenuEntry::item(
            "game.quick_load",
            "快速读档",
            Some(AppMenuShortcut::cmd_shift("l")),
        ));
        game_entries.push(AppMenuEntry::Separator);
        game_entries.push(AppMenuEntry::item(
            "game.return_title",
            "返回标题画面",
            Some(AppMenuShortcut::cmd_shift("t")),
        ));
        game_entries.push(AppMenuEntry::item("game.open_saves_dir", "打开存档目录", None));
        menus.push(AppMenu {
            title: "游戏".into(),
            entries: game_entries,
        });

        let mut story_entries = vec![
            AppMenuEntry::item("story.advance", "推进对话", None),
            AppMenuEntry::item(
                "story.rollback",
                "回退上一句",
                Some(AppMenuShortcut::cmd("[")),
            ),
            AppMenuEntry::Separator,
            AppMenuEntry::item(
                "story.toggle_auto",
                "自动播放",
                Some(AppMenuShortcut::cmd_shift("a")),
            ),
            AppMenuEntry::item(
                "story.toggle_skip",
                "快进跳过",
                Some(AppMenuShortcut::cmd_shift("k")),
            ),
            AppMenuEntry::item(
                "story.toggle_hide_ui",
                "隐藏界面",
                Some(AppMenuShortcut::cmd_shift("h")),
            ),
        ];
        if has_history || has_flowchart || has_gallery {
            story_entries.push(AppMenuEntry::Separator);
            if has_history {
                story_entries.push(AppMenuEntry::item(
                    "story.history",
                    "剧情回顾",
                    Some(AppMenuShortcut::cmd("y")),
                ));
            }
            if has_flowchart {
                story_entries.push(AppMenuEntry::item(
                    "story.flowchart",
                    "剧情流程图",
                    Some(AppMenuShortcut::cmd("g")),
                ));
            }
            if has_gallery {
                story_entries.push(AppMenuEntry::item(
                    "story.gallery",
                    "鉴赏",
                    Some(AppMenuShortcut::cmd("e")),
                ));
            }
        }
        menus.push(AppMenu {
            title: "剧情".into(),
            entries: story_entries,
        });

        let mut view_entries = vec![
            AppMenuEntry::item(
                "view.toggle_fullscreen",
                "全屏显示",
                Some(AppMenuShortcut::ctrl_cmd("f")),
            ),
            AppMenuEntry::item(
                "view.toggle_theme",
                "深色主题",
                Some(AppMenuShortcut::alt_cmd("d")),
            ),
            AppMenuEntry::Separator,
            AppMenuEntry::item(
                "view.toggle_mute",
                "全局静音",
                Some(AppMenuShortcut::alt_cmd("m")),
            ),
            AppMenuEntry::item("view.toggle_fps", "显示帧率 (FPS)", None),
        ];
        if self.devtools_enabled {
            view_entries.push(AppMenuEntry::Separator);
            view_entries.push(AppMenuEntry::item(
                "dev.toggle_devtools",
                "调试面板 (F12)",
                Some(AppMenuShortcut::cmd_shift("d")),
            ));
            view_entries.push(AppMenuEntry::item(
                "dev.hot_reload",
                "热重载剧本与资源",
                Some(AppMenuShortcut::cmd_shift("r")),
            ));
        }
        menus.push(AppMenu {
            title: "视图".into(),
            entries: view_entries,
        });

        menus.push(AppMenu {
            title: "窗口".into(),
            entries: vec![
                AppMenuEntry::item("window.minimize", "最小化", Some(AppMenuShortcut::cmd("m"))),
                AppMenuEntry::item("window.zoom", "缩放", None),
            ],
        });

        let mut help_entries = Vec::new();
        if has_help {
            help_entries.push(AppMenuEntry::item(
                "help.open",
                "操作说明与快捷键",
                Some(AppMenuShortcut::cmd_shift("/")),
            ));
        }
        if has_settings {
            help_entries.push(AppMenuEntry::item("app.settings", "游戏设置…", None));
        }
        help_entries.push(AppMenuEntry::item("game.open_saves_dir", "打开存档目录", None));
        menus.push(AppMenu {
            title: "帮助".into(),
            entries: help_entries,
        });

        AppMenuBar {
            app_name,
            menus,
            about_credits: None,
            about_version: None,
        }
    }

    fn menu_snapshot(&self) -> RuntimeMenuSnapshot {
        let in_gallery_viewer = self.vm.ui.screen == ActiveScreen::Gallery
            && self.vm.ui.gallery.viewer_kind.is_some();
        RuntimeMenuSnapshot {
            splash_blocking: self.vm.ui.is_splash_blocking(),
            in_game: self.vm.ui.in_game,
            has_continue_save: self.vm.ui.has_continue_save,
            in_dialogue: self.vm.ui.screen == ActiveScreen::Dialogue,
            in_gallery_viewer,
            video_playing: self.vm.ui.video_playing,
            auto_mode: self.vm.ui.dialogue.auto_mode,
            skip_mode: self.vm.ui.dialogue.skip_mode,
            ui_hidden: if in_gallery_viewer {
                self.vm.ui.gallery.viewer_ui_hidden
            } else {
                self.vm.ui.dialogue.hidden
            },
            fullscreen: self.vm.ui.settings.fullscreen,
            dark_theme: !self.vm.ui.main_menu_theme_light,
            all_muted: self.vm.ui.settings.all_muted,
            show_fps: self.vm.ui.settings.show_fps,
            has_flowchart: !self.vm.ui.flowchart.nodes.is_empty()
                || !self.vm.ui.flowchart.chapters.is_empty(),
            devtools_open: self.devtools_enabled && self.devtools_state.open,
        }
    }

    fn build_menu_item_states(
        snap: RuntimeMenuSnapshot,
    ) -> [(&'static str, AppMenuItemState); 22] {
        let active = !snap.splash_blocking;
        let can_dialogue = active && snap.in_dialogue && !snap.video_playing;
        [
            ("app.settings", AppMenuItemState::new(active, false)),
            ("game.start", AppMenuItemState::new(active, false)),
            (
                "game.continue",
                AppMenuItemState::new(active && snap.has_continue_save, false),
            ),
            ("game.save", AppMenuItemState::new(active && snap.in_game, false)),
            ("game.load", AppMenuItemState::new(active, false)),
            (
                "game.quick_save",
                AppMenuItemState::new(active && snap.in_game, false),
            ),
            (
                "game.quick_load",
                AppMenuItemState::new(active, false),
            ),
            (
                "game.return_title",
                AppMenuItemState::new(active && snap.in_game, false),
            ),
            (
                "story.advance",
                AppMenuItemState::new(active && (snap.in_dialogue || snap.video_playing), false),
            ),
            ("story.rollback", AppMenuItemState::new(can_dialogue, false)),
            (
                "story.toggle_auto",
                AppMenuItemState::new(can_dialogue, snap.auto_mode),
            ),
            (
                "story.toggle_skip",
                AppMenuItemState::new(can_dialogue, snap.skip_mode),
            ),
            (
                "story.toggle_hide_ui",
                AppMenuItemState::new(
                    active && (snap.in_dialogue || snap.in_gallery_viewer),
                    snap.ui_hidden,
                ),
            ),
            (
                "story.history",
                AppMenuItemState::new(active && snap.in_game, false),
            ),
            (
                "story.flowchart",
                AppMenuItemState::new(active && snap.has_flowchart, false),
            ),
            ("story.gallery", AppMenuItemState::new(active, false)),
            (
                "view.toggle_fullscreen",
                AppMenuItemState::new(true, snap.fullscreen),
            ),
            (
                "view.toggle_theme",
                AppMenuItemState::new(active, snap.dark_theme),
            ),
            (
                "view.toggle_mute",
                AppMenuItemState::new(true, snap.all_muted),
            ),
            (
                "view.toggle_fps",
                AppMenuItemState::new(true, snap.show_fps),
            ),
            (
                "dev.toggle_devtools",
                AppMenuItemState::new(true, snap.devtools_open),
            ),
            ("help.open", AppMenuItemState::new(active, false)),
        ]
    }

    fn sync_native_menu_states(&mut self) {
        let snap = self.menu_snapshot();
        if self.last_menu_state == Some(snap) {
            return;
        }
        self.last_menu_state = Some(snap);
        let states = Self::build_menu_item_states(snap);
        update_native_menu_states(&states);
    }

    fn toggle_overlay_screen(&mut self, target: ActiveScreen) {
        if let Some(ui) = self.ui.as_mut() {
            let _ = ui.close_open_dropdown();
        }
        if self.vm.ui.screen == target {
            self.pending_commands.push(UiCommand::CloseOverlay);
        } else {
            self.pending_commands.push(UiCommand::OpenScreen(target));
        }
    }

    fn open_saves_directory(&mut self) {
        if let Err(e) = fs::create_dir_all(&self.saves_dir) {
            self.vm.show_toast(&format!("创建存档目录失败: {e}"));
            return;
        }
        #[cfg(target_os = "macos")]
        let res = process::Command::new("open").arg(&self.saves_dir).spawn();
        #[cfg(target_os = "windows")]
        let res = process::Command::new("explorer")
            .arg(&self.saves_dir)
            .spawn();
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let res = process::Command::new("xdg-open")
            .arg(&self.saves_dir)
            .spawn();
        if let Err(e) = res {
            self.vm.show_toast(&format!("打开存档目录失败: {e}"));
        }
    }

    fn handle_menu_action(&mut self, action_id: &str) {
        match action_id {
            "window.minimize" => {
                self.app_actions.push(AppAction::MinimizeWindow);
                return;
            }
            "window.zoom" => {
                self.app_actions.push(AppAction::ToggleMaximizeWindow);
                return;
            }
            "view.toggle_fullscreen" => {
                let next = !self.vm.ui.settings.fullscreen;
                self.pending_commands.push(UiCommand::SetFullscreen(next));
                return;
            }
            "view.toggle_mute" => {
                let next = !self.vm.ui.settings.all_muted;
                self.pending_commands.push(UiCommand::SetAllMuted(next));
                return;
            }
            "view.toggle_fps" => {
                let next = !self.vm.ui.settings.show_fps;
                self.pending_commands.push(UiCommand::SetShowFps(next));
                return;
            }
            "dev.toggle_devtools" if self.devtools_enabled => {
                self.devtools_state.open = !self.devtools_state.open;
                if self.devtools_state.open {
                    self.devtools_state.sync_from_vm(&self.vm);
                }
                return;
            }
            "dev.hot_reload" if self.devtools_enabled => {
                self.pending_dev_actions.push(DevToolsAction::HotReload);
                return;
            }
            "game.open_saves_dir" => {
                self.open_saves_directory();
                return;
            }
            _ => {}
        }

        if self.vm.ui.is_splash_blocking() {
            return;
        }

        match action_id {
            "app.settings" => self.toggle_overlay_screen(ActiveScreen::Settings),
            "help.open" => self.toggle_overlay_screen(ActiveScreen::Help),
            "game.start" => {
                if let Some(ui) = self.ui.as_mut() {
                    let _ = ui.close_open_dropdown();
                }
                self.pending_commands.push(UiCommand::StartGame);
            }
            "game.continue" => {
                if self.vm.ui.has_continue_save {
                    if let Some(ui) = self.ui.as_mut() {
                        let _ = ui.close_open_dropdown();
                    }
                    self.pending_commands.push(UiCommand::ContinueGame);
                }
            }
            "game.save" => {
                if self.vm.ui.in_game {
                    self.toggle_overlay_screen(ActiveScreen::Save);
                }
            }
            "game.load" => self.toggle_overlay_screen(ActiveScreen::Load),
            "game.quick_save" => {
                if self.vm.ui.in_game {
                    self.pending_commands.push(UiCommand::QuickSave);
                }
            }
            "game.quick_load" => self.pending_commands.push(UiCommand::QuickLoad),
            "game.return_title" => {
                if self.vm.ui.in_game {
                    if let Some(ui) = self.ui.as_mut() {
                        let _ = ui.close_open_dropdown();
                    }
                    self.pending_commands.push(UiCommand::RequestReturnToTitle);
                }
            }
            "story.advance" => {
                if self.vm.ui.video_playing {
                    self.pending_commands.push(UiCommand::SkipVideo);
                } else if self.vm.ui.screen == ActiveScreen::Dialogue {
                    if self.vm.ui.dialogue.hidden {
                        self.hidden_ui_gesture.reset();
                        self.pending_commands.push(UiCommand::ExitHiddenUi);
                    } else {
                        self.pending_commands.push(UiCommand::Advance);
                    }
                }
            }
            "story.rollback" => {
                if self.vm.ui.screen == ActiveScreen::Dialogue && !self.vm.ui.video_playing {
                    self.pending_commands.push(UiCommand::Rollback);
                }
            }
            "story.toggle_auto" => {
                if self.vm.ui.screen == ActiveScreen::Dialogue && !self.vm.ui.video_playing {
                    self.pending_commands.push(UiCommand::ToggleAuto);
                }
            }
            "story.toggle_skip" => {
                if self.vm.ui.screen == ActiveScreen::Dialogue && !self.vm.ui.video_playing {
                    self.pending_commands.push(UiCommand::ToggleSkip);
                }
            }
            "story.toggle_hide_ui" => {
                if self.vm.ui.screen == ActiveScreen::Dialogue {
                    self.hidden_ui_gesture.reset();
                    self.pending_commands.push(UiCommand::ToggleHideUi);
                } else if self.vm.ui.screen == ActiveScreen::Gallery
                    && self.vm.ui.gallery.viewer_kind.is_some()
                {
                    self.pending_commands.push(UiCommand::GalleryToggleViewerUi);
                }
            }
            "story.history" => {
                if self.vm.ui.in_game {
                    self.toggle_overlay_screen(ActiveScreen::History);
                }
            }
            "story.flowchart" => {
                if !self.vm.ui.flowchart.nodes.is_empty()
                    || !self.vm.ui.flowchart.chapters.is_empty()
                {
                    self.toggle_overlay_screen(ActiveScreen::Flowchart);
                }
            }
            "story.gallery" => self.toggle_overlay_screen(ActiveScreen::Gallery),
            "view.toggle_theme" => {
                self.pending_commands.push(UiCommand::ToggleMainMenuTheme);
            }
            _ => {}
        }
    }

    fn pump_vm_events(&mut self) {
        let events = self.vm.take_events();
        for ev in events {
            match ev {
                UiEvent::QuitRequested => {
                    self.vm.flush_persistent_settings();
                    self.vm.flush_persistent();
                    self.app_actions.push(AppAction::Quit);
                }
                UiEvent::ToggleFullscreen(fs) => {
                    self.app_actions.push(AppAction::SetFullscreen(fs));
                }
                UiEvent::SetAspectRatio(ratio) => {
                    self.app_actions.push(AppAction::SetAspectRatio(ratio));
                }
                UiEvent::RequestBackendSwitch(choice) => {
                    self.vm.flush_persistent_settings();
                    self.vm.flush_persistent();
                    self.app_actions.push(AppAction::RestartWithBackend {
                        choice,
                        settings_path: self.backend_settings_path.clone(),
                    });
                }
                UiEvent::PlayVideo { path, looping } => {
                    self.video_paused_by_occlusion = false;
                    self.vm.audio.clear_video_pcm();
                    let opts = VideoOpenOptions {
                        looping,
                        start_secs: 0.0,
                        playback_rate: 1.0,
                        muted: false,
                    };
                    if let Err(e) = self.video.open_with_options(&path, opts) {
                        eprintln!("[saki_runtime] 播放视频失败: {e}");
                        self.vm.on_video_ended();
                    }
                }
                UiEvent::PauseVideo => {
                    self.video_paused_by_occlusion = false;
                    self.video.pause();
                }
                UiEvent::ResumeVideo => {
                    self.video_paused_by_occlusion = false;
                    self.video.resume();
                }
                UiEvent::SeekVideo(secs) => {
                    self.video.seek(secs);
                    self.vm.audio.clear_video_pcm();
                }
                UiEvent::SetVideoLooping(looping) => {
                    self.video.set_looping(looping);
                }
                UiEvent::StopVideo => {
                    self.video_paused_by_occlusion = false;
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
                    self.cinematic_paused_by_occlusion = false;
                    let opts = VideoOpenOptions {
                        looping,
                        start_secs,
                        playback_rate,
                        muted: true,
                    };
                    match self.cinematic_video.open_with_options(&path, opts) {
                        Ok(()) => {
                            self.cinematic_active = true;
                            self.last_cinematic_nonce = nonce;
                        }
                        Err(e) => {
                            eprintln!("[saki_runtime] 播放后期视频滤镜失败 ({path}): {e}");
                            self.cinematic_active = false;
                        }
                    }
                }
                UiEvent::StopCinematicVideo => {
                    self.cinematic_paused_by_occlusion = false;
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
                    self.anime_video_paused_by_occlusion = false;
                    self.anime_video_keep = keep;
                    let opts = VideoOpenOptions {
                        looping,
                        start_secs: 0.0,
                        playback_rate: 1.0,
                        muted: true,
                    };
                    match self.anime_video.open_with_options(&path, opts) {
                        Ok(()) => {
                            self.anime_video_active = true;
                            self.last_anime_video_nonce = nonce;
                        }
                        Err(e) => {
                            eprintln!("[saki_runtime] 播放 anime 视频叠层失败 ({path}): {e}");
                            self.anime_video_active = false;
                        }
                    }
                }
                UiEvent::StopAnimeVideo => {
                    self.anime_video_paused_by_occlusion = false;
                    self.anime_video_keep = false;
                    self.anime_video.stop();
                    self.anime_video_active = false;
                }
            }
        }
    }
}

/// 计算游戏运行时的默认窗口纵横比锁定值（所有 SakiEngine2 游戏默认开启锁比例）。
///
/// 优先级：
/// 1. 若 `extended.settings.window_resize_mode` 显式设为 `"free"`，返回 `None` 解除比例锁；
/// 2. 若 `settings.aspect_ratio` 显式设为 `"free"` 或 `"auto"`，返回 `None` 解除比例锁；
/// 3. 否则解析 `settings.aspect_ratio`（如 `16:9` / `16:10` / `5:4` / 任意 `w:h`）；
/// 4. 若为空或无法解析，回退到项目逻辑画布比例（`virtual_canvas_size().0 / virtual_canvas_size().1`，默认 `16:9`）。
fn resolve_default_keep_window_aspect(vm: &GameVm) -> Option<f32> {
    let mode = vm
        .ui
        .extended
        .as_ref()
        .map(|ext| ext.settings.window_resize_mode.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("keep_aspect");
    if mode.eq_ignore_ascii_case("free") {
        return None;
    }
    let raw_aspect = vm.ui.settings.aspect_ratio.trim();
    if raw_aspect.eq_ignore_ascii_case("free") || raw_aspect.eq_ignore_ascii_case("auto") {
        return None;
    }
    if let Some(aspect) = parse_aspect_ratio_setting(raw_aspect) {
        return Some(aspect);
    }
    let (vw, vh) = vm.project_config.virtual_canvas_size();
    Some((vw / vh.max(1.0)).clamp(0.5, 4.0))
}

/// 按当前设置比例计算游戏运行时启动窗口初始逻辑尺寸（默认以 720p 为基准高度，严格匹配锁定比例且不低于最小尺寸 800×450）。
fn resolve_default_initial_window_size(vm: &GameVm) -> (u32, u32) {
    let Some(aspect) = resolve_default_keep_window_aspect(vm) else {
        return (1280, 720);
    };
    let mut h = 720.0_f32;
    let mut w = (h * aspect).round();
    if w < 800.0 {
        w = 800.0;
        h = (w / aspect).round();
    }
    if h < 450.0 {
        h = 450.0;
        w = (h * aspect).round();
    }
    (w.round().max(800.0) as u32, h.round().max(450.0) as u32)
}

impl AppController for RuntimeController {
    fn window_title(&self) -> String {
        format!("{} — {}", self.vm.ui.game_title, default_brand_name())
    }

    fn initial_size(&self) -> (u32, u32) {
        if let Some(p) = self.pixel_ui.as_ref() {
            p.initial_window_size(&self.vm)
        } else {
            resolve_default_initial_window_size(&self.vm)
        }
    }

    fn virtual_canvas_size(&self) -> (f32, f32) {
        if let Some(p) = self.pixel_ui.as_ref() {
            p.ui.logical_size()
        } else {
            self.vm.project_config.virtual_canvas_size()
        }
    }

    fn viewport_fit(&self) -> saki_renderer::ViewportFit {
        if self.pixel_ui.is_some() {
            saki_renderer::ViewportFit::Contain
        } else {
            saki_renderer::ViewportFit::Cover
        }
    }

    fn true_borderless_chrome(&self) -> bool {
        self.vm.project_config.borderless_chrome
    }

    fn hide_system_cursor(&self) -> bool {
        self.vm.project_config.custom_cursor
            && self.pixel_ui.as_ref().is_some_and(|p| !p.cursor_visible)
    }

    fn keep_window_aspect(&self) -> Option<f32> {
        if let Some(p) = self.pixel_ui.as_ref() {
            p.keep_window_aspect(&self.vm)
        } else {
            resolve_default_keep_window_aspect(&self.vm)
        }
    }

    fn content_top_inset_px_for_size(
        &self,
        inner_w_px: u32,
        inner_h_px: u32,
        scale_factor: f64,
    ) -> Option<f32> {
        self.pixel_ui.as_ref().and_then(|p| {
            p.content_top_inset_px_for_size(&self.vm, inner_w_px, inner_h_px, scale_factor)
        })
    }

    fn window_cutout_rects_px(
        &self,
        inner_w_px: u32,
        inner_h_px: u32,
        scale_factor: f64,
    ) -> Vec<[i32; 4]> {
        if self.vm.ui.settings.fullscreen || !self.vm.project_config.borderless_chrome {
            return Vec::new();
        }
        self.pixel_ui
            .as_ref()
            .map(|p| p.window_cutout_rects_px(&self.vm, inner_w_px, inner_h_px, scale_factor))
            .unwrap_or_default()
    }

    fn borderless_resize_exclusion_rect(&self) -> Option<[f32; 4]> {
        if let Some(p) = self.pixel_ui.as_ref() {
            Some(p.borderless_resize_exclusion_rect())
        } else {
            let (vw, _vh) = self.virtual_canvas_size();
            Some([(vw - 138.0).max(0.0), 0.0, 138.0, 32.0])
        }
    }

    fn on_close_requested(&mut self) -> bool {
        if let Some(p) = self.pixel_ui.as_mut() {
            p.ui.handle_close_requested(&self.vm.ui);
            return false;
        }
        true
    }

    fn on_window_resized_edge_cursor(&mut self, edge: Option<ResizeDirection>) {
        if let Some(p) = self.pixel_ui.as_mut() {
            p.on_window_resized_edge_cursor(edge);
        }
    }

    fn on_window_maximized_changed(&mut self, maximized: bool) {
        if let Some(p) = self.pixel_ui.as_mut() {
            p.is_maximized = maximized;
        }
    }

    fn on_window_fullscreen_changed(&mut self, fullscreen: bool) {
        // 静默同步真实窗口全屏态，绝不反向发射 SetFullscreen 造成回环
        self.vm.sync_window_fullscreen(fullscreen);
    }

    fn on_scale_factor_changed(&mut self, scale_factor: f64) {
        if let Some(p) = self.pixel_ui.as_mut() {
            p.on_scale_factor_changed(scale_factor, &self.vm);
        }
    }

    fn frame_rate_limit(&self) -> u32 {
        self.vm
            .ui
            .extended
            .as_ref()
            .map(|e| e.settings.frame_rate_limit)
            .unwrap_or(0)
    }

    fn on_occluded_changed(&mut self, occluded: bool) {
        self.window_occluded = occluded;
        if occluded {
            if matches!(
                self.video.status(),
                VideoStatus::Playing | VideoStatus::Opening
            ) {
                self.video.pause();
                self.video_paused_by_occlusion = true;
            }
            if matches!(
                self.cinematic_video.status(),
                VideoStatus::Playing | VideoStatus::Opening
            ) {
                self.cinematic_video.pause();
                self.cinematic_paused_by_occlusion = true;
            }
            if matches!(
                self.anime_video.status(),
                VideoStatus::Playing | VideoStatus::Opening
            ) {
                self.anime_video.pause();
                self.anime_video_paused_by_occlusion = true;
            }
            if let Some(p) = self.pixel_ui.as_mut() {
                p.on_occluded_changed(true);
            }
        } else {
            if self.video_paused_by_occlusion {
                self.video_paused_by_occlusion = false;
                self.video.resume();
            }
            if self.cinematic_paused_by_occlusion {
                self.cinematic_paused_by_occlusion = false;
                if self.cinematic_active {
                    self.cinematic_video.resume();
                }
            }
            if self.anime_video_paused_by_occlusion {
                self.anime_video_paused_by_occlusion = false;
                if self.anime_video_active {
                    self.anime_video.resume();
                }
            }
            if let Some(p) = self.pixel_ui.as_mut() {
                p.on_occluded_changed(false);
            }
        }
    }

    fn menu_bar(&self) -> Option<AppMenuBar> {
        if self.pixel_ui.is_some() {
            None
        } else {
            Some(self.build_game_menu_bar())
        }
    }

    fn on_menu_action(&mut self, action_id: &str) {
        self.handle_menu_action(action_id);
    }

    fn app_id(&self) -> Option<String> {
        let name = self.vm.project_meta.name.trim();
        if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        }
    }

    fn window_icon(&self) -> Option<(u32, u32, Vec<u8>)> {
        load_runtime_window_icon(&self.vm, &self.dev_project_root, &self.dev_project_meta)
    }

    fn app_icon_bytes(&self) -> Option<Vec<u8>> {
        load_runtime_icon_bytes(&self.vm, &self.dev_project_root, &self.dev_project_meta)
    }

    fn preferred_backend(&self) -> GraphicsBackendChoice {
        self.preferred_backend
    }

    fn backend_settings_path(&self) -> Option<PathBuf> {
        Some(self.backend_settings_path.clone())
    }

    fn on_supported_backends(
        &mut self,
        supported: &[GraphicsBackendChoice],
        selected: GraphicsBackendChoice,
    ) {
        self.vm.ui.settings.supported_backends = supported.to_vec();
        self.vm.ui.settings.graphics_backend = selected;
    }

    fn wants_pointer_cursor(&self) -> bool {
        if self.devtools_enabled && self.devtools_state.open && self.devtools_ui.is_hovered() {
            return true;
        }
        if self.vm.ui.is_splash_blocking() {
            return false;
        }
        self.ui.as_ref().is_some_and(|ui| ui.has_hovered_target())
    }

    fn native_cursor_image(&self, id: CustomCursorId) -> Option<NativeCursorImage> {
        self.pixel_ui
            .as_ref()
            .and_then(|p| p.native_cursor_image(id))
    }

    fn desired_cursor(&self, resize_dir: Option<ResizeDirection>) -> AppCursor {
        if self.devtools_enabled && self.devtools_state.open && self.devtools_ui.is_hovered() {
            return AppCursor::System(CursorIcon::Pointer);
        }
        if let Some(p) = self.pixel_ui.as_ref() {
            return p.desired_cursor(self.vm.project_config.custom_cursor, resize_dir);
        }
        let icon = resize_dir.map(resize_dir_cursor_icon).unwrap_or_else(|| {
            if self.wants_pointer_cursor() {
                CursorIcon::Pointer
            } else {
                CursorIcon::Default
            }
        });
        AppCursor::System(icon)
    }

    fn on_ready(&mut self, active_backend_name: &str, renderer: &mut SakiRenderer) {
        self.vm.ui.settings.active_backend_name = active_backend_name.to_string();
        if let Some(p) = self.pixel_ui.as_mut() {
            p.configure_renderer(&mut self.vm, renderer);
            if self.skip_splash || self.auto_start || self.initial_screen.is_some() {
                p.ui.dismiss_loading_for_test();
                self.vm.set_external_loading_blocking(false);
            }
        }
        if self.skip_splash || self.auto_start || self.initial_screen.is_some() {
            self.vm.dismiss_splash();
        } else if let Some(logo_path) = self.vm.ui.splash.as_ref().map(|s| s.logo_path.clone()) {
            // 首帧即同步就绪开场工作室 Logo 纹理，确保 700ms 淡入丝滑无延迟跳变
            renderer.ensure_asset_texture(self.vm.assets.as_ref(), &logo_path);
        }

        if self.auto_start {
            self.vm.start_new_game();
            // 跳过开场 Fade(1,1,1) (3.0s) + pause (5.0s) + 默认 scene fade (1.0s) 进入首句对白或推进指定句数
            for _ in 0..98 {
                self.vm.tick(0.1);
            }
            for _ in 0..self.auto_advance_steps {
                self.vm.dispatch(UiCommand::Advance, None);
                self.vm.dispatch(UiCommand::Advance, None);
            }
            let upcoming = self.vm.upcoming_scene_asset_paths(16);
            let store: Arc<dyn saki_assets::AssetStore> = self.vm.assets.clone();
            renderer.prefetch_asset_textures(store, upcoming);
        }
        if let Some(scr) = self.initial_screen {
            self.vm.dispatch(UiCommand::OpenScreen(scr), None);
        }
        // 在确定最终落点页面后再按需预热当前活跃界面可见分支的皮肤（跳过隐藏主题与未进入页面的 2x 大皮肤）
        if self.pixel_ui.is_none() {
            if let Some(ui) = self.ui.as_mut() {
                ui.warm_screen_textures(self.vm.ui.screen.as_str(), Some(&self.vm.ui), renderer);
            }
        }
        self.pump_vm_events();
    }

    fn tick_and_render(
        &mut self,
        dt: f32,
        renderer: &mut SakiRenderer,
        target_view: &wgpu::TextureView,
        target_size: (u32, u32),
    ) {
        self.hidden_ui_gesture.tick(dt);
        if !self.vm.ui.dialogue.hidden || self.vm.ui.screen != ActiveScreen::Dialogue {
            self.hidden_ui_gesture.reset();
        }
        if self.pixel_ui.is_none() {
            if let Some(ui) = self.ui.as_mut() {
                ui.check_hot_reload(renderer);
            }
        }

        // 开发模式全资产文件监听热重载（150ms 防抖）
        if !self.standalone_mode {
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
                                self.devtools_state.sync_from_vm(&self.vm);
                                let msg = format!(
                                    "热重载剧本成功（{} 个文件，{}）",
                                    rep.reloaded_files, rep.matched_by
                                );
                                self.devtools_state.push_log(msg.clone());
                                self.vm.show_toast(&msg);
                            }
                            Err(e) => {
                                let msg = format!("剧本热重载语法错误: {e}");
                                self.devtools_state.push_log(msg.clone());
                                self.vm.show_toast(&msg);
                            }
                        }
                    }
                    AssetChange::ImageChanged(rel) => {
                        renderer.invalidate_asset_texture(&rel);
                        let msg = format!("图片已热更新: {rel}");
                        self.devtools_state.push_log(msg.clone());
                        self.vm.show_toast(&msg);
                    }
                    AssetChange::AudioChanged(rel) => {
                        self.vm.audio.invalidate_cache(&rel);
                        let msg = format!("音频缓存已热更新: {rel}");
                        self.devtools_state.push_log(msg.clone());
                        self.vm.show_toast(&msg);
                    }
                    AssetChange::UiSrcChanged(_) => {
                        if self.pixel_ui.is_some() {
                            continue;
                        }
                        use std::sync::atomic::Ordering;
                        if !self.ui_rebaking.swap(true, Ordering::AcqRel) {
                            let flag = Arc::clone(&self.ui_rebaking);
                            let root = self.dev_project_root.clone();
                            let meta = self.dev_project_meta.clone();
                            self.devtools_state.push_log("检测到 ui_src/ 变更，后台增量烘焙中...");
                            std::thread::spawn(move || {
                                if let Err(e) = ensure_ui_compiled_and_baked(&root, &meta) {
                                    eprintln!("[saki_runtime] UI 热烘焙失败: {e}");
                                }
                                flag.store(false, Ordering::Release);
                            });
                        }
                    }
                }
            }
        }

        // 消费调试浮窗动作
        let dev_actions = std::mem::take(&mut self.pending_dev_actions);
        let mut applied_dev_action = false;
        for act in dev_actions {
            match act {
                DevToolsAction::CopySnippet(ref snippet) => match copy_to_clipboard(snippet) {
                    Ok(_) => {
                        let ext = if self.devtools_state.script_syntax_sks {
                            ".sks"
                        } else {
                            ".rpy"
                        };
                        self.devtools_state
                            .push_log(format!("已复制 {ext} 指令: {snippet}"));
                        self.vm.show_toast(&format!("已复制 {ext} 指令到剪贴板"));
                    }
                    Err(e) => {
                        self.devtools_state.push_log(format!("复制失败: {e}"));
                    }
                },
                DevToolsAction::HotReload => {
                    renderer.invalidate_file_textures();
                    if let Some(msg) =
                        apply_devtools_action(&act, &mut self.vm, &mut self.devtools_state)
                    {
                        self.vm.show_toast(&msg);
                    }
                    applied_dev_action = true;
                }
                DevToolsAction::OpenPoseEditor { .. }
                | DevToolsAction::OpenAnimationEditor { .. } => {
                    self.vm.show_toast("站位与动画可视化编辑器仅在 Studio 工作台可用");
                }
                other => {
                    if let Some(msg) =
                        apply_devtools_action(&other, &mut self.vm, &mut self.devtools_state)
                    {
                        self.vm.show_toast(&msg);
                    }
                    applied_dev_action = true;
                }
            }
        }
        if applied_dev_action {
            self.pump_vm_events();
            self.devtools_state.sync_stage_from_vm(&self.vm);
        }

        // 先合并像素 UI 输入阶段（PointerDown / CursorMoved / KeyDown 等）堆积的 VM 命令，
        // 在本帧渲染前即完成 vm.dispatch，彻底消除滑块拖动 1 帧视觉滞后。
        if let Some(p) = self.pixel_ui.as_mut() {
            let input_cmds = p.drain_pending_vm_commands();
            if !input_cmds.is_empty() {
                self.pending_commands.extend(input_cmds);
            }
        }

        // 消费 UI 交互命令（存档前抓取 640x360 16:9 高清游戏场景缩略图）
        let queued = std::mem::take(&mut self.pending_commands);
        for cmd in queued {
            let need_shot = matches!(cmd, UiCommand::SaveSlot(_) | UiCommand::QuickSave)
                || (matches!(cmd, UiCommand::ClickSaveSlot(_))
                    && self.vm.ui.screen == ActiveScreen::Save)
                || (matches!(cmd, UiCommand::ConfirmAccept)
                    && self.vm.ui.confirm.as_ref().is_some_and(|c| {
                        c.confirm_action.starts_with("save_slot:")
                            || c.confirm_action.starts_with("click_save_slot:")
                    }));
            let shot = if need_shot {
                if let Some(p) = self.pixel_ui.as_mut() {
                    p.capture_save_thumbnail(&self.vm, renderer)
                } else {
                    renderer
                        .render_offscreen_png(
                            640,
                            360,
                            Some(&self.vm.scene),
                            Some(self.vm.assets.as_ref()),
                            &[],
                        )
                        .ok()
                }
            } else {
                None
            };
            self.vm.dispatch(cmd, shot.as_deref());
        }
        self.pump_vm_events();

        // 推进主 liberika 视频帧与伴音 PCM（剧情 OP/ED 或鉴赏档案影片室）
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
            let video_status = self.video.status();
            let video_finished = matches!(video_status, VideoStatus::Ended)
                || (matches!(video_status, VideoStatus::Error) && !self.window_occluded);
            if video_finished {
                if !gallery_film_open {
                    self.video.stop();
                    self.vm.audio.clear_video_pcm();
                    renderer.clear_video_frame();
                }
                self.vm.on_video_ended();
            }
        }

        // 推进第二路静音 liberika 后期叠层视频滤镜帧
        if self.cinematic_active {
            if self.vm.scene.cinematic_video.is_none() {
                self.cinematic_paused_by_occlusion = false;
                self.cinematic_video.stop();
                self.cinematic_active = false;
                renderer.clear_cinematic_video_frame();
            } else {
                if let Some(frame) = self.cinematic_video.poll_video_frame() {
                    renderer.upload_cinematic_video_frame(&frame);
                    self.cinematic_video.recycle_video_frame(frame);
                }
                let _ = self.cinematic_video.poll_audio_chunks();
            }
        } else if self.vm.scene.cinematic_video.is_none() {
            renderer.clear_cinematic_video_frame();
        }

        // 推进 SKS `anime` 独立静音视频叠层帧（线性亮度自遮罩，单帧 NV12 原地复写）
        let wants_anime_video = self
            .vm
            .scene
            .anime_overlay
            .as_ref()
            .is_some_and(|a| a.is_video && !a.finished);
        if self.anime_video_active {
            if !wants_anime_video {
                self.anime_video_paused_by_occlusion = false;
                self.anime_video_keep = false;
                self.anime_video.stop();
                self.anime_video_active = false;
                renderer.clear_anime_video_frame();
            } else {
                if let Some(frame) = self.anime_video.poll_video_frame() {
                    renderer.upload_anime_video_frame(&frame);
                    self.anime_video.recycle_video_frame(frame);
                }
                let _ = self.anime_video.poll_audio_chunks();
                if matches!(
                    self.anime_video.status(),
                    VideoStatus::Ended | VideoStatus::Error
                ) && !self.anime_video_keep
                {
                    self.anime_video.stop();
                    self.anime_video_active = false;
                    renderer.clear_anime_video_frame();
                }
            }
        } else if !wants_anime_video {
            renderer.clear_anime_video_frame();
        }

        self.vm.tick(dt);
        self.pump_vm_events();
        self.sync_hold_skip();
        if self.pixel_ui.is_none() {
            self.sync_native_menu_states();
        }

        // 仅在游戏剧情进行时做小窗口前瞻预解码（最多 3 张），避免主菜单/大窗口预读把显存撑爆
        if self.vm.ui.in_game {
            let prefetch_key = (self.vm.ui.in_game, self.vm.current_pc());
            if self.last_prefetched_pc != Some(prefetch_key) {
                self.last_prefetched_pc = Some(prefetch_key);
                let upcoming = self.vm.upcoming_scene_asset_paths(16);
                let store: Arc<dyn saki_assets::AssetStore> = self.vm.assets.clone();
                renderer.prefetch_asset_textures(store, upcoming);
            }
        }

        if let Some(p) = self.pixel_ui.as_mut() {
            let mut pixel_out = p.build_and_sync_frame(
                dt,
                target_size,
                &mut self.vm,
                renderer,
                &mut self.pending_commands,
                &mut self.app_actions,
            );
            if self.devtools_enabled && self.devtools_state.open {
                self.devtools_state.sync_stage_from_vm(&self.vm);
                let vt = renderer.current_viewport_transform(target_size.0, target_size.1);
                let pixel_scale = [vt.scale_x, vt.scale_y];
                let overlay_cmds = render_ingame_overlay(
                    &mut self.devtools_ui,
                    &mut self.devtools_state,
                    &self.vm,
                    &mut p.ui.text,
                    pixel_scale,
                );
                p.flush_text_uploads(renderer);
                pixel_out.commands.extend(overlay_cmds);
            }
            renderer.render_frame(
                target_view,
                target_size,
                Some(&self.vm.scene),
                Some(self.vm.assets.as_ref()),
                self.vm.ui.video_playing,
                &pixel_out.commands,
            );
            self.pump_vm_events();
        } else {
            renderer.clear_stage_chrome_commands();
            let _ = self.ensure_native_ui();
            let ui = self.ui.as_mut().expect("NativeUiRuntime initialized");
            let mut frame_out =
                ui.build_frame(dt, target_size, &self.vm.ui, &self.custom_ui, renderer);
            if self.devtools_enabled && self.devtools_state.open {
                self.devtools_state.sync_stage_from_vm(&self.vm);
                let vt = renderer.current_viewport_transform(target_size.0, target_size.1);
                let pixel_scale = [vt.scale_x, vt.scale_y];
                let overlay_cmds = render_ingame_overlay(
                    &mut self.devtools_ui,
                    &mut self.devtools_state,
                    &self.vm,
                    &mut ui.text,
                    pixel_scale,
                );
                for up in ui.text.take_uploads() {
                    renderer.update_glyph_atlas_region(up.x, up.y, up.w, up.h, &up.rgba);
                }
                frame_out.draw_commands.extend(overlay_cmds);
            }
            renderer.render_frame(
                target_view,
                target_size,
                Some(&self.vm.scene),
                Some(self.vm.assets.as_ref()),
                self.vm.ui.video_playing,
                &frame_out.draw_commands,
            );
        }
    }

    fn on_pointer_move(&mut self, vx: f32, vy: f32) {
        self.pointer_pos = [vx, vy];
        if self.devtools_enabled && self.devtools_state.open {
            self.devtools_ui.on_pointer_move(vx, vy);
            if self.devtools_ui.contains_point(vx, vy) {
                if let Some(p) = self.pixel_ui.as_mut() {
                    p.cursor_visible = true;
                }
                return;
            }
        }
        if let Some(p) = self.pixel_ui.as_mut() {
            // 与 renderer.virtual_canvas_size() / vm.scene 保持唯一真相的当前动态逻辑画布尺寸
            let (vw, vh) = p.ui.logical_size();
            let nx = ((vx / vw.max(1.0)) * 2.0 - 1.0).clamp(-1.0, 1.0);
            let ny = ((vy / vh.max(1.0)) * 2.0 - 1.0).clamp(-1.0, 1.0);
            self.vm.scene.set_mouse_position(nx, ny);
            p.on_pointer_move([vx, vy], &self.vm);
            return;
        }
        if self.vm.ui.is_splash_blocking() {
            return;
        }
        let nx = ((vx / VIRTUAL_WIDTH) * 2.0 - 1.0).clamp(-1.0, 1.0);
        let ny = ((vy / VIRTUAL_HEIGHT) * 2.0 - 1.0).clamp(-1.0, 1.0);
        self.vm.scene.set_mouse_position(nx, ny);
        if self.vm.ui.screen == ActiveScreen::Dialogue
            && self.vm.ui.dialogue.hidden
            && self.hidden_ui_gesture.is_pointer_down()
        {
            if let HiddenUiGestureAction::Pan { dx, dy } =
                self.hidden_ui_gesture.on_pointer_move([vx, vy])
            {
                self.vm.handle_hidden_ui_drag(dx, dy);
            }
            return;
        }
        if self.gallery_dragging && self.vm.ui.screen == ActiveScreen::Gallery {
            let dx = vx - self.gallery_last_ptr[0];
            let dy = vy - self.gallery_last_ptr[1];
            self.gallery_last_ptr = [vx, vy];
            self.pending_commands.push(UiCommand::GalleryPanCamera(dx, dy));
        }
        if self.flowchart_dragging && self.vm.ui.screen == ActiveScreen::Flowchart {
            let dx = vx - self.flowchart_last_ptr[0];
            let dy = vy - self.flowchart_last_ptr[1];
            self.flowchart_last_ptr = [vx, vy];
            if let Some(ui) = self.ui.as_mut() {
                ui.pan_flowchart(dx, dy);
            }
        }
        if let Some(ui) = self.ui.as_mut() {
            ui.on_pointer_move(vx, vy, &mut self.pending_commands);
        }
        self.flush_ui_sounds();
    }

    fn on_pointer_down(&mut self, vx: f32, vy: f32, button: PointerButton) {
        self.pointer_pos = [vx, vy];
        if self.devtools_enabled && self.devtools_state.open && button == PointerButton::Left {
            let (consumed, actions) =
                self.devtools_ui
                    .on_pointer_down(vx, vy, &mut self.devtools_state);
            if !actions.is_empty() {
                self.pending_dev_actions.extend(actions);
            }
            if consumed {
                return;
            }
        }
        if let Some(p) = self.pixel_ui.as_mut() {
            if matches!(button, PointerButton::Left | PointerButton::Right) {
                p.on_pointer_down([vx, vy], button == PointerButton::Right, &self.vm);
            }
            return;
        }
        if self.vm.ui.is_splash_blocking() {
            // 开场 Logo：400ms 内左键双击跳过（300ms 快速淡出），单击不跳过且拦截穿透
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
                if self.vm.ui.screen == ActiveScreen::Dialogue
                    && self.vm.ui.dialogue.hidden
                    && self.vm.ui.confirm.is_none()
                    && !self.vm.ui.video_playing
                {
                    self.vm.cancel_hidden_ui_fling();
                    self.hidden_ui_gesture.on_pointer_down([vx, vy]);
                    return;
                }
                let consumed = self
                    .ui
                    .as_mut()
                    .is_some_and(|ui| ui.on_pointer_down(vx, vy, &mut self.pending_commands));
                self.flush_ui_sounds();
                if !consumed && self.vm.ui.screen == ActiveScreen::Dialogue {
                    self.pending_commands.push(UiCommand::Advance);
                } else if !consumed && self.vm.ui.video_playing {
                    self.pending_commands.push(UiCommand::SkipVideo);
                } else if !consumed
                    && self.vm.ui.screen == ActiveScreen::Gallery
                    && self
                        .ui
                        .as_ref()
                        .is_some_and(|ui| ui.is_pointer_in_gallery_stage(vx, vy))
                {
                    let now = Instant::now();
                    let is_dbl = self
                        .last_stage_click
                        .is_some_and(|prev| now.duration_since(prev).as_millis() <= 320);
                    self.last_stage_click = Some(now);
                    if is_dbl {
                        self.pending_commands.push(UiCommand::GalleryResetCamera);
                        self.gallery_dragging = false;
                    } else {
                        self.gallery_dragging = true;
                        self.gallery_last_ptr = [vx, vy];
                    }
                } else if !consumed
                    && self.vm.ui.screen == ActiveScreen::Flowchart
                    && self
                        .ui
                        .as_ref()
                        .is_some_and(|ui| ui.is_pointer_in_flowchart_canvas(vx, vy))
                {
                    let now = Instant::now();
                    let is_dbl = self
                        .last_flowchart_click
                        .is_some_and(|prev| now.duration_since(prev).as_millis() <= 320);
                    self.last_flowchart_click = Some(now);
                    if is_dbl {
                        if let Some(ui) = self.ui.as_mut() {
                            ui.reset_flowchart_view();
                        }
                        self.flowchart_dragging = false;
                    } else {
                        self.flowchart_dragging = true;
                        self.flowchart_last_ptr = [vx, vy];
                    }
                }
            }
            PointerButton::Right => {
                if self.ui.as_mut().is_some_and(|ui| ui.close_open_dropdown()) {
                    return;
                }
                if self.vm.ui.confirm.is_some() {
                    self.vm.play_ui_sound(saki_vm::UiSoundKind::Cancel);
                    self.pending_commands.push(UiCommand::ConfirmCancel);
                } else if self.vm.ui.screen == ActiveScreen::Gallery
                    && self.vm.ui.gallery.viewer_kind.is_some()
                {
                    self.pending_commands.push(UiCommand::GalleryToggleViewerUi);
                } else if self.vm.ui.screen == ActiveScreen::Dialogue {
                    self.hidden_ui_gesture.reset();
                    if self.vm.ui.dialogue.hidden {
                        self.pending_commands.push(UiCommand::ExitHiddenUi);
                    } else {
                        self.pending_commands.push(UiCommand::ToggleHideUi);
                    }
                } else if self.vm.ui.screen != ActiveScreen::MainMenu {
                    self.vm.play_ui_sound(saki_vm::UiSoundKind::Cancel);
                    self.pending_commands.push(UiCommand::CloseOverlay);
                }
            }
            PointerButton::Middle => {}
        }
    }

    fn on_pointer_up(&mut self, vx: f32, vy: f32, button: PointerButton) {
        self.pointer_pos = [vx, vy];
        if let Some(p) = self.pixel_ui.as_mut() {
            if button == PointerButton::Left {
                p.on_pointer_up([vx, vy], &mut self.vm);
            }
            return;
        }
        if self.vm.ui.is_splash_blocking() {
            return;
        }
        if button == PointerButton::Left {
            if self.hidden_ui_gesture.is_pointer_down() {
                match self.hidden_ui_gesture.on_pointer_up([vx, vy]) {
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
            self.gallery_dragging = false;
            self.flowchart_dragging = false;
            if let Some(ui) = self.ui.as_mut() {
                ui.on_pointer_up(vx, vy, &self.vm.ui, &mut self.pending_commands);
            }
            self.flush_ui_sounds();
            self.vm.flush_persistent_settings();
        }
    }

    fn on_scroll(&mut self, delta_y: f32) {
        if self.devtools_enabled
            && self.devtools_state.open
            && self.devtools_ui.on_scroll(delta_y, &mut self.devtools_state)
        {
            return;
        }
        if let Some(p) = self.pixel_ui.as_mut() {
            p.ui.handle_scroll(delta_y, &self.vm.ui);
            return;
        }
        if self.vm.ui.is_splash_blocking() {
            return;
        }
        if self.vm.ui.screen == ActiveScreen::Dialogue
            && self.vm.ui.confirm.is_none()
            && !self.vm.ui.video_playing
            && self.vm.ui.dialogue.hidden
        {
            self.vm
                .handle_hidden_ui_scroll(self.pointer_pos[0], self.pointer_pos[1], delta_y);
            return;
        }
        if self.vm.ui.screen == ActiveScreen::Dialogue
            && self.vm.ui.confirm.is_none()
            && !self.vm.ui.video_playing
            && !self.vm.ui.dialogue.hidden
        {
            // winit 滚轮约定：delta_y > 0 为滚轮向上（回退/打开观看记录），delta_y < 0 为滚轮向下（推进剧情），
            // 与原版 Flutter MouseWheelHandler（dy < 0 回退 / dy > 0 推进）及键盘上下键方向一致。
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
        } else if self.vm.ui.screen == ActiveScreen::Gallery
            && self
                .ui
                .as_ref()
                .is_some_and(|ui| ui.is_pointer_in_gallery_stage(self.pointer_pos[0], self.pointer_pos[1]))
        {
            self.pending_commands
                .push(UiCommand::GalleryZoomCamera(delta_y * 0.14));
        } else if self.vm.ui.screen == ActiveScreen::Flowchart
            && self
                .ui
                .as_ref()
                .is_some_and(|ui| ui.is_pointer_in_flowchart_canvas(self.pointer_pos[0], self.pointer_pos[1]))
        {
            if let Some(ui) = self.ui.as_mut() {
                ui.zoom_flowchart(delta_y * 0.14, self.pointer_pos);
            }
        } else if let Some(ui) = self.ui.as_mut() {
            ui.on_scroll(delta_y);
        }
    }

    fn on_pinch(&mut self, vx: f32, vy: f32, scale_factor: f32, pan_dx: f32, pan_dy: f32) {
        self.pointer_pos = [vx, vy];
        if self.devtools_enabled && self.devtools_state.open {
            return;
        }
        if let Some(p) = self.pixel_ui.as_mut() {
            p.on_pinch([vx, vy], scale_factor, [pan_dx, pan_dy], &self.vm);
            return;
        }
        if self.vm.ui.is_splash_blocking() {
            return;
        }
        if self.vm.ui.screen == ActiveScreen::Dialogue
            && self.vm.ui.confirm.is_none()
            && !self.vm.ui.video_playing
            && self.vm.ui.dialogue.hidden
        {
            self.hidden_ui_gesture.reset();
            self.vm
                .handle_hidden_ui_pinch(vx, vy, scale_factor, pan_dx, pan_dy);
        }
    }

    fn on_pointer_cancel(&mut self) {
        self.hidden_ui_gesture.reset();
        self.gallery_dragging = false;
        self.flowchart_dragging = false;
        if let Some(p) = self.pixel_ui.as_mut() {
            p.on_pointer_cancel();
        }
        if let Some(ui) = self.ui.as_mut() {
            ui.cancel_drag();
        }
    }

    fn on_modifiers_changed(&mut self, modifiers: AppModifiers) {
        let ctrl_newly_pressed = modifiers.ctrl && !self.ctrl_held;
        self.ctrl_held = modifiers.ctrl;
        self.super_held = modifiers.super_key;
        if let Some(p) = self.pixel_ui.as_mut() {
            p.shift_held = modifiers.shift;
        }
        self.sync_hold_skip();
        if ctrl_newly_pressed
            && self.pixel_ui.is_none()
            && !self.vm.ui.is_splash_blocking()
            && self.vm.ui.confirm.is_none()
            && self.vm.ui.screen == ActiveScreen::Settings
            && self.vm.ui.settings.settings_tab == "controls"
        {
            if let Some(ui) = self.ui.as_mut() {
                if ui.on_key_press("ControlLeft", &self.vm.ui) {
                    self.flush_ui_sounds();
                }
            }
        }
    }

    fn on_cursor_in_window_changed(&mut self, in_window: bool) {
        if let Some(p) = self.pixel_ui.as_mut() {
            p.on_cursor_in_window_changed(in_window);
        }
    }

    fn on_focus_changed(&mut self, focused: bool) {
        if let Some(p) = self.pixel_ui.as_mut() {
            p.on_focus_changed(focused);
        }
        if !focused {
            self.ctrl_held = false;
            self.super_held = false;
            self.gallery_dragging = false;
            self.flowchart_dragging = false;
            self.hidden_ui_gesture.reset();
            if let Some(ui) = self.ui.as_mut() {
                ui.cancel_drag();
            }
            self.vm.flush_persistent_settings();
            self.sync_hold_skip();
        }
    }

    fn on_key(&mut self, key: AppKey, pressed: bool, modifiers: AppModifiers) {
        match key {
            AppKey::Control => {
                let newly_pressed = pressed && !self.ctrl_held;
                self.ctrl_held = pressed;
                self.sync_hold_skip();
                if newly_pressed
                    && self.pixel_ui.is_none()
                    && !self.vm.ui.is_splash_blocking()
                    && self.vm.ui.confirm.is_none()
                    && self.vm.ui.screen == ActiveScreen::Settings
                    && self.vm.ui.settings.settings_tab == "controls"
                {
                    if let Some(ui) = self.ui.as_mut() {
                        if ui.on_key_press("ControlLeft", &self.vm.ui) {
                            self.flush_ui_sounds();
                        }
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

        if !pressed {
            return;
        }
        // F12 / Shift+D 开关游戏内调试抽屉，Shift+R 触发热重载
        if self.devtools_enabled {
            let toggle_drawer = matches!(key, AppKey::F12)
                || (modifiers.shift
                    && !modifiers.ctrl
                    && !modifiers.super_key
                    && matches!(&key, AppKey::Char(c) if c.eq_ignore_ascii_case("d")));
            if toggle_drawer && !self.devtools_state.var_input_focused {
                self.devtools_state.open = !self.devtools_state.open;
                if self.devtools_state.open {
                    self.devtools_state.sync_from_vm(&self.vm);
                }
                return;
            }
            if modifiers.shift
                && !modifiers.ctrl
                && !modifiers.super_key
                && matches!(&key, AppKey::Char(c) if c.eq_ignore_ascii_case("r"))
                && !self.devtools_state.var_input_focused
                && !self.devtools_state.pose_search_focused
                && !self.devtools_state.anim_search_focused
                && !self.devtools_state.sound_search_focused
            {
                self.pending_dev_actions.push(DevToolsAction::HotReload);
                return;
            }
            if self.devtools_state.open
                && (self.devtools_state.var_input_focused
                    || self.devtools_state.pose_search_focused
                    || self.devtools_state.anim_search_focused
                    || self.devtools_state.sound_search_focused)
            {
                match key {
                    AppKey::Backspace => {
                        self.devtools_ui.on_backspace(&mut self.devtools_state);
                        return;
                    }
                    AppKey::Enter => {
                        if let Some(act) = self.devtools_ui.on_enter(&mut self.devtools_state) {
                            self.pending_dev_actions.push(act);
                        }
                        return;
                    }
                    AppKey::Escape => {
                        self.devtools_state.var_input_focused = false;
                        let acts = self.devtools_ui.on_escape(&mut self.devtools_state);
                        self.pending_dev_actions.extend(acts);
                        return;
                    }
                    _ => return,
                }
            }
        }
        if let Some(p) = self.pixel_ui.as_mut() {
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
                AppKey::F11 => {
                    let next = !self.vm.ui.settings.fullscreen;
                    self.pending_commands.push(UiCommand::SetFullscreen(next));
                }
                _ => {
                    if let Some(key_str) = app_key_to_pixel_ui_str(&key) {
                        p.ui.handle_key_down(
                            key_str,
                            shift,
                            &self.vm.ui,
                            self.devtools_enabled,
                        );
                    }
                }
            }
            return;
        }
        let has_cmd_mod = modifiers.ctrl || modifiers.super_key || modifiers.alt;
        if self.vm.ui.is_splash_blocking() {
            if matches!(key, AppKey::F11) {
                let next = !self.vm.ui.settings.fullscreen;
                self.pending_commands.push(UiCommand::SetFullscreen(next));
            }
            return;
        }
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
                if let Some(ui) = self.ui.as_mut() {
                    if ui.on_key_press(key_name, &self.vm.ui) {
                        self.flush_ui_sounds();
                        return;
                    }
                }
            }
        }
        match key {
            AppKey::Space | AppKey::Enter if !has_cmd_mod => {
                if self.vm.ui.video_playing {
                    self.pending_commands.push(UiCommand::SkipVideo);
                } else if self.vm.ui.confirm.is_some() {
                    self.vm.play_ui_sound(saki_vm::UiSoundKind::Confirm);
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
                            self.pending_commands.push(UiCommand::GalleryCgDiffDelta(-1))
                        }
                        Some("portrait") => {
                            self.pending_commands.push(UiCommand::GalleryStepExpression(-1))
                        }
                        Some("film") => {
                            let dur = self.vm.ui.gallery.film_duration.max(1.0);
                            let next = ((self.vm.ui.gallery.film_position - 5.0) / dur).clamp(0.0, 1.0);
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
                            self.pending_commands.push(UiCommand::GalleryCgDiffDelta(1))
                        }
                        Some("portrait") => {
                            self.pending_commands.push(UiCommand::GalleryStepExpression(1))
                        }
                        Some("film") => {
                            let dur = self.vm.ui.gallery.film_duration.max(1.0);
                            let next = ((self.vm.ui.gallery.film_position + 5.0) / dur).clamp(0.0, 1.0);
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
                } else if let Some(ui) = self.ui.as_mut() {
                    ui.on_scroll_first(-2.5);
                }
            }
            AppKey::Up if !has_cmd_mod => {
                if self.vm.ui.confirm.is_some() || self.vm.ui.video_playing {
                    return;
                }
                if self.vm.ui.screen == ActiveScreen::Dialogue {
                    if self.vm.ui.settings.mouse_wheel_mode == "rollback" {
                        self.pending_commands.push(UiCommand::Rollback);
                    } else {
                        self.pending_commands
                            .push(UiCommand::OpenScreen(ActiveScreen::History));
                    }
                } else if let Some(ui) = self.ui.as_mut() {
                    ui.on_scroll_first(2.5);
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
                if self.ui.as_mut().is_some_and(|ui| ui.close_open_dropdown()) {
                    return;
                }
                if self.vm.ui.video_playing {
                    self.pending_commands.push(UiCommand::SkipVideo);
                } else if self.vm.ui.confirm.is_some() {
                    self.vm.play_ui_sound(saki_vm::UiSoundKind::Cancel);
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
                    self.vm.play_ui_sound(saki_vm::UiSoundKind::Cancel);
                    self.pending_commands.push(UiCommand::CloseOverlay);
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
            AppKey::F5 => {
                if self.vm.ui.in_game {
                    self.pending_commands.push(UiCommand::QuickSave);
                }
            }
            AppKey::F9 => {
                self.pending_commands.push(UiCommand::QuickLoad);
            }
            AppKey::F11 => {
                let next = !self.vm.ui.settings.fullscreen;
                self.pending_commands.push(UiCommand::SetFullscreen(next));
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
        }
    }

    fn on_text_commit(&mut self, text: &str) {
        if self.devtools_enabled
            && self.devtools_state.open
            && self.devtools_ui.on_text_commit(text, &mut self.devtools_state)
        {
            return;
        }
        if let Some(ui) = self.ui.as_mut() {
            let _ = ui.on_text_input(text, &mut self.custom_ui);
        }
    }

    fn on_ime_preedit(&mut self, text: &str) {
        if let Some(ui) = self.ui.as_mut() {
            ui.on_ime_preedit(text);
        }
    }

    fn take_app_actions(&mut self) -> Vec<AppAction> {
        std::mem::take(&mut self.app_actions)
    }
}

fn ensure_ui_compiled_and_baked(project_root: &Path, meta: &ProjectMeta) -> Result<()> {
    if !meta.ui_src_dir.is_dir() {
        if find_manifest_path_in_dir(&meta.ui_baked_dir).is_some() {
            return Ok(());
        }
        return Err(anyhow!(
            "项目既没有 ui_src/ 也没有已烘焙的 ui_baked/{}（或 ui_manifest.json）: {}",
            UI_MANIFEST_COMPACT_FILE,
            project_root.display()
        ));
    }

    let report = ui_check(&meta.ui_src_dir)?;
    if !report.ok {
        let errs: Vec<String> = report
            .diagnostics
            .iter()
            .map(|d| format!("{}:{}:{} [{}] {}", d.file, d.line, d.col, d.code, d.message))
            .collect();
        return Err(anyhow!("启动游戏前 UI 编译校验失败:\n{}", errs.join("\n")));
    }

    // 增量判断：若已烘焙清单与源码哈希及清单元数据版本一致则直接复用（冷启动 < 50ms，兼容 .sakiui 与旧 .json）
    let chrome_available = saki_ui_compiler::find_chrome_binary().is_some();
    if let Ok((existing, _)) = load_manifest_from_dir(&meta.ui_baked_dir) {
        if !existing.needs_rebake(&report.source_hash, chrome_available) {
            return Ok(());
        }
    }

    println!(
        "[saki_runtime] 检测到 ui_src/ 变更或清单元数据升级，正在增量 2x 烘焙纯数据 UI 皮肤与清单..."
    );
    let mut extra_roots = vec![meta.game_dir.clone(), project_root.to_path_buf()];
    extra_roots.extend(meta.extra_asset_roots.clone());
    bake_ui(&BakeOptions {
        ui_src_dir: meta.ui_src_dir.clone(),
        out_baked_dir: meta.ui_baked_dir.clone(),
        out_rs_path: None,
        extra_asset_roots: extra_roots,
        use_chrome: true,
    })?;
    Ok(())
}

fn main() {
    // SAFETY: 位于 main() 入口最早期，尚未创建任何后台线程。
    unsafe {
        saki_video::configure_default_decode_threads_before_spawning_threads();
    }
    if let Err(e) = run() {
        eprintln!("[saki_runtime] 启动失败: {e:#}");
        process::exit(1);
    }
}

enum LaunchMode {
    Standalone { content_root: PathBuf },
    DevProject { project_root: PathBuf },
}

fn is_standalone_dir(dir: &Path) -> bool {
    if dir.join("game.sakipak").is_file() {
        return true;
    }
    let game_dir = dir.join("game");
    if game_dir.is_dir() && !dir.join("ui_src").is_dir() {
        if find_manifest_path_in_dir(&game_dir.join("ui_baked")).is_some()
            || game_dir.join("codes").is_dir()
            || game_dir.join("game.sakipak").is_file()
        {
            return true;
        }
    }
    false
}

fn detect_launch_mode(args: &[String]) -> Result<LaunchMode> {
    let project_arg = find_flag(args, "--project")
        .or_else(|| args.first().filter(|a| !a.starts_with("--")).cloned());
    if let Some(raw) = project_arg {
        let p = PathBuf::from(raw);
        let p = p.canonicalize().unwrap_or(p);
        let bundle_res = p.join("Contents/Resources");
        if bundle_res.is_dir() && is_standalone_dir(&bundle_res) {
            return Ok(LaunchMode::Standalone {
                content_root: bundle_res,
            });
        }
        if is_standalone_dir(&p) {
            return Ok(LaunchMode::Standalone { content_root: p });
        }
        return Ok(LaunchMode::DevProject { project_root: p });
    }

    // 未传入 --project 时，按优先级自动探测 Standalone 内嵌资源：
    // 1. macOS *.app/Contents/Resources/game.sakipak 或 Resources/game/
    // 2. 可执行文件同级 game.sakipak 或 game/
    // 3. 当前目录或开发工作区 Examples/ 下首个含 project.json 的目录
    if let Ok(exe) = env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let bundle_res = exe_dir.join("../Resources");
            if bundle_res.is_dir() && is_standalone_dir(&bundle_res) {
                let res = bundle_res.canonicalize().unwrap_or(bundle_res);
                return Ok(LaunchMode::Standalone { content_root: res });
            }
            if is_standalone_dir(exe_dir) {
                return Ok(LaunchMode::Standalone {
                    content_root: exe_dir.to_path_buf(),
                });
            }
        }
    }

    let cwd = env::current_dir()?;
    if cwd.join("project.json").is_file() {
        let project_root = cwd.canonicalize().unwrap_or(cwd);
        return Ok(LaunchMode::DevProject { project_root });
    }
    let examples_dir = cwd.join("Examples");
    if let Ok(rd) = fs::read_dir(&examples_dir) {
        let mut dirs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && p.join("project.json").is_file())
            .collect();
        dirs.sort();
        if let Some(first) = dirs.into_iter().next() {
            let project_root = first.canonicalize().unwrap_or(first);
            return Ok(LaunchMode::DevProject { project_root });
        }
    }
    Err(anyhow!(
        "未检测到内嵌游戏资源或可启动示例工程，请通过 --project <目录> 指定项目路径。"
    ))
}

fn load_runtime_icon_bytes(
    vm: &GameVm,
    dev_project_root: &Path,
    dev_meta: &ProjectMeta,
) -> Option<Vec<u8>> {
    #[cfg(target_os = "macos")]
    const NAMES: &[&str] = &["icon-macos.png", "icon.png", "icon.webp", "icon.jpg"];
    #[cfg(not(target_os = "macos"))]
    const NAMES: &[&str] = &["icon.png", "icon.webp", "icon.jpg", "icon-macos.png"];

    for name in NAMES {
        if let Ok(b) = vm.assets.read_bytes(name) {
            return Some(b);
        }
    }
    let mut dirs = vec![dev_project_root.to_path_buf(), dev_meta.game_dir.clone()];
    for extra in &dev_meta.extra_asset_roots {
        dirs.push(extra.clone());
        if let Some(parent) = extra.parent() {
            dirs.push(parent.to_path_buf());
        }
    }
    for name in NAMES {
        for dir in &dirs {
            let p = dir.join(name);
            if let Ok(b) = fs::read(&p) {
                return Some(b);
            }
        }
    }
    None
}

fn load_runtime_window_icon(
    vm: &GameVm,
    dev_project_root: &Path,
    dev_meta: &ProjectMeta,
) -> Option<(u32, u32, Vec<u8>)> {
    let bytes = load_runtime_icon_bytes(vm, dev_project_root, dev_meta)?;
    let (mut w, mut h, mut rgba) = saki_assets::decode_rgba8(&bytes).ok()?;
    // 窗口图标缩放到 <= 256px（兼顾 X11 _NET_WM_ICON 与 Windows CreateIconIndirect 性能与兼容性）
    while w > 256 || h > 256 {
        let nw = (w / 2).max(1);
        let nh = (h / 2).max(1);
        let mut next = vec![0u8; (nw * nh * 4) as usize];
        for y in 0..nh {
            for x in 0..nw {
                let sx = (x * 2).min(w - 1);
                let sy = (y * 2).min(h - 1);
                let sx1 = (sx + 1).min(w - 1);
                let sy1 = (sy + 1).min(h - 1);
                let idx = [
                    ((sy * w + sx) * 4) as usize,
                    ((sy * w + sx1) * 4) as usize,
                    ((sy1 * w + sx) * 4) as usize,
                    ((sy1 * w + sx1) * 4) as usize,
                ];
                let dst = ((y * nw + x) * 4) as usize;
                for c in 0..4 {
                    let sum: u32 = idx.iter().map(|&i| rgba[i + c] as u32).sum();
                    next[dst + c] = (sum / 4) as u8;
                }
            }
        }
        w = nw;
        h = nh;
        rgba = next;
    }
    Some((w, h, rgba))
}

fn sanitize_dir_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "SakiGame".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(unix)]
fn xml_escape_plist(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(unix)]
fn sanitize_bundle_id_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '-' || c == '.');
    if trimmed.is_empty() {
        "game".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(unix)]
fn resolve_game_display_and_exec_name(meta: &ProjectMeta) -> (String, String) {
    let display = if !meta.display_name.trim().is_empty() {
        meta.display_name.trim().to_string()
    } else if !meta.name.trim().is_empty() {
        meta.name.trim().to_string()
    } else {
        "SakiGame".to_string()
    };
    let exec_name = sanitize_dir_component(&display);
    (display, exec_name)
}

#[cfg(unix)]
fn prepare_named_process_executable(
    src_exe: &Path,
    run_root: &Path,
    display_name: &str,
    bundle_id_seed: &str,
) -> Result<PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let display = if display_name.trim().is_empty() {
        "SakiGame"
    } else {
        display_name.trim()
    };
    let exec_name = sanitize_dir_component(display);

    #[cfg(target_os = "macos")]
    let dst_bin = {
        let app_dir = run_root.join(format!("{exec_name}.app"));
        let contents_dir = app_dir.join("Contents");
        let macos_dir = contents_dir.join("MacOS");
        fs::create_dir_all(&macos_dir)?;

        let bundle_id = format!(
            "{}.dev.{}",
            default_brand_bundle_id(),
            sanitize_bundle_id_component(bundle_id_seed)
        );
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>zh_CN</string>
  <key>CFBundleDisplayName</key>
  <string>{display_xml}</string>
  <key>CFBundleExecutable</key>
  <string>{exec_xml}</string>
  <key>CFBundleIdentifier</key>
  <string>{bundle_id}</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>{display_xml}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>1.0.0</string>
  <key>CFBundleVersion</key>
  <string>1</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
"#,
            display_xml = xml_escape_plist(display),
            exec_xml = xml_escape_plist(&exec_name),
            bundle_id = bundle_id,
        );
        let plist_path = contents_dir.join("Info.plist");
        let need_write_plist = fs::read_to_string(&plist_path).ok().as_deref() != Some(plist.as_str());
        if need_write_plist {
            fs::write(&plist_path, plist)?;
        }
        macos_dir.join(&exec_name)
    };

    #[cfg(not(target_os = "macos"))]
    let dst_bin = {
        let _ = bundle_id_seed;
        fs::create_dir_all(run_root)?;
        run_root.join(&exec_name)
    };

    let src_meta = fs::metadata(src_exe)?;
    let same_inode = fs::metadata(&dst_bin)
        .map(|dst_meta| dst_meta.dev() == src_meta.dev() && dst_meta.ino() == src_meta.ino())
        .unwrap_or(false);
    if !same_inode {
        match fs::remove_file(&dst_bin) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        if fs::hard_link(src_exe, &dst_bin).is_err() {
            fs::copy(src_exe, &dst_bin)?;
            let _ = fs::set_permissions(&dst_bin, fs::Permissions::from_mode(0o755));
        }
    }
    Ok(dst_bin)
}

#[cfg(unix)]
fn maybe_reexec_with_game_name(args: &[String], mode: &LaunchMode) {
    use std::os::unix::process::CommandExt;

    if env::var_os("SAKI_PROCESS_RENAMED").is_some() {
        return;
    }
    let explicit_project = find_flag(args, "--project").is_some()
        || args.first().is_some_and(|a| !a.starts_with("--"));
    // 已导出的 Standalone 包自带原生可执行文件名与 ../Resources 结构，直接沿用即可
    if matches!(mode, LaunchMode::Standalone { .. }) && !explicit_project {
        return;
    }
    let meta = match mode {
        LaunchMode::DevProject { project_root } => ProjectMeta::load_or_default(project_root),
        LaunchMode::Standalone { content_root } => GameVm::peek_standalone_meta(content_root),
    };
    let (display_name, exec_name) = resolve_game_display_and_exec_name(&meta);
    let Ok(src_exe) = env::current_exe() else {
        return;
    };
    let src_exe = src_exe.canonicalize().unwrap_or(src_exe);
    let already_named = src_exe.file_name().and_then(|s| s.to_str()) == Some(exec_name.as_str());
    #[cfg(target_os = "macos")]
    let already_in_bundle = src_exe
        .parent()
        .and_then(|p| p.parent())
        .is_some_and(|c| c.join("Info.plist").is_file());
    #[cfg(not(target_os = "macos"))]
    let already_in_bundle = true;
    if already_named && already_in_bundle {
        return;
    }

    let primary_root = src_exe
        .parent()
        .map(|d| d.join(".saki_run"))
        .unwrap_or_else(|| std::env::temp_dir().join("saki_run"));
    let dst_bin = match prepare_named_process_executable(&src_exe, &primary_root, &display_name, &meta.name) {
        Ok(p) => p,
        Err(_) => {
            let fallback_root = std::env::temp_dir().join("saki_run");
            match prepare_named_process_executable(&src_exe, &fallback_root, &display_name, &meta.name) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("[saki_runtime] 准备游戏进程名入口失败，回退默认进程名: {e}");
                    return;
                }
            }
        }
    };

    let err = process::Command::new(&dst_bin)
        .args(args)
        .env("SAKI_PROCESS_RENAMED", "1")
        .exec();
    eprintln!(
        "[saki_runtime] exec 游戏进程名入口失败 ({}): {err}",
        dst_bin.display()
    );
}

fn standalone_saves_dir(project_name: &str) -> PathBuf {
    let safe_name = sanitize_dir_component(project_name);
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library/Application Support")
                .join(&safe_name)
                .join("saves");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = env::var_os("APPDATA") {
            return PathBuf::from(appdata).join(&safe_name).join("saves");
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = env::var_os("XDG_DATA_HOME") {
            return PathBuf::from(xdg).join(&safe_name).join("saves");
        }
        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local/share")
                .join(&safe_name)
                .join("saves");
        }
    }
    std::env::temp_dir().join(&safe_name).join("saves")
}

/// 探测真实用户的 Downloads 目录，仅在交互式 `saki_runtime` 启动且未指定 `--saves-dir` 隔离时注入 `GameVm`。
fn detect_user_downloads_dir() -> Option<PathBuf> {
    let home = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"))?;
    let dl = PathBuf::from(home).join("Downloads");
    dl.is_dir().then_some(dl)
}

fn is_saki1_migration_disabled() -> bool {
    env::var("SAKI_DISABLE_SAKI1_MIGRATION")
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
        "[saki_runtime] SakiEngine 一代存档自动迁移完成 | 目录: [{}] | 手动档: {} | 快存: {} | 流程图自动档: {} | 已读节点: {} | 流程图节点: {} | 变量: {} | 设置: {} | 跳过已有槽位: {}",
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
        eprintln!("[saki_runtime] 一代存档迁移警告: {warn}");
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--build-fingerprint") {
        println!("{SAKI_RUNTIME_STAMP}");
        return Ok(());
    }
    let mode = detect_launch_mode(&args)?;
    #[cfg(unix)]
    maybe_reexec_with_game_name(&args, &mode);
    let saves_dir_override = find_flag(&args, "--saves-dir").map(PathBuf::from);
    let runtime_log_dir = if saves_dir_override.is_none() {
        detect_user_downloads_dir()
    } else {
        None
    };
    let explicit_devtools = args.iter().any(|a| a == "--devtools");
    let explicit_no_devtools = args.iter().any(|a| a == "--no-devtools");

    let (
        mut vm,
        ui,
        pixel_ui,
        saves_dir,
        standalone_mode,
        devtools_enabled,
        dev_project_root,
        dev_project_meta,
    ) = match mode {
        LaunchMode::Standalone { content_root } => {
            let peek_meta = GameVm::peek_standalone_meta(&content_root);
            let saves_dir = saves_dir_override
                .unwrap_or_else(|| standalone_saves_dir(&peek_meta.name));
            let save_storage = Box::new(LocalSaveStorage::new(saves_dir.clone())?);
            let vm = GameVm::load_standalone_with_log_dir(
                content_root.clone(),
                save_storage,
                runtime_log_dir,
            )?;
            let uses_pixel_ui = vm.project_config.uses_pixel_ui();
            let ui = if uses_pixel_ui {
                None
            } else {
                let mut rt = NativeUiRuntime::load_from_store(vm.assets.as_ref(), "ui_baked")?;
                rt.attach_asset_store(vm.assets.clone());
                Some(rt)
            };
            let pixel_ui = if uses_pixel_ui {
                Some(PixelUiRuntimeHost::new(
                    &vm,
                    Vec::new(),
                    content_root.clone(),
                    &saves_dir,
                    explicit_devtools,
                    Arc::new(vm.project_config.clone()),
                ))
            } else {
                None
            };
            println!(
                "[saki_runtime] Standalone 模式启动: {} | 资源根: {} | 存档目录: {}",
                vm.project_meta.display_name,
                content_root.display(),
                saves_dir.display()
            );
            let meta_clone = vm.project_meta.clone();
            (
                vm,
                ui,
                pixel_ui,
                saves_dir,
                true,
                explicit_devtools,
                content_root,
                meta_clone,
            )
        }
        LaunchMode::DevProject { project_root } => {
            let meta = ProjectMeta::load_or_default(&project_root);
            let saves_dir = saves_dir_override.unwrap_or_else(|| meta.game_dir.join("saves"));
            let save_storage = Box::new(LocalSaveStorage::new(saves_dir.clone())?);
            let vm = GameVm::load_project_with_log_dir(
                project_root.clone(),
                save_storage,
                runtime_log_dir,
            )?;
            let uses_pixel_ui = vm.project_config.uses_pixel_ui();

            let mut asset_roots = vec![
                meta.ui_src_dir.clone(),
                meta.game_dir.clone(),
                project_root.clone(),
            ];
            asset_roots.extend(meta.extra_asset_roots.clone());

            let ui = if uses_pixel_ui {
                None
            } else {
                // 开发启动时自动完成增量 ui-check + 纯数据 2x 皮肤烘焙
                ensure_ui_compiled_and_baked(&project_root, &meta)?;
                let mut rt = NativeUiRuntime::load(
                    meta.ui_baked_dir.clone(),
                    asset_roots.clone(),
                )?;
                rt.attach_asset_store(vm.assets.clone());
                Some(rt)
            };

            let devtools_enabled = !explicit_no_devtools;
            let pixel_ui = if uses_pixel_ui {
                Some(PixelUiRuntimeHost::new(
                    &vm,
                    asset_roots,
                    project_root.clone(),
                    &saves_dir,
                    devtools_enabled,
                    Arc::new(vm.project_config.clone()),
                ))
            } else {
                None
            };
            (
                vm,
                ui,
                pixel_ui,
                saves_dir,
                false,
                devtools_enabled,
                project_root,
                meta,
            )
        }
    };

    if let Some(lbl) = find_flag(&args, "--start-label") {
        vm.project_meta.start_label = Some(lbl);
    }

    maybe_auto_migrate_saki1_saves(&mut vm);

    let mut devtools_state = DevToolsState::default();
    devtools_state.sync_from_vm(&vm);
    if args.iter().any(|a| a == "--open-devtools") && devtools_enabled {
        devtools_state.open = true;
    }
    let file_watcher = if !standalone_mode {
        ProjectFileWatcher::start(
            &dev_project_root,
            &dev_project_meta.game_dir,
            &dev_project_meta.ui_src_dir,
            &dev_project_meta.extra_asset_roots,
        )
        .ok()
    } else {
        None
    };

    let preferred_backend = find_flag(&args, "--backend")
        .map(|s| GraphicsBackendChoice::from_str_loose(&s))
        .unwrap_or(GraphicsBackendChoice::Auto);
    let initial_screen = find_flag(&args, "--screen").and_then(|s| match s.as_str() {
        "main_menu" => Some(ActiveScreen::MainMenu),
        "dialogue" => Some(ActiveScreen::Dialogue),
        "settings" => Some(ActiveScreen::Settings),
        "save" => Some(ActiveScreen::Save),
        "load" => Some(ActiveScreen::Load),
        "history" => Some(ActiveScreen::History),
        "help" => Some(ActiveScreen::Help),
        "gallery" => Some(ActiveScreen::Gallery),
        "flowchart" => Some(ActiveScreen::Flowchart),
        _ => None,
    });
    let unlock_gallery =
        args.iter().any(|a| a == "--unlock-gallery") || initial_screen == Some(ActiveScreen::Gallery);
    if unlock_gallery {
        vm.set_dev_unlock_gallery(true);
    }
    let auto_start = args.iter().any(|a| a == "--auto-start");
    let skip_splash = args.iter().any(|a| a == "--skip-splash");
    let auto_advance_steps = find_flag(&args, "--advance")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    if let Some(tab) = find_flag(&args, "--tab") {
        if initial_screen == Some(ActiveScreen::Gallery) {
            vm.ui.gallery.tab = tab;
        } else {
            vm.ui.settings.settings_tab = tab;
        }
    }

    let controller = RuntimeController {
        vm,
        ui,
        pixel_ui,
        custom_ui: CustomUiData::default(),
        video: create_default_video_player(),
        cinematic_video: create_default_video_player(),
        cinematic_active: false,
        last_cinematic_nonce: 0,
        anime_video: create_default_video_player(),
        anime_video_active: false,
        anime_video_keep: false,
        last_anime_video_nonce: 0,
        window_occluded: false,
        video_paused_by_occlusion: false,
        cinematic_paused_by_occlusion: false,
        anime_video_paused_by_occlusion: false,
        preferred_backend,
        backend_settings_path: saves_dir.join("graphics_backend.json"),
        app_actions: Vec::new(),
        pending_commands: Vec::new(),
        initial_screen,
        auto_start,
        skip_splash,
        auto_advance_steps,
        ctrl_held: false,
        super_held: false,
        hold_skip_sent: false,
        last_prefetched_pc: None,
        pointer_pos: [640.0, 360.0],
        hidden_ui_gesture: HiddenUiGestureState::new(),
        gallery_dragging: false,
        gallery_last_ptr: [640.0, 360.0],
        last_stage_click: None,
        flowchart_dragging: false,
        flowchart_last_ptr: [640.0, 360.0],
        last_flowchart_click: None,
        last_splash_click: None,
        standalone_mode,
        devtools_enabled,
        devtools_state,
        devtools_ui: DevToolsPanelUi::new(),
        pending_dev_actions: Vec::new(),
        file_watcher,
        ui_rebaking: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        dev_project_root,
        dev_project_meta,
        saves_dir,
        last_menu_state: None,
    };

    run_app(controller)
}

fn find_flag(args: &[String], flag: &str) -> Option<String> {
    for (i, a) in args.iter().enumerate() {
        if a == flag {
            return args.get(i + 1).cloned();
        }
        if let Some(rest) = a.strip_prefix(&format!("{flag}=")) {
            return Some(rest.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use saki_renderer::{TextureKey, UiDrawCommand};

    fn test_rpy_project_root() -> Option<PathBuf> {
        let raw = env::var("SAKI_TEST_RPY_PROJECT").ok()?;
        let p = PathBuf::from(raw.trim());
        p.is_dir().then_some(p)
    }

    fn test_sks_project_root() -> Option<PathBuf> {
        let raw = env::var("SAKI_TEST_SKS_PROJECT").ok()?;
        let p = PathBuf::from(raw.trim());
        p.is_dir().then_some(p)
    }

    #[test]
    fn rpy_project_transitions_nvl_cg_and_save_thumb_e2e() {
        let Some(project_root) = test_rpy_project_root() else {
            return;
        };
        let meta = ProjectMeta::load_or_default(&project_root);
        let tmp_saves = std::env::temp_dir().join("saki_runtime_e2e_saves");
        let _ = fs::remove_dir_all(&tmp_saves);
        let storage = Box::new(LocalSaveStorage::new(tmp_saves.clone()).expect("tmp saves"));

        let mut vm = GameVm::load_project(project_root.clone(), storage).expect("load RPY project");
        let mut asset_roots = vec![meta.ui_src_dir.clone(), meta.game_dir.clone(), project_root.clone()];
        asset_roots.extend(meta.extra_asset_roots.clone());
        let mut ui = NativeUiRuntime::load(meta.ui_baked_dir.clone(), asset_roots).expect("load ui");
        let custom_ui = CustomUiData::default();
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");

        let dump_dir = env::var("SAKI_DUMP_SHOTS_DIR").ok().map(PathBuf::from);
        if let Some(ref d) = dump_dir {
            let _ = fs::create_dir_all(d);
        }
        let dump_frame = |name: &str,
                          vm: &GameVm,
                          ui: &mut NativeUiRuntime,
                          renderer: &mut SakiRenderer,
                          dt: f32|
         -> Vec<UiDrawCommand> {
            let out = ui.build_frame(dt, (1280, 720), &vm.ui, &custom_ui, renderer);
            let png = renderer
                .render_offscreen_png(
                    1280,
                    720,
                    Some(&vm.scene),
                    Some(vm.assets.as_ref()),
                    &out.draw_commands,
                )
                .expect("render offscreen png");
            assert!(png.len() > 1000);
            if let Some(ref d) = dump_dir {
                fs::write(d.join(name), &png).expect("write dump png");
            }
            out.draw_commands
        };

        vm.start_new_game();

        // 1. 跳过开场 Fade(1,1,1) (3.0s) + pause (5.0s)，进入默认 scene bg library_night 的 Fade(0.5, 0, 0.5)
        for _ in 0..82 {
            vm.tick(0.1);
            let _ = ui.build_frame(0.1, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        }
        // 进入默认 scene fade 并在淡出中段 (t≈0.25s) 截一帧
        vm.tick(0.1);
        assert!(vm.scene.active_transition.is_some());
        vm.tick(0.25);
        assert!(vm.scene.active_transition.is_some());
        let _ = dump_frame("01a_scene_fade_out.png", &vm, &mut ui, &mut renderer, 0.016);
        // 在淡入中段 (t≈0.75s) 截一帧
        for _ in 0..5 {
            vm.tick(0.1);
        }
        assert!(vm.scene.active_transition.is_some());
        let _ = dump_frame("01b_scene_fade_in.png", &vm, &mut ui, &mut renderer, 0.016);

        // 完成转场进入首句对白 "夜半十一点。"
        for _ in 0..10 {
            vm.tick(0.1);
            let _ = ui.build_frame(0.1, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        }
        assert_eq!(vm.ui.dialogue.full_text, "夜半十一点。");

        // 2. 推进 3 句进入 NVL 模式，验证 NVL 淡入中间帧 -> 满显 -> 退出 NVL 淡出中间帧
        for _ in 0..3 {
            vm.dispatch(UiCommand::Advance, None);
            vm.dispatch(UiCommand::Advance, None);
        }
        assert_eq!(vm.ui.dialogue.nvl_mode.as_deref(), Some("nvl"));
        // 刚进入 NVL，经过 0.20s 处于淡入半透明区间
        let _ = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        let nvl_in_cmds = dump_frame("02a_nvl_fade_in.png", &vm, &mut ui, &mut renderer, 0.18);
        let has_mid_alpha = nvl_in_cmds.iter().any(|c| match c {
            UiDrawCommand::Quad { color, .. } => color[3] > 0.15 && color[3] < 0.92,
            _ => false,
        });
        assert!(has_mid_alpha, "NVL 进入时应存在淡入半透明过渡帧");

        // 跑满 0.8s 完全显影，再推进到 NVL 第 2 句并渲染一帧
        for _ in 0..8 {
            vm.tick(0.1);
            let _ = ui.build_frame(0.1, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        }
        vm.dispatch(UiCommand::Advance, None);
        vm.dispatch(UiCommand::Advance, None);
        let _ = dump_frame("02b_nvl_full.png", &vm, &mut ui, &mut renderer, 0.016);

        // 推进走出 NVL（第 2 句 NVL 后接 `nvl end` 回到 ADV），验证退出 NVL 存在淡出中间帧
        vm.dispatch(UiCommand::Advance, None);
        vm.dispatch(UiCommand::Advance, None);
        assert!(vm.ui.dialogue.nvl_mode.is_none());
        let _ = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        let nvl_out_cmds = dump_frame("02c_nvl_fade_out.png", &vm, &mut ui, &mut renderer, 0.18);
        let has_exit_alpha = nvl_out_cmds.iter().any(|c| match c {
            UiDrawCommand::Quad { color, .. } => color[3] > 0.1 && color[3] < 0.92,
            _ => false,
        });
        assert!(has_exit_alpha, "NVL 退出时应存在淡出半透明过渡帧");

        // 3. 推进到 `scene cg1 diff_01:` 前两句（"清脆，而罕见。" -> 最后一句 "“哒哒哒……”"），观察 `with dissolve` 与 CG1 满屏显示
        vm.dispatch(UiCommand::SetHoldSkip(true), None);
        // 触发一次 UI 帧，验证快进时立即跳过残余 NVL 淡出动效
        let _ = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        for _ in 0..8000 {
            vm.tick(0.06);
            if vm.ui.dialogue.full_text.contains("清脆，而罕见") {
                break;
            }
            if !vm.ui.choices.is_empty() {
                vm.dispatch(UiCommand::Choose(0), None);
            }
        }
        assert!(vm.ui.dialogue.full_text.contains("清脆，而罕见"));
        vm.dispatch(UiCommand::SetHoldSkip(false), None);
        // 推进到最后一句“哒哒哒……”
        if !vm.ui.dialogue.typewriter_done {
            vm.dispatch(UiCommand::Advance, None);
        }
        vm.dispatch(UiCommand::Advance, None);
        assert!(vm.ui.dialogue.full_text.contains("哒哒哒"));
        // 点完“哒哒哒……” -> 进入 `scene cg1 diff_01:` + `with dissolve` (0.5s)
        if !vm.ui.dialogue.typewriter_done {
            vm.dispatch(UiCommand::Advance, None);
        }
        vm.dispatch(UiCommand::Advance, None);
        vm.tick(0.25);
        assert!(vm.scene.active_transition.is_some());
        let _ = dump_frame("03a_cg1_dissolve_mid.png", &vm, &mut ui, &mut renderer, 0.016);

        // 溶解完成，CG1 完整显示，并推进到 ease yoffset -200 亚像素移动中段（验证预乘 Alpha 无分割线）
        for _ in 0..6 {
            vm.tick(0.1);
            let _ = ui.build_frame(0.1, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        }
        assert!(vm.scene.active_transition.is_none());
        let _ = dump_frame("03b_cg1_full.png", &vm, &mut ui, &mut renderer, 0.016);
        for _ in 0..17 {
            vm.tick(0.073);
        }
        let _ = dump_frame("03c_cg1_moving_no_seam.png", &vm, &mut ui, &mut renderer, 0.016);

        // 4. 在 CG1 画面截 640x360 缩略图保存至 1-1，显式触发全量后台预热并验证全界面皮肤与字形驻留
        ui.start_warmup(&mut renderer);
        let warmup_t0 = std::time::Instant::now();
        for _ in 0..80 {
            let _ = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
            if ui.is_warmup_complete(&renderer) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        println!(
            "[e2e] warmup complete={} elapsed={:.1}ms pending_prefetch={}",
            ui.is_warmup_complete(&renderer),
            warmup_t0.elapsed().as_secs_f64() * 1000.0,
            renderer.pending_prefetch_count()
        );
        assert!(
            ui.is_warmup_complete(&renderer),
            "后台预热应在进入界面前完成所有界面皮肤解码与静态字形预热"
        );
        for tex_path in ui.collect_all_ui_texture_paths() {
            assert!(
                renderer.has_texture(&TextureKey::FilePath(tex_path.clone())),
                "预热完成后纹理应已驻留 GPU: {tex_path}"
            );
        }

        // 验证半透明 layeredimage（alpha=0.5）经 GPU 1:1 离屏合成后仍无矩形分割线
        if let Some(objs) = vm.scene.layers.get_mut("master") {
            if let Some(first) = objs.first_mut() {
                first.transform.alpha = 0.5;
            }
        }
        let _ = dump_frame("03d_cg1_half_alpha_no_seam.png", &vm, &mut ui, &mut renderer, 0.016);
        if let Some(objs) = vm.scene.layers.get_mut("master") {
            if let Some(first) = objs.first_mut() {
                first.transform.alpha = 1.0;
            }
        }

        let thumb_png = renderer
            .render_offscreen_png(640, 360, Some(&vm.scene), Some(vm.assets.as_ref()), &[])
            .expect("capture save thumb");
        let save_t0 = std::time::Instant::now();
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Save), None);
        let _ = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        println!("[e2e] first-entry Save build_frame={:.2}ms", save_t0.elapsed().as_secs_f64() * 1000.0);
        vm.dispatch(UiCommand::ClickSaveSlot("1-1".into()), Some(&thumb_png));
        for _ in 0..10 {
            let _ = ui.build_frame(0.1, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        }
        let save_cmds = dump_frame("04_save_screen_with_thumb.png", &vm, &mut ui, &mut renderer, 0.016);
        let drew_save_thumb = save_cmds.iter().any(|c| {
            matches!(
                c,
                UiDrawCommand::Quad {
                    texture: Some(TextureKey::Named(k)),
                    ..
                } if k.starts_with("save_thumb://1-1#")
            )
        });
        assert!(drew_save_thumb, "存档页应渲染带 save_thumb://1-1# 纹理键的缩略图");
        let drew_torn_slot_skin = save_cmds.iter().any(|c| {
            matches!(c, UiDrawCommand::StateBlend { .. })
        });
        assert!(
            drew_torn_slot_skin,
            "存档位卡片应使用带常态/悬停态 StateBlend 的不规则撕纸烘焙皮肤"
        );

        // 悬停到第 1 档位（220, 280）验证不规则撕纸卡悬停态混合渲染
        let mut hover_cmds = Vec::new();
        ui.on_pointer_move(220.0, 280.0, &mut hover_cmds);
        for _ in 0..10 {
            let _ = ui.build_frame(0.05, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        }
        let _ = dump_frame("04b_save_screen_hover.png", &vm, &mut ui, &mut renderer, 0.016);

        // 验证首进 Settings / History / Help / Confirm 的帧耗时并导出视觉截屏
        for (scr, fname) in [
            (ActiveScreen::Settings, "05_settings.png"),
            (ActiveScreen::History, "06_history.png"),
            (ActiveScreen::Help, "07_help.png"),
        ] {
            let t0 = std::time::Instant::now();
            vm.dispatch(UiCommand::OpenScreen(scr), None);
            let _ = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
            println!(
                "[e2e] first-entry {:?} build_frame={:.2}ms",
                scr,
                t0.elapsed().as_secs_f64() * 1000.0
            );
            for _ in 0..12 {
                let _ = ui.build_frame(0.1, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
            }
            let _ = dump_frame(fname, &vm, &mut ui, &mut renderer, 0.016);
        }
        vm.dispatch(UiCommand::RequestReturnToTitle, None);
        for _ in 0..6 {
            let _ = ui.build_frame(0.1, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        }
        let _ = dump_frame("08_confirm.png", &vm, &mut ui, &mut renderer, 0.016);
        vm.dispatch(UiCommand::ConfirmCancel, None);

        // 5. 测试 RuntimeController 的键盘上下键 & Ctrl/Command 快进 & 失焦释放
        vm.dispatch(UiCommand::CloseOverlay, None);
        let mut ctrl = RuntimeController {
            vm,
            ui: Some(ui),
            pixel_ui: None,
            custom_ui: CustomUiData::default(),
            video: create_default_video_player(),
            cinematic_video: create_default_video_player(),
            cinematic_active: false,
            last_cinematic_nonce: 0,
            window_occluded: false,
            video_paused_by_occlusion: false,
            cinematic_paused_by_occlusion: false,
            preferred_backend: GraphicsBackendChoice::Auto,
            backend_settings_path: tmp_saves.join("graphics_backend.json"),
            app_actions: Vec::new(),
            pending_commands: Vec::new(),
            initial_screen: None,
            auto_start: false,
            skip_splash: false,
            auto_advance_steps: 0,
            ctrl_held: false,
            super_held: false,
            hold_skip_sent: false,
            last_prefetched_pc: None,
            pointer_pos: [640.0, 360.0],
            hidden_ui_gesture: HiddenUiGestureState::new(),
            gallery_dragging: false,
            gallery_last_ptr: [640.0, 360.0],
            last_stage_click: None,
            flowchart_dragging: false,
            flowchart_last_ptr: [640.0, 360.0],
            last_flowchart_click: None,
            last_splash_click: None,
            standalone_mode: false,
            devtools_enabled: true,
            devtools_state: DevToolsState::default(),
            devtools_ui: DevToolsPanelUi::new(),
            pending_dev_actions: Vec::new(),
            file_watcher: None,
            ui_rebaking: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            dev_project_root: project_root.clone(),
            dev_project_meta: meta.clone(),
            saves_dir: tmp_saves.clone(),
            last_menu_state: None,
        };
        let none_mods = AppModifiers::default();
        // 下键 -> 推进
        ctrl.on_key(AppKey::Down, true, none_mods);
        assert_eq!(ctrl.pending_commands.pop(), Some(UiCommand::Advance));
        // 上键 (默认 history 模式) -> 打开履历
        ctrl.on_key(AppKey::Up, true, none_mods);
        assert_eq!(
            ctrl.pending_commands.pop(),
            Some(UiCommand::OpenScreen(ActiveScreen::History))
        );
        // 上键 (切换为 rollback 模式) -> 回滚
        ctrl.vm.ui.settings.mouse_wheel_mode = "rollback".into();
        ctrl.on_key(AppKey::Up, true, none_mods);
        assert_eq!(ctrl.pending_commands.pop(), Some(UiCommand::Rollback));
        // Command (Super) 按下 -> SetHoldSkip(true)，失焦 -> SetHoldSkip(false)
        ctrl.on_key(AppKey::Super, true, none_mods);
        assert_eq!(ctrl.pending_commands.pop(), Some(UiCommand::SetHoldSkip(true)));
        ctrl.on_focus_changed(false);
        assert_eq!(ctrl.pending_commands.pop(), Some(UiCommand::SetHoldSkip(false)));
        // Ctrl 按下 -> SetHoldSkip(true)，松开 -> SetHoldSkip(false)
        ctrl.on_modifiers_changed(AppModifiers {
            ctrl: true,
            ..Default::default()
        });
        assert_eq!(ctrl.pending_commands.pop(), Some(UiCommand::SetHoldSkip(true)));
        ctrl.on_modifiers_changed(AppModifiers::default());
        assert_eq!(ctrl.pending_commands.pop(), Some(UiCommand::SetHoldSkip(false)));

        let _ = fs::remove_dir_all(&tmp_saves);
    }

    #[test]
    fn rpy_project_full_features_gpu_visual_e2e() {
        let Some(project_root) = test_rpy_project_root() else {
            return;
        };
        let meta = ProjectMeta::load_or_default(&project_root);
        let tmp_saves = std::env::temp_dir().join("saki_full_visual_qa_saves");
        let _ = fs::remove_dir_all(&tmp_saves);
        let storage = Box::new(LocalSaveStorage::new(tmp_saves.clone()).expect("tmp saves"));

        let mut vm = GameVm::load_project(project_root.clone(), storage).expect("load RPY project");
        let mut asset_roots = vec![
            meta.ui_src_dir.clone(),
            meta.game_dir.clone(),
            project_root.clone(),
        ];
        asset_roots.extend(meta.extra_asset_roots.clone());
        let mut ui = NativeUiRuntime::load(meta.ui_baked_dir.clone(), asset_roots).expect("load ui");
        let custom_ui = CustomUiData::default();
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");
        ui.warmup_all_sync((1280, 720), &mut renderer);

        let dump_dir = env::var("SAKI_FULL_QA_DIR").ok().map(PathBuf::from);
        if let Some(ref d) = dump_dir {
            let _ = fs::create_dir_all(d);
        }

        let snap = |name: &str,
                    vm: &GameVm,
                    ui: &mut NativeUiRuntime,
                    renderer: &mut SakiRenderer|
         -> Vec<u8> {
            let mut out = ui.build_frame(0.5, (1280, 720), &vm.ui, &custom_ui, renderer);
            // 跑多帧让进场动画抵达清晰终态
            for _ in 0..8 {
                out = ui.build_frame(0.15, (1280, 720), &vm.ui, &custom_ui, renderer);
            }
            let png = renderer
                .render_offscreen_png(
                    1280,
                    720,
                    Some(&vm.scene),
                    Some(vm.assets.as_ref()),
                    &out.draw_commands,
                )
                .expect("render offscreen png");
            assert!(png.len() > 2000, "{name} PNG 异常过小");
            if let Some(ref d) = dump_dir {
                fs::write(d.join(name), &png).expect("write qa png");
            }
            png
        };

        // 1 & 2. 主菜单（解锁鉴赏 + 深色 / 浅色 True End 封面切换）
        vm.set_dev_unlock_gallery(true);
        let _ = snap("01_main_menu_dark_unlocked.png", &vm, &mut ui, &mut renderer);
        vm.dispatch(UiCommand::ToggleMainMenuTheme, None);
        assert!(vm.ui.main_menu_theme_light);
        let _ = snap("02_main_menu_light_trueend.png", &vm, &mut ui, &mut renderer);

        // 3. 履历跳转二次确认弹窗
        vm.start_new_game();
        for _ in 0..98 {
            vm.tick(0.1);
        }
        for _ in 0..4 {
            vm.dispatch(UiCommand::Advance, None);
            vm.dispatch(UiCommand::Advance, None);
        }
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::History), None);
        vm.dispatch(UiCommand::RequestHistoryJump(0), None);
        assert_eq!(
            vm.ui.confirm.as_ref().map(|c| c.message.as_str()),
            Some("确定要跳转到这句对话吗？当前进度会回退到该位置。")
        );
        let _ = snap("03_history_jump_confirm.png", &vm, &mut ui, &mut renderer);
        vm.dispatch(UiCommand::ConfirmAccept, None);
        assert_eq!(vm.ui.screen, ActiveScreen::Dialogue);
        assert_eq!(vm.ui.dialogue.full_text, "夜半十一点。");

        // 4. 鉴赏 · 立绘鉴赏（碎花裙 + 黄昏乘算光照 + 场景背景 + 50% GPU 模糊 + 腮红）
        vm.dispatch(UiCommand::ReturnToTitle, None);
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Gallery), None);
        vm.dispatch(UiCommand::GalleryStepOutfit(1), None); // 碎花裙
        vm.dispatch(UiCommand::GalleryStepExpression(2), None);
        vm.dispatch(UiCommand::GallerySetTime("dusk".into()), None);
        vm.dispatch(UiCommand::GalleryStepScene(1), None); // 家中·黄昏
        vm.dispatch(UiCommand::GallerySetSceneBlur(50.0), None);
        vm.dispatch(UiCommand::GalleryToggleExtra("blush".into()), None);
        let _ = snap("04_gallery_characters_dusk_blur.png", &vm, &mut ui, &mut renderer);

        // 5 & 6. 鉴赏 · CG 3x2 网格 + 全屏 GPU 预合成查看器
        vm.dispatch(UiCommand::GallerySetTab("cgs".into()), None);
        let _ = snap("05_gallery_cgs_grid.png", &vm, &mut ui, &mut renderer);
        vm.dispatch(UiCommand::GalleryOpenCg(0), None);
        let _ = snap("06_gallery_cg_viewer.png", &vm, &mut ui, &mut renderer);
        vm.dispatch(UiCommand::GalleryCloseViewer, None);

        // 7. 鉴赏 · 音乐鉴赏（选中 boring 显示 7 种音色切换条）
        vm.dispatch(UiCommand::GallerySetTab("music".into()), None);
        if let Some(bi) = vm
            .ui
            .gallery
            .catalog
            .music
            .iter()
            .position(|m| m.id == "boring")
        {
            vm.dispatch(UiCommand::GalleryMusicPlayTrack(bi), None);
            vm.dispatch(UiCommand::GalleryMusicStepMix(2), None);
        }
        let _ = snap("07_gallery_music.png", &vm, &mut ui, &mut renderer);

        // 8. 鉴赏 · 影片鉴赏（用真实 liberika 解码 OP night_voyage.webm 渲染到全屏查看器）
        vm.dispatch(UiCommand::GallerySetTab("films".into()), None);
        vm.dispatch(UiCommand::GalleryOpenFilm(0), None);
        let mut video = create_default_video_player();
        let op_path = vm
            .assets
            .resolve_disk_path("assets/web_overlay/videos/gallery/op/night_voyage.webm")
            .expect("op webm exists");
        video
            .open_with_options(
                &op_path.to_string_lossy(),
                VideoOpenOptions {
                    looping: false,
                    start_secs: 6.0,
                    playback_rate: 1.0,
                    muted: true,
                },
            )
            .expect("open op video");
        let mut op_frames = 0usize;
        for _ in 0..100 {
            if let Some(frame) = video.poll_video_frame() {
                renderer.upload_video_frame(&frame);
                video.recycle_video_frame(frame);
                op_frames += 1;
                if op_frames >= 5 {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(op_frames > 0, "liberika 应成功解码 OP 视频帧");
        let _ = snap("08_gallery_films_live_video.png", &vm, &mut ui, &mut renderer);
        video.stop();
        renderer.clear_video_frame();
        vm.dispatch(UiCommand::CloseOverlay, None);
        vm.dispatch(UiCommand::CloseOverlay, None);

        // 9, 10, 11. 后期 GPU 视频滤镜实测（真实 liberika 解码 .webm + WGSL luma-key 合成）
        vm.start_new_game();
        for _ in 0..98 {
            vm.tick(0.1);
        }
        let baseline_png = snap("09_baseline_no_filter.png", &vm, &mut ui, &mut renderer);

        let mut cine_player = create_default_video_player();
        let test_clips = [
            (
                "end1_chromatic_fault",
                "assets/web_overlay/videos/end1/chromatic_fault.webm",
                "chromatic",
                0.78f32,
                1.2f64,
                "09_cinematic_end1_chromatic.png",
            ),
            (
                "end2_blood_burst",
                "assets/web_overlay/videos/end2/blood_burst.webm",
                "blood",
                0.85f32,
                0.5f64,
                "10_cinematic_end2_blood.png",
            ),
            (
                "chapter9_memory",
                "assets/web_overlay/videos/chapter9/memory_film.webm",
                "scratch_dark",
                0.45f32,
                1.0f64,
                "11_cinematic_ch9_memory.png",
            ),
        ];
        for (i, (cid, rel, preset, opacity, start_s, fname)) in test_clips.iter().enumerate() {
            let full = vm
                .assets
                .resolve_disk_path(rel)
                .unwrap_or_else(|| panic!("clip missing: {rel}"));
            cine_player
                .open_with_options(
                    &full.to_string_lossy(),
                    VideoOpenOptions {
                        looping: true,
                        start_secs: *start_s,
                        playback_rate: 1.0,
                        muted: true,
                    },
                )
                .expect("open cinematic clip");
            let mut uploaded = false;
            for _ in 0..80 {
                if let Some(frame) = cine_player.poll_video_frame() {
                    renderer.upload_cinematic_video_frame(&frame);
                    cine_player.recycle_video_frame(frame);
                    uploaded = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(uploaded, "liberika 应解码后期视频滤镜 {cid}");
            vm.scene.cinematic_video = Some(saki_scene::CinematicVideoState {
                clip_id: (*cid).into(),
                path: (*rel).into(),
                preset: (*preset).into(),
                opacity: *opacity,
                fade: 0.0,
                looping: true,
                playback_rate: 1.0,
                start_secs: *start_s as f32,
                visible: true,
                current_alpha: 1.0,
                elapsed: 0.5,
                nonce: (i + 1) as u64,
            });
            let filtered_png = snap(fname, &vm, &mut ui, &mut renderer);
            assert_ne!(
                filtered_png, baseline_png,
                "后期视频滤镜 {cid} 应实际改变 GPU 渲染画面"
            );
            cine_player.stop();
        }
        vm.scene.cinematic_video = None;
        renderer.clear_cinematic_video_frame();

        // 12. 服饰特写条 + web text (shout) 叠加画面
        vm.scene.outfit_panel = Some(saki_scene::OutfitPanelState::new_show(
            "base", "dress", 0.0, true,
        ));
        vm.ui.dialogue.web_text = Some("测试呼喊——！！".into());
        vm.ui.dialogue.web_text_preset = Some("shout".into());
        vm.ui.dialogue.web_text_duration = 1.85;
        vm.ui.dialogue.web_text_elapsed = 1.0;
        let _ = snap("12_outfit_panel_and_web_text.png", &vm, &mut ui, &mut renderer);

        let _ = fs::remove_dir_all(&tmp_saves);
    }

    #[test]
    fn rpy_project_ingame_f12_devtools_overlay_gpu_shot() {
        let Some(project_root) = test_rpy_project_root() else {
            return;
        };
        let meta = ProjectMeta::load_or_default(&project_root);
        let tmp_saves = std::env::temp_dir().join("saki_f12_devtools_saves");
        let _ = fs::remove_dir_all(&tmp_saves);
        let storage = Box::new(LocalSaveStorage::new(tmp_saves.clone()).expect("tmp saves"));

        let mut vm = GameVm::load_project(project_root.clone(), storage).expect("load RPY project");
        let mut asset_roots = vec![meta.ui_src_dir.clone(), meta.game_dir.clone(), project_root.clone()];
        asset_roots.extend(meta.extra_asset_roots.clone());
        let mut ui = NativeUiRuntime::load(meta.ui_baked_dir.clone(), asset_roots).expect("load ui");
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init renderer");

        vm.start_new_game();
        // 切一个有背景、角色立绘与中文对白的画面以便直观检查 F12 调试抽屉叠加效果
        let bgs = vm.list_catalog_backgrounds();
        if let Some(bg) = bgs.first() {
            vm.dev_set_background(bg, Some("night"), Some("none"));
        }
        let chars = vm.list_catalog_layered_images();
        if let Some(ch) = chars.first() {
            let mut attrs = Vec::new();
            for (_, list) in &ch.groups {
                if let Some(first) = list.first() {
                    if !first.ends_with("_none") {
                        attrs.push(first.clone());
                    }
                }
            }
            vm.dev_set_character(&ch.name, &attrs, Some("left"), Some("none"));
        }
        vm.ui.dialogue.visible = true;
        vm.ui.dialogue.speaker = "主角".into();
        vm.ui.dialogue.full_text = "夜半十一点，书馆的灯还亮着。".into();
        vm.ui.dialogue.text = vm.ui.dialogue.full_text.clone();
        vm.ui.dialogue.visible_chars = vm.ui.dialogue.full_text.chars().count();
        vm.ui.dialogue.typewriter_done = true;

        let mut dev_state = DevToolsState::default();
        dev_state.sync_from_vm(&vm);
        dev_state.open = true;
        if !dev_state.characters.is_empty() {
            dev_state.char_idx = 0;
            dev_state.normalize_char_group_selections();
        }
        dev_state.push_log("热重载就绪：已监听测试工程全部剧本与资产");
        let mut dev_ui = DevToolsPanelUi::new();

        ui.warmup_all_sync((1280, 720), &mut renderer);
        for _ in 0..16 {
            let _ = ui.build_frame(0.05, (1280, 720), &vm.ui, &CustomUiData::default(), &mut renderer);
        }
        let mut frame = ui.build_frame(0.05, (1280, 720), &vm.ui, &CustomUiData::default(), &mut renderer);
        let overlay = render_ingame_overlay(&mut dev_ui, &mut dev_state, &vm, &mut ui.text, [1.0, 1.0]);
        assert!(!overlay.is_empty());
        for up in ui.text.take_uploads() {
            renderer.update_glyph_atlas_region(up.x, up.y, up.w, up.h, &up.rgba);
        }
        frame.draw_commands.extend(overlay);

        let png = renderer
            .render_offscreen_png(
                1280,
                720,
                Some(&vm.scene),
                Some(vm.assets.as_ref()),
                &frame.draw_commands,
            )
            .expect("render f12 overlay");
        assert!(png.len() > 20_000);

        if let Ok(dump_dir) = env::var("SAKI_DUMP_SHOTS_DIR") {
            let dir = PathBuf::from(dump_dir);
            let _ = fs::create_dir_all(&dir);
            fs::write(dir.join("m2_ingame_f12_devtools.png"), &png).expect("write f12 shot");
        }
        let _ = fs::remove_dir_all(&tmp_saves);
    }

    #[test]
    fn rpy_project_highres_scene_and_zoom_regression() {
        let Some(project_root) = test_rpy_project_root() else {
            return;
        };
        let meta = ProjectMeta::load_or_default(&project_root);
        let tmp_saves = std::env::temp_dir().join("saki_highres_zoom_saves");
        let _ = fs::remove_dir_all(&tmp_saves);
        fs::create_dir_all(&tmp_saves).unwrap();
        let _ = fs::copy(
            project_root.join("game/saves/1-1.save"),
            tmp_saves.join("1-1.save"),
        );
        let storage = Box::new(LocalSaveStorage::new(tmp_saves.clone()).expect("tmp saves"));
        let mut vm = GameVm::load_project(project_root.clone(), storage).expect("load RPY project");
        let mut asset_roots = vec![
            meta.ui_src_dir.clone(),
            meta.game_dir.clone(),
            project_root.clone(),
        ];
        asset_roots.extend(meta.extra_asset_roots.clone());
        let mut ui =
            NativeUiRuntime::load(meta.ui_baked_dir.clone(), asset_roots).expect("load ui");
        let custom_ui = CustomUiData::default();
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init renderer");
        let dump_dir = env::var("SAKI_AFTER_QA_DIR").ok().map(PathBuf::from);
        if let Some(ref d) = dump_dir {
            let _ = fs::create_dir_all(d);
        }

        let snap = |name: &str,
                    vm: &GameVm,
                    ui: &mut NativeUiRuntime,
                    renderer: &mut SakiRenderer| {
            let mut out = ui.build_frame(0.5, (2560, 1440), &vm.ui, &custom_ui, renderer);
            for _ in 0..4 {
                out = ui.build_frame(0.15, (2560, 1440), &vm.ui, &custom_ui, renderer);
            }
            let png = renderer
                .render_offscreen_png(
                    2560,
                    1440,
                    Some(&vm.scene),
                    Some(vm.assets.as_ref()),
                    &out.draw_commands,
                )
                .expect("render 2560x1440 png");
            assert!(png.len() > 100_000, "{name} 2560x1440 PNG 异常过小");
            if let Some(ref d) = dump_dir {
                fs::write(d.join(name), &png).expect("write png");
            }
        };

        // 1. 读档 1-1.save（若存在）或直接开始新游戏
        if tmp_saves.join("1-1.save").is_file() {
            vm.dispatch(UiCommand::LoadSlot("1-1".into()), None);
        } else {
            vm.start_new_game();
        }
        snap("01_save1_1_after.png", &vm, &mut ui, &mut renderer);

        // 2. 推进若干帧验证高分渲染与 LRU 预算
        for _ in 0..8 {
            vm.tick(0.1);
            vm.dispatch(UiCommand::Advance, None);
        }
        snap("02_highres_after.png", &vm, &mut ui, &mut renderer);

        // 3. 验证显存缓存预算生效
        let cached_mb = renderer.cached_texture_bytes() / (1024 * 1024);
        println!("[regression] cached_texture_bytes = {} MB", cached_mb);
        assert!(cached_mb <= 420, "纹理+预合成缓存应受 LRU 预算控制，实际 {} MB", cached_mb);

        let _ = fs::remove_dir_all(&tmp_saves);
    }

    #[test]
    fn rpy_project_splash_and_backend_dropdown_visual_check() {
        let Some(project_root) = test_rpy_project_root() else {
            return;
        };
        let meta = ProjectMeta::load_or_default(&project_root);
        let tmp_saves = std::env::temp_dir().join(format!(
            "saki_splash_dd_check_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_saves);
        let storage = Box::new(LocalSaveStorage::new(tmp_saves.clone()).expect("tmp saves"));

        let mut vm = GameVm::load_project(project_root.clone(), storage).expect("load RPY project");
        let mut asset_roots = vec![
            meta.ui_src_dir.clone(),
            meta.game_dir.clone(),
            project_root.clone(),
        ];
        asset_roots.extend(meta.extra_asset_roots.clone());
        let mut ui = NativeUiRuntime::load(meta.ui_baked_dir.clone(), asset_roots).expect("load ui");
        let custom_ui = CustomUiData::default();
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");

        let dump_dir = env::var("SAKI_DUMP_SHOTS_DIR").ok().map(PathBuf::from);
        if let Some(ref d) = dump_dir {
            let _ = fs::create_dir_all(d);
        }
        let render_shot =
            |name: &str, vm: &GameVm, ui: &mut NativeUiRuntime, renderer: &mut SakiRenderer| {
                let out = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom_ui, renderer);
                let png = renderer
                    .render_offscreen_png(
                        1280,
                        720,
                        Some(&vm.scene),
                        Some(vm.assets.as_ref()),
                        &out.draw_commands,
                    )
                    .expect("render png");
                assert!(png.len() > 5_000, "{name} PNG 异常过小");
                if let Some(ref d) = dump_dir {
                    fs::write(d.join(name), &png).expect("write dump png");
                }
                out
            };

        // 1. 开场 Studio Logo（推进 1.0s 至完全显示）
        for _ in 0..10 {
            vm.tick(0.1);
        }
        assert!(vm.ui.is_splash_blocking());
        render_shot("01_opening_splash.png", &vm, &mut ui, &mut renderer);

        // 2. 跳过并进入系统设置页（模拟 Windows 多后端：DX12 + Vulkan + OpenGL）
        vm.dismiss_splash();
        vm.ui.settings.supported_backends = vec![
            GraphicsBackendChoice::Dx12,
            GraphicsBackendChoice::Vulkan,
            GraphicsBackendChoice::Opengl,
        ];
        vm.ui.settings.active_backend_name = "DirectX 12".into();
        vm.ui.settings.graphics_backend = GraphicsBackendChoice::Auto;
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Settings), None);
        for _ in 0..12 {
            let _ = ui.build_frame(0.08, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        }
        render_shot("02_settings_dropdown_closed.png", &vm, &mut ui, &mut renderer);

        // 3. 在已烘焙的 settings_dropdown 位置点击展开下拉菜单并截图校验
        let dd_rect = ui
            .manifest
            .screens
            .iter()
            .find(|s| s.id == "settings")
            .and_then(|s| {
                fn find_dd(nodes: &[saki_ui_compiler::CompiledNode]) -> Option<[f32; 4]> {
                    for n in nodes {
                        if n.binding.widget.as_deref() == Some("dropdown") {
                            return Some(n.rect);
                        }
                        if let Some(r) = find_dd(&n.children) {
                            return Some(r);
                        }
                    }
                    None
                }
                find_dd(&s.nodes)
            })
            .expect("RPY 测试工程 settings 界面应包含已烘焙的 dropdown 控件");
        let cx = dd_rect[0] + dd_rect[2] * 0.5;
        let cy = dd_rect[1] + dd_rect[3] * 0.5;
        let mut cmds = Vec::new();
        assert!(ui.on_pointer_down(cx, cy, &mut cmds));
        assert!(ui.on_pointer_up(cx, cy, &vm.ui, &mut cmds));
        assert!(ui.has_open_dropdown(), "点击图形渲染后端下拉框后应展开");
        for _ in 0..6 {
            let _ = ui.build_frame(0.05, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        }
        // 悬停到第 2 项（DirectX 12）展示高亮态
        ui.on_pointer_move(cx, dd_rect[1] + dd_rect[3] + 4.0 + 5.0 + 34.0 + 17.0, &mut cmds);
        for _ in 0..6 {
            let _ = ui.build_frame(0.05, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        }
        render_shot("03_settings_dropdown_open.png", &vm, &mut ui, &mut renderer);

        // 4. 点击第 3 项 (Vulkan) 弹出切换后端二次确认弹窗并截图校验多行后果说明排版
        let vk_y = dd_rect[1] + dd_rect[3] + 4.0 + 5.0 + 34.0 * 2.0 + 17.0;
        assert!(ui.on_pointer_down(cx, vk_y, &mut cmds));
        assert!(ui.on_pointer_up(cx, vk_y, &vm.ui, &mut cmds));
        assert!(!ui.has_open_dropdown());
        for c in cmds.drain(..) {
            vm.dispatch(c, None);
        }
        assert!(vm.ui.confirm.is_some(), "选择新图形后端应弹出二次确认弹窗");
        for _ in 0..8 {
            let _ = ui.build_frame(0.05, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        }
        render_shot("04_backend_confirm_modal.png", &vm, &mut ui, &mut renderer);

        let _ = fs::remove_dir_all(&tmp_saves);
    }

    #[test]
    fn sks_project_native_wgpu_render_shots() {
        let Ok(raw_dir) = env::var("SAKI_SKS_SHOTS_DIR") else {
            return;
        };
        let dump_dir = PathBuf::from(raw_dir.trim());
        if dump_dir.as_os_str().is_empty() {
            return;
        }
        let Some(project_root) = test_sks_project_root() else {
            return;
        };
        fs::create_dir_all(&dump_dir).expect("create SAKI_SKS_SHOTS_DIR");

        let meta = ProjectMeta::load_or_default(&project_root);
        let tmp_saves = std::env::temp_dir().join(format!(
            "saki_sks_shots_saves_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_saves);
        let storage = Box::new(LocalSaveStorage::new(tmp_saves.clone()).expect("tmp saves"));

        let mut vm = GameVm::load_project(project_root.clone(), storage).expect("load SKS project");
        let mut asset_roots = vec![
            meta.ui_src_dir.clone(),
            meta.game_dir.clone(),
            project_root.clone(),
        ];
        asset_roots.extend(meta.extra_asset_roots.clone());
        let mut tmp_baked_dir: Option<PathBuf> = None;
        let baked_dir = if find_manifest_path_in_dir(&meta.ui_baked_dir).is_some() {
            meta.ui_baked_dir.clone()
        } else {
            let tmp_baked = std::env::temp_dir().join(format!(
                "saki_sks_shots_baked_{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&tmp_baked);
            bake_ui(&BakeOptions {
                ui_src_dir: meta.ui_src_dir.clone(),
                out_baked_dir: tmp_baked.clone(),
                out_rs_path: None,
                extra_asset_roots: asset_roots.clone(),
                use_chrome: true,
            })
            .expect("bake SKS project ui to temp dir");
            tmp_baked_dir = Some(tmp_baked.clone());
            tmp_baked
        };
        let mut ui =
            NativeUiRuntime::load(baked_dir, asset_roots).expect("load SKS project ui");
        let custom_ui = CustomUiData::default();
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");
        ui.warmup_all_sync((1280, 720), &mut renderer);

        let snap_size = |name: &str,
                         w: u32,
                         h: u32,
                         vm: &GameVm,
                         ui: &mut NativeUiRuntime,
                         renderer: &mut SakiRenderer|
         -> Vec<u8> {
            let mut out = ui.build_frame(0.16, (w, h), &vm.ui, &custom_ui, renderer);
            for _ in 0..8 {
                out = ui.build_frame(0.12, (w, h), &vm.ui, &custom_ui, renderer);
            }
            let png = renderer
                .render_offscreen_png(
                    w,
                    h,
                    Some(&vm.scene),
                    Some(vm.assets.as_ref()),
                    &out.draw_commands,
                )
                .expect("render offscreen png");
            assert!(png.len() > 2_000, "{name} PNG 异常过小: {}", png.len());
            fs::write(dump_dir.join(name), &png).expect("write sks shot");
            png
        };

        let snap = |name: &str,
                    vm: &GameVm,
                    ui: &mut NativeUiRuntime,
                    renderer: &mut SakiRenderer|
         -> Vec<u8> { snap_size(name, 1280, 720, vm, ui, renderer) };

        fn find_node_rect<F>(
            ui: &NativeUiRuntime,
            screen_id: &str,
            pred: &F,
        ) -> Option<[f32; 4]>
        where
            F: Fn(&saki_ui_compiler::CompiledNode) -> bool,
        {
            fn walk<F>(
                nodes: &[saki_ui_compiler::CompiledNode],
                pred: &F,
            ) -> Option<[f32; 4]>
            where
                F: Fn(&saki_ui_compiler::CompiledNode) -> bool,
            {
                for n in nodes {
                    if pred(n) {
                        return Some(n.rect);
                    }
                    if let Some(r) = walk(&n.children, pred) {
                        return Some(r);
                    }
                }
                None
            }
            ui.manifest
                .screens
                .iter()
                .find(|s| s.id == screen_id)
                .and_then(|s| walk(&s.nodes, pred))
        }

        // 1. 主菜单（默认浅色白天主题，昼夜切换开机即解锁）
        assert!(vm.ui.main_menu_theme_unlocked, "SKS 主菜单主题切换应默认解锁");
        assert!(vm.ui.main_menu_theme_light, "SKS 主菜单默认应为浅色主题");
        let _ = snap("01_main_menu_light.png", &vm, &mut ui, &mut renderer);

        // 1b. 1440×900 (16:10) 双轨投影离屏实拍：背景全屏 Cover 零黑边 + UI Contain 零拉伸零裁切
        assert_eq!(renderer.viewport_fit(), saki_renderer::ViewportFit::Cover);
        let cover_png = snap_size("01b_main_menu_16_10_cover.png", 1440, 900, &vm, &mut ui, &mut renderer);
        assert!(cover_png.len() > 24 && &cover_png[0..8] == b"\x89PNG\r\n\x1a\n");
        let cover_w = u32::from_be_bytes([cover_png[16], cover_png[17], cover_png[18], cover_png[19]]);
        let cover_h = u32::from_be_bytes([cover_png[20], cover_png[21], cover_png[22], cover_png[23]]);
        assert_eq!((cover_w, cover_h), (1440, 900));

        // 2. 主菜单（触发 ToggleMainMenuTheme 切换深色夜晚主题）
        vm.dispatch(UiCommand::ToggleMainMenuTheme, None);
        assert!(!vm.ui.main_menu_theme_light, "切换后应变为深色主题");
        let _ = snap("02_main_menu_dark.png", &vm, &mut ui, &mut renderer);
        // 切回浅色主题继续后续实机截屏
        vm.dispatch(UiCommand::ToggleMainMenuTheme, None);
        assert!(vm.ui.main_menu_theme_light);

        // 00a. start.sks 开场磁针共鸣画布 (t = 3.5s)
        vm.start_new_game();
        for _ in 0..35 {
            vm.tick(0.1);
        }
        assert!(
            vm.ui
                .script_canvas
                .as_ref()
                .is_some_and(|c| c.id == "builtin.magnetic_wait"),
            "start.sks 开场应进入 builtin.magnetic_wait 共鸣画布"
        );
        let _ = snap("00a_opening_magnetic_wait.png", &vm, &mut ui, &mut renderer);

        // 00b. start.sks 推进至累积 6 句 nvlm 左对齐独白 + 0.7 暗罩 + 上下 86.4px 纯黑电影黑边
        let mut reached_nvlm_6 = false;
        for _ in 0..160 {
            if vm.ui.script_canvas.is_some() {
                vm.tick(0.5);
                continue;
            }
            if vm.is_waiting_transition() || vm.has_active_pause() {
                vm.tick(0.5);
                continue;
            }
            if vm.ui.dialogue.nvl_mode.as_deref() == Some("nvlm") {
                if !vm.ui.dialogue.typewriter_done {
                    vm.dispatch(UiCommand::Advance, None);
                }
                if vm.ui.dialogue.nvl_entries.len() >= 6 {
                    reached_nvlm_6 = true;
                    break;
                }
                vm.dispatch(UiCommand::Advance, None);
            } else {
                vm.tick(0.2);
                vm.dispatch(UiCommand::Advance, None);
            }
        }
        assert!(
            reached_nvlm_6,
            "start.sks 应推进到累积 6 句 nvlm 独白，实际 mode={:?} entries={}",
            vm.ui.dialogue.nvl_mode,
            vm.ui.dialogue.nvl_entries.len()
        );
        let _ = snap("00b_opening_nvlm_multi.png", &vm, &mut ui, &mut renderer);

        // 00c. start.sks:24 章节过场 chapter0 + 左下角 title.webp + 真 GPU fx blur
        let mut reached_chapter0 = false;
        for _ in 0..80 {
            let has_ch0 = vm.scene.layers.get("master").is_some_and(|objs| {
                objs.iter().any(|o| {
                    o.layers.iter().any(|l| match &l.source {
                        saki_scene::LayerSource::Image(p) => {
                            let low = p.to_ascii_lowercase();
                            low.contains("chapter0") || low.contains("title")
                        }
                        _ => false,
                    })
                })
            });
            if has_ch0 {
                for _ in 0..15 {
                    vm.tick(0.1);
                }
                reached_chapter0 = true;
                break;
            }
            if vm.is_waiting_transition() || vm.has_active_pause() {
                vm.tick(0.25);
                continue;
            }
            if !vm.ui.dialogue.typewriter_done {
                vm.dispatch(UiCommand::Advance, None);
            }
            vm.dispatch(UiCommand::Advance, None);
        }
        assert!(reached_chapter0, "start.sks:24 应进入 chapter0 + title 过场画面");
        let _ = snap("00c_chapter0_blur_transition.png", &vm, &mut ui, &mut renderer);

        // 3. 跳转到 cp0_001：先捕获明亮天空底图 `scene sky` 后的 `nvlm`（00d），再推进到角色出场（两层立绘）
        assert!(vm.jump_to_label("cp0_001"), "SKS 测试工程应包含 cp0_001 标签");
        let mut reached_bright_sky_nvlm = false;
        for _ in 0..120 {
            let mut guard = 0;
            while (vm.is_waiting_transition() || vm.has_active_pause()) && guard < 16 {
                vm.tick(0.5);
                vm.dispatch(UiCommand::Advance, None);
                guard += 1;
            }
            let has_sky_bg = vm.scene.layers.get("master").is_some_and(|objs| {
                objs.iter().any(|o| {
                    o.is_scene_bg
                        && o.layers.iter().any(|l| match &l.source {
                            saki_scene::LayerSource::Image(p) => {
                                p.to_ascii_lowercase().contains("sky")
                            }
                            _ => false,
                        })
                })
            });
            let has_target_nvlm = vm.ui.dialogue.nvl_mode.as_deref() == Some("nvlm")
                && !vm.ui.dialogue.nvl_entries.is_empty();
            if has_sky_bg && has_target_nvlm {
                if !vm.ui.dialogue.typewriter_done {
                    vm.dispatch(UiCommand::Advance, None);
                }
                for _ in 0..8 {
                    vm.tick(0.1);
                }
                reached_bright_sky_nvlm = true;
                break;
            }
            if !vm.ui.dialogue.typewriter_done {
                vm.dispatch(UiCommand::Advance, None);
            }
            vm.dispatch(UiCommand::Advance, None);
        }
        assert!(
            reached_bright_sky_nvlm,
            "cp0_001 应捕获 scene sky 后的 nvlm 画面"
        );
        let _ = snap("00d_bright_sky_nvlm.png", &vm, &mut ui, &mut renderer);

        let mut reached_char_dialogue = false;
        for _ in 0..240 {
            let mut guard = 0;
            while (vm.is_waiting_transition() || vm.has_active_pause()) && guard < 16 {
                vm.tick(0.5);
                vm.dispatch(UiCommand::Advance, None);
                guard += 1;
            }
            let has_stone_asa = vm
                .scene
                .layers
                .get("master")
                .is_some_and(|objs| {
                    objs.iter().any(|o| {
                        o.is_scene_bg
                            && o.layers.iter().any(|l| match &l.source {
                                saki_scene::LayerSource::Image(p) => {
                                    p.to_ascii_lowercase().contains("stone-asa")
                                }
                                _ => false,
                            })
                    })
                });
            let has_two_layer_char = vm
                .scene
                .layers
                .get("master")
                .is_some_and(|objs| {
                    objs.iter()
                        .any(|o| !o.is_scene_bg && !o.hiding && o.layers.len() >= 2)
                });
            if has_stone_asa
                && has_two_layer_char
                && vm.ui.dialogue.visible
                && !vm.ui.dialogue.full_text.is_empty()
            {
                if !vm.ui.dialogue.typewriter_done {
                    vm.dispatch(UiCommand::Advance, None);
                }
                for _ in 0..10 {
                    vm.tick(0.1);
                }
                reached_char_dialogue = true;
                break;
            }
            if !vm.ui.choices.is_empty() {
                vm.dispatch(UiCommand::Choose(0), None);
                continue;
            }
            if !vm.ui.dialogue.typewriter_done {
                vm.dispatch(UiCommand::Advance, None);
            }
            vm.dispatch(UiCommand::Advance, None);
        }
        assert!(
            reached_char_dialogue,
            "cp0_001 应顺利推进到背景 + 两层角色立绘 + 对话框实机画面"
        );
        let _ = snap("03_dialogue_cp0_001.png", &vm, &mut ui, &mut renderer);

        // 3b. 悬停 QuickMenu 第 1 颗按钮（快速存档）：验证右侧出现「快速存档」提示气泡、无紫色光晕且对白顶对齐
        if let Some(qm_rect) = find_node_rect(&ui, "dialogue", &|n| {
            n.binding.action.as_deref() == Some("quick_save")
        }) {
            let mut tmp_cmds = Vec::new();
            let qx = qm_rect[0] + qm_rect[2] * 0.5;
            let qy = qm_rect[1] + qm_rect[3] * 0.5;
            ui.on_pointer_move(qx, qy, &mut tmp_cmds);
            let _ = snap("03b_dialogue_qm_hover_tooltip.png", &vm, &mut ui, &mut renderer);
            // 移开指针避免影响后续截图
            ui.on_pointer_move(640.0, 360.0, &mut tmp_cmds);
        }

        // 4. 继续推进到 cp0_001 真实分支选项画面
        let mut reached_choice = false;
        for _ in 0..120 {
            let mut guard = 0;
            while (vm.is_waiting_transition() || vm.has_active_pause()) && guard < 16 {
                vm.tick(0.5);
                vm.dispatch(UiCommand::Advance, None);
                guard += 1;
            }
            if !vm.ui.choices.is_empty() {
                reached_choice = true;
                break;
            }
            if !vm.ui.dialogue.typewriter_done {
                vm.dispatch(UiCommand::Advance, None);
            }
            vm.dispatch(UiCommand::Advance, None);
        }
        assert!(reached_choice && vm.ui.choices.len() >= 2, "cp0_001 应推进到真实分支选项画面");
        let _ = snap("04_choice.png", &vm, &mut ui, &mut renderer);

        // 5. 打开设置界面
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Settings), None);
        let _ = snap("05_settings.png", &vm, &mut ui, &mut renderer);

        // 5b. 真实点击顶部「音频设置」Tab，验证 Tab 高亮切过去且显示 3 位角色语音滑块
        if let Some(audio_tab_rect) = find_node_rect(&ui, "settings", &|n| {
            n.binding.action.as_deref() == Some("settings_tab:audio")
        }) {
            let mut tmp_cmds = Vec::new();
            let ax = audio_tab_rect[0] + audio_tab_rect[2] * 0.5;
            let ay = audio_tab_rect[1] + audio_tab_rect[3] * 0.5;
            ui.on_pointer_move(ax, ay, &mut tmp_cmds);
            assert!(ui.on_pointer_down(ax, ay, &mut tmp_cmds));
            assert!(ui.on_pointer_up(ax, ay, &vm.ui, &mut tmp_cmds));
            for c in tmp_cmds.drain(..) {
                vm.dispatch(c, None);
            }
            assert_eq!(vm.ui.settings.settings_tab, "audio", "点击音频设置 Tab 后应切至 audio");
            ui.on_pointer_move(640.0, 360.0, &mut tmp_cmds);
            let _ = snap("05b_settings_audio_tab.png", &vm, &mut ui, &mut renderer);
        }

        // 5c. 切回画面设置并点击「对话文字字体」或「界面语言」下拉框，验证展开暖棕浅米下拉菜单
        vm.dispatch(UiCommand::SetSettingsTab("system".into()), None);
        for _ in 0..6 {
            let _ = ui.build_frame(0.1, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        }
        let dd_rect = find_node_rect(&ui, "settings", &|n| {
            n.binding.widget.as_deref() == Some("dropdown")
                && n.binding.model.as_deref() == Some("settings.dialogue_font")
        })
        .or_else(|| {
            find_node_rect(&ui, "settings", &|n| {
                n.binding.widget.as_deref() == Some("dropdown")
                    && n.binding.model.as_deref() == Some("settings.script_language")
            })
        });
        if let Some(dr) = dd_rect {
            let mut tmp_cmds = Vec::new();
            let dx = dr[0] + dr[2] * 0.5;
            let dy = dr[1] + dr[3] * 0.5;
            ui.on_pointer_move(dx, dy, &mut tmp_cmds);
            assert!(ui.on_pointer_down(dx, dy, &mut tmp_cmds));
            assert!(ui.on_pointer_up(dx, dy, &vm.ui, &mut tmp_cmds));
            assert!(ui.has_open_dropdown(), "点击设置页下拉框后应展开下拉菜单");
            let _ = snap("05c_settings_dropdown_open.png", &vm, &mut ui, &mut renderer);
            ui.close_open_dropdown();
        }

        // 6. 打开存档界面（写入 1-1 含真实缩略图）
        let thumb_png = renderer
            .render_offscreen_png(640, 360, Some(&vm.scene), Some(vm.assets.as_ref()), &[])
            .expect("capture save thumb");
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Save), None);
        vm.dispatch(UiCommand::ClickSaveSlot("1-1".into()), Some(&thumb_png));
        let _ = snap("06_save_load.png", &vm, &mut ui, &mut renderer);

        // 6b. 再存 1-2，锁定 1-1 展示 0.6 降透+单闭锁图标，再请求删除 1-2 弹出确认弹窗
        vm.dispatch(UiCommand::ClickSaveSlot("1-2".into()), Some(&thumb_png));
        vm.dispatch(UiCommand::ToggleLockSlot("1-1".into()), None);
        assert!(
            vm.ui
                .save_slots
                .iter()
                .any(|s| s.slot_id == "1-1" && s.is_locked),
            "1-1 档位应处于锁定态"
        );
        vm.dispatch(UiCommand::RequestDeleteSlot("1-2".into()), None);
        assert!(vm.ui.confirm.is_some(), "点击删除 1-2 应弹出删除存档确认弹窗");
        let _ = snap("06b_save_locked_and_confirm.png", &vm, &mut ui, &mut renderer);
        vm.dispatch(UiCommand::ConfirmCancel, None);

        // 7. 打开历史记录界面
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::History), None);
        assert!(!vm.ui.history.is_empty(), "推进 cp0_001 后历史记录不应为空");
        let _ = snap("07_history.png", &vm, &mut ui, &mut renderer);

        // 8. 全局深色模式下对白屏（#597784 / #181A1B + 反白名牌 + 冷调 back.svg + 50% 对话框不透明度）
        vm.dispatch(UiCommand::CloseOverlay, None);
        if !vm.ui.choices.is_empty() {
            vm.dispatch(UiCommand::Choose(0), None);
        }
        // 推进至带说话人名牌的 ADV 对白句，直观验证反白名牌（纯白底+纯黑字）与 50% 不透明度
        for _ in 0..40 {
            if vm.is_waiting_transition() || vm.has_active_pause() {
                vm.tick(0.5);
                continue;
            }
            if vm.ui.dialogue.visible
                && vm.ui.dialogue.nvl_mode.is_none()
                && !vm.ui.dialogue.speaker.is_empty()
                && !vm.ui.dialogue.full_text.is_empty()
            {
                if !vm.ui.dialogue.typewriter_done {
                    vm.dispatch(UiCommand::Advance, None);
                }
                break;
            }
            vm.dispatch(UiCommand::Advance, None);
        }
        if vm.ui.main_menu_theme_light {
            vm.dispatch(UiCommand::ToggleMainMenuTheme, None);
        }
        assert!(!vm.ui.main_menu_theme_light, "应处于全局深色模式");
        vm.dispatch(UiCommand::SetDialogOpacity(0.50), None);
        let _ = snap("08_global_dark_dialogue.png", &vm, &mut ui, &mut renderer);

        // 9. 全局深色 + 窗口模式 1088×576 居中浮层 + 右上角实时 FPS 徽章 + 动态 TypewriterPreview
        vm.dispatch(UiCommand::SetMenuDisplayMode("windowed".into()), None);
        vm.dispatch(UiCommand::SetShowFps(true), None);
        vm.dispatch(UiCommand::SetTextCps(35.0), None);
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Settings), None);
        vm.dispatch(UiCommand::SetSettingsTab("system".into()), None);
        // 用接近 60fps 帧步长推进约 0.55s，使 EMA FPS 稳定在 ~60 且 TypewriterPreview 正处于打字中段
        for _ in 0..34 {
            let _ = ui.build_frame(1.0 / 60.0, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        }
        let dark_win_out = ui.build_frame(1.0 / 60.0, (1280, 720), &vm.ui, &custom_ui, &mut renderer);
        let dark_win_png = renderer
            .render_offscreen_png(
                1280,
                720,
                Some(&vm.scene),
                Some(vm.assets.as_ref()),
                &dark_win_out.draw_commands,
            )
            .expect("render 09_global_dark_settings_windowed.png");
        assert!(dark_win_png.len() > 2_000);
        fs::write(dump_dir.join("09_global_dark_settings_windowed.png"), &dark_win_png)
            .expect("write 09_global_dark_settings_windowed.png");

        // 复原窗口/FPS/不透明度与浅色主题，便于后续流程图与鉴赏实机截屏
        vm.dispatch(UiCommand::SetMenuDisplayMode("fullscreen".into()), None);
        vm.dispatch(UiCommand::SetShowFps(false), None);
        vm.dispatch(UiCommand::SetDialogOpacity(0.90), None);
        vm.dispatch(UiCommand::ToggleMainMenuTheme, None);
        assert!(vm.ui.main_menu_theme_light);

        // 10. 真实 ActiveScreen::Flowchart 剧情流程图画面
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Flowchart), None);
        assert_eq!(vm.ui.screen, ActiveScreen::Flowchart);
        let _ = snap("10_flowchart.png", &vm, &mut ui, &mut renderer);

        // 11. 真实鉴赏 Tab 1：首位角色含叠加层姿势实时立绘舞台
        vm.set_dev_unlock_gallery(true);
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Gallery), None);
        vm.dispatch(UiCommand::GallerySetTab("characters".into()), None);
        if let Some(first_ch) = vm.ui.gallery.catalog.characters.first().cloned() {
            vm.dispatch(UiCommand::GallerySelectChar(first_ch.id.clone()), None);
            if let Some(pose) = first_ch
                .outfits
                .iter()
                .find(|o| o.overlay_path.is_some())
                .or_else(|| first_ch.outfits.first())
            {
                vm.dispatch(UiCommand::GallerySelectPose(pose.id.clone()), None);
            }
            if let Some(expr) = first_ch.expressions.first() {
                vm.dispatch(UiCommand::GallerySelectExpr(expr.id.clone()), None);
            }
        }
        assert!(
            vm.ui.gallery.active_character().is_some(),
            "鉴赏角色列表不应为空"
        );
        let _ = snap("11_gallery_characters.png", &vm, &mut ui, &mut renderer);

        // 12. 真实鉴赏 Tab 2：真实解码的 GIF 表情包网格
        vm.dispatch(UiCommand::GallerySetTab("stickers".into()), None);
        assert!(
            !vm.ui.gallery.catalog.stickers.is_empty(),
            "SKS 测试工程表情包目录不应为空"
        );
        let _ = snap("12_gallery_stickers_gif.png", &vm, &mut ui, &mut renderer);

        // 13. 真实鉴赏 Tab 5：原声曲目列表 + 正在播放封面
        vm.dispatch(UiCommand::GallerySetTab("music".into()), None);
        assert!(
            !vm.ui.gallery.catalog.music.is_empty(),
            "SKS 测试工程原声曲目不应为空"
        );
        vm.dispatch(UiCommand::GalleryMusicPlayTrack(0), None);
        let _ = snap("13_gallery_music.png", &vm, &mut ui, &mut renderer);

        if let Some(d) = tmp_baked_dir {
            let _ = fs::remove_dir_all(d);
        }
        let _ = fs::remove_dir_all(&tmp_saves);
    }

    #[test]
    fn sks_runtime_loads_original_app_icon_and_scales_window_icon() {
        let Some(project_root) = test_sks_project_root() else {
            return;
        };
        let meta = ProjectMeta::load_or_default(&project_root);
        let tmp_saves = std::env::temp_dir().join(format!("saki_runtime_icon_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_saves);
        let storage = Box::new(LocalSaveStorage::new(tmp_saves.clone()).expect("tmp saves"));
        let vm = GameVm::load_project(project_root.clone(), storage).expect("load SKS project");

        let raw = load_runtime_icon_bytes(&vm, &project_root, &meta)
            .expect("SKS runtime icon bytes");
        let (rw, rh, _) = saki_assets::decode_rgba8(&raw).expect("decode raw SKS icon");
        assert!(rw > 0 && rh > 0);

        let (ww, wh, rgba) = load_runtime_window_icon(&vm, &project_root, &meta)
            .expect("SKS scaled window icon");
        assert!(ww <= 256 && wh <= 256 && ww > 0 && wh > 0);
        assert_eq!(rgba.len(), (ww * wh * 4) as usize);

        let _ = fs::remove_dir_all(&tmp_saves);
    }

    #[cfg(unix)]
    #[test]
    fn prepare_named_process_executable_creates_bundle_and_refreshes_hardlink() {
        use std::os::unix::fs::MetadataExt;

        let tmp = std::env::temp_dir().join(format!(
            "saki_runtime_proc_name_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("mkdir tmp");

        let src_exe = tmp.join("saki_runtime");
        fs::write(&src_exe, b"binary-v1").expect("write v1");
        let run_root = tmp.join(".saki_run");

        let dst_bin = prepare_named_process_executable(&src_exe, &run_root, "示例作品", "SampleApp")
            .expect("prepare bundle");

        #[cfg(target_os = "macos")]
        {
            assert!(
                dst_bin.ends_with("示例作品.app/Contents/MacOS/示例作品"),
                "unexpected macOS bundle bin: {}",
                dst_bin.display()
            );
            let plist = fs::read_to_string(run_root.join("示例作品.app/Contents/Info.plist"))
                .expect("read Info.plist");
            assert!(plist.contains("<key>CFBundleDisplayName</key>\n  <string>示例作品</string>"));
            assert!(plist.contains("<key>CFBundleName</key>\n  <string>示例作品</string>"));
            assert!(plist.contains("<key>CFBundleExecutable</key>\n  <string>示例作品</string>"));
            assert!(plist.contains(&format!(
                "<string>{}.dev.sampleapp</string>",
                default_brand_bundle_id()
            )));
        }
        #[cfg(not(target_os = "macos"))]
        assert!(dst_bin.ends_with("示例作品"));

        let src_meta1 = fs::metadata(&src_exe).expect("src meta1");
        let dst_meta1 = fs::metadata(&dst_bin).expect("dst meta1");
        assert_eq!(
            (src_meta1.dev(), src_meta1.ino()),
            (dst_meta1.dev(), dst_meta1.ino()),
            "应通过硬链接共享源可执行文件 inode"
        );

        // 模拟重新构建生成新 inode 后再次准备，应自动替换旧硬链接
        let src_v2 = tmp.join("saki_runtime_new");
        fs::write(&src_v2, b"binary-v2").expect("write v2");
        fs::rename(&src_v2, &src_exe).expect("replace src_exe");
        let dst_bin2 =
            prepare_named_process_executable(&src_exe, &run_root, "示例作品", "SampleApp")
                .expect("refresh bundle");
        assert_eq!(dst_bin2, dst_bin);
        let src_meta2 = fs::metadata(&src_exe).expect("src meta2");
        let dst_meta2 = fs::metadata(&dst_bin2).expect("dst meta2");
        assert_ne!(src_meta2.ino(), src_meta1.ino());
        assert_eq!(
            (src_meta2.dev(), src_meta2.ino()),
            (dst_meta2.dev(), dst_meta2.ino()),
            "源二进制替换新 inode 后硬链接应同步更新"
        );

        // 验证特殊 XML 字符转义与路径非法字符清理
        let esc_bin = prepare_named_process_executable(&src_exe, &run_root, "A & <B> / C", "A&B")
            .expect("prepare escaped title");
        assert_eq!(esc_bin.file_name().and_then(|s| s.to_str()), Some("A & _B_ _ C"));
        #[cfg(target_os = "macos")]
        {
            let esc_plist = fs::read_to_string(
                run_root.join("A & _B_ _ C.app/Contents/Info.plist"),
            )
            .expect("read escaped plist");
            assert!(esc_plist.contains("<string>A &amp; &lt;B&gt; / C</string>"));
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sks_native_menu_bar_structure_states_and_actions() {
        let Some(project_root) = test_sks_project_root() else {
            return;
        };
        let meta = ProjectMeta::load_or_default(&project_root);
        let tmp_saves =
            std::env::temp_dir().join(format!("saki_runtime_menu_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_saves);
        let storage = Box::new(LocalSaveStorage::new(tmp_saves.clone()).expect("tmp saves"));
        let vm = GameVm::load_project(project_root.clone(), storage).expect("load SKS project");
        let mut asset_roots = vec![meta.ui_src_dir.clone(), meta.game_dir.clone(), project_root.clone()];
        asset_roots.extend(meta.extra_asset_roots.clone());
        let ui = NativeUiRuntime::load(meta.ui_baked_dir.clone(), asset_roots).expect("load ui");

        let mut devtools_state = DevToolsState::default();
        devtools_state.sync_from_vm(&vm);
        let mut ctrl = RuntimeController {
            vm,
            ui: Some(ui),
            pixel_ui: None,
            custom_ui: CustomUiData::default(),
            video: create_default_video_player(),
            cinematic_video: create_default_video_player(),
            cinematic_active: false,
            last_cinematic_nonce: 0,
            window_occluded: false,
            video_paused_by_occlusion: false,
            cinematic_paused_by_occlusion: false,
            preferred_backend: GraphicsBackendChoice::Auto,
            backend_settings_path: tmp_saves.join("graphics_backend.json"),
            app_actions: Vec::new(),
            pending_commands: Vec::new(),
            initial_screen: None,
            auto_start: false,
            skip_splash: true,
            auto_advance_steps: 0,
            ctrl_held: false,
            super_held: false,
            hold_skip_sent: false,
            last_prefetched_pc: None,
            pointer_pos: [640.0, 360.0],
            hidden_ui_gesture: HiddenUiGestureState::new(),
            gallery_dragging: false,
            gallery_last_ptr: [640.0, 360.0],
            last_stage_click: None,
            flowchart_dragging: false,
            flowchart_last_ptr: [640.0, 360.0],
            last_flowchart_click: None,
            last_splash_click: None,
            standalone_mode: false,
            devtools_enabled: true,
            devtools_state,
            devtools_ui: DevToolsPanelUi::new(),
            pending_dev_actions: Vec::new(),
            file_watcher: None,
            ui_rebaking: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            dev_project_root: project_root,
            dev_project_meta: meta,
            saves_dir: tmp_saves.clone(),
            last_menu_state: None,
        };
        ctrl.vm.dismiss_splash();

        let bar = ctrl.menu_bar().expect("runtime menu bar");
        assert!(!bar.app_name.is_empty());
        assert!(bar.menus.iter().any(|m| {
            m.title == saki_app::APP_MENU_EXTRAS_TITLE
                && m.entries
                    .iter()
                    .any(|e| matches!(e, AppMenuEntry::Item { id, .. } if id == "app.settings"))
        }));
        let visible_titles: Vec<&str> = bar
            .menus
            .iter()
            .filter(|m| m.title != saki_app::APP_MENU_EXTRAS_TITLE)
            .map(|m| m.title.as_str())
            .collect();
        assert_eq!(visible_titles, vec!["游戏", "剧情", "视图", "窗口", "帮助"]);

        let has_item = |target_id: &str| {
            bar.menus.iter().any(|m| {
                m.entries
                    .iter()
                    .any(|e| matches!(e, AppMenuEntry::Item { id, .. } if id == target_id))
            })
        };
        assert!(has_item("story.flowchart"));
        assert!(has_item("story.gallery"));
        assert!(!has_item("help.open"), "无 help 屏幕时不应出现不存在的页面菜单");

        // 主菜单状态：存档 / 回退 / 自动播放不可用
        let find_state = |states: &[(&'static str, AppMenuItemState)], key: &str| {
            states
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| *v)
                .expect("menu state present")
        };
        let main_states = RuntimeController::build_menu_item_states(ctrl.menu_snapshot());
        assert!(!find_state(&main_states, "game.save").enabled);
        assert!(!find_state(&main_states, "story.rollback").enabled);
        assert!(!find_state(&main_states, "story.toggle_auto").enabled);
        assert!(!find_state(&main_states, "view.toggle_theme").checked);

        // 开始游戏并跳过片头进入对白态，切换主题与静音
        ctrl.vm.start_new_game();
        for _ in 0..98 {
            ctrl.vm.tick(0.1);
        }
        ctrl.vm.dispatch(UiCommand::ToggleMainMenuTheme, None);
        ctrl.vm.dispatch(UiCommand::SetAllMuted(true), None);
        let dlg_states = RuntimeController::build_menu_item_states(ctrl.menu_snapshot());
        assert!(find_state(&dlg_states, "game.save").enabled);
        assert!(find_state(&dlg_states, "story.rollback").enabled);
        assert!(find_state(&dlg_states, "story.toggle_auto").enabled);
        assert!(find_state(&dlg_states, "view.toggle_theme").checked);
        assert!(find_state(&dlg_states, "view.toggle_mute").checked);

        // 验证菜单动作分发
        ctrl.on_menu_action("app.settings");
        ctrl.on_menu_action("game.save");
        ctrl.on_menu_action("story.toggle_auto");
        ctrl.on_menu_action("story.flowchart");
        ctrl.on_menu_action("story.gallery");
        ctrl.on_menu_action("view.toggle_fullscreen");
        ctrl.on_menu_action("window.minimize");
        assert!(ctrl.pending_commands.contains(&UiCommand::OpenScreen(ActiveScreen::Settings)));
        assert!(ctrl.pending_commands.contains(&UiCommand::OpenScreen(ActiveScreen::Save)));
        assert!(ctrl.pending_commands.contains(&UiCommand::ToggleAuto));
        assert!(ctrl.pending_commands.contains(&UiCommand::OpenScreen(ActiveScreen::Flowchart)));
        assert!(ctrl.pending_commands.contains(&UiCommand::OpenScreen(ActiveScreen::Gallery)));
        assert!(ctrl.pending_commands.contains(&UiCommand::SetFullscreen(true)));
        assert!(matches!(ctrl.app_actions.last(), Some(AppAction::MinimizeWindow)));

        let _ = fs::remove_dir_all(&tmp_saves);
    }

    #[test]
    fn runtime_controller_defaults_to_aspect_locked_window_for_declarative_ui() {
        let Some(project_root) = test_sks_project_root() else {
            return;
        };
        let meta = ProjectMeta::load_or_default(&project_root);
        let tmp_saves = env::temp_dir().join(format!(
            "saki_runtime_aspect_default_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_saves);
        let storage = Box::new(LocalSaveStorage::new(tmp_saves.clone()).expect("tmp saves"));
        let vm = GameVm::load_project(project_root.clone(), storage).expect("load SKS project");

        let mut ctrl = RuntimeController {
            vm,
            ui: None,
            pixel_ui: None,
            custom_ui: CustomUiData::default(),
            video: create_default_video_player(),
            cinematic_video: create_default_video_player(),
            cinematic_active: false,
            last_cinematic_nonce: 0,
            window_occluded: false,
            video_paused_by_occlusion: false,
            cinematic_paused_by_occlusion: false,
            preferred_backend: GraphicsBackendChoice::Auto,
            backend_settings_path: tmp_saves.join("graphics_backend.json"),
            app_actions: Vec::new(),
            pending_commands: Vec::new(),
            initial_screen: None,
            auto_start: false,
            skip_splash: true,
            auto_advance_steps: 0,
            ctrl_held: false,
            super_held: false,
            hold_skip_sent: false,
            last_prefetched_pc: None,
            pointer_pos: [640.0, 360.0],
            hidden_ui_gesture: HiddenUiGestureState::new(),
            gallery_dragging: false,
            gallery_last_ptr: [640.0, 360.0],
            last_stage_click: None,
            flowchart_dragging: false,
            flowchart_last_ptr: [640.0, 360.0],
            last_flowchart_click: None,
            last_splash_click: None,
            standalone_mode: false,
            devtools_enabled: false,
            devtools_state: DevToolsState::default(),
            devtools_ui: DevToolsPanelUi::new(),
            pending_dev_actions: Vec::new(),
            file_watcher: None,
            ui_rebaking: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            dev_project_root: project_root,
            dev_project_meta: meta,
            saves_dir: tmp_saves.clone(),
            last_menu_state: None,
        };

        // 1. 声明式 UI 默认即为锁比例 16:9，初始尺寸 1280×720
        ctrl.vm.ui.settings.aspect_ratio = "16:9".into();
        assert!((ctrl.keep_window_aspect().expect("default aspect locked") - (16.0 / 9.0)).abs() < 1e-4);
        assert_eq!(ctrl.initial_size(), (1280, 720));

        // 2. 切换为 16:10 / 5:4 后，锁比例与初始尺寸即时跟随目标比例
        ctrl.vm.ui.settings.aspect_ratio = "16:10".into();
        assert!((ctrl.keep_window_aspect().expect("16:10 locked") - 1.6).abs() < 1e-4);
        assert_eq!(ctrl.initial_size(), (1152, 720));

        ctrl.vm.ui.settings.aspect_ratio = "5:4".into();
        assert!((ctrl.keep_window_aspect().expect("5:4 locked") - 1.25).abs() < 1e-4);
        assert_eq!(ctrl.initial_size(), (900, 720));

        // 3. 显式设为 free / auto 时解除比例锁定
        ctrl.vm.ui.settings.aspect_ratio = "free".into();
        assert!(ctrl.keep_window_aspect().is_none());
        assert_eq!(ctrl.initial_size(), (1280, 720));

        ctrl.vm.ui.settings.aspect_ratio = "auto".into();
        assert!(ctrl.keep_window_aspect().is_none());

        // 4. 空串或无效值回退到项目逻辑画布默认比例（16:9）
        ctrl.vm.ui.settings.aspect_ratio = "".into();
        let (vw, vh) = ctrl.vm.project_config.virtual_canvas_size();
        assert!((ctrl.keep_window_aspect().expect("fallback canvas aspect") - (vw / vh)).abs() < 1e-4);

        let _ = fs::remove_dir_all(&tmp_saves);
    }
}
