//! 统一的 `.sks` / `.rpy` 剧本文件发现与过滤模块（全仓单一事实源）。
//!
//! 解决多处目录遍历逻辑分叉导致非运行时目录（如 `GameScript/drafts/`、`GameScript/台本/`、`docs/` 等）
//! 被误扫入 VM、Studio 侧栏、多语言面板、Lint、导出打包或文件监听的问题。
//!
//! 核心规则：
//! 1. **忽略目录**：所有 `.` 开头目录以及常见构建/文档/草稿/归档目录一律跳过（不区分大小写）。
//! 2. **标准 `GameScript/` 结构化白名单**：当 `GameScript/` 下存在 `configs/` 或 `labels/` 子目录时，
//!    仅采集 `GameScript/*.sks`（顶层直接子文件）、`GameScript/configs/**`、`GameScript/labels/**`，
//!    绝不进入 `GameScript/` 下的其他非标准子目录（如 `drafts/`、`台本/`、`notes/`、`old/` 等）。
//!    若 `GameScript/` 为极简扁平结构（无 `configs/` 也无 `labels/`），则回退为递归扫描（仍应用忽略目录规则）。
//! 3. **项目根布局识别**：
//!    - 扫描根本身是 `GameScript/`：直接按 `GameScript` 规则扫描；
//!    - 扫描根下存在 `GameScript/` 且不存在 `game/`（纯 SKS 工程）：只扫描 `GameScript/`，
//!      不将项目根下的 `docs/`、`Assets/` 等当作脚本目录扫入；
//!    - `game/` 或 RPY/混合工程：递归扫描（应用忽略目录规则），遇到 `GameScript/` 子目录时
//!      自动对该子树切入 `GameScript` 结构化白名单规则。

use std::fs;
use std::path::{Path, PathBuf};

use crate::{ScriptFormat, detect_script_format, is_script_path};

const IGNORED_SCRIPT_DIR_NAMES_LOWER: &[&str] = &[
    "saves",
    "dist",
    "target",
    "build",
    "cache",
    "node_modules",
    "python-packages",
    "ui_src",
    "ui_baked",
    "ui_generated",
    "drafts",
    "docs",
    "台本",
    "windows",
    "macos",
    "linux",
    "web",
    "android",
    "ios",
    "test",
    "tools",
    "renpy",
    "lib",
    "tmp",
    "temp",
    "backup",
    "backups",
    "archive",
    "archives",
    "log",
    "logs",
];

/// 脚本发现格式过滤器。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScriptFormatFilter {
    All,
    SksOnly,
    RpyOnly,
}

impl ScriptFormatFilter {
    pub fn matches_format(self, fmt: ScriptFormat) -> bool {
        match self {
            Self::All => true,
            Self::SksOnly => fmt == ScriptFormat::Sks,
            Self::RpyOnly => fmt == ScriptFormat::Rpy,
        }
    }

    pub fn matches_path(self, path: &str) -> bool {
        detect_script_format(path).is_some_and(|fmt| self.matches_format(fmt))
    }

    pub fn from_optional_format(only: Option<ScriptFormat>) -> Self {
        match only {
            None => Self::All,
            Some(ScriptFormat::Sks) => Self::SksOnly,
            Some(ScriptFormat::Rpy) => Self::RpyOnly,
        }
    }
}

/// 统一判断目录名是否应在脚本发现/监听/Lint 中被忽略（不区分大小写）。
pub fn is_ignored_script_dir_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if name.starts_with('.') {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    IGNORED_SCRIPT_DIR_NAMES_LOWER.contains(&lower.as_str())
}

/// 判断一个 `GameScript` 目录是否为标准布局（直接包含 `configs/` 或 `labels/` 子目录，不区分大小写）。
pub fn is_standard_gamescript_dir(gs_dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(gs_dir) else {
        return false;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            if name.eq_ignore_ascii_case("configs") || name.eq_ignore_ascii_case("labels") {
                return true;
            }
        }
    }
    false
}

