//! 跨平台应用菜单栏声明协议与 macOS 原生系统顶部菜单栏 (`NSMenu`) 注册实现。
//!
//! - macOS：直接将 `AppMenuBar` 注册到系统左上角原生菜单栏 (`NSApp.mainMenu`)，支持系统快捷键与原生回调；
//! - Windows / Linux：`USES_NATIVE_SYSTEM_MENU_BAR == false`，宿主工作台读取同一份 `AppMenuBar` 在窗口顶部自绘扁平菜单栏。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

/// 当前平台是否由操作系统接管原生顶部菜单栏（macOS = true，Windows/Linux = false 改为窗口内自绘）。
pub const USES_NATIVE_SYSTEM_MENU_BAR: bool = cfg!(target_os = "macos");

#[derive(Debug, Clone)]
pub struct AppMenuShortcut {
    pub key: String,
    pub cmd_or_ctrl: bool,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

impl AppMenuShortcut {
    pub fn cmd(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            cmd_or_ctrl: true,
            ctrl: false,
            shift: false,
            alt: false,
        }
    }

    pub fn cmd_shift(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            cmd_or_ctrl: true,
            ctrl: false,
            shift: true,
            alt: false,
        }
    }

    pub fn ctrl_cmd(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            cmd_or_ctrl: true,
            ctrl: true,
            shift: false,
            alt: false,
        }
    }

    pub fn alt_cmd(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            cmd_or_ctrl: true,
            ctrl: false,
            shift: false,
            alt: true,
        }
    }

    pub fn shift(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            cmd_or_ctrl: false,
            ctrl: false,
            shift: true,
            alt: false,
        }
    }

    pub fn display_label(&self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            #[cfg(target_os = "macos")]
            parts.push("⌃");
            #[cfg(not(target_os = "macos"))]
            parts.push("Ctrl+");
        }
        if self.alt {
            #[cfg(target_os = "macos")]
            parts.push("⌥");
            #[cfg(not(target_os = "macos"))]
            parts.push("Alt+");
        }
        if self.shift {
            #[cfg(target_os = "macos")]
            parts.push("⇧");
            #[cfg(not(target_os = "macos"))]
            parts.push("Shift+");
        }
        if self.cmd_or_ctrl {
            #[cfg(target_os = "macos")]
            parts.push("⌘");
            #[cfg(not(target_os = "macos"))]
            parts.push("Ctrl+");
        }
        let k = self.key.to_ascii_uppercase();
        format!("{}{k}", parts.join(""))
    }
}

#[derive(Debug, Clone)]
pub enum AppMenuEntry {
    Item {
        id: String,
        label: String,
        shortcut: Option<AppMenuShortcut>,
    },
    Separator,
}

impl AppMenuEntry {
    pub fn item(
        id: impl Into<String>,
        label: impl Into<String>,
        shortcut: Option<AppMenuShortcut>,
    ) -> Self {
        Self::Item {
            id: id.into(),
            label: label.into(),
            shortcut,
        }
    }
}

/// 特殊保留标题：该分组中的菜单项将被并入 macOS 最左侧应用主菜单（如「偏好设置…」）。
pub const APP_MENU_EXTRAS_TITLE: &str = "__SAKI_APP_MENU_EXTRAS__";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppMenuItemState {
    pub enabled: bool,
    pub checked: bool,
}

impl AppMenuItemState {
    pub const fn new(enabled: bool, checked: bool) -> Self {
        Self { enabled, checked }
    }
}

#[derive(Debug, Clone)]
pub struct AppMenu {
    pub title: String,
    pub entries: Vec<AppMenuEntry>,
}

