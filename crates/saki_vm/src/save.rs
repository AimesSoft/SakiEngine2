//! 新引擎结构化 `.save` ZIP 读写 + 老版 Ren'Py `.save` 自动只读导入兼容。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use saki_assets::SaveStorage;
use saki_legacy_save::{
    ImportedLegacySave, Saki1SaveSlot, import_legacy_persistent, import_legacy_save_with_cg_tags,
    is_saki1_save, parse_saki1_save,
};
use saki_script::{Value, clean_rich_text};
use saki_scene::SceneState;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::ui_contract::{HistoryEntry, NvlEntry, SaveSlotInfo, SettingsState};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveSnapshot {
    pub version: u32,
    pub node_id: String,
    pub file_path: String,
    pub stmt_index: usize,
    pub call_stack: Vec<(usize, usize)>,
    pub save_name: String,
    pub excerpt: String,
    pub timestamp: String,
    pub vars: BTreeMap<String, Value>,
    pub scene: SceneState,
    pub current_music: Option<String>,
    pub current_music_pos: f64,
    #[serde(default)]
    pub active_looping_sounds: Vec<String>,
    pub nvl_mode: Option<String>,
    pub nvl_entries: Vec<NvlEntry>,
    pub history: Vec<HistoryEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistentStore {
    #[serde(default)]
    pub data: BTreeMap<String, Value>,
    #[serde(default)]
    pub read_nodes: HashSet<String>,
    #[serde(default)]
    pub seen_cg: HashSet<String>,
    #[serde(default)]
    pub seen_music: HashSet<String>,
    #[serde(default)]
    pub seen_cg_variants: BTreeMap<String, HashSet<String>>,
    #[serde(default)]
    pub seen_backgrounds: HashSet<String>,
    #[serde(default)]
    pub seen_films: HashSet<String>,
    #[serde(default)]
    pub seen_char_poses: BTreeMap<String, HashSet<String>>,
    #[serde(default)]
    pub seen_char_expressions: BTreeMap<String, HashSet<String>>,
    #[serde(default)]
    pub seen_gallery_backfill_v1: bool,
    #[serde(default)]
    pub locked_slots: HashSet<String>,
    #[serde(default)]
    pub settings_saved: Option<SettingsState>,
}

impl PersistentStore {
    pub fn load(storage: &dyn SaveStorage) -> Self {
        if let Ok(bytes) = storage.read_file("persistent.json") {
            if let Ok(parsed) = serde_json::from_slice::<Self>(&bytes) {
                return parsed;
            }
        }
        // 自动尝试从老版 Ren'Py `persistent` 文件迁移
        if let Ok(legacy_bytes) = storage.read_file("persistent") {
            if let Ok(legacy) = import_legacy_persistent(&legacy_bytes) {
                let mut store = Self::default();
                for (k, v) in legacy.fields {
                    store.data.insert(k, json_to_value(&v));
                }
                return store;
            }
        }
        Self::default()
    }

    pub fn save(&self, storage: &dyn SaveStorage) -> Result<()> {
        let json = serde_json::to_vec_pretty(self)?;
        storage.write_file("persistent.json", &json)?;
        Ok(())
    }
}

pub const SAKI1_SLOTS_PER_PAGE: usize = 24;

/// 将 SakiEngine2 逻辑槽位 ID 映射到一代原地 `.sakisav` 文件名（每页固定 24 槽位）：
/// - `"quick-1"` -> `"quicksave.sakisav"`
/// - `"auto_story_<rest>"` -> `"auto_story_<rest>.sakisav"`
/// - `"{page}-{idx}"` -> `"save_{flat_id}.sakisav"`（`flat_id = (page - 1) * 24 + idx`）
pub fn saki1_slot_filename_for_page_slot(slot_id: &str) -> Option<String> {
    if slot_id == "quick-1" {
        return Some("quicksave.sakisav".into());
    }
    if let Some(rest) = slot_id.strip_prefix("auto_story_") {
        if !rest.is_empty() {
            return Some(format!("auto_story_{rest}.sakisav"));
        }
    }
    if let Some((page_str, idx_str)) = slot_id.split_once('-') {
        if let (Ok(page), Ok(idx)) = (page_str.parse::<usize>(), idx_str.parse::<usize>()) {
            if page >= 1 && (1..=SAKI1_SLOTS_PER_PAGE).contains(&idx) {
                let flat_id = (page - 1) * SAKI1_SLOTS_PER_PAGE + idx;
                return Some(format!("save_{flat_id}.sakisav"));
            }
        }
    }
    None
}

/// 将一代原地 `.sakisav` 文件名反向映射为二代逻辑槽位 ID（用于 `find_latest_save_slot` 等）。
pub fn page_slot_id_from_saki1_filename(fname: &str) -> Option<String> {
    let stem = fname.strip_suffix(".sakisav")?;
    if stem == "quicksave" {
        return Some("quick-1".into());
    }
    if let Some(rest) = stem.strip_prefix("auto_story_") {
        if !rest.is_empty() {
            return Some(format!("auto_story_{rest}"));
        }
    }
    if let Some(num_str) = stem.strip_prefix("save_") {
        if let Ok(flat_id) = num_str.parse::<usize>() {
            if flat_id >= 1 {
                let page = (flat_id - 1) / SAKI1_SLOTS_PER_PAGE + 1;
                let idx = (flat_id - 1) % SAKI1_SLOTS_PER_PAGE + 1;
                return Some(format!("{page}-{idx}"));
            }
        }
    }
    None
}

pub fn write_save_slot(
    storage: &dyn SaveStorage,
    slot_id: &str,
    snapshot: &SaveSnapshot,
    screenshot_png: Option<&[u8]>,
) -> Result<()> {
    write_save_slot_with_epoch(storage, slot_id, snapshot, screenshot_png, None)
}

pub fn write_save_slot_with_epoch(
    storage: &dyn SaveStorage,
    slot_id: &str,
    snapshot: &SaveSnapshot,
    screenshot_png: Option<&[u8]>,
    saved_epoch_ms: Option<i64>,
) -> Result<()> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file("state.json", opts)?;
        zip.write_all(&serde_json::to_vec_pretty(snapshot)?)?;

        // 同时写一份 Ren'Py 兼容元数据 `json`，方便工具与启动器检查及按保存时间排序
        let epoch_ms = saved_epoch_ms
            .filter(|&ms| ms > 0)
            .map(|ms| ms as u64)
            .unwrap_or_else(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0)
            });
        let meta = serde_json::json!({
            "_save_name": snapshot.save_name,
            "_excerpt": snapshot.excerpt,
            "_timestamp": snapshot.timestamp,
            "_saved_epoch_ms": epoch_ms,
            "_node_id": snapshot.node_id,
            "_saki_engine2": true,
        });
        zip.start_file("json", opts)?;
        zip.write_all(&serde_json::to_vec(&meta)?)?;

        if let Some(png) = screenshot_png {
            let stored_opts =
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            zip.start_file("screenshot.png", stored_opts)?;
            zip.write_all(png)?;
        }
        zip.finish()?;
    }

    let filename = format!("{slot_id}.save");
    storage.write_file(&filename, buf.get_ref())?;
    Ok(())
}

