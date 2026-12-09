//! SakiEngine2 纯 Rust 命令行工具：
//! `ui-check` / `ui-dev` / `bake-ui` / `gen-spec` / `lint` / `convert` / `inspect-save` / `migrate-saki1` / `export`

mod export;
mod icon_embed;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

use anyhow::{Result, anyhow};
use export::{
    ExportOptions, ExportTarget, export_project, format_verify_template_report, verify_template_path,
};
use saki_assets::{
    AssetStore, LocalAssetStore, LocalSaveStorage, MemorySaveStorage, ProjectConfig, ProjectMeta,
    SaveStorage, resolve_asset_path_in_store, resolve_audio_path_in_store,
    resolve_video_path_in_store,
};
use saki_legacy_save::{DiscoveredSaki1SaveDir, Saki1GameIdentity, discover_saki1_save_dirs};
use saki_scene::{
    DuplicateImageAsset, SksAssetIndex, format_duplicate_image_errors, parse_hex_color,
    resolve_sks_char_target,
};
use saki_script::{
    ConvertOptions, ConvertOutput, ConvertSeverity, ConvertTarget, Expr, Node, ScriptFile,
    ScriptFormat, ScriptFormatFilter, SksCharacterDecl, Stmt, convert_project_dir,
    convert_project_dir_to_memory, convert_script_text, discover_script_files,
};
use saki_ui_compiler::{
    BakeOptions, UI_MANIFEST_COMPACT_FILE, UiDevServerHandle, bake_ui, build_ai_handoff_prompt,
    find_manifest_path_in_dir, generate_ui_authoring_spec, ui_check,
};
use saki_vm::{GameVm, Saki1MigrationReport};

fn main() {
    if let Err(e) = run() {
        eprintln!("[saki_cli] 错误: {e:#}");
        process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        return Ok(());
    };

    match cmd {
        "ui-check" => {
            let ui_src = resolve_ui_src_arg(args.get(1))?;
            let rep = ui_check(&ui_src)?;
            println!(
                "[ui-check] 目录: {} | 界面: {:?} | hash: {} | 错误: {} | 警告: {}",
                ui_src.display(),
                rep.screens,
                rep.source_hash,
                rep.error_count(),
                rep.warning_count()
            );
            for d in &rep.diagnostics {
                println!(
                    "  [{:?}] {}:{}:{} [{}] {}\n    建议: {}",
                    d.severity, d.file, d.line, d.col, d.code, d.message, d.hint
                );
            }
            if !rep.ok {
                process::exit(2);
            }
        }
        "bake-ui" => {
            let project_dir = resolve_project_arg(args.get(1))?;
            let meta = ProjectMeta::load_or_default(&project_dir);
            let ui_src = if let Some(custom_src) = find_flag(&args, "--ui-src") {
                PathBuf::from(custom_src)
            } else {
                meta.ui_src_dir.clone()
            };
            let out_baked = if let Some(custom_out) = find_flag(&args, "--out") {
                PathBuf::from(custom_out)
            } else {
                meta.ui_baked_dir.clone()
            };
            let out_rs = find_flag(&args, "--out-rs").map(PathBuf::from);
            let has_custom_src = find_flag(&args, "--ui-src").is_some();
            let mut extra_roots = Vec::new();
            if !has_custom_src || project_dir.join("project.json").is_file() {
                extra_roots.push(meta.game_dir.clone());
                extra_roots.push(project_dir.clone());
                extra_roots.extend(meta.extra_asset_roots.clone());
            }
            let use_chrome = !args.iter().any(|a| a == "--no-chrome");

            let manifest = bake_ui(&BakeOptions {
                ui_src_dir: ui_src,
                out_baked_dir: out_baked.clone(),
                out_rs_path: out_rs.clone(),
                extra_asset_roots: extra_roots,
                use_chrome,
            })?;
            let manifest_path = find_manifest_path_in_dir(&out_baked)
                .unwrap_or_else(|| out_baked.join(UI_MANIFEST_COMPACT_FILE));
            println!(
                "[bake-ui] 完成！Chrome 烘焙: {} | 界面数: {} | 字体数: {} | 清单: {}",
                manifest.baked_with_chrome,
                manifest.screens.len(),
                manifest.fonts.len(),
                manifest_path.display()
            );
            if let Some(rs) = out_rs {
                println!("[bake-ui] 已生成 Rust 绑定代码: {}", rs.display());
            }
        }
        "gen-spec" => {
            let project_dir = resolve_project_arg(args.get(1))?;
            let meta = ProjectMeta::load_or_default(&project_dir);
            let port: u16 = find_flag(&args, "--port")
                .and_then(|s| s.parse().ok())
                .unwrap_or(4318);
            let url = format!("http://127.0.0.1:{port}");
            let spec = generate_ui_authoring_spec(&meta.ui_src_dir, &meta.display_name, &url)?;
            println!("[gen-spec] 已生成 AI UI 规范文档: {}", spec.display());
            println!("\n--- 复制给 AI 的提示词 ---\n{}", build_ai_handoff_prompt(&meta.display_name, &meta.ui_src_dir, &spec, &url));
        }
        "ui-dev" => {
            let project_dir = resolve_project_arg(args.get(1))?;
            let meta = ProjectMeta::load_or_default(&project_dir);
            let port: u16 = find_flag(&args, "--port")
                .and_then(|s| s.parse().ok())
                .unwrap_or(4318);
            let has_custom_src = find_flag(&args, "--ui-src").is_some();
            let mut extra_roots = Vec::new();
            if !has_custom_src || project_dir.join("project.json").is_file() {
                extra_roots.push(meta.game_dir.clone());
                extra_roots.push(project_dir.clone());
                extra_roots.extend(meta.extra_asset_roots.clone());
            }
            let handle = UiDevServerHandle::start(
                &meta.display_name,
                meta.ui_src_dir.clone(),
                extra_roots,
                port,
            )?;
            println!("[ui-dev] 实时热更新预览服务已启动: {}", handle.preview_url);
            println!("[ui-dev] 监听目录: {}", handle.ui_src_dir.display());
            println!("[ui-dev] 已自动生成 AI 规范文档: {}", handle.spec_path.display());
            println!("\n=== 复制给 AI 的提示词 ===\n{}\n==========================", handle.ai_prompt);
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
        "lint" => {
            let project_dir = resolve_project_arg(args.get(1))?;
            let only_raw = find_flag(&args, "--only");
            let skip_image_check = only_raw
                .as_deref()
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("ui"));
            let only_fmt = parse_only_script_format(only_raw.as_deref())?;
            let meta = ProjectMeta::load_or_default(&project_dir);
            let report = run_project_lint(&project_dir, &meta, only_fmt, skip_image_check)?;
            for w in &report.warnings {
                if w.line > 0 {
                    eprintln!(
                        "[WARN] {}:{} [{}] {} ({})",
                        w.file, w.line, w.kind, w.message, w.resource
                    );
                } else {
                    eprintln!(
                        "[WARN] {} [{}] {} ({})",
                        w.file, w.kind, w.message, w.resource
                    );
                }
            }
            let label = match only_fmt {
                Some(ScriptFormat::Rpy) => ".rpy",
                Some(ScriptFormat::Sks) => ".sks",
                None => ".rpy/.sks",
            };
            if report.warnings.is_empty() {
                println!(
                    "[lint] 成功静态解析 {} 个剧本文件（{label}），images/ 图片命名与资源存在性校验通过，零错误，零警告。",
                    report.script_count
                );
            } else {
                println!(
                    "[lint] 成功静态解析 {} 个剧本文件（{label}），images/ 图片命名校验通过，零错误，发现 {} 条资源缺失警告。",
                    report.script_count,
                    report.warnings.len()
                );
            }
        }
        "convert" => {
            let Some(input_raw) = args.get(1).filter(|s| !s.starts_with("--")) else {
                return Err(anyhow!(
                    "用法: saki_cli convert <input_file_or_dir> --to sks|rpy [--out <path>] [--lang all|zhs|...] [--dry-run] [--json]"
                ));
            };
            let to_raw = find_flag(&args, "--to").ok_or_else(|| {
                anyhow!("缺少 `--to sks|rpy` 参数")
            })?;
            let target = parse_convert_target(&to_raw)?;
            let out_override = find_flag(&args, "--out").map(PathBuf::from);
            let lang = find_flag(&args, "--lang");
            let dry_run = args.iter().any(|a| a == "--dry-run");
            let json_output = args.iter().any(|a| a == "--json");

            let output = run_convert_command(
                Path::new(input_raw),
                out_override.as_deref(),
                &ConvertOptions {
                    target,
                    lang,
                    preserve_comments: true,
                },
                dry_run,
            )?;
            if json_output {
                println!("{}", serde_json::to_string_pretty(&output)?);
            } else {
                print!("{}", format_convert_report(dry_run, &output));
            }
        }
        "inspect-save" => {
            let Some(path_s) = args.get(1) else {
                return Err(anyhow!(
                    "用法: saki_cli inspect-save <file.save|.sakisav|.sakidata|.sakiread>"
                ));
            };
            let path = Path::new(path_s);
            let bytes = fs::read(path)?;
            println!("{}", inspect_save_bytes(path, &bytes)?);
        }
        "migrate-saki1" => {
            let project_dir = resolve_project_arg(args.get(1))?;
            let saves_dir_override = find_flag(&args, "--saves-dir").map(PathBuf::from);
            let from_dir_override = find_flag(&args, "--from-dir").map(PathBuf::from);
            let dry_run = args.iter().any(|a| a == "--dry-run");
            let json_output = args.iter().any(|a| a == "--json");

            let (saves_dir, report) = run_migrate_saki1(
                &project_dir,
                saves_dir_override,
                from_dir_override,
                dry_run,
            )?;
            if json_output {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_saki1_migration_report(&saves_dir, dry_run, &report));
            }
        }
        "export" => {
            let project_dir = resolve_project_arg(args.get(1))?;
            let target = match find_flag(&args, "--target") {
                Some(t) => ExportTarget::from_str_arg(&t)?,
                None => ExportTarget::host_default(),
            };
            let out_dir = match find_flag(&args, "--out") {
                Some(o) => PathBuf::from(o),
                None => project_dir.join("dist"),
            };
            let pack_sakipak = !args.iter().any(|a| a == "--loose");
            let no_bake = args.iter().any(|a| a == "--no-bake");
            let runtime_override = find_flag(&args, "--runtime").map(PathBuf::from);
            let allow_stale_template = args.iter().any(|a| a == "--allow-stale-template");
            export_project(&ExportOptions {
                project_dir,
                target,
                out_dir,
                pack_sakipak,
                no_bake,
                runtime_override,
                allow_stale_template,
            })?;
        }
        "verify-template" => {
            let Some(path_s) = args.get(1).filter(|s| !s.starts_with("--")) else {
                return Err(anyhow!(
                    "用法: saki_cli verify-template <path_or_dir>"
                ));
            };
            let report = verify_template_path(Path::new(path_s))?;
            print!("{}", format_verify_template_report(&report));
            if !report.all_matched() {
                process::exit(1);
            }
        }
        "embed-exe-icon" => {
            let (Some(exe_s), Some(icon_s)) = (args.get(1), args.get(2)) else {
                return Err(anyhow!(
                    "用法: saki_cli embed-exe-icon <exe_path> <png_or_ico_path>"
                ));
            };
            let exe_path = Path::new(exe_s);
            let icon_path = Path::new(icon_s);
            embed_exe_icon_file(exe_path, icon_path)?;
            println!(
                "[embed-exe-icon] 已将图标 {} 注入到 {}",
                icon_path.display(),
                exe_path.display()
            );
        }
        "steam-achievements" => {
            let project_dir = resolve_project_arg(args.get(1))?;
            let meta = ProjectMeta::load_or_default(&project_dir);
            let clear_ids: Vec<String> = find_flag(&args, "--clear")
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let report = match saki_steam::read_project_steam_appid(
                &project_dir,
                &meta.game_dir,
                &meta.extra_asset_roots,
            ) {
                Some(app_id) => {
                    let mut roots = vec![project_dir.clone(), meta.game_dir.clone()];
                    roots.extend(meta.extra_asset_roots.clone());
                    saki_steam::query_and_clear_steam_achievements(app_id, &clear_ids, &roots)
                }
                None => saki_steam::SteamAchievementsReport::err(
                    None,
                    "该项目未配置 steam_appid.txt，无法管理 Steam 成就。",
                ),
            };
            println!("{}", serde_json::to_string(&report)?);
        }
        _ => {
            print_usage();
        }
    }
    Ok(())
}

