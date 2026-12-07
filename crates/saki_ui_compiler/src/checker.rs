//! 严格静态 HTML + CSS 编译器检查器（四层白名单 + 绑定契约校验）。
//! 凡原生层翻译不了的写法在开发预览与编译期直接报错，彻底杜绝“预览好看、进游戏失真”。

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::Result;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use saki_vm::{UiState, parse_ui_action};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub code: String,
    pub file: String,
    pub line: usize,
    pub col: usize,
    pub message: String,
    pub hint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckReport {
    pub ok: bool,
    pub source_hash: String,
    pub html_files: Vec<String>,
    pub css_files: Vec<String>,
    pub screens: Vec<String>,
    pub diagnostics: Vec<Diagnostic>,
}

impl CheckReport {
    pub fn error_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .count()
    }
    pub fn warning_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Warning)
            .count()
    }
}

const ALLOWED_WIDGETS: &[&str] = &[
    "button",
    "slider",
    "toggle",
    "checkbox",
    "dropdown",
    "scroll",
    "grid",
    "input",
    "typewriter",
    "audio_meter",
    "aspect_wireframe",
    "flowchart_cards",
];

const ALLOWED_ANIMS: &[&str] = &[
    "fade-in",
    "fade-out",
    "slide-up",
    "slide-down",
    "slide-left",
    "scale-pop",
    "char-blur",
    "stagger",
    "float",
    "pulse",
    "panel-enter",
    "header-enter",
    "index-enter",
    "stage-enter",
    "dossier-enter",
    "film-strip-enter",
    "dialogue-enter",
    "choice-card-enter",
    "choice-item-enter",
    "modal-enter",
    "item-stagger",
    "cue-bob",
    "logo-reveal",
    "wipe-stagger",
    "modal-lock",
    "toast-slide",
];

const ALLOWED_PARTICLES: &[&str] = &[
    "dust",
    "stars",
    "snow",
    "rain",
    "embers",
    "fireflies",
    "squares",
];

const ALLOWED_FOR_SOURCES: &[&str] = &[
    "choices",
    "history",
    "save_slots",
    "nvl_entries",
    "gallery_cgs",
    "gallery_tracks",
    "gallery_films",
    "flowchart_chapters",
];

const BANNED_HTML_TAGS: &[&str] = &["script", "iframe", "object", "embed", "applet", "canvas"];

/// 扫描并严格校验 `ui_src/` 目录下的全部 `.saki.html`/`.html` 与 `.css`。
pub fn ui_check(ui_src_dir: &Path) -> Result<CheckReport> {
    let mut diagnostics = Vec::new();
    let mut html_paths = Vec::new();
    let mut css_paths = Vec::new();
    let mut all_files_for_hash = Vec::new();

    collect_ui_files(ui_src_dir, ui_src_dir, &mut html_paths, &mut css_paths, &mut all_files_for_hash);
    html_paths.sort();
    css_paths.sort();
    all_files_for_hash.sort();

    let mut hasher = Sha256::new();
    for rel in &all_files_for_hash {
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        if let Ok(bytes) = fs::read(ui_src_dir.join(rel)) {
            hasher.update(&bytes);
        }
    }
    let source_hash = hex::encode(hasher.finalize())[..16].to_string();

    if html_paths.is_empty() {
        diagnostics.push(Diagnostic {
            severity: Severity::Error,
            code: "E0001".into(),
            file: ui_src_dir.display().to_string(),
            line: 1,
            col: 1,
            message: "UI 源码目录中未找到任何 `.saki.html` 或 `.html` 界面文件".into(),
            hint: "请至少创建一个包含 `data-saki-screen=\"main_menu\"` 的 `.saki.html` 文件（可参考 UI_AUTHORING_SPEC.md）。".into(),
        });
    }

    let mut screens = BTreeSet::new();
    let mut text_slot_classes: BTreeSet<String> = BTreeSet::new();

    for rel in &html_paths {
        let full = ui_src_dir.join(rel);
        let content = fs::read_to_string(&full).unwrap_or_default();
        check_html_file(rel, &content, &mut screens, &mut text_slot_classes, &mut diagnostics);
    }

    for rel in &css_paths {
        let full = ui_src_dir.join(rel);
        let content = fs::read_to_string(&full).unwrap_or_default();
        check_css_file(rel, &content, &text_slot_classes, &mut diagnostics);
    }

    let ok = diagnostics.iter().all(|d| d.severity != Severity::Error);
    Ok(CheckReport {
        ok,
        source_hash,
        html_files: html_paths,
        css_files: css_paths,
        screens: screens.into_iter().collect(),
        diagnostics,
    })
}

