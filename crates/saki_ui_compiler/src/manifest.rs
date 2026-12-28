//! 编译与烘焙后的 UI 清单 IR（紧凑二进制 `ui_baked/ui_manifest.sakiui` 与向后兼容旧版 `ui_manifest.json`）。
//! 由 `saki_ui_compiler` 产出，由 `saki_ui_native` 零浏览器直接加载绘制。

use std::collections::HashMap;
use std::io::{Read, Write};

use anyhow::{Context, Result, anyhow, bail};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use serde::{Deserialize, Serialize};

pub const UI_MANIFEST_COMPACT_FILE: &str = "ui_manifest.sakiui";
pub const UI_MANIFEST_LEGACY_JSON_FILE: &str = "ui_manifest.json";
pub const SAKI_UI_IR_MAGIC: &[u8; 8] = b"SAKIUI01";
/// 当前 UI 清单 IR 的元数据版本：
/// - `1`: 初始 `SAKIUI01`（不含 bits 46..=52 排版元数据）
/// - `2`: 包含 bits 46..=52（`text_ellipsis`、`width_auto`、`width_fixed`、`height_fixed`、`out_of_flow`、`right_anchored`、`center_anchored`）
/// - `3`: 修正未定高可换行块级文本与对白/打字机节点的 `v_center` 烘焙语义，避免单行占位文本误判为禁换行缩字
/// 每次向 `UiManifest` / `NodeVisualStyle` 新增影响排版或渲染的烘焙元数据时，必须递增该常量，
/// 使所有增量烘焙入口自动重烘旧项目。
pub const UI_MANIFEST_CURRENT_VERSION: u32 = 3;

const MAX_UNCOMPRESSED_LEN: usize = 64 * 1024 * 1024;
const MAX_NODE_DEPTH: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiManifest {
    pub version: u32,
    pub canvas: [u32; 2],
    pub source_hash: String,
    pub baked_with_chrome: bool,
    pub fonts: Vec<FontAsset>,
    pub screens: Vec<CompiledScreen>,
}

impl UiManifest {
    /// 判断当前已烘焙清单是否需要重新烘焙：
    /// - 源码哈希变化时始终重烘；
    /// - 源码未变但本地可用 Chrome 时，若清单版本落后于 `UI_MANIFEST_CURRENT_VERSION` 或此前非 Chrome 烘焙，自动重烘补齐元数据；
    /// - 源码未变且本地无 Chrome 时，绝不用静态兜底覆盖已有的 Chrome 烘焙清单。
    pub fn needs_rebake(&self, source_hash: &str, chrome_available: bool) -> bool {
        if self.source_hash != source_hash {
            return true;
        }
        if chrome_available {
            self.version < UI_MANIFEST_CURRENT_VERSION || !self.baked_with_chrome
        } else {
            !self.baked_with_chrome && self.version < UI_MANIFEST_CURRENT_VERSION
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FontAsset {
    pub family: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledScreen {
    pub id: String,
    pub source_file: String,
    pub nodes: Vec<CompiledNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledNode {
    pub id: String,
    pub tag: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<String>,
    /// 基于 1280x720 虚拟坐标的 `[x, y, w, h]`
    pub rect: [f32; 4],
    #[serde(default, skip_serializing_if = "is_default_visual_style")]
    pub style: NodeVisualStyle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_src: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baked_skin: Option<BakedSkinSpec>,
    #[serde(default, skip_serializing_if = "is_default_binding")]
    pub binding: NodeBinding,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<CompiledNode>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BakedSkinSpec {
    pub normal_png: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hover_png: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_png: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask_png: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice9: Option<[f32; 4]>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub widget: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_hook: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anim: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub particles: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub backdrop_blur: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeVisualStyle {
    #[serde(skip_serializing_if = "is_zero_f32x4")]
    pub background: [f32; 4],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hover_background: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_background: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "is_zero_f32x4")]
    pub border_color: [f32; 4],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hover_border_color: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_border_color: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "is_zero_f32")]
    pub border_width: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_border_width: Option<f32>,
    #[serde(skip_serializing_if = "is_zero_f32")]
    pub border_top_width: f32,
    #[serde(skip_serializing_if = "is_zero_f32x4")]
    pub border_top_color: [f32; 4],
    #[serde(skip_serializing_if = "is_zero_f32")]
    pub border_right_width: f32,
    #[serde(skip_serializing_if = "is_zero_f32x4")]
    pub border_right_color: [f32; 4],
    #[serde(skip_serializing_if = "is_zero_f32")]
    pub border_bottom_width: f32,
    #[serde(skip_serializing_if = "is_zero_f32x4")]
    pub border_bottom_color: [f32; 4],
    #[serde(skip_serializing_if = "is_zero_f32")]
    pub border_left_width: f32,
    #[serde(skip_serializing_if = "is_zero_f32x4")]
    pub border_left_color: [f32; 4],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_border_bottom_width: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_border_bottom_color: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "is_zero_f32")]
    pub border_radius: f32,
    #[serde(skip_serializing_if = "is_default_color")]
    pub color: [f32; 4],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hover_color: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_color: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub font_family: String,
    #[serde(skip_serializing_if = "is_default_font_size")]
    pub font_size: f32,
    #[serde(skip_serializing_if = "is_default_font_weight")]
    pub font_weight: u16,
    #[serde(skip_serializing_if = "is_default_line_height")]
    pub line_height: f32,
    #[serde(skip_serializing_if = "is_zero_f32")]
    pub letter_spacing: f32,
    #[serde(skip_serializing_if = "is_default_text_align")]
    pub text_align: String, // left | center | right
    #[serde(skip_serializing_if = "is_default_opacity")]
    pub opacity: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_opacity: Option<f32>,
    #[serde(skip_serializing_if = "is_zero_f32x4")]
    pub padding: [f32; 4], // top, right, bottom, left
    #[serde(skip_serializing_if = "is_zero_i32")]
    pub z_index: i32,
    #[serde(skip_serializing_if = "is_false")]
    pub overflow_scroll: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub overflow_hidden: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub pointer_events_none: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_glow: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hover_text_glow: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_text_glow: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hover_glow: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_glow: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "is_zero_f32x2")]
    pub hover_translate: [f32; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hover_underline: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent_bar_left: Option<[f32; 4]>,
    #[serde(skip_serializing_if = "is_false")]
    pub no_wrap: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub v_center: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub text_ellipsis: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub width_auto: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub width_fixed: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub height_fixed: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub out_of_flow: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub right_anchored: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub center_anchored: bool,
}

const DEFAULT_COLOR: [f32; 4] = [0.95, 0.95, 0.97, 1.0];
const DEFAULT_FONT_SIZE: f32 = 16.0;
const DEFAULT_FONT_WEIGHT: u16 = 400;
const DEFAULT_LINE_HEIGHT: f32 = 1.5;
const DEFAULT_TEXT_ALIGN: &str = "left";
const DEFAULT_OPACITY: f32 = 1.0;

impl Default for NodeVisualStyle {
    fn default() -> Self {
        Self {
            background: [0.0, 0.0, 0.0, 0.0],
            hover_background: None,
            active_background: None,
            border_color: [0.0, 0.0, 0.0, 0.0],
            hover_border_color: None,
            active_border_color: None,
            border_width: 0.0,
            active_border_width: None,
            border_top_width: 0.0,
            border_top_color: [0.0, 0.0, 0.0, 0.0],
            border_right_width: 0.0,
            border_right_color: [0.0, 0.0, 0.0, 0.0],
            border_bottom_width: 0.0,
            border_bottom_color: [0.0, 0.0, 0.0, 0.0],
            border_left_width: 0.0,
            border_left_color: [0.0, 0.0, 0.0, 0.0],
            active_border_bottom_width: None,
            active_border_bottom_color: None,
            border_radius: 0.0,
            color: DEFAULT_COLOR,
            hover_color: None,
            active_color: None,
            font_family: String::new(),
            font_size: DEFAULT_FONT_SIZE,
            font_weight: DEFAULT_FONT_WEIGHT,
            line_height: DEFAULT_LINE_HEIGHT,
            letter_spacing: 0.0,
            text_align: DEFAULT_TEXT_ALIGN.into(),
            opacity: DEFAULT_OPACITY,
            active_opacity: None,
            padding: [0.0; 4],
            z_index: 0,
            overflow_scroll: false,
            overflow_hidden: false,
            pointer_events_none: false,
            text_glow: None,
            hover_text_glow: None,
            active_text_glow: None,
            hover_glow: None,
            active_glow: None,
            hover_translate: [0.0, 0.0],
            hover_underline: None,
            background_image: None,
            accent_bar_left: None,
            no_wrap: false,
            v_center: false,
            text_ellipsis: false,
            width_auto: false,
            width_fixed: false,
            height_fixed: false,
            out_of_flow: false,
            right_anchored: false,
            center_anchored: false,
        }
    }
}

#[inline]
fn f32_eq_bits(a: f32, b: f32) -> bool {
    a.to_bits() == b.to_bits()
}

#[inline]
fn f32_arr_eq_bits<const N: usize>(a: &[f32; N], b: &[f32; N]) -> bool {
    a.iter().zip(b.iter()).all(|(x, y)| f32_eq_bits(*x, *y))
}

#[inline]
fn is_false(v: &bool) -> bool {
    !*v
}

#[inline]
fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

#[inline]
fn is_zero_f32(v: &f32) -> bool {
    f32_eq_bits(*v, 0.0)
}

#[inline]
fn is_zero_f32x2(v: &[f32; 2]) -> bool {
    f32_arr_eq_bits(v, &[0.0, 0.0])
}

#[inline]
fn is_zero_f32x4(v: &[f32; 4]) -> bool {
    f32_arr_eq_bits(v, &[0.0; 4])
}

#[inline]
fn is_default_color(v: &[f32; 4]) -> bool {
    f32_arr_eq_bits(v, &DEFAULT_COLOR)
}

#[inline]
fn is_default_font_size(v: &f32) -> bool {
    f32_eq_bits(*v, DEFAULT_FONT_SIZE)
}

#[inline]
fn is_default_font_weight(v: &u16) -> bool {
    *v == DEFAULT_FONT_WEIGHT
}

#[inline]
fn is_default_line_height(v: &f32) -> bool {
    f32_eq_bits(*v, DEFAULT_LINE_HEIGHT)
}

#[inline]
fn is_default_text_align(v: &String) -> bool {
    v == DEFAULT_TEXT_ALIGN
}

#[inline]
fn is_default_opacity(v: &f32) -> bool {
    f32_eq_bits(*v, DEFAULT_OPACITY)
}

fn is_default_binding(b: &NodeBinding) -> bool {
    b.bind.is_none()
        && b.visible.is_none()
        && b.selected.is_none()
        && b.action.is_none()
        && b.widget.is_none()
        && b.model.is_none()
        && b.for_source.is_none()
        && b.custom_hook.is_none()
        && b.part.is_none()
        && b.anim.is_none()
        && b.particles.is_none()
        && !b.backdrop_blur
        && b.placeholder.is_none()
}