impl AppMenu {
    pub fn app_menu_extras(entries: Vec<AppMenuEntry>) -> Self {
        Self {
            title: APP_MENU_EXTRAS_TITLE.to_string(),
            entries,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppMenuBar {
    pub app_name: String,
    pub menus: Vec<AppMenu>,
    pub about_credits: Option<String>,
    pub about_version: Option<String>,
}

static PENDING_MENU_ACTIONS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
static PENDING_QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn drain_pending_menu_actions() -> Vec<String> {
    let lock = PENDING_MENU_ACTIONS.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *guard)
}

pub(crate) fn take_pending_quit_request() -> bool {
    PENDING_QUIT_REQUESTED.swap(false, Ordering::SeqCst)
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::*;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{ClassType, MainThreadMarker, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSAboutPanelOptionApplicationName, NSAboutPanelOptionApplicationVersion,
        NSAboutPanelOptionKey, NSApplication, NSControlStateValueOff, NSControlStateValueOn,
        NSEventModifierFlags, NSMenu, NSMenuItem,
    };
    use objc2_foundation::{NSDictionary, NSObject, NSObjectProtocol, NSString};

    #[derive(Debug, Clone)]
    struct MacAboutInfo {
        app_name: String,
        version: Option<String>,
        credits: Option<String>,
    }

    static TAG_TO_ID: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    static TARGET_KEEPALIVE: OnceLock<Mutex<usize>> = OnceLock::new();
    static ABOUT_INFO: OnceLock<Mutex<Option<MacAboutInfo>>> = OnceLock::new();

    pub fn show_about_panel(app_name: &str, version: Option<&str>, credits: Option<&str>) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        let name_val = NSString::from_str(app_name);
        let ver_val = version
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(NSString::from_str);
        let copyright_key = NSString::from_str("Copyright");
        let credits_val = credits
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(NSString::from_str);

        let mut keys: Vec<&NSAboutPanelOptionKey> = Vec::with_capacity(3);
        let mut vals: Vec<&AnyObject> = Vec::with_capacity(3);
        unsafe {
            keys.push(NSAboutPanelOptionApplicationName);
            vals.push(&*(Retained::as_ptr(&name_val) as *const AnyObject));
            if let Some(ref v) = ver_val {
                keys.push(NSAboutPanelOptionApplicationVersion);
                vals.push(&*(Retained::as_ptr(v) as *const AnyObject));
            }
            if let Some(ref c) = credits_val {
                keys.push(&*copyright_key);
                vals.push(&*(Retained::as_ptr(c) as *const AnyObject));
            }
            let dict: Retained<NSDictionary<NSAboutPanelOptionKey, AnyObject>> =
                NSDictionary::from_slices(&keys, &vals);
            app.orderFrontStandardAboutPanelWithOptions(&dict);
        }
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "SakiNativeMenuTarget"]
        struct SakiNativeMenuTarget;

        unsafe impl NSObjectProtocol for SakiNativeMenuTarget {}

        impl SakiNativeMenuTarget {
            #[unsafe(method(onMenuItem:))]
            fn on_menu_item(&self, sender: &NSMenuItem) {
                let tag = sender.tag();
                if tag >= 0 {
                    let idx = tag as usize;
                    if let Some(table) = TAG_TO_ID.get() {
                        if let Ok(guard) = table.lock() {
                            if let Some(action_id) = guard.get(idx).cloned() {
                                let q = PENDING_MENU_ACTIONS.get_or_init(|| Mutex::new(Vec::new()));
                                if let Ok(mut qg) = q.lock() {
                                    qg.push(action_id);
                                }
                            }
                        }
                    }
                }
            }

            #[unsafe(method(onAboutMenuItem:))]
            fn on_about_menu_item(&self, _sender: Option<&AnyObject>) {
                let stored = ABOUT_INFO
                    .get()
                    .and_then(|m| m.lock().ok())
                    .and_then(|g| g.clone());
                if let Some(info) = stored {
                    show_about_panel(
                        &info.app_name,
                        info.version.as_deref(),
                        info.credits.as_deref(),
                    );
                } else if let Some(mtm) = MainThreadMarker::new() {
                    let app = NSApplication::sharedApplication(mtm);
                    app.orderFrontStandardAboutPanel(None);
                }
            }

            #[unsafe(method(onQuitMenuItem:))]
            fn on_quit_menu_item(&self, _sender: Option<&AnyObject>) {
                PENDING_QUIT_REQUESTED.store(true, Ordering::SeqCst);
            }
        }
    );

    impl SakiNativeMenuTarget {
        fn new_retained() -> Retained<Self> {
            let cls = Self::class();
            unsafe { msg_send![cls, new] }
        }
    }

    fn store_keepalive_target() -> *const SakiNativeMenuTarget {
        let target = SakiNativeMenuTarget::new_retained();
        let target_ptr: *const SakiNativeMenuTarget = Retained::as_ptr(&target);
        // 保活单例 Target，直到进程退出或下次重置菜单
        let keep = TARGET_KEEPALIVE.get_or_init(|| Mutex::new(0));
        if let Ok(mut kg) = keep.lock() {
            let old = *kg;
            let leaked = Retained::into_raw(target) as usize;
            *kg = leaked;
            if old != 0 {
                unsafe {
                    let _ = Retained::from_raw(old as *mut SakiNativeMenuTarget);
                }
            }
        }
        target_ptr
    }