fn collect_ui_files(
    root: &Path,
    dir: &Path,
    html_out: &mut Vec<String>,
    css_out: &mut Vec<String>,
    hash_out: &mut Vec<String>,
) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "UI_AUTHORING_SPEC.md" {
            continue;
        }
        if path.is_dir() {
            collect_ui_files(root, &path, html_out, css_out, hash_out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let lower = rel_str.to_ascii_lowercase();
            hash_out.push(rel_str.clone());
            if lower.ends_with(".html") {
                html_out.push(rel_str);
            } else if lower.ends_with(".css") {
                css_out.push(rel_str);
            }
        }
    }
}

fn find_line_col(src: &str, needle: &str) -> (usize, usize) {
    if let Some(byte_idx) = src.find(needle) {
        let prefix = &src[..byte_idx];
        let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
        let col = prefix
            .rfind('\n')
            .map(|n| byte_idx - n)
            .unwrap_or(byte_idx + 1);
        (line, col)
    } else {
        (1, 1)
    }
}

fn check_html_file(
    file: &str,
    src: &str,
    screens: &mut BTreeSet<String>,
    text_slot_classes: &mut BTreeSet<String>,
    diags: &mut Vec<Diagnostic>,
) {
    let doc = Html::parse_document(src);

    // 1. 禁止危险/不可编译标签
    for tag in BANNED_HTML_TAGS {
        if let Ok(sel) = Selector::parse(tag) {
            for _el in doc.select(&sel) {
                let (line, col) = find_line_col(src, &format!("<{tag}"));
                diags.push(Diagnostic {
                    severity: Severity::Error,
                    code: "E1001".into(),
                    file: file.into(),
                    line,
                    col,
                    message: format!("禁止使用 `<{tag}>` 标签：SakiEngine2 原生渲染器不包含 JS/浏览器引擎"),
                    hint: "请使用 `data-saki-action`、`data-saki-bind`、`data-saki-widget`、`data-saki-anim` 或 `data-saki-custom` 声明交互。".into(),
                });
            }
        }
    }

    // 2. 遍历所有元素校验属性契约
    let all_sel = Selector::parse("*").unwrap();
    for el in doc.select(&all_sel) {
        let val = el.value();

        // 检查内联事件处理器与外部 URL
        for (attr_name, attr_val) in val.attrs() {
            let low_name = attr_name.to_ascii_lowercase();
            if low_name.starts_with("on") && low_name.len() > 2 {
                let (line, col) = find_line_col(src, attr_name);
                diags.push(Diagnostic {
                    severity: Severity::Error,
                    code: "E1002".into(),
                    file: file.into(),
                    line,
                    col,
                    message: format!("禁止使用内联 JS 事件属性 `{attr_name}`"),
                    hint: "请改用 `data-saki-action=\"...\"` 绑定强类型引擎命令。".into(),
                });
            }
            let low_val = attr_val.trim().to_ascii_lowercase();
            if low_val.starts_with("javascript:") {
                let (line, col) = find_line_col(src, attr_val);
                diags.push(Diagnostic {
                    severity: Severity::Error,
                    code: "E1003".into(),
                    file: file.into(),
                    line,
                    col,
                    message: "禁止使用 `javascript:` 协议".into(),
                    hint: "移除内联脚本链接，改用 `data-saki-action`。".into(),
                });
            }
            if (low_name == "src" || low_name == "href")
                && (low_val.starts_with("http://") || low_val.starts_with("https://"))
            {
                let (line, col) = find_line_col(src, attr_val);
                diags.push(Diagnostic {
                    severity: Severity::Error,
                    code: "E1004".into(),
                    file: file.into(),
                    line,
                    col,
                    message: format!("禁止引用外部网络资源 `{attr_val}`：打包游戏必须完全离线可用"),
                    hint: "请将图片、字体或样式文件放到本地目录并使用相对路径引用。".into(),
                });
            }
        }

        if let Some(scr) = val.attr("data-saki-screen") {
            if scr.trim().is_empty() {
                let (line, col) = find_line_col(src, "data-saki-screen");
                diags.push(Diagnostic {
                    severity: Severity::Error,
                    code: "E2001".into(),
                    file: file.into(),
                    line,
                    col,
                    message: "`data-saki-screen` 不能为空".into(),
                    hint: "指定有效界面 ID，如 `main_menu`、`dialogue`、`settings`、`save`、`history`、`launcher`。".into(),
                });
            } else {
                screens.insert(scr.trim().to_string());
            }
        }

        if let Some(bind) = val.attr("data-saki-bind") {
            let bind_t = bind.trim();
            // 允许在 data-saki-for 模板内部使用 item.* 绑定
            if !bind_t.starts_with("item.") && !UiState::is_valid_bind_path(bind_t) {
                let (line, col) = find_line_col(src, bind_t);
                diags.push(Diagnostic {
                    severity: Severity::Error,
                    code: "E2002".into(),
                    file: file.into(),
                    line,
                    col,
                    message: format!("未知的状态绑定路径 `data-saki-bind=\"{bind_t}\"`"),
                    hint: "请查阅 UI_AUTHORING_SPEC.md 中的合法 UiState 路径表（或使用 `custom.<key>`）。".into(),
                });
            }
            for cls in val.classes() {
                text_slot_classes.insert(cls.to_string());
            }
        }

        if let Some(act) = val.attr("data-saki-action") {
            let act_t = act.trim();
            // 允许模板项占位符如 `choose:{{item.index}}`、`save_slot:{{item.slot_id}}`、`{{item.action}}`
            let sample_act = act_t
                .replace("{{item.index}}", "0")
                .replace("{{item.slot_id}}", "1-1")
                .replace("{{item.id}}", "sample")
                .replace("{{item.action}}", "flowchart_chapter:sample");
            if parse_ui_action(&sample_act).is_none() {
                let (line, col) = find_line_col(src, act_t);
                diags.push(Diagnostic {
                    severity: Severity::Error,
                    code: "E2003".into(),
                    file: file.into(),
                    line,
                    col,
                    message: format!("未知的命令动作 `data-saki-action=\"{act_t}\"`"),
                    hint: "请使用 UI_AUTHORING_SPEC.md 中的强类型命令，或 `custom:<action>` 挂载 Rust Hook。".into(),
                });
            }
        }

        if let Some(w) = val.attr("data-saki-widget") {
            let wt = w.trim();
            if !ALLOWED_WIDGETS.contains(&wt) {
                let (line, col) = find_line_col(src, wt);
                diags.push(Diagnostic {
                    severity: Severity::Error,
                    code: "E2004".into(),
                    file: file.into(),
                    line,
                    col,
                    message: format!("不支持的原生控件类型 `data-saki-widget=\"{wt}\"`"),
                    hint: format!("支持列表：{}", ALLOWED_WIDGETS.join(", ")),
                });
            }
        }

        if let Some(anim) = val.attr("data-saki-anim") {
            for token in anim.split_whitespace() {
                if !ALLOWED_ANIMS.contains(&token) {
                    let (line, col) = find_line_col(src, token);
                    diags.push(Diagnostic {
                        severity: Severity::Error,
                        code: "E2005".into(),
                        file: file.into(),
                        line,
                        col,
                        message: format!("未知的内置动效预设 `data-saki-anim=\"{token}\"`"),
                        hint: format!("支持列表：{}", ALLOWED_ANIMS.join(", ")),
                    });
                }
            }
        }

        if let Some(pt) = val.attr("data-saki-particles") {
            let ptt = pt.trim();
            if !ALLOWED_PARTICLES.contains(&ptt) {
                let (line, col) = find_line_col(src, ptt);
                diags.push(Diagnostic {
                    severity: Severity::Error,
                    code: "E2006".into(),
                    file: file.into(),
                    line,
                    col,
                    message: format!("未知的 GPU 粒子预设 `data-saki-particles=\"{ptt}\"`"),
                    hint: format!("支持列表：{}", ALLOWED_PARTICLES.join(", ")),
                });
            }
        }

        if let Some(for_src) = val.attr("data-saki-for") {
            let ft = for_src.trim();
            if !ft.starts_with("custom.") && !ALLOWED_FOR_SOURCES.contains(&ft) {
                let (line, col) = find_line_col(src, ft);
                diags.push(Diagnostic {
                    severity: Severity::Error,
                    code: "E2007".into(),
                    file: file.into(),
                    line,
                    col,
                    message: format!("未知的列表数据源 `data-saki-for=\"{ft}\"`"),
                    hint: format!(
                        "支持列表：{} 或 `custom.<list>`",
                        ALLOWED_FOR_SOURCES.join(", ")
                    ),
                });
            }
        }
    }
}