fn is_default_visual_style(s: &NodeVisualStyle) -> bool {
    style_diff_mask(s) == 0
}

// ============================================================================
// 紧凑二进制 UI IR (`SAKIUI01`) 编解码
// ============================================================================

const STYLE_BIT_BACKGROUND: u64 = 1 << 0;
const STYLE_BIT_HOVER_BACKGROUND: u64 = 1 << 1;
const STYLE_BIT_ACTIVE_BACKGROUND: u64 = 1 << 2;
const STYLE_BIT_BORDER_COLOR: u64 = 1 << 3;
const STYLE_BIT_HOVER_BORDER_COLOR: u64 = 1 << 4;
const STYLE_BIT_ACTIVE_BORDER_COLOR: u64 = 1 << 5;
const STYLE_BIT_BORDER_WIDTH: u64 = 1 << 6;
const STYLE_BIT_ACTIVE_BORDER_WIDTH: u64 = 1 << 7;
const STYLE_BIT_BORDER_TOP_WIDTH: u64 = 1 << 8;
const STYLE_BIT_BORDER_TOP_COLOR: u64 = 1 << 9;
const STYLE_BIT_BORDER_RIGHT_WIDTH: u64 = 1 << 10;
const STYLE_BIT_BORDER_RIGHT_COLOR: u64 = 1 << 11;
const STYLE_BIT_BORDER_BOTTOM_WIDTH: u64 = 1 << 12;
const STYLE_BIT_BORDER_BOTTOM_COLOR: u64 = 1 << 13;
const STYLE_BIT_BORDER_LEFT_WIDTH: u64 = 1 << 14;
const STYLE_BIT_BORDER_LEFT_COLOR: u64 = 1 << 15;
const STYLE_BIT_ACTIVE_BORDER_BOTTOM_WIDTH: u64 = 1 << 16;
const STYLE_BIT_ACTIVE_BORDER_BOTTOM_COLOR: u64 = 1 << 17;
const STYLE_BIT_BORDER_RADIUS: u64 = 1 << 18;
const STYLE_BIT_COLOR: u64 = 1 << 19;
const STYLE_BIT_HOVER_COLOR: u64 = 1 << 20;
const STYLE_BIT_ACTIVE_COLOR: u64 = 1 << 21;
const STYLE_BIT_FONT_FAMILY: u64 = 1 << 22;
const STYLE_BIT_FONT_SIZE: u64 = 1 << 23;
const STYLE_BIT_FONT_WEIGHT: u64 = 1 << 24;
const STYLE_BIT_LINE_HEIGHT: u64 = 1 << 25;
const STYLE_BIT_LETTER_SPACING: u64 = 1 << 26;
const STYLE_BIT_TEXT_ALIGN: u64 = 1 << 27;
const STYLE_BIT_OPACITY: u64 = 1 << 28;
const STYLE_BIT_ACTIVE_OPACITY: u64 = 1 << 29;
const STYLE_BIT_PADDING: u64 = 1 << 30;
const STYLE_BIT_Z_INDEX: u64 = 1 << 31;
const STYLE_BIT_OVERFLOW_SCROLL: u64 = 1 << 32;
const STYLE_BIT_POINTER_EVENTS_NONE: u64 = 1 << 33;
const STYLE_BIT_TEXT_GLOW: u64 = 1 << 34;
const STYLE_BIT_HOVER_TEXT_GLOW: u64 = 1 << 35;
const STYLE_BIT_ACTIVE_TEXT_GLOW: u64 = 1 << 36;
const STYLE_BIT_HOVER_GLOW: u64 = 1 << 37;
const STYLE_BIT_ACTIVE_GLOW: u64 = 1 << 38;
const STYLE_BIT_HOVER_TRANSLATE: u64 = 1 << 39;
const STYLE_BIT_HOVER_UNDERLINE: u64 = 1 << 40;
const STYLE_BIT_BACKGROUND_IMAGE: u64 = 1 << 41;
const STYLE_BIT_ACCENT_BAR_LEFT: u64 = 1 << 42;
const STYLE_BIT_NO_WRAP: u64 = 1 << 43;
const STYLE_BIT_V_CENTER: u64 = 1 << 44;
const STYLE_BIT_OVERFLOW_HIDDEN: u64 = 1 << 45;
const STYLE_BIT_TEXT_ELLIPSIS: u64 = 1 << 46;
const STYLE_BIT_WIDTH_AUTO: u64 = 1 << 47;
const STYLE_BIT_WIDTH_FIXED: u64 = 1 << 48;
const STYLE_BIT_HEIGHT_FIXED: u64 = 1 << 49;
const STYLE_BIT_OUT_OF_FLOW: u64 = 1 << 50;
const STYLE_BIT_RIGHT_ANCHORED: u64 = 1 << 51;
const STYLE_BIT_CENTER_ANCHORED: u64 = 1 << 52;

const NODE_FLAG_CLASSES: u8 = 1 << 0;
const NODE_FLAG_STATIC_TEXT: u8 = 1 << 1;
const NODE_FLAG_IMAGE_SRC: u8 = 1 << 2;
const NODE_FLAG_BAKED_SKIN: u8 = 1 << 3;
const NODE_FLAG_BINDING: u8 = 1 << 4;
const NODE_FLAG_CHILDREN: u8 = 1 << 5;

const SKIN_FLAG_NORMAL_PNG: u8 = 1 << 0;
const SKIN_FLAG_HOVER_PNG: u8 = 1 << 1;
const SKIN_FLAG_ACTIVE_PNG: u8 = 1 << 2;
const SKIN_FLAG_MASK_PNG: u8 = 1 << 3;
const SKIN_FLAG_SLICE9: u8 = 1 << 4;

const BIND_BIT_BIND: u16 = 1 << 0;
const BIND_BIT_VISIBLE: u16 = 1 << 1;
const BIND_BIT_SELECTED: u16 = 1 << 2;
const BIND_BIT_ACTION: u16 = 1 << 3;
const BIND_BIT_WIDGET: u16 = 1 << 4;
const BIND_BIT_MODEL: u16 = 1 << 5;
const BIND_BIT_FOR_SOURCE: u16 = 1 << 6;
const BIND_BIT_CUSTOM_HOOK: u16 = 1 << 7;
const BIND_BIT_PART: u16 = 1 << 8;
const BIND_BIT_ANIM: u16 = 1 << 9;
const BIND_BIT_PARTICLES: u16 = 1 << 10;
const BIND_BIT_BACKDROP_BLUR: u16 = 1 << 11;
const BIND_BIT_PLACEHOLDER: u16 = 1 << 12;

fn style_diff_mask(s: &NodeVisualStyle) -> u64 {
    let mut mask = 0u64;
    if !is_zero_f32x4(&s.background) {
        mask |= STYLE_BIT_BACKGROUND;
    }
    if s.hover_background.is_some() {
        mask |= STYLE_BIT_HOVER_BACKGROUND;
    }
    if s.active_background.is_some() {
        mask |= STYLE_BIT_ACTIVE_BACKGROUND;
    }
    if !is_zero_f32x4(&s.border_color) {
        mask |= STYLE_BIT_BORDER_COLOR;
    }
    if s.hover_border_color.is_some() {
        mask |= STYLE_BIT_HOVER_BORDER_COLOR;
    }
    if s.active_border_color.is_some() {
        mask |= STYLE_BIT_ACTIVE_BORDER_COLOR;
    }
    if !is_zero_f32(&s.border_width) {
        mask |= STYLE_BIT_BORDER_WIDTH;
    }
    if s.active_border_width.is_some() {
        mask |= STYLE_BIT_ACTIVE_BORDER_WIDTH;
    }
    if !is_zero_f32(&s.border_top_width) {
        mask |= STYLE_BIT_BORDER_TOP_WIDTH;
    }
    if !is_zero_f32x4(&s.border_top_color) {
        mask |= STYLE_BIT_BORDER_TOP_COLOR;
    }
    if !is_zero_f32(&s.border_right_width) {
        mask |= STYLE_BIT_BORDER_RIGHT_WIDTH;
    }
    if !is_zero_f32x4(&s.border_right_color) {
        mask |= STYLE_BIT_BORDER_RIGHT_COLOR;
    }
    if !is_zero_f32(&s.border_bottom_width) {
        mask |= STYLE_BIT_BORDER_BOTTOM_WIDTH;
    }
    if !is_zero_f32x4(&s.border_bottom_color) {
        mask |= STYLE_BIT_BORDER_BOTTOM_COLOR;
    }
    if !is_zero_f32(&s.border_left_width) {
        mask |= STYLE_BIT_BORDER_LEFT_WIDTH;
    }
    if !is_zero_f32x4(&s.border_left_color) {
        mask |= STYLE_BIT_BORDER_LEFT_COLOR;
    }
    if s.active_border_bottom_width.is_some() {
        mask |= STYLE_BIT_ACTIVE_BORDER_BOTTOM_WIDTH;
    }
    if s.active_border_bottom_color.is_some() {
        mask |= STYLE_BIT_ACTIVE_BORDER_BOTTOM_COLOR;
    }
    if !is_zero_f32(&s.border_radius) {
        mask |= STYLE_BIT_BORDER_RADIUS;
    }
    if !is_default_color(&s.color) {
        mask |= STYLE_BIT_COLOR;
    }
    if s.hover_color.is_some() {
        mask |= STYLE_BIT_HOVER_COLOR;
    }
    if s.active_color.is_some() {
        mask |= STYLE_BIT_ACTIVE_COLOR;
    }
    if !s.font_family.is_empty() {
        mask |= STYLE_BIT_FONT_FAMILY;
    }
    if !is_default_font_size(&s.font_size) {
        mask |= STYLE_BIT_FONT_SIZE;
    }
    if !is_default_font_weight(&s.font_weight) {
        mask |= STYLE_BIT_FONT_WEIGHT;
    }
    if !is_default_line_height(&s.line_height) {
        mask |= STYLE_BIT_LINE_HEIGHT;
    }
    if !is_zero_f32(&s.letter_spacing) {
        mask |= STYLE_BIT_LETTER_SPACING;
    }
    if !is_default_text_align(&s.text_align) {
        mask |= STYLE_BIT_TEXT_ALIGN;
    }
    if !is_default_opacity(&s.opacity) {
        mask |= STYLE_BIT_OPACITY;
    }
    if s.active_opacity.is_some() {
        mask |= STYLE_BIT_ACTIVE_OPACITY;
    }
    if !is_zero_f32x4(&s.padding) {
        mask |= STYLE_BIT_PADDING;
    }
    if s.z_index != 0 {
        mask |= STYLE_BIT_Z_INDEX;
    }
    if s.overflow_scroll {
        mask |= STYLE_BIT_OVERFLOW_SCROLL;
    }
    if s.overflow_hidden {
        mask |= STYLE_BIT_OVERFLOW_HIDDEN;
    }
    if s.pointer_events_none {
        mask |= STYLE_BIT_POINTER_EVENTS_NONE;
    }
    if s.text_glow.is_some() {
        mask |= STYLE_BIT_TEXT_GLOW;
    }
    if s.hover_text_glow.is_some() {
        mask |= STYLE_BIT_HOVER_TEXT_GLOW;
    }
    if s.active_text_glow.is_some() {
        mask |= STYLE_BIT_ACTIVE_TEXT_GLOW;
    }
    if s.hover_glow.is_some() {
        mask |= STYLE_BIT_HOVER_GLOW;
    }
    if s.active_glow.is_some() {
        mask |= STYLE_BIT_ACTIVE_GLOW;
    }
    if !is_zero_f32x2(&s.hover_translate) {
        mask |= STYLE_BIT_HOVER_TRANSLATE;
    }
    if s.hover_underline.is_some() {
        mask |= STYLE_BIT_HOVER_UNDERLINE;
    }
    if s.background_image.is_some() {
        mask |= STYLE_BIT_BACKGROUND_IMAGE;
    }
    if s.accent_bar_left.is_some() {
        mask |= STYLE_BIT_ACCENT_BAR_LEFT;
    }
    if s.no_wrap {
        mask |= STYLE_BIT_NO_WRAP;
    }
    if s.v_center {
        mask |= STYLE_BIT_V_CENTER;
    }
    if s.text_ellipsis {
        mask |= STYLE_BIT_TEXT_ELLIPSIS;
    }
    if s.width_auto {
        mask |= STYLE_BIT_WIDTH_AUTO;
    }
    if s.width_fixed {
        mask |= STYLE_BIT_WIDTH_FIXED;
    }
    if s.height_fixed {
        mask |= STYLE_BIT_HEIGHT_FIXED;
    }
    if s.out_of_flow {
        mask |= STYLE_BIT_OUT_OF_FLOW;
    }
    if s.right_anchored {
        mask |= STYLE_BIT_RIGHT_ANCHORED;
    }
    if s.center_anchored {
        mask |= STYLE_BIT_CENTER_ANCHORED;
    }
    mask
}

