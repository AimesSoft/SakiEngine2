//! 纯 Rust 跨平台窗口与事件循环宿主（`winit 0.30.13` + `wgpu 29.0.3` + 防变砖图形后端切换 + 剪贴板/文件框 + macOS 原生系统菜单栏）。
//! 游戏运行时（`saki_runtime`）与引擎启动器（`saki_launcher`）共享同一窗口宿主与渲染管线。

pub mod menu;
pub use menu::{
    APP_MENU_EXTRAS_TITLE, AppMenu, AppMenuBar, AppMenuEntry, AppMenuItemState, AppMenuShortcut,
    USES_NATIVE_SYSTEM_MENU_BAR, install_native_menu_bar, update_native_menu_states,
};

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
pub use winit::window::ResizeDirection;
use winit::window::{CursorIcon, Fullscreen, Icon, Window, WindowAttributes, WindowId};
use saki_renderer::{
    SakiRenderer, ViewportFit, detect_supported_backends, init_wgpu_device,
};
pub use saki_renderer::ViewportFit as AppViewportFit;
use saki_scene::{VIRTUAL_HEIGHT, VIRTUAL_WIDTH};
use saki_vm::GraphicsBackendChoice;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AppModifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub super_key: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppKey {
    Enter,
    Space,
    Escape,
    Backspace,
    Delete,
    Tab,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F5,
    F9,
    F11,
    F12,
    Control,
    Super,
    Char(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppResizeDirection {
    North,
    South,
    East,
    West,
    NorthEast,
    NorthWest,
    SouthEast,
    SouthWest,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AppAction {
    Quit,
    ForceQuit,
    SetFullscreen(bool),
    SetAspectRatio(String),
    SetKeepAspect(Option<f32>),
    SetTitle(String),
    SetCursorVisible(bool),
    DragWindow,
    DragResizeWindow(AppResizeDirection),
    MinimizeWindow,
    ToggleMaximizeWindow,
    RestartWithBackend {
        choice: GraphicsBackendChoice,
        settings_path: PathBuf,
    },
}

/// 防变砖图形后端偏好文件（`pending_backend` 试用保护：连续成功 1 帧才转正，崩溃自动回退）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendPreference {
    pub active_backend: GraphicsBackendChoice,
    pub pending_backend: Option<GraphicsBackendChoice>,
}

impl Default for BackendPreference {
    fn default() -> Self {
        Self {
            active_backend: GraphicsBackendChoice::Auto,
            pending_backend: None,
        }
    }
}

impl BackendPreference {
    pub fn load_for_startup(path: &Path) -> (Self, GraphicsBackendChoice) {
        let mut pref: Self = fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        // 如果存在 pending_backend，本次尝试该后端，并先立刻将其从磁盘清除——若本进程因驱动崩溃，下次自动回退 active_backend
        if let Some(trial) = pref.pending_backend.take() {
            let _ = pref.save(path);
            return (pref, trial);
        }
        let chosen = pref.active_backend;
        (pref, chosen)
    }

    pub fn promote_after_first_frame(&mut self, chosen: GraphicsBackendChoice, path: &Path) {
        self.active_backend = chosen;
        self.pending_backend = None;
        let _ = self.save(path);
    }

    pub fn stage_switch(path: &Path, next: GraphicsBackendChoice) -> Result<()> {
        let mut pref: Self = fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        pref.pending_backend = Some(next);
        pref.save(path)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }
}

/// 复制文本到系统剪贴板（优先 `arboard`，macOS 上同步兜底 `pbcopy` 保证必成功）。
pub fn copy_to_clipboard(text: &str) -> Result<()> {
    if let Ok(mut cb) = arboard::Clipboard::new() {
        if cb.set_text(text.to_string()).is_ok() {
            return Ok(());
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::io::Write;
        use std::process::{Command, Stdio};
        if let Ok(mut child) = Command::new("pbcopy").stdin(Stdio::piped()).spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
            return Ok(());
        }
    }
    Err(anyhow!("写入系统剪贴板失败"))
}

pub fn paste_from_clipboard() -> Option<String> {
    arboard::Clipboard::new().ok()?.get_text().ok()
}

pub fn pick_folder_dialog(title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_title(title).pick_folder()
}

pub fn open_in_os(target: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(target).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", target])
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(target).spawn();
    }
}

pub trait AppController {
    fn window_title(&self) -> String;
    fn initial_size(&self) -> (u32, u32) {
        (1280, 720)
    }
    /// 虚拟逻辑画布尺寸（用于物理像素与虚拟坐标互转及无边框缩放排除区计算），默认 `1280 × 720`。
    fn virtual_canvas_size(&self) -> (f32, f32) {
        (VIRTUAL_WIDTH, VIRTUAL_HEIGHT)
    }
    /// 非 16:9 窗口/全屏的画布适配模式（默认 `Cover` 严格等比裁切，零上下拉扯形变）。
    fn viewport_fit(&self) -> ViewportFit {
        ViewportFit::Cover
    }
    /// 是否启用无边框自绘窗口：
    /// - macOS：隐藏标题文字、透明标题栏并延展内容至全窗，直接挂载系统原生红黄绿三大键；
    /// - Windows / Linux：关闭系统装饰框，由应用在右上角紧贴自绘最小化/最大化/关闭三大键与拖拽区，并由宿主接管边缘缩放。
    fn borderless_chrome(&self) -> bool {
        false
    }
    /// 是否在全平台（包括 macOS）使用 `with_decorations(false)` 彻底去除原生系统标题栏与红黄绿按钮，
    /// 并启用全平台 8 方向边缘缩放命中检测（不影响仅 `borderless_chrome() == true` 的启动器行为）。
    fn true_borderless_chrome(&self) -> bool {
        false
    }
    /// 是否隐藏系统原生鼠标指针，交由应用层渲染自定义像素鼠标（支持运行时动态切换）。
    fn hide_system_cursor(&self) -> bool {
        false
    }
    /// 非全屏、非最大化窗口缩放时是否锁定纵横比（`width / height`，如 `16.0 / 9.0`）。
    fn keep_window_aspect(&self) -> Option<f32> {
        None
    }
    /// 处理系统关闭窗口请求（`WindowEvent::CloseRequested` 及 macOS `⌘Q` / 菜单退出）：
    /// 返回 `true` 立即退出；返回 `false` 拦截关闭请求（例如弹出游戏内退出确认框，后续再发 `AppAction::Quit` 或 `AppAction::ForceQuit` 退出）。
    fn on_close_requested(&mut self) -> bool {
        true
    }
    /// 返回虚拟坐标系下不触发无边框边缘缩放的顶栏按钮排除矩形 `[x, y, w, h]`。
    /// 默认保持启动器原有的右上角 `138 × 32` 控制键区域。
    fn borderless_resize_exclusion_rect(&self) -> Option<[f32; 4]> {
        let (vw, _vh) = self.virtual_canvas_size();
        Some([(vw - 138.0).max(0.0), 0.0, 138.0, 32.0])
    }
    /// 当无边框窗口检测到鼠标悬停在 8 个缩放边缘之一（或离开缩放边缘）时回调，
    /// 供应用层自定义像素鼠标同步切换四向缩放贴图。
    fn on_window_resized_edge_cursor(&mut self, _edge: Option<winit::window::ResizeDirection>) {}
    fn on_window_maximized_changed(&mut self, _maximized: bool) {}
    /// 当窗口 DPI 缩放因子初始化或变更时回调（供自定义无边框顶栏按物理 DPI 计算像素高度）。
    fn on_scale_factor_changed(&mut self, _scale_factor: f64) {}
    fn preferred_backend(&self) -> GraphicsBackendChoice {
        GraphicsBackendChoice::Auto
    }
    fn backend_settings_path(&self) -> Option<PathBuf> {
        None
    }
    fn on_ready(&mut self, active_backend_name: &str, renderer: &mut SakiRenderer);
    fn on_supported_backends(
        &mut self,
        _supported: &[GraphicsBackendChoice],
        _selected: GraphicsBackendChoice,
    ) {
    }
    fn wants_pointer_cursor(&self) -> bool {
        false
    }
    fn tick_and_render(
        &mut self,
        dt: f32,
        renderer: &mut SakiRenderer,
        target_view: &wgpu::TextureView,
        target_size: (u32, u32),
    );
    fn on_pointer_move(&mut self, vx: f32, vy: f32);
    fn on_pointer_down(&mut self, vx: f32, vy: f32, button: PointerButton);
    fn on_pointer_up(&mut self, vx: f32, vy: f32, button: PointerButton);
    fn on_scroll(&mut self, delta_y: f32);
    fn on_scroll_xy(&mut self, _delta_x: f32, delta_y: f32) {
        self.on_scroll(delta_y);
    }
    fn on_key(&mut self, key: AppKey, pressed: bool, modifiers: AppModifiers);
    fn on_modifiers_changed(&mut self, _modifiers: AppModifiers) {}
    fn on_focus_changed(&mut self, _focused: bool) {}
    fn on_text_commit(&mut self, text: &str);
    fn on_ime_preedit(&mut self, text: &str);
    fn take_app_actions(&mut self) -> Vec<AppAction>;
    /// 可选：声明应用左上角顶部菜单栏（macOS 自动注册到系统原生顶部 `NSMenu`；其他系统由窗口内自绘）。
    fn menu_bar(&self) -> Option<AppMenuBar> {
        None
    }
    /// 当用户点击原生系统菜单项或跨平台自绘菜单项时回调。
    fn on_menu_action(&mut self, _id: &str) {}
    /// 可选：提供窗口图标 `(width, height, rgba8)`（Windows 任务栏/标题栏与 Linux 窗口图标）。
    fn window_icon(&self) -> Option<(u32, u32, Vec<u8>)> {
        None
    }
    /// 可选：提供原始编码格式的应用图标字节（PNG/JPEG/ICNS/WebP），用于 macOS 运行时设置高清 Dock / Cmd+Tab 图标。
    fn app_icon_bytes(&self) -> Option<Vec<u8>> {
        None
    }
    /// 可选：提供应用唯一 ID（Linux Wayland `app_id` / X11 `WM_CLASS`）。
    fn app_id(&self) -> Option<String> {
        None
    }
}

struct WindowGpuState {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    renderer: SakiRenderer,
}

#[derive(Debug, Clone, Copy)]
struct ManualResizeState {
    dir: ResizeDirection,
    start_cursor_screen: (f64, f64),
    start_pos: (i32, i32),
    start_size: (u32, u32),
}

struct WinitRunner<C: AppController> {
    controller: C,
    gpu: Option<WindowGpuState>,
    modifiers: ModifiersState,
    cursor_virtual: [f32; 2],
    cursor_physical: (f32, f32),
    last_frame: Instant,
    promoted_backend: bool,
    tried_backend: GraphicsBackendChoice,
    target_aspect_ratio: Option<String>,
    pending_aspect_ratio_resize: bool,
    last_controller_hide_cursor: bool,
    effective_cursor_visible: bool,
    applied_cursor_visible: Option<bool>,
    cursor_inside_window: bool,
    window_focused: bool,
    last_resize_edge_cursor: Option<ResizeDirection>,
    keep_aspect: Option<f32>,
    last_controller_keep_aspect: Option<f32>,
    last_window_size: (u32, u32),
    last_aspect_enforced_size: Option<(u32, u32)>,
    last_aspect_request_at: Option<Instant>,
    aspect_enforce_streak: u8,
    pending_keep_aspect_enforce: bool,
    active_manual_resize: Option<ManualResizeState>,
}

impl<C: AppController> WinitRunner<C> {
    fn map_physical_to_virtual(&self, px: f64, py: f64) -> (f32, f32) {
        if let Some(gpu) = &self.gpu {
            let w = gpu.config.width.max(1);
            let h = gpu.config.height.max(1);
            gpu.renderer
                .physical_to_ui_virtual(w, h, px as f32, py as f32)
        } else {
            (0.0, 0.0)
        }
    }

    fn sync_cursor_visibility(&mut self) {
        let ctrl_hide = self.controller.hide_system_cursor();
        if ctrl_hide != self.last_controller_hide_cursor {
            self.last_controller_hide_cursor = ctrl_hide;
            self.effective_cursor_visible = !ctrl_hide;
        }
        self.apply_cursor_visibility();
    }

    fn apply_cursor_visibility(&mut self) {
        let should_show = if self.window_focused && self.cursor_inside_window {
            self.effective_cursor_visible
        } else {
            true
        };
        if self.applied_cursor_visible != Some(should_show) {
            if let Some(gpu) = &self.gpu {
                gpu.window.set_cursor_visible(should_show);
                self.applied_cursor_visible = Some(should_show);
            }
        }
    }

    fn notify_resize_edge_cursor(&mut self, edge: Option<ResizeDirection>) {
        if self.last_resize_edge_cursor != edge {
            self.last_resize_edge_cursor = edge;
            self.controller.on_window_resized_edge_cursor(edge);
        }
    }

    fn detect_borderless_resize_edge(
        &self,
        px: f32,
        py: f32,
        vx: f32,
        vy: f32,
    ) -> Option<ResizeDirection> {
        let gpu = self.gpu.as_ref()?;
        let true_borderless = self.controller.true_borderless_chrome();
        let chrome_active =
            true_borderless || (!cfg!(target_os = "macos") && self.controller.borderless_chrome());
        if !chrome_active || gpu.window.is_maximized() || gpu.window.fullscreen().is_some() {
            return None;
        }
        let edge_logical_px = if true_borderless { 8.0 } else { 5.0 };
        hit_borderless_resize_edge(
            px,
            py,
            gpu.config.width as f32,
            gpu.config.height as f32,
            vx,
            vy,
            gpu.window.scale_factor() as f32,
            edge_logical_px,
            self.controller.borderless_resize_exclusion_rect(),
        )
    }

    fn sync_keep_aspect_from_controller(&mut self) {
        let ctrl_aspect = sanitize_aspect(self.controller.keep_window_aspect());
        if ctrl_aspect != self.last_controller_keep_aspect {
            self.last_controller_keep_aspect = ctrl_aspect;
            self.keep_aspect = ctrl_aspect;
            self.last_aspect_enforced_size = None;
            self.aspect_enforce_streak = 0;
        }
    }

    fn enforce_keep_aspect(&mut self, cur_w: u32, cur_h: u32, prev_size: (u32, u32)) {
        self.sync_keep_aspect_from_controller();
        let Some(aspect) = self.keep_aspect else {
            return;
        };
        if self.active_manual_resize.is_some() || cur_w == 0 || cur_h == 0 {
            return;
        }
        let Some(gpu) = &self.gpu else {
            return;
        };
        if gpu.window.fullscreen().is_some() || gpu.window.is_maximized() {
            return;
        }
        let sf = gpu.window.scale_factor().max(1.0) as f32;
        let min_phys = ((800.0 * sf).round() as u32, (450.0 * sf).round() as u32);
        let max_phys = gpu
            .window
            .current_monitor()
            .map(|m| {
                let s = m.size();
                (s.width, s.height)
            });

        let Some((tw, th)) = compute_aspect_locked_size(
            cur_w, cur_h, prev_size, aspect, sf, min_phys, max_phys,
        ) else {
            self.aspect_enforce_streak = 0;
            self.last_aspect_enforced_size = None;
            return;
        };

        let now = Instant::now();
        if let Some(last_at) = self.last_aspect_request_at {
            let elapsed = now.duration_since(last_at);
            if self.last_aspect_enforced_size == Some((tw, th))
                && elapsed < Duration::from_millis(250)
            {
                return;
            }
            if elapsed < Duration::from_millis(180) {
                if self.aspect_enforce_streak >= 3 {
                    return;
                }
                self.aspect_enforce_streak = self.aspect_enforce_streak.saturating_add(1);
            } else {
                self.aspect_enforce_streak = 1;
            }
        } else {
            self.aspect_enforce_streak = 1;
        }

        self.last_aspect_enforced_size = Some((tw, th));
        self.last_aspect_request_at = Some(now);
        let _ = gpu.window.request_inner_size(PhysicalSize::new(tw, th));
    }

    fn begin_manual_resize(&mut self, dir: ResizeDirection) {
        let Some(gpu) = &self.gpu else {
            return;
        };
        let Ok(outer_pos) = gpu.window.outer_position() else {
            return;
        };
        let inner_size = gpu.window.inner_size();
        if inner_size.width == 0 || inner_size.height == 0 {
            return;
        }
        let (px, py) = self.cursor_physical;
        self.active_manual_resize = Some(ManualResizeState {
            dir,
            start_cursor_screen: (outer_pos.x as f64 + px as f64, outer_pos.y as f64 + py as f64),
            start_pos: (outer_pos.x, outer_pos.y),
            start_size: (inner_size.width, inner_size.height),
        });
        self.notify_resize_edge_cursor(Some(dir));
    }

    fn update_manual_resize(&mut self, local_px: f64, local_py: f64) {
        self.sync_keep_aspect_from_controller();
        let Some(state) = self.active_manual_resize else {
            return;
        };
        let Some(gpu) = &self.gpu else {
            return;
        };
        let Ok(cur_pos) = gpu.window.outer_position() else {
            return;
        };
        let cur_screen = (cur_pos.x as f64 + local_px, cur_pos.y as f64 + local_py);
        let sf = gpu.window.scale_factor().max(1.0);
        let min_w = (800.0 * sf).round();
        let min_h = (450.0 * sf).round();
        let (new_x, new_y, new_w, new_h) = compute_manual_resize_rect(
            state.dir,
            state.start_pos,
            state.start_size,
            cur_screen.0 - state.start_cursor_screen.0,
            cur_screen.1 - state.start_cursor_screen.1,
            (min_w, min_h),
            self.keep_aspect,
        );
        let cur_size = gpu.window.inner_size();
        if new_w != cur_size.width || new_h != cur_size.height {
            let _ = gpu.window.request_inner_size(PhysicalSize::new(new_w, new_h));
        }
        if new_x != cur_pos.x || new_y != cur_pos.y {
            gpu.window
                .set_outer_position(PhysicalPosition::new(new_x, new_y));
        }
    }

    fn handle_pending_quit_request(&mut self, event_loop: &ActiveEventLoop) -> bool {
        if menu::take_pending_quit_request() {
            if self.controller.on_close_requested() {
                event_loop.exit();
                return true;
            }
            self.process_actions(event_loop);
        }
        false
    }

    fn process_actions(&mut self, event_loop: &ActiveEventLoop) {
        let actions = self.controller.take_app_actions();
        for act in actions {
            match act {
                AppAction::Quit | AppAction::ForceQuit => event_loop.exit(),
                AppAction::SetFullscreen(fs) => {
                    if let Some(gpu) = &self.gpu {
                        gpu.window.set_fullscreen(if fs {
                            Some(Fullscreen::Borderless(None))
                        } else {
                            None
                        });
                        if fs {
                            self.active_manual_resize = None;
                            self.notify_resize_edge_cursor(None);
                        } else if self.pending_aspect_ratio_resize {
                            if let Some((w, h)) = self
                                .target_aspect_ratio
                                .as_deref()
                                .and_then(aspect_ratio_window_size)
                            {
                                let _ = gpu.window.request_inner_size(LogicalSize::new(w, h));
                            }
                            self.pending_aspect_ratio_resize = false;
                        } else if self.keep_aspect.is_some() {
                            self.pending_keep_aspect_enforce = true;
                        }
                    }
                }
                AppAction::SetAspectRatio(ratio) => {
                    if let Some((w, h)) = aspect_ratio_window_size(&ratio) {
                        self.target_aspect_ratio = Some(ratio);
                        if let Some(gpu) = &self.gpu {
                            if gpu.window.fullscreen().is_none() {
                                if gpu.window.is_maximized() {
                                    gpu.window.set_maximized(false);
                                    self.controller.on_window_maximized_changed(false);
                                }
                                let _ = gpu.window.request_inner_size(LogicalSize::new(w, h));
                                self.pending_aspect_ratio_resize = false;
                            } else {
                                self.pending_aspect_ratio_resize = true;
                            }
                        }
                    }
                }
                AppAction::SetKeepAspect(aspect) => {
                    let sanitized = sanitize_aspect(aspect);
                    self.keep_aspect = sanitized;
                    self.last_aspect_enforced_size = None;
                    self.aspect_enforce_streak = 0;
                    if sanitized.is_some() {
                        if let Some((w, h, windowed)) = self.gpu.as_ref().map(|gpu| {
                            (
                                gpu.config.width,
                                gpu.config.height,
                                gpu.window.fullscreen().is_none() && !gpu.window.is_maximized(),
                            )
                        }) {
                            if windowed {
                                self.enforce_keep_aspect(w, h, (w, h));
                            } else {
                                self.pending_keep_aspect_enforce = true;
                            }
                        }
                    } else {
                        self.pending_keep_aspect_enforce = false;
                    }
                }
                AppAction::SetTitle(title) => {
                    if let Some(gpu) = &self.gpu {
                        gpu.window.set_title(&title);
                    }
                }
                AppAction::SetCursorVisible(visible) => {
                    self.effective_cursor_visible = visible;
                    let should_show = if self.window_focused && self.cursor_inside_window {
                        visible
                    } else {
                        true
                    };
                    if let Some(gpu) = &self.gpu {
                        gpu.window.set_cursor_visible(should_show);
                        self.applied_cursor_visible = Some(should_show);
                    }
                }
                AppAction::DragWindow => {
                    if let Some(gpu) = &self.gpu {
                        let _ = gpu.window.drag_window();
                    }
                }
                AppAction::DragResizeWindow(dir) => {
                    let winit_dir = to_winit_resize_dir(dir);
                    let fallback = if let Some(gpu) = &self.gpu {
                        gpu.window.drag_resize_window(winit_dir).is_err()
                    } else {
                        false
                    };
                    if fallback {
                        self.begin_manual_resize(winit_dir);
                    }
                }
                AppAction::MinimizeWindow => {
                    if let Some(gpu) = &self.gpu {
                        gpu.window.set_minimized(true);
                    }
                }
                AppAction::ToggleMaximizeWindow => {
                    if let Some(gpu) = &self.gpu {
                        let next = !gpu.window.is_maximized();
                        gpu.window.set_maximized(next);
                        self.controller.on_window_maximized_changed(next);
                        if !next && self.keep_aspect.is_some() {
                            self.pending_keep_aspect_enforce = true;
                        }
                    }
                }
                AppAction::RestartWithBackend {
                    choice,
                    settings_path,
                } => {
                    let _ = BackendPreference::stage_switch(&settings_path, choice);
                    // 拉起新进程接管并无缝退出当前进程（类似 RDR2 切换 DX11/Vulkan）
                    if let Ok(exe) = std::env::current_exe() {
                        let args: Vec<String> = std::env::args().skip(1).collect();
                        let _ = std::process::Command::new(exe).args(args).spawn();
                    }
                    event_loop.exit();
                }
            }
        }
    }
}

impl<C: AppController> ApplicationHandler for WinitRunner<C> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gpu.is_some() {
            return;
        }
        let (iw, ih) = self.controller.initial_size();
        let true_borderless = self.controller.true_borderless_chrome();
        let borderless = self.controller.borderless_chrome();
        let mut attrs = WindowAttributes::default()
            .with_title(self.controller.window_title())
            .with_inner_size(LogicalSize::new(iw as f64, ih as f64))
            .with_min_inner_size(LogicalSize::new(800.0, 450.0));
        if let Some((w, h, rgba)) = self.controller.window_icon() {
            if let Ok(icon) = Icon::from_rgba(rgba, w, h) {
                attrs = attrs.with_window_icon(Some(icon));
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(app_id) = self.controller.app_id() {
            if !app_id.trim().is_empty() {
                use winit::platform::wayland::WindowAttributesExtWayland;
                use winit::platform::x11::WindowAttributesExtX11;
                attrs =
                    WindowAttributesExtWayland::with_name(attrs, app_id.clone(), app_id.clone());
                attrs = WindowAttributesExtX11::with_name(attrs, app_id.clone(), app_id);
            }
        }
        if true_borderless {
            attrs = attrs.with_decorations(false);
        } else if borderless {
            #[cfg(target_os = "macos")]
            {
                use winit::platform::macos::WindowAttributesExtMacOS;
                attrs = attrs
                    .with_titlebar_transparent(true)
                    .with_title_hidden(true)
                    .with_fullsize_content_view(true);
            }
            #[cfg(not(target_os = "macos"))]
            {
                attrs = attrs.with_decorations(false);
            }
        }
        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("create winit window"),
        );
        window.set_ime_allowed(true);

        let preferred = if let Some(path) = self.controller.backend_settings_path() {
            let (_, chosen) = BackendPreference::load_for_startup(&path);
            chosen
        } else {
            self.controller.preferred_backend()
        };
        self.tried_backend = preferred;

        let (instance, adapter, device, queue, backend_name) =
            init_wgpu_device(preferred).expect("init wgpu device");
        let surface = instance
            .create_surface(Arc::clone(&window))
            .expect("create wgpu surface");
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .unwrap_or(wgpu::TextureFormat::Bgra8Unorm);

        let phys = window.inner_size();
        let init_w = phys.width.max(1);
        let init_h = phys.height.max(1);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: init_w,
            height: init_h,
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode: caps
                .alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto),
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &config);

        let mut renderer =
            SakiRenderer::from_parts(instance, adapter, device, queue, backend_name.clone(), format)
                .expect("init saki renderer");
        let (init_vw, init_vh) = self.controller.virtual_canvas_size();
        renderer.set_virtual_canvas_size(init_vw, init_vh);
        renderer.set_viewport_fit(self.controller.viewport_fit());
        self.controller.on_scale_factor_changed(window.scale_factor());

        let supported = detect_supported_backends();
        self.controller.on_supported_backends(&supported, preferred);
        self.controller.on_ready(&backend_name, &mut renderer);
        renderer.set_viewport_fit(self.controller.viewport_fit());
        if let Some(bar) = self.controller.menu_bar() {
            install_native_menu_bar(&bar);
        } else {
            menu::install_macos_quit_interceptor();
        }
        #[cfg(target_os = "macos")]
        if let Some(icon_bytes) = self.controller.app_icon_bytes() {
            set_macos_application_icon(&icon_bytes);
        }

        let hide_cursor = self.controller.hide_system_cursor();
        self.last_controller_hide_cursor = hide_cursor;
        self.effective_cursor_visible = !hide_cursor;
        self.applied_cursor_visible = None;
        self.cursor_inside_window = true;
        self.window_focused = true;

        let initial_keep_aspect = sanitize_aspect(self.controller.keep_window_aspect());
        self.last_controller_keep_aspect = initial_keep_aspect;
        self.keep_aspect = initial_keep_aspect;
        self.last_window_size = (init_w, init_h);

        self.gpu = Some(WindowGpuState {
            window,
            surface,
            config,
            renderer,
        });
        self.last_frame = Instant::now();
        self.apply_cursor_visibility();
        self.process_actions(event_loop);
        self.enforce_keep_aspect(init_w, init_h, (init_w, init_h));
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                if self.controller.on_close_requested() {
                    event_loop.exit();
                } else {
                    self.process_actions(event_loop);
                }
            }
            WindowEvent::Resized(new_size) => {
                let mut clear_edge = false;
                if let Some(gpu) = self.gpu.as_mut() {
                    if new_size.width > 0 && new_size.height > 0 {
                        gpu.config.width = new_size.width;
                        gpu.config.height = new_size.height;
                        gpu.surface.configure(&gpu.renderer.device, &gpu.config);
                    }
                    gpu.renderer.set_viewport_fit(self.controller.viewport_fit());
                    let is_max = gpu.window.is_maximized();
                    clear_edge = is_max || gpu.window.fullscreen().is_some();
                    self.controller.on_scale_factor_changed(gpu.window.scale_factor());
                    self.controller.on_window_maximized_changed(is_max);
                }
                if clear_edge {
                    self.notify_resize_edge_cursor(None);
                }
                if new_size.width > 0 && new_size.height > 0 {
                    let prev = self.last_window_size;
                    self.last_window_size = (new_size.width, new_size.height);
                    self.enforce_keep_aspect(new_size.width, new_size.height, prev);
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.controller.on_scale_factor_changed(scale_factor);
            }
            WindowEvent::ModifiersChanged(m) => {
                self.modifiers = m.state();
                let mods = AppModifiers {
                    ctrl: self.modifiers.control_key(),
                    shift: self.modifiers.shift_key(),
                    alt: self.modifiers.alt_key(),
                    super_key: self.modifiers.super_key(),
                };
                self.controller.on_modifiers_changed(mods);
                self.process_actions(event_loop);
            }
            WindowEvent::Focused(focused) => {
                self.window_focused = focused;
                if !focused {
                    self.modifiers = ModifiersState::empty();
                    self.active_manual_resize = None;
                    self.notify_resize_edge_cursor(None);
                    self.controller.on_modifiers_changed(AppModifiers::default());
                }
                self.sync_cursor_visibility();
                self.controller.on_focus_changed(focused);
                self.process_actions(event_loop);
            }
            WindowEvent::CursorEntered { .. } => {
                self.cursor_inside_window = true;
                self.sync_cursor_visibility();
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_inside_window = false;
                if self.active_manual_resize.is_none() {
                    self.notify_resize_edge_cursor(None);
                }
                self.sync_cursor_visibility();
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_inside_window = true;
                self.cursor_physical = (position.x as f32, position.y as f32);
                if self.active_manual_resize.is_some() {
                    self.update_manual_resize(position.x, position.y);
                    self.sync_cursor_visibility();
                    return;
                }
                let (vx, vy) = self.map_physical_to_virtual(position.x, position.y);
                self.cursor_virtual = [vx, vy];
                self.controller.on_pointer_move(vx, vy);
                let edge_dir =
                    self.detect_borderless_resize_edge(position.x as f32, position.y as f32, vx, vy);
                self.notify_resize_edge_cursor(edge_dir);
                self.sync_cursor_visibility();
                if self.effective_cursor_visible {
                    if let Some(gpu) = &self.gpu {
                        let icon = edge_dir.map(resize_dir_cursor).unwrap_or_else(|| {
                            if self.controller.wants_pointer_cursor() {
                                CursorIcon::Pointer
                            } else {
                                CursorIcon::Default
                            }
                        });
                        gpu.window.set_cursor(icon);
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let btn = match button {
                    MouseButton::Left => PointerButton::Left,
                    MouseButton::Right => PointerButton::Right,
                    MouseButton::Middle => PointerButton::Middle,
                    _ => return,
                };
                if btn == PointerButton::Left
                    && state == ElementState::Released
                    && self.active_manual_resize.is_some()
                {
                    self.active_manual_resize = None;
                    let (px, py) = self.cursor_physical;
                    let [vx, vy] = self.cursor_virtual;
                    let edge_dir = self.detect_borderless_resize_edge(px, py, vx, vy);
                    self.notify_resize_edge_cursor(edge_dir);
                    return;
                }
                if btn == PointerButton::Left && state == ElementState::Pressed {
                    let (px, py) = self.cursor_physical;
                    let [vx, vy] = self.cursor_virtual;
                    if let Some(dir) = self.detect_borderless_resize_edge(px, py, vx, vy) {
                        let fallback = if let Some(gpu) = &self.gpu {
                            gpu.window.drag_resize_window(dir).is_err()
                        } else {
                            false
                        };
                        if fallback {
                            self.begin_manual_resize(dir);
                        }
                        return;
                    }
                }
                let [vx, vy] = self.cursor_virtual;
                match state {
                    ElementState::Pressed => self.controller.on_pointer_down(vx, vy, btn),
                    ElementState::Released => self.controller.on_pointer_up(vx, vy, btn),
                }
                self.process_actions(event_loop);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (mut dx, mut dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    MouseScrollDelta::PixelDelta(p) => ((p.x as f32) / 36.0, (p.y as f32) / 36.0),
                };
                // Shift + 垂直滚轮转为横向滚动，兼容无横向滚轮的普通鼠标
                if self.modifiers.shift_key() && dx.abs() < 0.001 && dy.abs() > 0.001 {
                    dx = dy;
                    dy = 0.0;
                }
                self.controller.on_scroll_xy(dx, dy);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let pressed = event.state == ElementState::Pressed;
                let mods = AppModifiers {
                    ctrl: self.modifiers.control_key(),
                    shift: self.modifiers.shift_key(),
                    alt: self.modifiers.alt_key(),
                    super_key: self.modifiers.super_key(),
                };
                let mapped = match &event.logical_key {
                    Key::Named(NamedKey::Enter) => Some(AppKey::Enter),
                    Key::Named(NamedKey::Space) => Some(AppKey::Space),
                    Key::Named(NamedKey::Escape) => Some(AppKey::Escape),
                    Key::Named(NamedKey::Backspace) => Some(AppKey::Backspace),
                    Key::Named(NamedKey::Delete) => Some(AppKey::Delete),
                    Key::Named(NamedKey::Tab) => Some(AppKey::Tab),
                    Key::Named(NamedKey::ArrowUp) => Some(AppKey::Up),
                    Key::Named(NamedKey::ArrowDown) => Some(AppKey::Down),
                    Key::Named(NamedKey::ArrowLeft) => Some(AppKey::Left),
                    Key::Named(NamedKey::ArrowRight) => Some(AppKey::Right),
                    Key::Named(NamedKey::Home) => Some(AppKey::Home),
                    Key::Named(NamedKey::End) => Some(AppKey::End),
                    Key::Named(NamedKey::PageUp) => Some(AppKey::PageUp),
                    Key::Named(NamedKey::PageDown) => Some(AppKey::PageDown),
                    Key::Named(NamedKey::F5) => Some(AppKey::F5),
                    Key::Named(NamedKey::F9) => Some(AppKey::F9),
                    Key::Named(NamedKey::F11) => Some(AppKey::F11),
                    Key::Named(NamedKey::F12) => Some(AppKey::F12),
                    Key::Named(NamedKey::Control) => Some(AppKey::Control),
                    Key::Named(NamedKey::Super) => Some(AppKey::Super),
                    Key::Character(s) => Some(AppKey::Char(s.to_string())),
                    _ => None,
                };
                if let Some(k) = mapped {
                    self.controller.on_key(k, pressed, mods);
                }
                if pressed && !mods.ctrl && !mods.super_key && !mods.alt {
                    if let Some(txt) = &event.text {
                        let clean: String = txt.chars().filter(|c| !c.is_control()).collect();
                        if !clean.is_empty() {
                            self.controller.on_text_commit(&clean);
                        }
                    }
                }
                self.process_actions(event_loop);
            }
            WindowEvent::Ime(ime) => match ime {
                Ime::Preedit(s, _) => self.controller.on_ime_preedit(&s),
                Ime::Commit(s) => self.controller.on_text_commit(&s),
                _ => {}
            },
            WindowEvent::RedrawRequested => {
                if self.handle_pending_quit_request(event_loop) {
                    return;
                }
                for menu_id in menu::drain_pending_menu_actions() {
                    self.controller.on_menu_action(&menu_id);
                }
                let now = Instant::now();
                let dt = now
                    .duration_since(self.last_frame)
                    .as_secs_f32()
                    .clamp(0.001, 0.05);
                self.last_frame = now;

                if let Some(gpu) = self.gpu.as_mut() {
                    match gpu.surface.get_current_texture() {
                        wgpu::CurrentSurfaceTexture::Success(frame)
                        | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                            let view = frame
                                .texture
                                .create_view(&wgpu::TextureViewDescriptor::default());
                            gpu.renderer.set_viewport_fit(self.controller.viewport_fit());
                            self.controller.tick_and_render(
                                dt,
                                &mut gpu.renderer,
                                &view,
                                (gpu.config.width, gpu.config.height),
                            );
                            frame.present();

                            if !self.promoted_backend {
                                self.promoted_backend = true;
                                if let Some(path) = self.controller.backend_settings_path() {
                                    let mut pref = BackendPreference::default();
                                    pref.promote_after_first_frame(self.tried_backend, &path);
                                }
                            }
                        }
                        wgpu::CurrentSurfaceTexture::Lost
                        | wgpu::CurrentSurfaceTexture::Outdated => {
                            gpu.surface.configure(&gpu.renderer.device, &gpu.config);
                        }
                        _ => {}
                    }
                }
                self.sync_cursor_visibility();
                self.sync_keep_aspect_from_controller();
                if self.pending_keep_aspect_enforce {
                    if let Some((w, h, ready)) = self.gpu.as_ref().map(|gpu| {
                        (
                            gpu.config.width,
                            gpu.config.height,
                            gpu.window.fullscreen().is_none() && !gpu.window.is_maximized(),
                        )
                    }) {
                        if ready {
                            self.pending_keep_aspect_enforce = false;
                            self.enforce_keep_aspect(w, h, (w, h));
                        }
                    }
                }
                self.process_actions(event_loop);
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.handle_pending_quit_request(event_loop) {
            return;
        }
        let menu_acts = menu::drain_pending_menu_actions();
        if !menu_acts.is_empty() {
            for menu_id in menu_acts {
                self.controller.on_menu_action(&menu_id);
            }
            self.process_actions(event_loop);
        }
        if let Some(gpu) = &self.gpu {
            gpu.window.request_redraw();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(16),
        ));
    }
}

