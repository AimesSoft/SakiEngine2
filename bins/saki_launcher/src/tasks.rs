//! 启动器后台任务执行器与双轨环境体检（零主线程阻塞）。
//!
//! 所有耗时操作（依赖环境探测、UI 2x 烘焙、`.rpy`/`.sks` 校验与互转、零 Rust 导出发布版、开发者 Rust 编译与模板刷新）
//! 全部在后台线程执行，并通过 `mpsc` 通道流式推送日志与状态回主线程。

use std::env;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use saki_assets::{LocalAssetStore, ProjectMeta};
use saki_scene::SksAssetIndex;
use saki_script::convert::{ConvertOptions, ConvertSeverity, ConvertTarget, convert_project_dir};
use saki_steam::SteamAchievementsReport;
use saki_ui_compiler::{
    BakeOptions, bake_ui, find_chrome_binary, find_manifest_path_in_dir, ui_check,
};

#[derive(Debug, Clone, Default)]
pub struct EnvStatus {
    pub probed: bool,
    pub rustc_version: Option<String>,
    pub cargo_version: Option<String>,
    pub ffmpeg_version: Option<String>,
    pub pkg_config_version: Option<String>,
    pub chrome_path: Option<String>,
    pub template_macos_arm64: Option<String>,
    pub template_windows_x64: Option<String>,
    pub template_linux_x64: Option<String>,
    pub template_web: Option<String>,
}

impl EnvStatus {
    pub fn has_rust_toolchain(&self) -> bool {
        self.rustc_version.is_some() && self.cargo_version.is_some()
    }

    #[allow(dead_code)]
    pub fn mode_banner(&self) -> &'static str {
        if !self.probed {
            "正在检测本机工具链与运行时模板..."
        } else if self.has_rust_toolchain() {
            "核心开发者模式：已就绪 Rust 工具链，支持编译引擎与一键更新运行时模板"
        } else {
            "合作伙伴免编译模式：测试游戏与导出发布版均正常可用"
        }
    }
}

#[derive(Debug, Clone)]
pub enum TaskEvent {
    Log(String),
    EnvProbed(EnvStatus),
    SteamAchievements {
        request_id: u64,
        project_path: PathBuf,
        report: SteamAchievementsReport,
    },
    ConvertCompleted {
        out_dir: PathBuf,
    },
    Finished {
        label: String,
        ok: bool,
        summary: String,
        refresh_env: bool,
    },
}

pub struct BackgroundTaskRunner {
    tx: Sender<TaskEvent>,
    rx: Receiver<TaskEvent>,
    pub active_task: Option<String>,
}

