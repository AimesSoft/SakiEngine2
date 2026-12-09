//! SakiEngine `.sks` 场景语义模块：
//! - `SksAssetIndex`：统一扫描 `images/` 任意子目录的无后缀资源索引（文件重名直接报错），并兼容 `Assets/` 虚拟根与 `gui/`、`movies/`、`music/`/`sound/`/`voice/`；
//! - 角色两层差分组合与槽位合并（精准对齐原版 `CharacterLayerParser` + `CharacterExpressionLayers`）；
//! - `poses.sks` 视口高度比例缩放与 `anchor=auto` 自动站位重排；
//! - `animation.sks` 相对偏移关键帧到 `AtlStmt` 的精确转换；
//! - `fx` 场景滤镜（`dreamy`/`blur`/`nostalgic`/`snowmosaic`）、`anime` WebP 动图叠加与 `shake` 震动状态机。

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use saki_assets::AssetStore;
use saki_script::{
    AtlStmt, CharacterExpressionLayers, Expr, SksAnimationDecl, SksCharacterDecl, SksPoseDecl,
};

use crate::{
    BlendMode, LayerSource, MatrixColor, PosCoord, ResolvedLayer, SceneObject, TransformState,
    TransitionKind, parse_hex_color,
};

// ==================== 1. SKS 滤镜 / 动图 / 震动状态 ====================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SceneFilterKind {
    Dreamy,
    Blur,
    Nostalgic,
    SnowMosaic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterAnimKind {
    None,
    Pulse,
    Fade,
    Wave,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SceneFilterState {
    pub kind: SceneFilterKind,
    pub intensity: f32,
    pub animation: FilterAnimKind,
    pub duration: f32,
    pub color: Option<[f32; 4]>,
    pub elapsed: f32,
}

impl SceneFilterState {
    pub fn parse(filter_str: &str) -> Option<Self> {
        let parts: Vec<&str> = filter_str.split_whitespace().collect();
        let first = parts.first()?.to_ascii_lowercase();
        let kind = match first.as_str() {
            "dreamy" => SceneFilterKind::Dreamy,
            "blur" => SceneFilterKind::Blur,
            "nostalgic" => SceneFilterKind::Nostalgic,
            "snowmosaic" | "snow_mosaic" | "snow" => SceneFilterKind::SnowMosaic,
            _ => return None,
        };
        let mut intensity = 0.5f32;
        let mut animation = FilterAnimKind::Pulse;
        let mut duration = 3.0f32;
        let mut color = None;
        for &part in &parts[1..] {
            if let Some(v) = part.strip_prefix("intensity:") {
                if let Ok(n) = v.parse::<f32>() {
                    intensity = n.clamp(0.0, 1.0);
                }
            } else if let Some(v) = part.strip_prefix("animation:") {
                animation = match v.to_ascii_lowercase().as_str() {
                    "pulse" => FilterAnimKind::Pulse,
                    "fade" => FilterAnimKind::Fade,
                    "wave" => FilterAnimKind::Wave,
                    "none" => FilterAnimKind::None,
                    _ => animation,
                };
            } else if let Some(v) = part.strip_prefix("duration:") {
                if let Ok(n) = v.parse::<f32>() {
                    if n > 0.0 {
                        duration = n;
                    }
                }
            } else if let Some(v) = part
                .strip_prefix("color:")
                .or_else(|| part.strip_prefix("basecolor:"))
            {
                let hex = v
                    .strip_prefix("0x")
                    .or_else(|| v.strip_prefix("0X"))
                    .map(|h| format!("#{h}"))
                    .unwrap_or_else(|| {
                        if v.starts_with('#') {
                            v.to_string()
                        } else {
                            format!("#{v}")
                        }
                    });
                color = parse_hex_color(&hex).or(color);
            }
        }
        Some(Self {
            kind,
            intensity,
            animation,
            duration,
            color,
            elapsed: 0.0,
        })
    }

    pub fn tick(&mut self, dt: f32) {
        self.elapsed += dt.max(0.0);
    }

    pub fn sample_intensity(&self) -> f32 {
        let phase = if self.duration > 0.01 {
            (self.elapsed / self.duration) % 1.0
        } else {
            0.5
        };
        let factor = match self.animation {
            FilterAnimKind::None => 1.0,
            FilterAnimKind::Fade => phase.clamp(0.0, 1.0),
            FilterAnimKind::Pulse => {
                0.3 + 0.7 * (1.0 + (phase * std::f32::consts::TAU).sin()) * 0.5
            }
            FilterAnimKind::Wave => {
                0.35 + 0.65 * (1.0 + (phase * std::f32::consts::TAU * 2.0).sin()) * 0.5
            }
        };
        (self.intensity * factor).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnimeOverlayState {
    pub name: String,
    pub path: String,
    pub looping: bool,
    pub keep: bool,
    pub elapsed: f32,
    pub timer: Option<f32>,
    pub finished: bool,
}

impl AnimeOverlayState {
    pub fn tick(&mut self, dt: f32) -> bool {
        self.elapsed += dt.max(0.0);
        if let Some(t) = self.timer {
            if self.elapsed >= t && !self.keep {
                self.finished = true;
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShakeState {
    pub duration: f32,
    pub elapsed: f32,
    pub intensity: f32,
    /// `"background"` / `"all"` / `"character"`
    pub target: String,
}

impl ShakeState {
    pub fn tick(&mut self, dt: f32) -> bool {
        self.elapsed += dt.max(0.0);
        self.elapsed < self.duration
    }

    pub fn sample_offset(&self) -> [f32; 2] {
        if self.duration <= 0.001 {
            return [0.0, 0.0];
        }
        let p = (self.elapsed / self.duration).clamp(0.0, 1.0);
        let decay = 1.0 - p;
        let freq = 38.0;
        let dx = (self.elapsed * freq).sin() * self.intensity * decay;
        let dy = (self.elapsed * freq * 1.37 + 1.1).cos() * self.intensity * 0.65 * decay;
        [dx, dy]
    }
}

// ==================== 2. SKS 无后缀资源索引与角色多层解析 ====================

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SksCharacterLayerSet {
    pub poses: Vec<String>,
    pub expressions: Vec<String>,
    pub overlays: Vec<String>,
}

pub fn natural_token_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let (mut i, mut j) = (0usize, 0usize);
    while i < ab.len() && j < bb.len() {
        let ad = ab[i].is_ascii_digit();
        let bd = bb[j].is_ascii_digit();
        if ad && bd {
            let i0 = i;
            while i < ab.len() && ab[i].is_ascii_digit() {
                i += 1;
            }
            let j0 = j;
            while j < bb.len() && bb[j].is_ascii_digit() {
                j += 1;
            }
            let na = &a[i0..i];
            let nb = &b[j0..j];
            let ord = match (na.parse::<u128>(), nb.parse::<u128>()) {
                (Ok(x), Ok(y)) => x.cmp(&y),
                _ => na.cmp(nb),
            };
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
            let len_ord = na.len().cmp(&nb.len());
            if len_ord != std::cmp::Ordering::Equal {
                return len_ord;
            }
        } else {
            let ca = ab[i].to_ascii_lowercase();
            let cb = bb[j].to_ascii_lowercase();
            if ca != cb {
                return ca.cmp(&cb);
            }
            i += 1;
            j += 1;
        }
    }
    ab.len().cmp(&bb.len()).then_with(|| a.cmp(b))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateImageAsset {
    /// 冲突的小写无扩展名文件名（stem），如 `"kurokajitsu"`
    pub stem: String,
    /// 所有冲突的图片逻辑路径（已排序去重），如 `["Assets/images/backgrounds/foo.webp", "Assets/images/cg/foo.png"]`
    pub paths: Vec<String>,
}

/// 将 `images/` 下的重名图片冲突格式化为清晰的多行中文错误信息。
pub fn format_duplicate_image_errors(dups: &[DuplicateImageAsset]) -> String {
    if dups.is_empty() {
        return String::new();
    }
    let mut lines = Vec::with_capacity(dups.len() * 3 + 1);
    lines.push(format!(
        "images/ 目录下存在 {} 处重名图片文件（同一文件名不允许跨子目录或以不同扩展名重复存在，请重命名或删除重复文件）：",
        dups.len()
    ));
    for dup in dups {
        lines.push(format!("  - 冲突文件名「{}」：", dup.stem));
        for p in &dup.paths {
            lines.push(format!("      * {p}"));
        }
    }
    lines.join("\n")
}

#[derive(Debug, Clone, Default)]
pub struct SksAssetIndex {
    /// 规范化去扩展名后的相对路径（小写） -> 真实 `AssetStore` 逻辑路径
    /// 例如 `"images/backgrounds/bg-school"` -> `"Assets/images/backgrounds/bg-school.webp"`
    by_rel_stem: HashMap<String, String>,
    /// 所有位于 `images/` 任意子目录下的受支持图片文件：小写无扩展名文件名（stem） -> 逻辑路径
    images_by_stem: HashMap<String, String>,
    /// 按类别（`"backgrounds"`, `"characters"`, `"cg"`, `"items"`, `"anime"`, `"music"`, `"sound"`, `"voice"`, `"movies"`）分组的 `(stem_lower, full_path)`
    by_category: HashMap<String, Vec<(String, String)>>,
    /// 角色 ID（小写） -> 可用磁盘图层 token 列表（已排序）
    character_layers: HashMap<String, Vec<String>>,
    /// 角色特定姿势附加图层规则（由 `ProjectConfig.character_pose_overlays` 注入，key 为角色资源 ID 小写）
    pub pose_overlays: BTreeMap<String, Vec<saki_assets::PoseOverlayConfig>>,
}

fn prefer_logical_path(existing: &str, candidate: &str) -> bool {
    let existing_has_assets = existing.to_ascii_lowercase().starts_with("assets/");
    let cand_has_assets = candidate.to_ascii_lowercase().starts_with("assets/");
    if cand_has_assets != existing_has_assets {
        return cand_has_assets;
    }
    let existing_has_upper = existing.bytes().any(|b| b.is_ascii_uppercase());
    let cand_has_upper = candidate.bytes().any(|b| b.is_ascii_uppercase());
    if cand_has_upper != existing_has_upper {
        return cand_has_upper;
    }
    candidate < existing
}

fn image_ext_priority(ext: &str) -> u8 {
    match ext {
        "webp" => 5,
        "gif" => 4,
        "png" => 3,
        "jpg" | "jpeg" => 2,
        "avif" => 1,
        _ => 0,
    }
}

fn is_anime_movie_image_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".webp")
        || lower.ends_with(".gif")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".avif")
}

fn is_video_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".mp4")
        || lower.ends_with(".webm")
        || lower.ends_with(".mkv")
        || lower.ends_with(".mov")
}

fn audio_ext_priority(ext: &str) -> u8 {
    match ext {
        "ogg" => 5,
        "flac" => 4,
        "wav" => 3,
        "mp3" => 2,
        "m4a" => 1,
        _ => 0,
    }
}

fn video_ext_priority(ext: &str) -> u8 {
    match ext {
        "mp4" => 4,
        "webm" => 3,
        "mkv" => 2,
        "mov" => 1,
        _ => 0,
    }
}

impl SksAssetIndex {
    /// 列出已索引的全部 SKS 背景逻辑名称（已去重排序）。
    pub fn list_background_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .by_category
            .get("backgrounds")
            .map(|list| list.iter().map(|(stem, _)| stem.clone()).collect())
            .unwrap_or_default();
        names.sort();
        names.dedup();
        names
    }

    /// 按 `resource_id` 只读列举 SKS 角色可用图层（`pose*`、一层表情、以及 `--*` 二层差分）。
    pub fn list_character_layers(&self) -> BTreeMap<String, SksCharacterLayerSet> {
        let mut out = BTreeMap::new();
        for (res_id, tokens) in &self.character_layers {
            let mut set = SksCharacterLayerSet::default();
            for tok in tokens {
                if tok.starts_with("--") {
                    if !set.overlays.contains(tok) {
                        set.overlays.push(tok.clone());
                    }
                } else if tok == "hat" || tok.ends_with("-foreground") {
                    continue;
                } else if tok.starts_with("pose") {
                    if !set.poses.contains(tok) {
                        set.poses.push(tok.clone());
                    }
                } else if !tok.starts_with('-') && !set.expressions.contains(tok) {
                    set.expressions.push(tok.clone());
                }
            }
            set.poses.sort_by(|a, b| natural_token_cmp(a, b));
            set.expressions.sort_by(|a, b| natural_token_cmp(a, b));
            set.overlays.sort_by(|a, b| natural_token_cmp(a, b));
            out.insert(res_id.clone(), set);
        }
        out
    }

    /// 汇总 `by_category["cg"]` 下的单图 CG 与 `<cg_id>-pose*`/`<cg_id>-<variant>` 多层差分 CG 分组。
    pub fn list_cg_groups(&self) -> Vec<(String, Vec<String>)> {
        let Some(list) = self.by_category.get("cg") else {
            return Vec::new();
        };
        let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (sub_stem, _) in list {
            let fname = sub_stem.rsplit('/').next().unwrap_or(sub_stem);
            if fname.is_empty() {
                continue;
            }
            if let Some(dash) = fname.find('-') {
                let cg_id = &fname[..dash];
                let suffix = &fname[dash + 1..];
                if cg_id.is_empty() || suffix.is_empty() {
                    continue;
                }
                let entry = grouped.entry(cg_id.to_string()).or_default();
                let item = if suffix == "pose1" || suffix == "base" {
                    cg_id.to_string()
                } else if suffix.starts_with('-') {
                    format!("{cg_id} -{suffix}")
                } else {
                    format!("{cg_id} {suffix}")
                };
                if !entry.contains(&item) {
                    entry.push(item);
                }
            } else {
                let entry = grouped.entry(fname.to_string()).or_default();
                let item = fname.to_string();
                if !entry.contains(&item) {
                    entry.push(item);
                }
            }
        }
        for (cg_id, vals) in &mut grouped {
            vals.sort_by(|a, b| {
                let a_is_base = a == cg_id;
                let b_is_base = b == cg_id;
                b_is_base
                    .cmp(&a_is_base)
                    .then_with(|| natural_token_cmp(a, b))
            });
        }
        merge_letter_suffix_cg_groups(&mut grouped);
        grouped.into_iter().collect()
    }

    /// 判断 `cg_id` 是否命中 `by_category["cg"]` 中的 SKS CG 资源。
    pub fn has_cg(&self, cg_id: &str) -> bool {
        let id = cg_id.trim().to_ascii_lowercase();
        if id.is_empty() {
            return false;
        }
        let Some(list) = self.by_category.get("cg") else {
            return false;
        };
        let prefix = format!("{id}-");
        list.iter().any(|(sub_stem, _)| {
            let fname = sub_stem.rsplit('/').next().unwrap_or(sub_stem);
            fname == id || fname.starts_with(&prefix)
        })
    }
    /// 构建 SKS 资源索引并校验 `images/` 任意子目录下是否存在重名图片（忽略 `Assets/` 虚拟根别名）。
    pub fn try_build_from_store(assets: &dyn AssetStore) -> Result<Self, Vec<DuplicateImageAsset>> {
        let files = assets.list_files();
        Self::try_build_from_file_list(&files)
    }

    /// 使用调用方已枚举的文件列表构建 SKS 资源索引，避免初始化期多次全盘递归扫描目录。
    pub fn try_build_from_file_list(files: &[String]) -> Result<Self, Vec<DuplicateImageAsset>> {
        let (index, duplicates) = Self::build_from_file_list_internal(files);
        if !duplicates.is_empty() {
            return Err(duplicates);
        }
        Ok(index)
    }

    /// 构建 SKS 资源索引的兼容包装（存在重名图片时按排序首项兜底，新代码请使用 [`Self::try_build_from_store`]）。
    pub fn build_from_store(assets: &dyn AssetStore) -> Self {
        let files = assets.list_files();
        Self::build_from_file_list_internal(&files).0
    }

    fn build_from_file_list_internal(files: &[String]) -> (Self, Vec<DuplicateImageAsset>) {
        let mut index = Self::default();
        let mut best_prio: HashMap<String, u8> = HashMap::new();
        let mut char_layer_sets: BTreeMap<String, Vec<String>> = BTreeMap::new();
        // 去重 `Assets/` 虚拟根别名：`norm_full`（小写、不含 `assets/` 前缀、含扩展名）-> 选定逻辑路径
        let mut unique_images: BTreeMap<String, String> = BTreeMap::new();

        for rel in files {
            let norm = rel.replace('\\', "/").trim_start_matches('/').to_string();
            let lower = norm.to_ascii_lowercase();
            let Some(dot) = lower.rfind('.') else {
                continue;
            };
            if lower.rfind('/').is_some_and(|s| dot <= s) {
                continue;
            }
            let ext = &lower[dot + 1..];
            let img_prio = image_ext_priority(ext);
            let prio = img_prio
                .max(audio_ext_priority(ext))
                .max(video_ext_priority(ext));
            if prio == 0 {
                continue;
            }

            let norm_full = lower.strip_prefix("assets/").unwrap_or(&lower);
            let stem_full = &lower[..dot];
            // 剥去可能的前导 `assets/` 前缀，生成标准逻辑键
            let stripped = stem_full.strip_prefix("assets/").unwrap_or(stem_full);
            let fname_stem = stripped.rsplit('/').next().unwrap_or(stripped);
            if fname_stem.is_empty() {
                continue;
            }

            // 所有位于 `images/` 下的受支持图片先按 `norm_full` 合并虚拟根别名，再统一建索引与查重
            if img_prio > 0 && norm_full.starts_with("images/") {
                unique_images
                    .entry(norm_full.to_string())
                    .and_modify(|existing| {
                        if prefer_logical_path(existing, &norm) {
                            *existing = norm.clone();
                        }
                    })
                    .or_insert(norm);
                continue;
            }

            // 非 `images/` 资源（`gui/`、`music/`、`sound/`、`voice/`、`movies/` 等）保持原有扩展名优先级逻辑，
            // 同优先级下优先保留带 `Assets/` 前缀/原始大小写的逻辑路径，避免虚拟根别名覆盖
            let should_update = match best_prio.get(stripped) {
                None => true,
                Some(&old) if prio > old => true,
                Some(&old) if prio == old => index
                    .by_rel_stem
                    .get(stripped)
                    .is_none_or(|existing| prefer_logical_path(existing, &norm)),
                _ => false,
            };
            if should_update {
                best_prio.insert(stripped.to_string(), prio);
                index.by_rel_stem.insert(stripped.to_string(), norm.clone());
            }

            let (cat, sub_stem) = if let Some(s) = stripped.strip_prefix("music/") {
                (Some("music"), s)
            } else if let Some(s) = stripped.strip_prefix("sound/") {
                (Some("sound"), s)
            } else if let Some(s) = stripped.strip_prefix("voice/") {
                (Some("voice"), s)
            } else if let Some(s) = stripped.strip_prefix("movies/") {
                (Some("movies"), s)
            } else if let Some(s) = stripped.strip_prefix("videos/") {
                (Some("movies"), s)
            } else {
                (None, "")
            };

            if let Some(c) = cat {
                let is_vid = video_ext_priority(ext) > 0;
                let list = index.by_category.entry(c.to_string()).or_default();
                if let Some(existing) = list.iter_mut().find(|(k, p)| {
                    k == sub_stem && (c != "movies" || is_video_path(p) == is_vid)
                }) {
                    if should_update {
                        existing.1 = norm.clone();
                    }
                } else {
                    list.push((sub_stem.to_string(), norm.clone()));
                }
            }
        }

        // 统一索引去重后的 `images/` 图片，并检测任意跨目录/跨扩展名重名冲突
        let mut stem_paths: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (norm_full, norm_path) in &unique_images {
            let Some(dot) = norm_full.rfind('.') else {
                continue;
            };
            let ext = &norm_full[dot + 1..];
            let prio = image_ext_priority(ext);
            let stripped = &norm_full[..dot];
            let fname_stem = stripped.rsplit('/').next().unwrap_or(stripped);
            if fname_stem.is_empty() {
                continue;
            }

            stem_paths
                .entry(fname_stem.to_string())
                .or_default()
                .push(norm_path.clone());

            let should_update = best_prio.get(stripped).is_none_or(|&old| prio >= old);
            if should_update {
                best_prio.insert(stripped.to_string(), prio);
                index
                    .by_rel_stem
                    .insert(stripped.to_string(), norm_path.clone());
            }

            // 保留子目录分类元数据（画廊 / CG 鉴赏 / Studio 素材库）
            let (cat, sub_stem) = if let Some(s) = stripped.strip_prefix("images/backgrounds/") {
                (Some("backgrounds"), s)
            } else if let Some(s) = stripped.strip_prefix("images/bg/") {
                (Some("backgrounds"), s)
            } else if let Some(s) = stripped.strip_prefix("images/characters/") {
                (Some("characters"), s)
            } else if let Some(s) = stripped.strip_prefix("images/cg/") {
                (Some("cg"), s)
            } else if let Some(s) = stripped.strip_prefix("images/items/") {
                (Some("items"), s)
            } else if let Some(s) = stripped.strip_prefix("images/anime/") {
                (Some("anime"), s)
            } else {
                (None, "")
            };

            if let Some(c) = cat {
                let list = index.by_category.entry(c.to_string()).or_default();
                if let Some(existing) = list.iter_mut().find(|(k, _)| k == sub_stem) {
                    if should_update {
                        existing.1 = norm_path.clone();
                    }
                } else {
                    list.push((sub_stem.to_string(), norm_path.clone()));
                }
            }

            // 全 `images/` 自动发现多层立绘（文件名含 `-`，不限于 `images/characters/`）
            if let Some(dash) = fname_stem.find('-') {
                let res_id = &fname_stem[..dash];
                let layer_part = &fname_stem[dash + 1..];
                if !res_id.is_empty() && !layer_part.is_empty() {
                    let entry = char_layer_sets.entry(res_id.to_string()).or_default();
                    let token = if layer_part.starts_with('-') {
                        format!("-{layer_part}")
                    } else {
                        layer_part.to_string()
                    };
                    if !entry.contains(&token) {
                        entry.push(token);
                    }
                }
            }
        }

        let mut duplicates = Vec::new();
        for (stem, mut paths) in stem_paths {
            paths.sort();
            paths.dedup();
            if let Some(first) = paths.first() {
                index.images_by_stem.insert(stem.clone(), first.clone());
            }
            if paths.len() >= 2 {
                duplicates.push(DuplicateImageAsset { stem, paths });
            }
        }

        for list in index.by_category.values_mut() {
            list.sort_by(|a, b| a.0.cmp(&b.0));
        }
        for (k, mut v) in char_layer_sets {
            v.sort();
            index.character_layers.insert(k, v);
        }
        (index, duplicates)
    }

    pub fn find_by_rel_stem(&self, rel_without_ext: &str) -> Option<&str> {
        let key = rel_without_ext
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_ascii_lowercase();
        let stripped = key.strip_prefix("assets/").unwrap_or(&key);
        if let Some(p) = self.by_rel_stem.get(stripped) {
            return Some(p.as_str());
        }
        let with_images = format!("images/{stripped}");
        self.by_rel_stem.get(&with_images).map(String::as_str)
    }

    fn lookup_image_stem(&self, stem: &str) -> Option<&str> {
        let lower = stem.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        if let Some(p) = self.images_by_stem.get(&lower) {
            return Some(p.as_str());
        }
        let dash = lower.replace(' ', "-");
        if dash != lower {
            if let Some(p) = self.images_by_stem.get(&dash) {
                return Some(p.as_str());
            }
        }
        let under = lower.replace(' ', "_");
        if under != lower && under != dash {
            if let Some(p) = self.images_by_stem.get(&under) {
                return Some(p.as_str());
            }
        }
        None
    }

    fn lookup_images_by_stem_variants(&self, target: &str) -> Option<&str> {
        if target.is_empty() {
            return None;
        }
        let dash = target.replace(' ', "-");
        let under = target.replace(' ', "_");
        let no_bg_dash = dash.strip_prefix("bg-").unwrap_or(&dash);
        let no_bg_under = under.strip_prefix("bg_").unwrap_or(&under);
        let bg_dash = format!("bg-{no_bg_dash}");
        let bg_under = format!("bg_{no_bg_under}");

        for cand in [
            target,
            dash.as_str(),
            under.as_str(),
            no_bg_dash,
            no_bg_under,
            bg_dash.as_str(),
            bg_under.as_str(),
        ] {
            if !cand.is_empty() {
                if let Some(p) = self.images_by_stem.get(cand) {
                    return Some(p.as_str());
                }
            }
        }
        None
    }

    /// 统一在 `images/` 任意子目录中查找图片（兼容显式子路径、`bg-`/`bg_` 前缀变体与空格转连字符/下划线）。
    pub fn find_image(&self, raw_name: &str) -> Option<&str> {
        let name = raw_name
            .trim()
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_ascii_lowercase();
        if name.is_empty() {
            return None;
        }

        if name.contains('/') {
            let rel = name.strip_prefix("assets/").unwrap_or(&name);
            let rel = rel.strip_prefix("images/").unwrap_or(rel);
            if rel.is_empty() || rel.ends_with('/') {
                return None;
            }
            let rel_dash = rel.replace(' ', "-");
            let rel_under = rel.replace(' ', "_");
            for cand in [rel_dash.as_str(), rel_under.as_str(), rel] {
                let key = format!("images/{cand}");
                if let Some(p) = self.by_rel_stem.get(&key) {
                    return Some(p.as_str());
                }
            }
            if let Some(last) = rel.rsplit('/').next().filter(|s| !s.is_empty()) {
                if let Some(p) = self.lookup_images_by_stem_variants(last) {
                    return Some(p);
                }
            }
            return None;
        }

        self.lookup_images_by_stem_variants(&name)
    }

    pub fn find_background(&self, raw_name: &str) -> Option<&str> {
        if let Some(p) = self.find_image(raw_name) {
            return Some(p);
        }
        // 未命中 `images/` 时回退至 `gui/` 目录（例如 `title` 命中 `Assets/gui/title.webp`）
        let name = raw_name
            .trim()
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_ascii_lowercase();
        if name.is_empty() {
            return None;
        }
        let name = name.strip_prefix("assets/").unwrap_or(&name);
        let name = name.strip_prefix("gui/").unwrap_or(name);
        if name.is_empty() {
            return None;
        }
        let dash = name.replace(' ', "-");
        let under = name.replace(' ', "_");
        for cand in [
            format!("gui/{dash}"),
            format!("gui/{under}"),
            format!("gui/{name}"),
        ] {
            if let Some(p) = self.by_rel_stem.get(&cand) {
                return Some(p.as_str());
            }
        }
        None
    }

    pub fn find_anime(&self, raw_name: &str) -> Option<&str> {
        let name = raw_name
            .trim()
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_ascii_lowercase();
        if name.is_empty() {
            return None;
        }
        // 1. 优先查 `movies/` 目录下的动图资源（保留 `Assets/movies/smoke.webp`，排除视频）
        if let Some(list) = self.by_category.get("movies") {
            let stripped = name.strip_prefix("assets/").unwrap_or(&name);
            let stripped = stripped
                .strip_prefix("movies/")
                .or_else(|| stripped.strip_prefix("videos/"))
                .unwrap_or(stripped);
            let s_dash = stripped.replace(' ', "-");
            let s_under = stripped.replace(' ', "_");
            for cand in [stripped, s_dash.as_str(), s_under.as_str()] {
                if cand.is_empty() {
                    continue;
                }
                if let Some((_, p)) = list.iter().find(|(k, p)| {
                    (k == cand || k.ends_with(&format!("/{cand}")))
                        && is_anime_movie_image_path(p)
                }) {
                    return Some(p.as_str());
                }
            }
        }
        // 2. 通过 `find_image` 覆盖整个 `images/` 任意子目录
        if let Some(p) = self.find_image(raw_name).filter(|p| !is_video_path(p)) {
            return Some(p);
        }
        // 3. 兜底查其他非视频逻辑路径
        let dash = name.replace(' ', "-");
        let under = name.replace(' ', "_");
        self.find_by_rel_stem(&name)
            .or_else(|| self.find_by_rel_stem(&dash))
            .or_else(|| self.find_by_rel_stem(&under))
            .filter(|p| !is_video_path(p))
    }

    pub fn find_movie(&self, raw_name: &str) -> Option<&str> {
        let cleaned = raw_name.trim().replace('\\', "/").to_ascii_lowercase();
        let no_ext = match cleaned.rfind('.') {
            Some(i) => &cleaned[..i],
            None => cleaned.as_str(),
        };
        if let Some(list) = self.by_category.get("movies") {
            if let Some((_, p)) = list
                .iter()
                .find(|(k, p)| {
                    (k == no_ext || k.ends_with(&format!("/{no_ext}"))) && is_video_path(p)
                })
            {
                return Some(p.as_str());
            }
        }
        if let Some(p) = self.find_by_rel_stem(no_ext) {
            return Some(p);
        }
        if let Some(list) = self.by_category.get("movies") {
            if let Some((_, p)) = list
                .iter()
                .find(|(k, _)| k == no_ext || k.ends_with(&format!("/{no_ext}")))
            {
                return Some(p.as_str());
            }
        }
        None
    }

    /// 判断 `resource_id` 是否命中 `images/items/` 物件特写目录。
    pub fn is_item(&self, resource_id: &str) -> bool {
        let res_lower = resource_id.trim().to_ascii_lowercase();
        if res_lower.is_empty() {
            return false;
        }
        if self
            .find_by_rel_stem(&format!("images/items/{res_lower}"))
            .is_some()
        {
            return true;
        }
        let suffix = format!("/{res_lower}");
        self.by_category.get("items").is_some_and(|list| {
            list.iter()
                .any(|(k, _)| k == &res_lower || k.ends_with(&suffix))
        })
    }

    pub fn find_audio(&self, channel: &str, raw_name: &str) -> Option<&str> {
        let cleaned = raw_name.trim().replace('\\', "/").to_ascii_lowercase();
        let no_ext = match cleaned.rfind('.') {
            Some(i) => &cleaned[..i],
            None => cleaned.as_str(),
        };
        if let Some(p) = self.find_by_rel_stem(no_ext) {
            return Some(p);
        }
        let cat = match channel {
            "music" => "music",
            "voice" => "voice",
            _ => "sound",
        };
        if let Some(list) = self.by_category.get(cat) {
            if let Some((_, p)) = list
                .iter()
                .find(|(k, _)| k == no_ext || k.ends_with(&format!("/{no_ext}")))
            {
                return Some(p.as_str());
            }
        }
        None
    }

    /// 按 SKS 规则解析角色多图层（统一在 `images/` 任意子目录查找 `<res>-<pose>`、两层差分 `--`、前景层、配置附加层与单图兜底）。
    pub fn resolve_character_layers(
        &self,
        resource_id: &str,
        pose: Option<&str>,
        expression: Option<&str>,
    ) -> Vec<ResolvedLayer> {
        let res_lower = resource_id.trim().to_ascii_lowercase();
        if res_lower.is_empty() || res_lower == "narrator" {
            return Vec::new();
        }

        // 1. 无 pose/expression 且未发现多层立绘时，直接匹配 `images/` 任意子目录中的单图道具/角色
        if pose.is_none()
            && expression.is_none()
            && !self.character_layers.contains_key(&res_lower)
        {
            if let Some(single_path) = self.lookup_image_stem(&res_lower) {
                return vec![make_plain_layer(single_path, false)];
            }
        }

        let avail = self
            .character_layers
            .get(&res_lower)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut layers: Vec<(usize, ResolvedLayer)> = Vec::new();

        // 2. 底层 pose
        let mut actual_pose = pose.unwrap_or("pose1").to_ascii_lowercase();
        let mut pose_path = self.lookup_image_stem(&format!("{res_lower}-{actual_pose}"));
        if pose_path.is_none() {
            if let Some(fallback_pose) = avail.iter().find(|t| {
                !t.starts_with('-')
                    && (t.starts_with("pose") || !t.contains('-'))
                    && !t.ends_with("-foreground")
                    && *t != "hat"
            }) {
                actual_pose = fallback_pose.clone();
                pose_path = self.lookup_image_stem(&format!("{res_lower}-{actual_pose}"));
            }
        }
        if let Some(p) = pose_path {
            layers.push((0, make_plain_layer(p, false)));
        }

        // 3. 多层差分（第一层 `-expr`，第二层 `--overlay` 并兼容回退 `-overlay`）
        let parsed_expr = CharacterExpressionLayers::parse(expression.unwrap_or(""));
        if !parsed_expr.layers.is_empty() {
            for layer in &parsed_expr.layers {
                let expr_name = layer.name.to_ascii_lowercase();
                let found: Option<&str>;
                if layer.level <= 1 {
                    let mut f = self.lookup_image_stem(&format!("{res_lower}-{expr_name}"));
                    // 第一层缺图时回退首个可用非 pose 差分
                    if f.is_none() {
                        if let Some(def_tok) = avail.iter().find(|t| {
                            !t.starts_with('-')
                                && !t.starts_with("pose")
                                && *t != "hat"
                                && !t.ends_with("-foreground")
                        }) {
                            f = self.lookup_image_stem(&format!("{res_lower}-{def_tok}"));
                        }
                    }
                    found = f;
                } else {
                    let dashes = "-".repeat(layer.level);
                    let canonical = format!("{res_lower}{dashes}{expr_name}");
                    let legacy = format!("{res_lower}-{expr_name}");
                    found = self
                        .lookup_image_stem(&canonical)
                        .or_else(|| self.lookup_image_stem(&legacy));
                }
                if let Some(p) = found {
                    layers.push((layer.level, make_plain_layer(p, false)));
                }
            }
        } else if pose_path.is_some() {
            // 未指定表情且有立绘 pose，尝试找默认第一层差分（若存在且非唯一单图）
            if let Some(def_tok) = avail.iter().find(|t| {
                !t.starts_with('-')
                    && !t.starts_with("pose")
                    && *t != "hat"
                    && !t.ends_with("-foreground")
            }) {
                if let Some(p) = self.lookup_image_stem(&format!("{res_lower}-{def_tok}")) {
                    layers.push((1, make_plain_layer(p, false)));
                }
            }
        }

        // 4. 姿势前景层（`<res>-<pose>-foreground`）
        if let Some(p) = self.lookup_image_stem(&format!("{res_lower}-{actual_pose}-foreground")) {
            layers.push((98, make_plain_layer(p, false)));
        }

        // 5. 可配置的特定姿势附加图层（如帽子/饰品等）
        if let Some(rules) = self.pose_overlays.get(&res_lower) {
            for (idx, rule) in rules.iter().enumerate() {
                let pose_matched = rule.poses.is_empty()
                    || rule
                        .poses
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case(&actual_pose));
                if !pose_matched {
                    continue;
                }
                if let Some(path) = rule.overlay_path.as_deref().filter(|s| !s.is_empty()) {
                    layers.push((99 + idx, make_plain_layer(path, false)));
                } else if !rule.overlay_suffix.is_empty() {
                    let suffix = rule.overlay_suffix.trim().to_ascii_lowercase();
                    if let Some(p) = self.lookup_image_stem(&format!("{res_lower}-{suffix}")) {
                        layers.push((99 + idx, make_plain_layer(p, false)));
                    }
                }
            }
        }

        // 若以上均未命中，兜底查找整个 `images/` 下直接匹配的单图 `<res>`
        if layers.is_empty() {
            if let Some(p) = self.lookup_image_stem(&res_lower) {
                layers.push((0, make_plain_layer(p, false)));
            }
        }

        layers.sort_by_key(|(lvl, _)| *lvl);
        layers.into_iter().map(|(_, l)| l).collect()
    }

    /// 解析 SKS `cg` 命令的全屏插画图层（统一在 `images/` 任意子目录查找，支持差分叠加与回退）。
    pub fn resolve_cg_layers(
        &self,
        resource_id: &str,
        pose: Option<&str>,
        expression: Option<&str>,
    ) -> Vec<ResolvedLayer> {
        let res_lower = resource_id.trim().to_ascii_lowercase();
        if res_lower.is_empty() {
            return Vec::new();
        }

        let mut layers = Vec::new();
        // 1. 尝试在全 `images/` 匹配单张 CG 或 pose 底图
        if let Some(p_tok) = pose {
            let candidate = format!("{res_lower}-{}", p_tok.trim().to_ascii_lowercase());
            if let Some(p) = self.lookup_image_stem(&candidate) {
                layers.push(make_plain_layer(p, true));
            }
        }
        if layers.is_empty() {
            if let Some(p) = self
                .lookup_image_stem(&res_lower)
                .or_else(|| self.lookup_image_stem(&format!("{res_lower}-pose1")))
                .or_else(|| self.lookup_image_stem(&format!("{res_lower}-base")))
            {
                layers.push(make_plain_layer(p, true));
            }
        }
        // 2. 尝试匹配 CG 差分图层
        if let Some(expr_str) = expression {
            let parsed = CharacterExpressionLayers::parse(expr_str);
            for l in &parsed.layers {
                let en = l.name.to_ascii_lowercase();
                let dashes = "-".repeat(l.level);
                let cand_canonical = format!("{res_lower}{dashes}{en}");
                let cand_single = format!("{res_lower}-{en}");
                let cand_under = format!("{res_lower}_{en}");
                if let Some(p) = self
                    .lookup_image_stem(&cand_canonical)
                    .or_else(|| self.lookup_image_stem(&cand_single))
                    .or_else(|| self.lookup_image_stem(&cand_under))
                {
                    layers.push(make_plain_layer(p, true));
                }
            }
        }

        // 3. 若未直接命中，回退到角色多层解析并设为铺满视口
        if layers.is_empty() {
            let mut ch = self.resolve_character_layers(resource_id, pose, expression);
            for l in &mut ch {
                l.fit_to_viewport = true;
            }
            return ch;
        }
        layers
    }
}

