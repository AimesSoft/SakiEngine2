//! 内置原生 GPU 渲染多行 `.rpy` 代码编辑器（零外部 IDE 依赖，基于 `ropey` + `parley + swash` + `UiDrawCommand`）。
//!
//! 核心能力：
//! - `ropey::Rope` 高性能文本缓冲区 + O(1) 共享快照撤销/重做栈（`Cmd+Z` / `Cmd+Shift+Z`）
//! - 鼠标点击精确定位 / 拖拽选区 / 双击选词 / 滚轮滚动
//! - 方向键 / `Home` / `End` / `PageUp` / `PageDown` / `Tab` & `Shift+Tab` 4 空格缩进 / 自动继承缩进
//! - 中文 IME 预编辑与上屏、复制/剪切/粘贴、全选、页内查找（`Cmd+F`）
//! - `.rpy` 专属语法着色、4 空格缩进参考线、`GameVm` 当前执行行高亮（`▶`）与点击行号直跳
//! - 与右侧「舞台调试器」无缝打通：`insert_rpy_snippet` 自动按缩进插入光标行并支持保存热重载。

pub mod syntax;

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;
use ropey::Rope;
use saki_app::{AppKey, AppModifiers};
use saki_renderer::{TextureKey, UiDrawCommand};
use saki_script::locale::{
    ALL_SCRIPT_LANGUAGES, DEFAULT_SCRIPT_LANGUAGE, ProjectedSksLine, bcp47_locale_for_lang,
    language_display_name, normalize_language_tag, project_sks_line, replace_line_localized_value,
};
use saki_ui_native::text::{TextEngine, TextRenderOptions};

use crate::syntax::highlight_script_line_with_rich_tags;
pub use crate::syntax::EditorTheme;

const FONT_CODE: &str = "Menlo, SF Mono, PingFang SC, Hiragino Sans GB";
const FONT_UI: &str = "PingFang SC";
const CODE_FONT_SIZE: f32 = 12.0;
const LINE_HEIGHT: f32 = 18.0;
const TOOLBAR_H: f32 = 28.0;
const GUTTER_WIDTH: f32 = 58.0;
const HSCROLL_HEIGHT: f32 = 10.0;
const TEXT_PAD_X: f32 = 8.0;
const TEXT_PAD_Y: f32 = 6.0;
const RICH_PREVIEW_SIZE_CLAMP: (f32, f32) = (0.7, 1.35);
const UNDO_HISTORY_LIMIT: usize = 400;
const UNDO_COALESCE_WINDOW_MS: u128 = 500;

const fn rgba(r: u8, g: u8, b: u8, a: f32) -> [f32; 4] {
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, a]
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EditorPalette {
    pub bg: [f32; 4],
    pub gutter: [f32; 4],
    pub border: [f32; 4],
    pub gutter_text: [f32; 4],
    pub gutter_active: [f32; 4],
    pub cur_line: [f32; 4],
    pub exec_line: [f32; 4],
    pub exec_accent: [f32; 4],
    pub selection: [f32; 4],
    pub find_match: [f32; 4],
    pub find_active: [f32; 4],
    pub indent_guide: [f32; 4],
    pub caret: [f32; 4],
    pub ime_bg: [f32; 4],
    pub ime_text: [f32; 4],
    pub scroll_track: [f32; 4],
    pub scroll_thumb: [f32; 4],
    pub scroll_thumb_hover: [f32; 4],
    pub find_bar_bg: [f32; 4],
    pub find_bar_border: [f32; 4],
    pub find_btn_bg: [f32; 4],
    pub find_btn_active_bg: [f32; 4],
    pub find_text: [f32; 4],
    pub voice_bg: [f32; 4],
    pub voice_bg_active: [f32; 4],
    pub voice_bg_hover: [f32; 4],
    pub voice_border: [f32; 4],
    pub voice_border_active: [f32; 4],
    pub voice_icon: [f32; 4],
    pub voice_icon_hover: [f32; 4],
    pub toolbar_bg: [f32; 4],
    pub toolbar_divider: [f32; 4],
    pub toolbar_btn_bg: [f32; 4],
    pub toolbar_btn_active_bg: [f32; 4],
    pub toolbar_btn_hover_bg: [f32; 4],
    pub toolbar_btn_disabled_bg: [f32; 4],
    pub toolbar_btn_active_border: [f32; 4],
    pub toolbar_text: [f32; 4],
    pub toolbar_muted_text: [f32; 4],
    pub toolbar_disabled_text: [f32; 4],
    pub toolbar_error_text: [f32; 4],
    pub corner_radius: f32,
}

impl EditorPalette {
    pub fn for_theme(theme: EditorTheme) -> Self {
        palette(theme)
    }
}

fn palette(theme: EditorTheme) -> EditorPalette {
    match theme {
        EditorTheme::Dark => EditorPalette {
            bg: [0.122, 0.122, 0.125, 1.0], // #1f1f1f VS Code Dark Modern
            gutter: [0.105, 0.105, 0.110, 1.0], // #1b1b1c
            border: [0.17, 0.17, 0.18, 1.0], // #2b2b2b
            gutter_text: [0.44, 0.44, 0.48, 1.0],
            gutter_active: [0.82, 0.82, 0.85, 1.0],
            cur_line: [1.0, 1.0, 1.0, 0.035],
            exec_line: [0.216, 0.580, 1.0, 0.12],
            exec_accent: [0.216, 0.580, 1.0, 0.90],
            selection: [0.15, 0.31, 0.47, 0.55],
            find_match: [0.62, 0.46, 0.18, 0.30],
            find_active: [0.76, 0.48, 0.18, 0.52],
            indent_guide: [1.0, 1.0, 1.0, 0.055],
            caret: [0.68, 0.80, 0.96, 1.0],
            ime_bg: [0.055, 0.388, 0.612, 0.35],
            ime_text: [1.0, 1.0, 1.0, 1.0],
            scroll_track: [0.09, 0.09, 0.10, 0.92],
            scroll_thumb: [1.0, 1.0, 1.0, 0.24],
            scroll_thumb_hover: [1.0, 1.0, 1.0, 0.44],
            find_bar_bg: [0.10, 0.12, 0.17, 0.97],
            find_bar_border: [0.35, 0.62, 0.96, 0.65],
            find_btn_bg: [0.16, 0.19, 0.26, 1.0],
            find_btn_active_bg: [0.22, 0.27, 0.36, 1.0],
            find_text: [0.82, 0.82, 0.85, 1.0],
            voice_bg: [0.14, 0.30, 0.25, 0.78],
            voice_bg_active: [0.18, 0.44, 0.34, 0.90],
            voice_bg_hover: [0.20, 0.56, 0.42, 0.96],
            voice_border: [0.30, 0.74, 0.56, 0.62],
            voice_border_active: [0.44, 0.94, 0.72, 0.95],
            voice_icon: [0.46, 0.95, 0.72, 0.98],
            voice_icon_hover: [1.0, 1.0, 1.0, 1.0],
            toolbar_bg: rgba(0x25, 0x25, 0x26, 1.0),
            toolbar_divider: rgba(0x38, 0x38, 0x3B, 1.0),
            toolbar_btn_bg: rgba(0x2D, 0x2D, 0x30, 1.0),
            toolbar_btn_active_bg: rgba(0x22, 0x3C, 0x54, 1.0),
            toolbar_btn_hover_bg: rgba(0x36, 0x36, 0x3A, 1.0),
            toolbar_btn_disabled_bg: rgba(0x22, 0x22, 0x24, 1.0),
            toolbar_btn_active_border: rgba(0x4E, 0x8F, 0xD1, 1.0),
            toolbar_text: rgba(0xDC, 0xDC, 0xE0, 1.0),
            toolbar_muted_text: rgba(0x8E, 0x90, 0x99, 1.0),
            toolbar_disabled_text: rgba(0x5A, 0x5C, 0x64, 1.0),
            toolbar_error_text: rgba(0xF1, 0x7A, 0x7A, 1.0),
            corner_radius: 3.0,
        },
        EditorTheme::Light => EditorPalette {
            bg: rgba(0xFA, 0xF8, 0xF2, 1.0),                 // #FAF8F2 暖象牙纸
            gutter: rgba(0xF2, 0xEF, 0xE6, 1.0),             // #F2EFE6 暖纸行号槽
            border: rgba(0xD5, 0xD0, 0xC3, 1.0),             // #D5D0C3 暖石框线
            gutter_text: rgba(0x7A, 0x87, 0x82, 1.0),        // #7A8782
            gutter_active: rgba(0x1E, 0x35, 0x30, 1.0),      // #1E3530
            cur_line: rgba(0xE9, 0xF0, 0xEF, 1.0),           // #E9F0EF 柔和冷青水洗
            exec_line: rgba(0xE2, 0xEF, 0xF1, 1.0),          // #E2EFF1
            exec_accent: rgba(0x3E, 0x92, 0xA8, 1.0),        // #3E92A8 矿物青
            selection: rgba(0x3E, 0x92, 0xA8, 0.22),         // rgba(62, 146, 168, 0.22)
            find_match: rgba(0xC2, 0x7B, 0x38, 0.24),        // rgba(194, 123, 56, 0.24)
            find_active: rgba(0xC2, 0x7B, 0x38, 0.46),       // rgba(194, 123, 56, 0.46)
            indent_guide: rgba(0xE4, 0xDF, 0xD3, 1.0),       // #E4DFD3
            caret: rgba(0x2C, 0x72, 0x82, 1.0),              // #2C7282
            ime_bg: rgba(0xE2, 0xEF, 0xF1, 1.0),             // #E2EFF1
            ime_text: rgba(0x1E, 0x35, 0x30, 1.0),           // #1E3530
            scroll_track: rgba(0xEE, 0xEC, 0xE3, 1.0),       // #EEECE3
            scroll_thumb: rgba(0x2B, 0x45, 0x3F, 0.22),      // rgba(43, 69, 63, 0.22)
            scroll_thumb_hover: rgba(0x2B, 0x45, 0x3F, 0.38),// rgba(43, 69, 63, 0.38)
            find_bar_bg: rgba(0xF4, 0xF1, 0xE8, 1.0),        // #F4F1E8 暖羊皮纸
            find_bar_border: rgba(0x2B, 0x45, 0x3F, 1.0),    // #2B453F 深森林板岩框线
            find_btn_bg: rgba(0xFA, 0xF8, 0xF2, 1.0),        // #FAF8F2
            find_btn_active_bg: rgba(0xE2, 0xEF, 0xF1, 1.0), // #E2EFF1
            find_text: rgba(0x1E, 0x35, 0x30, 1.0),          // #1E3530
            voice_bg: rgba(0xE6, 0xF2, 0xE7, 1.0),           // #E6F2E7 柔鼠尾草绿
            voice_bg_active: rgba(0xD5, 0xEA, 0xD7, 1.0),    // #D5EAD7
            voice_bg_hover: rgba(0xD5, 0xEA, 0xD7, 1.0),     // #D5EAD7
            voice_border: rgba(0x4D, 0x8F, 0x55, 1.0),       // #4D8F55
            voice_border_active: rgba(0x2B, 0x5A, 0x31, 1.0),// #2B5A31
            voice_icon: rgba(0x2B, 0x5A, 0x31, 1.0),         // #2B5A31
            voice_icon_hover: rgba(0x2B, 0x5A, 0x31, 1.0),   // #2B5A31
            toolbar_bg: rgba(0xF4, 0xF1, 0xE8, 1.0),
            toolbar_divider: rgba(0x2B, 0x45, 0x3F, 1.0),
            toolbar_btn_bg: rgba(0xFA, 0xF8, 0xF2, 1.0),
            toolbar_btn_active_bg: rgba(0xE2, 0xEF, 0xF1, 1.0),
            toolbar_btn_hover_bg: rgba(0xE9, 0xF0, 0xEF, 1.0),
            toolbar_btn_disabled_bg: rgba(0xEE, 0xEA, 0xDF, 1.0),
            toolbar_btn_active_border: rgba(0x2C, 0x72, 0x82, 1.0),
            toolbar_text: rgba(0x1E, 0x35, 0x30, 1.0),
            toolbar_muted_text: rgba(0x65, 0x72, 0x6D, 1.0),
            toolbar_disabled_text: rgba(0x9C, 0xA4, 0x9F, 1.0),
            toolbar_error_text: rgba(0xA6, 0x42, 0x4B, 1.0),
            corner_radius: 0.0,
        },
        EditorTheme::MisarinLight => EditorPalette {
            bg: rgba(0xFB, 0xF9, 0xFC, 1.0),
            gutter: rgba(0xF4, 0xEF, 0xF7, 1.0),
            border: rgba(0xDF, 0xD5, 0xE6, 1.0),
            gutter_text: rgba(0x88, 0x7B, 0x96, 1.0),
            gutter_active: rgba(0x36, 0x26, 0x45, 1.0),
            cur_line: rgba(0xF4, 0xEA, 0xF5, 1.0),
            exec_line: rgba(0xF9, 0xE8, 0xF1, 1.0),
            exec_accent: rgba(0xA3, 0x48, 0x78, 1.0),
            selection: rgba(0xA3, 0x48, 0x78, 0.20),
            find_match: rgba(0xC9, 0x7A, 0x4A, 0.24),
            find_active: rgba(0xC9, 0x7A, 0x4A, 0.45),
            indent_guide: rgba(0xE8, 0xDF, 0xEE, 1.0),
            caret: rgba(0xA3, 0x48, 0x78, 1.0),
            ime_bg: rgba(0xF3, 0xE4, 0xEE, 1.0),
            ime_text: rgba(0x2D, 0x22, 0x38, 1.0),
            scroll_track: rgba(0xF2, 0xEC, 0xF6, 1.0),
            scroll_thumb: rgba(0x6C, 0x52, 0x7D, 0.24),
            scroll_thumb_hover: rgba(0x6C, 0x52, 0x7D, 0.42),
            find_bar_bg: rgba(0xF6, 0xF1, 0xF9, 1.0),
            find_bar_border: rgba(0xB8, 0x9E, 0xC7, 1.0),
            find_btn_bg: rgba(0xFB, 0xF9, 0xFC, 1.0),
            find_btn_active_bg: rgba(0xF2, 0xE2, 0xEE, 1.0),
            find_text: rgba(0x2D, 0x22, 0x38, 1.0),
            voice_bg: rgba(0xE7, 0xF3, 0xEC, 1.0),
            voice_bg_active: rgba(0xD3, 0xEB, 0xDE, 1.0),
            voice_bg_hover: rgba(0xD3, 0xEB, 0xDE, 1.0),
            voice_border: rgba(0x4C, 0x91, 0x6F, 1.0),
            voice_border_active: rgba(0x2E, 0x69, 0x4C, 1.0),
            voice_icon: rgba(0x2E, 0x69, 0x4C, 1.0),
            voice_icon_hover: rgba(0x2E, 0x69, 0x4C, 1.0),
            toolbar_bg: rgba(0xF6, 0xF1, 0xF9, 1.0),
            toolbar_divider: rgba(0xCE, 0xBE, 0xDA, 1.0),
            toolbar_btn_bg: rgba(0xFB, 0xF9, 0xFC, 1.0),
            toolbar_btn_active_bg: rgba(0xF2, 0xE2, 0xEE, 1.0),
            toolbar_btn_hover_bg: rgba(0xF4, 0xEA, 0xF5, 1.0),
            toolbar_btn_disabled_bg: rgba(0xF1, 0xEB, 0xF5, 1.0),
            toolbar_btn_active_border: rgba(0xA3, 0x48, 0x78, 1.0),
            toolbar_text: rgba(0x2D, 0x22, 0x38, 1.0),
            toolbar_muted_text: rgba(0x74, 0x68, 0x82, 1.0),
            toolbar_disabled_text: rgba(0xA8, 0x9C, 0xB5, 1.0),
            toolbar_error_text: rgba(0xB3, 0x47, 0x36, 1.0),
            corner_radius: 4.0,
        },
        EditorTheme::MisarinDark => EditorPalette {
            bg: rgba(0x1B, 0x18, 0x22, 1.0),
            gutter: rgba(0x16, 0x13, 0x1C, 1.0),
            border: rgba(0x34, 0x2D, 0x42, 1.0),
            gutter_text: rgba(0x77, 0x6C, 0x8A, 1.0),
            gutter_active: rgba(0xE8, 0xDF, 0xF2, 1.0),
            cur_line: rgba(0xE6, 0x8A, 0xB8, 0.07),
            exec_line: rgba(0xE6, 0x8A, 0xB8, 0.15),
            exec_accent: rgba(0xE6, 0x8A, 0xB8, 0.92),
            selection: rgba(0x9E, 0x4F, 0x7D, 0.42),
            find_match: rgba(0xC9, 0x8C, 0x4A, 0.28),
            find_active: rgba(0xDE, 0x94, 0x48, 0.50),
            indent_guide: rgba(0xEE, 0xE6, 0xF5, 0.07),
            caret: rgba(0xF0, 0x8C, 0xBE, 1.0),
            ime_bg: rgba(0x78, 0x44, 0x6D, 0.48),
            ime_text: rgba(0xFF, 0xFF, 0xFF, 1.0),
            scroll_track: rgba(0x15, 0x12, 0x1B, 0.94),
            scroll_thumb: rgba(0xD8, 0xC8, 0xE8, 0.24),
            scroll_thumb_hover: rgba(0xD8, 0xC8, 0xE8, 0.44),
            find_bar_bg: rgba(0x22, 0x1E, 0x2B, 0.97),
            find_bar_border: rgba(0xB7, 0x8C, 0xE8, 0.65),
            find_btn_bg: rgba(0x2C, 0x26, 0x38, 1.0),
            find_btn_active_bg: rgba(0x41, 0x30, 0x4C, 1.0),
            find_text: rgba(0xEE, 0xE6, 0xF5, 1.0),
            voice_bg: rgba(0x1D, 0x38, 0x32, 0.84),
            voice_bg_active: rgba(0x24, 0x4E, 0x43, 0.92),
            voice_bg_hover: rgba(0x2B, 0x60, 0x52, 0.96),
            voice_border: rgba(0x52, 0xAD, 0x8C, 0.66),
            voice_border_active: rgba(0x74, 0xD9, 0xB3, 0.95),
            voice_icon: rgba(0x88, 0xE6, 0xC3, 0.98),
            voice_icon_hover: [1.0, 1.0, 1.0, 1.0],
            toolbar_bg: rgba(0x22, 0x1E, 0x2B, 1.0),
            toolbar_divider: rgba(0x3B, 0x33, 0x4B, 1.0),
            toolbar_btn_bg: rgba(0x2B, 0x25, 0x36, 1.0),
            toolbar_btn_active_bg: rgba(0x44, 0x2D, 0x46, 1.0),
            toolbar_btn_hover_bg: rgba(0x35, 0x2E, 0x44, 1.0),
            toolbar_btn_disabled_bg: rgba(0x1F, 0x1B, 0x27, 1.0),
            toolbar_btn_active_border: rgba(0xE6, 0x8A, 0xB8, 1.0),
            toolbar_text: rgba(0xEE, 0xE6, 0xF5, 1.0),
            toolbar_muted_text: rgba(0x9A, 0x8E, 0xAE, 1.0),
            toolbar_disabled_text: rgba(0x63, 0x58, 0x76, 1.0),
            toolbar_error_text: rgba(0xF5, 0x82, 0x8E, 1.0),
            corner_radius: 4.0,
        },
    }
}

