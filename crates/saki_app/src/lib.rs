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
use winit::dpi::LogicalSize;
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Fullscreen, Icon, ResizeDirection, Window, WindowAttributes, WindowId};
use saki_renderer::{
    SakiRenderer, ViewportFit, ViewportTransform, detect_supported_backends, init_wgpu_device,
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
    SetFullscreen(bool),
    SetAspectRatio(String),
    SetTitle(String),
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
    fn on_window_maximized_changed(&mut self, _maximized: bool) {}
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
}

impl<C: AppController> WinitRunner<C> {
    fn map_physical_to_virtual(&self, px: f64, py: f64) -> (f32, f32) {
        if let Some(gpu) = &self.gpu {
            let w = gpu.config.width.max(1) as f32;
            let h = gpu.config.height.max(1) as f32;
            let fit = self.controller.viewport_fit().ui_fit();
            ViewportTransform::compute(w, h, fit).physical_to_virtual(px as f32, py as f32)
        } else {
            (0.0, 0.0)
        }
    }

    fn process_actions(&mut self, event_loop: &ActiveEventLoop) {
        let actions = self.controller.take_app_actions();
        for act in actions {
            match act {
                AppAction::Quit => event_loop.exit(),
                AppAction::SetFullscreen(fs) => {
                    if let Some(gpu) = &self.gpu {
                        gpu.window.set_fullscreen(if fs {
                            Some(Fullscreen::Borderless(None))
                        } else {
                            None
                        });
                        if !fs && self.pending_aspect_ratio_resize {
                            if let Some((w, h)) = self
                                .target_aspect_ratio
                                .as_deref()
                                .and_then(aspect_ratio_window_size)
                            {
                                let _ = gpu.window.request_inner_size(LogicalSize::new(w, h));
                            }
                            self.pending_aspect_ratio_resize = false;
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
                AppAction::SetTitle(title) => {
                    if let Some(gpu) = &self.gpu {
                        gpu.window.set_title(&title);
                    }
                }
                AppAction::DragWindow => {
                    if let Some(gpu) = &self.gpu {
                        let _ = gpu.window.drag_window();
                    }
                }
                AppAction::DragResizeWindow(dir) => {
                    if let Some(gpu) = &self.gpu {
                        let _ = gpu.window.drag_resize_window(to_winit_resize_dir(dir));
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
                attrs = WindowAttributesExtWayland::with_name(attrs, app_id.clone(), app_id.clone());
                attrs = WindowAttributesExtX11::with_name(attrs, app_id.clone(), app_id);
            }
        }
        if borderless {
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
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: phys.width.max(1),
            height: phys.height.max(1),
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
        renderer.set_viewport_fit(self.controller.viewport_fit());

        let supported = detect_supported_backends();
        self.controller.on_supported_backends(&supported, preferred);
        self.controller.on_ready(&backend_name, &mut renderer);
        renderer.set_viewport_fit(self.controller.viewport_fit());
        if let Some(bar) = self.controller.menu_bar() {
            install_native_menu_bar(&bar);
        }
        #[cfg(target_os = "macos")]
        if let Some(icon_bytes) = self.controller.app_icon_bytes() {
            set_macos_application_icon(&icon_bytes);
        }
        self.gpu = Some(WindowGpuState {
            window,
            surface,
            config,
            renderer,
        });
        self.last_frame = Instant::now();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            WindowEvent::Resized(new_size) => {
                if let Some(gpu) = self.gpu.as_mut() {
                    if new_size.width > 0 && new_size.height > 0 {
                        gpu.config.width = new_size.width;
                        gpu.config.height = new_size.height;
                        gpu.surface.configure(&gpu.renderer.device, &gpu.config);
                    }
                    gpu.renderer.set_viewport_fit(self.controller.viewport_fit());
                    let is_max = gpu.window.is_maximized();
                    self.controller.on_window_maximized_changed(is_max);
                }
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
                if !focused {
                    self.modifiers = ModifiersState::empty();
                    self.controller.on_modifiers_changed(AppModifiers::default());
                }
                self.controller.on_focus_changed(focused);
                self.process_actions(event_loop);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_physical = (position.x as f32, position.y as f32);
                let (vx, vy) = self.map_physical_to_virtual(position.x, position.y);
                self.cursor_virtual = [vx, vy];
                self.controller.on_pointer_move(vx, vy);
                if let Some(gpu) = &self.gpu {
                    let edge_cursor = if !cfg!(target_os = "macos")
                        && self.controller.borderless_chrome()
                        && !gpu.window.is_maximized()
                    {
                        hit_borderless_resize_edge(
                            position.x as f32,
                            position.y as f32,
                            gpu.config.width as f32,
                            gpu.config.height as f32,
                            gpu.window.scale_factor() as f32,
                        )
                        .map(resize_dir_cursor)
                    } else {
                        None
                    };
                    let icon = edge_cursor.unwrap_or_else(|| {
                        if self.controller.wants_pointer_cursor() {
                            CursorIcon::Pointer
                        } else {
                            CursorIcon::Default
                        }
                    });
                    gpu.window.set_cursor(icon);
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
                    && state == ElementState::Pressed
                    && !cfg!(target_os = "macos")
                    && self.controller.borderless_chrome()
                {
                    if let Some(gpu) = &self.gpu {
                        if !gpu.window.is_maximized() {
                            let (px, py) = self.cursor_physical;
                            if let Some(dir) = hit_borderless_resize_edge(
                                px,
                                py,
                                gpu.config.width as f32,
                                gpu.config.height as f32,
                                gpu.window.scale_factor() as f32,
                            ) {
                                let _ = gpu.window.drag_resize_window(dir);
                                return;
                            }
                        }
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
                self.process_actions(event_loop);
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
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
    scale_factor: f32,
) -> Option<ResizeDirection> {
    let sf = scale_factor.max(1.0);
    // 右上角紧贴边缘的 Windows 三大键区域 (138×32 逻辑像素) 优先响应窗口控制点击，不劫持为缩放边
    let cap_w = (138.0 / VIRTUAL_WIDTH) * w;
    let cap_h = (32.0 / VIRTUAL_HEIGHT) * h;
    if px >= w - cap_w && py <= cap_h {
        return None;
    }
    let m = (5.0 * sf).max(5.0);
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