/// 将同族单图字母后缀变体（如 `cg004a` + `cg004b`、或 `cg001a..d` 与 `cg001`）归并到同一 CG 分组。
/// 仅当 `<stem><digit><single_ascii_letter>` 存在至少 2 个同族条目（含其它字母变体或 `<stem>` 本体）时合并，
/// 避免把独立单图（如 `cg_intro_01`、`jojo`）误归组。
pub fn merge_letter_suffix_cg_groups(grouped: &mut BTreeMap<String, Vec<String>>) {
    fn letter_variant_stem(key: &str) -> Option<&str> {
        let bytes = key.as_bytes();
        if bytes.len() < 3 {
            return None;
        }
        let last = bytes[bytes.len() - 1];
        let prev = bytes[bytes.len() - 2];
        if last.is_ascii_alphabetic() && prev.is_ascii_digit() {
            Some(&key[..bytes.len() - 1])
        } else {
            None
        }
    }

    let mut stem_members: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in grouped.keys() {
        if let Some(stem) = letter_variant_stem(key) {
            stem_members
                .entry(stem.to_string())
                .or_default()
                .push(key.clone());
        }
    }

    for (stem, members) in stem_members {
        let has_base_group = grouped.contains_key(&stem);
        if members.len() + usize::from(has_base_group) < 2 {
            continue;
        }
        let mut merged = grouped.remove(&stem).unwrap_or_default();
        for member in members {
            if let Some(items) = grouped.remove(&member) {
                for item in items {
                    if !merged.contains(&item) {
                        merged.push(item);
                    }
                }
            }
        }
        merged.sort_by(|a, b| {
            let a_is_base = a == &stem;
            let b_is_base = b == &stem;
            b_is_base
                .cmp(&a_is_base)
                .then_with(|| natural_token_cmp(a, b))
        });
        grouped.insert(stem, merged);
    }
}

