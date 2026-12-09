//! 基于 `notify` 的跨平台全资产文件监听器（150ms 防抖）。
//!
//! 自动区分：
//! - `.rpy` 剧本变更（热重载脚本并保持当前位置）
//! - 图片变更（`.png`/`.jpg`/`.jpeg`/`.webp`，失效渲染器纹理与预合成缓存）
//! - 音频变更（`.ogg`/`.mp3`/`.wav`/`.flac`/`.m4a`/`.opus`，失效音频解码缓存）
//! - `ui_src/` 变更（触发纯数据 UI 增量重烘焙）

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anyhow::Result;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use saki_script::{
    ScriptFormatFilter, is_discoverable_script_path_in_root, is_ignored_script_dir_name,
};

const DEBOUNCE_MS: u64 = 150;
const SELF_WRITE_SUPPRESS_MS: u64 = 2000;

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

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
    project_root: PathBuf,
    game_dir: PathBuf,
    ui_src_dir: PathBuf,
    extra_roots: Vec<PathBuf>,
    pending: HashMap<PathBuf, Instant>,
    /// 记录编辑器自身刚写入的脚本路径及其内容哈希，避免自保存触发 150ms 后的冗余热重载与 Toast。
    suppressed_scripts: HashMap<PathBuf, (u64, Instant)>,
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
            project_root: project_root
                .canonicalize()
                .unwrap_or_else(|_| project_root.to_path_buf()),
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
            suppressed_scripts: HashMap::new(),
        })
    }

    /// 登记当前进程主动写盘的脚本文件及其文本内容，在短窗口内若磁盘内容与登记一致则忽略回弹事件。
    pub fn mark_self_written(&mut self, path: &Path, content: &str) {
        let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let hash = fnv1a_64(content.as_bytes());
        let expires_at = Instant::now() + Duration::from_millis(SELF_WRITE_SUPPRESS_MS);
        self.suppressed_scripts.insert(canon, (hash, expires_at));
    }

    fn is_suppressed_self_write(&mut self, canon: &Path, now: Instant) -> bool {
        self.suppressed_scripts.retain(|_, (_, exp)| *exp > now);
        let Some(&(expected_hash, _)) = self.suppressed_scripts.get(canon) else {
            return false;
        };
        if let Ok(disk_bytes) = std::fs::read(canon) {
            if fnv1a_64(&disk_bytes) == expected_hash {
                return true;
            }
        }
        // 磁盘内容已与自写入内容不同（例如外部编辑器紧接着做了修改），立刻解除抑制
        self.suppressed_scripts.remove(canon);
        false
    }

    /// 非阻塞轮询并输出已过 150ms 防抖窗口的资产变更列表（已去重）。
    pub fn poll_changes(&mut self) -> Vec<AssetChange> {
        let now = Instant::now();
        while let Ok(res) = self.rx.try_recv() {
            let Ok(event) = res else { continue };
            match event.kind {
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {
                    for p in event.paths {
                        if self.should_ignore_path(&p) {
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
                if self.is_suppressed_self_write(&canon, now) {
                    continue;
                }
                if is_discoverable_script_path_in_root(
                    &self.game_dir,
                    &canon,
                    ScriptFormatFilter::All,
                ) && !seen_scripts
                {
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
                } else if matches!(ext.as_str(), "ogg" | "mp3" | "wav" | "flac" | "m4a" | "opus") {
                    if seen_audio.insert(rel.clone()) {
                        out.push(AssetChange::AudioChanged(rel));
                    }
                }
            }
        }

        out
    }

    fn should_ignore_path(&self, path: &Path) -> bool {
        let mut roots: Vec<&Path> = vec![self.game_dir.as_path(), self.project_root.as_path()];
        for extra in &self.extra_roots {
            roots.push(extra.as_path());
        }
        should_ignore_watch_path(path, &self.ui_src_dir, &roots)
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

fn should_ignore_watch_path(p: &Path, ui_src_dir: &Path, roots: &[&Path]) -> bool {
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(ext.as_str(), "tmp" | "swp" | "save" | "bak") {
        return true;
    }

    // `ui_src/` 目录自身用于触发 UI 增量烘焙，只检查其内部相对子目录是否命中忽略名单
    if let Ok(rel_ui) = p.strip_prefix(ui_src_dir) {
        return relative_path_has_ignored_dir(rel_ui);
    }

    for root in roots {
        if let Ok(rel) = p.strip_prefix(root) {
            return relative_path_has_ignored_dir(rel);
        }
    }

    for comp in p.components() {
        let s = comp.as_os_str().to_string_lossy();
        if s.starts_with('.')
            || matches!(
                s.to_ascii_lowercase().as_str(),
                "saves" | "ui_generated" | "dist" | "target" | "drafts" | "docs" | "台本"
            )
        {
            return true;
        }
    }
    false
}

fn relative_path_has_ignored_dir(rel: &Path) -> bool {
    let parent = rel.parent().unwrap_or_else(|| Path::new(""));
    for comp in parent.components() {
        let s = comp.as_os_str().to_string_lossy();
        if is_ignored_script_dir_name(&s) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static WATCHER_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn watcher_ignores_drafts_docs_taiben_and_keeps_valid_scripts_and_ui_src() {
        let seq = WATCHER_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "saki_watcher_discovery_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("GameScript/configs")).unwrap();
        fs::create_dir_all(root.join("GameScript/labels/ch1")).unwrap();
        fs::create_dir_all(root.join("GameScript/drafts/ep1")).unwrap();
        fs::create_dir_all(root.join("GameScript/notes")).unwrap();
        fs::create_dir_all(root.join("GameScript/台本")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join("ui_src")).unwrap();

        let ui_src = root.join("ui_src");
        let roots = [root.as_path()];

        // 合法脚本与 ui_src 不被忽略
        assert!(!should_ignore_watch_path(
            &root.join("GameScript/labels/ch1/scene.sks"),
            &ui_src,
            &roots
        ));
        assert!(!should_ignore_watch_path(
            &root.join("ui_src/index.html"),
            &ui_src,
            &roots
        ));

        // 忽略目录与临时文件被过滤
        assert!(should_ignore_watch_path(
            &root.join("GameScript/drafts/ep1/_assembled.sks"),
            &ui_src,
            &roots
        ));
        assert!(should_ignore_watch_path(
            &root.join("GameScript/台本/ep1.sks"),
            &ui_src,
            &roots
        ));
        assert!(should_ignore_watch_path(
            &root.join("docs/guide.sks"),
            &ui_src,
            &roots
        ));
        assert!(should_ignore_watch_path(
            &root.join("GameScript/labels/start.sks.swp"),
            &ui_src,
            &roots
        ));

        // 脚本发现规则再兜底拦住非标准子目录（如 GameScript/notes/）
        assert!(is_discoverable_script_path_in_root(
            &root,
            &root.join("GameScript/labels/ch1/scene.sks"),
            ScriptFormatFilter::All
        ));
        assert!(!is_discoverable_script_path_in_root(
            &root,
            &root.join("GameScript/notes/scratch.sks"),
            ScriptFormatFilter::All
        ));
        assert!(!is_discoverable_script_path_in_root(
            &root,
            &root.join("GameScript/drafts/ep1/_assembled.sks"),
            ScriptFormatFilter::All
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn watcher_suppresses_self_written_script_only_when_content_matches() {
        let seq = WATCHER_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "saki_watcher_self_write_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&root);
        let labels_dir = root.join("GameScript/labels");
        let ui_src = root.join("ui_src");
        fs::create_dir_all(&labels_dir).unwrap();
        fs::create_dir_all(&ui_src).unwrap();
        let sks = labels_dir.join("start.sks");
        let v1 = "label start\n\"自动保存内容\"\nreturn\n";
        fs::write(&sks, v1).unwrap();

        let mut watcher = ProjectFileWatcher::start(&root, &root, &ui_src, &[]).unwrap();
        watcher.mark_self_written(&sks, v1);
        let canon = sks.canonicalize().unwrap();
        assert!(watcher.is_suppressed_self_write(&canon, Instant::now()));

        // 外部编辑器改写了不同内容后必须立即解除抑制，正常通知热重载
        let v2 = "label start\n\"外部修改内容\"\nreturn\n";
        fs::write(&sks, v2).unwrap();
        assert!(!watcher.is_suppressed_self_write(&canon, Instant::now()));

        let _ = fs::remove_dir_all(&root);
    }
}
