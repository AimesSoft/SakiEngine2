//! SakiEngine `.sks` ⇄ Ren'Py `.rpy` 双向无损优先转换引擎。
//!
//! 设计原则：
//! 1. **AST + 行表侧通道**：先通过 `parse_sks_file` / `parse_rpy_file` 解析为统一 AST，
//!    同时扫描原始文本行表保留空行分组、独立注释与行尾注释（`// ...` ↔ `# ...`）。
//! 2. **元数据保真与显式诊断**：对无法 1:1 映射的扩展属性或 Python/ATL/screen 块，
//!    通过 `# @saki-meta:` / `// @rpy-meta:` 注释元数据保真，并写入 `ConvertDiagnostic`。
//! 3. **多语句块自动展开**：`.rpy -> .sks` 遇到多语句 `menu` 分支或复杂 `if/elif/else` 时，
//!    自动抽取合成 `__menu_<n>_<idx>` / `__if_<n>_*` 标签与汇合点，不丢失执行流。
//! 4. **产出即校验**：每份输出文本生成后自动调用 `parse_script_file` 自校验语法正确性。

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ast::{
    AtlStmt, BinOp, DollarStmt, Expr, ImageSpec, Node, RecognizedConfigStmt, ScriptFile,
    SksSayStmt, Stmt, UnaryOp,
};
use crate::expr::Value;
use crate::locale::{
    DEFAULT_SCRIPT_LANGUAGE, normalize_language_tag, normalize_localized_input_slashes,
    normalize_rich_closing_tags, resolve_localized_text,
};
use crate::parser::{ParseError, parse_rpy_file};
use crate::sks::{
    SksFileKind, detect_sks_file_kind, parse_sks_file, strip_line_comment_outside_quotes,
};
use crate::{ScriptFormat, detect_script_format, parse_script_file};

/// 转换目标脚本格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConvertTarget {
    Sks,
    Rpy,
}

/// 转换选项。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConvertOptions {
    pub target: ConvertTarget,
    /// 可选语言过滤：`None` 或 `Some("all")` 保留多语言标记；具体语种（如 `"zhs"`）抽取对应单语文本。
    pub lang: Option<String>,
    /// 是否保留空行分组与行/尾注释。
    pub preserve_comments: bool,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        Self {
            target: ConvertTarget::Rpy,
            lang: None,
            preserve_comments: true,
        }
    }
}

/// 转换诊断级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConvertSeverity {
    Info,
    Warning,
}

/// 单条转换诊断记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConvertDiagnostic {
    pub file: String,
    pub line: usize,
    pub severity: ConvertSeverity,
    pub message: String,
}

/// 转换输出集合。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConvertOutput {
    /// `(相对输出路径, 转换后源码文本)`
    pub files: Vec<(String, String)>,
    pub diagnostics: Vec<ConvertDiagnostic>,
    pub converted_files: usize,
}

/// 转换错误类型。
#[derive(Debug, Error)]
pub enum ConvertError {
    #[error("剧本解析失败: {0}")]
    Parse(#[from] ParseError),
    #[error("读写文件失败 ({path}): {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{0}")]
    Message(String),
}

type ConvertResult<T> = std::result::Result<T, ConvertError>;

const SAKI_META_PREFIX: &str = "@saki-meta:";
const RPY_META_PREFIX: &str = "@rpy-meta:";

// ==================== 1. 公共转换入口 ====================

/// 将单个剧本文件内容转换为目标格式（`.sks` 或 `.rpy`）。
pub fn convert_script_text(
    rel_path: &str,
    src: &str,
    opts: &ConvertOptions,
) -> ConvertResult<ConvertOutput> {
    let clean_src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let src_fmt = detect_source_format(rel_path, clean_src);
    let mut diagnostics = Vec::new();

    match (src_fmt, opts.target) {
        (ScriptFormat::Sks, ConvertTarget::Sks) | (ScriptFormat::Rpy, ConvertTarget::Rpy) => {
            parse_script_file(rel_path, clean_src)?;
            diagnostics.push(ConvertDiagnostic {
                file: rel_path.to_string(),
                line: 1,
                severity: ConvertSeverity::Info,
                message: "源文件已是目标格式，校验通过并原样保留。".to_string(),
            });
            return Ok(ConvertOutput {
                files: vec![(rel_path.replace('\\', "/"), clean_src.to_string())],
                diagnostics,
                converted_files: 1,
            });
        }
        (ScriptFormat::Sks, ConvertTarget::Rpy) => {
            let out_rel = map_sks_rel_to_rpy(rel_path);
            let ast = parse_sks_file(rel_path, clean_src)?;
            let kind = detect_sks_file_kind(rel_path, clean_src);
            let out_text = match kind {
                SksFileKind::CharactersConfig => {
                    convert_sks_characters_to_rpy(&ast, clean_src, &out_rel, opts, &mut diagnostics)
                }
                SksFileKind::PosesConfig => {
                    convert_sks_poses_to_rpy(&ast, clean_src, &out_rel, opts, &mut diagnostics)
                }
                SksFileKind::AnimationConfig => {
                    convert_sks_animations_to_rpy(&ast, clean_src, &out_rel, opts, &mut diagnostics)
                }
                SksFileKind::GeneralConfig => {
                    convert_sks_configs_to_rpy(&ast, clean_src, &out_rel, opts, &mut diagnostics)
                }
                SksFileKind::Story => {
                    convert_sks_story_to_rpy(&ast, clean_src, &out_rel, opts, &mut diagnostics)
                }
            };
            validate_generated_script(&out_rel, &out_text, &mut diagnostics);
            Ok(ConvertOutput {
                files: vec![(out_rel, out_text)],
                diagnostics,
                converted_files: 1,
            })
        }
        (ScriptFormat::Rpy, ConvertTarget::Sks) => {
            let out_rel = map_rpy_rel_to_sks(rel_path);
            let ast = parse_rpy_file(rel_path, clean_src)?;
            let mut out_files = Vec::new();
            convert_single_rpy_to_sks(
                rel_path,
                &out_rel,
                &ast,
                clean_src,
                opts,
                &mut out_files,
                &mut diagnostics,
            );
            for (p, text) in &out_files {
                validate_generated_script(p, text, &mut diagnostics);
            }
            let converted_files = out_files.len();
            Ok(ConvertOutput {
                files: out_files,
                diagnostics,
                converted_files,
            })
        }
    }
}

/// 仅在内存中执行全工程双向互转（不写入磁盘），供 `--dry-run` 或测试预览使用。
pub fn convert_project_dir_to_memory(
    project_dir: &Path,
    opts: &ConvertOptions,
) -> ConvertResult<ConvertOutput> {
    let source_kind = detect_project_source_format(project_dir)?;
    match (source_kind, opts.target) {
        (ScriptFormat::Sks, ConvertTarget::Rpy) => convert_sks_project_to_rpy(project_dir, opts),
        (ScriptFormat::Rpy, ConvertTarget::Sks) => convert_rpy_project_to_sks(project_dir, opts),
        (ScriptFormat::Sks, ConvertTarget::Sks) | (ScriptFormat::Rpy, ConvertTarget::Rpy) => {
            copy_same_format_project(project_dir, source_kind)
        }
    }
}

/// 执行全工程双向互转，并在 `out_dir` 非空时将所有转换后脚本与 `project.json` 写出到磁盘。
pub fn convert_project_dir(
    project_dir: &Path,
    out_dir: &Path,
    opts: &ConvertOptions,
) -> ConvertResult<ConvertOutput> {
    let output = convert_project_dir_to_memory(project_dir, opts)?;
    if !out_dir.as_os_str().is_empty() {
        write_converted_project(project_dir, out_dir, opts.target, &output)?;
    }
    Ok(output)
}

fn write_converted_project(
    project_dir: &Path,
    out_dir: &Path,
    target: ConvertTarget,
    output: &ConvertOutput,
) -> ConvertResult<()> {
    fs::create_dir_all(out_dir).map_err(|source| ConvertError::Io {
        path: out_dir.display().to_string(),
        source,
    })?;
    for (rel, content) in &output.files {
        let dest = out_dir.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|source| ConvertError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        fs::write(&dest, content).map_err(|source| ConvertError::Io {
            path: dest.display().to_string(),
            source,
        })?;
    }

    let same_dir = project_dir
        .canonicalize()
        .ok()
        .zip(out_dir.canonicalize().ok())
        .is_some_and(|(a, b)| a == b);
    if !same_dir {
        let src_pj = project_dir.join("project.json");
        let dst_pj = out_dir.join("project.json");
        if src_pj.is_file() {
            fs::copy(&src_pj, &dst_pj).map_err(|source| ConvertError::Io {
                path: dst_pj.display().to_string(),
                source,
            })?;
        } else if !dst_pj.exists() {
            let proj_name = project_dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("SakiProject");
            let mut pj = serde_json::json!({
                "name": proj_name,
                "display_name": proj_name,
                "engine": "saki_engine2",
                "start_label": "start"
            });
            if matches!(target, ConvertTarget::Sks) && project_dir.join("Assets").is_dir() {
                pj["extra_asset_roots"] = serde_json::json!(["Assets"]);
            }
            let text = serde_json::to_string_pretty(&pj)
                .map_err(|e| ConvertError::Message(format!("序列化 project.json 失败: {e}")))?;
            fs::write(&dst_pj, text).map_err(|source| ConvertError::Io {
                path: dst_pj.display().to_string(),
                source,
            })?;
        }
    }
    Ok(())
}

// ==================== 2. 工程级扫描与配置成对互转 ====================

fn detect_project_source_format(project_dir: &Path) -> ConvertResult<ScriptFormat> {
    if project_dir.join("GameScript").is_dir() {
        return Ok(ScriptFormat::Sks);
    }
    if project_dir.join("game").is_dir() {
        let mut rpy_files = Vec::new();
        let mut sks_files = Vec::new();
        collect_script_files(&project_dir.join("game"), &mut rpy_files, &mut sks_files);
        if rpy_files.is_empty() && !sks_files.is_empty() {
            return Ok(ScriptFormat::Sks);
        }
        return Ok(ScriptFormat::Rpy);
    }
    let mut rpy_files = Vec::new();
    let mut sks_files = Vec::new();
    collect_script_files(project_dir, &mut rpy_files, &mut sks_files);
    if !sks_files.is_empty() && rpy_files.is_empty() {
        Ok(ScriptFormat::Sks)
    } else if !rpy_files.is_empty() {
        Ok(ScriptFormat::Rpy)
    } else {
        Err(ConvertError::Message(format!(
            "目录中未发现 `.sks` 或 `.rpy` 剧本文件: {}",
            project_dir.display()
        )))
    }
}

fn collect_script_files(dir: &Path, rpy_out: &mut Vec<PathBuf>, sks_out: &mut Vec<PathBuf>) {
    const SKIP_DIRS: &[&str] = &[
        ".git",
        ".saki_cache",
        "target",
        "build",
        "dist",
        "saves",
        "ui_baked",
        "ui_src",
        "ui_generated",
        "web",
        "windows",
        "macos",
        "linux",
        "android",
        "ios",
        "test",
        "tools",
        "python-packages",
        "cache",
        "台本",
    ];
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') || SKIP_DIRS.contains(&name) {
            continue;
        }
        if p.is_dir() {
            collect_script_files(&p, rpy_out, sks_out);
        } else if p.is_file() {
            match detect_script_format(name) {
                Some(ScriptFormat::Rpy) => rpy_out.push(p),
                Some(ScriptFormat::Sks) => sks_out.push(p),
                None => {}
            }
        }
    }
}

fn copy_same_format_project(
    project_dir: &Path,
    fmt: ScriptFormat,
) -> ConvertResult<ConvertOutput> {
    let mut rpy_files = Vec::new();
    let mut sks_files = Vec::new();
    let root = match fmt {
        ScriptFormat::Sks if project_dir.join("GameScript").is_dir() => {
            project_dir.join("GameScript")
        }
        ScriptFormat::Rpy if project_dir.join("game").is_dir() => project_dir.join("game"),
        _ => project_dir.to_path_buf(),
    };
    collect_script_files(&root, &mut rpy_files, &mut sks_files);
    let list = match fmt {
        ScriptFormat::Sks => sks_files,
        ScriptFormat::Rpy => rpy_files,
    };
    let mut files = Vec::new();
    let mut diagnostics = Vec::new();
    for path in list {
        let rel = path
            .strip_prefix(project_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let src = fs::read_to_string(&path).map_err(|source| ConvertError::Io {
            path: path.display().to_string(),
            source,
        })?;
        parse_script_file(&rel, &src)?;
        files.push((rel, src));
    }
    diagnostics.push(ConvertDiagnostic {
        file: project_dir.display().to_string(),
        line: 1,
        severity: ConvertSeverity::Info,
        message: format!("工程已是目标格式，校验通过共 {} 个剧本文件。", files.len()),
    });
    let converted_files = files.len();
    Ok(ConvertOutput {
        files,
        diagnostics,
        converted_files,
    })
}

fn convert_sks_project_to_rpy(
    project_dir: &Path,
    opts: &ConvertOptions,
) -> ConvertResult<ConvertOutput> {
    let gs_dir = if project_dir.join("GameScript").is_dir() {
        project_dir.join("GameScript")
    } else {
        project_dir.to_path_buf()
    };
    let mut rpy_files = Vec::new();
    let mut sks_files = Vec::new();
    collect_script_files(&gs_dir, &mut rpy_files, &mut sks_files);
    if sks_files.is_empty() {
        return Err(ConvertError::Message(format!(
            "未在 {} 中找到 `.sks` 文件",
            gs_dir.display()
        )));
    }

    let mut diagnostics = Vec::new();
    let mut files = Vec::new();
    let mut chars_ast: Vec<(String, ScriptFile)> = Vec::new();
    let mut poses_ast: Vec<(String, ScriptFile)> = Vec::new();
    let mut anims_ast: Vec<(String, ScriptFile)> = Vec::new();
    let mut configs_ast: Vec<(String, ScriptFile)> = Vec::new();
    let mut story_items: Vec<(String, String, ScriptFile)> = Vec::new();

    for path in &sks_files {
        let rel = path
            .strip_prefix(project_dir)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let raw = fs::read_to_string(path).map_err(|source| ConvertError::Io {
            path: path.display().to_string(),
            source,
        })?;
        let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw).to_string();
        let ast = parse_sks_file(&rel, &clean)?;
        match detect_sks_file_kind(&rel, &clean) {
            SksFileKind::CharactersConfig => chars_ast.push((clean, ast)),
            SksFileKind::PosesConfig => poses_ast.push((clean, ast)),
            SksFileKind::AnimationConfig => anims_ast.push((clean, ast)),
            SksFileKind::GeneralConfig => configs_ast.push((clean, ast)),
            SksFileKind::Story => {
                let out_rel = map_sks_rel_to_rpy(&rel);
                story_items.push((out_rel, clean, ast));
            }
        }
    }

    if !chars_ast.is_empty() || !configs_ast.is_empty() {
        let out_rel = "game/codes/characters.rpy".to_string();
        let mut buf = String::new();
        for (idx, (src, ast)) in chars_ast.iter().enumerate() {
            if idx > 0 {
                buf.push('\n');
            }
            buf.push_str(&convert_sks_characters_to_rpy(
                ast,
                src,
                &out_rel,
                opts,
                &mut diagnostics,
            ));
        }
        if !configs_ast.is_empty() {
            if !buf.is_empty() && !buf.ends_with("\n\n") {
                buf.push('\n');
            }
            for (src, ast) in &configs_ast {
                buf.push_str(&convert_sks_configs_to_rpy(
                    ast,
                    src,
                    &out_rel,
                    opts,
                    &mut diagnostics,
                ));
            }
        }
        validate_generated_script(&out_rel, &buf, &mut diagnostics);
        files.push((out_rel, buf));
    }

    if !poses_ast.is_empty() || !anims_ast.is_empty() {
        let out_rel = "game/codes/transforms.rpy".to_string();
        let mut buf = String::new();
        for (idx, (src, ast)) in poses_ast.iter().enumerate() {
            if idx > 0 {
                buf.push('\n');
            }
            buf.push_str(&convert_sks_poses_to_rpy(
                ast,
                src,
                &out_rel,
                opts,
                &mut diagnostics,
            ));
        }
        for (src, ast) in &anims_ast {
            if !buf.is_empty() && !buf.ends_with("\n\n") {
                buf.push('\n');
            }
            buf.push_str(&convert_sks_animations_to_rpy(
                ast,
                src,
                &out_rel,
                opts,
                &mut diagnostics,
            ));
        }
        validate_generated_script(&out_rel, &buf, &mut diagnostics);
        files.push((out_rel, buf));
    }

    for (out_rel, clean, ast) in story_items {
        let out_text = convert_sks_story_to_rpy(&ast, &clean, &out_rel, opts, &mut diagnostics);
        validate_generated_script(&out_rel, &out_text, &mut diagnostics);
        files.push((out_rel, out_text));
    }

    let converted_files = files.len();
    Ok(ConvertOutput {
        files,
        diagnostics,
        converted_files,
    })
}