/// SKS 舞台调试器智能演出编辑指令（遵循「替换当前对话前同类语法，否则在当前对话前插入」规则）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SksStudioEdit {
    /// 切换当前对话行说话人；`None` 表示切换为旁白（剥离引号前角色前缀）。
    SwitchSpeaker { char_id: Option<String> },
    /// 切换角色姿势与差分（说话人匹配则原地改写当前对话行，否则向上替换同演出块内 `show` 或前置插入 `show`）。
    SwitchExpression {
        char_id: String,
        aliases: Vec<String>,
        pose: Option<String>,
        expr_layer1: Option<String>,
        clear_layer1: bool,
        expr_layer2: Option<String>,
        clear_layer2: bool,
        default_pos: Option<String>,
    },
    /// 在当前对白/旁白行尾安全追加、替换或清除指定标签组内的标签（如主角对话框头像差分标签）。
    SetDialogueTag {
        tag: Option<String>,
        managed_tags: Vec<String>,
        preserve_dense_fast_prefix: bool,
        midline_switch_tags: Vec<String>,
    },
    /// 在当前演出位置前置插入一条通用 `.sks` 指令（用于项目自定义指令预设 Tab）。
    InsertCommand { command: String },
    /// 切换当前 CG / CG 差分（向上替换同演出块内 `cg` 行并保留尾部参数，否则在当前对话前插入 `cg`）。
    SwitchCg { cg_spec: String },
    /// 切换背景（向上替换同演出块内 `scene`/`movie` 并保留尾部参数，否则在当前对话前插入 `scene`）。
    SwitchBackground { bg_name: String },
    /// 切换背景音乐（`None` 表示 `stop music`）。
    SwitchMusic { music_name: Option<String> },
    /// 切换/插入音效（`None` 表示 `stop sound`；`looping` 为 `true` 时附加 `loop`）。
    SwitchSound {
        sound_name: Option<String>,
        looping: bool,
    },
    /// 切换画布特效/覆盖层（`None` 表示 `hide canvas`）。
    SwitchCanvas { canvas_id: Option<String> },
    /// 切换站位：优先原地改写当前/锚定说话人对话行或同演出块内 `show` 行的 `at <pose_id>`
    /// （插在说话人差分后面、`an`/`repeat`/`with` 之前）；仅当同演出块无可用说话人行或 `show` 行时才前置插入 `show`。
    SwitchPose {
        pose_id: String,
        char_id: Option<String>,
        aliases: Vec<String>,
        attrs: Vec<String>,
        explicit_char: bool,
    },
    /// 切换/插入角色动画：优先原地改写当前/锚定说话人对话行或同演出块内 `show` 行的 `an <anim_name>`
    /// （插在说话人差分与 `at <pose>` 后面、`repeat`/`with` 之前）；仅当同演出块无可用说话人行或 `show` 行时才前置插入 `show`。
    SwitchAnimation {
        anim_name: String,
        char_id: Option<String>,
        aliases: Vec<String>,
        attrs: Vec<String>,
        default_pos: Option<String>,
        explicit_char: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditCoalesceKind {
    InsertChar,
    Backspace,
    DeleteForward,
}

#[derive(Debug, Clone, Copy)]
struct LastCoalesceEdit {
    kind: EditCoalesceKind,
    cursor_after: usize,
    lang_view: ScriptLangView,
    at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptLangView {
    All,
    Lang(&'static str),
}

#[derive(Debug, Clone)]
struct ProjectedLineEntry {
    proj: ProjectedSksLine,
    view_char_start: usize,
    view_char_len: usize,
}

#[derive(Debug, Clone)]
struct ProjectedDocCache {
    lines: Vec<ProjectedLineEntry>,
    total_chars: usize,
}

#[derive(Debug, Clone)]
struct UndoEntry {
    rope: Rope,
    cursor: usize,
    anchor: Option<usize>,
    lang_view: ScriptLangView,
    cursor_line: usize,
    cursor_col: usize,
    rev: u64,
}

#[derive(Debug, Clone)]
struct EditorDraftSnapshot {
    rope: Rope,
    disk_path: Option<PathBuf>,
    rel_path: String,
    cursor: usize,
    anchor: Option<usize>,
    preferred_col: Option<usize>,
    undo_stack: Vec<UndoEntry>,
    redo_stack: Vec<UndoEntry>,
    current_rev: u64,
    next_rev: u64,
    saved_rev: u64,
    scroll_y: f32,
    scroll_x: f32,
    lang_view: ScriptLangView,
    rich_preview: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorEvent {
    SaveRequested,
    JumpToLine(usize),
    PlayVoice(String),
    CopyText(String),
    CutText(String),
    PasteRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FindHitKind {
    Input,
    Prev,
    Next,
    Close,
}

pub struct RpyCodeEditor {
    rope: Rope,
    disk_path: Option<PathBuf>,
    rel_path: Option<String>,

    /// 光标位置（当前视图字符索引 `0..=view_len_chars()`）
    cursor: usize,
    /// 选区锚点（`Some(a)` 且 `a != cursor` 表示有选区，当前视图字符索引）
    anchor: Option<usize>,
    preferred_col: Option<usize>,

    undo_stack: Vec<UndoEntry>,
    redo_stack: Vec<UndoEntry>,
    current_rev: u64,
    next_rev: u64,
    saved_rev: u64,
    last_coalesce: Option<LastCoalesceEdit>,

    pub focused: bool,
    pub ime_preedit: String,
    scroll_y: f32,
    scroll_x: f32,
    content_max_width: f32,
    measured_max_width_rev: u64,
    need_ensure_cursor_x: bool,
    need_ensure_cursor_y: bool,
    dragging: bool,
    dragging_hscroll: Option<(f32, f32)>,
    hscroll_track_rect: [f32; 4],
    hscroll_thumb_rect: [f32; 4],
    pointer: [f32; 2],
    voice_hits: Vec<([f32; 4], String)>,
    playing_voice: Option<String>,
    last_click_time: Option<Instant>,
    last_click_pos: [f32; 2],
    last_rect: [f32; 4],
    caret_clock: f32,
    theme: EditorTheme,
    custom_palette: Option<EditorPalette>,

    // 富文本预览与 SKS 单语言投影
    rich_preview: bool,
    lang_view: ScriptLangView,
    default_script_language: &'static str,
    lang_dropdown_open: bool,
    toolbar_notice: Option<String>,
    undo_btn_rect: [f32; 4],
    redo_btn_rect: [f32; 4],
    rich_toggle_rect: [f32; 4],
    lang_dropdown_btn_rect: [f32; 4],
    lang_dropdown_menu_rect: [f32; 4],
    lang_option_hits: Vec<([f32; 4], ScriptLangView)>,
    projected_cache: Option<ProjectedDocCache>,

    // 页内查找 (Cmd+F)
    pub find_open: bool,
    pub find_focused: bool,
    pub find_query: String,
    find_matches: Vec<(usize, usize)>,
    find_active_idx: usize,
    find_hits: Vec<([f32; 4], FindHitKind)>,

    // 跨脚本切换时的未保存草稿缓存（按 rel_path 索引，防止自动或手动切文件丢失未保存修改与 Undo 栈）
    draft_buffers: HashMap<String, EditorDraftSnapshot>,
}

impl Default for RpyCodeEditor {
    fn default() -> Self {
        Self::new()
    }
}

impl RpyCodeEditor {
    pub fn new() -> Self {
        Self {
            rope: Rope::new(),
            disk_path: None,
            rel_path: None,
            cursor: 0,
            anchor: None,
            preferred_col: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            current_rev: 0,
            next_rev: 1,
            saved_rev: 0,
            last_coalesce: None,
            focused: false,
            ime_preedit: String::new(),
            scroll_y: 0.0,
            scroll_x: 0.0,
            content_max_width: 0.0,
            measured_max_width_rev: u64::MAX,
            need_ensure_cursor_x: false,
            need_ensure_cursor_y: false,
            dragging: false,
            dragging_hscroll: None,
            hscroll_track_rect: [0.0; 4],
            hscroll_thumb_rect: [0.0; 4],
            pointer: [-100.0, -100.0],
            voice_hits: Vec::new(),
            playing_voice: None,
            last_click_time: None,
            last_click_pos: [0.0, 0.0],
            last_rect: [0.0; 4],
            caret_clock: 0.0,
            theme: EditorTheme::Dark,
            custom_palette: None,
            rich_preview: false,
            lang_view: ScriptLangView::All,
            default_script_language: DEFAULT_SCRIPT_LANGUAGE,
            lang_dropdown_open: false,
            toolbar_notice: None,
            undo_btn_rect: [0.0; 4],
            redo_btn_rect: [0.0; 4],
            rich_toggle_rect: [0.0; 4],
            lang_dropdown_btn_rect: [0.0; 4],
            lang_dropdown_menu_rect: [0.0; 4],
            lang_option_hits: Vec::new(),
            projected_cache: None,
            find_open: false,
            find_focused: false,
            find_query: String::new(),
            find_matches: Vec::new(),
            find_active_idx: 0,
            find_hits: Vec::new(),
            draft_buffers: HashMap::new(),
        }
    }

    pub fn open_file(&mut self, disk_path: PathBuf, rel_path: String) -> Result<()> {
        let raw = fs::read_to_string(&disk_path)?;
        let normalized = raw.replace("\r\n", "\n");
        self.draft_buffers.remove(&rel_path);
        self.load_from_str(Some(disk_path), Some(rel_path), &normalized);
        Ok(())
    }

    /// 暂存当前未保存修改，并切换到目标脚本（若目标脚本存在未保存草稿则无损恢复其缓冲与 Undo/Redo 栈）。
    pub fn open_file_or_draft(&mut self, disk_path: PathBuf, rel_path: String) -> Result<()> {
        if self.rel_path.as_deref() == Some(rel_path.as_str()) {
            return Ok(());
        }
        self.stash_current_if_dirty();
        if let Some(draft) = self.draft_buffers.remove(&rel_path) {
            self.rope = draft.rope;
            self.disk_path = Some(disk_path).or(draft.disk_path);
            self.rel_path = Some(draft.rel_path);
            self.cursor = draft.cursor;
            self.anchor = draft.anchor;
            self.preferred_col = draft.preferred_col;
            self.undo_stack = draft.undo_stack;
            self.redo_stack = draft.redo_stack;
            self.current_rev = draft.current_rev;
            self.next_rev = draft.next_rev;
            self.saved_rev = draft.saved_rev;
            self.last_coalesce = None;
            self.scroll_y = draft.scroll_y;
            self.scroll_x = draft.scroll_x;
            self.content_max_width = 0.0;
            self.measured_max_width_rev = u64::MAX;
            self.need_ensure_cursor_x = false;
            self.need_ensure_cursor_y = false;
            self.dragging = false;
            self.dragging_hscroll = None;
            self.voice_hits.clear();
            self.playing_voice = None;
            self.ime_preedit.clear();
            self.lang_dropdown_open = false;
            self.toolbar_notice = None;
            self.rich_preview = draft.rich_preview;
            self.lang_view = draft.lang_view;
            self.rebuild_projected_cache();
            self.recompute_find_matches();
            return Ok(());
        }
        self.open_file(disk_path, rel_path)
    }

    fn stash_current_if_dirty(&mut self) {
        let Some(rel) = self.rel_path.clone() else {
            return;
        };
        if self.is_dirty() {
            self.draft_buffers.insert(
                rel.clone(),
                EditorDraftSnapshot {
                    rope: self.rope.clone(),
                    disk_path: self.disk_path.clone(),
                    rel_path: rel,
                    cursor: self.cursor,
                    anchor: self.anchor,
                    preferred_col: self.preferred_col,
                    undo_stack: self.undo_stack.clone(),
                    redo_stack: self.redo_stack.clone(),
                    current_rev: self.current_rev,
                    next_rev: self.next_rev,
                    saved_rev: self.saved_rev,
                    scroll_y: self.scroll_y,
                    scroll_x: self.scroll_x,
                    lang_view: self.lang_view,
                    rich_preview: self.rich_preview,
                },
            );
        } else {
            self.draft_buffers.remove(&rel);
        }
    }

    pub fn is_rel_path_dirty(&self, rel_path: &str) -> bool {
        if self.rel_path.as_deref() == Some(rel_path) {
            self.is_dirty()
        } else {
            self.draft_buffers.contains_key(rel_path)
        }
    }

    pub fn clear_drafts(&mut self) {
        self.draft_buffers.clear();
    }

    pub fn discard_drafts_by_disk_paths(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() || self.draft_buffers.is_empty() {
            return;
        }
        let canon_targets: Vec<Option<PathBuf>> =
            paths.iter().map(|p| p.canonicalize().ok()).collect();
        self.draft_buffers.retain(|_, draft| {
            let Some(ref dpath) = draft.disk_path else {
                return true;
            };
            let d_canon = dpath.canonicalize().ok();
            !paths.iter().enumerate().any(|(i, p)| {
                p == dpath || (d_canon.is_some() && canon_targets[i] == d_canon)
            })
        });
    }

    pub fn load_from_str(
        &mut self,
        disk_path: Option<PathBuf>,
        rel_path: Option<String>,
        text: &str,
    ) {
        self.rope = Rope::from_str(text);
        self.disk_path = disk_path;
        self.rel_path = rel_path;
        self.cursor = 0;
        self.anchor = None;
        self.preferred_col = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.current_rev = 0;
        self.next_rev = 1;
        self.saved_rev = 0;
        self.last_coalesce = None;
        self.scroll_y = 0.0;
        self.scroll_x = 0.0;
        self.content_max_width = 0.0;
        self.measured_max_width_rev = u64::MAX;
        self.need_ensure_cursor_x = false;
        self.need_ensure_cursor_y = false;
        self.dragging = false;
        self.dragging_hscroll = None;
        self.voice_hits.clear();
        self.playing_voice = None;
        self.ime_preedit.clear();
        self.lang_dropdown_open = false;
        self.toolbar_notice = None;
        self.lang_view = if self.is_sks_file() {
            ScriptLangView::Lang(self.default_script_language)
        } else {
            ScriptLangView::All
        };
        self.rebuild_projected_cache();
        self.recompute_find_matches();
    }

    pub fn is_sks_file(&self) -> bool {
        let is_sks = |p: &str| p.to_ascii_lowercase().ends_with(".sks");
        self.rel_path.as_deref().is_some_and(is_sks)
            || self
                .disk_path
                .as_deref()
                .and_then(|p| p.to_str())
                .is_some_and(is_sks)
    }

    pub fn set_default_script_language(&mut self, lang: &str) {
        let norm = normalize_language_tag(lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE);
        self.default_script_language = norm;
        if self.is_sks_file() && matches!(self.lang_view, ScriptLangView::Lang(_)) {
            let (cur_line, cur_col) = self.view_char_to_line_col(self.cursor);
            self.last_coalesce = None;
            self.rebuild_projected_cache();
            self.cursor = self.view_line_col_to_char(cur_line, cur_col);
            self.anchor = None;
            self.preferred_col = None;
            self.measured_max_width_rev = u64::MAX;
            self.need_ensure_cursor_x = true;
            self.recompute_find_matches();
        }
    }

    pub fn default_script_language(&self) -> &'static str {
        self.default_script_language
    }

    pub fn set_lang_view(&mut self, view: ScriptLangView) {
        let target_view = if !self.is_sks_file() {
            ScriptLangView::All
        } else {
            match view {
                ScriptLangView::All => ScriptLangView::All,
                ScriptLangView::Lang(raw) => ScriptLangView::Lang(
                    normalize_language_tag(raw).unwrap_or(self.default_script_language),
                ),
            }
        };

        let (cur_line, old_col) = self.view_char_to_line_col(self.cursor);
        let old_proj = self
            .projected_cache
            .as_ref()
            .and_then(|c| c.lines.get(cur_line))
            .map(|e| e.proj.clone());

        self.lang_view = target_view;
        self.lang_dropdown_open = false;
        self.toolbar_notice = None;
        self.last_coalesce = None;
        self.rebuild_projected_cache();

        let new_col = self.reproject_col_on_line(cur_line, old_proj.as_ref(), old_col);
        self.cursor = self.view_line_col_to_char(cur_line, new_col);
        self.anchor = None;
        self.preferred_col = None;
        self.measured_max_width_rev = u64::MAX;
        self.need_ensure_cursor_x = true;
        self.recompute_find_matches();
    }

    pub fn lang_view(&self) -> ScriptLangView {
        self.lang_view
    }

    pub fn set_rich_preview(&mut self, enabled: bool) {
        let (cur_line, cur_col) = self.view_char_to_line_col(self.cursor);
        self.rich_preview = enabled;
        self.cursor = self.view_line_col_to_char(cur_line, cur_col);
        self.anchor = None;
        self.preferred_col = None;
        self.measured_max_width_rev = u64::MAX;
        self.need_ensure_cursor_x = true;
        self.recompute_find_matches();
    }

    pub fn rich_preview(&self) -> bool {
        self.rich_preview
    }

    pub fn current_display_language(&self) -> Option<&'static str> {
        if !self.is_sks_file() {
            return None;
        }
        match self.lang_view {
            ScriptLangView::Lang(lang) => Some(lang),
            ScriptLangView::All => None,
        }
    }

    pub fn toolbar_notice(&self) -> Option<&str> {
        self.toolbar_notice.as_deref()
    }

    pub fn set_toolbar_notice(&mut self, notice: Option<String>) {
        self.toolbar_notice = notice;
    }

    pub fn revision(&self) -> u64 {
        self.current_rev
    }

    pub fn set_playing_voice(&mut self, path: Option<String>) {
        self.playing_voice = path;
    }

    pub fn set_theme(&mut self, theme: EditorTheme) {
        self.theme = theme;
    }

    pub fn theme(&self) -> EditorTheme {
        self.theme
    }

    pub fn set_custom_palette(&mut self, custom: Option<EditorPalette>) {
        self.custom_palette = custom;
    }

    pub fn custom_palette(&self) -> Option<EditorPalette> {
        self.custom_palette
    }

    pub fn active_palette(&self) -> EditorPalette {
        self.custom_palette.unwrap_or_else(|| palette(self.theme))
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    /// 检查当前内存文本是否与 `text` 完全一致（自动兼容 CRLF），供外部文件监听去重以避免误清 Undo 栈与滚动位置。
    pub fn content_equals(&self, text: &str) -> bool {
        let normalized;
        let target = if text.contains('\r') {
            normalized = text.replace("\r\n", "\n").replace('\r', "\n");
            normalized.as_str()
        } else {
            text
        };
        if self.rope.len_bytes() != target.len() {
            return false;
        }
        let mut offset = 0usize;
        for chunk in self.rope.chunks() {
            let end = offset + chunk.len();
            if target.get(offset..end) != Some(chunk) {
                return false;
            }
            offset = end;
        }
        offset == target.len()
    }

    pub fn scroll_x(&self) -> f32 {
        self.scroll_x
    }

    pub fn is_hovered_interactive(&self) -> bool {
        let [px, py] = self.pointer;
        if !point_in_rect(px, py, self.last_rect) {
            return false;
        }
        if self.lang_dropdown_open
            && self
                .lang_option_hits
                .iter()
                .any(|(r, _)| point_in_rect(px, py, *r))
        {
            return true;
        }
        if self.can_undo() && point_in_rect(px, py, self.undo_btn_rect) {
            return true;
        }
        if self.can_redo() && point_in_rect(px, py, self.redo_btn_rect) {
            return true;
        }
        if point_in_rect(px, py, self.rich_toggle_rect) {
            return true;
        }
        if self.is_sks_file() && point_in_rect(px, py, self.lang_dropdown_btn_rect) {
            return true;
        }
        if self.voice_hits.iter().any(|(r, _)| point_in_rect(px, py, *r)) {
            return true;
        }
        if self.find_open && self.find_hits.iter().any(|(r, _)| point_in_rect(px, py, *r)) {
            return true;
        }
        if self.max_scroll_x() > 1.0 && point_in_rect(px, py, self.hscroll_track_rect) {
            return true;
        }
        false
    }

    pub fn save(&mut self) -> Result<bool> {
        let Some(path) = &self.disk_path else {
            return Ok(false);
        };
        let content = self.text();
        fs::write(path, content)?;
        self.saved_rev = self.current_rev;
        if let Some(rel) = self.rel_path.as_deref() {
            self.draft_buffers.remove(rel);
        }
        Ok(true)
    }

    pub fn text(&self) -> String {
        self.rope.to_string()
    }

    pub fn is_dirty(&self) -> bool {
        self.current_rev != self.saved_rev
    }

    pub fn current_rel_path(&self) -> Option<&str> {
        self.rel_path.as_deref()
    }

    pub fn current_disk_path(&self) -> Option<&PathBuf> {
        self.disk_path.as_ref()
    }

    pub fn line_count(&self) -> usize {
        self.rope.len_lines().max(1)
    }

    /// 返回 1-based `(line, col)` 光标位置（基于当前视图坐标）。
    pub fn cursor_line_col(&self) -> (usize, usize) {
        let (line_idx, col) = self.view_char_to_line_col(self.cursor);
        (line_idx + 1, col + 1)
    }

    pub fn goto_line(&mut self, line_1based: usize) {
        let line_idx = line_1based
            .saturating_sub(1)
            .min(self.rope.len_lines().saturating_sub(1));
        self.cursor = self.view_line_start_char(line_idx);
        self.anchor = None;
        self.preferred_col = None;
        self.last_coalesce = None;
        self.need_ensure_cursor_x = true;
        self.ensure_line_visible(line_idx);
    }

    /// 供右侧「舞台调试器」一键把 `.rpy` / `.sks` 指令插入当前行之前（若当前行为空行则直接写入当前行）。
    /// - 当前行非空时：插入到 `line_start` 之前，并将光标保持锚定在原当前行（即新插入行的下一行），连续插入多条演出指令时始终锚定在同一句当前对话之前。
    /// - `.sks` 文件：采用 0 缩进（若当前行已有缩进则继承当前行缩进）。
    /// - `.rpy` 文件：空行默认 4 空格，非空行继承当前行缩进。
    /// - 返回 1-based 的新插入行行号。
    pub fn insert_script_snippet(&mut self, snippet: &str) -> usize {
        let clean = snippet.trim().replace("\r\n", "\n").replace('\r', "\n");
        if clean.is_empty() {
            return self.cursor_line_col().0;
        }
        self.push_undo_checkpoint();

        let (cur_line_idx, cur_col) = self.view_char_to_line_col(self.cursor);
        let cur_line_str = self.line_text_no_newline(cur_line_idx);

        let cur_indent = leading_spaces(&cur_line_str);
        let indent = if self.is_sks_file() {
            if cur_line_str.trim().is_empty() {
                0
            } else {
                cur_indent
            }
        } else if cur_line_str.trim().is_empty() {
            cur_indent.max(4)
        } else {
            cur_indent
        };
        let indent_str = " ".repeat(indent);

        let (insert_line_idx, cursor_line_idx, target_col) = if cur_line_str.trim().is_empty() {
            // 当前行本为空行，直接写入该行
            let line_start = self.rope.line_to_char(cur_line_idx);
            let line_end = line_start + cur_line_str.chars().count();
            if line_end > line_start {
                self.rope.remove(line_start..line_end);
            }
            let formatted = format!("{indent_str}{clean}");
            let (end_line_offset, end_col) = cursor_after_replacement(0, 0, &formatted);
            self.rope.insert(line_start, &formatted);
            (cur_line_idx, cur_line_idx + end_line_offset, end_col)
        } else {
            // 当前行非空：插入到当前行之前（line_start 处），光标保持锚定在原当前对话行
            let line_start = self.rope.line_to_char(cur_line_idx);
            let formatted_lines: Vec<String> = clean
                .split('\n')
                .map(|l| format!("{indent_str}{l}"))
                .collect();
            let inserted_line_count = formatted_lines.len();
            let formatted = format!("{}\n", formatted_lines.join("\n"));
            self.rope.insert(line_start, &formatted);
            (cur_line_idx, cur_line_idx + inserted_line_count, cur_col)
        };

        self.anchor = None;
        self.preferred_col = None;
        self.toolbar_notice = None;
        self.bump_rev();
        self.rebuild_projected_cache();
        self.cursor = self.view_line_col_to_char(cursor_line_idx, target_col);
        self.recompute_find_matches();
        self.measured_max_width_rev = u64::MAX;
        self.need_ensure_cursor_x = true;
        self.need_ensure_cursor_y = true;
        self.ensure_line_visible(cursor_line_idx);
        insert_line_idx + 1
    }

    /// `insert_script_snippet` 的 `.rpy` 兼容命名。
    pub fn insert_rpy_snippet(&mut self, snippet: &str) -> usize {
        self.insert_script_snippet(snippet)
    }

    /// SKS 智能演出编辑（遵循「替换当前对话前同类语法，否则在当前对话前插入」规则）：
    /// - 编辑前自动压入单步完整 Undo 快照，支持按一次「撤销」完整恢复；
    /// - 完成后保持光标仍锚定在原当前对话行，连续切换背景/音乐/Canvas/差分不会偏移；
    /// - 完整兼容单语言投影视图（`ScriptLangView::Lang(...)`）与全部源码视图（`ScriptLangView::All`）。
    pub fn apply_sks_studio_edit(&mut self, edit: SksStudioEdit) -> bool {
        let total_lines = self.rope.len_lines().max(1);
        let (cur_line_idx, orig_col) = self.view_char_to_line_col(self.cursor);
        let raw_lines: Vec<String> = (0..total_lines)
            .map(|i| self.line_text_no_newline(i))
            .collect();

        let plan: Option<PlannedSksStudioEdit> = match edit {
            SksStudioEdit::SwitchSpeaker { char_id } => {
                let Some(anchor) = find_dialogue_anchor_nearest(&raw_lines, cur_line_idx) else {
                    return false;
                };
                let line = &raw_lines[anchor];
                let Some(new_text) = rewrite_sks_dialogue_speaker(line, char_id.as_deref()) else {
                    return false;
                };
                if new_text == *line {
                    return false;
                }
                Some(PlannedSksStudioEdit::ReplaceLine {
                    line_idx: anchor,
                    new_text,
                    anchor_after: anchor,
                })
            }
            SksStudioEdit::SwitchExpression {
                char_id,
                aliases,
                pose,
                expr_layer1,
                clear_layer1,
                expr_layer2,
                clear_layer2,
                default_pos,
            } => {
                let char_id_clean = char_id.trim();
                if char_id_clean.is_empty() {
                    return false;
                }
                let (anchor, is_dialogue_anchor) =
                    find_stage_edit_anchor(&raw_lines, cur_line_idx);

                // 情况 1：当前锚定行是对话行，且说话人匹配 char_id 或 aliases -> 原地改写当前对话行
                if is_dialogue_anchor {
                    if let Some(speaker) = sks_dialogue_speaker(&raw_lines[anchor]) {
                        if matches_char_id_or_alias(speaker, char_id_clean, &aliases) {
                            let Some(new_text) = rewrite_sks_dialogue_expression(
                                &raw_lines[anchor],
                                pose.as_deref(),
                                expr_layer1.as_deref(),
                                clear_layer1,
                                expr_layer2.as_deref(),
                                clear_layer2,
                            ) else {
                                return false;
                            };
                            if new_text == raw_lines[anchor] {
                                return false;
                            }
                            return self.commit_sks_studio_replace_line(
                                anchor,
                                &new_text,
                                anchor,
                                orig_col,
                            );
                        }
                    }
                }

                // 情况 2：向上扫描同演出命令块内的 `show <char> ...`（遇到对话行或 label/scene/movie/jump/call/menu/endmenu/return 停止）
                let scan_start = if is_dialogue_anchor {
                    anchor.checked_sub(1)
                } else {
                    Some(anchor)
                };
                if let Some(found_idx) = scan_start.and_then(|start| {
                    scan_upward_in_command_block(&raw_lines, start, true, |line| {
                        sks_show_target_char(line)
                            .is_some_and(|c| matches_char_id_or_alias(c, char_id_clean, &aliases))
                    })
                }) {
                    let Some(new_text) = rewrite_sks_show_expression(
                        &raw_lines[found_idx],
                        pose.as_deref(),
                        expr_layer1.as_deref(),
                        clear_layer1,
                        expr_layer2.as_deref(),
                        clear_layer2,
                    ) else {
                        return false;
                    };
                    if new_text == raw_lines[found_idx] {
                        return false;
                    }
                    Some(PlannedSksStudioEdit::ReplaceLine {
                        line_idx: found_idx,
                        new_text,
                        anchor_after: anchor,
                    })
                } else {
                    let indent = leading_whitespace_str(&raw_lines[anchor]);
                    let new_show = build_sks_new_show_line(
                        indent,
                        char_id_clean,
                        pose.as_deref(),
                        expr_layer1.as_deref(),
                        clear_layer1,
                        expr_layer2.as_deref(),
                        clear_layer2,
                        default_pos.as_deref(),
                    );
                    if !is_dialogue_anchor && raw_lines[anchor].trim().is_empty() {
                        Some(PlannedSksStudioEdit::ReplaceLine {
                            line_idx: anchor,
                            new_text: new_show,
                            anchor_after: anchor,
                        })
                    } else if !is_dialogue_anchor && is_sks_label_line(&raw_lines[anchor]) {
                        Some(PlannedSksStudioEdit::InsertAfterLine {
                            line_idx: anchor,
                            new_line: new_show,
                            anchor_after: anchor + 1,
                        })
                    } else {
                        Some(PlannedSksStudioEdit::InsertBeforeLine {
                            line_idx: anchor,
                            new_line: new_show,
                            anchor_after: anchor + 1,
                        })
                    }
                }
            }
            SksStudioEdit::SetDialogueTag {
                tag,
                managed_tags,
                preserve_dense_fast_prefix,
                midline_switch_tags,
            } => {
                let Some(anchor) = find_dialogue_anchor_nearest(&raw_lines, cur_line_idx) else {
                    return false;
                };
                let line = &raw_lines[anchor];
                let Some(new_text) = rewrite_sks_dialogue_trailing_tag(
                    line,
                    tag.as_deref(),
                    &managed_tags,
                    preserve_dense_fast_prefix,
                    &midline_switch_tags,
                ) else {
                    return false;
                };
                if new_text == *line {
                    return false;
                }
                Some(PlannedSksStudioEdit::ReplaceLine {
                    line_idx: anchor,
                    new_text,
                    anchor_after: anchor,
                })
            }
            SksStudioEdit::InsertCommand { command } => {
                let stmt = command.trim();
                if stmt.is_empty() {
                    return false;
                }
                let (anchor, is_dialogue_anchor) =
                    find_stage_edit_anchor(&raw_lines, cur_line_idx);
                let indent = leading_whitespace_str(&raw_lines[anchor]);
                let new_line = format!("{indent}{stmt}");
                if !is_dialogue_anchor && raw_lines[anchor].trim().is_empty() {
                    Some(PlannedSksStudioEdit::ReplaceLine {
                        line_idx: anchor,
                        new_text: new_line,
                        anchor_after: anchor,
                    })
                } else if !is_dialogue_anchor && is_sks_label_line(&raw_lines[anchor]) {
                    Some(PlannedSksStudioEdit::InsertAfterLine {
                        line_idx: anchor,
                        new_line,
                        anchor_after: anchor + 1,
                    })
                } else {
                    Some(PlannedSksStudioEdit::InsertBeforeLine {
                        line_idx: anchor,
                        new_line,
                        anchor_after: anchor + 1,
                    })
                }
            }
            SksStudioEdit::SwitchCg { cg_spec } => {
                let spec = cg_spec.trim();
                if spec.is_empty() {
                    return false;
                }
                let (anchor, is_dialogue_anchor) =
                    find_stage_edit_anchor(&raw_lines, cur_line_idx);
                let scan_start = if is_dialogue_anchor {
                    anchor.checked_sub(1)
                } else {
                    Some(anchor)
                };
                if let Some(found_idx) = scan_start.and_then(|start| {
                    scan_upward_in_command_block(&raw_lines, start, true, is_sks_cg_line)
                }) {
                    let new_text = rewrite_sks_cg_line(&raw_lines[found_idx], spec);
                    if new_text == raw_lines[found_idx] {
                        return false;
                    }
                    Some(PlannedSksStudioEdit::ReplaceLine {
                        line_idx: found_idx,
                        new_text,
                        anchor_after: anchor,
                    })
                } else {
                    let indent = leading_whitespace_str(&raw_lines[anchor]);
                    let new_line = format!("{indent}cg {spec}");
                    if !is_dialogue_anchor && raw_lines[anchor].trim().is_empty() {
                        Some(PlannedSksStudioEdit::ReplaceLine {
                            line_idx: anchor,
                            new_text: new_line,
                            anchor_after: anchor,
                        })
                    } else if !is_dialogue_anchor && is_sks_label_line(&raw_lines[anchor]) {
                        Some(PlannedSksStudioEdit::InsertAfterLine {
                            line_idx: anchor,
                            new_line,
                            anchor_after: anchor + 1,
                        })
                    } else {
                        Some(PlannedSksStudioEdit::InsertBeforeLine {
                            line_idx: anchor,
                            new_line,
                            anchor_after: anchor + 1,
                        })
                    }
                }
            }
            SksStudioEdit::SwitchBackground { bg_name } => {
                let bg = bg_name.trim();
                if bg.is_empty() {
                    return false;
                }
                let (anchor, is_dialogue_anchor) =
                    find_stage_edit_anchor(&raw_lines, cur_line_idx);
                let scan_start = if is_dialogue_anchor {
                    anchor.checked_sub(1)
                } else {
                    Some(anchor)
                };
                if let Some(found_idx) = scan_start.and_then(|start| {
                    scan_upward_in_command_block(&raw_lines, start, false, is_sks_scene_or_movie_line)
                }) {
                    let new_text = rewrite_sks_scene_or_movie_line(&raw_lines[found_idx], bg);
                    if new_text == raw_lines[found_idx] {
                        return false;
                    }
                    Some(PlannedSksStudioEdit::ReplaceLine {
                        line_idx: found_idx,
                        new_text,
                        anchor_after: anchor,
                    })
                } else {
                    let indent = leading_whitespace_str(&raw_lines[anchor]);
                    let cmd = if is_video_asset_name(bg) {
                        "movie"
                    } else {
                        "scene"
                    };
                    let new_line = format!("{indent}{cmd} {bg}");
                    if !is_dialogue_anchor && raw_lines[anchor].trim().is_empty() {
                        Some(PlannedSksStudioEdit::ReplaceLine {
                            line_idx: anchor,
                            new_text: new_line,
                            anchor_after: anchor,
                        })
                    } else if !is_dialogue_anchor && is_sks_label_line(&raw_lines[anchor]) {
                        Some(PlannedSksStudioEdit::InsertAfterLine {
                            line_idx: anchor,
                            new_line,
                            anchor_after: anchor + 1,
                        })
                    } else {
                        Some(PlannedSksStudioEdit::InsertBeforeLine {
                            line_idx: anchor,
                            new_line,
                            anchor_after: anchor + 1,
                        })
                    }
                }
            }
            SksStudioEdit::SwitchMusic { music_name } => {
                let stmt = match music_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(name) => format!("play music {name}"),
                    None => "stop music".to_string(),
                };
                let (anchor, is_dialogue_anchor) =
                    find_stage_edit_anchor(&raw_lines, cur_line_idx);
                let scan_start = if is_dialogue_anchor {
                    anchor.checked_sub(1)
                } else {
                    Some(anchor)
                };
                if let Some(found_idx) = scan_start.and_then(|start| {
                    scan_upward_in_command_block(&raw_lines, start, false, is_sks_music_line)
                }) {
                    let new_text = replace_sks_command_preserving_indent_and_comment(
                        &raw_lines[found_idx],
                        &stmt,
                    );
                    if new_text == raw_lines[found_idx] {
                        return false;
                    }
                    Some(PlannedSksStudioEdit::ReplaceLine {
                        line_idx: found_idx,
                        new_text,
                        anchor_after: anchor,
                    })
                } else {
                    let indent = leading_whitespace_str(&raw_lines[anchor]);
                    let new_line = format!("{indent}{stmt}");
                    if !is_dialogue_anchor && raw_lines[anchor].trim().is_empty() {
                        Some(PlannedSksStudioEdit::ReplaceLine {
                            line_idx: anchor,
                            new_text: new_line,
                            anchor_after: anchor,
                        })
                    } else if !is_dialogue_anchor && is_sks_label_line(&raw_lines[anchor]) {
                        Some(PlannedSksStudioEdit::InsertAfterLine {
                            line_idx: anchor,
                            new_line,
                            anchor_after: anchor + 1,
                        })
                    } else {
                        Some(PlannedSksStudioEdit::InsertBeforeLine {
                            line_idx: anchor,
                            new_line,
                            anchor_after: anchor + 1,
                        })
                    }
                }
            }
            SksStudioEdit::SwitchSound {
                sound_name,
                looping,
            } => {
                let stmt = match sound_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(name) if looping => format!("play sound {name} loop"),
                    Some(name) => format!("play sound {name}"),
                    None => "stop sound".to_string(),
                };
                let (anchor, is_dialogue_anchor) =
                    find_stage_edit_anchor(&raw_lines, cur_line_idx);
                let scan_start = if is_dialogue_anchor {
                    anchor.checked_sub(1)
                } else {
                    Some(anchor)
                };
                if let Some(found_idx) = scan_start.and_then(|start| {
                    scan_upward_in_command_block(&raw_lines, start, false, is_sks_sound_line)
                }) {
                    let new_text = replace_sks_command_preserving_indent_and_comment(
                        &raw_lines[found_idx],
                        &stmt,
                    );
                    if new_text == raw_lines[found_idx] {
                        return false;
                    }
                    Some(PlannedSksStudioEdit::ReplaceLine {
                        line_idx: found_idx,
                        new_text,
                        anchor_after: anchor,
                    })
                } else {
                    let indent = leading_whitespace_str(&raw_lines[anchor]);
                    let new_line = format!("{indent}{stmt}");
                    if !is_dialogue_anchor && raw_lines[anchor].trim().is_empty() {
                        Some(PlannedSksStudioEdit::ReplaceLine {
                            line_idx: anchor,
                            new_text: new_line,
                            anchor_after: anchor,
                        })
                    } else if !is_dialogue_anchor && is_sks_label_line(&raw_lines[anchor]) {
                        Some(PlannedSksStudioEdit::InsertAfterLine {
                            line_idx: anchor,
                            new_line,
                            anchor_after: anchor + 1,
                        })
                    } else {
                        Some(PlannedSksStudioEdit::InsertBeforeLine {
                            line_idx: anchor,
                            new_line,
                            anchor_after: anchor + 1,
                        })
                    }
                }
            }
            SksStudioEdit::SwitchCanvas { canvas_id } => {
                let stmt = match canvas_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(id) => format!("canvas {id}"),
                    None => "hide canvas".to_string(),
                };
                let (anchor, is_dialogue_anchor) =
                    find_stage_edit_anchor(&raw_lines, cur_line_idx);
                let scan_start = if is_dialogue_anchor {
                    anchor.checked_sub(1)
                } else {
                    Some(anchor)
                };
                if let Some(found_idx) = scan_start.and_then(|start| {
                    scan_upward_in_command_block(&raw_lines, start, false, is_sks_canvas_line)
                }) {
                    let new_text = replace_sks_command_preserving_indent_and_comment(
                        &raw_lines[found_idx],
                        &stmt,
                    );
                    if new_text == raw_lines[found_idx] {
                        return false;
                    }
                    Some(PlannedSksStudioEdit::ReplaceLine {
                        line_idx: found_idx,
                        new_text,
                        anchor_after: anchor,
                    })
                } else {
                    let indent = leading_whitespace_str(&raw_lines[anchor]);
                    let new_line = format!("{indent}{stmt}");
                    if !is_dialogue_anchor && raw_lines[anchor].trim().is_empty() {
                        Some(PlannedSksStudioEdit::ReplaceLine {
                            line_idx: anchor,
                            new_text: new_line,
                            anchor_after: anchor,
                        })
                    } else if !is_dialogue_anchor && is_sks_label_line(&raw_lines[anchor]) {
                        Some(PlannedSksStudioEdit::InsertAfterLine {
                            line_idx: anchor,
                            new_line,
                            anchor_after: anchor + 1,
                        })
                    } else {
                        Some(PlannedSksStudioEdit::InsertBeforeLine {
                            line_idx: anchor,
                            new_line,
                            anchor_after: anchor + 1,
                        })
                    }
                }
            }
            SksStudioEdit::SwitchPose {
                pose_id,
                char_id,
                aliases,
                attrs,
                explicit_char,
            } => {
                let pid = pose_id.trim();
                if pid.is_empty() {
                    return false;
                }
                let char_id_clean = char_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
                plan_sks_char_modifier_edit(
                    &raw_lines,
                    cur_line_idx,
                    char_id_clean,
                    &aliases,
                    explicit_char,
                    |line| rewrite_sks_line_pose(line, pid),
                    |indent, cid| build_sks_new_pose_show_line(indent, cid, &attrs, pid),
                )
            }
            SksStudioEdit::SwitchAnimation {
                anim_name,
                char_id,
                aliases,
                attrs,
                default_pos,
                explicit_char,
            } => {
                let anim = anim_name.trim();
                if anim.is_empty() {
                    return false;
                }
                let char_id_clean = char_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
                plan_sks_char_modifier_edit(
                    &raw_lines,
                    cur_line_idx,
                    char_id_clean,
                    &aliases,
                    explicit_char,
                    |line| rewrite_sks_line_animation(line, anim),
                    |indent, cid| {
                        build_sks_new_anim_show_line(
                            indent,
                            cid,
                            &attrs,
                            default_pos.as_deref(),
                            anim,
                        )
                    },
                )
            }
        };

        match plan {
            Some(PlannedSksStudioEdit::ReplaceLine {
                line_idx,
                new_text,
                anchor_after,
            }) => self.commit_sks_studio_replace_line(
                line_idx,
                &new_text,
                anchor_after,
                orig_col,
            ),
            Some(PlannedSksStudioEdit::InsertBeforeLine {
                line_idx,
                new_line,
                anchor_after,
            }) => {
                self.push_undo_checkpoint();
                let line_start = self.rope.line_to_char(line_idx);
                let formatted = format!("{new_line}\n");
                self.rope.insert(line_start, &formatted);
                self.finish_sks_studio_edit(anchor_after, orig_col);
                true
            }
            Some(PlannedSksStudioEdit::InsertAfterLine {
                line_idx,
                new_line,
                anchor_after,
            }) => {
                self.push_undo_checkpoint();
                let line_start = self.rope.line_to_char(line_idx);
                let old_len = self.line_text_no_newline(line_idx).chars().count();
                let formatted = format!("\n{new_line}");
                self.rope.insert(line_start + old_len, &formatted);
                self.finish_sks_studio_edit(anchor_after, 0);
                true
            }
            None => false,
        }
    }

    fn commit_sks_studio_replace_line(
        &mut self,
        line_idx: usize,
        new_text: &str,
        anchor_after: usize,
        orig_col: usize,
    ) -> bool {
        self.push_undo_checkpoint();
        let line_start = self.rope.line_to_char(line_idx);
        let old_len = self.line_text_no_newline(line_idx).chars().count();
        if old_len > 0 {
            self.rope.remove(line_start..(line_start + old_len));
        }
        if !new_text.is_empty() {
            self.rope.insert(line_start, new_text);
        }
        self.finish_sks_studio_edit(anchor_after, orig_col);
        true
    }

    fn finish_sks_studio_edit(&mut self, anchor_line_idx: usize, col: usize) {
        self.anchor = None;
        self.preferred_col = None;
        self.toolbar_notice = None;
        self.bump_rev();
        self.rebuild_projected_cache();
        self.cursor = self.view_line_col_to_char(anchor_line_idx, col);
        self.recompute_find_matches();
        self.measured_max_width_rev = u64::MAX;
        self.need_ensure_cursor_x = true;
        self.need_ensure_cursor_y = true;
        self.ensure_line_visible(anchor_line_idx);
    }

    pub fn selection_range(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        if a == self.cursor {
            None
        } else {
            Some((a.min(self.cursor), a.max(self.cursor)))
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let (s, e) = self.selection_range()?;
        if self.projected_cache.is_none() {
            return Some(self.rope.slice(s..e).to_string());
        }
        let (start_line, start_col) = self.view_char_to_line_col(s);
        let (end_line, end_col) = self.view_char_to_line_col(e);
        let mut out = String::new();
        for line_idx in start_line..=end_line {
            let line_str = self.view_line_text_no_newline(line_idx);
            let line_len = line_str.chars().count();
            let c0 = if line_idx == start_line {
                start_col.min(line_len)
            } else {
                0
            };
            let c1 = if line_idx == end_line {
                end_col.min(line_len)
            } else {
                line_len
            };
            if c1 > c0 {
                let slice: String = line_str.chars().skip(c0).take(c1 - c0).collect();
                out.push_str(&slice);
            }
            if line_idx < end_line {
                out.push('\n');
            }
        }
        Some(out)
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.cursor = self.view_len_chars();
        self.preferred_col = None;
    }

    pub fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let clean = text.replace("\r\n", "\n").replace('\r', "\n");
        self.ime_preedit.clear();
        if self.projected_cache.is_some() {
            self.insert_text_projected(&clean);
            return;
        }
        let can_coalesce = self.selection_range().is_none()
            && clean.chars().count() == 1
            && !clean.contains('\n');
        if can_coalesce {
            self.push_undo_checkpoint_or_coalesce(EditCoalesceKind::InsertChar);
        } else {
            self.push_undo_checkpoint();
        }
        self.delete_selection_internal();
        let pos = self.cursor.min(self.rope.len_chars());
        self.rope.insert(pos, &clean);
        self.cursor = pos + clean.chars().count();
        self.anchor = None;
        self.preferred_col = None;
        self.caret_clock = 0.0;
        self.toolbar_notice = None;
        if can_coalesce {
            self.record_coalesce(EditCoalesceKind::InsertChar);
        }
        self.bump_rev();
        self.recompute_find_matches();
        self.need_ensure_cursor_x = true;
        let line = self.rope.char_to_line(self.cursor.min(self.rope.len_chars()));
        self.ensure_line_visible(line);
    }

    pub fn insert_newline(&mut self) {
        if self.projected_cache.is_some() {
            self.insert_newline_projected();
            return;
        }
        self.push_undo_checkpoint();
        self.delete_selection_internal();
        let pos = self.cursor.min(self.rope.len_chars());
        let line_idx = self.rope.char_to_line(pos);
        let line_start = self.rope.line_to_char(line_idx);
        let before_cursor: String = self.rope.slice(line_start..pos).to_string();
        let mut indent = leading_spaces(&before_cursor);
        if before_cursor.trim_end().ends_with(':') {
            indent += 4;
        }
        let ins = format!("\n{}", " ".repeat(indent));
        self.rope.insert(pos, &ins);
        self.cursor = pos + ins.chars().count();
        self.anchor = None;
        self.preferred_col = None;
        self.caret_clock = 0.0;
        self.toolbar_notice = None;
        self.bump_rev();
        self.recompute_find_matches();
        self.need_ensure_cursor_x = true;
        let new_line = self.rope.char_to_line(self.cursor.min(self.rope.len_chars()));
        self.ensure_line_visible(new_line);
    }

    pub fn backspace(&mut self) {
        if self.projected_cache.is_some() {
            self.backspace_projected();
            return;
        }
        if self.selection_range().is_some() {
            self.push_undo_checkpoint();
            self.delete_selection_internal();
            self.toolbar_notice = None;
            self.bump_rev();
            self.recompute_find_matches();
            self.need_ensure_cursor_x = true;
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let pos = self.cursor.min(self.rope.len_chars());
        let deleted_is_newline = self.rope.char(pos - 1) == '\n';
        if deleted_is_newline {
            self.push_undo_checkpoint();
        } else {
            self.push_undo_checkpoint_or_coalesce(EditCoalesceKind::Backspace);
        }
        self.rope.remove((pos - 1)..pos);
        self.cursor = pos - 1;
        self.preferred_col = None;
        self.caret_clock = 0.0;
        self.toolbar_notice = None;
        if !deleted_is_newline {
            self.record_coalesce(EditCoalesceKind::Backspace);
        }
        self.bump_rev();
        self.recompute_find_matches();
        self.need_ensure_cursor_x = true;
    }

    pub fn delete_forward(&mut self) {
        if self.projected_cache.is_some() {
            self.delete_forward_projected();
            return;
        }
        if self.selection_range().is_some() {
            self.push_undo_checkpoint();
            self.delete_selection_internal();
            self.toolbar_notice = None;
            self.bump_rev();
            self.recompute_find_matches();
            self.need_ensure_cursor_x = true;
            return;
        }
        let len = self.rope.len_chars();
        if self.cursor >= len {
            return;
        }
        let deleted_is_newline = self.rope.char(self.cursor) == '\n';
        if deleted_is_newline {
            self.push_undo_checkpoint();
        } else {
            self.push_undo_checkpoint_or_coalesce(EditCoalesceKind::DeleteForward);
        }
        self.rope.remove(self.cursor..(self.cursor + 1));
        self.preferred_col = None;
        self.caret_clock = 0.0;
        self.toolbar_notice = None;
        if !deleted_is_newline {
            self.record_coalesce(EditCoalesceKind::DeleteForward);
        }
        self.bump_rev();
        self.recompute_find_matches();
        self.need_ensure_cursor_x = true;
    }

    /// `Tab` / `Shift+Tab` 4 空格缩进与反缩进（兼容单光标与多行选区）。
    pub fn indent_or_unindent(&mut self, unindent: bool) {
        if self.projected_cache.is_some() && !unindent && self.selection_range().is_none() {
            self.insert_text("    ");
            return;
        }
        self.push_undo_checkpoint();
        if let Some((sel_s, sel_e)) = self.selection_range() {
            let (start_line, start_col) = self.view_char_to_line_col(sel_s);
            let (raw_end_line, end_col) = self.view_char_to_line_col(sel_e);
            let end_line = if end_col > 0 || raw_end_line == start_line {
                raw_end_line
            } else {
                raw_end_line.saturating_sub(1)
            };
            let mut first_delta: isize = 0;
            let mut last_delta: isize = 0;
            for line_idx in start_line..=end_line {
                let ls = self.rope.line_to_char(line_idx);
                let delta = if !unindent {
                    self.rope.insert(ls, "    ");
                    4isize
                } else {
                    let line_str = self.line_text_no_newline(line_idx);
                    let rm = leading_spaces(&line_str).min(4);
                    if rm > 0 {
                        self.rope.remove(ls..(ls + rm));
                    }
                    -(rm as isize)
                };
                if line_idx == start_line {
                    first_delta = delta;
                }
                if line_idx == end_line {
                    last_delta = delta;
                }
            }
            self.toolbar_notice = None;
            self.bump_rev();
            self.rebuild_projected_cache();
            let new_start_col = (start_col as isize + first_delta).max(0) as usize;
            let new_end_col = if raw_end_line == end_line {
                (end_col as isize + last_delta).max(0) as usize
            } else {
                end_col
            };
            self.anchor = Some(self.view_line_col_to_char(start_line, new_start_col));
            self.cursor = self.view_line_col_to_char(raw_end_line, new_end_col);
        } else if !unindent {
            let pos = self.cursor.min(self.rope.len_chars());
            self.rope.insert(pos, "    ");
            self.cursor = pos + 4;
            self.toolbar_notice = None;
            self.bump_rev();
        } else {
            let (line_idx, col) = self.view_char_to_line_col(self.cursor);
            let ls = self.rope.line_to_char(line_idx);
            let line_str = self.line_text_no_newline(line_idx);
            let rm = leading_spaces(&line_str).min(4);
            if rm > 0 {
                self.rope.remove(ls..(ls + rm));
                self.toolbar_notice = None;
                self.bump_rev();
                self.rebuild_projected_cache();
                self.cursor = self.view_line_col_to_char(line_idx, col.saturating_sub(rm));
            } else {
                self.undo_stack.pop();
                return;
            }
        }
        self.preferred_col = None;
        self.recompute_find_matches();
    }

    pub fn cut_selection(&mut self) -> Option<String> {
        let txt = self.selected_text()?;
        if self.projected_cache.is_some() {
            if !self.delete_selection_projected() {
                return None;
            }
            self.recompute_find_matches();
            return Some(txt);
        }
        self.push_undo_checkpoint();
        self.delete_selection_internal();
        self.toolbar_notice = None;
        self.bump_rev();
        self.recompute_find_matches();
        Some(txt)
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        self.last_coalesce = None;
        self.ime_preedit.clear();
        self.lang_dropdown_open = false;
        let (cur_line, cur_col) = self.view_char_to_line_col(self.cursor);
        self.redo_stack.push(UndoEntry {
            rope: self.rope.clone(),
            cursor: self.cursor,
            anchor: self.anchor,
            lang_view: self.lang_view,
            cursor_line: cur_line,
            cursor_col: cur_col,
            rev: self.current_rev,
        });
        self.rope = prev.rope;
        self.current_rev = prev.rev;
        self.toolbar_notice = None;
        self.rebuild_projected_cache();
        if prev.lang_view == self.lang_view {
            self.cursor = prev.cursor.min(self.view_len_chars());
            self.anchor = prev.anchor.map(|a| a.min(self.view_len_chars()));
        } else {
            let line = prev.cursor_line.min(self.line_count().saturating_sub(1));
            self.cursor = self.view_line_col_to_char(line, prev.cursor_col);
            self.anchor = None;
        }
        self.preferred_col = None;
        self.recompute_find_matches();
        self.measured_max_width_rev = u64::MAX;
        let (target_line, _) = self.view_char_to_line_col(self.cursor);
        self.ensure_line_visible(target_line);
        self.need_ensure_cursor_x = true;
        self.need_ensure_cursor_y = true;
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        self.last_coalesce = None;
        self.ime_preedit.clear();
        self.lang_dropdown_open = false;
        let (cur_line, cur_col) = self.view_char_to_line_col(self.cursor);
        if self.undo_stack.len() >= UNDO_HISTORY_LIMIT {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(UndoEntry {
            rope: self.rope.clone(),
            cursor: self.cursor,
            anchor: self.anchor,
            lang_view: self.lang_view,
            cursor_line: cur_line,
            cursor_col: cur_col,
            rev: self.current_rev,
        });
        self.rope = next.rope;
        self.current_rev = next.rev;
        self.toolbar_notice = None;
        self.rebuild_projected_cache();
        if next.lang_view == self.lang_view {
            self.cursor = next.cursor.min(self.view_len_chars());
            self.anchor = next.anchor.map(|a| a.min(self.view_len_chars()));
        } else {
            let line = next.cursor_line.min(self.line_count().saturating_sub(1));
            self.cursor = self.view_line_col_to_char(line, next.cursor_col);
            self.anchor = None;
        }
        self.preferred_col = None;
        self.recompute_find_matches();
        self.measured_max_width_rev = u64::MAX;
        let (target_line, _) = self.view_char_to_line_col(self.cursor);
        self.ensure_line_visible(target_line);
        self.need_ensure_cursor_x = true;
        self.need_ensure_cursor_y = true;
        true
    }

    pub fn open_find(&mut self) {
        self.find_open = true;
        self.find_focused = true;
        if let Some(sel) = self.selected_text() {
            if !sel.contains('\n') && sel.chars().count() <= 40 {
                self.find_query = sel;
            }
        }
        self.recompute_find_matches();
    }

    pub fn close_find(&mut self) {
        self.find_open = false;
        self.find_focused = false;
    }

    pub fn set_find_query(&mut self, query: String) {
        self.find_query = query;
        self.recompute_find_matches();
        if !self.find_matches.is_empty() {
            self.jump_to_find_match(0);
        }
    }

    pub fn find_next(&mut self) -> bool {
        if self.find_matches.is_empty() {
            return false;
        }
        let next = (self.find_active_idx + 1) % self.find_matches.len();
        self.jump_to_find_match(next);
        true
    }

    pub fn find_prev(&mut self) -> bool {
        if self.find_matches.is_empty() {
            return false;
        }
        let prev = if self.find_active_idx == 0 {
            self.find_matches.len() - 1
        } else {
            self.find_active_idx - 1
        };
        self.jump_to_find_match(prev);
        true
    }

    pub fn find_match_count(&self) -> usize {
        self.find_matches.len()
    }

    fn jump_to_find_match(&mut self, idx: usize) {
        if let Some(&(s, e)) = self.find_matches.get(idx) {
            self.find_active_idx = idx;
            self.anchor = Some(s);
            self.cursor = e;
            let (line, _) = self.view_char_to_line_col(s);
            self.ensure_line_visible(line);
            self.need_ensure_cursor_x = true;
        }
    }

    fn recompute_find_matches(&mut self) {
        self.find_matches.clear();
        let q = self.find_query.trim();
        if q.is_empty() {
            self.find_active_idx = 0;
            return;
        }
        let q_low = q.to_ascii_lowercase();
        let q_chars = q_low.chars().count();
        let full = self.view_full_text();
        let full_low = full.to_ascii_lowercase();
        let view_len = self.view_len_chars();
        let mut search_from = 0usize;
        while let Some(rel_b) = full_low[search_from..].find(&q_low) {
            let abs_b = search_from + rel_b;
            let char_start = full_low[..abs_b].chars().count();
            let char_end = (char_start + q_chars).min(view_len);
            self.find_matches.push((char_start, char_end));
            search_from = abs_b + q_low.len().max(1);
            if self.find_matches.len() >= 500 {
                break;
            }
        }
        if self.find_active_idx >= self.find_matches.len() {
            self.find_active_idx = 0;
        }
    }

    pub fn tick(&mut self, dt: f32) {
        self.caret_clock = (self.caret_clock + dt) % 1.2;
    }

    pub fn contains_point(&self, x: f32, y: f32) -> bool {
        point_in_rect(x, y, self.last_rect)
    }

    pub fn on_scroll(&mut self, delta_y: f32) -> bool {
        self.on_scroll_xy(0.0, delta_y)
    }

    pub fn on_scroll_xy(&mut self, delta_x: f32, delta_y: f32) -> bool {
        let max_y = self.max_scroll_y();
        let max_x = self.max_scroll_x();
        if delta_y.abs() > 0.0001 {
            self.scroll_y = (self.scroll_y - delta_y * LINE_HEIGHT * 2.5).clamp(0.0, max_y);
        }
        if delta_x.abs() > 0.0001 {
            self.scroll_x = (self.scroll_x - delta_x * 42.0).clamp(0.0, max_x);
        }
        true
    }

    pub fn on_pointer_down(
        &mut self,
        x: f32,
        y: f32,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> (bool, Vec<EditorEvent>) {
        self.pointer = [x, y];
        let mut events = Vec::new();

        // 0. 优先检测已展开的 SKS 语言下拉菜单弹层（点击选项切换并收起；点击菜单外任何位置立即收起且零穿透）
        if self.lang_dropdown_open {
            for (opt_r, opt_view) in self.lang_option_hits.clone() {
                if point_in_rect(x, y, opt_r) {
                    self.lang_dropdown_open = false;
                    self.set_lang_view(opt_view);
                    self.focused = true;
                    self.find_focused = false;
                    return (true, events);
                }
            }
            self.lang_dropdown_open = false;
            if point_in_rect(x, y, self.last_rect) {
                self.focused = true;
                self.find_focused = false;
                return (true, events);
            }
        }

        if !point_in_rect(x, y, self.last_rect) {
            self.focused = false;
            self.find_focused = false;
            self.dragging = false;
            self.dragging_hscroll = None;
            return (false, events);
        }

        // 0.5 顶部 28px 工具栏命中检测
        if point_in_rect(x, y, self.undo_btn_rect) {
            self.focused = true;
            self.find_focused = false;
            self.undo();
            return (true, events);
        }
        if point_in_rect(x, y, self.redo_btn_rect) {
            self.focused = true;
            self.find_focused = false;
            self.redo();
            return (true, events);
        }
        if point_in_rect(x, y, self.rich_toggle_rect) {
            self.set_rich_preview(!self.rich_preview);
            self.focused = true;
            self.find_focused = false;
            return (true, events);
        }
        if self.is_sks_file() && point_in_rect(x, y, self.lang_dropdown_btn_rect) {
            self.lang_dropdown_open = !self.lang_dropdown_open;
            self.focused = true;
            self.find_focused = false;
            return (true, events);
        }
        if y < self.last_rect[1] + TOOLBAR_H {
            self.focused = true;
            self.find_focused = false;
            return (true, events);
        }

        // 1. 页内查找浮条按钮
        if self.find_open {
            for (r, kind) in self.find_hits.clone() {
                if point_in_rect(x, y, r) {
                    self.focused = true;
                    match kind {
                        FindHitKind::Input => self.find_focused = true,
                        FindHitKind::Prev => {
                            self.find_prev();
                        }
                        FindHitKind::Next => {
                            self.find_next();
                        }
                        FindHitKind::Close => self.close_find(),
                    }
                    return (true, events);
                }
            }
        }

        // 2. `voice` 行左侧语音播放按钮（点击仅试听语音，不破坏光标与剧情位置）
        for (r, voice_path) in self.voice_hits.clone() {
            if point_in_rect(x, y, r) {
                self.playing_voice = Some(voice_path.clone());
                events.push(EditorEvent::PlayVoice(voice_path));
                return (true, events);
            }
        }

        // 3. 底部水平滚动条（点击滑块拖拽，或点击轨道直达对应横向位置）
        let max_sx = self.max_scroll_x();
        if max_sx > 1.0 && point_in_rect(x, y, self.hscroll_track_rect) {
            if point_in_rect(x, y, self.hscroll_thumb_rect) {
                self.dragging_hscroll = Some((x, self.scroll_x));
            } else {
                let track = self.hscroll_track_rect;
                let thumb_w = self.hscroll_thumb_rect[2].max(24.0);
                let avail = (track[2] - thumb_w).max(1.0);
                let target_left = (x - track[0] - thumb_w * 0.5).clamp(0.0, avail);
                self.scroll_x = ((target_left / avail) * max_sx).clamp(0.0, max_sx);
                self.dragging_hscroll = Some((x, self.scroll_x));
            }
            self.focused = true;
            self.find_focused = false;
            return (true, events);
        }

        self.focused = true;
        self.find_focused = false;
        self.caret_clock = 0.0;

        let [rx, ry, _, _] = self.last_rect;
        let content_y = ry + TOOLBAR_H;
        let rel_y = y - (content_y + TEXT_PAD_Y) + self.scroll_y;
        let line_idx = ((rel_y / LINE_HEIGHT).floor().max(0.0) as usize)
            .min(self.rope.len_lines().saturating_sub(1));

        // 4. 点击行号槽 -> 直接通知宿主跳转 GameVm 到该行执行！
        if x < rx + GUTTER_WIDTH {
            self.goto_line(line_idx + 1);
            events.push(EditorEvent::JumpToLine(line_idx + 1));
            return (true, events);
        }

        let target_char = self.hit_test_char_index(x, y, text, pixel_scale);
        let now = Instant::now();
        let is_double_click = self.last_click_time.is_some_and(|prev| {
            now.duration_since(prev).as_millis() <= 320
                && (self.last_click_pos[0] - x).abs() <= 6.0
                && (self.last_click_pos[1] - y).abs() <= 6.0
        });
        self.last_click_time = Some(now);
        self.last_click_pos = [x, y];

        if is_double_click {
            self.select_word_at(target_char);
            self.dragging = false;
        } else {
            self.cursor = target_char;
            self.anchor = Some(target_char);
            self.preferred_col = None;
            self.dragging = true;
        }
        self.last_coalesce = None;

        (true, events)
    }

    pub fn on_pointer_move(
        &mut self,
        x: f32,
        y: f32,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        self.pointer = [x, y];
        if let Some((grab_x, start_sx)) = self.dragging_hscroll {
            let max_sx = self.max_scroll_x();
            let avail = (self.hscroll_track_rect[2] - self.hscroll_thumb_rect[2]).max(1.0);
            let delta = ((x - grab_x) / avail) * max_sx;
            self.scroll_x = (start_sx + delta).clamp(0.0, max_sx);
            return;
        }
        if !self.dragging {
            return;
        }
        // 拖拽选区靠近代码区左右边界时自动平滑横向滚动，方便选中右侧超长文本
        let code_left = self.last_rect[0] + GUTTER_WIDTH;
        let code_right = self.last_rect[0] + self.last_rect[2];
        let max_sx = self.max_scroll_x();
        if max_sx > 1.0 {
            if x > code_right - 16.0 {
                self.scroll_x = (self.scroll_x + 18.0).clamp(0.0, max_sx);
            } else if x < code_left + 16.0 && self.scroll_x > 0.0 {
                self.scroll_x = (self.scroll_x - 18.0).clamp(0.0, max_sx);
            }
        }
        let idx = self.hit_test_char_index(x, y, text, pixel_scale);
        self.cursor = idx;
        self.caret_clock = 0.0;
    }

    pub fn on_pointer_up(&mut self) {
        self.dragging = false;
        self.dragging_hscroll = None;
        if self.anchor == Some(self.cursor) {
            self.anchor = None;
        }
    }

    pub fn on_key(&mut self, key: AppKey, modifiers: AppModifiers) -> Vec<EditorEvent> {
        let mut events = Vec::new();
        if !self.focused {
            return events;
        }
        let cmd = modifiers.super_key || modifiers.ctrl;

        // 页内查找栏激活时的按键路由
        if self.find_open && self.find_focused {
            match key {
                AppKey::Escape => self.close_find(),
                AppKey::Enter => {
                    if modifiers.shift {
                        self.find_prev();
                    } else {
                        self.find_next();
                    }
                }
                AppKey::Backspace => {
                    self.find_query.pop();
                    self.recompute_find_matches();
                    if !self.find_matches.is_empty() {
                        self.jump_to_find_match(0);
                    }
                }
                AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("f") => {
                    self.find_focused = true;
                }
                AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("z") => {
                    if modifiers.shift {
                        self.redo();
                    } else {
                        self.undo();
                    }
                }
                AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("y") => {
                    self.redo();
                }
                _ => {}
            }
            return events;
        }

        self.caret_clock = 0.0;
        match key {
            AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("s") => {
                events.push(EditorEvent::SaveRequested);
            }
            AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("f") => {
                self.open_find();
            }
            AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("a") => {
                self.select_all();
            }
            AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("c") => {
                if let Some(txt) = self.selected_text() {
                    events.push(EditorEvent::CopyText(txt));
                }
            }
            AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("x") => {
                if let Some(txt) = self.cut_selection() {
                    events.push(EditorEvent::CutText(txt));
                }
            }
            AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("v") => {
                events.push(EditorEvent::PasteRequested);
            }
            AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("z") => {
                if modifiers.shift {
                    self.redo();
                } else {
                    self.undo();
                }
            }
            AppKey::Char(ref c) if cmd && c.eq_ignore_ascii_case("y") => {
                self.redo();
            }
            AppKey::Escape => {
                if self.lang_dropdown_open {
                    self.lang_dropdown_open = false;
                } else if self.find_open {
                    self.close_find();
                } else {
                    self.anchor = None;
                }
            }
            AppKey::Enter => self.insert_newline(),
            AppKey::Backspace => self.backspace(),
            AppKey::Delete => self.delete_forward(),
            AppKey::Tab => self.indent_or_unindent(modifiers.shift),
            AppKey::Left => {
                if cmd {
                    self.move_home(modifiers.shift);
                } else {
                    self.move_horizontal(-1, modifiers.shift);
                }
            }
            AppKey::Right => {
                if cmd {
                    self.move_end(modifiers.shift);
                } else {
                    self.move_horizontal(1, modifiers.shift);
                }
            }
            AppKey::Up => self.move_vertical(-1, modifiers.shift),
            AppKey::Down => self.move_vertical(1, modifiers.shift),
            AppKey::Home => self.move_home(modifiers.shift),
            AppKey::End => self.move_end(modifiers.shift),
            AppKey::PageUp => self.move_vertical(-10, modifiers.shift),
            AppKey::PageDown => self.move_vertical(10, modifiers.shift),
            _ => {}
        }
        events
    }

    pub fn on_text_commit(&mut self, text: &str) -> bool {
        if !self.focused {
            return false;
        }
        if self.find_open && self.find_focused {
            self.find_query.push_str(text);
            self.recompute_find_matches();
            if !self.find_matches.is_empty() {
                self.jump_to_find_match(0);
            }
            return true;
        }
        self.insert_text(text);
        true
    }

    pub fn on_ime_preedit(&mut self, text: &str) {
        if self.focused && !(self.find_open && self.find_focused) {
            self.ime_preedit = text.to_string();
        }
    }

    /// 原生 GPU 渲染 `.rpy` / `.sks` 多行代码编辑器（顶部 28px 工具栏、行号槽、`voice` 试听按钮、语法着色、安全 Live Preview、SKS 单语言投影、选区、执行行标记 `>`、横纵滚动条、光标、IME、Cmd+F 浮条与语言下拉菜单）。
    pub fn render(
        &mut self,
        rect: [f32; 4],
        exec_line_1based: Option<usize>,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> Vec<UiDrawCommand> {
        self.last_rect = rect;
        self.find_hits.clear();
        self.voice_hits.clear();
        self.lang_option_hits.clear();
        self.undo_btn_rect = [0.0; 4];
        self.redo_btn_rect = [0.0; 4];
        self.rich_toggle_rect = [0.0; 4];
        self.lang_dropdown_btn_rect = [0.0; 4];
        self.lang_dropdown_menu_rect = [0.0; 4];
        let mut cmds = Vec::new();
        let [rx, ry, rw, rh] = rect;

        let toolbar_h = TOOLBAR_H.min(rh.max(0.0));
        let content_y = ry + toolbar_h;
        let content_rh = (rh - toolbar_h).max(0.0);

        // 惰性测量全文件最长行宽度（仅在文件/视图变更时测量候选最长的 8 行，零逐帧开销）
        self.ensure_max_width_measured(text, pixel_scale);

        let (cur_line_1, _cur_col_1) = self.cursor_line_col();
        let cur_line_idx = cur_line_1 - 1;
        let sel_range = self.selection_range();
        let plain_opts = self.line_plain_options();

        if self.need_ensure_cursor_y {
            self.need_ensure_cursor_y = false;
            self.ensure_line_visible(cur_line_idx);
        }

        // 光标移动/输入/查找时自动横向跟随，确保右侧超长行可自由查看与编辑
        if self.need_ensure_cursor_x {
            self.need_ensure_cursor_x = false;
            let cur_str = self.view_line_text_no_newline(cur_line_idx);
            let line_start = self.view_line_start_char(cur_line_idx);
            let col_chars = self
                .cursor
                .saturating_sub(line_start)
                .min(cur_str.chars().count());
            let caret_rel_x = measure_prefix(&cur_str, col_chars, text, pixel_scale, plain_opts);
            let cur_full_w = text.measure_text_width_with_opts(
                &cur_str,
                FONT_CODE,
                CODE_FONT_SIZE,
                pixel_scale,
                plain_opts,
            );
            if cur_full_w > self.content_max_width {
                self.content_max_width = cur_full_w;
            }
            let view_w = (rw - GUTTER_WIDTH - TEXT_PAD_X * 2.0 - 12.0).max(40.0);
            if caret_rel_x < self.scroll_x + 12.0 {
                self.scroll_x = (caret_rel_x - 24.0).max(0.0);
            } else if caret_rel_x > self.scroll_x + view_w - 24.0 {
                self.scroll_x = (caret_rel_x - view_w + 48.0).clamp(0.0, self.max_scroll_x());
            }
        }
        let max_sx = self.max_scroll_x();
        self.scroll_x = self.scroll_x.clamp(0.0, max_sx);
        let max_sy = self.max_scroll_y();
        self.scroll_y = self.scroll_y.clamp(0.0, max_sy);
        let has_hscroll = max_sx > 1.0;
        let body_h = if has_hscroll {
            (content_rh - HSCROLL_HEIGHT).max(LINE_HEIGHT)
        } else {
            content_rh
        };

        // 背景与行号槽底板
        let pal = self.active_palette();
        push_quad(&mut cmds, rect, pal.bg, pal.border, 1.0, 0.0);
        push_quad(
            &mut cmds,
            [rx, content_y, GUTTER_WIDTH, content_rh],
            pal.gutter,
            pal.border,
            1.0,
            0.0,
        );

        let total_lines = self.line_count();
        let first_vis = ((self.scroll_y / LINE_HEIGHT).floor() as usize).min(total_lines - 1);
        let vis_count = ((body_h / LINE_HEIGHT).ceil() as usize + 2).min(total_lines - first_vis);
        let code_x = rx + GUTTER_WIDTH + TEXT_PAD_X - self.scroll_x;
        let code_clip = [
            rx + GUTTER_WIDTH,
            content_y,
            (rw - GUTTER_WIDTH).max(10.0),
            body_h,
        ];
        let space_w = text
            .measure_text_width_with_opts("    ", FONT_CODE, CODE_FONT_SIZE, pixel_scale, plain_opts)
            .max(16.0);

        // 1. 裁剪绘制行号槽、`voice` 语音试听按钮与执行行标记
        cmds.push(UiDrawCommand::PushClip([rx, content_y, GUTTER_WIDTH, body_h]));
        for line_idx in first_vis..(first_vis + vis_count) {
            let ly = content_y + TEXT_PAD_Y + line_idx as f32 * LINE_HEIGHT - self.scroll_y;
            let is_exec = exec_line_1based == Some(line_idx + 1);
            let is_cur = line_idx == cur_line_idx;

            if is_exec {
                push_quad(
                    &mut cmds,
                    [rx + 1.5, ly + 2.0, 2.5, LINE_HEIGHT - 4.0],
                    pal.exec_accent,
                    [0.0; 4],
                    0.0,
                    pal.corner_radius * 0.4,
                );
            }

            let line_str = self.view_line_text_no_newline(line_idx);
            if let Some(voice_path) = extract_voice_path(&line_str) {
                let btn_r = [rx + 5.0, ly + 2.0, 15.0, 14.0];
                let hovered = point_in_rect(self.pointer[0], self.pointer[1], btn_r);
                let active = self.playing_voice.as_deref() == Some(voice_path.as_str());
                let bg = if hovered {
                    pal.voice_bg_hover
                } else if active {
                    pal.voice_bg_active
                } else {
                    pal.voice_bg
                };
                let border = if hovered || active {
                    pal.voice_border_active
                } else {
                    pal.voice_border
                };
                let icon_col = if hovered {
                    pal.voice_icon_hover
                } else {
                    pal.voice_icon
                };
                push_quad(&mut cmds, btn_r, bg, border, 1.0, pal.corner_radius);
                push_text(
                    &mut cmds,
                    text,
                    "▶",
                    [btn_r[0] + 0.5, btn_r[1] - 0.5, btn_r[2], btn_r[3]],
                    FONT_UI,
                    8.5,
                    600,
                    "center",
                    icon_col,
                    pixel_scale,
                );
                self.voice_hits.push((btn_r, voice_path));
            }

            let num_str = if is_exec {
                format!(">{}", line_idx + 1)
            } else {
                format!("{}", line_idx + 1)
            };
            push_text(
                &mut cmds,
                text,
                &num_str,
                [rx + 21.0, ly, GUTTER_WIDTH - 26.0, LINE_HEIGHT],
                FONT_CODE,
                10.5,
                if is_exec || is_cur { 600 } else { 400 },
                "right",
                if is_exec {
                    pal.exec_accent
                } else if is_cur {
                    pal.gutter_active
                } else {
                    pal.gutter_text
                },
                pixel_scale,
            );
        }
        cmds.push(UiDrawCommand::PopClip);

        // 2. 裁剪绘制代码区（高亮行、选区、查找命中、缩进线、语法着色 token、光标与 IME）
        cmds.push(UiDrawCommand::PushClip(code_clip));
        for line_idx in first_vis..(first_vis + vis_count) {
            let ly = content_y + TEXT_PAD_Y + line_idx as f32 * LINE_HEIGHT - self.scroll_y;
            let is_exec = exec_line_1based == Some(line_idx + 1);
            let is_cur = line_idx == cur_line_idx;
            if is_exec {
                push_quad(
                    &mut cmds,
                    [code_clip[0], ly, code_clip[2], LINE_HEIGHT],
                    pal.exec_line,
                    [0.0; 4],
                    0.0,
                    0.0,
                );
            } else if is_cur && self.focused {
                push_quad(
                    &mut cmds,
                    [code_clip[0], ly, code_clip[2], LINE_HEIGHT],
                    pal.cur_line,
                    [0.0; 4],
                    0.0,
                    0.0,
                );
            }

            let line_str = self.view_line_text_no_newline(line_idx);
            let line_char_start = self.view_line_start_char(line_idx);
            let line_char_len = line_str.chars().count();
            let line_char_end = line_char_start + line_char_len;
            let line_opts = self.line_render_options(line_idx, cur_line_idx, sel_range);

            // 4 空格缩进参考线
            let indent_levels = leading_spaces(&line_str) / 4;
            for lv in 1..=indent_levels {
                let gx = code_x + lv as f32 * space_w;
                push_quad(
                    &mut cmds,
                    [gx, ly, 1.0, LINE_HEIGHT],
                    pal.indent_guide,
                    [0.0; 4],
                    0.0,
                    0.0,
                );
            }

            // 查找匹配高亮
            if self.find_open && !self.find_matches.is_empty() {
                for (mi, &(ms, me)) in self.find_matches.iter().enumerate() {
                    if me <= line_char_start || ms >= line_char_end {
                        continue;
                    }
                    let c0 = ms.saturating_sub(line_char_start);
                    let c1 = (me - line_char_start).min(line_char_len);
                    let x0 = code_x + measure_prefix(&line_str, c0, text, pixel_scale, plain_opts);
                    let x1 = code_x + measure_prefix(&line_str, c1, text, pixel_scale, plain_opts);
                    let col = if mi == self.find_active_idx {
                        pal.find_active
                    } else {
                        pal.find_match
                    };
                    push_quad(
                        &mut cmds,
                        [x0, ly + 1.0, (x1 - x0).max(4.0), LINE_HEIGHT - 2.0],
                        col,
                        [0.0; 4],
                        0.0,
                        pal.corner_radius.min(2.0),
                    );
                }
            }

            // 选区高亮
            if let Some((ss, se)) = sel_range {
                if se > line_char_start && ss <= line_char_end {
                    let c0 = ss.saturating_sub(line_char_start);
                    let c1 = (se.saturating_sub(line_char_start)).min(line_char_len);
                    let x0 = code_x + measure_prefix(&line_str, c0, text, pixel_scale, plain_opts);
                    let x1 = if se > line_char_end {
                        code_x
                            + measure_prefix(&line_str, line_char_len, text, pixel_scale, plain_opts)
                            + 8.0
                    } else {
                        code_x + measure_prefix(&line_str, c1, text, pixel_scale, plain_opts)
                    };
                    if x1 > x0 + 0.5 {
                        push_quad(
                            &mut cmds,
                            [x0, ly + 1.0, x1 - x0, LINE_HEIGHT - 2.0],
                            pal.selection,
                            [0.0; 4],
                            0.0,
                            pal.corner_radius.min(2.0),
                        );
                    }
                }
            }

            // `.rpy` / `.sks` 语法着色逐 token 线性游标绘制
            let spans = highlight_script_line_with_rich_tags(
                self.current_rel_path(),
                &line_str,
                !line_opts.parse_rich,
            );
            let mut cursor_x = code_x;
            let mut prev_end = 0usize;
            for span in spans {
                if span.byte_start > prev_end {
                    let gap_txt = &line_str[prev_end..span.byte_start];
                    cursor_x += text.measure_text_width_with_opts(
                        gap_txt,
                        FONT_CODE,
                        CODE_FONT_SIZE,
                        pixel_scale,
                        line_opts,
                    );
                }
                let tok = &line_str[span.byte_start..span.byte_end];
                prev_end = span.byte_end;
                if tok.is_empty() {
                    continue;
                }
                let tw = text.measure_text_width_with_opts(
                    tok,
                    FONT_CODE,
                    CODE_FONT_SIZE,
                    pixel_scale,
                    line_opts,
                );
                // 水平视口剔除：完全滚出代码区左右边界的 token 直接跳过
                if cursor_x + tw >= code_clip[0] - 8.0 && cursor_x <= code_clip[0] + code_clip[2] + 8.0
                {
                    push_text_with_opts(
                        &mut cmds,
                        text,
                        tok,
                        [cursor_x, ly, tw.max(6.0) + 8.0, LINE_HEIGHT],
                        FONT_CODE,
                        CODE_FONT_SIZE,
                        400,
                        "left",
                        span.kind.color_for(self.theme),
                        pixel_scale,
                        line_opts,
                    );
                }
                cursor_x += tw;
            }
            let rendered_w = cursor_x - code_x;
            if rendered_w > self.content_max_width {
                self.content_max_width = rendered_w;
            }

            // 光标与中文 IME 预编辑下划线（光标行始终为源码直出，与 plain_opts 1:1 对齐）
            if is_cur && self.focused && !(self.find_open && self.find_focused) {
                let col_chars = self.cursor.saturating_sub(line_char_start).min(line_char_len);
                let cx = code_x + measure_prefix(&line_str, col_chars, text, pixel_scale, plain_opts);
                if !self.ime_preedit.is_empty() {
                    let iw = text
                        .measure_text_width_with_opts(
                            &self.ime_preedit,
                            FONT_CODE,
                            CODE_FONT_SIZE,
                            pixel_scale,
                            plain_opts,
                        )
                        .max(12.0);
                    push_quad(
                        &mut cmds,
                        [cx, ly + 1.0, iw + 4.0, LINE_HEIGHT - 2.0],
                        pal.ime_bg,
                        [0.0; 4],
                        0.0,
                        pal.corner_radius.min(2.0),
                    );
                    push_text_with_opts(
                        &mut cmds,
                        text,
                        &self.ime_preedit,
                        [cx + 2.0, ly, iw + 6.0, LINE_HEIGHT],
                        FONT_CODE,
                        CODE_FONT_SIZE,
                        500,
                        "left",
                        pal.ime_text,
                        pixel_scale,
                        plain_opts,
                    );
                    push_quad(
                        &mut cmds,
                        [cx, ly + LINE_HEIGHT - 2.0, iw + 4.0, 1.5],
                        pal.caret,
                        [0.0; 4],
                        0.0,
                        0.0,
                    );
                } else if self.caret_clock < 0.72 {
                    push_quad(
                        &mut cmds,
                        [cx, ly + 2.0, 1.6, LINE_HEIGHT - 4.0],
                        pal.caret,
                        [0.0; 4],
                        0.0,
                        0.0,
                    );
                }
            }
        }
        cmds.push(UiDrawCommand::PopClip);

        // 3. 垂直滚动条
        let max_scroll = self.max_scroll_y();
        if max_scroll > 1.0 {
            let content_h = total_lines as f32 * LINE_HEIGHT + TEXT_PAD_Y * 2.0;
            let thumb_h = (body_h * (body_h / content_h)).clamp(20.0, body_h);
            let frac = self.scroll_y / max_scroll;
            let ty = content_y + (body_h - thumb_h) * frac;
            push_quad(
                &mut cmds,
                [rx + rw - 5.0, ty, 3.0, thumb_h],
                pal.scroll_thumb,
                [0.0; 4],
                0.0,
                pal.corner_radius * 0.5,
            );
        }

        // 3.5 底部水平滚动条（支持鼠标拖拽与轨道点击，配合触控板双指/Shift+滚轮横向查看与编辑超长行）
        let max_sx = self.max_scroll_x();
        if max_sx > 1.0 {
            let track_x = rx + GUTTER_WIDTH;
            let track_y = content_y + content_rh - HSCROLL_HEIGHT;
            let track_w = (rw - GUTTER_WIDTH - 6.0).max(24.0);
            let track_r = [track_x, track_y, track_w, HSCROLL_HEIGHT];
            let view_w = (rw - GUTTER_WIDTH - TEXT_PAD_X * 2.0 - 12.0).max(40.0);
            let content_w = (self.content_max_width + 48.0).max(view_w + 1.0);
            let thumb_w = (track_w * (view_w / content_w)).clamp(28.0, track_w);
            let frac = (self.scroll_x / max_sx).clamp(0.0, 1.0);
            let thumb_x = track_x + (track_w - thumb_w) * frac;
            let thumb_r = [thumb_x, track_y + 2.0, thumb_w, HSCROLL_HEIGHT - 4.0];
            let hovered = self.dragging_hscroll.is_some()
                || point_in_rect(self.pointer[0], self.pointer[1], track_r);
            push_quad(
                &mut cmds,
                track_r,
                pal.scroll_track,
                [0.0; 4],
                0.0,
                0.0,
            );
            push_quad(
                &mut cmds,
                [track_x, track_y, track_w + 6.0, 1.0],
                pal.border,
                [0.0; 4],
                0.0,
                0.0,
            );
            push_quad(
                &mut cmds,
                thumb_r,
                if hovered {
                    pal.scroll_thumb_hover
                } else {
                    pal.scroll_thumb
                },
                [0.0; 4],
                0.0,
                pal.corner_radius,
            );
            self.hscroll_track_rect = track_r;
            self.hscroll_thumb_rect = thumb_r;
        } else {
            self.hscroll_track_rect = [0.0; 4];
            self.hscroll_thumb_rect = [0.0; 4];
        }

        // 4. 页内查找浮动条 (Cmd+F)
        if self.find_open {
            let fw = 304.0;
            let fh = 32.0;
            let fx = rx + rw - fw - 10.0;
            let fy = content_y + 6.0;
            push_quad(
                &mut cmds,
                [fx, fy, fw, fh],
                pal.find_bar_bg,
                pal.find_bar_border,
                1.0,
                if pal.corner_radius > 0.0 { 5.0 } else { 0.0 },
            );
            let input_r = [fx + 6.0, fy + 4.0, 152.0, 24.0];
            push_quad(
                &mut cmds,
                input_r,
                pal.bg,
                if self.find_focused { pal.caret } else { pal.border },
                1.0,
                pal.corner_radius,
            );
            let q_disp = if self.find_query.is_empty() && !self.find_focused {
                "查找...".into()
            } else if self.find_focused {
                format!("{}|", self.find_query)
            } else {
                self.find_query.clone()
            };
            push_text(
                &mut cmds,
                text,
                &q_disp,
                [input_r[0] + 5.0, input_r[1], input_r[2] - 10.0, input_r[3]],
                FONT_UI,
                11.0,
                400,
                "left",
                if self.find_query.is_empty() { pal.gutter_text } else { pal.find_text },
                pixel_scale,
            );
            self.find_hits.push((input_r, FindHitKind::Input));

            let count_str = if self.find_matches.is_empty() {
                "0/0".into()
            } else {
                format!("{}/{}", self.find_active_idx + 1, self.find_matches.len())
            };
            push_text(
                &mut cmds,
                text,
                &count_str,
                [fx + 162.0, fy + 4.0, 44.0, 24.0],
                FONT_UI,
                10.5,
                500,
                "center",
                pal.gutter_text,
                pixel_scale,
            );

            for (bx, lbl, kind) in [
                (fx + 210.0, "上", FindHitKind::Prev),
                (fx + 240.0, "下", FindHitKind::Next),
                (fx + 272.0, "×", FindHitKind::Close),
            ] {
                let br = [bx, fy + 4.0, 26.0, 24.0];
                let btn_hovered = point_in_rect(self.pointer[0], self.pointer[1], br);
                let btn_bg = if btn_hovered {
                    pal.find_btn_active_bg
                } else {
                    pal.find_btn_bg
                };
                push_quad(&mut cmds, br, btn_bg, pal.border, 1.0, pal.corner_radius);
                push_text(
                    &mut cmds,
                    text,
                    lbl,
                    br,
                    FONT_UI,
                    11.0,
                    500,
                    "center",
                    pal.find_text,
                    pixel_scale,
                );
                self.find_hits.push((br, kind));
            }
        }

        // 5. 顶部 28px 主题化工具栏（接入 EditorPalette，覆盖全部主题且无浅色条残留）
        if toolbar_h >= 12.0 {
            let tb_rect = [rx, ry, rw, toolbar_h];
            let btn_radius = pal.corner_radius.min(3.0);
            cmds.push(UiDrawCommand::PushClip(tb_rect));
            push_quad(&mut cmds, tb_rect, pal.toolbar_bg, [0.0; 4], 0.0, 0.0);
            push_quad(
                &mut cmds,
                [rx, ry + toolbar_h - 1.0, rw, 1.0],
                pal.toolbar_divider,
                [0.0; 4],
                0.0,
                0.0,
            );

            let btn_h = (toolbar_h - 8.0).max(12.0);
            let btn_y = ry + (toolbar_h - btn_h) * 0.5;
            let mut next_x = rx + 8.0;

            // 左侧：撤销 / 重做按钮（带可用/禁用视觉态与命中区）
            let can_undo = self.can_undo();
            let undo_r = [next_x, btn_y, 42.0, btn_h];
            let undo_hovered = can_undo && point_in_rect(self.pointer[0], self.pointer[1], undo_r);
            let (undo_bg, undo_border, undo_text) = if !can_undo {
                (
                    pal.toolbar_btn_disabled_bg,
                    pal.border,
                    pal.toolbar_disabled_text,
                )
            } else if undo_hovered {
                (
                    pal.toolbar_btn_hover_bg,
                    pal.toolbar_btn_active_border,
                    pal.toolbar_text,
                )
            } else {
                (pal.toolbar_btn_bg, pal.toolbar_divider, pal.toolbar_text)
            };
            push_quad(&mut cmds, undo_r, undo_bg, undo_border, 1.0, btn_radius);
            push_text(
                &mut cmds,
                text,
                "撤销",
                undo_r,
                FONT_UI,
                11.0,
                500,
                "center",
                undo_text,
                pixel_scale,
            );
            self.undo_btn_rect = undo_r;
            next_x = undo_r[0] + undo_r[2] + 4.0;

            let can_redo = self.can_redo();
            let redo_r = [next_x, btn_y, 42.0, btn_h];
            let redo_hovered = can_redo && point_in_rect(self.pointer[0], self.pointer[1], redo_r);
            let (redo_bg, redo_border, redo_text) = if !can_redo {
                (
                    pal.toolbar_btn_disabled_bg,
                    pal.border,
                    pal.toolbar_disabled_text,
                )
            } else if redo_hovered {
                (
                    pal.toolbar_btn_hover_bg,
                    pal.toolbar_btn_active_border,
                    pal.toolbar_text,
                )
            } else {
                (pal.toolbar_btn_bg, pal.toolbar_divider, pal.toolbar_text)
            };
            push_quad(&mut cmds, redo_r, redo_bg, redo_border, 1.0, btn_radius);
            push_text(
                &mut cmds,
                text,
                "重做",
                redo_r,
                FONT_UI,
                11.0,
                500,
                "center",
                redo_text,
                pixel_scale,
            );
            self.redo_btn_rect = redo_r;
            next_x = redo_r[0] + redo_r[2] + 8.0;

            // 紧邻：富文本开关按钮
            let rich_r = [next_x, btn_y, 84.0, btn_h];
            let rich_hovered = point_in_rect(self.pointer[0], self.pointer[1], rich_r);
            let rich_bg = if self.rich_preview {
                pal.toolbar_btn_active_bg
            } else if rich_hovered {
                pal.toolbar_btn_hover_bg
            } else {
                pal.toolbar_btn_bg
            };
            let rich_border = if self.rich_preview {
                pal.toolbar_btn_active_border
            } else {
                pal.toolbar_divider
            };
            push_quad(&mut cmds, rich_r, rich_bg, rich_border, 1.0, btn_radius);
            let rich_label = if self.rich_preview {
                "富文本: 开"
            } else {
                "富文本: 关"
            };
            push_text(
                &mut cmds,
                text,
                rich_label,
                rich_r,
                FONT_UI,
                11.0,
                if self.rich_preview { 600 } else { 500 },
                "center",
                pal.toolbar_text,
                pixel_scale,
            );
            self.rich_toggle_rect = rich_r;

            // 紧邻：SKS 语言下拉触发器（仅 .sks 文件显示）
            next_x = rich_r[0] + rich_r[2] + 8.0;
            if self.is_sks_file() {
                let lang_r = [next_x, btn_y, 134.0, btn_h];
                let lang_hovered = point_in_rect(self.pointer[0], self.pointer[1], lang_r);
                let lang_bg = if self.lang_dropdown_open {
                    pal.toolbar_btn_active_bg
                } else if lang_hovered {
                    pal.toolbar_btn_hover_bg
                } else {
                    pal.toolbar_btn_bg
                };
                let lang_border = if self.lang_dropdown_open {
                    pal.toolbar_btn_active_border
                } else {
                    pal.toolbar_divider
                };
                push_quad(&mut cmds, lang_r, lang_bg, lang_border, 1.0, btn_radius);
                let lang_label = match self.lang_view {
                    ScriptLangView::Lang(tag) => {
                        format!("{} ({tag}) ▾", language_display_name(tag))
                    }
                    ScriptLangView::All => "全部源码 ▾".to_string(),
                };
                push_text(
                    &mut cmds,
                    text,
                    &lang_label,
                    [lang_r[0] + 6.0, lang_r[1], lang_r[2] - 12.0, lang_r[3]],
                    FONT_UI,
                    11.0,
                    500,
                    "center",
                    pal.toolbar_text,
                    pixel_scale,
                );
                self.lang_dropdown_btn_rect = lang_r;
                next_x = lang_r[0] + lang_r[2] + 8.0;
            }

            // 工具栏右侧：错误提示或轻量模式状态
            let status_w = (rx + rw - 10.0 - next_x).max(0.0);
            if status_w > 24.0 {
                let (status_txt, status_col) = if let Some(ref err) = self.toolbar_notice {
                    (err.as_str(), pal.toolbar_error_text)
                } else if self.rich_preview {
                    ("实时富文本 · 光标行展开源码", pal.toolbar_muted_text)
                } else {
                    ("源码直出", pal.toolbar_muted_text)
                };
                push_text(
                    &mut cmds,
                    text,
                    status_txt,
                    [next_x, ry, status_w, toolbar_h],
                    FONT_UI,
                    10.5,
                    if self.toolbar_notice.is_some() { 500 } else { 400 },
                    "right",
                    status_col,
                    pixel_scale,
                );
            }
            cmds.push(UiDrawCommand::PopClip);
        }

        // 6. SKS 语言下拉菜单弹层（最后绘制，确保零遮挡、零穿透）
        if self.lang_dropdown_open && self.is_sks_file() {
            let menu_x = self.lang_dropdown_btn_rect[0];
            let menu_y = ry + toolbar_h;
            let menu_w = 154.0;
            let row_h = 22.0;
            let mut options: Vec<(String, ScriptLangView)> =
                Vec::with_capacity(ALL_SCRIPT_LANGUAGES.len() + 1);
            for &(tag, name, _) in ALL_SCRIPT_LANGUAGES {
                options.push((format!("{name} ({tag})"), ScriptLangView::Lang(tag)));
            }
            options.push(("全部源码".to_string(), ScriptLangView::All));

            let menu_h = options.len() as f32 * row_h;
            let menu_r = [menu_x, menu_y, menu_w, menu_h];
            self.lang_dropdown_menu_rect = menu_r;
            push_quad(
                &mut cmds,
                menu_r,
                pal.toolbar_btn_bg,
                pal.toolbar_divider,
                1.0,
                pal.corner_radius.min(3.0),
            );

            for (idx, (label, opt_view)) in options.into_iter().enumerate() {
                let opt_r = [menu_x + 1.0, menu_y + idx as f32 * row_h, menu_w - 2.0, row_h];
                let selected = self.lang_view == opt_view;
                let hovered = point_in_rect(self.pointer[0], self.pointer[1], opt_r);
                if selected || hovered {
                    let bg = if selected {
                        pal.toolbar_btn_active_bg
                    } else {
                        pal.toolbar_btn_hover_bg
                    };
                    push_quad(&mut cmds, opt_r, bg, [0.0; 4], 0.0, 0.0);
                }
                push_text(
                    &mut cmds,
                    text,
                    &label,
                    [opt_r[0] + 8.0, opt_r[1], opt_r[2] - 16.0, opt_r[3]],
                    FONT_UI,
                    11.0,
                    if selected { 600 } else { 400 },
                    "left",
                    pal.toolbar_text,
                    pixel_scale,
                );
                self.lang_option_hits.push((opt_r, opt_view));
            }
        }

        cmds
    }

    fn hit_test_char_index(
        &self,
        x: f32,
        y: f32,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> usize {
        let [rx, ry, _, _] = self.last_rect;
        let content_y = ry + TOOLBAR_H;
        let rel_y = y - (content_y + TEXT_PAD_Y) + self.scroll_y;
        let line_idx = ((rel_y / LINE_HEIGHT).floor().max(0.0) as usize)
            .min(self.rope.len_lines().saturating_sub(1));
        let line_str = self.view_line_text_no_newline(line_idx);
        let rel_x = (x - (rx + GUTTER_WIDTH + TEXT_PAD_X) + self.scroll_x).max(0.0);
        let opts = self.line_plain_options();

        let chars: Vec<char> = line_str.chars().collect();
        let mut best_col = 0usize;
        let mut best_dist = rel_x;
        let mut prefix = String::new();
        for (i, ch) in chars.iter().enumerate() {
            prefix.push(*ch);
            let w =
                text.measure_text_width_with_opts(&prefix, FONT_CODE, CODE_FONT_SIZE, pixel_scale, opts);
            let d = (w - rel_x).abs();
            if d <= best_dist {
                best_dist = d;
                best_col = i + 1;
            }
            if w > rel_x + 24.0 {
                break;
            }
        }
        self.view_line_start_char(line_idx) + best_col
    }

    fn select_word_at(&mut self, char_idx: usize) {
        let (line_idx, col) = self.view_char_to_line_col(char_idx);
        let line_chars: Vec<char> = self.view_line_text_no_newline(line_idx).chars().collect();
        if line_chars.is_empty() {
            self.anchor = None;
            self.cursor = self.view_line_start_char(line_idx);
            return;
        }
        let idx = col.min(line_chars.len().saturating_sub(1));
        let ch = line_chars[idx];
        let class = char_word_class(ch);
        let mut start = idx;
        while start > 0 && char_word_class(line_chars[start - 1]) == class {
            start -= 1;
        }
        let mut end = idx + 1;
        while end < line_chars.len() && char_word_class(line_chars[end]) == class {
            end += 1;
        }
        let line_start = self.view_line_start_char(line_idx);
        self.anchor = Some(line_start + start);
        self.cursor = line_start + end;
        self.preferred_col = None;
    }

    fn move_horizontal(&mut self, delta: isize, extend: bool) {
        self.last_coalesce = None;
        if !extend {
            if let Some((s, e)) = self.selection_range() {
                self.cursor = if delta < 0 { s } else { e };
                self.anchor = None;
                self.preferred_col = None;
                self.need_ensure_cursor_x = true;
                return;
            }
        } else if self.anchor.is_none() {
            self.anchor = Some(self.cursor);
        }
        let len = self.view_len_chars() as isize;
        self.cursor = (self.cursor as isize + delta).clamp(0, len) as usize;
        self.preferred_col = None;
        let (line, _) = self.view_char_to_line_col(self.cursor);
        self.ensure_line_visible(line);
        self.need_ensure_cursor_x = true;
    }

    fn move_vertical(&mut self, line_delta: isize, extend: bool) {
        self.last_coalesce = None;
        if extend {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        let (cur_line, cur_col) = self.view_char_to_line_col(self.cursor);
        let target_col = self.preferred_col.unwrap_or(cur_col);
        self.preferred_col = Some(target_col);

        let max_line = self.rope.len_lines().saturating_sub(1) as isize;
        let next_line = (cur_line as isize + line_delta).clamp(0, max_line) as usize;
        self.cursor = self.view_line_col_to_char(next_line, target_col);
        self.ensure_line_visible(next_line);
        self.need_ensure_cursor_x = true;
    }

    fn move_home(&mut self, extend: bool) {
        self.last_coalesce = None;
        if extend {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        let (cur_line, _) = self.view_char_to_line_col(self.cursor);
        self.cursor = self.view_line_start_char(cur_line);
        self.preferred_col = None;
        self.need_ensure_cursor_x = true;
    }

    fn move_end(&mut self, extend: bool) {
        self.last_coalesce = None;
        if extend {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        let (cur_line, _) = self.view_char_to_line_col(self.cursor);
        let line_len = self.view_line_char_len(cur_line);
        self.cursor = self.view_line_start_char(cur_line) + line_len;
        self.preferred_col = None;
        self.need_ensure_cursor_x = true;
    }

    fn line_text_no_newline(&self, line_idx: usize) -> String {
        if line_idx >= self.rope.len_lines() {
            return String::new();
        }
        let s = self.rope.line(line_idx).to_string();
        s.trim_end_matches(['\r', '\n']).to_string()
    }

    fn delete_selection_internal(&mut self) {
        if let Some((s, e)) = self.selection_range() {
            self.rope.remove(s..e);
            self.cursor = s;
            self.anchor = None;
        }
    }

    fn push_undo_checkpoint(&mut self) {
        self.last_coalesce = None;
        if self.undo_stack.len() >= UNDO_HISTORY_LIMIT {
            self.undo_stack.remove(0);
        }
        let (cursor_line, cursor_col) = self.view_char_to_line_col(self.cursor);
        self.undo_stack.push(UndoEntry {
            rope: self.rope.clone(),
            cursor: self.cursor,
            anchor: self.anchor,
            lang_view: self.lang_view,
            cursor_line,
            cursor_col,
            rev: self.current_rev,
        });
        self.redo_stack.clear();
    }

    fn push_undo_checkpoint_or_coalesce(&mut self, kind: EditCoalesceKind) {
        let now = Instant::now();
        let should_coalesce = !self.undo_stack.is_empty()
            && self.last_coalesce.is_some_and(|last| {
                last.kind == kind
                    && last.cursor_after == self.cursor
                    && last.lang_view == self.lang_view
                    && now.duration_since(last.at).as_millis() <= UNDO_COALESCE_WINDOW_MS
            });
        if should_coalesce {
            self.redo_stack.clear();
        } else {
            self.push_undo_checkpoint();
        }
    }

    fn record_coalesce(&mut self, kind: EditCoalesceKind) {
        self.last_coalesce = Some(LastCoalesceEdit {
            kind,
            cursor_after: self.cursor,
            lang_view: self.lang_view,
            at: Instant::now(),
        });
    }

    fn bump_rev(&mut self) {
        self.current_rev = self.next_rev;
        self.next_rev = self.next_rev.wrapping_add(1);
    }

    fn rebuild_projected_cache(&mut self) {
        let Some(target_lang) = self.current_display_language() else {
            self.projected_cache = None;
            return;
        };
        let default_lang = self.default_script_language;
        let total_lines = self.rope.len_lines();
        let mut lines = Vec::with_capacity(total_lines);
        let mut running_chars = 0usize;
        for line_idx in 0..total_lines {
            let raw_line = self.line_text_no_newline(line_idx);
            let proj = project_sks_line(&raw_line, target_lang, default_lang);
            let view_char_len = proj.view_text.chars().count();
            lines.push(ProjectedLineEntry {
                proj,
                view_char_start: running_chars,
                view_char_len,
            });
            running_chars += view_char_len;
            if line_idx + 1 < total_lines {
                running_chars += 1;
            }
        }
        self.projected_cache = Some(ProjectedDocCache {
            lines,
            total_chars: running_chars,
        });
    }

    fn view_len_chars(&self) -> usize {
        if let Some(ref cache) = self.projected_cache {
            cache.total_chars
        } else {
            self.rope.len_chars()
        }
    }

    fn view_line_start_char(&self, line_idx: usize) -> usize {
        if let Some(ref cache) = self.projected_cache {
            cache
                .lines
                .get(line_idx)
                .map(|e| e.view_char_start)
                .unwrap_or(cache.total_chars)
        } else {
            self.rope
                .line_to_char(line_idx.min(self.rope.len_lines().saturating_sub(1)))
        }
    }

    fn view_line_char_len(&self, line_idx: usize) -> usize {
        if let Some(ref cache) = self.projected_cache {
            cache.lines.get(line_idx).map(|e| e.view_char_len).unwrap_or(0)
        } else {
            self.line_text_no_newline(line_idx).chars().count()
        }
    }

    fn view_line_text_no_newline(&self, line_idx: usize) -> String {
        if let Some(ref cache) = self.projected_cache {
            cache
                .lines
                .get(line_idx)
                .map(|e| e.proj.view_text.clone())
                .unwrap_or_default()
        } else {
            self.line_text_no_newline(line_idx)
        }
    }

    fn view_full_text(&self) -> String {
        let Some(ref cache) = self.projected_cache else {
            return self.rope.to_string();
        };
        let mut out = String::with_capacity(cache.total_chars + 16);
        for (idx, entry) in cache.lines.iter().enumerate() {
            out.push_str(&entry.proj.view_text);
            if idx + 1 < cache.lines.len() {
                out.push('\n');
            }
        }
        out
    }

    fn view_char_to_line_col(&self, char_idx: usize) -> (usize, usize) {
        if let Some(ref cache) = self.projected_cache {
            if cache.lines.is_empty() {
                return (0, 0);
            }
            let c = char_idx.min(cache.total_chars);
            let line_idx = cache
                .lines
                .partition_point(|e| e.view_char_start <= c)
                .saturating_sub(1);
            let entry = &cache.lines[line_idx];
            let col = c.saturating_sub(entry.view_char_start).min(entry.view_char_len);
            (line_idx, col)
        } else {
            let clamped = char_idx.min(self.rope.len_chars());
            let line_idx = self.rope.char_to_line(clamped);
            let col = clamped - self.rope.line_to_char(line_idx);
            (line_idx, col)
        }
    }

    fn view_line_col_to_char(&self, line_idx: usize, col: usize) -> usize {
        let clamped_line = line_idx.min(self.rope.len_lines().saturating_sub(1));
        let start = self.view_line_start_char(clamped_line);
        let len = self.view_line_char_len(clamped_line);
        start + col.min(len)
    }

    fn reproject_col_on_line(
        &self,
        line_idx: usize,
        old_proj: Option<&ProjectedSksLine>,
        old_col: usize,
    ) -> usize {
        let new_len = self.view_line_char_len(line_idx);
        let new_proj = self
            .projected_cache
            .as_ref()
            .and_then(|c| c.lines.get(line_idx))
            .map(|e| &e.proj);

        match (old_proj, new_proj) {
            // 原文(All) -> 单语言投影
            (None, Some(np)) if np.is_localizable => {
                if old_col <= np.raw_prefix_chars {
                    old_col
                } else if old_col >= np.raw_suffix_start_char {
                    let suffix_len = np.raw_suffix_end_char - np.raw_suffix_start_char;
                    let view_suffix_start = new_len.saturating_sub(suffix_len);
                    (view_suffix_start + (old_col - np.raw_suffix_start_char)).min(new_len)
                } else if let (Some(rr), Some(vr)) =
                    (&np.target_content_raw_chars, &np.target_content_view_chars)
                {
                    if old_col >= rr.start && old_col <= rr.end {
                        (vr.start + (old_col - rr.start)).min(vr.end)
                    } else {
                        vr.end
                    }
                } else if let Some(vr) = &np.target_content_view_chars {
                    vr.end
                } else {
                    old_col.min(new_len)
                }
            }
            // 单语言投影 -> 原文(All)
            (Some(op), None) if op.is_localizable => {
                let op_len = op.view_text.chars().count();
                let suffix_len = op.raw_suffix_end_char - op.raw_suffix_start_char;
                let op_suffix_start = op_len.saturating_sub(suffix_len);
                if old_col <= op.raw_prefix_chars {
                    old_col.min(new_len)
                } else if old_col >= op_suffix_start {
                    (op.raw_suffix_start_char + (old_col - op_suffix_start)).min(new_len)
                } else if let (Some(vr), Some(rr)) =
                    (&op.target_content_view_chars, &op.target_content_raw_chars)
                {
                    if old_col >= vr.start && old_col <= vr.end {
                        (rr.start + (old_col - vr.start)).min(rr.end)
                    } else {
                        op.raw_suffix_start_char.min(new_len)
                    }
                } else {
                    op.raw_suffix_start_char.min(new_len)
                }
            }
            // 语言 A -> 语言 B
            (Some(op), Some(np)) if op.is_localizable && np.is_localizable => {
                let op_len = op.view_text.chars().count();
                let suffix_len = op.raw_suffix_end_char - op.raw_suffix_start_char;
                let op_suffix_start = op_len.saturating_sub(suffix_len);
                let np_suffix_start = new_len.saturating_sub(suffix_len);
                if old_col <= op.raw_prefix_chars {
                    old_col.min(np.raw_prefix_chars)
                } else if old_col >= op_suffix_start {
                    (np_suffix_start + (old_col - op_suffix_start)).min(new_len)
                } else if let (Some(ovr), Some(nvr)) =
                    (&op.target_content_view_chars, &np.target_content_view_chars)
                {
                    let rel = old_col.saturating_sub(ovr.start);
                    (nvr.start + rel).min(nvr.end)
                } else if let Some(nvr) = &np.target_content_view_chars {
                    nvr.end
                } else {
                    old_col.min(new_len)
                }
            }
            _ => old_col.min(new_len),
        }
    }

    fn current_locale_override(&self) -> Option<&'static str> {
        self.current_display_language().map(bcp47_locale_for_lang)
    }

    fn line_plain_options(&self) -> TextRenderOptions<'static> {
        TextRenderOptions {
            parse_rich: false,
            rich_size_clamp: None,
            locale_override: self.current_locale_override(),
        }
    }

    fn is_line_expanded_to_source(
        &self,
        line_idx: usize,
        cur_line_idx: usize,
        sel_range: Option<(usize, usize)>,
    ) -> bool {
        if !self.rich_preview || line_idx == cur_line_idx {
            return true;
        }
        if let Some((ss, se)) = sel_range {
            let line_start = self.view_line_start_char(line_idx);
            let line_end = line_start + self.view_line_char_len(line_idx);
            if se > line_start && ss <= line_end {
                return true;
            }
        }
        false
    }

    fn line_render_options(
        &self,
        line_idx: usize,
        cur_line_idx: usize,
        sel_range: Option<(usize, usize)>,
    ) -> TextRenderOptions<'static> {
        let locale_override = self.current_locale_override();
        let parse_rich = !self.is_line_expanded_to_source(line_idx, cur_line_idx, sel_range);
        TextRenderOptions {
            parse_rich,
            rich_size_clamp: if parse_rich {
                Some(RICH_PREVIEW_SIZE_CLAMP)
            } else {
                None
            },
            locale_override,
        }
    }

    fn edit_projected_single_line(
        &mut self,
        line_idx: usize,
        start_col: usize,
        end_col: usize,
        replacement: &str,
        new_cursor_col_after: usize,
        coalesce: Option<EditCoalesceKind>,
    ) -> bool {
        let Some(target_lang) = self.current_display_language() else {
            return false;
        };
        let Some(proj) = self
            .projected_cache
            .as_ref()
            .and_then(|c| c.lines.get(line_idx))
            .map(|e| e.proj.clone())
        else {
            return false;
        };
        let clean_rep = replacement.replace("\r\n", "\n").replace('\r', "\n");
        let raw_line = self.line_text_no_newline(line_idx);
        let raw_len = raw_line.chars().count();
        let line_raw_start = self.rope.line_to_char(line_idx);
        let has_nl = clean_rep.contains('\n');
        let effective_coalesce = if has_nl { None } else { coalesce };

        // 0. 1:1 直编行（非可本地化行，或视图文本与原始行完全一致、无隐藏语种的纯单语言行）：直接操作 rope，零限制
        if !proj.is_localizable || raw_line == proj.view_text {
            let sc = start_col.min(raw_len);
            let ec = end_col.min(raw_len).max(sc);
            if let Some(k) = effective_coalesce {
                self.push_undo_checkpoint_or_coalesce(k);
            } else {
                self.push_undo_checkpoint();
            }
            if ec > sc {
                self.rope
                    .remove((line_raw_start + sc)..(line_raw_start + ec));
            }
            if !clean_rep.is_empty() {
                self.rope.insert(line_raw_start + sc, &clean_rep);
            }
            self.toolbar_notice = None;
            self.bump_rev();
            self.rebuild_projected_cache();
            let (target_line, target_col) = if has_nl {
                cursor_after_replacement(line_idx, sc, &clean_rep)
            } else {
                (line_idx, new_cursor_col_after)
            };
            self.cursor = self.view_line_col_to_char(target_line, target_col);
            if let Some(k) = effective_coalesce {
                self.record_coalesce(k);
            }
            self.anchor = None;
            self.preferred_col = None;
            self.caret_clock = 0.0;
            self.recompute_find_matches();
            self.need_ensure_cursor_x = true;
            let cur_line = self.view_char_to_line_col(self.cursor).0;
            self.ensure_line_visible(cur_line);
            return true;
        }

        let view_len = proj.view_text.chars().count();
        let sc = start_col.min(view_len);
        let ec = end_col.min(view_len).max(sc);
        let q_open = proj.raw_prefix_chars;
        let suffix_len = proj.raw_suffix_end_char - proj.raw_suffix_start_char;
        let q_close = view_len.saturating_sub(suffix_len + 1);

        // 1. 优先无损局部写回 — 前缀区编辑（引号前、不含引号、且非行内换行）
        if ec <= q_open && !clean_rep.contains('"') && (!has_nl || (sc == 0 && ec == 0)) {
            if let Some(k) = effective_coalesce {
                self.push_undo_checkpoint_or_coalesce(k);
            } else {
                self.push_undo_checkpoint();
            }
            if ec > sc {
                self.rope
                    .remove((line_raw_start + sc)..(line_raw_start + ec));
            }
            if !clean_rep.is_empty() {
                self.rope.insert(line_raw_start + sc, &clean_rep);
            }
            self.toolbar_notice = None;
            self.bump_rev();
            self.rebuild_projected_cache();
            let (target_line, target_col) = if has_nl {
                cursor_after_replacement(line_idx, sc, &clean_rep)
            } else {
                (line_idx, new_cursor_col_after)
            };
            self.cursor = self.view_line_col_to_char(target_line, target_col);
            if let Some(k) = effective_coalesce {
                self.record_coalesce(k);
            }
            self.anchor = None;
            self.preferred_col = None;
            self.caret_clock = 0.0;
            self.recompute_find_matches();
            self.need_ensure_cursor_x = true;
            let cur_line = self.view_char_to_line_col(self.cursor).0;
            self.ensure_line_visible(cur_line);
            return true;
        }

        // 2. 优先无损局部写回 — 后缀区编辑（闭合引号后、不含引号、且非行内换行）
        if sc >= q_close + 1
            && !clean_rep.contains('"')
            && (!has_nl || (sc == view_len && ec == view_len))
        {
            let rel_s = sc - (q_close + 1);
            let rel_e = ec - (q_close + 1);
            let raw_s = line_raw_start + proj.raw_suffix_start_char + rel_s;
            let raw_e = line_raw_start + proj.raw_suffix_start_char + rel_e;
            if let Some(k) = effective_coalesce {
                self.push_undo_checkpoint_or_coalesce(k);
            } else {
                self.push_undo_checkpoint();
            }
            if raw_e > raw_s {
                self.rope.remove(raw_s..raw_e);
            }
            if !clean_rep.is_empty() {
                self.rope.insert(raw_s, &clean_rep);
            }
            self.toolbar_notice = None;
            self.bump_rev();
            self.rebuild_projected_cache();
            let (target_line, target_col) = if has_nl {
                cursor_after_replacement(line_idx, sc, &clean_rep)
            } else {
                (line_idx, new_cursor_col_after)
            };
            self.cursor = self.view_line_col_to_char(target_line, target_col);
            if let Some(k) = effective_coalesce {
                self.record_coalesce(k);
            }
            self.anchor = None;
            self.preferred_col = None;
            self.caret_clock = 0.0;
            self.recompute_find_matches();
            self.need_ensure_cursor_x = true;
            let cur_line = self.view_char_to_line_col(self.cursor).0;
            self.ensure_line_visible(cur_line);
            return true;
        }

        // 3. 优先无损局部写回 — 目标语种译文内部编辑（不含换行与未转义引号，无损保留其他语种）
        if !has_nl {
            if let Some(vr) = proj.target_content_view_chars.clone() {
                if sc >= vr.start && ec <= vr.end {
                    let old_chars: Vec<char> = proj
                        .view_text
                        .chars()
                        .skip(vr.start)
                        .take(vr.end - vr.start)
                        .collect();
                    let rel_s = sc - vr.start;
                    let rel_e = ec - vr.start;
                    let mut new_val = String::new();
                    for ch in &old_chars[..rel_s] {
                        new_val.push(*ch);
                    }
                    new_val.push_str(&clean_rep);
                    for ch in &old_chars[rel_e..] {
                        new_val.push(*ch);
                    }

                    if !contains_unescaped_quote(&new_val) {
                        match replace_line_localized_value(
                            &raw_line,
                            target_lang,
                            self.default_script_language,
                            &new_val,
                        ) {
                            Ok(updated_raw_line) => {
                                if let Some(k) = effective_coalesce {
                                    self.push_undo_checkpoint_or_coalesce(k);
                                } else {
                                    self.push_undo_checkpoint();
                                }
                                self.rope
                                    .remove(line_raw_start..(line_raw_start + raw_len));
                                self.rope.insert(line_raw_start, &updated_raw_line);
                                self.toolbar_notice = None;
                                self.bump_rev();
                                self.rebuild_projected_cache();
                                self.cursor =
                                    self.view_line_col_to_char(line_idx, new_cursor_col_after);
                                if let Some(k) = effective_coalesce {
                                    self.record_coalesce(k);
                                }
                                self.anchor = None;
                                self.preferred_col = None;
                                self.caret_clock = 0.0;
                                self.recompute_find_matches();
                                self.need_ensure_cursor_x = true;
                                self.ensure_line_visible(line_idx);
                                return true;
                            }
                            Err(err_msg) => {
                                self.toolbar_notice = Some(err_msg);
                                return false;
                            }
                        }
                    }
                }
            }
        }

        // 4. 跨边界自由编辑（删改引号、行内回车拆行、插引号、多行粘贴、整行改写等）：
        //    不再拦截，直接以当前可见文本应用编辑写回 rope，并用独立 undo checkpoint 保证 Cmd+Z 一键无损还原！
        let view_chars: Vec<char> = proj.view_text.chars().collect();
        let mut updated_view = String::new();
        for ch in &view_chars[..sc] {
            updated_view.push(*ch);
        }
        updated_view.push_str(&clean_rep);
        for ch in &view_chars[ec..] {
            updated_view.push(*ch);
        }

        self.push_undo_checkpoint();
        if raw_len > 0 {
            self.rope
                .remove(line_raw_start..(line_raw_start + raw_len));
        }
        if !updated_view.is_empty() {
            self.rope.insert(line_raw_start, &updated_view);
        }
        self.toolbar_notice = None;
        self.bump_rev();
        self.rebuild_projected_cache();
        let (target_line, target_col) = if has_nl {
            cursor_after_replacement(line_idx, sc, &clean_rep)
        } else {
            (line_idx, sc + clean_rep.chars().count())
        };
        self.cursor = self.view_line_col_to_char(target_line, target_col);
        self.anchor = None;
        self.preferred_col = None;
        self.caret_clock = 0.0;
        self.recompute_find_matches();
        self.need_ensure_cursor_x = true;
        let cur_line = self.view_char_to_line_col(self.cursor).0;
        self.ensure_line_visible(cur_line);
        true
    }

    fn replace_multiline_projected(
        &mut self,
        start_line: usize,
        start_col: usize,
        end_line: usize,
        end_col: usize,
        replacement: &str,
    ) -> bool {
        let clean_rep = replacement.replace("\r\n", "\n").replace('\r', "\n");
        let start_raw = self.line_text_no_newline(start_line);
        let start_view = self.view_line_text_no_newline(start_line);
        let end_raw = self.line_text_no_newline(end_line);
        let end_view = self.view_line_text_no_newline(end_line);

        let start_view_len = start_view.chars().count();
        let end_view_len = end_view.chars().count();
        let sc = start_col.min(start_view_len);
        let ec = end_col.min(end_view_len);
        let start_plain = start_raw == start_view;
        let end_plain = end_raw == end_view;

        let can_direct_raw = if clean_rep.is_empty() {
            (sc == 0 && (ec == 0 || ec == end_view_len || end_plain))
                || (start_plain && (ec == end_view_len || end_plain))
        } else {
            (start_plain && end_plain) || (sc == 0 && ec == 0 && clean_rep.ends_with('\n'))
        };

        self.push_undo_checkpoint();
        if can_direct_raw {
            let raw_s = self.rope.line_to_char(start_line) + sc;
            let raw_e = if ec == 0 {
                self.rope.line_to_char(end_line)
            } else if ec == end_view_len && !end_plain {
                self.rope.line_to_char(end_line) + end_raw.chars().count()
            } else {
                self.rope.line_to_char(end_line) + ec
            };
            if raw_e > raw_s {
                self.rope.remove(raw_s..raw_e);
            }
            if !clean_rep.is_empty() {
                self.rope.insert(raw_s, &clean_rep);
            }
        } else {
            let prefix_keep: String = start_view.chars().take(sc).collect();
            let suffix_keep: String = end_view.chars().skip(ec).collect();
            let merged = format!("{prefix_keep}{clean_rep}{suffix_keep}");
            let raw_line_s = self.rope.line_to_char(start_line);
            let raw_line_e = self.rope.line_to_char(end_line) + end_raw.chars().count();
            if raw_line_e > raw_line_s {
                self.rope.remove(raw_line_s..raw_line_e);
            }
            if !merged.is_empty() {
                self.rope.insert(raw_line_s, &merged);
            }
        }

        self.toolbar_notice = None;
        self.bump_rev();
        self.rebuild_projected_cache();
        let (target_line, target_col) = cursor_after_replacement(start_line, sc, &clean_rep);
        self.cursor = self.view_line_col_to_char(target_line, target_col);
        self.anchor = None;
        self.preferred_col = None;
        self.caret_clock = 0.0;
        self.recompute_find_matches();
        self.need_ensure_cursor_x = true;
        let cur_line = self.view_char_to_line_col(self.cursor).0;
        self.ensure_line_visible(cur_line);
        true
    }

    fn delete_selection_projected(&mut self) -> bool {
        let Some((sel_s, sel_e)) = self.selection_range() else {
            return true;
        };
        let (start_line, start_col) = self.view_char_to_line_col(sel_s);
        let (end_line, end_col) = self.view_char_to_line_col(sel_e);
        if start_line == end_line {
            return self.edit_projected_single_line(
                start_line, start_col, end_col, "", start_col, None,
            );
        }
        self.replace_multiline_projected(start_line, start_col, end_line, end_col, "")
    }

    fn insert_text_projected(&mut self, clean: &str) {
        if let Some((sel_s, sel_e)) = self.selection_range() {
            let (start_line, start_col) = self.view_char_to_line_col(sel_s);
            let (end_line, end_col) = self.view_char_to_line_col(sel_e);
            if start_line == end_line {
                let new_col = start_col + clean.chars().count();
                self.edit_projected_single_line(
                    start_line, start_col, end_col, clean, new_col, None,
                );
            } else {
                self.replace_multiline_projected(start_line, start_col, end_line, end_col, clean);
            }
            return;
        }
        let (line_idx, col) = self.view_char_to_line_col(self.cursor);
        let new_col = col + clean.chars().count();
        let coalesce = (clean.chars().count() == 1 && !clean.contains('\n'))
            .then_some(EditCoalesceKind::InsertChar);
        self.edit_projected_single_line(line_idx, col, col, clean, new_col, coalesce);
    }

    fn insert_newline_projected(&mut self) {
        if let Some((sel_s, sel_e)) = self.selection_range() {
            let (start_line, start_col) = self.view_char_to_line_col(sel_s);
            let (end_line, end_col) = self.view_char_to_line_col(sel_e);
            let start_view = self.view_line_text_no_newline(start_line);
            let before_chars: String = start_view.chars().take(start_col).collect();
            let mut indent = leading_spaces(&before_chars);
            if before_chars.trim_end().ends_with(':') {
                indent += 4;
            }
            let ins = if start_col == 0 {
                "\n".to_string()
            } else {
                format!("\n{}", " ".repeat(indent))
            };
            if start_line == end_line {
                self.edit_projected_single_line(
                    start_line, start_col, end_col, &ins, start_col, None,
                );
            } else {
                self.replace_multiline_projected(start_line, start_col, end_line, end_col, &ins);
            }
            return;
        }

        let (line_idx, col) = self.view_char_to_line_col(self.cursor);
        let view_line = self.view_line_text_no_newline(line_idx);
        let before_chars: String = view_line.chars().take(col).collect();
        let mut indent = leading_spaces(&before_chars);
        if before_chars.trim_end().ends_with(':') {
            indent += 4;
        }
        let ins = if col == 0 {
            "\n".to_string()
        } else {
            format!("\n{}", " ".repeat(indent))
        };
        self.edit_projected_single_line(line_idx, col, col, &ins, col, None);
    }

    fn backspace_projected(&mut self) {
        if self.selection_range().is_some() {
            if self.delete_selection_projected() {
                self.recompute_find_matches();
            }
            return;
        }
        let (line_idx, col) = self.view_char_to_line_col(self.cursor);
        if col > 0 {
            self.edit_projected_single_line(
                line_idx,
                col - 1,
                col,
                "",
                col - 1,
                Some(EditCoalesceKind::Backspace),
            );
            return;
        }
        if line_idx == 0 {
            return;
        }
        self.merge_with_prev_line_projected(line_idx);
    }

    fn delete_forward_projected(&mut self) {
        if self.selection_range().is_some() {
            if self.delete_selection_projected() {
                self.recompute_find_matches();
            }
            return;
        }
        let (line_idx, col) = self.view_char_to_line_col(self.cursor);
        let view_len = self.view_line_char_len(line_idx);
        if col < view_len {
            self.edit_projected_single_line(
                line_idx,
                col,
                col + 1,
                "",
                col,
                Some(EditCoalesceKind::DeleteForward),
            );
            return;
        }
        if line_idx + 1 >= self.rope.len_lines() {
            return;
        }
        self.merge_with_prev_line_projected(line_idx + 1);
    }

    fn merge_with_prev_line_projected(&mut self, line_idx: usize) {
        let prev_idx = line_idx - 1;
        let prev_raw = self.line_text_no_newline(prev_idx);
        let cur_raw = self.line_text_no_newline(line_idx);
        let prev_view = self.view_line_text_no_newline(prev_idx);
        let cur_view = self.view_line_text_no_newline(line_idx);
        let prev_view_len = prev_view.chars().count();

        let line_start = self.rope.line_to_char(line_idx);
        if line_start == 0 {
            return;
        }

        self.push_undo_checkpoint();
        if prev_raw.is_empty()
            || cur_raw.is_empty()
            || (prev_raw == prev_view && cur_raw == cur_view)
        {
            // 至少有一行为空行，或两行均无隐藏语种：直接删除换行符，完全无损保留另一行多语言标签
            self.rope.remove((line_start - 1)..line_start);
        } else {
            // 两行均非空且含隐藏语种：以当前可见文本拼接写回，并可通过 Cmd+Z 一键无损还原
            let prev_raw_start = self.rope.line_to_char(prev_idx);
            let cur_raw_end = line_start + cur_raw.chars().count();
            let merged = format!("{prev_view}{cur_view}");
            self.rope.remove(prev_raw_start..cur_raw_end);
            if !merged.is_empty() {
                self.rope.insert(prev_raw_start, &merged);
            }
        }

        self.toolbar_notice = None;
        self.bump_rev();
        self.rebuild_projected_cache();
        self.cursor = self.view_line_col_to_char(prev_idx, prev_view_len);
        self.anchor = None;
        self.preferred_col = None;
        self.caret_clock = 0.0;
        self.recompute_find_matches();
        self.need_ensure_cursor_x = true;
        self.ensure_line_visible(prev_idx);
    }

    fn max_scroll_y(&self) -> f32 {
        let content_h = self.line_count() as f32 * LINE_HEIGHT + TEXT_PAD_Y * 2.0;
        let reserve_h = if self.max_scroll_x() > 1.0 {
            HSCROLL_HEIGHT
        } else {
            0.0
        };
        let content_rh = (self.last_rect[3] - TOOLBAR_H).max(0.0);
        let view_h = (content_rh - reserve_h).max(LINE_HEIGHT * 4.0);
        (content_h - view_h).max(0.0)
    }

    pub fn max_scroll_x(&self) -> f32 {
        let view_w = (self.last_rect[2] - GUTTER_WIDTH - TEXT_PAD_X * 2.0 - 12.0).max(40.0);
        (self.content_max_width + 48.0 - view_w).max(0.0)
    }

    fn ensure_max_width_measured(&mut self, text: &mut TextEngine, pixel_scale: [f32; 2]) {
        if self.measured_max_width_rev == self.current_rev {
            return;
        }
        self.measured_max_width_rev = self.current_rev;
        let (cur_line_1, _) = self.cursor_line_col();
        let cur_line_idx = cur_line_1 - 1;
        let sel_range = self.selection_range();

        // O(N) 粗估挑出当前投影下字符加权最长的 8 行再精确测量，万行脚本也只需 <0.1ms
        let total_lines = self.rope.len_lines();
        let mut top: Vec<(usize, usize)> = Vec::with_capacity(9);
        for line_idx in 0..total_lines {
            let line = self.view_line_text_no_newline(line_idx);
            let mut weight = 0usize;
            for ch in line.chars() {
                weight += if (ch as u32) >= 0x80 { 2 } else { 1 };
            }
            if top.len() < 8 || top.last().is_some_and(|&(w, _)| weight > w) {
                top.push((weight, line_idx));
                top.sort_by(|a, b| b.0.cmp(&a.0));
                if top.len() > 8 {
                    top.pop();
                }
            }
        }
        let mut max_w = 0.0f32;
        for (_, idx) in top {
            let s = self.view_line_text_no_newline(idx);
            if !s.is_empty() {
                let opts = self.line_render_options(idx, cur_line_idx, sel_range);
                let w = text.measure_text_width_with_opts(
                    &s,
                    FONT_CODE,
                    CODE_FONT_SIZE,
                    pixel_scale,
                    opts,
                );
                if w > max_w {
                    max_w = w;
                }
            }
        }
        self.content_max_width = max_w;
    }

    fn ensure_line_visible(&mut self, line_idx: usize) {
        let reserve_h = if self.max_scroll_x() > 1.0 {
            HSCROLL_HEIGHT
        } else {
            0.0
        };
        let content_rh = (self.last_rect[3] - TOOLBAR_H).max(0.0);
        let view_h = (content_rh - reserve_h).max(0.0);
        if view_h <= LINE_HEIGHT {
            self.need_ensure_cursor_y = true;
            return;
        }
        let top = line_idx as f32 * LINE_HEIGHT;
        let bot = top + LINE_HEIGHT;
        if top < self.scroll_y {
            self.scroll_y = top.max(0.0);
        } else if bot > self.scroll_y + view_h - TEXT_PAD_Y * 2.0 {
            self.scroll_y = (bot - (view_h - TEXT_PAD_Y * 2.0)).clamp(0.0, self.max_scroll_y());
        }
    }
}

/// 解析 `.rpy` `voice "..."` / `voice '...'` 以及 `.sks` `voice <id>` 语句中的语音路径（忽略注释与 `voice sustain`）。
pub fn extract_voice_path(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("voice")?;
    let first = rest.chars().next()?;
    if !first.is_whitespace() {
        return None;
    }
    let after_ws = rest.trim_start();
    let quote = after_ws.chars().next()?;
    if quote == '"' || quote == '\'' {
        let mut out = String::new();
        let mut escaped = false;
        for ch in after_ws[quote.len_utf8()..].chars() {
            if escaped {
                out.push(ch);
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == quote {
                let trimmed_out = out.trim();
                return if trimmed_out.is_empty() {
                    None
                } else {
                    Some(trimmed_out.to_string())
                };
            }
            out.push(ch);
        }
        return None;
    }
    // SKS 无引号语音标识：`voice ch1_001`（忽略 `voice sustain` 与注释）
    let before_comment = after_ws
        .split("//")
        .next()
        .unwrap_or(after_ws)
        .split('#')
        .next()
        .unwrap_or(after_ws)
        .trim();
    let tok = before_comment.split_whitespace().next()?;
    if tok.is_empty() || tok.eq_ignore_ascii_case("sustain") {
        None
    } else {
        Some(tok.to_string())
    }
}

fn leading_spaces(s: &str) -> usize {
    s.chars().take_while(|&c| c == ' ').count()
}

fn contains_unescaped_quote(s: &str) -> bool {
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'"' {
            let mut backslashes = 0usize;
            let mut cur = idx;
            while cur > 0 && bytes[cur - 1] == b'\\' {
                backslashes += 1;
                cur -= 1;
            }
            if backslashes % 2 == 0 {
                return true;
            }
        }
    }
    false
}

fn cursor_after_replacement(line_idx: usize, start_col: usize, replacement: &str) -> (usize, usize) {
    if let Some(last_nl) = replacement.rfind('\n') {
        let nl_count = replacement.bytes().filter(|&b| b == b'\n').count();
        let tail_cols = replacement[last_nl + 1..].chars().count();
        (line_idx + nl_count, tail_cols)
    } else {
        (line_idx, start_col + replacement.chars().count())
    }
}

fn char_word_class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_ascii_alphanumeric() || c == '_' {
        1
    } else if c as u32 >= 0x4E00 {
        2
    } else {
        3
    }
}

fn measure_prefix(
    line: &str,
    char_count: usize,
    text: &mut TextEngine,
    pixel_scale: [f32; 2],
    opts: TextRenderOptions<'_>,
) -> f32 {
    if char_count == 0 {
        return 0.0;
    }
    let byte_end = line
        .char_indices()
        .nth(char_count)
        .map(|(b, _)| b)
        .unwrap_or(line.len());
    text.measure_text_width_with_opts(&line[..byte_end], FONT_CODE, CODE_FONT_SIZE, pixel_scale, opts)
}

fn point_in_rect(x: f32, y: f32, r: [f32; 4]) -> bool {
    r[2] > 0.0 && r[3] > 0.0 && x >= r[0] && x <= r[0] + r[2] && y >= r[1] && y <= r[1] + r[3]
}

fn push_quad(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    color: [f32; 4],
    border_color: [f32; 4],
    border_width: f32,
    radius: f32,
) {
    cmds.push(UiDrawCommand::Quad {
        rect,
        uv: [0.0, 0.0, 1.0, 1.0],
        color,
        border_color,
        border_width,
        radius,
        texture: Option::<TextureKey>::None,
    });
}

#[allow(clippy::too_many_arguments)]
fn push_text(
    cmds: &mut Vec<UiDrawCommand>,
    text: &mut TextEngine,
    content: &str,
    rect: [f32; 4],
    font_family: &str,
    font_size: f32,
    font_weight: u16,
    align: &str,
    color: [f32; 4],
    pixel_scale: [f32; 2],
) {
    push_text_with_opts(
        cmds,
        text,
        content,
        rect,
        font_family,
        font_size,
        font_weight,
        align,
        color,
        pixel_scale,
        TextRenderOptions::plain(),
    );
}

#[allow(clippy::too_many_arguments)]
fn push_text_with_opts(
    cmds: &mut Vec<UiDrawCommand>,
    text: &mut TextEngine,
    content: &str,
    rect: [f32; 4],
    font_family: &str,
    font_size: f32,
    font_weight: u16,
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
        font_family,
        font_size,
        font_weight,
        LINE_HEIGHT,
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

fn leading_whitespace_str(line: &str) -> &str {
    let trimmed_start = line.len() - line.trim_start().len();
    &line[..trimmed_start]
}

fn is_escaped_quote_at(s: &str, byte_idx: usize) -> bool {
    let bytes = s.as_bytes();
    let mut backslashes = 0usize;
    let mut cur = byte_idx;
    while cur > 0 && bytes[cur - 1] == b'\\' {
        backslashes += 1;
        cur -= 1;
    }
    backslashes % 2 == 1
}

/// 分离 SKS 行的代码部分与行尾 `//` 注释（含注释前空白），忽略引号内的 `//`。
fn split_sks_inline_comment(line: &str) -> (&str, &str) {
    let bytes = line.as_bytes();
    let mut in_quotes = false;
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'"' && !is_escaped_quote_at(line, i) {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }
        if !in_quotes && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            let code_end = line[..i].trim_end().len();
            return (&line[..code_end], &line[code_end..]);
        }
        i += 1;
    }
    let trimmed_len = line.trim_end().len();
    (&line[..trimmed_len], &line[trimmed_len..])
}

fn find_primary_quote_span(code: &str) -> Option<(usize, usize)> {
    let bytes = code.as_bytes();
    let mut first_q = None;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'"' && !is_escaped_quote_at(code, idx) {
            if let Some(start) = first_q {
                return Some((start, idx));
            }
            first_q = Some(idx);
        }
    }
    None
}

fn is_sks_command_keyword(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "label"
            | "jump"
            | "call"
            | "return"
            | "menu"
            | "endmenu"
            | "scene"
            | "movie"
            | "anime"
            | "canvas"
            | "show"
            | "cg"
            | "hide"
            | "nvl"
            | "endnvl"
            | "nvln"
            | "endnvln"
            | "nvlm"
            | "endnvlm"
            | "fx"
            | "play"
            | "stop"
            | "voice"
            | "bool"
            | "api"
            | "achievement"
            | "pause"
            | "shake"
            | "__saki_source"
            | "__saki_source_end"
    )
}

fn is_inside_sks_menu(lines: &[String], line_idx: usize) -> bool {
    let mut i = line_idx;
    while i > 0 {
        i -= 1;
        let trimmed = lines[i].trim_start();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
            continue;
        }
        let first = trimmed
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if first == "menu" {
            return true;
        }
        if matches!(first.as_str(), "endmenu" | "label") {
            return false;
        }
    }
    false
}

fn is_sks_dialogue_line(lines: &[String], line_idx: usize) -> bool {
    let Some(line) = lines.get(line_idx) else {
        return false;
    };
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
        return false;
    }
    let (code, _) = split_sks_inline_comment(line);
    let Some((first_q, _)) = find_primary_quote_span(code) else {
        return false;
    };
    let before = code[..first_q].trim();
    if let Some(first_tok) = before.split_whitespace().next() {
        if is_sks_command_keyword(first_tok) {
            return false;
        }
    }
    !is_inside_sks_menu(lines, line_idx)
}

