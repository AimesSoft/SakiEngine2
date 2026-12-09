//! 零 Rust 工具链独立游戏发布导出器（`saki_cli export`）。
//!
//! 特点：
//! - 严禁调用 `cargo` / `rustc`，合作伙伴无需安装任何开发环境即可一键产出独立可分发游戏包；
//! - 完整执行 `.rpy` 静态 lint -> 增量复用/烘焙 `ui_baked/` -> 展平 `extra_asset_roots` ->
//!   封包 `game.sakipak`（大视频保留到 `media/` 供 `liberika` 直接流式播放）-> 装配目标平台运行时。

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;

use anyhow::{Context, Result, anyhow};
use saki_assets::{
    ProjectJson, ProjectMeta, SakipakOptions, SakipakStats, SakipakWriter,
    build_fingerprint::{RuntimeBuildStamp, extract_runtime_stamp_from_file},
    normalize_asset_path,
};
use saki_scene::format_duplicate_image_errors;
use saki_script::{
    BytecodeOptions, COMPILED_SCRIPTS_ASSET_PATH, ScriptFile, ScriptFormatFilter,
    encode_script_bundle,
};
use saki_ui_compiler::{
    BakeOptions, UI_MANIFEST_COMPACT_FILE, bake_ui, find_chrome_binary, find_manifest_path_in_dir,
    load_manifest_from_dir, ui_check,
};
use saki_web_packer::{
    WebAssetSource, WebPackOptions, format_web_pack_summary, pack_web_assets,
};

use crate::icon_embed;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportTarget {
    MacosArm64,
    MacosX64,
    WindowsX64,
    LinuxX64,
    Web,
}

impl ExportTarget {
    pub fn host_default() -> Self {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            Self::MacosArm64
        }
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        {
            Self::MacosX64
        }
        #[cfg(target_os = "windows")]
        {
            Self::WindowsX64
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self::LinuxX64
        }
    }

    pub fn from_str_arg(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "macos-arm64" | "darwin-arm64" | "macos" => Ok(Self::MacosArm64),
            "macos-x64" | "darwin-x64" => Ok(Self::MacosX64),
            "windows-x64" | "win64" | "windows" => Ok(Self::WindowsX64),
            "linux-x64" | "linux" => Ok(Self::LinuxX64),
            "web" | "wasm" | "web-wasm" | "html5" => Ok(Self::Web),
            other => Err(anyhow!(
                "不支持的目标平台 `{other}`，可选值：macos-arm64 | macos-x64 | windows-x64 | linux-x64 | web"
            )),
        }
    }

    pub fn dir_name(self) -> &'static str {
        match self {
            Self::MacosArm64 => "macos-arm64",
            Self::MacosX64 => "macos-x64",
            Self::WindowsX64 => "windows-x64",
            Self::LinuxX64 => "linux-x64",
            Self::Web => "web",
        }
    }

    pub fn runtime_binary_name(self) -> &'static str {
        match self {
            Self::WindowsX64 => "saki_runtime.exe",
            Self::Web => "pkg/saki_web_runtime_bg.wasm",
            _ => "saki_runtime",
        }
    }

    pub fn is_macos(self) -> bool {
        matches!(self, Self::MacosArm64 | Self::MacosX64)
    }

    pub fn is_web(self) -> bool {
        matches!(self, Self::Web)
    }
}

pub const EXPECTED_RUNTIME_VER: &str = env!("CARGO_PKG_VERSION");
pub const EXPECTED_RUNTIME_SRC_HASH: &str = env!("SAKI_ENGINE_SRC_HASH");
pub const EXPECTED_RUNTIME_GIT_REV: &str = env!("SAKI_ENGINE_GIT_REV");

pub fn expected_runtime_fingerprint_summary() -> String {
    format!(
        "ver={EXPECTED_RUNTIME_VER} | src={EXPECTED_RUNTIME_SRC_HASH} | git={EXPECTED_RUNTIME_GIT_REV}"
    )
}

