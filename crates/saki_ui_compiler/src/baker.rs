//! 离线 2x PNG 皮肤烘焙器与精确布局提取器（纯 Rust 通过 WebSocket CDP 驱动本地无头 Chrome）。
//!
//! 职责：
//! 1. 先执行 `ui_check` 严格静态校验，不通过拒绝烘焙。
//! 2. 启动临时本地静态 HTTP 服务加载 `ui_src/` 全部 HTML/CSS/本地字体/图片。
//! 3. 启动无头 Chrome (`--headless=new --remote-debugging-port=...`)，使用 `tungstenite` 通过 CDP：
//!    - 精确采集每个界面、每个节点的 `getBoundingClientRect` 与 `getComputedStyle`（含悬停色表）。
//!    - 对标注 `data-saki-bake="skin" | "states" | "slice9"` 的装饰/按钮/纸张面板截取 2x DPR 透明底 PNG 皮肤。
//! 4. 输出 `ui_baked/ui_manifest.sakiui` 与 `ui_baked/skins/*.png`。

use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use serde_json::Value;
use tungstenite::Message;

use crate::checker::{discover_local_fonts, ui_check};
use crate::manifest::{
    BakedSkinSpec, CompiledNode, CompiledScreen, FontAsset, NodeBinding, NodeVisualStyle,
    UiManifest,
};

pub struct BakeOptions {
    pub ui_src_dir: PathBuf,
    pub out_baked_dir: PathBuf,
    /// 可选：仅在显式需要时才生成强类型 `screens.rs`；默认 `None`（游戏 UI 纯数据化，由 `AssetStore` 加载）。
    pub out_rs_path: Option<PathBuf>,
    pub extra_asset_roots: Vec<PathBuf>,
    pub use_chrome: bool,
}

impl Default for BakeOptions {
    fn default() -> Self {
        Self {
            ui_src_dir: PathBuf::new(),
            out_baked_dir: PathBuf::new(),
            out_rs_path: None,
            extra_asset_roots: Vec::new(),
            use_chrome: true,
        }
    }
}

pub fn find_chrome_binary() -> Option<PathBuf> {
    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ];
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

struct ActiveBakeRecord {
    id: u64,
    child: Arc<Mutex<Option<Child>>>,
    tmp_profile: PathBuf,
}

static NEXT_BAKE_SEQ: AtomicU64 = AtomicU64::new(1);
static ACTIVE_BAKE_CHILDREN: OnceLock<Mutex<Vec<ActiveBakeRecord>>> = OnceLock::new();

fn active_bake_registry() -> &'static Mutex<Vec<ActiveBakeRecord>> {
    ACTIVE_BAKE_CHILDREN.get_or_init(|| Mutex::new(Vec::new()))
}

fn register_active_bake_child(child: Arc<Mutex<Option<Child>>>, tmp_profile: PathBuf) -> u64 {
    let id = NEXT_BAKE_SEQ.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut list) = active_bake_registry().lock() {
        list.push(ActiveBakeRecord {
            id,
            child,
            tmp_profile,
        });
    }
    id
}

fn unregister_active_bake_child(id: u64) {
    if let Ok(mut list) = active_bake_registry().lock() {
        list.retain(|rec| rec.id != id);
    }
}

/// 强制终止当前进程内仍在运行的全部无头 Chrome 烘焙子进程并清理其临时配置目录。
/// 供启动器/工作台窗口退出时调用，彻底避免关闭窗口后遗留孤儿 Chrome 进程与临时垃圾目录。
pub fn terminate_active_bake_children() {
    let records: Vec<ActiveBakeRecord> = active_bake_registry()
        .lock()
        .map(|mut list| std::mem::take(&mut *list))
        .unwrap_or_default();
    for rec in records {
        if let Ok(mut guard) = rec.child.lock() {
            if let Some(mut ch) = guard.take() {
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }
        let _ = fs::remove_dir_all(&rec.tmp_profile);
    }
}

struct ChromeBakeGuard {
    id: u64,
    child: Arc<Mutex<Option<Child>>>,
    tmp_profile: PathBuf,
}

impl Drop for ChromeBakeGuard {
    fn drop(&mut self) {
        unregister_active_bake_child(self.id);
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut ch) = guard.take() {
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }
        let _ = fs::remove_dir_all(&self.tmp_profile);
    }
}

struct StagingBakeDir {
    path: PathBuf,
}

impl StagingBakeDir {
    fn create_for(out_baked_dir: &Path) -> Result<Self> {
        let parent = out_baked_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let seq = NEXT_BAKE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir_name = format!(".saki_ui_bake_staging_{}_{}", std::process::id(), seq);
        let path = parent.join(dir_name);
        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }
        fs::create_dir_all(path.join("skins"))?;
        Ok(Self { path })
    }
}

