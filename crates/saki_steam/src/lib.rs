//! 平台服务边界（Steam 成就 / 云存档提示 / 离线本地回退，便于 WASM 与主机替换）。

#[cfg(not(target_arch = "wasm32"))]
pub mod native_bridge;
#[cfg(not(target_arch = "wasm32"))]
pub use native_bridge::{
    SteamAchievementInfo, SteamAchievementsReport, locate_native_steam_lib,
    query_and_clear_steam_achievements, read_project_steam_appid,
};

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

pub trait PlatformServices: Send + Sync {
    fn is_connected(&self) -> bool;
    fn user_display_name(&self) -> String;
    fn unlock_achievement(&mut self, id: &str) -> Result<bool>;
    fn is_achievement_unlocked(&self, id: &str) -> bool;
    fn tick(&mut self);
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct LocalAchievementStore {
    unlocked: BTreeSet<String>,
}

/// 纯本地离线回退实现（桌面无 Steam / WASM / 开发预览默认使用）。
pub struct LocalPlatformServices {
    store_path: Option<PathBuf>,
    state: LocalAchievementStore,
}

impl LocalPlatformServices {
    pub fn new(store_path: Option<PathBuf>) -> Self {
        let state = store_path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self { store_path, state }
    }
}

impl PlatformServices for LocalPlatformServices {
    fn is_connected(&self) -> bool {
        false
    }

    fn user_display_name(&self) -> String {
        "Local Player".into()
    }

    fn unlock_achievement(&mut self, id: &str) -> Result<bool> {
        let inserted = self.state.unlocked.insert(id.to_string());
        if inserted {
            if let Some(path) = &self.store_path {
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let text = serde_json::to_string_pretty(&self.state)?;
                let _ = fs::write(path, text);
            }
        }
        Ok(inserted)
    }

    fn is_achievement_unlocked(&self, id: &str) -> bool {
        self.state.unlocked.contains(id)
    }

    fn tick(&mut self) {}
}