pub enum LoadedSave {
    Native(SaveSnapshot),
    Legacy(ImportedLegacySave),
    LegacySaki1(Saki1SaveSlot),
}

pub fn read_save_slot(storage: &dyn SaveStorage, slot_id: &str) -> Result<LoadedSave> {
    read_save_slot_with_cg_tags(storage, slot_id, &[])
}

pub fn save_slot_exists(storage: &dyn SaveStorage, slot_id: &str) -> bool {
    if slot_id.ends_with(".sakisav") || slot_id.ends_with(".save") {
        return storage.read_file(slot_id).is_ok();
    }
    let normal = format!("{slot_id}.save");
    if storage.read_file(&normal).is_ok() {
        return true;
    }
    let legacy = format!("{slot_id}-LT1.save");
    if storage.read_file(&legacy).is_ok() {
        return true;
    }
    if let Some(saki1_file) = saki1_slot_filename_for_page_slot(slot_id) {
        if storage.read_file(&saki1_file).is_ok() {
            return true;
        }
    }
    false
}

pub fn read_save_slot_with_cg_tags(
    storage: &dyn SaveStorage,
    slot_id: &str,
    legacy_cg_tags: &[String],
) -> Result<LoadedSave> {
    let (filename, bytes) = if slot_id.ends_with(".sakisav") {
        let bytes = storage
            .read_file(slot_id)
            .with_context(|| format!("读取存档失败: {slot_id}"))?;
        (slot_id.to_string(), bytes)
    } else if slot_id.ends_with(".save") {
        let bytes = storage
            .read_file(slot_id)
            .with_context(|| format!("读取存档失败: {slot_id}"))?;
        (slot_id.to_string(), bytes)
    } else {
        let normal = format!("{slot_id}.save");
        if let Ok(bytes) = storage.read_file(&normal) {
            (normal, bytes)
        } else {
            let legacy = format!("{slot_id}-LT1.save");
            if let Ok(bytes) = storage.read_file(&legacy) {
                (legacy, bytes)
            } else if let Some(saki1_file) = saki1_slot_filename_for_page_slot(slot_id) {
                let bytes = storage
                    .read_file(&saki1_file)
                    .with_context(|| format!("读取存档失败: {normal}"))?;
                (saki1_file, bytes)
            } else {
                let bytes = storage
                    .read_file(&normal)
                    .with_context(|| format!("读取存档失败: {normal}"))?;
                (normal, bytes)
            }
        }
    };

    // 优先识别 SakiEngine 一代 `.sakisav` 二进制格式（兼容原地 `.sakisav` 及重命名为 `.save`）
    if is_saki1_save(&bytes) {
        let saki1 = parse_saki1_save(&bytes)
            .map_err(|e| anyhow!("解析 SakiEngine 一代存档 {filename} 失败: {e}"))?;
        return Ok(LoadedSave::LegacySaki1(saki1));
    }

    // 尝试读取新引擎 `state.json`
    if let Ok(mut zip) = ZipArchive::new(Cursor::new(&bytes)) {
        if let Ok(mut entry) = zip.by_name("state.json") {
            let mut text = String::new();
            entry.read_to_string(&mut text)?;
            let mut snap: SaveSnapshot = serde_json::from_str(&text)?;
            snap.excerpt = normalize_save_excerpt(&snap.excerpt);
            return Ok(LoadedSave::Native(snap));
        }
    }

    // 否则自动退回老版 Ren'Py `.save` 只读导入
    let legacy = import_legacy_save_with_cg_tags(&bytes, legacy_cg_tags)
        .map_err(|e| anyhow!("解析存档 {filename} 失败: {e}"))?;
    Ok(LoadedSave::Legacy(legacy))
}

