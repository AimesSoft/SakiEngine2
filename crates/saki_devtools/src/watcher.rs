//! 基于 `notify` 的跨平台全资产文件监听器（150ms 防抖）。
//!
//! 自动区分：
//! - `.rpy` 剧本变更（热重载脚本并保持当前位置）
//! - 图片变更（`.png`/`.jpg`/`.jpeg`/`.webp`，失效渲染器纹理与预合成缓存）
//! - 音频变更（`.ogg`/`.mp3`/`.wav`/`.flac`，失效音频解码缓存）
//! - `ui_src/` 变更（触发纯数据 UI 增量重烘焙）

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anyhow::Result;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

const DEBOUNCE_MS: u64 = 150;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetChange {
    ScriptChanged(PathBuf),
    ImageChanged(String),
    AudioChanged(String),
    UiSrcChanged(PathBuf),
}

pub struct ProjectFileWatcher {
    _watcher: RecommendedWatcher,
    rx: Receiver<notify::Result<Event>>,
    game_dir: PathBuf,
    ui_src_dir: PathBuf,
    extra_roots: Vec<PathBuf>,
    pending: HashMap<PathBuf, Instant>,
}

impl ProjectFileWatcher {
    pub fn start(
        project_root: &Path,
        game_dir: &Path,
        ui_src_dir: &Path,
        extra_roots: &[PathBuf],
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |res| {
            let _ = tx.send(res);
        })?;

        let mut watched = HashSet::<PathBuf>::new();
        for dir in [game_dir, ui_src_dir, project_root] {
            if dir.is_dir() {
                let canon = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
                if watched.insert(canon.clone()) {
                    let _ = watcher.watch(&canon, RecursiveMode::Recursive);
                }
            }
        }
        for extra in extra_roots {
            if extra.is_dir() {
                let canon = extra.canonicalize().unwrap_or_else(|_| extra.clone());
                if watched.insert(canon.clone()) {
                    let _ = watcher.watch(&canon, RecursiveMode::Recursive);
                }
            }
        }

        Ok(Self {
            _watcher: watcher,
            rx,
            game_dir: game_dir
                .canonicalize()
                .unwrap_or_else(|_| game_dir.to_path_buf()),
            ui_src_dir: ui_src_dir
                .canonicalize()
                .unwrap_or_else(|_| ui_src_dir.to_path_buf()),
            extra_roots: extra_roots
                .iter()
                .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
                .collect(),
            pending: HashMap::new(),
        })
    }

    /// 非阻塞轮询并输出已过 150ms 防抖窗口的资产变更列表（已去重）。
    pub fn poll_changes(&mut self) -> Vec<AssetChange> {
        let now = Instant::now();
        while let Ok(res) = self.rx.try_recv() {
            let Ok(event) = res else { continue };
            match event.kind {
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {
                    for p in event.paths {
                        if should_ignore_watch_path(&p) {
                            continue;
                        }
                        self.pending.insert(p, now);
                    }
                }
                _ => {}
            }
        }

        let debounce = Duration::from_millis(DEBOUNCE_MS);
        let ready: Vec<PathBuf> = self
            .pending
            .iter()
            .filter(|(_, ts)| now.duration_since(**ts) >= debounce)
            .map(|(p, _)| p.clone())
            .collect();

        let mut out = Vec::new();
        let mut seen_scripts = false;
        let mut seen_ui = false;
        let mut seen_images = HashSet::<String>::new();
        let mut seen_audio = HashSet::<String>::new();

        for path in ready {
            self.pending.remove(&path);
            let canon = path.canonicalize().unwrap_or_else(|_| path.clone());

            if canon.starts_with(&self.ui_src_dir) {
                let fname = canon.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if fname != "UI_AUTHORING_SPEC.md" && !seen_ui {
                    seen_ui = true;
                    out.push(AssetChange::UiSrcChanged(canon));
                }
                continue;
            }

            let ext = canon
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();

            if ext == "rpy" || ext == "sks" {
                if canon.starts_with(&self.game_dir) && !seen_scripts {
                    seen_scripts = true;
                    out.push(AssetChange::ScriptChanged(canon));
                }
                continue;
            }

            if let Some(rel) = self.to_logical_rel(&canon) {
                if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") {
                    if !rel.starts_with("saves/") && !rel.starts_with("ui_baked/") {
                        if seen_images.insert(rel.clone()) {
                            out.push(AssetChange::ImageChanged(rel));
                        }
                    }
                } else if matches!(ext.as_str(), "ogg" | "mp3" | "wav" | "flac") {
                    if seen_audio.insert(rel.clone()) {
                        out.push(AssetChange::AudioChanged(rel));
                    }
                }
            }
        }

        out
    }

    fn to_logical_rel(&self, path: &Path) -> Option<String> {
        if let Ok(rel) = path.strip_prefix(&self.game_dir) {
            return Some(rel.to_string_lossy().replace('\\', "/"));
        }
        for root in &self.extra_roots {
            if let Ok(rel) = path.strip_prefix(root) {
                return Some(rel.to_string_lossy().replace('\\', "/"));
            }
        }
        None
    }
}

fn should_ignore_watch_path(p: &Path) -> bool {
    for comp in p.components() {
        let s = comp.as_os_str().to_string_lossy();
        if s.starts_with('.') || s == "saves" || s == "ui_generated" || s == "dist" || s == "target"
        {
            return true;
        }
    }
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(ext.as_str(), "tmp" | "swp" | "save" | "bak")
}
