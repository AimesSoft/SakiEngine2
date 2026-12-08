//! SakiEngine 一代（Flutter/Dart）存档与持久化数据纯 Rust 解析器及跨平台目录发现器。
//!
//! 支持格式：
//! - `.sakisav`（v1–v20 全版本，小端序，桌面端 64 位 ID/时间戳，v1 为 32 位 ID）
//! - `game_data.sakidata`（v1–v4，小端序，Latin-1 单字节字符串解码 + `story_flowchart` JSON 解析）
//! - `saki.sakiread`（v1 `SAKI` 与 v2 `SAKR` 追加日志）+ FNV-1a 63-bit 内容已读哈希
//! - 跨平台“同一款游戏”存档目录自动发现与文件枚举

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::LegacySaveError;

pub const SAKI1_SAVE_MAGIC: &[u8; 4] = b"SAKI";
pub const SAKI1_SAVE_MIN_VERSION: i32 = 1;
pub const SAKI1_SAVE_MAX_VERSION: i32 = 20;

pub const SAKI1_GAME_DATA_MIN_VERSION: i32 = 1;
pub const SAKI1_GAME_DATA_MAX_VERSION: i32 = 4;

pub const SAKI1_READ_MAGIC_V1: &[u8; 4] = b"SAKI";
pub const SAKI1_READ_MAGIC_V2: &[u8; 4] = b"SAKR";

const MAX_SNAPSHOT_RECURSION_DEPTH: usize = 64;

