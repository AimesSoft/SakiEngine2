//! 启动器项目自动发现与 `saki_launcher.json` 配置加载模块。
//!
//! 设计目标：
//! - 仓库顶层仅放置一份 `saki_launcher.json`，无论通过同级 macOS `SakiEngine2.app`
//!   还是嵌套一层目录的 Windows `SakiEngine2-Windows/saki_launcher.exe` 打开，都能向上定位该配置；
//! - 配置内所有相对路径均相对于 `saki_launcher.json` 所在目录（`config_dir`）解析；
//! - 严格按 `canonicalize()` 去重并跳过工具/构建/启动器自身目录；
//! - 无配置文件时完全保持原有 `Examples/`、`Games/`、`../Games/` 发现行为，并额外支持顶层自身项目探测。

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use saki_assets::ProjectMeta;
use serde::{Deserialize, Serialize};

pub const LAUNCHER_CONFIG_FILE: &str = "saki_launcher.json";
pub const MAX_CONFIG_ANCESTOR_DEPTH: usize = 4;

fn default_true() -> bool {
    true
}

/// 启动器项目扫描与工作区配置（对应 `saki_launcher.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherDiscoveryConfig {
    /// 需要扫描的根目录列表（相对 `config_dir` 或绝对路径）。
    #[serde(default)]
    pub scan_roots: Vec<String>,
    /// 是否检查每个扫描根目录自身就是有效项目（默认 `true`）。
    #[serde(default = "default_true")]
    pub scan_direct_projects: bool,
    /// 是否扫描每个扫描根目录的直接子目录（默认 `true`）。
    #[serde(default = "default_true")]
    pub scan_subdirectories: bool,
    /// 是否保留默认 `Examples/`、`Games/`、`../Games/` 扫描（默认 `true`）。
    #[serde(default = "default_true")]
    pub include_default_roots: bool,
    /// 从 `launcher_root` 向上探测祖先目录自身及直接子目录的层数（默认 `0`）。
    #[serde(default)]
    pub scan_parent_depth: usize,
    /// 可选默认选中/定位项目名或相对路径（相对 `config_dir` 或绝对路径）。
    #[serde(default)]
    pub default_project: Option<String>,
    /// 可选覆盖 `LauncherApp.workspace_root`（相对 `config_dir` 或绝对路径）。
    #[serde(default)]
    pub workspace_root: Option<String>,
}

impl Default for LauncherDiscoveryConfig {
    fn default() -> Self {
        Self {
            scan_roots: Vec::new(),
            scan_direct_projects: true,
            scan_subdirectories: true,
            include_default_roots: true,
            scan_parent_depth: 0,
            default_project: None,
            workspace_root: None,
        }
    }
}

/// 成功加载后的配置文件及其基准目录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedDiscoveryConfig {
    pub config_path: PathBuf,
    pub config_dir: PathBuf,
    pub config: LauncherDiscoveryConfig,
}

/// 启动器发现上下文（聚合 CLI、环境变量、运行目录与 `.app/Contents/Resources` 兜底路径）。
#[derive(Debug, Clone)]
pub struct LauncherDiscoveryContext {
    pub launcher_root: PathBuf,
    pub cli_config: Option<PathBuf>,
    pub env_config: Option<PathBuf>,
    pub cli_scan_roots: Vec<PathBuf>,
    pub env_scan_roots: Vec<PathBuf>,
    pub bundle_resources_dir: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
}

impl LauncherDiscoveryContext {
    /// 供内部测试或无外部覆盖的直接调用构造（仅按 `launcher_root` 向上查找 `saki_launcher.json`）。
    pub fn for_launcher_root(launcher_root: PathBuf) -> Self {
        Self {
            launcher_root,
            cli_config: None,
            env_config: None,
            cli_scan_roots: Vec::new(),
            env_scan_roots: Vec::new(),
            bundle_resources_dir: None,
            home_dir: detect_home_dir(),
        }
    }

