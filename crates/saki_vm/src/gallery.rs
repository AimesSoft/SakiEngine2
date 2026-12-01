//! 鉴赏档案（Gallery）数据模型与通用目录加载（优先读取 `gallery/catalog.json`，缺失时自动扫描项目资源目录）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use saki_assets::{AssetStore, ProjectConfig};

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

fn is_audio_ext(ext: &str) -> bool {
    matches!(ext, "mp3" | "ogg" | "wav" | "flac" | "m4a")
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

fn split_bg_time_suffix(stem: &str) -> (&str, &'static str, &'static str) {
    let lower = stem.to_ascii_lowercase();
    for (suffix, cn_time, scene_time) in [
        ("-asa", "朝", "day"),
        ("_asa", "朝", "day"),
        ("-morning", "朝", "day"),
        ("_morning", "朝", "day"),
        ("-yuu2", "暮", "dusk"),
        ("-yuu", "夕", "dusk"),
        ("_yuu", "夕", "dusk"),
        ("-dusk", "夕", "dusk"),
        ("_dusk", "夕", "dusk"),
        ("-sunset", "夕", "dusk"),
        ("_sunset", "夕", "dusk"),
        ("-yoru", "夜", "night"),
        ("_yoru", "夜", "night"),
        ("-night", "夜", "night"),
        ("_night", "夜", "night"),
    ] {
        if lower.ends_with(suffix) && stem.len() > suffix.len() {
            return (&stem[..stem.len() - suffix.len()], cn_time, scene_time);
        }
    }
    (stem, "昼", "day")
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

        let mut catalog = Self::scan_from_store(store, config);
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
        let mut catalog = Self::default();

        // 1. 角色立绘（按 `images/characters/` 下的 `<char_id>-<token>.<ext>` 自动分组）
        struct CharBucket {
            outfits: Vec<(String, String)>,
            expressions: Vec<(String, String)>,
            all_by_stem: BTreeMap<String, String>,
        }
        let mut char_buckets: BTreeMap<String, CharBucket> = BTreeMap::new();
        for f in &all_files {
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
                all_by_stem: BTreeMap::new(),
            });
            bucket
                .all_by_stem
                .entry(lower_fname.clone())
                .or_insert_with(|| f.clone());
            if token.starts_with('-') || token.ends_with("-foreground") || token == "hat" {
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
            if !outfits.is_empty() || !expressions.is_empty() {
                catalog.characters.push(GalleryCharacterEntry {
                    id: char_id.clone(),
                    title: char_id,
                    size: [1080, 1920],
                    default_expression,
                    outfits,
                    expressions,
                    extras: Vec::new(),
                    details: Vec::new(),
                });
            }
        }

        // 2. 表情包（`stickers/` 目录）
        let mut stickers: Vec<(u32, GalleryStickerEntry)> = Vec::new();
        for f in &all_files {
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

        // 3. CG（`images/cg/` 自动归组单图与 `<id>-pose1` / `<id>-<variant>` 多差分 CG）
        struct CgBucket {
            base: Option<(String, String)>,
            variants: Vec<(String, String)>,
            animated: bool,
        }
        let mut cg_buckets: BTreeMap<String, CgBucket> = BTreeMap::new();
        for f in &all_files {
            let norm = strip_assets_prefix(f);
            let Some(rest) = norm.strip_prefix("images/cg/") else {
                continue;
            };
            let Some((stem_path, ext)) = split_ext(rest) else {
                continue;
            };
            if !is_image_ext(&ext) {
                continue;
            }
            let fname = stem_path.rsplit('/').next().unwrap_or(stem_path);
            let animated = detect_animated_asset(store, f, &ext);
            if let Some((prefix, var_tok)) = fname.split_once('-') {
                if !prefix.is_empty() && !var_tok.is_empty() {
                    let bucket = cg_buckets.entry(prefix.to_string()).or_insert_with(|| CgBucket {
                        base: None,
                        variants: Vec::new(),
                        animated: false,
                    });
                    bucket.animated |= animated;
                    if var_tok.eq_ignore_ascii_case("pose1") || var_tok.eq_ignore_ascii_case("base")
                    {
                        bucket.base = Some((f.clone(), ext));
                    } else if !bucket.variants.iter().any(|(vid, _)| vid == var_tok) {
                        bucket.variants.push((var_tok.to_string(), f.clone()));
                    }
                    continue;
                }
            }
            let bucket = cg_buckets.entry(fname.to_string()).or_insert_with(|| CgBucket {
                base: None,
                variants: Vec::new(),
                animated: false,
            });
            bucket.animated |= animated;
            if bucket.base.is_none() {
                bucket.base = Some((f.clone(), ext));
            }
        }
        let mut cg_ids: Vec<String> = cg_buckets.keys().cloned().collect();
        cg_ids.sort_by(|a, b| natural_cmp(a, b));
        for id in cg_ids {
            let Some(mut bucket) = cg_buckets.remove(&id) else {
                continue;
            };
            bucket.variants.sort_by(|(a, _), (b, _)| natural_cmp(a, b));
            let base = match bucket.base {
                Some((p, _)) => p,
                None => match bucket.variants.first() {
                    Some((_, p)) => p.clone(),
                    None => continue,
                },
            };
            let mut variants: Vec<GalleryCgVariant> = bucket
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
                id: id.clone(),
                title: id,
                thumbnail: base.clone(),
                base,
                variants,
                animated: bucket.animated,
                is_animated: bucket.animated,
                hidden: false,
                locked: false,
            });
        }

        // 4. 背景（`images/backgrounds/` 或 `images/bg/` 按时间后缀自动归组，并同步填充 `scenes`）
        struct BgBucket {
            variants: Vec<(GalleryBackgroundVariant, GallerySceneVariant)>,
        }
        let mut bg_buckets: BTreeMap<String, BgBucket> = BTreeMap::new();
        for f in &all_files {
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

        // 5. 音乐（`music/` 或 `bgm/` 目录）
        let mut music_files: Vec<(String, String)> = Vec::new();
        for f in &all_files {
            let norm = strip_assets_prefix(f);
            let Some(rest) = norm
                .strip_prefix("music/")
                .or_else(|| norm.strip_prefix("bgm/"))
            else {
                continue;
            };
            let Some((stem_path, ext)) = split_ext(rest) else {
                continue;
            };
            if !is_audio_ext(&ext) {
                continue;
            }
            let id = stem_path.rsplit('/').next().unwrap_or(stem_path);
            if !id.is_empty() && !music_files.iter().any(|(k, _)| k == id) {
                music_files.push((id.to_string(), f.clone()));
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
        for f in &all_files {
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
}