    fn add_entry_to_menu(
        mtm: MainThreadMarker,
        sub: &NSMenu,
        entry: &AppMenuEntry,
        id_table: &mut Vec<String>,
        target_ptr: *const SakiNativeMenuTarget,
    ) {
        match entry {
            AppMenuEntry::Separator => {
                sub.addItem(&NSMenuItem::separatorItem(mtm));
            }
            AppMenuEntry::Item {
                id,
                label,
                shortcut,
            } => {
                let tag = id_table.len() as isize;
                id_table.push(id.clone());
                let key_eq = shortcut
                    .as_ref()
                    .map(|s| s.key.to_ascii_lowercase())
                    .unwrap_or_default();
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        mtm.alloc(),
                        &NSString::from_str(label),
                        Some(sel!(onMenuItem:)),
                        &NSString::from_str(&key_eq),
                    )
                };
                if let Some(sc) = shortcut {
                    let mut flags = NSEventModifierFlags::empty();
                    if sc.cmd_or_ctrl {
                        flags |= NSEventModifierFlags::Command;
                    }
                    if sc.ctrl {
                        flags |= NSEventModifierFlags::Control;
                    }
                    if sc.shift {
                        flags |= NSEventModifierFlags::Shift;
                    }
                    if sc.alt {
                        flags |= NSEventModifierFlags::Option;
                    }
                    item.setKeyEquivalentModifierMask(flags);
                }
                item.setTag(tag);
                item.setEnabled(true);
                unsafe {
                    item.setTarget(Some(&*(target_ptr as *const AnyObject)));
                }
                sub.addItem(&item);
            }
        }
    }

    pub fn install(bar: &AppMenuBar) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };

        let table = TAG_TO_ID.get_or_init(|| Mutex::new(Vec::new()));
        let mut id_table = table.lock().unwrap_or_else(|e| e.into_inner());
        id_table.clear();

        let target_ptr = store_keepalive_target();

        let main_menu = NSMenu::new(mtm);
        main_menu.setAutoenablesItems(false);

        let has_custom_about = bar
            .about_credits
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || bar
                .about_version
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        let about_slot = ABOUT_INFO.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = about_slot.lock() {
            *guard = if has_custom_about {
                Some(MacAboutInfo {
                    app_name: bar.app_name.clone(),
                    version: bar.about_version.clone(),
                    credits: bar.about_credits.clone(),
                })
            } else {
                None
            };
        }

        // 1. 标准 macOS 最左侧应用主菜单（关于 / 拓展项如偏好设置 / 隐藏 / 隐藏其他 / 全部显示 / 退出 ⌘Q）
        let app_item = NSMenuItem::new(mtm);
        let app_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str(&bar.app_name));
        app_menu.setAutoenablesItems(false);
        unsafe {
            let about_sel = if has_custom_about {
                sel!(onAboutMenuItem:)
            } else {
                sel!(orderFrontStandardAboutPanel:)
            };
            let about = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(&format!("关于 {}", bar.app_name)),
                Some(about_sel),
                &NSString::from_str(""),
            );
            if has_custom_about {
                about.setTarget(Some(&*(target_ptr as *const AnyObject)));
            }
            about.setEnabled(true);
            app_menu.addItem(&about);

            let extras: Vec<&AppMenuEntry> = bar
                .menus
                .iter()
                .filter(|m| m.title == APP_MENU_EXTRAS_TITLE)
                .flat_map(|m| m.entries.iter())
                .collect();
            if !extras.is_empty() {
                app_menu.addItem(&NSMenuItem::separatorItem(mtm));
                for entry in extras {
                    add_entry_to_menu(mtm, &app_menu, entry, &mut id_table, target_ptr);
                }
            }

            app_menu.addItem(&NSMenuItem::separatorItem(mtm));

            let hide = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(&format!("隐藏 {}", bar.app_name)),
                Some(sel!(hide:)),
                &NSString::from_str("h"),
            );
            hide.setEnabled(true);
            app_menu.addItem(&hide);

            let hide_others = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("隐藏其他"),
                Some(sel!(hideOtherApplications:)),
                &NSString::from_str("h"),
            );
            hide_others.setKeyEquivalentModifierMask(
                NSEventModifierFlags::Command | NSEventModifierFlags::Option,
            );
            hide_others.setEnabled(true);
            app_menu.addItem(&hide_others);

            let show_all = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("全部显示"),
                Some(sel!(unhideAllApplications:)),
                &NSString::from_str(""),
            );
            show_all.setEnabled(true);
            app_menu.addItem(&show_all);

            app_menu.addItem(&NSMenuItem::separatorItem(mtm));

            let quit = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(&format!("退出 {}", bar.app_name)),
                Some(sel!(onQuitMenuItem:)),
                &NSString::from_str("q"),
            );
            quit.setTarget(Some(&*(target_ptr as *const AnyObject)));
            quit.setEnabled(true);
            app_menu.addItem(&quit);
        }
        app_item.setSubmenu(Some(&app_menu));
        main_menu.addItem(&app_item);

        let app = NSApplication::sharedApplication(mtm);

        // 2. 注册声明的顶部菜单（跳过 APP_MENU_EXTRAS_TITLE）
        for menu_def in &bar.menus {
            if menu_def.title == APP_MENU_EXTRAS_TITLE {
                continue;
            }
            let top_item = NSMenuItem::new(mtm);
            let sub = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str(&menu_def.title));
            sub.setAutoenablesItems(false);

            for entry in &menu_def.entries {
                add_entry_to_menu(mtm, &sub, entry, &mut id_table, target_ptr);
            }

            let is_window_menu = menu_def.title == "窗口" || menu_def.title == "Window";
            if is_window_menu {
                sub.addItem(&NSMenuItem::separatorItem(mtm));
                let bring_all = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        mtm.alloc(),
                        &NSString::from_str("前置全部窗口"),
                        Some(sel!(arrangeInFront:)),
                        &NSString::from_str(""),
                    )
                };
                bring_all.setEnabled(true);
                sub.addItem(&bring_all);
            }

            top_item.setSubmenu(Some(&sub));
            main_menu.addItem(&top_item);

            if is_window_menu {
                app.setWindowsMenu(Some(&sub));
            }
        }

        app.setMainMenu(Some(&main_menu));
    }

    pub fn install_quit_interceptor() {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        let Some(main_menu) = app.mainMenu() else {
            return;
        };
        let target_ptr = store_keepalive_target();
        let terminate_sel = sel!(terminate:);
        for top_item in main_menu.itemArray() {
            let Some(sub) = top_item.submenu() else {
                continue;
            };
            for item in sub.itemArray() {
                if item.action() == Some(terminate_sel) {
                    unsafe {
                        item.setAction(Some(sel!(onQuitMenuItem:)));
                        item.setTarget(Some(&*(target_ptr as *const AnyObject)));
                    }
                }
            }
        }
    }

    pub fn update_states(states: &[(&str, AppMenuItemState)]) {
        if states.is_empty() {
            return;
        }
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let Some(table) = TAG_TO_ID.get() else {
            return;
        };
        let Ok(guard) = table.lock() else {
            return;
        };
        if guard.is_empty() {
            return;
        }
        let mut tag_states: Vec<Option<AppMenuItemState>> = vec![None; guard.len()];
        for (idx, id) in guard.iter().enumerate() {
            if let Some((_, st)) = states.iter().find(|(k, _)| *k == id.as_str()) {
                tag_states[idx] = Some(*st);
            }
        }
        drop(guard);

        let app = NSApplication::sharedApplication(mtm);
        let Some(main_menu) = app.mainMenu() else {
            return;
        };
        for top_item in main_menu.itemArray() {
            let Some(sub) = top_item.submenu() else {
                continue;
            };
            for item in sub.itemArray() {
                let tag = item.tag();
                if tag >= 0 {
                    if let Some(Some(st)) = tag_states.get(tag as usize) {
                        item.setEnabled(st.enabled);
                        item.setState(if st.checked {
                            NSControlStateValueOn
                        } else {
                            NSControlStateValueOff
                        });
                    }
                }
            }
        }
    }
}

