//! 纯 Rust 高精度中英混排排版与字形图集引擎（基于 `parley 0.9.0` + `fontique 0.9.0` + `swash 0.2.10`）。
//!
//! 根因级特性：
//! - 通过 `fontique`（CoreText / DirectWrite / Fontconfig）原生加载系统简体中文字体（macOS `PingFang SC` /
//!   `Hiragino Sans GB`，Windows `Microsoft YaHei`，Linux `Noto Sans CJK SC`），杜绝日文/繁体异体字形。
//! - 所有排版固定注入 `Locale("zh-Hans-CN")`，由 `parley` 内置 HarfRust 执行 OpenType `locl` (`ZHS `)
//!   中国大陆简体字形替换、字距调整与 UAX#14 中文折行。
//! - 严格按窗口实际物理像素比 `dpr = (target_w / 1280, target_h / 720)` 光栅化并做整数物理像素对齐，
//!   实现 1 图集纹素 == 1 屏幕物理像素，配合渲染器 `Nearest` 采样彻底消除模糊。
//! - 使用 `parley` 真实字体度量（`ascent` / `descent` / `baseline`）计算视觉墨迹边界，实现 0px 偏差垂直居中。

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fontique::{Blob, Collection, CollectionOptions, FontInfoOverride, SourceCache};
use parley::{
    Alignment, AlignmentOptions, FontContext, FontFamily, FontWeight, Language, Layout,
    LayoutContext, LineHeight, PositionedLayoutItem, StyleProperty,
};
use saki_assets::AssetStore;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::FontRef;
use saki_renderer::{GlyphQuad, PREBLURRED_GLYPH_BLUR};

const ATLAS_SIZE: u32 = 2048;
/// 像素文本排版结果 LRU 缓存上限（兼顾菜单/日志/对白/HUD 复用与内存有界）。
const PIXEL_SHAPE_CACHE_CAPACITY: usize = 512;

/// 可复用的 CPU 二维高斯模糊工作缓冲，避免每次光栅化阴影字形分配多个临时 `Vec`。
#[derive(Default)]
struct BlurScratch {
    kernel: Vec<f32>,
    padded: Vec<f32>,
    horiz: Vec<f32>,
    row_acc: Vec<f32>,
    blurred: Vec<u8>,
}

/// 将 Flutter / Skia `Shadow(blurRadius)` 精确换算为二维高斯标准差 `sigma`
///（与 Flutter `Shadow.convertRadiusToSigma` / Skia `SkMaskFilter::MakeBlur` 逐字节一致）。
#[inline]
pub fn skia_blur_radius_to_sigma(blur_radius: f32) -> f32 {
    if blur_radius > 0.0 {
        blur_radius * 0.57735 + 0.5
    } else {
        0.0
    }
}

#[inline]
fn quantize_blur_sigma_half_px(sigma_phys: f32) -> u16 {
    if !sigma_phys.is_finite() || sigma_phys <= 0.05 {
        0
    } else {
        (sigma_phys.clamp(0.25, 64.0) * 2.0).round().max(1.0) as u16
    }
}

/// 内部可分离高斯模糊核心：将卷积结果写入 `scratch.blurred`，返回 `(out_w, out_h, pad_phys)`。
fn gaussian_blur_alpha_mask_into(
    src: &[u8],
    w: usize,
    h: usize,
    sigma: f32,
    ds: usize,
    scratch: &mut BlurScratch,
) -> (usize, usize, usize) {
    let ds = ds.max(1);
    let sigma_ds = sigma / ds as f32;
    let radius = (2.5 * sigma_ds).ceil().max(1.0).min(24.0) as usize;
    let pad_phys = radius * ds;

    // 1. 构造精确归一化 1D 高斯核（长度 2*radius + 1，sum == 1.0）
    let klen = radius * 2 + 1;
    scratch.kernel.clear();
    scratch.kernel.resize(klen, 0.0);
    let inv_two_sq = 0.5 / (sigma_ds * sigma_ds);
    let mut ksum = 0.0f32;
    for (i, slot) in scratch.kernel.iter_mut().enumerate() {
        let d = i as f32 - radius as f32;
        let v = (-d * d * inv_two_sq).exp();
        *slot = v;
        ksum += v;
    }
    let inv_ksum = 1.0 / ksum.max(1e-8);
    for v in &mut scratch.kernel {
        *v *= inv_ksum;
    }

    // 2. 构建四边零填充工作缓冲（ds == 1 零降采样拷贝；ds > 1 能量守恒箱式降采样）
    let src_ds_w = (w + ds - 1) / ds;
    let src_ds_h = (h + ds - 1) / ds;
    let out_w = src_ds_w + radius * 2;
    let out_h = src_ds_h + radius * 2;
    let out_len = out_w * out_h;
    scratch.padded.clear();
    scratch.padded.resize(out_len, 0.0);

    if ds == 1 {
        for y in 0..h {
            let src_row = &src[y * w..(y + 1) * w];
            let dst_row = &mut scratch.padded[(y + radius) * out_w + radius..(y + radius) * out_w + radius + w];
            for (dst, &sv) in dst_row.iter_mut().zip(src_row.iter()) {
                *dst = sv as f32;
            }
        }
    } else {
        let inv_area = 1.0 / (ds * ds) as f32;
        for y in 0..h {
            let dy = radius + y / ds;
            let src_row = &src[y * w..(y + 1) * w];
            let dst_row = &mut scratch.padded[dy * out_w..(dy + 1) * out_w];
            for (x, &sv) in src_row.iter().enumerate() {
                let dx = radius + x / ds;
                dst_row[dx] += sv as f32 * inv_area;
            }
        }
    }

    // 3. 水平 1D 高斯卷积（仅遍历非零行区间 [radius, radius + src_ds_h)）
    scratch.horiz.clear();
    scratch.horiz.resize(out_len, 0.0);
    let sx_min = radius;
    let sx_max = radius + src_ds_w;
    let kernel = &scratch.kernel;
    for y in radius..(radius + src_ds_h) {
        let row_off = y * out_w;
        let pad_row = &scratch.padded[row_off..row_off + out_w];
        let horiz_row = &mut scratch.horiz[row_off..row_off + out_w];
        for (x, slot) in horiz_row.iter_mut().enumerate() {
            let k_lo = (sx_min + radius).saturating_sub(x);
            let k_hi = klen.min((sx_max + radius).saturating_sub(x));
            let mut acc = 0.0f32;
            for k in k_lo..k_hi {
                let sx = x + k - radius;
                acc += pad_row[sx] * kernel[k];
            }
            *slot = acc;
        }
    }

    // 4. 垂直 1D 高斯卷积（逐行累加，自动向量化）
    scratch.blurred.clear();
    scratch.blurred.resize(out_len, 0);
    scratch.row_acc.clear();
    scratch.row_acc.resize(out_w, 0.0);
    let sy_min = radius;
    let sy_max = radius + src_ds_h;
    for y in 0..out_h {
        scratch.row_acc.fill(0.0);
        let k_lo = (sy_min + radius).saturating_sub(y);
        let k_hi = klen.min((sy_max + radius).saturating_sub(y));
        for k in k_lo..k_hi {
            let sy = y + k - radius;
            let w_k = kernel[k];
            let src_row = &scratch.horiz[sy * out_w..(sy + 1) * out_w];
            for (acc, &sv) in scratch.row_acc.iter_mut().zip(src_row.iter()) {
                *acc += sv * w_k;
            }
        }
        let dst_row = &mut scratch.blurred[y * out_w..(y + 1) * out_w];
        for (dst, &acc) in dst_row.iter_mut().zip(scratch.row_acc.iter()) {
            *dst = acc.round().clamp(0.0, 255.0) as u8;
        }
    }

    (out_w, out_h, pad_phys)
}

/// 为图集预模糊阴影字形选择兼顾平滑质量与图集紧凑度的降采样因子：
/// - 渲染端对 `PREBLURRED_GLYPH_BLUR` 始终使用 `linear_sampler` 双线性平滑采样，
///   并在图集四周填充 1px 全透明白保护边；
/// - 当 `sigma >= 2.0` 且字形足够大（宽或高 >= 8px）时，2×2 能量守恒降采样后的
///   `sigma_ds >= 1.0` 已完全满足 Nyquist 采样定理，图集面积与 CPU 卷积工作量缩至约 1/4。
#[inline]
fn choose_atlas_blur_downsample(w: usize, h: usize, sigma: f32) -> usize {
    let max_dim = w.max(h);
    if sigma >= 14.0 && max_dim >= 16 {
        4
    } else if sigma >= 8.0 && max_dim >= 12 {
        3
    } else if sigma >= 2.0 && max_dim >= 8 {
        2
    } else {
        1
    }
}

/// 对单通道 Alpha 位图执行与 Skia `SkMaskFilter::MakeBlur` 数学 1:1 等价的二维可分离高斯卷积（水平 1D + 垂直 1D）。
///
/// 返回 `(blurred_alpha, out_w, out_h, pad_phys, downsample)`：
/// - `sigma <= 7.0`：`downsample = 1`（1:1 原生像素精确卷积，覆盖所有常规正文/菜单/设置/存档日期模糊）；
/// - `7.0 < sigma <= 14.0`：`downsample = 2`；`sigma > 14.0`：`downsample = 3`（仅用于大标题/高 DPI 大半径光晕，
///   通过能量守恒箱式降采样 + `sigma_ds = sigma / ds` + 渲染端 `linear_sampler` 双线性采样，兼顾丝滑品质与图集紧凑性）；
/// - `pad_phys` 为四边外扩物理像素数，对应字形物理包围盒：
///   `left_phys = src_left - pad_phys`，`top_phys = src_top + pad_phys`，
///   `width_phys = (out_w * ds) as f32`，`height_phys = (out_h * ds) as f32`。
pub fn gaussian_blur_alpha_mask(
    src: &[u8],
    w: usize,
    h: usize,
    sigma: f32,
) -> (Vec<u8>, usize, usize, usize, usize) {
    if w == 0 || h == 0 || src.len() < w * h || !sigma.is_finite() || sigma <= 0.05 {
        return (src.get(..w * h).unwrap_or(&[]).to_vec(), w, h, 0, 1);
    }

    let ds: usize = if sigma > 14.0 {
        3
    } else if sigma > 7.0 {
        2
    } else {
        1
    };
    let mut scratch = BlurScratch::default();
    let (out_w, out_h, pad_phys) = gaussian_blur_alpha_mask_into(src, w, h, sigma, ds, &mut scratch);
    (scratch.blurred, out_w, out_h, pad_phys, ds)
}

/// 像素文本阴影/描边层规格（供 `TextEngine::layout_pixel_text_with_shadows` 单次排版后批量光栅化）。
#[derive(Debug, Clone, Copy)]
pub struct PixelTextShadowLayer {
    pub color: [f32; 4],
    pub offset: [f32; 2],
    pub blur: f32,
    pub spread: f32,
}

/// 像素文本排版返回的度量摘要（供 3 行滚动视口、分支选项行数与 CTC 锚点计算）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PixelTextMetrics {
    pub total_height: f32,
    pub max_line_width: f32,
    pub line_count: usize,
    pub last_caret: Option<[f32; 3]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphCacheKey {
    font_id: u64,
    font_index: u32,
    glyph_id: u16,
    size_tenths: u16,
    coords_hash: u64,
    /// 物理像素高斯模糊标准差（按 `0.5px` 步进量化，`0` 表示锐利前景字形）。
    blur_sigma_half_px: u16,
}

#[derive(Debug, Clone, Copy)]
struct CachedGlyph {
    uv: [f32; 4],
    width_phys: f32,
    height_phys: f32,
    left_phys: f32,
    top_phys: f32,
    /// 所属图集货架索引（空白零尺寸字形为 `usize::MAX`）。
    shelf_idx: usize,
    /// 最近一次被引用或光栅化的帧号（用于帧感知货架级 LRU 回收）。
    last_used_frame: u64,
}

/// 字形图集单条水平货架（按高度分桶，支持帧感知局部 LRU 回收，避免整表清空）。
struct AtlasShelf {
    y: u32,
    height: u32,
    cursor_x: u32,
    last_used_frame: u64,
    keys: Vec<GlyphCacheKey>,
}

/// 按高度分桶对齐货架高度（减少不同字号/模糊半径混排造成的垂直浪费）。
#[inline]
fn quantize_shelf_height(h: u32) -> u32 {
    if h <= 16 {
        16
    } else if h <= 128 {
        (h + 7) & !7
    } else {
        (h + 15) & !15
    }
}

#[inline]
fn hash_norm_coords(norm_coords: &[i16]) -> u64 {
    let mut chash = 0xcbf2_9ce4_8422_2325u64;
    for &c in norm_coords {
        chash ^= (c as u16) as u64;
        chash = chash.wrapping_mul(0x0100_0000_01b3);
    }
    chash
}

pub struct AtlasUpload {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

/// 单次排版/测宽的渲染选项（控制富文本解析开关、字号倍率限制与局部 Locale 覆盖）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextRenderOptions<'a> {
    pub parse_rich: bool,
    pub rich_size_clamp: Option<(f32, f32)>,
    pub locale_override: Option<&'a str>,
}

impl<'a> TextRenderOptions<'a> {
    /// 纯文本模式：完全跳过富文本标签解析，按字面字符 1:1 布局与测宽。
    pub const fn plain() -> Self {
        Self {
            parse_rich: false,
            rich_size_clamp: None,
            locale_override: None,
        }
    }

    /// 富文本模式：解析 `[size=...]` / `[w=...]` / `[pass]` 标签。
    pub const fn rich() -> Self {
        Self {
            parse_rich: true,
            rich_size_clamp: None,
            locale_override: None,
        }
    }
}

impl Default for TextRenderOptions<'_> {
    fn default() -> Self {
        Self::rich()
    }
}

/// 单个字符从首次露出到 100% 锐利清晰的淡入/去模糊时长（秒）。
/// 显著短于标点停顿时长（120ms/160ms），确保标点在停顿期间顺滑完成锐化并稳稳落位。
pub const TYPEWRITER_CHAR_FADE_SECS: f32 = 0.095;

/// 基于每个字符首次露出时间戳的打字机逐字浮现状态。
#[derive(Debug, Clone, Copy)]
pub struct TypewriterFadeState<'a> {
    /// 扣除 `prefix_chars` 之后，每个可见字符首次露出时的 UI 时钟时间戳（秒）。
    pub reveal_times: &'a [f32],
    /// 当前 UI 时钟（秒）。
    pub clock: f32,
    /// 前置固定字符数（如 NVL 的 `"角色: "` 或影院字幕的 `"角色："`），
    /// 字符索引 `< prefix_chars` 时不参与逐字淡入。
    pub prefix_chars: usize,
}

fn quantize_rich_size_clamp(
    parse_rich: bool,
    rich_size_clamp: Option<(f32, f32)>,
) -> Option<(u16, u16)> {
    if !parse_rich {
        return None;
    }
    rich_size_clamp.map(|(min_m, max_m)| {
        let lo = min_m.min(max_m).clamp(0.01, 100.0);
        let hi = min_m.max(max_m).clamp(0.01, 100.0);
        ((lo * 100.0).round() as u16, (hi * 100.0).round() as u16)
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LayoutCacheKey {
    text: String,
    inner_w_q: i32,
    inner_h_q: i32,
    font_family: String,
    font_size_tenths: u16,
    font_weight: u16,
    line_height_tenths: u16,
    letter_spacing_tenths: i16,
    align_code: u8,
    v_center: bool,
    forbid_wrap: bool,
    scale_x_q: u16,
    scale_y_q: u16,
    parse_rich: bool,
    rich_size_clamp: Option<(u16, u16)>,
    locale_override: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MeasureCacheKey {
    text: String,
    font_family: String,
    font_size_tenths: u16,
    font_weight: u16,
    letter_spacing_tenths: i16,
    dpr_q: u16,
    parse_rich: bool,
    rich_size_clamp: Option<(u16, u16)>,
    locale_override: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct WrapHeightCacheKey {
    text: String,
    max_width_q: i32,
    font_family: String,
    font_size_tenths: u16,
    font_weight: u16,
    line_height_tenths: u16,
    letter_spacing_tenths: i16,
    dpr_q: u16,
}

#[derive(Debug, Clone, Copy)]
struct CachedPositionedGlyph {
    glyph: CachedGlyph,
    rel_x_phys: f32,
    rel_y_phys: f32,
    char_index: usize,
}

/// `shape_pixel_text` 与 `measure_pixel_text_wrapped` 共享的零分配查询键接口。
trait PixelShapeKeyLike {
    fn key_parts(
        &self,
    ) -> (
        &str,
        i32,
        &str,
        u32,
        u16,
        u32,
        i32,
        u8,
        bool,
        u16,
        &str,
        u64,
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PixelShapeCacheKey {
    text: String,
    /// `no_wrap` 时恒为 `0`；折行时为 `(inner_w_phys * 4.0).round() as i32`。
    max_width_phys_q: i32,
    font_stack: String,
    /// 逻辑字号按 `0.01px` 量化（兼容 18 次二分搜索精调字号）。
    font_size_q: u32,
    font_weight: u16,
    /// 有效行高按 `0.01px` 量化。
    line_height_q: u32,
    /// 字距按 `0.01px` 量化。
    letter_spacing_q: i32,
    /// `no_wrap` 时恒为 `0`（不调用 `layout.align`）；折行时为 `0=Start, 1=Center, 2=End`。
    align_code: u8,
    no_wrap: bool,
    dpr_q: u16,
    locale_tag: String,
    font_revision: u64,
}

impl PixelShapeKeyLike for PixelShapeCacheKey {
    #[inline]
    fn key_parts(
        &self,
    ) -> (
        &str,
        i32,
        &str,
        u32,
        u16,
        u32,
        i32,
        u8,
        bool,
        u16,
        &str,
        u64,
    ) {
        (
            self.text.as_str(),
            self.max_width_phys_q,
            self.font_stack.as_str(),
            self.font_size_q,
            self.font_weight,
            self.line_height_q,
            self.letter_spacing_q,
            self.align_code,
            self.no_wrap,
            self.dpr_q,
            self.locale_tag.as_str(),
            self.font_revision,
        )
    }
}

impl Hash for PixelShapeCacheKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key_parts().hash(state);
    }
}

#[derive(Clone, Copy)]
struct PixelShapeLookup<'a> {
    text: &'a str,
    max_width_phys_q: i32,
    font_stack: &'a str,
    font_size_q: u32,
    font_weight: u16,
    line_height_q: u32,
    letter_spacing_q: i32,
    align_code: u8,
    no_wrap: bool,
    dpr_q: u16,
    locale_tag: &'a str,
    font_revision: u64,
}

impl<'a> PixelShapeLookup<'a> {
    fn to_owned_key(self) -> PixelShapeCacheKey {
        PixelShapeCacheKey {
            text: self.text.to_string(),
            max_width_phys_q: self.max_width_phys_q,
            font_stack: self.font_stack.to_string(),
            font_size_q: self.font_size_q,
            font_weight: self.font_weight,
            line_height_q: self.line_height_q,
            letter_spacing_q: self.letter_spacing_q,
            align_code: self.align_code,
            no_wrap: self.no_wrap,
            dpr_q: self.dpr_q,
            locale_tag: self.locale_tag.to_string(),
            font_revision: self.font_revision,
        }
    }
}

impl PixelShapeKeyLike for PixelShapeLookup<'_> {
    #[inline]
    fn key_parts(
        &self,
    ) -> (
        &str,
        i32,
        &str,
        u32,
        u16,
        u32,
        i32,
        u8,
        bool,
        u16,
        &str,
        u64,
    ) {
        (
            self.text,
            self.max_width_phys_q,
            self.font_stack,
            self.font_size_q,
            self.font_weight,
            self.line_height_q,
            self.letter_spacing_q,
            self.align_code,
            self.no_wrap,
            self.dpr_q,
            self.locale_tag,
            self.font_revision,
        )
    }
}

impl<'a> Borrow<dyn PixelShapeKeyLike + 'a> for PixelShapeCacheKey {
    #[inline]
    fn borrow(&self) -> &(dyn PixelShapeKeyLike + 'a) {
        self
    }
}

impl PartialEq for dyn PixelShapeKeyLike + '_ {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.key_parts() == other.key_parts()
    }
}

impl Eq for dyn PixelShapeKeyLike + '_ {}

impl Hash for dyn PixelShapeKeyLike + '_ {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key_parts().hash(state);
    }
}