fn sanitize_aspect(aspect: Option<f32>) -> Option<f32> {
    aspect.filter(|a| a.is_finite() && *a > 0.05 && *a < 20.0)
}

#[cfg(test)]
fn physical_to_virtual_with_canvas(
    px: f32,
    py: f32,
    target_w: f32,
    target_h: f32,
    virtual_w: f32,
    virtual_h: f32,
    fit: ViewportFit,
) -> (f32, f32) {
    let tw = target_w.max(1.0);
    let th = target_h.max(1.0);
    let vw = virtual_w.max(1.0);
    let vh = virtual_h.max(1.0);
    match fit {
        ViewportFit::Cover => {
            let s = (tw / vw).max(th / vh);
            let off_x = (tw - vw * s) * 0.5;
            let off_y = (th - vh * s) * 0.5;
            ((px - off_x) / s, (py - off_y) / s)
        }
        ViewportFit::Contain => {
            let s = (tw / vw).min(th / vh);
            let off_x = (tw - vw * s) * 0.5;
            let off_y = (th - vh * s) * 0.5;
            ((px - off_x) / s, (py - off_y) / s)
        }
        ViewportFit::Stretch => (px * vw / tw, py * vh / th),
    }
}

fn compute_aspect_locked_size(
    cur_w: u32,
    cur_h: u32,
    prev_size: (u32, u32),
    aspect: f32,
    scale_factor: f32,
    min_phys: (u32, u32),
    max_phys: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    if cur_w == 0 || cur_h == 0 || !aspect.is_finite() || aspect <= 0.05 {
        return None;
    }
    let tol = 2.0_f32.max(scale_factor.ceil());
    let expected_w = (cur_h as f32 * aspect).round();
    let expected_h = (cur_w as f32 / aspect).round();
    if (cur_w as f32 - expected_w).abs() <= tol || (cur_h as f32 - expected_h).abs() <= tol {
        return None;
    }

    let dw = (cur_w as f32 - prev_size.0 as f32).abs();
    let dh = (cur_h as f32 - prev_size.1 as f32).abs();
    let (mut tw, mut th) = if dh > dw + 1.0 {
        ((cur_h as f32 * aspect).round(), cur_h as f32)
    } else {
        (cur_w as f32, (cur_w as f32 / aspect).round())
    };

    let min_w = min_phys.0.max(1) as f32;
    let min_h = min_phys.1.max(1) as f32;
    if tw < min_w {
        tw = min_w;
        th = (tw / aspect).round();
    }
    if th < min_h {
        th = min_h;
        tw = (th * aspect).round();
    }

    if let Some((max_w_u, max_h_u)) = max_phys {
        let max_w = max_w_u as f32;
        let max_h = max_h_u as f32;
        if max_w >= min_w && max_h >= min_h {
            if tw > max_w {
                tw = max_w;
                th = (tw / aspect).round();
            }
            if th > max_h {
                th = max_h;
                tw = (th * aspect).round();
            }
        }
    }

    let out_w = tw.round().max(1.0) as u32;
    let out_h = th.round().max(1.0) as u32;
    if out_w == cur_w && out_h == cur_h {
        None
    } else {
        Some((out_w, out_h))
    }
}

