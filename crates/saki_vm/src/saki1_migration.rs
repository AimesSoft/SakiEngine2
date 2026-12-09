//! SakiEngine 一代（`.sakisav`、`game_data.sakidata`、`saki.sakiread`）完整读档转换与同一款游戏自动迁移引擎。
//!
//! 职责：
//! 1. 将单个 `Saki1SaveSlot` 精准转换为 SakiEngine2 原生 `SaveSnapshot`（脚本定位 + 场景/立绘/CG/滤镜/画布 + 音乐 + NVL + 历史 + 变量）；
//! 2. 扫描同一款游戏在跨平台各目录中的一代存档，只读合并迁移为二代原生 `.save` 与 `persistent.json`；
//! 3. 严格幂等防复活（基于 `persistent.data["saki1_migrated_sources"]` 指纹），绝不覆盖二代已有存档，绝不修改一代源目录。

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::PathBuf;

use saki_legacy_save::{
    DiscoveredSaki1SaveDir, Saki1CharacterState, Saki1GameData, Saki1GameIdentity, Saki1SaveSlot,
    discover_saki1_save_dirs, is_cloud_dataless_file, parse_saki1_flowchart_json,
    parse_saki1_game_data, parse_saki1_read_state, parse_saki1_save, saki1_content_read_hash,
    scan_saki1_save_dir,
};
use saki_scene::{
    BlendMode, LayerSource, MatrixColor, PosCoord, ResolvedLayer, SceneObject, SceneState,
    TransformState, parse_hex_color, relayout_auto_positions_for_canvas, resolve_sks_char_target,
    sks_pose_to_transform,
};
use saki_script::{
    Expr, Node, Stmt, Value, clean_rich_text, normalize_language_tag, resolve_localized_text,
};
use serde::Serialize;

use crate::flowchart::FlowchartGraph;
use crate::save::{self, SaveSnapshot};
use crate::ui_contract::{FlowchartNodeKind, HistoryEntry, NvlEntry, SettingsState};
use crate::{FlatOp, GameVm, strip_renpy_text_tags};

const ALL_LANGS: &[&str] = &["zhs", "zhc", "en", "jp", "ko"];
const SAKI1_MIGRATED_SOURCES_KEY: &str = "saki1_migrated_sources";
const SAKI1_SCAN_SIG_KEY: &str = "__scan_sig_v1";

#[derive(Debug, Default, Clone, Serialize)]
pub struct Saki1MigrationReport {
    pub discovered_dirs: Vec<PathBuf>,
    pub migrated_manual_slots: usize,
    pub migrated_quicksave: bool,
    pub migrated_story_autosaves: usize,
    pub migrated_read_nodes: usize,
    pub migrated_flowchart_nodes: usize,
    pub migrated_vars: usize,
    pub migrated_settings: bool,
    pub skipped_existing_slots: usize,
    pub warnings: Vec<String>,
}

impl Saki1MigrationReport {
    pub fn has_any_changes(&self) -> bool {
        self.migrated_manual_slots > 0
            || self.migrated_quicksave
            || self.migrated_story_autosaves > 0
            || self.migrated_read_nodes > 0
            || self.migrated_flowchart_nodes > 0
            || self.migrated_vars > 0
            || self.migrated_settings
    }
}

// ============================================================================
// 1. 单个 SakiEngine 一代 `.sakisav` -> 原生 `SaveSnapshot` 精准转换
// ============================================================================

/// 将解析出的 SakiEngine 一代 `Saki1SaveSlot` 精准转换为 SakiEngine2 原生 `SaveSnapshot`。
pub fn convert_saki1_save_to_snapshot(
    vm: &GameVm,
    slot: &Saki1SaveSlot,
    game_data: Option<&Saki1GameData>,
) -> SaveSnapshot {
    let target_pc = resolve_saki1_target_pc(vm, slot);
    let (node_id, file_path) = match vm.ops.get(target_pc) {
        Some(FlatOp::Node { node_id, file, .. }) => (node_id.clone(), file.clone()),
        _ => (String::new(), slot.current_script.clone()),
    };

    let scene = build_saki1_scene_state(vm, slot);
    let current_music = resolve_saki1_music(vm, slot, target_pc, &file_path);
    let mut active_looping_sounds = Vec::new();
    if let Some(sounds) = slot.snapshot.active_looping_sounds.as_ref() {
        for raw in sounds {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let resolved = vm.resolve_audio_spec("sound", trimmed);
            let clean = crate::strip_audio_from_prefix(&resolved).to_string();
            if !clean.is_empty() && !active_looping_sounds.contains(&clean) {
                active_looping_sounds.push(clean);
            }
        }
    }

    let state = &slot.snapshot.current_state;
    let nvl_mode = if slot.snapshot.is_nvl_movie_mode || state.is_nvl_movie_mode {
        Some("nvlm".to_string())
    } else if slot.snapshot.is_nvln_mode || state.is_nvln_mode {
        Some("nvln".to_string())
    } else if slot.snapshot.is_nvl_mode || state.is_nvl_mode {
        Some("nvl".to_string())
    } else {
        None
    };

    let raw_nvl_list = if !slot.snapshot.nvl_dialogues.is_empty() {
        &slot.snapshot.nvl_dialogues
    } else {
        &state.nvl_dialogues
    };
    let mut nvl_entries: Vec<NvlEntry> = Vec::with_capacity(raw_nvl_list.len());
    let nvl_len = raw_nvl_list.len();
    for (idx, item) in raw_nvl_list.iter().enumerate() {
        let speaker_id = item.speaker_alias.clone().unwrap_or_default();
        let (who, who_color) = if let Some(ref sp) = item.speaker {
            if !sp.trim().is_empty() {
                let color = if !speaker_id.is_empty() {
                    vm.resolve_speaker(Some(&speaker_id)).1
                } else {
                    "#f2d896".to_string()
                };
                (sp.trim().to_string(), color)
            } else if !speaker_id.is_empty() {
                vm.resolve_speaker(Some(&speaker_id))
            } else {
                (String::new(), "#f2d896".to_string())
            }
        } else if !speaker_id.is_empty() {
            vm.resolve_speaker(Some(&speaker_id))
        } else {
            (String::new(), "#f2d896".to_string())
        };
        let clean = clean_saki1_display_text(&item.dialogue);
        let vis = clean.chars().count();
        nvl_entries.push(NvlEntry {
            who,
            speaker_id,
            who_color,
            text: clean.clone(),
            rich_text: clean,
            visible_chars: vis,
            is_current: idx + 1 == nvl_len,
        });
    }

    let mut history: Vec<HistoryEntry> = slot
        .snapshot
        .dialogue_history
        .iter()
        .enumerate()
        .map(|(idx, entry)| HistoryEntry {
            index: idx,
            speaker: entry.speaker.clone().unwrap_or_default(),
            text: clean_saki1_display_text(&entry.dialogue),
            voice: None,
            can_jump: false,
            time_label: if entry.timestamp_ms > 0 {
                save::format_epoch_ms_timestamp(entry.timestamp_ms)
            } else {
                "刚刚".into()
            },
        })
        .collect();

    // 严格对齐 `GameVm::load_from_slot` 语义：
    // 当 `target_pc` 指向 `Say`/`SksSay` 时，`load_from_slot` 会 pop 掉 `history` 和 `nvl_entries`
    // 的最后一条，再重新执行 `target_pc` 把当前句推回。
    // 若一代存档的 `dialogue_history` / `nvl_dialogues` 已经把当前句放在末尾，保持原样即可；
    // 若最后一条不是当前句（例如老版本或边界存档未把当前句记入历史），则补推占位，避免误 pop 前一句。
    let will_reexecute_say = matches!(
        vm.ops.get(target_pc),
        Some(FlatOp::Node {
            stmt: Stmt::Say { .. } | Stmt::SksSay(_),
            ..
        })
    );
    if will_reexecute_say {
        let current_norm_candidates = say_variants_at_pc(vm, target_pc);
        let current_slot_dialogue = current_dialogue_text(slot)
            .map(|s| normalize_dialogue_for_match(&s))
            .unwrap_or_default();

        let last_history_is_current = history.last().is_some_and(|h| {
            let hn = normalize_dialogue_for_match(&h.text);
            (!current_slot_dialogue.is_empty() && hn == current_slot_dialogue)
                || current_norm_candidates.iter().any(|c| c == &hn)
        });
        if !last_history_is_current {
            let placeholder_text = current_dialogue_text(slot)
                .map(|s| clean_saki1_display_text(&s))
                .unwrap_or_default();
            if !placeholder_text.is_empty() {
                let next_idx = history.len();
                history.push(HistoryEntry {
                    index: next_idx,
                    speaker: state.speaker.clone().unwrap_or_default(),
                    text: placeholder_text,
                    voice: None,
                    can_jump: false,
                    time_label: "刚刚".into(),
                });
            }
        }

        if nvl_mode.is_some() {
            let last_nvl_is_current = nvl_entries.last().is_some_and(|e| {
                let en = normalize_dialogue_for_match(&e.text);
                (!current_slot_dialogue.is_empty() && en == current_slot_dialogue)
                    || current_norm_candidates.iter().any(|c| c == &en)
            });
            if !last_nvl_is_current && !nvl_entries.is_empty() {
                let placeholder_text = current_dialogue_text(slot)
                    .map(|s| clean_saki1_display_text(&s))
                    .unwrap_or_default();
                for prev in &mut nvl_entries {
                    prev.is_current = false;
                }
                let vis = placeholder_text.chars().count();
                nvl_entries.push(NvlEntry {
                    who: state.speaker.clone().unwrap_or_default(),
                    speaker_id: String::new(),
                    who_color: "#f2d896".into(),
                    text: placeholder_text.clone(),
                    rich_text: placeholder_text,
                    visible_chars: vis,
                    is_current: true,
                });
            }
        }
    }

    let mut vars = BTreeMap::new();
    for (k, v) in &vm.persistent.data {
        if !is_engine_internal_var(k) {
            vars.insert(k.clone(), v.clone());
        }
    }
    if let Some(gd) = game_data {
        merge_saki1_game_data_vars(gd, &mut vars, &vm.project_config.legacy_save.var_aliases, true);
    }

    let lbl = vm.label_for_pc(target_pc);
    let label_hint = lbl
        .as_deref()
        .or_else(|| (!slot.current_script.trim().is_empty()).then_some(slot.current_script.as_str()));
    let save_name = save::format_sks_save_name(&vm.ui.chapter_title, label_hint, &file_path);

    let raw_excerpt = current_dialogue_text(slot)
        .or_else(|| slot.dialogue_preview.clone())
        .unwrap_or_default();
    let cleaned_excerpt = clean_saki1_display_text(&raw_excerpt);
    let excerpt_speaker = state
        .speaker
        .as_deref()
        .or_else(|| {
            slot.snapshot
                .dialogue_history
                .last()
                .and_then(|h| h.speaker.as_deref())
        })
        .unwrap_or("");
    let excerpt = if !cleaned_excerpt.is_empty()
        && !cleaned_excerpt.trim_start().starts_with('【')
        && !cleaned_excerpt.contains('：')
        && !excerpt_speaker.trim().is_empty()
    {
        save::format_save_excerpt(excerpt_speaker, &cleaned_excerpt)
    } else {
        save::normalize_save_excerpt(&cleaned_excerpt)
    };

    SaveSnapshot {
        version: 1,
        node_id,
        file_path,
        stmt_index: target_pc,
        call_stack: Vec::new(),
        save_name,
        excerpt,
        timestamp: if vm.project_config.save_timestamp_format.as_deref() == Some("ymd_hm") {
            save::format_epoch_ms_ymd_hm_timestamp(slot.save_time_ms)
        } else {
            save::format_epoch_ms_timestamp(slot.save_time_ms)
        },
        vars,
        scene,
        current_music,
        current_music_pos: 0.0,
        active_looping_sounds,
        nvl_mode,
        nvl_entries,
        history,
    }
}

// ============================================================================
// 2. 脚本位置解析（菜单 / v13+ 行号 / 多语言对白匹配 + 上下文消歧 / 文件兜底）
// ============================================================================

fn resolve_saki1_target_pc(vm: &GameVm, slot: &Saki1SaveSlot) -> usize {
    if vm.ops.is_empty() {
        return 0;
    }

    let state = &slot.snapshot.current_state;
    let last_hist = slot.snapshot.dialogue_history.last();
    let source_script_hint = last_hist
        .and_then(|h| h.source_script_file.as_deref())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(slot.current_script.as_str());

    // 策略 1（优先菜单）：当存档正停在菜单选项处时，必须落到对应 `Stmt::Menu` 而非菜单前那句对白
    if let Some(ref menu_choices) = state.menu_choices {
        if !menu_choices.is_empty() {
            if let Some(menu_pc) = match_saki1_menu_pc(
                vm,
                menu_choices,
                source_script_hint,
                &slot.current_script,
                last_hist.and_then(|h| h.source_line),
                slot.snapshot.script_index,
            ) {
                return menu_pc;
            }
        }
    }

    let target_dialogue_norm = current_dialogue_text(slot)
        .map(|s| normalize_dialogue_for_match(&s))
        .unwrap_or_default();

    // 策略 2（v13+ 行号精确匹配）：在目标脚本文件的 ±5 行范围内找最匹配的 `SksSay`/`Say`
    if let Some(target_line) = last_hist.and_then(|h| h.source_line).filter(|&l| l > 0) {
        let mut best_line_match: Option<(i32, usize)> = None;
        for (pc, op) in vm.ops.iter().enumerate() {
            let FlatOp::Node {
                file, line, stmt, ..
            } = op
            else {
                continue;
            };
            if !matches!(stmt, Stmt::SksSay(_) | Stmt::Say { .. }) {
                continue;
            }
            if !script_file_matches(file, source_script_hint)
                && !script_file_matches(file, &slot.current_script)
            {
                continue;
            }
            let diff = line.abs_diff(target_line);
            if diff > 5 {
                continue;
            }
            let mut score = 500 - (diff as i32) * 30;
            if diff == 0 {
                score += 100;
            }
            if !target_dialogue_norm.is_empty() {
                let variants = stmt_say_variants(stmt, &vm.ui.settings.default_script_language);
                if variants.iter().any(|v| v == &target_dialogue_norm) {
                    score += 1000;
                } else if variants
                    .iter()
                    .any(|v| v.contains(&target_dialogue_norm) || target_dialogue_norm.contains(v))
                {
                    score += 200;
                }
            }
            if best_line_match.is_none_or(|(best_score, _)| score > best_score) {
                best_line_match = Some((score, pc));
            }
        }
        if let Some((best_score, pc)) = best_line_match {
            // 若行号完全命中，或 ±5 行内且对白一致，直接采纳
            if best_score >= 600 || target_dialogue_norm.is_empty() || best_score >= 1000 {
                return pc;
            }
        }
    }

    // 策略 3（v1–v12 及行号偏移兜底）：
    // 优先在目标脚本文件内分层查找（精确/包含 -> 历史上下文锚点回推 -> 字符相似度），
    // 文件内均未命中时再扩至全剧本执行同等分层查找。
    if !target_dialogue_norm.is_empty() {
        let speaker_hint = state
            .speaker
            .as_deref()
            .or_else(|| last_hist.and_then(|h| h.speaker.as_deref()));

        for restrict_file in [true, false] {
            let mut exact_hits = Vec::new();
            let mut fuzzy_hits = Vec::new();
            for (pc, op) in vm.ops.iter().enumerate() {
                let FlatOp::Node { file, stmt, .. } = op else {
                    continue;
                };
                if !matches!(stmt, Stmt::SksSay(_) | Stmt::Say { .. }) {
                    continue;
                }
                if restrict_file
                    && !script_file_matches(file, source_script_hint)
                    && !script_file_matches(file, &slot.current_script)
                {
                    continue;
                }
                let variants = stmt_say_variants(stmt, &vm.ui.settings.default_script_language);
                if variants.iter().any(|v| v == &target_dialogue_norm) {
                    exact_hits.push(pc);
                } else if target_dialogue_norm.chars().count() >= 4
                    && variants.iter().any(|v| {
                        v.chars().count() >= 4
                            && (v.contains(&target_dialogue_norm)
                                || target_dialogue_norm.contains(v))
                    })
                {
                    fuzzy_hits.push(pc);
                }
            }

            let candidates = if !exact_hits.is_empty() {
                exact_hits
            } else {
                fuzzy_hits
            };
            if !candidates.is_empty() {
                return disambiguate_say_candidates(
                    vm,
                    slot,
                    &candidates,
                    speaker_hint,
                    source_script_hint,
                );
            }

            // 策略 3b（历史上下文锚点回推）：用前 1–4 句历史精确锚点向后推进定位修订句
            if let Some(pc) = match_say_by_history_anchor(
                vm,
                slot,
                &target_dialogue_norm,
                speaker_hint,
                source_script_hint,
                restrict_file,
            ) {
                return pc;
            }

            // 策略 3c（字符相似度兜底）：bigram Dice 系数 + 短串字符重叠
            if let Some(pc) = match_say_by_similarity(
                vm,
                slot,
                &target_dialogue_norm,
                speaker_hint,
                source_script_hint,
                restrict_file,
            ) {
                return pc;
            }
        }
    }

    // 策略 4（文件 / label 兜底）
    if !slot.current_script.trim().is_empty() {
        if let Some(&pc) = vm.labels.get(slot.current_script.trim()) {
            return pc;
        }
        let target_lower = slot.current_script.trim().to_ascii_lowercase();
        if let Some((_, &pc)) = vm
            .labels
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == target_lower)
        {
            return pc;
        }
        if let Some((pc, _)) = vm.ops.iter().enumerate().find(|(_, op)| {
            matches!(op, FlatOp::Node { file, .. } if script_file_matches(file, &slot.current_script))
        }) {
            return pc;
        }
    }

    0
}

