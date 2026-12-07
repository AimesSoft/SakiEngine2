use std::collections::BTreeMap;

use saki_ui_compiler::{CompiledNode, CompiledScreen, NodeVisualStyle};
use saki_vm::{ActiveScreen, UiCommand, UiState};

use crate::types::{CustomListItem, CustomUiData};

pub(crate) fn build_list_items(
    for_src: &str,
    state: &UiState,
    custom: &CustomUiData,
) -> Vec<CustomListItem> {
    match for_src {
        "custom.gallery_characters" | "gallery_characters" => {
            if let Some(ext) = custom.lists.get("gallery_characters") {
                return ext.clone();
            }
            let active_id = state.gallery.active_character().map(|c| c.id.as_str());
            return state
                .gallery
                .catalog
                .characters
                .iter()
                .enumerate()
                .map(|(idx, c)| {
                    let mut fields = BTreeMap::new();
                    fields.insert("index".into(), idx.to_string());
                    fields.insert("id".into(), c.id.clone());
                    fields.insert("title".into(), c.title.clone());
                    fields.insert("label".into(), c.title.clone());
                    let selected = active_id == Some(c.id.as_str());
                    fields.insert(
                        "selected".into(),
                        if selected { "true" } else { "" }.into(),
                    );
                    CustomListItem {
                        id: c.id.clone(),
                        fields,
                        selected,
                        accent_color: None,
                    }
                })
                .collect();
        }
        "custom.gallery_stickers" | "gallery_stickers" => {
            if let Some(ext) = custom.lists.get("gallery_stickers") {
                return ext.clone();
            }
            return state
                .gallery
                .catalog
                .stickers
                .iter()
                .enumerate()
                .map(|(idx, s)| {
                    let mut fields = BTreeMap::new();
                    fields.insert("index".into(), idx.to_string());
                    fields.insert("id".into(), s.id.clone());
                    fields.insert("number".into(), format!("{:03}", idx + 1));
                    fields.insert("title".into(), s.title.clone());
                    fields.insert("thumb".into(), s.path.clone());
                    fields.insert("path".into(), s.path.clone());
                    fields.insert("has_thumb".into(), if s.path.is_empty() { "" } else { "true" }.into());
                    CustomListItem {
                        id: s.id.clone(),
                        fields,
                        selected: false,
                        accent_color: None,
                    }
                })
                .collect();
        }
        "custom.gallery_backgrounds" | "gallery_backgrounds" => {
            if let Some(ext) = custom.lists.get("gallery_backgrounds") {
                return ext.clone();
            }
            return state
                .gallery
                .catalog
                .backgrounds
                .iter()
                .enumerate()
                .map(|(idx, b)| {
                    let mut fields = BTreeMap::new();
                    fields.insert("index".into(), idx.to_string());
                    fields.insert("id".into(), b.id.clone());
                    fields.insert("number".into(), format!("{:02}", idx + 1));
                    fields.insert("title".into(), b.title.clone());
                    fields.insert("sub".into(), b.id.clone());
                    fields.insert(
                        "meta".into(),
                        if b.variants.len() > 1 {
                            format!("{} 个差分", b.variants.len())
                        } else {
                            "单张".into()
                        },
                    );
                    fields.insert("thumb".into(), b.path.clone());
                    fields.insert("path".into(), b.path.clone());
                    fields.insert("has_thumb".into(), if b.path.is_empty() { "" } else { "true" }.into());
                    CustomListItem {
                        id: b.id.clone(),
                        fields,
                        selected: false,
                        accent_color: None,
                    }
                })
                .collect();
        }
        "custom.gallery_char_poses" | "gallery_char_poses" => {
            if let Some(ext) = custom.lists.get("gallery_char_poses") {
                return ext.clone();
            }
            return state
                .gallery
                .active_character()
                .map(|c| {
                    c.outfits
                        .iter()
                        .enumerate()
                        .map(|(idx, o)| {
                            let mut fields = BTreeMap::new();
                            fields.insert("index".into(), idx.to_string());
                            fields.insert("id".into(), o.id.clone());
                            fields.insert("title".into(), o.title.clone());
                            fields.insert("label".into(), o.title.clone());
                            fields.insert("path".into(), o.path.clone());
                            CustomListItem {
                                id: o.id.clone(),
                                fields,
                                selected: idx == state.gallery.char_outfit,
                                accent_color: None,
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
        }
        "custom.gallery_char_exprs" | "gallery_char_exprs" => {
            if let Some(ext) = custom.lists.get("gallery_char_exprs") {
                return ext.clone();
            }
            return state
                .gallery
                .active_character()
                .map(|c| {
                    c.expressions
                        .iter()
                        .enumerate()
                        .map(|(idx, e)| {
                            let mut fields = BTreeMap::new();
                            fields.insert("index".into(), idx.to_string());
                            fields.insert("id".into(), e.id.clone());
                            fields.insert("title".into(), e.title.clone());
                            fields.insert("label".into(), e.title.clone());
                            fields.insert("path".into(), e.path.clone());
                            CustomListItem {
                                id: e.id.clone(),
                                fields,
                                selected: idx == state.gallery.char_expression,
                                accent_color: None,
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
        }
        "custom.gallery_scenes" | "gallery_scenes" => {
            if let Some(ext) = custom.lists.get("gallery_scenes") {
                return ext.clone();
            }
            let mut items = Vec::with_capacity(state.gallery.catalog.scenes.len() + 1);
            let mut none_fields = BTreeMap::new();
            none_fields.insert("index".into(), "0".into());
            none_fields.insert("id".into(), "none".into());
            none_fields.insert("title".into(), "无背景".into());
            none_fields.insert("label".into(), "无背景".into());
            items.push(CustomListItem {
                id: "none".into(),
                fields: none_fields,
                selected: state.gallery.char_scene.is_none(),
                accent_color: None,
            });
            for (idx, s) in state.gallery.catalog.scenes.iter().enumerate() {
                let mut fields = BTreeMap::new();
                fields.insert("index".into(), (idx + 1).to_string());
                fields.insert("id".into(), s.id.clone());
                fields.insert("title".into(), s.title.clone());
                fields.insert("label".into(), s.title.clone());
                items.push(CustomListItem {
                    id: s.id.clone(),
                    fields,
                    selected: state.gallery.char_scene == Some(idx),
                    accent_color: None,
                });
            }
            return items;
        }
        "custom.gallery_scene_variants" | "gallery_scene_variants" => {
            if let Some(ext) = custom.lists.get("gallery_scene_variants") {
                return ext.clone();
            }
            return state
                .gallery
                .char_scene
                .and_then(|i| state.gallery.catalog.scenes.get(i))
                .map(|sc| {
                    sc.variants
                        .iter()
                        .enumerate()
                        .map(|(idx, v)| {
                            let mut fields = BTreeMap::new();
                            fields.insert("index".into(), idx.to_string());
                            fields.insert("id".into(), v.id.clone());
                            fields.insert("title".into(), v.title.clone());
                            fields.insert("label".into(), v.title.clone());
                            fields.insert("path".into(), v.path.clone());
                            CustomListItem {
                                id: v.id.clone(),
                                fields,
                                selected: idx == state.gallery.char_scene_variant,
                                accent_color: None,
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
        }
        "custom.flowchart_chapters" | "flowchart_chapters" => {
            if let Some(ext) = custom.lists.get("flowchart_chapters") {
                return ext.clone();
            }
            return state
                .flowchart
                .chapters
                .iter()
                .enumerate()
                .map(|(idx, ch)| {
                    let mut fields = BTreeMap::new();
                    fields.insert("id".into(), ch.id.clone());
                    fields.insert("label".into(), ch.label.clone());
                    let idx_padded = if !ch.index_padded.is_empty() {
                        ch.index_padded.clone()
                    } else {
                        format!("{:02}", idx + 1)
                    };
                    fields.insert("index_padded".into(), idx_padded);
                    fields.insert(
                        "selected".into(),
                        if ch.selected { "true" } else { "" }.into(),
                    );
                    fields.insert(
                        "locked".into(),
                        if ch.locked { "true" } else { "" }.into(),
                    );
                    fields.insert(
                        "not_locked".into(),
                        if !ch.locked { "true" } else { "" }.into(),
                    );
                    fields.insert("action".into(), format!("flowchart_chapter:{}", ch.id));
                    fields.insert("layout".into(), ch.layout.clone());
                    fields.insert("macro_tag".into(), ch.macro_tag.clone());
                    CustomListItem {
                        id: ch.id.clone(),
                        fields,
                        selected: ch.selected,
                        accent_color: None,
                    }
                })
                .collect();
        }
        _ => {}
    }
    if let Some(key) = for_src.strip_prefix("custom.") {
        return custom.lists.get(key).cloned().unwrap_or_default();
    }
    match for_src {
        "choices" => state
            .choices
            .iter()
            .map(|c| {
                let mut fields = BTreeMap::new();
                fields.insert("index".into(), c.index.to_string());
                fields.insert("index_padded".into(), format!("{:02}", c.index + 1));
                fields.insert("caption".into(), c.caption.clone());
                CustomListItem {
                    id: c.index.to_string(),
                    fields,
                    selected: false,
                    accent_color: None,
                }
            })
            .collect(),
        "history" => {
            let custom_times: Vec<&str> = state
                .custom
                .get("history_time_labels")
                .map(|s| s.split('\n').collect())
                .unwrap_or_default();
            let dialogue_only = state.history_filter == "dialogue";
            state
                .history
                .iter()
                .enumerate()
                .filter(|(_, h)| !dialogue_only || !h.speaker.trim().is_empty())
                .map(|(idx_i, h)| {
                    let mut fields = BTreeMap::new();
                    fields.insert("index".into(), h.index.to_string());
                    fields.insert("display_index".into(), (h.index + 1).to_string());
                    fields.insert(
                        "display_index_padded".into(),
                        format!("{:03}", h.index + 1),
                    );
                    fields.insert("speaker".into(), h.speaker.clone());
                    let has_spk = !h.speaker.trim().is_empty();
                    fields.insert(
                        "has_speaker".into(),
                        if has_spk { "true" } else { "" }.into(),
                    );
                    fields.insert(
                        "is_monologue".into(),
                        if !has_spk { "true" } else { "" }.into(),
                    );
                    fields.insert(
                        "can_jump".into(),
                        if h.can_jump { "true" } else { "" }.into(),
                    );
                    let time_lbl = if !h.time_label.is_empty() {
                        h.time_label.as_str()
                    } else {
                        custom_times
                            .get(idx_i)
                            .copied()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("刚刚")
                    };
                    fields.insert("time_label".into(), time_lbl.to_string());
                    fields.insert("raw_text".into(), h.text.clone());
                    let text = if state.is_sks_project
                        && has_spk
                        && !h.text.starts_with('「')
                    {
                        format!("「{}」", h.text)
                    } else {
                        h.text.clone()
                    };
                    fields.insert("text".into(), text);
                    CustomListItem {
                        id: h.index.to_string(),
                        fields,
                        selected: false,
                        accent_color: None,
                    }
                })
                .collect()
        }
        "save_slots" => state
            .save_slots
            .iter()
            .map(|s| {
                let mut fields = BTreeMap::new();
                fields.insert("slot_id".into(), s.slot_id.clone());
                let per_page = if state.save_slots.is_empty() {
                    if state.is_sks_project { 24 } else { 6 }
                } else {
                    state.save_slots.len()
                };
                let global_idx = s.page.saturating_sub(1) * per_page + s.index_in_page;
                let slot_num_padded = format!("{:02}", global_idx);
                let slot_label = if state.is_sks_project {
                    format!("档位 {:02}", global_idx)
                } else {
                    format!("NO. {:02}", s.index_in_page)
                };
                fields.insert("slot_label".into(), slot_label);
                fields.insert("slot_num_padded".into(), slot_num_padded.clone());
                fields.insert("some_tag".into(), format!("Some({slot_num_padded})"));
                fields.insert("empty_meta".into(), format!("SLOT {slot_num_padded} :: EMPTY"));
                fields.insert("save_name".into(), s.save_name.clone());
                fields.insert("excerpt".into(), s.excerpt.clone());
                fields.insert(
                    "has_excerpt".into(),
                    if !s.excerpt.is_empty() { "true" } else { "" }.into(),
                );
                let ts = if !s.timestamp.is_empty() {
                    s.timestamp.clone()
                } else if state.screen == ActiveScreen::Save {
                    "点击保存".into()
                } else {
                    "无存档".into()
                };
                fields.insert("timestamp".into(), ts);
                let thumb = s.thumbnail_path.clone().unwrap_or_default();
                let has_thumb = !thumb.is_empty();
                fields.insert("thumb".into(), thumb);
                fields.insert("has_thumb".into(), if has_thumb { "true" } else { "" }.into());
                fields.insert(
                    "is_empty".into(),
                    if !s.exists { "true" } else { "" }.into(),
                );
                fields.insert(
                    "is_exists".into(),
                    if s.exists { "true" } else { "" }.into(),
                );
                fields.insert(
                    "is_empty_in_load".into(),
                    if !s.exists && state.screen == ActiveScreen::Load {
                        "true"
                    } else {
                        ""
                    }
                    .into(),
                );
                fields.insert(
                    "is_locked".into(),
                    if s.is_locked { "true" } else { "" }.into(),
                );
                fields.insert(
                    "not_locked".into(),
                    if !s.is_locked { "true" } else { "" }.into(),
                );
                fields.insert(
                    "lock_label".into(),
                    if s.is_locked { "已锁" } else { "锁定" }.into(),
                );
                fields.insert(
                    "is_odd".into(),
                    if s.index_in_page % 2 == 1 { "true" } else { "" }.into(),
                );
                fields.insert(
                    "is_even".into(),
                    if s.index_in_page % 2 == 0 { "true" } else { "" }.into(),
                );
                CustomListItem {
                    id: s.slot_id.clone(),
                    fields,
                    selected: false,
                    accent_color: None,
                }
            })
            .collect(),
        "nvl_entries" => state
            .dialogue
            .nvl_entries
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let mut fields = BTreeMap::new();
                fields.insert("who".into(), e.who.clone());
                let vis: String = e.text.chars().take(e.visible_chars).collect();
                fields.insert("text".into(), vis);
                CustomListItem {
                    id: i.to_string(),
                    fields,
                    selected: e.is_current,
                    accent_color: None,
                }
            })
            .collect(),
        "gallery_cgs" => {
            let g = &state.gallery;
            let iter: Vec<(usize, &saki_vm::GalleryCgEntry)> = if state.is_sks_project {
                g.catalog.cgs.iter().enumerate().collect()
            } else {
                let start = g.cg_page * saki_vm::GalleryState::PAGE_SIZE;
                g.catalog
                    .cgs
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(saki_vm::GalleryState::PAGE_SIZE)
                    .collect()
            };
            iter.into_iter()
                .map(|(idx, cg)| {
                    let mut fields = BTreeMap::new();
                    fields.insert("index".into(), idx.to_string());
                    fields.insert("number".into(), format!("{:02}", idx + 1));
                    let locked = cg.locked || cg.base.is_empty();
                    fields.insert(
                        "title".into(),
                        if locked {
                            "未解锁记忆".into()
                        } else {
                            cg.title.clone()
                        },
                    );
                    fields.insert(
                        "meta".into(),
                        if locked {
                            "达成隐藏结局后解锁".into()
                        } else if state.is_sks_project && cg.is_animated {
                            "动画".into()
                        } else if state.is_sks_project && cg.variants.len() <= 1 {
                            "单张".into()
                        } else {
                            format!("{} 个差分", cg.variants.len().max(1))
                        },
                    );
                    let thumb = if locked {
                        String::new()
                    } else if !cg.thumbnail.is_empty() {
                        cg.thumbnail.clone()
                    } else {
                        cg.base.clone()
                    };
                    let has_thumb = !thumb.is_empty();
                    fields.insert("thumb".into(), thumb);
                    fields.insert("has_thumb".into(), if has_thumb { "true" } else { "" }.into());
                    fields.insert("is_locked".into(), if locked { "true" } else { "" }.into());
                    CustomListItem {
                        id: cg.id.clone(),
                        fields,
                        selected: false,
                        accent_color: None,
                    }
                })
                .collect()
        }
        "gallery_tracks" => {
            let g = &state.gallery;
            g.filtered_music_indices()
                .into_iter()
                .enumerate()
                .filter_map(|(pos, idx)| {
                    let track = g.catalog.music.get(idx)?;
                    let mut fields = BTreeMap::new();
                    fields.insert("index".into(), idx.to_string());
                    fields.insert("id".into(), track.id.clone());
                    fields.insert("number".into(), format!("{:02}", pos + 1));
                    fields.insert("title".into(), track.title.clone());
                    fields.insert("collection".into(), track.collection.clone());
                    fields.insert("cover".into(), track.cover.clone());
                    fields.insert(
                        "duration".into(),
                        if state.is_sks_project {
                            track.id.clone()
                        } else {
                            saki_vm::GalleryState::format_time(track.duration)
                        },
                    );
                    fields.insert(
                        "has_mixes".into(),
                        if track.mixes.len() > 1 { "true" } else { "" }.into(),
                    );
                    let active = g.music_track == Some(idx);
                    fields.insert(
                        "is_playing".into(),
                        if active { "true" } else { "" }.into(),
                    );
                    let accent = if state.is_sks_project {
                        if !state.main_menu_theme_light {
                            [0.349, 0.467, 0.518, 0.92]
                        } else {
                            [0.541, 0.392, 0.325, 0.92]
                        }
                    } else {
                        [0.494, 0.604, 1.0, 0.92]
                    };
                    CustomListItem {
                        id: track.id.clone(),
                        fields,
                        selected: active,
                        accent_color: if state.is_sks_project { None } else { Some(accent) },
                    }
                    .into()
                })
                .collect()
        }
        "gallery_films" => {
            let g = &state.gallery;
            g.catalog
                .films
                .iter()
                .enumerate()
                .map(|(idx, film)| {
                    let mut fields = BTreeMap::new();
                    fields.insert("index".into(), idx.to_string());
                    fields.insert("number".into(), format!("{:02}", idx + 1));
                    fields.insert("title".into(), film.title.clone());
                    fields.insert("collection".into(), film.collection.clone());
                    fields.insert(
                        "duration".into(),
                        if state.is_sks_project {
                            format!(
                                "{} · {}",
                                film.id.to_uppercase(),
                                saki_vm::GalleryState::format_time(film.duration)
                            )
                        } else {
                            saki_vm::GalleryState::format_time(film.duration)
                        },
                    );
                    let has_thumb = !film.thumbnail.is_empty();
                    fields.insert("thumb".into(), film.thumbnail.clone());
                    fields.insert("has_thumb".into(), if has_thumb { "true" } else { "" }.into());
                    CustomListItem {
                        id: film.id.clone(),
                        fields,
                        selected: false,
                        accent_color: None,
                    }
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

pub(crate) fn resolve_pill_label_and_style<'a>(
    tpl: &'a CompiledNode,
    item: &CustomListItem,
) -> (String, &'a NodeVisualStyle) {
    fn find_bound_text<'b>(
        node: &'b CompiledNode,
        item: &CustomListItem,
    ) -> Option<(String, &'b NodeVisualStyle)> {
        if node.tag != "img" {
            if let Some(key) = node.binding.bind.as_deref().and_then(|b| b.strip_prefix("item.")) {
                if let Some(val) = item.fields.get(key) {
                    return Some((val.clone(), &node.style));
                }
            }
        }
        for ch in &node.children {
            if let Some(found) = find_bound_text(ch, item) {
                return Some(found);
            }
        }
        None
    }
    if let Some((text, style)) = find_bound_text(tpl, item) {
        return (text, style);
    }
    let fallback = item
        .fields
        .get("label")
        .or_else(|| item.fields.get("title"))
        .cloned()
        .or_else(|| tpl.static_text.clone())
        .unwrap_or_default();
    (fallback, &tpl.style)
}


pub(crate) fn canonical_screen_id(id: &str) -> &str {
    match id {
        "save" | "load" => "save_load",
        _ => id,
    }
}

pub(crate) fn screen_tab_cache_key(screen_id: &str, state: Option<&UiState>) -> String {
    let canon = canonical_screen_id(screen_id);
    match (canon, state) {
        ("gallery", Some(st)) => format!("{canon}:{}", st.gallery.tab),
        ("settings", Some(st)) => format!("{canon}:{}", st.settings.settings_tab),
        ("help", Some(st)) => format!("{canon}:{}", st.settings.help_tab),
        ("history", Some(st)) => format!("{canon}:{}", st.history_filter),
        ("flowchart", Some(st)) => format!("{canon}:{}", st.flowchart.chapter),
        ("main_menu", Some(st)) => format!(
            "{canon}:{}",
            if st.main_menu_theme_light {
                "light"
            } else {
                "dark"
            }
        ),
        _ => canon.to_string(),
    }
}

pub(crate) fn is_item_vis_expr(vis_expr: &str) -> bool {
    let t = vis_expr.trim();
    t.starts_with("item.") || t.starts_with("!item.")
}

pub(crate) fn screen_has_opaque_ov_panel(scr: &CompiledScreen) -> bool {
    fn walk(nodes: &[CompiledNode]) -> bool {
        for n in nodes {
            if n.classes.iter().any(|c| c == "ov-panel")
                && !n.binding.backdrop_blur
                && n.style.background[3] >= 0.99
                && n.rect[2] >= 1279.0
                && n.rect[3] >= 719.0
            {
                return true;
            }
            if walk(&n.children) {
                return true;
            }
        }
        false
    }
    walk(&scr.nodes)
}

pub(crate) fn eval_visibility(expr: &str, state: &UiState, item: Option<&CustomListItem>) -> bool {
    let trimmed = expr.trim();
    if let Some(item) = item {
        if let Some(neg) = trimmed.strip_prefix("!item.") {
            if neg == "selected" {
                return !item.selected;
            }
            return item
                .fields
                .get(neg)
                .map(|v| v.is_empty() || v == "false")
                .unwrap_or(true);
        }
        if let Some(k) = trimmed.strip_prefix("item.") {
            if k == "selected" {
                return item.selected;
            }
            return item
                .fields
                .get(k)
                .map(|v| !v.is_empty() && v != "false")
                .unwrap_or(false);
        }
    }
    if trimmed == "custom.has_dev_log_file_path" {
        return state
            .custom
            .get("dev_log_file_path")
            .is_some_and(|s| !s.is_empty());
    }
    state.resolve_bool(trimmed)
}

pub(crate) fn interpolate_item_template(raw: &str, item: Option<&CustomListItem>) -> String {
    let Some(item) = item else {
        return raw.to_string();
    };
    let mut out = raw.replace("{{item.id}}", &item.id);
    for (k, v) in &item.fields {
        out = out.replace(&format!("{{{{item.{k}}}}}"), v);
    }
    out
}

pub(crate) fn slider_model_to_command(model: &str, ratio: f32) -> Option<UiCommand> {
    match model {
        "settings.master_volume" => Some(UiCommand::SetVolume {
            channel: "master".into(),
            value: ratio,
        }),
        "settings.music_volume" => Some(UiCommand::SetVolume {
            channel: "music".into(),
            value: ratio,
        }),
        "settings.sound_volume" => Some(UiCommand::SetVolume {
            channel: "sound".into(),
            value: ratio,
        }),
        "settings.voice_volume" => Some(UiCommand::SetVolume {
            channel: "voice".into(),
            value: ratio,
        }),
        // 语速量程 10..=200（ratio >= 0.99 映射为 200 瞬间显示），autoForwardTime 1..=30 秒，dialog_opacity 0.3..=1.0
        "settings.text_cps" => {
            let r = ratio.clamp(0.0, 1.0);
            let cps = if r >= 0.99 { 200.0 } else { 10.0 + r * 190.0 };
            Some(UiCommand::SetTextCps(cps))
        }
        "settings.dialog_opacity" => {
            Some(UiCommand::SetDialogOpacity(0.3 + ratio.clamp(0.0, 1.0) * 0.7))
        }
        "settings.auto_forward_time" => Some(UiCommand::SetAutoForwardTime(1.0 + ratio * 29.0)),
        "gallery.scene_blur" => Some(UiCommand::GallerySetSceneBlur(ratio * 100.0)),
        "gallery.music_seek" => Some(UiCommand::GalleryMusicSeek(ratio)),
        "gallery.music_volume" => Some(UiCommand::GalleryMusicVolume(ratio)),
        "gallery.film_seek" => Some(UiCommand::GalleryFilmSeek(ratio)),
        "gallery.film_volume" => Some(UiCommand::GalleryFilmVolume(ratio)),
        _ => model
            .strip_prefix("settings.char_voice_")
            .or_else(|| model.strip_prefix("custom.voice_"))
            .filter(|s| !s.is_empty())
            .map(|ch| UiCommand::SetCharVoice {
                character: ch.to_string(),
                value: ratio,
            }),
    }
}

pub(crate) fn toggle_model_to_command(model: &str, val: bool) -> Option<UiCommand> {
    match model {
        "settings.fullscreen" => Some(UiCommand::SetFullscreen(val)),
        "settings.skip_unseen" => Some(UiCommand::SetSkipUnseen(val)),
        "settings.mouse_parallax" => Some(UiCommand::SetMouseParallax(val)),
        "settings.punctuation_pause" => Some(UiCommand::SetPunctuationPause(val)),
        "settings.speaker_animation" | "custom.speaker_anim" => {
            Some(UiCommand::SetSpeakerAnimation(val))
        }
        "settings.auto_hide_quick_menu" | "custom.autohide_qm" => {
            Some(UiCommand::SetAutoHideQuickMenu(val))
        }
        "settings.music_enabled" | "custom.music_enabled" => Some(UiCommand::SetMusicEnabled(val)),
        "settings.show_fps" | "custom.show_fps" => Some(UiCommand::SetShowFps(val)),
        "settings.file_logging" | "custom.file_log" => Some(UiCommand::SetFileLogging(val)),
        "main_menu.is_dark" => Some(UiCommand::ToggleMainMenuTheme),
        other => other.strip_prefix("custom.").map(|k| UiCommand::Custom {
            action: format!("toggle:{k}"),
            arg: Some(val.to_string()),
        }),
    }
}

pub(crate) fn screen_has_particle_slot(scr: &CompiledScreen, is_sks_project: bool) -> bool {
    fn walk(nodes: &[CompiledNode], is_root_level: bool, is_sks_project: bool) -> bool {
        for n in nodes {
            if is_sks_project && n.classes.iter().any(|c| c == "mm-fireflies") {
                return true;
            }
            if !is_root_level && n.binding.particles.is_some() {
                return true;
            }
            if walk(&n.children, false, is_sks_project) {
                return true;
            }
        }
        false
    }
    walk(&scr.nodes, true, is_sks_project)
}

#[cfg(test)]
mod tests {
    use super::*;
    use saki_vm::{FlowchartChapterOption, HistoryEntry, SaveSlotInfo};

    #[test]
    fn wave1a_bindings_flowchart_chapters_history_filter_and_save_slots() {
        let mut state = UiState::default();
        state.screen = ActiveScreen::Load;
        state.is_sks_project = true;
        state.flowchart.chapters = vec![
            FlowchartChapterOption {
                id: "prologue".into(),
                label: "序章".into(),
                layout: "cards_row".into(),
                macro_tag: "prologue".into(),
                locked: false,
                index_padded: "01".into(),
                selected: true,
            },
            FlowchartChapterOption {
                id: "part_02".into(),
                label: "？？".into(),
                layout: "cards_grid".into(),
                macro_tag: String::new(),
                locked: true,
                index_padded: "02".into(),
                selected: false,
            },
        ];
        state.history = vec![
            HistoryEntry {
                index: 0,
                speaker: String::new(),
                text: "纯旁白记录".into(),
                voice: None,
                can_jump: true,
                time_label: "刚刚".into(),
            },
            HistoryEntry {
                index: 1,
                speaker: "角色甲".into(),
                text: "一句对白".into(),
                voice: None,
                can_jump: true,
                time_label: "刚刚".into(),
            },
        ];
        state.save_slots = vec![
            SaveSlotInfo {
                slot_id: "1-1".into(),
                page: 1,
                index_in_page: 1,
                exists: true,
                save_name: "第一章".into(),
                excerpt: "摘要".into(),
                timestamp: "2026-12-07 00:00".into(),
                thumbnail_path: None,
                thumbnail_png: None,
                is_legacy: false,
                is_locked: true,
            },
            SaveSlotInfo {
                slot_id: "1-2".into(),
                page: 1,
                index_in_page: 2,
                exists: false,
                save_name: String::new(),
                excerpt: String::new(),
                timestamp: String::new(),
                thumbnail_path: None,
                thumbnail_png: None,
                is_legacy: false,
                is_locked: false,
            },
        ];

        let custom = CustomUiData::default();

        // flowchart_chapters
        let chs = build_list_items("flowchart_chapters", &state, &custom);
        assert_eq!(chs.len(), 2);
        assert_eq!(chs[0].fields.get("index_padded").map(String::as_str), Some("01"));
        assert_eq!(chs[0].fields.get("not_locked").map(String::as_str), Some("true"));
        assert_eq!(
            chs[0].fields.get("action").map(String::as_str),
            Some("flowchart_chapter:prologue")
        );
        assert_eq!(chs[1].fields.get("locked").map(String::as_str), Some("true"));
        assert_eq!(chs[1].fields.get("not_locked").map(String::as_str), Some(""));

        // history filter: all vs dialogue
        let all_h = build_list_items("history", &state, &custom);
        assert_eq!(all_h.len(), 2);
        assert_eq!(all_h[0].fields.get("display_index_padded").map(String::as_str), Some("001"));
        assert_eq!(all_h[0].fields.get("is_monologue").map(String::as_str), Some("true"));
        assert_eq!(all_h[1].fields.get("raw_text").map(String::as_str), Some("一句对白"));
        assert_eq!(all_h[1].fields.get("text").map(String::as_str), Some("「一句对白」"));

        state.history_filter = "dialogue".into();
        let dlg_h = build_list_items("history", &state, &custom);
        assert_eq!(dlg_h.len(), 1);
        assert_eq!(dlg_h[0].id, "1");
        assert_eq!(dlg_h[0].fields.get("display_index_padded").map(String::as_str), Some("002"));
        assert_eq!(dlg_h[0].fields.get("has_speaker").map(String::as_str), Some("true"));
        assert_eq!(dlg_h[0].fields.get("is_monologue").map(String::as_str), Some(""));

        // save_slots formatting
        let slots = build_list_items("save_slots", &state, &custom);
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].fields.get("slot_num_padded").map(String::as_str), Some("01"));
        assert_eq!(slots[0].fields.get("some_tag").map(String::as_str), Some("Some(01)"));
        assert_eq!(slots[0].fields.get("lock_label").map(String::as_str), Some("已锁"));
        assert_eq!(slots[0].fields.get("is_locked").map(String::as_str), Some("true"));
        assert_eq!(slots[0].fields.get("is_empty_in_load").map(String::as_str), Some(""));

        assert_eq!(slots[1].fields.get("slot_num_padded").map(String::as_str), Some("02"));
        assert_eq!(slots[1].fields.get("empty_meta").map(String::as_str), Some("SLOT 02 :: EMPTY"));
        assert_eq!(slots[1].fields.get("lock_label").map(String::as_str), Some("锁定"));
        assert_eq!(slots[1].fields.get("is_empty_in_load").map(String::as_str), Some("true"));
    }
}