fn make_plain_layer(path: &str, fit_to_viewport: bool) -> ResolvedLayer {
    ResolvedLayer {
        source: LayerSource::Image(path.to_string()),
        blend: BlendMode::Normal,
        zoom: 1.0,
        fit_to_viewport,
        crop: None,
        matrixcolor: MatrixColor::default(),
    }
}

// ==================== 3. SKS Pose / Animation / Transition 转换 ====================

/// 将 `poses.sks` 声明转换为 `TransformState` 及是否启用 `anchor=auto` 智能多角色站位（默认 `1280×720` 画布）。
pub fn sks_pose_to_transform(pose: &SksPoseDecl) -> (TransformState, bool) {
    sks_pose_to_transform_for_canvas(pose, [crate::VIRTUAL_WIDTH, crate::VIRTUAL_HEIGHT])
}

/// 按指定虚拟画布/舞台尺寸将 `poses.sks` 声明转换为 `TransformState` 及是否启用 `anchor=auto` 智能多角色站位。
pub fn sks_pose_to_transform_for_canvas(
    pose: &SksPoseDecl,
    _canvas_size: [f32; 2],
) -> (TransformState, bool) {
    let mut tf = TransformState::default();
    let mut auto_pos = false;
    tf.xpos = PosCoord::Fraction(pose.xcenter as f32);
    tf.ypos = PosCoord::Fraction(pose.ycenter as f32);
    match pose.anchor.to_ascii_lowercase().as_str() {
        "center" => {
            tf.xanchor = PosCoord::Fraction(0.5);
            tf.yanchor = PosCoord::Fraction(0.5);
        }
        "topcenter" => {
            tf.xanchor = PosCoord::Fraction(0.5);
            tf.yanchor = PosCoord::Fraction(0.0);
        }
        "topleft" => {
            tf.xanchor = PosCoord::Fraction(0.0);
            tf.yanchor = PosCoord::Fraction(0.0);
        }
        "topright" => {
            tf.xanchor = PosCoord::Fraction(1.0);
            tf.yanchor = PosCoord::Fraction(0.0);
        }
        "centerleft" => {
            tf.xanchor = PosCoord::Fraction(0.0);
            tf.yanchor = PosCoord::Fraction(0.5);
        }
        "centerright" => {
            tf.xanchor = PosCoord::Fraction(1.0);
            tf.yanchor = PosCoord::Fraction(0.5);
        }
        "bottomleft" => {
            tf.xanchor = PosCoord::Fraction(0.0);
            tf.yanchor = PosCoord::Fraction(1.0);
        }
        "bottomright" => {
            tf.xanchor = PosCoord::Fraction(1.0);
            tf.yanchor = PosCoord::Fraction(1.0);
        }
        "auto" => {
            tf.xanchor = PosCoord::Fraction(0.5);
            tf.yanchor = PosCoord::Fraction(0.5);
            // 与原版 Flutter `CharacterAutoDistribution` 严格一致：仅 anchor=auto 且 xcenter==0.5 时加入自动站位
            auto_pos = (pose.xcenter - 0.5).abs() < 1e-4;
        }
        _ => {
            // bottomCenter 默认
            tf.xanchor = PosCoord::Fraction(0.5);
            tf.yanchor = PosCoord::Fraction(1.0);
        }
    }
    // SKS `scale=0` 表示 aspect-fit，`scale>0` 表示占视口高度比例
    tf.viewport_height_scale = Some(pose.scale as f32);
    (tf, auto_pos)
}

