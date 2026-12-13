//! SakiEngine2 图形启动器与独立创作工作台（Unity Hub / Blockbench / VS Code Dark Modern 护眼扁平桌面界面）。
//!
//! 架构说明：
//! - 启动器本体（项目中心）与独立工作台窗口均由自研 `NativeUiRuntime` 渲染；
//! - 在启动器点击「打开工作台」会像 Unity Hub / Godot 一样独立弹出新的工作台窗口进程（`--workbench --project <path>`）；
//! - 工作台采用「左侧资源树 + 中上 16:9 实时舞台 + 中下美术素材缩略图/宽屏双列舞台调试器 + 右侧全高竖向 .rpy 剧本编辑器」布局；
//! - 工作台顶部菜单栏在 macOS 直接注册系统原生 `NSMenu`，在 Windows/Linux 窗口左上角自绘同源扁平菜单栏。

#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

#[allow(dead_code)]
mod generated_ui;
mod asset_browser;
mod brand;
mod discovery;
mod embedded_game;
mod localization_panel;
mod menu_bar_ui;
mod stage_config_editor;
mod tasks;
mod theme;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Local;
use saki_app::{
    AppAction, AppController, AppKey, AppMenu, AppMenuBar, AppMenuEntry, AppMenuShortcut,
    AppModifiers, PointerButton, USES_NATIVE_SYSTEM_MENU_BAR, copy_to_clipboard,
    detect_system_dark_mode, open_in_os, paste_from_clipboard, run_app,
};
use saki_assets::{AssetStore, ProjectMeta};
use saki_code_editor::{EditorEvent, EditorTheme, RpyCodeEditor, SksStudioEdit};
use saki_devtools::{
    DevTab, DevToolsAction, DevToolsPanelUi, DevToolsState, DevToolsTheme, SnippetKind,
    StudioEditOp, apply_devtools_action, generate_script_snippet, render_devtools_panel,
};
use saki_renderer::{SakiRenderer, TextureKey, UiDrawCommand, ViewportFit};
use saki_scene::{VIRTUAL_HEIGHT, VIRTUAL_WIDTH};
use saki_script::convert::{ConvertOptions, ConvertSeverity, ConvertTarget, convert_script_text};
use saki_script::{
    ScriptFormat, delete_animation_in_sks_text, delete_pose_in_sks_text, detect_script_format,
    upsert_animation_in_sks_text, upsert_pose_in_sks_text,
};
use saki_steam::{SteamAchievementInfo, read_project_steam_appid};
use saki_ui_compiler::{
    BakeOptions, UiDevServerHandle, bake_ui, build_ai_handoff_prompt, find_manifest_path_in_dir,
    generate_ui_authoring_spec, load_manifest_from_dir, ui_check,
};
use saki_ui_native::{CustomListItem, CustomUiData, NativeUiRuntime};
use saki_vm::{
    ActiveScreen, DialogueSearchHit, GraphicsBackendChoice, ToastNotice, UiCommand, UiState,
};

use asset_browser::{AssetBrowser, AssetBrowserEvent};
use discovery::{
    LauncherDiscoveryContext, current_exe_bundle_resources_dir, discover_projects_with_context,
    parse_discovery_cli_args,
};
use embedded_game::{EmbeddedGameSession, VIEWPORT_TEX_NAME};
use localization_panel::{LocPanelEvent, LocalizationPanel};
use menu_bar_ui::{CustomMenuBarUi, TitleBarEvent};
use stage_config_editor::{StageConfigEditor, StageConfigEditorEvent};
use tasks::{BackgroundTaskRunner, EnvStatus, TaskEvent};
use theme::{AppearanceMode, LauncherPrefs, LauncherThemePreset, ResolvedLauncherTheme};

const ALL_EXPORT_TARGETS: &[&str] = &["macos-arm64", "windows-x64", "linux-x64", "web"];

// 与 launcher_ui_src/style.css 像素级 1:1 对齐的沉浸式全幅工作台嵌入矩形
const BASE_VIEWPORT_RECT: [f32; 4] = [192.0, 42.0, 592.0, 333.0];
const BASE_CENTER_DOCK_RECT: [f32; 4] = [184.0, 396.0, 608.0, 324.0];
const BASE_RIGHT_EDITOR_RECT: [f32; 4] = [793.0, 68.0, 487.0, 652.0];
const FULLSCREEN_RIGHT_EDITOR_RECT: [f32; 4] = [0.0, 68.0, 1280.0, 652.0];
const EDITOR_LIVE_PREVIEW_DEBOUNCE_MS: u64 = 250;

fn summarize_live_preview_error(err: &str) -> String {
    let one_line = err.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX_CHARS: usize = 48;
    let mut out = String::new();
    for (idx, ch) in one_line.chars().enumerate() {
        if idx >= MAX_CHARS {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

struct LauncherApp {
    workspace_root: PathBuf,
    discovery_ctx: LauncherDiscoveryContext,
    projects: Vec<ProjectMeta>,
    project_icon_cache: BTreeMap<PathBuf, Option<String>>,
    selected_idx: usize,

    // ─── 启动器项目中心 / 独立工作台窗口模式 ───
    in_workbench: bool,
    active_tab: String,
    launch_backend: String,
    search_query: String,
    logs: Vec<String>,
    last_build_result: String,

    dev_server: Option<UiDevServerHandle>,
    ui_state: UiState,
    custom_data: CustomUiData,
    ui_runtime: NativeUiRuntime,
    pending_commands: Vec<UiCommand>,
    app_actions: Vec<AppAction>,
    active_backend_name: String,
    status_poll_timer: f32,
    launcher_prefs: LauncherPrefs,
    system_is_dark: bool,

    // ─── 双轨工具链体检与后台任务 ───
    export_targets: BTreeSet<String>,
    export_pack: bool,
    env_status: EnvStatus,
    tasks: BackgroundTaskRunner,

    // ─── Steam 成就管理（纯 Rust 原生 librenpy_steam） ───
    ach_request_id: u64,
    ach_project_path: Option<PathBuf>,
    ach_busy: bool,
    ach_status_msg: String,
    ach_rows: Vec<SteamAchievementInfo>,
    ach_selected: BTreeSet<String>,

    // ─── 独立创作工作台内部引擎与编辑组件 ───
    full_projects_discovered: bool,
    game: Option<EmbeddedGameSession>,
    game_project_idx: Option<usize>,
    workbench_loader: Option<(
        usize,
        String,
        std::sync::mpsc::Receiver<std::result::Result<(EmbeddedGameSession, LocalizationPanel), String>>,
    )>,
    workbench_load_error: Option<String>,
    wb_exp_tab: String,   // "scripts" | "labels" | "search"
    wb_right_tab: String, // "editor" | "localization" | "assets" | "vars" | "terminal"
    wb_editor_fullscreen: bool,
    wb_search_query: String,
    wb_search_hits: Vec<DialogueSearchHit>,
    asset_browser: AssetBrowser,
    localization_panel: LocalizationPanel,
    dev_state: DevToolsState,
    dev_ui: DevToolsPanelUi,
    stage_config_editor: StageConfigEditor,
    stage_editor_preview_tag: Option<String>,
    stage_editor_preview_spawned: bool,
    custom_menu_ui: CustomMenuBarUi,
    force_custom_menu_bar: bool,
    window_scale_factor: f32,
    window_fullscreen: bool,
    pointer_in_top_bar: bool,
    viewport_focused: bool,
    code_editor: RpyCodeEditor,
    editor_live_preview_file: Option<String>,
    editor_live_preview_rev: u64,
    editor_live_preview_deadline: Option<Instant>,
    editor_live_preview_had_error: bool,
    last_exec_loc: Option<(String, usize)>,
    last_editor_synced_exec_loc: Option<(String, usize)>,
    last_pixel_scale: [f32; 2],
    pointer: [f32; 2],
    pending_dev_actions: Vec<DevToolsAction>,
    saves_dir_override: Option<PathBuf>,
}

impl LauncherApp {
    fn new(
        workspace_root: PathBuf,
        ui_runtime: NativeUiRuntime,
        initial_tab: Option<String>,
        open_workbench_mode: bool,
        initial_project: Option<String>,
        auto_start_preview: bool,
        saves_dir_override: Option<PathBuf>,
    ) -> Self {
        let discovery_ctx = LauncherDiscoveryContext::for_launcher_root(workspace_root);
        Self::new_with_discovery(
            discovery_ctx,
            ui_runtime,
            initial_tab,
            open_workbench_mode,
            initial_project,
            auto_start_preview,
            saves_dir_override,
        )
    }

    fn new_with_discovery(
        discovery_ctx: LauncherDiscoveryContext,
        ui_runtime: NativeUiRuntime,
        initial_tab: Option<String>,
        open_workbench_mode: bool,
        initial_project: Option<String>,
        auto_start_preview: bool,
        saves_dir_override: Option<PathBuf>,
    ) -> Self {
        let open_wb_immediately = open_workbench_mode
            || initial_tab
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("workbench"));

        // 快速路径：当 `--workbench --project <本地目录>` 已经给出精确项目路径时，
        // 直接加载该目标工程元数据，跳过启动阻塞路径上的全仓多项目扫描（切回项目中心时再按需补齐）。
        let direct_wb_meta = if open_wb_immediately {
            initial_project
                .as_deref()
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
                .and_then(|p| ProjectMeta::load(&p))
        } else {
            None
        };

        let (
            workspace_root,
            mut projects,
            loaded_config_path,
            discovery_warnings,
            mut selected_idx,
            full_projects_discovered,
        ) = if let Some(meta) = direct_wb_meta {
            (
                discovery_ctx.launcher_root.clone(),
                vec![meta],
                None,
                Vec::new(),
                0usize,
                false,
            )
        } else {
            let t_discover = Instant::now();
            let discovered = discover_projects_with_context(&discovery_ctx);
            log_startup_timing("launcher.discover_projects", t_discover);
            (
                discovered.effective_workspace_root,
                discovered.projects,
                discovered.loaded_config_path,
                discovered.warnings,
                discovered.default_project_idx.unwrap_or(0usize),
                true,
            )
        };

        // 若命令行指定了 --project <路径或名称>，精准定位（若不在发现列表则直接加载）；
        // 否则若 saki_launcher.json 配置了 default_project，则初始选中该项目（不强制跳进 workbench）。
        if full_projects_discovered {
            if let Some(req) = initial_project.as_deref() {
                let req_path = PathBuf::from(req);
                let req_canon = req_path.canonicalize().ok();
                if let Some(pos) = projects.iter().position(|p| {
                    p.name.eq_ignore_ascii_case(req)
                        || p.display_name == req
                        || p.path == req_path
                        || req_canon
                            .as_ref()
                            .is_some_and(|rc| p.path.canonicalize().ok().as_ref() == Some(rc))
                }) {
                    selected_idx = pos;
                } else if req_path.is_dir() {
                    if let Some(meta) = ProjectMeta::load(&req_path) {
                        projects.insert(0, meta);
                        selected_idx = 0;
                    }
                }
            }
        }

        let mut ui_state = UiState::default();
        ui_state.screen = ActiveScreen::Launcher;
        ui_state.game_title = brand::BRAND_NAME.into();

        let active_tab = match initial_tab.as_deref() {
            Some("workbench") | Some("overview") | None => "projects".to_string(),
            Some("deps") | Some("release") | Some("export") => "build".to_string(),
            Some(other) => other.to_string(),
        };

        let mut tasks = BackgroundTaskRunner::new();
        tasks.spawn_probe_env(workspace_root.clone());

        let mut export_targets = BTreeSet::new();
        export_targets.insert(default_export_target().to_string());

        let launcher_prefs = LauncherPrefs::load();
        let t_dark = Instant::now();
        let system_is_dark = detect_system_dark_mode();
        log_startup_timing("launcher.detect_dark_mode", t_dark);
        let mut dev_ui = DevToolsPanelUi::new();
        dev_ui.set_allow_config_editing(true);
        let code_editor = RpyCodeEditor::new();

        let mut app = Self {
            workspace_root,
            discovery_ctx,
            projects,
            project_icon_cache: BTreeMap::new(),
            selected_idx,
            in_workbench: false,
            active_tab,
            launch_backend: "auto".into(),
            search_query: String::new(),
            logs: Vec::new(),
            last_build_result: "尚未执行".into(),
            dev_server: None,
            ui_state,
            custom_data: CustomUiData::default(),
            ui_runtime,
            pending_commands: Vec::new(),
            app_actions: Vec::new(),
            active_backend_name: "Metal".into(),
            status_poll_timer: 0.0,
            launcher_prefs,
            system_is_dark,
            export_targets,
            export_pack: true,
            env_status: EnvStatus::default(),
            tasks,
            ach_request_id: 0,
            ach_project_path: None,
            ach_busy: false,
            ach_status_msg: "点击「刷新成就」通过 Rust 原生 Steam SDK 读取当前项目成就。".into(),
            ach_rows: Vec::new(),
            ach_selected: BTreeSet::new(),
            full_projects_discovered,
            game: None,
            game_project_idx: None,
            workbench_loader: None,
            workbench_load_error: None,
            wb_exp_tab: "scripts".into(),
            wb_right_tab: "editor".into(),
            wb_editor_fullscreen: false,
            wb_search_query: String::new(),
            wb_search_hits: Vec::new(),
            asset_browser: AssetBrowser::new(),
            localization_panel: LocalizationPanel::new(),
            dev_state: DevToolsState::default(),
            dev_ui,
            stage_config_editor: StageConfigEditor::new(),
            stage_editor_preview_tag: None,
            stage_editor_preview_spawned: false,
            custom_menu_ui: CustomMenuBarUi::new(),
            force_custom_menu_bar: false,
            window_scale_factor: 1.0,
            window_fullscreen: false,
            pointer_in_top_bar: false,
            viewport_focused: false,
            code_editor,
            editor_live_preview_file: None,
            editor_live_preview_rev: 0,
            editor_live_preview_deadline: None,
            editor_live_preview_had_error: false,
            last_exec_loc: None,
            last_editor_synced_exec_loc: None,
            last_pixel_scale: [1.0, 1.0],
            pointer: [640.0, 360.0],
            pending_dev_actions: Vec::new(),
            saves_dir_override,
        };

        app.push_log(&format!("{} 已就绪（原生 GPU 渲染）", brand::BRAND_NAME));
        if let Some(cfg_path) = loaded_config_path {
            app.push_log(&format!("已加载启动器配置: {}", cfg_path.display()));
        }
        for w in discovery_warnings {
            app.push_log(&format!("[配置警告] {w}"));
        }
        if let Some(p) = app.selected_project() {
            app.push_log(&format!(
                "当前项目: {} ({})",
                p.display_name,
                p.path.display()
            ));
        }
        if auto_start_preview {
            app.start_ui_dev_server();
        }
        app.apply_launcher_theme();
        if open_wb_immediately {
            #[cfg(test)]
            app.enter_workbench();
            #[cfg(not(test))]
            app.enter_workbench_async();
        }
        app.sync_ui_state();
        app
    }

    fn resolved_theme(&self) -> ResolvedLauncherTheme {
        self.launcher_prefs.resolve(self.system_is_dark)
    }

    fn sync_theme_ui_fields(&mut self) {
        let c = &mut self.ui_state.custom;
        c.insert(
            "theme_preset".into(),
            self.launcher_prefs.theme_preset.as_str().into(),
        );
        c.insert(
            "theme_preset_label".into(),
            self.launcher_prefs.theme_preset.display_label().into(),
        );
        c.insert(
            "appearance_mode".into(),
            self.launcher_prefs.appearance_mode.as_str().into(),
        );
        c.insert(
            "appearance_label".into(),
            self.launcher_prefs.appearance_mode.display_label().into(),
        );
    }

    fn apply_launcher_theme(&mut self) {
        let resolved = self.resolved_theme();
        self.ui_runtime
            .set_custom_color_remap(resolved.ui_color_remap());
        self.custom_menu_ui
            .set_palette(resolved.menu_bar_palette());
        self.asset_browser
            .set_palette(resolved.asset_browser_palette());
        self.localization_panel
            .set_palette(resolved.localization_palette());
        let (ed_theme, dev_theme) = match (resolved.preset, resolved.is_dark) {
            (LauncherThemePreset::Classic, false) => (EditorTheme::Light, DevToolsTheme::Light),
            (LauncherThemePreset::Classic, true) => (EditorTheme::Dark, DevToolsTheme::Dark),
            (LauncherThemePreset::Misarin, false) => {
                (EditorTheme::MisarinLight, DevToolsTheme::MisarinLight)
            }
            (LauncherThemePreset::Misarin, true) => {
                (EditorTheme::MisarinDark, DevToolsTheme::MisarinDark)
            }
        };
        self.code_editor.set_theme(ed_theme);
        self.dev_ui.set_theme(dev_theme);
        self.stage_config_editor.set_theme(dev_theme);
        self.sync_theme_ui_fields();
    }

    fn set_theme_preset(&mut self, preset: LauncherThemePreset) {
        if self.launcher_prefs.theme_preset != preset {
            self.launcher_prefs.theme_preset = preset;
            let _ = self.launcher_prefs.save();
            self.apply_launcher_theme();
        }
    }

    fn set_appearance_mode(&mut self, mode: AppearanceMode) {
        if self.launcher_prefs.appearance_mode != mode {
            self.launcher_prefs.appearance_mode = mode;
            let _ = self.launcher_prefs.save();
            self.apply_launcher_theme();
        }
    }

    fn shows_win_caption_buttons(&self) -> bool {
        !USES_NATIVE_SYSTEM_MENU_BAR || self.force_custom_menu_bar
    }

    fn uses_custom_inline_menu_bar(&self) -> bool {
        self.shows_win_caption_buttons()
    }

    fn compute_top_bar_inset_px(show_bar: bool, target_h: u32, scale_factor: f32) -> f32 {
        if !show_bar || target_h <= 1 {
            return 0.0;
        }
        let sf = scale_factor.clamp(0.5, 8.0);
        let desired = (menu_bar_ui::TITLE_BAR_HEIGHT * sf).round();
        let max_inset = ((target_h.saturating_sub(1)) as f32).min(target_h as f32 * 0.25);
        desired.clamp(0.0, max_inset.max(0.0))
    }

    fn active_top_bar_inset_px(&self, target_size: (u32, u32)) -> f32 {
        Self::compute_top_bar_inset_px(
            self.shows_win_caption_buttons() && !self.window_fullscreen,
            target_size.1,
            self.window_scale_factor,
        )
    }

    fn viewport_rect(&self) -> [f32; 4] {
        BASE_VIEWPORT_RECT
    }

    fn center_dock_rect(&self) -> [f32; 4] {
        BASE_CENTER_DOCK_RECT
    }

    fn is_editor_fullscreen(&self) -> bool {
        self.in_workbench && self.wb_right_tab == "editor" && self.wb_editor_fullscreen
    }

    fn set_editor_fullscreen(&mut self, fullscreen: bool) {
        if fullscreen {
            if self.wb_right_tab != "editor" {
                self.switch_right_tab("editor");
            }
            self.wb_editor_fullscreen = true;
            self.blur_viewport();
            self.ui_runtime.clear_focus();
            self.asset_browser.filter_focused = false;
            self.localization_panel.clear_focus();
            self.code_editor.focused = true;
        } else {
            self.wb_editor_fullscreen = false;
        }
        self.sync_workbench_ui_fields();
    }

    fn toggle_editor_fullscreen(&mut self) {
        let next = !self.is_editor_fullscreen();
        self.set_editor_fullscreen(next);
    }

    fn right_editor_rect(&self) -> [f32; 4] {
        if self.is_editor_fullscreen() {
            FULLSCREEN_RIGHT_EDITOR_RECT
        } else {
            BASE_RIGHT_EDITOR_RECT
        }
    }

    fn ordered_export_targets(&self) -> Vec<String> {
        let mut out: Vec<String> = ALL_EXPORT_TARGETS
            .iter()
            .filter(|t| self.export_targets.contains(**t))
            .map(|t| (*t).to_string())
            .collect();
        for t in &self.export_targets {
            if !out.iter().any(|x| x == t) {
                out.push(t.clone());
            }
        }
        if out.is_empty() {
            out.push(default_export_target().to_string());
        }
        out
    }

    fn current_project_steam_appid(&self) -> Option<u32> {
        let p = self.selected_project()?;
        read_project_steam_appid(&p.path, &p.game_dir, &p.extra_asset_roots)
    }

    fn reset_achievements_for_project_switch(&mut self) {
        self.ach_request_id = self.ach_request_id.wrapping_add(1);
        self.ach_project_path = None;
        self.ach_busy = false;
        self.ach_rows.clear();
        self.ach_selected.clear();
        self.ach_status_msg = "点击「刷新成就」通过 Rust 原生 Steam SDK 读取当前项目成就。".into();
        if self.active_tab == "achievements" {
            self.trigger_steam_achievements(Vec::new());
        }
    }

    fn trigger_steam_achievements(&mut self, clear_ids: Vec<String>) {
        let Some(proj) = self.selected_project().cloned() else {
            return;
        };
        let app_id = read_project_steam_appid(&proj.path, &proj.game_dir, &proj.extra_asset_roots);
        if app_id.is_none() {
            self.ach_request_id = self.ach_request_id.wrapping_add(1);
            self.ach_project_path = Some(proj.path.clone());
            self.ach_busy = false;
            self.ach_rows.clear();
            self.ach_selected.clear();
            self.ach_status_msg =
                "当前项目未配置 steam_appid.txt，跳过 Steam 成就读取。".into();
            return;
        }
        let Some(cli) = find_sibling_binary("saki_cli", &self.workspace_root) else {
            self.ach_busy = false;
            self.ach_status_msg = "未找到 saki_cli，无法执行 Steam 成就查询。".into();
            self.show_toast("未找到 saki_cli");
            return;
        };
        self.ach_request_id = self.ach_request_id.wrapping_add(1);
        self.ach_project_path = Some(proj.path.clone());
        self.ach_busy = true;
        self.ach_status_msg = if clear_ids.is_empty() {
            format!(
                "正在连接 Steam 读取 {} 的成就状态 (App ID {})...",
                proj.display_name,
                app_id.unwrap()
            )
        } else {
            format!("正在清除选中的 {} 项 Steam 成就并同步云端...", clear_ids.len())
        };
        self.tasks.spawn_steam_achievements(
            cli,
            self.ach_request_id,
            proj.path,
            clear_ids,
        );
    }

    fn map_to_viewport_coords(&self, vx: f32, vy: f32) -> (f32, f32) {
        let vr = self.viewport_rect();
        let (lw, lh) = self
            .game
            .as_ref()
            .map(|g| g.logical_size())
            .unwrap_or((VIRTUAL_WIDTH, VIRTUAL_HEIGHT));
        let gx = ((vx - vr[0]) / vr[2]) * lw;
        let gy = ((vy - vr[1]) / vr[3]) * lh;
        (gx.clamp(0.0, lw), gy.clamp(0.0, lh))
    }

    /// 像 Unity Hub / Blockbench 一样独立弹出新的创作工作台窗口进程，不覆盖启动器项目中心。
    fn spawn_workbench_window_for(&mut self, idx: usize) {
        if idx < self.projects.len() {
            self.selected_idx = idx;
        }
        let Some(p) = self.selected_project().cloned() else {
            return;
        };
        let Ok(exe) = env::current_exe() else {
            self.enter_workbench();
            return;
        };
        let mut cmd = Command::new(&exe);
        cmd.arg("--workbench").arg("--project").arg(&p.path);
        match cmd.spawn() {
            Ok(child) => {
                self.push_log(&format!(
                    "已在独立窗口打开「{}」工作台 (PID {})",
                    p.display_name,
                    child.id()
                ));
                self.show_toast(&format!("正在打开「{}」独立工作台窗口...", p.display_name));
            }
            Err(e) => {
                self.push_log(&format!("启动独立工作台进程失败，改为当前窗口打开: {e}"));
                self.enter_workbench();
            }
        }
    }

    /// 从独立工作台窗口打开（或新建）项目中心启动器窗口。
    fn spawn_hub_window(&mut self) {
        if let Ok(exe) = env::current_exe() {
            let mut cmd = Command::new(&exe);
            if let Some(cfg) = &self.discovery_ctx.cli_config {
                cmd.arg("--config").arg(cfg);
            }
            for root in &self.discovery_ctx.cli_scan_roots {
                cmd.arg("--scan-root").arg(root);
            }
            match cmd.spawn() {
                Ok(child) => {
                    self.push_log(&format!("已打开启动器项目中心窗口 (PID {})", child.id()));
                    self.show_toast("已打开项目中心窗口");
                    return;
                }
                Err(e) => {
                    self.push_log(&format!("打开项目中心窗口失败: {e}"));
                }
            }
        }
        self.exit_workbench(Some("projects"));
    }

    fn build_app_menu_bar(&self) -> AppMenuBar {
        let about_menu = AppMenu {
            title: "帮助".into(),
            entries: vec![AppMenuEntry::Item {
                id: "help.about".into(),
                label: format!("关于 {}", brand::BRAND_NAME),
                shortcut: None,
            }],
        };
        if self.in_workbench {
            AppMenuBar {
                app_name: brand::STUDIO_NAME.into(),
                about_credits: Some(brand::about_display_text()),
                about_version: Some(brand::BRAND_VERSION.into()),
                menus: vec![
                    AppMenu {
                        title: "文件".into(),
                        entries: vec![
                            AppMenuEntry::Item {
                                id: "file.save".into(),
                                label: "保存剧本并热重载".into(),
                                shortcut: Some(AppMenuShortcut::cmd("s")),
                            },
                            AppMenuEntry::Separator,
                            AppMenuEntry::Item {
                                id: "file.new_project".into(),
                                label: "新建 .rpy 项目".into(),
                                shortcut: Some(AppMenuShortcut::cmd("n")),
                            },
                            AppMenuEntry::Item {
                                id: "file.new_sks_project".into(),
                                label: "新建 .sks 项目".into(),
                                shortcut: Some(AppMenuShortcut::cmd_shift("n")),
                            },
                            AppMenuEntry::Item {
                                id: "file.open_hub".into(),
                                label: "打开项目中心".into(),
                                shortcut: Some(AppMenuShortcut::cmd_shift("p")),
                            },
                            AppMenuEntry::Item {
                                id: "file.open_project_dir".into(),
                                label: "在文件夹中显示项目".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Separator,
                            AppMenuEntry::Item {
                                id: "file.export".into(),
                                label: "导出独立发布版".into(),
                                shortcut: Some(AppMenuShortcut::cmd("e")),
                            },
                            AppMenuEntry::Item {
                                id: "file.open_dist".into(),
                                label: "打开导出目录 (dist)".into(),
                                shortcut: None,
                            },
                        ],
                    },
                    AppMenu {
                        title: "编辑".into(),
                        entries: vec![
                            AppMenuEntry::Item {
                                id: "edit.undo".into(),
                                label: "撤销".into(),
                                shortcut: Some(AppMenuShortcut::cmd("z")),
                            },
                            AppMenuEntry::Item {
                                id: "edit.redo".into(),
                                label: "重做".into(),
                                shortcut: Some(AppMenuShortcut::cmd_shift("z")),
                            },
                            AppMenuEntry::Separator,
                            AppMenuEntry::Item {
                                id: "edit.find".into(),
                                label: "在剧本中查找".into(),
                                shortcut: Some(AppMenuShortcut::cmd("f")),
                            },
                            AppMenuEntry::Item {
                                id: "edit.select_all".into(),
                                label: "全选".into(),
                                shortcut: Some(AppMenuShortcut::cmd("a")),
                            },
                            AppMenuEntry::Separator,
                            AppMenuEntry::Item {
                                id: "edit.insert_snippet".into(),
                                label: "插入当前舞台指令到剧本".into(),
                                shortcut: None,
                            },
                        ],
                    },
                    AppMenu {
                        title: "视图".into(),
                        entries: vec![
                            AppMenuEntry::Item {
                                id: "view.assets".into(),
                                label: "美术素材库".into(),
                                shortcut: Some(AppMenuShortcut::cmd("1")),
                            },
                            AppMenuEntry::Item {
                                id: "view.devtools".into(),
                                label: "舞台调试器".into(),
                                shortcut: Some(AppMenuShortcut::cmd("2")),
                            },
                            AppMenuEntry::Separator,
                            AppMenuEntry::Item {
                                id: "view.editor".into(),
                                label: "剧本编辑器".into(),
                                shortcut: Some(AppMenuShortcut::cmd("3")),
                            },
                            AppMenuEntry::Item {
                                id: "view.editor_fullscreen".into(),
                                label: if self.is_editor_fullscreen() {
                                    "退出剧本全屏".into()
                                } else {
                                    "剧本编辑器全屏".into()
                                },
                                shortcut: None,
                            },
                            AppMenuEntry::Item {
                                id: "view.localization".into(),
                                label: "多语言编辑器".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Item {
                                id: "view.vars".into(),
                                label: "变量监视".into(),
                                shortcut: Some(AppMenuShortcut::cmd("4")),
                            },
                            AppMenuEntry::Item {
                                id: "view.logs".into(),
                                label: "日志输出".into(),
                                shortcut: Some(AppMenuShortcut::cmd("5")),
                            },
                            AppMenuEntry::Separator,
                            AppMenuEntry::Item {
                                id: "view.exp_scripts".into(),
                                label: "资源树：脚本".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Item {
                                id: "view.exp_labels".into(),
                                label: "资源树：标签".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Item {
                                id: "view.exp_search".into(),
                                label: "资源树：搜索台词".into(),
                                shortcut: None,
                            },
                        ],
                    },
                    AppMenu {
                        title: "运行".into(),
                        entries: vec![
                            AppMenuEntry::Item {
                                id: "run.toggle_play".into(),
                                label: "播放 / 暂停".into(),
                                shortcut: Some(AppMenuShortcut::cmd("p")),
                            },
                            AppMenuEntry::Item {
                                id: "run.step_advance".into(),
                                label: "下一句".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Item {
                                id: "run.step_rollback".into(),
                                label: "上一句".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Item {
                                id: "run.hot_reload".into(),
                                label: "剧本与贴图热重载".into(),
                                shortcut: Some(AppMenuShortcut::cmd_shift("r")),
                            },
                            AppMenuEntry::Item {
                                id: "run.reset_title".into(),
                                label: "返回标题画面".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Separator,
                            AppMenuEntry::Item {
                                id: "run.launch_game".into(),
                                label: "启动独立游戏窗口".into(),
                                shortcut: Some(AppMenuShortcut::cmd("r")),
                            },
                        ],
                    },
                    AppMenu {
                        title: "工具".into(),
                        entries: vec![
                            AppMenuEntry::Item {
                                id: "tools.lint".into(),
                                label: "检查剧本语法 (.rpy/.sks)".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Item {
                                id: "tools.convert_project".into(),
                                label: "互转整个工程 (.sks ⇄ .rpy)".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Item {
                                id: "tools.convert_current".into(),
                                label: "转换当前脚本 (.sks ⇄ .rpy)".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Separator,
                            AppMenuEntry::Item {
                                id: "tools.ui_check".into(),
                                label: "静态检查 UI".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Item {
                                id: "tools.bake_ui".into(),
                                label: "烘焙纯数据 UI".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Item {
                                id: "tools.copy_ai".into(),
                                label: "复制 UI 规范给 AI".into(),
                                shortcut: None,
                            },
                        ],
                    },
                    about_menu,
                ],
            }
        } else {
            AppMenuBar {
                app_name: brand::BRAND_NAME.into(),
                about_credits: Some(brand::about_display_text()),
                about_version: Some(brand::BRAND_VERSION.into()),
                menus: vec![
                    AppMenu {
                        title: "文件".into(),
                        entries: vec![
                            AppMenuEntry::Item {
                                id: "file.new_project".into(),
                                label: "新建 .rpy 项目".into(),
                                shortcut: Some(AppMenuShortcut::cmd("n")),
                            },
                            AppMenuEntry::Item {
                                id: "file.new_sks_project".into(),
                                label: "新建 .sks 项目".into(),
                                shortcut: Some(AppMenuShortcut::cmd_shift("n")),
                            },
                            AppMenuEntry::Item {
                                id: "file.open_wb".into(),
                                label: "打开选中项目工作台".into(),
                                shortcut: Some(AppMenuShortcut::cmd("o")),
                            },
                            AppMenuEntry::Item {
                                id: "file.open_project_dir".into(),
                                label: "在文件夹中显示项目".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Separator,
                            AppMenuEntry::Item {
                                id: "file.export".into(),
                                label: "导出独立发布版".into(),
                                shortcut: Some(AppMenuShortcut::cmd("e")),
                            },
                        ],
                    },
                    AppMenu {
                        title: "视图".into(),
                        entries: vec![
                            AppMenuEntry::Item {
                                id: "hub.tab_projects".into(),
                                label: "项目".into(),
                                shortcut: Some(AppMenuShortcut::cmd("1")),
                            },
                            AppMenuEntry::Item {
                                id: "hub.tab_build".into(),
                                label: "构建与发布".into(),
                                shortcut: Some(AppMenuShortcut::cmd("2")),
                            },
                            AppMenuEntry::Item {
                                id: "hub.tab_achievements".into(),
                                label: "Steam 成就".into(),
                                shortcut: Some(AppMenuShortcut::cmd("3")),
                            },
                            AppMenuEntry::Item {
                                id: "hub.tab_ui_preview".into(),
                                label: "UI 预览".into(),
                                shortcut: Some(AppMenuShortcut::cmd("4")),
                            },
                            AppMenuEntry::Item {
                                id: "hub.tab_config".into(),
                                label: "引擎配置".into(),
                                shortcut: Some(AppMenuShortcut::cmd("5")),
                            },
                            AppMenuEntry::Item {
                                id: "hub.tab_terminal".into(),
                                label: "输出日志".into(),
                                shortcut: Some(AppMenuShortcut::cmd("6")),
                            },
                        ],
                    },
                    AppMenu {
                        title: "运行".into(),
                        entries: vec![
                            AppMenuEntry::Item {
                                id: "run.launch_game".into(),
                                label: "运行选中项目".into(),
                                shortcut: Some(AppMenuShortcut::cmd("r")),
                            },
                            AppMenuEntry::Item {
                                id: "tools.lint".into(),
                                label: "检查剧本语法 (.rpy/.sks)".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Item {
                                id: "tools.convert_project".into(),
                                label: "互转整个工程 (.sks ⇄ .rpy)".into(),
                                shortcut: None,
                            },
                            AppMenuEntry::Item {
                                id: "tools.bake_ui".into(),
                                label: "烘焙纯数据 UI".into(),
                                shortcut: None,
                            },
                        ],
                    },
                    about_menu,
                ],
            }
        }
    }

    fn dispatch_menu_action(&mut self, id: &str) {
        match id {
            "file.save" => {
                if self.in_workbench && self.wb_right_tab == "localization" {
                    self.save_localization_and_hot_reload();
                } else {
                    self.save_editor_and_hot_reload();
                }
            }
            "file.new_project" => self.handle_custom_action("new_project", None),
            "file.new_sks_project" => self.handle_custom_action("new_sks_project", None),
            "file.open_wb" => self.handle_custom_action("open_workbench", None),
            "file.open_hub" => self.spawn_hub_window(),
            "file.open_project_dir" => self.handle_custom_action("open_project_dir", None),
            "file.export" => self.handle_custom_action("export_release", None),
            "file.open_dist" => self.handle_custom_action("open_dist_dir", None),

            "edit.undo" => {
                self.wb_right_tab = "editor".into();
                self.code_editor.focused = true;
                if self.code_editor.undo() {
                    self.sync_workbench_ui_fields();
                }
            }
            "edit.redo" => {
                self.wb_right_tab = "editor".into();
                self.code_editor.focused = true;
                if self.code_editor.redo() {
                    self.sync_workbench_ui_fields();
                }
            }
            "edit.find" => {
                self.wb_right_tab = "editor".into();
                self.code_editor.focused = true;
                let evs = self.code_editor.on_key(
                    AppKey::Char("f".into()),
                    AppModifiers {
                        super_key: true,
                        ..Default::default()
                    },
                );
                self.handle_editor_events(evs);
            }
            "edit.select_all" => {
                self.wb_right_tab = "editor".into();
                self.code_editor.focused = true;
                let evs = self.code_editor.on_key(
                    AppKey::Char("a".into()),
                    AppModifiers {
                        super_key: true,
                        ..Default::default()
                    },
                );
                self.handle_editor_events(evs);
            }
            "edit.insert_snippet" => {
                if self.dev_state.script_syntax_sks {
                    if let Some(op) = self.dev_state.current_studio_edit_op() {
                        if matches!(op, StudioEditOp::SwitchPose { .. }) {
                            self.dev_state.pose_preview_active = false;
                            self.dev_state.pose_preview_char_tag = None;
                            self.dev_state.pose_preview_spawned = false;
                        }
                        if matches!(op, StudioEditOp::SwitchAnimation { .. }) {
                            self.dev_state.anim_preview_target = None;
                        }
                        self.pending_dev_actions
                            .push(DevToolsAction::ApplyStudioEdit(op));
                    } else {
                        let snippet = generate_script_snippet(&self.dev_state);
                        self.pending_dev_actions.push(DevToolsAction::InsertSnippet {
                            snippet,
                            auto_save_reload: self.dev_state.insert_auto_reload,
                        });
                    }
                } else {
                    let snippet = generate_script_snippet(&self.dev_state);
                    self.pending_dev_actions.push(DevToolsAction::InsertSnippet {
                        snippet,
                        auto_save_reload: self.dev_state.insert_auto_reload,
                    });
                }
            }

            "view.assets" => self.handle_custom_action("wb_right", Some("assets")),
            "view.devtools" => {
                self.wb_editor_fullscreen = false;
                self.dev_state.set_tab(DevTab::Speaker);
                self.sync_workbench_ui_fields();
            }
            "view.editor" => self.handle_custom_action("wb_right", Some("editor")),
            "view.editor_fullscreen" => self.toggle_editor_fullscreen(),
            "view.localization" => self.handle_custom_action("wb_right", Some("localization")),
            "view.vars" => self.handle_custom_action("wb_right", Some("vars")),
            "view.logs" => self.handle_custom_action("wb_right", Some("terminal")),
            "view.exp_scripts" => {
                self.wb_editor_fullscreen = false;
                self.handle_custom_action("wb_exp", Some("scripts"));
            }
            "view.exp_labels" => {
                self.wb_editor_fullscreen = false;
                self.handle_custom_action("wb_exp", Some("labels"));
            }
            "view.exp_search" => {
                self.wb_editor_fullscreen = false;
                self.handle_custom_action("wb_exp", Some("search"));
            }

            "run.toggle_play" => self.handle_custom_action("wb_toggle_play", None),
            "run.step_advance" => self.handle_custom_action("wb_step_advance", None),
            "run.step_rollback" => self.handle_custom_action("wb_step_rollback", None),
            "run.hot_reload" => self.handle_custom_action("wb_hot_reload", None),
            "run.reset_title" => self.handle_custom_action("wb_reset_title", None),
            "run.launch_game" => self.handle_custom_action("launch_game", None),

            "tools.lint" => self.handle_custom_action("lint_scripts", None),
            "tools.convert_project" => self.handle_custom_action("convert_scripts", None),
            "tools.convert_current" => self.convert_current_script_in_editor(),
            "tools.ui_check" => self.handle_custom_action("ui_check_now", None),
            "tools.bake_ui" => self.handle_custom_action("bake_ui", None),
            "tools.copy_ai" => self.handle_custom_action("copy_ai_prompt", None),

            "hub.tab_projects" => self.handle_custom_action("tab", Some("projects")),
            "hub.tab_build" => self.handle_custom_action("tab", Some("build")),
            "hub.tab_achievements" => self.handle_custom_action("tab", Some("achievements")),
            "hub.tab_ui_preview" => self.handle_custom_action("tab", Some("ui_preview")),
            "hub.tab_config" => self.handle_custom_action("tab", Some("config")),
            "hub.tab_terminal" => self.handle_custom_action("tab", Some("terminal")),
            "help.about" => self.show_about_info(),
            _ => {}
        }
    }

    fn show_about_info(&mut self) {
        let about = brand::about_display_text();
        let summary = if brand::ABOUT_TEXT.trim().is_empty() {
            format!("关于 {} v{}", brand::BRAND_NAME, brand::BRAND_VERSION)
        } else {
            format!(
                "关于 {} v{} — {}",
                brand::BRAND_NAME,
                brand::BRAND_VERSION,
                about
            )
        };
        self.push_log(&summary);
        self.show_toast(&about);
        #[cfg(not(test))]
        saki_app::menu::show_about_dialog(
            brand::BRAND_NAME,
            Some(brand::BRAND_VERSION),
            Some(&about),
        );
    }

    fn selected_project(&self) -> Option<&ProjectMeta> {
        self.projects.get(self.selected_idx)
    }

    fn push_log(&mut self, msg: &str) {
        let ts = Local::now().format("%H:%M:%S");
        self.logs.push(format!("[{ts}] {msg}"));
        if self.logs.len() > 260 {
            self.logs.remove(0);
        }
        self.dev_state.push_log(msg.to_string());
    }

    fn show_toast(&mut self, msg: &str) {
        self.ui_state.toast = Some(ToastNotice {
            message: msg.to_string(),
            remaining_secs: 2.8,
        });
    }

    fn ensure_all_projects_discovered(&mut self) {
        if self.full_projects_discovered {
            return;
        }
        self.full_projects_discovered = true;
        let prev_path = self.selected_project().map(|p| p.path.clone());
        let discovered = discover_projects_with_context(&self.discovery_ctx);
        self.workspace_root = discovered.effective_workspace_root;
        let mut projects = discovered.projects;
        if let Some(prev) = prev_path {
            let prev_canon = prev.canonicalize().ok();
            if let Some(pos) = projects.iter().position(|p| {
                p.path == prev
                    || prev_canon
                        .as_ref()
                        .is_some_and(|pc| p.path.canonicalize().ok().as_ref() == Some(pc))
            }) {
                self.selected_idx = pos;
                if self.game_project_idx.is_some() {
                    self.game_project_idx = Some(pos);
                }
            } else if let Some(cur) = self.projects.get(self.selected_idx).cloned() {
                projects.insert(0, cur);
                self.selected_idx = 0;
                if self.game_project_idx.is_some() {
                    self.game_project_idx = Some(0);
                }
            }
        }
        self.projects = projects;
    }

    fn enter_workbench(&mut self) {
        self.workbench_loader = None;
        if self.game.is_none() || self.game_project_idx != Some(self.selected_idx) {
            self.load_selected_embedded_game();
        }
        if let Some(g) = self.game.as_mut() {
            g.paused = false;
        }
        self.in_workbench = true;
        self.sync_ui_state();
    }

    /// 异步进入创作工作台：立即切换至工作台界面并允许窗口瞬间弹出，
    /// 后台线程并行完成 VM、一代存档迁移、UI 校验/烘焙、首句预演与多语言词条加载，就绪后无缝装入实时舞台。
    #[cfg(not(test))]
    fn enter_workbench_async(&mut self) {
        if self.game.is_some() && self.game_project_idx == Some(self.selected_idx) {
            if let Some(g) = self.game.as_mut() {
                g.paused = false;
            }
            self.in_workbench = true;
            self.sync_ui_state();
            return;
        }
        let Some(proj) = self.selected_project().cloned() else {
            self.workbench_load_error = Some(
                "未找到可打开的游戏工程，请检查目录访问权限或从项目中心重新选择项目。".into(),
            );
            self.in_workbench = true;
            self.sync_ui_state();
            return;
        };
        let target_idx = self.selected_idx;
        let display_name = proj.display_name.clone();
        let saves_override = self.saves_dir_override.clone();
        self.game = None;
        self.game_project_idx = None;
        self.workbench_load_error = None;
        self.in_workbench = true;

        let (tx, rx) = std::sync::mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("saki-wb-loader".into())
            .spawn(move || {
                let res = EmbeddedGameSession::load(&proj, saves_override).map(|mut session| {
                    let t_preview = Instant::now();
                    session.vm.enter_workbench_preview();
                    session.pump_vm_events();
                    log_startup_timing("wb.enter_preview", t_preview);

                    let t_loc = Instant::now();
                    let default_lang = session.vm.ui.settings.default_script_language.clone();
                    let mut loc_panel = LocalizationPanel::new();
                    loc_panel.load_project(&proj.path, &default_lang);
                    log_startup_timing("wb.localization_load", t_loc);

                    (session, loc_panel)
                });
                let _ = tx.send(res.map_err(|e| format!("{e:#}")));
            });
        self.workbench_loader = Some((target_idx, display_name, rx));
        self.sync_ui_state();
    }

    fn poll_async_workbench_load(&mut self) -> bool {
        let Some((target_idx, _name, rx)) = self.workbench_loader.as_ref() else {
            return false;
        };
        match rx.try_recv() {
            Ok(result) => {
                let idx = *target_idx;
                self.workbench_loader = None;
                match result {
                    Ok((session, loc_panel)) => {
                        self.install_loaded_embedded_game(idx, session, Some(loc_panel));
                        if startup_timing_enabled() {
                            if let Some(t0) = PROCESS_START_INSTANT.get() {
                                eprintln!(
                                    "[saki_timing] TOTAL_TO_WORKBENCH_READY: {:.1} ms",
                                    t0.elapsed().as_secs_f64() * 1000.0
                                );
                            }
                        }
                    }
                    Err(full_err) => {
                        self.handle_embedded_load_error(full_err);
                    }
                }
                true
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.workbench_loader = None;
                self.handle_embedded_load_error("工作台后台加载线程异常中断".into());
                true
            }
        }
    }

    fn exit_workbench(&mut self, switch_tab: Option<&str>) {
        self.flush_editor_live_preview_and_autosave();
        self.workbench_loader = None;
        self.workbench_load_error = None;
        if let Some(g) = self.game.as_mut() {
            g.paused = true;
        }
        self.in_workbench = false;
        self.ensure_all_projects_discovered();
        self.wb_editor_fullscreen = false;
        self.code_editor.focused = false;
        self.code_editor.find_focused = false;
        self.asset_browser.filter_focused = false;
        self.localization_panel.clear_focus();
        self.blur_viewport();
        if let Some(t) = switch_tab {
            self.active_tab = t.to_string();
        }
        self.sync_ui_state();
    }

    fn install_loaded_embedded_game(
        &mut self,
        project_idx: usize,
        session: EmbeddedGameSession,
        preloaded_loc: Option<LocalizationPanel>,
    ) {
        let proj_display_name = session.project.display_name.clone();
        #[cfg(not(test))]
        let proj_for_bg_bake = session
            .needs_background_ui_rebake
            .then(|| session.project.clone());
        let default_lang = session.vm.ui.settings.default_script_language.clone();
        self.code_editor.set_default_script_language(&default_lang);
        if let Some(mut loc_panel) = preloaded_loc {
            loc_panel.set_palette(self.resolved_theme().localization_palette());
            self.localization_panel = loc_panel;
        } else {
            let t_loc = Instant::now();
            self.localization_panel
                .load_project(&session.project.path, &default_lang);
            log_startup_timing("wb.localization_load", t_loc);
        }

        let t_sync = Instant::now();
        self.dev_ui.invalidate_texture_cache();
        self.dev_state.sync_from_vm(&session.vm);
        self.asset_browser.sync_from_vm(&session.vm);
        log_startup_timing("wb.sync_panels", t_sync);
        let exec_loc = session
            .vm
            .current_source_location()
            .map(|(f, l, _)| (f, l));
        self.localization_panel
            .set_current_exec_location(exec_loc.as_ref().map(|(f, l)| (f.as_str(), *l)));
        let first_script = exec_loc
            .clone()
            .map(|(f, l)| (f, Some(l)))
            .or_else(|| {
                session
                    .vm
                    .list_script_files()
                    .into_iter()
                    .find(|f| f.contains("story/"))
                    .or_else(|| session.vm.list_script_files().into_iter().next())
                    .map(|f| (f, None))
            });
        self.push_log(&format!(
            "已加载创作工作台工程: {} ({} 个脚本, {} 个 label)",
            proj_display_name,
            session.vm.list_script_files().len(),
            session.vm.list_labels().len()
        ));
        self.game = Some(session);
        self.game_project_idx = Some(project_idx);
        self.workbench_load_error = None;
        self.code_editor.clear_drafts();
        self.last_exec_loc = exec_loc.clone();
        self.last_editor_synced_exec_loc = None;
        self.localization_panel.follow_exec_location_if_idle();
        if let Some((rel, line)) = first_script {
            if self.open_script_in_editor(&rel, line) {
                self.last_editor_synced_exec_loc = exec_loc;
            }
        }
        self.sync_editor_live_preview_baseline(true);
        #[cfg(not(test))]
        if let Some(proj) = proj_for_bg_bake {
            if self.tasks.spawn_bake_ui(proj) {
                self.push_log("检测到 UI 清单待升级，已在后台启动非阻塞原子重烘（完成后自动热重载）");
                self.show_toast("正在后台刷新 UI 皮肤，工作台可立即使用...");
            }
        }
        self.sync_ui_state();
    }

    fn handle_embedded_load_error(&mut self, full_err: String) {
        eprintln!("[saki_launcher] 加载工作台嵌入式会话失败: {full_err}");
        self.push_log(&format!("加载工作台嵌入式会话失败: {full_err}"));
        let summary = embedded_game::summarize_error_for_toast(&full_err, 140);
        self.workbench_load_error = Some(format!("加载工作台工程失败：{summary}"));
        self.show_toast(&format!("加载工作台工程失败：{summary}"));
        self.game = None;
        self.game_project_idx = None;
    }

    fn load_selected_embedded_game(&mut self) {
        let Some(proj) = self.selected_project().cloned() else {
            self.game = None;
            self.game_project_idx = None;
            return;
        };
        match EmbeddedGameSession::load(&proj, self.saves_dir_override.clone()) {
            Ok(mut session) => {
                // 进入工作台自动直达首句有效画面（跳过主菜单与开场黑屏等待，立刻看到实时预览）
                let t_preview = Instant::now();
                session.vm.enter_workbench_preview();
                session.pump_vm_events();
                log_startup_timing("wb.enter_preview", t_preview);
                self.install_loaded_embedded_game(self.selected_idx, session, None);
            }
            Err(e) => {
                self.handle_embedded_load_error(format!("{e:#}"));
            }
        }
    }

    fn handle_asset_browser_event(&mut self, ev: AssetBrowserEvent) {
        let toast_msg = {
            let Some(g) = self.game.as_mut() else {
                return;
            };
            let msg = match ev {
                AssetBrowserEvent::SelectBackground { name, lighting } => {
                    let vm_light = match lighting.as_str() {
                        "sunset" | "dusk" => "dusk",
                        "night" => "night",
                        _ => "none",
                    };
                    g.vm.dev_set_background(&name, Some(vm_light), Some("none"));
                    g.pump_vm_events();
                    if let Some(idx) = self.dev_state.backgrounds.iter().position(|b| b == &name) {
                        self.dev_state.bg_idx = idx;
                    }
                    self.dev_state.bg_lighting = vm_light.into();
                    self.dev_state.snippet_kind = SnippetKind::Background;
                    format!("已预览背景: {name}")
                }
                AssetBrowserEvent::SelectCg { name } => {
                    g.vm.dev_set_cg(&name, Some("none"));
                    g.pump_vm_events();
                    for (gi, (_, vars)) in self.dev_state.cgs.iter().enumerate() {
                        if let Some(vi) = vars.iter().position(|v| v == &name) {
                            self.dev_state.cg_group_idx = gi;
                            self.dev_state.cg_variant_idx = vi;
                            break;
                        }
                    }
                    self.dev_state.snippet_kind = SnippetKind::Cg;
                    format!("已预览 CG: {name}")
                }
                AssetBrowserEvent::SelectCharacter { name } => {
                    // 支持 `hero` 或 `hero dress`（角色 + 服装）
                    let mut parts = name.split_whitespace();
                    let tag = parts.next().unwrap_or(&name).to_string();
                    let outfit_opt = parts.next().map(str::to_string);
                    if let Some(idx) = self
                        .dev_state
                        .characters
                        .iter()
                        .position(|c| c.name == tag)
                    {
                        self.dev_state.char_idx = idx;
                        self.dev_state.normalize_char_group_selections();
                        if let Some(outfit) = &outfit_opt {
                            if let Some(ch) = self.dev_state.characters.get(idx).cloned() {
                                for (gname, attrs) in &ch.groups {
                                    if let Some(ai) = attrs.iter().position(|a| a == outfit) {
                                        self.dev_state
                                            .char_group_selections
                                            .insert(gname.clone(), ai);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    let attrs = self.dev_state.active_character_attrs();
                    let pos = self.dev_state.char_position.clone();
                    g.vm.dev_set_character(&tag, &attrs, Some(&pos), Some("none"));
                    g.pump_vm_events();
                    self.dev_state.snippet_kind = SnippetKind::Character;
                    format!("已预览立绘: {name}")
                }
                AssetBrowserEvent::PlayAudio { path } => {
                    g.vm.dev_play_music(Some(&path));
                    if let Some(idx) = self
                        .dev_state
                        .music_tracks
                        .iter()
                        .position(|(p, _)| p == &path)
                    {
                        self.dev_state.music_idx = idx;
                    }
                    self.dev_state.snippet_kind = SnippetKind::Music;
                    format!("正在试听: {path}")
                }
                AssetBrowserEvent::StopAudio => {
                    g.vm.dev_play_music(None);
                    "已停止音频试听".into()
                }
            };
            if g.paused {
                g.vm.scene.settle_for_snapshot();
            }
            self.dev_state.sync_stage_from_vm(&g.vm);
            msg
        };
        self.show_toast(&toast_msg);
        self.sync_workbench_ui_fields();
    }

    fn resolve_project_script_disk_path(proj: &ProjectMeta, rel: &str) -> PathBuf {
        let in_game_dir = proj.game_dir.join(rel);
        if in_game_dir.is_file() {
            return in_game_dir;
        }
        let in_proj_dir = proj.path.join(rel);
        if in_proj_dir.is_file() {
            return in_proj_dir;
        }
        let rel_no_gs = rel.strip_prefix("GameScript/").unwrap_or(rel);
        for extra in &proj.extra_asset_roots {
            let direct = extra.join(rel);
            if direct.is_file() {
                return direct;
            }
            if extra
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("assets"))
            {
                if let Some(sibling_gs) = extra.parent().map(|p| p.join("GameScript")) {
                    let cand1 = sibling_gs.join(rel_no_gs);
                    if cand1.is_file() {
                        return cand1;
                    }
                    let cand2 = sibling_gs.join(rel);
                    if cand2.is_file() {
                        return cand2;
                    }
                }
            }
        }
        in_game_dir
    }

    fn open_script_in_editor(&mut self, rel: &str, goto_line: Option<usize>) -> bool {
        if self.code_editor.current_rel_path() != Some(rel) {
            self.flush_editor_live_preview_and_autosave();
        }
        let Some(proj) = self.selected_project() else {
            return false;
        };
        if self.code_editor.current_rel_path() != Some(rel) {
            let full = Self::resolve_project_script_disk_path(proj, rel);
            if let Err(e) = self.code_editor.open_file_or_draft(full, rel.to_string()) {
                self.push_log(&format!("打开剧本文件失败 ({rel}): {e}"));
                return false;
            }
            self.sync_editor_live_preview_baseline(true);
        }
        self.dev_state.script_syntax_sks = rel.to_ascii_lowercase().ends_with(".sks");
        if let Some(line) = goto_line {
            self.code_editor.goto_line(line);
        }
        true
    }

    fn reload_open_script_if_clean(&mut self) {
        if self.code_editor.is_dirty() {
            return;
        }
        if let (Some(disk), Some(rel)) = (
            self.code_editor.current_disk_path().cloned(),
            self.code_editor.current_rel_path().map(str::to_string),
        ) {
            // 若磁盘内容与当前内存缓冲完全一致（例如刚执行保存/热重载后 150ms 文件监听器回弹），
            // 直接跳过重新 open_file，避免清空 Undo/Redo 栈与重置滚动条。
            if let Ok(disk_content) = fs::read_to_string(&disk) {
                if self.code_editor.content_equals(&disk_content) {
                    return;
                }
            }
            let (cur_line, _) = self.code_editor.cursor_line_col();
            if self.code_editor.open_file(disk, rel).is_ok() {
                self.code_editor.goto_line(cur_line);
                self.sync_editor_live_preview_baseline(false);
            }
        }
    }

    fn sync_editor_live_preview_baseline(&mut self, clear_error: bool) {
        self.editor_live_preview_file = self.code_editor.current_rel_path().map(str::to_string);
        self.editor_live_preview_rev = self.code_editor.revision();
        self.editor_live_preview_deadline = None;
        if clear_error && self.editor_live_preview_had_error {
            self.editor_live_preview_had_error = false;
            self.code_editor.set_toolbar_notice(None);
        }
    }

    fn mark_script_self_written(&mut self, disk_path: Option<&Path>, content: &str) {
        let Some(path) = disk_path else {
            return;
        };
        if let Some(watcher) = self
            .game
            .as_mut()
            .and_then(|g| g.file_watcher.as_mut())
        {
            watcher.mark_self_written(path, content);
        }
    }

    /// 剧本已在游戏内热重载生效后，自动落盘保存并同步清理脏标记（完整保留 Undo/Redo 栈）。
    fn persist_current_script_after_live_reload(&mut self, rel: &str) {
        if !self.code_editor.is_dirty() {
            return;
        }
        let disk_path = self.code_editor.current_disk_path().cloned();
        let content = self.code_editor.text();
        self.mark_script_self_written(disk_path.as_deref(), &content);
        match self.code_editor.save() {
            Ok(true) => {
                self.mark_script_self_written(disk_path.as_deref(), &content);
                if !self.localization_panel.is_dirty() {
                    self.localization_panel.reload_file_from_disk(rel);
                }
            }
            Ok(false) => {}
            Err(e) => {
                let msg = format!("自动保存剧本失败 ({rel}): {e}");
                self.push_log(&msg);
                self.code_editor.set_toolbar_notice(Some(msg.clone()));
                self.show_toast(&msg);
            }
        }
    }

    /// 立刻将当前编辑器中的脚本应用到游戏实时预览；若解析成功并已在游戏内生效，则直接自动保存到磁盘。
    fn apply_editor_live_preview_now(&mut self, rel: &str) -> bool {
        self.editor_live_preview_deadline = None;
        let rev = self.code_editor.revision();
        let buf = self.code_editor.text();
        let reload_outcome: std::result::Result<String, String> = {
            let Some(g) = self.game.as_mut() else {
                return false;
            };
            match g
                .vm
                .reload_scripts_preserving_position_with_override(rel, &buf)
            {
                Ok(_rep) => {
                    g.pump_vm_events();
                    if g.paused {
                        g.vm.scene.settle_for_snapshot();
                        g.clear_transient_dialogue_transitions();
                    }
                    let default_lang = g.vm.ui.settings.default_script_language.clone();
                    self.dev_state.sync_from_vm(&g.vm);
                    self.asset_browser.sync_from_vm(&g.vm);
                    Ok(default_lang)
                }
                Err(e) => Err(e.to_string()),
            }
        };

        self.editor_live_preview_file = Some(rel.to_string());
        self.editor_live_preview_rev = rev;

        match reload_outcome {
            Ok(default_lang) => {
                self.code_editor.set_default_script_language(&default_lang);
                if self.editor_live_preview_had_error {
                    self.editor_live_preview_had_error = false;
                    self.code_editor.set_toolbar_notice(None);
                }
                self.persist_current_script_after_live_reload(rel);
                self.sync_workbench_ui_fields();
                true
            }
            Err(err_msg) => {
                // 脚本未写完或有语法错误：保留旧预览与原磁盘文件不更新，仅在编辑器顶部栏静默提示，不弹 Toast
                self.editor_live_preview_had_error = true;
                let summary = summarize_live_preview_error(&err_msg);
                self.code_editor
                    .set_toolbar_notice(Some(format!("脚本未完成，预览暂不更新：{summary}")));
                false
            }
        }
    }

    /// 在切脚本、点击舞台推进剧情、单步推进或退出工作台前，立即冲刷尚在防抖窗口内的剧本修改：
    /// 语法合法并在游戏内生效后直接落盘保存；若语法未完成则不写坏磁盘，交由草稿缓冲暂存。
    fn flush_editor_live_preview_and_autosave(&mut self) -> bool {
        if !self.in_workbench || self.game.is_none() || !self.code_editor.is_dirty() {
            return false;
        }
        let Some(rel) = self.code_editor.current_rel_path().map(str::to_string) else {
            return false;
        };
        if detect_script_format(&rel).is_none() {
            return false;
        }
        let rev = self.code_editor.revision();
        if self.editor_live_preview_had_error
            && self.editor_live_preview_file.as_deref() == Some(rel.as_str())
            && self.editor_live_preview_rev == rev
        {
            return false;
        }
        self.apply_editor_live_preview_now(&rel)
    }

    fn poll_editor_live_preview(&mut self) -> bool {
        if !self.in_workbench || self.game.is_none() {
            self.editor_live_preview_deadline = None;
            return false;
        }

        let Some(rel) = self.code_editor.current_rel_path().map(str::to_string) else {
            self.editor_live_preview_file = None;
            self.editor_live_preview_rev = 0;
            self.editor_live_preview_deadline = None;
            if self.editor_live_preview_had_error {
                self.editor_live_preview_had_error = false;
                self.code_editor.set_toolbar_notice(None);
            }
            return false;
        };

        if detect_script_format(&rel).is_none() {
            self.editor_live_preview_deadline = None;
            if self.editor_live_preview_file.as_deref() != Some(rel.as_str()) {
                self.editor_live_preview_file = Some(rel);
                self.editor_live_preview_rev = self.code_editor.revision();
                if self.editor_live_preview_had_error {
                    self.editor_live_preview_had_error = false;
                    self.code_editor.set_toolbar_notice(None);
                }
            }
            return false;
        }

        let rev = self.code_editor.revision();
        if self.editor_live_preview_file.as_deref() != Some(rel.as_str()) {
            self.editor_live_preview_file = Some(rel);
            self.editor_live_preview_rev = rev;
            self.editor_live_preview_deadline = None;
            if self.editor_live_preview_had_error {
                self.editor_live_preview_had_error = false;
                self.code_editor.set_toolbar_notice(None);
            }
            return false;
        }

        if rev != self.editor_live_preview_rev {
            self.editor_live_preview_rev = rev;
            self.editor_live_preview_deadline =
                Some(Instant::now() + Duration::from_millis(EDITOR_LIVE_PREVIEW_DEBOUNCE_MS));
        }

        let Some(deadline) = self.editor_live_preview_deadline else {
            return false;
        };
        if Instant::now() < deadline {
            return false;
        }
        self.apply_editor_live_preview_now(&rel)
    }

    fn sync_editor_with_vm_location(&mut self) {
        let loc = self
            .game
            .as_ref()
            .and_then(|g| g.vm.current_source_location())
            .map(|(f, l, _)| (f, l));
        if let Some(g) = self.game.as_ref() {
            self.dev_state.sync_stage_from_vm(&g.vm);
        }

        let exec_changed = loc != self.last_exec_loc;
        if exec_changed {
            self.last_exec_loc = loc.clone();
            self.localization_panel
                .set_current_exec_location(loc.as_ref().map(|(f, l)| (f.as_str(), *l)));
        }

        let mut ui_changed = exec_changed;

        // 右侧「多语言」面板：剧情推进（尤其是跨脚本切换）且未处于输入/下拉态时自动跟随到当前脚本与句子
        if self.localization_panel.follow_exec_location_if_idle() {
            ui_changed = true;
        }

        // 右侧「剧本」编辑器：拆分 VM 执行位置与编辑器已同步位置，避免因聚焦/脏态拦截一次后永久失步
        if let Some((file, line)) = loc {
            let already_synced = self
                .last_editor_synced_exec_loc
                .as_ref()
                .is_some_and(|(sf, sl)| sf == &file && *sl == line);
            if !already_synced {
                let open_diff_file = self.code_editor.current_rel_path() != Some(file.as_str());
                let synced_diff_file = self
                    .last_editor_synced_exec_loc
                    .as_ref()
                    .map(|(sf, _)| sf.as_str())
                    != Some(file.as_str());
                let editor_ime_or_find =
                    self.code_editor.find_focused || !self.code_editor.ime_preedit.is_empty();
                let actively_typing_dirty =
                    self.code_editor.focused && self.code_editor.is_dirty();

                let should_sync = if editor_ime_or_find || actively_typing_dirty {
                    false
                } else if open_diff_file {
                    synced_diff_file || !self.code_editor.focused
                } else {
                    !self.code_editor.focused
                };

                if should_sync {
                    if open_diff_file {
                        self.code_editor.focused = false;
                        self.code_editor.find_focused = false;
                    }
                    if self.open_script_in_editor(&file, Some(line)) {
                        self.last_editor_synced_exec_loc = Some((file, line));
                        ui_changed = true;
                    }
                }
            }
        } else {
            self.last_editor_synced_exec_loc = None;
        }

        if ui_changed {
            self.sync_workbench_ui_fields();
        }
    }

    fn switch_right_tab(&mut self, tab: &str) {
        self.code_editor.focused = false;
        self.code_editor.find_focused = false;
        self.asset_browser.filter_focused = false;
        self.localization_panel.clear_focus();
        self.blur_viewport();
        if tab == "localization" {
            if let Some(rel) = self.code_editor.current_rel_path().map(str::to_string) {
                self.localization_panel
                    .sync_open_editor_buffer(&rel, &self.code_editor.text());
            }
            self.localization_panel.follow_exec_location_if_idle();
        }
        if tab != "editor" {
            self.wb_editor_fullscreen = false;
        }
        self.wb_right_tab = tab.to_string();
    }

    fn save_localization_and_hot_reload(&mut self) {
        let mut events = Vec::new();
        match self.localization_panel.save_all() {
            Ok(paths) if !paths.is_empty() => {
                events.push(LocPanelEvent::Toast(format!(
                    "已保存 {} 个多语言文件",
                    paths.len()
                )));
                events.push(LocPanelEvent::Saved(paths));
            }
            Ok(_) => {
                events.push(LocPanelEvent::Toast("没有需要保存的多语言修改".into()));
            }
            Err(err) => {
                events.push(LocPanelEvent::Toast(err));
            }
        }
        self.handle_loc_panel_events(events);
        self.sync_ui_state();
    }

    fn handle_loc_panel_events(&mut self, events: Vec<LocPanelEvent>) {
        for ev in events {
            match ev {
                LocPanelEvent::JumpToLine(rel, line) => {
                    let jumped = self.game.as_mut().and_then(|g| {
                        let ok = g.vm.jump_to_file_line(&rel, line)
                            || rel
                                .strip_prefix("GameScript/")
                                .is_some_and(|short| g.vm.jump_to_file_line(short, line));
                        if ok {
                            if g.paused {
                                g.vm.scene.settle_for_snapshot();
                            } else {
                                g.vm.scene.active_transition = None;
                            }
                            g.clear_transient_dialogue_transitions();
                            g.pump_vm_events();
                            self.dev_state.sync_stage_from_vm(&g.vm);
                            let actual = g
                                .vm
                                .current_source_location()
                                .map(|(f, l, _)| (f, l))
                                .unwrap_or_else(|| (rel.clone(), line));
                            Some(actual)
                        } else {
                            None
                        }
                    });
                    if let Some((actual_file, actual_line)) = jumped {
                        self.last_exec_loc = Some((actual_file.clone(), actual_line));
                        self.localization_panel
                            .set_current_exec_location(Some((&actual_file, actual_line)));
                        if self.open_script_in_editor(&actual_file, Some(actual_line)) {
                            self.last_editor_synced_exec_loc =
                                Some((actual_file.clone(), actual_line));
                        }
                        self.show_toast(&format!("已跳转预览 {actual_file}:{actual_line}"));
                        self.sync_workbench_ui_fields();
                    } else {
                        self.show_toast(&format!("未找到可执行行 {rel}:{line}"));
                    }
                }
                LocPanelEvent::OpenInEditor(rel, line) => {
                    self.open_script_in_editor(&rel, Some(line));
                    self.switch_right_tab("editor");
                    self.show_toast(&format!("已打开 {rel}:{line}"));
                    self.sync_workbench_ui_fields();
                }
                LocPanelEvent::Saved(paths) => {
                    if !paths.is_empty() {
                        self.code_editor.discard_drafts_by_disk_paths(&paths);
                        if let (Some(disk), Some(rel)) = (
                            self.code_editor.current_disk_path().cloned(),
                            self.code_editor.current_rel_path().map(str::to_string),
                        ) {
                            let disk_canon = disk.canonicalize().ok();
                            let hit = paths.iter().any(|p| {
                                p == &disk
                                    || (disk_canon.is_some()
                                        && p.canonicalize().ok() == disk_canon)
                            });
                            if hit {
                                let (cur_line, _) = self.code_editor.cursor_line_col();
                                if self.code_editor.open_file(disk, rel).is_ok() {
                                    self.code_editor.goto_line(cur_line);
                                    self.sync_editor_live_preview_baseline(false);
                                }
                            }
                        }
                        if let Some(g) = self.game.as_mut() {
                            match g.vm.reload_scripts_preserving_position() {
                                Ok(rep) => {
                                    g.pump_vm_events();
                                    if g.paused {
                                        g.vm.scene.settle_for_snapshot();
                                        g.clear_transient_dialogue_transitions();
                                    }
                                    let default_lang =
                                        g.vm.ui.settings.default_script_language.clone();
                                    self.code_editor.set_default_script_language(&default_lang);
                                    self.dev_state.sync_from_vm(&g.vm);
                                    self.asset_browser.sync_from_vm(&g.vm);
                                    if self.editor_live_preview_had_error {
                                        self.editor_live_preview_had_error = false;
                                        self.code_editor.set_toolbar_notice(None);
                                    }
                                    let msg = format!(
                                        "已保存 {} 个多语言文件并热重载（{} 个剧本，定位：{}）",
                                        paths.len(),
                                        rep.reloaded_files,
                                        rep.matched_by
                                    );
                                    self.push_log(&msg);
                                    self.show_toast(&msg);
                                }
                                Err(e) => {
                                    let msg = format!("多语言已保存，但剧本热重载失败：{e}");
                                    self.push_log(&msg);
                                    self.show_toast(&msg);
                                }
                            }
                        } else {
                            self.show_toast(&format!("已保存 {} 个多语言文件", paths.len()));
                        }
                        self.sync_workbench_ui_fields();
                    }
                }
                LocPanelEvent::Toast(msg) => {
                    self.show_toast(&msg);
                }
            }
        }
    }

    fn save_editor_and_hot_reload(&mut self) {
        let Some(rel) = self.code_editor.current_rel_path().map(str::to_string) else {
            self.show_toast("当前未打开可保存的脚本");
            return;
        };
        let disk_path = self.code_editor.current_disk_path().cloned();
        let content = self.code_editor.text();
        self.mark_script_self_written(disk_path.as_deref(), &content);
        match self.code_editor.save() {
            Ok(true) => {
                self.mark_script_self_written(disk_path.as_deref(), &content);
                self.editor_live_preview_file = Some(rel.clone());
                self.editor_live_preview_rev = self.code_editor.revision();
                self.editor_live_preview_deadline = None;
                self.localization_panel.reload_file_from_disk(&rel);
                if let Some(g) = self.game.as_mut() {
                    match g.vm.reload_scripts_preserving_position() {
                        Ok(rep) => {
                            g.pump_vm_events();
                            if g.paused {
                                g.vm.scene.settle_for_snapshot();
                                g.clear_transient_dialogue_transitions();
                            }
                            let default_lang = g.vm.ui.settings.default_script_language.clone();
                            self.code_editor.set_default_script_language(&default_lang);
                            self.dev_state.sync_from_vm(&g.vm);
                            self.asset_browser.sync_from_vm(&g.vm);
                            self.editor_live_preview_had_error = false;
                            self.code_editor.set_toolbar_notice(None);
                            let msg = format!(
                                "已保存 {rel} 并热重载（{} 个剧本，定位：{}）",
                                rep.reloaded_files, rep.matched_by
                            );
                            self.push_log(&msg);
                            self.show_toast(&msg);
                        }
                        Err(e) => {
                            let err_str = e.to_string();
                            self.editor_live_preview_had_error = true;
                            let summary = summarize_live_preview_error(&err_str);
                            self.code_editor.set_toolbar_notice(Some(format!(
                                "脚本未完成，预览暂不更新：{summary}"
                            )));
                            let msg = format!("已保存 {rel}，但剧本热重载失败：{err_str}");
                            self.push_log(&msg);
                            self.show_toast(&format!("热重载失败：{err_str}"));
                        }
                    }
                } else {
                    self.editor_live_preview_had_error = false;
                    self.code_editor.set_toolbar_notice(None);
                    self.push_log(&format!("已保存 {rel}"));
                    self.show_toast(&format!("已保存 {rel}"));
                }
            }
            Ok(false) => {
                self.show_toast("当前缓冲区无对应磁盘路径");
            }
            Err(e) => {
                let msg = format!("保存 {rel} 失败：{e}");
                self.push_log(&msg);
                self.show_toast(&msg);
            }
        }
        self.sync_ui_state();
    }

    fn handle_editor_events(&mut self, events: Vec<EditorEvent>) {
        for ev in events {
            match ev {
                EditorEvent::SaveRequested => self.save_editor_and_hot_reload(),
                EditorEvent::JumpToLine(line) => {
                    if let Some(rel) = self.code_editor.current_rel_path().map(str::to_string) {
                        let jumped = self.game.as_mut().and_then(|g| {
                            g.paused = false;
                            if g.vm.jump_to_file_line(&rel, line) {
                                g.clear_transient_dialogue_transitions();
                                g.pump_vm_events();
                                self.dev_state.sync_stage_from_vm(&g.vm);
                                let actual = g
                                    .vm
                                    .current_source_location()
                                    .map(|(f, l, _)| (f, l))
                                    .unwrap_or_else(|| (rel.clone(), line));
                                Some(actual)
                            } else {
                                None
                            }
                        });
                        if let Some((actual_file, actual_line)) = jumped {
                            self.last_exec_loc = Some((actual_file.clone(), actual_line));
                            self.last_editor_synced_exec_loc =
                                Some((actual_file.clone(), actual_line));
                            self.localization_panel
                                .set_current_exec_location(Some((&actual_file, actual_line)));
                            self.show_toast(&format!("已跳转执行 {actual_file}:{actual_line}"));
                            self.sync_workbench_ui_fields();
                        } else {
                            self.show_toast(&format!("未找到可执行行 {rel}:{line}"));
                        }
                    }
                }
                EditorEvent::PlayVoice(path) => {
                    if let Some(g) = self.game.as_mut() {
                        match g.vm.dev_play_voice(&path) {
                            Ok(()) => {
                                self.code_editor.set_playing_voice(Some(path.clone()));
                                let short = path.rsplit('/').next().unwrap_or(&path);
                                self.show_toast(&format!("试听语音：{short}"));
                            }
                            Err(e) => {
                                self.show_toast(&format!("播放语音失败：{e}"));
                            }
                        }
                    }
                }
                EditorEvent::CopyText(txt) => {
                    if copy_to_clipboard(&txt).is_ok() {
                        self.show_toast("已复制选中代码");
                    }
                }
                EditorEvent::CutText(txt) => {
                    if copy_to_clipboard(&txt).is_ok() {
                        self.show_toast("已剪切选中代码");
                    }
                }
                EditorEvent::PasteRequested => {
                    if let Some(clip) = paste_from_clipboard() {
                        self.code_editor.insert_text(&clip);
                    }
                }
            }
        }
        self.sync_workbench_ui_fields();
    }

    fn refresh_wb_dialogue_search(&mut self) {
        self.wb_search_hits = self
            .game
            .as_ref()
            .map(|g| g.vm.search_dialogues(&self.wb_search_query, 60))
            .unwrap_or_default();
    }

    fn sync_workbench_ui_fields(&mut self) {
        let editor_fs = self.is_editor_fullscreen();
        let c = &mut self.ui_state.custom;
        let paused = self.game.as_ref().map(|g| g.paused).unwrap_or(true);
        let in_game = self.game.as_ref().map(|g| g.vm.ui.in_game).unwrap_or(false);
        let play_lbl = if !in_game {
            "▶ 开始"
        } else if paused {
            "▶ 继续"
        } else {
            "暂停"
        };
        c.insert("wb_play_label".into(), play_lbl.into());
        c.insert(
            "wb_playing".into(),
            if !paused && in_game { "1" } else { "0" }.into(),
        );

        let loc_opt = self
            .game
            .as_ref()
            .and_then(|g| g.vm.current_source_location());
        let loc_badge = if let Some(task) = &self.tasks.active_task {
            format!("后台运行中：{task}")
        } else {
            match &loc_opt {
                Some((f, l, Some(lb))) => format!("{f}:{l}  |  {lb}"),
                Some((f, l, None)) => format!("{f}:{l}"),
                None => "主菜单 · 点击「▶ 开始」进入剧情或左侧点击 Label 直跳".into(),
            }
        };
        c.insert("wb_loc_badge".into(), truncate_chars(&loc_badge, 48));

        let vp_left = match &loc_opt {
            Some((f, l, Some(lb))) => format!("▶ {f}:{l} · {lb}"),
            Some((f, l, None)) => format!("▶ {f}:{l}"),
            None => "视口就绪 · 点击画面直接交互".into(),
        };
        c.insert("wb_vp_left".into(), truncate_chars(&vp_left, 44));
        let (vp_w, vp_h) = self
            .game
            .as_ref()
            .map(|g| g.logical_size())
            .unwrap_or((VIRTUAL_WIDTH, VIRTUAL_HEIGHT));
        c.insert(
            "wb_vp_status".into(),
            format!(
                "{}×{} · {}",
                vp_w.round() as u32,
                vp_h.round() as u32,
                if paused { "已暂停" } else { "实时" }
            ),
        );

        let proj_label = self
            .projects
            .get(self.selected_idx)
            .map(|p| {
                format!(
                    "{} ({}/{})",
                    truncate_chars(&p.display_name, 8),
                    self.selected_idx + 1,
                    self.projects.len()
                )
            })
            .unwrap_or_else(|| "无项目".into());
        c.insert("wb_project_label".into(), proj_label);
        c.insert("wb_exp_tab".into(), self.wb_exp_tab.clone());
        c.insert("wb_right_tab".into(), self.wb_right_tab.clone());
        c.insert(
            "wb_editor_fullscreen".into(),
            if editor_fs { "1" } else { "0" }.into(),
        );

        let (editor_file, editor_file_full) = match self.code_editor.current_rel_path() {
            Some(rel) => {
                let (ln, col) = self.code_editor.cursor_line_col();
                let star = if self.code_editor.is_dirty() { " *" } else { "" };
                let short = script_display_filename(rel);
                (
                    format!("{} Ln {ln}:{col}", truncate_chars(&format!("{short}{star}"), 11)),
                    format!("{rel}{star} · Ln {ln}:{col}"),
                )
            }
            None => ("未打开脚本".into(), "未打开脚本".into()),
        };
        c.insert("wb_editor_file".into(), editor_file);
        c.insert("wb_editor_file_full".into(), editor_file_full);

        // 左侧 Fluent 导航列表数据
        let accent_col = self.resolved_theme().palette().accent;
        let mut exp_items = Vec::new();
        match self.wb_exp_tab.as_str() {
            "scripts" => {
                let raw_files = self
                    .game
                    .as_ref()
                    .map(|g| g.vm.list_script_files())
                    .unwrap_or_default();
                let files = sort_explorer_script_files(&raw_files);
                let display_labels = disambiguate_explorer_script_labels(&files);
                let open_rel = self.code_editor.current_rel_path();
                for (f, short) in files.into_iter().zip(display_labels) {
                    let is_open = open_rel == Some(f.as_str());
                    let is_exec = loc_opt.as_ref().is_some_and(|(af, _, _)| af == &f);
                    let is_dirty = self.code_editor.is_rel_path_dirty(&f);
                    let short_with_dirty = if is_dirty {
                        format!("{short} *")
                    } else {
                        short
                    };
                    let label = if is_exec {
                        format!("▶ {}", truncate_script_explorer_label(&short_with_dirty, 21))
                    } else {
                        truncate_script_explorer_label(&short_with_dirty, 23)
                    };
                    let mut fields = BTreeMap::new();
                    fields.insert("label".into(), label);
                    exp_items.push(CustomListItem {
                        id: format!("file:{f}"),
                        fields,
                        selected: is_open,
                        accent_color: Some(accent_col),
                    });
                }
            }
            "labels" => {
                let active_lbl = loc_opt.as_ref().and_then(|(_, _, lb)| lb.as_deref());
                for (name, file, line) in &self.dev_state.labels {
                    let is_cur = active_lbl == Some(name.as_str());
                    let short_f = Path::new(file)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(file);
                    let label = format!(
                        "{} · {}:{}",
                        truncate_chars(name, 13),
                        truncate_chars(short_f, 7),
                        line
                    );
                    let mut fields = BTreeMap::new();
                    fields.insert("label".into(), label);
                    exp_items.push(CustomListItem {
                        id: format!("label:{name}"),
                        fields,
                        selected: is_cur,
                        accent_color: Some(accent_col),
                    });
                }
            }
            "search" => {
                for (i, hit) in self.wb_search_hits.iter().enumerate() {
                    let label = if hit.speaker.is_empty() {
                        truncate_chars(&hit.text, 22)
                    } else {
                        format!("{}: {}", hit.speaker, truncate_chars(&hit.text, 16))
                    };
                    let mut fields = BTreeMap::new();
                    fields.insert("label".into(), label);
                    exp_items.push(CustomListItem {
                        id: format!("hit:{i}"),
                        fields,
                        selected: false,
                        accent_color: None,
                    });
                }
            }
            _ => {}
        }
        self.custom_data
            .lists
            .insert("wb_explorer_items".into(), exp_items);

        // 中下 Fluent 变量监视列表
        let var_items: Vec<CustomListItem> = self
            .dev_state
            .vars
            .iter()
            .enumerate()
            .map(|(i, (k, v))| {
                let mut fields = BTreeMap::new();
                fields.insert("key".into(), truncate_chars(k, 32));
                fields.insert("val".into(), truncate_chars(v, 40));
                CustomListItem {
                    id: i.to_string(),
                    fields,
                    selected: false,
                    accent_color: None,
                }
            })
            .collect();
        self.custom_data.lists.insert("wb_vars".into(), var_items);
    }

    fn resolve_project_icon_uri(&mut self, p: &ProjectMeta) -> String {
        if let Some(cached) = self.project_icon_cache.get(&p.path) {
            return cached.clone().unwrap_or_default();
        }
        let found = find_project_icon_path(p).map(|path| {
            let canon = path.canonicalize().unwrap_or(path);
            format!("thumb://{}", canon.display())
        });
        let uri = found.clone().unwrap_or_default();
        self.project_icon_cache.insert(p.path.clone(), found);
        uri
    }

    fn sync_ui_state(&mut self) {
        let pal = self.resolved_theme().palette();
        let query = self.search_query.trim().to_ascii_lowercase();
        let projects_snapshot = self.projects.clone();
        let mut proj_items = Vec::new();
        for (idx, p) in projects_snapshot.iter().enumerate() {
            if !query.is_empty()
                && !p.display_name.to_ascii_lowercase().contains(&query)
                && !p.name.to_ascii_lowercase().contains(&query)
            {
                continue;
            }
            let mut fields = BTreeMap::new();
            let mono = p
                .display_name
                .chars()
                .next()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "Y".into());
            let icon_uri = self.resolve_project_icon_uri(p);
            fields.insert("monogram".into(), mono);
            fields.insert("icon".into(), icon_uri);
            fields.insert("title".into(), p.display_name.clone());
            fields.insert("subtitle".into(), format!("{} · 1280×720", p.name));
            let rel_path = p
                .path
                .strip_prefix(&self.workspace_root)
                .map(|r| r.display().to_string())
                .unwrap_or_else(|_| p.path.display().to_string());
            fields.insert("rel_path".into(), truncate_chars(&rel_path, 48));
            proj_items.push(CustomListItem {
                id: idx.to_string(),
                fields,
                selected: idx == self.selected_idx,
                accent_color: Some(pal.accent),
            });
        }
        self.custom_data.lists.insert("projects".into(), proj_items);

        let log_items: Vec<CustomListItem> = self
            .logs
            .iter()
            .rev()
            .enumerate()
            .map(|(i, line)| {
                let mut fields = BTreeMap::new();
                fields.insert("line".into(), line.clone());
                CustomListItem {
                    id: i.to_string(),
                    fields,
                    selected: false,
                    accent_color: None,
                }
            })
            .collect();
        self.custom_data.lists.insert("logs".into(), log_items);

        let ach_items: Vec<CustomListItem> = self
            .ach_rows
            .iter()
            .map(|row| {
                let selected = row.unlocked && self.ach_selected.contains(&row.id);
                let mut fields = BTreeMap::new();
                fields.insert(
                    "check_mark".into(),
                    if !row.unlocked {
                        "-".into()
                    } else if selected {
                        "√".into()
                    } else {
                        String::new()
                    },
                );
                fields.insert("name".into(), truncate_chars(&row.name, 42));
                fields.insert(
                    "desc".into(),
                    if row.description.trim().is_empty() {
                        "（无描述）".into()
                    } else {
                        truncate_chars(&row.description, 68)
                    },
                );
                fields.insert("ach_id".into(), truncate_chars(&row.id, 30));
                fields.insert(
                    "status_label".into(),
                    if row.unlocked {
                        "已解锁".into()
                    } else {
                        "未解锁".into()
                    },
                );
                CustomListItem {
                    id: row.id.clone(),
                    fields,
                    selected,
                    accent_color: if selected {
                        Some(pal.danger_fg)
                    } else if row.unlocked {
                        Some(pal.accent)
                    } else {
                        None
                    },
                }
            })
            .collect();
        self.custom_data.lists.insert("achievements".into(), ach_items);

        let ordered_targets = self.ordered_export_targets();
        let all_three_selected = ALL_EXPORT_TARGETS
            .iter()
            .all(|t| self.export_targets.contains(*t));
        let unlocked_ach_count = self.ach_rows.iter().filter(|a| a.unlocked).count();
        let all_unlocked_selected = unlocked_ach_count > 0
            && self
                .ach_rows
                .iter()
                .filter(|a| a.unlocked)
                .all(|a| self.ach_selected.contains(&a.id));
        let app_id_opt = self.current_project_steam_appid();

        let c = &mut self.ui_state.custom;
        c.insert(
            "mode".into(),
            if self.in_workbench { "workbench" } else { "home" }.into(),
        );
        c.insert("tab".into(), self.active_tab.clone());
        c.insert("project_count".into(), self.projects.len().to_string());
        c.insert("active_backend".into(), self.active_backend_name.clone());
        c.insert("launch_backend".into(), self.launch_backend.clone());
        c.insert(
            "theme_preset".into(),
            self.launcher_prefs.theme_preset.as_str().into(),
        );
        c.insert(
            "theme_preset_label".into(),
            self.launcher_prefs.theme_preset.display_label().into(),
        );
        c.insert(
            "appearance_mode".into(),
            self.launcher_prefs.appearance_mode.as_str().into(),
        );
        c.insert(
            "appearance_label".into(),
            self.launcher_prefs.appearance_mode.display_label().into(),
        );
        c.insert("last_build_result".into(), self.last_build_result.clone());
        c.insert(
            "export_macos".into(),
            if self.export_targets.contains("macos-arm64") {
                "1"
            } else {
                "0"
            }
            .into(),
        );
        c.insert(
            "export_windows".into(),
            if self.export_targets.contains("windows-x64") {
                "1"
            } else {
                "0"
            }
            .into(),
        );
        c.insert(
            "export_linux".into(),
            if self.export_targets.contains("linux-x64") {
                "1"
            } else {
                "0"
            }
            .into(),
        );
        c.insert(
            "export_web".into(),
            if self.export_targets.contains("web") {
                "1"
            } else {
                "0"
            }
            .into(),
        );
        c.insert(
            "export_all_targets".into(),
            if all_three_selected { "1" } else { "0" }.into(),
        );
        c.insert(
            "export_pack".into(),
            if self.export_pack { "pak" } else { "loose" }.into(),
        );
        c.insert(
            "export_btn_label".into(),
            if ordered_targets.len() == 1 {
                "一键导出发布版".into()
            } else {
                format!("一键导出 ({} 平台)", ordered_targets.len())
            },
        );
        let pack_desc = if ordered_targets.len() == 1 && ordered_targets[0] == "web" {
            "WebP + Vorbis 分块预下载包 (liberika Web)"
        } else if self.export_pack {
            ".sakipak 单文件封包"
        } else {
            "散文件目录 (--loose)"
        };
        let export_summary = if ordered_targets.len() > 2 {
            format!("已选 {} 平台 · {pack_desc}", ordered_targets.len())
        } else {
            format!(
                "{}（共 {} 平台） · {pack_desc}",
                ordered_targets.join(" + "),
                ordered_targets.len(),
            )
        };
        c.insert("export_summary".into(), export_summary);
        c.insert(
            "ach_appid_badge".into(),
            match app_id_opt {
                Some(id) => format!("App ID: {id}"),
                None => "未配置 steam_appid.txt".into(),
            },
        );
        c.insert("ach_status_msg".into(), self.ach_status_msg.clone());
        c.insert(
            "ach_empty".into(),
            if self.ach_rows.is_empty() { "1" } else { "0" }.into(),
        );
        c.insert(
            "ach_empty_title".into(),
            if self.ach_busy {
                "正在通过 Rust 原生 Steam SDK 读取成就...".into()
            } else if app_id_opt.is_none() {
                "当前项目未配置 Steam App ID".into()
            } else {
                "暂无可显示的 Steam 成就".into()
            },
        );
        c.insert(
            "ach_empty_hint".into(),
            if self.ach_busy {
                "正在等待 Steam 客户端返回当前账号的成就数据，请稍候。".into()
            } else if app_id_opt.is_none() {
                "在项目根目录或 game/ 目录放入 steam_appid.txt 后即可通过 Rust 原生库读取与重置成就。"
                    .into()
            } else {
                self.ach_status_msg.clone()
            },
        );
        c.insert(
            "ach_toggle_all_label".into(),
            if all_unlocked_selected {
                "取消全选".into()
            } else {
                "全选已解锁".into()
            },
        );
        c.insert(
            "ach_clear_btn".into(),
            if self.ach_selected.is_empty() {
                "清除选中".into()
            } else {
                format!("清除选中 ({})", self.ach_selected.len())
            },
        );
        c.insert(
            "busy_badge".into(),
            self.tasks
                .active_task
                .as_ref()
                .map(|t| format!("运行中: {t}"))
                .unwrap_or_else(|| "就绪".into()),
        );

        if !self.env_status.probed {
            c.insert("env_mode_short".into(), "检测中...".into());
            c.insert("env_mode_badge".into(), "正在检测环境...".into());
            c.insert("env_rust".into(), "检测中...".into());
            c.insert("env_tools".into(), "检测中...".into());
            c.insert("env_tpl_macos".into(), "检测中...".into());
            c.insert("env_tpl_other".into(), "检测中...".into());
        } else {
            let has_rust = self.env_status.has_rust_toolchain();
            c.insert(
                "env_mode_short".into(),
                if has_rust { "开发者模式" } else { "免编译模式" }.into(),
            );
            c.insert(
                "env_mode_badge".into(),
                if has_rust {
                    "核心开发者模式"
                } else {
                    "合作伙伴免编译模式"
                }
                .into(),
            );
            c.insert(
                "env_rust".into(),
                match &self.env_status.rustc_version {
                    Some(v) => v.clone(),
                    None => "未安装（支持免编译运行与零 Rust 一键导出）".into(),
                },
            );
            let ff = match (&self.env_status.ffmpeg_version, &self.env_status.pkg_config_version) {
                (Some(v), Some(pc)) => {
                    let short_v = v.split_whitespace().take(3).collect::<Vec<_>>().join(" ");
                    format!("{short_v} · pkg-config {pc}")
                }
                (Some(v), None) => v.split_whitespace().take(3).collect::<Vec<_>>().join(" "),
                (None, _) => "FFmpeg 未检测到".into(),
            };
            let ch = match &self.env_status.chrome_path {
                Some(_) => "Chrome / Edge 就绪",
                None => "Chrome 未检测到（增量复用已有 ui_baked）",
            };
            c.insert("env_tools".into(), format!("{ff}  ·  {ch}"));

            let mac_tpl = self
                .env_status
                .template_macos_arm64
                .clone()
                .unwrap_or_else(|| "未放入".into());
            let win_tpl = self
                .env_status
                .template_windows_x64
                .clone()
                .unwrap_or_else(|| "未放入".into());
            let lin_tpl = self
                .env_status
                .template_linux_x64
                .clone()
                .unwrap_or_else(|| "未放入".into());
            let web_tpl = self
                .env_status
                .template_web
                .clone()
                .unwrap_or_else(|| "未放入".into());
            c.insert("env_tpl_macos".into(), mac_tpl);
            c.insert(
                "env_tpl_other".into(),
                format!("Win: {win_tpl}  ·  Linux: {lin_tpl}  ·  Web: {web_tpl}"),
            );
        }

        c.insert(
            "status_right".into(),
            format!(
                "wgpu · {} | {} {}",
                self.active_backend_name,
                brand::BRAND_NAME,
                brand::BRAND_VERSION
            ),
        );
        c.insert(
            "hub_engine_meta".into(),
            self.active_backend_name.clone(),
        );

        if let Some(p) = self.projects.get(self.selected_idx).cloned() {
            let icon_uri = self.resolve_project_icon_uri(&p);
            let (rpy_count, sks_count) = count_script_files(&p.game_dir);
            let uses_sks = p.path.join("GameScript").is_dir() || sks_count > rpy_count;
            let script_total = rpy_count + sks_count;
            let script_stat_label = match (rpy_count, sks_count) {
                (r, 0) => format!("{r} 个 .rpy"),
                (0, s) => format!("{s} 个 .sks"),
                (r, s) => format!("{r} .rpy · {s} .sks"),
            };
            let screen_count = ui_check(&p.ui_src_dir).map(|r| r.screens.len()).unwrap_or(0);
            let mono = p
                .display_name
                .chars()
                .next()
                .map(|ch| ch.to_string())
                .unwrap_or_else(|| "S".into());
            let rel_path = p
                .path
                .strip_prefix(&self.workspace_root)
                .map(|r| r.display().to_string())
                .unwrap_or_else(|_| p.path.display().to_string());
            let c = &mut self.ui_state.custom;
            c.insert("project_monogram".into(), mono);
            c.insert("project_icon".into(), icon_uri);
            c.insert("project_title".into(), p.display_name.clone());
            c.insert("project_path".into(), p.path.display().to_string());
            c.insert(
                "project_meta_line".into(),
                format!(
                    "{} · {} 脚本 · {} 界面",
                    truncate_chars(&rel_path, 42),
                    script_total,
                    screen_count
                ),
            );
            c.insert("ui_src_path".into(), p.ui_src_dir.display().to_string());
            c.insert(
                "start_label".into(),
                p.start_label.clone().unwrap_or_else(|| "start".into()),
            );
            c.insert("stat_scripts".into(), script_stat_label);
            c.insert("stat_screens".into(), format!("{screen_count} 个界面"));
            c.insert(
                "lint_btn_label".into(),
                if uses_sks {
                    "检查 .sks 剧本"
                } else {
                    "检查 .rpy 剧本"
                }
                .into(),
            );
            c.insert(
                "convert_btn_label".into(),
                if uses_sks {
                    "转为 .rpy 工程"
                } else {
                    "转为 .sks 工程"
                }
                .into(),
            );

            if let Some(srv) = &self.dev_server {
                let st = srv.status();
                c.insert("preview_badge".into(), format!("预览运行中 :{}", st.port));
                c.insert("preview_btn_label".into(), "停止 UI 预览".into());
                c.insert("preview_url".into(), st.preview_url.clone());
                c.insert("spec_path".into(), st.spec_path.clone());
                let chk = if st.ok {
                    format!(
                        "PASS · 0 错误 · {} 个界面 · rev {}",
                        st.screens.len(),
                        st.revision
                    )
                } else {
                    format!("FAIL · {} 个编译错误（详见端口红屏提示）", st.error_count)
                };
                c.insert("preview_check_summary".into(), chk);
                c.insert("ai_prompt_preview".into(), st.ai_prompt.clone());
                c.insert(
                    "status_text".into(),
                    format!(
                        "UI 热更新服务运行中：{}（修改 ui_src 文件即时刷新）",
                        st.preview_url
                    ),
                );
            } else {
                c.insert("preview_badge".into(), "预览未启动".into());
                c.insert("preview_btn_label".into(), "启动 UI 预览".into());
                c.insert(
                    "preview_url".into(),
                    "未启动（点击「启动 UI 预览」开启热更新端口）".into(),
                );
                let spec_p = p.ui_src_dir.join("UI_AUTHORING_SPEC.md");
                c.insert(
                    "spec_path".into(),
                    if spec_p.is_file() {
                        spec_p.display().to_string()
                    } else {
                        "启动预览时自动生成 UI_AUTHORING_SPEC.md".into()
                    },
                );
                c.insert("preview_check_summary".into(), "等待启动预览或手动校验".into());
                c.insert(
                    "ai_prompt_preview".into(),
                    format!(
                        "点击「启动 UI 预览」将在 {} 自动生成 UI_AUTHORING_SPEC.md 并启动本地热更新端口，再点「一键复制给 AI」即可发给任意 AI 编写 HTML+CSS UI。",
                        p.ui_src_dir.display()
                    ),
                );
                let status_line = if let Some(task) = &self.tasks.active_task {
                    format!("后台运行中：{task}")
                } else {
                    format!("就绪 · 当前项目：{}", p.display_name)
                };
                c.insert("status_text".into(), status_line);
            }
        } else {
            self.ui_state.custom.remove("project_icon");
            self.ui_state
                .custom
                .insert("lint_btn_label".into(), "检查剧本语法".into());
            self.ui_state
                .custom
                .insert("convert_btn_label".into(), "剧本格式互转".into());
        }

        if self.in_workbench {
            self.sync_workbench_ui_fields();
        }
    }

    fn start_ui_dev_server(&mut self) {
        let Some(p) = self.selected_project().cloned() else {
            return;
        };
        if let Some(mut old) = self.dev_server.take() {
            old.stop();
        }
        let mut extra_roots = vec![p.game_dir.clone(), p.path.clone()];
        extra_roots.extend(p.extra_asset_roots.clone());
        match UiDevServerHandle::start(&p.display_name, p.ui_src_dir.clone(), extra_roots, 4318) {
            Ok(handle) => {
                let url = handle.preview_url.clone();
                let spec = handle.spec_path.display().to_string();
                self.push_log(&format!("UI 实时热更新预览端口已启动: {url}"));
                self.push_log(&format!("已自动生成 AI UI 规范文档: {spec}"));
                self.dev_server = Some(handle);
                self.active_tab = "ui_preview".into();
                self.show_toast(&format!("UI 预览服务已启动：{url}"));
            }
            Err(e) => {
                self.push_log(&format!("启动 UI 预览服务失败: {e}"));
                self.show_toast("启动 UI 预览失败，请查看终端日志");
            }
        }
    }

    fn stop_ui_dev_server(&mut self) {
        if let Some(mut srv) = self.dev_server.take() {
            let url = srv.preview_url.clone();
            srv.stop();
            self.push_log(&format!("已停止 UI 预览端口: {url}"));
            self.show_toast("UI 预览服务已停止");
        }
    }

    fn copy_ai_prompt_to_clipboard(&mut self) {
        if self.dev_server.is_none() {
            self.start_ui_dev_server();
        }
        let prompt = if let Some(srv) = &self.dev_server {
            srv.ai_prompt.clone()
        } else if let Some(p) = self.selected_project().cloned() {
            let url = "http://127.0.0.1:4318";
            let spec = generate_ui_authoring_spec(&p.ui_src_dir, &p.display_name, url)
                .unwrap_or_else(|_| p.ui_src_dir.join("UI_AUTHORING_SPEC.md"));
            build_ai_handoff_prompt(&p.display_name, &p.ui_src_dir, &spec, url)
        } else {
            return;
        };

        match copy_to_clipboard(&prompt) {
            Ok(_) => {
                self.push_log(
                    "已将 AI 编写提示词（含规范文档路径、ui_src 目录与实时端口）复制到系统剪贴板",
                );
                self.show_toast("已复制给 AI！可直接粘贴到对话窗口");
            }
            Err(e) => {
                self.push_log(&format!("写入剪贴板失败: {e}"));
                self.show_toast("复制失败，请查看终端日志");
            }
        }
    }

    fn trigger_export_release(&mut self) {
        let Some(proj) = self.selected_project().cloned() else {
            return;
        };
        let Some(cli) = find_sibling_binary("saki_cli", &self.workspace_root) else {
            self.push_log("未找到 saki_cli，无法执行导出");
            self.show_toast("未找到 saki_cli");
            return;
        };
        let targets = self.ordered_export_targets();
        let out_dir = proj.path.join("dist");
        if self.tasks.spawn_export_release(
            cli,
            proj,
            targets.clone(),
            self.export_pack,
            out_dir,
        ) {
            self.push_log(&format!(
                "已启动后台零 Rust 导出（{} 个平台：{}）...",
                targets.len(),
                targets.join(", ")
            ));
            self.show_toast(&format!("后台导出已启动（{} 个平台）", targets.len()));
        } else {
            self.show_toast("已有后台任务正在执行，请稍候");
        }
    }

    fn trigger_build_templates(&mut self) {
        if !self.env_status.has_rust_toolchain() {
            self.show_toast("当前为免编译模式：未检测到 Rust 工具链");
            return;
        }
        if self
            .tasks
            .spawn_build_and_update_templates(self.workspace_root.clone())
        {
            self.show_toast("后台编译引擎与更新模板已启动");
        } else {
            self.show_toast("已有后台任务正在执行");
        }
    }

    fn launch_selected_game(&mut self) {
        let Some(p) = self.selected_project().cloned() else {
            return;
        };
        let Some(runtime_bin) = find_sibling_binary("saki_runtime", &self.workspace_root)
        else {
            self.push_log("未找到 saki_runtime 可执行文件，请先构建 workspace");
            self.show_toast("未找到游戏运行时二进制");
            return;
        };
        let mut cmd = Command::new(&runtime_bin);
        cmd.arg("--project")
            .arg(&p.path)
            .arg("--backend")
            .arg(&self.launch_backend);
        match cmd.spawn() {
            Ok(child) => {
                self.push_log(&format!(
                    "已启动独立游戏窗口「{}」(PID {}, backend={})",
                    p.display_name,
                    child.id(),
                    self.launch_backend
                ));
                self.show_toast(&format!("正在启动「{}」...", p.display_name));
            }
            Err(e) => {
                self.push_log(&format!("启动游戏进程失败: {e}"));
                self.show_toast("启动游戏失败");
            }
        }
    }

    fn next_numbered_project_dir(&self, prefix: &str) -> (PathBuf, String, usize) {
        let base = self.workspace_root.join("Examples");
        let _ = fs::create_dir_all(&base);
        let mut num = 1usize;
        let dir = loop {
            let cand = base.join(format!("{prefix}{num}"));
            if !cand.exists() {
                break cand;
            }
            num += 1;
        };
        let name = dir.file_name().unwrap().to_string_lossy().to_string();
        (dir, name, num)
    }

    fn write_default_project_ui(dir: &Path, title: &str) {
        let _ = fs::create_dir_all(dir.join("ui_src"));
        let _ = fs::write(
            dir.join("ui_src/screens.saki.html"),
            format!(
                "<section class=\"scr\" data-saki-screen=\"main_menu\">\n  <h1 data-saki-bind=\"game.title\">{title}</h1>\n  <button class=\"btn\" data-saki-action=\"start_game\" data-saki-widget=\"button\">开始游戏</button>\n</section>\n"
            ),
        );
        let _ = fs::write(
            dir.join("ui_src/style.css"),
            ".scr { position:absolute; inset:0; background:#14141c; color:#fff; padding:80px; }\n.btn { width:160px; height:40px; background:#0078d4; color:#fff; border:0; border-radius:6px; }\n",
        );
    }

    fn finalize_created_project(&mut self, dir: &Path, name: &str) {
        if let Some(meta) = ProjectMeta::load(dir) {
            self.projects.push(meta);
            self.selected_idx = self.projects.len() - 1;
            self.game = None;
            self.game_project_idx = None;
            self.push_log(&format!("已创建新项目模板: {}", dir.display()));
            self.show_toast(&format!("已创建项目 {name}"));
            if self.in_workbench {
                self.load_selected_embedded_game();
            }
        }
    }

    fn create_new_project(&mut self) {
        let (dir, name, num) = self.next_numbered_project_dir("NewProject");
        let _ = fs::create_dir_all(dir.join("game/codes"));
        let _ = fs::write(
            dir.join("project.json"),
            format!(
                "{{\n  \"name\": \"{name}\",\n  \"display_name\": \"新建视觉小说 {num}\",\n  \"engine\": \"saki_engine2\",\n  \"start_label\": \"start\"\n}}\n"
            ),
        );
        let _ = fs::write(
            dir.join("game/codes/script.rpy"),
            format!(
                "label start:\n    scene black\n    \"欢迎来到 {} 新项目！\"\n    return\n",
                brand::BRAND_NAME
            ),
        );
        Self::write_default_project_ui(&dir, "新项目");
        self.finalize_created_project(&dir, &name);
    }

    fn create_new_sks_project(&mut self) {
        let (dir, name, num) = self.next_numbered_project_dir("NewSksProject");
        let _ = fs::create_dir_all(dir.join("GameScript/configs"));
        let _ = fs::create_dir_all(dir.join("GameScript/labels"));
        let _ = fs::write(
            dir.join("project.json"),
            format!(
                "{{\n  \"name\": \"{name}\",\n  \"display_name\": \"新建 SKS 视觉小说 {num}\",\n  \"engine\": \"saki_engine2\",\n  \"start_label\": \"start\"\n}}\n"
            ),
        );
        let _ = fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "//chara//\nn : \"旁白\"\n",
        );
        let _ = fs::write(
            dir.join("GameScript/configs/poses.sks"),
            "//pos//\ncenter_default: scale=1.0 xcenter=0.5 ycenter=0.5 anchor=center\n",
        );
        let _ = fs::write(
            dir.join("GameScript/configs/animation.sks"),
            "//animation//\n",
        );
        let _ = fs::write(
            dir.join("GameScript/configs/configs.sks"),
            "//config//\n",
        );
        let _ = fs::write(
            dir.join("GameScript/labels/start.sks"),
            format!(
                "label start\nscene black\n\"欢迎来到 {} 新 SKS 项目！\"\nreturn\n",
                brand::BRAND_NAME
            ),
        );
        Self::write_default_project_ui(&dir, "新 SKS 项目");
        self.finalize_created_project(&dir, &name);
    }

    fn convert_selected_project_scripts(&mut self) {
        let Some(p) = self.selected_project().cloned() else {
            self.show_toast("请先选择一个项目");
            return;
        };
        let uses_sks = project_uses_sks(&p);
        let target = if uses_sks {
            ConvertTarget::Rpy
        } else {
            ConvertTarget::Sks
        };
        let suffix = match target {
            ConvertTarget::Sks => "_sks",
            ConvertTarget::Rpy => "_rpy",
        };
        let base_name = p
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&p.name);
        let parent = p.path.parent().unwrap_or(&self.workspace_root);
        let mut out_dir = parent.join(format!("{base_name}{suffix}"));
        if out_dir.exists() {
            let mut idx = 2usize;
            loop {
                let cand = parent.join(format!("{base_name}{suffix}_{idx}"));
                if !cand.exists() {
                    out_dir = cand;
                    break;
                }
                idx += 1;
            }
        }
        if self.tasks.spawn_convert_scripts(&p, out_dir, target) {
            let msg = match target {
                ConvertTarget::Rpy => "正在后台将工程转换为 .rpy...",
                ConvertTarget::Sks => "正在后台将工程转换为 .sks...",
            };
            self.show_toast(msg);
        } else {
            self.show_toast("已有后台任务正在执行");
        }
    }

    fn convert_current_script_in_editor(&mut self) {
        let Some(proj) = self.selected_project().cloned() else {
            self.show_toast("请先选择一个项目");
            return;
        };
        let (Some(rel), Some(disk)) = (
            self.code_editor.current_rel_path().map(str::to_string),
            self.code_editor.current_disk_path().cloned(),
        ) else {
            self.show_toast("请先在编辑器中打开一个剧本文件");
            return;
        };
        let src_text = self.code_editor.text();
        let target = match detect_script_format(&rel) {
            Some(ScriptFormat::Sks) => ConvertTarget::Rpy,
            Some(ScriptFormat::Rpy) => ConvertTarget::Sks,
            None => {
                if self.code_editor.is_sks_file() {
                    ConvertTarget::Rpy
                } else {
                    ConvertTarget::Sks
                }
            }
        };
        let target_ext = match target {
            ConvertTarget::Sks => "sks",
            ConvertTarget::Rpy => "rpy",
        };
        let opts = ConvertOptions {
            target,
            lang: None,
            preserve_comments: true,
        };
        let output = match convert_script_text(&rel, &src_text, &opts) {
            Ok(out) => out,
            Err(e) => {
                let msg = format!("转换当前脚本失败 ({rel}): {e}");
                self.push_log(&msg);
                self.show_toast(&msg);
                return;
            }
        };
        let parent_dir = disk.parent().unwrap_or(&proj.game_dir);
        let orig_stem = disk
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("script");
        let mut primary_dest: Option<PathBuf> = None;
        for (idx, (out_rel, content)) in output.files.iter().enumerate() {
            let stem = if idx == 0 {
                orig_stem
            } else {
                Path::new(out_rel)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(orig_stem)
            };
            let dest = safe_converted_script_path(parent_dir, stem, target_ext);
            if let Err(e) = fs::write(&dest, content) {
                let msg = format!("写入转换结果失败 ({}): {e}", dest.display());
                self.push_log(&msg);
                self.show_toast(&msg);
                return;
            }
            if primary_dest.is_none() {
                primary_dest = Some(dest);
            }
        }
        let info_cnt = output
            .diagnostics
            .iter()
            .filter(|d| d.severity == ConvertSeverity::Info)
            .count();
        let warn_cnt = output
            .diagnostics
            .iter()
            .filter(|d| d.severity == ConvertSeverity::Warning)
            .count();
        for diag in output.diagnostics.iter().take(12) {
            let sev = match diag.severity {
                ConvertSeverity::Info => "Info",
                ConvertSeverity::Warning => "Warn",
            };
            self.push_log(&format!(
                "[convert] [{sev}] {}:{} {}",
                diag.file, diag.line, diag.message
            ));
        }

        if let Some(g) = self.game.as_mut() {
            match g.vm.reload_scripts_preserving_position() {
                Ok(_) => {
                    g.pump_vm_events();
                    self.dev_state.sync_from_vm(&g.vm);
                    self.asset_browser.sync_from_vm(&g.vm);
                }
                Err(e) => {
                    self.push_log(&format!("[convert] 刷新资源树提示: {e}"));
                }
            }
        }

        if let Some(dest) = primary_dest {
            let new_rel = dest
                .strip_prefix(&proj.game_dir)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| {
                    dest.file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| rel.clone())
                });
            let fname = script_display_filename(&new_rel).to_string();
            self.flush_editor_live_preview_and_autosave();
            if self.code_editor.open_file_or_draft(dest, new_rel.clone()).is_ok() {
                self.code_editor.goto_line(1);
                self.dev_state.script_syntax_sks = new_rel.to_ascii_lowercase().ends_with(".sks");
                self.sync_editor_live_preview_baseline(true);
            }
            self.switch_right_tab("editor");
            self.code_editor.focused = true;
            let msg = format!(
                "已转换并打开 {fname}（{warn_cnt} 条警告 / {info_cnt} 条提示）"
            );
            self.push_log(&msg);
            self.show_toast(&msg);
        }
        self.sync_ui_state();
    }

    fn select_project_delta(&mut self, delta: isize) {
        if self.projects.is_empty() {
            return;
        }
        let len = self.projects.len() as isize;
        let next = (self.selected_idx as isize + delta).rem_euclid(len) as usize;
        if next != self.selected_idx {
            self.stop_ui_dev_server();
            self.selected_idx = next;
            self.game = None;
            self.game_project_idx = None;
            if self.in_workbench {
                self.load_selected_embedded_game();
            }
        }
    }

    /// 统一处理真 Fluent UI（首页 + 创作工作台外壳）的所有按钮动作
    fn handle_custom_action(&mut self, action: &str, arg: Option<&str>) {
        match action {
            // ─── 首页与全局动作 ───
            "select_project" => {
                if let Some(idx) = arg.and_then(|s| s.parse::<usize>().ok()) {
                    if idx < self.projects.len() && idx != self.selected_idx {
                        self.stop_ui_dev_server();
                        self.selected_idx = idx;
                        self.game = None;
                        self.game_project_idx = None;
                        if let Some(p) = self.selected_project().cloned() {
                            self.push_log(&format!("已切换项目: {}", p.display_name));
                        }
                        self.reset_achievements_for_project_switch();
                    }
                }
            }
            "open_workbench" => self.spawn_workbench_window_for(self.selected_idx),
            "open_workbench_proj" => {
                let idx = arg
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(self.selected_idx);
                self.spawn_workbench_window_for(idx);
            }
            "launch_game_proj" => {
                if let Some(idx) = arg.and_then(|s| s.parse::<usize>().ok()) {
                    if idx < self.projects.len() {
                        self.selected_idx = idx;
                    }
                }
                self.launch_selected_game();
            }
            "open_hub_window" => self.spawn_hub_window(),
            "exit_workbench" => self.exit_workbench(None),
            "wb_open_build" => self.exit_workbench(Some("build")),
            "tab" => {
                if let Some(t) = arg {
                    self.active_tab = t.to_string();
                    if t == "build" && !self.env_status.probed {
                        self.tasks.spawn_probe_env(self.workspace_root.clone());
                    } else if t == "achievements" {
                        let cur_path = self.selected_project().map(|p| p.path.clone());
                        if self.ach_project_path != cur_path
                            || (self.ach_rows.is_empty() && !self.ach_busy)
                        {
                            self.trigger_steam_achievements(Vec::new());
                        }
                    }
                }
            }
            "open_achievements" => {
                self.active_tab = "achievements".into();
                self.trigger_steam_achievements(Vec::new());
            }
            "ach_refresh" => {
                if self.ach_busy {
                    self.show_toast("正在查询 Steam 成就，请稍候");
                } else {
                    self.trigger_steam_achievements(Vec::new());
                }
            }
            "ach_toggle" => {
                if let Some(id) = arg {
                    let is_unlocked = self
                        .ach_rows
                        .iter()
                        .any(|r| r.id == id && r.unlocked);
                    if !is_unlocked {
                        self.show_toast("未解锁的成就无需清除");
                    } else if !self.ach_selected.remove(id) {
                        self.ach_selected.insert(id.to_string());
                    }
                }
            }
            "ach_toggle_all" => {
                let unlocked_ids: Vec<String> = self
                    .ach_rows
                    .iter()
                    .filter(|r| r.unlocked)
                    .map(|r| r.id.clone())
                    .collect();
                if unlocked_ids.is_empty() {
                    self.show_toast("当前没有已解锁的成就可选");
                } else if unlocked_ids.iter().all(|id| self.ach_selected.contains(id)) {
                    self.ach_selected.clear();
                } else {
                    self.ach_selected = unlocked_ids.into_iter().collect();
                }
            }
            "ach_clear_selected" => {
                if self.ach_busy {
                    self.show_toast("正在与 Steam 同步中，请稍候");
                } else if self.ach_selected.is_empty() {
                    self.show_toast("请先勾选至少一项已解锁成就");
                } else {
                    let ids: Vec<String> = self.ach_selected.iter().cloned().collect();
                    self.push_log(&format!("请求清除 Steam 成就: {}", ids.join(", ")));
                    self.trigger_steam_achievements(ids);
                }
            }
            "open_ui_preview_tab" => {
                self.active_tab = "ui_preview".into();
                if self.dev_server.is_none() {
                    self.start_ui_dev_server();
                }
            }
            "toggle_ui_dev" => {
                if self.dev_server.is_some() {
                    self.stop_ui_dev_server();
                } else {
                    self.start_ui_dev_server();
                }
            }
            "copy_ai_prompt" => self.copy_ai_prompt_to_clipboard(),
            "open_preview_browser" => {
                if self.dev_server.is_none() {
                    self.start_ui_dev_server();
                }
                if let Some(srv) = &self.dev_server {
                    open_in_os(&srv.preview_url);
                }
            }
            "open_ui_src_dir" => {
                if let Some(p) = self.selected_project() {
                    let _ = fs::create_dir_all(&p.ui_src_dir);
                    open_in_os(&p.ui_src_dir.to_string_lossy());
                }
            }
            "open_project_dir" => {
                if let Some(p) = self.selected_project() {
                    open_in_os(&p.path.to_string_lossy());
                }
            }
            "open_dist_dir" => {
                if let Some(p) = self.selected_project() {
                    let dist = p.path.join("dist");
                    let _ = fs::create_dir_all(&dist);
                    open_in_os(&dist.to_string_lossy());
                }
            }
            "open_workspace" => {
                open_in_os(&self.workspace_root.to_string_lossy());
            }
            "open_config_file" => {
                if let Some(p) = self.selected_project() {
                    let pj = p.path.join("project.json");
                    open_in_os(&pj.to_string_lossy());
                }
            }
            "launch_game" => self.launch_selected_game(),
            "bake_ui" => {
                if let Some(p) = self.selected_project().cloned() {
                    if self.tasks.spawn_bake_ui(p) {
                        self.show_toast("正在后台烘焙纯数据 UI...");
                    } else {
                        self.show_toast("已有后台任务正在执行");
                    }
                }
            }
            "ui_check_now" => {
                if let Some(p) = self.selected_project().cloned() {
                    match ui_check(&p.ui_src_dir) {
                        Ok(rep) => {
                            let msg = format!(
                                "ui-check: ok={}, {} 错误, {} 界面",
                                rep.ok,
                                rep.error_count(),
                                rep.screens.len()
                            );
                            self.last_build_result = msg.clone();
                            self.push_log(&msg);
                            self.show_toast(&msg);
                        }
                        Err(e) => self.push_log(&format!("ui-check 失败: {e}")),
                    }
                }
            }
            "lint_scripts" => {
                if let Some(p) = self.selected_project().cloned() {
                    if self.tasks.spawn_lint_scripts(p) {
                        self.show_toast("正在后台静态检查剧本 (.rpy / .sks)...");
                    } else {
                        self.show_toast("已有后台任务正在执行");
                    }
                }
            }
            "convert_scripts" => self.convert_selected_project_scripts(),
            "probe_env" => {
                self.tasks.spawn_probe_env(self.workspace_root.clone());
                self.show_toast("正在重新检测工具链与模板...");
            }
            "build_templates" => self.trigger_build_templates(),
            "toggle_export_target" => {
                if let Some(t) = arg {
                    if self.export_targets.contains(t) {
                        if self.export_targets.len() > 1 {
                            self.export_targets.remove(t);
                        } else {
                            self.show_toast("至少保留一个导出目标平台");
                        }
                    } else {
                        self.export_targets.insert(t.to_string());
                    }
                }
            }
            "toggle_export_all" => {
                let all_selected = ALL_EXPORT_TARGETS
                    .iter()
                    .all(|t| self.export_targets.contains(*t));
                self.export_targets.clear();
                if all_selected {
                    self.export_targets
                        .insert(default_export_target().to_string());
                } else {
                    for t in ALL_EXPORT_TARGETS {
                        self.export_targets.insert((*t).to_string());
                    }
                }
            }
            "set_export_target" => {
                if let Some(t) = arg {
                    self.export_targets.clear();
                    self.export_targets.insert(t.to_string());
                }
            }
            "set_export_pack" => {
                if let Some(p) = arg {
                    self.export_pack = p != "loose";
                }
            }
            "export_release" => self.trigger_export_release(),
            "set_launch_backend" => {
                if let Some(b) = arg {
                    self.launch_backend = b.to_string();
                    self.push_log(&format!("已设置游戏默认图形后端: {b}"));
                    self.show_toast(&format!("游戏启动后端已设为 {b}"));
                }
            }
            "set_theme_classic" => self.set_theme_preset(LauncherThemePreset::Classic),
            "set_theme_misarin" => self.set_theme_preset(LauncherThemePreset::Misarin),
            "cycle_theme_preset" => {
                let next = self.launcher_prefs.theme_preset.next();
                self.set_theme_preset(next);
            }
            "set_appearance_system" => self.set_appearance_mode(AppearanceMode::System),
            "set_appearance_light" => self.set_appearance_mode(AppearanceMode::Light),
            "set_appearance_dark" => self.set_appearance_mode(AppearanceMode::Dark),
            "cycle_appearance" => {
                let next = self.launcher_prefs.appearance_mode.next();
                self.set_appearance_mode(next);
            }
            "new_project" => self.create_new_project(),
            "new_sks_project" => self.create_new_sks_project(),
            "clear_logs" => {
                self.logs.clear();
                self.dev_state.logs.clear();
            }

            // ─── 创作工作台工具动作 ───
            "wb_proj_prev" => self.select_project_delta(-1),
            "wb_proj_next" => self.select_project_delta(1),
            "wb_toggle_play" => {
                self.code_editor.focused = false;
                self.code_editor.find_focused = false;
                self.localization_panel.clear_focus();
                if let Some(g) = self.game.as_mut() {
                    if !g.vm.ui.in_game {
                        g.paused = false;
                        g.vm.start_new_game();
                        g.pump_vm_events();
                        self.dev_state.sync_stage_from_vm(&g.vm);
                    } else {
                        g.paused = !g.paused;
                    }
                }
            }
            "wb_step_advance" => {
                self.flush_editor_live_preview_and_autosave();
                self.code_editor.focused = false;
                self.code_editor.find_focused = false;
                self.localization_panel.clear_focus();
                if let Some(g) = self.game.as_mut() {
                    g.paused = false;
                    if !g.vm.ui.in_game {
                        g.vm.start_new_game();
                    } else {
                        g.vm.dispatch(UiCommand::Advance, None);
                    }
                    g.pump_vm_events();
                    self.dev_state.sync_stage_from_vm(&g.vm);
                }
            }
            "wb_step_rollback" => {
                self.flush_editor_live_preview_and_autosave();
                self.code_editor.focused = false;
                self.code_editor.find_focused = false;
                self.localization_panel.clear_focus();
                if let Some(g) = self.game.as_mut() {
                    if g.vm.ui.in_game {
                        g.vm.dispatch(UiCommand::Rollback, None);
                        g.pump_vm_events();
                        if g.paused {
                            g.vm.scene.settle_for_snapshot();
                        }
                        self.dev_state.sync_stage_from_vm(&g.vm);
                    }
                }
            }
            "wb_hot_reload" => {
                self.pending_dev_actions.push(DevToolsAction::HotReload);
            }
            "wb_reset_title" => {
                self.code_editor.focused = false;
                self.code_editor.find_focused = false;
                self.localization_panel.clear_focus();
                if let Some(g) = self.game.as_mut() {
                    self.dev_state.music_preview_original = None;
                    self.dev_state.sound_preview_original = None;
                    self.dev_state.canvas_preview_original = None;
                    g.vm.dev_return_to_title();
                    g.pump_vm_events();
                    self.last_exec_loc = None;
                    self.last_editor_synced_exec_loc = None;
                    self.localization_panel.set_current_exec_location(None);
                    self.dev_state.sync_stage_from_vm(&g.vm);
                }
            }
            "wb_exp" => {
                if let Some(t) = arg {
                    self.wb_exp_tab = t.to_string();
                    if t == "search" {
                        self.refresh_wb_dialogue_search();
                    }
                }
            }
            "wb_exp_click" => {
                if let Some(item_id) = arg {
                    if let Some(rel) = item_id.strip_prefix("file:") {
                        let jumped_line = self.game.as_mut().and_then(|g| {
                            g.paused = false;
                            if g.vm.jump_to_first_dialogue_in_file(rel) {
                                g.pump_vm_events();
                                self.dev_state.sync_stage_from_vm(&g.vm);
                                g.vm.current_source_location().map(|(_, l, _)| l)
                            } else {
                                None
                            }
                        });
                        if let Some(l) = jumped_line {
                            self.last_exec_loc = Some((rel.to_string(), l));
                            self.localization_panel
                                .set_current_exec_location(Some((rel, l)));
                            self.localization_panel.follow_exec_location_if_idle();
                        }
                        if self.open_script_in_editor(rel, jumped_line) {
                            self.last_editor_synced_exec_loc = jumped_line
                                .map(|l| (rel.to_string(), l))
                                .or_else(|| self.last_exec_loc.clone());
                        }
                        self.switch_right_tab("editor");
                    } else if let Some(lbl) = item_id.strip_prefix("label:") {
                        let target_loc = self.game.as_mut().and_then(|g| {
                            g.paused = false;
                            if g.vm.jump_to_label(lbl) {
                                g.pump_vm_events();
                                self.dev_state.sync_stage_from_vm(&g.vm);
                                g.vm.current_source_location().map(|(f, l, _)| (f, l))
                            } else {
                                None
                            }
                        });
                        if let Some((f, l)) = target_loc {
                            self.last_exec_loc = Some((f.clone(), l));
                            self.localization_panel
                                .set_current_exec_location(Some((&f, l)));
                            self.localization_panel.follow_exec_location_if_idle();
                            if self.open_script_in_editor(&f, Some(l)) {
                                self.last_editor_synced_exec_loc = Some((f.clone(), l));
                            }
                            self.switch_right_tab("editor");
                            self.show_toast(&format!("已跳转至 label {lbl}"));
                        }
                    } else if let Some(idx_str) = item_id.strip_prefix("hit:") {
                        if let Some(hit) = idx_str
                            .parse::<usize>()
                            .ok()
                            .and_then(|i| self.wb_search_hits.get(i).cloned())
                        {
                            if let Some(g) = self.game.as_mut() {
                                g.paused = false;
                                if g.vm.jump_to_file_line(&hit.file, hit.line) {
                                    g.pump_vm_events();
                                    self.dev_state.sync_stage_from_vm(&g.vm);
                                }
                            }
                            self.last_exec_loc = Some((hit.file.clone(), hit.line));
                            self.localization_panel
                                .set_current_exec_location(Some((&hit.file, hit.line)));
                            self.localization_panel.follow_exec_location_if_idle();
                            if self.open_script_in_editor(&hit.file, Some(hit.line)) {
                                self.last_editor_synced_exec_loc =
                                    Some((hit.file.clone(), hit.line));
                            }
                            self.switch_right_tab("editor");
                            self.show_toast(&format!("已跳转至 {}:{}", hit.file, hit.line));
                        }
                    }
                }
            }
            "wb_right" => {
                if let Some(t) = arg {
                    self.switch_right_tab(t);
                }
            }
            "wb_save_editor" => self.save_editor_and_hot_reload(),
            "wb_toggle_editor_fullscreen" => self.toggle_editor_fullscreen(),
            _ => {}
        }
        self.sync_ui_state();
    }

    fn process_pending_dev_actions(&mut self, renderer: &mut SakiRenderer) -> bool {
        let dev_actions = std::mem::take(&mut self.pending_dev_actions);
        if dev_actions.is_empty() {
            return false;
        }
        let mut applied_vm_action = false;
        let mut keep_live_anim_preview = false;
        for act in dev_actions {
            match act {
                DevToolsAction::ApplyStudioEdit(ref op) => {
                    if self.wb_right_tab != "editor" {
                        self.switch_right_tab("editor");
                    }
                    // 若编辑器尚未打开当前正在播放的脚本文件（或未修改脏状态时与 VM 对话行同步），先定位到当前对话行再编辑；
                    // 若用户已在同文件编辑器中将光标停在某句对话上则以当前编辑器光标行为准。
                    if let Some((vm_file, vm_line, _)) = self
                        .game
                        .as_ref()
                        .and_then(|g| g.vm.current_source_location())
                    {
                        let same_file =
                            self.code_editor.current_rel_path() == Some(vm_file.as_str());
                        if !same_file {
                            if self.code_editor.current_rel_path().is_none()
                                || !self.code_editor.is_dirty()
                            {
                                self.open_script_in_editor(&vm_file, Some(vm_line));
                            }
                        } else if !self.code_editor.is_dirty()
                            && self.code_editor.cursor_line_col().0 <= 1
                            && vm_line > 1
                        {
                            self.code_editor.goto_line(vm_line);
                        }
                    }

                    // 已正式写入剧本时同步清理对应的临时试听/预览基线
                    match op {
                        StudioEditOp::SwitchMusic { .. } => {
                            self.dev_state.music_preview_original = None;
                        }
                        StudioEditOp::SwitchSound { .. } => {
                            self.dev_state.sound_preview_original = None;
                        }
                        StudioEditOp::SwitchCanvas { .. } => {
                            self.dev_state.canvas_preview_original = None;
                        }
                        StudioEditOp::SwitchPose { .. } => {
                            self.dev_state.pose_preview_active = false;
                            self.dev_state.pose_preview_char_tag = None;
                            self.dev_state.pose_preview_spawned = false;
                        }
                        StudioEditOp::SwitchAnimation { .. } => {
                            self.dev_state.anim_preview_target = None;
                        }
                        _ => {}
                    }

                    let editor_edit = match op {
                        StudioEditOp::SwitchSpeaker { char_id } => SksStudioEdit::SwitchSpeaker {
                            char_id: char_id.clone(),
                        },
                        StudioEditOp::SwitchExpression {
                            char_id,
                            aliases,
                            pose,
                            expr_layer1,
                            clear_layer1,
                            expr_layer2,
                            clear_layer2,
                            default_pos,
                        } => SksStudioEdit::SwitchExpression {
                            char_id: char_id.clone(),
                            aliases: aliases.clone(),
                            pose: pose.clone(),
                            expr_layer1: expr_layer1.clone(),
                            clear_layer1: *clear_layer1,
                            expr_layer2: expr_layer2.clone(),
                            clear_layer2: *clear_layer2,
                            default_pos: default_pos.clone(),
                        },
                        StudioEditOp::SetDialogueTag {
                            tag,
                            managed_tags,
                            preserve_dense_fast_prefix,
                            midline_switch_tags,
                        } => SksStudioEdit::SetDialogueTag {
                            tag: tag.clone(),
                            managed_tags: managed_tags.clone(),
                            preserve_dense_fast_prefix: *preserve_dense_fast_prefix,
                            midline_switch_tags: midline_switch_tags.clone(),
                        },
                        StudioEditOp::InsertCommand { command } => SksStudioEdit::InsertCommand {
                            command: command.clone(),
                        },
                        StudioEditOp::SwitchCg { cg_spec } => SksStudioEdit::SwitchCg {
                            cg_spec: cg_spec.clone(),
                        },
                        StudioEditOp::SwitchBackground { bg_name } => {
                            SksStudioEdit::SwitchBackground {
                                bg_name: bg_name.clone(),
                            }
                        }
                        StudioEditOp::SwitchMusic { music_name } => SksStudioEdit::SwitchMusic {
                            music_name: music_name.clone(),
                        },
                        StudioEditOp::SwitchSound {
                            sound_name,
                            looping,
                        } => SksStudioEdit::SwitchSound {
                            sound_name: sound_name.clone(),
                            looping: *looping,
                        },
                        StudioEditOp::SwitchCanvas { canvas_id } => SksStudioEdit::SwitchCanvas {
                            canvas_id: canvas_id.clone(),
                        },
                        StudioEditOp::SwitchPose {
                            pose_id,
                            char_id,
                            aliases,
                            attrs,
                            explicit_char,
                        } => SksStudioEdit::SwitchPose {
                            pose_id: pose_id.clone(),
                            char_id: char_id.clone(),
                            aliases: aliases.clone(),
                            attrs: attrs.clone(),
                            explicit_char: *explicit_char,
                        },
                        StudioEditOp::SwitchAnimation {
                            anim_name,
                            char_id,
                            aliases,
                            attrs,
                            default_pos,
                            explicit_char,
                        } => SksStudioEdit::SwitchAnimation {
                            anim_name: anim_name.clone(),
                            char_id: char_id.clone(),
                            aliases: aliases.clone(),
                            attrs: attrs.clone(),
                            default_pos: default_pos.clone(),
                            explicit_char: *explicit_char,
                        },
                    };

                    let edited = if self.code_editor.is_sks_file() {
                        self.code_editor.apply_sks_studio_edit(editor_edit)
                    } else {
                        let snippet = generate_script_snippet(&self.dev_state);
                        if !snippet.trim().is_empty() {
                            self.code_editor.insert_script_snippet(&snippet);
                            true
                        } else {
                            false
                        }
                    };

                    self.sync_workbench_ui_fields();

                    if edited {
                        if self.dev_state.insert_auto_reload {
                            self.dev_state.music_preview_original = None;
                            self.dev_state.sound_preview_original = None;
                            self.dev_state.canvas_preview_original = None;
                            self.save_editor_and_hot_reload();
                        } else if let Some(g) = self.game.as_mut() {
                            applied_vm_action = true;
                            let preview_msg =
                                apply_devtools_action(&act, &mut g.vm, &mut self.dev_state);
                            self.show_toast(
                                preview_msg
                                    .as_deref()
                                    .unwrap_or("已改写剧本（按 Cmd+S 保存并热重载）"),
                            );
                        } else {
                            self.show_toast("已改写剧本（按 Cmd+S 保存并热重载）");
                        }
                    } else if let Some(g) = self.game.as_mut() {
                        applied_vm_action = true;
                        if let Some(msg) =
                            apply_devtools_action(&act, &mut g.vm, &mut self.dev_state)
                        {
                            self.show_toast(&msg);
                        }
                    }
                }
                DevToolsAction::ReturnToTitle => {
                    applied_vm_action = true;
                    if let Some(g) = self.game.as_mut() {
                        if let Some(msg) =
                            apply_devtools_action(&act, &mut g.vm, &mut self.dev_state)
                        {
                            self.show_toast(&msg);
                        }
                    }
                    self.last_exec_loc = None;
                    self.last_editor_synced_exec_loc = None;
                    self.localization_panel.set_current_exec_location(None);
                }
                DevToolsAction::ToggleAutoReload(enabled) => {
                    self.dev_state.insert_auto_reload = enabled;
                }
                DevToolsAction::CopySnippet(ref s) => {
                    if copy_to_clipboard(s).is_ok() {
                        let ext = if self.dev_state.script_syntax_sks {
                            ".sks"
                        } else {
                            ".rpy"
                        };
                        self.push_log(&format!("已复制 {ext} 指令: {s}"));
                        self.show_toast(&format!("已复制 {ext} 指令到剪贴板"));
                    }
                }
                DevToolsAction::InsertSnippet {
                    ref snippet,
                    auto_save_reload,
                } => {
                    self.switch_right_tab("editor");
                    if self.code_editor.current_rel_path().is_none() {
                        if let Some((f, l, _)) =
                            self.game.as_ref().and_then(|g| g.vm.current_source_location())
                        {
                            self.open_script_in_editor(&f, Some(l));
                        }
                    }
                    let inserted_line = self.code_editor.insert_script_snippet(snippet);
                    self.code_editor.focused = true;
                    self.push_log(&format!("已插入第 {inserted_line} 行: {snippet}"));
                    if auto_save_reload {
                        self.save_editor_and_hot_reload();
                    } else {
                        self.show_toast(&format!(
                            "已插入第 {inserted_line} 行（按 Cmd+S 保存并热重载）"
                        ));
                    }
                }
                DevToolsAction::HotReload => {
                    renderer.invalidate_file_textures();
                    self.dev_ui.invalidate_texture_cache();
                    let mut reload_toast = None;
                    let mut new_default_lang = None;
                    if let Some(g) = self.game.as_mut() {
                        reload_toast =
                            apply_devtools_action(&act, &mut g.vm, &mut self.dev_state);
                        self.asset_browser.sync_from_vm(&g.vm);
                        new_default_lang =
                            Some(g.vm.ui.settings.default_script_language.clone());
                        applied_vm_action = true;
                    }
                    if let Some(msg) = reload_toast {
                        self.show_toast(&msg);
                    }
                    if let Some(default_lang) = new_default_lang {
                        self.code_editor.set_default_script_language(&default_lang);
                    }
                    self.reload_open_script_if_clean();
                    if !self.localization_panel.is_dirty() {
                        self.localization_panel.reload_character_file_from_disk();
                        if let Some(rel) = self
                            .localization_panel
                            .current_file_rel_path()
                            .map(str::to_string)
                        {
                            self.localization_panel.reload_file_from_disk(&rel);
                        }
                        if let Some(rel) =
                            self.code_editor.current_rel_path().map(str::to_string)
                        {
                            self.localization_panel.reload_file_from_disk(&rel);
                        }
                    }
                }
                DevToolsAction::PreviewPose { .. } => {
                    applied_vm_action = true;
                    keep_live_anim_preview = true;
                    let mut toast_msg = None;
                    if let Some(g) = self.game.as_mut() {
                        toast_msg = apply_devtools_action(&act, &mut g.vm, &mut self.dev_state);
                        g.anim_preview_active = g.vm.scene.has_active_atl();
                    }
                    if let Some(msg) = toast_msg {
                        self.show_toast(&msg);
                    }
                }
                DevToolsAction::RestorePosePreview => {
                    applied_vm_action = true;
                    let mut toast_msg = None;
                    if let Some(g) = self.game.as_mut() {
                        g.anim_preview_active = false;
                        toast_msg = apply_devtools_action(&act, &mut g.vm, &mut self.dev_state);
                    }
                    if let Some(msg) = toast_msg {
                        self.show_toast(&msg);
                    }
                }
                DevToolsAction::OpenPoseEditor { ref pose_id } => {
                    self.open_stage_pose_editor(pose_id.as_deref());
                }
                DevToolsAction::OpenAnimationEditor { ref anim_name } => {
                    self.open_stage_animation_editor(anim_name.as_deref());
                }
                DevToolsAction::PreviewAnimation { .. } => {
                    applied_vm_action = true;
                    keep_live_anim_preview = true;
                    let mut toast_msg = None;
                    if let Some(g) = self.game.as_mut() {
                        toast_msg = apply_devtools_action(&act, &mut g.vm, &mut self.dev_state);
                        g.anim_preview_active = g.vm.scene.has_active_atl();
                    }
                    if let Some(msg) = toast_msg {
                        self.show_toast(&msg);
                    }
                }
                DevToolsAction::RestoreAnimationPreview => {
                    applied_vm_action = true;
                    let mut toast_msg = None;
                    if let Some(g) = self.game.as_mut() {
                        g.anim_preview_active = false;
                        toast_msg = apply_devtools_action(&act, &mut g.vm, &mut self.dev_state);
                    }
                    if let Some(msg) = toast_msg {
                        self.show_toast(&msg);
                    }
                }
                other => {
                    if !matches!(other, DevToolsAction::CloseDrawer) {
                        applied_vm_action = true;
                    }
                    if let Some(g) = self.game.as_mut() {
                        if let Some(msg) =
                            apply_devtools_action(&other, &mut g.vm, &mut self.dev_state)
                        {
                            self.show_toast(&msg);
                        }
                    }
                }
            }
        }
        if applied_vm_action {
            if let Some(g) = self.game.as_mut() {
                g.pump_vm_events();
                if g.paused && !keep_live_anim_preview {
                    g.anim_preview_active = false;
                    g.vm.scene.settle_for_snapshot();
                }
                self.dev_state.sync_stage_from_vm(&g.vm);
            }
        }
        true
    }

    /// 构建一帧完整 UI 绘制指令（启动器项目中心与独立工作台共用槽位 `0` 字形图集）。
    fn build_full_frame_commands(
        &mut self,
        dt: f32,
        target_size: (u32, u32),
        renderer: &mut SakiRenderer,
    ) -> Vec<UiDrawCommand> {
        renderer.set_viewport_fit(self.viewport_fit());
        let top_inset_px = self.active_top_bar_inset_px(target_size);
        renderer.set_content_top_inset_px(top_inset_px);
        let ui_vt = renderer.ui_viewport_transform(target_size.0, target_size.1);
        let pixel_scale = [ui_vt.scale_x, ui_vt.scale_y];
        self.last_pixel_scale = pixel_scale;
        renderer.set_active_glyph_atlas(0);

        let frame = self.ui_runtime.build_frame(
            dt,
            target_size,
            &self.ui_state,
            &self.custom_data,
            renderer,
        );
        let mut cmds = frame.draw_commands;

        if self.in_workbench {
            let editor_fs = self.is_editor_fullscreen();
            let vp_rect = self.viewport_rect();
            let center_rect = self.center_dock_rect();
            let right_rect = self.right_editor_rect();

            let pal = self.resolved_theme().palette();

            if !editor_fs {
                // 1. 中上 16:9 实时游戏视口（纯净边到边）
                if self.game.is_some() {
                    cmds.push(UiDrawCommand::Quad {
                        rect: vp_rect,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, 1.0],
                        border_color: pal.border_strong,
                        border_width: 1.0,
                        radius: 0.0,
                        texture: Some(TextureKey::Named(VIEWPORT_TEX_NAME.into())),
                    });
                    if self.stage_config_editor.is_open() {
                        let metrics = self.current_stage_editor_metrics();
                        let gizmo_cmds = self.stage_config_editor.render_stage_gizmo(
                            vp_rect,
                            metrics.as_ref(),
                            &mut self.ui_runtime.text,
                            pixel_scale,
                        );
                        cmds.extend(gizmo_cmds);
                    }
                } else if let Some((_, proj_name, _)) = &self.workbench_loader {
                    cmds.push(UiDrawCommand::Quad {
                        rect: vp_rect,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: pal.surface,
                        border_color: pal.border_strong,
                        border_width: 1.0,
                        radius: 0.0,
                        texture: None,
                    });
                    let msg = format!("正在加载「{proj_name}」…");
                    let glyphs = self.ui_runtime.text.layout_text(
                        &msg,
                        vp_rect,
                        [0.0; 4],
                        "PingFang SC",
                        15.0,
                        500,
                        22.0,
                        0.0,
                        "center",
                        pal.text_muted,
                        None,
                        None,
                        true,
                        true,
                        pixel_scale,
                    );
                    if !glyphs.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun { glyphs });
                    }
                } else if let Some(err_msg) = &self.workbench_load_error {
                    cmds.push(UiDrawCommand::Quad {
                        rect: vp_rect,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: pal.surface,
                        border_color: pal.border_strong,
                        border_width: 1.0,
                        radius: 0.0,
                        texture: None,
                    });
                    let glyphs = self.ui_runtime.text.layout_text(
                        err_msg,
                        vp_rect,
                        [16.0, 24.0, 16.0, 24.0],
                        "PingFang SC",
                        14.0,
                        500,
                        22.0,
                        0.0,
                        "center",
                        pal.text_muted,
                        None,
                        None,
                        false,
                        true,
                        pixel_scale,
                    );
                    if !glyphs.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun { glyphs });
                    }
                }

                // 2. 中下专职区：五大可视化舞台调试器（常驻显示，完整 608×324 高度）
                // 将缩略图纹理统一路由到后台异步降采样缩略图池（max_dim=512），
                // 避免 4K 立绘/背景首次切页阻塞主线程，同时解码未完成时保留卡片底色槽不闪白块。
                if let Some(g) = &self.game {
                    let store_arc: Arc<dyn AssetStore> = g.vm.assets.clone();
                    let dev_cmds = render_devtools_panel(
                        &mut self.dev_ui,
                        center_rect,
                        &mut self.dev_state,
                        &g.vm,
                        &mut self.ui_runtime.text,
                        pixel_scale,
                        true,
                    );
                    let mut requested_any_thumb = false;
                    for mut cmd in dev_cmds {
                        let keep = match &mut cmd {
                            UiDrawCommand::Quad {
                                texture: Some(tex_key),
                                ..
                            } => match tex_key {
                                TextureKey::FilePath(path) => {
                                    requested_any_thumb = true;
                                    if let Some(thumb_key) =
                                        renderer.request_file_thumbnail_async(path, 512)
                                    {
                                        *tex_key = thumb_key;
                                        true
                                    } else {
                                        false
                                    }
                                }
                                TextureKey::Asset(rel) => {
                                    requested_any_thumb = true;
                                    if let Some(thumb_key) = renderer
                                        .request_asset_thumbnail_async(
                                            Arc::clone(&store_arc),
                                            rel,
                                            512,
                                        )
                                    {
                                        *tex_key = thumb_key;
                                        true
                                    } else {
                                        false
                                    }
                                }
                                _ => true,
                            },
                            _ => true,
                        };
                        if keep {
                            cmds.push(cmd);
                        }
                    }
                    if requested_any_thumb {
                        renderer.pump_prefetched_textures_budget(4.0);
                    }
                }
            }

            // 3. 右侧全高区：竖向 .rpy 剧本编辑器 或 2 列大图「美术素材库」（变量/日志由外壳渲染）
            if self.wb_right_tab == "editor" {
                let exec_line = self
                    .game
                    .as_ref()
                    .and_then(|g| g.vm.current_source_location())
                    .and_then(|(f, l, _)| {
                        if self.code_editor.current_rel_path() == Some(f.as_str()) {
                            Some(l)
                        } else {
                            None
                        }
                    });
                let ed_cmds = self.code_editor.render(
                    right_rect,
                    exec_line,
                    &mut self.ui_runtime.text,
                    pixel_scale,
                );
                cmds.extend(ed_cmds);
            } else if self.wb_right_tab == "localization" {
                let loc_cmds = self.localization_panel.render(
                    right_rect,
                    &mut self.ui_runtime.text,
                    pixel_scale,
                );
                cmds.extend(loc_cmds);
            } else if self.wb_right_tab == "assets" {
                let store: Option<Arc<dyn AssetStore>> = self
                    .game
                    .as_ref()
                    .map(|g| g.vm.assets.clone() as Arc<dyn AssetStore>);
                let ab_cmds = self.asset_browser.render(
                    right_rect,
                    store,
                    renderer,
                    &mut self.ui_runtime.text,
                    pixel_scale,
                );
                cmds.extend(ab_cmds);
            }

            // 3.5 非遮挡站位/动画配置浮窗（叠于右侧代码区上方，完整暴露 16:9 实时舞台）
            if self.stage_config_editor.is_open() {
                let panel_rect = self.stage_config_panel_rect();
                let modal_cmds = self.stage_config_editor.render_panel(
                    panel_rect,
                    &mut self.ui_runtime.text,
                    pixel_scale,
                );
                cmds.extend(modal_cmds);
            }
        }

        // 4. 跨平台无边框窗口控制（macOS 为沉浸式全幅无独立顶栏；Windows/Linux 独占顶部物理区域 Pass + 内容层弹出下拉菜单）
        let show_win = self.shows_win_caption_buttons() && !self.window_fullscreen && top_inset_px > 0.5;
        let inline_bar = if show_win && self.uses_custom_inline_menu_bar() {
            Some(self.build_app_menu_bar())
        } else {
            None
        };
        let title = self.window_title();
        if show_win {
            let sf = self.window_scale_factor.clamp(0.5, 8.0);
            let tw = target_size.0.max(1) as f32;
            let bar_w = (tw / sf).max(320.0);
            let bar_h = menu_bar_ui::TITLE_BAR_HEIGHT;
            let bar_pixel_scale = [tw / bar_w, top_inset_px / bar_h];
            let min_vx = ui_vt.physical_to_virtual(4.0 * sf, top_inset_px).0;
            let max_vx = ui_vt
                .physical_to_virtual((tw - 6.0 * sf).max(4.0 * sf), top_inset_px)
                .0;
            let out = self.custom_menu_ui.render(
                &title,
                inline_bar.as_ref(),
                true,
                bar_w,
                bar_pixel_scale,
                |anchor_bar_x| {
                    let phys_x = anchor_bar_x * bar_pixel_scale[0];
                    let (vx, vy) = ui_vt.physical_to_virtual(phys_x, top_inset_px);
                    [vx, vy]
                },
                [min_vx, max_vx],
                pixel_scale,
                &mut self.ui_runtime.text,
            );
            renderer.set_top_bar_commands(out.bar_commands, [bar_w, bar_h]);
            cmds.extend(out.popup_commands);
        } else {
            let _ = self.custom_menu_ui.render(
                &title,
                None,
                false,
                VIRTUAL_WIDTH,
                pixel_scale,
                |x| [x, 0.0],
                [0.0, VIRTUAL_WIDTH],
                pixel_scale,
                &mut self.ui_runtime.text,
            );
            renderer.clear_top_bar_commands();
        }

        for up in self.ui_runtime.text.take_uploads() {
            renderer.update_glyph_atlas_region(up.x, up.y, up.w, up.h, &up.rgba);
        }

        cmds
    }
}

impl AppController for LauncherApp {
    fn window_title(&self) -> String {
        if self.in_workbench {
            if let Some(p) = self.selected_project() {
                format!("{} — {}", p.display_name, brand::STUDIO_NAME)
            } else {
                format!("{} — 创作工作台", brand::STUDIO_NAME)
            }
        } else {
            format!("{} — 项目中心", brand::BRAND_NAME)
        }
    }

    fn initial_size(&self) -> (u32, u32) {
        if self.shows_win_caption_buttons() {
            (1280, 720 + menu_bar_ui::TITLE_BAR_HEIGHT as u32)
        } else {
            (1280, 720)
        }
    }

    fn borderless_chrome(&self) -> bool {
        true
    }

    fn on_close_requested(&mut self) -> bool {
        self.flush_editor_live_preview_and_autosave();
        true
    }

    fn content_top_inset_px_for_size(
        &self,
        _inner_w_px: u32,
        inner_h_px: u32,
        scale_factor: f64,
    ) -> Option<f32> {
        Some(Self::compute_top_bar_inset_px(
            self.shows_win_caption_buttons() && !self.window_fullscreen,
            inner_h_px,
            scale_factor as f32,
        ))
    }

    fn borderless_resize_exclusion_rect(&self) -> Option<[f32; 4]> {
        if self.shows_win_caption_buttons() && !self.window_fullscreen && self.pointer_in_top_bar {
            let bar_w = self.custom_menu_ui.last_width().max(320.0);
            Some([
                (bar_w - 138.0).max(0.0),
                -menu_bar_ui::TITLE_BAR_HEIGHT,
                138.0,
                menu_bar_ui::TITLE_BAR_HEIGHT,
            ])
        } else {
            None
        }
    }

    fn on_window_maximized_changed(&mut self, maximized: bool) {
        self.custom_menu_ui.is_maximized = maximized;
    }

    fn on_window_fullscreen_changed(&mut self, fullscreen: bool) {
        self.window_fullscreen = fullscreen;
    }

    fn on_scale_factor_changed(&mut self, scale_factor: f64) {
        self.window_scale_factor = scale_factor.clamp(0.5, 8.0) as f32;
    }

    fn on_theme_changed(&mut self, is_dark: bool) {
        if self.system_is_dark != is_dark {
            self.system_is_dark = is_dark;
            self.apply_launcher_theme();
            self.sync_ui_state();
        }
    }

    fn menu_bar(&self) -> Option<AppMenuBar> {
        Some(self.build_app_menu_bar())
    }

    fn on_menu_action(&mut self, action_id: &str) {
        self.clear_viewport_hold_skip();
        self.dispatch_menu_action(action_id);
    }

    fn app_id(&self) -> Option<String> {
        Some(brand::BUNDLE_ID.into())
    }

    fn app_icon_bytes(&self) -> Option<Vec<u8>> {
        // macOS 下若当前进程运行于包含原生 Assets.car（Apple 浅色/深色/Liquid Glass 自适应图标）
        // 的 .app 包内，跳过 NSApplication::setApplicationIconImage 覆盖，保留系统原生深浅色自适应 Dock 图标。
        #[cfg(target_os = "macos")]
        if running_inside_adaptive_macos_bundle() {
            return None;
        }
        Some(brand::LAUNCHER_ICON_PNG.to_vec())
    }

    fn window_icon(&self) -> Option<(u32, u32, Vec<u8>)> {
        load_launcher_window_icon()
    }

    fn preferred_backend(&self) -> GraphicsBackendChoice {
        GraphicsBackendChoice::Auto
    }

    fn viewport_fit(&self) -> ViewportFit {
        ViewportFit::Contain
    }

    fn wants_pointer_cursor(&self) -> bool {
        if self.is_editor_fullscreen() {
            return self.custom_menu_ui.is_hovered_interactive()
                || self.ui_runtime.has_hovered_target()
                || self.code_editor.is_hovered_interactive();
        }
        let vp_rect = self.viewport_rect();
        self.custom_menu_ui.is_hovered_interactive()
            || self.ui_runtime.has_hovered_target()
            || (self.in_workbench && self.stage_config_editor.is_hovered_interactive())
            || (self.in_workbench && self.dev_ui.is_hovered())
            || (self.in_workbench
                && self.wb_right_tab == "assets"
                && self.asset_browser.is_hovered())
            || (self.in_workbench
                && self.wb_right_tab == "localization"
                && self.localization_panel.is_hovered())
            || (self.in_workbench
                && self.wb_right_tab == "editor"
                && self.code_editor.is_hovered_interactive())
            || (self.in_workbench
                && point_in_rect(self.pointer[0], self.pointer[1], vp_rect)
                && self
                    .game
                    .as_ref()
                    .is_some_and(|g| g.has_hovered_target()))
    }

    fn on_ready(&mut self, active_backend_name: &str, renderer: &mut SakiRenderer) {
        if startup_timing_enabled() {
            if let Some(t0) = PROCESS_START_INSTANT.get() {
                eprintln!(
                    "[saki_timing] on_ready.enter (since main): {:.1} ms",
                    t0.elapsed().as_secs_f64() * 1000.0
                );
            }
        }
        let t_ready = Instant::now();
        self.active_backend_name = active_backend_name.to_string();
        self.apply_launcher_theme();
        renderer.set_clear_color(self.resolved_theme().palette().clear_color_wgpu());
        renderer.set_active_glyph_atlas(0);
        renderer.set_viewport_fit(self.viewport_fit());
        let init_size = self.initial_size();
        let init_h_px = ((init_size.1 as f32) * self.window_scale_factor.clamp(0.5, 8.0)).round() as u32;
        let init_inset = Self::compute_top_bar_inset_px(
            self.shows_win_caption_buttons() && !self.window_fullscreen,
            init_h_px,
            self.window_scale_factor,
        );
        renderer.set_content_top_inset_px(init_inset);
        self.ui_runtime.start_warmup(renderer);
        self.sync_ui_state();
        log_startup_timing("on_ready.body", t_ready);
    }

    fn tick_and_render(
        &mut self,
        dt: f32,
        renderer: &mut SakiRenderer,
        target_view: &wgpu::TextureView,
        target_size: (u32, u32),
    ) {
        let is_first_frame = {
            static FIRST_FRAME_ENTER: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            startup_timing_enabled()
                && !FIRST_FRAME_ENTER.swap(true, std::sync::atomic::Ordering::Relaxed)
        };
        let t_ff_start = Instant::now();
        if is_first_frame {
            if let Some(t0) = PROCESS_START_INSTANT.get() {
                eprintln!(
                    "[saki_timing] first_frame.enter (since main): {:.1} ms",
                    t0.elapsed().as_secs_f64() * 1000.0
                );
            }
        }

        if let Some(t) = self.ui_state.toast.as_mut() {
            t.remaining_secs -= dt;
            if t.remaining_secs <= 0.0 {
                self.ui_state.toast = None;
            }
        }

        // 消费后台任务流式日志与环境探测事件
        let mut need_sync = false;
        for ev in self.tasks.poll() {
            need_sync = true;
            match ev {
                TaskEvent::Log(line) => {
                    self.logs.push(line);
                    if self.logs.len() > 260 {
                        self.logs.remove(0);
                    }
                }
                TaskEvent::EnvProbed(st) => {
                    self.env_status = st;
                }
                TaskEvent::SteamAchievements {
                    request_id,
                    project_path,
                    report,
                } => {
                    if request_id != self.ach_request_id {
                        continue;
                    }
                    self.ach_busy = false;
                    self.ach_project_path = Some(project_path);
                    self.ach_status_msg = report.message.clone();
                    if report.ok {
                        self.ach_rows = report.achievements;
                        let unlocked_set: BTreeSet<String> = self
                            .ach_rows
                            .iter()
                            .filter(|a| a.unlocked)
                            .map(|a| a.id.clone())
                            .collect();
                        self.ach_selected.retain(|id| unlocked_set.contains(id));
                        self.push_log(&format!("[steam] {}", report.message));
                        if !report.cleared.is_empty() {
                            self.show_toast(&report.message);
                        }
                    } else {
                        self.ach_rows.clear();
                        self.ach_selected.clear();
                        self.push_log(&format!("[steam] {}", report.message));
                    }
                }
                TaskEvent::ConvertCompleted { out_dir } => {
                    let prev_selected_path = self.selected_project().map(|p| p.path.clone());
                    self.projects = discover_projects_with_context(&self.discovery_ctx).projects;
                    let target_path = if self.in_workbench {
                        prev_selected_path
                    } else {
                        let out_canon = out_dir.canonicalize().ok();
                        let found_in_discovered = self.projects.iter().any(|p| {
                            p.path == out_dir
                                || (out_canon.is_some() && p.path.canonicalize().ok() == out_canon)
                        });
                        if !found_in_discovered {
                            if let Some(meta) = ProjectMeta::load(&out_dir) {
                                self.projects.push(meta);
                            }
                        }
                        Some(out_dir)
                    };
                    if let Some(tp) = target_path {
                        let tp_canon = tp.canonicalize().ok();
                        if let Some(idx) = self.projects.iter().position(|p| {
                            p.path == tp
                                || (tp_canon.is_some() && p.path.canonicalize().ok() == tp_canon)
                        }) {
                            if !self.in_workbench && idx != self.selected_idx {
                                self.game = None;
                                self.game_project_idx = None;
                            }
                            self.selected_idx = idx;
                        }
                    }
                    if self.selected_idx >= self.projects.len() {
                        self.selected_idx = self.projects.len().saturating_sub(1);
                    }
                }
                TaskEvent::Finished {
                    label,
                    ok,
                    summary,
                    refresh_env,
                } => {
                    self.last_build_result = summary.clone();
                    self.push_log(&format!(
                        "[{}] {}: {summary}",
                        if ok { "完成" } else { "失败" },
                        label
                    ));
                    self.show_toast(&summary);
                    if refresh_env {
                        self.tasks.spawn_probe_env(self.workspace_root.clone());
                    }
                }
            }
        }

        self.status_poll_timer += dt;
        if self.dev_server.is_some() && self.status_poll_timer >= 0.5 {
            self.status_poll_timer = 0.0;
            need_sync = true;
        }

        // 消费真 Fluent UI 按钮动作
        let cmds_pending = std::mem::take(&mut self.pending_commands);
        for cmd in cmds_pending {
            if let UiCommand::Custom { action, arg } = cmd {
                self.handle_custom_action(&action, arg.as_deref());
                need_sync = false;
            }
        }

        if self.in_workbench {
            if self.poll_async_workbench_load() {
                need_sync = true;
            }
            self.code_editor.tick(dt);

            let mut script_reloaded_externally = false;
            if let Some(g) = self.game.as_mut() {
                let poll = g.poll_file_watcher(renderer, &mut self.dev_state);
                if poll.script_reloaded {
                    script_reloaded_externally = true;
                }
                if poll.image_changed {
                    self.dev_ui.invalidate_texture_cache();
                }
                if poll.script_reloaded || poll.image_changed || poll.audio_changed {
                    self.asset_browser.sync_from_vm(&g.vm);
                }
                for n in poll.notices {
                    self.logs
                        .push(format!("[{}] {n}", Local::now().format("%H:%M:%S")));
                    self.show_toast(&n);
                    need_sync = true;
                }
            }
            if script_reloaded_externally {
                self.reload_open_script_if_clean();
                if let Some(g) = self.game.as_ref() {
                    let default_lang = g.vm.ui.settings.default_script_language.clone();
                    self.code_editor.set_default_script_language(&default_lang);
                }
                if !self.localization_panel.is_dirty() {
                    self.localization_panel.reload_character_file_from_disk();
                    if let Some(rel) = self
                        .localization_panel
                        .current_file_rel_path()
                        .map(str::to_string)
                    {
                        self.localization_panel.reload_file_from_disk(&rel);
                    }
                    if let Some(rel) = self.code_editor.current_rel_path().map(str::to_string) {
                        self.localization_panel.reload_file_from_disk(&rel);
                    }
                }
            }

            if self.process_pending_dev_actions(renderer) {
                need_sync = true;
            }
            if self.poll_editor_live_preview() {
                need_sync = true;
            }

            // 60fps 离屏渲染嵌入式游戏到槽位 1 -> TextureKey::Named("editor_game_view")
            let t_game_vp = Instant::now();
            if let Some(g) = self.game.as_mut() {
                g.tick_and_render_into_viewport(dt, renderer);
                if self.stage_config_editor.is_anim_mode() && !g.vm.scene.has_active_atl() {
                    self.stage_config_editor.sync_playback_finished();
                }
                self.dev_state.sync_stage_from_vm(&g.vm);
            }
            if is_first_frame {
                log_startup_timing("first_frame.embedded_viewport", t_game_vp);
            }
            self.sync_editor_with_vm_location();
        }

        if need_sync {
            self.sync_ui_state();
        }

        renderer.set_clear_color(self.resolved_theme().palette().clear_color_wgpu());
        let t_cmds = Instant::now();
        let cmds = self.build_full_frame_commands(dt, target_size, renderer);
        if is_first_frame {
            log_startup_timing("first_frame.build_cmds", t_cmds);
        }
        let asset_store: Option<Arc<dyn AssetStore>> =
            self.game.as_ref().map(|g| g.vm.assets.clone());
        let t_rf = Instant::now();
        renderer.render_frame(
            target_view,
            target_size,
            None,
            asset_store.as_deref(),
            false,
            &cmds,
        );
        if is_first_frame {
            log_startup_timing("first_frame.render_frame", t_rf);
            log_startup_timing("first_frame.total", t_ff_start);
            if let Some(t0) = PROCESS_START_INSTANT.get() {
                eprintln!(
                    "[saki_timing] TOTAL_TO_FIRST_FRAME_END: {:.1} ms",
                    t0.elapsed().as_secs_f64() * 1000.0
                );
            }
        }
    }

    fn on_pointer_physical(&mut self, _px: f32, py: f32, target_size: (u32, u32)) {
        let inset = self.active_top_bar_inset_px(target_size);
        self.pointer_in_top_bar = inset > 0.5 && py >= 0.0 && py < inset;
    }

    fn on_pointer_move(&mut self, vx: f32, vy: f32) {
        self.pointer = [vx, vy];
        self.custom_menu_ui
            .on_pointer_move(vx, vy, self.pointer_in_top_bar);
        if self.pointer_in_top_bar {
            self.ui_runtime
                .on_pointer_move(-10000.0, -10000.0, &mut self.pending_commands);
            if self.in_workbench {
                if let Some(g) = self.game.as_mut() {
                    g.on_viewport_pointer_leave();
                }
            }
            return;
        }
        self.ui_runtime
            .on_pointer_move(vx, vy, &mut self.pending_commands);
        if self.in_workbench {
            if self.is_editor_fullscreen() {
                self.code_editor.on_pointer_move(
                    vx,
                    vy,
                    &mut self.ui_runtime.text,
                    self.last_pixel_scale,
                );
                if let Some(g) = self.game.as_mut() {
                    g.on_viewport_pointer_leave();
                }
            } else {
                let vp_rect = self.viewport_rect();
                if self.stage_config_editor.is_open() {
                    let metrics = self.current_stage_editor_metrics();
                    let (consumed, evs) =
                        self.stage_config_editor
                            .on_pointer_move(vx, vy, vp_rect, metrics.as_ref());
                    if !evs.is_empty() {
                        self.handle_stage_config_editor_events(evs);
                    }
                    if consumed {
                        if let Some(g) = self.game.as_mut() {
                            g.on_viewport_pointer_leave();
                        }
                        return;
                    }
                }
                self.dev_ui.on_pointer_move(vx, vy);
                if self.wb_right_tab == "assets" {
                    self.asset_browser.on_pointer_move(vx, vy);
                } else if self.wb_right_tab == "localization" {
                    self.localization_panel.on_pointer_move(vx, vy);
                } else if self.wb_right_tab == "editor" {
                    self.code_editor.on_pointer_move(
                        vx,
                        vy,
                        &mut self.ui_runtime.text,
                        self.last_pixel_scale,
                    );
                }
                if point_in_rect(vx, vy, vp_rect) {
                    let (gx, gy) = self.map_to_viewport_coords(vx, vy);
                    if let Some(g) = self.game.as_mut() {
                        g.on_viewport_pointer_move(gx, gy);
                    }
                } else if let Some(g) = self.game.as_mut() {
                    g.on_viewport_pointer_leave();
                }
            }
        }
    }

    fn on_pointer_down(&mut self, vx: f32, vy: f32, button: PointerButton) {
        self.pointer = [vx, vy];
        // 先检查独立顶栏交互/拖拽（`pointer_in_top_bar == true`）或内容区已展开下拉菜单（`pointer_in_top_bar == false`）
        if button == PointerButton::Left {
            match self
                .custom_menu_ui
                .on_interactive_pointer_down(vx, vy, self.pointer_in_top_bar)
            {
                TitleBarEvent::Minimize => {
                    self.app_actions.push(AppAction::MinimizeWindow);
                    return;
                }
                TitleBarEvent::ToggleMaximize => {
                    self.app_actions.push(AppAction::ToggleMaximizeWindow);
                    return;
                }
                TitleBarEvent::Close => {
                    self.app_actions.push(AppAction::Quit);
                    return;
                }
                TitleBarEvent::DragWindow => {
                    self.app_actions.push(AppAction::DragWindow);
                    return;
                }
                TitleBarEvent::MenuAction(action_id) => {
                    self.dispatch_menu_action(&action_id);
                    return;
                }
                TitleBarEvent::Consumed => return,
                TitleBarEvent::None => {}
            }
        }
        if self.pointer_in_top_bar {
            return;
        }
        if self.in_workbench {
            let editor_fs = self.is_editor_fullscreen();
            let vp_rect = self.viewport_rect();
            let center_rect = self.center_dock_rect();
            let right_rect = self.right_editor_rect();

            if !editor_fs && button == PointerButton::Left && self.stage_config_editor.is_open() {
                let metrics = self.current_stage_editor_metrics();
                let (consumed, evs) =
                    self.stage_config_editor
                        .on_pointer_down(vx, vy, vp_rect, metrics.as_ref());
                if consumed {
                    self.blur_viewport();
                    self.ui_runtime.clear_focus();
                    self.code_editor.focused = false;
                    self.code_editor.find_focused = false;
                    self.asset_browser.filter_focused = false;
                    self.localization_panel.clear_focus();
                    if !evs.is_empty() {
                        self.handle_stage_config_editor_events(evs);
                    }
                    return;
                }
            }

            if !editor_fs && button == PointerButton::Left && point_in_rect(vx, vy, center_rect) {
                self.blur_viewport();
                self.ui_runtime.clear_focus();
                self.code_editor.focused = false;
                self.code_editor.find_focused = false;
                self.asset_browser.filter_focused = false;
                self.localization_panel.clear_focus();
                let (consumed, actions) =
                    self.dev_ui.on_pointer_down(vx, vy, &mut self.dev_state);
                self.pending_dev_actions.extend(actions);
                if consumed {
                    return;
                }
            }

            if !editor_fs
                && button == PointerButton::Left
                && self.wb_right_tab == "assets"
                && point_in_rect(vx, vy, right_rect)
            {
                self.blur_viewport();
                self.ui_runtime.clear_focus();
                self.code_editor.focused = false;
                self.code_editor.find_focused = false;
                self.localization_panel.clear_focus();
                let (consumed, ev) = self.asset_browser.on_pointer_down(vx, vy);
                if let Some(e) = ev {
                    self.handle_asset_browser_event(e);
                }
                if consumed {
                    return;
                }
            } else {
                self.asset_browser.filter_focused = false;
            }

            if !editor_fs
                && button == PointerButton::Left
                && self.wb_right_tab == "localization"
                && (point_in_rect(vx, vy, right_rect) || self.localization_panel.is_hovered())
            {
                self.blur_viewport();
                self.ui_runtime.clear_focus();
                self.code_editor.focused = false;
                self.code_editor.find_focused = false;
                self.asset_browser.filter_focused = false;
                let (consumed, evs) = self.localization_panel.on_pointer_down(vx, vy);
                self.handle_loc_panel_events(evs);
                if consumed {
                    return;
                }
            } else {
                self.localization_panel.clear_focus();
            }

            if button == PointerButton::Left
                && self.wb_right_tab == "editor"
                && point_in_rect(vx, vy, right_rect)
            {
                self.blur_viewport();
                self.ui_runtime.clear_focus();
                self.asset_browser.filter_focused = false;
                self.localization_panel.clear_focus();
                let prev_line = self.code_editor.cursor_line_col().0;
                let prev_rev = self.code_editor.revision();
                let (consumed, evs) = self.code_editor.on_pointer_down(
                    vx,
                    vy,
                    &mut self.ui_runtime.text,
                    self.last_pixel_scale,
                );
                let has_explicit_or_voice = evs.iter().any(|e| {
                    matches!(e, EditorEvent::JumpToLine(_) | EditorEvent::PlayVoice(_))
                });
                self.handle_editor_events(evs);
                let rev_changed = self.code_editor.revision() != prev_rev;
                // 点击任意代码行时自动把左侧 16:9 舞台同步预览到该行（所见即所得）
                let new_line = self.code_editor.cursor_line_col().0;
                let mut synced_wb_fields = false;
                if consumed && !has_explicit_or_voice && new_line != prev_line {
                    self.flush_editor_live_preview_and_autosave();
                    if let Some(rel) = self.code_editor.current_rel_path().map(str::to_string) {
                        if let Some(g) = self.game.as_mut() {
                            if g.vm.jump_to_file_line(&rel, new_line) {
                                if g.paused {
                                    g.vm.scene.settle_for_snapshot();
                                } else {
                                    g.vm.scene.active_transition = None;
                                }
                                g.clear_transient_dialogue_transitions();
                                g.pump_vm_events();
                                self.dev_state.sync_stage_from_vm(&g.vm);
                                self.last_exec_loc = g
                                    .vm
                                    .current_source_location()
                                    .map(|(f, l, _)| (f, l))
                                    .or(Some((rel, new_line)));
                                self.last_editor_synced_exec_loc = self.last_exec_loc.clone();
                                self.localization_panel.set_current_exec_location(
                                    self.last_exec_loc.as_ref().map(|(f, l)| (f.as_str(), *l)),
                                );
                                self.sync_workbench_ui_fields();
                                synced_wb_fields = true;
                            }
                        }
                    }
                }
                if rev_changed && !synced_wb_fields {
                    self.sync_workbench_ui_fields();
                }
                if consumed {
                    return;
                }
            } else {
                self.code_editor.focused = false;
                self.code_editor.find_focused = false;
            }

            if !editor_fs && point_in_rect(vx, vy, vp_rect) {
                self.flush_editor_live_preview_and_autosave();
                self.viewport_focused = true;
                self.ui_runtime.clear_focus();
                self.code_editor.focused = false;
                self.code_editor.find_focused = false;
                self.asset_browser.filter_focused = false;
                self.localization_panel.clear_focus();
                let (gx, gy) = self.map_to_viewport_coords(vx, vy);
                if let Some(g) = self.game.as_mut() {
                    g.on_viewport_pointer_down(gx, gy, button);
                    self.dev_state.sync_stage_from_vm(&g.vm);
                }
                return;
            }
            self.blur_viewport();
        }

        if button == PointerButton::Left {
            let ui_consumed = self
                .ui_runtime
                .on_pointer_down(vx, vy, &mut self.pending_commands);
            if ui_consumed {
                self.code_editor.focused = false;
                self.code_editor.find_focused = false;
                self.asset_browser.filter_focused = false;
                self.localization_panel.clear_focus();
                self.blur_viewport();
            } else {
                let drag_height = if self.in_workbench { 38.0 } else { 56.0 };
                match self
                    .custom_menu_ui
                    .on_drag_area_pointer_down(vx, vy, drag_height)
                {
                    TitleBarEvent::DragWindow => {
                        self.app_actions.push(AppAction::DragWindow);
                    }
                    TitleBarEvent::ToggleMaximize => {
                        self.app_actions.push(AppAction::ToggleMaximizeWindow);
                    }
                    _ => {}
                }
            }
        }
    }

    fn on_pointer_up(&mut self, vx: f32, vy: f32, button: PointerButton) {
        self.pointer = [vx, vy];
        if self.pointer_in_top_bar {
            if self.in_workbench {
                let (stage_up_consumed, stage_up_evs) = self.stage_config_editor.on_pointer_up();
                if !stage_up_evs.is_empty() {
                    self.handle_stage_config_editor_events(stage_up_evs);
                }
                if !stage_up_consumed {
                    self.code_editor.on_pointer_up();
                    self.localization_panel.on_pointer_up();
                    if !self.is_editor_fullscreen() {
                        if let Some(g) = self.game.as_mut() {
                            g.on_viewport_pointer_up(-1.0, -1.0, button);
                        }
                    }
                }
            }
            if button == PointerButton::Left {
                self.ui_runtime.on_pointer_up(
                    -10000.0,
                    -10000.0,
                    &self.ui_state,
                    &mut self.pending_commands,
                );
            }
            return;
        }
        if self.in_workbench {
            let (stage_up_consumed, stage_up_evs) = self.stage_config_editor.on_pointer_up();
            if !stage_up_evs.is_empty() {
                self.handle_stage_config_editor_events(stage_up_evs);
            }
            if stage_up_consumed {
                return;
            }
            self.code_editor.on_pointer_up();
            self.localization_panel.on_pointer_up();
            if !self.is_editor_fullscreen() {
                let vp_rect = self.viewport_rect();
                let in_vp = point_in_rect(vx, vy, vp_rect);
                if self.game.is_some() {
                    // 无论鼠标松开坐标是否在预览视口内，都通知运行中的预览实例结束拖拽，防止滑块卡死
                    let (gx, gy) = if in_vp {
                        self.map_to_viewport_coords(vx, vy)
                    } else {
                        (-1.0, -1.0)
                    };
                    if let Some(g) = self.game.as_mut() {
                        g.on_viewport_pointer_up(gx, gy, button);
                    }
                }
                if in_vp {
                    return;
                }
            }
        }
        if button == PointerButton::Left {
            self.ui_runtime
                .on_pointer_up(vx, vy, &self.ui_state, &mut self.pending_commands);
        }
    }

    fn on_scroll_xy(&mut self, delta_x: f32, delta_y: f32) {
        if self.pointer_in_top_bar {
            return;
        }
        if self.in_workbench {
            let [mx, my] = self.pointer;
            if self.stage_config_editor.is_open() {
                let vp_rect = self.viewport_rect();
                let metrics = self.current_stage_editor_metrics();
                let (consumed, evs) = self.stage_config_editor.on_scroll(
                    mx,
                    my,
                    delta_y,
                    vp_rect,
                    metrics.as_ref(),
                );
                if !evs.is_empty() {
                    self.handle_stage_config_editor_events(evs);
                }
                if consumed {
                    return;
                }
            }
            let right_rect = self.right_editor_rect();
            if self.wb_right_tab == "editor" && point_in_rect(mx, my, right_rect) {
                let _ = self.code_editor.on_scroll_xy(delta_x, delta_y);
                return;
            }
        }
        self.on_scroll(delta_y);
    }

    fn on_scroll(&mut self, delta_y: f32) {
        if self.pointer_in_top_bar {
            return;
        }
        if self.in_workbench {
            let [mx, my] = self.pointer;
            let vp_rect = self.viewport_rect();
            if self.stage_config_editor.is_open() {
                let metrics = self.current_stage_editor_metrics();
                let (consumed, evs) = self.stage_config_editor.on_scroll(
                    mx,
                    my,
                    delta_y,
                    vp_rect,
                    metrics.as_ref(),
                );
                if !evs.is_empty() {
                    self.handle_stage_config_editor_events(evs);
                }
                if consumed {
                    return;
                }
            }
            let center_rect = self.center_dock_rect();
            let right_rect = self.right_editor_rect();
            if self.wb_right_tab == "assets" && self.asset_browser.on_scroll(delta_y) {
                return;
            }
            if self.wb_right_tab == "localization" && self.localization_panel.on_scroll(delta_y) {
                return;
            }
            if self.wb_right_tab == "editor" && point_in_rect(mx, my, right_rect) {
                let _ = self.code_editor.on_scroll(delta_y);
                return;
            }
            if self.is_editor_fullscreen() {
                return;
            }
            if point_in_rect(mx, my, center_rect) {
                self.dev_ui.on_pointer_move(mx, my);
                let _ = self.dev_ui.on_scroll(delta_y, &mut self.dev_state);
                return;
            }
            if self.dev_ui.on_scroll(delta_y, &mut self.dev_state) {
                return;
            }
            if point_in_rect(mx, my, vp_rect) {
                self.code_editor.focused = false;
                self.code_editor.find_focused = false;
                self.asset_browser.filter_focused = false;
                self.localization_panel.clear_focus();
                if let Some(g) = self.game.as_mut() {
                    g.on_viewport_scroll(delta_y);
                }
                return;
            }
        }
        self.ui_runtime.on_scroll(delta_y);
    }

    fn on_pinch(&mut self, vx: f32, vy: f32, scale_factor: f32, pan_dx: f32, pan_dy: f32) {
        self.pointer = [vx, vy];
        if self.pointer_in_top_bar || !self.in_workbench || self.is_editor_fullscreen() {
            return;
        }
        let vp_rect = self.viewport_rect();
        if self.stage_config_editor.is_open() {
            return;
        }
        if point_in_rect(vx, vy, vp_rect) {
            let (gx, gy) = self.map_to_viewport_coords(vx, vy);
            let (lw, lh) = self
                .game
                .as_ref()
                .map(|g| g.logical_size())
                .unwrap_or((VIRTUAL_WIDTH, VIRTUAL_HEIGHT));
            let game_pan_dx = (pan_dx / vp_rect[2].max(1.0)) * lw;
            let game_pan_dy = (pan_dy / vp_rect[3].max(1.0)) * lh;
            if let Some(g) = self.game.as_mut() {
                g.on_viewport_pinch(gx, gy, scale_factor, game_pan_dx, game_pan_dy);
            }
        }
    }

    fn on_pointer_cancel(&mut self) {
        self.ui_runtime.cancel_drag();
        if let Some(g) = self.game.as_mut() {
            g.on_viewport_pointer_cancel();
        }
    }

    fn on_modifiers_changed(&mut self, modifiers: AppModifiers) {
        self.stage_config_editor.set_shift_held(modifiers.shift);
        if self.in_workbench {
            if let Some(g) = self.game.as_mut() {
                if self.viewport_focused && !self.ui_runtime.is_input_focused() {
                    g.on_viewport_modifiers_changed(modifiers);
                } else if g.ctrl_held || g.super_held {
                    g.on_viewport_focus_lost();
                }
            }
        }
    }

    fn on_focus_changed(&mut self, focused: bool) {
        if !focused {
            self.ui_runtime.cancel_drag();
            if let Some(g) = self.game.as_mut() {
                g.on_viewport_focus_lost();
            }
        }
    }

    fn on_cursor_in_window_changed(&mut self, in_window: bool) {
        if !in_window {
            self.pointer_in_top_bar = false;
            self.custom_menu_ui
                .on_pointer_move(-10000.0, -10000.0, false);
            if let Some(g) = self.game.as_mut() {
                g.on_viewport_pointer_leave();
            }
        }
    }

    fn on_key(&mut self, key: AppKey, pressed: bool, modifiers: AppModifiers) {
        self.stage_config_editor.set_shift_held(modifiers.shift);
        if !pressed {
            if self.in_workbench
                && (self.viewport_focused || matches!(key, AppKey::Control | AppKey::Super))
            {
                if let Some(g) = self.game.as_mut() {
                    g.on_viewport_key_event(key, false, modifiers);
                }
            }
            return;
        }
        let cmd = modifiers.super_key || modifiers.ctrl;

        if self.uses_custom_inline_menu_bar()
            && self.custom_menu_ui.is_open()
            && matches!(key, AppKey::Escape)
        {
            self.custom_menu_ui.close();
            return;
        }

        // 站位/动画编辑浮窗处于打开态时优先处理键盘（输入、粘贴、保存、Esc 关闭）
        if self.in_workbench && self.stage_config_editor.is_open() {
            if cmd
                && self.stage_config_editor.is_text_input_focused()
                && matches!(&key, AppKey::Char(c) if c.eq_ignore_ascii_case("v"))
            {
                if let Some(clip) = paste_from_clipboard() {
                    let (_, evs) = self.stage_config_editor.on_paste(&clip);
                    if !evs.is_empty() {
                        self.handle_stage_config_editor_events(evs);
                    }
                }
                self.clear_viewport_hold_skip();
                return;
            }
            let (consumed, evs) = self.stage_config_editor.on_key(key.clone(), modifiers);
            if !evs.is_empty() {
                self.handle_stage_config_editor_events(evs);
            }
            if consumed {
                self.clear_viewport_hold_skip();
                return;
            }
        }

        // 右侧素材库搜索框聚焦
        if self.in_workbench
            && self.wb_right_tab == "assets"
            && self.asset_browser.filter_focused
            && self.asset_browser.on_key(key.clone())
        {
            self.clear_viewport_hold_skip();
            return;
        }

        // 右侧多语言面板输入聚焦（或处于多语言 Tab 下 Cmd+S 保存 / Escape 关闭下拉）
        if self.in_workbench
            && self.wb_right_tab == "localization"
            && (self.localization_panel.is_focused()
                || (cmd
                    && matches!(&key, AppKey::Char(c) if c.eq_ignore_ascii_case("s"))
                    && !self.ui_runtime.is_input_focused())
                || matches!(key, AppKey::Escape))
        {
            let (consumed, evs) = self.localization_panel.on_key(
                key.clone(),
                modifiers,
                &mut self.ui_runtime.text,
                self.last_pixel_scale,
            );
            self.handle_loc_panel_events(evs);
            if consumed {
                self.clear_viewport_hold_skip();
                return;
            }
        }

        // F11 在工作台剧本板块中一键切换全屏 / 还原
        if self.in_workbench
            && matches!(key, AppKey::F11)
            && (self.wb_right_tab == "editor" || self.is_editor_fullscreen())
        {
            self.toggle_editor_fullscreen();
            self.clear_viewport_hold_skip();
            return;
        }

        // 工作台聚焦在右侧全高代码编辑器时优先处理
        if self.in_workbench && self.wb_right_tab == "editor" && self.code_editor.focused {
            let prev_rev = self.code_editor.revision();
            let evs = self.code_editor.on_key(key, modifiers);
            self.handle_editor_events(evs);
            if self.code_editor.revision() != prev_rev {
                self.sync_workbench_ui_fields();
            }
            self.clear_viewport_hold_skip();
            return;
        }

        // 工作台按下 Esc 且舞台调试器处于音乐/音效试听、画布/站位/动画预览或搜索聚焦态时，立即还原
        if self.in_workbench
            && matches!(key, AppKey::Escape)
            && (self.dev_state.music_preview_original.is_some()
                || self.dev_state.sound_preview_original.is_some()
                || self.dev_state.sound_search_focused
                || self.dev_state.canvas_preview_original.is_some()
                || self.dev_state.pose_preview_active
                || self.dev_state.pose_search_focused
                || self.dev_state.anim_preview_target.is_some()
                || self.dev_state.anim_search_focused)
        {
            let acts = self.dev_ui.on_escape(&mut self.dev_state);
            self.pending_dev_actions.extend(acts);
            self.clear_viewport_hold_skip();
            return;
        }

        // 舞台调试器站位/音效/动画搜索框键盘编辑（退格 / 回车）
        if self.in_workbench
            && (self.dev_state.anim_search_focused
                || self.dev_state.pose_search_focused
                || self.dev_state.sound_search_focused)
        {
            match key {
                AppKey::Backspace => {
                    let _ = self.dev_ui.on_backspace(&mut self.dev_state);
                }
                AppKey::Enter => {
                    if let Some(act) = self.dev_ui.on_enter(&mut self.dev_state) {
                        self.pending_dev_actions.push(act);
                    }
                }
                _ => {}
            }
            self.clear_viewport_hold_skip();
            return;
        }

        // 搜索框聚焦（项目中心搜索 / 工作台对白搜索）
        if self.ui_runtime.is_input_focused() {
            match key {
                AppKey::Backspace => {
                    if let Some((model, val)) = self.ui_runtime.on_backspace(&mut self.custom_data)
                    {
                        self.on_fluent_input_changed(&model, val);
                    }
                }
                AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("v") => {
                    if let Some(clip) = paste_from_clipboard() {
                        if let Some((model, val)) =
                            self.ui_runtime.on_text_input(&clip, &mut self.custom_data)
                        {
                            self.on_fluent_input_changed(&model, val);
                        }
                    }
                }
                _ => {}
            }
            self.clear_viewport_hold_skip();
            return;
        }

        if self.in_workbench {
            if cmd
                && matches!(&key, AppKey::Char(c) if c.eq_ignore_ascii_case("s"))
                && self.code_editor.current_rel_path().is_some()
            {
                self.clear_viewport_hold_skip();
                self.save_editor_and_hot_reload();
                return;
            }
            if cmd && matches!(&key, AppKey::Char(_)) {
                // Cmd/Ctrl + 字母快捷键不应维持或误触发游戏区快进
                self.clear_viewport_hold_skip();
                return;
            }
            if modifiers.shift
                && !modifiers.ctrl
                && !modifiers.super_key
                && matches!(&key, AppKey::Char(c) if c.eq_ignore_ascii_case("r"))
            {
                self.pending_dev_actions.push(DevToolsAction::HotReload);
                return;
            }
            if self.viewport_focused {
                if let Some(g) = self.game.as_mut() {
                    g.on_viewport_key_event(key, true, modifiers);
                }
            }
        }
    }

    fn on_text_commit(&mut self, text: &str) {
        if self.in_workbench {
            if self.stage_config_editor.is_open() {
                let (consumed, evs) = self.stage_config_editor.on_text_commit(text);
                if !evs.is_empty() {
                    self.handle_stage_config_editor_events(evs);
                }
                if consumed {
                    return;
                }
            }
            if self.wb_right_tab == "assets" && self.asset_browser.on_text_commit(text) {
                return;
            }
            if self.wb_right_tab == "localization" && self.localization_panel.on_text_commit(text)
            {
                return;
            }
            if self.wb_right_tab == "editor" && self.code_editor.on_text_commit(text) {
                self.sync_workbench_ui_fields();
                return;
            }
            if self.dev_ui.on_text_commit(text, &mut self.dev_state) {
                return;
            }
        }
        if let Some((model, val)) = self.ui_runtime.on_text_input(text, &mut self.custom_data) {
            self.on_fluent_input_changed(&model, val);
        }
    }

    fn on_ime_preedit(&mut self, text: &str) {
        if self.in_workbench
            && self.wb_right_tab == "localization"
            && self.localization_panel.is_focused()
        {
            self.localization_panel.on_ime_preedit(text);
        } else if self.in_workbench && self.wb_right_tab == "editor" && self.code_editor.focused {
            self.code_editor.on_ime_preedit(text);
        } else {
            self.ui_runtime.on_ime_preedit(text);
        }
    }

    fn take_app_actions(&mut self) -> Vec<AppAction> {
        std::mem::take(&mut self.app_actions)
    }
}

impl LauncherApp {
    fn blur_viewport(&mut self) {
        if self.viewport_focused {
            self.viewport_focused = false;
            if let Some(g) = self.game.as_mut() {
                g.on_viewport_focus_lost();
            }
        }
    }

    fn clear_viewport_hold_skip(&mut self) {
        if let Some(g) = self.game.as_mut() {
            if g.ctrl_held || g.super_held {
                g.on_viewport_focus_lost();
            }
        }
    }

    fn on_fluent_input_changed(&mut self, model: &str, val: String) {
        if model == "search_query" {
            self.search_query = val;
            self.sync_ui_state();
        } else if model == "wb_search_query" {
            self.wb_search_query = val;
            self.refresh_wb_dialogue_search();
            self.sync_workbench_ui_fields();
        }
    }

    fn stage_config_panel_rect(&self) -> [f32; 4] {
        StageConfigEditor::panel_rect(self.viewport_rect(), VIRTUAL_WIDTH, VIRTUAL_HEIGHT)
    }

    fn preferred_stage_editor_char(&self) -> Option<String> {
        self.stage_editor_preview_tag
            .clone()
            .or_else(|| self.dev_state.pose_preview_char_tag.clone())
            .or_else(|| {
                self.dev_state
                    .anim_preview_target
                    .as_ref()
                    .map(|(t, _)| t.clone())
            })
            .or_else(|| self.dev_state.active_stage_char.clone())
            .or_else(|| self.dev_state.active_character_tag().map(str::to_string))
    }

    fn current_stage_editor_metrics(&self) -> Option<saki_vm::StageCharacterMetrics> {
        let g = self.game.as_ref()?;
        let preferred = self.preferred_stage_editor_char();
        let base_pose_decl = self
            .stage_config_editor
            .active_base_pose_id()
            .and_then(|pid| {
                g.vm.catalog.sks_poses.get(pid).or_else(|| {
                    g.vm.catalog
                        .sks_poses
                        .values()
                        .find(|p| p.id.eq_ignore_ascii_case(pid))
                })
            });
        g.vm.dev_get_character_stage_metrics(preferred.as_deref(), base_pose_decl)
    }

    fn resolve_project_sks_config_path(&self, kind: &str) -> Option<(PathBuf, String)> {
        let proj = self.selected_project()?;
        let file_name = if kind == "poses" {
            "poses.sks"
        } else {
            "animation.sks"
        };

        // 1. 优先复用 VM 已加载的同类配置文件（偏好 GameScript/configs/ 下）
        if let Some(g) = self.game.as_ref() {
            let mut matches: Vec<String> = g
                .vm
                .list_script_files()
                .into_iter()
                .filter(|rel| {
                    let lower = rel.replace('\\', "/").to_ascii_lowercase();
                    let fname = Path::new(&lower)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("");
                    if kind == "poses" {
                        fname == "poses.sks"
                    } else {
                        fname == "animation.sks" || fname == "animations.sks"
                    }
                })
                .collect();
            matches.sort_by_key(|rel| {
                let lower = rel.replace('\\', "/").to_ascii_lowercase();
                if lower.ends_with("gamescript/configs/poses.sks")
                    || lower.ends_with("gamescript/configs/animation.sks")
                {
                    0
                } else if lower.contains("/configs/") || lower.starts_with("configs/") {
                    1
                } else {
                    2
                }
            });
            for rel in matches {
                let in_game_dir = proj.game_dir.join(&rel);
                if in_game_dir.is_file() {
                    return Some((in_game_dir, rel));
                }
                let in_proj = proj.path.join(&rel);
                if in_proj.is_file() {
                    return Some((in_proj, rel));
                }
            }
        }

        // 2. 扫描磁盘常见目录
        let candidates = [
            (
                proj.game_dir.join("GameScript/configs").join(file_name),
                format!("GameScript/configs/{file_name}"),
            ),
            (
                proj.path.join("GameScript/configs").join(file_name),
                format!("GameScript/configs/{file_name}"),
            ),
            (
                proj.game_dir.join("configs").join(file_name),
                format!("configs/{file_name}"),
            ),
            (
                proj.game_dir
                    .join("Assets/GameScript/configs")
                    .join(file_name),
                format!("Assets/GameScript/configs/{file_name}"),
            ),
        ];
        for (disk, rel) in &candidates {
            if disk.is_file() {
                return Some((disk.clone(), rel.clone()));
            }
        }

        // 3. 若均不存在，默认在 <game_dir>/GameScript/configs/<file_name> 新建
        let default_rel = format!("GameScript/configs/{file_name}");
        let default_disk = proj.game_dir.join(&default_rel);
        Some((default_disk, default_rel))
    }

    fn open_stage_pose_editor(&mut self, pose_id: Option<&str>) {
        if self.is_editor_fullscreen() {
            self.set_editor_fullscreen(false);
        }
        // 继承已有的站位临时预览立绘归属，确保取消时可无损清理
        if self.dev_state.pose_preview_active {
            if self.stage_editor_preview_tag.is_none() {
                self.stage_editor_preview_tag = self.dev_state.pose_preview_char_tag.clone();
                self.stage_editor_preview_spawned = self.dev_state.pose_preview_spawned;
            }
        } else if self.dev_state.anim_preview_target.is_some() {
            if let Some(g) = self.game.as_mut() {
                g.anim_preview_active = false;
                let _ = apply_devtools_action(
                    &DevToolsAction::RestoreAnimationPreview,
                    &mut g.vm,
                    &mut self.dev_state,
                );
            }
        }

        let (existing, existing_ids) = if let Some(g) = self.game.as_ref() {
            let ids: Vec<String> = g.vm.catalog.sks_poses.keys().cloned().collect();
            let found = pose_id.and_then(|pid| {
                let t = pid.trim();
                g.vm.catalog.sks_poses.get(t).cloned().or_else(|| {
                    g.vm.catalog
                        .sks_poses
                        .values()
                        .find(|p| p.id.eq_ignore_ascii_case(t))
                        .cloned()
                })
            });
            (found, ids)
        } else {
            (None, Vec::new())
        };

        let evs = self
            .stage_config_editor
            .open_pose_editor(existing.as_ref(), existing_ids);
        self.handle_stage_config_editor_events(evs);
    }

    fn open_stage_animation_editor(&mut self, anim_name: Option<&str>) {
        if self.is_editor_fullscreen() {
            self.set_editor_fullscreen(false);
        }
        if let Some((tag, spawned)) = self.dev_state.anim_preview_target.clone() {
            if self.stage_editor_preview_tag.is_none() {
                self.stage_editor_preview_tag = Some(tag);
                self.stage_editor_preview_spawned = spawned;
            }
        } else if self.dev_state.pose_preview_active {
            if let Some(g) = self.game.as_mut() {
                g.anim_preview_active = false;
                let _ = apply_devtools_action(
                    &DevToolsAction::RestorePosePreview,
                    &mut g.vm,
                    &mut self.dev_state,
                );
            }
        }

        let (existing, existing_names, available_poses) = if let Some(g) = self.game.as_ref() {
            let names: Vec<String> = g.vm.catalog.sks_animations.keys().cloned().collect();
            let poses: Vec<String> = g
                .vm
                .list_catalog_poses()
                .into_iter()
                .map(|p| p.id)
                .collect();
            let found = anim_name.and_then(|name| {
                let t = name.trim();
                g.vm.catalog.sks_animations.get(t).cloned().or_else(|| {
                    g.vm.catalog
                        .sks_animations
                        .values()
                        .find(|a| a.name.eq_ignore_ascii_case(t))
                        .cloned()
                })
            });
            (found, names, poses)
        } else {
            (None, Vec::new(), Vec::new())
        };

        let evs = self.stage_config_editor.open_animation_editor(
            existing.as_ref(),
            existing_names,
            available_poses,
        );
        self.handle_stage_config_editor_events(evs);
    }

    fn record_stage_editor_preview_target(&mut self, actual_tag: String, newly_spawned: bool) {
        let same_tag = self
            .stage_editor_preview_tag
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case(&actual_tag));
        let was_spawned = newly_spawned || (same_tag && self.stage_editor_preview_spawned);
        self.stage_editor_preview_tag = Some(actual_tag);
        self.stage_editor_preview_spawned = was_spawned;
    }

    fn reload_after_stage_config_write(
        &mut self,
        saved_disk: &Path,
        saved_rel: &str,
        select_pose: Option<&str>,
        select_anim: Option<&str>,
    ) -> Result<(), String> {
        let editor_matches = self
            .code_editor
            .current_disk_path()
            .is_some_and(|p| p == saved_disk)
            || self.code_editor.current_rel_path() == Some(saved_rel);
        if editor_matches && !self.code_editor.is_dirty() {
            self.reload_open_script_if_clean();
        }

        if let Some(g) = self.game.as_mut() {
            g.vm.reload_scripts_preserving_position()
                .map_err(|e| e.to_string())?;
            g.pump_vm_events();
            if g.paused {
                g.vm.scene.settle_for_snapshot();
                g.clear_transient_dialogue_transitions();
            }
            g.anim_preview_active = false;
            self.dev_state.sync_from_vm(&g.vm);
            self.asset_browser.sync_from_vm(&g.vm);
        }

        self.stage_editor_preview_tag = None;
        self.stage_editor_preview_spawned = false;
        self.dev_state.pose_preview_active = false;
        self.dev_state.pose_preview_char_tag = None;
        self.dev_state.pose_preview_spawned = false;
        self.dev_state.anim_preview_target = None;

        if let Some(pid) = select_pose {
            self.dev_state.selected_pose = Some(pid.to_string());
            self.dev_state.tab = DevTab::Pose;
            self.dev_state.snippet_kind = SnippetKind::Pose;
        }
        if let Some(an) = select_anim {
            self.dev_state.selected_animation_name = Some(an.to_string());
            self.dev_state.tab = DevTab::Animation;
            self.dev_state.snippet_kind = SnippetKind::Animation;
        }
        self.sync_workbench_ui_fields();
        Ok(())
    }

    fn handle_stage_config_editor_events(&mut self, events: Vec<StageConfigEditorEvent>) {
        for ev in events {
            match ev {
                StageConfigEditorEvent::PreviewPose { decl } => {
                    let preferred = self.preferred_stage_editor_char();
                    let res = self.game.as_mut().map(|g| {
                        let r = g
                            .vm
                            .dev_preview_pose_decl(preferred.as_deref(), &decl, false);
                        g.anim_preview_active = false;
                        r
                    });
                    if let Some(Ok((tag, spawned))) = res {
                        self.record_stage_editor_preview_target(tag, spawned);
                    }
                }
                StageConfigEditorEvent::PreviewAnimationFrame {
                    decl,
                    frame_index,
                    base_pose_id,
                }
                | StageConfigEditorEvent::StopAnimation {
                    decl,
                    frame_index,
                    base_pose_id,
                } => {
                    let preferred = self.preferred_stage_editor_char();
                    let res = self.game.as_mut().map(|g| {
                        let base_decl = base_pose_id.as_deref().and_then(|pid| {
                            g.vm.catalog.sks_poses.get(pid).cloned().or_else(|| {
                                g.vm.catalog
                                    .sks_poses
                                    .values()
                                    .find(|p| p.id.eq_ignore_ascii_case(pid))
                                    .cloned()
                            })
                        });
                        let r = g.vm.dev_preview_animation_frame_decl(
                            preferred.as_deref(),
                            &decl,
                            frame_index,
                            base_decl.as_ref(),
                        );
                        g.anim_preview_active = false;
                        r
                    });
                    if let Some(Ok((tag, spawned))) = res {
                        self.record_stage_editor_preview_target(tag, spawned);
                    }
                }
                StageConfigEditorEvent::PlayAnimation {
                    decl,
                    repeat_count,
                    base_pose_id,
                } => {
                    let preferred = self.preferred_stage_editor_char();
                    let res = self.game.as_mut().map(|g| {
                        let base_decl = base_pose_id.as_deref().and_then(|pid| {
                            g.vm.catalog.sks_poses.get(pid).cloned().or_else(|| {
                                g.vm.catalog
                                    .sks_poses
                                    .values()
                                    .find(|p| p.id.eq_ignore_ascii_case(pid))
                                    .cloned()
                            })
                        });
                        let r = g.vm.dev_preview_animation_decl(
                            preferred.as_deref(),
                            &decl,
                            repeat_count,
                            base_decl.as_ref(),
                        );
                        g.anim_preview_active = g.vm.scene.has_active_atl();
                        r
                    });
                    if let Some(Ok((tag, spawned))) = res {
                        self.record_stage_editor_preview_target(tag, spawned);
                    }
                }
                StageConfigEditorEvent::SavePose {
                    original_id,
                    decl,
                    insert_into_script,
                } => {
                    let Some((disk_path, rel_path)) =
                        self.resolve_project_sks_config_path("poses")
                    else {
                        self.show_toast("未找到当前项目目录，无法保存站位");
                        continue;
                    };
                    let src = fs::read_to_string(&disk_path).unwrap_or_default();
                    let updated = upsert_pose_in_sks_text(&src, original_id.as_deref(), &decl);
                    if let Err(e) = write_text_atomically(&disk_path, &updated) {
                        let msg = format!("写入 {} 失败：{e}", rel_path);
                        self.push_log(&msg);
                        self.show_toast(&msg);
                        continue;
                    }
                    match self.reload_after_stage_config_write(
                        &disk_path,
                        &rel_path,
                        Some(&decl.id),
                        None,
                    ) {
                        Ok(()) => {
                            self.stage_config_editor.dismiss_after_commit();
                            if insert_into_script {
                                let op = self.dev_state.build_pose_edit_op(decl.id.clone());
                                self.pending_dev_actions
                                    .push(DevToolsAction::ApplyStudioEdit(op));
                                let msg = format!("已保存站位 {} 并插入当前剧本", decl.id);
                                self.push_log(&msg);
                                self.show_toast(&msg);
                            } else {
                                let msg = format!("已保存站位 {} 并热重载", decl.id);
                                self.push_log(&msg);
                                self.show_toast(&msg);
                            }
                        }
                        Err(e) => {
                            let msg = format!("已写入 {rel_path}，热重载失败：{e}");
                            self.push_log(&msg);
                            self.show_toast(&msg);
                        }
                    }
                }
                StageConfigEditorEvent::DeletePose { id } => {
                    let Some((disk_path, rel_path)) =
                        self.resolve_project_sks_config_path("poses")
                    else {
                        self.show_toast("未找到当前项目目录，无法删除站位");
                        continue;
                    };
                    let src = fs::read_to_string(&disk_path).unwrap_or_default();
                    let updated = delete_pose_in_sks_text(&src, &id);
                    if let Err(e) = write_text_atomically(&disk_path, &updated) {
                        let msg = format!("写入 {rel_path} 失败：{e}");
                        self.push_log(&msg);
                        self.show_toast(&msg);
                        continue;
                    }
                    if self
                        .dev_state
                        .selected_pose
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case(&id))
                    {
                        self.dev_state.selected_pose = None;
                    }
                    match self.reload_after_stage_config_write(&disk_path, &rel_path, None, None) {
                        Ok(()) => {
                            self.stage_config_editor.dismiss_after_commit();
                            let msg = format!("已删除站位 {id} 并热重载");
                            self.push_log(&msg);
                            self.show_toast(&msg);
                        }
                        Err(e) => {
                            let msg = format!("已删除 {id}，热重载失败：{e}");
                            self.push_log(&msg);
                            self.show_toast(&msg);
                        }
                    }
                }
                StageConfigEditorEvent::SaveAnimation {
                    original_name,
                    decl,
                    insert_into_script,
                } => {
                    let Some((disk_path, rel_path)) =
                        self.resolve_project_sks_config_path("animation")
                    else {
                        self.show_toast("未找到当前项目目录，无法保存动画");
                        continue;
                    };
                    let src = fs::read_to_string(&disk_path).unwrap_or_default();
                    let updated =
                        upsert_animation_in_sks_text(&src, original_name.as_deref(), &decl);
                    if let Err(e) = write_text_atomically(&disk_path, &updated) {
                        let msg = format!("写入 {rel_path} 失败：{e}");
                        self.push_log(&msg);
                        self.show_toast(&msg);
                        continue;
                    }
                    match self.reload_after_stage_config_write(
                        &disk_path,
                        &rel_path,
                        None,
                        Some(&decl.name),
                    ) {
                        Ok(()) => {
                            self.stage_config_editor.dismiss_after_commit();
                            if insert_into_script {
                                let op = self.dev_state.build_animation_edit_op(decl.name.clone());
                                self.pending_dev_actions
                                    .push(DevToolsAction::ApplyStudioEdit(op));
                                let msg = format!("已保存动画 {} 并插入当前剧本", decl.name);
                                self.push_log(&msg);
                                self.show_toast(&msg);
                            } else {
                                let msg = format!("已保存动画 {} 并热重载", decl.name);
                                self.push_log(&msg);
                                self.show_toast(&msg);
                            }
                        }
                        Err(e) => {
                            let msg = format!("已写入 {rel_path}，热重载失败：{e}");
                            self.push_log(&msg);
                            self.show_toast(&msg);
                        }
                    }
                }
                StageConfigEditorEvent::DeleteAnimation { name } => {
                    let Some((disk_path, rel_path)) =
                        self.resolve_project_sks_config_path("animation")
                    else {
                        self.show_toast("未找到当前项目目录，无法删除动画");
                        continue;
                    };
                    let src = fs::read_to_string(&disk_path).unwrap_or_default();
                    let updated = delete_animation_in_sks_text(&src, &name);
                    if let Err(e) = write_text_atomically(&disk_path, &updated) {
                        let msg = format!("写入 {rel_path} 失败：{e}");
                        self.push_log(&msg);
                        self.show_toast(&msg);
                        continue;
                    }
                    if self
                        .dev_state
                        .selected_animation_name
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case(&name))
                    {
                        self.dev_state.selected_animation_name = None;
                    }
                    match self.reload_after_stage_config_write(&disk_path, &rel_path, None, None) {
                        Ok(()) => {
                            self.stage_config_editor.dismiss_after_commit();
                            let msg = format!("已删除动画 {name} 并热重载");
                            self.push_log(&msg);
                            self.show_toast(&msg);
                        }
                        Err(e) => {
                            let msg = format!("已删除 {name}，热重载失败：{e}");
                            self.push_log(&msg);
                            self.show_toast(&msg);
                        }
                    }
                }
                StageConfigEditorEvent::Closed { was_pose } => {
                    let anim_prev = self.dev_state.anim_preview_target.take();
                    let tag = self
                        .stage_editor_preview_tag
                        .take()
                        .or_else(|| self.dev_state.pose_preview_char_tag.take())
                        .or_else(|| anim_prev.as_ref().map(|(t, _)| t.clone()));
                    let spawned = self.stage_editor_preview_spawned
                        || self.dev_state.pose_preview_spawned
                        || anim_prev.as_ref().is_some_and(|(_, s)| *s);
                    self.stage_editor_preview_spawned = false;
                    self.dev_state.pose_preview_active = false;
                    self.dev_state.pose_preview_spawned = false;

                    if let Some(g) = self.game.as_mut() {
                        g.anim_preview_active = false;
                        if let Some(t) = tag.as_deref() {
                            if was_pose {
                                g.vm.dev_restore_pose_preview(t, spawned);
                            } else {
                                g.vm.dev_restore_animation_preview(Some(t), spawned);
                            }
                        }
                        if g.paused {
                            g.vm.scene.settle_for_snapshot();
                        }
                        self.dev_state.sync_stage_from_vm(&g.vm);
                    }
                }
            }
        }
    }
}

fn write_text_atomically(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("sks.saki_tmp");
    fs::write(&tmp, content)?;
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
        fs::write(path, content)?;
    }
    Ok(())
}

fn point_in_rect(x: f32, y: f32, r: [f32; 4]) -> bool {
    x >= r[0] && x <= r[0] + r[2] && y >= r[1] && y <= r[1] + r[3]
}

fn script_display_filename(rel: &str) -> &str {
    Path::new(rel)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(rel)
}

fn script_explorer_rank(rel: &str, fname_lower: &str) -> u8 {
    if matches!(
        fname_lower,
        "start.sks" | "script.rpy" | "main.sks" | "main.rpy"
    ) {
        return 0;
    }
    let norm = format!("/{}", rel.replace('\\', "/").to_ascii_lowercase());
    let is_config_dir = norm.contains("/configs/")
        || norm.contains("/config/")
        || norm.contains("/defs/");
    let is_config_file = matches!(
        fname_lower,
        "configs.sks"
            | "config.sks"
            | "characters.sks"
            | "poses.sks"
            | "animations.sks"
            | "animation.sks"
            | "options.rpy"
            | "gui.rpy"
            | "screens.rpy"
            | "definitions.rpy"
    );
    if is_config_dir || is_config_file {
        return 3;
    }
    let is_story_dir = norm.contains("/labels/")
        || norm.contains("/story/")
        || norm.contains("/scripts/")
        || norm.contains("/chapters/");
    let is_story_name = fname_lower.starts_with("cp")
        || fname_lower.starts_with("ch")
        || fname_lower.starts_with("chapter")
        || fname_lower.starts_with("ep")
        || fname_lower.starts_with("scene")
        || fname_lower
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_digit());
    if is_story_dir || is_story_name {
        1
    } else {
        2
    }
}

fn sort_explorer_script_files(files: &[String]) -> Vec<String> {
    let mut out = files.to_vec();
    out.sort_by(|a, b| {
        let fa = script_display_filename(a).to_ascii_lowercase();
        let fb = script_display_filename(b).to_ascii_lowercase();
        script_explorer_rank(a, &fa)
            .cmp(&script_explorer_rank(b, &fb))
            .then_with(|| fa.cmp(&fb))
            .then_with(|| a.cmp(b))
    });
    out
}

/// 为左侧脚本栏计算显示名称：
/// - 文件名唯一时原样返回纯文件名（如 `start.sks`）；
/// - 多个不同路径拥有相同文件名（不区分大小写）时，计算最短消歧后缀路径（如 `ch1/intro.sks`、`ch2/intro.sks`）。
fn disambiguate_explorer_script_labels(files: &[String]) -> Vec<String> {
    let split_segs: Vec<Vec<&str>> = files
        .iter()
        .map(|p| {
            p.split(['/', '\\'])
                .filter(|s| !s.is_empty() && *s != ".")
                .collect()
        })
        .collect();

    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, p) in files.iter().enumerate() {
        let key = script_display_filename(p).to_ascii_lowercase();
        groups.entry(key).or_default().push(idx);
    }

    let mut labels = vec![String::new(); files.len()];
    for indices in groups.into_values() {
        // 检查组内是否存在至少两个不同规范路径
        let distinct_paths: BTreeSet<String> = indices
            .iter()
            .map(|&i| split_segs[i].join("/").to_ascii_lowercase())
            .collect();
        if distinct_paths.len() <= 1 {
            for idx in indices {
                labels[idx] = script_display_filename(&files[idx]).to_string();
            }
            continue;
        }

        for &idx in &indices {
            let segs = &split_segs[idx];
            if segs.len() <= 1 {
                labels[idx] = script_display_filename(&files[idx]).to_string();
                continue;
            }
            let my_full_lower = segs.join("/").to_ascii_lowercase();
            let mut chosen = segs.join("/");
            for k in 2..=segs.len() {
                let cand = segs[segs.len() - k..].join("/");
                let cand_lower = cand.to_ascii_lowercase();
                let collides = indices.iter().any(|&other| {
                    if other == idx {
                        return false;
                    }
                    let other_segs = &split_segs[other];
                    if other_segs.join("/").to_ascii_lowercase() == my_full_lower {
                        return false;
                    }
                    let take = k.min(other_segs.len());
                    other_segs[other_segs.len() - take..]
                        .join("/")
                        .to_ascii_lowercase()
                        == cand_lower
                });
                if !collides {
                    chosen = cand;
                    break;
                }
            }
            labels[idx] = chosen;
        }
    }
    labels
}

/// 左侧脚本栏显示名截断：
/// - 纯文件名沿用尾部截断；
/// - 消歧路径优先保留完整尾部文件名，对目录前缀做头尾保留式中间省略，确保长路径下既可读又能区分目录。
fn truncate_script_explorer_label(label: &str, max_chars: usize) -> String {
    if label.chars().count() <= max_chars {
        return label.to_string();
    }
    let Some((dir_part, file_name)) = label.rsplit_once('/') else {
        return truncate_chars(label, max_chars);
    };
    let file_chars = file_name.chars().count();
    if file_chars + 2 <= max_chars {
        let dir_budget = max_chars - file_chars - 2;
        if dir_budget == 0 {
            return format!("…/{file_name}");
        }
        let dir_vec: Vec<char> = dir_part.chars().collect();
        if dir_vec.len() <= dir_budget {
            return format!("{dir_part}/{file_name}");
        }
        if dir_budget == 1 {
            return format!("{}…/{file_name}", dir_vec[0]);
        }
        let head_len = (dir_budget + 1) / 2;
        let tail_len = dir_budget - head_len;
        let head: String = dir_vec[..head_len].iter().collect();
        let tail: String = dir_vec[dir_vec.len() - tail_len..].iter().collect();
        return format!("{head}…{tail}/{file_name}");
    }
    truncate_chars(label, max_chars)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

fn default_export_target() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-arm64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x64"
    }
    #[cfg(target_os = "windows")]
    {
        "windows-x64"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "linux-x64"
    }
}

#[allow(dead_code)]
fn discover_projects(workspace_root: &Path) -> Vec<ProjectMeta> {
    let ctx = LauncherDiscoveryContext::for_launcher_root(workspace_root.to_path_buf());
    discover_projects_with_context(&ctx).projects
}

fn project_uses_sks(project: &ProjectMeta) -> bool {
    if project.path.join("GameScript").is_dir() {
        return true;
    }
    let (rpy_count, sks_count) = count_script_files(&project.game_dir);
    sks_count > rpy_count
}

fn safe_converted_script_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let base = dir.join(format!("{stem}.{ext}"));
    if !base.exists() {
        return base;
    }
    let cand = dir.join(format!("{stem}_converted.{ext}"));
    if !cand.exists() {
        return cand;
    }
    let mut n = 2usize;
    loop {
        let next = dir.join(format!("{stem}_converted_{n}.{ext}"));
        if !next.exists() {
            return next;
        }
        n += 1;
    }
}

fn count_script_files(dir: &Path) -> (usize, usize) {
    let mut rpy = 0;
    let mut sks = 0;
    for p in saki_script::discover_script_files(dir, saki_script::ScriptFormatFilter::All) {
        if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
            if ext.eq_ignore_ascii_case("rpy") {
                rpy += 1;
            } else if ext.eq_ignore_ascii_case("sks") {
                sks += 1;
            }
        }
    }
    (rpy, sks)
}

fn find_sibling_binary(name: &str, workspace_root: &Path) -> Option<PathBuf> {
    let suffix = env::consts::EXE_SUFFIX;
    let bin_name = if !suffix.is_empty() && !name.ends_with(suffix) {
        format!("{name}{suffix}")
    } else {
        name.to_string()
    };
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sib = dir.join(&bin_name);
            if sib.is_file() {
                return Some(sib);
            }
        }
    }
    for cand in [
        workspace_root.join("target/release").join(&bin_name),
        workspace_root.join("target/debug").join(&bin_name),
    ] {
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn locate_workspace_and_resources() -> (PathBuf, PathBuf, Vec<PathBuf>) {
    let exe = env::current_exe().unwrap_or_default();
    let exe_dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();

    let bundle_res = exe_dir.join("../Resources");
    if find_manifest_path_in_dir(&bundle_res.join("launcher_ui_baked")).is_some() {
        let app_parent = exe_dir
            .join("../../..")
            .canonicalize()
            .unwrap_or_else(|_| env::current_dir().unwrap_or_default());
        let assets = vec![
            bundle_res.canonicalize().unwrap_or(bundle_res.clone()),
            app_parent.clone(),
        ];
        return (app_parent, bundle_res.join("launcher_ui_baked"), assets);
    }

    // Windows / Linux 便携独立发布包：exe 同级存在 launcher_ui_baked/ 且无 launcher_ui_src/
    let portable_baked = exe_dir.join("launcher_ui_baked");
    if find_manifest_path_in_dir(&portable_baked).is_some()
        && !exe_dir.join("launcher_ui_src").is_dir()
    {
        let ws = exe_dir.canonicalize().unwrap_or_else(|_| exe_dir.clone());
        let assets = vec![
            portable_baked
                .canonicalize()
                .unwrap_or(portable_baked.clone()),
            ws.clone(),
        ];
        return (ws, portable_baked, assets);
    }

    let mut ws = env::current_dir().unwrap_or_default();
    let manifest_ws = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    for cand in [ws.clone(), exe_dir.join("../.."), manifest_ws] {
        if cand.join("launcher_ui_src").is_dir() {
            ws = cand.canonicalize().unwrap_or(cand);
            break;
        }
    }

    let baked = ws.join("launcher_ui_baked");
    let src = ws.join("launcher_ui_src");
    if src.is_dir() {
        let chrome_available = saki_ui_compiler::find_chrome_binary().is_some();
        let need_bake = match (
            ui_check(&src).ok(),
            load_manifest_from_dir(&baked).ok().map(|(m, _)| m),
        ) {
            (Some(rep), Some(m)) => m.needs_rebake(&rep.source_hash, chrome_available),
            _ => true,
        };
        if need_bake {
            let extra = vec![ws.clone()];
            if let Err(e) = bake_ui(&BakeOptions {
                ui_src_dir: src.clone(),
                out_baked_dir: baked.clone(),
                out_rs_path: Some(ws.join("bins/saki_launcher/src/generated_ui.rs")),
                extra_asset_roots: extra,
                use_chrome: true,
            }) {
                eprintln!("[saki_launcher] 烘焙启动器 UI 失败: {e:#}");
            }
        }
    }

    let asset_roots = vec![src, baked.clone(), ws.clone()];
    (ws, baked, asset_roots)
}

fn load_launcher_window_icon() -> Option<(u32, u32, Vec<u8>)> {
    let (mut w, mut h, mut rgba) = saki_assets::decode_rgba8(brand::LAUNCHER_ICON_PNG).ok()?;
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

#[cfg(target_os = "macos")]
fn xml_escape_plist(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(target_os = "macos")]
fn running_inside_adaptive_macos_bundle() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(contents_dir) = exe.parent().and_then(|p| p.parent()) else {
        return false;
    };
    contents_dir.join("Resources").join("Assets.car").is_file()
}

#[cfg(unix)]
fn prepare_studio_executable(src_exe: &Path, run_root: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let studio_app_name = brand::STUDIO_NAME;

    #[cfg(target_os = "macos")]
    let dst_bin = {
        let app_dir = run_root.join(format!("{studio_app_name}.app"));
        let contents_dir = app_dir.join("Contents");
        let macos_dir = contents_dir.join("MacOS");
        let resources_dir = contents_dir.join("Resources");
        fs::create_dir_all(&macos_dir)?;
        fs::create_dir_all(&resources_dir)?;

        // 从宿主 SakiEngine2.app/Contents/Resources 复制原生图标资源（Assets.car + AppIcon.icns / icon.icns），
        // 让独立拉起的 Studio 进程同样原生适配 macOS 深浅色与 Liquid Glass 图标。
        let mut has_assets_car = false;
        let mut icon_file_entry = "";
        if let Some(src_resources) = src_exe
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("Resources"))
        {
            for fname in ["Assets.car", "AppIcon.icns", "icon.icns"] {
                let src = src_resources.join(fname);
                if src.is_file() {
                    let dst = resources_dir.join(fname);
                    let need_copy = match (fs::metadata(&src), fs::metadata(&dst)) {
                        (Ok(sm), Ok(dm)) => {
                            sm.len() != dm.len()
                                || sm.modified().ok() != dm.modified().ok()
                        }
                        _ => true,
                    };
                    if need_copy {
                        let _ = fs::copy(&src, &dst);
                    }
                    if fname == "Assets.car" {
                        has_assets_car = true;
                    } else if fname == "AppIcon.icns" {
                        icon_file_entry = "AppIcon.icns";
                    } else if icon_file_entry.is_empty() {
                        icon_file_entry = "icon.icns";
                    }
                }
            }
        }

        let mut icon_plist_block = String::new();
        if !icon_file_entry.is_empty() {
            icon_plist_block.push_str(&format!(
                "  <key>CFBundleIconFile</key>\n  <string>{}</string>\n",
                xml_escape_plist(icon_file_entry)
            ));
        }
        if has_assets_car {
            icon_plist_block.push_str("  <key>CFBundleIconName</key>\n  <string>AppIcon</string>\n");
        }

        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>zh_CN</string>
  <key>CFBundleDisplayName</key>
  <string>{name}</string>
  <key>CFBundleExecutable</key>
  <string>{name}</string>
{icon_block}  <key>CFBundleIdentifier</key>
  <string>{bundle_id}</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>{name}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>{version}</string>
  <key>CFBundleVersion</key>
  <string>1</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSDocumentsFolderUsageDescription</key>
  <string>SakiEngine2 需要访问您打开的游戏工程目录及其中的剧本与资源文件。</string>
  <key>NSDesktopFolderUsageDescription</key>
  <string>SakiEngine2 需要访问您位于桌面的游戏工程目录及其中的剧本与资源文件。</string>
  <key>NSDownloadsFolderUsageDescription</key>
  <string>SakiEngine2 需要访问您位于下载目录的游戏工程与资源文件。</string>
</dict>
</plist>
"#,
            name = xml_escape_plist(studio_app_name),
            icon_block = icon_plist_block,
            bundle_id = xml_escape_plist(brand::BUNDLE_ID),
            version = xml_escape_plist(brand::BRAND_VERSION),
        );
        let plist_path = contents_dir.join("Info.plist");
        if fs::read_to_string(&plist_path).ok().as_deref() != Some(plist.as_str()) {
            fs::write(&plist_path, plist)?;
        }
        macos_dir.join(studio_app_name)
    };

    #[cfg(not(target_os = "macos"))]
    let dst_bin = {
        fs::create_dir_all(run_root)?;
        run_root.join(studio_app_name)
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
fn maybe_reexec_as_studio_app(args: &[String]) {
    use std::os::unix::process::CommandExt;

    if env::var_os("SAKI_LAUNCHER_RENAMED").is_some() {
        return;
    }
    let Ok(src_exe) = env::current_exe() else {
        return;
    };
    let src_exe = src_exe.canonicalize().unwrap_or(src_exe);
    let already_named =
        src_exe.file_name().and_then(|s| s.to_str()) == Some(brand::STUDIO_NAME);
    let portable_dir = src_exe
        .parent()
        .is_some_and(|d| d.join("launcher_ui_baked").is_dir());
    #[cfg(target_os = "macos")]
    let already_in_bundle = src_exe
        .parent()
        .and_then(|p| p.parent())
        .is_some_and(|c| c.join("Info.plist").is_file());
    #[cfg(not(target_os = "macos"))]
    let already_in_bundle = false;

    if already_in_bundle || already_named || portable_dir {
        return;
    }

    let primary_root = src_exe
        .parent()
        .map(|d| d.join(".saki_run"))
        .unwrap_or_else(|| std::env::temp_dir().join("saki_run"));
    let dst_bin = match prepare_studio_executable(&src_exe, &primary_root) {
        Ok(p) => p,
        Err(_) => {
            let fallback_root = std::env::temp_dir().join("saki_run");
            match prepare_studio_executable(&src_exe, &fallback_root) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("[saki_launcher] 准备 Studio 进程名入口失败，回退默认进程名: {e}");
                    return;
                }
            }
        }
    };

    let err = Command::new(&dst_bin)
        .args(args)
        .env("SAKI_LAUNCHER_RENAMED", "1")
        .exec();
    eprintln!(
        "[saki_launcher] exec Studio 进程名入口失败 ({}): {err}",
        dst_bin.display()
    );
}

static PROCESS_START_INSTANT: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn startup_timing_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        env::var("SAKI_STARTUP_TIMING")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
    })
}

fn log_startup_timing(label: &str, start: Instant) {
    if startup_timing_enabled() {
        eprintln!(
            "[saki_timing] {label}: {:.1} ms",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }
}

fn main() -> Result<()> {
    let t_main = Instant::now();
    let _ = PROCESS_START_INSTANT.set(t_main);
    let args: Vec<String> = env::args().skip(1).collect();
    #[cfg(unix)]
    maybe_reexec_as_studio_app(&args);
    let initial_tab = args.iter().enumerate().find_map(|(i, a)| {
        if a == "--tab" {
            args.get(i + 1).cloned()
        } else {
            a.strip_prefix("--tab=").map(str::to_string)
        }
    });
    let initial_project = args.iter().enumerate().find_map(|(i, a)| {
        if a == "--project" {
            args.get(i + 1).cloned()
        } else {
            a.strip_prefix("--project=").map(str::to_string)
        }
    });
    let open_workbench_mode = args.iter().any(|a| a == "--workbench");
    let auto_start_preview = args.iter().any(|a| a == "--auto-preview");
    let (cli_config, cli_scan_roots) = parse_discovery_cli_args(&args);

    let t_loc_res = Instant::now();
    let (launcher_root, baked_dir, asset_roots) = locate_workspace_and_resources();
    log_startup_timing("main.locate_resources", t_loc_res);
    let discovery_ctx = LauncherDiscoveryContext::from_runtime(
        launcher_root,
        cli_config,
        cli_scan_roots,
        current_exe_bundle_resources_dir(),
    );
    let t_launcher_ui = Instant::now();
    let ui_runtime = NativeUiRuntime::load(baked_dir, asset_roots)?;
    log_startup_timing("main.launcher_ui_load", t_launcher_ui);
    let t_app_new = Instant::now();
    let app = LauncherApp::new_with_discovery(
        discovery_ctx,
        ui_runtime,
        initial_tab,
        open_workbench_mode,
        initial_project,
        auto_start_preview,
        None,
    );
    log_startup_timing("main.app_new_total", t_app_new);
    log_startup_timing("main.before_run_app", t_main);
    let run_res = run_app(app);
    saki_ui_compiler::terminate_active_bake_children();
    run_res
}

fn find_project_icon_path(p: &ProjectMeta) -> Option<PathBuf> {
    // 优先满幅方形 `icon.png`（在暗黑扁平列表卡片里最饱满），其次 `.webp`/`.jpg`，最后兜底 `icon-macos.png`
    const NAMES: &[&str] = &["icon.png", "icon.webp", "icon.jpg", "icon-macos.png"];
    let mut dirs: Vec<PathBuf> = vec![p.path.clone(), p.game_dir.clone()];
    for extra in &p.extra_asset_roots {
        dirs.push(extra.clone());
        if let Some(parent) = extra.parent() {
            dirs.push(parent.to_path_buf());
        }
    }
    for name in NAMES {
        for dir in &dirs {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::probe_environment_sync;

    fn load_test_fluent_ui(ws: &Path) -> NativeUiRuntime {
        let baked = ws.join("launcher_ui_baked");
        let asset_roots = vec![ws.join("launcher_ui_src"), baked.clone(), ws.to_path_buf()];
        NativeUiRuntime::load(baked, asset_roots).expect("load launcher ui")
    }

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
    fn fluent_launcher_and_workbench_gpu_shots() {
        let ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let Some(rpy_proj) = test_rpy_project_root() else {
            return;
        };
        if find_manifest_path_in_dir(&ws.join("launcher_ui_baked")).is_none() {
            return;
        }
        let tmp_saves = std::env::temp_dir().join("saki_hub_v4_test_saves");
        let _ = fs::remove_dir_all(&tmp_saves);

        let ui_runtime = load_test_fluent_ui(&ws);
        let mut app = LauncherApp::new(
            ws.clone(),
            ui_runtime,
            None,
            false,
            Some(rpy_proj.to_string_lossy().into_owned()),
            false,
            Some(tmp_saves.clone()),
        );
        assert!(!app.in_workbench);
        assert_eq!(app.active_tab, "projects");
        app.env_status = probe_environment_sync(&ws);
        app.sync_ui_state();

        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init renderer");

        // 截图 1：全新 Unity Hub / Blockbench 风格启动器项目中心
        renderer.set_active_glyph_atlas(0);
        app.ui_runtime.warmup_all_sync((1280, 720), &mut renderer);
        let hub_proj_cmds = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let hub_proj_png = renderer
            .render_offscreen_png(1280, 720, None, None, &hub_proj_cmds)
            .expect("render hub projects");
        assert!(hub_proj_png.len() > 20_000);

        // 截图 2：启动器构建与发布页（多选三平台全部开启）
        app.active_tab = "build".into();
        app.handle_custom_action("toggle_export_all", None);
        let hub_build_cmds = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let hub_build_png = renderer
            .render_offscreen_png(1280, 720, None, None, &hub_build_cmds)
            .expect("render hub build");
        assert!(hub_build_png.len() > 18_000);

        // 截图 2.5：模拟 Windows 无边框窗口右上角紧贴三大键（鼠标悬停在关闭键 × 触发经典红 #E81123）
        app.active_tab = "projects".into();
        app.force_custom_menu_bar = true;
        app.window_scale_factor = 2.0;
        app.custom_menu_ui.on_pointer_move(1258.0, -18.0, true);
        app.sync_ui_state();
        let hub_win_cmds = app.build_full_frame_commands(0.016, (2560, 1504), &mut renderer);
        let hub_win_png = renderer
            .render_offscreen_png(2560, 1504, None, None, &hub_win_cmds)
            .expect("render hub win borderless");
        assert!(hub_win_png.len() > 20_000);
        app.force_custom_menu_bar = false;
        app.window_scale_factor = 1.0;
        app.custom_menu_ui.on_pointer_move(640.0, 360.0, false);

        // 截图 2.8：Steam 成就管理页（使用本地模拟成就列表做视觉验证，不修改真实 Steam 数据）
        app.active_tab = "achievements".into();
        app.ach_status_msg = "已连接 Steam（测试账号 · App 480）：已解锁 2/4 项".into();
        app.ach_rows = vec![
            SteamAchievementInfo {
                id: "ACH_PROLOGUE".into(),
                name: "初入序章".into(),
                description: "完成序章开场剧情。".into(),
                unlocked: true,
            },
            SteamAchievementInfo {
                id: "ACH_CHAPTER_01".into(),
                name: "第一章·启程".into(),
                description: "完成第一章全部主线剧情。".into(),
                unlocked: true,
            },
            SteamAchievementInfo {
                id: "ACH_TRUE_END".into(),
                name: "黎明破晓".into(),
                description: "抵达真结局并解锁终章曲目。".into(),
                unlocked: false,
            },
            SteamAchievementInfo {
                id: "ACH_ALL_CG".into(),
                name: "全 CG 收集".into(),
                description: "收集全部章节事件 CG。".into(),
                unlocked: false,
            },
        ];
        app.ach_selected.insert("ACH_PROLOGUE".into());
        app.sync_ui_state();
        let hub_ach_cmds = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let hub_ach_png = renderer
            .render_offscreen_png(1280, 720, None, None, &hub_ach_cmds)
            .expect("render hub achievements");
        assert!(hub_ach_png.len() > 18_000);
        app.ach_rows.clear();
        app.ach_selected.clear();

        // 进入独立工作台模式：验证对调布局（右侧全高竖向 .rpy 编辑器 + 中下 CG/背景/立绘缩略图 + 双列舞台调试器）
        app.enter_workbench();
        assert!(app.menu_bar().is_some());
        if let Some(g) = app.game.as_mut() {
            let bgs = g.vm.list_catalog_backgrounds();
            if let Some(bg) = bgs.first() {
                g.vm.dev_set_background(bg, Some("night"), Some("none"));
            }
            let chars = g.vm.list_catalog_layered_images();
            if let Some(ch) = chars.first() {
                g.vm.dev_set_character(
                    &ch.name,
                    &["base".into(), "smile".into()],
                    Some("default"),
                    Some("none"),
                );
            }
            g.vm.ui.dialogue.visible = true;
            g.vm.ui.dialogue.speaker = "主角".into();
            g.vm.ui.dialogue.full_text = "夜半十一点，书馆的灯还亮着。".into();
            g.vm.ui.dialogue.text = g.vm.ui.dialogue.full_text.clone();
            g.vm.ui.dialogue.visible_chars = g.vm.ui.dialogue.full_text.chars().count();
            g.vm.ui.dialogue.typewriter_done = true;

            renderer.set_active_glyph_atlas(1);
            if let Some(native_ui) = g.native_ui_mut() {
                native_ui.warmup_all_sync((1280, 720), &mut renderer);
            }
            for _ in 0..16 {
                g.tick_and_render_into_viewport(0.05, &mut renderer);
            }
            app.dev_state.sync_from_vm(&g.vm);
            if !app.dev_state.characters.is_empty() {
                app.dev_state.char_idx = 0;
                app.dev_state.normalize_char_group_selections();
            }
        }
        app.sync_editor_with_vm_location();

        // 截图 3：右侧「美术素材库 · CG（2 列完整合成零拉伸大图）」+ 中下常驻「全高双列舞台调试器」
        app.wb_right_tab = "assets".into();
        app.asset_browser.kind = asset_browser::AssetKind::Cg;
        app.sync_ui_state();
        for _ in 0..45 {
            let _ = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
            std::thread::sleep(std::time::Duration::from_millis(35));
        }
        let wb_cg_cmds = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let wb_cg_png = renderer
            .render_offscreen_png(1280, 720, None, None, &wb_cg_cmds)
            .expect("render workbench right cg thumbs");
        assert!(wb_cg_png.len() > 25_000);

        // 截图 4：右侧「美术素材库 · 背景（双行紧凑筛选条无重叠）」+ 中下「全高双列舞台调试器」
        app.asset_browser.kind = asset_browser::AssetKind::Background;
        for _ in 0..30 {
            let _ = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        let wb_bg_cmds = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let wb_bg_png = renderer
            .render_offscreen_png(1280, 720, None, None, &wb_bg_cmds)
            .expect("render workbench right bg thumbs");
        assert!(wb_bg_png.len() > 25_000);

        // 截图 5：右侧「全高竖向 .rpy 剧本编辑器」+ 中下「全高双列舞台调试器」+ 性能批绘制校验
        app.wb_right_tab = "editor".into();
        app.sync_ui_state();
        let _ = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let t0 = std::time::Instant::now();
        let wb_dev_cmds = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let build_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let wb_dev_png = renderer
            .render_offscreen_png(1280, 720, None, None, &wb_dev_cmds)
            .expect("render workbench right editor + bottom devtools");
        assert!(wb_dev_png.len() > 25_000);
        let wb_draw_calls = renderer.last_ui_draw_calls();
        let wb_instances = renderer.last_ui_instances();
        eprintln!(
            "[perf] Workbench frame: build={build_ms:.2}ms, draw_calls={wb_draw_calls}, instances={wb_instances}"
        );
        assert!(
            wb_draw_calls < 60,
            "GPU 实例化批绘制应把工作台整帧 DrawCall 压到 60 以内，实际 {wb_draw_calls} (实例数 {wb_instances})"
        );

        // 截图 6：模拟非 macOS（Windows/Linux）无边框窗口内嵌菜单栏 + 右上角三大键 + 下拉展开效果
        app.force_custom_menu_bar = true;
        app.window_scale_factor = 1.0;
        app.custom_menu_ui.open_menu_idx = Some(0);
        app.custom_menu_ui.on_pointer_move(1258.0, -18.0, true);
        let wb_menu_cmds = app.build_full_frame_commands(0.016, (1280, 752), &mut renderer);
        let wb_menu_png = renderer
            .render_offscreen_png(1280, 752, None, None, &wb_menu_cmds)
            .expect("render workbench custom menu bar");
        assert!(wb_menu_png.len() > 25_000);
        app.force_custom_menu_bar = false;
        app.window_scale_factor = 1.0;
        app.custom_menu_ui.close();
        app.custom_menu_ui.on_pointer_move(640.0, 360.0, false);

        app.exit_workbench(None);
        assert!(!app.in_workbench);

        if let Ok(dump_dir) = env::var("SAKI_DUMP_SHOTS_DIR") {
            let dir = PathBuf::from(dump_dir);
            let _ = fs::create_dir_all(&dir);
            fs::write(dir.join("v6_hub_projects.png"), &hub_proj_png).unwrap();
            fs::write(dir.join("v6_hub_win_borderless.png"), &hub_win_png).unwrap();
            fs::write(dir.join("v6_hub_build_3targets.png"), &hub_build_png).unwrap();
            fs::write(dir.join("v6_hub_achievements.png"), &hub_ach_png).unwrap();
            fs::write(dir.join("v6_wb_right_assets_cg.png"), &wb_cg_png).unwrap();
            fs::write(dir.join("v6_wb_right_assets_bg.png"), &wb_bg_png).unwrap();
            fs::write(dir.join("v6_wb_right_editor.png"), &wb_dev_png).unwrap();
            fs::write(dir.join("v6_wb_nonmac_menu.png"), &wb_menu_png).unwrap();
        }
        let _ = fs::remove_dir_all(&tmp_saves);
    }

    #[test]
    fn multi_platform_export_achievements_and_borderless_chrome_logic() {
        let ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let ui_runtime = load_test_fluent_ui(&ws);
        let mut app = LauncherApp::new(ws, ui_runtime, None, false, None, false, None);

        // 1. 导出平台多选 + 全选四平台（含 Web WASM）+ 至少保留 1 个平台兜底
        assert!(app.borderless_chrome());
        assert_eq!(app.ordered_export_targets().len(), 1);
        app.handle_custom_action("toggle_export_target", Some("windows-x64"));
        app.handle_custom_action("toggle_export_target", Some("linux-x64"));
        app.handle_custom_action("toggle_export_target", Some("web"));
        app.handle_custom_action("toggle_export_target", Some("macos-arm64"));
        // 全选四平台可一键全部勾选
        app.handle_custom_action("toggle_export_all", None);
        assert_eq!(
            app.ordered_export_targets(),
            vec!["macos-arm64", "windows-x64", "linux-x64", "web"]
        );
        assert_eq!(
            app.ui_state.custom.get("export_web").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            app.ui_state.custom.get("export_all_targets").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            app.ui_state.custom.get("export_btn_label").map(String::as_str),
            Some("一键导出 (4 平台)")
        );
        // 再次点击全选，恢复默认单平台，再尝试取消最后一个平台不得清空
        app.handle_custom_action("toggle_export_all", None);
        assert_eq!(app.ordered_export_targets().len(), 1);
        let only = app.ordered_export_targets()[0].clone();
        app.handle_custom_action("toggle_export_target", Some(&only));
        assert_eq!(app.ordered_export_targets(), vec![only]);

        // 2. Steam 成就勾选逻辑（仅已解锁可勾选，未解锁忽略，全选/取消全选联动）
        app.ach_rows = vec![
            SteamAchievementInfo {
                id: "A1".into(),
                name: "成就1".into(),
                description: "已解锁".into(),
                unlocked: true,
            },
            SteamAchievementInfo {
                id: "A2".into(),
                name: "成就2".into(),
                description: "未解锁".into(),
                unlocked: false,
            },
        ];
        app.handle_custom_action("ach_toggle", Some("A2"));
        assert!(app.ach_selected.is_empty());
        app.handle_custom_action("ach_toggle", Some("A1"));
        assert!(app.ach_selected.contains("A1"));
        assert_eq!(
            app.ui_state.custom.get("ach_clear_btn").map(String::as_str),
            Some("清除选中 (1)")
        );
        app.handle_custom_action("ach_toggle_all", None);
        assert!(app.ach_selected.is_empty());
        app.handle_custom_action("ach_toggle_all", None);
        assert!(app.ach_selected.contains("A1"));
        assert!(!app.ach_selected.contains("A2"));

        // 3. Windows 独立物理顶栏命中、DPI 预留高度、下拉弹窗与瘦高窗口负虚拟坐标隔离测试
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .unwrap();
        #[cfg(target_os = "macos")]
        {
            assert_eq!(app.initial_size(), (1280, 720));
            let _ = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
            assert_eq!(renderer.content_top_inset_px(), 0.0);
        }

        app.force_custom_menu_bar = true;
        assert_eq!(app.initial_size(), (1280, 752));

        // 1x DPI 下 top_inset_px == 32.0
        app.window_scale_factor = 1.0;
        let _ = app.build_full_frame_commands(0.016, (1280, 752), &mut renderer);
        assert!((renderer.content_top_inset_px() - 32.0).abs() < 1e-4);

        // 2x DPI 下 top_inset_px == 64.0
        app.window_scale_factor = 2.0;
        let _ = app.build_full_frame_commands(0.016, (2560, 1504), &mut renderer);
        assert!((renderer.content_top_inset_px() - 64.0).abs() < 1e-4);
        app.window_scale_factor = 1.0;
        let _ = app.build_full_frame_commands(0.016, (1280, 752), &mut renderer);

        // 顶栏物理坐标判定与右上角三大键边缘缩放排除矩形
        app.on_pointer_physical(1258.0, 16.0, (1280, 752));
        assert!(app.pointer_in_top_bar);
        assert_eq!(
            app.borderless_resize_exclusion_rect(),
            Some([1142.0, -32.0, 138.0, 32.0])
        );
        app.on_pointer_physical(1258.0, 40.0, (1280, 752));
        assert!(!app.pointer_in_top_bar);
        assert_eq!(app.borderless_resize_exclusion_rect(), None);

        // 独立顶栏坐标系 y ∈ [-32, 0) 内三大键与拖拽区命中
        assert_eq!(
            app.custom_menu_ui.on_pointer_down(1160.0, -16.0),
            TitleBarEvent::Minimize
        );
        assert_eq!(
            app.custom_menu_ui.on_pointer_down(1210.0, -16.0),
            TitleBarEvent::ToggleMaximize
        );
        assert_eq!(
            app.custom_menu_ui.on_pointer_down(1279.0, -32.0),
            TitleBarEvent::Close
        );
        assert_eq!(
            app.custom_menu_ui.on_pointer_down(600.0, -18.0),
            TitleBarEvent::DragWindow
        );
        // 内容区顶部工具栏坐标（y = 19.0, in_top_bar = false）绝不被标题栏截获
        assert_eq!(
            app.custom_menu_ui
                .on_pointer_down_with_region(600.0, 19.0, false),
            TitleBarEvent::None
        );

        // 菜单栏下拉弹窗：点击「文件」展开并写入内容层 commands，且瘦高窗口负 vy（in_top_bar = false）不误触发顶栏拖拽
        let mut wb_cmds_before = app.build_full_frame_commands(0.016, (1280, 900), &mut renderer);
        let len_before = wb_cmds_before.len();
        let _ = &mut wb_cmds_before;
        assert_eq!(
            app.custom_menu_ui
                .on_pointer_down_with_region(28.0, -16.0, true),
            TitleBarEvent::Consumed
        );
        assert_eq!(app.custom_menu_ui.open_menu_idx, Some(0));
        let wb_cmds_open = app.build_full_frame_commands(0.016, (1280, 900), &mut renderer);
        assert!(wb_cmds_open.len() > len_before);

        // 瘦高窗口 1280×900 下，物理 y=40.0 位于顶栏下方（py >= 32.0），映射为负虚拟坐标 vy < 0.0
        app.on_pointer_physical(600.0, 40.0, (1280, 900));
        assert!(!app.pointer_in_top_bar);
        let (_, tall_vy) = renderer.physical_to_ui_virtual(1280, 900, 600.0, 40.0);
        assert!(tall_vy < 0.0);
        assert_eq!(
            app.custom_menu_ui
                .on_pointer_down_with_region(600.0, tall_vy, false),
            TitleBarEvent::None
        );
        assert_eq!(app.custom_menu_ui.open_menu_idx, None);

        // 重新打开「文件」菜单并点击第一项，确认在瘦高窗口负 top_vy 锚点下仍能命中 MenuAction
        assert_eq!(
            app.custom_menu_ui
                .on_pointer_down_with_region(28.0, -16.0, true),
            TitleBarEvent::Consumed
        );
        let _ = app.build_full_frame_commands(0.016, (1280, 900), &mut renderer);
        let ui_vt_tall = renderer.ui_viewport_transform(1280, 900);
        let (pop_x, pop_top_y) = ui_vt_tall.physical_to_virtual(28.0, 32.0);
        assert!(matches!(
            app.custom_menu_ui
                .on_pointer_down_with_region(pop_x + 20.0, pop_top_y + 12.0, false),
            TitleBarEvent::MenuAction(_)
        ));
        app.force_custom_menu_bar = false;

        // 4. macOS 沉浸式无边框模式（无独立顶栏绘制 + 左上角红黄绿区域不触发拖拽 + 顶部空白可拖拽）
        app.custom_menu_ui = CustomMenuBarUi::new();
        let hub_title = format!("{} — 项目中心", brand::BRAND_NAME);
        let mac_out = app.custom_menu_ui.render(
            &hub_title,
            None,
            false,
            1280.0,
            [1.0, 1.0],
            |x| [x, 0.0],
            [0.0, 1280.0],
            [1.0, 1.0],
            &mut app.ui_runtime.text,
        );
        assert!(mac_out.bar_commands.is_empty());
        assert!(mac_out.popup_commands.is_empty());
        assert_eq!(
            app.custom_menu_ui.on_drag_area_pointer_down(20.0, 14.0, 56.0),
            TitleBarEvent::None
        );
        assert_eq!(
            app.custom_menu_ui.on_drag_area_pointer_down(300.0, 20.0, 56.0),
            TitleBarEvent::DragWindow
        );
    }

    #[test]
    fn rpy_history_screen_500_entries_culling_and_gpu_batching_perf() {
        let Some(proj) = test_rpy_project_root() else {
            return;
        };
        let baked_dir = proj.join("game/ui_baked");
        if find_manifest_path_in_dir(&baked_dir).is_none() {
            return;
        }
        let asset_roots = vec![baked_dir.clone(), proj.join("game"), proj.clone()];
        let mut ui = NativeUiRuntime::load(baked_dir, asset_roots)
            .expect("load project ui_baked");
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init renderer");
        renderer.set_active_glyph_atlas(0);
        ui.warmup_all_sync((1280, 720), &mut renderer);

        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::History;
        for i in 0..500 {
            state.history.push(saki_vm::HistoryEntry {
                index: i,
                speaker: if i % 3 == 0 {
                    "主角".into()
                } else if i % 3 == 1 {
                    "伙伴".into()
                } else {
                    String::new()
                },
                text: format!(
                    "第 {:03} 条履历回看记录：示例对白文本用于测试历史列表视口剔除与批量合批性能。",
                    i + 1
                ),
                voice: None,
                can_jump: true,
                time_label: String::new(),
            });
        }
        let custom = CustomUiData::default();

        // 预热首帧（字形进入图集 & 文本排版进 LRU 缓存）
        let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);

        // 连续测 20 帧真实平均耗时（模拟滚动/悬停高频重绘）
        let t0 = std::time::Instant::now();
        let mut last_cmds = Vec::new();
        for _ in 0..20 {
            let f = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
            last_cmds = f.draw_commands;
        }
        let avg_cpu_ms = t0.elapsed().as_secs_f64() * 1000.0 / 20.0;

        let png = renderer
            .render_offscreen_png(1280, 720, None, None, &last_cmds)
            .expect("render 500-entry history screen");
        let draw_calls = renderer.last_ui_draw_calls();
        let instances = renderer.last_ui_instances();
        eprintln!(
            "[perf] RPY History (500 entries): avg_cpu={avg_cpu_ms:.2}ms, draw_calls={draw_calls}, instances={instances}, cmds={}",
            last_cmds.len()
        );
        assert!(png.len() > 15_000);
        // 视口剔除生效：500 条履历只绘制可视区 ~6~10 条，总实例数应远低于 2000，DrawCall < 40
        assert!(
            instances < 2000,
            "500 条履历经视口剔除后实例数应 < 2000，实际 {instances}"
        );
        assert!(
            draw_calls < 40,
            "500 条履历经 GPU 实例化合批后 DrawCall 应 < 40，实际 {draw_calls}"
        );
        if let Ok(dump_dir) = env::var("SAKI_DUMP_SHOTS_DIR") {
            let dir = PathBuf::from(dump_dir);
            let _ = fs::create_dir_all(&dir);
            fs::write(dir.join("v6_rpy_history_500.png"), &png).unwrap();
        }
    }

    #[test]
    fn workbench_devtools_insert_snippet_save_and_hot_reload_e2e() {
        let real_ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        if find_manifest_path_in_dir(&real_ws.join("launcher_ui_baked")).is_none() {
            return;
        }
        let tmp_ws = std::env::temp_dir().join(format!(
            "saki_fluent_v4_wb_e2e_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_ws);
        let proj_dir = tmp_ws.join("Examples/MiniStudio");
        let codes_dir = proj_dir.join("game/codes");
        let ui_src_dir = proj_dir.join("ui_src");
        let saves_dir = tmp_ws.join("saves");
        fs::create_dir_all(&codes_dir).unwrap();
        fs::create_dir_all(&ui_src_dir).unwrap();

        fs::write(
            proj_dir.join("project.json"),
            r#"{"name":"MiniStudio","display_name":"迷你工作台测试","engine":"saki_engine2","start_label":"start"}"#,
        )
        .unwrap();
        fs::write(
            codes_dir.join("script.rpy"),
            "label start:\n    \"第一句台词\"\n    \"第二句台词\"\n    return\n",
        )
        .unwrap();
        fs::write(
            ui_src_dir.join("screens.saki.html"),
            "<section data-saki-screen=\"main_menu\"><button data-saki-action=\"start_game\" data-saki-widget=\"button\">开始</button></section>\n",
        )
        .unwrap();
        fs::write(
            ui_src_dir.join("style.css"),
            "section { position:absolute; inset:0; }\n",
        )
        .unwrap();

        let ui_runtime = load_test_fluent_ui(&real_ws);
        let mut app = LauncherApp::new(
            tmp_ws.clone(),
            ui_runtime,
            None,
            true,
            Some("MiniStudio".into()),
            false,
            Some(saves_dir),
        );
        assert!(app.in_workbench && app.game.is_some());
        assert_eq!(
            app.window_title(),
            format!("迷你工作台测试 — {}", brand::STUDIO_NAME)
        );

        app.dispatch_menu_action("run.toggle_play");
        app.sync_editor_with_vm_location();
        assert_eq!(app.code_editor.current_rel_path(), Some("codes/script.rpy"));

        let inserted_line = app.code_editor.insert_rpy_snippet("\"热重载新插入台词\"");
        assert!(inserted_line >= 2);
        assert!(app.code_editor.is_dirty());
        app.dispatch_menu_action("file.save");
        assert!(!app.code_editor.is_dirty());

        let saved_disk = fs::read_to_string(codes_dir.join("script.rpy")).unwrap();
        assert!(saved_disk.contains("    \"热重载新插入台词\""));

        let g = app.game.as_mut().unwrap();
        assert!(!g.vm.search_dialogues("热重载新插入台词", 10).is_empty());

        let _ = fs::remove_dir_all(&tmp_ws);
    }

    #[test]
    fn workbench_editor_live_preview_freezes_on_error_and_recovers_without_save() {
        let real_ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        if find_manifest_path_in_dir(&real_ws.join("launcher_ui_baked")).is_none() {
            return;
        }
        let tmp_ws = std::env::temp_dir().join(format!(
            "saki_launcher_live_preview_e2e_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_ws);
        let proj_dir = tmp_ws.join("Examples/LivePreviewSks");
        let labels_dir = proj_dir.join("GameScript/labels");
        let tmp_ui_src = tmp_ws.join("tmp_ui_src");
        let ui_baked_dir = proj_dir.join("ui_baked");
        let saves_dir = tmp_ws.join("saves");
        fs::create_dir_all(&labels_dir).unwrap();
        fs::create_dir_all(&tmp_ui_src).unwrap();
        fs::write(
            proj_dir.join("project.json"),
            r#"{"name":"LivePreviewSks","display_name":"实时预览测试","engine":"saki_engine2","start_label":"start"}"#,
        )
        .unwrap();
        let start_sks = labels_dir.join("start.sks");
        fs::write(&start_sks, "label start\n\"原始舞台台词\"\nreturn\n").unwrap();
        fs::write(
            tmp_ui_src.join("screens.saki.html"),
            "<section data-saki-screen=\"main_menu\"><button data-saki-action=\"start_game\" data-saki-widget=\"button\">开始</button></section>\n",
        )
        .unwrap();
        fs::write(
            tmp_ui_src.join("style.css"),
            "section { position:absolute; inset:0; }\n",
        )
        .unwrap();
        bake_ui(&BakeOptions {
            ui_src_dir: tmp_ui_src,
            out_baked_dir: ui_baked_dir,
            out_rs_path: None,
            extra_asset_roots: vec![proj_dir.clone()],
            use_chrome: false,
        })
        .unwrap();

        let ui_runtime = load_test_fluent_ui(&real_ws);
        let mut app = LauncherApp::new(
            tmp_ws.clone(),
            ui_runtime,
            None,
            true,
            Some("LivePreviewSks".into()),
            false,
            Some(saves_dir),
        );
        assert!(app.in_workbench && app.game.is_some());
        assert_eq!(
            app.code_editor.current_rel_path(),
            Some("GameScript/labels/start.sks")
        );
        assert_eq!(
            app.game.as_ref().unwrap().vm.ui.dialogue.full_text,
            "原始舞台台词"
        );
        app.ui_state.toast = None;

        // 1. 在编辑器内存中删掉当前句末尾闭合引号（不保存），防抖到期后应冻结旧预览并提示顶部栏错误、不弹 Toast
        app.code_editor.focused = true;
        app.code_editor.goto_line(2);
        app.code_editor.on_key(AppKey::End, AppModifiers::default());
        app.code_editor
            .on_key(AppKey::Backspace, AppModifiers::default());
        assert!(app.code_editor.is_dirty());
        assert!(!app.poll_editor_live_preview());
        assert!(app.editor_live_preview_deadline.is_some());

        app.editor_live_preview_deadline = Some(Instant::now() - Duration::from_millis(1));
        assert!(!app.poll_editor_live_preview());
        assert!(app.editor_live_preview_had_error);
        let notice = app
            .code_editor
            .toolbar_notice()
            .expect("语法错误时应在编辑器顶部栏显示提示");
        assert!(notice.contains("脚本未完成，预览暂不更新"));
        assert!(app.ui_state.toast.is_none(), "实时预览报错不得弹打扰打字的 Toast");
        assert_eq!(
            app.game.as_ref().unwrap().vm.ui.dialogue.full_text,
            "原始舞台台词",
            "语法错误期间必须完整保留旧预览台词"
        );
        // 语法错误期间绝对不得写坏磁盘上的合法文件
        let disk_during_err = fs::read_to_string(&start_sks).unwrap();
        assert!(
            disk_during_err.contains("\"原始舞台台词\"") && !disk_during_err.contains("实时已改"),
            "语法错误期间磁盘文件应保持旧合法版本，实际:\n{disk_during_err}"
        );

        // 2. 在编辑器中补齐引号并改写台词，防抖到期后游戏内立即生效并直接自动保存到磁盘
        app.code_editor.insert_text("·实时已改\"");
        assert!(!app.poll_editor_live_preview());
        assert!(app.editor_live_preview_deadline.is_some());

        app.editor_live_preview_deadline = Some(Instant::now() - Duration::from_millis(1));
        assert!(app.poll_editor_live_preview());
        assert!(!app.editor_live_preview_had_error);
        assert_eq!(app.code_editor.toolbar_notice(), None);
        assert_eq!(
            app.game.as_ref().unwrap().vm.ui.dialogue.full_text,
            "原始舞台台词·实时已改"
        );
        assert!(!app.code_editor.is_dirty(), "游戏内生效后必须自动落盘并清除脏标记");
        assert!(app.code_editor.can_undo(), "自动保存后必须继续保留 Undo 栈");
        assert!(app.ui_state.toast.is_none(), "自动保存应静默完成，不弹打扰打字的 Toast");

        // 磁盘文件已同步更新为最新生效内容
        let disk_src = fs::read_to_string(&start_sks).unwrap();
        assert!(
            disk_src.contains("原始舞台台词·实时已改"),
            "游戏内生效后磁盘必须已自动保存最新剧本，实际:\n{disk_src}"
        );

        let _ = fs::remove_dir_all(&tmp_ws);
    }

    #[test]
    fn launcher_home_renders_project_icons_with_monogram_fallback() {
        let real_ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        if find_manifest_path_in_dir(&real_ws.join("launcher_ui_baked")).is_none() {
            return;
        }
        let tmp_ws = std::env::temp_dir().join(format!(
            "saki_launcher_icons_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_ws);
        let p_with_icon = tmp_ws.join("Examples/AlphaIcon");
        let p_no_icon = tmp_ws.join("Examples/BetaMonogram");
        fs::create_dir_all(p_with_icon.join("game/codes")).unwrap();
        fs::create_dir_all(p_no_icon.join("game/codes")).unwrap();
        fs::write(
            p_with_icon.join("project.json"),
            r#"{"name":"AlphaIcon","display_name":"图标测试工程","engine":"saki_engine2","start_label":"start"}"#,
        )
        .unwrap();
        fs::write(
            p_with_icon.join("game/codes/script.rpy"),
            "label start:\n    \"hi\"\n    return\n",
        )
        .unwrap();
        // 最小合法 1x1 RGBA PNG（蓝底）
        const TINY_PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
            0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00,
            0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x50, 0x8E, 0xDB, 0xFF,
            0x1F, 0x00, 0x04, 0xE1, 0x01, 0xD3, 0x26, 0xD7, 0x1A, 0xB8, 0x00, 0x00,
            0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        fs::write(p_with_icon.join("icon.png"), TINY_PNG).unwrap();

        fs::write(
            p_no_icon.join("project.json"),
            r#"{"name":"BetaMonogram","display_name":"无图标工程","engine":"saki_engine2","start_label":"start"}"#,
        )
        .unwrap();
        fs::write(
            p_no_icon.join("game/codes/script.rpy"),
            "label start:\n    \"hi\"\n    return\n",
        )
        .unwrap();

        let ui_runtime = load_test_fluent_ui(&real_ws);
        assert!(
            ui_runtime.manifest.baked_with_chrome,
            "launcher_ui_baked UI 清单必须由真实 Chrome 烘焙生成"
        );
        let mut app = LauncherApp::new(tmp_ws.clone(), ui_runtime, None, false, None, false, None);
        app.sync_ui_state();

        let proj_items = app.custom_data.lists.get("projects").unwrap();
        assert_eq!(proj_items.len(), 2);
        let icon_item = proj_items
            .iter()
            .find(|it| it.fields.get("title").is_some_and(|t| t.contains("图标测试工程")))
            .expect("AlphaIcon row should exist");
        let proj_icon = icon_item.fields.get("icon").map(String::as_str).unwrap_or("");
        assert!(
            proj_icon.starts_with("thumb://") && proj_icon.ends_with("icon.png"),
            "带图标工程应绑定真实项目图标: {proj_icon}"
        );
        assert_eq!(
            app.ui_state.custom.get("project_icon").map(String::as_str),
            Some(proj_icon),
            "顶部选中项目条应同步显示当前选中项目图标"
        );
        let mono_item = proj_items
            .iter()
            .find(|it| it.fields.get("title").is_some_and(|t| t.contains("无图标工程")))
            .expect("BetaMonogram row should exist");
        assert_eq!(
            mono_item.fields.get("icon").map(String::as_str),
            Some(""),
            "无图标项目应回退首字字母方块"
        );

        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .unwrap();
        let frame = app.ui_runtime.build_frame(
            0.016,
            (1280, 720),
            &app.ui_state,
            &app.custom_data,
            &mut renderer,
        );
        // 确认生成了带项目图标纹理的绘制指令，且保持近似 1:1 方形图标尺寸（未退化成整行拉伸）
        let icon_rects: Vec<[f32; 4]> = frame
            .draw_commands
            .iter()
            .filter_map(|cmd| match cmd {
                UiDrawCommand::Quad {
                    rect,
                    texture: Some(TextureKey::AssetThumb { path, .. }),
                    ..
                } if path.ends_with("icon.png") => Some(*rect),
                _ => None,
            })
            .collect();
        let icon_quads = icon_rects.len();
        assert!(
            icon_quads >= 2,
            "顶部选中条与列表行均应绘制真实项目图标纹理，实际绘制数: {icon_quads}"
        );
        for rect in &icon_rects {
            assert!(
                rect[2] > 16.0 && rect[2] <= 64.0 && (rect[2] - rect[3]).abs() <= 4.0,
                "项目图标应保持方形，不得整行横向拉伸: {rect:?}"
            );
        }

        let png = renderer
            .render_offscreen_png(2560, 1440, None, None, &frame.draw_commands)
            .unwrap();
        assert!(png.len() > 10_000);
        if let Ok(out_path) = std::env::var("SAKI_LAUNCHER_QA_PNG") {
            let _ = fs::write(out_path, &png);
        }
        let _ = fs::remove_dir_all(&tmp_ws);
    }

    #[test]
    fn workbench_nvl2_squint_voice_hscroll_gpu_qa() {
        let ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let Some(rpy_proj) = test_rpy_project_root() else {
            return;
        };
        let Ok(squint_script) = env::var("SAKI_TEST_RPY_SQUINT_SCRIPT") else {
            return;
        };
        if !rpy_proj.join("project.json").is_file() {
            return;
        }
        let tmp_saves = std::env::temp_dir().join(format!(
            "saki_wb_qa_saves_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_saves);
        fs::create_dir_all(&tmp_saves).unwrap();

        let ui_runtime = load_test_fluent_ui(&ws);
        let mut app = LauncherApp::new(
            ws.clone(),
            ui_runtime,
            None,
            true,
            Some(rpy_proj.to_string_lossy().into_owned()),
            false,
            Some(tmp_saves.clone()),
        );
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .unwrap();
        app.on_ready("Metal", &mut renderer);

        let out_dir = std::env::var("SAKI_QA_OUT_DIR").ok().map(PathBuf::from);
        if let Some(ref d) = out_dir {
            let _ = fs::create_dir_all(d);
        }

        let render_game_shot =
            |app: &mut LauncherApp, renderer: &mut SakiRenderer, total_dt: f32, name: &str| -> Vec<UiDrawCommand> {
                renderer.set_active_glyph_atlas(1);
                let g = app.game.as_mut().unwrap();
                let mut rem = total_dt.max(0.001);
                let mut last_frame = None;
                while rem > 0.0001 {
                    let step = rem.min(0.05);
                    rem -= step;
                    g.vm.tick(step);
                    g.pump_vm_events();
                    last_frame = g.build_native_frame_for_test(step, (1280, 720), renderer);
                }
                let frame = last_frame.unwrap();
                if let Some(ref d) = out_dir {
                    let png = renderer
                        .render_offscreen_png(
                            1280,
                            720,
                            Some(&g.vm.scene),
                            Some(g.vm.assets.as_ref()),
                            &frame.draw_commands,
                        )
                        .unwrap();
                    let _ = fs::write(d.join(name), png);
                }
                frame.draw_commands
            };

        let glyph_y_bounds = |cmds: &[UiDrawCommand]| -> Option<(f32, f32)> {
            let mut min_y = f32::INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            for c in cmds {
                if let UiDrawCommand::GlyphRun { glyphs } = c {
                    for gl in glyphs {
                        // 过滤底部快捷栏（y > 640）
                        if gl.rect[1] < 620.0 {
                            min_y = min_y.min(gl.rect[1]);
                            max_y = max_y.max(gl.rect[1] + gl.rect[3]);
                        }
                    }
                }
            }
            if min_y.is_finite() {
                Some((min_y, max_y))
            } else {
                None
            }
        };

        // 1. `squint` 转场平滑入场 -> 保持 -> 反向滑出淡出
        {
            let g = app.game.as_mut().unwrap();
            assert!(g.vm.jump_to_file_line(&squint_script, 27));
            g.clear_transient_dialogue_transitions();
        }
        // 预热纹理（首帧让异步解码完成）
        for _ in 0..4 {
            let _ = render_game_shot(&mut app, &mut renderer, 0.001, "warmup.png");
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        let _ = render_game_shot(&mut app, &mut renderer, 0.18, "squint_in.png");
        let fx_in = app.game.as_ref().unwrap().vm.scene.transition_effects();
        assert!(
            fx_in.squint_progress > 0.25 && fx_in.squint_progress < 0.90,
            "squint 入场中段应平滑滑入: {:?}",
            fx_in
        );
        let _ = render_game_shot(&mut app, &mut renderer, 0.40, "squint_hold.png");
        let fx_hold = app.game.as_ref().unwrap().vm.scene.transition_effects();
        assert!((fx_hold.squint_progress - 1.0).abs() < 0.01);

        // 推进到下一句（第 34 行 nvl2 第 1 句）：squint 应同步反向滑出淡出
        app.game
            .as_mut()
            .unwrap()
            .vm
            .dispatch(UiCommand::Advance, None);
        let _ = render_game_shot(&mut app, &mut renderer, 0.18, "squint_out.png");
        let fx_out = app.game.as_ref().unwrap().vm.scene.transition_effects();
        assert!(
            fx_out.squint_progress > 0.10 && fx_out.squint_progress < 0.90,
            "squint 退出中段应反向滑出: {:?}",
            fx_out
        );

        // 2. NVL2 第 1 句 vs 第 1+2 句：第 1 句顶部 Y 不跳动，且最终整块精确垂直居中
        let cmds_l1 = render_game_shot(&mut app, &mut renderer, 1.0, "nvl2_line1.png");
        let (l1_top, _) = glyph_y_bounds(&cmds_l1).expect("nvl2 line1 should render glyphs");

        {
            let g = app.game.as_mut().unwrap();
            g.vm.dispatch(UiCommand::Advance, None);
            g.vm.dispatch(UiCommand::Advance, None);
        }
        let cmds_l2 = render_game_shot(&mut app, &mut renderer, 1.0, "nvl2_line2.png");
        let (l2_top, l2_bot) = glyph_y_bounds(&cmds_l2).expect("nvl2 line2 should render glyphs");
        assert!(
            (l1_top - l2_top).abs() < 1.5,
            "nvl2 出第 2 句时第 1 句顶部 Y 不应跳动: line1_top={l1_top}, line2_top={l2_top}"
        );
        let mid_y = (l2_top + l2_bot) * 0.5;
        assert!(
            (mid_y - 360.0).abs() < 16.0,
            "nvl2 整块全部显示后应垂直居中于 360px 附近: top={l2_top}, bot={l2_bot}, mid={mid_y}"
        );

        // 3. 工作台内连续跳转 34 -> 36 -> 41，验证无残留 NVL2、右侧 voice 播放图标与横向滚动
        app.sync_editor_with_vm_location();
        for target_line in [34usize, 36, 41] {
            app.code_editor.goto_line(target_line);
            app.handle_editor_events(vec![EditorEvent::JumpToLine(target_line)]);
        }
        app.code_editor.goto_line(41);
        {
            let g = app.game.as_mut().unwrap();
            assert_eq!(g.vm.ui.dialogue.nvl_mode, None);
            assert!(g.vm.ui.dialogue.nvl_entries.is_empty());
            g.tick_and_render_into_viewport(0.016, &mut renderer);
        }

        // 先滚动使第 26~58 行居中展示（完整覆盖第 33/35/46 行 voice 图标与 >41 执行行）
        let _ = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        app.code_editor.on_scroll_xy(0.0, -4.0);
        let cmds_wb1 = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        if let Some(ref d) = out_dir {
            let png = renderer
                .render_offscreen_png(2560, 1440, None, None, &cmds_wb1)
                .unwrap();
            let _ = fs::write(d.join("workbench_line41.png"), png);
        }

        // 横向向右滚动编辑器，验证超长行（如第 30/38/43 行）右侧内容完整可见
        assert!(app.code_editor.max_scroll_x() > 80.0);
        app.code_editor.on_scroll_xy(-8.0, 0.0);
        assert!(app.code_editor.scroll_x() > 200.0);
        let cmds_wb2 = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        if let Some(ref d) = out_dir {
            let png = renderer
                .render_offscreen_png(2560, 1440, None, None, &cmds_wb2)
                .unwrap();
            let _ = fs::write(d.join("workbench_hscrolled.png"), png);
        }

        let _ = fs::remove_dir_all(&tmp_saves);
    }

    #[test]
    fn explorer_scripts_sort_story_first_and_display_filename_only() {
        let sks_files = vec![
            "GameScript/configs/poses.sks".to_string(),
            "GameScript/configs/characters.sks".to_string(),
            "GameScript/configs/configs.sks".to_string(),
            "GameScript/labels/cp1_001.sks".to_string(),
            "GameScript/labels/cp0_001.sks".to_string(),
            "GameScript/labels/start.sks".to_string(),
            "GameScript/misc_helper.sks".to_string(),
        ];
        let sorted_sks = sort_explorer_script_files(&sks_files);
        let sks_names: Vec<&str> = sorted_sks
            .iter()
            .map(|p| script_display_filename(p))
            .collect();
        assert_eq!(
            sks_names,
            vec![
                "start.sks",
                "cp0_001.sks",
                "cp1_001.sks",
                "misc_helper.sks",
                "characters.sks",
                "configs.sks",
                "poses.sks",
            ]
        );
        for name in &sks_names {
            assert!(!name.contains('/'));
        }

        let rpy_files = vec![
            "codes/options.rpy".to_string(),
            "codes/gui.rpy".to_string(),
            "codes/story/01_ch1.rpy".to_string(),
            "codes/screens.rpy".to_string(),
            "codes/script.rpy".to_string(),
            "codes/extra_logic.rpy".to_string(),
        ];
        let sorted_rpy = sort_explorer_script_files(&rpy_files);
        let rpy_names: Vec<&str> = sorted_rpy
            .iter()
            .map(|p| script_display_filename(p))
            .collect();
        assert_eq!(
            rpy_names,
            vec![
                "script.rpy",
                "01_ch1.rpy",
                "extra_logic.rpy",
                "gui.rpy",
                "options.rpy",
                "screens.rpy",
            ]
        );
        for name in &rpy_names {
            assert!(!name.contains('/'));
        }
        assert_eq!(script_explorer_rank("animation.sks", "animation.sks"), 3);
        assert_eq!(script_explorer_rank("config.sks", "config.sks"), 3);
    }

    #[test]
    fn explorer_scripts_disambiguate_duplicate_filenames_and_preserve_tail_on_truncate() {
        let files = sort_explorer_script_files(&[
            "GameScript/labels/start.sks".to_string(),
            "GameScript/labels/ch1/intro.sks".to_string(),
            "GameScript/labels/ch2/intro.sks".to_string(),
            "GameScript/labels/act1/sub/boss.sks".to_string(),
            "GameScript/labels/act2/sub/boss.sks".to_string(),
            "GameScript/configs/characters.sks".to_string(),
        ]);
        let labels = disambiguate_explorer_script_labels(&files);
        let pairs: Vec<(&str, &str)> = files
            .iter()
            .zip(labels.iter())
            .map(|(f, l)| (f.as_str(), l.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("GameScript/labels/start.sks", "start.sks"),
                ("GameScript/labels/act1/sub/boss.sks", "act1/sub/boss.sks"),
                ("GameScript/labels/act2/sub/boss.sks", "act2/sub/boss.sks"),
                ("GameScript/labels/ch1/intro.sks", "ch1/intro.sks"),
                ("GameScript/labels/ch2/intro.sks", "ch2/intro.sks"),
                ("GameScript/configs/characters.sks", "characters.sks"),
            ]
        );

        // 长路径消歧截断：保留尾部完整文件名且总长度 <= max_chars，并区分不同前缀
        let t1 = truncate_script_explorer_label("very_long_chapter_01/intro.sks", 23);
        let t2 = truncate_script_explorer_label("very_long_chapter_02/intro.sks", 23);
        assert!(t1.chars().count() <= 23);
        assert!(t2.chars().count() <= 23);
        assert!(t1.ends_with("/intro.sks"));
        assert!(t2.ends_with("/intro.sks"));
        assert_ne!(t1, t2);
    }

    #[test]
    fn project_uses_sks_detects_gamescript_and_extension_counts() {
        let base = std::env::temp_dir().join(format!("saki_uses_sks_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        // 1. 存在 GameScript/ 返回 true
        let sks_dir = base.join("sks_proj");
        fs::create_dir_all(sks_dir.join("GameScript/labels")).unwrap();
        fs::write(sks_dir.join("GameScript/labels/start.sks"), "label start\nreturn\n").unwrap();
        let sks_meta = ProjectMeta::load(&sks_dir).unwrap();
        assert!(project_uses_sks(&sks_meta));

        // 2. 纯 .rpy 工程返回 false
        let rpy_dir = base.join("rpy_proj");
        fs::create_dir_all(rpy_dir.join("game/codes")).unwrap();
        fs::write(rpy_dir.join("game/codes/script.rpy"), "label start:\n    return\n").unwrap();
        let rpy_meta = ProjectMeta::load(&rpy_dir).unwrap();
        assert!(!project_uses_sks(&rpy_meta));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sks_workbench_stage_sync_pause_editor_and_localization_gpu_shots() {
        let ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let Some(sks_proj) = test_sks_project_root() else {
            return;
        };
        if !sks_proj.join("GameScript").is_dir()
            || find_manifest_path_in_dir(&ws.join("launcher_ui_baked")).is_none()
        {
            return;
        }
        let tmp_saves = std::env::temp_dir().join(format!(
            "saki_wb_sks_saves_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_saves);
        fs::create_dir_all(&tmp_saves).unwrap();

        let sks_proj_arg = sks_proj.to_string_lossy().into_owned();
        let ui_runtime = load_test_fluent_ui(&ws);
        let mut app = LauncherApp::new(
            ws.clone(),
            ui_runtime,
            None,
            true,
            Some(sks_proj_arg.clone()),
            false,
            Some(tmp_saves.clone()),
        );
        assert!(app.in_workbench && app.game.is_some());

        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init renderer");

        // 0. 同步验证 Hub 项目中心与构建页（.sks 工程动态展示 .sks 检查与转 .rpy 按钮）
        let hub_ui_runtime = load_test_fluent_ui(&ws);
        let mut hub_app = LauncherApp::new(
            ws.clone(),
            hub_ui_runtime,
            None,
            false,
            Some(sks_proj_arg),
            false,
            Some(tmp_saves.clone()),
        );
        assert!(!hub_app.in_workbench);
        hub_app.on_ready("Metal", &mut renderer);
        renderer.set_active_glyph_atlas(0);
        hub_app.ui_runtime.warmup_all_sync((1280, 720), &mut renderer);
        hub_app.env_status = probe_environment_sync(&ws);
        hub_app.sync_ui_state();
        assert_eq!(
            hub_app.ui_state.custom.get("lint_btn_label").map(String::as_str),
            Some("检查 .sks 剧本")
        );
        assert_eq!(
            hub_app.ui_state.custom.get("convert_btn_label").map(String::as_str),
            Some("转为 .rpy 工程")
        );
        let _ = hub_app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let hub_proj_cmds = hub_app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let hub_proj_png = renderer
            .render_offscreen_png(1280, 720, None, None, &hub_proj_cmds)
            .expect("render sks hub projects");
        assert!(hub_proj_png.len() > 20_000);

        hub_app.active_tab = "build".into();
        hub_app.handle_custom_action("toggle_export_all", None);
        hub_app.sync_ui_state();
        let _ = hub_app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let hub_build_cmds = hub_app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let hub_build_png = renderer
            .render_offscreen_png(1280, 720, None, None, &hub_build_cmds)
            .expect("render sks hub build");
        assert!(hub_build_png.len() > 18_000);

        app.on_ready("Metal", &mut renderer);
        renderer.set_active_glyph_atlas(0);
        app.ui_runtime.warmup_all_sync((1280, 720), &mut renderer);

        // 1. 跳转到首段剧本并验证舞台同步与编辑器状态
        let target_rel = "GameScript/labels/cp0_001.sks";
        app.open_script_in_editor(target_rel, Some(323));
        app.handle_editor_events(vec![EditorEvent::JumpToLine(323)]);
        {
            let g = app.game.as_mut().unwrap();
            g.vm.scene.settle_for_snapshot();
            g.clear_transient_dialogue_transitions();
            renderer.set_active_glyph_atlas(1);
            g.warm_native_screen_textures_for_test(&mut renderer);
            for _ in 0..12 {
                g.tick_and_render_into_viewport(0.05, &mut renderer);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        app.sync_editor_with_vm_location();

        assert!(!app.dev_state.characters.is_empty());
        assert!(!app.dev_state.cgs.is_empty());

        // 验证 .sks 剧本编辑器默认 rich_preview == false 且单语言视图默认 zhs
        assert!(app.code_editor.is_sks_file());
        assert!(!app.code_editor.rich_preview());
        assert_eq!(app.code_editor.default_script_language(), "zhs");
        assert_eq!(
            app.code_editor.lang_view(),
            saki_code_editor::ScriptLangView::Lang("zhs")
        );
        assert_eq!(app.code_editor.current_display_language(), Some("zhs"));

        // 截图 A：左舞台 + 中下跟随的舞台面板 + 右侧单语言默认显示的剧本编辑器
        app.switch_right_tab("editor");
        app.sync_ui_state();
        let _ = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let stage_editor_cmds = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let stage_editor_png = renderer
            .render_offscreen_png(1280, 720, None, None, &stage_editor_cmds)
            .expect("render sks stage + editor");
        assert!(stage_editor_png.len() > 25_000);
        let stage_draw_calls = renderer.last_ui_draw_calls();
        assert!(
            stage_draw_calls < 60,
            "SKS 工作台剧本页 DrawCall 应小于 60，实际 {stage_draw_calls}"
        );

        // 2. 切换右侧到「多语言」Tab 并定位到当前执行句，校验正常渲染与 DrawCall
        app.handle_custom_action("wb_right", Some("localization"));
        assert_eq!(app.wb_right_tab, "localization");
        app.localization_panel.locate_current();
        app.sync_ui_state();
        let _ = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let loc_cmds = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let loc_png = renderer
            .render_offscreen_png(1280, 720, None, None, &loc_cmds)
            .expect("render sks localization tab");
        assert!(loc_png.len() > 25_000);
        let loc_draw_calls = renderer.last_ui_draw_calls();
        eprintln!(
            "[perf] SKS workbench: stage_draw_calls={stage_draw_calls}, loc_draw_calls={loc_draw_calls}"
        );
        assert!(
            loc_draw_calls < 80,
            "SKS 工作台多语言页 DrawCall 应保持批绘制收敛，实际 {loc_draw_calls}"
        );

        // 3. 验证暂停态下切换背景/光照/立绘/CG 即时生效（不因 transition="dissolve" 卡在过渡前）
        app.game.as_mut().unwrap().paused = true;
        app.dev_state.transition = "dissolve".into();
        if let Some(bg) = app.dev_state.backgrounds.first().cloned() {
            app.pending_dev_actions.push(DevToolsAction::ApplyBackground {
                name: bg,
                lighting: "dusk".into(),
                transition: "dissolve".into(),
            });
        }
        if let Some(ch) = app.dev_state.characters.first().cloned() {
            app.pending_dev_actions.push(DevToolsAction::ApplyCharacter {
                tag: ch.name,
                attrs: vec![],
                position: "left".into(),
                transition: "dissolve".into(),
            });
        }
        assert!(app.process_pending_dev_actions(&mut renderer));
        {
            let g = app.game.as_mut().unwrap();
            g.tick_and_render_into_viewport(0.016, &mut renderer);
            assert!(
                g.vm.scene.active_transition.is_none(),
                "暂停态切换背景/立绘后应立即定格到终态，不得残留未推进转场"
            );
            let master = g.vm.scene.layers.get("master").expect("master layer");
            assert!(
                master
                    .iter()
                    .all(|o| o.opacity_tween.is_none() && o.pose_tween.is_none()),
                "暂停态下不得残留未完成的 opacity_tween / pose_tween"
            );
        }

        // 暂停态下切换 CG 也应立即生效
        if let Some((cg_group, variants)) = app.dev_state.cgs.first().cloned() {
            let cg_name = variants.first().cloned().unwrap_or(cg_group);
            app.pending_dev_actions.push(DevToolsAction::ApplyCg {
                name: cg_name.clone(),
                transition: "dissolve".into(),
            });
            assert!(app.process_pending_dev_actions(&mut renderer));
            {
                let g = app.game.as_mut().unwrap();
                g.tick_and_render_into_viewport(0.016, &mut renderer);
                assert!(g.vm.scene.active_transition.is_none());
            }
            assert_eq!(
                app.dev_state.active_stage_cg.as_deref(),
                Some(cg_name.as_str())
            );
        }

        // 验证多语言面板 JumpToLine 在暂停态同样保留当前 Tab
        app.handle_loc_panel_events(vec![LocPanelEvent::JumpToLine(target_rel.into(), 323)]);
        assert_eq!(app.wb_right_tab, "localization");

        app.switch_right_tab("editor");
        app.sync_editor_with_vm_location();
        app.sync_ui_state();
        let exp_items = app
            .custom_data
            .lists
            .get("wb_explorer_items")
            .expect("wb_explorer_items present");
        assert!(!exp_items.is_empty(), "左侧脚本资源树不应为空");

        if let Ok(dump_dir) = env::var("SAKI_DUMP_SHOTS_DIR") {
            let dir = PathBuf::from(dump_dir);
            let _ = fs::create_dir_all(&dir);
            fs::write(dir.join("v6_hub_projects.png"), &hub_proj_png).unwrap();
            fs::write(dir.join("v6_hub_build_3targets.png"), &hub_build_png).unwrap();
            fs::write(dir.join("v6_wb_sks_stage_editor.png"), &stage_editor_png).unwrap();
            fs::write(dir.join("v6_wb_sks_localization.png"), &loc_png).unwrap();
        }
        let _ = fs::remove_dir_all(&tmp_saves);
    }

    #[test]
    fn pixel_pip_workbench_without_html_ui_skips_popup_and_isolates_renderer() {
        let ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        if find_manifest_path_in_dir(&ws.join("launcher_ui_baked")).is_none() {
            return;
        }
        let tmp_root = std::env::temp_dir().join(format!(
            "saki_wb_pixel_pip_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_root);
        let proj = tmp_root.join("PixelDemo");
        fs::create_dir_all(proj.join("GameScript/configs")).unwrap();
        fs::create_dir_all(proj.join("GameScript/labels")).unwrap();
        fs::create_dir_all(proj.join("Assets")).unwrap();
        fs::write(
            proj.join("project.json"),
            r#"{"name":"PixelDemo","display_name":"PixelDemo","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        // 故意不创建 ui_src/ 与 ui_baked/，验证 pixel_pip 工程在工作台完全不依赖声明式 HTML UI
        fs::write(
            proj.join("saki.config.json"),
            r#"{
              "version": 1,
              "ui_profile": "pixel_pip",
              "canvas_size": [1920, 1080],
              "stage_viewport": [75.96, 88.94, 1768.08, 624.03],
              "clear_color": [0.070588, 0.0, 0.25098, 1.0],
              "nearest_sampling": true,
              "splash": { "enabled": false },
              "script_extensions": {
                "popup_interceptors": [
                  { "kind": "countdown", "label_prefix": "status_popup_" }
                ]
              }
            }"#,
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/labels/start.sks"),
            "//label//\nlabel start\nmenu\n\"NO\" status_popup_main_d7_p1_01\n\"NO\" status_popup_main_d7_p1_01\nendmenu\n\nlabel status_popup_main_d7_p1_01\n\"第一句对白\"\n\"第二句对白\"\n",
        )
        .unwrap();

        let tmp_saves = tmp_root.join("saves");
        fs::create_dir_all(&tmp_saves).unwrap();

        let ui_runtime = load_test_fluent_ui(&ws);
        let mut app = LauncherApp::new(
            ws.clone(),
            ui_runtime,
            None,
            true,
            Some(proj.to_string_lossy().into_owned()),
            false,
            Some(tmp_saves),
        );
        assert!(app.in_workbench, "应成功进入工作台");
        let g = app
            .game
            .as_ref()
            .expect("无 ui_src/ui_baked 的 pixel_pip 工程也应成功加载嵌入式会话");
        assert!(g.uses_pixel_ui(), "应命中原生 PixelUiRuntime 渲染路径");
        assert_eq!(g.logical_size(), (1920.0, 1080.0));
        assert!(
            g.vm.ui.dialogue.visible,
            "开场弹窗应被工作台预览自动跳过并进入对白 (screen={:?}, choices={:?}, popup={:?}, text={:?})",
            g.vm.ui.screen,
            g.vm.ui.choices,
            g.vm.ui.extended.as_ref().and_then(|e| e.popup.as_ref()),
            g.vm.ui.dialogue.full_text
        );
        assert_eq!(g.vm.ui.dialogue.full_text, "第一句对白");

        // 校验视口中心映射到 1920×1080 逻辑画布中心 (960, 540)
        let vr = app.viewport_rect();
        let (gx, gy) = app.map_to_viewport_coords(vr[0] + vr[2] * 0.5, vr[1] + vr[3] * 0.5);
        assert!((gx - 960.0).abs() < 1.0 && (gy - 540.0).abs() < 1.0);

        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init renderer");
        app.on_ready("Metal", &mut renderer);

        {
            let g = app.game.as_mut().unwrap();
            g.tick_and_render_into_viewport(0.016, &mut renderer);
        }
        // 严格校验离屏渲染结束后启动器主窗口状态零污染
        assert_eq!(renderer.virtual_canvas_size(), [1280.0, 720.0]);
        assert!(!renderer.nearest_sampling());
        assert!(renderer.stage_viewport().is_none());
        assert!(!renderer.crt_overlay().enabled);

        let cmds = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let png = renderer
            .render_offscreen_png(1280, 720, None, None, &cmds)
            .expect("render pixel_pip workbench frame");
        assert!(png.len() > 20_000);

        // 验证工作台视口键盘交互（Space 推进到下一句对白）
        {
            let g = app.game.as_mut().unwrap();
            g.on_viewport_key(AppKey::Space, AppModifiers::default());
            g.tick_and_render_into_viewport(0.016, &mut renderer);
            assert_eq!(g.vm.ui.dialogue.full_text, "第二句对白");
        }

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn menhera_maiden_real_project_workbench_smoke() {
        let ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let Ok(raw_proj) = env::var("SAKI_TEST_PIXEL_PIP_PROJECT") else {
            return;
        };
        let proj = PathBuf::from(raw_proj.trim());
        if !proj.join("GameScript").is_dir()
            || find_manifest_path_in_dir(&ws.join("launcher_ui_baked")).is_none()
        {
            return;
        }
        let tmp_saves = std::env::temp_dir().join(format!(
            "saki_wb_menhera_saves_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_saves);
        fs::create_dir_all(&tmp_saves).unwrap();

        let ui_runtime = load_test_fluent_ui(&ws);
        let mut app = LauncherApp::new(
            ws.clone(),
            ui_runtime,
            None,
            true,
            Some(proj.to_string_lossy().into_owned()),
            false,
            Some(tmp_saves.clone()),
        );
        assert!(app.in_workbench && app.game.is_some());
        {
            let g = app.game.as_ref().unwrap();
            assert!(g.uses_pixel_ui());
            assert!(g.vm.ui.dialogue.visible, "少女蕾进入工作台应自动跳过开场倒计时弹窗进入正文对白");
            assert!(
                !g.vm.ui.dialogue.full_text.is_empty(),
                "首句对白不应为空"
            );
        }

        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init renderer");
        app.on_ready("Metal", &mut renderer);
        app.ui_runtime.warmup_all_sync((1280, 720), &mut renderer);

        for _ in 0..8 {
            if let Some(g) = app.game.as_mut() {
                g.tick_and_render_into_viewport(0.05, &mut renderer);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(renderer.virtual_canvas_size(), [1280.0, 720.0]);
        assert!(!renderer.nearest_sampling());
        assert!(renderer.stage_viewport().is_none());
        assert!(!renderer.crt_overlay().enabled);

        app.sync_ui_state();
        let _ = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let cmds = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let wb_png = renderer
            .render_offscreen_png(1280, 720, None, None, &cmds)
            .expect("render Menhera-Maiden workbench");
        assert!(wb_png.len() > 25_000);

        // 验证工作台视口内推进对白正常
        let first_text = app.game.as_ref().unwrap().vm.ui.dialogue.full_text.clone();
        {
            let g = app.game.as_mut().unwrap();
            g.on_viewport_key(AppKey::Space, AppModifiers::default());
            g.tick_and_render_into_viewport(0.05, &mut renderer);
            assert_ne!(
                g.vm.ui.dialogue.full_text, first_text,
                "视口按 Space 应推进到下一句对白"
            );
        }

        if let Ok(dump_dir) = env::var("SAKI_DUMP_SHOTS_DIR") {
            let dir = PathBuf::from(dump_dir);
            let _ = fs::create_dir_all(&dir);
            fs::write(dir.join("menhera_workbench.png"), &wb_png).unwrap();
        }
        let _ = fs::remove_dir_all(&tmp_saves);
    }

    #[test]
    fn launcher_theme_and_appearance_switching_syncs_all_subsystems() {
        let ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        if find_manifest_path_in_dir(&ws.join("launcher_ui_baked")).is_none() {
            return;
        }
        // 备份用户已有偏好文件，避免单测污染本机真实配置
        let prefs_path = LauncherPrefs::prefs_path();
        let orig_prefs = prefs_path.as_ref().and_then(|p| fs::read(p).ok());

        let ui_runtime = load_test_fluent_ui(&ws);
        let mut app = LauncherApp::new(ws, ui_runtime, None, false, None, false, None);

        app.handle_custom_action("set_theme_classic", None);
        app.handle_custom_action("set_appearance_system", None);
        app.on_theme_changed(false);
        assert_eq!(app.code_editor.theme(), EditorTheme::Light);
        assert_eq!(
            app.ui_state.custom.get("theme_preset").map(String::as_str),
            Some("classic")
        );
        assert_eq!(
            app.ui_state
                .custom
                .get("appearance_mode")
                .map(String::as_str),
            Some("system")
        );

        // 操作系统切换深色模式时自动联动
        app.on_theme_changed(true);
        assert_eq!(app.code_editor.theme(), EditorTheme::Dark);

        // 切至 MisaRin2 黑白灰 + 强制浅色/深色与循环按钮
        app.handle_custom_action("set_theme_misarin", None);
        assert_eq!(app.code_editor.theme(), EditorTheme::MisarinDark);
        assert_eq!(
            app.ui_state
                .custom
                .get("theme_preset_label")
                .map(String::as_str),
            Some("黑白灰")
        );

        app.handle_custom_action("set_appearance_light", None);
        assert_eq!(app.code_editor.theme(), EditorTheme::MisarinLight);
        assert_eq!(
            app.ui_state
                .custom
                .get("appearance_label")
                .map(String::as_str),
            Some("浅色")
        );

        app.handle_custom_action("cycle_appearance", None);
        assert_eq!(app.code_editor.theme(), EditorTheme::MisarinDark);
        assert_eq!(
            app.ui_state
                .custom
                .get("appearance_mode")
                .map(String::as_str),
            Some("dark")
        );

        app.handle_custom_action("cycle_theme_preset", None);
        assert_eq!(app.code_editor.theme(), EditorTheme::Dark);

        // 还原偏好文件
        if let Some(p) = prefs_path {
            if let Some(bytes) = orig_prefs {
                let _ = fs::write(&p, bytes);
            } else {
                let _ = fs::remove_file(&p);
            }
        }
    }

    #[test]
    fn studio_edit_and_reload_if_clean_preserve_undo_redo_stack() {
        let ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        if find_manifest_path_in_dir(&ws.join("launcher_ui_baked")).is_none() {
            return;
        }
        let tmp_root = std::env::temp_dir().join(format!(
            "saki_wb_studio_undo_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_root);
        let proj = tmp_root.join("undo_demo");
        fs::create_dir_all(proj.join("GameScript/labels")).unwrap();
        fs::create_dir_all(proj.join("GameScript/configs")).unwrap();
        fs::create_dir_all(proj.join("Assets")).unwrap();
        fs::write(
            proj.join("project.json"),
            r#"{"name":"undo_demo","display_name":"Undo Demo","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        fs::write(
            proj.join("saki.config.json"),
            r#"{"version":1,"ui_profile":"pixel_pip","canvas_size":[1920,1080],"splash":{"enabled":false}}"#,
        )
        .unwrap();
        let sks_path = proj.join("GameScript/labels/start.sks");
        let initial_sks = "//label//\nlabel start\n\"第一句旁白\"\n\"第二句旁白\"\n";
        fs::write(&sks_path, initial_sks).unwrap();

        let tmp_saves = tmp_root.join("saves");
        fs::create_dir_all(&tmp_saves).unwrap();

        let ui_runtime = load_test_fluent_ui(&ws);
        let mut app = LauncherApp::new(
            ws,
            ui_runtime,
            None,
            true,
            Some(proj.to_string_lossy().into_owned()),
            false,
            Some(tmp_saves),
        );
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init renderer");
        app.on_ready("Metal", &mut renderer);

        assert!(app.code_editor.is_sks_file());
        app.dev_state.insert_auto_reload = true;
        app.pending_dev_actions
            .push(DevToolsAction::ApplyStudioEdit(StudioEditOp::SwitchBackground {
                bg_name: "room".into(),
            }));
        assert!(app.process_pending_dev_actions(&mut renderer));

        let after_edit = app.code_editor.text();
        assert!(
            after_edit.contains("scene room"),
            "ApplyStudioEdit 应写入 scene room，实际:\n{after_edit}"
        );
        assert!(!app.code_editor.is_dirty(), "自动保存热重载后应为干净状态");
        assert!(app.code_editor.can_undo(), "自动保存后必须保留 Undo 栈");

        // 模拟 150ms 后文件监听器回调触发 reload_open_script_if_clean：内容一致时绝不能清空 Undo 栈
        app.reload_open_script_if_clean();
        assert!(
            app.code_editor.can_undo(),
            "磁盘内容一致时 reload_open_script_if_clean 不得清空 Undo 栈"
        );

        // 通过菜单 edit.undo / edit.redo 验证完整撤销/重做闭环
        app.dispatch_menu_action("edit.undo");
        assert_eq!(app.code_editor.text(), initial_sks);
        assert!(app.code_editor.can_redo());

        app.dispatch_menu_action("edit.redo");
        assert_eq!(app.code_editor.text(), after_edit);

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn workbench_script_editor_fullscreen_toggle_and_gpu_shots() {
        let ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        if find_manifest_path_in_dir(&ws.join("launcher_ui_baked")).is_none() {
            return;
        }
        let tmp_root = std::env::temp_dir().join(format!(
            "saki_wb_editor_fs_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_root);
        let proj = tmp_root.join("fs_demo");
        fs::create_dir_all(proj.join("GameScript/labels")).unwrap();
        fs::create_dir_all(proj.join("GameScript/configs")).unwrap();
        fs::create_dir_all(proj.join("Assets")).unwrap();
        fs::write(
            proj.join("project.json"),
            r#"{"name":"fs_demo","display_name":"剧本全屏演示","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        fs::write(
            proj.join("saki.config.json"),
            r#"{"version":1,"ui_profile":"pixel_pip","canvas_size":[1280,720],"splash":{"enabled":false}}"#,
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/configs/characters.sks"),
            "//chara//\nhiro : \"主角\"\nheroine : \"雪\"\n",
        )
        .unwrap();
        let long_sks = concat!(
            "//label//\n",
            "label start\n",
            "scene black\n",
            "heroine \"这是一段很长的视觉小说台词，用于验证右侧剧本板块切换到全屏模式后，代码编辑器能够像 VS Code 一样铺满整个窗口宽度。\"\n",
            "hiro \"点击右上角的「全屏」按钮即可专注修改剧本，再次点击相同位置的「还原」按钮即可回到分屏工作台。\"\n",
            "heroine \"同时支持快捷键 F11 以及顶部「视图」菜单一键切换，长行代码不再需要频繁横向滚动。\"\n",
            "\"旁白：全屏模式下顶部状态条会完整显示当前脚本相对路径、未保存星标与光标行列号。\"\n",
        );
        fs::write(proj.join("GameScript/labels/start.sks"), long_sks).unwrap();

        let tmp_saves = tmp_root.join("saves");
        fs::create_dir_all(&tmp_saves).unwrap();

        let ui_runtime = load_test_fluent_ui(&ws);
        let mut app = LauncherApp::new(
            ws,
            ui_runtime,
            None,
            true,
            Some(proj.to_string_lossy().into_owned()),
            false,
            Some(tmp_saves),
        );
        // 锁定到 Classic Light 以便稳定截图与断言
        app.launcher_prefs.theme_preset = LauncherThemePreset::Classic;
        app.launcher_prefs.appearance_mode = AppearanceMode::Light;
        app.apply_launcher_theme();

        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init renderer");
        app.on_ready("Metal", &mut renderer);
        app.ui_runtime.warmup_all_sync((1280, 720), &mut renderer);

        assert!(app.in_workbench);
        assert_eq!(app.wb_right_tab, "editor");
        assert!(!app.is_editor_fullscreen());
        assert_eq!(app.right_editor_rect(), BASE_RIGHT_EDITOR_RECT);

        let dump_dir = env::var("SAKI_DUMP_SHOTS_DIR").ok().map(PathBuf::from);
        if let Some(ref d) = dump_dir {
            let _ = fs::create_dir_all(d);
        }
        let drain_ui_cmds = |app: &mut LauncherApp| {
            let cmds = std::mem::take(&mut app.pending_commands);
            for cmd in cmds {
                if let UiCommand::Custom { action, arg } = cmd {
                    app.handle_custom_action(&action, arg.as_deref());
                }
            }
        };

        // 1. 常规分屏态渲染 + 截图
        let cmds_normal = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let png_normal = renderer
            .render_offscreen_png(1280, 720, None, None, &cmds_normal)
            .expect("render normal workbench");
        if let Some(ref d) = dump_dir {
            fs::write(d.join("01_normal_light.png"), &png_normal).unwrap();
        }

        // 2. 真实点击右侧标题栏右上角「全屏」按钮 (1250, 53)
        app.on_pointer_move(1250.0, 53.0);
        app.on_pointer_down(1250.0, 53.0, PointerButton::Left);
        app.on_pointer_up(1250.0, 53.0, PointerButton::Left);
        drain_ui_cmds(&mut app);

        assert!(
            app.is_editor_fullscreen(),
            "点击右侧剧本栏「全屏」按钮后应进入全屏模式"
        );
        assert_eq!(app.right_editor_rect(), FULLSCREEN_RIGHT_EDITOR_RECT);
        assert_eq!(
            app.ui_state
                .custom
                .get("wb_editor_fullscreen")
                .map(String::as_str),
            Some("1")
        );
        assert!(
            app.ui_state
                .custom
                .get("wb_editor_file_full")
                .is_some_and(|s| s.contains("start.sks")),
            "全屏顶栏应显示完整脚本路径"
        );

        // 3. 全屏态渲染（浅色）+ 截图
        let cmds_fs_light = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let png_fs_light = renderer
            .render_offscreen_png(1280, 720, None, None, &cmds_fs_light)
            .expect("render fullscreen light");
        assert_ne!(
            png_normal, png_fs_light,
            "进入剧本全屏后渲染画面必须明显变化"
        );
        if let Some(ref d) = dump_dir {
            fs::write(d.join("02_fullscreen_light.png"), &png_fs_light).unwrap();
        }

        // 4. 事件隔离：点击原舞台/中下调试坞区域 (400, 220) 与 (360, 500) 必须由全屏代码编辑器独占接收，不穿透到底层视口/调试器
        app.on_pointer_down(400.0, 220.0, PointerButton::Left);
        app.on_pointer_up(400.0, 220.0, PointerButton::Left);
        assert!(app.code_editor.focused, "点击全屏编辑区（原舞台区）应聚焦代码编辑器");
        assert!(!app.viewport_focused, "全屏模式下点击原舞台区不得穿透聚焦游戏视口");

        app.on_pointer_down(360.0, 500.0, PointerButton::Left);
        app.on_pointer_up(360.0, 500.0, PointerButton::Left);
        assert!(app.code_editor.focused, "点击全屏编辑区（原调试坞区）应保持代码编辑器聚焦");
        assert!(
            app.pending_dev_actions.is_empty(),
            "全屏模式下点击原调试坞区不得触发底层舞台调试器动作"
        );

        // 5. 深色主题下全屏截图
        app.launcher_prefs.appearance_mode = AppearanceMode::Dark;
        app.apply_launcher_theme();
        let cmds_fs_dark = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let png_fs_dark = renderer
            .render_offscreen_png(1280, 720, None, None, &cmds_fs_dark)
            .expect("render fullscreen dark");
        if let Some(ref d) = dump_dir {
            fs::write(d.join("03_fullscreen_dark.png"), &png_fs_dark).unwrap();
        }
        app.launcher_prefs.appearance_mode = AppearanceMode::Light;
        app.apply_launcher_theme();
        let _ = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);

        // 6. 原地再次点击相同坐标 (1250, 53)「还原」按钮，应无偏移恢复常规分屏布局
        app.on_pointer_move(1250.0, 53.0);
        app.on_pointer_down(1250.0, 53.0, PointerButton::Left);
        app.on_pointer_up(1250.0, 53.0, PointerButton::Left);
        drain_ui_cmds(&mut app);

        assert!(
            !app.is_editor_fullscreen(),
            "再次点击相同坐标的「还原」按钮后应退出全屏"
        );
        assert_eq!(app.right_editor_rect(), BASE_RIGHT_EDITOR_RECT);

        let cmds_restored = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        let png_restored = renderer
            .render_offscreen_png(1280, 720, None, None, &cmds_restored)
            .expect("render restored workbench");
        if let Some(ref d) = dump_dir {
            fs::write(d.join("04_restored_light.png"), &png_restored).unwrap();
        }

        // 7. 快捷键 F11 在编辑器聚焦时一键切换全屏 / 还原，切换其他 Tab 自动退出全屏
        app.code_editor.focused = true;
        app.on_key(AppKey::F11, true, AppModifiers::default());
        assert!(app.is_editor_fullscreen(), "F11 应进入剧本全屏");
        app.dispatch_menu_action("view.vars");
        assert!(
            !app.is_editor_fullscreen(),
            "切换到其他右侧 Tab 时应自动退出剧本全屏"
        );

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn stage_config_editor_pose_and_animation_e2e_save_drag_and_hot_reload() {
        let ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("workspace root")
            .to_path_buf();
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_root = env::temp_dir().join(format!("saki_stage_cfg_e2e_{ts}"));
        let proj = tmp_root.join("stage_demo");
        fs::create_dir_all(proj.join("GameScript/configs")).unwrap();
        fs::create_dir_all(proj.join("GameScript/labels")).unwrap();
        fs::create_dir_all(proj.join("Assets/images")).unwrap();

        // 写入最小合法 1x1 PNG 供立绘加载
        const TINY_PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99,
            0x3D, 0x1D, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        fs::write(proj.join("Assets/images/heroine_normal.png"), TINY_PNG).unwrap();
        fs::write(
            proj.join("project.json"),
            r#"{"name":"stage_demo","display_name":"舞台配置闭环测试","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        fs::write(
            proj.join("saki.config.json"),
            r#"{"version":1,"ui_profile":"pixel_pip","canvas_size":[1280,720],"splash":{"enabled":false}}"#,
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/configs/characters.sks"),
            "//chara//\nheroine : \"雪\" heroine_normal at pose\n",
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/configs/poses.sks"),
            "//pos//\n// 保留原始站位注释\npose: scale=1.3 xcenter=0.5 ycenter=0.85 anchor=bottomCenter\n",
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/configs/animation.sks"),
            "//animation//\n// 保留原始动画注释\njump\nease 0.2 ycenter-0.05\nease 0.2 ycenter+0\n",
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/labels/start.sks"),
            "//label//\nlabel start\nscene black\nheroine \"第一句台词\"\nheroine \"第二句台词\"\n",
        )
        .unwrap();

        let tmp_saves = tmp_root.join("saves");
        fs::create_dir_all(&tmp_saves).unwrap();

        let ui_runtime = load_test_fluent_ui(&ws);
        let mut app = LauncherApp::new(
            ws,
            ui_runtime,
            None,
            true,
            Some(proj.to_string_lossy().into_owned()),
            false,
            Some(tmp_saves),
        );
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init renderer");
        app.on_ready("Metal", &mut renderer);
        app.ui_runtime.warmup_all_sync((1280, 720), &mut renderer);

        // 跳入 start 标签第一句对白并暂停舞台
        if let Some(g) = app.game.as_mut() {
            g.paused = true;
            assert!(g.vm.jump_to_file_line("GameScript/labels/start.sks", 4));
            g.pump_vm_events();
            app.dev_state.sync_from_vm(&g.vm);
        }
        app.open_script_in_editor("GameScript/labels/start.sks", Some(4));
        let line_before = app.game.as_ref().unwrap().vm.current_source_location();

        // 1. 打开新建站位浮窗
        app.pending_dev_actions
            .push(DevToolsAction::OpenPoseEditor { pose_id: None });
        assert!(app.process_pending_dev_actions(&mut renderer));
        assert!(app.stage_config_editor.is_open());

        // 渲染一帧确认舞台 Gizmo 与右侧浮窗正常生成绘制指令
        let cmds = app.build_full_frame_commands(0.016, (1280, 720), &mut renderer);
        assert!(!cmds.is_empty());

        // 2. 在 16:9 舞台内拖拽位置：应更新站位草稿且不推进游戏对白
        let vp = app.viewport_rect();
        let sx = vp[0] + vp[2] * 0.5;
        let sy = vp[1] + vp[3] * 0.5;
        app.on_pointer_down(sx, sy, PointerButton::Left);
        app.on_pointer_move(sx + vp[2] * 0.15, sy - vp[3] * 0.12);
        app.on_pointer_up(sx + vp[2] * 0.15, sy - vp[3] * 0.12, PointerButton::Left);

        assert_eq!(
            app.game.as_ref().unwrap().vm.current_source_location(),
            line_before,
            "编辑弹窗打开时拖拽 16:9 舞台不得误推进游戏对白"
        );
        let dragged = app.stage_config_editor.pose_draft().unwrap().clone();
        assert!((dragged.xcenter - 0.65).abs() < 0.02);
        assert!((dragged.ycenter - 0.88).abs() < 0.02);

        // 3. 触发保存并插入：应原子写盘、保留原注释、VM 热重载且改写当前剧本行
        let mut custom_pose = dragged;
        custom_pose.id = "custom_stage_pose".to_string();
        app.handle_stage_config_editor_events(vec![StageConfigEditorEvent::SavePose {
            original_id: None,
            decl: custom_pose,
            insert_into_script: true,
        }]);
        assert!(app.process_pending_dev_actions(&mut renderer));
        assert!(!app.stage_config_editor.is_open());

        let poses_disk = fs::read_to_string(proj.join("GameScript/configs/poses.sks")).unwrap();
        assert!(poses_disk.contains("// 保留原始站位注释"));
        assert!(poses_disk.contains("custom_stage_pose:"));
        assert!(
            app.game
                .as_ref()
                .unwrap()
                .vm
                .catalog
                .sks_poses
                .contains_key("custom_stage_pose"),
            "热重载后 VM 应立即加载新保存的站位"
        );
        assert_eq!(
            app.dev_state.selected_pose.as_deref(),
            Some("custom_stage_pose")
        );
        let start_disk = fs::read_to_string(proj.join("GameScript/labels/start.sks")).unwrap();
        assert!(
            start_disk.contains("heroine at custom_stage_pose \"第一句台词\""),
            "保存并插入站位应直接附加到说话人对白行后面而不插新 show，实际:\n{start_disk}"
        );
        assert!(
            !start_disk.contains("show heroine"),
            "说话人对白行插入站位不应多插 show 行，实际:\n{start_disk}"
        );

        // 4. 打开新建动画浮窗 -> 保存并插入到当前对白行 -> 验证附加在站位后且不插新 show -> 再删除并验证保留原注释
        app.pending_dev_actions
            .push(DevToolsAction::OpenAnimationEditor { anim_name: None });
        assert!(app.process_pending_dev_actions(&mut renderer));
        assert!(app.stage_config_editor.is_anim_mode());
        let mut anim_draft = app.stage_config_editor.animation_draft().unwrap().clone();
        anim_draft.name = "custom_bounce".to_string();
        app.handle_stage_config_editor_events(vec![StageConfigEditorEvent::SaveAnimation {
            original_name: None,
            decl: anim_draft,
            insert_into_script: true,
        }]);
        assert!(app.process_pending_dev_actions(&mut renderer));
        assert!(!app.stage_config_editor.is_open());

        let start_disk_after_anim =
            fs::read_to_string(proj.join("GameScript/labels/start.sks")).unwrap();
        assert!(
            start_disk_after_anim
                .contains("heroine at custom_stage_pose an custom_bounce \"第一句台词\""),
            "保存并插入动画应直接附加到说话人站位后面而不插新 show，实际:\n{start_disk_after_anim}"
        );
        assert!(
            !start_disk_after_anim.contains("show heroine"),
            "说话人对白行插入动画不应多插 show 行，实际:\n{start_disk_after_anim}"
        );

        let anim_disk = fs::read_to_string(proj.join("GameScript/configs/animation.sks")).unwrap();
        assert!(anim_disk.contains("// 保留原始动画注释"));
        assert!(anim_disk.contains("custom_bounce"));
        assert!(
            app.game
                .as_ref()
                .unwrap()
                .vm
                .catalog
                .sks_animations
                .contains_key("custom_bounce"),
            "热重载后 VM 应立即加载新保存的动画"
        );

        // 删除新建动画并验证原动画与注释完整保留
        app.handle_stage_config_editor_events(vec![StageConfigEditorEvent::DeleteAnimation {
            name: "custom_bounce".to_string(),
        }]);
        let anim_disk_after =
            fs::read_to_string(proj.join("GameScript/configs/animation.sks")).unwrap();
        assert!(anim_disk_after.contains("// 保留原始动画注释"));
        assert!(anim_disk_after.contains("jump"));
        assert!(!anim_disk_after.contains("custom_bounce"));
        assert!(
            !app.game
                .as_ref()
                .unwrap()
                .vm
                .catalog
                .sks_animations
                .contains_key("custom_bounce")
        );

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn workbench_syncs_right_editor_and_localization_across_script_jumps() {
        let real_ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        if find_manifest_path_in_dir(&real_ws.join("launcher_ui_baked")).is_none() {
            return;
        }
        let tmp_ws = std::env::temp_dir().join(format!(
            "saki_launcher_cross_script_sync_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_ws);
        let proj_dir = tmp_ws.join("Examples/CrossScriptSync");
        let labels_dir = proj_dir.join("GameScript/labels");
        let tmp_ui_src = tmp_ws.join("tmp_ui_src");
        let ui_baked_dir = proj_dir.join("ui_baked");
        let saves_dir = tmp_ws.join("saves");
        fs::create_dir_all(&labels_dir).unwrap();
        fs::create_dir_all(&tmp_ui_src).unwrap();
        fs::write(
            proj_dir.join("project.json"),
            r#"{"name":"CrossScriptSync","display_name":"跨脚本同步测试","engine":"saki_engine2","start_label":"start"}"#,
        )
        .unwrap();
        fs::write(
            labels_dir.join("start.sks"),
            "//label//\nlabel start\n\"第一章唯一句\"\njump chapter2\n",
        )
        .unwrap();
        fs::write(
            labels_dir.join("chapter2.sks"),
            "//label//\nlabel chapter2\n\"第二章唯一句\"\njump chapter3\n",
        )
        .unwrap();
        fs::write(
            labels_dir.join("chapter3.sks"),
            "//label//\nlabel chapter3\n\"第三章唯一句\"\nreturn\n",
        )
        .unwrap();
        fs::write(
            tmp_ui_src.join("screens.saki.html"),
            "<section data-saki-screen=\"main_menu\"><button data-saki-action=\"start_game\" data-saki-widget=\"button\">开始</button></section>\n",
        )
        .unwrap();
        fs::write(
            tmp_ui_src.join("style.css"),
            "section { position:absolute; inset:0; }\n",
        )
        .unwrap();
        bake_ui(&BakeOptions {
            ui_src_dir: tmp_ui_src,
            out_baked_dir: ui_baked_dir,
            out_rs_path: None,
            extra_asset_roots: vec![proj_dir.clone()],
            use_chrome: false,
        })
        .unwrap();

        let ui_runtime = load_test_fluent_ui(&real_ws);
        let mut app = LauncherApp::new(
            tmp_ws.clone(),
            ui_runtime,
            None,
            true,
            Some("CrossScriptSync".into()),
            false,
            Some(saves_dir),
        );
        assert!(app.in_workbench && app.game.is_some());
        assert_eq!(
            app.code_editor.current_rel_path(),
            Some("GameScript/labels/start.sks")
        );
        // 切到多语言页签触发懒加载，应立即跟随定位到首句所在的 start.sks
        app.switch_right_tab("localization");
        assert_eq!(
            app.localization_panel.current_file_rel_path(),
            Some("GameScript/labels/start.sks")
        );
        app.switch_right_tab("editor");

        // 1. 即使此前编辑器残留 focused=true（如点了某行预览后靠自动推进/pause 跨脚本），
        //    干净态下剧情推进到 chapter2.sks 时，右侧剧本与多语言面板都必须自动切到 chapter2.sks
        app.code_editor.focused = true;
        app.game
            .as_mut()
            .unwrap()
            .vm
            .dispatch(UiCommand::Advance, None);
        app.sync_editor_with_vm_location();
        assert_eq!(
            app.code_editor.current_rel_path(),
            Some("GameScript/labels/chapter2.sks"),
            "跨脚本推进后右侧剧本编辑器必须切换到 chapter2.sks"
        );
        assert!(
            !app.code_editor.focused,
            "跨脚本自动切换文件后应清除旧文件残留焦点"
        );
        assert_eq!(
            app.localization_panel.current_file_rel_path(),
            Some("GameScript/labels/chapter2.sks"),
            "跨脚本推进后右侧多语言面板也应自动同步到 chapter2.sks"
        );

        // 2. 用户正在 chapter2.sks 中聚焦编辑合法修改（focused=true 且 is_dirty=true）期间跨入 chapter3.sks：
        //    先暂缓不打断正在打字的编辑，且不得提前覆写同步记录导致永久失步；
        //    一旦用户失焦切到下一节 chapter3.sks，chapter2.sks 合法生效后必须直接自动保存到磁盘，绝不丢上一节修改
        app.code_editor.focused = true;
        app.code_editor.goto_line(3);
        app.code_editor.insert_text("// 已生效并应自动保存的修改\n");
        let chapter2_saved = app.code_editor.text();
        assert!(app.code_editor.is_dirty());

        // 首次 Advance 补全打字机，第二次 Advance 执行 jump chapter3 进入第三章
        {
            let vm = &mut app.game.as_mut().unwrap().vm;
            vm.dispatch(UiCommand::Advance, None);
            if vm
                .current_source_location()
                .map(|(f, _, _)| f)
                .as_deref()
                != Some("GameScript/labels/chapter3.sks")
            {
                vm.dispatch(UiCommand::Advance, None);
            }
            assert_eq!(
                vm.current_source_location().map(|(f, _, _)| f).as_deref(),
                Some("GameScript/labels/chapter3.sks"),
                "VM 应已正常推进到 chapter3.sks"
            );
        }
        app.sync_editor_with_vm_location();
        assert_eq!(
            app.code_editor.current_rel_path(),
            Some("GameScript/labels/chapter2.sks"),
            "聚焦且正在编辑脏文件期间不得强行抽走当前文件"
        );

        // 失焦后下一帧立刻补同步到 chapter3.sks，并在切走前自动保存已生效的 chapter2.sks 到磁盘
        app.code_editor.focused = false;
        app.sync_editor_with_vm_location();
        assert_eq!(
            app.code_editor.current_rel_path(),
            Some("GameScript/labels/chapter3.sks"),
            "失焦后应立即补同步到已推进的 chapter3.sks"
        );
        assert_eq!(
            app.localization_panel.current_file_rel_path(),
            Some("GameScript/labels/chapter3.sks")
        );
        assert!(
            !app.code_editor
                .is_rel_path_dirty("GameScript/labels/chapter2.sks"),
            "切走后合法的 chapter2.sks 修改应已直接落盘保存，不应残留脏标记"
        );
        let ch2_disk = fs::read_to_string(labels_dir.join("chapter2.sks")).unwrap();
        assert_eq!(
            ch2_disk, chapter2_saved,
            "跨脚本切到下一节时，上一节 chapter2.sks 的修改必须已自动保存到磁盘"
        );

        // 3. 若当前脚本存在语法未完成的半成品（游戏内未生效），切走时不得写坏磁盘，应暂存内存草稿与 Undo 栈
        app.code_editor.focused = true;
        app.code_editor.goto_line(3);
        app.code_editor.on_key(AppKey::End, AppModifiers::default());
        app.code_editor
            .on_key(AppKey::Backspace, AppModifiers::default());
        let chapter3_broken_draft = app.code_editor.text();
        assert!(app.code_editor.is_dirty());
        assert!(app.open_script_in_editor("GameScript/labels/chapter2.sks", Some(3)));
        assert!(
            app.code_editor
                .is_rel_path_dirty("GameScript/labels/chapter3.sks"),
            "语法未完成的 chapter3.sks 不得落盘，应保留为内存草稿"
        );
        let ch3_disk = fs::read_to_string(labels_dir.join("chapter3.sks")).unwrap();
        assert!(
            ch3_disk.contains("\"第三章唯一句\""),
            "语法未完成时不得写坏 chapter3.sks 磁盘文件，实际:\n{ch3_disk}"
        );
        assert!(app.open_script_in_editor("GameScript/labels/chapter3.sks", Some(3)));
        assert!(app.code_editor.is_dirty());
        assert_eq!(app.code_editor.text(), chapter3_broken_draft);
        assert!(app.code_editor.can_undo());
        // 补齐闭合引号并切换离开，生效后自动落盘
        app.code_editor.goto_line(3);
        app.code_editor.on_key(AppKey::End, AppModifiers::default());
        app.code_editor.insert_text("\"");
        assert!(app.open_script_in_editor("GameScript/labels/chapter2.sks", Some(3)));
        assert!(
            !app.code_editor
                .is_rel_path_dirty("GameScript/labels/chapter3.sks"),
            "补齐语法后切走应自动生效并保存 chapter3.sks"
        );

        // 4. 菜单/工具栏单步推进应自动清焦点并同步跨脚本
        app.handle_custom_action("wb_exp_click", Some("file:GameScript/labels/start.sks"));
        assert!(
            !app.code_editor.focused,
            "点击左侧脚本列表不应强制锁定代码编辑器焦点"
        );
        app.code_editor.focused = true;
        app.dispatch_menu_action("run.step_advance");
        if app
            .game
            .as_ref()
            .unwrap()
            .vm
            .current_source_location()
            .map(|(f, _, _)| f)
            .as_deref()
            != Some("GameScript/labels/chapter2.sks")
        {
            app.code_editor.focused = true;
            app.dispatch_menu_action("run.step_advance");
        }
        assert_eq!(
            app.game
                .as_ref()
                .unwrap()
                .vm
                .current_source_location()
                .map(|(f, _, _)| f)
                .as_deref(),
            Some("GameScript/labels/chapter2.sks")
        );
        app.sync_editor_with_vm_location();
        assert_eq!(
            app.code_editor.current_rel_path(),
            Some("GameScript/labels/chapter2.sks"),
            "菜单单步推进跨脚本后右侧必须切换到 chapter2.sks"
        );

        let _ = fs::remove_dir_all(&tmp_ws);
    }
}