fn is_sks_label_line(line: &str) -> bool {
    line.trim_start()
        .split_whitespace()
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("label"))
}

fn is_sks_flow_boundary_line(line: &str, include_scene: bool) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
        return false;
    }
    let first = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        first.as_str(),
        "label" | "jump" | "call" | "menu" | "endmenu" | "return"
    ) {
        return true;
    }
    include_scene && matches!(first.as_str(), "scene" | "movie")
}

fn is_sks_command_block_boundary(lines: &[String], idx: usize, stop_at_scene: bool) -> bool {
    is_sks_dialogue_line(lines, idx) || is_sks_flow_boundary_line(&lines[idx], stop_at_scene)
}

/// 寻找最近的对话行（优先当前行，其次按距离向下/向上查找，同距离优先向下）。
fn find_dialogue_anchor_nearest(lines: &[String], cur_line_idx: usize) -> Option<usize> {
    if lines.is_empty() {
        return None;
    }
    let cur = cur_line_idx.min(lines.len() - 1);
    if is_sks_dialogue_line(lines, cur) {
        return Some(cur);
    }
    let max_dist = cur.max(lines.len().saturating_sub(1).saturating_sub(cur));
    for dist in 1..=max_dist {
        if let Some(down) = cur.checked_add(dist).filter(|&i| i < lines.len()) {
            if is_sks_dialogue_line(lines, down) {
                return Some(down);
            }
        }
        if let Some(up) = cur.checked_sub(dist) {
            if is_sks_dialogue_line(lines, up) {
                return Some(up);
            }
        }
    }
    None
}