fn match_saki1_menu_pc(
    vm: &GameVm,
    menu_choices: &[(String, String)],
    source_script_hint: &str,
    current_script: &str,
    hint_line: Option<usize>,
    script_index: i32,
) -> Option<usize> {
    let default_lang = &vm.ui.settings.default_script_language;
    for restrict_file in [true, false] {
        let mut best: Option<(i32, usize)> = None;
        for (pc, op) in vm.ops.iter().enumerate() {
            let FlatOp::Node {
                file, line, stmt, ..
            } = op
            else {
                continue;
            };
            let Stmt::Menu { items, .. } = stmt else {
                continue;
            };
            if restrict_file
                && !script_file_matches(file, source_script_hint)
                && !script_file_matches(file, current_script)
            {
                continue;
            }
            let mut score = 0i32;
            if items.len() == menu_choices.len() {
                score += 15;
            }
            for (choice_text, choice_target) in menu_choices {
                let norm_choice = normalize_dialogue_for_match(choice_text);
                let target_trimmed = choice_target.trim();
                let mut item_best = 0i32;
                for it in items {
                    let mut s = 0i32;
                    if let Some(jump_target) = extract_first_jump_target(&it.body) {
                        if !target_trimmed.is_empty()
                            && jump_target.eq_ignore_ascii_case(target_trimmed)
                        {
                            s += 40;
                        }
                    }
                    if !norm_choice.is_empty() {
                        let cap_variants = text_variants(&it.caption, default_lang);
                        if cap_variants.iter().any(|v| v == &norm_choice) {
                            s += 25;
                        } else if cap_variants
                            .iter()
                            .any(|v| v.contains(&norm_choice) || norm_choice.contains(v))
                        {
                            s += 10;
                        }
                    }
                    if s > item_best {
                        item_best = s;
                    }
                }
                score += item_best;
            }
            if score <= 0 {
                continue;
            }
            // 同分时用菜单前行号或 script_index 距离微调
            if let Some(hl) = hint_line {
                let diff = line.abs_diff(hl).min(100) as i32;
                score -= diff / 10;
            } else if script_index >= 0 {
                let diff = pc.abs_diff(script_index as usize).min(200) as i32;
                score -= diff / 25;
            }
            if best.is_none_or(|(bs, _)| score > bs) {
                best = Some((score, pc));
            }
        }
        if let Some((_, pc)) = best {
            return Some(pc);
        }
    }
    None
}

fn disambiguate_say_candidates(
    vm: &GameVm,
    slot: &Saki1SaveSlot,
    candidates: &[usize],
    speaker_hint: Option<&str>,
    source_script_hint: &str,
) -> usize {
    if candidates.len() == 1 {
        return candidates[0];
    }

    let default_lang = &vm.ui.settings.default_script_language;
    let hist = &slot.snapshot.dialogue_history;
    // 取前 1–2 句上下文（排除末尾与当前句重复的那条）
    let current_norm = current_dialogue_text(slot)
        .map(|s| normalize_dialogue_for_match(&s))
        .unwrap_or_default();
    let end_idx = if hist
        .last()
        .is_some_and(|h| normalize_dialogue_for_match(&h.dialogue) == current_norm)
    {
        hist.len().saturating_sub(1)
    } else {
        hist.len()
    };
    let prev1 = end_idx
        .checked_sub(1)
        .and_then(|i| hist.get(i))
        .map(|h| normalize_dialogue_for_match(&h.dialogue))
        .filter(|s| !s.is_empty());
    let prev2 = end_idx
        .checked_sub(2)
        .and_then(|i| hist.get(i))
        .map(|h| normalize_dialogue_for_match(&h.dialogue))
        .filter(|s| !s.is_empty());

    // 计算同文件内的所有指令总数用于 script_index 相对比例比较
    let file_op_indices: Vec<usize> = vm
        .ops
        .iter()
        .enumerate()
        .filter_map(|(pc, op)| match op {
            FlatOp::Node { file, .. }
                if script_file_matches(file, source_script_hint)
                    || script_file_matches(file, &slot.current_script) =>
            {
                Some(pc)
            }
            _ => None,
        })
        .collect();
    let total_file_ops = file_op_indices.len().max(1);

    let mut best_score = i64::MIN;
    let mut best_pc = candidates[0];

    for &cand_pc in candidates {
        let mut score = 0i64;
        // 1. 说话人匹配
        if let Some(sp_hint) = speaker_hint.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(FlatOp::Node { stmt, .. }) = vm.ops.get(cand_pc) {
                let sp_matches = stmt_speaker_matches(vm, stmt, sp_hint);
                if sp_matches {
                    score += 35;
                }
            }
        }
        // 2. 前 1–2 句上下文匹配
        let mut found_prev_says = Vec::new();
        let mut scan = cand_pc;
        while scan > 0 && found_prev_says.len() < 2 {
            scan -= 1;
            if let Some(FlatOp::Node { stmt, .. }) = vm.ops.get(scan) {
                if matches!(stmt, Stmt::SksSay(_) | Stmt::Say { .. }) {
                    found_prev_says.push(stmt_say_variants(stmt, default_lang));
                }
            }
        }
        if let (Some(p1), Some(v1)) = (&prev1, found_prev_says.first()) {
            if v1.iter().any(|x| x == p1) {
                score += 80;
            }
        }
        if let (Some(p2), Some(v2)) = (&prev2, found_prev_says.get(1)) {
            if v2.iter().any(|x| x == p2) {
                score += 50;
            }
        }
        // 3. script_index 接近度
        if slot.snapshot.script_index >= 0 {
            if let Ok(pos_in_file) = file_op_indices.binary_search(&cand_pc) {
                let target_idx = (slot.snapshot.script_index as usize).min(total_file_ops);
                let dist = pos_in_file.abs_diff(target_idx) as i64;
                score -= dist.min(500);
            }
        }

        if score > best_score {
            best_score = score;
            best_pc = cand_pc;
        }
    }

    best_pc
}

fn match_say_by_history_anchor(
    vm: &GameVm,
    slot: &Saki1SaveSlot,
    target_dialogue_norm: &str,
    speaker_hint: Option<&str>,
    source_script_hint: &str,
    restrict_file: bool,
) -> Option<usize> {
    let hist = &slot.snapshot.dialogue_history;
    if hist.is_empty() {
        return None;
    }

    // 跳过末尾与当前句相同的记录，检查其前 1–4 句（即原历史倒数第 2 至倒数第 5 句）
    let end_idx = if hist
        .last()
        .is_some_and(|h| normalize_dialogue_for_match(&h.dialogue) == target_dialogue_norm)
    {
        hist.len().saturating_sub(1)
    } else {
        hist.len()
    };
    if end_idx == 0 {
        return None;
    }

    let default_lang = &vm.ui.settings.default_script_language;
    let sp_hint = speaker_hint.map(str::trim).filter(|s| !s.is_empty());

    for steps_back in 1..=4usize {
        let Some(anchor_hist_idx) = end_idx.checked_sub(steps_back) else {
            break;
        };
        let anchor_norm = normalize_dialogue_for_match(&hist[anchor_hist_idx].dialogue);
        if anchor_norm.is_empty() {
            continue;
        }

        let mut candidates = Vec::new();
        for (anchor_pc, op) in vm.ops.iter().enumerate() {
            let FlatOp::Node {
                file: anchor_file,
                stmt,
                ..
            } = op
            else {
                continue;
            };
            if !matches!(stmt, Stmt::SksSay(_) | Stmt::Say { .. }) {
                continue;
            }
            if restrict_file
                && !script_file_matches(anchor_file, source_script_hint)
                && !script_file_matches(anchor_file, &slot.current_script)
            {
                continue;
            }
            let anchor_variants = stmt_say_variants(stmt, default_lang);
            if !anchor_variants.iter().any(|v| v == &anchor_norm) {
                continue;
            }

            // 沿 ops 向后推进对应步数的同文件对白
            let mut remaining = steps_back;
            for (cand_pc, cand_op) in vm.ops.iter().enumerate().skip(anchor_pc + 1) {
                let FlatOp::Node {
                    file: cand_file,
                    stmt: cand_stmt,
                    ..
                } = cand_op
                else {
                    continue;
                };
                if cand_file != anchor_file {
                    break;
                }
                if !matches!(cand_stmt, Stmt::SksSay(_) | Stmt::Say { .. }) {
                    continue;
                }
                remaining -= 1;
                if remaining == 0 {
                    let cand_variants = stmt_say_variants(cand_stmt, default_lang);
                    let sim = max_dialogue_similarity(target_dialogue_norm, &cand_variants);
                    let speaker_ok =
                        sp_hint.is_some_and(|sp| stmt_speaker_matches(vm, cand_stmt, sp));
                    if (sim >= 0.35 || (speaker_ok && sim >= 0.20))
                        && !candidates.contains(&cand_pc)
                    {
                        candidates.push(cand_pc);
                    }
                    break;
                }
            }
        }

        if !candidates.is_empty() {
            return Some(disambiguate_say_candidates(
                vm,
                slot,
                &candidates,
                speaker_hint,
                source_script_hint,
            ));
        }
    }

    None
}

fn match_say_by_similarity(
    vm: &GameVm,
    slot: &Saki1SaveSlot,
    target_dialogue_norm: &str,
    speaker_hint: Option<&str>,
    source_script_hint: &str,
    restrict_file: bool,
) -> Option<usize> {
    let default_lang = &vm.ui.settings.default_script_language;
    let sp_hint = speaker_hint.map(str::trim).filter(|s| !s.is_empty());

    let mut scored: Vec<(usize, f64)> = Vec::new();
    let mut best_sim = 0.0f64;

    for (pc, op) in vm.ops.iter().enumerate() {
        let FlatOp::Node { file, stmt, .. } = op else {
            continue;
        };
        if !matches!(stmt, Stmt::SksSay(_) | Stmt::Say { .. }) {
            continue;
        }
        if restrict_file
            && !script_file_matches(file, source_script_hint)
            && !script_file_matches(file, &slot.current_script)
        {
            continue;
        }
        let variants = stmt_say_variants(stmt, default_lang);
        let sim = max_dialogue_similarity(target_dialogue_norm, &variants);
        let sp_match = sp_hint.is_some_and(|sp| stmt_speaker_matches(vm, stmt, sp));
        let threshold = if restrict_file {
            if sp_match { 0.50 } else { 0.60 }
        } else if sp_match {
            0.70
        } else {
            0.75
        };
        if sim >= threshold {
            if sim > best_sim {
                best_sim = sim;
            }
            scored.push((pc, sim));
        }
    }

    if scored.is_empty() {
        return None;
    }

    let top_candidates: Vec<usize> = scored
        .into_iter()
        .filter(|(_, sim)| (best_sim - *sim) <= 0.02)
        .map(|(pc, _)| pc)
        .collect();
    Some(disambiguate_say_candidates(
        vm,
        slot,
        &top_candidates,
        speaker_hint,
        source_script_hint,
    ))
}

fn max_dialogue_similarity(target: &str, variants: &[String]) -> f64 {
    variants
        .iter()
        .map(|v| dialogue_similarity(target, v))
        .fold(0.0f64, f64::max)
}

/// 计算两段已归一化对白文本的字符相似度（0.0–1.0）。
/// 常规长度使用字符 bigram Dice 系数；单字符或极短串（<= 4 字）辅以字符多重集重叠比例。
fn dialogue_similarity(a: &str, b: &str) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let chars_a: Vec<char> = a.chars().collect();
    let chars_b: Vec<char> = b.chars().collect();
    let min_len = chars_a.len().min(chars_b.len());

    let char_dice = multiset_dice(chars_a.clone(), chars_b.clone());
    if min_len < 2 {
        return char_dice;
    }

    let bigrams_a: Vec<(char, char)> = chars_a.windows(2).map(|w| (w[0], w[1])).collect();
    let bigrams_b: Vec<(char, char)> = chars_b.windows(2).map(|w| (w[0], w[1])).collect();
    let bigram_dice = multiset_dice(bigrams_a, bigrams_b);

    if min_len <= 4 {
        0.5 * bigram_dice + 0.5 * char_dice
    } else {
        bigram_dice
    }
}

fn multiset_dice<T: Ord>(mut a: Vec<T>, mut b: Vec<T>) -> f64 {
    let total = a.len() + b.len();
    if total == 0 {
        return 0.0;
    }
    a.sort_unstable();
    b.sort_unstable();
    let mut i = 0;
    let mut j = 0;
    let mut common = 0usize;
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                common += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    (2.0 * common as f64) / (total as f64)
}

fn stmt_speaker_matches(vm: &GameVm, stmt: &Stmt, sp_hint: &str) -> bool {
    let char_key = match stmt {
        Stmt::SksSay(s) => s.character.as_deref(),
        Stmt::Say { who, .. } => who.as_deref(),
        _ => None,
    };
    let Some(key) = char_key else {
        return false;
    };
    if key.eq_ignore_ascii_case(sp_hint) {
        return true;
    }
    if let Some(def) = vm.characters.get(key) {
        if def.display_name.eq_ignore_ascii_case(sp_hint) {
            return true;
        }
    }
    if let Some(decl) = vm.catalog.sks_characters.get(key) {
        if decl.resource_id.eq_ignore_ascii_case(sp_hint)
            || text_variants(&decl.display_name, &vm.ui.settings.default_script_language)
                .iter()
                .any(|v| v.eq_ignore_ascii_case(sp_hint))
        {
            return true;
        }
    }
    false
}

fn extract_first_jump_target(nodes: &[Node]) -> Option<String> {
    for node in nodes {
        match &node.stmt {
            Stmt::Jump {
                target,
                expression: false,
            } => return Some(target.clone()),
            Stmt::If { branches } => {
                for (_, body) in branches {
                    if let Some(t) = extract_first_jump_target(body) {
                        return Some(t);
                    }
                }
            }
            Stmt::While { body, .. } => {
                if let Some(t) = extract_first_jump_target(body) {
                    return Some(t);
                }
            }
            _ => {}
        }
    }
    None
}

// ============================================================================
// 3. 场景 `SceneState` 与音乐还原
// ============================================================================