// ============================================================================
// 1. `.sakisav` 数据结构与解析器（v1–v20）
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Saki1SaveSlot {
    pub version: i32,
    pub id: i64,
    pub save_time_ms: i64,
    pub current_script: String,
    pub dialogue_preview: Option<String>,
    pub screenshot_png: Option<Vec<u8>>,
    pub is_locked: bool,
    pub snapshot: Saki1Snapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Saki1Snapshot {
    pub script_index: i32,
    pub current_state: Saki1GameState,
    pub dialogue_history: Vec<Saki1HistoryEntry>,
    pub is_nvl_mode: bool,
    pub is_nvl_movie_mode: bool,
    pub is_nvln_mode: bool,
    pub is_nvl_overlay_visible: bool,
    pub nvl_dialogues: Vec<Saki1NvlDialogue>,
    pub active_looping_sounds: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Saki1GameState {
    pub background: Option<String>,
    pub movie_file: Option<String>,
    pub dialogue: Option<String>,
    pub dialogue_tag: Option<String>,
    pub speaker: Option<String>,
    pub characters: BTreeMap<String, Saki1CharacterState>,
    pub cg_characters: BTreeMap<String, Saki1CharacterState>,
    pub is_nvl_mode: bool,
    pub is_nvl_movie_mode: bool,
    pub is_nvln_mode: bool,
    pub is_nvl_overlay_visible: bool,
    pub nvl_dialogues: Vec<Saki1NvlDialogue>,
    pub menu_choices: Option<Vec<(String, String)>>,
    pub script_overlay_text: Option<String>,
    pub script_overlay_bg_color: Option<String>,
    pub script_overlay_text_color: Option<String>,
    pub script_overlay_animation: Option<String>,
    pub script_overlay_stretch_x: Option<String>,
    pub script_overlay_plain_style: bool,
    pub script_overlay_fit_screen: bool,
    pub script_overlay_fit_cover: bool,
    pub script_overlay_line_width_ratios: Option<String>,
    pub script_overlay_stretch_each_line: bool,
    pub script_overlay_revision: i32,
    pub scene_top_right_status_text: Option<String>,
    pub script_canvas_id: Option<String>,
    pub script_canvas_duration_seconds: Option<String>,
    pub script_canvas_revision: i32,
    pub nvl_presentation: Option<String>,
    pub nvl_layout: Option<String>,
    pub nvl_accumulate: bool,
    pub has_music_state: bool,
    pub current_music_region: Option<Saki1MusicRegion>,
    pub scene_filter: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Saki1MusicRegion {
    pub music_file: String,
    pub start_script_index: i32,
    pub end_script_index: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Saki1CharacterState {
    pub resource_id: String,
    pub pose: Option<String>,
    pub expression: Option<String>,
    pub position_id: Option<String>,
    pub mask_type: Option<String>,
    pub mask_color: Option<String>,
    pub animation_properties: Option<BTreeMap<String, f64>>,
    pub is_fading_out: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Saki1NvlDialogue {
    pub speaker: Option<String>,
    pub dialogue: String,
    pub dialogue_tag: Option<String>,
    pub timestamp_ms: i64,
    pub presentation: Option<String>,
    pub speaker_alias: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Saki1HistoryEntry {
    pub speaker: Option<String>,
    pub dialogue: String,
    pub dialogue_tag: Option<String>,
    pub timestamp_ms: i64,
    pub script_index: i32,
    pub source_script_file: Option<String>,
    pub source_line: Option<usize>,
}

/// 快速探测字节切片是否为 SakiEngine 一代 `.sakisav` 存档（v1–v20）。
///
/// 校验魔数 `SAKI`、版本号 `1..=20`，并进一步验证头部字段（`id`、`save_time`、
/// `current_script` 合法 UTF-8、`dialogue_preview`、`screenshot_png` 边界、`is_locked`
/// 布尔字节与内嵌快照开头字段），避免将同样以 `SAKI` + v1 开头的 `saki.sakiread` 误判。
pub fn is_saki1_save(bytes: &[u8]) -> bool {
    if bytes.len() < 8 || &bytes[0..4] != SAKI1_SAVE_MAGIC {
        return false;
    }
    let version = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if !(SAKI1_SAVE_MIN_VERSION..=SAKI1_SAVE_MAX_VERSION).contains(&version) {
        return false;
    }

    let mut reader = BinaryReader::new(bytes);
    reader.pos = 8;

    // 读取 id 与 save_time_ms
    if version == 1 {
        if reader.read_i32().is_err() {
            return false;
        }
    } else if reader.read_i64().is_err() {
        return false;
    }
    if reader.read_i64().is_err() {
        return false;
    }

    // 校验 current_script（非空/合法 UTF-8）、dialogue_preview、screenshot_png
    if reader.skip_utf8_string().is_err() {
        return false;
    }
    if reader.skip_nullable_utf8_string().is_err() {
        return false;
    }
    if reader.skip_nullable_bytes().is_err() {
        return false;
    }

    // 校验 is_locked 必须是 0 或 1，并校验紧随其后的快照首部（script_index + background）
    let Ok(locked_byte) = reader.read_u8() else {
        return false;
    };
    if locked_byte > 1 {
        return false;
    }
    if reader.read_i32().is_err() {
        return false;
    }
    if reader.skip_nullable_utf8_string().is_err() {
        return false;
    }

    // 对于 v1，如果字节长度恰好吻合 `saki.sakiread` v1（12 + count * 4），再完整校验快照结构
    if version == 1 && bytes.len() >= 12 {
        let maybe_count = i32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if maybe_count >= 0
            && 12usize
                .checked_add((maybe_count as usize).saturating_mul(4))
                .is_some_and(|expected| expected == bytes.len())
        {
            return parse_saki1_save(bytes).is_ok();
        }
    }

    true
}

/// 解析 SakiEngine 一代 `.sakisav` 二进制存档（支持 v1–v20 全版本）。
pub fn parse_saki1_save(bytes: &[u8]) -> Result<Saki1SaveSlot, LegacySaveError> {
    let mut reader = BinaryReader::new(bytes);
    let magic = reader.read_bytes(4)?;
    if magic != SAKI1_SAVE_MAGIC {
        return Err(LegacySaveError::Format(format!(
            "无效的 Saki1 存档魔数: 期望 {:?}, 实际 {:?}",
            SAKI1_SAVE_MAGIC, magic
        )));
    }

    let version = reader.read_i32()?;
    if !(SAKI1_SAVE_MIN_VERSION..=SAKI1_SAVE_MAX_VERSION).contains(&version) {
        return Err(LegacySaveError::Format(format!(
            "不支持的 Saki1 存档版本: {version} (支持 {SAKI1_SAVE_MIN_VERSION}..={SAKI1_SAVE_MAX_VERSION})"
        )));
    }

    let id = if version == 1 {
        reader.read_i32()? as i64
    } else {
        reader.read_i64()?
    };
    let save_time_ms = reader.read_i64()?;
    let current_script = reader.read_utf8_string()?;
    let dialogue_preview = reader.read_nullable_utf8_string()?;
    let screenshot_png = reader.read_nullable_bytes()?;
    let is_locked = reader.read_bool()?;
    let snapshot = read_snapshot(&mut reader, version, 0)?;

    Ok(Saki1SaveSlot {
        version,
        id,
        save_time_ms,
        current_script,
        dialogue_preview,
        screenshot_png,
        is_locked,
        snapshot,
    })
}

fn read_snapshot(
    reader: &mut BinaryReader<'_>,
    version: i32,
    depth: usize,
) -> Result<Saki1Snapshot, LegacySaveError> {
    if depth > MAX_SNAPSHOT_RECURSION_DEPTH {
        return Err(LegacySaveError::Format(
            "Saki1 快照嵌套层级过深，可能存在损坏数据".into(),
        ));
    }

    let script_index = reader.read_i32()?;
    let current_state = read_game_state(reader, version)?;

    let history_len = reader.read_count("dialogue_history")?;
    let mut dialogue_history = Vec::with_capacity(history_len.min(1024));
    for _ in 0..history_len {
        dialogue_history.push(read_history_entry(reader, version, depth + 1)?);
    }

    let is_nvl_mode = reader.read_bool()?;
    let is_nvl_movie_mode = reader.read_bool()?;
    let is_nvln_mode = if version >= 5 {
        reader.read_bool()?
    } else {
        false
    };
    let is_nvl_overlay_visible = if version >= 6 {
        reader.read_bool()?
    } else {
        is_nvl_mode
    };

    let nvl_len = reader.read_count("snapshot.nvl_dialogues")?;
    let mut nvl_dialogues = Vec::with_capacity(nvl_len.min(256));
    for _ in 0..nvl_len {
        nvl_dialogues.push(read_nvl_dialogue(reader, version)?);
    }

    let active_looping_sounds = if version >= 16 {
        let sound_count = reader.read_count("active_looping_sounds")?;
        let mut sounds = Vec::with_capacity(sound_count.min(64));
        for _ in 0..sound_count {
            sounds.push(reader.read_utf8_string()?);
        }
        Some(sounds)
    } else {
        None
    };

    Ok(Saki1Snapshot {
        script_index,
        current_state,
        dialogue_history,
        is_nvl_mode,
        is_nvl_movie_mode,
        is_nvln_mode,
        is_nvl_overlay_visible,
        nvl_dialogues,
        active_looping_sounds,
    })
}

/// 高速流式跳过历史条目内联的 `GameStateSnapshot`，同时校验结构完整性。
fn skip_snapshot(
    reader: &mut BinaryReader<'_>,
    version: i32,
    depth: usize,
) -> Result<(), LegacySaveError> {
    if depth > MAX_SNAPSHOT_RECURSION_DEPTH {
        return Err(LegacySaveError::Format(
            "Saki1 内联历史快照嵌套层级过深".into(),
        ));
    }

    let _script_index = reader.read_i32()?;
    skip_game_state(reader, version)?;

    let history_len = reader.read_count("inline_snapshot.dialogue_history")?;
    for _ in 0..history_len {
        skip_history_entry(reader, version, depth + 1)?;
    }

    let _is_nvl_mode = reader.read_u8()?;
    let _is_nvl_movie_mode = reader.read_u8()?;
    if version >= 5 {
        let _is_nvln_mode = reader.read_u8()?;
    }
    if version >= 6 {
        let _is_nvl_overlay_visible = reader.read_u8()?;
    }

    let nvl_len = reader.read_count("inline_snapshot.nvl_dialogues")?;
    for _ in 0..nvl_len {
        skip_nvl_dialogue(reader, version)?;
    }

    if version >= 16 {
        let sound_count = reader.read_count("inline_snapshot.active_looping_sounds")?;
        for _ in 0..sound_count {
            reader.skip_utf8_string()?;
        }
    }

    Ok(())
}

fn read_game_state(
    reader: &mut BinaryReader<'_>,
    version: i32,
) -> Result<Saki1GameState, LegacySaveError> {
    let background = reader.read_nullable_utf8_string()?;
    let movie_file = if version >= 3 {
        reader.read_nullable_utf8_string()?
    } else {
        None
    };
    let dialogue = reader.read_nullable_utf8_string()?;
    let dialogue_tag = if version >= 12 {
        reader.read_nullable_utf8_string()?
    } else {
        None
    };
    let speaker = reader.read_nullable_utf8_string()?;

    let characters_len = reader.read_count("characters")?;
    let mut characters = BTreeMap::new();
    for _ in 0..characters_len {
        let key = reader.read_utf8_string()?;
        let val = read_character_state(reader, version)?;
        characters.insert(key, val);
    }

    let mut cg_characters = BTreeMap::new();
    if version >= 4 {
        let cg_len = reader.read_count("cg_characters")?;
        for _ in 0..cg_len {
            let key = reader.read_utf8_string()?;
            let val = read_character_state(reader, version)?;
            cg_characters.insert(key, val);
        }
    }

    let is_nvl_mode = reader.read_bool()?;
    let is_nvl_movie_mode = reader.read_bool()?;
    let is_nvln_mode = if version >= 5 {
        reader.read_bool()?
    } else {
        false
    };
    let is_nvl_overlay_visible = if version >= 6 {
        reader.read_bool()?
    } else {
        is_nvl_mode
    };

    let nvl_len = reader.read_count("state.nvl_dialogues")?;
    let mut nvl_dialogues = Vec::with_capacity(nvl_len.min(256));
    for _ in 0..nvl_len {
        nvl_dialogues.push(read_nvl_dialogue(reader, version)?);
    }

    let menu_choices = if version >= 7 {
        let has_node = reader.read_bool()?;
        if has_node {
            let choices_len = reader.read_count("menu_choices")?;
            let mut choices = Vec::with_capacity(choices_len.min(64));
            for _ in 0..choices_len {
                let text = reader.read_utf8_string()?;
                let target_label = reader.read_utf8_string()?;
                choices.push((text, target_label));
            }
            Some(choices)
        } else {
            None
        }
    } else {
        None
    };

    let mut script_overlay_text = None;
    let mut script_overlay_bg_color = None;
    let mut script_overlay_text_color = None;
    let mut script_overlay_animation = None;
    let mut script_overlay_stretch_x = None;
    let mut script_overlay_plain_style = false;
    let mut script_overlay_fit_screen = false;
    let mut script_overlay_fit_cover = false;
    let mut script_overlay_line_width_ratios = None;
    let mut script_overlay_stretch_each_line = false;
    let mut script_overlay_revision = 0;
    let mut scene_top_right_status_text = None;

    if version >= 8 {
        script_overlay_text = reader.read_nullable_utf8_string()?;
        script_overlay_bg_color = reader.read_nullable_utf8_string()?;
        script_overlay_text_color = reader.read_nullable_utf8_string()?;
        script_overlay_animation = reader.read_nullable_utf8_string()?;
        script_overlay_stretch_x = reader.read_nullable_utf8_string()?;
        if version >= 9 {
            script_overlay_plain_style = reader.read_bool()?;
            script_overlay_fit_screen = reader.read_bool()?;
            if version >= 10 {
                script_overlay_fit_cover = reader.read_bool()?;
                if version >= 11 {
                    script_overlay_line_width_ratios = reader.read_nullable_utf8_string()?;
                    script_overlay_stretch_each_line = reader.read_bool()?;
                }
            }
        }
        script_overlay_revision = reader.read_i32()?;
        if version >= 14 {
            scene_top_right_status_text = reader.read_nullable_utf8_string()?;
        }
    }

    let (script_canvas_id, script_canvas_duration_seconds, script_canvas_revision) =
        if version >= 17 {
            let canvas_id = reader.read_nullable_utf8_string()?;
            let duration = Some(reader.read_utf8_string()?);
            let revision = reader.read_i32()?;
            (canvas_id, duration, revision)
        } else {
            (None, None, 0)
        };

    let (nvl_presentation, nvl_layout, nvl_accumulate) = if version >= 19 {
        (
            reader.read_nullable_utf8_string()?,
            reader.read_nullable_utf8_string()?,
            reader.read_bool()?,
        )
    } else {
        (None, None, true)
    };

    let (has_music_state, current_music_region, scene_filter) = if version >= 20 {
        let has_music = reader.read_bool()?;
        let music_region = match reader.read_nullable_utf8_string()? {
            Some(music_file) => {
                let start_script_index = reader.read_i32()?;
                let end_script_index = reader
                    .read_nullable_utf8_string()?
                    .and_then(|s| s.parse::<i32>().ok());
                Some(Saki1MusicRegion {
                    music_file,
                    start_script_index,
                    end_script_index,
                })
            }
            None => None,
        };
        let filter = reader.read_nullable_utf8_string()?;
        (has_music, music_region, filter)
    } else {
        (false, None, None)
    };

    Ok(Saki1GameState {
        background,
        movie_file,
        dialogue,
        dialogue_tag,
        speaker,
        characters,
        cg_characters,
        is_nvl_mode,
        is_nvl_movie_mode,
        is_nvln_mode,
        is_nvl_overlay_visible,
        nvl_dialogues,
        menu_choices,
        script_overlay_text,
        script_overlay_bg_color,
        script_overlay_text_color,
        script_overlay_animation,
        script_overlay_stretch_x,
        script_overlay_plain_style,
        script_overlay_fit_screen,
        script_overlay_fit_cover,
        script_overlay_line_width_ratios,
        script_overlay_stretch_each_line,
        script_overlay_revision,
        scene_top_right_status_text,
        script_canvas_id,
        script_canvas_duration_seconds,
        script_canvas_revision,
        nvl_presentation,
        nvl_layout,
        nvl_accumulate,
        has_music_state,
        current_music_region,
        scene_filter,
    })
}

fn skip_game_state(reader: &mut BinaryReader<'_>, version: i32) -> Result<(), LegacySaveError> {
    reader.skip_nullable_utf8_string()?; // background
    if version >= 3 {
        reader.skip_nullable_utf8_string()?; // movie_file
    }
    reader.skip_nullable_utf8_string()?; // dialogue
    if version >= 12 {
        reader.skip_nullable_utf8_string()?; // dialogue_tag
    }
    reader.skip_nullable_utf8_string()?; // speaker

    let characters_len = reader.read_count("inline_state.characters")?;
    for _ in 0..characters_len {
        reader.skip_utf8_string()?;
        skip_character_state(reader, version)?;
    }

    if version >= 4 {
        let cg_len = reader.read_count("inline_state.cg_characters")?;
        for _ in 0..cg_len {
            reader.skip_utf8_string()?;
            skip_character_state(reader, version)?;
        }
    }

    let _is_nvl_mode = reader.read_u8()?;
    let _is_nvl_movie_mode = reader.read_u8()?;
    if version >= 5 {
        let _is_nvln_mode = reader.read_u8()?;
    }
    if version >= 6 {
        let _is_nvl_overlay_visible = reader.read_u8()?;
    }

    let nvl_len = reader.read_count("inline_state.nvl_dialogues")?;
    for _ in 0..nvl_len {
        skip_nvl_dialogue(reader, version)?;
    }

    if version >= 7 && reader.read_bool()? {
        let choices_len = reader.read_count("inline_state.menu_choices")?;
        for _ in 0..choices_len {
            reader.skip_utf8_string()?;
            reader.skip_utf8_string()?;
        }
    }

    if version >= 8 {
        reader.skip_nullable_utf8_string()?;
        reader.skip_nullable_utf8_string()?;
        reader.skip_nullable_utf8_string()?;
        reader.skip_nullable_utf8_string()?;
        reader.skip_nullable_utf8_string()?;
        if version >= 9 {
            let _ = reader.read_u8()?;
            let _ = reader.read_u8()?;
            if version >= 10 {
                let _ = reader.read_u8()?;
                if version >= 11 {
                    reader.skip_nullable_utf8_string()?;
                    let _ = reader.read_u8()?;
                }
            }
        }
        let _ = reader.read_i32()?;
        if version >= 14 {
            reader.skip_nullable_utf8_string()?;
        }
    }

    if version >= 17 {
        reader.skip_nullable_utf8_string()?;
        reader.skip_utf8_string()?;
        let _ = reader.read_i32()?;
    }

    if version >= 19 {
        reader.skip_nullable_utf8_string()?;
        reader.skip_nullable_utf8_string()?;
        let _ = reader.read_u8()?;
    }

    if version >= 20 {
        let _ = reader.read_u8()?; // has_music_state
        if reader.skip_nullable_utf8_string()? {
            let _ = reader.read_i32()?; // start_script_index
            reader.skip_nullable_utf8_string()?; // end_script_index
        }
        reader.skip_nullable_utf8_string()?; // scene_filter
    }

    Ok(())
}

fn read_character_state(
    reader: &mut BinaryReader<'_>,
    version: i32,
) -> Result<Saki1CharacterState, LegacySaveError> {
    let resource_id = reader.read_utf8_string()?;
    let pose = reader.read_nullable_utf8_string()?;
    let expression = reader.read_nullable_utf8_string()?;
    let position_id = reader.read_nullable_utf8_string()?;

    let (mask_type, mask_color) = if version >= 15 {
        (
            reader.read_nullable_utf8_string()?,
            reader.read_nullable_utf8_string()?,
        )
    } else {
        (None, None)
    };

    let (animation_properties, is_fading_out) = if version >= 18 {
        let prop_count = reader.read_i32()?;
        let props = if prop_count == -1 {
            None
        } else if prop_count >= 0 {
            let count = prop_count as usize;
            if count > reader.remaining() {
                return Err(LegacySaveError::Format(format!(
                    "CharacterState.animation_properties 数量越界: {count}"
                )));
            }
            let mut map = BTreeMap::new();
            for _ in 0..count {
                let k = reader.read_utf8_string()?;
                let v = reader.read_f64()?;
                map.insert(k, v);
            }
            Some(map)
        } else {
            return Err(LegacySaveError::Format(format!(
                "CharacterState.animation_properties 数量非法: {prop_count}"
            )));
        };
        let fading = reader.read_bool()?;
        (props, fading)
    } else {
        (None, false)
    };

    Ok(Saki1CharacterState {
        resource_id,
        pose,
        expression,
        position_id,
        mask_type,
        mask_color,
        animation_properties,
        is_fading_out,
    })
}

fn skip_character_state(
    reader: &mut BinaryReader<'_>,
    version: i32,
) -> Result<(), LegacySaveError> {
    reader.skip_utf8_string()?; // resource_id
    reader.skip_nullable_utf8_string()?; // pose
    reader.skip_nullable_utf8_string()?; // expression
    reader.skip_nullable_utf8_string()?; // position_id

    if version >= 15 {
        reader.skip_nullable_utf8_string()?; // mask_type
        reader.skip_nullable_utf8_string()?; // mask_color
    }

    if version >= 18 {
        let prop_count = reader.read_i32()?;
        if prop_count >= 0 {
            let count = prop_count as usize;
            if count > reader.remaining() {
                return Err(LegacySaveError::Format(format!(
                    "内联 CharacterState.animation_properties 数量越界: {count}"
                )));
            }
            for _ in 0..count {
                reader.skip_utf8_string()?;
                let _ = reader.read_f64()?;
            }
        } else if prop_count != -1 {
            return Err(LegacySaveError::Format(format!(
                "内联 CharacterState.animation_properties 数量非法: {prop_count}"
            )));
        }
        let _ = reader.read_u8()?; // is_fading_out
    }

    Ok(())
}

fn read_nvl_dialogue(
    reader: &mut BinaryReader<'_>,
    version: i32,
) -> Result<Saki1NvlDialogue, LegacySaveError> {
    let speaker = reader.read_nullable_utf8_string()?;
    let dialogue = reader.read_utf8_string()?;
    let dialogue_tag = if version >= 12 {
        reader.read_nullable_utf8_string()?
    } else {
        None
    };
    let timestamp_ms = reader.read_i64()?;
    let (presentation, speaker_alias) = if version >= 19 {
        (
            reader.read_nullable_utf8_string()?,
            reader.read_nullable_utf8_string()?,
        )
    } else {
        (None, None)
    };

    Ok(Saki1NvlDialogue {
        speaker,
        dialogue,
        dialogue_tag,
        timestamp_ms,
        presentation,
        speaker_alias,
    })
}

fn skip_nvl_dialogue(reader: &mut BinaryReader<'_>, version: i32) -> Result<(), LegacySaveError> {
    reader.skip_nullable_utf8_string()?;
    reader.skip_utf8_string()?;
    if version >= 12 {
        reader.skip_nullable_utf8_string()?;
    }
    let _ = reader.read_i64()?;
    if version >= 19 {
        reader.skip_nullable_utf8_string()?;
        reader.skip_nullable_utf8_string()?;
    }
    Ok(())
}

fn read_history_entry(
    reader: &mut BinaryReader<'_>,
    version: i32,
    depth: usize,
) -> Result<Saki1HistoryEntry, LegacySaveError> {
    let speaker = reader.read_nullable_utf8_string()?;
    let dialogue = reader.read_utf8_string()?;
    let dialogue_tag = if version >= 12 {
        reader.read_nullable_utf8_string()?
    } else {
        None
    };
    let timestamp_ms = reader.read_i64()?;
    let script_index = reader.read_i32()?;
    let (source_script_file, source_line) = if version >= 13 {
        let file = reader.read_nullable_utf8_string()?;
        let line = reader
            .read_nullable_utf8_string()?
            .and_then(|s| s.parse::<usize>().ok());
        (file, line)
    } else {
        (None, None)
    };

    // 消费内联的 GameStateSnapshot 字节，校验结构完整性但不驻留递归副本
    skip_snapshot(reader, version, depth)?;

    Ok(Saki1HistoryEntry {
        speaker,
        dialogue,
        dialogue_tag,
        timestamp_ms,
        script_index,
        source_script_file,
        source_line,
    })
}

fn skip_history_entry(
    reader: &mut BinaryReader<'_>,
    version: i32,
    depth: usize,
) -> Result<(), LegacySaveError> {
    reader.skip_nullable_utf8_string()?;
    reader.skip_utf8_string()?;
    if version >= 12 {
        reader.skip_nullable_utf8_string()?;
    }
    let _ = reader.read_i64()?;
    let _ = reader.read_i32()?;
    if version >= 13 {
        reader.skip_nullable_utf8_string()?;
        reader.skip_nullable_utf8_string()?;
    }
    skip_snapshot(reader, version, depth)
}

// ============================================================================
// 2. `game_data.sakidata`（v1–v4）二进制解析器 + `story_flowchart` JSON 解析
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Saki1GameData {
    pub version: i32,
    pub dialog_opacity: f64,
    pub is_fullscreen: bool,
    pub dark_mode: bool,
    pub typewriter_chars_per_second: f64,
    pub skip_punctuation_delay: bool,
    pub speaker_animation: bool,
    pub auto_hide_quick_menu: bool,
    pub mouse_parallax_enabled: bool,
    pub menu_display_mode: String,
    pub fast_forward_mode: String,
    pub dialogue_font_family: String,
    pub mouse_rollback_behavior: String,
    pub is_music_enabled: bool,
    pub is_sound_enabled: bool,
    pub music_volume: f64,
    pub sound_volume: f64,
    pub voice_volume: f64,
    pub bool_vars: BTreeMap<String, bool>,
    pub int_vars: BTreeMap<String, i32>,
    pub double_vars: BTreeMap<String, f64>,
    pub string_vars: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Saki1FlowchartNode {
    pub id: String,
    pub label: String,
    pub node_type: String,
    pub script_index: i32,
    pub chapter_name: Option<String>,
    pub auto_save_id: Option<String>,
    pub is_unlocked: bool,
    pub display_name: Option<String>,
}

/// 解析 SakiEngine 一代 `game_data.sakidata`（支持 v1–v4）。
///
/// 字符串按单字节 Latin-1 解码（`b as char`），兼容一代 Dart 使用 `Uint8List.fromList(s.codeUnits)` 写入的行为。
pub fn parse_saki1_game_data(bytes: &[u8]) -> Result<Saki1GameData, LegacySaveError> {
    let mut reader = BinaryReader::new(bytes);
    let version = reader.read_i32()?;
    if !(SAKI1_GAME_DATA_MIN_VERSION..=SAKI1_GAME_DATA_MAX_VERSION).contains(&version) {
        return Err(LegacySaveError::Format(format!(
            "不支持的 Saki1 game_data.sakidata 版本: {version} (支持 {SAKI1_GAME_DATA_MIN_VERSION}..={SAKI1_GAME_DATA_MAX_VERSION})"
        )));
    }

    let dialog_opacity = reader.read_f64()?;
    let is_fullscreen = reader.read_bool()?;
    let dark_mode = reader.read_bool()?;
    let typewriter_chars_per_second = reader.read_f64()?;
    let skip_punctuation_delay = reader.read_bool()?;
    let speaker_animation = reader.read_bool()?;
    let auto_hide_quick_menu = reader.read_bool()?;
    let mouse_parallax_enabled = if version >= 3 {
        reader.read_bool()?
    } else {
        true
    };
    let menu_display_mode = reader.read_latin1_string()?;
    let fast_forward_mode = reader.read_latin1_string()?;
    let dialogue_font_family = reader.read_latin1_string()?;
    let mouse_rollback_behavior = if version >= 2 {
        reader.read_latin1_string()?
    } else {
        "rewind".to_string()
    };

    let is_music_enabled = reader.read_bool()?;
    let is_sound_enabled = reader.read_bool()?;
    let music_volume = reader.read_f64()?;
    let sound_volume = reader.read_f64()?;
    let voice_volume = if version >= 4 {
        reader.read_f64()?
    } else {
        sound_volume
    };

    let bool_count = reader.read_count("bool_vars")?;
    let mut bool_vars = BTreeMap::new();
    for _ in 0..bool_count {
        let key = reader.read_latin1_string()?;
        let val = reader.read_bool()?;
        bool_vars.insert(key, val);
    }

    let int_count = reader.read_count("int_vars")?;
    let mut int_vars = BTreeMap::new();
    for _ in 0..int_count {
        let key = reader.read_latin1_string()?;
        let val = reader.read_i32()?;
        int_vars.insert(key, val);
    }

    let double_count = reader.read_count("double_vars")?;
    let mut double_vars = BTreeMap::new();
    for _ in 0..double_count {
        let key = reader.read_latin1_string()?;
        let val = reader.read_f64()?;
        double_vars.insert(key, val);
    }

    let string_count = reader.read_count("string_vars")?;
    let mut string_vars = BTreeMap::new();
    for _ in 0..string_count {
        let key = reader.read_latin1_string()?;
        let val = reader.read_latin1_string()?;
        string_vars.insert(key, val);
    }

    Ok(Saki1GameData {
        version,
        dialog_opacity,
        is_fullscreen,
        dark_mode,
        typewriter_chars_per_second,
        skip_punctuation_delay,
        speaker_animation,
        auto_hide_quick_menu,
        mouse_parallax_enabled,
        menu_display_mode,
        fast_forward_mode,
        dialogue_font_family,
        mouse_rollback_behavior,
        is_music_enabled,
        is_sound_enabled,
        music_volume,
        sound_volume,
        voice_volume,
        bool_vars,
        int_vars,
        double_vars,
        string_vars,
    })
}

/// 从 `game_data.sakidata` 的 `string_vars["story_flowchart"]` 中安全解析剧情流程图节点列表。
///
/// 兼容一代 Latin-1 截断非 ASCII 字符导致的裸控制字符（`< 0x20`）、非法反斜杠转义（如 `\+`）
/// 以及 `displayName` / `chapterName` / `metadata` 中偶尔被截断出 `"`（0x22）或 `\`（0x5C）的情况。
pub fn parse_saki1_flowchart_json(raw: &str) -> Vec<Saki1FlowchartNode> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    // 第 1 层：清洗裸控制字符与非法反斜杠转义后直接解析
    let sanitized = sanitize_latin1_corrupted_json(trimmed);
    let parsed_value = serde_json::from_str::<serde_json::Value>(&sanitized).or_else(|_| {
        // 第 2 层：对原始串按 StoryFlowNode 已知字段锚点重新转义后再清洗解析
        let repaired = repair_corrupted_flowchart_strings(trimmed);
        let sanitized_repaired = sanitize_latin1_corrupted_json(&repaired);
        serde_json::from_str::<serde_json::Value>(&sanitized_repaired)
    });

    let Ok(val) = parsed_value else {
        return Vec::new();
    };

    let mut nodes = Vec::new();
    if let Some(map) = val.get("nodes").and_then(|v| v.as_object()) {
        for (fallback_id, node_val) in map {
            if let Some(node) = parse_flowchart_node_value(node_val, Some(fallback_id)) {
                nodes.push(node);
            }
        }
    } else if let Some(arr) = val
        .get("nodes")
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array())
    {
        for node_val in arr {
            if let Some(node) = parse_flowchart_node_value(node_val, None) {
                nodes.push(node);
            }
        }
    }

    nodes.sort_by(|a, b| a.script_index.cmp(&b.script_index).then_with(|| a.id.cmp(&b.id)));
    nodes
}

fn parse_flowchart_node_value(
    v: &serde_json::Value,
    fallback_id: Option<&str>,
) -> Option<Saki1FlowchartNode> {
    let obj = v.as_object()?;
    let id = obj
        .get("id")
        .and_then(|x| x.as_str())
        .or(fallback_id)?
        .to_string();
    let label = obj
        .get("label")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let node_type = obj
        .get("type")
        .or_else(|| obj.get("node_type"))
        .and_then(|x| x.as_str())
        .unwrap_or("chapter")
        .to_string();
    let script_index = obj
        .get("scriptIndex")
        .or_else(|| obj.get("script_index"))
        .and_then(|x| x.as_i64())
        .unwrap_or(0) as i32;
    let chapter_name = obj
        .get("chapterName")
        .or_else(|| obj.get("chapter_name"))
        .and_then(|x| x.as_str())
        .map(str::to_string);
    let auto_save_id = obj
        .get("autoSaveId")
        .or_else(|| obj.get("auto_save_id"))
        .and_then(|x| x.as_str())
        .map(str::to_string);
    let is_unlocked = obj
        .get("isUnlocked")
        .or_else(|| obj.get("is_unlocked"))
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let display_name = obj
        .get("displayName")
        .or_else(|| obj.get("display_name"))
        .and_then(|x| x.as_str())
        .map(str::to_string);

    Some(Saki1FlowchartNode {
        id,
        label,
        node_type,
        script_index,
        chapter_name,
        auto_save_id,
        is_unlocked,
        display_name,
    })
}

/// 将 JSON 字符串字面量内出现的裸控制字符（`< 0x20`）替换为 `\u00XX`，
/// 并将非法反斜杠转义（如 Latin-1 截断汉字产生的 `\+`）安全转义为 `\\`。
fn sanitize_latin1_corrupted_json(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() + 64);
    let mut in_string = false;
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        let code = ch as u32;
        if in_string {
            if ch == '\\' {
                if i + 1 < chars.len() {
                    let next = chars[i + 1];
                    let is_valid_simple =
                        matches!(next, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't');
                    let is_valid_unicode = next == 'u'
                        && i + 5 < chars.len()
                        && chars[i + 2..i + 6].iter().all(|c| c.is_ascii_hexdigit());
                    if is_valid_simple || is_valid_unicode {
                        out.push('\\');
                        out.push(next);
                        i += 2;
                        continue;
                    }
                }
                // 非法反斜杠转义：把 `\` 自身转义，下个字符下一轮正常处理
                out.push_str("\\\\");
                i += 1;
            } else if ch == '"' {
                out.push('"');
                in_string = false;
                i += 1;
            } else if code < 0x20 {
                out.push_str(&format!("\\u{:04x}", code));
                i += 1;
            } else {
                out.push(ch);
                i += 1;
            }
        } else {
            if ch == '"' {
                in_string = true;
                out.push('"');
            } else if code < 0x20 && ch != '\t' && ch != '\n' && ch != '\r' {
                // 丢弃字符串外部的非法控制字节
            } else {
                out.push(ch);
            }
            i += 1;
        }
    }
    out
}

/// 当 `displayName`、`chapterName` 或 `metadata.branchText` 因 Latin-1 截断产生未转义的
/// `"`(0x22) 或 `\`(0x5C) 时，利用 `StoryFlowNode.toJson()` 的固定字段锚点对原始字符串进行重新转义。
fn repair_corrupted_flowchart_strings(input: &str) -> String {
    let mut result = repair_field_until_anchor(input, "\"displayName\":\"", "\",\"scriptIndex\":");
    result = repair_field_until_anchor(&result, "\"chapterName\":\"", "\",\"parentNodeId\":");
    result = repair_field_until_anchor(&result, "\"branchText\":\"", "\"}}");
    result
}

fn repair_field_until_anchor(input: &str, prefix: &str, anchor: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;

    while let Some(rel_start) = input[cursor..].find(prefix) {
        let start = cursor + rel_start;
        out.push_str(&input[cursor..start + prefix.len()]);
        let val_start = start + prefix.len();
        if let Some(rel_end) = input[val_start..].find(anchor) {
            let val_end = val_start + rel_end;
            let raw_val = &input[val_start..val_end];
            for ch in raw_val.chars() {
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '"' => out.push_str("\\\""),
                    c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push_str(anchor);
            cursor = val_end + anchor.len();
        } else {
            cursor = val_start;
            break;
        }
    }

    out.push_str(&input[cursor..]);
    out
}

// ============================================================================
// 3. `saki.sakiread`（v1 `SAKI` & v2 `SAKR`）解析器 + FNV-1a 63-bit 算法
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Saki1ReadState {
    pub version: i32,
    pub stable_hashes: HashSet<i64>,
    pub legacy_dart_hashes: HashSet<i32>,
}

/// 解析 SakiEngine 一代 `saki.sakiread` 已读状态文件（支持 v1 `SAKI` 与 v2 `SAKR`）。
pub fn parse_saki1_read_state(bytes: &[u8]) -> Result<Saki1ReadState, LegacySaveError> {
    if bytes.len() < 8 {
        return Err(LegacySaveError::Format(format!(
            "saki.sakiread 文件过短: {} 字节",
            bytes.len()
        )));
    }

    let magic = &bytes[0..4];
    let version = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);

    if magic == SAKI1_READ_MAGIC_V2 {
        if version != 2 {
            return Err(LegacySaveError::Format(format!(
                "不支持的 SAKR 版本: {version} (期望 2)"
            )));
        }
        let mut state = Saki1ReadState {
            version,
            stable_hashes: HashSet::new(),
            legacy_dart_hashes: HashSet::new(),
        };
        let mut offset = 8;
        while offset + 9 <= bytes.len() {
            let kind = bytes[offset];
            let hash = i64::from_le_bytes([
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
                bytes[offset + 4],
                bytes[offset + 5],
                bytes[offset + 6],
                bytes[offset + 7],
                bytes[offset + 8],
            ]);
            offset += 9;
            match kind {
                1 => {
                    state.stable_hashes.insert(hash);
                }
                0 => {
                    state.legacy_dart_hashes.insert(hash as i32);
                }
                _ => {}
            }
        }
        return Ok(state);
    }

    if magic == SAKI1_READ_MAGIC_V1 {
        if version != 1 {
            return Err(LegacySaveError::Format(format!(
                "不支持的 SAKI v1 已读文件版本: {version} (期望 1)"
            )));
        }
        if bytes.len() < 12 {
            return Err(LegacySaveError::Format(
                "SAKI v1 已读文件缺少记录计数头部".into(),
            ));
        }
        let count = i32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if count < 0 {
            return Err(LegacySaveError::Format(format!(
                "SAKI v1 已读记录计数为负: {count}"
            )));
        }
        let expected_bytes = (count as usize)
            .checked_mul(4)
            .and_then(|n| n.checked_add(12))
            .ok_or_else(|| LegacySaveError::Format("SAKI v1 已读记录数量溢出".into()))?;
        if bytes.len() < expected_bytes {
            return Err(LegacySaveError::Format(format!(
                "SAKI v1 已读文件截断: 期望至少 {expected_bytes} 字节，实际 {} 字节",
                bytes.len()
            )));
        }
        let mut legacy_dart_hashes = HashSet::with_capacity((count as usize).min(16_384));
        let mut offset = 12;
        for _ in 0..count {
            let h = i32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ]);
            offset += 4;
            legacy_dart_hashes.insert(h);
        }
        return Ok(Saki1ReadState {
            version,
            stable_hashes: HashSet::new(),
            legacy_dart_hashes,
        });
    }

    Err(LegacySaveError::Format(format!(
        "无效的 saki.sakiread 魔数: {:?}",
        magic
    )))
}

/// SakiEngine 一代 63-bit FNV-1a 稳定哈希（与 `read_text_identifier.dart` 完全一致）。
pub fn saki1_fnv1a63(input: &str) -> i64 {
    const OFFSET_BASIS: u64 = 1_469_598_103_934_665_603;
    const PRIME: u64 = 1_099_511_628_211;
    const MASK: u64 = 0x7fff_ffff_ffff_ffff;

    let mut hash = OFFSET_BASIS;
    for &byte in input.as_bytes() {
        hash = (hash ^ (byte as u64)).wrapping_mul(PRIME) & MASK;
    }
    hash as i64
}

/// 计算 SakiEngine 一代内容已读稳定哈希：`saki1_fnv1a63("content-v1\0{speaker}\0{dialogue}")`。
pub fn saki1_content_read_hash(speaker: Option<&str>, dialogue: &str) -> i64 {
    saki1_fnv1a63(&format!(
        "content-v1\0{}\0{}",
        speaker.unwrap_or(""),
        dialogue
    ))
}

/// 计算 SakiEngine 一代旧版带脚本索引的已读稳定哈希：`saki1_fnv1a63("{speaker}|{dialogue}|{script_index}")`。
pub fn saki1_indexed_read_hash(speaker: Option<&str>, dialogue: &str, script_index: i32) -> i64 {
    saki1_fnv1a63(&format!(
        "{}|{}|{}",
        speaker.unwrap_or(""),
        dialogue,
        script_index
    ))
}

// ============================================================================
// 4. 跨平台“同一款游戏”一代存档目录发现器与文件枚举
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Saki1GameIdentity {
    /// 候选游戏目录名（如 `project.json` 的 `name`、项目目录名、`game_config.txt` L1、`legacy_saki1_names`）
    pub project_names: Vec<String>,
    /// 可选精确 BundleID / ApplicationID（如 `game_config.txt` L2、`legacy_app_ids`）
    pub app_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredSaki1SaveDir {
    pub path: PathBuf,
    /// 0 = AppSupport 非沙盒，1 = AppSupport 沙盒，2 = Documents 非沙盒，3 = Documents 沙盒
    pub priority: u8,
    pub matched_name: String,
}

/// 可测试的跨平台搜索根路径集合。
#[derive(Debug, Clone, Default)]
pub struct Saki1DiscoveryRoots {
    /// macOS `~/Library/Application Support` / Linux `${XDG_DATA_HOME:-~/.local/share}`
    pub app_support_roots: Vec<PathBuf>,
    /// Windows `%APPDATA%`（扫描 1 级 `<app>/SakiEngine/Saves` 与 2 级 `<company>/<product>/SakiEngine/Saves`）
    pub windows_appdata_roots: Vec<PathBuf>,
    /// macOS `~/Library/Containers`
    pub macos_containers_roots: Vec<PathBuf>,
    /// 非沙盒 Documents 目录（macOS `~/Documents`、Windows `%USERPROFILE%\Documents`、Linux `${XDG_DOCUMENTS_DIR:-~/Documents}`）
    pub documents_roots: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Saki1DirScan {
    pub manual_slots: BTreeMap<u32, PathBuf>,
    pub quicksaves: Vec<(Option<String>, PathBuf)>,
    pub autosaves: Vec<(u32, PathBuf)>,
    pub story_autosaves: BTreeMap<String, PathBuf>,
    pub game_data: Option<PathBuf>,
    pub read_state: Option<PathBuf>,
}

/// 检测文件是否为尚未下载到本地磁盘的云端占位文件（macOS iCloud Drive `SF_DATALESS`）。
///
/// 仅调用 `symlink_metadata`（`lstat`），绝不打开或读取文件，避免触发内核同步下载阻塞。
pub fn is_cloud_dataless_file(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        // macOS `<sys/stat.h>`: `#define SF_DATALESS 0x40000000`
        const SF_DATALESS: u32 = 0x4000_0000;
        fs::symlink_metadata(path)
            .ok()
            .is_some_and(|m| (m.st_flags() & SF_DATALESS) != 0)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

fn is_macos_system_container(bundle_name: &str) -> bool {
    let lower = bundle_name.to_ascii_lowercase();
    lower.starts_with("com.apple.") || lower.starts_with("systemgroup.com.apple.")
}

fn bundle_name_might_match_game(bundle_name: &str, target_names: &[String]) -> bool {
    let lower = bundle_name.to_ascii_lowercase();
    if lower.contains("saki") {
        return true;
    }
    target_names.iter().any(|target| {
        let t = target.to_ascii_lowercase();
        let compact: String = t.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        (!t.is_empty() && lower.contains(&t))
            || (compact.len() >= 3 && lower.contains(&compact))
    })
}

/// 跨平台发现当前系统上与 `identity` 匹配的“同一款游戏”的一代存档目录。
///
/// 结果已按规范化路径去重，并按优先级升序排序：
/// - `0`: AppSupport / APPDATA / XDG_DATA_HOME（非沙盒）
/// - `1`: macOS Containers AppSupport（沙盒）
/// - `2`: Documents（非沙盒）
/// - `3`: macOS Containers Documents（沙盒）
pub fn discover_saki1_save_dirs(identity: &Saki1GameIdentity) -> Vec<DiscoveredSaki1SaveDir> {
    let roots = default_platform_discovery_roots();
    discover_saki1_save_dirs_with_roots(identity, &roots)
}

/// 使用显式提供的根目录集合发现一代存档目录（便于单元测试与跨平台模拟）。
pub fn discover_saki1_save_dirs_with_roots(
    identity: &Saki1GameIdentity,
    roots: &Saki1DiscoveryRoots,
) -> Vec<DiscoveredSaki1SaveDir> {
    let target_names = filter_target_project_names(&identity.project_names);
    if target_names.is_empty() {
        return Vec::new();
    }

    let app_ids: Vec<String> = identity
        .app_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    // (priority, app_id_rank: 0=精确匹配app_id / 1=泛扫, discovered)
    let mut candidates: Vec<(u8, u8, DiscoveredSaki1SaveDir)> = Vec::new();

    // Priority 0: AppSupport (macOS / Linux)
    for root in &roots.app_support_roots {
        if !root.is_dir() {
            continue;
        }
        // 1) 优先检查精确 app_ids
        for app_id in &app_ids {
            collect_under_saves_root(
                &root.join(app_id).join("SakiEngine").join("Saves"),
                &target_names,
                0,
                0,
                &mut candidates,
            );
        }
        // 2) 扫描一级子目录 <any_app_dir>/SakiEngine/Saves/<matched_game_name>
        for app_dir in sorted_child_dirs(root) {
            let is_exact = app_dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| app_ids.iter().any(|id| id.eq_ignore_ascii_case(name)));
            collect_under_saves_root(
                &app_dir.join("SakiEngine").join("Saves"),
                &target_names,
                0,
                if is_exact { 0 } else { 1 },
                &mut candidates,
            );
        }
    }

    // Priority 0: Windows %APPDATA% (1 级 <app> 与 2 级 <company>/<product>)
    for root in &roots.windows_appdata_roots {
        if !root.is_dir() {
            continue;
        }
        for app_id in &app_ids {
            collect_under_saves_root(
                &root.join(app_id).join("SakiEngine").join("Saves"),
                &target_names,
                0,
                0,
                &mut candidates,
            );
        }
        for level1 in sorted_child_dirs(root) {
            let level1_exact = level1
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| app_ids.iter().any(|id| id.eq_ignore_ascii_case(name)));
            collect_under_saves_root(
                &level1.join("SakiEngine").join("Saves"),
                &target_names,
                0,
                if level1_exact { 0 } else { 1 },
                &mut candidates,
            );
            for level2 in sorted_child_dirs(&level1) {
                let level2_exact = level2
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| app_ids.iter().any(|id| id.eq_ignore_ascii_case(name)));
                collect_under_saves_root(
                    &level2.join("SakiEngine").join("Saves"),
                    &target_names,
                    0,
                    if level1_exact || level2_exact { 0 } else { 1 },
                    &mut candidates,
                );
            }
        }
    }

    // Priority 1 & 3: macOS Containers
    // 重要：macOS `~/Library/Containers` 通常有近千个容器（其中 ~85% 为 `com.apple.*` 系统容器），
    // 对无关第三方受 TCC 保护容器执行 `read_dir(Data/Library/Application Support)` 会触发内核慢路径
    // 耗时 1.5s+。这里跳过非显式匹配的 Apple 系统容器，并优先直探已知路径（<bundle>/<app_id>/SakiEngine），
    // 仅在容器名精确命中 `app_ids` 或包含目标游戏名时才做子目录枚举兜底。
    for containers_root in &roots.macos_containers_roots {
        if !containers_root.is_dir() {
            continue;
        }
        for bundle_dir in sorted_child_dirs(containers_root) {
            let bundle_name = bundle_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let bundle_exact = app_ids
                .iter()
                .any(|id| id.eq_ignore_ascii_case(bundle_name));
            if !bundle_exact && is_macos_system_container(bundle_name) {
                continue;
            }
            let data_dir = bundle_dir.join("Data");
            if !data_dir.is_dir() {
                continue;
            }

            // Priority 1: <bundle>/Data/Library/Application Support/.../SakiEngine/Saves/<name>
            let sandbox_support = data_dir.join("Library").join("Application Support");
            // 1) 兼容直接位于 Application Support/SakiEngine/Saves
            collect_under_saves_root(
                &sandbox_support.join("SakiEngine").join("Saves"),
                &target_names,
                1,
                if bundle_exact { 0 } else { 1 },
                &mut candidates,
            );
            // 2) macOS App Sandbox + Flutter path_provider 标准路径：Application Support/<bundle_id>/SakiEngine/Saves
            if !bundle_name.is_empty() {
                collect_under_saves_root(
                    &sandbox_support
                        .join(bundle_name)
                        .join("SakiEngine")
                        .join("Saves"),
                    &target_names,
                    1,
                    if bundle_exact { 0 } else { 1 },
                    &mut candidates,
                );
            }
            // 3) 显式配置的 app_ids
            for app_id in &app_ids {
                collect_under_saves_root(
                    &sandbox_support
                        .join(app_id)
                        .join("SakiEngine")
                        .join("Saves"),
                    &target_names,
                    1,
                    0,
                    &mut candidates,
                );
            }
            // 4) 仅对名称相关或显式匹配的容器做一级子目录兜底，避免对全部第三方沙盒容器 opendir 触发 TCC 慢路径
            if (bundle_exact || bundle_name_might_match_game(bundle_name, &target_names))
                && sandbox_support.is_dir()
            {
                for app_dir in sorted_child_dirs(&sandbox_support) {
                    let app_exact = bundle_exact
                        || app_dir
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|name| {
                                app_ids.iter().any(|id| id.eq_ignore_ascii_case(name))
                            });
                    collect_under_saves_root(
                        &app_dir.join("SakiEngine").join("Saves"),
                        &target_names,
                        1,
                        if app_exact { 0 } else { 1 },
                        &mut candidates,
                    );
                }
            }

            // Priority 3: <bundle>/Data/Documents/SakiEngine/Saves/<name>
            collect_under_saves_root(
                &data_dir
                    .join("Documents")
                    .join("SakiEngine")
                    .join("Saves"),
                &target_names,
                3,
                if bundle_exact { 0 } else { 1 },
                &mut candidates,
            );
        }
    }

    // Priority 2: Documents (非沙盒)
    for docs_root in &roots.documents_roots {
        if !docs_root.is_dir() {
            continue;
        }
        collect_under_saves_root(
            &docs_root.join("SakiEngine").join("Saves"),
            &target_names,
            2,
            1,
            &mut candidates,
        );
    }

    // 按 priority 升序、app_id 精确命中优先、路径字典序排序，并按规范化路径去重
    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.path.cmp(&b.2.path))
    });

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (_, _, item) in candidates {
        let canonical = fs::canonicalize(&item.path).unwrap_or_else(|_| item.path.clone());
        if seen.insert(canonical) {
            out.push(item);
        }
    }
    out
}