pub fn rebuild_template_hint(target: ExportTarget) -> String {
    match target {
        ExportTarget::Web => "./scripts/cross_build.sh web".to_string(),
        ExportTarget::MacosX64 => {
            "cargo build --release --target x86_64-apple-darwin -p saki_runtime".to_string()
        }
        ExportTarget::MacosArm64 | ExportTarget::WindowsX64 | ExportTarget::LinuxX64 => {
            format!("./scripts/cross_build.sh {} --runtime-only", target.dir_name())
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub project_dir: PathBuf,
    pub target: ExportTarget,
    pub out_dir: PathBuf,
    pub pack_sakipak: bool,
    pub no_bake: bool,
    /// 可选：显式指定预编译运行时二进制路径（主要供自动化测试或自定义模板使用）。
    pub runtime_override: Option<PathBuf>,
    /// 是否允许使用指纹不匹配或无构建指纹的旧版运行时模板（默认 false，严格门禁）。
    pub allow_stale_template: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ExportReport {
    pub artifact_path: PathBuf,
    pub resources_dir: PathBuf,
    pub script_count: usize,
    pub packed_files: usize,
    pub video_files: usize,
    pub pak_stats: Option<SakipakStats>,
}

pub fn export_project(opts: &ExportOptions) -> Result<ExportReport> {
    let project_dir = opts
        .project_dir
        .canonicalize()
        .unwrap_or_else(|_| opts.project_dir.clone());
    let meta = match ProjectMeta::load(&project_dir) {
        Some(m) => m,
        None => {
            let fallback = ProjectMeta::load_or_default(&project_dir);
            if project_dir.join("project.json").is_file()
                && !crate::discover_project_script_files(&fallback, ScriptFormatFilter::All)
                    .is_empty()
            {
                fallback
            } else {
                return Err(anyhow!(
                    "无效的项目目录（未找到 game/ 或 GameScript/ 子目录）: {}",
                    project_dir.display()
                ));
            }
        }
    };

    println!(
        "[export] 开始导出「{}」-> 目标平台: {} ({})",
        meta.display_name,
        opts.target.dir_name(),
        if opts.target.is_web() {
            "Web/WASM 转码分块包"
        } else if opts.pack_sakipak {
            "sakipak 封包"
        } else {
            "散文件目录"
        }
    );

    // 1. 静态校验并预编译全部 .rpy / .sks 剧本为二进制 `scripts.sakibc`（剔除原始明文源码）
    println!("[export] 1/5 静态校验并预编译 .rpy/.sks -> {COMPILED_SCRIPTS_ASSET_PATH}...");
    let mut parsed_scripts: Vec<ScriptFile> = Vec::new();
    compile_project_scripts(&meta, &mut parsed_scripts)?;
    let script_count = parsed_scripts.len();
    if script_count == 0 {
        return Err(anyhow!(
            "项目中未找到任何 .rpy 或 .sks 剧本文件: {}",
            meta.game_dir.display()
        ));
    }
    let (bytecode_bytes, bc_stats) =
        encode_script_bundle(&parsed_scripts, &BytecodeOptions::default())
            .context("预编译二进制剧本失败")?;
    println!(
        "[export]     通过！已预编译 {script_count} 个剧本 -> {COMPILED_SCRIPTS_ASSET_PATH} ({:.1} KB，字符串池 {} 项，原始源码已剥离)。",
        bc_stats.encoded_bytes as f64 / 1024.0,
        bc_stats.string_pool_count,
    );

    if let Err(dups) = crate::check_project_duplicate_images(&project_dir, &meta) {
        return Err(anyhow!(
            "导出前资源命名校验未通过：\n{}",
            format_duplicate_image_errors(&dups)
        ));
    }

    // 2. 按需增量检查/复用 ui_baked/（无 Chrome 时若已有 ui_baked/ 直接复用，不阻塞导出）
    println!("[export] 2/5 检查纯数据 UI 清单与 2x 烘焙皮肤...");
    ensure_ui_baked_for_export(&project_dir, &meta, opts.no_bake)?;

    // 3. 查找并校验预编译运行时模板（零 cargo/rustc 调用）
    println!("[export] 3/5 定位并校验预编译运行时模板 ({})...", opts.target.dir_name());
    let selected_runtime = match &opts.runtime_override {
        Some(p) if p.is_file() => select_runtime_template_from_candidates(
            std::slice::from_ref(p),
            opts.target,
            opts.allow_stale_template,
        )?,
        Some(p) if opts.target.is_web() && p.is_dir() => {
            let wasm = p.join(opts.target.runtime_binary_name());
            if !wasm.is_file() {
                return Err(anyhow!(
                    "指定的 Web 运行时模板目录缺少 `{}`: {}",
                    opts.target.runtime_binary_name(),
                    p.display()
                ));
            }
            select_runtime_template_from_candidates(
                std::slice::from_ref(&wasm),
                opts.target,
                opts.allow_stale_template,
            )?
        }
        Some(p) => {
            return Err(anyhow!("指定的运行时模板不存在: {}", p.display()));
        }
        None => locate_runtime_template_checked(&project_dir, opts.target, opts.allow_stale_template)?,
    };
    let runtime_bin = selected_runtime.path;
    let template_dir = if opts.target.is_web() {
        // runtime_templates/web/pkg/saki_web_runtime_bg.wasm -> runtime_templates/web
        runtime_bin
            .parent()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
    } else {
        runtime_bin.parent().map(Path::to_path_buf)
    };
    println!(
        "[export]     命中运行时模板: {} ({})",
        runtime_bin.display(),
        format_detected_stamp(selected_runtime.stamp.as_ref())
    );

    // 4. 创建输出结构并打包/拷贝全部资产
    fs::create_dir_all(&opts.out_dir)?;
    let safe_display = sanitize_filename(&meta.display_name);
    let (artifact_path, resources_dir) = if opts.target.is_macos() {
        let app_dir = opts.out_dir.join(format!("{safe_display}.app"));
        if app_dir.exists() {
            fs::remove_dir_all(&app_dir)?;
        }
        let macos_dir = app_dir.join("Contents/MacOS");
        let res_dir = app_dir.join("Contents/Resources");
        fs::create_dir_all(&macos_dir)?;
        fs::create_dir_all(&res_dir)?;
        (app_dir, res_dir)
    } else {
        let dist_dir = opts
            .out_dir
            .join(format!("{safe_display}-{}", opts.target.dir_name()));
        if dist_dir.exists() {
            fs::remove_dir_all(&dist_dir)?;
        }
        fs::create_dir_all(&dist_dir)?;
        (dist_dir.clone(), dist_dir)
    };

    let (packed_files, video_files, pak_stats) = if opts.target.is_web() {
        println!("[export] 4/5 转码美术（WebP）与音频（Ogg Vorbis）并分块封装 Web 资产...");
        assemble_web_payload(&project_dir, &meta, &resources_dir, &bytecode_bytes)?
    } else {
        println!(
            "[export] 4/5 展平资产并{}...",
            if opts.pack_sakipak { "封包 game.sakipak" } else { "装配 game/ 目录" }
        );
        let res = assemble_game_payload(
            &project_dir,
            &meta,
            &resources_dir,
            opts.pack_sakipak,
            &bytecode_bytes,
        )?;
        println!(
            "[export]     已完成：打包条目 {} 个，流式视频 {} 个{}",
            res.0,
            res.1,
            res.2
                .as_ref()
                .map(|s| format!("，game.sakipak 大小 {:.2} MB", s.pak_size as f64 / (1024.0 * 1024.0)))
                .unwrap_or_default()
        );
        res
    };

    // 5. 装配目标平台二进制、依赖库、元数据与签名
    println!("[export] 5/5 装配平台可执行产物...");
    match opts.target {
        ExportTarget::MacosArm64 | ExportTarget::MacosX64 => {
            finalize_macos_bundle(
                &project_dir,
                &meta,
                &artifact_path,
                &runtime_bin,
                template_dir.as_deref(),
            )?;
        }
        ExportTarget::WindowsX64 | ExportTarget::LinuxX64 => {
            finalize_folder_dist(
                &project_dir,
                &meta,
                opts.target,
                &artifact_path,
                &runtime_bin,
                template_dir.as_deref(),
            )?;
        }
        ExportTarget::Web => {
            let tpl_dir = template_dir
                .as_deref()
                .ok_or_else(|| anyhow!("无法定位 Web 运行时模板目录"))?;
            finalize_web_dist(&project_dir, &meta, &artifact_path, tpl_dir)?;
            println!(
                "[export]     本地预览提示: cd \"{}\" && python3 -m http.server 8080",
                artifact_path.display()
            );
        }
    }

    println!("[export] 导出成功！产物路径: {}", artifact_path.display());
    Ok(ExportReport {
        artifact_path,
        resources_dir,
        script_count,
        packed_files,
        video_files,
        pak_stats,
    })
}

fn compile_project_scripts(meta: &ProjectMeta, out: &mut Vec<ScriptFile>) -> Result<()> {
    for (rel, p) in crate::discover_project_script_files(meta, ScriptFormatFilter::All) {
        let src = fs::read_to_string(&p)
            .with_context(|| format!("读取剧本失败: {}", p.display()))?;
        let sf = saki_script::parse_script_file(&rel, &src)
            .with_context(|| format!("剧本语法错误 ({rel})"))?;
        out.push(sf);
    }
    Ok(())
}

fn ensure_ui_baked_for_export(project_dir: &Path, meta: &ProjectMeta, no_bake: bool) -> Result<()> {
    let existing_manifest_path = find_manifest_path_in_dir(&meta.ui_baked_dir);
    if no_bake || !meta.ui_src_dir.is_dir() {
        if let Some(manifest_path) = existing_manifest_path {
            println!("[export]     直接复用已有 {}", manifest_path.display());
            return Ok(());
        }
        return Err(anyhow!(
            "缺少已烘焙的 UI 清单 ({})，且跳过或不存在 ui_src/",
            meta.ui_baked_dir.join(UI_MANIFEST_COMPACT_FILE).display()
        ));
    }

    let report = ui_check(&meta.ui_src_dir)?;
    if !report.ok {
        let errs: Vec<String> = report
            .diagnostics
            .iter()
            .map(|d| format!("{}:{}:{} [{}] {}", d.file, d.line, d.col, d.code, d.message))
            .collect();
        return Err(anyhow!("导出前 UI 静态校验未通过:\n{}", errs.join("\n")));
    }

    // 增量复用判断（优先读取 ui_manifest.sakiui，向下兼容旧 ui_manifest.json）
    let chrome_available = find_chrome_binary().is_some();
    if let Ok((existing, _)) = load_manifest_from_dir(&meta.ui_baked_dir) {
        if !existing.needs_rebake(&report.source_hash, chrome_available) {
            println!(
                "[export]     ui_baked/ 已是最新 (v{}, hash={})，增量复用。",
                existing.version, existing.source_hash
            );
            return Ok(());
        }
    }

    if !chrome_available {
        if existing_manifest_path.is_some() {
            println!(
                "[export]     未检测到 Chrome/Edge，但已有 ui_baked/，直接复用现有烘焙结果继续导出。"
            );
            return Ok(());
        }
        println!("[export]     未检测到 Chrome/Edge，将使用纯 Rust 静态布局兜底烘焙 UI...");
    } else {
        println!("[export]     检测到 ui_src/ 变更或清单元数据升级，正在 2x 烘焙纯数据皮肤...");
    }

    let mut extra_roots = vec![meta.game_dir.clone(), project_dir.to_path_buf()];
    extra_roots.extend(meta.extra_asset_roots.clone());
    bake_ui(&BakeOptions {
        ui_src_dir: meta.ui_src_dir.clone(),
        out_baked_dir: meta.ui_baked_dir.clone(),
        out_rs_path: None,
        extra_asset_roots: extra_roots,
        use_chrome: find_chrome_binary().is_some(),
    })?;
    Ok(())
}

#[derive(Debug, Clone)]
struct SelectedRuntimeTemplate {
    path: PathBuf,
    stamp: Option<RuntimeBuildStamp>,
}

fn format_detected_stamp(stamp: Option<&RuntimeBuildStamp>) -> String {
    match stamp {
        Some(s) => s.summary(),
        None => "<无构建指纹 / 旧版本>".to_string(),
    }
}

fn collect_runtime_template_candidates_with_context(
    exe_dir: Option<&Path>,
    cwd: Option<&Path>,
    project_dir: &Path,
    target: ExportTarget,
    host_target: ExportTarget,
) -> Vec<PathBuf> {
    let bin_name = target.runtime_binary_name();
    let tgt_dir = target.dir_name();
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(exe_dir) = exe_dir {
        // 1. 打包在 SakiEngine2.app/Contents/Resources/runtime_templates/<target>/
        candidates.push(
            exe_dir
                .join("../Resources/runtime_templates")
                .join(tgt_dir)
                .join(bin_name),
        );
        // 2. 便携目录内 SakiEngine2-Windows/runtime_templates/<target>/
        candidates.push(exe_dir.join("runtime_templates").join(tgt_dir).join(bin_name));
        // 3. 同平台便携/同级运行时（如 SakiEngine2-Windows/saki_runtime.exe 或 .app/Contents/MacOS/saki_runtime），
        //    优先级高于外部工作区/父目录，确保开箱即用包不误命中外部陈旧模板。
        if target == host_target {
            candidates.push(exe_dir.join(bin_name));
        }
        // 4. 向上查找开发工作区 runtime_templates/
        for ancestor in exe_dir.ancestors().skip(1).take(3) {
            candidates.push(ancestor.join("runtime_templates").join(tgt_dir).join(bin_name));
        }
    }

    if let Some(cwd) = cwd {
        candidates.push(cwd.join("runtime_templates").join(tgt_dir).join(bin_name));
    }
    for ancestor in project_dir.ancestors().take(4) {
        candidates.push(ancestor.join("runtime_templates").join(tgt_dir).join(bin_name));
    }

    // 开发期同平台回退：target/release 或 target/debug
    if target == host_target {
        if let Some(cwd) = cwd {
            candidates.push(cwd.join("target/release").join(bin_name));
            candidates.push(cwd.join("target/debug").join(bin_name));
        }
        for ancestor in project_dir.ancestors().take(4) {
            candidates.push(ancestor.join("target/release").join(bin_name));
            candidates.push(ancestor.join("target/debug").join(bin_name));
        }
    }

    candidates
}

fn collect_runtime_template_candidates(project_dir: &Path, target: ExportTarget) -> Vec<PathBuf> {
    let exe_path = env::current_exe().ok();
    let exe_dir = exe_path.as_deref().and_then(|p| p.parent());
    let cwd = env::current_dir().ok();
    collect_runtime_template_candidates_with_context(
        exe_dir,
        cwd.as_deref(),
        project_dir,
        target,
        ExportTarget::host_default(),
    )
}

fn select_runtime_template_from_candidates(
    candidates: &[PathBuf],
    target: ExportTarget,
    allow_stale_template: bool,
) -> Result<SelectedRuntimeTemplate> {
    let bin_name = target.runtime_binary_name();
    let tgt_dir = target.dir_name();
    let mut seen_canons: HashSet<PathBuf> = HashSet::new();
    let mut stale_candidates: Vec<(PathBuf, Option<RuntimeBuildStamp>)> = Vec::new();

    for cand in candidates {
        if !cand.is_file() {
            continue;
        }
        let canon = cand.canonicalize().unwrap_or_else(|_| cand.clone());
        if !seen_canons.insert(canon.clone()) {
            continue;
        }
        let stamp = extract_runtime_stamp_from_file(&canon)
            .with_context(|| format!("读取运行时模板构建指纹失败: {}", canon.display()))?;
        if let Some(ref s) = stamp {
            if s.matches(EXPECTED_RUNTIME_VER, EXPECTED_RUNTIME_SRC_HASH) {
                if !stale_candidates.is_empty() {
                    println!(
                        "[export]     已跳过 {} 个过旧/无指纹候选模板，自动择新命中匹配模板。",
                        stale_candidates.len()
                    );
                }
                return Ok(SelectedRuntimeTemplate {
                    path: canon,
                    stamp: Some(s.clone()),
                });
            }
        }
        stale_candidates.push((canon, stamp));
    }

    if stale_candidates.is_empty() {
        return Err(anyhow!(
            "未找到目标平台 `{tgt_dir}` 的预编译运行时模板 `{bin_name}`。\n\
             建议执行以下命令构建并同步模板：\n  {}\n\
             或将预编译好的 `{bin_name}` 放入 `runtime_templates/{tgt_dir}/` 目录。",
            rebuild_template_hint(target)
        ));
    }

    let expected_summary = expected_runtime_fingerprint_summary();
    let rebuild_cmd = rebuild_template_hint(target);
    let (first_path, first_stamp) = stale_candidates[0].clone();

    if allow_stale_template {
        eprintln!(
            "[export] 警告: 已启用 --allow-stale-template，正在放行指纹不匹配或旧版运行时模板！\n\
             [export]   当前 saki_cli 指纹: {expected_summary}\n\
             [export]   实际采用模板路径: {}\n\
             [export]   实际采用模板指纹: {}\n\
             [export]   建议尽早重编同步: {rebuild_cmd}",
            first_path.display(),
            format_detected_stamp(first_stamp.as_ref()),
        );
        return Ok(SelectedRuntimeTemplate {
            path: first_path,
            stamp: first_stamp,
        });
    }

    let mut details = String::new();
    for (p, st) in &stale_candidates {
        details.push_str(&format!(
            "\n  - {} -> {}",
            p.display(),
            format_detected_stamp(st.as_ref())
        ));
    }
    Err(anyhow!(
        "运行时模板（{tgt_dir}）构建指纹与当前 saki_cli 不匹配，已中止导出以防止静默打包过旧运行时。\n\
         当前 saki_cli 期望指纹: {expected_summary}\n\
         检测到的候选模板:{details}\n\
         建议先重编并同步最新模板:\n  {rebuild_cmd}\n\
         如确需临时使用旧版模板继续导出，请显式传入参数: --allow-stale-template"
    ))
}

fn locate_runtime_template_checked(
    project_dir: &Path,
    target: ExportTarget,
    allow_stale_template: bool,
) -> Result<SelectedRuntimeTemplate> {
    let candidates = collect_runtime_template_candidates(project_dir, target);
    select_runtime_template_from_candidates(&candidates, target, allow_stale_template)
}

#[allow(dead_code)]
pub fn locate_runtime_template(
    project_dir: &Path,
    target: ExportTarget,
    allow_stale_template: bool,
) -> Result<PathBuf> {
    locate_runtime_template_checked(project_dir, target, allow_stale_template).map(|s| s.path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateVerifyStatus {
    Matched(RuntimeBuildStamp),
    Stale(RuntimeBuildStamp),
    MissingStamp,
    MissingBinary(PathBuf),
}

#[derive(Debug, Clone)]
pub struct TemplateVerifyEntry {
    pub label: String,
    pub target: Option<ExportTarget>,
    pub path: PathBuf,
    pub status: TemplateVerifyStatus,
}

#[derive(Debug, Clone)]
pub struct TemplateVerifyReport {
    pub entries: Vec<TemplateVerifyEntry>,
}

impl TemplateVerifyReport {
    pub fn all_matched(&self) -> bool {
        !self.entries.is_empty()
            && self
                .entries
                .iter()
                .all(|e| matches!(e.status, TemplateVerifyStatus::Matched(_)))
    }
}

fn guess_target_from_dir_name(dir_name: &str) -> Option<ExportTarget> {
    match dir_name.trim().to_ascii_lowercase().as_str() {
        "macos-arm64" => Some(ExportTarget::MacosArm64),
        "macos-x64" => Some(ExportTarget::MacosX64),
        "windows-x64" => Some(ExportTarget::WindowsX64),
        "linux-x64" => Some(ExportTarget::LinuxX64),
        "web" => Some(ExportTarget::Web),
        _ => None,
    }
}

fn guess_target_from_file(path: &Path) -> Option<ExportTarget> {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if ext.eq_ignore_ascii_case("wasm") {
            return Some(ExportTarget::Web);
        }
        if ext.eq_ignore_ascii_case("exe") {
            return Some(ExportTarget::WindowsX64);
        }
    }
    for anc in path.ancestors().skip(1).take(3) {
        if let Some(name) = anc.file_name().and_then(|n| n.to_str()) {
            if let Some(t) = guess_target_from_dir_name(name) {
                return Some(t);
            }
        }
    }
    None
}

fn verify_single_binary(
    label: String,
    target: Option<ExportTarget>,
    bin_path: PathBuf,
) -> Result<TemplateVerifyEntry> {
    if !bin_path.is_file() {
        return Ok(TemplateVerifyEntry {
            label,
            target,
            path: bin_path.clone(),
            status: TemplateVerifyStatus::MissingBinary(bin_path),
        });
    }
    let canon = bin_path.canonicalize().unwrap_or(bin_path);
    let stamp = extract_runtime_stamp_from_file(&canon)
        .with_context(|| format!("扫描运行时模板指纹失败: {}", canon.display()))?;
    let status = match stamp {
        Some(s) if s.matches(EXPECTED_RUNTIME_VER, EXPECTED_RUNTIME_SRC_HASH) => {
            TemplateVerifyStatus::Matched(s)
        }
        Some(s) => TemplateVerifyStatus::Stale(s),
        None => TemplateVerifyStatus::MissingStamp,
    };
    Ok(TemplateVerifyEntry {
        label,
        target,
        path: canon,
        status,
    })
}

fn locate_binary_in_platform_dir(
    dir: &Path,
    known_target: Option<ExportTarget>,
) -> Option<(Option<ExportTarget>, PathBuf)> {
    if let Some(t) = known_target {
        return Some((Some(t), dir.join(t.runtime_binary_name())));
    }
    for (t, rel) in [
        (ExportTarget::Web, "pkg/saki_web_runtime_bg.wasm"),
        (ExportTarget::WindowsX64, "saki_runtime.exe"),
        (ExportTarget::host_default(), "saki_runtime"),
    ] {
        let cand = dir.join(rel);
        if cand.is_file() {
            return Some((Some(t), cand));
        }
    }
    None
}

pub fn verify_template_path(path: &Path) -> Result<TemplateVerifyReport> {
    if !path.exists() {
        return Err(anyhow!("指定的模板路径不存在: {}", path.display()));
    }

    if path.is_file() {
        let target = guess_target_from_file(path);
        let label = target
            .map(|t| t.dir_name().to_string())
            .or_else(|| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| path.display().to_string());
        let entry = verify_single_binary(label, target, path.to_path_buf())?;
        return Ok(TemplateVerifyReport {
            entries: vec![entry],
        });
    }

    if path.is_dir() {
        let dir_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let known_target = guess_target_from_dir_name(dir_name);
        if let Some((resolved_target, bin_path)) = locate_binary_in_platform_dir(path, known_target) {
            let label = resolved_target
                .map(|t| t.dir_name().to_string())
                .unwrap_or_else(|| dir_name.to_string());
            let entry = verify_single_binary(label, resolved_target, bin_path)?;
            return Ok(TemplateVerifyReport {
                entries: vec![entry],
            });
        }

        // 否则按总模板目录（如 runtime_templates/）扫描所有平台子目录
        let mut subdirs: Vec<PathBuf> = fs::read_dir(path)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && !p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or_default()
                        .starts_with('.')
            })
            .collect();
        subdirs.sort();

        let mut entries = Vec::new();
        for sub in subdirs {
            let sub_name = sub
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            let sub_target = guess_target_from_dir_name(&sub_name);
            let (resolved_target, bin_path) =
                match locate_binary_in_platform_dir(&sub, sub_target) {
                    Some(found) => found,
                    None => (sub_target, sub.join("saki_runtime")),
                };
            entries.push(verify_single_binary(sub_name, resolved_target, bin_path)?);
        }

        if entries.is_empty() {
            return Err(anyhow!(
                "目录中未发现任何运行时模板子目录: {}",
                path.display()
            ));
        }
        return Ok(TemplateVerifyReport { entries });
    }

    Err(anyhow!("无法识别的模板路径类型: {}", path.display()))
}

pub fn format_verify_template_report(report: &TemplateVerifyReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "[verify-template] 当前 saki_cli 期望指纹: {}\n",
        expected_runtime_fingerprint_summary()
    ));
    let mut matched = 0usize;
    let mut failed = 0usize;
    for entry in &report.entries {
        match &entry.status {
            TemplateVerifyStatus::Matched(stamp) => {
                matched += 1;
                out.push_str(&format!(
                    "  [OK]            {:<12} {} ({})\n",
                    entry.label,
                    entry.path.display(),
                    stamp.summary()
                ));
            }
            TemplateVerifyStatus::Stale(stamp) => {
                failed += 1;
                out.push_str(&format!(
                    "  [STALE]         {:<12} {} ({})\n",
                    entry.label,
                    entry.path.display(),
                    stamp.summary()
                ));
                if let Some(t) = entry.target {
                    out.push_str(&format!(
                        "                  建议重编: {}\n",
                        rebuild_template_hint(t)
                    ));
                }
            }
            TemplateVerifyStatus::MissingStamp => {
                failed += 1;
                out.push_str(&format!(
                    "  [MISSING-STAMP] {:<12} {} (<无构建指纹 / 旧版本>)\n",
                    entry.label,
                    entry.path.display()
                ));
                if let Some(t) = entry.target {
                    out.push_str(&format!(
                        "                  建议重编: {}\n",
                        rebuild_template_hint(t)
                    ));
                }
            }
            TemplateVerifyStatus::MissingBinary(missing) => {
                failed += 1;
                out.push_str(&format!(
                    "  [MISSING-BIN]   {:<12} {} (未找到模板可执行文件)\n",
                    entry.label,
                    missing.display()
                ));
                if let Some(t) = entry.target {
                    out.push_str(&format!(
                        "                  建议重编: {}\n",
                        rebuild_template_hint(t)
                    ));
                }
            }
        }
    }
    out.push_str(&format!(
        "[verify-template] 校验完成：匹配 {matched} 项，异常 {failed} 项。\n"
    ));
    out
}