fn convert_rpy_project_to_sks(
    project_dir: &Path,
    opts: &ConvertOptions,
) -> ConvertResult<ConvertOutput> {
    let game_dir = if project_dir.join("game").is_dir() {
        project_dir.join("game")
    } else {
        project_dir.to_path_buf()
    };
    let mut rpy_files = Vec::new();
    let mut sks_files = Vec::new();
    collect_script_files(&game_dir, &mut rpy_files, &mut sks_files);
    if rpy_files.is_empty() {
        return Err(ConvertError::Message(format!(
            "未在 {} 中找到 `.rpy` 文件",
            game_dir.display()
        )));
    }

    let mut parsed_files: Vec<(String, String, ScriptFile)> = Vec::new();
    let mut nvl_speakers: BTreeSet<String> = BTreeSet::new();
    let mut visual_tags: BTreeSet<String> = BTreeSet::new();

    for path in &rpy_files {
        let rel = path
            .strip_prefix(project_dir)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let raw = fs::read_to_string(path).map_err(|source| ConvertError::Io {
            path: path.display().to_string(),
            source,
        })?;
        let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw).to_string();
        let ast = parse_rpy_file(&rel, &clean)?;
        collect_rpy_project_symbols(&ast, &mut nvl_speakers, &mut visual_tags);
        parsed_files.push((rel, clean, ast));
    }

    let mut diagnostics = Vec::new();
    let mut char_lines: Vec<String> = Vec::new();
    let mut pose_lines: Vec<String> = Vec::new();
    let mut anim_lines: Vec<String> = Vec::new();
    let mut config_lines: Vec<String> = Vec::new();
    let mut files: Vec<(String, String)> = Vec::new();

    for (rel, clean, ast) in &parsed_files {
        let raw_lines: Vec<&str> = clean.lines().collect();
        let mut story_nodes = Vec::new();

        for node in &ast.statements {
            let line_raw = raw_lines.get(node.span.line.saturating_sub(1)).copied().unwrap_or("");
            match &node.stmt {
                Stmt::Define { target, value, .. } => {
                    if let Some(sks_char) = try_convert_define_to_sks_char(
                        target,
                        value,
                        line_raw,
                        &visual_tags,
                        opts,
                    ) {
                        char_lines.push(sks_char);
                    } else {
                        story_nodes.push(node.clone());
                    }
                }
                Stmt::TransformDef { name, params, atl } => {
                    convert_transform_to_sks(
                        name,
                        params,
                        atl,
                        line_raw,
                        rel,
                        node.span.line,
                        &mut pose_lines,
                        &mut anim_lines,
                        &mut diagnostics,
                    );
                }
                Stmt::PythonBlock {
                    raw: py_raw,
                    recognized,
                    ..
                } => {
                    let extracted = extract_sks_configs_from_python(py_raw, recognized);
                    if extracted.is_empty() {
                        story_nodes.push(node.clone());
                    } else {
                        config_lines.extend(extracted);
                    }
                }
                Stmt::Default { .. } => {
                    story_nodes.push(node.clone());
                }
                Stmt::ImageDef { .. } | Stmt::LayeredImageDef(_) | Stmt::ScreenDecl(_) | Stmt::StyleDecl { .. } => {
                    if has_story_nodes(&ast.statements) {
                        story_nodes.push(node.clone());
                    } else {
                        diagnostics.push(ConvertDiagnostic {
                            file: rel.clone(),
                            line: node.span.line,
                            severity: ConvertSeverity::Warning,
                            message: "Ren'Py 图像/界面声明在 SKS 中无直接等价块，已记录忽略提示。".into(),
                        });
                    }
                }
                _ => story_nodes.push(node.clone()),
            }
        }

        if !story_nodes.is_empty() {
            let out_rel = map_rpy_rel_to_sks(rel);
            let sub_ast = ScriptFile {
                path: ast.path.clone(),
                init_offset: ast.init_offset,
                statements: story_nodes,
            };
            let sks_story = convert_rpy_story_to_sks(
                &sub_ast,
                clean,
                &out_rel,
                &nvl_speakers,
                opts,
                &mut diagnostics,
            );
            validate_generated_script(&out_rel, &sks_story, &mut diagnostics);
            files.push((out_rel, sks_story));
        }
    }

    if !char_lines.is_empty() {
        let out_rel = "GameScript/configs/characters.sks".to_string();
        let mut body = String::from("//chara// 自动转换生成的角色定义\n");
        for l in char_lines {
            body.push_str(&l);
            body.push('\n');
        }
        validate_generated_script(&out_rel, &body, &mut diagnostics);
        files.push((out_rel, body));
    }
    if !pose_lines.is_empty() {
        let out_rel = "GameScript/configs/poses.sks".to_string();
        let mut body = String::from("//pos// 自动转换生成的姿势定义\n");
        for l in pose_lines {
            body.push_str(&l);
            body.push('\n');
        }
        validate_generated_script(&out_rel, &body, &mut diagnostics);
        files.push((out_rel, body));
    }
    if !anim_lines.is_empty() {
        let out_rel = "GameScript/configs/animation.sks".to_string();
        let mut body = String::from("//animation// 自动转换生成的动画定义\n");
        for l in anim_lines {
            body.push_str(&l);
            body.push('\n');
        }
        validate_generated_script(&out_rel, &body, &mut diagnostics);
        files.push((out_rel, body));
    }
    if !config_lines.is_empty() {
        let out_rel = "GameScript/configs/configs.sks".to_string();
        let mut body = String::from("//config// 自动转换生成的配置项\n");
        for l in config_lines {
            body.push_str(&l);
            body.push('\n');
        }
        validate_generated_script(&out_rel, &body, &mut diagnostics);
        files.push((out_rel, body));
    }

    let converted_files = files.len();
    Ok(ConvertOutput {
        files,
        diagnostics,
        converted_files,
    })
}

fn convert_single_rpy_to_sks(
    src_rel: &str,
    out_rel: &str,
    ast: &ScriptFile,
    clean_src: &str,
    opts: &ConvertOptions,
    out_files: &mut Vec<(String, String)>,
    diagnostics: &mut Vec<ConvertDiagnostic>,
) {
    let mut nvl_speakers = BTreeSet::new();
    let mut visual_tags = BTreeSet::new();
    collect_rpy_project_symbols(ast, &mut nvl_speakers, &mut visual_tags);

    let raw_lines: Vec<&str> = clean_src.lines().collect();
    let only_chars = ast
        .statements
        .iter()
        .all(|n| matches!(n.stmt, Stmt::Define { .. } | Stmt::Default { .. }));
    let only_transforms = !ast.statements.is_empty()
        && ast
            .statements
            .iter()
            .all(|n| matches!(n.stmt, Stmt::TransformDef { .. }));
    let only_configs = !ast.statements.is_empty()
        && ast
            .statements
            .iter()
            .all(|n| matches!(n.stmt, Stmt::PythonBlock { .. }));

    if only_chars && !ast.statements.is_empty() {
        let mut lines = vec!["//chara// 自动转换生成的角色定义".to_string()];
        for node in &ast.statements {
            if let Stmt::Define { target, value, .. } = &node.stmt {
                let raw = raw_lines.get(node.span.line.saturating_sub(1)).copied().unwrap_or("");
                if let Some(line) =
                    try_convert_define_to_sks_char(target, value, raw, &visual_tags, opts)
                {
                    lines.push(line);
                } else {
                    diagnostics.push(ConvertDiagnostic {
                        file: out_rel.to_string(),
                        line: node.span.line,
                        severity: ConvertSeverity::Warning,
                        message: format!("define `{target}` 无法直接映射为 SKS 角色定义，已注释保留。"),
                    });
                    lines.push(format!("// @rpy-meta: define {target} = {}", format_expr_rpy(value)));
                }
            }
        }
        out_files.push((out_rel.to_string(), lines.join("\n") + "\n"));
        return;
    }

    if only_transforms {
        let mut pose_lines = Vec::new();
        let mut anim_lines = Vec::new();
        for node in &ast.statements {
            if let Stmt::TransformDef { name, params, atl } = &node.stmt {
                let raw = raw_lines.get(node.span.line.saturating_sub(1)).copied().unwrap_or("");
                convert_transform_to_sks(
                    name,
                    params,
                    atl,
                    raw,
                    src_rel,
                    node.span.line,
                    &mut pose_lines,
                    &mut anim_lines,
                    diagnostics,
                );
            }
        }
        if !pose_lines.is_empty() {
            let pose_path = if out_rel.contains("transforms") {
                out_rel.replace("transforms.sks", "poses.sks")
            } else {
                out_rel.to_string()
            };
            out_files.push((
                pose_path,
                format!("//pos// 自动转换生成的姿势定义\n{}\n", pose_lines.join("\n")),
            ));
        }
        if !anim_lines.is_empty() {
            let anim_path = if out_rel.contains("transforms") {
                out_rel.replace("transforms.sks", "animation.sks")
            } else if pose_lines.is_empty() {
                out_rel.to_string()
            } else {
                out_rel.replace(".sks", "_animation.sks")
            };
            out_files.push((
                anim_path,
                format!("//animation// 自动转换生成的动画定义\n{}\n", anim_lines.join("\n")),
            ));
        }
        return;
    }

    if only_configs {
        let mut cfg_lines = vec!["//config// 自动转换生成的配置项".to_string()];
        for node in &ast.statements {
            if let Stmt::PythonBlock { raw, recognized, .. } = &node.stmt {
                let extracted = extract_sks_configs_from_python(raw, recognized);
                if extracted.is_empty() {
                    diagnostics.push(ConvertDiagnostic {
                        file: out_rel.to_string(),
                        line: node.span.line,
                        severity: ConvertSeverity::Warning,
                        message: "init python 块无法映射为 SKS 配置，已注释降级。".into(),
                    });
                    for line in raw.lines() {
                        cfg_lines.push(format!("// @rpy-meta: python {line}"));
                    }
                } else {
                    cfg_lines.extend(extracted);
                }
            }
        }
        out_files.push((out_rel.to_string(), cfg_lines.join("\n") + "\n"));
        return;
    }

    let sks_text =
        convert_rpy_story_to_sks(ast, clean_src, out_rel, &nvl_speakers, opts, diagnostics);
    out_files.push((out_rel.to_string(), sks_text));
}

fn has_story_nodes(nodes: &[Node]) -> bool {
    nodes.iter().any(|n| {
        matches!(
            n.stmt,
            Stmt::Label { .. }
                | Stmt::Say { .. }
                | Stmt::Scene { .. }
                | Stmt::Show { .. }
                | Stmt::Menu { .. }
                | Stmt::Jump { .. }
                | Stmt::Call { .. }
                | Stmt::Return { .. }
                | Stmt::If { .. }
                | Stmt::While { .. }
                | Stmt::NvlMode { .. }
        )
    })
}