pub type SaveSlotFileStamp = (u64, Option<SystemTime>);

/// 按文件最后修改时间（及快照元数据 `_saved_epoch_ms` / `_timestamp`）找出最新存档槽位 ID。
pub fn find_latest_save_slot(storage: &dyn SaveStorage) -> Option<String> {
    let files: Vec<String> = storage
        .list_files()
        .unwrap_or_default()
        .into_iter()
        .filter(|f| {
            if f.starts_with("auto_story_") {
                return false;
            }
            if f.ends_with(".save") {
                return true;
            }
            if f.ends_with(".sakisav") {
                return page_slot_id_from_saki1_filename(f).is_some();
            }
            false
        })
        .collect();
    if files.is_empty() {
        return None;
    }
    let root_dir = storage.root_dir();
    let mut best: Option<((u128, u128, String, String), String)> = None;
    for fname in files {
        let mtime_nanos = root_dir
            .as_ref()
            .and_then(|dir| std::fs::metadata(dir.join(&fname)).ok())
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut epoch_ms = 0u64;
        let mut ts = String::new();
        if let Ok(bytes) = storage.read_file(&fname) {
            if is_saki1_save(&bytes) {
                if let Ok(saki1) = parse_saki1_save(&bytes) {
                    if saki1.save_time_ms > 0 {
                        epoch_ms = saki1.save_time_ms as u64;
                        ts = format_epoch_ms_timestamp(saki1.save_time_ms);
                    }
                }
            } else if let Ok(mut zip) = ZipArchive::new(Cursor::new(&bytes)) {
                if let Ok(mut meta_f) = zip.by_name("json") {
                    let mut text = String::new();
                    if meta_f.read_to_string(&mut text).is_ok() {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                            if let Some(ms) = v.get("_saved_epoch_ms").and_then(|x| x.as_u64()) {
                                epoch_ms = ms;
                            }
                            if let Some(s) = v.get("_timestamp").and_then(|x| x.as_str()) {
                                ts = s.to_string();
                            }
                        }
                    }
                }
                if ts.is_empty() {
                    if let Ok(mut st_f) = zip.by_name("state.json") {
                        let mut text = String::new();
                        if st_f.read_to_string(&mut text).is_ok() {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                                if let Some(s) = v.get("timestamp").and_then(|x| x.as_str()) {
                                    ts = s.to_string();
                                }
                            }
                        }
                    }
                }
            }
        }
        let slot_id = if fname.ends_with(".sakisav") {
            page_slot_id_from_saki1_filename(&fname).unwrap_or_else(|| fname.clone())
        } else {
            fname.trim_end_matches(".save").to_string()
        };
        let primary_ms = if epoch_ms > 0 {
            epoch_ms as u128
        } else {
            mtime_nanos / 1_000_000
        };
        let key = (primary_ms, mtime_nanos, ts, fname);
        let is_newer = match &best {
            None => true,
            Some((cur_key, _)) => key > *cur_key,
        };
        if is_newer {
            best = Some((key, slot_id));
        }
    }
    best.map(|(_, slot_id)| slot_id)
}

