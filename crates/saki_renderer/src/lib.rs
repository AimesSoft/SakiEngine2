//! 统一纯安全 `wgpu 29.0.3` 渲染器：
//! - 单后端实例化 + 串行回退（Metal / Vulkan / DX12 / OpenGL / Auto）
//! - Pass 1：场景层（LayeredImage Normal+Multiply / ATL / 转场 / 视差 / liberika NV12 视频）
//! - Pass 2：Kawase 背景模糊金字塔（供 Fluent 亚克力与毛玻璃面板实时采样）
//! - Pass 3：6 大 UI 绘制原语（Quad/Slice9、StateBlend、MaskedBackdrop、GlyphRun+char-blur、Particles、Clip）

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(not(target_arch = "wasm32"))]
use std::io::Cursor;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Condvar, Mutex};
use std::sync::{Arc, mpsc};
#[cfg(not(target_arch = "wasm32"))]
use std::thread;
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use anyhow::Result;
#[cfg(not(target_arch = "wasm32"))]
use anyhow::{Context, anyhow};
use bytemuck::{Pod, Zeroable};
use saki_assets::{
    AnimatedRgbaFrames, AssetStore, StreamingAnimationDecoder, decode_rgba8, decode_rgba8_max_dim,
    premultiply_rgba_in_place,
};
use saki_scene::{
    BlendMode, CinematicPresetParams, LayerSource, MatrixColor, ResolvedLayer, SceneObject,
    SceneState, TransitionFrameEffects, VIRTUAL_HEIGHT, VIRTUAL_WIDTH, combine_matrixcolor,
    layers_have_cg, layers_have_pip_stage_background,
};

/// 场景转场渲染作用域：
/// - `Dissolve` 在画中画普通背景互切（不含 CG）时走 `StageBackgroundOnly`；
/// - `Dissolve` 含 CG、纯色/PiP 互切或非画中画模式走 `FullContentDissolve`；
/// - `Pixel` 走 `FullContentComposite`（Pass 3 末覆盖场景与 UI 的全内容区像素化，不含 Pass 5 顶栏）；
/// - 其余所有转场（`Fade`、`Flash`、`Blink`、`Wipe`、`Squint`、`BodyJolt` 等）走 `FullContentOverlay`（Pass 3 末覆盖场景与 UI 的全内容区遮罩，不含 Pass 5 顶栏）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionScope {
    None,
    StageBackgroundOnly,
    FullContentDissolve,
    FullContentOverlay,
    FullContentComposite,
}

/// 根据转场类型、当前是否启用画中画舞台、新旧场景是否含 CG 与旧/新场景是否为普通 PiP 背景，
/// 精确判定转场渲染作用域（纯函数，可直接单测）。
pub fn classify_transition_scope(
    kind: Option<&saki_scene::TransitionKind>,
    stage_viewport_active: bool,
    has_cg: bool,
    from_is_pip: bool,
    cur_is_pip: bool,
) -> TransitionScope {
    let Some(kind) = kind else {
        return TransitionScope::None;
    };
    match kind {
        saki_scene::TransitionKind::Dissolve { .. } => {
            if stage_viewport_active && !has_cg && from_is_pip && cur_is_pip {
                TransitionScope::StageBackgroundOnly
            } else {
                TransitionScope::FullContentDissolve
            }
        }
        saki_scene::TransitionKind::Pixel { .. } => TransitionScope::FullContentComposite,
        saki_scene::TransitionKind::Fade { .. }
        | saki_scene::TransitionKind::Flash { .. }
        | saki_scene::TransitionKind::Blink { .. }
        | saki_scene::TransitionKind::Wipe { .. }
        | saki_scene::TransitionKind::Squint { .. }
        | saki_scene::TransitionKind::BodyJolt { .. }
        | saki_scene::TransitionKind::Vpunch
        | saki_scene::TransitionKind::Hpunch
        | saki_scene::TransitionKind::DialogueShake { .. }
        | saki_scene::TransitionKind::CgNodWalk { .. } => TransitionScope::FullContentOverlay,
    }
}

/// 依据 `SceneState` 当前主图层、转场旧快照与 `stage_viewport` 激活状态计算本帧转场作用域。
pub fn resolve_scene_transition_scope(
    sc: &SceneState,
    stage_viewport_active: bool,
) -> TransitionScope {
    let Some(tr) = sc.active_transition.as_ref() else {
        return TransitionScope::None;
    };
    let from_objs = tr
        .from_layers
        .as_ref()
        .and_then(|m| m.get("master"))
        .map(Vec::as_slice);
    let cur_objs = sc.layers.get("master").map(Vec::as_slice);
    let has_cg = from_objs.is_some_and(layers_have_cg) || cur_objs.is_some_and(layers_have_cg);
    let from_is_pip = from_objs.is_some_and(layers_have_pip_stage_background);
    let cur_is_pip = cur_objs.is_some_and(layers_have_pip_stage_background);
    classify_transition_scope(
        Some(&tr.kind),
        stage_viewport_active,
        has_cg,
        from_is_pip,
        cur_is_pip,
    )
}

#[derive(Debug, Clone)]
struct StageLayout {
    viewport: [f32; 4],
    backdrop_texture: Option<TextureKey>,
    border_color: Option<[f32; 4]>,
    border_width: f32,
}
use saki_video::{VideoColorInfo, VideoColorMatrix, VideoColorTransfer, VideoFrameData};
#[cfg(not(target_arch = "wasm32"))]
use saki_vm::GraphicsBackendChoice;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TextureKey {
    Asset(String),
    /// 面向工作台素材浏览器等的降采样缩略图键（按 `max_dim` 限制长边，显存占用降低 50-100x）。
    AssetThumb { path: String, max_dim: u32 },
    FilePath(String),
    GlyphAtlas,
    Named(String),
}

impl TextureKey {
    /// 构造规范化后的逻辑资产纹理键（统一 `/`、剥离前导 `./` 与 `/`、折叠连续 `/`），
    /// 避免同一资产以不同拼写形式重复解码并占用多份 GPU 显存。
    pub fn asset(rel_path: &str) -> Self {
        Self::Asset(saki_assets::normalize_logical_asset_path(rel_path))
    }

    /// 规范化键中的逻辑资产路径（`Asset` 与非绝对路径 `AssetThumb`）。
    pub fn normalized(self) -> Self {
        match self {
            Self::Asset(p) => Self::Asset(saki_assets::normalize_logical_asset_path(&p)),
            Self::AssetThumb { path, max_dim } => {
                let clamped = max_dim.clamp(32, 1024);
                if std::path::Path::new(&path).is_absolute() {
                    Self::AssetThumb {
                        path,
                        max_dim: clamped,
                    }
                } else {
                    Self::AssetThumb {
                        path: saki_assets::normalize_logical_asset_path(&path),
                        max_dim: clamped,
                    }
                }
            }
            other => other,
        }
    }
}

#[inline]
fn needs_logical_path_normalization(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if bytes[0].is_ascii_whitespace()
        || bytes[bytes.len() - 1].is_ascii_whitespace()
        || bytes[0] == b'/'
        || bytes[bytes.len() - 1] == b'/'
        || s.starts_with("./")
        || s == "."
    {
        return true;
    }
    s.contains('\\') || s.contains("//") || s.contains("/./") || s.ends_with("/.")
}

fn canonical_texture_key<'a>(key: &'a TextureKey) -> std::borrow::Cow<'a, TextureKey> {
    match key {
        TextureKey::Asset(p) if needs_logical_path_normalization(p) => {
            std::borrow::Cow::Owned(TextureKey::asset(p))
        }
        TextureKey::AssetThumb { path, max_dim }
            if !std::path::Path::new(path).is_absolute()
                && (needs_logical_path_normalization(path)
                    || *max_dim != (*max_dim).clamp(32, 1024)) =>
        {
            std::borrow::Cow::Owned(asset_thumbnail_key(path, *max_dim))
        }
        _ => std::borrow::Cow::Borrowed(key),
    }
}

/// 构造本地磁盘图片缩略图缓存键（与 `request_file_thumbnail_async` / `ensure_file_thumbnail` 一致）。
pub fn file_thumbnail_key(path: &str, max_dim: u32) -> TextureKey {
    TextureKey::AssetThumb {
        path: path.to_string(),
        max_dim: max_dim.clamp(32, 1024),
    }
}

/// 构造游戏逻辑资产缩略图缓存键（与 `request_asset_thumbnail_async` / `prefetch_asset_thumbnails` 一致）。
pub fn asset_thumbnail_key(rel_path: &str, max_dim: u32) -> TextureKey {
    TextureKey::AssetThumb {
        path: saki_assets::normalize_logical_asset_path(rel_path),
        max_dim: max_dim.clamp(32, 1024),
    }
}

/// 标记已由 CPU 在字形图集中完成精确二维可分离高斯模糊的阴影字形。
///
/// 渲染器收到 `blur <= -0.5` 时：
/// - 选用 `linear_sampler` 平滑采样（支持大半径降采样字形的无阶梯双线性放大与动画缩放）；
/// - 着色器跳过 9-tap 伪模糊与前景白字 `pow(cov, 0.78)` 提亮，直接按线性高斯 Alpha 混合，
///   与 Skia `SkMaskFilter::MakeBlur` 1:1 数学等价。
pub const PREBLURRED_GLYPH_BLUR: f32 = -1.0;

#[derive(Debug, Clone)]
pub struct GlyphQuad {
    pub rect: [f32; 4],
    pub uv: [f32; 4],
    pub color: [f32; 4],
    pub blur: f32,
}

#[derive(Debug, Clone)]
pub struct ParticleInstance {
    pub x: f32,
    pub y: f32,
    pub size: f32,
    pub color: [f32; 4],
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiCompositeLayer {
    pub texture: TextureKey,
    pub is_multiply: bool,
    pub y_offset: f32,
}

/// 允许 `set_clear_color` 同时接受 `wgpu::Color`（向后兼容）与 `[f32; 4]`（RGBA 0..1）。
pub trait IntoClearColor {
    fn into_wgpu_color(self) -> wgpu::Color;
}

impl IntoClearColor for wgpu::Color {
    fn into_wgpu_color(self) -> wgpu::Color {
        self
    }
}

impl IntoClearColor for [f32; 4] {
    fn into_wgpu_color(self) -> wgpu::Color {
        wgpu::Color {
            r: self[0] as f64,
            g: self[1] as f64,
            b: self[2] as f64,
            a: self[3] as f64,
        }
    }
}

/// 全局最顶层 CRT 扫描线后处理配置（动态 Packed-Alpha-Right 视频层 + 静态扫描线纹理层）。
#[derive(Debug, Clone, PartialEq)]
pub struct CrtOverlayParams {
    pub enabled: bool,
    pub dynamic_opacity: f32,
    pub static_opacity: f32,
    pub static_texture: Option<TextureKey>,
}

impl Default for CrtOverlayParams {
    fn default() -> Self {
        Self {
            enabled: false,
            dynamic_opacity: 0.0,
            static_opacity: 0.0,
            static_texture: None,
        }
    }
}

/// `UiDrawCommand::BlurredTexture` 使用的模糊风格。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiBlurStyle {
    /// 可分离多遍高斯模糊（离屏 960×540 两轮 H+V 乒乓模糊，平滑柔焦且无环状伪影）。
    #[default]
    Gaussian,
    /// 单 Pass 17 点径向毛玻璃采样（保留多环质感）。
    FrostedGlass,
}

/// 6 大 UI 渲染原语（由 `saki_ui_native` 产出，`saki_renderer` 直接绘制）。
#[derive(Debug, Clone)]
pub enum UiDrawCommand {
    Quad {
        rect: [f32; 4],
        uv: [f32; 4],
        color: [f32; 4],
        border_color: [f32; 4],
        border_width: f32,
        radius: f32,
        texture: Option<TextureKey>,
    },
    /// 绕矩形中心旋转 `rotation_rad` 弧度的矩形/纹理绘制命令。
    RotatedQuad {
        rect: [f32; 4],
        uv: [f32; 4],
        color: [f32; 4],
        rotation_rad: f32,
        texture: Option<TextureKey>,
    },
    Slice9 {
        rect: [f32; 4],
        insets: [f32; 4], // top, right, bottom, left (源图逻辑像素)
        color: [f32; 4],
        texture: TextureKey,
    },
    /// 纯色剪影（`BlendMode.srcATop`）+ 真二维高斯模糊外发光（自动外扩防裁边）。
    IconGlow {
        rect: [f32; 4],
        color: [f32; 4],
        sigma: f32,
        texture: TextureKey,
    },
    StateBlend {
        rect: [f32; 4],
        tex_a: TextureKey,
        tex_b: TextureKey,
        blend_t: f32,
        alpha: f32,
    },
    MaskedBackdrop {
        rect: [f32; 4],
        mask_tex: Option<TextureKey>,
        tint: [f32; 4],
        border_color: [f32; 4],
        border_width: f32,
        radius: f32,
        /// 顶部平滑羽化比例（`0.0` = 无羽化硬边；`0.0..=1.0` = 从顶部 `uv.y = 0` 到 `feather_top` 经平滑 S-curve 渐入，消除毛玻璃上缘跳变线）。
        feather_top: f32,
        /// 整体遮罩不透明度系数（`0.0..=1.0`，`1.0` 为满强度）。
        opacity: f32,
    },
    GlyphRun {
        glyphs: Vec<GlyphQuad>,
    },
    Particles {
        instances: Vec<ParticleInstance>,
    },
    RadialGlow {
        rect: [f32; 4],
        color: [f32; 4],
        power: f32,
    },
    Vignette {
        rect: [f32; 4],
        color: [f32; 4],
    },
    VerticalGradient {
        rect: [f32; 4],
        top_color: [f32; 4],
        bottom_color: [f32; 4],
    },
    BlurredTexture {
        rect: [f32; 4],
        uv: [f32; 4],
        texture: TextureKey,
        blur_uv: f32,
        brightness: f32,
        saturation: f32,
        alpha: f32,
        style: UiBlurStyle,
    },
    /// 1:1 纹素级离屏预合成多图层（用于鉴赏立绘/CG全屏预览，彻底消除接缝）。每项为 `(asset_path, is_multiply)`。
    CompositeLayers {
        rect: [f32; 4],
        uv: [f32; 4],
        layers: Vec<(String, bool)>,
        alpha: f32,
    },
    /// 多图层离屏预合成 + 单 Pass 预乘 Alpha 线性交叉淡化（消除切换瞬间的透底闪暗）。
    CompositeBlend {
        rect: [f32; 4],
        uv: [f32; 4],
        from_layers: Vec<UiCompositeLayer>,
        to_layers: Vec<UiCompositeLayer>,
        blend_t: f32,
        alpha: f32,
    },
    /// 在指定矩形内居中 contain 绘制主视频帧（用于鉴赏影片室）。
    VideoRect {
        rect: [f32; 4],
        alpha: f32,
    },
    /// 扩展矩形/纹理绘制原语：支持显式覆盖线性/最近邻采样、单次定时 GIF 帧钳位与绕中心旋转。
    StyledQuad {
        rect: [f32; 4],
        uv: [f32; 4],
        color: [f32; 4],
        border_color: [f32; 4],
        border_width: f32,
        radius: f32,
        texture: Option<TextureKey>,
        /// `Some(true)` 强制双线性采样，`Some(false)` 强制最近邻采样，`None` 跟随全局 `nearest_sampling`。
        use_linear: Option<bool>,
        /// `Some(secs)` 且 `secs >= 0.0`（含 `+0.0`）按指定经过秒数取 GIF 对应帧并钳位至末帧（单次播放）；
        /// `Some(secs)` 且符号为负（含 `-0.0`，通过 `secs.is_sign_negative()` 判定）按 `|secs|` 从 0ms 起点无限循环播放；
        /// `None` 沿用全局时间无限循环播放。
        anim_elapsed_secs: Option<f32>,
        /// 绕矩形中心顺时针旋转角（弧度），`0.0` 表示不旋转。
        rotation_rad: f32,
    },
    /// 支持色彩矩阵（`brightness` / `contrast` / `saturation`）的纹理/矩形绘制原语；
    /// 当 `brightness = 0.0, contrast = -1.0, saturation = 1.0` 时，数学上精确等价于 CSS `filter: invert(1)` 并保留原始 Alpha。
    FilteredQuad {
        rect: [f32; 4],
        uv: [f32; 4],
        color: [f32; 4],
        brightness: f32,
        contrast: f32,
        saturation: f32,
        texture: Option<TextureKey>,
    },
    /// 在指定矩形内绘制背景视频槽（`bg_video`，用于主菜单动态背景；`cover = true` 时按 top-left cover 裁切）。
    BgVideo {
        rect: [f32; 4],
        alpha: f32,
        cover: bool,
    },
    /// 在当前层级绘制故障黑底抠像视频槽（`glitch_video`，执行 `A' = clamp(R+G+B - 24/255, 0, 1)`）。
    GlitchVideo {
        rect: [f32; 4],
        opacity: f32,
    },
    PushClip([f32; 4]),
    PopClip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewportFit {
    #[default]
    Cover,
    Contain,
    Stretch,
}

impl ViewportFit {
    /// 游戏场景层（背景/CG/立绘/全屏视频）使用的投影模式：非 `Stretch` 时一律 `Cover` 等比铺满、零黑边。
    pub fn scene_fit(self) -> Self {
        match self {
            Self::Stretch => Self::Stretch,
            Self::Cover | Self::Contain => Self::Cover,
        }
    }

    /// UI 层（布局/字体 `pixel_scale`/鼠标命中反算）使用的投影模式：非 `Stretch` 时一律 `Contain` 完整可见、零拉伸零裁切。
    pub fn ui_fit(self) -> Self {
        match self {
            Self::Stretch => Self::Stretch,
            Self::Cover | Self::Contain => Self::Contain,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportTransform {
    pub scale_x: f32,
    pub scale_y: f32,
    pub off_x: f32,
    pub off_y: f32,
    pub target_w: f32,
    pub target_h: f32,
}

impl ViewportTransform {
    pub fn compute(target_w: f32, target_h: f32, fit: ViewportFit) -> Self {
        Self::compute_with_canvas(target_w, target_h, VIRTUAL_WIDTH, VIRTUAL_HEIGHT, fit)
    }

    pub fn compute_with_canvas(
        target_w: f32,
        target_h: f32,
        virtual_w: f32,
        virtual_h: f32,
        fit: ViewportFit,
    ) -> Self {
        Self::compute_with_canvas_in_rect(
            target_w,
            target_h,
            0.0,
            0.0,
            target_w,
            target_h,
            virtual_w,
            virtual_h,
            fit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compute_with_canvas_in_rect(
        target_w: f32,
        target_h: f32,
        rect_x: f32,
        rect_y: f32,
        rect_w: f32,
        rect_h: f32,
        virtual_w: f32,
        virtual_h: f32,
        fit: ViewportFit,
    ) -> Self {
        let tw = target_w.max(1.0);
        let th = target_h.max(1.0);
        let rw = rect_w.max(1.0);
        let rh = rect_h.max(1.0);
        let vw = if virtual_w.is_finite() && virtual_w > 0.0 {
            virtual_w
        } else {
            VIRTUAL_WIDTH
        };
        let vh = if virtual_h.is_finite() && virtual_h > 0.0 {
            virtual_h
        } else {
            VIRTUAL_HEIGHT
        };
        match fit {
            ViewportFit::Cover => {
                let s = (rw / vw).max(rh / vh);
                let off_x = rect_x + (rw - vw * s) * 0.5;
                let off_y = rect_y + (rh - vh * s) * 0.5;
                Self {
                    scale_x: s,
                    scale_y: s,
                    off_x,
                    off_y,
                    target_w: tw,
                    target_h: th,
                }
            }
            ViewportFit::Contain => {
                let s = (rw / vw).min(rh / vh);
                let off_x = rect_x + (rw - vw * s) * 0.5;
                let off_y = rect_y + (rh - vh * s) * 0.5;
                Self {
                    scale_x: s,
                    scale_y: s,
                    off_x,
                    off_y,
                    target_w: tw,
                    target_h: th,
                }
            }
            ViewportFit::Stretch => Self {
                scale_x: rw / vw,
                scale_y: rh / vh,
                off_x: rect_x,
                off_y: rect_y,
                target_w: tw,
                target_h: th,
            },
        }
    }

    pub fn uniform_vec4(&self) -> [f32; 4] {
        [
            self.scale_x / self.target_w,
            self.scale_y / self.target_h,
            self.off_x / self.target_w,
            self.off_y / self.target_h,
        ]
    }

    /// 叠加左上角仿射镜头变换（`screen_xy = scene_xy * zoom + pan`），
    /// 由 Pass 1 舞台全部图层统一承载缩放与平移，避免逐物体乘算导致的错位。
    pub fn with_affine_camera(self, zoom: f32, pan: [f32; 2]) -> Self {
        let z = if zoom.is_finite() && zoom > 0.0 {
            zoom
        } else {
            1.0
        };
        let px = if pan[0].is_finite() { pan[0] } else { 0.0 };
        let py = if pan[1].is_finite() { pan[1] } else { 0.0 };
        Self {
            scale_x: self.scale_x * z,
            scale_y: self.scale_y * z,
            off_x: self.off_x + px * self.scale_x,
            off_y: self.off_y + py * self.scale_y,
            target_w: self.target_w,
            target_h: self.target_h,
        }
    }

    /// 反算覆盖完整物理 RT 的虚拟坐标矩形（用于全屏 RT blit，避免 Cover 二次裁切）。
    pub fn full_target_virtual_rect(&self) -> [f32; 4] {
        [
            -self.off_x / self.scale_x,
            -self.off_y / self.scale_y,
            self.target_w / self.scale_x,
            self.target_h / self.scale_y,
        ]
    }

    pub fn physical_to_virtual(&self, px: f32, py: f32) -> (f32, f32) {
        ((px - self.off_x) / self.scale_x, (py - self.off_y) / self.scale_y)
    }

    pub fn virtual_to_physical(&self, vx: f32, vy: f32) -> (f32, f32) {
        (vx * self.scale_x + self.off_x, vy * self.scale_y + self.off_y)
    }

    pub fn virtual_rect_to_scissor(&self, rect: [f32; 4]) -> Option<[u32; 4]> {
        let tw = self.target_w.round().max(1.0) as u32;
        let th = self.target_h.round().max(1.0) as u32;
        let px0 = rect[0] * self.scale_x + self.off_x;
        let py0 = rect[1] * self.scale_y + self.off_y;
        let px1 = (rect[0] + rect[2]) * self.scale_x + self.off_x;
        let py1 = (rect[1] + rect[3]) * self.scale_y + self.off_y;

        let x0 = px0.floor().clamp(0.0, tw as f32) as u32;
        let y0 = py0.floor().clamp(0.0, th as f32) as u32;
        let x1 = px1.ceil().clamp(0.0, tw as f32) as u32;
        let y1 = py1.ceil().clamp(0.0, th as f32) as u32;

        if x0 < x1 && y0 < y1 {
            Some([x0, y0, x1 - x0, y1 - y0])
        } else {
            None
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ScreenUniform {
    transform: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct QuadUniform {
    rect: [f32; 4],
    uv_rect: [f32; 4],
    color: [f32; 4],
    border_color: [f32; 4],
    params: [f32; 4],
    color_adj: [f32; 4],
    aux: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct BlurUniform {
    texel_offset: [f32; 4],
}

#[inline]
fn video_color_params(info: VideoColorInfo) -> [f32; 4] {
    [
        if info.full_range { 1.0 } else { 0.0 },
        match info.matrix {
            VideoColorMatrix::Bt601 => 1.0,
            VideoColorMatrix::Bt709 => 0.0,
        },
        match info.transfer {
            VideoColorTransfer::Bt1886 => 1.0,
            VideoColorTransfer::Srgb => 0.0,
        },
        0.0,
    ]
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Nv12FullscreenUniform {
    uv_xform: [f32; 4],
    color_params: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CinematicUniform {
    params0: [f32; 4],
    params1: [f32; 4],
    params2: [f32; 4],
    params3: [f32; 4],
    params4: [f32; 4],
    color_params: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct VideoRectUniform {
    rect: [f32; 4],
    uv_rect: [f32; 4],
    alpha: [f32; 4],
    color_params: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct DissolveUniform {
    union_rect: [f32; 4],
    from_rect: [f32; 4],
    to_rect: [f32; 4],
    from_uv: [f32; 4],
    to_uv: [f32; 4],
    color: [f32; 4],
    color_adj: [f32; 4],
    silhouette: [f32; 4],
    aux: [f32; 4],
    flags: [f32; 4],
}

/// 判断 UV 矩形是否覆盖完整纹理 `[0, 1] × [0, 1]`（允许水平/垂直翻转）。
/// 实例化 UI 仅对整图单图开启 Sharp-Bilinear，避免图集或九宫格子矩形边界串色。
#[inline]
fn is_full_uv_rect(uv: [f32; 4]) -> bool {
    let u_min = uv[0].min(uv[2]);
    let u_max = uv[0].max(uv[2]);
    let v_min = uv[1].min(uv[3]);
    let v_max = uv[1].max(uv[3]);
    u_min.abs() <= 1e-4
        && (u_max - 1.0).abs() <= 1e-4
        && v_min.abs() <= 1e-4
        && (v_max - 1.0).abs() <= 1e-4
}

const DEFAULT_TEXTURE_BUDGET_BYTES: u64 = 48 * 1024 * 1024;
const SOFT_IDLE_TEXTURE_BUDGET_BYTES: u64 = 24 * 1024 * 1024;
const IDLE_TEXTURE_TTL_FRAMES: u64 = 240;
const COMPOSITE_CACHE_BUDGET_BYTES: u64 = 16 * 1024 * 1024;
const IDLE_RT_RECLAIM_FRAMES: u64 = 60;
const GLYPH_ATLAS_LOGICAL_SIZE: u32 = 2048;
const GLYPH_ATLAS_INIT_SIZE: u32 = 1024;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct SceneFilterUniform {
    params0: [f32; 4],
    params1: [f32; 4],
    params2: [f32; 4],
    custom_color: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GlitchVideoUniform {
    rect: [f32; 4],
    uv_xform: [f32; 4],
    params: [f32; 4],
    color_params: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CrtOverlayUniform {
    params0: [f32; 4],
    dyn_uv_xform: [f32; 4],
    stat_uv_xform: [f32; 4],
    params1: [f32; 4],
    dyn_color_params: [f32; 4],
}

fn intersect_scissor(a: [u32; 4], b: [u32; 4]) -> Option<[u32; 4]> {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = a[0].saturating_add(a[2]).min(b[0].saturating_add(b[2]));
    let y1 = a[1].saturating_add(a[3]).min(b[1].saturating_add(b[3]));
    if x0 < x1 && y0 < y1 {
        Some([x0, y0, x1 - x0, y1 - y0])
    } else {
        None
    }
}

enum VideoSlotGpu {
    Nv12(VideoGpuBuffers),
    Rgba(GpuTexture),
}

impl VideoSlotGpu {
    fn id(&self) -> u64 {
        match self {
            Self::Nv12(v) => v.id,
            Self::Rgba(t) => t.id,
        }
    }

    fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Nv12(v) => (v.width, v.height),
            Self::Rgba(t) => (t.width, t.height),
        }
    }

    fn is_rgba(&self) -> bool {
        matches!(self, Self::Rgba(_))
    }

    fn color_info(&self) -> VideoColorInfo {
        match self {
            Self::Nv12(v) => v.color_info,
            Self::Rgba(_) => VideoColorInfo::default(),
        }
    }
}

enum SceneDrawOp {
    Quad {
        bg: wgpu::BindGroup,
        dyn_off: u32,
        is_mult: bool,
    },
    Dissolve {
        bg: wgpu::BindGroup,
        dyn_off: u32,
    },
}

#[inline]
fn align_up_u64(value: u64, align: u64) -> u64 {
    let a = align.max(1);
    let rem = value % a;
    if rem == 0 {
        value
    } else {
        value.saturating_add(a - rem)
    }
}

/// 动态偏移 Uniform 环形缓冲：按设备 `min_uniform_buffer_offset_alignment`（>= 256 字节）对齐写入，
/// 每帧 `reset()` 复用同一块 GPU 缓冲，稳态帧零 `create_buffer` 分配；偶发峰值时自动倍增扩容。
struct DynamicUniformRing {
    buffer: wgpu::Buffer,
    capacity_bytes: u64,
    alignment: u64,
    write_offset: u64,
    generation: u64,
    buffer_alloc_count: u64,
}

impl DynamicUniformRing {
    fn new(device: &wgpu::Device, initial_slots: u64, label: &str) -> Self {
        let alignment = (device.limits().min_uniform_buffer_offset_alignment as u64).max(256);
        let capacity_bytes = initial_slots.max(16).saturating_mul(alignment);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: capacity_bytes,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            buffer,
            capacity_bytes,
            alignment,
            write_offset: 0,
            generation: 1,
            buffer_alloc_count: 1,
        }
    }

    fn reset(&mut self) {
        self.write_offset = 0;
    }

    fn push<T: Pod>(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        data: &T,
    ) -> (u32, u64) {
        let byte_len = std::mem::size_of::<T>() as u64;
        let stride = align_up_u64(byte_len.max(1), self.alignment);
        if self.write_offset.saturating_add(stride) > self.capacity_bytes {
            let new_cap = self
                .capacity_bytes
                .saturating_mul(2)
                .max(stride.saturating_mul(16));
            self.buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("saki_dyn_uniform_ring"),
                size: new_cap,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.capacity_bytes = new_cap;
            self.write_offset = 0;
            self.generation = self.generation.wrapping_add(1);
            self.buffer_alloc_count = self.buffer_alloc_count.saturating_add(1);
        }
        let offset = self.write_offset;
        queue.write_buffer(&self.buffer, offset, bytemuck::bytes_of(data));
        self.write_offset = self.write_offset.saturating_add(stride);
        (offset as u32, self.generation)
    }
}

/// 跨帧持久化 GPU Uniform 与纹理 `BindGroup` 缓存：
/// 将每帧临时 `create_buffer` / `create_bind_group` 风暴彻底降为稳态 0 次分配，
/// 并在纹理/RT 淘汰或重建时按唯一 `tex_id` 精确清理关联条目，绝不吊住已释放显存。
struct FrameGpuCache {
    uniform_ring: DynamicUniformRing,
    screen_bg: (u64, wgpu::BindGroup),
    /// `(primary_id, secondary_id, use_nearest)` -> `quad_inst_bgl` BindGroup
    quad_inst_bgs: HashMap<(u64, u64, u8), wgpu::BindGroup>,
    /// `(primary_id, secondary_id, use_nearest, ring_gen)` -> `quad_bgl` BindGroup
    quad_bgs: HashMap<(u64, u64, u8, u64), wgpu::BindGroup>,
    /// `(from_id, to_id, use_nearest, ring_gen)` -> `dissolve_bgl` BindGroup
    dissolve_bgs: HashMap<(u64, u64, u8, u64), wgpu::BindGroup>,
    /// `(src_id, ring_gen)` -> `blur_bgl` BindGroup
    blur_bgs: HashMap<(u64, u64), wgpu::BindGroup>,
    /// `(video_id, ring_gen)` -> `nv12_rect_bgl` BindGroup
    nv12_rect_bgs: HashMap<(u64, u64), wgpu::BindGroup>,
    /// `(video_id, ring_gen)` -> `glitch_video_bgl` BindGroup
    glitch_video_bgs: HashMap<(u64, u64), wgpu::BindGroup>,
    scene_filter_buf: wgpu::Buffer,
    scene_filter_bg: Option<((u64, u64), wgpu::BindGroup)>,
    crt_overlay_buf: wgpu::Buffer,
    crt_overlay_bg: Option<((u64, u64, u64, u64, bool), wgpu::BindGroup)>,
    cinematic_buf: wgpu::Buffer,
    cinematic_bg: Option<(u64, wgpu::BindGroup)>,
    anime_video_buf: wgpu::Buffer,
    anime_video_bg: Option<(u64, wgpu::BindGroup)>,
    ui_compose_blit_bg: Option<(u64, wgpu::BindGroup)>,
    top_bar_instance_buf: wgpu::Buffer,
    top_bar_instance_cap: usize,
    stage_chrome_instance_buf: wgpu::Buffer,
    stage_chrome_instance_cap: usize,
    bind_group_alloc_count: u64,
    extra_buffer_alloc_count: u64,
}

impl FrameGpuCache {
    fn new(device: &wgpu::Device, screen_bgl: &wgpu::BindGroupLayout) -> Self {
        let uniform_ring = DynamicUniformRing::new(device, 256, "saki_dyn_uniform_ring");
        let screen_bg = Self::make_screen_bg(device, screen_bgl, &uniform_ring.buffer);
        let make_single_uniform = |label: &str, size: usize| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: (size as u64).max(16),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let scene_filter_buf = make_single_uniform(
            "scene_filter_uniform_buf",
            std::mem::size_of::<SceneFilterUniform>(),
        );
        let crt_overlay_buf = make_single_uniform(
            "crt_overlay_uniform_buf",
            std::mem::size_of::<CrtOverlayUniform>(),
        );
        let cinematic_buf = make_single_uniform(
            "cinematic_uniform_buf",
            std::mem::size_of::<CinematicUniform>(),
        );
        let anime_video_buf = make_single_uniform(
            "anime_video_uniform_buf",
            std::mem::size_of::<CinematicUniform>(),
        );
        let top_bar_instance_cap = 256usize;
        let top_bar_instance_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("top_bar_instance_buf"),
            size: (top_bar_instance_cap * std::mem::size_of::<QuadUniform>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let stage_chrome_instance_cap = 64usize;
        let stage_chrome_instance_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("stage_chrome_instance_buf"),
            size: (stage_chrome_instance_cap * std::mem::size_of::<QuadUniform>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            screen_bg: (uniform_ring.generation, screen_bg),
            uniform_ring,
            quad_inst_bgs: HashMap::with_capacity(64),
            quad_bgs: HashMap::with_capacity(32),
            dissolve_bgs: HashMap::with_capacity(8),
            blur_bgs: HashMap::with_capacity(8),
            nv12_rect_bgs: HashMap::with_capacity(4),
            glitch_video_bgs: HashMap::with_capacity(4),
            scene_filter_buf,
            scene_filter_bg: None,
            crt_overlay_buf,
            crt_overlay_bg: None,
            cinematic_buf,
            cinematic_bg: None,
            anime_video_buf,
            anime_video_bg: None,
            ui_compose_blit_bg: None,
            top_bar_instance_buf,
            top_bar_instance_cap,
            stage_chrome_instance_buf,
            stage_chrome_instance_cap,
            bind_group_alloc_count: 1,
            extra_buffer_alloc_count: 6,
        }
    }

    fn make_screen_bg(
        device: &wgpu::Device,
        screen_bgl: &wgpu::BindGroupLayout,
        ring_buf: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("screen_dyn_bg"),
            layout: screen_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: ring_buf,
                    offset: 0,
                    size: NonZeroU64::new(std::mem::size_of::<ScreenUniform>() as u64),
                }),
            }],
        })
    }

    fn reset_frame(&mut self) {
        self.uniform_ring.reset();
        let cur_gen = self.uniform_ring.generation;
        self.quad_bgs.retain(|k, _| k.3 == cur_gen);
        self.dissolve_bgs.retain(|k, _| k.3 == cur_gen);
        self.blur_bgs.retain(|k, _| k.1 == cur_gen);
        self.nv12_rect_bgs.retain(|k, _| k.1 == cur_gen);
        self.glitch_video_bgs.retain(|k, _| k.1 == cur_gen);
    }

    fn push_screen_uniform(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        screen_bgl: &wgpu::BindGroupLayout,
        u: &ScreenUniform,
    ) -> (wgpu::BindGroup, u32) {
        let (off, gen_id) = self.uniform_ring.push(device, queue, u);
        if self.screen_bg.0 != gen_id {
            self.screen_bg = (
                gen_id,
                Self::make_screen_bg(device, screen_bgl, &self.uniform_ring.buffer),
            );
            self.bind_group_alloc_count = self.bind_group_alloc_count.saturating_add(1);
        }
        (self.screen_bg.1.clone(), off)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_quad_draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        quad_bgl: &wgpu::BindGroupLayout,
        u: &QuadUniform,
        primary_id: u64,
        primary_view: &wgpu::TextureView,
        secondary_id: u64,
        secondary_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
        use_nearest: bool,
    ) -> (wgpu::BindGroup, u32) {
        let (off, gen_id) = self.uniform_ring.push(device, queue, u);
        let key = (primary_id, secondary_id, u8::from(use_nearest), gen_id);
        let bg = if let Some(cached) = self.quad_bgs.get(&key) {
            cached.clone()
        } else {
            let created = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("quad_dyn_bg"),
                layout: quad_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &self.uniform_ring.buffer,
                            offset: 0,
                            size: NonZeroU64::new(std::mem::size_of::<QuadUniform>() as u64),
                        }),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(primary_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(secondary_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                ],
            });
            self.bind_group_alloc_count = self.bind_group_alloc_count.saturating_add(1);
            self.quad_bgs.insert(key, created.clone());
            created
        };
        (bg, off)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_dissolve_draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        dissolve_bgl: &wgpu::BindGroupLayout,
        u: &DissolveUniform,
        from_id: u64,
        from_view: &wgpu::TextureView,
        to_id: u64,
        to_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
        use_nearest: bool,
    ) -> (wgpu::BindGroup, u32) {
        let (off, gen_id) = self.uniform_ring.push(device, queue, u);
        let key = (from_id, to_id, u8::from(use_nearest), gen_id);
        let bg = if let Some(cached) = self.dissolve_bgs.get(&key) {
            cached.clone()
        } else {
            let created = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("dissolve_dyn_bg"),
                layout: dissolve_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &self.uniform_ring.buffer,
                            offset: 0,
                            size: NonZeroU64::new(std::mem::size_of::<DissolveUniform>() as u64),
                        }),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(from_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(to_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                ],
            });
            self.bind_group_alloc_count = self.bind_group_alloc_count.saturating_add(1);
            self.dissolve_bgs.insert(key, created.clone());
            created
        };
        (bg, off)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_blur_draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        blur_bgl: &wgpu::BindGroupLayout,
        u: &BlurUniform,
        src_id: u64,
        src_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> (wgpu::BindGroup, u32) {
        let (off, gen_id) = self.uniform_ring.push(device, queue, u);
        let key = (src_id, gen_id);
        let bg = if let Some(cached) = self.blur_bgs.get(&key) {
            cached.clone()
        } else {
            let created = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("blur_dyn_bg"),
                layout: blur_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &self.uniform_ring.buffer,
                            offset: 0,
                            size: NonZeroU64::new(std::mem::size_of::<BlurUniform>() as u64),
                        }),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(src_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                ],
            });
            self.bind_group_alloc_count = self.bind_group_alloc_count.saturating_add(1);
            self.blur_bgs.insert(key, created.clone());
            created
        };
        (bg, off)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_nv12_rect_draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        nv12_rect_bgl: &wgpu::BindGroupLayout,
        u: &VideoRectUniform,
        video_id: u64,
        y_view: &wgpu::TextureView,
        uv_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> (wgpu::BindGroup, u32) {
        let (off, gen_id) = self.uniform_ring.push(device, queue, u);
        let key = (video_id, gen_id);
        let bg = if let Some(cached) = self.nv12_rect_bgs.get(&key) {
            cached.clone()
        } else {
            let created = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nv12_rect_dyn_bg"),
                layout: nv12_rect_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &self.uniform_ring.buffer,
                            offset: 0,
                            size: NonZeroU64::new(std::mem::size_of::<VideoRectUniform>() as u64),
                        }),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(y_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(uv_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                ],
            });
            self.bind_group_alloc_count = self.bind_group_alloc_count.saturating_add(1);
            self.nv12_rect_bgs.insert(key, created.clone());
            created
        };
        (bg, off)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_glitch_video_draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        glitch_bgl: &wgpu::BindGroupLayout,
        u: &GlitchVideoUniform,
        video_id: u64,
        y_view: &wgpu::TextureView,
        uv_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> (wgpu::BindGroup, u32) {
        let (off, gen_id) = self.uniform_ring.push(device, queue, u);
        let key = (video_id, gen_id);
        let bg = if let Some(cached) = self.glitch_video_bgs.get(&key) {
            cached.clone()
        } else {
            let created = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("glitch_video_dyn_bg"),
                layout: glitch_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &self.uniform_ring.buffer,
                            offset: 0,
                            size: NonZeroU64::new(std::mem::size_of::<GlitchVideoUniform>() as u64),
                        }),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(y_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(uv_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                ],
            });
            self.bind_group_alloc_count = self.bind_group_alloc_count.saturating_add(1);
            self.glitch_video_bgs.insert(key, created.clone());
            created
        };
        (bg, off)
    }

    #[allow(clippy::too_many_arguments)]
    fn get_quad_inst_bg(
        &mut self,
        device: &wgpu::Device,
        bgl: &wgpu::BindGroupLayout,
        linear_smp: &wgpu::Sampler,
        nearest_smp: &wgpu::Sampler,
        primary_id: u64,
        primary_view: &wgpu::TextureView,
        secondary_id: u64,
        secondary_view: &wgpu::TextureView,
        use_nearest: bool,
    ) -> wgpu::BindGroup {
        let key = (primary_id, secondary_id, u8::from(use_nearest));
        if let Some(cached) = self.quad_inst_bgs.get(&key) {
            return cached.clone();
        }
        let smp = if use_nearest { nearest_smp } else { linear_smp };
        let created = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("quad_inst_cached_bg"),
            layout: bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(primary_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(secondary_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(smp),
                },
            ],
        });
        self.bind_group_alloc_count = self.bind_group_alloc_count.saturating_add(1);
        self.quad_inst_bgs.insert(key, created.clone());
        created
    }

    #[allow(clippy::too_many_arguments)]
    fn get_scene_filter_bg(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bgl: &wgpu::BindGroupLayout,
        u: &SceneFilterUniform,
        scene_id: u64,
        scene_view: &wgpu::TextureView,
        blur_id: u64,
        blur_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        queue.write_buffer(&self.scene_filter_buf, 0, bytemuck::bytes_of(u));
        let key = (scene_id, blur_id);
        if let Some((k, bg)) = &self.scene_filter_bg {
            if *k == key {
                return bg.clone();
            }
        }
        let created = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("scene_filter_cached_bg"),
            layout: bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.scene_filter_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(scene_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(blur_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });
        self.bind_group_alloc_count = self.bind_group_alloc_count.saturating_add(1);
        self.scene_filter_bg = Some((key, created.clone()));
        created
    }

    #[allow(clippy::too_many_arguments)]
    fn get_crt_overlay_bg(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bgl: &wgpu::BindGroupLayout,
        u: &CrtOverlayUniform,
        key: (u64, u64, u64, u64, bool),
        compose_view: &wgpu::TextureView,
        dyn_y_view: &wgpu::TextureView,
        dyn_uv_view: &wgpu::TextureView,
        stat_view: &wgpu::TextureView,
        linear_sampler: &wgpu::Sampler,
        nearest_sampler: &wgpu::Sampler,
        static_sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        queue.write_buffer(&self.crt_overlay_buf, 0, bytemuck::bytes_of(u));
        if let Some((k, bg)) = &self.crt_overlay_bg {
            if *k == key {
                return bg.clone();
            }
        }
        let created = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("crt_overlay_cached_bg"),
            layout: bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.crt_overlay_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(compose_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(dyn_y_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(dyn_uv_view),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(stat_view),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::Sampler(linear_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::Sampler(nearest_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: wgpu::BindingResource::Sampler(static_sampler),
                },
            ],
        });
        self.bind_group_alloc_count = self.bind_group_alloc_count.saturating_add(1);
        self.crt_overlay_bg = Some((key, created.clone()));
        created
    }

    #[allow(clippy::too_many_arguments)]
    fn get_cinematic_bg(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bgl: &wgpu::BindGroupLayout,
        u: &CinematicUniform,
        video_id: u64,
        y_view: &wgpu::TextureView,
        uv_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        queue.write_buffer(&self.cinematic_buf, 0, bytemuck::bytes_of(u));
        if let Some((k, bg)) = &self.cinematic_bg {
            if *k == video_id {
                return bg.clone();
            }
        }
        let created = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("cinematic_cached_bg"),
            layout: bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.cinematic_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(y_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(uv_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });
        self.bind_group_alloc_count = self.bind_group_alloc_count.saturating_add(1);
        self.cinematic_bg = Some((video_id, created.clone()));
        created
    }

    #[allow(clippy::too_many_arguments)]
    fn get_anime_video_bg(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bgl: &wgpu::BindGroupLayout,
        u: &CinematicUniform,
        video_id: u64,
        y_view: &wgpu::TextureView,
        uv_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        queue.write_buffer(&self.anime_video_buf, 0, bytemuck::bytes_of(u));
        if let Some((k, bg)) = &self.anime_video_bg {
            if *k == video_id {
                return bg.clone();
            }
        }
        let created = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("anime_video_cached_bg"),
            layout: bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.anime_video_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(y_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(uv_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });
        self.bind_group_alloc_count = self.bind_group_alloc_count.saturating_add(1);
        self.anime_video_bg = Some((video_id, created.clone()));
        created
    }

    fn get_ui_compose_blit_bg(
        &mut self,
        device: &wgpu::Device,
        mip_bgl: &wgpu::BindGroupLayout,
        rt_id: u64,
        rt_view: &wgpu::TextureView,
        nearest_sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        if let Some((k, bg)) = &self.ui_compose_blit_bg {
            if *k == rt_id {
                return bg.clone();
            }
        }
        let created = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ui_compose_blit_cached_bg"),
            layout: mip_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(rt_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(nearest_sampler),
                },
            ],
        });
        self.bind_group_alloc_count = self.bind_group_alloc_count.saturating_add(1);
        self.ui_compose_blit_bg = Some((rt_id, created.clone()));
        created
    }

    fn write_top_bar_instances(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        instances: &[QuadUniform],
    ) {
        if instances.len() > self.top_bar_instance_cap {
            let new_cap = instances.len().next_power_of_two().max(256);
            self.top_bar_instance_buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("top_bar_instance_buf"),
                size: (new_cap * std::mem::size_of::<QuadUniform>()) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.top_bar_instance_cap = new_cap;
            self.extra_buffer_alloc_count = self.extra_buffer_alloc_count.saturating_add(1);
        }
        if !instances.is_empty() {
            queue.write_buffer(
                &self.top_bar_instance_buf,
                0,
                bytemuck::cast_slice(instances),
            );
        }
    }

    fn write_stage_chrome_instances(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        instances: &[QuadUniform],
    ) {
        if instances.len() > self.stage_chrome_instance_cap {
            let new_cap = instances.len().next_power_of_two().max(64);
            self.stage_chrome_instance_buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("stage_chrome_instance_buf"),
                size: (new_cap * std::mem::size_of::<QuadUniform>()) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.stage_chrome_instance_cap = new_cap;
            self.extra_buffer_alloc_count = self.extra_buffer_alloc_count.saturating_add(1);
        }
        if !instances.is_empty() {
            queue.write_buffer(
                &self.stage_chrome_instance_buf,
                0,
                bytemuck::cast_slice(instances),
            );
        }
    }

    /// 精确驱逐引用已释放纹理/RT/视频 ID 的所有缓存 BindGroup，彻底防止显存被缓存吊住。
    fn evict_tex_id(&mut self, id: u64) {
        self.quad_inst_bgs.retain(|&(p, s, _), _| p != id && s != id);
        self.quad_bgs.retain(|&(p, s, _, _), _| p != id && s != id);
        self.dissolve_bgs
            .retain(|&(f, t, _, _), _| f != id && t != id);
        self.blur_bgs.retain(|&(s, _), _| s != id);
        self.nv12_rect_bgs.retain(|&(v, _), _| v != id);
        self.glitch_video_bgs.retain(|&(v, _), _| v != id);
        if self
            .scene_filter_bg
            .as_ref()
            .is_some_and(|((s, b), _)| *s == id || *b == id)
        {
            self.scene_filter_bg = None;
        }
        if self
            .crt_overlay_bg
            .as_ref()
            .is_some_and(|((c, dy, du, st, _), _)| {
                *c == id || *dy == id || *du == id || *st == id
            })
        {
            self.crt_overlay_bg = None;
        }
        if self
            .cinematic_bg
            .as_ref()
            .is_some_and(|(v, _)| *v == id)
        {
            self.cinematic_bg = None;
        }
        if self
            .anime_video_bg
            .as_ref()
            .is_some_and(|(v, _)| *v == id)
        {
            self.anime_video_bg = None;
        }
        if self
            .ui_compose_blit_bg
            .as_ref()
            .is_some_and(|(r, _)| *r == id)
        {
            self.ui_compose_blit_bg = None;
        }
    }

    #[cfg(test)]
    fn total_buffer_alloc_count(&self) -> u64 {
        self.uniform_ring
            .buffer_alloc_count
            .saturating_add(self.extra_buffer_alloc_count)
    }

    #[cfg(test)]
    fn total_bind_group_alloc_count(&self) -> u64 {
        self.bind_group_alloc_count
    }
}

/// 计算 `BoxFit.cover` 的 UV 变换 `[scale_x, scale_y, off_x, off_y]`。
/// `top_left = true` 时对应 `Alignment.topLeft`（偏移归零），`false` 时居中裁切。
fn compute_cover_uv_xform(
    src_w: f32,
    src_h: f32,
    dst_w: f32,
    dst_h: f32,
    top_left: bool,
) -> [f32; 4] {
    let target_aspect = dst_w.max(1.0) / dst_h.max(1.0);
    let src_aspect = src_w.max(1.0) / src_h.max(1.0);
    let (sx, sy) = if src_aspect > target_aspect {
        (target_aspect / src_aspect, 1.0)
    } else {
        (1.0, src_aspect / target_aspect)
    };
    let (ox, oy) = if top_left {
        (0.0, 0.0)
    } else {
        ((1.0 - sx) * 0.5, (1.0 - sy) * 0.5)
    };
    [sx, sy, ox, oy]
}

static NEXT_GPU_TEX_ID: AtomicU64 = AtomicU64::new(1);

#[inline]
fn next_gpu_tex_id() -> u64 {
    NEXT_GPU_TEX_ID.fetch_add(1, Ordering::Relaxed)
}

struct GpuTexture {
    id: u64,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    mip_levels: u32,
    bytes: u64,
    last_used: u64,
}

/// 字形图集槽位：默认使用 `R8Unorm` 单通道纹理（初始 `1024×1024` = 1 MB，按需 GPU 拷贝扩容至 `2048×2048` = 4 MB），
/// 仅当上传块确实包含彩色字形像素时才懒升级为 `Rgba8Unorm` 防止彩色 Emoji 退化。
struct GlyphAtlasSlot {
    tex: GpuTexture,
    is_r8: bool,
}

struct ActiveGlyphAtlasInfo {
    id: u64,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    is_r8: bool,
}

impl ActiveGlyphAtlasInfo {
    #[inline]
    fn uv_scale(&self) -> (f32, f32) {
        (
            GLYPH_ATLAS_LOGICAL_SIZE as f32 / self.width.max(1) as f32,
            GLYPH_ATLAS_LOGICAL_SIZE as f32 / self.height.max(1) as f32,
        )
    }
}

pub struct VideoGpuBuffers {
    pub(crate) id: u64,
    pub width: u32,
    pub height: u32,
    pub color_info: VideoColorInfo,
    y_tex: wgpu::Texture,
    y_view: wgpu::TextureView,
    uv_tex: wgpu::Texture,
    uv_view: wgpu::TextureView,
    uniform_buf: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

struct StreamingAnimatedInit {
    width: u32,
    height: u32,
    first_frame_premul: Vec<u8>,
    frame_end_ms: Vec<u64>,
    total_duration_ms: u64,
    compressed_bytes: Arc<Vec<u8>>,
    max_dim: u32,
}

enum DecodedImagePayload {
    Static {
        width: u32,
        height: u32,
        premul_rgba: Vec<u8>,
    },
    StreamingAnimated(StreamingAnimatedInit),
    #[allow(dead_code)]
    Animated(AnimatedRgbaFrames),
}

struct DecodedTexture {
    key: TextureKey,
    data: Option<DecodedImagePayload>,
}

#[cfg(not(target_arch = "wasm32"))]
enum ThumbJob {
    File {
        path: String,
        max_dim: u32,
    },
    Asset {
        store: Arc<dyn AssetStore>,
        rel_path: String,
        max_dim: u32,
    },
}

#[cfg(not(target_arch = "wasm32"))]
struct ThumbWorkerState {
    queue: VecDeque<ThumbJob>,
    closed: bool,
}

#[cfg(not(target_arch = "wasm32"))]
struct ThumbWorkerPool {
    state: Arc<(Mutex<ThumbWorkerState>, Condvar)>,
}

#[cfg(not(target_arch = "wasm32"))]
impl ThumbWorkerPool {
    fn new(tx: mpsc::SyncSender<DecodedTexture>) -> Self {
        let state = Arc::new((
            Mutex::new(ThumbWorkerState {
                queue: VecDeque::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let workers = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 2);
        for idx in 0..workers {
            let st = Arc::clone(&state);
            let tx_worker = tx.clone();
            let _ = thread::Builder::new()
                .name(format!("saki-thumb-worker-{idx}"))
                .spawn(move || loop {
                    let job = {
                        let (lock, cv) = &*st;
                        let Ok(mut guard) = lock.lock() else {
                            break;
                        };
                        loop {
                            if let Some(job) = guard.queue.pop_front() {
                                break Some(job);
                            }
                            if guard.closed {
                                break None;
                            }
                            guard = match cv.wait(guard) {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                        }
                    };
                    let Some(job) = job else {
                        break;
                    };
                    let (key, data) = match job {
                        ThumbJob::File { path, max_dim } => {
                            let key = file_thumbnail_key(&path, max_dim);
                            let data = std::fs::read(&path)
                                .ok()
                                .and_then(|bytes| decode_thumbnail_payload(&bytes, max_dim));
                            (key, data)
                        }
                        ThumbJob::Asset {
                            store,
                            rel_path,
                            max_dim,
                        } => {
                            let norm = saki_assets::normalize_logical_asset_path(&rel_path);
                            let key = asset_thumbnail_key(&norm, max_dim);
                            let data =
                                saki_assets::read_asset_bytes_resolved(store.as_ref(), &norm, &[])
                                    .and_then(|(_, b)| decode_thumbnail_payload(&b, max_dim));
                            (key, data)
                        }
                    };
                    if tx_worker.send(DecodedTexture { key, data }).is_err() {
                        break;
                    }
                });
        }
        Self { state }
    }

    fn push(&self, job: ThumbJob) {
        let (lock, cv) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.queue.push_back(job);
            cv.notify_one();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for ThumbWorkerPool {
    fn drop(&mut self) {
        let (lock, cv) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.closed = true;
            cv.notify_all();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
static NEXT_ANIM_STREAM_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(not(target_arch = "wasm32"))]
enum AnimDecodeCmd {
    Register {
        stream_id: u64,
        bytes: Arc<Vec<u8>>,
        max_dim: u32,
        max_gpu_dim: u32,
        prefetch_frame_idx: usize,
    },
    RequestFrame {
        stream_id: u64,
        target_frame_idx: usize,
    },
    Unregister {
        stream_id: u64,
    },
    Shutdown,
}

#[cfg(not(target_arch = "wasm32"))]
struct AnimDecodedFrame {
    stream_id: u64,
    frame_idx: usize,
    premul_rgba: Vec<u8>,
}

#[cfg(not(target_arch = "wasm32"))]
struct AnimStreamDropGuard {
    stream_id: u64,
    cmd_tx: mpsc::Sender<AnimDecodeCmd>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for AnimStreamDropGuard {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(AnimDecodeCmd::Unregister {
            stream_id: self.stream_id,
        });
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct WorkerAnimEntry {
    decoder: StreamingAnimationDecoder,
    max_gpu_dim: u32,
}

/// 后台分片流式动图解码池：按 `stream_id % workers` 固定路由到对应线程，
/// 每个流式 GIF/WebP 解码器仅在单线程内持有 1 张合成画布，彻底避免全帧展开与主线程解码冻屏。
#[cfg(not(target_arch = "wasm32"))]
struct AnimStreamPool {
    worker_txs: Vec<mpsc::Sender<AnimDecodeCmd>>,
    result_rx: mpsc::Receiver<AnimDecodedFrame>,
}

#[cfg(not(target_arch = "wasm32"))]
impl AnimStreamPool {
    fn new() -> Self {
        let (result_tx, result_rx) = mpsc::channel::<AnimDecodedFrame>();
        let workers = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 2);
        let mut worker_txs = Vec::with_capacity(workers);

        for idx in 0..workers {
            let (cmd_tx, cmd_rx) = mpsc::channel::<AnimDecodeCmd>();
            let res_tx = result_tx.clone();
            let _ = thread::Builder::new()
                .name(format!("saki-anim-stream-{idx}"))
                .spawn(move || {
                    let mut entries: HashMap<u64, WorkerAnimEntry> = HashMap::new();
                    let decode_and_send = |stream_id: u64,
                                           entry: &mut WorkerAnimEntry,
                                           target_idx: usize,
                                           res_tx: &mpsc::Sender<AnimDecodedFrame>| {
                        let Ok(mut frame) = entry.decoder.seek_to_frame_premultiplied(target_idx)
                        else {
                            return;
                        };
                        let max_gpu = entry.max_gpu_dim;
                        if max_gpu > 0 && (frame.width > max_gpu || frame.height > max_gpu) {
                            let scale = (max_gpu as f32) / (frame.width.max(frame.height) as f32);
                            let nw = ((frame.width as f32) * scale).round().max(1.0) as u32;
                            let nh = ((frame.height as f32) * scale).round().max(1.0) as u32;
                            if let Some(src_img) = image::RgbaImage::from_raw(
                                frame.width,
                                frame.height,
                                std::mem::take(&mut frame.rgba),
                            ) {
                                frame.rgba = image::imageops::resize(
                                    &src_img,
                                    nw,
                                    nh,
                                    image::imageops::FilterType::Triangle,
                                )
                                .into_raw();
                            }
                        }
                        let _ = res_tx.send(AnimDecodedFrame {
                            stream_id,
                            frame_idx: target_idx,
                            premul_rgba: frame.rgba,
                        });
                    };

                    while let Ok(cmd) = cmd_rx.recv() {
                        match cmd {
                            AnimDecodeCmd::Register {
                                stream_id,
                                bytes,
                                max_dim,
                                max_gpu_dim,
                                prefetch_frame_idx,
                            } => {
                                if let Ok(Some(decoder)) =
                                    StreamingAnimationDecoder::from_bytes_reset(bytes, max_dim)
                                {
                                    let mut entry = WorkerAnimEntry {
                                        decoder,
                                        max_gpu_dim,
                                    };
                                    decode_and_send(stream_id, &mut entry, prefetch_frame_idx, &res_tx);
                                    entries.insert(stream_id, entry);
                                }
                            }
                            AnimDecodeCmd::RequestFrame {
                                stream_id,
                                target_frame_idx,
                            } => {
                                // 若同一 stream 堆积了多次请求，直接跳到最新目标帧避免落后队列拖慢播放
                                let mut latest_target = target_frame_idx;
                                let mut pending_other: Vec<AnimDecodeCmd> = Vec::new();
                                let mut unregistered = false;
                                let mut shutdown = false;
                                while let Ok(next_cmd) = cmd_rx.try_recv() {
                                    match next_cmd {
                                        AnimDecodeCmd::RequestFrame {
                                            stream_id: sid,
                                            target_frame_idx: t,
                                        } if sid == stream_id => {
                                            latest_target = t;
                                        }
                                        AnimDecodeCmd::Unregister { stream_id: sid }
                                            if sid == stream_id =>
                                        {
                                            entries.remove(&stream_id);
                                            unregistered = true;
                                        }
                                        AnimDecodeCmd::Shutdown => {
                                            shutdown = true;
                                            break;
                                        }
                                        other => pending_other.push(other),
                                    }
                                }
                                if !unregistered {
                                    if let Some(entry) = entries.get_mut(&stream_id) {
                                        decode_and_send(stream_id, entry, latest_target, &res_tx);
                                    }
                                }
                                for other in pending_other {
                                    match other {
                                        AnimDecodeCmd::Register {
                                            stream_id: sid,
                                            bytes,
                                            max_dim,
                                            max_gpu_dim,
                                            prefetch_frame_idx,
                                        } => {
                                            if let Ok(Some(decoder)) =
                                                StreamingAnimationDecoder::from_bytes_reset(
                                                    bytes, max_dim,
                                                )
                                            {
                                                let mut entry = WorkerAnimEntry {
                                                    decoder,
                                                    max_gpu_dim,
                                                };
                                                decode_and_send(
                                                    sid,
                                                    &mut entry,
                                                    prefetch_frame_idx,
                                                    &res_tx,
                                                );
                                                entries.insert(sid, entry);
                                            }
                                        }
                                        AnimDecodeCmd::RequestFrame {
                                            stream_id: sid,
                                            target_frame_idx: t,
                                        } => {
                                            if let Some(entry) = entries.get_mut(&sid) {
                                                decode_and_send(sid, entry, t, &res_tx);
                                            }
                                        }
                                        AnimDecodeCmd::Unregister { stream_id: sid } => {
                                            entries.remove(&sid);
                                        }
                                        AnimDecodeCmd::Shutdown => {
                                            shutdown = true;
                                            break;
                                        }
                                    }
                                }
                                if shutdown {
                                    break;
                                }
                            }
                            AnimDecodeCmd::Unregister { stream_id } => {
                                entries.remove(&stream_id);
                            }
                            AnimDecodeCmd::Shutdown => break,
                        }
                    }
                });
            worker_txs.push(cmd_tx);
        }

        Self {
            worker_txs,
            result_rx,
        }
    }

    fn sender_for(&self, stream_id: u64) -> &mpsc::Sender<AnimDecodeCmd> {
        let idx = (stream_id as usize) % self.worker_txs.len().max(1);
        &self.worker_txs[idx]
    }

    fn register(
        &self,
        bytes: Arc<Vec<u8>>,
        max_dim: u32,
        max_gpu_dim: u32,
        prefetch_frame_idx: usize,
    ) -> (u64, AnimStreamDropGuard) {
        let stream_id = NEXT_ANIM_STREAM_ID.fetch_add(1, Ordering::Relaxed);
        let tx = self.sender_for(stream_id).clone();
        let _ = tx.send(AnimDecodeCmd::Register {
            stream_id,
            bytes,
            max_dim,
            max_gpu_dim,
            prefetch_frame_idx,
        });
        (stream_id, AnimStreamDropGuard { stream_id, cmd_tx: tx })
    }

    fn request_frame(&self, stream_id: u64, target_frame_idx: usize) {
        let _ = self.sender_for(stream_id).send(AnimDecodeCmd::RequestFrame {
            stream_id,
            target_frame_idx,
        });
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for AnimStreamPool {
    fn drop(&mut self) {
        for tx in &self.worker_txs {
            let _ = tx.send(AnimDecodeCmd::Shutdown);
        }
    }
}

enum AnimatedSource {
    /// 逐帧流式播放：仅常驻压缩字节 + 单预解帧槽（桌面由后台 `AnimStreamPool` 异步预解，WASM 主线程按需解）。
    Streaming {
        #[cfg(not(target_arch = "wasm32"))]
        stream_id: u64,
        #[cfg(not(target_arch = "wasm32"))]
        _drop_guard: AnimStreamDropGuard,
        #[cfg(target_arch = "wasm32")]
        decoder: Option<StreamingAnimationDecoder>,
        compressed_bytes: Arc<Vec<u8>>,
        max_dim: u32,
        max_gpu_dim: u32,
        ready_slot: Option<(usize, Vec<u8>)>,
        in_flight_target: Option<usize>,
    },
    /// 向后兼容直接传入 `AnimatedRgbaFrames` 的单 GPU 纹理复写路径。
    Predecoded {
        frames_premul: Vec<Vec<u8>>,
    },
}

struct AnimatedTexture {
    width: u32,
    height: u32,
    /// 单张持久复用的 GPU 纹理：切帧仅通过 `queue.write_texture` 复写像素，`id` 与 `view` 永久稳定，BindGroup 零重建。
    gpu_tex: GpuTexture,
    /// 每帧累计结束毫秒（长度 = 总帧数）。
    frame_end_ms: Vec<u64>,
    total_duration_ms: u64,
    /// 当前已上传到 `gpu_tex` 的 0-based 帧索引。
    displayed_frame_idx: usize,
    /// 精确记账字节数（单张 GPU 纹理 + 原始压缩字节 + 工作/预解槽缓冲）。
    bytes: u64,
    last_used: u64,
    source: AnimatedSource,
}

impl AnimatedTexture {
    fn frame_count(&self) -> usize {
        self.frame_end_ms.len().max(1)
    }

    fn frame_index_at_ms(&self, elapsed_ms: u64) -> usize {
        let period = self.total_duration_ms.max(1);
        let t = elapsed_ms % period;
        self.frame_end_ms
            .iter()
            .position(|end_ms| t < *end_ms)
            .unwrap_or(self.frame_count() - 1)
    }

    /// 非循环定时选帧：按经过毫秒选帧，超过总时长后钳位停留在最后一帧（用于 `mouse_click.gif` 等单次特效）。
    fn frame_index_clamped_ms(&self, elapsed_ms: u64) -> usize {
        if elapsed_ms >= self.total_duration_ms {
            return self.frame_count() - 1;
        }
        self.frame_end_ms
            .iter()
            .position(|end_ms| elapsed_ms < *end_ms)
            .unwrap_or(self.frame_count() - 1)
    }

    fn write_frame_to_gpu(&mut self, queue: &wgpu::Queue, frame_idx: usize, premul_rgba: &[u8]) {
        let expected_len = (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4);
        if premul_rgba.len() != expected_len {
            return;
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.gpu_tex.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            premul_rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(self.width * 4),
                rows_per_image: Some(self.height),
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        self.displayed_frame_idx = frame_idx;
    }
}

const MAX_COMPOSITE_CACHE_ENTRIES: usize = 6;

fn y_offset_key_bits(y_offset: f32) -> u32 {
    if !y_offset.is_finite() || y_offset.abs() <= 1e-6 {
        0
    } else {
        y_offset.to_bits()
    }
}

fn ease_in_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 {
        0.0
    } else if t >= 1.0 {
        1.0
    } else if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) * 0.5
    }
}

fn gaussian_blur_bucket(blur_uv: f32) -> u32 {
    (blur_uv.clamp(0.0, 0.2) * 10000.0).round() as u32
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CompositeKey {
    layers: Vec<(TextureKey, bool, u32)>,
}

struct CompositeLayerDrawSpec {
    texture: TextureKey,
    is_multiply: bool,
    y_offset: f32,
    use_nearest: bool,
}

struct CachedComposite {
    tex: GpuTexture,
    last_used: u64,
    last_frame: u64,
}

pub struct SakiRenderer {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub active_backend_name: String,
    pub surface_format: wgpu::TextureFormat,

    screen_bgl: wgpu::BindGroupLayout,
    quad_bgl: wgpu::BindGroupLayout,
    quad_inst_bgl: wgpu::BindGroupLayout,
    blur_bgl: wgpu::BindGroupLayout,
    nv12_bgl: wgpu::BindGroupLayout,
    cinematic_bgl: wgpu::BindGroupLayout,
    nv12_rect_bgl: wgpu::BindGroupLayout,
    mip_bgl: wgpu::BindGroupLayout,
    dissolve_bgl: wgpu::BindGroupLayout,
    scene_filter_bgl: wgpu::BindGroupLayout,
    glitch_video_bgl: wgpu::BindGroupLayout,
    crt_overlay_bgl: wgpu::BindGroupLayout,

    quad_pipeline_alpha: wgpu::RenderPipeline,
    quad_pipeline_multiply: wgpu::RenderPipeline,
    quad_inst_pipeline_alpha: wgpu::RenderPipeline,
    quad_inst_pipeline_multiply: wgpu::RenderPipeline,
    quad_inst_pipeline_clear: wgpu::RenderPipeline,
    dissolve_pipeline: wgpu::RenderPipeline,
    scene_filter_pipeline: wgpu::RenderPipeline,
    glitch_video_pipeline: wgpu::RenderPipeline,
    crt_overlay_pipeline: wgpu::RenderPipeline,
    gpu_cache: RefCell<FrameGpuCache>,
    ui_instance_buf: wgpu::Buffer,
    ui_instance_cap: usize,
    viewport_fit: ViewportFit,
    clear_color: wgpu::Color,
    nearest_sampling: bool,
    virtual_canvas_size: [f32; 2],
    stage_viewport: Option<[f32; 4]>,
    stage_backdrop_texture: Option<TextureKey>,
    stage_border_color: Option<[f32; 4]>,
    stage_border_width: f32,
    /// 最近一次有效的画中画舞台配置缓存：当从普通 PiP 场景切至纯色/CG 场景做转场时，
    /// 用于在旧场景离屏/前半段保留旧舞台布局，防止切换瞬间闪跳。
    last_stage_viewport: Option<[f32; 4]>,
    last_stage_backdrop_texture: Option<TextureKey>,
    last_stage_border_color: Option<[f32; 4]>,
    last_stage_border_width: f32,
    content_top_inset_px: f32,
    stage_chrome_commands: Vec<UiDrawCommand>,
    top_bar_commands: Vec<UiDrawCommand>,
    top_bar_virtual_size: [f32; 2],
    crt_overlay: CrtOverlayParams,
    crt_top_inset: f32,
    last_ui_draw_calls: usize,
    last_ui_instances: usize,
    blur_pipeline: wgpu::RenderPipeline,
    gaussian_blur_pipeline: wgpu::RenderPipeline,
    nv12_pipeline: wgpu::RenderPipeline,
    cinematic_pipeline: wgpu::RenderPipeline,
    nv12_rect_pipeline: wgpu::RenderPipeline,
    mip_pipeline_rgba: wgpu::RenderPipeline,
    mip_pipeline_surface: wgpu::RenderPipeline,

    linear_sampler: wgpu::Sampler,
    nearest_sampler: wgpu::Sampler,
    white_tex: GpuTexture,
    glyph_atlas: RefCell<GlyphAtlasSlot>,
    extra_glyph_atlases: RefCell<HashMap<u32, GlyphAtlasSlot>>,
    active_glyph_atlas_slot: u32,

    scene_rt: Option<GpuTexture>,
    scene_old_rt: Option<GpuTexture>,
    scene_new_rt: Option<GpuTexture>,
    scene_filter_rt: Option<GpuTexture>,
    blur_rt_a: Option<GpuTexture>,
    blur_rt_b: Option<GpuTexture>,
    gaussian_blur_rt_a: Option<GpuTexture>,
    gaussian_blur_rt_b: Option<GpuTexture>,
    gaussian_blur_cache_key: Option<(TextureKey, u32)>,
    ui_compose_rt: Option<GpuTexture>,
    ui_transition_rt: Option<GpuTexture>,

    textures: HashMap<TextureKey, GpuTexture>,
    animated_textures: HashMap<TextureKey, AnimatedTexture>,
    composites: HashMap<CompositeKey, CachedComposite>,
    composite_tick: u64,
    frame_tick: u64,
    start_instant: Instant,
    texture_budget_bytes: u64,
    bytes_churned_since_trim: u64,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    prefetch_tx: mpsc::SyncSender<DecodedTexture>,
    prefetch_rx: mpsc::Receiver<DecodedTexture>,
    prefetch_queued: HashSet<TextureKey>,
    prefetch_failed: HashSet<TextureKey>,
    #[cfg(not(target_arch = "wasm32"))]
    thumb_pool: Option<ThumbWorkerPool>,
    #[cfg(not(target_arch = "wasm32"))]
    anim_stream_pool: Option<AnimStreamPool>,
    video_gpu: Option<VideoGpuBuffers>,
    cinematic_video_gpu: Option<VideoGpuBuffers>,
    anime_video_gpu: Option<VideoGpuBuffers>,
    bg_video_gpu: Option<VideoSlotGpu>,
    bg_video_visible: bool,
    glitch_video_gpu: Option<VideoSlotGpu>,
    glitch_video_opacity: f32,
    crt_video_gpu: Option<VideoSlotGpu>,
    /// Web/WASM 外部 `liberika` (`erika_web`) 视频底层画布模式：播放视频或 `VideoRect` 时输出透明镂空供下层视频层透出。
    pub external_video_underlay: bool,
    /// 本帧最近一次 `UiDrawCommand::VideoRect` 的虚拟坐标 `[x, y, w, h]`（供 Web 宿主同步定位 `liberika` 画布）。
    pub last_video_rect: Option<[f32; 4]>,
    /// 离屏缩略图截图期间强制抑制舞台镜头缩放/平移（固定 `zoom=1.0, pan=[0,0]`）。
    suppress_scene_camera: bool,
}

/// 实时探测当前硬件与系统真正可用的 `wgpu` 图形后端列表（不依赖平台猜想，只返回能真实枚举到硬件适配器的后端）。
#[cfg(not(target_arch = "wasm32"))]
pub fn detect_supported_backends() -> Vec<GraphicsBackendChoice> {
    let probes: &[(GraphicsBackendChoice, wgpu::Backends, wgpu::Backend)] = &[
        (GraphicsBackendChoice::Metal, wgpu::Backends::METAL, wgpu::Backend::Metal),
        (GraphicsBackendChoice::Vulkan, wgpu::Backends::VULKAN, wgpu::Backend::Vulkan),
        (GraphicsBackendChoice::Dx12, wgpu::Backends::DX12, wgpu::Backend::Dx12),
        (GraphicsBackendChoice::Opengl, wgpu::Backends::GL, wgpu::Backend::Gl),
    ];
    let mut supported = Vec::new();
    for &(choice, flag, expected) in probes {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: flag,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        if let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        })) {
            if adapter.get_info().backend == expected {
                supported.push(choice);
            }
        }
    }
    supported
}

/// 按用户首选图形后端做**单后端实例尝试 + 串行回退**（绝不传 `Backends::PRIMARY` 同时拉起多套驱动栈，
/// 并强制 `MemoryHints::MemoryUsage` 降低显存分配器预留开销）。
#[cfg(not(target_arch = "wasm32"))]
pub fn init_wgpu_device(
    preferred: GraphicsBackendChoice,
) -> Result<(wgpu::Instance, wgpu::Adapter, wgpu::Device, wgpu::Queue, String)> {
    let candidates: Vec<(wgpu::Backends, &'static str)> = match preferred {
        GraphicsBackendChoice::Metal => {
            #[cfg(target_os = "macos")]
            {
                vec![(wgpu::Backends::METAL, "Metal")]
            }
            #[cfg(target_os = "windows")]
            {
                vec![
                    (wgpu::Backends::DX12, "DirectX 12"),
                    (wgpu::Backends::VULKAN, "Vulkan"),
                    (wgpu::Backends::GL, "OpenGL"),
                ]
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                vec![
                    (wgpu::Backends::VULKAN, "Vulkan"),
                    (wgpu::Backends::GL, "OpenGL"),
                ]
            }
        }
        GraphicsBackendChoice::Vulkan => {
            #[cfg(target_os = "windows")]
            {
                vec![
                    (wgpu::Backends::VULKAN, "Vulkan"),
                    (wgpu::Backends::DX12, "DirectX 12"),
                    (wgpu::Backends::GL, "OpenGL"),
                ]
            }
            #[cfg(target_os = "macos")]
            {
                vec![
                    (wgpu::Backends::VULKAN, "Vulkan"),
                    (wgpu::Backends::METAL, "Metal"),
                ]
            }
            #[cfg(not(any(target_os = "windows", target_os = "macos")))]
            {
                vec![
                    (wgpu::Backends::VULKAN, "Vulkan"),
                    (wgpu::Backends::GL, "OpenGL"),
                ]
            }
        }
        GraphicsBackendChoice::Dx12 => vec![
            (wgpu::Backends::DX12, "DirectX 12"),
            (wgpu::Backends::VULKAN, "Vulkan"),
            (wgpu::Backends::GL, "OpenGL"),
        ],
        GraphicsBackendChoice::Opengl => {
            #[cfg(target_os = "windows")]
            {
                vec![
                    (wgpu::Backends::GL, "OpenGL"),
                    (wgpu::Backends::DX12, "DirectX 12"),
                    (wgpu::Backends::VULKAN, "Vulkan"),
                ]
            }
            #[cfg(target_os = "macos")]
            {
                vec![
                    (wgpu::Backends::GL, "OpenGL"),
                    (wgpu::Backends::METAL, "Metal"),
                ]
            }
            #[cfg(not(any(target_os = "windows", target_os = "macos")))]
            {
                vec![
                    (wgpu::Backends::GL, "OpenGL"),
                    (wgpu::Backends::VULKAN, "Vulkan"),
                ]
            }
        }
        GraphicsBackendChoice::Auto => {
            #[cfg(target_os = "windows")]
            {
                vec![
                    (wgpu::Backends::DX12, "DirectX 12"),
                    (wgpu::Backends::VULKAN, "Vulkan"),
                    (wgpu::Backends::GL, "OpenGL"),
                ]
            }
            #[cfg(target_os = "macos")]
            {
                vec![(wgpu::Backends::METAL, "Metal")]
            }
            #[cfg(not(any(target_os = "windows", target_os = "macos")))]
            {
                vec![
                    (wgpu::Backends::VULKAN, "Vulkan"),
                    (wgpu::Backends::GL, "OpenGL"),
                ]
            }
        }
    };

    let mut last_err = String::new();
    for (backends, label) in candidates {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter_res = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        }));
        match adapter_res {
            Ok(adapter) => {
                let info = adapter.get_info();
                let backend_name = format!("{:?}", info.backend);
                let device_res = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                    label: Some("saki_device"),
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::downlevel_webgl2_defaults()
                        .using_resolution(adapter.limits()),
                    // 锁定子分配块大小（GpuOnly=8 MiB, CpuToGpu WRITE_COMBINE 自动取半=4 MiB），
                    // 打破 D3D12 16/32/64 MiB 倍增棘轮；超过 4 MiB 的单张大图上传走 dedicated 块用完即还 OS。
                    memory_hints: wgpu::MemoryHints::Manual {
                        suballocated_device_memory_block_size: (8 * 1024 * 1024)..(8 * 1024 * 1024),
                    },
                    trace: wgpu::Trace::Off,
                    experimental_features: wgpu::ExperimentalFeatures::disabled(),
                }));
                match device_res {
                    Ok((device, queue)) => {
                        return Ok((instance, adapter, device, queue, backend_name));
                    }
                    Err(e) => {
                        last_err = format!("{label} request_device 失败: {e}");
                    }
                }
            }
            Err(e) => {
                last_err = format!("{label} request_adapter 失败: {e}");
            }
        }
    }
    Err(anyhow!("所有图形后端初始化均失败: {last_err}"))
}

impl SakiRenderer {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(
        preferred: GraphicsBackendChoice,
        surface_format: wgpu::TextureFormat,
    ) -> Result<Self> {
        let (instance, adapter, device, queue, active_backend_name) = init_wgpu_device(preferred)?;
        Self::from_parts(
            instance,
            adapter,
            device,
            queue,
            active_backend_name,
            surface_format,
        )
    }

    pub fn from_parts(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
        active_backend_name: String,
        surface_format: wgpu::TextureFormat,
    ) -> Result<Self> {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("saki_unified_wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders.wgsl").into()),
        });

        let screen_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("screen_bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: NonZeroU64::new(std::mem::size_of::<ScreenUniform>() as u64),
                },
                count: None,
            }],
        });

        let quad_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("quad_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: NonZeroU64::new(std::mem::size_of::<QuadUniform>() as u64),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let blur_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blur_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: NonZeroU64::new(std::mem::size_of::<BlurUniform>() as u64),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let nv12_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nv12_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let quad_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("quad_pl"),
            bind_group_layouts: &[Some(&screen_bgl), Some(&quad_bgl)],
            immediate_size: 0,
        });

        let make_quad_pipeline = |format: wgpu::TextureFormat, blend: wgpu::BlendState, label: &str| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&quad_pl),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_quad"),
                    buffers: &[],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_quad"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(blend),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };

        let quad_pipeline_alpha = make_quad_pipeline(
            surface_format,
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            "quad_alpha_premul",
        );

        let multiply_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Dst,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Zero,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
        };
        let quad_pipeline_multiply = make_quad_pipeline(
            surface_format,
            multiply_blend,
            "quad_multiply",
        );

        let quad_inst_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("quad_inst_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let quad_inst_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("quad_inst_pl"),
            bind_group_layouts: &[Some(&screen_bgl), Some(&quad_inst_bgl)],
            immediate_size: 0,
        });
        let inst_attrs = [
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 0,
                shader_location: 0,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 16,
                shader_location: 1,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 32,
                shader_location: 2,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 48,
                shader_location: 3,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 64,
                shader_location: 4,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 80,
                shader_location: 5,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 96,
                shader_location: 6,
            },
        ];
        let inst_layout = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<QuadUniform>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &inst_attrs,
        };
        let make_quad_inst_pipeline =
            |format: wgpu::TextureFormat, blend: wgpu::BlendState, label: &str| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(label),
                    layout: Some(&quad_inst_pl),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some("vs_quad_inst"),
                        buffers: std::slice::from_ref(&inst_layout),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some("fs_quad_inst"),
                        targets: &[Some(wgpu::ColorTargetState {
                            format,
                            blend: Some(blend),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    }),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview_mask: None,
                    cache: None,
                })
            };
        let quad_inst_pipeline_alpha = make_quad_inst_pipeline(
            surface_format,
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            "quad_inst_alpha",
        );
        let quad_inst_pipeline_multiply =
            make_quad_inst_pipeline(surface_format, multiply_blend, "quad_inst_multiply");
        let quad_inst_pipeline_clear =
            make_quad_inst_pipeline(surface_format, wgpu::BlendState::REPLACE, "quad_inst_clear");
        let gpu_cache = RefCell::new(FrameGpuCache::new(&device, &screen_bgl));
        let ui_instance_cap = 4096usize;
        let ui_instance_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ui_instance_buf"),
            size: (ui_instance_cap * std::mem::size_of::<QuadUniform>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let blur_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("blur_pl"),
            bind_group_layouts: &[Some(&blur_bgl)],
            immediate_size: 0,
        });
        let make_fullscreen_blur_pipeline = |label: &'static str, entry_point: &'static str| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&blur_pl),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_fullscreen"),
                    buffers: &[],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry_point),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: surface_format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let blur_pipeline = make_fullscreen_blur_pipeline("kawase_blur", "fs_kawase");
        let gaussian_blur_pipeline =
            make_fullscreen_blur_pipeline("gaussian_blur_1d", "fs_gaussian_1d");

        let nv12_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nv12_pl"),
            bind_group_layouts: &[Some(&nv12_bgl)],
            immediate_size: 0,
        });
        let nv12_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nv12_video"),
            layout: Some(&nv12_pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_fullscreen"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_nv12"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let cinematic_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cinematic_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let cinematic_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("cinematic_pl"),
            bind_group_layouts: &[Some(&cinematic_bgl)],
            immediate_size: 0,
        });
        let cinematic_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("cinematic_nv12"),
            layout: Some(&cinematic_pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_fullscreen"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_cinematic_nv12"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let nv12_rect_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nv12_rect_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: NonZeroU64::new(
                            std::mem::size_of::<VideoRectUniform>() as u64,
                        ),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let nv12_rect_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nv12_rect_pl"),
            bind_group_layouts: &[Some(&screen_bgl), Some(&nv12_rect_bgl)],
            immediate_size: 0,
        });
        let nv12_rect_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nv12_rect"),
            layout: Some(&nv12_rect_pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_nv12_rect"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_nv12_rect"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let mip_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mip_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let mip_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("mip_pl"),
            bind_group_layouts: &[Some(&mip_bgl)],
            immediate_size: 0,
        });
        let make_mip_pipeline = |format: wgpu::TextureFormat, label: &str| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&mip_pl),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_fullscreen"),
                    buffers: &[],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_mip_blit"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let mip_pipeline_rgba = make_mip_pipeline(wgpu::TextureFormat::Rgba8Unorm, "mip_rgba");
        let mip_pipeline_surface = make_mip_pipeline(surface_format, "mip_surface");

        // 双图异尺寸精确溶解管线（dissolve.frag）
        let dissolve_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("dissolve_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: NonZeroU64::new(
                            std::mem::size_of::<DissolveUniform>() as u64,
                        ),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let dissolve_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("dissolve_pl"),
            bind_group_layouts: &[Some(&screen_bgl), Some(&dissolve_bgl)],
            immediate_size: 0,
        });
        let dissolve_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("dissolve_pipeline"),
            layout: Some(&dissolve_pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_dissolve"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_dissolve"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        // 全屏场景后处理滤镜管线（dreamy / nostalgic / blur / snowmosaic）
        let scene_filter_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene_filter_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let scene_filter_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("scene_filter_pl"),
            bind_group_layouts: &[Some(&scene_filter_bgl)],
            immediate_size: 0,
        });
        let scene_filter_pipeline =
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("scene_filter_pipeline"),
                layout: Some(&scene_filter_pl),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_fullscreen"),
                    buffers: &[],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_scene_filter"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: surface_format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });

        // 故障转场黑底抠像视频管线
        let glitch_video_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("glitch_video_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: NonZeroU64::new(
                            std::mem::size_of::<GlitchVideoUniform>() as u64,
                        ),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let glitch_video_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("glitch_video_pl"),
            bind_group_layouts: &[Some(&screen_bgl), Some(&glitch_video_bgl)],
            immediate_size: 0,
        });
        let glitch_video_pipeline =
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("glitch_video_pipeline"),
                layout: Some(&glitch_video_pl),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_glitch_video"),
                    buffers: &[],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_glitch_video"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: surface_format,
                        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });

        // 全局最顶层 CRT 扫描线双层合成管线（Packed-Alpha-Right + BlendMode.overlay）
        let crt_overlay_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("crt_overlay_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 6,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 7,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let crt_overlay_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("crt_overlay_pl"),
            bind_group_layouts: &[Some(&crt_overlay_bgl)],
            immediate_size: 0,
        });
        let crt_overlay_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("crt_overlay_pipeline"),
            layout: Some(&crt_overlay_pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_fullscreen"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_crt_overlay"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("linear_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let nearest_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nearest_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        let white_tex = upload_rgba_texture(&device, &queue, 1, 1, &[255, 255, 255, 255], "white");
        let glyph_atlas = RefCell::new(GlyphAtlasSlot {
            tex: create_empty_r8_texture(
                &device,
                GLYPH_ATLAS_INIT_SIZE,
                GLYPH_ATLAS_INIT_SIZE,
                "glyph_atlas_r8",
            ),
            is_r8: true,
        });

        let (prefetch_tx, prefetch_rx) = mpsc::sync_channel(4);

        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            active_backend_name,
            surface_format,
            screen_bgl,
            quad_bgl,
            quad_inst_bgl,
            blur_bgl,
            nv12_bgl,
            cinematic_bgl,
            nv12_rect_bgl,
            mip_bgl,
            dissolve_bgl,
            scene_filter_bgl,
            glitch_video_bgl,
            crt_overlay_bgl,
            quad_pipeline_alpha,
            quad_pipeline_multiply,
            quad_inst_pipeline_alpha,
            quad_inst_pipeline_multiply,
            quad_inst_pipeline_clear,
            dissolve_pipeline,
            scene_filter_pipeline,
            glitch_video_pipeline,
            crt_overlay_pipeline,
            gpu_cache,
            ui_instance_buf,
            ui_instance_cap,
            viewport_fit: ViewportFit::Cover,
            clear_color: wgpu::Color::BLACK,
            nearest_sampling: false,
            virtual_canvas_size: [VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
            stage_viewport: None,
            stage_backdrop_texture: None,
            stage_border_color: None,
            stage_border_width: 0.0,
            last_stage_viewport: None,
            last_stage_backdrop_texture: None,
            last_stage_border_color: None,
            last_stage_border_width: 0.0,
            content_top_inset_px: 0.0,
            stage_chrome_commands: Vec::new(),
            top_bar_commands: Vec::new(),
            top_bar_virtual_size: [VIRTUAL_WIDTH, 30.0],
            crt_overlay: CrtOverlayParams::default(),
            crt_top_inset: 0.0,
            last_ui_draw_calls: 0,
            last_ui_instances: 0,
            blur_pipeline,
            gaussian_blur_pipeline,
            nv12_pipeline,
            cinematic_pipeline,
            nv12_rect_pipeline,
            mip_pipeline_rgba,
            mip_pipeline_surface,
            linear_sampler,
            nearest_sampler,
            white_tex,
            glyph_atlas,
            extra_glyph_atlases: RefCell::new(HashMap::new()),
            active_glyph_atlas_slot: 0,
            scene_rt: None,
            scene_old_rt: None,
            scene_new_rt: None,
            scene_filter_rt: None,
            blur_rt_a: None,
            blur_rt_b: None,
            gaussian_blur_rt_a: None,
            gaussian_blur_rt_b: None,
            gaussian_blur_cache_key: None,
            ui_compose_rt: None,
            ui_transition_rt: None,
            textures: HashMap::new(),
            animated_textures: HashMap::new(),
            composites: HashMap::new(),
            composite_tick: 0,
            frame_tick: 1,
            start_instant: Instant::now(),
            texture_budget_bytes: DEFAULT_TEXTURE_BUDGET_BYTES,
            bytes_churned_since_trim: 0,
            prefetch_tx,
            prefetch_rx,
            prefetch_queued: HashSet::new(),
            prefetch_failed: HashSet::new(),
            #[cfg(not(target_arch = "wasm32"))]
            thumb_pool: None,
            #[cfg(not(target_arch = "wasm32"))]
            anim_stream_pool: None,
            video_gpu: None,
            cinematic_video_gpu: None,
            anime_video_gpu: None,
            bg_video_gpu: None,
            bg_video_visible: false,
            glitch_video_gpu: None,
            glitch_video_opacity: 1.0,
            crt_video_gpu: None,
            external_video_underlay: false,
            last_video_rect: None,
            suppress_scene_camera: false,
        })
    }

    pub fn set_viewport_fit(&mut self, fit: ViewportFit) {
        self.viewport_fit = fit;
    }

    pub fn set_clear_color(&mut self, color: impl IntoClearColor) {
        self.clear_color = color.into_wgpu_color();
    }

    pub fn clear_color(&self) -> wgpu::Color {
        self.clear_color
    }

    /// 开启/关闭全局像素风最近邻采样（开启后静态纹理跳过 Mipmap，场景与 UI 默认使用 `nearest_sampler`）。
    pub fn set_nearest_sampling(&mut self, enabled: bool) {
        self.nearest_sampling = enabled;
    }

    pub fn nearest_sampling(&self) -> bool {
        self.nearest_sampling
    }

    /// 设置逻辑虚拟画布分辨率（默认 `1280×720`，可按项目配置为 `1920×1080` 等分辨率）。
    pub fn set_virtual_canvas_size(&mut self, width: f32, height: f32) {
        if width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0 {
            self.virtual_canvas_size = [width, height];
        }
    }

    pub fn virtual_canvas_size(&self) -> [f32; 2] {
        self.virtual_canvas_size
    }

    /// 设置画中画舞台逻辑视口 `[x, y, w, h]`（虚拟画布坐标系；`None` 表示场景覆盖全画布）。
    pub fn set_stage_viewport(&mut self, rect: Option<[f32; 4]>) {
        self.stage_viewport = rect.filter(|r| {
            r[0].is_finite()
                && r[1].is_finite()
                && r[2].is_finite()
                && r[3].is_finite()
                && r[2] > 0.0
                && r[3] > 0.0
        });
        if let Some(vp) = self.stage_viewport {
            self.last_stage_viewport = Some(vp);
        }
    }

    pub fn stage_viewport(&self) -> Option<[f32; 4]> {
        self.stage_viewport
    }

    /// 设置画中画舞台外围的全画布底图纹理（例如 `Assets/gui/title_background.png`）；
    /// `stage_viewport` 激活时会在整个游戏画布底层按 cover 铺满，替代纯色 `clear_color`。
    pub fn set_stage_backdrop_texture(&mut self, tex: Option<TextureKey>) {
        if tex.is_some() {
            self.last_stage_backdrop_texture = tex.clone();
        }
        self.stage_backdrop_texture = tex;
    }

    pub fn stage_backdrop_texture(&self) -> Option<&TextureKey> {
        self.stage_backdrop_texture.as_ref()
    }

    /// 设置画中画舞台底框颜色与虚拟像素线宽（位于舞台背景下方，还原 Flutter `DecorationPosition.background` 语义：
    /// 有不透明背景图时被完整遮盖，无背景或透明背景时兜底显示；传 `None` 或 `width <= 0` 关闭）。
    pub fn set_stage_border(&mut self, color: Option<[f32; 4]>, width_virtual: f32) {
        if let Some(c) = color {
            if width_virtual.is_finite() && width_virtual > 0.0 && c[3] > 0.001 {
                self.stage_border_color = Some(c);
                self.stage_border_width = width_virtual;
                self.last_stage_border_color = Some(c);
                self.last_stage_border_width = width_virtual;
                return;
            }
        }
        self.stage_border_color = None;
        self.stage_border_width = 0.0;
    }

    pub fn stage_border(&self) -> (Option<[f32; 4]>, f32) {
        (self.stage_border_color, self.stage_border_width)
    }

    /// 设置绘制在「舞台背景之上、破框角色立绘与 CG 之下」的 Stage Chrome UI 指令
    /// （使用与 Pass 3 UI 完全一致的 `ui_vt` 坐标映射、字形图集与 UI 实例化管线）。
    pub fn set_stage_chrome_commands(&mut self, commands: Vec<UiDrawCommand>) {
        self.stage_chrome_commands = commands;
    }

    /// 清空 Stage Chrome UI 指令。
    pub fn clear_stage_chrome_commands(&mut self) {
        self.stage_chrome_commands.clear();
    }

    /// 清空最近一次画中画舞台布局缓存（供启动器在离屏渲染切换工程时防止跨项目布局残留）。
    pub fn clear_stage_layout_cache(&mut self) {
        self.last_stage_viewport = None;
        self.last_stage_backdrop_texture = None;
        self.last_stage_border_color = None;
        self.last_stage_border_width = 0.0;
    }

    fn current_stage_layout(&self) -> Option<StageLayout> {
        self.stage_viewport.map(|viewport| StageLayout {
            viewport,
            backdrop_texture: self.stage_backdrop_texture.clone(),
            border_color: self.stage_border_color,
            border_width: self.stage_border_width,
        })
    }

    fn fallback_stage_layout(&self) -> Option<StageLayout> {
        if let Some(cur) = self.current_stage_layout() {
            return Some(cur);
        }
        self.last_stage_viewport.map(|viewport| StageLayout {
            viewport,
            backdrop_texture: self.last_stage_backdrop_texture.clone(),
            border_color: self.last_stage_border_color,
            border_width: self.last_stage_border_width,
        })
    }

    /// 预留顶部物理像素区域（供无边框自绘标题栏独占），游戏画布（场景/立绘/CG/UI/故障视频/CRT）
    /// 将严格映射到 `[0, inset_px, target_w, target_h - inset_px]`，绝不被顶栏压住或裁切。
    pub fn set_content_top_inset_px(&mut self, inset_px: f32) {
        self.content_top_inset_px = if inset_px.is_finite() {
            inset_px.max(0.0)
        } else {
            0.0
        };
    }

    pub fn content_top_inset_px(&self) -> f32 {
        self.content_top_inset_px
    }

    /// 设置在顶部预留区域 `[0, 0, target_w, inset_px]` 内独立绘制（且不受 CRT 扫描线影响）的顶栏 UI 指令。
    pub fn set_top_bar_commands(
        &mut self,
        commands: Vec<UiDrawCommand>,
        bar_virtual_size: [f32; 2],
    ) {
        self.top_bar_commands = commands;
        if bar_virtual_size[0].is_finite()
            && bar_virtual_size[1].is_finite()
            && bar_virtual_size[0] > 0.0
            && bar_virtual_size[1] > 0.0
        {
            self.top_bar_virtual_size = bar_virtual_size;
        }
    }

    pub fn clear_top_bar_commands(&mut self) {
        self.top_bar_commands.clear();
    }

    fn effective_content_top_inset_px(&self, target_h: f32) -> f32 {
        if self.content_top_inset_px > 0.0 {
            self.content_top_inset_px.clamp(0.0, (target_h - 1.0).max(0.0))
        } else {
            0.0
        }
    }

    fn content_scissor_rect(&self, target_w: u32, target_h: u32) -> [u32; 4] {
        let tw = target_w.max(1);
        let th = target_h.max(1);
        let inset_y = self
            .effective_content_top_inset_px(th as f32)
            .round()
            .clamp(0.0, (th.saturating_sub(1)) as f32) as u32;
        [0, inset_y, tw, th.saturating_sub(inset_y).max(1)]
    }

    /// 返回当前游戏内容区在物理目标缓冲中的矩形 `[x, y, w, h]`（供宿主做鼠标坐标反算）。
    pub fn content_viewport_rect(&self, target_w: u32, target_h: u32) -> [f32; 4] {
        let tw = target_w.max(1) as f32;
        let th = target_h.max(1) as f32;
        let inset = self.effective_content_top_inset_px(th);
        [0.0, inset, tw, (th - inset).max(1.0)]
    }

    /// 将窗口客户区物理像素 `(px, py)` 映射到统一 UI 虚拟坐标系：
    /// - 独立顶栏区（`inset_px > 0 && py < inset_px`）：按 `top_bar_virtual_size` 映射到 `[0..bw, -bh..0)`；
    /// - 游戏内容区（`py >= inset_px` 或无顶栏）：按 `ui_viewport_transform` 映射到 `[0..vw, 0..vh]`。
    pub fn physical_to_ui_virtual(&self, target_w: u32, target_h: u32, px: f32, py: f32) -> (f32, f32) {
        let tw = target_w.max(1) as f32;
        let th = target_h.max(1) as f32;
        let inset = self.effective_content_top_inset_px(th);
        if inset > 0.0 && py < inset {
            let [bw, bh] = self.top_bar_virtual_size;
            let vx = (px / tw) * bw;
            let vy = (py / inset) * bh - bh;
            return (vx, vy);
        }
        self.ui_viewport_transform(target_w, target_h)
            .physical_to_virtual(px, py)
    }

    /// 设置全局最顶层 CRT 扫描线覆层参数。
    pub fn set_crt_overlay(&mut self, params: CrtOverlayParams) {
        self.crt_overlay = params;
    }

    pub fn crt_overlay(&self) -> &CrtOverlayParams {
        &self.crt_overlay
    }

    /// 设置 CRT 覆层的顶部保护留白（虚拟画布像素，用于非全屏窗口态避开自定义标题栏）。
    pub fn set_crt_top_inset(&mut self, top_inset: f32) {
        self.crt_top_inset = if top_inset.is_finite() {
            top_inset.max(0.0)
        } else {
            0.0
        };
    }

    pub fn viewport_fit(&self) -> ViewportFit {
        self.viewport_fit
    }

    pub fn scene_viewport_transform(&self, w: u32, h: u32) -> ViewportTransform {
        let [vw, vh] = self.virtual_canvas_size;
        let [rx, ry, rw, rh] = self.content_viewport_rect(w, h);
        // 启用画中画舞台时，场景与 UI 共用同一虚拟画布投影，确保舞台框与 UI 挂件像素级重合
        let fit = if self.stage_viewport.is_some() {
            self.viewport_fit.ui_fit()
        } else {
            self.viewport_fit.scene_fit()
        };
        ViewportTransform::compute_with_canvas_in_rect(
            w.max(1) as f32,
            h.max(1) as f32,
            rx,
            ry,
            rw,
            rh,
            vw,
            vh,
            fit,
        )
    }

    pub fn ui_viewport_transform(&self, w: u32, h: u32) -> ViewportTransform {
        let [vw, vh] = self.virtual_canvas_size;
        let [rx, ry, rw, rh] = self.content_viewport_rect(w, h);
        ViewportTransform::compute_with_canvas_in_rect(
            w.max(1) as f32,
            h.max(1) as f32,
            rx,
            ry,
            rw,
            rh,
            vw,
            vh,
            self.viewport_fit.ui_fit(),
        )
    }

    pub fn current_viewport_transform(&self, w: u32, h: u32) -> ViewportTransform {
        self.ui_viewport_transform(w, h)
    }

    /// 切换当前活跃字形图集槽位（`0` = 主界面/启动器，`1` = 嵌入式离屏游戏视口），彻底避免双 `TextEngine` 互相覆盖字形。
    pub fn set_active_glyph_atlas(&mut self, slot: u32) {
        if slot != 0 {
            let mut extras = self.extra_glyph_atlases.borrow_mut();
            extras.entry(slot).or_insert_with(|| GlyphAtlasSlot {
                tex: create_empty_r8_texture(
                    &self.device,
                    GLYPH_ATLAS_INIT_SIZE,
                    GLYPH_ATLAS_INIT_SIZE,
                    &format!("glyph_atlas_{slot}_r8"),
                ),
                is_r8: true,
            });
        }
        self.active_glyph_atlas_slot = slot;
    }

    fn active_glyph_atlas_info(&self) -> ActiveGlyphAtlasInfo {
        if self.active_glyph_atlas_slot == 0 {
            let slot = self.glyph_atlas.borrow();
            ActiveGlyphAtlasInfo {
                id: slot.tex.id,
                view: slot.tex.view.clone(),
                width: slot.tex.width,
                height: slot.tex.height,
                is_r8: slot.is_r8,
            }
        } else {
            let extras = self.extra_glyph_atlases.borrow();
            if let Some(slot) = extras.get(&self.active_glyph_atlas_slot) {
                ActiveGlyphAtlasInfo {
                    id: slot.tex.id,
                    view: slot.tex.view.clone(),
                    width: slot.tex.width,
                    height: slot.tex.height,
                    is_r8: slot.is_r8,
                }
            } else {
                drop(extras);
                let slot = self.glyph_atlas.borrow();
                ActiveGlyphAtlasInfo {
                    id: slot.tex.id,
                    view: slot.tex.view.clone(),
                    width: slot.tex.width,
                    height: slot.tex.height,
                    is_r8: slot.is_r8,
                }
            }
        }
    }

    /// 局部更新字形图集（由 `saki_ui_native` 的 `parley`+`swash` 字体缓存调用）。
    /// 默认以 `1024×1024` `R8Unorm`（1 MB）起步、提取 Alpha 通道上传，越界时 GPU 拷贝自动扩容至 `2048×2048`（4 MB）；
    /// 若上传块确实包含彩色字形像素，则自动升级为 `Rgba8Unorm` 并迁移已有字形，确保彩色 Emoji 零退化。
    pub fn update_glyph_atlas_region(&self, x: u32, y: u32, w: u32, h: u32, rgba: &[u8]) {
        let pixel_count = (w as usize).saturating_mul(h as usize);
        let needed_rgba = pixel_count.saturating_mul(4);
        if w == 0 || h == 0 || rgba.len() < needed_rgba {
            return;
        }
        let rgba = &rgba[..needed_rgba];
        let has_color = rgba
            .chunks_exact(4)
            .any(|px| px[3] > 0 && (px[0] != 255 || px[1] != 255 || px[2] != 255));

        let req_w = x.saturating_add(w).min(GLYPH_ATLAS_LOGICAL_SIZE);
        let req_h = y.saturating_add(h).min(GLYPH_ATLAS_LOGICAL_SIZE);
        if x >= GLYPH_ATLAS_LOGICAL_SIZE || y >= GLYPH_ATLAS_LOGICAL_SIZE {
            return;
        }
        let clipped_w = w.min(GLYPH_ATLAS_LOGICAL_SIZE - x);
        let clipped_h = h.min(GLYPH_ATLAS_LOGICAL_SIZE - y);
        if clipped_w == 0 || clipped_h == 0 {
            return;
        }

        let upgrade_and_write = |slot: &mut GlyphAtlasSlot, label_prefix: &str| {
            let need_w = if req_w > slot.tex.width {
                GLYPH_ATLAS_LOGICAL_SIZE
            } else {
                slot.tex.width
            };
            let need_h = if req_h > slot.tex.height {
                GLYPH_ATLAS_LOGICAL_SIZE
            } else {
                slot.tex.height
            };

            if slot.is_r8 && !has_color {
                // 单色 R8 路径：越界时按需 GPU 拷贝扩容 1024 -> 2048
                if need_w > slot.tex.width || need_h > slot.tex.height {
                    let old_w = slot.tex.width;
                    let old_h = slot.tex.height;
                    let old_id = slot.tex.id;
                    let new_tex = create_empty_r8_texture(
                        &self.device,
                        need_w,
                        need_h,
                        &format!("{label_prefix}_r8"),
                    );
                    let mut encoder =
                        self.device
                            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some("glyph_atlas_r8_grow"),
                            });
                    encoder.copy_texture_to_texture(
                        slot.tex.texture.as_image_copy(),
                        new_tex.texture.as_image_copy(),
                        wgpu::Extent3d {
                            width: old_w,
                            height: old_h,
                            depth_or_array_layers: 1,
                        },
                    );
                    self.queue.submit(Some(encoder.finish()));
                    self.gpu_cache.borrow_mut().evict_tex_id(old_id);
                    slot.tex = new_tex;
                }

                let mut alpha = Vec::with_capacity((clipped_w * clipped_h) as usize);
                for row in 0..clipped_h as usize {
                    let row_start = row * (w as usize) * 4;
                    for col in 0..clipped_w as usize {
                        alpha.push(rgba[row_start + col * 4 + 3]);
                    }
                }
                self.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &slot.tex.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d { x, y, z: 0 },
                        aspect: wgpu::TextureAspect::All,
                    },
                    &alpha,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(clipped_w),
                        rows_per_image: Some(clipped_h),
                    },
                    wgpu::Extent3d {
                        width: clipped_w,
                        height: clipped_h,
                        depth_or_array_layers: 1,
                    },
                );
                return;
            }

            if slot.is_r8 && has_color {
                // 首次遇到彩色字形：将旧 R8 单色字形无缝迁移至 Rgba8Unorm 纹理，保证彩色 Emoji 与既有文字零退化
                let old_w = slot.tex.width;
                let old_h = slot.tex.height;
                let old_id = slot.tex.id;
                let target_w = need_w.max(old_w);
                let target_h = need_h.max(old_h);
                let new_tex = create_empty_rgba_texture(
                    &self.device,
                    target_w,
                    target_h,
                    &format!("{label_prefix}_rgba"),
                );

                #[cfg(not(target_arch = "wasm32"))]
                {
                    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
                    let padded_bpr = old_w.div_ceil(align) * align;
                    let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("glyph_r8_migrate_readback"),
                        size: (padded_bpr as u64) * (old_h as u64),
                        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                        mapped_at_creation: false,
                    });
                    let mut encoder =
                        self.device
                            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some("glyph_r8_to_rgba_readback"),
                            });
                    encoder.copy_texture_to_buffer(
                        slot.tex.texture.as_image_copy(),
                        wgpu::TexelCopyBufferInfo {
                            buffer: &readback,
                            layout: wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(padded_bpr),
                                rows_per_image: Some(old_h),
                            },
                        },
                        wgpu::Extent3d {
                            width: old_w,
                            height: old_h,
                            depth_or_array_layers: 1,
                        },
                    );
                    self.queue.submit(Some(encoder.finish()));
                    let slice = readback.slice(..);
                    let (tx, rx) = std::sync::mpsc::channel();
                    slice.map_async(wgpu::MapMode::Read, move |res| {
                        let _ = tx.send(res);
                    });
                    let _ = self.device.poll(wgpu::PollType::Wait {
                        submission_index: None,
                        timeout: None,
                    });
                    if matches!(rx.recv(), Ok(Ok(()))) {
                        let mapped = slice.get_mapped_range();
                        let mut migrated = Vec::with_capacity((old_w * old_h * 4) as usize);
                        for row in 0..old_h as usize {
                            let start = row * padded_bpr as usize;
                            for &cov in &mapped[start..start + old_w as usize] {
                                migrated.extend_from_slice(&[255, 255, 255, cov]);
                            }
                        }
                        drop(mapped);
                        readback.unmap();
                        self.queue.write_texture(
                            wgpu::TexelCopyTextureInfo {
                                texture: &new_tex.texture,
                                mip_level: 0,
                                origin: wgpu::Origin3d::ZERO,
                                aspect: wgpu::TextureAspect::All,
                            },
                            &migrated,
                            wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(old_w * 4),
                                rows_per_image: Some(old_h),
                            },
                            wgpu::Extent3d {
                                width: old_w,
                                height: old_h,
                                depth_or_array_layers: 1,
                            },
                        );
                    }
                }

                self.gpu_cache.borrow_mut().evict_tex_id(old_id);
                slot.tex = new_tex;
                slot.is_r8 = false;
            } else if need_w > slot.tex.width || need_h > slot.tex.height {
                // RGBA8 路径按需扩容
                let old_w = slot.tex.width;
                let old_h = slot.tex.height;
                let old_id = slot.tex.id;
                let new_tex = create_empty_rgba_texture(
                    &self.device,
                    need_w,
                    need_h,
                    &format!("{label_prefix}_rgba"),
                );
                let mut encoder =
                    self.device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("glyph_atlas_rgba_grow"),
                        });
                encoder.copy_texture_to_texture(
                    slot.tex.texture.as_image_copy(),
                    new_tex.texture.as_image_copy(),
                    wgpu::Extent3d {
                        width: old_w,
                        height: old_h,
                        depth_or_array_layers: 1,
                    },
                );
                self.queue.submit(Some(encoder.finish()));
                self.gpu_cache.borrow_mut().evict_tex_id(old_id);
                slot.tex = new_tex;
            }

            // RGBA8 写入
            let upload_bytes: std::borrow::Cow<'_, [u8]> = if clipped_w == w && clipped_h == h {
                std::borrow::Cow::Borrowed(rgba)
            } else {
                let mut cropped = Vec::with_capacity((clipped_w * clipped_h * 4) as usize);
                for row in 0..clipped_h as usize {
                    let s = row * (w as usize) * 4;
                    cropped.extend_from_slice(&rgba[s..s + (clipped_w as usize) * 4]);
                }
                std::borrow::Cow::Owned(cropped)
            };
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &slot.tex.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                &upload_bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(clipped_w * 4),
                    rows_per_image: Some(clipped_h),
                },
                wgpu::Extent3d {
                    width: clipped_w,
                    height: clipped_h,
                    depth_or_array_layers: 1,
                },
            );
        };

        if self.active_glyph_atlas_slot == 0 {
            let mut slot = self.glyph_atlas.borrow_mut();
            upgrade_and_write(&mut slot, "glyph_atlas");
        } else {
            let mut extras = self.extra_glyph_atlases.borrow_mut();
            if let Some(slot) = extras.get_mut(&self.active_glyph_atlas_slot) {
                let label = format!("glyph_atlas_{}", self.active_glyph_atlas_slot);
                upgrade_and_write(slot, &label);
            } else {
                drop(extras);
                let mut slot = self.glyph_atlas.borrow_mut();
                upgrade_and_write(&mut slot, "glyph_atlas");
            }
        }
    }

    fn generate_mipmaps(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        mip_levels: u32,
        is_surface_format: bool,
    ) {
        if mip_levels <= 1 {
            return;
        }
        let pipeline = if is_surface_format {
            &self.mip_pipeline_surface
        } else {
            &self.mip_pipeline_rgba
        };
        for level in 1..mip_levels {
            let src_view = texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("mip_src"),
                base_mip_level: level - 1,
                mip_level_count: Some(1),
                ..Default::default()
            });
            let dst_view = texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("mip_dst"),
                base_mip_level: level,
                mip_level_count: Some(1),
                ..Default::default()
            });
            let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("mip_bg"),
                layout: &self.mip_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&src_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                    },
                ],
            });
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("mip_gen_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &dst_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rpass.set_pipeline(pipeline);
            rpass.set_bind_group(0, &bg, &[]);
            rpass.draw(0..3, 0..1);
        }
    }

    pub fn upload_named_rgba(&mut self, key: TextureKey, width: u32, height: u32, rgba: &[u8]) {
        let mut premul = rgba.to_vec();
        premultiply_rgba_in_place(&mut premul);
        self.upload_premultiplied_rgba(key, width, height, &premul);
    }

    pub fn upload_premultiplied_rgba(
        &mut self,
        key: TextureKey,
        width: u32,
        height: u32,
        premul_rgba: &[u8],
    ) {
        let key = key.normalized();
        let max_dim = self.device.limits().max_texture_dimension_2d.max(2048);
        let (final_w, final_h, resized_buf);
        let upload_bytes: &[u8] = if width > max_dim || height > max_dim {
            let scale = (max_dim as f32) / (width.max(height) as f32);
            let nw = ((width as f32) * scale).round().max(1.0) as u32;
            let nh = ((height as f32) * scale).round().max(1.0) as u32;
            if let Some(src_img) = image::RgbaImage::from_raw(width, height, premul_rgba.to_vec()) {
                resized_buf = image::imageops::resize(
                    &src_img,
                    nw,
                    nh,
                    image::imageops::FilterType::Triangle,
                )
                .into_raw();
                final_w = nw;
                final_h = nh;
                &resized_buf
            } else {
                final_w = width;
                final_h = height;
                premul_rgba
            }
        } else {
            final_w = width;
            final_h = height;
            premul_rgba
        };
        let mips = if self.nearest_sampling {
            1
        } else {
            match &key {
                TextureKey::AssetThumb { .. } | TextureKey::Named(_) => 1,
                // 烘焙 UI 皮肤仅在 1x~2x 比例显示，最多 2 级 mipmap 即可兼顾锐度与显存
                TextureKey::FilePath(_) => calc_mip_levels(final_w, final_h).min(2),
                _ => calc_mip_levels(final_w, final_h),
            }
        };
        let mut tex = upload_premultiplied_rgba_texture_with_mips(
            &self.device,
            &self.queue,
            final_w,
            final_h,
            mips,
            upload_bytes,
            "premul_rgba",
        );
        if tex.mip_levels > 1 {
            let mut enc = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("upload_mipgen"),
                });
            self.generate_mipmaps(&mut enc, &tex.texture, tex.mip_levels, false);
            self.queue.submit(Some(enc.finish()));
        }
        tex.last_used = self.frame_tick;
        self.bytes_churned_since_trim = self.bytes_churned_since_trim.saturating_add(tex.bytes);
        self.prefetch_queued.remove(&key);
        self.prefetch_failed.remove(&key);
        if self
            .gaussian_blur_cache_key
            .as_ref()
            .is_some_and(|(k, _)| *k == key)
        {
            self.gaussian_blur_cache_key = None;
        }
        if let Some(old) = self.textures.insert(key, tex) {
            self.gpu_cache.borrow_mut().evict_tex_id(old.id);
        }
    }

    /// 注册流式动图（仅创建 **1 张**可复写 GPU 纹理并上传第 0 帧，后台异步逐帧预解下一帧，
    /// 彻底消除百帧 GIF 全帧展开导致的数百 MB 显存/内存爆炸与主线程冻屏）。
    fn upload_streaming_animated(&mut self, key: TextureKey, init: StreamingAnimatedInit) {
        let key = key.normalized();
        let max_gpu_dim = self.device.limits().max_texture_dimension_2d.max(2048);
        let (out_w, out_h, first_bytes): (u32, u32, Vec<u8>) =
            if init.width > max_gpu_dim || init.height > max_gpu_dim {
                let scale = (max_gpu_dim as f32) / (init.width.max(init.height) as f32);
                let nw = ((init.width as f32) * scale).round().max(1.0) as u32;
                let nh = ((init.height as f32) * scale).round().max(1.0) as u32;
                if let Some(src_img) =
                    image::RgbaImage::from_raw(init.width, init.height, init.first_frame_premul)
                {
                    let resized = image::imageops::resize(
                        &src_img,
                        nw,
                        nh,
                        image::imageops::FilterType::Triangle,
                    )
                    .into_raw();
                    (nw, nh, resized)
                } else {
                    return;
                }
            } else {
                (init.width.max(1), init.height.max(1), init.first_frame_premul)
            };

        let gpu_tex = upload_premultiplied_rgba_texture_with_mips(
            &self.device,
            &self.queue,
            out_w,
            out_h,
            1,
            &first_bytes,
            "anim_stream_tex",
        );
        let frame_count = init.frame_end_ms.len().max(1);
        let prefetch_next = if frame_count > 1 { 1 } else { 0 };
        let compressed_len = init.compressed_bytes.len() as u64;
        // 精确记账：单张 GPU 纹理 + 压缩字节 + 后台解码器单画布/单预解槽工作缓冲
        let single_frame_bytes = (out_w as u64)
            .saturating_mul(out_h as u64)
            .saturating_mul(4);
        let accounted_bytes = gpu_tex
            .bytes
            .saturating_add(compressed_len)
            .saturating_add(single_frame_bytes.saturating_mul(2));

        #[cfg(not(target_arch = "wasm32"))]
        let source = {
            let pool = self.anim_stream_pool.get_or_insert_with(AnimStreamPool::new);
            let (stream_id, drop_guard) = pool.register(
                Arc::clone(&init.compressed_bytes),
                init.max_dim,
                max_gpu_dim,
                prefetch_next,
            );
            AnimatedSource::Streaming {
                stream_id,
                _drop_guard: drop_guard,
                compressed_bytes: init.compressed_bytes,
                max_dim: init.max_dim,
                max_gpu_dim,
                ready_slot: None,
                in_flight_target: Some(prefetch_next),
            }
        };
        #[cfg(target_arch = "wasm32")]
        let source = {
            let decoder = StreamingAnimationDecoder::from_bytes_reset(
                Arc::clone(&init.compressed_bytes),
                init.max_dim,
            )
            .ok()
            .flatten();
            AnimatedSource::Streaming {
                decoder,
                compressed_bytes: init.compressed_bytes,
                max_dim: init.max_dim,
                max_gpu_dim,
                ready_slot: None,
                in_flight_target: None,
            }
        };

        self.bytes_churned_since_trim = self
            .bytes_churned_since_trim
            .saturating_add(accounted_bytes);
        self.prefetch_queued.remove(&key);
        self.prefetch_failed.remove(&key);
        if let Some(old) = self.textures.remove(&key) {
            self.gpu_cache.borrow_mut().evict_tex_id(old.id);
        }
        if self
            .gaussian_blur_cache_key
            .as_ref()
            .is_some_and(|(k, _)| *k == key)
        {
            self.gaussian_blur_cache_key = None;
        }
        if let Some(old) = self.animated_textures.insert(
            key,
            AnimatedTexture {
                width: out_w,
                height: out_h,
                gpu_tex,
                frame_end_ms: init.frame_end_ms,
                total_duration_ms: init.total_duration_ms.max(16),
                displayed_frame_idx: 0,
                bytes: accounted_bytes,
                last_used: self.frame_tick,
                source,
            },
        ) {
            self.gpu_cache.borrow_mut().evict_tex_id(old.gpu_tex.id);
        }
    }

    fn upload_animated_premultiplied(&mut self, key: TextureKey, anim: AnimatedRgbaFrames) {
        let key = key.normalized();
        let max_dim = self.device.limits().max_texture_dimension_2d.max(2048);
        let mut frames_premul = Vec::with_capacity(anim.frames.len());
        let mut frame_end_ms = Vec::with_capacity(anim.frames.len());
        let mut cpu_bytes = 0u64;
        let mut accum_ms = 0u64;
        let mut out_w = anim.width.max(1);
        let mut out_h = anim.height.max(1);

        for frame in &anim.frames {
            let (fw, fh, rgba_vec) = if frame.width > max_dim || frame.height > max_dim {
                let scale = (max_dim as f32) / (frame.width.max(frame.height) as f32);
                let nw = ((frame.width as f32) * scale).round().max(1.0) as u32;
                let nh = ((frame.height as f32) * scale).round().max(1.0) as u32;
                if let Some(src_img) =
                    image::RgbaImage::from_raw(frame.width, frame.height, frame.rgba.clone())
                {
                    let resized = image::imageops::resize(
                        &src_img,
                        nw,
                        nh,
                        image::imageops::FilterType::Triangle,
                    )
                    .into_raw();
                    (nw, nh, resized)
                } else {
                    (frame.width, frame.height, frame.rgba.clone())
                }
            } else {
                (frame.width, frame.height, frame.rgba.clone())
            };
            if frames_premul.is_empty() {
                out_w = fw.max(1);
                out_h = fh.max(1);
            }
            cpu_bytes = cpu_bytes.saturating_add(rgba_vec.len() as u64);
            accum_ms = accum_ms.saturating_add(frame.delay_ms.max(16) as u64);
            frames_premul.push(rgba_vec);
            frame_end_ms.push(accum_ms);
        }
        if frames_premul.is_empty() {
            return;
        }
        // 统一仅创建 1 张可复写 GPU 纹理，不再为每帧分配独立 GPU 纹理
        let gpu_tex = upload_premultiplied_rgba_texture_with_mips(
            &self.device,
            &self.queue,
            out_w,
            out_h,
            1,
            &frames_premul[0],
            "anim_gif_single_tex",
        );
        let total_bytes = gpu_tex.bytes.saturating_add(cpu_bytes);
        self.bytes_churned_since_trim = self.bytes_churned_since_trim.saturating_add(total_bytes);
        self.prefetch_queued.remove(&key);
        self.prefetch_failed.remove(&key);
        if let Some(old) = self.textures.remove(&key) {
            self.gpu_cache.borrow_mut().evict_tex_id(old.id);
        }
        if self
            .gaussian_blur_cache_key
            .as_ref()
            .is_some_and(|(k, _)| *k == key)
        {
            self.gaussian_blur_cache_key = None;
        }
        if let Some(old) = self.animated_textures.insert(
            key,
            AnimatedTexture {
                width: out_w,
                height: out_h,
                gpu_tex,
                frame_end_ms,
                total_duration_ms: accum_ms.max(16),
                displayed_frame_idx: 0,
                bytes: total_bytes,
                last_used: self.frame_tick,
                source: AnimatedSource::Predecoded { frames_premul },
            },
        ) {
            self.gpu_cache.borrow_mut().evict_tex_id(old.gpu_tex.id);
        }
    }

    /// 推进所有活跃动图纹理到目标时间戳：
    /// 1. 非阻塞回收后台线程预解完成的下一帧写入单槽缓冲；
    /// 2. 命中目标帧时以轻量 `queue.write_texture` 复写同一张 GPU 纹理并提前触发下一帧后台预解；
    /// 3. 未命中时不阻塞主线程，派发后台跳帧解码请求。
    fn advance_animated_textures(
        &mut self,
        global_elapsed_ms: u64,
        anim_overrides: &HashMap<TextureKey, (u64, bool)>,
    ) {
        if self.animated_textures.is_empty() {
            return;
        }

        // 1. 先排空后台流式解码池产出的帧，落入对应动图的单槽 `ready_slot`
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(pool) = self.anim_stream_pool.as_ref() {
            let mut received: Vec<AnimDecodedFrame> = Vec::new();
            while let Ok(decoded) = pool.result_rx.try_recv() {
                received.push(decoded);
            }
            if !received.is_empty() {
                for decoded in received {
                    for anim in self.animated_textures.values_mut() {
                        if let AnimatedSource::Streaming {
                            stream_id,
                            ready_slot,
                            in_flight_target,
                            ..
                        } = &mut anim.source
                        {
                            if *stream_id == decoded.stream_id {
                                if *in_flight_target == Some(decoded.frame_idx) {
                                    *in_flight_target = None;
                                }
                                *ready_slot = Some((decoded.frame_idx, decoded.premul_rgba));
                                break;
                            }
                        }
                    }
                }
            }
        }

        // 2. 按需复写单张 GPU 纹理并派发下一帧后台预解
        let frame_tick = self.frame_tick;
        let queue = &self.queue;
        #[cfg(not(target_arch = "wasm32"))]
        let mut pending_requests: Vec<(u64, usize)> = Vec::new();

        for (key, anim) in self.animated_textures.iter_mut() {
            let override_spec = anim_overrides.get(key).copied();
            // 仅推进近期使用过或本帧显式引用的动图，闲置动图零后台解码开销
            let recently_used = override_spec.is_some()
                || frame_tick.saturating_sub(anim.last_used) <= 4;
            if !recently_used {
                continue;
            }
            let frame_count = anim.frame_count();
            if frame_count <= 1 {
                continue;
            }
            let (target_idx, loop_play) = match override_spec {
                Some((ms, true)) => (anim.frame_index_at_ms(ms), true),
                Some((ms, false)) => (anim.frame_index_clamped_ms(ms), false),
                None => (anim.frame_index_at_ms(global_elapsed_ms), true),
            };
            let next_prefetch_idx = if loop_play {
                (target_idx + 1) % frame_count
            } else {
                (target_idx + 1).min(frame_count - 1)
            };

            let mut upload_rgba: Option<Vec<u8>> = None;
            match &mut anim.source {
                AnimatedSource::Predecoded { frames_premul } => {
                    if target_idx != anim.displayed_frame_idx {
                        upload_rgba = frames_premul.get(target_idx).cloned();
                    }
                }
                AnimatedSource::Streaming {
                    #[cfg(not(target_arch = "wasm32"))]
                    stream_id,
                    #[cfg(target_arch = "wasm32")]
                    decoder,
                    #[cfg(target_arch = "wasm32")]
                    max_gpu_dim,
                    ready_slot,
                    in_flight_target,
                    ..
                } => {
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        let sid = *stream_id;
                        if target_idx != anim.displayed_frame_idx {
                            if ready_slot
                                .as_ref()
                                .is_some_and(|(idx, _)| *idx == target_idx)
                            {
                                let (_, rgba) = ready_slot.take().unwrap();
                                upload_rgba = Some(rgba);
                                if next_prefetch_idx != target_idx
                                    && *in_flight_target != Some(next_prefetch_idx)
                                {
                                    *in_flight_target = Some(next_prefetch_idx);
                                    pending_requests.push((sid, next_prefetch_idx));
                                }
                            } else if *in_flight_target != Some(target_idx) {
                                *in_flight_target = Some(target_idx);
                                pending_requests.push((sid, target_idx));
                            }
                        } else if ready_slot.is_none()
                            && in_flight_target.is_none()
                            && next_prefetch_idx != anim.displayed_frame_idx
                        {
                            *in_flight_target = Some(next_prefetch_idx);
                            pending_requests.push((sid, next_prefetch_idx));
                        }
                    }
                    #[cfg(target_arch = "wasm32")]
                    {
                        let _ = (ready_slot, in_flight_target, next_prefetch_idx);
                        if target_idx != anim.displayed_frame_idx {
                            if let Some(dec) = decoder.as_mut() {
                                if let Ok(mut frame) = dec.seek_to_frame_premultiplied(target_idx) {
                                    let max_gpu = *max_gpu_dim;
                                    if max_gpu > 0
                                        && (frame.width > max_gpu || frame.height > max_gpu)
                                    {
                                        let scale = (max_gpu as f32)
                                            / (frame.width.max(frame.height) as f32);
                                        let nw =
                                            ((frame.width as f32) * scale).round().max(1.0) as u32;
                                        let nh =
                                            ((frame.height as f32) * scale).round().max(1.0) as u32;
                                        if let Some(src_img) = image::RgbaImage::from_raw(
                                            frame.width,
                                            frame.height,
                                            std::mem::take(&mut frame.rgba),
                                        ) {
                                            frame.rgba = image::imageops::resize(
                                                &src_img,
                                                nw,
                                                nh,
                                                image::imageops::FilterType::Triangle,
                                            )
                                            .into_raw();
                                        }
                                    }
                                    upload_rgba = Some(frame.rgba);
                                }
                            }
                        }
                    }
                }
            }
            if let Some(rgba) = upload_rgba {
                anim.write_frame_to_gpu(queue, target_idx, &rgba);
            }
        }

        #[cfg(not(target_arch = "wasm32"))]
        if let Some(pool) = self.anim_stream_pool.as_ref() {
            for (sid, target) in pending_requests {
                pool.request_frame(sid, target);
            }
        }
    }

    /// 将指定动图同步推进到给定时间戳对应的帧（供离屏截图与单测精确验证某一时刻帧内容）。
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(dead_code)]
    fn sync_animated_texture_to_ms(&mut self, key: &TextureKey, elapsed_ms: u64) -> Option<usize> {
        let queue = &self.queue;
        let anim = self.animated_textures.get_mut(key)?;
        let target_idx = anim.frame_index_at_ms(elapsed_ms);
        if target_idx == anim.displayed_frame_idx {
            return Some(target_idx);
        }
        let mut upload_rgba: Option<Vec<u8>> = None;
        match &mut anim.source {
            AnimatedSource::Predecoded { frames_premul } => {
                upload_rgba = frames_premul.get(target_idx).cloned();
            }
            AnimatedSource::Streaming {
                compressed_bytes,
                max_dim,
                max_gpu_dim,
                ready_slot,
                ..
            } => {
                if ready_slot
                    .as_ref()
                    .is_some_and(|(idx, _)| *idx == target_idx)
                {
                    let (_, rgba) = ready_slot.take().unwrap();
                    upload_rgba = Some(rgba);
                } else if let Ok(Some(mut dec)) =
                    StreamingAnimationDecoder::from_bytes_reset(Arc::clone(compressed_bytes), *max_dim)
                {
                    if let Ok(mut frame) = dec.seek_to_frame_premultiplied(target_idx) {
                        let max_gpu = *max_gpu_dim;
                        if max_gpu > 0 && (frame.width > max_gpu || frame.height > max_gpu) {
                            let scale = (max_gpu as f32) / (frame.width.max(frame.height) as f32);
                            let nw = ((frame.width as f32) * scale).round().max(1.0) as u32;
                            let nh = ((frame.height as f32) * scale).round().max(1.0) as u32;
                            if let Some(src_img) = image::RgbaImage::from_raw(
                                frame.width,
                                frame.height,
                                std::mem::take(&mut frame.rgba),
                            ) {
                                frame.rgba = image::imageops::resize(
                                    &src_img,
                                    nw,
                                    nh,
                                    image::imageops::FilterType::Triangle,
                                )
                                .into_raw();
                            }
                        }
                        upload_rgba = Some(frame.rgba);
                    }
                }
            }
        }
        if let Some(rgba) = upload_rgba {
            anim.write_frame_to_gpu(queue, target_idx, &rgba);
        }
        Some(anim.displayed_frame_idx)
    }

    pub fn has_texture(&self, key: &TextureKey) -> bool {
        let key = canonical_texture_key(key);
        self.textures.contains_key(key.as_ref())
            || self.animated_textures.contains_key(key.as_ref())
    }

    pub fn pending_prefetch_count(&self) -> usize {
        self.prefetch_queued.len()
    }

    pub fn has_pending_prefetches(&self) -> bool {
        !self.prefetch_queued.is_empty()
    }

    /// 设置常规纹理缓存显存预算（字节，默认 48 MB，最低 16 MB）。
    pub fn set_texture_budget_bytes(&mut self, bytes: u64) {
        self.texture_budget_bytes = bytes.max(16 * 1024 * 1024);
    }

    /// 估算当前驻留的常规纹理 + 动图帧序列 + 预合成纹理总显存字节数（供性能观测与单测断言）。
    pub fn cached_texture_bytes(&self) -> u64 {
        let tex_bytes: u64 = self.textures.values().map(|t| t.bytes).sum();
        let anim_bytes: u64 = self.animated_textures.values().map(|a| a.bytes).sum();
        let comp_bytes: u64 = self.composites.values().map(|c| c.tex.bytes).sum();
        tex_bytes + anim_bytes + comp_bytes
    }

    fn touch_texture(&mut self, key: &TextureKey) {
        let key = canonical_texture_key(key);
        if let Some(t) = self.textures.get_mut(key.as_ref()) {
            t.last_used = self.frame_tick;
        } else if let Some(a) = self.animated_textures.get_mut(key.as_ref()) {
            a.last_used = self.frame_tick;
        }
    }

    /// 按 LRU 与空闲 TTL 回收超出预算或长期未使用的冷纹理，防止长时游玩或浏览大量 4K CG/立绘或动图表情包时显存膨胀。
    fn evict_textures_over_budget(&mut self) {
        let mut total_bytes: u64 = self.textures.values().map(|t| t.bytes).sum::<u64>()
            + self
                .animated_textures
                .values()
                .map(|a| a.bytes)
                .sum::<u64>();
        if total_bytes > self.texture_budget_bytes {
            let safe_cutoff = self.frame_tick.saturating_sub(2);
            let mut candidates: Vec<(TextureKey, u64, u64, bool)> = self
                .textures
                .iter()
                .filter(|(k, t)| {
                    t.last_used < safe_cutoff
                        && !matches!(k, TextureKey::Named(n) if n == "editor_game_view" || n == "__video_rgba")
                })
                .map(|(k, t)| (k.clone(), t.last_used, t.bytes, false))
                .collect();
            candidates.extend(
                self.animated_textures
                    .iter()
                    .filter(|(_, a)| a.last_used < safe_cutoff)
                    .map(|(k, a)| (k.clone(), a.last_used, a.bytes, true)),
            );
            candidates.sort_by_key(|(_, used, _, _)| *used);
            for (k, _, bytes, is_anim) in candidates {
                if total_bytes <= self.texture_budget_bytes {
                    break;
                }
                let removed_id = if is_anim {
                    self.animated_textures.remove(&k).map(|a| a.gpu_tex.id)
                } else {
                    self.textures.remove(&k).map(|t| t.id)
                };
                if let Some(old_id) = removed_id {
                    self.gpu_cache.borrow_mut().evict_tex_id(old_id);
                    total_bytes = total_bytes.saturating_sub(bytes);
                }
            }
        }
        // 空闲 TTL 主动回收：总纹理+动图超过 24 MB 软阈值时，驱逐连续 240 帧未使用的冷纹理/冷动图
        if total_bytes > SOFT_IDLE_TEXTURE_BUDGET_BYTES {
            let ttl_cutoff = self.frame_tick.saturating_sub(IDLE_TEXTURE_TTL_FRAMES);
            let mut cold_candidates: Vec<(TextureKey, u64, u64, bool)> = self
                .textures
                .iter()
                .filter(|(k, t)| {
                    t.last_used < ttl_cutoff
                        && !matches!(k, TextureKey::Named(n) if n == "editor_game_view" || n == "__video_rgba")
                })
                .map(|(k, t)| (k.clone(), t.last_used, t.bytes, false))
                .collect();
            cold_candidates.extend(
                self.animated_textures
                    .iter()
                    .filter(|(_, a)| a.last_used < ttl_cutoff)
                    .map(|(k, a)| (k.clone(), a.last_used, a.bytes, true)),
            );
            cold_candidates.sort_by_key(|(_, used, _, _)| *used);
            for (k, _, bytes, is_anim) in cold_candidates {
                if total_bytes <= SOFT_IDLE_TEXTURE_BUDGET_BYTES {
                    break;
                }
                let removed_id = if is_anim {
                    self.animated_textures.remove(&k).map(|a| a.gpu_tex.id)
                } else {
                    self.textures.remove(&k).map(|t| t.id)
                };
                if let Some(old_id) = removed_id {
                    self.gpu_cache.borrow_mut().evict_tex_id(old_id);
                    total_bytes = total_bytes.saturating_sub(bytes);
                }
            }
        }
        // 同步控制离屏预合成缓存体积（最多 6 组，超 16MB 时按 LRU 仅清理非本帧活跃的闲置预合成，避免双图溶解帧内互相驱逐抖动）
        let comp_budget: u64 = COMPOSITE_CACHE_BUDGET_BYTES;
        let mut comp_bytes: u64 = self.composites.values().map(|c| c.tex.bytes).sum();
        if comp_bytes > comp_budget && self.composites.len() > 1 {
            let cur_frame = self.frame_tick;
            let mut comp_cands: Vec<(CompositeKey, u64, u64)> = self
                .composites
                .iter()
                .filter(|(_, v)| v.last_frame < cur_frame)
                .map(|(k, v)| (k.clone(), v.last_used, v.tex.bytes))
                .collect();
            comp_cands.sort_by_key(|(_, used, _)| *used);
            for (k, _, b) in comp_cands {
                if comp_bytes <= comp_budget || self.composites.len() <= 1 {
                    break;
                }
                if let Some(old) = self.composites.remove(&k) {
                    self.gpu_cache.borrow_mut().evict_tex_id(old.tex.id);
                    comp_bytes = comp_bytes.saturating_sub(b);
                }
            }
        }
    }

    /// 后台多线程异步解码并预乘磁盘图片纹理（受有界通道背压保护，防止峰值堆内存暴涨）。
    /// 按文件体积升序优先解码（从尾部 pop，故最小的排在末尾；无法获取 metadata 的排在最前最后才弹出）。
    pub fn prefetch_file_textures(&mut self, paths: Vec<String>) {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = paths;
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut todo: Vec<(u64, String)> = Vec::new();
            for p in paths {
                let key = TextureKey::FilePath(p.clone());
                if !self.has_texture(&key)
                    && !self.prefetch_failed.contains(&key)
                    && self.prefetch_queued.insert(key)
                {
                    let sz = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(u64::MAX);
                    todo.push((sz, p));
                }
            }
            if todo.is_empty() {
                return;
            }
            sort_paths_small_first_pop_order(&mut todo);
            let queue = Arc::new(Mutex::new(
                todo.into_iter().map(|(_, p)| p).collect::<Vec<String>>(),
            ));
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2)
                .clamp(1, 3)
                .min(queue.lock().map(|q| q.len()).unwrap_or(1));
            for _ in 0..workers {
                let q = Arc::clone(&queue);
                let tx = self.prefetch_tx.clone();
                let _ = thread::Builder::new()
                    .name("saki-ui-prefetch".into())
                    .spawn(move || {
                        loop {
                            let next = q.lock().ok().and_then(|mut g| g.pop());
                            let Some(path) = next else {
                                break;
                            };
                            let key = TextureKey::FilePath(path.clone());
                            let data = std::fs::read(&path)
                                .ok()
                                .and_then(|bytes| decode_premultiplied_payload(&bytes));
                            if tx.send(DecodedTexture { key, data }).is_err() {
                                break;
                            }
                        }
                    });
            }
        }
    }

    /// 后台异步解码内存 PNG 字节（如存档缩略图），不阻塞主线程。
    pub fn prefetch_png_bytes(&mut self, items: Vec<(TextureKey, Vec<u8>)>) {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = items;
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut todo: Vec<(TextureKey, Vec<u8>)> = Vec::new();
            for (key, bytes) in items {
                if !self.has_texture(&key)
                    && !self.prefetch_failed.contains(&key)
                    && self.prefetch_queued.insert(key.clone())
                {
                    todo.push((key, bytes));
                }
            }
            if todo.is_empty() {
                return;
            }
            let queue = Arc::new(Mutex::new(todo));
            let workers = queue.lock().map(|q| q.len()).unwrap_or(1).min(2);
            for _ in 0..workers {
                let q = Arc::clone(&queue);
                let tx = self.prefetch_tx.clone();
                let _ = thread::Builder::new()
                    .name("saki-thumb-prefetch".into())
                    .spawn(move || {
                        loop {
                            let next = q.lock().ok().and_then(|mut g| g.pop());
                            let Some((key, bytes)) = next else {
                                break;
                            };
                            let data = decode_premultiplied_payload(&bytes);
                            let _ = tx.send(DecodedTexture { key, data });
                        }
                    });
            }
        }
    }

    /// 后台异步解码并预乘游戏内场景素材（背景 / 立绘 / 4K CG 前瞻预热 / GIF 动图）。
    /// 按资源字节体积升序优先解码（未知长度的资源排在最后），避免大图阻塞首屏小图标。
    pub fn prefetch_asset_textures(&mut self, store: Arc<dyn AssetStore>, rel_paths: Vec<String>) {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (store, rel_paths);
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut todo: Vec<(u64, String)> = Vec::new();
            for raw_rel in rel_paths {
                let rel = saki_assets::normalize_logical_asset_path(&raw_rel);
                if rel.is_empty() {
                    continue;
                }
                let key = TextureKey::Asset(rel.clone());
                if !self.has_texture(&key)
                    && !self.prefetch_failed.contains(&key)
                    && self.prefetch_queued.insert(key)
                {
                    let sz = saki_assets::expand_asset_path_candidates(&rel, &[])
                        .into_iter()
                        .find_map(|cand| {
                            store.byte_len(&cand).or_else(|| {
                                store
                                    .resolve_disk_path(&cand)
                                    .and_then(|p| std::fs::metadata(p).ok().map(|m| m.len()))
                            })
                        })
                        .unwrap_or(u64::MAX);
                    todo.push((sz, rel));
                }
            }
            if todo.is_empty() {
                return;
            }
            sort_paths_small_first_pop_order(&mut todo);
            let queue = Arc::new(Mutex::new(
                todo.into_iter().map(|(_, rel)| rel).collect::<Vec<String>>(),
            ));
            let workers = queue.lock().map(|q| q.len()).unwrap_or(1).min(2);
            for _ in 0..workers {
                let q = Arc::clone(&queue);
                let st = Arc::clone(&store);
                let tx = self.prefetch_tx.clone();
                let _ = thread::Builder::new()
                    .name("saki-scene-prefetch".into())
                    .spawn(move || {
                        loop {
                            let next = q.lock().ok().and_then(|mut g| g.pop());
                            let Some(rel) = next else {
                                break;
                            };
                            let key = TextureKey::Asset(rel.clone());
                            let data =
                                saki_assets::read_asset_bytes_resolved(st.as_ref(), &rel, &[])
                                    .and_then(|(_, b)| decode_premultiplied_payload(&b));
                            let _ = tx.send(DecodedTexture { key, data });
                        }
                    });
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn enqueue_thumb_job(&mut self, job: ThumbJob) {
        let tx = self.prefetch_tx.clone();
        let pool = self
            .thumb_pool
            .get_or_insert_with(|| ThumbWorkerPool::new(tx));
        pool.push(job);
    }

    /// 严格非阻塞请求本地磁盘图片缩略图（支持静图与 GIF/WebP 动图降采样）。
    /// 若已上传 GPU 则立即更新 LRU 并返回 `Some(key)`；否则入队后台异步解码并立刻返回 `None`。
    pub fn request_file_thumbnail_async(&mut self, path: &str, max_dim: u32) -> Option<TextureKey> {
        let key = file_thumbnail_key(path, max_dim);
        let clamped_dim = match &key {
            TextureKey::AssetThumb { max_dim, .. } => *max_dim,
            _ => max_dim.clamp(32, 1024),
        };
        if !self.has_texture(&key) {
            self.pump_prefetched_textures_budget(2.0);
        }
        if self.has_texture(&key) {
            self.touch_texture(&key);
            return Some(key);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if !self.prefetch_failed.contains(&key) && self.prefetch_queued.insert(key) {
                self.enqueue_thumb_job(ThumbJob::File {
                    path: path.to_string(),
                    max_dim: clamped_dim,
                });
            }
        }
        None
    }

    /// 严格非阻塞请求游戏逻辑资产缩略图（支持静图与 GIF/WebP 动图降采样）。
    /// 若已上传 GPU 则立即更新 LRU 并返回 `Some(key)`；否则入队后台异步解码并立刻返回 `None`。
    pub fn request_asset_thumbnail_async(
        &mut self,
        store: Arc<dyn AssetStore>,
        rel_path: &str,
        max_dim: u32,
    ) -> Option<TextureKey> {
        let norm = saki_assets::normalize_logical_asset_path(rel_path);
        if norm.is_empty() {
            return None;
        }
        let key = asset_thumbnail_key(&norm, max_dim);
        let clamped_dim = match &key {
            TextureKey::AssetThumb { max_dim, .. } => *max_dim,
            _ => max_dim.clamp(32, 1024),
        };
        if !self.has_texture(&key) {
            self.pump_prefetched_textures_budget(2.0);
        }
        if self.has_texture(&key) {
            self.touch_texture(&key);
            return Some(key);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if !self.prefetch_failed.contains(&key) && self.prefetch_queued.insert(key) {
                self.enqueue_thumb_job(ThumbJob::Asset {
                    store,
                    rel_path: norm,
                    max_dim: clamped_dim,
                });
            }
        }
        None
    }

    /// 后台异步解码并降采样为缩略图纹理（用于工作台「美术素材库」预览网格，避免把 4K CG / 3998px 立绘全分辨率塞进显存）。
    pub fn prefetch_asset_thumbnails(
        &mut self,
        store: Arc<dyn AssetStore>,
        rel_paths: Vec<String>,
        max_dim: u32,
    ) {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (store, rel_paths, max_dim);
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let clamped_dim = max_dim.clamp(32, 1024);
            for raw_rel in rel_paths {
                let rel = saki_assets::normalize_logical_asset_path(&raw_rel);
                if rel.is_empty() {
                    continue;
                }
                let key = asset_thumbnail_key(&rel, clamped_dim);
                if !self.has_texture(&key)
                    && !self.prefetch_failed.contains(&key)
                    && self.prefetch_queued.insert(key)
                {
                    self.enqueue_thumb_job(ThumbJob::Asset {
                        store: Arc::clone(&store),
                        rel_path: rel,
                        max_dim: clamped_dim,
                    });
                }
            }
        }
    }

    fn apply_decoded(&mut self, dec: DecodedTexture) -> bool {
        self.prefetch_queued.remove(&dec.key);
        if let Some(payload) = dec.data {
            self.prefetch_failed.remove(&dec.key);
            if !self.has_texture(&dec.key) {
                match payload {
                    DecodedImagePayload::Static {
                        width,
                        height,
                        premul_rgba,
                    } => {
                        self.upload_premultiplied_rgba(dec.key, width, height, &premul_rgba);
                    }
                    DecodedImagePayload::StreamingAnimated(init) => {
                        self.upload_streaming_animated(dec.key, init);
                    }
                    DecodedImagePayload::Animated(anim) => {
                        self.upload_animated_premultiplied(dec.key, anim);
                    }
                }
                return true;
            }
        } else {
            self.prefetch_failed.insert(dec.key);
        }
        false
    }

    /// 每帧分摊将后台已解码完成的预乘纹理上传至 GPU（零主线程 CPU 解码开销）。
    pub fn pump_prefetched_textures(&mut self, max_uploads: usize) -> usize {
        let mut uploaded = 0usize;
        while uploaded < max_uploads {
            let Ok(dec) = self.prefetch_rx.try_recv() else {
                break;
            };
            if self.apply_decoded(dec) {
                uploaded += 1;
            }
        }
        uploaded
    }

    /// 按帧时间预算（如 5ms）上传后台已解码完成的纹理，避免慢速逐张堆积又确保不掉帧。
    pub fn pump_prefetched_textures_budget(&mut self, max_ms: f32) -> usize {
        let start = Instant::now();
        let budget = Duration::from_secs_f32(max_ms.max(0.5) / 1000.0);
        let mut uploaded = 0usize;
        while let Ok(dec) = self.prefetch_rx.try_recv() {
            if self.apply_decoded(dec) {
                uploaded += 1;
                if start.elapsed() >= budget {
                    break;
                }
            }
        }
        uploaded
    }

    /// 若目标纹理已在后台解码队列中，短暂等待后台线程交接结果，避免主线程重复解码同一张大图。
    fn wait_in_flight(&mut self, key: &TextureKey, max_wait_ms: u64) -> bool {
        if !self.prefetch_queued.contains(key) {
            return false;
        }
        let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
        while self.prefetch_queued.contains(key) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let rem = (deadline - now).min(Duration::from_millis(12));
            match self.prefetch_rx.recv_timeout(rem) {
                Ok(dec) => {
                    let hit = dec.key == *key;
                    self.apply_decoded(dec);
                    if hit {
                        return self.has_texture(key);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        self.has_texture(key)
    }

    pub fn ensure_png_bytes_texture(&mut self, key: TextureKey, png_bytes: &[u8]) -> bool {
        if self.has_texture(&key) {
            self.touch_texture(&key);
            return true;
        }
        self.pump_prefetched_textures(usize::MAX);
        if self.has_texture(&key) || self.wait_in_flight(&key, 80) {
            self.touch_texture(&key);
            return true;
        }
        let Some(payload) = decode_premultiplied_payload(png_bytes) else {
            return false;
        };
        match payload {
            DecodedImagePayload::Static {
                width,
                height,
                premul_rgba,
            } => self.upload_premultiplied_rgba(key, width, height, &premul_rgba),
            DecodedImagePayload::StreamingAnimated(init) => {
                self.upload_streaming_animated(key, init)
            }
            DecodedImagePayload::Animated(anim) => self.upload_animated_premultiplied(key, anim),
        }
        true
    }


    pub fn ensure_file_texture(&mut self, path: &str) -> bool {
        let key = TextureKey::FilePath(path.to_string());
        if self.has_texture(&key) {
            self.touch_texture(&key);
            return true;
        }
        // 先以小时间预算消费后台已解码好的纹理，避免等待单张皮肤时被迫全量上传多张 1080p CG/动图
        self.pump_prefetched_textures_budget(3.0);
        if self.has_texture(&key) || self.wait_in_flight(&key, 20) {
            self.touch_texture(&key);
            return true;
        }
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        let Some(payload) = decode_premultiplied_payload(&bytes) else {
            return false;
        };
        match payload {
            DecodedImagePayload::Static {
                width,
                height,
                premul_rgba,
            } => self.upload_premultiplied_rgba(key, width, height, &premul_rgba),
            DecodedImagePayload::StreamingAnimated(init) => {
                self.upload_streaming_animated(key, init)
            }
            DecodedImagePayload::Animated(anim) => self.upload_animated_premultiplied(key, anim),
        }
        true
    }


    /// 同步加载磁盘图片并高质量缩放到 `max_dim` 以内（供启动器项目图标等小尺寸图显示）。
    pub fn ensure_file_thumbnail(&mut self, path: &str, max_dim: u32) -> bool {
        let key = file_thumbnail_key(path, max_dim);
        let max_dim = match &key {
            TextureKey::AssetThumb { max_dim, .. } => *max_dim,
            _ => max_dim.clamp(32, 1024),
        };
        if self.has_texture(&key) {
            self.touch_texture(&key);
            return true;
        }
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        let Ok((w, h, rgba)) = decode_rgba8(&bytes) else {
            return false;
        };
        let (tw, th, mut out_rgba) = if w.max(h) > max_dim {
            let scale = (max_dim as f32) / (w.max(h) as f32);
            let nw = ((w as f32) * scale).round().max(1.0) as u32;
            let nh = ((h as f32) * scale).round().max(1.0) as u32;
            if let Some(src_img) = image::RgbaImage::from_raw(w, h, rgba) {
                let resized = image::imageops::resize(
                    &src_img,
                    nw,
                    nh,
                    image::imageops::FilterType::Lanczos3,
                );
                (nw, nh, resized.into_raw())
            } else {
                return false;
            }
        } else {
            (w, h, rgba)
        };
        premultiply_rgba_in_place(&mut out_rgba);
        self.upload_premultiplied_rgba(key, tw, th, &out_rgba);
        true
    }

    /// 同步加载游戏逻辑资产缩略图并高质量缩放到 `max_dim` 以内（兼容静图与动图首帧/多帧）。
    pub fn ensure_asset_thumbnail(
        &mut self,
        store: &dyn AssetStore,
        rel_path: &str,
        max_dim: u32,
    ) -> bool {
        let norm = saki_assets::normalize_logical_asset_path(rel_path);
        if norm.is_empty() {
            return false;
        }
        let key = asset_thumbnail_key(&norm, max_dim);
        let clamped_dim = match &key {
            TextureKey::AssetThumb { max_dim, .. } => *max_dim,
            _ => max_dim.clamp(32, 1024),
        };
        if self.has_texture(&key) {
            self.touch_texture(&key);
            return true;
        }
        self.pump_prefetched_textures_budget(3.0);
        if self.has_texture(&key) || self.wait_in_flight(&key, 20) {
            self.touch_texture(&key);
            return true;
        }
        let Some((_, bytes)) = saki_assets::read_asset_bytes_resolved(store, &norm, &[]) else {
            return false;
        };
        let Some(payload) = decode_thumbnail_payload(&bytes, clamped_dim) else {
            return false;
        };
        match payload {
            DecodedImagePayload::Static {
                width,
                height,
                premul_rgba,
            } => self.upload_premultiplied_rgba(key, width, height, &premul_rgba),
            DecodedImagePayload::StreamingAnimated(init) => {
                self.upload_streaming_animated(key, init)
            }
            DecodedImagePayload::Animated(anim) => self.upload_animated_premultiplied(key, anim),
        }
        true
    }

    pub fn ensure_asset_texture(&mut self, store: &dyn AssetStore, rel_path: &str) -> bool {
        let norm = saki_assets::normalize_logical_asset_path(rel_path);
        if norm.is_empty() {
            return false;
        }
        let key = TextureKey::Asset(norm.clone());
        if self.has_texture(&key) {
            self.touch_texture(&key);
            return true;
        }
        self.pump_prefetched_textures_budget(3.0);
        if self.has_texture(&key) || self.wait_in_flight(&key, 20) {
            self.touch_texture(&key);
            return true;
        }
        let Some((_, bytes)) = saki_assets::read_asset_bytes_resolved(store, &norm, &[]) else {
            return false;
        };
        let Some(payload) = decode_premultiplied_payload(&bytes) else {
            return false;
        };
        match payload {
            DecodedImagePayload::Static {
                width,
                height,
                premul_rgba,
            } => self.upload_premultiplied_rgba(key, width, height, &premul_rgba),
            DecodedImagePayload::StreamingAnimated(init) => {
                self.upload_streaming_animated(key, init)
            }
            DecodedImagePayload::Animated(anim) => self.upload_animated_premultiplied(key, anim),
        }
        true
    }

    pub fn invalidate_file_textures(&mut self) {
        let mut evicted_ids = Vec::new();
        self.textures.retain(|k, t| {
            let keep = !matches!(k, TextureKey::FilePath(_));
            if !keep {
                evicted_ids.push(t.id);
            }
            keep
        });
        self.animated_textures.retain(|k, a| {
            let keep = !matches!(k, TextureKey::FilePath(_));
            if !keep {
                evicted_ids.push(a.gpu_tex.id);
            }
            keep
        });
        {
            let mut cache = self.gpu_cache.borrow_mut();
            for id in evicted_ids {
                cache.evict_tex_id(id);
            }
        }
        self.prefetch_queued
            .retain(|k| !matches!(k, TextureKey::FilePath(_)));
        self.prefetch_failed
            .retain(|k| !matches!(k, TextureKey::FilePath(_)));
        if self
            .gaussian_blur_cache_key
            .as_ref()
            .is_some_and(|(k, _)| matches!(k, TextureKey::FilePath(_)))
        {
            self.gaussian_blur_cache_key = None;
        }
    }

    /// 热重载单个图片资产纹理缓存（清理 `textures`、`animated_textures`、`prefetch_queued`、`prefetch_failed` 与包含该图的离屏预合成缓存 `composites`；对称支持 `Assets/` 与 `assets/`）。
    pub fn invalidate_asset_texture(&mut self, rel_path: &str) {
        let norm = saki_assets::normalize_logical_asset_path(rel_path);
        if norm.is_empty() {
            return;
        }
        let stripped = saki_assets::strip_assets_root_prefix(&norm);
        let norm_suffix = format!("/{norm}");
        let stripped_suffix = (!stripped.is_empty()).then(|| format!("/{stripped}"));
        let matches_path = |candidate: &str| -> bool {
            let c = saki_assets::normalize_logical_asset_path(candidate);
            let c_stripped = saki_assets::strip_assets_root_prefix(&c);
            c == norm
                || (!stripped.is_empty() && c_stripped == stripped)
                || c.ends_with(&norm_suffix)
                || stripped_suffix
                    .as_deref()
                    .is_some_and(|sfx| c.ends_with(sfx))
        };

        let mut evicted_ids = Vec::new();
        self.textures.retain(|k, t| {
            let keep = match k {
                TextureKey::Asset(p)
                | TextureKey::FilePath(p)
                | TextureKey::AssetThumb { path: p, .. } => !matches_path(p),
                _ => true,
            };
            if !keep {
                evicted_ids.push(t.id);
            }
            keep
        });
        self.animated_textures.retain(|k, a| {
            let keep = match k {
                TextureKey::Asset(p)
                | TextureKey::FilePath(p)
                | TextureKey::AssetThumb { path: p, .. } => !matches_path(p),
                _ => true,
            };
            if !keep {
                evicted_ids.push(a.gpu_tex.id);
            }
            keep
        });
        self.prefetch_queued.retain(|k| match k {
            TextureKey::Asset(p)
            | TextureKey::FilePath(p)
            | TextureKey::AssetThumb { path: p, .. } => !matches_path(p),
            _ => true,
        });
        self.prefetch_failed.retain(|k| match k {
            TextureKey::Asset(p)
            | TextureKey::FilePath(p)
            | TextureKey::AssetThumb { path: p, .. } => !matches_path(p),
            _ => true,
        });
        self.composites.retain(|ck, comp| {
            let keep = !ck.layers.iter().any(|(tex, _, _)| match tex {
                TextureKey::Asset(p)
                | TextureKey::FilePath(p)
                | TextureKey::AssetThumb { path: p, .. } => matches_path(p),
                _ => false,
            });
            if !keep {
                evicted_ids.push(comp.tex.id);
            }
            keep
        });
        {
            let mut cache = self.gpu_cache.borrow_mut();
            for id in evicted_ids {
                cache.evict_tex_id(id);
            }
        }
        self.gaussian_blur_cache_key = None;
    }

    /// 主动按路径 / 规范化 key / 命名 key 驱逐单张纹理：
    /// 同步清理静态纹理缓存、动图缓存（自动经 `AnimStreamDropGuard` 注销 `AnimStreamPool` 后台流）、
    /// `animated_webps`、关联离屏预合成与 `FrameGpuCache` 中的 BindGroup，并立即反映到显存统计。
    pub fn evict_texture(&mut self, key: &str) {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return;
        }
        let norm = saki_assets::normalize_logical_asset_path(trimmed);
        let stripped = saki_assets::strip_assets_root_prefix(&norm);
        let norm_suffix = (!norm.is_empty()).then(|| format!("/{norm}"));
        let stripped_suffix = (!stripped.is_empty()).then(|| format!("/{stripped}"));
        let matches_str = |candidate: &str| -> bool {
            if candidate == trimmed || (!norm.is_empty() && candidate == norm) {
                return true;
            }
            let c = saki_assets::normalize_logical_asset_path(candidate);
            let c_stripped = saki_assets::strip_assets_root_prefix(&c);
            (!norm.is_empty() && c == norm)
                || (!stripped.is_empty() && c_stripped == stripped)
                || norm_suffix.as_deref().is_some_and(|sfx| c.ends_with(sfx))
                || stripped_suffix
                    .as_deref()
                    .is_some_and(|sfx| c.ends_with(sfx))
        };
        let matches_key = |k: &TextureKey| -> bool {
            match k {
                TextureKey::Asset(p)
                | TextureKey::FilePath(p)
                | TextureKey::Named(p)
                | TextureKey::AssetThumb { path: p, .. } => matches_str(p),
                TextureKey::GlyphAtlas => false,
            }
        };

        let mut evicted_ids: Vec<u64> = Vec::new();
        let mut evicted_bytes: u64 = 0;

        self.textures.retain(|k, t| {
            let keep = !matches_key(k);
            if !keep {
                evicted_ids.push(t.id);
                evicted_bytes = evicted_bytes.saturating_add(t.bytes);
            }
            keep
        });
        // 移除 AnimatedTexture 时，内部 `AnimatedSource::Streaming { _drop_guard, .. }` 自动 Drop 并注销 AnimStreamPool 解码流
        self.animated_textures.retain(|k, a| {
            let keep = !matches_key(k);
            if !keep {
                evicted_ids.push(a.gpu_tex.id);
                evicted_bytes = evicted_bytes.saturating_add(a.bytes);
            }
            keep
        });
        self.composites.retain(|ck, comp| {
            let keep = !ck.layers.iter().any(|(tex, _, _)| matches_key(tex));
            if !keep {
                evicted_ids.push(comp.tex.id);
                evicted_bytes = evicted_bytes.saturating_add(comp.tex.bytes);
            }
            keep
        });
        self.prefetch_queued.retain(|k| !matches_key(k));
        self.prefetch_failed.retain(|k| !matches_key(k));
        if self
            .gaussian_blur_cache_key
            .as_ref()
            .is_some_and(|(k, _)| matches_key(k))
        {
            self.gaussian_blur_cache_key = None;
        }
        if !evicted_ids.is_empty() {
            let mut cache = self.gpu_cache.borrow_mut();
            for id in evicted_ids {
                cache.evict_tex_id(id);
            }
        }
        if evicted_bytes > 0 {
            self.bytes_churned_since_trim =
                self.bytes_churned_since_trim.saturating_add(evicted_bytes);
        }
    }

    pub fn texture_size(&self, key: &TextureKey) -> Option<(u32, u32)> {
        if matches!(key, TextureKey::GlyphAtlas) {
            let a = self.active_glyph_atlas_info();
            return Some((a.width, a.height));
        }
        let key = canonical_texture_key(key);
        self.textures
            .get(key.as_ref())
            .map(|t| (t.width, t.height))
            .or_else(|| {
                self.animated_textures
                    .get(key.as_ref())
                    .map(|a| (a.width, a.height))
            })
    }

    /// 返回动图纹理（如 GIF）的总播放时长（毫秒），非动图返回 `None`。
    pub fn animated_texture_duration_ms(&self, key: &TextureKey) -> Option<u64> {
        let key = canonical_texture_key(key);
        self.animated_textures
            .get(key.as_ref())
            .map(|a| a.total_duration_ms)
    }

    fn upload_nv12_into(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        nv12_bgl: &wgpu::BindGroupLayout,
        linear_sampler: &wgpu::Sampler,
        slot: &mut Option<VideoGpuBuffers>,
        width: u32,
        height: u32,
        luma: &[u8],
        chroma: &[u8],
        color_info: VideoColorInfo,
        label_prefix: &str,
    ) {
        let need_recreate = slot
            .as_ref()
            .map(|v| v.width != width || v.height != height)
            .unwrap_or(true);
        let init_uniform = Nv12FullscreenUniform {
            uv_xform: [1.0, 1.0, 0.0, 0.0],
            color_params: video_color_params(color_info),
        };
        if need_recreate {
            let y_tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(&format!("{label_prefix}_y")),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let uv_tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(&format!("{label_prefix}_uv")),
                size: wgpu::Extent3d {
                    width: (width / 2).max(1),
                    height: (height / 2).max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rg8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let y_view = y_tex.create_view(&Default::default());
            let uv_view = uv_tex.create_view(&Default::default());
            let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(&format!("{label_prefix}_uniform")),
                size: std::mem::size_of::<Nv12FullscreenUniform>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(&format!("{label_prefix}_bg")),
                layout: nv12_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&y_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&uv_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(linear_sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: uniform_buf.as_entire_binding(),
                    },
                ],
            });
            *slot = Some(VideoGpuBuffers {
                id: next_gpu_tex_id(),
                width,
                height,
                color_info,
                y_tex,
                y_view,
                uv_tex,
                uv_view,
                uniform_buf,
                bind_group,
            });
        }
        if let Some(vg) = slot.as_mut() {
            vg.color_info = color_info;
            queue.write_buffer(&vg.uniform_buf, 0, bytemuck::bytes_of(&init_uniform));
            queue.write_texture(
                vg.y_tex.as_image_copy(),
                luma,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width),
                    rows_per_image: Some(height),
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
            let cw = (width / 2).max(1);
            let ch = (height / 2).max(1);
            queue.write_texture(
                vg.uv_tex.as_image_copy(),
                chroma,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(cw * 2),
                    rows_per_image: Some(ch),
                },
                wgpu::Extent3d {
                    width: cw,
                    height: ch,
                    depth_or_array_layers: 1,
                },
            );
        }
    }

    /// 上传来自 `liberika` 的 NV12 / RGBA 视频帧到 GPU（主视频通道：OP/ED/鉴赏影片）。
    pub fn upload_video_frame(&mut self, frame: &VideoFrameData) {
        match frame {
            VideoFrameData::Nv12 {
                width,
                height,
                luma,
                chroma,
                color_info,
            } => {
                Self::upload_nv12_into(
                    &self.device,
                    &self.queue,
                    &self.nv12_bgl,
                    &self.linear_sampler,
                    &mut self.video_gpu,
                    *width,
                    *height,
                    luma,
                    chroma,
                    *color_info,
                    "video",
                );
            }
            VideoFrameData::Rgba8 {
                width,
                height,
                rgba,
            } => {
                self.upload_named_rgba(TextureKey::Named("__video_rgba".into()), *width, *height, rgba);
            }
        }
    }

    pub fn clear_video_frame(&mut self) {
        if let Some(old) = self.video_gpu.take() {
            self.gpu_cache.borrow_mut().evict_tex_id(old.id);
        }
    }

    /// 上传后期电影感叠层视频滤镜帧到独立 GPU 通道（与主视频隔离）。
    pub fn upload_cinematic_video_frame(&mut self, frame: &VideoFrameData) {
        if let VideoFrameData::Nv12 {
            width,
            height,
            luma,
            chroma,
            color_info,
        } = frame
        {
            let prev_id = self.cinematic_video_gpu.as_ref().map(|v| v.id);
            Self::upload_nv12_into(
                &self.device,
                &self.queue,
                &self.nv12_bgl,
                &self.linear_sampler,
                &mut self.cinematic_video_gpu,
                *width,
                *height,
                luma,
                chroma,
                *color_info,
                "cinematic_video",
            );
            if let Some(old_id) = prev_id {
                if self.cinematic_video_gpu.as_ref().map(|v| v.id) != Some(old_id) {
                    self.gpu_cache.borrow_mut().evict_tex_id(old_id);
                }
            }
        }
    }

    pub fn clear_cinematic_video_frame(&mut self) {
        if let Some(old) = self.cinematic_video_gpu.take() {
            self.gpu_cache.borrow_mut().evict_tex_id(old.id);
        }
    }

    /// 上传 SKS `anime` 视频叠层帧到独立 GPU 通道（单帧 NV12 原地复写，与主视频/后期滤镜隔离）。
    pub fn upload_anime_video_frame(&mut self, frame: &VideoFrameData) {
        if let VideoFrameData::Nv12 {
            width,
            height,
            luma,
            chroma,
            color_info,
        } = frame
        {
            let prev_id = self.anime_video_gpu.as_ref().map(|v| v.id);
            Self::upload_nv12_into(
                &self.device,
                &self.queue,
                &self.nv12_bgl,
                &self.linear_sampler,
                &mut self.anime_video_gpu,
                *width,
                *height,
                luma,
                chroma,
                *color_info,
                "anime_video",
            );
            if let Some(old_id) = prev_id {
                if self.anime_video_gpu.as_ref().map(|v| v.id) != Some(old_id) {
                    self.gpu_cache.borrow_mut().evict_tex_id(old_id);
                }
            }
        }
    }

    pub fn clear_anime_video_frame(&mut self) {
        if let Some(old) = self.anime_video_gpu.take() {
            self.gpu_cache.borrow_mut().evict_tex_id(old.id);
        }
    }

    fn upload_video_slot(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        nv12_bgl: &wgpu::BindGroupLayout,
        linear_sampler: &wgpu::Sampler,
        slot: &mut Option<VideoSlotGpu>,
        frame: &VideoFrameData,
        label_prefix: &str,
    ) {
        match frame {
            VideoFrameData::Nv12 {
                width,
                height,
                luma,
                chroma,
                color_info,
            } => {
                let mut nv12_opt = match slot.take() {
                    Some(VideoSlotGpu::Nv12(v)) => Some(v),
                    _ => None,
                };
                Self::upload_nv12_into(
                    device,
                    queue,
                    nv12_bgl,
                    linear_sampler,
                    &mut nv12_opt,
                    *width,
                    *height,
                    luma,
                    chroma,
                    *color_info,
                    label_prefix,
                );
                *slot = nv12_opt.map(VideoSlotGpu::Nv12);
            }
            VideoFrameData::Rgba8 {
                width,
                height,
                rgba,
            } => {
                let mut premul = rgba.clone();
                premultiply_rgba_in_place(&mut premul);
                let need_recreate = !matches!(
                    slot.as_ref(),
                    Some(VideoSlotGpu::Rgba(t)) if t.width == *width && t.height == *height
                );
                if need_recreate {
                    let tex = upload_premultiplied_rgba_texture_with_mips(
                        device,
                        queue,
                        *width,
                        *height,
                        1,
                        &premul,
                        label_prefix,
                    );
                    *slot = Some(VideoSlotGpu::Rgba(tex));
                } else if let Some(VideoSlotGpu::Rgba(tex)) = slot.as_ref() {
                    queue.write_texture(
                        tex.texture.as_image_copy(),
                        &premul,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(*width * 4),
                            rows_per_image: Some(*height),
                        },
                        wgpu::Extent3d {
                            width: *width,
                            height: *height,
                            depth_or_array_layers: 1,
                        },
                    );
                }
            }
        }
    }

    /// 上传背景视频槽帧（`bg_video`，用于主菜单 `mainbackground_combined.mp4`，支持 NV12 / RGBA8）。
    pub fn upload_bg_video_frame(&mut self, frame: &VideoFrameData) {
        let prev_id = self.bg_video_gpu.as_ref().map(VideoSlotGpu::id);
        Self::upload_video_slot(
            &self.device,
            &self.queue,
            &self.nv12_bgl,
            &self.linear_sampler,
            &mut self.bg_video_gpu,
            frame,
            "bg_video",
        );
        if let Some(old_id) = prev_id {
            if self.bg_video_gpu.as_ref().map(VideoSlotGpu::id) != Some(old_id) {
                self.gpu_cache.borrow_mut().evict_tex_id(old_id);
            }
        }
        self.bg_video_visible = true;
    }

    pub fn clear_bg_video_frame(&mut self) {
        if let Some(old) = self.bg_video_gpu.take() {
            self.gpu_cache.borrow_mut().evict_tex_id(old.id());
        }
        self.bg_video_visible = false;
    }

    pub fn set_bg_video_visible(&mut self, visible: bool) {
        self.bg_video_visible = visible;
    }

    /// 上传故障黑底抠像转场视频槽帧（`glitch_video`，绘制在 UI 之上、CRT 之下，支持 NV12 / RGBA8）。
    pub fn upload_glitch_video_frame(&mut self, frame: &VideoFrameData) {
        let prev_id = self.glitch_video_gpu.as_ref().map(VideoSlotGpu::id);
        Self::upload_video_slot(
            &self.device,
            &self.queue,
            &self.nv12_bgl,
            &self.linear_sampler,
            &mut self.glitch_video_gpu,
            frame,
            "glitch_video",
        );
        if let Some(old_id) = prev_id {
            if self.glitch_video_gpu.as_ref().map(VideoSlotGpu::id) != Some(old_id) {
                self.gpu_cache.borrow_mut().evict_tex_id(old_id);
            }
        }
    }

    pub fn clear_glitch_video_frame(&mut self) {
        if let Some(old) = self.glitch_video_gpu.take() {
            self.gpu_cache.borrow_mut().evict_tex_id(old.id());
        }
    }

    pub fn set_glitch_video_opacity(&mut self, opacity: f32) {
        self.glitch_video_opacity = opacity.clamp(0.0, 1.0);
    }

    /// 上传全局 CRT 动态扫描线视频帧（`crt2_alpha.mp4`，Packed-Alpha-Right，支持 NV12 / RGBA8）。
    pub fn upload_crt_video_frame(&mut self, frame: &VideoFrameData) {
        let prev_id = self.crt_video_gpu.as_ref().map(VideoSlotGpu::id);
        Self::upload_video_slot(
            &self.device,
            &self.queue,
            &self.nv12_bgl,
            &self.linear_sampler,
            &mut self.crt_video_gpu,
            frame,
            "crt_video",
        );
        if let Some(old_id) = prev_id {
            if self.crt_video_gpu.as_ref().map(VideoSlotGpu::id) != Some(old_id) {
                self.gpu_cache.borrow_mut().evict_tex_id(old_id);
            }
        }
    }

    pub fn clear_crt_video_frame(&mut self) {
        if let Some(old) = self.crt_video_gpu.take() {
            self.gpu_cache.borrow_mut().evict_tex_id(old.id());
        }
    }

    fn ensure_scene_rt(&mut self, target_size: (u32, u32)) {
        let max_dim = self.device.limits().max_texture_dimension_2d;
        let w = target_size.0.clamp(1, max_dim.min(3840));
        let h = target_size.1.clamp(1, max_dim.min(2160));
        let need_new = self
            .scene_rt
            .as_ref()
            .is_none_or(|t| t.width != w || t.height != h);
        if need_new {
            let mut cache = self.gpu_cache.borrow_mut();
            if let Some(old) = self.scene_rt.take() {
                cache.evict_tex_id(old.id);
            }
            // 尺寸变更时丢弃旧 dissolve / filter RT，按需再建
            if let Some(old) = self.scene_old_rt.take() {
                cache.evict_tex_id(old.id);
            }
            if let Some(old) = self.scene_new_rt.take() {
                cache.evict_tex_id(old.id);
            }
            if let Some(old) = self.scene_filter_rt.take() {
                cache.evict_tex_id(old.id);
            }
            drop(cache);
            let mut rt = create_rt(&self.device, w, h, self.surface_format, "scene_rt");
            rt.last_used = self.frame_tick;
            self.scene_rt = Some(rt);
        } else if let Some(rt) = self.scene_rt.as_mut() {
            rt.last_used = self.frame_tick;
        }
    }

    fn ensure_scene_filter_rt(&mut self, need: bool) {
        if !need {
            if let Some(old) = self.scene_filter_rt.take() {
                self.gpu_cache.borrow_mut().evict_tex_id(old.id);
            }
            return;
        }
        let Some((w, h)) = self.scene_rt.as_ref().map(|t| (t.width, t.height)) else {
            return;
        };
        let match_cur = self
            .scene_filter_rt
            .as_ref()
            .is_some_and(|t| t.width == w && t.height == h);
        if !match_cur {
            if let Some(old) = self.scene_filter_rt.take() {
                self.gpu_cache.borrow_mut().evict_tex_id(old.id);
            }
            let mut rt = create_rt(
                &self.device,
                w,
                h,
                self.surface_format,
                "scene_filter_rt",
            );
            rt.last_used = self.frame_tick;
            self.scene_filter_rt = Some(rt);
        } else if let Some(rt) = self.scene_filter_rt.as_mut() {
            rt.last_used = self.frame_tick;
        }
    }

    fn ensure_blur_rts(&mut self, target_size: (u32, u32)) {
        let max_dim = self.device.limits().max_texture_dimension_2d;
        let w = (target_size.0 / 2).clamp(320, max_dim.min(1920));
        let h = (target_size.1 / 2).clamp(180, max_dim.min(1080));
        let need_new = self
            .blur_rt_a
            .as_ref()
            .is_none_or(|t| t.width != w || t.height != h)
            || self
                .blur_rt_b
                .as_ref()
                .is_none_or(|t| t.width != w || t.height != h);
        if need_new {
            let mut cache = self.gpu_cache.borrow_mut();
            if let Some(old_a) = self.blur_rt_a.take() {
                cache.evict_tex_id(old_a.id);
            }
            if let Some(old_b) = self.blur_rt_b.take() {
                cache.evict_tex_id(old_b.id);
            }
            drop(cache);
            let mut a = create_rt(&self.device, w, h, self.surface_format, "blur_rt_a");
            let mut b = create_rt(&self.device, w, h, self.surface_format, "blur_rt_b");
            a.last_used = self.frame_tick;
            b.last_used = self.frame_tick;
            self.blur_rt_a = Some(a);
            self.blur_rt_b = Some(b);
        } else {
            if let Some(a) = self.blur_rt_a.as_mut() {
                a.last_used = self.frame_tick;
            }
            if let Some(b) = self.blur_rt_b.as_mut() {
                b.last_used = self.frame_tick;
            }
        }
    }

    fn ensure_gaussian_blur_rts(&mut self) {
        let need_new = self.gaussian_blur_rt_a.is_none() || self.gaussian_blur_rt_b.is_none();
        if need_new {
            let mut cache = self.gpu_cache.borrow_mut();
            if let Some(old_a) = self.gaussian_blur_rt_a.take() {
                cache.evict_tex_id(old_a.id);
            }
            if let Some(old_b) = self.gaussian_blur_rt_b.take() {
                cache.evict_tex_id(old_b.id);
            }
            drop(cache);
            let mut a = create_rt(
                &self.device,
                960,
                540,
                self.surface_format,
                "gaussian_blur_rt_a",
            );
            let mut b = create_rt(
                &self.device,
                960,
                540,
                self.surface_format,
                "gaussian_blur_rt_b",
            );
            a.last_used = self.frame_tick;
            b.last_used = self.frame_tick;
            self.gaussian_blur_rt_a = Some(a);
            self.gaussian_blur_rt_b = Some(b);
            self.gaussian_blur_cache_key = None;
        } else {
            if let Some(a) = self.gaussian_blur_rt_a.as_mut() {
                a.last_used = self.frame_tick;
            }
            if let Some(b) = self.gaussian_blur_rt_b.as_mut() {
                b.last_used = self.frame_tick;
            }
        }
    }

    fn ensure_ui_compose_rt(&mut self, target_size: (u32, u32)) {
        let w = target_size.0.max(1);
        let h = target_size.1.max(1);
        let need_new = self
            .ui_compose_rt
            .as_ref()
            .is_none_or(|t| t.width != w || t.height != h);
        if need_new {
            if let Some(old) = self.ui_compose_rt.take() {
                self.gpu_cache.borrow_mut().evict_tex_id(old.id);
            }
            let mut rt = create_rt(
                &self.device,
                w,
                h,
                self.surface_format,
                "ui_compose_rt",
            );
            rt.last_used = self.frame_tick;
            self.ui_compose_rt = Some(rt);
        } else if let Some(rt) = self.ui_compose_rt.as_mut() {
            rt.last_used = self.frame_tick;
        }
    }

    fn reclaim_idle_render_targets(&mut self) {
        let tick = self.frame_tick;
        let mut evicted_ids: Vec<u64> = Vec::new();
        let mut reclaim = |slot: &mut Option<GpuTexture>| -> bool {
            let idle = slot
                .as_ref()
                .is_some_and(|rt| tick.saturating_sub(rt.last_used) > IDLE_RT_RECLAIM_FRAMES);
            if idle {
                if let Some(old) = slot.take() {
                    evicted_ids.push(old.id);
                    return true;
                }
            }
            false
        };
        reclaim(&mut self.scene_rt);
        reclaim(&mut self.blur_rt_a);
        reclaim(&mut self.blur_rt_b);
        let reclaimed_ga = reclaim(&mut self.gaussian_blur_rt_a);
        let reclaimed_gb = reclaim(&mut self.gaussian_blur_rt_b);
        if reclaimed_ga || reclaimed_gb {
            self.gaussian_blur_cache_key = None;
        }
        reclaim(&mut self.ui_compose_rt);
        if !evicted_ids.is_empty() {
            let mut cache = self.gpu_cache.borrow_mut();
            for id in evicted_ids {
                cache.evict_tex_id(id);
            }
        }
    }

    fn ensure_ui_transition_rt(&mut self, need: bool, target_size: (u32, u32)) {
        if !need {
            if let Some(old) = self.ui_transition_rt.take() {
                self.gpu_cache.borrow_mut().evict_tex_id(old.id);
            }
            return;
        }
        let w = target_size.0.max(1);
        let h = target_size.1.max(1);
        let need_new = self
            .ui_transition_rt
            .as_ref()
            .is_none_or(|t| t.width != w || t.height != h);
        if need_new {
            if let Some(old) = self.ui_transition_rt.take() {
                self.gpu_cache.borrow_mut().evict_tex_id(old.id);
            }
            self.ui_transition_rt = Some(create_rt(
                &self.device,
                w,
                h,
                self.surface_format,
                "ui_transition_rt",
            ));
        }
    }

    fn ensure_dissolve_rts(&mut self, need: bool) {
        if !need {
            if self.scene_old_rt.is_some() || self.scene_new_rt.is_some() {
                let mut cache = self.gpu_cache.borrow_mut();
                if let Some(old) = self.scene_old_rt.take() {
                    cache.evict_tex_id(old.id);
                }
                if let Some(old) = self.scene_new_rt.take() {
                    cache.evict_tex_id(old.id);
                }
            }
            return;
        }
        let Some((w, h)) = self.scene_rt.as_ref().map(|t| (t.width, t.height)) else {
            return;
        };
        let match_old = self
            .scene_old_rt
            .as_ref()
            .is_some_and(|t| t.width == w && t.height == h);
        if !match_old {
            if let Some(old) = self.scene_old_rt.take() {
                self.gpu_cache.borrow_mut().evict_tex_id(old.id);
            }
            self.scene_old_rt = Some(create_rt(
                &self.device,
                w,
                h,
                self.surface_format,
                "scene_old_rt",
            ));
        }
        let match_new = self
            .scene_new_rt
            .as_ref()
            .is_some_and(|t| t.width == w && t.height == h);
        if !match_new {
            if let Some(old) = self.scene_new_rt.take() {
                self.gpu_cache.borrow_mut().evict_tex_id(old.id);
            }
            self.scene_new_rt = Some(create_rt(
                &self.device,
                w,
                h,
                self.surface_format,
                "scene_new_rt",
            ));
        }
    }

    pub fn last_ui_draw_calls(&self) -> usize {
        self.last_ui_draw_calls
    }

    pub fn last_ui_instances(&self) -> usize {
        self.last_ui_instances
    }

    /// 完整多段式渲染管线：Scene (原生高分 RT / 画中画舞台) -> Scene Post Filter (按需) -> UI + Glitch -> CRT Overlay (按需)。
    pub fn render_frame(
        &mut self,
        target_view: &wgpu::TextureView,
        target_size: (u32, u32),
        scene: Option<&SceneState>,
        store: Option<&dyn AssetStore>,
        video_active: bool,
        ui_commands: &[UiDrawCommand],
    ) {
        self.frame_tick = self.frame_tick.wrapping_add(1);
        self.gpu_cache.borrow_mut().reset_frame();
        let has_scene = scene.is_some() || video_active;
        let has_masked_backdrop = ui_commands
            .iter()
            .any(|c| matches!(c, UiDrawCommand::MaskedBackdrop { .. }));
        let transition_scope = if !video_active {
            scene
                .map(|sc| resolve_scene_transition_scope(sc, self.stage_viewport.is_some()))
                .unwrap_or(TransitionScope::None)
        } else {
            TransitionScope::None
        };

        // 预先确保画中画外围底图（含转场旧快照缓存底图）与 CRT 静态扫描线纹理已加载
        if self.stage_viewport.is_some() || transition_scope != TransitionScope::None {
            if let Some(ref bd_key) = self.stage_backdrop_texture.clone() {
                self.ensure_key_loaded(bd_key, store);
            }
            if let Some(ref last_bd_key) = self.last_stage_backdrop_texture.clone() {
                self.ensure_key_loaded(last_bd_key, store);
            }
        }
        if self.crt_overlay.enabled {
            if let Some(ref st_key) = self.crt_overlay.static_texture.clone() {
                self.ensure_key_loaded(st_key, store);
            }
        }
        let crt_dyn_op = if self.crt_overlay.enabled && self.crt_video_gpu.is_some() {
            self.crt_overlay.dynamic_opacity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let crt_stat_op = if self.crt_overlay.enabled
            && self
                .crt_overlay
                .static_texture
                .as_ref()
                .is_some_and(|k| self.has_texture(k))
        {
            self.crt_overlay.static_opacity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let crt_active = self.crt_overlay.enabled && (crt_dyn_op > 0.001 || crt_stat_op > 0.001);

        // 场景全屏后处理滤镜（dreamy / nostalgic / blur / snowmosaic）
        let active_scene_filter = if has_scene && !video_active {
            scene.and_then(|sc| {
                sc.scene_filter.as_ref().and_then(|flt| {
                    let ai = flt.sample_intensity();
                    (ai > 0.005).then(|| (flt.clone(), ai))
                })
            })
        } else {
            None
        };
        let need_scene_blur = active_scene_filter.as_ref().is_some_and(|(flt, _)| {
            matches!(
                flt.kind,
                saki_scene::SceneFilterKind::Blur | saki_scene::SceneFilterKind::SnowMosaic
            )
        });
        if need_scene_blur || has_masked_backdrop {
            self.ensure_blur_rts(target_size);
        }
        let full_pixel_active =
            !video_active && matches!(transition_scope, TransitionScope::FullContentComposite);
        if has_scene {
            self.ensure_scene_rt(target_size);
            let need_dissolve = !video_active
                && matches!(
                    transition_scope,
                    TransitionScope::StageBackgroundOnly | TransitionScope::FullContentDissolve
                );
            self.ensure_dissolve_rts(need_dissolve);
            self.ensure_scene_filter_rt(active_scene_filter.is_some());
        } else {
            self.ensure_dissolve_rts(false);
            self.ensure_scene_filter_rt(false);
        }
        let need_compose_rt = has_masked_backdrop || crt_active || full_pixel_active;
        if need_compose_rt {
            self.ensure_ui_compose_rt(target_size);
        }
        self.ensure_ui_transition_rt(full_pixel_active && crt_active, target_size);

        // 预先确保场景（含转场前旧场景快照与局部换装旧图层）与 UI 引用的所有纹理已上传 GPU
        if let (Some(sc), Some(st)) = (scene, store) {
            let mut preload_objs = |objs: &[SceneObject]| {
                for obj in objs {
                    for layer in &obj.layers {
                        if let LayerSource::Image(p) = &layer.source {
                            self.ensure_asset_texture(st, p);
                        }
                    }
                    if let Some(prev) = &obj.previous_layers {
                        for layer in prev {
                            if let LayerSource::Image(p) = &layer.source {
                                self.ensure_asset_texture(st, p);
                            }
                        }
                    }
                }
            };
            for objs in sc.layers.values() {
                preload_objs(objs);
            }
            if let Some(tr) = &sc.active_transition {
                if let Some(from) = &tr.from_layers {
                    for objs in from.values() {
                        preload_objs(objs);
                    }
                }
            }
            if let Some(op) = &sc.outfit_panel {
                self.ensure_asset_texture(st, &op.background);
                for p in &op.layers {
                    self.ensure_asset_texture(st, p);
                }
            }
            if let Some(anim) = &sc.anime_overlay {
                if !anim.is_video && !anim.finished {
                    self.ensure_asset_texture(st, &anim.path);
                }
            }
        }
        for cmd in ui_commands {
            match cmd {
                UiDrawCommand::Quad {
                    texture: Some(k), ..
                }
                | UiDrawCommand::RotatedQuad {
                    texture: Some(k), ..
                }
                | UiDrawCommand::StyledQuad {
                    texture: Some(k), ..
                }
                | UiDrawCommand::FilteredQuad {
                    texture: Some(k), ..
                }
                | UiDrawCommand::Slice9 { texture: k, .. }
                | UiDrawCommand::IconGlow { texture: k, .. }
                | UiDrawCommand::BlurredTexture { texture: k, .. }
                | UiDrawCommand::MaskedBackdrop {
                    mask_tex: Some(k), ..
                } => self.ensure_key_loaded(k, store),
                UiDrawCommand::StateBlend { tex_a, tex_b, .. } => {
                    self.ensure_key_loaded(tex_a, store);
                    self.ensure_key_loaded(tex_b, store);
                }
                UiDrawCommand::CompositeLayers { layers, .. } => {
                    if let Some(st) = store {
                        for (p, _) in layers {
                            self.ensure_asset_texture(st, p);
                        }
                    }
                }
                UiDrawCommand::CompositeBlend {
                    from_layers,
                    to_layers,
                    ..
                } => {
                    for layer in from_layers.iter().chain(to_layers.iter()) {
                        self.ensure_key_loaded(&layer.texture, store);
                    }
                }
                _ => {}
            }
        }

        // 预加载舞台装饰（stage_chrome_commands）引用的纹理（确保在 Pass 1 前就绪）
        if !self.stage_chrome_commands.is_empty() {
            let mut chrome_keys: Vec<TextureKey> = Vec::new();
            let mut chrome_comp_assets: Vec<String> = Vec::new();
            for cmd in &self.stage_chrome_commands {
                match cmd {
                    UiDrawCommand::Quad {
                        texture: Some(k), ..
                    }
                    | UiDrawCommand::RotatedQuad {
                        texture: Some(k), ..
                    }
                    | UiDrawCommand::StyledQuad {
                        texture: Some(k), ..
                    }
                    | UiDrawCommand::FilteredQuad {
                        texture: Some(k), ..
                    }
                    | UiDrawCommand::Slice9 { texture: k, .. }
                    | UiDrawCommand::IconGlow { texture: k, .. }
                    | UiDrawCommand::BlurredTexture { texture: k, .. }
                    | UiDrawCommand::MaskedBackdrop {
                        mask_tex: Some(k), ..
                    } => chrome_keys.push(k.clone()),
                    UiDrawCommand::StateBlend { tex_a, tex_b, .. } => {
                        chrome_keys.push(tex_a.clone());
                        chrome_keys.push(tex_b.clone());
                    }
                    UiDrawCommand::CompositeLayers { layers, .. } => {
                        for (p, _) in layers {
                            chrome_comp_assets.push(p.clone());
                        }
                    }
                    UiDrawCommand::CompositeBlend {
                        from_layers,
                        to_layers,
                        ..
                    } => {
                        for layer in from_layers.iter().chain(to_layers.iter()) {
                            chrome_keys.push(layer.texture.clone());
                        }
                    }
                    _ => {}
                }
            }
            for k in &chrome_keys {
                self.ensure_key_loaded(k, store);
            }
            if let Some(st) = store {
                for p in &chrome_comp_assets {
                    self.ensure_asset_texture(st, p);
                }
            }
        }

        // 预加载顶栏独立指令中引用的纹理
        if !self.top_bar_commands.is_empty() && self.content_top_inset_px > 0.0 {
            let mut bar_keys: Vec<TextureKey> = Vec::new();
            for cmd in &self.top_bar_commands {
                match cmd {
                    UiDrawCommand::Quad {
                        texture: Some(k), ..
                    }
                    | UiDrawCommand::RotatedQuad {
                        texture: Some(k), ..
                    }
                    | UiDrawCommand::StyledQuad {
                        texture: Some(k), ..
                    }
                    | UiDrawCommand::FilteredQuad {
                        texture: Some(k), ..
                    }
                    | UiDrawCommand::Slice9 { texture: k, .. }
                    | UiDrawCommand::IconGlow { texture: k, .. }
                    | UiDrawCommand::BlurredTexture { texture: k, .. }
                    | UiDrawCommand::MaskedBackdrop {
                        mask_tex: Some(k), ..
                    } => bar_keys.push(k.clone()),
                    UiDrawCommand::StateBlend { tex_a, tex_b, .. } => {
                        bar_keys.push(tex_a.clone());
                        bar_keys.push(tex_b.clone());
                    }
                    _ => {}
                }
            }
            for k in &bar_keys {
                self.ensure_key_loaded(k, store);
            }
        }

        let elapsed_ms = if self.animated_textures.is_empty() {
            0
        } else {
            self.start_instant.elapsed().as_millis() as u64
        };
        if !self.animated_textures.is_empty() {
            let mut anim_overrides: HashMap<TextureKey, (u64, bool)> = HashMap::new();
            for cmd in ui_commands
                .iter()
                .chain(self.stage_chrome_commands.iter())
                .chain(self.top_bar_commands.iter())
            {
                if let UiDrawCommand::StyledQuad {
                    texture: Some(k),
                    anim_elapsed_secs: Some(secs),
                    ..
                } = cmd
                {
                    if self.animated_textures.contains_key(k) {
                        let loop_play = secs.is_sign_negative();
                        let ms = (secs.abs() * 1000.0).round() as u64;
                        anim_overrides.insert(k.clone(), (ms, loop_play));
                    }
                }
            }
            if let Some(anim) = scene.and_then(|s| s.anime_overlay.as_ref()) {
                if !anim.is_video && !anim.finished {
                    let key = TextureKey::asset(&anim.path);
                    if self.animated_textures.contains_key(&key) {
                        let ms = (anim.elapsed.max(0.0) * 1000.0).round() as u64;
                        anim_overrides.insert(key, (ms, anim.looping));
                    }
                }
            }
            self.advance_animated_textures(elapsed_ms, &anim_overrides);
        }

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("saki_frame_encoder"),
            });

        // -------- Pass 0: 多图层 layeredimage / 鉴赏立绘与 CG 1:1 纹素级离屏预合成 --------
        if !video_active {
            if let Some(sc) = scene {
                self.prepare_scene_composites(&mut encoder, sc);
            }
        }
        let chrome_pass0: Vec<UiDrawCommand> = self
            .stage_chrome_commands
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    UiDrawCommand::CompositeLayers { .. }
                        | UiDrawCommand::CompositeBlend { .. }
                        | UiDrawCommand::BlurredTexture {
                            style: UiBlurStyle::Gaussian,
                            ..
                        }
                )
            })
            .cloned()
            .collect();
        for cmd in ui_commands.iter().chain(chrome_pass0.iter()) {
            match cmd {
                UiDrawCommand::CompositeLayers { layers, .. } => {
                    self.ensure_composite_named_layers(&mut encoder, layers);
                }
                UiDrawCommand::CompositeBlend {
                    from_layers,
                    to_layers,
                    ..
                } => {
                    let needs_composite = |layers: &[UiCompositeLayer]| {
                        layers.len() >= 2
                            || layers.first().is_some_and(|l| l.y_offset.abs() > 1e-5)
                    };
                    if needs_composite(from_layers) {
                        self.ensure_composite_ui_layers(&mut encoder, from_layers);
                    }
                    if needs_composite(to_layers) {
                        self.ensure_composite_ui_layers(&mut encoder, to_layers);
                    }
                }
                UiDrawCommand::BlurredTexture {
                    texture,
                    blur_uv,
                    style: UiBlurStyle::Gaussian,
                    ..
                } => {
                    self.ensure_gaussian_blurred_texture(&mut encoder, texture, *blur_uv, elapsed_ms);
                }
                _ => {}
            }
        }

        // -------- Pass 1: Scene Pass -> scene_rt (仅当有场景/视频时执行，支持 stage_viewport 画中画裁剪) --------
        if has_scene {
            self.encode_scene_pass(&mut encoder, scene, video_active, transition_scope);
        }

        // -------- Pass 2: 全屏场景后处理滤镜（dreamy / nostalgic / blur / snowmosaic -> scene_filter_rt） --------
        let mut use_scene_filter_rt = false;
        if let Some((ref flt, ai)) = active_scene_filter {
            if need_scene_blur {
                let sigma = match flt.kind {
                    saki_scene::SceneFilterKind::Blur => 5.0 * ai,
                    saki_scene::SceneFilterKind::SnowMosaic => 1.6 + 6.4 * ai,
                    _ => 2.0,
                };
                self.encode_scene_gaussian_blur(&mut encoder, sigma);
            }
            self.encode_scene_filter_pass(&mut encoder, flt, ai);
            use_scene_filter_rt = self.scene_filter_rt.is_some();
        }

        // -------- Pass 3: UI + BgVideo + GlitchVideo + 全内容区场景转场（遮罩 / Pixel 像素化） --------
        let transparent_video_cutscene =
            self.external_video_underlay && video_active && self.video_gpu.is_none();
        self.encode_ui_pass(
            &mut encoder,
            target_view,
            target_size,
            scene,
            video_active,
            has_scene && !transparent_video_cutscene,
            use_scene_filter_rt,
            transparent_video_cutscene,
            has_masked_backdrop,
            crt_active,
            transition_scope,
            ui_commands,
        );

        // -------- Pass 4: 全局最顶层 CRT 扫描线合成 Pass（仅在 crt_active 时执行） --------
        if crt_active {
            self.encode_crt_overlay_pass(&mut encoder, target_view, target_size, crt_dyn_op, crt_stat_op);
        }

        // -------- Pass 5: 独立无边框顶栏 Pass（位于 [0, 0, target_w, inset_px]，完全不受 CRT 扫描线影响） --------
        if !self.top_bar_commands.is_empty() && self.content_top_inset_px > 0.0 {
            self.encode_top_bar_pass(&mut encoder, target_view, target_size);
        }

        self.queue.submit(Some(encoder.finish()));

        // -------- LRU 显存回收 + 离屏 RT 空闲回收 + wgpu 暂存缓冲非阻塞回收 + macOS 大块空闲堆页归还 --------
        let before_bytes = self.cached_texture_bytes();
        self.evict_textures_over_budget();
        self.reclaim_idle_render_targets();
        let after_bytes = self.cached_texture_bytes();
        if after_bytes < before_bytes {
            self.bytes_churned_since_trim = self
                .bytes_churned_since_trim
                .saturating_add(before_bytes - after_bytes);
        }
        let _ = self.device.poll(wgpu::PollType::Poll);
        if self.bytes_churned_since_trim >= 64 * 1024 * 1024 {
            self.bytes_churned_since_trim = 0;
            trim_process_heap_memory();
        }
    }

    /// 将完整 4-Pass 游戏画面离屏渲染到可复用的命名 GPU 纹理（如 `"editor_game_view"`），
    /// 供 Unity 式工作台主 Pass 通过 `TextureKey::Named(name)` 以 60fps 零回读直接贴图显示。
    pub fn render_game_into_named_texture(
        &mut self,
        name: &str,
        size: (u32, u32),
        scene: Option<&SceneState>,
        store: Option<&dyn AssetStore>,
        video_active: bool,
        game_ui_cmds: &[UiDrawCommand],
    ) {
        let key = TextureKey::Named(name.to_string());
        let w = size.0.max(1);
        let h = size.1.max(1);
        let need_new = self
            .textures
            .get(&key)
            .map(|t| t.width != w || t.height != h)
            .unwrap_or(true);
        let rt = if need_new {
            create_rt(&self.device, w, h, self.surface_format, name)
        } else {
            self.textures.remove(&key).unwrap()
        };
        self.render_frame(&rt.view, (w, h), scene, store, video_active, game_ui_cmds);
        self.textures.insert(key, rt);
    }

    /// 离屏渲染完整一帧并回读为 PNG 字节（用于存档缩略图与无头自动化视觉自测）。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn render_offscreen_png(
        &mut self,
        width: u32,
        height: u32,
        scene: Option<&SceneState>,
        store: Option<&dyn AssetStore>,
        ui_commands: &[UiDrawCommand],
    ) -> Result<Vec<u8>> {
        self.render_offscreen_png_with_video(width, height, scene, store, false, ui_commands)
    }

    fn effective_scene_camera(&self, scene: Option<&SceneState>) -> (f32, [f32; 2]) {
        if self.suppress_scene_camera {
            return (1.0, [0.0, 0.0]);
        }
        scene
            .map(|sc| {
                let z = if sc.camera_zoom.is_finite() && sc.camera_zoom > 0.0 {
                    sc.camera_zoom
                } else {
                    1.0
                };
                let px = if sc.camera_pan[0].is_finite() {
                    sc.camera_pan[0]
                } else {
                    0.0
                };
                let py = if sc.camera_pan[1].is_finite() {
                    sc.camera_pan[1]
                } else {
                    0.0
                };
                (z, [px, py])
            })
            .unwrap_or((1.0, [0.0, 0.0]))
    }

    /// 离屏渲染完整一帧（支持指定 `video_active` 全屏视频通道）并回读为 PNG 字节。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn render_offscreen_png_with_video(
        &mut self,
        width: u32,
        height: u32,
        scene: Option<&SceneState>,
        store: Option<&dyn AssetStore>,
        video_active: bool,
        ui_commands: &[UiDrawCommand],
    ) -> Result<Vec<u8>> {
        let rt = create_rt(
            &self.device,
            width,
            height,
            self.surface_format,
            "offscreen_capture",
        );
        let prev_suppress = self.suppress_scene_camera;
        self.suppress_scene_camera = true;
        self.render_frame(
            &rt.view,
            (width, height),
            scene,
            store,
            video_active,
            ui_commands,
        );
        self.suppress_scene_camera = prev_suppress;

        let bytes_per_row_unpadded = width * 4;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let padded_bytes_per_row = bytes_per_row_unpadded.div_ceil(align) * align;
        let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("png_readback"),
            size: (padded_bytes_per_row * height) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("copy_png"),
            });
        encoder.copy_texture_to_buffer(
            rt.texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(encoder.finish()));

        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        });
        rx.recv()
            .context("等待 GPU 回读超时")?
            .map_err(|e| anyhow!("映射回读缓冲失败: {e}"))?;

        let mapped = slice.get_mapped_range();
        let is_bgra = matches!(
            self.surface_format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        );
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for row in 0..height as usize {
            let start = row * padded_bytes_per_row as usize;
            let row_slice = &mapped[start..start + bytes_per_row_unpadded as usize];
            for px in row_slice.chunks_exact(4) {
                let (mut r, mut g, mut b, a) = if is_bgra {
                    (px[2], px[1], px[0], px[3])
                } else {
                    (px[0], px[1], px[2], px[3])
                };
                if a > 0 && a < 255 {
                    let a16 = a as u16;
                    r = (((r as u16 * 255) + a16 / 2) / a16).min(255) as u8;
                    g = (((g as u16 * 255) + a16 / 2) / a16).min(255) as u8;
                    b = (((b as u16 * 255) + a16 / 2) / a16).min(255) as u8;
                }
                rgba.extend_from_slice(&[r, g, b, a]);
            }
        }
        drop(mapped);
        readback.unmap();

        let img = image::RgbaImage::from_raw(width, height, rgba)
            .ok_or_else(|| anyhow!("构建离屏图像缓冲失败"))?;
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png)?;
        Ok(out.into_inner())
    }

    fn ensure_key_loaded(&mut self, key: &TextureKey, store: Option<&dyn AssetStore>) {
        match key {
            TextureKey::FilePath(p) => {
                self.ensure_file_texture(p);
            }
            TextureKey::Asset(rel) => {
                if let Some(st) = store {
                    self.ensure_asset_texture(st, rel);
                }
            }
            TextureKey::AssetThumb { path, max_dim } => {
                if self.has_texture(key) {
                    self.touch_texture(key);
                } else if std::path::Path::new(path).is_absolute() {
                    self.ensure_file_thumbnail(path, *max_dim);
                } else if let Some(st) = store {
                    self.ensure_asset_thumbnail(st, path, *max_dim);
                }
            }
            TextureKey::Named(_) => {
                self.touch_texture(key);
            }
            TextureKey::GlyphAtlas => {}
        }
    }

    fn resolve_view_with_id(
        &self,
        key: Option<&TextureKey>,
    ) -> (u64, wgpu::TextureView, f32) {
        match key {
            Some(TextureKey::GlyphAtlas) => {
                let atlas = self.active_glyph_atlas_info();
                (atlas.id, atlas.view, 1.0)
            }
            Some(k) => {
                let k = canonical_texture_key(k);
                if let Some(tex) = self.textures.get(k.as_ref()) {
                    (tex.id, tex.view.clone(), 1.0)
                } else if let Some(anim) = self.animated_textures.get(k.as_ref()) {
                    (anim.gpu_tex.id, anim.gpu_tex.view.clone(), 1.0)
                } else {
                    (self.white_tex.id, self.white_tex.view.clone(), 0.0)
                }
            }
            None => (self.white_tex.id, self.white_tex.view.clone(), 0.0),
        }
    }

    #[allow(dead_code)]
    fn resolve_view(&self, key: Option<&TextureKey>) -> (wgpu::TextureView, f32) {
        let (_, view, has) = self.resolve_view_with_id(key);
        (view, has)
    }

    #[allow(dead_code)]
    fn resolve_view_at(
        &self,
        key: Option<&TextureKey>,
        elapsed_ms: u64,
    ) -> (wgpu::TextureView, f32) {
        self.resolve_view_timed(key, elapsed_ms, None)
    }

    #[allow(dead_code)]
    fn resolve_view_timed(
        &self,
        key: Option<&TextureKey>,
        _global_elapsed_ms: u64,
        _anim_elapsed_secs: Option<f32>,
    ) -> (wgpu::TextureView, f32) {
        self.resolve_view(key)
    }

    fn create_screen_bg(&self, width: f32, height: f32) -> (wgpu::BindGroup, u32) {
        let u = ScreenUniform {
            transform: [1.0 / width.max(1.0), 1.0 / height.max(1.0), 0.0, 0.0],
        };
        self.gpu_cache.borrow_mut().push_screen_uniform(
            &self.device,
            &self.queue,
            &self.screen_bgl,
            &u,
        )
    }

    fn create_screen_bg_for_viewport(&self, vt: ViewportTransform) -> (wgpu::BindGroup, u32) {
        let u = ScreenUniform {
            transform: vt.uniform_vec4(),
        };
        self.gpu_cache.borrow_mut().push_screen_uniform(
            &self.device,
            &self.queue,
            &self.screen_bgl,
            &u,
        )
    }

    fn create_quad_bg(
        &self,
        uniform: &QuadUniform,
        primary_id: u64,
        primary: &wgpu::TextureView,
        secondary_id: u64,
        secondary: &wgpu::TextureView,
    ) -> (wgpu::BindGroup, u32) {
        self.create_quad_bg_with_sampler(
            uniform,
            primary_id,
            primary,
            secondary_id,
            secondary,
            self.nearest_sampling,
        )
    }

    fn create_dissolve_bg(
        &self,
        uniform: &DissolveUniform,
        from_id: u64,
        from_view: &wgpu::TextureView,
        to_id: u64,
        to_view: &wgpu::TextureView,
    ) -> (wgpu::BindGroup, u32) {
        // Sharp-Bilinear 开启时必须使用 linear_sampler 进行片元级抗闪烁插值；未开启时遵循 nearest_sampling
        let use_nearest = self.nearest_sampling && uniform.flags[0] <= 0.5;
        let sampler = if use_nearest {
            &self.nearest_sampler
        } else {
            &self.linear_sampler
        };
        self.gpu_cache.borrow_mut().push_dissolve_draw(
            &self.device,
            &self.queue,
            &self.dissolve_bgl,
            uniform,
            from_id,
            from_view,
            to_id,
            to_view,
            sampler,
            use_nearest,
        )
    }

    fn create_quad_bg_with_sampler(
        &self,
        uniform: &QuadUniform,
        primary_id: u64,
        primary: &wgpu::TextureView,
        secondary_id: u64,
        secondary: &wgpu::TextureView,
        use_nearest: bool,
    ) -> (wgpu::BindGroup, u32) {
        let sampler = if use_nearest {
            &self.nearest_sampler
        } else {
            &self.linear_sampler
        };
        self.gpu_cache.borrow_mut().push_quad_draw(
            &self.device,
            &self.queue,
            &self.quad_bgl,
            uniform,
            primary_id,
            primary,
            secondary_id,
            secondary,
            sampler,
            use_nearest,
        )
    }

    fn can_composite_layers(
        &self,
        layers: &[ResolvedLayer],
    ) -> Option<(CompositeKey, u32, u32, f32, bool)> {
        if layers.len() < 2 {
            return None;
        }
        let max_dim = self.device.limits().max_texture_dimension_2d;
        let mut base_size: Option<(u32, u32)> = None;
        let first_zoom = layers[0].zoom;
        let first_fit = layers[0].fit_to_viewport;
        let mut key_layers = Vec::with_capacity(layers.len());
        for layer in layers {
            let LayerSource::Image(p) = &layer.source else {
                return None;
            };
            if (layer.zoom - first_zoom).abs() > 1e-4
                || layer.fit_to_viewport != first_fit
                || layer.crop.is_some()
                || layer.matrixcolor != MatrixColor::default()
            {
                return None;
            }
            let tex_key = TextureKey::asset(p);
            let (w, h) = self.texture_size(&tex_key)?;
            if w == 0 || h == 0 || w > max_dim || h > max_dim {
                return None;
            }
            if base_size.is_none() {
                base_size = Some((w, h));
            }
            key_layers.push((
                tex_key,
                layer.blend == BlendMode::Multiply,
                0u32,
            ));
        }
        let (w, h) = base_size?;
        Some((CompositeKey { layers: key_layers }, w, h, first_zoom, first_fit))
    }

    fn ui_composite_key(layers: &[UiCompositeLayer]) -> CompositeKey {
        CompositeKey {
            layers: layers
                .iter()
                .map(|l| (l.texture.clone().normalized(), l.is_multiply, y_offset_key_bits(l.y_offset)))
                .collect(),
        }
    }

    fn ensure_composite_with_specs(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        key: CompositeKey,
        base_w: u32,
        base_h: u32,
        specs: &[CompositeLayerDrawSpec],
    ) {
        self.composite_tick = self.composite_tick.wrapping_add(1);
        let tick = self.composite_tick;
        let cur_frame = self.frame_tick;
        if let Some(entry) = self.composites.get_mut(&key) {
            entry.last_used = tick;
            entry.last_frame = cur_frame;
            return;
        }
        // 控制合成缓存上限（最多 6 组），避免鉴赏切换同时缓存 prev/curr 与连续切换多张 4K CG / 立绘时互相驱逐或显存堆积
        if self.composites.len() >= MAX_COMPOSITE_CACHE_ENTRIES {
            if let Some(oldest_key) = self
                .composites
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            {
                if let Some(old) = self.composites.remove(&oldest_key) {
                    self.gpu_cache.borrow_mut().evict_tex_id(old.tex.id);
                }
            }
        }
        let mips = if self.nearest_sampling {
            1
        } else {
            calc_mip_levels(base_w, base_h)
        };
        let rt = create_rt_with_mips(
            &self.device,
            base_w,
            base_h,
            mips,
            self.surface_format,
            "layered_composite",
        );
        let mip0_view = if mips > 1 {
            Some(rt.texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("layered_composite_mip0"),
                base_mip_level: 0,
                mip_level_count: Some(1),
                ..Default::default()
            }))
        } else {
            None
        };
        let target_view = mip0_view.as_ref().unwrap_or(&rt.view);
        let (screen_bg, screen_off) = self.create_screen_bg(base_w as f32, base_h as f32);
        let mut draw_items: Vec<(wgpu::BindGroup, u32, bool)> = Vec::with_capacity(specs.len());
        for spec in specs {
            let (tex_id, view, has_tex) = self.resolve_view_with_id(Some(&spec.texture));
            let u = QuadUniform {
                rect: [
                    0.0,
                    spec.y_offset * base_h as f32,
                    base_w as f32,
                    base_h as f32,
                ],
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, 1.0],
                border_color: [0.0; 4],
                params: [0.0; 4],
                color_adj: [0.0, 1.0, 1.0, has_tex],
                aux: [0.0; 4],
            };
            // 1:1 纹素级对齐或全局像素风模式使用 Nearest 采样，杜绝 diff 透明边缘在合成阶段发生跨像素渗色
            let use_nearest = spec.use_nearest || self.nearest_sampling;
            let (bg, dyn_off) = self.create_quad_bg_with_sampler(
                &u,
                tex_id,
                &view,
                self.white_tex.id,
                &self.white_tex.view,
                use_nearest,
            );
            draw_items.push((bg, dyn_off, spec.is_multiply));
        }
        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("layered_composite_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rpass.set_bind_group(0, &screen_bg, &[screen_off]);
            for (bg, dyn_off, is_mult) in &draw_items {
                if *is_mult {
                    rpass.set_pipeline(&self.quad_pipeline_multiply);
                } else {
                    rpass.set_pipeline(&self.quad_pipeline_alpha);
                }
                rpass.set_bind_group(1, bg, &[*dyn_off]);
                rpass.draw(0..6, 0..1);
            }
        }
        drop(mip0_view);
        if mips > 1 {
            self.generate_mipmaps(encoder, &rt.texture, mips, true);
        }
        if let Some(old) = self.composites.insert(
            key,
            CachedComposite {
                tex: rt,
                last_used: tick,
                last_frame: cur_frame,
            },
        ) {
            self.gpu_cache.borrow_mut().evict_tex_id(old.tex.id);
        }
    }

    fn ensure_composite_layer_set(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        layers: &[ResolvedLayer],
    ) {
        let Some((key, w, h, _, _)) = self.can_composite_layers(layers) else {
            return;
        };
        let specs: Vec<CompositeLayerDrawSpec> = layers
            .iter()
            .filter_map(|layer| {
                let LayerSource::Image(p) = &layer.source else {
                    return None;
                };
                let tex_key = TextureKey::asset(p);
                let use_nearest = self.texture_size(&tex_key) == Some((w, h));
                Some(CompositeLayerDrawSpec {
                    texture: tex_key,
                    is_multiply: layer.blend == BlendMode::Multiply,
                    y_offset: 0.0,
                    use_nearest,
                })
            })
            .collect();
        self.ensure_composite_with_specs(encoder, key, w, h, &specs);
    }

    fn ensure_composite_ui_layers(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        layers: &[UiCompositeLayer],
    ) -> Option<CompositeKey> {
        let first = layers.first()?;
        let (base_w, base_h) = self.texture_size(&first.texture)?;
        let max_dim = self.device.limits().max_texture_dimension_2d;
        if base_w == 0 || base_h == 0 || base_w > max_dim || base_h > max_dim {
            return None;
        }
        let mut specs = Vec::with_capacity(layers.len());
        for layer in layers {
            let (lw, lh) = self.texture_size(&layer.texture)?;
            let use_nearest =
                lw == base_w && lh == base_h && y_offset_key_bits(layer.y_offset) == 0;
            specs.push(CompositeLayerDrawSpec {
                texture: layer.texture.clone(),
                is_multiply: layer.is_multiply,
                y_offset: layer.y_offset,
                use_nearest,
            });
        }
        let key = Self::ui_composite_key(layers);
        self.ensure_composite_with_specs(encoder, key.clone(), base_w, base_h, &specs);
        Some(key)
    }

    fn resolve_ui_composite_view_with_id(
        &self,
        layers: &[UiCompositeLayer],
    ) -> Option<(u64, wgpu::TextureView)> {
        let first = layers.first()?;
        if layers.len() == 1 && first.y_offset.abs() <= 1e-5 {
            let (id, view, has_tex) = self.resolve_view_with_id(Some(&first.texture));
            if has_tex > 0.5 {
                Some((id, view))
            } else {
                None
            }
        } else {
            let key = Self::ui_composite_key(layers);
            self.composites
                .get(&key)
                .map(|comp| (comp.tex.id, comp.tex.view.clone()))
        }
    }

    fn ensure_composite_named_layers(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        layers: &[(String, bool)],
    ) {
        if layers.len() < 2 {
            return;
        }
        let resolved: Vec<ResolvedLayer> = layers
            .iter()
            .map(|(p, is_mult)| ResolvedLayer {
                source: LayerSource::Image(p.clone()),
                blend: if *is_mult {
                    BlendMode::Multiply
                } else {
                    BlendMode::Normal
                },
                zoom: 1.0,
                fit_to_viewport: false,
                crop: None,
                matrixcolor: MatrixColor::default(),
            })
            .collect();
        self.ensure_composite_layer_set(encoder, &resolved);
    }

    fn prepare_scene_composites(&mut self, encoder: &mut wgpu::CommandEncoder, sc: &SceneState) {
        let mut prepare_objs = |objs: &[SceneObject]| {
            for obj in objs {
                self.ensure_composite_layer_set(encoder, &obj.layers);
                if let Some(prev) = &obj.previous_layers {
                    self.ensure_composite_layer_set(encoder, prev);
                }
            }
        };
        for objs in sc.layers.values() {
            prepare_objs(objs);
        }
        if let Some(tr) = &sc.active_transition {
            if let Some(from) = &tr.from_layers {
                for objs in from.values() {
                    prepare_objs(objs);
                }
            }
        }
        if let Some(op) = &sc.outfit_panel {
            let named: Vec<(String, bool)> = op.layers.iter().map(|p| (p.clone(), false)).collect();
            self.ensure_composite_named_layers(encoder, &named);
        }
    }

    fn collect_layer_draw_items(
        &self,
        objs: &[SceneObject],
        sc: &SceneState,
        fx: TransitionFrameEffects,
        stage_bg_filter: Option<bool>,
        stage_vp: Option<[f32; 4]>,
    ) -> Vec<SceneDrawOp> {
        let mut draw_items: Vec<SceneDrawOp> = Vec::new();
        let [canvas_w, canvas_h] = self.virtual_canvas_size;
        let layer_tf = sc.layer_transforms.get("master").map(|(tf, _)| tf);
        let layer_zoom = layer_tf.map(|tf| tf.zoom).unwrap_or(1.0);
        let layer_xoff = layer_tf.map(|tf| tf.xoffset).unwrap_or(0.0);
        let layer_yoff = layer_tf.map(|tf| tf.yoffset).unwrap_or(0.0);

        // 统一计算单个图层/预合成图在当前虚拟画布或画中画舞台下的矩形、UV 与旋转锚点
        let compute_layout = |obj: &SceneObject,
                              src_w: f32,
                              src_h: f32,
                              base_uv: [f32; 4],
                              layer_zoom_val: f32,
                              fit_to_viewport: bool,
                              is_solid: bool|
         -> Option<([f32; 4], [f32; 4], [f32; 2])> {
            let reveal_bottom = obj.transform.reveal_bottom.clamp(0.0, 1.0);
            if reveal_bottom <= 0.0001 {
                return None;
            }
            let pnorm = sc.effective_mouse_parallax_norm();
            let parallax_active = sc.mouse_parallax_enabled && !sc.has_camera_transform();
            let bleed_zoom = if obj.is_scene_bg && parallax_active {
                1.008
            } else {
                1.0
            };
            let parallax_x = -pnorm[0] * 18.0 * obj.parallax_depth;
            let parallax_y = -pnorm[1] * 10.0 * obj.parallax_depth;
            let apply_shake = !fx.shake_target_bg_only || obj.is_scene_bg;
            let shake_x = if apply_shake { fx.shake_offset[0] } else { 0.0 };
            let shake_y = if apply_shake { fx.shake_offset[1] } else { 0.0 };

            let (rx, mut ry, rw, mut rh, pos_x, pos_y, flip_x, flip_y) =
                if let (true, Some([sx, sy, sw, sh])) = (obj.is_scene_bg && !obj.is_cg, stage_vp) {
                    if is_solid {
                        (
                            sx,
                            sy,
                            sw,
                            sh,
                            sx + sw * 0.5,
                            sy + sh * 0.5,
                            false,
                            false,
                        )
                    } else {
                        // 画中画舞台背景：按 spec_effects_window.md §7.1.2 cover 适配 + 防露边位移钳制
                        let cover_scale = (sw / src_w.max(1.0)).max(sh / src_h.max(1.0));
                        let scale_x = cover_scale
                            * layer_zoom_val
                            * obj.transform.zoom
                            * obj.transform.xzoom
                            * bleed_zoom
                            * layer_zoom;
                        let scale_y = cover_scale
                            * layer_zoom_val
                            * obj.transform.zoom
                            * obj.transform.yzoom
                            * bleed_zoom
                            * layer_zoom;
                        let draw_w = src_w * scale_x.abs();
                        let draw_h = src_h * scale_y.abs();
                        let req_dx = (obj.transform.xpos.resolve(sw) - sw * 0.5)
                            + obj.transform.xoffset
                            + parallax_x
                            + shake_x
                            + layer_xoff;
                        let req_dy = (obj.transform.ypos.resolve(sh) - sh * 0.5)
                            + obj.transform.yoffset
                            + parallax_y
                            + shake_y
                            + layer_yoff;
                        let max_tx = ((draw_w - sw) * 0.5).max(0.0);
                        let max_ty = ((draw_h - sh) * 0.5).max(0.0);
                        let cx = sx + sw * 0.5 + req_dx.clamp(-max_tx, max_tx);
                        let cy = sy + sh * 0.5 + req_dy.clamp(-max_ty, max_ty);
                        (
                            cx - draw_w * 0.5,
                            cy - draw_h * 0.5,
                            draw_w,
                            draw_h,
                            cx,
                            cy,
                            scale_x < 0.0,
                            scale_y < 0.0,
                        )
                    }
                } else {
                    // 常规虚拟画布布局（支持 1280×720 与 1920×1080 等任意虚拟分辨率）
                    let fit_scale = if let Some(vhs) = obj.transform.viewport_height_scale {
                        if vhs <= 0.0 {
                            (canvas_w / src_w.max(1.0)).min(canvas_h / src_h.max(1.0))
                        } else {
                            (canvas_h * vhs) / src_h.max(1.0)
                        }
                    } else if fit_to_viewport {
                        (canvas_w / src_w.max(1.0)).max(canvas_h / src_h.max(1.0))
                    } else {
                        1.0
                    };
                    let scale_x = fit_scale
                        * layer_zoom_val
                        * obj.transform.zoom
                        * obj.transform.xzoom
                        * bleed_zoom
                        * layer_zoom;
                    let scale_y = fit_scale
                        * layer_zoom_val
                        * obj.transform.zoom
                        * obj.transform.yzoom
                        * bleed_zoom
                        * layer_zoom;
                    let draw_w = src_w * scale_x.abs();
                    let draw_h = src_h * scale_y.abs();
                    let anchor_x = obj.transform.xanchor.resolve(draw_w);
                    let anchor_y = obj.transform.yanchor.resolve(draw_h);
                    let pos_x = obj.transform.xpos.resolve(canvas_w)
                        + obj.transform.xoffset
                        + parallax_x
                        + shake_x
                        + layer_xoff;
                    let pos_y = obj.transform.ypos.resolve(canvas_h)
                        + obj.transform.yoffset
                        + parallax_y
                        + shake_y
                        + layer_yoff;
                    (
                        pos_x - anchor_x,
                        pos_y - anchor_y,
                        draw_w,
                        draw_h,
                        pos_x,
                        pos_y,
                        scale_x < 0.0,
                        scale_y < 0.0,
                    )
                };

            let mut uv = base_uv;
            if flip_x {
                uv.swap(0, 2);
            }
            if flip_y {
                uv.swap(1, 3);
            }
            // 自底向上揭示（reveal_bottom < 1.0）：按底部对齐裁切顶点矩形与 UV
            if reveal_bottom < 0.9999 {
                let new_h = rh * reveal_bottom;
                let cut_top = rh - new_h;
                ry += cut_top;
                rh = new_h;
                uv[1] = uv[1] + (uv[3] - uv[1]) * (1.0 - reveal_bottom);
            }
            let anchor_u = (pos_x - rx) / rw.max(0.0001);
            let anchor_v = (pos_y - ry) / rh.max(0.0001);
            Some(([rx, ry, rw, rh], uv, [anchor_u, anchor_v]))
        };

        // 提取单图或预合成层集合的纹理与元信息（供同/异尺寸单 Pass 精确溶解使用）
        let resolve_layer_set_single_tex = |layers: &[ResolvedLayer]|
         -> Option<(u64, wgpu::TextureView, f32, f32, [f32; 4], f32, bool)> {
            if let Some((key, w, h, zoom, fit)) = self.can_composite_layers(layers) {
                if let Some(comp) = self.composites.get(&key) {
                    return Some((
                        comp.tex.id,
                        comp.tex.view.clone(),
                        w as f32,
                        h as f32,
                        [0.0, 0.0, 1.0, 1.0],
                        zoom,
                        fit,
                    ));
                }
            }
            if layers.len() == 1 {
                let layer = &layers[0];
                if let LayerSource::Image(p) = &layer.source {
                    if layer.blend == BlendMode::Normal
                        && layer.matrixcolor == MatrixColor::default()
                    {
                        let key = TextureKey::asset(p);
                        let (full_w, full_h) = self
                            .texture_size(&key)
                            .map(|(w, h)| (w as f32, h as f32))
                            .unwrap_or((canvas_w, canvas_h));
                        let (src_w, src_h, uv_rect) = if let Some([cx, cy, cw, ch]) = layer.crop {
                            let fw = full_w.max(1.0);
                            let fh = full_h.max(1.0);
                            let cw = cw.max(1.0).min(fw);
                            let ch = ch.max(1.0).min(fh);
                            (
                                cw,
                                ch,
                                [
                                    (cx / fw).clamp(0.0, 1.0),
                                    (cy / fh).clamp(0.0, 1.0),
                                    ((cx + cw) / fw).clamp(0.0, 1.0),
                                    ((cy + ch) / fh).clamp(0.0, 1.0),
                                ],
                            )
                        } else {
                            (full_w, full_h, [0.0, 0.0, 1.0, 1.0])
                        };
                        let (id, view, has_tex) = self.resolve_view_with_id(Some(&key));
                        if has_tex > 0.5 {
                            return Some((
                                id,
                                view,
                                src_w,
                                src_h,
                                uv_rect,
                                layer.zoom,
                                layer.fit_to_viewport,
                            ));
                        }
                    }
                }
            }
            None
        };

        for obj in objs {
            if let Some(want_bg) = stage_bg_filter {
                let is_stage_bg = obj.is_scene_bg && !obj.is_cg;
                if is_stage_bg != want_bg {
                    continue;
                }
            }
            let sil_color = obj.transform.silhouette_color;
            let mask_reveal = obj.transform.mask_reveal.clamp(0.0, 1.0);
            let sil_active = sil_color.is_some() && mask_reveal < 0.9999;
            let sil_rgba = sil_color.unwrap_or([0.0; 4]);
            let obj_mc = combine_matrixcolor(&obj.transform.matrixcolor, &obj.auto_lighting_mc);

            let push_single_quad = |tex_id: u64,
                                    view: &wgpu::TextureView,
                                    has_tex: f32,
                                    src_w: f32,
                                    src_h: f32,
                                    uv_rect: [f32; 4],
                                    layer_zoom_val: f32,
                                    fit_to_viewport: bool,
                                    solid_col: [f32; 4],
                                    layer_mc: &MatrixColor,
                                    alpha_scale: f32,
                                    is_mult: bool,
                                    is_solid: bool,
                                    out: &mut Vec<SceneDrawOp>| {
                let Some((rect, uv, anchor_uv)) = compute_layout(
                    obj,
                    src_w,
                    src_h,
                    uv_rect,
                    layer_zoom_val,
                    fit_to_viewport,
                    is_solid,
                ) else {
                    return;
                };
                let mc = combine_matrixcolor(&obj_mc, layer_mc);
                let mode = if sil_active { 11.0 } else { 0.0 };
                // 像素艺术抗闪烁：nearest_sampling 开启时对场景背景、角色立绘与 CG 启用 Sharp-Bilinear + linear_sampler
                let use_sharp = self.nearest_sampling && has_tex > 0.5;
                let tex_mode = if use_sharp { 2.0 } else { has_tex };
                let u = QuadUniform {
                    rect,
                    uv_rect: uv,
                    color: [
                        solid_col[0] * mc.tint[0],
                        solid_col[1] * mc.tint[1],
                        solid_col[2] * mc.tint[2],
                        solid_col[3] * obj.transform.alpha * mc.tint[3] * alpha_scale,
                    ],
                    border_color: if sil_active { sil_rgba } else { [0.0; 4] },
                    params: [0.0, 0.0, mode, 0.0],
                    color_adj: [mc.brightness, mc.contrast, mc.saturation, tex_mode],
                    aux: [anchor_uv[0], anchor_uv[1], obj.transform.rotate, mask_reveal],
                };
                let (bg, dyn_off) = self.create_quad_bg_with_sampler(
                    &u,
                    tex_id,
                    view,
                    self.white_tex.id,
                    &self.white_tex.view,
                    self.nearest_sampling && !use_sharp,
                );
                out.push(SceneDrawOp::Quad {
                    bg,
                    dyn_off,
                    is_mult,
                });
            };

            let push_layer_set = |layers: &[ResolvedLayer],
                                  alpha_scale: f32,
                                  out: &mut Vec<SceneDrawOp>| {
                if alpha_scale <= 0.002 {
                    return;
                }
                let default_mc = MatrixColor::default();
                if let Some((key, w, h, zoom, fit)) = self.can_composite_layers(layers) {
                    if let Some(comp) = self.composites.get(&key) {
                        push_single_quad(
                            comp.tex.id,
                            &comp.tex.view,
                            1.0,
                            w as f32,
                            h as f32,
                            [0.0, 0.0, 1.0, 1.0],
                            zoom,
                            fit,
                            [1.0, 1.0, 1.0, 1.0],
                            &default_mc,
                            alpha_scale,
                            false,
                            false,
                            out,
                        );
                        return;
                    }
                }
                for layer in layers {
                    let (tex_key, solid_col, is_solid) = match &layer.source {
                        LayerSource::Image(p) => {
                            (Some(TextureKey::asset(p)), [1.0, 1.0, 1.0, 1.0], false)
                        }
                        LayerSource::Solid(rgba) => (None, *rgba, true),
                        LayerSource::Video(_) => continue,
                    };

                    let (full_w, full_h) = tex_key
                        .as_ref()
                        .and_then(|k| self.texture_size(k))
                        .map(|(w, h)| (w as f32, h as f32))
                        .unwrap_or((canvas_w, canvas_h));
                    let (src_w, src_h, uv_rect) = if let Some([cx, cy, cw, ch]) = layer.crop {
                        let fw = full_w.max(1.0);
                        let fh = full_h.max(1.0);
                        let cw = cw.max(1.0).min(fw);
                        let ch = ch.max(1.0).min(fh);
                        (
                            cw,
                            ch,
                            [
                                (cx / fw).clamp(0.0, 1.0),
                                (cy / fh).clamp(0.0, 1.0),
                                ((cx + cw) / fw).clamp(0.0, 1.0),
                                ((cy + ch) / fh).clamp(0.0, 1.0),
                            ],
                        )
                    } else {
                        (full_w, full_h, [0.0, 0.0, 1.0, 1.0])
                    };
                    let fit = layer.fit_to_viewport || is_solid;
                    let (tex_id, view, has_tex) = self.resolve_view_with_id(tex_key.as_ref());
                    push_single_quad(
                        tex_id,
                        &view,
                        has_tex,
                        src_w,
                        src_h,
                        uv_rect,
                        layer.zoom,
                        fit,
                        solid_col,
                        &layer.matrixcolor,
                        alpha_scale,
                        layer.blend == BlendMode::Multiply,
                        is_solid,
                        out,
                    );
                }
            };

            if let Some(prev) = &obj.previous_layers {
                let raw_t = if obj.local_dissolve_duration > 0.0 {
                    (obj.local_dissolve_elapsed / obj.local_dissolve_duration).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let t = ease_in_out_cubic(raw_t);
                // 优先走单 Pass 精确溶解（同尺寸走 mode=3，异尺寸走 dissolve.frag 管线，零透底伪影且支持旋转/揭示/剪影）
                let blended_single_pass = if let (
                    Some((id_from, v_from, fw, fh, fuv, fzoom, ffit)),
                    Some((id_to, v_to, tw, th, tuv, tzoom, tfit)),
                ) = (
                    resolve_layer_set_single_tex(prev),
                    resolve_layer_set_single_tex(&obj.layers),
                ) {
                    if let (
                        Some((from_rect, from_uv, from_anchor_uv)),
                        Some((to_rect, to_uv, to_anchor_uv)),
                    ) = (
                        compute_layout(obj, fw, fh, fuv, fzoom, ffit, false),
                        compute_layout(obj, tw, th, tuv, tzoom, tfit, false),
                    ) {
                        let mc = &obj_mc;
                        let same_rect = (from_rect[0] - to_rect[0]).abs() < 0.5
                            && (from_rect[1] - to_rect[1]).abs() < 0.5
                            && (from_rect[2] - to_rect[2]).abs() < 0.5
                            && (from_rect[3] - to_rect[3]).abs() < 0.5
                            && (from_uv[0] - to_uv[0]).abs() < 1e-4
                            && (from_uv[1] - to_uv[1]).abs() < 1e-4
                            && (from_uv[2] - to_uv[2]).abs() < 1e-4
                            && (from_uv[3] - to_uv[3]).abs() < 1e-4;
                        if same_rect {
                            let use_sharp = self.nearest_sampling;
                            let u = QuadUniform {
                                rect: to_rect,
                                uv_rect: to_uv,
                                color: [
                                    mc.tint[0],
                                    mc.tint[1],
                                    mc.tint[2],
                                    obj.transform.alpha * mc.tint[3],
                                ],
                                border_color: if sil_active { sil_rgba } else { [0.0; 4] },
                                params: [0.0, 0.0, 3.0, t],
                                color_adj: [
                                    mc.brightness,
                                    mc.contrast,
                                    mc.saturation,
                                    if use_sharp { 2.0 } else { 1.0 },
                                ],
                                aux: [
                                    to_anchor_uv[0],
                                    to_anchor_uv[1],
                                    obj.transform.rotate,
                                    mask_reveal,
                                ],
                            };
                            let (bg, dyn_off) = self.create_quad_bg_with_sampler(
                                &u,
                                id_from,
                                &v_from,
                                id_to,
                                &v_to,
                                self.nearest_sampling && !use_sharp,
                            );
                            draw_items.push(SceneDrawOp::Quad {
                                bg,
                                dyn_off,
                                is_mult: false,
                            });
                        } else {
                            // 异尺寸双图单 Pass 溶解（精准对齐 Assets/shaders/dissolve.frag，nearest_sampling 下启用 Sharp-Bilinear）
                            let ux0 = from_rect[0].min(to_rect[0]);
                            let uy0 = from_rect[1].min(to_rect[1]);
                            let ux1 = (from_rect[0] + from_rect[2]).max(to_rect[0] + to_rect[2]);
                            let uy1 = (from_rect[1] + from_rect[3]).max(to_rect[1] + to_rect[3]);
                            let uw = (ux1 - ux0).max(1.0);
                            let uh = (uy1 - uy0).max(1.0);
                            let pivot_x = to_rect[0] + to_rect[2] * to_anchor_uv[0];
                            let pivot_y = to_rect[1] + to_rect[3] * to_anchor_uv[1];
                            let _ = from_anchor_uv;
                            let u = DissolveUniform {
                                union_rect: [ux0, uy0, uw, uh],
                                from_rect,
                                to_rect,
                                from_uv,
                                to_uv,
                                color: [
                                    mc.tint[0],
                                    mc.tint[1],
                                    mc.tint[2],
                                    obj.transform.alpha * mc.tint[3],
                                ],
                                color_adj: [mc.brightness, mc.contrast, mc.saturation, t],
                                silhouette: if sil_active { sil_rgba } else { [0.0; 4] },
                                aux: [
                                    (pivot_x - ux0) / uw,
                                    (pivot_y - uy0) / uh,
                                    obj.transform.rotate,
                                    mask_reveal,
                                ],
                                flags: [
                                    if self.nearest_sampling { 1.0 } else { 0.0 },
                                    0.0,
                                    0.0,
                                    0.0,
                                ],
                            };
                            let (bg, dyn_off) =
                                self.create_dissolve_bg(&u, id_from, &v_from, id_to, &v_to);
                            draw_items.push(SceneDrawOp::Dissolve { bg, dyn_off });
                        }
                        true
                    } else {
                        true
                    }
                } else {
                    false
                };
                if !blended_single_pass {
                    push_layer_set(prev, 1.0 - t, &mut draw_items);
                    push_layer_set(&obj.layers, t, &mut draw_items);
                }
            } else {
                push_layer_set(&obj.layers, 1.0, &mut draw_items);
            }
        }
        draw_items
    }

    #[allow(clippy::too_many_arguments)]
    fn render_draw_items_to_rt(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        label: &str,
        screen_bg: &wgpu::BindGroup,
        screen_off: u32,
        scissor: Option<[u32; 4]>,
        clear_col: wgpu::Color,
        draw_items: &[SceneDrawOp],
    ) {
        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(label),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(clear_col),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        if let Some([sx, sy, sw, sh]) = scissor {
            rpass.set_scissor_rect(sx, sy, sw, sh);
        }
        rpass.set_bind_group(0, screen_bg, &[screen_off]);
        for op in draw_items {
            match op {
                SceneDrawOp::Quad {
                    bg,
                    dyn_off,
                    is_mult,
                } => {
                    if *is_mult {
                        rpass.set_pipeline(&self.quad_pipeline_multiply);
                    } else {
                        rpass.set_pipeline(&self.quad_pipeline_alpha);
                    }
                    rpass.set_bind_group(1, bg, &[*dyn_off]);
                    rpass.draw(0..6, 0..1);
                }
                SceneDrawOp::Dissolve { bg, dyn_off } => {
                    rpass.set_pipeline(&self.dissolve_pipeline);
                    rpass.set_bind_group(1, bg, &[*dyn_off]);
                    rpass.draw(0..6, 0..1);
                }
            }
        }
    }

    fn build_stage_backdrop_and_border_ops(
        &self,
        layout: &StageLayout,
        content_virtual_rect: [f32; 4],
        rt_w: f32,
        content_h: f32,
    ) -> (Option<(wgpu::BindGroup, u32)>, Vec<(wgpu::BindGroup, u32)>) {
        let mut backdrop_op: Option<(wgpu::BindGroup, u32)> = None;
        let mut stage_border_ops: Vec<(wgpu::BindGroup, u32)> = Vec::new();
        let [sx, sy, sw, sh] = layout.viewport;

        if let Some(ref key) = layout.backdrop_texture {
            let (tex_id, view, has_tex) = self.resolve_view_with_id(Some(key));
            if has_tex > 0.5 {
                let (tw, th) = self
                    .texture_size(key)
                    .map(|(w, h)| (w as f32, h as f32))
                    .unwrap_or((rt_w, content_h));
                let xform = compute_cover_uv_xform(tw, th, rt_w, content_h, false);
                let use_sharp = self.nearest_sampling;
                let u = QuadUniform {
                    rect: content_virtual_rect,
                    uv_rect: [
                        xform[2],
                        xform[3],
                        xform[2] + xform[0],
                        xform[3] + xform[1],
                    ],
                    color: [1.0, 1.0, 1.0, 1.0],
                    border_color: [0.0; 4],
                    params: [0.0; 4],
                    color_adj: [0.0, 1.0, 1.0, if use_sharp { 2.0 } else { 1.0 }],
                    aux: [0.0; 4],
                };
                backdrop_op = Some(self.create_quad_bg_with_sampler(
                    &u,
                    tex_id,
                    &view,
                    self.white_tex.id,
                    &self.white_tex.view,
                    self.nearest_sampling && !use_sharp,
                ));
            }
        }

        if let Some(border_col) = layout.border_color {
            let bw = layout.border_width.min(sw * 0.5).min(sh * 0.5);
            if bw > 0.0 && border_col[3] > 0.001 {
                let inner_h = (sh - 2.0 * bw).max(0.0);
                let strips = [
                    [sx, sy, sw, bw],
                    [sx, sy + sh - bw, sw, bw],
                    [sx, sy + bw, bw, inner_h],
                    [sx + sw - bw, sy + bw, bw, inner_h],
                ];
                for rect in strips {
                    if rect[2] > 0.0 && rect[3] > 0.0 {
                        let u = QuadUniform {
                            rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: border_col,
                            border_color: [0.0; 4],
                            params: [0.0; 4],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        };
                        stage_border_ops.push(self.create_quad_bg(
                            &u,
                            self.white_tex.id,
                            &self.white_tex.view,
                            self.white_tex.id,
                            &self.white_tex.view,
                        ));
                    }
                }
            }
        }

        (backdrop_op, stage_border_ops)
    }

    fn prepare_stage_chrome_batch(
        &self,
        target_w: u32,
        target_h: u32,
        content_scissor: [u32; 4],
        cam_zoom: f32,
        cam_pan: [f32; 2],
    ) -> Option<(
        wgpu::BindGroup,
        u32,
        Vec<wgpu::BindGroup>,
        Vec<(u8, usize, u32, u32, [u32; 4])>,
    )> {
        if self.stage_chrome_commands.is_empty() {
            return None;
        }
        let tw = target_w.max(1);
        let th = target_h.max(1);
        let ui_vt = self
            .ui_viewport_transform(tw, th)
            .with_affine_camera(cam_zoom, cam_pan);
        let (ui_screen_bg, ui_screen_off) = self.create_screen_bg_for_viewport(ui_vt);
        let default_nearest = self.nearest_sampling;

        let mut instances: Vec<QuadUniform> =
            Vec::with_capacity(self.stage_chrome_commands.len() * 2 + 8);
        // (pipe: 0=alpha/1=multiply, bg_idx, start, end, scissor)
        let mut ops: Vec<(u8, usize, u32, u32, [u32; 4])> = Vec::with_capacity(32);
        let mut tex_bgs: Vec<wgpu::BindGroup> = Vec::with_capacity(16);
        let mut tex_bg_map: HashMap<(u64, u64, u8), usize> = HashMap::with_capacity(16);

        let get_or_create_bg = |tex_bgs: &mut Vec<wgpu::BindGroup>,
                                tex_bg_map: &mut HashMap<(u64, u64, u8), usize>,
                                primary_id: u64,
                                primary: &wgpu::TextureView,
                                secondary_id: u64,
                                secondary: &wgpu::TextureView,
                                use_nearest: bool|
         -> usize {
            let key = (primary_id, secondary_id, u8::from(use_nearest));
            if let Some(&idx) = tex_bg_map.get(&key) {
                return idx;
            }
            let bg = self.gpu_cache.borrow_mut().get_quad_inst_bg(
                &self.device,
                &self.quad_inst_bgl,
                &self.linear_sampler,
                &self.nearest_sampler,
                primary_id,
                primary,
                secondary_id,
                secondary,
                use_nearest,
            );
            let idx = tex_bgs.len();
            tex_bgs.push(bg);
            tex_bg_map.insert(key, idx);
            idx
        };

        let push_inst = |instances: &mut Vec<QuadUniform>,
                         ops: &mut Vec<(u8, usize, u32, u32, [u32; 4])>,
                         pipe: u8,
                         bg_idx: usize,
                         scissor: [u32; 4],
                         u: QuadUniform| {
            let idx = instances.len() as u32;
            instances.push(u);
            if let Some((p, b, _, end, sc)) = ops.last_mut() {
                if *p == pipe && *b == bg_idx && *end == idx && *sc == scissor {
                    *end += 1;
                    return;
                }
            }
            ops.push((pipe, bg_idx, idx, idx + 1, scissor));
        };

        let atlas_info = self.active_glyph_atlas_info();
        let (glyph_sx, glyph_sy) = atlas_info.uv_scale();
        let glyph_is_r8 = if atlas_info.is_r8 { 1.0 } else { 0.0 };
        let solid_shared_bg = get_or_create_bg(
            &mut tex_bgs,
            &mut tex_bg_map,
            atlas_info.id,
            &atlas_info.view,
            self.white_tex.id,
            &self.white_tex.view,
            true,
        );

        let mut clip_stack: Vec<[u32; 4]> = vec![content_scissor];

        for cmd in &self.stage_chrome_commands {
            let cur_scissor = *clip_stack.last().unwrap();
            match cmd {
                UiDrawCommand::PushClip(r) => {
                    let clipped = if let Some([x, y, w, h]) = ui_vt.virtual_rect_to_scissor(*r) {
                        let ix = x.max(cur_scissor[0]).min(tw);
                        let iy = y.max(cur_scissor[1]).min(th);
                        let ix2 = (x + w).min(cur_scissor[0] + cur_scissor[2]).min(tw);
                        let iy2 = (y + h).min(cur_scissor[1] + cur_scissor[3]).min(th);
                        if ix < ix2 && iy < iy2 {
                            [ix, iy, ix2 - ix, iy2 - iy]
                        } else {
                            [0, 0, 0, 0]
                        }
                    } else {
                        [0, 0, 0, 0]
                    };
                    clip_stack.push(clipped);
                }
                UiDrawCommand::PopClip => {
                    if clip_stack.len() > 1 {
                        clip_stack.pop();
                    }
                }
                UiDrawCommand::Quad { .. }
                | UiDrawCommand::RotatedQuad { .. }
                | UiDrawCommand::StyledQuad { .. }
                | UiDrawCommand::FilteredQuad { .. } => {
                    let (
                        rect,
                        uv,
                        color,
                        border_color,
                        params,
                        aux,
                        texture,
                        use_nearest,
                        color_adj_rgb,
                    ) =
                        match cmd {
                            UiDrawCommand::Quad {
                                rect,
                                uv,
                                color,
                                border_color,
                                border_width,
                                radius,
                                texture,
                            } => (
                                *rect,
                                *uv,
                                *color,
                                *border_color,
                                [*radius, *border_width, 0.0, 0.0],
                                [0.0; 4],
                                texture.as_ref(),
                                default_nearest,
                                [0.0, 1.0, 1.0],
                            ),
                            UiDrawCommand::RotatedQuad {
                                rect,
                                uv,
                                color,
                                rotation_rad,
                                texture,
                            } => (
                                *rect,
                                *uv,
                                *color,
                                [0.0; 4],
                                [0.0, 0.0, 0.0, *rotation_rad],
                                [0.0; 4],
                                texture.as_ref(),
                                default_nearest,
                                [0.0, 1.0, 1.0],
                            ),
                            UiDrawCommand::StyledQuad {
                                rect,
                                uv,
                                color,
                                border_color,
                                border_width,
                                radius,
                                texture,
                                use_linear,
                                rotation_rad,
                                ..
                            } => (
                                *rect,
                                *uv,
                                *color,
                                *border_color,
                                [*radius, *border_width, 0.0, 0.0],
                                if rotation_rad.abs() > 0.0001 {
                                    [0.5, 0.5, *rotation_rad, 0.0]
                                } else {
                                    [0.0; 4]
                                },
                                texture.as_ref(),
                                match use_linear {
                                    Some(true) => false,
                                    Some(false) => true,
                                    None => default_nearest,
                                },
                                [0.0, 1.0, 1.0],
                            ),
                            UiDrawCommand::FilteredQuad {
                                rect,
                                uv,
                                color,
                                brightness,
                                contrast,
                                saturation,
                                texture,
                            } => (
                                *rect,
                                *uv,
                                *color,
                                [0.0; 4],
                                [0.0; 4],
                                [0.0; 4],
                                texture.as_ref(),
                                false,
                                [*brightness, *contrast, *saturation],
                            ),
                            _ => unreachable!(),
                        };
                    let (tex_id, view, has_tex) = self.resolve_view_with_id(texture);
                    let use_sharp = has_tex > 0.5
                        && use_nearest
                        && !matches!(texture, Some(TextureKey::GlyphAtlas))
                        && is_full_uv_rect(uv);
                    let tex_mode = if use_sharp { 2.0 } else { has_tex };
                    let bg_idx = if has_tex < 0.5 {
                        solid_shared_bg
                    } else {
                        get_or_create_bg(
                            &mut tex_bgs,
                            &mut tex_bg_map,
                            tex_id,
                            &view,
                            self.white_tex.id,
                            &self.white_tex.view,
                            use_nearest && !use_sharp,
                        )
                    };
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        bg_idx,
                        cur_scissor,
                        QuadUniform {
                            rect,
                            uv_rect: uv,
                            color,
                            border_color,
                            params,
                            color_adj: [
                                color_adj_rgb[0],
                                color_adj_rgb[1],
                                color_adj_rgb[2],
                                tex_mode,
                            ],
                            aux,
                        },
                    );
                }
                UiDrawCommand::Slice9 {
                    rect,
                    insets,
                    color,
                    texture,
                } => {
                    let (tex_id, view, has_tex) = self.resolve_view_with_id(Some(texture));
                    let (sw, sh) = self
                        .texture_size(texture)
                        .map(|(w, h)| (w as f32, h as f32))
                        .unwrap_or((64.0, 64.0));
                    let bg_idx = if has_tex < 0.5 {
                        solid_shared_bg
                    } else {
                        get_or_create_bg(
                            &mut tex_bgs,
                            &mut tex_bg_map,
                            tex_id,
                            &view,
                            self.white_tex.id,
                            &self.white_tex.view,
                            default_nearest,
                        )
                    };
                    let [top, right, bottom, left] = *insets;
                    let xs = [
                        rect[0],
                        rect[0] + left,
                        rect[0] + rect[2] - right,
                        rect[0] + rect[2],
                    ];
                    let ys = [
                        rect[1],
                        rect[1] + top,
                        rect[1] + rect[3] - bottom,
                        rect[1] + rect[3],
                    ];
                    let us = [
                        0.0,
                        (left / sw).min(0.49),
                        (1.0 - right / sw).max(0.51),
                        1.0,
                    ];
                    let vs = [
                        0.0,
                        (top / sh).min(0.49),
                        (1.0 - bottom / sh).max(0.51),
                        1.0,
                    ];
                    for row in 0..3 {
                        for col in 0..3 {
                            let rw = (xs[col + 1] - xs[col]).max(0.0);
                            let rh = (ys[row + 1] - ys[row]).max(0.0);
                            if rw < 0.5 || rh < 0.5 {
                                continue;
                            }
                            push_inst(
                                &mut instances,
                                &mut ops,
                                0,
                                bg_idx,
                                cur_scissor,
                                QuadUniform {
                                    rect: [xs[col], ys[row], rw, rh],
                                    uv_rect: [us[col], vs[row], us[col + 1], vs[row + 1]],
                                    color: *color,
                                    border_color: [0.0; 4],
                                    params: [0.0; 4],
                                    color_adj: [0.0, 1.0, 1.0, has_tex],
                                    aux: [0.0; 4],
                                },
                            );
                        }
                    }
                }
                UiDrawCommand::IconGlow {
                    rect,
                    color,
                    sigma,
                    texture,
                } => {
                    if color[3] <= 0.001 || rect[2] <= 0.1 || rect[3] <= 0.1 {
                        continue;
                    }
                    let (tex_id, view, has_tex) = self.resolve_view_with_id(Some(texture));
                    if has_tex <= 0.5 {
                        continue;
                    }
                    let bg_idx = get_or_create_bg(
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        tex_id,
                        &view,
                        self.white_tex.id,
                        &self.white_tex.view,
                        false,
                    );
                    let w = rect[2].max(1.0);
                    let h = rect[3].max(1.0);
                    let sig = sigma.max(0.0);
                    let pad = if sig > 0.01 {
                        (sig * 3.0).ceil().max(2.0)
                    } else {
                        0.0
                    };
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        bg_idx,
                        cur_scissor,
                        QuadUniform {
                            rect: [
                                rect[0] - pad,
                                rect[1] - pad,
                                w + 2.0 * pad,
                                h + 2.0 * pad,
                            ],
                            uv_rect: [-pad / w, -pad / h, 1.0 + pad / w, 1.0 + pad / h],
                            color: *color,
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 12.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 1.0],
                            aux: [sig / w, sig / h, 0.0, 0.0],
                        },
                    );
                }
                UiDrawCommand::StateBlend {
                    rect,
                    tex_a,
                    tex_b,
                    blend_t,
                    alpha,
                } => {
                    let (ia, va, _) = self.resolve_view_with_id(Some(tex_a));
                    let (ib, vb, _) = self.resolve_view_with_id(Some(tex_b));
                    let use_sharp = default_nearest;
                    let bg_idx = get_or_create_bg(
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        ia,
                        &va,
                        ib,
                        &vb,
                        default_nearest && !use_sharp,
                    );
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        bg_idx,
                        cur_scissor,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, *alpha],
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 3.0, *blend_t],
                            color_adj: [0.0, 1.0, 1.0, if use_sharp { 2.0 } else { 1.0 }],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::GlyphRun { glyphs } => {
                    if glyphs.is_empty() {
                        continue;
                    }
                    let mut bg_linear: Option<usize> = None;
                    for g in glyphs {
                        let bg_idx = if g.blur.abs() <= 0.01 {
                            solid_shared_bg
                        } else {
                            *bg_linear.get_or_insert_with(|| {
                                get_or_create_bg(
                                    &mut tex_bgs,
                                    &mut tex_bg_map,
                                    atlas_info.id,
                                    &atlas_info.view,
                                    self.white_tex.id,
                                    &self.white_tex.view,
                                    false,
                                )
                            })
                        };
                        let scaled_uv = [
                            g.uv[0] * glyph_sx,
                            g.uv[1] * glyph_sy,
                            g.uv[2] * glyph_sx,
                            g.uv[3] * glyph_sy,
                        ];
                        push_inst(
                            &mut instances,
                            &mut ops,
                            0,
                            bg_idx,
                            cur_scissor,
                            QuadUniform {
                                rect: g.rect,
                                uv_rect: scaled_uv,
                                color: g.color,
                                border_color: scaled_uv,
                                params: [0.0, 0.0, 1.0, g.blur],
                                color_adj: [0.0, 1.0, 1.0, 1.0],
                                aux: [glyph_sx, glyph_sy, 0.0, glyph_is_r8],
                            },
                        );
                    }
                }
                UiDrawCommand::Particles { instances: parts } => {
                    for p in parts {
                        push_inst(
                            &mut instances,
                            &mut ops,
                            0,
                            solid_shared_bg,
                            cur_scissor,
                            QuadUniform {
                                rect: [p.x - p.size * 0.5, p.y - p.size * 0.5, p.size, p.size],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: p.color,
                                border_color: [0.0; 4],
                                params: [p.size * 0.5, 0.0, 0.0, 0.0],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            },
                        );
                    }
                }
                UiDrawCommand::RadialGlow { rect, color, power } => {
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        solid_shared_bg,
                        cur_scissor,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: *color,
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 4.0, *power],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::Vignette { rect, color } => {
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        solid_shared_bg,
                        cur_scissor,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: *color,
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 6.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::VerticalGradient {
                    rect,
                    top_color,
                    bottom_color,
                } => {
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        solid_shared_bg,
                        cur_scissor,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: *top_color,
                            border_color: *bottom_color,
                            params: [0.0, 0.0, 5.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::BlurredTexture {
                    rect,
                    uv,
                    texture,
                    blur_uv,
                    brightness,
                    saturation,
                    alpha,
                    style,
                } => {
                    let bucket = gaussian_blur_bucket(*blur_uv);
                    let use_gaussian_cache = *style == UiBlurStyle::Gaussian
                        && *blur_uv > 0.0005
                        && self.gaussian_blur_rt_b.is_some()
                        && self
                            .gaussian_blur_cache_key
                            .as_ref()
                            .is_some_and(|(k, b)| k == texture && *b == bucket);
                    let (tex_id, view, mode, extra, has_tex) = if use_gaussian_cache {
                        let gb = self.gaussian_blur_rt_b.as_ref().unwrap();
                        (gb.id, gb.view.clone(), 0.0, 0.0, 1.0)
                    } else {
                        let (id, v, ht) = self.resolve_view_with_id(Some(texture));
                        (id, v, 7.0, *blur_uv, ht)
                    };
                    let bg_idx = get_or_create_bg(
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        tex_id,
                        &view,
                        self.white_tex.id,
                        &self.white_tex.view,
                        false,
                    );
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        bg_idx,
                        cur_scissor,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: *uv,
                            color: [1.0, 1.0, 1.0, *alpha],
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, mode, extra],
                            color_adj: [*brightness, 1.0, *saturation, has_tex],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::CompositeLayers {
                    rect,
                    uv,
                    layers,
                    alpha,
                } => {
                    let use_sharp = default_nearest && is_full_uv_rect(*uv);
                    if layers.len() >= 2 {
                        let key = CompositeKey {
                            layers: layers
                                .iter()
                                .map(|(p, is_m)| (TextureKey::asset(p), *is_m, 0u32))
                                .collect(),
                        };
                        if let Some(comp) = self.composites.get(&key) {
                            let bg_idx = get_or_create_bg(
                                &mut tex_bgs,
                                &mut tex_bg_map,
                                comp.tex.id,
                                &comp.tex.view,
                                self.white_tex.id,
                                &self.white_tex.view,
                                default_nearest && !use_sharp,
                            );
                            push_inst(
                                &mut instances,
                                &mut ops,
                                0,
                                bg_idx,
                                cur_scissor,
                                QuadUniform {
                                    rect: *rect,
                                    uv_rect: *uv,
                                    color: [1.0, 1.0, 1.0, *alpha],
                                    border_color: [0.0; 4],
                                    params: [0.0; 4],
                                    color_adj: [0.0, 1.0, 1.0, if use_sharp { 2.0 } else { 1.0 }],
                                    aux: [0.0; 4],
                                },
                            );
                            continue;
                        }
                    }
                    for (p, is_mult) in layers {
                        let k = TextureKey::asset(p);
                        let (tex_id, view, has_tex) = self.resolve_view_with_id(Some(&k));
                        let sharp = use_sharp && has_tex > 0.5;
                        let bg_idx = get_or_create_bg(
                            &mut tex_bgs,
                            &mut tex_bg_map,
                            tex_id,
                            &view,
                            self.white_tex.id,
                            &self.white_tex.view,
                            default_nearest && !sharp,
                        );
                        push_inst(
                            &mut instances,
                            &mut ops,
                            if *is_mult { 1 } else { 0 },
                            bg_idx,
                            cur_scissor,
                            QuadUniform {
                                rect: *rect,
                                uv_rect: *uv,
                                color: [1.0, 1.0, 1.0, *alpha],
                                border_color: [0.0; 4],
                                params: [0.0; 4],
                                color_adj: [0.0, 1.0, 1.0, if sharp { 2.0 } else { has_tex }],
                                aux: [0.0; 4],
                            },
                        );
                    }
                }
                UiDrawCommand::CompositeBlend {
                    rect,
                    uv,
                    from_layers,
                    to_layers,
                    blend_t,
                    alpha,
                } => {
                    let from_view = self.resolve_ui_composite_view_with_id(from_layers);
                    let to_view = self.resolve_ui_composite_view_with_id(to_layers);
                    let t = blend_t.clamp(0.0, 1.0);
                    let use_sharp = default_nearest && is_full_uv_rect(*uv);
                    let plan = match (from_view, to_view) {
                        (None, None) => None,
                        (None, Some((tid, tv))) => Some((tid, tv, None, [0.0; 4])),
                        (Some((fid, fv)), None) => Some((fid, fv, None, [0.0; 4])),
                        (Some((fid, fv)), Some((tid, tv))) => {
                            if t >= 0.999 {
                                Some((tid, tv, None, [0.0; 4]))
                            } else if t <= 0.001 {
                                Some((fid, fv, None, [0.0; 4]))
                            } else {
                                Some((fid, fv, Some((tid, tv)), [0.0, 0.0, 3.0, t]))
                            }
                        }
                    };
                    if let Some((pid, pv, sec, params)) = plan {
                        let bg_idx = if let Some((sid, sv)) = sec {
                            get_or_create_bg(
                                &mut tex_bgs,
                                &mut tex_bg_map,
                                pid,
                                &pv,
                                sid,
                                &sv,
                                default_nearest && !use_sharp,
                            )
                        } else {
                            get_or_create_bg(
                                &mut tex_bgs,
                                &mut tex_bg_map,
                                pid,
                                &pv,
                                self.white_tex.id,
                                &self.white_tex.view,
                                default_nearest && !use_sharp,
                            )
                        };
                        push_inst(
                            &mut instances,
                            &mut ops,
                            0,
                            bg_idx,
                            cur_scissor,
                            QuadUniform {
                                rect: *rect,
                                uv_rect: *uv,
                                color: [1.0, 1.0, 1.0, *alpha],
                                border_color: [0.0; 4],
                                params,
                                color_adj: [0.0, 1.0, 1.0, if use_sharp { 2.0 } else { 1.0 }],
                                aux: [0.0; 4],
                            },
                        );
                    }
                }
                _ => {}
            }
        }

        if instances.is_empty() || ops.is_empty() {
            return None;
        }
        self.gpu_cache.borrow_mut().write_stage_chrome_instances(
            &self.device,
            &self.queue,
            &instances,
        );
        Some((ui_screen_bg, ui_screen_off, tex_bgs, ops))
    }

    #[allow(clippy::too_many_arguments)]
    fn render_scene_layers_to_rt(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        label: &str,
        screen_bg: &wgpu::BindGroup,
        screen_off: u32,
        scene_vt: ViewportTransform,
        content_virtual_rect: [f32; 4],
        content_scissor: [u32; 4],
        rt_w: f32,
        content_h: f32,
        cam_zoom: f32,
        cam_pan: [f32; 2],
        sc: &SceneState,
        fx: TransitionFrameEffects,
        objs: Option<&[SceneObject]>,
        stage_layout: Option<&StageLayout>,
    ) {
        let clear_col = if stage_layout.is_some() {
            self.clear_color
        } else {
            wgpu::Color {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            }
        };
        let (backdrop_op, stage_border_ops, stage_scissor, bg_items, fg_items) =
            if let Some(layout) = stage_layout {
                let (bd, borders) = self.build_stage_backdrop_and_border_ops(
                    layout,
                    content_virtual_rect,
                    rt_w,
                    content_h,
                );
                let sc_rect = scene_vt
                    .virtual_rect_to_scissor(layout.viewport)
                    .and_then(|r| intersect_scissor(r, content_scissor));
                let bg = objs
                    .map(|o| {
                        self.collect_layer_draw_items(
                            o,
                            sc,
                            fx,
                            Some(true),
                            Some(layout.viewport),
                        )
                    })
                    .unwrap_or_default();
                let fg = objs
                    .map(|o| {
                        self.collect_layer_draw_items(
                            o,
                            sc,
                            fx,
                            Some(false),
                            Some(layout.viewport),
                        )
                    })
                    .unwrap_or_default();
                (bd, borders, sc_rect, bg, fg)
            } else {
                let all = objs
                    .map(|o| self.collect_layer_draw_items(o, sc, fx, None, None))
                    .unwrap_or_default();
                (None, Vec::new(), Some(content_scissor), all, Vec::new())
            };

        let chrome_batch = if stage_layout.is_some() {
            let rt_w_u32 = rt_w.round().max(1.0) as u32;
            let rt_h_u32 = self
                .scene_rt
                .as_ref()
                .map(|t| t.height.max(1))
                .unwrap_or(content_h.round().max(1.0) as u32);
            self.prepare_stage_chrome_batch(rt_w_u32, rt_h_u32, content_scissor, cam_zoom, cam_pan)
        } else {
            None
        };
        let cache_guard = chrome_batch.as_ref().map(|_| self.gpu_cache.borrow());

        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(label),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(clear_col),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        rpass.set_bind_group(0, screen_bg, &[screen_off]);

        // Layer 1: 画中画外围全画布底图
        if let Some((ref bbg, boff)) = backdrop_op {
            rpass.set_scissor_rect(
                content_scissor[0],
                content_scissor[1],
                content_scissor[2],
                content_scissor[3],
            );
            rpass.set_pipeline(&self.quad_pipeline_alpha);
            rpass.set_bind_group(1, bbg, &[boff]);
            rpass.draw(0..6, 0..1);
        }

        // Layer 1.5: 舞台底框（位于舞台背景下方，还原 Flutter DecorationPosition.background 语义）
        if !stage_border_ops.is_empty() {
            rpass.set_scissor_rect(
                content_scissor[0],
                content_scissor[1],
                content_scissor[2],
                content_scissor[3],
            );
            rpass.set_pipeline(&self.quad_pipeline_alpha);
            for (bg, off) in &stage_border_ops {
                rpass.set_bind_group(1, bg, &[*off]);
                rpass.draw(0..6, 0..1);
            }
        }

        // Layer 2: 舞台背景（受 stage_scissor 裁剪，不透明背景完整盖住底框）
        if let Some(sc_r) = stage_scissor {
            rpass.set_scissor_rect(sc_r[0], sc_r[1], sc_r[2], sc_r[3]);
            for op in &bg_items {
                match op {
                    SceneDrawOp::Quad {
                        bg,
                        dyn_off,
                        is_mult,
                    } => {
                        if *is_mult {
                            rpass.set_pipeline(&self.quad_pipeline_multiply);
                        } else {
                            rpass.set_pipeline(&self.quad_pipeline_alpha);
                        }
                        rpass.set_bind_group(1, bg, &[*dyn_off]);
                        rpass.draw(0..6, 0..1);
                    }
                    SceneDrawOp::Dissolve { bg, dyn_off } => {
                        rpass.set_pipeline(&self.dissolve_pipeline);
                        rpass.set_bind_group(1, bg, &[*dyn_off]);
                        rpass.draw(0..6, 0..1);
                    }
                }
            }
        }

        // Layer 3: Stage Chrome 装饰通道（舞台背景之上、破框角色立绘与 CG 之下，使用与 Pass 3 UI 一致的 ui_vt）
        if let (Some((ui_sbg, ui_soff, tex_bgs, chrome_ops)), Some(guard)) =
            (&chrome_batch, &cache_guard)
        {
            rpass.set_bind_group(0, ui_sbg, &[*ui_soff]);
            rpass.set_vertex_buffer(0, guard.stage_chrome_instance_buf.slice(..));
            let mut active_pipe: Option<u8> = None;
            let mut active_bg: Option<usize> = None;
            let mut active_sc: Option<[u32; 4]> = None;
            for &(pipe, bg_idx, start, end, sc) in chrome_ops {
                if active_sc != Some(sc) {
                    rpass.set_scissor_rect(sc[0], sc[1], sc[2], sc[3]);
                    active_sc = Some(sc);
                }
                if active_pipe != Some(pipe) {
                    if pipe == 1 {
                        rpass.set_pipeline(&self.quad_inst_pipeline_multiply);
                    } else {
                        rpass.set_pipeline(&self.quad_inst_pipeline_alpha);
                    }
                    active_pipe = Some(pipe);
                }
                if active_bg != Some(bg_idx) {
                    rpass.set_bind_group(1, &tex_bgs[bg_idx], &[]);
                    active_bg = Some(bg_idx);
                }
                rpass.draw(0..6, start..end);
            }
            // 恢复 scene_vt ScreenUniform 供后续 Layer 4 破框立绘绘制
            rpass.set_bind_group(0, screen_bg, &[screen_off]);
        }

        // Layer 4: 破框角色立绘与 CG
        rpass.set_scissor_rect(
            content_scissor[0],
            content_scissor[1],
            content_scissor[2],
            content_scissor[3],
        );
        for op in &fg_items {
            match op {
                SceneDrawOp::Quad {
                    bg,
                    dyn_off,
                    is_mult,
                } => {
                    if *is_mult {
                        rpass.set_pipeline(&self.quad_pipeline_multiply);
                    } else {
                        rpass.set_pipeline(&self.quad_pipeline_alpha);
                    }
                    rpass.set_bind_group(1, bg, &[*dyn_off]);
                    rpass.draw(0..6, 0..1);
                }
                SceneDrawOp::Dissolve { bg, dyn_off } => {
                    rpass.set_pipeline(&self.dissolve_pipeline);
                    rpass.set_bind_group(1, bg, &[*dyn_off]);
                    rpass.draw(0..6, 0..1);
                }
            }
        }
    }

    fn encode_scene_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        scene: Option<&SceneState>,
        video_active: bool,
        transition_scope: TransitionScope,
    ) {
        let Some(scene_rt) = self.scene_rt.as_ref() else {
            return;
        };
        let [canvas_w, canvas_h] = self.virtual_canvas_size;
        let rt_w = scene_rt.width.max(1) as f32;
        let rt_h = scene_rt.height.max(1) as f32;
        let inset_px = self.effective_content_top_inset_px(rt_h);
        let content_h = (rt_h - inset_px).max(1.0);
        let (cam_zoom, cam_pan) = self.effective_scene_camera(scene);
        let base_scene_vt = self.scene_viewport_transform(scene_rt.width, scene_rt.height);
        let scene_vt = base_scene_vt.with_affine_camera(cam_zoom, cam_pan);
        let (screen_bg, screen_off) = self.create_screen_bg_for_viewport(scene_vt);
        let (base_screen_bg, base_screen_off) = self.create_screen_bg_for_viewport(base_scene_vt);
        let full_scene_rect = base_scene_vt.full_target_virtual_rect();
        let content_virtual_rect = [
            -base_scene_vt.off_x / base_scene_vt.scale_x,
            (inset_px - base_scene_vt.off_y) / base_scene_vt.scale_y,
            rt_w / base_scene_vt.scale_x,
            content_h / base_scene_vt.scale_y,
        ];
        let content_scissor = self.content_scissor_rect(scene_rt.width, scene_rt.height);

        // 画中画分层（严格对齐 Z-Order）：
        // Layer 1:   全游戏画布外围底图 stage_backdrop_texture（无舞台裁剪）
        // Layer 1.5: 舞台底框 stage_border_ops（位于背景下方，还原 Flutter DecorationPosition.background 语义）
        // Layer 2:   舞台框裁剪层 bg_draw_items（仅 Background + 仅背景 Dissolve，受 stage_scissor 裁剪）
        // Layer 3:   Stage Chrome 装饰通道 stage_chrome_commands（位于舞台背景之上、破框立绘之下）
        // Layer 4:   破框立绘与 CG 层 fg_draw_items（全游戏画布 content_scissor，绝不被舞台框裁切）
        let mut backdrop_op: Option<(wgpu::BindGroup, u32)> = None;
        let mut bg_draw_items: Vec<SceneDrawOp> = Vec::new();
        let mut bg_uses_base_screen_bg = false;
        let mut stage_border_ops: Vec<(wgpu::BindGroup, u32)> = Vec::new();
        let mut fg_draw_items: Vec<SceneDrawOp> = Vec::new();
        let mut active_stage_layout: Option<StageLayout> = None;

        if !video_active {
            if let Some(sc) = scene {
                let fx = sc.transition_effects();
                let from_objs = sc
                    .active_transition
                    .as_ref()
                    .and_then(|t| t.from_layers.as_ref())
                    .and_then(|m| m.get("master"))
                    .map(Vec::as_slice);
                let cur_objs = sc.layers.get("master").map(Vec::as_slice);

                match transition_scope {
                    TransitionScope::StageBackgroundOnly
                        if self.scene_old_rt.is_some()
                            && self.scene_new_rt.is_some()
                            && self.current_stage_layout().is_some() =>
                    {
                        // 仅画中画舞台背景区 Dissolve：外围底图、白边、破框立绘与 Pass 3 UI 均不受影响
                        let layout = self.current_stage_layout().unwrap();
                        let stage_scissor = scene_vt
                            .virtual_rect_to_scissor(layout.viewport)
                            .and_then(|r| intersect_scissor(r, content_scissor));
                        let (bd, borders) = self.build_stage_backdrop_and_border_ops(
                            &layout,
                            content_virtual_rect,
                            rt_w,
                            content_h,
                        );
                        backdrop_op = bd;
                        stage_border_ops = borders;

                        let old_rt = self.scene_old_rt.as_ref().unwrap();
                        let new_rt = self.scene_new_rt.as_ref().unwrap();
                        let old_items = from_objs
                            .map(|o| {
                                self.collect_layer_draw_items(
                                    o,
                                    sc,
                                    fx,
                                    Some(true),
                                    Some(layout.viewport),
                                )
                            })
                            .unwrap_or_default();
                        let new_items = cur_objs
                            .map(|o| {
                                self.collect_layer_draw_items(
                                    o,
                                    sc,
                                    fx,
                                    Some(true),
                                    Some(layout.viewport),
                                )
                            })
                            .unwrap_or_default();
                        self.render_draw_items_to_rt(
                            encoder,
                            &old_rt.view,
                            "scene_dissolve_old",
                            &screen_bg,
                            screen_off,
                            stage_scissor,
                            self.clear_color,
                            &old_items,
                        );
                        self.render_draw_items_to_rt(
                            encoder,
                            &new_rt.view,
                            "scene_dissolve_new",
                            &screen_bg,
                            screen_off,
                            stage_scissor,
                            self.clear_color,
                            &new_items,
                        );
                        let u = QuadUniform {
                            rect: full_scene_rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, 1.0],
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 3.0, fx.dissolve_alpha],
                            color_adj: [0.0, 1.0, 1.0, 1.0],
                            aux: [0.0; 4],
                        };
                        let (bg, dyn_off) = self.create_quad_bg_with_sampler(
                            &u,
                            old_rt.id,
                            &old_rt.view,
                            new_rt.id,
                            &new_rt.view,
                            self.nearest_sampling,
                        );
                        bg_draw_items.push(SceneDrawOp::Quad {
                            bg,
                            dyn_off,
                            is_mult: false,
                        });
                        bg_uses_base_screen_bg = true;
                        if let Some(objs) = cur_objs {
                            fg_draw_items.extend(self.collect_layer_draw_items(
                                objs,
                                sc,
                                fx,
                                Some(false),
                                Some(layout.viewport),
                            ));
                        }
                        active_stage_layout = Some(layout);
                    }
                    TransitionScope::FullContentDissolve
                        if self.scene_old_rt.is_some() && self.scene_new_rt.is_some() =>
                    {
                        // 全内容区平滑 Dissolve（含 CG、纯色/PiP 互切或非画中画模式）：
                        // 旧/新场景各自按自身布局完整渲染至 old_rt / new_rt，再于全内容区 mode=3 混合，彻底避免 CG 硬切与闪跳
                        let old_rt = self.scene_old_rt.as_ref().unwrap();
                        let new_rt = self.scene_new_rt.as_ref().unwrap();
                        let old_layout = if from_objs.is_some_and(layers_have_pip_stage_background)
                        {
                            self.fallback_stage_layout()
                        } else {
                            None
                        };
                        let new_layout = if cur_objs.is_some_and(layers_have_pip_stage_background) {
                            self.current_stage_layout()
                        } else {
                            None
                        };
                        self.render_scene_layers_to_rt(
                            encoder,
                            &old_rt.view,
                            "scene_full_dissolve_old",
                            &screen_bg,
                            screen_off,
                            scene_vt,
                            content_virtual_rect,
                            content_scissor,
                            rt_w,
                            content_h,
                            cam_zoom,
                            cam_pan,
                            sc,
                            fx,
                            from_objs,
                            old_layout.as_ref(),
                        );
                        self.render_scene_layers_to_rt(
                            encoder,
                            &new_rt.view,
                            "scene_full_dissolve_new",
                            &screen_bg,
                            screen_off,
                            scene_vt,
                            content_virtual_rect,
                            content_scissor,
                            rt_w,
                            content_h,
                            cam_zoom,
                            cam_pan,
                            sc,
                            fx,
                            cur_objs,
                            new_layout.as_ref(),
                        );
                        let u = QuadUniform {
                            rect: full_scene_rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, 1.0],
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 3.0, fx.dissolve_alpha],
                            color_adj: [0.0, 1.0, 1.0, 1.0],
                            aux: [0.0; 4],
                        };
                        let (bg, dyn_off) = self.create_quad_bg_with_sampler(
                            &u,
                            old_rt.id,
                            &old_rt.view,
                            new_rt.id,
                            &new_rt.view,
                            self.nearest_sampling,
                        );
                        bg_draw_items.push(SceneDrawOp::Quad {
                            bg,
                            dyn_off,
                            is_mult: false,
                        });
                        bg_uses_base_screen_bg = true;
                    }
                    _ => {
                        // 常规渲染 / 全内容区遮罩转场（Fade/Flash/Blink/Wipe/Squint/BodyJolt） /
                        // 全内容区 Pixel 合成转场：Pass 1 仅按阶段（旧/新）完整渲染对应布局的场景，
                        // 遮罩与 Pixel 着色器统一在 Pass 3 全部 UI 之后于全内容区执行（不遮盖 Pass 5 顶栏）。
                        let (target_objs, layout) = if fx.render_old_scene_only {
                            let old_layout = if from_objs
                                .is_some_and(layers_have_pip_stage_background)
                            {
                                self.fallback_stage_layout()
                            } else {
                                None
                            };
                            (from_objs, old_layout)
                        } else {
                            let cur_layout = if transition_scope == TransitionScope::None {
                                self.current_stage_layout()
                            } else if cur_objs.is_some_and(layers_have_pip_stage_background) {
                                self.current_stage_layout()
                            } else {
                                None
                            };
                            (cur_objs, cur_layout)
                        };

                        if let Some(ref lay) = layout {
                            let (bd, borders) = self.build_stage_backdrop_and_border_ops(
                                lay,
                                content_virtual_rect,
                                rt_w,
                                content_h,
                            );
                            backdrop_op = bd;
                            stage_border_ops = borders;
                            if let Some(objs) = target_objs {
                                bg_draw_items.extend(self.collect_layer_draw_items(
                                    objs,
                                    sc,
                                    fx,
                                    Some(true),
                                    Some(lay.viewport),
                                ));
                                fg_draw_items.extend(self.collect_layer_draw_items(
                                    objs,
                                    sc,
                                    fx,
                                    Some(false),
                                    Some(lay.viewport),
                                ));
                            }
                        } else if let Some(objs) = target_objs {
                            bg_draw_items.extend(
                                self.collect_layer_draw_items(objs, sc, fx, None, None),
                            );
                        }
                        active_stage_layout = layout;
                    }
                }
            }
        }

        let scene_clear_color = if active_stage_layout.is_some() {
            self.clear_color
        } else {
            wgpu::Color {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            }
        };
        let stage_scissor = active_stage_layout
            .as_ref()
            .and_then(|lay| scene_vt.virtual_rect_to_scissor(lay.viewport))
            .and_then(|sc| intersect_scissor(sc, content_scissor));

        // 预先构建后期视频滤镜 BindGroup 与后续效果层（squint / outfit_panel / body_jolt 暗角闪光）
        let cinematic_bg = if !video_active {
            if let (Some(sc), Some(cv_gpu)) = (scene, self.cinematic_video_gpu.as_ref()) {
                sc.cinematic_video.as_ref().and_then(|cv| {
                    let eff_op = cv.effective_opacity();
                    if eff_op <= 0.002 {
                        return None;
                    }
                    let preset = CinematicPresetParams::from_name(&cv.preset);
                    // cover-fit + 1.012 scale
                    let target_aspect = rt_w / content_h;
                    let vid_aspect = (cv_gpu.width.max(1) as f32) / (cv_gpu.height.max(1) as f32);
                    let (mut sx, mut sy) = if vid_aspect > target_aspect {
                        (target_aspect / vid_aspect, 1.0)
                    } else {
                        (1.0, vid_aspect / target_aspect)
                    };
                    sx /= 1.012;
                    sy /= 1.012;
                    let mut ox = (1.0 - sx) * 0.5;
                    let mut oy = (1.0 - sy) * 0.5;
                    if preset.glitch_drift {
                        // 复刻 style.09-cinematic.css 780ms steps(2) 离散水平错位抖动
                        let cycle = (cv.elapsed % 0.78) / 0.78;
                        if (0.76..0.80).contains(&cycle) {
                            ox += 3.0 / canvas_w;
                            oy -= 1.0 / canvas_h;
                        } else if (0.80..0.84).contains(&cycle) {
                            ox -= 2.0 / canvas_w;
                            oy += 1.0 / canvas_h;
                        }
                    }
                    // 隐藏 UI 舞台缩放/平移时同步对全屏后期视频滤镜做 UV 仿射逆变换
                    if (cam_zoom - 1.0).abs() > 0.0001
                        || cam_pan[0].abs() > 0.0001
                        || cam_pan[1].abs() > 0.0001
                    {
                        let sx_z = sx / cam_zoom;
                        let sy_z = sy / cam_zoom;
                        ox -= (cam_pan[0] / canvas_w.max(1.0)) * sx_z;
                        oy -= (cam_pan[1] / canvas_h.max(1.0)) * sy_z;
                        sx = sx_z;
                        sy = sy_z;
                    }
                    let u = CinematicUniform {
                        params0: [
                            preset.key_mode as f32,
                            preset.threshold,
                            preset.softness,
                            eff_op,
                        ],
                        params1: [
                            preset.tint_mode as f32,
                            preset.contrast,
                            preset.brightness,
                            preset.saturation,
                        ],
                        params2: [
                            preset.grayscale,
                            preset.scanline_opacity,
                            preset.vignette_opacity,
                            cv.elapsed,
                        ],
                        params3: [sx, sy, ox, oy],
                        params4: [canvas_w, canvas_h, 0.0, 0.0],
                        color_params: video_color_params(cv_gpu.color_info),
                    };
                    Some(self.gpu_cache.borrow_mut().get_cinematic_bg(
                        &self.device,
                        &self.queue,
                        &self.cinematic_bgl,
                        &u,
                        cv_gpu.id,
                        &cv_gpu.y_view,
                        &cv_gpu.uv_view,
                        &self.linear_sampler,
                    ))
                })
            } else {
                None
            }
        } else {
            None
        };

        // SKS `anime` 视频叠层（线性亮度自遮罩 `key_mode = 3.0`，零扫描线/暗角，与 `cinematic_bg` 独立）
        let anime_video_bg = if !video_active {
            if let (Some(sc), Some(av_gpu)) = (scene, self.anime_video_gpu.as_ref()) {
                sc.anime_overlay.as_ref().and_then(|anim| {
                    if !anim.is_video || anim.finished {
                        return None;
                    }
                    let target_aspect = rt_w / content_h;
                    let vid_aspect = (av_gpu.width.max(1) as f32) / (av_gpu.height.max(1) as f32);
                    let (mut sx, mut sy) = if self.viewport_fit == ViewportFit::Stretch {
                        (1.0, 1.0)
                    } else if vid_aspect > target_aspect {
                        (target_aspect / vid_aspect, 1.0)
                    } else {
                        (1.0, vid_aspect / target_aspect)
                    };
                    let mut ox = (1.0 - sx) * 0.5;
                    let mut oy = (1.0 - sy) * 0.5;
                    if (cam_zoom - 1.0).abs() > 0.0001
                        || cam_pan[0].abs() > 0.0001
                        || cam_pan[1].abs() > 0.0001
                    {
                        let sx_z = sx / cam_zoom;
                        let sy_z = sy / cam_zoom;
                        ox -= (cam_pan[0] / canvas_w.max(1.0)) * sx_z;
                        oy -= (cam_pan[1] / canvas_h.max(1.0)) * sy_z;
                        sx = sx_z;
                        sy = sy_z;
                    }
                    let u = CinematicUniform {
                        params0: [3.0, 0.0, 0.001, 1.0],
                        params1: [0.0, 1.0, 1.0, 1.0],
                        params2: [0.0, 0.0, 0.0, anim.elapsed],
                        params3: [sx, sy, ox, oy],
                        params4: [canvas_w, canvas_h, 0.0, 0.0],
                        color_params: video_color_params(av_gpu.color_info),
                    };
                    Some(self.gpu_cache.borrow_mut().get_anime_video_bg(
                        &self.device,
                        &self.queue,
                        &self.cinematic_bgl,
                        &u,
                        av_gpu.id,
                        &av_gpu.y_view,
                        &av_gpu.uv_view,
                        &self.linear_sampler,
                    ))
                })
            } else {
                None
            }
        } else {
            None
        };

        // 叠在后期视频滤镜之上的场景内叠层（SKS `anime` 动图叠层、`outfit_panel` 服饰特写条；
        // 全内容区场景转场遮罩 Fade / Flash / Blink / Wipe / Squint / BodyJolt 已统一后移至 Pass 3 UI 之后绘制）
        enum PostFxOp {
            Draw(wgpu::BindGroup, u32),
            Scissor([u32; 4]),
        }
        let default_scissor = content_scissor;
        let mut post_fx_ops: Vec<PostFxOp> = Vec::new();
        if !video_active {
            if let Some(sc) = scene {
                // SKS `anime` 场景内动图/静图叠加层（复用 `AnimStreamPool` 单纹理流式管线，
                // 位于背景/立绘/CG 与后期视频滤镜之上，留在 Pass 1 `scene_rt` 中，绝不遮盖 Pass 3 对话框、HUD 与菜单 UI）
                if let Some(anim) = &sc.anime_overlay {
                    if !anim.is_video && !anim.finished {
                        let key = TextureKey::asset(&anim.path);
                        let frame_tex: Option<&GpuTexture> = if let Some(at) =
                            self.animated_textures.get(&key)
                        {
                            let dur_s = (at.total_duration_ms as f32) / 1000.0;
                            if !anim.looping && !anim.keep && anim.elapsed > dur_s {
                                None
                            } else {
                                Some(&at.gpu_tex)
                            }
                        } else if let Some(tex) = self.textures.get(&key) {
                            if !anim.looping && !anim.keep && anim.elapsed > 1.0 {
                                None
                            } else {
                                Some(tex)
                            }
                        } else {
                            None
                        };
                        if let Some(tex) = frame_tex {
                            let u_anim = QuadUniform {
                                rect: [0.0, 0.0, canvas_w, canvas_h],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [1.0, 1.0, 1.0, 1.0],
                                border_color: [0.0; 4],
                                params: [0.0; 4],
                                color_adj: [0.0, 1.0, 1.0, 1.0],
                                aux: [0.0; 4],
                            };
                            let (bg, off) = self.create_quad_bg_with_sampler(
                                &u_anim,
                                tex.id,
                                &tex.view,
                                self.white_tex.id,
                                &self.white_tex.view,
                                self.nearest_sampling,
                            );
                            post_fx_ops.push(PostFxOp::Draw(bg, off));
                        }
                    }
                }

                // 角色服饰特写条 (outfit_panel, z-index 35-36)
                if let Some(op) = &sc.outfit_panel {
                    let a = op.fade_alpha.clamp(0.0, 1.0);
                    if a > 0.005 {
                        let u_scrim = QuadUniform {
                            rect: [0.0, 0.0, canvas_w, canvas_h],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [0.0, 0.0, 0.0, 0.42 * a],
                            border_color: [0.0; 4],
                            params: [0.0; 4],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        };
                        let (bg, off) = self.create_quad_bg(
                            &u_scrim,
                            self.white_tex.id,
                            &self.white_tex.view,
                            self.white_tex.id,
                            &self.white_tex.view,
                        );
                        post_fx_ops.push(PostFxOp::Draw(bg, off));

                        let strip_y = op.top + (1.0 - a) * 10.0;
                        let strip_h = op.height;
                        let rt_w = scene_rt.width.max(1);
                        let clip = scene_vt
                            .virtual_rect_to_scissor([0.0, strip_y, canvas_w, strip_h])
                            .unwrap_or([0, 0, 0, 0]);
                        post_fx_ops.push(PostFxOp::Scissor([0, clip[1], rt_w, clip[3]]));

                        let bg_key = TextureKey::asset(&op.background);
                        let (bg_id, bg_view, bg_has) = self.resolve_view_with_id(Some(&bg_key));
                        let u_bg = QuadUniform {
                            rect: [-48.0, strip_y - 48.0, canvas_w + 96.0, strip_h + 96.0],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, a],
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 7.0, 0.012],
                            color_adj: [-0.14, 1.0, 1.08, bg_has],
                            aux: [0.0; 4],
                        };
                        let (bg, off) = self.create_quad_bg_with_sampler(
                            &u_bg,
                            bg_id,
                            &bg_view,
                            self.white_tex.id,
                            &self.white_tex.view,
                            false,
                        );
                        post_fx_ops.push(PostFxOp::Draw(bg, off));

                        let u_shade_top = QuadUniform {
                            rect: [0.0, strip_y, canvas_w, strip_h * 0.45],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [0.0, 0.0, 0.0, 0.72 * a],
                            border_color: [0.0, 0.0, 0.0, 0.18 * a],
                            params: [0.0, 0.0, 5.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        };
                        let (bg, off) = self.create_quad_bg(
                            &u_shade_top,
                            self.white_tex.id,
                            &self.white_tex.view,
                            self.white_tex.id,
                            &self.white_tex.view,
                        );
                        post_fx_ops.push(PostFxOp::Draw(bg, off));
                        let u_shade_bot = QuadUniform {
                            rect: [0.0, strip_y + strip_h * 0.55, canvas_w, strip_h * 0.45],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [0.0, 0.0, 0.0, 0.20 * a],
                            border_color: [0.0, 0.0, 0.0, 0.76 * a],
                            params: [0.0, 0.0, 5.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        };
                        let (bg, off) = self.create_quad_bg(
                            &u_shade_bot,
                            self.white_tex.id,
                            &self.white_tex.view,
                            self.white_tex.id,
                            &self.white_tex.view,
                        );
                        post_fx_ops.push(PostFxOp::Draw(bg, off));

                        let comp_key = CompositeKey {
                            layers: op
                                .layers
                                .iter()
                                .map(|p| (TextureKey::asset(p), false, 0u32))
                                .collect(),
                        };
                        let char_w = op.character_width;
                        let char_x = (canvas_w - char_w) * 0.5;
                        let char_y = strip_y + op.current_y;
                        if let Some(comp) = self.composites.get(&comp_key) {
                            let aspect =
                                (comp.tex.height.max(1) as f32) / (comp.tex.width.max(1) as f32);
                            let char_h = char_w * aspect;
                            let use_sharp = self.nearest_sampling;
                            let u_ch = QuadUniform {
                                rect: [char_x, char_y, char_w, char_h],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [1.0, 1.0, 1.0, a],
                                border_color: [0.0; 4],
                                params: [0.0; 4],
                                color_adj: [0.0, 1.0, 1.0, if use_sharp { 2.0 } else { 1.0 }],
                                aux: [0.0; 4],
                            };
                            let (bg, off) = self.create_quad_bg_with_sampler(
                                &u_ch,
                                comp.tex.id,
                                &comp.tex.view,
                                self.white_tex.id,
                                &self.white_tex.view,
                                self.nearest_sampling && !use_sharp,
                            );
                            post_fx_ops.push(PostFxOp::Draw(bg, off));
                        } else {
                            for p in &op.layers {
                                let k = TextureKey::asset(p);
                                let (sw, sh) = self
                                    .texture_size(&k)
                                    .map(|(w, h)| (w as f32, h as f32))
                                    .unwrap_or((2062.0, 3998.0));
                                let char_h = char_w * (sh / sw.max(1.0));
                                let (tex_id, view, has_tex) = self.resolve_view_with_id(Some(&k));
                                let use_sharp = self.nearest_sampling && has_tex > 0.5;
                                let u_ch = QuadUniform {
                                    rect: [char_x, char_y, char_w, char_h],
                                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                                    color: [1.0, 1.0, 1.0, a],
                                    border_color: [0.0; 4],
                                    params: [0.0; 4],
                                    color_adj: [
                                        0.0,
                                        1.0,
                                        1.0,
                                        if use_sharp { 2.0 } else { has_tex },
                                    ],
                                    aux: [0.0; 4],
                                };
                                let (bg, off) = self.create_quad_bg_with_sampler(
                                    &u_ch,
                                    tex_id,
                                    &view,
                                    self.white_tex.id,
                                    &self.white_tex.view,
                                    self.nearest_sampling && !use_sharp,
                                );
                                post_fx_ops.push(PostFxOp::Draw(bg, off));
                            }
                        }

                        post_fx_ops.push(PostFxOp::Scissor(default_scissor));
                        for rule_y in [strip_y, strip_y + strip_h - 1.0] {
                            let u_rule = QuadUniform {
                                rect: [0.0, rule_y, canvas_w, 1.0],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [238.0 / 255.0, 234.0 / 255.0, 250.0 / 255.0, 0.28 * a],
                                border_color: [0.0; 4],
                                params: [0.0; 4],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            };
                            let (bg, off) = self.create_quad_bg(
                                &u_rule,
                                self.white_tex.id,
                                &self.white_tex.view,
                                self.white_tex.id,
                                &self.white_tex.view,
                            );
                            post_fx_ops.push(PostFxOp::Draw(bg, off));
                        }
                    }
                }
            }
        }

        // 全屏剧情视频零拉伸等比 Cover UV + 色彩元数据更新（在 begin_render_pass 前写入 uniform）
        if video_active {
            if let Some(vg) = &self.video_gpu {
                let uv_xform = if self.viewport_fit == ViewportFit::Stretch {
                    [1.0, 1.0, 0.0, 0.0]
                } else {
                    compute_cover_uv_xform(
                        vg.width.max(1) as f32,
                        vg.height.max(1) as f32,
                        rt_w,
                        content_h,
                        false,
                    )
                };
                let nv12_u = Nv12FullscreenUniform {
                    uv_xform,
                    color_params: video_color_params(vg.color_info),
                };
                self.queue
                    .write_buffer(&vg.uniform_buf, 0, bytemuck::bytes_of(&nv12_u));
            }
        }

        // FullContentDissolve 已在 render_scene_layers_to_rt 内部按旧/新布局独立绘制 stage_chrome_commands，此处避免重复叠加
        let should_draw_stage_chrome = !video_active
            && !self.stage_chrome_commands.is_empty()
            && !matches!(transition_scope, TransitionScope::FullContentDissolve);
        let stage_chrome_batch = if should_draw_stage_chrome {
            self.prepare_stage_chrome_batch(
                scene_rt.width,
                scene_rt.height,
                content_scissor,
                cam_zoom,
                cam_pan,
            )
        } else {
            None
        };
        let stage_chrome_guard = stage_chrome_batch.as_ref().map(|_| self.gpu_cache.borrow());

        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("scene_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &scene_rt.view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(scene_clear_color),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });

        if video_active {
            if let Some(vg) = &self.video_gpu {
                rpass.set_scissor_rect(
                    content_scissor[0],
                    content_scissor[1],
                    content_scissor[2],
                    content_scissor[3],
                );
                if inset_px > 0.0 {
                    rpass.set_viewport(0.0, inset_px, rt_w, content_h, 0.0, 1.0);
                }
                rpass.set_pipeline(&self.nv12_pipeline);
                rpass.set_bind_group(0, &vg.bind_group, &[]);
                rpass.draw(0..3, 0..1);
                return;
            }
        }

        rpass.set_bind_group(0, &screen_bg, &[screen_off]);

        // Layer 1: 画中画外围全画布底图（不施加 stage_scissor）
        if let Some((ref bbg, boff)) = backdrop_op {
            rpass.set_scissor_rect(
                content_scissor[0],
                content_scissor[1],
                content_scissor[2],
                content_scissor[3],
            );
            rpass.set_pipeline(&self.quad_pipeline_alpha);
            rpass.set_bind_group(1, bbg, &[boff]);
            rpass.draw(0..6, 0..1);
        }

        // Layer 1.5: 舞台底框（位于舞台背景下方，还原 Flutter DecorationPosition.background 语义：
        // 有不透明背景图时被完整遮盖，无背景或透明背景时兜底显示）
        if !stage_border_ops.is_empty() {
            rpass.set_scissor_rect(
                content_scissor[0],
                content_scissor[1],
                content_scissor[2],
                content_scissor[3],
            );
            rpass.set_pipeline(&self.quad_pipeline_alpha);
            for (bg, off) in &stage_border_ops {
                rpass.set_bind_group(1, bg, &[*off]);
                rpass.draw(0..6, 0..1);
            }
        }

        // Layer 2: 舞台背景（或非舞台模式/全屏转场下的全场景）
        let bg_scissor = if active_stage_layout.is_some() {
            stage_scissor
        } else {
            Some(content_scissor)
        };
        if let Some(sc) = bg_scissor {
            if bg_uses_base_screen_bg {
                rpass.set_bind_group(0, &base_screen_bg, &[base_screen_off]);
            }
            rpass.set_scissor_rect(sc[0], sc[1], sc[2], sc[3]);
            for op in &bg_draw_items {
                match op {
                    SceneDrawOp::Quad {
                        bg,
                        dyn_off,
                        is_mult,
                    } => {
                        if *is_mult {
                            rpass.set_pipeline(&self.quad_pipeline_multiply);
                        } else {
                            rpass.set_pipeline(&self.quad_pipeline_alpha);
                        }
                        rpass.set_bind_group(1, bg, &[*dyn_off]);
                        rpass.draw(0..6, 0..1);
                    }
                    SceneDrawOp::Dissolve { bg, dyn_off } => {
                        rpass.set_pipeline(&self.dissolve_pipeline);
                        rpass.set_bind_group(1, bg, &[*dyn_off]);
                        rpass.draw(0..6, 0..1);
                    }
                }
            }
            if bg_uses_base_screen_bg {
                rpass.set_bind_group(0, &screen_bg, &[screen_off]);
            }
        }

        // Layer 3: Stage Chrome 装饰通道（位于舞台背景之上、破框角色立绘与 CG 之下，使用与 Pass 3 UI 一致的 ui_vt）
        if let (Some((ui_sbg, ui_soff, tex_bgs, chrome_ops)), Some(guard)) =
            (&stage_chrome_batch, &stage_chrome_guard)
        {
            rpass.set_bind_group(0, ui_sbg, &[*ui_soff]);
            rpass.set_vertex_buffer(0, guard.stage_chrome_instance_buf.slice(..));
            let mut active_pipe: Option<u8> = None;
            let mut active_bg: Option<usize> = None;
            let mut active_sc: Option<[u32; 4]> = None;
            for &(pipe, bg_idx, start, end, sc) in chrome_ops {
                if active_sc != Some(sc) {
                    rpass.set_scissor_rect(sc[0], sc[1], sc[2], sc[3]);
                    active_sc = Some(sc);
                }
                if active_pipe != Some(pipe) {
                    if pipe == 1 {
                        rpass.set_pipeline(&self.quad_inst_pipeline_multiply);
                    } else {
                        rpass.set_pipeline(&self.quad_inst_pipeline_alpha);
                    }
                    active_pipe = Some(pipe);
                }
                if active_bg != Some(bg_idx) {
                    rpass.set_bind_group(1, &tex_bgs[bg_idx], &[]);
                    active_bg = Some(bg_idx);
                }
                rpass.draw(0..6, start..end);
            }
            // 恢复 scene_vt ScreenUniform 供后续 Layer 4 破框立绘与 post_fx_ops 使用
            rpass.set_bind_group(0, &screen_bg, &[screen_off]);
        }

        // Layer 4: 破框角色立绘与全屏 CG（全游戏画布 content_scissor，绝不被舞台框裁切）
        rpass.set_scissor_rect(
            content_scissor[0],
            content_scissor[1],
            content_scissor[2],
            content_scissor[3],
        );
        for op in &fg_draw_items {
            match op {
                SceneDrawOp::Quad {
                    bg,
                    dyn_off,
                    is_mult,
                } => {
                    if *is_mult {
                        rpass.set_pipeline(&self.quad_pipeline_multiply);
                    } else {
                        rpass.set_pipeline(&self.quad_pipeline_alpha);
                    }
                    rpass.set_bind_group(1, bg, &[*dyn_off]);
                    rpass.draw(0..6, 0..1);
                }
                SceneDrawOp::Dissolve { bg, dyn_off } => {
                    rpass.set_pipeline(&self.dissolve_pipeline);
                    rpass.set_bind_group(1, bg, &[*dyn_off]);
                    rpass.draw(0..6, 0..1);
                }
            }
        }

        if let Some(cbg) = &cinematic_bg {
            if inset_px > 0.0 {
                rpass.set_viewport(0.0, inset_px, rt_w, content_h, 0.0, 1.0);
            }
            rpass.set_pipeline(&self.cinematic_pipeline);
            rpass.set_bind_group(0, cbg, &[]);
            rpass.draw(0..3, 0..1);
            if inset_px > 0.0 {
                rpass.set_viewport(0.0, 0.0, rt_w, rt_h, 0.0, 1.0);
            }
        }

        if let Some(avbg) = &anime_video_bg {
            if inset_px > 0.0 {
                rpass.set_viewport(0.0, inset_px, rt_w, content_h, 0.0, 1.0);
            }
            rpass.set_pipeline(&self.cinematic_pipeline);
            rpass.set_bind_group(0, avbg, &[]);
            rpass.draw(0..3, 0..1);
            if inset_px > 0.0 {
                rpass.set_viewport(0.0, 0.0, rt_w, rt_h, 0.0, 1.0);
            }
        }

        if !post_fx_ops.is_empty() {
            rpass.set_pipeline(&self.quad_pipeline_alpha);
            rpass.set_bind_group(0, &screen_bg, &[screen_off]);
            rpass.set_scissor_rect(
                default_scissor[0],
                default_scissor[1],
                default_scissor[2],
                default_scissor[3],
            );
            for op in &post_fx_ops {
                match op {
                    PostFxOp::Scissor([x, y, w, h]) => {
                        if let Some(clipped) = intersect_scissor([*x, *y, *w, *h], content_scissor)
                        {
                            rpass.set_scissor_rect(clipped[0], clipped[1], clipped[2], clipped[3]);
                        } else {
                            rpass.set_scissor_rect(0, 0, 0, 0);
                        }
                    }
                    PostFxOp::Draw(bg, off) => {
                        rpass.set_bind_group(1, bg, &[*off]);
                        rpass.draw(0..6, 0..1);
                    }
                }
            }
        }
    }

    fn encode_scene_gaussian_blur(&self, encoder: &mut wgpu::CommandEncoder, sigma: f32) {
        let (Some(scene_rt), Some(blur_rt_a), Some(blur_rt_b)) = (
            self.scene_rt.as_ref(),
            self.blur_rt_a.as_ref(),
            self.blur_rt_b.as_ref(),
        ) else {
            return;
        };
        let bw = blur_rt_a.width.max(1) as f32;
        let bh = blur_rt_a.height.max(1) as f32;
        let sw = scene_rt.width.max(1) as f32;
        let sh = scene_rt.height.max(1) as f32;
        // 将目标逻辑 sigma 换算为半分辨率模糊 RT 上的 9-tap 高斯步长（两轮 H+V 乒乓彻底消除重影与环纹）
        let scaled_sigma = (sigma.max(0.25) * (bw / sw)).clamp(0.35, 16.0);
        let step1 = (scaled_sigma / 2.2).max(0.4);
        let step2 = (scaled_sigma / 1.4).max(0.6);
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.gaussian_blur_pipeline,
            scene_rt.id,
            &scene_rt.view,
            &blur_rt_a.view,
            [1.0 / bw, 0.0, step1, 0.0],
        );
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.gaussian_blur_pipeline,
            blur_rt_a.id,
            &blur_rt_a.view,
            &blur_rt_b.view,
            [0.0, 1.0 / bh, step1, 0.0],
        );
        if sigma > 2.5 {
            self.encode_blur_fullscreen_pass(
                encoder,
                &self.gaussian_blur_pipeline,
                blur_rt_b.id,
                &blur_rt_b.view,
                &blur_rt_a.view,
                [1.0 / bw, 0.0, step2, 0.0],
            );
            self.encode_blur_fullscreen_pass(
                encoder,
                &self.gaussian_blur_pipeline,
                blur_rt_a.id,
                &blur_rt_a.view,
                &blur_rt_b.view,
                [0.0, 1.0 / bh, step2, 0.0],
            );
        }
        let _ = sh;
    }

    fn encode_scene_filter_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        flt: &saki_scene::SceneFilterState,
        intensity: f32,
    ) {
        let (Some(scene_rt), Some(dst_rt)) = (self.scene_rt.as_ref(), self.scene_filter_rt.as_ref())
        else {
            return;
        };
        let [canvas_w, canvas_h] = self.virtual_canvas_size;
        let rt_h = scene_rt.height.max(1) as f32;
        let inset_px = self.effective_content_top_inset_px(rt_h);
        let inset_uv = (inset_px / rt_h).clamp(0.0, 0.999);
        let content_scissor = self.content_scissor_rect(scene_rt.width, scene_rt.height);
        let (area_w, area_h, uv_min, uv_max) = (canvas_w, canvas_h, [0.0, inset_uv], [1.0, 1.0]);

        let kind_f = match flt.kind {
            saki_scene::SceneFilterKind::Dreamy => 0.0,
            saki_scene::SceneFilterKind::Nostalgic => 1.0,
            saki_scene::SceneFilterKind::Blur => 2.0,
            saki_scene::SceneFilterKind::SnowMosaic => 3.0,
        };
        let phase = if flt.duration > 0.01 {
            (flt.elapsed / flt.duration).fract().abs()
        } else {
            flt.elapsed.fract().abs()
        };
        let (has_custom, custom_col) = match flt.color {
            Some(c) => (1.0, c),
            None => (0.0, [0.0; 4]),
        };
        let (blur_id, blur_view) = match flt.kind {
            saki_scene::SceneFilterKind::Blur | saki_scene::SceneFilterKind::SnowMosaic => {
                if let Some(b) = self.blur_rt_b.as_ref() {
                    (b.id, &b.view)
                } else {
                    (scene_rt.id, &scene_rt.view)
                }
            }
            _ => (scene_rt.id, &scene_rt.view),
        };
        let u = SceneFilterUniform {
            params0: [kind_f, intensity.clamp(0.0, 1.0), phase, has_custom],
            params1: [area_w, area_h, uv_min[0], uv_min[1]],
            params2: [uv_max[0], uv_max[1], 0.0, 0.0],
            custom_color: custom_col,
        };
        let bg = self.gpu_cache.borrow_mut().get_scene_filter_bg(
            &self.device,
            &self.queue,
            &self.scene_filter_bgl,
            &u,
            scene_rt.id,
            &scene_rt.view,
            blur_id,
            blur_view,
            &self.linear_sampler,
        );
        let clear_col = if self.stage_viewport.is_some() {
            self.clear_color
        } else {
            wgpu::Color::BLACK
        };
        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("scene_filter_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &dst_rt.view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(clear_col),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        rpass.set_scissor_rect(
            content_scissor[0],
            content_scissor[1],
            content_scissor[2],
            content_scissor[3],
        );
        rpass.set_pipeline(&self.scene_filter_pipeline);
        rpass.set_bind_group(0, &bg, &[]);
        rpass.draw(0..3, 0..1);
    }

    fn encode_crt_overlay_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        target_size: (u32, u32),
        dyn_op: f32,
        stat_op: f32,
    ) {
        let Some(compose_rt) = self.ui_compose_rt.as_ref() else {
            return;
        };
        let (tw, th) = (target_size.0.max(1) as f32, target_size.1.max(1) as f32);
        let ui_vt = self.ui_viewport_transform(target_size.0.max(1), target_size.1.max(1));
        let phys_inset_px = self.effective_content_top_inset_px(th);
        let top_inset_px = if phys_inset_px > 0.0 {
            // 独立顶栏已由 content_top_inset_px 物理隔离并在 Pass 5 绘制，禁止叠加 legacy crt_top_inset 双重偏移
            phys_inset_px
        } else if self.crt_top_inset > 0.01 {
            let (_, py) = ui_vt.virtual_to_physical(0.0, self.crt_top_inset);
            py.clamp(0.0, th)
        } else {
            0.0
        };
        let top_inset_uv = (top_inset_px / th).clamp(0.0, 0.999);
        let content_h = (th - top_inset_px).max(1.0);

        let (dyn_y_id, dyn_y_view, dyn_uv_id, dyn_uv_view, dyn_is_rgba, dyn_uv_xform) =
            match self.crt_video_gpu.as_ref() {
                Some(VideoSlotGpu::Nv12(v)) => {
                    // Packed-Alpha-Right：逻辑内容宽度为原始视频宽度的一半 (e.g. 1708/2 = 854 x 480)
                    let logical_w = (v.width as f32 * 0.5).max(1.0);
                    let logical_h = v.height.max(1) as f32;
                    (
                        v.id,
                        &v.y_view,
                        v.id,
                        &v.uv_view,
                        0.0,
                        compute_cover_uv_xform(logical_w, logical_h, tw, content_h, false),
                    )
                }
                Some(VideoSlotGpu::Rgba(t)) => {
                    let logical_w = (t.width as f32 * 0.5).max(1.0);
                    let logical_h = t.height.max(1) as f32;
                    (
                        t.id,
                        &t.view,
                        self.white_tex.id,
                        &self.white_tex.view,
                        1.0,
                        compute_cover_uv_xform(logical_w, logical_h, tw, content_h, false),
                    )
                }
                None => (
                    self.white_tex.id,
                    &self.white_tex.view,
                    self.white_tex.id,
                    &self.white_tex.view,
                    1.0,
                    [1.0, 1.0, 0.0, 0.0],
                ),
            };

        let (stat_id, stat_view, stat_uv_xform) =
            if let Some(ref key) = self.crt_overlay.static_texture {
                let (sid, v, has) = self.resolve_view_with_id(Some(key));
                if has > 0.5 {
                    let (sw, sh) = self
                        .texture_size(key)
                        .map(|(w, h)| (w as f32, h as f32))
                        .unwrap_or((tw, content_h));
                    (sid, v, compute_cover_uv_xform(sw, sh, tw, content_h, false))
                } else {
                    (
                        self.white_tex.id,
                        self.white_tex.view.clone(),
                        [1.0, 1.0, 0.0, 0.0],
                    )
                }
            } else {
                (
                    self.white_tex.id,
                    self.white_tex.view.clone(),
                    [1.0, 1.0, 0.0, 0.0],
                )
            };

        let dyn_color_params = self
            .crt_video_gpu
            .as_ref()
            .map(VideoSlotGpu::color_info)
            .map(video_color_params)
            .unwrap_or_else(|| video_color_params(VideoColorInfo::default()));

        let u = CrtOverlayUniform {
            params0: [dyn_op, stat_op, dyn_is_rgba, top_inset_uv],
            dyn_uv_xform,
            stat_uv_xform,
            params1: [
                if self.surface_format.is_srgb() { 1.0 } else { 0.0 },
                if self.nearest_sampling { 1.0 } else { 0.0 },
                0.0,
                0.0,
            ],
            dyn_color_params,
        };
        let static_sampler = if self.nearest_sampling {
            &self.nearest_sampler
        } else {
            &self.linear_sampler
        };
        let bg = self.gpu_cache.borrow_mut().get_crt_overlay_bg(
            &self.device,
            &self.queue,
            &self.crt_overlay_bgl,
            &u,
            (
                compose_rt.id,
                dyn_y_id,
                dyn_uv_id,
                stat_id,
                self.nearest_sampling,
            ),
            &compose_rt.view,
            dyn_y_view,
            dyn_uv_view,
            &stat_view,
            &self.linear_sampler,
            &self.nearest_sampler,
            static_sampler,
        );

        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("crt_overlay_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(self.clear_color),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        rpass.set_pipeline(&self.crt_overlay_pipeline);
        rpass.set_bind_group(0, &bg, &[]);
        rpass.draw(0..3, 0..1);
    }

    fn encode_blur_fullscreen_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::RenderPipeline,
        src_id: u64,
        src_view: &wgpu::TextureView,
        dst_view: &wgpu::TextureView,
        offset: [f32; 4],
    ) {
        let u = BlurUniform {
            texel_offset: offset,
        };
        let (bg, dyn_off) = self.gpu_cache.borrow_mut().push_blur_draw(
            &self.device,
            &self.queue,
            &self.blur_bgl,
            &u,
            src_id,
            src_view,
            &self.linear_sampler,
        );
        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("blur_fullscreen_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: dst_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        rpass.set_pipeline(pipeline);
        rpass.set_bind_group(0, &bg, &[dyn_off]);
        rpass.draw(0..3, 0..1);
    }

    fn encode_kawase_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        src_id: u64,
        src_view: &wgpu::TextureView,
        dst_view: &wgpu::TextureView,
        radius: f32,
    ) {
        let Some(blur_rt_a) = self.blur_rt_a.as_ref() else {
            return;
        };
        let bw = blur_rt_a.width.max(1) as f32;
        let bh = blur_rt_a.height.max(1) as f32;
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.blur_pipeline,
            src_id,
            src_view,
            dst_view,
            [1.0 / bw, 1.0 / bh, radius, 0.0],
        );
    }

    fn ensure_gaussian_blurred_texture(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        texture: &TextureKey,
        blur_uv: f32,
        _elapsed_ms: u64,
    ) {
        if blur_uv <= 0.0005 {
            return;
        }
        self.ensure_gaussian_blur_rts();
        let bucket = gaussian_blur_bucket(blur_uv);
        let is_animated = self.animated_textures.contains_key(texture);
        if !is_animated
            && self
                .gaussian_blur_cache_key
                .as_ref()
                .is_some_and(|(k, b)| k == texture && *b == bucket)
        {
            return;
        }
        let (src_id, src_view, has_tex) = self.resolve_view_with_id(Some(texture));
        if has_tex <= 0.5 {
            return;
        }
        let (Some(ga), Some(gb)) = (
            self.gaussian_blur_rt_a.as_ref(),
            self.gaussian_blur_rt_b.as_ref(),
        ) else {
            return;
        };

        let strength = (blur_uv / 0.045).clamp(0.0, 1.5);
        let sigma = (strength * 7.5).max(0.4);
        let (rw, rh) = (960.0_f32, 540.0_f32);

        // 两轮 H+V 可分离 9-tap 高斯乒乓模糊，消除单 Pass 径向采样环状伪影
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.gaussian_blur_pipeline,
            src_id,
            &src_view,
            &ga.view,
            [(sigma * 0.55) / rw, 0.0, 1.0, 0.0],
        );
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.gaussian_blur_pipeline,
            ga.id,
            &ga.view,
            &gb.view,
            [0.0, (sigma * 0.55) / rh, 1.0, 0.0],
        );
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.gaussian_blur_pipeline,
            gb.id,
            &gb.view,
            &ga.view,
            [(sigma * 1.15) / rw, 0.0, 1.0, 0.0],
        );
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.gaussian_blur_pipeline,
            ga.id,
            &ga.view,
            &gb.view,
            [0.0, (sigma * 1.15) / rh, 1.0, 0.0],
        );

        self.gaussian_blur_cache_key = Some((texture.clone(), bucket));
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_ui_pass(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        target_size: (u32, u32),
        scene: Option<&SceneState>,
        video_active: bool,
        has_scene: bool,
        use_scene_filter_rt: bool,
        transparent_clear: bool,
        has_masked_backdrop: bool,
        crt_active: bool,
        transition_scope: TransitionScope,
        ui_commands: &[UiDrawCommand],
    ) {
        self.last_video_rect = None;
        let (tw, th) = (target_size.0.max(1), target_size.1.max(1));
        let inset_px = self.effective_content_top_inset_px(th as f32);
        let content_h = (th as f32 - inset_px).max(1.0);
        let content_scissor = self.content_scissor_rect(tw, th);
        let default_nearest = self.nearest_sampling;
        let elapsed_ms = if self.animated_textures.is_empty() {
            0
        } else {
            self.start_instant.elapsed().as_millis() as u64
        };
        let ui_vt = self.ui_viewport_transform(tw, th);
        let scene_vt = self.scene_viewport_transform(tw, th);
        let (ui_screen_bg, ui_screen_off) = self.create_screen_bg_for_viewport(ui_vt);
        let full_target_rect = ui_vt.full_target_virtual_rect();
        let content_virtual_rect = [
            -ui_vt.off_x / ui_vt.scale_x,
            (inset_px - ui_vt.off_y) / ui_vt.scale_y,
            tw as f32 / ui_vt.scale_x,
            content_h / ui_vt.scale_y,
        ];
        let mut video_screen_bg: Option<(wgpu::BindGroup, u32)> = None;

        // 预构建批量实例化数组与去重后的持久化材质 BindGroup（稳态零 GPU 对象分配）
        enum UiBatchOp {
            DrawInstanced {
                pipe: u8, // 0=alpha, 1=multiply, 3=clear
                bg_idx: usize,
                start: u32,
                end: u32,
            },
            DrawVideoRect {
                bg: wgpu::BindGroup,
                dyn_off: u32,
                use_ui_screen: bool,
            },
            DrawGlitchRect {
                bg: wgpu::BindGroup,
                dyn_off: u32,
            },
            Scissor([u32; 4]),
            FlushAndBlur,
        }

        let mut instances: Vec<QuadUniform> = Vec::with_capacity(ui_commands.len() * 2 + 16);
        let mut ops: Vec<UiBatchOp> = Vec::with_capacity(64);
        let mut tex_bgs: Vec<wgpu::BindGroup> = Vec::with_capacity(32);
        let mut tex_bg_map: HashMap<(u64, u64, u8), usize> = HashMap::with_capacity(32);

        let get_or_create_bg = |gpu_cache: &RefCell<FrameGpuCache>,
                                device: &wgpu::Device,
                                bgl: &wgpu::BindGroupLayout,
                                linear_smp: &wgpu::Sampler,
                                nearest_smp: &wgpu::Sampler,
                                tex_bgs: &mut Vec<wgpu::BindGroup>,
                                tex_bg_map: &mut HashMap<(u64, u64, u8), usize>,
                                primary_id: u64,
                                primary: &wgpu::TextureView,
                                secondary_id: u64,
                                secondary: &wgpu::TextureView,
                                use_nearest: bool|
         -> usize {
            let key = (primary_id, secondary_id, u8::from(use_nearest));
            if let Some(&idx) = tex_bg_map.get(&key) {
                return idx;
            }
            let bg = gpu_cache.borrow_mut().get_quad_inst_bg(
                device,
                bgl,
                linear_smp,
                nearest_smp,
                primary_id,
                primary,
                secondary_id,
                secondary,
                use_nearest,
            );
            let idx = tex_bgs.len();
            tex_bgs.push(bg);
            tex_bg_map.insert(key, idx);
            idx
        };

        let push_inst = |instances: &mut Vec<QuadUniform>,
                         ops: &mut Vec<UiBatchOp>,
                         pipe: u8,
                         bg_idx: usize,
                         u: QuadUniform| {
            let idx = instances.len() as u32;
            instances.push(u);
            if let Some(UiBatchOp::DrawInstanced {
                pipe: p,
                bg_idx: b,
                end,
                ..
            }) = ops.last_mut()
            {
                if *p == pipe && *b == bg_idx && *end == idx {
                    *end += 1;
                    return;
                }
            }
            ops.push(UiBatchOp::DrawInstanced {
                pipe,
                bg_idx,
                start: idx,
                end: idx + 1,
            });
        };

        // 构造故障黑底抠像局部矩形 BindGroup（在 rect 内按 BoxFit.cover 居中裁剪，走 DynamicUniformRing + 缓存 BindGroup，稳态零分配）
        let build_glitch_bg = |slot: &VideoSlotGpu,
                               rect: [f32; 4],
                               dst_w_px: f32,
                               dst_h_px: f32,
                               opacity: f32| {
            let (vw, vh) = slot.dimensions();
            let uv_xform = compute_cover_uv_xform(vw as f32, vh as f32, dst_w_px, dst_h_px, false);
            let u = GlitchVideoUniform {
                rect,
                uv_xform,
                params: [
                    opacity.clamp(0.0, 1.0),
                    if slot.is_rgba() { 1.0 } else { 0.0 },
                    0.0,
                    0.0,
                ],
                color_params: video_color_params(slot.color_info()),
            };
            let (y_view, uv_view) = match slot {
                VideoSlotGpu::Nv12(v) => (&v.y_view, &v.uv_view),
                VideoSlotGpu::Rgba(t) => (&t.view, &self.white_tex.view),
            };
            self.gpu_cache.borrow_mut().push_glitch_video_draw(
                &self.device,
                &self.queue,
                &self.glitch_video_bgl,
                &u,
                slot.id(),
                y_view,
                uv_view,
                &self.linear_sampler,
            )
        };

        // 绘制背景视频槽（bg_video）到指定矩形的辅助闭包（支持 NV12 与 RGBA8）
        let push_bg_video_rect = |rect: [f32; 4],
                                  alpha: f32,
                                  cover: bool,
                                  instances: &mut Vec<QuadUniform>,
                                  ops: &mut Vec<UiBatchOp>,
                                  tex_bgs: &mut Vec<wgpu::BindGroup>,
                                  tex_bg_map: &mut HashMap<(u64, u64, u8), usize>| {
            let Some(slot) = self.bg_video_gpu.as_ref() else {
                return;
            };
            let (vw, vh) = slot.dimensions();
            let (draw_rect, uv_rect) = if cover {
                // Alignment.topLeft cover 裁切（对齐主菜单 mainbackground_combined.mp4）
                let xform = compute_cover_uv_xform(vw as f32, vh as f32, rect[2], rect[3], true);
                (
                    rect,
                    [
                        xform[2],
                        xform[3],
                        xform[2] + xform[0],
                        xform[3] + xform[1],
                    ],
                )
            } else {
                let fit = (rect[2] / vw.max(1) as f32).min(rect[3] / vh.max(1) as f32);
                let dw = vw as f32 * fit;
                let dh = vh as f32 * fit;
                (
                    [
                        rect[0] + (rect[2] - dw) * 0.5,
                        rect[1] + (rect[3] - dh) * 0.5,
                        dw,
                        dh,
                    ],
                    [0.0, 0.0, 1.0, 1.0],
                )
            };
            match slot {
                VideoSlotGpu::Nv12(vg) => {
                    let u = VideoRectUniform {
                        rect: draw_rect,
                        uv_rect,
                        alpha: [alpha.clamp(0.0, 1.0), 0.0, 0.0, 0.0],
                        color_params: video_color_params(vg.color_info),
                    };
                    let (bg, dyn_off) = self.gpu_cache.borrow_mut().push_nv12_rect_draw(
                        &self.device,
                        &self.queue,
                        &self.nv12_rect_bgl,
                        &u,
                        vg.id,
                        &vg.y_view,
                        &vg.uv_view,
                        &self.linear_sampler,
                    );
                    ops.push(UiBatchOp::DrawVideoRect {
                        bg,
                        dyn_off,
                        use_ui_screen: true,
                    });
                }
                VideoSlotGpu::Rgba(tex) => {
                    let bg_idx = get_or_create_bg(
                        &self.gpu_cache,
                        &self.device,
                        &self.quad_inst_bgl,
                        &self.linear_sampler,
                        &self.nearest_sampler,
                        tex_bgs,
                        tex_bg_map,
                        tex.id,
                        &tex.view,
                        self.white_tex.id,
                        &self.white_tex.view,
                        false,
                    );
                    push_inst(
                        instances,
                        ops,
                        0,
                        bg_idx,
                        QuadUniform {
                            rect: draw_rect,
                            uv_rect,
                            color: [1.0, 1.0, 1.0, alpha.clamp(0.0, 1.0)],
                            border_color: [0.0; 4],
                            params: [0.0; 4],
                            color_adj: [0.0, 1.0, 1.0, 1.0],
                            aux: [0.0; 4],
                        },
                    );
                }
            }
        };

        let has_explicit_bg_video = ui_commands
            .iter()
            .any(|c| matches!(c, UiDrawCommand::BgVideo { .. }));
        let has_explicit_glitch_video = ui_commands
            .iter()
            .any(|c| matches!(c, UiDrawCommand::GlitchVideo { .. }));

        // 若无场景且未通过 UiDrawCommand::BgVideo 显式指定，则自动在 UI 底层全画布绘制背景视频槽
        if !has_scene && !has_explicit_bg_video && self.bg_video_visible && self.bg_video_gpu.is_some()
        {
            push_bg_video_rect(
                [0.0, 0.0, self.virtual_canvas_size[0], self.virtual_canvas_size[1]],
                1.0,
                true,
                &mut instances,
                &mut ops,
                &mut tex_bgs,
                &mut tex_bg_map,
            );
        }

        // 仅当有场景/视频时才把 scene_rt（或经全屏滤镜后处理的 scene_filter_rt）blit 到主画布
        if has_scene {
            let scene_src = if use_scene_filter_rt {
                self.scene_filter_rt.as_ref().or(self.scene_rt.as_ref())
            } else {
                self.scene_rt.as_ref()
            };
            if let Some(src_rt) = scene_src {
                // 若 scene_rt 尺寸与目标表面不相等（例如 >4K 钳位缩放），强制使用 linear_sampler 避免二次最近邻畸变
                let size_mismatch = src_rt.width != tw || src_rt.height != th;
                let blit_use_nearest = if size_mismatch {
                    false
                } else {
                    default_nearest
                };
                let bg_idx = get_or_create_bg(
                    &self.gpu_cache,
                    &self.device,
                    &self.quad_inst_bgl,
                    &self.linear_sampler,
                    &self.nearest_sampler,
                    &mut tex_bgs,
                    &mut tex_bg_map,
                    src_rt.id,
                    &src_rt.view,
                    self.white_tex.id,
                    &self.white_tex.view,
                    blit_use_nearest,
                );
                push_inst(
                    &mut instances,
                    &mut ops,
                    0,
                    bg_idx,
                    QuadUniform {
                        rect: full_target_rect,
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, 1.0],
                        border_color: [0.0; 4],
                        params: [0.0; 4],
                        color_adj: [0.0, 1.0, 1.0, 1.0],
                        aux: [0.0; 4],
                    },
                );
            }
        }

        let mut clip_stack: Vec<[u32; 4]> = vec![content_scissor];
        let mut emitted_scissor: [u32; 4] = content_scissor;

        // 纯色/梯度/粒子实例不采样贴图，默认共用字形图集 BindGroup（nearest），
        // 让交替绘制的“按钮底色 + 按钮文字 + 边框 + 编辑器代码高亮”合并为极少次 GPU Instanced Draw Call！
        let atlas_info = self.active_glyph_atlas_info();
        let (glyph_sx, glyph_sy) = atlas_info.uv_scale();
        let glyph_is_r8 = if atlas_info.is_r8 { 1.0 } else { 0.0 };
        let solid_shared_bg = get_or_create_bg(
            &self.gpu_cache,
            &self.device,
            &self.quad_inst_bgl,
            &self.linear_sampler,
            &self.nearest_sampler,
            &mut tex_bgs,
            &mut tex_bg_map,
            atlas_info.id,
            &atlas_info.view,
            self.white_tex.id,
            &self.white_tex.view,
            true,
        );

        let sync_scissor =
            |clip_stack: &[[u32; 4]], emitted_scissor: &mut [u32; 4], ops: &mut Vec<UiBatchOp>| {
                let desired = *clip_stack.last().unwrap();
                if desired != *emitted_scissor {
                    *emitted_scissor = desired;
                    ops.push(UiBatchOp::Scissor(desired));
                }
            };

        for cmd in ui_commands {
            match cmd {
                UiDrawCommand::PushClip(r) => {
                    let parent = *clip_stack.last().unwrap();
                    let clipped = if let Some([x, y, w, h]) = ui_vt.virtual_rect_to_scissor(*r) {
                        let ix = x.max(parent[0]).min(tw);
                        let iy = y.max(parent[1]).min(th);
                        let ix2 = (x + w).min(parent[0] + parent[2]).min(tw);
                        let iy2 = (y + h).min(parent[1] + parent[3]).min(th);
                        // 严格保证 x + w <= tw 且 y + h <= th（WebGPU 对 setScissorRect 越界会触发验证错误）
                        if ix < ix2 && iy < iy2 {
                            [ix, iy, ix2 - ix, iy2 - iy]
                        } else {
                            [0, 0, 0, 0]
                        }
                    } else {
                        [0, 0, 0, 0]
                    };
                    clip_stack.push(clipped);
                }
                UiDrawCommand::PopClip => {
                    if clip_stack.len() > 1 {
                        clip_stack.pop();
                    }
                }
                UiDrawCommand::Quad { .. }
                | UiDrawCommand::RotatedQuad { .. }
                | UiDrawCommand::StyledQuad { .. }
                | UiDrawCommand::FilteredQuad { .. } => {
                    let (
                        rect,
                        uv,
                        color,
                        border_color,
                        params,
                        aux,
                        texture,
                        use_nearest,
                        anim_elapsed_secs,
                        color_adj_rgb,
                    ) = match cmd {
                        UiDrawCommand::Quad {
                            rect,
                            uv,
                            color,
                            border_color,
                            border_width,
                            radius,
                            texture,
                        } => (
                            *rect,
                            *uv,
                            *color,
                            *border_color,
                            [*radius, *border_width, 0.0, 0.0],
                            [0.0; 4],
                            texture.as_ref(),
                            default_nearest,
                            None,
                            [0.0, 1.0, 1.0],
                        ),
                        UiDrawCommand::RotatedQuad {
                            rect,
                            uv,
                            color,
                            rotation_rad,
                            texture,
                        } => (
                            *rect,
                            *uv,
                            *color,
                            [0.0; 4],
                            [0.0, 0.0, 0.0, *rotation_rad],
                            [0.0; 4],
                            texture.as_ref(),
                            default_nearest,
                            None,
                            [0.0, 1.0, 1.0],
                        ),
                        UiDrawCommand::StyledQuad {
                            rect,
                            uv,
                            color,
                            border_color,
                            border_width,
                            radius,
                            texture,
                            use_linear,
                            anim_elapsed_secs,
                            rotation_rad,
                        } => {
                            let use_nearest = match use_linear {
                                Some(true) => false,
                                Some(false) => true,
                                None => default_nearest,
                            };
                            let aux = if rotation_rad.abs() > 0.0001 {
                                [0.5, 0.5, *rotation_rad, 0.0]
                            } else {
                                [0.0; 4]
                            };
                            (
                                *rect,
                                *uv,
                                *color,
                                *border_color,
                                [*radius, *border_width, 0.0, 0.0],
                                aux,
                                texture.as_ref(),
                                use_nearest,
                                *anim_elapsed_secs,
                                [0.0, 1.0, 1.0],
                            )
                        }
                        UiDrawCommand::FilteredQuad {
                            rect,
                            uv,
                            color,
                            brightness,
                            contrast,
                            saturation,
                            texture,
                        } => (
                            *rect,
                            *uv,
                            *color,
                            [0.0; 4],
                            [0.0; 4],
                            [0.0; 4],
                            texture.as_ref(),
                            false,
                            None,
                            [*brightness, *contrast, *saturation],
                        ),
                        _ => unreachable!(),
                    };
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let _ = anim_elapsed_secs;
                    let (tex_id, view, has_tex) = self.resolve_view_with_id(texture);
                    // 整图像素风 UI 单图启用 Sharp-Bilinear + linear_sampler（局部裁切与字体图集保持原采样防止串色）
                    let use_sharp = has_tex > 0.5
                        && use_nearest
                        && !matches!(texture, Some(TextureKey::GlyphAtlas))
                        && is_full_uv_rect(uv);
                    let tex_mode = if use_sharp { 2.0 } else { has_tex };
                    let bg_idx = if has_tex < 0.5 {
                        solid_shared_bg
                    } else {
                        get_or_create_bg(
                            &self.gpu_cache,
                            &self.device,
                            &self.quad_inst_bgl,
                            &self.linear_sampler,
                            &self.nearest_sampler,
                            &mut tex_bgs,
                            &mut tex_bg_map,
                            tex_id,
                            &view,
                            self.white_tex.id,
                            &self.white_tex.view,
                            use_nearest && !use_sharp,
                        )
                    };
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        bg_idx,
                        QuadUniform {
                            rect,
                            uv_rect: uv,
                            color,
                            border_color,
                            params,
                            color_adj: [
                                color_adj_rgb[0],
                                color_adj_rgb[1],
                                color_adj_rgb[2],
                                tex_mode,
                            ],
                            aux,
                        },
                    );
                }
                UiDrawCommand::Slice9 {
                    rect,
                    insets,
                    color,
                    texture,
                } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let (tex_id, view, has_tex) = self.resolve_view_with_id(Some(texture));
                    let (sw, sh) = self
                        .texture_size(texture)
                        .map(|(w, h)| (w as f32, h as f32))
                        .unwrap_or((64.0, 64.0));
                    let bg_idx = if has_tex < 0.5 {
                        solid_shared_bg
                    } else {
                        get_or_create_bg(
                            &self.gpu_cache,
                            &self.device,
                            &self.quad_inst_bgl,
                            &self.linear_sampler,
                            &self.nearest_sampler,
                            &mut tex_bgs,
                            &mut tex_bg_map,
                            tex_id,
                            &view,
                            self.white_tex.id,
                            &self.white_tex.view,
                            default_nearest,
                        )
                    };
                    let [top, right, bottom, left] = *insets;
                    let xs = [
                        rect[0],
                        rect[0] + left,
                        rect[0] + rect[2] - right,
                        rect[0] + rect[2],
                    ];
                    let ys = [
                        rect[1],
                        rect[1] + top,
                        rect[1] + rect[3] - bottom,
                        rect[1] + rect[3],
                    ];
                    let us = [
                        0.0,
                        (left / sw).min(0.49),
                        (1.0 - right / sw).max(0.51),
                        1.0,
                    ];
                    let vs = [
                        0.0,
                        (top / sh).min(0.49),
                        (1.0 - bottom / sh).max(0.51),
                        1.0,
                    ];
                    for row in 0..3 {
                        for col in 0..3 {
                            let rw = (xs[col + 1] - xs[col]).max(0.0);
                            let rh = (ys[row + 1] - ys[row]).max(0.0);
                            if rw < 0.5 || rh < 0.5 {
                                continue;
                            }
                            push_inst(
                                &mut instances,
                                &mut ops,
                                0,
                                bg_idx,
                                QuadUniform {
                                    rect: [xs[col], ys[row], rw, rh],
                                    uv_rect: [us[col], vs[row], us[col + 1], vs[row + 1]],
                                    color: *color,
                                    border_color: [0.0; 4],
                                    params: [0.0; 4],
                                    color_adj: [0.0, 1.0, 1.0, has_tex],
                                    aux: [0.0; 4],
                                },
                            );
                        }
                    }
                }
                UiDrawCommand::IconGlow {
                    rect,
                    color,
                    sigma,
                    texture,
                } => {
                    if color[3] <= 0.001 || rect[2] <= 0.1 || rect[3] <= 0.1 {
                        continue;
                    }
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let (tex_id, view, has_tex) = self.resolve_view_with_id(Some(texture));
                    if has_tex <= 0.5 {
                        continue;
                    }
                    let bg_idx = get_or_create_bg(
                        &self.gpu_cache,
                        &self.device,
                        &self.quad_inst_bgl,
                        &self.linear_sampler,
                        &self.nearest_sampler,
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        tex_id,
                        &view,
                        self.white_tex.id,
                        &self.white_tex.view,
                        false,
                    );
                    let w = rect[2].max(1.0);
                    let h = rect[3].max(1.0);
                    let sig = sigma.max(0.0);
                    let pad = if sig > 0.01 {
                        (sig * 3.0).ceil().max(2.0)
                    } else {
                        0.0
                    };
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        bg_idx,
                        QuadUniform {
                            rect: [
                                rect[0] - pad,
                                rect[1] - pad,
                                w + 2.0 * pad,
                                h + 2.0 * pad,
                            ],
                            uv_rect: [-pad / w, -pad / h, 1.0 + pad / w, 1.0 + pad / h],
                            color: *color,
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 12.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 1.0],
                            aux: [sig / w, sig / h, 0.0, 0.0],
                        },
                    );
                }
                UiDrawCommand::StateBlend {
                    rect,
                    tex_a,
                    tex_b,
                    blend_t,
                    alpha,
                } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let (ia, va, _) = self.resolve_view_with_id(Some(tex_a));
                    let (ib, vb, _) = self.resolve_view_with_id(Some(tex_b));
                    let use_sharp = default_nearest;
                    let bg_idx = get_or_create_bg(
                        &self.gpu_cache,
                        &self.device,
                        &self.quad_inst_bgl,
                        &self.linear_sampler,
                        &self.nearest_sampler,
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        ia,
                        &va,
                        ib,
                        &vb,
                        default_nearest && !use_sharp,
                    );
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        bg_idx,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, *alpha],
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 3.0, *blend_t],
                            color_adj: [0.0, 1.0, 1.0, if use_sharp { 2.0 } else { 1.0 }],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::MaskedBackdrop {
                    rect,
                    mask_tex,
                    tint,
                    border_color,
                    border_width,
                    radius,
                    feather_top,
                    opacity,
                } => {
                    let eff_opacity = opacity.clamp(0.0, 1.0);
                    if eff_opacity <= 0.0005 {
                        continue;
                    }
                    let Some(blur_rt_b) = self.blur_rt_b.as_ref() else {
                        continue;
                    };
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    ops.push(UiBatchOp::FlushAndBlur);
                    let (mask_id, mask_view, has_mask) =
                        self.resolve_view_with_id(mask_tex.as_ref());
                    let bg_idx = get_or_create_bg(
                        &self.gpu_cache,
                        &self.device,
                        &self.quad_inst_bgl,
                        &self.linear_sampler,
                        &self.nearest_sampler,
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        blur_rt_b.id,
                        &blur_rt_b.view,
                        mask_id,
                        &mask_view,
                        false,
                    );
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        bg_idx,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: *tint,
                            border_color: *border_color,
                            params: [*radius, *border_width, 2.0, 1.0],
                            color_adj: [0.0, 1.0, 1.0, has_mask],
                            aux: [feather_top.clamp(0.0, 1.0), eff_opacity, 0.0, 0.0],
                        },
                    );
                }
                UiDrawCommand::GlyphRun { glyphs } => {
                    if glyphs.is_empty() {
                        continue;
                    }
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let mut bg_linear: Option<usize> = None;
                    for g in glyphs {
                        let bg_idx = if g.blur.abs() <= 0.01 {
                            solid_shared_bg
                        } else {
                            *bg_linear.get_or_insert_with(|| {
                                get_or_create_bg(
                                    &self.gpu_cache,
                                    &self.device,
                                    &self.quad_inst_bgl,
                                    &self.linear_sampler,
                                    &self.nearest_sampler,
                                    &mut tex_bgs,
                                    &mut tex_bg_map,
                                    atlas_info.id,
                                    &atlas_info.view,
                                    self.white_tex.id,
                                    &self.white_tex.view,
                                    false,
                                )
                            })
                        };
                        let scaled_uv = [
                            g.uv[0] * glyph_sx,
                            g.uv[1] * glyph_sy,
                            g.uv[2] * glyph_sx,
                            g.uv[3] * glyph_sy,
                        ];
                        push_inst(
                            &mut instances,
                            &mut ops,
                            0,
                            bg_idx,
                            QuadUniform {
                                rect: g.rect,
                                uv_rect: scaled_uv,
                                color: g.color,
                                // mode=1 下 border_color 携带单字形图集 UV 边界，供 9-tap 柔光防邻字渗色
                                border_color: scaled_uv,
                                params: [0.0, 0.0, 1.0, g.blur],
                                color_adj: [0.0, 1.0, 1.0, 1.0],
                                aux: [glyph_sx, glyph_sy, 0.0, glyph_is_r8],
                            },
                        );
                    }
                }
                UiDrawCommand::Particles { instances: parts } => {
                    if parts.is_empty() {
                        continue;
                    }
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    for p in parts {
                        push_inst(
                            &mut instances,
                            &mut ops,
                            0,
                            solid_shared_bg,
                            QuadUniform {
                                rect: [p.x - p.size * 0.5, p.y - p.size * 0.5, p.size, p.size],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: p.color,
                                border_color: [0.0; 4],
                                params: [p.size * 0.5, 0.0, 0.0, 0.0],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            },
                        );
                    }
                }
                UiDrawCommand::RadialGlow { rect, color, power } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        solid_shared_bg,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: *color,
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 4.0, *power],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::Vignette { rect, color } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        solid_shared_bg,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: *color,
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 6.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::VerticalGradient {
                    rect,
                    top_color,
                    bottom_color,
                } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        solid_shared_bg,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: *top_color,
                            border_color: *bottom_color,
                            params: [0.0, 0.0, 5.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::BlurredTexture {
                    rect,
                    uv,
                    texture,
                    blur_uv,
                    brightness,
                    saturation,
                    alpha,
                    style,
                } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let bucket = gaussian_blur_bucket(*blur_uv);
                    let use_gaussian_cache = *style == UiBlurStyle::Gaussian
                        && *blur_uv > 0.0005
                        && self.gaussian_blur_rt_b.is_some()
                        && self
                            .gaussian_blur_cache_key
                            .as_ref()
                            .is_some_and(|(k, b)| k == texture && *b == bucket);
                    let (tex_id, view, mode, extra, has_tex) = if use_gaussian_cache {
                        let gb = self.gaussian_blur_rt_b.as_ref().unwrap();
                        (gb.id, gb.view.clone(), 0.0, 0.0, 1.0)
                    } else {
                        let (id, v, ht) = self.resolve_view_with_id(Some(texture));
                        (id, v, 7.0, *blur_uv, ht)
                    };
                    let bg_idx = get_or_create_bg(
                        &self.gpu_cache,
                        &self.device,
                        &self.quad_inst_bgl,
                        &self.linear_sampler,
                        &self.nearest_sampler,
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        tex_id,
                        &view,
                        self.white_tex.id,
                        &self.white_tex.view,
                        false,
                    );
                    push_inst(
                        &mut instances,
                        &mut ops,
                        0,
                        bg_idx,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: *uv,
                            color: [1.0, 1.0, 1.0, *alpha],
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, mode, extra],
                            color_adj: [*brightness, 1.0, *saturation, has_tex],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::CompositeLayers {
                    rect,
                    uv,
                    layers,
                    alpha,
                } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let use_sharp = default_nearest && is_full_uv_rect(*uv);
                    if layers.len() >= 2 {
                        let key = CompositeKey {
                            layers: layers
                                .iter()
                                .map(|(p, is_m)| (TextureKey::asset(p), *is_m, 0u32))
                                .collect(),
                        };
                        if let Some(comp) = self.composites.get(&key) {
                            let bg_idx = get_or_create_bg(
                                &self.gpu_cache,
                                &self.device,
                                &self.quad_inst_bgl,
                                &self.linear_sampler,
                                &self.nearest_sampler,
                                &mut tex_bgs,
                                &mut tex_bg_map,
                                comp.tex.id,
                                &comp.tex.view,
                                self.white_tex.id,
                                &self.white_tex.view,
                                default_nearest && !use_sharp,
                            );
                            push_inst(
                                &mut instances,
                                &mut ops,
                                0,
                                bg_idx,
                                QuadUniform {
                                    rect: *rect,
                                    uv_rect: *uv,
                                    color: [1.0, 1.0, 1.0, *alpha],
                                    border_color: [0.0; 4],
                                    params: [0.0; 4],
                                    color_adj: [0.0, 1.0, 1.0, if use_sharp { 2.0 } else { 1.0 }],
                                    aux: [0.0; 4],
                                },
                            );
                            continue;
                        }
                    }
                    for (p, is_mult) in layers {
                        let k = TextureKey::asset(p);
                        let (tex_id, view, has_tex) = self.resolve_view_with_id(Some(&k));
                        let sharp = use_sharp && has_tex > 0.5;
                        let bg_idx = get_or_create_bg(
                            &self.gpu_cache,
                            &self.device,
                            &self.quad_inst_bgl,
                            &self.linear_sampler,
                            &self.nearest_sampler,
                            &mut tex_bgs,
                            &mut tex_bg_map,
                            tex_id,
                            &view,
                            self.white_tex.id,
                            &self.white_tex.view,
                            default_nearest && !sharp,
                        );
                        push_inst(
                            &mut instances,
                            &mut ops,
                            if *is_mult { 1 } else { 0 },
                            bg_idx,
                            QuadUniform {
                                rect: *rect,
                                uv_rect: *uv,
                                color: [1.0, 1.0, 1.0, *alpha],
                                border_color: [0.0; 4],
                                params: [0.0; 4],
                                color_adj: [0.0, 1.0, 1.0, if sharp { 2.0 } else { has_tex }],
                                aux: [0.0; 4],
                            },
                        );
                    }
                }
                UiDrawCommand::CompositeBlend {
                    rect,
                    uv,
                    from_layers,
                    to_layers,
                    blend_t,
                    alpha,
                } => {
                    let from_view = self.resolve_ui_composite_view_with_id(from_layers);
                    let to_view = self.resolve_ui_composite_view_with_id(to_layers);
                    let t = blend_t.clamp(0.0, 1.0);
                    let use_sharp = default_nearest && is_full_uv_rect(*uv);
                    enum BlendDraw {
                        Single(u64, wgpu::TextureView),
                        Mix(u64, wgpu::TextureView, u64, wgpu::TextureView, f32),
                    }
                    let plan = match (from_view, to_view) {
                        (None, None) => None,
                        (None, Some((tid, tv))) => Some(BlendDraw::Single(tid, tv)),
                        (Some((fid, fv)), None) => Some(BlendDraw::Single(fid, fv)),
                        (Some((fid, fv)), Some((tid, tv))) => {
                            if t >= 0.999 {
                                Some(BlendDraw::Single(tid, tv))
                            } else if t <= 0.001 {
                                Some(BlendDraw::Single(fid, fv))
                            } else {
                                Some(BlendDraw::Mix(fid, fv, tid, tv, t))
                            }
                        }
                    };
                    if let Some(draw_plan) = plan {
                        sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                        let (bg_idx, params) = match draw_plan {
                            BlendDraw::Single(vid, v) => (
                                get_or_create_bg(
                                    &self.gpu_cache,
                                    &self.device,
                                    &self.quad_inst_bgl,
                                    &self.linear_sampler,
                                    &self.nearest_sampler,
                                    &mut tex_bgs,
                                    &mut tex_bg_map,
                                    vid,
                                    &v,
                                    self.white_tex.id,
                                    &self.white_tex.view,
                                    default_nearest && !use_sharp,
                                ),
                                [0.0; 4],
                            ),
                            BlendDraw::Mix(fid, fv, tid, tv, mix_t) => (
                                get_or_create_bg(
                                    &self.gpu_cache,
                                    &self.device,
                                    &self.quad_inst_bgl,
                                    &self.linear_sampler,
                                    &self.nearest_sampler,
                                    &mut tex_bgs,
                                    &mut tex_bg_map,
                                    fid,
                                    &fv,
                                    tid,
                                    &tv,
                                    default_nearest && !use_sharp,
                                ),
                                [0.0, 0.0, 3.0, mix_t],
                            ),
                        };
                        push_inst(
                            &mut instances,
                            &mut ops,
                            0,
                            bg_idx,
                            QuadUniform {
                                rect: *rect,
                                uv_rect: *uv,
                                color: [1.0, 1.0, 1.0, *alpha],
                                border_color: [0.0; 4],
                                params,
                                color_adj: [0.0, 1.0, 1.0, if use_sharp { 2.0 } else { 1.0 }],
                                aux: [0.0; 4],
                            },
                        );
                    }
                }
                UiDrawCommand::VideoRect { rect, alpha } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    self.last_video_rect = Some(*rect);
                    if let Some(vg) = &self.video_gpu {
                        if video_screen_bg.is_none() {
                            video_screen_bg = Some(self.create_screen_bg_for_viewport(scene_vt));
                        }
                        let vw = vg.width.max(1) as f32;
                        let vh = vg.height.max(1) as f32;
                        let fit = (rect[2] / vw).min(rect[3] / vh);
                        let dw = vw * fit;
                        let dh = vh * fit;
                        let dx = rect[0] + (rect[2] - dw) * 0.5;
                        let dy = rect[1] + (rect[3] - dh) * 0.5;
                        let u = VideoRectUniform {
                            rect: [dx, dy, dw, dh],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            alpha: [*alpha, 0.0, 0.0, 0.0],
                            color_params: video_color_params(vg.color_info),
                        };
                        let (bg, dyn_off) = self.gpu_cache.borrow_mut().push_nv12_rect_draw(
                            &self.device,
                            &self.queue,
                            &self.nv12_rect_bgl,
                            &u,
                            vg.id,
                            &vg.y_view,
                            &vg.uv_view,
                            &self.linear_sampler,
                        );
                        ops.push(UiBatchOp::DrawVideoRect {
                            bg,
                            dyn_off,
                            use_ui_screen: false,
                        });
                    } else if self.external_video_underlay {
                        push_inst(
                            &mut instances,
                            &mut ops,
                            3,
                            solid_shared_bg,
                            QuadUniform {
                                rect: *rect,
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [0.0, 0.0, 0.0, 0.0],
                                border_color: [0.0; 4],
                                params: [0.0, 0.0, 8.0, 0.0],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            },
                        );
                    }
                }
                UiDrawCommand::BgVideo { rect, alpha, cover } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    push_bg_video_rect(
                        *rect,
                        *alpha,
                        *cover,
                        &mut instances,
                        &mut ops,
                        &mut tex_bgs,
                        &mut tex_bg_map,
                    );
                }
                UiDrawCommand::GlitchVideo { rect, opacity } => {
                    if rect[2] > 0.0 && rect[3] > 0.0 {
                        if let Some(slot) = self.glitch_video_gpu.as_ref() {
                            let eff_op = (opacity.clamp(0.0, 1.0) * self.glitch_video_opacity)
                                .clamp(0.0, 1.0);
                            if eff_op > 0.001 {
                                let parent = *clip_stack.last().unwrap();
                                if let Some([x, y, w, h]) = ui_vt.virtual_rect_to_scissor(*rect) {
                                    let ix = x.max(parent[0]).min(tw);
                                    let iy = y.max(parent[1]).min(th);
                                    let ix2 = (x + w).min(parent[0] + parent[2]).min(tw);
                                    let iy2 = (y + h).min(parent[1] + parent[3]).min(th);
                                    if ix < ix2 && iy < iy2 {
                                        let sc = [ix, iy, ix2 - ix, iy2 - iy];
                                        if sc != emitted_scissor {
                                            emitted_scissor = sc;
                                            ops.push(UiBatchOp::Scissor(sc));
                                        }
                                        let dst_w_px = (rect[2] * ui_vt.scale_x).max(1.0);
                                        let dst_h_px = (rect[3] * ui_vt.scale_y).max(1.0);
                                        let (bg, dyn_off) = build_glitch_bg(
                                            slot,
                                            *rect,
                                            dst_w_px,
                                            dst_h_px,
                                            eff_op,
                                        );
                                        ops.push(UiBatchOp::DrawGlitchRect { bg, dyn_off });
                                        sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // 若未通过 UiDrawCommand::GlitchVideo 显式放置，但 glitch_video 槽有帧，则在全部 UI 之上（CRT 之下）自动叠绘全内容区
        if !has_explicit_glitch_video {
            if let Some(slot) = self.glitch_video_gpu.as_ref() {
                if self.glitch_video_opacity > 0.001 {
                    if emitted_scissor != content_scissor {
                        emitted_scissor = content_scissor;
                        ops.push(UiBatchOp::Scissor(content_scissor));
                    }
                    let (bg, dyn_off) = build_glitch_bg(
                        slot,
                        content_virtual_rect,
                        tw as f32,
                        content_h,
                        self.glitch_video_opacity,
                    );
                    ops.push(UiBatchOp::DrawGlitchRect { bg, dyn_off });
                }
            }
        }

        // 全内容区场景转场遮罩（Fade / Flash / Blink / Wipe / Squint / BodyJolt）：
        // 统一置于 Pass 3 全部 UI 之后、Pass 4 CRT 之前，按 content_virtual_rect + content_scissor 铺满整个游戏内容区
        // （完整覆盖外围底图、舞台、白边、破框立绘、CG 与 Pass 3 HUD/UI，绝不遮盖 Pass 5 独立无边框顶栏）。
        if !video_active {
            if let Some(sc) = scene {
                let fx = sc.transition_effects();
                let has_overlay_fx = (fx.squint_alpha > 0.005 && fx.squint_progress > 0.005)
                    || fx.jolt_flash > 0.005
                    || (fx.wipe_progress > 0.001 && fx.wipe_progress < 0.999)
                    || (fx.blink_progress > 0.001 && fx.blink_progress < 0.999)
                    || fx.fade_color[3] > 0.005;
                if has_overlay_fx {
                    if emitted_scissor != content_scissor {
                        ops.push(UiBatchOp::Scissor(content_scissor));
                    }
                    let [fx0, fy0, fw, fh] = content_virtual_rect;

                    // 1. `squint` 上下羽化眯眼黑幕
                    if fx.squint_alpha > 0.005 && fx.squint_progress > 0.005 {
                        let band = fh / 3.0;
                        let feather = (band * 0.48)
                            .min(fh * 0.14)
                            .min(fx.squint_feather_px.max(12.0));
                        let top_y = fy0 - band + band * fx.squint_progress;
                        let bottom_y = fy0 + fh - band * fx.squint_progress;
                        let a = fx.squint_alpha.clamp(0.0, 1.0);

                        let top_solid_h = (top_y + band - feather - fy0).max(0.0);
                        if top_solid_h > 0.5 {
                            push_inst(
                                &mut instances,
                                &mut ops,
                                0,
                                solid_shared_bg,
                                QuadUniform {
                                    rect: [fx0, fy0, fw, top_solid_h],
                                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                                    color: [0.0, 0.0, 0.0, a],
                                    border_color: [0.0; 4],
                                    params: [0.0; 4],
                                    color_adj: [0.0, 1.0, 1.0, 0.0],
                                    aux: [0.0; 4],
                                },
                            );
                        }
                        push_inst(
                            &mut instances,
                            &mut ops,
                            0,
                            solid_shared_bg,
                            QuadUniform {
                                rect: [fx0, top_y + band - feather, fw, feather + 1.0],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [0.0, 0.0, 0.0, a],
                                border_color: [0.0, 0.0, 0.0, 0.0],
                                params: [0.0, 0.0, 5.0, 0.0],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            },
                        );
                        push_inst(
                            &mut instances,
                            &mut ops,
                            0,
                            solid_shared_bg,
                            QuadUniform {
                                rect: [fx0, bottom_y, fw, feather + 1.0],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [0.0, 0.0, 0.0, 0.0],
                                border_color: [0.0, 0.0, 0.0, a],
                                params: [0.0, 0.0, 5.0, 0.0],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            },
                        );
                        let bot_solid_y = bottom_y + feather;
                        let bot_solid_h = (fy0 + fh - bot_solid_y).max(0.0);
                        if bot_solid_h > 0.5 {
                            push_inst(
                                &mut instances,
                                &mut ops,
                                0,
                                solid_shared_bg,
                                QuadUniform {
                                    rect: [fx0, bot_solid_y, fw, bot_solid_h],
                                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                                    color: [0.0, 0.0, 0.0, a],
                                    border_color: [0.0; 4],
                                    params: [0.0; 4],
                                    color_adj: [0.0, 1.0, 1.0, 0.0],
                                    aux: [0.0; 4],
                                },
                            );
                        }
                    }

                    // 2. `body_jolt` 全内容区深红暗角闪光
                    if fx.jolt_flash > 0.005 {
                        push_inst(
                            &mut instances,
                            &mut ops,
                            0,
                            solid_shared_bg,
                            QuadUniform {
                                rect: content_virtual_rect,
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [0.36, 0.02, 0.02, fx.jolt_flash.clamp(0.0, 0.8)],
                                border_color: [0.0; 4],
                                params: [0.0, 0.0, 6.0, 0.0],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            },
                        );
                    }

                    // 3. SKS `with wipe` 全内容区旋转扇形擦除（fs_quad_inst mode=13）
                    if fx.wipe_progress > 0.001 && fx.wipe_progress < 0.999 {
                        push_inst(
                            &mut instances,
                            &mut ops,
                            0,
                            solid_shared_bg,
                            QuadUniform {
                                rect: content_virtual_rect,
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [0.0, 0.0, 0.0, 1.0],
                                border_color: [0.0; 4],
                                params: [0.0, 0.0, 13.0, fx.wipe_progress],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            },
                        );
                    }

                    // 4. SKS `with blink` / `eyeopen` 全内容区双段睁眼转场
                    if fx.blink_progress > 0.001 && fx.blink_progress < 0.999 {
                        let p = fx.blink_progress.clamp(0.0, 1.0);
                        if p <= 0.5 {
                            let t = (p / 0.5).clamp(0.0, 1.0);
                            let ease_in = t * t * (1.26 - 0.26 * t);
                            if ease_in > 0.002 {
                                push_inst(
                                    &mut instances,
                                    &mut ops,
                                    0,
                                    solid_shared_bg,
                                    QuadUniform {
                                        rect: [fx0, fy0, fw, fh],
                                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                                        color: [0.0, 0.0, 0.0, ease_in.clamp(0.0, 1.0)],
                                        border_color: [0.0; 4],
                                        params: [0.0; 4],
                                        color_adj: [0.0, 1.0, 1.0, 0.0],
                                        aux: [0.0; 4],
                                    },
                                );
                            }
                        } else {
                            let t = ((p - 0.5) / 0.5).clamp(0.0, 1.0);
                            let inv = 1.0 - t;
                            let ease_out = 1.0 - inv * inv * (1.26 - 0.26 * inv);
                            let close_frac = (1.0 - ease_out).clamp(0.0, 1.0);
                            let half_h = fh * 0.5 * close_frac;
                            let open_ramp = ((1.0 - close_frac) * 5.0).clamp(0.0, 1.0);
                            let feather = (fh * 0.08 * open_ramp).min(half_h);
                            let top_solid = (half_h - feather).max(0.0);

                            if top_solid > 0.5 {
                                push_inst(
                                    &mut instances,
                                    &mut ops,
                                    0,
                                    solid_shared_bg,
                                    QuadUniform {
                                        rect: [fx0, fy0, fw, top_solid],
                                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                                        color: [0.0, 0.0, 0.0, 1.0],
                                        border_color: [0.0; 4],
                                        params: [0.0; 4],
                                        color_adj: [0.0, 1.0, 1.0, 0.0],
                                        aux: [0.0; 4],
                                    },
                                );
                            }
                            if feather > 0.5 {
                                push_inst(
                                    &mut instances,
                                    &mut ops,
                                    0,
                                    solid_shared_bg,
                                    QuadUniform {
                                        rect: [fx0, fy0 + top_solid, fw, feather + 1.0],
                                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                                        color: [0.0, 0.0, 0.0, 1.0],
                                        border_color: [0.0, 0.0, 0.0, 0.0],
                                        params: [0.0, 0.0, 5.0, 0.0],
                                        color_adj: [0.0, 1.0, 1.0, 0.0],
                                        aux: [0.0; 4],
                                    },
                                );
                                let bot_y = fy0 + fh - half_h;
                                push_inst(
                                    &mut instances,
                                    &mut ops,
                                    0,
                                    solid_shared_bg,
                                    QuadUniform {
                                        rect: [fx0, bot_y, fw, feather + 1.0],
                                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                                        color: [0.0, 0.0, 0.0, 0.0],
                                        border_color: [0.0, 0.0, 0.0, 1.0],
                                        params: [0.0, 0.0, 5.0, 0.0],
                                        color_adj: [0.0, 1.0, 1.0, 0.0],
                                        aux: [0.0; 4],
                                    },
                                );
                            }
                            let bot_solid_y = fy0 + fh - top_solid;
                            if top_solid > 0.5 {
                                push_inst(
                                    &mut instances,
                                    &mut ops,
                                    0,
                                    solid_shared_bg,
                                    QuadUniform {
                                        rect: [fx0, bot_solid_y, fw, top_solid],
                                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                                        color: [0.0, 0.0, 0.0, 1.0],
                                        border_color: [0.0; 4],
                                        params: [0.0; 4],
                                        color_adj: [0.0, 1.0, 1.0, 0.0],
                                        aux: [0.0; 4],
                                    },
                                );
                            }
                        }
                    }

                    // 5. 全局 Fade / Flash 颜色遮罩（覆盖整个内容区含 HUD/UI，不含 Pass 5 顶栏）
                    if fx.fade_color[3] > 0.005 {
                        push_inst(
                            &mut instances,
                            &mut ops,
                            0,
                            solid_shared_bg,
                            QuadUniform {
                                rect: content_virtual_rect,
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: fx.fade_color,
                                border_color: [0.0; 4],
                                params: [0.0; 4],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            },
                        );
                    }
                }
            }
        }

        // 按需倍增持久化实例缓冲（稳态零 GPU Buffer 分配）并一次写完本帧所有实例
        if instances.len() > self.ui_instance_cap {
            let new_cap = instances.len().next_power_of_two().max(4096);
            self.ui_instance_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("ui_instance_buf"),
                size: (new_cap * std::mem::size_of::<QuadUniform>()) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.ui_instance_cap = new_cap;
            let mut cache = self.gpu_cache.borrow_mut();
            cache.extra_buffer_alloc_count = cache.extra_buffer_alloc_count.saturating_add(1);
        }
        if !instances.is_empty() {
            self.queue
                .write_buffer(&self.ui_instance_buf, 0, bytemuck::cast_slice(&instances));
        }

        self.last_ui_instances = instances.len();
        let clear_color = if transparent_clear {
            wgpu::Color::TRANSPARENT
        } else {
            self.clear_color
        };
        let mut draw_calls = 0usize;

        macro_rules! begin_ui_rpass {
            ($enc:expr, $view:expr, $load:expr, $scissor:expr) => {{
                let mut rp = $enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("ui_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: $view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: $load,
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                rp.set_pipeline(&self.quad_inst_pipeline_alpha);
                rp.set_bind_group(0, &ui_screen_bg, &[ui_screen_off]);
                rp.set_vertex_buffer(0, self.ui_instance_buf.slice(..));
                let sc = $scissor;
                rp.set_scissor_rect(sc[0], sc[1], sc[2], sc[3]);
                rp
            }};
        }

        let full_pixel_active =
            !video_active && matches!(transition_scope, TransitionScope::FullContentComposite);
        let use_transition_src_rt = full_pixel_active && crt_active;
        let use_compose_rt = has_masked_backdrop || crt_active || full_pixel_active;
        let (render_target_id, render_target_view) = if use_transition_src_rt {
            let rt = self
                .ui_transition_rt
                .as_ref()
                .expect("ui_transition_rt ensured before fullscreen Pixel + CRT");
            (rt.id, &rt.view)
        } else if use_compose_rt {
            let rt = self
                .ui_compose_rt
                .as_ref()
                .expect("ui_compose_rt ensured before MaskedBackdrop/CRT/Pixel");
            (rt.id, &rt.view)
        } else {
            (0u64, target_view)
        };

        {
            let mut current_scissor: [u32; 4] = content_scissor;
            let mut first_pass = true;
            for segment in ops.split(|op| matches!(op, UiBatchOp::FlushAndBlur)) {
                if !first_pass && has_masked_backdrop {
                    if let (Some(blur_a), Some(blur_b)) =
                        (self.blur_rt_a.as_ref(), self.blur_rt_b.as_ref())
                    {
                        self.encode_kawase_pass(
                            encoder,
                            render_target_id,
                            render_target_view,
                            &blur_a.view,
                            1.5,
                        );
                        self.encode_kawase_pass(
                            encoder,
                            blur_a.id,
                            &blur_a.view,
                            &blur_b.view,
                            2.5,
                        );
                    }
                }
                let load = if first_pass {
                    wgpu::LoadOp::Clear(clear_color)
                } else {
                    wgpu::LoadOp::Load
                };
                first_pass = false;
                if !segment.is_empty() {
                    let mut rp = begin_ui_rpass!(encoder, render_target_view, load, current_scissor);
                    // 0=inst_alpha, 1=inst_multiply, 2=video_rect, 3=inst_clear, 4=glitch
                    let mut active_pipe = 0u8;
                    let mut active_bg: Option<usize> = None;

                    for op in segment {
                        match op {
                            UiBatchOp::Scissor([x, y, w, h]) => {
                                current_scissor = [*x, *y, *w, *h];
                                rp.set_scissor_rect(*x, *y, *w, *h);
                            }
                            UiBatchOp::DrawInstanced {
                                pipe,
                                bg_idx,
                                start,
                                end,
                            } => {
                                if active_pipe != *pipe {
                                    if *pipe == 0 {
                                        rp.set_pipeline(&self.quad_inst_pipeline_alpha);
                                    } else if *pipe == 1 {
                                        rp.set_pipeline(&self.quad_inst_pipeline_multiply);
                                    } else {
                                        rp.set_pipeline(&self.quad_inst_pipeline_clear);
                                    }
                                    if active_pipe == 2 || active_pipe == 4 {
                                        rp.set_bind_group(0, &ui_screen_bg, &[ui_screen_off]);
                                        rp.set_vertex_buffer(0, self.ui_instance_buf.slice(..));
                                        active_bg = None;
                                    }
                                    active_pipe = *pipe;
                                }
                                if active_bg != Some(*bg_idx) {
                                    rp.set_bind_group(1, &tex_bgs[*bg_idx], &[]);
                                    active_bg = Some(*bg_idx);
                                }
                                rp.draw(0..6, *start..*end);
                                draw_calls += 1;
                            }
                            UiBatchOp::DrawVideoRect {
                                bg,
                                dyn_off,
                                use_ui_screen,
                            } => {
                                rp.set_pipeline(&self.nv12_rect_pipeline);
                                if *use_ui_screen {
                                    rp.set_bind_group(0, &ui_screen_bg, &[ui_screen_off]);
                                } else if let Some((ref vbg, voff)) = video_screen_bg {
                                    rp.set_bind_group(0, vbg, &[voff]);
                                } else {
                                    rp.set_bind_group(0, &ui_screen_bg, &[ui_screen_off]);
                                }
                                active_pipe = 2;
                                active_bg = None;
                                rp.set_bind_group(1, bg, &[*dyn_off]);
                                rp.draw(0..6, 0..1);
                                draw_calls += 1;
                            }
                            UiBatchOp::DrawGlitchRect { bg, dyn_off } => {
                                rp.set_pipeline(&self.glitch_video_pipeline);
                                rp.set_bind_group(0, &ui_screen_bg, &[ui_screen_off]);
                                rp.set_bind_group(1, bg, &[*dyn_off]);
                                active_pipe = 4;
                                active_bg = None;
                                rp.draw(0..6, 0..1);
                                draw_calls += 1;
                            }
                            UiBatchOp::FlushAndBlur => {}
                        }
                    }
                } else if matches!(load, wgpu::LoadOp::Clear(_)) {
                    let _rp = begin_ui_rpass!(encoder, render_target_view, load, current_scissor);
                }
            }
        }

        // 全内容区 Pixel 像素化转场后处理（覆盖场景外围底图 + 舞台 + 白边 + 破框立绘 + CG + 全部 Pass 3 UI，不含 Pass 5 顶栏）：
        // - CRT 开启：从 ui_transition_rt 读取并像素化写回 ui_compose_rt，供后续 Pass 4 CRT 叠绘；
        // - CRT 关闭：从 ui_compose_rt 读取并像素化直出 target_view。
        if full_pixel_active {
            let pixel_progress = scene
                .map(|sc| sc.transition_effects().pixel_progress)
                .unwrap_or(0.0);
            let [cw, ch] = self.virtual_canvas_size;
            let max_bs = (cw.min(ch) * 0.12).clamp(32.0, 96.0);
            let content_uv = [0.0, (inset_px / th as f32).clamp(0.0, 0.999), 1.0, 1.0];
            let u = QuadUniform {
                rect: full_target_rect,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, 1.0],
                border_color: [cw, ch, max_bs, 0.0],
                params: [0.0, 0.0, 9.0, pixel_progress],
                color_adj: [0.0, 1.0, 1.0, 1.0],
                aux: content_uv,
            };
            let (pix_bg, pix_off) = self.create_quad_bg_with_sampler(
                &u,
                render_target_id,
                render_target_view,
                render_target_id,
                render_target_view,
                true,
            );
            let dst_view = if crt_active {
                &self
                    .ui_compose_rt
                    .as_ref()
                    .expect("ui_compose_rt ensured for CRT")
                    .view
            } else {
                target_view
            };
            let mut pix_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("fullscreen_pixel_transition_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: dst_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear_color),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pix_pass.set_scissor_rect(
                content_scissor[0],
                content_scissor[1],
                content_scissor[2],
                content_scissor[3],
            );
            pix_pass.set_pipeline(&self.quad_pipeline_alpha);
            pix_pass.set_bind_group(0, &ui_screen_bg, &[ui_screen_off]);
            pix_pass.set_bind_group(1, &pix_bg, &[pix_off]);
            pix_pass.draw(0..6, 0..1);
            draw_calls += 1;
        } else if has_masked_backdrop && !crt_active {
            // 仅当启用 MaskedBackdrop 且未启用 CRT/全屏 Pixel 时，将 ui_compose_rt 拷回 target_view；
            // 若启用 CRT，则由后续 encode_crt_overlay_pass 直接读取 ui_compose_rt 并合成到 target_view。
            let blit_bg = self.gpu_cache.borrow_mut().get_ui_compose_blit_bg(
                &self.device,
                &self.mip_bgl,
                render_target_id,
                render_target_view,
                &self.nearest_sampler,
            );
            let mut blit_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("ui_compose_blit_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear_color),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            blit_pass.set_pipeline(&self.mip_pipeline_surface);
            blit_pass.set_bind_group(0, &blit_bg, &[]);
            blit_pass.draw(0..3, 0..1);
            draw_calls += 1;
        }

        let _ = elapsed_ms;
        self.last_ui_draw_calls = draw_calls;
    }

    /// 独立无边框顶栏渲染 Pass：直接绘制到 `target_view` 的 `[0, 0, target_w, inset_px]` 物理区域，
    /// 位于 CRT 覆层之外（像素清晰、不受扫描线影响），并使用独立 Uniform/实例缓冲避免与主 UI Pass 冲突。
    fn encode_top_bar_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        target_size: (u32, u32),
    ) {
        let (tw, th) = (target_size.0.max(1), target_size.1.max(1));
        let inset_px = self.effective_content_top_inset_px(th as f32);
        let inset_y = inset_px.round().clamp(0.0, (th.saturating_sub(1)) as f32) as u32;
        if inset_y == 0 || self.top_bar_commands.is_empty() {
            return;
        }
        let [bw, bh] = self.top_bar_virtual_size;
        let bar_vt = ViewportTransform::compute_with_canvas_in_rect(
            tw as f32,
            th as f32,
            0.0,
            0.0,
            tw as f32,
            inset_px,
            bw,
            bh,
            ViewportFit::Stretch,
        );
        let (bar_screen_bg, bar_screen_off) = self.create_screen_bg_for_viewport(bar_vt);
        let default_nearest = self.nearest_sampling;
        let root_scissor = [0u32, 0, tw, inset_y];

        enum BarBatchOp {
            DrawInstanced {
                bg_idx: usize,
                start: u32,
                end: u32,
            },
            Scissor([u32; 4]),
        }

        let mut instances: Vec<QuadUniform> = Vec::with_capacity(self.top_bar_commands.len() * 2 + 8);
        let mut ops: Vec<BarBatchOp> = Vec::with_capacity(32);
        let mut tex_bgs: Vec<wgpu::BindGroup> = Vec::with_capacity(16);
        let mut tex_bg_map: HashMap<(u64, u64, u8), usize> = HashMap::with_capacity(16);

        let get_or_create_bg = |tex_bgs: &mut Vec<wgpu::BindGroup>,
                                tex_bg_map: &mut HashMap<(u64, u64, u8), usize>,
                                primary_id: u64,
                                primary: &wgpu::TextureView,
                                secondary_id: u64,
                                secondary: &wgpu::TextureView,
                                use_nearest: bool|
         -> usize {
            let key = (primary_id, secondary_id, u8::from(use_nearest));
            if let Some(&idx) = tex_bg_map.get(&key) {
                return idx;
            }
            let bg = self.gpu_cache.borrow_mut().get_quad_inst_bg(
                &self.device,
                &self.quad_inst_bgl,
                &self.linear_sampler,
                &self.nearest_sampler,
                primary_id,
                primary,
                secondary_id,
                secondary,
                use_nearest,
            );
            let idx = tex_bgs.len();
            tex_bgs.push(bg);
            tex_bg_map.insert(key, idx);
            idx
        };

        let push_inst = |instances: &mut Vec<QuadUniform>,
                         ops: &mut Vec<BarBatchOp>,
                         bg_idx: usize,
                         u: QuadUniform| {
            let idx = instances.len() as u32;
            instances.push(u);
            if let Some(BarBatchOp::DrawInstanced {
                bg_idx: b, end, ..
            }) = ops.last_mut()
            {
                if *b == bg_idx && *end == idx {
                    *end += 1;
                    return;
                }
            }
            ops.push(BarBatchOp::DrawInstanced {
                bg_idx,
                start: idx,
                end: idx + 1,
            });
        };

        let atlas_info = self.active_glyph_atlas_info();
        let (glyph_sx, glyph_sy) = atlas_info.uv_scale();
        let glyph_is_r8 = if atlas_info.is_r8 { 1.0 } else { 0.0 };
        let solid_shared_bg = get_or_create_bg(
            &mut tex_bgs,
            &mut tex_bg_map,
            atlas_info.id,
            &atlas_info.view,
            self.white_tex.id,
            &self.white_tex.view,
            true,
        );
        let clear_bg_idx = get_or_create_bg(
            &mut tex_bgs,
            &mut tex_bg_map,
            self.white_tex.id,
            &self.white_tex.view,
            self.white_tex.id,
            &self.white_tex.view,
            true,
        );
        // 索引 0 固定为顶栏透明清空四边形（mode=8 + BlendState::REPLACE）：
        // 仅在 root_scissor ([0, 0, tw, inset_y]) 内将底色重置为 (0,0,0,0)，
        // 让自定义像素顶栏左右上角透明镂空直透桌面，同时保持下方游戏内容区 100% 不透明。
        instances.push(QuadUniform {
            rect: [0.0, 0.0, bw, bh],
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            color: [0.0, 0.0, 0.0, 0.0],
            border_color: [0.0; 4],
            params: [0.0, 0.0, 8.0, 0.0],
            color_adj: [0.0, 1.0, 1.0, 0.0],
            aux: [0.0; 4],
        });

        let mut clip_stack: Vec<[u32; 4]> = vec![root_scissor];
        let mut emitted_scissor = root_scissor;
        let sync_scissor =
            |clip_stack: &[[u32; 4]], emitted_scissor: &mut [u32; 4], ops: &mut Vec<BarBatchOp>| {
                let desired = *clip_stack.last().unwrap();
                if desired != *emitted_scissor {
                    *emitted_scissor = desired;
                    ops.push(BarBatchOp::Scissor(desired));
                }
            };

        for cmd in &self.top_bar_commands {
            match cmd {
                UiDrawCommand::PushClip(r) => {
                    let parent = *clip_stack.last().unwrap();
                    let clipped = bar_vt
                        .virtual_rect_to_scissor(*r)
                        .and_then(|s| intersect_scissor(s, parent))
                        .unwrap_or([0, 0, 0, 0]);
                    clip_stack.push(clipped);
                }
                UiDrawCommand::PopClip => {
                    if clip_stack.len() > 1 {
                        clip_stack.pop();
                    }
                }
                UiDrawCommand::Quad { .. }
                | UiDrawCommand::RotatedQuad { .. }
                | UiDrawCommand::StyledQuad { .. }
                | UiDrawCommand::FilteredQuad { .. } => {
                    let (
                        rect,
                        uv,
                        color,
                        border_color,
                        params,
                        aux,
                        texture,
                        use_nearest,
                        anim_elapsed_secs,
                        color_adj_rgb,
                    ) = match cmd {
                        UiDrawCommand::Quad {
                            rect,
                            uv,
                            color,
                            border_color,
                            border_width,
                            radius,
                            texture,
                        } => (
                            *rect,
                            *uv,
                            *color,
                            *border_color,
                            [*radius, *border_width, 0.0, 0.0],
                            [0.0; 4],
                            texture.as_ref(),
                            default_nearest,
                            None,
                            [0.0, 1.0, 1.0],
                        ),
                        UiDrawCommand::RotatedQuad {
                            rect,
                            uv,
                            color,
                            rotation_rad,
                            texture,
                        } => (
                            *rect,
                            *uv,
                            *color,
                            [0.0; 4],
                            [0.0, 0.0, 0.0, *rotation_rad],
                            [0.0; 4],
                            texture.as_ref(),
                            default_nearest,
                            None,
                            [0.0, 1.0, 1.0],
                        ),
                        UiDrawCommand::StyledQuad {
                            rect,
                            uv,
                            color,
                            border_color,
                            border_width,
                            radius,
                            texture,
                            use_linear,
                            anim_elapsed_secs,
                            rotation_rad,
                        } => (
                            *rect,
                            *uv,
                            *color,
                            *border_color,
                            [*radius, *border_width, 0.0, 0.0],
                            if rotation_rad.abs() > 1e-4 {
                                [0.5, 0.5, *rotation_rad, 0.0]
                            } else {
                                [0.0; 4]
                            },
                            texture.as_ref(),
                            match use_linear {
                                Some(true) => false,
                                Some(false) => true,
                                None => default_nearest,
                            },
                            *anim_elapsed_secs,
                            [0.0, 1.0, 1.0],
                        ),
                        UiDrawCommand::FilteredQuad {
                            rect,
                            uv,
                            color,
                            brightness,
                            contrast,
                            saturation,
                            texture,
                        } => (
                            *rect,
                            *uv,
                            *color,
                            [0.0; 4],
                            [0.0; 4],
                            [0.0; 4],
                            texture.as_ref(),
                            false,
                            None,
                            [*brightness, *contrast, *saturation],
                        ),
                        _ => unreachable!(),
                    };
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let _ = anim_elapsed_secs;
                    let (bg_idx, tex_mode) = if texture.is_some() {
                        let (tex_id, v, ht) = self.resolve_view_with_id(texture);
                        if ht > 0.5 {
                            let use_sharp = use_nearest
                                && !matches!(texture, Some(TextureKey::GlyphAtlas))
                                && is_full_uv_rect(uv);
                            (
                                get_or_create_bg(
                                    &mut tex_bgs,
                                    &mut tex_bg_map,
                                    tex_id,
                                    &v,
                                    self.white_tex.id,
                                    &self.white_tex.view,
                                    use_nearest && !use_sharp,
                                ),
                                if use_sharp { 2.0 } else { 1.0 },
                            )
                        } else {
                            (solid_shared_bg, 0.0)
                        }
                    } else {
                        (solid_shared_bg, 0.0)
                    };
                    push_inst(
                        &mut instances,
                        &mut ops,
                        bg_idx,
                        QuadUniform {
                            rect,
                            uv_rect: uv,
                            color,
                            border_color,
                            params,
                            color_adj: [
                                color_adj_rgb[0],
                                color_adj_rgb[1],
                                color_adj_rgb[2],
                                tex_mode,
                            ],
                            aux,
                        },
                    );
                }
                UiDrawCommand::Slice9 {
                    rect,
                    insets,
                    color,
                    texture,
                } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let (tex_id, view, has_tex) = self.resolve_view_with_id(Some(texture));
                    let (sw, sh) = self
                        .texture_size(texture)
                        .map(|(w, h)| (w as f32, h as f32))
                        .unwrap_or((rect[2].max(1.0), rect[3].max(1.0)));
                    let [top, right, bottom, left] = *insets;
                    let xs = [
                        rect[0],
                        rect[0] + left,
                        rect[0] + rect[2] - right,
                        rect[0] + rect[2],
                    ];
                    let ys = [
                        rect[1],
                        rect[1] + top,
                        rect[1] + rect[3] - bottom,
                        rect[1] + rect[3],
                    ];
                    let us = [0.0, (left / sw).min(0.5), 1.0 - (right / sw).min(0.5), 1.0];
                    let vs = [0.0, (top / sh).min(0.5), 1.0 - (bottom / sh).min(0.5), 1.0];
                    let bg_idx = if has_tex > 0.5 {
                        get_or_create_bg(
                            &mut tex_bgs,
                            &mut tex_bg_map,
                            tex_id,
                            &view,
                            self.white_tex.id,
                            &self.white_tex.view,
                            default_nearest,
                        )
                    } else {
                        solid_shared_bg
                    };
                    for row in 0..3 {
                        for col_i in 0..3 {
                            let rw = xs[col_i + 1] - xs[col_i];
                            let rh = ys[row + 1] - ys[row];
                            if rw <= 0.1 || rh <= 0.1 {
                                continue;
                            }
                            push_inst(
                                &mut instances,
                                &mut ops,
                                bg_idx,
                                QuadUniform {
                                    rect: [xs[col_i], ys[row], rw, rh],
                                    uv_rect: [us[col_i], vs[row], us[col_i + 1], vs[row + 1]],
                                    color: *color,
                                    border_color: [0.0; 4],
                                    params: [0.0; 4],
                                    color_adj: [0.0, 1.0, 1.0, has_tex],
                                    aux: [0.0; 4],
                                },
                            );
                        }
                    }
                }
                UiDrawCommand::IconGlow {
                    rect,
                    color,
                    sigma,
                    texture,
                } => {
                    if color[3] <= 0.001 || rect[2] <= 0.1 || rect[3] <= 0.1 {
                        continue;
                    }
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let (tex_id, view, has_tex) = self.resolve_view_with_id(Some(texture));
                    if has_tex <= 0.5 {
                        continue;
                    }
                    let bg_idx = get_or_create_bg(
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        tex_id,
                        &view,
                        self.white_tex.id,
                        &self.white_tex.view,
                        false,
                    );
                    let w = rect[2].max(1.0);
                    let h = rect[3].max(1.0);
                    let sig = sigma.max(0.0);
                    let pad = if sig > 0.01 {
                        (sig * 3.0).ceil().max(2.0)
                    } else {
                        0.0
                    };
                    push_inst(
                        &mut instances,
                        &mut ops,
                        bg_idx,
                        QuadUniform {
                            rect: [
                                rect[0] - pad,
                                rect[1] - pad,
                                w + 2.0 * pad,
                                h + 2.0 * pad,
                            ],
                            uv_rect: [-pad / w, -pad / h, 1.0 + pad / w, 1.0 + pad / h],
                            color: *color,
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 12.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 1.0],
                            aux: [sig / w, sig / h, 0.0, 0.0],
                        },
                    );
                }
                UiDrawCommand::StateBlend {
                    rect,
                    tex_a,
                    tex_b,
                    blend_t,
                    alpha,
                } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let (ia, va, _) = self.resolve_view_with_id(Some(tex_a));
                    let (ib, vb, _) = self.resolve_view_with_id(Some(tex_b));
                    let use_sharp = default_nearest;
                    let bg_idx = get_or_create_bg(
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        ia,
                        &va,
                        ib,
                        &vb,
                        default_nearest && !use_sharp,
                    );
                    push_inst(
                        &mut instances,
                        &mut ops,
                        bg_idx,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, *alpha],
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 3.0, *blend_t],
                            color_adj: [0.0, 1.0, 1.0, if use_sharp { 2.0 } else { 1.0 }],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::GlyphRun { glyphs } => {
                    if glyphs.is_empty() {
                        continue;
                    }
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let mut bg_linear: Option<usize> = None;
                    for g in glyphs {
                        let bg_idx = if g.blur.abs() <= 0.01 {
                            solid_shared_bg
                        } else {
                            *bg_linear.get_or_insert_with(|| {
                                get_or_create_bg(
                                    &mut tex_bgs,
                                    &mut tex_bg_map,
                                    atlas_info.id,
                                    &atlas_info.view,
                                    self.white_tex.id,
                                    &self.white_tex.view,
                                    false,
                                )
                            })
                        };
                        let scaled_uv = [
                            g.uv[0] * glyph_sx,
                            g.uv[1] * glyph_sy,
                            g.uv[2] * glyph_sx,
                            g.uv[3] * glyph_sy,
                        ];
                        push_inst(
                            &mut instances,
                            &mut ops,
                            bg_idx,
                            QuadUniform {
                                rect: g.rect,
                                uv_rect: scaled_uv,
                                color: g.color,
                                border_color: scaled_uv,
                                params: [0.0, 0.0, 1.0, g.blur],
                                color_adj: [0.0, 1.0, 1.0, 1.0],
                                aux: [glyph_sx, glyph_sy, 0.0, glyph_is_r8],
                            },
                        );
                    }
                }
                UiDrawCommand::Particles { instances: parts } => {
                    if parts.is_empty() {
                        continue;
                    }
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    for p in parts {
                        push_inst(
                            &mut instances,
                            &mut ops,
                            solid_shared_bg,
                            QuadUniform {
                                rect: [p.x - p.size * 0.5, p.y - p.size * 0.5, p.size, p.size],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: p.color,
                                border_color: [0.0; 4],
                                params: [p.size * 0.5, 0.0, 0.0, 0.0],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            },
                        );
                    }
                }
                UiDrawCommand::RadialGlow { rect, color, power } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    push_inst(
                        &mut instances,
                        &mut ops,
                        solid_shared_bg,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: *color,
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 4.0, *power],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::VerticalGradient {
                    rect,
                    top_color,
                    bottom_color,
                } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    push_inst(
                        &mut instances,
                        &mut ops,
                        solid_shared_bg,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: *top_color,
                            border_color: *bottom_color,
                            params: [0.0, 0.0, 5.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::Vignette { rect, color } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    push_inst(
                        &mut instances,
                        &mut ops,
                        solid_shared_bg,
                        QuadUniform {
                            rect: *rect,
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: *color,
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 6.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        },
                    );
                }
                _ => {}
            }
        }

        if instances.len() <= 1 {
            return;
        }

        self.gpu_cache.borrow_mut().write_top_bar_instances(
            &self.device,
            &self.queue,
            &instances,
        );
        let cache_guard = self.gpu_cache.borrow();

        let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("top_bar_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        rp.set_bind_group(0, &bar_screen_bg, &[bar_screen_off]);
        rp.set_vertex_buffer(0, cache_guard.top_bar_instance_buf.slice(..));
        rp.set_scissor_rect(
            root_scissor[0],
            root_scissor[1],
            root_scissor[2],
            root_scissor[3],
        );
        // 先用 BlendState::REPLACE 把顶栏物理带清空为完全透明 (0,0,0,0)
        rp.set_pipeline(&self.quad_inst_pipeline_clear);
        rp.set_bind_group(1, &tex_bgs[clear_bg_idx], &[]);
        rp.draw(0..6, 0..1);

        // 再切换回预乘 Alpha 混合管线绘制顶栏素材与控件
        rp.set_pipeline(&self.quad_inst_pipeline_alpha);
        let mut active_bg: Option<usize> = None;
        for op in &ops {
            match op {
                BarBatchOp::Scissor([x, y, w, h]) => rp.set_scissor_rect(*x, *y, *w, *h),
                BarBatchOp::DrawInstanced { bg_idx, start, end } => {
                    if active_bg != Some(*bg_idx) {
                        rp.set_bind_group(1, &tex_bgs[*bg_idx], &[]);
                        active_bg = Some(*bg_idx);
                    }
                    rp.draw(0..6, *start..*end);
                }
            }
        }
    }
}

/// `builtin.magnetic_wait` 通用共鸣等待画布背景绘制辅助（供 `saki_ui_native` 在 `script_canvas.id == "builtin.magnetic_wait"` 时调用）：
/// 在底层绘制深炭暗纸底、96 条微弱纸纤维线、中心阻尼呼吸磁环与阻尼振动细磁针。
pub fn push_magnetic_wait_backdrop(cmds: &mut Vec<UiDrawCommand>, progress: f32, elapsed: f32) {
    push_magnetic_wait_backdrop_in_rect(
        cmds,
        [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
        progress,
        elapsed,
    );
}

/// 同 [`push_magnetic_wait_backdrop`]，并将深炭底板、纸面渐变、纸纤维与暗角外扩至 `full_rect`（适配 16:10 / 21:9 等非 16:9 视口无黑边缝隙），
/// 同时保持磁感波、磁环与细磁针严格居中且 1:1 等比无拉伸。
pub fn push_magnetic_wait_backdrop_in_rect(
    cmds: &mut Vec<UiDrawCommand>,
    full_rect: [f32; 4],
    progress: f32,
    elapsed: f32,
) {
    fn smooth_step(edge0: f32, edge1: f32, value: f32) -> f32 {
        if (edge1 - edge0).abs() <= f32::EPSILON {
            return if value < edge0 { 0.0 } else { 1.0 };
        }
        let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    }

    fn window(v: f32, in0: f32, in1: f32, out0: f32, out1: f32) -> f32 {
        smooth_step(in0, in1, v) * (1.0 - smooth_step(out0, out1, v))
    }

    fn hash(seed: i32) -> f32 {
        let v = ((seed as f32) * 12.9898 + 78.233).sin() * 43758.5453;
        v.abs().fract()
    }

    let [fx, fy, fw, fh] = full_rect;
    let w = VIRTUAL_WIDTH;
    let h = VIRTUAL_HEIGHT;
    let unit = w.min(h);
    let cx = w * 0.5;
    let cy = h * 0.5;
    let p = progress.clamp(0.0, 1.0);

    // 1. 恒定深炭黑底 (#030405)，无缝铺满完整物理视口
    cmds.push(UiDrawCommand::Quad {
        rect: [fx, fy, fw, fh],
        uv: [0.0, 0.0, 1.0, 1.0],
        color: [3.0 / 255.0, 4.0 / 255.0, 5.0 / 255.0, 1.0],
        border_color: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        texture: None,
    });

    let fade = smooth_step(0.03, 0.14, p) * (1.0 - smooth_step(0.88, 1.0, p));
    if fade <= 0.001 {
        return;
    }

    // 2. 深炭暗纸渐变底（严格对齐 Flutter 4 段 stops: #0B0C0E @ 0 -> #070809 @ 0.36 -> #101012 @ 0.68 -> #050607 @ 1.0）
    let c0 = [11.0 / 255.0, 12.0 / 255.0, 14.0 / 255.0, fade];
    let c1 = [7.0 / 255.0, 8.0 / 255.0, 9.0 / 255.0, fade];
    let c2 = [16.0 / 255.0, 16.0 / 255.0, 18.0 / 255.0, fade];
    let c3 = [5.0 / 255.0, 6.0 / 255.0, 7.0 / 255.0, fade];
    cmds.push(UiDrawCommand::VerticalGradient {
        rect: [fx, fy, fw, fh * 0.36],
        top_color: c0,
        bottom_color: c1,
    });
    cmds.push(UiDrawCommand::VerticalGradient {
        rect: [fx, fy + fh * 0.36, fw, fh * 0.32],
        top_color: c1,
        bottom_color: c2,
    });
    cmds.push(UiDrawCommand::VerticalGradient {
        rect: [fx, fy + fh * 0.68, fw, fh * 0.32],
        top_color: c2,
        bottom_color: c3,
    });

    // 3. 96 条微弱暗纸纤维线 (#D8D5CB, 精确对齐原版 hash 分布，覆盖完整物理视口)
    let fiber_h = (unit * 0.00085).max(0.85);
    for i in 0..96 {
        let x = fx + hash(i * 19 + 5) * fw;
        let y = fy + hash(i * 31 + 9) * fh;
        let len = unit * (0.006 + hash(i * 43 + 2) * 0.032);
        let alpha = (0.012 + hash(i * 11) * 0.025) * fade;
        cmds.push(UiDrawCommand::Quad {
            rect: [x, y, len, fiber_h],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [216.0 / 255.0, 213.0 / 255.0, 203.0 / 255.0, alpha],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: fiber_h * 0.5,
            texture: None,
        });
    }

    // 径向暗角压边（对齐 Flutter RadialGradient(radius: 0.82, #010102 @ 0.76)）
    cmds.push(UiDrawCommand::Vignette {
        rect: [fx, fy, fw, fh],
        color: [1.0 / 255.0, 1.0 / 255.0, 2.0 / 255.0, 0.76 * fade],
    });

    // 4. 中心磁场阻尼波形 + 双重阻尼呼吸椭圆磁环 + 阻尼振动细磁针（合并为单次 GPU Instanced Particles 批绘）
    let mut particles: Vec<ParticleInstance> = Vec::with_capacity(2600);
    let field_op = window(p, 0.12, 0.25, 0.74, 0.92) * fade;
    if field_op > 0.002 {
        // 4a. 中央水平阻尼磁感波形
        let wave_col = [201.0 / 255.0, 200.0 / 255.0, 193.0 / 255.0, field_op * 0.16];
        let wave_samples = 960usize;
        for i in 0..=wave_samples {
            let frac = i as f32 / wave_samples as f32;
            let x = w * frac;
            let dist = ((x - cx) / (w * 0.22)).abs();
            let env = (-dist * dist * 2.8).exp();
            let wave = (frac * 96.0 * 0.34 - p * std::f32::consts::PI * 3.2 - elapsed * 0.12).sin();
            let y = cy + wave * env * unit * 0.006;
            particles.push(ParticleInstance {
                x,
                y,
                size: 1.6,
                color: wave_col,
            });
        }

        // 4b. 两道中心阻尼呼吸椭圆磁环 (width = r*2.25, height = r*0.62)
        let breath = (p * std::f32::consts::PI).sin().max(0.0);
        let ring_op = field_op * (0.095 + 0.045 * breath);
        let ring_col = [201.0 / 255.0, 200.0 / 255.0, 193.0 / 255.0, ring_op];
        for ring_idx in 0..2 {
            let r = unit * (0.115 + ring_idx as f32 * 0.095);
            let rx = r * 1.125;
            let ry = r * 0.31;
            let segs = if ring_idx == 0 { 480usize } else { 720usize };
            for s in 0..segs {
                let theta = (s as f32 / segs as f32) * std::f32::consts::TAU;
                particles.push(ParticleInstance {
                    x: cx + rx * theta.cos(),
                    y: cy + ry * theta.sin(),
                    size: 1.6,
                    color: ring_col,
                });
            }
        }
    }

    // 5. 中心阻尼振动细磁针 (#D8D5CB) + 枢轴实心点 + 外环
    let needle_op = window(p, 0.10, 0.24, 0.73, 0.91) * fade;
    if needle_op > 0.002 {
        let arrival = smooth_step(0.14, 0.31, p);
        let damping = 1.0 - smooth_step(0.32, 0.60, p);
        let vibration = (p * std::f32::consts::PI * 15.0).sin() * 0.026 * damping * arrival
            + (elapsed * 2.4).sin() * 0.0018 * damping * arrival;
        let angle = -std::f32::consts::FRAC_PI_2 + vibration;
        let dir_x = angle.cos();
        let dir_y = angle.sin();
        let tail_x = cx - dir_x * unit * 0.055;
        let tail_y = cy - dir_y * unit * 0.055;
        let tip_x = cx + dir_x * unit * 0.205;
        let tip_y = cy + dir_y * unit * 0.205;
        let needle_col = [216.0 / 255.0, 213.0 / 255.0, 203.0 / 255.0, needle_op * 0.78];
        let needle_steps = 260usize;
        for s in 0..=needle_steps {
            let t = s as f32 / needle_steps as f32;
            particles.push(ParticleInstance {
                x: tail_x + (tip_x - tail_x) * t,
                y: tail_y + (tip_y - tail_y) * t,
                size: 1.85,
                color: needle_col,
            });
        }

        if !particles.is_empty() {
            cmds.push(UiDrawCommand::Particles {
                instances: particles,
            });
        }

        // 枢轴中心圆点
        let pivot_r = (unit * 0.0046).max(2.5);
        cmds.push(UiDrawCommand::Quad {
            rect: [cx - pivot_r, cy - pivot_r, pivot_r * 2.0, pivot_r * 2.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [203.0 / 255.0, 200.0 / 255.0, 190.0 / 255.0, needle_op * 0.85],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: pivot_r,
            texture: None,
        });

        // 枢轴外圈细环
        let halo_r = unit * 0.015;
        cmds.push(UiDrawCommand::Quad {
            rect: [cx - halo_r, cy - halo_r, halo_r * 2.0, halo_r * 2.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.0, 0.0, 0.0, 0.0],
            border_color: [196.0 / 255.0, 194.0 / 255.0, 186.0 / 255.0, needle_op * 0.28],
            border_width: 1.2,
            radius: halo_r,
            texture: None,
        });
    } else if !particles.is_empty() {
        cmds.push(UiDrawCommand::Particles {
            instances: particles,
        });
    }
}

/// `builtin.magnetic_end` 结局/信号断连画布背景绘制辅助（与 `builtin.magnetic_wait` 形成反向镜像呼应）：
/// - `tone`: `0 = bad`（暗红失磁脉冲、磁环断裂、磁针偏倒停摆与水平死线），
///           `1 = normal`（冷银缓停），`2 = true`（暖金余韵缓散）。
pub fn push_magnetic_end_backdrop(
    cmds: &mut Vec<UiDrawCommand>,
    progress: f32,
    elapsed: f32,
    tone: u8,
) {
    push_magnetic_end_backdrop_in_rect(
        cmds,
        [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
        progress,
        elapsed,
        tone,
    );
}

/// 同 [`push_magnetic_end_backdrop`]，并将深炭底板、纸面渐变、纸纤维与暗角外扩至 `full_rect`。
pub fn push_magnetic_end_backdrop_in_rect(
    cmds: &mut Vec<UiDrawCommand>,
    full_rect: [f32; 4],
    progress: f32,
    elapsed: f32,
    tone: u8,
) {
    fn smooth_step(edge0: f32, edge1: f32, value: f32) -> f32 {
        if (edge1 - edge0).abs() <= f32::EPSILON {
            return if value < edge0 { 0.0 } else { 1.0 };
        }
        let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    }

    fn window(v: f32, in0: f32, in1: f32, out0: f32, out1: f32) -> f32 {
        smooth_step(in0, in1, v) * (1.0 - smooth_step(out0, out1, v))
    }

    fn hash(seed: i32) -> f32 {
        let v = ((seed as f32) * 12.9898 + 78.233).sin() * 43758.5453;
        v.abs().fract()
    }

    let [fx, fy, fw, fh] = full_rect;
    let w = VIRTUAL_WIDTH;
    let h = VIRTUAL_HEIGHT;
    let unit = w.min(h);
    let cx = w * 0.5;
    let cy = h * 0.5;
    let p = progress.clamp(0.0, 1.0);
    let is_bad = tone == 0;

    // 1. 恒定深炭黑底 (#030405)
    cmds.push(UiDrawCommand::Quad {
        rect: [fx, fy, fw, fh],
        uv: [0.0, 0.0, 1.0, 1.0],
        color: [3.0 / 255.0, 4.0 / 255.0, 5.0 / 255.0, 1.0],
        border_color: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        texture: None,
    });

    let fade = smooth_step(0.02, 0.11, p) * (1.0 - smooth_step(0.88, 0.99, p));
    if fade <= 0.001 {
        return;
    }

    // 2. 深炭暗纸渐变底（Bad 模式下在失磁脉冲段叠入极克制的深暗红底息）
    let pulse_glow = if is_bad {
        window(p, 0.31, 0.37, 0.40, 0.54)
    } else {
        0.0
    };
    let c0 = [11.0 / 255.0, 11.0 / 255.0, 13.0 / 255.0, fade];
    let c1 = [
        (8.0 + pulse_glow * 14.0) / 255.0,
        (8.0 + pulse_glow * 2.0) / 255.0,
        (9.0 + pulse_glow * 2.0) / 255.0,
        fade,
    ];
    let c2 = [
        (15.0 + pulse_glow * 18.0) / 255.0,
        14.0 / 255.0,
        16.0 / 255.0,
        fade,
    ];
    let c3 = [5.0 / 255.0, 5.0 / 255.0, 6.0 / 255.0, fade];
    cmds.push(UiDrawCommand::VerticalGradient {
        rect: [fx, fy, fw, fh * 0.36],
        top_color: c0,
        bottom_color: c1,
    });
    cmds.push(UiDrawCommand::VerticalGradient {
        rect: [fx, fy + fh * 0.36, fw, fh * 0.32],
        top_color: c1,
        bottom_color: c2,
    });
    cmds.push(UiDrawCommand::VerticalGradient {
        rect: [fx, fy + fh * 0.68, fw, fh * 0.32],
        top_color: c2,
        bottom_color: c3,
    });

    // 3. 96 条微弱暗纸纤维线（与 magnetic_wait 同源质感）
    let fiber_h = (unit * 0.00085).max(0.85);
    for i in 0..96 {
        let x = fx + hash(i * 19 + 5) * fw;
        let y = fy + hash(i * 31 + 9) * fh;
        let len = unit * (0.006 + hash(i * 43 + 2) * 0.032);
        let alpha = (0.011 + hash(i * 11) * 0.022) * fade;
        cmds.push(UiDrawCommand::Quad {
            rect: [x, y, len, fiber_h],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [216.0 / 255.0, 213.0 / 255.0, 203.0 / 255.0, alpha],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: fiber_h * 0.5,
            texture: None,
        });
    }

    cmds.push(UiDrawCommand::Vignette {
        rect: [fx, fy, fw, fh],
        color: [1.0 / 255.0, 1.0 / 255.0, 2.0 / 255.0, 0.80 * fade],
    });

    let accent_rgb: [f32; 3] = match tone {
        0 => [186.0 / 255.0, 56.0 / 255.0, 56.0 / 255.0],   // Bad: 暗绯红
        2 => [228.0 / 255.0, 206.0 / 255.0, 162.0 / 255.0], // True: 暖象牙金
        _ => [178.0 / 255.0, 186.0 / 255.0, 198.0 / 255.0], // Normal: 冷银灰
    };

    // 4. 前半段（0.07..0.54）：磁场共振失控 -> 0.36 失磁脉冲断裂 -> 波形归零平直 -> 磁针坠落停摆
    let field_op = window(p, 0.07, 0.16, 0.43, 0.54) * fade;
    let mut particles: Vec<ParticleInstance> = Vec::with_capacity(2800);
    let instab = if is_bad {
        smooth_step(0.14, 0.36, p) * (1.0 - smooth_step(0.36, 0.44, p))
    } else {
        smooth_step(0.14, 0.34, p) * (1.0 - smooth_step(0.34, 0.44, p)) * 0.25
    };
    let collapse = smooth_step(0.35, 0.45, p);

    if field_op > 0.002 {
        // 4a. 中央水平磁感波形：从紊乱高频撕裂衰减为一条死寂平直线
        let wave_amp = (1.0 - smooth_step(0.35, 0.43, p)) * (1.0 + instab * 1.45);
        let wave_r = (201.0 / 255.0) * (1.0 - pulse_glow * 0.65) + accent_rgb[0] * (pulse_glow * 0.65);
        let wave_g = (200.0 / 255.0) * (1.0 - pulse_glow * 0.65) + accent_rgb[1] * (pulse_glow * 0.65);
        let wave_b = (193.0 / 255.0) * (1.0 - pulse_glow * 0.65) + accent_rgb[2] * (pulse_glow * 0.65);
        let wave_col = [wave_r, wave_g, wave_b, field_op * (0.16 + 0.14 * pulse_glow)];
        let wave_samples = 720usize;
        let step_bucket = (elapsed * 18.0).floor() as i32;
        for i in 0..=wave_samples {
            let frac = i as f32 / wave_samples as f32;
            let x = w * frac;
            let dist = ((x - cx) / (w * 0.24)).abs();
            let env = (-dist * dist * 2.4).exp();
            let jitter = if is_bad && instab > 0.05 {
                (hash((i as i32) / 14 + step_bucket * 37) - 0.5) * unit * 0.014 * instab * env
            } else {
                0.0
            };
            let wave = (frac * 96.0 * (0.34 + 0.24 * instab) - p * std::f32::consts::PI * 5.4)
                .sin()
                * env
                * unit
                * 0.007
                * wave_amp;
            let y = cy + wave + jitter;
            particles.push(ParticleInstance {
                x,
                y,
                size: 1.55,
                color: wave_col,
            });
        }

        // 4b. 双重椭圆磁环：失磁时向外轻微散裂并按段断开
        let ring_expand = 1.0 + collapse * 0.14;
        let ring_alpha = field_op * (0.115 + 0.08 * pulse_glow) * (1.0 - collapse * 0.45);
        let ring_col = [wave_r, wave_g, wave_b, ring_alpha];
        for ring_idx in 0..2 {
            let r = unit * (0.115 + ring_idx as f32 * 0.095) * ring_expand;
            let rx = r * 1.125;
            let ry = r * 0.31;
            let segs = if ring_idx == 0 { 420usize } else { 640usize };
            for s in 0..segs {
                if collapse > 0.05 {
                    let gap_hash = hash((s as i32) / 10 + ring_idx * 97);
                    if gap_hash < collapse * 0.62 {
                        continue;
                    }
                }
                let theta = (s as f32 / segs as f32) * std::f32::consts::TAU;
                let tx = if is_bad && instab > 0.1 {
                    (hash((s as i32) / 24 + step_bucket * 17) - 0.5) * 6.0 * instab
                } else {
                    0.0
                };
                particles.push(ParticleInstance {
                    x: cx + rx * theta.cos() + tx,
                    y: cy + ry * theta.sin(),
                    size: 1.55,
                    color: ring_col,
                });
            }
        }
    }

    // 4c. 中心细磁针：先高频颤振失控，于 p=0.36 失磁后无力偏倒停摆
    let needle_op = window(p, 0.08, 0.17, 0.44, 0.55) * fade;
    if needle_op > 0.002 {
        let tremble = if is_bad {
            (p * std::f32::consts::PI * 38.0).sin() * 0.085 * instab
                + (p * std::f32::consts::PI * 19.0).cos() * 0.042 * instab
        } else {
            (p * std::f32::consts::PI * 12.0).sin() * 0.02 * instab
        };
        let drop_t = smooth_step(0.35, 0.47, p);
        let drop_bounce = if p > 0.36 && p < 0.52 {
            let bt = (p - 0.36) / 0.16;
            (bt * std::f32::consts::PI * 2.5).sin() * 0.035 * (1.0 - bt)
        } else {
            0.0
        };
        let target_tilt = if is_bad { 0.68 } else { 0.18 };
        let angle = -std::f32::consts::FRAC_PI_2 + tremble + drop_t * target_tilt + drop_bounce;
        let dir_x = angle.cos();
        let dir_y = angle.sin();
        let tail_x = cx - dir_x * unit * 0.055;
        let tail_y = cy - dir_y * unit * 0.055;
        let tip_x = cx + dir_x * unit * 0.205;
        let tip_y = cy + dir_y * unit * 0.205;
        let dim = 1.0 - collapse * 0.35;
        let needle_col = [
            (216.0 / 255.0) * dim,
            (213.0 / 255.0) * dim,
            (203.0 / 255.0) * dim,
            needle_op * 0.78,
        ];
        let needle_steps = 240usize;
        for s in 0..=needle_steps {
            let t = s as f32 / needle_steps as f32;
            particles.push(ParticleInstance {
                x: tail_x + (tip_x - tail_x) * t,
                y: tail_y + (tip_y - tail_y) * t,
                size: 1.85,
                color: needle_col,
            });
        }

        if !particles.is_empty() {
            cmds.push(UiDrawCommand::Particles {
                instances: particles,
            });
        }

        // 枢轴中心圆点（失磁瞬间闪现暗红微光，随后黯淡）
        let pivot_r = (unit * 0.0046).max(2.5);
        let pv_r = (203.0 / 255.0) * (1.0 - pulse_glow) + accent_rgb[0] * pulse_glow;
        let pv_g = (200.0 / 255.0) * (1.0 - pulse_glow) + accent_rgb[1] * pulse_glow;
        let pv_b = (190.0 / 255.0) * (1.0 - pulse_glow) + accent_rgb[2] * pulse_glow;
        cmds.push(UiDrawCommand::Quad {
            rect: [cx - pivot_r, cy - pivot_r, pivot_r * 2.0, pivot_r * 2.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [pv_r, pv_g, pv_b, needle_op * (0.85 + 0.15 * pulse_glow)],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: pivot_r,
            texture: None,
        });

        let halo_r = unit * (0.015 + pulse_glow * 0.016);
        cmds.push(UiDrawCommand::Quad {
            rect: [cx - halo_r, cy - halo_r, halo_r * 2.0, halo_r * 2.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.0, 0.0, 0.0, 0.0],
            border_color: [pv_r, pv_g, pv_b, needle_op * (0.28 + 0.35 * pulse_glow)],
            border_width: 1.2,
            radius: halo_r,
            texture: None,
        });
    } else if !particles.is_empty() {
        cmds.push(UiDrawCommand::Particles {
            instances: particles,
        });
    }

    // 4d. 克制的水平信号撕裂细线（仅 Bad 模式在失控/断连瞬间极简闪烁）
    if is_bad && instab > 0.12 {
        let bucket = (elapsed * 20.0).floor() as i32;
        for idx in 0..3 {
            let gate = hash(bucket * 29 + idx * 13);
            if gate > 0.56 {
                let ty = fy + fh * (0.22 + hash(bucket * 11 + idx * 41) * 0.56);
                let tw = fw * (0.14 + hash(bucket * 7 + idx * 19) * 0.38);
                let tx = fx + hash(bucket * 53 + idx * 5) * (fw - tw).max(1.0);
                let a = instab * 0.22 * fade;
                cmds.push(UiDrawCommand::Quad {
                    rect: [tx, ty, tw, 1.5],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [accent_rgb[0], accent_rgb[1], accent_rgb[2], a],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
            }
        }
    }

    // 5. 后半段（0.48..0.90）：居中结局铭牌极细分割发丝线 + 中心微点（承接熄灭后的磁针枢轴）
    let rule_in = smooth_step(0.49, 0.61, p);
    let rule_out = 1.0 - smooth_step(0.84, 0.94, p);
    let rule_op = rule_in * rule_out * fade;
    if rule_op > 0.002 {
        let line_w = 340.0 * rule_in;
        let line_y = cy + 6.0;
        cmds.push(UiDrawCommand::Quad {
            rect: [cx - line_w * 0.5, line_y, line_w, 1.2],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [accent_rgb[0], accent_rgb[1], accent_rgb[2], rule_op * 0.52],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.6,
            texture: None,
        });
        let dot_r = 2.6;
        cmds.push(UiDrawCommand::Quad {
            rect: [cx - dot_r, line_y + 0.6 - dot_r, dot_r * 2.0, dot_r * 2.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [accent_rgb[0], accent_rgb[1], accent_rgb[2], rule_op * 0.82],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: dot_r,
            texture: None,
        });
    }
}

fn trim_process_heap_memory() {
    #[cfg(target_os = "macos")]
    unsafe {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
    #[cfg(target_os = "windows")]
    unsafe {
        // 标准 Win32 进程堆紧缩（kernel32.lib 默认链接）+ MSVC/UCRT 堆空闲块归还
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetProcessHeap() -> *mut std::ffi::c_void;
            fn HeapCompact(h_heap: *mut std::ffi::c_void, dw_flags: u32) -> usize;
        }
        unsafe extern "C" {
            fn _heapmin() -> i32;
        }
        let _ = _heapmin();
        let heap = GetProcessHeap();
        if !heap.is_null() {
            let _ = HeapCompact(heap, 0);
        }
    }
}

fn calc_mip_levels(width: u32, height: u32) -> u32 {
    let max_d = width.max(height);
    if max_d <= 256 {
        return 1;
    }
    ((max_d as f32).log2().floor() as u32 + 1).clamp(1, 5)
}

fn estimate_tex_bytes(width: u32, height: u32, mip_levels: u32) -> u64 {
    let mut w = width.max(1) as u64;
    let mut h = height.max(1) as u64;
    let mut total = 0u64;
    for _ in 0..mip_levels.max(1) {
        total += w * h * 4;
        w = (w / 2).max(1);
        h = (h / 2).max(1);
    }
    total
}

fn create_rt(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    label: &str,
) -> GpuTexture {
    create_rt_with_mips(device, width, height, 1, format, label)
}

fn create_rt_with_mips(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    mip_levels: u32,
    format: wgpu::TextureFormat,
    label: &str,
) -> GpuTexture {
    let mip_levels = mip_levels.max(1);
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: mip_levels,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&Default::default());
    GpuTexture {
        id: next_gpu_tex_id(),
        texture,
        view,
        width,
        height,
        mip_levels,
        bytes: estimate_tex_bytes(width, height, mip_levels),
        last_used: 0,
    }
}

fn create_empty_r8_texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    label: &str,
) -> GpuTexture {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&Default::default());
    GpuTexture {
        id: next_gpu_tex_id(),
        texture,
        view,
        width,
        height,
        mip_levels: 1,
        bytes: (width as u64).saturating_mul(height as u64),
        last_used: 0,
    }
}

fn create_empty_rgba_texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    label: &str,
) -> GpuTexture {
    create_empty_rgba_texture_with_mips(device, width, height, 1, label)
}

fn create_empty_rgba_texture_with_mips(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    mip_levels: u32,
    label: &str,
) -> GpuTexture {
    let mip_levels = mip_levels.max(1);
    let mut usage = wgpu::TextureUsages::TEXTURE_BINDING
        | wgpu::TextureUsages::COPY_DST
        | wgpu::TextureUsages::COPY_SRC;
    if mip_levels > 1 {
        usage |= wgpu::TextureUsages::RENDER_ATTACHMENT;
    }
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: mip_levels,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage,
        view_formats: &[],
    });
    let view = texture.create_view(&Default::default());
    GpuTexture {
        id: next_gpu_tex_id(),
        texture,
        view,
        width,
        height,
        mip_levels,
        bytes: estimate_tex_bytes(width, height, mip_levels),
        last_used: 0,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn sort_paths_small_first_pop_order(items: &mut Vec<(u64, String)>) {
    items.sort_by_key(|(sz, _)| *sz);
    items.reverse();
}

fn decode_streaming_animated_first_frame(
    bytes: &[u8],
    max_dim: u32,
) -> Option<StreamingAnimatedInit> {
    // 零解压快速探测是否为多帧 GIF / WebP；单帧静图直接返回 None 走零开销静态路径
    let meta = saki_assets::probe_animation_meta(bytes, max_dim)?;
    let shared = Arc::new(bytes.to_vec());
    let (dec, mut first) = StreamingAnimationDecoder::open(Arc::clone(&shared), max_dim)
        .ok()??;
    if first.width == 0 || first.height == 0 || first.rgba.is_empty() {
        return None;
    }
    premultiply_rgba_in_place(&mut first.rgba);
    let mut frame_end_ms = Vec::with_capacity(meta.frame_delays_ms.len());
    let mut accum = 0u64;
    for &d in &meta.frame_delays_ms {
        accum = accum.saturating_add(d.max(16) as u64);
        frame_end_ms.push(accum);
    }
    let total_duration_ms = accum.max(dec.total_duration_ms()).max(16);
    Some(StreamingAnimatedInit {
        width: first.width,
        height: first.height,
        first_frame_premul: first.rgba,
        frame_end_ms,
        total_duration_ms,
        compressed_bytes: shared,
        max_dim,
    })
}

fn decode_thumbnail_payload(bytes: &[u8], max_dim: u32) -> Option<DecodedImagePayload> {
    if let Some(init) = decode_streaming_animated_first_frame(bytes, max_dim) {
        return Some(DecodedImagePayload::StreamingAnimated(init));
    }
    let (w, h, mut rgba) = decode_rgba8_max_dim(bytes, max_dim).ok()?;
    if w == 0 || h == 0 || rgba.is_empty() {
        return None;
    }
    premultiply_rgba_in_place(&mut rgba);
    Some(DecodedImagePayload::Static {
        width: w,
        height: h,
        premul_rgba: rgba,
    })
}

fn decode_premultiplied_payload(bytes: &[u8]) -> Option<DecodedImagePayload> {
    if let Some(init) = decode_streaming_animated_first_frame(bytes, 0) {
        return Some(DecodedImagePayload::StreamingAnimated(init));
    }
    let (w, h, mut rgba) = saki_assets::decode_rgba8(bytes).ok()?;
    premultiply_rgba_in_place(&mut rgba);
    Some(DecodedImagePayload::Static {
        width: w,
        height: h,
        premul_rgba: rgba,
    })
}

fn upload_premultiplied_rgba_texture_with_mips(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    width: u32,
    height: u32,
    mip_levels: u32,
    premul_rgba: &[u8],
    label: &str,
) -> GpuTexture {
    let tex = create_empty_rgba_texture_with_mips(device, width, height, mip_levels, label);
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &tex.texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        premul_rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    tex
}

fn upload_rgba_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    width: u32,
    height: u32,
    rgba: &[u8],
    label: &str,
) -> GpuTexture {
    let mut premul = rgba.to_vec();
    premultiply_rgba_in_place(&mut premul);
    upload_premultiplied_rgba_texture_with_mips(device, queue, width, height, 1, &premul, label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_transform_cover_16_10_and_inverse_mapping() {
        let vt = ViewportTransform::compute(1440.0, 900.0, ViewportFit::Cover);
        assert!((vt.scale_x - 1.25).abs() < 1e-5, "scale_x={}", vt.scale_x);
        assert!((vt.scale_y - 1.25).abs() < 1e-5, "scale_y={}", vt.scale_y);
        assert!((vt.off_x - (-80.0)).abs() < 1e-5, "off_x={}", vt.off_x);
        assert!(vt.off_y.abs() < 1e-5, "off_y={}", vt.off_y);

        // uniform_vec4 与反算全屏 rect 精确互逆：full_target_virtual_rect 映射到 UV [0, 1] × [0, 1]
        let u = vt.uniform_vec4();
        let [fx, fy, fw, fh] = vt.full_target_virtual_rect();
        assert!((fx * u[0] + u[2]).abs() < 1e-5);
        assert!((fy * u[1] + u[3]).abs() < 1e-5);
        assert!(((fx + fw) * u[0] + u[2] - 1.0).abs() < 1e-5);
        assert!(((fy + fh) * u[1] + u[3] - 1.0).abs() < 1e-5);

        // physical_to_virtual 与 virtual_to_physical 精确互逆
        for (px, py) in [(0.0, 0.0), (720.0, 450.0), (1440.0, 900.0), (312.5, 687.25)] {
            let (vx, vy) = vt.physical_to_virtual(px, py);
            let (rx, ry) = vt.virtual_to_physical(vx, vy);
            assert!((rx - px).abs() < 1e-4, "px={px} -> vx={vx} -> rx={rx}");
            assert!((ry - py).abs() < 1e-4, "py={py} -> vy={vy} -> ry={ry}");
        }
        // 屏幕中心严格映射到虚拟中心 (640, 360)
        let (cx, cy) = vt.physical_to_virtual(720.0, 450.0);
        assert!((cx - 640.0).abs() < 1e-4);
        assert!((cy - 360.0).abs() < 1e-4);

        // scissor 严格 clamp 在 [0, 1440] × [0, 900] 内且不越界
        let sc_full = vt
            .virtual_rect_to_scissor([0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT])
            .expect("visible scissor");
        assert_eq!(sc_full, [0, 0, 1440, 900]);
        assert!(vt.virtual_rect_to_scissor([0.0, 0.0, 40.0, 100.0]).is_none());

        // Stretch 模式回归检查
        let st = ViewportTransform::compute(1440.0, 900.0, ViewportFit::Stretch);
        assert!((st.scale_x - 1440.0 / 1280.0).abs() < 1e-5);
        assert!((st.scale_y - 900.0 / 720.0).abs() < 1e-5);
        assert!(st.off_x.abs() < 1e-5 && st.off_y.abs() < 1e-5);
        let (svx, svy) = st.physical_to_virtual(720.0, 450.0);
        assert!((svx - 640.0).abs() < 1e-4 && (svy - 360.0).abs() < 1e-4);

        // Contain 模式（16:10 全屏 UI 双轨核心）：等比居中、零裁切，full_target_virtual_rect 为 [0, -40, 1280, 800]
        let ct = ViewportTransform::compute(1440.0, 900.0, ViewportFit::Contain);
        assert!((ct.scale_x - 1.125).abs() < 1e-5, "scale_x={}", ct.scale_x);
        assert!((ct.scale_y - 1.125).abs() < 1e-5, "scale_y={}", ct.scale_y);
        assert!(ct.off_x.abs() < 1e-5, "off_x={}", ct.off_x);
        assert!((ct.off_y - 45.0).abs() < 1e-5, "off_y={}", ct.off_y);
        let [cfx, cfy, cfw, cfh] = ct.full_target_virtual_rect();
        assert!(cfx.abs() < 1e-4);
        assert!((cfy - (-40.0)).abs() < 1e-4, "cfy={cfy}");
        assert!((cfw - 1280.0).abs() < 1e-4, "cfw={cfw}");
        assert!((cfh - 800.0).abs() < 1e-4, "cfh={cfh}");
        let cu = ct.uniform_vec4();
        assert!((cfx * cu[0] + cu[2]).abs() < 1e-5);
        assert!((cfy * cu[1] + cu[3]).abs() < 1e-5);
        assert!(((cfx + cfw) * cu[0] + cu[2] - 1.0).abs() < 1e-5);
        assert!(((cfy + cfh) * cu[1] + cu[3] - 1.0).abs() < 1e-5);
        // 四角 1280×720 逻辑 UI 全部完整落在物理屏 [0..1440, 45..855] 内
        assert_eq!(ct.virtual_to_physical(0.0, 0.0), (0.0, 45.0));
        assert_eq!(ct.virtual_to_physical(1280.0, 720.0), (1440.0, 855.0));
        assert_eq!(
            ct.virtual_rect_to_scissor([0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT]),
            Some([0, 45, 1440, 810])
        );
        // 双轨模式分流校验：Cover / Contain 下场景 Cover、UI Contain；Stretch 下均 Stretch
        assert_eq!(ViewportFit::Cover.scene_fit(), ViewportFit::Cover);
        assert_eq!(ViewportFit::Cover.ui_fit(), ViewportFit::Contain);
        assert_eq!(ViewportFit::Contain.scene_fit(), ViewportFit::Cover);
        assert_eq!(ViewportFit::Contain.ui_fit(), ViewportFit::Contain);
        assert_eq!(ViewportFit::Stretch.scene_fit(), ViewportFit::Stretch);
        assert_eq!(ViewportFit::Stretch.ui_fit(), ViewportFit::Stretch);
    }

    #[test]
    fn magnetic_end_backdrop_phases_and_tones() {
        // 1. 失控与断连瞬间（p=0.35）应包含炭纸纤维、磁环/磁针粒子与暗红撕裂线
        let mut cmds_mid = Vec::new();
        push_magnetic_end_backdrop(&mut cmds_mid, 0.35, 2.52, 0);
        assert!(cmds_mid.len() >= 100);
        assert!(cmds_mid
            .iter()
            .any(|c| matches!(c, UiDrawCommand::Particles { instances } if instances.len() > 800)));

        // 2. 铭牌定格阶段（p=0.72）：磁场退场，保留炭纸底与居中分割发丝线
        let mut cmds_plaque = Vec::new();
        push_magnetic_end_backdrop(&mut cmds_plaque, 0.72, 5.18, 0);
        assert!(cmds_plaque.len() >= 100);
        assert!(
            !cmds_plaque
                .iter()
                .any(|c| matches!(c, UiDrawCommand::Particles { .. })),
            "p=0.72 铭牌定格期磁场粒子应已退场"
        );

        // 3. 收尾黑寂期（p=0.995）仅保留纯黑底板
        let mut cmds_end = Vec::new();
        push_magnetic_end_backdrop(&mut cmds_end, 0.995, 7.16, 0);
        assert_eq!(cmds_end.len(), 1);
    }

    #[test]
    fn magnetic_wait_backdrop_builds_commands() {
        let mut cmds = Vec::new();
        push_magnetic_wait_backdrop(&mut cmds, 0.42, 4.0);
        assert!(
            cmds.len() >= 100,
            "应包含炭纸底、96 条纤维线、磁环与细磁针等命令"
        );
        assert!(
            cmds.iter()
                .any(|c| matches!(c, UiDrawCommand::Particles { instances } if instances.len() > 500)),
            "应包含磁环、磁感波与细磁针粒子批绘"
        );
    }

    #[test]
    fn offscreen_render_pipeline_smoke_test() {
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");
        let mut cmds = vec![
            UiDrawCommand::MaskedBackdrop {
                rect: [80.0, 440.0, 1120.0, 220.0],
                mask_tex: None,
                tint: [0.06, 0.05, 0.09, 0.85],
                border_color: [0.80, 0.69, 1.0, 0.55],
                border_width: 1.5,
                radius: 8.0,
                feather_top: 0.0,
                opacity: 1.0,
            },
            UiDrawCommand::Particles {
                instances: vec![ParticleInstance {
                    x: 640.0,
                    y: 360.0,
                    size: 6.0,
                    color: [0.95, 0.85, 0.60, 0.8],
                }],
            },
        ];
        push_magnetic_wait_backdrop(&mut cmds, 0.38, 3.6);
        let png = renderer
            .render_offscreen_png(360, 225, None, None, &cmds)
            .expect("render offscreen png (16:10 Cover)");
        assert!(png.starts_with(b"\x89PNG"));
    }

    #[test]
    fn sks_gpu_effects_and_transitions_offscreen_render_test() {
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");

        let mut scene = SceneState::default();
        let catalog = saki_scene::DisplayableCatalog::default();
        let mut ctx = saki_script::MapEvalContext::default();
        scene.apply_sks_scene("#1b2a4a", &[], None, None, &catalog, &mut ctx);
        scene.clear_pending_transition_snapshot();

        // 1. 测试全部 SKS 滤镜（Dreamy / 真 GPU Blur / Nostalgic / SnowMosaic）在 16:10 Cover 下离屏 GPU 渲染
        for fx in ["dreamy 0.7", "blur 0.5", "nostalgic 0.8", "snowmosaic 0.6"] {
            scene.apply_sks_fx(fx);
            let png = renderer
                .render_offscreen_png(360, 225, Some(&scene), None, &[])
                .expect("render sks filter offscreen");
            assert!(png.starts_with(b"\x89PNG"), "滤镜 {fx} 应输出合法 PNG");
        }
        scene.apply_sks_fx("none");

        // 2. 测试全部 SKS 转场（Wipe / 双段 Blink(eyeopen) 前后半段 / Pixel 双 RT 合成）渲染
        for tr_name in ["wipe", "blink", "eyeopen", "pixel"] {
            scene.apply_sks_scene("#7c3a52", &[], None, None, &catalog, &mut ctx);
            let kind = saki_scene::parse_sks_transition(tr_name).expect("parse transition");
            assert!(scene.trigger_transition(kind));
            // 前半段 (t=0.20, p=0.25)
            scene.tick(0.20, &mut ctx);
            let png1 = renderer
                .render_offscreen_png(360, 225, Some(&scene), None, &[])
                .expect("render sks transition first half");
            assert!(png1.starts_with(b"\x89PNG"), "转场 {tr_name} 前半段应输出合法 PNG");
            // 后半段 (t=0.60, p=0.75)
            scene.tick(0.40, &mut ctx);
            let png2 = renderer
                .render_offscreen_png(360, 225, Some(&scene), None, &[])
                .expect("render sks transition second half");
            assert!(png2.starts_with(b"\x89PNG"), "转场 {tr_name} 后半段应输出合法 PNG");
            scene.finish_transition();
        }

        // 3. 当 from_layers 不含 "master" 时，Dissolve / Pixel 应以纯黑 old_rt 走双 RT 混合而非硬切
        for kind in [
            saki_scene::TransitionKind::Dissolve { duration: 0.8 },
            saki_scene::TransitionKind::Pixel { duration: 0.8 },
        ] {
            let mut empty_old_scene = SceneState::default();
            empty_old_scene.layers.clear();
            empty_old_scene.apply_sks_scene("#ff0000", &[], None, None, &catalog, &mut ctx);
            empty_old_scene.trigger_transition(kind);
            if let Some(tr) = empty_old_scene.active_transition.as_mut() {
                tr.from_layers = None;
            }
            let png0 = renderer
                .render_offscreen_png(360, 225, Some(&empty_old_scene), None, &[])
                .expect("render dissolve/pixel with missing master");
            let img0 = image::load_from_memory(&png0)
                .expect("decode PNG")
                .to_rgba8();
            let px0 = img0.get_pixel(180, 112);
            assert!(
                px0[0] < 10 && px0[1] < 10 && px0[2] < 10,
                "首帧旧场景为空时应清为纯黑过渡而非硬切红底，实际={:?}",
                px0.0
            );
        }
    }

    #[test]
    fn masked_backdrop_captures_underlying_ui_with_and_without_scene() {
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");

        // 1. 无场景（has_scene == false）：底层亮红 UI Quad 上覆半透明 MaskedBackdrop，模糊区域必须采到底层红而非纯黑
        let ui_only_cmds = vec![
            UiDrawCommand::Quad {
                rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.90, 0.10, 0.10, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            },
            UiDrawCommand::MaskedBackdrop {
                rect: [160.0, 90.0, 960.0, 540.0],
                mask_tex: None,
                tint: [0.0, 0.0, 0.0, 0.15],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                feather_top: 0.0,
                opacity: 1.0,
            },
        ];
        let png_no_scene = renderer
            .render_offscreen_png(320, 180, None, None, &ui_only_cmds)
            .expect("render UI-only MaskedBackdrop");
        let img_no_scene = image::load_from_memory(&png_no_scene)
            .expect("decode PNG")
            .to_rgba8();
        let center_px = img_no_scene.get_pixel(160, 90);
        assert!(
            center_px[0] > 140 && center_px[1] < 45,
            "无场景 MaskedBackdrop 应模糊捕获底层亮红 UI，实际中心像素={:?}",
            center_px.0
        );

        // 2. 有场景 + 底层 UI 图层：绿色场景上先画亮蓝 UI Quad，再画 MaskedBackdrop，必须捕获亮蓝 UI 而非只模糊绿色场景
        let mut scene = SceneState::default();
        let catalog = saki_scene::DisplayableCatalog::default();
        let mut ctx = saki_script::MapEvalContext::default();
        scene.apply_sks_scene("#0a9e28", &[], None, None, &catalog, &mut ctx);
        scene.clear_pending_transition_snapshot();
        let scene_ui_cmds = vec![
            UiDrawCommand::Quad {
                rect: [200.0, 100.0, 880.0, 520.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.08, 0.20, 0.92, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            },
            UiDrawCommand::MaskedBackdrop {
                rect: [320.0, 180.0, 640.0, 360.0],
                mask_tex: None,
                tint: [0.0, 0.0, 0.0, 0.10],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                feather_top: 0.0,
                opacity: 1.0,
            },
        ];
        let png_with_scene = renderer
            .render_offscreen_png(320, 180, Some(&scene), None, &scene_ui_cmds)
            .expect("render scene+UI MaskedBackdrop");
        let img_with_scene = image::load_from_memory(&png_with_scene)
            .expect("decode PNG")
            .to_rgba8();
        let backdrop_px = img_with_scene.get_pixel(160, 90);
        assert!(
            backdrop_px[2] > backdrop_px[1] + 80,
            "有场景 MaskedBackdrop 应一并模糊其下方 UI 图层（亮蓝应压过场景绿），实际像素={:?}",
            backdrop_px.0
        );

        // 3. 顶部平滑羽化（feather_top > 0）：上缘 y=top+1px 处不应出现暗化/模糊硬切边，而底部应正常应用暗色毛玻璃
        let feathered_cmds = vec![
            UiDrawCommand::Quad {
                rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.92, 0.92, 0.92, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            },
            UiDrawCommand::MaskedBackdrop {
                rect: [0.0, 360.0, VIRTUAL_WIDTH, 360.0],
                mask_tex: None,
                tint: [0.0, 0.0, 0.0, 0.70],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                feather_top: 0.65,
                opacity: 1.0,
            },
        ];
        let png_feathered = renderer
            .render_offscreen_png(320, 180, None, None, &feathered_cmds)
            .expect("render feathered MaskedBackdrop");
        let img_feathered = image::load_from_memory(&png_feathered)
            .expect("decode PNG")
            .to_rgba8();
        let above_px = img_feathered.get_pixel(160, 88);
        let top_inside_px = img_feathered.get_pixel(160, 91);
        let bottom_px = img_feathered.get_pixel(160, 165);
        assert!(
            above_px[0].abs_diff(top_inside_px[0]) <= 3,
            "feather_top 羽化 MaskedBackdrop 顶缘内外不应有硬切跳变：above={:?}, top_inside={:?}",
            above_px.0,
            top_inside_px.0
        );
        assert!(
            bottom_px[0] + 100 < above_px[0],
            "feather_top 羽化 MaskedBackdrop 底部应正常应用满强度暗化毛玻璃：above={:?}, bottom={:?}",
            above_px.0,
            bottom_px.0
        );
    }

    #[test]
    fn animated_gif_texture_switches_frames_over_time() {
        use image::{Delay, Frame, Rgba, RgbaImage};
        use image::codecs::gif::GifEncoder;

        let mut gif_bytes = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut gif_bytes);
            enc.set_repeat(image::codecs::gif::Repeat::Infinite)
                .expect("set repeat");
            let red = Frame::from_parts(
                RgbaImage::from_pixel(4, 4, Rgba([220, 20, 20, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(100, 1),
            );
            let blue = Frame::from_parts(
                RgbaImage::from_pixel(4, 4, Rgba([20, 40, 230, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(100, 1),
            );
            enc.encode_frames([red, blue]).expect("encode 2-frame gif");
        }

        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");
        let key = TextureKey::Asset("stickers/test_anim.gif".to_string());
        assert!(renderer.ensure_png_bytes_texture(key.clone(), &gif_bytes));
        assert_eq!(renderer.texture_size(&key), Some((4, 4)));
        let anim = renderer
            .animated_textures
            .get(&key)
            .expect("multi-frame GIF must populate animated_textures");
        assert_eq!(anim.frame_count(), 2);
        assert_eq!(anim.frame_index_at_ms(10), 0);
        assert_eq!(anim.frame_index_at_ms(120), 1);
        assert_eq!(anim.frame_index_at_ms(210), 0);

        // 单张复写 GPU 纹理：不同时间点返回的 GPU 纹理 ID 恒定不变（确保缓存 BindGroup 稳定）
        let (id0, _v0, has0) = renderer.resolve_view_with_id(Some(&key));
        let (id1, _v1, has1) = renderer.resolve_view_with_id(Some(&key));
        assert!(has0 > 0.5 && has1 > 0.5);
        assert_eq!(id0, id1, "流式单纹理方案应复用同一 GPU 纹理 ID");

        // 验证同步切帧后实际渲染到屏幕的像素确实由红帧变为蓝帧，再循环回到红帧
        let draw_cmd = vec![UiDrawCommand::Quad {
            rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [1.0, 1.0, 1.0, 1.0],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: Some(key.clone()),
        }];
        assert_eq!(renderer.sync_animated_texture_to_ms(&key, 10), Some(0));
        let png0 = renderer
            .render_offscreen_png(16, 16, None, None, &draw_cmd)
            .expect("render gif frame 0");
        let px0 = image::load_from_memory(&png0).unwrap().to_rgba8();
        let c0 = px0.get_pixel(8, 8).0;
        assert!(c0[0] > 200 && c0[2] < 60, "第 0 帧应偏红, got {c0:?}");

        assert_eq!(renderer.sync_animated_texture_to_ms(&key, 120), Some(1));
        let png1 = renderer
            .render_offscreen_png(16, 16, None, None, &draw_cmd)
            .expect("render gif frame 1");
        let px1 = image::load_from_memory(&png1).unwrap().to_rgba8();
        let c1 = px1.get_pixel(8, 8).0;
        assert!(c1[2] > 200 && c1[0] < 60, "第 1 帧应偏蓝, got {c1:?}");

        assert_eq!(renderer.sync_animated_texture_to_ms(&key, 210), Some(0));
        assert_eq!(
            renderer.animated_textures.get(&key).unwrap().displayed_frame_idx,
            0
        );
    }

    #[test]
    fn magnetic_wait_early_progress_visible_paper_and_fade() {
        let mut cmds_early = Vec::new();
        push_magnetic_wait_backdrop(&mut cmds_early, 0.08, 0.4);
        assert!(
            cmds_early
                .iter()
                .filter(|c| matches!(c, UiDrawCommand::VerticalGradient { .. }))
                .count()
                >= 3,
            "p=0.08 应已渲染 3 段暗炭纸张渐变"
        );
        assert!(
            cmds_early
                .iter()
                .any(|c| matches!(c, UiDrawCommand::Vignette { color, .. } if color[3] > 0.25)),
            "p=0.08 应已渲染径向暗角"
        );

        let mut cmds_full = Vec::new();
        push_magnetic_wait_backdrop(&mut cmds_full, 0.14, 0.7);
        assert!(
            cmds_full
                .iter()
                .any(|c| matches!(c, UiDrawCommand::Vignette { color, .. } if (color[3] - 0.76).abs() < 0.01)),
            "p=0.14 时 fade 应已达 1.0"
        );
        assert!(
            cmds_full
                .iter()
                .any(|c| matches!(c, UiDrawCommand::Particles { instances } if instances.len() > 1500)),
            "p=0.14 应已激活磁波与磁针连续粒子"
        );
    }

    #[test]
    fn animated_webp_texture_populates_animated_textures_and_switches_frames() {
        let Some(raw_path) = std::env::var_os("SAKI_TEST_ANIMATED_WEBP") else {
            return;
        };
        let webp_path = std::path::PathBuf::from(raw_path);
        if !webp_path.is_file() {
            return;
        }
        let webp_bytes = std::fs::read(&webp_path).expect("read animated webp");
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");
        let key = TextureKey::Asset("images/cg/test_anim.webp".to_string());
        assert!(renderer.ensure_png_bytes_texture(key.clone(), &webp_bytes));
        let anim = renderer
            .animated_textures
            .get(&key)
            .expect("animated WebP must populate animated_textures");
        assert!(anim.frame_count() > 1);
        let first_end = anim.frame_end_ms[0];
        assert_eq!(anim.frame_index_at_ms(0), 0);
        assert_eq!(anim.frame_index_at_ms(first_end + 1), 1);
        assert_eq!(
            renderer.sync_animated_texture_to_ms(&key, first_end + 1),
            Some(1)
        );
    }

    #[test]
    fn request_asset_thumbnail_async_nonblocking_and_downsamples_static_and_animated() {
        use image::{Delay, Frame, Rgba, RgbaImage};
        use image::codecs::gif::GifEncoder;
        use saki_assets::MemoryAssetStore;

        let mut store = MemoryAssetStore::new();

        // 1. 静态 1024x512 PNG
        let mut png_bytes = Vec::new();
        RgbaImage::from_pixel(1024, 512, Rgba([40, 120, 220, 255]))
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        store.insert_bytes("images/cg/test_big.png", png_bytes).unwrap();

        // 2. 动图 512x320 GIF
        let mut gif_bytes = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut gif_bytes);
            enc.set_repeat(image::codecs::gif::Repeat::Infinite).unwrap();
            let f1 = Frame::from_parts(
                RgbaImage::from_pixel(512, 320, Rgba([220, 40, 40, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(80, 1),
            );
            let f2 = Frame::from_parts(
                RgbaImage::from_pixel(512, 320, Rgba([40, 220, 40, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(80, 1),
            );
            enc.encode_frames([f1, f2]).unwrap();
        }
        store
            .insert_bytes("stickers/big_anim.gif", gif_bytes)
            .unwrap();

        // 3. 外部动图 WebP（通过 SAKI_TEST_ANIMATED_WEBP 提供时一并验证）
        let webp_path = std::env::var_os("SAKI_TEST_ANIMATED_WEBP").map(std::path::PathBuf::from);
        let has_real_webp = webp_path.as_ref().is_some_and(|p| p.is_file());
        if let Some(ref p) = webp_path {
            if p.is_file() {
                let webp_bytes = std::fs::read(p).unwrap();
                store
                    .insert_bytes("images/cg/cg_cp0_q2/cg_igiari.webp", webp_bytes)
                    .unwrap();
            }
        }

        let store: Arc<dyn AssetStore> = Arc::new(store);
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");

        assert_eq!(renderer.texture_budget_bytes, 48 * 1024 * 1024);

        // 未加载时立刻返回 None，不阻塞主线程
        assert!(
            renderer
                .request_asset_thumbnail_async(Arc::clone(&store), "images/cg/test_big.png", 256)
                .is_none()
        );
        assert!(
            renderer
                .request_asset_thumbnail_async(Arc::clone(&store), "stickers/big_anim.gif", 256)
                .is_none()
        );
        assert!(
            renderer
                .request_asset_thumbnail_async(Arc::clone(&store), "images/missing.png", 256)
                .is_none()
        );
        if has_real_webp {
            assert!(
                renderer
                    .request_asset_thumbnail_async(
                        Arc::clone(&store),
                        "images/cg/cg_cp0_q2/cg_igiari.webp",
                        480,
                    )
                    .is_none()
            );
        }
        assert!(renderer.has_pending_prefetches());

        let deadline = Instant::now() + Duration::from_secs(120);
        while renderer.has_pending_prefetches() && Instant::now() < deadline {
            renderer.pump_prefetched_textures_budget(10.0);
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!renderer.has_pending_prefetches());

        // 静态缩略图：返回 Some(key)、尺寸 <= 256 且 mip_levels == 1
        let static_key = renderer
            .request_asset_thumbnail_async(Arc::clone(&store), "images/cg/test_big.png", 256)
            .expect("static thumb should be ready after pump");
        assert_eq!(renderer.texture_size(&static_key), Some((256, 128)));
        assert_eq!(renderer.textures.get(&static_key).unwrap().mip_levels, 1);

        // 动图 GIF 缩略图：进入 animated_textures、尺寸 <= 256 且帧完整
        let gif_key = renderer
            .request_asset_thumbnail_async(Arc::clone(&store), "stickers/big_anim.gif", 256)
            .expect("animated gif thumb should be ready after pump");
        assert_eq!(renderer.texture_size(&gif_key), Some((256, 160)));
        assert_eq!(
            renderer.animated_textures.get(&gif_key).unwrap().frame_count(),
            2
        );

        if has_real_webp {
            let webp_key = renderer
                .request_asset_thumbnail_async(
                    Arc::clone(&store),
                    "images/cg/cg_cp0_q2/cg_igiari.webp",
                    480,
                )
                .expect("animated webp thumb should be ready after pump");
            let (ww, wh) = renderer.texture_size(&webp_key).unwrap();
            assert!(ww <= 480 && wh <= 480);
            assert!(
                renderer
                    .animated_textures
                    .get(&webp_key)
                    .unwrap()
                    .frame_count()
                    > 1
            );
        }

        // 失败资产已记录到 prefetch_failed，重复请求不会重新入队
        assert!(
            renderer
                .request_asset_thumbnail_async(Arc::clone(&store), "images/missing.png", 256)
                .is_none()
        );
        assert!(!renderer.has_pending_prefetches());

        // Named 存档缩略图跳过 mipmap（mip_levels == 1），Asset 原图保留 mipmap
        let named_key = TextureKey::Named("save_thumb://1-1#0123456789abcdef".into());
        renderer.upload_named_rgba(named_key.clone(), 640, 360, &vec![255u8; 640 * 360 * 4]);
        assert_eq!(renderer.textures.get(&named_key).unwrap().mip_levels, 1);

        let full_asset_key = TextureKey::Asset("images/cg/full.png".into());
        renderer.upload_named_rgba(
            full_asset_key.clone(),
            640,
            360,
            &vec![255u8; 640 * 360 * 4],
        );
        assert!(renderer.textures.get(&full_asset_key).unwrap().mip_levels > 1);
    }

    #[test]
    fn prefetch_file_textures_orders_smallest_files_first() {
        let dir = std::env::temp_dir().join(format!("saki_prefetch_order_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let small = dir.join("small.png");
        let medium = dir.join("medium.png");
        let large = dir.join("large.png");
        let missing = dir.join("missing.png");
        std::fs::write(&small, vec![1u8; 64]).unwrap();
        std::fs::write(&medium, vec![2u8; 4096]).unwrap();
        std::fs::write(&large, vec![3u8; 65536]).unwrap();

        let paths = vec![
            large.to_string_lossy().into_owned(),
            missing.to_string_lossy().into_owned(),
            small.to_string_lossy().into_owned(),
            medium.to_string_lossy().into_owned(),
        ];
        let mut todo: Vec<(u64, String)> = paths
            .into_iter()
            .map(|p| {
                let sz = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(u64::MAX);
                (sz, p)
            })
            .collect();
        sort_paths_small_first_pop_order(&mut todo);

        let mut popped = Vec::new();
        while let Some((_, p)) = todo.pop() {
            popped.push(p);
        }
        assert_eq!(
            popped,
            vec![
                small.to_string_lossy().into_owned(),
                medium.to_string_lossy().into_owned(),
                large.to_string_lossy().into_owned(),
                missing.to_string_lossy().into_owned(),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotated_quad_rotates_vertices_offscreen() {
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");

        // 画布 1280×720（1:1 虚拟像素），居中放置宽 200、高 20 的水平条，旋转 90°（π/2）
        let cmds = vec![UiDrawCommand::RotatedQuad {
            rect: [540.0, 350.0, 200.0, 20.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.95, 0.25, 0.15, 1.0],
            rotation_rad: std::f32::consts::FRAC_PI_2,
            texture: None,
        }];
        let png = renderer
            .render_offscreen_png(1280, 720, None, None, &cmds)
            .expect("render RotatedQuad offscreen");
        let img = image::load_from_memory(&png)
            .expect("decode PNG")
            .to_rgba8();

        // 旋转后矩形变为宽 20（x: 630..650）、高 200（y: 260..460），上下端点应被着色
        let top_px = img.get_pixel(640, 275);
        let bottom_px = img.get_pixel(640, 445);
        assert!(
            top_px[0] > 200 && top_px[1] < 100 && top_px[2] < 80,
            "旋转后上端像素应被着色，实际={:?}",
            top_px.0
        );
        assert!(
            bottom_px[0] > 200 && bottom_px[1] < 100 && bottom_px[2] < 80,
            "旋转后下端像素应被着色，实际={:?}",
            bottom_px.0
        );

        // 原水平条左右两端外侧（x=555, x=725, y=360）在旋转后不再处于矩形内，应保持背景底色
        let left_px = img.get_pixel(555, 360);
        let right_px = img.get_pixel(725, 360);
        assert_eq!(
            left_px.0[..3],
            [0, 0, 0],
            "原左端外侧像素应保持未着色背景，实际={:?}",
            left_px.0
        );
        assert_eq!(
            right_px.0[..3],
            [0, 0, 0],
            "原右端外侧像素应保持未着色背景，实际={:?}",
            right_px.0
        );
    }

    #[test]
    fn composite_blend_crossfades_multi_layer_and_y_offset_offscreen() {
        use image::{Rgba, RgbaImage};

        assert_eq!(y_offset_key_bits(0.0), 0);
        assert_eq!(y_offset_key_bits(-0.0), 0);
        assert_ne!(y_offset_key_bits(0.25), 0);

        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");

        let from_base = TextureKey::Named("cb_test_from_base".into());
        let from_over = TextureKey::Named("cb_test_from_over".into());
        let to_base = TextureKey::Named("cb_test_to_base".into());

        let red_buf = RgbaImage::from_pixel(128, 128, Rgba([220, 20, 20, 255])).into_raw();
        let green_buf = RgbaImage::from_pixel(64, 64, Rgba([20, 220, 20, 255])).into_raw();
        let blue_buf = RgbaImage::from_pixel(128, 128, Rgba([20, 40, 220, 255])).into_raw();

        renderer.upload_named_rgba(from_base.clone(), 128, 128, &red_buf);
        renderer.upload_named_rgba(from_over.clone(), 64, 64, &green_buf);
        renderer.upload_named_rgba(to_base.clone(), 128, 128, &blue_buf);

        let from_layers = vec![
            UiCompositeLayer {
                texture: from_base,
                is_multiply: false,
                y_offset: 0.0,
            },
            UiCompositeLayer {
                texture: from_over,
                is_multiply: false,
                y_offset: 0.25,
            },
        ];
        let to_layers = vec![UiCompositeLayer {
            texture: to_base,
            is_multiply: false,
            y_offset: 0.0,
        }];

        let render_at_t = |renderer: &mut SakiRenderer, blend_t: f32| {
            let cmds = vec![
                // 明亮黄色垫底：若混合存在透底闪暗，50% 时会明显漏出黄色（R/G 异常偏高）
                UiDrawCommand::Quad {
                    rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [1.0, 1.0, 0.0, 1.0],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                },
                UiDrawCommand::CompositeBlend {
                    rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    from_layers: from_layers.clone(),
                    to_layers: to_layers.clone(),
                    blend_t,
                    alpha: 1.0,
                },
            ];
            let png = renderer
                .render_offscreen_png(320, 180, None, None, &cmds)
                .expect("render CompositeBlend offscreen");
            image::load_from_memory(&png)
                .expect("decode PNG")
                .to_rgba8()
        };

        // blend_t = 0.0：上方未偏移区应为红色，下方 y_offset=0.25 覆盖区应为绿色
        let img0 = render_at_t(&mut renderer, 0.0);
        let top0 = img0.get_pixel(160, 22);
        let bot0 = img0.get_pixel(160, 112);
        assert!(
            top0[0] > 200 && top0[1] < 40 && top0[2] < 40 && top0[3] == 255,
            "t=0.0 上方未覆盖区应为红色，实际={:?}",
            top0.0
        );
        assert!(
            bot0[0] < 40 && bot0[1] > 200 && bot0[2] < 40 && bot0[3] == 255,
            "t=0.0 下方 y_offset=0.25 覆盖区应为绿色，实际={:?}",
            bot0.0
        );
        assert!(
            renderer
                .composites
                .contains_key(&SakiRenderer::ui_composite_key(&from_layers)),
            "多层 UI 组合应已缓存到 composites"
        );

        // blend_t = 0.5：上下区域分别与蓝色均匀插值，alpha == 255 且无黄色背景透出
        let img_half = render_at_t(&mut renderer, 0.5);
        let top_half = img_half.get_pixel(160, 22);
        let bot_half = img_half.get_pixel(160, 112);
        assert_eq!(top_half[3], 255);
        assert_eq!(bot_half[3], 255);
        assert!(
            (95..=145).contains(&top_half[0])
                && top_half[1] < 45
                && (95..=145).contains(&top_half[2]),
            "t=0.5 上方应为红蓝等比插值且零透底，实际={:?}",
            top_half.0
        );
        assert!(
            bot_half[0] < 40
                && (110..=155).contains(&bot_half[1])
                && (95..=145).contains(&bot_half[2]),
            "t=0.5 下方应为绿蓝等比插值且零透底，实际={:?}",
            bot_half.0
        );

        // blend_t = 1.0：全部切换为目标蓝色图层
        let img1 = render_at_t(&mut renderer, 1.0);
        let top1 = img1.get_pixel(160, 22);
        let bot1 = img1.get_pixel(160, 112);
        assert!(
            top1[0] < 40 && top1[1] < 60 && top1[2] > 200 && top1[3] == 255,
            "t=1.0 上方应为蓝色，实际={:?}",
            top1.0
        );
        assert!(
            bot1[0] < 40 && bot1[1] < 60 && bot1[2] > 200 && bot1[3] == 255,
            "t=1.0 下方应为蓝色，实际={:?}",
            bot1.0
        );
    }

    #[test]
    fn blurred_texture_gaussian_vs_frosted_glass_offscreen() {
        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");
        renderer.set_viewport_fit(ViewportFit::Stretch);

        let tex_key = TextureKey::Named("blur_stripe_test".into());
        let (w, h) = (128u32, 128u32);
        let mut stripe_rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let v = if (x / 8) % 2 == 0 { 255u8 } else { 0u8 };
                let idx = ((y * w + x) * 4) as usize;
                stripe_rgba[idx] = v;
                stripe_rgba[idx + 1] = v;
                stripe_rgba[idx + 2] = v;
                stripe_rgba[idx + 3] = 255;
            }
        }
        renderer.upload_named_rgba(tex_key.clone(), w, h, &stripe_rgba);

        let render_style = |renderer: &mut SakiRenderer, style: UiBlurStyle| {
            let cmds = vec![UiDrawCommand::BlurredTexture {
                rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                uv: [0.0, 0.0, 1.0, 1.0],
                texture: tex_key.clone(),
                blur_uv: 0.03,
                brightness: 0.0,
                saturation: 1.0,
                alpha: 1.0,
                style,
            }];
            let png = renderer
                .render_offscreen_png(w, h, None, None, &cmds)
                .expect("render BlurredTexture offscreen");
            image::load_from_memory(&png)
                .expect("decode PNG")
                .to_rgba8()
        };

        let img_gauss = render_style(&mut renderer, UiBlurStyle::Gaussian);
        let img_frosted = render_style(&mut renderer, UiBlurStyle::FrostedGlass);

        // 统计水平相邻像素最大绝对跳变、中间灰阶数量、亮度标准差与两图差异
        let stats = |img: &image::RgbaImage| -> (f64, f64, usize, u8) {
            let mut sum = 0.0_f64;
            let mut sum_sq = 0.0_f64;
            let mut midtones = 0usize;
            let mut max_dx = 0u8;
            let n = (w * h) as f64;
            for y in 0..h {
                for x in 0..w {
                    let l = img.get_pixel(x, y)[0];
                    let lf = l as f64;
                    sum += lf;
                    sum_sq += lf * lf;
                    if (20..=235).contains(&l) {
                        midtones += 1;
                    }
                    if x > 0 {
                        let prev = img.get_pixel(x - 1, y)[0];
                        max_dx = max_dx.max(l.abs_diff(prev));
                    }
                }
            }
            let mean = sum / n;
            let std_dev = ((sum_sq / n) - mean * mean).max(0.0).sqrt();
            (mean, std_dev, midtones, max_dx)
        };

        let (g_mean, g_std, g_mid, g_max_dx) = stats(&img_gauss);
        let (f_mean, f_std, _f_mid, f_max_dx) = stats(&img_frosted);

        let mut mad = 0.0_f64;
        for y in 0..h {
            for x in 0..w {
                mad += img_gauss.get_pixel(x, y)[0].abs_diff(img_frosted.get_pixel(x, y)[0]) as f64;
            }
        }
        mad /= (w * h) as f64;

        // 边缘像素无黑边：上下边缘均值与中心行一致，左边缘（白色条纹侧）保持高亮而非黑边
        let row_mean = |img: &image::RgbaImage, y: u32| -> f64 {
            (0..w).map(|x| img.get_pixel(x, y)[0] as f64).sum::<f64>() / w as f64
        };
        let top_mean = row_mean(&img_gauss, 0);
        let mid_mean = row_mean(&img_gauss, h / 2);
        let bot_mean = row_mean(&img_gauss, h - 1);
        assert!(
            (top_mean - mid_mean).abs() < 4.0 && (bot_mean - mid_mean).abs() < 4.0,
            "Gaussian 上下边缘不应出现黑边：top={top_mean:.2}, mid={mid_mean:.2}, bot={bot_mean:.2}"
        );
        let left_edge_luma = img_gauss.get_pixel(0, h / 2)[0];
        assert!(
            left_edge_luma > 100,
            "Gaussian 左边缘（白条纹侧）不应出现黑边，实际={left_edge_luma}"
        );

        assert!(
            g_mid > (w * h / 4) as usize,
            "Gaussian 应产生大量平滑过渡中间灰阶，实际={g_mid} (mean={g_mean:.2}, std={g_std:.2}, max_dx={g_max_dx})"
        );
        assert!(
            g_max_dx < 120 && g_max_dx < f_max_dx,
            "Gaussian 边缘平滑度应明显优于原图与 FrostedGlass：g_max_dx={g_max_dx}, f_max_dx={f_max_dx}"
        );
        assert!(
            (g_std - f_std).abs() > 1.0 && mad > 5.0,
            "Gaussian 与 FrostedGlass 应呈明显不同分布与纹理：g_mean={g_mean:.2}, g_std={g_std:.2}, f_mean={f_mean:.2}, f_std={f_std:.2}, mad={mad:.2}"
        );
    }

    #[test]
    fn cross_size_character_layers_precomposite_and_dissolve_without_bleed_through() {
        use image::{Rgba, RgbaImage};
        use saki_scene::{PosCoord, SceneObject, SceneState, TransformState};

        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");

        let pose_path = "Assets/images/characters/hero1-pose6.webp".to_string();
        let happy_path = "Assets/images/characters/hero1-happy.webp".to_string();
        let sad_path = "Assets/images/characters/hero1-sad.webp".to_string();

        let pose_buf = RgbaImage::from_pixel(1080, 1976, Rgba([20, 40, 220, 255])).into_raw();
        let mut happy_img = RgbaImage::from_pixel(1080, 1920, Rgba([0, 0, 0, 0]));
        let mut sad_img = RgbaImage::from_pixel(1080, 1920, Rgba([0, 0, 0, 0]));
        for y in 400..800 {
            for x in 300..780 {
                happy_img.put_pixel(x, y, Rgba([220, 20, 20, 255]));
                sad_img.put_pixel(x, y, Rgba([20, 220, 20, 255]));
            }
        }

        renderer.upload_named_rgba(TextureKey::Asset(pose_path.clone()), 1080, 1976, &pose_buf);
        renderer.upload_named_rgba(
            TextureKey::Asset(happy_path.clone()),
            1080,
            1920,
            &happy_img.into_raw(),
        );
        renderer.upload_named_rgba(
            TextureKey::Asset(sad_path.clone()),
            1080,
            1920,
            &sad_img.into_raw(),
        );

        let mk_layer = |p: &str| ResolvedLayer {
            source: LayerSource::Image(p.to_string()),
            blend: BlendMode::Normal,
            zoom: 1.0,
            fit_to_viewport: false,
            crop: None,
            matrixcolor: MatrixColor::default(),
        };
        let prev_layers = vec![mk_layer(&pose_path), mk_layer(&happy_path)];
        let cur_layers = vec![mk_layer(&pose_path), mk_layer(&sad_path)];

        let (k_prev, pw, ph, _, _) = renderer
            .can_composite_layers(&prev_layers)
            .expect("1080x1976 + 1080x1920 异尺寸图层应允许预合成");
        let (k_cur, cw, ch, _, _) = renderer
            .can_composite_layers(&cur_layers)
            .expect("1080x1976 + 1080x1920 异尺寸图层应允许预合成");
        assert_eq!((pw, ph), (1080, 1976));
        assert_eq!((cw, ch), (1080, 1976));

        let mut scene = SceneState::default();
        scene.layers.insert(
            "master".into(),
            vec![
                SceneObject {
                    tag: "bg".into(),
                    alias: None,
                    attributes: vec![],
                    layers: vec![ResolvedLayer {
                        source: LayerSource::Solid([1.0, 1.0, 0.0, 1.0]),
                        blend: BlendMode::Normal,
                        zoom: 1.0,
                        fit_to_viewport: true,
                        crop: None,
                        matrixcolor: MatrixColor::default(),
                    }],
                    transform: TransformState::scene_default(),
                    base_transform: None,
                    atl: None,
                    zorder: 0,
                    is_scene_bg: true,
                    parallax_depth: 0.0,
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
                },
                SceneObject {
                    tag: "x".into(),
                    alias: None,
                    attributes: vec![],
                    layers: cur_layers,
                    transform: TransformState {
                        xpos: PosCoord::Fraction(0.5),
                        ypos: PosCoord::Fraction(0.5),
                        xanchor: PosCoord::Fraction(0.5),
                        yanchor: PosCoord::Fraction(0.5),
                        viewport_height_scale: Some(1.0),
                        ..TransformState::default()
                    },
                    base_transform: None,
                    atl: None,
                    zorder: 1,
                    is_scene_bg: false,
                    parallax_depth: 0.0,
                    previous_layers: Some(prev_layers),
                    local_dissolve_elapsed: 0.15,
                    local_dissolve_duration: 0.30,
                    hiding: false,
                    auto_position: false,
                    is_cg: false,
                    sks_resource_id: Some("hero1".into()),
                    sks_pose: Some("pose6".into()),
                    sks_expression: Some("sad".into()),
                    sks_pose_id: None,
                    pose_tween: None,
                    opacity_tween: None,
                    auto_lighting_mc: MatrixColor::default(),
                },
            ],
        );

        let png = renderer
            .render_offscreen_png(640, 360, Some(&scene), None, &[])
            .expect("render cross-size character dissolve offscreen");
        let img = image::load_from_memory(&png)
            .expect("decode PNG")
            .to_rgba8();

        assert!(renderer.composites.contains_key(&k_prev));
        assert!(renderer.composites.contains_key(&k_cur));

        // 身体下方纯底图区域 (x=320, y=300)：即使处于 50% 局部溶解，也不应漏出黄色背景
        let body_px = img.get_pixel(320, 300);
        assert!(
            body_px[0] < 40 && body_px[1] < 55 && body_px[2] > 200 && body_px[3] == 255,
            "异尺寸预合成局部溶解身体区域不应透底，实际={:?}",
            body_px.0
        );

        // 表情区域 (x=320, y=110，对应 1920 高度的 ~580 像素处)：应为红绿等比混合且无背景透出
        let face_px = img.get_pixel(320, 110);
        assert!(
            (95..=145).contains(&face_px[0])
                && (95..=145).contains(&face_px[1])
                && face_px[2] < 40
                && face_px[3] == 255,
            "异尺寸预合成局部溶解表情区域应为红绿平滑交叉溶解，实际={:?}",
            face_px.0
        );
    }

    #[test]
    fn stage_viewport_clear_color_nearest_sampling_and_ui_capture_1080p() {
        use saki_scene::TransformState;
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        renderer.set_nearest_sampling(true);
        renderer.set_virtual_canvas_size(1920.0, 1080.0);
        renderer.set_stage_viewport(Some([75.96, 88.94, 1768.08, 624.03]));
        renderer.set_clear_color([18.0 / 255.0, 0.0, 64.0 / 255.0, 1.0]); // #120040

        // 上传 1800x700 纯绿背景纹理，验证 nearest_sampling 下跳过 Mipmap (mip_levels == 1)
        let bg_key = TextureKey::Asset("bg_stage_test.png".into());
        let mut bg_rgba = vec![0u8; 1800 * 700 * 4];
        for px in bg_rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&[30, 210, 80, 255]);
        }
        renderer.upload_named_rgba(bg_key.clone(), 1800, 700, &bg_rgba);
        assert_eq!(
            renderer.textures.get(&bg_key).map(|t| t.mip_levels),
            Some(1),
            "nearest_sampling 开启时静态纹理应跳过 Mipmap (mip_level_count = 1)"
        );

        let mut scene = SceneState::default();
        scene.set_virtual_canvas_size(1920.0, 1080.0);
        scene.set_stage_viewport(Some([75.96, 88.94, 1768.08, 624.03]));
        let mut bg_tf = TransformState::scene_default();
        // 故意给极大 xoffset 测试防露边位移钳制
        bg_tf.xoffset = 600.0;
        scene.layers.insert(
            "master".into(),
            vec![SceneObject {
                tag: "bg".into(),
                alias: None,
                attributes: vec![],
                layers: vec![ResolvedLayer {
                    source: LayerSource::Image("bg_stage_test.png".into()),
                    blend: BlendMode::Normal,
                    zoom: 1.0,
                    fit_to_viewport: true,
                    crop: None,
                    matrixcolor: MatrixColor::default(),
                }],
                transform: bg_tf,
                base_transform: None,
                atl: None,
                zorder: 0,
                is_scene_bg: true,
                parallax_depth: 0.0,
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
            }],
        );

        // 在舞台下方绘制 1080p 对话框 UI 区域（y=750..1050）验证场景 + UI 合成截帧
        let ui_cmds = vec![UiDrawCommand::Quad {
            rect: [438.0, 750.0, 1170.0, 300.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.95, 0.85, 0.95, 1.0],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        }];
        let png = renderer
            .render_offscreen_png(960, 540, Some(&scene), None, &ui_cmds)
            .expect("render 1080p stage + UI offscreen");
        let img = image::load_from_memory(&png).expect("decode PNG").to_rgba8();

        // 舞台左边缘外侧 (virtual x=20, y=300 -> phys 10, 150) 必须为 #120040
        let outer = img.get_pixel(10, 150);
        assert!(
            (14..=22).contains(&outer[0]) && outer[1] <= 4 && (60..=68).contains(&outer[2]),
            "舞台外围应清屏为 #120040，实际={:?}",
            outer.0
        );
        // 舞台内左缘 (virtual x=100, y=300 -> phys 50, 150)：尽管 xoffset=600 仍应防露边钳制为背景绿色
        let stage_left = img.get_pixel(50, 150);
        assert!(
            stage_left[1] > 190 && stage_left[0] < 50,
            "舞台内背景防露边钳制应完全铺满舞台左缘，实际={:?}",
            stage_left.0
        );
        // 下方 UI 对话框区 (virtual x=1000, y=900 -> phys 500, 450)：应完整绘制 UI 浅粉白
        let ui_px = img.get_pixel(500, 450);
        assert!(
            ui_px[0] > 230 && ui_px[1] > 205 && ui_px[2] > 230,
            "render_offscreen_png 应完整合成 UI 层，实际={:?}",
            ui_px.0
        );
    }

    #[test]
    fn silhouette_mask_reveal_rotation_and_bottom_reveal_offscreen() {
        use saki_scene::{PosCoord, TransformState};
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        renderer.set_nearest_sampling(true);

        // 构造 100x200 角色纹理：上半部分纯蓝 (0,0,255)，下半部分纯绿 (0,255,0)，最左 10px 透明
        let mut rgba = vec![0u8; 100 * 200 * 4];
        for y in 0..200u32 {
            for x in 0..100u32 {
                let idx = ((y * 100 + x) * 4) as usize;
                if x < 10 {
                    rgba[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
                } else if y < 100 {
                    rgba[idx..idx + 4].copy_from_slice(&[0, 0, 255, 255]);
                } else {
                    rgba[idx..idx + 4].copy_from_slice(&[0, 255, 0, 255]);
                }
            }
        }
        renderer.upload_named_rgba(TextureKey::Asset("hero_sil.png".into()), 100, 200, &rgba);

        let make_scene = |sil: Option<[f32; 4]>, mask_reveal: f32, rotate: f32, reveal_bottom: f32| {
            let mut sc = SceneState::default();
            sc.layers.insert(
                "master".into(),
                vec![SceneObject {
                    tag: "hero".into(),
                    alias: None,
                    attributes: vec![],
                    layers: vec![ResolvedLayer {
                        source: LayerSource::Image("hero_sil.png".into()),
                        blend: BlendMode::Normal,
                        zoom: 1.0,
                        fit_to_viewport: false,
                        crop: None,
                        matrixcolor: MatrixColor::default(),
                    }],
                    transform: TransformState {
                        xpos: PosCoord::Pixels(640.0),
                        ypos: PosCoord::Pixels(360.0),
                        xanchor: PosCoord::Fraction(0.5),
                        yanchor: PosCoord::Fraction(0.5),
                        rotate,
                        silhouette_color: sil,
                        mask_reveal,
                        reveal_bottom,
                        ..TransformState::default()
                    },
                    base_transform: None,
                    atl: None,
                    zorder: 1,
                    is_scene_bg: false,
                    parallax_depth: 0.0,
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
                }],
            );
            sc
        };

        // 1) 全剪影 #FF66CC (255, 102, 204) + mask_reveal = 0.0
        let pink = [1.0, 0.4, 0.8, 1.0];
        let png_sil = renderer
            .render_offscreen_png(1280, 720, Some(&make_scene(Some(pink), 0.0, 0.0, 1.0)), None, &[])
            .expect("render silhouette");
        let img_sil = image::load_from_memory(&png_sil).unwrap().to_rgba8();
        let top_px = img_sil.get_pixel(650, 310);
        let trans_px = img_sil.get_pixel(593, 310);
        assert!(
            top_px[0] > 245 && (95..=110).contains(&top_px[1]) && (198..=210).contains(&top_px[2]),
            "全剪影非透明像素应为纯 #FF66CC，实际={:?}",
            top_px.0
        );
        assert!(
            trans_px[0] < 5 && trans_px[1] < 5 && trans_px[2] < 5,
            "全剪影透明像素应保持透明（显示黑底），实际={:?}",
            trans_px.0
        );

        // 2) 去蒙版半程 mask_reveal = 0.5（原蓝 (0,0,255) 与粉 (255,102,204) 混合 -> ~(128, 51, 230)）
        let png_mid = renderer
            .render_offscreen_png(1280, 720, Some(&make_scene(Some(pink), 0.5, 0.0, 1.0)), None, &[])
            .expect("render unmask mid");
        let img_mid = image::load_from_memory(&png_mid).unwrap().to_rgba8();
        let mid_px = img_mid.get_pixel(650, 310);
        assert!(
            (115..=140).contains(&mid_px[0])
                && (42..=62).contains(&mid_px[1])
                && mid_px[2] > 215,
            "mask_reveal=0.5 应平滑过渡回原图，实际={:?}",
            mid_px.0
        );

        // 3) 倒挂旋转 π 弧度：原上半蓝与下半绿互换，顶部 y=310 应变为绿色
        let png_rot = renderer
            .render_offscreen_png(
                1280,
                720,
                Some(&make_scene(None, 0.0, std::f32::consts::PI, 1.0)),
                None,
                &[],
            )
            .expect("render rotated 180 deg");
        let img_rot = image::load_from_memory(&png_rot).unwrap().to_rgba8();
        let rot_top = img_rot.get_pixel(640, 310);
        let rot_bot = img_rot.get_pixel(640, 410);
        assert!(
            rot_top[1] > 230 && rot_top[2] < 15,
            "旋转 π 后上方应呈现原下半部绿色，实际={:?}",
            rot_top.0
        );
        assert!(
            rot_bot[2] > 230 && rot_bot[1] < 15,
            "旋转 π 后下方应呈现原上半部蓝色，实际={:?}",
            rot_bot.0
        );

        // 4) 自底向上揭示 reveal_bottom = 0.5：上半部 y=310 应裁切为黑底，下半部 y=410 保留绿色
        let png_rev = renderer
            .render_offscreen_png(1280, 720, Some(&make_scene(None, 0.0, 0.0, 0.5)), None, &[])
            .expect("render reveal_bottom 0.5");
        let img_rev = image::load_from_memory(&png_rev).unwrap().to_rgba8();
        let rev_top = img_rev.get_pixel(650, 310);
        let rev_bot = img_rev.get_pixel(650, 410);
        assert!(
            rev_top[0] < 5 && rev_top[1] < 5 && rev_top[2] < 5,
            "reveal_bottom=0.5 上半部应被裁切隐藏，实际={:?}",
            rev_top.0
        );
        assert!(
            rev_bot[1] > 230 && rev_bot[0] < 10,
            "reveal_bottom=0.5 下半部应完整显示绿色，实际={:?}",
            rev_bot.0
        );
    }

    #[test]
    fn pixel_two_stage_and_all_scene_filters_offscreen() {
        use saki_scene::TransformState;
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };

        let make_solid_bg = |col: [f32; 4]| SceneObject {
            tag: "bg".into(),
            alias: None,
            attributes: vec![],
            layers: vec![ResolvedLayer {
                source: LayerSource::Solid(col),
                blend: BlendMode::Normal,
                zoom: 1.0,
                fit_to_viewport: true,
                crop: None,
                matrixcolor: MatrixColor::default(),
            }],
            transform: TransformState::scene_default(),
            base_transform: None,
            atl: None,
            zorder: 0,
            is_scene_bg: true,
            parallax_depth: 0.0,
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
        };

        // 1) Pixel 两阶段转场：前半段 (0.25) 保持旧画面纯红，后半段 (0.75) 切换为新画面纯蓝
        let mut sc = SceneState::default();
        sc.layers
            .insert("master".into(), vec![make_solid_bg([0.0, 0.0, 1.0, 1.0])]);
        let mut from_map = std::collections::BTreeMap::new();
        from_map.insert("master".into(), vec![make_solid_bg([1.0, 0.0, 0.0, 1.0])]);
        sc.active_transition = Some(saki_scene::ActiveTransition {
            kind: saki_scene::TransitionKind::Pixel { duration: 1.0 },
            elapsed: 0.25,
            total_duration: 1.0,
            from_layers: Some(from_map.clone()),
        });
        let png_p1 = renderer
            .render_offscreen_png(320, 180, Some(&sc), None, &[])
            .expect("pixel stage 1");
        let img_p1 = image::load_from_memory(&png_p1).unwrap().to_rgba8();
        let p1 = img_p1.get_pixel(160, 90);
        assert!(
            p1[0] > 230 && p1[2] < 20,
            "Pixel 前半段应只采样旧场景红色，实际={:?}",
            p1.0
        );

        sc.active_transition = Some(saki_scene::ActiveTransition {
            kind: saki_scene::TransitionKind::Pixel { duration: 1.0 },
            elapsed: 0.75,
            total_duration: 1.0,
            from_layers: Some(from_map),
        });
        let png_p2 = renderer
            .render_offscreen_png(320, 180, Some(&sc), None, &[])
            .expect("pixel stage 2");
        let img_p2 = image::load_from_memory(&png_p2).unwrap().to_rgba8();
        let p2 = img_p2.get_pixel(160, 90);
        assert!(
            p2[2] > 230 && p2[0] < 20,
            "Pixel 后半段应切换采样新场景蓝色，实际={:?}",
            p2.0
        );

        // 2) 四大场景后处理滤镜：Nostalgic / Dreamy / Blur / SnowMosaic
        sc.active_transition = None;
        sc.layers
            .insert("master".into(), vec![make_solid_bg([0.2, 0.2, 0.2, 1.0])]);
        for filter_expr in [
            "nostalgic intensity:0.9 animation:none",
            "dreamy intensity:0.9 animation:none",
            "blur intensity:0.9 animation:none",
            "snowmosaic intensity:0.8 animation:none",
        ] {
            sc.scene_filter = saki_scene::SceneFilterState::parse(filter_expr);
            let png = renderer
                .render_offscreen_png(320, 180, Some(&sc), None, &[])
                .unwrap_or_else(|e| panic!("scene filter `{filter_expr}` 渲染失败: {e}"));
            let img = image::load_from_memory(&png).unwrap().to_rgba8();
            let c = img.get_pixel(160, 90);
            if filter_expr.starts_with("nostalgic") {
                assert!(
                    c[0] > c[2] + 20,
                    "nostalgic 应呈现明显暖琥珀色偏，实际={:?}",
                    c.0
                );
            } else if filter_expr.starts_with("dreamy") {
                assert!(
                    c[0] > 65 && c[2] > 65,
                    "dreamy 中心应提亮柔光泛白，实际={:?}",
                    c.0
                );
            } else if filter_expr.starts_with("snowmosaic") {
                assert!(
                    c[2] > 120,
                    "snowmosaic 应呈现冷灰蓝与雪花高亮，实际={:?}",
                    c.0
                );
            }
        }
    }

    #[test]
    fn bg_video_glitch_black_key_and_crt_packed_alpha_overlay_offscreen() {
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };

        // 1) bg_video 底层纯绿
        let mut bg_rgba = vec![0u8; 64 * 64 * 4];
        for px in bg_rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&[20, 180, 40, 255]);
        }
        renderer.upload_bg_video_frame(&VideoFrameData::Rgba8 {
            width: 64,
            height: 64,
            rgba: bg_rgba,
        });

        // 2) glitch_video：左半黑底 (5,5,5 -> R+G+B=15 < 24 应完全抠透)，右半亮洋红 (255,0,255 -> A'=1.0)
        let mut glitch_rgba = vec![0u8; 64 * 64 * 4];
        for y in 0..64usize {
            for x in 0..64usize {
                let i = (y * 64 + x) * 4;
                if x < 32 {
                    glitch_rgba[i..i + 4].copy_from_slice(&[5, 5, 5, 255]);
                } else {
                    glitch_rgba[i..i + 4].copy_from_slice(&[255, 0, 255, 255]);
                }
            }
        }
        renderer.upload_glitch_video_frame(&VideoFrameData::Rgba8 {
            width: 64,
            height: 64,
            rgba: glitch_rgba,
        });
        renderer.set_glitch_video_opacity(1.0);

        let png_glitch = renderer
            .render_offscreen_png(320, 180, None, None, &[])
            .expect("render bg_video + glitch black-key");
        let img_glitch = image::load_from_memory(&png_glitch).unwrap().to_rgba8();
        let left_px = img_glitch.get_pixel(60, 90);
        let right_px = img_glitch.get_pixel(260, 90);
        assert!(
            left_px[1] > 160 && left_px[0] < 40,
            "glitch 黑底 (5,5,5) 应被完整抠透露出底层绿色 bg_video，实际={:?}",
            left_px.0
        );
        assert!(
            right_px[0] > 235 && right_px[1] < 20 && right_px[2] > 235,
            "glitch 亮洋红区域应完整覆在最前，实际={:?}",
            right_px.0
        );

        // 3) 全局 CRT Packed-Alpha-Right + BlendMode.overlay
        renderer.clear_bg_video_frame();
        renderer.clear_glitch_video_frame();

        // 构造 128x64 Packed-Alpha-Right CRT 动态帧：
        // 左半 (0..64) 全白 (255,255,255)；右半上区全黑 (alpha=0)，右半下区全白 (alpha=1)
        let mut crt_rgba = vec![0u8; 128 * 64 * 4];
        for y in 0..64usize {
            for x in 0..128usize {
                let i = (y * 128 + x) * 4;
                if x < 64 {
                    crt_rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
                } else if y < 32 {
                    crt_rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
                } else {
                    crt_rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
        }
        renderer.upload_crt_video_frame(&VideoFrameData::Rgba8 {
            width: 128,
            height: 64,
            rgba: crt_rgba,
        });
        renderer.set_crt_overlay(CrtOverlayParams {
            enabled: true,
            dynamic_opacity: 0.5,
            static_opacity: 0.0,
            static_texture: None,
        });

        // 底图画 50% 中灰 (128, 128, 128)：白光 overlay 在 dst=0.5 时理论结果=1.0，乘 opacity=0.5 后应提亮至 ~191
        let gray_cmds = vec![UiDrawCommand::Quad {
            rect: [0.0, 0.0, 1280.0, 720.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.5, 0.5, 0.5, 1.0],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        }];
        let png_crt = renderer
            .render_offscreen_png(320, 180, None, None, &gray_cmds)
            .expect("render CRT overlay");
        let img_crt = image::load_from_memory(&png_crt).unwrap().to_rgba8();
        let crt_top = img_crt.get_pixel(160, 30); // 右半黑 -> alpha=0 -> 保持中灰 ~128
        let crt_bot = img_crt.get_pixel(160, 150); // 右半白 -> alpha=1 -> overlay 提亮至 ~191
        assert!(
            (120..=136).contains(&crt_top[0]),
            "CRT Packed-Alpha=0 区域应保持原中灰，实际={:?}",
            crt_top.0
        );
        assert!(
            (180..=202).contains(&crt_bot[0]),
            "CRT Packed-Alpha=1 区域按 Overlay@0.5 应提亮至 ~191，实际={:?}",
            crt_bot.0
        );
    }

    #[test]
    fn glitch_video_command_clips_strictly_to_target_rect_with_boxfit_cover() {
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        renderer.set_virtual_canvas_size(1280.0, 720.0);
        renderer.set_viewport_fit(ViewportFit::Contain);

        // 构造 128×64 (2:1) 故障视频帧：
        // - 两侧各 16px (x < 16 || x >= 112) 为亮青色 (0, 255, 255)：在 4:3 目标矩形 [400×300] 下按 BoxFit.cover 居中裁剪应被完全裁掉
        // - 中左区 [16, 64) 为亮红 (255, 40, 40)
        // - 中右区 [64, 112) 为亮洋红 (255, 0, 255)
        let mut glitch_rgba = vec![0u8; 128 * 64 * 4];
        for y in 0..64usize {
            for x in 0..128usize {
                let i = (y * 128 + x) * 4;
                if x < 16 || x >= 112 {
                    glitch_rgba[i..i + 4].copy_from_slice(&[0, 255, 255, 255]);
                } else if x < 64 {
                    glitch_rgba[i..i + 4].copy_from_slice(&[255, 40, 40, 255]);
                } else {
                    glitch_rgba[i..i + 4].copy_from_slice(&[255, 0, 255, 255]);
                }
            }
        }
        renderer.upload_glitch_video_frame(&VideoFrameData::Rgba8 {
            width: 128,
            height: 64,
            rgba: glitch_rgba,
        });
        renderer.set_glitch_video_opacity(1.0);

        let target_rect = [200.0, 150.0, 400.0, 300.0];
        let cmds = vec![
            UiDrawCommand::Quad {
                rect: [0.0, 0.0, 1280.0, 720.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [20.0 / 255.0, 180.0 / 255.0, 40.0 / 255.0, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            },
            UiDrawCommand::GlitchVideo {
                rect: target_rect,
                opacity: 1.0,
            },
        ];

        let png = renderer
            .render_offscreen_png(1280, 720, None, None, &cmds)
            .expect("render localized glitch video rect");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();

        // 1. 逐像素核查：矩形 [200, 150, 400, 300] 之外的 100% 像素必须完全不受故障视频污染
        for y in 0..720u32 {
            for x in 0..1280u32 {
                let inside = (200..600).contains(&x) && (150..450).contains(&y);
                if !inside {
                    let px = img.get_pixel(x, y).0;
                    assert!(
                        px[0] <= 24 && px[1] >= 176 && px[1] <= 184 && px[2] <= 44,
                        "矩形外像素 ({x},{y}) 遭故障视频污染: {px:?}"
                    );
                }
            }
        }

        // 2. 矩形内部应按 BoxFit.cover 居中铺满（左红、右洋红，且两翼青色已被居中裁剪掉）
        let left_in = img.get_pixel(220, 300).0;
        let right_in = img.get_pixel(580, 300).0;
        assert!(
            left_in[0] > 235 && left_in[1] < 60 && left_in[2] < 60,
            "局部故障矩形左侧应为 BoxFit.cover 居中裁剪后的亮红色，实际={left_in:?}"
        );
        assert!(
            right_in[0] > 235 && right_in[1] < 20 && right_in[2] > 235,
            "局部故障矩形右侧应为 BoxFit.cover 居中裁剪后的亮洋红，实际={right_in:?}"
        );
    }

    #[test]
    fn single_shot_timed_gif_clamps_to_last_frame() {
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        let key = TextureKey::Named("mouse_click_test.gif".into());
        let red_frame = saki_assets::AnimatedRgbaFrame {
            width: 16,
            height: 16,
            rgba: [255u8, 0, 0, 255].repeat(16 * 16),
            delay_ms: 100,
        };
        let blue_frame = saki_assets::AnimatedRgbaFrame {
            width: 16,
            height: 16,
            rgba: [0u8, 0, 255, 255].repeat(16 * 16),
            delay_ms: 100,
        };
        renderer.upload_animated_premultiplied(
            key.clone(),
            AnimatedRgbaFrames {
                width: 16,
                height: 16,
                frames: vec![red_frame, blue_frame],
                total_duration_ms: 200,
            },
        );
        assert_eq!(renderer.animated_texture_duration_ms(&key), Some(200));

        // t = 0.02s -> 第 0 帧红色
        let cmds_t0 = vec![UiDrawCommand::StyledQuad {
            rect: [0.0, 0.0, 1280.0, 720.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [1.0, 1.0, 1.0, 1.0],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: Some(key.clone()),
            use_linear: Some(false),
            anim_elapsed_secs: Some(0.02),
            rotation_rad: 0.0,
        }];
        let png0 = renderer
            .render_offscreen_png(128, 72, None, None, &cmds_t0)
            .expect("render gif t=0.02");
        let px0 = image::load_from_memory(&png0)
            .unwrap()
            .to_rgba8()
            .get_pixel(64, 36)
            .0;
        assert!(
            px0[0] > 230 && px0[2] < 20,
            "单次 GIF t=0.02s 应显示首帧红色，实际={px0:?}"
        );

        // t = 0.55s（远超 200ms 总时长）-> 必须钳位停留在末帧蓝色，绝不回绕到首帧红色
        let cmds_t_end = vec![UiDrawCommand::StyledQuad {
            rect: [0.0, 0.0, 1280.0, 720.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [1.0, 1.0, 1.0, 1.0],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: Some(key),
            use_linear: Some(false),
            anim_elapsed_secs: Some(0.55),
            rotation_rad: 0.0,
        }];
        let png_end = renderer
            .render_offscreen_png(128, 72, None, None, &cmds_t_end)
            .expect("render gif t=0.55");
        let px_end = image::load_from_memory(&png_end)
            .unwrap()
            .to_rgba8()
            .get_pixel(64, 36)
            .0;
        assert!(
            px_end[2] > 230 && px_end[0] < 20,
            "单次 GIF 超时后应钳位至末帧蓝色，实际={px_end:?}"
        );
    }

    #[test]
    fn content_top_inset_and_independent_top_bar_pass_offscreen() {
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        renderer.set_virtual_canvas_size(1920.0, 1080.0);
        renderer.set_viewport_fit(ViewportFit::Stretch);
        renderer.set_content_top_inset_px(30.0);
        assert_eq!(
            renderer.content_viewport_rect(640, 360),
            [0.0, 30.0, 640.0, 330.0]
        );

        // 顶栏绘制纯浅紫 (233, 212, 233) 且左右各留 8px 透明镂空角，游戏内容区从虚拟 y=0 开始绘制纯绿条 (30, 210, 60)
        renderer.set_top_bar_commands(
            vec![UiDrawCommand::Quad {
                rect: [8.0, 0.0, 624.0, 30.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [233.0 / 255.0, 212.0 / 255.0, 233.0 / 255.0, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            }],
            [640.0, 30.0],
        );
        // 核验统一坐标系反算：顶栏物理 y=15 -> 虚拟 y=-15；内容区物理 y=30 -> 虚拟 y=0；物理 y=360 -> 虚拟 y=1080
        let (bvx, bvy) = renderer.physical_to_ui_virtual(640, 360, 320.0, 15.0);
        assert!((bvx - 320.0).abs() < 0.01 && (bvy + 15.0).abs() < 0.01);
        let (cvx0, cvy0) = renderer.physical_to_ui_virtual(640, 360, 320.0, 30.0);
        assert!((cvx0 - 960.0).abs() < 0.01 && cvy0.abs() < 0.01);
        let (cvx1, cvy1) = renderer.physical_to_ui_virtual(640, 360, 640.0, 360.0);
        assert!((cvx1 - 1920.0).abs() < 0.01 && (cvy1 - 1080.0).abs() < 0.01);

        // 开启强暗色 CRT 覆层，验证顶栏完全不受 CRT 影响，而下方内容区受 CRT 叠加
        let mut crt_rgba = vec![0u8; 64 * 32 * 4];
        for y in 0..32usize {
            for x in 0..64usize {
                let i = (y * 64 + x) * 4;
                if x < 32 {
                    crt_rgba[i..i + 4].copy_from_slice(&[40, 40, 40, 255]);
                } else {
                    crt_rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
        }
        renderer.upload_crt_video_frame(&VideoFrameData::Rgba8 {
            width: 64,
            height: 32,
            rgba: crt_rgba,
        });
        renderer.set_crt_overlay(CrtOverlayParams {
            enabled: true,
            dynamic_opacity: 0.5,
            static_opacity: 0.0,
            static_texture: None,
        });

        let ui_cmds = vec![
            // 游戏内容区最顶部 10%（虚拟 y=0..108 -> 物理 y=30..63），验证不被顶栏裁切
            UiDrawCommand::Quad {
                rect: [0.0, 0.0, 1920.0, 108.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [30.0 / 255.0, 210.0 / 255.0, 60.0 / 255.0, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            },
            // 游戏内容区下半部纯蓝
            UiDrawCommand::Quad {
                rect: [0.0, 108.0, 1920.0, 972.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [40.0 / 255.0, 80.0 / 255.0, 220.0 / 255.0, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            },
        ];

        let png = renderer
            .render_offscreen_png(640, 360, None, None, &ui_cmds)
            .expect("render top bar + content inset");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();

        // 1) 顶栏中心 (320, 15) 必须保持精确原色 (233, 212, 233, 255)，完全不受 CRT 压暗影响
        let bar_px = img.get_pixel(320, 15).0;
        assert!(
            (229..=237).contains(&bar_px[0])
                && (208..=216).contains(&bar_px[1])
                && (229..=237).contains(&bar_px[2])
                && bar_px[3] == 255,
            "独立顶栏应不受 CRT 影响保持精确不透明浅紫色 (233,212,233,255)，实际={bar_px:?}"
        );
        // 1b) 顶栏左右上角镂空区 (2, 2) 与 (637, 2) 必须保持完全透明 (0,0,0,0)，不得出现黑底
        let tl_cutout = img.get_pixel(2, 2).0;
        let tr_cutout = img.get_pixel(637, 2).0;
        assert_eq!(
            tl_cutout,
            [0, 0, 0, 0],
            "顶栏左上角镂空应保持完全透明，实际={tl_cutout:?}"
        );
        assert_eq!(
            tr_cutout,
            [0, 0, 0, 0],
            "顶栏右上角镂空应保持完全透明，实际={tr_cutout:?}"
        );

        // 2) 游戏画布虚拟 y=0 映射到物理 y=30，取 y=45 必须完整呈现顶部绿条（经暗色 CRT 压暗后仍以绿通道主导且 alpha=255）
        let content_top_px = img.get_pixel(320, 45).0;
        assert_eq!(
            content_top_px[3], 255,
            "顶栏下方游戏内容区必须保持完全不透明，实际={content_top_px:?}"
        );
        assert!(
            content_top_px[1] > content_top_px[0] + 60 && content_top_px[1] > content_top_px[2] + 50,
            "游戏画布顶部区域 (y=45) 应完整下移至顶栏下方且未被裁顶，实际={content_top_px:?}"
        );
        // 且受暗色 CRT (40/255 @ 0.5) 经标准 W3C Overlay 叠加后，绿通道应低于原始 210（约 195），红通道也从 30 压暗至 ~20
        assert!(
            content_top_px[1] < 202 && content_top_px[0] < 26,
            "内容区应正常受标准 W3C Overlay CRT 压暗叠加，实际={content_top_px:?}"
        );
    }

    #[test]
    fn stage_backdrop_border_and_breakout_character_offscreen() {
        use saki_scene::{PosCoord, TransformState};
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        renderer.set_nearest_sampling(true);
        renderer.set_virtual_canvas_size(1920.0, 1080.0);
        renderer.set_stage_viewport(Some([75.96, 88.94, 1768.08, 624.03]));
        renderer.set_clear_color([18.0 / 255.0, 0.0, 64.0 / 255.0, 1.0]); // #120040

        // Layer 1: 外围底图 title_background.png 模拟纹理（粉紫色 220, 125, 240）
        let backdrop_key = TextureKey::Named("test_title_bg".into());
        let backdrop_rgba = [220u8, 125, 240, 255].repeat(64 * 36);
        renderer.upload_named_rgba(backdrop_key.clone(), 64, 36, &backdrop_rgba);
        renderer.set_stage_backdrop_texture(Some(backdrop_key));

        // Layer 3: 舞台白色框线（宽 8 虚拟像素）
        renderer.set_stage_border(Some([1.0, 1.0, 1.0, 1.0]), 8.0);

        // Layer 2: 舞台背景纹理（纯绿 30, 200, 70）
        let bg_rgba = [30u8, 200, 70, 255].repeat(180 * 70);
        renderer.upload_named_rgba(TextureKey::Asset("stage_bg_only.png".into()), 180, 70, &bg_rgba);

        // Layer 4: 居中破框角色立绘（纯红 240, 30, 40），虚拟高度 920px，垂直横跨 y=20..940，同时突破舞台上边 (88.94) 与下边 (712.97)
        let char_rgba = [240u8, 30, 40, 255].repeat(40 * 100);
        renderer.upload_named_rgba(TextureKey::Asset("breakout_char_a.png".into()), 40, 100, &char_rgba);

        // 全屏 CG 纹理（纯蓝 25, 60, 245）
        let cg_rgba = [25u8, 60, 245, 255].repeat(64 * 36);
        renderer.upload_named_rgba(TextureKey::Asset("fullscreen_cg.png".into()), 64, 36, &cg_rgba);

        let mut scene = SceneState::default();
        scene.set_virtual_canvas_size(1920.0, 1080.0);
        scene.set_stage_viewport(Some([75.96, 88.94, 1768.08, 624.03]));
        let bg_obj = SceneObject {
            tag: "bg".into(),
            alias: None,
            attributes: vec![],
            layers: vec![ResolvedLayer {
                source: LayerSource::Image("stage_bg_only.png".into()),
                blend: BlendMode::Normal,
                zoom: 1.0,
                fit_to_viewport: true,
                crop: None,
                matrixcolor: MatrixColor::default(),
            }],
            transform: TransformState::scene_default(),
            base_transform: None,
            atl: None,
            zorder: 0,
            is_scene_bg: true,
            parallax_depth: 0.0,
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
        };
        let char_obj = SceneObject {
            tag: "char_a".into(),
            alias: None,
            attributes: vec![],
            layers: vec![ResolvedLayer {
                source: LayerSource::Image("breakout_char_a.png".into()),
                blend: BlendMode::Normal,
                zoom: 1.0,
                fit_to_viewport: false,
                crop: None,
                matrixcolor: MatrixColor::default(),
            }],
            transform: TransformState {
                xpos: PosCoord::Fraction(0.5),
                ypos: PosCoord::Pixels(940.0),
                xanchor: PosCoord::Fraction(0.5),
                yanchor: PosCoord::Fraction(1.0),
                viewport_height_scale: Some(920.0 / 1080.0),
                ..TransformState::default()
            },
            base_transform: None,
            atl: None,
            zorder: 10,
            is_scene_bg: false,
            parallax_depth: 0.0,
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
        };
        scene.layers.insert("master".into(), vec![bg_obj.clone(), char_obj]);

        // 渲染 960x540（虚拟坐标 / 2 = 物理像素）
        let png = renderer
            .render_offscreen_png(960, 540, Some(&scene), None, &[])
            .expect("render 4-layer stage + breakout character");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();

        // 1) 舞台左侧外围 (virtual 20, 300 -> phys 10, 150)：必须显示外围底图粉紫色，绝非 #120040
        let outer = img.get_pixel(10, 150).0;
        assert!(
            outer[0] > 200 && (110..=140).contains(&outer[1]) && outer[2] > 220,
            "舞台外围应绘制 stage_backdrop_texture 粉紫底图，实际={outer:?}"
        );
        // 2) 舞台内部非角色区 (virtual 300, 300 -> phys 150, 150)：纯绿背景
        let stage_bg_px = img.get_pixel(150, 150).0;
        assert!(
            stage_bg_px[1] > 180 && stage_bg_px[0] < 50,
            "舞台内部背景区应显示绿色舞台背景，实际={stage_bg_px:?}"
        );
        // 3) 舞台上边非角色区 (virtual 300, 92 -> phys 150, 46)：不透明绿背景必须完整盖住位于下方的 stage_border（不再露白边）
        let border_px = img.get_pixel(150, 46).0;
        assert!(
            border_px[1] > 180 && border_px[0] < 50,
            "有不透明舞台背景时，位于背景下的 stage_border 应被绿背景完整盖住，实际={border_px:?}"
        );
        // 3b) 无舞台背景时，stage_border 仍应作为底框在舞台上边正常兜底显示纯白
        let mut empty_bg_scene = scene.clone();
        empty_bg_scene.layers.insert("master".into(), vec![]);
        let png_empty = renderer
            .render_offscreen_png(960, 540, Some(&empty_bg_scene), None, &[])
            .expect("render empty stage with fallback stage_border");
        let img_empty = image::load_from_memory(&png_empty).unwrap().to_rgba8();
        let fallback_border_px = img_empty.get_pixel(150, 46).0;
        assert!(
            fallback_border_px[0] > 240 && fallback_border_px[1] > 240 && fallback_border_px[2] > 240,
            "无舞台背景时，stage_border 应作为底框兜底显示纯白，实际={fallback_border_px:?}"
        );
        // 4) 破框立绘头顶（舞台框上方 virtual 960, 40 -> phys 480, 20）：必须为纯红，不被舞台裁剪
        let char_above = img.get_pixel(480, 20).0;
        assert!(
            char_above[0] > 220 && char_above[1] < 50 && char_above[2] < 60,
            "破框立绘头顶 (舞台上沿上方) 应完整绘制不被裁切，实际={char_above:?}"
        );
        // 5) 破框立绘覆盖舞台白边交界处 (virtual 960, 92 -> phys 480, 46)：纯红盖住白边（Z-Order 正确）
        let char_over_border = img.get_pixel(480, 46).0;
        assert!(
            char_over_border[0] > 220 && char_over_border[1] < 50,
            "破框立绘应位于舞台白边之上，实际={char_over_border:?}"
        );
        // 6) 破框立绘下身（舞台框下方 virtual 960, 820 -> phys 480, 410）：必须为纯红，不被舞台底边切平
        let char_below = img.get_pixel(480, 410).0;
        assert!(
            char_below[0] > 220 && char_below[1] < 50 && char_below[2] < 60,
            "破框立绘下身 (舞台下沿下方) 应完整延伸不被切平，实际={char_below:?}"
        );

        // 7) 激活全屏 CG（is_scene_bg=true, is_cg=true）：即使 stage_viewport 开启，CG 也必须铺满全画布覆盖外围区域
        let cg_obj = SceneObject {
            tag: "cg_test".into(),
            alias: None,
            attributes: vec![],
            layers: vec![ResolvedLayer {
                source: LayerSource::Image("fullscreen_cg.png".into()),
                blend: BlendMode::Normal,
                zoom: 1.0,
                fit_to_viewport: true,
                crop: None,
                matrixcolor: MatrixColor::default(),
            }],
            transform: TransformState::scene_default(),
            base_transform: None,
            atl: None,
            zorder: 20,
            is_scene_bg: true,
            parallax_depth: 0.0,
            previous_layers: None,
            local_dissolve_elapsed: 0.0,
            local_dissolve_duration: 0.0,
            hiding: false,
            auto_position: false,
            is_cg: true,
            sks_resource_id: None,
            sks_pose: None,
            sks_expression: None,
            sks_pose_id: None,
            pose_tween: None,
            opacity_tween: None,
            auto_lighting_mc: MatrixColor::default(),
        };
        scene.layers.insert("master".into(), vec![bg_obj, cg_obj]);
        let png_cg = renderer
            .render_offscreen_png(960, 540, Some(&scene), None, &[])
            .expect("render fullscreen CG over stage");
        let img_cg = image::load_from_memory(&png_cg).unwrap().to_rgba8();
        let cg_outer = img_cg.get_pixel(10, 150).0;
        assert!(
            cg_outer[2] > 220 && cg_outer[0] < 50,
            "is_cg=true 全屏 CG 应覆盖完整游戏画布（含舞台外围），实际={cg_outer:?}"
        );
    }

    #[test]
    fn crt_overlay_srgb_rt_consistency_and_static_raster_strength_offscreen() {
        struct CrtMetrics {
            base_gray: u8,
            overlay_lit: u8,
            midtone_swing: i32,
            black_after_stat: [u8; 3],
            highlight_after_dark_dyn: [u8; 3],
        }

        let render_with_format = |fmt: wgpu::TextureFormat| -> Option<CrtMetrics> {
            let mut renderer = SakiRenderer::new(GraphicsBackendChoice::Auto, fmt).ok()?;
            renderer.set_nearest_sampling(true);

            // 1) Packed-Alpha-Right 动态扫描线：左半纯白，右半下区 alpha=1
            let mut crt_dyn = vec![0u8; 128 * 64 * 4];
            for y in 0..64usize {
                for x in 0..128usize {
                    let i = (y * 128 + x) * 4;
                    if x < 64 {
                        crt_dyn[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
                    } else if y < 32 {
                        crt_dyn[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
                    } else {
                        crt_dyn[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
                    }
                }
            }
            renderer.upload_crt_video_frame(&VideoFrameData::Rgba8 {
                width: 128,
                height: 64,
                rgba: crt_dyn,
            });
            renderer.set_crt_overlay(CrtOverlayParams {
                enabled: true,
                dynamic_opacity: 0.5,
                static_opacity: 0.0,
                static_texture: None,
            });
            // 注意：在 Rgba8UnormSrgb 上，中灰 sRGB=128 对应线性输入约 0.21586；在 Rgba8Unorm 上直接为 0.502
            let gray_val = if fmt.is_srgb() { 0.21586 } else { 128.0 / 255.0 };
            let gray_cmds = vec![UiDrawCommand::Quad {
                rect: [0.0, 0.0, 1280.0, 720.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [gray_val, gray_val, gray_val, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            }];
            let png_dyn = renderer
                .render_offscreen_png(320, 180, None, None, &gray_cmds)
                .ok()?;
            let img_dyn = image::load_from_memory(&png_dyn).ok()?.to_rgba8();
            let base_gray = img_dyn.get_pixel(160, 30).0[0];
            let overlay_lit = img_dyn.get_pixel(160, 150).0[0];

            // 2) 高光亮粉紫 / 纯白底在暗色动态扫描线（src=40 @ 0.5）下应走标准 W3C Overlay，绝不被 Hard Light 压暗到灰白
            let mut dark_dyn = vec![0u8; 64 * 32 * 4];
            for y in 0..32usize {
                for x in 0..64usize {
                    let i = (y * 64 + x) * 4;
                    if x < 32 {
                        dark_dyn[i..i + 4].copy_from_slice(&[40, 40, 40, 255]);
                    } else {
                        dark_dyn[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
                    }
                }
            }
            renderer.upload_crt_video_frame(&VideoFrameData::Rgba8 {
                width: 64,
                height: 32,
                rgba: dark_dyn,
            });
            renderer.set_crt_overlay(CrtOverlayParams {
                enabled: true,
                dynamic_opacity: 0.5,
                static_opacity: 0.0,
                static_texture: None,
            });
            let hi_g = if fmt.is_srgb() { 0.7874 } else { 0.9 };
            let highlight_cmds = vec![UiDrawCommand::Quad {
                rect: [0.0, 0.0, 1280.0, 720.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, hi_g, 1.0, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            }];
            let png_hi = renderer
                .render_offscreen_png(320, 180, None, None, &highlight_cmds)
                .ok()?;
            let img_hi = image::load_from_memory(&png_hi).ok()?.to_rgba8();
            let hi_px = img_hi.get_pixel(160, 90).0;

            // 3) 静态垂直光栅（模拟静态扫描线贴图：奇偶列 70 与 255 交替）走标准 W3C Overlay：
            //    a) 在中灰底上清晰保留光栅对比度；b) 在纯黑底上绝不抬灰
            let stat_key = TextureKey::Named("test_crt1_stripes".into());
            let mut stat_rgba = vec![0u8; 320 * 180 * 4];
            for y in 0..180usize {
                for x in 0..320usize {
                    let i = (y * 320 + x) * 4;
                    let v = if x % 2 == 0 { 70u8 } else { 255u8 };
                    stat_rgba[i..i + 4].copy_from_slice(&[v, v, v, 255]);
                }
            }
            renderer.upload_named_rgba(stat_key.clone(), 320, 180, &stat_rgba);
            renderer.clear_crt_video_frame();
            renderer.set_crt_overlay(CrtOverlayParams {
                enabled: true,
                dynamic_opacity: 0.0,
                static_opacity: 0.075,
                static_texture: Some(stat_key),
            });
            let stat_cmds = vec![
                // 上半纯黑，验证 crt1 Overlay 不抬灰
                UiDrawCommand::Quad {
                    rect: [0.0, 0.0, 1280.0, 360.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [0.0, 0.0, 0.0, 1.0],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                },
                // 下半亮粉紫 (R=1.0, G=0.5 中灰, B=1.0)，验证中灰通道光栅对比度
                UiDrawCommand::Quad {
                    rect: [0.0, 360.0, 1280.0, 360.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [1.0, gray_val, 1.0, 1.0],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                },
            ];
            let png_stat = renderer
                .render_offscreen_png(320, 180, None, None, &stat_cmds)
                .ok()?;
            let img_stat = image::load_from_memory(&png_stat).ok()?.to_rgba8();
            let blk = img_stat.get_pixel(101, 30).0;
            let g_even = img_stat.get_pixel(100, 140).0[1] as i32;
            let g_odd = img_stat.get_pixel(101, 140).0[1] as i32;

            Some(CrtMetrics {
                base_gray,
                overlay_lit,
                midtone_swing: (g_odd - g_even).abs(),
                black_after_stat: [blk[0], blk[1], blk[2]],
                highlight_after_dark_dyn: [hi_px[0], hi_px[1], hi_px[2]],
            })
        };

        let Some(lin) = render_with_format(wgpu::TextureFormat::Rgba8Unorm) else {
            return;
        };
        let Some(srgb) = render_with_format(wgpu::TextureFormat::Rgba8UnormSrgb) else {
            return;
        };

        assert!(
            (184..=198).contains(&lin.overlay_lit),
            "Rgba8Unorm CRT Overlay@0.5 应提亮至 ~191，实际={} (base={})",
            lin.overlay_lit,
            lin.base_gray
        );
        assert!(
            (184..=198).contains(&srgb.overlay_lit)
                && (lin.overlay_lit as i32 - srgb.overlay_lit as i32).abs() <= 4,
            "Rgba8UnormSrgb 下 CRT Overlay 必须在 sRGB 空间执行混合以防止对比度缩水：unorm={}, srgb={} (srgb_base={})",
            lin.overlay_lit,
            srgb.overlay_lit,
            srgb.base_gray
        );
        // 静态扫描线采用标准 W3C Overlay：纯黑 (0,0,0) 绝不被抬灰
        assert_eq!(
            lin.black_after_stat,
            [0, 0, 0],
            "纯黑在静态扫描线 Overlay 下不应被抬灰，unorm={:?}",
            lin.black_after_stat
        );
        assert_eq!(
            srgb.black_after_stat,
            [0, 0, 0],
            "纯黑在 sRGB RT 静态扫描线 Overlay 下不应被抬灰，srgb={:?}",
            srgb.black_after_stat
        );
        // 动态扫描线采用标准 W3C Overlay：高光纯白通道 (1.0) 保持 255、亮色通道 (0.9) 不被压暗到灰白
        assert!(
            lin.highlight_after_dark_dyn[0] >= 253
                && lin.highlight_after_dark_dyn[2] >= 253
                && lin.highlight_after_dark_dyn[1] >= 215,
            "高光亮粉紫在暗色动态扫描线 Overlay 下不应被压暗到灰白，unorm={:?}",
            lin.highlight_after_dark_dyn
        );
        assert!(
            srgb.highlight_after_dark_dyn[0] >= 253
                && srgb.highlight_after_dark_dyn[2] >= 253
                && srgb.highlight_after_dark_dyn[1] >= 215,
            "高光亮粉紫在 sRGB RT 暗色动态扫描线 Overlay 下不应被压暗到灰白，srgb={:?}",
            srgb.highlight_after_dark_dyn
        );
        // 中灰区光栅纹理对比度清晰保留（~14 级）
        assert!(
            lin.midtone_swing >= 10 && srgb.midtone_swing >= 10,
            "静态垂直光栅在中灰区 @0.075 应保留 ~14 级光栅对比度，unorm_swing={}, srgb_swing={}",
            lin.midtone_swing,
            srgb.midtone_swing
        );
    }

    #[test]
    fn nv12_color_metadata_and_fullscreen_cover_zero_stretch_offscreen() {
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        renderer.set_nearest_sampling(true);

        // 1) 验证 NV12 色彩元数据（BT.1886 vs sRGB 传递函数、limited vs full range）
        let w = 160u32;
        let h = 90u32;
        let mid_y = vec![126u8; (w * h) as usize];
        let neutral_uv = [128u8, 128u8].repeat(((w / 2) * (h / 2)) as usize);

        renderer.upload_video_frame(&VideoFrameData::Nv12 {
            width: w,
            height: h,
            luma: mid_y.clone(),
            chroma: neutral_uv.clone(),
            color_info: VideoColorInfo {
                full_range: false,
                matrix: VideoColorMatrix::Bt709,
                transfer: VideoColorTransfer::Srgb,
            },
        });
        let png_srgb = renderer
            .render_offscreen_png_with_video(160, 90, None, None, true, &[])
            .expect("render nv12 srgb");
        let srgb_val = image::load_from_memory(&png_srgb)
            .unwrap()
            .to_rgba8()
            .get_pixel(80, 45)
            .0[0];

        renderer.upload_video_frame(&VideoFrameData::Nv12 {
            width: w,
            height: h,
            luma: mid_y.clone(),
            chroma: neutral_uv.clone(),
            color_info: VideoColorInfo {
                full_range: false,
                matrix: VideoColorMatrix::Bt709,
                transfer: VideoColorTransfer::Bt1886,
            },
        });
        let png_bt1886 = renderer
            .render_offscreen_png_with_video(160, 90, None, None, true, &[])
            .expect("render nv12 bt1886");
        let bt1886_val = image::load_from_memory(&png_bt1886)
            .unwrap()
            .to_rgba8()
            .get_pixel(80, 45)
            .0[0];

        // Y=126 limited -> ~0.5023 -> sRGB 约 128；经 BT.1886 (pow 2.4 -> pow 1/2.2) 约 120
        assert!(
            (125..=131).contains(&srgb_val),
            "NV12 sRGB limited Y=126 应约为 128，实际={srgb_val}"
        );
        assert!(
            (116..=123).contains(&bt1886_val) && bt1886_val + 4 < srgb_val,
            "NV12 BT.1886 应精确映射至 ~120（低于 sRGB），bt1886={bt1886_val}, srgb={srgb_val}"
        );

        // Full-range Y=16 应为深灰 (~16)，Limited-range Y=16 应为纯黑 (0)
        let dark_y = vec![16u8; (w * h) as usize];
        renderer.upload_video_frame(&VideoFrameData::Nv12 {
            width: w,
            height: h,
            luma: dark_y.clone(),
            chroma: neutral_uv.clone(),
            color_info: VideoColorInfo {
                full_range: false,
                matrix: VideoColorMatrix::Bt709,
                transfer: VideoColorTransfer::Srgb,
            },
        });
        let limited_blk = image::load_from_memory(
            &renderer
                .render_offscreen_png_with_video(160, 90, None, None, true, &[])
                .unwrap(),
        )
        .unwrap()
        .to_rgba8()
        .get_pixel(80, 45)
        .0[0];
        renderer.upload_video_frame(&VideoFrameData::Nv12 {
            width: w,
            height: h,
            luma: dark_y,
            chroma: neutral_uv,
            color_info: VideoColorInfo {
                full_range: true,
                matrix: VideoColorMatrix::Bt709,
                transfer: VideoColorTransfer::Srgb,
            },
        });
        let full_blk = image::load_from_memory(
            &renderer
                .render_offscreen_png_with_video(160, 90, None, None, true, &[])
                .unwrap(),
        )
        .unwrap()
        .to_rgba8()
        .get_pixel(80, 45)
        .0[0];
        assert_eq!(limited_blk, 0, "Limited-range Y=16 应映射为 0");
        assert!(
            (14..=18).contains(&full_blk),
            "Full-range Y=16 应保持约 16，实际={full_blk}"
        );

        // 2) 全屏剧情视频零拉伸 Cover 验证：
        // 16:9 视频 (320x180) 渲染到 16:10 画布 (320x200) 时：
        // 水平应居中裁切左右各 5%（x < 16 与 x >= 304 不可见），
        // 中心 80x80 正方形在 16:10 输出中应保持严格 1:1 宽高比（约 89x89 物理像素，零拉伸）
        let vw = 320u32;
        let vh = 180u32;
        let mut luma = vec![16u8; (vw * vh) as usize];
        let chroma = [128u8, 128u8].repeat(((vw / 2) * (vh / 2)) as usize);
        for y in 0..vh {
            for x in 0..vw {
                let idx = (y * vw + x) as usize;
                // 中心 80x80 亮白正方形 (x in 120..200, y in 50..130)
                if (120..200).contains(&x) && (50..130).contains(&y) {
                    luma[idx] = 235;
                } else if x < 12 || x >= vw - 12 {
                    // 左右边缘 3.75% 标记条：在 16:10 Cover (裁左右各 5%) 下应被裁出屏外
                    luma[idx] = 235;
                }
            }
        }
        renderer.upload_video_frame(&VideoFrameData::Nv12 {
            width: vw,
            height: vh,
            luma,
            chroma,
            color_info: VideoColorInfo::default(),
        });
        let png_16_10 = renderer
            .render_offscreen_png_with_video(320, 200, None, None, true, &[])
            .expect("render fullscreen video on 16:10");
        let img = image::load_from_memory(&png_16_10).unwrap().to_rgba8();

        // 左右边缘标记条应被等比 Cover 裁切掉
        assert!(
            img.get_pixel(0, 100).0[0] < 30 && img.get_pixel(319, 100).0[0] < 30,
            "16:9 视频在 16:10 屏下应执行居中 Cover 裁切左右边缘，实际左右边像素=({},{})",
            img.get_pixel(0, 100).0[0],
            img.get_pixel(319, 100).0[0]
        );
        // 测量中心白色正方形在输出画面中的实际宽和高，验证 1:1 零拉伸（理论 80 * 200/180 ≈ 88.9 px）
        let white_w = (0..320u32)
            .filter(|&x| img.get_pixel(x, 100).0[0] > 200)
            .count() as i32;
        let white_h = (0..200u32)
            .filter(|&y| img.get_pixel(160, y).0[0] > 200)
            .count() as i32;
        assert!(
            (white_w - white_h).abs() <= 2 && (85..=93).contains(&white_w),
            "16:9 全屏视频在 16:10 屏下中心正方形必须保持 1:1 零拉伸（约 89x89），实际={white_w}x{white_h}"
        );
    }

    #[test]
    fn auto_lighting_mc_tints_character_without_tinting_background_offscreen() {
        use saki_scene::{PosCoord, TransformState};
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        renderer.set_nearest_sampling(true);

        let bg_rgba = [200u8, 200, 200, 255].repeat(64 * 36);
        let ch_rgba = [255u8, 255, 255, 255].repeat(64 * 64);
        renderer.upload_named_rgba(TextureKey::Asset("al_bg.png".into()), 64, 36, &bg_rgba);
        renderer.upload_named_rgba(TextureKey::Asset("al_ch.png".into()), 64, 64, &ch_rgba);

        let mut scene = SceneState::default();
        scene.layers.insert(
            "master".into(),
            vec![
                SceneObject {
                    tag: "bg".into(),
                    alias: None,
                    attributes: vec![],
                    layers: vec![ResolvedLayer {
                        source: LayerSource::Image("al_bg.png".into()),
                        blend: BlendMode::Normal,
                        zoom: 1.0,
                        fit_to_viewport: true,
                        crop: None,
                        matrixcolor: MatrixColor::default(),
                    }],
                    transform: TransformState::scene_default(),
                    base_transform: None,
                    atl: None,
                    zorder: 0,
                    is_scene_bg: true,
                    parallax_depth: 0.0,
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
                },
                SceneObject {
                    tag: "ch".into(),
                    alias: None,
                    attributes: vec![],
                    layers: vec![ResolvedLayer {
                        source: LayerSource::Image("al_ch.png".into()),
                        blend: BlendMode::Normal,
                        zoom: 1.0,
                        fit_to_viewport: false,
                        crop: None,
                        matrixcolor: MatrixColor::default(),
                    }],
                    transform: TransformState {
                        xpos: PosCoord::Pixels(640.0),
                        ypos: PosCoord::Pixels(360.0),
                        xanchor: PosCoord::Fraction(0.5),
                        yanchor: PosCoord::Fraction(0.5),
                        ..TransformState::default()
                    },
                    base_transform: None,
                    atl: None,
                    zorder: 1,
                    is_scene_bg: false,
                    parallax_depth: 0.0,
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
                    // 夜航船黄昏精确正片叠底色 #F9DCD2
                    auto_lighting_mc: MatrixColor {
                        brightness: 0.0,
                        contrast: 1.0,
                        saturation: 1.0,
                        tint: [249.0 / 255.0, 220.0 / 255.0, 210.0 / 255.0, 1.0],
                    },
                },
            ],
        );

        let png = renderer
            .render_offscreen_png(320, 180, Some(&scene), None, &[])
            .expect("render auto_lighting_mc offscreen");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        let bg_px = img.get_pixel(20, 90).0;
        let ch_px = img.get_pixel(160, 90).0;
        assert!(
            (196..=204).contains(&bg_px[0]) && (196..=204).contains(&bg_px[1]) && (196..=204).contains(&bg_px[2]),
            "背景不应受角色自动滤镜染色，实际={bg_px:?}"
        );
        assert!(
            (245..=253).contains(&ch_px[0]) && (216..=224).contains(&ch_px[1]) && (206..=214).contains(&ch_px[2]),
            "纯白角色立绘经黄昏 #F9DCD2 正片叠底后应为 (249,220,210)，实际={ch_px:?}"
        );
    }

    #[test]
    fn icon_glow_uses_src_atop_silhouette_and_gaussian_blur_offscreen() {
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        renderer.set_virtual_canvas_size(128.0, 128.0);
        renderer.set_viewport_fit(ViewportFit::Stretch);
        renderer.set_clear_color([0.0, 0.0, 0.0, 1.0]);

        // 深蓝紫色实心图标 (92, 24, 250, 255)，模拟顶栏控制图标素材
        let icon_key = TextureKey::Asset("__test_dark_blue_icon".into());
        let mut icon_rgba = vec![0u8; 32 * 32 * 4];
        for px in icon_rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&[92, 24, 250, 255]);
        }
        renderer.upload_named_rgba(icon_key.clone(), 32, 32, &icon_rgba);

        // 对其应用纯色剪影 #D06AFF (208, 106, 255) + sigma=3.0 的真高斯外发光
        let ui_cmds = vec![UiDrawCommand::IconGlow {
            rect: [48.0, 48.0, 32.0, 32.0],
            color: [208.0 / 255.0, 106.0 / 255.0, 255.0 / 255.0, 1.0],
            sigma: 3.0,
            texture: icon_key,
        }];
        let png = renderer
            .render_offscreen_png(128, 128, None, None, &ui_cmds)
            .expect("render icon_glow offscreen");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();

        // 1) 图标中心 (64, 64) 必须呈纯亮粉紫 #D06AFF (208, 106, 255)，绝非乘法污染后的暗蓝 (75, 10, 250)
        let center = img.get_pixel(64, 64).0;
        assert!(
            (200..=216).contains(&center[0])
                && (98..=114).contains(&center[1])
                && (247..=255).contains(&center[2]),
            "IconGlow 必须执行 srcATop 纯色剪影 (208,106,255)，而非乘法压暗，实际={center:?}"
        );

        // 2) 图标外侧 2px 处 (46, 64) 必须有柔和向外扩散的粉紫光晕（未在 rect 边界硬裁切）
        let halo = img.get_pixel(46, 64).0;
        assert!(
            halo[0] > 25 && halo[1] > 12 && halo[2] > 35 && halo[0] < center[0],
            "IconGlow 应在图标外侧平滑高斯外扩且强度衰减，实际 halo={halo:?}, center={center:?}"
        );

        // 3) 远离图标的角落 (4, 4) 保持纯黑
        let far = img.get_pixel(4, 4).0;
        assert_eq!(far, [0, 0, 0, 255], "远离图标处不应被污染，实际={far:?}");
    }

    #[test]
    fn dynamic_uniform_ring_alignment_growth_reset_and_steady_state_zero_alloc() {
        // 1) 对齐辅助函数边界校验
        assert_eq!(align_up_u64(0, 256), 0);
        assert_eq!(align_up_u64(1, 256), 256);
        assert_eq!(align_up_u64(16, 256), 256);
        assert_eq!(align_up_u64(112, 256), 256);
        assert_eq!(align_up_u64(256, 256), 256);
        assert_eq!(align_up_u64(257, 256), 512);
        assert_eq!(align_up_u64(513, 512), 1024);

        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };

        // 2) DynamicUniformRing 对齐步进、自动倍增扩容与 reset 零分配复用
        let mut ring = DynamicUniformRing::new(&renderer.device, 16, "test_ring");
        let align = ring.alignment;
        assert!(align >= 256 && align.is_power_of_two());
        let init_cap = ring.capacity_bytes;
        let init_gen = ring.generation;
        assert_eq!(ring.buffer_alloc_count, 1);

        let sample_u = ScreenUniform {
            transform: [1.0, 1.0, 0.0, 0.0],
        };
        for i in 0..16u64 {
            let (off, g) = ring.push(&renderer.device, &renderer.queue, &sample_u);
            assert_eq!(off as u64, i * align);
            assert_eq!(off as u64 % align, 0);
            assert_eq!(g, init_gen);
        }
        assert_eq!(ring.buffer_alloc_count, 1);

        // 第 17 次写入超容量：触发倍增扩容并递增 generation
        let (off_grow, gen_grow) = ring.push(&renderer.device, &renderer.queue, &sample_u);
        assert_eq!(off_grow, 0);
        assert_eq!(gen_grow, init_gen + 1);
        assert_eq!(ring.capacity_bytes, init_cap * 2);
        assert_eq!(ring.buffer_alloc_count, 2);

        // reset() 后再次写入 24 次不再触发扩容
        ring.reset();
        for i in 0..24u64 {
            let (off, g) = ring.push(&renderer.device, &renderer.queue, &sample_u);
            assert_eq!(off as u64, i * align);
            assert_eq!(g, gen_grow);
        }
        assert_eq!(ring.buffer_alloc_count, 2);

        // 3) 端到端完整 5-Pass（Scene + UI + CRT 扫描线 + 独立顶栏）稳态帧零 Buffer / BindGroup 分配
        let bg_key = TextureKey::Asset("__steady_bg.png".into());
        renderer.upload_named_rgba(bg_key.clone(), 16, 16, &vec![180u8; 16 * 16 * 4]);
        let crt_key = TextureKey::Asset("__steady_crt.png".into());
        renderer.upload_named_rgba(crt_key.clone(), 16, 16, &vec![128u8; 16 * 16 * 4]);

        renderer.set_content_top_inset_px(24.0);
        renderer.set_crt_overlay(CrtOverlayParams {
            enabled: true,
            dynamic_opacity: 0.0,
            static_texture: Some(crt_key),
            static_opacity: 0.4,
        });
        renderer.set_top_bar_commands(
            vec![UiDrawCommand::Quad {
                rect: [0.0, 0.0, 1280.0, 24.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.1, 0.1, 0.2, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            }],
            [1280.0, 24.0],
        );

        let mut scene = SceneState::default();
        scene.layers.insert(
            "master".to_string(),
            vec![SceneObject {
                tag: "bg".to_string(),
                alias: None,
                attributes: vec![],
                layers: vec![ResolvedLayer {
                    source: LayerSource::Image("__steady_bg.png".to_string()),
                    blend: BlendMode::Normal,
                    zoom: 1.0,
                    fit_to_viewport: true,
                    crop: None,
                    matrixcolor: MatrixColor::default(),
                }],
                transform: saki_scene::TransformState::scene_default(),
                base_transform: None,
                atl: None,
                zorder: 0,
                is_scene_bg: true,
                parallax_depth: 0.0,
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
            }],
        );
        let ui_cmds = vec![
            UiDrawCommand::Quad {
                rect: [40.0, 40.0, 200.0, 80.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 8.0,
                texture: Some(bg_key),
            },
            UiDrawCommand::Quad {
                rect: [80.0, 160.0, 120.0, 40.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.2, 0.4, 0.8, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 4.0,
                texture: None,
            },
        ];

        let target_rt = create_rt(
            &renderer.device,
            320,
            180,
            renderer.surface_format,
            "steady_target",
        );
        // 第 1 帧预热创建各类缓存 BindGroup
        renderer.render_frame(&target_rt.view, (320, 180), Some(&scene), None, false, &ui_cmds);
        let buf_after_f1 = renderer.gpu_cache.borrow().total_buffer_alloc_count();
        let bg_after_f1 = renderer.gpu_cache.borrow().total_bind_group_alloc_count();

        // 第 2 帧与第 3 帧稳态渲染：Buffer 与 BindGroup 分配增量严格为 0
        renderer.render_frame(&target_rt.view, (320, 180), Some(&scene), None, false, &ui_cmds);
        renderer.render_frame(&target_rt.view, (320, 180), Some(&scene), None, false, &ui_cmds);
        assert_eq!(
            renderer.gpu_cache.borrow().total_buffer_alloc_count(),
            buf_after_f1,
            "稳态渲染帧不应新建任何 GPU Buffer"
        );
        assert_eq!(
            renderer.gpu_cache.borrow().total_bind_group_alloc_count(),
            bg_after_f1,
            "稳态渲染帧（含 Scene + UI + CRT + 顶栏）不应新建任何 GPU BindGroup"
        );
    }

    #[test]
    fn texture_budget_defaults_and_lru_eviction_cleans_gpu_cache() {
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        assert_eq!(renderer.texture_budget_bytes, 48 * 1024 * 1024);

        // 设为 32MB，并注入多张 1024x1024（单张含 mipmap 约 5.5MB）静态纹理触发 LRU 淘汰
        renderer.set_texture_budget_bytes(32 * 1024 * 1024);
        assert_eq!(renderer.texture_budget_bytes, 32 * 1024 * 1024);

        let target_rt = create_rt(
            &renderer.device,
            64,
            64,
            renderer.surface_format,
            "evict_target",
        );
        let big_rgba = vec![255u8; 1024 * 1024 * 4];
        let mut old_keys = Vec::new();
        for i in 0..8usize {
            let k = TextureKey::Asset(format!("__evict_tex_{i}.png"));
            renderer.upload_named_rgba(k.clone(), 1024, 1024, &big_rgba);
            // 先渲染一帧让该纹理写入 FrameGpuCache.quad_inst_bgs
            let cmd = vec![UiDrawCommand::Quad {
                rect: [0.0, 0.0, 64.0, 64.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0; 4],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: Some(k.clone()),
            }];
            renderer.render_frame(&target_rt.view, (64, 64), None, None, false, &cmd);
            old_keys.push((k, renderer.textures.get(&TextureKey::Asset(format!("__evict_tex_{i}.png"))).map(|t| t.id)));
        }

        // 推进几帧空白帧使早期纹理全部超过 safe_cutoff 并被淘汰到 32MB 预算以内
        for _ in 0..4 {
            renderer.render_frame(&target_rt.view, (64, 64), None, None, false, &[]);
        }
        let resident_bytes = renderer.cached_texture_bytes();
        assert!(
            resident_bytes <= 32 * 1024 * 1024,
            "LRU 淘汰后驻留显存应 <= 32MB，实际={resident_bytes}"
        );
        assert!(
            !renderer.has_texture(&old_keys[0].0),
            "最旧纹理应已被 LRU 淘汰"
        );
        if let Some(evicted_id) = old_keys[0].1 {
            let cache = renderer.gpu_cache.borrow();
            assert!(
                !cache
                    .quad_inst_bgs
                    .keys()
                    .any(|&(p, s, _)| p == evicted_id || s == evicted_id),
                "淘汰纹理时必须同步清理关联 BindGroup，避免显存被缓存吊住"
            );
        }
    }

    #[test]
    fn streaming_gif_memory_footprint_and_async_worker_frame_advance() {
        use image::codecs::gif::GifEncoder;
        use image::{Delay, Frame, Rgba, RgbaImage};

        // 构造 24 帧 128x128 动图 GIF（若全帧展开仅 GPU 纹理就需 24 * 64KB = 1.5MB）
        let mut gif_bytes = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut gif_bytes);
            enc.set_repeat(image::codecs::gif::Repeat::Infinite).unwrap();
            let mut frames = Vec::new();
            for i in 0..24u8 {
                let img = RgbaImage::from_pixel(
                    128,
                    128,
                    Rgba([i.wrapping_mul(10), 255u8.saturating_sub(i * 10), 120, 255]),
                );
                frames.push(Frame::from_parts(
                    img,
                    0,
                    0,
                    Delay::from_numer_denom_ms(60, 1),
                ));
            }
            enc.encode_frames(frames).unwrap();
        }

        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        let key = TextureKey::Asset("__stream_24f.gif".into());
        assert!(renderer.ensure_png_bytes_texture(key.clone(), &gif_bytes));

        let full_expanded_bytes = 24u64 * 128 * 128 * 4;
        let (tex_id_before, accounted_bytes, frame_count) = {
            let anim = renderer.animated_textures.get(&key).unwrap();
            (anim.gpu_tex.id, anim.bytes, anim.frame_count())
        };
        assert_eq!(frame_count, 24);
        assert!(
            accounted_bytes < full_expanded_bytes / 4,
            "流式单纹理记账内存({accounted_bytes})应远小于全帧展开({full_expanded_bytes})"
        );

        // 等待后台 AnimStreamPool 预解第 1 帧完成，然后通过 advance_animated_textures 非阻塞切帧
        let deadline = Instant::now() + Duration::from_secs(5);
        let overrides = HashMap::new();
        while Instant::now() < deadline {
            renderer.touch_texture(&key);
            renderer.advance_animated_textures(75, &overrides);
            if renderer
                .animated_textures
                .get(&key)
                .is_some_and(|a| a.displayed_frame_idx == 1)
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let anim = renderer.animated_textures.get(&key).unwrap();
        assert_eq!(
            anim.displayed_frame_idx, 1,
            "后台流式解码池应在非阻塞推进下将动图切至第 1 帧"
        );
        assert_eq!(
            anim.gpu_tex.id, tex_id_before,
            "切帧仅复写同一张 GPU 纹理，ID 必须保持恒定以维持缓存 BindGroup 稳定"
        );
    }

    #[test]
    fn transition_scope_classification_rules() {
        use saki_scene::TransitionKind;

        assert_eq!(
            classify_transition_scope(None, true, false, true, true),
            TransitionScope::None
        );

        // 常规 PiP 背景互切 Dissolve（不含 CG）：仅作用于舞台背景
        let diss = TransitionKind::Dissolve { duration: 0.8 };
        assert_eq!(
            classify_transition_scope(Some(&diss), true, false, true, true),
            TransitionScope::StageBackgroundOnly
        );

        // 含 CG 的 Dissolve（无论 stage_viewport 是否开启）与非 PiP 的 Dissolve：全内容区平滑溶解
        assert_eq!(
            classify_transition_scope(Some(&diss), true, true, true, false),
            TransitionScope::FullContentDissolve
        );
        assert_eq!(
            classify_transition_scope(Some(&diss), false, true, false, false),
            TransitionScope::FullContentDissolve
        );
        assert_eq!(
            classify_transition_scope(Some(&diss), false, false, false, false),
            TransitionScope::FullContentDissolve
        );
        assert_eq!(
            classify_transition_scope(Some(&diss), true, false, false, true),
            TransitionScope::FullContentDissolve
        );

        // Pixel：无论是否 PiP 或含 CG，统一全内容区像素化合成（含 Pass 3 UI）
        let pixel = TransitionKind::Pixel { duration: 0.6 };
        assert_eq!(
            classify_transition_scope(Some(&pixel), true, false, true, true),
            TransitionScope::FullContentComposite
        );
        assert_eq!(
            classify_transition_scope(Some(&pixel), false, true, false, true),
            TransitionScope::FullContentComposite
        );

        // 其余全部切场景转场（Fade / Flash / Blink / Wipe / Squint / BodyJolt）：统一全内容区遮罩（含 Pass 3 UI）
        for kind in [
            TransitionKind::Fade {
                out_time: 0.3,
                hold_time: 0.1,
                in_time: 0.3,
                color: [0.0, 0.0, 0.0, 1.0],
            },
            TransitionKind::Flash {
                duration: 0.4,
                color: [1.0, 1.0, 1.0, 1.0],
            },
            TransitionKind::Blink { duration: 0.8 },
            TransitionKind::Wipe { duration: 0.8 },
            TransitionKind::Squint {
                duration: 0.6,
                close_ratio: 0.7,
                blur_px: 12.0,
            },
            TransitionKind::BodyJolt { duration: 0.5 },
        ] {
            assert_eq!(
                classify_transition_scope(Some(&kind), true, false, true, true),
                TransitionScope::FullContentOverlay,
                "转场 {kind:?} 在 PiP 模式下也必须走 FullContentOverlay"
            );
            assert_eq!(
                classify_transition_scope(Some(&kind), false, false, false, false),
                TransitionScope::FullContentOverlay
            );
        }
    }

    #[test]
    fn transition_pipeline_stage_dissolve_vs_cg_dissolve_and_full_content_fade_pixel_offscreen() {
        use saki_scene::{ActiveTransition, TransformState, TransitionKind};
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        renderer.set_nearest_sampling(true);
        renderer.set_virtual_canvas_size(1920.0, 1080.0);
        let stage_vp = [75.96, 88.94, 1768.08, 624.03];
        renderer.set_stage_viewport(Some(stage_vp));
        renderer.set_clear_color([18.0 / 255.0, 0.0, 64.0 / 255.0, 1.0]);

        // 独立无边框顶栏（高度 30px，绘纯蓝，用于验证任何全内容区转场绝不遮盖 Pass 5 顶栏）
        renderer.set_content_top_inset_px(30.0);
        renderer.set_top_bar_commands(
            vec![UiDrawCommand::Quad {
                rect: [0.0, 0.0, 1920.0, 30.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.05, 0.25, 0.95, 1.0],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            }],
            [1920.0, 30.0],
        );

        // 外围底图（粉紫 220, 125, 240）、旧舞台图（纯红）、新舞台图（纯蓝）、全屏 CG（纯黄）
        let backdrop_key = TextureKey::Named("tr_backdrop".into());
        renderer.upload_named_rgba(
            backdrop_key.clone(),
            32,
            18,
            &[220u8, 125, 240, 255].repeat(32 * 18),
        );
        renderer.set_stage_backdrop_texture(Some(backdrop_key));
        renderer.set_stage_border(Some([1.0, 1.0, 1.0, 1.0]), 6.0);

        renderer.upload_named_rgba(
            TextureKey::Asset("tr_bg_red.png".into()),
            64,
            24,
            &[240u8, 20, 20, 255].repeat(64 * 24),
        );
        renderer.upload_named_rgba(
            TextureKey::Asset("tr_bg_blue.png".into()),
            64,
            24,
            &[20u8, 40, 240, 255].repeat(64 * 24),
        );
        renderer.upload_named_rgba(
            TextureKey::Asset("tr_cg_yellow.png".into()),
            64,
            36,
            &[240u8, 230, 20, 255].repeat(64 * 36),
        );

        let make_img_obj = |tag: &str, path: &str, is_cg: bool| SceneObject {
            tag: tag.into(),
            alias: None,
            attributes: vec![],
            layers: vec![ResolvedLayer {
                source: LayerSource::Image(path.into()),
                blend: BlendMode::Normal,
                zoom: 1.0,
                fit_to_viewport: true,
                crop: None,
                matrixcolor: MatrixColor::default(),
            }],
            transform: TransformState::scene_default(),
            base_transform: None,
            atl: None,
            zorder: if is_cg { 20 } else { 0 },
            is_scene_bg: true,
            parallax_depth: 0.0,
            previous_layers: None,
            local_dissolve_elapsed: 0.0,
            local_dissolve_duration: 0.0,
            hiding: false,
            auto_position: false,
            is_cg,
            sks_resource_id: None,
            sks_pose: None,
            sks_expression: None,
            sks_pose_id: None,
            pose_tween: None,
            opacity_tween: None,
            auto_lighting_mc: MatrixColor::default(),
        };
        let make_solid_obj = |rgba: [f32; 4]| SceneObject {
            tag: "bg".into(),
            alias: None,
            attributes: vec!["#FFFFFF".into()],
            layers: vec![ResolvedLayer {
                source: LayerSource::Solid(rgba),
                blend: BlendMode::Normal,
                zoom: 1.0,
                fit_to_viewport: true,
                crop: None,
                matrixcolor: MatrixColor::default(),
            }],
            transform: TransformState::scene_default(),
            base_transform: None,
            atl: None,
            zorder: 0,
            is_scene_bg: true,
            parallax_depth: 0.0,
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
        };

        // Pass 3 HUD/UI：舞台下方亮绿条（y=800..1020）
        let ui_hud_cmds = vec![UiDrawCommand::Quad {
            rect: [200.0, 800.0, 1520.0, 220.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.1, 0.9, 0.2, 1.0],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        }];

        // 目标尺寸 960x570（顶部 30px 为顶栏，下方 540px 为 16:9 游戏内容区：虚拟坐标 / 2 + y偏移 30）
        let w = 960u32;
        let h = 570u32;
        let top_bar_pt = (480, 15);
        let outer_pt = (10, 30 + 180); // 舞台左侧外围
        let stage_pt = (480, 30 + 200); // 舞台内部正中
        let hud_pt = (480, 30 + 455); // Pass 3 亮绿 HUD 中心

        // 1) 常规 PiP 背景 Dissolve（无 CG）：仅舞台内溶解，外围底图、Pass 3 HUD 与顶栏均保持原样
        let mut sc = SceneState::default();
        sc.set_virtual_canvas_size(1920.0, 1080.0);
        sc.set_stage_viewport(Some(stage_vp));
        let mut from_map = std::collections::BTreeMap::new();
        from_map.insert("master".into(), vec![make_img_obj("bg", "tr_bg_red.png", false)]);
        sc.layers
            .insert("master".into(), vec![make_img_obj("bg", "tr_bg_blue.png", false)]);
        sc.active_transition = Some(ActiveTransition {
            kind: TransitionKind::Dissolve { duration: 1.0 },
            elapsed: 0.5,
            total_duration: 1.0,
            from_layers: Some(from_map.clone()),
        });
        let img_diss = image::load_from_memory(
            &renderer
                .render_offscreen_png(w, h, Some(&sc), None, &ui_hud_cmds)
                .expect("stage dissolve"),
        )
        .unwrap()
        .to_rgba8();
        let px_stage = img_diss.get_pixel(stage_pt.0, stage_pt.1).0;
        let px_outer = img_diss.get_pixel(outer_pt.0, outer_pt.1).0;
        let px_hud = img_diss.get_pixel(hud_pt.0, hud_pt.1).0;
        let px_bar = img_diss.get_pixel(top_bar_pt.0, top_bar_pt.1).0;
        assert!(
            px_stage[0] > 90 && px_stage[2] > 90,
            "普通 PiP Dissolve 中点舞台内应呈红蓝混合，实际={px_stage:?}"
        );
        assert!(
            px_outer[0] > 200 && (110..=140).contains(&px_outer[1]) && px_outer[2] > 220,
            "普通 PiP Dissolve 不应影响外围粉紫底图，实际={px_outer:?}"
        );
        assert!(
            px_hud[1] > 200 && px_hud[0] < 50,
            "普通 PiP Dissolve 不应遮挡 Pass 3 亮绿 HUD，实际={px_hud:?}"
        );
        assert!(
            px_bar[2] > 210 && px_bar[0] < 40,
            "Pass 5 顶栏应始终保持纯蓝，实际={px_bar:?}"
        );

        // 2) PiP -> 全屏 CG Dissolve（即使 stage_viewport 已关闭，旧帧仍平滑保留旧 PiP 外围与新 CG 溶解，绝非硬切）
        renderer.set_stage_viewport(None);
        renderer.set_stage_backdrop_texture(None);
        renderer.set_stage_border(None, 0.0);
        sc.layers.insert(
            "master".into(),
            vec![make_img_obj("cg001", "tr_cg_yellow.png", true)],
        );
        sc.active_transition = Some(ActiveTransition {
            kind: TransitionKind::Dissolve { duration: 1.0 },
            elapsed: 0.5,
            total_duration: 1.0,
            from_layers: Some(from_map.clone()),
        });
        let img_cg_diss = image::load_from_memory(
            &renderer
                .render_offscreen_png(w, h, Some(&sc), None, &[])
                .expect("cg dissolve"),
        )
        .unwrap()
        .to_rgba8();
        let cg_outer = img_cg_diss.get_pixel(outer_pt.0, outer_pt.1).0;
        let cg_stage = img_cg_diss.get_pixel(stage_pt.0, stage_pt.1).0;
        // 外围由粉紫 (220,125,240) 与纯黄 (240,230,20) 50% 混合 -> 约 (230, 177, 130)
        assert!(
            cg_outer[0] > 200 && (150..=205).contains(&cg_outer[1]) && (100..=165).contains(&cg_outer[2]),
            "PiP -> CG Dissolve 中点外围应为旧粉紫与新纯黄平滑混合（非硬切），实际={cg_outer:?}"
        );
        // 舞台内由纯红 (240,20,20) 与纯黄 (240,230,20) 50% 混合 -> 约 (240, 125, 20)
        assert!(
            cg_stage[0] > 210 && (95..=155).contains(&cg_stage[1]) && cg_stage[2] < 45,
            "PiP -> CG Dissolve 中点舞台内应为旧红与新黄平滑混合，实际={cg_stage:?}"
        );

        // 3) Fade 全内容区遮罩（hold 全黑阶段）：同时覆盖舞台、外围底图与 Pass 3 HUD，唯独不覆盖 Pass 5 顶栏
        renderer.set_stage_viewport(Some(stage_vp));
        renderer.set_stage_backdrop_texture(Some(TextureKey::Named("tr_backdrop".into())));
        renderer.set_stage_border(Some([1.0, 1.0, 1.0, 1.0]), 6.0);
        sc.layers
            .insert("master".into(), vec![make_img_obj("bg", "tr_bg_blue.png", false)]);
        sc.active_transition = Some(ActiveTransition {
            kind: TransitionKind::Fade {
                out_time: 0.3,
                hold_time: 0.4,
                in_time: 0.3,
                color: [0.0, 0.0, 0.0, 1.0],
            },
            elapsed: 0.5,
            total_duration: 1.0,
            from_layers: Some(from_map.clone()),
        });
        let img_fade = image::load_from_memory(
            &renderer
                .render_offscreen_png(w, h, Some(&sc), None, &ui_hud_cmds)
                .expect("full content fade"),
        )
        .unwrap()
        .to_rgba8();
        for (name, pt) in [("outer", outer_pt), ("stage", stage_pt), ("hud", hud_pt)] {
            let px = img_fade.get_pixel(pt.0, pt.1).0;
            assert!(
                px[0] < 10 && px[1] < 10 && px[2] < 10,
                "Fade 全黑阶段应覆盖内容区 `{name}`（含外围与 Pass 3 HUD），实际={px:?}"
            );
        }
        let fade_bar = img_fade.get_pixel(top_bar_pt.0, top_bar_pt.1).0;
        assert!(
            fade_bar[2] > 210 && fade_bar[0] < 40,
            "Fade 黑幕不得覆盖 Pass 5 独立顶栏，实际={fade_bar:?}"
        );

        // 4) Pixel 全内容区转场（PiP 红背景+粉紫外围 -> 全屏纯白）：
        //    前半段保留旧 PiP 布局且顶栏不受影响，后半段全屏纯白且顶栏保持纯蓝
        renderer.set_stage_viewport(None);
        renderer.set_stage_backdrop_texture(None);
        renderer.set_stage_border(None, 0.0);
        sc.layers
            .insert("master".into(), vec![make_solid_obj([1.0, 1.0, 1.0, 1.0])]);
        sc.active_transition = Some(ActiveTransition {
            kind: TransitionKind::Pixel { duration: 1.0 },
            elapsed: 0.25,
            total_duration: 1.0,
            from_layers: Some(from_map.clone()),
        });
        let img_pix_1 = image::load_from_memory(
            &renderer
                .render_offscreen_png(w, h, Some(&sc), None, &ui_hud_cmds)
                .expect("pixel first half"),
        )
        .unwrap()
        .to_rgba8();
        let pix1_outer = img_pix_1.get_pixel(outer_pt.0, outer_pt.1).0;
        let pix1_bar = img_pix_1.get_pixel(top_bar_pt.0, top_bar_pt.1).0;
        assert!(
            pix1_outer[0] > 200 && (105..=145).contains(&pix1_outer[1]) && pix1_outer[2] > 220,
            "Pixel 前半段从 PiP 切纯色时外围应保留旧粉紫外围底图（不提前闪跳纯白），实际={pix1_outer:?}"
        );
        assert!(
            pix1_bar[2] > 210 && pix1_bar[0] < 40,
            "Pixel 前半段不得覆盖或像素化 Pass 5 独立顶栏，实际={pix1_bar:?}"
        );

        sc.active_transition = Some(ActiveTransition {
            kind: TransitionKind::Pixel { duration: 1.0 },
            elapsed: 0.75,
            total_duration: 1.0,
            from_layers: Some(from_map),
        });
        let img_pix_2 = image::load_from_memory(
            &renderer
                .render_offscreen_png(w, h, Some(&sc), None, &[])
                .expect("pixel second half"),
        )
        .unwrap()
        .to_rgba8();
        let pix2_outer = img_pix_2.get_pixel(outer_pt.0, outer_pt.1).0;
        let pix2_stage = img_pix_2.get_pixel(stage_pt.0, stage_pt.1).0;
        let pix2_bar = img_pix_2.get_pixel(top_bar_pt.0, top_bar_pt.1).0;
        assert!(
            pix2_outer[0] > 240 && pix2_outer[1] > 240 && pix2_outer[2] > 240,
            "Pixel 后半段纯白场景外围应铺满全屏纯白，实际={pix2_outer:?}"
        );
        assert!(
            pix2_stage[0] > 240 && pix2_stage[1] > 240 && pix2_stage[2] > 240,
            "Pixel 后半段纯白场景中心应为纯白，实际={pix2_stage:?}"
        );
        assert!(
            pix2_bar[2] > 210 && pix2_bar[0] < 40,
            "Pixel 后半段不得影响 Pass 5 顶栏，实际={pix2_bar:?}"
        );
    }

    #[test]
    fn anime_overlay_renders_above_scene_and_below_ui_offscreen() {
        use saki_scene::{ActiveTransition, AnimeOverlayState, TransformState, TransitionKind};
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        renderer.set_nearest_sampling(true);
        renderer.set_virtual_canvas_size(1280.0, 720.0);

        // 注入纯红场景背景与纯绿不透明 `anime` 动图帧（经统一单纹理缓存路径）
        let norm_anim = saki_assets::normalize_logical_asset_path("movies/smoke.webp");
        renderer.upload_named_rgba(
            TextureKey::asset(&norm_anim),
            16,
            9,
            &[20u8, 220, 40, 255].repeat(16 * 9),
        );

        let mut sc = SceneState::default();
        sc.layers.insert(
            "master".into(),
            vec![SceneObject {
                tag: "bg".into(),
                alias: None,
                attributes: vec!["#E61919".into()],
                layers: vec![ResolvedLayer {
                    source: LayerSource::Solid([0.9, 0.1, 0.1, 1.0]),
                    blend: BlendMode::Normal,
                    zoom: 1.0,
                    fit_to_viewport: true,
                    crop: None,
                    matrixcolor: MatrixColor::default(),
                }],
                transform: TransformState::scene_default(),
                base_transform: None,
                atl: None,
                zorder: 0,
                is_scene_bg: true,
                parallax_depth: 0.0,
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
            }],
        );
        sc.anime_overlay = Some(AnimeOverlayState {
            name: "smoke".into(),
            path: norm_anim,
            is_video: false,
            looping: true,
            keep: true,
            elapsed: 0.25,
            timer: None,
            finished: false,
            nonce: 1,
        });

        // 底部纯蓝对话框 UI（位于 y=520..700）
        let ui_dialogue = vec![UiDrawCommand::Quad {
            rect: [80.0, 520.0, 1120.0, 180.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.08, 0.20, 0.95, 1.0],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        }];

        let (w, h) = (320u32, 180u32);
        let img = image::load_from_memory(
            &renderer
                .render_offscreen_png(w, h, Some(&sc), None, &ui_dialogue)
                .expect("anime overlay + UI render"),
        )
        .unwrap()
        .to_rgba8();

        // 上半区无 UI：应显示绿色 anime 叠加层（压在红色场景背景之上）
        let scene_px = img.get_pixel(w / 2, h / 4).0;
        assert!(
            scene_px[1] > 190 && scene_px[0] < 50 && scene_px[2] < 70,
            "非 UI 区域应显示 anime 动图叠加层（纯绿），实际={scene_px:?}"
        );

        // 下半区对话框 UI：UI 必须渲染在 anime 叠加层之上（纯蓝），绝不能被烟雾遮挡
        let ui_px = img.get_pixel(w / 2, (h * 5) / 6).0;
        assert!(
            ui_px[2] > 210 && ui_px[1] < 80 && ui_px[0] < 50,
            "Pass 3 对话框 UI 必须位于 anime 叠加层之上（纯蓝），实际={ui_px:?}"
        );

        // 验证 `anime` NV12 视频叠层（线性亮度自遮罩）：纯白烟帧压在红色场景之上，但仍在蓝色对话框 UI 之下
        renderer.upload_anime_video_frame(&VideoFrameData::Nv12 {
            width: 16,
            height: 8,
            luma: vec![235u8; 16 * 8],
            chroma: vec![128u8; 16 * 4],
            color_info: saki_video::VideoColorInfo::default(),
        });
        sc.anime_overlay = Some(AnimeOverlayState {
            name: "smoke".into(),
            path: "movies/smoke.mp4".into(),
            is_video: true,
            looping: true,
            keep: true,
            elapsed: 0.25,
            timer: None,
            finished: false,
            nonce: 2,
        });
        let img_vid = image::load_from_memory(
            &renderer
                .render_offscreen_png(w, h, Some(&sc), None, &ui_dialogue)
                .expect("anime video overlay + UI render"),
        )
        .unwrap()
        .to_rgba8();
        let vid_scene_px = img_vid.get_pixel(w / 2, h / 4).0;
        let vid_ui_px = img_vid.get_pixel(w / 2, (h * 5) / 6).0;
        assert!(
            vid_scene_px[0] > 220 && vid_scene_px[1] > 220 && vid_scene_px[2] > 220,
            "非 UI 区域应显示线性自遮罩视频白烟（亮白），实际={vid_scene_px:?}"
        );
        assert!(
            vid_ui_px[2] > 210 && vid_ui_px[1] < 80 && vid_ui_px[0] < 50,
            "Pass 3 对话框 UI 必须位于 anime 视频叠层之上（纯蓝），实际={vid_ui_px:?}"
        );

        // 全内容区 Fade 转场仍应覆盖 anime 与 Pass 3 UI（全黑）
        sc.active_transition = Some(ActiveTransition {
            kind: TransitionKind::Fade {
                out_time: 0.5,
                hold_time: 0.2,
                in_time: 0.5,
                color: [0.0, 0.0, 0.0, 1.0],
            },
            elapsed: 0.6,
            total_duration: 1.2,
            from_layers: None,
        });
        let img_fade = image::load_from_memory(
            &renderer
                .render_offscreen_png(w, h, Some(&sc), None, &ui_dialogue)
                .expect("anime overlay + Fade render"),
        )
        .unwrap()
        .to_rgba8();
        let fade_scene_px = img_fade.get_pixel(w / 2, h / 4).0;
        let fade_ui_px = img_fade.get_pixel(w / 2, (h * 5) / 6).0;
        assert!(
            fade_scene_px[0] < 10 && fade_scene_px[1] < 10 && fade_scene_px[2] < 10,
            "Fade 全黑段应覆盖 anime 叠加层，实际={fade_scene_px:?}"
        );
        assert!(
            fade_ui_px[0] < 10 && fade_ui_px[1] < 10 && fade_ui_px[2] < 10,
            "Fade 全黑段应覆盖 Pass 3 UI，实际={fade_ui_px:?}"
        );
    }

    #[test]
    fn stage_chrome_renders_above_background_and_below_character() {
        use saki_scene::{PosCoord, TransformState};
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        renderer.set_nearest_sampling(true);
        renderer.set_virtual_canvas_size(1920.0, 1080.0);
        renderer.set_stage_viewport(Some([80.0, 90.0, 1760.0, 620.0]));

        // 舞台背景（纯绿）
        let bg_rgba = [20u8, 210, 60, 255].repeat(64 * 24);
        renderer.upload_named_rgba(TextureKey::Asset("sc_bg.png".into()), 64, 24, &bg_rgba);
        // 居中角色立绘（纯红，横向覆盖 x=860..1060）
        let char_rgba = [240u8, 30, 40, 255].repeat(40 * 100);
        renderer.upload_named_rgba(TextureKey::Asset("sc_char.png".into()), 40, 100, &char_rgba);

        let mut scene = SceneState::default();
        scene.set_virtual_canvas_size(1920.0, 1080.0);
        scene.set_stage_viewport(Some([80.0, 90.0, 1760.0, 620.0]));
        let bg_obj = SceneObject {
            tag: "bg".into(),
            alias: None,
            attributes: vec![],
            layers: vec![ResolvedLayer {
                source: LayerSource::Image("sc_bg.png".into()),
                blend: BlendMode::Normal,
                zoom: 1.0,
                fit_to_viewport: true,
                crop: None,
                matrixcolor: MatrixColor::default(),
            }],
            transform: TransformState::scene_default(),
            base_transform: None,
            atl: None,
            zorder: 0,
            is_scene_bg: true,
            parallax_depth: 0.0,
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
        };
        let char_obj = SceneObject {
            tag: "char".into(),
            alias: None,
            attributes: vec![],
            layers: vec![ResolvedLayer {
                source: LayerSource::Image("sc_char.png".into()),
                blend: BlendMode::Normal,
                zoom: 1.0,
                fit_to_viewport: false,
                crop: None,
                matrixcolor: MatrixColor::default(),
            }],
            transform: TransformState {
                xpos: PosCoord::Fraction(0.5),
                ypos: PosCoord::Pixels(920.0),
                xanchor: PosCoord::Fraction(0.5),
                yanchor: PosCoord::Fraction(1.0),
                viewport_height_scale: Some(800.0 / 1080.0),
                ..TransformState::default()
            },
            base_transform: None,
            atl: None,
            zorder: 10,
            is_scene_bg: false,
            parallax_depth: 0.0,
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
        };
        scene.layers.insert("master".into(), vec![bg_obj, char_obj]);

        // Stage Chrome：横贯舞台中部的纯蓝装饰条（y=360..440）
        renderer.set_stage_chrome_commands(vec![UiDrawCommand::Quad {
            rect: [80.0, 360.0, 1760.0, 80.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.1, 0.2, 0.95, 1.0],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        }]);

        let png = renderer
            .render_offscreen_png(960, 540, Some(&scene), None, &[])
            .expect("render stage chrome");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();

        // 左侧非角色区 (virtual 300, 400 -> phys 150, 200)：Stage Chrome 纯蓝必须压住绿色舞台背景
        let chrome_over_bg = img.get_pixel(150, 200).0;
        assert!(
            chrome_over_bg[2] > 210 && chrome_over_bg[1] < 80,
            "Stage Chrome 应位于舞台背景之上显示蓝色，实际={chrome_over_bg:?}"
        );
        // 居中角色区 (virtual 960, 400 -> phys 480, 200)：破框角色立绘纯红必须压住 Stage Chrome 蓝色
        let char_over_chrome = img.get_pixel(480, 200).0;
        assert!(
            char_over_chrome[0] > 210 && char_over_chrome[2] < 60,
            "角色立绘应位于 Stage Chrome 之上显示红色，实际={char_over_chrome:?}"
        );

        // 清空 Stage Chrome 后恢复绿色舞台背景
        renderer.clear_stage_chrome_commands();
        let png2 = renderer
            .render_offscreen_png(960, 540, Some(&scene), None, &[])
            .expect("render after clear stage chrome");
        let img2 = image::load_from_memory(&png2).unwrap().to_rgba8();
        let cleared_px = img2.get_pixel(150, 200).0;
        assert!(
            cleared_px[1] > 180 && cleared_px[2] < 80,
            "清空 Stage Chrome 后应恢复绿色舞台背景，实际={cleared_px:?}"
        );
    }

    #[test]
    fn animated_gif_negative_elapsed_loops_from_zero_while_positive_clamps() {
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        let key = TextureKey::Named("loop_override_test.gif".into());
        let red_frame = saki_assets::AnimatedRgbaFrame {
            width: 8,
            height: 8,
            rgba: [255u8, 0, 0, 255].repeat(8 * 8),
            delay_ms: 100,
        };
        let blue_frame = saki_assets::AnimatedRgbaFrame {
            width: 8,
            height: 8,
            rgba: [0u8, 0, 255, 255].repeat(8 * 8),
            delay_ms: 100,
        };
        renderer.upload_animated_premultiplied(
            key.clone(),
            AnimatedRgbaFrames {
                width: 8,
                height: 8,
                frames: vec![red_frame, blue_frame],
                total_duration_ms: 200,
            },
        );

        let sample_at = |r: &mut SakiRenderer, elapsed: Option<f32>| -> [u8; 4] {
            let cmds = vec![UiDrawCommand::StyledQuad {
                rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0; 4],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: Some(key.clone()),
                use_linear: Some(false),
                anim_elapsed_secs: elapsed,
                rotation_rad: 0.0,
            }];
            let png = r
                .render_offscreen_png(32, 18, None, None, &cmds)
                .expect("render gif override");
            image::load_from_memory(&png)
                .unwrap()
                .to_rgba8()
                .get_pixel(16, 9)
                .0
        };

        // 负值 -0.0 / -0.15 / -0.22：从 0ms 开始无限循环（0ms 红 -> 150ms 蓝 -> 220ms 回绕红）
        let c_neg0 = sample_at(&mut renderer, Some(-0.0));
        assert!(c_neg0[0] > 230 && c_neg0[2] < 20, "-0.0s 应显示首帧红，实际={c_neg0:?}");
        let c_neg1 = sample_at(&mut renderer, Some(-0.15));
        assert!(c_neg1[2] > 230 && c_neg1[0] < 20, "-0.15s 应显示次帧蓝，实际={c_neg1:?}");
        let c_neg2 = sample_at(&mut renderer, Some(-0.22));
        assert!(c_neg2[0] > 230 && c_neg2[2] < 20, "-0.22s 应循环回绕至首帧红，实际={c_neg2:?}");

        // 正值 +0.55：依然保持单次播完钳位至末帧蓝
        let c_pos = sample_at(&mut renderer, Some(0.55));
        assert!(c_pos[2] > 230 && c_pos[0] < 20, "+0.55s 应保持单次钳位末帧蓝，实际={c_pos:?}");
    }

    #[test]
    fn sharp_bilinear_non_integer_scale_preserves_sharp_interior_and_smooth_edge() {
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        renderer.set_nearest_sampling(true);
        renderer.set_virtual_canvas_size(100.0, 100.0);
        renderer.set_viewport_fit(ViewportFit::Stretch);

        // 4x1 交替黑白棋盘格 [白, 黑, 白, 黑]：必须用 >=4 纹素验证中间纹素内部不被 0.5 纹素反相糊成 50% 灰
        let key = TextureKey::Named("sharp_px_edge".into());
        renderer.upload_named_rgba(
            key.clone(),
            4,
            1,
            &[
                255, 255, 255, 255, // texel 0: 白
                0, 0, 0, 255,       // texel 1: 黑
                255, 255, 255, 255, // texel 2: 白
                0, 0, 0, 255,       // texel 3: 黑
            ],
        );
        // 非整数 9.5x 缩放（总宽 38px）：
        // texel 0 -> [0, 9.5), texel 1 -> [9.5, 19.0), texel 2 -> [19.0, 28.5), texel 3 -> [28.5, 38.0)
        // 仅 x=9 与 x=28 两列跨纹素边界应过渡，其余每个纹素内部全宽均应 100% 锐利（255 或 0）！
        let cmds = vec![UiDrawCommand::Quad {
            rect: [0.0, 0.0, 38.0, 100.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [1.0; 4],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: Some(key),
        }];
        let png = renderer
            .render_offscreen_png(100, 100, None, None, &cmds)
            .expect("render sharp bilinear");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        for x in 0..=8 {
            assert_eq!(img.get_pixel(x, 50).0[0], 255, "texel 0 内部 x={x} 必须保持 100% 纯白");
        }
        let edge01 = img.get_pixel(9, 50).0[0];
        assert!(
            edge01 > 20 && edge01 < 235,
            "非整数边界 x=9 应有 1px 抗闪烁亚像素过渡，实际={edge01}"
        );
        for x in 10..=18 {
            assert_eq!(img.get_pixel(x, 50).0[0], 0, "中间 texel 1 内部 x={x} 必须保持 100% 纯黑");
        }
        for x in 19..=27 {
            assert_eq!(img.get_pixel(x, 50).0[0], 255, "中间 texel 2 内部 x={x} 必须保持 100% 纯白");
        }
        let edge23 = img.get_pixel(28, 50).0[0];
        assert!(
            edge23 > 20 && edge23 < 235,
            "非整数边界 x=28 应有 1px 抗闪烁亚像素过渡，实际={edge23}"
        );
        for x in 29..=37 {
            assert_eq!(img.get_pixel(x, 50).0[0], 0, "texel 3 内部 x={x} 必须保持 100% 纯黑");
        }
    }

    #[test]
    fn r8_glyph_atlas_growth_lazy_rt_reclaim_and_evict_texture() {
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        // 1. 启动时所有离屏 RT 均为 None（懒创建），主字形图集为 1024x1024 R8Unorm (1 MB)
        assert!(renderer.scene_rt.is_none());
        assert!(renderer.blur_rt_a.is_none());
        assert!(renderer.blur_rt_b.is_none());
        assert!(renderer.gaussian_blur_rt_a.is_none());
        assert!(renderer.gaussian_blur_rt_b.is_none());
        assert!(renderer.ui_compose_rt.is_none());
        {
            let slot = renderer.glyph_atlas.borrow();
            assert!(slot.is_r8);
            assert_eq!((slot.tex.width, slot.tex.height), (1024, 1024));
            assert_eq!(slot.tex.bytes, 1024 * 1024);
        }

        // 2. 在 1024x1024 内上传单色字形保持 R8Unorm (1 MB)，并能正确渲染
        let block = [255u8, 255, 255, 255].repeat(16 * 16);
        renderer.update_glyph_atlas_region(16, 16, 16, 16, &block);
        assert_eq!(renderer.glyph_atlas.borrow().tex.width, 1024);
        let glyph_cmd = vec![UiDrawCommand::GlyphRun {
            glyphs: vec![GlyphQuad {
                rect: [0.0, 0.0, 64.0, 64.0],
                uv: [16.0 / 2048.0, 16.0 / 2048.0, 32.0 / 2048.0, 32.0 / 2048.0],
                color: [1.0, 0.0, 0.0, 1.0],
                blur: 0.0,
            }],
        }];
        let png_g1 = renderer
            .render_offscreen_png(128, 72, None, None, &glyph_cmd)
            .expect("render R8 glyph 1024");
        let px_g1 = image::load_from_memory(&png_g1).unwrap().to_rgba8().get_pixel(2, 2).0;
        assert!(px_g1[0] > 230 && px_g1[1] < 20, "1024 R8 字形应正确渲染为红色，实际={px_g1:?}");

        // 3. 越界至 x=1200 先渐进 GPU 扩容为 2048x1024 R8Unorm (2 MB)，越界至 y=1200 再扩容为 2048x2048 R8Unorm (4 MB)，且旧区域字形无损保留
        renderer.update_glyph_atlas_region(1200, 16, 16, 16, &block);
        {
            let slot = renderer.glyph_atlas.borrow();
            assert!(slot.is_r8);
            assert_eq!((slot.tex.width, slot.tex.height), (2048, 1024));
            assert_eq!(slot.tex.bytes, 2048 * 1024);
        }
        renderer.update_glyph_atlas_region(16, 1200, 16, 16, &block);
        {
            let slot = renderer.glyph_atlas.borrow();
            assert!(slot.is_r8);
            assert_eq!((slot.tex.width, slot.tex.height), (2048, 2048));
            assert_eq!(slot.tex.bytes, 2048 * 2048);
        }
        let png_g2 = renderer
            .render_offscreen_png(128, 72, None, None, &glyph_cmd)
            .expect("render preserved R8 glyph after 2048 grow");
        let px_g2 = image::load_from_memory(&png_g2).unwrap().to_rgba8().get_pixel(2, 2).0;
        assert!(px_g2[0] > 230 && px_g2[1] < 20, "扩容至 2048 后原 1024 区域字形应无损保留，实际={px_g2:?}");

        // 4. 离屏 RT 懒创建并在连续空闲 >60 帧后自动回收
        let target_rt = create_rt(&renderer.device, 64, 36, renderer.surface_format, "lazy_rt_test");
        let scene = SceneState::default();
        renderer.render_frame(&target_rt.view, (64, 36), Some(&scene), None, false, &[]);
        assert!(renderer.scene_rt.is_some(), "有场景渲染时应懒创建 scene_rt");
        for _ in 0..65 {
            renderer.render_frame(&target_rt.view, (64, 36), None, None, false, &[]);
        }
        assert!(
            renderer.scene_rt.is_none(),
            "连续 60+ 帧无场景后 scene_rt 应自动回收释放"
        );

        // 5. evict_texture 主动驱逐静态纹理并立即更新字节统计
        let k = TextureKey::Asset("gui/temp_evict_probe.png".into());
        renderer.upload_named_rgba(k.clone(), 64, 64, &[255u8; 64 * 64 * 4]);
        assert!(renderer.has_texture(&k));
        let before = renderer.cached_texture_bytes();
        renderer.evict_texture("Assets/gui/temp_evict_probe.png");
        assert!(!renderer.has_texture(&k));
        assert!(renderer.cached_texture_bytes() < before);
    }

    #[test]
    fn viewport_transform_with_affine_camera_matches_formula_and_offscreen_png_ignores_camera() {
        let base = ViewportTransform::compute_with_canvas(
            1280.0,
            720.0,
            1280.0,
            720.0,
            ViewportFit::Contain,
        );
        let zoomed = base.with_affine_camera(2.0, [-320.0, -180.0]);
        let (px, py) = zoomed.virtual_to_physical(400.0, 250.0);
        // screen_xy = scene_xy * zoom + pan
        assert!((px - (400.0 * 2.0 - 320.0)).abs() < 1e-4);
        assert!((py - (250.0 * 2.0 - 180.0)).abs() < 1e-4);

        // 验证 render_offscreen_png（存档缩略图）强制使用 zoom=1.0, pan=[0,0]，忽略隐藏 UI 放大状态
        let Ok(mut renderer) =
            SakiRenderer::new(GraphicsBackendChoice::Auto, wgpu::TextureFormat::Rgba8Unorm)
        else {
            return;
        };
        let key = TextureKey::Asset("cam_offscreen_probe".into());
        // 左半红、右半蓝的 2×1 纹理
        renderer.upload_named_rgba(
            key.clone(),
            2,
            1,
            &[255, 0, 0, 255, 0, 0, 255, 255],
        );
        let mut sc = SceneState::default();
        sc.layers.entry("master".into()).or_default().push(
            saki_scene::SceneObject {
                tag: "bg".into(),
                alias: None,
                attributes: vec![],
                layers: vec![saki_scene::ResolvedLayer {
                    source: saki_scene::LayerSource::Image("cam_offscreen_probe".into()),
                    blend: saki_scene::BlendMode::Normal,
                    zoom: 1.0,
                    fit_to_viewport: true,
                    crop: None,
                    matrixcolor: saki_scene::MatrixColor::default(),
                }],
                transform: saki_scene::TransformState::scene_default(),
                base_transform: None,
                atl: None,
                zorder: 0,
                is_scene_bg: true,
                parallax_depth: 0.0,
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
                auto_lighting_mc: saki_scene::MatrixColor::default(),
            },
        );
        // 即使镜头被放大 3× 并停在左上角（仅露纯红区域），render_offscreen_png 仍应按 1.0× 截取完整画面（左红右蓝）
        sc.camera_zoom = 3.0;
        sc.camera_pan = [0.0, 0.0];
        let png = renderer
            .render_offscreen_png(64, 36, Some(&sc), None, &[])
            .expect("render offscreen png");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        let left_px = img.get_pixel(8, 18).0;
        let right_px = img.get_pixel(56, 18).0;
        assert!(left_px[0] > 200 && left_px[2] < 30, "左半边应为红色，实际={left_px:?}");
        assert!(right_px[2] > 200 && right_px[0] < 30, "右半边应为蓝色（未被 3× 缩放裁出），实际={right_px:?}");
        assert!(!renderer.suppress_scene_camera, "离屏截图后 suppress_scene_camera 必须还原为 false");
    }

    #[test]
    fn shaders_wgsl_compiles_all_entry_points_to_glsl_without_errors() {
        let src = include_str!("shaders.wgsl");
        let module = naga::front::wgsl::parse_str(src).expect("shaders.wgsl WGSL 解析失败");
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        );
        let info = validator
            .validate(&module)
            .expect("shaders.wgsl WGSL 校验失败");

        let entry_points: Vec<_> = module
            .entry_points
            .iter()
            .filter(|ep| {
                matches!(
                    ep.stage,
                    naga::ShaderStage::Vertex | naga::ShaderStage::Fragment
                )
            })
            .collect();
        assert!(
            !entry_points.is_empty(),
            "shaders.wgsl 应至少包含 vertex / fragment 入口点"
        );

        let targets = [
            naga::back::glsl::Version::Embedded {
                version: 300,
                is_webgl: false,
            },
            naga::back::glsl::Version::Embedded {
                version: 300,
                is_webgl: true,
            },
            naga::back::glsl::Version::Desktop(330),
        ];

        for version in targets {
            let options = naga::back::glsl::Options {
                version,
                ..Default::default()
            };
            for ep in &entry_points {
                let mut out = String::new();
                let pipeline_options = naga::back::glsl::PipelineOptions {
                    shader_stage: ep.stage,
                    entry_point: ep.name.clone(),
                    multiview: None,
                };
                let mut writer = naga::back::glsl::Writer::new(
                    &mut out,
                    &module,
                    &info,
                    &options,
                    &pipeline_options,
                    naga::proc::BoundsCheckPolicies::default(),
                )
                .unwrap_or_else(|e| {
                    panic!(
                        "GLSL ({version:?}) Writer 初始化失败 [{:?} `{}`]: {e}",
                        ep.stage, ep.name
                    )
                });
                writer.write().unwrap_or_else(|e| {
                    panic!(
                        "GLSL ({version:?}) 编译失败 [{:?} `{}`]: {e}",
                        ep.stage, ep.name
                    )
                });
                assert!(
                    !out.trim().is_empty(),
                    "GLSL ({version:?}) 输出为空 [{:?} `{}`]",
                    ep.stage,
                    ep.name
                );
            }
        }
    }

    #[test]
    fn texture_key_asset_normalization_deduplicates_gpu_uploads_and_supports_both_assets_cases() {
        struct MemAssetStore(HashMap<String, Vec<u8>>);
        impl AssetStore for MemAssetStore {
            fn exists(&self, path: &str) -> bool {
                self.0.contains_key(path)
            }
            fn read_bytes(&self, path: &str) -> saki_assets::Result<Vec<u8>> {
                self.0
                    .get(path)
                    .cloned()
                    .ok_or_else(|| saki_assets::AssetError::NotFound(path.to_string()))
            }
            fn list_files(&self) -> Vec<String> {
                self.0.keys().cloned().collect()
            }
        }

        // 1. TextureKey::asset 与 asset_thumbnail_key 统一规范化等价
        assert_eq!(TextureKey::asset("gui/a.png"), TextureKey::asset("./gui/a.png"));
        assert_eq!(TextureKey::asset("gui/a.png"), TextureKey::asset("gui\\a.png"));
        assert_eq!(TextureKey::asset("gui/a.png"), TextureKey::asset("/gui//a.png"));
        assert_eq!(
            asset_thumbnail_key("gui/a.png", 128),
            asset_thumbnail_key("./gui\\a.png", 128)
        );

        let mut png_bytes = Vec::new();
        let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([220, 80, 40, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .expect("encode png");

        let mut map = HashMap::new();
        map.insert("Assets/gui/a.png".to_string(), png_bytes.clone());
        map.insert("assets/gui/b.png".to_string(), png_bytes);
        let store = MemAssetStore(map);

        let mut renderer = SakiRenderer::new(
            GraphicsBackendChoice::Auto,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .expect("init wgpu renderer");

        // 2. 从 Assets/ 加载：以多种拼写重复请求仅上传 1 份 GPU 纹理
        assert!(renderer.ensure_asset_texture(&store, "gui/a.png"));
        let count_after_first = renderer.textures.len();
        assert!(renderer.ensure_asset_texture(&store, "./gui\\a.png"));
        assert!(renderer.ensure_asset_texture(&store, "/gui//a.png"));
        assert_eq!(
            renderer.textures.len(),
            count_after_first,
            "等价路径变体不得产生重复 GPU 纹理上传"
        );
        assert!(renderer.has_texture(&TextureKey::Asset("./gui\\a.png".into())));
        assert_eq!(
            renderer.texture_size(&TextureKey::Asset("/gui//a.png".into())),
            Some((4, 4))
        );

        // 3. 从小写 assets/ 加载并同时验证 ensure_asset_thumbnail
        assert!(renderer.ensure_asset_texture(&store, "gui/b.png"));
        assert!(renderer.ensure_asset_thumbnail(&store, "./gui\\b.png", 64));
        assert!(renderer.has_texture(&asset_thumbnail_key("gui/b.png", 64)));

        // 4. invalidate_asset_texture 对 Assets/ 与 assets/ 对称失效（含缩略图）
        renderer.invalidate_asset_texture("Assets/gui/a.png");
        assert!(!renderer.has_texture(&TextureKey::asset("gui/a.png")));
        assert!(renderer.has_texture(&TextureKey::asset("gui/b.png")));

        renderer.invalidate_asset_texture("Assets/gui/b.png");
        assert!(!renderer.has_texture(&TextureKey::asset("gui/b.png")));
        assert!(!renderer.has_texture(&asset_thumbnail_key("gui/b.png", 64)));
    }
}