fn compute_manual_resize_rect(
    dir: ResizeDirection,
    start_pos: (i32, i32),
    start_size: (u32, u32),
    dx: f64,
    dy: f64,
    min_size: (f64, f64),
    keep_aspect: Option<f32>,
) -> (i32, i32, u32, u32) {
    let start_w = start_size.0.max(1) as f64;
    let start_h = start_size.1.max(1) as f64;
    let min_w = min_size.0.max(1.0);
    let min_h = min_size.1.max(1.0);

    let has_west = matches!(
        dir,
        ResizeDirection::West | ResizeDirection::NorthWest | ResizeDirection::SouthWest
    );
    let has_east = matches!(
        dir,
        ResizeDirection::East | ResizeDirection::NorthEast | ResizeDirection::SouthEast
    );
    let has_north = matches!(
        dir,
        ResizeDirection::North | ResizeDirection::NorthWest | ResizeDirection::NorthEast
    );
    let has_south = matches!(
        dir,
        ResizeDirection::South | ResizeDirection::SouthWest | ResizeDirection::SouthEast
    );

    let raw_w = if has_east {
        start_w + dx
    } else if has_west {
        start_w - dx
    } else {
        start_w
    };
    let raw_h = if has_south {
        start_h + dy
    } else if has_north {
        start_h - dy
    } else {
        start_h
    };

    let (mut new_w, mut new_h) = if let Some(aspect) = sanitize_aspect(keep_aspect) {
        let a = aspect as f64;
        let horiz = has_west || has_east;
        let vert = has_north || has_south;
        let (mut w, mut h) = if horiz && !vert {
            let w = raw_w.max(min_w);
            (w, (w / a).round())
        } else if vert && !horiz {
            let h = raw_h.max(min_h);
            ((h * a).round(), h)
        } else {
            let rel_w = (raw_w - start_w).abs() / start_w;
            let rel_h = (raw_h - start_h).abs() / start_h;
            if rel_w >= rel_h {
                let w = raw_w.max(min_w);
                (w, (w / a).round())
            } else {
                let h = raw_h.max(min_h);
                ((h * a).round(), h)
            }
        };
        if w < min_w {
            w = min_w;
            h = (w / a).round();
        }
        if h < min_h {
            h = min_h;
            w = (h * a).round();
        }
        (w, h)
    } else {
        (raw_w.max(min_w), raw_h.max(min_h))
    };

    new_w = new_w.round().max(1.0);
    new_h = new_h.round().max(1.0);

    let new_x = if has_west {
        start_pos.0 + (start_w - new_w).round() as i32
    } else {
        start_pos.0
    };
    let new_y = if has_north {
        start_pos.1 + (start_h - new_h).round() as i32
    } else {
        start_pos.1
    };

    (new_x, new_y, new_w as u32, new_h as u32)
}