pub fn delete_save_slot(storage: &dyn SaveStorage, slot_id: &str) -> Result<bool> {
    let existing = storage.list_files().unwrap_or_default();
    let file = format!("{slot_id}.save");
    let legacy_file = format!("{slot_id}-LT1.save");
    let mut deleted = false;
    if existing.contains(&file) {
        storage.delete_file(&file)?;
        deleted = true;
    }
    if existing.contains(&legacy_file) {
        storage.delete_file(&legacy_file)?;
        deleted = true;
    }
    Ok(deleted)
}

pub fn swap_save_slots(storage: &dyn SaveStorage, slot_a: &str, slot_b: &str) -> Result<()> {
    if slot_a == slot_b {
        return Ok(());
    }
    let existing = storage.list_files().unwrap_or_default();
    let read_slot_raw = |slot: &str| -> Result<Option<(Vec<u8>, bool)>> {
        let normal = format!("{slot}.save");
        let legacy = format!("{slot}-LT1.save");
        if existing.contains(&normal) {
            Ok(Some((storage.read_file(&normal)?, false)))
        } else if existing.contains(&legacy) {
            Ok(Some((storage.read_file(&legacy)?, true)))
        } else {
            Ok(None)
        }
    };
    let data_a = read_slot_raw(slot_a)?;
    let data_b = read_slot_raw(slot_b)?;
    if data_a.is_none() && data_b.is_none() {
        return Ok(());
    }

    let _ = delete_save_slot(storage, slot_a)?;
    let _ = delete_save_slot(storage, slot_b)?;

    if let Some((bytes, is_legacy)) = data_a {
        let dst = if is_legacy {
            format!("{slot_b}-LT1.save")
        } else {
            format!("{slot_b}.save")
        };
        storage.write_file(&dst, &bytes)?;
    }
    if let Some((bytes, is_legacy)) = data_b {
        let dst = if is_legacy {
            format!("{slot_a}-LT1.save")
        } else {
            format!("{slot_a}.save")
        };
        storage.write_file(&dst, &bytes)?;
    }
    Ok(())
}