#[inline]
fn write_varint(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

#[inline]
fn write_i32_varint(buf: &mut Vec<u8>, v: i32) {
    let zz = ((v << 1) ^ (v >> 31)) as u32;
    write_varint(buf, zz as u64);
}

#[inline]
fn write_f32(buf: &mut Vec<u8>, v: f32) {
    buf.extend_from_slice(&v.to_bits().to_le_bytes());
}

#[inline]
fn write_f32_arr<const N: usize>(buf: &mut Vec<u8>, arr: [f32; N]) {
    for v in arr {
        write_f32(buf, v);
    }
}

struct BinReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| anyhow!("SAKIUI01 偏移溢出"))?;
        if end > self.data.len() {
            bail!("SAKIUI01 数据截断: 需要 {n} 字节，仅剩 {} 字节", self.data.len() - self.pos);
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u16_le(&mut self) -> Result<u16> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32_le(&mut self) -> Result<u32> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_varint(&mut self) -> Result<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        for _ in 0..10 {
            let b = self.read_u8()?;
            out |= ((b & 0x7F) as u64)
                .checked_shl(shift)
                .ok_or_else(|| anyhow!("SAKIUI01 varint 溢出"))?;
            if (b & 0x80) == 0 {
                return Ok(out);
            }
            shift += 7;
        }
        bail!("SAKIUI01 varint 超过 10 字节")
    }

    fn read_usize_varint(&mut self) -> Result<usize> {
        let v = self.read_varint()?;
        usize::try_from(v).map_err(|_| anyhow!("SAKIUI01 长度超出平台 usize 上限"))
    }

    fn read_i32_varint(&mut self) -> Result<i32> {
        let zz = u32::try_from(self.read_varint()?)
            .map_err(|_| anyhow!("SAKIUI01 i32 varint 溢出"))?;
        Ok(((zz >> 1) as i32) ^ -((zz & 1) as i32))
    }

    fn read_f32(&mut self) -> Result<f32> {
        Ok(f32::from_bits(self.read_u32_le()?))
    }

    fn read_f32_arr<const N: usize>(&mut self) -> Result<[f32; N]> {
        let mut arr = [0.0f32; N];
        for slot in &mut arr {
            *slot = self.read_f32()?;
        }
        Ok(arr)
    }
}

#[derive(Default)]
struct StringInterner {
    strings: Vec<String>,
    index: HashMap<String, u32>,
}

impl StringInterner {
    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&idx) = self.index.get(s) {
            return idx;
        }
        let idx = self.strings.len() as u32;
        let owned = s.to_string();
        self.index.insert(owned.clone(), idx);
        self.strings.push(owned);
        idx
    }
}

#[derive(Default)]
struct StylePool {
    encoded_entries: Vec<Vec<u8>>,
    index: HashMap<Vec<u8>, u32>,
}

impl StylePool {
    fn intern(&mut self, style: &NodeVisualStyle, strings: &mut StringInterner) -> u32 {
        let encoded = encode_style_entry(style, strings);
        if let Some(&idx) = self.index.get(&encoded) {
            return idx;
        }
        let idx = self.encoded_entries.len() as u32;
        self.index.insert(encoded.clone(), idx);
        self.encoded_entries.push(encoded);
        idx
    }
}

fn encode_style_entry(s: &NodeVisualStyle, strings: &mut StringInterner) -> Vec<u8> {
    let mask = style_diff_mask(s);
    let mut out = Vec::with_capacity(32);
    write_varint(&mut out, mask);
    if (mask & STYLE_BIT_BACKGROUND) != 0 {
        write_f32_arr(&mut out, s.background);
    }
    if let Some(c) = s.hover_background {
        write_f32_arr(&mut out, c);
    }
    if let Some(c) = s.active_background {
        write_f32_arr(&mut out, c);
    }
    if (mask & STYLE_BIT_BORDER_COLOR) != 0 {
        write_f32_arr(&mut out, s.border_color);
    }
    if let Some(c) = s.hover_border_color {
        write_f32_arr(&mut out, c);
    }
    if let Some(c) = s.active_border_color {
        write_f32_arr(&mut out, c);
    }
    if (mask & STYLE_BIT_BORDER_WIDTH) != 0 {
        write_f32(&mut out, s.border_width);
    }
    if let Some(w) = s.active_border_width {
        write_f32(&mut out, w);
    }
    if (mask & STYLE_BIT_BORDER_TOP_WIDTH) != 0 {
        write_f32(&mut out, s.border_top_width);
    }
    if (mask & STYLE_BIT_BORDER_TOP_COLOR) != 0 {
        write_f32_arr(&mut out, s.border_top_color);
    }
    if (mask & STYLE_BIT_BORDER_RIGHT_WIDTH) != 0 {
        write_f32(&mut out, s.border_right_width);
    }
    if (mask & STYLE_BIT_BORDER_RIGHT_COLOR) != 0 {
        write_f32_arr(&mut out, s.border_right_color);
    }
    if (mask & STYLE_BIT_BORDER_BOTTOM_WIDTH) != 0 {
        write_f32(&mut out, s.border_bottom_width);
    }
    if (mask & STYLE_BIT_BORDER_BOTTOM_COLOR) != 0 {
        write_f32_arr(&mut out, s.border_bottom_color);
    }
    if (mask & STYLE_BIT_BORDER_LEFT_WIDTH) != 0 {
        write_f32(&mut out, s.border_left_width);
    }
    if (mask & STYLE_BIT_BORDER_LEFT_COLOR) != 0 {
        write_f32_arr(&mut out, s.border_left_color);
    }
    if let Some(w) = s.active_border_bottom_width {
        write_f32(&mut out, w);
    }
    if let Some(c) = s.active_border_bottom_color {
        write_f32_arr(&mut out, c);
    }
    if (mask & STYLE_BIT_BORDER_RADIUS) != 0 {
        write_f32(&mut out, s.border_radius);
    }
    if (mask & STYLE_BIT_COLOR) != 0 {
        write_f32_arr(&mut out, s.color);
    }
    if let Some(c) = s.hover_color {
        write_f32_arr(&mut out, c);
    }
    if let Some(c) = s.active_color {
        write_f32_arr(&mut out, c);
    }
    if (mask & STYLE_BIT_FONT_FAMILY) != 0 {
        let idx = strings.intern(&s.font_family);
        write_varint(&mut out, idx as u64);
    }
    if (mask & STYLE_BIT_FONT_SIZE) != 0 {
        write_f32(&mut out, s.font_size);
    }
    if (mask & STYLE_BIT_FONT_WEIGHT) != 0 {
        write_varint(&mut out, s.font_weight as u64);
    }
    if (mask & STYLE_BIT_LINE_HEIGHT) != 0 {
        write_f32(&mut out, s.line_height);
    }
    if (mask & STYLE_BIT_LETTER_SPACING) != 0 {
        write_f32(&mut out, s.letter_spacing);
    }
    if (mask & STYLE_BIT_TEXT_ALIGN) != 0 {
        let idx = strings.intern(&s.text_align);
        write_varint(&mut out, idx as u64);
    }
    if (mask & STYLE_BIT_OPACITY) != 0 {
        write_f32(&mut out, s.opacity);
    }
    if let Some(op) = s.active_opacity {
        write_f32(&mut out, op);
    }
    if (mask & STYLE_BIT_PADDING) != 0 {
        write_f32_arr(&mut out, s.padding);
    }
    if (mask & STYLE_BIT_Z_INDEX) != 0 {
        write_i32_varint(&mut out, s.z_index);
    }
    // STYLE_BIT_OVERFLOW_SCROLL / STYLE_BIT_POINTER_EVENTS_NONE 仅占掩码位，零额外负载字节
    if let Some(c) = s.text_glow {
        write_f32_arr(&mut out, c);
    }
    if let Some(c) = s.hover_text_glow {
        write_f32_arr(&mut out, c);
    }
    if let Some(c) = s.active_text_glow {
        write_f32_arr(&mut out, c);
    }
    if let Some(c) = s.hover_glow {
        write_f32_arr(&mut out, c);
    }
    if let Some(c) = s.active_glow {
        write_f32_arr(&mut out, c);
    }
    if (mask & STYLE_BIT_HOVER_TRANSLATE) != 0 {
        write_f32_arr(&mut out, s.hover_translate);
    }
    if let Some(c) = s.hover_underline {
        write_f32_arr(&mut out, c);
    }
    if let Some(ref bg_img) = s.background_image {
        let idx = strings.intern(bg_img);
        write_varint(&mut out, idx as u64);
    }
    if let Some(c) = s.accent_bar_left {
        write_f32_arr(&mut out, c);
    }
    // STYLE_BIT_NO_WRAP / STYLE_BIT_V_CENTER / STYLE_BIT_TEXT_ELLIPSIS / STYLE_BIT_WIDTH_AUTO /
    // STYLE_BIT_WIDTH_FIXED / STYLE_BIT_HEIGHT_FIXED / STYLE_BIT_OUT_OF_FLOW /
    // STYLE_BIT_RIGHT_ANCHORED / STYLE_BIT_CENTER_ANCHORED 仅占掩码位，零额外负载字节
    out
}