fn collect_rpy_project_symbols(
    ast: &ScriptFile,
    nvl_speakers: &mut BTreeSet<String>,
    visual_tags: &mut BTreeSet<String>,
) {
    for node in &ast.statements {
        match &node.stmt {
            Stmt::Define { target, value, .. } => {
                if is_nvl_character_define(value) {
                    nvl_speakers.insert(target.clone());
                }
            }
            Stmt::ImageDef { name, .. } => {
                if let Some(tag) = name.first() {
                    visual_tags.insert(tag.clone());
                }
            }
            Stmt::LayeredImageDef(d) => {
                visual_tags.insert(d.name.clone());
            }
            Stmt::Label { body, .. } => {
                for b in body {
                    if let Stmt::Show { imspec, .. } = &b.stmt {
                        if let Some(tag) = imspec.name.first() {
                            visual_tags.insert(tag.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn is_nvl_character_define(expr: &Expr) -> bool {
    if let Expr::Call { callee, kwargs, .. } = expr {
        if matches!(callee.as_ref(), Expr::Ident(n) if n == "Character") {
            return kwargs.iter().any(|(k, v)| {
                k == "kind" && matches!(v, Expr::Ident(id) if id == "nvl")
            });
        }
    }
    false
}

// ==================== 3. SKS -> RPY 转换实现 ====================

fn convert_sks_characters_to_rpy(
    ast: &ScriptFile,
    src: &str,
    out_rel: &str,
    opts: &ConvertOptions,
    diagnostics: &mut Vec<ConvertDiagnostic>,
) -> String {
    let mut tracker = CommentTracker::new(src, CommentDialect::Sks, opts.preserve_comments);
    let mut out = Vec::new();
    for node in &ast.statements {
        tracker.flush_before(node.span.line, 0, &mut out, CommentDialect::Rpy);
        if let Stmt::SksCharacterDecl(decl) = &node.stmt {
            let name = convert_text_sks_to_rpy(&decl.display_name, opts);
            let mut meta_parts = vec![format!("chara resource={}", decl.resource_id)];
            if let Some(p) = &decl.default_pose_id {
                meta_parts.push(format!("pose={p}"));
            }
            if let Some(s) = &decl.slot_id {
                meta_parts.push(format!("slot={s}"));
            }
            if let Some(a) = &decl.default_animation {
                meta_parts.push(format!("an={a}"));
            }
            if let Some(r) = decl.default_animation_repeat {
                meta_parts.push(format!("repeat={r}"));
            }
            let mut line = format!(
                "define {} = Character(\"{}\")",
                decl.id,
                escape_quoted_string(&name)
            );
            append_meta_and_comment(
                &mut line,
                Some(&meta_parts.join(" ")),
                tracker.take_trailing(node.span.line),
                CommentDialect::Rpy,
            );
            out.push(line);
        } else {
            diagnostics.push(ConvertDiagnostic {
                file: out_rel.to_string(),
                line: node.span.line,
                severity: ConvertSeverity::Info,
                message: "非角色声明语句已保留或跳过。".into(),
            });
        }
        tracker.advance_past(node.span.line);
    }
    tracker.flush_to_end(0, &mut out, CommentDialect::Rpy);
    join_lines(out)
}

fn convert_sks_poses_to_rpy(
    ast: &ScriptFile,
    src: &str,
    _out_rel: &str,
    opts: &ConvertOptions,
    _diagnostics: &mut Vec<ConvertDiagnostic>,
) -> String {
    let mut tracker = CommentTracker::new(src, CommentDialect::Sks, opts.preserve_comments);
    let mut out = Vec::new();
    for node in &ast.statements {
        tracker.flush_before(node.span.line, 0, &mut out, CommentDialect::Rpy);
        if let Stmt::SksPoseDecl(pose) = &node.stmt {
            let meta = format!(
                "pose scale={} xcenter={} ycenter={} anchor={}",
                format_f64(pose.scale),
                format_f64(pose.xcenter),
                format_f64(pose.ycenter),
                pose.anchor
            );
            let mut header = format!("transform {}:", pose.id);
            append_meta_and_comment(
                &mut header,
                Some(&meta),
                tracker.take_trailing(node.span.line),
                CommentDialect::Rpy,
            );
            out.push(header);
            if pose.scale > 0.0 {
                out.push(format!("    zoom {}", format_f64(pose.scale)));
            }
            out.push(format!("    xcenter {}", format_f64(pose.xcenter)));
            out.push(format!("    ycenter {}", format_f64(pose.ycenter)));
            let (xa, ya) = anchor_to_xy(&pose.anchor);
            out.push(format!("    xanchor {}", format_f64(xa)));
            out.push(format!("    yanchor {}", format_f64(ya)));
        }
        tracker.advance_past(node.span.line);
    }
    tracker.flush_to_end(0, &mut out, CommentDialect::Rpy);
    join_lines(out)
}

fn convert_sks_animations_to_rpy(
    ast: &ScriptFile,
    src: &str,
    out_rel: &str,
    opts: &ConvertOptions,
    diagnostics: &mut Vec<ConvertDiagnostic>,
) -> String {
    let mut tracker = CommentTracker::new(src, CommentDialect::Sks, opts.preserve_comments);
    let mut out = Vec::new();
    for node in &ast.statements {
        tracker.flush_before(node.span.line, 0, &mut out, CommentDialect::Rpy);
        if let Stmt::SksAnimationDecl(anim) = &node.stmt {
            let mut meta_parts = vec![format!("anim profile={}", anim.profile)];
            if !anim.preset_properties.is_empty() {
                let presets: Vec<String> = anim
                    .preset_properties
                    .iter()
                    .map(|(k, v)| format!("{k}{}", format_signed_f64(*v)))
                    .collect();
                meta_parts.push(format!("preset={}", presets.join(",")));
            }
            let mut header = format!("transform {}:", anim.name);
            append_meta_and_comment(
                &mut header,
                Some(&meta_parts.join(" ")),
                tracker.take_trailing(node.span.line),
                CommentDialect::Rpy,
            );
            out.push(header);

            if !anim.preset_properties.is_empty() {
                let mut prop_strs = Vec::new();
                for (k, v) in &anim.preset_properties {
                    let (rk, rv) = map_sks_anim_prop_to_rpy(k, *v);
                    prop_strs.push(format!("{rk} {}", format_f64(rv)));
                }
                out.push(format!("    {}", prop_strs.join(" ")));
            }
            for kf in &anim.keyframes {
                if kf.kind == "hold" {
                    out.push(format!("    pause {}", format_f64(kf.duration)));
                } else {
                    let mut prop_strs = Vec::new();
                    let mut delta_meta = Vec::new();
                    for (k, v) in &kf.properties {
                        let (rk, rv) = map_sks_anim_prop_to_rpy(k, *v);
                        prop_strs.push(format!("{rk} {}", format_f64(rv)));
                        delta_meta.push(format!("{k}{}", format_signed_f64(*v)));
                    }
                    if prop_strs.is_empty() {
                        out.push(format!("    pause {}", format_f64(kf.duration)));
                    } else {
                        let mut line = format!(
                            "    {} {} {}",
                            kf.kind,
                            format_f64(kf.duration),
                            prop_strs.join(" ")
                        );
                        append_meta_and_comment(
                            &mut line,
                            Some(&format!("kf {}", delta_meta.join(" "))),
                            None,
                            CommentDialect::Rpy,
                        );
                        out.push(line);
                    }
                }
            }
            if anim.preset_properties.is_empty() && anim.keyframes.is_empty() {
                out.push("    pass".into());
            }
            if anim.profile != "saki" {
                diagnostics.push(ConvertDiagnostic {
                    file: out_rel.to_string(),
                    line: node.span.line,
                    severity: ConvertSeverity::Info,
                    message: format!("动画 `{}` 包含 SKS 专用曲线配置，已通过 @saki-meta 保留。", anim.name),
                });
            }
        }
        tracker.advance_past(node.span.line);
    }
    tracker.flush_to_end(0, &mut out, CommentDialect::Rpy);
    join_lines(out)
}

fn convert_sks_configs_to_rpy(
    ast: &ScriptFile,
    src: &str,
    out_rel: &str,
    opts: &ConvertOptions,
    diagnostics: &mut Vec<ConvertDiagnostic>,
) -> String {
    let mut tracker = CommentTracker::new(src, CommentDialect::Sks, opts.preserve_comments);
    let mut out = Vec::new();
    let entries: Vec<(&Node, &str, &str)> = ast
        .statements
        .iter()
        .filter_map(|n| match &n.stmt {
            Stmt::SksConfigEntry { key, value } => Some((n, key.as_str(), value.as_str())),
            _ => None,
        })
        .collect();
    if entries.is_empty() {
        return String::new();
    }
    out.push("init python:".to_string());
    for (node, key, val) in entries {
        tracker.flush_before(node.span.line, 4, &mut out, CommentDialect::Rpy);
        let safe_key = sanitize_ident(key);
        let mut line = format!(
            "    config.sks_{} = \"{}\"",
            safe_key,
            escape_quoted_string(val)
        );
        append_meta_and_comment(
            &mut line,
            Some(&format!("sks-config {key}: {val}")),
            tracker.take_trailing(node.span.line),
            CommentDialect::Rpy,
        );
        out.push(line);
        tracker.advance_past(node.span.line);
    }
    diagnostics.push(ConvertDiagnostic {
        file: out_rel.to_string(),
        line: 1,
        severity: ConvertSeverity::Info,
        message: "SKS 全局配置项已转换为 `init python:` 与 `@saki-meta: sks-config` 元数据。".into(),
    });
    join_lines(out)
}

fn convert_sks_story_to_rpy(
    ast: &ScriptFile,
    src: &str,
    out_rel: &str,
    opts: &ConvertOptions,
    diagnostics: &mut Vec<ConvertDiagnostic>,
) -> String {
    let mut tracker = CommentTracker::new(src, CommentDialect::Sks, opts.preserve_comments);
    let mut out = Vec::new();
    let mut nvl_stack: Vec<&str> = Vec::new();

    for node in &ast.statements {
        emit_sks_node_as_rpy(
            node,
            0,
            out_rel,
            opts,
            &mut tracker,
            &mut nvl_stack,
            &mut out,
            diagnostics,
        );
    }

    tracker.flush_to_end(0, &mut out, CommentDialect::Rpy);
    join_lines(out)
}

#[allow(clippy::too_many_arguments)]
fn emit_sks_node_as_rpy(
    node: &Node,
    indent: usize,
    out_rel: &str,
    opts: &ConvertOptions,
    tracker: &mut CommentTracker<'_>,
    nvl_stack: &mut Vec<&'static str>,
    out: &mut Vec<String>,
    diagnostics: &mut Vec<ConvertDiagnostic>,
) {
    tracker.flush_before(node.span.line, indent, out, CommentDialect::Rpy);
    let pad = " ".repeat(indent);
    let line_no = node.span.line;

    match &node.stmt {
        Stmt::Label { name, body } => {
            let mut line = format!("{pad}label {name}:");
            append_meta_and_comment(
                &mut line,
                None,
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
            tracker.advance_past(line_no);
            if body.is_empty() {
                out.push(format!("{pad}    pass"));
            } else {
                for child in body {
                    emit_sks_node_as_rpy(
                        child,
                        indent + 4,
                        out_rel,
                        opts,
                        tracker,
                        nvl_stack,
                        out,
                        diagnostics,
                    );
                }
            }
            return;
        }
        Stmt::Jump { target, expression } => {
            let mut line = if *expression {
                format!("{pad}jump expression {target}")
            } else {
                format!("{pad}jump {target}")
            };
            append_meta_and_comment(
                &mut line,
                None,
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
        }
        Stmt::If { branches } => {
            for (bi, (cond_opt, b_nodes)) in branches.iter().enumerate() {
                let kw = if bi == 0 {
                    "if"
                } else if cond_opt.is_some() {
                    "elif"
                } else {
                    "else"
                };
                let mut hdr = match cond_opt {
                    Some(c) => format!("{pad}{kw} {}:", format_expr_rpy(c)),
                    None => format!("{pad}else:"),
                };
                if bi == 0 {
                    append_meta_and_comment(
                        &mut hdr,
                        None,
                        tracker.take_trailing(line_no),
                        CommentDialect::Rpy,
                    );
                }
                out.push(hdr);
                tracker.advance_past(line_no);
                for child in b_nodes {
                    emit_sks_node_as_rpy(
                        child,
                        indent + 4,
                        out_rel,
                        opts,
                        tracker,
                        nvl_stack,
                        out,
                        diagnostics,
                    );
                }
            }
            return;
        }
        Stmt::Return { expr } => {
            let mut line = match expr {
                Some(e) => format!("{pad}return {}", format_expr_rpy(e)),
                None => format!("{pad}return"),
            };
            append_meta_and_comment(
                &mut line,
                None,
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
        }
        Stmt::Menu { items, .. } => {
            let mut hdr = format!("{pad}menu:");
            append_meta_and_comment(
                &mut hdr,
                None,
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(hdr);
            tracker.advance_past(line_no);
            for item in items {
                if let Some(first) = item.body.first() {
                    tracker.flush_before(first.span.line, indent + 4, out, CommentDialect::Rpy);
                }
                let cap = convert_text_sks_to_rpy(&item.caption, opts);
                let mut item_hdr = format!("{pad}    \"{}\":", escape_quoted_string(&cap));
                if let Some(first) = item.body.first() {
                    append_meta_and_comment(
                        &mut item_hdr,
                        None,
                        tracker.take_trailing(first.span.line),
                        CommentDialect::Rpy,
                    );
                }
                out.push(item_hdr);
                for b in &item.body {
                    tracker.advance_past(b.span.line);
                    match &b.stmt {
                        Stmt::Jump { target, .. } => {
                            out.push(format!("{pad}        jump {target}"));
                        }
                        _ => emit_sks_node_as_rpy(
                            b,
                            indent + 8,
                            out_rel,
                            opts,
                            tracker,
                            nvl_stack,
                            out,
                            diagnostics,
                        ),
                    }
                }
            }
            return;
        }
        Stmt::SksScene {
            background,
            layers,
            timer,
            transition,
            animation,
            repeat_count,
            fx,
        } => {
            let bg_expr = if background.starts_with('#') {
                format!("Solid(\"{background}\")")
            } else if background.is_empty() {
                "black".to_string()
            } else {
                background.clone()
            };
            let mut line = format!("{pad}scene {bg_expr}");
            if let Some(tr) = transition {
                line.push_str(" with ");
                line.push_str(map_sks_transition_to_rpy(tr));
            }
            let mut meta_parts = Vec::new();
            if !layers.is_empty() {
                meta_parts.push(format!("layers=[{}]", layers.join(",")));
                diagnostics.push(ConvertDiagnostic {
                    file: out_rel.to_string(),
                    line: line_no,
                    severity: ConvertSeverity::Warning,
                    message: "SKS 多图层 `scene [...]` 在 Ren'Py 中无直接 1:1 语法，已降级为主图层并用 @saki-meta 保真。".into(),
                });
            }
            if let Some(t) = timer {
                meta_parts.push(format!("timer={}", format_f64(*t)));
            }
            if let Some(an) = animation {
                meta_parts.push(format!("an={an}"));
                diagnostics.push(ConvertDiagnostic {
                    file: out_rel.to_string(),
                    line: line_no,
                    severity: ConvertSeverity::Warning,
                    message: format!("SKS `scene ... an {an}` 无直接 1:1 语法，已写入 @saki-meta。"),
                });
            }
            if let Some(r) = repeat_count {
                meta_parts.push(format!("repeat={r}"));
            }
            if let Some(f) = fx {
                meta_parts.push(format!("fx={f}"));
                diagnostics.push(ConvertDiagnostic {
                    file: out_rel.to_string(),
                    line: line_no,
                    severity: ConvertSeverity::Warning,
                    message: format!("SKS `scene ... fx {f}` 无直接 1:1 语法，已写入 @saki-meta。"),
                });
            }
            let meta_opt = if meta_parts.is_empty() {
                None
            } else {
                Some(format!("scene {}", meta_parts.join(" ")))
            };
            append_meta_and_comment(
                &mut line,
                meta_opt.as_deref(),
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
            if let Some(t) = timer {
                out.push(format!(
                    "{pad}pause {} # {SAKI_META_PREFIX} scene-timer",
                    format_f64(*t)
                ));
            }
        }
        Stmt::SksShow {
            character,
            pose,
            expression,
            position,
            animation,
            repeat_count,
        } => {
            let mut line = build_rpy_show_line(
                &pad,
                character,
                pose.as_deref(),
                expression.as_deref(),
                position.as_deref(),
                animation.as_deref(),
            );
            let mut meta_parts = Vec::new();
            if let Some(expr_s) = expression {
                if expr_s.contains("--") {
                    let encoded = expr_s.split_whitespace().collect::<Vec<_>>().join("+");
                    meta_parts.push(format!("show-expr={encoded}"));
                    diagnostics.push(ConvertDiagnostic {
                        file: out_rel.to_string(),
                        line: line_no,
                        severity: ConvertSeverity::Info,
                        message: format!("SKS 二层差分 `{expr_s}` 已转为属性并通过 @saki-meta 保真。"),
                    });
                }
            }
            if let Some(an) = animation {
                meta_parts.push(format!("an={an}"));
            }
            if let Some(r) = repeat_count {
                meta_parts.push(format!("repeat={r}"));
                diagnostics.push(ConvertDiagnostic {
                    file: out_rel.to_string(),
                    line: line_no,
                    severity: ConvertSeverity::Info,
                    message: format!("SKS `repeat {r}` 已记录在 @saki-meta 中。"),
                });
            }
            let meta_opt = if meta_parts.is_empty() {
                None
            } else {
                Some(meta_parts.join(" "))
            };
            append_meta_and_comment(
                &mut line,
                meta_opt.as_deref(),
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
        }
        Stmt::SksCg {
            character,
            pose,
            expression,
            position,
            transition,
            animation,
            repeat_count,
        } => {
            let mut line = format!("{pad}scene {character}");
            if let Some(p) = pose {
                let _ = write!(line, " {p}");
            }
            if let Some(e) = expression {
                for tok in e.split_whitespace() {
                    let clean = tok.trim_start_matches('-');
                    if !clean.is_empty() && clean != "none" {
                        let _ = write!(line, " {clean}");
                    }
                }
            }
            let mut at_list = Vec::new();
            if let Some(pos) = position {
                at_list.push(pos.as_str());
            }
            if let Some(an) = animation {
                at_list.push(an.as_str());
            }
            if !at_list.is_empty() {
                let _ = write!(line, " at {}", at_list.join(", "));
            }
            if let Some(tr) = transition {
                let _ = write!(line, " with {}", map_sks_transition_to_rpy(tr));
            }
            let mut meta_parts = vec!["cg".to_string()];
            if let Some(e) = expression.as_deref().filter(|s| s.contains("--")) {
                let encoded = e.split_whitespace().collect::<Vec<_>>().join("+");
                meta_parts.push(format!("show-expr={encoded}"));
            }
            if let Some(an) = animation {
                meta_parts.push(format!("an={an}"));
            }
            if let Some(r) = repeat_count {
                meta_parts.push(format!("repeat={r}"));
            }
            append_meta_and_comment(
                &mut line,
                Some(&meta_parts.join(" ")),
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
        }
        Stmt::SksHide {
            character,
            immediate,
        } => {
            let mut line = if *immediate {
                format!("{pad}hide {character} with None")
            } else {
                format!("{pad}hide {character}")
            };
            append_meta_and_comment(
                &mut line,
                None,
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
        }
        Stmt::SksMovie {
            file,
            timer,
            layers,
            transition,
            animation,
            repeat_count,
        } => {
            let mut meta_parts = vec![format!("movie {file}")];
            if !layers.is_empty() {
                meta_parts.push(format!("layers=[{}]", layers.join(",")));
            }
            if let Some(t) = timer {
                meta_parts.push(format!("timer={}", format_f64(*t)));
            }
            if let Some(tr) = transition {
                meta_parts.push(format!("with={tr}"));
            }
            if let Some(an) = animation {
                meta_parts.push(format!("an={an}"));
            }
            if let Some(r) = repeat_count {
                meta_parts.push(format!("repeat={r}"));
            }
            let mut line = format!(
                "{pad}$ renpy.movie_cutscene(\"{}\")",
                escape_quoted_string(file)
            );
            append_meta_and_comment(
                &mut line,
                Some(&meta_parts.join(" ")),
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
            diagnostics.push(ConvertDiagnostic {
                file: out_rel.to_string(),
                line: line_no,
                severity: ConvertSeverity::Warning,
                message: format!("SKS `movie {file}` 已转换为 `$ renpy.movie_cutscene(...)` 并附带 @saki-meta。"),
            });
        }
        Stmt::SksAnime {
            name,
            looping,
            keep,
            transition,
            timer,
        } => {
            let mut meta_parts = vec![format!("anime {name}")];
            if *looping {
                meta_parts.push("loop".into());
            }
            if *keep {
                meta_parts.push("keep".into());
            }
            if let Some(tr) = transition {
                meta_parts.push(format!("with={tr}"));
            }
            if let Some(t) = timer {
                meta_parts.push(format!("timer={}", format_f64(*t)));
            }
            let mut line = format!(
                "{pad}$ saki_anime(\"{}\", looping={}, keep={})",
                escape_quoted_string(name),
                if *looping { "True" } else { "False" },
                if *keep { "True" } else { "False" }
            );
            append_meta_and_comment(
                &mut line,
                Some(&meta_parts.join(" ")),
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
            diagnostics.push(ConvertDiagnostic {
                file: out_rel.to_string(),
                line: line_no,
                severity: ConvertSeverity::Warning,
                message: format!("SKS `anime {name}` 在 Ren'Py 中无直接 1:1 语句，已降级为 `$ saki_anime(...)` + @saki-meta。"),
            });
        }
        Stmt::SksStopAnime => {
            let mut line = format!("{pad}$ saki_stop_anime()");
            append_meta_and_comment(
                &mut line,
                Some("stop anime"),
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
            diagnostics.push(ConvertDiagnostic {
                file: out_rel.to_string(),
                line: line_no,
                severity: ConvertSeverity::Warning,
                message: "SKS `stop anime` 已降级为 `$ saki_stop_anime()` + @saki-meta。".into(),
            });
        }
        Stmt::SksCanvas { id } => {
            let (mut line, meta) = match id {
                Some(cid) => (
                    format!("{pad}$ saki_canvas(\"{}\")", escape_quoted_string(cid)),
                    format!("canvas {cid}"),
                ),
                None => (
                    format!("{pad}$ saki_hide_canvas()"),
                    "hide canvas".to_string(),
                ),
            };
            append_meta_and_comment(
                &mut line,
                Some(&meta),
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
            diagnostics.push(ConvertDiagnostic {
                file: out_rel.to_string(),
                line: line_no,
                severity: ConvertSeverity::Warning,
                message: format!("SKS `{meta}` 在 Ren'Py 中无直接 1:1 语句，已降级为函数调用 + @saki-meta。"),
            });
        }
        Stmt::SksFx { filter } => {
            let mut line = format!("{pad}$ saki_fx(\"{}\")", escape_quoted_string(filter));
            append_meta_and_comment(
                &mut line,
                Some(&format!("fx {filter}")),
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
            diagnostics.push(ConvertDiagnostic {
                file: out_rel.to_string(),
                line: line_no,
                severity: ConvertSeverity::Warning,
                message: format!("SKS `fx {filter}` 在 Ren'Py 中无直接 1:1 语句，已降级为 `$ saki_fx(...)` + @saki-meta。"),
            });
        }
        Stmt::SksShake {
            duration,
            intensity,
            target,
        } => {
            let mut line = format!("{pad}with vpunch");
            let mut meta_parts = Vec::new();
            if let Some(d) = duration {
                meta_parts.push(format!("duration={}", format_f64(*d)));
            }
            if let Some(i) = intensity {
                meta_parts.push(format!("intensity={}", format_f64(*i)));
            }
            if let Some(t) = target {
                meta_parts.push(format!("target={t}"));
            }
            let meta_opt = if meta_parts.is_empty() {
                None
            } else {
                diagnostics.push(ConvertDiagnostic {
                    file: out_rel.to_string(),
                    line: line_no,
                    severity: ConvertSeverity::Info,
                    message: "SKS `shake` 已映射为 `with vpunch`，扩展参数保存在 @saki-meta 中。".into(),
                });
                Some(format!("shake {}", meta_parts.join(" ")))
            };
            append_meta_and_comment(
                &mut line,
                meta_opt.as_deref(),
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
        }
        Stmt::SksApiCall { name, params } => {
            let (mut line, meta) = format_sks_api_as_rpy(&pad, name, params);
            append_meta_and_comment(
                &mut line,
                Some(&meta),
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
            diagnostics.push(ConvertDiagnostic {
                file: out_rel.to_string(),
                line: line_no,
                severity: ConvertSeverity::Warning,
                message: format!("SKS `{name}` 已转为 Ren'Py `$` 调用并通过 @saki-meta 保真。"),
            });
        }
        Stmt::Play {
            channel,
            file,
            looping,
            ..
        } => {
            let file_str = match file {
                Expr::Str(s) => format!("\"{}\"", escape_quoted_string(s)),
                other => format_expr_rpy(other),
            };
            let mut line = format!("{pad}play {channel} {file_str}");
            if channel == "sound" && *looping == Some(true) {
                line.push_str(" loop");
            }
            append_meta_and_comment(
                &mut line,
                None,
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
        }
        Stmt::Stop { channel, .. } => {
            let mut line = format!("{pad}stop {channel}");
            append_meta_and_comment(
                &mut line,
                None,
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
        }
        Stmt::Voice { file } => {
            let file_str = match file {
                Expr::Str(s) => format!("\"{}\"", escape_quoted_string(s)),
                other => format_expr_rpy(other),
            };
            let mut line = format!("{pad}voice {file_str}");
            append_meta_and_comment(
                &mut line,
                None,
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
        }
        Stmt::Pause { duration } => {
            let mut line = match duration {
                Some(d) => format!("{pad}pause {}", format_expr_rpy(d)),
                None => format!("{pad}pause"),
            };
            append_meta_and_comment(
                &mut line,
                None,
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
        }
        Stmt::Dollar { parsed, code } => {
            let mut line = match parsed {
                DollarStmt::Assign { target, value } => {
                    format!("{pad}$ {target} = {}", format_expr_rpy(value))
                }
                _ => format!("{pad}$ {code}"),
            };
            append_meta_and_comment(
                &mut line,
                None,
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
        }
        Stmt::NvlMode { mode, end } => {
            let base = mode.split(':').next().unwrap_or(mode.as_str());
            let mut line = if !*end {
                let rpy_kw = match base {
                    "nvln" => {
                        nvl_stack.push("nvl2");
                        "nvl2"
                    }
                    "nvlm" => {
                        nvl_stack.push("nvl2");
                        "nvl2"
                    }
                    _ => {
                        nvl_stack.push("nvl");
                        "nvl"
                    }
                };
                format!("{pad}{rpy_kw}")
            } else {
                let popped = nvl_stack.pop();
                let rpy_kw = match (base, popped) {
                    ("nvln", _) => "nvl2 end",
                    ("nvlm", Some(k)) => {
                        if k == "nvl2" {
                            "nvl2 end"
                        } else {
                            "nvl end"
                        }
                    }
                    ("nvlm", None) => "nvl2 end",
                    _ => "nvl end",
                };
                format!("{pad}{rpy_kw}")
            };
            let meta = if !*end && (base == "nvlm" || mode.contains(':')) {
                Some(format!("sks-nvl={mode}"))
            } else {
                None
            };
            append_meta_and_comment(
                &mut line,
                meta.as_deref(),
                tracker.take_trailing(line_no),
                CommentDialect::Rpy,
            );
            out.push(line);
        }
        Stmt::SksSay(say) => {
            emit_sks_say_as_rpy(
                say,
                &pad,
                line_no,
                out_rel,
                opts,
                tracker.take_trailing(line_no),
                out,
                diagnostics,
            );
        }
        other => {
            diagnostics.push(ConvertDiagnostic {
                file: out_rel.to_string(),
                line: line_no,
                severity: ConvertSeverity::Warning,
                message: format!("未处理的 AST 语句 {:?}，已保留占位。", std::mem::discriminant(other)),
            });
            out.push(format!("{pad}pass # {SAKI_META_PREFIX} unhandled"));
        }
    }

    tracker.advance_past(line_no);
}

#[allow(clippy::too_many_arguments)]
fn emit_sks_say_as_rpy(
    say: &SksSayStmt,
    pad: &str,
    line_no: usize,
    out_rel: &str,
    opts: &ConvertOptions,
    trailing: Option<String>,
    out: &mut Vec<String>,
    diagnostics: &mut Vec<ConvertDiagnostic>,
) {
    let mut inner_pad = pad.to_string();
    if let Some((var, expected)) = &say.condition {
        if *expected {
            out.push(format!("{pad}if {var}:"));
        } else {
            out.push(format!("{pad}if not {var}:"));
        }
        inner_pad.push_str("    ");
    }

    let has_inline_stage = say.pose.is_some()
        || say.expression.is_some()
        || say.position.is_some()
        || say.animation.is_some()
        || say.timed_expression.is_some();

    if has_inline_stage {
        if let Some(ch) = &say.character {
            let eff_expr = say
                .timed_expression
                .as_ref()
                .map(|(start, _, _)| start.as_str())
                .or(say.expression.as_deref());
            let mut show_line = build_rpy_show_line(
                &inner_pad,
                ch,
                say.pose.as_deref(),
                eff_expr,
                say.position.as_deref(),
                say.animation.as_deref(),
            );
            let mut meta_parts = vec!["from-say".to_string()];
            if let Some(expr_s) = eff_expr.filter(|s| s.contains("--")) {
                let encoded = expr_s.split_whitespace().collect::<Vec<_>>().join("+");
                meta_parts.push(format!("show-expr={encoded}"));
            }
            if let Some(an) = &say.animation {
                meta_parts.push(format!("an={an}"));
            }
            if let Some(r) = say.repeat_count {
                meta_parts.push(format!("repeat={r}"));
            }
            if let Some((s, d, e)) = &say.timed_expression {
                meta_parts.push(format!("timed-expr={s},{},{e}", format_f64(*d)));
                diagnostics.push(ConvertDiagnostic {
                    file: out_rel.to_string(),
                    line: line_no,
                    severity: ConvertSeverity::Warning,
                    message: format!(
                        "SKS 行内时序差分 `[{s},{d},{e}]` 在 Ren'Py 中拆分为前置 `show`，完整时序保存在 @saki-meta。"
                    ),
                });
            }
            append_meta_and_comment(
                &mut show_line,
                Some(&meta_parts.join(" ")),
                None,
                CommentDialect::Rpy,
            );
            out.push(show_line);
        }
    }

    let text = convert_text_sks_to_rpy(&say.dialogue, opts);
    let mut say_line = match &say.character {
        Some(who) => format!("{inner_pad}{who} \"{}\"", escape_quoted_string(&text)),
        None => format!("{inner_pad}\"{}\"", escape_quoted_string(&text)),
    };
    let mut say_meta = Vec::new();
    if let Some(tok) = &say.inline_api_token {
        say_meta.push(format!("inline-api={tok}"));
        diagnostics.push(ConvertDiagnostic {
            file: out_rel.to_string(),
            line: line_no,
            severity: ConvertSeverity::Warning,
            message: format!("SKS 行内 API 标记 `{tok}` 已保存在 @saki-meta 中。"),
        });
    }
    if let Some(tag) = &say.dialogue_tag {
        say_meta.push(format!("tag={tag}"));
    }
    if let Some(tc) = &say.tail_character {
        let mut t_str = format!("tail={tc}");
        if let Some(tp) = &say.tail_pose {
            let _ = write!(t_str, ",{tp}");
        }
        if let Some(te) = &say.tail_expression {
            let _ = write!(t_str, ",{te}");
        }
        if let Some(ta) = &say.tail_animation {
            let _ = write!(t_str, ",an={ta}");
        }
        if let Some(tr) = say.tail_repeat_count {
            let _ = write!(t_str, ",repeat={tr}");
        }
        say_meta.push(t_str);
    }
    let meta_opt = if say_meta.is_empty() {
        None
    } else {
        Some(say_meta.join(" "))
    };
    append_meta_and_comment(&mut say_line, meta_opt.as_deref(), trailing, CommentDialect::Rpy);
    out.push(say_line);
}

fn build_rpy_show_line(
    pad: &str,
    character: &str,
    pose: Option<&str>,
    expression: Option<&str>,
    position: Option<&str>,
    animation: Option<&str>,
) -> String {
    let mut line = format!("{pad}show {character}");
    if let Some(p) = pose {
        let _ = write!(line, " {p}");
    }
    if let Some(e) = expression {
        for tok in e.split_whitespace() {
            let clean = tok.trim_start_matches('-');
            if !clean.is_empty() && clean != "none" {
                let _ = write!(line, " {clean}");
            }
        }
    }
    let mut at_list = Vec::new();
    if let Some(pos) = position {
        at_list.push(pos);
    }
    if let Some(an) = animation {
        at_list.push(an);
    }
    if !at_list.is_empty() {
        let _ = write!(line, " at {}", at_list.join(", "));
    }
    line
}

fn format_sks_api_as_rpy(
    pad: &str,
    name: &str,
    params: &[(String, String)],
) -> (String, String) {
    let raw_params: Vec<String> = params
        .iter()
        .map(|(k, v)| {
            if v == "true" {
                k.clone()
            } else if v.contains(char::is_whitespace) {
                format!("{k}=\"{}\"", escape_quoted_string(v))
            } else {
                format!("{k}={v}")
            }
        })
        .collect();

    if let Some(action) = name.strip_prefix("steam.achievement.") {
        let id = params
            .iter()
            .find(|(k, _)| k == "id")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        let fn_name = match action {
            "register" => "achievement.register",
            "clear" => "achievement.clear",
            _ => "achievement.grant",
        };
        let line = format!("{pad}$ {fn_name}(\"{}\")", escape_quoted_string(id));
        let meta = format!("achievement {action} {id}");
        return (line, meta);
    }

    let mut args = vec![format!("\"{}\"", escape_quoted_string(name))];
    for (k, v) in params {
        if is_valid_ident(k) {
            args.push(format!("{k}=\"{}\"", escape_quoted_string(v)));
        }
    }
    let line = format!("{pad}$ saki_api({})", args.join(", "));
    let meta = if raw_params.is_empty() {
        format!("api {name}")
    } else {
        format!("api {name} {}", raw_params.join(" "))
    };
    (line, meta)
}

// ==================== 4. RPY -> SKS 转换实现 ====================

fn try_convert_define_to_sks_char(
    target: &str,
    value: &Expr,
    raw_line: &str,
    visual_tags: &BTreeSet<String>,
    opts: &ConvertOptions,
) -> Option<String> {
    let Expr::Call { callee, args, .. } = value else {
        return None;
    };
    if !matches!(callee.as_ref(), Expr::Ident(n) if n == "Character") {
        return None;
    }
    let raw_name = args
        .first()
        .and_then(expr_to_string_opt)
        .unwrap_or_default();
    let display_name = convert_text_rpy_to_sks(&raw_name, opts);
    let meta = extract_meta_from_line(raw_line, SAKI_META_PREFIX);

    let mut resource = if visual_tags.contains(target) {
        target.to_string()
    } else {
        "narrator".to_string()
    };
    let mut pose: Option<String> = None;
    let mut slot: Option<String> = None;
    let mut anim: Option<String> = None;
    let mut repeat: Option<String> = None;

    if let Some(m) = meta {
        for tok in m.split_whitespace() {
            if let Some(r) = tok.strip_prefix("resource=") {
                resource = r.to_string();
            } else if let Some(p) = tok.strip_prefix("pose=") {
                pose = Some(p.to_string());
            } else if let Some(s) = tok.strip_prefix("slot=") {
                slot = Some(s.to_string());
            } else if let Some(a) = tok.strip_prefix("an=") {
                anim = Some(a.to_string());
            } else if let Some(rep) = tok.strip_prefix("repeat=") {
                repeat = Some(rep.to_string());
            }
        }
    }

    let mut out = format!(
        "{target} : \"{}\" : {resource}",
        escape_quoted_string(&display_name)
    );
    if let Some(p) = pose {
        let _ = write!(out, " at {p}");
    }
    if let Some(s) = slot {
        let _ = write!(out, " slot:{s}");
    }
    if let Some(a) = anim {
        let _ = write!(out, " an {a}");
    }
    if let Some(r) = repeat {
        let _ = write!(out, " repeat {r}");
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
fn convert_transform_to_sks(
    name: &str,
    params: &[String],
    atl: &[AtlStmt],
    raw_header: &str,
    file: &str,
    line: usize,
    pose_lines: &mut Vec<String>,
    anim_lines: &mut Vec<String>,
    diagnostics: &mut Vec<ConvertDiagnostic>,
) {
    if let Some(meta) = extract_meta_from_line(raw_header, SAKI_META_PREFIX) {
        if let Some(pose_rest) = meta.strip_prefix("pose ") {
            pose_lines.push(format!("{name}: {pose_rest}"));
            return;
        }
        if let Some(anim_rest) = meta.strip_prefix("anim ") {
            let mut profile = "saki";
            let mut presets = Vec::new();
            for tok in anim_rest.split_whitespace() {
                if let Some(p) = tok.strip_prefix("profile=") {
                    profile = p;
                } else if let Some(pr) = tok.strip_prefix("preset=") {
                    presets.extend(pr.split(',').map(str::to_string));
                }
            }
            anim_lines.push(name.to_string());
            if profile != "saki" {
                anim_lines.push(format!("profile {profile}"));
            }
            for p in presets {
                anim_lines.push(p);
            }
            for stmt in atl {
                match stmt {
                    AtlStmt::Pause(dur) => {
                        if let Some(d) = expr_as_f64_opt(dur) {
                            anim_lines.push(format!("hold {}", format_f64(d)));
                        }
                    }
                    AtlStmt::Interpolate {
                        warper,
                        duration,
                        properties,
                    } => {
                        let dur = expr_as_f64_opt(duration).unwrap_or(0.2);
                        let mut kprops = Vec::new();
                        for (k, v) in properties {
                            if let Some(n) = expr_as_f64_opt(v) {
                                let (sk, sv) = map_rpy_anim_prop_to_sks(k, n);
                                kprops.push(format!("{sk}{}", format_signed_f64(sv)));
                            }
                        }
                        if !kprops.is_empty() {
                            anim_lines.push(format!(
                                "{warper} {} {}",
                                format_f64(dur),
                                kprops.join(" ")
                            ));
                        }
                    }
                    _ => {}
                }
            }
            return;
        }
    }

    if !params.is_empty() {
        diagnostics.push(ConvertDiagnostic {
            file: file.to_string(),
            line,
            severity: ConvertSeverity::Warning,
            message: format!("transform `{name}` 带有参数，已降级为普通姿势/动画并保留参数注释。"),
        });
    }

    let has_interp = atl
        .iter()
        .any(|s| matches!(s, AtlStmt::Interpolate { .. } | AtlStmt::Pause(_) | AtlStmt::Repeat(_)));
    if !has_interp {
        let mut scale = 0.0f64;
        let mut xcenter = 0.5f64;
        let mut ycenter = 1.0f64;
        let mut xa = None;
        let mut ya = None;
        for stmt in atl {
            if let AtlStmt::Properties(props) = stmt {
                for (k, v) in props {
                    if let Some(n) = expr_as_f64_opt(v) {
                        match k.as_str() {
                            "zoom" | "scale" => scale = n,
                            "xcenter" | "xalign" => xcenter = n,
                            "ycenter" | "yalign" => ycenter = n,
                            "xanchor" => xa = Some(n),
                            "yanchor" => ya = Some(n),
                            _ => {}
                        }
                    }
                }
            }
        }
        let anchor = xy_to_anchor(xa.unwrap_or(0.5), ya.unwrap_or(0.5));
        pose_lines.push(format!(
            "{name}: scale={} xcenter={} ycenter={} anchor={anchor}",
            format_f64(scale),
            format_f64(xcenter),
            format_f64(ycenter)
        ));
    } else {
        anim_lines.push(name.to_string());
        for stmt in atl {
            match stmt {
                AtlStmt::Properties(props) => {
                    for (k, v) in props {
                        if let Some(n) = expr_as_f64_opt(v) {
                            let (sk, sv) = map_rpy_anim_prop_to_sks(k, n);
                            anim_lines.push(format!("{sk}{}", format_signed_f64(sv)));
                        }
                    }
                }
                AtlStmt::Pause(dur) => {
                    let d = expr_as_f64_opt(dur).unwrap_or(0.2);
                    anim_lines.push(format!("hold {}", format_f64(d)));
                }
                AtlStmt::Interpolate {
                    warper,
                    duration,
                    properties,
                } => {
                    let d = expr_as_f64_opt(duration).unwrap_or(0.2);
                    let w = match warper.as_str() {
                        "ease" | "easein" | "easeout" | "linear" => warper.as_str(),
                        _ => "ease",
                    };
                    let mut parts = Vec::new();
                    for (k, v) in properties {
                        if let Some(n) = expr_as_f64_opt(v) {
                            let (sk, sv) = map_rpy_anim_prop_to_sks(k, n);
                            parts.push(format!("{sk}{}", format_signed_f64(sv)));
                        }
                    }
                    if parts.is_empty() {
                        anim_lines.push(format!("hold {}", format_f64(d)));
                    } else {
                        anim_lines.push(format!("{w} {} {}", format_f64(d), parts.join(" ")));
                    }
                }
                AtlStmt::Repeat(_) => {
                    diagnostics.push(ConvertDiagnostic {
                        file: file.to_string(),
                        line,
                        severity: ConvertSeverity::Warning,
                        message: format!("transform `{name}` 的 ATL `repeat` 在 SKS 动画定义中由调用侧 `repeat N` 控制。"),
                    });
                }
            }
        }
    }
}

fn extract_sks_configs_from_python(
    py_raw: &str,
    recognized: &[RecognizedConfigStmt],
) -> Vec<String> {
    let mut lines = Vec::new();
    for raw_line in py_raw.lines() {
        if let Some(meta) = extract_meta_from_line(raw_line, SAKI_META_PREFIX) {
            if let Some(cfg) = meta.strip_prefix("sks-config ") {
                lines.push(cfg.to_string());
            }
        }
    }
    if lines.is_empty() && !recognized.is_empty() {
        for r in recognized {
            match r {
                RecognizedConfigStmt::ConfigField { key, value } => {
                    let clean_k = key.strip_prefix("sks_").unwrap_or(key.as_str());
                    if let Expr::Str(s) = value {
                        lines.push(format!("{clean_k}: {s}"));
                    }
                }
                RecognizedConfigStmt::BuildField { key, value } if key == "name" => {
                    if let Expr::Str(s) = value {
                        lines.push(format!("game_title: {s}"));
                    }
                }
                _ => {}
            }
        }
    }
    lines
}

struct RpyToSksCtx<'a> {
    out_rel: &'a str,
    opts: &'a ConvertOptions,
    nvl_speakers: &'a BTreeSet<String>,
    tracker: CommentTracker<'a>,
    raw_lines: Vec<&'a str>,
    synthetic_counter: usize,
    pending_helper_labels: Vec<String>,
    diagnostics: &'a mut Vec<ConvertDiagnostic>,
    active_nvl_kind: Option<&'static str>,
}

impl<'a> RpyToSksCtx<'a> {
    fn next_synth_id(&mut self) -> usize {
        self.synthetic_counter += 1;
        self.synthetic_counter
    }

    fn raw_line(&self, line_no: usize) -> &str {
        self.raw_lines
            .get(line_no.saturating_sub(1))
            .copied()
            .unwrap_or("")
    }

    fn warn(&mut self, line: usize, msg: impl Into<String>) {
        self.diagnostics.push(ConvertDiagnostic {
            file: self.out_rel.to_string(),
            line,
            severity: ConvertSeverity::Warning,
            message: msg.into(),
        });
    }

    fn info(&mut self, line: usize, msg: impl Into<String>) {
        self.diagnostics.push(ConvertDiagnostic {
            file: self.out_rel.to_string(),
            line,
            severity: ConvertSeverity::Info,
            message: msg.into(),
        });
    }
}

fn convert_rpy_story_to_sks(
    ast: &ScriptFile,
    src: &str,
    out_rel: &str,
    nvl_speakers: &BTreeSet<String>,
    opts: &ConvertOptions,
    diagnostics: &mut Vec<ConvertDiagnostic>,
) -> String {
    let mut ctx = RpyToSksCtx {
        out_rel,
        opts,
        nvl_speakers,
        tracker: CommentTracker::new(src, CommentDialect::Rpy, opts.preserve_comments),
        raw_lines: src.lines().collect(),
        synthetic_counter: 0,
        pending_helper_labels: Vec::new(),
        diagnostics,
        active_nvl_kind: None,
    };

    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < ast.statements.len() {
        let node = &ast.statements[idx];
        match &node.stmt {
            Stmt::Label { name, body } => {
                ctx.tracker
                    .flush_before(node.span.line, 0, &mut out, CommentDialect::Sks);
                if let Some(active) = ctx.active_nvl_kind.take() {
                    out.push(nvl_end_keyword(active).to_string());
                }
                if name.starts_with("__init_") {
                    ctx.warn(
                        node.span.line,
                        "Ren'Py `init:` 块在 SKS 中无直接对应块，内部语句已展开并保留注释。",
                    );
                    out.push(format!("// {RPY_META_PREFIX} init block {name}"));
                } else {
                    let mut hdr = format!("label {name}");
                    append_meta_and_comment(
                        &mut hdr,
                        None,
                        ctx.tracker.take_trailing(node.span.line),
                        CommentDialect::Sks,
                    );
                    out.push(hdr);
                }
                ctx.tracker.advance_past(node.span.line);
                emit_rpy_block_as_sks(body, &mut ctx, &mut out);
                if let Some(active) = ctx.active_nvl_kind.take() {
                    out.push(nvl_end_keyword(active).to_string());
                }
                if !ctx.pending_helper_labels.is_empty() {
                    let helpers = std::mem::take(&mut ctx.pending_helper_labels);
                    out.extend(helpers);
                }
            }
            _ => {
                let single = std::slice::from_ref(node);
                emit_rpy_block_as_sks(single, &mut ctx, &mut out);
            }
        }
        idx += 1;
    }

    if let Some(active) = ctx.active_nvl_kind.take() {
        out.push(nvl_end_keyword(active).to_string());
    }
    if !ctx.pending_helper_labels.is_empty() {
        let helpers = std::mem::take(&mut ctx.pending_helper_labels);
        out.extend(helpers);
    }
    ctx.tracker.flush_to_end(0, &mut out, CommentDialect::Sks);
    join_lines(out)
}

fn emit_rpy_block_as_sks(nodes: &[Node], ctx: &mut RpyToSksCtx<'_>, out: &mut Vec<String>) {
    let mut i = 0usize;
    while i < nodes.len() {
        let node = &nodes[i];
        let line_no = node.span.line;
        ctx.tracker
            .flush_before(line_no, 0, out, CommentDialect::Sks);

        // 1. 识别由 SKS 行内演出拆出的前置 `show` + `say`（含 `@saki-meta: from-say`）
        if let Stmt::Show { imspec, .. } = &node.stmt {
            let raw_show = ctx.raw_line(line_no).to_string();
            if let Some(meta) = extract_meta_from_line(&raw_show, SAKI_META_PREFIX) {
                if meta.split_whitespace().any(|t| t == "from-say") {
                    if let Some(next_node) = nodes.get(i + 1) {
                        if let Stmt::Say {
                            who: Some(speaker),
                            what,
                            ..
                        } = &next_node.stmt
                        {
                            if imspec.name.first().map(String::as_str) == Some(speaker.as_str()) {
                                let raw_say = ctx.raw_line(next_node.span.line).to_string();
                                let line = rebuild_sks_inline_say(
                                    speaker,
                                    imspec,
                                    &meta,
                                    what,
                                    None,
                                    &raw_say,
                                    ctx,
                                    next_node.span.line,
                                );
                                out.push(line);
                                ctx.tracker.advance_past(next_node.span.line);
                                i += 2;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        // 2. 识别 `scene-timer` 占位 `pause`，折叠回前一条 `scene`
        if let Stmt::Pause {
            duration: Some(dur_expr),
        } = &node.stmt
        {
            let raw = ctx.raw_line(line_no);
            if extract_meta_from_line(raw, SAKI_META_PREFIX)
                .is_some_and(|m| m.trim() == "scene-timer")
            {
                if let Some(d) = expr_as_f64_opt(dur_expr) {
                    if let Some(last) = out.last_mut() {
                        if last.starts_with("scene ") && !last.contains(" timer ") {
                            let timer_frag = format!(" timer {}", format_f64(d));
                            insert_before_sks_comment(last, &timer_frag);
                            ctx.tracker.advance_past(line_no);
                            i += 1;
                            continue;
                        }
                    }
                }
            }
        }

        // 3. 识别连续 Ren'Py `kind=nvl` 角色对白或 `nvl clear` 归组为 `nvlm ... endnvlm`
        if ctx.active_nvl_kind.is_none() && is_nvl_character_say(&node.stmt, ctx.nvl_speakers) {
            ctx.active_nvl_kind = Some("nvlm");
            out.push("nvlm".to_string());
        } else if ctx.active_nvl_kind.is_some()
            && matches!(node.stmt, Stmt::Say { .. })
            && !is_nvl_character_say(&node.stmt, ctx.nvl_speakers)
            && !is_plain_narration_in_explicit_nvl(ctx.active_nvl_kind)
        {
            // 若由 kind=nvl 隐式开启且遇到非 NVL 角色句，自动闭合 nvlm
            if let Some(kind) = ctx.active_nvl_kind.take() {
                out.push(nvl_end_keyword(kind).to_string());
            }
        }

        // 4. 若 `menu` 后还有后续语句，且任意选项没有以 jump/return 结尾，则插入汇合 label
        if let Stmt::Menu {
            name: _,
            caption,
            items,
        } = &node.stmt
        {
            let has_trailing = i + 1 < nodes.len();
            let menu_id = ctx.next_synth_id();
            let merge_label = if has_trailing
                && items.iter().any(|it| !branch_ends_with_terminator(&it.body))
            {
                Some(format!("__menu_{menu_id}_merge"))
            } else {
                None
            };

            if let Some((c_who, c_what)) = caption {
                let text = convert_text_rpy_to_sks(c_what, ctx.opts);
                let line = match c_who {
                    Some(w) => format!("{w} \"{}\"", escape_quoted_string(&text)),
                    None => format!("\"{}\"", escape_quoted_string(&text)),
                };
                out.push(line);
            }

            let mut menu_hdr = "menu".to_string();
            append_meta_and_comment(
                &mut menu_hdr,
                None,
                ctx.tracker.take_trailing(line_no),
                CommentDialect::Sks,
            );
            out.push(menu_hdr);
            ctx.tracker.advance_past(line_no);

            for (item_idx, item) in items.iter().enumerate() {
                let cap_text = convert_text_rpy_to_sks(&item.caption, ctx.opts);
                if let Some(cond) = &item.condition {
                    ctx.warn(
                        line_no,
                        format!(
                            "SKS `menu` 不支持选项级 `if` 条件（{}），已写入注释元数据。",
                            format_expr_rpy(cond)
                        ),
                    );
                    out.push(format!("// {RPY_META_PREFIX} menu-if {}", format_expr_rpy(cond)));
                }
                if let [Node {
                    stmt:
                        Stmt::Jump {
                            target,
                            expression: false,
                        },
                    ..
                }] = item.body.as_slice()
                {
                    out.push(format!(
                        "\"{}\" {target}",
                        escape_quoted_string(&cap_text)
                    ));
                } else {
                    let helper_label = format!("__menu_{menu_id}_{item_idx}");
                    out.push(format!(
                        "\"{}\" {helper_label}",
                        escape_quoted_string(&cap_text)
                    ));
                    let mut helper_lines = vec![format!("label {helper_label}")];
                    let mut sub_out = Vec::new();
                    emit_rpy_block_as_sks(&item.body, ctx, &mut sub_out);
                    helper_lines.extend(sub_out);
                    if !branch_ends_with_terminator(&item.body) {
                        if let Some(m) = &merge_label {
                            helper_lines.push(format!("jump {m}"));
                        } else {
                            helper_lines.push("return".to_string());
                        }
                    }
                    ctx.pending_helper_labels.push(String::new());
                    ctx.pending_helper_labels.extend(helper_lines);
                }
                if let Some(last_b) = item.body.last() {
                    ctx.tracker.advance_past(last_b.span.line);
                }
            }
            out.push("endmenu".to_string());

            if let Some(m) = merge_label {
                out.push(String::new());
                out.push(format!("label {m}"));
            }
            i += 1;
            continue;
        }

        // 5. 处理 `If`（单行 jump / 单句 say / 复杂多分支）
        if let Stmt::If { branches } = &node.stmt {
            emit_rpy_if_as_sks(branches, line_no, i + 1 < nodes.len(), ctx, out);
            i += 1;
            continue;
        }

        // 6. 常规单语句转换
        emit_single_rpy_stmt_as_sks(node, ctx, out);
        ctx.tracker.advance_past(line_no);
        i += 1;
    }
}

fn emit_rpy_if_as_sks(
    branches: &[(Option<Expr>, Vec<Node>)],
    line_no: usize,
    has_trailing: bool,
    ctx: &mut RpyToSksCtx<'_>,
    out: &mut Vec<String>,
) {
    // 情况 A：单分支 `if var:` / `if not var:` 且分支体为单条 `jump` 或单条 `say`（或 `show`+`say`）
    if branches.len() == 1 {
        if let (Some(cond_expr), body) = &branches[0] {
            if let Some((var, expected)) = extract_simple_bool_cond(cond_expr) {
                if let [Node {
                    stmt: Stmt::Jump { target, expression: false },
                    ..
                }] = body.as_slice()
                {
                    let mut line = format!(
                        "jump {target} if {var} {}",
                        if expected { "true" } else { "false" }
                    );
                    append_meta_and_comment(
                        &mut line,
                        None,
                        ctx.tracker.take_trailing(line_no),
                        CommentDialect::Sks,
                    );
                    out.push(line);
                    if let Some(last) = body.last() {
                        ctx.tracker.advance_past(last.span.line);
                    }
                    return;
                }
                if let [Node {
                    stmt: Stmt::Say { who, what, .. },
                    span,
                    ..
                }] = body.as_slice()
                {
                    let text = convert_text_rpy_to_sks(what, ctx.opts);
                    let bool_str = if expected { "true" } else { "false" };
                    let mut line = match who {
                        Some(w) => format!(
                            "{w} \"{}\" if {var} {bool_str}",
                            escape_quoted_string(&text)
                        ),
                        None => format!("\"{}\" if {var} {bool_str}", escape_quoted_string(&text)),
                    };
                    append_meta_and_comment(
                        &mut line,
                        None,
                        ctx.tracker.take_trailing(span.line),
                        CommentDialect::Sks,
                    );
                    out.push(line);
                    ctx.tracker.advance_past(span.line);
                    return;
                }
                if let [
                    Node {
                        stmt: Stmt::Show { imspec, .. },
                        span: show_span,
                        ..
                    },
                    Node {
                        stmt: Stmt::Say {
                            who: Some(speaker),
                            what,
                            ..
                        },
                        span: say_span,
                        ..
                    },
                ] = body.as_slice()
                {
                    if imspec.name.first().map(String::as_str) == Some(speaker.as_str()) {
                        let raw_say = ctx.raw_line(say_span.line).to_string();
                        let raw_show = ctx.raw_line(show_span.line).to_string();
                        let meta = extract_meta_from_line(&raw_show, SAKI_META_PREFIX).unwrap_or_default();
                        let line = rebuild_sks_inline_say(
                            speaker,
                            imspec,
                            &meta,
                            what,
                            Some((&var, expected)),
                            &raw_say,
                            ctx,
                            say_span.line,
                        );
                        out.push(line);
                        ctx.tracker.advance_past(say_span.line);
                        return;
                    }
                }
            }
        }
    }

    // 情况 B：多分支或复杂条件：抽取合成 label + 汇合 label，不静默丢代码
    let if_id = ctx.next_synth_id();
    let merge_label = if has_trailing || branches.iter().any(|(_, b)| !branch_ends_with_terminator(b)) {
        Some(format!("__if_{if_id}_merge"))
    } else {
        None
    };

    let mut all_simple = true;
    for (bi, (cond_opt, body)) in branches.iter().enumerate() {
        let branch_label = format!("__if_{if_id}_{bi}");
        match cond_opt {
            Some(c) => {
                if let Some((var, expected)) = extract_simple_bool_cond(c) {
                    out.push(format!(
                        "jump {branch_label} if {var} {}",
                        if expected { "true" } else { "false" }
                    ));
                } else {
                    all_simple = false;
                    let cond_str = format_expr_rpy(c);
                    ctx.warn(
                        line_no,
                        format!(
                            "SKS 仅支持单布尔变量条件 `if <var> true/false`，复杂条件 `{cond_str}` 已降级为合成标签 + 注释元数据。"
                        ),
                    );
                    out.push(format!(
                        "// {RPY_META_PREFIX} if {cond_str} -> {branch_label}"
                    ));
                }
            }
            None => {
                if all_simple {
                    out.push(format!("jump {branch_label}"));
                } else {
                    out.push(format!("// {RPY_META_PREFIX} else -> {branch_label}"));
                }
            }
        }

        let mut helper = vec![format!("label {branch_label}")];
        let mut sub_out = Vec::new();
        emit_rpy_block_as_sks(body, ctx, &mut sub_out);
        helper.extend(sub_out);
        if !branch_ends_with_terminator(body) {
            if let Some(m) = &merge_label {
                helper.push(format!("jump {m}"));
            }
        }
        ctx.pending_helper_labels.push(String::new());
        ctx.pending_helper_labels.extend(helper);
        if let Some(last) = body.last() {
            ctx.tracker.advance_past(last.span.line);
        }
    }

    if let Some(m) = merge_label {
        if all_simple {
            out.push(format!("jump {m}"));
        }
        out.push(String::new());
        out.push(format!("label {m}"));
    }
}

fn emit_single_rpy_stmt_as_sks(
    node: &Node,
    ctx: &mut RpyToSksCtx<'_>,
    out: &mut Vec<String>,
) {
    let line_no = node.span.line;
    let raw_line = ctx.raw_line(line_no).to_string();
    let saki_meta = extract_meta_from_line(&raw_line, SAKI_META_PREFIX);
    let trailing = ctx.tracker.take_trailing(line_no);

    match &node.stmt {
        Stmt::Jump { target, expression } => {
            if *expression {
                ctx.warn(
                    line_no,
                    format!("SKS 不支持动态 `jump expression {target}`，已降级输出并写入元数据。"),
                );
                let mut line = format!("jump {target}");
                append_meta_and_comment(
                    &mut line,
                    Some(&format!("{RPY_META_PREFIX} jump expression {target}")),
                    trailing,
                    CommentDialect::Sks,
                );
                out.push(line);
            } else {
                let mut line = format!("jump {target}");
                append_meta_and_comment(&mut line, None, trailing, CommentDialect::Sks);
                out.push(line);
            }
        }
        Stmt::Call { target, expression } => {
            ctx.warn(
                line_no,
                format!("Ren'Py `call {target}` 在 SKS 中无调用栈对应语句，已降级为 `jump {target}` 并写入 @rpy-meta。"),
            );
            let meta_msg = if *expression {
                format!("{RPY_META_PREFIX} call expression {target}")
            } else {
                format!("{RPY_META_PREFIX} call {target}")
            };
            let mut line = if target.starts_with("screen:") {
                format!("// {meta_msg}")
            } else {
                format!("jump {target}")
            };
            if !target.starts_with("screen:") {
                append_meta_and_comment(&mut line, Some(&meta_msg), trailing, CommentDialect::Sks);
            }
            out.push(line);
        }
        Stmt::Return { expr } => {
            let mut line = "return".to_string();
            let meta = expr
                .as_ref()
                .map(|e| format!("{RPY_META_PREFIX} return {}", format_expr_rpy(e)));
            if meta.is_some() {
                ctx.info(line_no, "SKS `return` 不带返回值，已通过 @rpy-meta 保留。");
            }
            append_meta_and_comment(&mut line, meta.as_deref(), trailing, CommentDialect::Sks);
            out.push(line);
        }
        Stmt::Scene {
            imspec,
            layer,
            with_expr,
            atl,
        } => {
            if let Some(meta) = saki_meta.as_deref() {
                if meta == "cg" || meta.starts_with("cg ") {
                    let mut line = rebuild_sks_cg_from_meta(imspec.as_ref(), with_expr.as_ref(), meta);
                    append_meta_and_comment(&mut line, None, trailing, CommentDialect::Sks);
                    out.push(line);
                    return;
                }
                if let Some(scene_meta) = meta.strip_prefix("scene ") {
                    let mut line = rebuild_sks_scene_from_meta(
                        imspec.as_ref(),
                        with_expr.as_ref(),
                        scene_meta,
                    );
                    append_meta_and_comment(&mut line, None, trailing, CommentDialect::Sks);
                    out.push(line);
                    return;
                }
            }

            let bg = match imspec {
                None => "#000000".to_string(),
                Some(spec) => {
                    let joined = spec.name.join(" ");
                    if let Some(hex_val) = extract_solid_hex(&joined) {
                        hex_val
                    } else if joined == "black" {
                        "#000000".to_string()
                    } else if joined == "white" {
                        "#ffffff".to_string()
                    } else {
                        joined
                    }
                }
            };
            let mut line = format!("scene {bg}");
            let mut rpy_metas = Vec::new();
            if let Some(we) = with_expr {
                let (sks_tr, extra_meta) = map_rpy_with_to_sks(we);
                let _ = write!(line, " with {sks_tr}");
                if let Some(em) = extra_meta {
                    rpy_metas.push(em);
                }
            }
            if let Some(ly) = layer {
                rpy_metas.push(format!("onlayer={ly}"));
                ctx.warn(line_no, format!("SKS `scene` 不支持自定义层 `onlayer {ly}`，已写入 @rpy-meta。"));
            }
            if !atl.is_empty() {
                rpy_metas.push(format!("atl_stmts={}", atl.len()));
                ctx.warn(line_no, "Ren'Py `scene` 内联 ATL 块无法 1:1 转为 SKS，已写入 @rpy-meta。");
            }
            let meta_opt = if rpy_metas.is_empty() {
                None
            } else {
                Some(format!("{RPY_META_PREFIX} {}", rpy_metas.join(" ")))
            };
            append_meta_and_comment(&mut line, meta_opt.as_deref(), trailing, CommentDialect::Sks);
            out.push(line);
        }
        Stmt::Show {
            imspec,
            with_expr,
            atl,
        } => {
            let mut line = rebuild_sks_show(imspec, saki_meta.as_deref());
            let mut rpy_metas = Vec::new();
            if let Some(we) = with_expr {
                if !is_shake_expr(we) {
                    rpy_metas.push(format!("with={}", format_expr_rpy(we)));
                    ctx.info(line_no, "SKS `show` 不带独立 `with` 过渡，已记录在 @rpy-meta。");
                }
            }
            if !atl.is_empty() {
                rpy_metas.push(format!("atl_stmts={}", atl.len()));
                ctx.warn(line_no, "Ren'Py `show` 内联 ATL 块无法 1:1 转为 SKS，已写入 @rpy-meta。");
            }
            let meta_opt = if rpy_metas.is_empty() {
                None
            } else {
                Some(format!("{RPY_META_PREFIX} {}", rpy_metas.join(" ")))
            };
            append_meta_and_comment(&mut line, meta_opt.as_deref(), trailing, CommentDialect::Sks);
            out.push(line);
            if let Some(we) = with_expr.as_ref().filter(|e| is_shake_expr(e)) {
                let _ = we;
                out.push("shake".to_string());
            }
        }
        Stmt::ShowLayer { layer, at, atl } => {
            let at_s: Vec<String> = at.iter().map(format_expr_rpy).collect();
            ctx.warn(
                line_no,
                format!("Ren'Py `show layer {layer}` 在 SKS 中无直接等价命令，已降级为注释。"),
            );
            out.push(format!(
                "// {RPY_META_PREFIX} show layer {layer} at [{}] (atl={})",
                at_s.join(", "),
                atl.len()
            ));
        }
        Stmt::Hide {
            name,
            layer,
            with_expr,
        } => {
            let ch = name.first().cloned().unwrap_or_default();
            let mut line = format!("hide {ch}");
            let mut rpy_metas = Vec::new();
            match with_expr {
                Some(Expr::None) => line.push_str(" immediate"),
                Some(other) => {
                    rpy_metas.push(format!("with={}", format_expr_rpy(other)));
                    ctx.info(line_no, "SKS `hide` 仅支持 `immediate`（等价 `with None`），其余过渡已记录到 @rpy-meta。");
                }
                None => {}
            }
            if let Some(ly) = layer {
                rpy_metas.push(format!("onlayer={ly}"));
            }
            let meta_opt = if rpy_metas.is_empty() {
                None
            } else {
                Some(format!("{RPY_META_PREFIX} {}", rpy_metas.join(" ")))
            };
            append_meta_and_comment(&mut line, meta_opt.as_deref(), trailing, CommentDialect::Sks);
            out.push(line);
        }
        Stmt::With { expr } => {
            if is_shake_expr(expr) {
                let mut line = "shake".to_string();
                if let Some(meta) = saki_meta.as_deref().and_then(|m| m.strip_prefix("shake ")) {
                    for tok in meta.split_whitespace() {
                        if let Some(d) = tok.strip_prefix("duration=") {
                            let _ = write!(line, " duration {d}");
                        } else if let Some(i) = tok.strip_prefix("intensity=") {
                            let _ = write!(line, " intensity {i}");
                        } else if let Some(t) = tok.strip_prefix("target=") {
                            let _ = write!(line, " target {t}");
                        }
                    }
                }
                append_meta_and_comment(&mut line, None, trailing, CommentDialect::Sks);
                out.push(line);
            } else if matches!(expr, Expr::Ident(id) if id == "dissolve" || id == "fade") {
                // 若前一行是未带 `with` 的 `scene`，折叠为其 `with` 修饰符
                if let Some(last) = out.last_mut() {
                    if last.starts_with("scene ") && !last.contains(" with ") {
                        let tr = match expr {
                            Expr::Ident(id) if id == "dissolve" => "diss",
                            Expr::Ident(id) => id.as_str(),
                            _ => "diss",
                        };
                        insert_before_sks_comment(last, &format!(" with {tr}"));
                        return;
                    }
                }
                ctx.warn(
                    line_no,
                    format!("独立 `with {}` 在 SKS 中无独立语法，已降级为注释元数据。", format_expr_rpy(expr)),
                );
                out.push(format!("// {RPY_META_PREFIX} with {}", format_expr_rpy(expr)));
            } else {
                ctx.warn(
                    line_no,
                    format!("Ren'Py `with {}` 在 SKS 中无直接等价语法，已降级为注释元数据。", format_expr_rpy(expr)),
                );
                out.push(format!("// {RPY_META_PREFIX} with {}", format_expr_rpy(expr)));
            }
        }
        Stmt::Play {
            channel,
            file,
            fadein,
            fadeout,
            looping,
            volume,
        } => {
            let file_val = match expr_to_string_opt(file) {
                Some(s) => s,
                None => format_expr_rpy(file),
            };
            let sks_ch = if channel == "audio" {
                ctx.info(line_no, "Ren'Py `play audio` 已映射为 SKS `play sound`。");
                "sound"
            } else if channel == "music" || channel == "sound" {
                channel.as_str()
            } else {
                ctx.warn(
                    line_no,
                    format!("音频通道 `{channel}` 已降级映射为 `sound`。"),
                );
                "sound"
            };
            let mut line = format!("play {sks_ch} {file_val}");
            if sks_ch == "sound" && *looping == Some(true) {
                line.push_str(" loop");
            }
            let mut meta = Vec::new();
            if let Some(fi) = fadein {
                meta.push(format!("fadein={}", format_expr_rpy(fi)));
            }
            if let Some(fo) = fadeout {
                meta.push(format!("fadeout={}", format_expr_rpy(fo)));
            }
            if let Some(v) = volume {
                meta.push(format!("volume={}", format_expr_rpy(v)));
            }
            let meta_opt = if meta.is_empty() {
                None
            } else {
                Some(format!("{RPY_META_PREFIX} {}", meta.join(" ")))
            };
            append_meta_and_comment(&mut line, meta_opt.as_deref(), trailing, CommentDialect::Sks);
            out.push(line);
        }
        Stmt::Stop { channel, fadeout } => {
            let sks_ch = match channel.as_str() {
                "music" | "sound" | "voice" => channel.as_str(),
                "audio" => {
                    ctx.info(line_no, "Ren'Py `stop audio` 已映射为 SKS `stop sound`。");
                    "sound"
                }
                other => {
                    ctx.warn(line_no, format!("音频通道 `stop {other}` 已降级映射为 `stop sound`。"));
                    "sound"
                }
            };
            let mut line = format!("stop {sks_ch}");
            let meta = fadeout
                .as_ref()
                .map(|f| format!("{RPY_META_PREFIX} fadeout={}", format_expr_rpy(f)));
            append_meta_and_comment(&mut line, meta.as_deref(), trailing, CommentDialect::Sks);
            out.push(line);
        }
        Stmt::Queue {
            channel,
            file,
            looping,
        } => {
            ctx.warn(
                line_no,
                "SKS 暂不支持 `queue` 队列指令，已降级为注释元数据。",
            );
            out.push(format!(
                "// {RPY_META_PREFIX} queue {channel} {}{}",
                format_expr_rpy(file),
                if *looping == Some(true) { " loop" } else { "" }
            ));
        }
        Stmt::Voice { file } => {
            let vf = expr_to_string_opt(file).unwrap_or_else(|| format_expr_rpy(file));
            let mut line = format!("voice {vf}");
            append_meta_and_comment(&mut line, None, trailing, CommentDialect::Sks);
            out.push(line);
        }
        Stmt::VoiceSustain => {
            ctx.info(line_no, "`voice sustain` 在 SKS 中已保留为注释元数据。");
            out.push(format!("// {RPY_META_PREFIX} voice sustain"));
        }
        Stmt::Window { mode } => {
            ctx.info(line_no, format!("`window {mode}` 在 SKS 中由对白系统自动控制，已保留注释元数据。"));
            out.push(format!("// {RPY_META_PREFIX} window {mode}"));
        }
        Stmt::Pause { duration } => {
            let mut line = match duration {
                Some(d) => {
                    let val = expr_as_f64_opt(d).unwrap_or(0.5);
                    if val <= 0.0 {
                        ctx.warn(line_no, "SKS `pause` 要求正数时长，已调整为 0.1。");
                        "pause 0.1".to_string()
                    } else {
                        format!("pause {}", format_f64(val))
                    }
                }
                None => {
                    ctx.warn(line_no, "Ren'Py 无参数 `pause`（等待点击）在 SKS 中映射为 `pause 0.5` + 元数据。");
                    format!("pause 0.5 // {RPY_META_PREFIX} pause_click")
                }
            };
            if duration.is_some() {
                append_meta_and_comment(&mut line, None, trailing, CommentDialect::Sks);
            }
            out.push(line);
        }
        Stmt::NvlMode { mode, end } => {
            if mode == "clear" {
                if let Some(active) = ctx.active_nvl_kind.take() {
                    out.push(nvl_end_keyword(active).to_string());
                } else {
                    out.push("nvlm".to_string());
                    ctx.active_nvl_kind = Some("nvlm");
                }
                return;
            }
            if !*end {
                let sks_kind = if let Some(m) = saki_meta
                    .as_deref()
                    .and_then(|s| s.strip_prefix("sks-nvl="))
                {
                    let base = m.split(':').next().unwrap_or(m);
                    match base {
                        "nvlm" => "nvlm",
                        "nvln" => "nvln",
                        _ => "nvl",
                    }
                } else if mode == "nvl" {
                    "nvl"
                } else {
                    "nvln"
                };
                ctx.active_nvl_kind = Some(sks_kind);
                let mut line = if let Some(m) = saki_meta
                    .as_deref()
                    .and_then(|s| s.strip_prefix("sks-nvl="))
                {
                    m.replace(':', " ").replacen("style ", "style:", 4).replacen("layout ", "layout:", 4)
                } else {
                    sks_kind.to_string()
                };
                // 规范恢复 `nvl replace preserve style:x`
                if let Some(m) = saki_meta.as_deref().and_then(|s| s.strip_prefix("sks-nvl=")) {
                    let mut parts = Vec::new();
                    let mut segs = m.split(':');
                    if let Some(first) = segs.next() {
                        parts.push(first.to_string());
                    }
                    let rest: Vec<&str> = segs.collect();
                    let mut ri = 0usize;
                    while ri < rest.len() {
                        if matches!(rest[ri], "style" | "layout") && ri + 1 < rest.len() {
                            parts.push(format!("{}:{}", rest[ri], rest[ri + 1]));
                            ri += 2;
                        } else {
                            parts.push(rest[ri].to_string());
                            ri += 1;
                        }
                    }
                    line = parts.join(" ");
                }
                append_meta_and_comment(&mut line, None, trailing, CommentDialect::Sks);
                out.push(line);
            } else {
                let active = ctx.active_nvl_kind.take().unwrap_or(match mode.as_str() {
                    "nvl" => "nvl",
                    _ => "nvln",
                });
                let mut line = nvl_end_keyword(active).to_string();
                append_meta_and_comment(&mut line, None, trailing, CommentDialect::Sks);
                out.push(line);
            }
        }
        Stmt::Say { who, what, with_expr } => {
            let text = convert_text_rpy_to_sks(what, ctx.opts);
            let mut line = match who {
                Some(w) => format!("{w} \"{}\"", escape_quoted_string(&text)),
                None => format!("\"{}\"", escape_quoted_string(&text)),
            };
            if let Some(m) = saki_meta.as_deref() {
                for tok in m.split_whitespace() {
                    if let Some(tag) = tok.strip_prefix("tag=") {
                        let _ = write!(line, " {tag}");
                    } else if let Some(tail) = tok.strip_prefix("tail=") {
                        for part in tail.split(',') {
                            if let Some(an) = part.strip_prefix("an=") {
                                let _ = write!(line, " an {an}");
                            } else if let Some(rep) = part.strip_prefix("repeat=") {
                                let _ = write!(line, " repeat {rep}");
                            } else {
                                let _ = write!(line, " {part}");
                            }
                        }
                    }
                }
            }
            if let Some(we) = with_expr.as_ref().filter(|e| !is_shake_expr(e)) {
                let msg = format!("{RPY_META_PREFIX} with={}", format_expr_rpy(we));
                append_meta_and_comment(&mut line, Some(&msg), trailing, CommentDialect::Sks);
            } else {
                append_meta_and_comment(&mut line, None, trailing, CommentDialect::Sks);
            }
            out.push(line);
            if with_expr.as_ref().is_some_and(is_shake_expr) {
                out.push("shake".to_string());
            }
        }
        Stmt::Dollar { code, parsed } => {
            if let Some(meta) = saki_meta.as_deref() {
                if let Some(rest) = restore_sks_stmt_from_meta(meta) {
                    let mut line = rest;
                    append_meta_and_comment(&mut line, None, trailing, CommentDialect::Sks);
                    out.push(line);
                    return;
                }
            }
            match parsed {
                DollarStmt::Assign {
                    target,
                    value: Expr::Bool(b),
                } => {
                    let mut line = format!("bool {target} {}", if *b { "true" } else { "false" });
                    append_meta_and_comment(&mut line, None, trailing, CommentDialect::Sks);
                    out.push(line);
                }
                _ => {
                    ctx.warn(
                        line_no,
                        format!("Ren'Py Python 语句 `$ {code}` 在 SKS 中无直接等价命令，已降级为注释。"),
                    );
                    out.push(format!("// {RPY_META_PREFIX} $ {code}"));
                }
            }
        }
        Stmt::Default { target, value } => {
            if let Expr::Bool(b) = value {
                out.push(format!(
                    "bool {target} {} // {RPY_META_PREFIX} default",
                    if *b { "true" } else { "false" }
                ));
            } else {
                ctx.warn(
                    line_no,
                    format!("Ren'Py `default {target} = ...` 非布尔默认值，已降级为注释元数据。"),
                );
                out.push(format!(
                    "// {RPY_META_PREFIX} default {target} = {}",
                    format_expr_rpy(value)
                ));
            }
        }
        Stmt::Define { target, value, .. } => {
            if let Some(ch_line) =
                try_convert_define_to_sks_char(target, value, &raw_line, &BTreeSet::new(), ctx.opts)
            {
                ctx.info(
                    line_no,
                    format!("剧情文件内 `define {target} = Character(...)` 已注释保留，建议放到 configs/characters.sks。"),
                );
                out.push(format!("// {RPY_META_PREFIX} chara {ch_line}"));
            } else {
                ctx.warn(
                    line_no,
                    format!("Ren'Py `define {target}` 在 SKS 剧情文件中无直接等价语句，已降级为注释。"),
                );
                out.push(format!(
                    "// {RPY_META_PREFIX} define {target} = {}",
                    format_expr_rpy(value)
                ));
            }
        }
        Stmt::While { condition, body } => {
            ctx.warn(
                line_no,
                format!(
                    "SKS 不支持 `while {}:` 循环，已降级为注释并展开循环体一次。",
                    format_expr_rpy(condition)
                ),
            );
            out.push(format!(
                "// {RPY_META_PREFIX} while {}",
                format_expr_rpy(condition)
            ));
            emit_rpy_block_as_sks(body, ctx, out);
        }
        Stmt::PythonBlock { raw, .. } => {
            ctx.warn(line_no, "Ren'Py `python:` 块在 SKS 中不支持，已降级为注释元数据。");
            out.push(format!("// {RPY_META_PREFIX} python:"));
            for l in raw.lines() {
                out.push(format!("//   {l}"));
            }
        }
        Stmt::ScreenDecl(decl) => {
            ctx.warn(
                line_no,
                format!("Ren'Py `screen {}` 在 SKS 中不支持，已降级为注释占位。", decl.name),
            );
            out.push(format!("// {RPY_META_PREFIX} screen {}", decl.name));
        }
        Stmt::StyleDecl { name } => {
            ctx.warn(
                line_no,
                format!("Ren'Py `style {name}` 在 SKS 中不支持，已降级为注释占位。"),
            );
            out.push(format!("// {RPY_META_PREFIX} style {name}"));
        }
        Stmt::ImageDef { name, .. } => {
            ctx.warn(
                line_no,
                format!("Ren'Py `image {}` 在 SKS 中由目录资源自动解析，已保留注释占位。", name.join(" ")),
            );
            out.push(format!("// {RPY_META_PREFIX} image {}", name.join(" ")));
        }
        Stmt::LayeredImageDef(d) => {
            ctx.warn(
                line_no,
                format!("Ren'Py `layeredimage {}` 在 SKS 中由立绘目录约定驱动，已保留注释占位。", d.name),
            );
            out.push(format!("// {RPY_META_PREFIX} layeredimage {}", d.name));
        }
        Stmt::TransformDef { name, .. } => {
            ctx.warn(
                line_no,
                format!("`transform {name}` 位于剧情文件内，已注释占位。"),
            );
            out.push(format!("// {RPY_META_PREFIX} transform {name}"));
        }
        Stmt::WebText { .. } => {
            ctx.warn(line_no, "Ren'Py `web text` 在 SKS 中已降级为注释元数据。");
            out.push(format!("// {RPY_META_PREFIX} web text"));
        }
        Stmt::Pass => {
            if let Some(t) = trailing {
                out.push(format!("// {t}"));
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn rebuild_sks_inline_say(
    speaker: &str,
    imspec: &ImageSpec,
    meta: &str,
    what: &str,
    condition: Option<(&str, bool)>,
    raw_say_line: &str,
    ctx: &mut RpyToSksCtx<'_>,
    say_line_no: usize,
) -> String {
    let mut parts = vec![speaker.to_string()];

    // 检查是否有时序差分 `timed-expr=start,delay,end`
    let mut timed_expr: Option<String> = None;
    let mut show_expr_override: Option<String> = None;
    let mut anim: Option<String> = None;
    let mut repeat: Option<String> = None;
    for tok in meta.split_whitespace() {
        if let Some(te) = tok.strip_prefix("timed-expr=") {
            timed_expr = Some(te.to_string());
        } else if let Some(se) = tok.strip_prefix("show-expr=") {
            show_expr_override = Some(se.replace('+', " "));
        } else if let Some(an) = tok.strip_prefix("an=") {
            anim = Some(an.to_string());
        } else if let Some(rep) = tok.strip_prefix("repeat=") {
            repeat = Some(rep.to_string());
        }
    }

    if let Some(te) = &timed_expr {
        parts.push(format!("[{te}]"));
        for tok in imspec.name.iter().skip(1) {
            if tok.contains("pose") {
                parts.push(tok.clone());
            }
        }
    } else {
        for tok in imspec.name.iter().skip(1) {
            if show_expr_override.is_some() && !tok.contains("pose") {
                continue;
            }
            parts.push(tok.clone());
        }
        if let Some(se) = show_expr_override {
            parts.push(se);
        }
    }

    let at_strs: Vec<String> = imspec.at.iter().map(format_expr_rpy).collect();
    let pos_only: Vec<String> = at_strs
        .into_iter()
        .filter(|a| anim.as_deref() != Some(a.as_str()))
        .collect();
    if let Some(p) = pos_only.first() {
        parts.push("at".into());
        parts.push(p.clone());
    }
    if let Some(a) = anim {
        parts.push("an".into());
        parts.push(a);
    }
    if let Some(r) = repeat {
        parts.push("repeat".into());
        parts.push(r);
    }

    let text = convert_text_rpy_to_sks(what, ctx.opts);
    parts.push(format!("\"{}\"", escape_quoted_string(&text)));

    if let Some(say_meta) = extract_meta_from_line(raw_say_line, SAKI_META_PREFIX) {
        for tok in say_meta.split_whitespace() {
            if let Some(tag) = tok.strip_prefix("tag=") {
                parts.push(tag.to_string());
            } else if let Some(api_tok) = tok.strip_prefix("inline-api=") {
                parts.push(api_tok.to_string());
            } else if let Some(tail) = tok.strip_prefix("tail=") {
                for p in tail.split(',') {
                    if let Some(an) = p.strip_prefix("an=") {
                        parts.push("an".into());
                        parts.push(an.to_string());
                    } else if let Some(rep) = p.strip_prefix("repeat=") {
                        parts.push("repeat".into());
                        parts.push(rep.to_string());
                    } else {
                        parts.push(p.to_string());
                    }
                }
            }
        }
    }

    if let Some((var, expected)) = condition {
        parts.push("if".into());
        parts.push(var.to_string());
        parts.push(if expected { "true".into() } else { "false".into() });
    }

    let mut line = parts.join(" ");
    append_meta_and_comment(
        &mut line,
        None,
        ctx.tracker.take_trailing(say_line_no),
        CommentDialect::Sks,
    );
    line
}

fn rebuild_sks_show(imspec: &ImageSpec, meta: Option<&str>) -> String {
    let ch = imspec.name.first().cloned().unwrap_or_default();
    let mut parts = vec!["show".to_string(), ch];

    let mut show_expr_override: Option<String> = None;
    let mut anim: Option<String> = None;
    let mut repeat: Option<String> = None;
    if let Some(m) = meta {
        for tok in m.split_whitespace() {
            if let Some(se) = tok.strip_prefix("show-expr=") {
                show_expr_override = Some(se.replace('+', " "));
            } else if let Some(an) = tok.strip_prefix("an=") {
                anim = Some(an.to_string());
            } else if let Some(rep) = tok.strip_prefix("repeat=") {
                repeat = Some(rep.to_string());
            }
        }
    }

    for tok in imspec.name.iter().skip(1) {
        if show_expr_override.is_some() && !tok.contains("pose") {
            continue;
        }
        parts.push(tok.clone());
    }
    if let Some(se) = show_expr_override {
        parts.push(se);
    }

    let at_strs: Vec<String> = imspec.at.iter().map(format_expr_rpy).collect();
    if anim.is_none() && at_strs.len() >= 2 {
        parts.push("at".into());
        parts.push(at_strs[0].clone());
        parts.push("an".into());
        parts.push(at_strs[1].clone());
    } else {
        let pos_only: Vec<String> = at_strs
            .into_iter()
            .filter(|a| anim.as_deref() != Some(a.as_str()))
            .collect();
        if let Some(p) = pos_only.first() {
            parts.push("at".into());
            parts.push(p.clone());
        }
        if let Some(a) = anim {
            parts.push("an".into());
            parts.push(a);
        }
    }
    if let Some(r) = repeat {
        parts.push("repeat".into());
        parts.push(r);
    }
    parts.join(" ")
}

fn rebuild_sks_cg_from_meta(
    imspec: Option<&ImageSpec>,
    with_expr: Option<&Expr>,
    meta: &str,
) -> String {
    let mut parts = vec!["cg".to_string()];
    let mut show_expr_override: Option<String> = None;
    let mut anim: Option<String> = None;
    let mut repeat: Option<String> = None;
    for tok in meta.split_whitespace() {
        if let Some(se) = tok.strip_prefix("show-expr=") {
            show_expr_override = Some(se.replace('+', " "));
        } else if let Some(an) = tok.strip_prefix("an=") {
            anim = Some(an.to_string());
        } else if let Some(rep) = tok.strip_prefix("repeat=") {
            repeat = Some(rep.to_string());
        }
    }
    if let Some(spec) = imspec {
        if let Some(ch) = spec.name.first() {
            parts.push(ch.clone());
        }
        for tok in spec.name.iter().skip(1) {
            if show_expr_override.is_some() && !tok.contains("pose") {
                continue;
            }
            parts.push(tok.clone());
        }
        if let Some(se) = show_expr_override {
            parts.push(se);
        }
        let at_strs: Vec<String> = spec.at.iter().map(format_expr_rpy).collect();
        let pos_only: Vec<String> = at_strs
            .into_iter()
            .filter(|a| anim.as_deref() != Some(a.as_str()))
            .collect();
        if let Some(p) = pos_only.first() {
            parts.push("at".into());
            parts.push(p.clone());
        }
    }
    if let Some(we) = with_expr {
        let (tr, _) = map_rpy_with_to_sks(we);
        parts.push("with".into());
        parts.push(tr);
    }
    if let Some(a) = anim {
        parts.push("an".into());
        parts.push(a);
    }
    if let Some(r) = repeat {
        parts.push("repeat".into());
        parts.push(r);
    }
    parts.join(" ")
}

fn rebuild_sks_scene_from_meta(
    imspec: Option<&ImageSpec>,
    with_expr: Option<&Expr>,
    scene_meta: &str,
) -> String {
    let mut parts = vec!["scene".to_string()];
    let mut layers: Option<String> = None;
    let mut timer: Option<String> = None;
    let mut anim: Option<String> = None;
    let mut repeat: Option<String> = None;
    let mut fx: Option<String> = None;

    if let Some(fx_idx) = scene_meta.find("fx=") {
        let fx_val = scene_meta[fx_idx + 3..].trim();
        if !fx_val.is_empty() {
            fx = Some(fx_val.to_string());
        }
    }
    let before_fx = match scene_meta.find("fx=") {
        Some(idx) => &scene_meta[..idx],
        None => scene_meta,
    };
    for tok in split_meta_tokens(before_fx) {
        if let Some(l) = tok.strip_prefix("layers=") {
            layers = Some(l.to_string());
        } else if let Some(t) = tok.strip_prefix("timer=") {
            timer = Some(t.to_string());
        } else if let Some(an) = tok.strip_prefix("an=") {
            anim = Some(an.to_string());
        } else if let Some(r) = tok.strip_prefix("repeat=") {
            repeat = Some(r.to_string());
        }
    }

    if let Some(ls) = layers {
        parts.push(ls);
    } else if let Some(spec) = imspec {
        let joined = spec.name.join(" ");
        parts.push(extract_solid_hex(&joined).unwrap_or(joined));
    }
    if let Some(t) = timer {
        parts.push("timer".into());
        parts.push(t);
    }
    if let Some(we) = with_expr {
        let (tr, _) = map_rpy_with_to_sks(we);
        parts.push("with".into());
        parts.push(tr);
    }
    if let Some(a) = anim {
        parts.push("an".into());
        parts.push(a);
    }
    if let Some(r) = repeat {
        parts.push("repeat".into());
        parts.push(r);
    }
    if let Some(f) = fx {
        parts.push("fx".into());
        parts.push(f);
    }
    parts.join(" ")
}

fn restore_sks_stmt_from_meta(meta: &str) -> Option<String> {
    if let Some(rest) = meta.strip_prefix("movie ") {
        let mut tokens = split_meta_tokens(rest);
        if tokens.is_empty() {
            return None;
        }
        let file = tokens.remove(0);
        let mut out = vec!["movie".to_string(), file];
        for tok in tokens {
            if let Some(l) = tok.strip_prefix("layers=") {
                out.push(l.to_string());
            } else if let Some(t) = tok.strip_prefix("timer=") {
                out.push("timer".into());
                out.push(t.to_string());
            } else if let Some(w) = tok.strip_prefix("with=") {
                out.push("with".into());
                out.push(w.to_string());
            } else if let Some(a) = tok.strip_prefix("an=") {
                out.push("an".into());
                out.push(a.to_string());
            } else if let Some(r) = tok.strip_prefix("repeat=") {
                out.push("repeat".into());
                out.push(r.to_string());
            }
        }
        return Some(out.join(" "));
    }
    if let Some(rest) = meta.strip_prefix("anime ") {
        let mut out = vec!["anime".to_string()];
        for tok in rest.split_whitespace() {
            if let Some(w) = tok.strip_prefix("with=") {
                out.push("with".into());
                out.push(w.into());
            } else if let Some(t) = tok.strip_prefix("timer=") {
                out.push("timer".into());
                out.push(t.into());
            } else {
                out.push(tok.into());
            }
        }
        return Some(out.join(" "));
    }
    if meta == "stop anime"
        || meta == "hide canvas"
        || meta.starts_with("canvas ")
        || meta.starts_with("fx ")
        || meta.starts_with("achievement ")
        || meta.starts_with("api ")
    {
        return Some(meta.to_string());
    }
    None
}

// ==================== 5. 富文本与多语言双向转换 ====================

fn wants_single_language(opts: &ConvertOptions) -> Option<&str> {
    opts.lang
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("all"))
}

fn convert_text_sks_to_rpy(raw: &str, opts: &ConvertOptions) -> String {
    let selected = match wants_single_language(opts) {
        Some(lang) => resolve_localized_text(raw, lang, DEFAULT_SCRIPT_LANGUAGE),
        None => raw.to_string(),
    };
    let normalized = normalize_rich_closing_tags(&selected);
    convert_sks_rich_tags_to_rpy(&normalized)
}

fn convert_text_rpy_to_sks(raw: &str, opts: &ConvertOptions) -> String {
    let selected = match wants_single_language(opts) {
        Some(lang) => resolve_localized_text(raw, lang, DEFAULT_SCRIPT_LANGUAGE),
        None => raw.to_string(),
    };
    let sks_rich = convert_rpy_rich_tags_to_sks(&selected);
    if contains_sks_language_tags(&sks_rich) {
        normalize_localized_input_slashes(&sks_rich)
    } else {
        sks_rich
    }
}

fn convert_sks_rich_tags_to_rpy(input: &str) -> String {
    if !input.contains('[') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 8);
    let mut pos = 0usize;
    let bytes = input.as_bytes();
    while pos < bytes.len() {
        if bytes[pos] == b'[' {
            let rest = &input[pos..];
            if let Some(after) = rest.strip_prefix("[size=") {
                if let Some(close) = after.find(']') {
                    let mult = after[..close].trim().trim_start_matches('*');
                    let _ = write!(out, "{{size=*{mult}}}");
                    pos += "[size=".len() + close + 1;
                    continue;
                }
            }
            if rest.starts_with("[/size]") {
                out.push_str("{/size}");
                pos += "[/size]".len();
                continue;
            }
            if let Some(after) = rest.strip_prefix("[w=") {
                if let Some(close) = after.find(']') {
                    let dur = after[..close].trim();
                    let _ = write!(out, "{{w={dur}}}");
                    pos += "[w=".len() + close + 1;
                    continue;
                }
            }
            if rest.starts_with("[pass]") {
                out.push_str("{fast}");
                pos += "[pass]".len();
                continue;
            }
            if rest.starts_with("[/pass]") {
                out.push_str("{/fast}");
                pos += "[/pass]".len();
                continue;
            }
        }
        let ch = input[pos..].chars().next().unwrap();
        out.push(ch);
        pos += ch.len_utf8();
    }
    out
}

fn convert_rpy_rich_tags_to_sks(input: &str) -> String {
    if !input.contains('{') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 8);
    let mut pos = 0usize;
    let bytes = input.as_bytes();
    while pos < bytes.len() {
        if bytes[pos] == b'{' {
            let rest = &input[pos..];
            if let Some(after) = rest.strip_prefix("{size=") {
                if let Some(close) = after.find('}') {
                    let mult = after[..close].trim().trim_start_matches('*');
                    let _ = write!(out, "[size={mult}]");
                    pos += "{size=".len() + close + 1;
                    continue;
                }
            }
            if rest.starts_with("{/size}") {
                out.push_str("[/size]");
                pos += "{/size}".len();
                continue;
            }
            if let Some(after) = rest.strip_prefix("{w=") {
                if let Some(close) = after.find('}') {
                    let dur = after[..close].trim();
                    let _ = write!(out, "[w={dur}]");
                    pos += "{w=".len() + close + 1;
                    continue;
                }
            }
            if rest.starts_with("{w}") {
                out.push_str("[w=0.5]");
                pos += "{w}".len();
                continue;
            }
            if rest.starts_with("{fast}") {
                out.push_str("[pass]");
                pos += "{fast}".len();
                continue;
            }
            if rest.starts_with("{/fast}") {
                out.push_str("[/pass]");
                pos += "{/fast}".len();
                continue;
            }
        }
        let ch = input[pos..].chars().next().unwrap();
        out.push(ch);
        pos += ch.len_utf8();
    }
    out
}

fn contains_sks_language_tags(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find('/') {
        let slash = cursor + rel;
        let mut end = slash + 1;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
        {
            end += 1;
        }
        if end > slash + 1 && normalize_language_tag(&text[slash + 1..end]).is_some() {
            return true;
        }
        cursor = slash + 1;
    }
    false
}

// ==================== 6. 注释侧通道跟踪器 ====================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommentDialect {
    Sks,
    Rpy,
}

struct CommentTracker<'a> {
    lines: Vec<&'a str>,
    trailing: HashMap<usize, String>,
    cursor: usize,
    preserve: bool,
    src_dialect: CommentDialect,
}

impl<'a> CommentTracker<'a> {
    fn new(src: &'a str, src_dialect: CommentDialect, preserve: bool) -> Self {
        let lines: Vec<&'a str> = src.lines().collect();
        let mut trailing = HashMap::new();
        if preserve {
            for (idx, &raw) in lines.iter().enumerate() {
                let line_no = idx + 1;
                if let Some((code_part, comment_body)) = split_line_comment(raw, src_dialect) {
                    if !code_part.trim().is_empty() {
                        let cleaned = strip_embedded_meta(comment_body).trim();
                        if !cleaned.is_empty() {
                            trailing.insert(line_no, cleaned.to_string());
                        }
                    }
                }
            }
        }
        Self {
            lines,
            trailing,
            cursor: 1,
            preserve,
            src_dialect,
        }
    }

    fn take_trailing(&mut self, line_no: usize) -> Option<String> {
        if !self.preserve {
            return None;
        }
        self.trailing.remove(&line_no)
    }

    fn advance_past(&mut self, line_no: usize) {
        if self.cursor <= line_no {
            self.cursor = line_no + 1;
        }
    }

    fn flush_before(
        &mut self,
        target_line: usize,
        indent: usize,
        out: &mut Vec<String>,
        dst_dialect: CommentDialect,
    ) {
        if !self.preserve {
            return;
        }
        let pad = " ".repeat(indent);
        let limit = target_line.min(self.lines.len() + 1);
        while self.cursor < limit {
            let raw = self.lines[self.cursor - 1];
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                if out.last().is_some_and(|l| !l.is_empty()) {
                    out.push(String::new());
                }
            } else if let Some((code_part, comment_body)) =
                split_line_comment(raw, self.src_dialect)
            {
                if code_part.trim().is_empty() {
                    let body = normalize_comment_body(comment_body, self.src_dialect);
                    if !body.starts_with(SAKI_META_PREFIX) && !body.starts_with(RPY_META_PREFIX) {
                        let prefix = match dst_dialect {
                            CommentDialect::Sks => "//",
                            CommentDialect::Rpy => "#",
                        };
                        if body.is_empty() {
                            out.push(format!("{pad}{prefix}"));
                        } else {
                            out.push(format!("{pad}{prefix} {body}"));
                        }
                    }
                }
            }
            self.cursor += 1;
        }
    }

    fn flush_to_end(
        &mut self,
        indent: usize,
        out: &mut Vec<String>,
        dst_dialect: CommentDialect,
    ) {
        let total = self.lines.len() + 1;
        self.flush_before(total, indent, out, dst_dialect);
        while out.last().is_some_and(|l| l.is_empty()) {
            out.pop();
        }
    }
}

fn split_line_comment(line: &str, dialect: CommentDialect) -> Option<(&str, &str)> {
    match dialect {
        CommentDialect::Sks => {
            let code = strip_line_comment_outside_quotes(line);
            if code.len() < line.len() {
                let comment_start = line[code.len()..].find("//").map(|o| code.len() + o)?;
                Some((&line[..comment_start], &line[comment_start + 2..]))
            } else {
                None
            }
        }
        CommentDialect::Rpy => {
            let bytes = line.as_bytes();
            let mut i = 0usize;
            let mut quote: Option<u8> = None;
            while i < bytes.len() {
                let b = bytes[i];
                if let Some(q) = quote {
                    if b == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b == q {
                        quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'#' {
                    return Some((&line[..i], &line[i + 1..]));
                }
                i += 1;
            }
            None
        }
    }
}

fn normalize_comment_body(body: &str, src_dialect: CommentDialect) -> &str {
    let trimmed = body.trim();
    if src_dialect == CommentDialect::Sks {
        for marker in ["chara//", "pos//", "animation//", "config//", "label//"] {
            if let Some(rest) = trimmed.strip_prefix(marker) {
                return rest.trim();
            }
        }
    }
    trimmed
}

fn strip_embedded_meta(comment_body: &str) -> &str {
    let t = comment_body.trim();
    if let Some(rest) = t.strip_prefix(SAKI_META_PREFIX).or_else(|| t.strip_prefix(RPY_META_PREFIX)) {
        if let Some((_, tail)) = rest.split_once('|') {
            return tail.trim();
        }
        return "";
    }
    t
}

fn append_meta_and_comment(
    line: &mut String,
    meta: Option<&str>,
    trailing: Option<String>,
    dst_dialect: CommentDialect,
) {
    let prefix = match dst_dialect {
        CommentDialect::Sks => "//",
        CommentDialect::Rpy => "#",
    };
    let meta_tag = match dst_dialect {
        CommentDialect::Sks => RPY_META_PREFIX,
        CommentDialect::Rpy => SAKI_META_PREFIX,
    };
    match (meta, trailing) {
        (Some(m), Some(t)) if m.starts_with(RPY_META_PREFIX) || m.starts_with(SAKI_META_PREFIX) => {
            let _ = write!(line, " {prefix} {m} | {t}");
        }
        (Some(m), Some(t)) => {
            let _ = write!(line, " {prefix} {meta_tag} {m} | {t}");
        }
        (Some(m), None) if m.starts_with(RPY_META_PREFIX) || m.starts_with(SAKI_META_PREFIX) => {
            let _ = write!(line, " {prefix} {m}");
        }
        (Some(m), None) => {
            let _ = write!(line, " {prefix} {meta_tag} {m}");
        }
        (None, Some(t)) => {
            let _ = write!(line, " {prefix} {t}");
        }
        (None, None) => {}
    }
}

fn extract_meta_from_line(line: &str, prefix: &str) -> Option<String> {
    let idx = line.find(prefix)?;
    let rest = line[idx + prefix.len()..].trim();
    let meta = match rest.split_once('|') {
        Some((m, _)) => m.trim(),
        None => rest,
    };
    if meta.is_empty() {
        None
    } else {
        Some(meta.to_string())
    }
}

fn insert_before_sks_comment(line: &mut String, insertion: &str) {
    if let Some(pos) = find_comment_pos_outside_quotes(line, "//") {
        let code = line[..pos].trim_end().to_string();
        let comment = line[pos..].to_string();
        *line = format!("{code}{insertion} {comment}");
    } else {
        line.push_str(insertion);
    }
}

fn find_comment_pos_outside_quotes(line: &str, marker: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mbytes = marker.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if bytes[i..].starts_with(mbytes) {
            return Some(i);
        }
        i += 1;
    }
    None
}

// ==================== 7. 表达式与路径映射辅助 ====================

fn detect_source_format(rel_path: &str, src: &str) -> ScriptFormat {
    if let Some(fmt) = detect_script_format(rel_path) {
        return fmt;
    }
    for line in src.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with("//") {
            return ScriptFormat::Sks;
        }
        if t.starts_with('#') || t.ends_with(':') {
            return ScriptFormat::Rpy;
        }
        if t.starts_with("label ") {
            return if t.ends_with(':') {
                ScriptFormat::Rpy
            } else {
                ScriptFormat::Sks
            };
        }
        break;
    }
    ScriptFormat::Rpy
}

fn map_sks_rel_to_rpy(rel_path: &str) -> String {
    let norm = rel_path.replace('\\', "/");
    let stripped = norm
        .strip_prefix("GameScript/")
        .or_else(|| norm.strip_prefix("gamescript/"))
        .unwrap_or(&norm);
    let fname = stripped.rsplit('/').next().unwrap_or(stripped);
    if stripped.eq_ignore_ascii_case("configs/characters.sks") || fname.eq_ignore_ascii_case("characters.sks") {
        return if norm.contains('/') {
            "game/codes/characters.rpy".into()
        } else {
            "characters.rpy".into()
        };
    }
    if stripped.eq_ignore_ascii_case("configs/poses.sks")
        || stripped.eq_ignore_ascii_case("configs/animation.sks")
        || fname.eq_ignore_ascii_case("poses.sks")
        || fname.eq_ignore_ascii_case("animation.sks")
    {
        return if norm.contains('/') {
            "game/codes/transforms.rpy".into()
        } else {
            "transforms.rpy".into()
        };
    }
    if stripped.eq_ignore_ascii_case("configs/configs.sks") || fname.eq_ignore_ascii_case("configs.sks") {
        return if norm.contains('/') {
            "game/codes/configs.rpy".into()
        } else {
            "configs.rpy".into()
        };
    }
    let stem = stripped.strip_suffix(".sks").or_else(|| stripped.strip_suffix(".SKS")).unwrap_or(stripped);
    if norm.starts_with("GameScript/") || norm.starts_with("gamescript/") {
        format!("game/codes/{stem}.rpy")
    } else {
        format!("{stem}.rpy")
    }
}

fn map_rpy_rel_to_sks(rel_path: &str) -> String {
    let norm = rel_path.replace('\\', "/");
    let stripped = norm
        .strip_prefix("game/")
        .unwrap_or(&norm);
    let stripped = stripped.strip_prefix("codes/").unwrap_or(stripped);
    let fname = stripped.rsplit('/').next().unwrap_or(stripped);
    if fname.eq_ignore_ascii_case("characters.rpy") {
        return if norm.contains('/') {
            "GameScript/configs/characters.sks".into()
        } else {
            "characters.sks".into()
        };
    }
    if fname.eq_ignore_ascii_case("transforms.rpy") {
        return if norm.contains('/') {
            "GameScript/configs/poses.sks".into()
        } else {
            "poses.sks".into()
        };
    }
    if fname.eq_ignore_ascii_case("configs.rpy") {
        return if norm.contains('/') {
            "GameScript/configs/configs.sks".into()
        } else {
            "configs.sks".into()
        };
    }
    let stem = stripped.strip_suffix(".rpy").or_else(|| stripped.strip_suffix(".RPY")).unwrap_or(stripped);
    if norm.starts_with("game/") {
        if stem.starts_with("labels/") || stem.starts_with("story/") {
            format!("GameScript/{stem}.sks")
        } else {
            format!("GameScript/labels/{stem}.sks")
        }
    } else {
        format!("{stem}.sks")
    }
}

fn validate_generated_script(
    out_rel: &str,
    out_text: &str,
    diagnostics: &mut Vec<ConvertDiagnostic>,
) {
    if let Err(ParseError::Syntax { line, message, .. }) = parse_script_file(out_rel, out_text) {
        diagnostics.push(ConvertDiagnostic {
            file: out_rel.to_string(),
            line,
            severity: ConvertSeverity::Warning,
            message: format!("输出剧本自校验发现语法问题: {message}"),
        });
    }
}

fn extract_simple_bool_cond(expr: &Expr) -> Option<(String, bool)> {
    match expr {
        Expr::Ident(name) => Some((name.clone(), true)),
        Expr::Unary {
            op: UnaryOp::Not,
            operand,
        } => match operand.as_ref() {
            Expr::Ident(name) => Some((name.clone(), false)),
            _ => None,
        },
        Expr::Binary {
            op: BinOp::Eq,
            left,
            right,
        } => match (left.as_ref(), right.as_ref()) {
            (Expr::Ident(name), Expr::Bool(b)) | (Expr::Bool(b), Expr::Ident(name)) => {
                Some((name.clone(), *b))
            }
            _ => None,
        },
        _ => None,
    }
}

fn is_nvl_character_say(stmt: &Stmt, nvl_speakers: &BTreeSet<String>) -> bool {
    matches!(stmt, Stmt::Say { who: Some(w), .. } if nvl_speakers.contains(w))
}

fn is_plain_narration_in_explicit_nvl(active: Option<&'static str>) -> bool {
    active.is_some()
}

fn nvl_end_keyword(kind: &str) -> &'static str {
    match kind {
        "nvlm" => "endnvlm",
        "nvln" => "endnvln",
        _ => "endnvl",
    }
}

fn branch_ends_with_terminator(body: &[Node]) -> bool {
    body.last().is_some_and(|n| {
        matches!(n.stmt, Stmt::Jump { .. } | Stmt::Return { .. })
    })
}

fn is_shake_expr(expr: &Expr) -> bool {
    matches!(expr, Expr::Ident(id) if id == "vpunch" || id == "hpunch")
}

fn map_sks_transition_to_rpy(tr: &str) -> &str {
    match tr {
        "diss" | "dissolve" => "dissolve",
        "none" | "None" => "None",
        other => other,
    }
}

fn map_rpy_with_to_sks(expr: &Expr) -> (String, Option<String>) {
    match expr {
        Expr::Ident(id) if id == "dissolve" => ("diss".into(), None),
        Expr::Ident(id) => (id.clone(), None),
        Expr::None => ("none".into(), None),
        Expr::Call { callee, .. } if matches!(callee.as_ref(), Expr::Ident(n) if n == "Dissolve") => {
            ("diss".into(), Some(format!("with={}", format_expr_rpy(expr))))
        }
        Expr::Call { callee, .. } if matches!(callee.as_ref(), Expr::Ident(n) if n == "Fade") => {
            ("fade".into(), Some(format!("with={}", format_expr_rpy(expr))))
        }
        other => (
            "diss".into(),
            Some(format!("with={}", format_expr_rpy(other))),
        ),
    }
}

fn extract_solid_hex(s: &str) -> Option<String> {
    let trimmed = s.trim();
    let rest = trimmed.strip_prefix("Solid(")?.strip_suffix(')')?.trim();
    let unquoted = rest
        .strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .or_else(|| rest.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))?;
    if unquoted.starts_with('#') {
        Some(unquoted.to_string())
    } else {
        None
    }
}

fn expr_to_string_opt(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Str(s) => Some(s.clone()),
        Expr::None => Some(String::new()),
        _ => None,
    }
}

fn expr_as_f64_opt(expr: &Expr) -> Option<f64> {
    match expr {
        Expr::Float(f) => Some(*f),
        Expr::Int(i) => Some(*i as f64),
        Expr::Unary {
            op: UnaryOp::Neg,
            operand,
        } => expr_as_f64_opt(operand).map(|x| -x),
        Expr::Unary {
            op: UnaryOp::Pos,
            operand,
        } => expr_as_f64_opt(operand),
        _ => None,
    }
}

fn format_expr_rpy(expr: &Expr) -> String {
    match expr {
        Expr::None => "None".into(),
        Expr::Bool(true) => "True".into(),
        Expr::Bool(false) => "False".into(),
        Expr::Int(i) => i.to_string(),
        Expr::Float(f) => format_f64(*f),
        Expr::Str(s) => format!("\"{}\"", escape_quoted_string(s)),
        Expr::Ident(s) => s.clone(),
        Expr::Attr { object, attr } => format!("{}.{attr}", format_expr_rpy(object)),
        Expr::Index { object, index } => {
            format!("{}[{}]", format_expr_rpy(object), format_expr_rpy(index))
        }
        Expr::List(items) => {
            let inner: Vec<String> = items.iter().map(format_expr_rpy).collect();
            format!("[{}]", inner.join(", "))
        }
        Expr::Tuple(items) => {
            let inner: Vec<String> = items.iter().map(format_expr_rpy).collect();
            if items.len() == 1 {
                format!("({},)", inner[0])
            } else {
                format!("({})", inner.join(", "))
            }
        }
        Expr::Dict(pairs) => {
            let inner: Vec<String> = pairs
                .iter()
                .map(|(k, v)| format!("{}: {}", format_expr_rpy(k), format_expr_rpy(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
        Expr::Unary { op, operand } => match op {
            UnaryOp::Not => format!("not {}", format_expr_rpy(operand)),
            UnaryOp::Neg => format!("-{}", format_expr_rpy(operand)),
            UnaryOp::Pos => format!("+{}", format_expr_rpy(operand)),
        },
        Expr::Binary { op, left, right } => {
            let op_s = match op {
                BinOp::Add => "+",
                BinOp::Sub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
                BinOp::FloorDiv => "//",
                BinOp::Mod => "%",
                BinOp::Eq => "==",
                BinOp::NotEq => "!=",
                BinOp::Lt => "<",
                BinOp::LtEq => "<=",
                BinOp::Gt => ">",
                BinOp::GtEq => ">=",
                BinOp::And => "and",
                BinOp::Or => "or",
                BinOp::In => "in",
                BinOp::NotIn => "not in",
            };
            format!("{} {op_s} {}", format_expr_rpy(left), format_expr_rpy(right))
        }
        Expr::Call {
            callee,
            args,
            kwargs,
        } => {
            let mut all_args: Vec<String> = args.iter().map(format_expr_rpy).collect();
            for (k, v) in kwargs {
                all_args.push(format!("{k}={}", format_expr_rpy(v)));
            }
            format!("{}({})", format_expr_rpy(callee), all_args.join(", "))
        }
        Expr::Ternary {
            condition,
            then_expr,
            else_expr,
        } => format!(
            "{} if {} else {}",
            format_expr_rpy(then_expr),
            format_expr_rpy(condition),
            format_expr_rpy(else_expr)
        ),
    }
}

fn anchor_to_xy(anchor: &str) -> (f64, f64) {
    match anchor {
        "bottomCenter" => (0.5, 1.0),
        "topCenter" => (0.5, 0.0),
        "centerLeft" => (0.0, 0.5),
        "centerRight" => (1.0, 0.5),
        "topLeft" => (0.0, 0.0),
        "topRight" => (1.0, 0.0),
        "bottomLeft" => (0.0, 1.0),
        "bottomRight" => (1.0, 1.0),
        _ => (0.5, 0.5),
    }
}

fn xy_to_anchor(x: f64, y: f64) -> &'static str {
    let eq = |a: f64, b: f64| (a - b).abs() < 0.01;
    if eq(x, 0.5) && eq(y, 1.0) {
        "bottomCenter"
    } else if eq(x, 0.5) && eq(y, 0.0) {
        "topCenter"
    } else if eq(x, 0.0) && eq(y, 0.5) {
        "centerLeft"
    } else if eq(x, 1.0) && eq(y, 0.5) {
        "centerRight"
    } else {
        "center"
    }
}

fn map_sks_anim_prop_to_rpy(prop: &str, val: f64) -> (&str, f64) {
    match prop {
        "scale" => ("zoom", (1.0 + val).max(0.01)),
        other => (other, val),
    }
}

fn map_rpy_anim_prop_to_sks(prop: &str, val: f64) -> (&str, f64) {
    match prop {
        "zoom" => ("scale", val - 1.0),
        other => (other, val),
    }
}

fn escape_quoted_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn format_f64(v: f64) -> String {
    Value::Float(v).to_display_string()
}

fn format_signed_f64(v: f64) -> String {
    if v >= 0.0 {
        format!("+{}", format_f64(v))
    } else {
        format_f64(v)
    }
}

fn sanitize_ident(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
        .collect()
}

fn is_valid_ident(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn split_meta_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut buf = String::new();
    let mut bracket_depth = 0i32;
    let mut quote: Option<char> = None;
    for ch in raw.chars() {
        if let Some(q) = quote {
            buf.push(ch);
            if ch == q {
                quote = None;
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            buf.push(ch);
        } else if ch == '[' {
            bracket_depth += 1;
            buf.push(ch);
        } else if ch == ']' {
            bracket_depth -= 1;
            buf.push(ch);
        } else if ch.is_whitespace() && bracket_depth == 0 {
            if !buf.is_empty() {
                tokens.push(std::mem::take(&mut buf));
            }
        } else {
            buf.push(ch);
        }
    }
    if !buf.is_empty() {
        tokens.push(buf);
    }
    tokens
}

fn join_lines(lines: Vec<String>) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut s = lines.join("\n");
    if !s.ends_with('\n') {
        s.push('\n');
    }
    s
}

// ==================== 8. 单元测试 ====================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sks_to_rpy_and_roundtrip_preserves_comments_stage_and_rich_text() {
        let sks = r#"// 序幕注释
label start

// 设置夜间背景
scene #112233 with diss // 背景尾注
show heroine pose1 happy --blush at heroine_pose an jump repeat 2
x pose2 smile "/zhs 你好[w=0.5][size=1.3]世界[／size][pass]闪现[／pass]/ /en Hello[w=0.5][size=1.3]World[／size]/"
shake duration 0.5 intensity 8 target background
bool met_hero true
jump end_scene if met_hero true
nvlm
"旁白一段"
endnvlm
menu
"/zhs 选项一/ /en Choice 1/" end_scene
endmenu
label end_scene
hide heroine immediate
achievement unlock ACH_FIRST
return
"#;

        let to_rpy = convert_script_text(
            "GameScript/labels/start.sks",
            sks,
            &ConvertOptions {
                target: ConvertTarget::Rpy,
                lang: None,
                preserve_comments: true,
            },
        )
        .expect("sks -> rpy");
        assert_eq!(to_rpy.converted_files, 1);
        let (rpy_path, rpy_src) = &to_rpy.files[0];
        assert_eq!(rpy_path, "game/codes/labels/start.rpy");
        assert!(rpy_src.contains("# 序幕注释"));
        assert!(rpy_src.contains("scene Solid(\"#112233\") with dissolve"));
        assert!(rpy_src.contains("背景尾注"));
        assert!(rpy_src.contains("with vpunch"));
        assert!(rpy_src.contains("$ met_hero = True"));
        assert!(rpy_src.contains("if met_hero:\n        jump end_scene"));
        assert!(rpy_src.contains("{size=*1.3}世界{/size}{fast}闪现{/fast}"));
        assert!(rpy_src.contains("hide heroine with None"));
        assert!(rpy_src.contains("$ achievement.grant(\"ACH_FIRST\")"));
        assert!(
            parse_script_file(rpy_path, rpy_src).is_ok(),
            "生成的 RPY 应零错误解析:\n{rpy_src}"
        );

        // 往返：RPY -> SKS
        let back_sks = convert_script_text(
            rpy_path,
            rpy_src,
            &ConvertOptions {
                target: ConvertTarget::Sks,
                lang: None,
                preserve_comments: true,
            },
        )
        .expect("rpy -> sks");
        let (sks_path, sks_back_src) = &back_sks.files[0];
        assert_eq!(sks_path, "GameScript/labels/start.sks");
        assert!(sks_back_src.contains("// 序幕注释"));
        assert!(sks_back_src.contains("scene #112233 with diss"));
        assert!(sks_back_src.contains("--blush"));
        assert!(sks_back_src.contains("jump end_scene if met_hero true"));
        assert!(sks_back_src.contains("nvlm\n\"旁白一段\"\nendnvlm"));
        assert!(sks_back_src.contains("hide heroine immediate"));
        assert!(sks_back_src.contains("achievement unlock ACH_FIRST"));
        assert!(sks_back_src.contains("[size=1.3]世界[／size][pass]闪现[／pass]"));
        assert!(
            parse_script_file(sks_path, sks_back_src).is_ok(),
            "往返生成的 SKS 应零错误解析:\n{sks_back_src}"
        );
    }

    #[test]
    fn sks_to_rpy_single_language_extraction() {
        let sks = r#"label start
x "/zhs 你好[size=1.2]世界[／size]/ /en Hello [size=1.2]World[／size]/"
menu
"/zhs 前进/ /en Go/" next_lbl
endmenu
label next_lbl
return
"#;
        let zhs_out = convert_script_text(
            "start.sks",
            sks,
            &ConvertOptions {
                target: ConvertTarget::Rpy,
                lang: Some("zhs".into()),
                preserve_comments: true,
            },
        )
        .unwrap();
        let rpy = &zhs_out.files[0].1;
        assert!(rpy.contains("x \"你好{size=*1.2}世界{/size}\""));
        assert!(rpy.contains("\"前进\":"));
        assert!(!rpy.contains("/en "));

        let en_out = convert_script_text(
            "start.sks",
            sks,
            &ConvertOptions {
                target: ConvertTarget::Rpy,
                lang: Some("en".into()),
                preserve_comments: true,
            },
        )
        .unwrap();
        assert!(en_out.files[0].1.contains("x \"Hello {size=*1.2}World{/size}\""));
        assert!(en_out.files[0].1.contains("\"Go\":"));
    }

    #[test]
    fn rpy_to_sks_expands_multi_stmt_menu_and_nvl_clear_and_warns_on_call() {
        let rpy = r#"# 顶部注释
define nvl_narr = Character(None, kind=nvl)
label start:
    nvl_narr "第一段 NVL"
    nvl_narr "第二段 NVL"
    nvl clear
    play audio "sfx/click.ogg"
    call sub_routine
    $ flag_done = False
    if not flag_done:
        "未完成"
    menu:
        "路线A":
            $ flag_done = True
            "选择了A"
        "路线B":
            jump ending
    "汇合后对白"
    return

label sub_routine:
    "子流程"
    return

label ending:
    return
"#;
        let out = convert_script_text(
            "game/codes/story.rpy",
            rpy,
            &ConvertOptions {
                target: ConvertTarget::Sks,
                lang: None,
                preserve_comments: true,
            },
        )
        .expect("rpy -> sks");
        let (path, sks) = &out.files[0];
        assert!(sks.contains("// 顶部注释"));
        assert!(sks.contains("nvlm\n"));
        assert!(sks.contains("endnvlm"));
        assert!(sks.contains("play sound sfx/click.ogg"));
        assert!(sks.contains("jump sub_routine // @rpy-meta: call sub_routine"));
        assert!(sks.contains("bool flag_done false"));
        assert!(sks.contains("\"未完成\" if flag_done false"));
        assert!(sks.contains("\"路线A\" __menu_"));
        assert!(sks.contains("\"路线B\" ending"));
        assert!(sks.contains("label __menu_"));
        assert!(sks.contains("_merge"));
        assert!(sks.contains("\"选择了A\""));
        assert!(sks.contains("\"汇合后对白\""));
        assert!(out
            .diagnostics
            .iter()
            .any(|d| d.severity == ConvertSeverity::Warning && d.message.contains("call sub_routine")));

        // 编译检查确保生成的合成 label 与 jump 全部有效
        let compiled = crate::CompiledScript::compile_sources(&[(path, sks)])
            .expect("合成后的 SKS 应能通过编译");
        assert!(compiled.labels.contains_key("start"));
        assert!(compiled.labels.keys().any(|k| k.starts_with("__menu_")));
    }

    #[test]
    fn converts_real_sks_project_and_scripts_without_errors() {
        let Ok(raw_dir) = std::env::var("SAKI_TEST_SKS_PROJECT") else {
            return;
        };
        let project_dir = Path::new(&raw_dir);
        if !project_dir.is_dir() {
            return;
        }
        // 全工程内存转换：SKS -> RPY，且能被 CompiledScript 编译通过
        let proj_out = convert_project_dir_to_memory(
            project_dir,
            &ConvertOptions {
                target: ConvertTarget::Rpy,
                lang: Some("zhs".into()),
                preserve_comments: true,
            },
        )
        .expect("convert SKS project to RPY");
        assert!(proj_out.converted_files > 0);
        let refs: Vec<(&str, &str)> = proj_out
            .files
            .iter()
            .map(|(p, s)| (p.as_str(), s.as_str()))
            .collect();
        let compiled = crate::CompiledScript::compile_sources(&refs)
            .expect("转换后的全量 .rpy 工程应零错误编译");
        assert!(compiled.labels.contains_key("start"));
    }

    #[test]
    fn convert_project_dir_writes_to_temp_out_dir_and_roundtrips() {
        let tmp = std::env::temp_dir().join(format!(
            "saki_script_convert_proj_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let src_dir = tmp.join("src_sks");
        let rpy_dir = tmp.join("out_rpy");
        let sks_back_dir = tmp.join("out_sks_back");
        fs::create_dir_all(src_dir.join("GameScript/configs")).unwrap();
        fs::create_dir_all(src_dir.join("GameScript/labels")).unwrap();
        fs::write(
            src_dir.join("project.json"),
            r#"{"name":"TestConv","display_name":"转换测试","engine":"saki2","start_label":"start"}"#,
        )
        .unwrap();
        fs::write(
            src_dir.join("GameScript/configs/characters.sks"),
            "//chara//\nx : \"/zhs 主角/ /en Heroine/\" : heroine at pose1\n",
        )
        .unwrap();
        fs::write(
            src_dir.join("GameScript/configs/poses.sks"),
            "//pos//\npose1: scale=1.2 xcenter=0.5 ycenter=0.8 anchor=center\n",
        )
        .unwrap();
        fs::write(
            src_dir.join("GameScript/configs/animation.sks"),
            "//animation//\njump\nease 0.2 ycenter-0.05\nease 0.2 ycenter+0\n",
        )
        .unwrap();
        fs::write(
            src_dir.join("GameScript/configs/configs.sks"),
            "//config//\ntheme: color=rgba(138, 100, 83, 1)\n",
        )
        .unwrap();
        fs::write(
            src_dir.join("GameScript/labels/start.sks"),
            "label start\nscene sky with diss\nx \"你好\"\nreturn\n",
        )
        .unwrap();

        let rpy_res = convert_project_dir(
            &src_dir,
            &rpy_dir,
            &ConvertOptions {
                target: ConvertTarget::Rpy,
                lang: None,
                preserve_comments: true,
            },
        )
        .expect("project sks -> rpy");
        assert!(rpy_dir.join("project.json").is_file());
        assert!(rpy_dir.join("game/codes/characters.rpy").is_file());
        assert!(rpy_dir.join("game/codes/transforms.rpy").is_file());
        assert!(rpy_dir.join("game/codes/labels/start.rpy").is_file());
        assert_eq!(rpy_res.converted_files, 3);

        let sks_res = convert_project_dir(
            &rpy_dir,
            &sks_back_dir,
            &ConvertOptions {
                target: ConvertTarget::Sks,
                lang: None,
                preserve_comments: true,
            },
        )
        .expect("project rpy -> sks");
        assert!(sks_back_dir.join("project.json").is_file());
        assert!(sks_back_dir.join("GameScript/configs/characters.sks").is_file());
        assert!(sks_back_dir.join("GameScript/configs/poses.sks").is_file());
        assert!(sks_back_dir.join("GameScript/configs/animation.sks").is_file());
        assert!(sks_back_dir.join("GameScript/configs/configs.sks").is_file());
        assert!(sks_back_dir.join("GameScript/labels/start.sks").is_file());
        assert_eq!(sks_res.converted_files, 5);

        let _ = fs::remove_dir_all(&tmp);
    }
}