impl BackgroundTaskRunner {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            active_task: None,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.active_task.is_some()
    }

    pub fn poll(&mut self) -> Vec<TaskEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            if matches!(ev, TaskEvent::Finished { .. }) {
                self.active_task = None;
            }
            out.push(ev);
        }
        out
    }

    /// 异步检测本机环境与 `runtime_templates/*` 状态。
    pub fn spawn_probe_env(&mut self, workspace_root: PathBuf) {
        let tx = self.tx.clone();
        thread::spawn(move || {
            let status = probe_environment_sync(&workspace_root);
            let _ = tx.send(TaskEvent::EnvProbed(status));
        });
    }

    /// 后台静态检查全部 `.rpy` 与 `.sks` 剧本以及 `images/` 图片重名冲突。
    pub fn spawn_lint_scripts(&mut self, project: ProjectMeta) -> bool {
        if self.is_busy() {
            return false;
        }
        let label = format!("检查剧本 ({})", project.display_name);
        self.active_task = Some(label.clone());
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(TaskEvent::Log(format!(
                "[lint] 开始静态扫描 {} 的 .rpy / .sks 剧本与图片资源...",
                project.display_name
            )));
            let mut rpy_count = 0usize;
            let mut sks_count = 0usize;
            let mut script_errors = 0usize;
            let mut first_err: Option<String> = None;
            let script_paths = saki_script::discover_script_files(
                &project.game_dir,
                saki_script::ScriptFormatFilter::All,
            );
            for p in script_paths {
                let rel = p
                    .strip_prefix(&project.game_dir)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                match fs::read_to_string(&p)
                    .map_err(|e| anyhow::anyhow!("{e}"))
                    .and_then(|src| {
                        saki_script::parse_script_file(&rel, &src)
                            .map_err(|e| anyhow::anyhow!("{e}"))
                    }) {
                    Ok(_) => {
                        if rel.to_ascii_lowercase().ends_with(".sks") {
                            sks_count += 1;
                        } else {
                            rpy_count += 1;
                        }
                    }
                    Err(e) => {
                        let msg = format!("[lint] 语法错误 ({rel}): {e}");
                        let _ = tx.send(TaskEvent::Log(msg.clone()));
                        script_errors += 1;
                        if first_err.is_none() {
                            first_err = Some(msg);
                        }
                    }
                }
            }

            // 校验 `images/` 下是否存在重名图片（遵循 project.json 的 extra_asset_roots）
            let mut asset_roots = vec![project.game_dir.clone(), project.path.clone()];
            for extra in &project.extra_asset_roots {
                if extra.exists() && !asset_roots.contains(extra) {
                    asset_roots.push(extra.clone());
                }
            }
            let mut store = LocalAssetStore::with_roots(asset_roots);
            store.load_virtual_roots_from_project_json();
            let mut dup_image_errors = 0usize;
            if let Err(dups) = SksAssetIndex::try_build_from_store(&store) {
                dup_image_errors = dups.len();
                let _ = tx.send(TaskEvent::Log(format!(
                    "[lint] images/ 目录下存在 {} 处重名图片文件：",
                    dups.len()
                )));
                for dup in &dups {
                    let msg = format!(
                        "[lint] [ERROR] 图片重名「{}」: {}",
                        dup.stem,
                        dup.paths.join(" | ")
                    );
                    let _ = tx.send(TaskEvent::Log(msg.clone()));
                    if first_err.is_none() {
                        first_err = Some(msg);
                    }
                }
            }

            let total_errors = script_errors + dup_image_errors;
            if total_errors > 0 {
                let summary = if script_errors > 0 && dup_image_errors > 0 {
                    format!(
                        "静态校验发现 {total_errors} 处错误（{script_errors} 处剧本语法错误，{dup_image_errors} 处 images/ 图片重名），详见日志"
                    )
                } else if dup_image_errors > 0 {
                    let first = first_err.unwrap_or_default();
                    format!(
                        "静态校验失败：images/ 存在 {dup_image_errors} 处重名图片（{first}）"
                    )
                } else {
                    first_err
                        .unwrap_or_else(|| format!("静态校验发现 {script_errors} 处剧本语法错误"))
                };
                let _ = tx.send(TaskEvent::Finished {
                    label,
                    ok: false,
                    summary,
                    refresh_env: false,
                });
            } else {
                let total = rpy_count + sks_count;
                let summary = format!(
                    "剧本与资源静态校验通过：共 {total} 个剧本（{rpy_count} .rpy / {sks_count} .sks），images/ 无重名图片，0 错误"
                );
                let _ = tx.send(TaskEvent::Log(format!("[lint] {summary}")));
                let _ = tx.send(TaskEvent::Finished {
                    label,
                    ok: true,
                    summary,
                    refresh_env: false,
                });
            }
        });
        true
    }

    /// 后台执行整工程 `.sks ⇄ .rpy` 双向转换（输出到独立目标目录，避免覆盖原稿）。
    pub fn spawn_convert_scripts(
        &mut self,
        project: &ProjectMeta,
        out_dir: PathBuf,
        target: ConvertTarget,
    ) -> bool {
        if self.is_busy() {
            return false;
        }
        let target_ext = match target {
            ConvertTarget::Sks => ".sks",
            ConvertTarget::Rpy => ".rpy",
        };
        let label = format!("转换工程为 {target_ext} ({})", project.display_name);
        self.active_task = Some(label.clone());
        let project_dir = project.path.clone();
        let display_name = project.display_name.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(TaskEvent::Log(format!(
                "[convert] 开始将「{}」转换为 {} 工程 -> {}",
                display_name,
                target_ext,
                out_dir.display()
            )));
            let opts = ConvertOptions {
                target,
                lang: None,
                preserve_comments: true,
            };
            match convert_project_dir(&project_dir, &out_dir, &opts) {
                Ok(output) => {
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
                    for diag in output.diagnostics.iter().take(24) {
                        let sev = match diag.severity {
                            ConvertSeverity::Info => "Info",
                            ConvertSeverity::Warning => "Warn",
                        };
                        let _ = tx.send(TaskEvent::Log(format!(
                            "[convert] [{sev}] {}:{} {}",
                            diag.file, diag.line, diag.message
                        )));
                    }
                    if output.diagnostics.len() > 24 {
                        let _ = tx.send(TaskEvent::Log(format!(
                            "[convert] ... 其余 {} 条诊断已省略",
                            output.diagnostics.len() - 24
                        )));
                    }
                    let summary = format!(
                        "工程已转为 {target_ext}：{} 个文件，{} 条警告，{} 条提示 -> {}",
                        output.converted_files,
                        warn_cnt,
                        info_cnt,
                        out_dir.display()
                    );
                    let _ = tx.send(TaskEvent::Log(format!("[convert] {summary}")));
                    let _ = tx.send(TaskEvent::ConvertCompleted { out_dir });
                    let _ = tx.send(TaskEvent::Finished {
                        label,
                        ok: true,
                        summary,
                        refresh_env: false,
                    });
                }
                Err(e) => {
                    let summary = format!("工程转 {target_ext} 失败: {e}");
                    let _ = tx.send(TaskEvent::Log(format!("[convert] {summary}")));
                    let _ = tx.send(TaskEvent::Finished {
                        label,
                        ok: false,
                        summary,
                        refresh_env: false,
                    });
                }
            }
        });
        true
    }

    /// 后台执行纯数据 UI 静态检查 + 2x 烘焙（无 `screens.rs`）。
    pub fn spawn_bake_ui(&mut self, project: ProjectMeta) -> bool {
        if self.is_busy() {
            return false;
        }
        let label = format!("烘焙 UI ({})", project.display_name);
        self.active_task = Some(label.clone());
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(TaskEvent::Log(format!(
                "[bake-ui] 开始校验并 2x 烘焙 {} 的纯数据 UI...",
                project.display_name
            )));
            match ui_check(&project.ui_src_dir) {
                Ok(rep) if !rep.ok => {
                    let summary = format!("UI 校验未通过：{} 个错误", rep.error_count());
                    for d in rep.diagnostics.iter().take(6) {
                        let _ = tx.send(TaskEvent::Log(format!(
                            "[ui-check] {}:{} [{}] {}",
                            d.file, d.line, d.code, d.message
                        )));
                    }
                    let _ = tx.send(TaskEvent::Finished {
                        label,
                        ok: false,
                        summary,
                        refresh_env: false,
                    });
                    return;
                }
                Err(e) => {
                    let _ = tx.send(TaskEvent::Finished {
                        label,
                        ok: false,
                        summary: format!("UI 检查失败: {e}"),
                        refresh_env: false,
                    });
                    return;
                }
                Ok(_) => {}
            }
            let mut extra_roots = vec![project.game_dir.clone(), project.path.clone()];
            extra_roots.extend(project.extra_asset_roots.clone());
            match bake_ui(&BakeOptions {
                ui_src_dir: project.ui_src_dir.clone(),
                out_baked_dir: project.ui_baked_dir.clone(),
                out_rs_path: None,
                extra_asset_roots: extra_roots,
                use_chrome: true,
            }) {
                Ok(m) => {
                    let manifest_path = find_manifest_path_in_dir(&project.ui_baked_dir)
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| project.ui_baked_dir.display().to_string());
                    let summary = format!(
                        "纯数据 UI 烘焙完成：{} 个界面 (Chrome={}) -> {}",
                        m.screens.len(),
                        m.baked_with_chrome,
                        manifest_path
                    );
                    let _ = tx.send(TaskEvent::Log(format!("[bake-ui] {summary}")));
                    let _ = tx.send(TaskEvent::Finished {
                        label,
                        ok: true,
                        summary,
                        refresh_env: false,
                    });
                }
                Err(e) => {
                    let summary = format!("UI 烘焙失败: {e}");
                    let _ = tx.send(TaskEvent::Log(format!("[bake-ui] {summary}")));
                    let _ = tx.send(TaskEvent::Finished {
                        label,
                        ok: false,
                        summary,
                        refresh_env: false,
                    });
                }
            }
        });
        true
    }

    /// 后台调用短生命周期子进程 `saki_cli steam-achievements`（Rust 原生 `librenpy_steam`）读取或清除 Steam 成就。
    /// 独立运行于构建锁之外，并携带 `request_id` 避免快速切换项目时旧请求覆盖新状态。
    pub fn spawn_steam_achievements(
        &mut self,
        cli_bin: PathBuf,
        request_id: u64,
        project_path: PathBuf,
        clear_ids: Vec<String>,
    ) {
        let tx = self.tx.clone();
        thread::spawn(move || {
            let mut cmd = Command::new(&cli_bin);
            hide_windows_console(&mut cmd);
            cmd.arg("steam-achievements").arg(&project_path);
            if !clear_ids.is_empty() {
                cmd.arg("--clear").arg(clear_ids.join(","));
            }
            let report = match cmd.output() {
                Ok(out) => {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    // Valve libsteam_api 可能会直接往 stdout 打印 [S_API] 诊断行，精准取最后一行 JSON
                    let json_line = stdout
                        .lines()
                        .rev()
                        .map(str::trim)
                        .find(|l| l.starts_with('{') && l.ends_with('}'))
                        .unwrap_or(stdout.trim());
                    match serde_json::from_str::<SteamAchievementsReport>(json_line) {
                        Ok(rep) => rep,
                        Err(e) => {
                            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                            let detail = if stderr.is_empty() {
                                format!("解析 Steam 成就返回失败: {e}")
                            } else {
                                format!("Steam 成就工具异常: {stderr}")
                            };
                            SteamAchievementsReport::err(None, detail)
                        }
                    }
                }
                Err(e) => SteamAchievementsReport::err(
                    None,
                    format!("启动 saki_cli steam-achievements 失败: {e}"),
                ),
            };
            let _ = tx.send(TaskEvent::SteamAchievements {
                request_id,
                project_path,
                report,
            });
        });
    }

    /// 后台零 Rust 导出独立发布版（支持单平台或三平台同时多选批量依次导出，流式推送全部输出）。
    pub fn spawn_export_release(
        &mut self,
        cli_bin: PathBuf,
        project: ProjectMeta,
        targets: Vec<String>,
        pack_sakipak: bool,
        out_dir: PathBuf,
    ) -> bool {
        if self.is_busy() || targets.is_empty() {
            return false;
        }
        let label = if targets.len() == 1 {
            format!("导出发布版 ({})", targets[0])
        } else {
            format!("批量导出 {} 个平台", targets.len())
        };
        self.active_task = Some(label.clone());
        let tx = self.tx.clone();
        thread::spawn(move || {
            let total = targets.len();
            let mut succeeded = Vec::new();
            let mut failed = Vec::new();
            for (idx, target) in targets.iter().enumerate() {
                let _ = tx.send(TaskEvent::Log(format!(
                    "[export] [{}/{}] 开始导出 {} ({}) -> {}",
                    idx + 1,
                    total,
                    project.display_name,
                    target,
                    out_dir.display()
                )));
                let mut cmd = Command::new(&cli_bin);
                cmd.arg("export")
                    .arg(&project.path)
                    .arg("--target")
                    .arg(target)
                    .arg("--out")
                    .arg(&out_dir)
                    .arg(if pack_sakipak { "--pack" } else { "--loose" });
                let ok = run_streaming_command(cmd, &tx);
                if ok {
                    succeeded.push(target.clone());
                } else {
                    failed.push(target.clone());
                }
            }
            let ok = failed.is_empty();
            let summary = if ok {
                format!(
                    "导出成功（{} 个平台：{}）-> {}",
                    succeeded.len(),
                    succeeded.join(", "),
                    out_dir.display()
                )
            } else if !succeeded.is_empty() {
                format!(
                    "部分平台导出完成：成功 [{}]，失败 [{}]（请查看输出日志）",
                    succeeded.join(", "),
                    failed.join(", ")
                )
            } else {
                format!("导出失败（{}），请查看输出日志", failed.join(", "))
            };
            let _ = tx.send(TaskEvent::Finished {
                label,
                ok,
                summary,
                refresh_env: false,
            });
        });
        true
    }

    /// 核心开发者专用：后台运行 `cargo build --release --workspace` 并刷新本地 `runtime_templates/`。
    pub fn spawn_build_and_update_templates(&mut self, workspace_root: PathBuf) -> bool {
        if self.is_busy() {
            return false;
        }
        let label = "编译引擎 & 更新模板".to_string();
        self.active_task = Some(label.clone());
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(TaskEvent::Log(format!(
                "[build] 开始编译 Release 工作区: {}",
                workspace_root.display()
            )));
            let mut cmd = Command::new("cargo");
            cmd.current_dir(&workspace_root)
                .args(["build", "--release", "--workspace"]);
            let ok = run_streaming_command(cmd, &tx);
            if !ok {
                let _ = tx.send(TaskEvent::Finished {
                    label,
                    ok: false,
                    summary: "cargo build --release 失败，请检查终端输出".into(),
                    refresh_env: true,
                });
                return;
            }

            let host_target = host_target_dir_name();
            let bin_name = if cfg!(target_os = "windows") {
                "saki_runtime.exe"
            } else {
                "saki_runtime"
            };
            let built_rt = workspace_root.join("target/release").join(bin_name);
            let tpl_dir = workspace_root.join("runtime_templates").join(host_target);
            let _ = fs::create_dir_all(&tpl_dir);
            let mut sync_notes = Vec::new();
            if built_rt.is_file() {
                let dst = tpl_dir.join(bin_name);
                if fs::copy(&built_rt, &dst).is_ok() {
                    sync_notes.push(format!("runtime_templates/{host_target}/{bin_name}"));
                }
                let mut app_candidates = vec![crate::brand::app_bundle_filename()];
                if app_candidates[0] != "SakiEngine2.app" {
                    app_candidates.push("SakiEngine2.app".into());
                }
                for app_name in app_candidates {
                    let app_tpl = workspace_root
                        .join(&app_name)
                        .join("Contents/Resources/runtime_templates")
                        .join(host_target);
                    if app_tpl.parent().is_some_and(|p| p.is_dir()) {
                        let _ = fs::create_dir_all(&app_tpl);
                        if fs::copy(&built_rt, app_tpl.join(bin_name)).is_ok() {
                            sync_notes.push(format!("{app_name} 模板"));
                        }
                        break;
                    }
                }
            }
            let summary = format!("编译与模板刷新完成：{}", sync_notes.join(" + "));
            let _ = tx.send(TaskEvent::Log(format!("[build] {summary}")));

            // 若本机在 macOS / Linux 且存在交叉编译脚本与 MinGW-w64 工具链，自动一并交叉编译 Windows x64 运行时模板
            #[cfg(not(target_os = "windows"))]
            {
                let cross_script = workspace_root.join("scripts/cross_build.sh");
                if cross_script.is_file()
                    && first_line_output("x86_64-w64-mingw32-gcc", &["--version"]).is_some()
                {
                    let _ = tx.send(TaskEvent::Log(
                        "[cross] 检测到 MinGW-w64，开始交叉编译 Windows x64 运行时模板...".into(),
                    ));
                    let mut xcmd = Command::new("bash");
                    xcmd.current_dir(&workspace_root)
                        .arg(&cross_script)
                        .arg("windows-x64")
                        .arg("--runtime-only");
                    if run_streaming_command(xcmd, &tx) {
                        sync_notes.push("runtime_templates/windows-x64/saki_runtime.exe".into());
                    } else {
                        let _ = tx.send(TaskEvent::Log(
                            "[cross] 警告：Windows x64 交叉编译未成功，本机模板已更新。".into(),
                        ));
                    }
                }
            }

            // 若存在交叉编译脚本与 zig/cargo-zigbuild，自动一并刷新 Linux x64 运行时模板
            #[cfg(target_os = "macos")]
            {
                let cross_script = workspace_root.join("scripts/cross_build.sh");
                if cross_script.is_file()
                    && first_line_output("zig", &["version"]).is_some()
                    && first_line_output("cargo-zigbuild", &["--version"]).is_some()
                {
                    let _ = tx.send(TaskEvent::Log(
                        "[cross] 检测到 zig + cargo-zigbuild，开始交叉编译 Linux x64 运行时模板..."
                            .into(),
                    ));
                    let mut lcmd = Command::new("bash");
                    lcmd.current_dir(&workspace_root)
                        .arg(&cross_script)
                        .arg("linux-x64")
                        .arg("--runtime-only");
                    if run_streaming_command(lcmd, &tx) {
                        sync_notes.push("runtime_templates/linux-x64/saki_runtime".into());
                    } else {
                        let _ = tx.send(TaskEvent::Log(
                            "[cross] 警告：Linux x64 交叉编译未成功，其它模板已更新。".into(),
                        ));
                    }
                }
            }

            // 若存在交叉编译脚本与 wasm-bindgen，自动一并刷新 Web (WASM) 运行时模板
            #[cfg(not(target_os = "windows"))]
            {
                let cross_script = workspace_root.join("scripts/cross_build.sh");
                if cross_script.is_file()
                    && first_line_output("wasm-bindgen", &["--version"]).is_some()
                {
                    let _ = tx.send(TaskEvent::Log(
                        "[cross] 检测到 wasm-bindgen，开始编译 Web (WASM) 运行时模板...".into(),
                    ));
                    let mut wcmd = Command::new("bash");
                    wcmd.current_dir(&workspace_root)
                        .arg(&cross_script)
                        .arg("web");
                    if run_streaming_command(wcmd, &tx) {
                        sync_notes.push("runtime_templates/web/".into());
                    } else {
                        let _ = tx.send(TaskEvent::Log(
                            "[cross] 警告：Web (WASM) 运行时模板构建未成功。".into(),
                        ));
                    }
                }
            }

            let final_summary = format!("编译与模板刷新完成：{}", sync_notes.join(" + "));
            let _ = tx.send(TaskEvent::Finished {
                label,
                ok: true,
                summary: final_summary,
                refresh_env: true,
            });
        });
        true
    }
}