pub fn list_page_slots(storage: &dyn SaveStorage, page: usize) -> Vec<SaveSlotInfo> {
    let mut empty_cache = HashMap::new();
    let empty_locked = HashSet::new();
    list_page_slots_cached(storage, page, 6, &empty_locked, &mut empty_cache)
}

pub fn list_page_slots_cached(
    storage: &dyn SaveStorage,
    page: usize,
    slots_per_page: usize,
    locked_slots: &HashSet<String>,
    cache: &mut HashMap<String, (SaveSlotFileStamp, SaveSlotInfo)>,
) -> Vec<SaveSlotInfo> {
    list_page_slots_cached_with_thumbnails(
        storage,
        page,
        slots_per_page,
        locked_slots,
        cache,
        true,
    )
}

pub fn list_page_slots_cached_with_thumbnails(
    storage: &dyn SaveStorage,
    page: usize,
    slots_per_page: usize,
    locked_slots: &HashSet<String>,
    cache: &mut HashMap<String, (SaveSlotFileStamp, SaveSlotInfo)>,
    include_thumbnails: bool,
) -> Vec<SaveSlotInfo> {
    let count = slots_per_page.max(1);
    let mut slots = Vec::with_capacity(count);
    let existing: HashSet<String> = storage.list_files().unwrap_or_default().into_iter().collect();
    let root_dir = storage.root_dir();
    for idx in 1..=count {
        let slot_id = format!("{page}-{idx}");
        let is_locked = locked_slots.contains(&slot_id);
        let file = format!("{slot_id}.save");
        let legacy_file = format!("{slot_id}-LT1.save");
        let saki1_file = saki1_slot_filename_for_page_slot(&slot_id);
        let chosen: Option<(&str, bool)> = if existing.contains(&file) {
            Some((file.as_str(), false))
        } else if existing.contains(&legacy_file) {
            Some((legacy_file.as_str(), true))
        } else if let Some(ref s1) = saki1_file {
            if existing.contains(s1) {
                Some((s1.as_str(), true))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((fname, is_legacy)) = chosen {
            let stamp = root_dir.as_ref().and_then(|dir| {
                let meta = std::fs::metadata(dir.join(fname)).ok()?;
                Some((meta.len(), meta.modified().ok()))
            });
            if let Some(st) = stamp {
                if let Some((cached_stamp, cached_info)) = cache.get(fname) {
                    if *cached_stamp == st {
                        let mut reused = cached_info.clone();
                        if !include_thumbnails {
                            reused.thumbnail_png = None;
                        }
                        reused.slot_id = slot_id;
                        reused.page = page;
                        reused.index_in_page = idx;
                        reused.is_locked = if reused.is_legacy {
                            is_locked || cached_info.is_locked
                        } else {
                            is_locked
                        };
                        slots.push(reused);
                        continue;
                    }
                }
            }
            let mut info = SaveSlotInfo {
                slot_id: slot_id.clone(),
                page,
                index_in_page: idx,
                exists: true,
                save_name: "存档".into(),
                excerpt: String::new(),
                timestamp: String::new(),
                thumbnail_path: None,
                thumbnail_png: None,
                is_legacy,
                is_locked,
            };
            if let Ok(bytes) = storage.read_file(fname) {
                if is_saki1_save(&bytes) {
                    if let Ok(saki1) = parse_saki1_save(&bytes) {
                        info.is_legacy = true;
                        info.is_locked = is_locked || saki1.is_locked;
                        info.save_name = format_sks_save_name(
                            "",
                            Some(&saki1.current_script),
                            &saki1.current_script,
                        );
                        let raw_excerpt = saki1
                            .dialogue_preview
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| {
                                saki1
                                    .snapshot
                                    .current_state
                                    .dialogue
                                    .as_deref()
                                    .filter(|s| !s.trim().is_empty())
                            })
                            .or_else(|| {
                                saki1
                                    .snapshot
                                    .nvl_dialogues
                                    .last()
                                    .map(|d| d.dialogue.as_str())
                                    .filter(|s| !s.trim().is_empty())
                            })
                            .or_else(|| {
                                saki1
                                    .snapshot
                                    .dialogue_history
                                    .last()
                                    .map(|h| h.dialogue.as_str())
                                    .filter(|s| !s.trim().is_empty())
                            })
                            .unwrap_or("");
                        let cleaned = clean_rich_text(raw_excerpt);
                        let speaker = saki1
                            .snapshot
                            .current_state
                            .speaker
                            .as_deref()
                            .or_else(|| {
                                saki1
                                    .snapshot
                                    .dialogue_history
                                    .last()
                                    .and_then(|h| h.speaker.as_deref())
                            })
                            .unwrap_or("");
                        info.excerpt = if !cleaned.is_empty()
                            && !cleaned.trim_start().starts_with('【')
                            && !cleaned.contains('：')
                            && !speaker.trim().is_empty()
                        {
                            format_save_excerpt(speaker, &cleaned)
                        } else {
                            normalize_save_excerpt(&cleaned)
                        };
                        info.timestamp = format_epoch_ms_timestamp(saki1.save_time_ms);
                        if include_thumbnails {
                            if let Some(png) = saki1.screenshot_png {
                                if !png.is_empty() {
                                    let hash = fnv1a_64(&png);
                                    info.thumbnail_path =
                                        Some(format!("save_thumb://{slot_id}#{hash:016x}"));
                                    info.thumbnail_png = Some(png);
                                }
                            }
                        }
                    }
                } else if let Ok(mut zip) = ZipArchive::new(Cursor::new(&bytes)) {
                    if let Ok(mut meta_f) = zip.by_name("json") {
                        let mut text = String::new();
                        if meta_f.read_to_string(&mut text).is_ok() {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                                if let Some(s) = v.get("_save_name").and_then(|x| x.as_str()) {
                                    if !s.is_empty() {
                                        info.save_name = s.to_string();
                                    }
                                }
                                if let Some(s) = v.get("_excerpt").and_then(|x| x.as_str()) {
                                    info.excerpt = normalize_save_excerpt(s);
                                }
                                if let Some(s) = v.get("_timestamp").and_then(|x| x.as_str()) {
                                    info.timestamp = s.to_string();
                                }
                            }
                        }
                    }
                    if include_thumbnails {
                        if let Ok(mut shot_f) = zip.by_name("screenshot.png") {
                            let mut png = Vec::new();
                            if shot_f.read_to_end(&mut png).is_ok() && !png.is_empty() {
                                let hash = fnv1a_64(&png);
                                info.thumbnail_path =
                                    Some(format!("save_thumb://{slot_id}#{hash:016x}"));
                                info.thumbnail_png = Some(png);
                            }
                        }
                    }
                }
            }
            // 仅在加载完整缩略图时写入带图缓存，避免无图元数据扫描污染后续按需加载
            if include_thumbnails {
                if let Some(st) = stamp {
                    cache.insert(fname.to_string(), (st, info.clone()));
                }
            }
            slots.push(info);
        } else {
            cache.remove(&file);
            cache.remove(&legacy_file);
            if let Some(ref s1) = saki1_file {
                cache.remove(s1);
            }
            slots.push(SaveSlotInfo {
                slot_id,
                page,
                index_in_page: idx,
                exists: false,
                save_name: "空存档位".into(),
                excerpt: String::new(),
                timestamp: String::new(),
                thumbnail_path: None,
                thumbnail_png: None,
                is_legacy: false,
                is_locked,
            });
        }
    }
    slots
}