/// 为舞台指令（背景/音乐/Canvas/立绘）确定锚定行：
/// - 当前行是对话行 -> 直接返回 `(cur, true)`；
/// - 否则在当前流程块内向下寻找即将执行的对话行 -> 若找到返回 `(dialogue_idx, true)`；
/// - 若当前块内下方无对话行 -> 返回 `(cur, false)`。
fn find_stage_edit_anchor(lines: &[String], cur_line_idx: usize) -> (usize, bool) {
    if lines.is_empty() {
        return (0, false);
    }
    let cur = cur_line_idx.min(lines.len() - 1);
    if is_sks_dialogue_line(lines, cur) {
        return (cur, true);
    }
    for idx in (cur + 1)..lines.len() {
        if is_sks_dialogue_line(lines, idx) {
            return (idx, true);
        }
        if is_sks_flow_boundary_line(&lines[idx], false) {
            break;
        }
    }
    (cur, false)
}

fn scan_upward_in_command_block<F: Fn(&str) -> bool>(
    lines: &[String],
    start_idx: usize,
    stop_at_scene: bool,
    matcher: F,
) -> Option<usize> {
    if lines.is_empty() {
        return None;
    }
    let mut idx = start_idx.min(lines.len() - 1);
    loop {
        if is_sks_command_block_boundary(lines, idx, stop_at_scene) {
            break;
        }
        if matcher(&lines[idx]) {
            return Some(idx);
        }
        if idx == 0 {
            break;
        }
        idx -= 1;
    }
    None
}

