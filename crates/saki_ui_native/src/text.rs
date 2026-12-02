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

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fontique::{Blob, FontInfoOverride};
use parley::{
    Alignment, AlignmentOptions, FontContext, FontFamily, FontWeight, Language, Layout,
    LayoutContext, LineHeight, PositionedLayoutItem, StyleProperty,
};
use saki_assets::AssetStore;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::FontRef;
use saki_renderer::{GlyphQuad, PREBLURRED_GLYPH_BLUR};

const ATLAS_SIZE: u32 = 2048;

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
    let sigma_ds = sigma / ds as f32;
    let radius = (2.5 * sigma_ds).ceil().max(1.0).min(24.0) as usize;
    let pad_phys = radius * ds;

    // 1. 构造精确归一化 1D 高斯核（长度 2*radius + 1，sum == 1.0）
    let klen = radius * 2 + 1;
    let mut kernel = vec![0.0f32; klen];
    let inv_two_sq = 0.5 / (sigma_ds * sigma_ds);
    let mut ksum = 0.0f32;
    for (i, slot) in kernel.iter_mut().enumerate() {
        let d = i as f32 - radius as f32;
        let v = (-d * d * inv_two_sq).exp();
        *slot = v;
        ksum += v;
    }
    let inv_ksum = 1.0 / ksum.max(1e-8);
    for v in &mut kernel {
        *v *= inv_ksum;
    }

    // 2. 构建四边零填充工作缓冲（ds == 1 零降采样拷贝；ds > 1 能量守恒箱式降采样）
    let src_ds_w = (w + ds - 1) / ds;
    let src_ds_h = (h + ds - 1) / ds;
    let out_w = src_ds_w + radius * 2;
    let out_h = src_ds_h + radius * 2;
    let mut padded = vec![0.0f32; out_w * out_h];

    if ds == 1 {
        for y in 0..h {
            let src_row = &src[y * w..(y + 1) * w];
            let dst_off = (y + radius) * out_w + radius;
            for x in 0..w {
                padded[dst_off + x] = src_row[x] as f32;
            }
        }
    } else {
        let inv_area = 1.0 / (ds * ds) as f32;
        for y in 0..h {
            let dy = radius + y / ds;
            let src_row = &src[y * w..(y + 1) * w];
            let dst_row = dy * out_w;
            for x in 0..w {
                let dx = radius + x / ds;
                padded[dst_row + dx] += src_row[x] as f32 * inv_area;
            }
        }
    }

    // 3. 水平 1D 高斯卷积（仅遍历非零行区间 [radius, radius + src_ds_h)）
    let mut horiz = vec![0.0f32; out_w * out_h];
    let sx_min = radius;
    let sx_max = radius + src_ds_w;
    for y in radius..(radius + src_ds_h) {
        let row_off = y * out_w;
        for x in 0..out_w {
            let k_lo = (sx_min + radius).saturating_sub(x);
            let k_hi = klen.min((sx_max + radius).saturating_sub(x));
            let mut acc = 0.0f32;
            for k in k_lo..k_hi {
                let sx = x + k - radius;
                acc += padded[row_off + sx] * kernel[k];
            }
            horiz[row_off + x] = acc;
        }
    }

    // 4. 垂直 1D 高斯卷积（逐行累加，自动向量化）
    let mut out = vec![0u8; out_w * out_h];
    let mut row_acc = vec![0.0f32; out_w];
    let sy_min = radius;
    let sy_max = radius + src_ds_h;
    for y in 0..out_h {
        row_acc.fill(0.0);
        let k_lo = (sy_min + radius).saturating_sub(y);
        let k_hi = klen.min((sy_max + radius).saturating_sub(y));
        for k in k_lo..k_hi {
            let sy = y + k - radius;
            let w_k = kernel[k];
            let src_row = &horiz[sy * out_w..(sy + 1) * out_w];
            for x in 0..out_w {
                row_acc[x] += src_row[x] * w_k;
            }
        }
        let dst_row = &mut out[y * out_w..(y + 1) * out_w];
        for x in 0..out_w {
            dst_row[x] = row_acc[x].round().clamp(0.0, 255.0) as u8;
        }
    }

    (out, out_w, out_h, pad_phys, ds)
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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