pub(crate) fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

pub fn now_timestamp_string() -> String {
    Local::now().format("%m-%d %H:%M").to_string()
}

pub fn now_ymd_hm_timestamp_string() -> String {
    Local::now().format("%Y/%m/%d %H:%M").to_string()
}

pub fn format_epoch_ms_timestamp(epoch_ms: i64) -> String {
    if epoch_ms > 0 {
        if let Some(dt_utc) = DateTime::from_timestamp_millis(epoch_ms) {
            return dt_utc.with_timezone(&Local).format("%m-%d %H:%M").to_string();
        }
    }
    now_timestamp_string()
}

pub fn format_epoch_ms_ymd_hm_timestamp(epoch_ms: i64) -> String {
    if epoch_ms > 0 {
        if let Some(dt_utc) = DateTime::from_timestamp_millis(epoch_ms) {
            return dt_utc
                .with_timezone(&Local)
                .format("%Y/%m/%d %H:%M")
                .to_string();
        }
    }
    now_ymd_hm_timestamp_string()
}

pub fn normalize_save_excerpt(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('【') {
        return raw.to_string();
    }
    if let Some((speaker, text)) = trimmed.split_once('：') {
        let sp = speaker.trim();
        let tx = text.trim();
        if !sp.is_empty() {
            if tx.starts_with('「') {
                return format!("【{sp}】{tx}");
            }
            return format!("【{sp}】「{tx}」");
        }
    }
    raw.to_string()
}

