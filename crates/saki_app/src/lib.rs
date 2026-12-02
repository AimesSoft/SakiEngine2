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
use winit::event::{
    DeviceEvent, DeviceId, ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent,
};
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
    /// 当 OS 真实窗口全屏状态初始化或发生变更（含用户通过系统绿灯或快捷键退出/进入全屏）时回调。
    fn on_window_fullscreen_changed(&mut self, _fullscreen: bool) {}
    /// 当窗口 DPI 缩放因子初始化或变更时回调（供自定义无边框顶栏按物理 DPI 计算像素高度）。
    fn on_scale_factor_changed(&mut self, _scale_factor: f64) {}
    /// 目标帧率上限（`0` = 不限帧 / 跑满显示器刷新率；正整数 = 目标 FPS 上限，如 `10 / 20 / 30 / 60 / 120 / 240`）。
    fn frame_rate_limit(&self) -> u32 {
        0
    }
    /// 当窗口系统遮挡状态变更（`WindowEvent::Occluded`）时回调，供应用层同步降载或恢复。
    fn on_occluded_changed(&mut self, _occluded: bool) {}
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
    supported_present_modes: Vec<wgpu::PresentMode>,
    renderer: SakiRenderer,
}

impl WindowGpuState {
    fn sync_present_mode(&mut self, frame_rate_limit: u32, monitor_hz: u32) -> wgpu::PresentMode {
        let desired =
            select_present_mode(frame_rate_limit, monitor_hz, &self.supported_present_modes);
        if self.config.present_mode != desired {
            self.config.present_mode = desired;
            self.surface.configure(&self.renderer.device, &self.config);
        }
        desired
    }
}

#[derive(Debug, Clone, Copy)]
struct ManualResizeState {
    dir: ResizeDirection,
    start_cursor_screen: (f64, f64),
    start_pos: (i32, i32),
    start_size: (u32, u32),
}