fn is_video_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(ext.as_str(), "webm" | "mp4" | "mkv" | "mov" | "avi" | "m4v")
}

/// 判断目录名（小写或原始大小写）是否属于构建产物、工具或非运行时目录（供 `export` 与 `lint` 共享）。
pub(crate) fn is_non_runtime_top_dir(dir_name: &str) -> bool {
    let lower = dir_name.to_ascii_lowercase();
    lower.ends_with(".app")
        || matches!(
            lower.as_str(),
            "saves"
                | "ui_src"
                | "ui_generated"
                | "build"
                | "cache"
                | "python-packages"
                | "steamworks"
                | ".git"
                | "dist"
                | "target"
                | "release"
                | "node_modules"
                | "backup"
                | "backups"
                | "archive"
                | "archives"
                | "tmp"
                | "temp"
                | "docs"
                | "drafts"
                | "engine"
                | "runtime_templates"
                | "launcher_ui_baked"
                | "windows"
                | "macos"
                | "linux"
                | "web"
                | "android"
                | "ios"
                | "lib"
                | "test"
                | "tools"
        )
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

fn should_skip_game_dir_entry(rel: &str, path: &Path, is_extra_root: bool) -> bool {
    let first_seg = rel.split('/').next().unwrap_or("");
    let first_lower = first_seg.to_ascii_lowercase();
    if is_non_runtime_top_dir(&first_lower) {
        return true;
    }
    if rel.eq_ignore_ascii_case("saki_launcher.json") {
        return true;
    }
    if path.is_dir() {
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().ends_with(".app"))
            || path.join("launcher_ui_baked").is_dir()
        {
            return true;
        }
    }
    if is_extra_root && matches!(first_lower.as_str(), "codes" | "ui_baked") {
        return true;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(
        ext.as_str(),
        "rpy" | "sks" | "sakibc" | "save" | "rpyc" | "pyc" | "pyo" | "bak" | "tmp" | "sakipak" | "rpa"
    ) {
        return true;
    }
    if is_extra_root && matches!(ext.as_str(), "js" | "html" | "css") {
        return true;
    }
    false
}

fn should_skip_for_internal_extra_prefixes(
    rel: &str,
    path: &Path,
    internal_extra_prefixes: &[String],
) -> bool {
    for prefix in internal_extra_prefixes {
        if let Some(sub_rel) = strip_prefix_dir_ignore_ascii_case(rel, prefix) {
            if should_skip_game_dir_entry(sub_rel, path, true) {
                return true;
            }
        }
    }
    false
}

fn walk_collect_export_files(
    root: &Path,
    dir: &Path,
    is_extra_root: bool,
    internal_extra_prefixes: &[String],
    out: &mut Vec<(String, PathBuf)>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Ok(rel_p) = path.strip_prefix(root) else {
            continue;
        };
        let rel = rel_p.to_string_lossy().replace('\\', "/");
        if should_skip_game_dir_entry(&rel, &path, is_extra_root)
            || (!is_extra_root
                && should_skip_for_internal_extra_prefixes(&rel, &path, internal_extra_prefixes))
        {
            continue;
        }
        if path.is_dir() {
            walk_collect_export_files(root, &path, is_extra_root, internal_extra_prefixes, out);
        } else if path.is_file() {
            out.push((rel, path));
        }
    }
}

struct CollectedExportAssets {
    ordered_files: Vec<(String, PathBuf)>,
    bundled_virtual_roots: Vec<String>,
}

fn lexical_normalize_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn push_unique_virtual_root(out: &mut Vec<String>, rel: &Path) {
    let raw = rel.to_string_lossy().replace('\\', "/");
    if let Ok(norm) = normalize_asset_path(&raw) {
        if !norm.is_empty() && !out.iter().any(|existing| existing == &norm) {
            out.push(norm);
        }
    }
}

fn push_unique_virtual_root_ignore_ascii_case(out: &mut Vec<String>, raw: &str) {
    if let Ok(norm) = normalize_asset_path(raw) {
        if !norm.is_empty()
            && !out
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&norm))
        {
            out.push(norm);
        }
    }
}

fn collect_export_assets(meta: &ProjectMeta) -> CollectedExportAssets {
    // 按优先级收集全部源文件（项目自身 game/ 优先于外部 extra_asset_roots）
    let mut ordered_files: Vec<(String, PathBuf)> = Vec::new();
    let mut bundled_virtual_roots: Vec<String> = Vec::new();
    let mut internal_extra_prefixes: Vec<String> = Vec::new();

    let game_dir_lex = lexical_normalize_path(&meta.game_dir);
    let game_dir_canon = fs::canonicalize(&meta.game_dir).ok();

    let mut seen_canons: HashSet<PathBuf> = HashSet::new();
    if let Some(ref canon) = game_dir_canon {
        seen_canons.insert(canon.clone());
    }
    let mut external_roots: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();

    // 第一阶段：先区分位于 game_dir 内部与外部的 extra_asset_roots，
    // 使内部 extra_asset_roots 在遍历 game_dir 时同样应用统一的 extra_root 垃圾过滤规则。
    for extra in &meta.extra_asset_roots {
        if !extra.is_dir() {
            continue;
        }
        let extra_lex = lexical_normalize_path(extra);
        let extra_canon = fs::canonicalize(extra).ok();

        // 1. 先以词法规范化路径检查是否位于 game_dir 内部（不解引用末级 symlink，防止 symlink 型 Assets 双份打包）
        if let Ok(rel_lex) = extra_lex.strip_prefix(&game_dir_lex) {
            if !rel_lex.as_os_str().is_empty() {
                push_unique_virtual_root(&mut bundled_virtual_roots, rel_lex);
                push_unique_virtual_root(&mut internal_extra_prefixes, rel_lex);
            }
            if let Some(canon) = extra_canon {
                seen_canons.insert(canon);
            }
            continue;
        }

        // 2. 再以 canonical 路径兜底检查是否位于 game_dir 内部
        if let (Some(g_canon), Some(e_canon)) = (&game_dir_canon, &extra_canon) {
            if let Ok(rel_canon) = e_canon.strip_prefix(g_canon) {
                if !rel_canon.as_os_str().is_empty() {
                    push_unique_virtual_root(&mut bundled_virtual_roots, rel_canon);
                    push_unique_virtual_root(&mut internal_extra_prefixes, rel_canon);
                }
                seen_canons.insert(e_canon.clone());
                continue;
            }
        }

        external_roots.push((extra.clone(), extra_canon));
    }

    // 遍历主 game_dir（对其中的内部 extra_asset_roots 子树统一套用 extra_root 过滤）
    walk_collect_export_files(
        &meta.game_dir,
        &meta.game_dir,
        false,
        &internal_extra_prefixes,
        &mut ordered_files,
    );

    // 第二阶段：遍历外部 extra_asset_roots，并同步其展平后的逻辑虚拟根，保证导出后与开发期路径解析一致
    let mut external_canons: Vec<PathBuf> = Vec::new();
    for (extra, extra_canon) in external_roots {
        if let Some(ref e_canon) = extra_canon {
            if seen_canons.contains(e_canon) {
                continue;
            }
            let mut nested_rel: Option<PathBuf> = None;
            for prev_ext in &external_canons {
                if let Ok(rel_sub) = e_canon.strip_prefix(prev_ext) {
                    if !rel_sub.as_os_str().is_empty() {
                        nested_rel = Some(rel_sub.to_path_buf());
                        break;
                    }
                }
            }
            if let Some(rel_sub) = nested_rel {
                push_unique_virtual_root(&mut bundled_virtual_roots, &rel_sub);
                seen_canons.insert(e_canon.clone());
                continue;
            }
            seen_canons.insert(e_canon.clone());
            external_canons.push(e_canon.clone());
        }

        let mut ext_files: Vec<(String, PathBuf)> = Vec::new();
        walk_collect_export_files(&extra, &extra, true, &[], &mut ext_files);

        // 若外部根内含 `Assets/`/`assets/` 子目录被打包至包根，或外部根自身名为 `Assets`/`assets` 被展平至包根，
        // 在 `bundled_virtual_roots` 中登记对应 `Assets`/`assets` 前缀，使独立包内 `LocalAssetStore` / `MemoryAssetStore`
        // 同时兼容带前缀与无前缀（`strip_assets_root_prefix`）逻辑路径。
        let mut saw_assets_top_dir: Option<String> = None;
        for (rel, _) in &ext_files {
            if let Some((first, _)) = rel.split_once('/') {
                if first.eq_ignore_ascii_case("assets") {
                    saw_assets_top_dir = Some(first.to_string());
                    break;
                }
            }
        }
        if let Some(assets_dir_name) = saw_assets_top_dir {
            push_unique_virtual_root_ignore_ascii_case(&mut bundled_virtual_roots, &assets_dir_name);
        } else if let Some(dir_name) = extra.file_name().and_then(|n| n.to_str()) {
            if dir_name.eq_ignore_ascii_case("assets") && !ext_files.is_empty() {
                push_unique_virtual_root_ignore_ascii_case(&mut bundled_virtual_roots, dir_name);
            }
        }

        ordered_files.extend(ext_files);
    }

    CollectedExportAssets {
        ordered_files,
        bundled_virtual_roots,
    }
}

fn assemble_game_payload(
    project_dir: &Path,
    meta: &ProjectMeta,
    resources_dir: &Path,
    pack_sakipak: bool,
    bytecode_bytes: &[u8],
) -> Result<(usize, usize, Option<SakipakStats>)> {
    let collected = collect_export_assets(meta);
    let ordered_files = collected.ordered_files;
    let standalone_pj = ProjectJson {
        name: Some(meta.name.clone()),
        display_name: Some(meta.display_name.clone()),
        extra_asset_roots: collected.bundled_virtual_roots,
        engine: Some("saki_engine2".into()),
        start_label: meta.start_label.clone(),
        legacy_saki1_names: meta.legacy_saki1_names.clone(),
        legacy_app_ids: meta.legacy_app_ids.clone(),
    };
    let pj_bytes = serde_json::to_vec_pretty(&standalone_pj)?;

    // 确保打包产物内包含项目窗口图标 `icon.png`（即使图标位于项目根目录或共享资产父目录）
    let has_icon_png = ordered_files
        .iter()
        .any(|(rel, _)| rel.eq_ignore_ascii_case("icon.png"));
    let fallback_icon_png = if !has_icon_png {
        icon_embed::load_project_icon_png(project_dir, meta, Some(256)).ok().flatten()
    } else {
        None
    };

    let media_dir = resources_dir.join("media");
    let mut seen_media = HashSet::<String>::new();
    let mut video_count = 0usize;

    if pack_sakipak {
        let pak_path = resources_dir.join("game.sakipak");
        let mut writer = SakipakWriter::create(&pak_path, SakipakOptions::default())?;
        writer.add_bytes("project.json", &pj_bytes)?;
        writer.add_bytes(COMPILED_SCRIPTS_ASSET_PATH, bytecode_bytes)?;
        if let Some(icon_bytes) = &fallback_icon_png {
            writer.add_bytes("icon.png", icon_bytes)?;
        }

        for (rel, full) in ordered_files {
            let norm = normalize_asset_path(&rel)?;
            if norm.is_empty() || norm == "project.json" || norm == COMPILED_SCRIPTS_ASSET_PATH {
                continue;
            }
            if is_video_extension(&full) {
                if seen_media.insert(norm.clone()) {
                    let dst = media_dir.join(&norm);
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::copy(&full, &dst)?;
                    video_count += 1;
                }
            } else {
                writer.add_file(&norm, &full)?;
            }
        }
        let stats = writer.finish()?;
        Ok((stats.file_count, video_count, Some(stats)))
    } else {
        let game_out = resources_dir.join("game");
        fs::create_dir_all(&game_out)?;
        fs::write(game_out.join("project.json"), &pj_bytes)?;
        fs::write(game_out.join(COMPILED_SCRIPTS_ASSET_PATH), bytecode_bytes)?;
        let mut seen_loose = HashSet::<String>::new();
        seen_loose.insert("project.json".into());
        seen_loose.insert(COMPILED_SCRIPTS_ASSET_PATH.into());
        let mut copied = 2usize;
        if let Some(icon_bytes) = &fallback_icon_png {
            fs::write(game_out.join("icon.png"), icon_bytes)?;
            seen_loose.insert("icon.png".into());
            copied += 1;
        }

        for (rel, full) in ordered_files {
            let norm = normalize_asset_path(&rel)?;
            if norm.is_empty() {
                continue;
            }
            if is_video_extension(&full) {
                if seen_media.insert(norm.clone()) {
                    let dst = media_dir.join(&norm);
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::copy(&full, &dst)?;
                    video_count += 1;
                }
            } else if seen_loose.insert(norm.clone()) {
                let dst = game_out.join(&norm);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&full, &dst)?;
                copied += 1;
            }
        }
        Ok((copied, video_count, None))
    }
}

