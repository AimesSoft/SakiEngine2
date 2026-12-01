//! 共享舞台调试器状态与 `.rpy` 剧本指令生成器。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use chrono::Local;
use saki_vm::{GameVm, LayeredImageCatalogInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevTab {
    Stage,
    Media,
    Jump,
    Vars,
    Logs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnippetKind {
    Character,
    Background,
    Cg,
    Music,
    Cinematic,
}

#[derive(Debug, Clone)]
pub enum DevToolsAction {
    ApplyBackground {
        name: String,
        lighting: String,
        transition: String,
    },
    ApplyCharacter {
        tag: String,
        attrs: Vec<String>,
        position: String,
        transition: String,
    },
    ClearCharacter(Option<String>),
    ApplyCg {
        name: String,
        transition: String,
    },
    ApplyCinematic {
        clip_id: Option<String>,
        opacity: f32,
    },
    PlayMusic(String),
    StopMusic,
    JumpLabel(String),
    SetVar {
        key: String,
        value: String,
    },
    HotReload,
    CopySnippet(String),
    InsertSnippet {
        snippet: String,
        auto_save_reload: bool,
    },
    CloseDrawer,
}

#[derive(Debug, Clone)]
pub struct DevToolsState {
    pub open: bool,
    pub tab: DevTab,
    pub snippet_kind: SnippetKind,

    // 目录快照（由 sync_from_vm 刷新）
    pub backgrounds: Vec<String>,
    pub bg_idx: usize,
    pub bg_lighting: String, // "none" | "dusk" | "night"

    pub characters: Vec<LayeredImageCatalogInfo>,
    pub char_idx: usize,
    pub char_group_selections: BTreeMap<String, usize>,
    pub char_standalone_selected: BTreeSet<String>,
    pub char_position: String, // "left" | "center" | "right" | "truecenter"
    pub transition: String,    // "none" | "dissolve" | "fade"

    pub cgs: Vec<(String, Vec<String>)>,
    pub cg_group_idx: usize,
    pub cg_variant_idx: usize,

    pub cinematics: Vec<(String, String)>,
    pub active_cinematic: Option<String>,
    pub cinematic_opacity: f32,

    pub music_tracks: Vec<(String, String)>,
    pub music_idx: usize,

    pub labels: Vec<(String, String, usize)>,
    pub vars: Vec<(String, String)>,
    pub selected_var_key: Option<String>,
    pub var_edit_buf: String,
    pub var_input_focused: bool,

    pub logs: Vec<String>,
    pub insert_auto_reload: bool,
    pub script_syntax_sks: bool,
    pub last_status: String,
    pub scroll_offsets: [f32; 5],

    /// 当前舞台上实际可见的角色（`None` 表示场上当前无立绘，但保留 `characters` 候选目录）。
    pub active_stage_char: Option<String>,
    /// 当前舞台上实际可见的 CG（`None` 表示场上当前无 CG，但保留 `cgs` 候选目录）。
    pub active_stage_cg: Option<String>,
    /// 最近一次同步的舞台实况签名，避免每帧重复计算或覆盖用户操作。
    pub last_stage_signature: String,
}

impl Default for DevToolsState {
    fn default() -> Self {
        Self {
            open: false,
            tab: DevTab::Stage,
            snippet_kind: SnippetKind::Character,
            backgrounds: Vec::new(),
            bg_idx: 0,
            bg_lighting: "none".into(),
            characters: Vec::new(),
            char_idx: 0,
            char_group_selections: BTreeMap::new(),
            char_standalone_selected: BTreeSet::new(),
            char_position: "default".into(),
            transition: "dissolve".into(),
            cgs: Vec::new(),
            cg_group_idx: 0,
            cg_variant_idx: 0,
            cinematics: Vec::new(),
            active_cinematic: None,
            cinematic_opacity: 0.36,
            music_tracks: Vec::new(),
            music_idx: 0,
            labels: Vec::new(),
            vars: Vec::new(),
            selected_var_key: None,
            var_edit_buf: String::new(),
            var_input_focused: false,
            logs: Vec::new(),
            insert_auto_reload: true,
            script_syntax_sks: false,
            last_status: String::new(),
            scroll_offsets: [0.0; 5],
            active_stage_char: None,
            active_stage_cg: None,
            last_stage_signature: String::new(),
        }
    }
}

impl DevToolsState {
    pub fn push_log(&mut self, msg: impl Into<String>) {
        let ts = Local::now().format("%H:%M:%S");
        let text = msg.into();
        self.last_status = text.clone();
        self.logs.push(format!("[{ts}] {text}"));
        if self.logs.len() > 200 {
            self.logs.remove(0);
        }
    }

    pub fn sync_from_vm(&mut self, vm: &GameVm) {
        let scripts = vm.list_script_files();
        if !scripts.is_empty() {
            let sks_count = scripts
                .iter()
                .filter(|f| f.to_ascii_lowercase().ends_with(".sks"))
                .count();
            self.script_syntax_sks = sks_count * 2 >= scripts.len();
        }
        self.backgrounds = vm.list_catalog_backgrounds();
        if self.bg_idx >= self.backgrounds.len() {
            self.bg_idx = 0;
        }
        self.characters = vm
            .list_catalog_layered_images()
            .into_iter()
            .filter(|c| {
                let low = c.name.to_ascii_lowercase();
                !(low.starts_with("cg") || low == "hidden_end" || low.starts_with("end"))
            })
            .collect();
        if self.char_idx >= self.characters.len() {
            self.char_idx = 0;
        }
        self.normalize_char_group_selections();

        self.cgs = vm.list_catalog_cgs();
        if self.cg_group_idx >= self.cgs.len() {
            self.cg_group_idx = 0;
            self.cg_variant_idx = 0;
        } else if let Some((_, vars)) = self.cgs.get(self.cg_group_idx) {
            if self.cg_variant_idx >= vars.len() {
                self.cg_variant_idx = 0;
            }
        }

        self.cinematics = vm.list_cinematic_presets();
        self.active_cinematic = vm
            .scene
            .cinematic_video
            .as_ref()
            .filter(|c| c.visible)
            .map(|c| c.clip_id.clone());

        self.music_tracks = vm.list_music_tracks();
        if self.music_idx >= self.music_tracks.len() {
            self.music_idx = 0;
        }

        self.labels = vm.list_labels();
        self.last_stage_signature.clear();
        self.sync_stage_from_vm(vm);
    }

    /// 根据 VM 当前实时场景（背景/光照/立绘/站位/CG/BGM/滤镜/变量）同步舞台调试器状态。
    /// 仅当实况签名变化时更新，且绝不覆盖用户的 `transition` 选项；场上无立绘时置 `active_stage_char = None` 并保留候选目录。
    pub fn sync_stage_from_vm(&mut self, vm: &GameVm) {
        let master_objs = vm
            .scene
            .layers
            .get("master")
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let is_cg_tag = |tag: &str| {
            let low = tag.to_ascii_lowercase();
            low.starts_with("cg")
                || low == "hidden_end"
                || self.cgs.iter().any(|(g, _)| g.eq_ignore_ascii_case(tag))
        };

        let cg_obj = master_objs
            .iter()
            .rfind(|o| !o.hiding && (o.is_cg || is_cg_tag(&o.tag)));

        let bg_obj = master_objs
            .iter()
            .find(|o| !o.hiding && !o.is_cg && !is_cg_tag(&o.tag) && o.tag == "bg")
            .or_else(|| {
                master_objs.iter().find(|o| {
                    !o.hiding
                        && !o.is_cg
                        && !is_cg_tag(&o.tag)
                        && (o.is_scene_bg || o.tag.starts_with("bg_"))
                })
            });

        let visible_chars: Vec<_> = master_objs
            .iter()
            .filter(|o| !o.hiding && !o.is_scene_bg && !o.is_cg && !is_cg_tag(&o.tag))
            .collect();

        let mut sig = String::with_capacity(256);
        let _ = write!(
            sig,
            "g={};pc={};l={:?};m={:?};vf={};",
            vm.ui.in_game as u8,
            vm.current_pc(),
            vm.scene.current_scene_lighting.as_deref(),
            vm.current_music_spec(),
            vm.vars_fingerprint(),
        );
        if let Some(bg) = bg_obj {
            let _ = write!(
                sig,
                "bg={}:{}:{:?};",
                bg.tag,
                bg.attributes.join(" "),
                bg.first_image_path(),
            );
        }
        if let Some(cg) = cg_obj {
            let _ = write!(
                sig,
                "cg={}:{:?}:{:?}:{:?}:{};",
                cg.tag,
                cg.sks_resource_id.as_deref(),
                cg.sks_pose.as_deref(),
                cg.sks_expression.as_deref(),
                cg.attributes.join(" "),
            );
        }
        for ch in &visible_chars {
            let xq = (ch.target_x_fraction() * 1000.0).round() as i32;
            let _ = write!(
                sig,
                "ch={}:{:?}:{:?}:{:?}:{}:{}:{};",
                ch.tag,
                ch.sks_resource_id.as_deref(),
                ch.sks_pose.as_deref(),
                ch.sks_expression.as_deref(),
                ch.attributes.join(" "),
                ch.auto_position as u8,
                xq,
            );
        }
        if let Some(c) = vm.scene.cinematic_video.as_ref().filter(|c| c.visible) {
            let _ = write!(sig, "cv={};", c.clip_id);
        }
        if let Some(f) = vm.scene.scene_filter.as_ref() {
            let _ = write!(sig, "fx={:?}:{:.2};", f.kind, f.intensity);
        }

        if sig == self.last_stage_signature {
            return;
        }
        self.last_stage_signature = sig;

        // 1. 同步背景与时段光照
        let mut derived_lighting = match vm.scene.current_scene_lighting.as_deref() {
            Some("dusk") => "dusk",
            Some("night") => "night",
            _ => "",
        };
        if let Some(bg) = bg_obj {
            let mut candidates: Vec<String> = Vec::new();
            if bg.tag == "bg" && !bg.attributes.is_empty() {
                let joined = bg.attributes.join(" ");
                candidates.push(joined.clone());
                candidates.push(format!("bg {joined}"));
                if let Some(stripped) = joined
                    .strip_suffix(" dusk")
                    .or_else(|| joined.strip_suffix(" night"))
                {
                    candidates.push(format!("bg {stripped}"));
                    candidates.push(stripped.to_string());
                }
                if derived_lighting.is_empty() {
                    let jl = joined.to_ascii_lowercase();
                    if jl.ends_with("-yuu") || jl.ends_with(" dusk") {
                        derived_lighting = "dusk";
                    } else if jl.ends_with("-yoru") || jl.ends_with(" night") {
                        derived_lighting = "night";
                    }
                }
            } else {
                candidates.push(bg.tag.clone());
                if !bg.attributes.is_empty() {
                    candidates.push(format!("{} {}", bg.tag, bg.attributes.join(" ")));
                }
            }
            if let Some(img_path) = bg.first_image_path() {
                if let Some(stem) = std::path::Path::new(img_path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                {
                    candidates.push(stem.to_string());
                    candidates.push(format!("bg {stem}"));
                    if derived_lighting.is_empty() {
                        let sl = stem.to_ascii_lowercase();
                        if sl.ends_with("-yuu") || sl.ends_with("_dusk") {
                            derived_lighting = "dusk";
                        } else if sl.ends_with("-yoru") || sl.ends_with("_night") {
                            derived_lighting = "night";
                        }
                    }
                }
            }
            if let Some(idx) = candidates.iter().find_map(|cand| {
                self.backgrounds
                    .iter()
                    .position(|b| b.eq_ignore_ascii_case(cand))
            }) {
                self.bg_idx = idx;
            }
        }
        self.bg_lighting = if derived_lighting.is_empty() {
            "none".into()
        } else {
            derived_lighting.into()
        };

        // 2. 同步在场立绘角色、图层属性与站位（场上无立绘时置 active_stage_char = None，保留候选目录）
        let active_char = visible_chars.into_iter().max_by_key(|o| o.zorder);
        if let Some(ch_obj) = active_char {
            let matched_idx = if let Some(res_id) = ch_obj.sks_resource_id.as_deref() {
                self.characters
                    .iter()
                    .position(|c| {
                        vm.catalog.sks_characters.get(&c.name).is_some_and(|d| {
                            d.slot_id.as_deref().unwrap_or(d.id.as_str()) == ch_obj.tag
                                && d.resource_id.eq_ignore_ascii_case(res_id)
                        })
                    })
                    .or_else(|| {
                        self.characters.iter().position(|c| {
                            vm.catalog
                                .sks_characters
                                .get(&c.name)
                                .is_some_and(|d| d.resource_id.eq_ignore_ascii_case(res_id))
                        })
                    })
                    .or_else(|| {
                        self.characters
                            .iter()
                            .position(|c| c.name.eq_ignore_ascii_case(res_id))
                    })
            } else {
                self.characters
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(&ch_obj.tag))
            };

            if let Some(ci) = matched_idx {
                self.char_idx = ci;
                self.active_stage_char = Some(self.characters[ci].name.clone());
                self.normalize_char_group_selections();
                self.char_standalone_selected.clear();

                let ch_info = &self.characters[ci];
                if ch_obj.sks_resource_id.is_some() {
                    if let Some(pose_val) = ch_obj.sks_pose.as_deref() {
                        if let Some((_, opts)) = ch_info.groups.iter().find(|(g, _)| g == "pose") {
                            if let Some(pi) = opts.iter().position(|o| o.eq_ignore_ascii_case(pose_val))
                            {
                                self.char_group_selections.insert("pose".into(), pi);
                            }
                        }
                    }
                    if let Some(expr_str) = ch_obj.sks_expression.as_deref() {
                        for tok in expr_str.split_whitespace() {
                            if let Some(sa) = ch_info
                                .standalone_attrs
                                .iter()
                                .find(|s| s.eq_ignore_ascii_case(tok))
                            {
                                self.char_standalone_selected.insert(sa.clone());
                            } else if let Some((_, opts)) =
                                ch_info.groups.iter().find(|(g, _)| g == "expr")
                            {
                                if let Some(ei) =
                                    opts.iter().position(|o| o.eq_ignore_ascii_case(tok))
                                {
                                    self.char_group_selections.insert("expr".into(), ei);
                                }
                            }
                        }
                    }
                } else {
                    for (gname, opts) in &ch_info.groups {
                        if let Some(idx) = opts.iter().position(|o| {
                            ch_obj.attributes.iter().any(|a| a.eq_ignore_ascii_case(o))
                        }) {
                            self.char_group_selections.insert(gname.clone(), idx);
                        }
                    }
                    for attr in &ch_obj.attributes {
                        if let Some(sa) = ch_info
                            .standalone_attrs
                            .iter()
                            .find(|s| s.eq_ignore_ascii_case(attr))
                        {
                            self.char_standalone_selected.insert(sa.clone());
                        }
                    }
                }
            } else {
                self.active_stage_char = Some(ch_obj.tag.clone());
            }

            let x_frac = ch_obj.target_x_fraction();
            self.char_position = if ch_obj.auto_position {
                "default".into()
            } else if (x_frac - 0.25).abs() <= 0.08 {
                "left".into()
            } else if (x_frac - 0.75).abs() <= 0.08 {
                "right".into()
            } else if (x_frac - 0.5).abs() <= 0.05 {
                "center".into()
            } else {
                "default".into()
            };
        } else {
            self.active_stage_char = None;
        }

        // 3. 同步在场 CG
        if let Some(cg) = cg_obj {
            let cg_id = cg.sks_resource_id.as_deref().unwrap_or(&cg.tag);
            if let Some(gi) = self.cgs.iter().position(|(g, _)| {
                g.eq_ignore_ascii_case(cg_id) || g.eq_ignore_ascii_case(&cg.tag)
            }) {
                let vars = &self.cgs[gi].1;
                let mut candidates = Vec::new();
                if let (Some(p), Some(e)) =
                    (cg.sks_pose.as_deref(), cg.sks_expression.as_deref())
                {
                    candidates.push(format!("{cg_id} {p} {e}"));
                }
                if let Some(e) = cg.sks_expression.as_deref() {
                    candidates.push(format!("{cg_id} {e}"));
                }
                if let Some(p) = cg.sks_pose.as_deref() {
                    candidates.push(format!("{cg_id} {p}"));
                }
                if !cg.attributes.is_empty() {
                    candidates.push(format!("{} {}", cg_id, cg.attributes.join(" ")));
                    for a in &cg.attributes {
                        candidates.push(format!("{cg_id} {a}"));
                    }
                }
                candidates.push(cg_id.to_string());

                let vi = candidates
                    .iter()
                    .find_map(|c| vars.iter().position(|v| v.eq_ignore_ascii_case(c)))
                    .unwrap_or(0);
                self.cg_group_idx = gi;
                self.cg_variant_idx = vi;
                self.active_stage_cg = vars.get(vi).cloned().or_else(|| Some(cg_id.to_string()));
            } else {
                self.active_stage_cg = Some(cg_id.to_string());
            }
        } else {
            self.active_stage_cg = None;
        }

        // 4. 同步后期滤镜、BGM 与运行时变量
        self.active_cinematic = vm
            .scene
            .cinematic_video
            .as_ref()
            .filter(|c| c.visible)
            .map(|c| c.clip_id.clone());

        if let Some(spec) = vm.current_music_spec() {
            let spec_stem = std::path::Path::new(spec)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(spec);
            if let Some(mi) = self.music_tracks.iter().position(|(p, _)| {
                let p_stem = std::path::Path::new(p)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(p);
                p.eq_ignore_ascii_case(spec)
                    || p.to_ascii_lowercase().ends_with(&spec.to_ascii_lowercase())
                    || p_stem.eq_ignore_ascii_case(spec_stem)
            }) {
                self.music_idx = mi;
            }
        }

        self.refresh_vars_from_vm(vm);
    }

    pub fn refresh_vars_from_vm(&mut self, vm: &GameVm) {
        self.vars = vm.list_vars();
    }

    pub fn normalize_char_group_selections(&mut self) {
        let Some(ch) = self.characters.get(self.char_idx) else {
            self.char_group_selections.clear();
            self.char_standalone_selected.clear();
            return;
        };
        let valid_groups: BTreeSet<String> = ch.groups.iter().map(|(g, _)| g.clone()).collect();
        self.char_group_selections
            .retain(|k, _| valid_groups.contains(k));
        for (gname, attrs) in &ch.groups {
            let entry = self.char_group_selections.entry(gname.clone()).or_insert(0);
            if *entry >= attrs.len() {
                *entry = 0;
            }
        }
        let valid_extras: BTreeSet<String> = ch.standalone_attrs.iter().cloned().collect();
        self.char_standalone_selected
            .retain(|a| valid_extras.contains(a));
    }

    pub fn active_character_tag(&self) -> Option<&str> {
        self.characters.get(self.char_idx).map(|c| c.name.as_str())
    }

    pub fn active_character_attrs(&self) -> Vec<String> {
        let Some(ch) = self.characters.get(self.char_idx) else {
            return Vec::new();
        };
        let mut attrs = Vec::new();
        for (gname, list) in &ch.groups {
            if list.is_empty() {
                continue;
            }
            let idx = self
                .char_group_selections
                .get(gname)
                .copied()
                .unwrap_or(0)
                .min(list.len() - 1);
            let attr = &list[idx];
            if !attr.ends_with("_none") && attr != "none" {
                attrs.push(attr.clone());
            }
        }
        for extra in &self.char_standalone_selected {
            attrs.push(extra.clone());
        }
        attrs
    }

    pub fn active_background_name(&self) -> Option<&str> {
        self.backgrounds.get(self.bg_idx).map(String::as_str)
    }

    pub fn active_cg_name(&self) -> Option<&str> {
        self.cgs
            .get(self.cg_group_idx)
            .and_then(|(_, vars)| vars.get(self.cg_variant_idx))
            .map(String::as_str)
    }

    pub fn active_music_path(&self) -> Option<&str> {
        self.music_tracks
            .get(self.music_idx)
            .map(|(p, _)| p.as_str())
    }

    pub fn tab_index(&self) -> usize {
        match self.tab {
            DevTab::Stage => 0,
            DevTab::Media => 1,
            DevTab::Jump => 2,
            DevTab::Vars => 3,
            DevTab::Logs => 4,
        }
    }
}

/// 按当前项目/打开文件的脚本格式自动生成 `.rpy` 或 `.sks` 指令。
pub fn generate_script_snippet(state: &DevToolsState) -> String {
    if state.script_syntax_sks {
        generate_sks_snippet(state)
    } else {
        generate_rpy_snippet(state)
    }
}

/// 根据当前舞台调试器状态生成可直接复制/插入 `.sks` 剧本的演出指令。
pub fn generate_sks_snippet(state: &DevToolsState) -> String {
    let with_suffix = match state.transition.as_str() {
        "dissolve" => " with diss",
        "fade" => " with fade",
        "wipe" => " with wipe",
        "blink" => " with blink",
        "pixel" => " with pixel",
        _ => "",
    };

    match state.snippet_kind {
        SnippetKind::Character => {
            if let Some(tag) = state.active_character_tag() {
                let attrs = state.active_character_attrs();
                let mut cmd = format!("show {tag}");
                if !attrs.is_empty() {
                    cmd.push(' ');
                    cmd.push_str(&attrs.join(" "));
                }
                if !state.char_position.is_empty()
                    && state.char_position != "keep"
                    && state.char_position != "default"
                {
                    cmd.push_str(" at ");
                    cmd.push_str(&state.char_position);
                }
                cmd
            } else {
                "// 未选中立绘角色".into()
            }
        }
        SnippetKind::Background => {
            if let Some(bg) = state.active_background_name() {
                let clean = bg.strip_prefix("bg ").unwrap_or(bg);
                format!("scene {clean}{with_suffix}")
            } else {
                "scene #000000".into()
            }
        }
        SnippetKind::Cg => {
            if let Some(cg) = state.active_cg_name() {
                format!("cg {cg}{with_suffix}")
            } else {
                "// 未选中 CG".into()
            }
        }
        SnippetKind::Music => {
            if let Some(path) = state.active_music_path() {
                let stem = std::path::Path::new(path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(path);
                format!("play music {stem}")
            } else {
                "stop music".into()
            }
        }
        SnippetKind::Cinematic => {
            if let Some(clip) = &state.active_cinematic {
                format!("fx {clip}")
            } else {
                "fx none".into()
            }
        }
    }
}

/// 根据当前舞台调试器状态生成可直接复制/插入剧本的标准 `.rpy` 演出指令。
pub fn generate_rpy_snippet(state: &DevToolsState) -> String {
    let with_suffix = match state.transition.as_str() {
        "dissolve" => " with dissolve",
        "fade" => " with fade",
        _ => "",
    };

    match state.snippet_kind {
        SnippetKind::Character => {
            if let Some(tag) = state.active_character_tag() {
                let attrs = state.active_character_attrs();
                let mut cmd = format!("show {tag}");
                if !attrs.is_empty() {
                    cmd.push(' ');
                    cmd.push_str(&attrs.join(" "));
                }
                if !state.char_position.is_empty()
                    && state.char_position != "keep"
                    && state.char_position != "default"
                {
                    cmd.push_str(" at ");
                    cmd.push_str(&state.char_position);
                }
                cmd.push_str(with_suffix);
                cmd
            } else {
                "# 未选中立绘角色".into()
            }
        }
        SnippetKind::Background => {
            if let Some(bg) = state.active_background_name() {
                let mut cmd = format!("scene {bg}");
                if matches!(state.bg_lighting.as_str(), "dusk" | "night")
                    && !bg.split_whitespace().any(|t| t == state.bg_lighting)
                {
                    cmd.push(' ');
                    cmd.push_str(&state.bg_lighting);
                }
                cmd.push_str(with_suffix);
                cmd
            } else {
                "scene black".into()
            }
        }
        SnippetKind::Cg => {
            if let Some(cg) = state.active_cg_name() {
                format!("scene {cg}{with_suffix}")
            } else {
                "# 未选中 CG".into()
            }
        }
        SnippetKind::Music => {
            if let Some(path) = state.active_music_path() {
                format!("play music \"{path}\" fadein 0.5")
            } else {
                "stop music fadeout 0.5".into()
            }
        }
        SnippetKind::Cinematic => {
            if let Some(clip) = &state.active_cinematic {
                format!(
                    "$ cinematic_video_show(\"{clip}\", opacity={:.2})",
                    state.cinematic_opacity
                )
            } else {
                "$ cinematic_video_clear()".into()
            }
        }
    }
}

/// 统一执行舞台调试操作并返回简短反馈文案（供 `saki_runtime` 与 `saki_launcher` 共享）。
pub fn apply_devtools_action(
    action: &DevToolsAction,
    vm: &mut GameVm,
    state: &mut DevToolsState,
) -> Option<String> {
    match action {
        DevToolsAction::ApplyBackground {
            name,
            lighting,
            transition,
        } => {
            vm.dev_set_background(name, Some(lighting.as_str()), Some(transition.as_str()));
            let msg = format!("已切换背景: {name} (光照={lighting})");
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::ApplyCharacter {
            tag,
            attrs,
            position,
            transition,
        } => {
            vm.dev_set_character(tag, attrs, Some(position.as_str()), Some(transition.as_str()));
            let msg = format!("已切换立绘: {tag} {}", attrs.join(" "));
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::ClearCharacter(tag) => {
            vm.dev_clear_character(tag.as_deref());
            let msg = match tag {
                Some(t) => format!("已隐藏立绘: {t}"),
                None => "已清空舞台角色立绘".into(),
            };
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::ApplyCg { name, transition } => {
            vm.dev_set_cg(name, Some(transition.as_str()));
            let msg = format!("已切换 CG: {name}");
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::ApplyCinematic { clip_id, opacity } => {
            vm.dev_set_cinematic(clip_id.as_deref(), *opacity);
            state.active_cinematic = clip_id.clone();
            let msg = match clip_id {
                Some(id) => format!("已启用后期滤镜: {id}"),
                None => "已关闭后期滤镜".into(),
            };
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::PlayMusic(path) => {
            vm.dev_play_music(Some(path.as_str()));
            let msg = format!("播放 BGM: {path}");
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::StopMusic => {
            vm.dev_play_music(None);
            let msg = "已停止 BGM".to_string();
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::JumpLabel(label) => {
            if vm.jump_to_label(label) {
                state.refresh_vars_from_vm(vm);
                let msg = format!("已跳转至 label {label}");
                state.push_log(msg.clone());
                Some(msg)
            } else {
                let msg = format!("未找到 label: {label}");
                state.push_log(msg.clone());
                Some(msg)
            }
        }
        DevToolsAction::SetVar { key, value } => {
            vm.dev_set_var(key, value);
            state.refresh_vars_from_vm(vm);
            let msg = format!("已设置变量 {key} = {value}");
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::HotReload => match vm.reload_scripts_preserving_position() {
            Ok(rep) => {
                state.sync_from_vm(vm);
                let loc = match (&rep.file, rep.line) {
                    (Some(f), Some(l)) => format!("{f}:{l}"),
                    _ => "主菜单".into(),
                };
                let msg = format!(
                    "热重载完成：{} 个脚本 ({}) @ {loc}",
                    rep.reloaded_files, rep.matched_by
                );
                state.push_log(msg.clone());
                Some(msg)
            }
            Err(e) => {
                let msg = format!("热重载失败: {e}");
                state.push_log(msg.clone());
                Some(msg)
            }
        },
        DevToolsAction::CloseDrawer => {
            state.open = false;
            None
        }
        DevToolsAction::CopySnippet(_) | DevToolsAction::InsertSnippet { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_generation_formats_clean_rpy_statements() {
        let mut st = DevToolsState::default();
        st.characters.push(LayeredImageCatalogInfo {
            name: "hero".into(),
            groups: vec![
                ("base".into(), vec!["base1".into(), "base2".into()]),
                ("expr".into(), vec!["normal".into(), "smile".into()]),
            ],
            standalone_attrs: vec!["blush".into(), "tears".into()],
        });
        st.char_group_selections.insert("base".into(), 1);
        st.char_group_selections.insert("expr".into(), 1);
        st.char_standalone_selected.insert("blush".into());
        st.char_position = "center".into();
        st.transition = "dissolve".into();
        st.snippet_kind = SnippetKind::Character;
        assert_eq!(
            generate_rpy_snippet(&st),
            "show hero base2 smile blush at center with dissolve"
        );

        st.backgrounds.push("bg home".into());
        st.bg_lighting = "dusk".into();
        st.snippet_kind = SnippetKind::Background;
        assert_eq!(generate_rpy_snippet(&st), "scene bg home dusk with dissolve");

        st.music_tracks
            .push(("assets/music/theme.mp3".into(), "主题曲".into()));
        st.snippet_kind = SnippetKind::Music;
        assert_eq!(
            generate_rpy_snippet(&st),
            "play music \"assets/music/theme.mp3\" fadein 0.5"
        );

        st.script_syntax_sks = true;
        st.snippet_kind = SnippetKind::Background;
        assert_eq!(generate_script_snippet(&st), "scene home with diss");
        st.snippet_kind = SnippetKind::Music;
        assert_eq!(generate_script_snippet(&st), "play music theme");
    }

    #[test]
    fn sks_project_sync_stage_from_vm_tracks_live_progress_and_preserves_transition() {
        let Some(raw) = std::env::var_os("SAKI_TEST_SKS_PROJECT") else {
            return;
        };
        let project = std::path::PathBuf::from(raw);
        if !project.join("GameScript").is_dir() {
            return;
        }
        let save_dir =
            std::env::temp_dir().join(format!("saki_dev_sync_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&save_dir);
        let mut vm = GameVm::load_project(
            project,
            Box::new(saki_assets::LocalSaveStorage::new(save_dir.clone()).unwrap()),
        )
        .expect("load SKS project");

        let mut st = DevToolsState::default();
        st.transition = "none".into();
        st.sync_from_vm(&vm);
        assert!(!st.backgrounds.is_empty());
        assert!(!st.characters.is_empty());
        assert!(!st.cgs.is_empty());
        assert_eq!(st.active_stage_char, None);
        assert_eq!(st.active_stage_cg, None);
        assert_eq!(st.transition, "none");

        // 注入角色与带 -yuu 后缀的背景，验证实时同步背景、光照、角色与站位，同时保留用户 transition
        vm.dev_set_character(
            "x",
            &["pose2".into(), "happy".into()],
            Some("left"),
            Some("none"),
        );
        vm.dev_set_background("bamboo", Some("dusk"), Some("none"));
        st.sync_stage_from_vm(&vm);

        assert_eq!(st.transition, "none", "sync_stage_from_vm 不得覆盖用户转场偏好");
        assert_eq!(st.active_background_name(), Some("bamboo-yuu"));
        assert_eq!(st.bg_lighting, "dusk");
        assert_eq!(st.active_stage_char.as_deref(), Some("x"));
        assert_eq!(st.active_character_tag(), Some("x"));
        assert_eq!(st.char_position, "left");
        assert!(
            st.active_character_attrs().contains(&"pose2".to_string())
                && st.active_character_attrs().contains(&"happy".to_string()),
            "应同步当前角色的 pose 与表情: {:?}",
            st.active_character_attrs()
        );

        // 清空角色后，active_stage_char 置 None，但仍保留 characters 候选目录以便再次点刷新立绘
        vm.dev_clear_character(None);
        st.sync_stage_from_vm(&vm);
        assert_eq!(st.active_stage_char, None);
        assert!(!st.characters.is_empty());
        assert!(st.active_character_tag().is_some());

        // 切换 CG 后，active_stage_cg 实时同步对应分组与差分
        vm.dev_set_cg("cg_cp1_1 happy", Some("none"));
        st.sync_stage_from_vm(&vm);
        assert_eq!(st.active_stage_cg.as_deref(), Some("cg_cp1_1 happy"));
        assert_eq!(st.active_cg_name(), Some("cg_cp1_1 happy"));

        let _ = std::fs::remove_dir_all(&save_dir);
    }
}
