//! 旧 Ren'Py `.save`（ZIP + Pickle v2~5）与 `persistent`（zlib + Pickle）无损导入器。
//! 无需任何 Python 运行时，并支持通过可配置的旧 CG 标签列表执行旧存档 CG 迁移（`cg_save_compat`）。

pub mod pickle;
pub mod saki1;

pub use saki1::*;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read};

use flate2::read::ZlibDecoder;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zip::ZipArchive;

use crate::pickle::{PickleError, PickleValue, parse_pickle};

#[derive(Debug, Error)]
pub enum LegacySaveError {
    #[error("ZIP 存档读取失败: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("Pickle 解析失败: {0}")]
    Pickle(#[from] PickleError),
    #[error("JSON 解析失败: {0}")]
    Json(#[from] serde_json::Error),
    #[error("存档格式不合法: {0}")]
    Format(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacySaveMeta {
    pub save_name: String,
    pub version: String,
    pub game_runtime: f64,
    pub ctime: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacySceneEntry {
    pub layer: String,
    pub tag: String,
    pub name: Vec<String>,
    pub zorder: i32,
    pub scene_image: bool,
    pub migrated_legacy_cg: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyHistoryEntry {
    pub who: Option<String>,
    pub what: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportedLegacySave {
    pub meta: LegacySaveMeta,
    pub screenshot_png: Option<Vec<u8>>,
    /// 旧节点位置（通常是 `(filename, mtime_id, index)` 转出的文件名 + 偏移）
    pub current_file: Option<String>,
    pub current_node_hint: Option<String>,
    pub return_stack: Vec<String>,
    pub scene_entries: Vec<LegacySceneEntry>,
    pub music_tracks: BTreeMap<String, Vec<String>>,
    pub store_vars: BTreeMap<String, serde_json::Value>,
    pub history: Vec<LegacyHistoryEntry>,
    pub nvl_mode: String,
    pub nvl_lines: Vec<LegacyHistoryEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportedLegacyPersistent {
    pub fields: BTreeMap<String, serde_json::Value>,
    pub seen_ever: BTreeSet<String>,
}

/// 判断给定 `.save` ZIP 字节是否为旧 Ren'Py 格式（含 `log` 且不含新格式 `state.json`）。
pub fn is_legacy_renpy_save(zip_bytes: &[u8]) -> bool {
    let Ok(mut archive) = ZipArchive::new(Cursor::new(zip_bytes)) else {
        return false;
    };
    let has_new = archive.by_name("state.json").is_ok();
    let has_log = archive.by_name("log").is_ok();
    !has_new && has_log
}

/// 解析旧 Ren'Py `persistent` 文件（zlib 压缩的 Pickle）。
pub fn import_legacy_persistent(bytes: &[u8]) -> Result<ImportedLegacyPersistent, LegacySaveError> {
    let mut decoder = ZlibDecoder::new(bytes);
    let mut raw = Vec::new();
    decoder.read_to_end(&mut raw)?;
    let val = parse_pickle(&raw)?;

    let mut out = ImportedLegacyPersistent::default();
    for (k, v) in val.dict_entries() {
        let Some(key) = k.as_str() else { continue };
        if key == "_seen_ever" {
            for (sk, _) in v.dict_entries() {
                if let Some(s) = sk.as_str() {
                    out.seen_ever.insert(s.to_string());
                } else if let Some(seq) = sk.to_vec() {
                    let joined: Vec<String> = seq
                        .iter()
                        .map(|x| x.to_json_lossy().to_string())
                        .collect();
                    out.seen_ever.insert(joined.join(":"));
                }
            }
        } else if !key.starts_with("__") {
            out.fields.insert(key.to_string(), v.to_json_lossy());
        }
    }
    Ok(out)
}

/// 解析旧 Ren'Py `.save` ZIP 文件并提取完整恢复状态（不应用项目特定 CG 标签迁移）。
pub fn import_legacy_save(zip_bytes: &[u8]) -> Result<ImportedLegacySave, LegacySaveError> {
    import_legacy_save_with_cg_tags(zip_bytes, &[])
}

/// 解析旧 Ren'Py `.save` ZIP 文件并提取完整恢复状态（按项目提供的 `legacy_cg_tags` 执行旧 CG 迁移）。
pub fn import_legacy_save_with_cg_tags(
    zip_bytes: &[u8],
    legacy_cg_tags: &[String],
) -> Result<ImportedLegacySave, LegacySaveError> {
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes))?;
    let mut imported = ImportedLegacySave {
        nvl_mode: "adv".into(),
        ..Default::default()
    };

    if let Ok(mut jf) = archive.by_name("json") {
        let mut s = String::new();
        jf.read_to_string(&mut s)?;
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
            imported.meta.save_name = v
                .get("_save_name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            imported.meta.version = v
                .get("_version")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            imported.meta.game_runtime = v
                .get("_game_runtime")
                .and_then(|x| x.as_f64())
                .unwrap_or(0.0);
            imported.meta.ctime = v.get("_ctime").and_then(|x| x.as_f64()).unwrap_or(0.0);
        }
    }

    if let Ok(mut sf) = archive.by_name("screenshot.png") {
        let mut buf = Vec::new();
        sf.read_to_end(&mut buf)?;
        imported.screenshot_png = Some(buf);
    }

    let mut log_bytes = Vec::new();
    archive.by_name("log")?.read_to_end(&mut log_bytes)?;
    let root = parse_pickle(&log_bytes)?;

    let (roots, log_obj) = match &root {
        PickleValue::Tuple(items) if items.len() >= 2 => (&items[0], &items[1]),
        _ => {
            return Err(LegacySaveError::Format(
                "log 根节点不是 (roots, RollbackLog) 二元组".into(),
            ));
        }
    };

    // 1. 提取 roots（store 变量 + _history_list + NVL）
    for (k, v) in roots.dict_entries() {
        let Some(key) = k.as_str() else { continue };
        if key == "store._history_list" {
            if let Some(items) = v.to_vec() {
                for h in items {
                    let who = h
                        .dict_get("who")
                        .and_then(|x| x.as_str().map(str::to_string));
                    let what = h
                        .dict_get("what")
                        .and_then(|x| x.as_str().map(str::to_string))
                        .unwrap_or_default();
                    if !what.is_empty() {
                        imported.history.push(LegacyHistoryEntry { who, what });
                    }
                }
            }
        } else if key == "store._web_dialogue_mode" {
            if let Some(m) = v.as_str() {
                imported.nvl_mode = m.to_string();
            }
        } else if key == "store._web_nvl_dialogue_lines" {
            if let Some(items) = v.to_vec() {
                for item in items {
                    let who = item
                        .dict_get("who")
                        .and_then(|x| x.as_str().map(str::to_string));
                    let what = item
                        .dict_get("what")
                        .or_else(|| item.dict_get("text"))
                        .and_then(|x| x.as_str().map(str::to_string))
                        .unwrap_or_default();
                    if !what.is_empty() {
                        imported.nvl_lines.push(LegacyHistoryEntry { who, what });
                    }
                }
            }
        } else if let Some(var_name) = key.strip_prefix("store.") {
            if !var_name.starts_with('_') {
                imported
                    .store_vars
                    .insert(var_name.to_string(), v.to_json_lossy());
            }
        }
    }

    // 2. 提取 RollbackLog.current.context
    if let Some(cur) = log_obj.dict_get("current") {
        if let Some(ctx) = cur.dict_get("context") {
            if let Some(cur_node) = ctx.dict_get("current") {
                if let Some(seq) = cur_node.to_vec() {
                    if let Some(file) = seq.first().and_then(|x| x.as_str()) {
                        imported.current_file = Some(file.to_string());
                    }
                    imported.current_node_hint = Some(cur_node.to_json_lossy().to_string());
                } else if let Some(s) = cur_node.as_str() {
                    imported.current_node_hint = Some(s.to_string());
                }
            }
            if let Some(rstack) = ctx.dict_get("return_stack").and_then(|x| x.to_vec()) {
                for item in rstack {
                    imported.return_stack.push(item.to_json_lossy().to_string());
                }
            }
            // 提取音频通道
            if let Some(music_map) = ctx.dict_get("music") {
                for (ch_k, mctx) in music_map.dict_entries() {
                    let ch_name = ch_k
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| ch_k.to_json_lossy().to_string());
                    if let Some(last_fn) = mctx
                        .dict_get("last_filenames")
                        .and_then(|x| x.to_vec())
                    {
                        let tracks: Vec<String> = last_fn
                            .iter()
                            .filter_map(PickleValue::as_str)
                            .map(str::to_string)
                            .collect();
                        if !tracks.is_empty() {
                            imported.music_tracks.insert(ch_name, tracks);
                        }
                    }
                }
            }
            // 提取 scene_lists + 应用可配置的旧 CG 迁移规则
            if let Some(sls) = ctx.dict_get("scene_lists") {
                extract_and_migrate_scene_lists(&sls, legacy_cg_tags, &mut imported.scene_entries);
            }
        }
    }

    Ok(imported)
}

fn extract_and_migrate_scene_lists(
    sls: &PickleValue,
    legacy_cg_tags: &[String],
    out: &mut Vec<LegacySceneEntry>,
) {
    let Some(layers) = sls.dict_get("layers") else {
        return;
    };
    for (layer_k, entries_v) in layers.dict_entries() {
        let Some(layer_name) = layer_k.as_str() else {
            continue;
        };
        let Some(entries) = entries_v.to_vec() else {
            continue;
        };
        let mut parsed_layer: Vec<LegacySceneEntry> = Vec::new();
        for sle in entries {
            let tag = sle
                .dict_get("tag")
                .and_then(|x| x.as_str().map(str::to_string))
                .unwrap_or_default();
            if tag.is_empty() || tag.contains('$') {
                continue;
            }
            let zorder = sle
                .dict_get("zorder")
                .and_then(|x| x.as_i64())
                .unwrap_or(0) as i32;
            let scene_image = sle
                .dict_get("scene_image")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            let name = sle
                .dict_get("name")
                .and_then(|x| x.to_vec())
                .map(|seq| {
                    seq.iter()
                        .filter_map(PickleValue::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| vec![tag.clone()]);
            parsed_layer.push(LegacySceneEntry {
                layer: layer_name.to_string(),
                tag,
                name,
                zorder,
                scene_image,
                migrated_legacy_cg: false,
            });
        }

        // 按项目配置的 legacy_cg_tags 迁移旧版 `show <cg>`（未设 scene_image）为 `scene <cg>`，裁掉下方旧图
        if !legacy_cg_tags.is_empty()
            && let Some(cg_idx) = parsed_layer
                .iter()
                .rposition(|e| legacy_cg_tags.iter().any(|t| t == &e.tag) && !e.scene_image)
        {
            let mut migrated = parsed_layer.split_off(cg_idx);
            if let Some(first) = migrated.first_mut() {
                first.scene_image = true;
                first.migrated_legacy_cg = true;
            }
            out.extend(migrated);
        } else {
            out.extend(parsed_layer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn import_real_renpy_save_and_persistent() {
        let Ok(save_dir) = std::env::var("SAKI_TEST_LEGACY_SAVE_DIR") else {
            return;
        };
        let dir = Path::new(&save_dir);
        if !dir.is_dir() {
            return;
        }
        if let Ok(rd) = std::fs::read_dir(dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("save") {
                    let bytes = std::fs::read(&p).unwrap();
                    if is_legacy_renpy_save(&bytes) {
                        let imported = import_legacy_save(&bytes).expect("真实 Ren'Py .save 应无损导入");
                        assert!(!imported.scene_entries.is_empty() || !imported.history.is_empty());
                        break;
                    }
                }
            }
        }

        let pers_path = dir.join("persistent");
        if pers_path.is_file() {
            let bytes = std::fs::read(pers_path).unwrap();
            let pers = import_legacy_persistent(&bytes).expect("真实 persistent 应无损导入");
            assert!(!pers.fields.is_empty() || !pers.seen_ever.is_empty());
        }
    }
}