fn parse_only_script_format(raw: Option<&str>) -> Result<Option<ScriptFormat>> {
    let Some(s) = raw else {
        return Ok(None);
    };
    match s.trim().to_ascii_lowercase().as_str() {
        "rpy" | ".rpy" => Ok(Some(ScriptFormat::Rpy)),
        "sks" | ".sks" => Ok(Some(ScriptFormat::Sks)),
        other => Err(anyhow!("无效的 `--only` 值 `{other}`，可选值：rpy | sks")),
    }
}

fn parse_convert_target(raw: &str) -> Result<ConvertTarget> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "sks" | ".sks" => Ok(ConvertTarget::Sks),
        "rpy" | ".rpy" => Ok(ConvertTarget::Rpy),
        other => Err(anyhow!("无效的 `--to` 目标 `{other}`，可选值：sks | rpy")),
    }
}

fn run_convert_command(
    input_path: &Path,
    out_override: Option<&Path>,
    opts: &ConvertOptions,
    dry_run: bool,
) -> Result<ConvertOutput> {
    let input = input_path
        .canonicalize()
        .unwrap_or_else(|_| input_path.to_path_buf());
    if input.is_file() {
        let rel = input
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("script")
            .to_string();
        let src = fs::read_to_string(&input)?;
        let mut out = convert_script_text(&rel, &src, opts)?;
        if !dry_run {
            let target_ext = match opts.target {
                ConvertTarget::Sks => "sks",
                ConvertTarget::Rpy => "rpy",
            };
            if let Some(first) = out.files.first() {
                let dest = match out_override {
                    Some(p) if p.is_dir() => p.join(
                        Path::new(&first.0)
                            .file_name()
                            .unwrap_or_else(|| std::ffi::OsStr::new(&rel)),
                    ),
                    Some(p) => p.to_path_buf(),
                    None => input.with_extension(target_ext),
                };
                if let Some(parent) = dest.parent() {
                    if !parent.as_os_str().is_empty() {
                        fs::create_dir_all(parent)?;
                    }
                }
                fs::write(&dest, &first.1)?;
                out.files[0].0 = dest.display().to_string();
            }
        }
        return Ok(out);
    }
    if input.is_dir() {
        if dry_run {
            return Ok(convert_project_dir_to_memory(&input, opts)?);
        }
        let target_ext = match opts.target {
            ConvertTarget::Sks => "sks",
            ConvertTarget::Rpy => "rpy",
        };
        let default_out = {
            let name = input
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("project");
            input
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(format!("{name}_{target_ext}"))
        };
        let out_dir = out_override.unwrap_or(default_out.as_path());
        return Ok(convert_project_dir(&input, out_dir, opts)?);
    }
    Err(anyhow!("输入路径不存在: {}", input_path.display()))
}

fn format_convert_report(dry_run: bool, output: &ConvertOutput) -> String {
    let mut s = String::new();
    let mode = if dry_run { "预览模式 (--dry-run)" } else { "已写出" };
    let info_cnt = output
        .diagnostics
        .iter()
        .filter(|d| d.severity == ConvertSeverity::Info)
        .count();
    let warn_cnt = output
        .diagnostics
        .iter()
        .filter(|d| d.severity == ConvertSeverity::Warning)
        .count();
    s.push_str(&format!(
        "[convert] 完成（{mode}）：转换文件 {} 个 | Info {} 条 | Warning {} 条\n",
        output.converted_files, info_cnt, warn_cnt
    ));
    for (path, content) in &output.files {
        s.push_str(&format!("  -> {path} ({} bytes)\n", content.len()));
    }
    if !output.diagnostics.is_empty() {
        s.push_str("  诊断详情:\n");
        for d in &output.diagnostics {
            s.push_str(&format!(
                "    [{:?}] {}:{} {}\n",
                d.severity, d.file, d.line, d.message
            ));
        }
    }
    s
}

/// 统一发现项目剧本文件（与 `saki_vm` / `saki_launcher` 对齐）：
/// 1. 优先扫描 `meta.game_dir`；
/// 2. 若 `meta.game_dir` 下未发现剧本，依次扫描项目根 `GameScript/` 及外部 `extra_asset_roots` 子级/同级 `GameScript/`；
/// 3. 若仍为空，兜底扫描 `extra_asset_roots` 自身。
pub(crate) fn discover_project_script_files(
    meta: &ProjectMeta,
    filter: ScriptFormatFilter,
) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_canons: HashSet<PathBuf> = HashSet::new();

    fn collect_from(
        base: &Path,
        dir: &Path,
        filter: ScriptFormatFilter,
        seen_canons: &mut HashSet<PathBuf>,
        out: &mut Vec<(String, PathBuf)>,
    ) {
        if !dir.is_dir() {
            return;
        }
        for p in discover_script_files(dir, filter) {
            let canon = p.canonicalize().unwrap_or_else(|_| p.clone());
            if !seen_canons.insert(canon) {
                continue;
            }
            let rel = p
                .strip_prefix(base)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, p));
        }
    }

    collect_from(&meta.game_dir, &meta.game_dir, filter, &mut seen_canons, &mut out);

    if out.is_empty() {
        if meta.path != meta.game_dir {
            let root_gs = meta.path.join("GameScript");
            if root_gs.is_dir() {
                collect_from(&meta.path, &root_gs, filter, &mut seen_canons, &mut out);
            }
        }
        for extra in &meta.extra_asset_roots {
            if !extra.is_dir() {
                continue;
            }
            let child_gs = extra.join("GameScript");
            if child_gs.is_dir() {
                collect_from(extra, &child_gs, filter, &mut seen_canons, &mut out);
            }
            if let Some(parent) = extra.parent() {
                let sibling_gs = parent.join("GameScript");
                if sibling_gs.is_dir() {
                    collect_from(parent, &sibling_gs, filter, &mut seen_canons, &mut out);
                }
            }
        }
        if out.is_empty() {
            for extra in &meta.extra_asset_roots {
                if extra.is_dir() {
                    collect_from(extra, extra, filter, &mut seen_canons, &mut out);
                }
            }
        }
    }

    out
}

#[allow(dead_code)]
fn lint_script_dir(
    base: &Path,
    dir: &Path,
    only: Option<ScriptFormat>,
    count: &mut usize,
) -> Result<()> {
    let filter = ScriptFormatFilter::from_optional_format(only);
    for p in discover_script_files(dir, filter) {
        let rel = p
            .strip_prefix(base)
            .unwrap_or(&p)
            .to_string_lossy()
            .replace('\\', "/");
        let src = fs::read_to_string(&p)?;
        saki_script::parse_script_file(&rel, &src)?;
        *count += 1;
    }
    Ok(())
}

