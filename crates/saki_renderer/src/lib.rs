//! 统一纯安全 `wgpu 29.0.3` 渲染器：
//! - 单后端实例化 + 串行回退（Metal / Vulkan / DX12 / OpenGL / Auto）
//! - Pass 1：场景层（LayeredImage Normal+Multiply / ATL / 转场 / 视差 / liberika NV12 视频）
//! - Pass 2：Kawase 背景模糊金字塔（供 Fluent 亚克力与毛玻璃面板实时采样）
//! - Pass 3：6 大 UI 绘制原语（Quad/Slice9、StateBlend、MaskedBackdrop、GlyphRun+char-blur、Particles、Clip）

use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(not(target_arch = "wasm32"))]
use std::io::Cursor;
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
    AnimatedRgbaFrames, AssetStore, decode_animated_rgba8_max_dim, decode_rgba8,
    decode_rgba8_max_dim,
};
use saki_scene::{
    BlendMode, CinematicPresetParams, LayerSource, MatrixColor, ResolvedLayer, SceneObject,
    SceneState, TransitionFrameEffects, VIRTUAL_HEIGHT, VIRTUAL_WIDTH, combine_matrixcolor,
};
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
        path: rel_path.to_string(),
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
        /// `Some(secs)` 按指定经过秒数取 GIF 对应帧并钳位至末帧（不循环）；`None` 沿用全局循环时间。
        anim_elapsed_secs: Option<f32>,
        /// 绕矩形中心顺时针旋转角（弧度），`0.0` 表示不旋转。
        rotation_rad: f32,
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
}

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
        is_mult: bool,
    },
    Dissolve(wgpu::BindGroup),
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

struct GpuTexture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    mip_levels: u32,
    bytes: u64,
    last_used: u64,
}

pub struct VideoGpuBuffers {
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

enum DecodedImagePayload {
    Static {
        width: u32,
        height: u32,
        premul_rgba: Vec<u8>,
    },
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
                            let key = asset_thumbnail_key(&rel_path, max_dim);
                            let bytes = store
                                .read_bytes(&rel_path)
                                .or_else(|_| store.read_bytes(&format!("assets/{rel_path}")));
                            let data = bytes
                                .ok()
                                .and_then(|b| decode_thumbnail_payload(&b, max_dim));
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

struct AnimatedTexture {
    width: u32,
    height: u32,
    /// `(单帧 GPU 纹理, 累计结束毫秒)`
    frames: Vec<(GpuTexture, u64)>,
    total_duration_ms: u64,
    bytes: u64,
    last_used: u64,
}

impl AnimatedTexture {
    fn frame_view_at_ms(&self, elapsed_ms: u64) -> &wgpu::TextureView {
        let period = self.total_duration_ms.max(1);
        let t = elapsed_ms % period;
        let idx = self
            .frames
            .iter()
            .position(|(_, end_ms)| t < *end_ms)
            .unwrap_or(self.frames.len() - 1);
        &self.frames[idx].0.view
    }

    /// 非循环定时取帧：按经过毫秒选帧，超过总时长后钳位停留在最后一帧（用于 `mouse_click.gif` 等单次特效）。
    fn frame_view_clamped_ms(&self, elapsed_ms: u64) -> &wgpu::TextureView {
        if elapsed_ms >= self.total_duration_ms {
            return &self.frames[self.frames.len() - 1].0.view;
        }
        let idx = self
            .frames
            .iter()
            .position(|(_, end_ms)| elapsed_ms < *end_ms)
            .unwrap_or(self.frames.len() - 1);
        &self.frames[idx].0.view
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
}

struct AnimatedWebpCache {
    frames: Vec<(GpuTexture, f32)>,
    total_duration: f32,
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
    ui_screen_buf: wgpu::Buffer,
    ui_screen_bg: wgpu::BindGroup,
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
    content_top_inset_px: f32,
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
    glyph_atlas: GpuTexture,
    extra_glyph_atlases: HashMap<u32, GpuTexture>,
    active_glyph_atlas_slot: u32,

    scene_rt: GpuTexture,
    scene_old_rt: Option<GpuTexture>,
    scene_new_rt: Option<GpuTexture>,
    scene_filter_rt: Option<GpuTexture>,
    blur_rt_a: GpuTexture,
    blur_rt_b: GpuTexture,
    gaussian_blur_rt_a: GpuTexture,
    gaussian_blur_rt_b: GpuTexture,
    gaussian_blur_cache_key: Option<(TextureKey, u32)>,
    ui_compose_rt: Option<GpuTexture>,