impl Drop for StagingBakeDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn replace_dir_atomically(staged_dir: &Path, target_dir: &Path) -> Result<()> {
    let parent = target_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let seq = NEXT_BAKE_SEQ.fetch_add(1, Ordering::Relaxed);
    let backup = parent.join(format!(".skins_prev_{}_{}", std::process::id(), seq));
    let had_existing = target_dir.exists();
    if had_existing {
        fs::rename(target_dir, &backup).with_context(|| {
            format!(
                "备份旧皮肤目录失败: {} -> {}",
                target_dir.display(),
                backup.display()
            )
        })?;
    }
    if let Err(err) = fs::rename(staged_dir, target_dir) {
        if had_existing {
            let _ = fs::rename(&backup, target_dir);
        }
        return Err(err).with_context(|| {
            format!(
                "原子替换皮肤目录失败: {} -> {}",
                staged_dir.display(),
                target_dir.display()
            )
        });
    }
    if had_existing {
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(())
}

fn commit_staged_bake_dir(staging_dir: &Path, out_baked_dir: &Path, replace_skins: bool) -> Result<()> {
    fs::create_dir_all(out_baked_dir)?;
    if replace_skins {
        let staged_skins = staging_dir.join("skins");
        if staged_skins.is_dir() {
            replace_dir_atomically(&staged_skins, &out_baked_dir.join("skins"))?;
        }
    } else {
        fs::create_dir_all(out_baked_dir.join("skins"))?;
    }

    let staged_manifest = staging_dir.join(crate::manifest::UI_MANIFEST_COMPACT_FILE);
    let target_manifest = out_baked_dir.join(crate::manifest::UI_MANIFEST_COMPACT_FILE);
    if fs::rename(&staged_manifest, &target_manifest).is_err() {
        fs::copy(&staged_manifest, &target_manifest).with_context(|| {
            format!(
                "写入目标 UI 清单失败: {} -> {}",
                staged_manifest.display(),
                target_manifest.display()
            )
        })?;
    }
    let legacy_json = out_baked_dir.join(crate::manifest::UI_MANIFEST_LEGACY_JSON_FILE);
    if legacy_json.is_file() {
        let _ = fs::remove_file(legacy_json);
    }
    Ok(())
}

fn node_has_missing_skin(node: &CompiledNode, baked_dir: &Path) -> bool {
    if let Some(skin) = &node.baked_skin {
        if !skin.normal_png.is_empty() && !baked_dir.join(&skin.normal_png).is_file() {
            return true;
        }
        for opt_png in [&skin.hover_png, &skin.active_png, &skin.mask_png] {
            if let Some(rel) = opt_png {
                if !rel.is_empty() && !baked_dir.join(rel).is_file() {
                    return true;
                }
            }
        }
    }
    node.children
        .iter()
        .any(|child| node_has_missing_skin(child, baked_dir))
}

/// 检查已烘焙清单引用的 2x 皮肤 PNG 是否存在磁盘缺失（例如历史上烘焙被中途强杀导致 `skins/` 残缺）。
pub fn has_missing_baked_skins(manifest: &UiManifest, baked_dir: &Path) -> bool {
    manifest.screens.iter().any(|screen| {
        screen
            .nodes
            .iter()
            .any(|node| node_has_missing_skin(node, baked_dir))
    })
}

pub fn bake_ui(opts: &BakeOptions) -> Result<UiManifest> {
    let report = ui_check(&opts.ui_src_dir)?;
    if !report.ok {
        let summary: Vec<String> = report
            .diagnostics
            .iter()
            .map(|d| format!("{}:{}:{} [{}] {}", d.file, d.line, d.col, d.code, d.message))
            .collect();
        return Err(anyhow!("UI 静态检查未通过，无法烘焙:\n{}", summary.join("\n")));
    }

    // 原子化分阶段烘焙：全程只写入同级临时 staging 目录，绝不在中途破坏已有的 `ui_baked/skins/` 与清单。
    let staging = StagingBakeDir::create_for(&opts.out_baked_dir)?;
    let staged_opts = BakeOptions {
        ui_src_dir: opts.ui_src_dir.clone(),
        out_baked_dir: staging.path.clone(),
        out_rs_path: None,
        extra_asset_roots: opts.extra_asset_roots.clone(),
        use_chrome: opts.use_chrome,
    };

    let fonts: Vec<FontAsset> = discover_local_fonts(&opts.ui_src_dir, &opts.extra_asset_roots)
        .into_iter()
        .map(|(family, path)| FontAsset { family, path })
        .collect();

    // 提取 CSS 中的 :hover / :active 颜色覆盖表（供原生 120ms 状态插值与无头兜底）
    let mut combined_css = String::new();
    for css_rel in &report.css_files {
        if let Ok(c) = fs::read_to_string(opts.ui_src_dir.join(css_rel)) {
            combined_css.push_str(&c);
            combined_css.push('\n');
        }
    }
    let state_overrides = parse_css_state_overrides(&combined_css);

    let (screens, baked_with_chrome) = if opts.use_chrome {
        if let Some(chrome_bin) = find_chrome_binary() {
            let scrs = bake_with_headless_chrome(
                &chrome_bin,
                &staged_opts,
                &report.html_files,
                &report.css_files,
                &state_overrides,
            )
            .context("Chrome CDP 精确布局与皮肤烘焙失败（拒绝静默降级为无 Flexbox/Grid 的静态解析以免破坏界面布局；若确实无浏览器请显式传 --no-chrome）")?;
            if scrs.is_empty() {
                return Err(anyhow!("Chrome CDP 烘焙返回了空的界面列表"));
            }
            (scrs, true)
        } else {
            eprintln!("[saki_ui_compiler] 未检测到本地 Chrome/Chromium/Edge，使用静态解析兜底");
            (
                static_fallback_compile(
                    &opts.ui_src_dir,
                    &report.html_files,
                    &combined_css,
                    &state_overrides,
                ),
                false,
            )
        }
    } else {
        (
            static_fallback_compile(
                &opts.ui_src_dir,
                &report.html_files,
                &combined_css,
                &state_overrides,
            ),
            false,
        )
    };

    let manifest = UiManifest {
        version: crate::manifest::UI_MANIFEST_CURRENT_VERSION,
        canvas: [1280, 720],
        source_hash: report.source_hash,
        baked_with_chrome,
        fonts,
        screens,
    };

    let _manifest_path = crate::manifest::write_manifest_to_dir(&staging.path, &manifest)?;
    commit_staged_bake_dir(&staging.path, &opts.out_baked_dir, baked_with_chrome)?;

    if let Some(rs_out) = &opts.out_rs_path {
        crate::codegen::generate_rust_bindings(&manifest, rs_out)?;
    }
    Ok(manifest)
}

#[derive(Debug, Default, Clone)]
struct CssStateOverride {
    hover_bg: Option<[f32; 4]>,
    hover_color: Option<[f32; 4]>,
    hover_border: Option<[f32; 4]>,
    hover_text_glow: Option<[f32; 4]>,
    hover_glow: Option<[f32; 4]>,
    hover_translate: [f32; 2],
    hover_underline: Option<[f32; 4]>,
    active_bg: Option<[f32; 4]>,
    active_color: Option<[f32; 4]>,
    active_border: Option<[f32; 4]>,
    active_border_width: Option<f32>,
    active_border_bottom_color: Option<[f32; 4]>,
    active_border_bottom_width: Option<f32>,
    active_opacity: Option<f32>,
    active_text_glow: Option<[f32; 4]>,
    active_glow: Option<[f32; 4]>,
    accent_bar_left: Option<[f32; 4]>,
}

fn strip_css_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("*/") {
            rest = &after[end + 2..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn strip_css_important(v: &str) -> &str {
    let trimmed = v.trim();
    if trimmed.len() >= 10 {
        let split_at = trimmed.len() - 10;
        if trimmed.is_char_boundary(split_at)
            && trimmed[split_at..].eq_ignore_ascii_case("!important")
        {
            return trimmed[..split_at].trim();
        }
    }
    trimmed
}

fn iter_css_blocks(css: &str) -> Vec<(&str, &str)> {
    let mut blocks = Vec::new();
    let bytes = css.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let Some(rel_open) = css[pos..].find('{') else {
            break;
        };
        let open = pos + rel_open;
        let sel_part = css[pos..open].trim();
        let mut depth = 1i32;
        let mut i = open + 1;
        while i < bytes.len() && depth > 0 {
            match bytes[i] {
                b'{' => depth += 1,
                b'}' => depth -= 1,
                _ => {}
            }
            i += 1;
        }
        if depth != 0 {
            break;
        }
        let close = i - 1;
        let body = &css[open + 1..close];
        if !sel_part.starts_with('@') {
            blocks.push((sel_part, body));
        }
        pos = close + 1;
    }
    blocks
}

fn collect_root_css_vars(blocks: &[(&str, &str)]) -> HashMap<String, String> {
    let mut vars = HashMap::new();
    for &(sel_part, body) in blocks {
        let is_default_root = sel_part.split(',').any(|raw_sel| {
            let s = raw_sel.trim();
            !s.contains(".saki-dark") && (s == ":root" || s == ".saki-screen")
        });
        if !is_default_root {
            continue;
        }
        for decl in body.split(';') {
            if let Some((prop, val)) = decl.split_once(':') {
                let p = prop.trim();
                if p.starts_with("--") {
                    vars.insert(p.to_string(), strip_css_important(val).to_string());
                }
            }
        }
    }
    vars
}

fn expand_css_vars(raw: &str, vars: &HashMap<String, String>) -> String {
    expand_css_vars_depth(raw, vars, 0)
}

fn expand_css_vars_depth(raw: &str, vars: &HashMap<String, String>, depth: usize) -> String {
    const MAX_DEPTH: usize = 6;
    if depth >= MAX_DEPTH || !raw.contains('(') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let is_var_call = matches!(bytes[i], b'v' | b'V')
            && i + 4 <= bytes.len()
            && bytes[i..i + 4].eq_ignore_ascii_case(b"var(")
            && (i == 0
                || !matches!(
                    bytes[i - 1],
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-'
                ));
        if is_var_call {
            let open = i + 3;
            let mut paren_depth = 0i32;
            let mut close = None;
            let mut first_comma = None;
            for j in open..bytes.len() {
                match bytes[j] {
                    b'(' => paren_depth += 1,
                    b')' => {
                        paren_depth -= 1;
                        if paren_depth == 0 {
                            close = Some(j);
                            break;
                        }
                    }
                    b',' if paren_depth == 1 && first_comma.is_none() => {
                        first_comma = Some(j);
                    }
                    _ => {}
                }
            }
            if let Some(end) = close {
                out.push_str(&raw[cursor..i]);
                let (var_name, fallback) = if let Some(c) = first_comma {
                    (raw[open + 1..c].trim(), Some(raw[c + 1..end].trim()))
                } else {
                    (raw[open + 1..end].trim(), None)
                };
                if let Some(val) = vars.get(var_name) {
                    out.push_str(&expand_css_vars_depth(val, vars, depth + 1));
                } else if let Some(fb) = fallback {
                    out.push_str(&expand_css_vars_depth(fb, vars, depth + 1));
                } else {
                    out.push_str(&raw[i..=end]);
                }
                cursor = end + 1;
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&raw[cursor..]);
    out
}

fn split_selector_segments(sel: &str) -> Vec<&str> {
    let mut segs = Vec::new();
    let bytes = sel.as_bytes();
    let mut bracket_depth = 0i32;
    let mut paren_depth = 0i32;
    let mut start: Option<usize> = None;
    for i in 0..bytes.len() {
        let b = bytes[i];
        match b {
            b'[' => {
                bracket_depth += 1;
                if start.is_none() {
                    start = Some(i);
                }
            }
            b']' => {
                bracket_depth = (bracket_depth - 1).max(0);
            }
            b'(' => {
                paren_depth += 1;
                if start.is_none() {
                    start = Some(i);
                }
            }
            b')' => {
                paren_depth = (paren_depth - 1).max(0);
            }
            b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'+' | b'~'
                if bracket_depth == 0 && paren_depth == 0 =>
            {
                if let Some(s) = start.take() {
                    let seg = sel[s..i].trim();
                    if !seg.is_empty() {
                        segs.push(seg);
                    }
                }
            }
            _ => {
                if start.is_none() {
                    start = Some(i);
                }
            }
        }
    }
    if let Some(s) = start {
        let seg = sel[s..].trim();
        if !seg.is_empty() {
            segs.push(seg);
        }
    }
    segs
}

fn has_pseudo(seg: &str, pseudo: &str) -> bool {
    let bytes = seg.as_bytes();
    let p_bytes = pseudo.as_bytes();
    let mut bracket_depth = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = (bracket_depth - 1).max(0),
            b':' if bracket_depth == 0 => {
                let prev_colon = i > 0 && bytes[i - 1] == b':';
                if !prev_colon
                    && i + p_bytes.len() <= bytes.len()
                    && bytes[i..i + p_bytes.len()].eq_ignore_ascii_case(p_bytes)
                {
                    let next_idx = i + p_bytes.len();
                    let next_ok = next_idx == bytes.len()
                        || !matches!(
                            bytes[next_idx],
                            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-'
                        );
                    if next_ok {
                        return true;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn extract_segment_classes_and_id(seg: &str) -> (Vec<&str>, Option<&str>) {
    let bytes = seg.as_bytes();
    let mut classes = Vec::new();
    let mut id_name = None;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                let mut depth = 1i32;
                i += 1;
                while i < bytes.len() && depth > 0 {
                    match bytes[i] {
                        b'[' => depth += 1,
                        b']' => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
            }
            b':' => break,
            b'.' | b'#' => {
                let marker = bytes[i];
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && !matches!(bytes[end], b'.' | b'#' | b'[' | b':' | b' ' | b'\t')
                {
                    end += 1;
                }
                if end > start {
                    let name = &seg[start..end];
                    if marker == b'.' {
                        classes.push(name);
                    } else {
                        id_name = Some(name);
                    }
                }
                i = end;
            }
            _ => {
                i += 1;
            }
        }
    }
    (classes, id_name)
}

fn extract_px_from_shorthand(s: &str) -> Option<f32> {
    for tok in s.split_whitespace() {
        let t = tok.trim_end_matches(|c| c == ',' || c == ';');
        if t.len() > 2 {
            let split_at = t.len() - 2;
            if t.is_char_boundary(split_at) && t[split_at..].eq_ignore_ascii_case("px") {
                if let Ok(n) = t[..split_at].parse::<f32>() {
                    return Some(n);
                }
            }
        }
    }
    if s.trim() == "0" {
        return Some(0.0);
    }
    None
}

fn parse_translate_xy(v: &str) -> Option<[f32; 2]> {
    let low = v.to_ascii_lowercase();
    let mut tx = 0.0f32;
    let mut ty = 0.0f32;
    let mut found = false;
    if let Some(i) = low.find("translatex(") {
        if let Some(end) = low[i + 11..].find(')') {
            let s = low[i + 11..i + 11 + end].trim().trim_end_matches("px");
            if let Ok(n) = s.parse::<f32>() {
                tx = n;
                found = true;
            }
        }
    }
    if let Some(i) = low.find("translatey(") {
        if let Some(end) = low[i + 11..].find(')') {
            let s = low[i + 11..i + 11 + end].trim().trim_end_matches("px");
            if let Ok(n) = s.parse::<f32>() {
                ty = n;
                found = true;
            }
        }
    }
    if found { Some([tx, ty]) } else { None }
}

fn parse_css_state_overrides(css: &str) -> HashMap<String, CssStateOverride> {
    let stripped = strip_css_comments(css);
    let blocks = iter_css_blocks(&stripped);
    let vars = collect_root_css_vars(&blocks);
    let mut map: HashMap<String, CssStateOverride> = HashMap::new();

    for (sel_part, body) in blocks {
        for raw_sel in sel_part.split(',') {
            let sel = raw_sel.trim();
            if sel.is_empty() || sel.contains(".saki-dark") {
                continue;
            }
            let segments = split_selector_segments(sel);
            let Some(&last_seg) = segments.last() else {
                continue;
            };
            let is_after = last_seg.contains("::after");
            let is_before = last_seg.contains("::before");
            let is_hover = has_pseudo(last_seg, ":hover");
            let (seg_classes, seg_id) = extract_segment_classes_and_id(last_seg);
            let has_state_class = seg_classes
                .iter()
                .any(|c| matches!(*c, "is-active" | "is-selected" | "is-locked" | "active"));
            let has_selected_attr = last_seg.contains("[data-saki-selected")
                && !last_seg.contains("[data-saki-selected=\"false\"]");
            let is_active = has_pseudo(last_seg, ":active") || has_state_class || has_selected_attr;

            if !is_hover && !is_active {
                continue;
            }
            let clean = seg_classes
                .iter()
                .rev()
                .find(|c| !matches!(**c, "is-active" | "is-selected" | "is-locked" | "active"))
                .copied()
                .or(seg_id)
                .unwrap_or("");
            if clean.is_empty() {
                continue;
            }
            let entry = map.entry(clean.to_string()).or_default();
            if is_hover && is_after {
                // 如 `.quick-action:hover::after` 悬停底线展开效果
                for decl in body.split(';') {
                    if let Some((prop, val)) = decl.split_once(':') {
                        let p = prop.trim().to_ascii_lowercase();
                        let expanded = expand_css_vars(strip_css_important(val), &vars);
                        let v = expanded.trim();
                        if p == "background" || p == "background-color" {
                            if let Some(c) =
                                extract_color_from_shorthand(v).or_else(|| parse_css_color(v))
                            {
                                entry.hover_underline = Some(c);
                            }
                        } else if p == "opacity" && entry.hover_underline.is_none() {
                            entry.hover_underline = Some([0.93, 0.92, 0.98, 0.86]);
                        }
                    }
                }
                continue;
            }
            if is_after || is_before {
                continue;
            }
            for decl in body.split(';') {
                let Some((prop, val)) = decl.split_once(':') else {
                    continue;
                };
                let p = prop.trim().to_ascii_lowercase();
                let expanded = expand_css_vars(strip_css_important(val), &vars);
                let v = expanded.trim();
                if is_hover {
                    if p == "background" || p == "background-color" {
                        if let Some(c) =
                            parse_css_color(v).or_else(|| extract_color_from_shorthand(v))
                        {
                            entry.hover_bg = Some(c);
                        }
                    } else if p == "color" {
                        if let Some(c) = parse_css_color(v) {
                            entry.hover_color = Some(c);
                        }
                    } else if p == "border-color" || p == "border" || p == "border-bottom-color" {
                        if let Some(c) =
                            parse_css_color(v).or_else(|| extract_color_from_shorthand(v))
                        {
                            entry.hover_border = Some(c);
                        }
                    } else if p == "text-shadow" {
                        if let Some(c) = extract_glow_color_from_shadow(v) {
                            entry.hover_text_glow = Some(c);
                        }
                    } else if p == "box-shadow" {
                        if let Some(c) = extract_glow_color_from_shadow(v) {
                            entry.hover_glow = Some(c);
                        }
                    } else if p == "transform" {
                        if let Some(tr) = parse_translate_xy(v) {
                            entry.hover_translate = tr;
                        }
                    }
                } else if is_active {
                    if p == "background" || p == "background-color" {
                        if let Some(c) =
                            parse_css_color(v).or_else(|| extract_color_from_shorthand(v))
                        {
                            entry.active_bg = Some(c);
                        }
                    } else if p == "color" {
                        if let Some(c) = parse_css_color(v) {
                            entry.active_color = Some(c);
                        }
                    } else if p == "border-color" || p == "border" {
                        if let Some(c) =
                            parse_css_color(v).or_else(|| extract_color_from_shorthand(v))
                        {
                            entry.active_border = Some(c);
                        }
                        if p == "border" {
                            if let Some(w) = extract_px_from_shorthand(v) {
                                entry.active_border_width = Some(w);
                            }
                        }
                    } else if p == "border-width" {
                        if let Some(w) = extract_px_from_shorthand(v) {
                            entry.active_border_width = Some(w);
                        }
                    } else if p == "opacity" {
                        if let Ok(op) = v.parse::<f32>() {
                            entry.active_opacity = Some(op);
                        }
                    } else if p == "border-bottom" || p == "border-bottom-color" {
                        if let Some(c) =
                            parse_css_color(v).or_else(|| extract_color_from_shorthand(v))
                        {
                            entry.active_border_bottom_color = Some(c);
                        }
                        if p == "border-bottom" {
                            if let Some(w) = extract_px_from_shorthand(v) {
                                entry.active_border_bottom_width = Some(w);
                            }
                        }
                    } else if p == "border-bottom-width" {
                        if let Some(w) = extract_px_from_shorthand(v) {
                            entry.active_border_bottom_width = Some(w);
                        }
                    } else if p == "border-left-color" || p == "border-left" {
                        if let Some(c) =
                            parse_css_color(v).or_else(|| extract_color_from_shorthand(v))
                        {
                            entry.accent_bar_left = Some(c);
                        }
                    } else if p == "text-shadow" {
                        if let Some(c) = extract_glow_color_from_shadow(v) {
                            entry.active_text_glow = Some(c);
                        }
                    } else if p == "box-shadow" {
                        if let Some(c) = extract_glow_color_from_shadow(v) {
                            entry.active_glow = Some(c);
                        }
                    }
                }
            }
        }
    }
    map
}

fn pick_free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

fn bake_with_headless_chrome(
    chrome_bin: &Path,
    opts: &BakeOptions,
    html_files: &[String],
    css_files: &[String],
    state_overrides: &HashMap<String, CssStateOverride>,
) -> Result<Vec<CompiledScreen>> {
    let http_port = pick_free_port()?;
    let cdp_port = pick_free_port()?;

    // 拼接离线烘焙专用 HTML 挂载页
    let mut style_tags = String::new();
    for css in css_files {
        style_tags.push_str(&format!("<link rel=\"stylesheet\" href=\"/ui/{css}\">\n"));
    }
    let mut body_html = String::new();
    for html in html_files {
        let raw = fs::read_to_string(opts.ui_src_dir.join(html)).unwrap_or_default();
        let inner = extract_body_fragment(&raw);
        body_html.push_str(&format!(
            "\n<!-- source:{html} -->\n<div class=\"saki-file-wrap\" data-source-file=\"{html}\">{inner}</div>\n"
        ));
    }
    let harness_html = format!(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<style>
  html, body {{ margin: 0; padding: 0; width: 1280px; height: 720px; overflow: hidden; background: transparent; }}
  * {{ box-sizing: border-box; }}
  [data-saki-screen] {{ position: absolute; left: 0; top: 0; width: 1280px; height: 720px; display: none; }}
  [data-saki-screen].__bake_active {{ display: block !important; }}
</style>
{style_tags}
</head>
<body>{body_html}</body>
</html>"#
    );

    // 启动一次性本地 HTTP 资产服务器
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop_flag);
    let ui_root = opts.ui_src_dir.clone();
    let extra_roots = opts.extra_asset_roots.clone();
    let server = tiny_http::Server::http(("127.0.0.1", http_port))
        .map_err(|e| anyhow!("启动烘焙静态服务失败: {e}"))?;
    let http_thread = thread::spawn(move || {
        while !stop_clone.load(Ordering::Relaxed) {
            if let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(50)) {
                let url_path = req.url().split('?').next().unwrap_or("/");
                if url_path == "/" || url_path == "/harness.html" {
                    let resp = tiny_http::Response::from_string(harness_html.clone()).with_header(
                        tiny_http::Header::from_bytes(
                            &b"Content-Type"[..],
                            &b"text/html; charset=utf-8"[..],
                        )
                        .unwrap(),
                    );
                    let _ = req.respond(resp);
                    continue;
                }
                let rel = crate::strip_ui_http_asset_prefix(url_path);
                let found = crate::resolve_ui_static_file(&ui_root, &extra_roots, &rel);
                if let Some(fp) = found {
                    if let Ok(bytes) = fs::read(&fp) {
                        let mime = guess_mime(&fp);
                        let resp = tiny_http::Response::from_data(bytes).with_header(
                            tiny_http::Header::from_bytes(&b"Content-Type"[..], mime.as_bytes())
                                .unwrap(),
                        );
                        let _ = req.respond(resp);
                        continue;
                    }
                }
                let _ = req.respond(tiny_http::Response::from_string("Not found").with_status_code(404));
            }
        }
    });

    // 启动无头 Chrome + CDP 端口（禁用扩展/同步/钥匙串/组件更新以加速冷启并捕获 stderr 诊断）
    let tmp_profile = std::env::temp_dir().join(format!("saki_chrome_bake_{cdp_port}"));
    let _ = fs::create_dir_all(&tmp_profile);
    let stderr_log_path = tmp_profile.join("chrome_stderr.log");
    let stderr_stdio = fs::File::create(&stderr_log_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());
    let chrome: Child = Command::new(chrome_bin)
        .args([
            "--headless=new",
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-networking",
            "--disable-extensions",
            "--disable-sync",
            "--disable-component-update",
            "--disable-default-apps",
            "--disable-domain-reliability",
            "--disable-background-timer-throttling",
            "--disable-renderer-backgrounding",
            "--disable-features=Translate,OptimizationHints,MediaRouter,CalculateNativeWinOcclusion",
            "--metrics-recording-only",
            "--mute-audio",
            "--no-pings",
            "--password-store=basic",
            "--use-mock-keychain",
            "--window-size=1280,720",
            "--force-device-scale-factor=2",
            &format!("--remote-debugging-port={cdp_port}"),
            &format!("--user-data-dir={}", tmp_profile.display()),
            &format!("http://127.0.0.1:{http_port}/harness.html"),
        ])
        .stdout(Stdio::null())
        .stderr(stderr_stdio)
        .spawn()
        .context("启动无头 Chrome 失败")?;
    let chrome_shared = Arc::new(Mutex::new(Some(chrome)));
    let bake_id = register_active_bake_child(Arc::clone(&chrome_shared), tmp_profile.clone());
    let _chrome_guard = ChromeBakeGuard {
        id: bake_id,
        child: Arc::clone(&chrome_shared),
        tmp_profile: tmp_profile.clone(),
    };

    let result = run_cdp_bake_session(cdp_port, &chrome_shared, opts, state_overrides).map_err(|e| {
        let tail = fs::read_to_string(&stderr_log_path)
            .ok()
            .map(|s| {
                let t = s.trim();
                if t.len() > 600 {
                    t[t.len() - 600..].to_string()
                } else {
                    t.to_string()
                }
            })
            .unwrap_or_default();
        if tail.is_empty() {
            e
        } else {
            anyhow!("{e}\nChrome stderr:\n{tail}")
        }
    });

    drop(_chrome_guard);
    stop_flag.store(true, Ordering::Relaxed);
    let _ = http_thread.join();

    result
}

struct CdpClient {
    ws: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>,
    next_id: u64,
}

impl CdpClient {
    fn connect(port: u16, chrome: &Arc<Mutex<Option<Child>>>) -> Result<Self> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let ws_url = loop {
            if let Ok(mut guard) = chrome.lock() {
                match guard.as_mut() {
                    Some(ch) => {
                        if let Ok(Some(status)) = ch.try_wait() {
                            return Err(anyhow!("无头 Chrome 提前退出（退出码: {status}）"));
                        }
                    }
                    None => {
                        return Err(anyhow!("无头 Chrome 烘焙已被中止"));
                    }
                }
            }
            if Instant::now() > deadline {
                return Err(anyhow!("等待 Chrome CDP 端口 {port} 就绪超时（30s）"));
            }
            if let Ok(mut stream) = std::net::TcpStream::connect_timeout(
                &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                Duration::from_millis(500),
            ) {
                use std::io::{Read, Write};
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                let req = format!(
                    "GET /json HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                );
                if stream.write_all(req.as_bytes()).is_ok() {
                    let mut resp = String::new();
                    let _ = stream.read_to_string(&mut resp);
                    if let Some((_, body)) = resp.split_once("\r\n\r\n") {
                        if let Ok(Value::Array(tabs)) = serde_json::from_str::<Value>(body.trim()) {
                            if let Some(url) = tabs
                                .iter()
                                .find(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
                                .and_then(|t| t.get("webSocketDebuggerUrl"))
                                .and_then(|v| v.as_str())
                            {
                                break url.to_string();
                            }
                        }
                    }
                }
            }
            thread::sleep(Duration::from_millis(120));
        };

        let (ws, _) = tungstenite::connect(&ws_url).context("连接 Chrome CDP WebSocket 失败")?;
        if let tungstenite::stream::MaybeTlsStream::Plain(tcp) = ws.get_ref() {
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(30)));
        }
        Ok(Self { ws, next_id: 1 })
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = serde_json::json!({
            "id": id,
            "method": method,
            "params": params,
        });
        self.ws.send(Message::Text(payload.to_string().into()))?;
        loop {
            let msg = self.ws.read()?;
            if let Message::Text(txt) = msg {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                        if let Some(err) = v.get("error") {
                            return Err(anyhow!("CDP {method} 报错: {err}"));
                        }
                        return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                    }
                }
            }
        }
    }

    fn eval_json(&mut self, expr: &str) -> Result<Value> {
        let res = self.call(
            "Runtime.evaluate",
            serde_json::json!({
                "expression": expr,
                "returnByValue": true,
                "awaitPromise": true,
            }),
        )?;
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }
}

fn run_cdp_bake_session(
    cdp_port: u16,
    chrome: &Arc<Mutex<Option<Child>>>,
    opts: &BakeOptions,
    state_overrides: &HashMap<String, CssStateOverride>,
) -> Result<Vec<CompiledScreen>> {
    let mut cdp = CdpClient::connect(cdp_port, chrome)?;
    cdp.call("Page.enable", serde_json::json!({}))?;
    cdp.call("Runtime.enable", serde_json::json!({}))?;
    cdp.call(
        "Emulation.setDeviceMetricsOverride",
        serde_json::json!({
            "width": 1280,
            "height": 720,
            "deviceScaleFactor": 2,
            "mobile": false,
        }),
    )?;
    cdp.call(
        "Emulation.setDefaultBackgroundColorOverride",
        serde_json::json!({
            "color": { "r": 0, "g": 0, "b": 0, "a": 0 }
        }),
    )?;

    // 清理旧的烘焙皮肤文件，避免历史残留节点混入
    let skins_dir = opts.out_baked_dir.join("skins");
    if let Ok(entries) = fs::read_dir(&skins_dir) {
        for ent in entries.flatten() {
            if ent.path().extension().and_then(|s| s.to_str()) == Some("png") {
                let _ = fs::remove_file(ent.path());
            }
        }
    }

    // 等待字体与所有样式表/<img> 引用的背景图完整加载解码
    let _ = cdp.eval_json(
        r#"(async () => {
            await Promise.all(Array.from(document.fonts).map(f => f.load().catch(() => {})));
            await document.fonts.ready;
            const urls = new Set();
            for (const img of document.querySelectorAll('img[src]')) {
                const s = img.getAttribute('src');
                if (s) urls.add(s);
            }
            for (const sheet of Array.from(document.styleSheets)) {
                let rules;
                try { rules = sheet.cssRules; } catch (_) { continue; }
                for (const r of Array.from(rules || [])) {
                    const txt = r.cssText || '';
                    const matches = txt.matchAll(/url\(["']?([^"')]+)["']?\)/g);
                    for (const m of matches) {
                        if (m[1] && !m[1].startsWith('data:')) urls.add(m[1]);
                    }
                }
            }
            await Promise.all(Array.from(urls).map(u => new Promise(res => {
                const im = new Image();
                im.onload = () => res(true);
                im.onerror = () => res(false);
                im.src = u;
                if (im.complete) res(true);
            })));
            await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
            return document.querySelectorAll('[data-saki-screen]').length;
        })()"#,
    )?;
    thread::sleep(Duration::from_millis(80));

    let screen_list = cdp.eval_json(
        r#"Array.from(document.querySelectorAll('[data-saki-screen]')).map((el, i) => ({
            idx: i,
            id: el.getAttribute('data-saki-screen') || ('screen_' + i),
            file: el.closest('[data-source-file]')?.getAttribute('data-source-file') || 'screens.saki.html'
        }))"#,
    )?;

    let mut compiled_screens = Vec::new();
    let mut seen_skins: HashMap<(u64, usize), String> = HashMap::new();
    let mut referenced_skins: std::collections::HashSet<String> = std::collections::HashSet::new();
    let Some(items) = screen_list.as_array() else {
        return Ok(compiled_screens);
    };

    for item in items {
        let idx = item.get("idx").and_then(|v| v.as_u64()).unwrap_or(0);
        let screen_id = item
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("main_menu")
            .to_string();
        let source_file = item
            .get("file")
            .and_then(|v| v.as_str())
            .unwrap_or("screens.saki.html")
            .to_string();

        let screen_id_json = serde_json::to_string(&screen_id).unwrap_or_else(|_| "\"screen\"".into());
        // 激活当前界面并提取整棵 DOM 树的精确布局与样式
        let extract_js = format!(
            r#"(async () => {{
                const all = Array.from(document.querySelectorAll('[data-saki-screen]'));
                all.forEach((s, i) => s.classList.toggle('__bake_active', i === {idx}));
                await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
                const root = all[{idx}];
                if (!root) return [];
                const patchedEmptyBinds = [];
                for (const bEl of root.querySelectorAll('[data-saki-bind]')) {{
                    const tagL = bEl.tagName.toLowerCase();
                    if (['img', 'input', 'textarea', 'hr', 'br', 'svg', 'canvas'].includes(tagL)) continue;
                    if (bEl.children.length === 0 && (bEl.textContent || '').trim().length === 0) {{
                        const br = bEl.getBoundingClientRect();
                        if (br.height < 2) {{
                            patchedEmptyBinds.push([bEl, bEl.textContent]);
                            bEl.textContent = '\u00A0';
                            bEl.setAttribute('data-__bake-empty-bind', '1');
                        }}
                    }}
                }}
                if (patchedEmptyBinds.length) {{
                    await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
                }}
                const screenId = {screen_id_json};
                // 预扫 document.styleSheets（按 CSS 特异度、级联顺序与 !important 解析声明属性），
                // 用于精确区分 width: auto/fit-content 与显式定宽、定高、脱离文档流及锚点方向。
                const TRACKED_PROPS = [
                    'width', 'height', 'max-height', 'left', 'right', 'top', 'bottom',
                    'margin-left', 'margin-right', 'flex-basis'
                ];
                function splitSelectors(selText) {{
                    const out = [];
                    let cur = '', depthParen = 0, depthBrack = 0;
                    for (let i = 0; i < selText.length; i++) {{
                        const ch = selText[i];
                        if (ch === '(') depthParen++;
                        else if (ch === ')') depthParen = Math.max(0, depthParen - 1);
                        else if (ch === '[') depthBrack++;
                        else if (ch === ']') depthBrack = Math.max(0, depthBrack - 1);
                        if (ch === ',' && depthParen === 0 && depthBrack === 0) {{
                            const s = cur.trim();
                            if (s) out.push(s);
                            cur = '';
                        }} else {{
                            cur += ch;
                        }}
                    }}
                    const last = cur.trim();
                    if (last) out.push(last);
                    return out;
                }}
                function calcSpecificity(sel) {{
                    const cleaned = sel
                        .replace(/:where\([^)]*\)/g, '')
                        .replace(/\[[^\]]*\]/g, '.attr')
                        .replace(/:not\(([^)]*)\)/g, ' $1 ')
                        .replace(/:is\(([^)]*)\)/g, ' $1 ');
                    const a = (cleaned.match(/#[a-zA-Z_-][\w-]*/g) || []).length;
                    const b = (cleaned.match(/\.[a-zA-Z_-][\w-]*/g) || []).length
                        + (cleaned.match(/:[a-zA-Z-]+/g) || []).length;
                    const c = (cleaned.replace(/#[a-zA-Z_-][\w-]*/g, ' ')
                        .replace(/\.[a-zA-Z_-][\w-]*/g, ' ')
                        .replace(/:[a-zA-Z-]+(\([^)]*\))?/g, ' ')
                        .match(/\b[a-zA-Z][a-zA-Z0-9-]*\b/g) || []).length;
                    return [a, b, c];
                }}
                const authoredRules = [];
                let ruleOrder = 0;
                function collectRules(ruleList) {{
                    if (!ruleList) return;
                    for (let i = 0; i < ruleList.length; i++) {{
                        const rule = ruleList[i];
                        if (rule.type === 1 && rule.selectorText && rule.style) {{
                            const decls = [];
                            for (const prop of TRACKED_PROPS) {{
                                const val = rule.style.getPropertyValue(prop);
                                if (val && val.trim()) {{
                                    decls.push([
                                        prop,
                                        val.trim().toLowerCase(),
                                        rule.style.getPropertyPriority(prop) === 'important' ? 1 : 0
                                    ]);
                                }}
                            }}
                            if (decls.length > 0) {{
                                const sels = splitSelectors(rule.selectorText);
                                for (const s of sels) {{
                                    if (s.includes('::') || /:(hover|active|focus|focus-visible|focus-within)\b/.test(s) || s.includes('__bake_hover')) {{
                                        continue;
                                    }}
                                    authoredRules.push({{
                                        sel: s,
                                        spec: calcSpecificity(s),
                                        order: ++ruleOrder,
                                        decls
                                    }});
                                }}
                            }}
                        }} else if (rule.cssRules) {{
                            if (rule.type === 4 && rule.media && rule.media.mediaText) {{
                                try {{
                                    if (!window.matchMedia(rule.media.mediaText).matches) continue;
                                }} catch (_) {{}}
                            }}
                            collectRules(rule.cssRules);
                        }}
                    }}
                }}
                for (let si = 0; si < document.styleSheets.length; si++) {{
                    try {{
                        collectRules(document.styleSheets[si].cssRules);
                    }} catch (_) {{}}
                }}
                function rankHigher(a, b) {{
                    for (let i = 0; i < 6; i++) {{
                        if (a[i] !== b[i]) return a[i] > b[i];
                    }}
                    return false;
                }}
                function getAuthoredProps(el) {{
                    const bestVal = Object.create(null);
                    const bestRank = Object.create(null);
                    for (let i = 0; i < authoredRules.length; i++) {{
                        const r = authoredRules[i];
                        let matched = false;
                        try {{ matched = el.matches(r.sel); }} catch (_) {{}}
                        if (!matched) continue;
                        for (let j = 0; j < r.decls.length; j++) {{
                            const [prop, val, imp] = r.decls[j];
                            const rank = [imp, 0, r.spec[0], r.spec[1], r.spec[2], r.order];
                            if (!bestRank[prop] || rankHigher(rank, bestRank[prop])) {{
                                bestRank[prop] = rank;
                                bestVal[prop] = val;
                            }}
                        }}
                    }}
                    if (el.style) {{
                        for (const prop of TRACKED_PROPS) {{
                            const val = el.style.getPropertyValue(prop);
                            if (val && val.trim()) {{
                                const imp = el.style.getPropertyPriority(prop) === 'important' ? 1 : 0;
                                const rank = [imp, 1, 0, 0, 0, 1e9];
                                if (!bestRank[prop] || rankHigher(rank, bestRank[prop])) {{
                                    bestRank[prop] = rank;
                                    bestVal[prop] = val.trim().toLowerCase();
                                }}
                            }}
                        }}
                    }}
                    return bestVal;
                }}
                function isAutoSizeKeyword(v) {{
                    return !v || v === 'auto' || v === 'initial' || v === 'unset' || v === 'inherit' || v === 'revert';
                }}
                function isContentSizeKeyword(v) {{
                    return v === 'fit-content' || v === 'max-content' || v === 'min-content';
                }}
                let counter = 0;
                function walk(el, parentCs, parentEl) {{
                    const rect = el.getBoundingClientRect();
                    const cs = getComputedStyle(el);
                    if (cs.display === 'none') return null;
                    const nid = el.id || ('n_' + (++counter));
                    el.setAttribute('data-__bake-key', screenId + ':' + nid);
                    let directText = '';
                    if (!el.hasAttribute('data-__bake-empty-bind')) {{
                        for (const child of el.childNodes) {{
                            if (child.nodeType === 3) directText += child.nodeValue;
                        }}
                        directText = directText.replace(/\s+/g, ' ').trim();
                    }}
                    const children = [];
                    for (const ch of el.children) {{
                        const c = walk(ch, cs, el);
                        if (c) children.push(c);
                    }}
                    const bgImg = cs.backgroundImage && cs.backgroundImage.startsWith('url(')
                        ? cs.backgroundImage.slice(4, -1).replace(/^["']|["']$/g, '')
                        : null;
                    const imgSrc = el.tagName === 'IMG' ? el.getAttribute('src') : null;
                    const padT = parseFloat(cs.paddingTop) || 0;
                    const padB = parseFloat(cs.paddingBottom) || 0;
                    const innerH = Math.max(0, rect.height - padT - padB);
                    const lh = parseFloat(cs.lineHeight) || ((parseFloat(cs.fontSize) || 16) * 1.45);
                    const bt = parseFloat(cs.borderTopWidth) || 0;
                    const br = parseFloat(cs.borderRightWidth) || 0;
                    const bb = parseFloat(cs.borderBottomWidth) || 0;
                    const bl = parseFloat(cs.borderLeftWidth) || 0;
                    const uniformBorder = bt > 0 && br > 0 && bb > 0 && bl > 0;
                    const tagLow = el.tagName.toLowerCase();
                    // 7 项通用防溢出排版元数据提取
                    const ap = getAuthoredProps(el);
                    const outOfFlow = cs.position === 'absolute' || cs.position === 'fixed';
                    const textEllipsis = cs.textOverflow === 'ellipsis';
                    const parentDisp = parentCs ? (parentCs.display || '') : '';
                    const parentFlexDir = parentCs ? (parentCs.flexDirection || 'row') : 'row';
                    const parentIsRowFlex = parentDisp.includes('flex') && !parentFlexDir.startsWith('column');
                    const parentIsColFlex = parentDisp.includes('flex') && parentFlexDir.startsWith('column');
                    const parentIsGrid = parentDisp.includes('grid');
                    const authW = ap['width'] || '';
                    const authH = ap['height'] || '';
                    const authMaxH = ap['max-height'] || '';
                    const authL = ap['left'] || '';
                    const authR = ap['right'] || '';
                    const authT = ap['top'] || '';
                    const authB = ap['bottom'] || '';
                    const authML = ap['margin-left'] || '';
                    const authMR = ap['margin-right'] || '';
                    const authFlexBasis = ap['flex-basis'] || '';
                    const hasAuthL = authL !== '' && authL !== 'auto';
                    const hasAuthR = authR !== '' && authR !== 'auto';
                    const hasAuthT = authT !== '' && authT !== 'auto';
                    const hasAuthB = authB !== '' && authB !== 'auto';
                    let widthAuto = false;
                    let widthFixed = false;
                    if (isContentSizeKeyword(authW)) {{
                        widthAuto = true;
                    }} else if (!isAutoSizeKeyword(authW)) {{
                        widthFixed = true;
                    }} else if (outOfFlow) {{
                        if (hasAuthL && hasAuthR) widthFixed = true;
                        else widthAuto = true;
                    }} else if (cs.display.startsWith('inline')) {{
                        widthAuto = true;
                    }} else if (parentIsRowFlex) {{
                        const fg = parseFloat(cs.flexGrow) || 0;
                        const hasFixedBasis = authFlexBasis !== '' && authFlexBasis !== 'auto' && authFlexBasis !== 'content';
                        if (fg > 0 || hasFixedBasis) widthFixed = true;
                        else widthAuto = true;
                    }} else if (parentIsColFlex) {{
                        const effAlign = (cs.alignSelf && cs.alignSelf !== 'auto') ? cs.alignSelf : (parentCs ? parentCs.alignItems : 'stretch');
                        if (effAlign === 'stretch' || effAlign === 'normal') widthFixed = true;
                        else widthAuto = true;
                    }} else if (parentIsGrid) {{
                        const effJust = (cs.justifySelf && cs.justifySelf !== 'auto') ? cs.justifySelf : (parentCs ? parentCs.justifyItems : 'stretch');
                        if (effJust === 'stretch' || effJust === 'normal' || effJust === 'auto') widthFixed = true;
                        else widthAuto = true;
                    }} else if (cs.cssFloat && cs.cssFloat !== 'none') {{
                        widthAuto = true;
                    }} else {{
                        widthFixed = true;
                    }}
                    const lineClamp = parseInt(cs.webkitLineClamp || cs.lineClamp || '0', 10) || 0;
                    const heightFixed = (!isAutoSizeKeyword(authH) && !isContentSizeKeyword(authH))
                        || (outOfFlow && hasAuthT && hasAuthB)
                        || (authMaxH !== '' && authMaxH !== 'none')
                        || lineClamp > 0;
                    const noWrap = cs.whiteSpace === 'nowrap' || cs.whiteSpace === 'pre';
                    const bindAttr = el.getAttribute('data-saki-bind') || '';
                    const widgetAttr = el.getAttribute('data-saki-widget') || '';
                    const isMultilineDynamicBind = widgetAttr === 'typewriter'
                        || bindAttr === 'dialogue.text'
                        || bindAttr === 'dialogue.rich_text'
                        || bindAttr === 'custom.typewriter_preview';
                    // 仅对显式垂直居中容器、定高/禁换行单行盒或非定宽行内标签启用 vCenter；
                    // 未定高且允许换行的块级段落（含对白/打字机正文）不得因单行占位高度误判为单行居中禁换行。
                    const vCenter = !isMultilineDynamicBind && (
                        tagLow === 'button'
                        || cs.alignItems === 'center'
                        || cs.alignContent === 'center'
                        || (cs.display.includes('grid') && cs.placeItems.includes('center'))
                        || ((heightFixed || noWrap) && innerH > 0 && Math.abs(lh - innerH) <= 3.0)
                        || (!widthFixed && el.children.length === 0 && ['span', 'a', 'label', 'strong', 'small'].includes(tagLow) && innerH <= lh * 1.6)
                    );
                    let siblingFlowCount = 0;
                    let isLastFlowChild = false;
                    if (parentEl && !outOfFlow) {{
                        let lastFlow = null;
                        for (const sib of parentEl.children) {{
                            const scs = getComputedStyle(sib);
                            if (scs.display === 'none' || scs.position === 'absolute' || scs.position === 'fixed') continue;
                            siblingFlowCount++;
                            lastFlow = sib;
                        }}
                        isLastFlowChild = lastFlow === el;
                    }}
                    const rightAnchored = outOfFlow
                        ? (hasAuthR && !hasAuthL)
                        : (
                            cs.textAlign === 'right' || cs.textAlign === 'end'
                            || (authML === 'auto' && authMR !== 'auto')
                            || (parentIsRowFlex && (
                                parentCs.justifyContent === 'flex-end'
                                || parentCs.justifyContent === 'end'
                                || (parentCs.justifyContent === 'space-between' && siblingFlowCount >= 2 && isLastFlowChild)
                            ))
                            || (parentIsColFlex && (
                                cs.alignSelf === 'flex-end' || cs.alignSelf === 'end'
                                || ((cs.alignSelf === 'auto' || !cs.alignSelf) && (parentCs.alignItems === 'flex-end' || parentCs.alignItems === 'end'))
                            ))
                        );
                    const hasCenterTransform = cs.transform && cs.transform !== 'none' && authL === '50%';
                    const centerAnchored = !rightAnchored && (
                        (authML === 'auto' && authMR === 'auto')
                        || (outOfFlow && hasCenterTransform)
                        || (parentIsRowFlex && parentCs.justifyContent === 'center' && siblingFlowCount === 1)
                        || (parentIsColFlex && (
                            cs.alignSelf === 'center'
                            || ((cs.alignSelf === 'auto' || !cs.alignSelf) && parentCs.alignItems === 'center')
                        ))
                        || (!parentIsRowFlex && !outOfFlow && cs.textAlign === 'center')
                    );
                    return {{
                        id: nid,
                        tag: tagLow,
                        classes: Array.from(el.classList).filter(c => c !== '__bake_active'),
                        rect: [rect.left, rect.top, rect.width, rect.height],
                        static_text: directText.length ? directText : null,
                        image_src: imgSrc,
                        bake_mode: el.getAttribute('data-saki-bake'),
                        slice9: el.getAttribute('data-saki-slice9'),
                        css_filter: cs.filter || 'none',
                        css_clip_path: cs.clipPath || 'none',
                        css_mask_image: (cs.maskImage && cs.maskImage !== 'none') ? cs.maskImage : (cs.webkitMaskImage || 'none'),
                        css_mix_blend: cs.mixBlendMode || 'normal',
                        css_transform: cs.transform || 'none',
                        css_box_shadow: cs.boxShadow || 'none',
                        css_object_fit: cs.objectFit || 'fill',
                        img_natural_w: el.tagName === 'IMG' ? (el.naturalWidth || 0) : 0,
                        img_natural_h: el.tagName === 'IMG' ? (el.naturalHeight || 0) : 0,
                        binding: {{
                            bind: el.getAttribute('data-saki-bind'),
                            visible: el.getAttribute('data-saki-visible'),
                            selected: el.getAttribute('data-saki-selected'),
                            action: el.getAttribute('data-saki-action'),
                            widget: el.getAttribute('data-saki-widget'),
                            model: el.getAttribute('data-saki-model'),
                            for_source: el.getAttribute('data-saki-for'),
                            custom_hook: el.getAttribute('data-saki-custom'),
                            part: el.getAttribute('data-saki-part'),
                            anim: el.getAttribute('data-saki-anim'),
                            particles: el.getAttribute('data-saki-particles'),
                            backdrop_blur: el.getAttribute('data-saki-backdrop') === 'blur' || (cs.backdropFilter && cs.backdropFilter !== 'none'),
                            placeholder: el.getAttribute('placeholder'),
                        }},
                        style: {{
                            background: cs.backgroundColor,
                            border_color: uniformBorder ? cs.borderTopColor : 'rgba(0,0,0,0)',
                            border_width: uniformBorder ? bt : 0,
                            border_top_color: uniformBorder ? 'rgba(0,0,0,0)' : cs.borderTopColor,
                            border_top_width: uniformBorder ? 0 : bt,
                            border_right_color: uniformBorder ? 'rgba(0,0,0,0)' : cs.borderRightColor,
                            border_right_width: uniformBorder ? 0 : br,
                            border_bottom_color: uniformBorder ? 'rgba(0,0,0,0)' : cs.borderBottomColor,
                            border_bottom_width: uniformBorder ? 0 : bb,
                            border_left_color: uniformBorder ? 'rgba(0,0,0,0)' : cs.borderLeftColor,
                            border_left_width: uniformBorder ? 0 : bl,
                            border_radius: parseFloat(cs.borderTopLeftRadius) || 0,
                            color: cs.color,
                            font_family: cs.fontFamily,
                            font_size: parseFloat(cs.fontSize) || 16,
                            font_weight: parseInt(cs.fontWeight) || 400,
                            line_height: lh,
                            letter_spacing: parseFloat(cs.letterSpacing) || 0,
                            text_align: cs.textAlign || 'left',
                            opacity: parseFloat(cs.opacity) ?? 1,
                            padding: [
                                padT,
                                parseFloat(cs.paddingRight) || 0,
                                padB,
                                parseFloat(cs.paddingLeft) || 0
                            ],
                            z_index: parseInt(cs.zIndex) || 0,
                            overflow_scroll: cs.overflowY === 'auto' || cs.overflowY === 'scroll',
                            overflow_hidden: !(cs.overflowY === 'auto' || cs.overflowY === 'scroll') && (cs.overflowY === 'hidden' || cs.overflowY === 'clip' || cs.overflowX === 'hidden' || cs.overflowX === 'clip'),
                            pointer_events_none: cs.pointerEvents === 'none',
                            text_shadow: cs.textShadow,
                            background_image: bgImg,
                            no_wrap: noWrap,
                            v_center: vCenter,
                            text_ellipsis: textEllipsis,
                            width_auto: widthAuto,
                            width_fixed: widthFixed,
                            height_fixed: heightFixed,
                            out_of_flow: outOfFlow,
                            right_anchored: rightAnchored,
                            center_anchored: centerAnchored,
                        }},
                        children
                    }};
                }}
                const r = walk(root, null, null);
                for (const [bEl, orig] of patchedEmptyBinds) {{
                    bEl.textContent = orig;
                    bEl.removeAttribute('data-__bake-empty-bind');
                }}
                return r ? [r] : [];
            }})()"#
        );

        let tree_val = cdp.eval_json(&extract_js)?;
        let mut nodes = parse_cdp_nodes(&tree_val, state_overrides);

        // 对标注 `data-saki-bake` 的节点执行真实 2x PNG 透明背景裁剪烘焙（按内容哈希自动去重）
        bake_marked_skins(
            &mut cdp,
            &screen_id,
            &mut nodes,
            &opts.out_baked_dir,
            &mut seen_skins,
            &mut referenced_skins,
        )?;

        compiled_screens.push(CompiledScreen {
            id: screen_id,
            source_file,
            nodes,
        });
    }

    // 清理 skins/ 目录下不再被引用的冗余或过期 PNG
    let skins_dir = opts.out_baked_dir.join("skins");
    if let Ok(rd) = fs::read_dir(&skins_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("png") {
                if let Some(fname) = p.file_name().and_then(|f| f.to_str()) {
                    let rel = format!("skins/{fname}");
                    if !referenced_skins.contains(&rel) {
                        let _ = fs::remove_file(&p);
                    }
                }
            }
        }
    }

    Ok(compiled_screens)
}