struct CachedPixelRun {
    font: parley::FontData,
    norm_coords: Box<[i16]>,
    coords_hash: u64,
    size_tenths: u16,
}

#[derive(Debug, Clone, Copy)]
struct PendingPixelGlyph {
    run_index: u32,
    glyph_id: u16,
    /// 未叠加 `rel_base_x_phys` / `rel_base_y_phys` 的原始物理排版偏移。
    x_phys: f32,
    y_phys: f32,
}

/// 缓存的像素文本 HarfRust/Parley 排版结果（独立于绘制原点与图集 UV，跨帧及同帧测宽/绘制 100% 复用）。
struct CachedPixelShape {
    runs: Vec<CachedPixelRun>,
    glyphs: Vec<PendingPixelGlyph>,
    layout_width_phys: f32,
    max_line_width: f32,
    line_count: usize,
    total_height: f32,
    first_visual_top_phys: f32,
    last_visual_bottom_phys: f32,
    /// `[raw_line_end_x_phys, raw_line_top_phys, raw_ascent_plus_descent_phys]`。
    last_caret_raw_phys: Option<[f32; 3]>,
}

/// 项目字体懒加载源描述：散文件走只读 `mmap`（0 Dirty 堆内存），封包/内存仓按需读取。
enum LazyFontSource {
    DiskPath(PathBuf),
    AssetStore {
        store: Arc<dyn AssetStore>,
        logical_path: String,
    },
}

struct LazyProjectFont {
    source: Option<LazyFontSource>,
    /// 该字体首次物化时需注册的全部去重后别名（共享单份 `Blob`）。
    register_aliases: Vec<String>,
    loaded: bool,
}

/// 优先以只读 `mmap` 将磁盘字体零拷贝包装为 `fontique::Blob`（clean file-backed pages，0 Dirty 堆内存）；
/// 仅在 WASM 或不支持 `mmap` 的文件系统上优雅回退 `fs::read`。
fn load_font_blob_from_disk(path: &Path) -> Option<Blob<u8>> {
    let file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        // SAFETY: 字体文件仅以只读方式映射给只读切片访问；与系统字体缓存（fontique/CoreText）语义一致。
        if let Ok(mmap) = unsafe { memmap2::MmapOptions::new().map(&file) } {
            if !mmap.is_empty() {
                return Some(Blob::new(Arc::new(mmap)));
            }
        }
    }
    let bytes = fs::read(path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(Blob::new(Arc::new(bytes)))
}

fn is_generic_css_family(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "sans-serif" | "serif" | "monospace" | "system-ui" | "-apple-system" | "blinkmacsystemfont"
    )
}

fn layout_has_missing_glyphs(layout: &Layout<[u8; 4]>, text: &str) -> bool {
    let mut total_glyphs = 0usize;
    for line in layout.lines() {
        for item in line.items() {
            if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                for g in glyph_run.positioned_glyphs() {
                    total_glyphs += 1;
                    if g.id == 0 {
                        return true;
                    }
                }
            }
        }
    }
    total_glyphs == 0 && text.chars().any(|c| !c.is_whitespace() && !c.is_control())
}

pub struct TextEngine {
    font_cx: FontContext,
    system_fonts_loaded: bool,
    layout_cx: LayoutContext<[u8; 4]>,
    scale_ctx: ScaleContext,
    glyphs: HashMap<GlyphCacheKey, CachedGlyph>,
    shelves: Vec<AtlasShelf>,
    next_shelf_y: u32,
    current_frame: u64,
    atlas_shelf_evictions: u64,
    atlas_full_resets: u64,
    blur_alpha_mask: Vec<u8>,
    blur_scratch: BlurScratch,
    layout_cache: HashMap<LayoutCacheKey, (u64, Vec<CachedPositionedGlyph>, [f32; 3])>,
    measure_cache: HashMap<MeasureCacheKey, (u64, f32)>,
    wrap_height_cache: HashMap<WrapHeightCacheKey, (u64, f32)>,
    pixel_shape_cache: HashMap<PixelShapeCacheKey, (u64, Arc<CachedPixelShape>)>,
    pixel_shape_hits: u64,
    pixel_shape_misses: u64,
    cache_tick: u64,
    font_revision: u64,
    atlas_gen: u64,
    pending_uploads: Vec<AtlasUpload>,
    zh_cn_locale: Option<Language>,
    locale_tag: String,
    pixel_font_fallbacks: Vec<String>,
    pixel_font_alias_fallbacks: HashMap<String, Vec<String>>,
    registered_font_aliases: HashSet<String>,
    lazy_project_fonts: Vec<LazyProjectFont>,
    lazy_font_by_family: HashMap<String, Vec<usize>>,
}

impl TextEngine {
    pub fn new() -> Self {
        // 默认禁用启动期全系统字体扫描，仅在请求系统字体或项目字体缺字回退时懒加载系统字体。
        let font_cx = FontContext {
            collection: Collection::new(CollectionOptions {
                shared: false,
                system_fonts: false,
            }),
            source_cache: SourceCache::default(),
        };
        Self {
            font_cx,
            system_fonts_loaded: false,
            layout_cx: LayoutContext::new(),
            scale_ctx: ScaleContext::new(),
            glyphs: HashMap::new(),
            shelves: Vec::with_capacity(64),
            next_shelf_y: 2,
            current_frame: 1,
            atlas_shelf_evictions: 0,
            atlas_full_resets: 0,
            blur_alpha_mask: Vec::new(),
            blur_scratch: BlurScratch::default(),
            layout_cache: HashMap::new(),
            measure_cache: HashMap::new(),
            wrap_height_cache: HashMap::new(),
            pixel_shape_cache: HashMap::with_capacity(64),
            pixel_shape_hits: 0,
            pixel_shape_misses: 0,
            cache_tick: 1,
            font_revision: 0,
            atlas_gen: 0,
            pending_uploads: Vec::new(),
            zh_cn_locale: Language::parse("zh-Hans-CN").ok(),
            locale_tag: "zh-Hans-CN".into(),
            pixel_font_fallbacks: Vec::new(),
            pixel_font_alias_fallbacks: HashMap::new(),
            registered_font_aliases: HashSet::new(),
            lazy_project_fonts: Vec::new(),
            lazy_font_by_family: HashMap::new(),
        }
    }

    /// 推进帧边界计数（供帧感知货架级 LRU 回收识别上一帧及更早的冷货架，避免在帧中途覆盖活跃字形）。
    pub fn begin_frame(&mut self) {
        self.current_frame = self.current_frame.wrapping_add(1).max(1);
    }

    /// 返回当前字体注册/回退链版本号（每次新字体注册或回退链变更递增）。
    #[inline]
    pub fn font_revision(&self) -> u64 {
        self.font_revision
    }

    fn reset_atlas(&mut self) {
        self.shelves.clear();
        self.next_shelf_y = 2;
        self.glyphs.clear();
        self.layout_cache.clear();
        self.atlas_gen = self.atlas_gen.wrapping_add(1);
    }

    fn invalidate_font_caches(&mut self, clear_atlas: bool) {
        self.font_revision = self.font_revision.wrapping_add(1);
        self.pixel_shape_cache.clear();
        self.layout_cache.clear();
        self.measure_cache.clear();
        self.wrap_height_cache.clear();
        if clear_atlas {
            self.reset_atlas();
        }
    }

    /// 设置像素排版使用的动态项目字体回退链（自动去重并清理缓存）。
    pub fn set_pixel_font_fallbacks(&mut self, fallbacks: Vec<String>) {
        let mut clean = Vec::with_capacity(fallbacks.len());
        for raw in fallbacks {
            let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
            if trimmed.is_empty() {
                continue;
            }
            if !clean.iter().any(|s: &String| s.eq_ignore_ascii_case(trimmed)) {
                clean.push(trimmed.to_string());
            }
        }
        if self.pixel_font_fallbacks != clean {
            self.pixel_font_fallbacks = clean;
            self.invalidate_font_caches(false);
        }
    }

    /// 返回当前像素字体回退链切片。
    pub fn pixel_font_fallbacks(&self) -> &[String] {
        &self.pixel_font_fallbacks
    }

    /// 切换 OpenType `locl` 语言标记（例如 `"zh-Hans-CN"` / `"zh-Hant-TW"` / `"ja-JP"` / `"ko-KR"` / `"en-US"`）。
    pub fn set_locale(&mut self, bcp47: &str) {
        if self.locale_tag == bcp47 {
            return;
        }
        self.locale_tag = bcp47.to_string();
        self.zh_cn_locale = Language::parse(bcp47)
            .ok()
            .or_else(|| Language::parse("zh-Hans-CN").ok());
        self.layout_cache.clear();
        self.measure_cache.clear();
        self.wrap_height_cache.clear();
    }

    fn register_blob_with_aliases(&mut self, blob: Blob<u8>, aliases: &[&str]) {
        // 1. 先按字体内部名称注册（仅解析一次 OpenType 表）
        let registered = self.font_cx.collection.register_fonts(blob.clone(), None);
        let mut native_families: Vec<String> = Vec::with_capacity(registered.len());
        for (fid, _) in &registered {
            if let Some(name) = self.font_cx.collection.family_name(*fid) {
                native_families.push(name.to_ascii_lowercase());
            }
        }
        // 2. 仅对与字体内部家族名不同的 CSS 别名执行一次额外别名注册，避免对 20–30MB CJK 字体重复解析两遍表
        let mut seen_aliases: HashSet<String> = HashSet::new();
        for raw_alias in aliases {
            let clean = raw_alias.trim().trim_matches('"').trim_matches('\'');
            if clean.is_empty() {
                continue;
            }
            let low = clean.to_ascii_lowercase();
            self.registered_font_aliases.insert(low.clone());
            if native_families.iter().any(|n| n == &low) || !seen_aliases.insert(low) {
                continue;
            }
            let ov = FontInfoOverride {
                family_name: Some(clean),
                ..Default::default()
            };
            self.font_cx
                .collection
                .register_fonts(blob.clone(), Some(ov));
        }
    }

    fn register_font_blob(&mut self, css_alias: &str, blob: Blob<u8>) -> bool {
        self.register_blob_with_aliases(blob, &[css_alias]);
        self.invalidate_font_caches(true);
        true
    }