/// 将 `animation.sks` 相对偏移关键帧转换为标准 `AtlStmt` 序列（相对 `base` 基准态计算，默认 `1280×720` 画布）。
pub fn sks_animation_to_atl(
    base: &TransformState,
    anim: &SksAnimationDecl,
    repeat_count: Option<i32>,
) -> Vec<AtlStmt> {
    sks_animation_to_atl_with_canvas(
        base,
        anim,
        repeat_count,
        [crate::VIRTUAL_WIDTH, crate::VIRTUAL_HEIGHT],
    )
}

fn map_sks_animation_props(
    base: &TransformState,
    props: &[(String, f64)],
    canvas_size: [f32; 2],
) -> Vec<(&'static str, f64)> {
    let canvas_w = if canvas_size[0] > 0.0 {
        canvas_size[0]
    } else {
        crate::VIRTUAL_WIDTH
    };
    let canvas_h = if canvas_size[1] > 0.0 {
        canvas_size[1]
    } else {
        crate::VIRTUAL_HEIGHT
    };
    let base_x = match base.xpos {
        PosCoord::Fraction(f) => f as f64,
        PosCoord::Pixels(px) => (px / canvas_w) as f64,
    };
    let base_y = match base.ypos {
        PosCoord::Fraction(f) => f as f64,
        PosCoord::Pixels(px) => (px / canvas_h) as f64,
    };
    let base_scale = base.viewport_height_scale.map(|s| s as f64);
    let base_zoom = base.zoom as f64;
    let base_alpha = base.alpha as f64;
    let base_rot = base.rotate as f64;

    let mut out = Vec::with_capacity(props.len());
    for (k, delta) in props {
        match k.to_ascii_lowercase().as_str() {
            "xcenter" | "x" => out.push(("xpos", base_x + delta)),
            "ycenter" | "y" => out.push(("ypos", base_y + delta)),
            "scale" => {
                if let Some(bs) = base_scale {
                    let target = if bs > 0.0 {
                        (bs + delta).max(0.05)
                    } else {
                        (1.0 + delta).max(0.05)
                    };
                    out.push(("viewport_height_scale", target));
                } else {
                    out.push(("zoom", (base_zoom + delta).max(0.05)));
                }
            }
            "alpha" => out.push(("alpha", (base_alpha + delta).clamp(0.0, 1.0))),
            "rotation" | "rotate" => out.push(("rotate", base_rot + delta)),
            "reveal" | "reveal_bottom" | "revealbottom" => {
                out.push(("reveal_bottom", delta.clamp(0.0, 1.0)))
            }
            "maskreveal" | "mask_reveal" => out.push(("mask_reveal", delta.clamp(0.0, 1.0))),
            _ => {}
        }
    }
    out
}