fn fnv1a_bytes(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn write_dedup_skin_png(
    out_baked_dir: &Path,
    rel_png: String,
    bytes: &[u8],
    seen_skins: &mut HashMap<(u64, usize), String>,
    referenced_skins: &mut std::collections::HashSet<String>,
) -> String {
    let sig = (fnv1a_bytes(bytes), bytes.len());
    if let Some(existing_rel) = seen_skins.get(&sig) {
        if fs::read(out_baked_dir.join(existing_rel))
            .map(|ex| ex.as_slice() == bytes)
            .unwrap_or(false)
        {
            referenced_skins.insert(existing_rel.clone());
            return existing_rel.clone();
        }
    }
    let out_path = out_baked_dir.join(&rel_png);
    let _ = fs::write(&out_path, bytes);
    seen_skins.insert(sig, rel_png.clone());
    referenced_skins.insert(rel_png.clone());
    rel_png
}

fn capture_skin_state_png(
    cdp: &mut CdpClient,
    bake_key_json: &str,
    rect: [f32; 4],
    hover_state: bool,
) -> Option<Vec<u8>> {
    let [x, y, w, h] = rect;
    let hover_js = if hover_state { "true" } else { "false" };
    let _ = cdp.eval_json(&format!(
        r#"(async () => {{
            document.body.style.visibility = 'hidden';
            const activeRoot = document.querySelector('[data-saki-screen].__bake_active');
            const key = {bake_key_json};
            const target = activeRoot
                ? (activeRoot.getAttribute('data-__bake-key') === key
                    ? activeRoot
                    : activeRoot.querySelector('[data-__bake-key="' + key + '"]'))
                : null;
            if (!target) return false;
            if ({hover_js}) {{
                target.classList.add('__bake_hover');
                if (target.parentElement) target.parentElement.classList.add('__bake_hover');
            }}
            target.style.visibility = 'visible';
            target.querySelectorAll('[data-saki-bind]').forEach(e => e.style.visibility = 'hidden');
            await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
            return true;
        }})()"#
    ));
    let shot = cdp.call(
        "Page.captureScreenshot",
        serde_json::json!({
            "format": "png",
            // Emulation.setDeviceMetricsOverride 已启用 deviceScaleFactor=2，此处 scale 必须为 1，
            // 否则会叠加为 4x (5120x2880) 造成 4 倍显存与首进页面解码卡顿。
            "clip": { "x": x, "y": y, "width": w, "height": h, "scale": 1 }
        }),
    );
    let _ = cdp.eval_json(&format!(
        r#"(() => {{
            document.body.style.visibility = '';
            const activeRoot = document.querySelector('[data-saki-screen].__bake_active');
            const key = {bake_key_json};
            const target = activeRoot
                ? (activeRoot.getAttribute('data-__bake-key') === key
                    ? activeRoot
                    : activeRoot.querySelector('[data-__bake-key="' + key + '"]'))
                : null;
            if (!target) return false;
            target.classList.remove('__bake_hover');
            if (target.parentElement) target.parentElement.classList.remove('__bake_hover');
            target.style.visibility = '';
            target.querySelectorAll('[data-saki-bind]').forEach(e => e.style.visibility = '');
            return true;
        }})()"#
    ));
    let val = shot.ok()?;
    let b64 = val.get("data")?.as_str()?;
    base64::engine::general_purpose::STANDARD.decode(b64).ok()
}