fn check_css_file(
    file: &str,
    src: &str,
    text_slot_classes: &BTreeSet<String>,
    diags: &mut Vec<Diagnostic>,
) {
    // 1. 禁止裸 `@keyframes`（动效必须走内置预设 `data-saki-anim`，保证原生 100% 复现）
    for (idx, line) in src.lines().enumerate() {
        let trimmed = line.trim();
        let line_no = idx + 1;

        if trimmed.starts_with("@keyframes") || trimmed.starts_with("@-webkit-keyframes") {
            diags.push(Diagnostic {
                severity: Severity::Error,
                code: "E3001".into(),
                file: file.into(),
                line: line_no,
                col: 1,
                message: "禁止手写 `@keyframes`：原生渲染器不执行任意 CSS 关键帧脚本".into(),
                hint: "请在 HTML 节点上声明内置动效 `data-saki-anim=\"fade-in\"` / `slide-up` / `char-blur` / `stagger`。".into(),
            });
        }
        if trimmed.starts_with("@import") && (trimmed.contains("http://") || trimmed.contains("https://")) {
            diags.push(Diagnostic {
                severity: Severity::Error,
                code: "E3002".into(),
                file: file.into(),
                line: line_no,
                col: 1,
                message: "禁止 `@import` 外部网络样式或字体".into(),
                hint: "请使用本地 `@font-face` 与本地相对路径 CSS。".into(),
            });
        }
        if trimmed.contains("url(http://") || trimmed.contains("url(https://") || trimmed.contains("url(\"http") || trimmed.contains("url('http") {
            diags.push(Diagnostic {
                severity: Severity::Error,
                code: "E3003".into(),
                file: file.into(),
                line: line_no,
                col: 1,
                message: "禁止 CSS `url()` 引用远程 HTTP/HTTPS 资源".into(),
                hint: "请将素材放在本地并使用相对路径。".into(),
            });
        }
        if trimmed.contains("position: sticky") || trimmed.contains("position:sticky") {
            diags.push(Diagnostic {
                severity: Severity::Error,
                code: "E3004".into(),
                file: file.into(),
                line: line_no,
                col: 1,
                message: "布局层不支持 `position: sticky`（taffy 布局子集白名单外）".into(),
                hint: "请改用 `position: absolute` 或 `display: flex` 固定页眉。".into(),
            });
        }
    }

    // 2. 校验动态文本槽（Parley 原生排版层）不可使用文本遮罩/混合模式等不可翻译样式
    let mut current_selector = String::new();
    let mut in_block = false;
    for (idx, line) in src.lines().enumerate() {
        let trimmed = line.trim();
        let line_no = idx + 1;
        if trimmed.contains('{') {
            current_selector = trimmed.split('{').next().unwrap_or("").trim().to_string();
            in_block = true;
        }
        if in_block {
            let targets_text_slot = text_slot_classes
                .iter()
                .any(|c| current_selector.contains(&format!(".{c}")));
            if targets_text_slot {
                if trimmed.contains("background-clip: text")
                    || trimmed.contains("-webkit-background-clip: text")
                {
                    diags.push(Diagnostic {
                        severity: Severity::Error,
                        code: "E3005".into(),
                        file: file.into(),
                        line: line_no,
                        col: 1,
                        message: format!("动态文本槽 `{current_selector}` 不支持 `background-clip: text`"),
                        hint: "动态文本由 Parley 原生绘制，支持 `color`、`text-shadow`、`letter-spacing`、`line-height`、`font-size`。".into(),
                    });
                }
                if trimmed.contains("mix-blend-mode") {
                    diags.push(Diagnostic {
                        severity: Severity::Error,
                        code: "E3006".into(),
                        file: file.into(),
                        line: line_no,
                        col: 1,
                        message: format!("动态文本槽 `{current_selector}` 不支持 `mix-blend-mode`"),
                        hint: "请使用 `color` 透明度或烘焙底板实现视觉混合效果。".into(),
                    });
                }
            }
        }
        if trimmed.contains('}') {
            in_block = false;
            current_selector.clear();
        }
    }
}