fn assemble_web_payload(
    project_dir: &Path,
    meta: &ProjectMeta,
    out_web_dir: &Path,
    bytecode_bytes: &[u8],
) -> Result<(usize, usize, Option<SakipakStats>)> {
    let collected = collect_export_assets(meta);
    let ordered_files = collected.ordered_files;
    let standalone_pj = ProjectJson {
        name: Some(meta.name.clone()),
        display_name: Some(meta.display_name.clone()),
        extra_asset_roots: collected.bundled_virtual_roots,
        engine: Some("saki_engine2".into()),
        start_label: meta.start_label.clone(),
        legacy_saki1_names: meta.legacy_saki1_names.clone(),
        legacy_app_ids: meta.legacy_app_ids.clone(),
    };
    let pj_bytes = serde_json::to_vec_pretty(&standalone_pj)?;

    let mut sources: Vec<WebAssetSource> = Vec::with_capacity(ordered_files.len() + 2);
    sources.push(WebAssetSource::InMemory {
        logical_path: "project.json".into(),
        bytes: pj_bytes,
    });
    sources.push(WebAssetSource::InMemory {
        logical_path: COMPILED_SCRIPTS_ASSET_PATH.into(),
        bytes: bytecode_bytes.to_vec(),
    });
    for (rel, full) in ordered_files {
        let norm = normalize_asset_path(&rel)?;
        if norm.is_empty() || norm == "project.json" || norm == COMPILED_SCRIPTS_ASSET_PATH {
            continue;
        }
        sources.push(WebAssetSource::DiskFile {
            logical_path: norm,
            disk_path: full,
        });
    }

    let opts = WebPackOptions {
        game_name: meta.name.clone(),
        display_name: meta.display_name.clone(),
        cache_dir: Some(project_dir.join(".saki_cache/web_transcode")),
        ..Default::default()
    };
    let manifest = pack_web_assets(sources, out_web_dir, &opts)?;
    println!("[export]     {}", format_web_pack_summary(&manifest));

    let stats = SakipakStats {
        file_count: manifest.stats.file_count,
        raw_bytes: manifest.stats.raw_bytes,
        stored_bytes: manifest.total_chunk_bytes,
        pak_size: manifest.total_chunk_bytes,
    };
    Ok((manifest.stats.file_count, manifest.videos.len(), Some(stats)))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for ent in fs::read_dir(src)? {
        let ent = ent?;
        let name = ent.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let sp = ent.path();
        let dp = dst.join(&name);
        if sp.is_dir() {
            copy_dir_recursive(&sp, &dp)?;
        } else if sp.is_file() {
            fs::copy(&sp, &dp)?;
        }
    }
    Ok(())
}

fn finalize_web_dist(
    project_dir: &Path,
    meta: &ProjectMeta,
    dist_dir: &Path,
    template_dir: &Path,
) -> Result<()> {
    if !template_dir.is_dir() {
        return Err(anyhow!(
            "Web 运行时模板目录不存在: {}",
            template_dir.display()
        ));
    }
    copy_dir_recursive(template_dir, dist_dir)?;

    let has_favicon = match icon_embed::load_project_icon_png(project_dir, meta, Some(256)) {
        Ok(Some(png_bytes)) => {
            fs::write(dist_dir.join("favicon.png"), png_bytes)?;
            println!("[export]     已写入 Web 项目图标: favicon.png");
            true
        }
        _ => false,
    };

    let index_path = dist_dir.join("index.html");
    if index_path.is_file() {
        if let Ok(html) = fs::read_to_string(&index_path) {
            let escaped = xml_escape(&meta.display_name);
            let mut patched =
                html.replace("<title>SakiEngine2 Web</title>", &format!("<title>{escaped}</title>"));
            if has_favicon && !patched.contains("rel=\"icon\"") {
                let tag = format!(
                    "<title>{escaped}</title>\n  <link rel=\"icon\" type=\"image/png\" href=\"./favicon.png\" />"
                );
                patched = patched.replacen(&format!("<title>{escaped}</title>"), &tag, 1);
            }
            let _ = fs::write(&index_path, patched);
        }
    }
    Ok(())
}

fn export_executable_id(meta: &ProjectMeta) -> String {
    sanitize_filename(&meta.name)
}

fn finalize_macos_bundle(
    project_dir: &Path,
    meta: &ProjectMeta,
    app_dir: &Path,
    runtime_bin: &Path,
    template_dir: Option<&Path>,
) -> Result<()> {
    let macos_dir = app_dir.join("Contents/MacOS");
    let res_dir = app_dir.join("Contents/Resources");
    let frameworks_dir = app_dir.join("Contents/Frameworks");
    let exec_name = export_executable_id(meta);
    let dst_bin = macos_dir.join(&exec_name);
    fs::copy(runtime_bin, &dst_bin)?;
    set_executable(&dst_bin)?;

    // 若模板目录附带额外 dylib，一并拷入 Contents/Frameworks
    if let Some(tdir) = template_dir {
        if let Ok(rd) = fs::read_dir(tdir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.extension().and_then(|e| e.to_str()) == Some("dylib") {
                    fs::create_dir_all(&frameworks_dir)?;
                    if let Some(fname) = p.file_name() {
                        let _ = fs::copy(&p, frameworks_dir.join(fname));
                    }
                }
            }
        }
    }

    // macOS 宿主上执行 otool -L 非系统动态库收集与 @loader_path 改写校验
    #[cfg(target_os = "macos")]
    {
        collect_and_fix_macos_dylibs(&dst_bin, &frameworks_dir)?;
    }

    // 图标准备（优先项目 .icns，次选把项目 icon-macos.png/icon.png 转为 .icns，兜底引擎默认图标）
    let icon_dst = res_dir.join("icon.icns");
    let has_icon = prepare_macos_icon(project_dir, meta, &icon_dst);

    let bundle_id_prefix = option_env!("SAKI_BRAND_BUNDLE_ID")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("com.aimessoft.sakiengine2");
    let bundle_id = format!(
        "{bundle_id_prefix}.game.{}",
        sanitize_bundle_id_component(&meta.name)
    );
    let icon_entry = if has_icon {
        "  <key>CFBundleIconFile</key>\n  <string>icon.icns</string>\n"
    } else {
        ""
    };
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>zh_CN</string>
  <key>CFBundleDisplayName</key>
  <string>{display}</string>
  <key>CFBundleExecutable</key>
  <string>{exec_name}</string>
{icon_entry}  <key>CFBundleIdentifier</key>
  <string>{bundle_id}</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>{display}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>1.0.0</string>
  <key>CFBundleVersion</key>
  <string>1</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