fn to_winit_resize_dir(dir: AppResizeDirection) -> ResizeDirection {
    match dir {
        AppResizeDirection::North => ResizeDirection::North,
        AppResizeDirection::South => ResizeDirection::South,
        AppResizeDirection::East => ResizeDirection::East,
        AppResizeDirection::West => ResizeDirection::West,
        AppResizeDirection::NorthEast => ResizeDirection::NorthEast,
        AppResizeDirection::NorthWest => ResizeDirection::NorthWest,
        AppResizeDirection::SouthEast => ResizeDirection::SouthEast,
        AppResizeDirection::SouthWest => ResizeDirection::SouthWest,
    }
}

fn hit_borderless_resize_edge(
    px: f32,
    py: f32,
    w: f32,
    h: f32,
    vx: f32,
    vy: f32,
    scale_factor: f32,
    edge_logical_px: f32,
    exclusion_rect: Option<[f32; 4]>,
) -> Option<ResizeDirection> {
    if let Some([ex, ey, ew, eh]) = exclusion_rect {
        if ew > 0.0 && eh > 0.0 && vx >= ex && vx <= ex + ew && vy >= ey && vy <= ey + eh {
            return None;
        }
    }
    let sf = scale_factor.max(1.0);
    let m = (edge_logical_px * sf).max(edge_logical_px);
    let left = px < m;
    let right = px > w - m;
    let top = py < m;
    let bottom = py > h - m;
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(ResizeDirection::NorthWest),
        (_, true, true, _) => Some(ResizeDirection::NorthEast),
        (true, _, _, true) => Some(ResizeDirection::SouthWest),
        (_, true, _, true) => Some(ResizeDirection::SouthEast),
        (true, _, _, _) => Some(ResizeDirection::West),
        (_, true, _, _) => Some(ResizeDirection::East),
        (_, _, true, _) => Some(ResizeDirection::North),
        (_, _, _, true) => Some(ResizeDirection::South),
        _ => None,
    }
}