fn sks_dialogue_speaker(line: &str) -> Option<&str> {
    let (code, _) = split_sks_inline_comment(line);
    let (first_q, _) = find_primary_quote_span(code)?;
    let before = code[..first_q].trim();
    before.split_whitespace().next()
}

fn matches_char_id_or_alias(token: &str, char_id: &str, aliases: &[String]) -> bool {
    token.eq_ignore_ascii_case(char_id) || aliases.iter().any(|a| token.eq_ignore_ascii_case(a))
}

fn rewrite_sks_dialogue_speaker(line: &str, char_id: Option<&str>) -> Option<String> {
    let (code, _) = split_sks_inline_comment(line);
    let (first_q, _) = find_primary_quote_span(code)?;
    let indent = leading_whitespace_str(line);
    let quoted_and_after = &line[first_q..];
    let raw_prefix = &line[indent.len()..first_q];

    match char_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(new_id) => {
            if raw_prefix.trim().is_empty() {
                Some(format!("{indent}{new_id} {quoted_and_after}"))
            } else {
                let first_tok_len = raw_prefix
                    .find(|c: char| c.is_whitespace())
                    .unwrap_or(raw_prefix.len());
                let rest_prefix = &raw_prefix[first_tok_len..];
                Some(format!("{indent}{new_id}{rest_prefix}{quoted_and_after}"))
            }
        }
        None => Some(format!("{indent}{quoted_and_after}")),
    }
}