    textures: HashMap<TextureKey, GpuTexture>,
    animated_textures: HashMap<TextureKey, AnimatedTexture>,
    animated_webps: HashMap<String, AnimatedWebpCache>,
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
    video_gpu: Option<VideoGpuBuffers>,
    cinematic_video_gpu: Option<VideoGpuBuffers>,
    bg_video_gpu: Option<VideoSlotGpu>,
    bg_video_visible: bool,
    glitch_video_gpu: Option<VideoSlotGpu>,
    glitch_video_opacity: f32,
    crt_video_gpu: Option<VideoSlotGpu>,
    /// Web/WASM 外部 `liberika` (`erika_web`) 视频底层画布模式：播放视频或 `VideoRect` 时输出透明镂空供下层视频层透出。
    pub external_video_underlay: bool,
    /// 本帧最近一次 `UiDrawCommand::VideoRect` 的虚拟坐标 `[x, y, w, h]`（供 Web 宿主同步定位 `liberika` 画布）。
    pub last_video_rect: Option<[f32; 4]>,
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

/// 按用户首选图形后端做**单后端实例尝试 + 串行回退**（兼容荒野大镖客 2 式游戏内切后端）。
#[cfg(not(target_arch = "wasm32"))]
pub fn init_wgpu_device(
    preferred: GraphicsBackendChoice,
) -> Result<(wgpu::Instance, wgpu::Adapter, wgpu::Device, wgpu::Queue, String)> {
    let candidates: Vec<(wgpu::Backends, &'static str)> = match preferred {
        GraphicsBackendChoice::Metal => vec![
            (wgpu::Backends::METAL, "Metal"),
            (wgpu::Backends::PRIMARY, "Primary"),
        ],
        GraphicsBackendChoice::Vulkan => vec![
            (wgpu::Backends::VULKAN, "Vulkan"),
            (wgpu::Backends::PRIMARY, "Primary"),
            (wgpu::Backends::GL, "OpenGL"),
        ],
        GraphicsBackendChoice::Dx12 => vec![
            (wgpu::Backends::DX12, "DirectX 12"),
            (wgpu::Backends::VULKAN, "Vulkan"),
            (wgpu::Backends::GL, "OpenGL"),
        ],
        GraphicsBackendChoice::Opengl => vec![
            (wgpu::Backends::GL, "OpenGL"),
            (wgpu::Backends::PRIMARY, "Primary"),
        ],
        GraphicsBackendChoice::Auto => vec![
            (wgpu::Backends::PRIMARY, "Auto"),
            (wgpu::Backends::GL, "OpenGL"),
        ],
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
                    memory_hints: wgpu::MemoryHints::Performance,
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
                    has_dynamic_offset: false,
                    min_binding_size: None,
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

        let blur_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blur_bgl"),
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
        let default_vt = ViewportTransform::compute(VIRTUAL_WIDTH, VIRTUAL_HEIGHT, ViewportFit::Cover);
        let ui_screen_buf = {
            use wgpu::util::DeviceExt;
            let u = ScreenUniform {
                transform: default_vt.uniform_vec4(),
            };
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("ui_screen_buf"),
                contents: bytemuck::bytes_of(&u),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            })
        };
        let ui_screen_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ui_screen_bg"),
            layout: &screen_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: ui_screen_buf.as_entire_binding(),
            }],
        });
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
        let glitch_video_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("glitch_video_pl"),
            bind_group_layouts: &[Some(&glitch_video_bgl)],
            immediate_size: 0,
        });
        let glitch_video_pipeline =
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("glitch_video_pipeline"),
                layout: Some(&glitch_video_pl),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_fullscreen"),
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
        let glyph_atlas = create_empty_rgba_texture(&device, 2048, 2048, "glyph_atlas");
        let scene_rt = create_rt(&device, 1280, 720, surface_format, "scene_rt");
        let blur_rt_a = create_rt(&device, 640, 360, surface_format, "blur_rt_a");
        let blur_rt_b = create_rt(&device, 640, 360, surface_format, "blur_rt_b");
        let gaussian_blur_rt_a =
            create_rt(&device, 960, 540, surface_format, "gaussian_blur_rt_a");
        let gaussian_blur_rt_b =
            create_rt(&device, 960, 540, surface_format, "gaussian_blur_rt_b");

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
            ui_screen_buf,
            ui_screen_bg,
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
            content_top_inset_px: 0.0,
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
            extra_glyph_atlases: HashMap::new(),
            active_glyph_atlas_slot: 0,
            scene_rt,
            scene_old_rt: None,
            scene_new_rt: None,
            scene_filter_rt: None,
            blur_rt_a,
            blur_rt_b,
            gaussian_blur_rt_a,
            gaussian_blur_rt_b,
            gaussian_blur_cache_key: None,
            ui_compose_rt: None,
            textures: HashMap::new(),
            animated_textures: HashMap::new(),
            animated_webps: HashMap::new(),
            composites: HashMap::new(),
            composite_tick: 0,
            frame_tick: 1,
            start_instant: Instant::now(),
            texture_budget_bytes: if cfg!(target_arch = "wasm32") {
                224 * 1024 * 1024
            } else {
                384 * 1024 * 1024
            },
            bytes_churned_since_trim: 0,
            prefetch_tx,
            prefetch_rx,
            prefetch_queued: HashSet::new(),
            prefetch_failed: HashSet::new(),
            #[cfg(not(target_arch = "wasm32"))]
            thumb_pool: None,
            video_gpu: None,
            cinematic_video_gpu: None,
            bg_video_gpu: None,
            bg_video_visible: false,
            glitch_video_gpu: None,
            glitch_video_opacity: 1.0,
            crt_video_gpu: None,
            external_video_underlay: false,
            last_video_rect: None,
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
    }

    pub fn stage_viewport(&self) -> Option<[f32; 4]> {
        self.stage_viewport
    }

    /// 设置画中画舞台外围的全画布底图纹理（例如 `Assets/gui/title_background.png`）；
    /// `stage_viewport` 激活时会在整个游戏画布底层按 cover 铺满，替代纯色 `clear_color`。
    pub fn set_stage_backdrop_texture(&mut self, tex: Option<TextureKey>) {
        self.stage_backdrop_texture = tex;
    }

    pub fn stage_backdrop_texture(&self) -> Option<&TextureKey> {
        self.stage_backdrop_texture.as_ref()
    }

    /// 设置画中画舞台边框颜色与虚拟像素线宽（位于背景之上、破框立绘之下；传 `None` 或 `width <= 0` 关闭）。
    pub fn set_stage_border(&mut self, color: Option<[f32; 4]>, width_virtual: f32) {
        if let Some(c) = color {
            if width_virtual.is_finite() && width_virtual > 0.0 && c[3] > 0.001 {
                self.stage_border_color = Some(c);
                self.stage_border_width = width_virtual;
                return;
            }
        }
        self.stage_border_color = None;
        self.stage_border_width = 0.0;
    }

    pub fn stage_border(&self) -> (Option<[f32; 4]>, f32) {
        (self.stage_border_color, self.stage_border_width)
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

    fn default_sampler(&self) -> &wgpu::Sampler {
        if self.nearest_sampling {
            &self.nearest_sampler
        } else {
            &self.linear_sampler
        }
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
        if slot != 0 && !self.extra_glyph_atlases.contains_key(&slot) {
            let atlas = create_empty_rgba_texture(
                &self.device,
                2048,
                2048,
                &format!("glyph_atlas_{slot}"),
            );
            self.extra_glyph_atlases.insert(slot, atlas);
        }
        self.active_glyph_atlas_slot = slot;
    }

    fn active_glyph_atlas(&self) -> &GpuTexture {
        if self.active_glyph_atlas_slot == 0 {
            &self.glyph_atlas
        } else {
            self.extra_glyph_atlases
                .get(&self.active_glyph_atlas_slot)
                .unwrap_or(&self.glyph_atlas)
        }
    }

    /// 局部更新字形图集（由 `saki_ui_native` 的 `parley`+`swash` 字体缓存调用）。
    pub fn update_glyph_atlas_region(&self, x: u32, y: u32, w: u32, h: u32, rgba: &[u8]) {
        if w == 0 || h == 0 || rgba.len() < (w * h * 4) as usize {
            return;
        }
        let atlas = self.active_glyph_atlas();
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &atlas.texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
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
        self.textures.insert(key, tex);
    }

    fn upload_animated_premultiplied(&mut self, key: TextureKey, anim: AnimatedRgbaFrames) {
        let max_dim = self.device.limits().max_texture_dimension_2d.max(2048);
        let mut frames_gpu = Vec::with_capacity(anim.frames.len());
        let mut total_bytes = 0u64;
        let mut accum_ms = 0u64;
        let mut out_w = anim.width.max(1);
        let mut out_h = anim.height.max(1);

        for frame in &anim.frames {
            let (fw, fh, resized_buf);
            let upload_bytes: &[u8] = if frame.width > max_dim || frame.height > max_dim {
                let scale = (max_dim as f32) / (frame.width.max(frame.height) as f32);
                let nw = ((frame.width as f32) * scale).round().max(1.0) as u32;
                let nh = ((frame.height as f32) * scale).round().max(1.0) as u32;
                if let Some(src_img) =
                    image::RgbaImage::from_raw(frame.width, frame.height, frame.rgba.clone())
                {
                    resized_buf = image::imageops::resize(
                        &src_img,
                        nw,
                        nh,
                        image::imageops::FilterType::Triangle,
                    )
                    .into_raw();
                    fw = nw;
                    fh = nh;
                    &resized_buf
                } else {
                    fw = frame.width;
                    fh = frame.height;
                    &frame.rgba
                }
            } else {
                fw = frame.width;
                fh = frame.height;
                &frame.rgba
            };
            if frames_gpu.is_empty() {
                out_w = fw;
                out_h = fh;
            }
            let tex = upload_premultiplied_rgba_texture_with_mips(
                &self.device,
                &self.queue,
                fw,
                fh,
                1,
                upload_bytes,
                "anim_gif_frame",
            );
            total_bytes = total_bytes.saturating_add(tex.bytes);
            accum_ms = accum_ms.saturating_add(frame.delay_ms.max(16) as u64);
            frames_gpu.push((tex, accum_ms));
        }
        if frames_gpu.is_empty() {
            return;
        }
        self.bytes_churned_since_trim = self.bytes_churned_since_trim.saturating_add(total_bytes);
        self.prefetch_queued.remove(&key);
        self.prefetch_failed.remove(&key);
        self.textures.remove(&key);
        if self
            .gaussian_blur_cache_key
            .as_ref()
            .is_some_and(|(k, _)| *k == key)
        {
            self.gaussian_blur_cache_key = None;
        }
        self.animated_textures.insert(
            key,
            AnimatedTexture {
                width: out_w,
                height: out_h,
                frames: frames_gpu,
                total_duration_ms: accum_ms.max(16),
                bytes: total_bytes,
                last_used: self.frame_tick,
            },
        );
    }

    pub fn has_texture(&self, key: &TextureKey) -> bool {
        self.textures.contains_key(key) || self.animated_textures.contains_key(key)
    }

    pub fn pending_prefetch_count(&self) -> usize {
        self.prefetch_queued.len()
    }

    pub fn has_pending_prefetches(&self) -> bool {
        !self.prefetch_queued.is_empty()
    }

    /// 设置常规纹理缓存显存预算（字节，桌面默认 384 MB，Web 默认 224 MB）。
    pub fn set_texture_budget_bytes(&mut self, bytes: u64) {
        self.texture_budget_bytes = bytes.max(32 * 1024 * 1024);
    }

    /// 估算当前驻留的常规纹理 + 动图帧序列 + 预合成纹理总显存字节数（供性能观测与单测断言）。
    pub fn cached_texture_bytes(&self) -> u64 {
        let tex_bytes: u64 = self.textures.values().map(|t| t.bytes).sum();
        let anim_bytes: u64 = self.animated_textures.values().map(|a| a.bytes).sum();
        let comp_bytes: u64 = self.composites.values().map(|c| c.tex.bytes).sum();
        tex_bytes + anim_bytes + comp_bytes
    }

    fn touch_texture(&mut self, key: &TextureKey) {
        if let Some(t) = self.textures.get_mut(key) {
            t.last_used = self.frame_tick;
        } else if let Some(a) = self.animated_textures.get_mut(key) {
            a.last_used = self.frame_tick;
        }
    }

    /// 按 LRU 回收超出预算且近期未使用的纹理，防止长时游玩或浏览大量 4K CG/立绘或动图表情包时显存膨胀。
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
                let removed = if is_anim {
                    self.animated_textures.remove(&k).is_some()
                } else {
                    self.textures.remove(&k).is_some()
                };
                if removed {
                    total_bytes = total_bytes.saturating_sub(bytes);
                }
            }
        }
        // 同步控制离屏预合成缓存体积（最多 6 组，且超 96MB 时清理闲置预合成）
        let comp_budget: u64 = 96 * 1024 * 1024;
        let mut comp_bytes: u64 = self.composites.values().map(|c| c.tex.bytes).sum();
        if comp_bytes > comp_budget && self.composites.len() > 2 {
            let mut comp_cands: Vec<(CompositeKey, u64, u64)> = self
                .composites
                .iter()
                .map(|(k, v)| (k.clone(), v.last_used, v.tex.bytes))
                .collect();
            comp_cands.sort_by_key(|(_, used, _)| *used);
            for (k, _, b) in comp_cands {
                if comp_bytes <= comp_budget || self.composites.len() <= 2 {
                    break;
                }
                if self.composites.remove(&k).is_some() {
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
            for rel in rel_paths {
                let key = TextureKey::Asset(rel.clone());
                if !self.has_texture(&key)
                    && !self.prefetch_failed.contains(&key)
                    && self.prefetch_queued.insert(key)
                {
                    let sz = store
                        .byte_len(&rel)
                        .or_else(|| store.byte_len(&format!("assets/{rel}")))
                        .or_else(|| {
                            store
                                .resolve_disk_path(&rel)
                                .or_else(|| store.resolve_disk_path(&format!("assets/{rel}")))
                                .and_then(|p| std::fs::metadata(p).ok().map(|m| m.len()))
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
                            let bytes = st
                                .read_bytes(&rel)
                                .or_else(|_| st.read_bytes(&format!("assets/{rel}")));
                            let data = bytes
                                .ok()
                                .and_then(|b| decode_premultiplied_payload(&b));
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
        let key = asset_thumbnail_key(rel_path, max_dim);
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
                    rel_path: rel_path.to_string(),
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
            for rel in rel_paths {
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

    pub fn ensure_asset_texture(&mut self, store: &dyn AssetStore, rel_path: &str) -> bool {
        let key = TextureKey::Asset(rel_path.to_string());
        if self.has_texture(&key) {
            self.touch_texture(&key);
            return true;
        }
        self.pump_prefetched_textures_budget(3.0);
        if self.has_texture(&key) || self.wait_in_flight(&key, 20) {
            self.touch_texture(&key);
            return true;
        }
        let bytes = store
            .read_bytes(rel_path)
            .or_else(|_| store.read_bytes(&format!("assets/{rel_path}")));
        let Ok(bytes) = bytes else {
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
            DecodedImagePayload::Animated(anim) => self.upload_animated_premultiplied(key, anim),
        }
        true
    }

    /// 加载并解码 SKS `anime` WebP 动图全部帧（纯 Rust `image::codecs::webp::WebPDecoder`，静态图亦自动退化为单帧）。
    pub fn ensure_animated_webp(&mut self, store: &dyn AssetStore, rel_path: &str) -> bool {
        if self.animated_webps.contains_key(rel_path) {
            return true;
        }
        let bytes = store
            .read_bytes(rel_path)
            .or_else(|_| store.read_bytes(&format!("assets/{rel_path}")));
        let Ok(bytes) = bytes else {
            return false;
        };
        let mut frames_out: Vec<(GpuTexture, f32)> = Vec::new();
        let mut total_dur = 0.0f32;
        if let Ok(dec) = image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(&bytes)) {
            if dec.has_animation() {
                use image::AnimationDecoder;
                if let Ok(frames) = dec.into_frames().collect_frames() {
                    for frame in frames {
                        let (num, den) = frame.delay().numer_denom_ms();
                        let delay_s = if den == 0 {
                            0.08
                        } else {
                            ((num as f32) / (den as f32) / 1000.0).clamp(0.016, 10.0)
                        };
                        let buf = frame.into_buffer();
                        let (w, h) = buf.dimensions();
                        let mut rgba = buf.into_raw();
                        premultiply_rgba_in_place(&mut rgba);
                        let tex = upload_rgba_texture(
                            &self.device,
                            &self.queue,
                            w,
                            h,
                            &rgba,
                            rel_path,
                        );
                        total_dur += delay_s;
                        frames_out.push((tex, total_dur));
                    }
                }
            }
        }
        if frames_out.is_empty() {
            if let Ok((w, h, mut rgba)) = decode_rgba8(&bytes) {
                premultiply_rgba_in_place(&mut rgba);
                let tex = upload_rgba_texture(
                    &self.device,
                    &self.queue,
                    w,
                    h,
                    &rgba,
                    rel_path,
                );
                total_dur = 1.0;
                frames_out.push((tex, 1.0));
            } else {
                return false;
            }
        }
        self.animated_webps.insert(
            rel_path.to_string(),
            AnimatedWebpCache {
                frames: frames_out,
                total_duration: total_dur.max(0.016),
            },
        );
        true
    }

    pub fn invalidate_file_textures(&mut self) {
        self.textures
            .retain(|k, _| !matches!(k, TextureKey::FilePath(_)));
        self.animated_textures
            .retain(|k, _| !matches!(k, TextureKey::FilePath(_)));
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

    /// 热重载单个图片资产纹理缓存（清理 `textures`、`animated_textures`、`prefetch_queued`、`prefetch_failed` 与包含该图的离屏预合成缓存 `composites`）。
    pub fn invalidate_asset_texture(&mut self, rel_path: &str) {
        let norm = rel_path.replace('\\', "/").trim_start_matches('/').to_string();
        let stripped = norm.strip_prefix("assets/").unwrap_or(&norm).to_string();
        let matches_path = |candidate: &str| -> bool {
            let c = candidate.replace('\\', "/").trim_start_matches('/').to_string();
            let c_stripped = c.strip_prefix("assets/").unwrap_or(&c);
            c == norm
                || c_stripped == stripped
                || c.ends_with(&format!("/{norm}"))
                || c.ends_with(&format!("/{stripped}"))
        };

        self.textures.retain(|k, _| match k {
            TextureKey::Asset(p)
            | TextureKey::FilePath(p)
            | TextureKey::AssetThumb { path: p, .. } => !matches_path(p),
            _ => true,
        });
        self.animated_textures.retain(|k, _| match k {
            TextureKey::Asset(p)
            | TextureKey::FilePath(p)
            | TextureKey::AssetThumb { path: p, .. } => !matches_path(p),
            _ => true,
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
        self.composites.retain(|ck, _| {
            !ck.layers.iter().any(|(tex, _, _)| match tex {
                TextureKey::Asset(p)
                | TextureKey::FilePath(p)
                | TextureKey::AssetThumb { path: p, .. } => matches_path(p),
                _ => false,
            })
        });
        self.gaussian_blur_cache_key = None;
    }

    pub fn texture_size(&self, key: &TextureKey) -> Option<(u32, u32)> {
        if matches!(key, TextureKey::GlyphAtlas) {
            let a = self.active_glyph_atlas();
            return Some((a.width, a.height));
        }
        self.textures
            .get(key)
            .map(|t| (t.width, t.height))
            .or_else(|| self.animated_textures.get(key).map(|a| (a.width, a.height)))
    }

    /// 返回动图纹理（如 GIF）的总播放时长（毫秒），非动图返回 `None`。
    pub fn animated_texture_duration_ms(&self, key: &TextureKey) -> Option<u64> {
        self.animated_textures.get(key).map(|a| a.total_duration_ms)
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
        self.video_gpu = None;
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
        }
    }

    pub fn clear_cinematic_video_frame(&mut self) {
        self.cinematic_video_gpu = None;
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
        Self::upload_video_slot(
            &self.device,
            &self.queue,
            &self.nv12_bgl,
            &self.linear_sampler,
            &mut self.bg_video_gpu,
            frame,
            "bg_video",
        );
        self.bg_video_visible = true;
    }

    pub fn clear_bg_video_frame(&mut self) {
        self.bg_video_gpu = None;
        self.bg_video_visible = false;
    }

    pub fn set_bg_video_visible(&mut self, visible: bool) {
        self.bg_video_visible = visible;
    }

    /// 上传故障黑底抠像转场视频槽帧（`glitch_video`，绘制在 UI 之上、CRT 之下，支持 NV12 / RGBA8）。
    pub fn upload_glitch_video_frame(&mut self, frame: &VideoFrameData) {
        Self::upload_video_slot(
            &self.device,
            &self.queue,
            &self.nv12_bgl,
            &self.linear_sampler,
            &mut self.glitch_video_gpu,
            frame,
            "glitch_video",
        );
    }

    pub fn clear_glitch_video_frame(&mut self) {
        self.glitch_video_gpu = None;
    }

    pub fn set_glitch_video_opacity(&mut self, opacity: f32) {
        self.glitch_video_opacity = opacity.clamp(0.0, 1.0);
    }

    /// 上传全局 CRT 动态扫描线视频帧（`crt2_alpha.mp4`，Packed-Alpha-Right，支持 NV12 / RGBA8）。
    pub fn upload_crt_video_frame(&mut self, frame: &VideoFrameData) {
        Self::upload_video_slot(
            &self.device,
            &self.queue,
            &self.nv12_bgl,
            &self.linear_sampler,
            &mut self.crt_video_gpu,
            frame,
            "crt_video",
        );
    }

    pub fn clear_crt_video_frame(&mut self) {
        self.crt_video_gpu = None;
    }

    fn ensure_scene_rt(&mut self, target_size: (u32, u32)) {
        let max_dim = self.device.limits().max_texture_dimension_2d;
        let w = target_size.0.clamp(1, max_dim.min(3840));
        let h = target_size.1.clamp(1, max_dim.min(2160));
        if self.scene_rt.width != w || self.scene_rt.height != h {
            self.scene_rt = create_rt(&self.device, w, h, self.surface_format, "scene_rt");
            // 尺寸变更时丢弃旧 dissolve / filter RT，按需再建
            self.scene_old_rt = None;
            self.scene_new_rt = None;
            self.scene_filter_rt = None;
        }
    }

    fn ensure_scene_filter_rt(&mut self, need: bool) {
        if !need {
            self.scene_filter_rt = None;
            return;
        }
        let (w, h) = (self.scene_rt.width, self.scene_rt.height);
        let match_cur = self
            .scene_filter_rt
            .as_ref()
            .is_some_and(|t| t.width == w && t.height == h);
        if !match_cur {
            self.scene_filter_rt = Some(create_rt(
                &self.device,
                w,
                h,
                self.surface_format,
                "scene_filter_rt",
            ));
        }
    }

    fn ensure_blur_rts(&mut self, target_size: (u32, u32)) {
        let max_dim = self.device.limits().max_texture_dimension_2d;
        let w = (target_size.0 / 2).clamp(320, max_dim.min(1920));
        let h = (target_size.1 / 2).clamp(180, max_dim.min(1080));
        if self.blur_rt_a.width != w || self.blur_rt_a.height != h {
            self.blur_rt_a = create_rt(&self.device, w, h, self.surface_format, "blur_rt_a");
            self.blur_rt_b = create_rt(&self.device, w, h, self.surface_format, "blur_rt_b");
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
            self.ui_compose_rt = Some(create_rt(
                &self.device,
                w,
                h,
                self.surface_format,
                "ui_compose_rt",
            ));
        }
    }

    fn ensure_dissolve_rts(&mut self, need: bool) {
        if !need {
            if self.scene_old_rt.is_some() || self.scene_new_rt.is_some() {
                self.scene_old_rt = None;
                self.scene_new_rt = None;
            }
            return;
        }
        let (w, h) = (self.scene_rt.width, self.scene_rt.height);
        let match_old = self
            .scene_old_rt
            .as_ref()
            .is_some_and(|t| t.width == w && t.height == h);
        if !match_old {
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
        let has_scene = scene.is_some() || video_active;
        let has_masked_backdrop = ui_commands
            .iter()
            .any(|c| matches!(c, UiDrawCommand::MaskedBackdrop { .. }));

        // 预先确保画中画外围底图与 CRT 静态扫描线纹理已加载
        if self.stage_viewport.is_some() {
            if let Some(ref bd_key) = self.stage_backdrop_texture.clone() {
                self.ensure_key_loaded(bd_key, store);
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
        if has_scene {
            self.ensure_scene_rt(target_size);
            let need_dissolve = !video_active
                && scene.is_some_and(|sc| {
                    let fx = sc.transition_effects();
                    fx.has_dissolve
                        || fx.pixel_progress > 0.001
                        || sc.active_transition.as_ref().is_some_and(|t| {
                            matches!(
                                t.kind,
                                saki_scene::TransitionKind::Dissolve { .. }
                                    | saki_scene::TransitionKind::Pixel { .. }
                            )
                        })
                });
            self.ensure_dissolve_rts(need_dissolve);
            self.ensure_scene_filter_rt(active_scene_filter.is_some());
        } else {
            self.ensure_scene_filter_rt(false);
        }
        let need_compose_rt = has_masked_backdrop || crt_active;
        if need_compose_rt {
            self.ensure_ui_compose_rt(target_size);
        }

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
                self.ensure_animated_webp(st, &anim.path);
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
        let elapsed_ms = if self.animated_textures.is_empty() {
            0
        } else {
            self.start_instant.elapsed().as_millis() as u64
        };
        for cmd in ui_commands {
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
            self.encode_scene_pass(&mut encoder, scene, video_active);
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

        // -------- Pass 3: UI + BgVideo + GlitchVideo（CRT 关闭时零额外开销直出 target_view；开启时合入 ui_compose_rt） --------
        let transparent_video_cutscene =
            self.external_video_underlay && video_active && self.video_gpu.is_none();
        self.encode_ui_pass(
            &mut encoder,
            target_view,
            target_size,
            has_scene && !transparent_video_cutscene,
            use_scene_filter_rt,
            transparent_video_cutscene,
            has_masked_backdrop,
            crt_active,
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

        // -------- LRU 显存回收 + wgpu 暂存缓冲非阻塞回收 + macOS 大块空闲堆页归还 --------
        let before_bytes = self.cached_texture_bytes();
        self.evict_textures_over_budget();
        let after_bytes = self.cached_texture_bytes();
        if after_bytes < before_bytes {
            self.bytes_churned_since_trim = self
                .bytes_churned_since_trim
                .saturating_add(before_bytes - after_bytes);
        }
        let _ = self.device.poll(wgpu::PollType::Poll);
        if self.bytes_churned_since_trim >= 96 * 1024 * 1024 {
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
        self.render_frame(
            &rt.view,
            (width, height),
            scene,
            store,
            video_active,
            ui_commands,
        );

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
            TextureKey::AssetThumb { .. } | TextureKey::Named(_) => {
                self.touch_texture(key);
            }
            TextureKey::GlyphAtlas => {}
        }
    }

    fn resolve_view<'a>(&'a self, key: Option<&TextureKey>) -> (&'a wgpu::TextureView, f32) {
        match key {
            Some(TextureKey::GlyphAtlas) => (&self.active_glyph_atlas().view, 1.0),
            Some(k) => {
                if let Some(tex) = self.textures.get(k) {
                    (&tex.view, 1.0)
                } else if let Some(anim) = self.animated_textures.get(k) {
                    let elapsed_ms = self.start_instant.elapsed().as_millis() as u64;
                    (anim.frame_view_at_ms(elapsed_ms), 1.0)
                } else {
                    (&self.white_tex.view, 0.0)
                }
            }
            None => (&self.white_tex.view, 0.0),
        }
    }

    fn resolve_view_at<'a>(
        &'a self,
        key: Option<&TextureKey>,
        elapsed_ms: u64,
    ) -> (&'a wgpu::TextureView, f32) {
        self.resolve_view_timed(key, elapsed_ms, None)
    }

    fn resolve_view_timed<'a>(
        &'a self,
        key: Option<&TextureKey>,
        global_elapsed_ms: u64,
        anim_elapsed_secs: Option<f32>,
    ) -> (&'a wgpu::TextureView, f32) {
        match key {
            Some(TextureKey::GlyphAtlas) => (&self.active_glyph_atlas().view, 1.0),
            Some(k) => {
                if let Some(tex) = self.textures.get(k) {
                    (&tex.view, 1.0)
                } else if let Some(anim) = self.animated_textures.get(k) {
                    let view = if let Some(secs) = anim_elapsed_secs {
                        let ms = (secs.max(0.0) * 1000.0).round() as u64;
                        anim.frame_view_clamped_ms(ms)
                    } else {
                        anim.frame_view_at_ms(global_elapsed_ms)
                    };
                    (view, 1.0)
                } else {
                    (&self.white_tex.view, 0.0)
                }
            }
            None => (&self.white_tex.view, 0.0),
        }
    }

    fn create_screen_bg(&self, width: f32, height: f32) -> wgpu::BindGroup {
        let u = ScreenUniform {
            transform: [1.0 / width.max(1.0), 1.0 / height.max(1.0), 0.0, 0.0],
        };
        let buf = create_uniform_buf(&self.device, &u);
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("screen_bg"),
            layout: &self.screen_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: buf.as_entire_binding(),
            }],
        })
    }

    fn create_screen_bg_for_viewport(&self, vt: ViewportTransform) -> wgpu::BindGroup {
        let u = ScreenUniform {
            transform: vt.uniform_vec4(),
        };
        let buf = create_uniform_buf(&self.device, &u);
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("screen_bg_viewport"),
            layout: &self.screen_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: buf.as_entire_binding(),
            }],
        })
    }

    fn create_quad_bg(
        &self,
        uniform: &QuadUniform,
        primary: &wgpu::TextureView,
        secondary: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        self.create_quad_bg_with_sampler(uniform, primary, secondary, self.default_sampler())
    }

    fn create_dissolve_bg(
        &self,
        uniform: &DissolveUniform,
        from_view: &wgpu::TextureView,
        to_view: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        let buf = create_uniform_buf(&self.device, uniform);
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("dissolve_bg"),
            layout: &self.dissolve_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buf.as_entire_binding(),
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
                    resource: wgpu::BindingResource::Sampler(self.default_sampler()),
                },
            ],
        })
    }

    fn create_quad_bg_with_sampler(
        &self,
        uniform: &QuadUniform,
        primary: &wgpu::TextureView,
        secondary: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        let buf = create_uniform_buf(&self.device, uniform);
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("quad_bg"),
            layout: &self.quad_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(primary),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(secondary),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        })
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
            let (w, h) = self.texture_size(&TextureKey::Asset(p.clone()))?;
            if w == 0 || h == 0 || w > max_dim || h > max_dim {
                return None;
            }
            if base_size.is_none() {
                base_size = Some((w, h));
            }
            key_layers.push((
                TextureKey::Asset(p.clone()),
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
                .map(|l| (l.texture.clone(), l.is_multiply, y_offset_key_bits(l.y_offset)))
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
        if let Some(entry) = self.composites.get_mut(&key) {
            entry.last_used = tick;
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
                self.composites.remove(&oldest_key);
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
        let screen_bg = self.create_screen_bg(base_w as f32, base_h as f32);
        let mut draw_items: Vec<(wgpu::BindGroup, bool)> = Vec::with_capacity(specs.len());
        for spec in specs {
            let (view, has_tex) = self.resolve_view(Some(&spec.texture));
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
            let sampler = if spec.use_nearest || self.nearest_sampling {
                &self.nearest_sampler
            } else {
                &self.linear_sampler
            };
            let bg = self.create_quad_bg_with_sampler(&u, view, &self.white_tex.view, sampler);
            draw_items.push((bg, spec.is_multiply));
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
            rpass.set_bind_group(0, &screen_bg, &[]);
            for (bg, is_mult) in &draw_items {
                if *is_mult {
                    rpass.set_pipeline(&self.quad_pipeline_multiply);
                } else {
                    rpass.set_pipeline(&self.quad_pipeline_alpha);
                }
                rpass.set_bind_group(1, bg, &[]);
                rpass.draw(0..6, 0..1);
            }
        }
        drop(mip0_view);
        if mips > 1 {
            self.generate_mipmaps(encoder, &rt.texture, mips, true);
        }
        self.composites.insert(
            key,
            CachedComposite {
                tex: rt,
                last_used: tick,
            },
        );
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
                let tex_key = TextureKey::Asset(p.clone());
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

    fn resolve_ui_composite_view<'a>(
        &'a self,
        layers: &[UiCompositeLayer],
        elapsed_ms: u64,
    ) -> Option<&'a wgpu::TextureView> {
        let first = layers.first()?;
        if layers.len() == 1 && first.y_offset.abs() <= 1e-5 {
            let (view, has_tex) = self.resolve_view_at(Some(&first.texture), elapsed_ms);
            if has_tex > 0.5 {
                Some(view)
            } else {
                None
            }
        } else {
            let key = Self::ui_composite_key(layers);
            self.composites.get(&key).map(|comp| &comp.tex.view)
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
    ) -> Vec<SceneDrawOp> {
        let mut draw_items: Vec<SceneDrawOp> = Vec::new();
        let [canvas_w, canvas_h] = self.virtual_canvas_size;
        let stage_vp = self.stage_viewport;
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
            let bleed_zoom = if obj.is_scene_bg && sc.mouse_parallax_enabled {
                1.008
            } else {
                1.0
            };
            let parallax_x = if sc.mouse_parallax_enabled {
                -sc.mouse_norm[0] * 18.0 * obj.parallax_depth
            } else {
                0.0
            };
            let parallax_y = if sc.mouse_parallax_enabled {
                -sc.mouse_norm[1] * 10.0 * obj.parallax_depth
            } else {
                0.0
            };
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
                            * sc.camera_zoom
                            * layer_zoom;
                        let scale_y = cover_scale
                            * layer_zoom_val
                            * obj.transform.zoom
                            * obj.transform.yzoom
                            * bleed_zoom
                            * sc.camera_zoom
                            * layer_zoom;
                        let draw_w = src_w * scale_x.abs();
                        let draw_h = src_h * scale_y.abs();
                        let req_dx = (obj.transform.xpos.resolve(sw) - sw * 0.5)
                            + obj.transform.xoffset
                            + parallax_x
                            + shake_x
                            + sc.camera_pan[0]
                            + layer_xoff;
                        let req_dy = (obj.transform.ypos.resolve(sh) - sh * 0.5)
                            + obj.transform.yoffset
                            + parallax_y
                            + shake_y
                            + sc.camera_pan[1]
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
                        * sc.camera_zoom
                        * layer_zoom;
                    let scale_y = fit_scale
                        * layer_zoom_val
                        * obj.transform.zoom
                        * obj.transform.yzoom
                        * bleed_zoom
                        * sc.camera_zoom
                        * layer_zoom;
                    let draw_w = src_w * scale_x.abs();
                    let draw_h = src_h * scale_y.abs();
                    let anchor_x = obj.transform.xanchor.resolve(draw_w);
                    let anchor_y = obj.transform.yanchor.resolve(draw_h);
                    let pos_x = obj.transform.xpos.resolve(canvas_w)
                        + obj.transform.xoffset
                        + parallax_x
                        + shake_x
                        + sc.camera_pan[0]
                        + layer_xoff;
                    let pos_y = obj.transform.ypos.resolve(canvas_h)
                        + obj.transform.yoffset
                        + parallax_y
                        + shake_y
                        + sc.camera_pan[1]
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
         -> Option<(&wgpu::TextureView, f32, f32, [f32; 4], f32, bool)> {
            if let Some((key, w, h, zoom, fit)) = self.can_composite_layers(layers) {
                if let Some(comp) = self.composites.get(&key) {
                    return Some((&comp.tex.view, w as f32, h as f32, [0.0, 0.0, 1.0, 1.0], zoom, fit));
                }
            }
            if layers.len() == 1 {
                let layer = &layers[0];
                if let LayerSource::Image(p) = &layer.source {
                    if layer.blend == BlendMode::Normal
                        && layer.matrixcolor == MatrixColor::default()
                    {
                        let key = TextureKey::Asset(p.clone());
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
                        let (view, has_tex) = self.resolve_view(Some(&key));
                        if has_tex > 0.5 {
                            return Some((view, src_w, src_h, uv_rect, layer.zoom, layer.fit_to_viewport));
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

            let push_single_quad = |view: &wgpu::TextureView,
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
                    color_adj: [mc.brightness, mc.contrast, mc.saturation, has_tex],
                    aux: [anchor_uv[0], anchor_uv[1], obj.transform.rotate, mask_reveal],
                };
                let bg = self.create_quad_bg(&u, view, &self.white_tex.view);
                out.push(SceneDrawOp::Quad { bg, is_mult });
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
                            (Some(TextureKey::Asset(p.clone())), [1.0, 1.0, 1.0, 1.0], false)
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
                    let (view, has_tex) = self.resolve_view(tex_key.as_ref());
                    push_single_quad(
                        view,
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
                    Some((v_from, fw, fh, fuv, fzoom, ffit)),
                    Some((v_to, tw, th, tuv, tzoom, tfit)),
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
                                color_adj: [mc.brightness, mc.contrast, mc.saturation, 1.0],
                                aux: [
                                    to_anchor_uv[0],
                                    to_anchor_uv[1],
                                    obj.transform.rotate,
                                    mask_reveal,
                                ],
                            };
                            let bg = self.create_quad_bg(&u, v_from, v_to);
                            draw_items.push(SceneDrawOp::Quad { bg, is_mult: false });
                        } else {
                            // 异尺寸双图单 Pass 溶解（精准对齐 Assets/shaders/dissolve.frag）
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
                            };
                            let bg = self.create_dissolve_bg(&u, v_from, v_to);
                            draw_items.push(SceneDrawOp::Dissolve(bg));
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

    fn render_draw_items_to_rt(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        label: &str,
        screen_bg: &wgpu::BindGroup,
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
        rpass.set_bind_group(0, screen_bg, &[]);
        for op in draw_items {
            match op {
                SceneDrawOp::Quad { bg, is_mult } => {
                    if *is_mult {
                        rpass.set_pipeline(&self.quad_pipeline_multiply);
                    } else {
                        rpass.set_pipeline(&self.quad_pipeline_alpha);
                    }
                    rpass.set_bind_group(1, bg, &[]);
                    rpass.draw(0..6, 0..1);
                }
                SceneDrawOp::Dissolve(bg) => {
                    rpass.set_pipeline(&self.dissolve_pipeline);
                    rpass.set_bind_group(1, bg, &[]);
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
    ) {
        let [canvas_w, canvas_h] = self.virtual_canvas_size;
        let rt_w = self.scene_rt.width.max(1) as f32;
        let rt_h = self.scene_rt.height.max(1) as f32;
        let inset_px = self.effective_content_top_inset_px(rt_h);
        let content_h = (rt_h - inset_px).max(1.0);
        let scene_vt = self.scene_viewport_transform(self.scene_rt.width, self.scene_rt.height);
        let screen_bg = self.create_screen_bg_for_viewport(scene_vt);
        let full_scene_rect = scene_vt.full_target_virtual_rect();
        let content_virtual_rect = [
            -scene_vt.off_x / scene_vt.scale_x,
            (inset_px - scene_vt.off_y) / scene_vt.scale_y,
            rt_w / scene_vt.scale_x,
            content_h / scene_vt.scale_y,
        ];
        let content_scissor = self.content_scissor_rect(self.scene_rt.width, self.scene_rt.height);
        let stage_scissor = self
            .stage_viewport
            .and_then(|vp| scene_vt.virtual_rect_to_scissor(vp))
            .and_then(|sc| intersect_scissor(sc, content_scissor));
        let effect_rect = self.stage_viewport.unwrap_or(content_virtual_rect);
        let canvas_rect = self
            .stage_viewport
            .unwrap_or([0.0, 0.0, canvas_w, canvas_h]);
        let scene_clear_color = if self.stage_viewport.is_some() {
            self.clear_color
        } else {
            wgpu::Color {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            }
        };

        // 画中画分层（严格对齐 Flutter 11 层 Z-Order）：
        // Layer 1: 全游戏画布外围底图 stage_backdrop_texture（无舞台裁剪）
        // Layer 2: 舞台框裁剪层 bg_draw_items（仅 Background + 背景转场，受 stage_scissor 裁剪）
        // Layer 3: 舞台框白边 stage_border_ops（关闭 stage_scissor，位于背景之上、破框立绘之下）
        // Layer 4: 破框立绘与 CG 层 fg_draw_items（全游戏画布 content_scissor，绝不被舞台框裁切）
        let mut backdrop_op: Option<wgpu::BindGroup> = None;
        let mut bg_draw_items: Vec<SceneDrawOp> = Vec::new();
        let mut stage_border_ops: Vec<wgpu::BindGroup> = Vec::new();
        let mut fg_draw_items: Vec<SceneDrawOp> = Vec::new();
        let mut fade_op: Option<wgpu::BindGroup> = None;

        if !video_active {
            if let Some([sx, sy, sw, sh]) = self.stage_viewport {
                // Layer 1: 外围底图（如 Assets/gui/title_background.png）按 cover 铺满整个游戏内容画布
                if let Some(ref key) = self.stage_backdrop_texture {
                    let (view, has_tex) = self.resolve_view(Some(key));
                    if has_tex > 0.5 {
                        let (tw, th) = self
                            .texture_size(key)
                            .map(|(w, h)| (w as f32, h as f32))
                            .unwrap_or((rt_w, content_h));
                        let xform = compute_cover_uv_xform(tw, th, rt_w, content_h, false);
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
                            color_adj: [0.0, 1.0, 1.0, 1.0],
                            aux: [0.0; 4],
                        };
                        backdrop_op = Some(self.create_quad_bg(&u, view, &self.white_tex.view));
                    }
                }
                // Layer 3: 舞台边框（4 条不重叠边条，彻底避免半透明边框在四角叠加发亮）
                if let Some(border_col) = self.stage_border_color {
                    let bw = self.stage_border_width.min(sw * 0.5).min(sh * 0.5);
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
                                    &self.white_tex.view,
                                    &self.white_tex.view,
                                ));
                            }
                        }
                    }
                }
            }

            if let Some(sc) = scene {
                let fx = sc.transition_effects();
                let from_objs = sc
                    .active_transition
                    .as_ref()
                    .and_then(|t| t.from_layers.as_ref())
                    .and_then(|m| m.get("master"));
                let cur_objs = sc.layers.get("master");
                let is_pixel_transition = fx.pixel_progress > 0.001
                    || sc.active_transition.as_ref().is_some_and(|t| {
                        matches!(t.kind, saki_scene::TransitionKind::Pixel { .. })
                    });
                let is_dissolve_or_pixel = fx.has_dissolve || is_pixel_transition;
                let staged = self.stage_viewport.is_some();
                let bg_filter = if staged { Some(true) } else { None };
                let rt_scissor = if staged {
                    stage_scissor
                } else {
                    Some(content_scissor)
                };

                if is_dissolve_or_pixel
                    && self.scene_old_rt.is_some()
                    && self.scene_new_rt.is_some()
                {
                    // 像素级精确 Dissolve (mode=3) / 两阶段截帧像素化 Pixel (mode=9)：
                    // 舞台模式时仅对舞台背景层做裁剪转场，破框立绘保留在 Layer 4 全画布无裁剪渲染
                    let old_rt = self.scene_old_rt.as_ref().unwrap();
                    let new_rt = self.scene_new_rt.as_ref().unwrap();
                    let old_items = from_objs
                        .map(|o| self.collect_layer_draw_items(o, sc, fx, bg_filter))
                        .unwrap_or_default();
                    let new_items = cur_objs
                        .map(|o| self.collect_layer_draw_items(o, sc, fx, bg_filter))
                        .unwrap_or_default();
                    self.render_draw_items_to_rt(
                        encoder,
                        &old_rt.view,
                        "scene_dissolve_old",
                        &screen_bg,
                        rt_scissor,
                        scene_clear_color,
                        &old_items,
                    );
                    self.render_draw_items_to_rt(
                        encoder,
                        &new_rt.view,
                        "scene_dissolve_new",
                        &screen_bg,
                        rt_scissor,
                        scene_clear_color,
                        &new_items,
                    );
                    let (mode, extra, border_color, aux) = if is_pixel_transition {
                        // 对齐 spec_effects_window.md §3.2 & §4：maxBlockSize = min(96, max(32, shortestSide * 0.12))
                        let [ex, ey, ew, eh] = canvas_rect;
                        let max_bs = (ew.min(eh) * 0.12).clamp(32.0, 96.0);
                        let stage_uv = if self.stage_viewport.is_some() {
                            let (px0, py0) = scene_vt.virtual_to_physical(ex, ey);
                            let (px1, py1) = scene_vt.virtual_to_physical(ex + ew, ey + eh);
                            [
                                (px0 / rt_w).clamp(0.0, 1.0),
                                (py0 / rt_h).clamp(0.0, 1.0),
                                (px1 / rt_w).clamp(0.0, 1.0),
                                (py1 / rt_h).clamp(0.0, 1.0),
                            ]
                        } else {
                            [0.0, (inset_px / rt_h).clamp(0.0, 0.999), 1.0, 1.0]
                        };
                        (9.0, fx.pixel_progress, [ew, eh, max_bs, 0.0], stage_uv)
                    } else {
                        (3.0, fx.dissolve_alpha, [0.0; 4], [0.0; 4])
                    };
                    let u = QuadUniform {
                        rect: full_scene_rect,
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, 1.0],
                        border_color,
                        params: [0.0, 0.0, mode, extra],
                        color_adj: [0.0, 1.0, 1.0, 1.0],
                        aux,
                    };
                    let smp = if is_pixel_transition {
                        &self.nearest_sampler
                    } else {
                        self.default_sampler()
                    };
                    bg_draw_items.push(SceneDrawOp::Quad {
                        bg: self.create_quad_bg_with_sampler(&u, &old_rt.view, &new_rt.view, smp),
                        is_mult: false,
                    });
                    if staged {
                        let fg_objs = if is_pixel_transition && fx.pixel_progress <= 0.5 {
                            from_objs
                        } else {
                            cur_objs
                        };
                        if let Some(objs) = fg_objs {
                            fg_draw_items
                                .extend(self.collect_layer_draw_items(objs, sc, fx, Some(false)));
                        }
                    }
                } else if fx.render_old_scene_only {
                    if let Some(objs) = from_objs {
                        bg_draw_items
                            .extend(self.collect_layer_draw_items(objs, sc, fx, bg_filter));
                        if staged {
                            fg_draw_items
                                .extend(self.collect_layer_draw_items(objs, sc, fx, Some(false)));
                        }
                    }
                } else if let Some(objs) = cur_objs {
                    bg_draw_items.extend(self.collect_layer_draw_items(objs, sc, fx, bg_filter));
                    if staged {
                        fg_draw_items
                            .extend(self.collect_layer_draw_items(objs, sc, fx, Some(false)));
                    }
                }

                // 全局 Fade / Flash 叠加
                if fx.fade_color[3] > 0.005 {
                    let u = QuadUniform {
                        rect: effect_rect,
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: fx.fade_color,
                        border_color: [0.0; 4],
                        params: [0.0; 4],
                        color_adj: [0.0, 1.0, 1.0, 0.0],
                        aux: [0.0; 4],
                    };
                    fade_op = Some(self.create_quad_bg(
                        &u,
                        &self.white_tex.view,
                        &self.white_tex.view,
                    ));
                }
            }
        }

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
                    let buf = create_uniform_buf(&self.device, &u);
                    Some(self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("cinematic_nv12_bg"),
                        layout: &self.cinematic_bgl,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: buf.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::TextureView(&cv_gpu.y_view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: wgpu::BindingResource::TextureView(&cv_gpu.uv_view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 3,
                                resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                            },
                        ],
                    }))
                })
            } else {
                None
            }
        } else {
            None
        };

        // 叠在后期视频滤镜之上的游戏内特效（squint 羽化黑条、outfit_panel 服饰特写条、body_jolt 深红暗角闪光、anime、wipe、blink）
        enum PostFxOp {
            Draw(wgpu::BindGroup),
            Scissor([u32; 4]),
        }
        let default_scissor = content_scissor;
        let mut post_fx_ops: Vec<PostFxOp> = Vec::new();
        if !video_active {
            if let Some(sc) = scene {
                let fx = sc.transition_effects();
                // 1. `squint` 上下羽化眯眼黑幕（z-index 35）
                if fx.squint_alpha > 0.005 && fx.squint_progress > 0.005 {
                    let [cx0, cy0, cw, ch] = canvas_rect;
                    let band = ch / 3.0;
                    let feather = (band * 0.48)
                        .min(ch * 0.14)
                        .min(fx.squint_feather_px.max(12.0));
                    let top_y = cy0 - band + band * fx.squint_progress;
                    let bottom_y = cy0 + ch - band * fx.squint_progress;
                    let a = fx.squint_alpha.clamp(0.0, 1.0);

                    let top_solid_h = (top_y + band - feather - cy0).max(0.0);
                    if top_solid_h > 0.5 {
                        let u = QuadUniform {
                            rect: [cx0, cy0, cw, top_solid_h],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [0.0, 0.0, 0.0, a],
                            border_color: [0.0; 4],
                            params: [0.0; 4],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        };
                        post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                            &u,
                            &self.white_tex.view,
                            &self.white_tex.view,
                        )));
                    }
                    let u_top_grad = QuadUniform {
                        rect: [cx0, top_y + band - feather, cw, feather + 1.0],
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: [0.0, 0.0, 0.0, a],
                        border_color: [0.0, 0.0, 0.0, 0.0],
                        params: [0.0, 0.0, 5.0, 0.0],
                        color_adj: [0.0, 1.0, 1.0, 0.0],
                        aux: [0.0; 4],
                    };
                    post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                        &u_top_grad,
                        &self.white_tex.view,
                        &self.white_tex.view,
                    )));

                    let u_bot_grad = QuadUniform {
                        rect: [cx0, bottom_y, cw, feather + 1.0],
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: [0.0, 0.0, 0.0, 0.0],
                        border_color: [0.0, 0.0, 0.0, a],
                        params: [0.0, 0.0, 5.0, 0.0],
                        color_adj: [0.0, 1.0, 1.0, 0.0],
                        aux: [0.0; 4],
                    };
                    post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                        &u_bot_grad,
                        &self.white_tex.view,
                        &self.white_tex.view,
                    )));
                    let bot_solid_y = bottom_y + feather;
                    let bot_solid_h = (cy0 + ch - bot_solid_y).max(0.0);
                    if bot_solid_h > 0.5 {
                        let u = QuadUniform {
                            rect: [cx0, bot_solid_y, cw, bot_solid_h],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [0.0, 0.0, 0.0, a],
                            border_color: [0.0; 4],
                            params: [0.0; 4],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        };
                        post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                            &u,
                            &self.white_tex.view,
                            &self.white_tex.view,
                        )));
                    }
                }

                // 2. 角色服饰特写条 (outfit_panel, z-index 35-36)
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
                        post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                            &u_scrim,
                            &self.white_tex.view,
                            &self.white_tex.view,
                        )));

                        let strip_y = op.top + (1.0 - a) * 10.0;
                        let strip_h = op.height;
                        let rt_w = self.scene_rt.width.max(1);
                        let clip = scene_vt
                            .virtual_rect_to_scissor([0.0, strip_y, canvas_w, strip_h])
                            .unwrap_or([0, 0, 0, 0]);
                        post_fx_ops.push(PostFxOp::Scissor([0, clip[1], rt_w, clip[3]]));

                        let bg_key = TextureKey::Asset(op.background.clone());
                        let (bg_view, bg_has) = self.resolve_view(Some(&bg_key));
                        let u_bg = QuadUniform {
                            rect: [-48.0, strip_y - 48.0, canvas_w + 96.0, strip_h + 96.0],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, a],
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 7.0, 0.012],
                            color_adj: [-0.14, 1.0, 1.08, bg_has],
                            aux: [0.0; 4],
                        };
                        post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg_with_sampler(
                            &u_bg,
                            bg_view,
                            &self.white_tex.view,
                            &self.linear_sampler,
                        )));

                        let u_shade_top = QuadUniform {
                            rect: [0.0, strip_y, canvas_w, strip_h * 0.45],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [0.0, 0.0, 0.0, 0.72 * a],
                            border_color: [0.0, 0.0, 0.0, 0.18 * a],
                            params: [0.0, 0.0, 5.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        };
                        post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                            &u_shade_top,
                            &self.white_tex.view,
                            &self.white_tex.view,
                        )));
                        let u_shade_bot = QuadUniform {
                            rect: [0.0, strip_y + strip_h * 0.55, canvas_w, strip_h * 0.45],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [0.0, 0.0, 0.0, 0.20 * a],
                            border_color: [0.0, 0.0, 0.0, 0.76 * a],
                            params: [0.0, 0.0, 5.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                            aux: [0.0; 4],
                        };
                        post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                            &u_shade_bot,
                            &self.white_tex.view,
                            &self.white_tex.view,
                        )));

                        let comp_key = CompositeKey {
                            layers: op
                                .layers
                                .iter()
                                .map(|p| (TextureKey::Asset(p.clone()), false, 0u32))
                                .collect(),
                        };
                        let char_w = op.character_width;
                        let char_x = (canvas_w - char_w) * 0.5;
                        let char_y = strip_y + op.current_y;
                        if let Some(comp) = self.composites.get(&comp_key) {
                            let aspect =
                                (comp.tex.height.max(1) as f32) / (comp.tex.width.max(1) as f32);
                            let char_h = char_w * aspect;
                            let u_ch = QuadUniform {
                                rect: [char_x, char_y, char_w, char_h],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [1.0, 1.0, 1.0, a],
                                border_color: [0.0; 4],
                                params: [0.0; 4],
                                color_adj: [0.0, 1.0, 1.0, 1.0],
                                aux: [0.0; 4],
                            };
                            post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                &u_ch,
                                &comp.tex.view,
                                &self.white_tex.view,
                            )));
                        } else {
                            for p in &op.layers {
                                let k = TextureKey::Asset(p.clone());
                                let (sw, sh) = self
                                    .texture_size(&k)
                                    .map(|(w, h)| (w as f32, h as f32))
                                    .unwrap_or((2062.0, 3998.0));
                                let char_h = char_w * (sh / sw.max(1.0));
                                let (view, has_tex) = self.resolve_view(Some(&k));
                                let u_ch = QuadUniform {
                                    rect: [char_x, char_y, char_w, char_h],
                                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                                    color: [1.0, 1.0, 1.0, a],
                                    border_color: [0.0; 4],
                                    params: [0.0; 4],
                                    color_adj: [0.0, 1.0, 1.0, has_tex],
                                    aux: [0.0; 4],
                                };
                                post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                    &u_ch,
                                    view,
                                    &self.white_tex.view,
                                )));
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
                            post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                &u_rule,
                                &self.white_tex.view,
                                &self.white_tex.view,
                            )));
                        }
                    }
                }

                // 3. `body_jolt` 深红暗角闪光
                if fx.jolt_flash > 0.005 {
                    let u_jolt = QuadUniform {
                        rect: canvas_rect,
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: [0.36, 0.02, 0.02, fx.jolt_flash.clamp(0.0, 0.8)],
                        border_color: [0.0; 4],
                        params: [0.0, 0.0, 6.0, 0.0],
                        color_adj: [0.0, 1.0, 1.0, 0.0],
                        aux: [0.0; 4],
                    };
                    post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                        &u_jolt,
                        &self.white_tex.view,
                        &self.white_tex.view,
                    )));
                }

                // 4. SKS `anime` 全屏 WebP 动图叠加层
                if let Some(anim) = &sc.anime_overlay {
                    if let Some(cache) = self.animated_webps.get(&anim.path) {
                        if !cache.frames.is_empty() {
                            let sample_t = if anim.looping {
                                anim.elapsed % cache.total_duration
                            } else {
                                anim.elapsed
                            };
                            let frame_tex = if !anim.looping
                                && !anim.keep
                                && anim.elapsed > cache.total_duration
                            {
                                None
                            } else {
                                let idx = cache
                                    .frames
                                    .iter()
                                    .position(|(_, end_t)| sample_t <= *end_t)
                                    .unwrap_or(cache.frames.len() - 1);
                                Some(&cache.frames[idx].0)
                            };
                            if let Some(tex) = frame_tex {
                                let u_anim = QuadUniform {
                                    rect: canvas_rect,
                                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                                    color: [1.0, 1.0, 1.0, 1.0],
                                    border_color: [0.0; 4],
                                    params: [0.0; 4],
                                    color_adj: [0.0, 1.0, 1.0, 1.0],
                                    aux: [0.0; 4],
                                };
                                post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                    &u_anim,
                                    &tex.view,
                                    &self.white_tex.view,
                                )));
                            }
                        }
                    }
                }

                // 注：SKS `fx` 场景滤镜（dreamy / blur / nostalgic / snowmosaic）现已升级为
                // Pass 2 的全屏着色器后处理 `encode_scene_filter_pass`（精准作用于 `scene_rt`）。

                // 5. SKS `with wipe` 旋转扇形擦除
                if fx.wipe_progress > 0.001 && fx.wipe_progress < 0.999 {
                    let u_wipe = QuadUniform {
                        rect: effect_rect,
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: [0.0, 0.0, 0.0, 1.0],
                        border_color: [0.0; 4],
                        params: [0.0, 0.0, 8.0, fx.wipe_progress],
                        color_adj: [0.0, 1.0, 1.0, 0.0],
                        aux: [0.0; 4],
                    };
                    post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                        &u_wipe,
                        &self.white_tex.view,
                        &self.white_tex.view,
                    )));
                }

                // 6. SKS `with blink` / `eyeopen` 双段睁眼转场（位于 Scene Pass 内不遮挡 UI）
                if fx.blink_progress > 0.001 && fx.blink_progress < 0.999 {
                    let p = fx.blink_progress.clamp(0.0, 1.0);
                    let [fx0, fy0, fw, fh] = effect_rect;
                    if p <= 0.5 {
                        let t = (p / 0.5).clamp(0.0, 1.0);
                        let ease_in = t * t * (1.26 - 0.26 * t);
                        if ease_in > 0.002 {
                            let u = QuadUniform {
                                rect: [fx0, fy0, fw, fh],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [0.0, 0.0, 0.0, ease_in.clamp(0.0, 1.0)],
                                border_color: [0.0; 4],
                                params: [0.0; 4],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            };
                            post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                &u,
                                &self.white_tex.view,
                                &self.white_tex.view,
                            )));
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
                            let u = QuadUniform {
                                rect: [fx0, fy0, fw, top_solid],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [0.0, 0.0, 0.0, 1.0],
                                border_color: [0.0; 4],
                                params: [0.0; 4],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            };
                            post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                &u,
                                &self.white_tex.view,
                                &self.white_tex.view,
                            )));
                        }
                        if feather > 0.5 {
                            let u_tg = QuadUniform {
                                rect: [fx0, fy0 + top_solid, fw, feather + 1.0],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [0.0, 0.0, 0.0, 1.0],
                                border_color: [0.0, 0.0, 0.0, 0.0],
                                params: [0.0, 0.0, 5.0, 0.0],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            };
                            post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                &u_tg,
                                &self.white_tex.view,
                                &self.white_tex.view,
                            )));
                            let bot_y = fy0 + fh - half_h;
                            let u_bg = QuadUniform {
                                rect: [fx0, bot_y, fw, feather + 1.0],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [0.0, 0.0, 0.0, 0.0],
                                border_color: [0.0, 0.0, 0.0, 1.0],
                                params: [0.0, 0.0, 5.0, 0.0],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            };
                            post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                &u_bg,
                                &self.white_tex.view,
                                &self.white_tex.view,
                            )));
                        }
                        let bot_solid_y = fy0 + fh - top_solid;
                        if top_solid > 0.5 {
                            let u = QuadUniform {
                                rect: [fx0, bot_solid_y, fw, top_solid],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [0.0, 0.0, 0.0, 1.0],
                                border_color: [0.0; 4],
                                params: [0.0; 4],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
                                aux: [0.0; 4],
                            };
                            post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                &u,
                                &self.white_tex.view,
                                &self.white_tex.view,
                            )));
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

        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("scene_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &self.scene_rt.view,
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

        rpass.set_bind_group(0, &screen_bg, &[]);

        // Layer 1: 画中画外围全画布底图（不施加 stage_scissor）
        if let Some(ref bbg) = backdrop_op {
            rpass.set_scissor_rect(
                content_scissor[0],
                content_scissor[1],
                content_scissor[2],
                content_scissor[3],
            );
            rpass.set_pipeline(&self.quad_pipeline_alpha);
            rpass.set_bind_group(1, bbg, &[]);
            rpass.draw(0..6, 0..1);
        }

        // Layer 2: 舞台背景（或非舞台模式下的全场景）
        let bg_scissor = if self.stage_viewport.is_some() {
            stage_scissor
        } else {
            Some(content_scissor)
        };
        if let Some(sc) = bg_scissor {
            rpass.set_scissor_rect(sc[0], sc[1], sc[2], sc[3]);
            for op in &bg_draw_items {
                match op {
                    SceneDrawOp::Quad { bg, is_mult } => {
                        if *is_mult {
                            rpass.set_pipeline(&self.quad_pipeline_multiply);
                        } else {
                            rpass.set_pipeline(&self.quad_pipeline_alpha);
                        }
                        rpass.set_bind_group(1, bg, &[]);
                        rpass.draw(0..6, 0..1);
                    }
                    SceneDrawOp::Dissolve(bg) => {
                        rpass.set_pipeline(&self.dissolve_pipeline);
                        rpass.set_bind_group(1, bg, &[]);
                        rpass.draw(0..6, 0..1);
                    }
                }
            }
        }

        // Layer 3: 舞台白边（关闭 stage_scissor，位于背景之上、破框立绘之下）
        rpass.set_scissor_rect(
            content_scissor[0],
            content_scissor[1],
            content_scissor[2],
            content_scissor[3],
        );
        if !stage_border_ops.is_empty() {
            rpass.set_pipeline(&self.quad_pipeline_alpha);
            for bg in &stage_border_ops {
                rpass.set_bind_group(1, bg, &[]);
                rpass.draw(0..6, 0..1);
            }
        }

        // Layer 4: 破框角色立绘与全屏 CG（全游戏画布 content_scissor，绝不被舞台框裁切）
        for op in &fg_draw_items {
            match op {
                SceneDrawOp::Quad { bg, is_mult } => {
                    if *is_mult {
                        rpass.set_pipeline(&self.quad_pipeline_multiply);
                    } else {
                        rpass.set_pipeline(&self.quad_pipeline_alpha);
                    }
                    rpass.set_bind_group(1, bg, &[]);
                    rpass.draw(0..6, 0..1);
                }
                SceneDrawOp::Dissolve(bg) => {
                    rpass.set_pipeline(&self.dissolve_pipeline);
                    rpass.set_bind_group(1, bg, &[]);
                    rpass.draw(0..6, 0..1);
                }
            }
        }

        if let Some(ref fbg) = fade_op {
            if let Some(sc) = bg_scissor {
                rpass.set_scissor_rect(sc[0], sc[1], sc[2], sc[3]);
                rpass.set_pipeline(&self.quad_pipeline_alpha);
                rpass.set_bind_group(1, fbg, &[]);
                rpass.draw(0..6, 0..1);
                rpass.set_scissor_rect(
                    content_scissor[0],
                    content_scissor[1],
                    content_scissor[2],
                    content_scissor[3],
                );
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

        if !post_fx_ops.is_empty() {
            rpass.set_pipeline(&self.quad_pipeline_alpha);
            rpass.set_bind_group(0, &screen_bg, &[]);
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
                    PostFxOp::Draw(bg) => {
                        rpass.set_bind_group(1, bg, &[]);
                        rpass.draw(0..6, 0..1);
                    }
                }
            }
        }
    }

    fn encode_scene_gaussian_blur(&self, encoder: &mut wgpu::CommandEncoder, sigma: f32) {
        let bw = self.blur_rt_a.width.max(1) as f32;
        let bh = self.blur_rt_a.height.max(1) as f32;
        let sw = self.scene_rt.width.max(1) as f32;
        let sh = self.scene_rt.height.max(1) as f32;
        // 将目标逻辑 sigma 换算为半分辨率模糊 RT 上的 9-tap 高斯步长（两轮 H+V 乒乓彻底消除重影与环纹）
        let scaled_sigma = (sigma.max(0.25) * (bw / sw)).clamp(0.35, 16.0);
        let step1 = (scaled_sigma / 2.2).max(0.4);
        let step2 = (scaled_sigma / 1.4).max(0.6);
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.gaussian_blur_pipeline,
            &self.scene_rt.view,
            &self.blur_rt_a.view,
            [1.0 / bw, 0.0, step1, 0.0],
        );
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.gaussian_blur_pipeline,
            &self.blur_rt_a.view,
            &self.blur_rt_b.view,
            [0.0, 1.0 / bh, step1, 0.0],
        );
        if sigma > 2.5 {
            self.encode_blur_fullscreen_pass(
                encoder,
                &self.gaussian_blur_pipeline,
                &self.blur_rt_b.view,
                &self.blur_rt_a.view,
                [1.0 / bw, 0.0, step2, 0.0],
            );
            self.encode_blur_fullscreen_pass(
                encoder,
                &self.gaussian_blur_pipeline,
                &self.blur_rt_a.view,
                &self.blur_rt_b.view,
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
        let Some(dst_rt) = self.scene_filter_rt.as_ref() else {
            return;
        };
        let [canvas_w, canvas_h] = self.virtual_canvas_size;
        let rt_h = self.scene_rt.height.max(1) as f32;
        let inset_px = self.effective_content_top_inset_px(rt_h);
        let inset_uv = (inset_px / rt_h).clamp(0.0, 0.999);
        let content_scissor = self.content_scissor_rect(self.scene_rt.width, self.scene_rt.height);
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
        let blur_view = match flt.kind {
            saki_scene::SceneFilterKind::Blur | saki_scene::SceneFilterKind::SnowMosaic => {
                &self.blur_rt_b.view
            }
            _ => &self.scene_rt.view,
        };
        let u = SceneFilterUniform {
            params0: [kind_f, intensity.clamp(0.0, 1.0), phase, has_custom],
            params1: [area_w, area_h, uv_min[0], uv_min[1]],
            params2: [uv_max[0], uv_max[1], 0.0, 0.0],
            custom_color: custom_col,
        };
        let buf = create_uniform_buf(&self.device, &u);
        let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("scene_filter_bg"),
            layout: &self.scene_filter_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&self.scene_rt.view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(blur_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                },
            ],
        });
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

        let (dyn_y_view, dyn_uv_view, dyn_is_rgba, dyn_uv_xform) = match self.crt_video_gpu.as_ref()
        {
            Some(VideoSlotGpu::Nv12(v)) => {
                // Packed-Alpha-Right：逻辑内容宽度为原始视频宽度的一半 (e.g. 1708/2 = 854 x 480)
                let logical_w = (v.width as f32 * 0.5).max(1.0);
                let logical_h = v.height.max(1) as f32;
                (
                    &v.y_view,
                    &v.uv_view,
                    0.0,
                    compute_cover_uv_xform(logical_w, logical_h, tw, content_h, false),
                )
            }
            Some(VideoSlotGpu::Rgba(t)) => {
                let logical_w = (t.width as f32 * 0.5).max(1.0);
                let logical_h = t.height.max(1) as f32;
                (
                    &t.view,
                    &self.white_tex.view,
                    1.0,
                    compute_cover_uv_xform(logical_w, logical_h, tw, content_h, false),
                )
            }
            None => (
                &self.white_tex.view,
                &self.white_tex.view,
                1.0,
                [1.0, 1.0, 0.0, 0.0],
            ),
        };

        let (stat_view, stat_uv_xform) =
            if let Some(ref key) = self.crt_overlay.static_texture {
                let (v, has) = self.resolve_view(Some(key));
                if has > 0.5 {
                    let (sw, sh) = self
                        .texture_size(key)
                        .map(|(w, h)| (w as f32, h as f32))
                        .unwrap_or((tw, content_h));
                    (v, compute_cover_uv_xform(sw, sh, tw, content_h, false))
                } else {
                    (&self.white_tex.view, [1.0, 1.0, 0.0, 0.0])
                }
            } else {
                (&self.white_tex.view, [1.0, 1.0, 0.0, 0.0])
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
        let buf = create_uniform_buf(&self.device, &u);
        let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("crt_overlay_bg"),
            layout: &self.crt_overlay_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&compose_rt.view),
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
                    resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                },
            ],
        });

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
        src_view: &wgpu::TextureView,
        dst_view: &wgpu::TextureView,
        offset: [f32; 4],
    ) {
        let u = BlurUniform {
            texel_offset: offset,
        };
        let buf = create_uniform_buf(&self.device, &u);
        let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("blur_bg"),
            layout: &self.blur_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(src_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                },
            ],
        });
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
        rpass.set_bind_group(0, &bg, &[]);
        rpass.draw(0..3, 0..1);
    }

    fn encode_kawase_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        src_view: &wgpu::TextureView,
        dst_view: &wgpu::TextureView,
        radius: f32,
    ) {
        let bw = self.blur_rt_a.width.max(1) as f32;
        let bh = self.blur_rt_a.height.max(1) as f32;
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.blur_pipeline,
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
        elapsed_ms: u64,
    ) {
        if blur_uv <= 0.0005 {
            return;
        }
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
        let (src_view, has_tex) = self.resolve_view_at(Some(texture), elapsed_ms);
        if has_tex <= 0.5 {
            return;
        }

        let strength = (blur_uv / 0.045).clamp(0.0, 1.5);
        let sigma = (strength * 7.5).max(0.4);
        let (rw, rh) = (960.0_f32, 540.0_f32);

        // 两轮 H+V 可分离 9-tap 高斯乒乓模糊，消除单 Pass 径向采样环状伪影
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.gaussian_blur_pipeline,
            src_view,
            &self.gaussian_blur_rt_a.view,
            [(sigma * 0.55) / rw, 0.0, 1.0, 0.0],
        );
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.gaussian_blur_pipeline,
            &self.gaussian_blur_rt_a.view,
            &self.gaussian_blur_rt_b.view,
            [0.0, (sigma * 0.55) / rh, 1.0, 0.0],
        );
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.gaussian_blur_pipeline,
            &self.gaussian_blur_rt_b.view,
            &self.gaussian_blur_rt_a.view,
            [(sigma * 1.15) / rw, 0.0, 1.0, 0.0],
        );
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.gaussian_blur_pipeline,
            &self.gaussian_blur_rt_a.view,
            &self.gaussian_blur_rt_b.view,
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
        has_scene: bool,
        use_scene_filter_rt: bool,
        transparent_clear: bool,
        has_masked_backdrop: bool,
        crt_active: bool,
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
        let screen_u = ScreenUniform {
            transform: ui_vt.uniform_vec4(),
        };
        self.queue
            .write_buffer(&self.ui_screen_buf, 0, bytemuck::bytes_of(&screen_u));
        let full_target_rect = ui_vt.full_target_virtual_rect();
        let mut video_screen_bg: Option<wgpu::BindGroup> = None;

        // 预构建批量实例化数组与去重后的材质 BindGroup（将数千次逐字/逐矩形 Draw Call 合并为数十次！）
        enum UiBatchOp {
            DrawInstanced {
                pipe: u8, // 0=alpha, 1=multiply, 3=clear
                bg_idx: usize,
                start: u32,
                end: u32,
            },
            DrawVideoRect {
                bg: wgpu::BindGroup,
                use_ui_screen: bool,
            },
            DrawGlitchFullscreen(wgpu::BindGroup),
            Scissor([u32; 4]),
            FlushAndBlur,
        }

        let mut instances: Vec<QuadUniform> = Vec::with_capacity(ui_commands.len() * 2 + 16);
        let mut ops: Vec<UiBatchOp> = Vec::with_capacity(64);
        let mut tex_bgs: Vec<wgpu::BindGroup> = Vec::with_capacity(32);
        let mut tex_bg_map: HashMap<(usize, usize, u8), usize> = HashMap::with_capacity(32);

        let get_or_create_bg = |device: &wgpu::Device,
                                bgl: &wgpu::BindGroupLayout,
                                linear_smp: &wgpu::Sampler,
                                nearest_smp: &wgpu::Sampler,
                                tex_bgs: &mut Vec<wgpu::BindGroup>,
                                tex_bg_map: &mut HashMap<(usize, usize, u8), usize>,
                                primary: &wgpu::TextureView,
                                secondary: &wgpu::TextureView,
                                use_nearest: bool|
         -> usize {
            let key = (
                primary as *const wgpu::TextureView as usize,
                secondary as *const wgpu::TextureView as usize,
                u8::from(use_nearest),
            );
            if let Some(&idx) = tex_bg_map.get(&key) {
                return idx;
            }
            let smp = if use_nearest { nearest_smp } else { linear_smp };
            let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("quad_inst_tex_bg"),
                layout: bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(primary),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(secondary),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(smp),
                    },
                ],
            });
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

        // 构造故障黑底抠像全屏 BindGroup 的辅助闭包
        let build_glitch_bg = |slot: &VideoSlotGpu, dst_w: f32, dst_h: f32, opacity: f32| {
            let (vw, vh) = slot.dimensions();
            let uv_xform = compute_cover_uv_xform(vw as f32, vh as f32, dst_w, dst_h, false);
            let u = GlitchVideoUniform {
                uv_xform,
                params: [opacity.clamp(0.0, 1.0), if slot.is_rgba() { 1.0 } else { 0.0 }, 0.0, 0.0],
                color_params: video_color_params(slot.color_info()),
            };
            let buf = create_uniform_buf(&self.device, &u);
            let (y_view, uv_view) = match slot {
                VideoSlotGpu::Nv12(v) => (&v.y_view, &v.uv_view),
                VideoSlotGpu::Rgba(t) => (&t.view, &self.white_tex.view),
            };
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("glitch_video_bg"),
                layout: &self.glitch_video_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: buf.as_entire_binding(),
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
                        resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                    },
                ],
            })
        };

        // 绘制背景视频槽（bg_video）到指定矩形的辅助闭包（支持 NV12 与 RGBA8）
        let push_bg_video_rect = |rect: [f32; 4],
                                  alpha: f32,
                                  cover: bool,
                                  instances: &mut Vec<QuadUniform>,
                                  ops: &mut Vec<UiBatchOp>,
                                  tex_bgs: &mut Vec<wgpu::BindGroup>,
                                  tex_bg_map: &mut HashMap<(usize, usize, u8), usize>| {
            let Some(slot) = self.bg_video_gpu.as_ref() else {
                return;
            };
            let (vw, vh) = slot.dimensions();
            let (draw_rect, uv_rect) = if cover {
                // Alignment.topLeft cover 裁切（对齐主菜单 mainbackground_combined.mp4）
                let xform = compute_cover_uv_xform(vw as f32, vh as f32, rect[2], rect[3], true);
                (rect, [xform[2], xform[3], xform[2] + xform[0], xform[3] + xform[1]])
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
                    let buf = create_uniform_buf(&self.device, &u);
                    let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("bg_video_nv12_bg"),
                        layout: &self.nv12_rect_bgl,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: buf.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::TextureView(&vg.y_view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: wgpu::BindingResource::TextureView(&vg.uv_view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 3,
                                resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                            },
                        ],
                    });
                    ops.push(UiBatchOp::DrawVideoRect {
                        bg,
                        use_ui_screen: true,
                    });
                }
                VideoSlotGpu::Rgba(tex) => {
                    let bg_idx = get_or_create_bg(
                        &self.device,
                        &self.quad_inst_bgl,
                        &self.linear_sampler,
                        &self.nearest_sampler,
                        tex_bgs,
                        tex_bg_map,
                        &tex.view,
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
            let scene_view = if use_scene_filter_rt {
                self.scene_filter_rt
                    .as_ref()
                    .map(|t| &t.view)
                    .unwrap_or(&self.scene_rt.view)
            } else {
                &self.scene_rt.view
            };
            let bg_idx = get_or_create_bg(
                &self.device,
                &self.quad_inst_bgl,
                &self.linear_sampler,
                &self.nearest_sampler,
                &mut tex_bgs,
                &mut tex_bg_map,
                scene_view,
                &self.white_tex.view,
                default_nearest,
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

        let mut clip_stack: Vec<[u32; 4]> = vec![content_scissor];
        let mut emitted_scissor: [u32; 4] = content_scissor;

        // 纯色/梯度/粒子实例不采样贴图，默认共用字形图集 BindGroup（nearest），
        // 让交替绘制的“按钮底色 + 按钮文字 + 边框 + 编辑器代码高亮”合并为极少次 GPU Instanced Draw Call！
        let solid_shared_bg = get_or_create_bg(
            &self.device,
            &self.quad_inst_bgl,
            &self.linear_sampler,
            &self.nearest_sampler,
            &mut tex_bgs,
            &mut tex_bg_map,
            &self.active_glyph_atlas().view,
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
                | UiDrawCommand::StyledQuad { .. } => {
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
                            )
                        }
                        _ => unreachable!(),
                    };
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let (view, has_tex) =
                        self.resolve_view_timed(texture, elapsed_ms, anim_elapsed_secs);
                    let bg_idx = if has_tex < 0.5 {
                        solid_shared_bg
                    } else {
                        get_or_create_bg(
                            &self.device,
                            &self.quad_inst_bgl,
                            &self.linear_sampler,
                            &self.nearest_sampler,
                            &mut tex_bgs,
                            &mut tex_bg_map,
                            view,
                            &self.white_tex.view,
                            use_nearest,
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
                            color_adj: [0.0, 1.0, 1.0, has_tex],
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
                    let (view, has_tex) = self.resolve_view_at(Some(texture), elapsed_ms);
                    let (sw, sh) = self
                        .texture_size(texture)
                        .map(|(w, h)| (w as f32, h as f32))
                        .unwrap_or((64.0, 64.0));
                    let bg_idx = if has_tex < 0.5 {
                        solid_shared_bg
                    } else {
                        get_or_create_bg(
                            &self.device,
                            &self.quad_inst_bgl,
                            &self.linear_sampler,
                            &self.nearest_sampler,
                            &mut tex_bgs,
                            &mut tex_bg_map,
                            view,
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
                    let (view, has_tex) = self.resolve_view_at(Some(texture), elapsed_ms);
                    if has_tex <= 0.5 {
                        continue;
                    }
                    let bg_idx = get_or_create_bg(
                        &self.device,
                        &self.quad_inst_bgl,
                        &self.linear_sampler,
                        &self.nearest_sampler,
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        view,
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
                    let (va, _) = self.resolve_view_at(Some(tex_a), elapsed_ms);
                    let (vb, _) = self.resolve_view_at(Some(tex_b), elapsed_ms);
                    let bg_idx = get_or_create_bg(
                        &self.device,
                        &self.quad_inst_bgl,
                        &self.linear_sampler,
                        &self.nearest_sampler,
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        va,
                        vb,
                        default_nearest,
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
                            color_adj: [0.0, 1.0, 1.0, 1.0],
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
                } => {
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    ops.push(UiBatchOp::FlushAndBlur);
                    let (mask_view, has_mask) = self.resolve_view_at(mask_tex.as_ref(), elapsed_ms);
                    let bg_idx = get_or_create_bg(
                        &self.device,
                        &self.quad_inst_bgl,
                        &self.linear_sampler,
                        &self.nearest_sampler,
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        &self.blur_rt_b.view,
                        mask_view,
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
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::GlyphRun { glyphs } => {
                    if glyphs.is_empty() {
                        continue;
                    }
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let atlas_view = &self.active_glyph_atlas().view;
                    let mut bg_linear: Option<usize> = None;
                    for g in glyphs {
                        let bg_idx = if g.blur.abs() <= 0.01 {
                            solid_shared_bg
                        } else {
                            *bg_linear.get_or_insert_with(|| {
                                get_or_create_bg(
                                    &self.device,
                                    &self.quad_inst_bgl,
                                    &self.linear_sampler,
                                    &self.nearest_sampler,
                                    &mut tex_bgs,
                                    &mut tex_bg_map,
                                    atlas_view,
                                    &self.white_tex.view,
                                    false,
                                )
                            })
                        };
                        push_inst(
                            &mut instances,
                            &mut ops,
                            0,
                            bg_idx,
                            QuadUniform {
                                rect: g.rect,
                                uv_rect: g.uv,
                                color: g.color,
                                // mode=1 下 border_color 携带单字形图集 UV 边界，供 9-tap 柔光防邻字渗色
                                border_color: g.uv,
                                params: [0.0, 0.0, 1.0, g.blur],
                                color_adj: [0.0, 1.0, 1.0, 1.0],
                                aux: [0.0; 4],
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
                        && self
                            .gaussian_blur_cache_key
                            .as_ref()
                            .is_some_and(|(k, b)| k == texture && *b == bucket);
                    let (view, mode, extra, has_tex) = if use_gaussian_cache {
                        (&self.gaussian_blur_rt_b.view, 0.0, 0.0, 1.0)
                    } else {
                        let (v, ht) = self.resolve_view_at(Some(texture), elapsed_ms);
                        (v, 7.0, *blur_uv, ht)
                    };
                    let bg_idx = get_or_create_bg(
                        &self.device,
                        &self.quad_inst_bgl,
                        &self.linear_sampler,
                        &self.nearest_sampler,
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        view,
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
                    if layers.len() >= 2 {
                        let key = CompositeKey {
                            layers: layers
                                .iter()
                                .map(|(p, is_m)| (TextureKey::Asset(p.clone()), *is_m, 0u32))
                                .collect(),
                        };
                        if let Some(comp) = self.composites.get(&key) {
                            let bg_idx = get_or_create_bg(
                                &self.device,
                                &self.quad_inst_bgl,
                                &self.linear_sampler,
                                &self.nearest_sampler,
                                &mut tex_bgs,
                                &mut tex_bg_map,
                                &comp.tex.view,
                                &self.white_tex.view,
                                default_nearest,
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
                                    color_adj: [0.0, 1.0, 1.0, 1.0],
                                    aux: [0.0; 4],
                                },
                            );
                            continue;
                        }
                    }
                    for (p, is_mult) in layers {
                        let k = TextureKey::Asset(p.clone());
                        let (view, has_tex) = self.resolve_view(Some(&k));
                        let bg_idx = get_or_create_bg(
                            &self.device,
                            &self.quad_inst_bgl,
                            &self.linear_sampler,
                            &self.nearest_sampler,
                            &mut tex_bgs,
                            &mut tex_bg_map,
                            view,
                            &self.white_tex.view,
                            default_nearest,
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
                                color_adj: [0.0, 1.0, 1.0, has_tex],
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
                    let from_view = self.resolve_ui_composite_view(from_layers, elapsed_ms);
                    let to_view = self.resolve_ui_composite_view(to_layers, elapsed_ms);
                    let t = blend_t.clamp(0.0, 1.0);
                    enum BlendDraw<'a> {
                        Single(&'a wgpu::TextureView),
                        Mix(&'a wgpu::TextureView, &'a wgpu::TextureView, f32),
                    }
                    let plan = match (from_view, to_view) {
                        (None, None) => None,
                        (None, Some(tv)) => Some(BlendDraw::Single(tv)),
                        (Some(fv), None) => Some(BlendDraw::Single(fv)),
                        (Some(fv), Some(tv)) => {
                            if t >= 0.999 {
                                Some(BlendDraw::Single(tv))
                            } else if t <= 0.001 {
                                Some(BlendDraw::Single(fv))
                            } else {
                                Some(BlendDraw::Mix(fv, tv, t))
                            }
                        }
                    };
                    if let Some(draw_plan) = plan {
                        sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                        let (bg_idx, params) = match draw_plan {
                            BlendDraw::Single(v) => (
                                get_or_create_bg(
                                    &self.device,
                                    &self.quad_inst_bgl,
                                    &self.linear_sampler,
                                    &self.nearest_sampler,
                                    &mut tex_bgs,
                                    &mut tex_bg_map,
                                    v,
                                    &self.white_tex.view,
                                    default_nearest,
                                ),
                                [0.0; 4],
                            ),
                            BlendDraw::Mix(fv, tv, mix_t) => (
                                get_or_create_bg(
                                    &self.device,
                                    &self.quad_inst_bgl,
                                    &self.linear_sampler,
                                    &self.nearest_sampler,
                                    &mut tex_bgs,
                                    &mut tex_bg_map,
                                    fv,
                                    tv,
                                    default_nearest,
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
                                color_adj: [0.0, 1.0, 1.0, 1.0],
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
                        let buf = create_uniform_buf(&self.device, &u);
                        let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("nv12_rect_bg"),
                            layout: &self.nv12_rect_bgl,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: buf.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: wgpu::BindingResource::TextureView(&vg.y_view),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 2,
                                    resource: wgpu::BindingResource::TextureView(&vg.uv_view),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 3,
                                    resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                                },
                            ],
                        });
                        ops.push(UiBatchOp::DrawVideoRect {
                            bg,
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
                    if let Some(slot) = self.glitch_video_gpu.as_ref() {
                        let eff_op = (opacity.clamp(0.0, 1.0) * self.glitch_video_opacity).clamp(0.0, 1.0);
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
                                    let bg = build_glitch_bg(slot, tw as f32, content_h, eff_op);
                                    ops.push(UiBatchOp::DrawGlitchFullscreen(bg));
                                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                                }
                            }
                        }
                    }
                }
            }
        }

        // 若未通过 UiDrawCommand::GlitchVideo 显式放置，但 glitch_video 槽有帧，则在全部 UI 之上（CRT 之下）自动叠绘
        if !has_explicit_glitch_video {
            if let Some(slot) = self.glitch_video_gpu.as_ref() {
                if self.glitch_video_opacity > 0.001 {
                    if emitted_scissor != content_scissor {
                        ops.push(UiBatchOp::Scissor(content_scissor));
                    }
                    let bg = build_glitch_bg(slot, tw as f32, content_h, self.glitch_video_opacity);
                    ops.push(UiBatchOp::DrawGlitchFullscreen(bg));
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
                rp.set_bind_group(0, &self.ui_screen_bg, &[]);
                rp.set_vertex_buffer(0, self.ui_instance_buf.slice(..));
                let sc = $scissor;
                rp.set_scissor_rect(sc[0], sc[1], sc[2], sc[3]);
                rp
            }};
        }

        let use_compose_rt = has_masked_backdrop || crt_active;
        let render_target_view = if use_compose_rt {
            &self
                .ui_compose_rt
                .as_ref()
                .expect("ui_compose_rt ensured before MaskedBackdrop/CRT")
                .view
        } else {
            target_view
        };

        {
            let mut current_scissor: [u32; 4] = content_scissor;
            let mut first_pass = true;
            for segment in ops.split(|op| matches!(op, UiBatchOp::FlushAndBlur)) {
                if !first_pass && has_masked_backdrop {
                    self.encode_kawase_pass(
                        encoder,
                        render_target_view,
                        &self.blur_rt_a.view,
                        1.5,
                    );
                    self.encode_kawase_pass(
                        encoder,
                        &self.blur_rt_a.view,
                        &self.blur_rt_b.view,
                        2.5,
                    );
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
                                        rp.set_bind_group(0, &self.ui_screen_bg, &[]);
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
                            UiBatchOp::DrawVideoRect { bg, use_ui_screen } => {
                                rp.set_pipeline(&self.nv12_rect_pipeline);
                                let screen_bg_ref = if *use_ui_screen {
                                    &self.ui_screen_bg
                                } else {
                                    video_screen_bg.as_ref().unwrap_or(&self.ui_screen_bg)
                                };
                                rp.set_bind_group(0, screen_bg_ref, &[]);
                                active_pipe = 2;
                                active_bg = None;
                                rp.set_bind_group(1, bg, &[]);
                                rp.draw(0..6, 0..1);
                                draw_calls += 1;
                            }
                            UiBatchOp::DrawGlitchFullscreen(bg) => {
                                rp.set_pipeline(&self.glitch_video_pipeline);
                                rp.set_bind_group(0, bg, &[]);
                                active_pipe = 4;
                                active_bg = None;
                                if inset_px > 0.0 {
                                    rp.set_viewport(0.0, inset_px, tw as f32, content_h, 0.0, 1.0);
                                }
                                rp.draw(0..3, 0..1);
                                if inset_px > 0.0 {
                                    rp.set_viewport(0.0, 0.0, tw as f32, th as f32, 0.0, 1.0);
                                }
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

        // 仅当启用 MaskedBackdrop 且未启用 CRT 时，将 ui_compose_rt 拷回 target_view；
        // 若启用 CRT，则由后续 encode_crt_overlay_pass 直接读取 ui_compose_rt 并合成到 target_view。
        if has_masked_backdrop && !crt_active {
            let blit_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("ui_compose_blit_bg"),
                layout: &self.mip_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(render_target_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                    },
                ],
            });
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
        let bar_screen_bg = self.create_screen_bg_for_viewport(bar_vt);
        let default_nearest = self.nearest_sampling;
        let elapsed_ms = if self.animated_textures.is_empty() {
            0
        } else {
            self.start_instant.elapsed().as_millis() as u64
        };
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
        let mut tex_bg_map: HashMap<(usize, usize, u8), usize> = HashMap::with_capacity(16);

        let get_or_create_bg = |tex_bgs: &mut Vec<wgpu::BindGroup>,
                                tex_bg_map: &mut HashMap<(usize, usize, u8), usize>,
                                primary: &wgpu::TextureView,
                                secondary: &wgpu::TextureView,
                                use_nearest: bool|
         -> usize {
            let key = (
                primary as *const wgpu::TextureView as usize,
                secondary as *const wgpu::TextureView as usize,
                u8::from(use_nearest),
            );
            if let Some(&idx) = tex_bg_map.get(&key) {
                return idx;
            }
            let smp = if use_nearest {
                &self.nearest_sampler
            } else {
                &self.linear_sampler
            };
            let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("top_bar_tex_bg"),
                layout: &self.quad_inst_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(primary),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(secondary),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(smp),
                    },
                ],
            });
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

        let solid_shared_bg = get_or_create_bg(
            &mut tex_bgs,
            &mut tex_bg_map,
            &self.active_glyph_atlas().view,
            &self.white_tex.view,
            true,
        );
        let clear_bg_idx = get_or_create_bg(
            &mut tex_bgs,
            &mut tex_bg_map,
            &self.white_tex.view,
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
                | UiDrawCommand::StyledQuad { .. } => {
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
                        ),
                        _ => unreachable!(),
                    };
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let (bg_idx, has_tex) = if texture.is_some() {
                        let (v, ht) =
                            self.resolve_view_timed(texture, elapsed_ms, anim_elapsed_secs);
                        if ht > 0.5 {
                            (
                                get_or_create_bg(
                                    &mut tex_bgs,
                                    &mut tex_bg_map,
                                    v,
                                    &self.white_tex.view,
                                    use_nearest,
                                ),
                                1.0,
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
                            color_adj: [0.0, 1.0, 1.0, has_tex],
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
                    let (view, has_tex) = self.resolve_view_at(Some(texture), elapsed_ms);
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
                            view,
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
                    let (view, has_tex) = self.resolve_view_at(Some(texture), elapsed_ms);
                    if has_tex <= 0.5 {
                        continue;
                    }
                    let bg_idx = get_or_create_bg(
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        view,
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
                    let (va, _) = self.resolve_view_at(Some(tex_a), elapsed_ms);
                    let (vb, _) = self.resolve_view_at(Some(tex_b), elapsed_ms);
                    let bg_idx = get_or_create_bg(
                        &mut tex_bgs,
                        &mut tex_bg_map,
                        va,
                        vb,
                        default_nearest,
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
                            color_adj: [0.0, 1.0, 1.0, 1.0],
                            aux: [0.0; 4],
                        },
                    );
                }
                UiDrawCommand::GlyphRun { glyphs } => {
                    if glyphs.is_empty() {
                        continue;
                    }
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let atlas_view = &self.active_glyph_atlas().view;
                    let mut bg_linear: Option<usize> = None;
                    for g in glyphs {
                        let bg_idx = if g.blur.abs() <= 0.01 {
                            solid_shared_bg
                        } else {
                            *bg_linear.get_or_insert_with(|| {
                                get_or_create_bg(
                                    &mut tex_bgs,
                                    &mut tex_bg_map,
                                    atlas_view,
                                    &self.white_tex.view,
                                    false,
                                )
                            })
                        };
                        push_inst(
                            &mut instances,
                            &mut ops,
                            bg_idx,
                            QuadUniform {
                                rect: g.rect,
                                uv_rect: g.uv,
                                color: g.color,
                                border_color: g.uv,
                                params: [0.0, 0.0, 1.0, g.blur],
                                color_adj: [0.0, 1.0, 1.0, 1.0],
                                aux: [0.0; 4],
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

        use wgpu::util::DeviceExt;
        let inst_buf = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("top_bar_instance_buf"),
                contents: bytemuck::cast_slice(&instances),
                usage: wgpu::BufferUsages::VERTEX,
            });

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
        rp.set_bind_group(0, &bar_screen_bg, &[]);
        rp.set_vertex_buffer(0, inst_buf.slice(..));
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

fn create_uniform_buf<T: Pod>(device: &wgpu::Device, data: &T) -> wgpu::Buffer {
    use wgpu::util::DeviceExt;
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("saki_uniform"),
        contents: bytemuck::bytes_of(data),
        usage: wgpu::BufferUsages::UNIFORM,
    })
}

fn trim_process_heap_memory() {
    #[cfg(target_os = "macos")]
    unsafe {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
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
        texture,
        view,
        width,
        height,
        mip_levels,
        bytes: estimate_tex_bytes(width, height, mip_levels),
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
    let mut usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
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

#[cfg(not(target_arch = "wasm32"))]
fn decode_thumbnail_payload(bytes: &[u8], max_dim: u32) -> Option<DecodedImagePayload> {
    if let Ok(Some(mut anim)) = decode_animated_rgba8_max_dim(bytes, max_dim) {
        for frame in &mut anim.frames {
            premultiply_rgba_in_place(&mut frame.rgba);
        }
        if !anim.frames.is_empty() {
            return Some(DecodedImagePayload::Animated(anim));
        }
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
    if let Ok(Some(mut anim)) = saki_assets::decode_animated_rgba8(bytes) {
        for frame in &mut anim.frames {
            premultiply_rgba_in_place(&mut frame.rgba);
        }
        return Some(DecodedImagePayload::Animated(anim));
    }
    let (w, h, mut rgba) = saki_assets::decode_rgba8(bytes).ok()?;
    premultiply_rgba_in_place(&mut rgba);
    Some(DecodedImagePayload::Static {
        width: w,
        height: h,
        premul_rgba: rgba,
    })
}

fn premultiply_rgba_in_place(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u16;
        if a == 255 {
            continue;
        }
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else {
            px[0] = ((px[0] as u16 * a + 127) / 255) as u8;
            px[1] = ((px[1] as u16 * a + 127) / 255) as u8;
            px[2] = ((px[2] as u16 * a + 127) / 255) as u8;
        }
    }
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
        assert_eq!(anim.frames.len(), 2);

        let v0 = renderer.resolve_view_at(Some(&key), 10).0 as *const wgpu::TextureView;
        let v1 = renderer.resolve_view_at(Some(&key), 120).0 as *const wgpu::TextureView;
        let v_loop = renderer.resolve_view_at(Some(&key), 210).0 as *const wgpu::TextureView;
        assert_ne!(v0, v1, "第 0 帧与第 1 帧在不同时间应切换视图");
        assert_eq!(v0, v_loop, "超过总周期后应按模循环回到第 0 帧");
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
        assert!(anim.frames.len() > 1);
        let first_end = anim.frames[0].1;
        let v0 = renderer.resolve_view_at(Some(&key), 0).0 as *const wgpu::TextureView;
        let v1 = renderer
            .resolve_view_at(Some(&key), first_end + 1)
            .0 as *const wgpu::TextureView;
        assert_ne!(v0, v1, "动图 WebP 在不同时间应切换帧视图");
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

        assert_eq!(renderer.texture_budget_bytes, 384 * 1024 * 1024);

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
        assert_eq!(renderer.animated_textures.get(&gif_key).unwrap().frames.len(), 2);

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
                    .frames
                    .len()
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
        // 3) 舞台上白边非角色区 (virtual 300, 92 -> phys 150, 46)：纯白框线
        let border_px = img.get_pixel(150, 46).0;
        assert!(
            border_px[0] > 240 && border_px[1] > 240 && border_px[2] > 240,
            "舞台上白边应位于背景之上显示纯白，实际={border_px:?}"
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
}