fn resize_dir_cursor(dir: ResizeDirection) -> CursorIcon {
    match dir {
        ResizeDirection::North | ResizeDirection::South => CursorIcon::NsResize,
        ResizeDirection::East | ResizeDirection::West => CursorIcon::EwResize,
        ResizeDirection::NorthEast | ResizeDirection::SouthWest => CursorIcon::NeswResize,
        ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::NwseResize,
    }
}

fn aspect_ratio_window_size(ratio: &str) -> Option<(f64, f64)> {
    match ratio.trim() {
        "16:9" => Some((1280.0, 720.0)),
        "16:10" => Some((1280.0, 800.0)),
        "5:4" => Some((1000.0, 800.0)),
        _ => None,
    }
}

pub fn run_app<C: AppController>(controller: C) -> Result<()> {
    let event_loop = EventLoop::new()?;
    let mut runner = WinitRunner {
        controller,
        gpu: None,
        modifiers: ModifiersState::empty(),
        cursor_virtual: [0.0, 0.0],
        cursor_physical: (0.0, 0.0),
        last_frame: Instant::now(),
        promoted_backend: false,
        tried_backend: GraphicsBackendChoice::Auto,
        target_aspect_ratio: None,
        pending_aspect_ratio_resize: false,
        last_controller_hide_cursor: false,
        effective_cursor_visible: true,
        applied_cursor_visible: None,
        cursor_inside_window: true,
        window_focused: true,
        last_resize_edge_cursor: None,
        keep_aspect: None,
        last_controller_keep_aspect: None,
        last_window_size: (0, 0),
        last_aspect_enforced_size: None,
        last_aspect_request_at: None,
        aspect_enforce_streak: 0,
        pending_keep_aspect_enforce: false,
        active_manual_resize: None,
    };
    event_loop.run_app(&mut runner)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn set_macos_application_icon(bytes: &[u8]) -> bool {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let data = NSData::with_bytes(bytes);
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        return false;
    };
    let app = NSApplication::sharedApplication(mtm);
    unsafe {
        app.setApplicationIconImage(Some(&image));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use saki_renderer::ViewportTransform;

    #[test]
    fn physical_to_virtual_matches_viewport_transform_for_default_canvas() {
        for fit in [ViewportFit::Cover, ViewportFit::Contain, ViewportFit::Stretch] {
            let vt = ViewportTransform::compute(1600.0, 900.0, fit);
            let expected = vt.physical_to_virtual(400.0, 225.0);
            let actual = physical_to_virtual_with_canvas(
                400.0,
                225.0,
                1600.0,
                900.0,
                VIRTUAL_WIDTH,
                VIRTUAL_HEIGHT,
                fit,
            );
            assert!((expected.0 - actual.0).abs() < 1e-4);
            assert!((expected.1 - actual.1).abs() < 1e-4);
        }
    }

    #[test]
    fn physical_to_virtual_supports_custom_1920x1080_canvas() {
        // 1:1 匹配
        let (vx, vy) = physical_to_virtual_with_canvas(
            960.0,
            540.0,
            1920.0,
            1080.0,
            1920.0,
            1080.0,
            ViewportFit::Contain,
        );
        assert!((vx - 960.0).abs() < 1e-4);
        assert!((vy - 540.0).abs() < 1e-4);

        // 2x Retina 居中 Contain（2560x1440 窗口，16:9 与 1920x1080 等比）
        let (vx2, vy2) = physical_to_virtual_with_canvas(
            2560.0,
            1440.0,
            2560.0,
            1440.0,
            1920.0,
            1080.0,
            ViewportFit::Contain,
        );
        assert!((vx2 - 1920.0).abs() < 1e-4);
        assert!((vy2 - 1080.0).abs() < 1e-4);
    }

    #[test]
    fn borderless_resize_edges_and_exclusion_rect() {
        let default_excl = Some([1280.0 - 138.0, 0.0, 138.0, 32.0]);
        // 8 个边角
        assert_eq!(
            hit_borderless_resize_edge(2.0, 2.0, 1280.0, 720.0, 2.0, 2.0, 1.0, 8.0, default_excl),
            Some(ResizeDirection::NorthWest)
        );
        assert_eq!(
            hit_borderless_resize_edge(
                2.0,
                718.0,
                1280.0,
                720.0,
                2.0,
                718.0,
                1.0,
                8.0,
                default_excl
            ),
            Some(ResizeDirection::SouthWest)
        );
        assert_eq!(
            hit_borderless_resize_edge(
                1278.0,
                718.0,
                1280.0,
                720.0,
                1278.0,
                718.0,
                1.0,
                8.0,
                default_excl
            ),
            Some(ResizeDirection::SouthEast)
        );
        assert_eq!(
            hit_borderless_resize_edge(
                640.0,
                2.0,
                1280.0,
                720.0,
                640.0,
                2.0,
                1.0,
                8.0,
                default_excl
            ),
            Some(ResizeDirection::North)
        );
        assert_eq!(
            hit_borderless_resize_edge(
                640.0,
                718.0,
                1280.0,
                720.0,
                640.0,
                718.0,
                1.0,
                8.0,
                default_excl
            ),
            Some(ResizeDirection::South)
        );
        assert_eq!(
            hit_borderless_resize_edge(
                2.0,
                360.0,
                1280.0,
                720.0,
                2.0,
                360.0,
                1.0,
                8.0,
                default_excl
            ),
            Some(ResizeDirection::West)
        );
        assert_eq!(
            hit_borderless_resize_edge(
                1278.0,
                360.0,
                1280.0,
                720.0,
                1278.0,
                360.0,
                1.0,
                8.0,
                default_excl
            ),
            Some(ResizeDirection::East)
        );
        // 右上角按钮排除区不触发缩放
        assert_eq!(
            hit_borderless_resize_edge(
                1276.0,
                2.0,
                1280.0,
                720.0,
                1276.0,
                2.0,
                1.0,
                8.0,
                default_excl
            ),
            None
        );
        // 无排除区时右上角触发 NorthEast
        assert_eq!(
            hit_borderless_resize_edge(1276.0, 2.0, 1280.0, 720.0, 1276.0, 2.0, 1.0, 8.0, None),
            Some(ResizeDirection::NorthEast)
        );
        // 内部区域不触发
        assert_eq!(
            hit_borderless_resize_edge(
                640.0,
                360.0,
                1280.0,
                720.0,
                640.0,
                360.0,
                1.0,
                8.0,
                default_excl
            ),
            None
        );
    }

    #[test]
    fn aspect_lock_respects_tolerance_and_prevents_recursion() {
        let aspect = 16.0 / 9.0;
        // 精确比例与 2px 容差内不触发二次调整
        assert_eq!(
            compute_aspect_locked_size(1280, 720, (1280, 720), aspect, 1.0, (800, 450), None),
            None
        );
        assert_eq!(
            compute_aspect_locked_size(1282, 720, (1280, 720), aspect, 1.0, (800, 450), None),
            None
        );

        // 宽度被拖大时，保持宽度按比例调整高度
        let resized =
            compute_aspect_locked_size(1440, 720, (1280, 720), aspect, 1.0, (800, 450), None);
        assert_eq!(resized, Some((1440, 810)));
        // 调整后的尺寸再次进入 Resized 回调时不再触发（防止无限递归）
        assert_eq!(
            compute_aspect_locked_size(1440, 810, (1440, 720), aspect, 1.0, (800, 450), None),
            None
        );

        // 高度被拖大时，保持高度按比例调整宽度
        let resized_h =
            compute_aspect_locked_size(1280, 900, (1280, 720), aspect, 1.0, (800, 450), None);
        assert_eq!(resized_h, Some((1600, 900)));
    }

    #[test]
    fn manual_resize_preserves_anchors_and_aspect() {
        // West 边缘向左拖 160px，保持右边缘不动
        let (x, y, w, h) = compute_manual_resize_rect(
            ResizeDirection::West,
            (200, 100),
            (1280, 720),
            -160.0,
            0.0,
            (800.0, 450.0),
            Some(16.0 / 9.0),
        );
        assert_eq!(w, 1440);
        assert_eq!(h, 810);
        assert_eq!(x + w as i32, 200 + 1280);
        assert_eq!(y, 100);

        // NorthWest 向上拖，保持右下角不动
        let (x2, y2, w2, h2) = compute_manual_resize_rect(
            ResizeDirection::NorthWest,
            (200, 200),
            (1280, 720),
            0.0,
            -90.0,
            (800.0, 450.0),
            Some(16.0 / 9.0),
        );
        assert_eq!(h2, 810);
        assert_eq!(w2, 1440);
        assert_eq!(x2 + w2 as i32, 200 + 1280);
        assert_eq!(y2 + h2 as i32, 200 + 720);
    }
}