"#,
        display = xml_escape(&meta.display_name),
        exec_name = xml_escape(&exec_name),
        icon_entry = icon_entry,
        bundle_id = bundle_id,
    );
    fs::write(app_dir.join("Contents/Info.plist"), plist)?;

    #[cfg(target_os = "macos")]
    {
        let status = Command::new("codesign")
            .args(["--force", "--deep", "--sign", "-"])
            .arg(app_dir)
            .status();
        match status {
            Ok(st) if st.success() => {
                println!("[export]     已完成 macOS ad-hoc codesign 签名。");
            }
            Ok(st) => {
                eprintln!("[export]     警告: codesign 返回状态 {st}（可能为非 Mach-O 测试占位二进制）");
            }
            Err(e) => {
                eprintln!("[export]     警告: 无法调用 codesign: {e}");
            }
        }
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn collect_and_fix_macos_dylibs(binary_path: &Path, frameworks_dir: &Path) -> Result<()> {
    let mut visited = HashSet::<PathBuf>::new();
    let mut queue = vec![binary_path.to_path_buf()];

    while let Some(target_bin) = queue.pop() {
        let out = match Command::new("otool").args(["-L"]).arg(&target_bin).output() {
            Ok(o) if o.status.success() => o,
            _ => continue,
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines().skip(1) {
            let trimmed = line.trim();
            let dep = trimmed.split(" (").next().unwrap_or("").trim();
            if dep.is_empty()
                || dep.starts_with("/System/")
                || dep.starts_with("/usr/lib/")
                || dep.starts_with("@loader_path")
                || dep.starts_with("@executable_path")
                || dep.starts_with("@rpath")
            {
                continue;
            }
            let dep_path = PathBuf::from(dep);
            if !dep_path.is_file() {
                continue;
            }
            let Some(fname) = dep_path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            fs::create_dir_all(frameworks_dir)?;
            let bundled = frameworks_dir.join(fname);
            if !bundled.exists() {
                fs::copy(&dep_path, &bundled)?;
                let _ = Command::new("chmod").args(["u+w"]).arg(&bundled).status();
                let _ = Command::new("install_name_tool")
                    .args(["-id", &format!("@loader_path/{fname}")])
                    .arg(&bundled)
                    .status();
            }
            let new_ref = if target_bin == binary_path {
                format!("@loader_path/../Frameworks/{fname}")
            } else {
                format!("@loader_path/{fname}")
            };
            let _ = Command::new("install_name_tool")
                .args(["-change", dep, &new_ref])
                .arg(&target_bin)
                .status();
            if visited.insert(bundled.clone()) {
                queue.push(bundled);
            }
        }
    }
    Ok(())
}

fn prepare_macos_icon(project_dir: &Path, meta: &ProjectMeta, dst_icns: &Path) -> bool {
    // 1. 优先复用项目已有的 icon.icns（包含项目根、game/、extra_asset_roots 及其父目录）
    if let Some(icns) = icon_embed::find_project_icns(project_dir, meta) {
        if fs::copy(&icns, dst_icns).is_ok() {
            println!("[export]     已应用项目 macOS 图标: {}", icns.display());
            return true;
        }
    }

    // 2. 次选由项目 icon-macos.png / icon.png 合成 .icns（macOS 用 sips+iconutil，其余平台及回退用纯 Rust ICNS 编码）
    if let Some(src_img) = icon_embed::find_macos_icon_image(project_dir, meta) {
        #[cfg(target_os = "macos")]
        {
            let iconset = std::env::temp_dir().join(format!(
                "saki_export_icon_{}.iconset",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&iconset);
            if fs::create_dir_all(&iconset).is_ok() {
                let mut ok = true;
                for (sz, name) in [
                    (16, "icon_16x16.png"),
                    (32, "icon_16x16@2x.png"),
                    (32, "icon_32x32.png"),
                    (64, "icon_32x32@2x.png"),
                    (128, "icon_128x128.png"),
                    (256, "icon_128x128@2x.png"),
                    (256, "icon_256x256.png"),
                    (512, "icon_256x256@2x.png"),
                    (512, "icon_512x512.png"),
                ] {
                    let st = Command::new("sips")
                        .args([
                            "-z",
                            &sz.to_string(),
                            &sz.to_string(),
                            &src_img.to_string_lossy(),
                            "--out",
                            &iconset.join(name).to_string_lossy(),
                        ])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                    if !matches!(st, Ok(s) if s.success()) {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    let st = Command::new("iconutil")
                        .args([
                            "-c",
                            "icns",
                            &iconset.to_string_lossy(),
                            "-o",
                            &dst_icns.to_string_lossy(),
                        ])
                        .status();
                    let _ = fs::remove_dir_all(&iconset);
                    if matches!(st, Ok(s) if s.success()) && dst_icns.is_file() {
                        println!("[export]     已由项目图标合成 macOS icon.icns: {}", src_img.display());
                        return true;
                    }
                }
                let _ = fs::remove_dir_all(&iconset);
            }
        }
        if let Ok(icns_bytes) = icon_embed::encode_image_to_icns(&src_img) {
            if fs::write(dst_icns, icns_bytes).is_ok() {
                println!("[export]     已通过纯 Rust 合成 macOS icon.icns: {}", src_img.display());
                return true;
            }
        }
    }

    // 3. 兜底使用引擎自带图标
    if let Ok(exe) = env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let bundle_icon = exe_dir.join("../Resources/icon.icns");
            if bundle_icon.is_file() && fs::copy(&bundle_icon, dst_icns).is_ok() {
                return true;
            }
        }
    }
    false
}

fn finalize_folder_dist(
    project_dir: &Path,
    meta: &ProjectMeta,
    target: ExportTarget,
    dist_dir: &Path,
    runtime_bin: &Path,
    template_dir: Option<&Path>,
) -> Result<()> {
    let exec_id = export_executable_id(meta);
    let bin_filename = match target {
        ExportTarget::WindowsX64 => format!("{exec_id}.exe"),
        _ => exec_id.clone(),
    };
    let dst_bin = dist_dir.join(&bin_filename);
    fs::copy(runtime_bin, &dst_bin)?;
    set_executable(&dst_bin)?;

    match target {
        ExportTarget::WindowsX64 => {
            match icon_embed::embed_project_icon_into_exe(project_dir, meta, &dst_bin) {
                Ok(true) => {
                    println!("[export]     已向 {bin_filename} 嵌入项目 Windows PE 图标 (.rsrc)。");
                }
                Ok(false) => {}
                Err(e) => {
                    eprintln!("[export]     警告: 嵌入 Windows PE 图标失败（不影响运行）: {e}");
                }
            }
        }
        ExportTarget::LinuxX64 => {
            let has_icon = match icon_embed::load_project_icon_png(project_dir, meta, Some(512)) {
                Ok(Some(png_bytes)) => {
                    fs::write(dist_dir.join("icon.png"), png_bytes)?;
                    println!("[export]     已写入 Linux 项目图标: icon.png");
                    true
                }
                _ => false,
            };
            let icon_line = if has_icon { "Icon=icon.png\n" } else { "" };
            let desktop = format!(
                "[Desktop Entry]\nType=Application\nName={display}\nExec=./{bin}\n{icon_line}Terminal=false\nCategories=Game;\nStartupWMClass={wm_class}\n",
                display = meta.display_name,
                bin = bin_filename,
                icon_line = icon_line,
                wm_class = exec_id,
            );
            let desktop_path = dist_dir.join(format!("{exec_id}.desktop"));
            fs::write(&desktop_path, desktop)?;
            set_executable(&desktop_path)?;
        }
        _ => {}
    }

    // 同步拷贝模板目录里的配套运行库（如 Windows .dll / Linux .so*）
    if let Some(tdir) = template_dir {
        if let Ok(rd) = fs::read_dir(tdir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if !p.is_file() || p == runtime_bin {
                    continue;
                }
                let name = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                let copy_dep = match target {
                    ExportTarget::WindowsX64 => name.to_ascii_lowercase().ends_with(".dll"),
                    ExportTarget::LinuxX64 => name.contains(".so"),
                    _ => false,
                };
                if copy_dep {
                    let _ = fs::copy(&p, dist_dir.join(name));
                }
            }
        }
    }
    Ok(())
}

fn set_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_mode(perms.mode() | 0o755);
        fs::set_permissions(path, perms)?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn sanitize_filename(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect();
    let trimmed = s.trim().trim_matches('.');
    if trimmed.is_empty() {
        "SakiGame".into()
    } else {
        trimmed.into()
    }
}

fn sanitize_bundle_id_component(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "app".into()
    } else {
        trimmed.into()
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use saki_assets::{AssetStore, LocalSaveStorage};
    use saki_renderer::SakiRenderer;
    use saki_ui_compiler::{
        BakedSkinSpec, CompiledNode, CompiledScreen, NodeBinding, NodeVisualStyle, UiManifest,
        write_manifest_to_dir,
    };
    use saki_ui_native::{CustomUiData, NativeUiRuntime};
    use saki_vm::{GameVm, GraphicsBackendChoice};

    #[test]
    fn cli_export_e2e_packs_sakipak_and_boots_standalone_without_ui_src() {
        let base = std::env::temp_dir().join(format!(
            "saki_cli_export_e2e_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("DemoProj");
        let extra = base.join("SharedAssets");
        let out = base.join("Dist");
        fs::create_dir_all(proj.join("game/codes")).unwrap();
        fs::create_dir_all(proj.join("game/saves")).unwrap();
        fs::create_dir_all(proj.join("game/ui_baked/skins")).unwrap();
        fs::create_dir_all(proj.join("ui_src")).unwrap();
        fs::create_dir_all(extra.join("assets/images/bg")).unwrap();
        fs::create_dir_all(extra.join("assets/videos")).unwrap();

        // 项目元数据引用 extra_asset_roots
        fs::write(
            proj.join("project.json"),
            r#"{
  "name": "DemoNovel",
  "display_name": "测试作品",
  "engine": "saki_engine2",
  "start_label": "start",
  "extra_asset_roots": ["../SharedAssets"]
}"#,
        )
        .unwrap();
        fs::write(
            proj.join("game/codes/main.rpy"),
            "label start:\n    scene bg room\n    \"独立包第一句对白\"\n    return\n",
        )
        .unwrap();
        // 开发期私密存档（导出时必须过滤掉）
        fs::write(proj.join("game/saves/dev_secret.save"), b"DEV_SAVE").unwrap();
        fs::write(proj.join("ui_src/screens.saki.html"), "<section data-saki-screen=\"main_menu\"></section>").unwrap();

        // 写一张 8x8 PNG 背景与一张 UI 皮肤
        let mut bg_png = Vec::new();
        image::RgbaImage::from_pixel(8, 8, image::Rgba([30, 60, 120, 255]))
            .write_to(&mut std::io::Cursor::new(&mut bg_png), image::ImageFormat::Png)
            .unwrap();
        fs::write(extra.join("assets/images/bg/room.png"), &bg_png).unwrap();
        fs::write(extra.join("assets/videos/op.webm"), b"FAKE_WEBM_STREAM").unwrap();
        fs::write(proj.join("game/ui_baked/skins/panel.png"), &bg_png).unwrap();

        let manifest = UiManifest {
            version: 1,
            canvas: [1280, 720],
            source_hash: "export_test_hash".into(),
            baked_with_chrome: true,
            fonts: vec![],
            screens: vec![
                CompiledScreen {
                    id: "main_menu".into(),
                    source_file: "screens.saki.html".into(),
                    nodes: vec![CompiledNode {
                        id: "p1".into(),
                        tag: "div".into(),
                        classes: vec![],
                        rect: [40.0, 40.0, 200.0, 60.0],
                        style: NodeVisualStyle::default(),
                        static_text: Some("测试作品".into()),
                        image_src: None,
                        baked_skin: Some(BakedSkinSpec {
                            normal_png: "skins/panel.png".into(),
                            ..Default::default()
                        }),
                        binding: NodeBinding::default(),
                        children: vec![],
                    }],
                },
                CompiledScreen {
                    id: "dialogue".into(),
                    source_file: "screens.saki.html".into(),
                    nodes: vec![CompiledNode {
                        id: "dlg".into(),
                        tag: "div".into(),
                        classes: vec![],
                        rect: [100.0, 520.0, 1080.0, 160.0],
                        style: NodeVisualStyle::default(),
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            bind: Some("dialogue.text".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    }],
                },
            ],
        };
        write_manifest_to_dir(&proj.join("game/ui_baked"), &manifest).unwrap();

        let dummy_rt = base.join("dummy_runtime");
        fs::write(&dummy_rt, b"#!/bin/sh\necho ok\n").unwrap();

        let rep = export_project(&ExportOptions {
            project_dir: proj.clone(),
            target: ExportTarget::MacosArm64,
            out_dir: out.clone(),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(dummy_rt),
            allow_stale_template: true,
        })
        .unwrap();

        assert_eq!(rep.script_count, 1);
        assert!(rep.packed_files >= 4);
        assert_eq!(rep.video_files, 1);
        assert!(rep.pak_stats.is_some());
        assert!(rep.artifact_path.join("Contents/Info.plist").is_file());
        let plist_text = fs::read_to_string(rep.artifact_path.join("Contents/Info.plist")).unwrap();
        assert!(plist_text.contains("<string>DemoProj</string>"));
        assert!(rep.artifact_path.join("Contents/MacOS/DemoProj").is_file());
        assert!(!rep.artifact_path.join("Contents/MacOS/saki_runtime").exists());
        assert!(rep.resources_dir.join("game.sakipak").is_file());
        assert!(
            rep.resources_dir
                .join("media/assets/videos/op.webm")
                .is_file()
        );

        // 彻底删除源工程与共享目录，验证独立产物 100% 脱离原工作区仍可运行！
        fs::remove_dir_all(&proj).unwrap();
        fs::remove_dir_all(&extra).unwrap();

        let saves = base.join("UserSaves");
        let storage = Box::new(LocalSaveStorage::new(saves).unwrap());
        let mut vm = GameVm::load_standalone(rep.resources_dir.clone(), storage).unwrap();
        assert_eq!(vm.project_meta.display_name, "测试作品");
        assert!(vm.assets.exists(COMPILED_SCRIPTS_ASSET_PATH));
        assert!(vm.assets.exists(&format!("ui_baked/{UI_MANIFEST_COMPACT_FILE}")));
        assert!(!vm.assets.exists("codes/main.rpy"));
        assert!(
            !vm.assets.list_files().iter().any(|f| f.ends_with(".rpy")),
            "发布包中不应包含任何明文 .rpy 剧本文件"
        );
        assert!(!vm.assets.exists("saves/dev_secret.save"));
        assert!(!vm.assets.exists("ui_src/screens.saki.html"));
        assert!(
            vm.assets
                .resolve_disk_path("assets/videos/op.webm")
                .is_some(),
            "大视频应可直接从 media/ 磁盘路径流式解析"
        );

        let mut ui = NativeUiRuntime::load_from_store(vm.assets.as_ref(), "ui_baked").unwrap();
        ui.attach_asset_store(Arc::clone(&vm.assets) as Arc<dyn saki_assets::AssetStore>);

        vm.start_new_game();
        for _ in 0..20 {
            vm.tick(0.1);
        }
        assert_eq!(vm.ui.dialogue.text, "独立包第一句对白");

        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .unwrap();
        let frame = ui.build_frame(0.016, (1280, 720), &vm.ui, &CustomUiData::default(), &mut renderer);
        let png = renderer
            .render_offscreen_png(
                320,
                180,
                Some(&vm.scene),
                Some(vm.assets.as_ref()),
                &frame.draw_commands,
            )
            .unwrap();
        assert!(png.len() > 200);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cli_export_web_e2e_transcodes_and_boots_from_memory_store() {
        let base = std::env::temp_dir().join(format!(
            "saki_cli_export_web_e2e_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("WebDemo");
        let out = base.join("Dist");
        let fake_tpl = base.join("fake_web_tpl");
        fs::create_dir_all(proj.join("game/codes")).unwrap();
        fs::create_dir_all(proj.join("game/ui_baked/skins")).unwrap();
        fs::create_dir_all(proj.join("game/assets/images/bg")).unwrap();
        fs::create_dir_all(proj.join("game/assets/videos")).unwrap();
        fs::create_dir_all(fake_tpl.join("pkg")).unwrap();
        fs::create_dir_all(fake_tpl.join("liberika")).unwrap();

        fs::write(
            proj.join("project.json"),
            r#"{"name":"WebDemo","display_name":"网页演示","engine":"saki_engine2","start_label":"start"}"#,
        )
        .unwrap();
        fs::write(
            proj.join("game/codes/main.rpy"),
            "label start:\n    scene bg sky\n    \"Web 分块包首句对白\"\n    return\n",
        )
        .unwrap();

        let mut img = image::RgbaImage::new(64, 64);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgba([(x * 4) as u8, (y * 4) as u8, 180, 255]);
        }
        let mut png_bytes = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        fs::write(proj.join("game/assets/images/bg/sky.png"), &png_bytes).unwrap();
        fs::write(proj.join("game/assets/videos/op.webm"), b"WEBM_BYTES").unwrap();

        let manifest = UiManifest {
            version: 1,
            canvas: [1280, 720],
            source_hash: "web_test_hash".into(),
            baked_with_chrome: true,
            fonts: vec![],
            screens: vec![
                CompiledScreen {
                    id: "main_menu".into(),
                    source_file: "screens.saki.html".into(),
                    nodes: vec![],
                },
                CompiledScreen {
                    id: "dialogue".into(),
                    source_file: "screens.saki.html".into(),
                    nodes: vec![],
                },
            ],
        };
        write_manifest_to_dir(&proj.join("game/ui_baked"), &manifest).unwrap();

        fs::write(fake_tpl.join("index.html"), "<title>SakiEngine2 Web</title>").unwrap();
        fs::write(fake_tpl.join("saki_web.js"), "// web shell").unwrap();
        fs::write(fake_tpl.join("pkg/saki_web_runtime_bg.wasm"), b"\0asm").unwrap();
        fs::write(fake_tpl.join("liberika/index.js"), "// liberika").unwrap();

        let rep = export_project(&ExportOptions {
            project_dir: proj.clone(),
            target: ExportTarget::Web,
            out_dir: out.clone(),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_tpl.clone()),
            allow_stale_template: true,
        })
        .unwrap();

        assert!(rep.artifact_path.join("index.html").is_file());
        assert!(
            fs::read_to_string(rep.artifact_path.join("index.html"))
                .unwrap()
                .contains("<title>网页演示</title>")
        );
        assert!(rep.artifact_path.join("pkg/saki_web_runtime_bg.wasm").is_file());
        assert!(rep.artifact_path.join("liberika/index.js").is_file());
        assert!(rep.artifact_path.join("web_manifest.json").is_file());
        assert!(rep.artifact_path.join("media/assets/videos/op.webm").is_file());

        // 用 MemoryAssetStore + GameVm::load_from_store 验证分块包 100% 可直接启动运行
        let wm: saki_web_packer::WebManifest = serde_json::from_slice(
            &fs::read(rep.artifact_path.join("web_manifest.json")).unwrap(),
        )
        .unwrap();
        let mut mem_store = saki_assets::MemoryAssetStore::new();
        for ch in &wm.chunks {
            mem_store
                .add_sakipak_chunk(fs::read(rep.artifact_path.join(&ch.file)).unwrap())
                .unwrap();
        }
        for v in &wm.videos {
            mem_store
                .register_media_uri(&v.logical_path, v.url.clone())
                .unwrap();
        }
        assert!(
            mem_store.exists(&format!("ui_baked/{UI_MANIFEST_COMPACT_FILE}")),
            "Web 分块包必须包含紧凑二进制 UI 清单 ui_baked/ui_manifest.sakiui"
        );
        let mut vm = GameVm::load_from_store(
            Arc::new(mem_store),
            Box::new(saki_assets::MemorySaveStorage::default()),
            saki_audio::AudioEngine::new_software(48_000),
        )
        .unwrap();
        assert_eq!(vm.project_meta.display_name, "网页演示");
        assert!(vm.assets.resolve_disk_path("assets/videos/op.webm").is_some());
        vm.start_new_game();
        for _ in 0..20 {
            vm.tick(0.1);
        }
        assert_eq!(vm.ui.dialogue.text, "Web 分块包首句对白");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cli_export_uses_project_id_and_icon_for_windows_linux_and_web() {
        let base = std::env::temp_dir().join(format!(
            "saki_cli_export_id_icon_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("StarShip01");
        let out = base.join("Dist");
        let fake_web_tpl = base.join("fake_web_tpl");
        fs::create_dir_all(proj.join("game/codes")).unwrap();
        fs::create_dir_all(proj.join("game/ui_baked")).unwrap();
        fs::create_dir_all(fake_web_tpl.join("pkg")).unwrap();

        fs::write(
            proj.join("project.json"),
            r#"{"name":"StarShip01","display_name":"星舰一号","engine":"saki_engine2","start_label":"start"}"#,
        )
        .unwrap();
        fs::write(
            proj.join("game/codes/main.rpy"),
            "label start:\n    \"hi\"\n    return\n",
        )
        .unwrap();
        let manifest = UiManifest {
            version: 1,
            canvas: [1280, 720],
            source_hash: "id_icon_hash".into(),
            baked_with_chrome: true,
            fonts: vec![],
            screens: vec![],
        };
        write_manifest_to_dir(&proj.join("game/ui_baked"), &manifest).unwrap();

        // 放置项目根图标 icon.png（验证根目录图标也能同步打入 game.sakipak 及各平台产物）
        let mut icon = image::RgbaImage::new(64, 64);
        for (x, y, px) in icon.enumerate_pixels_mut() {
            *px = image::Rgba([(x * 4) as u8, (y * 4) as u8, 200, 255]);
        }
        icon.save(proj.join("icon.png")).unwrap();

        // 构造最小合法 PE64 假模板用于测试 Windows 图标嵌入
        let fake_win = base.join("fake_win.exe");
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
        fs::write(&fake_win, &pe).unwrap();

        let rep_win = export_project(&ExportOptions {
            project_dir: proj.clone(),
            target: ExportTarget::WindowsX64,
            out_dir: out.clone(),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_win),
            allow_stale_template: true,
        })
        .unwrap();
        let win_exe = rep_win.artifact_path.join("StarShip01.exe");
        assert!(win_exe.is_file());
        assert!(!rep_win.artifact_path.join("saki_runtime.exe").exists());
        let patched_pe = fs::read(&win_exe).unwrap();
        assert!(patched_pe.len() > pe.len(), "Windows exe 应已嵌入 .rsrc 图标节");
        assert_eq!(u16::from_le_bytes([patched_pe[0x86], patched_pe[0x87]]), 2);

        // Linux 导出：可执行文件名为项目 ID + icon.png + StarShip01.desktop
        let fake_linux = base.join("fake_linux");
        fs::write(&fake_linux, b"\x7fELF").unwrap();
        let rep_linux = export_project(&ExportOptions {
            project_dir: proj.clone(),
            target: ExportTarget::LinuxX64,
            out_dir: out.clone(),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_linux),
            allow_stale_template: true,
        })
        .unwrap();
        assert!(rep_linux.artifact_path.join("StarShip01").is_file());
        assert!(!rep_linux.artifact_path.join("saki_runtime").exists());
        assert!(rep_linux.artifact_path.join("icon.png").is_file());
        let desktop = fs::read_to_string(rep_linux.artifact_path.join("StarShip01.desktop")).unwrap();
        assert!(desktop.contains("Exec=./StarShip01"));
        assert!(desktop.contains("Icon=icon.png"));
        assert!(desktop.contains("StartupWMClass=StarShip01"));

        // Web 导出：favicon.png + index.html <link rel="icon">
        fs::write(fake_web_tpl.join("index.html"), "<head><title>SakiEngine2 Web</title></head>").unwrap();
        fs::write(fake_web_tpl.join("pkg/saki_web_runtime_bg.wasm"), b"\0asm").unwrap();
        let rep_web = export_project(&ExportOptions {
            project_dir: proj.clone(),
            target: ExportTarget::Web,
            out_dir: out.clone(),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_web_tpl),
            allow_stale_template: true,
        })
        .unwrap();
        assert!(rep_web.artifact_path.join("favicon.png").is_file());
        let html = fs::read_to_string(rep_web.artifact_path.join("index.html")).unwrap();
        assert!(html.contains("rel=\"icon\""));
        assert!(html.contains("./favicon.png"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cli_export_sks_project_strips_raw_sks_and_boots_standalone() {
        let base = std::env::temp_dir().join(format!("saki_cli_sks_export_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("SksDemo");
        let out = base.join("out");
        let fake_rt = base.join("fake_runtime");
        fs::create_dir_all(proj.join("GameScript/configs")).unwrap();
        fs::create_dir_all(proj.join("GameScript/labels")).unwrap();
        fs::create_dir_all(proj.join("ui_baked")).unwrap();
        fs::create_dir_all(proj.join("Assets/images/backgrounds")).unwrap();
        fs::write(&fake_rt, b"FAKE_RUNTIME").unwrap();

        fs::write(
            proj.join("GameScript/configs/characters.sks"),
            "yk : \"/zhs 有纪/ /en Yuki/\" : yuki at center\n",
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/configs/poses.sks"),
            "center: scale=0.8 xcenter=0.5 ycenter=1.0 anchor=bottomCenter\n",
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/labels/start.sks"),
            "label start\nscene #112233\nyk \"/zhs 欢迎来到 SakiEngine2！/ /en Welcome to SakiEngine2!/\"\nreturn\n",
        )
        .unwrap();
        write_manifest_to_dir(
            &proj.join("ui_baked"),
            &UiManifest {
                version: 1,
                canvas: [1280, 720],
                source_hash: "test".into(),
                baked_with_chrome: false,
                fonts: vec![],
                screens: vec![],
            },
        )
        .unwrap();

        let rep = export_project(&ExportOptions {
            project_dir: proj.clone(),
            target: ExportTarget::host_default(),
            out_dir: out.clone(),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_rt),
            allow_stale_template: true,
        })
        .expect("export SKS project");
        assert_eq!(rep.script_count, 3, "应预编译全部 3 个 .sks 文件");

        let saves = base.join("saves");
        let mut vm = saki_vm::GameVm::load_standalone(
            rep.resources_dir.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("boot standalone SKS sakipak");
        assert!(vm.assets.exists(COMPILED_SCRIPTS_ASSET_PATH));
        assert!(vm.assets.exists(&format!("ui_baked/{UI_MANIFEST_COMPACT_FILE}")));
        assert!(
            !vm.assets
                .list_files()
                .iter()
                .any(|f| f.to_ascii_lowercase().ends_with(".sks")),
            "发布包中不应残留任何明文 .sks 脚本源码"
        );
        vm.start_new_game();
        assert_eq!(vm.ui.dialogue.speaker, "有纪");
        assert_eq!(vm.ui.dialogue.full_text, "欢迎来到 SakiEngine2！");
        vm.dispatch(saki_vm::UiCommand::SetScriptLanguage("en".into()), None);
        assert_eq!(vm.ui.dialogue.speaker, "Yuki");
        assert_eq!(vm.ui.dialogue.full_text, "Welcome to SakiEngine2!");

        let _ = fs::remove_dir_all(&base);
    }

    fn make_test_png_bytes(rgba: [u8; 4]) -> Vec<u8> {
        let mut buf = Vec::new();
        image::RgbaImage::from_pixel(8, 8, image::Rgba(rgba))
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        buf
    }

    #[test]
    fn cli_export_sks_assets_deduplicates_pack_loose_and_web_modes() {
        let base = std::env::temp_dir().join(format!(
            "saki_cli_sks_dedup_all_modes_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("SksSingleCopy");
        let fake_rt = base.join("fake_runtime");
        let fake_web_tpl = base.join("fake_web_tpl");
        fs::create_dir_all(proj.join("GameScript/labels")).unwrap();
        fs::create_dir_all(proj.join("ui_baked")).unwrap();
        fs::create_dir_all(proj.join("Assets/images/backgrounds")).unwrap();
        fs::create_dir_all(proj.join("Assets/videos")).unwrap();
        fs::create_dir_all(fake_web_tpl.join("pkg")).unwrap();
        fs::write(&fake_rt, b"FAKE_RUNTIME").unwrap();
        fs::write(fake_web_tpl.join("index.html"), "<title>SakiEngine2 Web</title>").unwrap();
        fs::write(fake_web_tpl.join("pkg/saki_web_runtime_bg.wasm"), b"\0asm").unwrap();

        fs::write(
            proj.join("project.json"),
            r#"{"name":"SksSingleCopy","display_name":"单份打包测试","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/labels/start.sks"),
            "label start\n\"Hello SKS\"\nreturn\n",
        )
        .unwrap();
        write_manifest_to_dir(
            &proj.join("ui_baked"),
            &UiManifest {
                version: 1,
                canvas: [1280, 720],
                source_hash: "dedup_test".into(),
                baked_with_chrome: false,
                fonts: vec![],
                screens: vec![],
            },
        )
        .unwrap();

        let bg_png = make_test_png_bytes([40, 80, 160, 255]);
        let logo_png = make_test_png_bytes([220, 180, 60, 255]);
        fs::write(proj.join("Assets/images/backgrounds/room.png"), &bg_png).unwrap();
        fs::write(proj.join("Assets/images/studio_logo.png"), &logo_png).unwrap();
        fs::write(proj.join("Assets/videos/op.webm"), b"SINGLE_OP_WEBM").unwrap();

        // 1. --pack 模式：game.sakipak 与 media/ 均只有 1 份，且 3 种路径写法全命中
        let out_pack = base.join("out_pack");
        let rep_pack = export_project(&ExportOptions {
            project_dir: proj.clone(),
            target: ExportTarget::host_default(),
            out_dir: out_pack,
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_rt.clone()),
            allow_stale_template: true,
        })
        .expect("pack export");
        assert_eq!(rep_pack.video_files, 1, "--pack 模式下视频只能复制 1 份");
        assert!(rep_pack.resources_dir.join("media/Assets/videos/op.webm").is_file());
        assert!(!rep_pack.resources_dir.join("media/videos/op.webm").exists());

        let pak = saki_assets::SakipakArchive::open(&rep_pack.resources_dir.join("game.sakipak"))
            .unwrap();
        assert!(pak.entries.contains_key("Assets/images/backgrounds/room.png"));
        assert!(
            !pak.entries.contains_key("images/backgrounds/room.png"),
            "game.sakipak 中不应重复打包无前缀的 images/backgrounds/room.png"
        );
        assert!(pak.entries.contains_key("Assets/images/studio_logo.png"));
        assert!(!pak.entries.contains_key("images/studio_logo.png"));

        let vm_pack = GameVm::load_standalone(
            rep_pack.resources_dir.clone(),
            Box::new(LocalSaveStorage::new(base.join("saves_pack")).unwrap()),
        )
        .expect("boot standalone pack");
        for q in [
            "Assets/images/backgrounds/room.png",
            "images/backgrounds/room.png",
            "assets/images/backgrounds/room.png",
        ] {
            assert!(vm_pack.assets.exists(q), "pack exists({q})");
            assert_eq!(vm_pack.assets.read_bytes(q).unwrap(), bg_png);
            assert_eq!(vm_pack.assets.byte_len(q), Some(bg_png.len() as u64));
        }
        let expected_pack_video =
            fs::canonicalize(rep_pack.resources_dir.join("media/Assets/videos/op.webm")).unwrap();
        for q in [
            "Assets/videos/op.webm",
            "videos/op.webm",
            "assets/videos/op.webm",
        ] {
            assert!(vm_pack.assets.exists(q), "pack video exists({q})");
            assert_eq!(vm_pack.assets.read_bytes(q).unwrap(), b"SINGLE_OP_WEBM");
            assert_eq!(vm_pack.assets.byte_len(q), Some(14));
            let resolved = vm_pack.assets.resolve_disk_path(q).unwrap();
            assert_eq!(fs::canonicalize(resolved).unwrap(), expected_pack_video);
        }
        let pack_files = vm_pack.assets.list_files();
        assert!(pack_files.contains(&"Assets/images/backgrounds/room.png".to_string()));
        assert!(pack_files.contains(&"images/backgrounds/room.png".to_string()));

        // 2. --loose 模式：game/ 与 media/ 均只有 1 份，standalone 加载正常
        let out_loose = base.join("out_loose");
        let rep_loose = export_project(&ExportOptions {
            project_dir: proj.clone(),
            target: ExportTarget::host_default(),
            out_dir: out_loose,
            pack_sakipak: false,
            no_bake: true,
            runtime_override: Some(fake_rt),
            allow_stale_template: true,
        })
        .expect("loose export");
        assert_eq!(rep_loose.video_files, 1, "--loose 模式下视频只能复制 1 份");
        assert!(rep_loose.resources_dir.join("game/Assets/images/backgrounds/room.png").is_file());
        assert!(!rep_loose.resources_dir.join("game/images/backgrounds/room.png").exists());
        assert!(rep_loose.resources_dir.join("media/Assets/videos/op.webm").is_file());
        assert!(!rep_loose.resources_dir.join("media/videos/op.webm").exists());

        let vm_loose = GameVm::load_standalone(
            rep_loose.resources_dir.clone(),
            Box::new(LocalSaveStorage::new(base.join("saves_loose")).unwrap()),
        )
        .expect("boot standalone loose");
        let expected_loose_bg =
            fs::canonicalize(rep_loose.resources_dir.join("game/Assets/images/backgrounds/room.png"))
                .unwrap();
        for q in [
            "Assets/images/backgrounds/room.png",
            "images/backgrounds/room.png",
            "assets/images/backgrounds/room.png",
        ] {
            assert!(vm_loose.assets.exists(q), "loose exists({q})");
            assert_eq!(vm_loose.assets.read_bytes(q).unwrap(), bg_png);
            assert_eq!(vm_loose.assets.byte_len(q), Some(bg_png.len() as u64));
            let resolved = vm_loose.assets.resolve_disk_path(q).unwrap();
            assert_eq!(fs::canonicalize(resolved).unwrap(), expected_loose_bg);
        }
        let loose_files = vm_loose.assets.list_files();
        assert!(loose_files.contains(&"Assets/images/backgrounds/room.png".to_string()));
        assert!(loose_files.contains(&"images/backgrounds/room.png".to_string()));

        // 3. Web 模式：分块包与 media/ 均只有 1 份，MemoryAssetStore 3 种路径写法全命中且 splash_logo 正常匹配
        let out_web = base.join("out_web");
        let rep_web = export_project(&ExportOptions {
            project_dir: proj.clone(),
            target: ExportTarget::Web,
            out_dir: out_web,
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_web_tpl),
            allow_stale_template: true,
        })
        .expect("web export");
        assert_eq!(rep_web.video_files, 1, "Web 模式下视频只能复制 1 份");
        assert!(rep_web.artifact_path.join("media/Assets/videos/op.webm").is_file());
        assert!(!rep_web.artifact_path.join("media/videos/op.webm").exists());

        let wm: saki_web_packer::WebManifest = serde_json::from_slice(
            &fs::read(rep_web.artifact_path.join("web_manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            wm.splash_logo.as_deref(),
            Some("Assets/images/studio_logo.png"),
            "Web 导出应大小写不敏感匹配 Assets/images/studio_logo.png"
        );
        assert_eq!(wm.videos.len(), 1);

        let mut raw_chunk_keys = HashSet::new();
        let mut mem_store = saki_assets::MemoryAssetStore::new();
        for ch in &wm.chunks {
            let chunk_bytes = fs::read(rep_web.artifact_path.join(&ch.file)).unwrap();
            let raw_arc = saki_assets::SakipakMemArchive::from_bytes(chunk_bytes.clone()).unwrap();
            for k in raw_arc.entries.keys() {
                raw_chunk_keys.insert(k.clone());
            }
            mem_store.add_sakipak_chunk(chunk_bytes).unwrap();
        }
        for v in &wm.videos {
            mem_store
                .register_media_uri(&v.logical_path, v.url.clone())
                .unwrap();
        }
        assert!(raw_chunk_keys.contains("Assets/images/backgrounds/room.png"));
        assert!(
            !raw_chunk_keys.contains("images/backgrounds/room.png"),
            "Web 分块包不应重复打包无前缀的 images/backgrounds/room.png"
        );
        assert_eq!(mem_store.virtual_roots(), &["Assets"]);

        for q in [
            "Assets/images/backgrounds/room.png",
            "images/backgrounds/room.png",
            "assets/images/backgrounds/room.png",
        ] {
            assert!(mem_store.exists(q), "web mem exists({q})");
            assert!(!mem_store.read_bytes(q).unwrap().is_empty());
            assert!(mem_store.byte_len(q).unwrap_or(0) > 0);
        }
        for q in [
            "Assets/videos/op.webm",
            "videos/op.webm",
            "assets/videos/op.webm",
        ] {
            assert_eq!(
                mem_store.resolve_disk_path(q),
                Some(PathBuf::from("media/Assets/videos/op.webm"))
            );
        }
        let mem_files = mem_store.list_files();
        assert!(mem_files.contains(&"Assets/images/backgrounds/room.png".to_string()));
        assert!(mem_files.contains(&"images/backgrounds/room.png".to_string()));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cli_export_multiple_custom_internal_extra_roots_no_dup_and_priority() {
        let base = std::env::temp_dir().join(format!(
            "saki_cli_multi_custom_roots_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("MultiPackProj");
        let fake_rt = base.join("fake_runtime");
        fs::create_dir_all(proj.join("GameScript/labels")).unwrap();
        fs::create_dir_all(proj.join("ui_baked")).unwrap();
        fs::create_dir_all(proj.join("PackA/data")).unwrap();
        fs::create_dir_all(proj.join("PackB/data")).unwrap();
        fs::create_dir_all(proj.join("data")).unwrap();
        fs::write(&fake_rt, b"FAKE_RUNTIME").unwrap();

        fs::write(
            proj.join("project.json"),
            r#"{"name":"MultiPackProj","display_name":"多包测试","engine":"saki_engine2","start_label":"start","extra_asset_roots":["PackA","PackB"]}"#,
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/labels/start.sks"),
            "label start\n\"ok\"\nreturn\n",
        )
        .unwrap();
        write_manifest_to_dir(
            &proj.join("ui_baked"),
            &UiManifest {
                version: 1,
                canvas: [1280, 720],
                source_hash: "multi_pack".into(),
                baked_with_chrome: false,
                fonts: vec![],
                screens: vec![],
            },
        )
        .unwrap();

        fs::write(proj.join("data/override.txt"), b"ROOT_WINS").unwrap();
        fs::write(proj.join("PackA/data/override.txt"), b"PACK_A_OVERRIDE").unwrap();
        fs::write(proj.join("PackB/data/override.txt"), b"PACK_B_OVERRIDE").unwrap();
        fs::write(proj.join("PackA/data/ab.txt"), b"PACK_A_WINS").unwrap();
        fs::write(proj.join("PackB/data/ab.txt"), b"PACK_B_LOSES").unwrap();
        fs::write(proj.join("PackB/data/only_b.txt"), b"ONLY_IN_B").unwrap();

        let rep = export_project(&ExportOptions {
            project_dir: proj.clone(),
            target: ExportTarget::host_default(),
            out_dir: base.join("out"),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_rt),
            allow_stale_template: true,
        })
        .expect("export multi pack");

        let pak =
            saki_assets::SakipakArchive::open(&rep.resources_dir.join("game.sakipak")).unwrap();
        assert!(pak.entries.contains_key("data/override.txt"));
        assert!(pak.entries.contains_key("PackA/data/override.txt"));
        assert!(pak.entries.contains_key("PackB/data/override.txt"));
        assert!(pak.entries.contains_key("PackA/data/ab.txt"));
        assert!(pak.entries.contains_key("PackB/data/ab.txt"));
        assert!(pak.entries.contains_key("PackB/data/only_b.txt"));
        assert!(
            !pak.entries.contains_key("data/ab.txt"),
            "PackA 内部资源不应再展平复制一份到 data/ab.txt"
        );
        assert!(
            !pak.entries.contains_key("data/only_b.txt"),
            "PackB 内部资源不应再展平复制一份到 data/only_b.txt"
        );

        let vm = GameVm::load_standalone(
            rep.resources_dir.clone(),
            Box::new(LocalSaveStorage::new(base.join("saves")).unwrap()),
        )
        .expect("boot standalone multi pack");
        // 根目录 > PackA > PackB
        assert_eq!(vm.assets.read_bytes("data/override.txt").unwrap(), b"ROOT_WINS");
        assert_eq!(vm.assets.read_bytes("PackA/data/override.txt").unwrap(), b"PACK_A_OVERRIDE");
        assert_eq!(vm.assets.read_bytes("PackB/data/override.txt").unwrap(), b"PACK_B_OVERRIDE");
        assert_eq!(vm.assets.read_bytes("data/ab.txt").unwrap(), b"PACK_A_WINS");
        assert_eq!(vm.assets.read_bytes("data/only_b.txt").unwrap(), b"ONLY_IN_B");

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn cli_export_symlink_internal_assets_does_not_duplicate() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "saki_cli_symlink_assets_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("SymlinkProj");
        let external_assets = base.join("ExternalAssetsTarget");
        let fake_rt = base.join("fake_runtime");
        fs::create_dir_all(proj.join("GameScript/labels")).unwrap();
        fs::create_dir_all(proj.join("ui_baked")).unwrap();
        fs::create_dir_all(external_assets.join("images")).unwrap();
        fs::create_dir_all(external_assets.join("videos")).unwrap();
        fs::write(&fake_rt, b"FAKE_RUNTIME").unwrap();

        symlink(&external_assets, proj.join("Assets")).unwrap();

        fs::write(
            proj.join("project.json"),
            r#"{"name":"SymlinkProj","display_name":"软链测试","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/labels/start.sks"),
            "label start\n\"symlink ok\"\nreturn\n",
        )
        .unwrap();
        write_manifest_to_dir(
            &proj.join("ui_baked"),
            &UiManifest {
                version: 1,
                canvas: [1280, 720],
                source_hash: "symlink_test".into(),
                baked_with_chrome: false,
                fonts: vec![],
                screens: vec![],
            },
        )
        .unwrap();
        let img = make_test_png_bytes([10, 200, 100, 255]);
        fs::write(external_assets.join("images/hero.png"), &img).unwrap();
        fs::write(external_assets.join("videos/pv.webm"), b"SYMLINK_WEBM").unwrap();

        let rep = export_project(&ExportOptions {
            project_dir: proj.clone(),
            target: ExportTarget::host_default(),
            out_dir: base.join("out"),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_rt),
            allow_stale_template: true,
        })
        .expect("export symlink project");

        assert_eq!(rep.video_files, 1, "软链型 Assets 下的视频只能复制 1 份");
        assert!(rep.resources_dir.join("media/Assets/videos/pv.webm").is_file());
        assert!(!rep.resources_dir.join("media/videos/pv.webm").exists());

        let pak =
            saki_assets::SakipakArchive::open(&rep.resources_dir.join("game.sakipak")).unwrap();
        assert!(pak.entries.contains_key("Assets/images/hero.png"));
        assert!(
            !pak.entries.contains_key("images/hero.png"),
            "软链型内部 Assets 不应重复打包无前缀副本"
        );

        let vm = GameVm::load_standalone(
            rep.resources_dir.clone(),
            Box::new(LocalSaveStorage::new(base.join("saves")).unwrap()),
        )
        .expect("boot standalone symlink");
        for q in ["Assets/images/hero.png", "images/hero.png", "assets/images/hero.png"] {
            assert_eq!(vm.assets.read_bytes(q).unwrap(), img);
        }
        let expected_symlink_video =
            fs::canonicalize(rep.resources_dir.join("media/Assets/videos/pv.webm")).unwrap();
        for q in ["Assets/videos/pv.webm", "videos/pv.webm", "assets/videos/pv.webm"] {
            let resolved = vm.assets.resolve_disk_path(q).unwrap();
            assert_eq!(fs::canonicalize(resolved).unwrap(), expected_symlink_video);
        }

        let _ = fs::remove_dir_all(&base);
    }

    fn create_minimal_fingerprint_test_project(base: &Path) -> PathBuf {
        let proj = base.join("FpProj");
        fs::create_dir_all(proj.join("GameScript/labels")).unwrap();
        fs::create_dir_all(proj.join("ui_baked")).unwrap();
        fs::write(
            proj.join("project.json"),
            r#"{"name":"FpProj","display_name":"指纹测试","engine":"saki_engine2","start_label":"start"}"#,
        )
        .unwrap();
        fs::write(
            proj.join("GameScript/labels/start.sks"),
            "label start\n\"hello\"\nreturn\n",
        )
        .unwrap();
        write_manifest_to_dir(
            &proj.join("ui_baked"),
            &UiManifest {
                version: 1,
                canvas: [1280, 720],
                source_hash: "fp_test".into(),
                baked_with_chrome: false,
                fonts: vec![],
                screens: vec![],
            },
        )
        .unwrap();
        proj
    }

    fn make_stamped_dummy_binary(ver: &str, src: &str, git: &str) -> Vec<u8> {
        let mut bytes = b"FAKE_RUNTIME_HEADER\x00\xff".to_vec();
        bytes.extend_from_slice(
            saki_assets::build_fingerprint::format_runtime_stamp(ver, src, git).as_bytes(),
        );
        bytes.extend_from_slice(b"\x00TAIL");
        bytes
    }

    #[test]
    fn cli_export_accepts_matching_fingerprint_template_by_default() {
        let base = std::env::temp_dir().join(format!(
            "saki_cli_fp_match_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = create_minimal_fingerprint_test_project(&base);

        // 1. 桌面伪二进制：嵌入当前 ver + src（即使 git 不同也应匹配）
        let fake_rt = base.join("matched_runtime");
        fs::write(
            &fake_rt,
            make_stamped_dummy_binary(EXPECTED_RUNTIME_VER, EXPECTED_RUNTIME_SRC_HASH, "othergit1234"),
        )
        .unwrap();
        let rep = export_project(&ExportOptions {
            project_dir: proj.clone(),
            target: ExportTarget::LinuxX64,
            out_dir: base.join("out_linux"),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_rt),
            allow_stale_template: false,
        })
        .expect("matching fingerprint should succeed with default allow_stale_template=false");
        assert!(rep.artifact_path.join("FpProj").is_file());

        // 2. Web 伪模板：嵌入当前指纹到 pkg/saki_web_runtime_bg.wasm，默认导出成功
        let fake_web = base.join("matched_web_tpl");
        fs::create_dir_all(fake_web.join("pkg")).unwrap();
        fs::write(fake_web.join("index.html"), "<title>SakiEngine2 Web</title>").unwrap();
        fs::write(
            fake_web.join("pkg/saki_web_runtime_bg.wasm"),
            make_stamped_dummy_binary(EXPECTED_RUNTIME_VER, EXPECTED_RUNTIME_SRC_HASH, EXPECTED_RUNTIME_GIT_REV),
        )
        .unwrap();
        let rep_web = export_project(&ExportOptions {
            project_dir: proj,
            target: ExportTarget::Web,
            out_dir: base.join("out_web"),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_web),
            allow_stale_template: false,
        })
        .expect("matching web wasm fingerprint should succeed by default");
        assert!(rep_web.artifact_path.join("pkg/saki_web_runtime_bg.wasm").is_file());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cli_export_rejects_tampered_fingerprint_and_allows_with_flag() {
        let base = std::env::temp_dir().join(format!(
            "saki_cli_fp_tampered_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = create_minimal_fingerprint_test_project(&base);

        let stale_src = if EXPECTED_RUNTIME_SRC_HASH == "0000000000000000" {
            "ffffffffffffffff"
        } else {
            "0000000000000000"
        };
        let fake_win = base.join("stale_runtime.exe");
        fs::write(
            &fake_win,
            make_stamped_dummy_binary(EXPECTED_RUNTIME_VER, stale_src, "oldcommit123"),
        )
        .unwrap();

        let err = export_project(&ExportOptions {
            project_dir: proj.clone(),
            target: ExportTarget::WindowsX64,
            out_dir: base.join("out_deny"),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_win.clone()),
            allow_stale_template: false,
        })
        .expect_err("tampered src hash must be rejected by default");
        let msg = format!("{err:#}");
        assert!(msg.contains(EXPECTED_RUNTIME_SRC_HASH), "报错应含当前 saki_cli 指纹: {msg}");
        assert!(msg.contains(stale_src), "报错应含检测到的旧模板指纹: {msg}");
        assert!(
            msg.contains("./scripts/cross_build.sh windows-x64 --runtime-only"),
            "报错应含建议重编命令: {msg}"
        );
        assert!(
            msg.contains("--allow-stale-template"),
            "报错应含显式放行参数提示: {msg}"
        );

        // 显式 allow_stale_template: true 应放行导出
        let rep = export_project(&ExportOptions {
            project_dir: proj,
            target: ExportTarget::WindowsX64,
            out_dir: base.join("out_allow"),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_win),
            allow_stale_template: true,
        })
        .expect("allow_stale_template=true should allow tampered template");
        assert!(rep.artifact_path.join("FpProj.exe").is_file());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cli_export_rejects_legacy_template_without_fingerprint() {
        let base = std::env::temp_dir().join(format!(
            "saki_cli_fp_legacy_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = create_minimal_fingerprint_test_project(&base);

        let legacy_rt = base.join("legacy_saki_runtime");
        fs::write(&legacy_rt, b"\x7fELF_OLD_BINARY_WITHOUT_STAMP").unwrap();

        let err = export_project(&ExportOptions {
            project_dir: proj,
            target: ExportTarget::LinuxX64,
            out_dir: base.join("out_legacy"),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(legacy_rt),
            allow_stale_template: false,
        })
        .expect_err("legacy binary without stamp must be rejected by default");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("<无构建指纹 / 旧版本>"),
            "报错应标明无构建指纹/旧版本: {msg}"
        );
        assert!(
            msg.contains("./scripts/cross_build.sh linux-x64 --runtime-only"),
            "报错应含建议重编命令: {msg}"
        );
        assert!(msg.contains("--allow-stale-template"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn select_runtime_template_prefers_matching_candidate_over_earlier_stale_one() {
        let base = std::env::temp_dir().join(format!(
            "saki_cli_fp_multi_cand_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("old_dir")).unwrap();
        fs::create_dir_all(base.join("new_dir")).unwrap();

        let stale_src = if EXPECTED_RUNTIME_SRC_HASH == "1111111111111111" {
            "2222222222222222"
        } else {
            "1111111111111111"
        };
        let old_bin = base.join("old_dir/saki_runtime");
        let new_bin = base.join("new_dir/saki_runtime");
        fs::write(
            &old_bin,
            make_stamped_dummy_binary(EXPECTED_RUNTIME_VER, stale_src, "oldrev"),
        )
        .unwrap();
        fs::write(
            &new_bin,
            make_stamped_dummy_binary(EXPECTED_RUNTIME_VER, EXPECTED_RUNTIME_SRC_HASH, EXPECTED_RUNTIME_GIT_REV),
        )
        .unwrap();

        let selected = select_runtime_template_from_candidates(
            &[old_bin, new_bin.clone()],
            ExportTarget::MacosArm64,
            false,
        )
        .expect("should skip earlier stale candidate and pick later matching candidate");
        assert_eq!(
            selected.path,
            new_bin.canonicalize().unwrap_or(new_bin),
            "应自动跳过前面的旧模板并命中后面的匹配模板"
        );
        assert!(
            selected
                .stamp
                .as_ref()
                .is_some_and(|s| s.matches(EXPECTED_RUNTIME_VER, EXPECTED_RUNTIME_SRC_HASH))
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn verify_template_path_reports_matched_stale_and_missing_stamp() {
        let base = std::env::temp_dir().join(format!(
            "saki_cli_verify_tpl_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("runtime_templates");
        fs::create_dir_all(root.join("macos-arm64")).unwrap();
        fs::create_dir_all(root.join("windows-x64")).unwrap();
        fs::create_dir_all(root.join("web/pkg")).unwrap();

        let stale_src = if EXPECTED_RUNTIME_SRC_HASH == "aaaaaaaaaaaaaaaa" {
            "bbbbbbbbbbbbbbbb"
        } else {
            "aaaaaaaaaaaaaaaa"
        };
        let mac_bin = root.join("macos-arm64/saki_runtime");
        let win_bin = root.join("windows-x64/saki_runtime.exe");
        let web_wasm = root.join("web/pkg/saki_web_runtime_bg.wasm");
        fs::write(
            &mac_bin,
            make_stamped_dummy_binary(EXPECTED_RUNTIME_VER, EXPECTED_RUNTIME_SRC_HASH, EXPECTED_RUNTIME_GIT_REV),
        )
        .unwrap();
        fs::write(
            &win_bin,
            make_stamped_dummy_binary(EXPECTED_RUNTIME_VER, stale_src, "stale123"),
        )
        .unwrap();
        fs::write(&web_wasm, b"\0asm_without_stamp").unwrap();

        // 单平台匹配目录 -> all_matched == true
        let mac_rep = verify_template_path(&root.join("macos-arm64")).unwrap();
        assert!(mac_rep.all_matched());

        // 单文件过期 -> all_matched == false
        let win_rep = verify_template_path(&win_bin).unwrap();
        assert!(!win_rep.all_matched());
        assert!(matches!(win_rep.entries[0].status, TemplateVerifyStatus::Stale(_)));

        // 总目录含 1 匹配 + 1 过期 + 1 无指纹 -> all_matched == false
        let all_rep = verify_template_path(&root).unwrap();
        assert!(!all_rep.all_matched());
        assert_eq!(all_rep.entries.len(), 3);
        let formatted = format_verify_template_report(&all_rep);
        assert!(formatted.contains("[OK]"));
        assert!(formatted.contains("[STALE]"));
        assert!(formatted.contains("[MISSING-STAMP]"));
        assert!(formatted.contains("./scripts/cross_build.sh windows-x64 --runtime-only"));
        assert!(formatted.contains("./scripts/cross_build.sh web"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn should_skip_engine_templates_app_bundles_and_portable_launchers() {
        let base = std::env::temp_dir().join(format!(
            "saki_cli_skip_engine_dirs_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("engine")).unwrap();
        fs::create_dir_all(base.join("runtime_templates/windows-x64")).unwrap();
        fs::create_dir_all(base.join("launcher_ui_baked")).unwrap();
        fs::create_dir_all(base.join("SakiEngine2.app/Contents/MacOS")).unwrap();
        fs::create_dir_all(base.join("SakiEngine2-Windows/launcher_ui_baked")).unwrap();
        fs::create_dir_all(base.join("Assets/images")).unwrap();
        fs::write(base.join("saki_launcher.json"), "{}").unwrap();
        fs::write(base.join("Assets/images/bg.png"), b"png").unwrap();

        assert!(should_skip_game_dir_entry("engine", &base.join("engine"), false));
        assert!(should_skip_game_dir_entry(
            "runtime_templates",
            &base.join("runtime_templates"),
            false
        ));
        assert!(should_skip_game_dir_entry(
            "launcher_ui_baked",
            &base.join("launcher_ui_baked"),
            false
        ));
        assert!(should_skip_game_dir_entry(
            "SakiEngine2.app",
            &base.join("SakiEngine2.app"),
            false
        ));
        assert!(should_skip_game_dir_entry(
            "SakiEngine2-Windows",
            &base.join("SakiEngine2-Windows"),
            false
        ));
        assert!(should_skip_game_dir_entry(
            "saki_launcher.json",
            &base.join("saki_launcher.json"),
            false
        ));
        assert!(!should_skip_game_dir_entry(
            "Assets/images/bg.png",
            &base.join("Assets/images/bg.png"),
            false
        ));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn bundled_macos_app_and_windows_portable_resolve_all_four_targets_directly() {
        let base = std::env::temp_dir().join(format!(
            "saki_cli_bundled_tpl_resolve_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);

        let stamp_bytes = make_stamped_dummy_binary(
            EXPECTED_RUNTIME_VER,
            EXPECTED_RUNTIME_SRC_HASH,
            EXPECTED_RUNTIME_GIT_REV,
        );
        let proj = base.join("MyGame");
        fs::create_dir_all(&proj).unwrap();

        // 1. 模拟 macOS SakiEngine2.app 目录结构
        let app_macos = base.join("SakiEngine2.app/Contents/MacOS");
        let app_tpl = base.join("SakiEngine2.app/Contents/Resources/runtime_templates");
        fs::create_dir_all(&app_macos).unwrap();
        fs::create_dir_all(app_tpl.join("macos-arm64")).unwrap();
        fs::create_dir_all(app_tpl.join("windows-x64")).unwrap();
        fs::create_dir_all(app_tpl.join("linux-x64")).unwrap();
        fs::create_dir_all(app_tpl.join("web/pkg")).unwrap();
        fs::write(app_tpl.join("macos-arm64/saki_runtime"), &stamp_bytes).unwrap();
        fs::write(app_tpl.join("windows-x64/saki_runtime.exe"), &stamp_bytes).unwrap();
        fs::write(app_tpl.join("linux-x64/saki_runtime"), &stamp_bytes).unwrap();
        fs::write(app_tpl.join("web/pkg/saki_web_runtime_bg.wasm"), &stamp_bytes).unwrap();

        for (target, expected) in [
            (ExportTarget::MacosArm64, app_tpl.join("macos-arm64/saki_runtime")),
            (ExportTarget::WindowsX64, app_tpl.join("windows-x64/saki_runtime.exe")),
            (ExportTarget::LinuxX64, app_tpl.join("linux-x64/saki_runtime")),
            (ExportTarget::Web, app_tpl.join("web/pkg/saki_web_runtime_bg.wasm")),
        ] {
            let cands = collect_runtime_template_candidates_with_context(
                Some(&app_macos),
                Some(&base),
                &proj,
                target,
                ExportTarget::MacosArm64,
            );
            let sel = select_runtime_template_from_candidates(&cands, target, false).unwrap();
            assert_eq!(sel.path, expected.canonicalize().unwrap());
        }

        // 2. 模拟 Windows 便携包 SakiEngine2-Windows（本机同级 saki_runtime.exe + 其余三端内置 runtime_templates/）
        let win_dir = base.join("SakiEngine2-Windows");
        let win_tpl = win_dir.join("runtime_templates");
        fs::create_dir_all(win_tpl.join("macos-arm64")).unwrap();
        fs::create_dir_all(win_tpl.join("linux-x64")).unwrap();
        fs::create_dir_all(win_tpl.join("web/pkg")).unwrap();
        fs::write(win_dir.join("saki_runtime.exe"), &stamp_bytes).unwrap();
        fs::write(win_tpl.join("macos-arm64/saki_runtime"), &stamp_bytes).unwrap();
        fs::write(win_tpl.join("linux-x64/saki_runtime"), &stamp_bytes).unwrap();
        fs::write(win_tpl.join("web/pkg/saki_web_runtime_bg.wasm"), &stamp_bytes).unwrap();

        // 即使外部父目录存在同平台 runtime_templates/windows-x64/，便携包仍应优先命中同级 saki_runtime.exe
        let outer_win = base.join("runtime_templates/windows-x64");
        fs::create_dir_all(&outer_win).unwrap();
        fs::write(outer_win.join("saki_runtime.exe"), &stamp_bytes).unwrap();

        for (target, expected) in [
            (ExportTarget::WindowsX64, win_dir.join("saki_runtime.exe")),
            (ExportTarget::MacosArm64, win_tpl.join("macos-arm64/saki_runtime")),
            (ExportTarget::LinuxX64, win_tpl.join("linux-x64/saki_runtime")),
            (ExportTarget::Web, win_tpl.join("web/pkg/saki_web_runtime_bg.wasm")),
        ] {
            let cands = collect_runtime_template_candidates_with_context(
                Some(&win_dir),
                Some(&base),
                &proj,
                target,
                ExportTarget::WindowsX64,
            );
            let sel = select_runtime_template_from_candidates(&cands, target, false).unwrap();
            assert_eq!(sel.path, expected.canonicalize().unwrap());
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cli_export_unifies_internal_and_external_extra_root_filtering_and_virtual_roots() {
        let base = std::env::temp_dir().join(format!(
            "saki_cli_export_extra_unified_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);

        // 1. 内部 extra_asset_roots（Assets/）下混入 codes/ui_baked/dist/js 等垃圾应与外部一致被过滤，
        //    而项目自身的 ui_baked/ 和 Assets/images/ 正常保留。
        let proj_int = base.join("InternalExtra");
        let fake_rt = base.join("fake_runtime");
        fs::create_dir_all(proj_int.join("GameScript/labels")).unwrap();
        fs::create_dir_all(proj_int.join("ui_baked/skins")).unwrap();
        fs::create_dir_all(proj_int.join("Assets/images/backgrounds")).unwrap();
        fs::create_dir_all(proj_int.join("Assets/codes")).unwrap();
        fs::create_dir_all(proj_int.join("Assets/ui_baked")).unwrap();
        fs::create_dir_all(proj_int.join("Assets/dist")).unwrap();
        fs::create_dir_all(proj_int.join("Assets/web_overlay")).unwrap();
        fs::write(&fake_rt, b"FAKE_RUNTIME").unwrap();
        fs::write(
            proj_int.join("project.json"),
            r#"{"name":"InternalExtra","display_name":"内部过滤","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        fs::write(
            proj_int.join("GameScript/labels/start.sks"),
            "label start\n\"ok\"\nreturn\n",
        )
        .unwrap();
        let bg_png = make_test_png_bytes([10, 40, 90, 255]);
        fs::write(proj_int.join("Assets/images/backgrounds/room.png"), &bg_png).unwrap();
        fs::write(proj_int.join("Assets/codes/legacy.txt"), b"JUNK_CODE").unwrap();
        fs::write(proj_int.join("Assets/ui_baked/stale.png"), &bg_png).unwrap();
        fs::write(proj_int.join("Assets/dist/old_pkg.bin"), b"JUNK_DIST").unwrap();
        fs::write(proj_int.join("Assets/web_overlay/app.js"), b"console.log(1)").unwrap();
        fs::write(proj_int.join("ui_baked/skins/panel.png"), &bg_png).unwrap();
        write_manifest_to_dir(
            &proj_int.join("ui_baked"),
            &UiManifest {
                version: 1,
                canvas: [1280, 720],
                source_hash: "int_extra".into(),
                baked_with_chrome: false,
                fonts: vec![],
                screens: vec![],
            },
        )
        .unwrap();

        let rep_int = export_project(&ExportOptions {
            project_dir: proj_int.clone(),
            target: ExportTarget::host_default(),
            out_dir: base.join("out_int"),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_rt.clone()),
            allow_stale_template: true,
        })
        .expect("export internal extra root");
        let pak_int =
            saki_assets::SakipakArchive::open(&rep_int.resources_dir.join("game.sakipak")).unwrap();
        assert!(pak_int.entries.contains_key("Assets/images/backgrounds/room.png"));
        assert!(pak_int.entries.contains_key("ui_baked/skins/panel.png"));
        assert!(!pak_int.entries.contains_key("Assets/codes/legacy.txt"));
        assert!(!pak_int.entries.contains_key("Assets/ui_baked/stale.png"));
        assert!(!pak_int.entries.contains_key("Assets/dist/old_pkg.bin"));
        assert!(!pak_int.entries.contains_key("Assets/web_overlay/app.js"));

        // 2. 外部 extra_asset_roots（../ExternalLegacy/Assets）+ 同级 GameScript/：
        //    不仅能自动发现并编译同级 GameScript/，且展平至包根后带/不带 Assets/ 前缀均可加载。
        let proj_ext = base.join("ExternalWrapper");
        let ext_repo = base.join("ExternalLegacy");
        fs::create_dir_all(proj_ext.join("game/ui_baked")).unwrap();
        fs::create_dir_all(ext_repo.join("GameScript/labels")).unwrap();
        fs::create_dir_all(ext_repo.join("Assets/images/backgrounds")).unwrap();
        fs::create_dir_all(ext_repo.join("Assets/dist")).unwrap();
        fs::write(
            proj_ext.join("project.json"),
            r#"{"name":"ExternalWrapper","display_name":"外部根测试","start_label":"start","extra_asset_roots":["../ExternalLegacy/Assets"]}"#,
        )
        .unwrap();
        fs::write(
            ext_repo.join("GameScript/labels/start.sks"),
            "label start\nscene sky\n\"来自外部同级 GameScript\"\nreturn\n",
        )
        .unwrap();
        fs::write(ext_repo.join("Assets/images/backgrounds/sky.png"), &bg_png).unwrap();
        fs::write(ext_repo.join("Assets/dist/ignored.png"), &bg_png).unwrap();
        write_manifest_to_dir(
            &proj_ext.join("game/ui_baked"),
            &UiManifest {
                version: 1,
                canvas: [1280, 720],
                source_hash: "ext_extra".into(),
                baked_with_chrome: false,
                fonts: vec![],
                screens: vec![],
            },
        )
        .unwrap();

        let rep_ext = export_project(&ExportOptions {
            project_dir: proj_ext.clone(),
            target: ExportTarget::host_default(),
            out_dir: base.join("out_ext"),
            pack_sakipak: true,
            no_bake: true,
            runtime_override: Some(fake_rt),
            allow_stale_template: true,
        })
        .expect("export external extra root with sibling GameScript");
        assert_eq!(rep_ext.script_count, 1);

        let pak_ext =
            saki_assets::SakipakArchive::open(&rep_ext.resources_dir.join("game.sakipak")).unwrap();
        assert!(!pak_ext.entries.contains_key("dist/ignored.png"));

        let vm_ext = GameVm::load_standalone(
            rep_ext.resources_dir.clone(),
            Box::new(LocalSaveStorage::new(base.join("saves_ext")).unwrap()),
        )
        .expect("boot standalone external extra");
        for q in [
            "images/backgrounds/sky.png",
            "Assets/images/backgrounds/sky.png",
            "assets/images/backgrounds/sky.png",
        ] {
            assert!(
                vm_ext.assets.exists(q),
                "外部 Assets 展平导出后应兼容路径: {q}"
            );
            assert_eq!(vm_ext.assets.read_bytes(q).unwrap(), bg_png);
        }

        let _ = fs::remove_dir_all(&base);
    }
}
