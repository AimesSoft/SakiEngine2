//! 纯 Rust 跨平台窗口与事件循环宿主（`winit 0.30.13` + `wgpu 29.0.3` + 防变砖图形后端切换 + 剪贴板/文件框 + macOS 原生系统菜单栏）。
//! 游戏运行时（`saki_runtime`）与引擎启动器（`saki_launcher`）共享同一窗口宿主与渲染管线。

pub mod menu;
pub use menu::{
    APP_MENU_EXTRAS_TITLE, AppMenu, AppMenuBar, AppMenuEntry, AppMenuItemState, AppMenuShortcut,
    USES_NATIVE_SYSTEM_MENU_BAR, install_native_menu_bar, update_native_menu_states,
};

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(any(target_os = "windows", test))]
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{
    DeviceEvent, DeviceId, ElementState, Ime, MouseButton, MouseScrollDelta, Touch, TouchPhase,
    WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
pub use winit::window::{CursorIcon, ResizeDirection};
use winit::window::{Cursor, CustomCursor, Fullscreen, Icon, Window, WindowAttributes, WindowId};
use saki_renderer::{SakiRenderer, ViewportFit};
pub use saki_renderer::ViewportFit as AppViewportFit;
use saki_scene::{VIRTUAL_HEIGHT, VIRTUAL_WIDTH};
use saki_vm::{GraphicsBackendChoice, MultiTouchAction, MultiTouchTracker, TouchPhaseKind};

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

/// 引擎级原生自定义光标唯一标识（由各应用控制器自定义编号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CustomCursorId(pub u32);

/// 引擎级原生自定义光标源图描述（直线非预乘 RGBA8 + 目标逻辑尺寸 + 逻辑热点）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeCursorImage {
    /// 源图宽度（像素）。
    pub width: u32,
    /// 源图高度（像素）。
    pub height: u32,
    /// 直线 RGBA8 像素缓冲（长度应为 `width * height * 4`）。
    pub rgba: Vec<u8>,
    /// 目标逻辑宽度（逻辑 pt；传 `0` 则沿用 `width`）。
    pub logical_width: u16,
    /// 目标逻辑高度（逻辑 pt；传 `0` 则沿用 `height`）。
    pub logical_height: u16,
    /// 逻辑热点 X（基于逻辑尺寸坐标系；构建时按平台缩放比例映射并安全钳位）。
    pub hotspot_x: u16,
    /// 逻辑热点 Y（基于逻辑尺寸坐标系；构建时按平台缩放比例映射并安全钳位）。
    pub hotspot_y: u16,
}

/// 已按平台 DPI 与尺寸规则预处理完毕、可直接喂给 `winit::window::CustomCursor::from_rgba` 的光标位图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedCursorBitmap {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Vec<u8>,
}

/// 应用控制器期望呈现的 OS 原生系统光标。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppCursor {
    /// OS 标准系统光标图标。
    System(CursorIcon),
    /// 已注册的 OS 原生自定义硬件光标（构建或资源缺失时自动回退至 `fallback` 系统光标）。
    Custom {
        id: CustomCursorId,
        fallback: CursorIcon,
    },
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

/// 探测操作系统当前是否处于深色外观模式（作为窗口尚未创建或 `window.theme()` 返回 `None` 时的跨平台兜底）。
pub fn detect_system_dark_mode() -> bool {
    #[cfg(target_os = "macos")]
    {
        use objc2::msg_send;
        use objc2::rc::Retained;
        use objc2::runtime::{AnyClass, AnyObject};
        use objc2_foundation::NSString;

        // 进程内直接读取 `NSUserDefaults.standardUserDefaults().stringForKey("AppleInterfaceStyle")`，
        // 避免每次启动同步 fork+exec `defaults` 外部子进程（省去 20–50ms 阻塞）。
        unsafe {
            if let Some(cls) = AnyClass::get(c"NSUserDefaults") {
                let defaults: Option<Retained<AnyObject>> = msg_send![cls, standardUserDefaults];
                if let Some(defaults) = defaults {
                    let key = NSString::from_str("AppleInterfaceStyle");
                    let val: Option<Retained<NSString>> =
                        msg_send![&defaults, stringForKey: &*key];
                    if let Some(val) = val {
                        return val.to_string().trim().eq_ignore_ascii_case("dark");
                    }
                }
            }
        }
        false
    }
    #[cfg(target_os = "windows")]
    {
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn RegGetValueW(
                hkey: isize,
                lp_sub_key: *const u16,
                lp_value: *const u16,
                dw_flags: u32,
                pdw_type: *mut u32,
                pv_data: *mut core::ffi::c_void,
                pcb_data: *mut u32,
            ) -> i32;
        }
        const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as isize;
        const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
        let sub_key: Vec<u16> =
            "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
                .encode_utf16()
                .collect();
        let val_name: Vec<u16> = "AppsUseLightTheme\0".encode_utf16().collect();
        let mut data: u32 = 1;
        let mut data_size: u32 = core::mem::size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                sub_key.as_ptr(),
                val_name.as_ptr(),
                RRF_RT_REG_DWORD,
                core::ptr::null_mut(),
                (&mut data as *mut u32).cast(),
                &mut data_size,
            )
        };
        if status == 0 {
            data == 0
        } else {
            false
        }
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        if let Ok(theme) = std::env::var("GTK_THEME") {
            if theme.to_ascii_lowercase().contains("dark") {
                return true;
            }
        }
        false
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
    /// 非全屏窗口态（含拖拽缩放与等比最大化）下是否锁定内容区纵横比（`width / height`，如 `16.0 / 9.0`）。
    /// 仅在全屏模式（`is_effectively_fullscreen()`）下解除窗口比例锁定。
    fn keep_window_aspect(&self) -> Option<f32> {
        None
    }
    /// 查询在给定窗口物理客户区尺寸 `(inner_w_px, inner_h_px)` 与 DPI 缩放因子 `scale_factor` 下，
    /// 非全屏自定义顶栏应占据的物理像素高度；返回 `None` 表示沿用渲染器当前已上报的 `content_top_inset_px`。
    fn content_top_inset_px_for_size(
        &self,
        _inner_w_px: u32,
        _inner_h_px: u32,
        _scale_factor: f64,
    ) -> Option<f32> {
        None
    }
    /// 查询在给定窗口物理客户区尺寸 `(inner_w_px, inner_h_px)` 与 DPI 缩放因子 `scale_factor` 下，
    /// 非全屏自定义无边框窗口需要从窗口区域裁除（真镂空）的物理像素矩形列表 `[x, y, w, h]`。
    /// 返回空列表表示保持常规完整矩形窗口（全屏模式下宿主会自动解除裁切）。
    fn window_cutout_rects_px(
        &self,
        _inner_w_px: u32,
        _inner_h_px: u32,
        _scale_factor: f64,
    ) -> Vec<[i32; 4]> {
        Vec::new()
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
    /// 当操作系统深浅色主题初始化就绪或动态切换（`WindowEvent::ThemeChanged`）时回调。
    fn on_theme_changed(&mut self, _is_dark: bool) {}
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
    /// 可选：按需向宿主提供原生自定义光标源位图（用于 `AppCursor::Custom` 构建与 DPI 缓存）。
    fn native_cursor_image(&self, _id: CustomCursorId) -> Option<NativeCursorImage> {
        None
    }
    /// 返回当前应显示的 OS 原生系统光标。
    /// 默认保持与旧版 `resize_dir` / `wants_pointer_cursor()` 100% 向后兼容。
    fn desired_cursor(&self, resize_dir: Option<ResizeDirection>) -> AppCursor {
        let icon = resize_dir.map(resize_dir_cursor_icon).unwrap_or_else(|| {
            if self.wants_pointer_cursor() {
                CursorIcon::Pointer
            } else {
                CursorIcon::Default
            }
        });
        AppCursor::System(icon)
    }
    fn tick_and_render(
        &mut self,
        dt: f32,
        renderer: &mut SakiRenderer,
        target_view: &wgpu::TextureView,
        target_size: (u32, u32),
    );
    fn on_pointer_physical(&mut self, _px: f32, _py: f32, _target_size: (u32, u32)) {}
    fn on_pointer_move(&mut self, vx: f32, vy: f32);
    fn on_pointer_down(&mut self, vx: f32, vy: f32, button: PointerButton);
    fn on_pointer_up(&mut self, vx: f32, vy: f32, button: PointerButton);
    fn on_scroll(&mut self, delta_y: f32);
    fn on_scroll_xy(&mut self, _delta_x: f32, delta_y: f32) {
        self.on_scroll(delta_y);
    }
    /// 触控板双指捏合或触屏双指缩放+平移回调：
    /// - `(vx, vy)`：缩放锚点在虚拟画布中的坐标；
    /// - `scale_factor`：本步乘法缩放系数（`> 1.0` 放大，`< 1.0` 缩小）；
    /// - `(pan_dx, pan_dy)`：双指中点同步平移增量（触控板捏合恒为 `(0.0, 0.0)`）。
    fn on_pinch(&mut self, _vx: f32, _vy: f32, _scale_factor: f32, _pan_dx: f32, _pan_dy: f32) {}
    /// 取消进行中的单指指针手势（例如触屏第二根手指落下切入双指捏合，或系统取消触控）。
    fn on_pointer_cancel(&mut self) {}
    fn on_key(&mut self, key: AppKey, pressed: bool, modifiers: AppModifiers);
    fn on_modifiers_changed(&mut self, _modifiers: AppModifiers) {}
    fn on_cursor_in_window_changed(&mut self, _in_window: bool) {}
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

/// 显示器刷新率缓存的低频兜底校验周期（窗口跨屏/缩放/移动会即时标脏，此处仅防动态改刷漏检）。
const MONITOR_HZ_REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// Windows 高精度多媒体定时器 RAII 守卫：
/// 在事件循环期间通过 `winmm.dll` 将系统定时器分辨率提升至 1 ms（默认 15.625 ms），
/// 彻底消除 `SoftwarePaced` / `ControlFlow::WaitUntil` 唤醒抖动与微卡顿，退出时配对恢复。
#[cfg(target_os = "windows")]
mod win_timer {
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(uPeriod: u32) -> u32;
        fn timeEndPeriod(uPeriod: u32) -> u32;
    }

    pub struct HighResTimerGuard {
        period_ms: u32,
        active: bool,
    }

    impl HighResTimerGuard {
        pub fn enable_1ms() -> Self {
            // TIMERR_NOERROR == 0
            let active = unsafe { timeBeginPeriod(1) == 0 };
            Self {
                period_ms: 1,
                active,
            }
        }
    }

    impl Drop for HighResTimerGuard {
        fn drop(&mut self) {
            if self.active {
                unsafe {
                    let _ = timeEndPeriod(self.period_ms);
                }
            }
        }
    }
}

/// Win32 监视器 / 工作区矩形（跨平台纯数据结构，供 `WM_GETMINMAXINFO` 与单测复用）。
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Win32Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

/// Windows 自动隐藏任务栏所处屏幕边缘（仅在 `rcWork == rcMonitor` 时用于保留 1px 唤出触发边）。
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Win32AutoHideTaskbarEdge {
    None,
    Left,
    Top,
    Right,
    Bottom,
}

/// Windows 无边框窗口在 `WM_GETMINMAXINFO` 中应写入的最大化位置与尺寸（不含 `ptMaxTrackSize` 限制）。
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Win32BorderlessMinMax {
    max_position: (i32, i32),
    max_size: (i32, i32),
}

/// 计算 Windows 无边框窗口最大化时的 `ptMaxPosition`（相对当前监视器左上角）与 `ptMaxSize`（严格贴合 `rcWork`）。
///
/// - 普通任务栏（任意上/下/左/右边缘与多显示器不同 DPI/负坐标）：`rc_work` 已扣除任务栏，直接按 `rc_work` 返回；
/// - 自动隐藏任务栏（`rc_work == rc_monitor` 且检测到 `ABS_AUTOHIDE`）：在任务栏所在边留出 1px 触发边，
///   确保鼠标移至边缘仍可唤出任务栏且不被 DWM 误判为全屏覆盖；
/// - 绝不限制 `ptMaxTrackSize`，保证 `Fullscreen::Borderless` 全屏模式依然完整盖满整块屏幕。
#[cfg(any(target_os = "windows", test))]
fn compute_win32_borderless_minmax(
    rc_monitor: Win32Rect,
    rc_work: Win32Rect,
    auto_hide_edge: Win32AutoHideTaskbarEdge,
) -> Option<Win32BorderlessMinMax> {
    let mon_w = rc_monitor.right.saturating_sub(rc_monitor.left);
    let mon_h = rc_monitor.bottom.saturating_sub(rc_monitor.top);
    let work_w = rc_work.right.saturating_sub(rc_work.left);
    let work_h = rc_work.bottom.saturating_sub(rc_work.top);
    if mon_w <= 0 || mon_h <= 0 || work_w <= 0 || work_h <= 0 {
        return None;
    }

    let mut max_x = rc_work.left.saturating_sub(rc_monitor.left);
    let mut max_y = rc_work.top.saturating_sub(rc_monitor.top);
    let mut max_w = work_w;
    let mut max_h = work_h;

    if rc_work == rc_monitor {
        match auto_hide_edge {
            Win32AutoHideTaskbarEdge::Bottom => {
                if max_h > 1 {
                    max_h -= 1;
                }
            }
            Win32AutoHideTaskbarEdge::Top => {
                if max_h > 1 {
                    max_y = max_y.saturating_add(1);
                    max_h -= 1;
                }
            }
            Win32AutoHideTaskbarEdge::Right => {
                if max_w > 1 {
                    max_w -= 1;
                }
            }
            Win32AutoHideTaskbarEdge::Left => {
                if max_w > 1 {
                    max_x = max_x.saturating_add(1);
                    max_w -= 1;
                }
            }
            Win32AutoHideTaskbarEdge::None => {}
        }
    }

    Some(Win32BorderlessMinMax {
        max_position: (max_x, max_y),
        max_size: (max_w, max_h),
    })
}

/// 在 `WM_GETMINMAXINFO` 可见工作区基础上进一步施加等比居中约束（防止 Windows 系统最大化/Aero Snap 露出黑边或破比例）。
#[cfg(any(target_os = "windows", test))]
fn compute_win32_aspect_locked_minmax(
    rc_monitor: Win32Rect,
    rc_work: Win32Rect,
    auto_hide_edge: Win32AutoHideTaskbarEdge,
    keep_aspect: Option<f32>,
    top_inset_px: f32,
    frame_overhead: (i32, i32),
) -> Option<Win32BorderlessMinMax> {
    let base = compute_win32_borderless_minmax(rc_monitor, rc_work, auto_hide_edge)?;
    let Some(aspect) = sanitize_aspect(keep_aspect) else {
        return Some(base);
    };
    let work_w = base.max_size.0.max(1) as u32;
    let work_h = base.max_size.1.max(1) as u32;
    let fw = frame_overhead.0.max(0) as u32;
    let fh = frame_overhead.1.max(0) as u32;
    let (pos, inner_size) = compute_aspect_locked_maximized_rect(
        base.max_position,
        (work_w, work_h),
        Some(aspect),
        (fw, fh),
        |_, _| top_inset_px,
    );
    let eff_fw = if fw < work_w / 2 { fw } else { 0 };
    let eff_fh = if fh < work_h / 2 { fh } else { 0 };
    let outer_w = inner_size.width.saturating_add(eff_fw).min(work_w) as i32;
    let outer_h = inner_size.height.saturating_add(eff_fh).min(work_h) as i32;
    Some(Win32BorderlessMinMax {
        max_position: (pos.x, pos.y),
        max_size: (outer_w, outer_h),
    })
}

#[cfg(any(target_os = "windows", test))]
const WIN32_WMSZ_LEFT: usize = 1;
#[cfg(any(target_os = "windows", test))]
const WIN32_WMSZ_RIGHT: usize = 2;
#[cfg(any(target_os = "windows", test))]
const WIN32_WMSZ_TOP: usize = 3;
#[cfg(any(target_os = "windows", test))]
const WIN32_WMSZ_TOPLEFT: usize = 4;
#[cfg(any(target_os = "windows", test))]
const WIN32_WMSZ_TOPRIGHT: usize = 5;
#[cfg(any(target_os = "windows", test))]
const WIN32_WMSZ_BOTTOM: usize = 6;
#[cfg(any(target_os = "windows", test))]
const WIN32_WMSZ_BOTTOMLEFT: usize = 7;
#[cfg(any(target_os = "windows", test))]
const WIN32_WMSZ_BOTTOMRIGHT: usize = 8;

/// Windows `WM_SIZING` 拖拽缩放实时等比约束（扣除自定义顶栏高度与非客户区边框，锚定对侧边/角防止窗口漂移）。
#[cfg(any(target_os = "windows", test))]
#[allow(clippy::too_many_arguments)]
fn adjust_win32_sizing_rect(
    edge: usize,
    proposed: Win32Rect,
    prev: Win32Rect,
    aspect: f32,
    top_inset_px: f32,
    frame_overhead: (i32, i32),
    min_inner: (u32, u32),
) -> Win32Rect {
    let Some(aspect) = sanitize_aspect(Some(aspect)) else {
        return proposed;
    };
    let fw = frame_overhead.0.max(0);
    let fh = frame_overhead.1.max(0);
    let prop_w = proposed.right.saturating_sub(proposed.left).max(fw + 1);
    let prop_h = proposed.bottom.saturating_sub(proposed.top).max(fh + 1);
    let client_w = (prop_w - fw).max(1) as f64;
    let client_h = (prop_h - fh).max(1) as f64;

    let prev_w = prev.right.saturating_sub(prev.left).max(fw + 1);
    let prev_h = prev.bottom.saturating_sub(prev.top).max(fh + 1);
    let prev_client_w = (prev_w - fw).max(1) as f64;
    let prev_client_h = (prev_h - fh).max(1) as f64;

    let inset = sanitize_top_inset(top_inset_px, client_h as f32) as f64;
    let a = aspect as f64;
    let min_cw = min_inner.0.max(1) as f64;
    let min_ch = min_inner.1.max(1) as f64;
    let min_content_h = (min_ch - inset).max(1.0);

    let has_left = matches!(
        edge,
        WIN32_WMSZ_LEFT | WIN32_WMSZ_TOPLEFT | WIN32_WMSZ_BOTTOMLEFT
    );
    let has_right = matches!(
        edge,
        WIN32_WMSZ_RIGHT | WIN32_WMSZ_TOPRIGHT | WIN32_WMSZ_BOTTOMRIGHT
    );
    let has_top = matches!(
        edge,
        WIN32_WMSZ_TOP | WIN32_WMSZ_TOPLEFT | WIN32_WMSZ_TOPRIGHT
    );
    let has_bottom = matches!(
        edge,
        WIN32_WMSZ_BOTTOM | WIN32_WMSZ_BOTTOMLEFT | WIN32_WMSZ_BOTTOMRIGHT
    );
    if !has_left && !has_right && !has_top && !has_bottom {
        return proposed;
    }

    let horiz = has_left || has_right;
    let vert = has_top || has_bottom;
    let (mut cw, mut ch) = if horiz && !vert {
        let w = client_w.max(min_cw);
        (w, (w / a + inset).round())
    } else if vert && !horiz {
        let content_h = (client_h - inset).max(min_content_h);
        ((content_h * a).round(), (content_h + inset).round())
    } else {
        let prev_content_h = (prev_client_h - inset).max(1.0);
        let cur_content_h = (client_h - inset).max(1.0);
        let rel_w = (client_w - prev_client_w).abs() / prev_client_w.max(1.0);
        let rel_h = (cur_content_h - prev_content_h).abs() / prev_content_h;
        if rel_w >= rel_h {
            let w = client_w.max(min_cw);
            (w, (w / a + inset).round())
        } else {
            let content_h = cur_content_h.max(min_content_h);
            ((content_h * a).round(), (content_h + inset).round())
        }
    };

    if cw < min_cw {
        cw = min_cw;
        ch = (cw / a + inset).round();
    }
    if ch < min_ch {
        ch = min_ch;
        cw = ((ch - inset).max(1.0) * a).round();
    }

    let out_w = (cw.round().max(1.0) as i32).saturating_add(fw);
    let out_h = (ch.round().max(1.0) as i32).saturating_add(fh);

    let (left, right) = if has_left {
        (proposed.right.saturating_sub(out_w), proposed.right)
    } else {
        (proposed.left, proposed.left.saturating_add(out_w))
    };
    let (top, bottom) = if has_top {
        (proposed.bottom.saturating_sub(out_h), proposed.bottom)
    } else {
        (proposed.top, proposed.top.saturating_add(out_h))
    };

    Win32Rect {
        left,
        top,
        right,
        bottom,
    }
}