fn build_saki1_scene_state(vm: &GameVm, slot: &Saki1SaveSlot) -> SceneState {
    let state = &slot.snapshot.current_state;
    let mut scene = SceneState::default();
    scene.mouse_parallax_enabled = vm.ui.settings.mouse_parallax;
    scene.set_auto_lighting_config(vm.project_config.auto_lighting.clone());

    let mut objs: Vec<SceneObject> = Vec::new();
    let mut next_zorder = 0i32;

    // 1. 背景
    let mut migrated_bg_raw: Option<String> = None;
    let mut migrated_bg_path: Option<String> = None;
    if let Some(bg_raw) = state
        .background
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        migrated_bg_raw = Some(bg_raw.to_string());
        let layers = if let Some(rgba) = parse_hex_color(bg_raw) {
            vec![ResolvedLayer {
                source: LayerSource::Solid(rgba),
                blend: BlendMode::Normal,
                zoom: 1.0,
                fit_to_viewport: true,
                crop: None,
                matrixcolor: MatrixColor::default(),
            }]
        } else if let Some(path) = vm.catalog.sks_assets.find_background(bg_raw) {
            migrated_bg_path = Some(path.to_string());
            vec![ResolvedLayer {
                source: LayerSource::Image(path.to_string()),
                blend: BlendMode::Normal,
                zoom: 1.0,
                fit_to_viewport: true,
                crop: None,
                matrixcolor: MatrixColor::default(),
            }]
        } else {
            let mut ctx = vm.eval_ctx();
            let parts: Vec<String> = bg_raw.split_whitespace().map(str::to_string).collect();
            if let Some((tag, attrs)) = parts.split_first() {
                let (mut ls, _) = vm.catalog.resolve_displayable(tag, attrs, &mut ctx);
                for l in &mut ls {
                    l.fit_to_viewport = true;
                }
                migrated_bg_path = ls.iter().find_map(|l| match &l.source {
                    LayerSource::Image(p) if !p.is_empty() => Some(p.clone()),
                    _ => None,
                });
                ls
            } else {
                Vec::new()
            }
        };

        let bg_tf = TransformState::scene_default();
        objs.push(SceneObject {
            tag: "bg".into(),
            alias: None,
            attributes: vec![bg_raw.to_string()],
            layers,
            transform: bg_tf.clone(),
            base_transform: Some(bg_tf),
            atl: None,
            zorder: next_zorder,
            is_scene_bg: true,
            parallax_depth: 0.22,
            previous_layers: None,
            local_dissolve_elapsed: 0.0,
            local_dissolve_duration: 0.0,
            hiding: false,
            auto_position: false,
            is_cg: false,
            sks_resource_id: None,
            sks_pose: None,
            sks_expression: None,
            sks_pose_id: None,
            pose_tween: None,
            opacity_tween: None,
            auto_lighting_mc: MatrixColor::default(),
        });
        next_zorder += 1;
    }

    // 2. 全屏 CG
    for (key, ch) in &state.cg_characters {
        if ch.is_fading_out {
            continue;
        }
        let (_, decl_res_id, _, _, _) = resolve_sks_char_target(key, &vm.catalog.sks_characters);
        let res_id = if !ch.resource_id.trim().is_empty() {
            ch.resource_id.trim().to_string()
        } else {
            decl_res_id
        };
        let mut layers = vm.catalog.sks_assets.resolve_cg_layers(
            &res_id,
            ch.pose.as_deref(),
            ch.expression.as_deref(),
        );
        for l in &mut layers {
            l.fit_to_viewport = true;
        }
        let mut transform = ch
            .position_id
            .as_deref()
            .and_then(|pid| vm.catalog.sks_poses.get(pid))
            .map(|p| sks_pose_to_transform(p).0)
            .unwrap_or_else(TransformState::scene_default);
        let mut dummy_auto = false;
        apply_saki1_animation_properties(ch, &mut transform, &mut dummy_auto);
        let base_transform = transform.clone();

        objs.push(SceneObject {
            tag: key.clone(),
            alias: None,
            attributes: Vec::new(),
            layers,
            transform,
            base_transform: Some(base_transform),
            atl: None,
            zorder: next_zorder,
            is_scene_bg: true,
            parallax_depth: 0.22,
            previous_layers: None,
            local_dissolve_elapsed: 0.0,
            local_dissolve_duration: 0.0,
            hiding: false,
            auto_position: false,
            is_cg: true,
            sks_resource_id: Some(res_id),
            sks_pose: ch.pose.clone(),
            sks_expression: ch.expression.clone(),
            sks_pose_id: ch.position_id.clone(),
            pose_tween: None,
            opacity_tween: None,
            auto_lighting_mc: MatrixColor::default(),
        });
        next_zorder += 1;
    }

    // 3. 角色立绘
    for (key, ch) in &state.characters {
        if ch.is_fading_out {
            continue;
        }
        let (slot_tag, decl_res_id, def_pose_id, _, _) =
            resolve_sks_char_target(key, &vm.catalog.sks_characters);
        let res_id = if !ch.resource_id.trim().is_empty() {
            ch.resource_id.trim().to_string()
        } else {
            decl_res_id
        };
        if res_id.eq_ignore_ascii_case("narrator") {
            continue;
        }

        let layers = vm.catalog.sks_assets.resolve_character_layers(
            &res_id,
            ch.pose.as_deref(),
            ch.expression.as_deref(),
        );

        let pose_id = ch.position_id.as_deref().or(def_pose_id.as_deref());
        let (mut transform, mut auto_position) = if let Some(pid) = pose_id {
            if let Some(pdecl) = vm.catalog.sks_poses.get(pid) {
                sks_pose_to_transform(pdecl)
            } else if let Some(auto_p) = vm
                .catalog
                .sks_poses
                .get("auto_pose")
                .or_else(|| vm.catalog.sks_poses.get("pose"))
            {
                sks_pose_to_transform(auto_p)
            } else {
                let mut tf = TransformState::default();
                tf.viewport_height_scale = Some(0.0);
                (tf, true)
            }
        } else if let Some(auto_p) = vm
            .catalog
            .sks_poses
            .get("auto_pose")
            .or_else(|| vm.catalog.sks_poses.get("pose"))
        {
            sks_pose_to_transform(auto_p)
        } else {
            let mut tf = TransformState::default();
            tf.viewport_height_scale = Some(0.0);
            (tf, true)
        };

        apply_saki1_animation_properties(ch, &mut transform, &mut auto_position);
        let base_transform = transform.clone();

        objs.push(SceneObject {
            tag: slot_tag,
            alias: None,
            attributes: Vec::new(),
            layers,
            transform,
            base_transform: Some(base_transform),
            atl: None,
            zorder: next_zorder,
            is_scene_bg: false,
            parallax_depth: 0.65,
            previous_layers: None,
            local_dissolve_elapsed: 0.0,
            local_dissolve_duration: 0.0,
            hiding: false,
            auto_position,
            is_cg: false,
            sks_resource_id: Some(res_id),
            sks_pose: ch.pose.clone(),
            sks_expression: ch.expression.clone(),
            sks_pose_id: pose_id.map(str::to_string),
            pose_tween: None,
            opacity_tween: None,
            auto_lighting_mc: MatrixColor::default(),
        });
        next_zorder += 1;
    }

    // 4. 多角色自动站位重排并立即落定（读档不需要 0.5s 位移补间）
    relayout_auto_positions_for_canvas(&mut objs, scene.virtual_canvas_size);
    for obj in &mut objs {
        if let Some(tw) = obj.pose_tween.take() {
            obj.transform = tw.to.clone();
            obj.base_transform = Some(tw.to);
        }
        if let Some(tw) = obj.opacity_tween.take() {
            obj.transform.alpha = tw.to;
        }
    }

    scene.next_zorder = next_zorder;
    scene.layers.insert("master".into(), objs);
    scene.current_scene_lighting = migrated_bg_raw.as_deref().and_then(|name| {
        saki_scene::derive_scene_lighting_with_config(
            name,
            migrated_bg_path.as_deref(),
            scene.auto_lighting_config.as_ref(),
        )
    });
    if scene.uses_auto_lighting_matrix() {
        scene.refresh_auto_lighting_on_layer("master", &vm.catalog);
    }

    // 5. 场景滤镜（v20+）
    if let Some(ref filter) = state.scene_filter {
        if !filter.trim().is_empty() {
            scene.apply_sks_fx(filter);
        }
    }

    // 6. 脚本画布（v17+）
    if let Some(ref cid) = state.script_canvas_id {
        let trimmed = cid.trim();
        if !trimmed.is_empty() {
            let duration = state
                .script_canvas_duration_seconds
                .as_deref()
                .and_then(|s| s.trim().parse::<f32>().ok())
                .unwrap_or(0.0);
            scene.start_script_canvas(trimmed, duration, false, false);
        }
    }

    scene
}

fn apply_saki1_animation_properties(
    ch: &Saki1CharacterState,
    transform: &mut TransformState,
    auto_position: &mut bool,
) {
    let Some(ref props) = ch.animation_properties else {
        return;
    };
    for (k, &v) in props {
        if !v.is_finite() {
            continue;
        }
        match k.as_str() {
            "offsetX" | "xoffset" => {
                transform.xoffset = v as f32;
            }
            "offsetY" | "yoffset" => {
                transform.yoffset = v as f32;
            }
            "alpha" | "opacity" => {
                transform.alpha = (v as f32).clamp(0.0, 1.0);
            }
            "scale" | "zoom" => {
                if v > 0.0 {
                    transform.zoom = v as f32;
                }
            }
            "rotation" | "rotate" => {
                transform.rotate = v as f32;
            }
            "xcenter" => {
                transform.xpos = PosCoord::Fraction(v as f32);
                *auto_position = false;
            }
            "ycenter" => {
                transform.ypos = PosCoord::Fraction(v as f32);
            }
            _ => {}
        }
    }
}

fn resolve_saki1_music(
    vm: &GameVm,
    slot: &Saki1SaveSlot,
    target_pc: usize,
    target_file: &str,
) -> Option<String> {
    let state = &slot.snapshot.current_state;
    if state.has_music_state {
        return state
            .current_music_region
            .as_ref()
            .map(|r| r.music_file.trim())
            .filter(|s| !s.is_empty())
            .map(|music_file| {
                vm.catalog
                    .sks_assets
                    .find_audio("music", music_file)
                    .map(str::to_string)
                    .unwrap_or_else(|| vm.resolve_audio_spec("music", music_file))
            });
    }

    // v1–v19 未保存音乐区间：从 `target_pc` 在当前脚本文件范围内向前逆序回溯最近一次音乐控制指令
    let upper = target_pc.min(vm.ops.len().saturating_sub(1));
    for pc in (0..=upper).rev() {
        let FlatOp::Node { file, stmt, .. } = &vm.ops[pc] else {
            continue;
        };
        if !target_file.is_empty() && file != target_file {
            continue;
        }
        match stmt {
            Stmt::Play { channel, file, .. } if channel.eq_ignore_ascii_case("music") => {
                if let Expr::Str(raw) = file {
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() {
                        let resolved = vm
                            .catalog
                            .sks_assets
                            .find_audio("music", trimmed)
                            .map(str::to_string)
                            .unwrap_or_else(|| vm.resolve_audio_spec("music", trimmed));
                        return Some(resolved);
                    }
                }
            }
            Stmt::Stop { channel, .. } if channel.eq_ignore_ascii_case("music") => {
                return None;
            }
            _ => {}
        }
    }
    None
}

// ============================================================================
// 4. 自动迁移引擎：`GameVm` 方法
// ============================================================================

impl GameVm {
    /// 自动探测系统上与当前游戏匹配的 SakiEngine 一代存档目录，并将存档/设置/变量/流程图/已读状态只读迁移至二代。
    pub fn auto_migrate_saki1_saves(&mut self) -> Saki1MigrationReport {
        if !self.ui.is_sks_project
            && self.project_meta.legacy_saki1_names.is_empty()
            && self.project_meta.legacy_app_ids.is_empty()
        {
            return Saki1MigrationReport::default();
        }
        let identity = Saki1GameIdentity {
            project_names: self.project_meta.saki1_candidate_names(),
            app_ids: self.project_meta.legacy_app_ids.clone(),
        };
        let dirs = discover_saki1_save_dirs(&identity);
        self.migrate_saki1_saves_from_dirs(&dirs)
    }

    /// 从指定的一代存档目录列表执行只读自动迁移（默认实际写入）。
    pub fn migrate_saki1_saves_from_dirs(
        &mut self,
        dirs: &[DiscoveredSaki1SaveDir],
    ) -> Saki1MigrationReport {
        self.migrate_saki1_saves_from_dirs_with_options(dirs, false)
    }

