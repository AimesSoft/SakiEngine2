//! Native Steamworks C ABI bridge for SakiEngine2: wraps the `steamworks`
//! crate and is dynamically loaded at runtime by `crates/saki_steam`.
//!
//! Every export answers with a failure value when Steam is not initialized,
//! and catches panics so they never unwind across the FFI boundary.

use std::ffi::{c_char, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use steamworks::{sys, AppId, Client, GameOverlayActivated, NotificationPosition, TimelineGameMode, UserStatsStored};

static CLIENT: Mutex<Option<Client>> = Mutex::new(None);
static OVERLAY_ACTIVE: AtomicBool = AtomicBool::new(false);
static STATS_STORED: AtomicI32 = AtomicI32::new(0);

fn with_client<T>(fallback: T, action: impl FnOnce(&Client) -> T) -> T {
    let client = CLIENT.lock().ok().and_then(|client| client.clone());
    match client {
        Some(client) => catch_unwind(AssertUnwindSafe(|| action(&client))).unwrap_or(fallback),
        None => fallback,
    }
}

unsafe fn text<'a>(value: *const c_char) -> Option<&'a str> {
    if value.is_null() {
        return None;
    }
    CStr::from_ptr(value).to_str().ok()
}

/// Copies `value` with a terminating NUL and returns its full length, which
/// tells the caller to retry with a larger buffer when it reaches `capacity`.
unsafe fn write_text(value: &str, buffer: *mut c_char, capacity: usize) -> usize {
    if !buffer.is_null() && capacity > 0 {
        let count = value.len().min(capacity - 1);
        ptr::copy_nonoverlapping(value.as_ptr().cast(), buffer, count);
        *buffer.add(count) = 0;
    }
    value.len()
}

fn init(app_id: u32) -> Result<(), String> {
    let mut client = CLIENT.lock().map_err(|error| error.to_string())?;
    // Ren'Py reloads its scripts inside the same process.
    if client.is_none() {
        // Debug keeps Steam's own message; Display drops it.
        let steam = Client::init_app(AppId(app_id)).map_err(|error| format!("{error:?}"))?;
        // Lives as long as the process, so the handle is never dropped.
        std::mem::forget(steam.register_callback(|event: GameOverlayActivated| {
            OVERLAY_ACTIVE.store(event.active, Ordering::Relaxed);
        }));
        std::mem::forget(steam.register_callback(|event: UserStatsStored| {
            STATS_STORED.store(if event.result.is_ok() { 1 } else { -1 }, Ordering::Relaxed);
        }));
        *client = Some(steam);
    }
    Ok(())
}

/// True when Steam is relaunching the game, which must then quit at once.
/// Call before `saki_steam_init`.
#[no_mangle]
pub extern "C" fn saki_steam_restart_if_necessary(app_id: u32) -> bool {
    catch_unwind(|| steamworks::restart_app_if_necessary(AppId(app_id))).unwrap_or(false)
}

/// Starts Steam for `app_id`. On failure writes the reason into `error`.
#[no_mangle]
pub unsafe extern "C" fn saki_steam_init(app_id: u32, error: *mut c_char, capacity: usize) -> bool {
    let result = catch_unwind(|| init(app_id)).unwrap_or_else(|_| Err("panic in Steam init".to_string()));
    match result {
        Ok(()) => true,
        Err(message) => {
            write_text(&message, error, capacity);
            false
        }
    }
}

#[no_mangle]
pub extern "C" fn saki_steam_app_id() -> u32 {
    with_client(0, |client| client.utils().app_id().0)
}

#[no_mangle]
pub extern "C" fn saki_steam_run_callbacks() {
    with_client((), |client| client.run_callbacks());
}

#[no_mangle]
pub extern "C" fn saki_steam_request_stats() -> bool {
    with_client(false, |client| {
        client.user_stats().request_user_stats(client.user().steam_id().raw());
        true
    })
}

#[no_mangle]
pub extern "C" fn saki_steam_store_stats() -> bool {
    STATS_STORED.store(0, Ordering::Relaxed);
    with_client(false, |client| client.user_stats().store_stats().is_ok())
}

/// 1 once Steam has saved the last store, -1 if it refused, 0 until it answers.
#[no_mangle]
pub extern "C" fn saki_steam_stats_stored() -> i32 {
    STATS_STORED.load(Ordering::Relaxed)
}

/// Writes the achievement API names, one per line.
#[no_mangle]
pub unsafe extern "C" fn saki_steam_achievement_names(buffer: *mut c_char, capacity: usize) -> usize {
    let names = with_client(None, |client| {
        let stats = client.user_stats();
        // The names panic until Steam has loaded the stats.
        stats.get_num_achievements().ok().and_then(|_| stats.get_achievement_names())
    });
    write_text(&names.unwrap_or_default().join("\n"), buffer, capacity)
}

/// Writes the "name" or "desc" of an achievement, in the language Steam is using.
#[no_mangle]
pub unsafe extern "C" fn saki_steam_achievement_attribute(
    name: *const c_char,
    key: *const c_char,
    buffer: *mut c_char,
    capacity: usize,
) -> usize {
    let (Some(name), Some(key)) = (text(name), text(key)) else { return 0 };
    let value = with_client(String::new(), |client| {
        let stats = client.user_stats();
        let achievement = stats.achievement(name);
        achievement.get_achievement_display_attribute(key).unwrap_or_default().to_string()
    });
    write_text(&value, buffer, capacity)
}

/// 1 when unlocked, 0 when locked, -1 when unknown to Steam.
#[no_mangle]
pub unsafe extern "C" fn saki_steam_get_achievement(name: *const c_char) -> i32 {
    let Some(name) = text(name) else { return -1 };
    with_client(-1, |client| match client.user_stats().achievement(name).get() {
        Ok(unlocked) => i32::from(unlocked),
        Err(()) => -1,
    })
}

/// Asks Steam what share of players hold each achievement. The answer arrives
/// through `saki_steam_run_callbacks`.
#[no_mangle]
pub extern "C" fn saki_steam_request_global_percents() -> bool {
    with_client(false, |client| {
        client.user_stats().request_global_achievement_percentages(|_| {});
        true
    })
}

/// The percentage of players who hold `name`, or -1 if Steam has no figure for it.
#[no_mangle]
pub unsafe extern "C" fn saki_steam_global_percent(name: *const c_char) -> f32 {
    let Some(name) = text(name) else { return -1.0 };
    with_client(-1.0, |client| {
        client.user_stats().achievement(name).get_achievement_achieved_percent().unwrap_or(-1.0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn saki_steam_set_achievement(name: *const c_char) -> bool {
    let Some(name) = text(name) else { return false };
    with_client(false, |client| client.user_stats().achievement(name).set().is_ok())
}

#[no_mangle]
pub unsafe extern "C" fn saki_steam_clear_achievement(name: *const c_char) -> bool {
    let Some(name) = text(name) else { return false };
    with_client(false, |client| client.user_stats().achievement(name).clear().is_ok())
}

#[no_mangle]
pub unsafe extern "C" fn saki_steam_indicate_progress(name: *const c_char, current: u32, maximum: u32) -> bool {
    if text(name).is_none() {
        return false;
    }
    with_client(false, |_| {
        sys::SteamAPI_ISteamUserStats_IndicateAchievementProgress(sys::SteamAPI_SteamUserStats_v013(), name, current, maximum)
    })
}

#[no_mangle]
pub unsafe extern "C" fn saki_steam_persona_name(buffer: *mut c_char, capacity: usize) -> usize {
    write_text(&with_client(String::new(), |client| client.friends().name()), buffer, capacity)
}

#[no_mangle]
pub unsafe extern "C" fn saki_steam_ui_language(buffer: *mut c_char, capacity: usize) -> usize {
    write_text(&with_client(String::new(), |client| client.utils().ui_language()), buffer, capacity)
}

#[no_mangle]
pub unsafe extern "C" fn saki_steam_game_language(buffer: *mut c_char, capacity: usize) -> usize {
    write_text(&with_client(String::new(), |client| client.apps().current_game_language()), buffer, capacity)
}

/// `position` counts top left, top right, bottom left, bottom right from 0.
#[no_mangle]
pub extern "C" fn saki_steam_set_notification_position(position: i32) {
    let position = match position {
        0 => NotificationPosition::TopLeft,
        2 => NotificationPosition::BottomLeft,
        3 => NotificationPosition::BottomRight,
        _ => NotificationPosition::TopRight,
    };
    with_client((), |client| client.utils().set_overlay_notification_position(position));
}

#[no_mangle]
pub extern "C" fn saki_steam_overlay_enabled() -> bool {
    with_client(false, |client| client.utils().is_overlay_enabled())
}

#[no_mangle]
pub extern "C" fn saki_steam_overlay_needs_present() -> bool {
    with_client(false, |_| unsafe { sys::SteamAPI_ISteamUtils_BOverlayNeedsPresent(sys::SteamAPI_SteamUtils_v010()) })
}

/// True while the player has the full Steam overlay open.
#[no_mangle]
pub extern "C" fn saki_steam_overlay_active() -> bool {
    OVERLAY_ACTIVE.load(Ordering::Relaxed)
}

/// Opens the Steam overlay on `dialog`, such as "Friends".
#[no_mangle]
pub unsafe extern "C" fn saki_steam_activate_overlay(dialog: *const c_char) {
    let Some(dialog) = text(dialog) else { return };
    with_client((), |client| client.friends().activate_game_overlay(dialog));
}

#[no_mangle]
pub extern "C" fn saki_steam_big_picture() -> bool {
    with_client(false, |client| client.utils().is_steam_in_big_picture_mode())
}

#[no_mangle]
pub extern "C" fn saki_steam_deck() -> bool {
    with_client(false, |client| client.utils().is_steam_running_on_steam_deck())
}

/// `menus` selects between the menu and playing modes of the Steam timeline.
#[no_mangle]
pub extern "C" fn saki_steam_set_timeline_mode(menus: bool) {
    let mode = if menus { TimelineGameMode::Menus } else { TimelineGameMode::Playing };
    with_client((), |client| client.timeline().set_timeline_game_mode(mode));
}

/// Shows `description` on the Steam timeline; an empty one clears it.
#[no_mangle]
pub unsafe extern "C" fn saki_steam_set_timeline_state(description: *const c_char) {
    let Some(description) = text(description) else { return };
    with_client((), |client| {
        if description.is_empty() {
            client.timeline().clear_timeline_state_description(Duration::ZERO);
        } else {
            client.timeline().set_timeline_state_description(description, Duration::ZERO);
        }
    });
}