const FULLSCREEN_TRANSITION_GUARD: Duration = Duration::from_millis(900);
const SIM_DT_MIN_SECS: f32 = 0.0001;
const SIM_DT_MAX_SECS: f32 = 0.15;
const OCCLUDED_IDLE_POLL_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FramePacingMode {
    /// 窗口被系统遮挡：停止主动重绘，低频轮询系统事件。
    OccludedIdle,
    /// 硬件 VSync 直接定拍（`limit == 0` 或 `limit` 贴近显示器刷新率）。
    NativeVsync,
    /// 非 VSync 解锁全速直跑（仅当非 VSync 且未设软件上限）。
    UncappedPoll,
    /// 软件高精度定拍（含可选 VSync 相位提前量）。
    SoftwarePaced {
        interval: Duration,
        vsync_lead: Duration,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FramePacerDecision {
    request_redraw: bool,
    control_flow: ControlFlow,
}

struct WinitRunner<C: AppController> {
    controller: C,
    gpu: Option<WindowGpuState>,
    modifiers: ModifiersState,
    cursor_virtual: [f32; 2],
    cursor_physical: (f32, f32),
    last_frame: Instant,
    window_occluded: bool,
    last_frame_rate_limit: u32,
    next_frame_deadline: Option<Instant>,
    force_redraw_now: bool,
    promoted_backend: bool,
    tried_backend: GraphicsBackendChoice,
    target_aspect_ratio: Option<String>,
    pending_aspect_ratio_resize: bool,
    last_controller_hide_cursor: bool,
    effective_cursor_visible: bool,
    applied_cursor_visible: Option<bool>,
    cursor_inside_window: bool,
    window_focused: bool,
    left_mouse_pressed: bool,
    window_maximized: bool,
    saved_normal_window_rect: Option<(PhysicalPosition<i32>, PhysicalSize<u32>)>,
    macos_maximized_size: Option<(u32, u32)>,
    last_window_fullscreen: Option<bool>,
    fullscreen_transition_until: Option<Instant>,
    last_resize_edge_cursor: Option<ResizeDirection>,
    keep_aspect: Option<f32>,
    aspect_override: Option<f32>,
    last_controller_keep_aspect: Option<f32>,
    last_window_size: (u32, u32),
    last_aspect_enforced_size: Option<(u32, u32)>,
    last_aspect_request_at: Option<Instant>,
    aspect_enforce_streak: u8,
    pending_keep_aspect_enforce: bool,
    active_manual_resize: Option<ManualResizeState>,
}

impl<C: AppController> WinitRunner<C> {
    fn is_macos_true_borderless(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.controller.true_borderless_chrome()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn is_effectively_fullscreen(&self) -> bool {
        self.gpu.as_ref().is_some_and(|gpu| {
            gpu.window.fullscreen().is_some()
                || (self.last_window_fullscreen == Some(true)
                    && self.fullscreen_transition_until.is_some())
        })
    }

    fn current_content_top_inset_px(&self) -> f32 {
        if self.is_effectively_fullscreen() {
            return 0.0;
        }
        let Some(gpu) = &self.gpu else {
            return 0.0;
        };
        let inset = gpu.renderer.content_top_inset_px();
        if inset.is_finite() && inset > 0.0 {
            inset
        } else {
            0.0
        }
    }

    fn toggle_macos_borderless_maximize(&mut self) {
        self.sync_keep_aspect_from_controller();
        let top_inset_px = self.current_content_top_inset_px();
        let Some(window) = self.gpu.as_ref().map(|gpu| Arc::clone(&gpu.window)) else {
            return;
        };
        if window.fullscreen().is_some() {
            return;
        }
        if !self.window_maximized {
            if let Ok(pos) = window.outer_position() {
                let size = window.inner_size();
                if size.width > 0 && size.height > 0 {
                    self.saved_normal_window_rect = Some((pos, size));
                }
            }
            let Some((work_origin, work_size)) = borderless_visible_work_area(&window) else {
                return;
            };
            let (target_pos, target_size) = compute_maximized_window_rect(
                work_origin,
                work_size,
                self.keep_aspect,
                top_inset_px,
            );
            self.window_maximized = true;
            self.macos_maximized_size = Some((target_size.width, target_size.height));
            self.active_manual_resize = None;
            // macOS 上 winit 的 set_outer_position 依赖当前 window.frame().size 翻转 Y 轴，
            // 必须先调整尺寸再设置左上角位置，全程零 setStyleMask: 调用。
            let _ = window.request_inner_size(target_size);
            window.set_outer_position(target_pos);
            self.notify_resize_edge_cursor(None);
            self.controller.on_window_maximized_changed(true);
        } else {
            self.window_maximized = false;
            self.macos_maximized_size = None;
            if let Some((saved_pos, saved_size)) = self.saved_normal_window_rect.take() {
                let _ = window.request_inner_size(saved_size);
                window.set_outer_position(saved_pos);
            } else {
                let (iw, ih) = self.controller.initial_size();
                let _ = window.request_inner_size(LogicalSize::new(iw as f64, ih as f64));
            }
            self.controller.on_window_maximized_changed(false);
            if self.keep_aspect.is_some() {
                self.pending_keep_aspect_enforce = true;
            }
        }
    }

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

    fn sync_window_fullscreen_state(&mut self) {
        let Some(actual) = self.gpu.as_ref().map(|gpu| gpu.window.fullscreen().is_some()) else {
            return;
        };
        if let Some(changed) = resolve_fullscreen_sync(
            &mut self.last_window_fullscreen,
            &mut self.fullscreen_transition_until,
            actual,
            Instant::now(),
        ) {
            self.controller.on_window_fullscreen_changed(changed);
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
        if !chrome_active || self.window_maximized || gpu.window.fullscreen().is_some() {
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
        let changed = match (ctrl_aspect, self.last_controller_keep_aspect) {
            (None, None) => false,
            (Some(a), Some(b)) => (a - b).abs() > 1e-4,
            _ => true,
        };
        if changed {
            let prev = self.last_controller_keep_aspect;
            self.last_controller_keep_aspect = ctrl_aspect;
            self.keep_aspect = match ctrl_aspect {
                None => None,
                Some(a) => {
                    if prev.is_some() {
                        self.aspect_override = Some(a);
                        Some(a)
                    } else {
                        self.aspect_override.or(Some(a))
                    }
                }
            };
            self.last_aspect_enforced_size = None;
            self.aspect_enforce_streak = 0;
        }
    }

    fn apply_target_aspect_ratio_resize(&mut self) {
        let Some(target_aspect) = self
            .target_aspect_ratio
            .as_deref()
            .and_then(parse_aspect_ratio_value)
        else {
            self.pending_aspect_ratio_resize = false;
            return;
        };
        if self.is_effectively_fullscreen() {
            self.pending_aspect_ratio_resize = true;
            return;
        }
        let macos_true_borderless = self.is_macos_true_borderless();
        let top_inset_px = self.current_content_top_inset_px();
        let Some(window) = self.gpu.as_ref().map(|gpu| Arc::clone(&gpu.window)) else {
            return;
        };

        let mut saved_normal = None;
        if self.window_maximized {
            if macos_true_borderless {
                self.window_maximized = false;
                self.macos_maximized_size = None;
                saved_normal = self.saved_normal_window_rect.take();
            } else {
                window.set_maximized(false);
                self.window_maximized = false;
            }
            self.controller.on_window_maximized_changed(false);
        }

        let (base_pos, base_size) = if let Some((pos, size)) = saved_normal {
            ((pos.x, pos.y), (size.width, size.height))
        } else {
            let pos = window.outer_position().unwrap_or(PhysicalPosition::new(0, 0));
            let size = window.inner_size();
            ((pos.x, pos.y), (size.width, size.height))
        };
        let sf = window.scale_factor().max(1.0) as f32;
        let min_phys = ((800.0 * sf).round() as u32, (450.0 * sf).round() as u32);
        let visible_work_area = borderless_visible_work_area(&window);

        if let Some(((new_x, new_y), (new_w, new_h))) = compute_aspect_ratio_preset_rect(
            base_pos,
            base_size,
            target_aspect,
            top_inset_px,
            min_phys,
            visible_work_area,
        ) {
            self.last_aspect_enforced_size = Some((new_w, new_h));
            self.last_aspect_request_at = Some(Instant::now());
            self.aspect_enforce_streak = 0;
            let _ = window.request_inner_size(PhysicalSize::new(new_w, new_h));
            window.set_outer_position(PhysicalPosition::new(new_x, new_y));
        }
        self.pending_aspect_ratio_resize = false;
    }

    fn enforce_keep_aspect(&mut self, cur_w: u32, cur_h: u32, prev_size: (u32, u32)) {
        self.sync_keep_aspect_from_controller();
        let Some(aspect) = self.keep_aspect else {
            return;
        };
        if self.active_manual_resize.is_some() || cur_w == 0 || cur_h == 0 {
            return;
        }
        if self.is_effectively_fullscreen() || self.window_maximized {
            return;
        }
        let top_inset_px = self.current_content_top_inset_px();
        let Some(gpu) = &self.gpu else {
            return;
        };
        let sf = gpu.window.scale_factor().max(1.0) as f32;
        let min_phys = ((800.0 * sf).round() as u32, (450.0 * sf).round() as u32);
        let max_phys = borderless_visible_work_area(&gpu.window)
            .map(|(_, s)| s)
            .or_else(|| {
                gpu.window.current_monitor().map(|m| {
                    let s = m.size();
                    (s.width, s.height)
                })
            });

        let Some((tw, th)) = compute_aspect_locked_size(
            cur_w,
            cur_h,
            prev_size,
            aspect,
            top_inset_px,
            sf,
            min_phys,
            max_phys,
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
        let top_inset_px = self.current_content_top_inset_px() as f64;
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
            top_inset_px,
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
                        self.last_window_fullscreen = Some(fs);
                        self.fullscreen_transition_until =
                            Some(Instant::now() + FULLSCREEN_TRANSITION_GUARD);
                        gpu.window.set_fullscreen(if fs {
                            Some(Fullscreen::Borderless(None))
                        } else {
                            None
                        });
                        if fs {
                            self.active_manual_resize = None;
                            self.notify_resize_edge_cursor(None);
                        } else if self.pending_aspect_ratio_resize {
                            // 等待退出全屏完成后按真实窗口内容区高度与顶栏扣除应用目标比例
                            if gpu.window.fullscreen().is_none() {
                                self.apply_target_aspect_ratio_resize();
                            }
                        } else if self.keep_aspect.is_some() {
                            self.pending_keep_aspect_enforce = true;
                        }
                    }
                }
                AppAction::SetAspectRatio(ratio) => {
                    if let Some(target_aspect) = parse_aspect_ratio_value(&ratio) {
                        self.target_aspect_ratio = Some(ratio);
                        self.aspect_override = Some(target_aspect);
                        self.sync_keep_aspect_from_controller();
                        if self.keep_aspect.is_some() {
                            self.keep_aspect = Some(target_aspect);
                            self.last_aspect_enforced_size = None;
                            self.aspect_enforce_streak = 0;
                        }
                        if self.is_effectively_fullscreen() {
                            self.pending_aspect_ratio_resize = true;
                        } else {
                            self.apply_target_aspect_ratio_resize();
                        }
                    }
                }
                AppAction::SetKeepAspect(aspect) => {
                    let sanitized = sanitize_aspect(aspect);
                    self.keep_aspect = match sanitized {
                        None => None,
                        Some(a) => {
                            if self
                                .last_controller_keep_aspect
                                .is_some_and(|prev| (a - prev).abs() > 1e-4)
                            {
                                self.aspect_override = Some(a);
                                Some(a)
                            } else {
                                self.aspect_override.or(Some(a))
                            }
                        }
                    };
                    self.last_controller_keep_aspect = sanitized;
                    self.last_aspect_enforced_size = None;
                    self.aspect_enforce_streak = 0;
                    if self.keep_aspect.is_some() {
                        let windowed = !self.is_effectively_fullscreen() && !self.window_maximized;
                        if let Some((w, h)) =
                            self.gpu.as_ref().map(|gpu| (gpu.config.width, gpu.config.height))
                        {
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
                    let dragged = self
                        .gpu
                        .as_ref()
                        .is_some_and(|gpu| gpu.window.drag_window().is_ok());
                    // macOS performWindowDragWithEvent: 模态循环会吞掉 LeftMouseUp，返回后立即释放左键状态避免黏手
                    if dragged && self.left_mouse_pressed {
                        self.left_mouse_pressed = false;
                        let [vx, vy] = self.cursor_virtual;
                        self.controller.on_pointer_up(vx, vy, PointerButton::Left);
                        if let Some(gpu) = &self.gpu {
                            gpu.window.request_redraw();
                        }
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
                    if self.is_macos_true_borderless() {
                        self.toggle_macos_borderless_maximize();
                    } else if let Some(gpu) = &self.gpu {
                        let next = !gpu.window.is_maximized();
                        self.window_maximized = next;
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
            attrs = attrs.with_decorations(false).with_transparent(true);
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
        let supported_present_modes = caps.present_modes.clone();

        let phys = window.inner_size();
        let init_w = phys.width.max(1);
        let init_h = phys.height.max(1);
        let mut config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: init_w,
            height: init_h,
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode: select_alpha_mode(&caps.alpha_modes, true_borderless),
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

        let initial_limit = self.controller.frame_rate_limit();
        let initial_hz = monitor_refresh_rate_hz(&window);
        let initial_present_mode =
            select_present_mode(initial_limit, initial_hz, &supported_present_modes);
        if config.present_mode != initial_present_mode {
            config.present_mode = initial_present_mode;
            surface.configure(&renderer.device, &config);
        }

        let hide_cursor = self.controller.hide_system_cursor();
        self.last_controller_hide_cursor = hide_cursor;
        self.effective_cursor_visible = !hide_cursor;
        self.applied_cursor_visible = None;
        self.cursor_inside_window = true;
        self.window_focused = true;
        self.window_occluded = false;
        self.last_frame_rate_limit = initial_limit;
        self.next_frame_deadline = None;
        self.force_redraw_now = true;

        let initial_keep_aspect = sanitize_aspect(self.controller.keep_window_aspect());
        self.last_controller_keep_aspect = initial_keep_aspect;
        self.keep_aspect = initial_keep_aspect;
        self.last_window_size = (init_w, init_h);
        self.window_maximized = if self.is_macos_true_borderless() {
            false
        } else {
            window.is_maximized()
        };
        self.saved_normal_window_rect = None;
        self.macos_maximized_size = None;

        self.gpu = Some(WindowGpuState {
            window,
            surface,
            config,
            supported_present_modes,
            renderer,
        });
        self.last_frame = Instant::now();
        self.apply_cursor_visibility();
        self.process_actions(event_loop);
        self.sync_window_fullscreen_state();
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
                let macos_true_borderless = self.is_macos_true_borderless();
                let mut clear_edge = false;
                let mut notify_maximized: Option<bool> = None;
                if let Some(gpu) = self.gpu.as_mut() {
                    if new_size.width > 0 && new_size.height > 0 {
                        gpu.config.width = new_size.width;
                        gpu.config.height = new_size.height;
                        gpu.surface.configure(&gpu.renderer.device, &gpu.config);
                    }
                    gpu.renderer.set_viewport_fit(self.controller.viewport_fit());
                    let is_fullscreen = gpu.window.fullscreen().is_some()
                        || (self.last_window_fullscreen == Some(true)
                            && self.fullscreen_transition_until.is_some());
                    self.controller.on_scale_factor_changed(gpu.window.scale_factor());
                    if !macos_true_borderless {
                        let is_max = gpu.window.is_maximized();
                        self.window_maximized = is_max;
                        notify_maximized = Some(is_max);
                    } else if !is_fullscreen
                        && should_exit_cached_maximize(
                            self.window_maximized,
                            self.active_manual_resize.is_some(),
                            self.macos_maximized_size,
                            (new_size.width, new_size.height),
                        )
                    {
                        self.window_maximized = false;
                        self.macos_maximized_size = None;
                        notify_maximized = Some(false);
                    }
                    clear_edge = self.window_maximized || is_fullscreen;
                }
                if let Some(is_max) = notify_maximized {
                    self.controller.on_window_maximized_changed(is_max);
                }
                if clear_edge {
                    self.notify_resize_edge_cursor(None);
                }
                self.sync_window_fullscreen_state();
                if new_size.width > 0 && new_size.height > 0 {
                    let prev = self.last_window_size;
                    self.last_window_size = (new_size.width, new_size.height);
                    self.force_redraw_now = true;
                    self.enforce_keep_aspect(new_size.width, new_size.height, prev);
                }
            }
            WindowEvent::Occluded(occluded) => {
                self.window_occluded = occluded;
                self.controller.on_occluded_changed(occluded);
                if occluded {
                    self.next_frame_deadline = None;
                } else {
                    self.last_frame = Instant::now();
                    self.next_frame_deadline = None;
                    self.force_redraw_now = true;
                    if let Some(gpu) = &self.gpu {
                        gpu.window.request_redraw();
                    }
                }
                self.process_actions(event_loop);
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
                if focused {
                    if self.window_occluded || self.next_frame_deadline.is_none() {
                        self.last_frame = Instant::now();
                        self.next_frame_deadline = None;
                        self.force_redraw_now = true;
                        if let Some(gpu) = &self.gpu {
                            gpu.window.request_redraw();
                        }
                    }
                } else {
                    self.modifiers = ModifiersState::empty();
                    self.active_manual_resize = None;
                    self.notify_resize_edge_cursor(None);
                    self.controller.on_modifiers_changed(AppModifiers::default());
                    if self.left_mouse_pressed {
                        self.left_mouse_pressed = false;
                        let [vx, vy] = self.cursor_virtual;
                        self.controller.on_pointer_up(vx, vy, PointerButton::Left);
                        if let Some(gpu) = &self.gpu {
                            gpu.window.request_redraw();
                        }
                    }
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
                let inside = self.gpu.as_ref().is_none_or(|gpu| {
                    position.x >= 0.0
                        && position.y >= 0.0
                        && position.x < gpu.config.width as f64
                        && position.y < gpu.config.height as f64
                });
                self.cursor_inside_window = inside;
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
                    self.left_mouse_pressed = false;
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
                if btn == PointerButton::Left {
                    self.left_mouse_pressed = state == ElementState::Pressed;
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
                self.sync_window_fullscreen_state();
                let now = Instant::now();
                let dt = clamp_sim_dt(now.duration_since(self.last_frame));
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
                            self.force_redraw_now = true;
                            gpu.window.request_redraw();
                        }
                        _ => {}
                    }
                }
                self.sync_cursor_visibility();
                self.sync_keep_aspect_from_controller();
                if self.pending_aspect_ratio_resize && !self.is_effectively_fullscreen() {
                    self.apply_target_aspect_ratio_resize();
                } else if self.pending_keep_aspect_enforce {
                    let ready = !self.is_effectively_fullscreen() && !self.window_maximized;
                    if let Some((w, h)) =
                        self.gpu.as_ref().map(|gpu| (gpu.config.width, gpu.config.height))
                    {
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

    fn device_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if let DeviceEvent::Button {
            button,
            state: ElementState::Released,
        } = event
        {
            #[cfg(target_os = "macos")]
            if button != 0 {
                return;
            }
            #[cfg(not(target_os = "macos"))]
            let _ = button;
            if !self.cursor_inside_window || !self.window_focused {
                let mut need_redraw = false;
                if self.active_manual_resize.is_some() {
                    self.active_manual_resize = None;
                    self.notify_resize_edge_cursor(None);
                    need_redraw = true;
                }
                if self.left_mouse_pressed {
                    self.left_mouse_pressed = false;
                    let [vx, vy] = self.cursor_virtual;
                    self.controller.on_pointer_up(vx, vy, PointerButton::Left);
                    self.process_actions(event_loop);
                    need_redraw = true;
                }
                if need_redraw {
                    if let Some(gpu) = &self.gpu {
                        gpu.window.request_redraw();
                    }
                }
            }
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
            self.force_redraw_now = true;
        }

        let limit = self.controller.frame_rate_limit();
        if limit != self.last_frame_rate_limit {
            self.last_frame_rate_limit = limit;
            self.next_frame_deadline = None;
            self.force_redraw_now = true;
        }

        if let Some(gpu) = self.gpu.as_mut() {
            let monitor_hz = monitor_refresh_rate_hz(&gpu.window);
            let present_mode = gpu.sync_present_mode(limit, monitor_hz);
            let mode =
                resolve_frame_pacing_mode(self.window_occluded, limit, monitor_hz, present_mode);
            let decision = step_frame_pacer(
                mode,
                Instant::now(),
                &mut self.next_frame_deadline,
                &mut self.force_redraw_now,
            );
            if decision.request_redraw {
                gpu.window.request_redraw();
            }
            event_loop.set_control_flow(decision.control_flow);
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

fn clamp_sim_dt(elapsed: Duration) -> f32 {
    elapsed.as_secs_f32().clamp(SIM_DT_MIN_SECS, SIM_DT_MAX_SECS)
}

fn millihertz_to_hz(millihertz: u32) -> u32 {
    let hz = (millihertz as f64 / 1000.0).round() as u32;
    if hz >= 24 { hz } else { 60 }
}

fn monitor_refresh_rate_hz(window: &Window) -> u32 {
    window
        .current_monitor()
        .and_then(|m| m.refresh_rate_millihertz())
        .map(millihertz_to_hz)
        .unwrap_or(60)
}

fn select_alpha_mode(
    supported: &[wgpu::CompositeAlphaMode],
    transparent: bool,
) -> wgpu::CompositeAlphaMode {
    if transparent {
        for candidate in [
            wgpu::CompositeAlphaMode::PreMultiplied,
            wgpu::CompositeAlphaMode::PostMultiplied,
            wgpu::CompositeAlphaMode::Inherit,
        ] {
            if supported.contains(&candidate) {
                return candidate;
            }
        }
    }
    supported
        .first()
        .copied()
        .unwrap_or(wgpu::CompositeAlphaMode::Auto)
}

fn select_present_mode(
    frame_rate_limit: u32,
    monitor_hz: u32,
    supported: &[wgpu::PresentMode],
) -> wgpu::PresentMode {
    let hz = monitor_hz.max(1);
    if frame_rate_limit == 0 || frame_rate_limit <= hz.saturating_add(1) {
        return wgpu::PresentMode::AutoVsync;
    }
    for candidate in [
        wgpu::PresentMode::Mailbox,
        wgpu::PresentMode::Immediate,
        wgpu::PresentMode::AutoNoVsync,
        wgpu::PresentMode::Fifo,
    ] {
        if supported.contains(&candidate) {
            return candidate;
        }
    }
    wgpu::PresentMode::Fifo
}

fn compute_vsync_lead(monitor_hz: u32) -> Duration {
    let hz = monitor_hz.max(1) as f64;
    let quarter_period = Duration::from_secs_f64(1.0 / hz) * 25 / 100;
    quarter_period.min(Duration::from_millis(3))
}

fn resolve_frame_pacing_mode(
    occluded: bool,
    frame_rate_limit: u32,
    monitor_hz: u32,
    present_mode: wgpu::PresentMode,
) -> FramePacingMode {
    if occluded {
        return FramePacingMode::OccludedIdle;
    }
    let hz = monitor_hz.max(1);
    let is_vsync = matches!(
        present_mode,
        wgpu::PresentMode::AutoVsync
            | wgpu::PresentMode::Fifo
            | wgpu::PresentMode::FifoRelaxed
    );
    if frame_rate_limit == 0 {
        return if is_vsync {
            FramePacingMode::NativeVsync
        } else {
            FramePacingMode::UncappedPoll
        };
    }
    if is_vsync && frame_rate_limit.abs_diff(hz) <= 1 {
        return FramePacingMode::NativeVsync;
    }
    if is_vsync && frame_rate_limit > hz.saturating_add(1) {
        return FramePacingMode::NativeVsync;
    }
    let interval = Duration::from_secs_f64(1.0 / frame_rate_limit as f64);
    let vsync_lead = if is_vsync && frame_rate_limit < hz {
        compute_vsync_lead(hz)
    } else {
        Duration::ZERO
    };
    FramePacingMode::SoftwarePaced {
        interval,
        vsync_lead,
    }
}

#[inline]
fn wait_short_tail_if_windows(now: Instant, wake_at: Instant) -> Instant {
    #[cfg(target_os = "windows")]
    {
        if let Some(remaining) = wake_at.checked_duration_since(now) {
            if remaining <= Duration::from_millis(2) {
                while Instant::now() < wake_at {
                    std::hint::spin_loop();
                    std::thread::yield_now();
                }
                return Instant::now();
            }
        }
    }
    let _ = wake_at;
    now
}

fn step_frame_pacer(
    mode: FramePacingMode,
    now: Instant,
    next_deadline: &mut Option<Instant>,
    force_redraw_now: &mut bool,
) -> FramePacerDecision {
    match mode {
        FramePacingMode::OccludedIdle => {
            *next_deadline = None;
            *force_redraw_now = false;
            FramePacerDecision {
                request_redraw: false,
                control_flow: ControlFlow::WaitUntil(now + OCCLUDED_IDLE_POLL_INTERVAL),
            }
        }
        FramePacingMode::NativeVsync => {
            *next_deadline = None;
            *force_redraw_now = false;
            FramePacerDecision {
                request_redraw: true,
                control_flow: ControlFlow::Wait,
            }
        }
        FramePacingMode::UncappedPoll => {
            *next_deadline = None;
            *force_redraw_now = false;
            FramePacerDecision {
                request_redraw: true,
                control_flow: ControlFlow::Poll,
            }
        }
        FramePacingMode::SoftwarePaced {
            interval,
            vsync_lead,
        } => {
            if *force_redraw_now {
                *force_redraw_now = false;
                let next = now + interval;
                *next_deadline = Some(next);
                let next_wake = next.checked_sub(vsync_lead).unwrap_or(next);
                return FramePacerDecision {
                    request_redraw: true,
                    control_flow: ControlFlow::WaitUntil(next_wake),
                };
            }
            let Some(deadline) = *next_deadline else {
                let next = now + interval;
                *next_deadline = Some(next);
                let next_wake = next.checked_sub(vsync_lead).unwrap_or(next);
                return FramePacerDecision {
                    request_redraw: true,
                    control_flow: ControlFlow::WaitUntil(next_wake),
                };
            };
            let wake_at = deadline.checked_sub(vsync_lead).unwrap_or(deadline);
            let now = wait_short_tail_if_windows(now, wake_at);
            if now >= wake_at {
                let mut next = deadline + interval;
                let next_wake = next.checked_sub(vsync_lead).unwrap_or(next);
                if next <= now || next_wake <= now {
                    next = now + interval;
                }
                *next_deadline = Some(next);
                let wake_after = next.checked_sub(vsync_lead).unwrap_or(next);
                FramePacerDecision {
                    request_redraw: true,
                    control_flow: ControlFlow::WaitUntil(wake_after),
                }
            } else {
                FramePacerDecision {
                    request_redraw: false,
                    control_flow: ControlFlow::WaitUntil(wake_at),
                }
            }
        }
    }
}

/// 计算真实 OS 全屏状态与缓存值之间的同步结论，并维护主动切换后的过渡保护窗。
/// 返回 `Some(actual)` 表示需要向控制器派发 `on_window_fullscreen_changed(actual)`。
fn resolve_fullscreen_sync(
    last_fullscreen: &mut Option<bool>,
    transition_until: &mut Option<Instant>,
    actual: bool,
    now: Instant,
) -> Option<bool> {
    if let Some(until) = *transition_until {
        if *last_fullscreen == Some(actual) {
            *transition_until = None;
            return None;
        }
        if now < until {
            return None;
        }
        *transition_until = None;
    }
    if *last_fullscreen != Some(actual) {
        *last_fullscreen = Some(actual);
        return Some(actual);
    }
    None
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

fn sanitize_top_inset(top_inset_px: f32, total_h: f32) -> f32 {
    if !top_inset_px.is_finite() || top_inset_px <= 0.0 || total_h <= 1.0 {
        return 0.0;
    }
    top_inset_px.clamp(0.0, (total_h - 1.0).max(0.0))
}

#[allow(clippy::too_many_arguments)]
fn compute_aspect_locked_size(
    cur_w: u32,
    cur_h: u32,
    prev_size: (u32, u32),
    aspect: f32,
    top_inset_px: f32,
    scale_factor: f32,
    min_phys: (u32, u32),
    max_phys: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    if cur_w == 0 || cur_h == 0 || !aspect.is_finite() || aspect <= 0.05 {
        return None;
    }
    let inset = sanitize_top_inset(top_inset_px, cur_h as f32);
    let cur_content_h = (cur_h as f32 - inset).max(1.0);
    let tol = 2.0_f32.max(scale_factor.ceil());
    let expected_w = (cur_content_h * aspect).round();
    let expected_total_h = (cur_w as f32 / aspect + inset).round();
    if (cur_w as f32 - expected_w).abs() <= tol || (cur_h as f32 - expected_total_h).abs() <= tol {
        return None;
    }

    let dw = (cur_w as f32 - prev_size.0 as f32).abs();
    let dh = (cur_h as f32 - prev_size.1 as f32).abs();
    let (mut tw, mut th) = if dh > dw + 1.0 {
        ((cur_content_h * aspect).round(), cur_h as f32)
    } else {
        (cur_w as f32, (cur_w as f32 / aspect + inset).round())
    };

    let min_w = min_phys.0.max(1) as f32;
    let min_h = min_phys.1.max(1) as f32;
    if tw < min_w {
        tw = min_w;
        th = (tw / aspect + inset).round();
    }
    if th < min_h {
        th = min_h;
        let ch = (th - sanitize_top_inset(inset, th)).max(1.0);
        tw = (ch * aspect).round();
    }

    if let Some((max_w_u, max_h_u)) = max_phys {
        let max_w = max_w_u as f32;
        let max_h = max_h_u as f32;
        if max_w >= min_w && max_h >= min_h {
            if tw > max_w {
                tw = max_w;
                th = (tw / aspect + inset).round();
            }
            if th > max_h {
                th = max_h;
                let ch = (th - sanitize_top_inset(inset, th)).max(1.0);
                tw = (ch * aspect).round().min(max_w);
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

/// 切换画面比例预设时，优先保持当前游戏内容区高度（扣除顶栏高度 `top_inset_px`）并按 `target_aspect`
/// 调整宽度；若超出当前显示器可见工作区，则按内容区比例等比缩小并在可见区居中。
fn compute_aspect_ratio_preset_rect(
    cur_pos: (i32, i32),
    cur_size: (u32, u32),
    target_aspect: f32,
    top_inset_px: f32,
    min_phys: (u32, u32),
    visible_work_area: Option<((i32, i32), (u32, u32))>,
) -> Option<((i32, i32), (u32, u32))> {
    let aspect = sanitize_aspect(Some(target_aspect))?;
    if cur_size.0 == 0 || cur_size.1 == 0 {
        return None;
    }
    let inset = sanitize_top_inset(top_inset_px, cur_size.1 as f32);
    let content_h = (cur_size.1 as f32 - inset).max(1.0);
    let mut tw = (content_h * aspect).round();
    let mut th = cur_size.1 as f32;

    let min_w = min_phys.0.max(1) as f32;
    let min_h = min_phys.1.max(1) as f32;
    if tw < min_w {
        tw = min_w;
        th = (tw / aspect + inset).round();
    }
    if th < min_h {
        th = min_h;
        let ch = (th - sanitize_top_inset(inset, th)).max(1.0);
        tw = (ch * aspect).round();
    }

    if let Some(((wx, wy), (ww, wh))) = visible_work_area {
        let max_w = ww.max(1) as f32;
        let max_h = wh.max(1) as f32;
        let overflowed = tw > max_w + 0.5 || th > max_h + 0.5;
        if overflowed {
            let safe_inset = sanitize_top_inset(inset, max_h);
            let max_content_h = (max_h - safe_inset).max(1.0);
            if tw > max_w {
                tw = max_w;
                th = (tw / aspect + safe_inset).round();
            }
            if th > max_h {
                th = max_h;
                tw = (max_content_h * aspect).round().min(max_w);
            }
            let out_w = tw.round().max(1.0) as u32;
            let out_h = th.round().max(1.0) as u32;
            let out_x = wx + ((ww.saturating_sub(out_w)) / 2) as i32;
            let out_y = wy + ((wh.saturating_sub(out_h)) / 2) as i32;
            return Some(((out_x, out_y), (out_w, out_h)));
        }

        let out_w = tw.round().max(1.0) as u32;
        let out_h = th.round().max(1.0) as u32;
        let centered_x = cur_pos.0 + (cur_size.0 as i32 - out_w as i32) / 2;
        let centered_y = cur_pos.1 + (cur_size.1 as i32 - out_h as i32) / 2;
        let out_x = centered_x.clamp(wx, wx + ww.saturating_sub(out_w) as i32);
        let out_y = centered_y.clamp(wy, wy + wh.saturating_sub(out_h) as i32);
        return Some(((out_x, out_y), (out_w, out_h)));
    }

    let out_w = tw.round().max(1.0) as u32;
    let out_h = th.round().max(1.0) as u32;
    let out_x = cur_pos.0 + (cur_size.0 as i32 - out_w as i32) / 2;
    let out_y = cur_pos.1 + (cur_size.1 as i32 - out_h as i32) / 2;
    Some(((out_x, out_y), (out_w, out_h)))
}

#[allow(clippy::too_many_arguments)]
fn compute_manual_resize_rect(
    dir: ResizeDirection,
    start_pos: (i32, i32),
    start_size: (u32, u32),
    dx: f64,
    dy: f64,
    min_size: (f64, f64),
    keep_aspect: Option<f32>,
    top_inset_px: f64,
) -> (i32, i32, u32, u32) {
    let start_w = start_size.0.max(1) as f64;
    let start_h = start_size.1.max(1) as f64;
    let min_w = min_size.0.max(1.0);
    let min_h = min_size.1.max(1.0);
    let inset = if top_inset_px.is_finite() && top_inset_px > 0.0 {
        top_inset_px.clamp(0.0, (start_h - 1.0).max(0.0))
    } else {
        0.0
    };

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
        let start_content_h = (start_h - inset).max(1.0);
        let min_content_h = (min_h - inset).max(1.0);
        let raw_content_h = (raw_h - inset).max(1.0);
        let (mut w, mut h) = if horiz && !vert {
            let w = raw_w.max(min_w);
            (w, (w / a + inset).round())
        } else if vert && !horiz {
            let ch = raw_content_h.max(min_content_h);
            ((ch * a).round(), (ch + inset).round())
        } else {
            let rel_w = (raw_w - start_w).abs() / start_w;
            let rel_h = (raw_content_h - start_content_h).abs() / start_content_h;
            if rel_w >= rel_h {
                let w = raw_w.max(min_w);
                (w, (w / a + inset).round())
            } else {
                let ch = raw_content_h.max(min_content_h);
                ((ch * a).round(), (ch + inset).round())
            }
        };
        if w < min_w {
            w = min_w;
            h = (w / a + inset).round();
        }
        if h < min_h {
            h = min_h;
            w = ((h - inset).max(1.0) * a).round();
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

fn parse_aspect_ratio_value(ratio: &str) -> Option<f32> {
    let trimmed = ratio.trim();
    if let Some((w_str, h_str)) = trimmed.split_once(':') {
        let w: f32 = w_str.trim().parse().ok()?;
        let h: f32 = h_str.trim().parse().ok()?;
        if w > 0.0 && h > 0.0 {
            return sanitize_aspect(Some(w / h));
        }
    }
    None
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
        window_occluded: false,
        last_frame_rate_limit: 0,
        next_frame_deadline: None,
        force_redraw_now: false,
        promoted_backend: false,
        tried_backend: GraphicsBackendChoice::Auto,
        target_aspect_ratio: None,
        pending_aspect_ratio_resize: false,
        last_controller_hide_cursor: false,
        effective_cursor_visible: true,
        applied_cursor_visible: None,
        cursor_inside_window: true,
        window_focused: true,
        left_mouse_pressed: false,
        window_maximized: false,
        saved_normal_window_rect: None,
        macos_maximized_size: None,
        last_window_fullscreen: None,
        fullscreen_transition_until: None,
        last_resize_edge_cursor: None,
        keep_aspect: None,
        aspect_override: None,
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

fn compute_maximized_window_rect(
    work_origin: (i32, i32),
    work_size: (u32, u32),
    keep_aspect: Option<f32>,
    top_inset_px: f32,
) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    let work_w = work_size.0.max(1);
    let work_h = work_size.1.max(1);
    let (w, h) = if let Some(aspect) = sanitize_aspect(keep_aspect) {
        let a = aspect as f64;
        let ww = work_w as f64;
        let wh = work_h as f64;
        let inset = sanitize_top_inset(top_inset_px, work_h as f32) as f64;
        let max_content_h = (wh - inset).max(1.0);
        if ww / max_content_h > a {
            let fit_w = (max_content_h * a).round().clamp(1.0, ww) as u32;
            (fit_w, work_h)
        } else {
            let fit_h = (ww / a + inset).round().clamp(1.0, wh) as u32;
            (work_w, fit_h)
        }
    } else {
        (work_w, work_h)
    };
    let x = work_origin.0 + ((work_w.saturating_sub(w)) / 2) as i32;
    let y = work_origin.1 + ((work_h.saturating_sub(h)) / 2) as i32;
    (PhysicalPosition::new(x, y), PhysicalSize::new(w, h))
}

fn should_exit_cached_maximize(
    window_maximized: bool,
    manual_resizing: bool,
    expected_maximized_size: Option<(u32, u32)>,
    new_size: (u32, u32),
) -> bool {
    if !window_maximized || new_size.0 == 0 || new_size.1 == 0 {
        return false;
    }
    if manual_resizing {
        return true;
    }
    let Some((exp_w, exp_h)) = expected_maximized_size else {
        return false;
    };
    new_size.0.abs_diff(exp_w) > 8 || new_size.1.abs_diff(exp_h) > 8
}

#[cfg(any(target_os = "macos", test))]
fn macos_visible_frame_to_physical(
    primary_screen_height_pt: f64,
    visible_origin_pt: (f64, f64),
    visible_size_pt: (f64, f64),
    scale_factor: f64,
) -> ((i32, i32), (u32, u32)) {
    let sf = scale_factor.max(1.0);
    let top_left_x_pt = visible_origin_pt.0;
    let top_left_y_pt = primary_screen_height_pt - visible_origin_pt.1 - visible_size_pt.1;
    let x = (top_left_x_pt * sf).round() as i32;
    let y = (top_left_y_pt * sf).round() as i32;
    let w = (visible_size_pt.0 * sf).round().max(1.0) as u32;
    let h = (visible_size_pt.1 * sf).round().max(1.0) as u32;
    ((x, y), (w, h))
}

fn borderless_visible_work_area(window: &Window) -> Option<((i32, i32), (u32, u32))> {
    let sf = window.scale_factor().max(1.0);
    #[cfg(target_os = "macos")]
    {
        use objc2::MainThreadMarker;
        use objc2_app_kit::{NSApplication, NSScreen};

        if let Some(mtm) = MainThreadMarker::new() {
            let screens = NSScreen::screens(mtm);
            if let Some(primary) = screens.firstObject() {
                let primary_h = primary.frame().size.height;
                let app = NSApplication::sharedApplication(mtm);
                let active_screen = app
                    .keyWindow()
                    .or_else(|| app.mainWindow())
                    .and_then(|w| w.screen())
                    .or_else(|| NSScreen::mainScreen(mtm))
                    .unwrap_or(primary);
                let vf = active_screen.visibleFrame();
                if vf.size.width > 0.0 && vf.size.height > 0.0 {
                    return Some(macos_visible_frame_to_physical(
                        primary_h,
                        (vf.origin.x, vf.origin.y),
                        (vf.size.width, vf.size.height),
                        sf,
                    ));
                }
            }
        }
    }
    let monitor = window.current_monitor()?;
    let pos = monitor.position();
    let size = monitor.size();
    let top_margin = if cfg!(target_os = "macos") {
        (32.0 * sf).round() as u32
    } else {
        0
    };
    let work_h = size.height.saturating_sub(top_margin).max(1);
    Some(((pos.x, pos.y + top_margin as i32), (size.width.max(1), work_h)))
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
            compute_aspect_locked_size(1280, 720, (1280, 720), aspect, 0.0, 1.0, (800, 450), None),
            None
        );
        assert_eq!(
            compute_aspect_locked_size(1282, 720, (1280, 720), aspect, 0.0, 1.0, (800, 450), None),
            None
        );

        // 宽度被拖大时，保持宽度按比例调整高度
        let resized =
            compute_aspect_locked_size(1440, 720, (1280, 720), aspect, 0.0, 1.0, (800, 450), None);
        assert_eq!(resized, Some((1440, 810)));
        // 调整后的尺寸再次进入 Resized 回调时不再触发（防止无限递归）
        assert_eq!(
            compute_aspect_locked_size(1440, 810, (1440, 720), aspect, 0.0, 1.0, (800, 450), None),
            None
        );

        // 高度被拖大时，保持高度按比例调整宽度
        let resized_h =
            compute_aspect_locked_size(1280, 900, (1280, 720), aspect, 0.0, 1.0, (800, 450), None);
        assert_eq!(resized_h, Some((1600, 900)));
    }

    #[test]
    fn aspect_lock_and_presets_deduct_top_bar_inset_for_content_area() {
        let inset_2x = 60.0_f32; // Retina 2x 下 30dp 顶栏 = 60px
        let aspect_16_9 = 16.0 / 9.0;
        let aspect_16_10 = 16.0 / 10.0;
        let aspect_5_4 = 5.0 / 4.0;

        // 2560 × (1440 + 60) = 2560 × 1500：内容区精确为 2560×1440 (16:9)，不应被回弹
        assert_eq!(
            compute_aspect_locked_size(
                2560,
                1500,
                (2560, 1500),
                aspect_16_9,
                inset_2x,
                2.0,
                (1600, 900),
                None,
            ),
            None
        );

        // 仅拖宽至 2880 时，内容区高度应变为 2880 / (16/9) = 1620，整窗高度 = 1620 + 60 = 1680
        assert_eq!(
            compute_aspect_locked_size(
                2880,
                1500,
                (2560, 1500),
                aspect_16_9,
                inset_2x,
                2.0,
                (1600, 900),
                None,
            ),
            Some((2880, 1680))
        );

        // 切换 16:10 预设：保持当前内容区高 1440，宽调为 1440 * 1.6 = 2304，总高维持 1500
        let work_area = Some(((0, 74), (3024, 1816)));
        let (pos_16_10, size_16_10) = compute_aspect_ratio_preset_rect(
            (232, 150),
            (2560, 1500),
            aspect_16_10,
            inset_2x,
            (1600, 900),
            work_area,
        )
        .expect("16:10 preset size");
        assert_eq!(size_16_10, (2304, 1500));
        assert_eq!(pos_16_10.1, 150);

        // 切换 5:4 预设：保持内容区高 1440，宽调为 1440 * 1.25 = 1800，总高维持 1500
        let (_pos_5_4, size_5_4) = compute_aspect_ratio_preset_rect(
            (232, 150),
            (2560, 1500),
            aspect_5_4,
            inset_2x,
            (1600, 900),
            work_area,
        )
        .expect("5:4 preset size");
        assert_eq!(size_5_4, (1800, 1500));

        // 5:4 放大到 2200×(1760+60=1820) 后切回 16:9：1760*(16/9)=3129 超出可见宽 3024，
        // 应等比缩小并居中：宽=3024，内容高=3024/(16/9)=1701，总高=1701+60=1761
        let (pos_fit, size_fit) = compute_aspect_ratio_preset_rect(
            (100, 80),
            (2200, 1820),
            aspect_16_9,
            inset_2x,
            (1600, 900),
            work_area,
        )
        .expect("overflowed preset fits display");
        assert_eq!(size_fit, (3024, 1761));
        assert_eq!(pos_fit, (0, 74 + (1816 - 1761) / 2));

        // 字符串解析校验
        assert!((parse_aspect_ratio_value("16:9").unwrap() - 16.0 / 9.0).abs() < 1e-5);
        assert!((parse_aspect_ratio_value("16:10").unwrap() - 1.6).abs() < 1e-5);
        assert!((parse_aspect_ratio_value("5:4").unwrap() - 1.25).abs() < 1e-5);
        assert!(parse_aspect_ratio_value("invalid").is_none());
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
            0.0,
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
            0.0,
        );
        assert_eq!(h2, 810);
        assert_eq!(w2, 1440);
        assert_eq!(x2 + w2 as i32, 200 + 1280);
        assert_eq!(y2 + h2 as i32, 200 + 720);

        // 含 30px 顶栏的 East 拖动：起始 1280×750（内容 1280×720），向右拖 160px -> 内容 1440×810，整窗 1440×840
        let (_x3, _y3, w3, h3) = compute_manual_resize_rect(
            ResizeDirection::East,
            (100, 100),
            (1280, 750),
            160.0,
            0.0,
            (800.0, 450.0),
            Some(16.0 / 9.0),
            30.0,
        );
        assert_eq!((w3, h3), (1440, 840));
    }

    #[test]
    fn fullscreen_sync_handles_initial_external_and_transition_guard() {
        let t0 = Instant::now();
        let mut last = None;
        let mut guard = None;

        // 首次初始化同步真实窗口态
        assert_eq!(resolve_fullscreen_sync(&mut last, &mut guard, false, t0), Some(false));
        assert_eq!(last, Some(false));
        assert_eq!(resolve_fullscreen_sync(&mut last, &mut guard, false, t0), None);

        // 模拟应用主动请求进入全屏（开启 900ms 过渡保护窗）
        last = Some(true);
        guard = Some(t0 + FULLSCREEN_TRANSITION_GUARD);
        // 动画中途（300ms）系统仍报告 false，不得把旧值反写回控制器
        assert_eq!(
            resolve_fullscreen_sync(&mut last, &mut guard, false, t0 + Duration::from_millis(300)),
            None
        );
        assert!(guard.is_some());
        // 600ms 动画完成，系统报告 true，提前结束保护窗
        assert_eq!(
            resolve_fullscreen_sync(&mut last, &mut guard, true, t0 + Duration::from_millis(600)),
            None
        );
        assert!(guard.is_none());

        // 用户通过系统绿灯或快捷键退出全屏，立即回写控制器 false
        assert_eq!(
            resolve_fullscreen_sync(&mut last, &mut guard, false, t0 + Duration::from_millis(700)),
            Some(false)
        );
        assert_eq!(last, Some(false));

        // 模拟主动请求进入全屏但系统拒绝：保护窗超时后自动按真实窗口态纠正回 false
        last = Some(true);
        guard = Some(t0 + Duration::from_secs(1) + FULLSCREEN_TRANSITION_GUARD);
        assert_eq!(
            resolve_fullscreen_sync(&mut last, &mut guard, false, t0 + Duration::from_secs(2)),
            Some(false)
        );
        assert_eq!(last, Some(false));
        assert!(guard.is_none());
    }

    #[test]
    fn macos_visible_frame_converts_to_winit_physical_coords() {
        // 主屏 1512x982@2x，顶部刘海菜单栏 37pt、底部 Dock 70pt -> visibleFrame = (0, 70, 1512, 875)
        let ((x, y), (w, h)) =
            macos_visible_frame_to_physical(982.0, (0.0, 70.0), (1512.0, 875.0), 2.0);
        assert_eq!((x, y), (0, 74));
        assert_eq!((w, h), (3024, 1750));

        // 副屏位于主屏右侧（origin.x = 1512, origin.y = 0, height = 1080, 菜单栏 25pt -> visible_h = 1055）
        let ((x2, y2), (w2, h2)) =
            macos_visible_frame_to_physical(982.0, (1512.0, 0.0), (1920.0, 1055.0), 1.0);
        assert_eq!((x2, y2), (1512, -73));
        assert_eq!((w2, h2), (1920, 1055));
    }

    #[test]
    fn maximized_window_rect_handles_free_and_aspect_locked_modes() {
        // 自由最大化：直接铺满可用区
        let (pos, size) = compute_maximized_window_rect((0, 74), (3024, 1750), None, 0.0);
        assert_eq!(pos, PhysicalPosition::new(0, 74));
        assert_eq!(size, PhysicalSize::new(3024, 1750));

        // 16:9 锁比例 + 较方屏幕（16:10 级别）：宽度撑满、高度等比并垂直居中
        let (pos2, size2) =
            compute_maximized_window_rect((0, 74), (3024, 1890), Some(16.0 / 9.0), 0.0);
        assert_eq!(size2, PhysicalSize::new(3024, 1701));
        assert_eq!(pos2, PhysicalPosition::new(0, 74 + (1890 - 1701) / 2));

        // 16:9 锁比例 + 超宽带鱼屏：高度撑满、宽度等比并水平居中
        let (pos3, size3) =
            compute_maximized_window_rect((100, 32), (3440, 1400), Some(16.0 / 9.0), 0.0);
        assert_eq!(size3, PhysicalSize::new(2489, 1400));
        assert_eq!(pos3, PhysicalPosition::new(100 + (3440 - 2489) / 2, 32));

        // 含 60px 顶栏的 16:9 锁比例最大化：宽度 3024 撑满 -> 内容高 1701 -> 整窗高 1761
        let (pos4, size4) =
            compute_maximized_window_rect((0, 74), (3024, 1890), Some(16.0 / 9.0), 60.0);
        assert_eq!(size4, PhysicalSize::new(3024, 1761));
        assert_eq!(pos4, PhysicalPosition::new(0, 74 + (1890 - 1761) / 2));

        // 含 60px 顶栏的超宽屏：内容高 1400-60=1340 -> 宽 1340*(16/9)=2382，总高 1400
        let (_pos5, size5) =
            compute_maximized_window_rect((0, 0), (3440, 1400), Some(16.0 / 9.0), 60.0);
        assert_eq!(size5, PhysicalSize::new(2382, 1400));
    }

    #[test]
    fn cached_maximize_exits_only_on_manual_or_external_resize() {
        // 非最大化状态不会误触发退出
        assert!(!should_exit_cached_maximize(false, true, Some((3024, 1750)), (1280, 720)));
        // 自身最大化完成触发的 Resized（精确匹配及 <=8px 舍入误差）保持最大化态
        assert!(!should_exit_cached_maximize(true, false, Some((3024, 1750)), (3024, 1750)));
        assert!(!should_exit_cached_maximize(true, false, Some((3024, 1750)), (3020, 1742)));
        // 偏差超过 8px 的外部缩放退回普通态
        assert!(should_exit_cached_maximize(true, false, Some((3024, 1750)), (3015, 1750)));
        assert!(should_exit_cached_maximize(true, false, Some((3024, 1750)), (1512, 1750)));
        // 手动拖拽边缘缩放立即退回普通态（即便位移尚在 8px 内）
        assert!(should_exit_cached_maximize(true, true, Some((3024, 1750)), (3022, 1750)));
        // 最小化/零尺寸事件不误清状态
        assert!(!should_exit_cached_maximize(true, false, Some((3024, 1750)), (0, 0)));
    }

    #[test]
    fn sim_dt_supports_10fps_and_clamps_extremes() {
        // 10 FPS 真实间隔 100ms 必须原样通过，避免打字机/动画/倒计时慢动作
        let dt_10fps = clamp_sim_dt(Duration::from_millis(100));
        assert!((dt_10fps - 0.10).abs() < 1e-5);

        // 120 FPS 真实间隔 ~8.33ms 原样通过
        let dt_120fps = clamp_sim_dt(Duration::from_secs_f64(1.0 / 120.0));
        assert!((dt_120fps - (1.0 / 120.0)).abs() < 1e-4);

        // 极短间隔下限钳位到 0.0001s
        assert!((clamp_sim_dt(Duration::ZERO) - SIM_DT_MIN_SECS).abs() < 1e-6);

        // 切后台/休眠造成的超大尖峰钳位到 0.15s
        assert!((clamp_sim_dt(Duration::from_secs(5)) - SIM_DT_MAX_SECS).abs() < 1e-5);
    }

    #[test]
    fn present_mode_selection_adapts_to_limit_and_monitor_hz() {
        let full_caps = [
            wgpu::PresentMode::Fifo,
            wgpu::PresentMode::Immediate,
            wgpu::PresentMode::Mailbox,
        ];
        // limit == 0 始终走 AutoVsync
        assert_eq!(
            select_present_mode(0, 60, &full_caps),
            wgpu::PresentMode::AutoVsync
        );
        assert_eq!(
            select_present_mode(0, 120, &full_caps),
            wgpu::PresentMode::AutoVsync
        );
        // limit <= monitor_hz + 1 走 AutoVsync
        for limit in [10, 20, 30, 60, 61] {
            assert_eq!(
                select_present_mode(limit, 60, &full_caps),
                wgpu::PresentMode::AutoVsync
            );
        }
        for limit in [10, 20, 30, 60, 120, 121] {
            assert_eq!(
                select_present_mode(limit, 120, &full_caps),
                wgpu::PresentMode::AutoVsync
            );
        }
        // limit > monitor_hz + 1 按 Mailbox -> Immediate -> AutoNoVsync -> Fifo 回退
        assert_eq!(
            select_present_mode(120, 60, &full_caps),
            wgpu::PresentMode::Mailbox
        );
        assert_eq!(
            select_present_mode(240, 60, &[wgpu::PresentMode::Fifo, wgpu::PresentMode::Immediate]),
            wgpu::PresentMode::Immediate
        );
        assert_eq!(
            select_present_mode(
                240,
                60,
                &[wgpu::PresentMode::Fifo, wgpu::PresentMode::AutoNoVsync]
            ),
            wgpu::PresentMode::AutoNoVsync
        );
        assert_eq!(
            select_present_mode(240, 60, &[wgpu::PresentMode::Fifo]),
            wgpu::PresentMode::Fifo
        );
        // millihertz 转换与异常值兜底
        assert_eq!(millihertz_to_hz(59_940), 60);
        assert_eq!(millihertz_to_hz(120_000), 120);
        assert_eq!(millihertz_to_hz(0), 60);
    }

    #[test]
    fn frame_pacing_mode_resolves_occluded_vsync_and_software_modes() {
        // 遮挡时一律停绘降载
        assert_eq!(
            resolve_frame_pacing_mode(true, 0, 120, wgpu::PresentMode::AutoVsync),
            FramePacingMode::OccludedIdle
        );
        assert_eq!(
            resolve_frame_pacing_mode(true, 30, 60, wgpu::PresentMode::AutoVsync),
            FramePacingMode::OccludedIdle
        );

        // limit == 0：VSync 走 NativeVsync，非 VSync 走 UncappedPoll
        assert_eq!(
            resolve_frame_pacing_mode(false, 0, 120, wgpu::PresentMode::AutoVsync),
            FramePacingMode::NativeVsync
        );
        assert_eq!(
            resolve_frame_pacing_mode(false, 0, 60, wgpu::PresentMode::Immediate),
            FramePacingMode::UncappedPoll
        );

        // 与屏幕刷新率差 <= 1Hz 时由硬件 VSync 直接定拍（零拍频抖动）
        assert_eq!(
            resolve_frame_pacing_mode(false, 60, 60, wgpu::PresentMode::AutoVsync),
            FramePacingMode::NativeVsync
        );
        assert_eq!(
            resolve_frame_pacing_mode(false, 120, 120, wgpu::PresentMode::AutoVsync),
            FramePacingMode::NativeVsync
        );

        // 120Hz 屏选 60/30/20/10 与 60Hz 屏选 30/20/10 启用软件定拍 + 合理 VSync 相位提前量
        match resolve_frame_pacing_mode(false, 60, 120, wgpu::PresentMode::AutoVsync) {
            FramePacingMode::SoftwarePaced {
                interval,
                vsync_lead,
            } => {
                assert!((interval.as_secs_f64() - 1.0 / 60.0).abs() < 1e-6);
                assert!(vsync_lead > Duration::ZERO && vsync_lead <= Duration::from_millis(3));
            }
            other => panic!("expected SoftwarePaced, got {other:?}"),
        }
        match resolve_frame_pacing_mode(false, 10, 60, wgpu::PresentMode::AutoVsync) {
            FramePacingMode::SoftwarePaced {
                interval,
                vsync_lead,
            } => {
                assert_eq!(interval, Duration::from_millis(100));
                assert_eq!(vsync_lead, Duration::from_millis(3));
            }
            other => panic!("expected SoftwarePaced, got {other:?}"),
        }

        // 60Hz 屏设 120 FPS 且已解锁 Mailbox：软件定拍且无 VSync 提前量
        match resolve_frame_pacing_mode(false, 120, 60, wgpu::PresentMode::Mailbox) {
            FramePacingMode::SoftwarePaced {
                interval,
                vsync_lead,
            } => {
                assert!((interval.as_secs_f64() - 1.0 / 120.0).abs() < 1e-6);
                assert_eq!(vsync_lead, Duration::ZERO);
            }
            other => panic!("expected SoftwarePaced, got {other:?}"),
        }
    }

    #[test]
    fn frame_pacer_enforces_cadence_reanchors_overdue_and_pauses_when_occluded() {
        let t0 = Instant::now();
        let interval = Duration::from_millis(100); // 10 FPS
        let vsync_lead = Duration::from_millis(3);
        let mode = FramePacingMode::SoftwarePaced {
            interval,
            vsync_lead,
        };
        let mut deadline = None;
        let mut force_redraw = false;

        // 1. 首帧立即绘制并建立锚点 t0 + 100ms
        let d0 = step_frame_pacer(mode, t0, &mut deadline, &mut force_redraw);
        assert!(d0.request_redraw);
        assert_eq!(deadline, Some(t0 + interval));

        // 2. 尚未到达 wake_at（t0 + 97ms）时，即便频繁进入 about_to_wait（如移动鼠标）也不重绘
        let d_mid = step_frame_pacer(
            mode,
            t0 + Duration::from_millis(50),
            &mut deadline,
            &mut force_redraw,
        );
        assert!(!d_mid.request_redraw);
        assert_eq!(
            d_mid.control_flow,
            ControlFlow::WaitUntil(t0 + Duration::from_millis(97))
        );
        assert_eq!(deadline, Some(t0 + interval));

        // 3. 到达 wake_at（t0 + 97ms）：触发重绘并按固定步进推进到 t0 + 200ms（零累计漂移）
        let d1 = step_frame_pacer(
            mode,
            t0 + Duration::from_millis(97),
            &mut deadline,
            &mut force_redraw,
        );
        assert!(d1.request_redraw);
        assert_eq!(deadline, Some(t0 + Duration::from_millis(200)));

        // 4. 系统卡顿/唤醒大幅超期（t0 + 650ms）：触发一次重绘并重锚为 now + interval，禁止补帧风暴
        let t_late = t0 + Duration::from_millis(650);
        let d_late = step_frame_pacer(mode, t_late, &mut deadline, &mut force_redraw);
        assert!(d_late.request_redraw);
        assert_eq!(deadline, Some(t_late + interval));

        // 5. Resized / Occluded(false) 触发 force_redraw_now：立即重绘并重新锚定
        force_redraw = true;
        let t_resize = t_late + Duration::from_millis(20);
        let d_resize = step_frame_pacer(mode, t_resize, &mut deadline, &mut force_redraw);
        assert!(d_resize.request_redraw);
        assert!(!force_redraw);
        assert_eq!(deadline, Some(t_resize + interval));

        // 6. 遮挡态彻底停绘，改为 200ms 低频 WaitUntil 并清空 deadline
        let t_occ = t_resize + Duration::from_millis(10);
        let d_occ = step_frame_pacer(
            FramePacingMode::OccludedIdle,
            t_occ,
            &mut deadline,
            &mut force_redraw,
        );
        assert!(!d_occ.request_redraw);
        assert_eq!(
            d_occ.control_flow,
            ControlFlow::WaitUntil(t_occ + OCCLUDED_IDLE_POLL_INTERVAL)
        );
        assert_eq!(deadline, None);
    }

    #[test]
    fn alpha_mode_selection_enables_transparency_for_borderless_window() {
        // macOS Metal 暴露 [Opaque, PostMultiplied]：无边框透明窗应选 PostMultiplied（CAMetalLayer.setOpaque(false)）
        let metal_modes = [
            wgpu::CompositeAlphaMode::Opaque,
            wgpu::CompositeAlphaMode::PostMultiplied,
        ];
        assert_eq!(
            select_alpha_mode(&metal_modes, true),
            wgpu::CompositeAlphaMode::PostMultiplied
        );
        assert_eq!(
            select_alpha_mode(&metal_modes, false),
            wgpu::CompositeAlphaMode::Opaque
        );

        // Windows / Wayland 暴露 PreMultiplied 时优先选 PreMultiplied
        let desktop_modes = [
            wgpu::CompositeAlphaMode::Opaque,
            wgpu::CompositeAlphaMode::PreMultiplied,
            wgpu::CompositeAlphaMode::PostMultiplied,
        ];
        assert_eq!(
            select_alpha_mode(&desktop_modes, true),
            wgpu::CompositeAlphaMode::PreMultiplied
        );

        // 驱动仅暴露 Opaque 时安全回退不崩溃
        let opaque_only = [wgpu::CompositeAlphaMode::Opaque];
        assert_eq!(
            select_alpha_mode(&opaque_only, true),
            wgpu::CompositeAlphaMode::Opaque
        );
    }
}