#[cfg(any(target_os = "windows", test))]
fn is_win32_touch_synthesized_mouse(extra_info: isize) -> bool {
    // Microsoft 官方文档规范：触摸合成的传统鼠标消息 GetMessageExtraInfo() 高 24 位为 MI_WP_SIGNATURE，
    // 且低字节 0x80 位为 1（0 表示触控笔，1 表示手指触控）。
    const MI_WP_SIGNATURE: u32 = 0xFF51_5700;
    const SIGNATURE_MASK: u32 = 0xFFFF_FF00;
    const TOUCH_FLAG: u32 = 0x80;
    let low = extra_info as u32;
    (low & SIGNATURE_MASK) == MI_WP_SIGNATURE && (low & TOUCH_FLAG) != 0
}

/// Windows 窗口子类与事件循环之间的无锁原子共享态（避免在 `WndProc` 重入时发生任何锁竞争）。
#[cfg(any(target_os = "windows", test))]
struct Win32WindowHookState {
    borderless: AtomicBool,
    keep_aspect_bits: AtomicU32,
    top_inset_bits: AtomicU32,
    fullscreen: AtomicBool,
    min_inner_w: AtomicU32,
    min_inner_h: AtomicU32,
    pending_external_maximize: AtomicBool,
    last_wheel_had_ctrl: AtomicBool,
    saw_native_touch: AtomicBool,
}

#[cfg(any(target_os = "windows", test))]
impl Win32WindowHookState {
    fn new(borderless: bool) -> Self {
        Self {
            borderless: AtomicBool::new(borderless),
            keep_aspect_bits: AtomicU32::new(0),
            top_inset_bits: AtomicU32::new(0.0_f32.to_bits()),
            fullscreen: AtomicBool::new(false),
            min_inner_w: AtomicU32::new(800),
            min_inner_h: AtomicU32::new(450),
            pending_external_maximize: AtomicBool::new(false),
            last_wheel_had_ctrl: AtomicBool::new(false),
            saw_native_touch: AtomicBool::new(false),
        }
    }

    fn set_keep_aspect(&self, aspect: Option<f32>) {
        let bits = sanitize_aspect(aspect).map_or(0, f32::to_bits);
        self.keep_aspect_bits.store(bits, Ordering::Release);
    }

    fn active_keep_aspect(&self) -> Option<f32> {
        if self.fullscreen.load(Ordering::Acquire) {
            return None;
        }
        let bits = self.keep_aspect_bits.load(Ordering::Acquire);
        if bits == 0 {
            None
        } else {
            sanitize_aspect(Some(f32::from_bits(bits)))
        }
    }

    fn set_top_inset_px(&self, inset: f32) {
        let safe = if inset.is_finite() && inset > 0.0 {
            inset
        } else {
            0.0
        };
        self.top_inset_bits.store(safe.to_bits(), Ordering::Release);
    }

    fn top_inset_px(&self) -> f32 {
        if self.fullscreen.load(Ordering::Acquire) {
            return 0.0;
        }
        let v = f32::from_bits(self.top_inset_bits.load(Ordering::Acquire));
        if v.is_finite() && v > 0.0 { v } else { 0.0 }
    }

    fn set_fullscreen(&self, fs: bool) {
        self.fullscreen.store(fs, Ordering::Release);
    }

    fn set_min_inner_size(&self, w: u32, h: u32) {
        self.min_inner_w.store(w.max(1), Ordering::Release);
        self.min_inner_h.store(h.max(1), Ordering::Release);
    }

    fn min_inner_size(&self) -> (u32, u32) {
        (
            self.min_inner_w.load(Ordering::Acquire).max(1),
            self.min_inner_h.load(Ordering::Acquire).max(1),
        )
    }

    fn mark_pending_external_maximize(&self) {
        self.pending_external_maximize
            .store(true, Ordering::Release);
    }

    fn take_pending_external_maximize(&self) -> bool {
        self.pending_external_maximize
            .swap(false, Ordering::AcqRel)
    }

    fn set_wheel_had_ctrl(&self, had_ctrl: bool) {
        self.last_wheel_had_ctrl.store(had_ctrl, Ordering::Release);
    }

    fn take_wheel_had_ctrl(&self) -> bool {
        self.last_wheel_had_ctrl.swap(false, Ordering::AcqRel)
    }

    fn mark_native_touch(&self) {
        self.saw_native_touch.store(true, Ordering::Release);
    }

    fn has_seen_native_touch(&self) -> bool {
        self.saw_native_touch.load(Ordering::Acquire)
    }
}

/// Windows 窗口物理区域裁切缓存键（窗口外框坐标系 `[left, top, right, bottom]`，已裁切至窗口内并排序去重）。
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct Win32WindowCutoutKey {
    win_w: i32,
    win_h: i32,
    rects: Vec<[i32; 4]>,
}

/// Windows 窗口区域裁切状态机更新动作。
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum Win32CutoutRegionAction {
    /// 与已应用状态一致，跳过 `SetWindowRgn` 避免无谓重绘。
    NoChange,
    /// 解除区域裁切（`SetWindowRgn(hwnd, NULL, TRUE)`），恢复完整矩形窗口。
    ResetToFullRect,
    /// 应用新的窗口裁切区域（整窗矩形逐一减去 `key.rects`）。
    Apply(Win32WindowCutoutKey),
}