/// 按指定虚拟画布/舞台尺寸将 `animation.sks` 相对偏移关键帧转换为标准 `AtlStmt` 序列。
///
/// 属性语义（对齐 `GameScript/configs/animation.sks` 与原版 `AnimationConfigParser`）：
/// - `xcenter` / `x`、`ycenter` / `y`：归一化坐标增量，叠加到 `base` 位置；
/// - `scale`：叠加到 `viewport_height_scale`（或 `zoom`）；
/// - `alpha`：叠加到 `base.alpha` 并钳制到 `0.0..=1.0`；
/// - `rotation` / `rotate`：弧度制旋转增量（如 `3.141593` = π 表示上下翻转），叠加到 `base.rotate`；
/// - `reveal`：自底向上裁切揭示目标进度（`0.0..=1.0`，如 `reveal+0` -> `linear 1.2 reveal+1`）；
/// - `maskReveal`：剪影去蒙版揭示目标进度（`0.0..=1.0`，如 `ease 0.65 maskReveal+1`）。
pub fn sks_animation_to_atl_with_canvas(
    base: &TransformState,
    anim: &SksAnimationDecl,
    repeat_count: Option<i32>,
    canvas_size: [f32; 2],
) -> Vec<AtlStmt> {
    let map_props = |props: &[(String, f64)]| -> Vec<(String, Expr)> {
        map_sks_animation_props(base, props, canvas_size)
            .into_iter()
            .map(|(k, v)| (k.to_string(), Expr::Float(v)))
            .collect()
    };

    let mut stmts = Vec::new();
    if !anim.preset_properties.is_empty() {
        let props = map_props(&anim.preset_properties);
        if !props.is_empty() {
            stmts.push(AtlStmt::Properties(props));
        }
    }
    for kf in &anim.keyframes {
        if kf.kind == "hold" {
            stmts.push(AtlStmt::Pause(Expr::Float(kf.duration)));
            continue;
        }
        let props = map_props(&kf.properties);
        stmts.push(AtlStmt::Interpolate {
            warper: kf.kind.clone(),
            duration: Expr::Float(kf.duration),
            properties: props,
        });
    }
    if let Some(rc) = repeat_count {
        if rc == 0 || rc < 0 {
            stmts.push(AtlStmt::Repeat(None));
        } else if rc > 1 {
            stmts.push(AtlStmt::Repeat(Some(Expr::Int((rc - 1) as i64))));
        }
    }
    stmts
}

/// 静态求值 `animation.sks` 在指定关键帧结束时的 `TransformState`：
/// - `frame_index == None`：仅应用初始预设（`preset_properties`）；
/// - `frame_index == Some(i)`：依次应用 `preset_properties` 与第 `0..=i` 帧（跳过 `hold` 帧，若 `i` 越界则应用至末帧）。
pub fn eval_sks_animation_frame_with_canvas(
    base: &TransformState,
    anim: &SksAnimationDecl,
    frame_index: Option<usize>,
    canvas_size: [f32; 2],
) -> TransformState {
    let mut tf = base.clone();
    let apply_slice = |state: &mut TransformState, props: &[(String, f64)]| {
        for (k, v) in map_sks_animation_props(base, props, canvas_size) {
            state.apply_property(k, &saki_script::Value::Float(v));
        }
    };
    if !anim.preset_properties.is_empty() {
        apply_slice(&mut tf, &anim.preset_properties);
    }
    if let Some(target_idx) = frame_index {
        for kf in anim.keyframes.iter().take(target_idx.saturating_add(1)) {
            if kf.kind.eq_ignore_ascii_case("hold") {
                continue;
            }
            apply_slice(&mut tf, &kf.properties);
        }
    }
    tf
}

/// 解析 SKS `with <transition>` 转场关键字。
pub fn parse_sks_transition(name: &str) -> Option<TransitionKind> {
    parse_sks_transition_with_aliases(name, &BTreeMap::new())
}

/// 解析 SKS `with <transition>` 转场关键字（支持项目级 `transition_aliases` 映射）。
pub fn parse_sks_transition_with_aliases(
    name: &str,
    aliases: &BTreeMap<String, String>,
) -> Option<TransitionKind> {
    let raw = name.trim();
    let mapped = aliases
        .get(raw)
        .or_else(|| aliases.get(&raw.to_ascii_lowercase()))
        .map(String::as_str)
        .unwrap_or(raw);
    match mapped.trim().to_ascii_lowercase().as_str() {
        "none" => None,
        "fade" => Some(TransitionKind::Fade {
            out_time: 0.4,
            hold_time: 0.0,
            in_time: 0.4,
            color: [0.0, 0.0, 0.0, 1.0],
        }),
        "diss" | "dissolve" => Some(TransitionKind::Dissolve { duration: 0.8 }),
        "wipe" => Some(TransitionKind::Wipe { duration: 1.6 }),
        "blink" | "eyeopen" | "eye" => Some(TransitionKind::Blink { duration: 0.8 }),
        "pixel" | "pix" | "pixelate" | "pixelated" => {
            Some(TransitionKind::Pixel { duration: 0.8 })
        }
        "flash" => Some(TransitionKind::Flash {
            duration: 0.4,
            color: [1.0, 1.0, 1.0, 1.0],
        }),
        "vpunch" => Some(TransitionKind::Vpunch),
        "hpunch" => Some(TransitionKind::Hpunch),
        "squint" => Some(TransitionKind::Squint {
            duration: 0.46,
            close_ratio: 1.0 / 3.0,
            blur_px: 0.0,
        }),
        "body_jolt" => Some(TransitionKind::BodyJolt { duration: 0.28 }),
        "dialogue_shake" => Some(TransitionKind::DialogueShake { duration: 0.36 }),
        "cg_nod_walk" => Some(TransitionKind::CgNodWalk { duration: 1.12 }),
        _ => Some(TransitionKind::Fade {
            out_time: 0.4,
            hold_time: 0.0,
            in_time: 0.4,
            color: [0.0, 0.0, 0.0, 1.0],
        }),
    }
}