/// 从磁盘根目录 `root` 发现全部可加载的剧本文件，返回排序且去重后的路径列表（保持与 `root` 一致的前缀）。
pub fn discover_script_files(root: &Path, filter: ScriptFormatFilter) -> Vec<PathBuf> {
    if !root.is_dir() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let root_is_gamescript = root
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("gamescript"));
    let root_is_game_dir = root
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("game"));

    if root_is_gamescript {
        collect_gamescript_dir(root, filter, &mut out);
    } else {
        let (gs_dirs, has_game_dir) = inspect_root_layout(root);
        if !root_is_game_dir && !gs_dirs.is_empty() && !has_game_dir {
            // 纯 SKS 工程根：只扫描 GameScript/
            for gs_dir in gs_dirs {
                collect_gamescript_dir(&gs_dir, filter, &mut out);
            }
        } else {
            // game/ 目录、纯 RPY 工程或混合工程
            walk_general_script_dir(root, filter, &mut out);
        }
    }

    out.sort();
    out.dedup();
    out
}

/// 从磁盘根目录 `root` 发现全部可加载剧本，返回相对 `root` 且以 `/` 分隔的排序去重路径列表。
pub fn discover_script_rel_paths(root: &Path, filter: ScriptFormatFilter) -> Vec<String> {
    let mut rels: Vec<String> = discover_script_files(root, filter)
        .into_iter()
        .filter_map(|p| {
            p.strip_prefix(root)
                .ok()
                .map(|r| r.to_string_lossy().replace('\\', "/"))
        })
        .collect();
    rels.sort();
    rels.dedup();
    rels
}

/// 判定单条相对路径是否为可发现的运行时剧本路径（用于 `AssetStore`、`watcher` 等非直接 walk 场景）。
///
/// - 任一父目录命中 `is_ignored_script_dir_name` 即拒绝；
/// - 一旦相对路径穿过 `GameScript/`，在 `has_standard_gamescript == true` 时
///   仅放行 `GameScript/<file>.sks`、`GameScript/configs/...`、`GameScript/labels/...`。
pub fn is_discoverable_script_rel_path(rel_path: &str, has_standard_gamescript: bool) -> bool {
    let Some((dirs, file_name)) = split_normalized_rel_path(rel_path) else {
        return false;
    };
    if !is_script_path(file_name) {
        return false;
    }
    if dirs.iter().any(|d| is_ignored_script_dir_name(d)) {
        return false;
    }

    if let Some(gs_idx) = dirs
        .iter()
        .position(|d| d.eq_ignore_ascii_case("gamescript"))
    {
        if has_standard_gamescript {
            let sub = &dirs[gs_idx + 1..];
            if sub.is_empty() {
                return true;
            }
            return sub[0].eq_ignore_ascii_case("configs")
                || sub[0].eq_ignore_ascii_case("labels");
        }
    }
    true
}

/// 对 `AssetStore::list_files()` 等返回的逻辑相对路径全集执行与磁盘发现完全一致的过滤，返回排序去重后的剧本相对路径。
pub fn filter_discoverable_script_paths<S: AsRef<str>>(
    paths: &[S],
    filter: ScriptFormatFilter,
) -> Vec<String> {
    let mut has_gamescript = false;
    let mut has_standard_gamescript = false;
    let mut has_game_dir = false;
    let mut has_any_rpy = false;
    let mut has_root_configs_or_labels_sks = false;

    for raw in paths {
        let norm = normalize_rel_path(raw.as_ref());
        let Some((dirs, file_name)) = split_normalized_rel_path(&norm) else {
            continue;
        };
        if dirs.iter().any(|d| is_ignored_script_dir_name(d)) {
            continue;
        }
        if let Some(first) = dirs.first() {
            if first.eq_ignore_ascii_case("game") {
                has_game_dir = true;
            }
        }
        if let Some(gs_idx) = dirs
            .iter()
            .position(|d| d.eq_ignore_ascii_case("gamescript"))
        {
            has_gamescript = true;
            if let Some(sub0) = dirs.get(gs_idx + 1) {
                if sub0.eq_ignore_ascii_case("configs") || sub0.eq_ignore_ascii_case("labels") {
                    has_standard_gamescript = true;
                }
            }
        }
        match detect_script_format(file_name) {
            Some(ScriptFormat::Rpy) => {
                has_any_rpy = true;
            }
            Some(ScriptFormat::Sks) => {
                if let Some(first) = dirs.first() {
                    if first.eq_ignore_ascii_case("configs") || first.eq_ignore_ascii_case("labels")
                    {
                        has_root_configs_or_labels_sks = true;
                    }
                }
            }
            None => {}
        }
    }

    let pure_sks_layout = has_gamescript && !has_game_dir && !has_any_rpy;
    // 兼容将 `GameScript/` 本身作为 AssetStore 根挂载（如 extra_asset_roots 自动补充的同级 GameScript/）
    let root_is_standard_gamescript =
        !has_gamescript && !has_game_dir && !has_any_rpy && has_root_configs_or_labels_sks;

    let mut out = Vec::new();
    for raw in paths {
        let norm = normalize_rel_path(raw.as_ref());
        if !filter.matches_path(&norm) {
            continue;
        }
        if !is_discoverable_script_rel_path(&norm, has_standard_gamescript) {
            continue;
        }
        let Some((dirs, _)) = split_normalized_rel_path(&norm) else {
            continue;
        };
        if pure_sks_layout
            && !dirs
                .iter()
                .any(|d| d.eq_ignore_ascii_case("gamescript"))
        {
            continue;
        }
        if root_is_standard_gamescript {
            let allowed = dirs.is_empty()
                || dirs[0].eq_ignore_ascii_case("configs")
                || dirs[0].eq_ignore_ascii_case("labels");
            if !allowed {
                continue;
            }
        }
        out.push(norm);
    }

    out.sort();
    out.dedup();
    out
}

