//! Web/WASM 发布资源内嵌转码与分块打包器（零外部 `ffmpeg` / CLI 依赖）。
//!
//! 全部编解码库直接静态编入工具链二进制（仅由 `saki_cli` 依赖，不增加任何运行时体积）：
//! - 美术素材（PNG / JPEG）-> 静态 `libwebp`（`webp` crate）有损/高质 WebP（完整保留 Alpha 与原尺寸）；
//! - 音频素材（MP3 / OGG / WAV / FLAC）-> 纯 Rust `symphonia` 解码 + 静态 `libvorbis/aoTuV`（`vorbis_rs`）编码；
//! - 保留原始逻辑路径，按 ~12 MB 切分为多块 `SAKIPAK2` 归档 + 内容哈希 `web_manifest.json`，
//!   配合浏览器 Cache API 实现「首次加载页全量并发下载 -> 二次秒开」。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Cursor;
use std::num::{NonZeroU8, NonZeroU32};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use vorbis_rs::{VorbisBitrateManagementStrategy, VorbisEncoderBuilder};
use saki_assets::{
    ProjectConfig, SakipakOptions, SakipakWriter, expand_asset_path_candidates,
    normalize_asset_path,
};
use saki_ui_compiler::{
    CompiledNode, UI_MANIFEST_COMPACT_FILE, UI_MANIFEST_LEGACY_JSON_FILE, decode_manifest_bytes,
};

const CACHE_SCHEMA_VERSION: &str = "saki_web_transcode_v1";

#[derive(Debug, Clone)]
pub struct WebPackOptions {
    pub game_name: String,
    pub display_name: String,
    pub chunk_target_bytes: usize,
    pub art_quality: f32,
    pub ui_art_quality: f32,
    pub voice_vorbis_quality: f32,
    pub music_vorbis_quality: f32,
    pub sfx_vorbis_quality: f32,
    pub cache_dir: Option<PathBuf>,
}

