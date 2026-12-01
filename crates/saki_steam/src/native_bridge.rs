//! 通过动态加载预编译 Rust 原生库 `libsaki_native_steam`（`native_steam/prebuilt/<platform>/`）
//! 读取与清除指定 App ID 的 Steam 成就。
//!
//! 严禁引入 Python/ctypes 回退，仅调用 Rust 原生 `native_steam` C ABI。

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteamAchievementInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub unlocked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteamAchievementsReport {
    pub ok: bool,
    pub app_id: Option<u32>,
    pub persona_name: String,
    pub message: String,
    pub achievements: Vec<SteamAchievementInfo>,
    pub cleared: Vec<String>,
}

impl SteamAchievementsReport {
    pub fn err(app_id: Option<u32>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            app_id,
            persona_name: String::new(),
            message: message.into(),
            achievements: Vec::new(),
            cleared: Vec::new(),
        }
    }
}

/// 查找项目的 `steam_appid.txt` 并解析 App ID。
pub fn read_project_steam_appid(
    project_dir: &Path,
    game_dir: &Path,
    extra_roots: &[PathBuf],
) -> Option<u32> {
    let mut cands = vec![
        project_dir.join("steam_appid.txt"),
        game_dir.join("steam_appid.txt"),
    ];
    for extra in extra_roots {
        cands.push(extra.join("steam_appid.txt"));
        if let Some(parent) = extra.parent() {
            cands.push(parent.join("steam_appid.txt"));
        }
    }
    for p in cands {
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(id) = raw.trim().parse::<u32>() {
                if id > 0 {
                    return Some(id);
                }
            }
        }
    }
    None
}

/// 定位当前平台的预编译 Rust 原生 `libsaki_native_steam` 动态库。
///
/// 查找优先级：
/// 1. 环境变量 `SAKI_NATIVE_STEAM_LIB`（直接指定动态库文件路径）；
/// 2. 环境变量 `SAKI_STEAM_PREBUILT_DIR`（查找 `<dir>/<platform>/<lib_name>`）；
/// 3. 当前可执行文件周边目录及 `search_roots` 中的 `native_steam/prebuilt/<platform>/`。
pub fn locate_native_steam_lib(search_roots: &[PathBuf]) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let (plat, fname) = ("macos", "libsaki_native_steam.dylib");
    #[cfg(target_os = "windows")]
    let (plat, fname) = ("windows", "saki_native_steam.dll");
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let (plat, fname) = ("linux", "libsaki_native_steam.so");

    if let Ok(raw) = std::env::var("SAKI_NATIVE_STEAM_LIB") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p.canonicalize().unwrap_or(p));
            }
        }
    }

    if let Ok(raw) = std::env::var("SAKI_STEAM_PREBUILT_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let dir = PathBuf::from(trimmed);
            let plat_cand = dir.join(plat).join(fname);
            if plat_cand.is_file() {
                return Some(plat_cand.canonicalize().unwrap_or(plat_cand));
            }
        }
    }

    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("../Resources/native_steam").join(plat).join(fname));
            candidates.push(dir.join("native_steam").join(plat).join(fname));
            for anc in dir.ancestors().take(5) {
                candidates.push(
                    anc.join("native_steam/prebuilt")
                        .join(plat)
                        .join(fname),
                );
            }
        }
    }
    for root in search_roots {
        candidates.push(root.join("native_steam/prebuilt").join(plat).join(fname));
        candidates.push(root.join("native_steam").join(plat).join(fname));
        for anc in root.ancestors().take(5) {
            candidates.push(
                anc.join("native_steam/prebuilt")
                    .join(plat)
                    .join(fname),
            );
        }
    }
    for c in candidates {
        if c.is_file() {
            return Some(c.canonicalize().unwrap_or(c));
        }
    }
    None
}

type FnInit = unsafe extern "C" fn(u32, *mut c_char, usize) -> bool;
type FnRunCallbacks = unsafe extern "C" fn();
type FnRequestStats = unsafe extern "C" fn() -> bool;
type FnStoreStats = unsafe extern "C" fn() -> bool;
type FnStatsStored = unsafe extern "C" fn() -> i32;
type FnAchievementNames = unsafe extern "C" fn(*mut c_char, usize) -> usize;
type FnAchievementAttr = unsafe extern "C" fn(*const c_char, *const c_char, *mut c_char, usize) -> usize;
type FnGetAchievement = unsafe extern "C" fn(*const c_char) -> i32;
type FnClearAchievement = unsafe extern "C" fn(*const c_char) -> bool;
type FnPersonaName = unsafe extern "C" fn(*mut c_char, usize) -> usize;

struct NativeSteamLib {
    #[allow(dead_code)]
    handle: *mut c_void,
    init: FnInit,
    run_callbacks: FnRunCallbacks,
    request_stats: FnRequestStats,
    store_stats: FnStoreStats,
    stats_stored: FnStatsStored,
    achievement_names: FnAchievementNames,
    achievement_attr: FnAchievementAttr,
    get_achievement: FnGetAchievement,
    clear_achievement: FnClearAchievement,
    persona_name: FnPersonaName,
}