/// 结合磁盘目录 `root` 的实际布局，判断单个磁盘路径 `path` 是否属于可发现的运行时剧本（供文件监听器等复用）。
pub fn is_discoverable_script_path_in_root(
    root: &Path,
    path: &Path,
    filter: ScriptFormatFilter,
) -> bool {
    let Some(rel_path) = strip_root_rel(root, path) else {
        return false;
    };
    if !filter.matches_path(&rel_path) {
        return false;
    }

    let root_is_gamescript = root
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("gamescript"));
    if root_is_gamescript {
        let virtual_rel = format!("GameScript/{rel_path}");
        return is_discoverable_script_rel_path(&virtual_rel, is_standard_gamescript_dir(root));
    }

    let root_is_game_dir = root
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("game"));
    let (gs_dirs, has_game_dir) = inspect_root_layout(root);
    let Some((dirs, _)) = split_normalized_rel_path(&rel_path) else {
        return false;
    };

    if !root_is_game_dir && !gs_dirs.is_empty() && !has_game_dir {
        // 纯 SKS 工程根：必须在 GameScript/ 之下
        let Some(first) = dirs.first() else {
            return false;
        };
        if !first.eq_ignore_ascii_case("gamescript") {
            return false;
        }
        let gs_phys = root.join(first);
        let has_standard = if gs_phys.is_dir() {
            is_standard_gamescript_dir(&gs_phys)
        } else {
            gs_dirs.iter().any(|d| is_standard_gamescript_dir(d))
        };
        return is_discoverable_script_rel_path(&rel_path, has_standard);
    }

    // 常规/混合工程：若路径穿过 GameScript/，则依据该 GameScript/ 实际布局应用白名单
    if let Some(gs_idx) = dirs
        .iter()
        .position(|d| d.eq_ignore_ascii_case("gamescript"))
    {
        let mut gs_phys = root.to_path_buf();
        for seg in &dirs[..=gs_idx] {
            gs_phys.push(seg);
        }
        let has_standard = is_standard_gamescript_dir(&gs_phys);
        return is_discoverable_script_rel_path(&rel_path, has_standard);
    }

    is_discoverable_script_rel_path(&rel_path, false)
}

fn inspect_root_layout(root: &Path) -> (Vec<PathBuf>, bool) {
    let mut gs_dirs = Vec::new();
    let mut has_game_dir = false;
    let Ok(rd) = fs::read_dir(root) else {
        return (gs_dirs, has_game_dir);
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.eq_ignore_ascii_case("gamescript") {
            gs_dirs.push(p);
        } else if name.eq_ignore_ascii_case("game") {
            has_game_dir = true;
        }
    }
    gs_dirs.sort();
    (gs_dirs, has_game_dir)
}

fn collect_gamescript_dir(gs_dir: &Path, filter: ScriptFormatFilter, out: &mut Vec<PathBuf>) {
    if is_standard_gamescript_dir(gs_dir) {
        let Ok(rd) = fs::read_dir(gs_dir) else {
            return;
        };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if p.is_dir() {
                if name.eq_ignore_ascii_case("configs") || name.eq_ignore_ascii_case("labels") {
                    walk_non_ignored_dir(&p, filter, out);
                }
            } else if p.is_file() && matches_file_filter(&p, filter) {
                out.push(p);
            }
        }
    } else {
        walk_non_ignored_dir(gs_dir, filter, out);
    }
}