pub fn format_save_excerpt(speaker: &str, text: &str) -> String {
    let sp = speaker.trim();
    let tx = text.trim();
    if sp.is_empty() {
        tx.chars().take(42).collect()
    } else if tx.starts_with('「') && tx.ends_with('」') {
        format!("【{sp}】{tx}").chars().take(42).collect()
    } else {
        format!("【{sp}】「{tx}」").chars().take(42).collect()
    }
}

pub fn wrap_save_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "--序章--".into();
    }
    if trimmed.starts_with("--") && trimmed.ends_with("--") && trimmed.len() > 4 {
        trimmed.to_string()
    } else {
        let inner = trimmed.trim_matches('-').trim();
        if inner.is_empty() {
            "--序章--".into()
        } else {
            format!("--{inner}--")
        }
    }
}

pub(crate) fn chinese_chapter_number(n: usize) -> String {
    const DIGITS: [&str; 10] = ["零", "一", "二", "三", "四", "五", "六", "七", "八", "九"];
    if n < 10 {
        return DIGITS[n].to_string();
    }
    if n == 10 {
        return "十".into();
    }
    if n < 20 {
        return format!("十{}", DIGITS[n % 10]);
    }
    if n == 20 {
        return "二十".into();
    }
    n.to_string()
}

pub fn format_sks_save_name(
    chapter_title: &str,
    label: Option<&str>,
    file_path: &str,
) -> String {
    let hint = label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::path::Path::new(file_path)
                .file_stem()
                .and_then(|s| s.to_str())
        })
        .unwrap_or("");
    if hint == "start" || hint.starts_with("prologue") {
        return "--序章--".into();
    }
    if hint.starts_with("epilogue") {
        return "--尾声--".into();
    }
    if hint.starts_with("ending") {
        return "--结局--".into();
    }
    if let Some(rest) = hint.strip_prefix("cp") {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(num) = digits.parse::<usize>() {
            return format!("--第{}章--", chinese_chapter_number(num));
        }
    }
    wrap_save_name(chapter_title)
}