    /// 懒注册磁盘上的项目自定义字体：启动期仅登记路径与别名索引（0 次 mmap / 0 次 OpenType 表解析），
    /// 直到文本排版真正请求到对应 CSS `font-family` 时才按需零拷贝 `mmap` 物化。
    pub fn register_lazy_font_file(&mut self, css_alias: &str, path: PathBuf) -> bool {
        if !path.is_file() {
            return false;
        }
        let mut clean_aliases: Vec<String> = Vec::new();
        let mut add_alias = |raw: &str| {
            let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
            if trimmed.is_empty() || is_generic_css_family(trimmed) {
                return;
            }
            if !clean_aliases
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(trimmed))
            {
                clean_aliases.push(trimmed.to_string());
            }
        };
        add_alias(css_alias);
        add_alias(crate::canonical_font_alias(css_alias));
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            add_alias(stem);
        }
        if clean_aliases.is_empty() {
            return false;
        }

        let font_idx = self.lazy_project_fonts.len();
        let mut mapped_keys: Vec<String> = Vec::with_capacity(clean_aliases.len());
        for alias in &clean_aliases {
            let low = alias.to_ascii_lowercase();
            self.registered_font_aliases.insert(low.clone());
            mapped_keys.push(low);
        }
        self.lazy_project_fonts.push(LazyProjectFont {
            source: Some(LazyFontSource::DiskPath(path)),
            register_aliases: clean_aliases,
            loaded: false,
        });
        for key in mapped_keys {
            let bucket = self.lazy_font_by_family.entry(key).or_default();
            if !bucket.contains(&font_idx) {
                bucket.push(font_idx);
            }
        }
        true
    }

    /// 从内存字节直接注册项目自定义字体（供 `AssetStore` / `.sakipak` 纯数据加载使用）。
    pub fn register_font_bytes(&mut self, css_alias: &str, data: Vec<u8>) -> bool {
        if data.is_empty() {
            return false;
        }
        self.register_font_blob(css_alias, Blob::new(Arc::new(data)))
    }

    /// 注册项目自定义字体（优先只读 `mmap` 零拷贝映射，同时按原始家族名与 CSS 别名注册）。
    pub fn register_font_file(&mut self, css_alias: &str, path: &Path) -> bool {
        let Some(blob) = load_font_blob_from_disk(path) else {
            return false;
        };
        self.register_font_blob(css_alias, blob)
    }

    fn materialize_lazy_font(&mut self, font_idx: usize) -> bool {
        let Some(entry) = self.lazy_project_fonts.get_mut(font_idx) else {
            return false;
        };
        if entry.loaded {
            return false;
        }
        entry.loaded = true;
        let Some(source) = entry.source.take() else {
            return false;
        };
        let aliases = std::mem::take(&mut entry.register_aliases);

        let blob = match source {
            LazyFontSource::DiskPath(path) => load_font_blob_from_disk(&path),
            LazyFontSource::AssetStore {
                store,
                logical_path,
            } => store
                .read_bytes(&logical_path)
                .ok()
                .filter(|b| !b.is_empty())
                .map(|b| Blob::new(Arc::new(b))),
        };
        let Some(blob) = blob else {
            return false;
        };

        // 同一字体文件仅构造单份 Blob，内部名与必要别名共享同一 Blob ID（跳过与内部家族名重复的二次解析）
        let alias_refs: Vec<&str> = aliases.iter().map(String::as_str).collect();
        self.register_blob_with_aliases(blob, &alias_refs);
        self.font_revision = self.font_revision.wrapping_add(1);
        true
    }

    fn ensure_lazy_fonts_for_families(&mut self, css_list: &str) -> bool {
        let mut loaded_any = false;
        let mut to_load: Vec<usize> = Vec::new();
        for raw in css_list.split(',') {
            let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
            if trimmed.is_empty() || is_generic_css_family(trimmed) {
                continue;
            }
            for cand in [trimmed, crate::canonical_font_alias(trimmed)] {
                let low = cand.to_ascii_lowercase();
                if let Some(indices) = self.lazy_font_by_family.get(&low) {
                    for &idx in indices {
                        if self
                            .lazy_project_fonts
                            .get(idx)
                            .is_some_and(|f| !f.loaded)
                            && !to_load.contains(&idx)
                        {
                            to_load.push(idx);
                        }
                    }
                }
            }
        }
        for idx in to_load {
            if self.materialize_lazy_font(idx) {
                loaded_any = true;
            }
        }
        loaded_any
    }

    fn materialize_next_lazy_font_in_stack(&mut self, normalized_stack: &str) -> bool {
        let mut next_idx: Option<usize> = None;
        'outer: for raw in normalized_stack.split(',') {
            let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
            if trimmed.is_empty() || is_generic_css_family(trimmed) {
                continue;
            }
            let low = trimmed.to_ascii_lowercase();
            if let Some(indices) = self.lazy_font_by_family.get(&low) {
                for &idx in indices {
                    if self
                        .lazy_project_fonts
                        .get(idx)
                        .is_some_and(|f| !f.loaded)
                    {
                        next_idx = Some(idx);
                        break 'outer;
                    }
                }
            }
        }
        next_idx.is_some_and(|idx| self.materialize_lazy_font(idx))
    }

    fn ensure_system_fonts_loaded(&mut self) -> bool {
        if self.system_fonts_loaded {
            return false;
        }
        self.font_cx.collection.load_system_fonts();
        self.system_fonts_loaded = true;
        true
    }

    fn prepare_initial_fonts_for_stack(&mut self, primary_stack: &str, normalized_stack: &str) {
        self.ensure_lazy_fonts_for_families(primary_stack);
        if self.system_fonts_loaded {
            return;
        }
        // 若主请求栈中至少有一个非通用字体已存在于当前 collection（项目字体），先不扫描系统字体；
        // 仅当主请求字体完全不在项目字体中时，优先尝试首个项目回退字体，若仍无则按需加载系统字体。
        let mut has_primary_in_collection = false;
        for raw in primary_stack.split(',') {
            let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
            if trimmed.is_empty() || is_generic_css_family(trimmed) {
                continue;
            }
            let mapped = crate::canonical_font_alias(trimmed);
            if self.font_cx.collection.family_id(trimmed).is_some()
                || (mapped != trimmed && self.font_cx.collection.family_id(mapped).is_some())
            {
                has_primary_in_collection = true;
                break;
            }
        }
        if !has_primary_in_collection {
            let has_non_generic_primary = primary_stack.split(',').any(|raw| {
                let t = raw.trim().trim_matches('"').trim_matches('\'');
                !t.is_empty() && !is_generic_css_family(t)
            });
            if has_non_generic_primary {
                // 显式请求了非项目字体（如系统字体 `"PingFang SC"` / `"JetBrains Mono"`），直接按需加载系统字体
                self.ensure_system_fonts_loaded();
            } else if !self.materialize_next_lazy_font_in_stack(normalized_stack) {
                // 请求为空或通用族（如 `sans-serif`）且无项目懒字体可兜底时，按需加载系统字体
                let has_any_in_stack = normalized_stack.split(',').any(|raw| {
                    let t = raw.trim().trim_matches('"').trim_matches('\'');
                    !t.is_empty()
                        && !is_generic_css_family(t)
                        && self.font_cx.collection.family_id(t).is_some()
                });
                if !has_any_in_stack {
                    self.ensure_system_fonts_loaded();
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_layout_with_lazy_fonts(
        &mut self,
        primary_stack: &str,
        normalized_stack: &str,
        eff_text: &str,
        dpr: f32,
        font_size: f32,
        font_weight: f32,
        eff_line_h: f32,
        letter_spacing: f32,
        eff_locale: Option<Language>,
        rich_ranges: Option<&[(std::ops::Range<usize>, f32)]>,
        max_advance: Option<f32>,
    ) -> Layout<[u8; 4]> {
        self.prepare_initial_fonts_for_stack(primary_stack, normalized_stack);

        loop {
            let mut builder = self
                .layout_cx
                .ranged_builder(&mut self.font_cx, eff_text, dpr, true);
            builder.push_default(StyleProperty::FontFamily(FontFamily::Source(
                std::borrow::Cow::Borrowed(normalized_stack),
            )));
            builder.push_default(StyleProperty::FontSize(font_size));
            builder.push_default(StyleProperty::FontWeight(FontWeight::new(font_weight)));
            builder.push_default(StyleProperty::LineHeight(LineHeight::Absolute(eff_line_h)));
            if letter_spacing.abs() > 0.001 {
                builder.push_default(StyleProperty::LetterSpacing(letter_spacing));
            }
            if let Some(loc) = eff_locale {
                builder.push_default(StyleProperty::Locale(Some(loc)));
            }
            builder.push_default(StyleProperty::Brush([255, 255, 255, 255]));
            if let Some(ranges) = rich_ranges {
                for (range, mult) in ranges {
                    builder.push(StyleProperty::FontSize(font_size * *mult), range.clone());
                }
            }

            let mut layout: Layout<[u8; 4]> = builder.build(eff_text);
            layout.break_all_lines(max_advance);

            if !layout_has_missing_glyphs(&layout, eff_text) {
                return layout;
            }
            // 检测到缺字（.notdef）：先按回退栈顺序懒加载下一个项目字体，仍缺字时再懒加载系统字体
            if self.materialize_next_lazy_font_in_stack(normalized_stack) {
                continue;
            }
            if self.ensure_system_fonts_loaded() {
                continue;
            }
            return layout;
        }
    }

    pub fn take_uploads(&mut self) -> Vec<AtlasUpload> {
        let uploads = std::mem::take(&mut self.pending_uploads);
        // 宿主取出上传块即意味着当前帧所有文字已完成提交，推进帧号以便后续帧安全回收冷货架
        self.current_frame = self.current_frame.wrapping_add(1).max(1);
        uploads
    }

    fn resolve_effective_locale(&self, locale_override: Option<&str>) -> Option<Language> {
        match locale_override {
            Some(bcp47) => Language::parse(bcp47).ok().or(self.zh_cn_locale),
            None => self.zh_cn_locale,
        }
    }

    /// 精确测量单行文本逻辑宽度（带 LRU 缓存，支持中英混排与等宽字体，供代码编辑器零重排光标定位与渲染使用）。
    /// 默认以纯文本（`parse_rich = false`）测量，保持与代码编辑器既有调用完全兼容。
    pub fn measure_text_width(
        &mut self,
        text: &str,
        font_family: &str,
        font_size: f32,
        pixel_scale: [f32; 2],
    ) -> f32 {
        self.measure_text_width_with_opts(
            text,
            font_family,
            font_size,
            pixel_scale,
            TextRenderOptions::plain(),
        )
    }

    /// 带显式渲染选项的单行文本宽度测量（支持 `parse_rich`、`rich_size_clamp` 与 `locale_override`）。
    pub fn measure_text_width_with_opts(
        &mut self,
        text: &str,
        font_family: &str,
        font_size: f32,
        pixel_scale: [f32; 2],
        opts: TextRenderOptions<'_>,
    ) -> f32 {
        self.measure_styled_text_width(text, font_family, font_size, 400, 0.0, pixel_scale, opts)
    }

    /// 精确测量带真实字重（`font_weight`）与字距（`letter_spacing`）的单行文本逻辑宽度（带 LRU 缓存）。
    /// 解决粗体/高字距文本使用默认 `400 / 0.0` 测宽严重低估的问题，与 `layout_text_with_caret` 排版度量严格一致。
    #[allow(clippy::too_many_arguments)]
    pub fn measure_styled_text_width(
        &mut self,
        text: &str,
        font_family: &str,
        font_size: f32,
        font_weight: u16,
        letter_spacing: f32,
        pixel_scale: [f32; 2],
        opts: TextRenderOptions<'_>,
    ) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let scale_x = pixel_scale[0].max(0.5);
        let scale_y = pixel_scale[1].max(0.5);
        let dpr = ((scale_x + scale_y) * 0.5).clamp(1.0, 4.0);
        let clamped_weight = font_weight.clamp(100, 900);
        let eff_ls = if letter_spacing.abs() > 0.01 {
            letter_spacing
        } else {
            0.0
        };
        let clamp_q = quantize_rich_size_clamp(opts.parse_rich, opts.rich_size_clamp);
        let mkey = MeasureCacheKey {
            text: text.to_string(),
            font_family: font_family.to_string(),
            font_size_tenths: (font_size.clamp(4.0, 256.0) * 10.0).round() as u16,
            font_weight: clamped_weight,
            letter_spacing_tenths: (eff_ls.clamp(-100.0, 200.0) * 10.0).round() as i16,
            dpr_q: (dpr * 100.0).round() as u16,
            parse_rich: opts.parse_rich,
            rich_size_clamp: clamp_q,
            locale_override: opts.locale_override.map(str::to_string),
        };
        self.cache_tick = self.cache_tick.wrapping_add(1);
        let tick = self.cache_tick;
        if let Some(entry) = self.measure_cache.get_mut(&mkey) {
            entry.0 = tick;
            return entry.1;
        }
        let normalized_stack = build_sc_font_stack(font_family);
        let rich_parsed = if opts.parse_rich {
            extract_plain_and_size_ranges(text, opts.rich_size_clamp)
        } else {
            None
        };
        let eff_text = rich_parsed.as_ref().map(|(p, _)| p.as_str()).unwrap_or(text);

        let eff_locale = self.resolve_effective_locale(opts.locale_override);
        let rich_ranges = rich_parsed.as_ref().map(|(_, r)| r.as_slice());

        let layout = self.build_layout_with_lazy_fonts(
            font_family,
            &normalized_stack,
            eff_text,
            dpr,
            font_size,
            clamped_weight as f32,
            font_size * 1.4,
            eff_ls,
            eff_locale,
            rich_ranges,
            None,
        );
        // 必须使用 `full_width()` 而非 `width()`，否则前导/尾随空白（例如代码缩进与 token 间空格）会被裁成 0 宽
        let w = layout.full_width() / dpr;
        if self.measure_cache.len() >= 4096 {
            let mut ticks: Vec<u64> = self.measure_cache.values().map(|(t, _)| *t).collect();
            let cut_idx = ticks.len() / 4;
            let (_, cutoff, _) = ticks.select_nth_unstable(cut_idx);
            let cutoff = *cutoff;
            self.measure_cache.retain(|_, (t, _)| *t > cutoff);
        }
        self.measure_cache.insert(mkey, (tick, w));
        w
    }

    /// 精确测量给定最大宽度下自动折行后的逻辑高度（行数 × 行高），供 `nvl2`/`nvl6` 整块垂直居中预计算使用。
    #[allow(clippy::too_many_arguments)]
    pub fn measure_wrapped_height(
        &mut self,
        text: &str,
        max_width: f32,
        font_family: &str,
        font_size: f32,
        font_weight: u16,
        line_height: f32,
        letter_spacing: f32,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let eff_line_h = if line_height > 4.0 {
            line_height
        } else {
            font_size * line_height.max(1.2)
        };
        if text.is_empty() || max_width <= 4.0 {
            return eff_line_h;
        }
        let scale_x = pixel_scale[0].max(0.5);
        let scale_y = pixel_scale[1].max(0.5);
        let dpr = ((scale_x + scale_y) * 0.5).clamp(1.0, 4.0);
        let wkey = WrapHeightCacheKey {
            text: text.to_string(),
            max_width_q: (max_width * scale_x * 4.0).round() as i32,
            font_family: font_family.to_string(),
            font_size_tenths: (font_size.clamp(4.0, 256.0) * 10.0).round() as u16,
            font_weight: font_weight.clamp(100, 900),
            line_height_tenths: (eff_line_h.clamp(4.0, 512.0) * 10.0).round() as u16,
            letter_spacing_tenths: (letter_spacing.clamp(-100.0, 200.0) * 10.0).round() as i16,
            dpr_q: (dpr * 100.0).round() as u16,
        };
        self.cache_tick = self.cache_tick.wrapping_add(1);
        let tick = self.cache_tick;
        if let Some(entry) = self.wrap_height_cache.get_mut(&wkey) {
            entry.0 = tick;
            return entry.1;
        }
        let normalized_stack = build_sc_font_stack(font_family);

        let rich_parsed = extract_plain_and_size_ranges(text, None);
        let eff_text = rich_parsed.as_ref().map(|(p, _)| p.as_str()).unwrap_or(text);
        let rich_ranges = rich_parsed.as_ref().map(|(_, r)| r.as_slice());

        let layout = self.build_layout_with_lazy_fonts(
            font_family,
            &normalized_stack,
            eff_text,
            dpr,
            font_size,
            font_weight.clamp(100, 900) as f32,
            eff_line_h,
            if letter_spacing.abs() > 0.01 {
                letter_spacing
            } else {
                0.0
            },
            self.zh_cn_locale,
            rich_ranges,
            Some(max_width * scale_x),
        );
        let rows = layout.lines().count().max(1);
        let h = rows as f32 * eff_line_h;
        if self.wrap_height_cache.len() >= 4096 {
            let mut ticks: Vec<u64> = self.wrap_height_cache.values().map(|(t, _)| *t).collect();
            let cut_idx = ticks.len() / 4;
            let (_, cutoff, _) = ticks.select_nth_unstable(cut_idx);
            let cutoff = *cutoff;
            self.wrap_height_cache.retain(|_, (t, _)| *t > cutoff);
        }
        self.wrap_height_cache.insert(wkey, (tick, h));
        h
    }

    /// 分桶货架式分配图集矩形，支持帧感知货架级 LRU 局部回收（绝不在帧中途覆写本帧活跃字形）。
    /// 返回 `(ax, ay, shelf_idx)`。
    fn alloc_atlas_rect(
        &mut self,
        w: u32,
        h: u32,
        key: GlyphCacheKey,
    ) -> Option<(u32, u32, usize)> {
        if w == 0 || h == 0 || w + 4 >= ATLAS_SIZE || h + 4 >= ATLAS_SIZE {
            return None;
        }
        let now = self.current_frame;

        // 1. 优先在高度紧致匹配的现有货架上继续横排（减少垂直空洞浪费）
        let tight_max_h = h.saturating_add((h / 3).max(8));
        let mut best_tight: Option<(usize, u32)> = None;
        for (idx, shelf) in self.shelves.iter().enumerate() {
            if shelf.height >= h
                && shelf.height <= tight_max_h
                && shelf.cursor_x + w + 2 < ATLAS_SIZE
            {
                if best_tight.is_none_or(|(_, bh)| shelf.height < bh) {
                    best_tight = Some((idx, shelf.height));
                }
            }
        }
        if let Some((idx, _)) = best_tight {
            let shelf = &mut self.shelves[idx];
            let ax = shelf.cursor_x;
            let ay = shelf.y;
            shelf.cursor_x += w + 2;
            shelf.last_used_frame = now;
            shelf.keys.push(key);
            return Some((ax, ay, idx));
        }

        // 2. 尝试在图集底部开辟新的高度分桶货架
        let bucket_h = quantize_shelf_height(h).min(ATLAS_SIZE - 4);
        if self.next_shelf_y + bucket_h + 2 < ATLAS_SIZE {
            let ay = self.next_shelf_y;
            self.next_shelf_y += bucket_h + 2;
            let idx = self.shelves.len();
            self.shelves.push(AtlasShelf {
                y: ay,
                height: bucket_h,
                cursor_x: 2 + w + 2,
                last_used_frame: now,
                keys: vec![key],
            });
            return Some((2, ay, idx));
        }

        // 3. 底部已满时，先放宽高度上限寻找仍有水平空位的现有货架（避免不必要淘汰）
        let mut best_loose: Option<(usize, u32)> = None;
        for (idx, shelf) in self.shelves.iter().enumerate() {
            if shelf.height >= h && shelf.cursor_x + w + 2 < ATLAS_SIZE {
                if best_loose.is_none_or(|(_, bh)| shelf.height < bh) {
                    best_loose = Some((idx, shelf.height));
                }
            }
        }
        if let Some((idx, _)) = best_loose {
            let shelf = &mut self.shelves[idx];
            let ax = shelf.cursor_x;
            let ay = shelf.y;
            shelf.cursor_x += w + 2;
            shelf.last_used_frame = now;
            shelf.keys.push(key);
            return Some((ax, ay, idx));
        }

        // 4. 货架级帧感知 LRU 局部回收：仅淘汰 `last_used_frame < current_frame` 的冷货架，
        //    确保本帧已发射的 `GlyphQuad` UV 100% 有效、热货架零重光栅化。
        let evict_tight_max_h = h.saturating_add((h / 2).max(16));
        let mut best_cold_tight: Option<(usize, u64, u32)> = None;
        let mut best_cold_any: Option<(usize, u64, u32)> = None;
        for (idx, shelf) in self.shelves.iter().enumerate() {
            if shelf.last_used_frame >= now || shelf.height < h {
                continue;
            }
            let cand = (idx, shelf.last_used_frame, shelf.height);
            if shelf.height <= evict_tight_max_h {
                if best_cold_tight
                    .is_none_or(|(_, bf, bh)| cand.1 < bf || (cand.1 == bf && cand.2 < bh))
                {
                    best_cold_tight = Some(cand);
                }
            }
            if best_cold_any
                .is_none_or(|(_, bf, bh)| cand.1 < bf || (cand.1 == bf && cand.2 < bh))
            {
                best_cold_any = Some(cand);
            }
        }
        if let Some((evict_idx, _, _)) = best_cold_tight.or(best_cold_any) {
            let old_keys = std::mem::take(&mut self.shelves[evict_idx].keys);
            for old_key in old_keys {
                self.glyphs.remove(&old_key);
            }
            self.layout_cache.clear();
            self.atlas_shelf_evictions = self.atlas_shelf_evictions.wrapping_add(1);
            let shelf = &mut self.shelves[evict_idx];
            let ay = shelf.y;
            shelf.cursor_x = 2 + w + 2;
            shelf.last_used_frame = now;
            shelf.keys.push(key);
            return Some((2, ay, evict_idx));
        }

        // 5. 若所有单条冷货架都矮于 `h`，合并一段连续相邻冷货架为一条更高货架
        let mut best_merge: Option<(usize, usize, u64, u32)> = None;
        for start in 0..self.shelves.len() {
            if self.shelves[start].last_used_frame >= now {
                continue;
            }
            let y0 = self.shelves[start].y;
            let mut max_frame = self.shelves[start].last_used_frame;
            for end in start..self.shelves.len() {
                if self.shelves[end].last_used_frame >= now {
                    break;
                }
                max_frame = max_frame.max(self.shelves[end].last_used_frame);
                let span_h = (self.shelves[end].y + self.shelves[end].height).saturating_sub(y0);
                if span_h >= h {
                    let cand = (start, end, max_frame, span_h);
                    if best_merge
                        .is_none_or(|(_, _, bf, bh)| cand.2 < bf || (cand.2 == bf && cand.3 < bh))
                    {
                        best_merge = Some(cand);
                    }
                    break;
                }
            }
        }
        if let Some((start, end, _, merged_h)) = best_merge {
            for idx in start..=end {
                let old_keys = std::mem::take(&mut self.shelves[idx].keys);
                for old_key in old_keys {
                    self.glyphs.remove(&old_key);
                }
            }
            let merged_y = self.shelves[start].y;
            if end > start {
                self.shelves.drain((start + 1)..=end);
                // 同步更新后续货架内字形的 `shelf_idx`
                for (new_idx, shelf) in self.shelves.iter().enumerate().skip(start + 1) {
                    for &k in &shelf.keys {
                        if let Some(g) = self.glyphs.get_mut(&k) {
                            g.shelf_idx = new_idx;
                        }
                    }
                }
            }
            self.layout_cache.clear();
            self.atlas_shelf_evictions = self
                .atlas_shelf_evictions
                .wrapping_add((end - start + 1) as u64);
            let shelf = &mut self.shelves[start];
            shelf.y = merged_y;
            shelf.height = merged_h;
            shelf.cursor_x = 2 + w + 2;
            shelf.last_used_frame = now;
            shelf.keys.push(key);
            return Some((2, merged_y, start));
        }

        // 6. 最终极端兜底：单帧内全部货架都被同时引用且占满整个 2048×2048，回退整表重置
        self.reset_atlas();
        self.atlas_full_resets = self.atlas_full_resets.wrapping_add(1);
        let ay = self.next_shelf_y;
        self.next_shelf_y += bucket_h + 2;
        self.shelves.push(AtlasShelf {
            y: ay,
            height: bucket_h,
            cursor_x: 2 + w + 2,
            last_used_frame: now,
            keys: vec![key],
        });
        Some((2, ay, 0))
    }

    fn rasterize_glyph(
        &mut self,
        font_data: &parley::FontData,
        glyph_id: u16,
        phys_font_size: f32,
        norm_coords: &[i16],
    ) -> Option<CachedGlyph> {
        self.rasterize_glyph_with_blur(font_data, glyph_id, phys_font_size, norm_coords, 0.0)
    }

    fn rasterize_glyph_with_blur(
        &mut self,
        font_data: &parley::FontData,
        glyph_id: u16,
        phys_font_size: f32,
        norm_coords: &[i16],
        blur_sigma_phys: f32,
    ) -> Option<CachedGlyph> {
        let size_tenths = (phys_font_size.clamp(6.0, 256.0) * 10.0).round() as u16;
        let coords_hash = hash_norm_coords(norm_coords);
        let blur_sigma_half_px = quantize_blur_sigma_half_px(blur_sigma_phys);
        self.rasterize_glyph_prehashed(
            font_data,
            glyph_id,
            size_tenths,
            norm_coords,
            coords_hash,
            blur_sigma_half_px,
        )
    }

    fn rasterize_glyph_prehashed(
        &mut self,
        font_data: &parley::FontData,
        glyph_id: u16,
        size_tenths: u16,
        norm_coords: &[i16],
        coords_hash: u64,
        blur_sigma_half_px: u16,
    ) -> Option<CachedGlyph> {
        let now = self.current_frame;
        let key = GlyphCacheKey {
            font_id: font_data.data.id(),
            font_index: font_data.index,
            glyph_id,
            size_tenths,
            coords_hash,
            blur_sigma_half_px,
        };
        if let Some(g) = self.glyphs.get_mut(&key) {
            g.last_used_frame = now;
            let cached = *g;
            if cached.shelf_idx < self.shelves.len() {
                self.shelves[cached.shelf_idx].last_used_frame = now;
            }
            return Some(cached);
        }

        let fref = FontRef::from_index(font_data.data.as_ref(), font_data.index as usize)?;
        let mut builder = self
            .scale_ctx
            .builder(fref)
            .size(size_tenths as f32 / 10.0)
            .hint(true);
        if !norm_coords.is_empty() {
            builder = builder.normalized_coords(norm_coords);
        }
        let mut scaler = builder.build();

        let rendered = Render::new(&[
            Source::Outline,
            Source::Bitmap(StrikeWith::BestFit),
        ])
        .render(&mut scaler, glyph_id);

        let Some(img) = rendered else {
            let empty = CachedGlyph {
                uv: [0.0; 4],
                width_phys: 0.0,
                height_phys: 0.0,
                left_phys: 0.0,
                top_phys: 0.0,
                shelf_idx: usize::MAX,
                last_used_frame: now,
            };
            self.glyphs.insert(key, empty);
            return Some(empty);
        };

        let gw = img.placement.width;
        let gh = img.placement.height;
        if gw == 0 || gh == 0 {
            let empty = CachedGlyph {
                uv: [0.0; 4],
                width_phys: 0.0,
                height_phys: 0.0,
                left_phys: 0.0,
                top_phys: 0.0,
                shelf_idx: usize::MAX,
                last_used_frame: now,
            };
            self.glyphs.insert(key, empty);
            return Some(empty);
        }

        let inv = 1.0 / ATLAS_SIZE as f32;

        if blur_sigma_half_px == 0 {
            let (ax, ay, shelf_idx) = self.alloc_atlas_rect(gw, gh, key)?;
            let mut rgba = Vec::with_capacity((gw * gh * 4) as usize);
            match img.content {
                swash::scale::image::Content::Mask => {
                    for &cov in &img.data {
                        rgba.extend_from_slice(&[255, 255, 255, cov]);
                    }
                }
                swash::scale::image::Content::Color => {
                    rgba.extend_from_slice(&img.data);
                }
                swash::scale::image::Content::SubpixelMask => {
                    for px in img.data.chunks_exact(4) {
                        let avg = ((px[0] as u16 + px[1] as u16 + px[2] as u16) / 3) as u8;
                        rgba.extend_from_slice(&[255, 255, 255, avg]);
                    }
                }
            }

            self.pending_uploads.push(AtlasUpload {
                x: ax,
                y: ay,
                w: gw,
                h: gh,
                rgba,
            });

            let cached = CachedGlyph {
                uv: [
                    ax as f32 * inv,
                    ay as f32 * inv,
                    (ax + gw) as f32 * inv,
                    (ay + gh) as f32 * inv,
                ],
                width_phys: gw as f32,
                height_phys: gh as f32,
                left_phys: img.placement.left as f32,
                top_phys: img.placement.top as f32,
                shelf_idx,
                last_used_frame: now,
            };
            self.glyphs.insert(key, cached);
            return Some(cached);
        }

        // 真二维可分离高斯模糊阴影字形：复用内部 scratch 缓冲 + 能量守恒降采样（linear_sampler 无阶梯采样）
        // + 四周 1px 全透明白保护边打包入图集，彻底消除临时堆分配风暴并缩小图集占用至约 1/4。
        let pixel_count = (gw * gh) as usize;
        self.blur_alpha_mask.clear();
        self.blur_alpha_mask.reserve(pixel_count);
        match img.content {
            swash::scale::image::Content::Mask => {
                self.blur_alpha_mask
                    .extend_from_slice(&img.data[..pixel_count.min(img.data.len())]);
                self.blur_alpha_mask.resize(pixel_count, 0);
            }
            swash::scale::image::Content::Color => {
                for px in img.data.chunks_exact(4) {
                    self.blur_alpha_mask.push(px[3]);
                }
                self.blur_alpha_mask.resize(pixel_count, 0);
            }
            swash::scale::image::Content::SubpixelMask => {
                for px in img.data.chunks_exact(4) {
                    let avg = ((px[0] as u16 + px[1] as u16 + px[2] as u16) / 3) as u8;
                    self.blur_alpha_mask.push(avg);
                }
                self.blur_alpha_mask.resize(pixel_count, 0);
            }
        }

        let eff_sigma = blur_sigma_half_px as f32 * 0.5;
        let ds = choose_atlas_blur_downsample(gw as usize, gh as usize, eff_sigma);
        let (out_w, out_h, pad_phys) = gaussian_blur_alpha_mask_into(
            &self.blur_alpha_mask,
            gw as usize,
            gh as usize,
            eff_sigma,
            ds,
            &mut self.blur_scratch,
        );

        // 上传带 1px 透明白保护边，杜绝双线性采样器在货架复用后采到邻字或陈旧纹素
        let upload_w = out_w as u32 + 2;
        let upload_h = out_h as u32 + 2;
        let (ax, ay, shelf_idx) = self.alloc_atlas_rect(upload_w, upload_h, key)?;
        let mut rgba = vec![255u8; (upload_w * upload_h * 4) as usize];
        // 将全部像素 Alpha 清零，再写入内部模糊 Alpha 矩阵
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 0;
        }
        let stride = upload_w as usize * 4;
        let blurred = &self.blur_scratch.blurred;
        for y in 0..out_h {
            let src_row = &blurred[y * out_w..(y + 1) * out_w];
            let dst_off = (y + 1) * stride + 4;
            for x in 0..out_w {
                rgba[dst_off + x * 4 + 3] = src_row[x];
            }
        }

        self.pending_uploads.push(AtlasUpload {
            x: ax,
            y: ay,
            w: upload_w,
            h: upload_h,
            rgba,
        });

        let cached = CachedGlyph {
            uv: [
                (ax + 1) as f32 * inv,
                (ay + 1) as f32 * inv,
                (ax + 1 + out_w as u32) as f32 * inv,
                (ay + 1 + out_h as u32) as f32 * inv,
            ],
            width_phys: (out_w * ds) as f32,
            height_phys: (out_h * ds) as f32,
            left_phys: img.placement.left as f32 - pad_phys as f32,
            top_phys: img.placement.top as f32 + pad_phys as f32,
            shelf_idx,
            last_used_frame: now,
        };
        self.glyphs.insert(key, cached);
        Some(cached)
    }

    /// 基于 `parley` + `zh-Hans-CN` + 物理像素精确对齐排版一段文本。
    #[allow(clippy::too_many_arguments)]
    pub fn layout_text(
        &mut self,
        text: &str,
        rect: [f32; 4],
        padding: [f32; 4],
        font_family: &str,
        font_size: f32,
        font_weight: u16,
        line_height: f32,
        letter_spacing: f32,
        text_align: &str,
        color: [f32; 4],
        glow_color: Option<[f32; 4]>,
        typewriter_char_blur: Option<TypewriterFadeState<'_>>,
        v_center: bool,
        no_wrap: bool,
        pixel_scale: [f32; 2],
    ) -> Vec<GlyphQuad> {
        self.layout_text_with_opts(
            text,
            rect,
            padding,
            font_family,
            font_size,
            font_weight,
            line_height,
            letter_spacing,
            text_align,
            color,
            glow_color,
            typewriter_char_blur,
            v_center,
            no_wrap,
            pixel_scale,
            TextRenderOptions::rich(),
        )
    }

    /// 带显式渲染选项的文本排版（支持 `parse_rich`、`rich_size_clamp` 与 `locale_override`）。
    #[allow(clippy::too_many_arguments)]
    pub fn layout_text_with_opts(
        &mut self,
        text: &str,
        rect: [f32; 4],
        padding: [f32; 4],
        font_family: &str,
        font_size: f32,
        font_weight: u16,
        line_height: f32,
        letter_spacing: f32,
        text_align: &str,
        color: [f32; 4],
        glow_color: Option<[f32; 4]>,
        typewriter_char_blur: Option<TypewriterFadeState<'_>>,
        v_center: bool,
        no_wrap: bool,
        pixel_scale: [f32; 2],
        opts: TextRenderOptions<'_>,
    ) -> Vec<GlyphQuad> {
        self.layout_text_with_caret_with_opts(
            text,
            rect,
            padding,
            font_family,
            font_size,
            font_weight,
            line_height,
            letter_spacing,
            text_align,
            color,
            glow_color,
            typewriter_char_blur,
            v_center,
            no_wrap,
            pixel_scale,
            opts,
        )
        .0
    }

    /// 排版文本并返回字形列表及末字符右侧精确光标位置 `[caret_x, line_top_y, line_h]`（虚拟坐标系）。
    #[allow(clippy::too_many_arguments)]
    pub fn layout_text_with_caret(
        &mut self,
        text: &str,
        rect: [f32; 4],
        padding: [f32; 4],
        font_family: &str,
        font_size: f32,
        font_weight: u16,
        line_height: f32,
        letter_spacing: f32,
        text_align: &str,
        color: [f32; 4],
        glow_color: Option<[f32; 4]>,
        typewriter_char_blur: Option<TypewriterFadeState<'_>>,
        v_center: bool,
        no_wrap: bool,
        pixel_scale: [f32; 2],
    ) -> (Vec<GlyphQuad>, Option<[f32; 3]>) {
        self.layout_text_with_caret_with_opts(
            text,
            rect,
            padding,
            font_family,
            font_size,
            font_weight,
            line_height,
            letter_spacing,
            text_align,
            color,
            glow_color,
            typewriter_char_blur,
            v_center,
            no_wrap,
            pixel_scale,
            TextRenderOptions::rich(),
        )
    }

    /// 带显式渲染选项的文本排版，并返回末字符右侧精确光标位置。
    #[allow(clippy::too_many_arguments)]
    pub fn layout_text_with_caret_with_opts(
        &mut self,
        text: &str,
        rect: [f32; 4],
        padding: [f32; 4],
        font_family: &str,
        font_size: f32,
        font_weight: u16,
        line_height: f32,
        letter_spacing: f32,
        text_align: &str,
        color: [f32; 4],
        glow_color: Option<[f32; 4]>,
        typewriter_char_blur: Option<TypewriterFadeState<'_>>,
        v_center: bool,
        no_wrap: bool,
        pixel_scale: [f32; 2],
        opts: TextRenderOptions<'_>,
    ) -> (Vec<GlyphQuad>, Option<[f32; 3]>) {
        if text.is_empty() || rect[2] <= 2.0 || rect[3] <= 2.0 {
            return (Vec::new(), None);
        }

        let scale_x = pixel_scale[0].max(0.5);
        let scale_y = pixel_scale[1].max(0.5);
        let dpr = ((scale_x + scale_y) * 0.5).clamp(1.0, 4.0);

        let inner_x = rect[0] + padding[3];
        let inner_y = rect[1] + padding[0];
        let inner_w = (rect[2] - padding[1] - padding[3]).max(8.0);
        let inner_h = (rect[3] - padding[0] - padding[2]).max(font_size);

        let inner_x_phys = inner_x * scale_x;
        let inner_y_phys = inner_y * scale_y;
        let inner_w_phys = inner_w * scale_x;
        let inner_h_phys = inner_h * scale_y;

        let eff_line_h = if line_height > 4.0 {
            line_height
        } else {
            font_size * line_height.max(1.2)
        };
        let forbid_wrap = no_wrap || (v_center && inner_h < eff_line_h * 1.65);

        let align_code = match text_align {
            "center" => 1u8,
            "right" | "end" => 2u8,
            _ => 0u8,
        };
        let clamp_q = quantize_rich_size_clamp(opts.parse_rich, opts.rich_size_clamp);
        let cache_key = LayoutCacheKey {
            text: text.to_string(),
            inner_w_q: if forbid_wrap && align_code == 0 {
                0
            } else {
                (inner_w_phys * 4.0).round() as i32
            },
            inner_h_q: if v_center {
                (inner_h_phys * 4.0).round() as i32
            } else {
                0
            },
            font_family: font_family.to_string(),
            font_size_tenths: (font_size.clamp(4.0, 256.0) * 10.0).round() as u16,
            font_weight: font_weight.clamp(100, 900),
            line_height_tenths: (eff_line_h.clamp(4.0, 512.0) * 10.0).round() as u16,
            letter_spacing_tenths: (letter_spacing.clamp(-100.0, 200.0) * 10.0).round() as i16,
            align_code,
            v_center,
            forbid_wrap,
            scale_x_q: (scale_x * 100.0).round() as u16,
            scale_y_q: (scale_y * 100.0).round() as u16,
            parse_rich: opts.parse_rich,
            rich_size_clamp: clamp_q,
            locale_override: opts.locale_override.map(str::to_string),
        };

        if !self.layout_cache.contains_key(&cache_key) {
            // 构建中国大陆简体优先字体栈（保留 CSS 指定字体在前，后接 PingFang SC / Hiragino Sans GB / Microsoft YaHei）
            let normalized_stack = build_sc_font_stack(font_family);
            let rich_parsed = if opts.parse_rich {
                extract_plain_and_size_ranges(text, opts.rich_size_clamp)
            } else {
                None
            };
            let eff_text = rich_parsed.as_ref().map(|(p, _)| p.as_str()).unwrap_or(text);

            let eff_locale = self.resolve_effective_locale(opts.locale_override);
            let rich_ranges = rich_parsed.as_ref().map(|(_, r)| r.as_slice());
            let max_advance = if forbid_wrap {
                None
            } else {
                Some(inner_w_phys)
            };

            let mut layout = self.build_layout_with_lazy_fonts(
                font_family,
                &normalized_stack,
                eff_text,
                dpr,
                font_size,
                font_weight.clamp(100, 900) as f32,
                eff_line_h,
                if letter_spacing.abs() > 0.01 {
                    letter_spacing
                } else {
                    0.0
                },
                eff_locale,
                rich_ranges,
                max_advance,
            );

            let alignment = match align_code {
                1 => Alignment::Center,
                2 => Alignment::End,
                _ => Alignment::Start,
            };
            if !forbid_wrap {
                layout.align(alignment, AlignmentOptions::default());
            }

            // 单行不换行模式（按钮、胶囊、单字图标）直接以实测 layout.width() 做 0px 精度水平居中/右对齐
            let rel_base_x_phys = if forbid_wrap {
                match align_code {
                    1 => (inner_w_phys - layout.width()) * 0.5,
                    2 => inner_w_phys - layout.width(),
                    _ => 0.0,
                }
            } else {
                0.0
            };

            // 计算视觉墨迹边界以实现 0px 偏差垂直居中
            let mut first_visual_top = f32::INFINITY;
            let mut last_visual_bottom = f32::NEG_INFINITY;
            for line in layout.lines() {
                let m = line.metrics();
                let top = m.baseline - m.ascent;
                let bot = m.baseline + m.descent;
                if top < first_visual_top {
                    first_visual_top = top;
                }
                if bot > last_visual_bottom {
                    last_visual_bottom = bot;
                }
            }
            let rel_base_y_phys = if v_center
                && first_visual_top.is_finite()
                && last_visual_bottom.is_finite()
            {
                let visual_h = (last_visual_bottom - first_visual_top).max(1.0);
                (inner_h_phys - visual_h) * 0.5 - first_visual_top
            } else {
                0.0
            };

            // 收集所有字形信息（先借用 layout 收集，再统一调用 self.rasterize_glyph 避免可变借用冲突）
            struct PendingGlyph {
                font: parley::FontData,
                glyph_id: u16,
                font_size: f32,
                norm_coords: Vec<i16>,
                rel_x_phys: f32,
                rel_y_phys: f32,
                char_index: usize,
            }
            let mut byte_to_char = vec![0usize; eff_text.len() + 1];
            let mut char_pos = 0usize;
            for (b, ch) in eff_text.char_indices() {
                let end = b + ch.len_utf8();
                for slot in &mut byte_to_char[b..end] {
                    *slot = char_pos;
                }
                char_pos += 1;
            }
            byte_to_char[eff_text.len()] = char_pos;

            let mut pending: Vec<PendingGlyph> = Vec::with_capacity(text.chars().count());
            let mut char_counter = 0usize;
            let mut caret_rel = [rel_base_x_phys, rel_base_y_phys, eff_line_h * scale_y];

            for line in layout.lines() {
                let m = line.metrics();
                let line_top = rel_base_y_phys + (m.baseline - m.ascent);
                let line_h = (m.ascent + m.descent).max(font_size * scale_y);
                let mut line_end_x = rel_base_x_phys;
                let mut has_line_glyph = false;
                let mut last_run_range: Option<std::ops::Range<usize>> = None;
                let mut run_glyph_chars: Vec<usize> = Vec::new();
                let mut run_glyph_cursor: usize = 0;
                for item in line.items() {
                    if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                        let run = glyph_run.run();
                        let run_range = run.text_range();
                        if last_run_range.as_ref() != Some(&run_range) {
                            run_glyph_chars.clear();
                            for cluster in run.visual_clusters() {
                                let tr = cluster.text_range();
                                let byte_idx = if tr.end > tr.start {
                                    (tr.end - 1).min(eff_text.len().saturating_sub(1))
                                } else {
                                    tr.start.min(eff_text.len())
                                };
                                let c_idx = byte_to_char
                                    .get(byte_idx)
                                    .copied()
                                    .unwrap_or(char_counter);
                                for _ in cluster.glyphs() {
                                    run_glyph_chars.push(c_idx);
                                }
                            }
                            last_run_range = Some(run_range);
                            run_glyph_cursor = 0;
                        }
                        let font = run.font().clone();
                        let run_size = run.font_size();
                        let coords: Vec<i16> = run.normalized_coords().to_vec();
                        for g in glyph_run.positioned_glyphs() {
                            let glyph_char_idx = run_glyph_chars
                                .get(run_glyph_cursor)
                                .copied()
                                .unwrap_or(char_counter);
                            run_glyph_cursor += 1;
                            line_end_x = line_end_x.max(rel_base_x_phys + g.x + g.advance);
                            has_line_glyph = true;
                            pending.push(PendingGlyph {
                                font: font.clone(),
                                glyph_id: g.id as u16,
                                font_size: run_size,
                                norm_coords: coords.clone(),
                                rel_x_phys: rel_base_x_phys + g.x,
                                rel_y_phys: rel_base_y_phys + g.y,
                                char_index: glyph_char_idx,
                            });
                            char_counter += 1;
                        }
                    }
                }
                if has_line_glyph {
                    caret_rel = [line_end_x, line_top, line_h];
                }
            }

            let mut cached_list: Vec<CachedPositionedGlyph> = Vec::with_capacity(pending.len());
            for _attempt in 0..2 {
                let gen_before = self.atlas_gen;
                cached_list.clear();
                for pg in &pending {
                    let Some(cg) = self.rasterize_glyph(
                        &pg.font,
                        pg.glyph_id,
                        pg.font_size,
                        &pg.norm_coords,
                    ) else {
                        continue;
                    };
                    if cg.width_phys <= 0.0 || cg.height_phys <= 0.0 {
                        continue;
                    }
                    cached_list.push(CachedPositionedGlyph {
                        glyph: cg,
                        rel_x_phys: pg.rel_x_phys,
                        rel_y_phys: pg.rel_y_phys,
                        char_index: pg.char_index,
                    });
                }
                if self.atlas_gen == gen_before {
                    break;
                }
            }

            if self.layout_cache.len() >= 4096 {
                let mut ticks: Vec<u64> = self.layout_cache.values().map(|(t, _, _)| *t).collect();
                let cut_idx = ticks.len() / 4;
                let (_, cutoff, _) = ticks.select_nth_unstable(cut_idx);
                let cutoff = *cutoff;
                self.layout_cache.retain(|_, (t, _, _)| *t > cutoff);
            }
            self.cache_tick = self.cache_tick.wrapping_add(1);
            self.layout_cache
                .insert(cache_key.clone(), (self.cache_tick, cached_list, caret_rel));
        }

        self.cache_tick = self.cache_tick.wrapping_add(1);
        let tick = self.cache_tick;
        let Some(entry) = self.layout_cache.get_mut(&cache_key) else {
            return (Vec::new(), None);
        };
        entry.0 = tick;
        let positioned = &entry.1;
        let caret_rel = entry.2;
        let caret_virt = [
            (inner_x_phys + caret_rel[0]) / scale_x,
            (inner_y_phys + caret_rel[1]) / scale_y,
            caret_rel[2] / scale_y,
        ];

        let mut glow_quads = Vec::with_capacity(if glow_color.is_some() {
            positioned.len()
        } else {
            0
        });
        let mut fg_quads = Vec::with_capacity(positioned.len());

        for pg in positioned {
            let cg = pg.glyph;
            // 严格对齐物理像素网格：1 图集纹素 == 1 屏幕物理像素，零亚像素发虚！
            let gx_phys = (inner_x_phys + pg.rel_x_phys).round() + cg.left_phys;
            let mut gy_phys = (inner_y_phys + pg.rel_y_phys).round() - cg.top_phys;

            let mut char_alpha = color[3];
            let mut char_blur = 0.0f32;
            let mut char_bloom_t = 0.0f32;
            if let Some(fade) = typewriter_char_blur {
                if let Some(body_idx) = pg.char_index.checked_sub(fade.prefix_chars) {
                    if let Some(&reveal_t) = fade.reveal_times.get(body_idx) {
                        let elapsed = (fade.clock - reveal_t).max(0.0);
                        if elapsed < TYPEWRITER_CHAR_FADE_SECS {
                            let t = (elapsed / TYPEWRITER_CHAR_FADE_SECS).clamp(0.0, 1.0);
                            let ease = 1.0 - (1.0 - t).powi(3);
                            char_alpha *= 0.20 + 0.80 * ease;
                            char_blur = (1.0 - ease) * 2.6;
                            char_bloom_t = 1.0 - ease;
                            gy_phys += (1.0 - ease) * 3.5 * scale_y;
                        }
                    }
                }
            }

            let quad_rect = [
                gx_phys / scale_x,
                gy_phys / scale_y,
                cg.width_phys / scale_x,
                cg.height_phys / scale_y,
            ];

            if let Some(glow) = glow_color {
                if glow[3] * char_alpha > 0.02 {
                    // 多层柔和文字发光（先集中发射全部发光层，再统一发射前景锐利字形，既避免邻字发光盖字又能单批合批）
                    let strong = glow[3] > 0.35;
                    if strong {
                        let spread = 2.2;
                        for (ox, oy) in [(-spread, 0.0), (spread, 0.0), (0.0, -spread), (0.0, spread)] {
                            glow_quads.push(GlyphQuad {
                                rect: [
                                    quad_rect[0] + ox,
                                    quad_rect[1] + oy,
                                    quad_rect[2],
                                    quad_rect[3],
                                ],
                                uv: cg.uv,
                                color: [glow[0], glow[1], glow[2], glow[3] * char_alpha * 0.36],
                                blur: 3.4,
                            });
                        }
                    }
                    glow_quads.push(GlyphQuad {
                        rect: quad_rect,
                        uv: cg.uv,
                        color: [glow[0], glow[1], glow[2], glow[3] * char_alpha * 0.65],
                        blur: 2.6,
                    });
                }
            }
            if char_bloom_t > 0.05 {
                // 打字机字符初现瞬间的蓝白辉光绽放（对齐 dialogue-char-bloom）
                glow_quads.push(GlyphQuad {
                    rect: [quad_rect[0], quad_rect[1], quad_rect[2], quad_rect[3]],
                    uv: cg.uv,
                    color: [0.58, 0.68, 1.0, char_bloom_t * char_alpha * 0.55],
                    blur: 3.2,
                });
            }
            fg_quads.push(GlyphQuad {
                rect: quad_rect,
                uv: cg.uv,
                color: [color[0], color[1], color[2], char_alpha],
                blur: char_blur,
            });
        }

        let quads = if glow_quads.is_empty() {
            fg_quads
        } else {
            glow_quads.extend(fg_quads);
            glow_quads
        };
        (quads, Some(caret_virt))
    }

    /// 批量懒注册项目配置声明的自定义字体（支持 `AssetStore` 与磁盘 `asset_roots` 双路径查找）。
    ///
    /// 启动期仅探测字体文件存在性并记录 `family -> 源路径/资产句柄` 映射，**零启动期读盘与零 Dirty 堆占用**；
    /// 当排版真正请求对应 `font_family`（或发生缺字回退）时才按需物化：磁盘散文件优先走只读 `mmap` 零拷贝
    /// 包装为单份 `Blob`，同一字体文件的全部 `aliases` 与 `fallback_for` 共享 `Blob::clone()`（共享 `font_id`）。
    pub fn register_project_fonts(
        &mut self,
        asset_roots: &[PathBuf],
        asset_store: Option<&Arc<dyn AssetStore>>,
        fonts: &[saki_assets::FontAssetConfig],
    ) -> usize {
        let mut loaded_count = 0usize;
        let mut alias_fallbacks_changed = false;
        let mut registered_paths: HashSet<String> = HashSet::new();

        let locate_font = |raw_path: &str| -> Option<LazyFontSource> {
            let clean = raw_path.trim().replace('\\', "/");
            let trimmed = clean.trim_start_matches('/');
            if trimmed.is_empty() {
                return None;
            }
            let stripped = trimmed
                .strip_prefix("Assets/")
                .or_else(|| trimmed.strip_prefix("assets/"))
                .unwrap_or(trimmed);

            let candidates = [
                trimmed.to_string(),
                stripped.to_string(),
                format!("Assets/{stripped}"),
                format!("assets/{stripped}"),
                format!("Assets/fonts/{stripped}"),
                format!("assets/fonts/{stripped}"),
                format!("fonts/{stripped}"),
            ];

            if let Some(store) = asset_store {
                for cand in &candidates {
                    if let Some(full) = store.resolve_disk_path(cand) {
                        if full.is_file()
                            && fs::metadata(&full).map(|m| m.len() > 0).unwrap_or(false)
                        {
                            return Some(LazyFontSource::DiskPath(full));
                        }
                    }
                    if store.exists(cand) && store.byte_len(cand).map(|l| l > 0).unwrap_or(true) {
                        return Some(LazyFontSource::AssetStore {
                            store: Arc::clone(store),
                            logical_path: cand.clone(),
                        });
                    }
                }
            }
            for root in asset_roots {
                for cand in &candidates {
                    let full = root.join(cand);
                    if full.is_file()
                        && fs::metadata(&full).map(|m| m.len() > 0).unwrap_or(false)
                    {
                        return Some(LazyFontSource::DiskPath(full));
                    }
                }
            }
            None
        };

        for font in fonts {
            let path_key = font.path.trim().replace('\\', "/");
            if path_key.is_empty() || !registered_paths.insert(path_key.clone()) {
                continue;
            }
            let Some(source) = locate_font(&path_key) else {
                continue;
            };

            let mut clean_aliases: Vec<String> = Vec::new();
            let mut register_aliases: Vec<String> = Vec::new();
            for alias in &font.aliases {
                let a = alias.trim().trim_matches('"').trim_matches('\'');
                if a.is_empty() {
                    continue;
                }
                if !clean_aliases.iter().any(|x| x.eq_ignore_ascii_case(a)) {
                    self.registered_font_aliases.insert(a.to_ascii_lowercase());
                    clean_aliases.push(a.to_string());
                    register_aliases.push(a.to_string());
                }
            }
            if clean_aliases.is_empty() {
                let stem = Path::new(&path_key)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if !stem.is_empty() {
                    self.registered_font_aliases
                        .insert(stem.to_ascii_lowercase());
                    clean_aliases.push(stem.to_string());
                    register_aliases.push(stem.to_string());
                }
            }

            let font_idx = self.lazy_project_fonts.len();
            let mut mapped_keys: Vec<String> = clean_aliases
                .iter()
                .map(|a| a.to_ascii_lowercase())
                .collect();

            for target in &font.fallback_for {
                let t = target.trim().trim_matches('"').trim_matches('\'');
                if t.is_empty() {
                    continue;
                }
                let t_low = t.to_ascii_lowercase();
                if !self.registered_font_aliases.contains(&t_low) {
                    self.registered_font_aliases.insert(t_low.clone());
                    register_aliases.push(t.to_string());
                    mapped_keys.push(t_low.clone());
                }
                let entry = self
                    .pixel_font_alias_fallbacks
                    .entry(t_low)
                    .or_default();
                for alias in &clean_aliases {
                    if !entry.iter().any(|x| x.eq_ignore_ascii_case(alias)) {
                        entry.push(alias.clone());
                        alias_fallbacks_changed = true;
                    }
                }
            }

            self.lazy_project_fonts.push(LazyProjectFont {
                source: Some(source),
                register_aliases,
                loaded: false,
            });
            for key in mapped_keys {
                let bucket = self.lazy_font_by_family.entry(key).or_default();
                if !bucket.contains(&font_idx) {
                    bucket.push(font_idx);
                }
            }

            loaded_count += 1;
        }

        if loaded_count > 0 || alias_fallbacks_changed {
            self.invalidate_font_caches(loaded_count > 0);
        }
        loaded_count
    }

    /// 带有限容量 LRU 缓存的像素文本 HarfRust/Parley 核心排版，供 `shape_pixel_text` 与
    /// `measure_pixel_text_wrapped` 共享，稳态帧与同帧先测后画均 100% 命中零重排。
    #[allow(clippy::too_many_arguments)]
    fn shape_pixel_text_cached(
        &mut self,
        text: &str,
        max_width_phys: Option<f32>,
        font_stack: &str,
        font_size: f32,
        font_weight: u16,
        eff_line_h: f32,
        letter_spacing: f32,
        align_code: u8,
        dpr: f32,
        locale_override: Option<&str>,
    ) -> Arc<CachedPixelShape> {
        let no_wrap = max_width_phys.is_none();
        let eff_align_code = if no_wrap { 0 } else { align_code };
        let max_width_phys_q = max_width_phys.map_or(0, |w| (w * 4.0).round() as i32);
        let font_size_q = (font_size.clamp(1.0, 512.0) * 100.0).round() as u32;
        let clamped_weight = font_weight.clamp(100, 900);
        let line_height_q = (eff_line_h.clamp(1.0, 1024.0) * 100.0).round() as u32;
        let letter_spacing_q = (letter_spacing.clamp(-200.0, 200.0) * 100.0).round() as i32;
        let dpr_q = (dpr * 100.0).round() as u16;
        let eff_locale_tag = locale_override.unwrap_or(self.locale_tag.as_str());

        let lookup = PixelShapeLookup {
            text,
            max_width_phys_q,
            font_stack,
            font_size_q,
            font_weight: clamped_weight,
            line_height_q,
            letter_spacing_q,
            align_code: eff_align_code,
            no_wrap,
            dpr_q,
            locale_tag: eff_locale_tag,
            font_revision: self.font_revision,
        };

        self.cache_tick = self.cache_tick.wrapping_add(1);
        let tick = self.cache_tick;
        if let Some(entry) = self
            .pixel_shape_cache
            .get_mut(&lookup as &dyn PixelShapeKeyLike)
        {
            entry.0 = tick;
            self.pixel_shape_hits = self.pixel_shape_hits.wrapping_add(1);
            return Arc::clone(&entry.1);
        }

        self.pixel_shape_misses = self.pixel_shape_misses.wrapping_add(1);
        let owned_key = lookup.to_owned_key();

        let normalized_stack = build_pixel_font_stack(
            font_stack,
            &self.pixel_font_fallbacks,
            &self.pixel_font_alias_fallbacks,
        );
        let eff_locale = self.resolve_effective_locale(locale_override);

        let mut layout = self.build_layout_with_lazy_fonts(
            font_stack,
            &normalized_stack,
            text,
            dpr,
            font_size,
            clamped_weight as f32,
            eff_line_h,
            letter_spacing,
            eff_locale,
            None,
            max_width_phys,
        );

        let alignment = match eff_align_code {
            1 => Alignment::Center,
            2 => Alignment::End,
            _ => Alignment::Start,
        };
        if !no_wrap {
            layout.align(alignment, AlignmentOptions::default());
        }

        let line_count = layout.lines().count();
        let layout_width_phys = layout.width();
        let max_line_width = layout_width_phys / dpr;
        let total_height = line_count as f32 * eff_line_h;

        let mut first_visual_top_phys = f32::INFINITY;
        let mut last_visual_bottom_phys = f32::NEG_INFINITY;
        let mut runs: Vec<CachedPixelRun> = Vec::with_capacity(4);
        let mut glyphs: Vec<PendingPixelGlyph> = Vec::with_capacity(text.chars().count());
        let mut last_caret_raw_phys: Option<[f32; 3]> = None;

        for line in layout.lines() {
            let m = line.metrics();
            let raw_line_top = m.baseline - m.ascent;
            let raw_line_bot = m.baseline + m.descent;
            if raw_line_top < first_visual_top_phys {
                first_visual_top_phys = raw_line_top;
            }
            if raw_line_bot > last_visual_bottom_phys {
                last_visual_bottom_phys = raw_line_bot;
            }
            let raw_line_h = m.ascent + m.descent;
            let mut raw_line_end_x = 0.0f32;
            let mut has_glyph = false;

            for item in line.items() {
                if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                    let run = glyph_run.run();
                    let run_size = run.font_size();
                    let norm_coords: Box<[i16]> = run.normalized_coords().into();
                    let coords_hash = hash_norm_coords(&norm_coords);
                    let size_tenths = (run_size.clamp(6.0, 256.0) * 10.0).round() as u16;
                    let run_index = runs.len() as u32;
                    runs.push(CachedPixelRun {
                        font: run.font().clone(),
                        norm_coords,
                        coords_hash,
                        size_tenths,
                    });
                    for g in glyph_run.positioned_glyphs() {
                        raw_line_end_x = raw_line_end_x.max(g.x + g.advance);
                        has_glyph = true;
                        glyphs.push(PendingPixelGlyph {
                            run_index,
                            glyph_id: g.id as u16,
                            x_phys: g.x,
                            y_phys: g.y,
                        });
                    }
                }
            }
            if has_glyph {
                last_caret_raw_phys = Some([raw_line_end_x, raw_line_top, raw_line_h]);
            }
        }

        let shape = Arc::new(CachedPixelShape {
            runs,
            glyphs,
            layout_width_phys,
            max_line_width,
            line_count,
            total_height,
            first_visual_top_phys,
            last_visual_bottom_phys,
            last_caret_raw_phys,
        });

        if self.pixel_shape_cache.len() >= PIXEL_SHAPE_CACHE_CAPACITY {
            if let Some(oldest_key) = self
                .pixel_shape_cache
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| k.clone())
            {
                self.pixel_shape_cache.remove(&oldest_key);
            }
        }
        self.pixel_shape_cache
            .insert(owned_key, (tick, Arc::clone(&shape)));
        shape
    }

    /// 内部像素文本排版（命中 `pixel_shape_cache` 时零 HarfRust 排版），供锐利前景与真二维高斯阴影复用。
    #[allow(clippy::too_many_arguments)]
    fn shape_pixel_text(
        &mut self,
        text: &str,
        rect: [f32; 4],
        font_stack: &str,
        font_size: f32,
        font_weight: u16,
        line_height: f32,
        letter_spacing: f32,
        text_align: &str,
        v_center: bool,
        no_wrap: bool,
        pixel_scale: [f32; 2],
        locale_override: Option<&str>,
    ) -> (
        Option<Arc<CachedPixelShape>>,
        PixelTextMetrics,
        f32,
        f32,
        f32,
        f32,
        f32,
    ) {
        let eff_line_h = if line_height > 4.0 {
            line_height
        } else {
            font_size * line_height.max(0.85)
        };
        let scale_x = pixel_scale[0].max(0.5);
        let scale_y = pixel_scale[1].max(0.5);
        let dpr = ((scale_x + scale_y) * 0.5).clamp(0.5, 4.0);
        let inner_x_phys = rect[0] * scale_x;
        let inner_y_phys = rect[1] * scale_y;

        if text.is_empty() || rect[2] <= 1.0 || rect[3] <= 1.0 {
            return (
                None,
                PixelTextMetrics::default(),
                inner_x_phys,
                inner_y_phys,
                scale_x,
                scale_y,
                dpr,
            );
        }

        let inner_w_phys = rect[2].max(4.0) * scale_x;
        let inner_h_phys = rect[3].max(font_size) * scale_y;
        let align_code = match text_align {
            "center" => 1u8,
            "right" | "end" => 2u8,
            _ => 0u8,
        };
        let max_width_phys = if no_wrap { None } else { Some(inner_w_phys) };

        let shape = self.shape_pixel_text_cached(
            text,
            max_width_phys,
            font_stack,
            font_size,
            font_weight,
            eff_line_h,
            letter_spacing,
            align_code,
            dpr,
            locale_override,
        );

        let rel_base_x_phys = if no_wrap {
            match align_code {
                1 => (inner_w_phys - shape.layout_width_phys) * 0.5,
                2 => inner_w_phys - shape.layout_width_phys,
                _ => 0.0,
            }
        } else {
            0.0
        };

        let rel_base_y_phys = if v_center
            && shape.first_visual_top_phys.is_finite()
            && shape.last_visual_bottom_phys.is_finite()
        {
            let visual_h = (shape.last_visual_bottom_phys - shape.first_visual_top_phys).max(1.0);
            (inner_h_phys - visual_h) * 0.5 - shape.first_visual_top_phys
        } else {
            0.0
        };

        let origin_x_phys = inner_x_phys + rel_base_x_phys;
        let origin_y_phys = inner_y_phys + rel_base_y_phys;
        let last_caret = shape.last_caret_raw_phys.map(|c| {
            let line_h_phys = c[2].max(font_size * scale_y);
            [
                (origin_x_phys + c[0]) / scale_x,
                (origin_y_phys + c[1]) / scale_y,
                line_h_phys / scale_y,
            ]
        });

        let metrics = PixelTextMetrics {
            total_height: shape.total_height,
            max_line_width: shape.max_line_width,
            line_count: shape.line_count,
            last_caret,
        };

        (
            Some(shape),
            metrics,
            origin_x_phys,
            origin_y_phys,
            scale_x,
            scale_y,
            dpr,
        )
    }

    /// 像素对齐排版：支持自定义行高（支持 `1.0` 精确倍行高）、字距、最大宽自动折行，
    /// 并返回完整行高/行数/最宽行/末字符光标锚点（专供 3 行滚动视口、分支选项与 CTC 指示器使用）。
    #[allow(clippy::too_many_arguments)]
    pub fn layout_pixel_text(
        &mut self,
        text: &str,
        rect: [f32; 4],
        font_stack: &str,
        font_size: f32,
        font_weight: u16,
        line_height: f32,
        letter_spacing: f32,
        text_align: &str,
        color: [f32; 4],
        v_center: bool,
        no_wrap: bool,
        pixel_scale: [f32; 2],
        locale_override: Option<&str>,
    ) -> (Vec<GlyphQuad>, PixelTextMetrics) {
        self.layout_pixel_text_with_blur(
            text,
            rect,
            font_stack,
            font_size,
            font_weight,
            line_height,
            letter_spacing,
            text_align,
            color,
            0.0,
            [0.0, 0.0],
            v_center,
            no_wrap,
            pixel_scale,
            locale_override,
        )
    }

    /// 带可选真二维可分离高斯模糊的像素文本排版（`blur_radius > 0.01` 时使用与 Skia
    /// `SkMaskFilter::MakeBlur` 1:1 等价的预卷积图集字形，每个字形仅发 1 个 Quad）。
    #[allow(clippy::too_many_arguments)]
    pub fn layout_pixel_text_with_blur(
        &mut self,
        text: &str,
        rect: [f32; 4],
        font_stack: &str,
        font_size: f32,
        font_weight: u16,
        line_height: f32,
        letter_spacing: f32,
        text_align: &str,
        color: [f32; 4],
        blur_radius: f32,
        offset: [f32; 2],
        v_center: bool,
        no_wrap: bool,
        pixel_scale: [f32; 2],
        locale_override: Option<&str>,
    ) -> (Vec<GlyphQuad>, PixelTextMetrics) {
        let (shape_opt, metrics, origin_x_phys, origin_y_phys, scale_x, scale_y, dpr) = self
            .shape_pixel_text(
                text,
                rect,
                font_stack,
                font_size,
                font_weight,
                line_height,
                letter_spacing,
                text_align,
                v_center,
                no_wrap,
                pixel_scale,
                locale_override,
            );
        let Some(shape) = shape_opt else {
            return (Vec::new(), metrics);
        };
        if shape.glyphs.is_empty() {
            return (Vec::new(), metrics);
        }

        let is_blurred = blur_radius > 0.01;
        let blur_sigma_half_px = if is_blurred {
            quantize_blur_sigma_half_px(skia_blur_radius_to_sigma(blur_radius) * dpr)
        } else {
            0
        };
        let quad_blur = if is_blurred { PREBLURRED_GLYPH_BLUR } else { 0.0 };

        let mut quads: Vec<GlyphQuad> = Vec::with_capacity(shape.glyphs.len());
        for _attempt in 0..2 {
            let gen_before = self.atlas_gen;
            quads.clear();
            for pg in &shape.glyphs {
                let run = &shape.runs[pg.run_index as usize];
                let Some(cg) = self.rasterize_glyph_prehashed(
                    &run.font,
                    pg.glyph_id,
                    run.size_tenths,
                    &run.norm_coords,
                    run.coords_hash,
                    blur_sigma_half_px,
                ) else {
                    continue;
                };
                if cg.width_phys <= 0.0 || cg.height_phys <= 0.0 {
                    continue;
                }
                let gx_phys = (origin_x_phys + pg.x_phys).round() + cg.left_phys;
                let gy_phys = (origin_y_phys + pg.y_phys).round() - cg.top_phys;
                quads.push(GlyphQuad {
                    rect: [
                        gx_phys / scale_x + offset[0],
                        gy_phys / scale_y + offset[1],
                        cg.width_phys / scale_x,
                        cg.height_phys / scale_y,
                    ],
                    uv: cg.uv,
                    color,
                    blur: quad_blur,
                });
            }
            if self.atlas_gen == gen_before {
                break;
            }
        }

        (quads, metrics)
    }

    /// 单次排版同时生成全部阴影/描边层与锐利前景层（所有层在同一 `atlas_gen` 重试保护内完成，
    /// 彻底避免重复 `parley` 排版与同帧图集重置失配）。
    ///
    /// 返回 `(shadow_runs, fg_quads, metrics)`：
    /// - `blur > 0.01` 的阴影层：每条阴影返回 1 个 `Vec<GlyphQuad>`（每字形 1 个真高斯模糊 Quad，原样透传颜色与偏移）；
    /// - `blur <= 0.01 && spread > 0.01`：4 向锐利硬描边；
    /// - `blur <= 0.01 && spread <= 0.01`：锐利单偏移投影。
    #[allow(clippy::too_many_arguments)]
    pub fn layout_pixel_text_with_shadows(
        &mut self,
        text: &str,
        rect: [f32; 4],
        font_stack: &str,
        font_size: f32,
        font_weight: u16,
        line_height: f32,
        letter_spacing: f32,
        text_align: &str,
        color: [f32; 4],
        shadows: &[PixelTextShadowLayer],
        v_center: bool,
        no_wrap: bool,
        pixel_scale: [f32; 2],
        locale_override: Option<&str>,
    ) -> (Vec<Vec<GlyphQuad>>, Vec<GlyphQuad>, PixelTextMetrics) {
        let (shape_opt, metrics, origin_x_phys, origin_y_phys, scale_x, scale_y, dpr) = self
            .shape_pixel_text(
                text,
                rect,
                font_stack,
                font_size,
                font_weight,
                line_height,
                letter_spacing,
                text_align,
                v_center,
                no_wrap,
                pixel_scale,
                locale_override,
            );
        let Some(shape) = shape_opt else {
            return (Vec::new(), Vec::new(), metrics);
        };
        if shape.glyphs.is_empty() {
            return (Vec::new(), Vec::new(), metrics);
        }

        let mut shadow_runs: Vec<Vec<GlyphQuad>> = Vec::with_capacity(shadows.len());
        let mut fg_quads: Vec<GlyphQuad> = Vec::with_capacity(shape.glyphs.len());

        for _attempt in 0..2 {
            let gen_before = self.atlas_gen;
            shadow_runs.clear();
            fg_quads.clear();

            for &sh in shadows {
                if sh.color[3] <= 0.005 {
                    continue;
                }
                if sh.blur > 0.01 {
                    let blur_sigma_half_px =
                        quantize_blur_sigma_half_px(skia_blur_radius_to_sigma(sh.blur) * dpr);
                    let mut run_quads = Vec::with_capacity(shape.glyphs.len());
                    for pg in &shape.glyphs {
                        let run = &shape.runs[pg.run_index as usize];
                        let Some(cg) = self.rasterize_glyph_prehashed(
                            &run.font,
                            pg.glyph_id,
                            run.size_tenths,
                            &run.norm_coords,
                            run.coords_hash,
                            blur_sigma_half_px,
                        ) else {
                            continue;
                        };
                        if cg.width_phys <= 0.0 || cg.height_phys <= 0.0 {
                            continue;
                        }
                        let gx_phys = (origin_x_phys + pg.x_phys).round() + cg.left_phys;
                        let gy_phys = (origin_y_phys + pg.y_phys).round() - cg.top_phys;
                        run_quads.push(GlyphQuad {
                            rect: [
                                gx_phys / scale_x + sh.offset[0],
                                gy_phys / scale_y + sh.offset[1],
                                cg.width_phys / scale_x,
                                cg.height_phys / scale_y,
                            ],
                            uv: cg.uv,
                            color: sh.color,
                            blur: PREBLURRED_GLYPH_BLUR,
                        });
                    }
                    if !run_quads.is_empty() {
                        shadow_runs.push(run_quads);
                    }
                } else if sh.spread > 0.01 {
                    let d = sh.spread;
                    let mut run_quads = Vec::with_capacity(shape.glyphs.len() * 4);
                    let dirs = [(-d, 0.0), (d, 0.0), (0.0, -d), (0.0, d)];
                    for &(ox, oy) in &dirs {
                        for pg in &shape.glyphs {
                            let run = &shape.runs[pg.run_index as usize];
                            let Some(cg) = self.rasterize_glyph_prehashed(
                                &run.font,
                                pg.glyph_id,
                                run.size_tenths,
                                &run.norm_coords,
                                run.coords_hash,
                                0,
                            ) else {
                                continue;
                            };
                            if cg.width_phys <= 0.0 || cg.height_phys <= 0.0 {
                                continue;
                            }
                            let gx_phys = (origin_x_phys + pg.x_phys).round() + cg.left_phys;
                            let gy_phys = (origin_y_phys + pg.y_phys).round() - cg.top_phys;
                            run_quads.push(GlyphQuad {
                                rect: [
                                    gx_phys / scale_x + sh.offset[0] + ox,
                                    gy_phys / scale_y + sh.offset[1] + oy,
                                    cg.width_phys / scale_x,
                                    cg.height_phys / scale_y,
                                ],
                                uv: cg.uv,
                                color: sh.color,
                                blur: 0.0,
                            });
                        }
                    }
                    if !run_quads.is_empty() {
                        shadow_runs.push(run_quads);
                    }
                } else {
                    let mut run_quads = Vec::with_capacity(shape.glyphs.len());
                    for pg in &shape.glyphs {
                        let run = &shape.runs[pg.run_index as usize];
                        let Some(cg) = self.rasterize_glyph_prehashed(
                            &run.font,
                            pg.glyph_id,
                            run.size_tenths,
                            &run.norm_coords,
                            run.coords_hash,
                            0,
                        ) else {
                            continue;
                        };
                        if cg.width_phys <= 0.0 || cg.height_phys <= 0.0 {
                            continue;
                        }
                        let gx_phys = (origin_x_phys + pg.x_phys).round() + cg.left_phys;
                        let gy_phys = (origin_y_phys + pg.y_phys).round() - cg.top_phys;
                        run_quads.push(GlyphQuad {
                            rect: [
                                gx_phys / scale_x + sh.offset[0],
                                gy_phys / scale_y + sh.offset[1],
                                cg.width_phys / scale_x,
                                cg.height_phys / scale_y,
                            ],
                            uv: cg.uv,
                            color: sh.color,
                            blur: 0.0,
                        });
                    }
                    if !run_quads.is_empty() {
                        shadow_runs.push(run_quads);
                    }
                }
            }

            for pg in &shape.glyphs {
                let run = &shape.runs[pg.run_index as usize];
                let Some(cg) = self.rasterize_glyph_prehashed(
                    &run.font,
                    pg.glyph_id,
                    run.size_tenths,
                    &run.norm_coords,
                    run.coords_hash,
                    0,
                ) else {
                    continue;
                };
                if cg.width_phys <= 0.0 || cg.height_phys <= 0.0 {
                    continue;
                }
                let gx_phys = (origin_x_phys + pg.x_phys).round() + cg.left_phys;
                let gy_phys = (origin_y_phys + pg.y_phys).round() - cg.top_phys;
                fg_quads.push(GlyphQuad {
                    rect: [
                        gx_phys / scale_x,
                        gy_phys / scale_y,
                        cg.width_phys / scale_x,
                        cg.height_phys / scale_y,
                    ],
                    uv: cg.uv,
                    color,
                    blur: 0.0,
                });
            }

            if self.atlas_gen == gen_before {
                break;
            }
        }

        (shadow_runs, fg_quads, metrics)
    }

    /// 轻量测量像素文本在给定宽度下折行后的行数、最大行宽与总高度（不光栅化字形；
    /// 直接复用 `pixel_shape_cache`，避免同帧先测后画重复执行 HarfRust 排版）。
    #[allow(clippy::too_many_arguments)]
    pub fn measure_pixel_text_wrapped(
        &mut self,
        text: &str,
        max_width: f32,
        font_stack: &str,
        font_size: f32,
        font_weight: u16,
        line_height: f32,
        letter_spacing: f32,
        pixel_scale: [f32; 2],
        locale_override: Option<&str>,
    ) -> PixelTextMetrics {
        let eff_line_h = if line_height > 4.0 {
            line_height
        } else {
            font_size * line_height.max(0.85)
        };
        if text.is_empty() {
            return PixelTextMetrics {
                total_height: 0.0,
                max_line_width: 0.0,
                line_count: 0,
                last_caret: None,
            };
        }
        let scale_x = pixel_scale[0].max(0.5);
        let scale_y = pixel_scale[1].max(0.5);
        let dpr = ((scale_x + scale_y) * 0.5).clamp(0.5, 4.0);
        let max_width_phys = if max_width.is_finite() && max_width > 4.0 {
            Some(max_width * scale_x)
        } else {
            None
        };

        let shape = self.shape_pixel_text_cached(
            text,
            max_width_phys,
            font_stack,
            font_size,
            font_weight,
            eff_line_h,
            letter_spacing,
            0,
            dpr,
            locale_override,
        );
        let line_count = shape.line_count.max(1);
        PixelTextMetrics {
            total_height: line_count as f32 * eff_line_h,
            max_line_width: shape.max_line_width,
            line_count,
            last_caret: None,
        }
    }

    /// 竖排文本排版（支持右→左 `vertical-rl` 与左→右 `vertical-lr` 列、列内上→下排字），
    /// 专供 `stage.fullscreen_text` `direction=vertical` 演出使用。
    /// 返回 `(glyph_quads, [total_width, total_height])`。
    #[allow(clippy::too_many_arguments)]
    pub fn layout_vertical_text(
        &mut self,
        text: &str,
        rect: [f32; 4],
        font_stack: &str,
        font_size: f32,
        font_weight: u16,
        col_gap: f32,
        char_gap: f32,
        right_to_left: bool,
        align: &str,
        valign: &str,
        color: [f32; 4],
        pixel_scale: [f32; 2],
        locale_override: Option<&str>,
    ) -> (Vec<GlyphQuad>, [f32; 2]) {
        self.layout_vertical_text_with_blur(
            text,
            rect,
            font_stack,
            font_size,
            font_weight,
            col_gap,
            char_gap,
            right_to_left,
            align,
            valign,
            color,
            0.0,
            pixel_scale,
            locale_override,
        )
    }

    /// 带可选真二维可分离高斯模糊的竖排文本排版（供 `stage.fullscreen_text` 竖排阴影使用）。
    #[allow(clippy::too_many_arguments)]
    pub fn layout_vertical_text_with_blur(
        &mut self,
        text: &str,
        rect: [f32; 4],
        font_stack: &str,
        font_size: f32,
        font_weight: u16,
        col_gap: f32,
        char_gap: f32,
        right_to_left: bool,
        align: &str,
        valign: &str,
        color: [f32; 4],
        blur_radius: f32,
        pixel_scale: [f32; 2],
        locale_override: Option<&str>,
    ) -> (Vec<GlyphQuad>, [f32; 2]) {
        if text.is_empty() || rect[2] <= 1.0 || rect[3] <= 1.0 || font_size <= 1.0 {
            return (Vec::new(), [0.0, 0.0]);
        }

        let cell_w = font_size;
        let cell_h = font_size;
        let step_y = (cell_h + char_gap).max(1.0);
        let step_x = (cell_w + col_gap).max(1.0);
        let max_rows = ((rect[3] + char_gap) / step_y).floor().max(1.0) as usize;

        // 按换行符与列高上限切分为若干竖列
        let mut columns: Vec<Vec<char>> = Vec::new();
        for raw_line in text.split('\n') {
            let line = raw_line.trim_end_matches('\r');
            let chars: Vec<char> = line.chars().collect();
            if chars.is_empty() {
                columns.push(Vec::new());
                continue;
            }
            for chunk in chars.chunks(max_rows) {
                columns.push(chunk.to_vec());
            }
        }
        if columns.is_empty() {
            return (Vec::new(), [0.0, 0.0]);
        }

        let col_count = columns.len();
        let max_col_len = columns.iter().map(Vec::len).max().unwrap_or(0);
        let total_w = if col_count == 0 {
            0.0
        } else {
            col_count as f32 * cell_w + (col_count.saturating_sub(1)) as f32 * col_gap
        };
        let total_h = if max_col_len == 0 {
            0.0
        } else {
            max_col_len as f32 * cell_h + (max_col_len.saturating_sub(1)) as f32 * char_gap
        };

        let block_x = match align {
            "left" | "start" => rect[0],
            "right" | "end" => rect[0] + rect[2] - total_w,
            _ => rect[0] + (rect[2] - total_w) * 0.5,
        };
        let block_y = match valign {
            "top" | "start" => rect[1],
            "bottom" | "end" => rect[1] + rect[3] - total_h,
            _ => rect[1] + (rect[3] - total_h) * 0.5,
        };

        let mut all_quads: Vec<GlyphQuad> = Vec::with_capacity(text.chars().count());
        let mut char_buf = [0u8; 4];

        for (col_idx, col_chars) in columns.iter().enumerate() {
            let col_x = if right_to_left {
                block_x + total_w - cell_w - col_idx as f32 * step_x
            } else {
                block_x + col_idx as f32 * step_x
            };
            let col_h = if col_chars.is_empty() {
                0.0
            } else {
                col_chars.len() as f32 * cell_h
                    + (col_chars.len().saturating_sub(1)) as f32 * char_gap
            };
            let col_y_start = match valign {
                "bottom" | "end" => block_y + (total_h - col_h),
                "center" | "centre" | "middle" => block_y,
                _ => block_y,
            };

            for (row_idx, &ch) in col_chars.iter().enumerate() {
                if ch.is_whitespace() || ch == '\u{200B}' {
                    continue;
                }
                let s = ch.encode_utf8(&mut char_buf);
                let cell_rect = [
                    col_x,
                    col_y_start + row_idx as f32 * step_y,
                    cell_w,
                    cell_h,
                ];
                let (glyphs, _) = self.layout_pixel_text_with_blur(
                    s,
                    cell_rect,
                    font_stack,
                    font_size,
                    font_weight,
                    1.0,
                    0.0,
                    "center",
                    color,
                    blur_radius,
                    [0.0, 0.0],
                    true,
                    true,
                    pixel_scale,
                    locale_override,
                );
                all_quads.extend(glyphs);
            }
        }

        (all_quads, [total_w, total_h])
    }
}