#[cfg(unix)]
mod dynload {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    const RTLD_NOW: c_int = 2;

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlerror() -> *const c_char;
    }

    pub unsafe fn open(path: &Path) -> Result<*mut c_void, String> {
        let cpath = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| "动态库路径包含非法 NUL 字节".to_string())?;
        let h = unsafe { dlopen(cpath.as_ptr(), RTLD_NOW) };
        if h.is_null() {
            let err_ptr = unsafe { dlerror() };
            let msg = if err_ptr.is_null() {
                "dlopen 返回空句柄".to_string()
            } else {
                unsafe { CStr::from_ptr(err_ptr) }
                    .to_string_lossy()
                    .into_owned()
            };
            Err(msg)
        } else {
            Ok(h)
        }
    }

    pub unsafe fn sym(handle: *mut c_void, name: &str) -> Result<*mut c_void, String> {
        let cname = CString::new(name).unwrap();
        let ptr = unsafe { dlsym(handle, cname.as_ptr()) };
        if ptr.is_null() {
            Err(format!("缺少导出符号 {name}"))
        } else {
            Ok(ptr)
        }
    }
}

#[cfg(windows)]
mod dynload {
    use super::*;
    use std::os::windows::ffi::OsStrExt;

    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }

    pub unsafe fn open(path: &Path) -> Result<*mut c_void, String> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let h = unsafe { LoadLibraryW(wide.as_ptr()) };
        if h.is_null() {
            Err(format!("LoadLibraryW 失败: {}", path.display()))
        } else {
            Ok(h)
        }
    }

    pub unsafe fn sym(handle: *mut c_void, name: &str) -> Result<*mut c_void, String> {
        let cname = CString::new(name).unwrap();
        let ptr = unsafe { GetProcAddress(handle, cname.as_ptr()) };
        if ptr.is_null() {
            Err(format!("缺少导出符号 {name}"))
        } else {
            Ok(ptr)
        }
    }
}

impl NativeSteamLib {
    unsafe fn load(path: &Path) -> Result<Self, String> {
        let handle = unsafe { dynload::open(path)? };
        macro_rules! load_sym {
            ($name:literal, $ty:ty) => {{
                let ptr = unsafe { dynload::sym(handle, $name)? };
                unsafe { std::mem::transmute::<*mut c_void, $ty>(ptr) }
            }};
        }
        Ok(Self {
            handle,
            init: load_sym!("saki_steam_init", FnInit),
            run_callbacks: load_sym!("saki_steam_run_callbacks", FnRunCallbacks),
            request_stats: load_sym!("saki_steam_request_stats", FnRequestStats),
            store_stats: load_sym!("saki_steam_store_stats", FnStoreStats),
            stats_stored: load_sym!("saki_steam_stats_stored", FnStatsStored),
            achievement_names: load_sym!("saki_steam_achievement_names", FnAchievementNames),
            achievement_attr: load_sym!("saki_steam_achievement_attribute", FnAchievementAttr),
            get_achievement: load_sym!("saki_steam_get_achievement", FnGetAchievement),
            clear_achievement: load_sym!("saki_steam_clear_achievement", FnClearAchievement),
            persona_name: load_sym!("saki_steam_persona_name", FnPersonaName),
        })
    }