/// 枚举单个 Saki1 存档目录内的全部存档、全局数据与已读状态文件。
pub fn scan_saki1_save_dir(dir: &Path) -> Saki1DirScan {
    let mut scan = Saki1DirScan::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return scan;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        if name == "game_data.sakidata" {
            scan.game_data = Some(path);
            continue;
        }
        if name == "saki.sakiread" {
            scan.read_state = Some(path);
            continue;
        }
        let Some(stem) = name.strip_suffix(".sakisav") else {
            continue;
        };

        if stem == "quicksave" {
            scan.quicksaves.push((None, path));
        } else if let Some(ns) = stem.strip_prefix("quicksave_") {
            if !ns.is_empty() {
                scan.quicksaves.push((Some(ns.to_string()), path));
            }
        } else if let Some(num_str) = stem.strip_prefix("save_") {
            if let Ok(slot) = num_str.parse::<u32>() {
                scan.manual_slots.insert(slot, path);
            }
        } else if let Some(num_str) = stem.strip_prefix("autosave_") {
            if let Ok(idx) = num_str.parse::<u32>() {
                scan.autosaves.push((idx, path));
            }
        } else if let Some(story_id) = stem.strip_prefix("auto_story_")
            && !story_id.is_empty()
        {
            scan.story_autosaves.insert(story_id.to_string(), path);
        }
    }

    scan.quicksaves
        .sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    scan.autosaves
        .sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    scan
}

