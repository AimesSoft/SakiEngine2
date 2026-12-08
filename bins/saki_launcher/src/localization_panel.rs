//! 工作台右侧独立「多语言」可视化编辑器面板。
//!
//! 核心能力：
//! - 扫描项目 `GameScript/` 下全部 `.sks` 剧本文件（忽略 `configs.sks` 等配置，`characters.sks` 独立归入「角色名」固定入口）；
//! - 顶部提供「台词 / 角色名」固定视图切换：角色名入口按默认语种原文自动分组多别名，支持整组批量同步与展开单独覆写；
//! - 卡片式展示原文（`default_lang`）与各目标语种单行纯文本输入框（强制 `TextRenderOptions::plain()` + BCP-47 `locl` 字形特性）；
//! - 实时走 `saki_script::locale` 校验与无损回写，保存时执行磁盘原文冲突检测 + 临时文件原子 rename 写回。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use saki_app::{AppKey, AppModifiers, copy_to_clipboard, paste_from_clipboard};
use saki_renderer::{TextureKey, UiDrawCommand};
#[cfg(test)]
use saki_script::locale::add_language_slot_to_quoted;
use saki_script::locale::{
    ALL_SCRIPT_LANGUAGES, DEFAULT_SCRIPT_LANGUAGE, SksLineKind, bcp47_locale_for_lang,
    detect_used_languages, extract_localized_value, language_display_name, language_short_label,
    normalize_language_tag, normalize_localized_input_slashes, parse_sks_localizable_line,
    replace_line_localized_value,
};
use saki_ui_native::text::{TextEngine, TextRenderOptions};

const FONT_UI: &str = "PingFang SC";
const PAGE_SIZE: usize = 20;
const TOOLBAR_H: f32 = 56.0;
const TOOLBAR_ROW_H: f32 = 28.0;

// 暖纸 + 矿物青 + 0px 建筑线框色板（与 launcher_ui_src/style.css 保持一致，作为默认值）
const COL_BG: [f32; 4] = [0.980, 0.973, 0.949, 1.0]; // #FAF8F2
const COL_BAR: [f32; 4] = [0.957, 0.945, 0.910, 1.0]; // #F4F1E8
const COL_CARD: [f32; 4] = [0.980, 0.973, 0.949, 1.0]; // #FAF8F2
const COL_CARD_HEAD: [f32; 4] = [0.937, 0.925, 0.886, 1.0]; // #EFECE2
const COL_CARD_EXEC: [f32; 4] = [0.886, 0.937, 0.945, 1.0]; // #E2EFF1
const COL_HOVER: [f32; 4] = [0.902, 0.933, 0.929, 1.0]; // #E6EEED
const COL_SAND: [f32; 4] = [0.937, 0.925, 0.886, 1.0]; // #EFECE2
const COL_BORDER: [f32; 4] = [0.835, 0.816, 0.765, 1.0]; // #D5D0C3
const COL_INK: [f32; 4] = [0.169, 0.271, 0.247, 1.0]; // #2B453F
const COL_ACCENT: [f32; 4] = [0.243, 0.573, 0.659, 1.0]; // #3E92A8
const COL_ACCENT_DARK: [f32; 4] = [0.173, 0.447, 0.510, 1.0]; // #2C7282
const COL_ACCENT_HOVER: [f32; 4] = [0.137, 0.361, 0.412, 1.0]; // #235C69
const COL_TEXT_BRIGHT: [f32; 4] = [0.118, 0.208, 0.188, 1.0]; // #1E3530
const COL_TEXT: [f32; 4] = [0.286, 0.369, 0.349, 1.0]; // #495E59
const COL_MUTED: [f32; 4] = [0.478, 0.529, 0.510, 1.0]; // #7A8782
const COL_WHITE: [f32; 4] = [0.980, 0.973, 0.949, 1.0]; // #FAF8F2
const COL_ERR_BG: [f32; 4] = [0.965, 0.922, 0.910, 1.0]; // #F6EBE8
const COL_ERR_TEXT: [f32; 4] = [0.541, 0.227, 0.208, 1.0]; // #8A3A35
const COL_WARN_DOT: [f32; 4] = [0.761, 0.482, 0.220, 1.0]; // #C27B38
const COL_SEL_BG: [f32; 4] = [0.243, 0.573, 0.659, 0.24];
const COL_IME_BG: [f32; 4] = [0.243, 0.573, 0.659, 0.16];
const COL_SCROLL_THUMB: [f32; 4] = [0.722, 0.690, 0.612, 1.0]; // #B8B09C

/// 多语言编辑器面板动态色板（默认 Classic Light 暖纸 + 矿物青）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalizationPalette {
    pub bg: [f32; 4],
    pub bar: [f32; 4],
    pub card: [f32; 4],
    pub card_head: [f32; 4],
    pub card_exec: [f32; 4],
    pub hover: [f32; 4],
    pub sand: [f32; 4],
    pub border: [f32; 4],
    pub ink: [f32; 4],
    pub accent: [f32; 4],
    pub accent_dark: [f32; 4],
    pub accent_hover: [f32; 4],
    pub text_bright: [f32; 4],
    pub text: [f32; 4],
    pub muted: [f32; 4],
    pub surface: [f32; 4],
    pub on_accent: [f32; 4],
    pub err_bg: [f32; 4],
    pub err_text: [f32; 4],
    pub warn_dot: [f32; 4],
    pub sel_bg: [f32; 4],
    pub ime_bg: [f32; 4],
    pub scroll_thumb: [f32; 4],
}