fn is_non_runtime_lint_dir_segment(seg: &str) -> bool {
    let lower = seg.to_ascii_lowercase();
    seg.starts_with('.')
        || export::is_non_runtime_top_dir(&lower)
        || matches!(lower.as_str(), "ui_baked" | "codes")
}

fn strip_prefix_dir_ignore_ascii_case<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    if path.len() <= prefix.len() || !path.is_char_boundary(prefix.len()) {
        return None;
    }
    if path.as_bytes()[prefix.len()] != b'/' {
        return None;
    }
    if !path[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    Some(&path[prefix.len() + 1..])
}

/// 过滤掉 `dist/`、`ui_src/`、`ui_baked/`、`saves/`、`backup/`、`target/`、`release/`、`node_modules/`
/// 等非运行资产目录，避免构建产物污染 `SksAssetIndex` 或引发重名误报。
fn should_skip_lint_asset_path(rel: &str, virtual_roots: &[String]) -> bool {
    let norm = rel.replace('\\', "/");
    let norm = norm.trim_start_matches('/');
    let Some((first_dir, _)) = norm.split_once('/') else {
        return false;
    };
    if is_non_runtime_lint_dir_segment(first_dir) {
        return true;
    }
    // 任意祖先目录为隐藏目录或 `.app` bundle 目录时也跳过
    if let Some((parent_part, _)) = norm.rsplit_once('/') {
        for seg in parent_part.split('/') {
            if seg.starts_with('.') || seg.to_ascii_lowercase().ends_with(".app") {
                return true;
            }
        }
    }
    // 若位于 `Assets/` / `assets/` 或已登记虚拟根下，继续校验剥离前缀后的顶层目录
    if first_dir.eq_ignore_ascii_case("assets") {
        if let Some(sub) = strip_prefix_dir_ignore_ascii_case(norm, "assets") {
            if let Some((sub_first, _)) = sub.split_once('/') {
                if is_non_runtime_lint_dir_segment(sub_first) {
                    return true;
                }
            }
        }
    }
    for vr in virtual_roots {
        if let Some(sub) = strip_prefix_dir_ignore_ascii_case(norm, vr) {
            if let Some((sub_first, _)) = sub.split_once('/') {
                if is_non_runtime_lint_dir_segment(sub_first) {
                    return true;
                }
            }
        }
    }
    false
}

fn build_runtime_asset_index(
    meta: &ProjectMeta,
) -> (
    LocalAssetStore,
    std::result::Result<SksAssetIndex, Vec<DuplicateImageAsset>>,
) {
    let store = meta.build_asset_store();
    let virtual_roots = store.virtual_roots().to_vec();
    let runtime_files: Vec<String> = store
        .list_files()
        .into_iter()
        .filter(|rel| !should_skip_lint_asset_path(rel, &virtual_roots))
        .collect();
    let index_res = SksAssetIndex::try_build_from_file_list(&runtime_files);
    (store, index_res)
}

/// 扫描项目运行期可见资产根（排除 `dist/`、`ui_src/`、`ui_baked/`、`saves/`、`backup/`、`target/`、`release/`、`node_modules/` 等非运行目录），
/// 校验 `images/` 目录下是否存在重名图片。
pub(crate) fn check_project_duplicate_images(
    _project_dir: &Path,
    meta: &ProjectMeta,
) -> std::result::Result<(), Vec<DuplicateImageAsset>> {
    build_runtime_asset_index(meta).1.map(|_| ())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AssetLintWarning {
    file: String,
    line: usize,
    kind: &'static str,
    resource: String,
    message: String,
}

#[derive(Debug, Clone)]
struct ProjectLintReport {
    script_count: usize,
    warnings: Vec<AssetLintWarning>,
}

fn run_project_lint(
    project_dir: &Path,
    meta: &ProjectMeta,
    only_fmt: Option<ScriptFormat>,
    skip_image_check: bool,
) -> Result<ProjectLintReport> {
    let filter = ScriptFormatFilter::from_optional_format(only_fmt);
    let script_paths = discover_project_script_files(meta, filter);
    let mut parsed_scripts = Vec::with_capacity(script_paths.len());
    for (rel, path) in script_paths {
        let src = fs::read_to_string(&path)?;
        let sf = saki_script::parse_script_file(&rel, &src)?;
        parsed_scripts.push(sf);
    }
    let script_count = parsed_scripts.len();

    let mut warnings = Vec::new();
    if !skip_image_check {
        let (store, index_res) = build_runtime_asset_index(meta);
        let mut sks_index = match index_res {
            Ok(idx) => idx,
            Err(dups) => {
                for dup in &dups {
                    eprintln!(
                        "[ERROR] images/ 重名图片「{}」: {}",
                        dup.stem,
                        dup.paths.join(", ")
                    );
                }
                return Err(anyhow!("{}", format_duplicate_image_errors(&dups)));
            }
        };
        validate_project_assets(
            project_dir,
            meta,
            &store,
            &mut sks_index,
            &parsed_scripts,
            &mut warnings,
        );
    }

    Ok(ProjectLintReport {
        script_count,
        warnings,
    })
}

fn is_dynamic_or_empty_spec(raw: &str) -> bool {
    let s = raw.trim();
    s.is_empty()
        || s.contains('{')
        || s.contains('}')
        || s.contains('[')
        || s.contains(']')
        || s.contains('$')
        || s.contains('%')
        || s.contains('<')
        || s.contains('>')
}

fn is_solid_or_control_scene_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || parse_hex_color(trimmed).is_some() {
        return true;
    }
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "black" | "white" | "none" | "clear" | "transparent" | "empty" | "solid" | "color" | "hide" | "null"
    )
}

fn strip_leading_audio_tags(raw: &str) -> &str {
    let mut cur = raw.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    while cur.starts_with('<') {
        let Some(end) = cur.find('>') else {
            break;
        };
        cur = cur[end + 1..].trim();
    }
    cur.trim_matches(|c| c == '"' || c == '\'').trim()
}

fn default_audio_channel_dirs(channel: &str) -> &'static [&'static str] {
    match channel.trim().to_ascii_lowercase().as_str() {
        "music" | "bgm" => &[
            "music",
            "bgm",
            "audio/bgm",
            "audio/music",
            "web_overlay/audio",
            "audio",
        ],
        "voice" => &["voice", "audio/voice", "audio"],
        _ => &["sound", "sfx", "audio/sound", "audio/sfx", "audio"],
    }
}

fn collect_script_symbols(
    nodes: &[Node],
    sks_characters: &mut HashMap<String, SksCharacterDecl>,
    rpy_images: &mut HashSet<String>,
) {
    for node in nodes {
        match &node.stmt {
            Stmt::SksCharacterDecl(c) => {
                sks_characters.insert(c.id.clone(), c.clone());
            }
            Stmt::ImageDef { name, .. } => {
                let full = name.join(" ").trim().to_ascii_lowercase();
                if !full.is_empty() {
                    rpy_images.insert(full);
                }
                if let Some(first) = name.first() {
                    let tag = first.trim().to_ascii_lowercase();
                    if !tag.is_empty() {
                        rpy_images.insert(tag);
                    }
                }
            }
            Stmt::LayeredImageDef(decl) => {
                let name = decl.name.trim().to_ascii_lowercase();
                if !name.is_empty() {
                    rpy_images.insert(name);
                }
            }
            Stmt::Label { body, .. } | Stmt::While { body, .. } => {
                collect_script_symbols(body, sks_characters, rpy_images);
            }
            Stmt::If { branches } => {
                for (_, body) in branches {
                    collect_script_symbols(body, sks_characters, rpy_images);
                }
            }
            Stmt::Menu { items, .. } => {
                for item in items {
                    collect_script_symbols(&item.body, sks_characters, rpy_images);
                }
            }
            _ => {}
        }
    }
}

fn sync_pose_rules_to_index(
    sks_index: &mut SksAssetIndex,
    project_config: &ProjectConfig,
    sks_characters: &HashMap<String, SksCharacterDecl>,
) {
    sks_index.pose_overlays = project_config.character_pose_overlays.clone();
    let mut expanded: BTreeMap<String, Vec<saki_assets::EditorCharacterPoseRule>> = BTreeMap::new();
    for (raw_key, rules) in &project_config.editor.character_pose_rules {
        let key_lower = raw_key.trim().to_ascii_lowercase();
        if key_lower.is_empty() || rules.is_empty() {
            continue;
        }
        expanded
            .entry(key_lower.clone())
            .or_default()
            .extend(rules.iter().cloned());
        for (char_id, decl) in sks_characters {
            if char_id.trim().eq_ignore_ascii_case(&key_lower) {
                let res_lower = decl.resource_id.trim().to_ascii_lowercase();
                if !res_lower.is_empty() && res_lower != key_lower {
                    expanded
                        .entry(res_lower)
                        .or_default()
                        .extend(rules.iter().cloned());
                }
            }
        }
    }
    sks_index.pose_rules = expanded;
}

fn load_config_text_for_lint(
    project_dir: &Path,
    meta: &ProjectMeta,
    store: &dyn AssetStore,
) -> Option<(String, String)> {
    if store.exists("saki.config.json") {
        if let Ok(text) = store.read_text("saki.config.json") {
            return Some(("saki.config.json".to_string(), text));
        }
    }
    for cand in [
        meta.game_dir.join("saki.config.json"),
        project_dir.join("saki.config.json"),
    ] {
        if cand.is_file() {
            if let Ok(text) = fs::read_to_string(&cand) {
                let label = cand
                    .strip_prefix(project_dir)
                    .unwrap_or(&cand)
                    .to_string_lossy()
                    .replace('\\', "/");
                return Some((label, text));
            }
        }
    }
    None
}