struct PendingPixelGlyph {
    font: parley::FontData,
    glyph_id: u16,
    font_size: f32,
    norm_coords: Vec<i16>,
    rel_x_phys: f32,
    rel_y_phys: f32,
}

pub struct TextEngine {
    font_cx: FontContext,
    layout_cx: LayoutContext<[u8; 4]>,
    scale_ctx: ScaleContext,
    glyphs: HashMap<GlyphCacheKey, CachedGlyph>,
    layout_cache: HashMap<LayoutCacheKey, (u64, Vec<CachedPositionedGlyph>, [f32; 3])>,
    measure_cache: HashMap<MeasureCacheKey, (u64, f32)>,
    wrap_height_cache: HashMap<WrapHeightCacheKey, (u64, f32)>,
    cache_tick: u64,
    atlas_gen: u64,
    cursor_x: u32,
    cursor_y: u32,
    row_height: u32,
    pending_uploads: Vec<AtlasUpload>,
    zh_cn_locale: Option<Language>,
    locale_tag: String,
    pixel_font_fallbacks: Vec<String>,
    pixel_font_alias_fallbacks: HashMap<String, Vec<String>>,
    registered_font_aliases: HashSet<String>,
}

impl TextEngine {
    pub fn new() -> Self {
        Self {
            font_cx: FontContext::new(),
            layout_cx: LayoutContext::new(),
            scale_ctx: ScaleContext::new(),
            glyphs: HashMap::new(),
            layout_cache: HashMap::new(),
            measure_cache: HashMap::new(),
            wrap_height_cache: HashMap::new(),
            cache_tick: 1,
            atlas_gen: 0,
            cursor_x: 2,
            cursor_y: 2,
            row_height: 0,
            pending_uploads: Vec::new(),
            zh_cn_locale: Language::parse("zh-Hans-CN").ok(),
            locale_tag: "zh-Hans-CN".into(),
            pixel_font_fallbacks: Vec::new(),
            pixel_font_alias_fallbacks: HashMap::new(),
            registered_font_aliases: HashSet::new(),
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
            self.layout_cache.clear();
            self.measure_cache.clear();
            self.wrap_height_cache.clear();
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

    /// 从内存字节直接注册项目自定义字体（供 `AssetStore` / `.sakipak` 纯数据加载使用）。
    pub fn register_font_bytes(&mut self, css_alias: &str, data: Vec<u8>) -> bool {
        if data.is_empty() {
            return false;
        }
        let blob = Blob::new(Arc::new(data));
        // 1. 先按字体内部名称注册
        self.font_cx.collection.register_fonts(blob.clone(), None);
        // 2. 同时按 CSS 别名注册，确保 CSS font-family 精确命中
        let clean_alias = css_alias.trim().trim_matches('"').trim_matches('\'');
        if !clean_alias.is_empty() {
            let ov = FontInfoOverride {
                family_name: Some(clean_alias),
                ..Default::default()
            };
            self.font_cx.collection.register_fonts(blob, Some(ov));
        }
        self.glyphs.clear();
        self.layout_cache.clear();
        self.measure_cache.clear();
        self.wrap_height_cache.clear();
        self.atlas_gen = self.atlas_gen.wrapping_add(1);
        true
    }

    /// 注册项目自定义字体（同时按原始家族名与 CSS 别名注册，支持如 `"FeiHua Song Ti"` / `"Happy Times at the IKOB"`）。
    pub fn register_font_file(&mut self, css_alias: &str, path: &Path) -> bool {
        let Ok(data) = fs::read(path) else {
            return false;
        };
        self.register_font_bytes(css_alias, data)
    }

    pub fn take_uploads(&mut self) -> Vec<AtlasUpload> {
        std::mem::take(&mut self.pending_uploads)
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
        if text.is_empty() {
            return 0.0;
        }
        let scale_x = pixel_scale[0].max(0.5);
        let scale_y = pixel_scale[1].max(0.5);
        let dpr = ((scale_x + scale_y) * 0.5).clamp(1.0, 4.0);
        let clamp_q = quantize_rich_size_clamp(opts.parse_rich, opts.rich_size_clamp);
        let mkey = MeasureCacheKey {
            text: text.to_string(),
            font_family: font_family.to_string(),
            font_size_tenths: (font_size.clamp(4.0, 256.0) * 10.0).round() as u16,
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

        let mut builder = self
            .layout_cx
            .ranged_builder(&mut self.font_cx, eff_text, dpr, true);
        builder.push_default(StyleProperty::FontFamily(FontFamily::Source(
            std::borrow::Cow::Borrowed(&normalized_stack),
        )));
        builder.push_default(StyleProperty::FontSize(font_size));
        builder.push_default(StyleProperty::FontWeight(FontWeight::new(400.0)));
        builder.push_default(StyleProperty::LineHeight(LineHeight::Absolute(font_size * 1.4)));
        if let Some(loc) = eff_locale {
            builder.push_default(StyleProperty::Locale(Some(loc)));
        }
        builder.push_default(StyleProperty::Brush([255, 255, 255, 255]));
        if let Some((_, ref ranges)) = rich_parsed {
            for (range, mult) in ranges {
                builder.push(StyleProperty::FontSize(font_size * *mult), range.clone());
            }
        }

        let mut layout: Layout<[u8; 4]> = builder.build(eff_text);
        layout.break_all_lines(None);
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

        let mut builder = self
            .layout_cx
            .ranged_builder(&mut self.font_cx, eff_text, dpr, true);
        builder.push_default(StyleProperty::FontFamily(FontFamily::Source(
            std::borrow::Cow::Borrowed(&normalized_stack),
        )));
        builder.push_default(StyleProperty::FontSize(font_size));
        builder.push_default(StyleProperty::FontWeight(FontWeight::new(
            font_weight.clamp(100, 900) as f32,
        )));
        builder.push_default(StyleProperty::LineHeight(LineHeight::Absolute(eff_line_h)));
        if letter_spacing.abs() > 0.01 {
            builder.push_default(StyleProperty::LetterSpacing(letter_spacing));
        }
        if let Some(loc) = self.zh_cn_locale {
            builder.push_default(StyleProperty::Locale(Some(loc)));
        }
        builder.push_default(StyleProperty::Brush([255, 255, 255, 255]));
        if let Some((_, ref ranges)) = rich_parsed {
            for (range, mult) in ranges {
                builder.push(StyleProperty::FontSize(font_size * *mult), range.clone());
            }
        }

        let mut layout: Layout<[u8; 4]> = builder.build(eff_text);
        layout.break_all_lines(Some(max_width * scale_x));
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

    fn alloc_atlas_rect(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        if w == 0 || h == 0 || w + 4 >= ATLAS_SIZE || h + 4 >= ATLAS_SIZE {
            return None;
        }
        // 货架式分配图集（留 2px 保护边）
        if self.cursor_x + w + 2 >= ATLAS_SIZE {
            self.cursor_x = 2;
            self.cursor_y += self.row_height + 2;
            self.row_height = 0;
        }
        if self.cursor_y + h + 2 >= ATLAS_SIZE {
            self.cursor_x = 2;
            self.cursor_y = 2;
            self.row_height = 0;
            self.glyphs.clear();
            self.layout_cache.clear();
            self.atlas_gen = self.atlas_gen.wrapping_add(1);
        }
        let ax = self.cursor_x;
        let ay = self.cursor_y;
        self.cursor_x += w + 2;
        self.row_height = self.row_height.max(h);
        Some((ax, ay))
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
        let blur_sigma_half_px = quantize_blur_sigma_half_px(blur_sigma_phys);
        let mut chash = 0xcbf2_9ce4_8422_2325u64;
        for &c in norm_coords {
            chash ^= (c as u16) as u64;
            chash = chash.wrapping_mul(0x0100_0000_01b3);
        }
        let key = GlyphCacheKey {
            font_id: font_data.data.id(),
            font_index: font_data.index,
            glyph_id,
            size_tenths,
            coords_hash: chash,
            blur_sigma_half_px,
        };
        if let Some(&g) = self.glyphs.get(&key) {
            return Some(g);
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
            };
            self.glyphs.insert(key, empty);
            return Some(empty);
        }

        let inv = 1.0 / ATLAS_SIZE as f32;

        if blur_sigma_half_px == 0 {
            let (ax, ay) = self.alloc_atlas_rect(gw, gh)?;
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
            };
            self.glyphs.insert(key, cached);
            return Some(cached);
        }

        // 真二维可分离高斯模糊阴影字形：提取 Alpha 掩码 -> 精确 1D 水平 + 1D 垂直高斯卷积 -> 带 1px 全透明白边打包入图集
        let pixel_count = (gw * gh) as usize;
        let mut alpha_mask = Vec::with_capacity(pixel_count);
        match img.content {
            swash::scale::image::Content::Mask => {
                alpha_mask.extend_from_slice(&img.data[..pixel_count.min(img.data.len())]);
                alpha_mask.resize(pixel_count, 0);
            }
            swash::scale::image::Content::Color => {
                for px in img.data.chunks_exact(4) {
                    alpha_mask.push(px[3]);
                }
                alpha_mask.resize(pixel_count, 0);
            }
            swash::scale::image::Content::SubpixelMask => {
                for px in img.data.chunks_exact(4) {
                    let avg = ((px[0] as u16 + px[1] as u16 + px[2] as u16) / 3) as u8;
                    alpha_mask.push(avg);
                }
                alpha_mask.resize(pixel_count, 0);
            }
        }

        let eff_sigma = blur_sigma_half_px as f32 * 0.5;
        let (blurred, out_w, out_h, pad_phys, ds) =
            gaussian_blur_alpha_mask(&alpha_mask, gw as usize, gh as usize, eff_sigma);

        // 上传带 1px 透明白保护边，杜绝双线性采样器在图集重置后采到邻字或陈旧纹素
        let upload_w = out_w as u32 + 2;
        let upload_h = out_h as u32 + 2;
        let (ax, ay) = self.alloc_atlas_rect(upload_w, upload_h)?;
        let mut rgba = vec![255u8; (upload_w * upload_h * 4) as usize];
        // 将全部像素 Alpha 清零，再写入内部模糊 Alpha 矩阵
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 0;
        }
        let stride = upload_w as usize * 4;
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
        typewriter_char_blur: Option<(usize, f32)>,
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
        typewriter_char_blur: Option<(usize, f32)>,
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
        typewriter_char_blur: Option<(usize, f32)>,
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
        typewriter_char_blur: Option<(usize, f32)>,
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

            let mut builder = self
                .layout_cx
                .ranged_builder(&mut self.font_cx, eff_text, dpr, true);
            builder.push_default(StyleProperty::FontFamily(FontFamily::Source(
                std::borrow::Cow::Borrowed(&normalized_stack),
            )));
            builder.push_default(StyleProperty::FontSize(font_size));
            builder.push_default(StyleProperty::FontWeight(FontWeight::new(
                font_weight.clamp(100, 900) as f32,
            )));
            builder.push_default(StyleProperty::LineHeight(LineHeight::Absolute(eff_line_h)));
            if letter_spacing.abs() > 0.01 {
                builder.push_default(StyleProperty::LetterSpacing(letter_spacing));
            }
            if let Some(loc) = eff_locale {
                builder.push_default(StyleProperty::Locale(Some(loc)));
            }
            builder.push_default(StyleProperty::Brush([255, 255, 255, 255]));
            if let Some((_, ref ranges)) = rich_parsed {
                for (range, mult) in ranges {
                    builder.push(StyleProperty::FontSize(font_size * *mult), range.clone());
                }
            }

            let mut layout: Layout<[u8; 4]> = builder.build(eff_text);
            let max_advance = if forbid_wrap {
                None
            } else {
                Some(inner_w_phys)
            };
            layout.break_all_lines(max_advance);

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
            let mut pending: Vec<PendingGlyph> = Vec::with_capacity(text.chars().count());
            let mut char_counter = 0usize;
            let mut caret_rel = [rel_base_x_phys, rel_base_y_phys, eff_line_h * scale_y];

            for line in layout.lines() {
                let m = line.metrics();
                let line_top = rel_base_y_phys + (m.baseline - m.ascent);
                let line_h = (m.ascent + m.descent).max(font_size * scale_y);
                let mut line_end_x = rel_base_x_phys;
                let mut has_line_glyph = false;
                for item in line.items() {
                    if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                        let run = glyph_run.run();
                        let font = run.font().clone();
                        let run_size = run.font_size();
                        let coords: Vec<i16> = run.normalized_coords().to_vec();
                        for g in glyph_run.positioned_glyphs() {
                            line_end_x = line_end_x.max(rel_base_x_phys + g.x + g.advance);
                            has_line_glyph = true;
                            pending.push(PendingGlyph {
                                font: font.clone(),
                                glyph_id: g.id as u16,
                                font_size: run_size,
                                norm_coords: coords.clone(),
                                rel_x_phys: rel_base_x_phys + g.x,
                                rel_y_phys: rel_base_y_phys + g.y,
                                char_index: char_counter,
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
            if let Some((vis_count, _time)) = typewriter_char_blur {
                if vis_count > 0 && pg.char_index + 6 >= vis_count {
                    let dist = vis_count.saturating_sub(pg.char_index) as f32;
                    let t = (dist / 6.0).clamp(0.0, 1.0);
                    let ease = 1.0 - (1.0 - t).powi(3);
                    char_alpha *= 0.15 + 0.85 * ease;
                    char_blur = (1.0 - ease) * 3.2;
                    char_bloom_t = 1.0 - ease;
                    gy_phys += (1.0 - ease) * 4.5 * scale_y;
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

    /// 批量注册项目配置声明的自定义字体（支持 `AssetStore` 与磁盘 `asset_roots` 双路径查找）。
    ///
    /// 按配置顺序逐条加载 `font.path` 字节并注册到 `aliases`；若声明了 `fallback_for`，
    /// 当目标主族名未成功注册时自动顶替注册，并始终记录主族名到当前别名的回退链。
    pub fn register_project_fonts(
        &mut self,
        asset_roots: &[PathBuf],
        asset_store: Option<&Arc<dyn AssetStore>>,
        fonts: &[saki_assets::FontAssetConfig],
    ) -> usize {
        let mut loaded_count = 0usize;
        let mut registered_paths: HashSet<String> = HashSet::new();

        let read_font = |raw_path: &str| -> Option<Vec<u8>> {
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
                    if let Ok(bytes) = store.read_bytes(cand) {
                        if !bytes.is_empty() {
                            return Some(bytes);
                        }
                    }
                }
            }
            for root in asset_roots {
                for cand in &candidates {
                    let full = root.join(cand);
                    if full.is_file() {
                        if let Ok(bytes) = fs::read(&full) {
                            if !bytes.is_empty() {
                                return Some(bytes);
                            }
                        }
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
            let Some(bytes) = read_font(&path_key) else {
                continue;
            };

            let mut file_loaded = false;
            let mut clean_aliases: Vec<String> = Vec::new();
            for alias in &font.aliases {
                let a = alias.trim().trim_matches('"').trim_matches('\'');
                if a.is_empty() {
                    continue;
                }
                if self.register_font_bytes(a, bytes.clone()) {
                    file_loaded = true;
                    self.registered_font_aliases.insert(a.to_ascii_lowercase());
                }
                if !clean_aliases.iter().any(|x| x.eq_ignore_ascii_case(a)) {
                    clean_aliases.push(a.to_string());
                }
            }
            if clean_aliases.is_empty() {
                let stem = Path::new(&path_key)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if self.register_font_bytes(stem, bytes.clone()) {
                    file_loaded = true;
                    if !stem.is_empty() {
                        self.registered_font_aliases.insert(stem.to_ascii_lowercase());
                        clean_aliases.push(stem.to_string());
                    }
                }
            }

            if file_loaded {
                loaded_count += 1;
            }

            for target in &font.fallback_for {
                let t = target.trim().trim_matches('"').trim_matches('\'');
                if t.is_empty() {
                    continue;
                }
                let t_low = t.to_ascii_lowercase();
                if !self.registered_font_aliases.contains(&t_low)
                    && self.register_font_bytes(t, bytes.clone())
                {
                    self.registered_font_aliases.insert(t_low.clone());
                }
                let entry = self
                    .pixel_font_alias_fallbacks
                    .entry(t_low)
                    .or_default();
                for alias in &clean_aliases {
                    if !entry.iter().any(|x| x.eq_ignore_ascii_case(alias)) {
                        entry.push(alias.clone());
                    }
                }
            }
        }
        loaded_count
    }

    /// 内部像素文本排版（仅执行 `parley` 折行与定位，不光栅化），供锐利前景与真二维高斯阴影复用。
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
    ) -> (Vec<PendingPixelGlyph>, PixelTextMetrics, f32, f32, f32, f32, f32) {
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
                Vec::new(),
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
        let normalized_stack = build_pixel_font_stack(
            font_stack,
            &self.pixel_font_fallbacks,
            &self.pixel_font_alias_fallbacks,
        );
        let eff_locale = self.resolve_effective_locale(locale_override);

        let mut builder = self
            .layout_cx
            .ranged_builder(&mut self.font_cx, text, dpr, true);
        builder.push_default(StyleProperty::FontFamily(FontFamily::Source(
            std::borrow::Cow::Borrowed(&normalized_stack),
        )));
        builder.push_default(StyleProperty::FontSize(font_size));
        builder.push_default(StyleProperty::FontWeight(FontWeight::new(
            font_weight.clamp(100, 900) as f32,
        )));
        builder.push_default(StyleProperty::LineHeight(LineHeight::Absolute(eff_line_h)));
        if letter_spacing.abs() > 0.001 {
            builder.push_default(StyleProperty::LetterSpacing(letter_spacing));
        }
        if let Some(loc) = eff_locale {
            builder.push_default(StyleProperty::Locale(Some(loc)));
        }
        builder.push_default(StyleProperty::Brush([255, 255, 255, 255]));

        let mut layout: Layout<[u8; 4]> = builder.build(text);
        let max_advance = if no_wrap { None } else { Some(inner_w_phys) };
        layout.break_all_lines(max_advance);

        let alignment = match align_code {
            1 => Alignment::Center,
            2 => Alignment::End,
            _ => Alignment::Start,
        };
        if !no_wrap {
            layout.align(alignment, AlignmentOptions::default());
        }

        let line_count = layout.lines().count();
        let max_line_width = layout.width() / dpr;
        let total_height = line_count as f32 * eff_line_h;

        let rel_base_x_phys = if no_wrap {
            match align_code {
                1 => (inner_w_phys - layout.width()) * 0.5,
                2 => inner_w_phys - layout.width(),
                _ => 0.0,
            }
        } else {
            0.0
        };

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

        let mut pending: Vec<PendingPixelGlyph> = Vec::with_capacity(text.chars().count());
        let mut last_caret_phys: Option<[f32; 3]> = None;

        for line in layout.lines() {
            let m = line.metrics();
            let line_top = rel_base_y_phys + (m.baseline - m.ascent);
            let line_h = (m.ascent + m.descent).max(font_size * scale_y);
            let mut line_end_x = rel_base_x_phys;
            let mut has_glyph = false;
            for item in line.items() {
                if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                    let run = glyph_run.run();
                    let font = run.font().clone();
                    let run_size = run.font_size();
                    let coords: Vec<i16> = run.normalized_coords().to_vec();
                    for g in glyph_run.positioned_glyphs() {
                        line_end_x = line_end_x.max(rel_base_x_phys + g.x + g.advance);
                        has_glyph = true;
                        pending.push(PendingPixelGlyph {
                            font: font.clone(),
                            glyph_id: g.id as u16,
                            font_size: run_size,
                            norm_coords: coords.clone(),
                            rel_x_phys: rel_base_x_phys + g.x,
                            rel_y_phys: rel_base_y_phys + g.y,
                        });
                    }
                }
            }
            if has_glyph {
                last_caret_phys = Some([line_end_x, line_top, line_h]);
            }
        }

        let last_caret = last_caret_phys.map(|c| {
            [
                (inner_x_phys + c[0]) / scale_x,
                (inner_y_phys + c[1]) / scale_y,
                c[2] / scale_y,
            ]
        });

        (
            pending,
            PixelTextMetrics {
                total_height,
                max_line_width,
                line_count,
                last_caret,
            },
            inner_x_phys,
            inner_y_phys,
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
        let (pending, metrics, inner_x_phys, inner_y_phys, scale_x, scale_y, dpr) = self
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
        if pending.is_empty() {
            return (Vec::new(), metrics);
        }

        let is_blurred = blur_radius > 0.01;
        let sigma_phys = if is_blurred {
            skia_blur_radius_to_sigma(blur_radius) * dpr
        } else {
            0.0
        };
        let quad_blur = if is_blurred { PREBLURRED_GLYPH_BLUR } else { 0.0 };

        let mut quads: Vec<GlyphQuad> = Vec::with_capacity(pending.len());
        for _attempt in 0..2 {
            let gen_before = self.atlas_gen;
            quads.clear();
            for pg in &pending {
                let Some(cg) = self.rasterize_glyph_with_blur(
                    &pg.font,
                    pg.glyph_id,
                    pg.font_size,
                    &pg.norm_coords,
                    sigma_phys,
                ) else {
                    continue;
                };
                if cg.width_phys <= 0.0 || cg.height_phys <= 0.0 {
                    continue;
                }
                let gx_phys = (inner_x_phys + pg.rel_x_phys).round() + cg.left_phys;
                let gy_phys = (inner_y_phys + pg.rel_y_phys).round() - cg.top_phys;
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
        let (pending, metrics, inner_x_phys, inner_y_phys, scale_x, scale_y, dpr) = self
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
        if pending.is_empty() {
            return (Vec::new(), Vec::new(), metrics);
        }

        let mut shadow_runs: Vec<Vec<GlyphQuad>> = Vec::with_capacity(shadows.len());
        let mut fg_quads: Vec<GlyphQuad> = Vec::with_capacity(pending.len());

        for _attempt in 0..2 {
            let gen_before = self.atlas_gen;
            shadow_runs.clear();
            fg_quads.clear();

            for &sh in shadows {
                if sh.color[3] <= 0.005 {
                    continue;
                }
                if sh.blur > 0.01 {
                    let sigma_phys = skia_blur_radius_to_sigma(sh.blur) * dpr;
                    let mut run = Vec::with_capacity(pending.len());
                    for pg in &pending {
                        let Some(cg) = self.rasterize_glyph_with_blur(
                            &pg.font,
                            pg.glyph_id,
                            pg.font_size,
                            &pg.norm_coords,
                            sigma_phys,
                        ) else {
                            continue;
                        };
                        if cg.width_phys <= 0.0 || cg.height_phys <= 0.0 {
                            continue;
                        }
                        let gx_phys = (inner_x_phys + pg.rel_x_phys).round() + cg.left_phys;
                        let gy_phys = (inner_y_phys + pg.rel_y_phys).round() - cg.top_phys;
                        run.push(GlyphQuad {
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
                    if !run.is_empty() {
                        shadow_runs.push(run);
                    }
                } else if sh.spread > 0.01 {
                    let d = sh.spread;
                    let mut run = Vec::with_capacity(pending.len() * 4);
                    let dirs = [(-d, 0.0), (d, 0.0), (0.0, -d), (0.0, d)];
                    for &(ox, oy) in &dirs {
                        for pg in &pending {
                            let Some(cg) = self.rasterize_glyph_with_blur(
                                &pg.font,
                                pg.glyph_id,
                                pg.font_size,
                                &pg.norm_coords,
                                0.0,
                            ) else {
                                continue;
                            };
                            if cg.width_phys <= 0.0 || cg.height_phys <= 0.0 {
                                continue;
                            }
                            let gx_phys = (inner_x_phys + pg.rel_x_phys).round() + cg.left_phys;
                            let gy_phys = (inner_y_phys + pg.rel_y_phys).round() - cg.top_phys;
                            run.push(GlyphQuad {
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
                    if !run.is_empty() {
                        shadow_runs.push(run);
                    }
                } else {
                    let mut run = Vec::with_capacity(pending.len());
                    for pg in &pending {
                        let Some(cg) = self.rasterize_glyph_with_blur(
                            &pg.font,
                            pg.glyph_id,
                            pg.font_size,
                            &pg.norm_coords,
                            0.0,
                        ) else {
                            continue;
                        };
                        if cg.width_phys <= 0.0 || cg.height_phys <= 0.0 {
                            continue;
                        }
                        let gx_phys = (inner_x_phys + pg.rel_x_phys).round() + cg.left_phys;
                        let gy_phys = (inner_y_phys + pg.rel_y_phys).round() - cg.top_phys;
                        run.push(GlyphQuad {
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
                    if !run.is_empty() {
                        shadow_runs.push(run);
                    }
                }
            }

            for pg in &pending {
                let Some(cg) = self.rasterize_glyph_with_blur(
                    &pg.font,
                    pg.glyph_id,
                    pg.font_size,
                    &pg.norm_coords,
                    0.0,
                ) else {
                    continue;
                };
                if cg.width_phys <= 0.0 || cg.height_phys <= 0.0 {
                    continue;
                }
                let gx_phys = (inner_x_phys + pg.rel_x_phys).round() + cg.left_phys;
                let gy_phys = (inner_y_phys + pg.rel_y_phys).round() - cg.top_phys;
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

    /// 轻量测量像素文本在给定宽度下折行后的行数、最大行宽与总高度（不光栅化字形）。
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
        let normalized_stack = build_pixel_font_stack(
            font_stack,
            &self.pixel_font_fallbacks,
            &self.pixel_font_alias_fallbacks,
        );
        let eff_locale = self.resolve_effective_locale(locale_override);

        let mut builder = self
            .layout_cx
            .ranged_builder(&mut self.font_cx, text, dpr, true);
        builder.push_default(StyleProperty::FontFamily(FontFamily::Source(
            std::borrow::Cow::Borrowed(&normalized_stack),
        )));
        builder.push_default(StyleProperty::FontSize(font_size));
        builder.push_default(StyleProperty::FontWeight(FontWeight::new(
            font_weight.clamp(100, 900) as f32,
        )));
        builder.push_default(StyleProperty::LineHeight(LineHeight::Absolute(eff_line_h)));
        if letter_spacing.abs() > 0.001 {
            builder.push_default(StyleProperty::LetterSpacing(letter_spacing));
        }
        if let Some(loc) = eff_locale {
            builder.push_default(StyleProperty::Locale(Some(loc)));
        }
        builder.push_default(StyleProperty::Brush([255, 255, 255, 255]));

        let mut layout: Layout<[u8; 4]> = builder.build(text);
        let max_adv = if max_width.is_finite() && max_width > 4.0 {
            Some(max_width * scale_x)
        } else {
            None
        };
        layout.break_all_lines(max_adv);
        let line_count = layout.lines().count().max(1);
        PixelTextMetrics {
            total_height: line_count as f32 * eff_line_h,
            max_line_width: layout.width() / dpr,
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
}