    /// 从指定的一代存档目录列表执行迁移，支持 `dry_run = true` 仅预览不落盘。
    pub fn migrate_saki1_saves_from_dirs_with_options(
        &mut self,
        dirs: &[DiscoveredSaki1SaveDir],
        dry_run: bool,
    ) -> Saki1MigrationReport {
        let mut report = Saki1MigrationReport::default();
        if dirs.is_empty() {
            return report;
        }

        // 按优先级升序排列（0 = 最高优先级）
        let mut sorted_dirs: Vec<DiscoveredSaki1SaveDir> = dirs.to_vec();
        sorted_dirs.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.path.cmp(&b.path)));
        report.discovered_dirs = sorted_dirs.iter().map(|d| d.path.clone()).collect();

        let mut fingerprints = load_migration_fingerprints(&self.persistent.data);
        let mut fingerprints_changed = false;

        let scans: Vec<(u8, saki_legacy_save::Saki1DirScan)> = sorted_dirs
            .iter()
            .map(|d| (d.priority, scan_saki1_save_dir(&d.path)))
            .collect();

        // 零读取快速路径：仅基于文件元数据（路径/大小/纳秒修改时间/云端占位标记）计算源目录快照签名。
        // 若与上次成功迁移后持久化的签名完全一致，直接跳过全部 `fs::read()` 与反序列化，避免重复读数十 MB
        // 旧存档或触发 macOS iCloud Drive `SF_DATALESS` 云端占位文件同步下载阻塞。
        let scan_sig = compute_scans_metadata_signature(&scans);
        if fingerprints.get(SAKI1_SCAN_SIG_KEY).map(String::as_str) == Some(scan_sig.as_str()) {
            return report;
        }

        let mut had_transient_io_error = false;
        let mut skipped_dataless_files: usize = 0;

        // --------------------------------------------------------------------
        // Step 1: 解析与合并 `game_data.sakidata`（低优先级 -> 高优先级覆盖）
        // --------------------------------------------------------------------
        let mut parsed_game_datas: Vec<(u8, Vec<u8>, Saki1GameData)> = Vec::new();
        for (priority, scan) in &scans {
            let Some(ref gd_path) = scan.game_data else {
                continue;
            };
            if is_cloud_dataless_file(gd_path) {
                skipped_dataless_files += 1;
                continue;
            }
            match fs::read(gd_path) {
                Ok(bytes) => match parse_saki1_game_data(&bytes) {
                    Ok(gd) => parsed_game_datas.push((*priority, bytes, gd)),
                    Err(err) => report
                        .warnings
                        .push(format!("解析 {} 失败: {err}", gd_path.display())),
                },
                Err(err) => {
                    had_transient_io_error = true;
                    report
                        .warnings
                        .push(format!("读取 {} 失败: {err}", gd_path.display()));
                }
            }
        }

        let merged_game_data: Option<Saki1GameData> = if !parsed_game_datas.is_empty() {
            // 按 priority 降序（低优先级先写入，高优先级覆盖）
            let mut low_to_high: Vec<&(u8, Vec<u8>, Saki1GameData)> =
                parsed_game_datas.iter().collect();
            low_to_high.sort_by(|a, b| b.0.cmp(&a.0));

            let mut merged = low_to_high[0].2.clone();
            for (_, _, gd) in low_to_high.iter().skip(1) {
                merge_game_data_override(&mut merged, gd);
            }
            Some(merged)
        } else {
            None
        };

        let mut newly_unlocked_flowchart_ids: Vec<String> = Vec::new();
        if let Some(ref merged_gd) = merged_game_data {
            let gd_fp = combined_bytes_fingerprint(
                parsed_game_datas.iter().map(|(_, b, _)| b.as_slice()),
            );
            if fingerprints.get("gamedata") != Some(&gd_fp) {
                // 1a. 迁移全局变量（不覆盖二代已有键）
                let mut candidate_vars = BTreeMap::new();
                merge_saki1_game_data_vars(
                    merged_gd,
                    &mut candidate_vars,
                    &self.project_config.legacy_save.var_aliases,
                    false,
                );
                for (k, v) in candidate_vars {
                    if !self.persistent.data.contains_key(&k) {
                        if !dry_run {
                            self.persistent.data.insert(k, v);
                        }
                        report.migrated_vars += 1;
                    }
                }

                // 1b. 合并全部目录的 `story_flowchart` 解锁节点并集
                let mut seen_flow = HashSet::new();
                for (_, _, gd) in &parsed_game_datas {
                    let Some(raw_fc) = gd.string_vars.get("story_flowchart") else {
                        continue;
                    };
                    for node in parse_saki1_flowchart_json(raw_fc) {
                        if !node.is_unlocked {
                            continue;
                        }
                        let mapped = map_saki1_flowchart_node_id(
                            &self.flowchart_graph,
                            &node.id,
                            Some(&node.label),
                        );
                        if !mapped.is_empty()
                            && seen_flow.insert(mapped.clone())
                            && !self.ui.flowchart.unlocked_nodes.contains(&mapped)
                        {
                            newly_unlocked_flowchart_ids.push(mapped);
                        }
                    }
                }
                if !newly_unlocked_flowchart_ids.is_empty() {
                    report.migrated_flowchart_nodes += newly_unlocked_flowchart_ids.len();
                    if !dry_run {
                        for id in &newly_unlocked_flowchart_ids {
                            if !self.ui.flowchart.unlocked_nodes.contains(id) {
                                self.ui.flowchart.unlocked_nodes.push(id.clone());
                            }
                        }
                    }
                }

                // 1c. 设置迁移（仅在二代从未保存过设置时）
                if self.persistent.settings_saved.is_none() {
                    let highest_gd = &parsed_game_datas[0].2;
                    let migrated_settings =
                        map_saki1_settings_to_state(highest_gd, &self.ui.settings);
                    report.migrated_settings = true;
                    if !dry_run {
                        self.ui.settings = migrated_settings.clone();
                        self.persistent.settings_saved = Some(migrated_settings);
                        self.persistent.data.insert(
                            "script_language".into(),
                            Value::Str(self.ui.settings.script_language.clone()),
                        );
                        if !self
                            .has_persistent_with_aliases(crate::extended::KEY_MENU_DISPLAY_MODE)
                        {
                            self.persistent.data.insert(
                                crate::extended::KEY_MENU_DISPLAY_MODE.into(),
                                Value::Str(self.ui.settings.menu_display_mode.clone()),
                            );
                        }
                        let theme_key = self.main_menu_theme_key().to_string();
                        if !self.persistent.data.contains_key(&theme_key) {
                            self.persistent.data.insert(
                                theme_key,
                                Value::Str(if highest_gd.dark_mode {
                                    "dark".into()
                                } else {
                                    "light".into()
                                }),
                            );
                        }
                    }
                }

                fingerprints.insert("gamedata".into(), gd_fp);
                fingerprints_changed = true;
            }
        }

        // --------------------------------------------------------------------
        // Step 2: 合并与迁移手动存档槽位 `save_<N>.sakisav`（N >= 1）
        // --------------------------------------------------------------------
        let mut best_manual: BTreeMap<u32, (u8, Vec<u8>, Saki1SaveSlot)> = BTreeMap::new();
        for (priority, scan) in &scans {
            for (&flat_id, path) in &scan.manual_slots {
                if flat_id == 0 {
                    continue;
                }
                if is_cloud_dataless_file(path) {
                    skipped_dataless_files += 1;
                    continue;
                }
                match read_and_parse_saki1_file(path) {
                    Ok((bytes, slot)) => {
                        let should_replace = best_manual
                            .get(&flat_id)
                            .is_none_or(|(p, _, existing)| {
                                is_saki1_candidate_better(
                                    slot.save_time_ms,
                                    *priority,
                                    existing.save_time_ms,
                                    *p,
                                )
                            });
                        if should_replace {
                            best_manual.insert(flat_id, (*priority, bytes, slot));
                        }
                    }
                    Err(err) => report
                        .warnings
                        .push(format!("解析手动存档 {} 失败: {err}", path.display())),
                }
            }
        }

        for (flat_id, (_, bytes, slot)) in &best_manual {
            let page = (*flat_id as usize - 1) / save::SAKI1_SLOTS_PER_PAGE + 1;
            let idx = (*flat_id as usize - 1) % save::SAKI1_SLOTS_PER_PAGE + 1;
            let target_slot = format!("{page}-{idx}");
            let fp_key = format!("manual:{flat_id}");
            let fp_val = slot_fingerprint(bytes, slot.save_time_ms);

            if fingerprints.get(&fp_key) == Some(&fp_val) {
                continue;
            }
            if self.save_storage.exists(&format!("{target_slot}.save")) {
                report.skipped_existing_slots += 1;
                fingerprints.insert(fp_key, fp_val);
                fingerprints_changed = true;
                continue;
            }

            let snap = convert_saki1_save_to_snapshot(self, slot, merged_game_data.as_ref());
            if !dry_run {
                if let Err(err) = save::write_save_slot_with_epoch(
                    self.save_storage.as_ref(),
                    &target_slot,
                    &snap,
                    slot.screenshot_png.as_deref(),
                    Some(slot.save_time_ms),
                ) {
                    report.warnings.push(format!(
                        "写入迁移存档 {target_slot}.save 失败: {err}"
                    ));
                    continue;
                }
                if slot.is_locked {
                    self.persistent.locked_slots.insert(target_slot);
                }
            }
            report.migrated_manual_slots += 1;
            fingerprints.insert(fp_key, fp_val);
            fingerprints_changed = true;
        }

        // --------------------------------------------------------------------
        // Step 3: 快速存档（含无手动无快存时 `autosave_<1..18>` 续玩兜底）
        // --------------------------------------------------------------------
        let mut best_quick: Option<(u8, Vec<u8>, Saki1SaveSlot)> = None;
        for (priority, scan) in &scans {
            for (_, path) in &scan.quicksaves {
                if is_cloud_dataless_file(path) {
                    skipped_dataless_files += 1;
                    continue;
                }
                match read_and_parse_saki1_file(path) {
                    Ok((bytes, slot)) => {
                        let should_replace = best_quick.as_ref().is_none_or(|(p, _, existing)| {
                            is_saki1_candidate_better(
                                slot.save_time_ms,
                                *priority,
                                existing.save_time_ms,
                                *p,
                            )
                        });
                        if should_replace {
                            best_quick = Some((*priority, bytes, slot));
                        }
                    }
                    Err(err) => report
                        .warnings
                        .push(format!("解析快速存档 {} 失败: {err}", path.display())),
                }
            }
        }

        // 兜底：若没有任何手动存档、没有任何快存且二代 quick-1.save 不存在，从 autosave_1..=18 选最新迁入 quick-1
        if best_quick.is_none()
            && best_manual.is_empty()
            && !self.save_storage.exists("quick-1.save")
        {
            for (priority, scan) in &scans {
                for (idx, path) in &scan.autosaves {
                    if !(1..=18).contains(idx) {
                        continue;
                    }
                    if is_cloud_dataless_file(path) {
                        skipped_dataless_files += 1;
                        continue;
                    }
                    match read_and_parse_saki1_file(path) {
                        Ok((bytes, slot)) => {
                            let should_replace =
                                best_quick.as_ref().is_none_or(|(p, _, existing)| {
                                    is_saki1_candidate_better(
                                        slot.save_time_ms,
                                        *priority,
                                        existing.save_time_ms,
                                        *p,
                                    )
                                });
                            if should_replace {
                                best_quick = Some((*priority, bytes, slot));
                            }
                        }
                        Err(err) => report
                            .warnings
                            .push(format!("解析自动存档 {} 失败: {err}", path.display())),
                    }
                }
            }
        }

        if let Some((_, bytes, slot)) = best_quick {
            let fp_key = "quicksave".to_string();
            let fp_val = slot_fingerprint(&bytes, slot.save_time_ms);
            if fingerprints.get(&fp_key) != Some(&fp_val) {
                if self.save_storage.exists("quick-1.save") {
                    report.skipped_existing_slots += 1;
                    fingerprints.insert(fp_key, fp_val);
                    fingerprints_changed = true;
                } else {
                    let snap =
                        convert_saki1_save_to_snapshot(self, &slot, merged_game_data.as_ref());
                    let write_ok = if dry_run {
                        true
                    } else {
                        match save::write_save_slot_with_epoch(
                            self.save_storage.as_ref(),
                            "quick-1",
                            &snap,
                            slot.screenshot_png.as_deref(),
                            Some(slot.save_time_ms),
                        ) {
                            Ok(()) => true,
                            Err(err) => {
                                report
                                    .warnings
                                    .push(format!("写入迁移快速存档 quick-1.save 失败: {err}"));
                                false
                            }
                        }
                    };
                    if write_ok {
                        report.migrated_quicksave = true;
                        fingerprints.insert(fp_key, fp_val);
                        fingerprints_changed = true;
                    }
                }
            }
        }

        // --------------------------------------------------------------------
        // Step 4: 流程图自动存档（磁盘 `auto_story_*.sakisav` + `game_data` 内嵌 Base64）
        // --------------------------------------------------------------------
        let mut best_story: BTreeMap<String, (u8, Vec<u8>, Saki1SaveSlot)> = BTreeMap::new();
        for (priority, scan) in &scans {
            for (legacy_id, path) in &scan.story_autosaves {
                if is_cloud_dataless_file(path) {
                    skipped_dataless_files += 1;
                    continue;
                }
                match read_and_parse_saki1_file(path) {
                    Ok((bytes, slot)) => {
                        let should_replace = best_story
                            .get(legacy_id)
                            .is_none_or(|(p, _, existing)| {
                                is_saki1_candidate_better(
                                    slot.save_time_ms,
                                    *priority,
                                    existing.save_time_ms,
                                    *p,
                                )
                            });
                        if should_replace {
                            best_story.insert(legacy_id.clone(), (*priority, bytes, slot));
                        }
                    }
                    Err(err) => report.warnings.push(format!(
                        "解析流程图自动存档 {} 失败: {err}",
                        path.display()
                    )),
                }
            }
        }

        // 兼容早期版本将 `auto_story_*` 以 Base64 存于 `game_data.string_vars` 的格式
        for (priority, _, gd) in &parsed_game_datas {
            for (k, b64) in &gd.string_vars {
                let Some(legacy_id) = k.strip_prefix("autosave_auto_story_") else {
                    continue;
                };
                if legacy_id.is_empty() {
                    continue;
                }
                let Some(bytes) = decode_base64_loose(b64) else {
                    report.warnings.push(format!(
                        "解码 game_data 内嵌流程图自动存档 {k} Base64 失败"
                    ));
                    continue;
                };
                match parse_saki1_save(&bytes) {
                    Ok(slot) => {
                        let should_replace = best_story
                            .get(legacy_id)
                            .is_none_or(|(p, _, existing)| {
                                is_saki1_candidate_better(
                                    slot.save_time_ms,
                                    *priority,
                                    existing.save_time_ms,
                                    *p,
                                )
                            });
                        if should_replace {
                            best_story.insert(legacy_id.to_string(), (*priority, bytes, slot));
                        }
                    }
                    Err(err) => report.warnings.push(format!(
                        "解析 game_data 内嵌流程图自动存档 {k} 失败: {err}"
                    )),
                }
            }
        }

        // 按目标流程图节点 `target_node_id` 合并优选，防止同一节点的旧 legacy_id 因字典序靠前覆盖新存档
        struct StoryAutosaveGroup {
            priority: u8,
            slot: Saki1SaveSlot,
            snapshot: SaveSnapshot,
            sources: Vec<(String, String)>,
        }

        let mut grouped_story: BTreeMap<String, StoryAutosaveGroup> = BTreeMap::new();
        for (legacy_id, (priority, bytes, slot)) in best_story {
            let fp_key = format!("story:{legacy_id}");
            let fp_val = slot_fingerprint(&bytes, slot.save_time_ms);
            let snap = convert_saki1_save_to_snapshot(self, &slot, merged_game_data.as_ref());
            let target_node_id = resolve_story_autosave_target_node(self, &legacy_id, &snap);

            match grouped_story.get_mut(&target_node_id) {
                Some(group) => {
                    if is_saki1_candidate_better(
                        slot.save_time_ms,
                        priority,
                        group.slot.save_time_ms,
                        group.priority,
                    ) {
                        group.priority = priority;
                        group.slot = slot;
                        group.snapshot = snap;
                    }
                    group.sources.push((fp_key, fp_val));
                }
                None => {
                    grouped_story.insert(
                        target_node_id,
                        StoryAutosaveGroup {
                            priority,
                            slot,
                            snapshot: snap,
                            sources: vec![(fp_key, fp_val)],
                        },
                    );
                }
            }
        }

        for (target_node_id, group) in &grouped_story {
            if group
                .sources
                .iter()
                .all(|(k, v)| fingerprints.get(k) == Some(v))
            {
                continue;
            }

            let target_slot = format!("auto_story_{target_node_id}");
            if self.save_storage.exists(&format!("{target_slot}.save")) {
                report.skipped_existing_slots += 1;
                for (k, v) in &group.sources {
                    fingerprints.insert(k.clone(), v.clone());
                }
                fingerprints_changed = true;
                continue;
            }

            if !dry_run {
                if let Err(err) = save::write_save_slot_with_epoch(
                    self.save_storage.as_ref(),
                    &target_slot,
                    &group.snapshot,
                    group.slot.screenshot_png.as_deref(),
                    Some(group.slot.save_time_ms),
                ) {
                    report.warnings.push(format!(
                        "写入流程图自动存档 {target_slot}.save 失败: {err}"
                    ));
                    continue;
                }
                if !self.ui.flowchart.unlocked_nodes.contains(target_node_id) {
                    self.ui.flowchart.unlocked_nodes.push(target_node_id.clone());
                    report.migrated_flowchart_nodes += 1;
                }
            } else if !self.ui.flowchart.unlocked_nodes.contains(target_node_id)
                && !newly_unlocked_flowchart_ids.contains(target_node_id)
            {
                newly_unlocked_flowchart_ids.push(target_node_id.clone());
                report.migrated_flowchart_nodes += 1;
            }

            report.migrated_story_autosaves += 1;
            for (k, v) in &group.sources {
                fingerprints.insert(k.clone(), v.clone());
            }
            fingerprints_changed = true;
        }

        // --------------------------------------------------------------------
        // Step 5: 合并与迁移 `saki.sakiread` 稳定已读哈希
        // --------------------------------------------------------------------
        let mut read_raw_chunks: Vec<Vec<u8>> = Vec::new();
        let mut all_stable_hashes: HashSet<i64> = HashSet::new();
        for (_, scan) in &scans {
            let Some(ref read_path) = scan.read_state else {
                continue;
            };
            if is_cloud_dataless_file(read_path) {
                skipped_dataless_files += 1;
                continue;
            }
            match fs::read(read_path) {
                Ok(bytes) => match parse_saki1_read_state(&bytes) {
                    Ok(rs) => {
                        all_stable_hashes.extend(rs.stable_hashes);
                        read_raw_chunks.push(bytes);
                    }
                    Err(err) => report
                        .warnings
                        .push(format!("解析 {} 失败: {err}", read_path.display())),
                },
                Err(err) => {
                    had_transient_io_error = true;
                    report
                        .warnings
                        .push(format!("读取 {} 失败: {err}", read_path.display()));
                }
            }
        }

        if !all_stable_hashes.is_empty() {
            let rs_fp =
                combined_bytes_fingerprint(read_raw_chunks.iter().map(|b| b.as_slice()));
            if fingerprints.get("readstate") != Some(&rs_fp) {
                let matched_nodes = match_read_nodes_from_saki1_hashes(self, &all_stable_hashes);
                for node_id in matched_nodes {
                    if !self.persistent.read_nodes.contains(&node_id) {
                        if !dry_run {
                            self.persistent.read_nodes.insert(node_id);
                        }
                        report.migrated_read_nodes += 1;
                    }
                }
                fingerprints.insert("readstate".into(), rs_fp);
                fingerprints_changed = true;
            }
        }

        if skipped_dataless_files > 0 {
            report.warnings.push(format!(
                "已跳过 {skipped_dataless_files} 个尚未下载到本地的 iCloud 云端占位旧存档文件（避免启动阻塞；在 Finder 下载后再次启动将自动补迁）"
            ));
        }

        if !had_transient_io_error
            && fingerprints.get(SAKI1_SCAN_SIG_KEY).map(String::as_str) != Some(scan_sig.as_str())
        {
            fingerprints.insert(SAKI1_SCAN_SIG_KEY.into(), scan_sig);
            fingerprints_changed = true;
        }

        // --------------------------------------------------------------------
        // Step 6: 落盘持久化并刷新 VM 视图状态
        // --------------------------------------------------------------------
        if !dry_run && (report.has_any_changes() || fingerprints_changed) {
            store_migration_fingerprints(&mut self.persistent.data, &fingerprints);
            if report.migrated_settings {
                self.restore_persisted_settings();
                self.sync_audio_volumes();
                self.sync_unlock_and_theme_state();
            }
            if report.migrated_settings || report.migrated_vars > 0 {
                self.init_extended_module();
            }
            self.persist_flowchart_unlocked_nodes();
            self.flush_persistent();
            self.sync_flowchart_unlocks();
            self.save_slot_cache.clear();
            self.refresh_save_slots_for_current_screen();
            self.refresh_has_continue_save();
        }

        report
    }
}

// ============================================================================
// 5. 内部辅助函数（流程图映射 / 设置映射 / 已读哈希匹配 / 指纹 / Base64）
// ============================================================================