    /// 从真实运行时 CLI 参数与环境变量构造发现上下文。
    pub fn from_runtime(
        launcher_root: PathBuf,
        cli_config: Option<PathBuf>,
        cli_scan_roots: Vec<PathBuf>,
        bundle_resources_dir: Option<PathBuf>,
    ) -> Self {
        let env_config = env::var_os("SAKI_LAUNCHER_CONFIG")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let env_scan_roots = env::var_os("SAKI_SCAN_ROOTS")
            .map(|v| {
                env::split_paths(&v)
                    .filter(|p| !p.as_os_str().is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Self {
            launcher_root,
            cli_config,
            env_config,
            cli_scan_roots,
            env_scan_roots,
            bundle_resources_dir,
            home_dir: detect_home_dir(),
        }
    }
}

/// 项目发现结果。
#[derive(Debug, Clone)]
pub struct DiscoveryResult {
    pub effective_workspace_root: PathBuf,
    pub projects: Vec<ProjectMeta>,
    pub default_project_idx: Option<usize>,
    pub loaded_config_path: Option<PathBuf>,
    pub warnings: Vec<String>,
}

/// 解析 CLI 中与发现相关的参数（`--config` 与可重复传入的 `--scan-root`）。
pub fn parse_discovery_cli_args(args: &[String]) -> (Option<PathBuf>, Vec<PathBuf>) {
    let mut cli_config: Option<PathBuf> = None;
    let mut scan_roots: Vec<PathBuf> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--config" {
            if let Some(val) = args.get(i + 1) {
                if !val.trim().is_empty() {
                    cli_config = Some(PathBuf::from(val));
                }
                i += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--config=") {
            if !val.trim().is_empty() {
                cli_config = Some(PathBuf::from(val));
            }
        } else if arg == "--scan-root" {
            if let Some(val) = args.get(i + 1) {
                if !val.trim().is_empty() {
                    scan_roots.push(PathBuf::from(val));
                }
                i += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--scan-root=") {
            if !val.trim().is_empty() {
                scan_roots.push(PathBuf::from(val));
            }
        }
        i += 1;
    }
    (cli_config, scan_roots)
}

/// 获取当前可执行文件在 macOS `.app` 包内的 `Contents/Resources` 目录（若存在）。
pub fn current_exe_bundle_resources_dir() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let res = exe.parent()?.join("../Resources");
    if res.is_dir() {
        Some(res.canonicalize().unwrap_or(res))
    } else {
        None
    }
}

fn detect_home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn canonical_or_self(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn same_path(a: &Path, b: &Path) -> bool {
    canonical_or_self(a) == canonical_or_self(b)
}

fn resolve_path_relative_to(base: &Path, raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = PathBuf::from(trimmed);
    let joined = if p.is_absolute() { p } else { base.join(p) };
    Some(canonical_or_self(&joined))
}

fn load_config_file(path: &Path) -> Result<LoadedDiscoveryConfig, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("读取启动器配置失败 ({}): {e}", path.display()))?;
    let config: LauncherDiscoveryConfig = serde_json::from_str(&text)
        .map_err(|e| format!("解析启动器配置 JSON 失败 ({}): {e}", path.display()))?;
    let canon_path = canonical_or_self(path);
    let config_dir = canon_path
        .parent()
        .map(canonical_or_self)
        .unwrap_or_else(|| PathBuf::from("."));
    Ok(LoadedDiscoveryConfig {
        config_path: canon_path,
        config_dir,
        config,
    })
}

/// 按规范优先级定位并加载 `saki_launcher.json`：
/// 1. CLI `--config <file>` 或环境变量 `SAKI_LAUNCHER_CONFIG`；
/// 2. 从 `launcher_root` 开始检查自身及向上最多 4 层祖先目录（遇到 `.git`、`$HOME` 或文件系统根时检查完该层即止）；
/// 3. macOS `.app` 只读兜底：`exe_dir/../Resources/saki_launcher.json`。
pub fn locate_discovery_config(
    ctx: &LauncherDiscoveryContext,
    warnings: &mut Vec<String>,
) -> Option<LoadedDiscoveryConfig> {
    // 1. CLI --config 或环境变量 SAKI_LAUNCHER_CONFIG
    if let Some(explicit) = ctx.cli_config.as_ref().or(ctx.env_config.as_ref()) {
        let candidate = if explicit.is_dir() {
            explicit.join(LAUNCHER_CONFIG_FILE)
        } else {
            explicit.clone()
        };
        if candidate.is_file() {
            match load_config_file(&candidate) {
                Ok(loaded) => return Some(loaded),
                Err(err) => {
                    warnings.push(err);
                    return None;
                }
            }
        } else {
            warnings.push(format!(
                "指定的启动器配置文件不存在: {}",
                candidate.display()
            ));
            return None;
        }
    }

    // 2. 从 launcher_root 逐级向上检查自身及最多 MAX_CONFIG_ANCESTOR_DEPTH 层祖先目录
    let start = canonical_or_self(&ctx.launcher_root);
    for dir in start.ancestors().take(MAX_CONFIG_ANCESTOR_DEPTH + 1) {
        let candidate = dir.join(LAUNCHER_CONFIG_FILE);
        if candidate.is_file() {
            match load_config_file(&candidate) {
                Ok(loaded) => return Some(loaded),
                Err(err) => {
                    warnings.push(err);
                    return None;
                }
            }
        }
        // 检查完当前层后，若存在 .git（目录或 worktree 文件）或已达 $HOME，则停止继续上爬
        if dir.join(".git").exists() {
            break;
        }
        if let Some(home) = ctx.home_dir.as_deref() {
            if same_path(dir, home) {
                break;
            }
        }
    }

    // 3. macOS .app 只读兜底：exe_dir/../Resources/saki_launcher.json
    if let Some(res_dir) = ctx.bundle_resources_dir.as_deref() {
        let candidate = res_dir.join(LAUNCHER_CONFIG_FILE);
        if candidate.is_file() {
            match load_config_file(&candidate) {
                Ok(loaded) => return Some(loaded),
                Err(err) => {
                    warnings.push(err);
                }
            }
        }
    }

    None
}

/// 判断直接子目录是否属于工具/构建/启动器黑名单目录。
pub fn is_blacklisted_subdir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return true;
    };
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        ".git"
            | "target"
            | "node_modules"
            | "dist"
            | "engine"
            | "runtime_templates"
            | "launcher_ui_baked"
            | ".cross_deps"
    ) {
        return true;
    }
    if lower.ends_with(".app") {
        return true;
    }
    if path.join("launcher_ui_baked").is_dir() {
        return true;
    }
    false
}