fn decode_style_entry(r: &mut BinReader<'_>, string_pool: &[String]) -> Result<NodeVisualStyle> {
    let mask = r.read_varint()?;
    let mut s = NodeVisualStyle::default();
    if (mask & STYLE_BIT_BACKGROUND) != 0 {
        s.background = r.read_f32_arr()?;
    }
    if (mask & STYLE_BIT_HOVER_BACKGROUND) != 0 {
        s.hover_background = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_ACTIVE_BACKGROUND) != 0 {
        s.active_background = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_BORDER_COLOR) != 0 {
        s.border_color = r.read_f32_arr()?;
    }
    if (mask & STYLE_BIT_HOVER_BORDER_COLOR) != 0 {
        s.hover_border_color = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_ACTIVE_BORDER_COLOR) != 0 {
        s.active_border_color = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_BORDER_WIDTH) != 0 {
        s.border_width = r.read_f32()?;
    }
    if (mask & STYLE_BIT_ACTIVE_BORDER_WIDTH) != 0 {
        s.active_border_width = Some(r.read_f32()?);
    }
    if (mask & STYLE_BIT_BORDER_TOP_WIDTH) != 0 {
        s.border_top_width = r.read_f32()?;
    }
    if (mask & STYLE_BIT_BORDER_TOP_COLOR) != 0 {
        s.border_top_color = r.read_f32_arr()?;
    }
    if (mask & STYLE_BIT_BORDER_RIGHT_WIDTH) != 0 {
        s.border_right_width = r.read_f32()?;
    }
    if (mask & STYLE_BIT_BORDER_RIGHT_COLOR) != 0 {
        s.border_right_color = r.read_f32_arr()?;
    }
    if (mask & STYLE_BIT_BORDER_BOTTOM_WIDTH) != 0 {
        s.border_bottom_width = r.read_f32()?;
    }
    if (mask & STYLE_BIT_BORDER_BOTTOM_COLOR) != 0 {
        s.border_bottom_color = r.read_f32_arr()?;
    }
    if (mask & STYLE_BIT_BORDER_LEFT_WIDTH) != 0 {
        s.border_left_width = r.read_f32()?;
    }
    if (mask & STYLE_BIT_BORDER_LEFT_COLOR) != 0 {
        s.border_left_color = r.read_f32_arr()?;
    }
    if (mask & STYLE_BIT_ACTIVE_BORDER_BOTTOM_WIDTH) != 0 {
        s.active_border_bottom_width = Some(r.read_f32()?);
    }
    if (mask & STYLE_BIT_ACTIVE_BORDER_BOTTOM_COLOR) != 0 {
        s.active_border_bottom_color = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_BORDER_RADIUS) != 0 {
        s.border_radius = r.read_f32()?;
    }
    if (mask & STYLE_BIT_COLOR) != 0 {
        s.color = r.read_f32_arr()?;
    }
    if (mask & STYLE_BIT_HOVER_COLOR) != 0 {
        s.hover_color = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_ACTIVE_COLOR) != 0 {
        s.active_color = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_FONT_FAMILY) != 0 {
        s.font_family = read_pool_string(r, string_pool)?;
    }
    if (mask & STYLE_BIT_FONT_SIZE) != 0 {
        s.font_size = r.read_f32()?;
    }
    if (mask & STYLE_BIT_FONT_WEIGHT) != 0 {
        s.font_weight = u16::try_from(r.read_varint()?)
            .map_err(|_| anyhow!("SAKIUI01 font_weight 溢出"))?;
    }
    if (mask & STYLE_BIT_LINE_HEIGHT) != 0 {
        s.line_height = r.read_f32()?;
    }
    if (mask & STYLE_BIT_LETTER_SPACING) != 0 {
        s.letter_spacing = r.read_f32()?;
    }
    if (mask & STYLE_BIT_TEXT_ALIGN) != 0 {
        s.text_align = read_pool_string(r, string_pool)?;
    }
    if (mask & STYLE_BIT_OPACITY) != 0 {
        s.opacity = r.read_f32()?;
    }
    if (mask & STYLE_BIT_ACTIVE_OPACITY) != 0 {
        s.active_opacity = Some(r.read_f32()?);
    }
    if (mask & STYLE_BIT_PADDING) != 0 {
        s.padding = r.read_f32_arr()?;
    }
    if (mask & STYLE_BIT_Z_INDEX) != 0 {
        s.z_index = r.read_i32_varint()?;
    }
    if (mask & STYLE_BIT_OVERFLOW_SCROLL) != 0 {
        s.overflow_scroll = true;
    }
    if (mask & STYLE_BIT_OVERFLOW_HIDDEN) != 0 {
        s.overflow_hidden = true;
    }
    if (mask & STYLE_BIT_POINTER_EVENTS_NONE) != 0 {
        s.pointer_events_none = true;
    }
    if (mask & STYLE_BIT_TEXT_GLOW) != 0 {
        s.text_glow = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_HOVER_TEXT_GLOW) != 0 {
        s.hover_text_glow = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_ACTIVE_TEXT_GLOW) != 0 {
        s.active_text_glow = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_HOVER_GLOW) != 0 {
        s.hover_glow = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_ACTIVE_GLOW) != 0 {
        s.active_glow = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_HOVER_TRANSLATE) != 0 {
        s.hover_translate = r.read_f32_arr()?;
    }
    if (mask & STYLE_BIT_HOVER_UNDERLINE) != 0 {
        s.hover_underline = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_BACKGROUND_IMAGE) != 0 {
        s.background_image = Some(read_pool_string(r, string_pool)?);
    }
    if (mask & STYLE_BIT_ACCENT_BAR_LEFT) != 0 {
        s.accent_bar_left = Some(r.read_f32_arr()?);
    }
    if (mask & STYLE_BIT_NO_WRAP) != 0 {
        s.no_wrap = true;
    }
    if (mask & STYLE_BIT_V_CENTER) != 0 {
        s.v_center = true;
    }
    if (mask & STYLE_BIT_TEXT_ELLIPSIS) != 0 {
        s.text_ellipsis = true;
    }
    if (mask & STYLE_BIT_WIDTH_AUTO) != 0 {
        s.width_auto = true;
    }
    if (mask & STYLE_BIT_WIDTH_FIXED) != 0 {
        s.width_fixed = true;
    }
    if (mask & STYLE_BIT_HEIGHT_FIXED) != 0 {
        s.height_fixed = true;
    }
    if (mask & STYLE_BIT_OUT_OF_FLOW) != 0 {
        s.out_of_flow = true;
    }
    if (mask & STYLE_BIT_RIGHT_ANCHORED) != 0 {
        s.right_anchored = true;
    }
    if (mask & STYLE_BIT_CENTER_ANCHORED) != 0 {
        s.center_anchored = true;
    }
    Ok(s)
}

fn read_pool_string(r: &mut BinReader<'_>, string_pool: &[String]) -> Result<String> {
    let idx = r.read_usize_varint()?;
    string_pool
        .get(idx)
        .cloned()
        .ok_or_else(|| anyhow!("SAKIUI01 字符串池索引越界: {idx} >= {}", string_pool.len()))
}

fn encode_node(
    buf: &mut Vec<u8>,
    node: &CompiledNode,
    strings: &mut StringInterner,
    styles: &mut StylePool,
) {
    let id_idx = strings.intern(&node.id);
    let tag_idx = strings.intern(&node.tag);
    write_varint(buf, id_idx as u64);
    write_varint(buf, tag_idx as u64);

    let mut flags = 0u8;
    if !node.classes.is_empty() {
        flags |= NODE_FLAG_CLASSES;
    }
    if node.static_text.is_some() {
        flags |= NODE_FLAG_STATIC_TEXT;
    }
    if node.image_src.is_some() {
        flags |= NODE_FLAG_IMAGE_SRC;
    }
    if node.baked_skin.is_some() {
        flags |= NODE_FLAG_BAKED_SKIN;
    }
    if !is_default_binding(&node.binding) {
        flags |= NODE_FLAG_BINDING;
    }
    if !node.children.is_empty() {
        flags |= NODE_FLAG_CHILDREN;
    }
    buf.push(flags);

    if !node.classes.is_empty() {
        write_varint(buf, node.classes.len() as u64);
        for cls in &node.classes {
            let idx = strings.intern(cls);
            write_varint(buf, idx as u64);
        }
    }

    write_f32_arr(buf, node.rect);
    let style_idx = styles.intern(&node.style, strings);
    write_varint(buf, style_idx as u64);

    if let Some(ref txt) = node.static_text {
        let idx = strings.intern(txt);
        write_varint(buf, idx as u64);
    }
    if let Some(ref src) = node.image_src {
        let idx = strings.intern(src);
        write_varint(buf, idx as u64);
    }
    if let Some(ref skin) = node.baked_skin {
        let mut smask = 0u8;
        if !skin.normal_png.is_empty() {
            smask |= SKIN_FLAG_NORMAL_PNG;
        }
        if skin.hover_png.is_some() {
            smask |= SKIN_FLAG_HOVER_PNG;
        }
        if skin.active_png.is_some() {
            smask |= SKIN_FLAG_ACTIVE_PNG;
        }
        if skin.mask_png.is_some() {
            smask |= SKIN_FLAG_MASK_PNG;
        }
        if skin.slice9.is_some() {
            smask |= SKIN_FLAG_SLICE9;
        }
        buf.push(smask);
        if !skin.normal_png.is_empty() {
            let idx = strings.intern(&skin.normal_png);
            write_varint(buf, idx as u64);
        }
        if let Some(ref s) = skin.hover_png {
            let idx = strings.intern(s);
            write_varint(buf, idx as u64);
        }
        if let Some(ref s) = skin.active_png {
            let idx = strings.intern(s);
            write_varint(buf, idx as u64);
        }
        if let Some(ref s) = skin.mask_png {
            let idx = strings.intern(s);
            write_varint(buf, idx as u64);
        }
        if let Some(slice9) = skin.slice9 {
            write_f32_arr(buf, slice9);
        }
    }
    if (flags & NODE_FLAG_BINDING) != 0 {
        let b = &node.binding;
        let mut bmask = 0u16;
        if b.bind.is_some() {
            bmask |= BIND_BIT_BIND;
        }
        if b.visible.is_some() {
            bmask |= BIND_BIT_VISIBLE;
        }
        if b.selected.is_some() {
            bmask |= BIND_BIT_SELECTED;
        }
        if b.action.is_some() {
            bmask |= BIND_BIT_ACTION;
        }
        if b.widget.is_some() {
            bmask |= BIND_BIT_WIDGET;
        }
        if b.model.is_some() {
            bmask |= BIND_BIT_MODEL;
        }
        if b.for_source.is_some() {
            bmask |= BIND_BIT_FOR_SOURCE;
        }
        if b.custom_hook.is_some() {
            bmask |= BIND_BIT_CUSTOM_HOOK;
        }
        if b.part.is_some() {
            bmask |= BIND_BIT_PART;
        }
        if b.anim.is_some() {
            bmask |= BIND_BIT_ANIM;
        }
        if b.particles.is_some() {
            bmask |= BIND_BIT_PARTICLES;
        }
        if b.backdrop_blur {
            bmask |= BIND_BIT_BACKDROP_BLUR;
        }
        if b.placeholder.is_some() {
            bmask |= BIND_BIT_PLACEHOLDER;
        }
        buf.extend_from_slice(&bmask.to_le_bytes());
        for opt in [
            &b.bind,
            &b.visible,
            &b.selected,
            &b.action,
            &b.widget,
            &b.model,
            &b.for_source,
            &b.custom_hook,
            &b.part,
            &b.anim,
            &b.particles,
            &b.placeholder,
        ] {
            if let Some(s) = opt {
                let idx = strings.intern(s);
                write_varint(buf, idx as u64);
            }
        }
    }
    if !node.children.is_empty() {
        write_varint(buf, node.children.len() as u64);
        for ch in &node.children {
            encode_node(buf, ch, strings, styles);
        }
    }
}