fn bake_marked_skins(
    cdp: &mut CdpClient,
    screen_id: &str,
    nodes: &mut [CompiledNode],
    out_baked_dir: &Path,
    seen_skins: &mut HashMap<(u64, usize), String>,
    referenced_skins: &mut std::collections::HashSet<String>,
) -> Result<()> {
    for node in nodes.iter_mut() {
        if let Some(skin) = &mut node.baked_skin {
            let [_, _, w, h] = node.rect;
            if w >= 1.0 && h >= 1.0 {
                let bake_key_json = serde_json::to_string(&format!("{}:{}", screen_id, node.id))
                    .unwrap_or_else(|_| "\"\"".into());
                let want_hover = skin.hover_png.is_some();
                if let Some(bytes) = capture_skin_state_png(cdp, &bake_key_json, node.rect, false) {
                    let rel_png = format!("skins/{}_{}_normal.png", screen_id, node.id);
                    skin.normal_png = write_dedup_skin_png(
                        out_baked_dir,
                        rel_png,
                        &bytes,
                        seen_skins,
                        referenced_skins,
                    );
                }
                if want_hover {
                    if let Some(hbytes) =
                        capture_skin_state_png(cdp, &bake_key_json, node.rect, true)
                    {
                        let rel_hover = format!("skins/{}_{}_hover.png", screen_id, node.id);
                        let stored = write_dedup_skin_png(
                            out_baked_dir,
                            rel_hover,
                            &hbytes,
                            seen_skins,
                            referenced_skins,
                        );
                        if stored != skin.normal_png {
                            skin.hover_png = Some(stored);
                        } else {
                            skin.hover_png = None;
                        }
                    } else {
                        skin.hover_png = None;
                    }
                }
            }
        }
        bake_marked_skins(
            cdp,
            screen_id,
            &mut node.children,
            out_baked_dir,
            seen_skins,
            referenced_skins,
        )?;
    }
    Ok(())
}