fn is_sks_pose_token(token: &str) -> bool {
    let t = token.trim();
    !t.is_empty() && t.to_ascii_lowercase().contains("pose")
}

fn is_sks_char_modifier_kw(token: &str) -> bool {
    matches!(token.to_ascii_lowercase().as_str(), "at" | "an" | "repeat")
}

fn merge_sks_pose_and_expr_attrs(
    existing_attrs: &[&str],
    pose: Option<&str>,
    expr_layer1: Option<&str>,
    clear_layer1: bool,
    expr_layer2: Option<&str>,
    clear_layer2: bool,
) -> Vec<String> {
    let mod_start = existing_attrs
        .iter()
        .position(|t| is_sks_char_modifier_kw(t))
        .unwrap_or(existing_attrs.len());
    let pre_mod = &existing_attrs[..mod_start];
    let mod_tokens = &existing_attrs[mod_start..];

    let req_pose = pose.map(str::trim).filter(|s| !s.is_empty());
    let req_l1 = expr_layer1.map(str::trim).filter(|s| !s.is_empty());
    let req_l2 = expr_layer2.map(str::trim).filter(|s| !s.is_empty());
    let overrides_expr = req_l1.is_some() || clear_layer1 || req_l2.is_some() || clear_layer2;

    let mut existing_pose: Option<String> = None;
    let mut existing_l1: Option<String> = None;
    let mut existing_l2: Option<String> = None;
    let mut existing_clear_l2 = false;
    let mut extra_tokens: Vec<String> = Vec::new();

    for &tok in pre_mod {
        let t = tok.trim();
        if t.is_empty() {
            continue;
        }
        if t.to_ascii_lowercase().starts_with("api") {
            extra_tokens.push(t.to_string());
        } else if t.starts_with('[') && t.ends_with(']') {
            if !overrides_expr {
                extra_tokens.push(t.to_string());
            }
        } else if let Some(p) = t.strip_prefix("pose:") {
            if !p.is_empty() {
                existing_pose = Some(p.to_string());
            }
        } else if let Some(e) = t.strip_prefix("expression:") {
            if !e.is_empty() {
                let clean = e.trim_start_matches('-');
                if existing_l1.is_none() {
                    existing_l1 = Some(clean.to_string());
                } else if existing_l2.is_none() {
                    existing_l2 = Some(clean.to_string());
                }
            }
        } else if is_sks_pose_token(t) {
            existing_pose = Some(t.to_string());
        } else if t.starts_with("--") {
            let stripped = t.trim_start_matches('-');
            if stripped.is_empty()
                || matches!(
                    stripped.to_ascii_lowercase().as_str(),
                    "none" | "clear" | "remove" | "off"
                )
            {
                existing_l2 = None;
                existing_clear_l2 = true;
            } else {
                existing_l2 = Some(stripped.to_string());
                existing_clear_l2 = false;
            }
        } else {
            let stripped = t.trim_start_matches('-');
            if !stripped.is_empty() {
                if existing_l1.is_none() {
                    existing_l1 = Some(stripped.to_string());
                } else if existing_l2.is_none() {
                    existing_l2 = Some(stripped.to_string());
                }
            }
        }
    }

    let final_pose = req_pose.map(str::to_string).or(existing_pose);
    let final_l1 = if clear_layer1 {
        req_l1
            .map(|s| s.trim_start_matches('-').to_string())
            .filter(|s| !s.is_empty())
    } else {
        req_l1
            .map(|s| s.trim_start_matches('-').to_string())
            .filter(|s| !s.is_empty())
            .or(existing_l1)
    };
    let (final_l2, emit_clear_l2) = if clear_layer2 {
        (None, true)
    } else if let Some(e2) = req_l2 {
        let stripped = e2.trim_start_matches('-');
        if stripped.is_empty()
            || matches!(
                stripped.to_ascii_lowercase().as_str(),
                "none" | "clear" | "remove" | "off"
            )
        {
            (None, true)
        } else {
            (Some(stripped.to_string()), false)
        }
    } else {
        (existing_l2, existing_clear_l2)
    };

    let mut out = Vec::new();
    if let Some(p) = final_pose {
        out.push(p);
    }
    if let Some(e1) = final_l1 {
        out.push(e1);
    }
    if let Some(e2) = final_l2 {
        out.push(format!("--{e2}"));
    } else if emit_clear_l2 {
        out.push("--none".to_string());
    }
    out.extend(extra_tokens);
    out.extend(mod_tokens.iter().map(|s| (*s).to_string()));
    out
}

fn rewrite_sks_dialogue_expression(
    line: &str,
    pose: Option<&str>,
    expr_layer1: Option<&str>,
    clear_layer1: bool,
    expr_layer2: Option<&str>,
    clear_layer2: bool,
) -> Option<String> {
    let (code, _) = split_sks_inline_comment(line);
    let (first_q, _) = find_primary_quote_span(code)?;
    let indent = leading_whitespace_str(line);
    let quoted_and_after = &line[first_q..];
    let before = code[..first_q].trim();
    let tokens: Vec<&str> = before.split_whitespace().collect();
    let speaker = *tokens.first()?;
    let merged = merge_sks_pose_and_expr_attrs(
        &tokens[1..],
        pose,
        expr_layer1,
        clear_layer1,
        expr_layer2,
        clear_layer2,
    );
    if merged.is_empty() {
        Some(format!("{indent}{speaker} {quoted_and_after}"))
    } else {
        Some(format!(
            "{indent}{speaker} {} {quoted_and_after}",
            merged.join(" ")
        ))
    }
}

/// 在 SKS 对白/旁白行尾安全追加、替换或清除指定标签组内的标签，保留多语言文本、`if` 条件、非冲突标签及行尾 `//` 注释。
fn rewrite_sks_dialogue_trailing_tag(
    line: &str,
    new_tag: Option<&str>,
    managed_tags: &[String],
    preserve_dense_fast_prefix: bool,
    midline_switch_tags: &[String],
) -> Option<String> {
    let (code, comment) = split_sks_inline_comment(line);
    let (_, close_q) = find_primary_quote_span(code)?;
    let before_and_quote = &code[..=close_q];
    let after_quote = code[close_q + 1..].trim();

    let clean_new = new_tag.map(str::trim).filter(|s| !s.is_empty());
    let is_managed = |tok: &str| {
        managed_tags
            .iter()
            .any(|m| !m.trim().is_empty() && m.trim().eq_ignore_ascii_case(tok.trim()))
    };
    let is_midline = |tok: &str| {
        midline_switch_tags
            .iter()
            .any(|m| !m.trim().is_empty() && m.trim().eq_ignore_ascii_case(tok.trim()))
    };

    let all_after: Vec<&str> = after_quote.split_whitespace().collect();
    // 保护行尾 `if ...` 条件子句，仅在条件子句之前操作标签
    let cond_idx = all_after
        .iter()
        .position(|t| t.eq_ignore_ascii_case("if"))
        .unwrap_or(all_after.len());
    let mut tag_tokens: Vec<String> = all_after[..cond_idx]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let cond_tokens = &all_after[cond_idx..];

    let mut replaced = false;
    let mut i = 0usize;
    while i < tag_tokens.len() {
        let tok = tag_tokens[i].clone();
        let lower = tok.to_ascii_lowercase();
        if preserve_dense_fast_prefix {
            if let Some(rest) = lower.strip_prefix("dense_fast_") {
                if is_managed(rest) {
                    if let Some(nt) = clean_new {
                        let nt_lower = nt.to_ascii_lowercase();
                        if nt_lower.starts_with("dense_fast") {
                            tag_tokens[i] = nt.to_string();
                        } else if is_midline(nt) {
                            tag_tokens[i] = "dense_fast".to_string();
                            tag_tokens.insert(i + 1, nt.to_string());
                            i += 1;
                        } else {
                            tag_tokens[i] = format!("dense_fast_{nt}");
                        }
                    } else {
                        tag_tokens[i] = "dense_fast".to_string();
                    }
                    replaced = true;
                    i += 1;
                    continue;
                }
            }
        }
        if is_managed(&tok) {
            if let Some(nt) = clean_new {
                if !replaced {
                    tag_tokens[i] = nt.to_string();
                    replaced = true;
                    i += 1;
                } else {
                    tag_tokens.remove(i);
                }
            } else {
                tag_tokens.remove(i);
            }
            continue;
        }
        i += 1;
    }

    if !replaced {
        if let Some(nt) = clean_new {
            tag_tokens.push(nt.to_string());
        }
    }

    let mut tail: Vec<String> = tag_tokens;
    tail.extend(cond_tokens.iter().map(|s| (*s).to_string()));
    if tail.is_empty() {
        Some(format!("{before_and_quote}{comment}"))
    } else {
        Some(format!("{before_and_quote} {}{comment}", tail.join(" ")))
    }
}

fn sks_show_target_char(line: &str) -> Option<&str> {
    let (code, _) = split_sks_inline_comment(line);
    let mut parts = code.trim_start().split_whitespace();
    let kw = parts.next()?;
    if !kw.eq_ignore_ascii_case("show") {
        return None;
    }
    let char_tok = parts.next()?;
    if char_tok.eq_ignore_ascii_case("layer") {
        return None;
    }
    Some(char_tok)
}

fn rewrite_sks_show_expression(
    line: &str,
    pose: Option<&str>,
    expr_layer1: Option<&str>,
    clear_layer1: bool,
    expr_layer2: Option<&str>,
    clear_layer2: bool,
) -> Option<String> {
    let indent = leading_whitespace_str(line);
    let (code, comment) = split_sks_inline_comment(line);
    let tokens: Vec<&str> = code.trim_start().split_whitespace().collect();
    if tokens.len() < 2 || !tokens[0].eq_ignore_ascii_case("show") {
        return None;
    }
    let char_tok = tokens[1];
    let merged = merge_sks_pose_and_expr_attrs(
        &tokens[2..],
        pose,
        expr_layer1,
        clear_layer1,
        expr_layer2,
        clear_layer2,
    );
    if merged.is_empty() {
        Some(format!("{indent}show {char_tok}{comment}"))
    } else {
        Some(format!("{indent}show {char_tok} {}{comment}", merged.join(" ")))
    }
}

fn build_sks_new_show_line(
    indent: &str,
    char_id: &str,
    pose: Option<&str>,
    expr_layer1: Option<&str>,
    clear_layer1: bool,
    expr_layer2: Option<&str>,
    clear_layer2: bool,
    default_pos: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    parts.push("show".to_string());
    parts.push(char_id.to_string());
    let attrs = merge_sks_pose_and_expr_attrs(
        &[],
        pose,
        expr_layer1,
        clear_layer1,
        expr_layer2,
        clear_layer2,
    );
    parts.extend(attrs);
    if let Some(pos) = default_pos.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push("at".to_string());
        parts.push(pos.to_string());
    }
    format!("{indent}{}", parts.join(" "))
}

enum PlannedSksStudioEdit {
    ReplaceLine {
        line_idx: usize,
        new_text: String,
        anchor_after: usize,
    },
    InsertBeforeLine {
        line_idx: usize,
        new_line: String,
        anchor_after: usize,
    },
    InsertAfterLine {
        line_idx: usize,
        new_line: String,
        anchor_after: usize,
    },
}

fn plan_sks_char_modifier_edit<F, G>(
    raw_lines: &[String],
    cur_line_idx: usize,
    char_id: Option<&str>,
    aliases: &[String],
    explicit_char: bool,
    rewrite_line: F,
    build_fallback_show: G,
) -> Option<PlannedSksStudioEdit>
where
    F: Fn(&str) -> Option<String>,
    G: Fn(&str, &str) -> String,
{
    if raw_lines.is_empty() {
        return None;
    }
    let cur = cur_line_idx.min(raw_lines.len() - 1);

    // 1. 当前光标就在一条 `show <tag>` 行上，且匹配目标角色（或未显式锁定其他角色）-> 原地改写该行
    if let Some(show_char) = sks_show_target_char(&raw_lines[cur]) {
        let matched = !explicit_char
            || char_id.is_none_or(|cid| matches_char_id_or_alias(show_char, cid, aliases));
        if matched {
            let new_text = rewrite_line(&raw_lines[cur])?;
            if new_text == raw_lines[cur] {
                return None;
            }
            return Some(PlannedSksStudioEdit::ReplaceLine {
                line_idx: cur,
                new_text,
                anchor_after: cur,
            });
        }
    }

    // 2. 锚定当前演出块的目标对话行；若为说话人对话行且匹配（或未显式锁定其他非说话人），直接挂载到说话人差分后面
    let (anchor, is_dialogue_anchor) = find_stage_edit_anchor(raw_lines, cur);
    if is_dialogue_anchor {
        if let Some(speaker) = sks_dialogue_speaker(&raw_lines[anchor])
            .filter(|s| !is_sks_non_speaker_keyword(s))
        {
            let matched = !explicit_char
                || char_id.is_none_or(|cid| matches_char_id_or_alias(speaker, cid, aliases));
            if matched {
                let new_text = rewrite_line(&raw_lines[anchor])?;
                if new_text == raw_lines[anchor] {
                    return None;
                }
                return Some(PlannedSksStudioEdit::ReplaceLine {
                    line_idx: anchor,
                    new_text,
                    anchor_after: anchor,
                });
            }
        }
    }

    // 3. 向上扫描同演出命令块内已有的 `show` 行并原地改写（优先匹配目标角色，未显式锁定角色时回退匹配最近的 `show`）
    let scan_start = if is_dialogue_anchor {
        anchor.checked_sub(1)
    } else {
        Some(anchor)
    };
    let found_show = scan_start.and_then(|start| {
        if let Some(cid) = char_id {
            scan_upward_in_command_block(raw_lines, start, true, |line| {
                sks_show_target_char(line)
                    .is_some_and(|c| matches_char_id_or_alias(c, cid, aliases))
            })
            .or_else(|| {
                if !explicit_char {
                    scan_upward_in_command_block(raw_lines, start, true, |line| {
                        sks_show_target_char(line).is_some()
                    })
                } else {
                    None
                }
            })
        } else {
            scan_upward_in_command_block(raw_lines, start, true, |line| {
                sks_show_target_char(line).is_some()
            })
        }
    });
    if let Some(found_idx) = found_show {
        let new_text = rewrite_line(&raw_lines[found_idx])?;
        if new_text == raw_lines[found_idx] {
            return None;
        }
        return Some(PlannedSksStudioEdit::ReplaceLine {
            line_idx: found_idx,
            new_text,
            anchor_after: anchor,
        });
    }

    // 4. 仅当同演出块内既没有可挂载的说话人对话行，也没有对应的 `show` 行时，才前置插入新 `show`
    let cid = char_id?;
    let indent = leading_whitespace_str(&raw_lines[anchor]);
    let new_show = build_fallback_show(indent, cid);
    if !is_dialogue_anchor && raw_lines[anchor].trim().is_empty() {
        Some(PlannedSksStudioEdit::ReplaceLine {
            line_idx: anchor,
            new_text: new_show,
            anchor_after: anchor,
        })
    } else if !is_dialogue_anchor && is_sks_label_line(&raw_lines[anchor]) {
        Some(PlannedSksStudioEdit::InsertAfterLine {
            line_idx: anchor,
            new_line: new_show,
            anchor_after: anchor + 1,
        })
    } else {
        Some(PlannedSksStudioEdit::InsertBeforeLine {
            line_idx: anchor,
            new_line: new_show,
            anchor_after: anchor + 1,
        })
    }
}

fn is_sks_pose_stop_kw(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "an" | "with" | "repeat" | "timer" | "fx"
    )
}

fn is_sks_anim_stop_kw(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "repeat" | "with" | "timer" | "fx"
    )
}

fn is_sks_non_speaker_keyword(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "show"
            | "hide"
            | "scene"
            | "movie"
            | "play"
            | "stop"
            | "label"
            | "jump"
            | "call"
            | "return"
            | "menu"
            | "endmenu"
            | "if"
            | "elif"
            | "else"
            | "set"
            | "api"
            | "canvas"
            | "cg"
            | "fx"
    )
}

fn splice_sks_at_pose(tokens: &[&str], pose_id: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(tokens.len() + 2);
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].eq_ignore_ascii_case("at") {
            i += 1;
            if i < tokens.len() && !is_sks_pose_stop_kw(tokens[i]) {
                i += 1;
            }
            continue;
        }
        out.push(tokens[i].to_string());
        i += 1;
    }
    let insert_idx = out
        .iter()
        .position(|t| is_sks_pose_stop_kw(t))
        .unwrap_or(out.len());
    out.insert(insert_idx, pose_id.to_string());
    out.insert(insert_idx, "at".to_string());
    out
}

fn splice_sks_an_anim(tokens: &[&str], anim_name: &str) -> Vec<String> {
    let mut out: Vec<String> = tokens.iter().map(|s| (*s).to_string()).collect();
    if let Some(an_idx) = out.iter().position(|t| t.eq_ignore_ascii_case("an")) {
        if an_idx + 1 < out.len()
            && !is_sks_anim_stop_kw(&out[an_idx + 1])
            && !out[an_idx + 1].eq_ignore_ascii_case("at")
        {
            out[an_idx + 1] = anim_name.to_string();
        } else {
            out.insert(an_idx + 1, anim_name.to_string());
        }
    } else {
        let insert_idx = out
            .iter()
            .position(|t| is_sks_anim_stop_kw(t))
            .unwrap_or(out.len());
        out.insert(insert_idx, anim_name.to_string());
        out.insert(insert_idx, "an".to_string());
    }
    out
}

fn build_sks_new_pose_show_line(indent: &str, char_id: &str, attrs: &[String], pose_id: &str) -> String {
    let mut parts = vec!["show".to_string(), char_id.to_string()];
    for a in attrs {
        let t = a.trim();
        if !t.is_empty() {
            parts.push(t.to_string());
        }
    }
    parts.push("at".to_string());
    parts.push(pose_id.to_string());
    format!("{indent}{}", parts.join(" "))
}

fn build_sks_new_anim_show_line(
    indent: &str,
    char_id: &str,
    attrs: &[String],
    default_pos: Option<&str>,
    anim_name: &str,
) -> String {
    let mut parts = vec!["show".to_string(), char_id.to_string()];
    for a in attrs {
        let t = a.trim();
        if !t.is_empty() {
            parts.push(t.to_string());
        }
    }
    if let Some(pos) = default_pos.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push("at".to_string());
        parts.push(pos.to_string());
    }
    parts.push("an".to_string());
    parts.push(anim_name.to_string());
    format!("{indent}{}", parts.join(" "))
}

/// 原地改写 SKS `show <tag> ...` 或 `<tag> ... "..."` 对白行的 `at <pose_id>`；
/// 非角色/show 行返回 `None`。
fn rewrite_sks_line_pose(line: &str, pose_id: &str) -> Option<String> {
    let pid = pose_id.trim();
    if pid.is_empty() {
        return None;
    }
    let indent = leading_whitespace_str(line);
    let (code, comment) = split_sks_inline_comment(line);

    if sks_show_target_char(line).is_some() {
        let tokens: Vec<&str> = code.trim_start().split_whitespace().collect();
        if tokens.len() < 2 {
            return None;
        }
        let mut rebuilt = Vec::with_capacity(tokens.len() + 2);
        rebuilt.push(tokens[0].to_string());
        rebuilt.push(tokens[1].to_string());
        rebuilt.extend(splice_sks_at_pose(&tokens[2..], pid));
        return Some(format!("{indent}{}{comment}", rebuilt.join(" ")));
    }

    if let Some((first_q, _)) = find_primary_quote_span(code) {
        let before = code[..first_q].trim();
        let tokens: Vec<&str> = before.split_whitespace().collect();
        let speaker = *tokens.first()?;
        if is_sks_non_speaker_keyword(speaker) {
            return None;
        }
        let quoted_and_after = &line[first_q..];
        let mut rebuilt = Vec::with_capacity(tokens.len() + 2);
        rebuilt.push(speaker.to_string());
        rebuilt.extend(splice_sks_at_pose(&tokens[1..], pid));
        return Some(format!("{indent}{} {quoted_and_after}", rebuilt.join(" ")));
    }

    None
}

/// 原地改写 SKS `show <tag> ...` 或 `<tag> ... "..."` 对白行的 `an <anim_name>`；
/// 插在说话人差分及 `at <pose>` 之后、`repeat`/`with` 之前；非角色/show 行返回 `None`。
fn rewrite_sks_line_animation(line: &str, anim_name: &str) -> Option<String> {
    let anim = anim_name.trim();
    if anim.is_empty() {
        return None;
    }
    let indent = leading_whitespace_str(line);
    let (code, comment) = split_sks_inline_comment(line);

    if sks_show_target_char(line).is_some() {
        let tokens: Vec<&str> = code.trim_start().split_whitespace().collect();
        if tokens.len() < 2 {
            return None;
        }
        let mut rebuilt = Vec::with_capacity(tokens.len() + 2);
        rebuilt.push(tokens[0].to_string());
        rebuilt.push(tokens[1].to_string());
        rebuilt.extend(splice_sks_an_anim(&tokens[2..], anim));
        return Some(format!("{indent}{}{comment}", rebuilt.join(" ")));
    }

    if let Some((first_q, _)) = find_primary_quote_span(code) {
        let before = code[..first_q].trim();
        let tokens: Vec<&str> = before.split_whitespace().collect();
        let speaker = *tokens.first()?;
        if is_sks_non_speaker_keyword(speaker) {
            return None;
        }
        let quoted_and_after = &line[first_q..];
        let mut rebuilt = Vec::with_capacity(tokens.len() + 2);
        rebuilt.push(speaker.to_string());
        rebuilt.extend(splice_sks_an_anim(&tokens[1..], anim));
        return Some(format!("{indent}{} {quoted_and_after}", rebuilt.join(" ")));
    }

    None
}

fn is_video_asset_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".mp4")
        || lower.ends_with(".webm")
        || lower.ends_with(".mov")
        || lower.ends_with(".mkv")
        || lower.ends_with(".avi")
}

fn is_sks_cg_line(line: &str) -> bool {
    let (code, _) = split_sks_inline_comment(line);
    code.trim_start()
        .split_whitespace()
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("cg"))
}

fn is_sks_cg_modifier_kw(tok: &str) -> bool {
    matches!(
        tok.to_ascii_lowercase().as_str(),
        "at" | "with" | "timer" | "an" | "repeat" | "fx"
    )
}

fn rewrite_sks_cg_line(line: &str, cg_spec: &str) -> String {
    let indent = leading_whitespace_str(line);
    let (code, comment) = split_sks_inline_comment(line);
    let tokens: Vec<&str> = code.trim_start().split_whitespace().collect();
    let mut trailing_start = tokens.len();
    let mut in_bracket = false;
    for (offset, &tok) in tokens.iter().enumerate().skip(1) {
        if tok.contains('[') {
            in_bracket = true;
        }
        if !in_bracket && is_sks_cg_modifier_kw(tok) {
            trailing_start = offset;
            break;
        }
        if tok.contains(']') {
            in_bracket = false;
        }
    }
    if trailing_start < tokens.len() {
        format!(
            "{indent}cg {cg_spec} {}{comment}",
            tokens[trailing_start..].join(" ")
        )
    } else {
        format!("{indent}cg {cg_spec}{comment}")
    }
}

fn is_sks_scene_or_movie_line(line: &str) -> bool {
    let (code, _) = split_sks_inline_comment(line);
    code.trim_start()
        .split_whitespace()
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("scene") || w.eq_ignore_ascii_case("movie"))
}

fn is_sks_scene_modifier_kw(tok: &str) -> bool {
    matches!(
        tok.to_ascii_lowercase().as_str(),
        "with" | "timer" | "an" | "repeat" | "fx"
    )
}

fn rewrite_sks_scene_or_movie_line(line: &str, bg_name: &str) -> String {
    let indent = leading_whitespace_str(line);
    let (code, comment) = split_sks_inline_comment(line);
    let tokens: Vec<&str> = code.trim_start().split_whitespace().collect();
    let cmd = if is_video_asset_name(bg_name) {
        "movie"
    } else {
        "scene"
    };
    let mut trailing_start = tokens.len();
    let mut in_bracket = false;
    for (offset, &tok) in tokens.iter().enumerate().skip(1) {
        if tok.contains('[') {
            in_bracket = true;
        }
        if !in_bracket && is_sks_scene_modifier_kw(tok) {
            trailing_start = offset;
            break;
        }
        if tok.contains(']') {
            in_bracket = false;
        }
    }
    if trailing_start < tokens.len() {
        format!(
            "{indent}{cmd} {bg_name} {}{comment}",
            tokens[trailing_start..].join(" ")
        )
    } else {
        format!("{indent}{cmd} {bg_name}{comment}")
    }
}

fn is_sks_music_line(line: &str) -> bool {
    let (code, _) = split_sks_inline_comment(line);
    let mut parts = code.trim_start().split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    let Some(second) = parts.next() else {
        return false;
    };
    (first.eq_ignore_ascii_case("play") || first.eq_ignore_ascii_case("stop"))
        && second.eq_ignore_ascii_case("music")
}

fn is_sks_sound_line(line: &str) -> bool {
    let (code, _) = split_sks_inline_comment(line);
    let mut parts = code.trim_start().split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    let Some(second) = parts.next() else {
        return false;
    };
    (first.eq_ignore_ascii_case("play") || first.eq_ignore_ascii_case("stop"))
        && second.eq_ignore_ascii_case("sound")
}

fn is_sks_canvas_line(line: &str) -> bool {
    let (code, _) = split_sks_inline_comment(line);
    let mut parts = code.trim_start().split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    if first.eq_ignore_ascii_case("canvas") {
        return true;
    }
    let Some(second) = parts.next() else {
        return false;
    };
    if first.eq_ignore_ascii_case("hide") && second.eq_ignore_ascii_case("canvas") {
        return true;
    }
    first.eq_ignore_ascii_case("api")
        && (second.eq_ignore_ascii_case("canvas.play")
            || second.eq_ignore_ascii_case("canvas.clear"))
}