impl Default for TextEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// 快速检测文本中是否包含 SKS `[size=...]` 富文本字号标记。
pub fn has_rich_size_tag(text: &str) -> bool {
    text.contains("[size=") || text.contains("[SIZE=")
}

/// 解析 SKS 富文本为纯文本与局部字号倍率字节区间（供 `parley::ranged_builder` 使用）。
fn extract_plain_and_size_ranges(
    text: &str,
    rich_size_clamp: Option<(f32, f32)>,
) -> Option<(String, Vec<(std::ops::Range<usize>, f32)>)> {
    if !has_rich_size_tag(text) {
        return None;
    }
    let (raw_min, raw_max) = rich_size_clamp.unwrap_or((0.25, 4.0));
    let (min_m, max_m) = (raw_min.min(raw_max), raw_min.max(raw_max));
    let segments = saki_script::parse_rich_text_segments(text);
    let mut plain = String::with_capacity(text.len());
    let mut ranges = Vec::new();
    for seg in segments {
        if seg.text.is_empty() {
            continue;
        }
        let start = plain.len();
        plain.push_str(&seg.text);
        let end = plain.len();
        if let Some(mult) = seg.size_multiplier {
            let clamped = mult.clamp(min_m, max_m);
            if (clamped - 1.0).abs() > 0.005 {
                ranges.push((start..end, clamped));
            }
        }
    }
    Some((plain, ranges))
}