fn looks_like_font_file_path(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.contains('/')
        || lower.contains('\\')
        || lower.ends_with(".ttf")
        || lower.ends_with(".otf")
        || lower.ends_with(".ttc")
        || lower.ends_with(".woff2")
}

fn validate_project_assets(
    project_dir: &Path,
    meta: &ProjectMeta,
    store: &dyn AssetStore,
    sks_index: &mut SksAssetIndex,
    parsed_scripts: &[ScriptFile],
    warnings: &mut Vec<AssetLintWarning>,
) {
    let mut sks_characters: HashMap<String, SksCharacterDecl> = HashMap::new();
    let mut rpy_images: HashSet<String> = HashSet::new();
    for sf in parsed_scripts {
        collect_script_symbols(&sf.statements, &mut sks_characters, &mut rpy_images);
    }

    let config_raw = load_config_text_for_lint(project_dir, meta, store);
    let project_config = config_raw
        .as_ref()
        .and_then(|(_, text)| serde_json::from_str::<ProjectConfig>(text).ok())
        .or_else(|| ProjectConfig::load_from_store(store).ok())
        .unwrap_or_default();

    sync_pose_rules_to_index(sks_index, &project_config, &sks_characters);

    // 1. 校验剧本 AST 中显式引用的背景、CG、立绘、音频、视频资源
    for sf in parsed_scripts {
        validate_nodes_assets(
            &sf.path,
            &sf.statements,
            store,
            sks_index,
            &sks_characters,
            &rpy_images,
            warnings,
        );
    }

    // 2. 校验 saki.config.json 中显式配置的非空资源路径
    if let Some((cfg_label, cfg_text)) = config_raw {
        validate_saki_config_assets(
            &cfg_label,
            &cfg_text,
            &project_config,
            store,
            sks_index,
            warnings,
        );
    }
}

fn validate_nodes_assets(
    file_path: &str,
    nodes: &[Node],
    store: &dyn AssetStore,
    sks_index: &SksAssetIndex,
    sks_characters: &HashMap<String, SksCharacterDecl>,
    rpy_images: &HashSet<String>,
    warnings: &mut Vec<AssetLintWarning>,
) {
    for node in nodes {
        let line = node.span.line;
        match &node.stmt {
            Stmt::SksScene {
                background, layers, ..
            } => {
                let specs: Vec<&str> = if layers.is_empty() {
                    vec![background.as_str()]
                } else {
                    layers.iter().map(String::as_str).collect()
                };
                for raw_spec in specs {
                    let name_only = raw_spec
                        .split_once(':')
                        .map_or(raw_spec, |(n, _)| n)
                        .trim();
                    if is_dynamic_or_empty_spec(name_only)
                        || is_solid_or_control_scene_name(name_only)
                    {
                        continue;
                    }
                    let lower = name_only.to_ascii_lowercase();
                    let first_tag = lower.split_whitespace().next().unwrap_or("");
                    let exists = sks_index.find_background(name_only).is_some()
                        || resolve_asset_path_in_store(
                            store,
                            name_only,
                            &["images", "images/backgrounds", "images/bg"],
                        )
                        .is_some()
                        || !sks_index
                            .resolve_cg_spec_with_aliases(name_only, sks_characters)
                            .is_empty()
                        || rpy_images.contains(&lower)
                        || (!first_tag.is_empty() && rpy_images.contains(first_tag));
                    if !exists {
                        warnings.push(AssetLintWarning {
                            file: file_path.to_string(),
                            line,
                            kind: "scene",
                            resource: name_only.to_string(),
                            message: format!("未找到背景资源「{name_only}」"),
                        });
                    }
                }
            }
            Stmt::SksCg {
                character,
                pose,
                expression,
                ..
            } => {
                let ch = character.trim();
                if is_dynamic_or_empty_spec(ch)
                    || matches!(ch.to_ascii_lowercase().as_str(), "none" | "clear" | "hide")
                {
                    continue;
                }
                if pose.as_deref().is_some_and(is_dynamic_or_empty_spec)
                    || expression.as_deref().is_some_and(is_dynamic_or_empty_spec)
                {
                    continue;
                }
                let (_, resource_id, _, _, _) = resolve_sks_char_target(ch, sks_characters);
                let mut resolved = sks_index.resolve_cg_layers(
                    &resource_id,
                    pose.as_deref(),
                    expression.as_deref(),
                );
                if resolved.is_empty() {
                    resolved = sks_index.resolve_cg_spec_with_aliases(ch, sks_characters);
                }
                if resolved.is_empty() {
                    let mut spec_desc = ch.to_string();
                    if let Some(p) = pose.as_deref().filter(|s| !s.is_empty()) {
                        spec_desc.push(' ');
                        spec_desc.push_str(p);
                    }
                    if let Some(e) = expression.as_deref().filter(|s| !s.is_empty()) {
                        spec_desc.push(' ');
                        spec_desc.push_str(e);
                    }
                    warnings.push(AssetLintWarning {
                        file: file_path.to_string(),
                        line,
                        kind: "cg",
                        resource: spec_desc.clone(),
                        message: format!("未找到 CG 资源「{spec_desc}」"),
                    });
                }
            }
            Stmt::SksShow {
                character,
                pose,
                expression,
                ..
            } => {
                let ch = character.trim();
                if is_dynamic_or_empty_spec(ch) {
                    continue;
                }
                if pose.as_deref().is_some_and(is_dynamic_or_empty_spec)
                    || expression.as_deref().is_some_and(is_dynamic_or_empty_spec)
                {
                    continue;
                }
                let (_, resource_id, _, _, _) = resolve_sks_char_target(ch, sks_characters);
                if resource_id.is_empty()
                    || resource_id.eq_ignore_ascii_case("narrator")
                    || is_dynamic_or_empty_spec(&resource_id)
                {
                    continue;
                }
                let layers = sks_index.resolve_character_layers(
                    &resource_id,
                    pose.as_deref(),
                    expression.as_deref(),
                );
                let exists = !layers.is_empty()
                    || sks_index.find_image(&resource_id).is_some()
                    || rpy_images.contains(&resource_id.to_ascii_lowercase());
                if !exists {
                    let mut spec_desc = ch.to_string();
                    if resource_id != ch {
                        spec_desc.push_str(&format!(" -> {resource_id}"));
                    }
                    warnings.push(AssetLintWarning {
                        file: file_path.to_string(),
                        line,
                        kind: "show",
                        resource: spec_desc.clone(),
                        message: format!("未找到角色/立绘资源「{spec_desc}」"),
                    });
                }
            }
            Stmt::Play { channel, file, .. } | Stmt::Queue { channel, file, .. } => {
                if let Expr::Str(raw) = file {
                    let spec = strip_leading_audio_tags(raw);
                    if is_dynamic_or_empty_spec(spec)
                        || matches!(
                            spec.to_ascii_lowercase().as_str(),
                            "none" | "stop" | "silence" | "off"
                        )
                    {
                        continue;
                    }
                    if channel.eq_ignore_ascii_case("movie") {
                        let exists = sks_index.find_movie(spec).is_some()
                            || resolve_video_path_in_store(store, spec).is_some();
                        if !exists {
                            warnings.push(AssetLintWarning {
                                file: file_path.to_string(),
                                line,
                                kind: "movie",
                                resource: spec.to_string(),
                                message: format!("未找到视频资源「{spec}」"),
                            });
                        }
                    } else {
                        let dirs = default_audio_channel_dirs(channel);
                        let exists = sks_index.find_audio(channel, spec).is_some()
                            || resolve_audio_path_in_store(store, spec, dirs).is_some();
                        if !exists {
                            warnings.push(AssetLintWarning {
                                file: file_path.to_string(),
                                line,
                                kind: "audio",
                                resource: spec.to_string(),
                                message: format!("未找到 {channel} 音频资源「{spec}」"),
                            });
                        }
                    }
                }
            }
            Stmt::Voice { file } => {
                if let Expr::Str(raw) = file {
                    let spec = strip_leading_audio_tags(raw);
                    if is_dynamic_or_empty_spec(spec)
                        || matches!(
                            spec.to_ascii_lowercase().as_str(),
                            "none" | "stop" | "silence" | "off"
                        )
                    {
                        continue;
                    }
                    let dirs = default_audio_channel_dirs("voice");
                    let exists = sks_index.find_audio("voice", spec).is_some()
                        || resolve_audio_path_in_store(store, spec, dirs).is_some();
                    if !exists {
                        warnings.push(AssetLintWarning {
                            file: file_path.to_string(),
                            line,
                            kind: "voice",
                            resource: spec.to_string(),
                            message: format!("未找到语音资源「{spec}」"),
                        });
                    }
                }
            }
            Stmt::SksMovie { file, .. } => {
                let spec = file.trim();
                if is_dynamic_or_empty_spec(spec) {
                    continue;
                }
                let exists = sks_index.find_movie(spec).is_some()
                    || resolve_video_path_in_store(store, spec).is_some();
                if !exists {
                    warnings.push(AssetLintWarning {
                        file: file_path.to_string(),
                        line,
                        kind: "movie",
                        resource: spec.to_string(),
                        message: format!("未找到视频资源「{spec}」"),
                    });
                }
            }
            Stmt::Label { body, .. } | Stmt::While { body, .. } => {
                validate_nodes_assets(
                    file_path,
                    body,
                    store,
                    sks_index,
                    sks_characters,
                    rpy_images,
                    warnings,
                );
            }
            Stmt::If { branches } => {
                for (_, body) in branches {
                    validate_nodes_assets(
                        file_path,
                        body,
                        store,
                        sks_index,
                        sks_characters,
                        rpy_images,
                        warnings,
                    );
                }
            }
            Stmt::Menu { items, .. } => {
                for item in items {
                    validate_nodes_assets(
                        file_path,
                        &item.body,
                        store,
                        sks_index,
                        sks_characters,
                        rpy_images,
                        warnings,
                    );
                }
            }
            _ => {}
        }
    }
}