pub fn json_to_value(v: &serde_json::Value) -> Value {
    match v {
        serde_json::Value::Null => Value::None,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else {
                Value::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => Value::Str(s.clone()),
        serde_json::Value::Array(arr) => Value::List(arr.iter().map(json_to_value).collect()),
        serde_json::Value::Object(obj) => Value::Dict(
            obj.iter()
                .map(|(k, v)| (k.clone(), json_to_value(v)))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saki_assets::MemorySaveStorage;

    #[test]
    fn normalize_save_excerpt_formats_legacy_speaker_colon_text() {
        assert_eq!(
            normalize_save_excerpt("主角：早上好"),
            "【主角】「早上好」"
        );
        assert_eq!(
            normalize_save_excerpt("主角：「早上好」"),
            "【主角】「早上好」"
        );
        assert_eq!(
            normalize_save_excerpt("主角：时间：12:00"),
            "【主角】「时间：12:00」"
        );
        assert_eq!(
            normalize_save_excerpt("【主角】「已经规范」"),
            "【主角】「已经规范」"
        );
        assert_eq!(normalize_save_excerpt("旁白文本"), "旁白文本");
    }

    #[test]
    fn list_page_slots_normalizes_legacy_excerpt_from_meta() {
        let storage = MemorySaveStorage::default();
        let snap = SaveSnapshot {
            version: 1,
            node_id: "start".into(),
            file_path: "prologue.sks".into(),
            stmt_index: 0,
            call_stack: Vec::new(),
            save_name: "--序章--".into(),
            excerpt: "同伴：你终于来了".into(),
            timestamp: "11-30 04:00".into(),
            vars: BTreeMap::new(),
            scene: SceneState::default(),
            current_music: None,
            current_music_pos: 0.0,
            active_looping_sounds: Vec::new(),
            nvl_mode: None,
            nvl_entries: Vec::new(),
            history: Vec::new(),
        };
        write_save_slot(&storage, "1-1", &snap, None).unwrap();

        let slots = list_page_slots(&storage, 1);
        assert_eq!(slots[0].excerpt, "【同伴】「你终于来了」");

        let LoadedSave::Native(loaded) = read_save_slot(&storage, "1-1").unwrap() else {
            panic!("expected native save");
        };
        assert_eq!(loaded.excerpt, "【同伴】「你终于来了」");
    }

    #[test]
    fn write_save_slot_stores_screenshot_uncompressed_and_cached_list_preserves_thumb() {
        let storage = MemorySaveStorage::default();
        let snap = SaveSnapshot {
            version: 1,
            node_id: "cp1".into(),
            file_path: "chapter1.sks".into(),
            stmt_index: 12,
            call_stack: Vec::new(),
            save_name: "--第一章--".into(),
            excerpt: "【主角】「测试 Stored 缩略图」".into(),
            timestamp: "11-30 06:00".into(),
            vars: BTreeMap::new(),
            scene: SceneState::default(),
            current_music: None,
            current_music_pos: 0.0,
            active_looping_sounds: Vec::new(),
            nvl_mode: None,
            nvl_entries: Vec::new(),
            history: Vec::new(),
        };
        let fake_png = b"\x89PNG\r\n\x1a\nFAKE_PNG_PAYLOAD_DATA".to_vec();
        write_save_slot(&storage, "1-2", &snap, Some(&fake_png)).unwrap();

        let raw = storage.read_file("1-2.save").unwrap();
        let mut zip = ZipArchive::new(Cursor::new(&raw)).unwrap();
        {
            let shot = zip.by_name("screenshot.png").unwrap();
            assert_eq!(shot.compression(), CompressionMethod::Stored);
        }

        let mut cache = HashMap::new();
        let locked = HashSet::new();
        let slots = list_page_slots_cached(&storage, 1, 6, &locked, &mut cache);
        assert!(slots[1].exists);
        assert_eq!(slots[1].thumbnail_png.as_deref(), Some(fake_png.as_slice()));
        assert!(
            slots[1]
                .thumbnail_path
                .as_deref()
                .is_some_and(|p| p.starts_with("save_thumb://1-2#"))
        );
    }
}