fn filter_target_project_names(raw_names: &[String]) -> Vec<String> {
    let mut cleaned = Vec::new();
    for raw in raw_names {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !cleaned
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            cleaned.push(trimmed.to_string());
        }
    }

    let non_generic: Vec<String> = cleaned
        .iter()
        .filter(|name| !is_generic_project_name(name))
        .cloned()
        .collect();

    if !non_generic.is_empty() {
        return non_generic;
    }

    // 仅当调用方没有提供其他游戏名且显式指定了 "SakiEngine" 本身时，允许匹配 "SakiEngine"
    cleaned
        .into_iter()
        .filter(|name| name.eq_ignore_ascii_case("SakiEngine"))
        .collect()
}

fn is_generic_project_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("DefaultProject") || name.eq_ignore_ascii_case("SakiEngine")
}

fn collect_under_saves_root(
    saves_root: &Path,
    target_names: &[String],
    priority: u8,
    app_id_rank: u8,
    out: &mut Vec<(u8, u8, DiscoveredSaki1SaveDir)>,
) {
    if !saves_root.is_dir() {
        return;
    }
    for game_dir in sorted_child_dirs(saves_root) {
        let Some(dir_name) = game_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if target_names
            .iter()
            .any(|target| target.eq_ignore_ascii_case(dir_name))
        {
            let matched_name = dir_name.to_string();
            out.push((
                priority,
                app_id_rank,
                DiscoveredSaki1SaveDir {
                    path: game_dir,
                    priority,
                    matched_name,
                },
            ));
        }
    }
}