fn validate_saki_config_assets(
    cfg_file: &str,
    cfg_text: &str,
    cfg: &ProjectConfig,
    store: &dyn AssetStore,
    sks_index: &SksAssetIndex,
    warnings: &mut Vec<AssetLintWarning>,
) {
    fn check_generic(
        cfg_file: &str,
        store: &dyn AssetStore,
        warnings: &mut Vec<AssetLintWarning>,
        field: &str,
        raw: &str,
        sub_prefixes: &[&str],
    ) {
        let p = raw.trim();
        if is_dynamic_or_empty_spec(p) {
            return;
        }
        if resolve_asset_path_in_store(store, p, sub_prefixes).is_none() {
            warnings.push(AssetLintWarning {
                file: cfg_file.to_string(),
                line: 0,
                kind: "config",
                resource: p.to_string(),
                message: format!("saki.config.json 字段 `{field}` 引用的资源不存在"),
            });
        }
    }

    fn check_video(
        cfg_file: &str,
        store: &dyn AssetStore,
        sks_index: &SksAssetIndex,
        warnings: &mut Vec<AssetLintWarning>,
        field: &str,
        raw: &str,
    ) {
        let p = raw.trim();
        if is_dynamic_or_empty_spec(p) {
            return;
        }
        if sks_index.find_movie(p).is_none() && resolve_video_path_in_store(store, p).is_none() {
            warnings.push(AssetLintWarning {
                file: cfg_file.to_string(),
                line: 0,
                kind: "config",
                resource: p.to_string(),
                message: format!("saki.config.json 字段 `{field}` 引用的视频不存在"),
            });
        }
    }

    fn check_audio(
        cfg_file: &str,
        store: &dyn AssetStore,
        sks_index: &SksAssetIndex,
        warnings: &mut Vec<AssetLintWarning>,
        field: &str,
        channel: &str,
        raw: &str,
    ) {
        let p = raw.trim();
        if is_dynamic_or_empty_spec(p) {
            return;
        }
        let dirs = default_audio_channel_dirs(channel);
        if sks_index.find_audio(channel, p).is_none()
            && resolve_audio_path_in_store(store, p, dirs).is_none()
        {
            warnings.push(AssetLintWarning {
                file: cfg_file.to_string(),
                line: 0,
                kind: "config",
                resource: p.to_string(),
                message: format!("saki.config.json 字段 `{field}` 引用的音频不存在"),
            });
        }
    }

    // splash.logo / splash.logo_path（兼容两种键名）
    if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(cfg_text) {
        if let Some(splash_obj) = json_val.get("splash").and_then(|v| v.as_object()) {
            let enabled = splash_obj
                .get("enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if enabled {
                for key in ["logo_path", "logo"] {
                    if let Some(raw_logo) = splash_obj.get(key).and_then(|v| v.as_str()) {
                        check_generic(
                            cfg_file,
                            store,
                            warnings,
                            &format!("splash.{key}"),
                            raw_logo,
                            &["images", "web_overlay/images"],
                        );
                    }
                }
            }
        }
    } else if let Some(splash) = &cfg.splash {
        if splash.enabled {
            if let Some(logo) = splash.logo.as_deref() {
                check_generic(
                    cfg_file,
                    store,
                    warnings,
                    "splash.logo",
                    logo,
                    &["images", "web_overlay/images"],
                );
            }
        }
    }

    // 字体路径（pixel_ui.fonts 与文件路径形式的 font_fallbacks）
    for (idx, font) in cfg.pixel_ui.fonts.iter().enumerate() {
        if !font.path.trim().is_empty() {
            check_generic(
                cfg_file,
                store,
                warnings,
                &format!("pixel_ui.fonts[{idx}].path"),
                &font.path,
                &["fonts", "web_overlay/fonts"],
            );
        }
    }
    for (idx, fb) in cfg.font_fallbacks.iter().enumerate() {
        if looks_like_font_file_path(fb) {
            check_generic(
                cfg_file,
                store,
                warnings,
                &format!("font_fallbacks[{idx}]"),
                fb,
                &["fonts", "web_overlay/fonts"],
            );
        }
    }

    // pixel_ui 图片与视频路径
    if let Some(p) = cfg.pixel_ui.stage_backdrop.as_deref() {
        check_generic(
            cfg_file,
            store,
            warnings,
            "pixel_ui.stage_backdrop",
            p,
            &["images", "gui"],
        );
    }
    if let Some(p) = cfg.pixel_ui.main_menu.first_frame_image.as_deref() {
        check_generic(
            cfg_file,
            store,
            warnings,
            "pixel_ui.main_menu.first_frame_image",
            p,
            &["images", "gui"],
        );
    }
    if let Some(p) = cfg.pixel_ui.main_menu.copyright_image.as_deref() {
        check_generic(
            cfg_file,
            store,
            warnings,
            "pixel_ui.main_menu.copyright_image",
            p,
            &["images", "gui"],
        );
    }
    if let Some(p) = cfg.pixel_ui.loading.logo_image.as_deref() {
        check_generic(
            cfg_file,
            store,
            warnings,
            "pixel_ui.loading.logo_image",
            p,
            &["images", "gui"],
        );
    }
    if let Some(p) = cfg.pixel_ui.crt.static_texture.as_deref() {
        check_generic(
            cfg_file,
            store,
            warnings,
            "pixel_ui.crt.static_texture",
            p,
            &["images", "gui"],
        );
    }
    if let Some(p) = cfg.pixel_ui.main_menu.bg_video.as_deref() {
        check_video(
            cfg_file,
            store,
            sks_index,
            warnings,
            "pixel_ui.main_menu.bg_video",
            p,
        );
    }
    if let Some(p) = cfg.pixel_ui.crt.dynamic_video.as_deref() {
        check_video(
            cfg_file,
            store,
            sks_index,
            warnings,
            "pixel_ui.crt.dynamic_video",
            p,
        );
    }
    for (idx, p) in cfg.pixel_ui.glitch_videos.iter().enumerate() {
        check_video(
            cfg_file,
            store,
            sks_index,
            warnings,
            &format!("pixel_ui.glitch_videos[{idx}]"),
            p,
        );
    }

    // videos 配置
    if let Some(p) = cfg.videos.opening.as_deref() {
        check_video(cfg_file, store, sks_index, warnings, "videos.opening", p);
    }
    if let Some(p) = cfg.videos.ending.as_deref() {
        check_video(cfg_file, store, sks_index, warnings, "videos.ending", p);
    }
    for (name, clip) in &cfg.videos.cinematic_clips {
        check_video(
            cfg_file,
            store,
            sks_index,
            warnings,
            &format!("videos.cinematic_clips.{name}.path"),
            &clip.path,
        );
    }

    // audio 配置
    if let Some(p) = cfg.audio.main_menu_bgm.as_deref() {
        check_audio(
            cfg_file,
            store,
            sks_index,
            warnings,
            "audio.main_menu_bgm",
            "music",
            p,
        );
    }
    for (name, p) in &cfg.audio.ui_sounds {
        check_audio(
            cfg_file,
            store,
            sks_index,
            warnings,
            &format!("audio.ui_sounds.{name}"),
            "sound",
            p,
        );
    }
}

fn resolve_project_arg(arg: Option<&String>) -> Result<PathBuf> {
    let p = match arg {
        Some(s) if !s.starts_with("--") => PathBuf::from(s),
        _ => env::current_dir()?,
    };
    Ok(p.canonicalize().unwrap_or(p))
}

fn resolve_ui_src_arg(arg: Option<&String>) -> Result<PathBuf> {
    let p = resolve_project_arg(arg)?;
    if p.join("ui_src").is_dir() {
        Ok(p.join("ui_src"))
    } else {
        Ok(p)
    }
}

fn find_flag(args: &[String], flag: &str) -> Option<String> {
    for (i, a) in args.iter().enumerate() {
        if a == flag {
            return args.get(i + 1).cloned();
        }
        if let Some(rest) = a.strip_prefix(&format!("{flag}=")) {
            return Some(rest.to_string());
        }
    }
    None
}

fn inspect_save_bytes(path: &Path, bytes: &[u8]) -> Result<String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    if ext.as_deref() == Some("sakidata") {
        let game_data = saki_legacy_save::parse_saki1_game_data(bytes)?;
        let flowchart_nodes = game_data
            .string_vars
            .get("story_flowchart")
            .map(|raw| saki_legacy_save::parse_saki1_flowchart_json(raw))
            .unwrap_or_default();
        let unlocked_flowchart_nodes = flowchart_nodes.iter().filter(|n| n.is_unlocked).count();
        let mut val = serde_json::to_value(&game_data)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "flowchart_node_count".into(),
                serde_json::json!(flowchart_nodes.len()),
            );
            obj.insert(
                "flowchart_unlocked_count".into(),
                serde_json::json!(unlocked_flowchart_nodes),
            );
        }
        return Ok(serde_json::to_string_pretty(&val)?);
    }

    if ext.as_deref() == Some("sakiread") {
        let state = saki_legacy_save::parse_saki1_read_state(bytes)?;
        let summary = serde_json::json!({
            "version": state.version,
            "stable_hash_count": state.stable_hashes.len(),
            "legacy_dart_hash_count": state.legacy_dart_hashes.len(),
        });
        return Ok(serde_json::to_string_pretty(&summary)?);
    }

    if saki_legacy_save::is_saki1_save(bytes) {
        let slot = saki_legacy_save::parse_saki1_save(bytes)?;
        let screenshot_png_bytes = slot.screenshot_png.as_ref().map_or(0, Vec::len);
        let mut val = serde_json::to_value(&slot)?;
        if let Some(obj) = val.as_object_mut() {
            obj.remove("screenshot_png");
            obj.insert(
                "screenshot_png_bytes".into(),
                serde_json::json!(screenshot_png_bytes),
            );
        }
        return Ok(serde_json::to_string_pretty(&val)?);
    }

    if saki_legacy_save::is_legacy_renpy_save(bytes) {
        let imported = saki_legacy_save::import_legacy_save(bytes)?;
        return Ok(serde_json::to_string_pretty(&imported)?);
    }

    Ok(format!("新引擎原生 .save 存档 ({} bytes)", bytes.len()))
}