fn decode_node(
    r: &mut BinReader<'_>,
    string_pool: &[String],
    style_table: &[NodeVisualStyle],
    depth: usize,
) -> Result<CompiledNode> {
    if depth > MAX_NODE_DEPTH {
        bail!("SAKIUI01 节点树嵌套超过上限 ({MAX_NODE_DEPTH})");
    }
    let id = read_pool_string(r, string_pool)?;
    let tag = read_pool_string(r, string_pool)?;
    let flags = r.read_u8()?;

    let classes = if (flags & NODE_FLAG_CLASSES) != 0 {
        let count = r.read_usize_varint()?;
        let mut out = Vec::with_capacity(count.min(256));
        for _ in 0..count {
            out.push(read_pool_string(r, string_pool)?);
        }
        out
    } else {
        Vec::new()
    };

    let rect = r.read_f32_arr()?;
    let style_idx = r.read_usize_varint()?;
    let style = style_table
        .get(style_idx)
        .cloned()
        .ok_or_else(|| anyhow!("SAKIUI01 样式池索引越界: {style_idx} >= {}", style_table.len()))?;

    let static_text = if (flags & NODE_FLAG_STATIC_TEXT) != 0 {
        Some(read_pool_string(r, string_pool)?)
    } else {
        None
    };

    let image_src = if (flags & NODE_FLAG_IMAGE_SRC) != 0 {
        Some(read_pool_string(r, string_pool)?)
    } else {
        None
    };

    let baked_skin = if (flags & NODE_FLAG_BAKED_SKIN) != 0 {
        let smask = r.read_u8()?;
        let normal_png = if (smask & SKIN_FLAG_NORMAL_PNG) != 0 {
            read_pool_string(r, string_pool)?
        } else {
            String::new()
        };
        let hover_png = if (smask & SKIN_FLAG_HOVER_PNG) != 0 {
            Some(read_pool_string(r, string_pool)?)
        } else {
            None
        };
        let active_png = if (smask & SKIN_FLAG_ACTIVE_PNG) != 0 {
            Some(read_pool_string(r, string_pool)?)
        } else {
            None
        };
        let mask_png = if (smask & SKIN_FLAG_MASK_PNG) != 0 {
            Some(read_pool_string(r, string_pool)?)
        } else {
            None
        };
        let slice9 = if (smask & SKIN_FLAG_SLICE9) != 0 {
            Some(r.read_f32_arr()?)
        } else {
            None
        };
        Some(BakedSkinSpec {
            normal_png,
            hover_png,
            active_png,
            mask_png,
            slice9,
        })
    } else {
        None
    };

    let binding = if (flags & NODE_FLAG_BINDING) != 0 {
        let bmask = r.read_u16_le()?;
        let mut b = NodeBinding::default();
        if (bmask & BIND_BIT_BIND) != 0 {
            b.bind = Some(read_pool_string(r, string_pool)?);
        }
        if (bmask & BIND_BIT_VISIBLE) != 0 {
            b.visible = Some(read_pool_string(r, string_pool)?);
        }
        if (bmask & BIND_BIT_SELECTED) != 0 {
            b.selected = Some(read_pool_string(r, string_pool)?);
        }
        if (bmask & BIND_BIT_ACTION) != 0 {
            b.action = Some(read_pool_string(r, string_pool)?);
        }
        if (bmask & BIND_BIT_WIDGET) != 0 {
            b.widget = Some(read_pool_string(r, string_pool)?);
        }
        if (bmask & BIND_BIT_MODEL) != 0 {
            b.model = Some(read_pool_string(r, string_pool)?);
        }
        if (bmask & BIND_BIT_FOR_SOURCE) != 0 {
            b.for_source = Some(read_pool_string(r, string_pool)?);
        }
        if (bmask & BIND_BIT_CUSTOM_HOOK) != 0 {
            b.custom_hook = Some(read_pool_string(r, string_pool)?);
        }
        if (bmask & BIND_BIT_PART) != 0 {
            b.part = Some(read_pool_string(r, string_pool)?);
        }
        if (bmask & BIND_BIT_ANIM) != 0 {
            b.anim = Some(read_pool_string(r, string_pool)?);
        }
        if (bmask & BIND_BIT_PARTICLES) != 0 {
            b.particles = Some(read_pool_string(r, string_pool)?);
        }
        if (bmask & BIND_BIT_BACKDROP_BLUR) != 0 {
            b.backdrop_blur = true;
        }
        if (bmask & BIND_BIT_PLACEHOLDER) != 0 {
            b.placeholder = Some(read_pool_string(r, string_pool)?);
        }
        b
    } else {
        NodeBinding::default()
    };

    let children = if (flags & NODE_FLAG_CHILDREN) != 0 {
        let count = r.read_usize_varint()?;
        let mut out = Vec::with_capacity(count.min(256));
        for _ in 0..count {
            out.push(decode_node(r, string_pool, style_table, depth + 1)?);
        }
        out
    } else {
        Vec::new()
    };

    Ok(CompiledNode {
        id,
        tag,
        classes,
        rect,
        style,
        static_text,
        image_src,
        baked_skin,
        binding,
        children,
    })
}

/// 判断字节流是否为紧凑二进制 `SAKIUI01` 清单格式。
pub fn is_compact_manifest_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= SAKI_UI_IR_MAGIC.len() && &bytes[..SAKI_UI_IR_MAGIC.len()] == SAKI_UI_IR_MAGIC
}

/// 将 `UiManifest` 编码为紧凑二进制 `SAKIUI01` 字节流（字符串驻留池 + 样式表去重 + zlib 压缩）。
pub fn encode_manifest_compact(manifest: &UiManifest) -> Result<Vec<u8>> {
    let mut strings = StringInterner::default();
    let mut styles = StylePool::default();
    let mut body = Vec::with_capacity(4096);

    // 顶层元信息
    write_varint(&mut body, manifest.version as u64);
    body.extend_from_slice(&manifest.canvas[0].to_le_bytes());
    body.extend_from_slice(&manifest.canvas[1].to_le_bytes());
    let hash_idx = strings.intern(&manifest.source_hash);
    write_varint(&mut body, hash_idx as u64);
    body.push(u8::from(manifest.baked_with_chrome));

    write_varint(&mut body, manifest.fonts.len() as u64);
    for font in &manifest.fonts {
        let fam_idx = strings.intern(&font.family);
        let path_idx = strings.intern(&font.path);
        write_varint(&mut body, fam_idx as u64);
        write_varint(&mut body, path_idx as u64);
    }

    // 屏幕与节点树
    write_varint(&mut body, manifest.screens.len() as u64);
    for scr in &manifest.screens {
        let id_idx = strings.intern(&scr.id);
        let file_idx = strings.intern(&scr.source_file);
        write_varint(&mut body, id_idx as u64);
        write_varint(&mut body, file_idx as u64);
        write_varint(&mut body, scr.nodes.len() as u64);
        for node in &scr.nodes {
            encode_node(&mut body, node, &mut strings, &mut styles);
        }
    }

    // 拼装未压缩体：[string_pool] + [style_table] + [meta + screens]
    let mut raw = Vec::with_capacity(body.len() + strings.strings.len() * 16 + styles.encoded_entries.len() * 24);
    write_varint(&mut raw, strings.strings.len() as u64);
    for s in &strings.strings {
        let b = s.as_bytes();
        write_varint(&mut raw, b.len() as u64);
        raw.extend_from_slice(b);
    }

    write_varint(&mut raw, styles.encoded_entries.len() as u64);
    for entry in &styles.encoded_entries {
        raw.extend_from_slice(entry);
    }
    raw.extend_from_slice(&body);

    if raw.len() > MAX_UNCOMPRESSED_LEN {
        bail!(
            "SAKIUI01 未压缩载荷过大 ({} 字节，上限 {} 字节)",
            raw.len(),
            MAX_UNCOMPRESSED_LEN
        );
    }

    let mut enc = ZlibEncoder::new(Vec::with_capacity(raw.len() / 4), Compression::best());
    enc.write_all(&raw).context("SAKIUI01 zlib 压缩写入失败")?;
    let compressed = enc.finish().context("SAKIUI01 zlib 压缩结束失败")?;

    let mut out = Vec::with_capacity(12 + compressed.len());
    out.extend_from_slice(SAKI_UI_IR_MAGIC);
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}

fn decode_manifest_compact(bytes: &[u8]) -> Result<UiManifest> {
    if bytes.len() < 12 {
        bail!("SAKIUI01 文件头不完整（长度仅 {} 字节）", bytes.len());
    }
    if &bytes[0..8] != SAKI_UI_IR_MAGIC {
        bail!("无效的 SAKIUI01 魔数");
    }
    let uncompressed_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    if uncompressed_len > MAX_UNCOMPRESSED_LEN {
        bail!(
            "SAKIUI01 声明解压长度 {uncompressed_len} 超过安全上限 {MAX_UNCOMPRESSED_LEN}"
        );
    }

    let mut dec = ZlibDecoder::new(&bytes[12..]).take((MAX_UNCOMPRESSED_LEN as u64) + 1);
    let mut raw = Vec::with_capacity(uncompressed_len.min(1024 * 1024));
    dec.read_to_end(&mut raw)
        .context("SAKIUI01 zlib 解压失败")?;
    if raw.len() != uncompressed_len {
        bail!(
            "SAKIUI01 解压长度校验失败: 头部声明 {uncompressed_len}，实际 {}",
            raw.len()
        );
    }

    let mut r = BinReader::new(&raw);

    // 1. 字符串驻留池
    let str_count = r.read_usize_varint()?;
    let mut string_pool = Vec::with_capacity(str_count.min(4096));
    for _ in 0..str_count {
        let len = r.read_usize_varint()?;
        let slice = r.read_bytes(len)?;
        let s = std::str::from_utf8(slice)
            .context("SAKIUI01 字符串池包含非法 UTF-8")?
            .to_string();
        string_pool.push(s);
    }

    // 2. 去重样式表
    let style_count = r.read_usize_varint()?;
    let mut style_table = Vec::with_capacity(style_count.min(1024));
    for _ in 0..style_count {
        style_table.push(decode_style_entry(&mut r, &string_pool)?);
    }

    // 3. 顶层元信息
    let version = u32::try_from(r.read_varint()?).map_err(|_| anyhow!("SAKIUI01 version 溢出"))?;
    let canvas_w = r.read_u32_le()?;
    let canvas_h = r.read_u32_le()?;
    let source_hash = read_pool_string(&mut r, &string_pool)?;
    let baked_with_chrome = match r.read_u8()? {
        0 => false,
        1 => true,
        other => bail!("SAKIUI01 非法 baked_with_chrome 标记: {other}"),
    };

    let font_count = r.read_usize_varint()?;
    let mut fonts = Vec::with_capacity(font_count.min(64));
    for _ in 0..font_count {
        let family = read_pool_string(&mut r, &string_pool)?;
        let path = read_pool_string(&mut r, &string_pool)?;
        fonts.push(FontAsset { family, path });
    }

    // 4. 屏幕与节点树
    let screen_count = r.read_usize_varint()?;
    let mut screens = Vec::with_capacity(screen_count.min(64));
    for _ in 0..screen_count {
        let id = read_pool_string(&mut r, &string_pool)?;
        let source_file = read_pool_string(&mut r, &string_pool)?;
        let node_count = r.read_usize_varint()?;
        let mut nodes = Vec::with_capacity(node_count.min(64));
        for _ in 0..node_count {
            nodes.push(decode_node(&mut r, &string_pool, &style_table, 0)?);
        }
        screens.push(CompiledScreen {
            id,
            source_file,
            nodes,
        });
    }

    if r.pos != raw.len() {
        bail!(
            "SAKIUI01 解码后仍有 {} 字节未消费尾部数据",
            raw.len() - r.pos
        );
    }

    Ok(UiManifest {
        version,
        canvas: [canvas_w, canvas_h],
        source_hash,
        baked_with_chrome,
        fonts,
        screens,
    })
}