impl Default for WebPackOptions {
    fn default() -> Self {
        Self {
            game_name: "SakiGame".into(),
            display_name: "SakiEngine2 Game".into(),
            chunk_target_bytes: 12 * 1024 * 1024,
            art_quality: 85.0,
            ui_art_quality: 92.0,
            voice_vorbis_quality: 0.05,
            music_vorbis_quality: 0.35,
            sfx_vorbis_quality: 0.30,
            cache_dir: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum WebAssetSource {
    InMemory {
        logical_path: String,
        bytes: Vec<u8>,
    },
    DiskFile {
        logical_path: String,
        disk_path: PathBuf,
    },
}

impl WebAssetSource {
    pub fn logical_path(&self) -> &str {
        match self {
            Self::InMemory { logical_path, .. } | Self::DiskFile { logical_path, .. } => {
                logical_path
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebChunkMeta {
    pub file: String,
    pub sha256: String,
    pub bytes: u64,
    pub entry_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebVideoMeta {
    pub logical_path: String,
    pub url: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WebPackStats {
    pub file_count: usize,
    pub video_count: usize,
    pub chunk_count: usize,
    pub raw_bytes: u64,
    pub packed_bytes: u64,
    pub art_files: usize,
    pub art_raw_bytes: u64,
    pub art_packed_bytes: u64,
    pub audio_files: usize,
    pub audio_raw_bytes: u64,
    pub audio_packed_bytes: u64,
    pub cache_hits: usize,
    pub skipped_unused_files: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebManifest {
    pub version: u32,
    pub build_id: String,
    pub game_name: String,
    pub display_name: String,
    pub splash_logo: Option<String>,
    pub total_chunk_bytes: u64,
    pub total_video_bytes: u64,
    pub chunks: Vec<WebChunkMeta>,
    pub videos: Vec<WebVideoMeta>,
    pub stats: WebPackStats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssetKind {
    ArtScene,
    ArtUi,
    AudioVoice,
    AudioMusic,
    AudioSfx,
    Passthrough,
}

struct ProcessedEntry {
    logical_path: String,
    bytes: Vec<u8>,
    raw_len: u64,
    kind: AssetKind,
}

pub fn is_video_path(logical_path: &str) -> bool {
    let ext = Path::new(logical_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(ext.as_str(), "webm" | "mp4" | "mkv" | "mov" | "avi" | "m4v")
}

/// 打包 Web 资源目录：
/// - 在 `out_web_dir/chunks/` 下产出多个 ~12 MB 的 `SAKIPAK2` 分块归档；
/// - 在 `out_web_dir/media/` 下原样输出高压缩率流式视频（供 `liberika` `erika_web` 直接读取）；
/// - 写出 `out_web_dir/web_manifest.json`。
pub fn pack_web_assets(
    sources: Vec<WebAssetSource>,
    out_web_dir: &Path,
    opts: &WebPackOptions,
) -> Result<WebManifest> {
    fs::create_dir_all(out_web_dir)?;
    let chunks_dir = out_web_dir.join("chunks");
    let media_dir = out_web_dir.join("media");
    if chunks_dir.exists() {
        fs::remove_dir_all(&chunks_dir)?;
    }
    if media_dir.exists() {
        fs::remove_dir_all(&media_dir)?;
    }
    fs::create_dir_all(&chunks_dir)?;

    if let Some(cache) = &opts.cache_dir {
        let _ = fs::create_dir_all(cache);
    }

    // 1. 按首次出现去重（保持上游优先级：项目 game/ 优先于 extra_asset_roots）
    let mut deduped: Vec<WebAssetSource> = Vec::with_capacity(sources.len());
    let mut seen = HashSet::<String>::new();
    for src in sources {
        let norm = normalize_asset_path(src.logical_path())?;
        if norm.is_empty() || !seen.insert(norm.clone()) {
            continue;
        }
        match src {
            WebAssetSource::InMemory { bytes, .. } => deduped.push(WebAssetSource::InMemory {
                logical_path: norm,
                bytes,
            }),
            WebAssetSource::DiskFile { disk_path, .. } => deduped.push(WebAssetSource::DiskFile {
                logical_path: norm,
                disk_path,
            }),
        }
    }

    // 读取 ui_manifest.sakiui / ui_manifest.json 与 saki.config.json 中实际使用的字体家族/文件，
    // 避免打包明显未被引用的大字体（如 SourceHanSansLite / 未引用 OTF），同时绝不误删运行时所需字体
    let referenced_fonts = extract_referenced_font_tokens(&deduped);

    // 2. 分离视频、垃圾/未引用文件、需要进入分块 pak 的资产
    let mut video_sources: Vec<WebAssetSource> = Vec::new();
    let mut pak_sources: Vec<WebAssetSource> = Vec::new();
    let mut skipped_unused = 0usize;

    for src in &deduped {
        let rel = src.logical_path();
        if should_skip_web_junk(rel, &referenced_fonts) {
            skipped_unused += 1;
            continue;
        }
        if is_video_path(rel) {
            video_sources.push(src.clone());
        } else {
            pak_sources.push(src.clone());
        }
    }

    let splash_logo = detect_splash_logo(&deduped, &pak_sources);

    // 3. 原样拷贝视频文件至 media/（用户已确认视频一开始即为高压缩率格式，由 liberika 流式直出）
    let mut videos: Vec<WebVideoMeta> = Vec::with_capacity(video_sources.len());
    let mut total_video_bytes = 0u64;
    for src in video_sources {
        let rel = src.logical_path().to_string();
        let dst = media_dir.join(&rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        let len = match src {
            WebAssetSource::DiskFile { disk_path, .. } => {
                fs::copy(&disk_path, &dst).with_context(|| {
                    format!("复制 Web 视频失败: {} -> {}", disk_path.display(), dst.display())
                })?
            }
            WebAssetSource::InMemory { bytes, .. } => {
                fs::write(&dst, &bytes)?;
                bytes.len() as u64
            }
        };
        total_video_bytes += len;
        videos.push(WebVideoMeta {
            url: format!("media/{rel}"),
            logical_path: rel,
            bytes: len,
        });
    }
    videos.sort_by(|a, b| a.logical_path.cmp(&b.logical_path));

    // 4. 并行转码美术（WebP）与音频（Ogg Vorbis），命中哈希缓存直接秒读
    let cache_hits = AtomicUsize::new(0);
    let processed_results: Vec<Result<ProcessedEntry>> = pak_sources
        .into_par_iter()
        .map(|src| process_single_asset(src, opts, &cache_hits))
        .collect();

    let mut entries: Vec<ProcessedEntry> = Vec::with_capacity(processed_results.len());
    for res in processed_results {
        entries.push(res?);
    }

    // 确定性排序：核心启动元数据（project.json / scripts.sakibc / ui_manifest.sakiui / ui_manifest.json / config）排在 chunk 0 最前
    let splash_logo_ref = splash_logo.as_deref();
    entries.sort_by(|a, b| {
        let pa = boot_priority(&a.logical_path, splash_logo_ref);
        let pb = boot_priority(&b.logical_path, splash_logo_ref);
        pa.cmp(&pb).then_with(|| a.logical_path.cmp(&b.logical_path))
    });

    // 5. 统计并切分为多个 ~12 MB 的 SAKIPAK2 分块归档
    let mut stats = WebPackStats {
        file_count: entries.len(),
        video_count: videos.len(),
        cache_hits: cache_hits.load(Ordering::Relaxed),
        skipped_unused_files: skipped_unused,
        ..Default::default()
    };

    for e in &entries {
        let packed = e.bytes.len() as u64;
        stats.raw_bytes += e.raw_len;
        match e.kind {
            AssetKind::ArtScene | AssetKind::ArtUi => {
                stats.art_files += 1;
                stats.art_raw_bytes += e.raw_len;
                stats.art_packed_bytes += packed;
            }
            AssetKind::AudioVoice | AssetKind::AudioMusic | AssetKind::AudioSfx => {
                stats.audio_files += 1;
                stats.audio_raw_bytes += e.raw_len;
                stats.audio_packed_bytes += packed;
            }
            AssetKind::Passthrough => {}
        }
    }

    let target_chunk = opts.chunk_target_bytes.max(1024 * 1024);
    let mut chunk_groups: Vec<Vec<ProcessedEntry>> = Vec::new();
    let mut current_group: Vec<ProcessedEntry> = Vec::new();
    let mut current_bytes = 0usize;

    for entry in entries {
        let entry_len = entry.bytes.len();
        if !current_group.is_empty() && current_bytes.saturating_add(entry_len) > target_chunk {
            chunk_groups.push(std::mem::take(&mut current_group));
            current_bytes = 0;
        }
        current_bytes = current_bytes.saturating_add(entry_len);
        current_group.push(entry);
    }
    if !current_group.is_empty() {
        chunk_groups.push(current_group);
    }

    let mut chunks: Vec<WebChunkMeta> = Vec::with_capacity(chunk_groups.len());
    let mut total_chunk_bytes = 0u64;
    let mut build_hasher = Sha256::new();

    for (idx, group) in chunk_groups.into_iter().enumerate() {
        let tmp_path = chunks_dir.join(format!("pack_{idx:03}.tmp.sakipak"));
        let mut writer = SakipakWriter::create(&tmp_path, SakipakOptions::default())?;
        for item in &group {
            writer.add_bytes(&item.logical_path, &item.bytes)?;
        }
        let pak_stats = writer.finish()?;
        let pak_bytes = fs::read(&tmp_path)?;
        let digest = sha256_hex(&pak_bytes);
        let short_hash = &digest[..8];
        let final_name = format!("pack_{idx:03}_{short_hash}.sakipak");
        let final_path = chunks_dir.join(&final_name);
        fs::rename(&tmp_path, &final_path)?;

        build_hasher.update(digest.as_bytes());
        total_chunk_bytes += pak_stats.pak_size;
        chunks.push(WebChunkMeta {
            file: format!("chunks/{final_name}"),
            sha256: digest,
            bytes: pak_stats.pak_size,
            entry_count: pak_stats.file_count,
        });
    }

    stats.chunk_count = chunks.len();
    stats.packed_bytes = total_chunk_bytes;

    let build_id = hex::encode(build_hasher.finalize())[..16].to_string();
    let manifest = WebManifest {
        version: 1,
        build_id,
        game_name: opts.game_name.clone(),
        display_name: opts.display_name.clone(),
        splash_logo,
        total_chunk_bytes,
        total_video_bytes,
        chunks,
        videos,
        stats,
    };

    fs::write(
        out_web_dir.join("web_manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;

    Ok(manifest)
}

fn is_ui_manifest_logical_path(path: &str) -> bool {
    path.ends_with(UI_MANIFEST_COMPACT_FILE) || path.ends_with(UI_MANIFEST_LEGACY_JSON_FILE)
}

fn is_saki_config_logical_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower == "saki.config.json" || lower.ends_with("/saki.config.json")
}

fn read_source_bytes(src: &WebAssetSource) -> Option<Vec<u8>> {
    match src {
        WebAssetSource::InMemory { bytes, .. } => Some(bytes.clone()),
        WebAssetSource::DiskFile { disk_path, .. } => fs::read(disk_path).ok(),
    }
}

fn boot_priority(path: &str, splash_logo: Option<&str>) -> u8 {
    if path == "project.json"
        || path == "scripts.sakibc"
        || path == "saki.config.json"
        || is_ui_manifest_logical_path(path)
    {
        0
    } else if splash_logo.is_some_and(|logo| logo.eq_ignore_ascii_case(path))
        || path.starts_with("ui_baked/")
        || path.contains("/fonts/")
        || path.starts_with("fonts/")
        || path.contains("studio_logo")
        || path.contains("ui_button")
        || path.contains("ui_hover")
        || path.contains("ui_switch")
        || path.contains("ui_slider")
        || path.contains("main_menu")
    {
        1
    } else {
        2
    }
}

/// 引擎原生 UI 运行时（`crates/saki_ui_native/src/loader.rs`）内置兜底注册的字体文件名与别名 token。
const BUILTIN_FALLBACK_FONT_TOKENS: &[&str] = &[
    "feihuasongti2",
    "feihuasongti",
    "happytimesattheikob2",
    "happytimesattheikob",
    "sourcehansanscnbold",
    "chilljinshusongprosoft",
];

fn is_builtin_fallback_font_stem(stem_tok: &str) -> bool {
    if stem_tok.is_empty() {
        return false;
    }
    let stem_trimmed = stem_tok.trim_end_matches(|c: char| c.is_ascii_digit());
    BUILTIN_FALLBACK_FONT_TOKENS.iter().any(|&tok| {
        tok == stem_tok
            || (!stem_trimmed.is_empty()
                && (tok == stem_trimmed
                    || tok.trim_end_matches(|c: char| c.is_ascii_digit()) == stem_trimmed))
    })
}

fn is_font_file_ext_path(raw: &str) -> bool {
    let cleaned = raw
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    cleaned.ends_with(".ttf")
        || cleaned.ends_with(".otf")
        || cleaned.ends_with(".ttc")
        || cleaned.ends_with(".woff2")
}

fn normalize_font_token(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn push_font_family_tokens(raw: &str, tokens: &mut HashSet<String>) {
    for part in raw.split(',') {
        let tok = normalize_font_token(part);
        if !tok.is_empty() {
            tokens.insert(tok);
        }
    }
}

fn push_font_path_token(raw: &str, tokens: &mut HashSet<String>) {
    let cleaned = raw
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .replace('\\', "/");
    if let Some(stem) = Path::new(&cleaned).file_stem().and_then(|s| s.to_str()) {
        let tok = normalize_font_token(stem);
        if !tok.is_empty() {
            tokens.insert(tok);
        }
    }
}

fn push_font_path_or_family_tokens(raw: &str, tokens: &mut HashSet<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if is_font_file_ext_path(trimmed) || trimmed.contains('/') || trimmed.contains('\\') {
        push_font_path_token(trimmed, tokens);
    } else {
        push_font_family_tokens(trimmed, tokens);
    }
}

fn collect_json_font_tokens(
    val: &serde_json::Value,
    in_font_field: bool,
    tokens: &mut HashSet<String>,
) {
    match val {
        serde_json::Value::String(s) => {
            if is_font_file_ext_path(s) {
                push_font_path_token(s, tokens);
            } else if in_font_field {
                push_font_path_or_family_tokens(s, tokens);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_json_font_tokens(item, in_font_field, tokens);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let kl = k.to_ascii_lowercase();
                let child_in_font = in_font_field
                    || matches!(
                        kl.as_str(),
                        "fonts"
                            | "font_stacks"
                            | "font_fallbacks"
                            | "font_family"
                            | "font"
                            | "font_path"
                            | "font_file"
                            | "aliases"
                            | "fallback_for"
                    );
                collect_json_font_tokens(v, child_in_font, tokens);
            }
        }
        _ => {}
    }
}

fn extract_referenced_font_tokens(sources: &[WebAssetSource]) -> Option<HashSet<String>> {
    let mut tokens = HashSet::new();

    fn walk_nodes(node: &CompiledNode, tokens: &mut HashSet<String>) {
        if !node.style.font_family.is_empty() {
            push_font_family_tokens(&node.style.font_family, tokens);
        }
        for ch in &node.children {
            walk_nodes(ch, tokens);
        }
    }

    for manifest_src in sources
        .iter()
        .filter(|s| is_ui_manifest_logical_path(s.logical_path()))
    {
        let Some(raw) = read_source_bytes(manifest_src) else {
            continue;
        };
        let Ok(manifest) = decode_manifest_bytes(&raw) else {
            continue;
        };

        for font in &manifest.fonts {
            if !font.family.is_empty() {
                push_font_family_tokens(&font.family, &mut tokens);
            }
            if !font.path.is_empty() {
                push_font_path_token(&font.path, &mut tokens);
            }
        }

        for scr in &manifest.screens {
            for n in &scr.nodes {
                walk_nodes(n, &mut tokens);
            }
        }
    }

    for cfg_src in sources
        .iter()
        .filter(|s| is_saki_config_logical_path(s.logical_path()))
    {
        let Some(raw) = read_source_bytes(cfg_src) else {
            continue;
        };
        if let Ok(cfg) = serde_json::from_slice::<ProjectConfig>(&raw) {
            for fb in &cfg.font_fallbacks {
                push_font_path_or_family_tokens(fb, &mut tokens);
            }
            for font in &cfg.pixel_ui.fonts {
                if !font.path.is_empty() {
                    push_font_path_token(&font.path, &mut tokens);
                }
                for alias in &font.aliases {
                    push_font_family_tokens(alias, &mut tokens);
                }
                for fb_for in &font.fallback_for {
                    push_font_family_tokens(fb_for, &mut tokens);
                }
            }
            for stack in cfg.pixel_ui.font_stacks.values() {
                for item in stack {
                    push_font_path_or_family_tokens(item, &mut tokens);
                }
            }
        }
        if let Ok(json_val) = serde_json::from_slice::<serde_json::Value>(&raw) {
            collect_json_font_tokens(&json_val, false, &mut tokens);
        }
    }

    if tokens.is_empty() {
        None
    } else {
        Some(tokens)
    }
}

fn detect_splash_logo(
    all_sources: &[WebAssetSource],
    pak_sources: &[WebAssetSource],
) -> Option<String> {
    let mut lower_to_actual: HashMap<String, String> = HashMap::with_capacity(pak_sources.len());
    for src in pak_sources {
        let lp = src.logical_path();
        lower_to_actual
            .entry(lp.to_ascii_lowercase())
            .or_insert_with(|| lp.to_string());
    }

    // 1. 优先读取 saki.config.json 中的 splash.logo_path / splash.logo 配置
    for cfg_src in all_sources
        .iter()
        .filter(|s| is_saki_config_logical_path(s.logical_path()))
    {
        let Some(raw) = read_source_bytes(cfg_src) else {
            continue;
        };
        let Ok(json_val) = serde_json::from_slice::<serde_json::Value>(&raw) else {
            continue;
        };
        if let Some(splash_obj) = json_val.get("splash").and_then(|v| v.as_object()) {
            if splash_obj.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
                return None;
            }
            for key in ["logo_path", "logo"] {
                if let Some(raw_logo) = splash_obj
                    .get(key)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    for cand in
                        expand_asset_path_candidates(raw_logo, &["images", "web_overlay/images"])
                    {
                        if let Some(hit) = lower_to_actual.get(&cand.to_ascii_lowercase()) {
                            return Some(hit.clone());
                        }
                    }
                }
            }
        }
    }

    // 2. 兜底按确定优先级探测常见开场 Logo 路径（支持 .webp/.png/.jpg 以及带/不带 assets/ 前缀）
    const FALLBACK_SPLASH_LOGOS: &[&str] = &[
        "assets/web_overlay/images/studio_logo.webp",
        "assets/web_overlay/images/studio_logo.png",
        "assets/web_overlay/images/studio_logo.jpg",
        "web_overlay/images/studio_logo.webp",
        "web_overlay/images/studio_logo.png",
        "web_overlay/images/studio_logo.jpg",
        "assets/images/studio_logo.webp",
        "assets/images/studio_logo.png",
        "assets/images/studio_logo.jpg",
        "images/studio_logo.webp",
        "images/studio_logo.png",
        "images/studio_logo.jpg",
    ];
    for &cand in FALLBACK_SPLASH_LOGOS {
        if let Some(hit) = lower_to_actual.get(cand) {
            return Some(hit.clone());
        }
    }
    None
}

fn should_skip_web_junk(logical_path: &str, referenced_fonts: &Option<HashSet<String>>) -> bool {
    let lower = logical_path.to_ascii_lowercase();
    let file_name = Path::new(logical_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if lower.ends_with(".reapeaks")
        || lower.ends_with(".psd")
        || lower.ends_with(".xcf")
        || lower.ends_with(".kra")
        || lower.ends_with(".md")
        || lower.ends_with(".py")
        || lower.ends_with(".sh")
        || lower.ends_with(".bat")
        || lower.ends_with(".rpy")
        || lower.ends_with(".sks")
        || file_name.starts_with("原ui_")
    {
        return true;
    }

    // 字体瘦身：始终剔除引擎本身显式跳过的 SourceHanSansLite；
    // 始终保护引擎内置兜底字体；若 ui_manifest 或 saki.config.json 存在明确引用，跳过完全未被引用的大型字体文件
    if lower.ends_with(".ttf")
        || lower.ends_with(".otf")
        || lower.ends_with(".ttc")
        || lower.ends_with(".woff2")
    {
        let stem = Path::new(logical_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let stem_tok = normalize_font_token(stem);
        if stem_tok.contains("sourcehansanslite") {
            return true;
        }
        if is_builtin_fallback_font_stem(&stem_tok) {
            return false;
        }
        if let Some(ref_tokens) = referenced_fonts {
            // 保留任何被 ui_manifest 或 saki.config.json 引用的字体
            let stem_trimmed = stem_tok.trim_end_matches(|c: char| c.is_ascii_digit());
            let is_referenced = ref_tokens.iter().any(|t| {
                t == &stem_tok
                    || (!stem_trimmed.is_empty()
                        && (t.contains(stem_trimmed) || stem_trimmed.contains(t.as_str())))
            });
            if !is_referenced {
                return true;
            }
        }
    }

    false
}

fn classify_asset(logical_path: &str) -> AssetKind {
    let lower = logical_path.to_ascii_lowercase();
    let ext = Path::new(&lower)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    match ext {
        "png" | "jpg" | "jpeg" => {
            if lower.starts_with("ui_baked/") || lower.contains("/ui/") {
                AssetKind::ArtUi
            } else {
                AssetKind::ArtScene
            }
        }
        "ogg" | "mp3" | "wav" | "flac" => {
            if lower.starts_with("voice/") || lower.contains("/voice/") {
                AssetKind::AudioVoice
            } else if lower.starts_with("music/")
                || lower.contains("/music/")
                || lower.contains("main_menu")
            {
                AssetKind::AudioMusic
            } else {
                AssetKind::AudioSfx
            }
        }
        _ => AssetKind::Passthrough,
    }
}

fn process_single_asset(
    src: WebAssetSource,
    opts: &WebPackOptions,
    cache_hits: &AtomicUsize,
) -> Result<ProcessedEntry> {
    let logical_path = src.logical_path().to_string();
    let raw = match src {
        WebAssetSource::InMemory { bytes, .. } => bytes,
        WebAssetSource::DiskFile { disk_path, .. } => {
            fs::read(&disk_path).with_context(|| format!("读取资产失败: {}", disk_path.display()))?
        }
    };
    let raw_len = raw.len() as u64;
    let kind = classify_asset(&logical_path);

    if kind == AssetKind::Passthrough {
        return Ok(ProcessedEntry {
            logical_path,
            bytes: raw,
            raw_len,
            kind,
        });
    }

    let preset_tag = match kind {
        AssetKind::ArtScene => format!("art_scene_q{:.1}", opts.art_quality),
        AssetKind::ArtUi => format!("art_ui_q{:.1}", opts.ui_art_quality),
        AssetKind::AudioVoice => format!("aud_voice_q{:.2}", opts.voice_vorbis_quality),
        AssetKind::AudioMusic => format!("aud_music_q{:.2}", opts.music_vorbis_quality),
        AssetKind::AudioSfx => format!("aud_sfx_q{:.2}", opts.sfx_vorbis_quality),
        AssetKind::Passthrough => "raw".into(),
    };

    let cache_path = opts.cache_dir.as_ref().map(|dir| {
        let mut h = Sha256::new();
        h.update(CACHE_SCHEMA_VERSION.as_bytes());
        h.update(b"|");
        h.update(preset_tag.as_bytes());
        h.update(b"|");
        h.update(&raw);
        let key = hex::encode(h.finalize());
        dir.join(format!("{key}.bin"))
    });

    if let Some(cp) = &cache_path {
        if let Ok(cached) = fs::read(cp) {
            if !cached.is_empty() {
                cache_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(ProcessedEntry {
                    logical_path,
                    bytes: cached,
                    raw_len,
                    kind,
                });
            }
        }
    }

    let transcoded: Option<Vec<u8>> = match kind {
        AssetKind::ArtScene => transcode_image_to_webp(&raw, opts.art_quality, false).ok(),
        AssetKind::ArtUi => transcode_image_to_webp(&raw, opts.ui_art_quality, true).ok(),
        AssetKind::AudioVoice => transcode_audio_to_vorbis(
            &logical_path,
            &raw,
            opts.voice_vorbis_quality,
            true,
        )
        .ok(),
        AssetKind::AudioMusic => transcode_audio_to_vorbis(
            &logical_path,
            &raw,
            opts.music_vorbis_quality,
            false,
        )
        .ok(),
        AssetKind::AudioSfx => {
            if raw.len() < 12 * 1024 {
                None
            } else {
                transcode_audio_to_vorbis(&logical_path, &raw, opts.sfx_vorbis_quality, false).ok()
            }
        }
        AssetKind::Passthrough => None,
    };

    // 仅当转码结果确实更小时才采用，避免极小图/已极限压缩素材反向膨胀
    let final_bytes = match transcoded {
        Some(out) if !out.is_empty() && out.len() < raw.len() => out,
        _ => raw,
    };

    if let Some(cp) = &cache_path {
        let tmp = cp.with_extension(format!("tmp.{}", rayon::current_thread_index().unwrap_or(0)));
        if fs::write(&tmp, &final_bytes).is_ok() {
            let _ = fs::rename(&tmp, cp);
        }
    }

    Ok(ProcessedEntry {
        logical_path,
        bytes: final_bytes,
        raw_len,
        kind,
    })
}

/// 将 PNG / JPEG 转为 WebP（静态 `libwebp`，完整保留原始像素尺寸与透明通道）。
pub fn transcode_image_to_webp(raw_bytes: &[u8], quality: f32, is_ui: bool) -> Result<Vec<u8>> {
    let img = image::load_from_memory(raw_bytes)?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return Err(anyhow!("空图像尺寸"));
    }
    // WebP 单边最大支持 16383 px
    if w > 16383 || h > 16383 {
        return Err(anyhow!("图像尺寸超出 WebP 规范上限: {w}x{h}"));
    }

    let raw_rgba = rgba.as_raw();
    let is_opaque = raw_rgba.chunks_exact(4).all(|px| px[3] == 255);

    let encoded = if is_opaque {
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for px in raw_rgba.chunks_exact(4) {
            rgb.extend_from_slice(&px[0..3]);
        }
        let enc = webp::Encoder::from_rgb(&rgb, w, h);
        let q = if is_ui && w.max(h) <= 256 {
            quality.max(92.0)
        } else {
            quality
        };
        enc.encode(q).to_vec()
    } else {
        let enc = webp::Encoder::from_rgba(raw_rgba, w, h);
        // 极小 UI 图标优先尝试无损与高质有损中较小者，确保清晰无晕染
        if is_ui && w.max(h) <= 128 {
            let lossless = enc.encode_lossless().to_vec();
            let lossy = enc.encode(quality.max(92.0)).to_vec();
            if lossless.len() <= lossy.len() {
                lossless
            } else {
                lossy
            }
        } else {
            enc.encode(quality).to_vec()
        }
    };

    Ok(encoded)
}

/// 用纯 Rust `symphonia` 解码并用静态 `vorbis_rs`（aoTuV）重新编码为高压缩率 Ogg Vorbis。
pub fn transcode_audio_to_vorbis(
    logical_path: &str,
    raw_bytes: &[u8],
    quality: f32,
    force_mono: bool,
) -> Result<Vec<u8>> {
    let (sample_rate, mut channels_planar) = decode_audio_planar(logical_path, raw_bytes)?;
    if channels_planar.is_empty() || channels_planar[0].is_empty() {
        return Err(anyhow!("音频无有效采样帧: {logical_path}"));
    }

    // 对白语音降为单声道，大幅减小体积且语音定位更清晰；其他声道超过 2 路时混音到立体声
    if force_mono && channels_planar.len() > 1 {
        let frames = channels_planar[0].len();
        let inv = 1.0 / (channels_planar.len() as f32);
        let mut mono = vec![0.0f32; frames];
        for ch in &channels_planar {
            for (dst, &s) in mono.iter_mut().zip(ch.iter()) {
                *dst += s * inv;
            }
        }
        channels_planar = vec![mono];
    } else if channels_planar.len() > 2 {
        channels_planar.truncate(2);
    }

    let sr = NonZeroU32::new(sample_rate.clamp(8_000, 192_000))
        .ok_or_else(|| anyhow!("无效采样率"))?;
    let ch_count = NonZeroU8::new(channels_planar.len() as u8)
        .ok_or_else(|| anyhow!("无效声道数"))?;
    let serial = deterministic_serial(logical_path);

    let mut enc = VorbisEncoderBuilder::new_with_serial(sr, ch_count, Vec::<u8>::new(), serial)
        .bitrate_management_strategy(VorbisBitrateManagementStrategy::QualityVbr {
            target_quality: quality.clamp(-0.2, 1.0),
        })
        .build()
        .map_err(|e| anyhow!("初始化 Vorbis 编码器失败 ({logical_path}): {e}"))?;

    let total_frames = channels_planar[0].len();
    const BLOCK_FRAMES: usize = 2048;
    let mut offset = 0usize;
    let mut slices: Vec<&[f32]> = Vec::with_capacity(channels_planar.len());

    while offset < total_frames {
        let end = (offset + BLOCK_FRAMES).min(total_frames);
        slices.clear();
        for ch in &channels_planar {
            slices.push(&ch[offset..end]);
        }
        enc.encode_audio_block(&slices)
            .map_err(|e| anyhow!("Vorbis 编码块失败 ({logical_path}): {e}"))?;
        offset = end;
    }

    let out = enc
        .finish()
        .map_err(|e| anyhow!("完成 Vorbis 流失败 ({logical_path}): {e}"))?;
    Ok(out)
}

fn decode_audio_planar(logical_path: &str, bytes: &[u8]) -> Result<(u32, Vec<Vec<f32>>)> {
    let mut hint = Hint::new();
    if let Some(ext) = Path::new(logical_path).extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probe_once = |h: &Hint| {
        let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes.to_vec())), Default::default());
        symphonia::default::get_probe().format(
            h,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
    };
    let probed = probe_once(&hint)
        .or_else(|_| probe_once(&Hint::new()))
        .map_err(|e| anyhow!("探测音频失败 ({logical_path}): {e}"))?;

    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("未找到可用音轨: {logical_path}"))?;
    let track_id = track.id;
    let src_rate = track.codec_params.sample_rate.unwrap_or(44_100);
    let initial_ch = track.codec_params.channels.map(|c| c.count()).unwrap_or(2).max(1);
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| anyhow!("初始化解码器失败 ({logical_path}): {e}"))?;

    let mut planar: Vec<Vec<f32>> = vec![Vec::new(); initial_ch];

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => break,
        };
        let spec = *decoded.spec();
        let ch_n = spec.channels.count().max(1);
        if planar.len() != ch_n {
            if planar.iter().all(|c| c.is_empty()) {
                planar = vec![Vec::new(); ch_n];
            } else {
                continue;
            }
        }
        let mut sbuf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        sbuf.copy_interleaved_ref(decoded);
        let interleaved = sbuf.samples();
        let frames = interleaved.len() / ch_n;
        for c in 0..ch_n {
            planar[c].reserve(frames);
        }
        for frame in interleaved.chunks_exact(ch_n) {
            for c in 0..ch_n {
                planar[c].push(frame[c]);
            }
        }
    }

    Ok((src_rate, planar))
}

fn deterministic_serial(s: &str) -> i32 {
    let mut h = 0x811c_9dc5u32;
    for b in s.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    let v = h as i32;
    if v == 0 { 1 } else { v }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

/// 辅助统计汇总格式化（供 CLI / 启动器日志展示）。
pub fn format_web_pack_summary(manifest: &WebManifest) -> String {
    let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
    let art_ratio = if manifest.stats.art_raw_bytes > 0 {
        (1.0 - manifest.stats.art_packed_bytes as f64 / manifest.stats.art_raw_bytes as f64) * 100.0
    } else {
        0.0
    };
    let aud_ratio = if manifest.stats.audio_raw_bytes > 0 {
        (1.0 - manifest.stats.audio_packed_bytes as f64 / manifest.stats.audio_raw_bytes as f64)
            * 100.0
    } else {
        0.0
    };
    format!(
        "分块 {} 个（共 {:.2} MB，原始 {:.2} MB）| 美术 {} 个 {:.1}→{:.1} MB (-{:.0}%) | 音频 {} 个 {:.1}→{:.1} MB (-{:.0}%) | 视频 {} 个（{:.1} MB，流式直出）| 缓存命中 {}",
        manifest.chunks.len(),
        mb(manifest.total_chunk_bytes),
        mb(manifest.stats.raw_bytes),
        manifest.stats.art_files,
        mb(manifest.stats.art_raw_bytes),
        mb(manifest.stats.art_packed_bytes),
        art_ratio,
        manifest.stats.audio_files,
        mb(manifest.stats.audio_raw_bytes),
        mb(manifest.stats.audio_packed_bytes),
        aud_ratio,
        manifest.videos.len(),
        mb(manifest.total_video_bytes),
        manifest.stats.cache_hits,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use saki_assets::{AssetStore, MemoryAssetStore};

    #[test]
    fn transcode_png_to_webp_preserves_alpha_and_dimensions() {
        let mut img = image::RgbaImage::new(256, 256);
        for (x, y, px) in img.enumerate_pixels_mut() {
            let a = if x < 128 { 0 } else { 200 };
            *px = image::Rgba([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, a]);
        }
        let mut png_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();

        let webp_bytes = transcode_image_to_webp(&png_bytes, 85.0, false).unwrap();
        assert!(webp_bytes.starts_with(b"RIFF") && &webp_bytes[8..12] == b"WEBP");

        let (w, h, rgba) = saki_assets::decode_rgba8(&webp_bytes).unwrap();
        assert_eq!((w, h), (256, 256));
        assert_eq!(rgba[3], 0, "透明区域 Alpha 必须保留为 0");
        assert!(rgba[(128 * 256 + 200) * 4 + 3] > 180, "半透明区域 Alpha 必须保留");
    }

    #[test]
    fn transcode_wav_to_vorbis_and_pack_web_chunks_roundtrip() {
        // 生成 0.5s 440Hz 立体声 PCM WAV
        let sr = 44_100u32;
        let frames = sr / 2;
        let mut wav = Vec::new();
        let data_size = frames * 4;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_size).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&sr.to_le_bytes());
        wav.extend_from_slice(&(sr * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_size.to_le_bytes());
        for i in 0..frames {
            let t = i as f32 / sr as f32;
            let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 12000.0) as i16;
            wav.extend_from_slice(&s.to_le_bytes());
            wav.extend_from_slice(&s.to_le_bytes());
        }

        let ogg = transcode_audio_to_vorbis("assets/voice/line1.wav", &wav, 0.05, true).unwrap();
        assert!(ogg.starts_with(b"OggS"));
        assert!(ogg.len() < wav.len() / 5, "WAV 转 Vorbis 应显著缩小");

        // 打包为分块 Web 输出并用 MemoryAssetStore 验证回读（保留原始逻辑路径！）
        let base = std::env::temp_dir().join(format!("saki_web_packer_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let cache = base.join("cache");
        let out = base.join("web_out");

        let mut img = image::RgbaImage::new(128, 128);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgba([(x * 2) as u8, (y * 2) as u8, 120, 255]);
        }
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();

        let sources = vec![
            WebAssetSource::InMemory {
                logical_path: "project.json".into(),
                bytes: r#"{"name":"Demo","display_name":"演示"}"#.as_bytes().to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "assets/images/bg/sky.png".into(),
                bytes: png.clone(),
            },
            WebAssetSource::InMemory {
                logical_path: "assets/voice/line1.wav".into(),
                bytes: wav.clone(),
            },
            WebAssetSource::InMemory {
                logical_path: "assets/videos/op.webm".into(),
                bytes: b"WEBM_STREAM_BYTES".to_vec(),
            },
        ];

        let opts = WebPackOptions {
            game_name: "Demo".into(),
            display_name: "演示".into(),
            cache_dir: Some(cache.clone()),
            ..Default::default()
        };
        let manifest = pack_web_assets(sources.clone(), &out, &opts).unwrap();
        assert_eq!(manifest.chunks.len(), 1);
        assert_eq!(manifest.videos.len(), 1);
        assert!(out.join(&manifest.videos[0].url).is_file());

        let mut store = MemoryAssetStore::new();
        for ch in &manifest.chunks {
            let chunk_bytes = fs::read(out.join(&ch.file)).unwrap();
            store.add_sakipak_chunk(chunk_bytes).unwrap();
        }
        for v in &manifest.videos {
            store
                .register_media_uri(&v.logical_path, v.url.clone())
                .unwrap();
        }

        // 用原始逻辑路径读出的是转译后的 WebP / Ogg，且能正常解码
        let bg_bytes = store.read_bytes("assets/images/bg/sky.png").unwrap();
        let (bw, bh, _) = saki_assets::decode_rgba8(&bg_bytes).unwrap();
        assert_eq!((bw, bh), (128, 128));

        let voice_bytes = store.read_bytes("assets/voice/line1.wav").unwrap();
        assert!(voice_bytes.starts_with(b"OggS"));

        // 二次导出应 100% 命中增量哈希缓存
        let manifest2 = pack_web_assets(sources, &out, &opts).unwrap();
        assert!(manifest2.stats.cache_hits >= 2);
        assert_eq!(manifest.build_id, manifest2.build_id);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn compact_sakiui_manifest_priority_passthrough_and_font_extraction() {
        use saki_ui_compiler::{
            CompiledScreen, FontAsset, NodeBinding, NodeVisualStyle, SAKI_UI_IR_MAGIC, UiManifest,
            encode_manifest_compact,
        };

        assert_eq!(boot_priority("ui_baked/ui_manifest.sakiui", None), 0);
        assert_eq!(boot_priority("ui_baked/ui_manifest.json", None), 0);
        assert_eq!(boot_priority("ui_manifest.sakiui", None), 0);
        assert_eq!(
            classify_asset("ui_baked/ui_manifest.sakiui"),
            AssetKind::Passthrough
        );

        let manifest = UiManifest {
            version: 1,
            canvas: [1280, 720],
            source_hash: "compact_web_test".into(),
            baked_with_chrome: true,
            fonts: vec![FontAsset {
                family: "StorySerif".into(),
                path: "assets/fonts/CustomTitleFont.ttf".into(),
            }],
            screens: vec![CompiledScreen {
                id: "main_menu".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "root".into(),
                    tag: "section".into(),
                    classes: vec![],
                    rect: [0.0, 0.0, 1280.0, 720.0],
                    style: NodeVisualStyle::default(),
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding::default(),
                    children: vec![CompiledNode {
                        id: "label".into(),
                        tag: "div".into(),
                        classes: vec![],
                        rect: [20.0, 20.0, 200.0, 40.0],
                        style: NodeVisualStyle {
                            font_family: "'DialogueSans', sans-serif".into(),
                            ..NodeVisualStyle::default()
                        },
                        static_text: Some("测试".into()),
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding::default(),
                        children: vec![],
                    }],
                }],
            }],
        };

        let compact_bytes = encode_manifest_compact(&manifest).unwrap();
        assert!(compact_bytes.starts_with(SAKI_UI_IR_MAGIC));

        let sources = vec![
            WebAssetSource::InMemory {
                logical_path: "ui_baked/ui_manifest.sakiui".into(),
                bytes: compact_bytes.clone(),
            },
            WebAssetSource::InMemory {
                logical_path: "assets/fonts/DialogueSans.ttf".into(),
                bytes: b"FONT_DIALOGUE".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "assets/fonts/CustomTitleFont.ttf".into(),
                bytes: b"FONT_TITLE".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "assets/fonts/StorySerif.otf".into(),
                bytes: b"FONT_SERIF".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "assets/fonts/UnusedHugeFont.otf".into(),
                bytes: b"FONT_UNUSED".to_vec(),
            },
            // 填充一个 1.2 MB 的普通文件，确保触发多 chunk 切分，验证 ui_manifest.sakiui 仍在 chunk 0
            WebAssetSource::InMemory {
                logical_path: "assets/data/filler.bin".into(),
                bytes: vec![0xAB; 1200 * 1024],
            },
        ];

        let tokens = extract_referenced_font_tokens(&sources).expect("should extract font tokens");
        assert!(tokens.contains("dialoguesans"));
        assert!(tokens.contains("storyserif"));
        assert!(tokens.contains("customtitlefont"));

        // 验证旧版 ui_manifest.json 同样可被解码提取字体
        let legacy_sources = vec![WebAssetSource::InMemory {
            logical_path: "ui_baked/ui_manifest.json".into(),
            bytes: serde_json::to_vec(&manifest).unwrap(),
        }];
        let legacy_tokens =
            extract_referenced_font_tokens(&legacy_sources).expect("legacy json font tokens");
        assert_eq!(tokens, legacy_tokens);

        let base = std::env::temp_dir().join(format!(
            "saki_web_packer_sakiui_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let out = base.join("web_out");
        let opts = WebPackOptions {
            game_name: "CompactUiDemo".into(),
            display_name: "紧凑清单演示".into(),
            chunk_target_bytes: 1024 * 1024,
            ..Default::default()
        };
        let web_manifest = pack_web_assets(sources, &out, &opts).unwrap();
        assert!(
            web_manifest.chunks.len() >= 2,
            "应切分为多个 chunk 以验证 chunk 0 优先级"
        );
        assert_eq!(web_manifest.stats.skipped_unused_files, 1);

        // 仅加载 chunk 0，确认 ui_manifest.sakiui 位于 chunk 0 且字节原样保存
        let mut chunk0_store = MemoryAssetStore::new();
        let chunk0_bytes = fs::read(out.join(&web_manifest.chunks[0].file)).unwrap();
        chunk0_store.add_sakipak_chunk(chunk0_bytes).unwrap();
        let read_manifest = chunk0_store
            .read_bytes("ui_baked/ui_manifest.sakiui")
            .expect("ui_manifest.sakiui 必须位于 chunk 0");
        assert_eq!(read_manifest, compact_bytes);
        assert!(chunk0_store.exists("assets/fonts/DialogueSans.ttf"));
        assert!(chunk0_store.exists("assets/fonts/CustomTitleFont.ttf"));
        assert!(chunk0_store.exists("assets/fonts/StorySerif.otf"));
        assert!(!chunk0_store.exists("assets/fonts/UnusedHugeFont.otf"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn pack_web_assets_matches_splash_logo_case_insensitively() {
        let base = std::env::temp_dir().join(format!(
            "saki_web_packer_splash_case_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let out = base.join("web_out");

        let mut png_bytes = Vec::new();
        image::RgbaImage::from_pixel(8, 8, image::Rgba([255, 255, 255, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();

        let sources = vec![
            WebAssetSource::InMemory {
                logical_path: "project.json".into(),
                bytes: br#"{"name":"SplashCase","extra_asset_roots":["Assets"]}"#.to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/images/studio_logo.png".into(),
                bytes: png_bytes,
            },
        ];
        let opts = WebPackOptions {
            game_name: "SplashCase".into(),
            display_name: "启动图标大小写测试".into(),
            ..Default::default()
        };
        let manifest = pack_web_assets(sources, &out, &opts).unwrap();
        assert_eq!(
            manifest.splash_logo.as_deref(),
            Some("Assets/images/studio_logo.png")
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn pack_web_assets_preserves_saki_config_and_builtin_fallback_fonts() {
        use saki_ui_compiler::{
            CompiledScreen, NodeBinding, NodeVisualStyle, UiManifest, encode_manifest_compact,
        };

        let base = std::env::temp_dir().join(format!(
            "saki_web_packer_config_fonts_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let out = base.join("web_out");

        // ui_manifest 只引用了 DialogueSans，确保会开启字体瘦身
        let ui_manifest = UiManifest {
            version: 1,
            canvas: [1280, 720],
            source_hash: "cfg_font_test".into(),
            baked_with_chrome: false,
            fonts: vec![],
            screens: vec![CompiledScreen {
                id: "dialogue".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "txt".into(),
                    tag: "div".into(),
                    classes: vec![],
                    rect: [0.0, 0.0, 200.0, 40.0],
                    style: NodeVisualStyle {
                        font_family: "'DialogueSans'".into(),
                        ..NodeVisualStyle::default()
                    },
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding::default(),
                    children: vec![],
                }],
            }],
        };
        let ui_bytes = encode_manifest_compact(&ui_manifest).unwrap();

        let saki_cfg = r#"{
  "version": 1,
  "font_fallbacks": ["Assets/fonts/FallbackSans.ttf"],
  "pixel_ui": {
    "fonts": [
      { "path": "Assets/fonts/PixelBody.ttf", "aliases": ["PixelMain"] }
    ],
    "font_stacks": {
      "heading": ["PixelDisplay", "sans-serif"]
    }
  },
  "custom": {
    "extra_font": "Assets/fonts/CustomSpecial.woff2"
  }
}"#;

        let sources = vec![
            WebAssetSource::InMemory {
                logical_path: "ui_baked/ui_manifest.sakiui".into(),
                bytes: ui_bytes,
            },
            WebAssetSource::InMemory {
                logical_path: "saki.config.json".into(),
                bytes: saki_cfg.as_bytes().to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/fonts/DialogueSans.ttf".into(),
                bytes: b"F_DLG".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/fonts/PixelBody.ttf".into(),
                bytes: b"F_PIXEL".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/fonts/PixelDisplay.otf".into(),
                bytes: b"F_DISPLAY".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/fonts/FallbackSans.ttf".into(),
                bytes: b"F_FALLBACK".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/fonts/CustomSpecial.woff2".into(),
                bytes: b"F_CUSTOM".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/web_overlay/fonts/FeiHuaSongTi-2.ttf".into(),
                bytes: b"F_BUILTIN_1".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/web_overlay/fonts/happy-times-at-the-ikob-2.otf".into(),
                bytes: b"F_BUILTIN_2".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/fonts/SourceHanSansCN-Bold.ttf".into(),
                bytes: b"F_BUILTIN_3".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/fonts/ChillJinshuSongPro_Soft.otf".into(),
                bytes: b"F_BUILTIN_4".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/fonts/SourceHanSansLite.ttf".into(),
                bytes: b"F_LITE_SKIP".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/fonts/CompletelyUnusedFont.otf".into(),
                bytes: b"F_UNUSED_SKIP".to_vec(),
            },
        ];

        let opts = WebPackOptions {
            game_name: "FontGuard".into(),
            display_name: "字体保护测试".into(),
            ..Default::default()
        };
        let manifest = pack_web_assets(sources, &out, &opts).unwrap();
        assert_eq!(manifest.stats.skipped_unused_files, 2);

        let mut store = MemoryAssetStore::new();
        for ch in &manifest.chunks {
            store
                .add_sakipak_chunk(fs::read(out.join(&ch.file)).unwrap())
                .unwrap();
        }
        for kept in [
            "Assets/fonts/DialogueSans.ttf",
            "Assets/fonts/PixelBody.ttf",
            "Assets/fonts/PixelDisplay.otf",
            "Assets/fonts/FallbackSans.ttf",
            "Assets/fonts/CustomSpecial.woff2",
            "Assets/web_overlay/fonts/FeiHuaSongTi-2.ttf",
            "Assets/web_overlay/fonts/happy-times-at-the-ikob-2.otf",
            "Assets/fonts/SourceHanSansCN-Bold.ttf",
            "Assets/fonts/ChillJinshuSongPro_Soft.otf",
        ] {
            assert!(store.exists(kept), "运行时字体不应被误删: {kept}");
        }
        assert!(!store.exists("Assets/fonts/SourceHanSansLite.ttf"));
        assert!(!store.exists("Assets/fonts/CompletelyUnusedFont.otf"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn pack_web_assets_detects_custom_webp_splash_logo_and_prefixless_fallback() {
        let base = std::env::temp_dir().join(format!(
            "saki_web_packer_custom_splash_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);

        // 1. saki.config.json 配置自定义 .webp splash.logo_path（省略 Assets/ 前缀也能通过候选路径命中）
        let out_custom = base.join("web_custom");
        let sources_custom = vec![
            WebAssetSource::InMemory {
                logical_path: "saki.config.json".into(),
                bytes: br#"{"version":1,"splash":{"logo_path":"brand/custom_splash.webp"}}"#
                    .to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/images/brand/custom_splash.webp".into(),
                bytes: b"RIFF____WEBP".to_vec(),
            },
            WebAssetSource::InMemory {
                logical_path: "Assets/images/studio_logo.png".into(),
                bytes: b"PNG_FALLBACK".to_vec(),
            },
        ];
        let opts = WebPackOptions {
            game_name: "SplashCustom".into(),
            display_name: "自定义开场图".into(),
            ..Default::default()
        };
        let manifest_custom = pack_web_assets(sources_custom, &out_custom, &opts).unwrap();
        assert_eq!(
            manifest_custom.splash_logo.as_deref(),
            Some("Assets/images/brand/custom_splash.webp")
        );

        // 2. 无 saki.config.json 时，兜底命中无 assets/ 前缀的 .webp 启动图
        let out_fallback = base.join("web_fallback");
        let sources_fallback = vec![WebAssetSource::InMemory {
            logical_path: "images/studio_logo.webp".into(),
            bytes: b"RIFF____WEBP".to_vec(),
        }];
        let manifest_fallback = pack_web_assets(sources_fallback, &out_fallback, &opts).unwrap();
        assert_eq!(
            manifest_fallback.splash_logo.as_deref(),
            Some("images/studio_logo.webp")
        );

        let _ = fs::remove_dir_all(&base);
    }
}