fn run_migrate_saki1(
    project_dir: &Path,
    saves_dir_override: Option<PathBuf>,
    from_dir_override: Option<PathBuf>,
    dry_run: bool,
) -> Result<(PathBuf, Saki1MigrationReport)> {
    let meta = ProjectMeta::load_or_default(project_dir);
    let saves_dir = saves_dir_override.unwrap_or_else(|| meta.game_dir.join("saves"));
    let save_storage: Box<dyn SaveStorage> = if dry_run && !saves_dir.exists() {
        Box::new(MemorySaveStorage::default())
    } else {
        Box::new(LocalSaveStorage::new(saves_dir.clone())?)
    };
    let mut vm = GameVm::load_project(project_dir.to_path_buf(), save_storage)?;

    let dirs = if let Some(from_dir) = from_dir_override {
        if !from_dir.is_dir() {
            return Err(anyhow!(
                "指定的一代存档目录不存在或不是目录: {}",
                from_dir.display()
            ));
        }
        let matched_name = from_dir
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&vm.project_meta.name)
            .to_string();
        vec![DiscoveredSaki1SaveDir {
            path: from_dir,
            priority: 0,
            matched_name,
        }]
    } else {
        let identity = Saki1GameIdentity {
            project_names: vm.project_meta.saki1_candidate_names(),
            app_ids: vm.project_meta.legacy_app_ids.clone(),
        };
        discover_saki1_save_dirs(&identity)
    };

    let report = vm.migrate_saki1_saves_from_dirs_with_options(&dirs, dry_run);
    Ok((saves_dir, report))
}

fn format_saki1_migration_report(
    saves_dir: &Path,
    dry_run: bool,
    report: &Saki1MigrationReport,
) -> String {
    let mut out = String::new();
    let mode_tag = if dry_run { "预览模式 (--dry-run)" } else { "实际执行" };
    out.push_str(&format!(
        "[migrate-saki1] SakiEngine 一代存档迁移报告（{mode_tag}）\n"
    ));
    out.push_str(&format!("  目标二代存档目录: {}\n", saves_dir.display()));
    if report.discovered_dirs.is_empty() {
        out.push_str("  发现的一代存档目录: 无\n");
    } else {
        out.push_str(&format!(
            "  发现的一代存档目录 ({} 个):\n",
            report.discovered_dirs.len()
        ));
        for dir in &report.discovered_dirs {
            out.push_str(&format!("    - {}\n", dir.display()));
        }
    }
    out.push_str(&format!(
        "  手动存档槽位: {} | 快速存档: {} | 流程图自动存档: {}\n",
        report.migrated_manual_slots,
        if report.migrated_quicksave { "是" } else { "否" },
        report.migrated_story_autosaves
    ));
    out.push_str(&format!(
        "  已读节点: {} | 流程图解锁节点: {} | 全局变量: {} | 用户设置: {}\n",
        report.migrated_read_nodes,
        report.migrated_flowchart_nodes,
        report.migrated_vars,
        if report.migrated_settings { "是" } else { "否" }
    ));
    out.push_str(&format!(
        "  跳过已有二代槽位: {}\n",
        report.skipped_existing_slots
    ));
    if !report.warnings.is_empty() {
        out.push_str(&format!("  警告 ({} 条):\n", report.warnings.len()));
        for w in &report.warnings {
            out.push_str(&format!("    ! {w}\n"));
        }
    }
    out
}

fn default_brand_name() -> &'static str {
    option_env!("SAKI_BRAND_NAME")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("SakiEngine2")
}

fn embed_exe_icon_file(exe_path: &Path, icon_path: &Path) -> Result<()> {
    if !exe_path.is_file() {
        return Err(anyhow!("目标可执行文件不存在: {}", exe_path.display()));
    }
    if !icon_path.is_file() {
        return Err(anyhow!("图标文件不存在: {}", icon_path.display()));
    }
    let is_ico = icon_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ico"));
    let ico_bytes = if is_ico {
        fs::read(icon_path)?
    } else {
        icon_embed::encode_image_to_ico(icon_path)?
    };
    let pe_bytes = fs::read(exe_path)?;
    let patched = icon_embed::embed_ico_into_pe(&pe_bytes, &ico_bytes)?;
    fs::write(exe_path, patched)?;
    Ok(())
}