impl Default for LocalizationPalette {
    fn default() -> Self {
        Self {
            bg: COL_BG,
            bar: COL_BAR,
            card: COL_CARD,
            card_head: COL_CARD_HEAD,
            card_exec: COL_CARD_EXEC,
            hover: COL_HOVER,
            sand: COL_SAND,
            border: COL_BORDER,
            ink: COL_INK,
            accent: COL_ACCENT,
            accent_dark: COL_ACCENT_DARK,
            accent_hover: COL_ACCENT_HOVER,
            text_bright: COL_TEXT_BRIGHT,
            text: COL_TEXT,
            muted: COL_MUTED,
            surface: COL_WHITE,
            on_accent: COL_WHITE,
            err_bg: COL_ERR_BG,
            err_text: COL_ERR_TEXT,
            warn_dot: COL_WARN_DOT,
            sel_bg: COL_SEL_BG,
            ime_bg: COL_IME_BG,
            scroll_thumb: COL_SCROLL_THUMB,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocPanelEvent {
    /// 跳转到指定脚本文件的 1-based 行号（供舞台/代码编辑器联动）。
    JumpToLine(String, usize),
    /// 在代码编辑器中打开指定文件并跳转到 1-based 行号（用于 `characters.sks` 等非可执行配置）。
    OpenInEditor(String, usize),
    /// 已原子保存的磁盘路径列表。
    Saved(Vec<PathBuf>),
    /// 顶部/全局轻提示消息。
    Toast(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocViewMode {
    Story,
    Characters,
}

#[derive(Debug, Clone)]
pub struct LocWorkspaceFile {
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub original_disk: String,
    pub lines: Vec<String>,
    pub dirty: bool,
    pub eol: String,
    trailing_newline: bool,
}

impl LocWorkspaceFile {
    fn from_raw(rel_path: String, abs_path: PathBuf, raw: String) -> Self {
        let eol = if raw.contains("\r\n") {
            "\r\n".to_string()
        } else {
            "\n".to_string()
        };
        let (lines, trailing_newline) = split_lines_lossless(&raw);
        Self {
            rel_path,
            abs_path,
            original_disk: raw,
            lines,
            dirty: false,
            eol,
            trailing_newline,
        }
    }

    /// 按原文件换行符与末尾换行约定无损重组全文。
    pub fn raw_text(&self) -> String {
        join_lines_lossless(&self.lines, &self.eol, self.trailing_newline)
    }

    fn apply_external_buffer(&mut self, buffer_text: &str) {
        self.eol = if buffer_text.contains("\r\n") {
            "\r\n".to_string()
        } else if buffer_text.contains('\n') {
            "\n".to_string()
        } else {
            self.eol.clone()
        };
        let (lines, trailing_newline) = split_lines_lossless(buffer_text);
        self.lines = lines;
        self.trailing_newline = trailing_newline;
        self.dirty = self.raw_text() != self.original_disk;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocEntryKind {
    Dialogue,
    Narration,
    MenuOption,
}

#[derive(Debug, Clone)]
pub struct LocEntry {
    pub rel_path: String,
    pub line_idx: usize,
    pub kind: LocEntryKind,
    pub speaker_alias: Option<String>,
    pub raw_quoted_range: Range<usize>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct LocCharacterSpeaker {
    pub alias: String,
    pub rel_path: String,
    pub line_idx: usize,
}

#[derive(Debug, Clone)]
pub struct LocCharacterGroup {
    pub id: usize,
    pub aliases: Vec<String>,
    pub first_line_idx: usize,
    pub is_empty_name: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InputTarget {
    EntryText {
        file_idx: usize,
        entry_idx: usize,
        lang: &'static str,
    },
    CharacterGroup {
        group_id: usize,
        lang: &'static str,
    },
    CharacterAlias {
        alias: String,
        lang: &'static str,
    },
}

#[derive(Debug, Clone)]
struct ActiveInput {
    target: InputTarget,
    text: String,
    cursor: usize,
    anchor: Option<usize>,
    scroll_x: f32,
    ime_preedit: String,
    error: Option<String>,
    box_rect: [f32; 4],
    char_x_offsets: Vec<f32>,
    measured_text: String,
    measured_lang: &'static str,
    pending_click_x: Option<f32>,
    last_click_time: Option<Instant>,
    last_click_pos: [f32; 2],
    dragging: bool,
    need_scroll_cursor: bool,
}

impl ActiveInput {
    fn new(target: InputTarget, initial_text: String, box_rect: [f32; 4], click_x: Option<f32>) -> Self {
        let len = initial_text.chars().count();
        Self {
            target,
            text: initial_text,
            cursor: len,
            anchor: None,
            scroll_x: 0.0,
            ime_preedit: String::new(),
            error: None,
            box_rect,
            char_x_offsets: Vec::new(),
            measured_text: String::new(),
            measured_lang: "",
            pending_click_x: click_x,
            last_click_time: Some(Instant::now()),
            last_click_pos: [click_x.unwrap_or(0.0), box_rect[1]],
            dragging: click_x.is_some(),
            need_scroll_cursor: true,
        }
    }

    fn target_lang(&self) -> &'static str {
        match self.target {
            InputTarget::EntryText { lang, .. }
            | InputTarget::CharacterGroup { lang, .. }
            | InputTarget::CharacterAlias { lang, .. } => lang,
        }
    }

    fn selection_range(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        if a == self.cursor {
            None
        } else if a < self.cursor {
            Some((a, self.cursor))
        } else {
            Some((self.cursor, a))
        }
    }

    fn selected_text(&self) -> Option<String> {
        let (s, e) = self.selection_range()?;
        Some(self.text.chars().skip(s).take(e - s).collect())
    }

    fn ensure_offsets(&mut self, text_engine: &mut TextEngine, pixel_scale: [f32; 2]) {
        let lang = self.target_lang();
        if self.measured_text == self.text
            && self.measured_lang == lang
            && self.char_x_offsets.len() == self.text.chars().count() + 1
        {
            return;
        }
        let opts = plain_opts_for_lang(lang);
        let char_count = self.text.chars().count();
        let mut offsets = Vec::with_capacity(char_count + 1);
        offsets.push(0.0);
        for (byte_end, ch) in self.text.char_indices() {
            let end = byte_end + ch.len_utf8();
            let w = text_engine.measure_text_width_with_opts(
                &self.text[..end],
                FONT_UI,
                11.5,
                pixel_scale,
                opts,
            );
            offsets.push(w);
        }
        self.char_x_offsets = offsets;
        self.measured_text = self.text.clone();
        self.measured_lang = lang;
    }

    fn hit_char_from_x(&self, abs_x: f32) -> usize {
        if self.char_x_offsets.is_empty() {
            return self.text.chars().count();
        }
        let rel_x = (abs_x - (self.box_rect[0] + 6.0) + self.scroll_x).max(0.0);
        for i in 0..self.char_x_offsets.len().saturating_sub(1) {
            let mid = (self.char_x_offsets[i] + self.char_x_offsets[i + 1]) * 0.5;
            if rel_x < mid {
                return i;
            }
        }
        self.char_x_offsets.len().saturating_sub(1)
    }

    fn ensure_cursor_visible(&mut self) {
        let inner_w = (self.box_rect[2] - 12.0).max(24.0);
        let total_w = self.char_x_offsets.last().copied().unwrap_or(0.0);
        let cx = self
            .char_x_offsets
            .get(self.cursor)
            .copied()
            .unwrap_or(total_w);
        let max_sx = (total_w - inner_w + 10.0).max(0.0);
        if cx < self.scroll_x + 4.0 {
            self.scroll_x = (cx - 8.0).clamp(0.0, max_sx);
        } else if cx > self.scroll_x + inner_w - 6.0 {
            self.scroll_x = (cx - inner_w + 10.0).clamp(0.0, max_sx);
        } else {
            self.scroll_x = self.scroll_x.clamp(0.0, max_sx);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenDropdown {
    FileSelect,
    AddLanguage,
}

#[derive(Debug, Clone)]
enum HitKind {
    SwitchViewMode(LocViewMode),
    ToggleFileDropdown,
    SelectFile(usize),
    ToggleShowEmptyChars,
    ToggleCharGroupExpand(usize),
    JumpToCharacter(String),
    OpenInEditor {
        rel_path: String,
        line_1based: usize,
    },
    LocateCurrent,
    SaveAll,
    ToggleLangVisible(&'static str),
    ToggleAddLangDropdown,
    AddLanguage(&'static str),
    PrevPage,
    NextPage,
    CardHeader {
        rel_path: String,
        line_1based: usize,
    },
    FocusInput {
        target: InputTarget,
        initial_text: String,
        rect: [f32; 4],
    },
    ScrollTrack,
    DismissStatus,
}

#[derive(Debug, Clone)]
struct Hit {
    rect: [f32; 4],
    clip: Option<[f32; 4]>,
    kind: HitKind,
}

pub struct LocalizationPanel {
    project_root: Option<PathBuf>,
    default_lang: &'static str,
    view_mode: LocViewMode,
    files: Vec<LocWorkspaceFile>,
    entries_by_file: Vec<Vec<LocEntry>>,
    character_file: Option<LocWorkspaceFile>,
    speakers: BTreeMap<String, LocCharacterSpeaker>,
    character_groups: Vec<LocCharacterGroup>,
    expanded_char_groups: BTreeSet<usize>,
    show_empty_characters: bool,
    languages: Vec<&'static str>,
    visible_langs: Vec<&'static str>,
    current_file_idx: usize,
    page: usize,
    char_page: usize,
    current_exec_loc: Option<(String, usize)>,
    last_followed_exec_loc: Option<(String, usize)>,
    pending_scroll_to_entry: Option<usize>,
    pending_scroll_to_char_group: Option<usize>,

    active_input: Option<ActiveInput>,
    open_dropdown: Option<OpenDropdown>,
    dropdown_scroll_y: f32,
    dropdown_max_scroll: f32,
    dropdown_rect: Option<[f32; 4]>,

    scroll_y: f32,
    char_scroll_y: f32,
    max_scroll: f32,
    dragging_scrollbar: bool,
    scrollbar_drag_offset: f32,
    scrollbar_track_rect: [f32; 4],
    scrollbar_thumb_rect: [f32; 4],

    pointer: [f32; 2],
    last_rect: [f32; 4],
    list_rect: [f32; 4],
    hits: Vec<Hit>,
    status_error: Option<String>,
    status_info: Option<String>,
    palette: LocalizationPalette,
}

impl Default for LocalizationPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalizationPanel {
    pub fn new() -> Self {
        Self {
            project_root: None,
            default_lang: DEFAULT_SCRIPT_LANGUAGE,
            view_mode: LocViewMode::Story,
            files: Vec::new(),
            entries_by_file: Vec::new(),
            character_file: None,
            speakers: BTreeMap::new(),
            character_groups: Vec::new(),
            expanded_char_groups: BTreeSet::new(),
            show_empty_characters: false,
            languages: vec![DEFAULT_SCRIPT_LANGUAGE],
            visible_langs: vec![DEFAULT_SCRIPT_LANGUAGE],
            current_file_idx: 0,
            page: 0,
            char_page: 0,
            current_exec_loc: None,
            last_followed_exec_loc: None,
            pending_scroll_to_entry: None,
            pending_scroll_to_char_group: None,
            active_input: None,
            open_dropdown: None,
            dropdown_scroll_y: 0.0,
            dropdown_max_scroll: 0.0,
            dropdown_rect: None,
            scroll_y: 0.0,
            char_scroll_y: 0.0,
            max_scroll: 0.0,
            dragging_scrollbar: false,
            scrollbar_drag_offset: 0.0,
            scrollbar_track_rect: [0.0; 4],
            scrollbar_thumb_rect: [0.0; 4],
            pointer: [0.0; 2],
            last_rect: [0.0; 4],
            list_rect: [0.0; 4],
            hits: Vec::new(),
            status_error: None,
            status_info: None,
            palette: LocalizationPalette::default(),
        }
    }

    pub fn set_palette(&mut self, palette: LocalizationPalette) {
        self.palette = palette;
    }

    #[allow(dead_code)]
    pub fn palette(&self) -> LocalizationPalette {
        self.palette
    }

    /// 扫描指定项目的 `GameScript/` 目录，构建可本地化剧情文件列表、`characters.sks` 角色分组与已使用语种。
    pub fn load_project(&mut self, project_root: &Path, default_lang: &str) {
        self.project_root = Some(project_root.to_path_buf());
        self.default_lang = normalize_language_tag(default_lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE);
        self.view_mode = LocViewMode::Story;
        self.files.clear();
        self.entries_by_file.clear();
        self.character_file = None;
        self.speakers.clear();
        self.character_groups.clear();
        self.expanded_char_groups.clear();
        self.show_empty_characters = false;
        self.current_file_idx = 0;
        self.page = 0;
        self.char_page = 0;
        self.scroll_y = 0.0;
        self.char_scroll_y = 0.0;
        self.max_scroll = 0.0;
        self.active_input = None;
        self.open_dropdown = None;
        self.dropdown_scroll_y = 0.0;
        self.pending_scroll_to_entry = None;
        self.pending_scroll_to_char_group = None;
        self.current_exec_loc = None;
        self.last_followed_exec_loc = None;
        self.status_error = None;
        self.status_info = None;

        let gs_dir = project_root.join("GameScript");
        if gs_dir.is_dir() {
            let mut abs_paths = Vec::new();
            collect_sks_files(&gs_dir, &mut abs_paths);
            abs_paths.sort();

            let mut story_pairs: Vec<(LocWorkspaceFile, Vec<LocEntry>)> = Vec::new();
            for abs in abs_paths {
                let rel = abs
                    .strip_prefix(project_root)
                    .unwrap_or(&abs)
                    .to_string_lossy()
                    .replace('\\', "/");
                let Ok(raw) = fs::read_to_string(&abs) else {
                    continue;
                };
                let ws_file = LocWorkspaceFile::from_raw(rel.clone(), abs, raw);
                if is_characters_sks_path(&rel) {
                    self.speakers = parse_speakers_from_file(&ws_file);
                    self.character_groups =
                        build_character_groups(&ws_file, &self.speakers, self.default_lang);
                    self.character_file = Some(ws_file);
                    continue;
                }
                if is_config_sks_path(&rel) {
                    continue;
                }
                let entries = parse_story_entries(&ws_file);
                if !entries.is_empty() {
                    story_pairs.push((ws_file, entries));
                }
            }

            story_pairs.sort_by(|(a, _), (b, _)| {
                story_file_rank(&a.rel_path)
                    .cmp(&story_file_rank(&b.rel_path))
                    .then_with(|| a.rel_path.cmp(&b.rel_path))
            });

            for (file, entries) in story_pairs {
                self.files.push(file);
                self.entries_by_file.push(entries);
            }
        }

        self.rebuild_languages(true);
    }

    /// 将右侧代码编辑器中尚未落盘的文本缓冲区同步到多语言面板内存。
    pub fn sync_open_editor_buffer(&mut self, rel_path: &str, buffer_text: &str) {
        let norm = normalize_rel(rel_path);
        if let Some(ref mut ch_file) = self.character_file {
            if rel_path_matches(&ch_file.rel_path, &norm) {
                if ch_file.raw_text() != buffer_text {
                    ch_file.apply_external_buffer(buffer_text);
                    self.speakers = parse_speakers_from_file(ch_file);
                    self.character_groups =
                        build_character_groups(ch_file, &self.speakers, self.default_lang);
                    self.expanded_char_groups.clear();
                    self.clamp_page();
                    self.rebuild_languages(false);
                    self.refresh_active_input_from_model();
                }
                return;
            }
        }
        if let Some(file_idx) = self.find_file_index(&norm) {
            if self.files[file_idx].raw_text() != buffer_text {
                self.files[file_idx].apply_external_buffer(buffer_text);
                self.entries_by_file[file_idx] = parse_story_entries(&self.files[file_idx]);
                self.clamp_page();
                self.rebuild_languages(false);
                self.refresh_active_input_from_model();
            }
        }
    }

    /// 从磁盘重新加载单个 `.sks` 文件并清除其脏标记。
    pub fn reload_file_from_disk(&mut self, rel_path: &str) {
        let norm = normalize_rel(rel_path);
        if let Some(ref mut ch_file) = self.character_file {
            if rel_path_matches(&ch_file.rel_path, &norm) {
                if let Ok(raw) = fs::read_to_string(&ch_file.abs_path) {
                    *ch_file = LocWorkspaceFile::from_raw(
                        ch_file.rel_path.clone(),
                        ch_file.abs_path.clone(),
                        raw,
                    );
                    self.speakers = parse_speakers_from_file(ch_file);
                    self.character_groups =
                        build_character_groups(ch_file, &self.speakers, self.default_lang);
                    self.expanded_char_groups.clear();
                    self.clamp_page();
                    self.rebuild_languages(false);
                    self.refresh_active_input_from_model();
                }
                return;
            }
        }
        if let Some(file_idx) = self.find_file_index(&norm) {
            let abs = self.files[file_idx].abs_path.clone();
            let rel = self.files[file_idx].rel_path.clone();
            if let Ok(raw) = fs::read_to_string(&abs) {
                self.files[file_idx] = LocWorkspaceFile::from_raw(rel, abs, raw);
                self.entries_by_file[file_idx] = parse_story_entries(&self.files[file_idx]);
                self.clamp_page();
                self.rebuild_languages(false);
                self.refresh_active_input_from_model();
            }
        }
    }

    /// 从磁盘重新加载 `characters.sks`（如果已加载）。
    pub fn reload_character_file_from_disk(&mut self) {
        if let Some(rel) = self.character_file.as_ref().map(|f| f.rel_path.clone()) {
            self.reload_file_from_disk(&rel);
        }
    }

    /// 记录当前游戏虚拟机执行所在的脚本文件与 1-based 行号。
    pub fn set_current_exec_location(&mut self, loc: Option<(&str, usize)>) {
        self.current_exec_loc = loc.map(|(p, ln)| (normalize_rel(p), ln.max(1)));
    }

    /// 当剧情推进到新位置（尤其是跨脚本切换）且面板处于空闲剧情视图时，
    /// 静默自动切换到当前执行脚本与对应页码/卡片；若用户正在输入或展开下拉框则暂缓并在空闲后补同步。
    pub fn follow_exec_location_if_idle(&mut self) -> bool {
        if self.current_exec_loc == self.last_followed_exec_loc {
            return false;
        }
        let Some((ref rel, line_1based)) = self.current_exec_loc.clone() else {
            self.last_followed_exec_loc = None;
            return false;
        };
        if self.view_mode != LocViewMode::Story
            || self.active_input.is_some()
            || self.open_dropdown.is_some()
        {
            return false;
        }
        let Some(file_idx) = self.find_file_index(rel) else {
            self.last_followed_exec_loc = self.current_exec_loc.clone();
            return false;
        };
        let prev_file_idx = self.current_file_idx;
        let prev_page = self.page;
        self.current_file_idx = file_idx;
        let entries = &self.entries_by_file[file_idx];
        if entries.is_empty() {
            self.page = 0;
            self.scroll_y = 0.0;
            self.pending_scroll_to_entry = None;
        } else {
            let target_idx = entries
                .iter()
                .position(|e| e.line_idx + 1 == line_1based)
                .or_else(|| entries.iter().rposition(|e| e.line_idx + 1 <= line_1based))
                .unwrap_or(0);
            self.page = target_idx / PAGE_SIZE;
            self.pending_scroll_to_entry = Some(target_idx % PAGE_SIZE);
        }
        self.last_followed_exec_loc = self.current_exec_loc.clone();
        prev_file_idx != self.current_file_idx
            || prev_page != self.page
            || self.pending_scroll_to_entry.is_some()
    }

    /// 自动切换到当前游戏执行所在文件/页码并滚动卡片列表到对应句子。
    pub fn locate_current(&mut self) {
        let Some((ref rel, line_1based)) = self.current_exec_loc.clone() else {
            self.status_info = Some("当前暂无运行中的脚本执行位置".into());
            return;
        };
        let Some(file_idx) = self.find_file_index(rel) else {
            self.status_info = Some(format!("未在多语言列表中找到脚本: {rel}"));
            return;
        };
        self.view_mode = LocViewMode::Story;
        self.current_file_idx = file_idx;
        let entries = &self.entries_by_file[file_idx];
        if entries.is_empty() {
            self.page = 0;
            self.scroll_y = 0.0;
            self.last_followed_exec_loc = self.current_exec_loc.clone();
            return;
        }
        let target_idx = entries
            .iter()
            .position(|e| e.line_idx + 1 == line_1based)
            .or_else(|| entries.iter().rposition(|e| e.line_idx + 1 <= line_1based))
            .unwrap_or(0);
        self.page = target_idx / PAGE_SIZE;
        self.pending_scroll_to_entry = Some(target_idx % PAGE_SIZE);
        self.active_input = None;
        self.open_dropdown = None;
        self.last_followed_exec_loc = self.current_exec_loc.clone();
        self.status_info = Some(format!(
            "已定位到 {} 第 {} 行",
            short_script_rel(&self.files[file_idx].rel_path),
            entries[target_idx].line_idx + 1
        ));
    }

    pub fn is_dirty(&self) -> bool {
        self.character_file.as_ref().is_some_and(|f| f.dirty)
            || self.files.iter().any(|f| f.dirty)
    }

    pub fn dirty_file_count(&self) -> usize {
        let mut count = self.files.iter().filter(|f| f.dirty).count();
        if self.character_file.as_ref().is_some_and(|f| f.dirty) {
            count += 1;
        }
        count
    }

    /// 返回内存中指定相对路径文件的完整文本（供外部代码编辑器同步刷新）。
    #[allow(dead_code)]
    pub fn file_raw_text(&self, rel_path: &str) -> Option<String> {
        let norm = normalize_rel(rel_path);
        if let Some(ref ch_file) = self.character_file {
            if rel_path_matches(&ch_file.rel_path, &norm) {
                return Some(ch_file.raw_text());
            }
        }
        let idx = self.find_file_index(&norm)?;
        Some(self.files[idx].raw_text())
    }

    /// 保存全部脏文件（写盘前先比对磁盘原始内容防外部冲突，随后写 `.loc_<ts>.tmp` 原子 rename 覆盖）。
    pub fn save_all(&mut self) -> Result<Vec<PathBuf>, String> {
        if let Some(ref active) = self.active_input {
            if let Some(ref err) = active.error {
                return Err(format!("当前输入框存在未修正错误，请先修正：{err}"));
            }
        }

        let mut dirty_indices: Vec<usize> = self
            .files
            .iter()
            .enumerate()
            .filter_map(|(i, f)| f.dirty.then_some(i))
            .collect();
        let ch_dirty = self.character_file.as_ref().is_some_and(|f| f.dirty);

        if dirty_indices.is_empty() && !ch_dirty {
            return Ok(Vec::new());
        }

        // 第一阶段：全部待写文件先校验磁盘是否被外部修改，任一冲突立即中止，绝不半写。
        if ch_dirty {
            if let Some(ref ch) = self.character_file {
                verify_disk_unmodified(ch)?;
            }
        }
        for &idx in &dirty_indices {
            verify_disk_unmodified(&self.files[idx])?;
        }

        // 第二阶段：临时文件 + rename 原子覆盖。
        let ts_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut saved_paths = Vec::new();
        let mut seq = 0usize;

        if ch_dirty {
            if let Some(ref mut ch) = self.character_file {
                atomic_write_workspace_file(ch, ts_nanos, seq)?;
                saved_paths.push(ch.abs_path.clone());
                seq += 1;
            }
        }
        for idx in dirty_indices.drain(..) {
            let file = &mut self.files[idx];
            atomic_write_workspace_file(file, ts_nanos, seq)?;
            saved_paths.push(file.abs_path.clone());
            seq += 1;
        }

        self.status_error = None;
        self.status_info = Some(format!("已安全保存 {} 个文件", saved_paths.len()));
        Ok(saved_paths)
    }

    pub fn is_focused(&self) -> bool {
        self.active_input.is_some()
    }

    pub fn clear_focus(&mut self) {
        if let Some(active) = self.active_input.take() {
            if active.error.is_some() {
                self.status_error = None;
            }
        }
    }

    pub fn is_hovered(&self) -> bool {
        point_in_rect(self.pointer[0], self.pointer[1], self.last_rect)
            || self
                .dropdown_rect
                .is_some_and(|r| point_in_rect(self.pointer[0], self.pointer[1], r))
    }

    /// 供外层或测试主动开启一个新语种（加入语种列表并默认勾选展示）。
    pub fn add_language(&mut self, lang: &str) -> bool {
        let Some(norm) = normalize_language_tag(lang) else {
            return false;
        };
        if !self.languages.contains(&norm) {
            self.languages.push(norm);
            sort_languages_canonical(&mut self.languages);
        }
        if !self.visible_langs.contains(&norm) {
            self.visible_langs.push(norm);
            sort_languages_canonical(&mut self.visible_langs);
        }
        true
    }

    /// 使用 `add_language_slot_to_quoted` 为当前打开文件的所有条目批量补齐缺失语种槽位 `/<lang> /`。
    #[cfg(test)]
    pub fn add_language_slots_to_current_file(&mut self, lang: &str) -> usize {
        let Some(norm) = normalize_language_tag(lang) else {
            return 0;
        };
        self.add_language(norm);
        if self.files.is_empty() {
            return 0;
        }
        let file_idx = self.current_file_idx.min(self.files.len() - 1);
        let default_lang = self.default_lang;
        let mut updated_count = 0usize;
        let entries = self.entries_by_file[file_idx].clone();
        let file = &mut self.files[file_idx];

        for entry in &entries {
            let line = &file.lines[entry.line_idx];
            let Some(parsed) = parse_sks_localizable_line(line) else {
                continue;
            };
            let prefix = &line[parsed.prefix_bytes];
            let quoted_inner = &line[parsed.quote_open_byte + 1..parsed.quote_close_byte];
            let suffix = &line[parsed.suffix_bytes];
            let new_inner = add_language_slot_to_quoted(quoted_inner, norm, default_lang);
            if new_inner != quoted_inner {
                file.lines[entry.line_idx] = format!("{prefix}\"{new_inner}\"{suffix}");
                updated_count += 1;
            }
        }
        if updated_count > 0 {
            file.dirty = file.raw_text() != file.original_disk;
            self.entries_by_file[file_idx] = parse_story_entries(file);
            self.refresh_active_input_from_model();
        }
        updated_count
    }

    pub fn current_file_rel_path(&self) -> Option<&str> {
        self.files.get(self.current_file_idx).map(|f| f.rel_path.as_str())
    }

    pub fn view_mode(&self) -> LocViewMode {
        self.view_mode
    }

    pub fn set_view_mode(&mut self, mode: LocViewMode) {
        if self.view_mode != mode {
            self.view_mode = mode;
            self.active_input = None;
            self.open_dropdown = None;
        }
    }

    /// 切换到「角色名」视图并滚动到指定 alias 所属的角色分组。
    pub fn jump_to_character_alias(&mut self, alias: &str) {
        let Some(group) = self
            .character_groups
            .iter()
            .find(|g| g.aliases.iter().any(|a| a == alias))
            .cloned()
        else {
            self.status_info = Some(format!("角色 {alias} 未在 characters.sks 中定义"));
            return;
        };
        if group.is_empty_name {
            self.show_empty_characters = true;
        }
        self.view_mode = LocViewMode::Characters;
        let visible_indices = self.visible_character_group_indices();
        if let Some(pos) = visible_indices
            .iter()
            .position(|&idx| self.character_groups[idx].id == group.id)
        {
            self.char_page = pos / PAGE_SIZE;
            self.pending_scroll_to_char_group = Some(pos % PAGE_SIZE);
        } else {
            self.char_page = 0;
            self.char_scroll_y = 0.0;
        }
        self.active_input = None;
        self.open_dropdown = None;
    }

    #[cfg(test)]
    pub fn languages(&self) -> &[&'static str] {
        &self.languages
    }

    #[cfg(test)]
    pub fn visible_languages(&self) -> &[&'static str] {
        &self.visible_langs
    }

    #[cfg(test)]
    pub fn character_groups(&self) -> &[LocCharacterGroup] {
        &self.character_groups
    }

    pub fn speaker_display_name(&self, alias: &str, lang: &str) -> Option<String> {
        let sp = self.speakers.get(alias)?;
        let ch_file = self.character_file.as_ref()?;
        let line = ch_file.lines.get(sp.line_idx)?;
        let parsed = parse_sks_localizable_line(line)?;
        let inner = &line[parsed.quote_open_byte + 1..parsed.quote_close_byte];
        Some(extract_localized_value(inner, lang, self.default_lang))
    }

    fn character_group_by_id(&self, group_id: usize) -> Option<&LocCharacterGroup> {
        self.character_groups.iter().find(|g| g.id == group_id)
    }

    /// 返回角色分组在指定语种下的代表值与是否组内多别名取值不一致。
    fn character_group_value_state(&self, group_id: usize, lang: &str) -> Option<(String, bool)> {
        let group = self.character_group_by_id(group_id)?;
        let mut first: Option<String> = None;
        let mut divergent = false;
        for alias in &group.aliases {
            let val = self.speaker_display_name(alias, lang).unwrap_or_default();
            if let Some(ref f) = first {
                if *f != val {
                    divergent = true;
                }
            } else {
                first = Some(val);
            }
        }
        Some((first.unwrap_or_default(), divergent))
    }

    fn visible_character_group_indices(&self) -> Vec<usize> {
        self.character_groups
            .iter()
            .enumerate()
            .filter_map(|(idx, g)| (self.show_empty_characters || !g.is_empty_name).then_some(idx))
            .collect()
    }

    fn empty_character_group_count(&self) -> usize {
        self.character_groups.iter().filter(|g| g.is_empty_name).count()
    }

    fn active_scroll_y(&self) -> f32 {
        match self.view_mode {
            LocViewMode::Story => self.scroll_y,
            LocViewMode::Characters => self.char_scroll_y,
        }
    }

    fn active_scroll_y_mut(&mut self) -> &mut f32 {
        match self.view_mode {
            LocViewMode::Story => &mut self.scroll_y,
            LocViewMode::Characters => &mut self.char_scroll_y,
        }
    }

    pub fn entry_value(&self, file_idx: usize, entry_idx: usize, lang: &str) -> Option<String> {
        let entry = self.entries_by_file.get(file_idx)?.get(entry_idx)?;
        let line = self.files.get(file_idx)?.lines.get(entry.line_idx)?;
        let inner = line.get(entry.raw_quoted_range.clone())?;
        Some(extract_localized_value(inner, lang, self.default_lang))
    }

    pub fn on_pointer_move(&mut self, x: f32, y: f32) {
        self.pointer = [x, y];
        if self.dragging_scrollbar && self.max_scroll > 0.0 {
            let track_h = (self.scrollbar_track_rect[3] - self.scrollbar_thumb_rect[3]).max(1.0);
            let rel_y = (y - self.scrollbar_track_rect[1] - self.scrollbar_drag_offset)
                .clamp(0.0, track_h);
            let max_s = self.max_scroll;
            *self.active_scroll_y_mut() = (rel_y / track_h) * max_s;
            return;
        }
        if let Some(ref mut active) = self.active_input {
            if active.dragging {
                let idx = active.hit_char_from_x(x);
                if active.anchor.is_none() {
                    active.anchor = Some(active.cursor);
                }
                active.cursor = idx;
                active.need_scroll_cursor = true;
            }
        }
    }

    pub fn on_pointer_down(&mut self, x: f32, y: f32) -> (bool, Vec<LocPanelEvent>) {
        self.pointer = [x, y];
        let mut events = Vec::new();

        // 1. 优先拦截已展开下拉菜单浮层与外部点击收起
        if self.open_dropdown.is_some() {
            if let Some(hit) = self.hit_test_dropdown(x, y).cloned() {
                let consumed = self.handle_hit(hit, x, &mut events);
                return (consumed, events);
            }
            let in_dd = self
                .dropdown_rect
                .is_some_and(|r| point_in_rect(x, y, r));
            if in_dd {
                return (true, events);
            }
            // 点击在下拉外部或再次点击同一触发按钮：收起下拉；点击另一触发按钮则直接切换
            let clicked_same_trigger = self.hit_test(x, y).is_some_and(|h| {
                matches!(
                    (&self.open_dropdown, &h.kind),
                    (Some(OpenDropdown::FileSelect), HitKind::ToggleFileDropdown)
                        | (Some(OpenDropdown::AddLanguage), HitKind::ToggleAddLangDropdown)
                )
            });
            let clicked_other_trigger = self.hit_test(x, y).is_some_and(|h| {
                matches!(
                    (&self.open_dropdown, &h.kind),
                    (Some(OpenDropdown::FileSelect), HitKind::ToggleAddLangDropdown)
                        | (Some(OpenDropdown::AddLanguage), HitKind::ToggleFileDropdown)
                )
            });
            self.open_dropdown = None;
            if clicked_same_trigger || !clicked_other_trigger {
                return (true, events);
            }
        }

        if !point_in_rect(x, y, self.last_rect) {
            self.clear_focus();
            return (false, events);
        }

        // 2. 滚动条拖拽命中
        if self.max_scroll > 0.0 && point_in_rect(x, y, self.scrollbar_thumb_rect) {
            self.dragging_scrollbar = true;
            self.scrollbar_drag_offset = y - self.scrollbar_thumb_rect[1];
            return (true, events);
        }
        if self.max_scroll > 0.0 && point_in_rect(x, y, self.scrollbar_track_rect) {
            let ratio = ((y - self.scrollbar_track_rect[1] - self.scrollbar_thumb_rect[3] * 0.5)
                / (self.scrollbar_track_rect[3] - self.scrollbar_thumb_rect[3]).max(1.0))
            .clamp(0.0, 1.0);
            let max_s = self.max_scroll;
            *self.active_scroll_y_mut() = ratio * max_s;
            return (true, events);
        }

        // 3. 普通控件命中
        let Some(hit) = self.hit_test(x, y).cloned() else {
            self.clear_focus();
            return (true, events);
        };
        if !matches!(hit.kind, HitKind::FocusInput { .. }) {
            self.clear_focus();
        }
        let consumed = self.handle_hit(hit, x, &mut events);
        (consumed, events)
    }

    pub fn on_pointer_up(&mut self) {
        self.dragging_scrollbar = false;
        if let Some(ref mut active) = self.active_input {
            active.dragging = false;
            if active.anchor == Some(active.cursor) {
                active.anchor = None;
            }
        }
    }

    pub fn on_scroll(&mut self, delta_y: f32) -> bool {
        if self.open_dropdown == Some(OpenDropdown::FileSelect) {
            if let Some(dr) = self.dropdown_rect {
                if point_in_rect(self.pointer[0], self.pointer[1], dr) {
                    self.dropdown_scroll_y = (self.dropdown_scroll_y - delta_y * 32.0)
                        .clamp(0.0, self.dropdown_max_scroll);
                    return true;
                }
            }
        }
        if !point_in_rect(self.pointer[0], self.pointer[1], self.list_rect) {
            return false;
        }
        let max_s = self.max_scroll;
        let next = (self.active_scroll_y() - delta_y * 42.0).clamp(0.0, max_s);
        *self.active_scroll_y_mut() = next;
        true
    }

    pub fn on_key(
        &mut self,
        key: AppKey,
        modifiers: AppModifiers,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> (bool, Vec<LocPanelEvent>) {
        let mut events = Vec::new();
        let cmd = modifiers.super_key || modifiers.ctrl;

        if cmd && matches!(&key, AppKey::Char(c) if c.eq_ignore_ascii_case("s")) {
            match self.save_all() {
                Ok(paths) if !paths.is_empty() => {
                    events.push(LocPanelEvent::Toast(format!(
                        "已保存 {} 个多语言文件",
                        paths.len()
                    )));
                    events.push(LocPanelEvent::Saved(paths));
                }
                Ok(_) => {
                    events.push(LocPanelEvent::Toast("没有需要保存的多语言修改".into()));
                }
                Err(err) => {
                    self.status_error = Some(err.clone());
                    events.push(LocPanelEvent::Toast(err));
                }
            }
            return (true, events);
        }

        if self.active_input.is_none() {
            if matches!(key, AppKey::Escape) && self.open_dropdown.is_some() {
                self.open_dropdown = None;
                return (true, events);
            }
            return (false, events);
        }

        match key {
            AppKey::Escape => {
                if self.open_dropdown.is_some() {
                    self.open_dropdown = None;
                } else {
                    self.clear_focus();
                }
                return (true, events);
            }
            AppKey::Enter => {
                self.clear_focus();
                return (true, events);
            }
            AppKey::Tab => {
                self.focus_adjacent_input(modifiers.shift);
                return (true, events);
            }
            _ => {}
        }

        let mut text_changed = false;
        {
            let active = self.active_input.as_mut().expect("checked is_some");
            active.ensure_offsets(text, pixel_scale);
            let len = active.text.chars().count();
            match key {
                AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("a") => {
                    active.anchor = Some(0);
                    active.cursor = len;
                    active.need_scroll_cursor = true;
                }
                AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("c") => {
                    if let Some(sel) = active.selected_text() {
                        let _ = copy_to_clipboard(&sel);
                    }
                }
                AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("x") => {
                    if let Some(sel) = active.selected_text() {
                        let _ = copy_to_clipboard(&sel);
                        delete_active_selection(active);
                        text_changed = true;
                    }
                }
                AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("v") => {
                    if let Some(clip) = paste_from_clipboard() {
                        let clean = clip.trim_end_matches(['\r', '\n']);
                        if !clean.is_empty() || active.selection_range().is_some() {
                            insert_into_active(active, clean);
                            text_changed = true;
                        }
                    }
                }
                AppKey::Backspace => {
                    if active.selection_range().is_some() {
                        delete_active_selection(active);
                        text_changed = true;
                    } else if active.cursor > 0 {
                        let remove_at = active.cursor - 1;
                        active.text = remove_char_at(&active.text, remove_at);
                        active.cursor = remove_at;
                        active.anchor = None;
                        text_changed = true;
                    }
                }
                AppKey::Delete => {
                    if active.selection_range().is_some() {
                        delete_active_selection(active);
                        text_changed = true;
                    } else if active.cursor < len {
                        active.text = remove_char_at(&active.text, active.cursor);
                        active.anchor = None;
                        text_changed = true;
                    }
                }
                AppKey::Left => {
                    if cmd {
                        move_active_cursor(active, 0, modifiers.shift);
                    } else if !modifiers.shift && active.selection_range().is_some() {
                        let (s, _) = active.selection_range().unwrap();
                        active.cursor = s;
                        active.anchor = None;
                        active.need_scroll_cursor = true;
                    } else {
                        move_active_cursor(active, active.cursor.saturating_sub(1), modifiers.shift);
                    }
                }
                AppKey::Right => {
                    if cmd {
                        move_active_cursor(active, len, modifiers.shift);
                    } else if !modifiers.shift && active.selection_range().is_some() {
                        let (_, e) = active.selection_range().unwrap();
                        active.cursor = e;
                        active.anchor = None;
                        active.need_scroll_cursor = true;
                    } else {
                        move_active_cursor(active, (active.cursor + 1).min(len), modifiers.shift);
                    }
                }
                AppKey::Home => move_active_cursor(active, 0, modifiers.shift),
                AppKey::End => move_active_cursor(active, len, modifiers.shift),
                _ => {}
            }
            active.ensure_offsets(text, pixel_scale);
            active.ensure_cursor_visible();
        }

        if text_changed {
            self.commit_active_input_to_model();
        }
        (true, events)
    }

    pub fn on_text_commit(&mut self, committed: &str) -> bool {
        let Some(ref mut active) = self.active_input else {
            return false;
        };
        active.ime_preedit.clear();
        if committed.is_empty() || committed.chars().all(|c| c.is_control()) {
            return true;
        }
        insert_into_active(active, committed);
        self.commit_active_input_to_model();
        true
    }

    pub fn on_ime_preedit(&mut self, preedit: &str) {
        if let Some(ref mut active) = self.active_input {
            active.ime_preedit = preedit.to_string();
            active.need_scroll_cursor = true;
        }
    }

    pub fn render(
        &mut self,
        rect: [f32; 4],
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> Vec<UiDrawCommand> {
        self.last_rect = rect;
        self.hits.clear();
        self.dropdown_rect = None;
        let mut cmds = Vec::new();
        let [rx, ry, rw, rh] = rect;

        // 主背景底板
        push_quad(&mut cmds, rect, self.palette.bg, [0.0; 4], 0.0);

        // 1. 顶部双行工具栏 (56px = 28 + 28)
        self.render_toolbar(&mut cmds, rect, text, pixel_scale);

        // 2. 底部错误/状态条（有错误或提示时占用最底部 24px）
        let banner_h = if self.status_error.is_some() || self.status_info.is_some() {
            24.0
        } else {
            0.0
        };
        let list_rect = [
            rx,
            ry + TOOLBAR_H,
            rw,
            (rh - TOOLBAR_H - banner_h).max(40.0),
        ];
        self.list_rect = list_rect;

        // 3. 中部卡片列表区
        match self.view_mode {
            LocViewMode::Story => self.render_card_list(&mut cmds, list_rect, text, pixel_scale),
            LocViewMode::Characters => {
                self.render_character_list(&mut cmds, list_rect, text, pixel_scale)
            }
        }

        // 4. 底部状态/错误提示条
        if banner_h > 0.0 {
            let banner_rect = [rx, ry + rh - banner_h, rw, banner_h];
            self.render_status_banner(&mut cmds, banner_rect, text, pixel_scale);
        }

        // 5. 最后绘制下拉菜单浮层（保证绝对置顶且不被 list_rect 裁剪）
        if let Some(dd) = self.open_dropdown {
            self.render_dropdown(&mut cmds, dd, rect, text, pixel_scale);
        }

        cmds
    }
}

// ==================== 内部渲染与交互实现 ====================

impl LocalizationPanel {
    fn render_toolbar(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        rect: [f32; 4],
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        let [rx, ry, rw, _] = rect;
        push_quad(cmds, [rx, ry, rw, TOOLBAR_H], self.palette.bar, [0.0; 4], 0.0);
        // 第 1 行与第 2 行分隔线 & 工具栏底线
        push_quad(cmds, [rx, ry + TOOLBAR_ROW_H - 1.0, rw, 1.0], self.palette.border, [0.0; 4], 0.0);
        push_quad(cmds, [rx, ry + TOOLBAR_H - 1.0, rw, 1.0], self.palette.ink, [0.0; 4], 0.0);

        // --- 第 1 行：[ 台词 | 角色名 ] 固定入口 + 上下文操作 + 保存 ---
        let row1_y = ry + 3.0;
        let seg_story_w = 42.0;
        let seg_chars_w = 56.0;
        let seg_story_r = [rx + 8.0, row1_y, seg_story_w, 22.0];
        let seg_chars_r = [seg_story_r[0] + seg_story_w - 1.0, row1_y, seg_chars_w, 22.0];

        let story_active = self.view_mode == LocViewMode::Story;
        let chars_active = self.view_mode == LocViewMode::Characters;
        let story_dirty = self.files.iter().any(|f| f.dirty);
        let chars_dirty = self.character_file.as_ref().is_some_and(|f| f.dirty);

        // 「台词」分段按钮
        let story_hov = point_in_rect(self.pointer[0], self.pointer[1], seg_story_r);
        push_quad(
            cmds,
            seg_story_r,
            if story_active {
                self.palette.card_exec
            } else if story_hov {
                self.palette.hover
            } else {
                self.palette.sand
            },
            self.palette.ink,
            1.0,
        );
        if story_active {
            push_quad(
                cmds,
                [seg_story_r[0], seg_story_r[1], seg_story_r[2], 2.5],
                self.palette.accent,
                [0.0; 4],
                0.0,
            );
        }
        if story_dirty {
            push_quad(
                cmds,
                [seg_story_r[0] + 4.0, seg_story_r[1] + 8.5, 4.0, 4.0],
                self.palette.warn_dot,
                [0.0; 4],
                0.0,
            );
        }
        push_text(
            cmds,
            text,
            "台词",
            [
                seg_story_r[0] + if story_dirty { 6.0 } else { 0.0 },
                seg_story_r[1],
                seg_story_r[2] - if story_dirty { 6.0 } else { 0.0 },
                seg_story_r[3],
            ],
            10.8,
            if story_active { 600 } else { 500 },
            "center",
            if story_active { self.palette.text_bright } else { self.palette.text },
            pixel_scale,
            TextRenderOptions::plain(),
        );
        self.hits.push(Hit {
            rect: seg_story_r,
            clip: None,
            kind: HitKind::SwitchViewMode(LocViewMode::Story),
        });

        // 「角色名」分段按钮
        let chars_hov = point_in_rect(self.pointer[0], self.pointer[1], seg_chars_r);
        push_quad(
            cmds,
            seg_chars_r,
            if chars_active {
                self.palette.card_exec
            } else if chars_hov {
                self.palette.hover
            } else {
                self.palette.sand
            },
            self.palette.ink,
            1.0,
        );
        if chars_active {
            push_quad(
                cmds,
                [seg_chars_r[0], seg_chars_r[1], seg_chars_r[2], 2.5],
                self.palette.accent,
                [0.0; 4],
                0.0,
            );
        }
        if chars_dirty {
            push_quad(
                cmds,
                [seg_chars_r[0] + 4.0, seg_chars_r[1] + 8.5, 4.0, 4.0],
                self.palette.warn_dot,
                [0.0; 4],
                0.0,
            );
        }
        push_text(
            cmds,
            text,
            "角色名",
            [
                seg_chars_r[0] + if chars_dirty { 6.0 } else { 0.0 },
                seg_chars_r[1],
                seg_chars_r[2] - if chars_dirty { 6.0 } else { 0.0 },
                seg_chars_r[3],
            ],
            10.8,
            if chars_active { 600 } else { 500 },
            "center",
            if chars_active { self.palette.text_bright } else { self.palette.text },
            pixel_scale,
            TextRenderOptions::plain(),
        );
        self.hits.push(Hit {
            rect: seg_chars_r,
            clip: None,
            kind: HitKind::SwitchViewMode(LocViewMode::Characters),
        });

        let save_w = 72.0;
        let save_r = [rx + rw - 8.0 - save_w, row1_y, save_w, 22.0];
        let mid_x = seg_chars_r[0] + seg_chars_r[2] + 6.0;

        match self.view_mode {
            LocViewMode::Story => {
                let locate_w = 64.0;
                let locate_r = [save_r[0] - 6.0 - locate_w, row1_y, locate_w, 22.0];
                let file_w = (locate_r[0] - 6.0 - mid_x).max(80.0);
                let file_r = [mid_x, row1_y, file_w, 22.0];

                let (file_label, cur_file_dirty) =
                    if let Some(file) = self.files.get(self.current_file_idx) {
                        let count = self
                            .entries_by_file
                            .get(self.current_file_idx)
                            .map(|v| v.len())
                            .unwrap_or(0);
                        let short = short_script_rel(&file.rel_path);
                        (
                            format!("{} ({count}) ▾", truncate_chars(short, 20)),
                            file.dirty,
                        )
                    } else {
                        ("无剧情脚本 ▾".to_string(), false)
                    };
                let dd_open = self.open_dropdown == Some(OpenDropdown::FileSelect);
                let file_hov = point_in_rect(self.pointer[0], self.pointer[1], file_r);
                push_quad(
                    cmds,
                    file_r,
                    if dd_open || file_hov { self.palette.hover } else { self.palette.surface },
                    if dd_open { self.palette.accent } else { self.palette.ink },
                    1.0,
                );
                let file_text_x = if cur_file_dirty {
                    push_quad(
                        cmds,
                        [file_r[0] + 7.0, file_r[1] + 8.5, 5.0, 5.0],
                        self.palette.warn_dot,
                        [0.0; 4],
                        0.0,
                    );
                    file_r[0] + 16.0
                } else {
                    file_r[0] + 7.0
                };
                push_text(
                    cmds,
                    text,
                    &file_label,
                    [
                        file_text_x,
                        file_r[1],
                        (file_r[0] + file_r[2] - file_text_x - 6.0).max(8.0),
                        file_r[3],
                    ],
                    11.0,
                    600,
                    "left",
                    self.palette.text_bright,
                    pixel_scale,
                    TextRenderOptions::plain(),
                );
                self.hits.push(Hit {
                    rect: file_r,
                    clip: None,
                    kind: HitKind::ToggleFileDropdown,
                });

                // 定位当前按钮
                let has_loc = self.current_exec_loc.is_some();
                let loc_hov = point_in_rect(self.pointer[0], self.pointer[1], locate_r);
                push_quad(
                    cmds,
                    locate_r,
                    if loc_hov { self.palette.hover } else { self.palette.surface },
                    if has_loc { self.palette.ink } else { self.palette.border },
                    1.0,
                );
                push_text(
                    cmds,
                    text,
                    "定位当前",
                    locate_r,
                    10.8,
                    if has_loc { 600 } else { 400 },
                    "center",
                    if has_loc { self.palette.text_bright } else { self.palette.muted },
                    pixel_scale,
                    TextRenderOptions::plain(),
                );
                self.hits.push(Hit {
                    rect: locate_r,
                    clip: None,
                    kind: HitKind::LocateCurrent,
                });
            }
            LocViewMode::Characters => {
                let empty_cnt = self.empty_character_group_count();
                let right_limit = if empty_cnt > 0 {
                    let empty_w = 64.0;
                    let empty_r = [save_r[0] - 6.0 - empty_w, row1_y, empty_w, 22.0];
                    let empty_hov = point_in_rect(self.pointer[0], self.pointer[1], empty_r);
                    push_quad(
                        cmds,
                        empty_r,
                        if self.show_empty_characters {
                            self.palette.card_exec
                        } else if empty_hov {
                            self.palette.hover
                        } else {
                            self.palette.surface
                        },
                        if self.show_empty_characters {
                            self.palette.accent
                        } else {
                            self.palette.border
                        },
                        1.0,
                    );
                    push_text(
                        cmds,
                        text,
                        &format!("空名 ({empty_cnt})"),
                        empty_r,
                        10.4,
                        if self.show_empty_characters { 600 } else { 500 },
                        "center",
                        if self.show_empty_characters {
                            self.palette.accent_dark
                        } else {
                            self.palette.text
                        },
                        pixel_scale,
                        TextRenderOptions::plain(),
                    );
                    self.hits.push(Hit {
                        rect: empty_r,
                        clip: None,
                        kind: HitKind::ToggleShowEmptyChars,
                    });
                    empty_r[0] - 6.0
                } else {
                    save_r[0] - 6.0
                };

                let info_w = (right_limit - mid_x).max(80.0);
                let info_r = [mid_x, row1_y, info_w, 22.0];
                let ch_rel = self.character_file.as_ref().map(|f| f.rel_path.clone());
                let named_cnt = self.character_groups.len().saturating_sub(empty_cnt);
                let info_label = if let Some(ref rel) = ch_rel {
                    format!(
                        "{} ({named_cnt})",
                        truncate_chars(short_script_rel(rel), 20)
                    )
                } else {
                    "无 characters.sks".to_string()
                };
                let info_hov =
                    ch_rel.is_some() && point_in_rect(self.pointer[0], self.pointer[1], info_r);
                push_quad(
                    cmds,
                    info_r,
                    if info_hov { self.palette.hover } else { self.palette.surface },
                    if ch_rel.is_some() { self.palette.ink } else { self.palette.border },
                    1.0,
                );
                push_text(
                    cmds,
                    text,
                    &info_label,
                    [info_r[0] + 7.0, info_r[1], (info_r[2] - 14.0).max(8.0), info_r[3]],
                    10.8,
                    if ch_rel.is_some() { 600 } else { 400 },
                    "left",
                    if ch_rel.is_some() {
                        self.palette.text_bright
                    } else {
                        self.palette.muted
                    },
                    pixel_scale,
                    TextRenderOptions::plain(),
                );
                if let Some(rel) = ch_rel {
                    self.hits.push(Hit {
                        rect: info_r,
                        clip: None,
                        kind: HitKind::OpenInEditor {
                            rel_path: rel,
                            line_1based: 1,
                        },
                    });
                }
            }
        }

        // 保存按钮
        let dirty_cnt = self.dirty_file_count();
        let save_hov = point_in_rect(self.pointer[0], self.pointer[1], save_r);
        let (save_bg, save_border, save_fg) = if dirty_cnt > 0 {
            (
                if save_hov {
                    self.palette.accent_hover
                } else {
                    self.palette.accent_dark
                },
                self.palette.text_bright,
                self.palette.on_accent,
            )
        } else {
            (
                if save_hov { self.palette.hover } else { self.palette.sand },
                self.palette.border,
                self.palette.muted,
            )
        };
        push_quad(cmds, save_r, save_bg, save_border, 1.0);
        let save_lbl = if dirty_cnt > 0 {
            format!("保存 ({dirty_cnt})")
        } else {
            "已保存".to_string()
        };
        push_text(
            cmds,
            text,
            &save_lbl,
            save_r,
            10.8,
            if dirty_cnt > 0 { 600 } else { 500 },
            "center",
            save_fg,
            pixel_scale,
            TextRenderOptions::plain(),
        );
        self.hits.push(Hit {
            rect: save_r,
            clip: None,
            kind: HitKind::SaveAll,
        });

        // --- 第 2 行：语言开关胶囊 + +语言 + 分页器 ---
        let row2_y = ry + TOOLBAR_ROW_H + 4.0;
        let mut lx = rx + 8.0;
        for &lang in &self.languages {
            let active = self.visible_langs.contains(&lang);
            let pill_r = [lx, row2_y, 28.0, 20.0];
            let hov = point_in_rect(self.pointer[0], self.pointer[1], pill_r);
            push_quad(
                cmds,
                pill_r,
                if active {
                    self.palette.card_exec
                } else if hov {
                    self.palette.hover
                } else {
                    self.palette.sand
                },
                if active { self.palette.ink } else { self.palette.border },
                1.0,
            );
            if active {
                push_quad(cmds, [pill_r[0], pill_r[1], 3.0, pill_r[3]], self.palette.accent, [0.0; 4], 0.0);
            }
            let short = language_short_label(lang);
            push_text(
                cmds,
                text,
                short,
                [pill_r[0] + 2.0, pill_r[1], pill_r[2] - 2.0, pill_r[3]],
                10.8,
                if active { 600 } else { 400 },
                "center",
                if active { self.palette.text_bright } else { self.palette.muted },
                pixel_scale,
                TextRenderOptions::plain(),
            );
            self.hits.push(Hit {
                rect: pill_r,
                clip: None,
                kind: HitKind::ToggleLangVisible(lang),
            });
            lx += 32.0;
        }

        if self.languages.len() < ALL_SCRIPT_LANGUAGES.len() {
            let add_r = [lx + 2.0, row2_y, 54.0, 20.0];
            let add_open = self.open_dropdown == Some(OpenDropdown::AddLanguage);
            let add_hov = point_in_rect(self.pointer[0], self.pointer[1], add_r);
            push_quad(
                cmds,
                add_r,
                if add_open || add_hov { self.palette.hover } else { self.palette.surface },
                if add_open { self.palette.accent } else { self.palette.ink },
                1.0,
            );
            push_text(
                cmds,
                text,
                "+ 语言",
                add_r,
                10.5,
                600,
                "center",
                self.palette.text_bright,
                pixel_scale,
                TextRenderOptions::plain(),
            );
            self.hits.push(Hit {
                rect: add_r,
                clip: None,
                kind: HitKind::ToggleAddLangDropdown,
            });
        }

        // 右侧分页器 < 1/N >
        let (cur_page_idx, total_entries) = match self.view_mode {
            LocViewMode::Story => (
                self.page,
                self.entries_by_file
                    .get(self.current_file_idx)
                    .map(|v| v.len())
                    .unwrap_or(0),
            ),
            LocViewMode::Characters => (self.char_page, self.visible_character_group_indices().len()),
        };
        let total_pages = total_entries.max(1).div_ceil(PAGE_SIZE);
        let cur_page = (cur_page_idx + 1).min(total_pages);
        let pager_right = rx + rw - 8.0;
        let next_r = [pager_right - 20.0, row2_y, 20.0, 20.0];
        let page_lbl_r = [next_r[0] - 54.0, row2_y, 54.0, 20.0];
        let prev_r = [page_lbl_r[0] - 20.0, row2_y, 20.0, 20.0];

        let can_prev = cur_page_idx > 0;
        let can_next = cur_page_idx + 1 < total_pages;
        push_quad(
            cmds,
            prev_r,
            if can_prev && point_in_rect(self.pointer[0], self.pointer[1], prev_r) {
                self.palette.hover
            } else {
                self.palette.surface
            },
            if can_prev { self.palette.ink } else { self.palette.border },
            1.0,
        );
        push_text(
            cmds,
            text,
            "<",
            prev_r,
            11.0,
            600,
            "center",
            if can_prev { self.palette.text_bright } else { self.palette.muted },
            pixel_scale,
            TextRenderOptions::plain(),
        );
        self.hits.push(Hit {
            rect: prev_r,
            clip: None,
            kind: HitKind::PrevPage,
        });

        push_text(
            cmds,
            text,
            &format!("{cur_page}/{total_pages}"),
            page_lbl_r,
            10.8,
            600,
            "center",
            self.palette.text,
            pixel_scale,
            TextRenderOptions::plain(),
        );

        push_quad(
            cmds,
            next_r,
            if can_next && point_in_rect(self.pointer[0], self.pointer[1], next_r) {
                self.palette.hover
            } else {
                self.palette.surface
            },
            if can_next { self.palette.ink } else { self.palette.border },
            1.0,
        );
        push_text(
            cmds,
            text,
            ">",
            next_r,
            11.0,
            600,
            "center",
            if can_next { self.palette.text_bright } else { self.palette.muted },
            pixel_scale,
            TextRenderOptions::plain(),
        );
        self.hits.push(Hit {
            rect: next_r,
            clip: None,
            kind: HitKind::NextPage,
        });
    }

    fn render_card_list(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        list_rect: [f32; 4],
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        let [lx, ly, lw, lh] = list_rect;
        cmds.push(UiDrawCommand::PushClip(list_rect));

        if self.files.is_empty() {
            let msg = if self.project_root.as_ref().is_some_and(|p| p.join("GameScript").is_dir()) {
                "当前 GameScript/ 下暂无可本地化的对话、旁白或选项。"
            } else {
                "当前项目未检测到 GameScript/ 目录（多语言面板支持 .sks 剧本）。"
            };
            push_text(
                cmds,
                text,
                msg,
                [lx + 16.0, ly + 40.0, lw - 32.0, 24.0],
                11.5,
                500,
                "center",
                self.palette.muted,
                pixel_scale,
                TextRenderOptions::plain(),
            );
            self.max_scroll = 0.0;
            self.scroll_y = 0.0;
            cmds.push(UiDrawCommand::PopClip);
            return;
        }

        let file_idx = self.current_file_idx.min(self.files.len() - 1);
        let page_start = self.page * PAGE_SIZE;
        let total_entries = self.entries_by_file[file_idx].len();
        let page_end = (page_start + PAGE_SIZE).min(total_entries);
        let visible_langs = self.visible_langs.clone();

        // 计算卡片固定高度并处理 pending_scroll_to_entry
        let header_h = 24.0;
        let row_h = 22.0;
        let row_gap = 4.0;
        let body_pad_v = 7.0;
        let card_gap = 8.0;
        let top_pad = 8.0;
        let lang_rows_h = visible_langs.len() as f32 * row_h
            + visible_langs.len().saturating_sub(1) as f32 * row_gap;
        let card_h = header_h + body_pad_v * 2.0 + lang_rows_h;

        let count_on_page = page_end.saturating_sub(page_start);
        let content_h = if count_on_page == 0 {
            0.0
        } else {
            top_pad * 2.0 + count_on_page as f32 * card_h + (count_on_page - 1) as f32 * card_gap
        };
        self.max_scroll = (content_h - lh).max(0.0);

        if let Some(rel_card_idx) = self.pending_scroll_to_entry.take() {
            let target_y = top_pad + rel_card_idx as f32 * (card_h + card_gap);
            if target_y < self.scroll_y || target_y + card_h > self.scroll_y + lh {
                self.scroll_y = (target_y - 12.0).clamp(0.0, self.max_scroll);
            }
        }
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll);

        let scrollbar_reserve = if self.max_scroll > 0.5 { 10.0 } else { 0.0 };
        let card_x = lx + 10.0;
        let card_w = (lw - 20.0 - scrollbar_reserve).max(160.0);
        let exec_loc = self.current_exec_loc.clone();

        for local_i in 0..count_on_page {
            let entry_idx = page_start + local_i;
            let cy = ly + top_pad + local_i as f32 * (card_h + card_gap) - self.scroll_y;
            if cy + card_h < ly - 4.0 || cy > ly + lh + 4.0 {
                continue;
            }

            let entry = self.entries_by_file[file_idx][entry_idx].clone();
            let line_str = self.files[file_idx].lines[entry.line_idx].clone();
            let quoted_inner = line_str
                .get(entry.raw_quoted_range.clone())
                .unwrap_or("")
                .to_string();
            let has_any_lang_tag = parse_sks_localizable_line(&line_str)
                .map(|p| p.has_any_lang_tag)
                .unwrap_or(false);

            let is_exec = exec_loc.as_ref().is_some_and(|(p, ln)| {
                rel_path_matches(&entry.rel_path, p) && *ln == entry.line_idx + 1
            });
            let card_focused = self.active_input.as_ref().is_some_and(|a| match &a.target {
                InputTarget::EntryText {
                    file_idx: fi,
                    entry_idx: ei,
                    ..
                } => *fi == file_idx && *ei == entry_idx,
                InputTarget::CharacterGroup { .. } | InputTarget::CharacterAlias { .. } => false,
            });

            let card_r = [card_x, cy, card_w, card_h];
            push_quad(
                cmds,
                card_r,
                self.palette.card,
                if is_exec || card_focused {
                    self.palette.ink
                } else {
                    self.palette.border
                },
                1.0,
            );

            // 卡片头
            let head_r = [card_x + 1.0, cy + 1.0, card_w - 2.0, header_h - 1.0];
            let linked_alias = entry
                .speaker_alias
                .as_ref()
                .filter(|a| self.speakers.contains_key(*a))
                .cloned();
            let char_btn_w = if linked_alias.is_some() { 38.0 } else { 0.0 };
            let char_btn_r = [
                card_x + card_w - 56.0 - char_btn_w,
                cy + 3.0,
                char_btn_w,
                header_h - 5.0,
            ];
            let char_btn_hov = linked_alias.is_some()
                && point_in_rect(self.pointer[0], self.pointer[1], char_btn_r);
            let head_hov = !char_btn_hov && point_in_rect(self.pointer[0], self.pointer[1], head_r);
            push_quad(
                cmds,
                head_r,
                if is_exec {
                    self.palette.card_exec
                } else if head_hov {
                    self.palette.hover
                } else {
                    self.palette.card_head
                },
                [0.0; 4],
                0.0,
            );
            push_quad(
                cmds,
                [card_x + 1.0, cy + header_h - 1.0, card_w - 2.0, 1.0],
                self.palette.border,
                [0.0; 4],
                0.0,
            );

            // 左侧强调竖条（当前执行句或激活输入卡片）
            if is_exec || card_focused {
                push_quad(cmds, [card_x, cy, 3.0, card_h], self.palette.accent, [0.0; 4], 0.0);
            }

            let kind_tag = match entry.kind {
                LocEntryKind::Dialogue => {
                    if let Some(ref alias) = entry.speaker_alias {
                        if let Some(sp_name) = self.speaker_display_name(alias, self.default_lang) {
                            if !sp_name.is_empty() {
                                format!("{sp_name} ({alias})")
                            } else {
                                alias.clone()
                            }
                        } else {
                            alias.clone()
                        }
                    } else {
                        "对白".to_string()
                    }
                }
                LocEntryKind::Narration => "旁白".to_string(),
                LocEntryKind::MenuOption => "选项".to_string(),
            };
            let head_title = format!("#{} · L{} · {}", entry_idx + 1, entry.line_idx + 1, kind_tag);
            let title_right_pad = if linked_alias.is_some() { 102.0 } else { 58.0 };
            push_text(
                cmds,
                text,
                &truncate_chars(&head_title, 40),
                [
                    card_x + 8.0,
                    cy + 1.0,
                    (card_w - title_right_pad).max(40.0),
                    header_h - 1.0,
                ],
                10.8,
                600,
                "left",
                if is_exec { self.palette.accent_dark } else { self.palette.text_bright },
                pixel_scale,
                TextRenderOptions::plain(),
            );
            if head_hov || is_exec {
                push_text(
                    cmds,
                    text,
                    if is_exec { "▶ 当前" } else { "跳转 ↗" },
                    [card_x + card_w - 54.0, cy + 1.0, 46.0, header_h - 1.0],
                    10.0,
                    600,
                    "right",
                    self.palette.accent_dark,
                    pixel_scale,
                    TextRenderOptions::plain(),
                );
            }
            self.hits.push(Hit {
                rect: head_r,
                clip: Some(list_rect),
                kind: HitKind::CardHeader {
                    rel_path: entry.rel_path.clone(),
                    line_1based: entry.line_idx + 1,
                },
            });

            // 紧凑「角色」直达按钮（后压入 hits，优先于卡片头命中）
            if let Some(alias) = linked_alias {
                push_quad(
                    cmds,
                    char_btn_r,
                    if char_btn_hov { self.palette.card_exec } else { self.palette.surface },
                    if char_btn_hov { self.palette.accent } else { self.palette.border },
                    1.0,
                );
                push_text(
                    cmds,
                    text,
                    "角色",
                    char_btn_r,
                    9.8,
                    600,
                    "center",
                    if char_btn_hov { self.palette.accent_dark } else { self.palette.text },
                    pixel_scale,
                    TextRenderOptions::plain(),
                );
                self.hits.push(Hit {
                    rect: char_btn_r,
                    clip: Some(list_rect),
                    kind: HitKind::JumpToCharacter(alias),
                });
            }

            let inner_x = card_x + 8.0;
            let inner_w = card_w - 16.0;
            let mut ry_row = cy + header_h + body_pad_v;

            for &lang in &visible_langs {
                let badge_r = [inner_x, ry_row, 46.0, row_h];
                let is_default = lang == self.default_lang;
                push_quad(
                    cmds,
                    badge_r,
                    if is_default { self.palette.sand } else { self.palette.bar },
                    self.palette.border,
                    1.0,
                );
                let badge_lbl = format!("{} {}", language_short_label(lang), lang);
                push_text(
                    cmds,
                    text,
                    &badge_lbl,
                    badge_r,
                    10.0,
                    if is_default { 600 } else { 500 },
                    "center",
                    if is_default { self.palette.text_bright } else { self.palette.text },
                    pixel_scale,
                    TextRenderOptions::plain(),
                );

                let box_x = inner_x + 52.0;
                let text_box_w = (inner_w - 52.0).max(80.0);
                let val = extract_localized_value(&quoted_inner, lang, self.default_lang);
                let placeholder = if !has_any_lang_tag && !is_default {
                    "待翻译（纯原文）…"
                } else {
                    "待翻译…"
                };
                let entry_rect = [box_x, ry_row, text_box_w, row_h];
                let entry_target = InputTarget::EntryText {
                    file_idx,
                    entry_idx,
                    lang,
                };
                self.render_single_line_input(
                    cmds,
                    entry_rect,
                    entry_target,
                    &val,
                    placeholder,
                    lang,
                    false,
                    list_rect,
                    text,
                    pixel_scale,
                );

                ry_row += row_h + row_gap;
            }
        }

        // 右侧自绘滚动条
        self.render_scrollbar(cmds, list_rect, content_h, self.scroll_y);

        cmds.push(UiDrawCommand::PopClip);
    }

    fn render_character_list(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        list_rect: [f32; 4],
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        let [lx, ly, lw, lh] = list_rect;
        cmds.push(UiDrawCommand::PushClip(list_rect));

        let Some(ch_rel_path) = self.character_file.as_ref().map(|f| f.rel_path.clone()) else {
            push_text(
                cmds,
                text,
                "当前项目未检测到 GameScript/configs/characters.sks。",
                [lx + 16.0, ly + 40.0, lw - 32.0, 24.0],
                11.5,
                500,
                "center",
                self.palette.muted,
                pixel_scale,
                TextRenderOptions::plain(),
            );
            self.max_scroll = 0.0;
            self.char_scroll_y = 0.0;
            cmds.push(UiDrawCommand::PopClip);
            return;
        };

        let visible_indices = self.visible_character_group_indices();
        if visible_indices.is_empty() {
            push_text(
                cmds,
                text,
                "characters.sks 中暂无可翻译的角色显示名。",
                [lx + 16.0, ly + 40.0, lw - 32.0, 24.0],
                11.5,
                500,
                "center",
                self.palette.muted,
                pixel_scale,
                TextRenderOptions::plain(),
            );
            self.max_scroll = 0.0;
            self.char_scroll_y = 0.0;
            cmds.push(UiDrawCommand::PopClip);
            return;
        }

        let total_groups = visible_indices.len();
        let total_pages = total_groups.max(1).div_ceil(PAGE_SIZE);
        self.char_page = self.char_page.min(total_pages.saturating_sub(1));
        let page_start = self.char_page * PAGE_SIZE;
        let page_end = (page_start + PAGE_SIZE).min(total_groups);
        let page_group_indices = &visible_indices[page_start..page_end];
        let visible_langs = self.visible_langs.clone();

        let header_h = 24.0;
        let row_h = 22.0;
        let row_gap = 4.0;
        let body_pad_v = 7.0;
        let card_gap = 8.0;
        let top_pad = 8.0;
        let sub_header_h = 18.0;
        let sub_block_gap = 6.0;
        let lang_rows_h = visible_langs.len() as f32 * row_h
            + visible_langs.len().saturating_sub(1) as f32 * row_gap;
        let base_card_h = header_h + body_pad_v * 2.0 + lang_rows_h;

        let mut card_heights = Vec::with_capacity(page_group_indices.len());
        let mut card_tops = Vec::with_capacity(page_group_indices.len());
        let mut cursor_y = top_pad;
        for &g_idx in page_group_indices {
            let group = &self.character_groups[g_idx];
            let expanded =
                group.aliases.len() > 1 && self.expanded_char_groups.contains(&group.id);
            let extra_h = if expanded {
                let per_alias_h = sub_header_h + 4.0 + lang_rows_h + sub_block_gap;
                8.0 + group.aliases.len() as f32 * per_alias_h
            } else {
                0.0
            };
            let h = base_card_h + extra_h;
            card_tops.push(cursor_y);
            card_heights.push(h);
            cursor_y += h + card_gap;
        }
        let content_h = if page_group_indices.is_empty() {
            0.0
        } else {
            cursor_y - card_gap + top_pad
        };
        self.max_scroll = (content_h - lh).max(0.0);

        if let Some(rel_idx) = self.pending_scroll_to_char_group.take() {
            if let (Some(&target_y), Some(&target_h)) =
                (card_tops.get(rel_idx), card_heights.get(rel_idx))
            {
                if target_y < self.char_scroll_y || target_y + target_h > self.char_scroll_y + lh {
                    self.char_scroll_y = (target_y - 12.0).clamp(0.0, self.max_scroll);
                }
            }
        }
        self.char_scroll_y = self.char_scroll_y.clamp(0.0, self.max_scroll);

        let scrollbar_reserve = if self.max_scroll > 0.5 { 10.0 } else { 0.0 };
        let card_x = lx + 10.0;
        let card_w = (lw - 20.0 - scrollbar_reserve).max(160.0);

        for (local_i, &g_idx) in page_group_indices.iter().enumerate() {
            let card_h = card_heights[local_i];
            let cy = ly + card_tops[local_i] - self.char_scroll_y;
            if cy + card_h < ly - 4.0 || cy > ly + lh + 4.0 {
                continue;
            }

            let group = self.character_groups[g_idx].clone();
            let multi_alias = group.aliases.len() > 1;
            let expanded = multi_alias && self.expanded_char_groups.contains(&group.id);
            let card_focused = self.active_input.as_ref().is_some_and(|a| match &a.target {
                InputTarget::CharacterGroup { group_id, .. } => *group_id == group.id,
                InputTarget::CharacterAlias { alias, .. } => {
                    group.aliases.iter().any(|ga| ga == alias)
                }
                InputTarget::EntryText { .. } => false,
            });

            let card_r = [card_x, cy, card_w, card_h];
            push_quad(
                cmds,
                card_r,
                self.palette.card,
                if card_focused { self.palette.ink } else { self.palette.border },
                1.0,
            );

            // 卡片头
            let head_r = [card_x + 1.0, cy + 1.0, card_w - 2.0, header_h - 1.0];
            let expand_w = if multi_alias { 54.0 } else { 0.0 };
            let expand_r = [
                card_x + card_w - 8.0 - expand_w,
                cy + 3.0,
                expand_w,
                header_h - 5.0,
            ];
            let expand_hov =
                multi_alias && point_in_rect(self.pointer[0], self.pointer[1], expand_r);
            let head_hov = !expand_hov && point_in_rect(self.pointer[0], self.pointer[1], head_r);

            push_quad(
                cmds,
                head_r,
                if head_hov { self.palette.hover } else { self.palette.card_head },
                [0.0; 4],
                0.0,
            );
            push_quad(
                cmds,
                [card_x + 1.0, cy + header_h - 1.0, card_w - 2.0, 1.0],
                self.palette.border,
                [0.0; 4],
                0.0,
            );
            if card_focused {
                push_quad(cmds, [card_x, cy, 3.0, card_h], self.palette.accent, [0.0; 4], 0.0);
            }

            let primary_name = self
                .character_group_value_state(group.id, self.default_lang)
                .map(|(v, _)| v)
                .unwrap_or_default();
            let head_title = if multi_alias {
                let preview: Vec<&str> = group.aliases.iter().take(3).map(String::as_str).collect();
                let suffix = if group.aliases.len() > 3 { "…" } else { "" };
                let display = if primary_name.is_empty() {
                    "(空名)"
                } else {
                    primary_name.as_str()
                };
                format!(
                    "{display} · {} 别名 ({}{suffix})",
                    group.aliases.len(),
                    preview.join(", ")
                )
            } else {
                let alias = &group.aliases[0];
                let line_1based = group.first_line_idx + 1;
                if primary_name.is_empty() {
                    format!("(空名) · {alias} · L{line_1based}")
                } else {
                    format!("{primary_name} · {alias} · L{line_1based}")
                }
            };
            let title_right_pad = if multi_alias { 68.0 } else { 56.0 };
            push_text(
                cmds,
                text,
                &truncate_chars(&head_title, 44),
                [
                    card_x + 8.0,
                    cy + 1.0,
                    (card_w - title_right_pad).max(40.0),
                    header_h - 1.0,
                ],
                10.8,
                600,
                "left",
                self.palette.text_bright,
                pixel_scale,
                TextRenderOptions::plain(),
            );
            if !multi_alias && head_hov {
                push_text(
                    cmds,
                    text,
                    "源码 ↗",
                    [card_x + card_w - 52.0, cy + 1.0, 44.0, header_h - 1.0],
                    10.0,
                    600,
                    "right",
                    self.palette.accent_dark,
                    pixel_scale,
                    TextRenderOptions::plain(),
                );
            }
            self.hits.push(Hit {
                rect: head_r,
                clip: Some(list_rect),
                kind: HitKind::OpenInEditor {
                    rel_path: ch_rel_path.clone(),
                    line_1based: group.first_line_idx + 1,
                },
            });

            if multi_alias {
                push_quad(
                    cmds,
                    expand_r,
                    if expanded {
                        self.palette.card_exec
                    } else if expand_hov {
                        self.palette.hover
                    } else {
                        self.palette.surface
                    },
                    if expanded || expand_hov {
                        self.palette.accent
                    } else {
                        self.palette.border
                    },
                    1.0,
                );
                push_text(
                    cmds,
                    text,
                    if expanded { "▴ 收起" } else { "▾ 展开" },
                    expand_r,
                    9.8,
                    600,
                    "center",
                    if expanded || expand_hov {
                        self.palette.accent_dark
                    } else {
                        self.palette.text
                    },
                    pixel_scale,
                    TextRenderOptions::plain(),
                );
                self.hits.push(Hit {
                    rect: expand_r,
                    clip: Some(list_rect),
                    kind: HitKind::ToggleCharGroupExpand(group.id),
                });
            }

            let inner_x = card_x + 8.0;
            let inner_w = card_w - 16.0;
            let mut ry_row = cy + header_h + body_pad_v;

            // 分组统一编辑行（修改自动同步组内所有别名）
            for &lang in &visible_langs {
                let badge_r = [inner_x, ry_row, 46.0, row_h];
                let is_default = lang == self.default_lang;
                push_quad(
                    cmds,
                    badge_r,
                    if is_default { self.palette.sand } else { self.palette.bar },
                    self.palette.border,
                    1.0,
                );
                let badge_lbl = format!("{} {}", language_short_label(lang), lang);
                push_text(
                    cmds,
                    text,
                    &badge_lbl,
                    badge_r,
                    10.0,
                    if is_default { 600 } else { 500 },
                    "center",
                    if is_default { self.palette.text_bright } else { self.palette.text },
                    pixel_scale,
                    TextRenderOptions::plain(),
                );

                let (val, is_divergent) = self
                    .character_group_value_state(group.id, lang)
                    .unwrap_or_default();
                let diff_tag_w = if is_divergent { 34.0 } else { 0.0 };
                let box_x = inner_x + 52.0;
                let text_box_w =
                    (inner_w - 52.0 - if is_divergent { diff_tag_w + 4.0 } else { 0.0 }).max(80.0);
                let placeholder = if is_divergent {
                    "别名不同，输入将统一…"
                } else {
                    "角色译名…"
                };
                self.render_single_line_input(
                    cmds,
                    [box_x, ry_row, text_box_w, row_h],
                    InputTarget::CharacterGroup {
                        group_id: group.id,
                        lang,
                    },
                    &val,
                    placeholder,
                    lang,
                    is_divergent,
                    list_rect,
                    text,
                    pixel_scale,
                );

                if is_divergent {
                    let diff_r = [box_x + text_box_w + 4.0, ry_row, diff_tag_w, row_h];
                    push_quad(cmds, diff_r, self.palette.sand, self.palette.warn_dot, 1.0);
                    push_text(
                        cmds,
                        text,
                        "不同",
                        diff_r,
                        9.5,
                        600,
                        "center",
                        self.palette.warn_dot,
                        pixel_scale,
                        TextRenderOptions::plain(),
                    );
                }

                ry_row += row_h + row_gap;
            }

            // 展开的逐别名独立覆写区
            if expanded {
                ry_row += 3.0;
                push_quad(
                    cmds,
                    [inner_x, ry_row, inner_w, 1.0],
                    self.palette.border,
                    [0.0; 4],
                    0.0,
                );
                ry_row += 5.0;

                let sub_x = inner_x + 10.0;
                let sub_w = (inner_w - 10.0).max(120.0);
                for alias in &group.aliases {
                    let alias_line_1based = self
                        .speakers
                        .get(alias)
                        .map(|s| s.line_idx + 1)
                        .unwrap_or(group.first_line_idx + 1);
                    let sub_head_r = [sub_x, ry_row, sub_w, sub_header_h];
                    let sub_hov = point_in_rect(self.pointer[0], self.pointer[1], sub_head_r);
                    push_quad(
                        cmds,
                        sub_head_r,
                        if sub_hov { self.palette.hover } else { self.palette.sand },
                        [0.0; 4],
                        0.0,
                    );
                    push_text(
                        cmds,
                        text,
                        &format!("{alias} · L{alias_line_1based}"),
                        [sub_x + 6.0, ry_row, sub_w - 52.0, sub_header_h],
                        10.0,
                        600,
                        "left",
                        self.palette.text,
                        pixel_scale,
                        TextRenderOptions::plain(),
                    );
                    if sub_hov {
                        push_text(
                            cmds,
                            text,
                            "源码 ↗",
                            [sub_x + sub_w - 44.0, ry_row, 38.0, sub_header_h],
                            9.5,
                            600,
                            "right",
                            self.palette.accent_dark,
                            pixel_scale,
                            TextRenderOptions::plain(),
                        );
                    }
                    self.hits.push(Hit {
                        rect: sub_head_r,
                        clip: Some(list_rect),
                        kind: HitKind::OpenInEditor {
                            rel_path: ch_rel_path.clone(),
                            line_1based: alias_line_1based,
                        },
                    });
                    ry_row += sub_header_h + 4.0;

                    for &lang in &visible_langs {
                        let badge_r = [sub_x, ry_row, 46.0, row_h];
                        let is_default = lang == self.default_lang;
                        push_quad(
                            cmds,
                            badge_r,
                            if is_default { self.palette.sand } else { self.palette.bar },
                            self.palette.border,
                            1.0,
                        );
                        let badge_lbl = format!("{} {}", language_short_label(lang), lang);
                        push_text(
                            cmds,
                            text,
                            &badge_lbl,
                            badge_r,
                            10.0,
                            if is_default { 600 } else { 500 },
                            "center",
                            if is_default { self.palette.text_bright } else { self.palette.text },
                            pixel_scale,
                            TextRenderOptions::plain(),
                        );

                        let val = self.speaker_display_name(alias, lang).unwrap_or_default();
                        self.render_single_line_input(
                            cmds,
                            [sub_x + 52.0, ry_row, (sub_w - 52.0).max(80.0), row_h],
                            InputTarget::CharacterAlias {
                                alias: alias.clone(),
                                lang,
                            },
                            &val,
                            "角色译名…",
                            lang,
                            false,
                            list_rect,
                            text,
                            pixel_scale,
                        );
                        ry_row += row_h + row_gap;
                    }
                    ry_row += sub_block_gap - row_gap;
                }
            }
        }

        self.render_scrollbar(cmds, list_rect, content_h, self.char_scroll_y);
        cmds.push(UiDrawCommand::PopClip);
    }

    fn render_scrollbar(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        list_rect: [f32; 4],
        content_h: f32,
        scroll_y: f32,
    ) {
        let [lx, ly, lw, lh] = list_rect;
        if self.max_scroll > 0.5 {
            let track_r = [lx + lw - 8.0, ly + 4.0, 6.0, (lh - 8.0).max(20.0)];
            let thumb_h = (track_r[3] * (lh / content_h)).clamp(24.0, track_r[3]);
            let ratio = (scroll_y / self.max_scroll).clamp(0.0, 1.0);
            let thumb_y = track_r[1] + ratio * (track_r[3] - thumb_h);
            let thumb_r = [track_r[0], thumb_y, track_r[2], thumb_h];
            self.scrollbar_track_rect = track_r;
            self.scrollbar_thumb_rect = thumb_r;

            push_quad(cmds, track_r, self.palette.sand, self.palette.border, 1.0);
            let thumb_hov = self.dragging_scrollbar
                || point_in_rect(self.pointer[0], self.pointer[1], thumb_r);
            push_quad(
                cmds,
                thumb_r,
                if thumb_hov { self.palette.text } else { self.palette.scroll_thumb },
                self.palette.ink,
                1.0,
            );
            self.hits.push(Hit {
                rect: track_r,
                clip: Some(list_rect),
                kind: HitKind::ScrollTrack,
            });
        } else {
            self.scrollbar_track_rect = [0.0; 4];
            self.scrollbar_thumb_rect = [0.0; 4];
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_single_line_input(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        rect: [f32; 4],
        target: InputTarget,
        model_val: &str,
        placeholder: &str,
        lang: &'static str,
        is_divergent: bool,
        list_clip: [f32; 4],
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        let is_focused = self
            .active_input
            .as_ref()
            .is_some_and(|a| a.target == target);
        let has_err = is_focused
            && self
                .active_input
                .as_ref()
                .is_some_and(|a| a.error.is_some());
        let hov = point_in_rect(self.pointer[0], self.pointer[1], rect);

        let border = if has_err {
            self.palette.err_text
        } else if is_focused {
            self.palette.accent
        } else if is_divergent {
            self.palette.warn_dot
        } else if hov {
            self.palette.ink
        } else {
            self.palette.border
        };
        let bg = if has_err { self.palette.err_bg } else { self.palette.surface };
        push_quad(cmds, rect, bg, border, 1.0);

        let inner_clip = intersect_rect(
            [rect[0] + 4.0, rect[1] + 1.0, (rect[2] - 8.0).max(4.0), rect[3] - 2.0],
            list_clip,
        );
        let opts = plain_opts_for_lang(lang);

        if is_focused {
            let active = self.active_input.as_mut().expect("checked");
            active.box_rect = rect;
            active.ensure_offsets(text, pixel_scale);
            if let Some(click_x) = active.pending_click_x.take() {
                active.cursor = active.hit_char_from_x(click_x);
                active.anchor = None;
                active.need_scroll_cursor = true;
            }
            if active.need_scroll_cursor {
                active.need_scroll_cursor = false;
                active.ensure_cursor_visible();
            }

            let text_x = rect[0] + 6.0 - active.scroll_x;
            let text_rect = [text_x, rect[1], 4096.0, rect[3]];

            if inner_clip[2] > 1.0 && inner_clip[3] > 1.0 {
                cmds.push(UiDrawCommand::PushClip(inner_clip));

                if let Some((s, e)) = active.selection_range() {
                    let sx = text_x + active.char_x_offsets.get(s).copied().unwrap_or(0.0);
                    let ex = text_x + active.char_x_offsets.get(e).copied().unwrap_or(0.0);
                    push_quad(
                        cmds,
                        [sx, rect[1] + 3.0, (ex - sx).max(2.0), rect[3] - 6.0],
                        self.palette.sel_bg,
                        [0.0; 4],
                        0.0,
                    );
                }

                if active.text.is_empty() && active.ime_preedit.is_empty() {
                    push_text(
                        cmds,
                        text,
                        placeholder,
                        [rect[0] + 6.0, rect[1], (rect[2] - 12.0).max(8.0), rect[3]],
                        11.0,
                        400,
                        "left",
                        self.palette.muted,
                        pixel_scale,
                        opts,
                    );
                } else {
                    push_text(
                        cmds,
                        text,
                        &active.text,
                        text_rect,
                        11.5,
                        400,
                        "left",
                        self.palette.text_bright,
                        pixel_scale,
                        opts,
                    );
                }

                let caret_x = text_x
                    + active
                        .char_x_offsets
                        .get(active.cursor)
                        .copied()
                        .unwrap_or(0.0);
                if !active.ime_preedit.is_empty() {
                    let pre_w = text.measure_text_width_with_opts(
                        &active.ime_preedit,
                        FONT_UI,
                        11.5,
                        pixel_scale,
                        opts,
                    );
                    push_quad(
                        cmds,
                        [caret_x, rect[1] + 2.0, pre_w.max(4.0), rect[3] - 4.0],
                        self.palette.ime_bg,
                        [0.0; 4],
                        0.0,
                    );
                    push_text(
                        cmds,
                        text,
                        &active.ime_preedit,
                        [caret_x, rect[1], pre_w + 16.0, rect[3]],
                        11.5,
                        400,
                        "left",
                        self.palette.accent_dark,
                        pixel_scale,
                        opts,
                    );
                    push_quad(
                        cmds,
                        [caret_x + pre_w, rect[1] + 3.0, 1.5, rect[3] - 6.0],
                        self.palette.accent_dark,
                        [0.0; 4],
                        0.0,
                    );
                } else {
                    push_quad(
                        cmds,
                        [caret_x, rect[1] + 3.0, 1.5, rect[3] - 6.0],
                        self.palette.accent_dark,
                        [0.0; 4],
                        0.0,
                    );
                }

                cmds.push(UiDrawCommand::PopClip);
            }
        } else if inner_clip[2] > 1.0 && inner_clip[3] > 1.0 {
            cmds.push(UiDrawCommand::PushClip(inner_clip));
            let display = if model_val.is_empty() {
                placeholder
            } else {
                model_val
            };
            let color = if model_val.is_empty() {
                self.palette.muted
            } else {
                self.palette.text_bright
            };
            push_text(
                cmds,
                text,
                display,
                [rect[0] + 6.0, rect[1], 4096.0, rect[3]],
                11.5,
                400,
                "left",
                color,
                pixel_scale,
                opts,
            );
            cmds.push(UiDrawCommand::PopClip);
        }

        self.hits.push(Hit {
            rect,
            clip: Some(list_clip),
            kind: HitKind::FocusInput {
                target,
                initial_text: model_val.to_string(),
                rect,
            },
        });
    }

    fn render_status_banner(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        rect: [f32; 4],
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        let is_err = self.status_error.is_some();
        let msg = self
            .status_error
            .as_deref()
            .or(self.status_info.as_deref())
            .unwrap_or("")
            .to_string();
        let bg = if is_err { self.palette.err_bg } else { self.palette.card_exec };
        let fg = if is_err { self.palette.err_text } else { self.palette.accent_dark };
        push_quad(cmds, rect, bg, [0.0; 4], 0.0);
        push_quad(cmds, [rect[0], rect[1], rect[2], 1.0], self.palette.ink, [0.0; 4], 0.0);
        push_text(
            cmds,
            text,
            &truncate_chars(&msg, 56),
            [rect[0] + 10.0, rect[1] + 1.0, rect[2] - 34.0, rect[3] - 1.0],
            10.8,
            600,
            "left",
            fg,
            pixel_scale,
            TextRenderOptions::plain(),
        );
        let dismiss_r = [rect[0] + rect[2] - 24.0, rect[1] + 1.0, 24.0, rect[3] - 1.0];
        push_text(
            cmds,
            text,
            "×",
            dismiss_r,
            12.0,
            600,
            "center",
            fg,
            pixel_scale,
            TextRenderOptions::plain(),
        );
        self.hits.push(Hit {
            rect: dismiss_r,
            clip: None,
            kind: HitKind::DismissStatus,
        });
    }

    fn render_dropdown(
        &mut self,
        cmds: &mut Vec<UiDrawCommand>,
        dd: OpenDropdown,
        panel_rect: [f32; 4],
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        let [rx, ry, rw, rh] = panel_rect;
        match dd {
            OpenDropdown::FileSelect => {
                let row_h = 26.0;
                let max_h = (rh - 42.0).clamp(60.0, 320.0);
                let total_h = (self.files.len().max(1) as f32) * row_h;
                let dd_h = total_h.min(max_h);
                let dd_w = (rw - 16.0).min(340.0);
                let dd_x = (rx + 111.0).min(rx + rw - 8.0 - dd_w).max(rx + 8.0);
                let dd_r = [dd_x, ry + 26.0, dd_w, dd_h + 2.0];
                self.dropdown_rect = Some(dd_r);
                self.dropdown_max_scroll = (total_h - dd_h).max(0.0);
                self.dropdown_scroll_y = self.dropdown_scroll_y.clamp(0.0, self.dropdown_max_scroll);

                push_quad(cmds, dd_r, self.palette.surface, self.palette.ink, 1.0);
                cmds.push(UiDrawCommand::PushClip([
                    dd_r[0] + 1.0,
                    dd_r[1] + 1.0,
                    dd_r[2] - 2.0,
                    dd_r[3] - 2.0,
                ]));

                if self.files.is_empty() {
                    push_text(
                        cmds,
                        text,
                        "无可选剧情文件",
                        [dd_r[0] + 8.0, dd_r[1] + 1.0, dd_r[2] - 16.0, row_h],
                        11.0,
                        400,
                        "left",
                        self.palette.muted,
                        pixel_scale,
                        TextRenderOptions::plain(),
                    );
                } else {
                    for (idx, file) in self.files.iter().enumerate() {
                        let y = dd_r[1] + 1.0 + idx as f32 * row_h - self.dropdown_scroll_y;
                        if y + row_h < dd_r[1] || y > dd_r[1] + dd_r[3] {
                            continue;
                        }
                        let item_r = [dd_r[0] + 1.0, y, dd_r[2] - 2.0, row_h];
                        let sel = idx == self.current_file_idx;
                        let hov = point_in_rect(self.pointer[0], self.pointer[1], item_r);
                        if sel || hov {
                            push_quad(
                                cmds,
                                item_r,
                                if sel { self.palette.card_exec } else { self.palette.hover },
                                [0.0; 4],
                                0.0,
                            );
                        }
                        if sel {
                            push_quad(cmds, [item_r[0], item_r[1], 3.0, row_h], self.palette.accent, [0.0; 4], 0.0);
                        }
                        if idx + 1 < self.files.len() {
                            push_quad(
                                cmds,
                                [item_r[0], item_r[1] + row_h - 1.0, item_r[2], 1.0],
                                self.palette.border,
                                [0.0; 4],
                                0.0,
                            );
                        }
                        let cnt = self.entries_by_file[idx].len();
                        let star = if file.dirty { "* " } else { "" };
                        let lbl = format!("{star}{} ({cnt})", short_script_rel(&file.rel_path));
                        push_text(
                            cmds,
                            text,
                            &truncate_chars(&lbl, 40),
                            [item_r[0] + 8.0, item_r[1], item_r[2] - 16.0, row_h],
                            11.0,
                            if sel { 600 } else { 400 },
                            "left",
                            self.palette.text_bright,
                            pixel_scale,
                            TextRenderOptions::plain(),
                        );
                        self.hits.push(Hit {
                            rect: item_r,
                            clip: Some(dd_r),
                            kind: HitKind::SelectFile(idx),
                        });
                    }
                }
                cmds.push(UiDrawCommand::PopClip);
            }
            OpenDropdown::AddLanguage => {
                let remaining: Vec<&'static str> = ALL_SCRIPT_LANGUAGES
                    .iter()
                    .map(|(tag, _, _)| *tag)
                    .filter(|tag| !self.languages.contains(tag))
                    .collect();
                let row_h = 26.0;
                let dd_h = (remaining.len().max(1) as f32) * row_h + 2.0;
                let anchor_x = (rx + 8.0 + self.languages.len() as f32 * 32.0 + 2.0).min(rx + rw - 170.0);
                let dd_r = [anchor_x, ry + TOOLBAR_H - 1.0, 162.0, dd_h];
                self.dropdown_rect = Some(dd_r);

                push_quad(cmds, dd_r, self.palette.surface, self.palette.ink, 1.0);
                for (i, &tag) in remaining.iter().enumerate() {
                    let y = dd_r[1] + 1.0 + i as f32 * row_h;
                    let item_r = [dd_r[0] + 1.0, y, dd_r[2] - 2.0, row_h];
                    let hov = point_in_rect(self.pointer[0], self.pointer[1], item_r);
                    if hov {
                        push_quad(cmds, item_r, self.palette.hover, [0.0; 4], 0.0);
                    }
                    if i + 1 < remaining.len() {
                        push_quad(
                            cmds,
                            [item_r[0], item_r[1] + row_h - 1.0, item_r[2], 1.0],
                            self.palette.border,
                            [0.0; 4],
                            0.0,
                        );
                    }
                    let lbl = format!("+ {} ({tag})", language_display_name(tag));
                    push_text(
                        cmds,
                        text,
                        &lbl,
                        [item_r[0] + 8.0, item_r[1], item_r[2] - 16.0, row_h],
                        11.0,
                        500,
                        "left",
                        self.palette.text_bright,
                        pixel_scale,
                        TextRenderOptions::plain(),
                    );
                    self.hits.push(Hit {
                        rect: item_r,
                        clip: Some(dd_r),
                        kind: HitKind::AddLanguage(tag),
                    });
                }
            }
        }
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<&Hit> {
        self.hits.iter().rev().find(|h| {
            h.clip.map(|c| point_in_rect(x, y, c)).unwrap_or(true) && point_in_rect(x, y, h.rect)
        })
    }

    fn hit_test_dropdown(&self, x: f32, y: f32) -> Option<&Hit> {
        let dr = self.dropdown_rect?;
        if !point_in_rect(x, y, dr) {
            return None;
        }
        self.hits.iter().rev().find(|h| {
            matches!(
                h.kind,
                HitKind::SelectFile(_) | HitKind::AddLanguage(_)
            ) && h.clip.map(|c| point_in_rect(x, y, c)).unwrap_or(true)
                && point_in_rect(x, y, h.rect)
        })
    }

    fn handle_hit(&mut self, hit: Hit, click_x: f32, events: &mut Vec<LocPanelEvent>) -> bool {
        match hit.kind {
            HitKind::SwitchViewMode(mode) => {
                self.set_view_mode(mode);
            }
            HitKind::ToggleFileDropdown => {
                self.open_dropdown = if self.open_dropdown == Some(OpenDropdown::FileSelect) {
                    None
                } else {
                    self.dropdown_scroll_y = 0.0;
                    Some(OpenDropdown::FileSelect)
                };
            }
            HitKind::SelectFile(idx) => {
                if idx < self.files.len() {
                    self.current_file_idx = idx;
                    self.page = 0;
                    self.scroll_y = 0.0;
                    self.active_input = None;
                }
                self.open_dropdown = None;
            }
            HitKind::ToggleShowEmptyChars => {
                self.open_dropdown = None;
                self.show_empty_characters = !self.show_empty_characters;
                self.char_page = 0;
                self.char_scroll_y = 0.0;
                self.active_input = None;
            }
            HitKind::ToggleCharGroupExpand(group_id) => {
                self.open_dropdown = None;
                if !self.expanded_char_groups.remove(&group_id) {
                    self.expanded_char_groups.insert(group_id);
                }
            }
            HitKind::JumpToCharacter(alias) => {
                self.jump_to_character_alias(&alias);
            }
            HitKind::OpenInEditor {
                rel_path,
                line_1based,
            } => {
                self.open_dropdown = None;
                events.push(LocPanelEvent::OpenInEditor(rel_path, line_1based));
            }
            HitKind::LocateCurrent => {
                self.open_dropdown = None;
                self.locate_current();
            }
            HitKind::SaveAll => {
                self.open_dropdown = None;
                match self.save_all() {
                    Ok(paths) if !paths.is_empty() => {
                        events.push(LocPanelEvent::Toast(format!(
                            "已保存 {} 个多语言文件",
                            paths.len()
                        )));
                        events.push(LocPanelEvent::Saved(paths));
                    }
                    Ok(_) => {
                        events.push(LocPanelEvent::Toast("没有需要保存的多语言修改".into()));
                    }
                    Err(err) => {
                        self.status_error = Some(err.clone());
                        events.push(LocPanelEvent::Toast(err));
                    }
                }
            }
            HitKind::ToggleLangVisible(lang) => {
                self.open_dropdown = None;
                if lang == self.default_lang {
                    self.status_info = Some(format!(
                        "默认原文语种 {} 始终保持显示",
                        language_display_name(lang)
                    ));
                } else if let Some(pos) = self.visible_langs.iter().position(|&l| l == lang) {
                    self.visible_langs.remove(pos);
                    if self
                        .active_input
                        .as_ref()
                        .is_some_and(|a| a.target_lang() == lang)
                    {
                        self.clear_focus();
                    }
                } else {
                    self.visible_langs.push(lang);
                    sort_languages_canonical(&mut self.visible_langs);
                }
            }
            HitKind::ToggleAddLangDropdown => {
                self.open_dropdown = if self.open_dropdown == Some(OpenDropdown::AddLanguage) {
                    None
                } else {
                    Some(OpenDropdown::AddLanguage)
                };
            }
            HitKind::AddLanguage(lang) => {
                self.add_language(lang);
                self.open_dropdown = None;
                self.status_info = Some(format!(
                    "已添加语言槽位：{} ({lang})",
                    language_display_name(lang)
                ));
            }
            HitKind::PrevPage => {
                self.open_dropdown = None;
                match self.view_mode {
                    LocViewMode::Story => {
                        if self.page > 0 {
                            self.page -= 1;
                            self.scroll_y = 0.0;
                            self.active_input = None;
                        }
                    }
                    LocViewMode::Characters => {
                        if self.char_page > 0 {
                            self.char_page -= 1;
                            self.char_scroll_y = 0.0;
                            self.active_input = None;
                        }
                    }
                }
            }
            HitKind::NextPage => {
                self.open_dropdown = None;
                match self.view_mode {
                    LocViewMode::Story => {
                        let total = self
                            .entries_by_file
                            .get(self.current_file_idx)
                            .map(|v| v.len())
                            .unwrap_or(0);
                        let total_pages = total.max(1).div_ceil(PAGE_SIZE);
                        if self.page + 1 < total_pages {
                            self.page += 1;
                            self.scroll_y = 0.0;
                            self.active_input = None;
                        }
                    }
                    LocViewMode::Characters => {
                        let total = self.visible_character_group_indices().len();
                        let total_pages = total.max(1).div_ceil(PAGE_SIZE);
                        if self.char_page + 1 < total_pages {
                            self.char_page += 1;
                            self.char_scroll_y = 0.0;
                            self.active_input = None;
                        }
                    }
                }
            }
            HitKind::CardHeader {
                rel_path,
                line_1based,
            } => {
                self.open_dropdown = None;
                events.push(LocPanelEvent::JumpToLine(rel_path, line_1based));
            }
            HitKind::FocusInput {
                target,
                initial_text,
                rect,
            } => {
                self.open_dropdown = None;
                let same_target = self
                    .active_input
                    .as_ref()
                    .is_some_and(|a| a.target == target);
                if same_target {
                    let active = self.active_input.as_mut().expect("checked");
                    active.box_rect = rect;
                    let idx = active.hit_char_from_x(click_x);
                    let now = Instant::now();
                    let is_double = active.last_click_time.is_some_and(|t| {
                        now.duration_since(t).as_millis() <= 360
                            && (click_x - active.last_click_pos[0]).abs() < 6.0
                    });
                    active.last_click_time = Some(now);
                    active.last_click_pos = [click_x, rect[1]];
                    if is_double {
                        active.anchor = Some(0);
                        active.cursor = active.text.chars().count();
                        active.dragging = false;
                    } else {
                        active.cursor = idx;
                        active.anchor = Some(idx);
                        active.dragging = true;
                    }
                    active.need_scroll_cursor = true;
                } else {
                    self.clear_focus();
                    self.active_input = Some(ActiveInput::new(
                        target,
                        initial_text,
                        rect,
                        Some(click_x),
                    ));
                }
            }
            HitKind::ScrollTrack => {}
            HitKind::DismissStatus => {
                self.status_error = None;
                self.status_info = None;
            }
        }
        true
    }

    fn focus_adjacent_input(&mut self, reverse: bool) {
        let Some(ref active) = self.active_input else {
            return;
        };
        if self.visible_langs.is_empty() {
            return;
        }
        let mut sequence: Vec<(InputTarget, String)> = Vec::new();

        match self.view_mode {
            LocViewMode::Story => {
                if self.files.is_empty() {
                    return;
                }
                let file_idx = self.current_file_idx.min(self.files.len() - 1);
                let page_start = self.page * PAGE_SIZE;
                let page_end = (page_start + PAGE_SIZE).min(self.entries_by_file[file_idx].len());
                for entry_idx in page_start..page_end {
                    for &lang in &self.visible_langs {
                        let val = self.entry_value(file_idx, entry_idx, lang).unwrap_or_default();
                        sequence.push((
                            InputTarget::EntryText {
                                file_idx,
                                entry_idx,
                                lang,
                            },
                            val,
                        ));
                    }
                }
            }
            LocViewMode::Characters => {
                let visible_indices = self.visible_character_group_indices();
                if visible_indices.is_empty() {
                    return;
                }
                let page_start = self.char_page * PAGE_SIZE;
                let page_end = (page_start + PAGE_SIZE).min(visible_indices.len());
                for &g_idx in &visible_indices[page_start..page_end] {
                    let group = &self.character_groups[g_idx];
                    for &lang in &self.visible_langs {
                        let val = self
                            .character_group_value_state(group.id, lang)
                            .map(|(v, _)| v)
                            .unwrap_or_default();
                        sequence.push((
                            InputTarget::CharacterGroup {
                                group_id: group.id,
                                lang,
                            },
                            val,
                        ));
                    }
                    if group.aliases.len() > 1 && self.expanded_char_groups.contains(&group.id) {
                        for alias in &group.aliases {
                            for &lang in &self.visible_langs {
                                let val =
                                    self.speaker_display_name(alias, lang).unwrap_or_default();
                                sequence.push((
                                    InputTarget::CharacterAlias {
                                        alias: alias.clone(),
                                        lang,
                                    },
                                    val,
                                ));
                            }
                        }
                    }
                }
            }
        }
        if sequence.is_empty() {
            return;
        }
        let cur_pos = sequence
            .iter()
            .position(|(t, _)| *t == active.target)
            .unwrap_or(0);
        let next_pos = if reverse {
            if cur_pos == 0 {
                sequence.len() - 1
            } else {
                cur_pos - 1
            }
        } else {
            (cur_pos + 1) % sequence.len()
        };
        let (next_target, next_val) = sequence.swap_remove(next_pos);
        self.clear_focus();
        self.active_input = Some(ActiveInput::new(next_target, next_val, [0.0; 4], None));
    }

    fn commit_active_input_to_model(&mut self) {
        let Some(ref mut active) = self.active_input else {
            return;
        };
        // 自动规范化 [/size] -> [／size]、[/pass] -> [／pass]（等字符长度，光标索引无偏移）
        let normalized = normalize_localized_input_slashes(&active.text);
        if normalized != active.text {
            active.text = normalized.clone();
        }
        let default_lang = self.default_lang;

        match active.target.clone() {
            InputTarget::EntryText {
                file_idx,
                entry_idx,
                lang,
            } => {
                let Some(file) = self.files.get_mut(file_idx) else {
                    return;
                };
                let Some(entry) = self.entries_by_file.get(file_idx).and_then(|v| v.get(entry_idx))
                else {
                    return;
                };
                let line = &file.lines[entry.line_idx];
                match replace_line_localized_value(line, lang, default_lang, &normalized) {
                    Ok(updated_line) => {
                        file.lines[entry.line_idx] = updated_line;
                        file.dirty = file.raw_text() != file.original_disk;
                        if let Some(parsed) = parse_sks_localizable_line(&file.lines[entry.line_idx])
                        {
                            self.entries_by_file[file_idx][entry_idx].raw_quoted_range =
                                (parsed.quote_open_byte + 1)..parsed.quote_close_byte;
                        }
                        active.error = None;
                        self.status_error = None;
                    }
                    Err(err) => {
                        active.error = Some(err.clone());
                        self.status_error = Some(err);
                    }
                }
            }
            InputTarget::CharacterGroup { group_id, lang } => {
                let Some(aliases) = self
                    .character_groups
                    .iter()
                    .find(|g| g.id == group_id)
                    .map(|g| g.aliases.clone())
                else {
                    return;
                };
                let line_indices: Vec<usize> = aliases
                    .iter()
                    .filter_map(|alias| self.speakers.get(alias).map(|s| s.line_idx))
                    .collect();
                let Some(ref mut ch_file) = self.character_file else {
                    return;
                };
                // 两阶段原子校验：先全部计算新行，任一失败不写半成品
                let mut updates: Vec<(usize, String)> = Vec::with_capacity(line_indices.len());
                for line_idx in line_indices {
                    let Some(line) = ch_file.lines.get(line_idx) else {
                        continue;
                    };
                    match replace_line_localized_value(line, lang, default_lang, &normalized) {
                        Ok(updated_line) => updates.push((line_idx, updated_line)),
                        Err(err) => {
                            active.error = Some(err.clone());
                            self.status_error = Some(err);
                            return;
                        }
                    }
                }
                for (line_idx, updated_line) in updates {
                    ch_file.lines[line_idx] = updated_line;
                }
                ch_file.dirty = ch_file.raw_text() != ch_file.original_disk;
                active.error = None;
                self.status_error = None;
            }
            InputTarget::CharacterAlias { alias, lang } => {
                let Some(sp) = self.speakers.get(&alias) else {
                    return;
                };
                let line_idx = sp.line_idx;
                let Some(ref mut ch_file) = self.character_file else {
                    return;
                };
                let Some(line) = ch_file.lines.get(line_idx) else {
                    return;
                };
                match replace_line_localized_value(line, lang, default_lang, &normalized) {
                    Ok(updated_line) => {
                        ch_file.lines[line_idx] = updated_line;
                        ch_file.dirty = ch_file.raw_text() != ch_file.original_disk;
                        active.error = None;
                        self.status_error = None;
                    }
                    Err(err) => {
                        active.error = Some(err.clone());
                        self.status_error = Some(err);
                    }
                }
            }
        }
    }

    fn refresh_active_input_from_model(&mut self) {
        let Some(ref active) = self.active_input else {
            return;
        };
        let refreshed = match &active.target {
            InputTarget::EntryText {
                file_idx,
                entry_idx,
                lang,
            } => self.entry_value(*file_idx, *entry_idx, lang),
            InputTarget::CharacterGroup { group_id, lang } => self
                .character_group_value_state(*group_id, lang)
                .map(|(v, _)| v),
            InputTarget::CharacterAlias { alias, lang } => self.speaker_display_name(alias, lang),
        };
        if let (Some(val), Some(active_mut)) = (refreshed, self.active_input.as_mut()) {
            if active_mut.text != val {
                active_mut.text = val;
                let len = active_mut.text.chars().count();
                active_mut.cursor = active_mut.cursor.min(len);
                active_mut.anchor = None;
                active_mut.error = None;
            }
        } else {
            self.active_input = None;
        }
    }

    fn rebuild_languages(&mut self, reset_visible: bool) {
        let mut refs: Vec<&str> = Vec::new();
        for f in &self.files {
            for l in &f.lines {
                refs.push(l.as_str());
            }
        }
        if let Some(ref ch) = self.character_file {
            for l in &ch.lines {
                refs.push(l.as_str());
            }
        }
        let mut detected = detect_used_languages(&refs, self.default_lang);
        if !detected.contains(&self.default_lang) {
            detected.push(self.default_lang);
            sort_languages_canonical(&mut detected);
        }

        if reset_visible {
            self.languages = detected.clone();
            self.visible_langs = detected;
        } else {
            for lang in detected {
                if !self.languages.contains(&lang) {
                    self.languages.push(lang);
                }
            }
            sort_languages_canonical(&mut self.languages);
            if !self.visible_langs.contains(&self.default_lang) {
                self.visible_langs.push(self.default_lang);
                sort_languages_canonical(&mut self.visible_langs);
            }
        }
    }

    fn clamp_page(&mut self) {
        if self.files.is_empty() {
            self.current_file_idx = 0;
            self.page = 0;
        } else {
            self.current_file_idx = self.current_file_idx.min(self.files.len() - 1);
            let total = self.entries_by_file[self.current_file_idx].len();
            let max_page = total.max(1).div_ceil(PAGE_SIZE).saturating_sub(1);
            self.page = self.page.min(max_page);
        }
        let char_total = self.visible_character_group_indices().len();
        let max_char_page = char_total.max(1).div_ceil(PAGE_SIZE).saturating_sub(1);
        self.char_page = self.char_page.min(max_char_page);
    }

    fn find_file_index(&self, rel_query: &str) -> Option<usize> {
        self.files
            .iter()
            .position(|f| rel_path_matches(&f.rel_path, rel_query))
    }
}

// ==================== 文本/文件/几何辅助函数 ====================

fn plain_opts_for_lang(lang: &str) -> TextRenderOptions<'static> {
    TextRenderOptions {
        parse_rich: false,
        rich_size_clamp: None,
        locale_override: Some(bcp47_locale_for_lang(lang)),
    }
}

fn sort_languages_canonical(list: &mut Vec<&'static str>) {
    list.sort_by_key(|lang| {
        ALL_SCRIPT_LANGUAGES
            .iter()
            .position(|(t, _, _)| t == lang)
            .unwrap_or(usize::MAX)
    });
    list.dedup();
}

fn split_lines_lossless(raw: &str) -> (Vec<String>, bool) {
    if raw.is_empty() {
        return (Vec::new(), false);
    }
    let trailing_newline = raw.ends_with('\n');
    let mut parts: Vec<String> = raw
        .split('\n')
        .map(|s| s.strip_suffix('\r').unwrap_or(s).to_string())
        .collect();
    if trailing_newline {
        parts.pop();
    }
    (parts, trailing_newline)
}

fn join_lines_lossless(lines: &[String], eol: &str, trailing_newline: bool) -> String {
    if lines.is_empty() {
        return if trailing_newline {
            eol.to_string()
        } else {
            String::new()
        };
    }
    let mut out = lines.join(eol);
    if trailing_newline {
        out.push_str(eol);
    }
    out
}

fn normalize_rel(p: &str) -> String {
    p.trim().replace('\\', "/").trim_start_matches("./").to_string()
}

fn rel_path_matches(file_rel: &str, query: &str) -> bool {
    let a = normalize_rel(file_rel);
    let b = normalize_rel(query);
    if a == b {
        return true;
    }
    let a_no_gs = a.strip_prefix("GameScript/").unwrap_or(&a);
    let b_no_gs = b.strip_prefix("GameScript/").unwrap_or(&b);
    a_no_gs == b_no_gs
}

fn short_script_rel(rel_path: &str) -> &str {
    rel_path.strip_prefix("GameScript/").unwrap_or(rel_path)
}

fn is_characters_sks_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower == "gamescript/configs/characters.sks" || lower.ends_with("/configs/characters.sks")
}

fn is_config_sks_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.starts_with("gamescript/configs/") || lower.contains("/configs/")
}

fn story_file_rank(rel: &str) -> u8 {
    let fname = Path::new(rel)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if fname == "start.sks" || fname == "main.sks" {
        0
    } else if rel.to_ascii_lowercase().contains("/labels/") {
        1
    } else {
        2
    }
}

fn collect_sks_files(dir: &Path, out: &mut Vec<PathBuf>) {
    out.extend(saki_script::discover_script_files(
        dir,
        saki_script::ScriptFormatFilter::SksOnly,
    ));
}

fn parse_speakers_from_file(file: &LocWorkspaceFile) -> BTreeMap<String, LocCharacterSpeaker> {
    let mut map = BTreeMap::new();
    for (line_idx, line) in file.lines.iter().enumerate() {
        let Some(parsed) = parse_sks_localizable_line(line) else {
            continue;
        };
        if let SksLineKind::CharacterDef { alias } = parsed.kind {
            map.insert(
                alias.clone(),
                LocCharacterSpeaker {
                    alias,
                    rel_path: file.rel_path.clone(),
                    line_idx,
                },
            );
        }
    }
    map
}

/// 按 `characters.sks` 出现顺序将同默认语种显示名的多别名自动归组；
/// 刻意空名的纯视觉物件条目各自独立标记 `is_empty_name = true`，避免混入常规角色译名。
fn build_character_groups(
    file: &LocWorkspaceFile,
    speakers: &BTreeMap<String, LocCharacterSpeaker>,
    default_lang: &str,
) -> Vec<LocCharacterGroup> {
    let mut ordered: Vec<&LocCharacterSpeaker> = speakers.values().collect();
    ordered.sort_by_key(|s| s.line_idx);

    let mut groups: Vec<LocCharacterGroup> = Vec::new();
    let mut group_idx_by_name: BTreeMap<String, usize> = BTreeMap::new();

    for sp in ordered {
        let Some(line) = file.lines.get(sp.line_idx) else {
            continue;
        };
        let Some(parsed) = parse_sks_localizable_line(line) else {
            continue;
        };
        let inner = &line[parsed.quote_open_byte + 1..parsed.quote_close_byte];
        let default_val = extract_localized_value(inner, default_lang, default_lang);
        let is_empty_name = inner.trim().is_empty()
            || (default_val.trim().is_empty()
                && ALL_SCRIPT_LANGUAGES
                    .iter()
                    .all(|(tag, _, _)| extract_localized_value(inner, tag, default_lang).trim().is_empty()));

        if is_empty_name {
            let id = groups.len();
            groups.push(LocCharacterGroup {
                id,
                aliases: vec![sp.alias.clone()],
                first_line_idx: sp.line_idx,
                is_empty_name: true,
            });
            continue;
        }

        if let Some(&existing_idx) = group_idx_by_name.get(&default_val) {
            groups[existing_idx].aliases.push(sp.alias.clone());
        } else {
            let id = groups.len();
            group_idx_by_name.insert(default_val, id);
            groups.push(LocCharacterGroup {
                id,
                aliases: vec![sp.alias.clone()],
                first_line_idx: sp.line_idx,
                is_empty_name: false,
            });
        }
    }

    groups
}

fn parse_story_entries(file: &LocWorkspaceFile) -> Vec<LocEntry> {
    let mut out = Vec::new();
    for (line_idx, line) in file.lines.iter().enumerate() {
        let Some(parsed) = parse_sks_localizable_line(line) else {
            continue;
        };
        let (kind, speaker_alias) = match parsed.kind {
            SksLineKind::Dialogue { speaker } => (LocEntryKind::Dialogue, speaker),
            SksLineKind::Narration => (LocEntryKind::Narration, None),
            SksLineKind::MenuOption => (LocEntryKind::MenuOption, None),
            SksLineKind::CharacterDef { .. } => continue,
        };
        out.push(LocEntry {
            rel_path: file.rel_path.clone(),
            line_idx,
            kind,
            speaker_alias,
            raw_quoted_range: (parsed.quote_open_byte + 1)..parsed.quote_close_byte,
        });
    }
    out
}

fn verify_disk_unmodified(file: &LocWorkspaceFile) -> Result<(), String> {
    let disk_now = fs::read_to_string(&file.abs_path)
        .map_err(|e| format!("无法读取磁盘文件 {}：{e}", file.rel_path))?;
    if disk_now != file.original_disk {
        return Err(format!(
            "文件 {} 已被外部修改，已中止保存以避免覆盖冲突",
            file.rel_path
        ));
    }
    Ok(())
}

fn atomic_write_workspace_file(
    file: &mut LocWorkspaceFile,
    ts_nanos: u128,
    seq: usize,
) -> Result<(), String> {
    let content = file.raw_text();
    let parent = file
        .abs_path
        .parent()
        .ok_or_else(|| format!("无效文件路径：{}", file.abs_path.display()))?;
    let tmp_path = parent.join(format!(".loc_{ts_nanos}_{seq}.tmp"));
    fs::write(&tmp_path, content.as_bytes()).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("写入临时文件失败 {}：{e}", file.rel_path)
    })?;
    if let Err(e) = fs::rename(&tmp_path, &file.abs_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("替换目标文件失败 {}：{e}", file.rel_path));
    }
    file.original_disk = content;
    file.dirty = false;
    Ok(())
}

fn move_active_cursor(active: &mut ActiveInput, target_cursor: usize, extend: bool) {
    if extend {
        if active.anchor.is_none() {
            active.anchor = Some(active.cursor);
        }
    } else {
        active.anchor = None;
    }
    active.cursor = target_cursor.min(active.text.chars().count());
    active.need_scroll_cursor = true;
}

fn delete_active_selection(active: &mut ActiveInput) {
    let Some((s, e)) = active.selection_range() else {
        return;
    };
    let head: String = active.text.chars().take(s).collect();
    let tail: String = active.text.chars().skip(e).collect();
    active.text = format!("{head}{tail}");
    active.cursor = s;
    active.anchor = None;
    active.need_scroll_cursor = true;
}

fn insert_into_active(active: &mut ActiveInput, ins: &str) {
    if active.selection_range().is_some() {
        delete_active_selection(active);
    }
    let byte_idx = char_to_byte_idx(&active.text, active.cursor);
    let mut next = String::with_capacity(active.text.len() + ins.len());
    next.push_str(&active.text[..byte_idx]);
    next.push_str(ins);
    next.push_str(&active.text[byte_idx..]);
    active.text = next;
    active.cursor += ins.chars().count();
    active.anchor = None;
    active.need_scroll_cursor = true;
}

fn remove_char_at(s: &str, char_idx: usize) -> String {
    let start = char_to_byte_idx(s, char_idx);
    let end = char_to_byte_idx(s, char_idx + 1);
    let mut out = String::with_capacity(s.len());
    out.push_str(&s[..start]);
    out.push_str(&s[end..]);
    out
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

fn point_in_rect(x: f32, y: f32, r: [f32; 4]) -> bool {
    r[2] > 0.0 && r[3] > 0.0 && x >= r[0] && x <= r[0] + r[2] && y >= r[1] && y <= r[1] + r[3]
}

fn intersect_rect(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let x1 = a[0].max(b[0]);
    let y1 = a[1].max(b[1]);
    let x2 = (a[0] + a[2]).min(b[0] + b[2]);
    let y2 = (a[1] + a[3]).min(b[1] + b[3]);
    [x1, y1, (x2 - x1).max(0.0), (y2 - y1).max(0.0)]
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

fn push_quad(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    color: [f32; 4],
    border_color: [f32; 4],
    border_width: f32,
) {
    cmds.push(UiDrawCommand::Quad {
        rect,
        uv: [0.0, 0.0, 1.0, 1.0],
        color,
        border_color,
        border_width,
        radius: 0.0,
        texture: Option::<TextureKey>::None,
    });
}

#[allow(clippy::too_many_arguments)]
fn push_text(
    cmds: &mut Vec<UiDrawCommand>,
    text: &mut TextEngine,
    content: &str,
    rect: [f32; 4],
    font_size: f32,
    weight: u16,
    align: &str,
    color: [f32; 4],
    pixel_scale: [f32; 2],
    opts: TextRenderOptions<'_>,
) {
    if content.is_empty() || rect[2] <= 1.0 || rect[3] <= 1.0 {
        return;
    }
    let glyphs = text.layout_text_with_opts(
        content,
        rect,
        [0.0; 4],
        FONT_UI,
        font_size,
        weight,
        font_size * 1.32,
        0.0,
        align,
        color,
        None,
        None,
        true,
        true,
        pixel_scale,
        opts,
    );
    if !glyphs.is_empty() {
        cmds.push(UiDrawCommand::GlyphRun { glyphs });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_temp_project(name: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("saki_loc_panel_{name}_{ts}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("GameScript/configs")).unwrap();
        fs::create_dir_all(root.join("GameScript/labels")).unwrap();
        root
    }

    #[test]
    fn loads_sks_excludes_configs_links_speakers_and_edits_losslessly() {
        let root = create_temp_project("load_edit");
        fs::write(
            root.join("GameScript/configs/configs.sks"),
            "window_title : \"不应出现在多语言\"\r\nscript_default_language = zhs\r\n",
        )
        .unwrap();
        fs::write(
            root.join("GameScript/configs/characters.sks"),
            "nan : \"/zhs 楠/ /en Nan/\" : nan_res at pose1\n",
        )
        .unwrap();
        fs::write(
            root.join("GameScript/labels/cp0_001.sks"),
            "// 注释\r\nlabel start\r\n  nan\"/zhs 早上好/ /en Good morning/\" happy // 问候\r\n  \"旁白行\"\r\n  \"/zhs 去公园/\" lbl_park\r\n",
        )
        .unwrap();

        let mut panel = LocalizationPanel::new();
        panel.load_project(&root, "zhs");

        // configs.sks 与 characters.sks 不进入剧情文件下拉列表
        assert_eq!(panel.files.len(), 1);
        assert_eq!(panel.files[0].rel_path, "GameScript/labels/cp0_001.sks");
        assert_eq!(panel.entries_by_file[0].len(), 3);
        assert_eq!(panel.languages(), &["zhs", "en"]);
        assert!(panel.speakers.contains_key("nan"));
        assert!(!panel.is_dirty());

        // 渲染一帧以生成命中框：台词视图下不应存在逐句重复的角色名输入框
        let mut te = TextEngine::new();
        let cmds = panel.render([793.0, 68.0, 487.0, 652.0], &mut te, [1.0, 1.0]);
        assert!(!cmds.is_empty());
        assert!(!panel.hits.iter().any(|h| matches!(
            h.kind,
            HitKind::FocusInput {
                target: InputTarget::CharacterGroup { .. } | InputTarget::CharacterAlias { .. },
                ..
            }
        )));

        // 切换到「角色名」固定入口并修改角色英文译名（联动 characters.sks）
        panel.set_view_mode(LocViewMode::Characters);
        let char_cmds = panel.render([793.0, 68.0, 487.0, 652.0], &mut te, [1.0, 1.0]);
        assert!(!char_cmds.is_empty());
        assert_eq!(panel.character_groups().len(), 1);
        let group_id = panel.character_groups()[0].id;
        panel.active_input = Some(ActiveInput::new(
            InputTarget::CharacterGroup {
                group_id,
                lang: "en",
            },
            "Nan".into(),
            [0.0; 4],
            None,
        ));
        let _ = panel.on_key(
            AppKey::Char("a".into()),
            AppModifiers {
                super_key: true,
                ..Default::default()
            },
            &mut te,
            [1.0, 1.0],
        );
        assert!(panel.on_text_commit("Kusunoki"));
        assert_eq!(panel.speaker_display_name("nan", "en").as_deref(), Some("Kusunoki"));
        assert!(panel.is_dirty());

        // 切回台词视图修改中文台词（含富文本自动全角闭合）
        panel.set_view_mode(LocViewMode::Story);
        panel.active_input = Some(ActiveInput::new(
            InputTarget::EntryText {
                file_idx: 0,
                entry_idx: 0,
                lang: "zhs",
            },
            "早上好".into(),
            [0.0; 4],
            None,
        ));
        let _ = panel.on_key(
            AppKey::Char("a".into()),
            AppModifiers {
                super_key: true,
                ..Default::default()
            },
            &mut te,
            [1.0, 1.0],
        );
        assert!(panel.on_text_commit("[size=1.2]晚安[/size]"));
        assert_eq!(
            panel.entry_value(0, 0, "zhs").as_deref(),
            Some("[size=1.2]晚安[／size]")
        );
        // 保留 CRLF 与行尾注释
        let raw_story = panel.file_raw_text("GameScript/labels/cp0_001.sks").unwrap();
        assert!(raw_story.contains("\r\n"));
        assert!(raw_story.contains(
            "  nan\"/zhs [size=1.2]晚安[／size]/ /en Good morning/\" happy // 问候\r\n"
        ));

        // 原子保存
        let saved = panel.save_all().unwrap();
        assert_eq!(saved.len(), 2);
        assert!(!panel.is_dirty());
        let disk_ch = fs::read_to_string(root.join("GameScript/configs/characters.sks")).unwrap();
        assert_eq!(disk_ch, "nan : \"/zhs 楠/ /en Kusunoki/\" : nan_res at pose1\n");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_invalid_bare_slash_and_detects_disk_conflict() {
        let root = create_temp_project("conflict");
        fs::write(
            root.join("GameScript/labels/cp0_001.sks"),
            "  \"/zhs 原文/ /en Original/\"\n",
        )
        .unwrap();

        let mut panel = LocalizationPanel::new();
        panel.load_project(&root, "zhs");
        let mut te = TextEngine::new();

        // 非法裸 `/` 被拦截，不破坏内存源码行
        panel.active_input = Some(ActiveInput::new(
            InputTarget::EntryText {
                file_idx: 0,
                entry_idx: 0,
                lang: "en",
            },
            "Original".into(),
            [0.0; 4],
            None,
        ));
        assert!(panel.on_text_commit("/oops"));
        assert!(panel.active_input.as_ref().unwrap().error.is_some());
        assert_eq!(panel.entry_value(0, 0, "en").as_deref(), Some("Original"));
        assert!(!panel.is_dirty());

        // 修复为合法值后成功写回内存
        let _ = panel.on_key(
            AppKey::Char("a".into()),
            AppModifiers {
                ctrl: true,
                ..Default::default()
            },
            &mut te,
            [1.0, 1.0],
        );
        assert!(panel.on_text_commit("Fixed"));
        assert!(panel.active_input.as_ref().unwrap().error.is_none());
        assert!(panel.is_dirty());

        // 模拟外部修改磁盘文件，触发冲突保护拒绝写入
        fs::write(
            root.join("GameScript/labels/cp0_001.sks"),
            "  \"/zhs 外部已改/ /en External/\"\n",
        )
        .unwrap();
        let err = panel.save_all().unwrap_err();
        assert!(err.contains("冲突"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn locate_current_switches_file_and_page_and_adds_language_slots() {
        let root = create_temp_project("locate");
        fs::write(
            root.join("GameScript/labels/start.sks"),
            "  \"开场\"\n",
        )
        .unwrap();
        let mut big = String::new();
        for i in 1..=25 {
            big.push_str(&format!("  \"/zhs 第{i}句/\"\n"));
        }
        fs::write(root.join("GameScript/labels/cp1.sks"), big).unwrap();

        let mut panel = LocalizationPanel::new();
        panel.load_project(&root, "zhs");
        assert_eq!(panel.current_file_rel_path(), Some("GameScript/labels/start.sks"));

        // 定位到 cp1.sks 第 23 行 -> 应自动切换到 cp1.sks 第 2 页（索引 1）
        panel.set_current_exec_location(Some(("GameScript/labels/cp1.sks", 23)));
        panel.locate_current();
        assert_eq!(panel.current_file_rel_path(), Some("GameScript/labels/cp1.sks"));
        assert_eq!(panel.page, 1);

        // 批量添加日文槽位
        let added = panel.add_language_slots_to_current_file("jp");
        assert_eq!(added, 25);
        assert!(panel.languages().contains(&"jp"));
        assert!(panel.visible_languages().contains(&"jp"));
        assert!(panel.files[1].lines[0].contains("/jp /"));

        // 点击卡片头触发 JumpToLine
        let mut te = TextEngine::new();
        let _ = panel.render([793.0, 68.0, 487.0, 652.0], &mut te, [1.0, 1.0]);
        let header_hit = panel
            .hits
            .iter()
            .find(|h| matches!(h.kind, HitKind::CardHeader { line_1based: 21, .. }))
            .expect("page 2 starts at line 21")
            .clone();
        let (consumed, evs) = panel.on_pointer_down(header_hit.rect[0] + 4.0, header_hit.rect[1] + 4.0);
        assert!(consumed);
        assert!(evs.contains(&LocPanelEvent::JumpToLine(
            "GameScript/labels/cp1.sks".into(),
            21
        )));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn character_entry_groups_multi_aliases_syncs_and_supports_override() {
        let root = create_temp_project("char_groups");
        fs::write(
            root.join("GameScript/configs/characters.sks"),
            concat!(
                "x : \"/zhs 主角/ /en Hero/\" : hero1 at pose1\n",
                "x2 : \"/zhs 主角/ /en Hero/\" : hero2 at pose2\n",
                "xnan : \"/zhs 主角/ /en Hero/\" : narrator\n",
                "ls : \"/zhs 伙伴/ /en Ally/\" : ally1 at pose1\n",
                "bookitem : \"\" : book at cp2item\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("GameScript/labels/cp0_001.sks"),
            "  x\"/zhs 第一句/ /en Line 1/\"\n  x2\"/zhs 第二句/ /en Line 2/\"\n",
        )
        .unwrap();

        let mut panel = LocalizationPanel::new();
        panel.load_project(&root, "zhs");
        let mut te = TextEngine::new();

        // 3 个「主角」别名合并为 1 组，「伙伴」1 组，空名 bookitem 默认隐藏
        assert_eq!(panel.character_groups().len(), 3);
        assert_eq!(panel.visible_character_group_indices().len(), 2);
        assert_eq!(panel.empty_character_group_count(), 1);
        assert_eq!(
            panel.character_groups()[0].aliases,
            vec!["x".to_string(), "x2".to_string(), "xnan".to_string()]
        );

        // 台词视图下按 Tab 仅在台词输入框之间跳转，不经过角色名
        let _ = panel.render([793.0, 68.0, 487.0, 652.0], &mut te, [1.0, 1.0]);
        panel.active_input = Some(ActiveInput::new(
            InputTarget::EntryText {
                file_idx: 0,
                entry_idx: 0,
                lang: "zhs",
            },
            "第一句".into(),
            [0.0; 4],
            None,
        ));
        let _ = panel.on_key(AppKey::Tab, AppModifiers::default(), &mut te, [1.0, 1.0]);
        assert_eq!(
            panel.active_input.as_ref().unwrap().target,
            InputTarget::EntryText {
                file_idx: 0,
                entry_idx: 0,
                lang: "en",
            }
        );
        let _ = panel.on_key(AppKey::Tab, AppModifiers::default(), &mut te, [1.0, 1.0]);
        assert_eq!(
            panel.active_input.as_ref().unwrap().target,
            InputTarget::EntryText {
                file_idx: 0,
                entry_idx: 1,
                lang: "zhs",
            }
        );

        // 点击台词卡片头上的「角色」直达按钮 -> 切换到角色名视图
        let jump_hit = panel
            .hits
            .iter()
            .find(|h| matches!(&h.kind, HitKind::JumpToCharacter(a) if a == "x2"))
            .expect("dialogue card should provide jump-to-character button")
            .clone();
        let (consumed, _) = panel.on_pointer_down(jump_hit.rect[0] + 4.0, jump_hit.rect[1] + 4.0);
        assert!(consumed);
        assert_eq!(panel.view_mode(), LocViewMode::Characters);

        // 在角色名视图修改整组英文译名 -> 3 个别名同时更新
        let _ = panel.render([793.0, 68.0, 487.0, 652.0], &mut te, [1.0, 1.0]);
        let group_id = panel.character_groups()[0].id;
        panel.active_input = Some(ActiveInput::new(
            InputTarget::CharacterGroup {
                group_id,
                lang: "en",
            },
            "Hero".into(),
            [0.0; 4],
            None,
        ));
        let _ = panel.on_key(
            AppKey::Char("a".into()),
            AppModifiers {
                super_key: true,
                ..Default::default()
            },
            &mut te,
            [1.0, 1.0],
        );
        assert!(panel.on_text_commit("Protagonist"));
        assert_eq!(panel.speaker_display_name("x", "en").as_deref(), Some("Protagonist"));
        assert_eq!(panel.speaker_display_name("x2", "en").as_deref(), Some("Protagonist"));
        assert_eq!(panel.speaker_display_name("xnan", "en").as_deref(), Some("Protagonist"));
        assert_eq!(
            panel.character_group_value_state(group_id, "en"),
            Some(("Protagonist".to_string(), false))
        );

        // 展开分组后单独覆写 x2 -> 组内标记为 divergent，其余别名不受影响
        panel.expanded_char_groups.insert(group_id);
        let _ = panel.render([793.0, 68.0, 487.0, 652.0], &mut te, [1.0, 1.0]);
        panel.active_input = Some(ActiveInput::new(
            InputTarget::CharacterAlias {
                alias: "x2".into(),
                lang: "en",
            },
            "Protagonist".into(),
            [0.0; 4],
            None,
        ));
        let _ = panel.on_key(
            AppKey::Char("a".into()),
            AppModifiers {
                super_key: true,
                ..Default::default()
            },
            &mut te,
            [1.0, 1.0],
        );
        assert!(panel.on_text_commit("Protagonist Alt"));
        assert_eq!(panel.speaker_display_name("x", "en").as_deref(), Some("Protagonist"));
        assert_eq!(panel.speaker_display_name("x2", "en").as_deref(), Some("Protagonist Alt"));
        assert_eq!(
            panel.character_group_value_state(group_id, "en"),
            Some(("Protagonist".to_string(), true))
        );

        // 点击角色卡片头触发 OpenInEditor 打开 characters.sks
        let _ = panel.render([793.0, 68.0, 487.0, 652.0], &mut te, [1.0, 1.0]);
        let open_hit = panel
            .hits
            .iter()
            .find(|h| {
                matches!(
                    &h.kind,
                    HitKind::OpenInEditor {
                        line_1based: 1,
                        ..
                    }
                )
            })
            .expect("character header should emit OpenInEditor")
            .clone();
        let (consumed, evs) = panel.on_pointer_down(open_hit.rect[0] + 4.0, open_hit.rect[1] + 4.0);
        assert!(consumed);
        assert!(evs.contains(&LocPanelEvent::OpenInEditor(
            "GameScript/configs/characters.sks".into(),
            1
        )));

        let _ = fs::remove_dir_all(&root);
    }
}