fn sorted_child_dirs(parent: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|e| {
            let is_dir = match e.file_type() {
                Ok(ft) if ft.is_dir() => true,
                Ok(ft) if ft.is_symlink() => e.path().is_dir(),
                Ok(_) => false,
                Err(_) => e.path().is_dir(),
            };
            is_dir.then(|| e.path())
        })
        .collect();
    dirs.sort();
    dirs
}

fn default_platform_discovery_roots() -> Saki1DiscoveryRoots {
    let mut roots = Saki1DiscoveryRoots::default();

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            roots
                .app_support_roots
                .push(home.join("Library").join("Application Support"));
            roots
                .macos_containers_roots
                .push(home.join("Library").join("Containers"));
            roots.documents_roots.push(home.join("Documents"));
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
            roots.windows_appdata_roots.push(appdata);
        } else if let Some(profile) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
            roots
                .windows_appdata_roots
                .push(profile.join("AppData").join("Roaming"));
        }
        if let Some(profile) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
            roots.documents_roots.push(profile.join("Documents"));
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
        {
            roots.app_support_roots.push(xdg_data);
        } else if let Some(ref h) = home {
            roots
                .app_support_roots
                .push(h.join(".local").join("share"));
        }

        if let Some(xdg_docs) = std::env::var_os("XDG_DOCUMENTS_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
        {
            roots.documents_roots.push(xdg_docs);
        } else if let Some(ref h) = home {
            roots.documents_roots.push(h.join("Documents"));
        }
    }

    roots
}

// ============================================================================
// 内部小端序二进制读取器
// ============================================================================