/// 按纯文本可见字符数裁剪带 `[size=...]` 标记的富文本，保留可见片段的字号标记供打字机逐字排版。
pub fn slice_rich_text_by_chars(rich: &str, max_chars: usize) -> String {
    if max_chars == 0 || rich.is_empty() {
        return String::new();
    }
    if !has_rich_size_tag(rich) {
        return rich.chars().take(max_chars).collect();
    }
    let segments = saki_script::parse_rich_text_segments(rich);
    let mut out = String::with_capacity(rich.len());
    let mut remaining = max_chars;
    for seg in segments {
        if remaining == 0 {
            break;
        }
        if seg.text.is_empty() {
            continue;
        }
        let take_str: String = seg.text.chars().take(remaining).collect();
        let taken = take_str.chars().count();
        if taken == 0 {
            continue;
        }
        remaining = remaining.saturating_sub(taken);
        if let Some(mult) = seg.size_multiplier {
            if (mult - 1.0).abs() > 0.005 {
                out.push_str(&format!("[size={mult:.3}]{take_str}[/size]"));
                continue;
            }
        }
        out.push_str(&take_str);
    }
    out
}

/// 规范化 CSS `font-family` 列表，确保始终以中国大陆简体中文字体兜底（PingFang SC / Hiragino Sans GB / Microsoft YaHei / Noto Sans CJK SC）。
fn build_sc_font_stack(css_family: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for raw in css_family.split(',') {
        let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
        if trimmed.is_empty() {
            continue;
        }
        // 忽略会导致日文字形的 SourceHanSansLite（启动器/通用 UI 改用真中国大陆简体 PingFang SC）
        if trimmed.eq_ignore_ascii_case("SourceHanSansLite")
            || trimmed.eq_ignore_ascii_case("SourceHanSans")
        {
            continue;
        }
        if matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "sans-serif" | "serif" | "monospace" | "system-ui" | "-apple-system" | "blinkmacsystemfont"
        ) {
            continue;
        }
        let mapped = crate::canonical_font_alias(trimmed);
        parts.push(format!("\"{mapped}\""));
    }
    for sc in [
        "\"PingFang SC\"",
        "\"Hiragino Sans GB\"",
        "\"Microsoft YaHei\"",
        "\"Noto Sans CJK SC\"",
        "\"STHeiti\"",
        "sans-serif",
    ] {
        if !parts.iter().any(|p| p.eq_ignore_ascii_case(sc)) {
            parts.push(sc.to_string());
        }
    }
    parts.join(", ")
}