fn path_to_posix_rel(path: &Path) -> String {
    let mut parts = Vec::new();
    for comp in path.components() {
        if let Component::Normal(seg) = comp {
            let s = seg.to_string_lossy();
            if !s.is_empty() {
                parts.push(s.into_owned());
            }
        }
    }
    parts.join("/")
}

fn compute_relative_font_path(
    canon_file: &Path,
    raw_file: &Path,
    rel_roots: &[(PathBuf, PathBuf, bool)],
) -> String {
    for (canon_root, _, _) in rel_roots {
        if let Ok(rel) = canon_file.strip_prefix(canon_root) {
            let posix = path_to_posix_rel(rel);
            if !posix.is_empty() {
                return posix;
            }
        }
    }
    for (_, raw_root, _) in rel_roots {
        if let Ok(rel) = raw_file.strip_prefix(raw_root) {
            let posix = path_to_posix_rel(rel);
            if !posix.is_empty() {
                return posix;
            }
        }
    }
    raw_file
        .file_name()
        .or_else(|| canon_file.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "font.ttf".to_string())
}

/// 扫描本地 `.ttf`/`.otf` 字体，返回 `(family, posix_rel_path, canonical_abs_path)`。
///
/// - 扫描根目录先按规范化真实路径去重，且跳过已被外层已扫根目录包含的子目录。
/// - 每个字体文件按规范化真实路径全局去重。
/// - `posix_rel_path` 相对最具体命中的 asset root（最深前缀优先，同深度优先 `extra_roots`），
///   统一使用 `/` 分隔且绝不泄露宿主绝对路径。
pub fn discover_local_fonts_detailed(
    ui_src_dir: &Path,
    extra_roots: &[PathBuf],
) -> Vec<(String, String, PathBuf)> {
    // 1. 收集并规范化全部候选根目录（用于相对路径计算与扫描规划）
    let mut rel_roots: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    let mut push_root = |raw: &Path, is_extra: bool| {
        if !raw.is_dir() {
            return;
        }
        let canon = fs::canonicalize(raw).unwrap_or_else(|_| raw.to_path_buf());
        if let Some(existing) = rel_roots.iter_mut().find(|(c, _, _)| *c == canon) {
            if is_extra {
                existing.2 = true;
            }
        } else {
            rel_roots.push((canon, raw.to_path_buf(), is_extra));
        }
    };

    for er in extra_roots {
        push_root(er, true);
    }
    push_root(ui_src_dir, false);

    // 相对路径匹配表：按路径深度降序，同深度优先 extra_roots
    rel_roots.sort_by(|a, b| {
        b.0.components()
            .count()
            .cmp(&a.0.components().count())
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });

    // 2. 扫描根目录表：按深度升序，跳过已被外层已扫目录覆盖的子目录
    let mut scan_candidates: Vec<PathBuf> = rel_roots.iter().map(|(c, _, _)| c.clone()).collect();
    scan_candidates.sort_by(|a, b| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then_with(|| a.cmp(b))
    });
    let mut scan_roots: Vec<PathBuf> = Vec::new();
    for cand in scan_candidates {
        if scan_roots.iter().any(|ancestor| cand.starts_with(ancestor)) {
            continue;
        }
        scan_roots.push(cand);
    }

    // 3. 递归扫描并按规范化真实路径全局去重
    let mut seen_files: HashSet<PathBuf> = HashSet::new();
    let mut found: Vec<(String, String, PathBuf)> = Vec::new();

    for root in scan_roots {
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let skip = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|name| {
                            matches!(
                                name,
                                "target"
                                    | ".git"
                                    | "node_modules"
                                    | "dist"
                                    | "ui_baked"
                                    | "launcher_ui_baked"
                                    | "runtime_templates"
                            ) || name.ends_with(".app")
                        });
                    if !skip {
                        stack.push(p);
                    }
                } else if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                    let low = ext.to_ascii_lowercase();
                    if low == "ttf" || low == "otf" {
                        let canon_file = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                        if !seen_files.insert(canon_file.clone()) {
                            continue;
                        }
                        let stem = canon_file
                            .file_stem()
                            .or_else(|| p.file_stem())
                            .and_then(|s| s.to_str())
                            .unwrap_or("font")
                            .to_string();
                        let rel_path = compute_relative_font_path(&canon_file, &p, &rel_roots);
                        found.push((stem, rel_path, canon_file));
                    }
                }
            }
        }
    }

    found.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    found
}