/// 自动识别并解码 `SAKIUI01` 紧凑二进制 IR 或旧版 `ui_manifest.json` 字节流。
pub fn decode_manifest_bytes(bytes: &[u8]) -> Result<UiManifest> {
    if is_compact_manifest_bytes(bytes) {
        decode_manifest_compact(bytes)
    } else {
        serde_json::from_slice(bytes).context("解析 JSON UI 清单失败")
    }
}

/// 在目录中查找 UI 清单路径：优先返回 `ui_manifest.sakiui`，不存在则回退 `ui_manifest.json`。
#[cfg(not(target_arch = "wasm32"))]
pub fn find_manifest_path_in_dir(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let compact = dir.join(UI_MANIFEST_COMPACT_FILE);
    if compact.is_file() {
        return Some(compact);
    }
    let legacy = dir.join(UI_MANIFEST_LEGACY_JSON_FILE);
    if legacy.is_file() {
        return Some(legacy);
    }
    None
}

/// 从目录加载 UI 清单（优先读取 `ui_manifest.sakiui`，回退 `ui_manifest.json`），并返回实际命中的文件路径。
#[cfg(not(target_arch = "wasm32"))]
pub fn load_manifest_from_dir(dir: &std::path::Path) -> Result<(UiManifest, std::path::PathBuf)> {
    let path = find_manifest_path_in_dir(dir).ok_or_else(|| {
        anyhow!(
            "目录 {} 中未找到 {} 或 {}",
            dir.display(),
            UI_MANIFEST_COMPACT_FILE,
            UI_MANIFEST_LEGACY_JSON_FILE
        )
    })?;
    let bytes = std::fs::read(&path)
        .with_context(|| format!("读取 UI 清单失败: {}", path.display()))?;
    let manifest = decode_manifest_bytes(&bytes)
        .with_context(|| format!("解码 UI 清单失败: {}", path.display()))?;
    Ok((manifest, path))
}

