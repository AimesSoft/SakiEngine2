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
    #[serde(default)]
    pub is_video: bool,
    pub looping: bool,
    pub keep: bool,
    pub elapsed: f32,
    pub timer: Option<f32>,
    pub finished: bool,
    #[serde(default)]
    pub nonce: u64,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SksCgGroupInfo {
    /// CG 分组 ID（小写，已应用字母后缀归并，如 `"shincg4"` / `"cg004"` / `"jojo"`）
    pub id: String,
    /// 组底图逻辑路径（来自 `<id>` / `<id>-pose1` / `<id>-base`；纯字母后缀分组无本体时为 `None`）
    pub base: Option<String>,
    /// 该分组下全部变体 `(variant_id, rel_path)`，按自然序排序去重
    pub variants: Vec<(String, String)>,
}

impl SksCgGroupInfo {
    /// 判断 `variant_id` 是否是字母后缀归并产生的独立 CG 名（如组 `cg004` 下的 `cg004a` 或 `cg004a 1`）。
    pub fn is_standalone_variant(&self, variant_id: &str) -> bool {
        if variant_id == self.id {
            return true;
        }
        let Some(rest) = variant_id.strip_prefix(&self.id) else {
            return false;
        };
        rest.as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphabetic())
    }

    /// 将组内变体 ID 转换为标准 CG 展示/调用规格（如 `"shincg4 8"` 或 `"cg004a"`）。
    pub fn variant_spec(&self, variant_id: &str) -> String {
        if self.is_standalone_variant(variant_id) {
            variant_id.to_string()
        } else {
            format!("{} {variant_id}", self.id)
        }
    }

    /// 生成与 `list_cg_groups()` 一致的组内全部展示规格列表（底图优先，其余自然序）。
    pub fn display_specs(&self) -> Vec<String> {
        let mut specs = Vec::with_capacity(self.variants.len() + usize::from(self.base.is_some()));
        if self.base.is_some() {
            specs.push(self.id.clone());
        }
        for (vid, _) in &self.variants {
            let spec = self.variant_spec(vid);
            if !specs.contains(&spec) {
                specs.push(spec);
            }
        }
        specs.sort_by(|a, b| {
            let a_is_base = a == &self.id;
            let b_is_base = b == &self.id;
            b_is_base
                .cmp(&a_is_base)
                .then_with(|| natural_token_cmp(a, b))
        });
        specs
    }
}

#[derive(Debug, Clone, Default)]
pub struct SksAssetIndex {
    /// 规范化去扩展名后的相对路径（小写） -> 真实 `AssetStore` 逻辑路径
    /// 例如 `"images/backgrounds/bg-school"` -> `"Assets/images/backgrounds/bg-school.webp"`
    by_rel_stem: HashMap<String, String>,
    /// 仅包含图片扩展名的规范化相对路径（小写去扩展名） -> 真实逻辑路径
    image_by_rel_stem: HashMap<String, String>,
    /// 仅包含音频扩展名的规范化相对路径（小写去扩展名） -> 真实逻辑路径
    audio_by_rel_stem: HashMap<String, String>,
    /// 仅包含视频扩展名的规范化相对路径（小写去扩展名） -> 真实逻辑路径
    video_by_rel_stem: HashMap<String, String>,
    /// 所有位于 `images/` 任意子目录下的受支持图片文件：小写无扩展名文件名（stem） -> 逻辑路径
    images_by_stem: HashMap<String, String>,
    /// 按类别（`"backgrounds"`, `"characters"`, `"cg"`, `"items"`, `"anime"`, `"music"`, `"sound"`, `"voice"`, `"movies"`）分组的 `(stem_lower, full_path)`
    by_category: HashMap<String, Vec<(String, String)>>,
    /// 角色 ID（小写） -> 可用磁盘图层 token 列表（已排序）
    character_layers: HashMap<String, Vec<String>>,
    /// 角色特定姿势附加图层规则（由 `ProjectConfig.character_pose_overlays` 注入，key 为角色资源 ID 小写）
    pub pose_overlays: BTreeMap<String, Vec<saki_assets::PoseOverlayConfig>>,
    /// 角色特定姿势的差分约束规则（由 `ProjectConfig.editor.character_pose_rules` 注入，key 为小写资源 ID 或别名）
    pub pose_rules: BTreeMap<String, Vec<saki_assets::EditorCharacterPoseRule>>,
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

fn audio_ext_priority(ext: &str) -> u8 {
    match ext {
        "ogg" => 6,
        "flac" => 5,
        "wav" => 4,
        "mp3" => 3,
        "m4a" => 2,
        "opus" => 1,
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

fn path_ext_after_slash<'a>(path: &'a str) -> Option<&'a str> {
    let dot = path.rfind('.')?;
    if path.rfind('/').is_some_and(|s| dot <= s) {
        return None;
    }
    Some(&path[dot + 1..])
}

fn strip_ext_after_slash(path: &str) -> &str {
    match path.rfind('.') {
        Some(dot) if path.rfind('/').is_none_or(|s| dot > s) => &path[..dot],
        _ => path,
    }
}

fn image_path_ext_priority(path: &str) -> u8 {
    let lower = path.to_ascii_lowercase();
    path_ext_after_slash(&lower)
        .map(image_ext_priority)
        .unwrap_or(0)
}

fn audio_path_ext_priority(path: &str) -> u8 {
    let lower = path.to_ascii_lowercase();
    path_ext_after_slash(&lower)
        .map(audio_ext_priority)
        .unwrap_or(0)
}

fn video_path_ext_priority(path: &str) -> u8 {
    let lower = path.to_ascii_lowercase();
    path_ext_after_slash(&lower)
        .map(video_ext_priority)
        .unwrap_or(0)
}

fn is_anime_movie_image_path(path: &str) -> bool {
    image_path_ext_priority(path) > 0
}

fn is_audio_path(path: &str) -> bool {
    audio_path_ext_priority(path) > 0
}

pub(crate) fn is_video_path(path: &str) -> bool {
    video_path_ext_priority(path) > 0
}

fn upsert_rel_stem_with_prio(
    map: &mut HashMap<String, String>,
    best_prio: &mut HashMap<String, u8>,
    key: &str,
    path: &str,
    prio: u8,
) -> bool {
    let should_update = match best_prio.get(key) {
        None => true,
        Some(&old) if prio > old => true,
        Some(&old) if prio == old => map
            .get(key)
            .is_none_or(|existing| prefer_logical_path(existing, path)),
        _ => false,
    };
    if should_update {
        best_prio.insert(key.to_string(), prio);
        map.insert(key.to_string(), path.to_string());
    }
    should_update
}

fn upsert_category_entry(
    list: &mut Vec<(String, String)>,
    sub_stem: &str,
    path: &str,
    prio: u8,
    existing_prio_fn: fn(&str) -> u8,
    same_kind_predicate: fn(&str) -> bool,
) {
    if let Some(existing) = list
        .iter_mut()
        .find(|(k, p)| k == sub_stem && same_kind_predicate(p))
    {
        let old_prio = existing_prio_fn(&existing.1);
        if prio > old_prio || (prio == old_prio && prefer_logical_path(&existing.1, path)) {
            existing.1 = path.to_string();
        }
    } else {
        list.push((sub_stem.to_string(), path.to_string()));
    }
}

fn normalize_image_category(cat: &str) -> Option<&'static str> {
    match cat.trim().to_ascii_lowercase().as_str() {
        "backgrounds" | "bg" => Some("backgrounds"),
        "cg" => Some("cg"),
        "characters" => Some("characters"),
        "items" => Some("items"),
        "anime" => Some("anime"),
        _ => None,
    }
}

fn normalize_audio_channel(channel: &str) -> &'static str {
    match channel.trim().to_ascii_lowercase().as_str() {
        "music" | "bgm" => "music",
        "voice" => "voice",
        _ => "sound",
    }
}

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