fn parse_cdp_nodes(
    val: &Value,
    state_overrides: &HashMap<String, CssStateOverride>,
) -> Vec<CompiledNode> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| parse_cdp_node(v, state_overrides))
        .collect()
}

fn parse_cdp_node(
    v: &Value,
    state_overrides: &HashMap<String, CssStateOverride>,
) -> Option<CompiledNode> {
    let id = v.get("id")?.as_str()?.to_string();
    let tag = v.get("tag")?.as_str()?.to_string();
    let classes: Vec<String> = v
        .get("classes")
        .and_then(|c| c.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let rect_arr = v.get("rect")?.as_array()?;
    let rect = [
        rect_arr.first().and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
        rect_arr.get(1).and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
        rect_arr.get(2).and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
        rect_arr.get(3).and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
    ];

    let sv = v.get("style").unwrap_or(&Value::Null);
    let mut style = NodeVisualStyle {
        background: sv
            .get("background")
            .and_then(|x| x.as_str())
            .and_then(parse_css_color)
            .unwrap_or([0.0; 4]),
        border_color: sv
            .get("border_color")
            .and_then(|x| x.as_str())
            .and_then(parse_css_color)
            .unwrap_or([0.0; 4]),
        border_width: sv.get("border_width").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
        border_top_color: sv
            .get("border_top_color")
            .and_then(|x| x.as_str())
            .and_then(parse_css_color)
            .unwrap_or([0.0; 4]),
        border_top_width: sv
            .get("border_top_width")
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0) as f32,
        border_right_color: sv
            .get("border_right_color")
            .and_then(|x| x.as_str())
            .and_then(parse_css_color)
            .unwrap_or([0.0; 4]),
        border_right_width: sv
            .get("border_right_width")
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0) as f32,
        border_bottom_color: sv
            .get("border_bottom_color")
            .and_then(|x| x.as_str())
            .and_then(parse_css_color)
            .unwrap_or([0.0; 4]),
        border_bottom_width: sv
            .get("border_bottom_width")
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0) as f32,
        border_left_color: sv
            .get("border_left_color")
            .and_then(|x| x.as_str())
            .and_then(parse_css_color)
            .unwrap_or([0.0; 4]),
        border_left_width: sv
            .get("border_left_width")
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0) as f32,
        border_radius: sv
            .get("border_radius")
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0) as f32,
        color: sv
            .get("color")
            .and_then(|x| x.as_str())
            .and_then(parse_css_color)
            .unwrap_or([0.95, 0.95, 0.97, 1.0]),
        font_family: sv
            .get("font_family")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        font_size: sv.get("font_size").and_then(|x| x.as_f64()).unwrap_or(16.0) as f32,
        font_weight: sv.get("font_weight").and_then(|x| x.as_u64()).unwrap_or(400) as u16,
        line_height: sv.get("line_height").and_then(|x| x.as_f64()).unwrap_or(24.0) as f32,
        letter_spacing: sv
            .get("letter_spacing")
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0) as f32,
        text_align: sv
            .get("text_align")
            .and_then(|x| x.as_str())
            .unwrap_or("left")
            .to_string(),
        opacity: sv.get("opacity").and_then(|x| x.as_f64()).unwrap_or(1.0) as f32,
        padding: sv
            .get("padding")
            .and_then(|a| a.as_array())
            .map(|a| {
                [
                    a.first().and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
                    a.get(1).and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
                    a.get(2).and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
                    a.get(3).and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
                ]
            })
            .unwrap_or([0.0; 4]),
        z_index: sv.get("z_index").and_then(|x| x.as_i64()).unwrap_or(0) as i32,
        overflow_scroll: sv
            .get("overflow_scroll")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        overflow_hidden: sv
            .get("overflow_hidden")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        pointer_events_none: sv
            .get("pointer_events_none")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        text_glow: sv
            .get("text_shadow")
            .and_then(|x| x.as_str())
            .filter(|s| *s != "none")
            .and_then(extract_color_from_shorthand),
        background_image: sv
            .get("background_image")
            .and_then(|x| x.as_str())
            .map(strip_localhost_prefix),
        no_wrap: sv.get("no_wrap").and_then(|x| x.as_bool()).unwrap_or(false),
        v_center: sv.get("v_center").and_then(|x| x.as_bool()).unwrap_or(false),
        text_ellipsis: sv
            .get("text_ellipsis")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        width_auto: sv
            .get("width_auto")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        width_fixed: sv
            .get("width_fixed")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        height_fixed: sv
            .get("height_fixed")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        out_of_flow: sv
            .get("out_of_flow")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        right_anchored: sv
            .get("right_anchored")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        center_anchored: sv
            .get("center_anchored")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        ..Default::default()
    };

    for cls in &classes {
        if let Some(ov) = state_overrides.get(cls) {
            if style.hover_background.is_none() {
                style.hover_background = ov.hover_bg;
            }
            if style.hover_color.is_none() {
                style.hover_color = ov.hover_color;
            }
            if style.hover_border_color.is_none() {
                style.hover_border_color = ov.hover_border;
            }
            if style.hover_text_glow.is_none() {
                style.hover_text_glow = ov.hover_text_glow;
            }
            if style.hover_glow.is_none() {
                style.hover_glow = ov.hover_glow;
            }
            if style.hover_translate == [0.0, 0.0] && ov.hover_translate != [0.0, 0.0] {
                style.hover_translate = ov.hover_translate;
            }
            if style.hover_underline.is_none() {
                style.hover_underline = ov.hover_underline;
            }
            if style.active_background.is_none() {
                style.active_background = ov.active_bg;
            }
            if style.active_color.is_none() {
                style.active_color = ov.active_color;
            }
            if style.active_border_color.is_none() {
                style.active_border_color = ov.active_border;
            }
            if style.active_border_width.is_none() {
                style.active_border_width = ov.active_border_width;
            }
            if style.active_border_bottom_color.is_none() {
                style.active_border_bottom_color = ov.active_border_bottom_color;
            }
            if style.active_border_bottom_width.is_none() {
                style.active_border_bottom_width = ov.active_border_bottom_width;
            }
            if style.active_opacity.is_none() {
                style.active_opacity = ov.active_opacity;
            }
            if style.active_text_glow.is_none() {
                style.active_text_glow = ov.active_text_glow;
            }
            if style.active_glow.is_none() {
                style.active_glow = ov.active_glow;
            }
            if style.accent_bar_left.is_none() {
                style.accent_bar_left = ov.accent_bar_left;
            }
        }
    }

    let bv = v.get("binding").unwrap_or(&Value::Null);
    let get_s = |k: &str| bv.get(k).and_then(|x| x.as_str()).map(str::to_string);
    let binding = NodeBinding {
        bind: get_s("bind"),
        visible: get_s("visible"),
        selected: get_s("selected"),
        action: get_s("action"),
        widget: get_s("widget"),
        model: get_s("model"),
        for_source: get_s("for_source"),
        custom_hook: get_s("custom_hook"),
        part: get_s("part"),
        anim: get_s("anim"),
        particles: get_s("particles"),
        backdrop_blur: bv
            .get("backdrop_blur")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        placeholder: get_s("placeholder"),
    };

    let raw_image_src = v.get("image_src").and_then(|x| x.as_str());
    let image_src = raw_image_src.map(strip_localhost_prefix);

    let bake_mode = v.get("bake_mode").and_then(|x| x.as_str());
    let skip_img_bake = should_skip_redundant_img_skin_bake(
        v,
        &tag,
        rect,
        raw_image_src,
        image_src.as_deref(),
        bake_mode,
        &style,
    );
    let baked_skin = if skip_img_bake {
        None
    } else {
        bake_mode.map(|mode| {
            let slice9 = v
                .get("slice9")
                .and_then(|x| x.as_str())
                .and_then(parse_slice9);
            BakedSkinSpec {
                normal_png: String::new(),
                hover_png: if mode == "states" {
                    Some(String::new())
                } else {
                    None
                },
                active_png: None,
                mask_png: None,
                slice9,
            }
        })
    };

    let mut children = v
        .get("children")
        .map(|c| parse_cdp_nodes(c, state_overrides))
        .unwrap_or_default();
    if baked_skin.is_some() {
        // 烘焙皮肤内部的纯装饰子节点（如 clip-path 纸层、svg 图标、choice-rule 菱形 span）
        // 已完整烘焙进父级 PNG，运行时不再重复绘制为普通矩形。
        children.retain(node_has_runtime_content);
    }

    Some(CompiledNode {
        id,
        tag,
        classes,
        rect,
        style,
        static_text: v
            .get("static_text")
            .and_then(|x| x.as_str())
            .map(str::to_string),
        image_src,
        baked_skin,
        binding,
        children,
    })
}