fn read_and_parse_saki1_file(path: &std::path::Path) -> Result<(Vec<u8>, Saki1SaveSlot), String> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let slot = parse_saki1_save(&bytes).map_err(|e| e.to_string())?;
    Ok((bytes, slot))
}

fn push_file_meta_sig(out: &mut Vec<String>, priority: u8, kind: &str, path: &std::path::Path) {
    let dataless = u8::from(is_cloud_dataless_file(path));
    let (len, mtime_nanos) = match fs::symlink_metadata(path) {
        Ok(meta) => {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (meta.len(), mtime)
        }
        Err(_) => (0, 0),
    };
    out.push(format!(
        "{priority}|{kind}|{}|{len}|{mtime_nanos}|{dataless}",
        path.to_string_lossy()
    ));
}

fn compute_scans_metadata_signature(scans: &[(u8, saki_legacy_save::Saki1DirScan)]) -> String {
    let mut entries: Vec<String> = Vec::new();
    for (priority, scan) in scans {
        if let Some(ref p) = scan.game_data {
            push_file_meta_sig(&mut entries, *priority, "gd", p);
        }
        if let Some(ref p) = scan.read_state {
            push_file_meta_sig(&mut entries, *priority, "rs", p);
        }
        for (id, p) in &scan.manual_slots {
            push_file_meta_sig(&mut entries, *priority, &format!("m:{id}"), p);
        }
        for (ns, p) in &scan.quicksaves {
            let tag = ns.as_deref().unwrap_or("");
            push_file_meta_sig(&mut entries, *priority, &format!("q:{tag}"), p);
        }
        for (idx, p) in &scan.autosaves {
            push_file_meta_sig(&mut entries, *priority, &format!("a:{idx}"), p);
        }
        for (id, p) in &scan.story_autosaves {
            push_file_meta_sig(&mut entries, *priority, &format!("s:{id}"), p);
        }
    }
    entries.sort();
    let joined = entries.join("\n");
    format!(
        "v1:{}:{:016x}",
        joined.len(),
        save::fnv1a_64(joined.as_bytes())
    )
}

fn is_saki1_candidate_better(
    new_time_ms: i64,
    new_priority: u8,
    old_time_ms: i64,
    old_priority: u8,
) -> bool {
    new_time_ms > old_time_ms || (new_time_ms == old_time_ms && new_priority < old_priority)
}

fn slot_fingerprint(bytes: &[u8], save_time_ms: i64) -> String {
    format!(
        "v1:{}:{}:{:016x}",
        bytes.len(),
        save_time_ms,
        save::fnv1a_64(bytes)
    )
}

fn combined_bytes_fingerprint<'a>(chunks: impl Iterator<Item = &'a [u8]>) -> String {
    let mut parts: Vec<String> = chunks
        .map(|b| format!("{}:{:016x}", b.len(), save::fnv1a_64(b)))
        .collect();
    parts.sort();
    format!("v1:{}", parts.join(","))
}

fn load_migration_fingerprints(data: &BTreeMap<String, Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(Value::Dict(map)) = data.get(SAKI1_MIGRATED_SOURCES_KEY) {
        for (k, v) in map {
            if let Value::Str(s) = v {
                out.insert(k.clone(), s.clone());
            }
        }
    }
    out
}

fn store_migration_fingerprints(
    data: &mut BTreeMap<String, Value>,
    fps: &BTreeMap<String, String>,
) {
    let dict: BTreeMap<String, Value> = fps
        .iter()
        .map(|(k, v)| (k.clone(), Value::Str(v.clone())))
        .collect();
    data.insert(SAKI1_MIGRATED_SOURCES_KEY.into(), Value::Dict(dict));
}

fn is_engine_internal_var(key: &str) -> bool {
    key.starts_with("sakiengine.")
        || key == "story_flowchart"
        || key.starts_with("autosave_auto_story_")
        || key == SAKI1_MIGRATED_SOURCES_KEY
        || key == "flowchart_unlocked_nodes"
}

fn merge_game_data_override(dst: &mut Saki1GameData, src: &Saki1GameData) {
    dst.version = src.version;
    dst.dialog_opacity = src.dialog_opacity;
    dst.is_fullscreen = src.is_fullscreen;
    dst.dark_mode = src.dark_mode;
    dst.typewriter_chars_per_second = src.typewriter_chars_per_second;
    dst.skip_punctuation_delay = src.skip_punctuation_delay;
    dst.speaker_animation = src.speaker_animation;
    dst.auto_hide_quick_menu = src.auto_hide_quick_menu;
    dst.mouse_parallax_enabled = src.mouse_parallax_enabled;
    dst.menu_display_mode = src.menu_display_mode.clone();
    dst.fast_forward_mode = src.fast_forward_mode.clone();
    dst.dialogue_font_family = src.dialogue_font_family.clone();
    dst.mouse_rollback_behavior = src.mouse_rollback_behavior.clone();
    dst.is_music_enabled = src.is_music_enabled;
    dst.is_sound_enabled = src.is_sound_enabled;
    dst.music_volume = src.music_volume;
    dst.sound_volume = src.sound_volume;
    dst.voice_volume = src.voice_volume;
    for (k, &v) in &src.bool_vars {
        dst.bool_vars.insert(k.clone(), v);
    }
    for (k, &v) in &src.int_vars {
        dst.int_vars.insert(k.clone(), v);
    }
    for (k, &v) in &src.double_vars {
        dst.double_vars.insert(k.clone(), v);
    }
    for (k, v) in &src.string_vars {
        dst.string_vars.insert(k.clone(), v.clone());
    }
}

fn merge_saki1_game_data_vars(
    gd: &Saki1GameData,
    out: &mut BTreeMap<String, Value>,
    var_aliases: &BTreeMap<String, String>,
    overwrite: bool,
) {
    let mut insert = |k: &str, v: Value| {
        if is_engine_internal_var(k) {
            return;
        }
        if overwrite || !out.contains_key(k) {
            out.insert(k.to_string(), v);
        }
    };
    for (k, &v) in &gd.bool_vars {
        insert(k, Value::Bool(v));
    }
    for (k, &v) in &gd.int_vars {
        insert(k, Value::Int(v as i64));
    }
    for (k, &v) in &gd.double_vars {
        insert(k, Value::Float(v));
    }
    for (k, v) in &gd.string_vars {
        insert(k, Value::Str(v.clone()));
    }
    for (legacy_key, target_key) in var_aliases {
        if target_key.trim().is_empty() {
            continue;
        }
        let val = gd
            .bool_vars
            .get(legacy_key)
            .map(|&v| Value::Bool(v))
            .or_else(|| gd.int_vars.get(legacy_key).map(|&v| Value::Int(v as i64)))
            .or_else(|| gd.double_vars.get(legacy_key).map(|&v| Value::Float(v)))
            .or_else(|| gd.string_vars.get(legacy_key).map(|v| Value::Str(v.clone())));
        if let Some(v) = val {
            if overwrite || !out.contains_key(target_key) {
                out.insert(target_key.clone(), v);
            }
        }
    }
}

fn map_saki1_flowchart_node_id(
    graph: &FlowchartGraph,
    legacy_id: &str,
    legacy_label: Option<&str>,
) -> String {
    let id = legacy_id.trim();
    if id.is_empty() {
        return String::new();
    }

    // 1. 静态章节名转换：`chapter_0 -> prologue`、`chapter_N -> chapter{N}`、`chapter_end_*`
    let static_mapped = if id == "chapter_0" {
        Some("prologue".to_string())
    } else if let Some(rest) = id.strip_prefix("chapter_end_") {
        if rest == "0" {
            Some("chapter_end_prologue".to_string())
        } else if let Ok(n) = rest.parse::<usize>() {
            Some(format!("chapter_end_chapter{n}"))
        } else {
            Some(id.to_string())
        }
    } else if let Some(rest) = id.strip_prefix("chapter_") {
        if let Ok(n) = rest.parse::<usize>() {
            Some(if n == 0 {
                "prologue".to_string()
            } else {
                format!("chapter{n}")
            })
        } else {
            None
        }
    } else {
        None
    };

    if let Some(ref cand) = static_mapped {
        if graph.find_node(cand).is_some() {
            return cand.clone();
        }
    }
    if graph.find_node(id).is_some() {
        return id.to_string();
    }
    if let Some(lbl) = legacy_label.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(node) = graph.find_node_by_target_label(lbl) {
            return node.id.clone();
        }
    }
    static_mapped.unwrap_or_else(|| id.to_string())
}

fn resolve_story_autosave_target_node(
    vm: &GameVm,
    legacy_id: &str,
    snap: &SaveSnapshot,
) -> String {
    let static_id = map_saki1_flowchart_node_id(&vm.flowchart_graph, legacy_id, None);
    if vm.flowchart_graph.find_node(&static_id).is_some() {
        return static_id;
    }
    if let Some(node_id) = vm.flowchart_graph.node_for_pc(snap.stmt_index) {
        return node_id.to_string();
    }
    if let Some(lbl) = vm.label_for_pc(snap.stmt_index) {
        if let Some(node) = vm.flowchart_graph.find_node_by_target_label(&lbl) {
            if matches!(
                node.kind,
                FlowchartNodeKind::Chapter | FlowchartNodeKind::Branch | FlowchartNodeKind::Ending
            ) {
                return node.id.clone();
            }
        }
    }
    static_id
}

fn map_saki1_language_tag(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "zh-hans" | "zh_hans" | "zh-cn" | "zh_cn" | "chs" | "zhs" | "zh" => Some("zhs"),
        "zh-hant" | "zh_hant" | "zh-tw" | "zh_tw" | "zh-hk" | "cht" | "zhc" => Some("zhc"),
        "ja" | "ja-jp" | "ja_jp" | "jp" => Some("jp"),
        "en" | "en-us" | "en_us" | "en-gb" => Some("en"),
        "ko" | "ko-kr" | "ko_kr" | "kr" => Some("ko"),
        other => normalize_language_tag(other),
    }
}