/// 将客户区物理像素镂空矩形 `[x, y, w, h]` 换算到窗口外框坐标系 `[left, top, right, bottom]`，
/// 裁切到 `[0, win_w] × [0, win_h]` 内，剔除零/负面积矩形，并排序去重以保证缓存命中稳定。
#[cfg(any(target_os = "windows", test))]
fn normalize_win32_cutout_rects(
    win_w: i32,
    win_h: i32,
    client_offset: (i32, i32),
    raw_rects: &[[i32; 4]],
) -> Vec<[i32; 4]> {
    if win_w <= 0 || win_h <= 0 || raw_rects.is_empty() {
        return Vec::new();
    }
    let (ox, oy) = client_offset;
    let mut out = Vec::with_capacity(raw_rects.len());
    for &[x, y, w, h] in raw_rects {
        if w <= 0 || h <= 0 {
            continue;
        }
        let left = x.saturating_add(ox).clamp(0, win_w);
        let top = y.saturating_add(oy).clamp(0, win_h);
        let right = x.saturating_add(w).saturating_add(ox).clamp(0, win_w);
        let bottom = y.saturating_add(h).saturating_add(oy).clamp(0, win_h);
        if right > left && bottom > top {
            out.push([left, top, right, bottom]);
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// 规划本次同步是否需要调用 `SetWindowRgn`（含全屏自动解除、空矩形恢复与缓存短路）。
#[cfg(any(target_os = "windows", test))]
fn plan_win32_cutout_region_update(
    applied: &Option<Win32WindowCutoutKey>,
    true_borderless: bool,
    is_fullscreen: bool,
    win_w: i32,
    win_h: i32,
    client_offset: (i32, i32),
    raw_rects: &[[i32; 4]],
) -> Win32CutoutRegionAction {
    if !true_borderless || is_fullscreen || win_w <= 0 || win_h <= 0 {
        return if applied.is_some() {
            Win32CutoutRegionAction::ResetToFullRect
        } else {
            Win32CutoutRegionAction::NoChange
        };
    }
    let rects = normalize_win32_cutout_rects(win_w, win_h, client_offset, raw_rects);
    if rects.is_empty() {
        return if applied.is_some() {
            Win32CutoutRegionAction::ResetToFullRect
        } else {
            Win32CutoutRegionAction::NoChange
        };
    }
    let next = Win32WindowCutoutKey {
        win_w,
        win_h,
        rects,
    };
    if applied.as_ref() == Some(&next) {
        Win32CutoutRegionAction::NoChange
    } else {
        Win32CutoutRegionAction::Apply(next)
    }
}

/// Windows 窗口子类钩子：
/// 1. `WM_SYSCOMMAND(SC_MAXIMIZE)`：启用 `keep_aspect` 且非全屏时直接拦截系统原生最大化（含 `Win+Up` / 系统菜单最大化），
///    通知宿主切换为等比居中最大化矩形，彻底杜绝原生破比例闪屏与黑边；
/// 2. `WM_GETMINMAXINFO`：无边框窗口贴合 `rcWork`（含自动隐藏任务栏 1px 触发边），启用 `keep_aspect` 时进一步将
///    `ptMaxPosition` / `ptMaxSize` 收敛至等比居中矩形，绝不缩小 `ptMaxTrackSize` 以保证全屏覆盖完整屏幕；
/// 3. `WM_SIZING`：拖拽边框/四角期间实时按 `keep_aspect` 扣除自定义顶栏高度约束窗口尺寸；
/// 4. `WM_NCDESTROY`：自动摘除 subclass 并释放共享态 `Arc`，兼容 `gnu` 与 `msvc`。
#[cfg(target_os = "windows")]
mod win_borderless {
    use core::mem::size_of;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    use super::{
        Win32AutoHideTaskbarEdge, Win32Rect, Win32WindowHookState, adjust_win32_sizing_rect,
        compute_win32_aspect_locked_minmax, compute_win32_borderless_minmax,
        is_win32_touch_synthesized_mouse,
    };

    const WM_GETMINMAXINFO: u32 = 0x0024;
    const WM_NCDESTROY: u32 = 0x0082;
    const WM_SYSCOMMAND: u32 = 0x0112;
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;
    const WM_RBUTTONDOWN: u32 = 0x0204;
    const WM_RBUTTONUP: u32 = 0x0205;
    const WM_RBUTTONDBLCLK: u32 = 0x0206;
    const WM_MOUSEWHEEL: u32 = 0x020A;
    const WM_SIZING: u32 = 0x0214;
    const WM_TOUCH: u32 = 0x0240;
    const WM_POINTERUPDATE: u32 = 0x0245;
    const WM_POINTERDOWN: u32 = 0x0246;
    const WM_POINTERUP: u32 = 0x0247;
    const MK_CONTROL: usize = 0x0008;
    const SC_MAXIMIZE: usize = 0xF030;
    const MONITOR_DEFAULTTONEAREST: u32 = 2;

    const ABM_GETSTATE: u32 = 0x0000_0004;
    const ABM_GETTASKBARPOS: u32 = 0x0000_0005;
    const ABS_AUTOHIDE: usize = 0x0000_0001;
    const ABE_LEFT: u32 = 0;
    const ABE_TOP: u32 = 1;
    const ABE_RIGHT: u32 = 2;
    const ABE_BOTTOM: u32 = 3;

    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_DONOTROUND: u32 = 1;
    const RGN_DIFF: i32 = 4;
    const RGN_ERROR: i32 = 0;
    const NULLREGION: i32 = 1;

    const BORDERLESS_SUBCLASS_ID: usize = 0x5341_4B49;

    type SubclassProc = unsafe extern "system" fn(
        hwnd: isize,
        u_msg: u32,
        w_param: usize,
        l_param: isize,
        u_id_subclass: usize,
        dw_ref_data: usize,
    ) -> isize;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct MinMaxInfo {
        pt_reserved: Point,
        pt_max_size: Point,
        pt_max_position: Point,
        pt_min_track_size: Point,
        pt_max_track_size: Point,
    }

    #[repr(C)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: Rect,
        rc_work: Rect,
        dw_flags: u32,
    }

    #[repr(C)]
    struct AppBarData {
        cb_size: u32,
        h_wnd: isize,
        u_callback_message: u32,
        u_edge: u32,
        rc: Rect,
        l_param: isize,
    }

    #[link(name = "comctl32")]
    unsafe extern "system" {
        fn SetWindowSubclass(
            h_wnd: isize,
            pfn_subclass: Option<SubclassProc>,
            u_id_subclass: usize,
            dw_ref_data: usize,
        ) -> i32;
        fn DefSubclassProc(hwnd: isize, u_msg: u32, w_param: usize, l_param: isize) -> isize;
        fn RemoveWindowSubclass(
            h_wnd: isize,
            pfn_subclass: Option<SubclassProc>,
            u_id_subclass: usize,
        ) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn MonitorFromWindow(hwnd: isize, dw_flags: u32) -> isize;
        fn GetMonitorInfoW(h_monitor: isize, lpmi: *mut MonitorInfo) -> i32;
        fn GetWindowRect(hwnd: isize, lp_rect: *mut Rect) -> i32;
        fn GetClientRect(hwnd: isize, lp_rect: *mut Rect) -> i32;
        fn ClientToScreen(hwnd: isize, lp_point: *mut Point) -> i32;
        fn SetWindowRgn(hwnd: isize, h_rgn: isize, b_redraw: i32) -> i32;
        fn InvalidateRect(hwnd: isize, lp_rect: *const Rect, b_erase: i32) -> i32;
        fn GetMessageExtraInfo() -> isize;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateRectRgn(x1: i32, y1: i32, x2: i32, y2: i32) -> isize;
        fn CombineRgn(hrgn_dst: isize, hrgn_src1: isize, hrgn_src2: isize, i_mode: i32) -> i32;
        fn DeleteObject(ho: isize) -> i32;
    }

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            dw_attribute: u32,
            pv_attribute: *const core::ffi::c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHAppBarMessage(dw_message: u32, p_data: *mut AppBarData) -> usize;
    }

    fn hwnd_from_window(window: &Window) -> Option<isize> {
        let handle = window.window_handle().ok()?;
        match handle.as_raw() {
            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
            _ => None,
        }
    }

    fn query_monitor_rects(hwnd: isize) -> Option<(Win32Rect, Win32Rect)> {
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if monitor == 0 {
            return None;
        }
        let mut info = MonitorInfo {
            cb_size: size_of::<MonitorInfo>() as u32,
            rc_monitor: Rect::default(),
            rc_work: Rect::default(),
            dw_flags: 0,
        };
        if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
            return None;
        }
        let rc_monitor = Win32Rect {
            left: info.rc_monitor.left,
            top: info.rc_monitor.top,
            right: info.rc_monitor.right,
            bottom: info.rc_monitor.bottom,
        };
        let rc_work = Win32Rect {
            left: info.rc_work.left,
            top: info.rc_work.top,
            right: info.rc_work.right,
            bottom: info.rc_work.bottom,
        };
        Some((rc_monitor, rc_work))
    }

    fn query_window_frame_overhead(hwnd: isize) -> (i32, i32) {
        let mut win_rect = Rect::default();
        let mut client_rect = Rect::default();
        if unsafe { GetWindowRect(hwnd, &mut win_rect) } == 0
            || unsafe { GetClientRect(hwnd, &mut client_rect) } == 0
        {
            return (0, 0);
        }
        let ow = win_rect.right.saturating_sub(win_rect.left);
        let oh = win_rect.bottom.saturating_sub(win_rect.top);
        let cw = client_rect.right.saturating_sub(client_rect.left);
        let ch = client_rect.bottom.saturating_sub(client_rect.top);
        if ow >= cw && oh >= ch && cw > 0 && ch > 0 {
            (ow - cw, oh - ch)
        } else {
            (0, 0)
        }
    }

    fn detect_auto_hide_taskbar_edge() -> Win32AutoHideTaskbarEdge {
        let mut state_data = AppBarData {
            cb_size: size_of::<AppBarData>() as u32,
            h_wnd: 0,
            u_callback_message: 0,
            u_edge: 0,
            rc: Rect::default(),
            l_param: 0,
        };
        let state = unsafe { SHAppBarMessage(ABM_GETSTATE, &mut state_data) };
        if (state & ABS_AUTOHIDE) == 0 {
            return Win32AutoHideTaskbarEdge::None;
        }

        let mut pos_data = AppBarData {
            cb_size: size_of::<AppBarData>() as u32,
            h_wnd: 0,
            u_callback_message: 0,
            u_edge: ABE_BOTTOM,
            rc: Rect::default(),
            l_param: 0,
        };
        if unsafe { SHAppBarMessage(ABM_GETTASKBARPOS, &mut pos_data) } != 0 {
            match pos_data.u_edge {
                ABE_LEFT => Win32AutoHideTaskbarEdge::Left,
                ABE_TOP => Win32AutoHideTaskbarEdge::Top,
                ABE_RIGHT => Win32AutoHideTaskbarEdge::Right,
                ABE_BOTTOM => Win32AutoHideTaskbarEdge::Bottom,
                _ => Win32AutoHideTaskbarEdge::Bottom,
            }
        } else {
            Win32AutoHideTaskbarEdge::Bottom
        }
    }

    unsafe extern "system" fn borderless_subclass_proc(
        hwnd: isize,
        u_msg: u32,
        w_param: usize,
        l_param: isize,
        u_id_subclass: usize,
        dw_ref_data: usize,
    ) -> isize {
        if u_msg == WM_NCDESTROY {
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(borderless_subclass_proc), u_id_subclass);
                if dw_ref_data != 0 {
                    drop(Arc::from_raw(dw_ref_data as *const Win32WindowHookState));
                }
                return DefSubclassProc(hwnd, u_msg, w_param, l_param);
            }
        }
        let state = if dw_ref_data != 0 {
            Some(unsafe { &*(dw_ref_data as *const Win32WindowHookState) })
        } else {
            None
        };

        // Windows 精确触控板双指捏合以 WM_MOUSEWHEEL + MK_CONTROL 派发（且不按物理 VK_CONTROL），
        // winit 只解析 HIWORD(wParam) 滚轮值而丢弃 MK_CONTROL，故在此记录标志交由 MouseWheel 分流至 on_pinch。
        if u_msg == WM_MOUSEWHEEL {
            if let Some(st) = state {
                st.set_wheel_had_ctrl((w_param & MK_CONTROL) != 0);
            }
        }

        // 记录原生触屏消息已到达，后续屏蔽系统为同一手指额外合成的传统鼠标消息，防止双指捏合串扰/双击误触。
        if matches!(
            u_msg,
            WM_TOUCH | WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP
        ) {
            if let Some(st) = state {
                st.mark_native_touch();
            }
        } else if matches!(
            u_msg,
            WM_MOUSEMOVE
                | WM_LBUTTONDOWN
                | WM_LBUTTONUP
                | WM_LBUTTONDBLCLK
                | WM_RBUTTONDOWN
                | WM_RBUTTONUP
                | WM_RBUTTONDBLCLK
        ) {
            if let Some(st) = state {
                if st.has_seen_native_touch()
                    && is_win32_touch_synthesized_mouse(unsafe { GetMessageExtraInfo() })
                {
                    return 0;
                }
            }
        }

        if u_msg == WM_SYSCOMMAND && (w_param & 0xFFF0) == SC_MAXIMIZE {
            if let Some(st) = state {
                if st.active_keep_aspect().is_some() {
                    st.mark_pending_external_maximize();
                    unsafe {
                        let _ = InvalidateRect(hwnd, core::ptr::null(), 0);
                    }
                    return 0;
                }
            }
        }

        if u_msg == WM_SIZING && l_param != 0 {
            if let Some(st) = state {
                if let Some(aspect) = st.active_keep_aspect() {
                    let mut cur_rect = Rect::default();
                    let proposed_ptr = l_param as *mut Rect;
                    let proposed_raw = unsafe { *proposed_ptr };
                    let prev_raw = if unsafe { GetWindowRect(hwnd, &mut cur_rect) } != 0 {
                        cur_rect
                    } else {
                        proposed_raw
                    };
                    let frame_overhead = if st.borderless.load(Ordering::Acquire) {
                        (0, 0)
                    } else {
                        query_window_frame_overhead(hwnd)
                    };
                    let adjusted = adjust_win32_sizing_rect(
                        w_param,
                        Win32Rect {
                            left: proposed_raw.left,
                            top: proposed_raw.top,
                            right: proposed_raw.right,
                            bottom: proposed_raw.bottom,
                        },
                        Win32Rect {
                            left: prev_raw.left,
                            top: prev_raw.top,
                            right: prev_raw.right,
                            bottom: prev_raw.bottom,
                        },
                        aspect,
                        st.top_inset_px(),
                        frame_overhead,
                        st.min_inner_size(),
                    );
                    unsafe {
                        *proposed_ptr = Rect {
                            left: adjusted.left,
                            top: adjusted.top,
                            right: adjusted.right,
                            bottom: adjusted.bottom,
                        };
                    }
                    return 1;
                }
            }
        }

        if u_msg == WM_GETMINMAXINFO && l_param != 0 {
            // 先让 winit 原生过程填充 ptMinTrackSize（最小窗口尺寸）与默认追踪上限
            let res = unsafe { DefSubclassProc(hwnd, u_msg, w_param, l_param) };
            let is_borderless = state.is_none_or(|st| st.borderless.load(Ordering::Acquire));
            let active_aspect = state.and_then(|st| st.active_keep_aspect());
            if !is_borderless && active_aspect.is_none() {
                return res;
            }
            if let Some((rc_monitor, rc_work)) = query_monitor_rects(hwnd) {
                let auto_hide_edge = if rc_work == rc_monitor {
                    detect_auto_hide_taskbar_edge()
                } else {
                    Win32AutoHideTaskbarEdge::None
                };
                let top_inset = state.map_or(0.0, |st| st.top_inset_px());
                let frame_overhead = if is_borderless {
                    (0, 0)
                } else {
                    query_window_frame_overhead(hwnd)
                };
                if let Some(minmax) = compute_win32_aspect_locked_minmax(
                    rc_monitor,
                    rc_work,
                    auto_hide_edge,
                    active_aspect,
                    top_inset,
                    frame_overhead,
                ) {
                    let mmi = l_param as *mut MinMaxInfo;
                    unsafe {
                        (*mmi).pt_max_position = Point {
                            x: minmax.max_position.0,
                            y: minmax.max_position.1,
                        };
                        (*mmi).pt_max_size = Point {
                            x: minmax.max_size.0,
                            y: minmax.max_size.1,
                        };
                    }
                }
            }
            return res;
        }
        unsafe { DefSubclassProc(hwnd, u_msg, w_param, l_param) }
    }

    pub fn install_borderless_maximize_subclass(
        window: &Window,
        borderless: bool,
    ) -> Option<Arc<Win32WindowHookState>> {
        let hwnd = hwnd_from_window(window)?;
        let state = Arc::new(Win32WindowHookState::new(borderless));
        let raw = Arc::into_raw(Arc::clone(&state)) as usize;
        let ok = unsafe {
            SetWindowSubclass(
                hwnd,
                Some(borderless_subclass_proc),
                BORDERLESS_SUBCLASS_ID,
                raw,
            ) != 0
        };
        if ok {
            Some(state)
        } else {
            unsafe {
                drop(Arc::from_raw(raw as *const Win32WindowHookState));
            }
            None
        }
    }

    pub fn monitor_work_area(window: &Window) -> Option<((i32, i32), (u32, u32))> {
        let hwnd = hwnd_from_window(window)?;
        let (rc_monitor, rc_work) = query_monitor_rects(hwnd)?;
        let auto_hide_edge = if rc_work == rc_monitor {
            detect_auto_hide_taskbar_edge()
        } else {
            Win32AutoHideTaskbarEdge::None
        };
        let minmax = compute_win32_borderless_minmax(rc_monitor, rc_work, auto_hide_edge)?;
        let origin_x = rc_monitor.left.saturating_add(minmax.max_position.0);
        let origin_y = rc_monitor.top.saturating_add(minmax.max_position.1);
        let w = minmax.max_size.0;
        let h = minmax.max_size.1;
        if w > 0 && h > 0 {
            Some(((origin_x, origin_y), (w as u32, h as u32)))
        } else {
            None
        }
    }

    /// 禁用 Windows 11 系统默认 DWM 圆角，使像素风无边框窗口保持锐利直角与精准镂空轮廓。
    pub fn disable_window_corner_rounding(window: &Window) {
        let Some(hwnd) = hwnd_from_window(window) else {
            return;
        };
        let pref: u32 = DWMWCP_DONOTROUND;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&pref as *const u32).cast::<core::ffi::c_void>(),
                size_of::<u32>() as u32,
            );
        }
    }

    /// 查询窗口外框物理尺寸 `(win_w, win_h)` 与客户区 `(0, 0)` 相对窗口外框左上角的像素偏移 `(ox, oy)`。
    /// 在 `true_borderless`（`WM_NCCALCSIZE = 0`）下偏移通常为 `(0, 0)`；若存在非客户区边框则自动精确补偿。
    pub fn query_window_cutout_geometry(window: &Window) -> Option<(i32, i32, (i32, i32))> {
        let hwnd = hwnd_from_window(window)?;
        let mut win_rect = Rect::default();
        if unsafe { GetWindowRect(hwnd, &mut win_rect) } == 0 {
            return None;
        }
        let win_w = win_rect.right.saturating_sub(win_rect.left);
        let win_h = win_rect.bottom.saturating_sub(win_rect.top);
        if win_w <= 0 || win_h <= 0 {
            return None;
        }
        let mut client_origin = Point { x: 0, y: 0 };
        let client_offset = if unsafe { ClientToScreen(hwnd, &mut client_origin) } != 0 {
            (
                client_origin.x.saturating_sub(win_rect.left),
                client_origin.y.saturating_sub(win_rect.top),
            )
        } else {
            (0, 0)
        };
        Some((win_w, win_h, client_offset))
    }

    /// 通过原生 Win32 `SetWindowRgn` 将整窗矩形逐一减去 `cutout_rects`（窗口外框坐标 `[left, top, right, bottom]`），
    /// 实现跨 DX12/Vulkan/GL 全部后端生效的零显存真镂空与点击穿透。
    /// `SetWindowRgn` 成功后由 Win32 接管 `region` 句柄所有权（严禁再次 `DeleteObject`）；失败时立即释放避免泄漏。
    pub fn apply_window_cutout_region(
        window: &Window,
        win_w: i32,
        win_h: i32,
        cutout_rects: &[[i32; 4]],
    ) -> bool {
        let Some(hwnd) = hwnd_from_window(window) else {
            return false;
        };
        if win_w <= 0 || win_h <= 0 || cutout_rects.is_empty() {
            return false;
        }
        let region = unsafe { CreateRectRgn(0, 0, win_w, win_h) };
        if region == 0 {
            return false;
        }
        for &[left, top, right, bottom] in cutout_rects {
            let cut = unsafe { CreateRectRgn(left, top, right, bottom) };
            if cut == 0 {
                unsafe {
                    let _ = DeleteObject(region);
                }
                return false;
            }
            let kind = unsafe { CombineRgn(region, region, cut, RGN_DIFF) };
            unsafe {
                let _ = DeleteObject(cut);
            }
            if kind == RGN_ERROR || kind == NULLREGION {
                unsafe {
                    let _ = DeleteObject(region);
                }
                return false;
            }
        }
        let ok = unsafe { SetWindowRgn(hwnd, region, 1) != 0 };
        if !ok {
            unsafe {
                let _ = DeleteObject(region);
            }
        }
        ok
    }

    /// 清除自定义窗口裁切区域，恢复常规完整矩形窗口。
    pub fn reset_window_cutout_region(window: &Window) -> bool {
        let Some(hwnd) = hwnd_from_window(window) else {
            return false;
        };
        unsafe { SetWindowRgn(hwnd, 0, 1) != 0 }
    }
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
    cached_monitor_hz: u32,
    monitor_hz_dirty: bool,
    last_monitor_hz_refresh: Instant,
    next_frame_deadline: Option<Instant>,
    force_redraw_now: bool,
    promoted_backend: bool,
    backend_overridden_by_cli: bool,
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
    restore_maximized_after_fullscreen: bool,
    aspect_max_restore_rect: Option<(PhysicalPosition<i32>, PhysicalSize<u32>)>,
    last_normal_window_rect: Option<(PhysicalPosition<i32>, PhysicalSize<u32>)>,
    aspect_maximized_size: Option<(u32, u32)>,
    last_window_fullscreen: Option<bool>,
    fullscreen_transition_until: Option<Instant>,
    last_resize_edge_cursor: Option<ResizeDirection>,
    custom_cursor_cache: HashMap<(CustomCursorId, u32), Option<CustomCursor>>,
    applied_cursor: Option<(AppCursor, u32)>,
    keep_aspect: Option<f32>,
    aspect_override: Option<f32>,
    last_controller_keep_aspect: Option<f32>,
    last_window_size: (u32, u32),
    last_aspect_enforced_size: Option<(u32, u32)>,
    last_aspect_request_at: Option<Instant>,
    aspect_enforce_streak: u8,
    pending_keep_aspect_enforce: bool,
    active_manual_resize: Option<ManualResizeState>,
    touch_tracker: MultiTouchTracker,
    #[cfg(target_os = "macos")]
    last_macos_content_aspect: Option<Option<f32>>,
    #[cfg(target_os = "windows")]
    win32_hook_state: Option<Arc<Win32WindowHookState>>,
    #[cfg(target_os = "windows")]
    win32_applied_cutout: Option<Win32WindowCutoutKey>,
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

    fn uses_custom_maximize(&self) -> bool {
        self.keep_aspect.is_some() || self.is_macos_true_borderless()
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

    fn resolve_content_top_inset_px(
        &self,
        inner_w_px: u32,
        inner_h_px: u32,
        scale_factor: f64,
    ) -> f32 {
        if self.is_effectively_fullscreen() {
            return 0.0;
        }
        if let Some(inset) = self
            .controller
            .content_top_inset_px_for_size(inner_w_px, inner_h_px, scale_factor)
        {
            if inset.is_finite() && inset >= 0.0 {
                return inset;
            }
        }
        self.current_content_top_inset_px()
    }

    fn take_win32_wheel_had_ctrl(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.win32_hook_state
                .as_ref()
                .is_some_and(|st| st.take_wheel_had_ctrl())
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    fn sync_win32_hook_state(&mut self) {
        #[cfg(target_os = "windows")]
        if let Some(hook) = &self.win32_hook_state {
            let fullscreen = self.is_effectively_fullscreen();
            hook.set_fullscreen(fullscreen);
            hook.set_keep_aspect(self.keep_aspect);
            hook.set_top_inset_px(self.current_content_top_inset_px());
            if let Some(gpu) = &self.gpu {
                let sf = gpu.window.scale_factor().max(1.0);
                hook.set_min_inner_size(
                    (800.0 * sf).round().max(1.0) as u32,
                    (450.0 * sf).round().max(1.0) as u32,
                );
            }
        }
        self.sync_macos_window_aspect_ratio();
    }

    fn sync_macos_window_aspect_ratio(&mut self) {
        #[cfg(target_os = "macos")]
        {
            let target = if self.is_effectively_fullscreen()
                || self.current_content_top_inset_px() > 0.5
            {
                None
            } else {
                sanitize_aspect(self.keep_aspect)
            };
            let unchanged = match (self.last_macos_content_aspect, target) {
                (Some(None), None) => true,
                (Some(Some(prev)), Some(next)) => (prev - next).abs() <= 1e-4,
                _ => false,
            };
            if unchanged {
                return;
            }
            let Some(window) = self.gpu.as_ref().map(|gpu| Arc::clone(&gpu.window)) else {
                return;
            };
            if apply_macos_window_content_aspect_ratio(&window, target) {
                self.last_macos_content_aspect = Some(target);
            }
        }
    }

    fn sync_win32_window_cutout_region(&mut self) {
        #[cfg(target_os = "windows")]
        {
            let Some(window) = self.gpu.as_ref().map(|gpu| Arc::clone(&gpu.window)) else {
                return;
            };
            let true_borderless = self.controller.true_borderless_chrome();
            let is_fullscreen = self.is_effectively_fullscreen();
            let inner = window.inner_size();
            let scale_factor = window.scale_factor().max(1.0);
            let (win_w, win_h, client_offset) =
                if true_borderless && !is_fullscreen && inner.width > 0 && inner.height > 0 {
                    win_borderless::query_window_cutout_geometry(&window).unwrap_or((
                        inner.width as i32,
                        inner.height as i32,
                        (0, 0),
                    ))
                } else {
                    (0, 0, (0, 0))
                };
            let raw_rects = if true_borderless && !is_fullscreen && win_w > 0 && win_h > 0 {
                self.controller
                    .window_cutout_rects_px(inner.width, inner.height, scale_factor)
            } else {
                Vec::new()
            };
            match plan_win32_cutout_region_update(
                &self.win32_applied_cutout,
                true_borderless,
                is_fullscreen,
                win_w,
                win_h,
                client_offset,
                &raw_rects,
            ) {
                Win32CutoutRegionAction::NoChange => {}
                Win32CutoutRegionAction::ResetToFullRect => {
                    if win_borderless::reset_window_cutout_region(&window) {
                        self.win32_applied_cutout = None;
                    }
                }
                Win32CutoutRegionAction::Apply(next) => {
                    if win_borderless::apply_window_cutout_region(
                        &window,
                        next.win_w,
                        next.win_h,
                        &next.rects,
                    ) {
                        self.win32_applied_cutout = Some(next);
                    }
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn handle_pending_win32_external_maximize(&mut self) {
        let triggered = self
            .win32_hook_state
            .as_ref()
            .is_some_and(|hook| hook.take_pending_external_maximize());
        if triggered && !self.is_effectively_fullscreen() {
            self.sync_keep_aspect_from_controller();
            if self.uses_custom_maximize() {
                self.toggle_aspect_locked_maximize();
            }
        }
    }

    fn compute_aspect_locked_maximized_rect_for_window(
        &self,
        window: &Window,
    ) -> Option<(PhysicalPosition<i32>, PhysicalSize<u32>)> {
        let (work_origin, work_size) = borderless_visible_work_area(window)?;
        let scale_factor = window.scale_factor().max(1.0);
        let frame_overhead = window_frame_overhead(window);
        let fallback_inset = self.current_content_top_inset_px();
        Some(compute_aspect_locked_maximized_rect(
            work_origin,
            work_size,
            self.keep_aspect,
            frame_overhead,
            |w, h| {
                self.controller
                    .content_top_inset_px_for_size(w, h, scale_factor)
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .unwrap_or(fallback_inset)
            },
        ))
    }

    fn enter_aspect_locked_maximize(&mut self, record_restore_rect: bool) {
        if self.is_effectively_fullscreen() {
            return;
        }
        self.sync_keep_aspect_from_controller();
        let Some(window) = self.gpu.as_ref().map(|gpu| Arc::clone(&gpu.window)) else {
            return;
        };
        let os_maximized = window.is_maximized();
        if record_restore_rect && !self.window_maximized {
            if !os_maximized {
                if let Ok(pos) = window.outer_position() {
                    let size = window.inner_size();
                    if size.width > 0 && size.height > 0 {
                        self.aspect_max_restore_rect = Some((pos, size));
                    }
                }
            } else if self.aspect_max_restore_rect.is_none() {
                if let Some(prev_rect) = self.last_normal_window_rect {
                    self.aspect_max_restore_rect = Some(prev_rect);
                }
            }
        }
        let Some((target_pos, target_size)) =
            self.compute_aspect_locked_maximized_rect_for_window(&window)
        else {
            return;
        };
        let sf = window.scale_factor().max(1.0) as f32;
        let tol = 2.0_f32.max(sf.ceil()) as u32;
        let cur_size = window.inner_size();
        let cur_pos = window.outer_position().ok();
        let already_aligned = cur_size.width.abs_diff(target_size.width) <= tol
            && cur_size.height.abs_diff(target_size.height) <= tol
            && cur_pos.is_some_and(|p| {
                p.x.abs_diff(target_pos.x) <= tol && p.y.abs_diff(target_pos.y) <= tol
            });
        // 绝不调用 OS 原生 set_maximized(true)；若外部（Windows Aero Snap / Win+Up）触发了原生最大化，先撤销再放置等比居中矩形；
        // macOS 原生 set_maximized(false) 会反向触发 [NSWindow zoom:] 造成缩回再放大的闪烁，直接调整目标矩形即可。
        if os_maximized && !cfg!(target_os = "macos") {
            window.set_maximized(false);
        }
        let was_maximized = self.window_maximized;
        self.window_maximized = true;
        self.restore_maximized_after_fullscreen = false;
        self.aspect_maximized_size = Some((target_size.width, target_size.height));
        self.active_manual_resize = None;
        self.last_aspect_enforced_size = Some((target_size.width, target_size.height));
        self.last_aspect_request_at = Some(Instant::now());
        self.aspect_enforce_streak = 0;
        if !already_aligned || os_maximized {
            // macOS 上 winit 的 set_outer_position 依赖当前 window.frame().size 翻转 Y 轴，
            // 必须先调整尺寸再设置左上角位置，全程零 setStyleMask: 调用。
            let _ = window.request_inner_size(target_size);
            window.set_outer_position(target_pos);
        }
        self.notify_resize_edge_cursor(None);
        if !was_maximized {
            self.controller.on_window_maximized_changed(true);
        }
        self.sync_win32_hook_state();
        self.sync_win32_window_cutout_region();
    }

    fn exit_aspect_locked_maximize(&mut self) {
        let Some(window) = self.gpu.as_ref().map(|gpu| Arc::clone(&gpu.window)) else {
            return;
        };
        if window.is_maximized() {
            window.set_maximized(false);
        }
        let was_maximized = self.window_maximized;
        self.window_maximized = false;
        self.aspect_maximized_size = None;
        self.restore_maximized_after_fullscreen = false;
        if let Some((saved_pos, saved_size)) = self.aspect_max_restore_rect.take() {
            let _ = window.request_inner_size(saved_size);
            window.set_outer_position(saved_pos);
        } else if let Some((prev_pos, prev_size)) = self.last_normal_window_rect {
            let _ = window.request_inner_size(prev_size);
            window.set_outer_position(prev_pos);
        } else {
            let (iw, ih) = self.controller.initial_size();
            let _ = window.request_inner_size(LogicalSize::new(iw as f64, ih as f64));
        }
        if was_maximized {
            self.controller.on_window_maximized_changed(false);
        }
        if self.keep_aspect.is_some() {
            self.pending_keep_aspect_enforce = true;
        }
        self.sync_win32_hook_state();
        self.sync_win32_window_cutout_region();
    }

    fn toggle_aspect_locked_maximize(&mut self) {
        if self.is_effectively_fullscreen() {
            return;
        }
        self.sync_keep_aspect_from_controller();
        if !self.window_maximized {
            self.enter_aspect_locked_maximize(true);
        } else {
            self.exit_aspect_locked_maximize();
        }
    }

    fn should_issue_aspect_resize(&mut self, tw: u32, th: u32) -> bool {
        let now = Instant::now();
        if let Some(last_at) = self.last_aspect_request_at {
            let elapsed = now.duration_since(last_at);
            if self.last_aspect_enforced_size == Some((tw, th))
                && elapsed < Duration::from_millis(250)
            {
                return false;
            }
            if elapsed < Duration::from_millis(180) {
                if self.aspect_enforce_streak >= 3 {
                    return false;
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
        true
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
            self.sync_win32_hook_state();
            self.sync_win32_window_cutout_region();
            if !changed
                && self.restore_maximized_after_fullscreen
                && !self.pending_aspect_ratio_resize
            {
                self.restore_maximized_after_fullscreen = false;
                self.sync_keep_aspect_from_controller();
                if self.uses_custom_maximize() {
                    self.enter_aspect_locked_maximize(false);
                } else if let Some(gpu) = &self.gpu {
                    self.window_maximized = true;
                    gpu.window.set_maximized(true);
                    self.controller.on_window_maximized_changed(true);
                }
            }
        }
    }

    fn should_show_system_cursor(&self) -> bool {
        resolve_system_cursor_visibility(
            self.window_focused,
            self.cursor_inside_window,
            self.effective_cursor_visible,
        )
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
        let should_show = self.should_show_system_cursor();
        if self.applied_cursor_visible != Some(should_show) {
            if let Some(gpu) = &self.gpu {
                gpu.window.set_cursor_visible(should_show);
                self.applied_cursor_visible = Some(should_show);
                if should_show {
                    self.applied_cursor = None;
                }
                self.force_redraw_now = true;
                gpu.window.request_redraw();
            }
        }
    }

    fn resolve_or_create_custom_cursor(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: CustomCursorId,
        scale_factor: f64,
        scale_key: u32,
    ) -> Option<CustomCursor> {
        let cache_key = (id, scale_key);
        if let Some(cached) = self.custom_cursor_cache.get(&cache_key) {
            return cached.clone();
        }
        let created = self
            .controller
            .native_cursor_image(id)
            .and_then(|img| {
                prepare_native_cursor_bitmap(&img, scale_factor, cfg!(target_os = "macos"))
            })
            .and_then(|bmp| {
                CustomCursor::from_rgba(
                    bmp.rgba,
                    bmp.width,
                    bmp.height,
                    bmp.hotspot_x,
                    bmp.hotspot_y,
                )
                .ok()
            })
            .map(|src| event_loop.create_custom_cursor(src));
        self.custom_cursor_cache.insert(cache_key, created.clone());
        created
    }

    fn sync_native_cursor(
        &mut self,
        event_loop: &ActiveEventLoop,
        scale_override: Option<f64>,
    ) {
        if !self.should_show_system_cursor() {
            return;
        }
        let Some(scale_factor) = scale_override
            .or_else(|| self.gpu.as_ref().map(|gpu| gpu.window.scale_factor()))
        else {
            return;
        };
        let scale_key = cursor_scale_cache_key(scale_factor, cfg!(target_os = "macos"));
        let desired = self.controller.desired_cursor(self.last_resize_edge_cursor);
        if self.applied_cursor == Some((desired, scale_key)) {
            return;
        }
        let winit_cursor = match desired {
            AppCursor::System(icon) => Cursor::Icon(icon),
            AppCursor::Custom { id, fallback } => {
                match self.resolve_or_create_custom_cursor(event_loop, id, scale_factor, scale_key)
                {
                    Some(custom) => Cursor::Custom(custom),
                    None => Cursor::Icon(fallback),
                }
            }
        };
        if let Some(gpu) = &self.gpu {
            gpu.window.set_cursor(winit_cursor);
            self.applied_cursor = Some((desired, scale_key));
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
            self.sync_win32_hook_state();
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
        let Some(window) = self.gpu.as_ref().map(|gpu| Arc::clone(&gpu.window)) else {
            return;
        };

        let mut saved_normal = None;
        if self.window_maximized || window.is_maximized() {
            if self.uses_custom_maximize() || self.aspect_maximized_size.is_some() {
                self.aspect_maximized_size = None;
                saved_normal = self.aspect_max_restore_rect.take();
            }
            if window.is_maximized() {
                window.set_maximized(false);
            }
            if self.window_maximized {
                self.window_maximized = false;
                self.controller.on_window_maximized_changed(false);
            }
        }

        let (base_pos, base_size) = if let Some((pos, size)) = saved_normal {
            ((pos.x, pos.y), (size.width, size.height))
        } else {
            let pos = window.outer_position().unwrap_or(PhysicalPosition::new(0, 0));
            let size = window.inner_size();
            ((pos.x, pos.y), (size.width, size.height))
        };
        let scale_factor = window.scale_factor().max(1.0);
        let sf = scale_factor as f32;
        let min_phys = ((800.0 * sf).round() as u32, (450.0 * sf).round() as u32);
        let frame_overhead = window_frame_overhead(&window);
        let visible_work_area = borderless_visible_work_area(&window);

        let mut cur_inset =
            self.resolve_content_top_inset_px(base_size.0, base_size.1, scale_factor);
        let mut best_rect = None;
        for _ in 0..4 {
            let Some(rect) = compute_aspect_ratio_preset_rect_with_frame(
                base_pos,
                base_size,
                target_aspect,
                cur_inset,
                frame_overhead,
                min_phys,
                visible_work_area,
            ) else {
                best_rect = None;
                break;
            };
            let next_inset =
                self.resolve_content_top_inset_px(rect.1.0, rect.1.1, scale_factor);
            best_rect = Some(rect);
            if (next_inset - cur_inset).abs() <= 0.05 {
                break;
            }
            cur_inset = next_inset;
        }

        if let Some(((new_x, new_y), (new_w, new_h))) = best_rect {
            self.last_aspect_enforced_size = Some((new_w, new_h));
            self.last_aspect_request_at = Some(Instant::now());
            self.aspect_enforce_streak = 0;
            let _ = window.request_inner_size(PhysicalSize::new(new_w, new_h));
            window.set_outer_position(PhysicalPosition::new(new_x, new_y));
        }
        self.pending_aspect_ratio_resize = false;
        self.sync_win32_hook_state();
    }

    fn enforce_keep_aspect(&mut self, cur_w: u32, cur_h: u32, prev_size: (u32, u32)) {
        self.sync_keep_aspect_from_controller();
        let Some(aspect) = self.keep_aspect else {
            return;
        };
        if self.active_manual_resize.is_some() || cur_w == 0 || cur_h == 0 {
            return;
        }
        // 仅在全屏模式下解除窗口比例锁定；非全屏窗口态（含等比最大化）始终严格锁定比例。
        if self.is_effectively_fullscreen() {
            return;
        }
        let Some(window) = self.gpu.as_ref().map(|gpu| Arc::clone(&gpu.window)) else {
            return;
        };

        // 双保险：若非全屏锁比例下 OS 外部强制进入原生最大化（Aero Snap / Win+Up / macOS Zoom），立即转为等比居中最大化
        if window.is_maximized() {
            if let Some((target_pos, target_size)) =
                self.compute_aspect_locked_maximized_rect_for_window(&window)
            {
                let sf = window.scale_factor().max(1.0) as f32;
                let tol = 2.0_f32.max(sf.ceil()) as u32;
                let cur_pos = window.outer_position().ok();
                let already_aligned = self.window_maximized
                    && cur_w.abs_diff(target_size.width) <= tol
                    && cur_h.abs_diff(target_size.height) <= tol
                    && cur_pos.is_some_and(|p| {
                        p.x.abs_diff(target_pos.x) <= tol && p.y.abs_diff(target_pos.y) <= tol
                    });
                if cfg!(target_os = "macos") && already_aligned {
                    self.aspect_maximized_size = Some((cur_w, cur_h));
                    return;
                }
            }
            self.enter_aspect_locked_maximize(true);
            return;
        }

        // 非全屏等比最大化态：若动态顶栏高度或比例发生变化，自动重新收敛至准确等比居中矩形
        if self.window_maximized {
            if let Some((target_pos, target_size)) =
                self.compute_aspect_locked_maximized_rect_for_window(&window)
            {
                let sf = window.scale_factor().max(1.0) as f32;
                let tol = 2.0_f32.max(sf.ceil()) as u32;
                if cur_w.abs_diff(target_size.width) <= tol
                    && cur_h.abs_diff(target_size.height) <= tol
                {
                    self.aspect_maximized_size = Some((cur_w, cur_h));
                    self.aspect_enforce_streak = 0;
                    self.last_aspect_enforced_size = None;
                    return;
                }
                if !self.should_issue_aspect_resize(target_size.width, target_size.height) {
                    return;
                }
                self.aspect_maximized_size = Some((target_size.width, target_size.height));
                let _ = window.request_inner_size(target_size);
                window.set_outer_position(target_pos);
            }
            return;
        }

        let scale_factor = window.scale_factor().max(1.0);
        let sf = scale_factor as f32;
        let min_phys = ((800.0 * sf).round() as u32, (450.0 * sf).round() as u32);
        let frame_overhead = window_frame_overhead(&window);
        let max_phys = borderless_visible_work_area(&window)
            .map(|(_, s)| {
                let fw = if frame_overhead.0 < s.0 / 2 {
                    frame_overhead.0
                } else {
                    0
                };
                let fh = if frame_overhead.1 < s.1 / 2 {
                    frame_overhead.1
                } else {
                    0
                };
                (s.0.saturating_sub(fw).max(1), s.1.saturating_sub(fh).max(1))
            })
            .or_else(|| {
                window.current_monitor().map(|m| {
                    let s = m.size();
                    (s.width, s.height)
                })
            });
        let fallback_inset = self.current_content_top_inset_px();

        let Some((tw, th)) = compute_aspect_locked_size_converged(
            cur_w,
            cur_h,
            prev_size,
            aspect,
            sf,
            min_phys,
            max_phys,
            |w, h| {
                self.controller
                    .content_top_inset_px_for_size(w, h, scale_factor)
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .unwrap_or(fallback_inset)
            },
        ) else {
            self.aspect_enforce_streak = 0;
            self.last_aspect_enforced_size = None;
            return;
        };

        if !self.should_issue_aspect_resize(tw, th) {
            return;
        }
        let _ = window.request_inner_size(PhysicalSize::new(tw, th));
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
        let Some(window) = self.gpu.as_ref().map(|gpu| Arc::clone(&gpu.window)) else {
            return;
        };
        let Ok(cur_pos) = window.outer_position() else {
            return;
        };
        let cur_screen = (cur_pos.x as f64 + local_px, cur_pos.y as f64 + local_py);
        let sf = window.scale_factor().max(1.0);
        let min_w = (800.0 * sf).round();
        let min_h = (450.0 * sf).round();
        let dx = cur_screen.0 - state.start_cursor_screen.0;
        let dy = cur_screen.1 - state.start_cursor_screen.1;
        let mut inset =
            self.resolve_content_top_inset_px(state.start_size.0, state.start_size.1, sf) as f64;
        let mut rect = compute_manual_resize_rect(
            state.dir,
            state.start_pos,
            state.start_size,
            dx,
            dy,
            (min_w, min_h),
            self.keep_aspect,
            inset,
        );
        if self.keep_aspect.is_some() {
            for _ in 0..3 {
                let next_inset = self.resolve_content_top_inset_px(rect.2, rect.3, sf) as f64;
                if (next_inset - inset).abs() <= 0.05 {
                    break;
                }
                inset = next_inset;
                let next_rect = compute_manual_resize_rect(
                    state.dir,
                    state.start_pos,
                    state.start_size,
                    dx,
                    dy,
                    (min_w, min_h),
                    self.keep_aspect,
                    inset,
                );
                if next_rect == rect {
                    break;
                }
                rect = next_rect;
            }
        }
        let (new_x, new_y, new_w, new_h) = rect;
        let cur_size = window.inner_size();
        if new_w != cur_size.width || new_h != cur_size.height {
            let _ = window.request_inner_size(PhysicalSize::new(new_w, new_h));
        }
        if new_x != cur_pos.x || new_y != cur_pos.y {
            window.set_outer_position(PhysicalPosition::new(new_x, new_y));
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
                    self.sync_keep_aspect_from_controller();
                    if let Some(window) = self.gpu.as_ref().map(|gpu| Arc::clone(&gpu.window)) {
                        if fs {
                            let was_maximized = self.window_maximized || window.is_maximized();
                            if was_maximized {
                                // 进入全屏前统一记录最大化态并撤销原生 WS_MAXIMIZE（防 Windows WM_NCCALCSIZE rcWork 裁剪），
                                // 保留 aspect_max_restore_rect 以便退出全屏并还原最大化时仍可恢复原始窗口位置/尺寸。
                                self.restore_maximized_after_fullscreen = true;
                                self.window_maximized = false;
                                self.aspect_maximized_size = None;
                                if window.is_maximized() {
                                    window.set_maximized(false);
                                }
                                self.controller.on_window_maximized_changed(false);
                            } else {
                                self.restore_maximized_after_fullscreen = false;
                            }
                            self.last_window_fullscreen = Some(true);
                            self.fullscreen_transition_until =
                                Some(Instant::now() + FULLSCREEN_TRANSITION_GUARD);
                            self.sync_win32_hook_state();
                            self.sync_win32_window_cutout_region();
                            window.set_fullscreen(Some(Fullscreen::Borderless(None)));
                            self.active_manual_resize = None;
                            self.notify_resize_edge_cursor(None);
                        } else {
                            self.last_window_fullscreen = Some(false);
                            self.fullscreen_transition_until =
                                Some(Instant::now() + FULLSCREEN_TRANSITION_GUARD);
                            window.set_fullscreen(None);
                            self.sync_win32_hook_state();
                            self.sync_win32_window_cutout_region();
                            if self.pending_aspect_ratio_resize {
                                self.restore_maximized_after_fullscreen = false;
                                // 等待退出全屏完成后按真实窗口内容区高度与顶栏扣除应用目标比例
                                if window.fullscreen().is_none() {
                                    self.apply_target_aspect_ratio_resize();
                                }
                            } else if self.restore_maximized_after_fullscreen {
                                if window.fullscreen().is_none() {
                                    self.restore_maximized_after_fullscreen = false;
                                    if self.uses_custom_maximize() {
                                        self.enter_aspect_locked_maximize(false);
                                    } else {
                                        self.window_maximized = true;
                                        window.set_maximized(true);
                                        self.controller.on_window_maximized_changed(true);
                                    }
                                }
                            } else {
                                if !self.uses_custom_maximize() {
                                    let actual_max = window.is_maximized();
                                    if self.window_maximized != actual_max {
                                        self.window_maximized = actual_max;
                                        self.controller.on_window_maximized_changed(actual_max);
                                    }
                                } else if window.is_maximized() {
                                    self.enter_aspect_locked_maximize(true);
                                }
                                if self.keep_aspect.is_some() {
                                    self.pending_keep_aspect_enforce = true;
                                }
                            }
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
                            self.sync_win32_hook_state();
                        }
                        if self.is_effectively_fullscreen() {
                            self.pending_aspect_ratio_resize = true;
                        } else {
                            self.apply_target_aspect_ratio_resize();
                        }
                    } else if ratio.trim().eq_ignore_ascii_case("free")
                        || ratio.trim().eq_ignore_ascii_case("auto")
                    {
                        self.target_aspect_ratio = None;
                        self.aspect_override = None;
                        self.pending_aspect_ratio_resize = false;
                        self.sync_keep_aspect_from_controller();
                        self.sync_win32_hook_state();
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
                    self.sync_win32_hook_state();
                    if self.keep_aspect.is_some() {
                        if !self.is_effectively_fullscreen() {
                            let is_max = self.window_maximized
                                || self
                                    .gpu
                                    .as_ref()
                                    .is_some_and(|gpu| gpu.window.is_maximized());
                            if is_max {
                                self.enter_aspect_locked_maximize(true);
                            } else if let Some((w, h)) = self
                                .gpu
                                .as_ref()
                                .map(|gpu| (gpu.config.width, gpu.config.height))
                            {
                                self.enforce_keep_aspect(w, h, (w, h));
                            }
                        } else {
                            self.pending_keep_aspect_enforce = true;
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
                    let should_show = self.should_show_system_cursor();
                    if let Some(gpu) = &self.gpu {
                        gpu.window.set_cursor_visible(should_show);
                        self.applied_cursor_visible = Some(should_show);
                        if should_show {
                            self.applied_cursor = None;
                        }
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
                    if self.is_effectively_fullscreen() {
                        continue;
                    }
                    self.sync_keep_aspect_from_controller();
                    if self.uses_custom_maximize() {
                        self.toggle_aspect_locked_maximize();
                    } else if self.window_maximized && self.aspect_maximized_size.is_some() {
                        self.exit_aspect_locked_maximize();
                    } else if let Some(gpu) = &self.gpu {
                        let next = !gpu.window.is_maximized();
                        self.window_maximized = next;
                        self.restore_maximized_after_fullscreen = false;
                        gpu.window.set_maximized(next);
                        self.controller.on_window_maximized_changed(next);
                        self.sync_win32_window_cutout_region();
                    }
                }
                AppAction::RestartWithBackend {
                    choice,
                    settings_path,
                } => {
                    let _ = BackendPreference::stage_switch(&settings_path, choice);
                    // 拉起新进程接管并无缝退出当前进程（类似 RDR2 切换 DX11/Vulkan）
                    // 过滤剥离旧的 `--backend <val>` / `--backend=<val>` 参数，避免 UI 内切换后端后仍被原命令行锁死。
                    if let Ok(exe) = std::env::current_exe() {
                        let args = strip_backend_cli_args(std::env::args().skip(1));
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
            #[cfg(target_os = "macos")]
            {
                use winit::platform::macos::WindowAttributesExtMacOS;
                // 对齐原版 MainFlutterWindow.swift（hasShadow = false）：
                // 保留顶角透明镂空的同时关闭系统阴影，消除 32MB CG Image 阴影光栅化缓冲与无谓阴影重算。
                attrs = attrs.with_has_shadow(false);
            }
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
        #[cfg(target_os = "windows")]
        {
            self.win32_hook_state = win_borderless::install_borderless_maximize_subclass(
                &window,
                true_borderless || borderless,
            );
            if true_borderless {
                win_borderless::disable_window_corner_rounding(&window);
            }
        }

        let cli_preferred = self.controller.preferred_backend();
        let settings_path = self.controller.backend_settings_path();
        let (preferred, overridden_by_cli) =
            resolve_startup_backend(cli_preferred, settings_path.as_deref());
        self.backend_overridden_by_cli = overridden_by_cli;
        self.tried_backend = preferred;

        let (instance, surface, adapter, device, queue, backend_name) =
            init_wgpu_device_for_window(preferred, &window).expect("init wgpu device");
        let active_backend = adapter.get_info().backend;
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
            // 视觉小说无需 2 帧排队深度，降至 1 减少在飞 StagingBuffer 与交换链占用
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);

        let mut renderer =
            SakiRenderer::from_parts(instance, adapter, device, queue, backend_name.clone(), format)
                .expect("init saki renderer");
        let (init_vw, init_vh) = self.controller.virtual_canvas_size();
        renderer.set_virtual_canvas_size(init_vw, init_vh);
        renderer.set_viewport_fit(self.controller.viewport_fit());
        self.controller.on_scale_factor_changed(window.scale_factor());

        // 启动期按当前平台静态返回可用图形后端列表，避免同步创建多个多余 wgpu::Instance 探针与动态库加载
        let supported = platform_supported_backends(active_backend);
        self.controller.on_supported_backends(&supported, preferred);
        self.controller.on_ready(&backend_name, &mut renderer);
        let initial_dark = window
            .theme()
            .map(|t| matches!(t, winit::window::Theme::Dark))
            .unwrap_or_else(detect_system_dark_mode);
        self.controller.on_theme_changed(initial_dark);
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
        self.cached_monitor_hz = initial_hz;
        self.monitor_hz_dirty = false;
        self.last_monitor_hz_refresh = Instant::now();
        self.next_frame_deadline = None;
        self.force_redraw_now = true;

        let initial_keep_aspect = sanitize_aspect(self.controller.keep_window_aspect());
        self.last_controller_keep_aspect = initial_keep_aspect;
        self.keep_aspect = initial_keep_aspect;
        self.last_window_size = (init_w, init_h);
        self.window_maximized = if self.uses_custom_maximize() {
            false
        } else {
            window.is_maximized()
        };
        self.restore_maximized_after_fullscreen = false;
        self.aspect_max_restore_rect = None;
        self.aspect_maximized_size = None;
        self.last_normal_window_rect = if !window.is_maximized() && init_w > 0 && init_h > 0 {
            window
                .outer_position()
                .ok()
                .map(|pos| (pos, PhysicalSize::new(init_w, init_h)))
        } else {
            None
        };

        self.gpu = Some(WindowGpuState {
            window,
            surface,
            config,
            supported_present_modes,
            renderer,
        });
        self.sync_win32_hook_state();
        self.last_frame = Instant::now();
        self.apply_cursor_visibility();
        self.process_actions(event_loop);
        self.sync_native_cursor(event_loop, None);
        self.sync_window_fullscreen_state();
        self.enforce_keep_aspect(init_w, init_h, (init_w, init_h));
        self.sync_win32_window_cutout_region();
        self.force_redraw_now = true;
        if let Some(gpu) = self.gpu.as_ref() {
            gpu.window.request_redraw();
        }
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
            WindowEvent::Moved(pos) => {
                self.monitor_hz_dirty = true;
                if !self.window_maximized && !self.is_effectively_fullscreen() {
                    if let Some(gpu) = &self.gpu {
                        if !gpu.window.is_maximized() {
                            let size = gpu.window.inner_size();
                            if size.width > 0 && size.height > 0 {
                                let outer_pos = gpu.window.outer_position().unwrap_or(pos);
                                self.last_normal_window_rect = Some((outer_pos, size));
                            }
                        }
                    }
                }
            }
            WindowEvent::Resized(new_size) => {
                self.monitor_hz_dirty = true;
                self.sync_keep_aspect_from_controller();
                let uses_custom_max = self.uses_custom_maximize();
                let mut clear_edge = false;
                let mut notify_maximized: Option<bool> = None;
                let mut intercept_os_maximize = false;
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
                    if !uses_custom_max {
                        let is_max = if is_fullscreen {
                            false
                        } else {
                            gpu.window.is_maximized()
                        };
                        if self.window_maximized != is_max {
                            self.window_maximized = is_max;
                            notify_maximized = Some(is_max);
                        }
                        if !is_fullscreen && !is_max && new_size.width > 0 && new_size.height > 0 {
                            if let Ok(pos) = gpu.window.outer_position() {
                                self.last_normal_window_rect = Some((pos, new_size));
                            }
                        }
                    } else if !is_fullscreen {
                        if gpu.window.is_maximized() {
                            let already_at_cached_max = self.window_maximized
                                && self.aspect_maximized_size.is_some_and(|(ew, eh)| {
                                    new_size.width.abs_diff(ew) <= 8
                                        && new_size.height.abs_diff(eh) <= 8
                                });
                            if !already_at_cached_max || !cfg!(target_os = "macos") {
                                intercept_os_maximize = true;
                            }
                        } else if should_exit_cached_maximize(
                            self.window_maximized,
                            self.active_manual_resize.is_some(),
                            self.aspect_maximized_size,
                            (new_size.width, new_size.height),
                        ) {
                            self.window_maximized = false;
                            self.aspect_maximized_size = None;
                            notify_maximized = Some(false);
                        }
                        if !self.window_maximized
                            && !intercept_os_maximize
                            && new_size.width > 0
                            && new_size.height > 0
                        {
                            if let Ok(pos) = gpu.window.outer_position() {
                                self.last_normal_window_rect = Some((pos, new_size));
                            }
                        }
                    }
                    clear_edge = self.window_maximized || is_fullscreen || intercept_os_maximize;
                }
                if let Some(is_max) = notify_maximized {
                    self.controller.on_window_maximized_changed(is_max);
                }
                if clear_edge {
                    self.notify_resize_edge_cursor(None);
                    self.sync_cursor_visibility();
                    self.sync_native_cursor(event_loop, None);
                }
                self.sync_window_fullscreen_state();
                self.sync_win32_hook_state();
                if intercept_os_maximize {
                    self.enter_aspect_locked_maximize(true);
                    self.force_redraw_now = true;
                } else if new_size.width > 0 && new_size.height > 0 {
                    let prev = self.last_window_size;
                    self.last_window_size = (new_size.width, new_size.height);
                    self.force_redraw_now = true;
                    self.enforce_keep_aspect(new_size.width, new_size.height, prev);
                }
                self.sync_win32_window_cutout_region();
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
                self.monitor_hz_dirty = true;
                self.controller.on_scale_factor_changed(scale_factor);
                self.sync_win32_hook_state();
                self.sync_win32_window_cutout_region();
                self.sync_native_cursor(event_loop, Some(scale_factor));
            }
            WindowEvent::ThemeChanged(theme) => {
                let is_dark = matches!(theme, winit::window::Theme::Dark);
                self.controller.on_theme_changed(is_dark);
                self.force_redraw_now = true;
                if let Some(gpu) = &self.gpu {
                    gpu.window.request_redraw();
                }
                self.process_actions(event_loop);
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
                    if self.touch_tracker.reset() {
                        self.controller.on_pointer_cancel();
                    }
                    if self.left_mouse_pressed {
                        self.left_mouse_pressed = false;
                        let [vx, vy] = self.cursor_virtual;
                        self.controller.on_pointer_up(vx, vy, PointerButton::Left);
                        if let Some(gpu) = &self.gpu {
                            gpu.window.request_redraw();
                        }
                    }
                }
                self.controller.on_focus_changed(focused);
                self.process_actions(event_loop);
                self.sync_cursor_visibility();
                self.sync_native_cursor(event_loop, None);
            }
            WindowEvent::CursorEntered { .. } => {
                self.cursor_inside_window = true;
                self.controller.on_cursor_in_window_changed(true);
                self.sync_cursor_visibility();
                self.sync_native_cursor(event_loop, None);
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_inside_window = false;
                self.controller.on_cursor_in_window_changed(false);
                if self.active_manual_resize.is_none() {
                    self.notify_resize_edge_cursor(None);
                }
                self.sync_cursor_visibility();
                self.sync_native_cursor(event_loop, None);
                if let Some(gpu) = &self.gpu {
                    self.force_redraw_now = true;
                    gpu.window.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if self.touch_tracker.active_count() > 0 {
                    return;
                }
                let inside = self.gpu.as_ref().is_none_or(|gpu| {
                    position.x >= 0.0
                        && position.y >= 0.0
                        && position.x < gpu.config.width as f64
                        && position.y < gpu.config.height as f64
                });
                if inside != self.cursor_inside_window {
                    self.cursor_inside_window = inside;
                    self.controller.on_cursor_in_window_changed(inside);
                }
                self.cursor_physical = (position.x as f32, position.y as f32);
                if let Some(gpu) = &self.gpu {
                    self.controller.on_pointer_physical(
                        position.x as f32,
                        position.y as f32,
                        (gpu.config.width, gpu.config.height),
                    );
                }
                if self.active_manual_resize.is_some() {
                    self.update_manual_resize(position.x, position.y);
                    self.sync_cursor_visibility();
                    self.sync_native_cursor(event_loop, None);
                    return;
                }
                let (vx, vy) = self.map_physical_to_virtual(position.x, position.y);
                self.cursor_virtual = [vx, vy];
                self.controller.on_pointer_move(vx, vy);
                let edge_dir =
                    self.detect_borderless_resize_edge(position.x as f32, position.y as f32, vx, vy);
                self.notify_resize_edge_cursor(edge_dir);
                self.sync_cursor_visibility();
                self.sync_native_cursor(event_loop, None);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if self.touch_tracker.active_count() > 0 {
                    return;
                }
                let btn = match button {
                    MouseButton::Left => PointerButton::Left,
                    MouseButton::Right => PointerButton::Right,
                    MouseButton::Middle => PointerButton::Middle,
                    _ => return,
                };
                if let Some(gpu) = &self.gpu {
                    self.controller.on_pointer_physical(
                        self.cursor_physical.0,
                        self.cursor_physical.1,
                        (gpu.config.width, gpu.config.height),
                    );
                }
                let (vx, vy) = self.map_physical_to_virtual(
                    self.cursor_physical.0 as f64,
                    self.cursor_physical.1 as f64,
                );
                self.cursor_virtual = [vx, vy];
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
                    self.sync_cursor_visibility();
                    self.sync_native_cursor(event_loop, None);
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
                self.sync_cursor_visibility();
                self.sync_native_cursor(event_loop, None);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (mut dx, mut dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    MouseScrollDelta::PixelDelta(p) => ((p.x as f32) / 36.0, (p.y as f32) / 36.0),
                };
                // Windows 精确触控板双指捏合（WM_MOUSEWHEEL + MK_CONTROL）与 Linux/桌面 Ctrl+滚轮统一路由至 on_pinch，
                // 避免与普通滚轮推进/回退混淆。
                if self.take_win32_wheel_had_ctrl() || self.modifiers.control_key() {
                    if dy.is_finite() && dy.abs() > 1e-4 {
                        let scale_factor = (dy * 36.0 / 200.0).exp();
                        let [vx, vy] = self.cursor_virtual;
                        self.controller.on_pinch(vx, vy, scale_factor, 0.0, 0.0);
                        self.process_actions(event_loop);
                    }
                    return;
                }
                // Shift + 垂直滚轮转为横向滚动，兼容无横向滚轮的普通鼠标
                if self.modifiers.shift_key() && dx.abs() < 0.001 && dy.abs() > 0.001 {
                    dx = dy;
                    dy = 0.0;
                }
                self.controller.on_scroll_xy(dx, dy);
            }
            WindowEvent::PinchGesture { delta, .. } => {
                if delta.is_finite() && delta.abs() > 1e-6 {
                    let scale_factor = (delta as f32).exp();
                    let [vx, vy] = self.cursor_virtual;
                    self.controller.on_pinch(vx, vy, scale_factor, 0.0, 0.0);
                    self.process_actions(event_loop);
                }
            }
            WindowEvent::Touch(Touch {
                id,
                phase,
                location,
                ..
            }) => {
                let kind = match phase {
                    TouchPhase::Started => TouchPhaseKind::Started,
                    TouchPhase::Moved => TouchPhaseKind::Moved,
                    TouchPhase::Ended => TouchPhaseKind::Ended,
                    TouchPhase::Cancelled => TouchPhaseKind::Cancelled,
                };
                self.cursor_physical = (location.x as f32, location.y as f32);
                if let Some(gpu) = &self.gpu {
                    self.controller.on_pointer_physical(
                        location.x as f32,
                        location.y as f32,
                        (gpu.config.width, gpu.config.height),
                    );
                }
                let (vx, vy) = self.map_physical_to_virtual(location.x, location.y);
                self.cursor_virtual = [vx, vy];
                match self.touch_tracker.on_touch(id, kind, [vx, vy]) {
                    MultiTouchAction::PointerDown { pos } => {
                        self.controller
                            .on_pointer_down(pos[0], pos[1], PointerButton::Left);
                    }
                    MultiTouchAction::PointerMove { pos } => {
                        self.controller.on_pointer_move(pos[0], pos[1]);
                    }
                    MultiTouchAction::PointerUp { pos } => {
                        self.controller
                            .on_pointer_up(pos[0], pos[1], PointerButton::Left);
                    }
                    MultiTouchAction::CancelPointer => {
                        self.controller.on_pointer_cancel();
                    }
                    MultiTouchAction::Pinch {
                        anchor,
                        scale_factor,
                        pan_dx,
                        pan_dy,
                    } => {
                        self.cursor_virtual = [anchor[0] + pan_dx, anchor[1] + pan_dy];
                        self.controller
                            .on_pinch(anchor[0], anchor[1], scale_factor, pan_dx, pan_dy);
                    }
                    MultiTouchAction::None => {}
                }
                self.process_actions(event_loop);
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
                self.sync_cursor_visibility();
                self.sync_native_cursor(event_loop, None);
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
                #[cfg(target_os = "windows")]
                self.handle_pending_win32_external_maximize();
                for menu_id in menu::drain_pending_menu_actions() {
                    self.controller.on_menu_action(&menu_id);
                }
                self.sync_window_fullscreen_state();
                let now = Instant::now();
                let dt = clamp_sim_dt(now.duration_since(self.last_frame));
                self.last_frame = now;

                let prev_top_inset = self.current_content_top_inset_px();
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
                                if !self.backend_overridden_by_cli {
                                    if let Some(path) = self.controller.backend_settings_path() {
                                        let mut pref = BackendPreference::default();
                                        pref.promote_after_first_frame(self.tried_backend, &path);
                                    }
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
                let new_top_inset = self.current_content_top_inset_px();
                if (new_top_inset - prev_top_inset).abs() > 0.5
                    && self.keep_aspect.is_some()
                    && !self.is_effectively_fullscreen()
                    && self.active_manual_resize.is_none()
                {
                    self.pending_keep_aspect_enforce = true;
                }
                self.sync_win32_hook_state();
                self.sync_win32_window_cutout_region();
                self.sync_cursor_visibility();
                self.sync_keep_aspect_from_controller();
                if !self.is_effectively_fullscreen() {
                    if self.pending_aspect_ratio_resize {
                        self.apply_target_aspect_ratio_resize();
                    } else if self.restore_maximized_after_fullscreen {
                        self.restore_maximized_after_fullscreen = false;
                        if self.uses_custom_maximize() {
                            self.enter_aspect_locked_maximize(false);
                        } else if let Some(gpu) = &self.gpu {
                            self.window_maximized = true;
                            gpu.window.set_maximized(true);
                            self.controller.on_window_maximized_changed(true);
                        }
                    } else if self.pending_keep_aspect_enforce {
                        if let Some((w, h)) =
                            self.gpu.as_ref().map(|gpu| (gpu.config.width, gpu.config.height))
                        {
                            self.pending_keep_aspect_enforce = false;
                            self.enforce_keep_aspect(w, h, (w, h));
                        }
                    }
                }
                self.process_actions(event_loop);
                self.sync_native_cursor(event_loop, None);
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
                    self.sync_cursor_visibility();
                    self.sync_native_cursor(event_loop, None);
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
        #[cfg(target_os = "windows")]
        self.handle_pending_win32_external_maximize();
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
            let now = Instant::now();
            if self.monitor_hz_dirty
                || now.duration_since(self.last_monitor_hz_refresh) >= MONITOR_HZ_REFRESH_INTERVAL
            {
                self.cached_monitor_hz = monitor_refresh_rate_hz(&gpu.window);
                self.monitor_hz_dirty = false;
                self.last_monitor_hz_refresh = now;
            }
            let monitor_hz = self.cached_monitor_hz;
            let present_mode = gpu.sync_present_mode(limit, monitor_hz);
            let mode =
                resolve_frame_pacing_mode(self.window_occluded, limit, monitor_hz, present_mode);
            let decision = step_frame_pacer(
                mode,
                now,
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

/// 结合动态顶栏高度查询函数（最多 4 次不动点迭代）收敛普通窗口等比尺寸，
/// 防止窗口放大/缩小后顶栏高度随尺寸变化导致内容区比例偏差或露出黑边。
#[allow(clippy::too_many_arguments)]
fn compute_aspect_locked_size_converged<F>(
    cur_w: u32,
    cur_h: u32,
    prev_size: (u32, u32),
    aspect: f32,
    scale_factor: f32,
    min_phys: (u32, u32),
    max_phys: Option<(u32, u32)>,
    mut top_inset_for_size: F,
) -> Option<(u32, u32)>
where
    F: FnMut(u32, u32) -> f32,
{
    let mut inset = top_inset_for_size(cur_w, cur_h);
    let mut target = compute_aspect_locked_size(
        cur_w,
        cur_h,
        prev_size,
        aspect,
        inset,
        scale_factor,
        min_phys,
        max_phys,
    )?;
    for _ in 0..3 {
        let next_inset = top_inset_for_size(target.0, target.1);
        if (next_inset - inset).abs() <= 0.05 {
            break;
        }
        inset = next_inset;
        let Some(next_target) = compute_aspect_locked_size(
            cur_w,
            cur_h,
            prev_size,
            aspect,
            inset,
            scale_factor,
            min_phys,
            max_phys,
        ) else {
            return None;
        };
        if next_target == target {
            break;
        }
        target = next_target;
    }
    if target == (cur_w, cur_h) {
        None
    } else {
        Some(target)
    }
}

/// 切换画面比例预设时，优先保持当前游戏内容区高度（扣除顶栏高度 `top_inset_px`）并按 `target_aspect`
/// 调整宽度；同时扣除系统装饰框开销 `frame_overhead`，若外框超出当前显示器可见工作区，则按内容区比例等比缩小并居中。
fn compute_aspect_ratio_preset_rect_with_frame(
    cur_pos: (i32, i32),
    cur_size: (u32, u32),
    target_aspect: f32,
    top_inset_px: f32,
    frame_overhead: (u32, u32),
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
        let fw = if frame_overhead.0 < ww / 2 {
            frame_overhead.0
        } else {
            0
        };
        let fh = if frame_overhead.1 < wh / 2 {
            frame_overhead.1
        } else {
            0
        };
        let max_w = ww.saturating_sub(fw).max(1) as f32;
        let max_h = wh.saturating_sub(fh).max(1) as f32;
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
            let outer_w = out_w.saturating_add(fw);
            let outer_h = out_h.saturating_add(fh);
            let out_x = wx + ((ww.saturating_sub(outer_w)) / 2) as i32;
            let out_y = wy + ((wh.saturating_sub(outer_h)) / 2) as i32;
            return Some(((out_x, out_y), (out_w, out_h)));
        }

        let out_w = tw.round().max(1.0) as u32;
        let out_h = th.round().max(1.0) as u32;
        let outer_w = out_w.saturating_add(fw);
        let outer_h = out_h.saturating_add(fh);
        let centered_x = cur_pos.0 + (cur_size.0 as i32 - out_w as i32) / 2;
        let centered_y = cur_pos.1 + (cur_size.1 as i32 - out_h as i32) / 2;
        let out_x = centered_x.clamp(wx, wx + ww.saturating_sub(outer_w) as i32);
        let out_y = centered_y.clamp(wy, wy + wh.saturating_sub(outer_h) as i32);
        return Some(((out_x, out_y), (out_w, out_h)));
    }

    let out_w = tw.round().max(1.0) as u32;
    let out_h = th.round().max(1.0) as u32;
    let out_x = cur_pos.0 + (cur_size.0 as i32 - out_w as i32) / 2;
    let out_y = cur_pos.1 + (cur_size.1 as i32 - out_h as i32) / 2;
    Some(((out_x, out_y), (out_w, out_h)))
}

#[cfg(test)]
fn compute_aspect_ratio_preset_rect(
    cur_pos: (i32, i32),
    cur_size: (u32, u32),
    target_aspect: f32,
    top_inset_px: f32,
    min_phys: (u32, u32),
    visible_work_area: Option<((i32, i32), (u32, u32))>,
) -> Option<((i32, i32), (u32, u32))> {
    compute_aspect_ratio_preset_rect_with_frame(
        cur_pos,
        cur_size,
        target_aspect,
        top_inset_px,
        (0, 0),
        min_phys,
        visible_work_area,
    )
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

pub fn resize_dir_cursor_icon(dir: ResizeDirection) -> CursorIcon {
    match dir {
        ResizeDirection::North | ResizeDirection::South => CursorIcon::NsResize,
        ResizeDirection::East | ResizeDirection::West => CursorIcon::EwResize,
        ResizeDirection::NorthEast | ResizeDirection::SouthWest => CursorIcon::NeswResize,
        ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::NwseResize,
    }
}

/// 将直线 RGBA8 图像顺时针旋转 90°（源图 `width × height` → 目标图 `height × width`）。
pub fn rotate_rgba_90_cw(rgba: &[u8], width: u32, height: u32) -> Option<(u32, u32, Vec<u8>)> {
    if width == 0 || height == 0 {
        return None;
    }
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if rgba.len() != expected {
        return None;
    }
    let dst_w = height;
    let dst_h = width;
    let mut out = vec![0u8; expected];
    for y in 0..height {
        let dst_x = height - 1 - y;
        for x in 0..width {
            let dst_y = x;
            let src_idx = ((y as usize) * (width as usize) + (x as usize)) * 4;
            let dst_idx = ((dst_y as usize) * (dst_w as usize) + (dst_x as usize)) * 4;
            out[dst_idx..dst_idx + 4].copy_from_slice(&rgba[src_idx..src_idx + 4]);
        }
    }
    Some((dst_w, dst_h, out))
}

/// 使用中心对齐最近邻算法将直线 RGBA8 图像从 `src_w × src_h` 缩放至 `dst_w × dst_h`（保持像素画锐利边缘与对称性）。
pub fn resize_rgba_nearest(
    rgba: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Option<Vec<u8>> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return None;
    }
    let expected = (src_w as usize).checked_mul(src_h as usize)?.checked_mul(4)?;
    if rgba.len() != expected {
        return None;
    }
    if src_w == dst_w && src_h == dst_h {
        return Some(rgba.to_vec());
    }
    let dst_len = (dst_w as usize).checked_mul(dst_h as usize)?.checked_mul(4)?;
    let mut out = vec![0u8; dst_len];
    let sw = src_w as u64;
    let sh = src_h as u64;
    let dw2 = (dst_w as u64) * 2;
    let dh2 = (dst_h as u64) * 2;
    for dy in 0..dst_h {
        let sy = (((dy as u64 * 2 + 1) * sh) / dh2).min(sh - 1) as usize;
        for dx in 0..dst_w {
            let sx = (((dx as u64 * 2 + 1) * sw) / dw2).min(sw - 1) as usize;
            let src_idx = (sy * (src_w as usize) + sx) * 4;
            let dst_idx = ((dy as usize) * (dst_w as usize) + (dx as usize)) * 4;
            out[dst_idx..dst_idx + 4].copy_from_slice(&rgba[src_idx..src_idx + 4]);
        }
    }
    Some(out)
}

/// 解析当前 OS 系统光标是否应保持可见：窗口失焦或鼠标移出窗外时强制恢复可见，避免系统光标卡在隐藏态。
#[inline]
fn resolve_system_cursor_visibility(
    window_focused: bool,
    cursor_inside_window: bool,
    effective_cursor_visible: bool,
) -> bool {
    if window_focused && cursor_inside_window {
        effective_cursor_visible
    } else {
        true
    }
}

/// 计算原生自定义光标的 DPI 缓存键：
/// - macOS：`winit` 将 `CustomCursor::from_rgba` 的宽高直接作为 `NSImage` 的逻辑 points（1px = 1pt），固定返回 `100`；
/// - Windows / Linux：按有效 `scale_factor` 量化到百分比整数（如 1.0→100、1.5→150、2.0→200）。
pub fn cursor_scale_cache_key(scale_factor: f64, is_macos: bool) -> u32 {
    if is_macos {
        100
    } else {
        let sf = if scale_factor.is_finite() {
            scale_factor.clamp(0.5, 8.0)
        } else {
            1.0
        };
        (sf * 100.0).round() as u32
    }
}

/// 按目标平台规则预处理自定义光标位图与热点：
/// - macOS：直接按逻辑尺寸（1x points）最近邻缩放并映射热点，避免 Retina 2x 双倍放大；
/// - Windows / Linux：按 `scale_factor` 最近邻缩放到物理像素，尺寸安全钳位在 `16..=256`，热点同比例映射并钳位在 `0..w-1` / `0..h-1`。
pub fn prepare_native_cursor_bitmap(
    image: &NativeCursorImage,
    scale_factor: f64,
    is_macos: bool,
) -> Option<PreparedCursorBitmap> {
    if image.width == 0 || image.height == 0 {
        return None;
    }
    let expected = (image.width as usize)
        .checked_mul(image.height as usize)?
        .checked_mul(4)?;
    if image.rgba.len() != expected {
        return None;
    }
    let logical_w = if image.logical_width > 0 {
        image.logical_width as u32
    } else {
        image.width
    };
    let logical_h = if image.logical_height > 0 {
        image.logical_height as u32
    } else {
        image.height
    };
    let effective_scale = if is_macos {
        1.0
    } else if scale_factor.is_finite() {
        scale_factor.clamp(0.5, 8.0)
    } else {
        1.0
    };

    let mut target_w = (logical_w as f64 * effective_scale).round().max(1.0) as u32;
    let mut target_h = (logical_h as f64 * effective_scale).round().max(1.0) as u32;
    // 若任一边超出 256 物理/逻辑像素上限，先等比收缩再做上下界钳位，避免光标压扁
    let max_dim = target_w.max(target_h);
    if max_dim > 256 {
        let ratio = 256.0 / (max_dim as f64);
        target_w = (target_w as f64 * ratio).round().max(1.0) as u32;
        target_h = (target_h as f64 * ratio).round().max(1.0) as u32;
    }
    let dst_w = target_w.clamp(16, 256);
    let dst_h = target_h.clamp(16, 256);

    let rgba = resize_rgba_nearest(&image.rgba, image.width, image.height, dst_w, dst_h)?;
    let hx = ((image.hotspot_x as f64) * (dst_w as f64) / (logical_w.max(1) as f64))
        .round()
        .clamp(0.0, (dst_w - 1) as f64) as u16;
    let hy = ((image.hotspot_y as f64) * (dst_h as f64) / (logical_h.max(1) as f64))
        .round()
        .clamp(0.0, (dst_h - 1) as f64) as u16;

    Some(PreparedCursorBitmap {
        width: dst_w as u16,
        height: dst_h as u16,
        hotspot_x: hx,
        hotspot_y: hy,
        rgba,
    })
}

fn parse_aspect_ratio_value(ratio: &str) -> Option<f32> {
    let trimmed = ratio.trim();
    if let Some((w_str, h_str)) = trimmed.split_once(':').or_else(|| trimmed.split_once('_')) {
        let w: f32 = w_str.trim().parse().ok()?;
        let h: f32 = h_str.trim().parse().ok()?;
        if w > 0.0 && h > 0.0 {
            return sanitize_aspect(Some(w / h));
        }
    }
    None
}

/// 解析启动期图形后端：命令行显式传入非 `Auto` 的 `--backend <name>` 时优先采用 CLI 覆盖（且不覆写持久化配置）；
/// 仅当 CLI 未指定（`Auto`）时才按 `BackendPreference::load_for_startup` 读取持久化与待切换后端。
fn resolve_startup_backend(
    cli_preferred: GraphicsBackendChoice,
    settings_path: Option<&Path>,
) -> (GraphicsBackendChoice, bool) {
    if cli_preferred != GraphicsBackendChoice::Auto {
        return (cli_preferred, true);
    }
    if let Some(path) = settings_path {
        let (_, chosen) = BackendPreference::load_for_startup(path);
        return (chosen, false);
    }
    (cli_preferred, false)
}

/// 重启切换后端时剥离旧命令行里的 `--backend <val>` / `--backend=<val>`，避免新进程继续被原 CLI 参数锁死。
fn strip_backend_cli_args<I, S>(args: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut out = Vec::new();
    let mut iter = args.into_iter().map(Into::into).peekable();
    while let Some(arg) = iter.next() {
        if arg == "--backend" {
            if iter.peek().is_some_and(|next| !next.starts_with("--")) {
                let _ = iter.next();
            }
            continue;
        }
        if arg.starts_with("--backend=") {
            continue;
        }
        out.push(arg);
    }
    out
}

pub fn run_app<C: AppController>(controller: C) -> Result<()> {
    #[cfg(target_os = "windows")]
    let _win_timer_guard = win_timer::HighResTimerGuard::enable_1ms();

    let event_loop = EventLoop::new()?;
    let now = Instant::now();
    let mut runner = WinitRunner {
        controller,
        gpu: None,
        modifiers: ModifiersState::empty(),
        cursor_virtual: [0.0, 0.0],
        cursor_physical: (0.0, 0.0),
        last_frame: now,
        window_occluded: false,
        last_frame_rate_limit: 0,
        cached_monitor_hz: 60,
        monitor_hz_dirty: true,
        last_monitor_hz_refresh: now,
        next_frame_deadline: None,
        force_redraw_now: false,
        promoted_backend: false,
        backend_overridden_by_cli: false,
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
        restore_maximized_after_fullscreen: false,
        aspect_max_restore_rect: None,
        last_normal_window_rect: None,
        aspect_maximized_size: None,
        last_window_fullscreen: None,
        fullscreen_transition_until: None,
        last_resize_edge_cursor: None,
        custom_cursor_cache: HashMap::new(),
        applied_cursor: None,
        keep_aspect: None,
        aspect_override: None,
        last_controller_keep_aspect: None,
        last_window_size: (0, 0),
        last_aspect_enforced_size: None,
        last_aspect_request_at: None,
        aspect_enforce_streak: 0,
        pending_keep_aspect_enforce: false,
        active_manual_resize: None,
        touch_tracker: MultiTouchTracker::new(),
        #[cfg(target_os = "macos")]
        last_macos_content_aspect: None,
        #[cfg(target_os = "windows")]
        win32_hook_state: None,
        #[cfg(target_os = "windows")]
        win32_applied_cutout: None,
    };
    event_loop.run_app(&mut runner)?;
    Ok(())
}

/// 按目标平台生成严格的“单后端逐一尝试”候选序列（绝不使用 `Backends::PRIMARY` / `ALL`），
/// 避免 Windows 上 `Auto` 同时加载 D3D12 + Vulkan (`nvoglv64.dll` 40.8MB) + D3D11 + OpenGL 多套驱动栈。
fn backend_init_candidates_for_os(
    preferred: GraphicsBackendChoice,
    target_os: &str,
) -> Vec<(wgpu::Backends, &'static str)> {
    match target_os {
        "macos" => match preferred {
            GraphicsBackendChoice::Vulkan => vec![
                (wgpu::Backends::VULKAN, "Vulkan"),
                (wgpu::Backends::METAL, "Metal"),
            ],
            GraphicsBackendChoice::Opengl => vec![
                (wgpu::Backends::GL, "OpenGL"),
                (wgpu::Backends::METAL, "Metal"),
            ],
            _ => vec![(wgpu::Backends::METAL, "Metal")],
        },
        "windows" => match preferred {
            GraphicsBackendChoice::Vulkan => vec![
                (wgpu::Backends::VULKAN, "Vulkan"),
                (wgpu::Backends::DX12, "DirectX 12"),
                (wgpu::Backends::GL, "OpenGL"),
            ],
            GraphicsBackendChoice::Opengl => vec![
                (wgpu::Backends::GL, "OpenGL"),
                (wgpu::Backends::DX12, "DirectX 12"),
                (wgpu::Backends::VULKAN, "Vulkan"),
            ],
            _ => vec![
                (wgpu::Backends::DX12, "DirectX 12"),
                (wgpu::Backends::VULKAN, "Vulkan"),
                (wgpu::Backends::GL, "OpenGL"),
            ],
        },
        _ => match preferred {
            GraphicsBackendChoice::Opengl => vec![
                (wgpu::Backends::GL, "OpenGL"),
                (wgpu::Backends::VULKAN, "Vulkan"),
            ],
            _ => vec![
                (wgpu::Backends::VULKAN, "Vulkan"),
                (wgpu::Backends::GL, "OpenGL"),
            ],
        },
    }
}

/// 窗口图形设备单后端串行初始化：
/// 1. 按当前平台优先级逐一尝试单一 `wgpu::Backends` 位（失败才尝试下一个），进程仅加载实际使用的驱动栈；
/// 2. 启用 `wgpu::MemoryHints::MemoryUsage`，抑制 DX12/Vulkan 默认 `Performance` 大块 32MB slab 堆分配。
fn init_wgpu_device_for_window(
    preferred: GraphicsBackendChoice,
    window: &Arc<Window>,
) -> Result<(
    wgpu::Instance,
    wgpu::Surface<'static>,
    wgpu::Adapter,
    wgpu::Device,
    wgpu::Queue,
    String,
)> {
    let candidates = backend_init_candidates_for_os(preferred, std::env::consts::OS);
    let mut last_err = String::new();
    for (backends, label) in candidates {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = match instance.create_surface(Arc::clone(window)) {
            Ok(s) => s,
            Err(e) => {
                last_err = format!("{label} create_surface 失败: {e}");
                continue;
            }
        };
        let adapter_res = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }));
        match adapter_res {
            Ok(adapter) => {
                let info = adapter.get_info();
                let backend_name = format!("{:?}", info.backend);
                let device_res = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                    label: Some("saki_device"),
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::downlevel_webgl2_defaults()
                        .using_resolution(adapter.limits()),
                    // 锁定子分配块大小（GpuOnly=8 MiB, CpuToGpu WRITE_COMBINE 自动取半=4 MiB），
                    // 打破 D3D12 16/32/64 MiB 倍增棘轮；超过 4 MiB 的单张大图上传走 dedicated 块用完即还 OS。
                    memory_hints: wgpu::MemoryHints::Manual {
                        suballocated_device_memory_block_size: (8 * 1024 * 1024)..(8 * 1024 * 1024),
                    },
                    trace: wgpu::Trace::Off,
                    experimental_features: wgpu::ExperimentalFeatures::disabled(),
                }));
                match device_res {
                    Ok((device, queue)) => {
                        return Ok((instance, surface, adapter, device, queue, backend_name));
                    }
                    Err(e) => {
                        last_err = format!("{label} request_device 失败: {e}");
                    }
                }
            }
            Err(e) => {
                last_err = format!("{label} request_adapter 失败: {e}");
            }
        }
    }
    Err(anyhow!("所有图形后端初始化均失败: {last_err}"))
}

/// 按当前平台静态返回合理图形后端候选列表（并确保当前已激活的 `active_backend` 在列表中），
/// 避免窗口启动期同步创建多个 `wgpu::Instance` 探针而加载多余图形动态库与元数据。
fn platform_supported_backends(active_backend: wgpu::Backend) -> Vec<GraphicsBackendChoice> {
    let mut list: Vec<GraphicsBackendChoice> = {
        #[cfg(target_os = "macos")]
        {
            vec![GraphicsBackendChoice::Metal]
        }
        #[cfg(target_os = "windows")]
        {
            vec![
                GraphicsBackendChoice::Dx12,
                GraphicsBackendChoice::Vulkan,
                GraphicsBackendChoice::Opengl,
            ]
        }
        #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
        {
            vec![GraphicsBackendChoice::Vulkan, GraphicsBackendChoice::Opengl]
        }
    };
    let active_choice = match active_backend {
        wgpu::Backend::Metal => Some(GraphicsBackendChoice::Metal),
        wgpu::Backend::Vulkan => Some(GraphicsBackendChoice::Vulkan),
        wgpu::Backend::Dx12 => Some(GraphicsBackendChoice::Dx12),
        wgpu::Backend::Gl => Some(GraphicsBackendChoice::Opengl),
        _ => None,
    };
    if let Some(choice) = active_choice {
        if !list.contains(&choice) {
            list.push(choice);
        }
    }
    list
}

fn window_frame_overhead(window: &Window) -> (u32, u32) {
    let inner = window.inner_size();
    let outer = window.outer_size();
    if inner.width > 0
        && inner.height > 0
        && outer.width >= inner.width
        && outer.height >= inner.height
    {
        (outer.width - inner.width, outer.height - inner.height)
    } else {
        (0, 0)
    }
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

/// 跨平台等比最大化目标矩形计算（最多 4 次不动点迭代）：
/// 结合目标尺寸下的动态顶栏高度 `top_inset_for_size(w, h)` 与可选系统装饰框开销 `frame_overhead`，
/// 收敛出严格贴合 `keep_aspect`、零黑边且在可见工作区居中放置的最大客户区尺寸与外框左上角位置。
fn compute_aspect_locked_maximized_rect<F>(
    work_origin: (i32, i32),
    work_size: (u32, u32),
    keep_aspect: Option<f32>,
    frame_overhead: (u32, u32),
    mut top_inset_for_size: F,
) -> (PhysicalPosition<i32>, PhysicalSize<u32>)
where
    F: FnMut(u32, u32) -> f32,
{
    let work_w = work_size.0.max(1);
    let work_h = work_size.1.max(1);
    let fw = if frame_overhead.0 < work_w / 2 {
        frame_overhead.0
    } else {
        0
    };
    let fh = if frame_overhead.1 < work_h / 2 {
        frame_overhead.1
    } else {
        0
    };
    let avail_w = work_w.saturating_sub(fw).max(1);
    let avail_h = work_h.saturating_sub(fh).max(1);

    let Some(aspect) = sanitize_aspect(keep_aspect) else {
        let outer_w = avail_w.saturating_add(fw);
        let outer_h = avail_h.saturating_add(fh);
        let x = work_origin.0 + ((work_w.saturating_sub(outer_w)) / 2) as i32;
        let y = work_origin.1 + ((work_h.saturating_sub(outer_h)) / 2) as i32;
        return (PhysicalPosition::new(x, y), PhysicalSize::new(avail_w, avail_h));
    };

    let mut cur_w = avail_w;
    let mut cur_h = avail_h;
    let mut last_inset = -1.0_f32;
    let mut best_size = PhysicalSize::new(avail_w, avail_h);
    for _ in 0..4 {
        let inset = sanitize_top_inset(top_inset_for_size(cur_w, cur_h), avail_h as f32);
        let (_pos, size) =
            compute_maximized_window_rect((0, 0), (avail_w, avail_h), Some(aspect), inset);
        best_size = size;
        if size.width == cur_w && size.height == cur_h && (inset - last_inset).abs() <= 0.05 {
            break;
        }
        cur_w = size.width;
        cur_h = size.height;
        last_inset = inset;
    }

    let outer_w = best_size.width.saturating_add(fw);
    let outer_h = best_size.height.saturating_add(fh);
    let x = work_origin.0 + ((work_w.saturating_sub(outer_w)) / 2) as i32;
    let y = work_origin.1 + ((work_h.saturating_sub(outer_h)) / 2) as i32;
    (PhysicalPosition::new(x, y), best_size)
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
    #[cfg(target_os = "windows")]
    if let Some(work) = win_borderless::monitor_work_area(window) {
        return Some(work);
    }
    let monitor = window.current_monitor().or_else(|| window.primary_monitor())?;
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
fn apply_macos_window_content_aspect_ratio(window: &Window, aspect: Option<f32>) -> bool {
    use objc2_app_kit::NSView;
    use objc2_foundation::NSSize;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return false;
    };
    let ns_view: &NSView = unsafe { &*appkit.ns_view.as_ptr().cast::<NSView>() };
    let Some(ns_window) = ns_view.window() else {
        return false;
    };
    if let Some(ratio) = sanitize_aspect(aspect) {
        ns_window.setContentAspectRatio(NSSize::new(ratio as f64, 1.0));
    } else {
        // AppKit 中 setResizeIncrements:(1, 1) 是官方推荐的解除 contentAspectRatio 约束的方式，
        // 避免 setContentAspectRatio:(0, 0) 在部分 macOS 版本上无效或触发断言。
        ns_window.setResizeIncrements(NSSize::new(1.0, 1.0));
    }
    true
}

#[cfg(target_os = "macos")]
const MACOS_DOCK_ICON_MAX_PX: u32 = 256;

#[cfg(target_os = "macos")]
fn downscale_macos_icon_png(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let Ok(decoded) = image::load_from_memory(bytes) else {
        return std::borrow::Cow::Borrowed(bytes);
    };
    if decoded.width() <= MACOS_DOCK_ICON_MAX_PX && decoded.height() <= MACOS_DOCK_ICON_MAX_PX {
        return std::borrow::Cow::Borrowed(bytes);
    }
    let resized = decoded.resize(
        MACOS_DOCK_ICON_MAX_PX,
        MACOS_DOCK_ICON_MAX_PX,
        image::imageops::FilterType::Lanczos3,
    );
    let mut encoded = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut encoded);
    if resized
        .write_to(&mut cursor, image::ImageFormat::Png)
        .is_ok()
    {
        std::borrow::Cow::Owned(encoded)
    } else {
        std::borrow::Cow::Borrowed(bytes)
    }
}

#[cfg(target_os = "macos")]
fn set_macos_application_icon(bytes: &[u8]) -> bool {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::{NSData, NSSize};

    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    // 预缩放到 256x256 并设置逻辑尺寸 128pt（Retina 2x 下精确 256x256），
    // 避免 AppKit 将 2048x2048 图标原图常驻为 32.0 MiB CGImage 快照。
    let scaled_bytes = downscale_macos_icon_png(bytes);
    let data = NSData::with_bytes(&scaled_bytes);
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        return false;
    };
    image.setSize(NSSize::new(128.0, 128.0));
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

    #[test]
    fn rotate_rgba_90_cw_rotates_pixels_accurately_and_rejects_invalid() {
        // 2x3 图像：
        // row 0: A B
        // row 1: C D
        // row 2: E F
        // 顺时针旋转 90° 后为 3x2：
        // row 0: E C A
        // row 1: F D B
        let a = [10u8, 0, 0, 255];
        let b = [20u8, 0, 0, 255];
        let c = [30u8, 0, 0, 255];
        let d = [40u8, 0, 0, 255];
        let e = [50u8, 0, 0, 255];
        let f = [60u8, 0, 0, 255];
        let mut src = Vec::new();
        for p in [a, b, c, d, e, f] {
            src.extend_from_slice(&p);
        }
        let (rw, rh, rot) = rotate_rgba_90_cw(&src, 2, 3).expect("rotate 2x3");
        assert_eq!((rw, rh), (3, 2));
        let mut expected = Vec::new();
        for p in [e, c, a, f, d, b] {
            expected.extend_from_slice(&p);
        }
        assert_eq!(rot, expected);

        // 非法尺寸或长度不匹配返回 None
        assert!(rotate_rgba_90_cw(&src, 0, 3).is_none());
        assert!(rotate_rgba_90_cw(&src, 2, 0).is_none());
        assert!(rotate_rgba_90_cw(&src[..4], 2, 3).is_none());
    }

    #[test]
    fn resize_rgba_nearest_scales_and_preserves_symmetry() {
        // 2x2 棋盘格放大到 4x4：每个原像素严格扩展为 2x2 块
        let p00 = [1u8, 2, 3, 255];
        let p10 = [4u8, 5, 6, 255];
        let p01 = [7u8, 8, 9, 255];
        let p11 = [10u8, 11, 12, 255];
        let mut src = Vec::new();
        for p in [p00, p10, p01, p11] {
            src.extend_from_slice(&p);
        }
        let scaled = resize_rgba_nearest(&src, 2, 2, 4, 4).expect("2x2 -> 4x4");
        assert_eq!(scaled.len(), 4 * 4 * 4);
        let at = |x: usize, y: usize| -> [u8; 4] {
            let i = (y * 4 + x) * 4;
            [scaled[i], scaled[i + 1], scaled[i + 2], scaled[i + 3]]
        };
        assert_eq!(at(0, 0), p00);
        assert_eq!(at(1, 1), p00);
        assert_eq!(at(2, 0), p10);
        assert_eq!(at(3, 1), p10);
        assert_eq!(at(0, 2), p01);
        assert_eq!(at(1, 3), p01);
        assert_eq!(at(2, 2), p11);
        assert_eq!(at(3, 3), p11);

        // 对称轴检验：25x40 中轴 (x=12) 缩放到 23x37 后仍精确落在中心列 (x=11)
        let mut sym = vec![0u8; 25 * 40 * 4];
        for y in 0..40 {
            let idx = (y * 25 + 12) * 4;
            sym[idx..idx + 4].copy_from_slice(&[255, 100, 200, 255]);
        }
        let resized = resize_rgba_nearest(&sym, 25, 40, 23, 37).expect("25x40 -> 23x37");
        let mid_idx = (18 * 23 + 11) * 4;
        assert_eq!(&resized[mid_idx..mid_idx + 4], &[255, 100, 200, 255]);

        // 非法参数返回 None
        assert!(resize_rgba_nearest(&src, 2, 2, 0, 4).is_none());
        assert!(resize_rgba_nearest(&src[..4], 2, 2, 4, 4).is_none());
    }

    #[test]
    fn prepare_native_cursor_bitmap_handles_macos_windows_hotspot_and_clamp() {
        // 1. 30x30 指针图：macOS Retina 2x 必须保持 30x30 逻辑 pt（避免大一倍）；Windows 2x 缩放到 60x60 物理像素
        let mouse_img = NativeCursorImage {
            width: 30,
            height: 30,
            rgba: vec![255u8; 30 * 30 * 4],
            logical_width: 30,
            logical_height: 30,
            hotspot_x: 0,
            hotspot_y: 0,
        };
        let mac_bmp = prepare_native_cursor_bitmap(&mouse_img, 2.0, true).expect("mac 2x");
        assert_eq!((mac_bmp.width, mac_bmp.height), (30, 30));
        assert_eq!((mac_bmp.hotspot_x, mac_bmp.hotspot_y), (0, 0));

        let win_bmp = prepare_native_cursor_bitmap(&mouse_img, 2.0, false).expect("win 2x");
        assert_eq!((win_bmp.width, win_bmp.height), (60, 60));
        assert_eq!((win_bmp.hotspot_x, win_bmp.hotspot_y), (0, 0));

        // 2. 25x40 垂直缩放光标，逻辑尺寸 23x37、中心热点 (11, 18)：Windows 1.5x -> 35x56，热点等比映射
        let ns_img = NativeCursorImage {
            width: 25,
            height: 40,
            rgba: vec![128u8; 25 * 40 * 4],
            logical_width: 23,
            logical_height: 37,
            hotspot_x: 11,
            hotspot_y: 18,
        };
        let mac_ns = prepare_native_cursor_bitmap(&ns_img, 2.0, true).expect("mac ns");
        assert_eq!((mac_ns.width, mac_ns.height), (23, 37));
        assert_eq!((mac_ns.hotspot_x, mac_ns.hotspot_y), (11, 18));

        let win_ns = prepare_native_cursor_bitmap(&ns_img, 1.5, false).expect("win 1.5x ns");
        assert_eq!((win_ns.width, win_ns.height), (35, 56));
        assert_eq!((win_ns.hotspot_x, win_ns.hotspot_y), (17, 27));

        // 3. 越界热点与极端尺寸钳位（16..=256，热点严格 < width / height）
        let extreme = NativeCursorImage {
            width: 4,
            height: 4,
            rgba: vec![255u8; 4 * 4 * 4],
            logical_width: 4,
            logical_height: 4,
            hotspot_x: 999,
            hotspot_y: 999,
        };
        let min_clamped = prepare_native_cursor_bitmap(&extreme, 1.0, false).expect("min clamp");
        assert_eq!((min_clamped.width, min_clamped.height), (16, 16));
        assert_eq!((min_clamped.hotspot_x, min_clamped.hotspot_y), (15, 15));

        let huge = NativeCursorImage {
            width: 40,
            height: 80,
            rgba: vec![255u8; 40 * 80 * 4],
            logical_width: 40,
            logical_height: 80,
            hotspot_x: 20,
            hotspot_y: 40,
        };
        let max_clamped = prepare_native_cursor_bitmap(&huge, 6.0, false).expect("max clamp");
        // 240x480 等比收缩到 128x256
        assert_eq!((max_clamped.width, max_clamped.height), (128, 256));
        assert_eq!((max_clamped.hotspot_x, max_clamped.hotspot_y), (64, 128));
    }

    #[test]
    fn cursor_scale_cache_key_is_fixed_on_macos_and_tracks_dpi_on_desktop() {
        assert_eq!(cursor_scale_cache_key(1.0, true), 100);
        assert_eq!(cursor_scale_cache_key(2.0, true), 100);
        assert_eq!(cursor_scale_cache_key(3.0, true), 100);

        assert_eq!(cursor_scale_cache_key(1.0, false), 100);
        assert_eq!(cursor_scale_cache_key(1.25, false), 125);
        assert_eq!(cursor_scale_cache_key(1.5, false), 150);
        assert_eq!(cursor_scale_cache_key(2.0, false), 200);
        assert_eq!(cursor_scale_cache_key(f64::NAN, false), 100);
        assert_eq!(cursor_scale_cache_key(20.0, false), 800);
    }

    #[test]
    fn system_cursor_visibility_restores_on_blur_or_leave_window() {
        // 窗口聚焦且鼠标在窗内：严格遵循控制器请求（悬停隐藏 false / 常态显示 true）
        assert!(resolve_system_cursor_visibility(true, true, true));
        assert!(!resolve_system_cursor_visibility(true, true, false));
        // 窗口失焦或鼠标移出窗外：即便控制器请求隐藏，也必须立即恢复系统光标可见
        assert!(resolve_system_cursor_visibility(false, true, false));
        assert!(resolve_system_cursor_visibility(true, false, false));
        assert!(resolve_system_cursor_visibility(false, false, false));
    }

    #[test]
    fn win32_borderless_minmax_respects_taskbar_edges_multimonitor_and_autohide() {
        // 1. 主屏 1920x1080，底部任务栏 40px -> ptMaxPosition=(0,0), ptMaxSize=(1920,1040)
        let primary = Win32Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let work_bottom = Win32Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        assert_eq!(
            compute_win32_borderless_minmax(primary, work_bottom, Win32AutoHideTaskbarEdge::None),
            Some(Win32BorderlessMinMax {
                max_position: (0, 0),
                max_size: (1920, 1040),
            })
        );
        // 普通可见任务栏（rcWork != rcMonitor）即便传入自动隐藏边，也严格按 rcWork 扣出，不额外扣 1px
        assert_eq!(
            compute_win32_borderless_minmax(
                primary,
                work_bottom,
                Win32AutoHideTaskbarEdge::Bottom
            ),
            Some(Win32BorderlessMinMax {
                max_position: (0, 0),
                max_size: (1920, 1040),
            })
        );

        // 2. 顶部任务栏（高 DPI 2560x1440，顶部 60px）
        let hidpi = Win32Rect {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        let work_top = Win32Rect {
            left: 0,
            top: 60,
            right: 2560,
            bottom: 1440,
        };
        assert_eq!(
            compute_win32_borderless_minmax(hidpi, work_top, Win32AutoHideTaskbarEdge::None),
            Some(Win32BorderlessMinMax {
                max_position: (0, 60),
                max_size: (2560, 1380),
            })
        );

        // 3. 左侧任务栏（64px）与右侧任务栏（64px）
        let work_left = Win32Rect {
            left: 64,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        assert_eq!(
            compute_win32_borderless_minmax(hidpi, work_left, Win32AutoHideTaskbarEdge::None),
            Some(Win32BorderlessMinMax {
                max_position: (64, 0),
                max_size: (2496, 1440),
            })
        );
        let work_right = Win32Rect {
            left: 0,
            top: 0,
            right: 2496,
            bottom: 1440,
        };
        assert_eq!(
            compute_win32_borderless_minmax(hidpi, work_right, Win32AutoHideTaskbarEdge::None),
            Some(Win32BorderlessMinMax {
                max_position: (0, 0),
                max_size: (2496, 1440),
            })
        );

        // 4. 副屏负坐标偏移（位于主屏左侧且 Y 轴偏上：(-1920, -120) -> (0, 960)）
        let sec_mon = Win32Rect {
            left: -1920,
            top: -120,
            right: 0,
            bottom: 960,
        };
        let sec_work_bottom = Win32Rect {
            left: -1920,
            top: -120,
            right: 0,
            bottom: 912,
        };
        assert_eq!(
            compute_win32_borderless_minmax(
                sec_mon,
                sec_work_bottom,
                Win32AutoHideTaskbarEdge::None
            ),
            Some(Win32BorderlessMinMax {
                max_position: (0, 0),
                max_size: (1920, 1032),
            })
        );
        let sec_work_top_left = Win32Rect {
            left: -1856,
            top: -72,
            right: 0,
            bottom: 960,
        };
        assert_eq!(
            compute_win32_borderless_minmax(
                sec_mon,
                sec_work_top_left,
                Win32AutoHideTaskbarEdge::None
            ),
            Some(Win32BorderlessMinMax {
                max_position: (64, 48),
                max_size: (1856, 1032),
            })
        );

        // 5. 自动隐藏任务栏（rcWork == rcMonitor）：按所在边保留 1px 触发边
        assert_eq!(
            compute_win32_borderless_minmax(primary, primary, Win32AutoHideTaskbarEdge::Bottom),
            Some(Win32BorderlessMinMax {
                max_position: (0, 0),
                max_size: (1920, 1079),
            })
        );
        assert_eq!(
            compute_win32_borderless_minmax(primary, primary, Win32AutoHideTaskbarEdge::Top),
            Some(Win32BorderlessMinMax {
                max_position: (0, 1),
                max_size: (1920, 1079),
            })
        );
        assert_eq!(
            compute_win32_borderless_minmax(primary, primary, Win32AutoHideTaskbarEdge::Left),
            Some(Win32BorderlessMinMax {
                max_position: (1, 0),
                max_size: (1919, 1080),
            })
        );
        assert_eq!(
            compute_win32_borderless_minmax(primary, primary, Win32AutoHideTaskbarEdge::Right),
            Some(Win32BorderlessMinMax {
                max_position: (0, 0),
                max_size: (1919, 1080),
            })
        );
        assert_eq!(
            compute_win32_borderless_minmax(primary, primary, Win32AutoHideTaskbarEdge::None),
            Some(Win32BorderlessMinMax {
                max_position: (0, 0),
                max_size: (1920, 1080),
            })
        );

        // 6. 非法退化矩形安全返回 None
        let empty = Win32Rect {
            left: 100,
            top: 100,
            right: 100,
            bottom: 200,
        };
        assert_eq!(
            compute_win32_borderless_minmax(empty, primary, Win32AutoHideTaskbarEdge::None),
            None
        );
        assert_eq!(
            compute_win32_borderless_minmax(primary, empty, Win32AutoHideTaskbarEdge::None),
            None
        );
    }

    #[test]
    fn aspect_locked_maximized_rect_converges_dynamic_top_bar_without_black_bars() {
        let aspect = 16.0_f32 / 9.0;

        // 1. 16:10 Retina 可见工作区（3024×1890），顶栏高度随窗口缩放变化（模拟 pixel_ui 顶栏按 min(w/1280, h/720) 缩放）
        let top_bar_fn = |w: u32, h: u32| -> f32 {
            let scale = (w as f32 / 1280.0).min(h as f32 / 720.0).max(0.5);
            (30.0 * scale).round()
        };
        let (pos, size) = compute_aspect_locked_maximized_rect(
            (0, 74),
            (3024, 1890),
            Some(aspect),
            (0, 0),
            top_bar_fn,
        );
        let final_inset = top_bar_fn(size.width, size.height);
        let content_h = size.height as f32 - final_inset;
        assert_eq!(size.width, 3024);
        assert!(size.height <= 1890);
        // 扣除目标尺寸下的新顶栏高度后，内容区严格满足 16:9（误差 <= 1px，零黑边）
        assert!((size.width as f32 - content_h * aspect).abs() <= 1.0);
        assert_eq!(pos.x, 0);
        assert_eq!(pos.y, 74 + ((1890 - size.height) / 2) as i32);

        // 2. 超宽带鱼屏（3440×1400），顶栏随高度变化：高度撑满、宽度按扣除新顶栏后的内容高收敛并水平居中
        let height_bar_fn = |w: u32, h: u32| -> f32 {
            let scale = (w as f32 / 1280.0).min(h as f32 / 720.0).max(0.5);
            (28.0 * scale).round()
        };
        let (pos_uw, size_uw) = compute_aspect_locked_maximized_rect(
            (100, 32),
            (3440, 1400),
            Some(aspect),
            (0, 0),
            height_bar_fn,
        );
        let uw_inset = height_bar_fn(size_uw.width, size_uw.height);
        let uw_content_h = size_uw.height as f32 - uw_inset;
        assert_eq!(size_uw.height, 1400);
        assert!(size_uw.width < 3440);
        assert!((size_uw.width as f32 - uw_content_h * aspect).abs() <= 1.5);
        assert_eq!(pos_uw.x, 100 + ((3440 - size_uw.width) / 2) as i32);
        assert_eq!(pos_uw.y, 32);

        // 3. 带系统装饰框窗口（frame_overhead = (16, 40)）：外框严格不越界且居中，客户区内容严格 16:9
        let (pos_dec, size_dec) = compute_aspect_locked_maximized_rect(
            (0, 0),
            (1920, 1040),
            Some(aspect),
            (16, 40),
            |_, _| 0.0,
        );
        assert!(size_dec.width + 16 <= 1920);
        assert!(size_dec.height + 40 <= 1040);
        assert!((size_dec.width as f32 - size_dec.height as f32 * aspect).abs() <= 1.0);
        assert_eq!(pos_dec.x, ((1920 - (size_dec.width + 16)) / 2) as i32);
        assert_eq!(pos_dec.y, ((1040 - (size_dec.height + 40)) / 2) as i32);

        // 4. 自由模式（keep_aspect = None）：铺满可用工作区
        let (pos_free, size_free) = compute_aspect_locked_maximized_rect(
            (0, 40),
            (1920, 1000),
            None,
            (0, 0),
            top_bar_fn,
        );
        assert_eq!(pos_free, PhysicalPosition::new(0, 40));
        assert_eq!(size_free, PhysicalSize::new(1920, 1000));
    }

    #[test]
    fn aspect_locked_size_converged_tracks_dynamic_top_bar_on_resize() {
        let aspect = 16.0_f32 / 9.0;
        // 模拟顶栏随窗口高度缩放：h = 750 时 30px，h = 1500 时 60px
        let bar_fn = |_w: u32, h: u32| -> f32 { (30.0 * (h as f32 / 750.0)).round() };
        // 宽度从 1280 拖宽到 2560，若用旧顶栏 30px 会得到 1470（破比例），收敛后应得到 1500（1440 + 60）
        let converged = compute_aspect_locked_size_converged(
            2560,
            750,
            (1280, 750),
            aspect,
            1.0,
            (800, 450),
            None,
            bar_fn,
        )
        .expect("converged size");
        assert_eq!(converged, (2560, 1500));
        let inset = bar_fn(converged.0, converged.1);
        assert!((converged.0 as f32 - (converged.1 as f32 - inset) * aspect).abs() <= 1.0);
    }

    #[test]
    fn win32_aspect_locked_minmax_and_sizing_prevent_black_bars() {
        let aspect = 16.0_f32 / 9.0;
        // 1. 1920x1080 主屏 + 40px 底部任务栏（rcWork = 1920x1040），16:9 + 30px 顶栏：
        // 最大内容高 1040 - 30 = 1010 -> 1010 * 16/9 = 1796，外框 1796x1040 并水平居中于 (62, 0)
        let mon = Win32Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let work = Win32Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let mm = compute_win32_aspect_locked_minmax(
            mon,
            work,
            Win32AutoHideTaskbarEdge::None,
            Some(aspect),
            30.0,
            (0, 0),
        )
        .expect("win32 aspect minmax");
        assert_eq!(mm.max_size, (1796, 1040));
        assert_eq!(mm.max_position, (62, 0));

        // 2. WM_SIZING 拖拽右边与左上角：严格扣除 30px 顶栏并锚定对侧边/角
        let prev = Win32Rect {
            left: 100,
            top: 100,
            right: 1380,
            bottom: 850, // 1280 x (720 + 30)
        };
        let drag_right = Win32Rect {
            left: 100,
            top: 100,
            right: 1540, // 宽 1440 -> 内容高 810 -> 总高 840
            bottom: 850,
        };
        let adj_r = adjust_win32_sizing_rect(
            WIN32_WMSZ_RIGHT,
            drag_right,
            prev,
            aspect,
            30.0,
            (0, 0),
            (800, 450),
        );
        assert_eq!(adj_r.left, 100);
        assert_eq!(adj_r.top, 100);
        assert_eq!(adj_r.right - adj_r.left, 1440);
        assert_eq!(adj_r.bottom - adj_r.top, 840);

        let drag_tl = Win32Rect {
            left: -60, // 宽 1440，锚定右下角 (1380, 850)
            top: 100,
            right: 1380,
            bottom: 850,
        };
        let adj_tl = adjust_win32_sizing_rect(
            WIN32_WMSZ_TOPLEFT,
            drag_tl,
            prev,
            aspect,
            30.0,
            (0, 0),
            (800, 450),
        );
        assert_eq!(adj_tl.right, 1380);
        assert_eq!(adj_tl.bottom, 850);
        assert_eq!(adj_tl.right - adj_tl.left, 1440);
        assert_eq!(adj_tl.bottom - adj_tl.top, 840);

        // 3. Win32WindowHookState 原子状态：全屏时解除比例锁与顶栏高度，退出全屏立即恢复
        let hook = Win32WindowHookState::new(true);
        assert!(hook.borderless.load(Ordering::Acquire));
        hook.set_keep_aspect(Some(aspect));
        hook.set_top_inset_px(30.0);
        hook.set_min_inner_size(1600, 900);
        assert_eq!(hook.min_inner_size(), (1600, 900));
        assert!((hook.active_keep_aspect().unwrap() - aspect).abs() < 1e-5);
        assert!((hook.top_inset_px() - 30.0).abs() < 1e-5);
        hook.set_fullscreen(true);
        assert!(hook.active_keep_aspect().is_none());
        assert_eq!(hook.top_inset_px(), 0.0);
        hook.set_fullscreen(false);
        assert!((hook.active_keep_aspect().unwrap() - aspect).abs() < 1e-5);
        hook.mark_pending_external_maximize();
        assert!(hook.take_pending_external_maximize());
        assert!(!hook.take_pending_external_maximize());
    }

    #[test]
    fn win32_window_cutout_default_normalization_and_cache_lifecycle() {
        struct DefaultCutoutController;
        impl AppController for DefaultCutoutController {
            fn window_title(&self) -> String {
                String::new()
            }
            fn on_ready(&mut self, _active_backend_name: &str, _renderer: &mut SakiRenderer) {}
            fn tick_and_render(
                &mut self,
                _dt: f32,
                _renderer: &mut SakiRenderer,
                _target_view: &wgpu::TextureView,
                _target_size: (u32, u32),
            ) {
            }
            fn on_pointer_move(&mut self, _vx: f32, _vy: f32) {}
            fn on_pointer_down(&mut self, _vx: f32, _vy: f32, _button: PointerButton) {}
            fn on_pointer_up(&mut self, _vx: f32, _vy: f32, _button: PointerButton) {}
            fn on_scroll(&mut self, _delta_y: f32) {}
            fn on_key(&mut self, _key: AppKey, _pressed: bool, _modifiers: AppModifiers) {}
            fn on_text_commit(&mut self, _text: &str) {}
            fn on_ime_preedit(&mut self, _text: &str) {}
            fn take_app_actions(&mut self) -> Vec<AppAction> {
                Vec::new()
            }
        }

        // 1. 默认 trait 方法返回空列表（常规窗口保持完整矩形）
        let ctrl = DefaultCutoutController;
        assert!(ctrl.window_cutout_rects_px(1280, 750, 1.0).is_empty());

        // 2. 归一化：坐标偏移补偿、越界钳位、无效矩形过滤、排序去重
        let normalized = normalize_win32_cutout_rects(
            1280,
            750,
            (2, 3),
            &[
                [1276, 4, 8, 4], // 右上超界：x+ox=1278..1286 -> 钳位到 1278..1280, y+oy=7..11
                [4, 0, 4, 4],    // 左上：6..10, 3..7
                [4, 0, 4, 4],    // 重复矩形应去重
                [0, 4, 0, 4],    // 零宽过滤
                [0, 4, 4, -2],   // 负高过滤
                [-10, -10, 5, 5], // 完全在负外侧（加偏移仍 <= 0）过滤
                [-1, 4, 5, 4],   // 左侧部分负坐标：x+ox=1..6, y+oy=7..11
            ],
        );
        assert_eq!(
            normalized,
            vec![[1, 7, 6, 11], [6, 3, 10, 7], [1278, 7, 1280, 11]]
        );

        // 3. 缓存与全屏生命周期状态机（模拟《少女蕾》左右上角 4 块 4×4 像素镂空）
        let corner_cutouts = vec![
            [4, 0, 4, 4],
            [0, 4, 4, 4],
            [1272, 0, 4, 4],
            [1276, 4, 4, 4],
        ];
        let mut applied: Option<Win32WindowCutoutKey> = None;

        // 非 true_borderless 时不应用
        assert_eq!(
            plan_win32_cutout_region_update(
                &applied,
                false,
                false,
                1280,
                750,
                (0, 0),
                &corner_cutouts,
            ),
            Win32CutoutRegionAction::NoChange
        );

        // 非全屏 true_borderless 首次应用
        let first = plan_win32_cutout_region_update(
            &applied,
            true,
            false,
            1280,
            750,
            (0, 0),
            &corner_cutouts,
        );
        let applied_key = match first {
            Win32CutoutRegionAction::Apply(k) => k,
            other => panic!("expected Apply, got {other:?}"),
        };
        assert_eq!(
            applied_key.rects,
            vec![
                [0, 4, 4, 8],
                [4, 0, 8, 4],
                [1272, 0, 1276, 4],
                [1276, 4, 1280, 8],
            ]
        );
        applied = Some(applied_key);

        // 等价乱序+重复矩形命中缓存，跳过重复 SetWindowRgn
        let reordered = vec![
            [1276, 4, 4, 4],
            [4, 0, 4, 4],
            [0, 4, 4, 4],
            [1272, 0, 4, 4],
            [4, 0, 4, 4],
        ];
        assert_eq!(
            plan_win32_cutout_region_update(
                &applied,
                true,
                false,
                1280,
                750,
                (0, 0),
                &reordered,
            ),
            Win32CutoutRegionAction::NoChange
        );

        // 窗口尺寸变化触发更新
        let resized_cutouts = vec![
            [6, 0, 6, 6],
            [0, 6, 6, 6],
            [1908, 0, 6, 6],
            [1914, 6, 6, 6],
        ];
        let resized = plan_win32_cutout_region_update(
            &applied,
            true,
            false,
            1920,
            1119,
            (0, 0),
            &resized_cutouts,
        );
        match resized {
            Win32CutoutRegionAction::Apply(k) => {
                assert_eq!((k.win_w, k.win_h), (1920, 1119));
                applied = Some(k);
            }
            other => panic!("expected Apply after resize, got {other:?}"),
        }

        // 进入全屏必须解除裁切还原完整矩形
        assert_eq!(
            plan_win32_cutout_region_update(
                &applied,
                true,
                true,
                1920,
                1080,
                (0, 0),
                &resized_cutouts,
            ),
            Win32CutoutRegionAction::ResetToFullRect
        );
        applied = None;

        // 全屏态已解除后再次同步保持 NoChange
        assert_eq!(
            plan_win32_cutout_region_update(
                &applied,
                true,
                true,
                1920,
                1080,
                (0, 0),
                &resized_cutouts,
            ),
            Win32CutoutRegionAction::NoChange
        );

        // 退出全屏重新应用镂空
        let restored = plan_win32_cutout_region_update(
            &applied,
            true,
            false,
            1280,
            750,
            (0, 0),
            &corner_cutouts,
        );
        match restored {
            Win32CutoutRegionAction::Apply(k) => applied = Some(k),
            other => panic!("expected Apply after exiting fullscreen, got {other:?}"),
        }

        // 镂空列表变为空时同样还原完整矩形
        assert_eq!(
            plan_win32_cutout_region_update(&applied, true, false, 1280, 750, (0, 0), &[]),
            Win32CutoutRegionAction::ResetToFullRect
        );
    }

    #[test]
    fn backend_candidates_are_single_backend_only_and_static_supported_list_works() {
        for os in ["windows", "macos", "linux"] {
            for choice in [
                GraphicsBackendChoice::Auto,
                GraphicsBackendChoice::Dx12,
                GraphicsBackendChoice::Vulkan,
                GraphicsBackendChoice::Metal,
                GraphicsBackendChoice::Opengl,
            ] {
                let cands = backend_init_candidates_for_os(choice, os);
                assert!(!cands.is_empty());
                for (flag, _) in &cands {
                    // 每一轮仅允许单一后端位，严禁 PRIMARY / ALL 同时拉起多套驱动栈
                    assert_eq!(flag.bits().count_ones(), 1, "os={os} choice={choice:?} flag={flag:?}");
                }
            }
        }
        // Windows Auto 必须先尝试单一 DX12，避免拉起 Vulkan/nvoglv64.dll
        let win_auto = backend_init_candidates_for_os(GraphicsBackendChoice::Auto, "windows");
        assert_eq!(
            win_auto.iter().map(|(b, _)| *b).collect::<Vec<_>>(),
            vec![wgpu::Backends::DX12, wgpu::Backends::VULKAN, wgpu::Backends::GL]
        );
        // macOS Auto 仅尝试单一 Metal
        let mac_auto = backend_init_candidates_for_os(GraphicsBackendChoice::Auto, "macos");
        assert_eq!(
            mac_auto.iter().map(|(b, _)| *b).collect::<Vec<_>>(),
            vec![wgpu::Backends::METAL]
        );
        // Linux Auto 先单一 Vulkan 再 OpenGL
        let linux_auto = backend_init_candidates_for_os(GraphicsBackendChoice::Auto, "linux");
        assert_eq!(
            linux_auto.iter().map(|(b, _)| *b).collect::<Vec<_>>(),
            vec![wgpu::Backends::VULKAN, wgpu::Backends::GL]
        );

        let supported = platform_supported_backends(wgpu::Backend::Metal);
        assert!(supported.contains(&GraphicsBackendChoice::Metal));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn downscale_macos_icon_png_caps_large_icons_to_256px_and_keeps_small_icons() {
        use std::io::Cursor;

        let make_png = |w: u32, h: u32| -> Vec<u8> {
            let img = image::RgbaImage::from_pixel(w, h, image::Rgba([0x33, 0x66, 0x99, 0xff]));
            let mut buf = Vec::new();
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png)
                .expect("encode png");
            buf
        };

        let large_png = make_png(1024, 1024);
        let scaled = downscale_macos_icon_png(&large_png);
        assert!(matches!(scaled, std::borrow::Cow::Owned(_)));
        let decoded = image::load_from_memory(&scaled).expect("decode scaled png");
        assert_eq!((decoded.width(), decoded.height()), (256, 256));

        let small_png = make_png(128, 128);
        let untouched = downscale_macos_icon_png(&small_png);
        assert!(matches!(untouched, std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn resolve_startup_backend_respects_cli_override_without_mutating_persisted_pref() {
        let dir = std::env::temp_dir().join(format!(
            "saki_app_backend_cli_test_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("graphics_backend.json");
        let saved = BackendPreference {
            active_backend: GraphicsBackendChoice::Dx12,
            pending_backend: Some(GraphicsBackendChoice::Vulkan),
        };
        saved.save(&path).expect("save pref");

        // CLI 显式指定非 Auto 时，直接覆盖且不消费/不改写磁盘上的 graphics_backend.json
        let (chosen, overridden) =
            resolve_startup_backend(GraphicsBackendChoice::Opengl, Some(&path));
        assert_eq!(chosen, GraphicsBackendChoice::Opengl);
        assert!(overridden);

        let after_cli: BackendPreference =
            serde_json::from_str(&fs::read_to_string(&path).expect("read pref")).expect("parse");
        assert_eq!(after_cli.active_backend, GraphicsBackendChoice::Dx12);
        assert_eq!(after_cli.pending_backend, Some(GraphicsBackendChoice::Vulkan));

        // CLI 未指定（Auto）时，按持久化与 pending_backend 正常加载并清除 pending_backend
        let (chosen_auto, overridden_auto) =
            resolve_startup_backend(GraphicsBackendChoice::Auto, Some(&path));
        assert_eq!(chosen_auto, GraphicsBackendChoice::Vulkan);
        assert!(!overridden_auto);

        let after_auto: BackendPreference =
            serde_json::from_str(&fs::read_to_string(&path).expect("read pref")).expect("parse");
        assert_eq!(after_auto.active_backend, GraphicsBackendChoice::Dx12);
        assert_eq!(after_auto.pending_backend, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strip_backend_cli_args_removes_separate_and_equals_forms() {
        assert_eq!(
            strip_backend_cli_args(["--project", "demo", "--backend", "opengl", "--skip-splash"]),
            vec!["--project", "demo", "--skip-splash"]
        );
        assert_eq!(
            strip_backend_cli_args(["--backend=vulkan", "--screen", "settings"]),
            vec!["--screen", "settings"]
        );
        assert_eq!(
            strip_backend_cli_args([
                "--backend",
                "dx12",
                "--backend=opengl",
                "--backend",
                "--auto-start",
                "--backend",
            ]),
            vec!["--auto-start"]
        );
    }

    #[test]
    fn parse_aspect_ratio_value_supports_colon_and_underscore() {
        assert!((parse_aspect_ratio_value("16:9").unwrap() - (16.0 / 9.0)).abs() < 1e-5);
        assert!((parse_aspect_ratio_value("16_10").unwrap() - 1.6).abs() < 1e-5);
        assert!((parse_aspect_ratio_value("5:4").unwrap() - 1.25).abs() < 1e-5);
        assert!((parse_aspect_ratio_value("5_4").unwrap() - 1.25).abs() < 1e-5);
        assert!(parse_aspect_ratio_value("free").is_none());
        assert!(parse_aspect_ratio_value("auto").is_none());
    }

    #[test]
    fn aspect_ratio_preset_rect_deducts_system_frame_overhead() {
        // 模拟带 56px 原生标题栏的窗口：工作区 1920×1040，内容区当前 1700×1000（高于可用内容区 984），
        // 切换 5:4 后外框高度（out_h + 56）不得超出工作区高度 1040，且外框居中。
        let ((x, y), (w, h)) = compute_aspect_ratio_preset_rect_with_frame(
            (100, 40),
            (1700, 1000),
            1.25,
            0.0,
            (0, 56),
            (800, 450),
            Some(((0, 40), (1920, 1040))),
        )
        .expect("preset rect with frame");
        assert!(h + 56 <= 1040, "outer height {} must fit in 1040", h + 56);
        assert!(((w as f32 / h as f32) - 1.25).abs() < 0.01);
        assert_eq!(y, 40);
        assert_eq!(x, ((1920 - w) / 2) as i32);
    }

    #[test]
    fn win32_touch_signature_and_hook_flags_behave_accurately() {
        // 普通物理鼠标 / 精确触控板 extra_info == 0，绝不能误判为触屏合成鼠标
        assert!(!is_win32_touch_synthesized_mouse(0));
        // 触控笔（MI_WP_SIGNATURE 且 bit 0x80 为 0）不按手指触屏屏蔽
        assert!(!is_win32_touch_synthesized_mouse(0xFF51_5701u32 as i32 as isize));
        // 手指触屏合成鼠标（MI_WP_SIGNATURE | 0x80）应被精准识别
        assert!(is_win32_touch_synthesized_mouse(0xFF51_5780u32 as i32 as isize));
        assert!(is_win32_touch_synthesized_mouse(0xFF51_5785u32 as i32 as isize));

        let hook = Win32WindowHookState::new(false);
        assert!(!hook.take_wheel_had_ctrl());
        hook.set_wheel_had_ctrl(true);
        assert!(hook.take_wheel_had_ctrl());
        assert!(!hook.take_wheel_had_ctrl());

        assert!(!hook.has_seen_native_touch());
        hook.mark_native_touch();
        assert!(hook.has_seen_native_touch());
    }
}