fn try_push_project(
    path: &Path,
    require_project_json: bool,
    projects: &mut Vec<ProjectMeta>,
    seen: &mut HashSet<PathBuf>,
) {
    if !path.is_dir() {
        return;
    }
    let canon = canonical_or_self(path);
    if seen.contains(&canon) {
        return;
    }
    if require_project_json && !canon.join("project.json").is_file() {
        return;
    }
    if let Some(meta) = ProjectMeta::load(&canon) {
        seen.insert(canon);
        projects.push(meta);
    }
}

fn scan_direct_subdirectories(
    root: &Path,
    projects: &mut Vec<ProjectMeta>,
    seen: &mut HashSet<PathBuf>,
) {
    let Ok(rd) = fs::read_dir(root) else {
        return;
    };
    let mut subdirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && !is_blacklisted_subdir(p))
        .collect();
    subdirs.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    for sub in subdirs {
        try_push_project(&sub, false, projects, seen);
    }
}

fn scan_root_dir(
    root: &Path,
    scan_direct: bool,
    scan_subdirs: bool,
    projects: &mut Vec<ProjectMeta>,
    seen: &mut HashSet<PathBuf>,
) {
    if !root.is_dir() {
        return;
    }
    if scan_direct {
        try_push_project(root, false, projects, seen);
    }
    if scan_subdirs {
        scan_direct_subdirectories(root, projects, seen);
    }
}

fn match_default_project(
    projects: &[ProjectMeta],
    raw_target: &str,
    config_dir: &Path,
) -> Option<usize> {
    let target = raw_target.trim();
    if target.is_empty() {
        return None;
    }
    let target_path = resolve_path_relative_to(config_dir, target);
    projects.iter().position(|p| {
        p.name.eq_ignore_ascii_case(target)
            || p.display_name == target
            || target_path
                .as_ref()
                .is_some_and(|tp| canonical_or_self(&p.path) == *tp)
    })
}