/// 拆分 SKS CG 规格字符串（如 `"shincg4 8"` / `"cg1 pose1 happy"` / `"shincg4 --blush"`）为 `(cg_id, pose, expression)`。
pub fn split_sks_cg_spec(raw: &str) -> (&str, Option<String>, Option<String>) {
    let mut parts = raw.split_whitespace();
    let Some(cg_id) = parts.next() else {
        return ("", None, None);
    };
    let mut pose: Option<String> = None;
    let mut expr_tokens: Vec<String> = Vec::new();
    for tok in parts {
        if tok.to_ascii_lowercase().starts_with("pose") && pose.is_none() {
            pose = Some(tok.to_string());
        } else {
            expr_tokens.push(tok.to_string());
        }
    }
    let expr = if expr_tokens.is_empty() {
        None
    } else {
        Some(expr_tokens.join(" "))
    };
    (cg_id, pose, expr)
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

    /// 列出指定通道已索引的全部音频文件 `(logical_stem, rel_path)`（已去重、按自然序排序）。
    ///
    /// 支持通道：`"music"` / `"bgm"`（收录 `music/`、`bgm/`、`audio/bgm/`、`web_overlay/audio/`）、
    /// `"sound"` / `"se"` / `"sfx"`（收录 `sound/`、`sfx/`、`audio/sound/`、`audio/sfx/`）与 `"voice"`（收录 `voice/`、`audio/voice/`）。
    pub fn list_audio_files(&self, channel: &str) -> Vec<(String, String)> {
        let cat = normalize_audio_channel(channel);
        let Some(list) = self.by_category.get(cat) else {
            return Vec::new();
        };
        let mut out: Vec<(String, String)> = list
            .iter()
            .filter(|(_, p)| is_audio_path(p))
            .cloned()
            .collect();
        out.sort_by(|a, b| natural_token_cmp(&a.0, &b.0).then_with(|| a.1.cmp(&b.1)));
        out.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
        out
    }

    /// 汇总 `by_category["cg"]` 下的结构化 CG 分组（单图 CG、`<cg_id>-pose*`/`<cg_id>-<variant>` 多层差分 CG 及字母后缀同族归并）。
    ///
    /// 本方法作为全引擎 SKS CG 目录的单一事实源，供 `list_cg_groups`、`GalleryCatalog` 与 `saki_vm` 共享。
    pub fn list_cg_group_infos(&self) -> Vec<SksCgGroupInfo> {
        let Some(list) = self.by_category.get("cg") else {
            return Vec::new();
        };
        struct RawGroup {
            base: Option<String>,
            variants: Vec<(String, String)>,
        }
        let mut grouped: BTreeMap<String, RawGroup> = BTreeMap::new();
        for (sub_stem, path) in list {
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
                let entry = grouped.entry(cg_id.to_string()).or_insert_with(|| RawGroup {
                    base: None,
                    variants: Vec::new(),
                });
                if suffix.eq_ignore_ascii_case("pose1") || suffix.eq_ignore_ascii_case("base") {
                    if entry.base.is_none()
                        || image_path_ext_priority(path)
                            > image_path_ext_priority(entry.base.as_deref().unwrap_or(""))
                    {
                        entry.base = Some(path.clone());
                    }
                } else {
                    let var_id = if suffix.starts_with('-') {
                        format!("-{suffix}")
                    } else {
                        suffix.to_string()
                    };
                    if let Some(existing) = entry.variants.iter_mut().find(|(vid, _)| vid == &var_id)
                    {
                        if image_path_ext_priority(path) > image_path_ext_priority(&existing.1) {
                            existing.1 = path.clone();
                        }
                    } else {
                        entry.variants.push((var_id, path.clone()));
                    }
                }
            } else {
                let entry = grouped.entry(fname.to_string()).or_insert_with(|| RawGroup {
                    base: None,
                    variants: Vec::new(),
                });
                if entry.base.is_none()
                    || image_path_ext_priority(path)
                        > image_path_ext_priority(entry.base.as_deref().unwrap_or(""))
                {
                    entry.base = Some(path.clone());
                }
            }
        }

        // 与 `merge_letter_suffix_cg_groups` 保持完全一致的字母后缀归并规则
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
            let mut merged = grouped.remove(&stem).unwrap_or(RawGroup {
                base: None,
                variants: Vec::new(),
            });
            for member in members {
                if let Some(sub) = grouped.remove(&member) {
                    if let Some(base_path) = sub.base {
                        if !merged.variants.iter().any(|(vid, _)| vid == &member) {
                            merged.variants.push((member.clone(), base_path));
                        }
                    }
                    for (vid, vpath) in sub.variants {
                        let qualified = format!("{member} {vid}");
                        if !merged.variants.iter().any(|(k, _)| k == &qualified) {
                            merged.variants.push((qualified, vpath));
                        }
                    }
                }
            }
            grouped.insert(stem, merged);
        }

        let mut infos: Vec<SksCgGroupInfo> = grouped
            .into_iter()
            .map(|(id, mut raw)| {
                raw.variants
                    .sort_by(|a, b| natural_token_cmp(&a.0, &b.0).then_with(|| a.1.cmp(&b.1)));
                SksCgGroupInfo {
                    id,
                    base: raw.base,
                    variants: raw.variants,
                }
            })
            .collect();
        infos.sort_by(|a, b| natural_token_cmp(&a.id, &b.id));
        infos
    }

    /// 汇总 `by_category["cg"]` 下的单图 CG 与 `<cg_id>-pose*`/`<cg_id>-<variant>` 多层差分 CG 分组。
    pub fn list_cg_groups(&self) -> Vec<(String, Vec<String>)> {
        let mut out: Vec<(String, Vec<String>)> = self
            .list_cg_group_infos()
            .into_iter()
            .map(|info| {
                let specs = info.display_specs();
                (info.id, specs)
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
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

    fn cg_has_base_file(&self, cg_id_lower: &str) -> bool {
        let Some(list) = self.by_category.get("cg") else {
            return false;
        };
        let pose1 = format!("{cg_id_lower}-pose1");
        let base = format!("{cg_id_lower}-base");
        list.iter().any(|(sub_stem, _)| {
            let fname = sub_stem.rsplit('/').next().unwrap_or(sub_stem);
            fname == cg_id_lower || fname == pose1 || fname == base
        })
    }

    fn cg_has_exact_fname(&self, fname_lower: &str) -> bool {
        self.by_category.get("cg").is_some_and(|list| {
            list.iter().any(|(sub_stem, _)| {
                let fname = sub_stem.rsplit('/').next().unwrap_or(sub_stem);
                fname == fname_lower
            })
        })
    }

    /// 判断某规格字符串（如 `"shincg4 8"` / `"shincg4 --blush"` / `"shincg4 pose1 8"` / `"shincg4-8"`）
    /// 是否指向 `by_category["cg"]` 中的多层 CG 差分变体（而非普通背景图或独立单图）。
    pub fn is_cg_variant_spec(&self, spec: &str) -> bool {
        let trimmed = spec.trim();
        if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') {
            return false;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() >= 2 {
            let cg_id = parts[0].to_ascii_lowercase();
            if !self.has_cg(&cg_id) {
                return false;
            }
            let joined_rest = parts[1..].join("-").to_ascii_lowercase();
            if self.cg_has_exact_fname(&format!("{cg_id}-{joined_rest}")) {
                return true;
            }
            for tok in &parts[1..] {
                let tl = tok.to_ascii_lowercase();
                if tl.starts_with("--") {
                    if self.cg_has_exact_fname(&format!("{cg_id}{tl}"))
                        || self.cg_has_exact_fname(&format!("{cg_id}-{}", tl.trim_start_matches('-')))
                    {
                        return true;
                    }
                } else if self.cg_has_exact_fname(&format!("{cg_id}-{tl}"))
                    || self.cg_has_exact_fname(&format!("{cg_id}_{tl}"))
                {
                    return true;
                }
            }
            return false;
        }
        let lower = trimmed.to_ascii_lowercase();
        let Some((cg_id, suffix)) = lower.split_once('-') else {
            return false;
        };
        if cg_id.is_empty()
            || suffix.is_empty()
            || suffix == "pose1"
            || suffix == "base"
            || !self.cg_has_exact_fname(&lower)
        {
            return false;
        }
        self.cg_has_base_file(cg_id)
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

    /// 构建 SKS 资源索引的兼容包装（存在重名图片时按扩展名优先级兜底，新代码请使用 [`Self::try_build_from_store`]）。
    pub fn build_from_store(assets: &dyn AssetStore) -> Self {
        let files = assets.list_files();
        Self::build_from_file_list_internal(&files).0
    }

    fn build_from_file_list_internal(files: &[String]) -> (Self, Vec<DuplicateImageAsset>) {
        let mut index = Self::default();
        // 图片 / 音频 / 视频各自独立比较扩展名优先级，彻底杜绝跨类型互相覆盖
        let mut best_any_prio: HashMap<String, u8> = HashMap::new();
        let mut best_image_prio: HashMap<String, u8> = HashMap::new();
        let mut best_audio_prio: HashMap<String, u8> = HashMap::new();
        let mut best_video_prio: HashMap<String, u8> = HashMap::new();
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
            let aud_prio = audio_ext_priority(ext);
            let vid_prio = video_ext_priority(ext);
            let prio = img_prio.max(aud_prio).max(vid_prio);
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

            // 非 `images/` 资源按图片 / 音频 / 视频分命名空间更新，互不挤占优先级
            upsert_rel_stem_with_prio(
                &mut index.by_rel_stem,
                &mut best_any_prio,
                stripped,
                &norm,
                prio,
            );
            if img_prio > 0 {
                upsert_rel_stem_with_prio(
                    &mut index.image_by_rel_stem,
                    &mut best_image_prio,
                    stripped,
                    &norm,
                    img_prio,
                );
                if let Some(sub_stem) = stripped
                    .strip_prefix("movies/")
                    .or_else(|| stripped.strip_prefix("videos/"))
                {
                    let list = index.by_category.entry("movies".to_string()).or_default();
                    upsert_category_entry(
                        list,
                        sub_stem,
                        &norm,
                        img_prio,
                        image_path_ext_priority,
                        is_anime_movie_image_path,
                    );
                }
            } else if vid_prio > 0 {
                upsert_rel_stem_with_prio(
                    &mut index.video_by_rel_stem,
                    &mut best_video_prio,
                    stripped,
                    &norm,
                    vid_prio,
                );
                if let Some(sub_stem) = stripped
                    .strip_prefix("movies/")
                    .or_else(|| stripped.strip_prefix("videos/"))
                {
                    let list = index.by_category.entry("movies".to_string()).or_default();
                    upsert_category_entry(
                        list,
                        sub_stem,
                        &norm,
                        vid_prio,
                        video_path_ext_priority,
                        is_video_path,
                    );
                }
            } else if aud_prio > 0 {
                upsert_rel_stem_with_prio(
                    &mut index.audio_by_rel_stem,
                    &mut best_audio_prio,
                    stripped,
                    &norm,
                    aud_prio,
                );
                let audio_cat = if let Some(s) = stripped
                    .strip_prefix("music/")
                    .or_else(|| stripped.strip_prefix("bgm/"))
                    .or_else(|| stripped.strip_prefix("audio/bgm/"))
                    .or_else(|| stripped.strip_prefix("web_overlay/audio/"))
                {
                    Some(("music", s))
                } else if let Some(s) = stripped
                    .strip_prefix("sound/")
                    .or_else(|| stripped.strip_prefix("sfx/"))
                    .or_else(|| stripped.strip_prefix("audio/sound/"))
                    .or_else(|| stripped.strip_prefix("audio/sfx/"))
                {
                    Some(("sound", s))
                } else if let Some(s) = stripped
                    .strip_prefix("voice/")
                    .or_else(|| stripped.strip_prefix("audio/voice/"))
                {
                    Some(("voice", s))
                } else {
                    None
                };
                if let Some((c, sub_stem)) = audio_cat {
                    if !sub_stem.is_empty() {
                        let list = index.by_category.entry(c.to_string()).or_default();
                        upsert_category_entry(
                            list,
                            sub_stem,
                            &norm,
                            aud_prio,
                            audio_path_ext_priority,
                            is_audio_path,
                        );
                    }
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

            upsert_rel_stem_with_prio(
                &mut index.image_by_rel_stem,
                &mut best_image_prio,
                stripped,
                norm_path,
                prio,
            );
            upsert_rel_stem_with_prio(
                &mut index.by_rel_stem,
                &mut best_any_prio,
                stripped,
                norm_path,
                prio,
            );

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
                upsert_category_entry(
                    list,
                    sub_stem,
                    norm_path,
                    prio,
                    image_path_ext_priority,
                    is_anime_movie_image_path,
                );
            }

            // 仅从 `images/characters/` 或不属于已知非立绘分类（backgrounds/bg/cg/items/anime）的立绘目录自动发现多层立绘，
            // 彻底阻止背景/CG/道具/动图中的 `-` 后缀污染 `character_layers`
            let is_non_character_category = matches!(
                cat,
                Some("backgrounds" | "cg" | "items" | "anime")
            );
            if !is_non_character_category {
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
        }

        let mut duplicates = Vec::new();
        for (stem, mut paths) in stem_paths {
            paths.sort();
            paths.dedup();
            // `images_by_stem` 严格按扩展名优先级（webp > gif > png > jpg/jpeg > avif）择优，同优先级按路径字典序稳定排序
            if let Some(best) = paths.iter().min_by(|a, b| {
                image_path_ext_priority(b)
                    .cmp(&image_path_ext_priority(a))
                    .then_with(|| a.cmp(b))
            }) {
                index.images_by_stem.insert(stem.clone(), best.clone());
            }
            if paths.len() >= 2 {
                duplicates.push(DuplicateImageAsset { stem, paths });
            }
        }

        for list in index.by_category.values_mut() {
            list.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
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

    fn find_in_single_category<'a>(
        &'a self,
        cat: &str,
        candidates: &[&str],
    ) -> Option<&'a str> {
        let list = self.by_category.get(cat)?;
        for &cand in candidates {
            if cand.is_empty() {
                continue;
            }
            let suffix = format!("/{cand}");
            let best = list
                .iter()
                .filter(|(sub_stem, p)| {
                    is_anime_movie_image_path(p)
                        && (sub_stem == cand || sub_stem.ends_with(&suffix))
                })
                .min_by(|(_, pa), (_, pb)| {
                    image_path_ext_priority(pb)
                        .cmp(&image_path_ext_priority(pa))
                        .then_with(|| pa.cmp(pb))
                })
                .map(|(_, p)| p.as_str());
            if best.is_some() {
                return best;
            }
        }
        None
    }

    /// 按分类优先级查找 `images/` 中的图片 stem（支持空格转 `-`/`_`；查询 `backgrounds`/`bg` 时同时支持 `bg-`/`bg_` 前缀变体）。
    ///
    /// - 先按 `preferred_cats` 顺序在对应 `by_category` 桶中精确/变体匹配；
    /// - 仅当 `allow_fallback_all == true` 时才回退至全 `images/` 索引 `images_by_stem`。
    pub fn lookup_image_stem_in_categories(
        &self,
        stem: &str,
        preferred_cats: &[&str],
        allow_fallback_all: bool,
    ) -> Option<&str> {
        let lower = stem.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        let dash = lower.replace(' ', "-");
        let under = lower.replace(' ', "_");
        let no_bg_dash = dash.strip_prefix("bg-").unwrap_or(&dash);
        let no_bg_under = under.strip_prefix("bg_").unwrap_or(&under);
        let bg_dash = format!("bg-{no_bg_dash}");
        let bg_under = format!("bg_{no_bg_under}");

        let basic_cands = [lower.as_str(), dash.as_str(), under.as_str()];
        let bg_cands = [
            lower.as_str(),
            dash.as_str(),
            under.as_str(),
            no_bg_dash,
            no_bg_under,
            bg_dash.as_str(),
            bg_under.as_str(),
        ];

        let mut include_bg_variants = false;
        for &raw_cat in preferred_cats {
            let Some(norm_cat) = normalize_image_category(raw_cat) else {
                continue;
            };
            let cands: &[&str] = if norm_cat == "backgrounds" {
                include_bg_variants = true;
                &bg_cands
            } else {
                &basic_cands
            };
            if let Some(p) = self.find_in_single_category(norm_cat, cands) {
                return Some(p);
            }
        }

        if allow_fallback_all {
            if include_bg_variants {
                return self.lookup_images_by_stem_variants(&lower);
            }
            return self.lookup_image_stem(&lower);
        }
        None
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

    fn lookup_image_with_slash(&self, rel: &str) -> Option<&str> {
        if rel.is_empty() || rel.ends_with('/') {
            return None;
        }
        let rel_dash = rel.replace(' ', "-");
        let rel_under = rel.replace(' ', "_");
        // 1. 精确相对路径命中（仅图片）
        for cand in [rel_dash.as_str(), rel_under.as_str(), rel] {
            let key = format!("images/{cand}");
            if let Some(p) = self.image_by_rel_stem.get(&key) {
                return Some(p.as_str());
            }
        }

        // 2. 若首段是已知顶层分类（backgrounds/bg/cg/characters/items/anime），严格限定在该分类内查找，严禁跨类串台
        if let Some((first_seg, rest)) = rel.split_once('/') {
            if let Some(norm_cat) = normalize_image_category(first_seg) {
                if rest.is_empty() || rest.ends_with('/') {
                    return None;
                }
                let rest_dash = rest.replace(' ', "-");
                let rest_under = rest.replace(' ', "_");
                if norm_cat == "backgrounds" {
                    for dir in ["backgrounds", "bg"] {
                        for cand in [rest_dash.as_str(), rest_under.as_str(), rest] {
                            let key = format!("images/{dir}/{cand}");
                            if let Some(p) = self.image_by_rel_stem.get(&key) {
                                return Some(p.as_str());
                            }
                        }
                    }
                }
                if !rest.contains('/') {
                    return self.lookup_image_stem_in_categories(rest, &[norm_cat], false);
                }
                let cands = [rest_dash.as_str(), rest_under.as_str(), rest];
                return self.find_in_single_category(norm_cat, &cands);
            }
        }

        // 3. 首段非已知分类（如 `chapter1/cgchan`）：按完整子路径后缀在 `images/` 中匹配，不盲目剥离目录串台
        for cand in [rel_dash.as_str(), rel_under.as_str(), rel] {
            let suffix = format!("/{cand}");
            if let Some((_, p)) = self
                .image_by_rel_stem
                .iter()
                .filter(|(k, _)| k.starts_with("images/") && k.ends_with(&suffix))
                .min_by(|(ka, pa), (kb, pb)| {
                    image_path_ext_priority(pb)
                        .cmp(&image_path_ext_priority(pa))
                        .then_with(|| ka.cmp(kb))
                })
            {
                return Some(p.as_str());
            }
        }
        None
    }

    /// 统一在 `images/` 任意子目录中查找图片（兼容显式子路径、`bg-`/`bg_` 前缀变体与空格转连字符/下划线）。
    /// 当显式指定了已知分类目录前缀（如 `backgrounds/foo`、`cg/bar`、`items/baz`）时严格限定在该分类内，防止跨分类串台。
    pub fn find_image(&self, raw_name: &str) -> Option<&str> {
        let name = raw_name
            .trim()
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_ascii_lowercase();
        if name.is_empty() {
            return None;
        }
        let no_ext = strip_ext_after_slash(&name);
        if no_ext.is_empty() {
            return None;
        }

        if no_ext.contains('/') {
            let rel = no_ext.strip_prefix("assets/").unwrap_or(no_ext);
            let rel = rel.strip_prefix("images/").unwrap_or(rel);
            return self.lookup_image_with_slash(rel);
        }

        self.lookup_images_by_stem_variants(no_ext)
    }

    fn find_gui_fallback(&self, raw_name: &str) -> Option<&str> {
        let name = raw_name
            .trim()
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_ascii_lowercase();
        if name.is_empty() {
            return None;
        }
        let name = strip_ext_after_slash(&name);
        let name = name.strip_prefix("assets/").unwrap_or(name);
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
            if let Some(p) = self.image_by_rel_stem.get(&cand) {
                return Some(p.as_str());
            }
        }
        None
    }

    /// 查找背景图：
    /// - 带目录前缀时严格按目录查找（不跨已知分类串台）；
    /// - 无目录前缀时优先在 `backgrounds`/`bg` 中匹配，其次拒绝孤立多层 CG 差分透明层，再向后兼容回退到其它 `images/` 与 `gui/`。
    pub fn find_background(&self, raw_name: &str) -> Option<&str> {
        self.find_background_strict_or_non_cg_variant(raw_name)
    }

    /// 分类感知的背景查找：背景目录（`backgrounds`/`bg`）永远优先于 CG/道具/立绘目录，
    /// 且绝不把多层 CG 的单层透明差分（如 `shincg4 8` / `shincg4-8`）误当作独立背景返回。
    pub fn find_background_strict_or_non_cg_variant(&self, raw_name: &str) -> Option<&str> {
        let name = raw_name
            .trim()
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_ascii_lowercase();
        if name.is_empty() {
            return None;
        }
        let no_ext = strip_ext_after_slash(&name);
        if no_ext.is_empty() {
            return None;
        }

        if no_ext.contains('/') {
            let rel = no_ext.strip_prefix("assets/").unwrap_or(no_ext);
            if let Some(after_images) = rel.strip_prefix("images/") {
                if let Some(p) = self.lookup_image_with_slash(after_images) {
                    return Some(p);
                }
            } else if let Some(p) = self.lookup_image_with_slash(rel) {
                return Some(p);
            }
            return self.find_gui_fallback(raw_name);
        }

        // 1. 永远优先在 `backgrounds`/`bg` 分类中查找
        if let Some(p) = self.lookup_image_stem_in_categories(no_ext, &["backgrounds"], false) {
            return Some(p);
        }

        // 2. 若规格明确指向多层 CG 的差分透明层，绝不误当作独立背景返回
        if self.is_cg_variant_spec(raw_name) {
            return None;
        }

        // 3. 向后兼容回退至其他 `images/`（如单图 CG `jojo`、道具 `xiayo water`、自定义子目录）与 `gui/`
        if let Some(p) = self.lookup_images_by_stem_variants(no_ext) {
            return Some(p);
        }
        self.find_gui_fallback(raw_name)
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
        let no_ext = strip_ext_after_slash(&name);
        // 1. 优先查 `movies/` 目录下的动图资源（保留 `Assets/movies/smoke.webp`，排除视频）
        if let Some(list) = self.by_category.get("movies") {
            let stripped = no_ext.strip_prefix("assets/").unwrap_or(no_ext);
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
                let suffix = format!("/{cand}");
                if let Some((_, p)) = list.iter().find(|(k, p)| {
                    (k == cand || k.ends_with(&suffix)) && is_anime_movie_image_path(p)
                }) {
                    return Some(p.as_str());
                }
            }
        }
        // 2. 优先 `images/anime/`，再通过 `find_image` 覆盖整个 `images/` 任意子目录
        if !no_ext.contains('/') {
            if let Some(p) = self.lookup_image_stem_in_categories(no_ext, &["anime"], false) {
                return Some(p);
            }
        }
        if let Some(p) = self.find_image(raw_name).filter(|p| is_anime_movie_image_path(p)) {
            return Some(p);
        }
        // 3. 兜底查其他图片逻辑路径
        let stripped = no_ext.strip_prefix("assets/").unwrap_or(no_ext);
        let dash = stripped.replace(' ', "-");
        let under = stripped.replace(' ', "_");
        for cand in [stripped, dash.as_str(), under.as_str()] {
            if let Some(p) = self.image_by_rel_stem.get(cand) {
                return Some(p.as_str());
            }
        }
        // 4. 支持视频叠层动画（如黑底白烟 `smoke.mp4` / `smoke.webm`，走硬件/后台 NV12 线性自遮罩管线）
        self.find_movie(raw_name)
    }

    /// 查找视频资源（严格仅返回视频扩展名 `.mp4`/`.webm`/`.mkv`/`.mov`，绝不退回 `.webp` 等图片）。
    pub fn find_movie(&self, raw_name: &str) -> Option<&str> {
        let cleaned = raw_name
            .trim()
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_ascii_lowercase();
        if cleaned.is_empty() {
            return None;
        }
        let no_ext = strip_ext_after_slash(&cleaned);
        let stripped_assets = no_ext.strip_prefix("assets/").unwrap_or(no_ext);
        if stripped_assets.is_empty() {
            return None;
        }

        // 1. 精确相对路径命中（仅视频命名空间）
        if let Some(p) = self.video_by_rel_stem.get(stripped_assets) {
            return Some(p.as_str());
        }

        // 2. 剥离 `movies/` / `videos/` 前缀后在 `by_category["movies"]` 仅匹配视频文件
        let sub_key = stripped_assets
            .strip_prefix("movies/")
            .or_else(|| stripped_assets.strip_prefix("videos/"))
            .unwrap_or(stripped_assets);
        if sub_key.is_empty() {
            return None;
        }
        let suffix = format!("/{sub_key}");
        if let Some(list) = self.by_category.get("movies") {
            if let Some((_, p)) = list
                .iter()
                .filter(|(k, p)| (k == sub_key || k.ends_with(&suffix)) && is_video_path(p))
                .min_by(|(_, pa), (_, pb)| {
                    video_path_ext_priority(pb)
                        .cmp(&video_path_ext_priority(pa))
                        .then_with(|| pa.cmp(pb))
                })
            {
                return Some(p.as_str());
            }
        }

        // 3. 兜底匹配任意目录的视频文件（仍严格限定在 `video_by_rel_stem`）
        self.video_by_rel_stem
            .iter()
            .filter(|(k, _)| k.as_str() == sub_key || k.ends_with(&suffix))
            .min_by(|(ka, pa), (kb, pb)| {
                video_path_ext_priority(pb)
                    .cmp(&video_path_ext_priority(pa))
                    .then_with(|| ka.cmp(kb))
            })
            .map(|(_, p)| p.as_str())
    }

    /// 判断 `resource_id` 是否命中 `images/items/` 物件特写目录。
    pub fn is_item(&self, resource_id: &str) -> bool {
        let res_lower = resource_id.trim().to_ascii_lowercase();
        if res_lower.is_empty() {
            return false;
        }
        if self
            .image_by_rel_stem
            .contains_key(&format!("images/items/{res_lower}"))
        {
            return true;
        }
        let suffix = format!("/{res_lower}");
        self.by_category.get("items").is_some_and(|list| {
            list.iter()
                .any(|(k, _)| k == &res_lower || k.ends_with(&suffix))
        })
    }

    /// 查找音频资源：优先查目标通道分类，再查其他音频分类与音频相对路径表，严禁返回任何图片或视频文件。
    pub fn find_audio(&self, channel: &str, raw_name: &str) -> Option<&str> {
        let cleaned = raw_name
            .trim()
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_ascii_lowercase();
        if cleaned.is_empty() {
            return None;
        }
        let no_ext = strip_ext_after_slash(&cleaned);
        let stripped_assets = no_ext.strip_prefix("assets/").unwrap_or(no_ext);
        if stripped_assets.is_empty() {
            return None;
        }

        // 1. 若带路径且精确命中音频相对路径表，直接返回（保证为音频扩展名）
        if let Some(p) = self
            .audio_by_rel_stem
            .get(stripped_assets)
            .filter(|p| is_audio_path(p))
        {
            return Some(p.as_str());
        }

        let sub_key = stripped_assets
            .strip_prefix("music/")
            .or_else(|| stripped_assets.strip_prefix("bgm/"))
            .or_else(|| stripped_assets.strip_prefix("audio/bgm/"))
            .or_else(|| stripped_assets.strip_prefix("web_overlay/audio/"))
            .or_else(|| stripped_assets.strip_prefix("sound/"))
            .or_else(|| stripped_assets.strip_prefix("sfx/"))
            .or_else(|| stripped_assets.strip_prefix("audio/sound/"))
            .or_else(|| stripped_assets.strip_prefix("audio/sfx/"))
            .or_else(|| stripped_assets.strip_prefix("voice/"))
            .or_else(|| stripped_assets.strip_prefix("audio/voice/"))
            .unwrap_or(stripped_assets);
        if sub_key.is_empty() {
            return None;
        }
        let suffix = format!("/{sub_key}");

        // 2. 先查目标通道，再查其余音频通道
        let primary = normalize_audio_channel(channel);
        let order = match primary {
            "music" => ["music", "sound", "voice"],
            "voice" => ["voice", "sound", "music"],
            _ => ["sound", "music", "voice"],
        };
        for cat in order {
            if let Some(list) = self.by_category.get(cat) {
                if let Some((_, p)) = list
                    .iter()
                    .filter(|(k, p)| (k == sub_key || k.ends_with(&suffix)) && is_audio_path(p))
                    .min_by(|(_, pa), (_, pb)| {
                        audio_path_ext_priority(pb)
                            .cmp(&audio_path_ext_priority(pa))
                            .then_with(|| pa.cmp(pb))
                    })
                {
                    return Some(p.as_str());
                }
            }
        }

        // 3. 兜底匹配任意目录下的音频文件（仅限 `audio_by_rel_stem`，绝不返回图片/视频）
        self.audio_by_rel_stem
            .iter()
            .filter(|(k, p)| {
                is_audio_path(p) && (k.as_str() == sub_key || k.ends_with(&suffix))
            })
            .min_by(|(ka, pa), (kb, pb)| {
                audio_path_ext_priority(pb)
                    .cmp(&audio_path_ext_priority(pa))
                    .then_with(|| ka.cmp(kb))
            })
            .map(|(_, p)| p.as_str())
    }

    /// 按资源 ID 与姿势名查找首条匹配的姿势规则（大小写不敏感）。
    pub fn pose_rule_for(
        &self,
        resource_id: &str,
        pose: &str,
    ) -> Option<&saki_assets::EditorCharacterPoseRule> {
        let res_lower = resource_id.trim().to_ascii_lowercase();
        let pose_clean = pose.trim();
        if res_lower.is_empty() || pose_clean.is_empty() {
            return None;
        }
        let rules = self.pose_rules.get(&res_lower)?;
        rules.iter().find(|r| r.matches_pose(Some(pose_clean)))
    }

    /// 按 SKS 规则解析角色多图层（优先 `images/characters/`，兼容任意非背景/CG/道具子目录的 `<res>-<pose>`、两层差分 `--`、前景层、配置附加层与单图兜底）。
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

        let lookup_char = |stem: &str| {
            self.lookup_image_stem_in_categories(stem, &["characters"], true)
        };

        // 1. 无 pose/expression 且未发现多层立绘时，直接匹配单图道具/角色
        if pose.is_none()
            && expression.is_none()
            && !self.character_layers.contains_key(&res_lower)
        {
            if let Some(single_path) = lookup_char(&res_lower) {
                return vec![make_plain_layer(single_path, false)];
            }
        }

        let avail = self
            .character_layers
            .get(&res_lower)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut layers: Vec<(usize, ResolvedLayer)> = Vec::new();
        let mut pushed_paths: Vec<String> = Vec::new();
        let push_unique = |layers: &mut Vec<(usize, ResolvedLayer)>,
                           pushed_paths: &mut Vec<String>,
                           lvl: usize,
                           path: &str| {
            if !pushed_paths.iter().any(|p| p == path) {
                pushed_paths.push(path.to_string());
                layers.push((lvl, make_plain_layer(path, false)));
            }
        };

        // 2. 底层 pose：先精确匹配 `<res>-<pose>`；未命中时严格优先找 `pose*`（按自然序），
        // 仅当完全不存在任何 `pose*` token 且没有显式指定表情时，才退回非 pose 单图并标记避免第 3 步重复叠放
        let parsed_expr = CharacterExpressionLayers::parse(expression.unwrap_or(""));
        let mut actual_pose = pose.unwrap_or("pose1").to_ascii_lowercase();
        let mut pose_path = lookup_char(&format!("{res_lower}-{actual_pose}"));
        let mut used_non_pose_fallback = false;
        if pose_path.is_none() {
            // 第一优先级：找可用 `pose*` token（自然序最小，例如 pose2 优先于 pose10，绝不先抓 angry）
            let fallback_pose_tok = avail
                .iter()
                .filter(|t| t.starts_with("pose") && !t.ends_with("-foreground"))
                .min_by(|a, b| natural_token_cmp(a, b));
            if let Some(tok) = fallback_pose_tok {
                actual_pose = tok.clone();
                pose_path = lookup_char(&format!("{res_lower}-{actual_pose}"));
            } else if parsed_expr.layers.is_empty() {
                // 第二优先级（无任何 `pose*` 且未显式指定表情）：回退首个非差分/非帽子/非前景图作为唯一底图
                let fallback_non_pose = avail
                    .iter()
                    .filter(|t| {
                        !t.starts_with('-')
                            && !t.ends_with("-foreground")
                            && t.as_str() != "hat"
                    })
                    .min_by(|a, b| {
                        a.contains('-')
                            .cmp(&b.contains('-'))
                            .then_with(|| natural_token_cmp(a, b))
                    });
                if let Some(tok) = fallback_non_pose {
                    actual_pose = tok.clone();
                    pose_path = lookup_char(&format!("{res_lower}-{actual_pose}"));
                    used_non_pose_fallback = pose_path.is_some();
                }
            }
        }
        if let Some(p) = pose_path {
            push_unique(&mut layers, &mut pushed_paths, 0, p);
        }

        // 3. 多层差分（第一层 `-expr`，第二层 `--overlay` 并兼容回退 `-overlay`）
        let active_pose_rule = self.pose_rule_for(&res_lower, &actual_pose);
        let skip_layer1 = active_pose_rule.is_some_and(|r| r.no_expression);
        let skip_layer2 = active_pose_rule.is_some_and(|r| r.no_expression && !r.allow_overlays);
        if !parsed_expr.layers.is_empty() {
            for layer in &parsed_expr.layers {
                if layer.level <= 1 && skip_layer1 {
                    continue;
                }
                if layer.level >= 2 && skip_layer2 {
                    continue;
                }
                let expr_name = layer.name.to_ascii_lowercase();
                let found: Option<&str>;
                if layer.level <= 1 {
                    let mut f = lookup_char(&format!("{res_lower}-{expr_name}"));
                    // 第一层缺图时回退首个可用非 pose 差分
                    if f.is_none() {
                        if let Some(def_tok) = avail.iter().find(|t| {
                            !t.starts_with('-')
                                && !t.starts_with("pose")
                                && *t != "hat"
                                && !t.ends_with("-foreground")
                        }) {
                            f = lookup_char(&format!("{res_lower}-{def_tok}"));
                        }
                    }
                    found = f;
                } else {
                    let dashes = "-".repeat(layer.level);
                    let canonical = format!("{res_lower}{dashes}{expr_name}");
                    let legacy = format!("{res_lower}-{expr_name}");
                    found = lookup_char(&canonical).or_else(|| lookup_char(&legacy));
                }
                if let Some(p) = found {
                    push_unique(&mut layers, &mut pushed_paths, layer.level, p);
                }
            }
        } else if pose_path.is_some() && !used_non_pose_fallback && !skip_layer1 {
            // 未指定表情且命中真实 pose 底图，尝试找默认第一层差分（若存在且与底图不重复）
            if let Some(def_tok) = avail.iter().find(|t| {
                !t.starts_with('-')
                    && !t.starts_with("pose")
                    && *t != "hat"
                    && !t.ends_with("-foreground")
            }) {
                if let Some(p) = lookup_char(&format!("{res_lower}-{def_tok}")) {
                    push_unique(&mut layers, &mut pushed_paths, 1, p);
                }
            }
        }

        // 4. 姿势前景层（`<res>-<pose>-foreground`）
        if let Some(p) = lookup_char(&format!("{res_lower}-{actual_pose}-foreground")) {
            push_unique(&mut layers, &mut pushed_paths, 98, p);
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
                    push_unique(&mut layers, &mut pushed_paths, 99 + idx, path);
                } else if !rule.overlay_suffix.is_empty() {
                    let suffix = rule.overlay_suffix.trim().to_ascii_lowercase();
                    if let Some(p) = lookup_char(&format!("{res_lower}-{suffix}")) {
                        push_unique(&mut layers, &mut pushed_paths, 99 + idx, p);
                    }
                }
            }
        }

        // 若以上均未命中，兜底查找直接匹配的单图 `<res>`
        if layers.is_empty() {
            if let Some(p) = lookup_char(&res_lower) {
                push_unique(&mut layers, &mut pushed_paths, 0, p);
            }
        }

        layers.sort_by_key(|(lvl, _)| *lvl);
        layers.into_iter().map(|(_, l)| l).collect()
    }

    fn find_first_cg_pose_fallback(&self, res_lower: &str) -> Option<&str> {
        let list = self.by_category.get("cg")?;
        let prefix = format!("{res_lower}-pose");
        list.iter()
            .filter_map(|(sub_stem, path)| {
                let fname = sub_stem.rsplit('/').next().unwrap_or(sub_stem);
                if fname.starts_with(&prefix) && !fname.ends_with("-foreground") {
                    let tok = &fname[res_lower.len() + 1..];
                    if !tok.contains('-') {
                        return Some((tok, path.as_str()));
                    }
                }
                None
            })
            .min_by(|(ta, pa), (tb, pb)| {
                natural_token_cmp(ta, tb)
                    .then_with(|| image_path_ext_priority(pb).cmp(&image_path_ext_priority(pa)))
                    .then_with(|| pa.cmp(pb))
            })
            .map(|(_, p)| p)
    }

    /// 解析 SKS `cg` 命令的全屏插画图层（优先 `images/cg/`，兼容任意 `images/` 子目录、多段 `-` 与单层透明差分自动补底图）。
    pub fn resolve_cg_layers(
        &self,
        resource_id: &str,
        pose: Option<&str>,
        expression: Option<&str>,
    ) -> Vec<ResolvedLayer> {
        self.resolve_cg_spec_layers(resource_id, pose, expression)
    }

    /// 统一的 SKS CG 规格图层栈解析入口：
    /// - 支持分离参数 `("shincg4", None, Some("8"))` 与组合规格 `("shincg4 8", None, None)` / `("shincg4-8", None, None)`；
    /// - 支持多段 `-` 组合（如 `cg1-pose1-happy` 或 `("cg1", Some("pose1"), Some("happy"))`）；
    /// - 确保单层透明差分（如 `shincg4 8`）自动拼出 `[shincg4-pose1.webp, shincg4-8.webp]` 并去重。
    pub fn resolve_cg_spec_layers(
        &self,
        cg_id: &str,
        pose: Option<&str>,
        expression: Option<&str>,
    ) -> Vec<ResolvedLayer> {
        let trimmed = cg_id.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }

        // 若调用方直接把完整规格字符串（如 `"shincg4 8"` / `"cg1 pose1 happy"`）作为 `cg_id` 传入，自动拆解
        if pose.is_none() && expression.is_none() && trimmed.contains(char::is_whitespace) {
            let (split_id, split_pose, split_expr) = split_sks_cg_spec(trimmed);
            if !split_id.is_empty() && (split_pose.is_some() || split_expr.is_some()) {
                return self.resolve_cg_spec_layers(
                    split_id,
                    split_pose.as_deref(),
                    split_expr.as_deref(),
                );
            }
        }

        let res_lower = trimmed.to_ascii_lowercase();
        let lookup_cg = |stem: &str| self.lookup_image_stem_in_categories(stem, &["cg"], true);

        // 若传入无空格的连字符变体名（如 `"shincg4-8"` 或 `"cg1-pose1-happy"`）且其对应 CG 组存在底图，自动补齐底图再叠该差分
        if pose.is_none() && expression.is_none() {
            if let Some((base_id, suffix)) = res_lower.split_once('-') {
                if !base_id.is_empty()
                    && !suffix.is_empty()
                    && suffix != "pose1"
                    && suffix != "base"
                {
                    // 多段 `<id>-pose*-<expr>` 优先以 `<id>-pose*` 作底图，其次 `<id>` / `<id>-pose1` / `<id>-base`
                    let multi_pose_base = suffix.split_once('-').and_then(|(p_seg, _)| {
                        if p_seg.starts_with("pose") {
                            lookup_cg(&format!("{base_id}-{p_seg}"))
                        } else {
                            None
                        }
                    });
                    let group_base = multi_pose_base
                        .or_else(|| lookup_cg(base_id))
                        .or_else(|| lookup_cg(&format!("{base_id}-pose1")))
                        .or_else(|| lookup_cg(&format!("{base_id}-base")))
                        .or_else(|| self.find_first_cg_pose_fallback(base_id));
                    if let (Some(base_p), Some(var_p)) = (group_base, lookup_cg(&res_lower)) {
                        let mut out = vec![make_plain_layer(base_p, true)];
                        if var_p != base_p {
                            out.push(make_plain_layer(var_p, true));
                        }
                        return out;
                    }
                }
            }
        }

        let mut layers = Vec::new();
        let mut pushed_paths: Vec<String> = Vec::new();
        let push_unique = |layers: &mut Vec<ResolvedLayer>,
                           pushed_paths: &mut Vec<String>,
                           p: &str| {
            if !pushed_paths.iter().any(|existing| existing == p) {
                pushed_paths.push(p.to_string());
                layers.push(make_plain_layer(p, true));
            }
        };

        // 1. 尝试匹配 pose 底图或单张 CG（兼容多段 `pose1-happy` 写法）
        let pose_lower = pose.map(|p| p.trim().to_ascii_lowercase()).filter(|p| !p.is_empty());
        if let Some(p_tok) = pose_lower.as_deref() {
            if let Some((p_head, _)) = p_tok.split_once('-') {
                if p_head.starts_with("pose") {
                    if let Some(base_p) = lookup_cg(&format!("{res_lower}-{p_head}")) {
                        push_unique(&mut layers, &mut pushed_paths, base_p);
                    }
                }
            }
            let candidate = format!("{res_lower}-{p_tok}");
            if let Some(p) = lookup_cg(&candidate) {
                push_unique(&mut layers, &mut pushed_paths, p);
            }
        }
        if layers.is_empty() {
            if let Some(p) = lookup_cg(&res_lower)
                .or_else(|| lookup_cg(&format!("{res_lower}-pose1")))
                .or_else(|| lookup_cg(&format!("{res_lower}-base")))
                .or_else(|| self.find_first_cg_pose_fallback(&res_lower))
            {
                push_unique(&mut layers, &mut pushed_paths, p);
            }
        }

        // 2. 尝试匹配 CG 差分图层（支持多段 `<res>-<pose>-<expr>`、标准 `<res>--<expr>`、`<res>-<expr>` 与 `<res>_<expr>`）
        if let Some(expr_str) = expression {
            let parsed = CharacterExpressionLayers::parse(expr_str);
            for l in &parsed.layers {
                let en = l.name.to_ascii_lowercase();
                let dashes = "-".repeat(l.level);
                let cand_pose_expr = pose_lower
                    .as_deref()
                    .map(|p_tok| format!("{res_lower}-{p_tok}{dashes}{en}"));
                let cand_canonical = format!("{res_lower}{dashes}{en}");
                let cand_single = format!("{res_lower}-{en}");
                let cand_under = format!("{res_lower}_{en}");
                if let Some(p) = cand_pose_expr
                    .as_deref()
                    .and_then(&lookup_cg)
                    .or_else(|| lookup_cg(&cand_canonical))
                    .or_else(|| lookup_cg(&cand_single))
                    .or_else(|| lookup_cg(&cand_under))
                {
                    push_unique(&mut layers, &mut pushed_paths, p);
                }
            }
        }

        // 3. 若未直接命中，回退到角色多层解析并设为铺满视口
        if layers.is_empty() {
            let mut ch = self.resolve_character_layers(trimmed, pose, expression);
            for l in &mut ch {
                l.fit_to_viewport = true;
            }
            return ch;
        }
        layers
    }

    /// 结合 `sks_characters` 角色/CG 别名表解析完整 CG 规格字符串（如 `"cg_alias 8"` / `"shincg4 pose1 happy"` / `"cg1-pose1-happy"`）。
    pub fn resolve_cg_spec_with_aliases(
        &self,
        cg_spec: &str,
        sks_characters: &HashMap<String, SksCharacterDecl>,
    ) -> Vec<ResolvedLayer> {
        let trimmed = cg_spec.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let resolve_alias = |key: &str| -> Option<&str> {
            sks_characters
                .get(key)
                .or_else(|| {
                    sks_characters
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(key))
                        .map(|(_, v)| v)
                })
                .map(|c| c.resource_id.as_str())
        };

        let (raw_id, pose, expr) = split_sks_cg_spec(trimmed);
        if raw_id.is_empty() {
            return Vec::new();
        }
        if let Some(mapped) = resolve_alias(raw_id) {
            return self.resolve_cg_spec_layers(mapped, pose.as_deref(), expr.as_deref());
        }
        // 支持单 token 连字符写法中的别名，如 `"alias-pose1-happy"` / `"alias-8"`
        if pose.is_none() && expr.is_none() {
            if let Some((prefix, rest)) = raw_id.split_once('-') {
                if let Some(mapped) = resolve_alias(prefix) {
                    let rewritten = format!("{mapped}-{rest}");
                    return self.resolve_cg_spec_layers(&rewritten, None, None);
                }
            }
        }
        self.resolve_cg_spec_layers(raw_id, pose.as_deref(), expr.as_deref())
    }
}