    fn read_c_string_buf(&self, mut writer: impl FnMut(*mut c_char, usize) -> usize) -> String {
        let mut buf = vec![0u8; 4096];
        let needed = writer(buf.as_mut_ptr().cast(), buf.len());
        if needed >= buf.len() {
            buf.resize(needed + 1, 0);
            writer(buf.as_mut_ptr().cast(), buf.len());
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    }

    fn list_achievement_names(&self) -> Vec<String> {
        let raw = self.read_c_string_buf(|p, cap| unsafe { (self.achievement_names)(p, cap) });
        raw.lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    }

    fn achievement_attr(&self, id: &str, key: &str) -> String {
        let Ok(cid) = CString::new(id) else {
            return String::new();
        };
        let Ok(ckey) = CString::new(key) else {
            return String::new();
        };
        self.read_c_string_buf(|p, cap| unsafe {
            (self.achievement_attr)(cid.as_ptr(), ckey.as_ptr(), p, cap)
        })
    }

    fn is_unlocked(&self, id: &str) -> bool {
        let Ok(cid) = CString::new(id) else {
            return false;
        };
        unsafe { (self.get_achievement)(cid.as_ptr()) == 1 }
    }

    fn clear_achievement(&self, id: &str) -> bool {
        let Ok(cid) = CString::new(id) else {
            return false;
        };
        unsafe { (self.clear_achievement)(cid.as_ptr()) }
    }

    fn persona_name(&self) -> String {
        self.read_c_string_buf(|p, cap| unsafe { (self.persona_name)(p, cap) })
    }
}

/// 在独立短生命周期子进程中调用：连接 Steam、读取成就列表并按需清除指定成就。
pub fn query_and_clear_steam_achievements(
    app_id: u32,
    clear_ids: &[String],
    search_roots: &[PathBuf],
) -> SteamAchievementsReport {
    let Some(lib_path) = locate_native_steam_lib(search_roots) else {
        return SteamAchievementsReport::err(
            Some(app_id),
            "未找到预编译 Rust Steam 原生库（native_steam/prebuilt）。",
        );
    };
    let lib = match unsafe { NativeSteamLib::load(&lib_path) } {
        Ok(l) => l,
        Err(e) => {
            return SteamAchievementsReport::err(
                Some(app_id),
                format!("加载 Steam 原生库失败 ({})：{e}", lib_path.display()),
            );
        }
    };

    let mut err_buf = vec![0u8; 512];
    let ok_init = unsafe { (lib.init)(app_id, err_buf.as_mut_ptr().cast(), err_buf.len()) };
    if !ok_init {
        let end = err_buf.iter().position(|&b| b == 0).unwrap_or(err_buf.len());
        let detail = String::from_utf8_lossy(&err_buf[..end]).trim().to_string();
        let msg = if detail.is_empty() {
            "连不上 Steam。请启动 Steam，并登录拥有该游戏的账号。".to_string()
        } else {
            format!("连不上 Steam（{detail}）。请启动 Steam 并确认已登录拥有 App ID {app_id} 的账号。")
        };
        return SteamAchievementsReport::err(Some(app_id), msg);
    }

    unsafe {
        let _ = (lib.request_stats)();
    }

    // 轮询回调直到 Steam 返回成就列表（最多 10 秒，与原版 steam_achievements.py 对齐）
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut names = Vec::new();
    while Instant::now() < deadline {
        unsafe { (lib.run_callbacks)() };
        names = lib.list_achievement_names();
        if !names.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    let persona = lib.persona_name();
    if names.is_empty() {
        return SteamAchievementsReport {
            ok: false,
            app_id: Some(app_id),
            persona_name: persona,
            message: format!("Steam 没有返回成就。请确认 App ID {app_id} 已发布成就。"),
            achievements: Vec::new(),
            cleared: Vec::new(),
        };
    }

    let mut cleared = Vec::new();
    if !clear_ids.is_empty() {
        let unknown: Vec<&str> = clear_ids
            .iter()
            .filter(|id| !names.iter().any(|n| n == *id))
            .map(String::as_str)
            .collect();
        if !unknown.is_empty() {
            return SteamAchievementsReport::err(
                Some(app_id),
                format!("Steam 上没有这些成就：{}", unknown.join("、")),
            );
        }
        for id in clear_ids {
            if !lib.clear_achievement(id) {
                return SteamAchievementsReport::err(
                    Some(app_id),
                    format!("Steam 拒绝清除成就：{id}"),
                );
            }
            cleared.push(id.clone());
        }
        if !unsafe { (lib.store_stats)() } {
            return SteamAchievementsReport::err(
                Some(app_id),
                "Steam 拒绝保存，成就没有清除。",
            );
        }
        let store_deadline = Instant::now() + Duration::from_secs(15);
        let mut stored_state = 0;
        while Instant::now() < store_deadline {
            unsafe { (lib.run_callbacks)() };
            stored_state = unsafe { (lib.stats_stored)() };
            if stored_state != 0 {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if stored_state == 0 {
            return SteamAchievementsReport::err(
                Some(app_id),
                "Steam 没有确认保存，请稍后刷新核对结果。",
            );
        }
        if stored_state < 0 {
            return SteamAchievementsReport::err(
                Some(app_id),
                "Steam 拒绝保存，成就没有清除。",
            );
        }
    }

    let mut achievements: Vec<SteamAchievementInfo> = names
        .iter()
        .map(|id| {
            let disp = lib.achievement_attr(id, "name");
            let desc = lib.achievement_attr(id, "desc");
            SteamAchievementInfo {
                id: id.clone(),
                name: if disp.is_empty() { id.clone() } else { disp },
                description: desc,
                unlocked: lib.is_unlocked(id),
            }
        })
        .collect();
    // 已解锁排在前面（与原版启动器一致）
    achievements.sort_by(|a, b| b.unlocked.cmp(&a.unlocked).then_with(|| a.id.cmp(&b.id)));

    let unlocked_cnt = achievements.iter().filter(|a| a.unlocked).count();
    let message = if !cleared.is_empty() {
        format!(
            "已清除 {} 项成就（当前已解锁 {}/{}）",
            cleared.len(),
            unlocked_cnt,
            achievements.len()
        )
    } else if !persona.is_empty() {
        format!(
            "已连接 Steam（{} · App {}）：已解锁 {}/{} 项",
            persona,
            app_id,
            unlocked_cnt,
            achievements.len()
        )
    } else {
        format!(
            "已连接 Steam（App {}）：已解锁 {}/{} 项",
            app_id,
            unlocked_cnt,
            achievements.len()
        )
    };

    SteamAchievementsReport {
        ok: true,
        app_id: Some(app_id),
        persona_name: persona,
        message,
        achievements,
        cleared,
    }
}
