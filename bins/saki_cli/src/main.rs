//! SakiEngine2 纯 Rust 命令行工具：
//! `ui-check` / `ui-dev` / `bake-ui` / `gen-spec` / `lint` / `convert` / `inspect-save` / `migrate-saki1` / `export`

mod export;
mod icon_embed;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

use anyhow::{Result, anyhow};
use export::{
    ExportOptions, ExportTarget, export_project, format_verify_template_report, verify_template_path,
};
use saki_assets::{LocalAssetStore, LocalSaveStorage, MemorySaveStorage, ProjectMeta, SaveStorage};
use saki_legacy_save::{DiscoveredSaki1SaveDir, Saki1GameIdentity, discover_saki1_save_dirs};
use saki_scene::{DuplicateImageAsset, SksAssetIndex, format_duplicate_image_errors};
use saki_script::{
    ConvertOptions, ConvertOutput, ConvertSeverity, ConvertTarget, ScriptFormat,
    ScriptFormatFilter, convert_project_dir, convert_project_dir_to_memory, convert_script_text,
    discover_script_files,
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
            let mut count = 0usize;
            lint_script_dir(&meta.game_dir, &meta.game_dir, only_fmt, &mut count)?;
            if !skip_image_check {
                if let Err(dups) = check_project_duplicate_images(&project_dir, &meta) {
                    for dup in &dups {
                        eprintln!(
                            "[ERROR] images/ 重名图片「{}」: {}",
                            dup.stem,
                            dup.paths.join(", ")
                        );
                    }
                    return Err(anyhow!("{}", format_duplicate_image_errors(&dups)));
                }
            }
            let label = match only_fmt {
                Some(ScriptFormat::Rpy) => ".rpy",
                Some(ScriptFormat::Sks) => ".sks",
                None => ".rpy/.sks",
            };
            println!(
                "[lint] 成功静态解析 {count} 个剧本文件（{label}），images/ 图片命名校验通过，零错误。"
            );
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

/// 扫描项目全部资源根（含 `extra_asset_roots`），校验 `images/` 目录下是否存在重名图片。
pub(crate) fn check_project_duplicate_images(
    project_dir: &Path,
    meta: &ProjectMeta,
) -> std::result::Result<(), Vec<DuplicateImageAsset>> {
    let mut roots = vec![meta.game_dir.clone(), project_dir.to_path_buf()];
    for extra in &meta.extra_asset_roots {
        if extra.exists() && !roots.contains(extra) {
            roots.push(extra.clone());
        }
    }
    let mut store = LocalAssetStore::with_roots(roots);
    store.load_virtual_roots_from_project_json();
    SksAssetIndex::try_build_from_store(&store).map(|_| ())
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
}