/// 将 `UiManifest` 编码为紧凑 `ui_manifest.sakiui` 写入目录；写入成功后自动清理同目录旧 `ui_manifest.json`。
#[cfg(not(target_arch = "wasm32"))]
pub fn write_manifest_to_dir(
    dir: &std::path::Path,
    manifest: &UiManifest,
) -> Result<std::path::PathBuf> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("创建 UI 清单输出目录失败: {}", dir.display()))?;
    let encoded = encode_manifest_compact(manifest)?;
    let compact_path = dir.join(UI_MANIFEST_COMPACT_FILE);
    std::fs::write(&compact_path, encoded)
        .with_context(|| format!("写入紧凑 UI 清单失败: {}", compact_path.display()))?;
    let legacy_path = dir.join(UI_MANIFEST_LEGACY_JSON_FILE);
    if legacy_path.is_file() {
        let _ = std::fs::remove_file(&legacy_path);
    }
    Ok(compact_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_f32_bits(a: f32, b: f32, ctx: &str) {
        assert_eq!(a.to_bits(), b.to_bits(), "{ctx}: {a:?} != {b:?}");
    }

    fn assert_f32_arr_bits<const N: usize>(a: &[f32; N], b: &[f32; N], ctx: &str) {
        for i in 0..N {
            assert_f32_bits(a[i], b[i], &format!("{ctx}[{i}]"));
        }
    }

    fn assert_opt_f32_bits(a: Option<f32>, b: Option<f32>, ctx: &str) {
        match (a, b) {
            (Some(x), Some(y)) => assert_f32_bits(x, y, ctx),
            (None, None) => {}
            _ => panic!("{ctx}: {a:?} != {b:?}"),
        }
    }

    fn assert_opt_f32_arr_bits<const N: usize>(
        a: Option<[f32; N]>,
        b: Option<[f32; N]>,
        ctx: &str,
    ) {
        match (a, b) {
            (Some(x), Some(y)) => assert_f32_arr_bits(&x, &y, ctx),
            (None, None) => {}
            _ => panic!("{ctx}: {a:?} != {b:?}"),
        }
    }

    fn assert_style_bit_eq(a: &NodeVisualStyle, b: &NodeVisualStyle, ctx: &str) {
        assert_f32_arr_bits(&a.background, &b.background, &format!("{ctx}.background"));
        assert_opt_f32_arr_bits(a.hover_background, b.hover_background, &format!("{ctx}.hover_background"));
        assert_opt_f32_arr_bits(a.active_background, b.active_background, &format!("{ctx}.active_background"));
        assert_f32_arr_bits(&a.border_color, &b.border_color, &format!("{ctx}.border_color"));
        assert_opt_f32_arr_bits(a.hover_border_color, b.hover_border_color, &format!("{ctx}.hover_border_color"));
        assert_opt_f32_arr_bits(a.active_border_color, b.active_border_color, &format!("{ctx}.active_border_color"));
        assert_f32_bits(a.border_width, b.border_width, &format!("{ctx}.border_width"));
        assert_opt_f32_bits(a.active_border_width, b.active_border_width, &format!("{ctx}.active_border_width"));
        assert_f32_bits(a.border_top_width, b.border_top_width, &format!("{ctx}.border_top_width"));
        assert_f32_arr_bits(&a.border_top_color, &b.border_top_color, &format!("{ctx}.border_top_color"));
        assert_f32_bits(a.border_right_width, b.border_right_width, &format!("{ctx}.border_right_width"));
        assert_f32_arr_bits(&a.border_right_color, &b.border_right_color, &format!("{ctx}.border_right_color"));
        assert_f32_bits(a.border_bottom_width, b.border_bottom_width, &format!("{ctx}.border_bottom_width"));
        assert_f32_arr_bits(&a.border_bottom_color, &b.border_bottom_color, &format!("{ctx}.border_bottom_color"));
        assert_f32_bits(a.border_left_width, b.border_left_width, &format!("{ctx}.border_left_width"));
        assert_f32_arr_bits(&a.border_left_color, &b.border_left_color, &format!("{ctx}.border_left_color"));
        assert_opt_f32_bits(
            a.active_border_bottom_width,
            b.active_border_bottom_width,
            &format!("{ctx}.active_border_bottom_width"),
        );
        assert_opt_f32_arr_bits(
            a.active_border_bottom_color,
            b.active_border_bottom_color,
            &format!("{ctx}.active_border_bottom_color"),
        );
        assert_f32_bits(a.border_radius, b.border_radius, &format!("{ctx}.border_radius"));
        assert_f32_arr_bits(&a.color, &b.color, &format!("{ctx}.color"));
        assert_opt_f32_arr_bits(a.hover_color, b.hover_color, &format!("{ctx}.hover_color"));
        assert_opt_f32_arr_bits(a.active_color, b.active_color, &format!("{ctx}.active_color"));
        assert_eq!(a.font_family, b.font_family, "{ctx}.font_family");
        assert_f32_bits(a.font_size, b.font_size, &format!("{ctx}.font_size"));
        assert_eq!(a.font_weight, b.font_weight, "{ctx}.font_weight");
        assert_f32_bits(a.line_height, b.line_height, &format!("{ctx}.line_height"));
        assert_f32_bits(a.letter_spacing, b.letter_spacing, &format!("{ctx}.letter_spacing"));
        assert_eq!(a.text_align, b.text_align, "{ctx}.text_align");
        assert_f32_bits(a.opacity, b.opacity, &format!("{ctx}.opacity"));
        assert_opt_f32_bits(a.active_opacity, b.active_opacity, &format!("{ctx}.active_opacity"));
        assert_f32_arr_bits(&a.padding, &b.padding, &format!("{ctx}.padding"));
        assert_eq!(a.z_index, b.z_index, "{ctx}.z_index");
        assert_eq!(a.overflow_scroll, b.overflow_scroll, "{ctx}.overflow_scroll");
        assert_eq!(a.overflow_hidden, b.overflow_hidden, "{ctx}.overflow_hidden");
        assert_eq!(a.pointer_events_none, b.pointer_events_none, "{ctx}.pointer_events_none");
        assert_opt_f32_arr_bits(a.text_glow, b.text_glow, &format!("{ctx}.text_glow"));
        assert_opt_f32_arr_bits(a.hover_text_glow, b.hover_text_glow, &format!("{ctx}.hover_text_glow"));
        assert_opt_f32_arr_bits(a.active_text_glow, b.active_text_glow, &format!("{ctx}.active_text_glow"));
        assert_opt_f32_arr_bits(a.hover_glow, b.hover_glow, &format!("{ctx}.hover_glow"));
        assert_opt_f32_arr_bits(a.active_glow, b.active_glow, &format!("{ctx}.active_glow"));
        assert_f32_arr_bits(&a.hover_translate, &b.hover_translate, &format!("{ctx}.hover_translate"));
        assert_opt_f32_arr_bits(a.hover_underline, b.hover_underline, &format!("{ctx}.hover_underline"));
        assert_eq!(a.background_image, b.background_image, "{ctx}.background_image");
        assert_opt_f32_arr_bits(a.accent_bar_left, b.accent_bar_left, &format!("{ctx}.accent_bar_left"));
        assert_eq!(a.no_wrap, b.no_wrap, "{ctx}.no_wrap");
        assert_eq!(a.v_center, b.v_center, "{ctx}.v_center");
        assert_eq!(a.text_ellipsis, b.text_ellipsis, "{ctx}.text_ellipsis");
        assert_eq!(a.width_auto, b.width_auto, "{ctx}.width_auto");
        assert_eq!(a.width_fixed, b.width_fixed, "{ctx}.width_fixed");
        assert_eq!(a.height_fixed, b.height_fixed, "{ctx}.height_fixed");
        assert_eq!(a.out_of_flow, b.out_of_flow, "{ctx}.out_of_flow");
        assert_eq!(a.right_anchored, b.right_anchored, "{ctx}.right_anchored");
        assert_eq!(a.center_anchored, b.center_anchored, "{ctx}.center_anchored");
    }

    fn assert_binding_eq(a: &NodeBinding, b: &NodeBinding, ctx: &str) {
        assert_eq!(a.bind, b.bind, "{ctx}.bind");
        assert_eq!(a.visible, b.visible, "{ctx}.visible");
        assert_eq!(a.selected, b.selected, "{ctx}.selected");
        assert_eq!(a.action, b.action, "{ctx}.action");
        assert_eq!(a.widget, b.widget, "{ctx}.widget");
        assert_eq!(a.model, b.model, "{ctx}.model");
        assert_eq!(a.for_source, b.for_source, "{ctx}.for_source");
        assert_eq!(a.custom_hook, b.custom_hook, "{ctx}.custom_hook");
        assert_eq!(a.part, b.part, "{ctx}.part");
        assert_eq!(a.anim, b.anim, "{ctx}.anim");
        assert_eq!(a.particles, b.particles, "{ctx}.particles");
        assert_eq!(a.backdrop_blur, b.backdrop_blur, "{ctx}.backdrop_blur");
        assert_eq!(a.placeholder, b.placeholder, "{ctx}.placeholder");
    }

    fn assert_skin_bit_eq(a: Option<&BakedSkinSpec>, b: Option<&BakedSkinSpec>, ctx: &str) {
        match (a, b) {
            (Some(x), Some(y)) => {
                assert_eq!(x.normal_png, y.normal_png, "{ctx}.normal_png");
                assert_eq!(x.hover_png, y.hover_png, "{ctx}.hover_png");
                assert_eq!(x.active_png, y.active_png, "{ctx}.active_png");
                assert_eq!(x.mask_png, y.mask_png, "{ctx}.mask_png");
                assert_opt_f32_arr_bits(x.slice9, y.slice9, &format!("{ctx}.slice9"));
            }
            (None, None) => {}
            _ => panic!("{ctx}: baked_skin presence mismatch"),
        }
    }

    fn assert_node_bit_eq(a: &CompiledNode, b: &CompiledNode, ctx: &str) {
        assert_eq!(a.id, b.id, "{ctx}.id");
        assert_eq!(a.tag, b.tag, "{ctx}.tag");
        assert_eq!(a.classes, b.classes, "{ctx}.classes");
        assert_f32_arr_bits(&a.rect, &b.rect, &format!("{ctx}.rect"));
        assert_style_bit_eq(&a.style, &b.style, &format!("{ctx}.style"));
        assert_eq!(a.static_text, b.static_text, "{ctx}.static_text");
        assert_eq!(a.image_src, b.image_src, "{ctx}.image_src");
        assert_skin_bit_eq(a.baked_skin.as_ref(), b.baked_skin.as_ref(), &format!("{ctx}.baked_skin"));
        assert_binding_eq(&a.binding, &b.binding, &format!("{ctx}.binding"));
        assert_eq!(a.children.len(), b.children.len(), "{ctx}.children.len");
        for (i, (ca, cb)) in a.children.iter().zip(b.children.iter()).enumerate() {
            assert_node_bit_eq(ca, cb, &format!("{ctx}.children[{i}]"));
        }
    }

    fn assert_manifest_bit_eq(a: &UiManifest, b: &UiManifest) {
        assert_eq!(a.version, b.version, "version");
        assert_eq!(a.canvas, b.canvas, "canvas");
        assert_eq!(a.source_hash, b.source_hash, "source_hash");
        assert_eq!(a.baked_with_chrome, b.baked_with_chrome, "baked_with_chrome");
        assert_eq!(a.fonts.len(), b.fonts.len(), "fonts.len");
        for (i, (fa, fb)) in a.fonts.iter().zip(b.fonts.iter()).enumerate() {
            assert_eq!(fa.family, fb.family, "fonts[{i}].family");
            assert_eq!(fa.path, fb.path, "fonts[{i}].path");
        }
        assert_eq!(a.screens.len(), b.screens.len(), "screens.len");
        for (i, (sa, sb)) in a.screens.iter().zip(b.screens.iter()).enumerate() {
            assert_eq!(sa.id, sb.id, "screens[{i}].id");
            assert_eq!(sa.source_file, sb.source_file, "screens[{i}].source_file");
            assert_eq!(sa.nodes.len(), sb.nodes.len(), "screens[{i}].nodes.len");
            for (j, (na, nb)) in sa.nodes.iter().zip(sb.nodes.iter()).enumerate() {
                assert_node_bit_eq(na, nb, &format!("screens[{i}].nodes[{j}]"));
            }
        }
    }

    fn full_non_default_style() -> NodeVisualStyle {
        NodeVisualStyle {
            background: [0.1, 0.2, 0.3, 0.85],
            hover_background: Some([0.2, 0.3, 0.4, 0.9]),
            active_background: Some([0.3, 0.4, 0.5, 0.95]),
            border_color: [0.4, 0.5, 0.6, 1.0],
            hover_border_color: Some([0.5, 0.6, 0.7, 1.0]),
            active_border_color: Some([0.6, 0.7, 0.8, 1.0]),
            border_width: 2.5,
            active_border_width: Some(3.0),
            border_top_width: 1.0,
            border_top_color: [0.11, 0.12, 0.13, 0.9],
            border_right_width: 1.25,
            border_right_color: [0.21, 0.22, 0.23, 0.8],
            border_bottom_width: 1.5,
            border_bottom_color: [0.31, 0.32, 0.33, 0.7],
            border_left_width: 1.75,
            border_left_color: [0.41, 0.42, 0.43, 0.6],
            active_border_bottom_width: Some(2.0),
            active_border_bottom_color: Some([0.2, 0.5, 0.9, 1.0]),
            border_radius: 12.0,
            color: [0.12, 0.34, 0.56, 0.98],
            hover_color: Some([0.9, 0.8, 0.7, 1.0]),
            active_color: Some([1.0, 0.9, 0.6, 1.0]),
            font_family: "SourceHanSansCN-Bold".into(),
            font_size: 22.5,
            font_weight: 700,
            line_height: 31.5,
            letter_spacing: -0.0f32, // 刻意包含 -0.0 测试 bit-exact 无损
            text_align: "center".into(),
            opacity: 0.88,
            active_opacity: Some(0.65),
            padding: [4.0, 8.0, 12.0, 16.0],
            z_index: -42,
            overflow_scroll: true,
            overflow_hidden: true,
            pointer_events_none: true,
            text_glow: Some([1.0, 0.95, 0.8, 0.5]),
            hover_text_glow: Some([0.8, 0.9, 1.0, 0.7]),
            active_text_glow: Some([1.0, 0.7, 0.4, 0.8]),
            hover_glow: Some([0.4, 0.6, 1.0, 0.45]),
            active_glow: Some([0.9, 0.5, 0.3, 0.55]),
            hover_translate: [-2.5, 3.25],
            hover_underline: Some([0.95, 0.85, 0.4, 0.9]),
            background_image: Some("gui/panel_bg.png".into()),
            accent_bar_left: Some([0.3, 0.7, 0.9, 1.0]),
            no_wrap: true,
            v_center: true,
            text_ellipsis: true,
            width_auto: true,
            width_fixed: true,
            height_fixed: true,
            out_of_flow: true,
            right_anchored: true,
            center_anchored: true,
        }
    }

    fn full_non_default_binding() -> NodeBinding {
        NodeBinding {
            bind: Some("dialogue.text".into()),
            visible: Some("!dialogue.hidden".into()),
            selected: Some("settings.tab == 'audio'".into()),
            action: Some("open:settings".into()),
            widget: Some("button".into()),
            model: Some("settings.master_volume".into()),
            for_source: Some("choices".into()),
            custom_hook: Some("launcher_cards".into()),
            part: Some("thumb".into()),
            anim: Some("fade-in slide-up".into()),
            particles: Some("fireflies".into()),
            backdrop_blur: true,
            placeholder: Some("请输入存档名".into()),
        }
    }

    #[test]
    fn compact_ir_lossless_roundtrip_all_fields_and_style_dedup() {
        let rich_style = full_non_default_style();
        let deep_leaf = CompiledNode {
            id: "leaf_1".into(),
            tag: "span".into(),
            classes: vec!["badge".into(), "is-hot".into()],
            rect: [12.5, 34.25, 120.0, 28.0],
            style: rich_style.clone(),
            static_text: Some("示例作品 · 简体中文".into()),
            image_src: Some("gui/icon.png".into()),
            baked_skin: Some(BakedSkinSpec {
                normal_png: "skins/main_leaf_normal.png".into(),
                hover_png: Some("skins/main_leaf_hover.png".into()),
                active_png: Some("skins/main_leaf_active.png".into()),
                mask_png: Some("skins/main_leaf_mask.png".into()),
                slice9: Some([8.0, 10.0, 8.0, 10.0]),
            }),
            binding: full_non_default_binding(),
            children: vec![],
        };

        // 共享同一 rich_style 的兄弟节点 + 空 normal_png 边界
        let sibling_shared_style = CompiledNode {
            id: "leaf_2".into(),
            tag: "span".into(),
            classes: vec![],
            rect: [140.0, 34.25, 120.0, 28.0],
            style: rich_style.clone(),
            static_text: None,
            image_src: None,
            baked_skin: Some(BakedSkinSpec {
                normal_png: String::new(),
                hover_png: None,
                active_png: None,
                mask_png: None,
                slice9: None,
            }),
            binding: NodeBinding::default(),
            children: vec![CompiledNode {
                id: "grandchild".into(),
                tag: "div".into(),
                classes: vec!["nested".into()],
                rect: [-0.0, 1.0, 50.0, 10.0],
                style: NodeVisualStyle::default(),
                static_text: Some("深层文本".into()),
                image_src: None,
                baked_skin: None,
                binding: NodeBinding {
                    backdrop_blur: true,
                    ..Default::default()
                },
                children: vec![],
            }],
        };

        let manifest = UiManifest {
            version: 1,
            canvas: [1280, 720],
            source_hash: "0123456789abcdef".into(),
            baked_with_chrome: true,
            fonts: vec![
                FontAsset {
                    family: "SourceHanSansCN-Bold".into(),
                    path: "fonts/SourceHanSansCN-Bold.ttf".into(),
                },
                FontAsset {
                    family: "ChillJinshuSongPro_Soft".into(),
                    path: "fonts/ChillJinshuSongPro_Soft.otf".into(),
                },
            ],
            screens: vec![
                CompiledScreen {
                    id: "main_menu".into(),
                    source_file: "screens.saki.html".into(),
                    nodes: vec![CompiledNode {
                        id: "root_1".into(),
                        tag: "section".into(),
                        classes: vec!["saki-screen".into()],
                        rect: [0.0, 0.0, 1280.0, 720.0],
                        style: NodeVisualStyle::default(),
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding::default(),
                        children: vec![deep_leaf, sibling_shared_style],
                    }],
                },
                CompiledScreen {
                    id: "dialogue".into(),
                    source_file: "dialogue.saki.html".into(),
                    nodes: vec![],
                },
            ],
        };

        let encoded = encode_manifest_compact(&manifest).expect("encode compact IR");
        assert!(is_compact_manifest_bytes(&encoded));
        assert_eq!(&encoded[..8], SAKI_UI_IR_MAGIC);

        let decoded = decode_manifest_bytes(&encoded).expect("decode compact IR");
        assert_manifest_bit_eq(&manifest, &decoded);

        // 同时验证精简 JSON 序列化 + 旧 JSON 兼容解码
        let json_bytes = serde_json::to_vec(&manifest).expect("serialize compact json");
        assert!(!is_compact_manifest_bytes(&json_bytes));
        let json_str = std::str::from_utf8(&json_bytes).unwrap();
        // 默认样式节点（root_1）在精简 JSON 中不应输出冗余 "style":{} 或 "binding":{}
        assert!(!json_str.contains("\"hover_background\":null"));
        let decoded_json = decode_manifest_bytes(&json_bytes).expect("decode json manifest");
        // JSON 无法区分 -0.0 与 0.0，将其余字段做等价校验；compact 二进制已验证完整 bit-exact
        assert_eq!(decoded_json.version, manifest.version);
        assert_eq!(decoded_json.canvas, manifest.canvas);
        assert_eq!(decoded_json.fonts.len(), 2);
        assert_eq!(decoded_json.screens.len(), 2);
        assert_eq!(
            decoded_json.screens[0].nodes[0].children[0].binding.placeholder.as_deref(),
            Some("请输入存档名")
        );
        assert!(decoded_json.screens[0].nodes[0].children[0].style.no_wrap);
        assert!(decoded_json.screens[0].nodes[0].children[0].style.v_center);
        assert_eq!(decoded_json.screens[0].nodes[0].children[0].style.z_index, -42);
    }

    #[test]
    fn compact_ir_rejects_oversized_uncompressed_header() {
        let mut fake = Vec::new();
        fake.extend_from_slice(SAKI_UI_IR_MAGIC);
        fake.extend_from_slice(&(128 * 1024 * 1024u32).to_le_bytes());
        fake.extend_from_slice(&[0u8; 8]);
        assert!(is_compact_manifest_bytes(&fake));
        let err = decode_manifest_bytes(&fake).unwrap_err();
        assert!(err.to_string().contains("超过安全上限"));
    }

    #[test]
    fn dir_helpers_prefer_sakiui_and_cleanup_legacy_json() {
        let dir = std::env::temp_dir().join("saki_ui_manifest_dir_helpers_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let manifest = UiManifest {
            version: 1,
            canvas: [1280, 720],
            source_hash: "deadbeef12345678".into(),
            baked_with_chrome: false,
            fonts: vec![],
            screens: vec![CompiledScreen {
                id: "main_menu".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![],
            }],
        };

        // 1. 仅存在旧 JSON 时可正常发现并加载
        let legacy = dir.join(UI_MANIFEST_LEGACY_JSON_FILE);
        std::fs::write(&legacy, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
        assert_eq!(find_manifest_path_in_dir(&dir), Some(legacy.clone()));
        let (loaded_legacy, loaded_path) = load_manifest_from_dir(&dir).unwrap();
        assert_eq!(loaded_path, legacy);
        assert_manifest_bit_eq(&manifest, &loaded_legacy);

        // 2. write_manifest_to_dir 写出 .sakiui 并清理旧 .json
        let compact = write_manifest_to_dir(&dir, &manifest).unwrap();
        assert_eq!(compact, dir.join(UI_MANIFEST_COMPACT_FILE));
        assert!(compact.is_file());
        assert!(!legacy.exists(), "旧 ui_manifest.json 应已被清理");
        assert_eq!(find_manifest_path_in_dir(&dir), Some(compact.clone()));

        let (loaded_compact, compact_hit) = load_manifest_from_dir(&dir).unwrap();
        assert_eq!(compact_hit, compact);
        assert_manifest_bit_eq(&manifest, &loaded_compact);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_sks_project_manifest_roundtrip_and_compression_ratio() {
        let Some(project_root) = std::env::var_os("SAKI_TEST_SKS_PROJECT") else {
            return;
        };
        let sample = std::path::PathBuf::from(project_root)
            .join("ui_baked/ui_manifest.json");
        if !sample.is_file() {
            return;
        }
        let json_bytes = std::fs::read(&sample).expect("read project ui_manifest.json");
        assert!(!is_compact_manifest_bytes(&json_bytes));
        let parsed = decode_manifest_bytes(&json_bytes).expect("decode legacy project JSON");

        let compact_bytes = encode_manifest_compact(&parsed).expect("encode project compact IR");
        assert!(is_compact_manifest_bytes(&compact_bytes));
        let roundtripped = decode_manifest_bytes(&compact_bytes).expect("decode project compact IR");
        assert_manifest_bit_eq(&parsed, &roundtripped);

        let ratio = (compact_bytes.len() as f64 / json_bytes.len() as f64) * 100.0;
        eprintln!(
            "[SAKIUI01 实测] ui_manifest.json: {} B -> ui_manifest.sakiui: {} B ({:.2}%, 压缩 {:.1}x)",
            json_bytes.len(),
            compact_bytes.len(),
            ratio,
            json_bytes.len() as f64 / compact_bytes.len() as f64,
        );
        assert!(
            compact_bytes.len() * 10 < json_bytes.len(),
            "紧凑 IR 体积应显著小于原始 JSON（实际 {} vs {}）",
            compact_bytes.len(),
            json_bytes.len()
        );
    }

    #[test]
    fn overflow_layout_flag_bits_46_to_52_roundtrip_and_legacy_compat() {
        // 1. 单独验证 bits 46..=52 每一位独立编解码无损、不串位且不产生额外非掩码载荷
        let cases: [(&str, fn(&mut NodeVisualStyle), u64); 7] = [
            ("text_ellipsis", |s| s.text_ellipsis = true, STYLE_BIT_TEXT_ELLIPSIS),
            ("width_auto", |s| s.width_auto = true, STYLE_BIT_WIDTH_AUTO),
            ("width_fixed", |s| s.width_fixed = true, STYLE_BIT_WIDTH_FIXED),
            ("height_fixed", |s| s.height_fixed = true, STYLE_BIT_HEIGHT_FIXED),
            ("out_of_flow", |s| s.out_of_flow = true, STYLE_BIT_OUT_OF_FLOW),
            ("right_anchored", |s| s.right_anchored = true, STYLE_BIT_RIGHT_ANCHORED),
            ("center_anchored", |s| s.center_anchored = true, STYLE_BIT_CENTER_ANCHORED),
        ];

        for (label, setter, expected_bit) in cases {
            let mut st = NodeVisualStyle::default();
            setter(&mut st);
            assert_eq!(style_diff_mask(&st), expected_bit, "{label} mask bit mismatch");
            let mut strings = StringInterner::default();
            let encoded = encode_style_entry(&st, &mut strings);
            // 仅 varint mask（bits 46..=52 -> 7~8 bytes varint），零额外负载字节
            let mut r = BinReader::new(&encoded);
            let decoded = decode_style_entry(&mut r, &strings.strings).expect("decode style");
            assert_eq!(r.pos, encoded.len(), "{label} 应仅包含掩码 varint，零额外载荷字节");
            assert_style_bit_eq(&st, &decoded, label);
        }

        // 2. 兼容旧版未含 bits 46..=52 的 SAKIUI01 与旧版 JSON（所有 7 位均回退 false -> LegacyUnknown）
        let legacy_json = serde_json::json!({
            "version": 1,
            "canvas": [1280, 720],
            "source_hash": "legacy_hash",
            "baked_with_chrome": true,
            "fonts": [],
            "screens": [{
                "id": "confirm",
                "source_file": "screens.saki.html",
                "nodes": [{
                    "id": "old_badge",
                    "tag": "div",
                    "rect": [100.0, 100.0, 120.0, 28.0],
                    "style": {
                        "background": [1.0, 1.0, 1.0, 1.0],
                        "no_wrap": true,
                        "overflow_hidden": true
                    }
                }]
            }]
        });
        let legacy_bytes = serde_json::to_vec(&legacy_json).unwrap();
        let decoded_legacy = decode_manifest_bytes(&legacy_bytes).expect("decode legacy JSON");
        let st = &decoded_legacy.screens[0].nodes[0].style;
        assert!(st.no_wrap);
        assert!(st.overflow_hidden);
        assert!(!st.text_ellipsis);
        assert!(!st.width_auto);
        assert!(!st.width_fixed);
        assert!(!st.height_fixed);
        assert!(!st.out_of_flow);
        assert!(!st.right_anchored);
        assert!(!st.center_anchored);

        // 旧样式重编码为 SAKIUI01 后再解码也保持 100% 兼容
        let compact = encode_manifest_compact(&decoded_legacy).unwrap();
        let roundtrip = decode_manifest_bytes(&compact).unwrap();
        assert_manifest_bit_eq(&decoded_legacy, &roundtrip);
    }

    #[test]
    fn manifest_needs_rebake_checks_version_hash_and_chrome() {
        let make = |version: u32, hash: &str, baked_with_chrome: bool| UiManifest {
            version,
            canvas: [1280, 720],
            source_hash: hash.into(),
            baked_with_chrome,
            fonts: Vec::new(),
            screens: Vec::new(),
        };

        // 1. 旧版 v1 清单在有 Chrome 时即使 source_hash 未变也必须触发重烘以补齐新排版元数据
        let legacy_chrome = make(1, "same_hash", true);
        assert!(legacy_chrome.needs_rebake("same_hash", true));
        // 无 Chrome 环境下绝不用静态兜底覆盖已有的 Chrome 烘焙清单
        assert!(!legacy_chrome.needs_rebake("same_hash", false));

        // 2. 当前版本 + Chrome 烘焙 + hash 一致 -> 直接增量复用
        let current_chrome = make(UI_MANIFEST_CURRENT_VERSION, "same_hash", true);
        assert!(!current_chrome.needs_rebake("same_hash", true));
        assert!(!current_chrome.needs_rebake("same_hash", false));
        // 源码变化 -> 无论是否有 Chrome 都必须重烘
        assert!(current_chrome.needs_rebake("changed_hash", true));
        assert!(current_chrome.needs_rebake("changed_hash", false));

        // 3. 非 Chrome 兜底产物在检测到 Chrome 可用时自动升级为 Chrome 烘焙
        let current_static = make(UI_MANIFEST_CURRENT_VERSION, "same_hash", false);
        assert!(current_static.needs_rebake("same_hash", true));
        assert!(!current_static.needs_rebake("same_hash", false));
        let legacy_static = make(1, "same_hash", false);
        assert!(legacy_static.needs_rebake("same_hash", false));
    }
}