fn print_usage() {
    println!(
        "{brand} CLI (Pure Rust)\n\
         用法:\n\
         \tsaki_cli ui-check <project_or_ui_src>\n\
         \tsaki_cli bake-ui <project_dir> [--ui-src DIR] [--out DIR] [--out-rs FILE] [--no-chrome]\n\
         \tsaki_cli ui-dev <project_dir> [--port 4318]\n\
         \tsaki_cli gen-spec <project_dir> [--port 4318]\n\
         \tsaki_cli lint <project_dir> [--only rpy|sks]\n\
         \tsaki_cli convert <input_file_or_dir> --to sks|rpy [--out <path>] [--lang all|zhs|...] [--dry-run] [--json]\n\
         \tsaki_cli inspect-save <file.save|.sakisav|.sakidata|.sakiread>\n\
         \tsaki_cli migrate-saki1 <project_dir> [--saves-dir DIR] [--from-dir DIR] [--dry-run] [--json]\n\
         \tsaki_cli export <project_dir> [--target macos-arm64|windows-x64|linux-x64|web] [--out DIR] [--pack|--loose] [--no-bake] [--runtime PATH] [--allow-stale-template]\n\
         \tsaki_cli verify-template <path_or_dir>\n\
         \tsaki_cli embed-exe-icon <exe_path> <png_or_ico_path>",
        brand = default_brand_name(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use saki_legacy_save::saki1_content_read_hash;

    struct BinWriter(Vec<u8>);

    impl BinWriter {
        fn new() -> Self {
            Self(Vec::new())
        }
        fn raw(&mut self, b: &[u8]) {
            self.0.extend_from_slice(b);
        }
        fn bool(&mut self, v: bool) {
            self.0.push(u8::from(v));
        }
        fn i32(&mut self, v: i32) {
            self.0.extend_from_slice(&v.to_le_bytes());
        }
        fn i64(&mut self, v: i64) {
            self.0.extend_from_slice(&v.to_le_bytes());
        }
        fn f64(&mut self, v: f64) {
            self.0.extend_from_slice(&v.to_le_bytes());
        }
        fn utf8(&mut self, s: &str) {
            self.i32(s.len() as i32);
            self.0.extend_from_slice(s.as_bytes());
        }
        fn opt_utf8(&mut self, s: Option<&str>) {
            match s {
                Some(v) => self.utf8(v),
                None => self.i32(-1),
            }
        }
        fn opt_bytes(&mut self, b: Option<&[u8]>) {
            match b {
                Some(v) => {
                    self.i32(v.len() as i32);
                    self.0.extend_from_slice(v);
                }
                None => self.i32(-1),
            }
        }
        fn latin1(&mut self, s: &str) {
            let raw: Vec<u8> = s.encode_utf16().map(|cu| (cu & 0xff) as u8).collect();
            self.i32(raw.len() as i32);
            self.0.extend_from_slice(&raw);
        }
    }

    fn build_minimal_sakisav_v1(
        id: i32,
        script: &str,
        speaker: Option<&str>,
        dialogue: &str,
        screenshot: Option<&[u8]>,
    ) -> Vec<u8> {
        let mut w = BinWriter::new();
        w.raw(b"SAKI");
        w.i32(1); // version = 1
        w.i32(id);
        w.i64(1_730_000_000_000);
        w.utf8(script);
        w.opt_utf8(Some(dialogue));
        w.opt_bytes(screenshot);
        w.bool(false); // is_locked
        // snapshot (v1)
        w.i32(1); // script_index
        // current_state (v1)
        w.opt_utf8(Some("sky")); // background
        w.opt_utf8(Some(dialogue)); // dialogue
        w.opt_utf8(speaker); // speaker
        w.i32(0); // characters
        w.bool(false); // is_nvl_mode
        w.bool(false); // is_nvl_movie_mode
        w.i32(0); // nvl_dialogues
        // snapshot tail (v1)
        w.i32(0); // dialogue_history
        w.bool(false); // is_nvl_mode
        w.bool(false); // is_nvl_movie_mode
        w.i32(0); // nvl_dialogues
        w.0
    }

    fn build_minimal_sakidata_v4(flowchart_json: &str) -> Vec<u8> {
        let mut w = BinWriter::new();
        w.i32(4); // version = 4
        w.f64(0.85); // dialog_opacity
        w.bool(false); // is_fullscreen
        w.bool(true); // dark_mode
        w.f64(40.0); // typewriter_chars_per_second
        w.bool(false); // skip_punctuation_delay
        w.bool(true); // speaker_animation
        w.bool(false); // auto_hide_quick_menu
        w.bool(true); // mouse_parallax_enabled (v3+)
        w.latin1("fullscreen"); // menu_display_mode
        w.latin1("read"); // fast_forward_mode
        w.latin1("SourceHanSans"); // dialogue_font_family
        w.latin1("rewind"); // mouse_rollback_behavior (v2+)
        w.bool(true); // is_music_enabled
        w.bool(true); // is_sound_enabled
        w.f64(0.7); // music_volume
        w.f64(0.8); // sound_volume
        w.f64(0.9); // voice_volume (v4+)
        w.i32(1); // bool_vars
        w.latin1("flag_cleared");
        w.bool(true);
        w.i32(0); // int_vars
        w.i32(0); // double_vars
        w.i32(1); // string_vars
        w.latin1("story_flowchart");
        w.latin1(flowchart_json);
        w.0
    }

    fn build_sakiread_v2(stable_hashes: &[i64], legacy_hashes: &[i32]) -> Vec<u8> {
        let mut w = BinWriter::new();
        w.raw(b"SAKR");
        w.i32(2);
        for &h in stable_hashes {
            w.0.push(1);
            w.i64(h);
        }
        for &h in legacy_hashes {
            w.0.push(0);
            w.i64(h as i64);
        }
        w.0
    }

    #[test]
    fn inspect_save_handles_saki1_formats_and_native_fallback() {
        // 1. .sakidata（含流程图节点统计）
        let fc_json = r#"{"nodes":{"n1":{"id":"n1","label":"start","type":"chapter","scriptIndex":0,"isUnlocked":true},"n2":{"id":"n2","label":"ch2","type":"chapter","scriptIndex":1,"isUnlocked":false}}}"#;
        let gd_bytes = build_minimal_sakidata_v4(fc_json);
        let gd_out = inspect_save_bytes(Path::new("game_data.sakidata"), &gd_bytes)
            .expect("inspect .sakidata");
        let gd_val: serde_json::Value = serde_json::from_str(&gd_out).unwrap();
        assert_eq!(gd_val["version"], 4);
        assert_eq!(gd_val["flowchart_node_count"], 2);
        assert_eq!(gd_val["flowchart_unlocked_count"], 1);
        assert_eq!(gd_val["bool_vars"]["flag_cleared"], true);

        // 2. .sakiread
        let read_bytes = build_sakiread_v2(&[111, 222], &[333]);
        let read_out = inspect_save_bytes(Path::new("saki.sakiread"), &read_bytes)
            .expect("inspect .sakiread");
        let read_val: serde_json::Value = serde_json::from_str(&read_out).unwrap();
        assert_eq!(read_val["version"], 2);
        assert_eq!(read_val["stable_hash_count"], 2);
        assert_eq!(read_val["legacy_dart_hash_count"], 1);

        // 3. .sakisav（把 screenshot_png 替换为 screenshot_png_bytes）
        let fake_png = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4, 5, 6];
        let sav_bytes = build_minimal_sakisav_v1(
            1,
            "start",
            Some("主角"),
            "你好，世界。",
            Some(&fake_png),
        );
        let sav_out = inspect_save_bytes(Path::new("save_1.sakisav"), &sav_bytes)
            .expect("inspect .sakisav");
        let sav_val: serde_json::Value = serde_json::from_str(&sav_out).unwrap();
        assert!(sav_val.get("screenshot_png").is_none());
        assert_eq!(sav_val["screenshot_png_bytes"], fake_png.len());
        assert_eq!(sav_val["current_script"], "start");

        // 4. 原生 .save 兜底
        let native_out = inspect_save_bytes(Path::new("1-1.save"), b"native-zip-placeholder")
            .expect("inspect native .save");
        assert!(native_out.contains("新引擎原生 .save 存档"));
    }

    #[test]
    fn migrate_saki1_cli_dry_run_and_apply_from_dir() {
        let tmp_root = env::temp_dir().join(format!(
            "saki_cli_migrate_saki1_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_root);
        let project_dir = tmp_root.join("proj");
        let game_dir = project_dir.join("game");
        let legacy_dir = tmp_root.join("legacy_saves");
        let target_saves = tmp_root.join("target_saves");

        fs::create_dir_all(game_dir.join("GameScript/configs")).unwrap();
        fs::create_dir_all(game_dir.join("GameScript/labels")).unwrap();
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(
            project_dir.join("project.json"),
            r#"{"name":"TestSaki1Game","display_name":"测试一代游戏"}"#,
        )
        .unwrap();
        fs::write(
            game_dir.join("GameScript/configs/characters.sks"),
            "//chara//\nx : \"主角\" : hero1 at auto_pose\n",
        )
        .unwrap();
        fs::write(
            game_dir.join("GameScript/labels/start.sks"),
            "label start\nx \"你好，世界。\"\n\"第二句台词。\"\n",
        )
        .unwrap();

        let sav_bytes = build_minimal_sakisav_v1(1, "start", Some("主角"), "你好，世界。", None);
        fs::write(legacy_dir.join("save_1.sakisav"), &sav_bytes).unwrap();
        let gd_bytes = build_minimal_sakidata_v4("");
        fs::write(legacy_dir.join("game_data.sakidata"), &gd_bytes).unwrap();
        let read_hash = saki1_content_read_hash(Some("主角"), "你好，世界。");
        let read_bytes = build_sakiread_v2(&[read_hash], &[]);
        fs::write(legacy_dir.join("saki.sakiread"), &read_bytes).unwrap();

        // dry-run 不写入 1-1.save
        let (_, dry_report) = run_migrate_saki1(
            &project_dir,
            Some(target_saves.clone()),
            Some(legacy_dir.clone()),
            true,
        )
        .expect("dry run migrate-saki1");
        assert_eq!(dry_report.discovered_dirs, vec![legacy_dir.clone()]);
        assert_eq!(dry_report.migrated_manual_slots, 1);
        assert_eq!(dry_report.migrated_vars, 1);
        assert_eq!(dry_report.migrated_read_nodes, 1);
        assert!(dry_report.migrated_settings);
        assert!(!target_saves.join("1-1.save").exists());
        assert!(
            !target_saves.exists(),
            "dry-run 不应创建不存在的空目标存档目录"
        );

        // 实际执行写入 1-1.save 与 persistent.json
        let (_, apply_report) = run_migrate_saki1(
            &project_dir,
            Some(target_saves.clone()),
            Some(legacy_dir.clone()),
            false,
        )
        .expect("apply migrate-saki1");
        assert_eq!(apply_report.migrated_manual_slots, 1);
        assert!(target_saves.join("1-1.save").is_file());
        assert!(target_saves.join("persistent.json").is_file());

        // 二次执行幂等，无新增迁移项
        let (_, second_report) = run_migrate_saki1(
            &project_dir,
            Some(target_saves.clone()),
            Some(legacy_dir.clone()),
            false,
        )
        .expect("second migrate-saki1");
        assert!(!second_report.has_any_changes());

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn cli_convert_and_lint_script_dir_work_for_both_formats() {
        let tmp_root = env::temp_dir().join(format!(
            "saki_cli_convert_lint_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_root);
        let sks_proj = tmp_root.join("sks_proj");
        let rpy_out = tmp_root.join("rpy_out");
        fs::create_dir_all(sks_proj.join("GameScript/configs")).unwrap();
        fs::create_dir_all(sks_proj.join("GameScript/labels")).unwrap();
        fs::write(
            sks_proj.join("GameScript/configs/characters.sks"),
            "//chara//\nx : \"/zhs 主角/ /en Hero/\" : hero1 at pose1\n",
        )
        .unwrap();
        fs::write(
            sks_proj.join("GameScript/labels/start.sks"),
            "label start\nscene sky with diss\nx \"你好\"\nreturn\n",
        )
        .unwrap();

        let mut sks_cnt = 0usize;
        lint_script_dir(&sks_proj, &sks_proj, Some(ScriptFormat::Sks), &mut sks_cnt).unwrap();
        assert_eq!(sks_cnt, 2);
        let mut rpy_cnt = 0usize;
        lint_script_dir(&sks_proj, &sks_proj, Some(ScriptFormat::Rpy), &mut rpy_cnt).unwrap();
        assert_eq!(rpy_cnt, 0);

        // dry-run 不创建输出目录
        let dry = run_convert_command(
            &sks_proj,
            Some(&rpy_out),
            &ConvertOptions {
                target: ConvertTarget::Rpy,
                lang: Some("zhs".into()),
                preserve_comments: true,
            },
            true,
        )
        .unwrap();
        assert_eq!(dry.converted_files, 2);
        assert!(!rpy_out.exists());

        // 实际写出并再用 lint_script_dir 校验生成的 .rpy
        let applied = run_convert_command(
            &sks_proj,
            Some(&rpy_out),
            &ConvertOptions {
                target: ConvertTarget::Rpy,
                lang: Some("zhs".into()),
                preserve_comments: true,
            },
            false,
        )
        .unwrap();
        assert_eq!(applied.converted_files, 2);
        let mut converted_rpy_cnt = 0usize;
        lint_script_dir(
            &rpy_out,
            &rpy_out,
            Some(ScriptFormat::Rpy),
            &mut converted_rpy_cnt,
        )
        .unwrap();
        assert_eq!(converted_rpy_cnt, 2);

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn embed_exe_icon_file_supports_png_and_ico() {
        let tmp_dir = std::env::temp_dir().join(format!("saki_cli_embed_icon_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let png_path = tmp_dir.join("brand.png");
        let mut img = image::RgbaImage::new(64, 64);
        for px in img.pixels_mut() {
            *px = image::Rgba([40, 120, 200, 255]);
        }
        img.save(&png_path).unwrap();

        let ico_path = tmp_dir.join("brand.ico");
        let ico_bytes = icon_embed::encode_image_to_ico(&png_path).unwrap();
        fs::write(&ico_path, &ico_bytes).unwrap();

        // 构造最小 PE32+ 头
        let mut pe = vec![0u8; 0x600];
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        pe[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        pe[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
        pe[0x94..0x96].copy_from_slice(&240u16.to_le_bytes());
        let opt = 0x98;
        pe[opt..opt + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
        pe[opt + 32..opt + 36].copy_from_slice(&0x1000u32.to_le_bytes());
        pe[opt + 36..opt + 40].copy_from_slice(&0x200u32.to_le_bytes());
        pe[opt + 56..opt + 60].copy_from_slice(&0x2000u32.to_le_bytes());
        pe[opt + 60..opt + 64].copy_from_slice(&0x400u32.to_le_bytes());
        pe[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        let sec0 = opt + 240;
        pe[sec0..sec0 + 8].copy_from_slice(b".text\0\0\0");
        pe[sec0 + 8..sec0 + 12].copy_from_slice(&0x100u32.to_le_bytes());
        pe[sec0 + 12..sec0 + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        pe[sec0 + 16..sec0 + 20].copy_from_slice(&0x200u32.to_le_bytes());
        pe[sec0 + 20..sec0 + 24].copy_from_slice(&0x400u32.to_le_bytes());
        pe[sec0 + 36..sec0 + 40].copy_from_slice(&0x6000_0020u32.to_le_bytes());

        let exe_path = tmp_dir.join("app.exe");
        fs::write(&exe_path, &pe).unwrap();

        embed_exe_icon_file(&exe_path, &png_path).unwrap();
        let after_png = fs::read(&exe_path).unwrap();
        assert!(after_png.len() > pe.len());

        embed_exe_icon_file(&exe_path, &ico_path).unwrap();
        let after_ico = fs::read(&exe_path).unwrap();
        assert_eq!(after_ico.len(), after_png.len());

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn lint_excludes_dist_and_non_runtime_dirs_from_duplicate_image_check() {
        let tmp_root = env::temp_dir().join(format!(
            "saki_cli_lint_exclude_dist_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_root);
        let proj = tmp_root.join("LintProj");
        fs::create_dir_all(proj.join("GameScript/labels")).unwrap();
        fs::create_dir_all(proj.join("Assets/images/backgrounds")).unwrap();
        // 在各类非运行产物目录放同名图片，绝不应触发重名误报
        for junk_dir in [
            "dist/LintProj/Assets/images/backgrounds",
            "ui_src/images/backgrounds",
            "ui_baked/images/backgrounds",
            "saves/images/backgrounds",
            "backup/images/backgrounds",
            "target/release/images/backgrounds",
            "release/images/backgrounds",
            "node_modules/pkg/images/backgrounds",
        ] {
            fs::create_dir_all(proj.join(junk_dir)).unwrap();
            fs::write(proj.join(junk_dir).join("sky.png"), b"PNG").unwrap();
        }
        fs::write(
            proj.join("project.json"),
            r#"{"name":"LintProj","display_name":"Lint测试","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/labels/start.sks"),
            "label start\nscene sky\n\"ok\"\nreturn\n",
        )
        .unwrap();
        fs::write(proj.join("Assets/images/backgrounds/sky.png"), b"PNG").unwrap();

        let meta = ProjectMeta::load_or_default(&proj);
        assert!(
            check_project_duplicate_images(&proj, &meta).is_ok(),
            "dist/ui_src/ui_baked/saves/backup/target/release/node_modules 下的同名图片不应触发重名误报"
        );

        let rep = run_project_lint(&proj, &meta, None, false).expect("lint should succeed");
        assert_eq!(rep.script_count, 1);
        assert!(rep.warnings.is_empty(), "合法背景不应产出误报: {:?}", rep.warnings);

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn lint_detects_missing_assets_and_reports_zero_false_positives_for_valid_assets() {
        let tmp_root = env::temp_dir().join(format!(
            "saki_cli_lint_asset_check_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_root);
        let proj = tmp_root.join("AssetLintProj");
        fs::create_dir_all(proj.join("GameScript/configs")).unwrap();
        fs::create_dir_all(proj.join("GameScript/labels")).unwrap();
        fs::create_dir_all(proj.join("Assets/images/backgrounds")).unwrap();
        fs::create_dir_all(proj.join("Assets/images/cg")).unwrap();
        fs::create_dir_all(proj.join("Assets/images/characters")).unwrap();
        fs::create_dir_all(proj.join("Assets/music")).unwrap();
        fs::create_dir_all(proj.join("Assets/sound")).unwrap();
        fs::create_dir_all(proj.join("Assets/voice")).unwrap();
        fs::create_dir_all(proj.join("Assets/movies")).unwrap();
        fs::create_dir_all(proj.join("Assets/fonts")).unwrap();

        fs::write(
            proj.join("project.json"),
            r#"{"name":"AssetLintProj","display_name":"资源校验","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        fs::write(
            proj.join("saki.config.json"),
            r#"{
  "version": 1,
  "splash": { "logo_path": "images/backgrounds/valid_bg.webp" },
  "pixel_ui": {
    "fonts": [
      { "path": "Assets/fonts/ValidFont.ttf" },
      { "path": "Assets/fonts/MissingFont.ttf" }
    ]
  }
}"#,
        )
        .unwrap();

        // 合法资源
        fs::write(proj.join("Assets/images/backgrounds/valid_bg.webp"), b"WEBP").unwrap();
        fs::write(proj.join("Assets/images/cg/cg_ok-pose1.webp"), b"WEBP").unwrap();
        fs::write(proj.join("Assets/images/cg/cg_ok-smile.webp"), b"WEBP").unwrap();
        fs::write(proj.join("Assets/images/characters/hero1-pose1.webp"), b"WEBP").unwrap();
        fs::write(proj.join("Assets/images/characters/hero1-happy.webp"), b"WEBP").unwrap();
        fs::write(proj.join("Assets/music/bgm_ok.ogg"), b"OGG").unwrap();
        fs::write(proj.join("Assets/sound/se_ok.wav"), b"WAV").unwrap();
        fs::write(proj.join("Assets/voice/vo_ok.ogg"), b"OGG").unwrap();
        fs::write(proj.join("Assets/movies/op_ok.mp4"), b"MP4").unwrap();
        fs::write(proj.join("Assets/fonts/ValidFont.ttf"), b"TTF").unwrap();

        fs::write(
            proj.join("GameScript/configs/characters.sks"),
            "//chara//\nh : \"主角\" : hero1 at auto_pose\n",
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/labels/start.sks"),
            r#"label start
scene black
scene #112233
scene valid_bg
scene missing_bg_xyz
cg cg_ok smile
cg missing_cg_xyz
show h pose1 happy
show missing_char_xyz
play music bgm_ok
play music missing_bgm_xyz
play sound se_ok
play sound missing_se_xyz
voice vo_ok
voice missing_vo_xyz
movie op_ok
movie missing_movie_xyz
return
"#,
        )
        .unwrap();

        let meta = ProjectMeta::load_or_default(&proj);
        let rep = run_project_lint(&proj, &meta, None, false).expect("lint should run");
        assert_eq!(rep.script_count, 2);

        let warned_resources: Vec<(&str, &str)> = rep
            .warnings
            .iter()
            .map(|w| (w.kind, w.resource.as_str()))
            .collect();
        assert!(warned_resources.contains(&("scene", "missing_bg_xyz")));
        assert!(warned_resources.contains(&("cg", "missing_cg_xyz")));
        assert!(warned_resources.contains(&("show", "missing_char_xyz")));
        assert!(warned_resources.contains(&("audio", "missing_bgm_xyz")));
        assert!(warned_resources.contains(&("audio", "missing_se_xyz")));
        assert!(warned_resources.contains(&("voice", "missing_vo_xyz")));
        assert!(warned_resources.contains(&("movie", "missing_movie_xyz")));
        assert!(warned_resources.contains(&("config", "Assets/fonts/MissingFont.ttf")));
        assert_eq!(
            rep.warnings.len(),
            8,
            "合法资源、纯色背景及控制词不应产生任何误报: {:?}",
            rep.warnings
        );

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn lint_discovers_sibling_gamescript_for_external_extra_asset_roots() {
        let tmp_root = env::temp_dir().join(format!(
            "saki_cli_lint_sibling_gs_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_root);
        let wrapper = tmp_root.join("WrapperProj");
        let legacy = tmp_root.join("LegacyRepo");
        fs::create_dir_all(&wrapper).unwrap();
        fs::create_dir_all(legacy.join("GameScript/labels")).unwrap();
        fs::create_dir_all(legacy.join("Assets/images/backgrounds")).unwrap();

        fs::write(
            wrapper.join("project.json"),
            r#"{"name":"WrapperProj","extra_asset_roots":["../LegacyRepo/Assets"]}"#,
        )
        .unwrap();
        fs::write(
            legacy.join("GameScript/labels/start.sks"),
            "label start\nscene meadow\n\"hello\"\nreturn\n",
        )
        .unwrap();
        fs::write(
            legacy.join("Assets/images/backgrounds/meadow.webp"),
            b"WEBP",
        )
        .unwrap();

        let meta = ProjectMeta::load_or_default(&wrapper);
        let rep = run_project_lint(&wrapper, &meta, None, false).expect("lint sibling GameScript");
        assert_eq!(rep.script_count, 1);
        assert!(rep.warnings.is_empty(), "不应有误报: {:?}", rep.warnings);

        let _ = fs::remove_dir_all(&tmp_root);
    }
}
