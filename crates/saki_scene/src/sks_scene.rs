//! SakiEngine `.sks` 场景语义模块：
//! - `SksAssetIndex`：兼容 `Assets/images/{backgrounds,characters,cg,items}` 与 `images/...`、`assets/...` 的无后缀资源索引；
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

fn split_trailing_number(s: &str) -> (&str, Option<u64>) {
    let idx = s
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_ascii_digit())
        .last()
        .map(|(i, _)| i);
    match idx {
        Some(i) if i > 0 => match s[i..].parse::<u64>() {
            Ok(n) => (&s[..i], Some(n)),
            Err(_) => (s, None),
        },
        _ => (s, None),
    }
}

fn natural_token_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (pa, na) = split_trailing_number(a);
    let (pb, nb) = split_trailing_number(b);
    pa.cmp(pb)
        .then_with(|| match (na, nb) {
            (Some(x), Some(y)) => x.cmp(&y),
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        })
        .then_with(|| a.cmp(b))
}

#[derive(Debug, Clone, Default)]
pub struct SksAssetIndex {
    /// 规范化去扩展名后的相对路径（小写） -> 真实 `AssetStore` 逻辑路径
    /// 例如 `"images/backgrounds/bg-school"` -> `"Assets/images/backgrounds/bg-school.webp"`
    by_rel_stem: HashMap<String, String>,
    /// 按类别（`"backgrounds"`, `"characters"`, `"cg"`, `"items"`, `"music"`, `"sound"`, `"voice"`, `"movies"`）分组的 `(stem_lower, full_path)`
    by_category: HashMap<String, Vec<(String, String)>>,
    /// 角色 ID（小写） -> 可用磁盘图层 token 列表（已排序）
    character_layers: HashMap<String, Vec<String>>,
    /// 角色特定姿势附加图层规则（由 `ProjectConfig.character_pose_overlays` 注入，key 为角色资源 ID 小写）
    pub pose_overlays: BTreeMap<String, Vec<saki_assets::PoseOverlayConfig>>,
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
    pub fn build_from_store(assets: &dyn AssetStore) -> Self {
        let mut index = Self::default();
        let mut best_prio: HashMap<String, u8> = HashMap::new();
        let mut char_layer_sets: BTreeMap<String, Vec<String>> = BTreeMap::new();

        for rel in assets.list_files() {
            let norm = rel.replace('\\', "/");
            let lower = norm.to_ascii_lowercase();
            let Some(dot) = lower.rfind('.') else {
                continue;
            };
            let ext = &lower[dot + 1..];
            let prio = image_ext_priority(ext)
                .max(audio_ext_priority(ext))
                .max(video_ext_priority(ext));
            if prio == 0 {
                continue;
            }
            let stem_full = &lower[..dot];
            // 剥去可能的前导 `assets/` 前缀，生成标准逻辑键
            let stripped = stem_full
                .strip_prefix("assets/")
                .unwrap_or(stem_full)
                .to_string();

            let should_update = best_prio
                .get(&stripped)
                .is_none_or(|&old| prio >= old);
            if should_update {
                best_prio.insert(stripped.clone(), prio);
                index.by_rel_stem.insert(stripped.clone(), norm.clone());
            }

            // 识别类别并登记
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
            } else if let Some(s) = stripped.strip_prefix("music/") {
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

                if c == "characters" {
                    let fname = sub_stem.rsplit('/').next().unwrap_or(sub_stem);
                    if let Some(dash) = fname.find('-') {
                        let res_id = &fname[..dash];
                        let layer_part = &fname[dash + 1..];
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
        }

        for list in index.by_category.values_mut() {
            list.sort_by(|a, b| a.0.cmp(&b.0));
        }
        for (k, mut v) in char_layer_sets {
            v.sort();
            index.character_layers.insert(k, v);
        }
        index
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

    pub fn find_background(&self, raw_name: &str) -> Option<&str> {
        let name = raw_name
            .trim()
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_ascii_lowercase();
        if name.is_empty() {
            return None;
        }
        let dash = name.replace(' ', "-");
        let under = name.replace(' ', "_");
        let no_bg_dash = dash.strip_prefix("bg-").unwrap_or(&dash);
        let no_bg_under = under.strip_prefix("bg_").unwrap_or(&under);

        let candidates = [
            format!("images/backgrounds/{dash}"),
            format!("images/backgrounds/{under}"),
            format!("images/backgrounds/{name}"),
            format!("images/backgrounds/{no_bg_dash}"),
            format!("images/backgrounds/{no_bg_under}"),
            format!("images/backgrounds/bg-{no_bg_dash}"),
            format!("images/bg/{no_bg_under}"),
            format!("images/bg/{dash}"),
            format!("images/{dash}"),
            format!("images/{under}"),
        ];
        for cand in &candidates {
            if let Some(p) = self.by_rel_stem.get(cand) {
                return Some(p.as_str());
            }
        }
        // 在 backgrounds 分类里按文件名末尾匹配（兼容子目录）
        if let Some(list) = self.by_category.get("backgrounds") {
            for target in [dash.as_str(), under.as_str(), no_bg_dash, no_bg_under] {
                if let Some((_, p)) = list
                    .iter()
                    .find(|(k, _)| k == target || k.ends_with(&format!("/{target}")))
                {
                    return Some(p.as_str());
                }
            }
        }
        // 回退至 gui/ 目录（例如 `title` 命中 `Assets/gui/title.webp`）
        let gui_candidates = [
            format!("gui/{dash}"),
            format!("gui/{under}"),
            format!("gui/{name}"),
        ];
        for cand in &gui_candidates {
            if let Some(p) = self.by_rel_stem.get(cand) {
                return Some(p.as_str());
            }
        }
        // 回退至 images/cg/ 目录（兼容 `scene jojo` / `scene cg_cp0_q1` 直接切单张 CG，含子目录与 `cg/` 前缀）
        let no_cg_dash = dash.strip_prefix("cg/").unwrap_or(&dash);
        let no_cg_under = under.strip_prefix("cg/").unwrap_or(&under);
        let no_cg_name = name.strip_prefix("cg/").unwrap_or(&name);
        for target in [no_cg_dash, no_cg_under, no_cg_name] {
            if target.is_empty() {
                continue;
            }
            let cand = format!("images/cg/{target}");
            if let Some(p) = self.by_rel_stem.get(&cand) {
                return Some(p.as_str());
            }
        }
        if let Some(list) = self.by_category.get("cg") {
            for target in [no_cg_dash, no_cg_under, no_cg_name] {
                if target.is_empty() {
                    continue;
                }
                if let Some((_, p)) = list
                    .iter()
                    .find(|(k, _)| k == target || k.ends_with(&format!("/{target}")))
                {
                    return Some(p.as_str());
                }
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
        let dash = name.replace(' ', "-");
        let under = name.replace(' ', "_");
        for cat in ["anime", "movies", "cg", "backgrounds", "items"] {
            if let Some(list) = self.by_category.get(cat) {
                for cand in [name.as_str(), dash.as_str(), under.as_str()] {
                    if let Some((_, p)) = list.iter().find(|(k, p)| {
                        (k == cand || k.ends_with(&format!("/{cand}")))
                            && (cat != "movies" || is_anime_movie_image_path(p))
                    }) {
                        return Some(p.as_str());
                    }
                }
            }
        }
        self.find_by_rel_stem(&name)
            .or_else(|| self.find_by_rel_stem(&dash))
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

    /// 按 SKS 规则解析角色多图层（支持 `items/`、`characters/<res>-<pose>`、两层差分 `--`、前景层与帽子层）。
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

        // 1. 优先检查 items/<resource_id>（物件特写，兼容子目录）
        let item_path = self
            .find_by_rel_stem(&format!("images/items/{res_lower}"))
            .or_else(|| {
                let suffix = format!("/{res_lower}");
                self.by_category.get("items").and_then(|list| {
                    list.iter()
                        .find(|(k, _)| k == &res_lower || k.ends_with(&suffix))
                        .map(|(_, p)| p.as_str())
                })
            });
        if let Some(item_path) = item_path {
            return vec![make_plain_layer(item_path, false)];
        }

        let char_list = self
            .by_category
            .get("characters")
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let find_in_characters = |stem: &str| -> Option<&str> {
            let direct_key = format!("images/characters/{stem}");
            if let Some(p) = self.by_rel_stem.get(&direct_key) {
                return Some(p.as_str());
            }
            let suffix = format!("/{stem}");
            char_list
                .iter()
                .find(|(k, _)| k == stem || k.ends_with(&suffix))
                .map(|(_, p)| p.as_str())
        };

        let avail = self
            .character_layers
            .get(&res_lower)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut layers: Vec<(usize, ResolvedLayer)> = Vec::new();

        // 2. 底层 pose
        let mut actual_pose = pose.unwrap_or("pose1").to_ascii_lowercase();
        let mut pose_path = find_in_characters(&format!("{res_lower}-{actual_pose}"));
        if pose_path.is_none() {
            if let Some(fallback_pose) = avail.iter().find(|t| {
                !t.starts_with('-')
                    && (t.starts_with("pose") || !t.contains('-'))
                    && !t.ends_with("-foreground")
                    && *t != "hat"
            }) {
                actual_pose = fallback_pose.clone();
                pose_path = find_in_characters(&format!("{res_lower}-{actual_pose}"));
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
                    let mut f = find_in_characters(&format!("{res_lower}-{expr_name}"));
                    // 第一层缺图时回退首个可用非 pose 差分
                    if f.is_none() {
                        if let Some(def_tok) = avail.iter().find(|t| {
                            !t.starts_with('-')
                                && !t.starts_with("pose")
                                && *t != "hat"
                                && !t.ends_with("-foreground")
                        }) {
                            f = find_in_characters(&format!("{res_lower}-{def_tok}"));
                        }
                    }
                    found = f;
                } else {
                    let dashes = "-".repeat(layer.level);
                    let canonical = format!("{res_lower}{dashes}{expr_name}");
                    let legacy = format!("{res_lower}-{expr_name}");
                    found = find_in_characters(&canonical)
                        .or_else(|| find_in_characters(&legacy));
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
                if let Some(p) = find_in_characters(&format!("{res_lower}-{def_tok}")) {
                    layers.push((1, make_plain_layer(p, false)));
                }
            }
        }

        // 4. 姿势前景层（`<res>-<pose>-foreground`）
        if let Some(p) = find_in_characters(&format!("{res_lower}-{actual_pose}-foreground")) {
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
                    if let Some(p) = find_in_characters(&format!("{res_lower}-{suffix}")) {
                        layers.push((99 + idx, make_plain_layer(p, false)));
                    }
                }
            }
        }

        // 若以上均未命中，兜底查找直接匹配的单一角色图 `characters/<res>`（兼容子目录）
        if layers.is_empty() {
            if let Some(p) = find_in_characters(&res_lower) {
                layers.push((0, make_plain_layer(p, false)));
            }
        }

        layers.sort_by_key(|(lvl, _)| *lvl);
        layers.into_iter().map(|(_, l)| l).collect()
    }

    /// 解析 SKS `cg` 命令的全屏插画图层（优先在 `images/cg/` 查找，支持差分叠加与回退）。
    pub fn resolve_cg_layers(
        &self,
        resource_id: &str,
        pose: Option<&str>,
        expression: Option<&str>,
    ) -> Vec<ResolvedLayer> {
        let res_lower = resource_id.trim().to_ascii_lowercase();
        let cg_list = self.by_category.get("cg").map(Vec::as_slice).unwrap_or(&[]);

        let find_in_cg = |target_name: &str| -> Option<&str> {
            cg_list
                .iter()
                .find(|(k, _)| k == target_name || k.ends_with(&format!("/{target_name}")))
                .map(|(_, p)| p.as_str())
        };

        let mut layers = Vec::new();
        // 1. 尝试直接匹配单张 CG 或 pose 底图
        if let Some(p_tok) = pose {
            let candidate = format!("{res_lower}-{}", p_tok.to_ascii_lowercase());
            if let Some(p) = find_in_cg(&candidate) {
                layers.push(make_plain_layer(p, true));
            }
        }
        if layers.is_empty() {
            if let Some(p) = find_in_cg(&res_lower)
                .or_else(|| find_in_cg(&format!("{res_lower}-pose1")))
                .or_else(|| find_in_cg(&format!("{res_lower}-base")))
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
                if let Some(p) = find_in_cg(&cand_canonical)
                    .or_else(|| find_in_cg(&cand_single))
                    .or_else(|| find_in_cg(&cand_under))
                {
                    layers.push(make_plain_layer(p, true));
                }
            }
        }

        // 3. 若 cg/ 目录未找到，回退到角色多层解析并设为铺满视口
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

    let map_props = |props: &[(String, f64)]| -> Vec<(String, Expr)> {
        let mut out = Vec::new();
        for (k, delta) in props {
            match k.to_ascii_lowercase().as_str() {
                "xcenter" | "x" => out.push(("xpos".into(), Expr::Float(base_x + delta))),
                "ycenter" | "y" => out.push(("ypos".into(), Expr::Float(base_y + delta))),
                "scale" => {
                    if let Some(bs) = base_scale {
                        let target = if bs > 0.0 {
                            (bs + delta).max(0.05)
                        } else {
                            (1.0 + delta).max(0.05)
                        };
                        out.push(("viewport_height_scale".into(), Expr::Float(target)));
                    } else {
                        out.push(("zoom".into(), Expr::Float((base_zoom + delta).max(0.05))));
                    }
                }
                "alpha" => {
                    out.push(("alpha".into(), Expr::Float((base_alpha + delta).clamp(0.0, 1.0))))
                }
                "rotation" | "rotate" => out.push(("rotate".into(), Expr::Float(base_rot + delta))),
                "reveal" | "reveal_bottom" | "revealbottom" => {
                    out.push(("reveal_bottom".into(), Expr::Float(delta.clamp(0.0, 1.0))))
                }
                "maskreveal" | "mask_reveal" => {
                    out.push(("mask_reveal".into(), Expr::Float(delta.clamp(0.0, 1.0))))
                }
                _ => {}
            }
        }
        out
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

/// 对图层中所有 `auto_position == true` 且非隐藏的非背景立绘执行 SKS 智能站位分布（默认 `1280×720` 画布）。
pub fn relayout_auto_positions(objs: &mut [SceneObject]) {
    relayout_auto_positions_for_canvas(objs, [crate::VIRTUAL_WIDTH, crate::VIRTUAL_HEIGHT]);
}

/// 按指定虚拟画布尺寸对图层中所有 `auto_position == true` 且非隐藏的非背景立绘执行 SKS 智能站位分布。
pub fn relayout_auto_positions_for_canvas(objs: &mut [SceneObject], canvas_size: [f32; 2]) {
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
        } else {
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
    fn find_background_falls_back_to_cg_while_preserving_priority_and_nested_paths() {
        let store = MemAssetStore {
            files: vec![
                "images/backgrounds/shared.png".into(),
                "images/cg/shared.webp".into(),
                "gui/title.webp".into(),
                "images/cg/title.webp".into(),
                "images/cg/jojo.png".into(),
                "images/cg/jojo.webp".into(),
                "images/cg/cg_cp0_q1.avif".into(),
                "images/cg/cg_cp0_q1.jpg".into(),
                "images/cg/cg_cp0_q1.webp".into(),
                "images/cg/chapter1/cgchan.webp".into(),
                "images/cg/shincg7/shincg7-pose1.webp".into(),
            ],
        };
        let index = SksAssetIndex::build_from_store(&store);

        // 1. 同名文件优先命中 images/backgrounds/ 与 gui/
        assert_eq!(
            index.find_background("shared"),
            Some("images/backgrounds/shared.png")
        );
        assert_eq!(index.find_background("title"), Some("gui/title.webp"));

        // 2. 仅存在于 images/cg/ 时自动回退，且遵循扩展名优先级 webp > png > jpg > avif 与大小写不敏感
        assert_eq!(index.find_background("jojo"), Some("images/cg/jojo.webp"));
        assert_eq!(index.find_background("JOJO"), Some("images/cg/jojo.webp"));
        assert_eq!(
            index.find_background("cg_cp0_q1"),
            Some("images/cg/cg_cp0_q1.webp")
        );

        // 3. 兼容 `cg/` 前缀写法与嵌套子目录
        assert_eq!(
            index.find_background("cg/jojo"),
            Some("images/cg/jojo.webp")
        );
        assert_eq!(
            index.find_background("cgchan"),
            Some("images/cg/chapter1/cgchan.webp")
        );
        assert_eq!(
            index.find_background("chapter1/cgchan"),
            Some("images/cg/chapter1/cgchan.webp")
        );
        assert_eq!(
            index.find_background("cg/chapter1/cgchan"),
            Some("images/cg/chapter1/cgchan.webp")
        );
        assert_eq!(
            index.find_background("cg/cgchan"),
            Some("images/cg/chapter1/cgchan.webp")
        );

        // 4. 多层差分 CG 不存在同名底图时不会误匹配 `-pose1`
        assert_eq!(index.find_background("shincg7"), None);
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