/// 将同族单图字母后缀变体（如 `cg004a` + `cg004b`、或 `cg001a..d` 与 `cg001`）归并到同一 CG 分组。
/// 仅当 `<stem><digit><single_ascii_letter>` 存在至少 2 个同族条目（含其它字母变体或 `<stem>` 本体）时合并，
/// 避免把独立单图（如 `cg_intro_01`、`jojo`）误归组。
pub fn merge_letter_suffix_cg_groups(grouped: &mut BTreeMap<String, Vec<String>>) {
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
    fn find_anime_resolves_animated_images_and_falls_back_to_videos() {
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
        assert_eq!(index.find_anime("OP"), Some("Assets/movies/OP.mp4"));
        assert_eq!(index.find_anime("movies/OP"), Some("Assets/movies/OP.mp4"));
        assert_eq!(index.find_anime("intro"), Some("Assets/movies/intro.webm"));
        assert_eq!(index.find_anime("dual"), Some("Assets/movies/dual.webp"));
        assert_eq!(index.find_movie("OP"), Some("Assets/movies/OP.mp4"));
        assert_eq!(index.find_movie("dual"), Some("Assets/movies/dual.mp4"));
    }

    #[test]
    fn images_by_stem_respects_extension_priority_over_lexicographic_order() {
        let store = MemAssetStore {
            files: vec![
                "Assets/images/backgrounds/sky.avif".into(),
                "Assets/images/backgrounds/sky.jpg".into(),
                "Assets/images/backgrounds/sky.png".into(),
                "Assets/images/backgrounds/sky.webp".into(),
                "Assets/images/backgrounds/anim.png".into(),
                "Assets/images/backgrounds/anim.gif".into(),
                "Assets/images/backgrounds/photo.avif".into(),
                "Assets/images/backgrounds/photo.jpg".into(),
            ],
        };
        let index = SksAssetIndex::build_from_store(&store);
        assert_eq!(
            index.find_image("sky"),
            Some("Assets/images/backgrounds/sky.webp")
        );
        assert_eq!(
            index.find_background("sky"),
            Some("Assets/images/backgrounds/sky.webp")
        );
        assert_eq!(
            index.find_image("anim"),
            Some("Assets/images/backgrounds/anim.gif")
        );
        assert_eq!(
            index.find_image("photo"),
            Some("Assets/images/backgrounds/photo.jpg")
        );
    }

    #[test]
    fn find_movie_never_returns_images_and_strips_prefixes_across_media_namespaces() {
        let store = MemAssetStore {
            files: vec![
                // .webp 先于 .webm/.mp4 出现，绝不能把视频优先级挤掉
                "Assets/movies/dual.webp".into(),
                "Assets/movies/dual.webm".into(),
                "Assets/movies/dual.mp4".into(),
                "Assets/movies/smoke.webp".into(),
                "Assets/videos/ending_cut.webm".into(),
                "Assets/movies/ch1/opening.mkv".into(),
            ],
        };
        let index = SksAssetIndex::build_from_store(&store);

        assert_eq!(index.find_movie("dual"), Some("Assets/movies/dual.mp4"));
        assert_eq!(
            index.find_movie("movies/dual"),
            Some("Assets/movies/dual.mp4")
        );
        assert_eq!(
            index.find_movie("Assets/movies/dual.mp4"),
            Some("Assets/movies/dual.mp4")
        );
        assert_eq!(
            index.find_movie("assets/videos/dual"),
            Some("Assets/movies/dual.mp4")
        );
        assert_eq!(
            index.find_movie("videos/ending_cut.webm"),
            Some("Assets/videos/ending_cut.webm")
        );
        assert_eq!(
            index.find_movie("ch1/opening"),
            Some("Assets/movies/ch1/opening.mkv")
        );
        // 仅有 .webp 动图时 find_movie 必须返回 None，而 find_anime 正常返回 .webp
        assert_eq!(index.find_movie("smoke"), None);
        assert_eq!(index.find_movie("movies/smoke"), None);
        assert_eq!(index.find_movie("Assets/movies/smoke.webp"), None);
        assert_eq!(index.find_anime("smoke"), Some("Assets/movies/smoke.webp"));
        assert_eq!(index.find_anime("dual"), Some("Assets/movies/dual.webp"));
    }

    #[test]
    fn find_audio_and_list_audio_files_cover_all_bgm_dirs_and_never_return_non_audio() {
        let store = MemAssetStore {
            files: vec![
                "Assets/music/main_theme.mp3".into(),
                "Assets/bgm/main_theme.ogg".into(),
                "Assets/audio/bgm/night_walk.ogg".into(),
                "assets/web_overlay/audio/title_loop.wav".into(),
                "Assets/sound/click.wav".into(),
                "Assets/voice/hero_01.ogg".into(),
                // 同名或同目录的非音频文件绝不能被当作音频返回
                "Assets/music/cover.png".into(),
                "Assets/images/backgrounds/theme_img.webp".into(),
                "Assets/movies/op_vid.mp4".into(),
            ],
        };
        let index = SksAssetIndex::build_from_store(&store);

        // music 通道自动优先高优先级扩展名（ogg > mp3）并涵盖 bgm/audio/bgm/web_overlay/audio
        assert_eq!(
            index.find_audio("music", "main_theme"),
            Some("Assets/bgm/main_theme.ogg")
        );
        assert_eq!(
            index.find_audio("music", "night_walk"),
            Some("Assets/audio/bgm/night_walk.ogg")
        );
        assert_eq!(
            index.find_audio("music", "title_loop"),
            Some("assets/web_overlay/audio/title_loop.wav")
        );
        assert_eq!(
            index.find_audio("music", "Assets/audio/bgm/night_walk.ogg"),
            Some("Assets/audio/bgm/night_walk.ogg")
        );
        // 跨音频通道回退（用 sound 通道查 music 文件仍能命中音频）
        assert_eq!(
            index.find_audio("sound", "night_walk"),
            Some("Assets/audio/bgm/night_walk.ogg")
        );
        assert_eq!(
            index.find_audio("voice", "hero_01"),
            Some("Assets/voice/hero_01.ogg")
        );

        // 严禁返回图片或视频
        assert_eq!(index.find_audio("music", "cover"), None);
        assert_eq!(index.find_audio("music", "music/cover.png"), None);
        assert_eq!(index.find_audio("music", "theme_img"), None);
        assert_eq!(
            index.find_audio("music", "images/backgrounds/theme_img"),
            None
        );
        assert_eq!(index.find_audio("music", "op_vid"), None);
        assert_eq!(index.find_audio("music", "movies/op_vid.mp4"), None);

        // list_audio_files 去重、排序且不包含非音频文件
        let music_list = index.list_audio_files("music");
        assert_eq!(
            music_list,
            vec![
                ("main_theme".into(), "Assets/bgm/main_theme.ogg".into()),
                ("night_walk".into(), "Assets/audio/bgm/night_walk.ogg".into()),
                (
                    "title_loop".into(),
                    "assets/web_overlay/audio/title_loop.wav".into()
                ),
            ]
        );
        assert_eq!(
            index.list_audio_files("sound"),
            vec![("click".into(), "Assets/sound/click.wav".into())]
        );
        assert_eq!(
            index.list_audio_files("voice"),
            vec![("hero_01".into(), "Assets/voice/hero_01.ogg".into())]
        );
    }

    #[test]
    fn category_aware_lookup_prevents_cross_category_bleed_and_cg_variant_misrouting() {
        let store = MemAssetStore {
            files: vec![
                "Assets/images/backgrounds/room.png".into(),
                "Assets/images/cg/room.webp".into(),
                "Assets/images/backgrounds/school.webp".into(),
                "Assets/images/cg/jojo.webp".into(),
                "Assets/images/cg/shincg4/shincg4-pose1.webp".into(),
                "Assets/images/cg/shincg4/shincg4-8.webp".into(),
                "Assets/images/cg/shincg4/shincg4--blush.webp".into(),
            ],
        };
        let index = SksAssetIndex::build_from_store(&store);

        // 背景目录永远优先于 CG 目录（即使 CG 是更高优先级的 .webp）
        assert_eq!(
            index.find_background("room"),
            Some("Assets/images/backgrounds/room.png")
        );
        assert_eq!(
            index.lookup_image_stem_in_categories("room", &["cg"], false),
            Some("Assets/images/cg/room.webp")
        );

        // 显式指定已知分类前缀时绝不跨类串台
        assert_eq!(index.find_background("backgrounds/jojo"), None);
        assert_eq!(index.find_background("cg/school"), None);
        assert_eq!(index.find_image("backgrounds/jojo"), None);
        assert_eq!(index.find_image("cg/school"), None);

        // 多层 CG 差分规格识别准确，且绝不会被 find_background 当作单层背景误返回
        assert!(index.has_cg("shincg4"));
        assert!(index.is_cg_variant_spec("shincg4 8"));
        assert!(index.is_cg_variant_spec("shincg4-8"));
        assert!(index.is_cg_variant_spec("shincg4 --blush"));
        assert!(!index.is_cg_variant_spec("jojo"));
        assert!(!index.is_cg_variant_spec("school"));
        assert_eq!(index.find_background("shincg4 8"), None);
        assert_eq!(index.find_background("shincg4-8"), None);
        assert_eq!(index.find_background("shincg4 --blush"), None);
        // 独立单图 CG 仍向后兼容
        assert_eq!(
            index.find_background("jojo"),
            Some("Assets/images/cg/jojo.webp")
        );
    }

    #[test]
    fn character_layers_ignore_non_character_categories_and_missing_pose1_never_duplicates_expr() {
        let store = MemAssetStore {
            files: vec![
                // 非立绘目录中的含 `-` 资源不得污染 character_layers
                "Assets/images/backgrounds/home-yuu.webp".into(),
                "Assets/images/bg/park-yoru.webp".into(),
                "Assets/images/cg/shincg4/shincg4-pose1.webp".into(),
                "Assets/images/cg/shincg4/shincg4-8.webp".into(),
                "Assets/images/items/xiayo-water.webp".into(),
                "Assets/images/anime/rain-loop.webp".into(),
                // 角色 A：缺少 pose1，有 pose2 / pose10 / angry / happy
                "Assets/images/characters/hero/hero-pose2.webp".into(),
                "Assets/images/characters/hero/hero-pose10.webp".into(),
                "Assets/images/characters/hero/hero-angry.webp".into(),
                "Assets/images/characters/hero/hero-happy.webp".into(),
                // 角色 B：完全没有任何 pose*，仅有 angry / happy
                "Assets/images/characters/npc/npc-angry.webp".into(),
                "Assets/images/characters/npc/npc-happy.webp".into(),
            ],
        };
        let index = SksAssetIndex::try_build_from_store(&store).expect("no duplicates");
        let char_map = index.list_character_layers();

        assert!(!char_map.contains_key("home"));
        assert!(!char_map.contains_key("park"));
        assert!(!char_map.contains_key("shincg4"));
        assert!(!char_map.contains_key("xiayo"));
        assert!(!char_map.contains_key("rain"));
        assert!(char_map.contains_key("hero"));
        assert!(char_map.contains_key("npc"));

        // 缺 pose1 时必须优先选 pose2（自然序最小），再叠默认表情，绝不把 angry 当底图叠两遍
        let hero_default = index.resolve_character_layers("hero", None, None);
        assert_eq!(
            layer_paths(&hero_default),
            vec![
                "Assets/images/characters/hero/hero-pose2.webp",
                "Assets/images/characters/hero/hero-angry.webp",
            ]
        );

        let hero_happy = index.resolve_character_layers("hero", Some("pose1"), Some("happy"));
        assert_eq!(
            layer_paths(&hero_happy),
            vec![
                "Assets/images/characters/hero/hero-pose2.webp",
                "Assets/images/characters/hero/hero-happy.webp",
            ]
        );

        // 完全无 pose* 时，绝不把同一张表情图叠放两遍
        let npc_default = index.resolve_character_layers("npc", None, None);
        assert_eq!(
            layer_paths(&npc_default),
            vec!["Assets/images/characters/npc/npc-angry.webp"]
        );
        let npc_happy = index.resolve_character_layers("npc", None, Some("happy"));
        assert_eq!(
            layer_paths(&npc_happy),
            vec!["Assets/images/characters/npc/npc-happy.webp"]
        );
    }

    #[test]
    fn list_cg_group_infos_and_resolve_cg_layers_handle_variants_multi_dash_and_aliases() {
        let store = MemAssetStore {
            files: vec![
                "Assets/images/cg/shincg4/shincg4-pose1.webp".into(),
                "Assets/images/cg/shincg4/shincg4-8.webp".into(),
                "Assets/images/cg/shincg4/shincg4--blush.webp".into(),
                "Assets/images/cg/cg1/cg1-pose1.webp".into(),
                "Assets/images/cg/cg1/cg1-pose1-happy.webp".into(),
                "Assets/images/cg/cg004a.webp".into(),
                "Assets/images/cg/cg004b.webp".into(),
                "Assets/images/cg/cg001.webp".into(),
                "Assets/images/cg/cg001a.webp".into(),
                "Assets/images/cg/cg001b.webp".into(),
                "Assets/images/cg/jojo.webp".into(),
            ],
        };
        let index = SksAssetIndex::try_build_from_store(&store).expect("no duplicates");

        let infos = index.list_cg_group_infos();
        let shincg4 = infos.iter().find(|g| g.id == "shincg4").expect("shincg4");
        assert_eq!(
            shincg4.base.as_deref(),
            Some("Assets/images/cg/shincg4/shincg4-pose1.webp")
        );
        assert_eq!(
            shincg4.variants,
            vec![
                (
                    "--blush".into(),
                    "Assets/images/cg/shincg4/shincg4--blush.webp".into()
                ),
                ("8".into(), "Assets/images/cg/shincg4/shincg4-8.webp".into()),
            ]
        );
        assert_eq!(
            shincg4.display_specs(),
            vec!["shincg4", "shincg4 --blush", "shincg4 8"]
        );

        // 字母后缀归并与 list_cg_groups 保持完全一致
        let cg004 = infos.iter().find(|g| g.id == "cg004").expect("cg004");
        assert_eq!(cg004.base, None);
        assert_eq!(cg004.display_specs(), vec!["cg004a", "cg004b"]);

        let cg001 = infos.iter().find(|g| g.id == "cg001").expect("cg001");
        assert_eq!(cg001.base.as_deref(), Some("Assets/images/cg/cg001.webp"));
        assert_eq!(cg001.display_specs(), vec!["cg001", "cg001a", "cg001b"]);

        // shincg4 8 无论哪种传参形式都拼出 [底图, 差分] 两层
        let expected_shincg4_8 = vec![
            "Assets/images/cg/shincg4/shincg4-pose1.webp",
            "Assets/images/cg/shincg4/shincg4-8.webp",
        ];
        assert_eq!(
            layer_paths(&index.resolve_cg_layers("shincg4", None, Some("8"))),
            expected_shincg4_8
        );
        assert_eq!(
            layer_paths(&index.resolve_cg_spec_layers("shincg4 8", None, None)),
            expected_shincg4_8
        );
        assert_eq!(
            layer_paths(&index.resolve_cg_spec_layers("shincg4-8", None, None)),
            expected_shincg4_8
        );

        // 多段 `-`（cg1-pose1-happy）
        let expected_cg1_happy = vec![
            "Assets/images/cg/cg1/cg1-pose1.webp",
            "Assets/images/cg/cg1/cg1-pose1-happy.webp",
        ];
        assert_eq!(
            layer_paths(&index.resolve_cg_layers("cg1", Some("pose1"), Some("happy"))),
            expected_cg1_happy
        );
        assert_eq!(
            layer_paths(&index.resolve_cg_spec_layers("cg1-pose1-happy", None, None)),
            expected_cg1_happy
        );
        assert_eq!(
            layer_paths(&index.resolve_cg_spec_layers("cg1 pose1-happy", None, None)),
            expected_cg1_happy
        );

        // sks_characters 别名解析
        let mut sks_chars = HashMap::new();
        sks_chars.insert(
            "shin_alias".to_string(),
            SksCharacterDecl {
                id: "shin_alias".into(),
                display_name: String::new(),
                resource_id: "shincg4".into(),
                default_pose_id: None,
                slot_id: None,
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        assert_eq!(
            layer_paths(&index.resolve_cg_spec_with_aliases("shin_alias 8", &sks_chars)),
            expected_shincg4_8
        );
        assert_eq!(
            layer_paths(&index.resolve_cg_spec_with_aliases("shin_alias-8", &sks_chars)),
            expected_shincg4_8
        );
    }
}