/// 根据发现上下文执行项目自动发现、去重、工作区覆盖与默认项目定位。
pub fn discover_projects_with_context(ctx: &LauncherDiscoveryContext) -> DiscoveryResult {
    let mut warnings = Vec::new();
    let loaded = locate_discovery_config(ctx, &mut warnings);

    let effective_workspace_root = loaded
        .as_ref()
        .and_then(|l| {
            l.config
                .workspace_root
                .as_deref()
                .and_then(|raw| resolve_path_relative_to(&l.config_dir, raw))
        })
        .unwrap_or_else(|| ctx.launcher_root.clone());

    let scan_direct = loaded
        .as_ref()
        .map(|l| l.config.scan_direct_projects)
        .unwrap_or(true);
    let scan_subdirs = loaded
        .as_ref()
        .map(|l| l.config.scan_subdirectories)
        .unwrap_or(true);
    let include_default_roots = loaded
        .as_ref()
        .map(|l| l.config.include_default_roots)
        .unwrap_or(true);
    let scan_parent_depth = loaded
        .as_ref()
        .map(|l| l.config.scan_parent_depth)
        .unwrap_or(0);

    let mut projects: Vec<ProjectMeta> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    // 1. 配置文件中的 scan_roots（全部相对 config_dir 解析）
    if let Some(ref l) = loaded {
        for raw_root in &l.config.scan_roots {
            if let Some(root_dir) = resolve_path_relative_to(&l.config_dir, raw_root) {
                scan_root_dir(&root_dir, scan_direct, scan_subdirs, &mut projects, &mut seen);
            }
        }
    }

    // 2. CLI --scan-root 与环境变量 SAKI_SCAN_ROOTS 追加扫描根
    for extra in ctx.cli_scan_roots.iter().chain(ctx.env_scan_roots.iter()) {
        let resolved = if extra.is_absolute() {
            canonical_or_self(extra)
        } else {
            let base = env::current_dir().unwrap_or_else(|_| ctx.launcher_root.clone());
            canonical_or_self(&base.join(extra))
        };
        scan_root_dir(&resolved, scan_direct, scan_subdirs, &mut projects, &mut seen);
    }

    // 3. scan_parent_depth：从 launcher_root 向上探测祖先目录自身及直接子目录
    if scan_parent_depth > 0 {
        let start = canonical_or_self(&ctx.launcher_root);
        for ancestor in start.ancestors().skip(1).take(scan_parent_depth) {
            scan_root_dir(ancestor, scan_direct, scan_subdirs, &mut projects, &mut seen);
            if ancestor.join(".git").exists() {
                break;
            }
            if let Some(home) = ctx.home_dir.as_deref() {
                if same_path(ancestor, home) {
                    break;
                }
            }
        }
    }

    // 4. 默认根：无配置时额外检查 launcher_root 自身是否为有效项目（含 project.json + GameScript/game）
    if loaded.is_none() {
        try_push_project(&ctx.launcher_root, true, &mut projects, &mut seen);
    }

    // 5. include_default_roots：保留原有 Examples/、Games/、../Games/ 扫描
    if include_default_roots {
        let mut default_dirs = vec![
            effective_workspace_root.join("Examples"),
            effective_workspace_root.join("Games"),
        ];
        if let Some(parent) = effective_workspace_root.parent() {
            default_dirs.push(parent.join("Games"));
        }
        // 保持与原有 ProjectMeta::discover_in 一致的名称排序，但仅作用于默认根批次，不打乱已配置的优先顺序
        let mut default_batch: Vec<ProjectMeta> = Vec::new();
        for dir in default_dirs {
            scan_direct_subdirectories(&dir, &mut default_batch, &mut seen);
        }
        default_batch.sort_by(|a, b| a.name.cmp(&b.name));
        projects.extend(default_batch);
    }

    // 6. 若配置了 default_project，则将其提升到首位并返回 default_project_idx = Some(0)
    let default_project_idx = loaded.as_ref().and_then(|l| {
        let target = l.config.default_project.as_deref()?;
        let pos = match_default_project(&projects, target, &l.config_dir)?;
        if pos > 0 {
            let item = projects.remove(pos);
            projects.insert(0, item);
        }
        Some(0)
    });

    DiscoveryResult {
        effective_workspace_root,
        projects,
        default_project_idx,
        loaded_config_path: loaded.map(|l| l.config_path),
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "saki_launcher_disc_test_{}_{}_{}",
                std::process::id(),
                tag,
                id
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self {
                path: dir.canonicalize().unwrap_or(dir),
            }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn create_sks_project(dir: &Path, display_name: Option<&str>, write_project_json: bool) {
        fs::create_dir_all(dir.join("GameScript")).expect("create GameScript");
        if write_project_json {
            let name = display_name.unwrap_or("TestProject");
            fs::write(
                dir.join("project.json"),
                format!("{{\"display_name\": \"{name}\"}}"),
            )
            .expect("write project.json");
        }
    }

    fn create_rpy_project(dir: &Path) {
        fs::create_dir_all(dir.join("game")).expect("create game dir");
    }

    #[test]
    fn locates_top_level_config_from_same_dir_macos_and_nested_windows_portable() {
        let tmp = TempDirGuard::new("win_mac_top");
        let repo_root = tmp.path.join("Menhera-Maiden");
        create_sks_project(&repo_root, Some("电波少女"), true);

        // 顶层放一份 saki_launcher.json + .git + macOS .app + Windows 嵌套便携目录
        fs::create_dir_all(repo_root.join(".git")).unwrap();
        fs::create_dir_all(repo_root.join("SakiEngine2.app/Contents/MacOS")).unwrap();
        let win_portable = repo_root.join("SakiEngine2-Windows");
        fs::create_dir_all(win_portable.join("launcher_ui_baked")).unwrap();
        // 制造一个假子项目在黑名单/启动器目录内，确保不会被扫到
        create_rpy_project(&win_portable);

        let cfg = r#"{
            "scan_roots": ["."],
            "include_default_roots": false,
            "workspace_root": ".",
            "default_project": "Menhera-Maiden"
        }"#;
        fs::write(repo_root.join(LAUNCHER_CONFIG_FILE), cfg).unwrap();

        // 场景 A：macOS SakiEngine2.app（launcher_root == repo_root）
        let mut mac_ctx = LauncherDiscoveryContext::for_launcher_root(repo_root.clone());
        mac_ctx.home_dir = Some(tmp.path.clone());
        let mac_res = discover_projects_with_context(&mac_ctx);
        assert!(mac_res.warnings.is_empty(), "{:?}", mac_res.warnings);
        assert_eq!(
            mac_res.loaded_config_path,
            Some(repo_root.join(LAUNCHER_CONFIG_FILE))
        );
        assert_eq!(mac_res.effective_workspace_root, repo_root);
        assert_eq!(mac_res.projects.len(), 1);
        assert_eq!(mac_res.projects[0].display_name, "电波少女");
        assert_eq!(mac_res.default_project_idx, Some(0));

        // 场景 B：Windows 便携目录（launcher_root == repo_root/SakiEngine2-Windows，向上跨 1 层发现配置）
        let mut win_ctx = LauncherDiscoveryContext::for_launcher_root(win_portable.clone());
        win_ctx.home_dir = Some(tmp.path.clone());
        let win_res = discover_projects_with_context(&win_ctx);
        assert!(win_res.warnings.is_empty(), "{:?}", win_res.warnings);
        assert_eq!(
            win_res.loaded_config_path,
            Some(repo_root.join(LAUNCHER_CONFIG_FILE))
        );
        assert_eq!(win_res.effective_workspace_root, repo_root);
        assert_eq!(win_res.projects.len(), 1);
        assert_eq!(win_res.projects[0].path, repo_root);
        assert_eq!(win_res.default_project_idx, Some(0));
    }

    #[test]
    fn upward_search_stops_at_git_boundary_and_depth_limit() {
        let tmp = TempDirGuard::new("git_stop");
        // 外层放配置，但内层有 .git 隔断，不应爬出 .git
        fs::write(
            tmp.path.join(LAUNCHER_CONFIG_FILE),
            r#"{"scan_roots": ["."]}"#,
        )
        .unwrap();
        let inner_repo = tmp.path.join("inner_repo");
        let launcher_dir = inner_repo.join("tools/win");
        fs::create_dir_all(inner_repo.join(".git")).unwrap();
        fs::create_dir_all(&launcher_dir).unwrap();

        let mut ctx = LauncherDiscoveryContext::for_launcher_root(launcher_dir);
        ctx.home_dir = None;
        let mut warnings = Vec::new();
        let loaded = locate_discovery_config(&ctx, &mut warnings);
        assert!(loaded.is_none(), "不应越过 .git 边界加载外部配置");

        // 深度超过 4 层时不加载（第 5 层祖先）
        let deep_root = tmp.path.join("a/b/c/d/e");
        fs::create_dir_all(&deep_root).unwrap();
        let mut deep_ctx = LauncherDiscoveryContext::for_launcher_root(deep_root);
        deep_ctx.home_dir = None;
        let loaded_deep = locate_discovery_config(&deep_ctx, &mut warnings);
        assert!(loaded_deep.is_none(), "超过 4 层祖先时不应继续上爬");

        // 恰好 4 层祖先时应能找到
        let depth4_root = tmp.path.join("a/b/c/d");
        let mut d4_ctx = LauncherDiscoveryContext::for_launcher_root(depth4_root);
        d4_ctx.home_dir = None;
        let loaded_d4 = locate_discovery_config(&d4_ctx, &mut warnings);
        assert!(loaded_d4.is_some(), "向上第 4 层祖先应命中配置");
    }

    #[test]
    fn supports_direct_subdirs_flags_default_roots_false_dedup_and_blacklist() {
        let tmp = TempDirGuard::new("flags_dedup");
        let root = tmp.path.join("workspace");
        let direct_proj = root.join("DirectGame");
        create_sks_project(&direct_proj, Some("直扫项目"), true);

        let sub_proj = direct_proj.join("SubGame");
        create_rpy_project(&sub_proj);

        // 在 default_roots (Examples/Games) 下放一个项目，测试 include_default_roots: false
        let examples_proj = root.join("Examples/DefaultOnly");
        create_rpy_project(&examples_proj);

        // 在 direct_proj 下放各种黑名单目录（即使里面伪造 game/ 目录也应跳过）
        for bad in [
            ".git",
            "target",
            "node_modules",
            "dist",
            "engine",
            "runtime_templates",
            "launcher_ui_baked",
            ".cross_deps",
            "SakiEngine2.app",
        ] {
            create_rpy_project(&direct_proj.join(bad));
        }
        let fake_win = direct_proj.join("PortableLauncher");
        fs::create_dir_all(fake_win.join("launcher_ui_baked")).unwrap();
        create_rpy_project(&fake_win);

        // 配置中重复声明同一路径（相对 + 规范），并追加到 cli_scan_roots 验证严格去重
        fs::write(
            root.join(LAUNCHER_CONFIG_FILE),
            r#"{
                "scan_roots": ["DirectGame", "./DirectGame/.", "DirectGame/SubGame"],
                "scan_direct_projects": true,
                "scan_subdirectories": true,
                "include_default_roots": false,
                "default_project": "DirectGame/SubGame"
            }"#,
        )
        .unwrap();

        let mut ctx = LauncherDiscoveryContext::for_launcher_root(root.clone());
        ctx.home_dir = Some(tmp.path.clone());
        ctx.cli_scan_roots = vec![direct_proj.clone()];

        let res = discover_projects_with_context(&ctx);
        assert_eq!(res.projects.len(), 2, "去重与黑名单后应仅有 2 个有效项目");
        // default_project 命中 SubGame 并置顶到索引 0
        assert_eq!(res.default_project_idx, Some(0));
        assert_eq!(res.projects[0].name, "SubGame");
        assert_eq!(res.projects[1].name, "DirectGame");

        // 关闭 scan_direct_projects，仅扫子目录
        fs::write(
            root.join(LAUNCHER_CONFIG_FILE),
            r#"{
                "scan_roots": ["DirectGame"],
                "scan_direct_projects": false,
                "scan_subdirectories": true,
                "include_default_roots": false
            }"#,
        )
        .unwrap();
        let mut ctx_sub = LauncherDiscoveryContext::for_launcher_root(root.clone());
        ctx_sub.home_dir = Some(tmp.path.clone());
        let res_sub = discover_projects_with_context(&ctx_sub);
        assert_eq!(res_sub.projects.len(), 1);
        assert_eq!(res_sub.projects[0].name, "SubGame");

        // 关闭 scan_subdirectories，仅扫直接目录
        fs::write(
            root.join(LAUNCHER_CONFIG_FILE),
            r#"{
                "scan_roots": ["DirectGame"],
                "scan_direct_projects": true,
                "scan_subdirectories": false,
                "include_default_roots": false
            }"#,
        )
        .unwrap();
        let mut ctx_dir = LauncherDiscoveryContext::for_launcher_root(root.clone());
        ctx_dir.home_dir = Some(tmp.path.clone());
        let res_dir = discover_projects_with_context(&ctx_dir);
        assert_eq!(res_dir.projects.len(), 1);
        assert_eq!(res_dir.projects[0].name, "DirectGame");
    }

    #[test]
    fn fallback_without_config_detects_self_project_and_default_roots() {
        let tmp = TempDirGuard::new("no_config_fallback");
        let root = tmp.path.join("SelfGame");
        create_sks_project(&root, Some("自身项目"), true);
        create_rpy_project(&root.join("Examples/ExOne"));
        create_rpy_project(&tmp.path.join("Games/SiblingGame"));

        let mut ctx = LauncherDiscoveryContext::for_launcher_root(root.clone());
        ctx.home_dir = Some(tmp.path.clone());
        let res = discover_projects_with_context(&ctx);
        assert!(res.loaded_config_path.is_none());
        let names: Vec<&str> = res.projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["SelfGame", "ExOne", "SiblingGame"]);

        // 无 project.json 时，不把 launcher_root 自身误当成项目
        let plain_root = tmp.path.join("EngineLike");
        create_sks_project(&plain_root, None, false);
        let mut plain_ctx = LauncherDiscoveryContext::for_launcher_root(plain_root);
        plain_ctx.home_dir = Some(tmp.path.clone());
        let plain_res = discover_projects_with_context(&plain_ctx);
        assert!(
            plain_res.projects.iter().all(|p| p.name != "EngineLike"),
            "无配置且无 project.json 时不应把 launcher_root 自身误识别为项目"
        );
    }

    #[test]
    fn bundle_resources_fallback_and_cli_config_override() {
        let tmp = TempDirGuard::new("bundle_and_cli");
        let root = tmp.path.join("empty_host");
        let res_dir = tmp.path.join("SakiEngine2.app/Contents/Resources");
        let target_proj = tmp.path.join("ResGame");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&res_dir).unwrap();
        create_rpy_project(&target_proj);

        fs::write(
            res_dir.join(LAUNCHER_CONFIG_FILE),
            format!(
                "{{\"scan_roots\": [\"{}\"], \"include_default_roots\": false}}",
                target_proj.display().to_string().replace('\\', "\\\\")
            ),
        )
        .unwrap();

        let mut ctx = LauncherDiscoveryContext::for_launcher_root(root.clone());
        ctx.home_dir = Some(tmp.path.clone());
        ctx.bundle_resources_dir = Some(res_dir.clone());
        let res = discover_projects_with_context(&ctx);
        assert_eq!(
            res.loaded_config_path,
            Some(res_dir.join(LAUNCHER_CONFIG_FILE))
        );
        assert_eq!(res.projects.len(), 1);
        assert_eq!(res.projects[0].name, "ResGame");

        // CLI --config 优先级高于 Resources 兜底
        let cli_proj = tmp.path.join("CliGame");
        create_rpy_project(&cli_proj);
        let cli_cfg_path = tmp.path.join("custom_launcher.json");
        fs::write(
            &cli_cfg_path,
            r#"{"scan_roots": ["CliGame"], "include_default_roots": false}"#,
        )
        .unwrap();
        ctx.cli_config = Some(cli_cfg_path.clone());
        let cli_res = discover_projects_with_context(&ctx);
        assert_eq!(cli_res.loaded_config_path, Some(cli_cfg_path));
        assert_eq!(cli_res.projects.len(), 1);
        assert_eq!(cli_res.projects[0].name, "CliGame");
    }

    #[test]
    fn scan_parent_depth_discovers_ancestor_and_sibling_projects() {
        let tmp = TempDirGuard::new("parent_depth");
        let parent_proj = tmp.path.join("TopRepo");
        create_sks_project(&parent_proj, Some("顶层游戏"), true);
        let sibling_proj = parent_proj.join("ExtraEpisode");
        create_rpy_project(&sibling_proj);

        let nested_launcher = parent_proj.join("SakiEngine2-Windows");
        fs::create_dir_all(nested_launcher.join("launcher_ui_baked")).unwrap();
        fs::write(
            nested_launcher.join(LAUNCHER_CONFIG_FILE),
            r#"{
                "scan_parent_depth": 1,
                "include_default_roots": false
            }"#,
        )
        .unwrap();

        let mut ctx = LauncherDiscoveryContext::for_launcher_root(nested_launcher);
        ctx.home_dir = Some(tmp.path.clone());
        let res = discover_projects_with_context(&ctx);
        let names: Vec<&str> = res.projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["TopRepo", "ExtraEpisode"]);
    }

    #[test]
    fn parse_cli_args_supports_config_and_repeated_scan_roots() {
        let args: Vec<String> = vec![
            "--config",
            "my.json",
            "--scan-root",
            "/a/b",
            "--scan-root=/c/d",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let (cfg, roots) = parse_discovery_cli_args(&args);
        assert_eq!(cfg, Some(PathBuf::from("my.json")));
        assert_eq!(roots, vec![PathBuf::from("/a/b"), PathBuf::from("/c/d")]);
    }
}