fn map_saki1_settings_to_state(gd: &Saki1GameData, base: &SettingsState) -> SettingsState {
    let mut s = base.clone();

    if gd.dialog_opacity.is_finite() && gd.dialog_opacity > 0.0 {
        s.dialog_opacity = (gd.dialog_opacity as f32).clamp(0.3, 1.0);
    }
    s.fullscreen = gd.is_fullscreen;
    if gd.typewriter_chars_per_second.is_finite() && gd.typewriter_chars_per_second >= 0.0 {
        s.text_cps = (gd.typewriter_chars_per_second as f32).clamp(0.0, 200.0);
    }
    s.punctuation_pause = !gd.skip_punctuation_delay;
    s.speaker_animation = gd.speaker_animation;
    s.auto_hide_quick_menu = gd.auto_hide_quick_menu;
    s.mouse_parallax = gd.mouse_parallax_enabled;

    let menu_mode = gd.menu_display_mode.trim().to_ascii_lowercase();
    if !menu_mode.is_empty() {
        s.menu_display_mode = if menu_mode == "windowed" {
            "windowed".into()
        } else {
            "fullscreen".into()
        };
    }

    let ff_mode = gd.fast_forward_mode.trim().to_ascii_lowercase();
    if !ff_mode.is_empty() {
        let is_force = ff_mode == "force" || ff_mode == "all";
        s.fast_forward_mode = if is_force {
            "force".into()
        } else {
            "read".into()
        };
        s.skip_unseen = is_force;
    }

    let font_lower = gd.dialogue_font_family.trim().to_ascii_lowercase();
    if !font_lower.is_empty() {
        s.dialogue_font = if font_lower.contains("chill")
            || font_lower.contains("jinshu")
            || font_lower.contains("song")
        {
            "chill_jinshu".into()
        } else {
            "source_han_sans".into()
        };
    }

    let wheel_lower = gd.mouse_rollback_behavior.trim().to_ascii_lowercase();
    if !wheel_lower.is_empty() {
        s.mouse_wheel_mode = if wheel_lower == "history" {
            "history".into()
        } else {
            // `rewind` / `rollback` -> `"rollback"`
            "rollback".into()
        };
    }

    s.music_enabled = gd.is_music_enabled;
    if gd.music_volume.is_finite() {
        s.music_volume = (gd.music_volume as f32).clamp(0.0, 1.0);
    }
    if gd.sound_volume.is_finite() {
        s.sound_volume = if gd.is_sound_enabled {
            (gd.sound_volume as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
    }
    if gd.voice_volume.is_finite() {
        s.voice_volume = (gd.voice_volume as f32).clamp(0.0, 1.0);
    }

    // 语言设置（检查常见 Saki1 存储键）
    for key in [
        "sakiengine.language",
        "sakiengine.selected_language",
        "sakiengine.script_language",
        "selected_language",
        "script_language",
        "language",
    ] {
        if let Some(raw_lang) = gd.string_vars.get(key) {
            if let Some(mapped) = map_saki1_language_tag(raw_lang) {
                s.script_language = mapped.to_string();
                break;
            }
        }
    }

    // 窗口宽高比
    for key in [
        "sakiengine.aspect_ratio",
        "sakiengine.window_aspect_ratio",
        "window_aspect_ratio",
        "aspect_ratio",
    ] {
        if let Some(raw_ratio) = gd.string_vars.get(key) {
            s.aspect_ratio = match raw_ratio.trim() {
                "16:10" | "16_10" => "16:10".into(),
                "5:4" | "5_4" => "5:4".into(),
                _ => "16:9".into(),
            };
            break;
        }
    }

    // FPS 开关
    for key in ["sakiengine.show_fps", "sakiengine.fps_enabled", "show_fps"] {
        if let Some(&v) = gd.bool_vars.get(key) {
            s.show_fps = v;
            break;
        }
    }

    // 文件日志开关
    for key in [
        "sakiengine.file_logging",
        "sakiengine.enable_file_logging",
        "file_logging",
    ] {
        if let Some(&v) = gd.bool_vars.get(key) {
            s.file_logging = v;
            break;
        }
    }

    s
}

fn match_read_nodes_from_saki1_hashes(vm: &GameVm, stable_hashes: &HashSet<i64>) -> Vec<String> {
    let default_lang = &vm.ui.settings.default_script_language;
    let mut matched = Vec::new();

    for op in &vm.ops {
        let FlatOp::Node { node_id, stmt, .. } = op else {
            continue;
        };
        let (raw_speaker, raw_text) = match stmt {
            Stmt::SksSay(s) => (s.character.as_deref(), s.dialogue.as_str()),
            Stmt::Say { who, what, .. } => (who.as_deref(), what.as_str()),
            _ => continue,
        };

        // 收集说话人候选（None + 角色 ID + 显示名及多语言展开）
        let mut speaker_candidates: Vec<Option<String>> = vec![None];
        if let Some(sp) = raw_speaker.map(str::trim).filter(|s| !s.is_empty()) {
            push_opt_unique(&mut speaker_candidates, Some(sp.to_string()));
            if let Some(def) = vm.characters.get(sp) {
                if !def.display_name.trim().is_empty() {
                    push_opt_unique(&mut speaker_candidates, Some(def.display_name.clone()));
                }
            }
            if let Some(decl) = vm.catalog.sks_characters.get(sp) {
                push_opt_unique(&mut speaker_candidates, Some(decl.resource_id.clone()));
                push_opt_unique(&mut speaker_candidates, Some(decl.display_name.clone()));
                for &lang in ALL_LANGS {
                    let loc = resolve_localized_text(&decl.display_name, lang, default_lang);
                    let clean = clean_rich_text(&loc);
                    if !clean.trim().is_empty() {
                        push_opt_unique(&mut speaker_candidates, Some(clean));
                    }
                }
            }
        }

        // 收集对白文本候选（原文、清理富文本后、以及各语言展开版本）
        let mut text_candidates: Vec<String> = Vec::new();
        push_str_unique(&mut text_candidates, raw_text);
        push_str_unique(&mut text_candidates, &clean_rich_text(raw_text));
        for &lang in ALL_LANGS {
            let loc = resolve_localized_text(raw_text, lang, default_lang);
            push_str_unique(&mut text_candidates, &loc);
            push_str_unique(&mut text_candidates, &clean_rich_text(&loc));
        }

        'probe: for sp in &speaker_candidates {
            for tx in &text_candidates {
                let h = saki1_content_read_hash(sp.as_deref(), tx);
                if stable_hashes.contains(&h) {
                    matched.push(node_id.clone());
                    break 'probe;
                }
            }
        }
    }

    matched
}

fn push_opt_unique(out: &mut Vec<Option<String>>, val: Option<String>) {
    if !out.contains(&val) {
        out.push(val);
    }
}

fn push_str_unique(out: &mut Vec<String>, raw: &str) {
    if raw.is_empty() {
        return;
    }
    if !out.iter().any(|existing| existing == raw) {
        out.push(raw.to_string());
    }
}

fn script_file_matches(op_file: &str, target: &str) -> bool {
    let a = script_stem_lower(op_file);
    let b = script_stem_lower(target);
    !a.is_empty() && !b.is_empty() && a == b
}

fn script_stem_lower(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    let base = trimmed.rsplit('/').next().unwrap_or(&trimmed);
    let lower = base.to_ascii_lowercase();
    lower
        .strip_suffix(".sks")
        .or_else(|| lower.strip_suffix(".rpy"))
        .unwrap_or(&lower)
        .to_string()
}

fn clean_saki1_display_text(raw: &str) -> String {
    strip_renpy_text_tags(&clean_rich_text(raw)).trim().to_string()
}

fn normalize_dialogue_for_match(raw: &str) -> String {
    let cleaned = clean_saki1_display_text(raw);
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn text_variants(raw: &str, default_lang: &str) -> Vec<String> {
    let mut out = Vec::new();
    let base = normalize_dialogue_for_match(raw);
    if !base.is_empty() {
        out.push(base);
    }
    for &lang in ALL_LANGS {
        let loc = resolve_localized_text(raw, lang, default_lang);
        let norm = normalize_dialogue_for_match(&loc);
        if !norm.is_empty() && !out.contains(&norm) {
            out.push(norm);
        }
    }
    out
}

fn stmt_say_variants(stmt: &Stmt, default_lang: &str) -> Vec<String> {
    match stmt {
        Stmt::SksSay(s) => text_variants(&s.dialogue, default_lang),
        Stmt::Say { what, .. } => text_variants(what, default_lang),
        _ => Vec::new(),
    }
}

fn say_variants_at_pc(vm: &GameVm, pc: usize) -> Vec<String> {
    match vm.ops.get(pc) {
        Some(FlatOp::Node { stmt, .. }) => {
            stmt_say_variants(stmt, &vm.ui.settings.default_script_language)
        }
        _ => Vec::new(),
    }
}

fn current_dialogue_text(slot: &Saki1SaveSlot) -> Option<String> {
    let state = &slot.snapshot.current_state;
    if let Some(ref d) = state.dialogue {
        if !d.trim().is_empty() {
            return Some(d.clone());
        }
    }
    let is_nvl = slot.snapshot.is_nvl_mode
        || slot.snapshot.is_nvl_movie_mode
        || slot.snapshot.is_nvln_mode
        || state.is_nvl_mode
        || state.is_nvl_movie_mode
        || state.is_nvln_mode;
    if is_nvl {
        if let Some(last) = slot
            .snapshot
            .nvl_dialogues
            .last()
            .or_else(|| state.nvl_dialogues.last())
        {
            if !last.dialogue.trim().is_empty() {
                return Some(last.dialogue.clone());
            }
        }
    }
    if let Some(last) = slot.snapshot.dialogue_history.last() {
        if !last.dialogue.trim().is_empty() {
            return Some(last.dialogue.clone());
        }
    }
    None
}

/// 轻量零依赖宽容 Base64 解码器（忽略空白字符，兼容标准与 URL-safe 字母表及缺失 `=` 填充）。
fn decode_base64_loose(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Cursor;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use saki_assets::{MemoryAssetStore, MemorySaveStorage, SaveStorage};
    use saki_audio::AudioEngine;
    use saki_legacy_save::{
        Saki1CharacterState, Saki1GameState, Saki1HistoryEntry, Saki1MusicRegion, Saki1NvlDialogue,
        Saki1Snapshot,
    };
    use saki_scene::SceneFilterKind;
    use zip::ZipArchive;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    struct BinWriter {
        buf: Vec<u8>,
    }

    impl BinWriter {
        fn new() -> Self {
            Self { buf: Vec::new() }
        }
        fn push_raw(&mut self, b: &[u8]) {
            self.buf.extend_from_slice(b);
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
            let raw: Vec<u8> = s.encode_utf16().map(|cu| (cu & 0xff) as u8).collect();
            self.push_i32(raw.len() as i32);
            self.buf.extend_from_slice(&raw);
        }
    }

    fn write_char(w: &mut BinWriter, version: i32, c: &Saki1CharacterState) {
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

    fn write_nvl(w: &mut BinWriter, version: i32, d: &Saki1NvlDialogue) {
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

    fn write_game_state(w: &mut BinWriter, version: i32, s: &Saki1GameState) {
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
            w.push_str(s.script_canvas_duration_seconds.as_deref().unwrap_or(""));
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
                Some(r) => {
                    w.push_opt_str(Some(&r.music_file));
                    w.push_i32(r.start_script_index);
                    let end_s = r.end_script_index.map(|n| n.to_string());
                    w.push_opt_str(end_s.as_deref());
                }
                None => w.push_opt_str(None),
            }
            w.push_opt_str(s.scene_filter.as_deref());
        }
    }

    fn write_empty_inline_snapshot(w: &mut BinWriter, version: i32) {
        let empty_state = empty_game_state();
        w.push_i32(0);
        write_game_state(w, version, &empty_state);
        w.push_i32(0); // history len
        w.push_bool(false); // is_nvl_mode
        w.push_bool(false); // is_nvl_movie_mode
        if version >= 5 {
            w.push_bool(false);
        }
        if version >= 6 {
            w.push_bool(false);
        }
        w.push_i32(0); // nvl len
        if version >= 16 {
            w.push_i32(0); // active_looping_sounds len
        }
    }

    fn encode_saki1_save(slot: &Saki1SaveSlot) -> Vec<u8> {
        let mut w = BinWriter::new();
        w.push_raw(b"SAKI");
        w.push_i32(slot.version);
        if slot.version == 1 {
            w.push_i32(slot.id as i32);
        } else {
            w.push_i64(slot.id);
        }
        w.push_i64(slot.save_time_ms);
        w.push_str(&slot.current_script);
        w.push_opt_str(slot.dialogue_preview.as_deref());
        w.push_opt_bytes(slot.screenshot_png.as_deref());
        w.push_bool(slot.is_locked);

        let snap = &slot.snapshot;
        w.push_i32(snap.script_index);
        write_game_state(&mut w, slot.version, &snap.current_state);
        w.push_i32(snap.dialogue_history.len() as i32);
        for h in &snap.dialogue_history {
            w.push_opt_str(h.speaker.as_deref());
            w.push_str(&h.dialogue);
            if slot.version >= 12 {
                w.push_opt_str(h.dialogue_tag.as_deref());
            }
            w.push_i64(h.timestamp_ms);
            w.push_i32(h.script_index);
            if slot.version >= 13 {
                w.push_opt_str(h.source_script_file.as_deref());
                let line_s = h.source_line.map(|l| l.to_string());
                w.push_opt_str(line_s.as_deref());
            }
            write_empty_inline_snapshot(&mut w, slot.version);
        }
        w.push_bool(snap.is_nvl_mode);
        w.push_bool(snap.is_nvl_movie_mode);
        if slot.version >= 5 {
            w.push_bool(snap.is_nvln_mode);
        }
        if slot.version >= 6 {
            w.push_bool(snap.is_nvl_overlay_visible);
        }
        w.push_i32(snap.nvl_dialogues.len() as i32);
        for d in &snap.nvl_dialogues {
            write_nvl(&mut w, slot.version, d);
        }
        if slot.version >= 16 {
            let sounds = snap.active_looping_sounds.as_deref().unwrap_or(&[]);
            w.push_i32(sounds.len() as i32);
            for s in sounds {
                w.push_str(s);
            }
        }
        w.buf
    }

    fn encode_saki1_game_data(gd: &Saki1GameData) -> Vec<u8> {
        let mut w = BinWriter::new();
        w.push_i32(gd.version);
        w.push_f64(gd.dialog_opacity);
        w.push_bool(gd.is_fullscreen);
        w.push_bool(gd.dark_mode);
        w.push_f64(gd.typewriter_chars_per_second);
        w.push_bool(gd.skip_punctuation_delay);
        w.push_bool(gd.speaker_animation);
        w.push_bool(gd.auto_hide_quick_menu);
        if gd.version >= 3 {
            w.push_bool(gd.mouse_parallax_enabled);
        }
        w.push_latin1(&gd.menu_display_mode);
        w.push_latin1(&gd.fast_forward_mode);
        w.push_latin1(&gd.dialogue_font_family);
        if gd.version >= 2 {
            w.push_latin1(&gd.mouse_rollback_behavior);
        }
        w.push_bool(gd.is_music_enabled);
        w.push_bool(gd.is_sound_enabled);
        w.push_f64(gd.music_volume);
        w.push_f64(gd.sound_volume);
        if gd.version >= 4 {
            w.push_f64(gd.voice_volume);
        }
        w.push_i32(gd.bool_vars.len() as i32);
        for (k, &v) in &gd.bool_vars {
            w.push_latin1(k);
            w.push_bool(v);
        }
        w.push_i32(gd.int_vars.len() as i32);
        for (k, &v) in &gd.int_vars {
            w.push_latin1(k);
            w.push_i32(v);
        }
        w.push_i32(gd.double_vars.len() as i32);
        for (k, &v) in &gd.double_vars {
            w.push_latin1(k);
            w.push_f64(v);
        }
        w.push_i32(gd.string_vars.len() as i32);
        for (k, v) in &gd.string_vars {
            w.push_latin1(k);
            w.push_latin1(v);
        }
        w.buf
    }

    fn encode_saki1_read_v2(stable_hashes: &[i64]) -> Vec<u8> {
        let mut w = BinWriter::new();
        w.push_raw(b"SAKR");
        w.push_i32(2);
        for &h in stable_hashes {
            w.buf.push(1);
            w.push_i64(h);
        }
        w.buf
    }

    fn empty_game_state() -> Saki1GameState {
        Saki1GameState {
            background: None,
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
            script_canvas_duration_seconds: None,
            script_canvas_revision: 0,
            nvl_presentation: None,
            nvl_layout: None,
            nvl_accumulate: true,
            has_music_state: false,
            current_music_region: None,
            scene_filter: None,
        }
    }

    fn make_test_sks_vm() -> (GameVm, Arc<MemorySaveStorage>) {
        let mut assets = MemoryAssetStore::new();
        assets
            .insert_bytes(
                "project.json",
                br#"{"name":"DemoGame","display_name":"DemoGame","legacy_saki1_names":["DemoLegacy"],"legacy_app_ids":["com.example.demogame"]}"#
                    .to_vec(),
            )
            .unwrap();
        assets
            .insert_bytes(
                "saki.config.json",
                br#"{"legacy_save":{"var_aliases":{"demo.chapter1_completed":"chapter1_completed"}}}"#
                    .to_vec(),
            )
            .unwrap();
        assets
            .insert_bytes(
                "game_config.txt",
                b"DemoGame\ncom.example.demogame\n".to_vec(),
            )
            .unwrap();
        assets
            .insert_bytes("Assets/default_game.txt", b"DemoDefault\n".to_vec())
            .unwrap();

        assets
            .insert_bytes(
                "GameScript/configs/characters.sks",
                r#"//chara//
x : "主角" : heroine at auto_pose
s : "同伴" : partner at auto_pose
"#
                .as_bytes()
                .to_vec(),
            )
            .unwrap();
        assets
            .insert_bytes(
                "GameScript/configs/poses.sks",
                r#"//pos//
auto_pose: scale=0.85 xcenter=0.5 ycenter=0.5 anchor=auto
"#
                .as_bytes()
                .to_vec(),
            )
            .unwrap();
        // 注意行号布局：
        // L1: label start
        // L2: scene chapter0_bg
        // L3: play music dream
        // L4: x "清晨的第一句话"
        // L5: nvl
        // L6: x "/zhs [size=1.2]这是第二句多语言对白[／size]/ /en This is the second localized line/"
        // L7: x "在梦境中停下的第三句"
        // L8: endnvl
        // L9: menu
        // L10:     "去天台" branch_roof
        // L11:     "回教室" branch_class
        // L12: endmenu
        // L13: label branch_roof
        // L14: scene chapter1_bg
        // L15: x "天台的风真舒服"
        // L16: label branch_class
        // L17: x "教室里很安静"
        assets
            .insert_bytes(
                "GameScript/labels/start.sks",
                r#"label start
scene chapter0_bg
play music dream
x "清晨的第一句话"
nvl
x "/zhs [size=1.2]这是第二句多语言对白[／size]/ /en This is the second localized line/"
x "在梦境中停下的第三句"
endnvl
menu
    "去天台" branch_roof
    "回教室" branch_class
endmenu
label branch_roof
scene chapter1_bg
x "天台的风真舒服"
label branch_class
x "教室里很安静"
"#
                .as_bytes()
                .to_vec(),
            )
            .unwrap();

        // 占位图片与音频资产
        assets
            .insert_bytes("Assets/images/backgrounds/bg-school.webp", b"FAKEWEBP".to_vec())
            .unwrap();
        assets
            .insert_bytes("Assets/images/backgrounds/chapter0_bg.webp", b"FAKEWEBP".to_vec())
            .unwrap();
        assets
            .insert_bytes("Assets/images/backgrounds/chapter1_bg.webp", b"FAKEWEBP".to_vec())
            .unwrap();
        assets
            .insert_bytes("Assets/images/characters/heroine-pose1.webp", b"FAKEWEBP".to_vec())
            .unwrap();
        assets
            .insert_bytes("Assets/images/characters/heroine-smile.webp", b"FAKEWEBP".to_vec())
            .unwrap();
        assets
            .insert_bytes("Assets/images/characters/partner-pose1.webp", b"FAKEWEBP".to_vec())
            .unwrap();
        assets
            .insert_bytes("Assets/music/dream.ogg", b"FAKEOGG".to_vec())
            .unwrap();

        let save_mem = Arc::new(MemorySaveStorage::default());
        let storage: Box<dyn SaveStorage> =
            Box::new(saki_assets::SharedMemorySaveStorage(save_mem.clone()));
        let vm = GameVm::load_from_store(Arc::new(assets), storage, AudioEngine::new_software(48_000))
            .expect("测试 SKS VM 应成功构建");
        (vm, save_mem)
    }

    fn make_temp_dir(tag: &str) -> PathBuf {
        let id = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "saki_vm_saki1_test_{}_{}_{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn meta_from_standalone_store_merges_saki1_configs_and_dedups() {
        let (vm, _) = make_test_sks_vm();
        assert_eq!(
            vm.project_meta.legacy_saki1_names,
            vec!["DemoLegacy", "DemoGame", "DemoDefault"]
        );
        assert_eq!(
            vm.project_meta.legacy_app_ids,
            vec!["com.example.demogame"]
        );
    }

    #[test]
    fn end_to_end_saki1_migration_load_idempotency_and_inplace_sakisav() {
        let (mut vm, save_mem) = make_test_sks_vm();
        let legacy_dir = make_temp_dir("e2e");

        let fake_png = b"\x89PNG\r\n\x1a\nSAKI1_THUMB_PAYLOAD".to_vec();

        // 1) save_1.sakisav (v20, locked, NVL, 滤镜, 画布, 音乐, 角色+动画属性+fading过滤, 历史2条)
        let mut chars = BTreeMap::new();
        let mut anim_props = BTreeMap::new();
        anim_props.insert("alpha".into(), 0.9);
        anim_props.insert("offsetX".into(), 12.0);
        chars.insert(
            "x".into(),
            Saki1CharacterState {
                resource_id: "heroine".into(),
                pose: Some("pose1".into()),
                expression: Some("smile".into()),
                position_id: Some("auto_pose".into()),
                mask_type: None,
                mask_color: None,
                animation_properties: Some(anim_props),
                is_fading_out: false,
            },
        );
        chars.insert(
            "s".into(),
            Saki1CharacterState {
                resource_id: "partner".into(),
                pose: Some("pose1".into()),
                expression: None,
                position_id: None,
                mask_type: None,
                mask_color: None,
                animation_properties: None,
                is_fading_out: true, // 应被过滤
            },
        );

        let nvl_items = vec![
            Saki1NvlDialogue {
                speaker: Some("主角".into()),
                dialogue: "这是第二句多语言对白".into(),
                dialogue_tag: None,
                timestamp_ms: 1_700_000_001_000,
                presentation: None,
                speaker_alias: Some("x".into()),
            },
            Saki1NvlDialogue {
                speaker: Some("主角".into()),
                dialogue: "在梦境中停下的第三句".into(),
                dialogue_tag: None,
                timestamp_ms: 1_700_000_002_000,
                presentation: None,
                speaker_alias: Some("x".into()),
            },
        ];

        let mut state1 = empty_game_state();
        state1.background = Some("bg-school".into());
        state1.dialogue = Some("在梦境中停下的第三句".into());
        state1.speaker = Some("主角".into());
        state1.characters = chars;
        state1.is_nvl_mode = true;
        state1.nvl_dialogues = nvl_items.clone();
        state1.script_canvas_id = Some("intro_canvas".into());
        state1.script_canvas_duration_seconds = Some("3.5".into());
        state1.has_music_state = true;
        state1.current_music_region = Some(Saki1MusicRegion {
            music_file: "dream".into(),
            start_script_index: 2,
            end_script_index: None,
        });
        state1.scene_filter = Some("dreamy intensity:0.7 animation:pulse duration:2.5".into());

        let slot1 = Saki1SaveSlot {
            version: 20,
            id: 1,
            save_time_ms: 1_730_000_100_000,
            current_script: "start".into(),
            dialogue_preview: Some("在梦境中停下的第三句".into()),
            screenshot_png: Some(fake_png.clone()),
            is_locked: true,
            snapshot: Saki1Snapshot {
                script_index: 6,
                current_state: state1,
                dialogue_history: vec![
                    Saki1HistoryEntry {
                        speaker: Some("主角".into()),
                        dialogue: "清晨的第一句话".into(),
                        dialogue_tag: None,
                        timestamp_ms: 1_730_000_090_000,
                        script_index: 3,
                        source_script_file: Some("start".into()),
                        source_line: Some(4),
                    },
                    Saki1HistoryEntry {
                        speaker: Some("主角".into()),
                        dialogue: "在梦境中停下的第三句".into(),
                        dialogue_tag: None,
                        timestamp_ms: 1_730_000_100_000,
                        script_index: 6,
                        source_script_file: Some("start".into()),
                        source_line: Some(7),
                    },
                ],
                is_nvl_mode: true,
                is_nvl_movie_mode: false,
                is_nvln_mode: false,
                is_nvl_overlay_visible: true,
                nvl_dialogues: nvl_items,
                active_looping_sounds: Some(Vec::new()),
            },
        };
        fs::write(legacy_dir.join("save_1.sakisav"), encode_saki1_save(&slot1)).unwrap();

        // 2) save_25.sakisav -> 第 2 页第 1 槽位 `2-1.save`（时间戳最新）
        let mut state25 = empty_game_state();
        state25.background = Some("chapter1_bg".into());
        state25.dialogue = Some("天台的风真舒服".into());
        state25.speaker = Some("主角".into());
        let slot25 = Saki1SaveSlot {
            version: 20,
            id: 25,
            save_time_ms: 1_730_000_500_000,
            current_script: "start".into(),
            dialogue_preview: Some("天台的风真舒服".into()),
            screenshot_png: None,
            is_locked: false,
            snapshot: Saki1Snapshot {
                script_index: 14,
                current_state: state25,
                dialogue_history: vec![Saki1HistoryEntry {
                    speaker: Some("主角".into()),
                    dialogue: "天台的风真舒服".into(),
                    dialogue_tag: None,
                    timestamp_ms: 1_730_000_500_000,
                    script_index: 14,
                    source_script_file: Some("start".into()),
                    source_line: Some(15),
                }],
                is_nvl_mode: false,
                is_nvl_movie_mode: false,
                is_nvln_mode: false,
                is_nvl_overlay_visible: false,
                nvl_dialogues: Vec::new(),
                active_looping_sounds: Some(Vec::new()),
            },
        };
        fs::write(legacy_dir.join("save_25.sakisav"), encode_saki1_save(&slot25)).unwrap();

        // 3) quicksave.sakisav（停在菜单处）
        let mut state_q = empty_game_state();
        state_q.background = Some("chapter0_bg".into());
        state_q.menu_choices = Some(vec![
            ("去天台".into(), "branch_roof".into()),
            ("回教室".into(), "branch_class".into()),
        ]);
        let slot_q = Saki1SaveSlot {
            version: 20,
            id: 99,
            save_time_ms: 1_730_000_300_000,
            current_script: "start".into(),
            dialogue_preview: Some("选择分支".into()),
            screenshot_png: None,
            is_locked: false,
            snapshot: Saki1Snapshot {
                script_index: 8,
                current_state: state_q,
                dialogue_history: vec![Saki1HistoryEntry {
                    speaker: Some("主角".into()),
                    dialogue: "在梦境中停下的第三句".into(),
                    dialogue_tag: None,
                    timestamp_ms: 1_730_000_299_000,
                    script_index: 6,
                    source_script_file: Some("start".into()),
                    source_line: Some(7),
                }],
                is_nvl_mode: false,
                is_nvl_movie_mode: false,
                is_nvln_mode: false,
                is_nvl_overlay_visible: false,
                nvl_dialogues: Vec::new(),
                active_looping_sounds: Some(Vec::new()),
            },
        };
        fs::write(
            legacy_dir.join("quicksave.sakisav"),
            encode_saki1_save(&slot_q),
        )
        .unwrap();

        // 4) auto_story_chapter_0.sakisav -> auto_story_prologue.save
        let mut state_story = empty_game_state();
        state_story.dialogue = Some("清晨的第一句话".into());
        state_story.speaker = Some("主角".into());
        let slot_story = Saki1SaveSlot {
            version: 20,
            id: 100,
            save_time_ms: 1_730_000_050_000,
            current_script: "start".into(),
            dialogue_preview: Some("清晨的第一句话".into()),
            screenshot_png: None,
            is_locked: false,
            snapshot: Saki1Snapshot {
                script_index: 3,
                current_state: state_story,
                dialogue_history: vec![],
                is_nvl_mode: false,
                is_nvl_movie_mode: false,
                is_nvln_mode: false,
                is_nvl_overlay_visible: false,
                nvl_dialogues: Vec::new(),
                active_looping_sounds: Some(Vec::new()),
            },
        };
        fs::write(
            legacy_dir.join("auto_story_chapter_0.sakisav"),
            encode_saki1_save(&slot_story),
        )
        .unwrap();

        // 5) game_data.sakidata（变量 + 流程图 + 设置）
        let mut bool_vars = BTreeMap::new();
        bool_vars.insert("demo.chapter1_completed".into(), true);
        bool_vars.insert("sakiengine.show_fps".into(), true);
        bool_vars.insert("sakiengine.file_logging".into(), true);
        let mut int_vars = BTreeMap::new();
        int_vars.insert("affinity".into(), 7);
        let mut string_vars = BTreeMap::new();
        string_vars.insert("sakiengine.language".into(), "ja".into());
        string_vars.insert("sakiengine.aspect_ratio".into(), "16:10".into());
        string_vars.insert(
            "story_flowchart".into(),
            r#"{"nodes":{"chapter_0":{"id":"chapter_0","label":"start","type":"chapter","scriptIndex":0,"isUnlocked":true},"chapter_1":{"id":"chapter_1","label":"branch_roof","type":"chapter","scriptIndex":13,"isUnlocked":true}}}"#
                .into(),
        );
        let gd = Saki1GameData {
            version: 4,
            dialog_opacity: 0.75,
            is_fullscreen: true,
            dark_mode: true,
            typewriter_chars_per_second: 80.0,
            skip_punctuation_delay: true,
            speaker_animation: false,
            auto_hide_quick_menu: true,
            mouse_parallax_enabled: false,
            menu_display_mode: "windowed".into(),
            fast_forward_mode: "read_only".into(),
            dialogue_font_family: "ChillJinshuSong".into(),
            mouse_rollback_behavior: "rewind".into(),
            is_music_enabled: true,
            is_sound_enabled: true,
            music_volume: 0.65,
            sound_volume: 0.55,
            voice_volume: 0.9,
            bool_vars,
            int_vars,
            double_vars: BTreeMap::new(),
            string_vars,
        };
        fs::write(
            legacy_dir.join("game_data.sakidata"),
            encode_saki1_game_data(&gd),
        )
        .unwrap();

        // 6) saki.sakiread（标记第一句已读）
        let read_hash = saki1_content_read_hash(Some("主角"), "清晨的第一句话");
        fs::write(
            legacy_dir.join("saki.sakiread"),
            encode_saki1_read_v2(&[read_hash]),
        )
        .unwrap();

        let dirs = vec![DiscoveredSaki1SaveDir {
            path: legacy_dir.clone(),
            priority: 0,
            matched_name: "DemoGame".into(),
        }];

        // 先测 dry_run 不落盘
        let preview = vm.migrate_saki1_saves_from_dirs_with_options(&dirs, true);
        assert_eq!(preview.migrated_manual_slots, 2);
        assert!(preview.migrated_quicksave);
        assert_eq!(preview.migrated_story_autosaves, 1);
        assert_eq!(preview.migrated_read_nodes, 1);
        assert!(preview.migrated_settings);
        assert!(!save_mem.exists("1-1.save"), "dry_run 不得写入存档文件");

        // 正式迁移
        let report = vm.migrate_saki1_saves_from_dirs(&dirs);
        assert_eq!(report.discovered_dirs, vec![legacy_dir.clone()]);
        assert_eq!(report.migrated_manual_slots, 2);
        assert!(report.migrated_quicksave);
        assert_eq!(report.migrated_story_autosaves, 1);
        assert_eq!(report.migrated_read_nodes, 1);
        assert!(report.migrated_flowchart_nodes >= 1);
        assert!(report.migrated_vars >= 2);
        assert!(report.migrated_settings);
        assert_eq!(report.skipped_existing_slots, 0);
        assert!(report.warnings.is_empty(), "warnings: {:?}", report.warnings);

        // 校验生成文件与锁状态
        assert!(save_mem.exists("1-1.save"));
        assert!(save_mem.exists("2-1.save"));
        assert!(save_mem.exists("quick-1.save"));
        assert!(save_mem.exists("auto_story_prologue.save"));
        assert!(vm.persistent.locked_slots.contains("1-1"));
        assert!(!vm.persistent.locked_slots.contains("2-1"));

        // 校验保留的 `_saved_epoch_ms` 与缩略图
        {
            let raw = save_mem.read_file("1-1.save").unwrap();
            let mut zip = ZipArchive::new(Cursor::new(&raw)).unwrap();
            let mut meta_text = String::new();
            std::io::Read::read_to_string(&mut zip.by_name("json").unwrap(), &mut meta_text)
                .unwrap();
            let meta_val: serde_json::Value = serde_json::from_str(&meta_text).unwrap();
            assert_eq!(
                meta_val.get("_saved_epoch_ms").and_then(|v| v.as_i64()),
                Some(1_730_000_100_000)
            );
            let mut thumb = Vec::new();
            std::io::Read::read_to_end(&mut zip.by_name("screenshot.png").unwrap(), &mut thumb)
                .unwrap();
            assert_eq!(thumb, fake_png);
        }
        // 校验最新存档按真实 save_time_ms 选中 `2-1`
        assert_eq!(
            save::find_latest_save_slot(save_mem.as_ref()).as_deref(),
            Some("2-1")
        );

        // 校验变量、流程图、已读、设置
        assert_eq!(vm.persistent.data.get("affinity"), Some(&Value::Int(7)));
        assert_eq!(
            vm.persistent.data.get("chapter1_completed"),
            Some(&Value::Bool(true))
        );
        assert!(vm.ui.flowchart.unlocked_nodes.contains(&"prologue".to_string()));
        assert!(vm.ui.flowchart.unlocked_nodes.contains(&"chapter1".to_string()));
        assert_eq!(vm.persistent.read_nodes.len(), 1);
        assert_eq!(vm.ui.settings.script_language, "jp");
        assert_eq!(vm.ui.settings.aspect_ratio, "16:10");
        assert_eq!(vm.ui.settings.fast_forward_mode, "read");
        assert_eq!(vm.ui.settings.mouse_wheel_mode, "rollback");
        assert_eq!(vm.ui.settings.dialogue_font, "chill_jinshu");
        assert_eq!(vm.ui.settings.menu_display_mode, "windowed");
        assert!(!vm.ui.settings.punctuation_pause);
        assert!(vm.ui.settings.show_fps);
        assert!(vm.ui.settings.file_logging);
        assert_eq!(
            vm.persistent.data.get("main_menu_theme"),
            Some(&Value::Str("dark".into()))
        );

        // 读档 `1-1` 验证完整还原（脚本位置、背景、立绘过滤与动画属性、滤镜、画布、音乐、NVL、历史）
        vm.load_from_slot("1-1").expect("应成功读取迁移后的 1-1.save");
        assert_eq!(vm.ui.dialogue.full_text, "在梦境中停下的第三句");
        assert_eq!(vm.ui.dialogue.nvl_mode.as_deref(), Some("nvl"));
        assert_eq!(
            vm.ui.dialogue.nvl_entries.len(),
            2,
            "NVL 条目应精准保留 2 条且不重复"
        );
        assert_eq!(
            vm.ui.history.len(),
            2,
            "历史记录应精准保留 2 条且不重复"
        );
        let master = vm.scene.layers.get("master").unwrap();
        assert!(master.iter().any(|o| {
            o.is_scene_bg
                && o.tag == "bg"
                && o.first_image_path()
                    .is_some_and(|p| p.ends_with("bg-school.webp"))
        }));
        let char_x = master
            .iter()
            .find(|o| !o.is_scene_bg && o.tag == "x")
            .expect("角色 x 立绘应被还原");
        assert!((char_x.transform.alpha - 0.9).abs() < 1e-3);
        assert!((char_x.transform.xoffset - 12.0).abs() < 1e-3);
        assert!(
            !master.iter().any(|o| !o.is_scene_bg && o.tag == "s"),
            "is_fading_out=true 的角色 s 应被过滤"
        );
        assert_eq!(
            vm.scene.scene_filter.as_ref().map(|f| f.kind),
            Some(SceneFilterKind::Dreamy)
        );
        assert_eq!(
            vm.scene.active_canvas.as_ref().map(|c| c.id.as_str()),
            Some("intro_canvas")
        );
        assert!(
            vm.current_music_spec
                .as_deref()
                .is_some_and(|m| m.ends_with("dream.ogg"))
        );

        // 读档 `quick-1` 验证停在菜单处
        vm.load_from_slot("quick-1")
            .expect("应成功读取迁移后的菜单快速存档");
        assert_eq!(vm.ui.choices.len(), 2);
        assert_eq!(vm.ui.choices[0].caption, "去天台");

        // 二次执行必须完全幂等
        let second = vm.migrate_saki1_saves_from_dirs(&dirs);
        assert!(!second.has_any_changes());
        assert_eq!(second.skipped_existing_slots, 0);

        // 玩家删除 `1-1.save` 后，再次迁移不会复活
        save_mem.delete_file("1-1.save").unwrap();
        let after_delete = vm.migrate_saki1_saves_from_dirs(&dirs);
        assert!(!after_delete.has_any_changes());
        assert!(
            !save_mem.exists("1-1.save"),
            "已删除的存档下次启动不得复活"
        );

        // 已有二代存档绝不被覆盖
        let sentinel = b"NATIVE_SENTINEL_BYTES".to_vec();
        save_mem.write_file("1-3.save", &sentinel).unwrap();
        fs::write(legacy_dir.join("save_3.sakisav"), encode_saki1_save(&slot25)).unwrap();
        let skip_report = vm.migrate_saki1_saves_from_dirs(&dirs);
        assert_eq!(skip_report.skipped_existing_slots, 1);
        assert_eq!(save_mem.read_file("1-3.save").unwrap(), sentinel);

        // 原地放入 saves/ 的 `save_2.sakisav`（v19，无音乐状态、用英文多语言对白匹配 + 向上回溯音乐）
        let mut state2 = empty_game_state();
        state2.background = Some("bg-school".into());
        state2.dialogue = Some("This is the second localized line".into());
        state2.speaker = Some("主角".into());
        let slot2_v19 = Saki1SaveSlot {
            version: 19,
            id: 2,
            save_time_ms: 1_730_000_200_000,
            current_script: "start".into(),
            dialogue_preview: Some("This is the second localized line".into()),
            screenshot_png: Some(fake_png.clone()),
            is_locked: true,
            snapshot: Saki1Snapshot {
                script_index: 5,
                current_state: state2,
                dialogue_history: Vec::new(),
                is_nvl_mode: false,
                is_nvl_movie_mode: false,
                is_nvln_mode: false,
                is_nvl_overlay_visible: false,
                nvl_dialogues: Vec::new(),
                active_looping_sounds: Some(Vec::new()),
            },
        };
        save_mem
            .write_file("save_2.sakisav", &encode_saki1_save(&slot2_v19))
            .unwrap();

        assert!(vm.slot_exists("1-2"));
        vm.ui.save_page = 1;
        vm.refresh_save_slots();
        let slot_1_2 = vm
            .ui
            .save_slots
            .iter()
            .find(|s| s.slot_id == "1-2")
            .expect("第 1 页应包含 1-2");
        assert!(slot_1_2.exists);
        assert!(slot_1_2.is_legacy);
        assert!(slot_1_2.is_locked);
        assert!(
            slot_1_2
                .thumbnail_path
                .as_deref()
                .is_some_and(|p| p.starts_with("save_thumb://1-2#"))
        );

        // 原地直读 1-2：应按英文变体精准定位到 L6，并通过 v19 脚本回溯恢复 dream.ogg
        vm.ui.settings.script_language = "zhs".into();
        vm.load_from_slot("1-2")
            .expect("应可直接读取原地放入 saves/ 的 save_2.sakisav");
        assert_eq!(vm.ui.dialogue.full_text, "这是第二句多语言对白");
        assert!(
            vm.current_music_spec
                .as_deref()
                .is_some_and(|m| m.ends_with("dream.ogg")),
            "v19 存档应向前回溯脚本恢复 dream.ogg"
        );

        let _ = fs::remove_dir_all(&legacy_dir);
    }

    #[test]
    fn multi_dir_merge_base64_story_and_autosave_fallback() {
        let (mut vm, save_mem) = make_test_sks_vm();
        let high_dir = make_temp_dir("high");
        let low_dir = make_temp_dir("low");

        // 无手动存档、无 quicksave，仅有 autosave_3.sakisav（高）和 autosave_1.sakisav（低）
        let mut st_auto_old = empty_game_state();
        st_auto_old.dialogue = Some("清晨的第一句话".into());
        let auto_old = Saki1SaveSlot {
            version: 20,
            id: 1,
            save_time_ms: 1_730_000_010_000,
            current_script: "start".into(),
            dialogue_preview: Some("清晨的第一句话".into()),
            screenshot_png: None,
            is_locked: false,
            snapshot: Saki1Snapshot {
                script_index: 3,
                current_state: st_auto_old,
                dialogue_history: Vec::new(),
                is_nvl_mode: false,
                is_nvl_movie_mode: false,
                is_nvln_mode: false,
                is_nvl_overlay_visible: false,
                nvl_dialogues: Vec::new(),
                active_looping_sounds: Some(Vec::new()),
            },
        };
        let mut st_auto_new = empty_game_state();
        st_auto_new.dialogue = Some("天台的风真舒服".into());
        let auto_new = Saki1SaveSlot {
            version: 20,
            id: 3,
            save_time_ms: 1_730_000_999_000,
            current_script: "start".into(),
            dialogue_preview: Some("天台的风真舒服".into()),
            screenshot_png: None,
            is_locked: false,
            snapshot: Saki1Snapshot {
                script_index: 14,
                current_state: st_auto_new,
                dialogue_history: Vec::new(),
                is_nvl_mode: false,
                is_nvl_movie_mode: false,
                is_nvln_mode: false,
                is_nvl_overlay_visible: false,
                nvl_dialogues: Vec::new(),
                active_looping_sounds: Some(Vec::new()),
            },
        };
        fs::write(
            low_dir.join("autosave_1.sakisav"),
            encode_saki1_save(&auto_old),
        )
        .unwrap();
        fs::write(
            high_dir.join("autosave_3.sakisav"),
            encode_saki1_save(&auto_new),
        )
        .unwrap();

        // 在低优先级 game_data 里放内嵌 Base64 的 autosave_auto_story_chapter_0 及旧变量
        use base64::Engine as _;
        let story_b64 = base64::engine::general_purpose::STANDARD.encode(encode_saki1_save(&auto_old));
        let mut low_strings = BTreeMap::new();
        low_strings.insert("autosave_auto_story_chapter_0".into(), story_b64);
        let mut low_ints = BTreeMap::new();
        low_ints.insert("shared_var".into(), 10);
        low_ints.insert("only_low".into(), 42);
        let low_gd = Saki1GameData {
            version: 4,
            dialog_opacity: 0.5,
            is_fullscreen: false,
            dark_mode: false,
            typewriter_chars_per_second: 40.0,
            skip_punctuation_delay: false,
            speaker_animation: true,
            auto_hide_quick_menu: false,
            mouse_parallax_enabled: true,
            menu_display_mode: "fullscreen".into(),
            fast_forward_mode: "read_only".into(),
            dialogue_font_family: "SourceHanSans".into(),
            mouse_rollback_behavior: "rewind".into(),
            is_music_enabled: true,
            is_sound_enabled: true,
            music_volume: 0.4,
            sound_volume: 0.5,
            voice_volume: 0.5,
            bool_vars: BTreeMap::new(),
            int_vars: low_ints,
            double_vars: BTreeMap::new(),
            string_vars: low_strings,
        };
        let mut high_ints = BTreeMap::new();
        high_ints.insert("shared_var".into(), 99);
        let high_gd = Saki1GameData {
            int_vars: high_ints,
            string_vars: BTreeMap::new(),
            music_volume: 0.85,
            ..low_gd.clone()
        };
        fs::write(
            low_dir.join("game_data.sakidata"),
            encode_saki1_game_data(&low_gd),
        )
        .unwrap();
        fs::write(
            high_dir.join("game_data.sakidata"),
            encode_saki1_game_data(&high_gd),
        )
        .unwrap();

        let dirs = vec![
            DiscoveredSaki1SaveDir {
                path: low_dir.clone(),
                priority: 2,
                matched_name: "DemoGame".into(),
            },
            DiscoveredSaki1SaveDir {
                path: high_dir.clone(),
                priority: 0,
                matched_name: "DemoGame".into(),
            },
        ];

        let report = vm.migrate_saki1_saves_from_dirs(&dirs);
        assert!(report.migrated_quicksave, "autosave 兜底应迁入 quick-1");
        assert_eq!(
            report.migrated_story_autosaves, 1,
            "应解析 game_data 内嵌 Base64 流程图自动存档"
        );
        assert!(save_mem.exists("quick-1.save"));
        assert!(save_mem.exists("auto_story_prologue.save"));
        // 高优先级变量覆盖低优先级，且低优先级独有变量保留
        assert_eq!(vm.persistent.data.get("shared_var"), Some(&Value::Int(99)));
        assert_eq!(vm.persistent.data.get("only_low"), Some(&Value::Int(42)));
        assert!((vm.ui.settings.music_volume - 0.85).abs() < 1e-4);

        // 读取 autosave 兜底的 quick-1 应落到较新的 auto_new 台词
        vm.load_from_slot("quick-1").unwrap();
        assert_eq!(vm.ui.dialogue.full_text, "天台的风真舒服");

        let _ = fs::remove_dir_all(&high_dir);
        let _ = fs::remove_dir_all(&low_dir);
    }

    #[test]
    fn story_autosaves_merge_by_target_node_preferring_newest_and_matching_dry_run() {
        let (mut vm, save_mem) = make_test_sks_vm();
        let legacy_dir = make_temp_dir("story_merge");

        // 构造两个不同 legacy_id，均映射到同一个 target_node_id = "prologue"：
        // 1) "chapter_,0_old" 字典序排在 "chapter_0" 之前（',' < '0'），时间戳更旧
        let mut st_old = empty_game_state();
        st_old.dialogue = Some("清晨的第一句话".into());
        st_old.speaker = Some("主角".into());
        let slot_old = Saki1SaveSlot {
            version: 20,
            id: 101,
            save_time_ms: 1_730_000_010_000,
            current_script: "start".into(),
            dialogue_preview: Some("清晨的第一句话".into()),
            screenshot_png: None,
            is_locked: false,
            snapshot: Saki1Snapshot {
                script_index: 3,
                current_state: st_old,
                dialogue_history: Vec::new(),
                is_nvl_mode: false,
                is_nvl_movie_mode: false,
                is_nvln_mode: false,
                is_nvl_overlay_visible: false,
                nvl_dialogues: Vec::new(),
                active_looping_sounds: Some(Vec::new()),
            },
        };

        // 2) "chapter_0" 字典序排在后面，但时间戳更新
        let mut st_new = empty_game_state();
        st_new.dialogue = Some("在梦境中停下的第三句".into());
        st_new.speaker = Some("主角".into());
        let slot_new = Saki1SaveSlot {
            version: 20,
            id: 102,
            save_time_ms: 1_730_000_999_000,
            current_script: "start".into(),
            dialogue_preview: Some("在梦境中停下的第三句".into()),
            screenshot_png: None,
            is_locked: false,
            snapshot: Saki1Snapshot {
                script_index: 6,
                current_state: st_new,
                dialogue_history: Vec::new(),
                is_nvl_mode: false,
                is_nvl_movie_mode: false,
                is_nvln_mode: false,
                is_nvl_overlay_visible: false,
                nvl_dialogues: Vec::new(),
                active_looping_sounds: Some(Vec::new()),
            },
        };

        fs::write(
            legacy_dir.join("auto_story_chapter_,0_old.sakisav"),
            encode_saki1_save(&slot_old),
        )
        .unwrap();
        fs::write(
            legacy_dir.join("auto_story_chapter_0.sakisav"),
            encode_saki1_save(&slot_new),
        )
        .unwrap();

        let dirs = vec![DiscoveredSaki1SaveDir {
            path: legacy_dir.clone(),
            priority: 0,
            matched_name: "DemoGame".into(),
        }];

        // 先测 dry-run：合并后计数应为 1，跳过数为 0，且不落盘
        let preview = vm.migrate_saki1_saves_from_dirs_with_options(&dirs, true);
        assert_eq!(preview.migrated_story_autosaves, 1);
        assert_eq!(preview.skipped_existing_slots, 0);
        assert!(!save_mem.exists("auto_story_prologue.save"));

        // 正式执行：计数应与 dry-run 完全一致，且写入的是时间戳更新的 chapter_0
        let applied = vm.migrate_saki1_saves_from_dirs(&dirs);
        assert_eq!(applied.migrated_story_autosaves, preview.migrated_story_autosaves);
        assert_eq!(applied.skipped_existing_slots, preview.skipped_existing_slots);
        assert_eq!(applied.migrated_flowchart_nodes, preview.migrated_flowchart_nodes);
        assert!(save_mem.exists("auto_story_prologue.save"));

        {
            let raw = save_mem.read_file("auto_story_prologue.save").unwrap();
            let mut zip = ZipArchive::new(Cursor::new(&raw)).unwrap();
            let mut meta_text = String::new();
            std::io::Read::read_to_string(&mut zip.by_name("json").unwrap(), &mut meta_text)
                .unwrap();
            let meta_val: serde_json::Value = serde_json::from_str(&meta_text).unwrap();
            assert_eq!(
                meta_val.get("_saved_epoch_ms").and_then(|v| v.as_i64()),
                Some(1_730_000_999_000),
                "应选择时间戳更新的 chapter_0 而非字典序靠前的旧档"
            );
        }

        vm.load_from_slot("auto_story_prologue").unwrap();
        assert_eq!(vm.ui.dialogue.full_text, "在梦境中停下的第三句");

        // 二次运行完全幂等
        let second = vm.migrate_saki1_saves_from_dirs(&dirs);
        assert!(!second.has_any_changes());
        assert_eq!(second.skipped_existing_slots, 0);

        // 玩家删除后不复活（全组来源指纹均已记录）
        save_mem.delete_file("auto_story_prologue.save").unwrap();
        let after_delete = vm.migrate_saki1_saves_from_dirs(&dirs);
        assert!(!after_delete.has_any_changes());
        assert!(!save_mem.exists("auto_story_prologue.save"));

        let _ = fs::remove_dir_all(&legacy_dir);
    }

    #[test]
    fn legacy_save_without_source_line_recovers_revised_dialogue_and_bgm() {
        let (vm, _) = make_test_sks_vm();

        // 定位 L4（"清晨的第一句话"）与 L7（"在梦境中停下的第三句"）的预期 pc
        let expected_pc_l4 = vm
            .ops
            .iter()
            .position(|op| matches!(op, FlatOp::Node { line: 4, .. }))
            .expect("应存在 L4");
        let expected_pc_l7 = vm
            .ops
            .iter()
            .position(|op| matches!(op, FlatOp::Node { line: 7, .. }))
            .expect("应存在 L7");

        // 场景 A：v12 无 source_line、无音乐状态，当前台词与剧本 L7 差 2 个字，有前句历史锚点
        let mut st_hist = empty_game_state();
        st_hist.background = Some("chapter0_bg".into());
        st_hist.dialogue = Some("在梦境里停下滴第三句".into()); // 剧本为 "在梦境中停下的第三句"
        st_hist.speaker = Some("主角".into());
        let slot_hist = Saki1SaveSlot {
            version: 12,
            id: 19,
            save_time_ms: 1_730_000_200_000,
            current_script: "start".into(),
            dialogue_preview: Some("在梦境里停下滴第三句".into()),
            screenshot_png: None,
            is_locked: false,
            snapshot: Saki1Snapshot {
                script_index: 6,
                current_state: st_hist,
                dialogue_history: vec![
                    Saki1HistoryEntry {
                        speaker: Some("主角".into()),
                        dialogue: "清晨的第一句话".into(),
                        dialogue_tag: None,
                        timestamp_ms: 1_730_000_100_000,
                        script_index: 3,
                        source_script_file: None,
                        source_line: None,
                    },
                    Saki1HistoryEntry {
                        speaker: Some("主角".into()),
                        dialogue: "这是第二句多语言对白".into(),
                        dialogue_tag: None,
                        timestamp_ms: 1_730_000_150_000,
                        script_index: 5,
                        source_script_file: None,
                        source_line: None,
                    },
                    Saki1HistoryEntry {
                        speaker: Some("主角".into()),
                        dialogue: "在梦境里停下滴第三句".into(),
                        dialogue_tag: None,
                        timestamp_ms: 1_730_000_200_000,
                        script_index: 6,
                        source_script_file: None,
                        source_line: None,
                    },
                ],
                is_nvl_mode: false,
                is_nvl_movie_mode: false,
                is_nvln_mode: false,
                is_nvl_overlay_visible: false,
                nvl_dialogues: Vec::new(),
                active_looping_sounds: None,
            },
        };

        let snap_hist = convert_saki1_save_to_snapshot(&vm, &slot_hist, None);
        assert_eq!(
            snap_hist.stmt_index, expected_pc_l7,
            "带历史上下文的修订对白应精准定位到 L7 而非回退到 pc=0"
        );
        assert!(
            snap_hist
                .current_music
                .as_deref()
                .is_some_and(|m| m.ends_with("dream.ogg")),
            "定位到 L7 后应向前正确回溯恢复 dream.ogg，实际: {:?}",
            snap_hist.current_music
        );

        // 场景 B：无历史记录、无 source_line，当前台词与剧本 L4 差 1 个字（纯字符相似度兜底）
        let mut st_sim = empty_game_state();
        st_sim.background = Some("chapter0_bg".into());
        st_sim.dialogue = Some("清晨的第一句哇".into()); // 剧本为 "清晨的第一句话"
        st_sim.speaker = Some("主角".into());
        let slot_sim = Saki1SaveSlot {
            version: 12,
            id: 20,
            save_time_ms: 1_730_000_210_000,
            current_script: "start".into(),
            dialogue_preview: Some("清晨的第一句哇".into()),
            screenshot_png: None,
            is_locked: false,
            snapshot: Saki1Snapshot {
                script_index: 3,
                current_state: st_sim,
                dialogue_history: Vec::new(),
                is_nvl_mode: false,
                is_nvl_movie_mode: false,
                is_nvln_mode: false,
                is_nvl_overlay_visible: false,
                nvl_dialogues: Vec::new(),
                active_looping_sounds: None,
            },
        };

        let snap_sim = convert_saki1_save_to_snapshot(&vm, &slot_sim, None);
        assert_eq!(
            snap_sim.stmt_index, expected_pc_l4,
            "无历史记录但仅差 1 字的对白应通过字符相似度精准定位到 L4"
        );
        assert!(
            snap_sim
                .current_music
                .as_deref()
                .is_some_and(|m| m.ends_with("dream.ogg")),
            "定位到 L4 后应向前正确回溯恢复 dream.ogg，实际: {:?}",
            snap_sim.current_music
        );
    }
}