fn replace_sks_command_preserving_indent_and_comment(line: &str, new_stmt: &str) -> String {
    let indent = leading_whitespace_str(line);
    let (_, comment) = split_sks_inline_comment(line);
    format!("{indent}{new_stmt}{comment}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpy_editor_edit_selection_undo_redo_indent_find_insert_and_save() {
        let base = std::env::temp_dir().join(format!(
            "saki_code_editor_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let file = base.join("ch1.rpy");
        fs::write(
            &file,
            "label start:\n    scene bg library\n    y \"夜半十一点。\"\n",
        )
        .unwrap();

        let mut ed = RpyCodeEditor::new();
        ed.open_file(file.clone(), "codes/ch1.rpy".into()).unwrap();
        assert!(!ed.is_dirty());
        assert_eq!(ed.line_count(), 4);

        // 跳转第 3 行（对话行）并从舞台调试器前置插入 .rpy 指令（自动保持 4 空格缩进，且光标仍锚定在原对话行）
        ed.goto_line(3);
        let inserted_line = ed.insert_rpy_snippet("show hero base smile with dissolve");
        assert_eq!(inserted_line, 3);
        assert_eq!(ed.cursor_line_col().0, 4);
        assert!(ed.is_dirty());
        assert!(ed
            .text()
            .contains("    show hero base smile with dissolve\n    y \"夜半十一点。\"\n"));

        // 撤销 / 重做
        assert!(ed.undo());
        assert!(!ed.text().contains("show hero base smile with dissolve"));
        assert!(!ed.is_dirty());
        assert!(ed.redo());
        assert!(ed.text().contains("show hero base smile with dissolve"));
        assert!(ed.is_dirty());

        // 选区 + Tab / Shift+Tab 缩进与反缩进
        ed.goto_line(3);
        ed.indent_or_unindent(false);
        assert!(ed.text().contains("        show hero base smile with dissolve"));
        ed.indent_or_unindent(true);
        assert!(ed.text().contains("    show hero base smile with dissolve"));

        // 全选 + 复制文本验证
        ed.select_all();
        assert_eq!(ed.selected_text().unwrap(), ed.text());

        // 页内查找 (Cmd+F)
        ed.open_find();
        ed.set_find_query("hero".into());
        assert_eq!(ed.find_match_count(), 1);
        assert!(ed.find_next());

        // 语法高亮验证
        let spans = syntax::highlight_rpy_line("    show hero base smile with dissolve # 注释");
        assert!(spans.iter().any(|s| s.kind == syntax::TokenKind::Directive));
        assert!(spans.iter().any(|s| s.kind == syntax::TokenKind::IdentifierGold));
        assert!(spans.iter().any(|s| s.kind == syntax::TokenKind::Comment));

        // 保存落盘并清除脏标记
        assert!(ed.save().unwrap());
        assert!(!ed.is_dirty());
        let saved = fs::read_to_string(&file).unwrap();
        assert!(saved.contains("    show hero base smile with dissolve"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn insert_script_snippet_respects_sks_zero_indent_and_rpy_four_spaces() {
        let mut sks_ed = RpyCodeEditor::new();
        sks_ed.load_from_str(
            None,
            Some("GameScript/labels/start.sks".into()),
            "label start\n\nscene sky with diss\nyk \"你好\"\n",
        );
        // 1. 在非空对话行前置插入应为 0 缩进，且光标仍锚定在原对话行
        sks_ed.goto_line(4);
        let l1 = sks_ed.insert_script_snippet("show x at pose1");
        assert_eq!(l1, 4);
        assert_eq!(sks_ed.cursor_line_col().0, 5);
        assert!(sks_ed.text().contains("scene sky with diss\nshow x at pose1\nyk \"你好\"\n"));

        // 连续再插入第二条指令，依然插在同一句当前对话行之前
        let l1b = sks_ed.insert_script_snippet("play music theme");
        assert_eq!(l1b, 5);
        assert_eq!(sks_ed.cursor_line_col().0, 6);
        assert!(sks_ed
            .text()
            .contains("show x at pose1\nplay music theme\nyk \"你好\"\n"));

        // 2. 在空行插入直接写入该行且保持 0 缩进（不套用 max(4)）
        sks_ed.goto_line(2);
        let l2 = sks_ed.insert_script_snippet("play bgm \"theme.ogg\"");
        assert_eq!(l2, 2);
        assert!(sks_ed.text().contains("label start\nplay bgm \"theme.ogg\"\nscene sky with diss\n"));
        assert!(!sks_ed.text().contains("    play bgm"));

        // 3. `.rpy` 文件在空行默认 4 空格，非空对话行前插继承 4 空格缩进
        let mut rpy_ed = RpyCodeEditor::new();
        rpy_ed.load_from_str(
            None,
            Some("codes/script.rpy".into()),
            "label start:\n\n    y \"你好\"\n    return\n",
        );
        rpy_ed.goto_line(2);
        let rl1 = rpy_ed.insert_script_snippet("scene sky with dissolve");
        assert_eq!(rl1, 2);
        assert!(rpy_ed
            .text()
            .contains("label start:\n    scene sky with dissolve\n    y \"你好\"\n"));

        rpy_ed.goto_line(3);
        let rl2 = rpy_ed.insert_rpy_snippet("show x at center");
        assert_eq!(rl2, 3);
        assert_eq!(rpy_ed.cursor_line_col().0, 4);
        assert!(rpy_ed
            .text()
            .contains("    scene sky with dissolve\n    show x at center\n    y \"你好\"\n"));
    }

    #[test]
    fn rpy_editor_voice_play_button_and_horizontal_scroll() {
        assert_eq!(
            extract_voice_path("    voice \"assets/voice/cp1_001.ogg\""),
            Some("assets/voice/cp1_001.ogg".into())
        );
        assert_eq!(
            extract_voice_path("    voice 'assets/voice/cp1_002.ogg'"),
            Some("assets/voice/cp1_002.ogg".into())
        );
        assert_eq!(extract_voice_path("    voice sustain"), None);
        assert_eq!(extract_voice_path("    # voice \"ignored.ogg\""), None);

        let mut text = TextEngine::new();
        let mut ed = RpyCodeEditor::new();
        ed.load_from_str(
            None,
            Some("codes/ch1.rpy".into()),
            "label start:\n    voice \"assets/voice/cp1_001.ogg\"\n    \"这是一句非常非常非常非常非常非常非常非常长、一定会超出右侧编辑器视口边界的剧本台词。\"\n",
        );
        let rect = [0.0, 0.0, 320.0, 240.0];
        let _ = ed.render(rect, Some(2), &mut text, [1.0, 1.0]);
        assert!(
            ed.max_scroll_x() > 100.0,
            "超长行应计算出可向右滚动距离: {}",
            ed.max_scroll_x()
        );

        // 1. 点击第 2 行左侧 voice 播放按钮应发出 PlayVoice 而非 JumpToLine
        let (btn_r, _) = ed.voice_hits.first().expect("应记录 voice 播放按钮命中区").clone();
        let (consumed, evs) = ed.on_pointer_down(
            btn_r[0] + btn_r[2] * 0.5,
            btn_r[1] + btn_r[3] * 0.5,
            &mut text,
            [1.0, 1.0],
        );
        assert!(consumed);
        assert_eq!(evs, vec![EditorEvent::PlayVoice("assets/voice/cp1_001.ogg".into())]);

        // 2. 横向滚动应增加 scroll_x，且按 End 键到超长行末尾时自动横向跟随
        ed.on_scroll_xy(-2.0, 0.0);
        assert!(ed.scroll_x() > 50.0, "横向滚轮应向右滚动: {}", ed.scroll_x());

        ed.scroll_x = 0.0;
        ed.focused = true;
        ed.goto_line(3);
        let _ = ed.on_key(AppKey::End, AppModifiers::default());
        let _ = ed.render(rect, Some(2), &mut text, [1.0, 1.0]);
        assert!(
            ed.scroll_x() > 80.0,
            "按 End 移到超长行末尾后应自动向右滚动使光标可见: {}",
            ed.scroll_x()
        );
    }

    #[test]
    fn sks_syntax_highlight_and_unquoted_voice_extraction() {
        assert_eq!(
            extract_voice_path("    voice ch1_001 // 旁白"),
            Some("ch1_001".into())
        );
        assert_eq!(extract_voice_path("// voice ignored"), None);

        let spans = syntax::highlight_script_line(
            Some("labels/start.sks"),
            "yk [happy,0.3,sad] \"你好\" with pixel // 注释",
        );
        assert!(spans.iter().any(|s| s.kind == syntax::TokenKind::IdentifierGold));
        assert!(spans.iter().any(|s| s.kind == syntax::TokenKind::PythonDollar));
        assert!(spans.iter().any(|s| s.kind == syntax::TokenKind::StringLit));
        assert!(spans.iter().any(|s| s.kind == syntax::TokenKind::Directive));
        assert!(spans.iter().any(|s| s.kind == syntax::TokenKind::Comment));
    }

    fn rel_luminance(rgb: [f32; 4]) -> f32 {
        fn lin(c: f32) -> f32 {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * lin(rgb[0]) + 0.7152 * lin(rgb[1]) + 0.0722 * lin(rgb[2])
    }

    #[test]
    fn theme_defaults_to_dark_and_light_palette_uses_warm_ivory_and_sharp_corners() {
        let mut text = TextEngine::new();
        let mut ed = RpyCodeEditor::new();
        assert_eq!(ed.theme(), EditorTheme::Dark);

        ed.load_from_str(
            None,
            Some("codes/ch1.rpy".into()),
            "label start:\n    voice \"assets/voice/cp1_001.ogg\"\n    $ flag = True\n    y \"你好，这是一行足够长用来触发横向与纵向滚动条的测试台词内容，确保滚动条锐利直角也能被检查到。\" # 注释\n",
        );
        ed.focused = true;
        ed.goto_line(1);
        let rect = [0.0, 0.0, 420.0, 64.0];

        // 默认深色主题：背景为 #1f1f1f
        let dark_cmds = ed.render(rect, Some(2), &mut text, [1.0, 1.0]);
        let dark_bg = dark_cmds
            .iter()
            .find_map(|c| match c {
                UiDrawCommand::Quad { rect: r, color, .. } if *r == rect => Some(*color),
                _ => None,
            })
            .expect("应绘制编辑器背景 Quad");
        assert_eq!(dark_bg, [0.122, 0.122, 0.125, 1.0]);
        assert!(palette(EditorTheme::Dark).corner_radius > 0.0);

        // 切换为浅色（暖象牙纸 + 莫兰迪矿物青 + 0px 锐利直角）主题
        ed.set_theme(EditorTheme::Light);
        assert_eq!(ed.theme(), EditorTheme::Light);
        ed.open_find();
        ed.set_find_query("flag".into());
        ed.find_focused = false;
        ed.ime_preedit = "nihao".into();
        let light_cmds = ed.render(rect, Some(2), &mut text, [1.0, 1.0]);

        let light_pal = palette(EditorTheme::Light);
        assert_eq!(light_pal.corner_radius, 0.0);
        assert_eq!(light_pal.bg, rgba(0xFA, 0xF8, 0xF2, 1.0));

        let light_bg = light_cmds
            .iter()
            .find_map(|c| match c {
                UiDrawCommand::Quad { rect: r, color, .. } if *r == rect => Some(*color),
                _ => None,
            })
            .expect("浅色模式应绘制背景 Quad");
        assert_eq!(light_bg, light_pal.bg);

        // 浅色模式下所有 Quad（查找条、查找按钮、voice 按钮、IME 底框、滚动条等）均为 0px 直角
        assert!(light_cmds.iter().all(|c| match c {
            UiDrawCommand::Quad { radius, .. } => *radius == 0.0,
            _ => true,
        }));

        // 当前行高亮为 #E9F0EF，执行行高亮为 #E2EFF1
        let has_cur_line = light_cmds.iter().any(|c| {
            matches!(
                c,
                UiDrawCommand::Quad { color, .. } if *color == light_pal.cur_line
            )
        });
        let has_exec_line = light_cmds.iter().any(|c| {
            matches!(
                c,
                UiDrawCommand::Quad { color, .. } if *color == light_pal.exec_line
            )
        });
        assert!(has_cur_line, "浅色模式应绘制柔和冷青当前行高亮");
        assert!(has_exec_line, "浅色模式应绘制矿物青浅底执行行高亮");
        assert!(light_pal.cur_line[2] > light_pal.cur_line[0] && light_pal.cur_line[1] > light_pal.cur_line[0]);
        assert!(light_pal.exec_line[2] > light_pal.exec_line[0] && light_pal.exec_line[1] > light_pal.exec_line[0]);

        // TokenKind::color() 兼容保持 Dark；color_for(Light) 全部变体在 #FAF8F2 暖象牙底对比度 >= 4.5
        let bg_lum = rel_luminance(light_pal.bg);
        let all_kinds = [
            syntax::TokenKind::Plain,
            syntax::TokenKind::Keyword,
            syntax::TokenKind::Directive,
            syntax::TokenKind::StringLit,
            syntax::TokenKind::Comment,
            syntax::TokenKind::Number,
            syntax::TokenKind::IdentifierGold,
            syntax::TokenKind::PythonDollar,
        ];
        for kind in all_kinds {
            assert_eq!(kind.color(), kind.color_for(EditorTheme::Dark));
            let c = kind.color_for(EditorTheme::Light);
            let contrast = (bg_lum + 0.05) / (rel_luminance(c) + 0.05);
            assert!(
                contrast >= 4.5,
                "{kind:?} 在暖象牙底 #FAF8F2 上的对比度应 >= 4.5，实际 {contrast:.2}"
            );
        }
    }

    fn count_glyphs_in_code_body(cmds: &[UiDrawCommand], body_min_y: f32) -> usize {
        cmds.iter()
            .filter_map(|c| match c {
                UiDrawCommand::GlyphRun { glyphs } => Some(
                    glyphs
                        .iter()
                        .filter(|g| g.rect[1] >= body_min_y && g.rect[0] >= GUTTER_WIDTH)
                        .count(),
                ),
                _ => None,
            })
            .sum()
    }

    #[test]
    fn rich_preview_defaults_off_renders_literal_tags_and_expands_cursor_line_when_enabled() {
        let mut text = TextEngine::new();
        let mut ed = RpyCodeEditor::new();
        assert!(!ed.rich_preview(), "富文本预览必须默认关闭");

        ed.load_from_str(
            None,
            Some("labels/ch1.sks".into()),
            "label start\nnan \"/zhs [size=1.3]放大[／size]/\"\n",
        );
        ed.focused = true;
        ed.goto_line(1);
        let rect = [0.0, 0.0, 640.0, 200.0];

        // 1. 默认关闭：源码直出，[size=1.3] 与 [／size] 原样绘制，且语法着色将标签染色为 PythonDollar
        let plain_spans = syntax::highlight_script_line_with_rich_tags(
            Some("labels/ch1.sks"),
            "nan \"[size=1.3]放大[／size]\"",
            true,
        );
        assert!(plain_spans
            .iter()
            .any(|s| s.kind == syntax::TokenKind::PythonDollar));
        assert!(plain_spans
            .iter()
            .any(|s| s.kind == syntax::TokenKind::StringLit));

        let cmds_off = ed.render(rect, None, &mut text, [1.0, 1.0]);
        // 验证顶部 28px 工具栏底色与底部 1px 分割线跟随当前主题调色板（Dark 下无浅色条残留）
        let dark_pal = palette(EditorTheme::Dark);
        assert!(cmds_off.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect: r, color, radius, .. }
                if *r == [0.0, 0.0, 640.0, TOOLBAR_H] && *color == dark_pal.toolbar_bg && *radius == 0.0
        )));
        assert!(cmds_off.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect: r, color, .. }
                if *r == [0.0, TOOLBAR_H - 1.0, 640.0, 1.0] && *color == dark_pal.toolbar_divider
        )));
        let glyphs_off = count_glyphs_in_code_body(&cmds_off, TOOLBAR_H);

        // 点击工具栏左侧「富文本: 关」开关 -> 开启富文本预览
        let toggle_r = ed.rich_toggle_rect;
        let (consumed, _) = ed.on_pointer_down(
            toggle_r[0] + toggle_r[2] * 0.5,
            toggle_r[1] + toggle_r[3] * 0.5,
            &mut text,
            [1.0, 1.0],
        );
        assert!(consumed);
        assert!(ed.rich_preview());

        // 2. 开启后且光标在第 1 行：第 2 行作为非光标行启用安全 Live Preview，隐藏标签并缩放字号
        let cmds_on_line1 = ed.render(rect, None, &mut text, [1.0, 1.0]);
        let glyphs_on_line1 = count_glyphs_in_code_body(&cmds_on_line1, TOOLBAR_H);
        assert!(
            glyphs_on_line1 < glyphs_off,
            "开启富文本预览后非光标行应隐藏 [size=1.3][／size] 标签：off={glyphs_off}, on={glyphs_on_line1}"
        );

        // 3. 光标移至第 2 行：自动展开为源码直出，确保光标与点击命中 100% 对齐
        ed.goto_line(2);
        let cmds_on_line2 = ed.render(rect, None, &mut text, [1.0, 1.0]);
        let glyphs_on_line2 = count_glyphs_in_code_body(&cmds_on_line2, TOOLBAR_H);
        assert_eq!(
            glyphs_on_line2, glyphs_off,
            "光标落在第 2 行时应自动展开为源码直出"
        );
    }

    #[test]
    fn sks_defaults_to_project_language_projection_and_dropdown_prevents_click_through() {
        let mut text = TextEngine::new();
        let mut ed = RpyCodeEditor::new();
        let rect = [0.0, 0.0, 640.0, 260.0];

        // 1. 加载 .rpy 时自动退回 ScriptLangView::All 且隐藏语言下拉触发器
        ed.load_from_str(None, Some("codes/ch1.rpy".into()), "label start:\n    \"你好\"\n");
        assert_eq!(ed.lang_view(), ScriptLangView::All);
        assert_eq!(ed.current_display_language(), None);
        let _ = ed.render(rect, None, &mut text, [1.0, 1.0]);
        assert_eq!(ed.lang_dropdown_btn_rect, [0.0; 4]);

        // 2. 加载 .sks 时默认选中项目默认语言 zhs，仅显示简体中文投影，不出现 /zhc /en /jp /ko
        ed.load_from_str(
            None,
            Some("labels/ch1.sks".into()),
            "label start\nnan \"/zhs 简体你好/ /zhc 繁體妳好/ /en Hello/ /jp こんにちは/ /ko 안녕/\" happy // 注释\n",
        );
        assert_eq!(ed.lang_view(), ScriptLangView::Lang("zhs"));
        assert_eq!(ed.current_display_language(), Some("zhs"));
        assert_eq!(
            ed.view_line_text_no_newline(1),
            "nan \"简体你好\" happy // 注释"
        );
        assert!(!ed.view_line_text_no_newline(1).contains("/zhc"));
        assert!(!ed.view_line_text_no_newline(1).contains("/en"));
        assert!(!ed.view_line_text_no_newline(1).contains("/jp"));
        assert!(!ed.view_line_text_no_newline(1).contains("/ko"));

        // 3. 点击语言下拉触发器打开弹层，再点击 English (en) 切换语种；点击外部区域仅收起菜单且零穿透
        let _ = ed.render(rect, None, &mut text, [1.0, 1.0]);
        let btn_r = ed.lang_dropdown_btn_rect;
        assert!(btn_r[2] > 0.0);
        let (consumed, _) = ed.on_pointer_down(
            btn_r[0] + btn_r[2] * 0.5,
            btn_r[1] + btn_r[3] * 0.5,
            &mut text,
            [1.0, 1.0],
        );
        assert!(consumed);
        assert!(ed.lang_dropdown_open);

        let cmds_open = ed.render(rect, None, &mut text, [1.0, 1.0]);
        assert_eq!(ed.lang_option_hits.len(), 6);
        // 确认下拉框绘制在最后（最后一个 Quad 属于下拉选项或边框）
        assert!(matches!(cmds_open.last(), Some(UiDrawCommand::GlyphRun { .. } | UiDrawCommand::Quad { .. })));

        // 点击 English (en)
        let (en_r, _) = ed
            .lang_option_hits
            .iter()
            .find(|(_, v)| *v == ScriptLangView::Lang("en"))
            .expect("应存在 English (en) 选项")
            .clone();
        let (consumed_en, _) = ed.on_pointer_down(
            en_r[0] + en_r[2] * 0.5,
            en_r[1] + en_r[3] * 0.5,
            &mut text,
            [1.0, 1.0],
        );
        assert!(consumed_en);
        assert!(!ed.lang_dropdown_open);
        assert_eq!(ed.lang_view(), ScriptLangView::Lang("en"));
        assert_eq!(
            ed.view_line_text_no_newline(1),
            "nan \"Hello\" happy // 注释"
        );

        // 再打开下拉框，点击代码区空白位置：仅收起菜单且不移动光标/不穿透触发行号跳转
        ed.goto_line(1);
        let (c1, _) = ed.on_pointer_down(
            btn_r[0] + btn_r[2] * 0.5,
            btn_r[1] + btn_r[3] * 0.5,
            &mut text,
            [1.0, 1.0],
        );
        assert!(c1 && ed.lang_dropdown_open);
        let _ = ed.render(rect, None, &mut text, [1.0, 1.0]);
        let (c_dismiss, evs_dismiss) = ed.on_pointer_down(12.0, 56.0, &mut text, [1.0, 1.0]);
        assert!(c_dismiss);
        assert!(!ed.lang_dropdown_open);
        assert!(evs_dismiss.is_empty(), "点击外部收起菜单不应穿透触发行号跳转");
        assert_eq!(ed.cursor_line_col().0, 1);
    }

    #[test]
    fn sks_lossless_single_lang_edit_missing_fill_undo_find_and_guardrails() {
        let mut text = TextEngine::new();
        let mut ed = RpyCodeEditor::new();
        let raw_doc = concat!(
            "label start\n",
            "  nan\"/zhs 原文/ /en Hello/ /ja こんにちは/\" happy // 注释\n",
            "  nan\"/zhs 缺英文/\" sad // 尾注\n",
        );
        ed.load_from_str(None, Some("labels/ch1.sks".into()), raw_doc);
        ed.focused = true;

        // 1. zhs 下 Cmd+F 只匹配投影文本，不匹配被隐藏的 /en Hello/
        ed.open_find();
        ed.set_find_query("原文".into());
        assert_eq!(ed.find_match_count(), 1);
        ed.set_lang_view(ScriptLangView::Lang("en"));
        assert_eq!(ed.find_match_count(), 0, "切到 en 后应自动重算查找并隐藏 zhs 命中");

        // 2. 在 en 下搜索 Hello 命中 1 处，切回 zhs 变为 0
        ed.set_find_query("Hello".into());
        assert_eq!(ed.find_match_count(), 1);
        ed.set_lang_view(ScriptLangView::Lang("zhs"));
        assert_eq!(ed.find_match_count(), 0);
        ed.set_lang_view(ScriptLangView::Lang("en"));
        assert_eq!(ed.find_match_count(), 1);
        ed.close_find();
        assert_eq!(
            ed.view_line_text_no_newline(1),
            "  nan\"Hello\" happy // 注释"
        );
        assert_eq!(
            ed.view_line_text_no_newline(2),
            "  nan\"\" sad // 尾注"
        );

        // 3. 在 en 视图测试：
        //    (a) 自由删改引号、自由行内回车拆行、自由跨行合并均不再拦截，且 Undo 可一键无损恢复完整多语言源码；
        //    (b) 正常译文编辑无损保留 nan"..."、/zhs、/ja 缩写、happy // 注释；
        //    (c) revision() 单调递增且 set_toolbar_notice() 可读写。
        let rev0 = ed.revision();
        ed.set_toolbar_notice(Some("测试提示".into()));
        assert_eq!(ed.toolbar_notice(), Some("测试提示"));
        ed.set_toolbar_notice(None);
        assert_eq!(ed.toolbar_notice(), None);

        ed.goto_line(2);
        // 移至闭合引号前（"  nan\"Hello" 中 H=6, o=10, end_of_content=11）
        for _ in 0..11 {
            ed.on_key(AppKey::Right, AppModifiers::default());
        }
        // 在 target_content 末尾按 Delete：允许自由删除闭合引号，且 Undo 无损恢复完整多语言行
        ed.on_key(AppKey::Delete, AppModifiers::default());
        assert_eq!(ed.toolbar_notice(), None);
        assert!(ed.revision() > rev0);
        assert_eq!(
            ed.view_line_text_no_newline(1),
            "  nan\"Hello happy // 注释"
        );
        assert!(ed.undo());
        assert_eq!(ed.text(), raw_doc);

        // 移至开引号后第 1 个字符位置（col=6），按 Backspace：允许自由删除开引号，且 Undo 无损恢复
        ed.goto_line(2);
        for _ in 0..6 {
            ed.on_key(AppKey::Right, AppModifiers::default());
        }
        ed.on_key(AppKey::Backspace, AppModifiers::default());
        assert_eq!(ed.toolbar_notice(), None);
        assert_eq!(
            ed.view_line_text_no_newline(1),
            "  nanHello\" happy // 注释"
        );
        assert!(ed.undo());
        assert_eq!(ed.text(), raw_doc);

        // 在台词行内部按回车拆行：允许自由拆行，且 Undo 无损恢复
        ed.goto_line(2);
        for _ in 0..8 {
            ed.on_key(AppKey::Right, AppModifiers::default());
        }
        ed.on_key(AppKey::Enter, AppModifiers::default());
        assert_eq!(ed.toolbar_notice(), None);
        assert_eq!(ed.view_line_text_no_newline(1), "  nan\"He");
        assert_eq!(ed.view_line_text_no_newline(2), "  llo\" happy // 注释");
        assert!(ed.undo());
        assert_eq!(ed.text(), raw_doc);

        // 在第 3 行行首按 Backspace 跨行合并两句台词：允许自由合并，且 Undo 无损恢复
        ed.goto_line(3);
        ed.on_key(AppKey::Backspace, AppModifiers::default());
        assert_eq!(ed.toolbar_notice(), None);
        assert_eq!(
            ed.view_line_text_no_newline(1),
            "  nan\"Hello\" happy // 注释  nan\"\" sad // 尾注"
        );
        assert!(ed.undo());
        assert_eq!(ed.text(), raw_doc);

        // 译文内部输入裸 `/` 时保护多语言标签 `/en .../` 不被破坏
        ed.goto_line(2);
        for _ in 0..6 {
            ed.on_key(AppKey::Right, AppModifiers::default());
        }
        ed.on_text_commit("a/b");
        assert!(ed.toolbar_notice().is_some());
        assert_eq!(ed.text(), raw_doc);

        // 合法修改 en 译文（包含 [/size] 自动转全角 [／size]），完整无损保留 /zhs、/ja 与注释
        for _ in 0..5 {
            ed.on_key(AppKey::Delete, AppModifiers::default());
        }
        ed.on_text_commit("[size=1.2]World[/size]");
        assert_eq!(ed.toolbar_notice(), None);
        assert!(ed.text().contains(
            "  nan\"/zhs 原文/ /en [size=1.2]World[／size]/ /ja こんにちは/\" happy // 注释"
        ));

        // 4. 在第 3 行缺失英文的占位 "" 内补全译文，完整保留 /zhs 缺英文/ 与 sad // 尾注
        ed.goto_line(3);
        for _ in 0..6 {
            ed.on_key(AppKey::Right, AppModifiers::default());
        }
        ed.on_text_commit("Missing Filled");
        assert_eq!(ed.toolbar_notice(), None);
        assert!(ed.text().contains(
            "  nan\"/zhs 缺英文/ /en Missing Filled/\" sad // 尾注"
        ));

        // 5. 跨语言无损 Undo / Redo：切回 zhs 再 Undo 仍恢复整行完整多语言源码
        ed.set_lang_view(ScriptLangView::Lang("zhs"));
        assert!(ed.undo());
        assert!(!ed.text().contains("Missing Filled"));
        assert!(ed.text().contains("  nan\"/zhs 缺英文/\" sad // 尾注"));
        assert!(ed.redo());
        assert!(ed.text().contains("Missing Filled"));

        // 6. 切换至 jp 时仅传递 locale_override = Some("ja-JP")，不污染全局 TextEngine 默认 locale
        let baseline_glyphs = text.layout_text_with_opts(
            "直骨",
            [0.0, 0.0, 200.0, 40.0],
            [0.0; 4],
            FONT_CODE,
            CODE_FONT_SIZE,
            400,
            LINE_HEIGHT,
            0.0,
            "left",
            [1.0; 4],
            None,
            None,
            true,
            true,
            [1.0, 1.0],
            TextRenderOptions::plain(),
        );
        ed.set_lang_view(ScriptLangView::Lang("jp"));
        assert_eq!(ed.current_locale_override(), Some("ja-JP"));
        let _ = ed.render([0.0, 0.0, 640.0, 200.0], None, &mut text, [1.0, 1.0]);
        let after_glyphs = text.layout_text_with_opts(
            "直骨",
            [0.0, 0.0, 200.0, 40.0],
            [0.0; 4],
            FONT_CODE,
            CODE_FONT_SIZE,
            400,
            LINE_HEIGHT,
            0.0,
            "left",
            [1.0; 4],
            None,
            None,
            true,
            true,
            [1.0, 1.0],
            TextRenderOptions::plain(),
        );
        assert_eq!(baseline_glyphs.len(), after_glyphs.len());
        assert!(baseline_glyphs
            .iter()
            .zip(after_glyphs.iter())
            .all(|(a, b)| a.uv == b.uv && a.rect == b.rect));

        // 7. 切回全部源码显示完整多语种原文
        ed.set_lang_view(ScriptLangView::All);
        assert_eq!(ed.current_display_language(), None);
        assert!(ed
            .view_line_text_no_newline(1)
            .contains("/zhs 原文/ /en [size=1.2]World[／size]/ /ja こんにちは/"));
    }

    #[test]
    fn sks_plain_single_lang_free_editing_zero_guardrails() {
        let mut ed = RpyCodeEditor::new();
        let src = "label start\n\"第一句旁白\"\nlh \"早安世界\"\n";
        ed.load_from_str(None, Some("GameScript/labels/start.sks".into()), src);
        ed.focused = true;
        assert_eq!(ed.lang_view(), ScriptLangView::Lang("zhs"));

        // 1. 删除左引号与右引号均零拦截，且 Undo 可无损恢复
        ed.goto_line(2); // "第一句旁白"
        ed.on_key(AppKey::Delete, AppModifiers::default()); // 删左引号 "
        assert_eq!(ed.toolbar_notice(), None);
        assert_eq!(ed.view_line_text_no_newline(1), "第一句旁白\"");
        ed.on_key(AppKey::End, AppModifiers::default());
        ed.on_key(AppKey::Backspace, AppModifiers::default()); // 删右引号 "
        assert_eq!(ed.toolbar_notice(), None);
        assert_eq!(ed.view_line_text_no_newline(1), "第一句旁白");
        assert!(ed.undo());
        assert!(ed.undo());
        assert_eq!(ed.text(), src);

        // 2. 行中回车拆行 + 退格合并两行均零拦截
        ed.goto_line(3); // lh "早安世界"
        for _ in 0..6 {
            // l(1) h(2) ' '(3) "(4) 早(5) 安(6)
            ed.on_key(AppKey::Right, AppModifiers::default());
        }
        ed.on_key(AppKey::Enter, AppModifiers::default());
        assert_eq!(ed.toolbar_notice(), None);
        assert_eq!(ed.view_line_text_no_newline(2), "lh \"早安");
        assert_eq!(ed.view_line_text_no_newline(3), "世界\"");
        assert_eq!(ed.cursor_line_col(), (4, 1));

        // 退格跨行合并回原行
        ed.on_key(AppKey::Backspace, AppModifiers::default());
        assert_eq!(ed.toolbar_notice(), None);
        assert_eq!(ed.view_line_text_no_newline(2), "lh \"早安世界\"");
        assert_eq!(ed.text(), src);

        // 3. 新起一行自由输入完整带引号的新台词（含未闭合中间态）
        ed.goto_line(3);
        ed.on_key(AppKey::End, AppModifiers::default());
        ed.on_key(AppKey::Enter, AppModifiers::default());
        ed.on_text_commit("\"新台词");
        assert_eq!(ed.toolbar_notice(), None);
        assert_eq!(ed.view_line_text_no_newline(3), "\"新台词");
        ed.on_text_commit("\"");
        assert_eq!(ed.toolbar_notice(), None);
        assert_eq!(ed.view_line_text_no_newline(3), "\"新台词\"");

        // 4. 在行内任意位置多行粘贴
        ed.goto_line(2);
        ed.on_key(AppKey::Right, AppModifiers::default()); // col=1 (在 " 之后)
        ed.on_text_commit("前段\"\n\"后段");
        assert_eq!(ed.toolbar_notice(), None);
        assert_eq!(ed.view_line_text_no_newline(1), "\"前段\"");
        assert_eq!(ed.view_line_text_no_newline(2), "\"后段第一句旁白\"");

        // 5. 跨行框选删除（从第 2 行行中框选到第 4 行行中）
        ed.goto_line(2);
        for _ in 0..2 {
            ed.on_key(AppKey::Right, AppModifiers::default());
        }
        let mut shift = AppModifiers::default();
        shift.shift = true;
        ed.on_key(AppKey::Down, shift);
        ed.on_key(AppKey::Down, shift);
        ed.on_key(AppKey::Right, shift);
        assert!(ed.selection_range().is_some());
        ed.on_key(AppKey::Backspace, AppModifiers::default());
        assert_eq!(ed.toolbar_notice(), None);
        assert_eq!(ed.view_line_text_no_newline(1), "\"前\"早安世界\"");

        // Undo 一键撤销跨行删除
        assert!(ed.undo());
        assert_eq!(ed.view_line_text_no_newline(1), "\"前段\"");
        assert_eq!(ed.view_line_text_no_newline(2), "\"后段第一句旁白\"");
        assert_eq!(ed.view_line_text_no_newline(3), "lh \"早安世界\"");
    }

    #[test]
    fn undo_redo_history_limit_400_coalescing_scroll_back_toolbar_and_find_focus() {
        let mut text = TextEngine::new();
        let mut ed = RpyCodeEditor::new();
        let mut lines = Vec::new();
        for i in 1..=80 {
            lines.push(format!("line_{i:02} \"台词第 {i} 句\""));
        }
        let initial = lines.join("\n") + "\n";
        ed.load_from_str(None, Some("labels/long.sks".into()), &initial);
        ed.focused = true;
        assert!(!ed.can_undo());
        assert!(!ed.can_redo());
        assert!(ed.content_equals(&initial));
        assert!(ed.content_equals(&initial.replace('\n', "\r\n")));
        assert!(!ed.content_equals("different"));

        // 1. 连续 500ms 内单字符键入合并为单步 Undo；超时或换行/粘贴/片段插入强制独立成步
        ed.goto_line(1);
        for ch in ["a", "b", "c", "d"] {
            ed.insert_text(ch);
        }
        assert!(ed.can_undo());
        assert_eq!(ed.undo_stack.len(), 1, "连续单字符键入应合并为 1 步撤销");

        // 模拟超过 500ms 窗口后再次输入：应拆成第 2 步
        if let Some(last) = ed.last_coalesce.as_mut() {
            last.at = Instant::now() - std::time::Duration::from_millis(650);
        }
        ed.insert_text("e");
        assert_eq!(ed.undo_stack.len(), 2);

        // 连续退格合并为 1 步
        ed.backspace();
        ed.backspace();
        assert_eq!(ed.undo_stack.len(), 3);

        // 多字符粘贴与换行强制独立成步
        ed.insert_text("PASTE");
        assert_eq!(ed.undo_stack.len(), 4);
        ed.insert_newline();
        assert_eq!(ed.undo_stack.len(), 5);

        // 撤销 5 步后完全恢复原文
        for _ in 0..5 {
            assert!(ed.undo());
        }
        assert_eq!(ed.text(), initial);
        assert!(!ed.can_undo());
        assert!(ed.can_redo());

        // 2. 撤销/重做到可视区外时，设置 need_ensure_cursor_y 并自动垂直滚回光标所在行
        let rect = [0.0, 0.0, 480.0, 160.0];
        let _ = ed.render(rect, None, &mut text, [1.0, 1.0]);
        ed.goto_line(75);
        ed.insert_script_snippet("scene bg_night");
        let _ = ed.render(rect, None, &mut text, [1.0, 1.0]);
        assert!(ed.scroll_y > 400.0);

        // 手动滚回顶部，远离第 75 行，然后点击顶部工具栏「撤销」按钮
        ed.scroll_y = 0.0;
        let _ = ed.render(rect, None, &mut text, [1.0, 1.0]);
        let rev_before_undo = ed.revision();
        let undo_r = ed.undo_btn_rect;
        assert!(undo_r[2] > 0.0 && ed.can_undo());
        let (consumed, _) = ed.on_pointer_down(
            undo_r[0] + undo_r[2] * 0.5,
            undo_r[1] + undo_r[3] * 0.5,
            &mut text,
            [1.0, 1.0],
        );
        assert!(consumed);
        assert_ne!(ed.revision(), rev_before_undo);
        assert!(ed.need_ensure_cursor_y);
        let _ = ed.render(rect, None, &mut text, [1.0, 1.0]);
        assert!(
            ed.scroll_y > 400.0,
            "撤销回第 75 行后应自动滚回可视区，实际 scroll_y={}",
            ed.scroll_y
        );

        // 再次滚回顶部，点击工具栏「重做」按钮，应自动滚回并恢复插入内容
        ed.scroll_y = 0.0;
        let _ = ed.render(rect, None, &mut text, [1.0, 1.0]);
        let redo_r = ed.redo_btn_rect;
        assert!(redo_r[2] > 0.0 && ed.can_redo());
        let (consumed_redo, _) = ed.on_pointer_down(
            redo_r[0] + redo_r[2] * 0.5,
            redo_r[1] + redo_r[3] * 0.5,
            &mut text,
            [1.0, 1.0],
        );
        assert!(consumed_redo);
        assert!(ed.text().contains("scene bg_night"));
        assert!(ed.need_ensure_cursor_y);
        let _ = ed.render(rect, None, &mut text, [1.0, 1.0]);
        assert!(ed.scroll_y > 400.0);

        // 3. find_open && find_focused 时，Cmd+Z / Cmd+Shift+Z / Ctrl+Y 与公开 undo()/redo() 均可直接作用于代码缓冲区
        ed.open_find();
        assert!(ed.find_open && ed.find_focused);
        let cmd_mod = AppModifiers {
            super_key: true,
            ..Default::default()
        };
        let cmd_shift_mod = AppModifiers {
            super_key: true,
            shift: true,
            ..Default::default()
        };
        let ctrl_mod = AppModifiers {
            ctrl: true,
            ..Default::default()
        };
        ed.on_key(AppKey::Char("z".into()), cmd_mod);
        assert!(!ed.text().contains("scene bg_night"));
        ed.on_key(AppKey::Char("z".into()), cmd_shift_mod);
        assert!(ed.text().contains("scene bg_night"));
        assert!(ed.undo());
        assert!(!ed.text().contains("scene bg_night"));
        ed.on_key(AppKey::Char("y".into()), ctrl_mod);
        assert!(ed.text().contains("scene bg_night"));
        ed.close_find();

        // 4. 编辑 -> 保存 -> 撤销 -> 新编辑，is_dirty() 不会因 revision 碰撞而误报 clean
        let base = std::env::temp_dir().join(format!("saki_undo_rev_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let fpath = base.join("rev.sks");
        fs::write(&fpath, "label start\n\"A\"\n").unwrap();
        let mut rev_ed = RpyCodeEditor::new();
        rev_ed.open_file(fpath.clone(), "labels/rev.sks".into()).unwrap();
        rev_ed.goto_line(2);
        rev_ed.insert_script_snippet("scene bg1");
        assert!(rev_ed.save().unwrap());
        assert!(!rev_ed.is_dirty());
        assert!(rev_ed.undo());
        assert!(rev_ed.is_dirty());
        rev_ed.insert_script_snippet("scene bg2");
        assert!(rev_ed.is_dirty(), "撤销后写入不同内容绝不应与 saved_rev 碰撞");
        let _ = fs::remove_dir_all(&base);

        // 5. 历史上限为 400 步
        let mut cap_ed = RpyCodeEditor::new();
        cap_ed.load_from_str(None, Some("labels/cap.sks".into()), "label start\n\"x\"\n");
        cap_ed.goto_line(2);
        for i in 0..420 {
            cap_ed.insert_script_snippet(&format!("// step {i}"));
        }
        assert_eq!(cap_ed.undo_stack.len(), UNDO_HISTORY_LIMIT);
        let mut undone = 0usize;
        while cap_ed.undo() {
            undone += 1;
        }
        assert_eq!(undone, 400);
    }

    #[test]
    fn sks_studio_edit_speaker_expression_bg_music_canvas_and_single_lang_projection() {
        let mut ed = RpyCodeEditor::new();
        let src = concat!(
            "label start\n",
            "scene old_prev with fade\n",
            "show yk pose1 normal at left\n",
            "\"上一句旁白\"\n",
            "scene room_day with diss // 过渡\n",
            "show yuki pose1 normal at right an bounce repeat 2\n",
            "lh pose1 calm at left \"/zhs 早上好。/ /en Good morning./\" fuzu\n",
        );
        ed.load_from_str(None, Some("GameScript/labels/ch1.sks".into()), src);
        // 默认开启 zhs 单语言投影视图
        assert_eq!(ed.lang_view(), ScriptLangView::Lang("zhs"));
        assert_eq!(
            ed.view_line_text_no_newline(6),
            "lh pose1 calm at left \"早上好。\" fuzu"
        );

        // 锚定在第 7 行（lh 的对话行）
        ed.goto_line(7);

        // 1. SwitchBackground：向上替换同一块内 `scene room_day with diss // 过渡`，保留尾参数与注释，绝不碰上一句前的 `old_prev`
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchBackground {
            bg_name: "room_sunset".into(),
        }));
        assert_eq!(ed.line_text_no_newline(1), "scene old_prev with fade");
        assert_eq!(ed.line_text_no_newline(4), "scene room_sunset with diss // 过渡");
        assert_eq!(ed.cursor_line_col().0, 7, "替换背景后光标应继续锚定在同一句对话行");

        // 连续再切一次背景：依然原地替换，不写两次
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchBackground {
            bg_name: "room_night".into(),
        }));
        assert_eq!(ed.line_text_no_newline(4), "scene room_night with diss // 过渡");
        assert_eq!(ed.text().matches("scene room_").count(), 1);
        assert_eq!(ed.cursor_line_col().0, 7);

        // 2. SwitchMusic：当前块内无音乐指令 -> 前插到当前对话前，再切一次原地替换，切 None 变 stop music
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchMusic {
            music_name: Some("bgm_evening".into()),
        }));
        assert_eq!(ed.line_text_no_newline(6), "play music bgm_evening");
        assert_eq!(ed.cursor_line_col().0, 8, "前插音乐后光标自动随原对话行下移 1 行保持锚定");
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchMusic {
            music_name: Some("bgm_night".into()),
        }));
        assert_eq!(ed.line_text_no_newline(6), "play music bgm_night");
        assert_eq!(ed.text().matches("play music ").count(), 1);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchMusic {
            music_name: None,
        }));
        assert_eq!(ed.line_text_no_newline(6), "stop music");
        assert_eq!(ed.cursor_line_col().0, 8);

        // 3. SwitchCanvas：前插 -> 替换 -> 替换 `api canvas.play` -> hide canvas
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchCanvas {
            canvas_id: Some("rain_fx".into()),
        }));
        assert_eq!(ed.line_text_no_newline(7), "canvas rain_fx");
        assert_eq!(ed.cursor_line_col().0, 9);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchCanvas {
            canvas_id: Some("snow_fx".into()),
        }));
        assert_eq!(ed.line_text_no_newline(7), "canvas snow_fx");
        assert_eq!(ed.text().matches("canvas ").count(), 1);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchCanvas {
            canvas_id: None,
        }));
        assert_eq!(ed.line_text_no_newline(7), "hide canvas");
        assert_eq!(ed.cursor_line_col().0, 9);

        // 4. SwitchExpression（他人说话时通过别名匹配已有 `show yuki ...`）：原地替换并保留 `at right an bounce repeat 2`，绝不改成 `at center`！
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchExpression {
            char_id: "yk".into(),
            aliases: vec!["yuki".into()],
            pose: Some("pose2".into()),
            expr_layer1: Some("smile".into()),
            clear_layer1: false,
            expr_layer2: Some("blush".into()),
            clear_layer2: false,
            default_pos: Some("pose".into()),
        }));
        assert_eq!(
            ed.line_text_no_newline(5),
            "show yuki pose2 smile --blush at right an bounce repeat 2"
        );
        assert_eq!(ed.line_text_no_newline(2), "show yk pose1 normal at left");
        assert!(!ed.line_text_no_newline(5).contains("at center"));
        assert_eq!(ed.cursor_line_col().0, 9);

        // 5. SwitchExpression（当前块内不存在的角色 `xiaoyao`）：前置插入 `show xiaoyao pose1 happy at pose`，再双击原地更新不写两次
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchExpression {
            char_id: "xiaoyao".into(),
            aliases: vec![],
            pose: Some("pose1".into()),
            expr_layer1: Some("happy".into()),
            clear_layer1: false,
            expr_layer2: None,
            clear_layer2: false,
            default_pos: Some("pose".into()),
        }));
        assert_eq!(ed.line_text_no_newline(8), "show xiaoyao pose1 happy at pose");
        assert_eq!(ed.cursor_line_col().0, 10);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchExpression {
            char_id: "xiaoyao".into(),
            aliases: vec![],
            pose: None,
            expr_layer1: Some("wink".into()),
            clear_layer1: false,
            expr_layer2: None,
            clear_layer2: true,
            default_pos: Some("pose".into()),
        }));
        assert_eq!(ed.line_text_no_newline(8), "show xiaoyao pose1 wink --none at pose");
        assert_eq!(ed.text().matches("show xiaoyao ").count(), 1);
        assert_eq!(ed.cursor_line_col().0, 10);

        // 6. SwitchExpression（当前对话说话人就是 `lh`）：原地改写当前对话行，保留 `at left`、双语文本 `/zhs ... /en .../` 与尾缀 `fuzu`
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchExpression {
            char_id: "lh".into(),
            aliases: vec![],
            pose: Some("pose2".into()),
            expr_layer1: Some("smile".into()),
            clear_layer1: false,
            expr_layer2: Some("sweat".into()),
            clear_layer2: false,
            default_pos: Some("pose".into()),
        }));
        assert_eq!(
            ed.line_text_no_newline(9),
            "lh pose2 smile --sweat at left \"/zhs 早上好。/ /en Good morning./\" fuzu"
        );
        assert_eq!(
            ed.view_line_text_no_newline(9),
            "lh pose2 smile --sweat at left \"早上好。\" fuzu"
        );
        assert_eq!(ed.cursor_line_col().0, 10);

        // 7. SwitchSpeaker：换说话人保留 pose/差分/多语种/尾缀；切 None 变旁白；旁白再切回角色
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchSpeaker {
            char_id: Some("yk".into()),
        }));
        assert_eq!(
            ed.line_text_no_newline(9),
            "yk pose2 smile --sweat at left \"/zhs 早上好。/ /en Good morning./\" fuzu"
        );
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchSpeaker {
            char_id: None,
        }));
        assert_eq!(
            ed.line_text_no_newline(9),
            "\"/zhs 早上好。/ /en Good morning./\" fuzu"
        );
        assert_eq!(ed.view_line_text_no_newline(9), "\"早上好。\" fuzu");
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchSpeaker {
            char_id: Some("lh".into()),
        }));
        assert_eq!(
            ed.line_text_no_newline(9),
            "lh \"/zhs 早上好。/ /en Good morning./\" fuzu"
        );

        // 单步 Undo 可逐步回退全部智能编辑直到原文
        assert!(ed.undo());
        assert_eq!(
            ed.line_text_no_newline(9),
            "\"/zhs 早上好。/ /en Good morning./\" fuzu"
        );
        while ed.undo() {}
        assert_eq!(ed.text(), src);
    }

    #[test]
    fn sks_studio_edit_stops_show_scan_at_scene_and_replaces_api_canvas() {
        let mut ed = RpyCodeEditor::new();
        let src = concat!(
            "label start\n",
            "show yk pose1 normal at left\n",
            "scene bg_hall\n",
            "api canvas.play intro_fx\n",
            "\"微风吹过。\"\n",
        );
        ed.load_from_str(None, Some("GameScript/labels/s2.sks".into()), src);
        ed.goto_line(5);

        // SwitchExpression 遇到 `scene bg_hall` 立即停止，不修改第 2 行的 `show yk`，而是在第 5 行前插入新 `show`
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchExpression {
            char_id: "yk".into(),
            aliases: vec![],
            pose: Some("pose2".into()),
            expr_layer1: Some("angry".into()),
            clear_layer1: false,
            expr_layer2: None,
            clear_layer2: false,
            default_pos: None,
        }));
        assert_eq!(ed.line_text_no_newline(1), "show yk pose1 normal at left");
        assert_eq!(ed.line_text_no_newline(4), "show yk pose2 angry");
        assert!(!ed.line_text_no_newline(4).contains("at center"));
        assert_eq!(ed.cursor_line_col().0, 6);

        // SwitchCanvas 识别并替换 `api canvas.play intro_fx`
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchCanvas {
            canvas_id: Some("ending_fx".into()),
        }));
        assert_eq!(ed.line_text_no_newline(3), "canvas ending_fx");
        assert_eq!(ed.cursor_line_col().0, 6);
    }

    #[test]
    fn sks_studio_edit_switch_pose_and_animation_attach_to_speaker_and_show() {
        let mut ed = RpyCodeEditor::new();
        let src = concat!(
            "label start\n",
            "    show aru pose1 happy at pose an jump // note\n",
            "    show aru pose1 calm with diss\n",
            "    show aru pose2\n",
            "lh pose1 calm at left \"/zhs 早上好。/ /en Good morning./\" fuzu\n",
            "lh pose1 smile an bounce \"太好了！\"\n",
            "lh \"你好\"\n",
            "\"纯旁白行\"\n",
            "scene room_day\n",
        );
        ed.load_from_str(None, Some("GameScript/labels/pose_test.sks".into()), src);

        let pose_edit = |pose_id: &str| SksStudioEdit::SwitchPose {
            pose_id: pose_id.into(),
            char_id: None,
            aliases: vec![],
            attrs: vec![],
            explicit_char: false,
        };
        let anim_edit = |anim_name: &str| SksStudioEdit::SwitchAnimation {
            anim_name: anim_name.into(),
            char_id: None,
            aliases: vec![],
            attrs: vec![],
            default_pos: None,
            explicit_char: false,
        };

        // 1. show 行已有 at/an：原地替换并保留缩进、其他修饰词与行内注释
        ed.goto_line(2);
        assert!(ed.apply_sks_studio_edit(pose_edit("close_up")));
        assert_eq!(
            ed.line_text_no_newline(1),
            "    show aru pose1 happy at close_up an jump // note"
        );
        assert!(ed.apply_sks_studio_edit(anim_edit("shake")));
        assert_eq!(
            ed.line_text_no_newline(1),
            "    show aru pose1 happy at close_up an shake // note"
        );
        // 重复写入相同站位/动画 -> 返回 false 且绝不新增多余 show 行
        let lines_before = ed.rope.len_lines();
        assert!(!ed.apply_sks_studio_edit(pose_edit("close_up")));
        assert!(!ed.apply_sks_studio_edit(anim_edit("shake")));
        assert_eq!(ed.rope.len_lines(), lines_before);

        // 2. show 行无 at、有 with：在 with 前插入 at / an
        ed.goto_line(3);
        assert!(ed.apply_sks_studio_edit(pose_edit("right")));
        assert_eq!(
            ed.line_text_no_newline(2),
            "    show aru pose1 calm at right with diss"
        );
        assert!(ed.apply_sks_studio_edit(anim_edit("bounce")));
        assert_eq!(
            ed.line_text_no_newline(2),
            "    show aru pose1 calm at right an bounce with diss"
        );

        // 3. show 行无 at 无修饰词：末尾追加 at / an
        ed.goto_line(4);
        assert!(ed.apply_sks_studio_edit(pose_edit("pose")));
        assert_eq!(ed.line_text_no_newline(3), "    show aru pose2 at pose");
        assert!(ed.apply_sks_studio_edit(anim_edit("nod")));
        assert_eq!(
            ed.line_text_no_newline(3),
            "    show aru pose2 at pose an nod"
        );

        // 4. 角色对白行已有 at：原地替换并保留多语言文本与尾缀；再插动画紧跟在 at 后
        ed.goto_line(5);
        assert!(ed.apply_sks_studio_edit(pose_edit("center_zoom")));
        assert_eq!(
            ed.line_text_no_newline(4),
            "lh pose1 calm at center_zoom \"/zhs 早上好。/ /en Good morning./\" fuzu"
        );
        assert!(ed.apply_sks_studio_edit(anim_edit("jump")));
        assert_eq!(
            ed.line_text_no_newline(4),
            "lh pose1 calm at center_zoom an jump \"/zhs 早上好。/ /en Good morning./\" fuzu"
        );

        // 5. 角色对白行无 at、有 an：在 an 前插入 at；再替换 an
        ed.goto_line(6);
        assert!(ed.apply_sks_studio_edit(pose_edit("pose_near")));
        assert_eq!(
            ed.line_text_no_newline(5),
            "lh pose1 smile at pose_near an bounce \"太好了！\""
        );
        assert!(ed.apply_sks_studio_edit(anim_edit("shake")));
        assert_eq!(
            ed.line_text_no_newline(5),
            "lh pose1 smile at pose_near an shake \"太好了！\""
        );

        // 6. 纯角色对白行无属性：在对白引号前插入 at 与 an，且不新增 show 行
        ed.goto_line(7);
        assert!(ed.apply_sks_studio_edit(anim_edit("nod")));
        assert_eq!(ed.line_text_no_newline(6), "lh an nod \"你好\"");
        assert!(ed.apply_sks_studio_edit(pose_edit("pose")));
        assert_eq!(ed.line_text_no_newline(6), "lh at pose an nod \"你好\"");

        // 7. 纯旁白行/scene/label 行在无 char_id 且无同块 show 时返回 false
        ed.goto_line(8);
        assert!(!ed.apply_sks_studio_edit(pose_edit("pose")));
        assert_eq!(ed.line_text_no_newline(7), "\"纯旁白行\"");

        ed.goto_line(9);
        assert!(!ed.apply_sks_studio_edit(pose_edit("pose")));
        assert_eq!(ed.line_text_no_newline(8), "scene room_day");
    }

    #[test]
    fn sks_studio_edit_pose_and_animation_anchor_and_explicit_non_speaker() {
        let mut ed = RpyCodeEditor::new();
        let src = concat!(
            "label start\n",
            "scene room_day\n",
            "show yk pose1 normal at left\n",
            "lh pose1 happy --blush \"今天天气真好！\"\n",
            "show aru pose1 calm\n",
            "\"微风吹过教室。\"\n",
            "\"另一句旁白。\"\n",
        );
        ed.load_from_str(None, Some("GameScript/labels/s_mod.sks".into()), src);

        // 1. 光标停在 scene 行（命令区）且未显式指定角色 -> 自动锚定到下方说话人 lh 对白行并附在差分后面
        ed.goto_line(2);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchPose {
            pose_id: "right".into(),
            char_id: Some("lh".into()),
            aliases: vec!["lh".into()],
            attrs: vec!["pose1".into(), "happy".into()],
            explicit_char: false,
        }));
        assert_eq!(
            ed.line_text_no_newline(3),
            "lh pose1 happy --blush at right \"今天天气真好！\""
        );
        // 紧接着插动画：仍插在 lh 差分与站位后面，不插入新的 show
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchAnimation {
            anim_name: "bounce".into(),
            char_id: Some("lh".into()),
            aliases: vec!["lh".into()],
            attrs: vec!["pose1".into(), "happy".into()],
            default_pos: Some("pose".into()),
            explicit_char: false,
        }));
        assert_eq!(
            ed.line_text_no_newline(3),
            "lh pose1 happy --blush at right an bounce \"今天天气真好！\""
        );

        // 2. 光标停在 lh 说话行，但用户显式选中了非说话人 yk -> 改写同块内 `show yk`，绝不破坏 lh 的对白
        ed.goto_line(4);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchAnimation {
            anim_name: "nod".into(),
            char_id: Some("yk".into()),
            aliases: vec!["yk".into()],
            attrs: vec!["pose1".into(), "normal".into()],
            default_pos: Some("left".into()),
            explicit_char: true,
        }));
        assert_eq!(
            ed.line_text_no_newline(2),
            "show yk pose1 normal at left an nod"
        );
        assert_eq!(
            ed.line_text_no_newline(3),
            "lh pose1 happy --blush at right an bounce \"今天天气真好！\""
        );

        // 3. 光标停在旁白行且同演出块内已有 `show aru` -> 原地更新 `show aru` 而非再插一条新 show
        ed.goto_line(6);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchPose {
            pose_id: "close_up".into(),
            char_id: Some("aru".into()),
            aliases: vec!["aru".into()],
            attrs: vec!["pose1".into(), "calm".into()],
            explicit_char: false,
        }));
        assert_eq!(ed.line_text_no_newline(4), "show aru pose1 calm at close_up");
        assert_eq!(ed.line_text_no_newline(5), "\"微风吹过教室。\"");

        // 4. 光标停在另一句旁白行（前面无同块 show）-> 仅此时才前置插入一条 show
        ed.goto_line(7);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchAnimation {
            anim_name: "jump".into(),
            char_id: Some("aru".into()),
            aliases: vec!["aru".into()],
            attrs: vec!["pose1".into(), "calm".into()],
            default_pos: Some("pose".into()),
            explicit_char: false,
        }));
        assert_eq!(
            ed.line_text_no_newline(6),
            "show aru pose1 calm at pose an jump"
        );
        assert_eq!(ed.line_text_no_newline(7), "\"另一句旁白。\"");
        assert_eq!(ed.cursor_line_col().0, 8);
    }

    #[test]
    fn four_themes_and_custom_palette_drive_toolbar_without_light_bar_residue() {
        let mut text = TextEngine::new();
        let mut ed = RpyCodeEditor::new();
        ed.load_from_str(None, Some("labels/theme.sks".into()), "label start\n\"hello\"\n");
        let rect = [0.0, 0.0, 500.0, 140.0];

        // 1. Dark 与 MisarinDark 工具栏均为深色底（亮度 < 0.1），无浅色条残留
        for theme in [EditorTheme::Dark, EditorTheme::MisarinDark] {
            ed.set_theme(theme);
            let pal = ed.active_palette();
            assert!(
                rel_luminance(pal.toolbar_bg) < 0.1,
                "{theme:?} 工具栏应为深色底，避免浅色条残留"
            );
            let cmds = ed.render(rect, None, &mut text, [1.0, 1.0]);
            assert!(cmds.iter().any(|c| matches!(
                c,
                UiDrawCommand::Quad { rect: r, color, .. }
                    if *r == [0.0, 0.0, 500.0, TOOLBAR_H] && *color == pal.toolbar_bg
            )));
        }

        // 2. MisarinLight 全部 token 颜色在浅底上满足 WCAG AA (>= 4.5) 对比度
        let misarin_light_pal = EditorPalette::for_theme(EditorTheme::MisarinLight);
        let ml_bg_lum = rel_luminance(misarin_light_pal.bg);
        for kind in [
            syntax::TokenKind::Plain,
            syntax::TokenKind::Keyword,
            syntax::TokenKind::Directive,
            syntax::TokenKind::StringLit,
            syntax::TokenKind::Comment,
            syntax::TokenKind::Number,
            syntax::TokenKind::IdentifierGold,
            syntax::TokenKind::PythonDollar,
        ] {
            let c = kind.color_for(EditorTheme::MisarinLight);
            let contrast = (ml_bg_lum + 0.05) / (rel_luminance(c) + 0.05);
            assert!(
                contrast >= 4.5,
                "MisarinLight {kind:?} 对比度应 >= 4.5，实际 {contrast:.2}"
            );
        }

        // 3. set_custom_palette 覆盖生效，传入 None 恢复内置主题
        let mut custom = EditorPalette::for_theme(EditorTheme::Dark);
        custom.toolbar_bg = rgba(0x12, 0x34, 0x56, 1.0);
        ed.set_custom_palette(Some(custom));
        assert_eq!(ed.custom_palette(), Some(custom));
        let cmds_custom = ed.render(rect, None, &mut text, [1.0, 1.0]);
        assert!(cmds_custom.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect: r, color, .. }
                if *r == [0.0, 0.0, 500.0, TOOLBAR_H] && *color == custom.toolbar_bg
        )));
        ed.set_custom_palette(None);
        assert_eq!(ed.custom_palette(), None);
    }

    #[test]
    fn open_file_or_draft_preserves_dirty_buffer_and_undo_stack_across_switches() {
        let dir = std::env::temp_dir().join(format!(
            "saki_code_editor_draft_switch_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file_a = dir.join("a.sks");
        let file_b = dir.join("b.sks");
        fs::write(&file_a, "label a\n\"A原句\"\njump b\n").unwrap();
        fs::write(&file_b, "label b\n\"B原句\"\nreturn\n").unwrap();

        let mut ed = RpyCodeEditor::new();
        ed.open_file_or_draft(file_a.clone(), "a.sks".into()).unwrap();
        ed.goto_line(2);
        ed.insert_text("// 临时改动\n");
        assert!(ed.is_dirty());
        assert!(ed.is_rel_path_dirty("a.sks"));
        let edited_a = ed.text();

        // 切到 b.sks：应自动暂存 a.sks 的未保存草稿
        ed.open_file_or_draft(file_b.clone(), "b.sks".into()).unwrap();
        assert_eq!(ed.current_rel_path(), Some("b.sks"));
        assert!(!ed.is_dirty());
        assert!(ed.is_rel_path_dirty("a.sks"));
        assert!(!ed.is_rel_path_dirty("b.sks"));
        assert!(ed.text().contains("\"B原句\""));

        // 切回 a.sks：完整恢复未保存文本与 Undo 栈
        ed.open_file_or_draft(file_a.clone(), "a.sks".into()).unwrap();
        assert_eq!(ed.current_rel_path(), Some("a.sks"));
        assert!(ed.is_dirty());
        assert_eq!(ed.text(), edited_a);
        assert!(ed.can_undo());
        assert!(ed.undo());
        assert_eq!(ed.text(), "label a\n\"A原句\"\njump b\n");
        assert!(ed.redo());
        assert_eq!(ed.text(), edited_a);

        // 保存后清除脏状态
        assert!(ed.save().unwrap());
        assert!(!ed.is_dirty());
        assert!(!ed.is_rel_path_dirty("a.sks"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn studio_edit_switch_cg_rewrites_in_block_and_inserts_before_next_dialogue() {
        let dir = std::env::temp_dir().join(format!(
            "saki_code_editor_switch_cg_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cg_scene.sks");
        fs::write(
            &file,
            "label start\n\
             cg shincg9 1 with diss // 首张CG\n\
             aru \"第一句\"\n\
             aru \"第二句\"\n\
             cg cg001 pose:pose1 expression:3 an aru_cg_near_hold\n\
             aru \"第三句\"\n",
        )
        .unwrap();

        let mut ed = RpyCodeEditor::new();
        ed.open_file(file.clone(), "cg_scene.sks".into()).unwrap();

        // 1. 光标在第一句：向上替换同演出块内 cg 行并保留 with diss 与行内注释
        ed.goto_line(3);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchCg {
            cg_spec: "shincg9 2".into(),
        }));
        assert!(ed.text().contains("cg shincg9 2 with diss // 首张CG"));

        // 2. 光标在第二句：同演出块无 cg 行，前置插入新 cg 行而不覆盖第一句的 cg
        ed.goto_line(4);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchCg {
            cg_spec: "shincg9 4".into(),
        }));
        let text_after_insert = ed.text();
        let lines: Vec<&str> = text_after_insert.lines().collect();
        assert_eq!(lines[1], "cg shincg9 2 with diss // 首张CG");
        assert_eq!(lines[3], "cg shincg9 4");
        assert_eq!(lines[4], "aru \"第二句\"");

        // 3. 光标在第三句：替换 pose:/expression: 写法并保留尾部 an 动画修饰符
        ed.goto_line(7);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchCg {
            cg_spec: "cg001 4".into(),
        }));
        assert!(ed.text().contains("cg cg001 4 an aru_cg_near_hold"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sks_studio_edit_clear_layer1_for_no_expression_pose_and_set_dialogue_tag() {
        let dir = std::env::temp_dir().join(format!(
            "saki_code_editor_json_ext_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("scene.sks");
        fs::write(
            &file,
            "label start\n\
             show xk pose1 unhappy at cp2center\n\
             \"旁白句\"\n\
             xk pose1 unhappy \"第一句\"\n\
             me \"（身体好重……）/jp /\" sad // 情绪注释\n\
             \"为了不要走向灭亡……\" if flag true\n\
             me pose1 surprised \"那个，我的意思是……\" dense_fast_happy\n",
        )
        .unwrap();

        let mut ed = RpyCodeEditor::new();
        ed.open_file(file.clone(), "scene.sks".into()).unwrap();

        // 1a. 锚定旁白行且上方同块有 `show xk pose1 unhappy at cp2center`，切到无表情 pose4（clear_layer1 = true）应剥离旧 unhappy
        ed.goto_line(3);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchExpression {
            char_id: "xk".into(),
            aliases: vec!["shioke".into()],
            pose: Some("pose4".into()),
            expr_layer1: None,
            clear_layer1: true,
            expr_layer2: None,
            clear_layer2: false,
            default_pos: Some("cp2center".into()),
        }));
        assert_eq!(ed.line_text_no_newline(1), "show xk pose4 at cp2center");

        // 1b. 锚定 `xk pose1 unhappy "第一句"` 原地切到无表情 pose4（clear_layer1 = true）应剥离旧 unhappy
        ed.goto_line(4);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchExpression {
            char_id: "xk".into(),
            aliases: vec!["shioke".into()],
            pose: Some("pose4".into()),
            expr_layer1: None,
            clear_layer1: true,
            expr_layer2: None,
            clear_layer2: false,
            default_pos: Some("cp2center".into()),
        }));
        assert_eq!(ed.line_text_no_newline(3), "xk pose4 \"第一句\"");

        let managed: Vec<String> = vec![
            "fuzu",
            "happy",
            "sad",
            "anxious",
            "fuzu_then_avert",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let midline = vec!["fuzu_then_avert".to_string()];

        // 2. 替换主角行尾标签并保留多语言文本与行内注释
        ed.goto_line(5);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SetDialogueTag {
            tag: Some("happy".into()),
            managed_tags: managed.clone(),
            preserve_dense_fast_prefix: true,
            midline_switch_tags: midline.clone(),
        }));
        assert_eq!(
            ed.line_text_no_newline(4),
            "me \"（身体好重……）/jp /\" happy // 情绪注释"
        );

        // 3. 清除主角行尾标签
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SetDialogueTag {
            tag: None,
            managed_tags: managed.clone(),
            preserve_dense_fast_prefix: true,
            midline_switch_tags: midline.clone(),
        }));
        assert_eq!(
            ed.line_text_no_newline(4),
            "me \"（身体好重……）/jp /\" // 情绪注释"
        );

        // 4. 旁白行追加主角标签且保留末尾 `if flag true` 条件
        ed.goto_line(6);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SetDialogueTag {
            tag: Some("anxious".into()),
            managed_tags: managed.clone(),
            preserve_dense_fast_prefix: true,
            midline_switch_tags: midline.clone(),
        }));
        assert_eq!(
            ed.line_text_no_newline(5),
            "\"为了不要走向灭亡……\" anxious if flag true"
        );

        // 5. 复合 `dense_fast_happy` 保留 `dense_fast_` 前缀切为 `dense_fast_sad`
        ed.goto_line(7);
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SetDialogueTag {
            tag: Some("sad".into()),
            managed_tags: managed.clone(),
            preserve_dense_fast_prefix: true,
            midline_switch_tags: midline.clone(),
        }));
        assert_eq!(
            ed.line_text_no_newline(6),
            "me pose1 surprised \"那个，我的意思是……\" dense_fast_sad"
        );

        // 6. 复合 `dense_fast_sad` 切为行中变脸 `fuzu_then_avert` 时自动拆为 `dense_fast fuzu_then_avert`
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SetDialogueTag {
            tag: Some("fuzu_then_avert".into()),
            managed_tags: managed.clone(),
            preserve_dense_fast_prefix: true,
            midline_switch_tags: midline.clone(),
        }));
        assert_eq!(
            ed.line_text_no_newline(6),
            "me pose1 surprised \"那个，我的意思是……\" dense_fast fuzu_then_avert"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sks_studio_edit_switch_sound_insert_replace_loop_and_stop() {
        let mut ed = RpyCodeEditor::new();
        let src = "label start\nplay sound old_prev\n\"上一句\"\n\"当前句\"\n";
        ed.load_from_str(None, Some("GameScript/labels/start.sks".into()), src);
        ed.goto_line(4);

        // 1. 当前块无音效指令 -> 前插 play sound door_open，不触碰上一句的 old_prev
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchSound {
            sound_name: Some("door_open".into()),
            looping: false,
        }));
        assert_eq!(ed.line_text_no_newline(1), "play sound old_prev");
        assert_eq!(ed.line_text_no_newline(3), "play sound door_open");
        assert_eq!(ed.cursor_line_col().0, 5);

        // 2. 同演出块内切换为循环音效 -> 原地替换
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchSound {
            sound_name: Some("rain".into()),
            looping: true,
        }));
        assert_eq!(ed.line_text_no_newline(3), "play sound rain loop");
        assert_eq!(ed.cursor_line_col().0, 5);

        // 3. 切换为 None -> 原地替换为 stop sound
        assert!(ed.apply_sks_studio_edit(SksStudioEdit::SwitchSound {
            sound_name: None,
            looping: false,
        }));
        assert_eq!(ed.line_text_no_newline(3), "stop sound");
        assert_eq!(ed.cursor_line_col().0, 5);
    }
}