fn hide_windows_console(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}

fn run_streaming_command(mut cmd: Command, tx: &Sender<TaskEvent>) -> bool {
    hide_windows_console(&mut cmd);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let Ok(mut child) = cmd.spawn() else {
        let _ = tx.send(TaskEvent::Log("[task] 启动子进程失败".into()));
        return false;
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let tx_err = tx.clone();
    let err_handle = thread::spawn(move || {
        if let Some(se) = stderr {
            let reader = BufReader::new(se);
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    let _ = tx_err.send(TaskEvent::Log(trimmed.to_string()));
                }
            }
        }
    });
    if let Some(so) = stdout {
        let reader = BufReader::new(so);
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                let _ = tx.send(TaskEvent::Log(trimmed.to_string()));
            }
        }
    }
    let _ = err_handle.join();
    child.wait().map(|s| s.success()).unwrap_or(false)
}

pub fn probe_environment_sync(workspace_root: &Path) -> EnvStatus {
    let rustc_version = first_line_output("rustc", &["--version"]);
    let cargo_version = first_line_output("cargo", &["--version"]);
    let ffmpeg_version = first_line_output("ffmpeg", &["-version"]);
    let pkg_config_version = first_line_output("pkg-config", &["--version"]);
    let chrome_path = find_chrome_binary().map(|p| p.display().to_string());

    let template_macos_arm64 = find_template_hint(workspace_root, "macos-arm64", "saki_runtime");
    let template_windows_x64 =
        find_template_hint(workspace_root, "windows-x64", "saki_runtime.exe");
    let template_linux_x64 = find_template_hint(workspace_root, "linux-x64", "saki_runtime");
    let template_web =
        find_template_hint(workspace_root, "web", "pkg/saki_web_runtime_bg.wasm");

    EnvStatus {
        probed: true,
        rustc_version,
        cargo_version,
        ffmpeg_version,
        pkg_config_version,
        chrome_path,
        template_macos_arm64,
        template_windows_x64,
        template_linux_x64,
        template_web,
    }
}