fn walk_general_script_dir(dir: &Path, filter: ScriptFormatFilter, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if p.is_dir() {
            if is_ignored_script_dir_name(name) {
                continue;
            }
            if name.eq_ignore_ascii_case("gamescript") {
                collect_gamescript_dir(&p, filter, out);
            } else {
                walk_general_script_dir(&p, filter, out);
            }
        } else if p.is_file() && matches_file_filter(&p, filter) {
            out.push(p);
        }
    }
}

fn walk_non_ignored_dir(dir: &Path, filter: ScriptFormatFilter, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if p.is_dir() {
            if is_ignored_script_dir_name(name) {
                continue;
            }
            walk_non_ignored_dir(&p, filter, out);
        } else if p.is_file() && matches_file_filter(&p, filter) {
            out.push(p);
        }
    }
}

fn matches_file_filter(path: &Path, filter: ScriptFormatFilter) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| filter.matches_path(name))
}

fn normalize_rel_path(path: &str) -> String {
    let mut norm = path.trim().replace('\\', "/");
    while let Some(rest) = norm.strip_prefix("./") {
        norm = rest.to_string();
    }
    while let Some(rest) = norm.strip_prefix('/') {
        norm = rest.to_string();
    }
    norm
}

fn split_normalized_rel_path(rel_path: &str) -> Option<(Vec<&str>, &str)> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        parts.push(seg);
    }
    let file_name = parts.pop()?;
    Some((parts, file_name))
}