struct BinaryReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BinaryReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], LegacySaveError> {
        let end = self.pos.checked_add(len).ok_or_else(|| {
            LegacySaveError::Format(format!("二进制读取偏移溢出: pos={}, len={len}", self.pos))
        })?;
        if end > self.data.len() {
            return Err(LegacySaveError::Format(format!(
                "二进制数据不足: 需要 {len} 字节，仅剩 {} 字节 (offset={})",
                self.remaining(),
                self.pos
            )));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, LegacySaveError> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_bool(&mut self) -> Result<bool, LegacySaveError> {
        Ok(self.read_u8()? == 1)
    }

    fn read_i32(&mut self) -> Result<i32, LegacySaveError> {
        let b = self.read_bytes(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_i64(&mut self) -> Result<i64, LegacySaveError> {
        let b = self.read_bytes(8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_f64(&mut self) -> Result<f64, LegacySaveError> {
        let b = self.read_bytes(8)?;
        Ok(f64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_count(&mut self, field: &str) -> Result<usize, LegacySaveError> {
        let raw = self.read_i32()?;
        if raw < 0 {
            return Err(LegacySaveError::Format(format!(
                "字段 {field} 长度为负: {raw}"
            )));
        }
        let count = raw as usize;
        if count > self.remaining() {
            return Err(LegacySaveError::Format(format!(
                "字段 {field} 数量越界: {count} > 剩余 {} 字节",
                self.remaining()
            )));
        }
        Ok(count)
    }

    fn read_utf8_string(&mut self) -> Result<String, LegacySaveError> {
        let len = self.read_i32()?;
        if len < 0 {
            return Err(LegacySaveError::Format(format!(
                "无效的 UTF-8 字符串长度: {len}"
            )));
        }
        let bytes = self.read_bytes(len as usize)?;
        std::str::from_utf8(bytes)
            .map(str::to_string)
            .map_err(|e| LegacySaveError::Format(format!("UTF-8 解码失败: {e}")))
    }

    fn skip_utf8_string(&mut self) -> Result<(), LegacySaveError> {
        let len = self.read_i32()?;
        if len < 0 {
            return Err(LegacySaveError::Format(format!(
                "无效的 UTF-8 字符串长度: {len}"
            )));
        }
        let bytes = self.read_bytes(len as usize)?;
        std::str::from_utf8(bytes)
            .map(|_| ())
            .map_err(|e| LegacySaveError::Format(format!("UTF-8 校验失败: {e}")))
    }

    fn read_nullable_utf8_string(&mut self) -> Result<Option<String>, LegacySaveError> {
        let len = self.read_i32()?;
        if len == -1 {
            return Ok(None);
        }
        if len < 0 {
            return Err(LegacySaveError::Format(format!(
                "无效的可空 UTF-8 字符串长度: {len}"
            )));
        }
        let bytes = self.read_bytes(len as usize)?;
        std::str::from_utf8(bytes)
            .map(|s| Some(s.to_string()))
            .map_err(|e| LegacySaveError::Format(format!("可空 UTF-8 解码失败: {e}")))
    }

    /// 返回 `Ok(true)` 表示非空，`Ok(false)` 表示 `-1`（None）。
    fn skip_nullable_utf8_string(&mut self) -> Result<bool, LegacySaveError> {
        let len = self.read_i32()?;
        if len == -1 {
            return Ok(false);
        }
        if len < 0 {
            return Err(LegacySaveError::Format(format!(
                "无效的可空 UTF-8 字符串长度: {len}"
            )));
        }
        let bytes = self.read_bytes(len as usize)?;
        std::str::from_utf8(bytes)
            .map(|_| true)
            .map_err(|e| LegacySaveError::Format(format!("可空 UTF-8 校验失败: {e}")))
    }

    fn read_nullable_bytes(&mut self) -> Result<Option<Vec<u8>>, LegacySaveError> {
        let len = self.read_i32()?;
        if len == -1 {
            return Ok(None);
        }
        if len < 0 {
            return Err(LegacySaveError::Format(format!(
                "无效的可空字节块长度: {len}"
            )));
        }
        let bytes = self.read_bytes(len as usize)?;
        Ok(Some(bytes.to_vec()))
    }

    fn skip_nullable_bytes(&mut self) -> Result<(), LegacySaveError> {
        let len = self.read_i32()?;
        if len == -1 {
            return Ok(());
        }
        if len < 0 {
            return Err(LegacySaveError::Format(format!(
                "无效的可空字节块长度: {len}"
            )));
        }
        let _ = self.read_bytes(len as usize)?;
        Ok(())
    }

    fn read_latin1_string(&mut self) -> Result<String, LegacySaveError> {
        let len = self.read_i32()?;
        if len < 0 {
            return Err(LegacySaveError::Format(format!(
                "无效的 Latin-1 字符串长度: {len}"
            )));
        }
        let bytes = self.read_bytes(len as usize)?;
        Ok(bytes.iter().map(|&b| b as char).collect())
    }
}

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    struct TestWriter {
        buf: Vec<u8>,
    }

    impl TestWriter {
        fn new() -> Self {
            Self { buf: Vec::new() }
        }
        fn push_raw(&mut self, bytes: &[u8]) {
            self.buf.extend_from_slice(bytes);
        }
        fn push_bool(&mut self, v: bool) {
            self.buf.push(u8::from(v));
        }
        fn push_i32(&mut self, v: i32) {
            self.buf.extend_from_slice(&v.to_le_bytes());
        }
        fn push_i64(&mut self, v: i64) {
            self.buf.extend_from_slice(&v.to_le_bytes());
        }
        fn push_f64(&mut self, v: f64) {
            self.buf.extend_from_slice(&v.to_le_bytes());
        }
        fn push_str(&mut self, s: &str) {
            self.push_i32(s.len() as i32);
            self.buf.extend_from_slice(s.as_bytes());
        }
        fn push_opt_str(&mut self, s: Option<&str>) {
            match s {
                Some(v) => self.push_str(v),
                None => self.push_i32(-1),
            }
        }
        fn push_opt_bytes(&mut self, b: Option<&[u8]>) {
            match b {
                Some(v) => {
                    self.push_i32(v.len() as i32);
                    self.buf.extend_from_slice(v);
                }
                None => self.push_i32(-1),
            }
        }
        fn push_latin1(&mut self, s: &str) {
            // 模拟 Dart 的 Uint8List.fromList(s.codeUnits)（截断低 8 位）
            let raw: Vec<u8> = s.encode_utf16().map(|cu| (cu & 0xff) as u8).collect();
            self.push_i32(raw.len() as i32);
            self.buf.extend_from_slice(&raw);
        }
    }

    fn write_char(w: &mut TestWriter, version: i32, c: &Saki1CharacterState) {
        w.push_str(&c.resource_id);
        w.push_opt_str(c.pose.as_deref());
        w.push_opt_str(c.expression.as_deref());
        w.push_opt_str(c.position_id.as_deref());
        if version >= 15 {
            w.push_opt_str(c.mask_type.as_deref());
            w.push_opt_str(c.mask_color.as_deref());
        }
        if version >= 18 {
            match &c.animation_properties {
                Some(map) => {
                    w.push_i32(map.len() as i32);
                    for (k, v) in map {
                        w.push_str(k);
                        w.push_f64(*v);
                    }
                }
                None => w.push_i32(-1),
            }
            w.push_bool(c.is_fading_out);
        }
    }

    fn write_nvl(w: &mut TestWriter, version: i32, d: &Saki1NvlDialogue) {
        w.push_opt_str(d.speaker.as_deref());
        w.push_str(&d.dialogue);
        if version >= 12 {
            w.push_opt_str(d.dialogue_tag.as_deref());
        }
        w.push_i64(d.timestamp_ms);
        if version >= 19 {
            w.push_opt_str(d.presentation.as_deref());
            w.push_opt_str(d.speaker_alias.as_deref());
        }
    }

    fn write_game_state(w: &mut TestWriter, version: i32, s: &Saki1GameState) {
        w.push_opt_str(s.background.as_deref());
        if version >= 3 {
            w.push_opt_str(s.movie_file.as_deref());
        }
        w.push_opt_str(s.dialogue.as_deref());
        if version >= 12 {
            w.push_opt_str(s.dialogue_tag.as_deref());
        }
        w.push_opt_str(s.speaker.as_deref());
        w.push_i32(s.characters.len() as i32);
        for (k, c) in &s.characters {
            w.push_str(k);
            write_char(w, version, c);
        }
        if version >= 4 {
            w.push_i32(s.cg_characters.len() as i32);
            for (k, c) in &s.cg_characters {
                w.push_str(k);
                write_char(w, version, c);
            }
        }
        w.push_bool(s.is_nvl_mode);
        w.push_bool(s.is_nvl_movie_mode);
        if version >= 5 {
            w.push_bool(s.is_nvln_mode);
        }
        if version >= 6 {
            w.push_bool(s.is_nvl_overlay_visible);
        }
        w.push_i32(s.nvl_dialogues.len() as i32);
        for d in &s.nvl_dialogues {
            write_nvl(w, version, d);
        }
        if version >= 7 {
            match &s.menu_choices {
                Some(choices) => {
                    w.push_bool(true);
                    w.push_i32(choices.len() as i32);
                    for (txt, target) in choices {
                        w.push_str(txt);
                        w.push_str(target);
                    }
                }
                None => w.push_bool(false),
            }
        }
        if version >= 8 {
            w.push_opt_str(s.script_overlay_text.as_deref());
            w.push_opt_str(s.script_overlay_bg_color.as_deref());
            w.push_opt_str(s.script_overlay_text_color.as_deref());
            w.push_opt_str(s.script_overlay_animation.as_deref());
            w.push_opt_str(s.script_overlay_stretch_x.as_deref());
            if version >= 9 {
                w.push_bool(s.script_overlay_plain_style);
                w.push_bool(s.script_overlay_fit_screen);
                if version >= 10 {
                    w.push_bool(s.script_overlay_fit_cover);
                    if version >= 11 {
                        w.push_opt_str(s.script_overlay_line_width_ratios.as_deref());
                        w.push_bool(s.script_overlay_stretch_each_line);
                    }
                }
            }
            w.push_i32(s.script_overlay_revision);
            if version >= 14 {
                w.push_opt_str(s.scene_top_right_status_text.as_deref());
            }
        }
        if version >= 17 {
            w.push_opt_str(s.script_canvas_id.as_deref());
            w.push_str(s.script_canvas_duration_seconds.as_deref().unwrap_or("0"));
            w.push_i32(s.script_canvas_revision);
        }
        if version >= 19 {
            w.push_opt_str(s.nvl_presentation.as_deref());
            w.push_opt_str(s.nvl_layout.as_deref());
            w.push_bool(s.nvl_accumulate);
        }
        if version >= 20 {
            w.push_bool(s.has_music_state);
            match &s.current_music_region {
                Some(m) => {
                    w.push_opt_str(Some(&m.music_file));
                    w.push_i32(m.start_script_index);
                    let end_str = m.end_script_index.map(|n| n.to_string());
                    w.push_opt_str(end_str.as_deref());
                }
                None => w.push_opt_str(None),
            }
            w.push_opt_str(s.scene_filter.as_deref());
        }
    }

    fn write_empty_snapshot(w: &mut TestWriter, version: i32, script_index: i32) {
        w.push_i32(script_index);
        let empty_state = Saki1GameState {
            background: Some("bg_empty".into()),
            movie_file: None,
            dialogue: None,
            dialogue_tag: None,
            speaker: None,
            characters: BTreeMap::new(),
            cg_characters: BTreeMap::new(),
            is_nvl_mode: false,
            is_nvl_movie_mode: false,
            is_nvln_mode: false,
            is_nvl_overlay_visible: false,
            nvl_dialogues: Vec::new(),
            menu_choices: None,
            script_overlay_text: None,
            script_overlay_bg_color: None,
            script_overlay_text_color: None,
            script_overlay_animation: None,
            script_overlay_stretch_x: None,
            script_overlay_plain_style: false,
            script_overlay_fit_screen: false,
            script_overlay_fit_cover: false,
            script_overlay_line_width_ratios: None,
            script_overlay_stretch_each_line: false,
            script_overlay_revision: 0,
            scene_top_right_status_text: None,
            script_canvas_id: None,
            script_canvas_duration_seconds: Some("0".into()),
            script_canvas_revision: 0,
            nvl_presentation: None,
            nvl_layout: None,
            nvl_accumulate: true,
            has_music_state: false,
            current_music_region: None,
            scene_filter: None,
        };
        write_game_state(w, version, &empty_state);
        w.push_i32(0); // history len
        w.push_bool(false);
        w.push_bool(false);
        if version >= 5 {
            w.push_bool(false);
        }
        if version >= 6 {
            w.push_bool(false);
        }
        w.push_i32(0); // nvl len
        if version >= 16 {
            w.push_i32(0); // active_looping_sounds
        }
    }

    fn build_synthetic_sakisav(version: i32) -> Vec<u8> {
        let mut w = TestWriter::new();
        w.push_raw(SAKI1_SAVE_MAGIC);
        w.push_i32(version);
        if version == 1 {
            w.push_i32(42);
        } else {
            w.push_i64(1_000_000_042);
        }
        w.push_i64(1_730_000_000_123);
        w.push_str("chapter_1");
        w.push_opt_str(Some("预览台词"));
        w.push_opt_bytes(Some(&[0x89, b'P', b'N', b'G']));
        w.push_bool(true);

        // Snapshot
        w.push_i32(256);

        let mut anim = BTreeMap::new();
        anim.insert("xcenter".into(), 0.5);
        anim.insert("alpha".into(), 0.85);
        let ch = Saki1CharacterState {
            resource_id: "heroine".into(),
            pose: Some("pose1".into()),
            expression: Some("smile".into()),
            position_id: Some("center".into()),
            mask_type: Some("tint".into()),
            mask_color: Some("#80000000".into()),
            animation_properties: Some(anim),
            is_fading_out: true,
        };
        let mut chars = BTreeMap::new();
        chars.insert("heroine".into(), ch.clone());
        let mut cg_chars = BTreeMap::new();
        cg_chars.insert("cg_main".into(), ch);

        let nvl_item = Saki1NvlDialogue {
            speaker: Some("旁白".into()),
            dialogue: "夜色渐深。".into(),
            dialogue_tag: Some("narrator".into()),
            timestamp_ms: 1_730_000_000_000,
            presentation: Some("center".into()),
            speaker_alias: Some("Narr".into()),
        };

        let state = Saki1GameState {
            background: Some("bg_school".into()),
            movie_file: Some("op.mp4".into()),
            dialogue: Some("你好，世界！".into()),
            dialogue_tag: Some("tag_a".into()),
            speaker: Some("主角".into()),
            characters: chars,
            cg_characters: cg_chars,
            is_nvl_mode: true,
            is_nvl_movie_mode: false,
            is_nvln_mode: true,
            is_nvl_overlay_visible: false,
            nvl_dialogues: vec![nvl_item.clone()],
            menu_choices: Some(vec![
                ("去操场".into(), "label_yard".into()),
                ("回教室".into(), "label_class".into()),
            ]),
            script_overlay_text: Some("第一章".into()),
            script_overlay_bg_color: Some("#ff000000".into()),
            script_overlay_text_color: Some("#ffffffff".into()),
            script_overlay_animation: Some("fade".into()),
            script_overlay_stretch_x: Some("1.25".into()),
            script_overlay_plain_style: true,
            script_overlay_fit_screen: true,
            script_overlay_fit_cover: true,
            script_overlay_line_width_ratios: Some("0.8,0.6".into()),
            script_overlay_stretch_each_line: true,
            script_overlay_revision: 7,
            scene_top_right_status_text: Some("晴 · 午后".into()),
            script_canvas_id: Some("canvas_rain".into()),
            script_canvas_duration_seconds: Some("2.5".into()),
            script_canvas_revision: 3,
            nvl_presentation: Some("vertical".into()),
            nvl_layout: Some("boxed".into()),
            nvl_accumulate: false,
            has_music_state: true,
            current_music_region: Some(Saki1MusicRegion {
                music_file: "bgm_01.ogg".into(),
                start_script_index: 120,
                end_script_index: Some(400),
            }),
            scene_filter: Some("sepia intensity:0.4 animation:none duration:0.0".into()),
        };
        write_game_state(&mut w, version, &state);

        // History (1 entry with inline snapshot)
        w.push_i32(1);
        w.push_opt_str(Some("配角"));
        w.push_str("刚才那句话是什么意思？");
        if version >= 12 {
            w.push_opt_str(Some("hist_tag"));
        }
        w.push_i64(1_729_999_999_000);
        w.push_i32(250);
        if version >= 13 {
            w.push_opt_str(Some("ch1.sks"));
            w.push_opt_str(Some("128"));
        }
        write_empty_snapshot(&mut w, version, 250);

        // Snapshot tail
        w.push_bool(true); // is_nvl_mode
        w.push_bool(false); // is_nvl_movie_mode
        if version >= 5 {
            w.push_bool(true);
        }
        if version >= 6 {
            w.push_bool(false);
        }
        w.push_i32(1);
        write_nvl(&mut w, version, &nvl_item);
        if version >= 16 {
            w.push_i32(2);
            w.push_str("se_rain.ogg");
            w.push_str("se_wind.ogg");
        }

        w.buf
    }

    #[test]
    fn roundtrip_sakisav_versions_v1_v7_v13_v18_v20() {
        for version in [1, 7, 13, 18, 20] {
            let bytes = build_synthetic_sakisav(version);
            assert!(is_saki1_save(&bytes), "v{version} 应被识别为 Saki1 存档");
            let slot = parse_saki1_save(&bytes)
                .unwrap_or_else(|e| panic!("v{version} 解析失败: {e}"));

            assert_eq!(slot.version, version);
            assert_eq!(slot.id, if version == 1 { 42 } else { 1_000_000_042 });
            assert_eq!(slot.save_time_ms, 1_730_000_000_123);
            assert_eq!(slot.current_script, "chapter_1");
            assert_eq!(slot.dialogue_preview.as_deref(), Some("预览台词"));
            assert_eq!(slot.screenshot_png.as_deref(), Some(&[0x89, b'P', b'N', b'G'][..]));
            assert!(slot.is_locked);

            let snap = &slot.snapshot;
            assert_eq!(snap.script_index, 256);
            assert_eq!(snap.dialogue_history.len(), 1);
            assert_eq!(snap.dialogue_history[0].dialogue, "刚才那句话是什么意思？");
            assert_eq!(
                snap.dialogue_history[0].dialogue_tag.as_deref(),
                if version >= 12 { Some("hist_tag") } else { None }
            );
            assert_eq!(
                snap.dialogue_history[0].source_script_file.as_deref(),
                if version >= 13 { Some("ch1.sks") } else { None }
            );
            assert_eq!(
                snap.dialogue_history[0].source_line,
                if version >= 13 { Some(128) } else { None }
            );
            assert!(snap.is_nvl_mode);
            assert_eq!(snap.is_nvln_mode, version >= 5);
            assert_eq!(snap.is_nvl_overlay_visible, version < 6);
            assert_eq!(
                snap.active_looping_sounds,
                if version >= 16 {
                    Some(vec!["se_rain.ogg".into(), "se_wind.ogg".into()])
                } else {
                    None
                }
            );

            let st = &snap.current_state;
            assert_eq!(st.background.as_deref(), Some("bg_school"));
            assert_eq!(
                st.movie_file.as_deref(),
                if version >= 3 { Some("op.mp4") } else { None }
            );
            assert_eq!(
                st.dialogue_tag.as_deref(),
                if version >= 12 { Some("tag_a") } else { None }
            );
            assert_eq!(st.cg_characters.len(), usize::from(version >= 4));
            assert_eq!(st.menu_choices.is_some(), version >= 7);
            if version >= 7 {
                assert_eq!(
                    st.menu_choices.as_ref().unwrap()[0],
                    ("去操场".into(), "label_yard".into())
                );
            }
            assert_eq!(st.script_overlay_revision, if version >= 8 { 7 } else { 0 });
            assert_eq!(st.script_overlay_fit_cover, version >= 10);
            assert_eq!(st.script_overlay_stretch_each_line, version >= 11);
            assert_eq!(
                st.scene_top_right_status_text.as_deref(),
                if version >= 14 { Some("晴 · 午后") } else { None }
            );
            assert_eq!(
                st.script_canvas_id.as_deref(),
                if version >= 17 { Some("canvas_rain") } else { None }
            );
            assert_eq!(
                st.script_canvas_duration_seconds.as_deref(),
                if version >= 17 { Some("2.5") } else { None }
            );
            assert_eq!(st.script_canvas_revision, if version >= 17 { 3 } else { 0 });

            let hero = st.characters.get("heroine").unwrap();
            assert_eq!(
                hero.mask_type.as_deref(),
                if version >= 15 { Some("tint") } else { None }
            );
            if version >= 18 {
                let anim = hero.animation_properties.as_ref().unwrap();
                assert_eq!(anim.get("xcenter"), Some(&0.5));
                assert_eq!(anim.get("alpha"), Some(&0.85));
                assert!(hero.is_fading_out);
            } else {
                assert!(hero.animation_properties.is_none());
                assert!(!hero.is_fading_out);
            }

            if version >= 19 {
                assert_eq!(st.nvl_presentation.as_deref(), Some("vertical"));
                assert_eq!(st.nvl_layout.as_deref(), Some("boxed"));
                assert!(!st.nvl_accumulate);
                assert_eq!(
                    st.nvl_dialogues[0].presentation.as_deref(),
                    Some("center")
                );
                assert_eq!(
                    st.nvl_dialogues[0].speaker_alias.as_deref(),
                    Some("Narr")
                );
            } else {
                assert!(st.nvl_accumulate);
                assert!(st.nvl_presentation.is_none());
            }

            if version >= 20 {
                assert!(st.has_music_state);
                assert_eq!(
                    st.current_music_region,
                    Some(Saki1MusicRegion {
                        music_file: "bgm_01.ogg".into(),
                        start_script_index: 120,
                        end_script_index: Some(400),
                    })
                );
                assert_eq!(
                    st.scene_filter.as_deref(),
                    Some("sepia intensity:0.4 animation:none duration:0.0")
                );
            } else {
                assert!(!st.has_music_state);
                assert!(st.current_music_region.is_none());
                assert!(st.scene_filter.is_none());
            }

            // 确认全部结构可序列化为 JSON（供 CLI inspect-save 使用）
            let json = serde_json::to_string(&slot).expect("Saki1SaveSlot 应可序列化为 JSON");
            assert!(json.contains("chapter_1"));
        }
    }

    fn build_synthetic_game_data(version: i32, flowchart_json: &str) -> Vec<u8> {
        let mut w = TestWriter::new();
        w.push_i32(version);
        w.push_f64(0.85); // dialog_opacity
        w.push_bool(true); // is_fullscreen
        w.push_bool(false); // dark_mode
        w.push_f64(60.0); // typewriter
        w.push_bool(true); // skip_punctuation
        w.push_bool(false); // speaker_animation
        w.push_bool(true); // auto_hide_quick_menu
        if version >= 3 {
            w.push_bool(false); // mouse_parallax_enabled
        }
        w.push_latin1("fullscreen");
        w.push_latin1("all");
        w.push_latin1("SourceHanSansCN");
        if version >= 2 {
            w.push_latin1("history");
        }
        w.push_bool(true); // is_music_enabled
        w.push_bool(true); // is_sound_enabled
        w.push_f64(0.7); // music_volume
        w.push_f64(0.6); // sound_volume
        if version >= 4 {
            w.push_f64(0.95); // voice_volume
        }
        // bool_vars
        w.push_i32(1);
        w.push_latin1("cg_unlocked_1");
        w.push_bool(true);
        // int_vars
        w.push_i32(1);
        w.push_latin1("ending_count");
        w.push_i32(3);
        // double_vars
        w.push_i32(1);
        w.push_latin1("play_hours");
        w.push_f64(12.5);
        // string_vars
        w.push_i32(1);
        w.push_latin1("story_flowchart");
        w.push_latin1(flowchart_json);
        w.buf
    }

    #[test]
    fn parse_game_data_v1_to_v4_and_flowchart_with_latin1_truncation() {
        // 含中文字符（包含低字节落入控制区 U+7B00=0x00 / U+4E01=0x01 以及低字节为 '"' U+4E22）
        let flowchart_with_chinese = r#"{"nodes":{"chapter_0":{"id":"chapter_0","label":"ch0","type":"chapter","displayName":"序章\u0001丢","scriptIndex":0,"chapterName":"序章","parentNodeId":null,"childNodeIds":["branch_1"],"autoSaveId":"auto_story_chapter_0","isUnlocked":true},"branch_1":{"id":"branch_1","label":"b1","type":"branch","displayName":"第一分支","scriptIndex":151,"chapterName":"第一章","parentNodeId":"chapter_0","childNodeIds":[],"autoSaveId":"auto_story_branch_151","isUnlocked":false}}}"#;

        for version in 1..=4 {
            let bytes = build_synthetic_game_data(version, flowchart_with_chinese);
            let gd = parse_saki1_game_data(&bytes)
                .unwrap_or_else(|e| panic!("game_data v{version} 解析失败: {e}"));

            assert_eq!(gd.version, version);
            assert_eq!(gd.dialog_opacity, 0.85);
            assert_eq!(gd.mouse_parallax_enabled, version < 3);
            assert_eq!(
                gd.mouse_rollback_behavior,
                if version >= 2 { "history" } else { "rewind" }
            );
            assert_eq!(gd.voice_volume, if version >= 4 { 0.95 } else { 0.6 });
            assert_eq!(gd.bool_vars.get("cg_unlocked_1"), Some(&true));
            assert_eq!(gd.int_vars.get("ending_count"), Some(&3));
            assert_eq!(gd.double_vars.get("play_hours"), Some(&12.5));

            let raw_fc = gd.string_vars.get("story_flowchart").unwrap();
            let nodes = parse_saki1_flowchart_json(raw_fc);
            assert_eq!(nodes.len(), 2, "v{version} 流程图节点应成功解析");
            assert_eq!(nodes[0].id, "chapter_0");
            assert_eq!(nodes[0].label, "ch0");
            assert_eq!(nodes[0].node_type, "chapter");
            assert_eq!(nodes[0].script_index, 0);
            assert_eq!(
                nodes[0].auto_save_id.as_deref(),
                Some("auto_story_chapter_0")
            );
            assert!(nodes[0].is_unlocked);
            assert_eq!(nodes[1].id, "branch_1");
            assert_eq!(nodes[1].script_index, 151);
            assert!(!nodes[1].is_unlocked);
        }
    }

    #[test]
    fn parse_read_state_v1_v2_and_fnv1a63_hash() {
        // v1 SAKI 格式，并验证不会被 is_saki1_save 误判
        let mut v1 = TestWriter::new();
        v1.push_raw(SAKI1_READ_MAGIC_V1);
        v1.push_i32(1);
        v1.push_i32(3);
        v1.push_i32(111);
        v1.push_i32(-222);
        v1.push_i32(333);
        assert!(
            !is_saki1_save(&v1.buf),
            "saki.sakiread v1 不应被误判为 .sakisav"
        );
        let r1 = parse_saki1_read_state(&v1.buf).expect("sakiread v1 解析失败");
        assert_eq!(r1.version, 1);
        assert!(r1.stable_hashes.is_empty());
        assert_eq!(r1.legacy_dart_hashes.len(), 3);
        assert!(r1.legacy_dart_hashes.contains(&111));
        assert!(r1.legacy_dart_hashes.contains(&-222));
        assert!(r1.legacy_dart_hashes.contains(&333));

        // v2 SAKR 格式
        let h_content = saki1_content_read_hash(Some("主角"), "你好，世界！");
        let h_narrator = saki1_content_read_hash(None, "纯旁白文本");
        assert!(h_content >= 0);
        assert!(h_narrator >= 0);
        assert_ne!(h_content, h_narrator);
        assert_eq!(
            h_content,
            saki1_fnv1a63("content-v1\0主角\0你好，世界！")
        );

        let mut v2 = TestWriter::new();
        v2.push_raw(SAKI1_READ_MAGIC_V2);
        v2.push_i32(2);
        v2.push_raw(&[0]);
        v2.push_i64(-99);
        v2.push_raw(&[1]);
        v2.push_i64(h_content);
        v2.push_raw(&[1]);
        v2.push_i64(h_narrator);

        assert!(!is_saki1_save(&v2.buf));
        let r2 = parse_saki1_read_state(&v2.buf).expect("sakiread v2 解析失败");
        assert_eq!(r2.version, 2);
        assert!(r2.legacy_dart_hashes.contains(&-99));
        assert!(r2.stable_hashes.contains(&h_content));
        assert!(r2.stable_hashes.contains(&h_narrator));
    }

    #[test]
    fn discover_same_game_dirs_priority_and_strict_isolation() {
        let base = std::env::temp_dir().join(format!(
            "saki1_discovery_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let app_support = base.join("Library/Application Support");
        let containers = base.join("Library/Containers");
        let docs = base.join("Documents");

        // 同游戏的 4 个层级目录
        let p0_dir = app_support.join("com.example.demogame/SakiEngine/Saves/DemoGame");
        let p1_dir = containers
            .join("com.example.demogame/Data/Library/Application Support/com.example.demogame/SakiEngine/Saves/demogame");
        let p2_dir = docs.join("SakiEngine/Saves/DemoGame");
        let p3_dir = containers.join("com.example.demogame/Data/Documents/SakiEngine/Saves/DemoGame");

        // 不同游戏 + 泛型目录（绝不应被误匹配）
        let other_game = app_support.join("com.example.other/SakiEngine/Saves/OtherGame");
        let generic_default = app_support.join("com.example.other/SakiEngine/Saves/DefaultProject");
        let generic_engine = docs.join("SakiEngine/Saves/SakiEngine");

        for d in [
            &p0_dir,
            &p1_dir,
            &p2_dir,
            &p3_dir,
            &other_game,
            &generic_default,
            &generic_engine,
        ] {
            fs::create_dir_all(d).unwrap();
        }

        // 在 p0 中放入各类文件验证 scan_saki1_save_dir
        fs::write(p0_dir.join("save_1.sakisav"), b"x").unwrap();
        fs::write(p0_dir.join("save_10.sakisav"), b"x").unwrap();
        fs::write(p0_dir.join("quicksave.sakisav"), b"x").unwrap();
        fs::write(p0_dir.join("quicksave_chapter_1.sakisav"), b"x").unwrap();
        fs::write(p0_dir.join("autosave_2.sakisav"), b"x").unwrap();
        fs::write(p0_dir.join("autosave_1.sakisav"), b"x").unwrap();
        fs::write(p0_dir.join("auto_story_chapter_0.sakisav"), b"x").unwrap();
        fs::write(p0_dir.join("game_data.sakidata"), b"x").unwrap();
        fs::write(p0_dir.join("saki.sakiread"), b"x").unwrap();

        let roots = Saki1DiscoveryRoots {
            app_support_roots: vec![app_support],
            windows_appdata_roots: Vec::new(),
            macos_containers_roots: vec![containers],
            documents_roots: vec![docs],
        };
        let identity = Saki1GameIdentity {
            project_names: vec![
                "DemoGame".into(),
                "DefaultProject".into(),
                "SakiEngine".into(),
            ],
            app_ids: vec!["com.example.demogame".into()],
        };

        let discovered = discover_saki1_save_dirs_with_roots(&identity, &roots);
        assert_eq!(discovered.len(), 4);
        assert_eq!(discovered[0].priority, 0);
        assert_eq!(discovered[0].path, p0_dir);
        assert_eq!(discovered[1].priority, 1);
        assert_eq!(discovered[1].path, p1_dir);
        assert_eq!(discovered[2].priority, 2);
        assert_eq!(discovered[2].path, p2_dir);
        assert_eq!(discovered[3].priority, 3);
        assert_eq!(discovered[3].path, p3_dir);

        // 确认没有任何其他游戏或泛型目录混入
        assert!(discovered.iter().all(|d| {
            d.path != other_game && d.path != generic_default && d.path != generic_engine
        }));

        // 当项目名本身就是 SakiEngine 时，允许匹配 SakiEngine
        let engine_only_identity = Saki1GameIdentity {
            project_names: vec!["SakiEngine".into()],
            app_ids: Vec::new(),
        };
        let engine_dirs = discover_saki1_save_dirs_with_roots(&engine_only_identity, &roots);
        assert_eq!(engine_dirs.len(), 1);
        assert_eq!(engine_dirs[0].path, generic_engine);

        // 扫描文件分类验证
        let scan = scan_saki1_save_dir(&p0_dir);
        assert_eq!(scan.manual_slots.keys().copied().collect::<Vec<_>>(), vec![1, 10]);
        assert_eq!(scan.quicksaves.len(), 2);
        assert_eq!(scan.quicksaves[0].0, None);
        assert_eq!(scan.quicksaves[1].0.as_deref(), Some("chapter_1"));
        assert_eq!(
            scan.autosaves.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(scan.story_autosaves.contains_key("chapter_0"));
        assert!(scan.game_data.is_some());
        assert!(scan.read_state.is_some());

        // Windows %APPDATA% 1 级与 2 级目录发现验证
        let win_appdata = base.join("AppData/Roaming");
        let win_l1 = win_appdata.join("MyGameApp/SakiEngine/Saves/DemoGame");
        let win_l2 = win_appdata.join("ExampleStudio/DemoGame/SakiEngine/Saves/DemoGame");
        let win_other = win_appdata.join("ExampleStudio/OtherApp/SakiEngine/Saves/NotSameGame");
        for d in [&win_l1, &win_l2, &win_other] {
            fs::create_dir_all(d).unwrap();
        }
        let win_roots = Saki1DiscoveryRoots {
            windows_appdata_roots: vec![win_appdata],
            ..Default::default()
        };
        let win_found = discover_saki1_save_dirs_with_roots(&identity, &win_roots);
        assert_eq!(win_found.len(), 2);
        assert!(win_found.iter().any(|d| d.path == win_l1 && d.priority == 0));
        assert!(win_found.iter().any(|d| d.path == win_l2 && d.priority == 0));
        assert!(win_found.iter().all(|d| d.path != win_other));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn reject_invalid_or_truncated_binary_inputs_without_panic() {
        assert!(!is_saki1_save(&[]));
        assert!(!is_saki1_save(b"NOPE\x01\x00\x00\x00"));
        assert!(!is_saki1_save(b"SAKI\x15\x00\x00\x00")); // version 21 > 20
        assert!(parse_saki1_save(b"SAKI\x00\x00\x00\x00").is_err());
        assert!(parse_saki1_save(b"SAKI\x14\x00\x00\x00").is_err());
        assert!(parse_saki1_game_data(&[]).is_err());
        assert!(parse_saki1_game_data(&5i32.to_le_bytes()).is_err());
        assert!(parse_saki1_read_state(b"SAKR\x09\x00\x00\x00").is_err());
        assert!(parse_saki1_read_state(b"SAKI\x01\x00\x00\x00\x05\x00\x00\x00").is_err());
    }

    #[test]
    fn verify_real_saki1_save_directory_if_present() {
        let Ok(raw_dir) = std::env::var("SAKI_TEST_SAKI1_SAVE_DIR") else {
            return;
        };
        let dir = Path::new(&raw_dir);
        if !dir.is_dir() {
            return;
        }

        let scan = scan_saki1_save_dir(dir);
        let mut total_sakisav = 0usize;
        let mut versions = std::collections::BTreeSet::new();

        for path in scan
            .manual_slots
            .values()
            .chain(scan.quicksaves.iter().map(|(_, p)| p))
            .chain(scan.autosaves.iter().map(|(_, p)| p))
            .chain(scan.story_autosaves.values())
        {
            let bytes = fs::read(path).expect("读取真实 .sakisav 失败");
            assert!(
                is_saki1_save(&bytes),
                "真实文件未被识别为 Saki1 存档: {}",
                path.display()
            );
            let slot = parse_saki1_save(&bytes)
                .unwrap_or_else(|e| panic!("解析真实存档 {} 失败: {e}", path.display()));
            assert!(
                (SAKI1_SAVE_MIN_VERSION..=SAKI1_SAVE_MAX_VERSION).contains(&slot.version),
                "异常版本号: {}",
                slot.version
            );
            versions.insert(slot.version);
            total_sakisav += 1;
        }
        assert!(total_sakisav > 0, "真实 Saki1 存档目录应至少包含 1 个 .sakisav");

        let mut flowchart_count = 0usize;
        let mut gd_version = 0i32;
        if let Some(gd_path) = &scan.game_data {
            let bytes = fs::read(gd_path).expect("读取 game_data.sakidata 失败");
            let gd = parse_saki1_game_data(&bytes).expect("解析真实 game_data.sakidata 失败");
            assert!((1..=4).contains(&gd.version));
            gd_version = gd.version;
            if let Some(raw_fc) = gd.string_vars.get("story_flowchart")
                && !raw_fc.trim().is_empty()
            {
                let nodes = parse_saki1_flowchart_json(raw_fc);
                assert!(
                    !nodes.is_empty(),
                    "真实 story_flowchart 非空但解析出 0 个节点"
                );
                flowchart_count = nodes.len();
            }
        }

        let mut read_stable = 0usize;
        let mut read_legacy = 0usize;
        let mut read_version = 0i32;
        if let Some(rs_path) = &scan.read_state {
            let bytes = fs::read(rs_path).expect("读取 saki.sakiread 失败");
            assert!(!is_saki1_save(&bytes));
            let rs = parse_saki1_read_state(&bytes).expect("解析真实 saki.sakiread 失败");
            assert!(rs.version == 1 || rs.version == 2);
            read_version = rs.version;
            read_stable = rs.stable_hashes.len();
            read_legacy = rs.legacy_dart_hashes.len();
            assert!(
                read_stable > 0 || read_legacy > 0,
                "真实 saki.sakiread 应包含已读哈希"
            );
        }

        println!(
            "[saki1 real sample] sakisav={total_sakisav} (versions={versions:?}), \
             game_data=v{gd_version} (flowchart_nodes={flowchart_count}), \
             read_state=v{read_version} (stable={read_stable}, legacy={read_legacy})"
        );
    }
}