pub fn discover_local_fonts(ui_src_dir: &Path, extra_roots: &[PathBuf]) -> Vec<(String, String)> {
    discover_local_fonts_detailed(ui_src_dir, extra_roots)
        .into_iter()
        .map(|(family, rel_path, _abs)| (family, rel_path))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn particles_whitelist_accepts_fireflies_and_rejects_unknown() {
        let dir = std::env::temp_dir().join("saki_ui_checker_fireflies_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(
            dir.join("main_menu.saki.html"),
            r#"<section data-saki-screen="main_menu" data-saki-particles="fireflies"></section>"#,
        )
        .unwrap();
        let rep = ui_check(&dir).unwrap();
        assert!(rep.ok, "fireflies preset should be accepted: {:?}", rep.diagnostics);

        std::fs::write(
            dir.join("main_menu.saki.html"),
            r#"<section data-saki-screen="main_menu" data-saki-particles="not_a_preset"></section>"#,
        )
        .unwrap();
        let bad = ui_check(&dir).unwrap();
        assert!(!bad.ok);
        let e2006 = bad
            .diagnostics
            .iter()
            .find(|d| d.code == "E2006")
            .expect("expected E2006 diagnostic");
        assert!(e2006.hint.contains("fireflies"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_local_fonts_dedups_and_returns_posix_relative_paths() {
        let root = std::env::temp_dir().join("saki_ui_fonts_dedup_rel_test");
        let _ = std::fs::remove_dir_all(&root);
        let ui_src = root.join("ui_src");
        let assets = root.join("Assets");
        let assets_fonts = assets.join("fonts");
        let ui_fonts = ui_src.join("fonts");
        std::fs::create_dir_all(&assets_fonts).unwrap();
        std::fs::create_dir_all(&ui_fonts).unwrap();

        std::fs::write(assets_fonts.join("SourceHanSansCN-Bold.ttf"), b"fake-ttf").unwrap();
        std::fs::write(assets_fonts.join("ChillJinshuSongPro_Soft.otf"), b"fake-otf").unwrap();
        std::fs::write(ui_fonts.join("UiLocal.ttf"), b"fake-local").unwrap();

        // 刻意传入父目录、子目录与重复 extra_roots 模拟真实调用场景
        let extra = vec![root.clone(), assets.clone(), assets.clone()];
        let fonts = discover_local_fonts(&ui_src, &extra);

        assert_eq!(
            fonts,
            vec![
                (
                    "ChillJinshuSongPro_Soft".to_string(),
                    "fonts/ChillJinshuSongPro_Soft.otf".to_string()
                ),
                (
                    "SourceHanSansCN-Bold".to_string(),
                    "fonts/SourceHanSansCN-Bold.ttf".to_string()
                ),
                ("UiLocal".to_string(), "fonts/UiLocal.ttf".to_string()),
            ]
        );
        for (_, rel) in &fonts {
            assert!(!rel.starts_with('/'), "不得以 / 开头: {rel}");
            assert!(!rel.contains('\\'), "不得含反斜杠: {rel}");
            assert!(
                !rel.contains(&root.to_string_lossy().to_string()),
                "不得泄露宿主绝对路径: {rel}"
            );
        }

        let detailed = discover_local_fonts_detailed(&ui_src, &extra);
        assert_eq!(detailed.len(), 3);
        for (_, _, abs_path) in &detailed {
            assert!(abs_path.is_file(), "detailed 应返回有效磁盘路径: {abs_path:?}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn checker_accepts_wave1a_widgets_anims_actions_for_sources_and_binds() {
        let dir = std::env::temp_dir().join("saki_ui_checker_wave1a_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(
            dir.join("screens.saki.html"),
            r#"
            <section data-saki-screen="main_menu">
              <div data-saki-anim="logo-reveal"></div>
              <button data-saki-action="preview_clock_shift" data-saki-widget="button">00:00:00</button>
            </section>
            <section data-saki-screen="flowchart">
              <div data-saki-for="flowchart_chapters">
                <button data-saki-action="{{item.action}}" data-saki-bind="item.label"></button>
              </div>
              <div data-saki-widget="flowchart_cards" data-saki-anim="wipe-stagger"></div>
              <span data-saki-bind="flowchart.active_macro_text"></span>
              <span data-saki-bind="flowchart.progress_unlocked_padded"></span>
              <span data-saki-bind="flowchart.progress_total_padded"></span>
              <span data-saki-bind="flowchart.selected_title"></span>
              <span data-saki-bind="flowchart.selected_recap"></span>
              <button data-saki-action="flowchart_select:n1">选节点</button>
              <button data-saki-action="flowchart_jump_selected">继续</button>
            </section>
            <section data-saki-screen="settings">
              <span data-saki-bind="settings.text_cps_num"></span>
              <span data-saki-bind="settings.auto_forward_num"></span>
              <span data-saki-bind="settings.dialog_opacity_num"></span>
              <span data-saki-bind="settings.master_volume_num"></span>
              <span data-saki-bind="settings.punct_pause_label"></span>
              <span data-saki-bind="settings.preview_telemetry"></span>
              <span data-saki-bind="settings.audio_bus_status"></span>
              <span data-saki-bind="settings.display_mode_short"></span>
              <span data-saki-bind="settings.display_mode_tag"></span>
              <span data-saki-bind="settings.backend_active_label"></span>
              <span data-saki-bind="settings.active_backend_upper"></span>
              <span data-saki-bind="settings.backend_tag"></span>
              <span data-saki-bind="settings.resolution_by_aspect"></span>
              <span data-saki-bind="settings.parallax_tag"></span>
              <span data-saki-bind="settings.fps_hud_tag"></span>
              <div data-saki-widget="audio_meter"></div>
              <div data-saki-widget="aspect_wireframe"></div>
              <button data-saki-action="replay_preview">重播</button>
              <button data-saki-action="settings_set:aspect_ratio:16:10">16:10</button>
            </section>
            <section data-saki-screen="history">
              <button data-saki-action="history_filter:all">全部</button>
              <button data-saki-action="history_filter:dialogue">对白</button>
              <span data-saki-bind="history.entries_label"></span>
              <span data-saki-bind="history.macro_text"></span>
            </section>
            <section data-saki-screen="save">
              <span data-saki-bind="save.page_counter"></span>
              <div data-saki-anim="modal-lock">
                <span data-saki-bind="confirm.title"></span>
                <span data-saki-bind="confirm.detail"></span>
              </div>
              <div data-saki-anim="toast-slide"></div>
            </section>
            "#,
        )
        .unwrap();

        let rep = ui_check(&dir).unwrap();
        assert!(
            rep.ok && rep.error_count() == 0 && rep.warning_count() == 0,
            "wave1a 新增契约应 0 错误 0 警告，实际: {:?}",
            rep.diagnostics
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
