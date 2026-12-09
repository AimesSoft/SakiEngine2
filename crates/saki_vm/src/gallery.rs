//! 鉴赏档案（Gallery）数据模型与通用目录加载（优先读取 `gallery/catalog.json`，缺失时自动扫描项目资源目录）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use saki_assets::{AssetStore, ProjectConfig};
use saki_scene::{SksAssetIndex, split_background_time_variant};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryCgVariant {
    pub id: String,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryCgEntry {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub base: String,
    #[serde(default)]
    pub thumbnail: String,
    #[serde(default)]
    pub variants: Vec<GalleryCgVariant>,
    #[serde(default)]
    pub animated: bool,
    #[serde(default)]
    pub is_animated: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub locked: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryOutfitLighting {
    #[serde(default)]
    pub dusk: String,
    #[serde(default)]
    pub night: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryOutfit {
    pub id: String,
    pub title: String,
    pub path: String,
    #[serde(default)]
    pub lighting: GalleryOutfitLighting,
    /// 可选附加叠加层（如特定姿势的帽子或饰品图层）。
    #[serde(default)]
    pub overlay_path: Option<String>,
    /// 可选竖直归一化偏移。
    #[serde(default)]
    pub y_offset: f32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryStickerEntry {
    pub id: String,
    pub title: String,
    pub path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GalleryBackgroundVariant {
    pub id: String,
    pub title: String,
    pub time: String,
    pub path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryBackgroundEntry {
    pub id: String,
    pub title: String,
    pub path: String,
    #[serde(default)]
    pub variants: Vec<GalleryBackgroundVariant>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryNamedAsset {
    pub id: String,
    pub title: String,
    pub path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryCharacterEntry {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub size: [u32; 2],
    #[serde(default)]
    pub default_expression: String,
    #[serde(default)]
    pub outfits: Vec<GalleryOutfit>,
    #[serde(default)]
    pub expressions: Vec<GalleryNamedAsset>,
    #[serde(default)]
    pub extras: Vec<GalleryNamedAsset>,
    #[serde(default)]
    pub details: Vec<GalleryNamedAsset>,
}

impl GalleryCharacterEntry {
    pub fn default_expression_index(&self) -> usize {
        if self.default_expression.is_empty() {
            return 0;
        }
        self.expressions
            .iter()
            .position(|e| e.id == self.default_expression)
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GallerySceneVariant {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub time: String,
    pub path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GallerySceneEntry {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub variants: Vec<GallerySceneVariant>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryMusicMix {
    pub id: String,
    pub title: String,
    pub path: String,
    #[serde(default)]
    pub collection: String,
    #[serde(default)]
    pub duration: f32,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryMusicEntry {
    pub id: String,
    pub title: String,
    pub path: String,
    #[serde(default)]
    pub collection: String,
    #[serde(default)]
    pub duration: f32,
    #[serde(default)]
    pub cover: String,
    #[serde(default)]
    pub mixes: Vec<GalleryMusicMix>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryFilmEntry {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub collection: String,
    pub path: String,
    #[serde(default)]
    pub thumbnail: String,
    #[serde(default)]
    pub duration: f32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryCatalog {
    #[serde(rename = "musicCover", default)]
    pub music_cover: String,
    #[serde(default)]
    pub cgs: Vec<GalleryCgEntry>,
    #[serde(default)]
    pub characters: Vec<GalleryCharacterEntry>,
    #[serde(default)]
    pub scenes: Vec<GallerySceneEntry>,
    #[serde(default)]
    pub stickers: Vec<GalleryStickerEntry>,
    #[serde(default)]
    pub backgrounds: Vec<GalleryBackgroundEntry>,
    #[serde(default)]
    pub music: Vec<GalleryMusicEntry>,
    #[serde(default)]
    pub films: Vec<GalleryFilmEntry>,
}

fn resolve_existing_path(store: &dyn AssetStore, rel: &str) -> Option<String> {
    if store.exists(rel) {
        return Some(rel.to_string());
    }
    let lower_assets = format!("assets/{rel}");
    if store.exists(&lower_assets) {
        return Some(lower_assets);
    }
    let upper_assets = format!("Assets/{rel}");
    if store.exists(&upper_assets) {
        return Some(upper_assets);
    }
    None
}

fn strip_assets_prefix(path: &str) -> &str {
    path.strip_prefix("assets/")
        .or_else(|| path.strip_prefix("Assets/"))
        .unwrap_or(path)
}

fn is_image_ext(ext: &str) -> bool {
    matches!(ext, "webp" | "png" | "jpg" | "jpeg" | "gif" | "avif")
}

fn is_video_ext(ext: &str) -> bool {
    matches!(ext, "mp4" | "webm" | "mkv" | "mov")
}

fn split_ext(path: &str) -> Option<(&str, String)> {
    let dot = path.rfind('.')?;
    let stem = &path[..dot];
    let ext = path[dot + 1..].to_ascii_lowercase();
    Some((stem, ext))
}

fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    fn split(s: &str) -> (&str, Option<u32>) {
        let idx = s
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_ascii_digit())
            .last()
            .map(|(i, _)| i);
        match idx {
            Some(i) => (&s[..i], s[i..].parse::<u32>().ok()),
            None => (s, None),
        }
    }
    let (pa, na) = split(a);
    let (pb, nb) = split(b);
    pa.cmp(pb)
        .then_with(|| match (na, nb) {
            (Some(x), Some(y)) => x.cmp(&y),
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        })
        .then_with(|| a.cmp(b))
}

fn detect_animated_asset(store: &dyn AssetStore, path: &str, ext: &str) -> bool {
    if ext == "gif" {
        return true;
    }
    if ext == "webp" {
        if let Ok(bytes) = store.read_bytes(path) {
            let head = &bytes[..bytes.len().min(64)];
            if head.windows(4).any(|w| w == b"ANIM") {
                return true;
            }
        }
    }
    false
}

pub(crate) fn split_bg_time_suffix(stem: &str) -> (&str, &'static str, &'static str) {
    let (base, period) = split_background_time_variant(stem);
    match period {
        Some("morning") => (base, "朝", "day"),
        Some("dusk") => {
            let lower = stem.to_ascii_lowercase();
            let cn = if lower.ends_with("-yuu2")
                || lower.ends_with("_yuu2")
                || lower.ends_with(" yuu2")
            {
                "暮"
            } else {
                "夕"
            };
            (base, cn, "dusk")
        }
        Some("night") => (base, "夜", "night"),
        _ => (base, "昼", "day"),
    }
}

impl GalleryCatalog {
    pub fn load_from_store(store: &dyn AssetStore, hidden_end_unlocked: bool) -> Self {
        Self::load_from_store_with_config(store, &ProjectConfig::default(), hidden_end_unlocked)
    }

    pub fn load_from_store_with_config(
        store: &dyn AssetStore,
        config: &ProjectConfig,
        hidden_end_unlocked: bool,
    ) -> Self {
        Self::load_from_store_with_config_and_files(store, config, hidden_end_unlocked, None)
    }

    /// 加载鉴赏目录，支持复用调用方已枚举的资产文件列表以避免初始化期重复递归扫盘。
    pub fn load_from_store_with_config_and_files(
        store: &dyn AssetStore,
        config: &ProjectConfig,
        hidden_end_unlocked: bool,
        prefetched_files: Option<&[String]>,
    ) -> Self {
        let catalog_candidates = [
            "gallery/catalog.json",
            "assets/gallery/catalog.json",
            "Assets/gallery/catalog.json",
            "assets/web_overlay/gallery/catalog.json",
            "web_overlay/gallery/catalog.json",
        ];
        for path in catalog_candidates {
            if let Ok(raw) = store.read_text(path) {
                if let Ok(mut catalog) = serde_json::from_str::<Self>(&raw) {
                    catalog.apply_project_config_overrides(config);
                    catalog.apply_unlock_state(hidden_end_unlocked);
                    return catalog;
                }
            }
        }

        let mut catalog = match prefetched_files {
            Some(files) => Self::scan_from_file_list(store, files, config),
            None => Self::scan_from_store(store, config),
        };
        catalog.apply_project_config_overrides(config);
        catalog.apply_unlock_state(hidden_end_unlocked);
        catalog
    }

    fn apply_project_config_overrides(&mut self, config: &ProjectConfig) {
        if !config.gallery.music.is_empty() {
            self.music.retain(|m| {
                let entry = config
                    .gallery
                    .music
                    .get(&m.path)
                    .or_else(|| config.gallery.music.get(&m.id));
                entry.is_none_or(|e| e.enabled)
            });
            for m in &mut self.music {
                if let Some(entry) = config
                    .gallery
                    .music
                    .get(&m.path)
                    .or_else(|| config.gallery.music.get(&m.id))
                {
                    if !entry.title.trim().is_empty() {
                        m.title = entry.title.clone();
                    }
                }
            }
        }
        if !config.gallery.cgs.is_empty() {
            for cg in &mut self.cgs {
                if let Some(entry) = config
                    .gallery
                    .cgs
                    .get(&cg.id)
                    .or_else(|| config.gallery.cgs.get(&cg.base))
                {
                    if !entry.title.trim().is_empty() {
                        cg.title = entry.title.clone();
                    }
                }
            }
        }
    }

    /// 通用资源目录自动扫描：从 `images/characters/`、`stickers/`、`images/cg/`、`images/backgrounds/`、`music/`、`movies/` 动态生成鉴赏目录。
    pub fn scan_from_store(store: &dyn AssetStore, config: &ProjectConfig) -> Self {
        let all_files = store.list_files();
        Self::scan_from_file_list(store, &all_files, config)
    }

    pub fn scan_from_file_list(
        store: &dyn AssetStore,
        all_files: &[String],
        config: &ProjectConfig,
    ) -> Self {
        let mut catalog = Self::default();
        let sks_index = SksAssetIndex::try_build_from_file_list(all_files)
            .unwrap_or_else(|_| SksAssetIndex::build_from_store(store));

        // 1. 角色立绘（按 `images/characters/` 下的 `<char_id>-<token>.<ext>` 与 `<char_id>--<overlay>.<ext>` 自动分组）
        struct CharBucket {
            outfits: Vec<(String, String)>,
            expressions: Vec<(String, String)>,
            extras: Vec<(String, String)>,
            all_by_stem: BTreeMap<String, String>,
        }
        let mut char_buckets: BTreeMap<String, CharBucket> = BTreeMap::new();
        for f in all_files {
            let norm = strip_assets_prefix(f);
            let Some(rest) = norm.strip_prefix("images/characters/") else {
                continue;
            };
            let Some((stem_path, ext)) = split_ext(rest) else {
                continue;
            };
            if !is_image_ext(&ext) {
                continue;
            }
            let fname = stem_path.rsplit('/').next().unwrap_or(stem_path);
            let lower_fname = fname.to_ascii_lowercase();
            let Some(dash) = lower_fname.find('-') else {
                continue;
            };
            let char_id = &lower_fname[..dash];
            let token = &lower_fname[dash + 1..];
            if char_id.is_empty() || token.is_empty() {
                continue;
            }
            let bucket = char_buckets.entry(char_id.to_string()).or_insert_with(|| CharBucket {
                outfits: Vec::new(),
                expressions: Vec::new(),
                extras: Vec::new(),
                all_by_stem: BTreeMap::new(),
            });
            bucket
                .all_by_stem
                .entry(lower_fname.clone())
                .or_insert_with(|| f.clone());
            if token.ends_with("-foreground") || token == "hat" {
                continue;
            }
            if let Some(extra_raw) = token.strip_prefix('-') {
                let extra_id = extra_raw.trim_start_matches('-');
                if !extra_id.is_empty()
                    && !extra_id.ends_with("-foreground")
                    && extra_id != "hat"
                    && !bucket.extras.iter().any(|(id, _)| id == extra_id)
                {
                    bucket.extras.push((extra_id.to_string(), f.clone()));
                }
                continue;
            }
            if token.starts_with("pose") {
                if !bucket.outfits.iter().any(|(id, _)| id == token) {
                    bucket.outfits.push((token.to_string(), f.clone()));
                }
            } else if !bucket.expressions.iter().any(|(id, _)| id == token) {
                bucket.expressions.push((token.to_string(), f.clone()));
            }
        }
        for (char_id, mut bucket) in char_buckets {
            bucket.outfits.sort_by(|(a, _), (b, _)| natural_cmp(a, b));
            bucket.expressions.sort_by(|(a, _), (b, _)| natural_cmp(a, b));
            bucket.extras.sort_by(|(a, _), (b, _)| natural_cmp(a, b));
            let overlay_rules = config.character_pose_overlays.get(&char_id);
            let outfits: Vec<GalleryOutfit> = bucket
                .outfits
                .into_iter()
                .enumerate()
                .map(|(idx, (pose_id, path))| {
                    let mut overlay_path = None;
                    let mut y_offset = 0.0;
                    if let Some(rules) = overlay_rules {
                        for rule in rules {
                            let matched = rule.poses.is_empty()
                                || rule.poses.iter().any(|p| p.eq_ignore_ascii_case(&pose_id));
                            if matched {
                                if let Some(p) = rule
                                    .overlay_path
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .and_then(|s| resolve_existing_path(store, s))
                                {
                                    overlay_path = Some(p);
                                    y_offset = rule.y_offset;
                                    break;
                                } else if !rule.overlay_suffix.is_empty() {
                                    let key = format!(
                                        "{char_id}-{}",
                                        rule.overlay_suffix.trim().to_ascii_lowercase()
                                    );
                                    if let Some(p) = bucket.all_by_stem.get(&key) {
                                        overlay_path = Some(p.clone());
                                        y_offset = rule.y_offset;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    GalleryOutfit {
                        id: pose_id,
                        title: format!("姿势 {}", idx + 1),
                        path,
                        lighting: GalleryOutfitLighting::default(),
                        overlay_path,
                        y_offset,
                    }
                })
                .collect();
            let default_expression = bucket
                .expressions
                .first()
                .map(|(id, _)| id.clone())
                .unwrap_or_default();
            let expressions: Vec<GalleryNamedAsset> = bucket
                .expressions
                .into_iter()
                .map(|(expr_id, path)| GalleryNamedAsset {
                    title: expr_id.clone(),
                    id: expr_id,
                    path,
                })
                .collect();
            let extras: Vec<GalleryNamedAsset> = bucket
                .extras
                .into_iter()
                .map(|(extra_id, path)| GalleryNamedAsset {
                    title: extra_id.clone(),
                    id: extra_id,
                    path,
                })
                .collect();
            if !outfits.is_empty() || !expressions.is_empty() {
                catalog.characters.push(GalleryCharacterEntry {
                    id: char_id.clone(),
                    title: char_id,
                    size: [1080, 1920],
                    default_expression,
                    outfits,
                    expressions,
                    extras,
                    details: Vec::new(),
                });
            }
        }

        // 2. 表情包（`stickers/` 目录）
        let mut stickers: Vec<(u32, GalleryStickerEntry)> = Vec::new();
        for f in all_files {
            let norm = strip_assets_prefix(f);
            let Some(rest) = norm.strip_prefix("stickers/") else {
                continue;
            };
            let Some((stem, ext)) = split_ext(rest) else {
                continue;
            };
            if !is_image_ext(&ext) {
                continue;
            }
            let fname = stem.rsplit('/').next().unwrap_or(stem);
            let id_str = fname.strip_prefix("sticker_").unwrap_or(fname);
            if id_str.is_empty() || stickers.iter().any(|(_, e)| e.id == id_str) {
                continue;
            }
            let order = id_str.parse::<u32>().unwrap_or(u32::MAX);
            stickers.push((
                order,
                GalleryStickerEntry {
                    id: id_str.to_string(),
                    title: format!("表情包 #{id_str}"),
                    path: f.clone(),
                },
            ));
        }
        stickers.sort_by(|(oa, ea), (ob, eb)| oa.cmp(ob).then_with(|| natural_cmp(&ea.id, &eb.id)));
        catalog.stickers = stickers.into_iter().map(|(_, e)| e).collect();

        // 3. CG（复用 `SksAssetIndex::list_cg_group_infos()` 作为单一事实源，自动对齐底图识别与字母后缀同族归并）
        let is_animated_path = |path: &str| {
            split_ext(path)
                .map(|(_, ext)| detect_animated_asset(store, path, &ext))
                .unwrap_or(false)
        };
        for info in sks_index.list_cg_group_infos() {
            let mut animated = info.base.as_deref().is_some_and(&is_animated_path);
            for (_, vpath) in &info.variants {
                animated |= is_animated_path(vpath);
            }
            let base = match info.base {
                Some(p) => p,
                None => match info.variants.first() {
                    Some((_, p)) => p.clone(),
                    None => continue,
                },
            };
            let mut variants: Vec<GalleryCgVariant> = info
                .variants
                .into_iter()
                .map(|(vid, path)| GalleryCgVariant {
                    id: vid,
                    path: Some(path),
                })
                .collect();
            if variants.is_empty() {
                variants.push(GalleryCgVariant {
                    id: "default".into(),
                    path: Some(base.clone()),
                });
            }
            catalog.cgs.push(GalleryCgEntry {
                id: info.id.clone(),
                title: info.id,
                thumbnail: base.clone(),
                base,
                variants,
                animated,
                is_animated: animated,
                hidden: false,
                locked: false,
            });
        }

        // 4. 背景（`images/backgrounds/` 或 `images/bg/` 按时间后缀自动归组，并同步填充 `scenes`）
        struct BgBucket {
            variants: Vec<(GalleryBackgroundVariant, GallerySceneVariant)>,
        }
        let mut bg_buckets: BTreeMap<String, BgBucket> = BTreeMap::new();
        for f in all_files {
            let norm = strip_assets_prefix(f);
            let Some(rest) = norm
                .strip_prefix("images/backgrounds/")
                .or_else(|| norm.strip_prefix("images/bg/"))
            else {
                continue;
            };
            let Some((stem_path, ext)) = split_ext(rest) else {
                continue;
            };
            if !is_image_ext(&ext) {
                continue;
            }
            let fname = stem_path.rsplit('/').next().unwrap_or(stem_path);
            if fname.is_empty() {
                continue;
            }
            let (group_id, cn_time, scene_time) = split_bg_time_suffix(fname);
            let bucket = bg_buckets
                .entry(group_id.to_string())
                .or_insert_with(|| BgBucket {
                    variants: Vec::new(),
                });
            if bucket.variants.iter().any(|(v, _)| v.id == fname) {
                continue;
            }
            bucket.variants.push((
                GalleryBackgroundVariant {
                    id: fname.to_string(),
                    title: fname.to_string(),
                    time: cn_time.to_string(),
                    path: f.clone(),
                },
                GallerySceneVariant {
                    id: fname.to_string(),
                    title: fname.to_string(),
                    time: scene_time.to_string(),
                    path: f.clone(),
                },
            ));
        }
        for (group_id, mut bucket) in bg_buckets {
            bucket
                .variants
                .sort_by(|(a, _), (b, _)| natural_cmp(&a.id, &b.id));
            if let Some((first, _)) = bucket.variants.first() {
                if catalog.music_cover.is_empty() {
                    catalog.music_cover = first.path.clone();
                }
                let first_path = first.path.clone();
                let (bg_variants, scene_variants): (Vec<_>, Vec<_>) =
                    bucket.variants.into_iter().unzip();
                catalog.backgrounds.push(GalleryBackgroundEntry {
                    id: group_id.clone(),
                    title: group_id.clone(),
                    path: first_path,
                    variants: bg_variants,
                });
                catalog.scenes.push(GallerySceneEntry {
                    id: group_id.clone(),
                    title: group_id,
                    variants: scene_variants,
                });
            }
        }

        // 5. 音乐（复用 `SksAssetIndex::list_audio_files("music")`，同步覆盖 `music/`、`bgm/`、`audio/bgm/`、`web_overlay/audio/`）
        let mut music_files: Vec<(String, String)> = Vec::new();
        for (stem_path, path) in sks_index.list_audio_files("music") {
            let id = stem_path.rsplit('/').next().unwrap_or(&stem_path);
            if !id.is_empty() && !music_files.iter().any(|(k, _)| k.eq_ignore_ascii_case(id)) {
                music_files.push((id.to_string(), path));
            }
        }
        music_files.sort_by(|(a, _), (b, _)| natural_cmp(a, b));
        for (track_id, path) in music_files {
            catalog.music.push(GalleryMusicEntry {
                id: track_id.clone(),
                title: track_id,
                path,
                collection: "Soundtrack".into(),
                duration: 0.0,
                cover: catalog.music_cover.clone(),
                mixes: Vec::new(),
            });
        }

        // 6. 影片（`movies/` 或 `videos/` 目录，排除 `web_overlay/videos/` 后期滤镜）
        let mut film_files: Vec<(String, String)> = Vec::new();
        for f in all_files {
            let norm = strip_assets_prefix(f);
            if norm.starts_with("web_overlay/videos/") {
                continue;
            }
            let Some(rest) = norm
                .strip_prefix("movies/")
                .or_else(|| norm.strip_prefix("videos/"))
            else {
                continue;
            };
            let Some((stem_path, ext)) = split_ext(rest) else {
                continue;
            };
            if !is_video_ext(&ext) {
                continue;
            }
            let id = stem_path.rsplit('/').next().unwrap_or(stem_path);
            if !id.is_empty() && !film_files.iter().any(|(k, _)| k == id) {
                film_files.push((id.to_string(), f.clone()));
            }
        }
        film_files.sort_by(|(a, _), (b, _)| natural_cmp(a, b));
        for (film_id, path) in film_files {
            catalog.films.push(GalleryFilmEntry {
                id: film_id.clone(),
                title: film_id,
                collection: "Movies".into(),
                path,
                thumbnail: catalog.music_cover.clone(),
                duration: 0.0,
            });
        }

        catalog
    }

    pub fn apply_unlock_state(&mut self, hidden_end_unlocked: bool) {
        for cg in &mut self.cgs {
            if cg.hidden || cg.id == "hidden_end" {
                cg.hidden = true;
                cg.locked = !hidden_end_unlocked;
            } else {
                cg.locked = false;
            }
        }
    }

    /// 排除 `gallery.exclude_characters` 中指定的角色，并按优先级解析各角色显示名：
    /// `gallery.character_titles[id]` -> `characters.sks` 同 `resource_id` 的显示名 -> `id`。
    pub fn apply_character_filters_and_titles<F, G>(
        &mut self,
        config: &ProjectConfig,
        localize: F,
        sks_display_name: G,
    ) where
        F: Fn(&str) -> String,
        G: Fn(&str) -> Option<String>,
    {
        if !config.gallery.exclude_characters.is_empty() {
            self.characters.retain(|ch| {
                !config
                    .gallery
                    .exclude_characters
                    .iter()
                    .any(|ex| ex.trim().eq_ignore_ascii_case(&ch.id))
            });
        }
        for ch in &mut self.characters {
            let cfg_title = config
                .gallery
                .character_titles
                .get(&ch.id)
                .or_else(|| {
                    config
                        .gallery
                        .character_titles
                        .iter()
                        .find(|(k, _)| k.trim().eq_ignore_ascii_case(&ch.id))
                        .map(|(_, v)| v)
                })
                .map(|raw| localize(raw).trim().to_string())
                .filter(|s| !s.is_empty());
            if let Some(t) = cfg_title {
                ch.title = t;
            } else if let Some(sks_raw) = sks_display_name(&ch.id) {
                let loc = localize(&sks_raw).trim().to_string();
                if !loc.is_empty() {
                    ch.title = loc;
                }
            } else if ch.title.trim().is_empty() {
                ch.title = ch.id.clone();
            }
        }
    }

    /// 仅保留玩家已触发过的素材（用于 `gallery.only_seen == true` 且非开发者全解锁模式）。
    /// `stickers` 作为附赠表情包始终保留。
    pub fn filter_by_seen(&self, persistent: &crate::save::PersistentStore) -> Self {
        use std::collections::HashSet;

        fn stem_lower(path: &str) -> String {
            let norm = path.replace('\\', "/");
            let fname = norm.rsplit('/').next().unwrap_or(&norm);
            let stem = match fname.rfind('.') {
                Some(dot) => &fname[..dot],
                None => fname,
            };
            stem.trim().to_ascii_lowercase()
        }

        let seen_cg: HashSet<String> = persistent
            .seen_cg
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let mut seen_cg_variants: BTreeMap<String, HashSet<String>> = BTreeMap::new();
        for (k, vars) in &persistent.seen_cg_variants {
            let kl = k.trim().to_ascii_lowercase();
            if kl.is_empty() {
                continue;
            }
            let entry = seen_cg_variants.entry(kl).or_default();
            for v in vars {
                let vl = v.trim().to_ascii_lowercase();
                if !vl.is_empty() {
                    entry.insert(vl);
                }
            }
        }
        let seen_music: HashSet<String> = persistent
            .seen_music
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let seen_bgs: HashSet<String> = persistent
            .seen_backgrounds
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let seen_films: HashSet<String> = persistent
            .seen_films
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        let mut seen_poses: BTreeMap<String, HashSet<String>> = BTreeMap::new();
        for (k, set) in &persistent.seen_char_poses {
            let kl = k.trim().to_ascii_lowercase();
            if kl.is_empty() {
                continue;
            }
            let entry = seen_poses.entry(kl).or_default();
            for p in set {
                let pl = p.trim().to_ascii_lowercase();
                if !pl.is_empty() {
                    entry.insert(pl);
                }
            }
        }
        let mut seen_exprs: BTreeMap<String, HashSet<String>> = BTreeMap::new();
        for (k, set) in &persistent.seen_char_expressions {
            let kl = k.trim().to_ascii_lowercase();
            if kl.is_empty() {
                continue;
            }
            let entry = seen_exprs.entry(kl).or_default();
            for e in set {
                let el = e.trim().to_ascii_lowercase();
                if !el.is_empty() {
                    entry.insert(el);
                }
            }
        }

        // 1. CGs
        let mut cgs = Vec::new();
        for cg in &self.cgs {
            let id_lower = cg.id.trim().to_ascii_lowercase();
            let base_stem = stem_lower(&cg.base);
            if !seen_cg.contains(&id_lower) && !seen_cg.contains(&base_stem) {
                continue;
            }
            let mut filtered = cg.clone();
            if let Some(vars) = seen_cg_variants.get(&id_lower) {
                if !vars.is_empty() {
                    let matched: Vec<GalleryCgVariant> = cg
                        .variants
                        .iter()
                        .filter(|v| {
                            let vid = v.id.trim().to_ascii_lowercase();
                            vars.contains(&vid)
                                || v.path.as_deref().is_some_and(|p| vars.contains(&stem_lower(p)))
                        })
                        .cloned()
                        .collect();
                    if !matched.is_empty() {
                        filtered.variants = matched;
                    } else if cg.variants.len() == 1 && cg.variants[0].id == "default" {
                        filtered.variants = cg.variants.clone();
                    } else {
                        filtered.variants = vec![GalleryCgVariant {
                            id: "default".into(),
                            path: Some(cg.base.clone()),
                        }];
                    }
                }
            }
            cgs.push(filtered);
        }

        // 2. Music
        let music: Vec<GalleryMusicEntry> = self
            .music
            .iter()
            .filter(|m| {
                seen_music.contains(&m.id.trim().to_ascii_lowercase())
                    || seen_music.contains(&stem_lower(&m.path))
            })
            .cloned()
            .collect();

        // 3. Backgrounds
        let mut backgrounds = Vec::new();
        for bg in &self.backgrounds {
            let id_lower = bg.id.trim().to_ascii_lowercase();
            if bg.variants.is_empty() {
                if seen_bgs.contains(&id_lower) || seen_bgs.contains(&stem_lower(&bg.path)) {
                    backgrounds.push(bg.clone());
                }
                continue;
            }
            let mut matched: Vec<GalleryBackgroundVariant> = bg
                .variants
                .iter()
                .filter(|v| {
                    seen_bgs.contains(&v.id.trim().to_ascii_lowercase())
                        || seen_bgs.contains(&stem_lower(&v.path))
                })
                .cloned()
                .collect();
            if matched.is_empty() && seen_bgs.contains(&id_lower) {
                matched = bg.variants.clone();
            }
            if let Some(first) = matched.first() {
                let mut entry = bg.clone();
                entry.path = first.path.clone();
                entry.variants = matched;
                backgrounds.push(entry);
            }
        }

        // 4. Scenes (for character gallery backdrop selector)
        let mut scenes = Vec::new();
        for sc in &self.scenes {
            let id_lower = sc.id.trim().to_ascii_lowercase();
            let mut matched: Vec<GallerySceneVariant> = sc
                .variants
                .iter()
                .filter(|v| {
                    seen_bgs.contains(&v.id.trim().to_ascii_lowercase())
                        || seen_bgs.contains(&stem_lower(&v.path))
                })
                .cloned()
                .collect();
            if matched.is_empty() && seen_bgs.contains(&id_lower) {
                matched = sc.variants.clone();
            }
            if !matched.is_empty() {
                let mut entry = sc.clone();
                entry.variants = matched;
                scenes.push(entry);
            }
        }

        // 5. Films
        let films: Vec<GalleryFilmEntry> = self
            .films
            .iter()
            .filter(|f| {
                seen_films.contains(&f.id.trim().to_ascii_lowercase())
                    || seen_films.contains(&stem_lower(&f.path))
            })
            .cloned()
            .collect();

        // 6. Characters (poses & expressions)
        let mut characters = Vec::new();
        for ch in &self.characters {
            let cid = ch.id.trim().to_ascii_lowercase();
            let Some(pose_set) = seen_poses.get(&cid) else {
                continue;
            };
            if pose_set.is_empty() {
                continue;
            }
            let outfits: Vec<GalleryOutfit> = ch
                .outfits
                .iter()
                .filter(|o| pose_set.contains(&o.id.trim().to_ascii_lowercase()))
                .cloned()
                .collect();
            if outfits.is_empty() {
                continue;
            }
            let expr_set = seen_exprs.get(&cid);
            let expressions: Vec<GalleryNamedAsset> = ch
                .expressions
                .iter()
                .filter(|e| {
                    expr_set.is_some_and(|set| set.contains(&e.id.trim().to_ascii_lowercase()))
                })
                .cloned()
                .collect();
            let mut entry = ch.clone();
            entry.outfits = outfits;
            entry.expressions = expressions;
            if !entry
                .expressions
                .iter()
                .any(|e| e.id == entry.default_expression)
            {
                entry.default_expression = entry
                    .expressions
                    .first()
                    .map(|e| e.id.clone())
                    .unwrap_or_default();
            }
            characters.push(entry);
        }

        let music_cover = backgrounds
            .first()
            .map(|b| b.path.clone())
            .unwrap_or_else(|| self.music_cover.clone());

        Self {
            music_cover,
            cgs,
            characters,
            scenes,
            stickers: self.stickers.clone(),
            backgrounds,
            music,
            films,
        }
    }
}

fn default_char_scene_blur_style() -> String {
    "gaussian".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GalleryState {
    pub unlocked: bool,
    pub hidden_end_unlocked: bool,
    pub tab: String, // "characters" | "stickers" | "cgs" | "backgrounds" | "music" | "films"
    #[serde(skip)]
    pub catalog: GalleryCatalog,

    // 立绘鉴赏状态
    pub char_pose: usize,
    pub char_outfit: usize,
    pub char_expression: usize,
    pub char_time: String,   // "day" | "dusk" | "night"
    pub char_motion: String, // "still" | "vertical" | "horizontal" | "breath"
    pub char_extras: Vec<String>,
    pub char_detail: String,
    pub char_scene: Option<usize>,
    pub char_scene_variant: usize,
    pub char_scene_blur: f32, // 0..100 (%)
    #[serde(default = "default_char_scene_blur_style")]
    pub char_scene_blur_style: String, // "gaussian" | "frosted"
    pub char_zoom: f32,       // 0.5..3.0
    pub char_pan: [f32; 2],

    // CG / 全屏查看器状态
    pub cg_page: usize,
    pub viewer_kind: Option<String>, // None | Some("cg") | Some("portrait") | Some("film")
    pub viewer_index: usize,
    pub viewer_variant: usize,
    pub viewer_ui_hidden: bool,
    pub viewer_zoom: f32, // 1.0..3.0
    pub viewer_pan: [f32; 2],

    // 音乐鉴赏状态
    pub music_filter: String, // "all" | collection name
    pub music_track: Option<usize>,
    pub music_mix: usize,
    pub music_playing: bool,
    pub music_position: f32,
    pub music_duration: f32,
    pub music_volume: f32, // 0.0..1.0
    pub music_repeat: String, // "all" | "one" | "off"
    pub music_shuffle: bool,

    // 影片鉴赏状态
    pub film_page: usize,
    pub film_playing: bool,
    pub film_position: f32,
    pub film_duration: f32,
    pub film_volume: f32, // 0.0..1.0
    pub film_repeat: bool,
}

impl Default for GalleryState {
    fn default() -> Self {
        Self {
            unlocked: false,
            hidden_end_unlocked: false,
            tab: "characters".into(),
            catalog: GalleryCatalog::default(),
            char_pose: 0,
            char_outfit: 0,
            char_expression: 0,
            char_time: "day".into(),
            char_motion: "still".into(),
            char_extras: Vec::new(),
            char_detail: String::new(),
            char_scene: None,
            char_scene_variant: 0,
            char_scene_blur: 0.0,
            char_scene_blur_style: default_char_scene_blur_style(),
            char_zoom: 1.0,
            char_pan: [0.0, 0.0],
            cg_page: 0,
            viewer_kind: None,
            viewer_index: 0,
            viewer_variant: 0,
            viewer_ui_hidden: false,
            viewer_zoom: 1.0,
            viewer_pan: [0.0, 0.0],
            music_filter: "all".into(),
            music_track: None,
            music_mix: 0,
            music_playing: false,
            music_position: 0.0,
            music_duration: 0.0,
            music_volume: 0.8,
            music_repeat: "all".into(),
            music_shuffle: false,
            film_page: 0,
            film_playing: false,
            film_position: 0.0,
            film_duration: 0.0,
            film_volume: 0.8,
            film_repeat: false,
        }
    }
}

impl GalleryState {
    pub const PAGE_SIZE: usize = 6;

    pub fn active_character(&self) -> Option<&GalleryCharacterEntry> {
        self.catalog
            .characters
            .get(self.char_pose)
            .or_else(|| self.catalog.characters.first())
    }

    pub fn active_character_layers(&self) -> Vec<(String, bool)> {
        let Some(ch) = self.active_character() else {
            return Vec::new();
        };
        let mut layers: Vec<(String, bool)> = Vec::new();
        let outfit = ch
            .outfits
            .get(self.char_outfit)
            .or_else(|| ch.outfits.first());
        if let Some(o) = outfit {
            layers.push((o.path.clone(), false));
        }
        if let Some(e) = ch
            .expressions
            .get(self.char_expression)
            .or_else(|| ch.expressions.first())
        {
            layers.push((e.path.clone(), false));
        }
        if let Some(o) = outfit {
            if let Some(ov) = o.overlay_path.as_deref().filter(|p| !p.is_empty()) {
                layers.push((ov.to_string(), false));
            }
        }
        if !self.char_detail.is_empty() {
            if let Some(d) = ch.details.iter().find(|d| d.id == self.char_detail) {
                layers.push((d.path.clone(), false));
            }
        }
        for ex in &ch.extras {
            if self.char_extras.iter().any(|id| id == &ex.id) {
                layers.push((ex.path.clone(), false));
            }
        }
        if let Some(o) = outfit {
            let light_path = match self.char_time.as_str() {
                "dusk" => o.lighting.dusk.as_str(),
                "night" => o.lighting.night.as_str(),
                _ => "",
            };
            if !light_path.is_empty() {
                layers.push((light_path.to_string(), true));
            }
        }
        layers
    }

    pub fn active_character_scene_variant(&self) -> Option<&GallerySceneVariant> {
        let idx = self.char_scene?;
        let scene = self.catalog.scenes.get(idx)?;
        scene
            .variants
            .get(self.char_scene_variant)
            .or_else(|| scene.variants.iter().find(|v| v.time == self.char_time))
            .or_else(|| scene.variants.first())
    }

    pub fn active_viewer_cg(&self) -> Option<&GalleryCgEntry> {
        if self.viewer_kind.as_deref() != Some("cg") {
            return None;
        }
        self.catalog.cgs.get(self.viewer_index)
    }

    pub fn active_viewer_sticker(&self) -> Option<&GalleryStickerEntry> {
        if self.viewer_kind.as_deref() != Some("sticker") {
            return None;
        }
        self.catalog.stickers.get(self.viewer_index)
    }

    pub fn active_viewer_background(&self) -> Option<&GalleryBackgroundEntry> {
        if self.viewer_kind.as_deref() != Some("background") {
            return None;
        }
        self.catalog.backgrounds.get(self.viewer_index)
    }

    pub fn active_viewer_background_variant(&self) -> Option<&GalleryBackgroundVariant> {
        let bg = self.active_viewer_background()?;
        if bg.variants.is_empty() {
            None
        } else {
            bg.variants.get(self.viewer_variant % bg.variants.len())
        }
    }

    pub fn active_viewer_variant_count(&self) -> usize {
        match self.viewer_kind.as_deref() {
            Some("cg") => self
                .active_viewer_cg()
                .map(|c| c.variants.len())
                .unwrap_or(0),
            Some("background") => self
                .active_viewer_background()
                .map(|b| b.variants.len())
                .unwrap_or(0),
            _ => 0,
        }
    }

    pub fn total_background_variants(&self) -> usize {
        self.catalog
            .backgrounds
            .iter()
            .map(|b| b.variants.len().max(1))
            .sum()
    }

    pub fn active_viewer_image_path(&self) -> Option<String> {
        match self.viewer_kind.as_deref() {
            Some("sticker") => self.active_viewer_sticker().map(|s| s.path.clone()),
            Some("background") => self
                .active_viewer_background_variant()
                .map(|v| v.path.as_str())
                .or_else(|| self.active_viewer_background().map(|b| b.path.as_str()))
                .map(str::to_string),
            Some("cg") => self
                .active_viewer_cg_layers()
                .last()
                .map(|(p, _)| p.clone()),
            _ => None,
        }
    }

    pub fn active_viewer_cg_layers(&self) -> Vec<(String, bool)> {
        let Some(cg) = self.active_viewer_cg() else {
            return Vec::new();
        };
        if cg.locked || cg.base.is_empty() {
            return Vec::new();
        }
        if let Some(v) = cg.variants.get(self.viewer_variant) {
            let id_l = cg.id.to_ascii_lowercase();
            let var_l = v.id.to_ascii_lowercase();
            let is_standalone = var_l == id_l
                || var_l
                    .strip_prefix(&id_l)
                    .and_then(|rest| rest.as_bytes().first())
                    .is_some_and(|b| b.is_ascii_alphabetic());
            if is_standalone {
                if let Some(vp) = v.path.as_deref().filter(|p| !p.is_empty()) {
                    if let Some((member, _)) = v.id.split_once(' ') {
                        let mut layers = Vec::new();
                        if let Some(member_base) = cg
                            .variants
                            .iter()
                            .find(|mv| mv.id.eq_ignore_ascii_case(member))
                            .and_then(|mv| mv.path.as_deref())
                            .filter(|p| !p.is_empty())
                        {
                            layers.push((member_base.to_string(), false));
                        }
                        if !layers.iter().any(|(p, _)| p == vp) {
                            layers.push((vp.to_string(), false));
                        }
                        return layers;
                    }
                    return vec![(vp.to_string(), false)];
                }
            }
        }
        let mut layers = vec![(cg.base.clone(), false)];
        if let Some(v) = cg.variants.get(self.viewer_variant) {
            if let Some(vp) = v.path.as_deref().filter(|p| !p.is_empty() && *p != cg.base) {
                layers.push((vp.to_string(), false));
            }
        }
        layers
    }

    pub fn active_music_entry(&self) -> Option<&GalleryMusicEntry> {
        self.music_track.and_then(|i| self.catalog.music.get(i))
    }

    pub fn active_music_path_and_label(&self) -> Option<(String, String, f32)> {
        let entry = self.active_music_entry()?;
        if !entry.mixes.is_empty() {
            if let Some(m) = entry.mixes.get(self.music_mix).or_else(|| entry.mixes.first()) {
                return Some((
                    m.path.clone(),
                    format!("{} · {}", entry.collection, m.label),
                    m.duration,
                ));
            }
        }
        Some((entry.path.clone(), entry.collection.clone(), entry.duration))
    }

    pub fn filtered_music_indices(&self) -> Vec<usize> {
        self.catalog
            .music
            .iter()
            .enumerate()
            .filter(|(_, m)| self.music_filter == "all" || m.collection == self.music_filter)
            .map(|(i, _)| i)
            .collect()
    }

    pub fn reset_character(&mut self) {
        self.char_pose = 0;
        self.char_outfit = 0;
        self.char_expression = self
            .active_character()
            .map(|c| c.default_expression_index())
            .unwrap_or(0);
        self.char_time = "day".into();
        self.char_motion = "still".into();
        self.char_extras.clear();
        self.char_detail.clear();
        self.char_zoom = 1.0;
        self.char_pan = [0.0, 0.0];
    }

    /// 目录更新或过滤后安全收敛所有选中下标与查看器状态，防止空列表或列表缩容导致下标越界。
    pub fn clamp_indices(&mut self) {
        if self.catalog.characters.is_empty() {
            self.char_pose = 0;
            self.char_outfit = 0;
            self.char_expression = 0;
            self.char_extras.clear();
            self.char_detail.clear();
        } else {
            if self.char_pose >= self.catalog.characters.len() {
                self.char_pose = 0;
            }
            let ch = &self.catalog.characters[self.char_pose];
            if ch.outfits.is_empty() {
                self.char_outfit = 0;
            } else if self.char_outfit >= ch.outfits.len() {
                self.char_outfit = 0;
            }
            if ch.expressions.is_empty() {
                self.char_expression = 0;
            } else if self.char_expression >= ch.expressions.len() {
                self.char_expression = ch.default_expression_index().min(ch.expressions.len() - 1);
            }
            self.char_extras
                .retain(|id| ch.extras.iter().any(|e| &e.id == id));
            if !ch.details.iter().any(|d| d.id == self.char_detail) {
                self.char_detail.clear();
            }
        }

        if let Some(sc_idx) = self.char_scene {
            if sc_idx >= self.catalog.scenes.len() {
                self.char_scene = None;
                self.char_scene_variant = 0;
            } else {
                let vlen = self.catalog.scenes[sc_idx].variants.len();
                if vlen == 0 {
                    self.char_scene_variant = 0;
                } else if self.char_scene_variant >= vlen {
                    self.char_scene_variant = 0;
                }
            }
        } else {
            self.char_scene_variant = 0;
        }

        let total_cg_pages = ((self.catalog.cgs.len().max(1) - 1) / Self::PAGE_SIZE) + 1;
        if self.cg_page >= total_cg_pages {
            self.cg_page = 0;
        }

        if let Some(mt) = self.music_track {
            if mt >= self.catalog.music.len() {
                self.music_track = None;
                self.music_mix = 0;
                self.music_playing = false;
            } else {
                let mlen = self.catalog.music[mt].mixes.len();
                if mlen == 0 {
                    self.music_mix = 0;
                } else if self.music_mix >= mlen {
                    self.music_mix = 0;
                }
            }
        }

        let total_film_pages = ((self.catalog.films.len().max(1) - 1) / Self::PAGE_SIZE) + 1;
        if self.film_page >= total_film_pages {
            self.film_page = 0;
        }

        match self.viewer_kind.as_deref() {
            Some("cg") => {
                if self.viewer_index >= self.catalog.cgs.len() {
                    self.viewer_kind = None;
                    self.viewer_index = 0;
                    self.viewer_variant = 0;
                } else {
                    let vlen = self.catalog.cgs[self.viewer_index].variants.len();
                    if vlen == 0 || self.viewer_variant >= vlen {
                        self.viewer_variant = 0;
                    }
                }
            }
            Some("background") => {
                if self.viewer_index >= self.catalog.backgrounds.len() {
                    self.viewer_kind = None;
                    self.viewer_index = 0;
                    self.viewer_variant = 0;
                } else {
                    let vlen = self.catalog.backgrounds[self.viewer_index].variants.len();
                    if vlen == 0 || self.viewer_variant >= vlen {
                        self.viewer_variant = 0;
                    }
                }
            }
            Some("sticker") => {
                if self.viewer_index >= self.catalog.stickers.len() {
                    self.viewer_kind = None;
                    self.viewer_index = 0;
                    self.viewer_variant = 0;
                }
            }
            Some("portrait") => {
                if self.catalog.characters.is_empty() {
                    self.viewer_kind = None;
                    self.viewer_index = 0;
                    self.viewer_variant = 0;
                }
            }
            Some("film") => {
                if self.viewer_index >= self.catalog.films.len() {
                    self.viewer_kind = None;
                    self.viewer_index = 0;
                    self.viewer_variant = 0;
                }
            }
            _ => {}
        }
    }

    pub fn format_time(secs: f32) -> String {
        let total = secs.max(0.0).floor() as u32;
        format!("{}:{:02}", total / 60, total % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saki_assets::{CgConfigEntry, MemoryAssetStore, MusicConfigEntry};

    #[test]
    fn generic_gallery_scans_store_and_applies_project_config_overrides() {
        let mut mem = MemoryAssetStore::new();
        mem.insert_bytes("Assets/images/characters/heroine-pose1.webp", vec![0u8; 4])
            .unwrap();
        mem.insert_bytes("Assets/images/characters/heroine-smile.webp", vec![0u8; 4])
            .unwrap();
        mem.insert_bytes("Assets/stickers/sticker_001.gif", vec![0u8; 4])
            .unwrap();
        mem.insert_bytes("Assets/images/cg/cg_intro.webp", vec![0u8; 4])
            .unwrap();
        mem.insert_bytes("Assets/images/cg/event/cg_ev-pose1.webp", vec![0u8; 4])
            .unwrap();
        mem.insert_bytes("Assets/images/cg/event/cg_ev-1.webp", vec![0u8; 4])
            .unwrap();
        mem.insert_bytes("Assets/images/backgrounds/park-asa.webp", vec![0u8; 4])
            .unwrap();
        mem.insert_bytes("Assets/images/backgrounds/park-yoru.webp", vec![0u8; 4])
            .unwrap();
        mem.insert_bytes("Assets/music/theme.mp3", vec![0u8; 4])
            .unwrap();
        mem.insert_bytes("Assets/movies/opening.mp4", vec![0u8; 4])
            .unwrap();

        let mut cfg = ProjectConfig::default();
        cfg.gallery.cgs.insert(
            "cg_intro".into(),
            CgConfigEntry {
                title: "序幕相遇".into(),
                extra: Default::default(),
            },
        );
        cfg.gallery.music.insert(
            "theme".into(),
            MusicConfigEntry {
                title: "主题曲".into(),
                enabled: true,
                extra: Default::default(),
            },
        );

        let catalog = GalleryCatalog::load_from_store_with_config(&mem, &cfg, false);
        assert_eq!(catalog.characters.len(), 1);
        assert_eq!(catalog.characters[0].id, "heroine");
        assert_eq!(catalog.characters[0].outfits.len(), 1);
        assert_eq!(catalog.characters[0].expressions.len(), 1);
        assert_eq!(catalog.stickers.len(), 1);
        assert_eq!(catalog.stickers[0].id, "001");
        assert_eq!(catalog.cgs.len(), 2);
        let intro = catalog.cgs.iter().find(|c| c.id == "cg_intro").unwrap();
        assert_eq!(intro.title, "序幕相遇");
        assert_eq!(intro.variants.len(), 1);
        let ev = catalog.cgs.iter().find(|c| c.id == "cg_ev").unwrap();
        assert_eq!(ev.variants.len(), 1);
        assert_eq!(catalog.backgrounds.len(), 1);
        assert_eq!(catalog.backgrounds[0].variants.len(), 2);
        assert_eq!(catalog.scenes.len(), 1);
        assert_eq!(catalog.music.len(), 1);
        assert_eq!(catalog.music[0].title, "主题曲");
        assert_eq!(catalog.films.len(), 1);
    }

    #[test]
    fn empty_store_returns_empty_gallery_catalog() {
        let store = MemoryAssetStore::new();
        let catalog = GalleryCatalog::load_from_store(&store, false);
        assert!(catalog.cgs.is_empty());
        assert!(catalog.characters.is_empty());
        assert!(catalog.music.is_empty());
    }

    #[test]
    fn gallery_scan_aligns_with_sks_index_for_letter_suffix_cgs_bgm_and_overlays() {
        let mut mem = MemoryAssetStore::new();
        let files = vec![
            "Assets/images/cg/shincg4-pose1.webp".to_string(),
            "Assets/images/cg/shincg4-8.webp".to_string(),
            "Assets/images/cg/cg004a.webp".to_string(),
            "Assets/images/cg/cg004b.webp".to_string(),
            "Assets/images/backgrounds/school-morning.webp".to_string(),
            "Assets/images/backgrounds/school-evening.webp".to_string(),
            "Assets/images/backgrounds/school-yuu2.webp".to_string(),
            "Assets/images/backgrounds/school-yoru.webp".to_string(),
            "Assets/images/characters/heroine-pose1.webp".to_string(),
            "Assets/images/characters/heroine-smile.webp".to_string(),
            "Assets/images/characters/heroine--blush.webp".to_string(),
            "Assets/bgm/night_walk.m4a".to_string(),
            "Assets/audio/bgm/rain_loop.ogg".to_string(),
            "assets/web_overlay/audio/title_loop.wav".to_string(),
        ];
        for f in &files {
            mem.insert_bytes(f, vec![0u8; 4]).unwrap();
        }

        let catalog = GalleryCatalog::scan_from_file_list(&mem, &files, &ProjectConfig::default());
        let sks_index = SksAssetIndex::try_build_from_file_list(&files).unwrap();
        let sks_groups = sks_index.list_cg_group_infos();

        // CG 分组与 SksAssetIndex::list_cg_group_infos 一致（包含字母后缀归并 cg004 与多层 shincg4）
        let gallery_cg_ids: Vec<&str> = catalog.cgs.iter().map(|c| c.id.as_str()).collect();
        let sks_cg_ids: Vec<&str> = sks_groups.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(gallery_cg_ids, sks_cg_ids);

        let cg004 = catalog.cgs.iter().find(|c| c.id == "cg004").unwrap();
        let cg004_vars: Vec<&str> = cg004.variants.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(cg004_vars, vec!["cg004a", "cg004b"]);

        let shincg4 = catalog.cgs.iter().find(|c| c.id == "shincg4").unwrap();
        assert_eq!(shincg4.base, "Assets/images/cg/shincg4-pose1.webp");
        assert_eq!(shincg4.variants.len(), 1);
        assert_eq!(shincg4.variants[0].id, "8");

        // 背景时段拆分复用 saki_scene::split_background_time_variant
        assert_eq!(catalog.backgrounds.len(), 1);
        assert_eq!(catalog.backgrounds[0].id, "school");
        assert_eq!(catalog.backgrounds[0].variants.len(), 4);
        assert_eq!(
            catalog.backgrounds[0]
                .variants
                .iter()
                .find(|v| v.id == "school-evening")
                .map(|v| v.time.as_str()),
            Some("夕")
        );
        assert_eq!(
            catalog.backgrounds[0]
                .variants
                .iter()
                .find(|v| v.id == "school-yuu2")
                .map(|v| v.time.as_str()),
            Some("暮")
        );

        // 音乐扫描复用 SksAssetIndex::list_audio_files("music")，涵盖 bgm/、audio/bgm/、web_overlay/audio/ 及 m4a/opus
        let track_ids: Vec<&str> = catalog.music.iter().map(|m| m.id.as_str()).collect();
        assert!(track_ids.contains(&"night_walk"));
        assert!(track_ids.contains(&"rain_loop"));
        assert!(track_ids.contains(&"title_loop"));

        // 立绘 `--blush` 二层叠加差分收录至 extras 而不再被硬跳过
        assert_eq!(catalog.characters.len(), 1);
        assert_eq!(catalog.characters[0].extras.len(), 1);
        assert_eq!(catalog.characters[0].extras[0].id, "blush");
    }
}