fn should_skip_redundant_img_skin_bake(
    v: &Value,
    tag: &str,
    rect: [f32; 4],
    raw_image_src: Option<&str>,
    image_src: Option<&str>,
    bake_mode: Option<&str>,
    style: &NodeVisualStyle,
) -> bool {
    if !tag.eq_ignore_ascii_case("img") || bake_mode != Some("skin") {
        return false;
    }
    let (Some(raw_src), Some(norm_src)) = (raw_image_src, image_src) else {
        return false;
    };
    let raw_trim = raw_src.trim();
    let norm_trim = norm_src.trim();
    if raw_trim.is_empty() || norm_trim.is_empty() {
        return false;
    }
    let is_remote_or_data = |s: &str| {
        let low = s.to_ascii_lowercase();
        low.starts_with("data:") || low.starts_with("http://") || low.starts_with("https://")
    };
    if is_remote_or_data(raw_trim) || is_remote_or_data(norm_trim) {
        return false;
    }
    if v.get("slice9")
        .and_then(|x| x.as_str())
        .and_then(parse_slice9)
        .is_some()
    {
        return false;
    }

    // 1. 无任何 CSS 视觉特效
    let is_effect_absent = |key: &str, default_val: &str| -> bool {
        v.get(key)
            .and_then(|x| x.as_str())
            .map(|s| s.trim().eq_ignore_ascii_case(default_val))
            .unwrap_or(true)
    };
    if !is_effect_absent("css_filter", "none")
        || !is_effect_absent("css_clip_path", "none")
        || !is_effect_absent("css_mask_image", "none")
        || !is_effect_absent("css_mix_blend", "normal")
        || !is_effect_absent("css_transform", "none")
        || !is_effect_absent("css_box_shadow", "none")
    {
        return false;
    }

    // 2. 无独立四边不同边框（统一边框或无边框原生已支持）
    if style.border_top_width != 0.0
        || style.border_right_width != 0.0
        || style.border_bottom_width != 0.0
        || style.border_left_width != 0.0
    {
        return false;
    }

    // 3. 非交互态变皮节点
    if style.hover_background.is_some()
        || style.active_background.is_some()
        || style.hover_border_color.is_some()
        || style.active_border_color.is_some()
        || style.active_border_width.is_some()
        || style.active_border_bottom_width.is_some()
        || style.active_border_bottom_color.is_some()
        || style.hover_glow.is_some()
        || style.active_glow.is_some()
        || style.hover_underline.is_some()
    {
        return false;
    }

    // 4. object_fit 兼容原生绘制：fill / cover，或自然宽高比与 rect 宽高比误差 < 2%
    let object_fit = v
        .get("css_object_fit")
        .and_then(|x| x.as_str())
        .unwrap_or("fill")
        .trim()
        .to_ascii_lowercase();
    if object_fit == "fill" || object_fit == "cover" {
        return true;
    }
    let nat_w = v.get("img_natural_w").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let nat_h = v.get("img_natural_h").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let rect_w = rect[2] as f64;
    let rect_h = rect[3] as f64;
    if nat_w > 0.0 && nat_h > 0.0 && rect_w > 0.0 && rect_h > 0.0 {
        let nat_ratio = nat_w / nat_h;
        let rect_ratio = rect_w / rect_h;
        let rel_err = (nat_ratio - rect_ratio).abs() / rect_ratio;
        return rel_err < 0.02;
    }
    false
}

fn node_has_runtime_content(node: &CompiledNode) -> bool {
    let b = &node.binding;
    let has_binding = b.bind.is_some()
        || b.visible.is_some()
        || b.selected.is_some()
        || b.action.is_some()
        || b.widget.is_some()
        || b.model.is_some()
        || b.for_source.is_some()
        || b.custom_hook.is_some()
        || b.part.is_some()
        || b.anim.is_some()
        || b.particles.is_some()
        || b.backdrop_blur;
    has_binding
        || node.baked_skin.is_some()
        || node.static_text.as_deref().is_some_and(|s| !s.is_empty())
        || node.image_src.is_some()
        || node.children.iter().any(node_has_runtime_content)
}

fn static_fallback_compile(
    ui_src_dir: &Path,
    html_files: &[String],
    _combined_css: &str,
    _state_overrides: &HashMap<String, CssStateOverride>,
) -> Vec<CompiledScreen> {
    let mut screens = Vec::new();
    for rel in html_files {
        let src = fs::read_to_string(ui_src_dir.join(rel)).unwrap_or_default();
        let doc = scraper::Html::parse_document(&src);
        let sel = scraper::Selector::parse("[data-saki-screen]").unwrap();
        for el in doc.select(&sel) {
            let sid = el
                .value()
                .attr("data-saki-screen")
                .unwrap_or("main_menu")
                .to_string();
            let mut counter = 0usize;
            let root = build_static_node(el, &mut counter, [0.0, 0.0, 1280.0, 720.0]);
            screens.push(CompiledScreen {
                id: sid,
                source_file: rel.clone(),
                nodes: vec![root],
            });
        }
    }
    screens
}