/// 构造通用像素字体回退栈：保留指定字体顺序，展开项目声明的别名回退链与全局回退链，并追加系统字体兜底。
pub(crate) fn build_pixel_font_stack(
    primary_stack: &str,
    fallbacks: &[String],
    alias_fallbacks: &HashMap<String, Vec<String>>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut push_unique = |name: &str| {
        let quoted = if name == "sans-serif" {
            name.to_string()
        } else {
            format!("\"{name}\"")
        };
        if !parts.iter().any(|p| p.eq_ignore_ascii_case(&quoted)) {
            parts.push(quoted);
        }
    };

    for raw in primary_stack.split(',') {
        let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
        if trimmed.is_empty() {
            continue;
        }
        if matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "sans-serif" | "serif" | "monospace" | "system-ui" | "-apple-system" | "blinkmacsystemfont"
        ) {
            continue;
        }
        push_unique(trimmed);
        if let Some(extra) = alias_fallbacks.get(&trimmed.to_ascii_lowercase()) {
            for fb in extra {
                push_unique(fb);
            }
        }
    }

    for fb in fallbacks {
        let trimmed = fb.trim().trim_matches('"').trim_matches('\'');
        if !trimmed.is_empty() {
            push_unique(trimmed);
        }
    }

    for fallback in [
        "PingFang SC",
        "Hiragino Sans GB",
        "Microsoft YaHei",
        "Noto Sans CJK SC",
        "STHeiti",
        "sans-serif",
    ] {
        push_unique(fallback);
    }

    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_mode_renders_and_measures_rich_tags_literally() {
        let mut engine = TextEngine::new();
        let sample = "[size=1.5]测试[/size]";
        let plain_opts = TextRenderOptions::plain();

        let measured_plain =
            engine.measure_text_width_with_opts(sample, "PingFang SC", 20.0, [1.0, 1.0], plain_opts);
        let measured_default = engine.measure_text_width(sample, "PingFang SC", 20.0, [1.0, 1.0]);
        assert!((measured_plain - measured_default).abs() < 0.01);

        // 逐字原样测宽：前缀 + 中文 + 后缀，与整串纯文本宽度在误差内一致（且明显宽于仅 "测试"）
        let (glyphs_plain, caret_plain) = engine.layout_text_with_caret_with_opts(
            sample,
            [0.0, 0.0, 1200.0, 80.0],
            [0.0; 4],
            "PingFang SC",
            20.0,
            400,
            28.0,
            0.0,
            "left",
            [1.0; 4],
            None,
            None,
            false,
            true,
            [1.0, 1.0],
            plain_opts,
        );
        assert_eq!(glyphs_plain.len(), sample.chars().count());
        let caret_x = caret_plain.expect("plain caret")[0];
        assert!(
            (caret_x - measured_plain).abs() < 0.5,
            "caret_x={caret_x} should match measured_plain={measured_plain}"
        );

        let full_tags = "[size=1.5]测试[w=1][／size][pass]abc[/pass]";
        let full_plain_glyphs = engine.layout_text_with_opts(
            full_tags,
            [0.0, 0.0, 1200.0, 80.0],
            [0.0; 4],
            "PingFang SC",
            20.0,
            400,
            28.0,
            0.0,
            "left",
            [1.0; 4],
            None,
            None,
            false,
            true,
            [1.0, 1.0],
            plain_opts,
        );
        assert_eq!(full_plain_glyphs.len(), full_tags.chars().count());

        let only_inner_w = engine.measure_text_width("测试", "PingFang SC", 20.0, [1.0, 1.0]);
        assert!(measured_plain > only_inner_w * 2.0);
    }

    #[test]
    fn cache_isolates_parse_rich_true_and_false() {
        let mut engine = TextEngine::new();
        let sample = "[size=1.8]测试[/size]";

        // 先走 rich=true，再走 rich=false，验证缓存互不污染
        let rich_w = engine.measure_text_width_with_opts(
            sample,
            "PingFang SC",
            20.0,
            [1.0, 1.0],
            TextRenderOptions::rich(),
        );
        let plain_w = engine.measure_text_width_with_opts(
            sample,
            "PingFang SC",
            20.0,
            [1.0, 1.0],
            TextRenderOptions::plain(),
        );
        assert!(plain_w > rich_w);

        let rich_glyphs = engine.layout_text_with_opts(
            sample,
            [0.0, 0.0, 1200.0, 80.0],
            [0.0; 4],
            "PingFang SC",
            20.0,
            400,
            28.0,
            0.0,
            "left",
            [1.0; 4],
            None,
            None,
            false,
            true,
            [1.0, 1.0],
            TextRenderOptions::rich(),
        );
        let plain_glyphs = engine.layout_text_with_opts(
            sample,
            [0.0, 0.0, 1200.0, 80.0],
            [0.0; 4],
            "PingFang SC",
            20.0,
            400,
            28.0,
            0.0,
            "left",
            [1.0; 4],
            None,
            None,
            false,
            true,
            [1.0, 1.0],
            TextRenderOptions::plain(),
        );
        assert_eq!(rich_glyphs.len(), 2);
        assert_eq!(plain_glyphs.len(), sample.chars().count());
    }

    #[test]
    fn rich_size_clamp_and_locale_override_take_effect_without_mutating_default_locale() {
        let mut engine = TextEngine::new();
        let sample = "普[size=3.0]大[/size]字";

        let unclamped_w = engine.measure_text_width_with_opts(
            sample,
            "PingFang SC",
            20.0,
            [1.0, 1.0],
            TextRenderOptions::rich(),
        );
        let clamped_opts = TextRenderOptions {
            parse_rich: true,
            rich_size_clamp: Some((0.8, 1.2)),
            locale_override: None,
        };
        let clamped_w = engine.measure_text_width_with_opts(
            sample,
            "PingFang SC",
            20.0,
            [1.0, 1.0],
            clamped_opts,
        );
        assert!(
            clamped_w < unclamped_w,
            "clamped_w={clamped_w} should be smaller than unclamped_w={unclamped_w}"
        );

        let unclamped_glyphs = engine.layout_text_with_opts(
            sample,
            [0.0, 0.0, 800.0, 120.0],
            [0.0; 4],
            "PingFang SC",
            20.0,
            400,
            32.0,
            0.0,
            "left",
            [1.0; 4],
            None,
            None,
            false,
            true,
            [1.0, 1.0],
            TextRenderOptions::rich(),
        );
        let clamped_glyphs = engine.layout_text_with_opts(
            sample,
            [0.0, 0.0, 800.0, 120.0],
            [0.0; 4],
            "PingFang SC",
            20.0,
            400,
            32.0,
            0.0,
            "left",
            [1.0; 4],
            None,
            None,
            false,
            true,
            [1.0, 1.0],
            clamped_opts,
        );
        let max_h_unclamped = unclamped_glyphs.iter().map(|g| g.rect[3]).fold(0.0f32, f32::max);
        let max_h_clamped = clamped_glyphs.iter().map(|g| g.rect[3]).fold(0.0f32, f32::max);
        assert!(max_h_clamped < max_h_unclamped);

        // locale_override 生效且不改变 TextEngine 默认 locale_tag
        let before_tag = engine.locale_tag.clone();
        let ja_opts = TextRenderOptions {
            parse_rich: false,
            rich_size_clamp: None,
            locale_override: Some("ja-JP"),
        };
        let ja_glyphs = engine.layout_text_with_opts(
            "直骨",
            [0.0, 0.0, 400.0, 60.0],
            [0.0; 4],
            "PingFang SC",
            20.0,
            400,
            28.0,
            0.0,
            "left",
            [1.0; 4],
            None,
            None,
            false,
            true,
            [1.0, 1.0],
            ja_opts,
        );
        assert_eq!(ja_glyphs.len(), 2);
        assert_eq!(engine.locale_tag, before_tag);
        assert!(engine.layout_cache.keys().any(|k| k.locale_override.as_deref() == Some("ja-JP")));
        let _ = engine.measure_text_width_with_opts("直骨", "PingFang SC", 20.0, [1.0, 1.0], ja_opts);
        assert!(engine.measure_cache.keys().any(|k| k.locale_override.as_deref() == Some("ja-JP")));
    }

    #[test]
    fn skia_gaussian_blur_mask_conserves_energy_and_decays_smoothly() {
        // 1. 验证 Skia blurRadius -> sigma 换算与 Flutter Shadow.convertRadiusToSigma 逐字节一致
        assert_eq!(skia_blur_radius_to_sigma(0.0), 0.0);
        assert!((skia_blur_radius_to_sigma(6.0) - (6.0 * 0.57735 + 0.5)).abs() < 1e-6);
        assert!((skia_blur_radius_to_sigma(4.0) - (4.0 * 0.57735 + 0.5)).abs() < 1e-6);

        // 2. 构造 32px 像素字体典型竖笔画（4×24 实心像素块），检验 ds=1 (sigma=4.0) 能量守恒与平滑衰减
        let (w, h) = (4usize, 24usize);
        let src = vec![255u8; w * h];
        let src_sum: f64 = src.iter().map(|&v| v as f64).sum();

        let (blurred, out_w, out_h, pad, ds) = gaussian_blur_alpha_mask(&src, w, h, 4.0);
        assert_eq!(ds, 1);
        assert_eq!(pad, 10);
        assert_eq!(out_w, w + pad * 2);
        assert_eq!(out_h, h + pad * 2);
        let out_sum: f64 = blurred.iter().map(|&v| v as f64).sum();
        let rel_err = (out_sum - src_sum).abs() / src_sum;
        assert!(
            rel_err < 0.01,
            "ds=1 高斯卷积总 Alpha 积分误差必须 < 1%，实际: {:.4}% (src={src_sum}, out={out_sum})",
            rel_err * 100.0
        );

        let cx = out_w / 2;
        let cy = out_h / 2;
        let center_cov = blurred[cy * out_w + cx] as f32 / 255.0;
        let mid_cov = blurred[cy * out_w + (cx + 4)] as f32 / 255.0;
        let edge_cov = blurred[cy * out_w] as f32 / 255.0;
        assert!(
            center_cov > mid_cov && mid_cov > edge_cov,
            "中心峰值 ({center_cov:.3}) > 外围 ({mid_cov:.3}) > 边缘 ({edge_cov:.3})"
        );
        assert!(
            edge_cov < 0.03,
            "边界处高斯尾应平滑归零，实际 edge_cov={edge_cov:.4}"
        );
        // 双层叠加（2× Shadow blur=6.0）中心有效覆盖度应清晰可读（35%–75%）
        let two_layer_center = 1.0 - (1.0 - center_cov).powi(2);
        assert!(
            two_layer_center >= 0.35 && two_layer_center <= 0.75,
            "32px 典型笔画双层 blur=6 叠加中心覆盖度应在 35%–75%，实际: {:.1}% (单层 {:.1}%)",
            two_layer_center * 100.0,
            center_cov * 100.0
        );

        // 3. 验证大半径降采样分支（sigma=11.0 -> ds=2, sigma=19.5 -> ds=3）同样能量守恒且紧凑
        for (sigma, expect_ds) in [(11.0f32, 2usize), (19.5f32, 3usize)] {
            let (bw, bh) = (24usize, 36usize);
            let block = vec![255u8; bw * bh];
            let b_src_sum: f64 = block.iter().map(|&v| v as f64).sum();
            let (b_out, bow, boh, _bpad, bds) = gaussian_blur_alpha_mask(&block, bw, bh, sigma);
            assert_eq!(bds, expect_ds);
            let b_out_sum: f64 =
                b_out.iter().map(|&v| v as f64).sum::<f64>() * (bds * bds) as f64;
            let b_err = (b_out_sum - b_src_sum).abs() / b_src_sum;
            assert!(
                b_err < 0.015,
                "sigma={sigma} ds={bds} 能量守恒误差应 < 1.5%，实际 {:.4}%",
                b_err * 100.0
            );
            let b_center = b_out[(boh / 2) * bow + (bow / 2)] as f32 / 255.0;
            let b_edge = b_out[(boh / 2) * bow] as f32 / 255.0;
            assert!(b_center > b_edge && b_edge < 0.03);
        }
    }

    struct InMemoryFontStore {
        files: HashMap<String, Vec<u8>>,
    }

    impl AssetStore for InMemoryFontStore {
        fn read_bytes(&self, logical_path: &str) -> saki_assets::Result<Vec<u8>> {
            self.files
                .get(logical_path)
                .cloned()
                .ok_or_else(|| saki_assets::AssetError::NotFound(logical_path.to_string()))
        }

        fn exists(&self, logical_path: &str) -> bool {
            self.files.contains_key(logical_path)
        }

        fn list_files(&self) -> Vec<String> {
            self.files.keys().cloned().collect()
        }
    }

    fn extract_system_font_bytes_for_test() -> Vec<u8> {
        let mut probe = TextEngine::new();
        let shape = probe.shape_pixel_text_cached(
            "ABC012",
            None,
            "PingFang SC",
            24.0,
            400,
            24.0,
            0.0,
            0,
            1.0,
            None,
        );
        assert!(!shape.runs.is_empty(), "system font should shape ASCII");
        shape.runs[0].font.data.as_ref().to_vec()
    }

    #[test]
    fn register_project_fonts_shares_single_blob_across_aliases_and_fallbacks() {
        let font_bytes = extract_system_font_bytes_for_test();
        assert!(!font_bytes.is_empty());

        let mut files = HashMap::new();
        files.insert("Assets/fonts/TestSharedFont.ttf".to_string(), font_bytes);
        let store: Arc<dyn AssetStore> = Arc::new(InMemoryFontStore { files });

        let mut engine = TextEngine::new();
        let rev_before = engine.font_revision();
        let cfg = saki_assets::FontAssetConfig {
            path: "fonts/TestSharedFont.ttf".to_string(),
            aliases: vec![
                "SharedAliasAlpha".to_string(),
                "SharedAliasBeta".to_string(),
                "SharedAliasGamma".to_string(),
            ],
            fallback_for: vec!["SharedFallbackTarget".to_string()],
        };
        let loaded = engine.register_project_fonts(&[], Some(&store), &[cfg]);
        assert_eq!(loaded, 1);
        assert!(engine.font_revision() > rev_before);

        let s_alpha = engine.shape_pixel_text_cached(
            "ABC",
            None,
            "SharedAliasAlpha",
            24.0,
            400,
            24.0,
            0.0,
            0,
            1.0,
            None,
        );
        let s_beta = engine.shape_pixel_text_cached(
            "ABC",
            None,
            "SharedAliasBeta",
            24.0,
            400,
            24.0,
            0.0,
            0,
            1.0,
            None,
        );
        let s_gamma = engine.shape_pixel_text_cached(
            "ABC",
            None,
            "SharedAliasGamma",
            24.0,
            400,
            24.0,
            0.0,
            0,
            1.0,
            None,
        );
        let s_fallback = engine.shape_pixel_text_cached(
            "ABC",
            None,
            "SharedFallbackTarget",
            24.0,
            400,
            24.0,
            0.0,
            0,
            1.0,
            None,
        );

        let id_alpha = s_alpha.runs[0].font.data.id();
        let ptr_alpha = s_alpha.runs[0].font.data.data().as_ptr();
        for (name, shape) in [
            ("SharedAliasBeta", &s_beta),
            ("SharedAliasGamma", &s_gamma),
            ("SharedFallbackTarget", &s_fallback),
        ] {
            assert_eq!(
                shape.runs[0].font.data.id(),
                id_alpha,
                "别名 {name} 必须共享同一个 fontique Blob ID（避免图集重复光栅化）"
            );
            assert_eq!(
                shape.runs[0].font.data.data().as_ptr(),
                ptr_alpha,
                "别名 {name} 必须共享同一份底层字节缓冲区（零字节重复拷贝）"
            );
        }
    }

    #[test]
    fn pixel_shape_cache_hits_across_measure_layout_scroll_and_invalidates_on_font_revision() {
        let mut engine = TextEngine::new();
        let line = "这是一段用于验证像素排版缓存复用与滚动偏移平移精度的中文对白。";

        // 1. 不换行模式：先 measure(INFINITY)，再不同原点/对齐/v_center 的 layout -> 100% 共享同一条目
        let m_hud = engine.measure_pixel_text_wrapped(
            "剩余 12 天 85%",
            f32::INFINITY,
            "PingFang SC",
            36.0,
            400,
            1.0,
            0.0,
            [1.0, 1.0],
            Some("zh-Hans-CN"),
        );
        assert_eq!(engine.pixel_shape_misses, 1);
        assert_eq!(engine.pixel_shape_hits, 0);

        let (quads_hud, m_hud_draw) = engine.layout_pixel_text(
            "剩余 12 天 85%",
            [120.0, 40.0, 400.0, 60.0],
            "PingFang SC",
            36.0,
            400,
            1.0,
            0.0,
            "center",
            [1.0; 4],
            true,
            true,
            [1.0, 1.0],
            Some("zh-Hans-CN"),
        );
        assert!(!quads_hud.is_empty());
        assert!((m_hud.max_line_width - m_hud_draw.max_line_width).abs() < 1e-3);
        assert_eq!(engine.pixel_shape_misses, 1);
        assert_eq!(engine.pixel_shape_hits, 1);

        // 2. 自动折行模式：measure_pixel_text_wrapped -> layout_pixel_text_with_shadows -> 滚动平移，仅首次 miss
        let m_wrap = engine.measure_pixel_text_wrapped(
            line,
            320.0,
            "PingFang SC",
            32.0,
            400,
            48.0,
            0.15,
            [1.0, 1.0],
            Some("zh-Hans-CN"),
        );
        assert!(m_wrap.line_count >= 2);
        assert_eq!(engine.pixel_shape_misses, 2);

        let shadows = [PixelTextShadowLayer {
            color: [0.3, 0.2, 0.6, 0.8],
            offset: [0.0, 0.0],
            blur: 3.0,
            spread: 0.0,
        }];
        let (_, fg_a, m_a) = engine.layout_pixel_text_with_shadows(
            line,
            [100.0, 200.0, 320.0, 180.0],
            "PingFang SC",
            32.0,
            400,
            48.0,
            0.15,
            "left",
            [1.0; 4],
            &shadows,
            false,
            false,
            [1.0, 1.0],
            Some("zh-Hans-CN"),
        );
        assert_eq!(engine.pixel_shape_misses, 2);
        assert_eq!(engine.pixel_shape_hits, 2);

        // 模拟 3 行视口向上滚动 42px：应 100% 命中缓存且坐标精确平移 -42.0
        let (_, fg_b, m_b) = engine.layout_pixel_text_with_shadows(
            line,
            [100.0, 158.0, 320.0, 180.0],
            "PingFang SC",
            32.0,
            400,
            48.0,
            0.15,
            "left",
            [1.0; 4],
            &shadows,
            false,
            false,
            [1.0, 1.0],
            Some("zh-Hans-CN"),
        );
        assert_eq!(engine.pixel_shape_misses, 2);
        assert_eq!(engine.pixel_shape_hits, 3);
        assert_eq!(fg_a.len(), fg_b.len());
        assert!((fg_a[0].rect[1] - fg_b[0].rect[1] - 42.0).abs() < 0.01);
        let ca = m_a.last_caret.expect("caret a");
        let cb = m_b.last_caret.expect("caret b");
        assert!((ca[1] - cb[1] - 42.0).abs() < 0.01);

        // 3. 修改字体回退链或注册新字体 -> font_revision 递增，自动失效缓存触发重新排版
        let rev0 = engine.font_revision();
        engine.set_pixel_font_fallbacks(vec!["PingFang SC".to_string()]);
        assert_eq!(engine.font_revision(), rev0 + 1);
        let _ = engine.measure_pixel_text_wrapped(
            line,
            320.0,
            "PingFang SC",
            32.0,
            400,
            48.0,
            0.15,
            [1.0, 1.0],
            Some("zh-Hans-CN"),
        );
        assert_eq!(engine.pixel_shape_misses, 3);

        let font_bytes = extract_system_font_bytes_for_test();
        assert!(engine.register_font_bytes("CustomRevFont", font_bytes));
        assert_eq!(engine.font_revision(), rev0 + 2);
        let _ = engine.measure_pixel_text_wrapped(
            line,
            320.0,
            "PingFang SC",
            32.0,
            400,
            48.0,
            0.15,
            [1.0, 1.0],
            Some("zh-Hans-CN"),
        );
        assert_eq!(engine.pixel_shape_misses, 4);
    }

    #[test]
    fn pixel_shape_cache_enforces_capacity_and_lru_eviction() {
        let mut engine = TextEngine::new();

        // 先填满容量上限 PIXEL_SHAPE_CACHE_CAPACITY (512)
        for i in 0..PIXEL_SHAPE_CACHE_CAPACITY {
            let s = format!("line-{i}");
            let _ = engine.measure_pixel_text_wrapped(
                &s,
                f32::INFINITY,
                "PingFang SC",
                20.0,
                400,
                1.0,
                0.0,
                [1.0, 1.0],
                None,
            );
        }
        assert_eq!(engine.pixel_shape_cache.len(), PIXEL_SHAPE_CACHE_CAPACITY);
        let misses_full = engine.pixel_shape_misses;

        // 刷新第 0 条使其成为最近使用，最久未使用的是第 1 条
        let _ = engine.measure_pixel_text_wrapped(
            "line-0",
            f32::INFINITY,
            "PingFang SC",
            20.0,
            400,
            1.0,
            0.0,
            [1.0, 1.0],
            None,
        );
        assert_eq!(engine.pixel_shape_misses, misses_full);

        // 再插入 10 条新文本，容量保持严格不超过上限，且 line-1 被淘汰、line-0 仍保留
        for i in PIXEL_SHAPE_CACHE_CAPACITY..(PIXEL_SHAPE_CACHE_CAPACITY + 10) {
            let s = format!("line-{i}");
            let _ = engine.measure_pixel_text_wrapped(
                &s,
                f32::INFINITY,
                "PingFang SC",
                20.0,
                400,
                1.0,
                0.0,
                [1.0, 1.0],
                None,
            );
            assert!(engine.pixel_shape_cache.len() <= PIXEL_SHAPE_CACHE_CAPACITY);
        }
        assert_eq!(engine.pixel_shape_cache.len(), PIXEL_SHAPE_CACHE_CAPACITY);

        let misses_before_probe = engine.pixel_shape_misses;
        // line-0 应仍然命中
        let _ = engine.measure_pixel_text_wrapped(
            "line-0",
            f32::INFINITY,
            "PingFang SC",
            20.0,
            400,
            1.0,
            0.0,
            [1.0, 1.0],
            None,
        );
        assert_eq!(
            engine.pixel_shape_misses, misses_before_probe,
            "刚访问过的 line-0 不应被 LRU 淘汰"
        );

        // line-1 应已被淘汰（miss + 1）
        let _ = engine.measure_pixel_text_wrapped(
            "line-1",
            f32::INFINITY,
            "PingFang SC",
            20.0,
            400,
            1.0,
            0.0,
            [1.0, 1.0],
            None,
        );
        assert_eq!(
            engine.pixel_shape_misses,
            misses_before_probe + 1,
            "最久未访问的 line-1 应已被精准淘汰"
        );
    }

    #[test]
    fn atlas_blur_downsampling_guard_border_and_frame_aware_shelf_lru_eviction() {
        let mut engine = TextEngine::new();
        let shadows = [
            PixelTextShadowLayer {
                color: [0.4, 0.2, 0.8, 0.6],
                offset: [0.0, 0.0],
                blur: 3.0,
                spread: 0.0,
            },
            PixelTextShadowLayer {
                color: [0.4, 0.2, 0.8, 0.35],
                offset: [0.0, 0.0],
                blur: 7.0,
                spread: 0.0,
            },
        ];

        // 1. 验证常规对白 42px 汉字的双层发光在图集中启用 0.5x 降采样并带 1px 透明白保护边
        let (shadow_runs, fg_quads, _) = engine.layout_pixel_text_with_shadows(
            "永国",
            [0.0, 0.0, 400.0, 100.0],
            "PingFang SC",
            42.0,
            400,
            1.45,
            0.0,
            "left",
            [1.0; 4],
            &shadows,
            false,
            true,
            [1.0, 1.0],
            Some("zh-Hans-CN"),
        );
        assert_eq!(shadow_runs.len(), 2);
        assert_eq!(fg_quads.len(), 2);
        assert!(engine.blur_scratch.padded.capacity() > 0);
        for run in &shadow_runs {
            for q in run {
                assert_eq!(q.blur, PREBLURRED_GLYPH_BLUR);
                assert!(q.uv[0] > 0.0 && q.uv[1] > 0.0 && q.uv[2] < 1.0 && q.uv[3] < 1.0);
                // 物理尺寸应比锐利字形向外柔和扩展
                assert!(q.rect[2] > fg_quads[0].rect[2]);
            }
        }

        let uploads = engine.take_uploads();
        // 前 2 个为 blur=3.0 阴影、中间 2 个为 blur=7.0 阴影、最后 2 个为锐利前景
        assert_eq!(uploads.len(), 6);
        let fg_upload_w = uploads[4].w;
        for blurred_up in &uploads[0..4] {
            // 图集边界安全
            assert!(blurred_up.x + blurred_up.w <= ATLAS_SIZE);
            assert!(blurred_up.y + blurred_up.h <= ATLAS_SIZE);
            // 启用 ds=2 后，图集上传边长远小于无降采样 (fg_w + 2*12 + 2 ≈ 66px)
            assert!(
                blurred_up.w < fg_upload_w + 18,
                "ds=2 模糊字形图集宽度 ({}) 应显著紧凑于无降采样 (fg_w={fg_upload_w})",
                blurred_up.w
            );
            // 验证四周 1px 保护边 Alpha 全部为 0，杜绝 linear_sampler 邻字渗色
            let uw = blurred_up.w as usize;
            let uh = blurred_up.h as usize;
            for x in 0..uw {
                assert_eq!(blurred_up.rgba[x * 4 + 3], 0, "top guard border alpha != 0");
                assert_eq!(
                    blurred_up.rgba[((uh - 1) * uw + x) * 4 + 3],
                    0,
                    "bottom guard border alpha != 0"
                );
            }
            for y in 0..uh {
                assert_eq!(
                    blurred_up.rgba[(y * uw) * 4 + 3],
                    0,
                    "left guard border alpha != 0"
                );
                assert_eq!(
                    blurred_up.rgba[(y * uw + (uw - 1)) * 4 + 3],
                    0,
                    "right guard border alpha != 0"
                );
            }
        }

        // 2. 验证多帧推进填满 2048×2048 图集时，优先进行货架级 LRU 局部回收而非整表清空，
        //    且当前帧引用的热字形（如 HUD）保持完好且 atlas_gen 不递增
        let mut engine2 = TextEngine::new();
        engine2.begin_frame();
        // 写入并锁定一批在每帧都会复用的热字形
        let _ = engine2.layout_pixel_text(
            "HUD240",
            [0.0, 0.0, 300.0, 50.0],
            "PingFang SC",
            24.0,
            400,
            1.0,
            0.0,
            "left",
            [1.0; 4],
            false,
            true,
            [1.0, 1.0],
            None,
        );
        let hot_keys: Vec<GlyphCacheKey> = engine2.glyphs.keys().copied().collect();
        assert!(!hot_keys.is_empty());
        let _ = engine2.take_uploads();

        // 跨多个帧不断塞入大量不同大字号的汉字，撑满整个 2048×2048 图集高度
        let sample_chars = "天地玄黄宇宙洪荒日月盈昃辰宿列张寒来暑往秋收冬藏闰余成岁律吕调阳云腾致雨露结为霜金生丽水玉出昆冈剑号巨阙珠称夜光果珍李柰菜重芥姜海咸河淡鳞潜羽翔龙师火帝鸟官人皇始制文字乃服衣裳推位让国有虞陶唐吊民伐罪周发殷汤坐朝问道垂拱平章爱育黎首臣伏戎羌遐迩一体率宾归王鸣凤在竹白驹食场化被草木赖及万方盖此身发四大五常恭惟鞠养岂敢毁伤女慕贞洁男效才良知过必改得能莫忘罔谈彼短靡恃己长信使可覆器欲难量墨悲丝染诗赞羔羊景行维贤克念作圣德建名立形端表正空谷传声虚堂习听祸因恶积福缘善庆尺璧非宝寸阴是竞资父事君曰严与敬孝当竭力忠则尽命临深履薄夙兴温清似兰斯馨如松之盛川流不息渊澄取映容止若思言辞安定笃初诚美慎终宜令荣业所基籍甚无竟学优登仕摄职从政存以甘棠去而益咏乐殊贵贱礼别尊卑上和下睦夫唱妇随外受傅训入奉母仪诸姑伯叔犹子比儿孔怀兄弟同气连枝交友投分切磨箴规仁慈隐恻造次弗离节义廉退颠沛匪亏性静情逸心动神疲守真志满逐物意移坚持雅操好爵自縻";
        let gen_before = engine2.atlas_gen;
        let mut frame = 0usize;
        while engine2.atlas_shelf_evictions == 0 && frame < 40 {
            engine2.begin_frame();
            // 每帧刷新热字形，标记其所属货架为当前帧活跃
            let _ = engine2.layout_pixel_text(
                "HUD240",
                [0.0, 0.0, 300.0, 50.0],
                "PingFang SC",
                24.0,
                400,
                1.0,
                0.0,
                "left",
                [1.0; 4],
                false,
                true,
                [1.0, 1.0],
                None,
            );
            // 每帧引入一批新大字号字形，推动图集达到上限并触发冷货架回收
            let size = 72.0 + (frame as f32) * 3.0;
            let _ = engine2.layout_pixel_text(
                sample_chars,
                [0.0, 0.0, 1800.0, 1200.0],
                "PingFang SC",
                size,
                400,
                1.2,
                0.0,
                "left",
                [1.0; 4],
                false,
                false,
                [1.0, 1.0],
                None,
            );
            let ups = engine2.take_uploads();
            for u in &ups {
                assert!(u.x + u.w <= ATLAS_SIZE && u.y + u.h <= ATLAS_SIZE);
            }
            frame += 1;
        }

        assert!(
            engine2.atlas_shelf_evictions > 0,
            "填满图集后应触发货架级 LRU 局部回收"
        );
        assert_eq!(
            engine2.atlas_full_resets, 0,
            "跨帧填满图集应通过冷货架回收完成，不得触发整表清空"
        );
        assert_eq!(
            engine2.atlas_gen, gen_before,
            "局部冷货架回收不应破坏活跃帧 UV（atlas_gen 保持不变）"
        );
        for k in &hot_keys {
            assert!(
                engine2.glyphs.contains_key(k),
                "当前帧持续活跃的 HUD 热字形必须保留在图集中"
            );
        }
    }

    #[test]
    fn project_fonts_load_lazily_via_mmap_and_defer_system_font_scan() {
        let font_bytes = extract_system_font_bytes_for_test();
        assert!(!font_bytes.is_empty());

        let dir = std::env::temp_dir().join(format!(
            "saki_text_lazy_font_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("fonts")).unwrap();
        fs::write(dir.join("fonts/FontAlpha.ttf"), &font_bytes).unwrap();
        fs::write(dir.join("fonts/FontBeta.ttf"), &font_bytes).unwrap();

        let mut engine = TextEngine::new();
        assert!(
            !engine.system_fonts_loaded,
            "TextEngine::new() 默认不应立即扫描全系统字体"
        );

        let cfgs = vec![
            saki_assets::FontAssetConfig {
                path: "fonts/FontAlpha.ttf".into(),
                aliases: vec!["LazyAlpha".into()],
                fallback_for: vec![],
            },
            saki_assets::FontAssetConfig {
                path: "fonts/FontBeta.ttf".into(),
                aliases: vec!["LazyBeta".into()],
                fallback_for: vec![],
            },
        ];
        let count = engine.register_project_fonts(&[dir.clone()], None, &cfgs);
        assert_eq!(count, 2);
        assert_eq!(
            engine.lazy_project_fonts.iter().filter(|f| f.loaded).count(),
            0,
            "register_project_fonts 启动期不得立即读盘加载字体"
        );
        assert!(
            !engine.system_fonts_loaded,
            "仅登记项目字体不应触发系统字体扫描"
        );

        // 1. 仅排版 LazyAlpha：应只物化 FontAlpha（经 mmap），FontBeta 仍为未加载，且未扫描系统字体
        let shape_alpha = engine.shape_pixel_text_cached(
            "ABC",
            None,
            "LazyAlpha",
            24.0,
            400,
            24.0,
            0.0,
            0,
            1.0,
            None,
        );
        assert!(!shape_alpha.glyphs.is_empty());
        assert!(shape_alpha.glyphs.iter().all(|g| g.glyph_id != 0));
        assert!(engine.lazy_project_fonts[0].loaded, "请求的 LazyAlpha 应已物化");
        assert!(
            !engine.lazy_project_fonts[1].loaded,
            "未使用的 LazyBeta 必须保持 0 内存未加载"
        );
        assert!(
            !engine.system_fonts_loaded,
            "项目字体已覆盖全部字形时不应扫描系统字体"
        );

        // 2. 请求中文且若当前拉丁项目字体缺字（或显式请求系统字体），应自动懒加载系统字体并零缺字
        let shape_cn = engine.shape_pixel_text_cached(
            "中文测试",
            None,
            "LazyAlpha",
            24.0,
            400,
            24.0,
            0.0,
            0,
            1.0,
            None,
        );
        assert!(!shape_cn.glyphs.is_empty());
        assert!(
            shape_cn.glyphs.iter().all(|g| g.glyph_id != 0),
            "中文字形必须完整无 .notdef 缺字"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
