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
use saki_video::VideoFrameData;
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
        let tw = target_w.max(1.0);
        let th = target_h.max(1.0);
        match fit {
            ViewportFit::Cover => {
                let s = (tw / VIRTUAL_WIDTH).max(th / VIRTUAL_HEIGHT);
                let off_x = (tw - VIRTUAL_WIDTH * s) * 0.5;
                let off_y = (th - VIRTUAL_HEIGHT * s) * 0.5;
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
                let s = (tw / VIRTUAL_WIDTH).min(th / VIRTUAL_HEIGHT);
                let off_x = (tw - VIRTUAL_WIDTH * s) * 0.5;
                let off_y = (th - VIRTUAL_HEIGHT * s) * 0.5;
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
                scale_x: tw / VIRTUAL_WIDTH,
                scale_y: th / VIRTUAL_HEIGHT,
                off_x: 0.0,
                off_y: 0.0,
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
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct BlurUniform {
    texel_offset: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CinematicUniform {
    params0: [f32; 4],
    params1: [f32; 4],
    params2: [f32; 4],
    params3: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct VideoRectUniform {
    rect: [f32; 4],
    alpha: [f32; 4],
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
    y_tex: wgpu::Texture,
    y_view: wgpu::TextureView,
    uv_tex: wgpu::Texture,
    uv_view: wgpu::TextureView,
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

    quad_pipeline_alpha: wgpu::RenderPipeline,
    quad_pipeline_multiply: wgpu::RenderPipeline,
    quad_inst_pipeline_alpha: wgpu::RenderPipeline,
    quad_inst_pipeline_multiply: wgpu::RenderPipeline,
    quad_inst_pipeline_clear: wgpu::RenderPipeline,
    ui_screen_buf: wgpu::Buffer,
    ui_screen_bg: wgpu::BindGroup,
    ui_instance_buf: wgpu::Buffer,
    ui_instance_cap: usize,
    viewport_fit: ViewportFit,
    clear_color: wgpu::Color,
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
            quad_pipeline_alpha,
            quad_pipeline_multiply,
            quad_inst_pipeline_alpha,
            quad_inst_pipeline_multiply,
            quad_inst_pipeline_clear,
            ui_screen_buf,
            ui_screen_bg,
            ui_instance_buf,
            ui_instance_cap,
            viewport_fit: ViewportFit::Cover,
            clear_color: wgpu::Color::BLACK,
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
            external_video_underlay: false,
            last_video_rect: None,
        })
    }

    pub fn set_viewport_fit(&mut self, fit: ViewportFit) {
        self.viewport_fit = fit;
    }

    pub fn set_clear_color(&mut self, color: wgpu::Color) {
        self.clear_color = color;
    }

    pub fn viewport_fit(&self) -> ViewportFit {
        self.viewport_fit
    }

    pub fn scene_viewport_transform(&self, w: u32, h: u32) -> ViewportTransform {
        ViewportTransform::compute(w.max(1) as f32, h.max(1) as f32, self.viewport_fit.scene_fit())
    }

    pub fn ui_viewport_transform(&self, w: u32, h: u32) -> ViewportTransform {
        ViewportTransform::compute(w.max(1) as f32, h.max(1) as f32, self.viewport_fit.ui_fit())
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
        let mips = match &key {
            TextureKey::AssetThumb { .. } | TextureKey::Named(_) => 1,
            // 烘焙 UI 皮肤仅在 1x~2x 比例显示，最多 2 级 mipmap 即可兼顾锐度与显存
            TextureKey::FilePath(_) => calc_mip_levels(final_w, final_h).min(2),
            _ => calc_mip_levels(final_w, final_h),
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
        label_prefix: &str,
    ) {
        let need_recreate = slot
            .as_ref()
            .map(|v| v.width != width || v.height != height)
            .unwrap_or(true);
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
                ],
            });
            *slot = Some(VideoGpuBuffers {
                width,
                height,
                y_tex,
                y_view,
                uv_tex,
                uv_view,
                bind_group,
            });
        }
        if let Some(vg) = slot.as_ref() {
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
                "cinematic_video",
            );
        }
    }

    pub fn clear_cinematic_video_frame(&mut self) {
        self.cinematic_video_gpu = None;
    }

    fn ensure_scene_rt(&mut self, target_size: (u32, u32)) {
        let max_dim = self.device.limits().max_texture_dimension_2d;
        let w = target_size.0.clamp(1, max_dim.min(3840));
        let h = target_size.1.clamp(1, max_dim.min(2160));
        if self.scene_rt.width != w || self.scene_rt.height != h {
            self.scene_rt = create_rt(&self.device, w, h, self.surface_format, "scene_rt");
            // 尺寸变更时丢弃旧 dissolve RT，按需再建
            self.scene_old_rt = None;
            self.scene_new_rt = None;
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

    /// 完整三段式渲染管线：Scene (原生高分 RT) -> Kawase Blur (按需) -> Final Target + Instanced UI Primitives。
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
        let scene_blur_filter = if !video_active {
            scene
                .and_then(|sc| sc.scene_filter.as_ref())
                .and_then(|flt| match flt.kind {
                    saki_scene::SceneFilterKind::Blur | saki_scene::SceneFilterKind::SnowMosaic => {
                        let ai = flt.sample_intensity();
                        (ai > 0.01).then_some((flt.kind, ai))
                    }
                    _ => None,
                })
        } else {
            None
        };
        let scene_blur_alpha = match scene_blur_filter {
            Some((saki_scene::SceneFilterKind::Blur, ai)) => {
                // 柔和呼吸叠绘：默认 fx blur (ai≈0.15..0.50) 时既有明显全屏虚化又保留呼吸起伏，intensity=1.0 时完全柔焦
                (ai * 1.45).clamp(0.0, 1.0)
            }
            Some((saki_scene::SceneFilterKind::SnowMosaic, ai)) => (ai * 0.30).clamp(0.0, 0.35),
            _ => 0.0,
        };
        let need_scene_blur = has_scene && scene_blur_filter.is_some();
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
        }
        if has_masked_backdrop {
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
                | UiDrawCommand::Slice9 { texture: k, .. }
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

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("saki_frame_encoder"),
            });

        // -------- Pass 0: 多图层 layeredimage / 鉴赏立绘与 CG 1:1 纹素级离屏预合成（含 Mipmap，彻底消除接缝与缩小时锯齿） --------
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

        // -------- Pass 1: Scene Pass -> scene_rt (仅当有场景/视频时执行，启动器与工作台外壳零重分配) --------
        if has_scene {
            self.encode_scene_pass(&mut encoder, scene, video_active);
        }

        // -------- Pass 2: 场景级 Kawase 模糊（仅当启用 SceneFilterKind::Blur/SnowMosaic 时提前执行；MaskedBackdrop 在 UI 合成阶段按需实时捕获模糊） --------
        if need_scene_blur {
            let (r1, r2) = match scene_blur_filter {
                Some((saki_scene::SceneFilterKind::Blur, ai)) => {
                    (0.8 + 2.2 * ai, 1.4 + 3.6 * ai)
                }
                _ => (1.5, 2.5),
            };
            self.encode_kawase_pass(&mut encoder, &self.scene_rt.view, &self.blur_rt_a.view, r1);
            self.encode_kawase_pass(&mut encoder, &self.blur_rt_a.view, &self.blur_rt_b.view, r2);
        }

        // -------- Pass 3: Main Surface (可选 Scene Blit + 真 GPU 场景模糊叠层 + GPU 实例化批量 UI 原语 + MaskedBackdrop 实时全屏捕捉模糊) --------
        let transparent_video_cutscene =
            self.external_video_underlay && video_active && self.video_gpu.is_none();
        self.encode_ui_pass(
            &mut encoder,
            target_view,
            target_size,
            has_scene && !transparent_video_cutscene,
            if has_scene && !transparent_video_cutscene {
                scene_blur_alpha
            } else {
                0.0
            },
            transparent_video_cutscene,
            has_masked_backdrop,
            ui_commands,
        );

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
        let rt = create_rt(
            &self.device,
            width,
            height,
            self.surface_format,
            "offscreen_capture",
        );
        self.render_frame(&rt.view, (width, height), scene, store, false, ui_commands);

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
        match key {
            Some(TextureKey::GlyphAtlas) => (&self.active_glyph_atlas().view, 1.0),
            Some(k) => {
                if let Some(tex) = self.textures.get(k) {
                    (&tex.view, 1.0)
                } else if let Some(anim) = self.animated_textures.get(k) {
                    (anim.frame_view_at_ms(elapsed_ms), 1.0)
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
        self.create_quad_bg_with_sampler(uniform, primary, secondary, &self.linear_sampler)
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
        let mips = calc_mip_levels(base_w, base_h);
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
            };
            // 1:1 纹素级对齐使用 Nearest 采样，杜绝 diff 透明边缘在合成阶段发生跨像素渗色；异尺寸或带 y_offset 使用 Linear 采样
            let sampler = if spec.use_nearest {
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
    ) -> Vec<(wgpu::BindGroup, bool)> {
        let mut draw_items = Vec::new();
        let layer_tf = sc.layer_transforms.get("master").map(|(tf, _)| tf);
        let layer_zoom = layer_tf.map(|tf| tf.zoom).unwrap_or(1.0);
        let layer_xoff = layer_tf.map(|tf| tf.xoffset).unwrap_or(0.0);
        let layer_yoff = layer_tf.map(|tf| tf.yoffset).unwrap_or(0.0);

        for obj in objs {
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
                                    out: &mut Vec<(wgpu::BindGroup, bool)>| {
                let bleed_zoom = if obj.is_scene_bg && sc.mouse_parallax_enabled {
                    1.008
                } else {
                    1.0
                };
                // SKS `poses.sks` 视口高度比例缩放优先；否则沿用 Ren'Py `fit_to_viewport` / 原图 `zoom` 语义
                let fit_scale = if let Some(vhs) = obj.transform.viewport_height_scale {
                    if vhs <= 0.0 {
                        (VIRTUAL_WIDTH / src_w.max(1.0)).min(VIRTUAL_HEIGHT / src_h.max(1.0))
                    } else {
                        (VIRTUAL_HEIGHT * vhs) / src_h.max(1.0)
                    }
                } else if fit_to_viewport {
                    (VIRTUAL_WIDTH / src_w).max(VIRTUAL_HEIGHT / src_h)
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

                let anchor_x = obj.transform.xanchor.resolve(draw_w);
                let anchor_y = obj.transform.yanchor.resolve(draw_h);
                let pos_x = obj.transform.xpos.resolve(VIRTUAL_WIDTH)
                    + obj.transform.xoffset
                    + parallax_x
                    + shake_x
                    + sc.camera_pan[0]
                    + layer_xoff;
                let pos_y = obj.transform.ypos.resolve(VIRTUAL_HEIGHT)
                    + obj.transform.yoffset
                    + parallax_y
                    + shake_y
                    + sc.camera_pan[1]
                    + layer_yoff;

                let mc = combine_matrixcolor(&obj.transform.matrixcolor, layer_mc);
                let u = QuadUniform {
                    rect: [pos_x - anchor_x, pos_y - anchor_y, draw_w, draw_h],
                    uv_rect,
                    color: [
                        solid_col[0] * mc.tint[0],
                        solid_col[1] * mc.tint[1],
                        solid_col[2] * mc.tint[2],
                        solid_col[3] * obj.transform.alpha * mc.tint[3] * alpha_scale,
                    ],
                    border_color: [0.0; 4],
                    params: [0.0, 0.0, 0.0, 0.0],
                    color_adj: [mc.brightness, mc.contrast, mc.saturation, has_tex],
                };
                let bg = self.create_quad_bg(&u, view, &self.white_tex.view);
                out.push((bg, is_mult));
            };

            let push_layer_set = |layers: &[ResolvedLayer],
                                  alpha_scale: f32,
                                  out: &mut Vec<(wgpu::BindGroup, bool)>| {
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
                            out,
                        );
                        return;
                    }
                }
                for layer in layers {
                    let (tex_key, solid_col) = match &layer.source {
                        LayerSource::Image(p) => {
                            (Some(TextureKey::Asset(p.clone())), [1.0, 1.0, 1.0, 1.0])
                        }
                        LayerSource::Solid(rgba) => (None, *rgba),
                        LayerSource::Video(_) => continue,
                    };

                    let (full_w, full_h) = tex_key
                        .as_ref()
                        .and_then(|k| self.texture_size(k))
                        .map(|(w, h)| (w as f32, h as f32))
                        .unwrap_or((VIRTUAL_WIDTH, VIRTUAL_HEIGHT));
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
                    let fit =
                        layer.fit_to_viewport || matches!(layer.source, LayerSource::Solid(_));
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
                // 当新旧差分均已完成离屏预合成且同尺寸时，使用 StateBlend 线性混合，杜绝换表情瞬间出现半透明透底伪影
                let blended_via_comp = if let (
                    Some((k_prev, pw, ph, pzoom, pfit)),
                    Some((k_cur, cw, ch, czoom, cfit)),
                ) = (
                    self.can_composite_layers(prev),
                    self.can_composite_layers(&obj.layers),
                ) {
                    if pw == cw
                        && ph == ch
                        && (pzoom - czoom).abs() <= 1e-4
                        && pfit == cfit
                    {
                        if let (Some(cp), Some(cc)) =
                            (self.composites.get(&k_prev), self.composites.get(&k_cur))
                        {
                            let src_w = cw as f32;
                            let src_h = ch as f32;
                            let bleed_zoom = if obj.is_scene_bg && sc.mouse_parallax_enabled {
                                1.008
                            } else {
                                1.0
                            };
                            let fit_scale = if let Some(vhs) = obj.transform.viewport_height_scale {
                                if vhs <= 0.0 {
                                    (VIRTUAL_WIDTH / src_w.max(1.0))
                                        .min(VIRTUAL_HEIGHT / src_h.max(1.0))
                                } else {
                                    (VIRTUAL_HEIGHT * vhs) / src_h.max(1.0)
                                }
                            } else if cfit {
                                (VIRTUAL_WIDTH / src_w).max(VIRTUAL_HEIGHT / src_h)
                            } else {
                                1.0
                            };
                            let scale_x = fit_scale
                                * czoom
                                * obj.transform.zoom
                                * obj.transform.xzoom
                                * bleed_zoom
                                * sc.camera_zoom
                                * layer_zoom;
                            let scale_y = fit_scale
                                * czoom
                                * obj.transform.zoom
                                * obj.transform.yzoom
                                * bleed_zoom
                                * sc.camera_zoom
                                * layer_zoom;
                            let draw_w = src_w * scale_x.abs();
                            let draw_h = src_h * scale_y.abs();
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
                            let anchor_x = obj.transform.xanchor.resolve(draw_w);
                            let anchor_y = obj.transform.yanchor.resolve(draw_h);
                            let pos_x = obj.transform.xpos.resolve(VIRTUAL_WIDTH)
                                + obj.transform.xoffset
                                + parallax_x
                                + fx.shake_offset[0]
                                + sc.camera_pan[0]
                                + layer_xoff;
                            let pos_y = obj.transform.ypos.resolve(VIRTUAL_HEIGHT)
                                + obj.transform.yoffset
                                + parallax_y
                                + fx.shake_offset[1]
                                + sc.camera_pan[1]
                                + layer_yoff;
                            let mc = &obj.transform.matrixcolor;
                            let u = QuadUniform {
                                rect: [pos_x - anchor_x, pos_y - anchor_y, draw_w, draw_h],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [
                                    mc.tint[0],
                                    mc.tint[1],
                                    mc.tint[2],
                                    obj.transform.alpha * mc.tint[3],
                                ],
                                border_color: [0.0; 4],
                                params: [0.0, 0.0, 3.0, t],
                                color_adj: [mc.brightness, mc.contrast, mc.saturation, 1.0],
                            };
                            let bg = self.create_quad_bg(&u, &cp.tex.view, &cc.tex.view);
                            draw_items.push((bg, false));
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !blended_via_comp {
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
        draw_items: &[(wgpu::BindGroup, bool)],
    ) {
        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(label),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        rpass.set_bind_group(0, screen_bg, &[]);
        for (bg, is_mult) in draw_items {
            if *is_mult {
                rpass.set_pipeline(&self.quad_pipeline_multiply);
            } else {
                rpass.set_pipeline(&self.quad_pipeline_alpha);
            }
            rpass.set_bind_group(1, bg, &[]);
            rpass.draw(0..6, 0..1);
        }
    }

    fn encode_scene_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        scene: Option<&SceneState>,
        video_active: bool,
    ) {
        let scene_vt = self.scene_viewport_transform(self.scene_rt.width, self.scene_rt.height);
        let screen_bg = self.create_screen_bg_for_viewport(scene_vt);
        let full_scene_rect = scene_vt.full_target_virtual_rect();
        let mut draw_items: Vec<(wgpu::BindGroup, bool)> = Vec::new();

        if !video_active {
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

                if is_dissolve_or_pixel
                    && self.scene_old_rt.is_some()
                    && self.scene_new_rt.is_some()
                {
                    // 像素级精确 Dissolve (mode=3) / SKS Pixel 马赛克过渡 (mode=9)：
                    // 把旧场景与新场景分别渲染到原生高分按需 RT，再由 GPU 着色器合成
                    let old_rt = self.scene_old_rt.as_ref().unwrap();
                    let new_rt = self.scene_new_rt.as_ref().unwrap();
                    let old_items = from_objs
                        .map(|o| self.collect_layer_draw_items(o, sc, fx))
                        .unwrap_or_default();
                    let new_items = cur_objs
                        .map(|o| self.collect_layer_draw_items(o, sc, fx))
                        .unwrap_or_default();
                    self.render_draw_items_to_rt(
                        encoder,
                        &old_rt.view,
                        "scene_dissolve_old",
                        &screen_bg,
                        &old_items,
                    );
                    self.render_draw_items_to_rt(
                        encoder,
                        &new_rt.view,
                        "scene_dissolve_new",
                        &screen_bg,
                        &new_items,
                    );
                    let (mode, extra) = if is_pixel_transition {
                        (9.0, fx.pixel_progress)
                    } else {
                        (3.0, fx.dissolve_alpha)
                    };
                    let u = QuadUniform {
                        rect: full_scene_rect,
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, 1.0],
                        border_color: [0.0; 4],
                        params: [0.0, 0.0, mode, extra],
                        color_adj: [0.0, 1.0, 1.0, 1.0],
                    };
                    draw_items.push((
                        self.create_quad_bg(&u, &old_rt.view, &new_rt.view),
                        false,
                    ));
                } else if fx.render_old_scene_only {
                    // Fade / Wipe / Blink(eyeopen) / Pixel 前半段：渲染旧场景（无旧场景则保持纯黑），再叠加上升的黑幕/色幕
                    if let Some(objs) = from_objs {
                        draw_items.extend(self.collect_layer_draw_items(objs, sc, fx));
                    }
                } else if let Some(objs) = cur_objs {
                    draw_items.extend(self.collect_layer_draw_items(objs, sc, fx));
                }

                // 全局 Fade / Flash 叠加
                if fx.fade_color[3] > 0.005 {
                    let u = QuadUniform {
                        rect: full_scene_rect,
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: fx.fade_color,
                        border_color: [0.0; 4],
                        params: [0.0; 4],
                        color_adj: [0.0, 1.0, 1.0, 0.0],
                    };
                    draw_items.push((
                        self.create_quad_bg(&u, &self.white_tex.view, &self.white_tex.view),
                        false,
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
                    let target_aspect =
                        (self.scene_rt.width.max(1) as f32) / (self.scene_rt.height.max(1) as f32);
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
                            ox += 3.0 / VIRTUAL_WIDTH;
                            oy -= 1.0 / VIRTUAL_HEIGHT;
                        } else if (0.80..0.84).contains(&cycle) {
                            ox -= 2.0 / VIRTUAL_WIDTH;
                            oy += 1.0 / VIRTUAL_HEIGHT;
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

        // 叠在后期视频滤镜之上的游戏内特效（squint 羽化黑条、outfit_panel 服饰特写条、body_jolt 深红暗角闪光）
        enum PostFxOp {
            Draw(wgpu::BindGroup),
            Scissor([u32; 4]),
        }
        let mut post_fx_ops: Vec<PostFxOp> = Vec::new();
        if !video_active {
            if let Some(sc) = scene {
                let fx = sc.transition_effects();
                // 1. `squint` 上下羽化眯眼黑幕（z-index 35）
                if fx.squint_alpha > 0.005 && fx.squint_progress > 0.005 {
                    let band = VIRTUAL_HEIGHT / 3.0;
                    let feather = (band * 0.48)
                        .min(VIRTUAL_HEIGHT * 0.14)
                        .min(fx.squint_feather_px.max(12.0));
                    let top_y = -band + band * fx.squint_progress;
                    let bottom_y = VIRTUAL_HEIGHT - band * fx.squint_progress;
                    let a = fx.squint_alpha.clamp(0.0, 1.0);

                    let top_solid_h = (top_y + band - feather).max(0.0);
                    if top_solid_h > 0.5 {
                        let u = QuadUniform {
                            rect: [0.0, 0.0, VIRTUAL_WIDTH, top_solid_h],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [0.0, 0.0, 0.0, a],
                            border_color: [0.0; 4],
                            params: [0.0; 4],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                        };
                        post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                            &u,
                            &self.white_tex.view,
                            &self.white_tex.view,
                        )));
                    }
                    let u_top_grad = QuadUniform {
                        rect: [0.0, top_y + band - feather, VIRTUAL_WIDTH, feather + 1.0],
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: [0.0, 0.0, 0.0, a],
                        border_color: [0.0, 0.0, 0.0, 0.0],
                        params: [0.0, 0.0, 5.0, 0.0],
                        color_adj: [0.0, 1.0, 1.0, 0.0],
                    };
                    post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                        &u_top_grad,
                        &self.white_tex.view,
                        &self.white_tex.view,
                    )));

                    let u_bot_grad = QuadUniform {
                        rect: [0.0, bottom_y, VIRTUAL_WIDTH, feather + 1.0],
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: [0.0, 0.0, 0.0, 0.0],
                        border_color: [0.0, 0.0, 0.0, a],
                        params: [0.0, 0.0, 5.0, 0.0],
                        color_adj: [0.0, 1.0, 1.0, 0.0],
                    };
                    post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                        &u_bot_grad,
                        &self.white_tex.view,
                        &self.white_tex.view,
                    )));
                    let bot_solid_y = bottom_y + feather;
                    let bot_solid_h = (VIRTUAL_HEIGHT - bot_solid_y).max(0.0);
                    if bot_solid_h > 0.5 {
                        let u = QuadUniform {
                            rect: [0.0, bot_solid_y, VIRTUAL_WIDTH, bot_solid_h],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [0.0, 0.0, 0.0, a],
                            border_color: [0.0; 4],
                            params: [0.0; 4],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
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
                        // 全屏压暗遮罩 rgba(0, 0, 0, 0.42)
                        let u_scrim = QuadUniform {
                            rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [0.0, 0.0, 0.0, 0.42 * a],
                            border_color: [0.0; 4],
                            params: [0.0; 4],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                        };
                        post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                            &u_scrim,
                            &self.white_tex.view,
                            &self.white_tex.view,
                        )));

                        let strip_y = op.top + (1.0 - a) * 10.0;
                        let strip_h = op.height;
                        let rt_w = self.scene_rt.width.max(1);
                        let rt_h = self.scene_rt.height.max(1);
                        let clip = scene_vt
                            .virtual_rect_to_scissor([0.0, strip_y, VIRTUAL_WIDTH, strip_h])
                            .unwrap_or([0, 0, 0, 0]);
                        post_fx_ops.push(PostFxOp::Scissor([0, clip[1], rt_w, clip[3]]));

                        // 模糊背景 (blur ~13px, brightness 0.72, saturate 1.08)
                        let bg_key = TextureKey::Asset(op.background.clone());
                        let (bg_view, bg_has) = self.resolve_view(Some(&bg_key));
                        let u_bg = QuadUniform {
                            rect: [-48.0, strip_y - 48.0, VIRTUAL_WIDTH + 96.0, strip_h + 96.0],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, a],
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 7.0, 0.012],
                            color_adj: [-0.14, 1.0, 1.08, bg_has],
                        };
                        post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                            &u_bg,
                            bg_view,
                            &self.white_tex.view,
                        )));

                        // 上下渐暗氛围遮罩
                        let u_shade_top = QuadUniform {
                            rect: [0.0, strip_y, VIRTUAL_WIDTH, strip_h * 0.45],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [0.0, 0.0, 0.0, 0.72 * a],
                            border_color: [0.0, 0.0, 0.0, 0.18 * a],
                            params: [0.0, 0.0, 5.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                        };
                        post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                            &u_shade_top,
                            &self.white_tex.view,
                            &self.white_tex.view,
                        )));
                        let u_shade_bot = QuadUniform {
                            rect: [0.0, strip_y + strip_h * 0.55, VIRTUAL_WIDTH, strip_h * 0.45],
                            uv_rect: [0.0, 0.0, 1.0, 1.0],
                            color: [0.0, 0.0, 0.0, 0.20 * a],
                            border_color: [0.0, 0.0, 0.0, 0.76 * a],
                            params: [0.0, 0.0, 5.0, 0.0],
                            color_adj: [0.0, 1.0, 1.0, 0.0],
                        };
                        post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                            &u_shade_bot,
                            &self.white_tex.view,
                            &self.white_tex.view,
                        )));

                        // 角色立绘（GPU 预合成消除接缝，按 characterWidth=1480 等比缩放并垂直平移 current_y）
                        let comp_key = CompositeKey {
                            layers: op
                                .layers
                                .iter()
                                .map(|p| (TextureKey::Asset(p.clone()), false, 0u32))
                                .collect(),
                        };
                        let char_w = op.character_width;
                        let char_x = (VIRTUAL_WIDTH - char_w) * 0.5;
                        let char_y = strip_y + op.current_y;
                        if let Some(comp) = self.composites.get(&comp_key) {
                            let aspect = (comp.tex.height.max(1) as f32) / (comp.tex.width.max(1) as f32);
                            let char_h = char_w * aspect;
                            let u_ch = QuadUniform {
                                rect: [char_x, char_y, char_w, char_h],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [1.0, 1.0, 1.0, a],
                                border_color: [0.0; 4],
                                params: [0.0; 4],
                                color_adj: [0.0, 1.0, 1.0, 1.0],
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
                                };
                                post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                    &u_ch,
                                    view,
                                    &self.white_tex.view,
                                )));
                            }
                        }

                        // 恢复全屏裁剪并绘制上下 1px 紫白微光边线
                        post_fx_ops.push(PostFxOp::Scissor([0, 0, rt_w, rt_h]));
                        for rule_y in [strip_y, strip_y + strip_h - 1.0] {
                            let u_rule = QuadUniform {
                                rect: [0.0, rule_y, VIRTUAL_WIDTH, 1.0],
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                color: [238.0 / 255.0, 234.0 / 255.0, 250.0 / 255.0, 0.28 * a],
                                border_color: [0.0; 4],
                                params: [0.0; 4],
                                color_adj: [0.0, 1.0, 1.0, 0.0],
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
                        rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: [0.36, 0.02, 0.02, fx.jolt_flash.clamp(0.0, 0.8)],
                        border_color: [0.0; 4],
                        params: [0.0, 0.0, 6.0, 0.0],
                        color_adj: [0.0, 1.0, 1.0, 0.0],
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
                                    rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                                    color: [1.0, 1.0, 1.0, 1.0],
                                    border_color: [0.0; 4],
                                    params: [0.0; 4],
                                    color_adj: [0.0, 1.0, 1.0, 1.0],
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

                // 5. SKS `fx` 场景滤镜（dreamy / blur / nostalgic / snowmosaic）
                if let Some(flt) = &sc.scene_filter {
                    let ai = flt.sample_intensity();
                    if ai > 0.005 {
                        match flt.kind {
                            saki_scene::SceneFilterKind::Dreamy => {
                                let u_glow = QuadUniform {
                                    rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                                    color: [0.92, 0.88, 1.0, 0.24 * ai],
                                    border_color: [0.0; 4],
                                    params: [0.0, 0.0, 4.0, 1.4],
                                    color_adj: [0.0, 1.0, 1.0, 0.0],
                                };
                                post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                    &u_glow,
                                    &self.white_tex.view,
                                    &self.white_tex.view,
                                )));
                                let u_haze = QuadUniform {
                                    rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                                    color: [1.0, 1.0, 1.0, 0.12 * ai],
                                    border_color: [0.0; 4],
                                    params: [0.0; 4],
                                    color_adj: [0.0, 1.0, 1.0, 0.0],
                                };
                                post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                    &u_haze,
                                    &self.white_tex.view,
                                    &self.white_tex.view,
                                )));
                            }
                            saki_scene::SceneFilterKind::Nostalgic => {
                                let u_warm = QuadUniform {
                                    rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                                    color: [0.96, 0.68, 0.30, 0.28 * ai],
                                    border_color: [0.0; 4],
                                    params: [0.0, 0.0, 4.0, 1.2],
                                    color_adj: [0.0, 1.0, 1.0, 0.0],
                                };
                                post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                    &u_warm,
                                    &self.white_tex.view,
                                    &self.white_tex.view,
                                )));
                                let u_tint = QuadUniform {
                                    rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                                    color: [0.85, 0.56, 0.22, 0.14 * ai],
                                    border_color: [0.0; 4],
                                    params: [0.0; 4],
                                    color_adj: [0.0, 1.0, 1.0, 0.0],
                                };
                                post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                    &u_tint,
                                    &self.white_tex.view,
                                    &self.white_tex.view,
                                )));
                            }
                            saki_scene::SceneFilterKind::Blur => {
                                // 真 GPU Kawase Blur 在 Pass 2 + Pass 3 场景叠层阶段执行（位于全部 UI 之下）
                            }
                            saki_scene::SceneFilterKind::SnowMosaic => {
                                let base_col = flt.color.unwrap_or([0.62, 0.65, 0.72, 1.0]);
                                let u_snow = QuadUniform {
                                    rect: [0.0, 0.0, VIRTUAL_WIDTH, VIRTUAL_HEIGHT],
                                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                                    color: base_col,
                                    border_color: [flt.elapsed, 0.0, 0.0, 0.0],
                                    params: [0.0, 0.0, 10.0, ai],
                                    color_adj: [0.0, 1.0, 1.0, 0.0],
                                };
                                post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                    &u_snow,
                                    &self.white_tex.view,
                                    &self.white_tex.view,
                                )));
                            }
                        }
                    }
                }

                // 6. SKS `with wipe` 旋转扇形擦除
                if fx.wipe_progress > 0.001 && fx.wipe_progress < 0.999 {
                    let u_wipe = QuadUniform {
                        rect: full_scene_rect,
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: [0.0, 0.0, 0.0, 1.0],
                        border_color: [0.0; 4],
                        params: [0.0, 0.0, 8.0, fx.wipe_progress],
                        color_adj: [0.0, 1.0, 1.0, 0.0],
                    };
                    post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                        &u_wipe,
                        &self.white_tex.view,
                        &self.white_tex.view,
                    )));
                }

                // 7. SKS `with blink` / `eyeopen` 双段睁眼转场（对齐原版 scene_transition_effects.dart:1282-1425，位于 Scene Pass 内不遮挡 UI）
                if fx.blink_progress > 0.001 && fx.blink_progress < 0.999 {
                    let p = fx.blink_progress.clamp(0.0, 1.0);
                    let [fx0, fy0, fw, fh] = full_scene_rect;
                    if p <= 0.5 {
                        // 前半段 0.0..=0.5：旧场景以 easeIn 淡入全黑闭眼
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
                            };
                            post_fx_ops.push(PostFxOp::Draw(self.create_quad_bg(
                                &u,
                                &self.white_tex.view,
                                &self.white_tex.view,
                            )));
                        }
                    } else {
                        // 后半段 0.5..1.0：已切换为新场景，上下眼睑以 easeOut 带柔和羽化睁开露出新场景
                        let t = ((p - 0.5) / 0.5).clamp(0.0, 1.0);
                        let inv = 1.0 - t;
                        let ease_out = 1.0 - inv * inv * (1.26 - 0.26 * inv);
                        let close_frac = (1.0 - ease_out).clamp(0.0, 1.0);
                        let half_h = fh * 0.5 * close_frac;
                        // 8% 屏幕高度羽化，同时在中点刚过时平滑展开避免 0.5 处出现明暗接缝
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

        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("scene_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &self.scene_rt.view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: 1.0,
                    }),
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
                rpass.set_pipeline(&self.nv12_pipeline);
                rpass.set_bind_group(0, &vg.bind_group, &[]);
                rpass.draw(0..3, 0..1);
                return;
            }
        }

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

        if let Some(cbg) = &cinematic_bg {
            rpass.set_pipeline(&self.cinematic_pipeline);
            rpass.set_bind_group(0, cbg, &[]);
            rpass.draw(0..3, 0..1);
        }

        if !post_fx_ops.is_empty() {
            rpass.set_pipeline(&self.quad_pipeline_alpha);
            rpass.set_bind_group(0, &screen_bg, &[]);
            rpass.set_scissor_rect(0, 0, self.scene_rt.width.max(1), self.scene_rt.height.max(1));
            for op in &post_fx_ops {
                match op {
                    PostFxOp::Scissor([x, y, w, h]) => rpass.set_scissor_rect(*x, *y, *w, *h),
                    PostFxOp::Draw(bg) => {
                        rpass.set_bind_group(1, bg, &[]);
                        rpass.draw(0..6, 0..1);
                    }
                }
            }
        }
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
        self.encode_blur_fullscreen_pass(
            encoder,
            &self.blur_pipeline,
            src_view,
            dst_view,
            [1.0 / 640.0, 1.0 / 360.0, radius, 0.0],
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
        scene_blur_alpha: f32,
        transparent_clear: bool,
        has_masked_backdrop: bool,
        ui_commands: &[UiDrawCommand],
    ) {
        self.last_video_rect = None;
        let (tw, th) = (target_size.0.max(1), target_size.1.max(1));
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
                pipe: u8, // 0=alpha, 1=multiply
                bg_idx: usize,
                start: u32,
                end: u32,
            },
            DrawVideoRect(wgpu::BindGroup),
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

        // 仅当有场景/视频时才把 scene_rt blit 到主画布（使用反算全屏 rect 避免 Cover 二次裁切）
        if has_scene {
            let bg_idx = get_or_create_bg(
                &self.device,
                &self.quad_inst_bgl,
                &self.linear_sampler,
                &self.nearest_sampler,
                &mut tex_bgs,
                &mut tex_bg_map,
                &self.scene_rt.view,
                &self.white_tex.view,
                false,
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
                },
            );
            // 真 GPU 场景模糊叠层（位于 scene_rt 之上、全部 UI 之下）
            if scene_blur_alpha > 0.005 {
                let blur_bg_idx = get_or_create_bg(
                    &self.device,
                    &self.quad_inst_bgl,
                    &self.linear_sampler,
                    &self.nearest_sampler,
                    &mut tex_bgs,
                    &mut tex_bg_map,
                    &self.blur_rt_b.view,
                    &self.white_tex.view,
                    false,
                );
                push_inst(
                    &mut instances,
                    &mut ops,
                    0,
                    blur_bg_idx,
                    QuadUniform {
                        rect: full_target_rect,
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, scene_blur_alpha.clamp(0.0, 1.0)],
                        border_color: [0.0; 4],
                        params: [0.0; 4],
                        color_adj: [0.0, 1.0, 1.0, 1.0],
                    },
                );
            }
        }

        let mut clip_stack: Vec<[u32; 4]> = vec![[0, 0, tw, th]];
        let mut emitted_scissor: [u32; 4] = [0, 0, tw, th];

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
                UiDrawCommand::Quad { .. } | UiDrawCommand::RotatedQuad { .. } => {
                    let (rect, uv, color, border_color, params, texture) = match cmd {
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
                            texture.as_ref(),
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
                            texture.as_ref(),
                        ),
                        _ => unreachable!(),
                    };
                    sync_scissor(&clip_stack, &mut emitted_scissor, &mut ops);
                    let (view, has_tex) = self.resolve_view_at(texture, elapsed_ms);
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
                            false,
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
                            false,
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
                                },
                            );
                        }
                    }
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
                            color: [1.0, 1.0, 1.0, *alpha],
                            border_color: [0.0; 4],
                            params: [0.0, 0.0, 3.0, *blend_t],
                            color_adj: [0.0, 1.0, 1.0, 1.0],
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
                        let bg_idx = if g.blur <= 0.01 {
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
                                border_color: [0.0; 4],
                                params: [0.0, 0.0, 1.0, g.blur],
                                color_adj: [0.0, 1.0, 1.0, 1.0],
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
                                    params: [0.0; 4],
                                    color_adj: [0.0, 1.0, 1.0, 1.0],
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
                            false,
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
                                    false,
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
                                    false,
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
                            alpha: [*alpha, 0.0, 0.0, 0.0],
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
                        ops.push(UiBatchOp::DrawVideoRect(bg));
                    } else if self.external_video_underlay {
                        // Web 端外部 liberika 画布底层透出：使用 mode=8 配合 BlendState::REPLACE 写回透明像素，让上层控制条继续浮于其上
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

        let render_target_view = if has_masked_backdrop {
            &self
                .ui_compose_rt
                .as_ref()
                .expect("ui_compose_rt ensured before MaskedBackdrop")
                .view
        } else {
            target_view
        };

        {
            let mut current_scissor: [u32; 4] = [0, 0, tw, th];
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
                if segment.is_empty() && !first_pass && has_masked_backdrop {
                    // 仅当末尾或连续空段无需开启无用的 RenderPass
                }
                if !segment.is_empty() {
                    let mut rp = begin_ui_rpass!(encoder, render_target_view, load, current_scissor);
                    let mut active_pipe = 0u8; // 0=inst_alpha, 1=inst_multiply, 2=video_rect, 3=inst_clear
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
                                    if active_pipe == 2 {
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
                            UiBatchOp::DrawVideoRect(bg) => {
                                if active_pipe != 2 {
                                    rp.set_pipeline(&self.nv12_rect_pipeline);
                                    rp.set_bind_group(
                                        0,
                                        video_screen_bg.as_ref().unwrap_or(&self.ui_screen_bg),
                                        &[],
                                    );
                                    active_pipe = 2;
                                    active_bg = None;
                                }
                                rp.set_bind_group(1, bg, &[]);
                                rp.draw(0..6, 0..1);
                                draw_calls += 1;
                            }
                            UiBatchOp::FlushAndBlur => {}
                        }
                    }
                } else if matches!(load, wgpu::LoadOp::Clear(_)) {
                    // 空 UI 帧仍需执行一次清屏
                    let _rp = begin_ui_rpass!(encoder, render_target_view, load, current_scissor);
                }
            }
        }

        if has_masked_backdrop {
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
}