/// 在支持的平台（macOS）拦截默认菜单栏中的 `terminate:` 退出项，将其转发到 `AppController::on_close_requested`。
pub(crate) fn install_macos_quit_interceptor() {
    #[cfg(target_os = "macos")]
    {
        macos_impl::install_quit_interceptor();
    }
}

/// 在支持的平台（macOS）向系统注册原生顶部菜单栏；其他平台由窗口内自绘菜单栏接管。
pub fn install_native_menu_bar(bar: &AppMenuBar) {
    #[cfg(target_os = "macos")]
    {
        macos_impl::install(bar);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = bar;
    }
}

/// 在支持的平台（macOS）动态刷新系统菜单栏各菜单项的启用与勾选状态。
pub fn update_native_menu_states(states: &[(&str, AppMenuItemState)]) {
    #[cfg(target_os = "macos")]
    {
        macos_impl::update_states(states);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = states;
    }
}

/// 跨平台展示原生「关于」面板：
/// - macOS：调用系统标准 `orderFrontStandardAboutPanelWithOptions:` 面板；
/// - Windows / Linux：弹出系统原生 `rfd::MessageDialog` 信息框。
pub fn show_about_dialog(app_name: &str, version: Option<&str>, about_text: Option<&str>) {
    #[cfg(target_os = "macos")]
    {
        macos_impl::show_about_panel(app_name, version, about_text);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut lines = Vec::new();
        let ver = version.map(str::trim).filter(|s| !s.is_empty());
        let header = match ver {
            Some(v) => format!("{app_name} v{v}"),
            None => app_name.to_string(),
        };
        lines.push(header);
        if let Some(text) = about_text.map(str::trim).filter(|s| !s.is_empty()) {
            let default_line = ver.map(|v| format!("{app_name} {v}"));
            if default_line.as_deref() != Some(text) && text != app_name {
                lines.push(text.to_string());
            }
        }
        let _ = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Info)
            .set_title(&format!("关于 {app_name}"))
            .set_description(&lines.join("\n\n"))
            .set_buttons(rfd::MessageButtons::Ok)
            .show();
    }
}