fn first_line_output(bin: &str, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(bin);
    hide_windows_console(&mut cmd);
    let out = cmd.args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    s.lines()
        .next()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
}

fn find_template_hint(workspace_root: &Path, target: &str, bin_name: &str) -> Option<String> {
    let mut cands = Vec::new();
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push((
                "内置 App 模板",
                dir.join("../Resources/runtime_templates")
                    .join(target)
                    .join(bin_name),
            ));
            cands.push((
                "便携内置模板",
                dir.join("runtime_templates").join(target).join(bin_name),
            ));
            if target == host_target_dir_name() {
                cands.push(("同级运行时", dir.join(bin_name)));
            }
        }
    }
    cands.push((
        "runtime_templates",
        workspace_root
            .join("runtime_templates")
            .join(target)
            .join(bin_name),
    ));
    if target == host_target_dir_name() {
        cands.push((
            "target/release",
            workspace_root.join("target/release").join(bin_name),
        ));
        cands.push((
            "target/debug",
            workspace_root.join("target/debug").join(bin_name),
        ));
    }
    for (tag, p) in cands {
        if p.is_file() {
            return Some(format!("就绪 ({tag})"));
        }
    }
    None
}

fn host_target_dir_name() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-arm64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x64"
    }
    #[cfg(target_os = "windows")]
    {
        "windows-x64"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "linux-x64"
    }
}