fn strip_root_rel(root: &Path, path: &Path) -> Option<String> {
    if let Ok(rel) = path.strip_prefix(root) {
        return Some(rel.to_string_lossy().replace('\\', "/"));
    }
    let canon_root = root.canonicalize().ok()?;
    if let Ok(rel) = path.strip_prefix(&canon_root) {
        return Some(rel.to_string_lossy().replace('\\', "/"));
    }
    if let Ok(canon_path) = path.canonicalize() {
        if let Ok(rel) = canon_path.strip_prefix(&canon_root) {
            return Some(rel.to_string_lossy().replace('\\', "/"));
        }
    } else if let (Some(parent), Some(fname)) = (path.parent(), path.file_name()) {
        if let Ok(canon_parent) = parent.canonicalize() {
            let reconstructed = canon_parent.join(fname);
            if let Ok(rel) = reconstructed.strip_prefix(&canon_root) {
                return Some(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn make_temp_dir(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "saki_discovery_{tag}_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, "label start\nreturn\n").unwrap();
    }

    #[test]
    fn ignored_dir_names_cover_dotfiles_and_case_insensitive_blacklist() {
        assert!(is_ignored_script_dir_name(".git"));
        assert!(is_ignored_script_dir_name(".saki_cache"));
        assert!(is_ignored_script_dir_name(".vscode"));
        assert!(is_ignored_script_dir_name("drafts"));
        assert!(is_ignored_script_dir_name("DRAFTS"));
        assert!(is_ignored_script_dir_name("docs"));
        assert!(is_ignored_script_dir_name("Docs"));
        assert!(is_ignored_script_dir_name("台本"));
        assert!(is_ignored_script_dir_name("saves"));
        assert!(is_ignored_script_dir_name("ui_baked"));
        assert!(is_ignored_script_dir_name("node_modules"));
        assert!(is_ignored_script_dir_name("python-packages"));
        assert!(is_ignored_script_dir_name("backups"));
        assert!(is_ignored_script_dir_name("Archive"));
        assert!(is_ignored_script_dir_name("logs"));

        assert!(!is_ignored_script_dir_name("GameScript"));
        assert!(!is_ignored_script_dir_name("labels"));
        assert!(!is_ignored_script_dir_name("configs"));
        assert!(!is_ignored_script_dir_name("ch1"));
        assert!(!is_ignored_script_dir_name("codes"));
    }

    #[test]
    fn standard_sks_project_whitelists_gamescript_and_excludes_drafts_docs_and_taiben() {
        let root = make_temp_dir("std_sks");
        // 标准运行时脚本（应采集）
        write_file(&root.join("GameScript/configs/characters.sks"));
        write_file(&root.join("GameScript/configs/nested/poses.sks"));
        write_file(&root.join("GameScript/labels/start.sks"));
        write_file(&root.join("GameScript/labels/ch1/scene_01.sks"));
        write_file(&root.join("GameScript/misc_helper.sks"));

        // 非运行时目录（必须排除）
        write_file(&root.join("GameScript/drafts/ch1/_assembled.sks"));
        write_file(&root.join("GameScript/drafts/ch2/_assembled.sks"));
        write_file(&root.join("GameScript/台本/第1章.sks"));
        write_file(&root.join("GameScript/notes/todo.sks"));
        write_file(&root.join("GameScript/old/legacy.sks"));
        write_file(&root.join("GameScript/labels/drafts/wip.sks"));
        write_file(&root.join("GameScript/labels/.hidden/secret.sks"));
        write_file(&root.join("docs/design_example.sks"));
        write_file(&root.join("Assets/temp.sks"));
        write_file(&root.join("notes/root_note.sks"));

        let rels = discover_script_rel_paths(&root, ScriptFormatFilter::All);
        assert_eq!(
            rels,
            vec![
                "GameScript/configs/characters.sks",
                "GameScript/configs/nested/poses.sks",
                "GameScript/labels/ch1/scene_01.sks",
                "GameScript/labels/start.sks",
                "GameScript/misc_helper.sks",
            ]
        );

        // 直接扫描 GameScript 目录本身也保持完全一致
        let gs_rels =
            discover_script_rel_paths(&root.join("GameScript"), ScriptFormatFilter::SksOnly);
        assert_eq!(
            gs_rels,
            vec![
                "configs/characters.sks",
                "configs/nested/poses.sks",
                "labels/ch1/scene_01.sks",
                "labels/start.sks",
                "misc_helper.sks",
            ]
        );

        // 单路径判定与 watcher 一致
        assert!(is_discoverable_script_path_in_root(
            &root,
            &root.join("GameScript/labels/ch1/scene_01.sks"),
            ScriptFormatFilter::All
        ));
        assert!(is_discoverable_script_path_in_root(
            &root,
            &root.join("GameScript/misc_helper.sks"),
            ScriptFormatFilter::All
        ));
        assert!(!is_discoverable_script_path_in_root(
            &root,
            &root.join("GameScript/drafts/ch1/_assembled.sks"),
            ScriptFormatFilter::All
        ));
        assert!(!is_discoverable_script_path_in_root(
            &root,
            &root.join("GameScript/notes/todo.sks"),
            ScriptFormatFilter::All
        ));
        assert!(!is_discoverable_script_path_in_root(
            &root,
            &root.join("docs/design_example.sks"),
            ScriptFormatFilter::All
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn flat_gamescript_falls_back_to_recursive_scan_with_ignore_rules() {
        let root = make_temp_dir("flat_sks");
        write_file(&root.join("GameScript/start.sks"));
        write_file(&root.join("GameScript/chapter1/intro.sks"));
        write_file(&root.join("GameScript/drafts/wip.sks"));
        write_file(&root.join("GameScript/台本/raw.sks"));
        write_file(&root.join("docs/doc.sks"));

        let rels = discover_script_rel_paths(&root, ScriptFormatFilter::All);
        assert_eq!(
            rels,
            vec!["GameScript/chapter1/intro.sks", "GameScript/start.sks"]
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mixed_game_and_gamescript_project_applies_whitelist_inside_gamescript() {
        let root = make_temp_dir("mixed_proj");
        write_file(&root.join("game/codes/script.rpy"));
        write_file(&root.join("game/GameScript/configs/characters.sks"));
        write_file(&root.join("game/GameScript/labels/ch1.sks"));
        write_file(&root.join("game/GameScript/drafts/ch1_assembled.sks"));
        write_file(&root.join("game/GameScript/notes/scratch.sks"));
        write_file(&root.join("game/docs/readme_sample.rpy"));
        write_file(&root.join("game/saves/auto.rpy"));

        // 扫描 game/ 作为 game_dir
        let rels = discover_script_rel_paths(&root.join("game"), ScriptFormatFilter::All);
        assert_eq!(
            rels,
            vec![
                "GameScript/configs/characters.sks",
                "GameScript/labels/ch1.sks",
                "codes/script.rpy",
            ]
        );

        // 格式过滤
        let only_sks = discover_script_rel_paths(&root.join("game"), ScriptFormatFilter::SksOnly);
        assert_eq!(
            only_sks,
            vec![
                "GameScript/configs/characters.sks",
                "GameScript/labels/ch1.sks",
            ]
        );
        let only_rpy = discover_script_rel_paths(&root.join("game"), ScriptFormatFilter::RpyOnly);
        assert_eq!(only_rpy, vec!["codes/script.rpy"]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn relative_path_filtering_matches_disk_discovery_semantics() {
        // 标准单路径判定
        assert!(is_discoverable_script_rel_path(
            "GameScript/labels/start.sks",
            true
        ));
        assert!(is_discoverable_script_rel_path(
            "GameScript/labels/ch1/scene1.sks",
            true
        ));
        assert!(is_discoverable_script_rel_path(
            "GameScript/configs/characters.sks",
            true
        ));
        assert!(is_discoverable_script_rel_path(
            "GameScript/misc_helper.sks",
            true
        ));
        assert!(!is_discoverable_script_rel_path(
            "GameScript/drafts/ch1/_assembled.sks",
            true
        ));
        assert!(!is_discoverable_script_rel_path(
            "GameScript/台本/ch1.sks",
            true
        ));
        assert!(!is_discoverable_script_rel_path(
            "GameScript/notes/foo.sks",
            true
        ));
        assert!(!is_discoverable_script_rel_path("docs/bar.sks", true));
        assert!(!is_discoverable_script_rel_path(
            "GameScript/labels/backup/old.sks",
            true
        ));

        // 批量过滤：纯 SKS 工程
        let store_files = vec![
            "project.json",
            "Assets/images/bg/sky.png",
            "Assets/orphan.sks",
            "docs/design.sks",
            "notes/extra.sks",
            "GameScript/configs/characters.sks",
            "GameScript/labels/start.sks",
            "GameScript/labels/sub/ch1.sks",
            "GameScript/misc_helper.sks",
            "GameScript/drafts/ep1/_assembled.sks",
            "GameScript/台本/ep1.sks",
            "GameScript/scratch/unused.sks",
        ];
        let filtered = filter_discoverable_script_paths(&store_files, ScriptFormatFilter::All);
        assert_eq!(
            filtered,
            vec![
                "GameScript/configs/characters.sks",
                "GameScript/labels/start.sks",
                "GameScript/labels/sub/ch1.sks",
                "GameScript/misc_helper.sks",
            ]
        );

        // 批量过滤：混合 game/ + GameScript/
        let mixed_files = vec![
            "game/codes/intro.rpy",
            "game/GameScript/labels/sks_scene.sks",
            "game/GameScript/drafts/bad.sks",
            "game/GameScript/notes/bad2.sks",
            "docs/ignore.rpy",
        ];
        let mixed_filtered =
            filter_discoverable_script_paths(&mixed_files, ScriptFormatFilter::All);
        assert_eq!(
            mixed_filtered,
            vec![
                "game/GameScript/labels/sks_scene.sks",
                "game/codes/intro.rpy",
            ]
        );

        // 批量过滤：game/ 本身作为 store 根挂载的混合工程（无 game/ 前缀但同时存在 .rpy 与 GameScript/）
        let game_root_mixed = vec![
            "codes/intro.rpy",
            "GameScript/labels/sks_scene.sks",
            "GameScript/drafts/bad.sks",
            "GameScript/notes/bad2.sks",
            "docs/ignore.rpy",
        ];
        let game_root_mixed_filtered =
            filter_discoverable_script_paths(&game_root_mixed, ScriptFormatFilter::All);
        assert_eq!(
            game_root_mixed_filtered,
            vec!["GameScript/labels/sks_scene.sks", "codes/intro.rpy"]
        );

        // 批量过滤：GameScript 本身作为 store 根挂载
        let gs_root_files = vec![
            "configs/characters.sks",
            "labels/start.sks",
            "misc_helper.sks",
            "drafts/a.sks",
            "notes/b.sks",
        ];
        let gs_root_filtered =
            filter_discoverable_script_paths(&gs_root_files, ScriptFormatFilter::All);
        assert_eq!(
            gs_root_filtered,
            vec![
                "configs/characters.sks",
                "labels/start.sks",
                "misc_helper.sks",
            ]
        );
    }
}