fn build_static_node(
    el: scraper::ElementRef<'_>,
    counter: &mut usize,
    rect: [f32; 4],
) -> CompiledNode {
    *counter += 1;
    let val = el.value();
    let id = val
        .attr("id")
        .map(str::to_string)
        .unwrap_or_else(|| format!("n_{counter}"));
    let direct_text: String = el
        .children()
        .filter_map(|c| c.value().as_text().map(|t| t.text.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    let binding = NodeBinding {
        bind: val.attr("data-saki-bind").map(str::to_string),
        visible: val.attr("data-saki-visible").map(str::to_string),
        selected: val.attr("data-saki-selected").map(str::to_string),
        action: val.attr("data-saki-action").map(str::to_string),
        widget: val.attr("data-saki-widget").map(str::to_string),
        model: val.attr("data-saki-model").map(str::to_string),
        for_source: val.attr("data-saki-for").map(str::to_string),
        custom_hook: val.attr("data-saki-custom").map(str::to_string),
        part: val.attr("data-saki-part").map(str::to_string),
        anim: val.attr("data-saki-anim").map(str::to_string),
        particles: val.attr("data-saki-particles").map(str::to_string),
        backdrop_blur: val.attr("data-saki-backdrop") == Some("blur"),
        placeholder: val.attr("placeholder").map(str::to_string),
    };
    let mut children = Vec::new();
    let mut cy = rect[1] + 16.0;
    for ch in el.children().filter_map(scraper::ElementRef::wrap) {
        children.push(build_static_node(ch, counter, [rect[0] + 16.0, cy, (rect[2] - 32.0).max(40.0), 40.0]));
        cy += 48.0;
    }
    CompiledNode {
        id,
        tag: val.name().to_string(),
        classes: val.classes().map(str::to_string).collect(),
        rect,
        style: NodeVisualStyle::default(),
        static_text: if direct_text.is_empty() {
            None
        } else {
            Some(direct_text)
        },
        image_src: val.attr("src").map(str::to_string),
        baked_skin: None,
        binding,
        children,
    }
}

fn extract_body_fragment(raw: &str) -> String {
    if let Some(start) = raw.find("<body") {
        if let Some(gt) = raw[start..].find('>') {
            let after = &raw[start + gt + 1..];
            if let Some(end) = after.rfind("</body>") {
                return after[..end].to_string();
            }
            return after.to_string();
        }
    }
    raw.to_string()
}

fn strip_localhost_prefix(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if let Some(idx) = lower.find("/ui/") {
        return raw[idx + 4..].to_string();
    }
    if let Some(idx) = lower.find("/assets/") {
        return raw[idx + 8..].to_string();
    }
    raw.trim_start_matches('/').to_string()
}

fn parse_slice9(raw: &str) -> Option<[f32; 4]> {
    let nums: Vec<f32> = raw
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter_map(|s| s.trim().trim_end_matches("px").parse::<f32>().ok())
        .collect();
    match nums.len() {
        1 => Some([nums[0]; 4]),
        2 => Some([nums[0], nums[1], nums[0], nums[1]]),
        4 => Some([nums[0], nums[1], nums[2], nums[3]]),
        _ => None,
    }
}

pub fn parse_css_color(raw: &str) -> Option<[f32; 4]> {
    let s = raw.trim().to_ascii_lowercase();
    if s == "transparent" || s == "none" {
        return Some([0.0, 0.0, 0.0, 0.0]);
    }
    if let Some(hex) = s.strip_prefix('#') {
        return match hex.len() {
            3 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                Some([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0])
            }
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0])
            }
            8 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
                Some([
                    r as f32 / 255.0,
                    g as f32 / 255.0,
                    b as f32 / 255.0,
                    a as f32 / 255.0,
                ])
            }
            _ => None,
        };
    }
    if let Some(inner) = s
        .strip_prefix("rgba(")
        .or_else(|| s.strip_prefix("rgb("))
        .and_then(|x| x.strip_suffix(')'))
    {
        let parts: Vec<f32> = inner
            .split(|c: char| c == ',' || c == '/')
            .filter_map(|p| p.trim().parse::<f32>().ok())
            .collect();
        if parts.len() >= 3 {
            let a = parts.get(3).copied().unwrap_or(1.0);
            return Some([parts[0] / 255.0, parts[1] / 255.0, parts[2] / 255.0, a]);
        }
    }
    None
}

fn extract_glow_color_from_shadow(s: &str) -> Option<[f32; 4]> {
    // 跳过 inset 阴影，优先挑选带有高亮色/辉光的外发光层（避免被暗黑投影 rgba(0,0,0,...) 抢占）
    let mut best: Option<([f32; 4], f32)> = None;
    let mut start = 0usize;
    let mut depth = 0i32;
    let bytes = s.as_bytes();
    let mut parts = Vec::new();
    for i in 0..bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            b',' if depth == 0 => {
                parts.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < s.len() {
        parts.push(s[start..].trim());
    }
    for part in parts {
        if part.to_ascii_lowercase().starts_with("inset") {
            continue;
        }
        if let Some(c) = extract_color_from_shorthand(part) {
            let luma = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
            let score = luma * c[3];
            if best.map(|(_, bs)| score > bs).unwrap_or(true) {
                best = Some((c, score));
            }
        }
    }
    best.map(|(c, _)| c).or_else(|| extract_color_from_shorthand(s))
}

fn find_balanced_fn<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let bytes = s.as_bytes();
    let p_bytes = prefix.as_bytes();
    if bytes.len() < p_bytes.len() {
        return None;
    }
    let mut i = 0usize;
    while i + p_bytes.len() <= bytes.len() {
        if bytes[i..i + p_bytes.len()].eq_ignore_ascii_case(p_bytes) {
            let prev_ok = i == 0
                || !matches!(
                    bytes[i - 1],
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-'
                );
            if prev_ok {
                let open_paren = i + p_bytes.len() - 1;
                let mut depth = 0i32;
                for j in open_paren..bytes.len() {
                    match bytes[j] {
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                return Some(&s[i..=j]);
                            }
                        }
                        _ => {}
                    }
                }
                return None;
            }
        }
        i += 1;
    }
    None
}

fn extract_color_from_shorthand(s: &str) -> Option<[f32; 4]> {
    if let Some(call) = find_balanced_fn(s, "rgba(") {
        if let Some(c) = parse_css_color(call) {
            return Some(c);
        }
    }
    if let Some(call) = find_balanced_fn(s, "rgb(") {
        if let Some(c) = parse_css_color(call) {
            return Some(c);
        }
    }
    for tok in s.split_whitespace() {
        let t = tok.trim_end_matches(|c| c == ',' || c == ';');
        if t.starts_with('#') {
            if let Some(c) = parse_css_color(t) {
                return Some(c);
            }
        }
    }
    None
}