/// 自动站位重排时对特定目标对象的处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayoutTargetBehavior<'a> {
    /// 常规调用（对所有角色沿用现有 `is_just_spawned` 判断）。
    Default,
    /// 指定 tag 为本次刚新出场或刚复活对象：直接将 `base_transform.xpos` 与 `transform.xpos` 落位到目标槽位，不挂 `pose_tween`。
    SnapTransform(&'a str),
    /// 指定 tag 为本次正在 `apply_sks_show` 的已在场未隐藏对象：仅更新其 `base_transform.xpos`，不在此处为它挂 `pose_tween`（交由 `apply_sks_show` 后续统一做 `pose_changed`/`use_pose_tween` 与 ATL 编译）。
    UpdateBaseOnly(&'a str),
}

/// 对图层中所有 `auto_position == true` 且非隐藏的非背景立绘执行 SKS 智能站位分布（默认 `1280×720` 画布）。
pub fn relayout_auto_positions(objs: &mut [SceneObject]) {
    relayout_auto_positions_for_canvas(objs, [crate::VIRTUAL_WIDTH, crate::VIRTUAL_HEIGHT]);
}

/// 按指定虚拟画布尺寸对图层中所有 `auto_position == true` 且非隐藏的非背景立绘执行 SKS 智能站位分布。
pub fn relayout_auto_positions_for_canvas(objs: &mut [SceneObject], canvas_size: [f32; 2]) {
    relayout_auto_positions_for_canvas_with_behavior(
        objs,
        canvas_size,
        RelayoutTargetBehavior::Default,
    );
}

/// 按指定虚拟画布尺寸与目标对象策略执行 SKS 智能站位分布，并在移动已有角色时同步平移其活跃 `atl`。
pub fn relayout_auto_positions_for_canvas_with_behavior(
    objs: &mut [SceneObject],
    canvas_size: [f32; 2],
    behavior: RelayoutTargetBehavior<'_>,
) {
    let canvas_w = if canvas_size[0] > 0.0 {
        canvas_size[0]
    } else {
        crate::VIRTUAL_WIDTH
    };
    let indices: Vec<usize> = objs
        .iter()
        .enumerate()
        .filter(|(_, o)| o.auto_position && !o.hiding && !o.is_scene_bg && !o.is_cg)
        .map(|(idx, _)| idx)
        .collect();
    let count = indices.len();
    if count == 0 {
        return;
    }
    for (slot_i, obj_idx) in indices.into_iter().enumerate() {
        let xcenter = match count {
            1 => 0.5,
            2 => if slot_i == 0 { 0.25 } else { 0.75 },
            3 => match slot_i {
                0 => 0.2,
                1 => 0.5,
                _ => 0.8,
            },
            4 => match slot_i {
                0 => 0.15,
                1 => 0.38,
                2 => 0.62,
                _ => 0.85,
            },
            5 => match slot_i {
                0 => 0.1,
                1 => 0.3,
                2 => 0.5,
                3 => 0.7,
                _ => 0.9,
            },
            n => 0.05 + (0.9 / (n - 1) as f32) * slot_i as f32,
        };
        let target_xpos = PosCoord::Fraction(xcenter);
        let obj = &mut objs[obj_idx];
        let obj_key = obj.alias.as_deref().unwrap_or(obj.tag.as_str());
        let is_snap_target = matches!(
            behavior,
            RelayoutTargetBehavior::SnapTransform(tag) if obj_key == tag || obj.tag == tag
        );
        let is_update_base_only = matches!(
            behavior,
            RelayoutTargetBehavior::UpdateBaseOnly(tag) if obj_key == tag || obj.tag == tag
        );
        if is_snap_target {
            obj.transform.xpos = target_xpos;
            if let Some(base) = obj.base_transform.as_mut() {
                base.xpos = target_xpos;
            }
            continue;
        }
        if is_update_base_only {
            if let Some(base) = obj.base_transform.as_mut() {
                base.xpos = target_xpos;
            }
            continue;
        }
        let cur_target = obj
            .pose_tween
            .as_ref()
            .map(|t| t.to.xpos)
            .or_else(|| obj.base_transform.as_ref().map(|b| b.xpos))
            .unwrap_or(obj.transform.xpos);
        let differs = match cur_target {
            PosCoord::Fraction(f) => (f - xcenter).abs() > 1e-4,
            PosCoord::Pixels(px) => (px - xcenter * canvas_w).abs() > 1e-4,
        };
        if !differs {
            continue;
        }
        let old_x_frac = match cur_target {
            PosCoord::Fraction(f) => f,
            PosCoord::Pixels(px) => px / canvas_w,
        };
        let delta_x = xcenter - old_x_frac;
        let is_just_spawned = obj.transform.alpha == 0.0
            && obj
                .opacity_tween
                .as_ref()
                .is_some_and(|t| t.elapsed == 0.0);
        if is_just_spawned {
            obj.transform.xpos = target_xpos;
            if let Some(base) = obj.base_transform.as_mut() {
                base.xpos = target_xpos;
            }
            if let Some(atl) = obj.atl.as_mut() {
                atl.offset_xpos(delta_x, canvas_w);
            }
        } else {
            if let Some(atl) = obj.atl.as_mut() {
                atl.offset_xpos(delta_x, canvas_w);
            }
            if let Some(base) = obj.base_transform.as_mut() {
                base.xpos = target_xpos;
            }
            if let Some(tween) = obj.pose_tween.as_mut() {
                tween.to.xpos = target_xpos;
            } else {
                let mut to_tf = obj
                    .base_transform
                    .clone()
                    .unwrap_or_else(|| obj.transform.clone());
                to_tf.xpos = target_xpos;
                obj.pose_tween = Some(crate::PoseTween {
                    from: obj.transform.clone(),
                    to: to_tf,
                    elapsed: 0.0,
                    duration: 0.50,
                });
            }
        }
    }
}

/// 合并角色已有差分与 SKS 新请求差分（遵循“仅改第 1 层时保留第 2 层，显式 `--none` 则清除”规则）。
pub fn merge_sks_expression(existing: Option<&str>, incoming: Option<&str>) -> Option<String> {
    match (existing, incoming) {
        (None, None) => None,
        (Some(e), None) => Some(e.to_string()),
        (None, Some(inc)) => {
            let parsed = CharacterExpressionLayers::parse(inc);
            let cleaned: Vec<String> = parsed.layers.iter().map(|l| l.asset_token()).collect();
            if cleaned.is_empty() {
                None
            } else {
                Some(cleaned.join(" "))
            }
        }
        (Some(ex), Some(inc)) => {
            let cur = CharacterExpressionLayers::parse(ex);
            let req = CharacterExpressionLayers::parse(inc);
            let merged = cur.merge(&req, 2);
            let out: Vec<String> = merged.layers.iter().map(|l| l.asset_token()).collect();
            if out.is_empty() {
                None
            } else {
                Some(out.join(" "))
            }
        }
    }
}

/// 根据 `SksCharacterDecl` 解析目标槽位 ID、资源 ID 与默认 pose。
///
/// 优先按角色别名 `sks_chars.get(char_key)` 精确匹配；若未命中，则按 `decl.resource_id == char_key`
/// 确定性反查已定义角色并复用其 `slot_id`（防止剧本直接写资源 ID 如 `res_1`/`res_2` 时与 `slot_a` 产生重影槽位）。
pub fn resolve_sks_char_target(
    char_key: &str,
    sks_chars: &HashMap<String, SksCharacterDecl>,
) -> (String, String, Option<String>, Option<String>, Option<i32>) {
    if let Some(decl) = sks_chars.get(char_key) {
        let slot = decl
            .slot_id
            .clone()
            .unwrap_or_else(|| decl.id.clone());
        return (
            slot,
            decl.resource_id.clone(),
            decl.default_pose_id.clone(),
            decl.default_animation.clone(),
            decl.default_animation_repeat,
        );
    }

    // 回退按 resource_id 反查（优先精确匹配，其次大小写不敏感匹配；并按确定性优先级择优）
    let mut candidates: Vec<&SksCharacterDecl> = sks_chars
        .values()
        .filter(|d| d.resource_id == char_key)
        .collect();
    if candidates.is_empty() {
        candidates = sks_chars
            .values()
            .filter(|d| d.resource_id.eq_ignore_ascii_case(char_key))
            .collect();
    }
    fn decl_priority_key(d: &SksCharacterDecl) -> (bool, bool, usize, &str) {
        let slot_matches_id = d.slot_id.as_deref().is_some_and(|s| s == d.id);
        let has_slot = d.slot_id.is_some();
        let slot_len = d.slot_id.as_deref().map(str::len).unwrap_or(usize::MAX);
        (!slot_matches_id, !has_slot, slot_len, d.id.as_str())
    }
    if let Some(decl) = candidates
        .into_iter()
        .min_by(|a, b| decl_priority_key(a).cmp(&decl_priority_key(b)))
    {
        let slot = decl.slot_id.clone().unwrap_or_else(|| decl.id.clone());
        return (
            slot,
            decl.resource_id.clone(),
            decl.default_pose_id.clone(),
            decl.default_animation.clone(),
            decl.default_animation_repeat,
        );
    }

    (char_key.to_string(), char_key.to_string(), None, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use saki_assets::AssetError;
    use std::path::{Path, PathBuf};

    struct MemAssetStore {
        files: Vec<String>,
    }

    impl AssetStore for MemAssetStore {
        fn read_bytes(&self, _logical_path: &str) -> Result<Vec<u8>, AssetError> {
            Ok(Vec::new())
        }
        fn exists(&self, logical_path: &str) -> bool {
            self.files.iter().any(|f| f == logical_path)
        }
        fn list_files(&self) -> Vec<String> {
            self.files.clone()
        }
        fn resolve_disk_path(&self, _logical_path: &str) -> Option<PathBuf> {
            None
        }
    }

    fn layer_paths(layers: &[ResolvedLayer]) -> Vec<&str> {
        layers
            .iter()
            .filter_map(|l| match &l.source {
                LayerSource::Image(p) => Some(p.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn resolve_character_layers_finds_nested_subdirectories() {
        let store = MemAssetStore {
            files: vec![
                "Assets/images/characters/story1/pose/heroine-pose1.webp".into(),
                "Assets/images/characters/story1/emoji/heroine-happy.webp".into(),
                "Assets/images/characters/story1/emoji/heroine--blush.webp".into(),
                "Assets/images/characters/story1/pose/heroine-pose6.webp".into(),
                "Assets/images/characters/story1/pose/heroine-pose6-foreground.webp".into(),
                "Assets/images/characters/story1/pose/heroine-hat.webp".into(),
                "Assets/images/characters/story2/solo_npc.webp".into(),
            ],
        };
        let mut index = SksAssetIndex::build_from_store(&store);
        index.pose_overlays.insert(
            "heroine".into(),
            vec![saki_assets::PoseOverlayConfig {
                poses: vec!["pose6".into(), "pose7".into(), "pose8".into()],
                overlay_suffix: "hat".into(),
                overlay_path: None,
                y_offset: 0.028,
            }],
        );

        // 1. pose + emoji 两层嵌套子目录立绘
        let basic = index.resolve_character_layers("heroine", Some("pose1"), Some("happy"));
        assert_eq!(
            layer_paths(&basic),
            vec![
                "Assets/images/characters/story1/pose/heroine-pose1.webp",
                "Assets/images/characters/story1/emoji/heroine-happy.webp",
            ]
        );

        // 2. 两层差分 `--blush` 叠加
        let two_tier =
            index.resolve_character_layers("heroine", Some("pose1"), Some("happy --blush"));
        assert_eq!(
            layer_paths(&two_tier),
            vec![
                "Assets/images/characters/story1/pose/heroine-pose1.webp",
                "Assets/images/characters/story1/emoji/heroine-happy.webp",
                "Assets/images/characters/story1/emoji/heroine--blush.webp",
            ]
        );

        // 3. pose6 自动叠加默认表情、前景层与配置的帽子附加层
        let with_fg_hat = index.resolve_character_layers("heroine", Some("pose6"), None);
        assert_eq!(
            layer_paths(&with_fg_hat),
            vec![
                "Assets/images/characters/story1/pose/heroine-pose6.webp",
                "Assets/images/characters/story1/emoji/heroine-happy.webp",
                "Assets/images/characters/story1/pose/heroine-pose6-foreground.webp",
                "Assets/images/characters/story1/pose/heroine-hat.webp",
            ]
        );

        // 4. 子目录单一角色图兜底
        let solo = index.resolve_character_layers("solo_npc", None, None);
        assert_eq!(
            layer_paths(&solo),
            vec!["Assets/images/characters/story2/solo_npc.webp"]
        );

        // 4.5. anchor="auto" 仅当 xcenter==0.5 时加入自动站位
        let heroine_pose = SksPoseDecl {
            id: "heroine_pose".into(),
            scale: 1.3,
            xcenter: 0.5,
            ycenter: 0.7,
            anchor: "auto".into(),
        };
        let (tf, is_auto) = sks_pose_to_transform(&heroine_pose);
        assert!(is_auto);
        assert_eq!(tf.xpos, PosCoord::Fraction(0.5));
        assert_eq!(tf.ypos, PosCoord::Fraction(0.7));
        assert_eq!(tf.xanchor, PosCoord::Fraction(0.5));
        assert_eq!(tf.yanchor, PosCoord::Fraction(0.5));
        assert_eq!(tf.viewport_height_scale, Some(1.3));

        let non_center_auto = SksPoseDecl {
            id: "custom_left".into(),
            scale: 1.3,
            xcenter: 0.25,
            ycenter: 0.7,
            anchor: "auto".into(),
        };
        let (_, non_center_is_auto) = sks_pose_to_transform(&non_center_auto);
        assert!(!non_center_is_auto);

        // 4.6. 4 人 / 5 人自动站位分布对齐 Flutter CharacterAutoDistribution
        let mk_char = |tag: &str| crate::SceneObject {
            tag: tag.into(),
            alias: None,
            attributes: Vec::new(),
            layers: Vec::new(),
            transform: crate::TransformState::default(),
            base_transform: None,
            atl: None,
            zorder: 1,
            is_scene_bg: false,
            parallax_depth: 0.65,
            previous_layers: None,
            local_dissolve_elapsed: 0.0,
            local_dissolve_duration: 0.0,
            hiding: false,
            auto_position: true,
            is_cg: false,
            sks_resource_id: None,
            sks_pose: None,
            sks_expression: None,
            sks_pose_id: None,
            pose_tween: None,
            opacity_tween: None,
            auto_lighting_mc: crate::MatrixColor::default(),
        };
        let mut four = vec![mk_char("a"), mk_char("b"), mk_char("c"), mk_char("d")];
        relayout_auto_positions(&mut four);
        let xs4: Vec<f32> = four
            .iter()
            .map(|o| {
                match o
                    .pose_tween
                    .as_ref()
                    .map(|t| t.to.xpos)
                    .unwrap_or(o.transform.xpos)
                {
                    PosCoord::Fraction(v) => v,
                    PosCoord::Pixels(v) => v,
                }
            })
            .collect();
        assert_eq!(xs4, vec![0.15, 0.38, 0.62, 0.85]);

        let mut five = vec![
            mk_char("a"),
            mk_char("b"),
            mk_char("c"),
            mk_char("d"),
            mk_char("e"),
        ];
        relayout_auto_positions(&mut five);
        let xs5: Vec<f32> = five
            .iter()
            .map(|o| {
                match o
                    .pose_tween
                    .as_ref()
                    .map(|t| t.to.xpos)
                    .unwrap_or(o.transform.xpos)
                {
                    PosCoord::Fraction(v) => v,
                    PosCoord::Pixels(v) => v,
                }
            })
            .collect();
        assert_eq!(xs5, vec![0.1, 0.3, 0.5, 0.7, 0.9]);

        // 5. 若设置了外部测试工程路径，额外验证磁盘立绘解析
        if let Ok(root) = std::env::var("SAKI_TEST_SKS_PROJECT") {
            let real_assets = Path::new(&root).join("Assets");
            if real_assets.is_dir() {
                let real_store = saki_assets::LocalAssetStore::with_roots(vec![real_assets]);
                let real_index = SksAssetIndex::build_from_store(&real_store);
                let chars = real_index.list_character_layers();
                if let Some((res_id, set)) = chars.iter().next() {
                    let pose = set.poses.first().map(String::as_str);
                    let expr = set.expressions.first().map(String::as_str);
                    let real_layers = real_index.resolve_character_layers(res_id, pose, expr);
                    assert!(!real_layers.is_empty());
                    for path in layer_paths(&real_layers) {
                        assert!(
                            real_store.exists(path),
                            "解析出的立绘路径应真实存在: {path}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn parse_sks_transition_matches_flutter_durations_and_fallback() {
        assert_eq!(
            parse_sks_transition("diss"),
            Some(TransitionKind::Dissolve { duration: 0.8 })
        );
        assert_eq!(
            parse_sks_transition("dissolve"),
            Some(TransitionKind::Dissolve { duration: 0.8 })
        );
        assert_eq!(
            parse_sks_transition("wipe"),
            Some(TransitionKind::Wipe { duration: 1.6 })
        );
        for kw in ["pixel", "pix", "pixelate", "pixelated"] {
            assert_eq!(
                parse_sks_transition(kw),
                Some(TransitionKind::Pixel { duration: 0.8 })
            );
        }
        assert_eq!(
            parse_sks_transition("wpie"),
            Some(TransitionKind::Fade {
                out_time: 0.4,
                hold_time: 0.0,
                in_time: 0.4,
                color: [0.0, 0.0, 0.0, 1.0],
            })
        );
    }

    #[test]
    fn list_character_layers_and_cg_groups_splits_poses_exprs_and_overlays() {
        let store = MemAssetStore {
            files: vec![
                "Assets/images/characters/story1/pose/heroine-pose1.webp".into(),
                "Assets/images/characters/story1/pose/heroine-pose2.webp".into(),
                "Assets/images/characters/story1/pose/heroine-pose10.webp".into(),
                "Assets/images/characters/story1/pose/heroine-pose2-foreground.webp".into(),
                "Assets/images/characters/story1/pose/heroine-hat.webp".into(),
                "Assets/images/characters/story1/emoji/heroine-happy.webp".into(),
                "Assets/images/characters/story1/emoji/heroine--blush.webp".into(),
                "Assets/images/cg/cg_intro_01.webp".into(),
                "Assets/images/cg/event_cg7/event_cg7-pose1.webp".into(),
                "Assets/images/cg/event_cg7/event_cg7-1.webp".into(),
                "Assets/images/cg/event_cg7/event_cg7-2.webp".into(),
                "Assets/images/cg/event_cg7/event_cg7-10.webp".into(),
            ],
        };
        let index = SksAssetIndex::build_from_store(&store);
        let chars = index.list_character_layers();
        let heroine = chars.get("heroine").expect("heroine layers");
        assert_eq!(heroine.poses, vec!["pose1", "pose2", "pose10"]);
        assert_eq!(heroine.expressions, vec!["happy"]);
        assert_eq!(heroine.overlays, vec!["--blush"]);

        // 14 个带两位数编号的姿势（模拟 xiayo2 pose1..4, pose6..15）与中段数字自然排序
        let multi_store = MemAssetStore {
            files: [1, 2, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
                .into_iter()
                .map(|n| format!("Assets/images/characters/story2/pose/xiayo2-pose{n}.webp"))
                .chain([
                    "Assets/images/characters/story2/pose/xiayo2-pose1-foreground.webp".into(),
                    "Assets/images/characters/story2/pose/xiayo2-pose6-foreground.webp".into(),
                ])
                .collect(),
        };
        let multi_idx = SksAssetIndex::build_from_store(&multi_store);
        let multi_chars = multi_idx.list_character_layers();
        let xiayo2 = multi_chars.get("xiayo2").expect("xiayo2 layers");
        assert_eq!(
            xiayo2.poses,
            vec![
                "pose1", "pose2", "pose3", "pose4", "pose6", "pose7", "pose8", "pose9",
                "pose10", "pose11", "pose12", "pose13", "pose14", "pose15"
            ]
        );
        assert_eq!(
            natural_token_cmp("pose2_alt", "pose10_alt"),
            std::cmp::Ordering::Less
        );

        let cgs = index.list_cg_groups();
        assert_eq!(
            cgs,
            vec![
                ("cg_intro_01".into(), vec!["cg_intro_01".into()]),
                (
                    "event_cg7".into(),
                    vec![
                        "event_cg7".into(),
                        "event_cg7 1".into(),
                        "event_cg7 2".into(),
                        "event_cg7 10".into(),
                    ]
                ),
            ]
        );
        assert!(index.has_cg("event_cg7"));
        assert!(index.has_cg("cg_intro_01"));
        assert!(!index.has_cg("missing_cg"));
    }

    #[test]
    fn try_build_from_store_rejects_duplicate_images_and_ignores_virtual_root_aliases() {
        // 1. 跨目录重名 + 同目录不同扩展名重名 + 大小写不同重名，全部报错且给出完整路径
        let dup_store = MemAssetStore {
            files: vec![
                "Assets/images/backgrounds/shared.png".into(),
                "images/backgrounds/shared.png".into(), // 虚拟根别名应先合并，不在报错中重复出现
                "Assets/images/cg/shared.webp".into(),
                "images/bg/sky.webp".into(),
                "images/bg/sky.png".into(),
                "images/custom/Foo.png".into(),
                "images/other/foo.webp".into(),
                "Assets/images/.gitkeep".into(),
                "Assets/images/bg/.DS_Store".into(),
            ],
        };
        let err = SksAssetIndex::try_build_from_store(&dup_store)
            .expect_err("存在重名图片时必须返回 Err");
        assert_eq!(
            err,
            vec![
                DuplicateImageAsset {
                    stem: "foo".into(),
                    paths: vec![
                        "images/custom/Foo.png".into(),
                        "images/other/foo.webp".into(),
                    ],
                },
                DuplicateImageAsset {
                    stem: "shared".into(),
                    paths: vec![
                        "Assets/images/backgrounds/shared.png".into(),
                        "Assets/images/cg/shared.webp".into(),
                    ],
                },
                DuplicateImageAsset {
                    stem: "sky".into(),
                    paths: vec![
                        "images/bg/sky.png".into(),
                        "images/bg/sky.webp".into(),
                    ],
                },
            ]
        );
        let msg = format_duplicate_image_errors(&err);
        assert!(msg.contains("foo"));
        assert!(msg.contains("shared"));
        assert!(msg.contains("sky"));
        assert!(msg.contains("Assets/images/backgrounds/shared.png"));
        assert!(msg.contains("Assets/images/cg/shared.webp"));
        assert!(msg.contains("images/bg/sky.png"));
        assert!(msg.contains("images/bg/sky.webp"));

        // 2. 同一物理文件的虚拟根别名（Assets/images/... 与 images/...）不会被误判为重名
        let alias_store = MemAssetStore {
            files: vec![
                "Assets/images/bg/room.webp".into(),
                "images/bg/room.webp".into(),
                "Assets/images/bg/.gitkeep".into(),
                "images/bg/.gitkeep".into(),
                "Assets/gui/title.webp".into(),
                "gui/title.webp".into(),
            ],
        };
        let index = SksAssetIndex::try_build_from_store(&alias_store)
            .expect("虚拟根别名不应被误判为重名");
        assert_eq!(
            index.find_background("room"),
            Some("Assets/images/bg/room.webp")
        );
        assert_eq!(
            index.find_background("title"),
            Some("Assets/gui/title.webp")
        );
    }

    #[test]
    fn find_image_and_scene_show_cg_resolve_arbitrary_images_subdirectories() {
        let store = MemAssetStore {
            files: vec![
                "Assets/images/backgrounds/school.webp".into(),
                "Assets/images/bg/bg_night.webp".into(),
                "Assets/gui/title.webp".into(),
                "Assets/images/cg/jojo.webp".into(),
                "Assets/images/cg/chapter1/cgchan.webp".into(),
                "Assets/images/cg/shincg7/shincg7-pose1.webp".into(),
                "Assets/images/items/xiayo-water.webp".into(),
                "Assets/images/items/chapter1/photo_card.webp".into(),
                "Assets/images/custom/food/kurokajitsu.webp".into(),
                "Assets/images/story/heroine-pose1.webp".into(),
                "Assets/images/story/heroine-happy.webp".into(),
                "Assets/images/story/heroine--blush.webp".into(),
                "Assets/images/art/ending-1.webp".into(),
                "Assets/images/fx/snowfall.webp".into(),
            ],
        };
        let index = SksAssetIndex::try_build_from_store(&store)
            .expect("无重名图片应构建成功");

        // 1. scene / find_background 覆盖整个 images/ 任意子目录，并保留 gui/ 回退与 bg_ 前缀兼容
        assert_eq!(
            index.find_background("school"),
            Some("Assets/images/backgrounds/school.webp")
        );
        assert_eq!(
            index.find_background("night"),
            Some("Assets/images/bg/bg_night.webp")
        );
        assert_eq!(
            index.find_background("kurokajitsu"),
            Some("Assets/images/custom/food/kurokajitsu.webp")
        );
        assert_eq!(
            index.find_background("KUROKAJITSU"),
            Some("Assets/images/custom/food/kurokajitsu.webp")
        );
        assert_eq!(
            index.find_background("jojo"),
            Some("Assets/images/cg/jojo.webp")
        );
        assert_eq!(
            index.find_background("JOJO"),
            Some("Assets/images/cg/jojo.webp")
        );
        assert_eq!(
            index.find_background("xiayo water"),
            Some("Assets/images/items/xiayo-water.webp")
        );
        assert_eq!(
            index.find_background("title"),
            Some("Assets/gui/title.webp")
        );

        // 2. 兼容显式前缀与嵌套子目录写法
        assert_eq!(
            index.find_background("cg/jojo"),
            Some("Assets/images/cg/jojo.webp")
        );
        assert_eq!(
            index.find_background("cgchan"),
            Some("Assets/images/cg/chapter1/cgchan.webp")
        );
        assert_eq!(
            index.find_background("chapter1/cgchan"),
            Some("Assets/images/cg/chapter1/cgchan.webp")
        );
        assert_eq!(
            index.find_background("cg/chapter1/cgchan"),
            Some("Assets/images/cg/chapter1/cgchan.webp")
        );
        assert_eq!(
            index.find_background("cg/cgchan"),
            Some("Assets/images/cg/chapter1/cgchan.webp")
        );
        assert_eq!(
            index.find_background("items/xiayo water"),
            Some("Assets/images/items/xiayo-water.webp")
        );
        assert_eq!(
            index.find_background("photo_card"),
            Some("Assets/images/items/chapter1/photo_card.webp")
        );
        assert_eq!(
            index.find_background("chapter1/photo_card"),
            Some("Assets/images/items/chapter1/photo_card.webp")
        );
        assert_eq!(
            index.find_background("items/chapter1/photo_card"),
            Some("Assets/images/items/chapter1/photo_card.webp")
        );
        assert_eq!(
            index.find_background("items/photo_card"),
            Some("Assets/images/items/chapter1/photo_card.webp")
        );
        assert_eq!(index.find_background("items/"), None);
        // 多层差分 CG 不存在同名底图时不会被 find_background 误匹配 `-pose1`
        assert_eq!(index.find_background("shincg7"), None);

        // 3. show（resolve_character_layers）支持 images/ 任意子目录里的单图道具与多层立绘
        let prop_layers = index.resolve_character_layers("kurokajitsu", None, None);
        assert_eq!(
            layer_paths(&prop_layers),
            vec!["Assets/images/custom/food/kurokajitsu.webp"]
        );
        assert!(!prop_layers[0].fit_to_viewport);

        let heroine_layers =
            index.resolve_character_layers("heroine", Some("pose1"), Some("happy --blush"));
        assert_eq!(
            layer_paths(&heroine_layers),
            vec![
                "Assets/images/story/heroine-pose1.webp",
                "Assets/images/story/heroine-happy.webp",
                "Assets/images/story/heroine--blush.webp",
            ]
        );
        let char_set = index.list_character_layers();
        let heroine_meta = char_set.get("heroine").expect("自定义子目录立绘应被自动枚举");
        assert_eq!(heroine_meta.poses, vec!["pose1"]);
        assert_eq!(heroine_meta.expressions, vec!["happy"]);
        assert_eq!(heroine_meta.overlays, vec!["--blush"]);

        // 4. cg（resolve_cg_layers）支持 images/ 任意子目录里的插画与差分
        let cg_by_pose = index.resolve_cg_layers("ending", Some("1"), None);
        assert_eq!(layer_paths(&cg_by_pose), vec!["Assets/images/art/ending-1.webp"]);
        assert!(cg_by_pose[0].fit_to_viewport);

        let cg_by_expr = index.resolve_cg_layers("ending", None, Some("1"));
        assert_eq!(layer_paths(&cg_by_expr), vec!["Assets/images/art/ending-1.webp"]);
        assert!(cg_by_expr[0].fit_to_viewport);

        let cg_direct = index.resolve_cg_layers("ending-1", None, None);
        assert_eq!(layer_paths(&cg_direct), vec!["Assets/images/art/ending-1.webp"]);
        assert!(cg_direct[0].fit_to_viewport);

        // 5. find_anime 也能找到任意 images/ 子目录下的动图
        assert_eq!(
            index.find_anime("snowfall"),
            Some("Assets/images/fx/snowfall.webp")
        );

        // 6. 子目录分类元数据仍保持不串目录（画廊/CG 鉴赏不受污染）
        let bg_names = index.list_background_names();
        assert!(bg_names.iter().any(|n| n == "school"));
        assert!(!bg_names.iter().any(|n| n.contains("kurokajitsu")));
        assert!(!index.has_cg("kurokajitsu"));
        assert!(index.has_cg("jojo"));
    }

    #[test]
    fn find_anime_resolves_movies_animated_images_and_ignores_videos() {
        let store = MemAssetStore {
            files: vec![
                "Assets/movies/smoke.webp".into(),
                "Assets/movies/spark.gif".into(),
                "Assets/movies/OP.mp4".into(),
                "Assets/movies/intro.webm".into(),
                "Assets/movies/dual.mp4".into(),
                "Assets/movies/dual.webp".into(),
                "Assets/images/anime/rain.webp".into(),
            ],
        };
        let index = SksAssetIndex::build_from_store(&store);

        assert_eq!(index.find_anime("smoke"), Some("Assets/movies/smoke.webp"));
        assert_eq!(index.find_anime("spark"), Some("Assets/movies/spark.gif"));
        assert_eq!(index.find_anime("rain"), Some("Assets/images/anime/rain.webp"));
        assert_eq!(index.find_anime("OP"), None);
        assert_eq!(index.find_anime("movies/OP"), None);
        assert_eq!(index.find_anime("intro"), None);
        assert_eq!(index.find_anime("dual"), Some("Assets/movies/dual.webp"));
        assert_eq!(index.find_movie("OP"), Some("Assets/movies/OP.mp4"));
        assert_eq!(index.find_movie("dual"), Some("Assets/movies/dual.mp4"));
    }
}