pub fn guess_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_color_approx(actual: Option<[f32; 4]>, expected: [f32; 4]) {
        let c = actual.expect("expected Some(color), got None");
        for i in 0..4 {
            assert!(
                (c[i] - expected[i]).abs() < 1e-3,
                "channel {i}: actual={}, expected={}",
                c[i],
                expected[i]
            );
        }
    }

    #[test]
    fn css_vars_expand_and_parse_selected_tab_styles() {
        let css = r#"
            :root {
                --p-rgb: 138, 100, 83;
                --on: #584841;
            }
            .saki-dark {
                --p-rgb: 89, 119, 132;
                --on: #E3E7E8;
            }
            .st-tab[data-saki-selected="true"] {
                background: rgba(var(--p-rgb), 0.15);
                border: 2px solid rgba(var(--p-rgb), 0.6);
                color: var(--on);
            }
        "#;

        let overrides = parse_css_state_overrides(css);
        let tab = overrides
            .get("st-tab")
            .expect("st-tab override should exist");

        assert_color_approx(
            tab.active_bg,
            [138.0 / 255.0, 100.0 / 255.0, 83.0 / 255.0, 0.15],
        );
        assert_color_approx(
            tab.active_border,
            [138.0 / 255.0, 100.0 / 255.0, 83.0 / 255.0, 0.6],
        );
        assert_eq!(tab.active_border_width, Some(2.0));
        assert_color_approx(
            tab.active_color,
            [0x58 as f32 / 255.0, 0x48 as f32 / 255.0, 0x41 as f32 / 255.0, 1.0],
        );

        // 同时验证 parse_cdp_node 组装 NodeVisualStyle 时正确写入所有 active_* 字段
        let raw_node = serde_json::json!({
            "id": "tab_general",
            "tag": "button",
            "classes": ["st-tab"],
            "rect": [0.0, 0.0, 120.0, 40.0],
            "style": {},
            "binding": {},
            "children": []
        });
        let node = parse_cdp_node(&raw_node, &overrides).expect("node parsed");
        assert_color_approx(
            node.style.active_background,
            [138.0 / 255.0, 100.0 / 255.0, 83.0 / 255.0, 0.15],
        );
        assert_color_approx(
            node.style.active_border_color,
            [138.0 / 255.0, 100.0 / 255.0, 83.0 / 255.0, 0.6],
        );
        assert_eq!(node.style.active_border_width, Some(2.0));
        assert_color_approx(
            node.style.active_color,
            [0x58 as f32 / 255.0, 0x48 as f32 / 255.0, 0x41 as f32 / 255.0, 1.0],
        );
    }

    #[test]
    fn active_opacity_and_locked_state_parsed() {
        let css = r#"
            .sl-card-content[data-saki-selected="true"] {
                opacity: 0.6;
            }
            .sq-icon-btn.is-locked {
                opacity: 0.5;
                border-width: 1.5px;
            }
        "#;

        let overrides = parse_css_state_overrides(css);
        let card = overrides
            .get("sl-card-content")
            .expect("sl-card-content override should exist");
        assert_eq!(card.active_opacity, Some(0.6));

        let locked_btn = overrides
            .get("sq-icon-btn")
            .expect("sq-icon-btn override should exist");
        assert_eq!(locked_btn.active_opacity, Some(0.5));
        assert_eq!(locked_btn.active_border_width, Some(1.5));

        let raw_node = serde_json::json!({
            "id": "card_1",
            "tag": "div",
            "classes": ["sl-card-content"],
            "rect": [0.0, 0.0, 200.0, 120.0],
            "style": {},
            "binding": {},
            "children": []
        });
        let node = parse_cdp_node(&raw_node, &overrides).expect("node parsed");
        assert_eq!(node.style.active_opacity, Some(0.6));
    }

    #[test]
    fn descendant_hover_selector_does_not_pollute_ancestor() {
        let css = r#"
            .g-slider:hover .g-slider-thumb {
                box-shadow: 0 2px 6px rgba(0,0,0,0.3);
            }
            .g-slider:hover > .g-slider-track {
                border-color: #ff0000;
            }
            .qm-item:hover .qm-tooltip {
                background: rgba(10, 20, 30, 0.9);
                color: #ffffff;
            }
        "#;

        let overrides = parse_css_state_overrides(css);
        assert!(
            overrides
                .get("g-slider")
                .and_then(|o| o.hover_glow)
                .is_none(),
            "g-slider must not inherit hover_glow from .g-slider:hover .g-slider-thumb"
        );
        assert!(
            overrides
                .get("g-slider")
                .and_then(|o| o.hover_border)
                .is_none(),
            "g-slider must not inherit hover_border from .g-slider:hover > .g-slider-track"
        );
        assert!(
            overrides
                .get("qm-item")
                .and_then(|o| o.hover_bg)
                .is_none(),
            "qm-item must not inherit hover_bg from .qm-item:hover .qm-tooltip"
        );
    }

    #[test]
    fn expand_css_vars_supports_nested_fallback_and_cycle_guard() {
        let mut vars = HashMap::new();
        vars.insert("--a".into(), "var(--b)".into());
        vars.insert("--b".into(), "138, 100, 83".into());
        vars.insert("--loop-1".into(), "var(--loop-2)".into());
        vars.insert("--loop-2".into(), "var(--loop-1)".into());

        assert_eq!(
            expand_css_vars("rgba(var(--a), var(--missing, 0.25))", &vars),
            "rgba(138, 100, 83, 0.25)"
        );
        assert_eq!(
            expand_css_vars("rgba(var(--missing, var(--b)), 0.5)", &vars),
            "rgba(138, 100, 83, 0.5)"
        );
        // 环引用不死循环，最多递归 6 层安全返回
        let looped = expand_css_vars("var(--loop-1)", &vars);
        assert!(looped.starts_with("var(--loop-"));
    }

    #[test]
    fn partial_side_borders_and_active_bottom_border_preserve_per_side_edges() {
        let css = r#"
            .wb-utab.active {
                color: #ffffff;
                border-bottom: 2px solid #3794ff;
            }
        "#;
        let overrides = parse_css_state_overrides(css);
        let ov = overrides.get("wb-utab").expect("wb-utab override");
        assert!(
            ov.active_border.is_none(),
            "border-bottom must not pollute all-4-sides active_border"
        );
        assert_eq!(ov.active_border_bottom_width, Some(2.0));
        let expected_blue = parse_css_color("#3794ff").unwrap();
        assert_eq!(ov.active_border_bottom_color, Some(expected_blue));

        let cdp_json = serde_json::json!({
            "id": "tab_ui",
            "tag": "button",
            "classes": ["wb-utab"],
            "rect": [10.0, 20.0, 120.0, 32.0],
            "binding": {},
            "style": {
                "background": "rgba(0, 0, 0, 0)",
                "border_color": "rgba(0, 0, 0, 0)",
                "border_width": 0.0,
                "border_top_color": "rgb(43, 43, 43)",
                "border_top_width": 1.0,
                "border_right_color": "rgb(60, 60, 60)",
                "border_right_width": 1.0,
                "border_bottom_color": "rgba(0, 0, 0, 0)",
                "border_bottom_width": 0.0,
                "border_left_color": "rgba(0, 0, 0, 0)",
                "border_left_width": 0.0,
                "border_radius": 0.0,
                "color": "rgb(200, 200, 200)"
            },
            "children": []
        });
        let node = parse_cdp_node(&cdp_json, &overrides).expect("parse_cdp_node");
        assert_eq!(node.style.border_width, 0.0);
        assert_eq!(node.style.border_top_width, 1.0);
        assert_eq!(node.style.border_right_width, 1.0);
        assert_eq!(node.style.border_left_width, 0.0);
        assert_eq!(node.style.active_border_bottom_width, Some(2.0));
        assert_eq!(node.style.active_border_bottom_color, Some(expected_blue));
    }

    #[test]
    fn plain_img_skips_redundant_skin_bake_while_filtered_img_keeps_bake() {
        let overrides = HashMap::new();

        // 1. 模拟 .mm-title-dark：纯无特效本地 <img>，object-fit: contain 且自然宽高比与 rect 一致 -> 跳过烘焙
        let dark_title = serde_json::json!({
            "id": "mm_title_dark",
            "tag": "img",
            "classes": ["mm-title-img", "mm-title-dark"],
            "rect": [64.0, 386.67, 666.67, 333.33],
            "image_src": "/assets/gui/title_chs.png",
            "bake_mode": "skin",
            "css_filter": "none",
            "css_clip_path": "none",
            "css_mask_image": "none",
            "css_mix_blend": "normal",
            "css_transform": "none",
            "css_box_shadow": "none",
            "css_object_fit": "contain",
            "img_natural_w": 1000,
            "img_natural_h": 500,
            "style": {},
            "binding": {},
            "children": []
        });
        let dark_node = parse_cdp_node(&dark_title, &overrides).expect("parse dark title");
        assert_eq!(dark_node.image_src.as_deref(), Some("gui/title_chs.png"));
        assert!(
            dark_node.baked_skin.is_none(),
            "无特效纯 <img>（.mm-title-dark）应跳过冗余 2x PNG 烘焙"
        );

        // 2. 模拟 .mm-title-light：带 filter: invert(1) -> 必须保留烘焙
        let light_title = serde_json::json!({
            "id": "mm_title_light",
            "tag": "img",
            "classes": ["mm-title-img", "mm-title-light"],
            "rect": [64.0, 386.67, 666.67, 333.33],
            "image_src": "/assets/gui/title_chs.png",
            "bake_mode": "skin",
            "css_filter": "invert(1)",
            "css_clip_path": "none",
            "css_mask_image": "none",
            "css_mix_blend": "normal",
            "css_transform": "none",
            "css_box_shadow": "none",
            "css_object_fit": "contain",
            "img_natural_w": 1000,
            "img_natural_h": 500,
            "style": {},
            "binding": {},
            "children": []
        });
        let light_node = parse_cdp_node(&light_title, &overrides).expect("parse light title");
        assert!(
            light_node.baked_skin.is_some(),
            "带 filter: invert(1) 的 <img>（.mm-title-light）必须保留烘焙"
        );

        // 3. 显式 force-skin 必须保留烘焙
        let forced = serde_json::json!({
            "id": "forced_img",
            "tag": "img",
            "classes": [],
            "rect": [0.0, 0.0, 200.0, 100.0],
            "image_src": "/assets/gui/title_chs.png",
            "bake_mode": "force-skin",
            "css_filter": "none",
            "css_object_fit": "fill",
            "img_natural_w": 200,
            "img_natural_h": 100,
            "style": {},
            "binding": {},
            "children": []
        });
        assert!(parse_cdp_node(&forced, &overrides).unwrap().baked_skin.is_some());

        // 4. object-fit: contain 且宽高比偏差 >= 2% 必须保留烘焙
        let mismatched_ratio = serde_json::json!({
            "id": "ratio_img",
            "tag": "img",
            "classes": [],
            "rect": [0.0, 0.0, 400.0, 400.0],
            "image_src": "/assets/gui/banner.png",
            "bake_mode": "skin",
            "css_filter": "none",
            "css_object_fit": "contain",
            "img_natural_w": 800,
            "img_natural_h": 400,
            "style": {},
            "binding": {},
            "children": []
        });
        assert!(
            parse_cdp_node(&mismatched_ratio, &overrides)
                .unwrap()
                .baked_skin
                .is_some()
        );

        // 5. object-fit: cover 且无特效的本地 <img> 应跳过烘焙
        let cover_img = serde_json::json!({
            "id": "cover_img",
            "tag": "img",
            "classes": [],
            "rect": [0.0, 0.0, 400.0, 400.0],
            "image_src": "/assets/gui/banner.png",
            "bake_mode": "skin",
            "css_filter": "none",
            "css_object_fit": "cover",
            "img_natural_w": 800,
            "img_natural_h": 400,
            "style": {},
            "binding": {},
            "children": []
        });
        assert!(
            parse_cdp_node(&cover_img, &overrides)
                .unwrap()
                .baked_skin
                .is_none()
        );

        // 6. 带 box-shadow / 独立单边边框 / data: URI 的 <img> 保留烘焙
        let shadowed = serde_json::json!({
            "id": "shadow_img",
            "tag": "img",
            "classes": [],
            "rect": [0.0, 0.0, 200.0, 100.0],
            "image_src": "/assets/gui/banner.png",
            "bake_mode": "skin",
            "css_box_shadow": "0px 4px 12px rgba(0, 0, 0, 0.5)",
            "css_object_fit": "fill",
            "style": {},
            "binding": {},
            "children": []
        });
        assert!(parse_cdp_node(&shadowed, &overrides).unwrap().baked_skin.is_some());

        let data_uri = serde_json::json!({
            "id": "data_img",
            "tag": "img",
            "classes": [],
            "rect": [0.0, 0.0, 200.0, 100.0],
            "image_src": "data:image/png;base64,AAAA",
            "bake_mode": "skin",
            "css_object_fit": "fill",
            "style": {},
            "binding": {},
            "children": []
        });
        assert!(parse_cdp_node(&data_uri, &overrides).unwrap().baked_skin.is_some());
    }

    #[test]
    fn parse_cdp_node_reads_layout_overflow_semantic_flags() {
        let overrides = HashMap::new();
        let raw = serde_json::json!({
            "id": "badge_title",
            "tag": "div",
            "classes": ["modal-title-block"],
            "rect": [360.0, 224.0, 118.0, 28.0],
            "style": {
                "text_ellipsis": true,
                "width_auto": true,
                "width_fixed": false,
                "height_fixed": true,
                "out_of_flow": true,
                "right_anchored": true,
                "center_anchored": true
            },
            "binding": {},
            "children": []
        });
        let node = parse_cdp_node(&raw, &overrides).expect("parse badge_title");
        assert!(node.style.text_ellipsis);
        assert!(node.style.width_auto);
        assert!(!node.style.width_fixed);
        assert!(node.style.height_fixed);
        assert!(node.style.out_of_flow);
        assert!(node.style.right_anchored);
        assert!(node.style.center_anchored);
    }

    #[test]
    fn strip_localhost_prefix_handles_assets_case_symmetrically() {
        assert_eq!(
            strip_localhost_prefix("http://127.0.0.1:4318/ui/skins/btn.png"),
            "skins/btn.png"
        );
        assert_eq!(
            strip_localhost_prefix("http://127.0.0.1:4318/assets/gui/title.png"),
            "gui/title.png"
        );
        assert_eq!(
            strip_localhost_prefix("http://127.0.0.1:4318/Assets/gui/Title_CHS.png"),
            "gui/Title_CHS.png"
        );
    }

    #[test]
    fn staged_bake_commit_atomically_replaces_skins_and_preserves_target_on_abort() {
        let root = std::env::temp_dir().join(format!(
            "saki_baker_atomic_stage_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let target = root.join("ui_baked");
        fs::create_dir_all(target.join("skins")).unwrap();
        fs::write(target.join("skins/old_skin.png"), b"old_png").unwrap();
        fs::write(target.join("ui_manifest.sakiui"), b"old_manifest").unwrap();
        fs::write(target.join("ui_manifest.json"), b"{}").unwrap();

        // 1. 模拟烘焙中途失败/退出：StagingBakeDir Drop 自动清理，目标目录原样保留
        {
            let staging = StagingBakeDir::create_for(&target).unwrap();
            fs::write(staging.path.join("skins/partial.png"), b"partial").unwrap();
        }
        assert!(target.join("skins/old_skin.png").is_file());
        assert_eq!(fs::read(target.join("ui_manifest.sakiui")).unwrap(), b"old_manifest");

        // 2. 模拟烘焙成功提交：原子替换 skins/ 与 ui_manifest.sakiui，并清理旧 json
        {
            let staging = StagingBakeDir::create_for(&target).unwrap();
            fs::write(staging.path.join("skins/new_skin.png"), b"new_png").unwrap();
            fs::write(staging.path.join("ui_manifest.sakiui"), b"new_manifest").unwrap();
            commit_staged_bake_dir(&staging.path, &target, true).unwrap();
        }
        assert!(!target.join("skins/old_skin.png").exists());
        assert_eq!(fs::read(target.join("skins/new_skin.png")).unwrap(), b"new_png");
        assert_eq!(fs::read(target.join("ui_manifest.sakiui")).unwrap(), b"new_manifest");
        assert!(!target.join("ui_manifest.json").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn has_missing_baked_skins_detects_missing_normal_and_hover_files() {
        let root = std::env::temp_dir().join(format!(
            "saki_baker_missing_skin_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let skins = root.join("skins");
        fs::create_dir_all(&skins).unwrap();
        fs::write(skins.join("btn_normal.png"), b"png").unwrap();

        let make_manifest = |hover: Option<&str>| UiManifest {
            version: crate::manifest::UI_MANIFEST_CURRENT_VERSION,
            canvas: [1280, 720],
            source_hash: "h".into(),
            baked_with_chrome: true,
            fonts: Vec::new(),
            screens: vec![CompiledScreen {
                id: "main_menu".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "btn".into(),
                    tag: "button".into(),
                    classes: Vec::new(),
                    rect: [0.0, 0.0, 100.0, 40.0],
                    static_text: None,
                    image_src: None,
                    baked_skin: Some(BakedSkinSpec {
                        normal_png: "skins/btn_normal.png".into(),
                        hover_png: hover.map(str::to_string),
                        active_png: None,
                        mask_png: None,
                        slice9: None,
                    }),
                    binding: NodeBinding::default(),
                    style: NodeVisualStyle::default(),
                    children: Vec::new(),
                }],
            }],
        };

        assert!(!has_missing_baked_skins(&make_manifest(None), &root));
        assert!(has_missing_baked_skins(
            &make_manifest(Some("skins/btn_hover.png")),
            &root
        ));

        fs::write(skins.join("btn_hover.png"), b"png").unwrap();
        assert!(!has_missing_baked_skins(
            &make_manifest(Some("skins/btn_hover.png")),
            &root
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chrome_bake_does_not_mark_wrappable_dialogue_or_auto_height_blocks_as_v_center() {
        if find_chrome_binary().is_none() {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "saki_baker_vcenter_wrap_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let ui_src = root.join("ui_src");
        let ui_baked = root.join("ui_baked");
        fs::create_dir_all(&ui_src).unwrap();
        fs::write(
            ui_src.join("style.css"),
            r#"
.dlg-body { position: absolute; left: 24px; top: 40px; width: 796px; height: 112px; }
.dlg-text { display: block; width: 796px; font-size: 22px; line-height: 38px; }
.modal-msg { width: 420px; font-size: 16px; line-height: 26px; }
.fixed-single { width: 140px; height: 36px; line-height: 36px; font-size: 15px; }
.action-btn { width: 120px; height: 36px; font-size: 15px; }
.inline-tag { font-size: 14px; line-height: 20px; }
"#,
        )
        .unwrap();
        fs::write(
            ui_src.join("screens.saki.html"),
            r#"<!doctype html>
<html>
<head><meta charset="utf-8"><link rel="stylesheet" href="style.css"></head>
<body>
  <section data-saki-screen="dialogue">
    <div class="dlg-body">
      <span id="dlg_text" class="dlg-text" data-saki-bind="dialogue.text" data-saki-widget="typewriter">晚风冰凉地打在身上......</span>
    </div>
    <p id="modal_msg" class="modal-msg" data-saki-bind="confirm.message">确定要执行此操作吗？</p>
    <div id="fixed_single" class="fixed-single">居中单行</div>
    <button id="action_btn" class="action-btn" data-saki-action="advance">继续</button>
    <span id="inline_tag" class="inline-tag">TAG</span>
  </section>
</body>
</html>
"#,
        )
        .unwrap();

        let manifest = bake_ui(&BakeOptions {
            ui_src_dir: ui_src,
            out_baked_dir: ui_baked,
            out_rs_path: None,
            extra_asset_roots: Vec::new(),
            use_chrome: true,
        })
        .expect("chrome bake");

        fn find_node<'a>(nodes: &'a [CompiledNode], id: &str) -> Option<&'a CompiledNode> {
            for n in nodes {
                if n.id == id {
                    return Some(n);
                }
                if let Some(found) = find_node(&n.children, id) {
                    return Some(found);
                }
            }
            None
        }

        let scr = &manifest.screens[0];
        let dlg = find_node(&scr.nodes, "dlg_text").expect("dlg_text");
        assert!(
            !dlg.style.v_center,
            "单行占位的 dialogue.text 不得误标 v_center=true"
        );
        let msg = find_node(&scr.nodes, "modal_msg").expect("modal_msg");
        assert!(
            !msg.style.v_center,
            "未定高且允许换行的块级段落不得误标 v_center=true"
        );
        let fixed = find_node(&scr.nodes, "fixed_single").expect("fixed_single");
        assert!(
            fixed.style.v_center,
            "显式定高且 line-height==height 的单行容器应保持 v_center=true"
        );
        let btn = find_node(&scr.nodes, "action_btn").expect("action_btn");
        assert!(btn.style.v_center, "button 应保持 v_center=true");
        let tag = find_node(&scr.nodes, "inline_tag").expect("inline_tag");
        assert!(tag.style.v_center, "非定宽行内 span 标签应保持 v_center=true");

        let _ = fs::remove_dir_all(&root);
    }
}
