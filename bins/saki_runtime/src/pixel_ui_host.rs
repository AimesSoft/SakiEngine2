//! 通用像素画中画（Pixel PiP）原生界面宿主适配层。
//!
//! 仅在 `vm.project_config.uses_pixel_ui()` 为真时启用，
//! 负责衔接 `PixelUiRuntime` 与 `saki_runtime` / `saki_renderer` / `saki_video` / `saki_app`：
//! - 三通道视频池：`bg_video`（主菜单配置驱动无缝循环）、`crt_video`（动态扫描线循环）、`glitch_video`（故障转场倍速播放）；
//! - 窗口壳动作执行、文件日志开关与 `.sks` 行尾主角表情标签安全回写；
//! - `save_thumb://` 存档缩略图纹理注册与含 UI 离屏缩略图捕获；
//! - 350ms / 8px 双击检测与键盘/光标/边缘缩放方向映射。

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use saki_app::{
    AppAction, AppCursor, AppKey, AppResizeDirection, CursorIcon, CustomCursorId,
    NativeCursorImage, ResizeDirection, rotate_rgba_90_cw,
};
use saki_assets::{AssetStore, ProjectConfig};
use saki_renderer::{CrtOverlayParams, SakiRenderer, TextureKey};
use saki_ui_native::pixel_ui::{
    NATIVE_CURSOR_DP, PixelCrtRequest, PixelCursorKind, PixelFrameOutput, PixelGlitchRequest,
    PixelHostAction, PixelHostInput, PixelUiRuntime, ResizeEdge,
    compute_top_bar_height_px_with_dpi, compute_top_bar_logical_height_with_dpi, stage_dialogue,
};
use saki_video::{VideoOpenOptions, VideoPlayer, VideoStatus, create_default_video_player};
use saki_vm::{ActiveScreen, GameVm, UiCommand, UiSoundKind};

/// 像素 UI 原生硬件自定义光标槽位 ID。
pub const PIXEL_CURSOR_DEFAULT_ID: CustomCursorId = CustomCursorId(1);
pub const PIXEL_CURSOR_RESIZE_NS_ID: CustomCursorId = CustomCursorId(2);
pub const PIXEL_CURSOR_RESIZE_EW_ID: CustomCursorId = CustomCursorId(3);
pub const PIXEL_CURSOR_RESIZE_NESW_ID: CustomCursorId = CustomCursorId(4);
pub const PIXEL_CURSOR_RESIZE_NWSE_ID: CustomCursorId = CustomCursorId(5);
pub const PIXEL_CURSOR_CLICK_ID: CustomCursorId = CustomCursorId(6);
pub const PIXEL_CURSOR_MOVE_ID: CustomCursorId = CustomCursorId(7);
/// 原生自定义光标统一目标逻辑边长（dp），与 `saki_ui_native::pixel_ui::NATIVE_CURSOR_DP` (37.0 dp) 严格对齐。
const PIXEL_CURSOR_TARGET_LOGICAL_DIM: u32 = NATIVE_CURSOR_DP as u32;

/// 双击检测时间窗口（毫秒）与位移阈值（逻辑像素）。
const DOUBLE_CLICK_MAX_MS: u128 = 350;
const DOUBLE_CLICK_MAX_DIST: f32 = 8.0;
/// 宿主二次兜底重开循环视频的防抖冷却窗口（毫秒）。
const VIDEO_REOPEN_COOLDOWN_MS: u128 = 500;

/// 解析设置项 `vm.ui.settings.aspect_ratio` 为目标纵横比（`free` / 空 / 未识别返回 `None`）。
pub(crate) fn parse_aspect_ratio_setting(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("free")
        || trimmed.eq_ignore_ascii_case("auto")
    {
        return None;
    }
    match trimmed {
        "5:4" | "5_4" => return Some(5.0 / 4.0),
        "16:10" | "16_10" => return Some(16.0 / 10.0),
        "16:9" | "16_9" => return Some(16.0 / 9.0),
        _ => {}
    }
    let sep = if trimmed.contains(':') {
        ':'
    } else if trimmed.contains('_') {
        '_'
    } else {
        return None;
    };
    let (w_str, h_str) = trimmed.split_once(sep)?;
    let w: f32 = w_str.trim().parse().ok()?;
    let h: f32 = h_str.trim().parse().ok()?;
    if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
        let aspect = w / h;
        if aspect.is_finite() && aspect > 0.05 && aspect < 20.0 {
            return Some(aspect);
        }
    }
    None
}

/// 根据当前全屏状态、物理目标尺寸、顶栏物理高度与设置比例，计算当前帧动态逻辑画布 `(logical_w, logical_h)`。
///
/// - 全屏态：直接采用物理内容区真实比例 `target_w / content_h`（且顶栏高度固定按 0 处理），实现无黑边且零拉伸；
/// - 窗口态：优先解析 `aspect_ratio_setting`（如 `5:4` → `1.25`、`16:10` → `1.6`、`16:9` → `16/9`），
///   若为 `free`、空字符串或未识别，则回退到扣除顶栏后的真实内容区比例 `target_w / content_h`；
/// - `logical_w` 夹紧在 `[base_h * 0.5, base_h * 4.0]`。
pub(crate) fn compute_dynamic_logical_size(
    base_h: f32,
    target_w: u32,
    target_h: u32,
    top_inset_px: f32,
    is_fullscreen: bool,
    aspect_ratio_setting: &str,
) -> (f32, f32) {
    let base_h = if base_h.is_finite() && base_h >= 1.0 {
        base_h
    } else {
        1080.0
    };
    let tw = target_w.max(1) as f32;
    let th = target_h.max(1) as f32;
    let effective_top_inset = if is_fullscreen || !top_inset_px.is_finite() {
        0.0
    } else {
        top_inset_px.clamp(0.0, (th - 1.0).max(0.0))
    };
    let content_h = (th - effective_top_inset).max(1.0);
    let effective_aspect = if is_fullscreen {
        tw / content_h
    } else {
        parse_aspect_ratio_setting(aspect_ratio_setting).unwrap_or_else(|| tw / content_h)
    };
    let logical_w = (base_h * effective_aspect).clamp(base_h * 0.5, base_h * 4.0);
    (logical_w, base_h)
}

/// 在给定物理窗口尺寸 `(target_w, target_h)` 与 DPI 缩放因子 `window_scale_factor` 下，
/// 对自定义无边框顶栏的物理像素高度做不动点收敛（最多 4 轮，误差 < 0.01 px）。
///
/// 供 `AppController::content_top_inset_px_for_size` 与 `build_and_sync_frame` 共用，
/// 确保 `saki_app` 窗口缩放/等比最大化与渲染器首帧完全一致、零黑边。
pub(crate) fn converge_top_bar_height_px(
    base_h: f32,
    target_w: u32,
    target_h: u32,
    window_scale_factor: f32,
    is_fullscreen: bool,
    aspect_ratio_setting: &str,
) -> f32 {
    if is_fullscreen {
        return 0.0;
    }
    let sf = if window_scale_factor.is_finite() && window_scale_factor > 0.0 {
        window_scale_factor.max(0.5)
    } else {
        1.0
    };
    let tw = target_w.max(1) as f32;
    let th = target_h.max(1) as f32;
    let mut top_inset_px = 0.0_f32;
    for _ in 0..4 {
        let (lw, lh) = compute_dynamic_logical_size(
            base_h,
            target_w,
            target_h,
            top_inset_px,
            false,
            aspect_ratio_setting,
        );
        let content_h = (th - top_inset_px).max(1.0);
        let scale = (tw / lw.max(1.0)).min(content_h / lh.max(1.0)).max(0.5);
        let next = compute_top_bar_height_px_with_dpi(false, [scale, scale], sf);
        if (next - top_inset_px).abs() <= 0.01 {
            top_inset_px = next;
            break;
        }
        top_inset_px = next;
    }
    top_inset_px
}

/// 顶栏背景源图相对路径与垂直三段拉伸的顶部固定区高度（与 `overlays.rs:67` 一致）。
const TOP_BAR_ASSET_REL: &str = "gui/windows/bar.png";
const TOP_BAR_DEFAULT_TOP_CAP: u32 = 20;

/// 从顶栏背景图 `top_cap` 区域扫描缓存的 `alpha == 0` 透明像素镂空模板。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TopBarCutoutTemplate {
    pub(crate) src_w: u32,
    pub(crate) src_h: u32,
    pub(crate) top_cap: u32,
    /// 合并后的透明像素矩形列表 `[sx, sy, sw, sh]`（源图坐标，满足 `sy + sh <= top_cap`）。
    pub(crate) rects: Vec<[u32; 4]>,
}

/// 扫描顶栏背景图 `top_cap` 区域（`y < top_cap`）内所有 `alpha == 0` 的连续水平/垂直合并透明块。
///
/// 例如对 `1920×39` 的 `bar.png` 会自动精准提取出左右上角 4 块：
/// `[6, 0, 6, 6]`、`[1908, 0, 6, 6]`、`[0, 6, 6, 6]`、`[1914, 6, 6, 6]`，通用且零硬编码。
pub(crate) fn extract_top_bar_transparent_rects(
    src_w: u32,
    src_h: u32,
    rgba: &[u8],
    top_cap: u32,
) -> Vec<[u32; 4]> {
    let w = src_w as usize;
    let h = src_h as usize;
    if w == 0 || h == 0 || top_cap == 0 || rgba.len() < w.saturating_mul(h).saturating_mul(4) {
        return Vec::new();
    }
    let scan_h = (top_cap as usize).min(h);
    // active: (x0, x1, y0, height)
    let mut active: Vec<(u32, u32, u32, u32)> = Vec::new();
    let mut finished: Vec<[u32; 4]> = Vec::new();

    for y in 0..scan_h {
        let mut row_runs: Vec<(u32, u32)> = Vec::new();
        let row_off = y * w * 4;
        let mut x = 0usize;
        while x < w {
            if rgba[row_off + x * 4 + 3] == 0 {
                let x0 = x as u32;
                while x < w && rgba[row_off + x * 4 + 3] == 0 {
                    x += 1;
                }
                row_runs.push((x0, x as u32));
            } else {
                x += 1;
            }
        }

        let mut next_active: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(row_runs.len());
        let mut matched_prev = vec![false; active.len()];
        for &(x0, x1) in &row_runs {
            if let Some(pos) = active
                .iter()
                .enumerate()
                .position(|(i, &(ax0, ax1, _, _))| !matched_prev[i] && ax0 == x0 && ax1 == x1)
            {
                matched_prev[pos] = true;
                let (_, _, ay0, ah) = active[pos];
                next_active.push((x0, x1, ay0, ah + 1));
            } else {
                next_active.push((x0, x1, y as u32, 1));
            }
        }
        for (i, &(ax0, ax1, ay0, ah)) in active.iter().enumerate() {
            if !matched_prev[i] {
                finished.push([ax0, ay0, ax1 - ax0, ah]);
            }
        }
        active = next_active;
    }

    for (ax0, ax1, ay0, ah) in active {
        finished.push([ax0, ay0, ax1 - ax0, ah]);
    }
    finished.sort_by_key(|r| (r[1], r[0], r[2], r[3]));
    finished
}

fn load_top_bar_cutout_template(
    store: &dyn AssetStore,
    asset_roots: &[PathBuf],
) -> Option<TopBarCutoutTemplate> {
    let bytes = read_cursor_asset_bytes(store, asset_roots, TOP_BAR_ASSET_REL)?;
    let (src_w, src_h, rgba) = saki_assets::decode_rgba8(&bytes).ok()?;
    let top_cap = TOP_BAR_DEFAULT_TOP_CAP.min(src_h);
    let rects = extract_top_bar_transparent_rects(src_w, src_h, &rgba, top_cap);
    if rects.is_empty() {
        return None;
    }
    Some(TopBarCutoutTemplate {
        src_w,
        src_h,
        top_cap,
        rects,
    })
}

/// 严格按与 `overlays.rs:67`（`push_vertical_pixel_stretch`）和 `encode_top_bar_pass`
/// （`ViewportFit::Stretch`）完全一致的坐标映射，把源图 `top_cap` 区域透明块映射到物理客户区裁切矩形。
pub(crate) fn compute_top_bar_cutout_rects_px(
    template: &TopBarCutoutTemplate,
    base_h: f32,
    inner_w_px: u32,
    inner_h_px: u32,
    window_scale_factor: f32,
    is_fullscreen: bool,
    aspect_ratio_setting: &str,
) -> Vec<[i32; 4]> {
    if is_fullscreen
        || inner_w_px == 0
        || inner_h_px == 0
        || template.src_w == 0
        || template.top_cap == 0
        || template.rects.is_empty()
    {
        return Vec::new();
    }
    let sf = if window_scale_factor.is_finite() && window_scale_factor > 0.0 {
        window_scale_factor.max(0.5)
    } else {
        1.0
    };
    let raw_inset_px = converge_top_bar_height_px(
        base_h,
        inner_w_px,
        inner_h_px,
        sf,
        false,
        aspect_ratio_setting,
    );
    let inset_px = raw_inset_px.min(inner_h_px.saturating_sub(1) as f32);
    if inset_px <= 0.5 {
        return Vec::new();
    }

    let (logical_w, logical_h) = compute_dynamic_logical_size(
        base_h,
        inner_w_px,
        inner_h_px,
        inset_px,
        false,
        aspect_ratio_setting,
    );
    let content_h_px = (inner_h_px as f32 - inset_px).max(1.0);
    let scale = (inner_w_px as f32 / logical_w.max(1.0))
        .min(content_h_px / logical_h.max(1.0))
        .max(1e-4);
    let bar_h = compute_top_bar_logical_height_with_dpi(false, [scale, scale], sf).max(1.0);

    let src_w = template.src_w as f32;
    let top_cap = template.top_cap as f32;
    let dst_top = (top_cap * (logical_w / src_w)).min(bar_h * 0.5);
    let dst_top_px = (dst_top / bar_h) * inset_px;
    if dst_top_px <= 0.0 {
        return Vec::new();
    }

    let max_w = inner_w_px as i32;
    let max_h = inner_h_px as i32;
    let mut out = Vec::with_capacity(template.rects.len());
    for &[sx, sy, sw, sh] in &template.rects {
        let x0 = (((sx as f32 / src_w) * inner_w_px as f32).round() as i32).clamp(0, max_w);
        let x1 = ((((sx + sw) as f32 / src_w) * inner_w_px as f32).round() as i32).clamp(0, max_w);
        let y0 = (((sy as f32 / top_cap) * dst_top_px).round() as i32).clamp(0, max_h);
        let y1 = ((((sy + sh) as f32 / top_cap) * dst_top_px).round() as i32).clamp(0, max_h);
        if x1 > x0 && y1 > y0 {
            out.push([x0, y0, x1 - x0, y1 - y0]);
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BgVideoRenderSync {
    None,
    Show,
    Clear,
}

pub struct PixelUiRuntimeHost {
    pub ui: PixelUiRuntime,
    bg_video: Box<dyn VideoPlayer>,
    bg_video_open: bool,
    bg_video_ready: bool,
    bg_video_path: Option<String>,
    bg_video_reported_pos_secs: f32,
    bg_video_restart_guard_at: Option<Instant>,
    bg_video_last_seek_at: Option<Instant>,
    bg_video_last_reopen_at: Option<Instant>,
    bg_video_paused_by_occlusion: bool,
    bg_video_paused_by_loading: bool,
    crt_video: Box<dyn VideoPlayer>,
    crt_video_open: bool,
    crt_video_path: Option<String>,
    crt_video_last_reopen_at: Option<Instant>,
    crt_video_paused_by_occlusion: bool,
    glitch_video: Box<dyn VideoPlayer>,
    glitch_active: bool,
    glitch_elapsed: f32,
    glitch_duration: f32,
    glitch_last_nonce: u64,
    glitch_selector: u64,
    window_occluded: bool,
    last_wall_frame: Option<Instant>,
    pub cursor_visible: bool,
    pub active_cursor: PixelCursorKind,
    cursor_in_window: bool,
    window_focused: bool,
    native_cursors: HashMap<CustomCursorId, NativeCursorImage>,
    top_bar_cutout: Option<TopBarCutoutTemplate>,
    pub is_maximized: bool,
    pub window_scale_factor: f32,
    last_target_size: Option<(u32, u32)>,
    pub window_resize_edge: Option<ResizeEdge>,
    pub shift_held: bool,
    last_left_click: Option<(Instant, [f32; 2])>,
    fps_smooth: f32,
    file_log_enabled: bool,
    file_log_path: PathBuf,
    project_root: PathBuf,
    is_dev_mode: bool,
    last_crt_top_inset: f32,
    save_thumbnails_active: bool,
    synced_save_thumb_keys: HashSet<String>,
}

impl PixelUiRuntimeHost {
    pub fn new(
        vm: &GameVm,
        asset_roots: Vec<PathBuf>,
        project_root: PathBuf,
        saves_dir: &Path,
        is_dev_mode: bool,
        config: Arc<ProjectConfig>,
    ) -> Self {
        let native_cursors = if vm.project_config.custom_cursor {
            load_pixel_native_cursors(vm.assets.as_ref(), &asset_roots)
        } else {
            HashMap::new()
        };
        let top_bar_cutout = if vm.project_config.borderless_chrome {
            load_top_bar_cutout_template(vm.assets.as_ref(), &asset_roots)
        } else {
            None
        };
        let mut ui = PixelUiRuntime::new(
            asset_roots,
            Some(vm.assets.clone()),
            project_root.clone(),
            config,
        );
        let (base_w, base_h) = ui.base_logical_size();
        let init_aspect = parse_aspect_ratio_setting(&vm.ui.settings.aspect_ratio)
            .unwrap_or_else(|| (base_w / base_h.max(1.0)).clamp(0.5, 4.0));
        let init_w = (base_h * init_aspect).clamp(base_h * 0.5, base_h * 4.0);
        ui.set_runtime_logical_size(init_w, base_h);
        let file_log_enabled = vm
            .ui
            .extended
            .as_ref()
            .map(|ext| ext.settings.windows_file_log)
            .unwrap_or(vm.ui.settings.file_logging);
        let file_log_path = saves_dir.join("runtime.log");
        let host = Self {
            ui,
            bg_video: create_default_video_player(),
            bg_video_open: false,
            bg_video_ready: false,
            bg_video_path: None,
            bg_video_reported_pos_secs: 0.0,
            bg_video_restart_guard_at: None,
            bg_video_last_seek_at: None,
            bg_video_last_reopen_at: None,
            bg_video_paused_by_occlusion: false,
            bg_video_paused_by_loading: false,
            crt_video: create_default_video_player(),
            crt_video_open: false,
            crt_video_path: None,
            crt_video_last_reopen_at: None,
            crt_video_paused_by_occlusion: false,
            glitch_video: create_default_video_player(),
            glitch_active: false,
            glitch_elapsed: 0.0,
            glitch_duration: 0.15,
            glitch_last_nonce: 0,
            glitch_selector: 0,
            window_occluded: false,
            last_wall_frame: None,
            cursor_visible: true,
            active_cursor: PixelCursorKind::Default,
            cursor_in_window: true,
            window_focused: true,
            native_cursors,
            top_bar_cutout,
            is_maximized: false,
            window_scale_factor: 1.0,
            last_target_size: None,
            window_resize_edge: None,
            shift_held: false,
            last_left_click: None,
            fps_smooth: 60.0,
            file_log_enabled,
            file_log_path,
            project_root,
            is_dev_mode,
            last_crt_top_inset: 0.0,
            save_thumbnails_active: false,
            synced_save_thumb_keys: HashSet::new(),
        };
        if host.file_log_enabled {
            host.append_log("Pixel UI runtime host initialized");
        }
        host
    }

    pub fn window_aspect(&self, vm: &GameVm) -> Option<f32> {
        parse_aspect_ratio_setting(&vm.ui.settings.aspect_ratio)
    }

    /// 计算启动时窗口逻辑尺寸（内容区严格保持当前画面比例，并在非全屏态预先加上独立顶栏高度，
    /// 彻底消除启动首帧因顶栏压缩内容区高度导致的左右黑边）。
    pub fn initial_window_size(&self, vm: &GameVm) -> (u32, u32) {
        let (base_w, base_h) = self.ui.base_logical_size();
        let content_h = 720.0_f32;
        let aspect = self
            .window_aspect(vm)
            .unwrap_or_else(|| (base_w / base_h.max(1.0)).clamp(0.5, 4.0));
        let content_w = (content_h * aspect).round().max(800.0);
        let top_bar_dp = if vm.ui.settings.fullscreen {
            0.0
        } else {
            let ui_scale_dp = (content_h / base_h.max(1.0)).max(0.25);
            compute_top_bar_height_px_with_dpi(false, [ui_scale_dp, ui_scale_dp], 1.0)
        };
        (content_w as u32, (content_h + top_bar_dp).round() as u32)
    }

    /// 在 GPU 渲染器就绪时应用像素画中画管线配置（动态虚拟画布尺寸、底色、最近邻采样与独立顶栏 CRT 对齐）。
    pub fn configure_renderer(&mut self, vm: &mut GameVm, renderer: &mut SakiRenderer) {
        let cfg = &vm.project_config;
        let (base_w, base_h) = self.ui.base_logical_size();
        let init_aspect = self
            .window_aspect(vm)
            .unwrap_or_else(|| (base_w / base_h.max(1.0)).clamp(0.5, 4.0));
        let init_w = (base_h * init_aspect).clamp(base_h * 0.5, base_h * 4.0);
        self.ui.set_runtime_logical_size(init_w, base_h);
        renderer.set_virtual_canvas_size(init_w, base_h);
        vm.scene.set_virtual_canvas_size(init_w, base_h);
        let init_top_inset_px = if vm.ui.settings.fullscreen {
            0.0
        } else {
            let sf = self.window_scale_factor.max(0.5);
            let init_scale = (720.0 * sf / base_h.max(1.0)).max(0.5);
            compute_top_bar_height_px_with_dpi(false, [init_scale, init_scale], sf)
        };
        renderer.set_content_top_inset_px(init_top_inset_px);
        let (init_win_w, init_win_h) = self.initial_window_size(vm);
        let sf = self.window_scale_factor.max(0.5);
        let init_top_dp = init_top_inset_px / sf;
        let init_content_w_dp = (init_win_w as f32).max(1.0);
        let init_content_h_dp = (init_win_h as f32 - init_top_dp).max(1.0);
        self.ui
            .set_cursor_dp_metrics(init_content_w_dp, init_content_h_dp, NATIVE_CURSOR_DP);
        renderer.set_clear_color(cfg.effective_clear_color());
        renderer.set_nearest_sampling(cfg.nearest_sampling);
        // 独立顶栏改由 content_top_inset_px + Pass 5 精确隔离，legacy crt_top_inset 归零防止双重偏移
        renderer.set_crt_top_inset(0.0);
        self.last_crt_top_inset = 0.0;
    }

    /// 计算给定物理窗口客户区尺寸 `(inner_w_px, inner_h_px)` 与 DPI 缩放因子 `scale_factor` 下，
    /// 像素 UI 自定义无边框顶栏应占据的精确物理像素高度（经不动点收敛，与 `build_and_sync_frame` 100% 一致）。
    pub fn content_top_inset_px_for_size(
        &self,
        vm: &GameVm,
        inner_w_px: u32,
        inner_h_px: u32,
        scale_factor: f64,
    ) -> Option<f32> {
        if vm.ui.settings.fullscreen {
            return Some(0.0);
        }
        let sf = if scale_factor.is_finite() && scale_factor > 0.0 {
            (scale_factor as f32).max(0.5)
        } else {
            self.window_scale_factor.max(0.5)
        };
        let (_, base_h) = self.ui.base_logical_size();
        Some(converge_top_bar_height_px(
            base_h,
            inner_w_px,
            inner_h_px,
            sf,
            false,
            &vm.ui.settings.aspect_ratio,
        ))
    }

    /// 计算在给定物理窗口客户区尺寸 `(inner_w_px, inner_h_px)` 与 DPI 缩放因子 `scale_factor` 下，
    /// 像素 UI 自定义无边框顶栏左右上角需要从窗口区域裁除（真镂空）的物理像素矩形列表 `[x, y, w, h]`。
    pub fn window_cutout_rects_px(
        &self,
        vm: &GameVm,
        inner_w_px: u32,
        inner_h_px: u32,
        scale_factor: f64,
    ) -> Vec<[i32; 4]> {
        if !vm.project_config.borderless_chrome
            || vm.ui.settings.fullscreen
            || inner_w_px == 0
            || inner_h_px == 0
        {
            return Vec::new();
        }
        let Some(ref template) = self.top_bar_cutout else {
            return Vec::new();
        };
        let sf = if scale_factor.is_finite() && scale_factor > 0.0 {
            (scale_factor as f32).max(0.5)
        } else {
            self.window_scale_factor.max(0.5)
        };
        let (_, base_h) = self.ui.base_logical_size();
        compute_top_bar_cutout_rects_px(
            template,
            base_h,
            inner_w_px,
            inner_h_px,
            sf,
            false,
            &vm.ui.settings.aspect_ratio,
        )
    }

    /// 响应窗口 DPI 缩放变化：同步 `window_scale_factor` 并立即刷新光标逻辑 dp 换算基线。
    pub fn on_scale_factor_changed(&mut self, scale_factor: f64, vm: &GameVm) {
        let sf = if scale_factor.is_finite() && scale_factor > 0.0 {
            (scale_factor as f32).max(0.5)
        } else {
            1.0
        };
        self.window_scale_factor = sf;
        if let Some((tw, th)) = self.last_target_size {
            let is_fullscreen = vm.ui.settings.fullscreen;
            let (_, base_h) = self.ui.base_logical_size();
            let top_inset_px = converge_top_bar_height_px(
                base_h,
                tw,
                th,
                sf,
                is_fullscreen,
                &vm.ui.settings.aspect_ratio,
            );
            let (lw, lh) = compute_dynamic_logical_size(
                base_h,
                tw,
                th,
                top_inset_px,
                is_fullscreen,
                &vm.ui.settings.aspect_ratio,
            );
            let content_h_px = (th.max(1) as f32 - top_inset_px).max(1.0);
            let scale = (tw.max(1) as f32 / lw.max(1.0))
                .min(content_h_px / lh.max(1.0))
                .max(1e-4);
            let content_w_dp = ((lw * scale) / sf).max(1.0);
            let content_h_dp = ((lh * scale) / sf).max(1.0);
            self.ui
                .set_cursor_dp_metrics(content_w_dp, content_h_dp, NATIVE_CURSOR_DP);
        }
    }

    pub fn keep_window_aspect(&self, vm: &GameVm) -> Option<f32> {
        let mode = vm
            .ui
            .extended
            .as_ref()
            .map(|ext| ext.settings.window_resize_mode.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("keep_aspect");
        if mode.eq_ignore_ascii_case("free") {
            return None;
        }
        let raw_aspect = vm.ui.settings.aspect_ratio.trim();
        if raw_aspect.eq_ignore_ascii_case("free") || raw_aspect.eq_ignore_ascii_case("auto") {
            return None;
        }
        self.window_aspect(vm).or_else(|| {
            let (bw, bh) = self.ui.base_logical_size();
            Some((bw / bh.max(1.0)).clamp(0.5, 4.0))
        })
    }

    pub fn borderless_resize_exclusion_rect(&self) -> [f32; 4] {
        // 覆盖独立顶栏右上角 3 颗窗口控制按钮（统一坐标系中顶栏位于 y ∈ [-bar_h, 0)）
        let (lw, _) = self.ui.logical_size();
        [lw - 280.0, -64.0, 280.0, 100.0]
    }

    fn sync_cursor_state(&mut self) {
        self.active_cursor = self.ui.current_cursor(self.window_resize_edge);
        self.cursor_visible = self.ui.current_cursor_visible(self.window_resize_edge);
    }

    pub fn on_window_resized_edge_cursor(&mut self, edge: Option<ResizeDirection>) {
        self.window_resize_edge = edge.map(map_winit_resize_edge);
        self.sync_cursor_state();
    }

    /// 响应鼠标移动并立即按最近一帧命中热区同步 `active_cursor` 与 `cursor_visible`（零帧延迟驱动混合光标切换）。
    pub fn on_pointer_move(&mut self, pos: [f32; 2], vm: &GameVm) {
        self.ui.handle_pointer_move(pos, &vm.ui);
        self.sync_cursor_state();
    }

    /// 响应鼠标进入或移出窗口：移出窗口时立即清空光标拖尾、恢复原生系统光标并停止悬停 GPU 自绘。
    pub fn on_cursor_in_window_changed(&mut self, in_window: bool) {
        self.cursor_in_window = in_window;
        self.ui
            .set_cursor_in_window(self.cursor_in_window && self.window_focused);
        if !in_window {
            self.ui.clear_cursor_trail();
        }
        self.sync_cursor_state();
    }

    /// 响应窗口焦点变化：失焦时取消全部拖拽、清空光标拖尾、停止悬停 GPU 自绘并恢复原生系统光标。
    pub fn on_focus_changed(&mut self, focused: bool) {
        self.window_focused = focused;
        self.ui
            .set_cursor_in_window(self.cursor_in_window && self.window_focused);
        if !focused {
            self.shift_held = false;
            self.ui.clear_cursor_trail();
            self.ui.cancel_all_drags();
        }
        self.sync_cursor_state();
    }

    /// 返回指定原生自定义光标槽位的源位图数据。
    pub fn native_cursor_image(&self, id: CustomCursorId) -> Option<NativeCursorImage> {
        self.native_cursors.get(&id).cloned()
    }

    /// 根据当前窗口边缘缩放方向与 `active_cursor` 映射至 OS 原生光标（资源缺失时自动优雅回退到系统光标）。
    pub fn desired_cursor(
        &self,
        custom_cursor_enabled: bool,
        resize_dir: Option<ResizeDirection>,
    ) -> AppCursor {
        let kind = if let Some(dir) = resize_dir {
            PixelCursorKind::from_resize_edge(map_winit_resize_edge(dir))
        } else {
            self.active_cursor
        };
        let fallback = match kind {
            PixelCursorKind::Click => CursorIcon::Pointer,
            PixelCursorKind::Move => CursorIcon::Move,
            PixelCursorKind::ResizeNS => CursorIcon::NsResize,
            PixelCursorKind::ResizeEW => CursorIcon::EwResize,
            PixelCursorKind::ResizeNESW => CursorIcon::NeswResize,
            PixelCursorKind::ResizeNWSE => CursorIcon::NwseResize,
            PixelCursorKind::Default | PixelCursorKind::TooltipOnly => CursorIcon::Default,
        };
        if !custom_cursor_enabled {
            return AppCursor::System(fallback);
        }
        let id = match kind {
            PixelCursorKind::ResizeNS => PIXEL_CURSOR_RESIZE_NS_ID,
            PixelCursorKind::ResizeEW => PIXEL_CURSOR_RESIZE_EW_ID,
            PixelCursorKind::ResizeNESW => PIXEL_CURSOR_RESIZE_NESW_ID,
            PixelCursorKind::ResizeNWSE => PIXEL_CURSOR_RESIZE_NWSE_ID,
            PixelCursorKind::Click => {
                if self.native_cursors.contains_key(&PIXEL_CURSOR_CLICK_ID) {
                    PIXEL_CURSOR_CLICK_ID
                } else {
                    PIXEL_CURSOR_DEFAULT_ID
                }
            }
            PixelCursorKind::Move => {
                if self.native_cursors.contains_key(&PIXEL_CURSOR_MOVE_ID) {
                    PIXEL_CURSOR_MOVE_ID
                } else {
                    PIXEL_CURSOR_DEFAULT_ID
                }
            }
            PixelCursorKind::Default | PixelCursorKind::TooltipOnly => PIXEL_CURSOR_DEFAULT_ID,
        };
        if self.native_cursors.contains_key(&id) {
            AppCursor::Custom { id, fallback }
        } else {
            AppCursor::System(fallback)
        }
    }

    /// 响应系统窗口遮挡状态变化：遮挡时暂停活跃的 `bg_video` / `crt_video`、清空光标拖尾与墙钟帧间隔基线；
    /// 恢复可见时清空墙钟基线并按需恢复/安全重开先前因遮挡暂停的视频流。
    pub fn on_occluded_changed(&mut self, occluded: bool) {
        self.window_occluded = occluded;
        self.last_wall_frame = None;
        if occluded {
            self.ui.clear_cursor_trail();
            if self.bg_video_open
                && matches!(
                    self.bg_video.status(),
                    VideoStatus::Playing | VideoStatus::Opening
                )
            {
                self.bg_video.pause();
                self.bg_video_paused_by_occlusion = true;
            }
            if self.crt_video_open
                && matches!(
                    self.crt_video.status(),
                    VideoStatus::Playing | VideoStatus::Opening
                )
            {
                self.crt_video.pause();
                self.crt_video_paused_by_occlusion = true;
            }
        } else {
            if self.bg_video_paused_by_occlusion {
                self.bg_video_paused_by_occlusion = false;
                if self.bg_video_open && !self.bg_video_paused_by_loading {
                    self.bg_video.resume();
                    if matches!(self.bg_video.status(), VideoStatus::Error | VideoStatus::Ended) {
                        let _ = self.reopen_bg_video_from_loop_start(true);
                    }
                }
            }
            if self.crt_video_paused_by_occlusion {
                self.crt_video_paused_by_occlusion = false;
                if self.crt_video_open {
                    self.crt_video.resume();
                    if matches!(self.crt_video.status(), VideoStatus::Error | VideoStatus::Ended) {
                        let _ = self.reopen_crt_video(true);
                    }
                }
            }
        }
    }

    /// 采样真实墙钟帧间隔（秒，首次或遮挡刚恢复后为 `0.0`）并更新平滑 FPS。
    pub(crate) fn sample_wall_frame_interval(&mut self, now: Instant, fallback_dt: f32) -> f32 {
        let frame_interval_secs = match self.last_wall_frame {
            Some(prev) => now.saturating_duration_since(prev).as_secs_f32(),
            None => 0.0,
        };
        self.last_wall_frame = Some(now);

        let sample_dt = if frame_interval_secs.is_finite()
            && (0.0001..2.0).contains(&frame_interval_secs)
        {
            Some(frame_interval_secs)
        } else if fallback_dt.is_finite() && (0.0001..2.0).contains(&fallback_dt) {
            Some(fallback_dt)
        } else {
            None
        };
        if let Some(dt_secs) = sample_dt {
            let inst_fps = (1.0 / dt_secs).clamp(0.5, 9999.0);
            self.fps_smooth = self.fps_smooth * 0.9 + inst_fps * 0.1;
        }
        frame_interval_secs
    }

    /// 宿主二次兜底：前台可见时若 `bg_video` 意外进入 `Ended` / `Error`，先尝试 `seek(loop_start)` + `resume()`，
    /// 仍失败则带防抖安全重开并直接从 `loop_start_secs` 起播（避免重播开场片段）。
    pub(crate) fn recover_bg_video_if_needed(&mut self) {
        if self.window_occluded || !self.bg_video_open || self.bg_video_paused_by_loading {
            return;
        }
        if matches!(self.bg_video.status(), VideoStatus::Ended | VideoStatus::Error) {
            let loop_start = self.ui.config.pixel_ui.main_menu.loop_start_secs.max(0.0);
            self.bg_video.seek_secs(loop_start as f64);
            self.bg_video.resume();
            self.bg_video_last_seek_at = Some(Instant::now());
            if matches!(self.bg_video.status(), VideoStatus::Ended | VideoStatus::Error) {
                let _ = self.reopen_bg_video_from_loop_start(false);
            }
        }
    }

    /// 宿主二次兜底：前台可见时若 `crt_video` 意外进入 `Ended` / `Error`，带防抖安全重开循环播放。
    pub(crate) fn recover_crt_video_if_needed(&mut self) {
        if self.window_occluded || !self.crt_video_open {
            return;
        }
        if matches!(self.crt_video.status(), VideoStatus::Ended | VideoStatus::Error) {
            let _ = self.reopen_crt_video(false);
        }
    }

    fn reopen_bg_video_from_start(&mut self, force: bool) -> bool {
        if !force
            && self
                .bg_video_last_reopen_at
                .is_some_and(|t| t.elapsed().as_millis() < VIDEO_REOPEN_COOLDOWN_MS)
        {
            return false;
        }
        let Some(path) = self.bg_video_path.clone() else {
            return false;
        };
        let loop_start = self.ui.config.pixel_ui.main_menu.loop_start_secs.max(0.0);
        let opts = VideoOpenOptions {
            looping: true,
            start_secs: 0.0,
            playback_rate: 1.0,
            muted: true,
        };
        let now = Instant::now();
        self.bg_video_last_reopen_at = Some(now);
        match self.bg_video.open_with_options(&path, opts) {
            Ok(()) => {
                self.bg_video.set_loop_start_secs(loop_start as f64);
                self.bg_video_open = true;
                self.bg_video_reported_pos_secs = 0.0;
                self.bg_video_restart_guard_at = Some(now);
                self.bg_video_last_seek_at = None;
                self.append_log(&format!("bg_video reopened at 0.00s: {path}"));
                true
            }
            Err(e) => {
                eprintln!("[saki_runtime] 从 0.0s 重开主菜单背景视频失败: {e}");
                self.append_log(&format!("bg_video restart reopen error: {e}"));
                false
            }
        }
    }

    fn reopen_bg_video_from_loop_start(&mut self, force: bool) -> bool {
        if !force
            && self
                .bg_video_last_reopen_at
                .is_some_and(|t| t.elapsed().as_millis() < VIDEO_REOPEN_COOLDOWN_MS)
        {
            return false;
        }
        let Some(path) = self.bg_video_path.clone() else {
            return false;
        };
        let loop_start = self.ui.config.pixel_ui.main_menu.loop_start_secs.max(0.0);
        let opts = VideoOpenOptions {
            looping: true,
            start_secs: loop_start as f64,
            playback_rate: 1.0,
            muted: true,
        };
        let now = Instant::now();
        self.bg_video_last_reopen_at = Some(now);
        match self.bg_video.open_with_options(&path, opts) {
            Ok(()) => {
                self.bg_video.set_loop_start_secs(loop_start as f64);
                self.bg_video_open = true;
                self.bg_video_last_seek_at = Some(now);
                self.append_log(&format!("bg_video reopened at {loop_start:.2}s: {path}"));
                true
            }
            Err(e) => {
                eprintln!("[saki_runtime] 重开主菜单背景视频失败: {e}");
                self.append_log(&format!("bg_video reopen error: {e}"));
                false
            }
        }
    }

    fn reopen_crt_video(&mut self, force: bool) -> bool {
        if !force
            && self
                .crt_video_last_reopen_at
                .is_some_and(|t| t.elapsed().as_millis() < VIDEO_REOPEN_COOLDOWN_MS)
        {
            return false;
        }
        let Some(path) = self.crt_video_path.clone() else {
            return false;
        };
        let opts = VideoOpenOptions {
            looping: true,
            start_secs: 0.0,
            playback_rate: 1.0,
            muted: true,
        };
        self.crt_video_last_reopen_at = Some(Instant::now());
        match self.crt_video.open_with_options(&path, opts) {
            Ok(()) => {
                self.crt_video_open = true;
                self.append_log(&format!("crt_video reopened: {path}"));
                true
            }
            Err(e) => {
                eprintln!("[saki_runtime] 重开 CRT 动态扫描线视频失败: {e}");
                self.append_log(&format!("crt_video reopen error: {e}"));
                false
            }
        }
    }

    /// 供左键按下时做 350ms / 8px 双击检测并路由到 `PixelUiRuntime`。
    pub fn on_pointer_down(&mut self, pos: [f32; 2], right_button: bool, vm: &GameVm) {
        if !right_button {
            let now = Instant::now();
            let is_double = self.last_left_click.is_some_and(|(prev_at, prev_pos)| {
                let dx = pos[0] - prev_pos[0];
                let dy = pos[1] - prev_pos[1];
                now.duration_since(prev_at).as_millis() <= DOUBLE_CLICK_MAX_MS
                    && (dx * dx + dy * dy).sqrt() <= DOUBLE_CLICK_MAX_DIST
            });
            if is_double {
                self.last_left_click = None;
                self.ui.handle_double_click(pos, &vm.ui);
                self.sync_cursor_state();
                return;
            }
            self.last_left_click = Some((now, pos));
        }
        self.ui.handle_pointer_down(pos, right_button, &vm.ui);
        self.sync_cursor_state();
    }

    /// 左键松开时通知 `PixelUiRuntime` 结束交互/拖拽，并立即落盘防抖中的持久化设置。
    pub fn on_pointer_up(&mut self, pos: [f32; 2], vm: &mut GameVm) {
        self.ui.handle_pointer_up(pos, &vm.ui);
        self.sync_cursor_state();
        vm.flush_persistent_settings();
    }

    /// 取消进行中的单指指针交互（例如触屏第二根手指落下切入双指捏合）。
    pub fn on_pointer_cancel(&mut self) {
        self.last_left_click = None;
        self.ui.cancel_all_drags();
        self.sync_cursor_state();
    }

    /// 隐藏 UI 状态下处理触控板/触屏双指捏合缩放与同步平移。
    pub fn on_pinch(
        &mut self,
        pos: [f32; 2],
        scale_factor: f32,
        pan_delta: [f32; 2],
        vm: &GameVm,
    ) {
        self.ui.handle_pinch(pos, scale_factor, pan_delta, &vm.ui);
        self.sync_cursor_state();
    }

    /// 提前取出输入阶段在 `PixelUiRuntime` 内堆积的 VM 命令，
    /// 供 `main.rs` 在每帧 `vm.dispatch` 前消费，彻底消除滑块 1 帧视觉滞后。
    pub fn drain_pending_vm_commands(&mut self) -> Vec<UiCommand> {
        self.ui.take_pending_vm_commands()
    }

    /// 捕获存档缩略图：若 `save_thumbnail_include_ui == true`，生成不含顶栏、菜单空间与光标的
    /// 纯「外围底图 + 画中画舞台背景/边框 + 破框立绘 + 对话框」UI 绘制指令并离屏渲染 640×360 PNG。
    pub fn capture_save_thumbnail(
        &mut self,
        vm: &GameVm,
        renderer: &mut SakiRenderer,
    ) -> Option<Vec<u8>> {
        let prev_crt = renderer.crt_overlay().clone();
        let prev_vp = renderer.stage_viewport();
        let prev_backdrop = renderer.stage_backdrop_texture().cloned();
        let prev_border = renderer.stage_border();
        let prev_top_inset = renderer.content_top_inset_px();
        let prev_glitch_op = if self.glitch_active { 1.0 } else { 0.0 };

        renderer.set_crt_overlay(CrtOverlayParams::default());
        renderer.set_glitch_video_opacity(0.0);
        renderer.set_content_top_inset_px(0.0);
        renderer.clear_top_bar_commands();
        renderer.clear_stage_chrome_commands();

        let has_stage_bg = vm.ui.in_game
            && !vm.ui.video_playing
            && vm
                .ui
                .extended
                .as_ref()
                .is_some_and(|ext| ext.should_use_stage_viewport());
        if has_stage_bg {
            let (lw, lh) = self.ui.logical_size();
            let (rect, u_scale) = stage_dialogue::compute_stage_frame_rect(lw, lh, true);
            renderer.set_stage_viewport(Some(rect));
            let backdrop_tex = self
                .ui
                .config
                .pixel_ui
                .stage_backdrop
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|p| TextureKey::Asset(p.to_string()));
            renderer.set_stage_backdrop_texture(backdrop_tex);
            let border_color = self.ui.stage_border_color();
            if border_color[3] > 0.001 {
                renderer.set_stage_border(Some(border_color), (2.0 * u_scale).clamp(1.5, 6.0));
            } else {
                renderer.set_stage_border(None, 0.0);
            }
        } else {
            renderer.set_stage_viewport(None);
            renderer.set_stage_backdrop_texture(None);
            renderer.set_stage_border(None, 0.0);
        }

        let ui_cmds = if vm.project_config.save_thumbnail_include_ui {
            let layers = self.ui.build_save_thumbnail_layers(&vm.ui);
            self.flush_text_uploads(renderer);
            renderer.set_stage_chrome_commands(layers.stage_chrome_commands);
            layers.commands
        } else {
            Vec::new()
        };

        let png = renderer
            .render_offscreen_png(
                640,
                360,
                Some(&vm.scene),
                Some(vm.assets.as_ref()),
                &ui_cmds,
            )
            .ok();

        renderer.clear_stage_chrome_commands();
        renderer.set_crt_overlay(prev_crt);
        renderer.set_stage_viewport(prev_vp);
        renderer.set_stage_backdrop_texture(prev_backdrop);
        renderer.set_stage_border(prev_border.0, prev_border.1);
        renderer.set_content_top_inset_px(prev_top_inset);
        renderer.set_glitch_video_opacity(prev_glitch_op);
        png
    }

    /// 仅在当前处于存/读档界面时按需注册并上传本页 `save_thumb://...` 缩略图纹理；
    /// 离开存档页时清理宿主侧缩略图记录并确保释放 VM 中驻留的 PNG 缓冲。
    pub fn sync_save_thumbnail_textures(&mut self, vm: &mut GameVm, renderer: &mut SakiRenderer) {
        let on_save_load = matches!(vm.ui.screen, ActiveScreen::Save | ActiveScreen::Load);
        if !on_save_load {
            if self.save_thumbnails_active {
                self.save_thumbnails_active = false;
                self.synced_save_thumb_keys.clear();
                vm.release_save_thumbnails();
            }
            return;
        }
        self.save_thumbnails_active = true;
        let mut pending: Vec<(TextureKey, Vec<u8>)> = Vec::new();
        for slot in &vm.ui.save_slots {
            if let (Some(key_str), Some(png)) = (&slot.thumbnail_path, &slot.thumbnail_png) {
                if key_str.starts_with("save_thumb://") {
                    let key = TextureKey::Named(key_str.clone());
                    if !renderer.has_texture(&key) {
                        pending.push((key, png.clone()));
                    }
                    self.synced_save_thumb_keys.insert(key_str.clone());
                }
            }
        }
        if !pending.is_empty() {
            renderer.prefetch_png_bytes(pending);
        }
    }

    /// 每帧构建像素 UI 帧、同步三路视频池、推送字形、音效、舞台视口、VM 命令与宿主动作。
    pub fn build_and_sync_frame(
        &mut self,
        dt: f32,
        target_size: (u32, u32),
        vm: &mut GameVm,
        renderer: &mut SakiRenderer,
        pending_commands: &mut Vec<UiCommand>,
        app_actions: &mut Vec<AppAction>,
    ) -> PixelFrameOutput {
        // 1. 采样真实墙钟帧间隔、更新平滑 FPS 与故障视频进度
        let frame_interval_secs = self.sample_wall_frame_interval(Instant::now(), dt);
        self.tick_glitch_video(dt, renderer);

        // 2. 推进主菜单背景视频帧（若处于打开态），上传后立即归还 3 槽复用池，避免主线程 drop 帧缓冲
        if self.bg_video_open {
            if let Some(frame) = self.bg_video.poll_video_frame() {
                renderer.upload_bg_video_frame(&frame);
                self.bg_video.recycle_video_frame(frame);
                self.bg_video_ready = true;
            }
            let _ = self.bg_video.poll_audio_chunks();
            self.recover_bg_video_if_needed();
        }

        // 3. 推进 CRT 动态扫描线视频帧（若处于打开态），上传后立即归还缓冲池
        if self.crt_video_open {
            if let Some(frame) = self.crt_video.poll_video_frame() {
                renderer.upload_crt_video_frame(&frame);
                self.crt_video.recycle_video_frame(frame);
            }
            let _ = self.crt_video.poll_audio_chunks();
            self.recover_crt_video_if_needed();
        }

        // 4. 先经不动点收敛同步顶栏物理高度，再计算当前帧动态逻辑画布并写入三方唯一真相，
        // 最后从 ui_vt 提取真实缩放并同步舞台内容区屏幕逻辑尺寸（dp）供 GPU 光标拖尾与 Click GIF 精确换算
        let target_w = target_size.0.max(1);
        let target_h = target_size.1.max(1);
        self.last_target_size = Some((target_w, target_h));
        let is_fullscreen = vm.ui.settings.fullscreen;
        let (_, base_h) = self.ui.base_logical_size();

        let mut top_inset_px = converge_top_bar_height_px(
            base_h,
            target_w,
            target_h,
            self.window_scale_factor,
            is_fullscreen,
            &vm.ui.settings.aspect_ratio,
        );
        renderer.set_content_top_inset_px(top_inset_px);

        let (mut logical_w, mut logical_h) = compute_dynamic_logical_size(
            base_h,
            target_w,
            target_h,
            top_inset_px,
            is_fullscreen,
            &vm.ui.settings.aspect_ratio,
        );
        self.ui.set_runtime_logical_size(logical_w, logical_h);
        renderer.set_virtual_canvas_size(logical_w, logical_h);
        vm.scene.set_virtual_canvas_size(logical_w, logical_h);

        let mut ui_vt = renderer.ui_viewport_transform(target_w, target_h);

        // 窗口态下若扣除顶栏后的等比缩放使顶栏物理高度产生轻微变化，做一次确定性收敛以消除任何误差或帧间抖动
        if !is_fullscreen {
            let clamped_scale = [ui_vt.scale_x.max(0.5), ui_vt.scale_y.max(0.5)];
            let refined_top_inset =
                compute_top_bar_height_px_with_dpi(false, clamped_scale, self.window_scale_factor);
            if (refined_top_inset - top_inset_px).abs() > 0.05 {
                top_inset_px = refined_top_inset;
                renderer.set_content_top_inset_px(top_inset_px);
                let (w2, h2) = compute_dynamic_logical_size(
                    base_h,
                    target_w,
                    target_h,
                    top_inset_px,
                    false,
                    &vm.ui.settings.aspect_ratio,
                );
                logical_w = w2;
                logical_h = h2;
                self.ui.set_runtime_logical_size(logical_w, logical_h);
                renderer.set_virtual_canvas_size(logical_w, logical_h);
                vm.scene.set_virtual_canvas_size(logical_w, logical_h);
                ui_vt = renderer.ui_viewport_transform(target_w, target_h);
            }
        }

        let sf = self.window_scale_factor.max(0.5);
        let content_w_dp = ((logical_w * ui_vt.scale_x.max(1e-4)) / sf).max(1.0);
        let content_h_dp = ((logical_h * ui_vt.scale_y.max(1e-4)) / sf).max(1.0);
        self.ui
            .set_cursor_dp_metrics(content_w_dp, content_h_dp, NATIVE_CURSOR_DP);
        let pixel_scale = [ui_vt.scale_x.max(1e-4), ui_vt.scale_y.max(1e-4)];

        let glitch_progress = if self.glitch_active {
            (self.glitch_elapsed / self.glitch_duration.max(0.05)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let host_input = PixelHostInput {
            bg_video_pos_secs: self.current_bg_video_pos_secs(),
            bg_video_ready: self.bg_video_ready,
            glitch_active: self.glitch_active,
            glitch_progress,
            is_fullscreen,
            is_maximized: self.is_maximized,
            window_resize_edge: self.window_resize_edge,
            fps: self.fps_smooth,
            dt,
            frame_interval_secs,
            is_dev_mode: self.is_dev_mode,
            pixel_scale,
            window_scale_factor: self.window_scale_factor,
        };

        let mut out = self.ui.build_frame(&vm.ui, &host_input);
        self.cursor_visible = out.cursor_visible;
        self.active_cursor = out.active_cursor;

        // 5. 主动驱逐一次性过渡纹理，上传字形图集、按需同步存档缩略图纹理，并按帧预算泵入后台预解码纹理
        for key in &out.evict_textures {
            renderer.evict_texture(key);
        }
        self.flush_text_uploads(renderer);
        self.sync_save_thumbnail_textures(vm, renderer);
        renderer.pump_prefetched_textures_budget(5.0);

        // 6. 同步独立无边框顶栏与内容区分离（全屏时置零并清空顶栏）
        if !vm.ui.settings.fullscreen
            && out.top_bar_height_px > 0.0
            && !out.top_bar_commands.is_empty()
        {
            renderer.set_content_top_inset_px(out.top_bar_height_px);
            renderer.set_top_bar_commands(
                std::mem::take(&mut out.top_bar_commands),
                [logical_w, out.top_bar_virtual_height.max(1.0)],
            );
        } else {
            renderer.set_content_top_inset_px(0.0);
            renderer.clear_top_bar_commands();
        }

        // 7. 同步外围底图、主题配置的舞台边框颜色、Stage Chrome 挂件通道与画中画舞台视口
        renderer.set_stage_backdrop_texture(
            out.stage_backdrop_asset
                .as_deref()
                .map(|p| TextureKey::Asset(p.to_string())),
        );
        if let Some((_, border_w)) = out.stage_border {
            if out.stage_border_color[3] > 0.001 {
                renderer.set_stage_border(Some(out.stage_border_color), border_w);
            } else {
                renderer.set_stage_border(None, 0.0);
            }
        } else {
            renderer.set_stage_border(None, 0.0);
        }
        renderer.set_stage_chrome_commands(std::mem::take(&mut out.stage_chrome_commands));
        let stage_vp = if out.stage_viewport_active {
            out.stage_viewport_rect.or(vm.project_config.stage_viewport)
        } else {
            None
        };
        renderer.set_stage_viewport(stage_vp);

        // 8. 同步加载期主菜单 BGM 门控与三通道视频池状态（bg_video / crt_video / glitch_video）
        vm.set_external_loading_blocking(out.want_main_menu_bgm_blocked);
        self.sync_bg_video(
            vm,
            renderer,
            out.want_bg_video,
            out.want_bg_video_seek,
            out.want_bg_video_restart,
            out.want_bg_video_paused,
        );
        self.sync_crt_overlay(vm, renderer, &out.crt_params);
        if let Some(ref req) = out.want_glitch_trigger {
            self.trigger_glitch_video(vm, renderer, req);
        }

        // 9. 播放 UI 音效
        for sound_key in &out.sounds {
            play_pixel_ui_sound(vm, sound_key);
        }

        // 10. 派发 VM 命令与宿主动作
        if !out.vm_commands.is_empty() {
            pending_commands.extend(out.vm_commands.iter().cloned());
        }
        self.execute_host_actions(&out.host_actions, vm, app_actions);

        out
    }

    pub fn flush_text_uploads(&mut self, renderer: &mut SakiRenderer) {
        for up in self.ui.take_text_uploads() {
            renderer.update_glyph_atlas_region(up.x, up.y, up.w, up.h, &up.rgba);
        }
    }

    /// 返回当前帧应上报给 `PixelUiRuntime` 的主菜单背景视频进度（秒）。
    ///
    /// 当刚触发 `want_bg_video_restart` 复位到 `0.0s` 时，异步解码线程可能仍有旧时间点（如 `> 4.8s`）的
    /// 残留 PTS / `PositionChanged` 事件在途；在 1.0s 保护窗口内若读到远超 `elapsed + 0.5s` 的旧进度，
    /// 强制归零为 `0.0s`，防止主菜单首帧误判已过开场节点而提前跳过左侧按钮淡入动画。
    pub(crate) fn current_bg_video_pos_secs(&mut self) -> f32 {
        if !self.bg_video_open {
            self.bg_video_reported_pos_secs = 0.0;
            self.bg_video_restart_guard_at = None;
            return 0.0;
        }
        if self.bg_video_paused_by_loading {
            self.bg_video_reported_pos_secs = 0.0;
            return 0.0;
        }
        let raw_pos = self.bg_video.position_secs().max(0.0) as f32;
        if let Some(restart_at) = self.bg_video_restart_guard_at {
            let elapsed = restart_at.elapsed().as_secs_f32();
            if elapsed >= 1.0 {
                self.bg_video_restart_guard_at = None;
            } else if raw_pos > elapsed + 0.5 {
                self.bg_video_reported_pos_secs = 0.0;
                return 0.0;
            }
        }
        self.bg_video_reported_pos_secs = raw_pos;
        raw_pos
    }

    pub(crate) fn sync_bg_video_state(
        &mut self,
        vm: &GameVm,
        want_bg: bool,
        want_seek: Option<f32>,
        want_restart: bool,
        want_bg_video_paused: bool,
    ) -> BgVideoRenderSync {
        if want_bg {
            let mut render_sync = BgVideoRenderSync::None;
            let mut just_opened = false;
            if !self.bg_video_open {
                if let Some(bg_rel) = self.ui.main_menu_bg_video().map(str::to_string) {
                    if let Some(path) = resolve_video_disk_path(vm, &bg_rel) {
                        let opts = VideoOpenOptions {
                            looping: true,
                            start_secs: 0.0,
                            playback_rate: 1.0,
                            muted: true,
                        };
                        match self.bg_video.open_with_options(&path, opts) {
                            Ok(()) => {
                                let loop_start =
                                    self.ui.config.pixel_ui.main_menu.loop_start_secs.max(0.0);
                                self.bg_video.set_loop_start_secs(loop_start as f64);
                                self.bg_video_open = true;
                                self.bg_video_ready = false;
                                self.bg_video_path = Some(path.clone());
                                self.bg_video_reported_pos_secs = 0.0;
                                self.bg_video_restart_guard_at = Some(Instant::now());
                                self.bg_video_last_seek_at = None;
                                self.bg_video_last_reopen_at = None;
                                self.bg_video_paused_by_occlusion = false;
                                self.bg_video_paused_by_loading = false;
                                just_opened = true;
                                render_sync = BgVideoRenderSync::Show;
                                self.append_log(&format!("bg_video opened: {path}"));
                            }
                            Err(e) => {
                                eprintln!("[saki_runtime] 打开主菜单背景视频失败: {e}");
                                self.append_log(&format!("bg_video open error: {e}"));
                            }
                        }
                    } else {
                        eprintln!("[saki_runtime] 未找到主菜单视频资源: {bg_rel}");
                    }
                }
            }
            if want_bg_video_paused {
                // Startup Loading 遮盖期间：允许打开并预热首帧直到 bg_video_ready，
                // 首帧就绪后立即暂停并锁定在 0.0s，等待 Loading 释放瞬间正式起播。
                if want_restart {
                    self.bg_video_reported_pos_secs = 0.0;
                    self.bg_video_restart_guard_at = Some(Instant::now());
                    self.bg_video_last_seek_at = None;
                    if !just_opened && self.bg_video_open && self.bg_video.position_secs() > 0.05 {
                        self.bg_video.seek_secs(0.0);
                    }
                }
                if self.bg_video_open && self.bg_video_ready && !self.bg_video_paused_by_loading {
                    if self.bg_video.position_secs() > 0.05 {
                        self.bg_video.seek_secs(0.0);
                    }
                    self.bg_video.pause();
                    self.bg_video_paused_by_loading = true;
                    self.bg_video_reported_pos_secs = 0.0;
                    self.bg_video_restart_guard_at = Some(Instant::now());
                }
            } else {
                let mut resumed_from_loading = false;
                if self.bg_video_paused_by_loading {
                    self.bg_video_paused_by_loading = false;
                    resumed_from_loading = true;
                    self.bg_video_reported_pos_secs = 0.0;
                    self.bg_video_restart_guard_at = Some(Instant::now());
                    self.bg_video_last_seek_at = None;
                    if self.bg_video_open {
                        if self.bg_video.position_secs() > 0.05 {
                            self.bg_video.seek_secs(0.0);
                        }
                        if self.window_occluded {
                            self.bg_video_paused_by_occlusion = true;
                        } else {
                            self.bg_video.resume();
                            if matches!(
                                self.bg_video.status(),
                                VideoStatus::Ended | VideoStatus::Error
                            ) {
                                let _ = self.reopen_bg_video_from_start(true);
                            }
                        }
                    }
                }
                if !resumed_from_loading && want_restart {
                    // 返主菜单 / 启动加载页释放瞬间要求精确从 0.0s 重播：无视 180ms seek 防抖，
                    // 立刻清零已上报进度缓存并启用残留旧 PTS 屏蔽窗口。
                    self.bg_video_reported_pos_secs = 0.0;
                    self.bg_video_restart_guard_at = Some(Instant::now());
                    self.bg_video_last_seek_at = None;
                    if !just_opened && self.bg_video_open {
                        self.bg_video.seek_secs(0.0);
                        if !self.window_occluded
                            && matches!(
                                self.bg_video.status(),
                                VideoStatus::Paused | VideoStatus::Ended | VideoStatus::Error
                            )
                        {
                            self.bg_video.resume();
                            if matches!(
                                self.bg_video.status(),
                                VideoStatus::Ended | VideoStatus::Error
                            ) {
                                let _ = self.reopen_bg_video_from_start(true);
                            }
                        }
                    }
                } else if !resumed_from_loading {
                    if let Some(target_secs) = want_seek {
                        let debounced = self
                            .bg_video_last_seek_at
                            .is_some_and(|t| t.elapsed().as_millis() < 180);
                        if self.bg_video_open && !debounced {
                            if target_secs <= 0.05 {
                                self.bg_video_reported_pos_secs = 0.0;
                                self.bg_video_restart_guard_at = Some(Instant::now());
                            } else {
                                self.bg_video_restart_guard_at = None;
                            }
                            self.bg_video.seek_secs(target_secs as f64);
                            self.bg_video_last_seek_at = Some(Instant::now());
                        }
                    }
                }
            }
            render_sync
        } else if self.bg_video_open {
            self.bg_video.stop();
            self.bg_video_open = false;
            self.bg_video_ready = false;
            self.bg_video_path = None;
            self.bg_video_reported_pos_secs = 0.0;
            self.bg_video_restart_guard_at = None;
            self.bg_video_last_seek_at = None;
            self.bg_video_last_reopen_at = None;
            self.bg_video_paused_by_occlusion = false;
            self.bg_video_paused_by_loading = false;
            BgVideoRenderSync::Clear
        } else {
            self.bg_video_reported_pos_secs = 0.0;
            self.bg_video_restart_guard_at = None;
            self.bg_video_paused_by_loading = false;
            BgVideoRenderSync::None
        }
    }

    fn sync_bg_video(
        &mut self,
        vm: &GameVm,
        renderer: &mut SakiRenderer,
        want_bg: bool,
        want_seek: Option<f32>,
        want_restart: bool,
        want_bg_video_paused: bool,
    ) {
        match self.sync_bg_video_state(vm, want_bg, want_seek, want_restart, want_bg_video_paused) {
            BgVideoRenderSync::None => {}
            BgVideoRenderSync::Show => renderer.set_bg_video_visible(true),
            BgVideoRenderSync::Clear => renderer.clear_bg_video_frame(),
        }
    }

    fn sync_crt_overlay(
        &mut self,
        vm: &GameVm,
        renderer: &mut SakiRenderer,
        crt: &PixelCrtRequest,
    ) {
        // 独立顶栏已由 content_top_inset_px 物理隔离（且 Pass 5 在 CRT 之后绘制），
        // 故 legacy crt_top_inset 保持 0.0，确保 CRT content_uv 严格覆盖内容区无双重偏移。
        if self.last_crt_top_inset.abs() > 0.01 {
            renderer.set_crt_top_inset(0.0);
            self.last_crt_top_inset = 0.0;
        }

        let want_dyn = crt.enabled && crt.dynamic_opacity > 0.001;
        // 滑块拖动防抖：拖动期间不立刻在渲染线程同步 stop() / open_with_options() 重建视频解码器，
        // 仅即时调整 renderer 的 dynamic_opacity；待松手结束拖动后再真正启停 CRT 动态视频流。
        if !self.ui.is_dragging_slider() {
            if want_dyn {
                if !self.crt_video_open {
                    if let Some(crt_rel) = self.ui.crt_dynamic_video().map(str::to_string) {
                        if let Some(path) = resolve_video_disk_path(vm, &crt_rel) {
                            let opts = VideoOpenOptions {
                                looping: true,
                                start_secs: 0.0,
                                playback_rate: 1.0,
                                muted: true,
                            };
                            match self.crt_video.open_with_options(&path, opts) {
                                Ok(()) => {
                                    self.crt_video_open = true;
                                    self.crt_video_path = Some(path.clone());
                                    self.crt_video_last_reopen_at = None;
                                    self.crt_video_paused_by_occlusion = false;
                                    self.append_log(&format!("crt_video opened: {path}"));
                                }
                                Err(e) => {
                                    eprintln!("[saki_runtime] 打开 CRT 动态扫描线视频失败: {e}");
                                    self.append_log(&format!("crt_video open error: {e}"));
                                }
                            }
                        }
                    }
                }
            } else if self.crt_video_open {
                self.crt_video.stop();
                self.crt_video_open = false;
                self.crt_video_path = None;
                self.crt_video_last_reopen_at = None;
                self.crt_video_paused_by_occlusion = false;
                renderer.clear_crt_video_frame();
            }
        }

        if crt.enabled {
            let mut params = crt.to_renderer_params();
            if !want_dyn || !self.crt_video_open {
                params.dynamic_opacity = 0.0;
            }
            if params.static_opacity > 0.001 && params.static_texture.is_none() {
                if let Some(static_tex) = self
                    .ui
                    .config
                    .pixel_ui
                    .crt
                    .static_texture
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    params.static_texture = Some(TextureKey::Asset(static_tex.to_string()));
                }
            }
            renderer.set_crt_overlay(params);
        } else {
            renderer.set_crt_overlay(CrtOverlayParams::default());
        }
    }

    fn trigger_glitch_video(
        &mut self,
        vm: &GameVm,
        renderer: &mut SakiRenderer,
        req: &PixelGlitchRequest,
    ) {
        if req.nonce != 0 && req.nonce == self.glitch_last_nonce {
            return;
        }
        self.glitch_last_nonce = req.nonce;
        self.glitch_selector = self.glitch_selector.wrapping_add(1);

        let chosen_rel = if !req.video_path.trim().is_empty() {
            req.video_path.clone()
        } else {
            let candidates = &self.ui.config.pixel_ui.glitch_videos;
            if candidates.is_empty() {
                self.glitch_active = false;
                renderer.set_glitch_video_opacity(0.0);
                renderer.clear_glitch_video_frame();
                return;
            }
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64)
                .unwrap_or(0);
            candidates[((self.glitch_selector ^ nanos) as usize) % candidates.len()].clone()
        };

        let duration_secs = (req.duration_ms as f32 / 1000.0).max(0.05);
        let playback_rate = req.playback_rate.clamp(0.1, 16.0);

        if let Some(path) = resolve_video_disk_path(vm, &chosen_rel) {
            let opts = VideoOpenOptions {
                looping: false,
                start_secs: 0.0,
                playback_rate: playback_rate as f64,
                muted: true,
            };
            match self.glitch_video.open_with_options(&path, opts) {
                Ok(()) => {
                    self.glitch_active = true;
                    self.glitch_elapsed = 0.0;
                    self.glitch_duration = duration_secs;
                    renderer.set_glitch_video_opacity(1.0);
                    self.append_log(&format!(
                        "glitch_video triggered: {chosen_rel} ({}ms @ {:.1}x, rect={:?})",
                        req.duration_ms, playback_rate, req.target_rect
                    ));
                }
                Err(e) => {
                    eprintln!("[saki_runtime] 打开故障转场视频失败 ({chosen_rel}): {e}");
                    self.append_log(&format!("glitch_video open error: {e}"));
                    self.glitch_active = false;
                    renderer.set_glitch_video_opacity(0.0);
                    renderer.clear_glitch_video_frame();
                }
            }
        } else {
            self.glitch_active = false;
            renderer.set_glitch_video_opacity(0.0);
            renderer.clear_glitch_video_frame();
        }
    }

    fn tick_glitch_video(&mut self, dt: f32, renderer: &mut SakiRenderer) {
        if !self.glitch_active {
            return;
        }
        self.glitch_elapsed += dt;
        if let Some(frame) = self.glitch_video.poll_video_frame() {
            renderer.upload_glitch_video_frame(&frame);
            self.glitch_video.recycle_video_frame(frame);
        }
        let _ = self.glitch_video.poll_audio_chunks();

        let status = self.glitch_video.status();
        let finished = self.glitch_elapsed >= self.glitch_duration
            || self.glitch_elapsed >= 1.5
            || matches!(status, VideoStatus::Error)
            || (matches!(status, VideoStatus::Ended) && self.glitch_elapsed >= 0.03);
        if finished {
            self.glitch_video.stop();
            self.glitch_active = false;
            self.glitch_elapsed = 0.0;
            renderer.set_glitch_video_opacity(0.0);
            renderer.clear_glitch_video_frame();
        }
    }

    fn execute_host_actions(
        &mut self,
        actions: &[PixelHostAction],
        vm: &mut GameVm,
        app_actions: &mut Vec<AppAction>,
    ) {
        for act in actions {
            match act {
                PixelHostAction::DragWindow => {
                    app_actions.push(AppAction::DragWindow);
                }
                PixelHostAction::DragResizeWindow(edge) => {
                    app_actions.push(AppAction::DragResizeWindow(map_pixel_ui_resize_dir(*edge)));
                }
                PixelHostAction::MinimizeWindow => {
                    app_actions.push(AppAction::MinimizeWindow);
                }
                PixelHostAction::ToggleMaximizeWindow => {
                    app_actions.push(AppAction::ToggleMaximizeWindow);
                }
                PixelHostAction::ToggleFullscreen => {
                    let next = !vm.ui.settings.fullscreen;
                    // 仅经由 VM 派发 SetFullscreen，由 UiEvent::ToggleFullscreen 在 main.rs 统一推一次
                    // AppAction::SetFullscreen，避免双重推送导致全屏状态抖动。
                    vm.dispatch(UiCommand::SetFullscreen(next), None);
                }
                PixelHostAction::ForceQuit => {
                    self.append_log("ForceQuit requested after quit loading transition");
                    vm.flush_persistent_settings();
                    vm.flush_persistent();
                    app_actions.push(AppAction::ForceQuit);
                }
                PixelHostAction::SetKeepAspect(keep) => {
                    app_actions.push(AppAction::SetKeepAspect(if *keep {
                        self.window_aspect(vm).or_else(|| {
                            let (bw, bh) = self.ui.base_logical_size();
                            Some((bw / bh.max(1.0)).clamp(0.5, 4.0))
                        })
                    } else {
                        None
                    }));
                }
                PixelHostAction::SetWindowsFileLog(enabled) => {
                    if *enabled && !self.file_log_enabled {
                        self.file_log_enabled = true;
                        self.append_log("File logging enabled by user");
                    } else if !*enabled && self.file_log_enabled {
                        self.append_log("File logging disabled by user");
                        self.file_log_enabled = false;
                    }
                }
                PixelHostAction::WritePlayerExpressionTag {
                    script_path,
                    line,
                    tag,
                } => {
                    let allowed_tags: Vec<&str> = self
                        .ui
                        .config
                        .dialogue_ext
                        .protagonist_expressions
                        .iter()
                        .map(|e| e.tag.trim())
                        .filter(|t| !t.is_empty())
                        .collect();
                    match write_player_expression_tag(
                        &self.project_root,
                        script_path,
                        *line,
                        tag,
                        &allowed_tags,
                    ) {
                        Ok(written_path) => {
                            let msg = format!(
                                "已写回主角表情标签 `{tag}` -> {}:{}",
                                written_path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or(script_path),
                                line
                            );
                            self.append_log(&msg);
                            vm.show_toast(&msg);
                        }
                        Err(e) => {
                            let msg = format!("写回主角表情标签失败: {e}");
                            eprintln!("[saki_runtime] {msg}");
                            self.append_log(&msg);
                            vm.show_toast(&msg);
                        }
                    }
                }
            }
        }
    }

    pub fn append_log(&self, line: &str) {
        if !self.file_log_enabled {
            return;
        }
        if let Some(parent) = self.file_log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file_log_path)
        {
            let _ = writeln!(f, "[{secs}] {line}");
        }
    }
}

/// 按目标逻辑边长等比缩放原生光标逻辑尺寸（统一对齐 `NATIVE_CURSOR_DP = 37.0 dp`）。
///
/// 例如 `30×30` 的 `gui/mouse.png` 按最近邻放大至 `37×37 dp`（与 GPU 拖尾及 Click GIF 偏移严格一致），
/// `25×40` 的 `gui/mouse_updown.png` 缩放至 `23×37 dp`，`37×37` 的对角缩放图标保持 `37×37 dp`。
fn fit_cursor_logical_size(width: u32, height: u32, target_dim: u32) -> (u16, u16) {
    let w = width.max(1);
    let h = height.max(1);
    let target = target_dim.max(1);
    let max_edge = w.max(h);
    if max_edge == target {
        return (w.min(u16::MAX as u32) as u16, h.min(u16::MAX as u32) as u16);
    }
    let ratio = (target as f64) / (max_edge as f64);
    let lw = (w as f64 * ratio).round().clamp(1.0, target as f64) as u16;
    let lh = (h as f64 * ratio).round().clamp(1.0, target as f64) as u16;
    (lw, lh)
}

fn read_cursor_asset_bytes(
    store: &dyn AssetStore,
    asset_roots: &[PathBuf],
    rel: &str,
) -> Option<Vec<u8>> {
    if let Some((_, bytes)) = saki_assets::read_asset_bytes_resolved(store, rel, &["web_overlay"]) {
        return Some(bytes);
    }
    let candidates = saki_assets::expand_asset_path_candidates(rel, &["web_overlay"]);
    for root in asset_roots {
        for cand in &candidates {
            let full = root.join(cand);
            if full.is_file() {
                if let Ok(bytes) = fs::read(&full) {
                    return Some(bytes);
                }
            }
        }
    }
    None
}

/// 从工程资产加载 `pixel_ui` 的原生系统光标源图（统一按 `NATIVE_CURSOR_DP = 37 dp` 等比最近邻对齐，
/// 含 `ResizeEW` 的 90° 顺时针旋转版本，以及可选的悬停指针 `mouse_hover.png` / 移动指针 `move.png`）。
fn load_pixel_native_cursors(
    store: &dyn AssetStore,
    asset_roots: &[PathBuf],
) -> HashMap<CustomCursorId, NativeCursorImage> {
    let mut map = HashMap::new();

    // 1. 主指针：gui/mouse.png（30×30 -> 最近邻对齐至 37×37 dp，热点保持 (0, 0)）
    if let Some(bytes) = read_cursor_asset_bytes(store, asset_roots, "gui/mouse.png") {
        if let Ok((w, h, rgba)) = saki_assets::decode_rgba8(&bytes) {
            let (lw, lh) = fit_cursor_logical_size(w, h, PIXEL_CURSOR_TARGET_LOGICAL_DIM);
            map.insert(
                PIXEL_CURSOR_DEFAULT_ID,
                NativeCursorImage {
                    width: w,
                    height: h,
                    rgba,
                    logical_width: lw,
                    logical_height: lh,
                    hotspot_x: 0,
                    hotspot_y: 0,
                },
            );
        }
    }

    // 1b. 可选悬停指针（若工程提供静态悬停光标图 gui/mouse_hover.png 或 gui/mouse_click.png 则优先使用，否则 Click 态沿用 mouse.png）
    for rel in ["gui/mouse_hover.png", "gui/mouse_click.png"] {
        if let Some(bytes) = read_cursor_asset_bytes(store, asset_roots, rel) {
            if let Ok((w, h, rgba)) = saki_assets::decode_rgba8(&bytes) {
                let (lw, lh) = fit_cursor_logical_size(w, h, PIXEL_CURSOR_TARGET_LOGICAL_DIM);
                map.insert(
                    PIXEL_CURSOR_CLICK_ID,
                    NativeCursorImage {
                        width: w,
                        height: h,
                        rgba,
                        logical_width: lw,
                        logical_height: lh,
                        hotspot_x: 0,
                        hotspot_y: 0,
                    },
                );
                break;
            }
        }
    }

    // 1c. 可选移动指针（gui/move.png 或 gui/mouse_move.png，热点居中）
    for rel in ["gui/move.png", "gui/mouse_move.png"] {
        if let Some(bytes) = read_cursor_asset_bytes(store, asset_roots, rel) {
            if let Ok((w, h, rgba)) = saki_assets::decode_rgba8(&bytes) {
                let (lw, lh) = fit_cursor_logical_size(w, h, PIXEL_CURSOR_TARGET_LOGICAL_DIM);
                map.insert(
                    PIXEL_CURSOR_MOVE_ID,
                    NativeCursorImage {
                        width: w,
                        height: h,
                        rgba,
                        logical_width: lw,
                        logical_height: lh,
                        hotspot_x: lw / 2,
                        hotspot_y: lh / 2,
                    },
                );
                break;
            }
        }
    }

    // 2. 垂直与水平缩放：gui/mouse_updown.png（25×40 -> 逻辑 23×37；顺时针旋转 90° -> 40×25 -> 逻辑 37×23；热点居中）
    if let Some(bytes) = read_cursor_asset_bytes(store, asset_roots, "gui/mouse_updown.png") {
        if let Ok((w, h, rgba)) = saki_assets::decode_rgba8(&bytes) {
            if let Some((rw, rh, rot_rgba)) = rotate_rgba_90_cw(&rgba, w, h) {
                let (rlw, rlh) = fit_cursor_logical_size(rw, rh, PIXEL_CURSOR_TARGET_LOGICAL_DIM);
                map.insert(
                    PIXEL_CURSOR_RESIZE_EW_ID,
                    NativeCursorImage {
                        width: rw,
                        height: rh,
                        rgba: rot_rgba,
                        logical_width: rlw,
                        logical_height: rlh,
                        hotspot_x: rlw / 2,
                        hotspot_y: rlh / 2,
                    },
                );
            }
            let (lw, lh) = fit_cursor_logical_size(w, h, PIXEL_CURSOR_TARGET_LOGICAL_DIM);
            map.insert(
                PIXEL_CURSOR_RESIZE_NS_ID,
                NativeCursorImage {
                    width: w,
                    height: h,
                    rgba,
                    logical_width: lw,
                    logical_height: lh,
                    hotspot_x: lw / 2,
                    hotspot_y: lh / 2,
                },
            );
        }
    }

    // 3. 右上-左下对角缩放：gui/mouse_leftdown2righttop.png（37×37，热点居中 (18, 18)）
    if let Some(bytes) =
        read_cursor_asset_bytes(store, asset_roots, "gui/mouse_leftdown2righttop.png")
    {
        if let Ok((w, h, rgba)) = saki_assets::decode_rgba8(&bytes) {
            let (lw, lh) = fit_cursor_logical_size(w, h, PIXEL_CURSOR_TARGET_LOGICAL_DIM);
            map.insert(
                PIXEL_CURSOR_RESIZE_NESW_ID,
                NativeCursorImage {
                    width: w,
                    height: h,
                    rgba,
                    logical_width: lw,
                    logical_height: lh,
                    hotspot_x: lw / 2,
                    hotspot_y: lh / 2,
                },
            );
        }
    }

    // 4. 左上-右下对角缩放：gui/mouse_lefttop2rightdown.png（37×37，热点居中 (18, 18)）
    if let Some(bytes) =
        read_cursor_asset_bytes(store, asset_roots, "gui/mouse_lefttop2rightdown.png")
    {
        if let Ok((w, h, rgba)) = saki_assets::decode_rgba8(&bytes) {
            let (lw, lh) = fit_cursor_logical_size(w, h, PIXEL_CURSOR_TARGET_LOGICAL_DIM);
            map.insert(
                PIXEL_CURSOR_RESIZE_NWSE_ID,
                NativeCursorImage {
                    width: w,
                    height: h,
                    rgba,
                    logical_width: lw,
                    logical_height: lh,
                    hotspot_x: lw / 2,
                    hotspot_y: lh / 2,
                },
            );
        }
    }

    map
}

/// 将 `winit::window::ResizeDirection` 映射到 `PixelUiRuntime` 的 `ResizeEdge`。
pub fn map_winit_resize_edge(dir: ResizeDirection) -> ResizeEdge {
    match dir {
        ResizeDirection::North => ResizeEdge::North,
        ResizeDirection::South => ResizeEdge::South,
        ResizeDirection::East => ResizeEdge::East,
        ResizeDirection::West => ResizeEdge::West,
        ResizeDirection::NorthEast => ResizeEdge::NorthEast,
        ResizeDirection::NorthWest => ResizeEdge::NorthWest,
        ResizeDirection::SouthEast => ResizeEdge::SouthEast,
        ResizeDirection::SouthWest => ResizeEdge::SouthWest,
    }
}

/// 将像素界面 `ResizeEdge` 映射到 `saki_app::AppResizeDirection`。
pub fn map_pixel_ui_resize_dir(edge: ResizeEdge) -> AppResizeDirection {
    match edge {
        ResizeEdge::North => AppResizeDirection::North,
        ResizeEdge::South => AppResizeDirection::South,
        ResizeEdge::East => AppResizeDirection::East,
        ResizeEdge::West => AppResizeDirection::West,
        ResizeEdge::NorthEast => AppResizeDirection::NorthEast,
        ResizeEdge::NorthWest => AppResizeDirection::NorthWest,
        ResizeEdge::SouthEast => AppResizeDirection::SouthEast,
        ResizeEdge::SouthWest => AppResizeDirection::SouthWest,
    }
}

/// 将 `AppKey` 映射为 `PixelUiRuntime::handle_key_down` 期望的按键名称。
pub fn app_key_to_pixel_ui_str(key: &AppKey) -> Option<&str> {
    match key {
        AppKey::Enter => Some("Enter"),
        AppKey::Space => Some("Space"),
        AppKey::Escape => Some("Escape"),
        AppKey::Backspace => Some("Backspace"),
        AppKey::Delete => Some("Delete"),
        AppKey::Tab => Some("Tab"),
        AppKey::Up => Some("ArrowUp"),
        AppKey::Down => Some("ArrowDown"),
        AppKey::Left => Some("ArrowLeft"),
        AppKey::Right => Some("ArrowRight"),
        AppKey::Home => Some("Home"),
        AppKey::End => Some("End"),
        AppKey::PageUp => Some("PageUp"),
        AppKey::PageDown => Some("PageDown"),
        AppKey::F5 => Some("F5"),
        AppKey::F9 => Some("F9"),
        AppKey::F11 => Some("F11"),
        AppKey::F12 => Some("F12"),
        AppKey::Char(s) => Some(s.as_str()),
        AppKey::Control | AppKey::Super => None,
    }
}

/// 播放像素 UI 音效（优先映射至 `saki.config.json` 配置的 `UiSoundKind`，否则直接回落资产存储）。
fn play_pixel_ui_sound(vm: &GameVm, sound_key: &str) {
    if vm.ui.settings.all_muted {
        return;
    }
    let key = sound_key.trim();
    if key.is_empty() {
        return;
    }
    let played = match key {
        "ui_click" | "click" | "button" => vm.play_ui_sound(UiSoundKind::Button),
        "ui_hover" | "hover" => vm.play_ui_sound(UiSoundKind::Hover),
        "ui_back" | "back" | "switch" => vm.play_ui_sound(UiSoundKind::Switch),
        "ui_adjust" | "adjust" | "slider" => vm.play_ui_sound(UiSoundKind::Slider),
        _ => false,
    };
    if played {
        return;
    }
    if let Some(resolved) =
        saki_assets::resolve_audio_path_in_store(vm.assets.as_ref(), key, &["sound"])
    {
        let _ = vm
            .audio
            .play_ui_sound_from_store(vm.assets.as_ref(), &resolved, 1.0);
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x00000100000001b3;
    let mut hash = OFFSET_BASIS;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// 解析视频资产到可供 `liberika` 打开的本地磁盘路径（支持开发散文件与 `.sakipak` 临时解包缓存）。
fn resolve_video_disk_path(vm: &GameVm, rel: &str) -> Option<String> {
    let resolved = saki_assets::resolve_video_path_in_store(vm.assets.as_ref(), rel)?;

    if let Some(p) = vm.assets.resolve_disk_path(&resolved) {
        if p.is_file() {
            return Some(p.to_string_lossy().into_owned());
        }
    }

    // Standalone `.sakipak` 封包回退：将视频提取到临时缓存目录供 liberika 流式读取
    // 使用 FNV-1a 64-bit 内容哈希命名缓存文件，避免同长度不同内容碰撞
    if let Ok(bytes) = vm.assets.read_bytes(&resolved) {
        let cache_dir = std::env::temp_dir().join("saki_pixel_ui_video_cache");
        let _ = fs::create_dir_all(&cache_dir);
        let content_hash = fnv1a_64(&bytes);
        let safe_base = resolved.replace(['/', '\\', ':'], "_");
        let file_name = match Path::new(&resolved).extension().and_then(|e| e.to_str()) {
            Some(ext) if !ext.is_empty() => {
                let stem = safe_base
                    .strip_suffix(&format!(".{ext}"))
                    .unwrap_or(&safe_base);
                format!("{stem}_{content_hash:016x}.{ext}")
            }
            _ => format!("{safe_base}_{content_hash:016x}"),
        };
        let out_path = cache_dir.join(file_name);
        let need_write = fs::metadata(&out_path)
            .map(|m| m.len() != bytes.len() as u64)
            .unwrap_or(true);
        if !need_write || fs::write(&out_path, &bytes).is_ok() {
            return Some(out_path.to_string_lossy().into_owned());
        }
    }
    None
}

/// 安全将主角表情标签写回 `.sks` 指定行末尾（仅允许写入工程目录内 `.sks` 文件）。
pub fn write_player_expression_tag(
    project_root: &Path,
    script_path: &str,
    line_1based: usize,
    tag: &str,
    allowed_tags: &[&str],
) -> anyhow::Result<PathBuf> {
    let clean_tag = tag.trim();
    if clean_tag.is_empty() || !allowed_tags.contains(&clean_tag) {
        anyhow::bail!("非法主角表情标签: {clean_tag}");
    }
    if line_1based == 0 {
        anyhow::bail!("无效行号: 0");
    }

    let raw_path = Path::new(script_path);
    let resolved = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        project_root.join(raw_path)
    };
    let canon_root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let canon_target = resolved.canonicalize().map_err(|e| {
        anyhow::anyhow!("脚本文件不存在 ({}): {e}", resolved.display())
    })?;
    if !canon_target.starts_with(&canon_root) {
        anyhow::bail!(
            "拒绝写入工程目录以外的文件: {}",
            canon_target.display()
        );
    }
    if canon_target.extension().and_then(|s| s.to_str()) != Some("sks") {
        anyhow::bail!("仅允许回写 .sks 剧本文件: {}", canon_target.display());
    }

    let content = fs::read_to_string(&canon_target)?;
    let line_ending = if content.contains("\r\n") { "\r\n" } else { "\n" };
    let trailing_newline = content.ends_with('\n');
    let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
    let idx = line_1based - 1;
    if idx >= lines.len() {
        anyhow::bail!(
            "行号 {} 超出文件总行数 {}",
            line_1based,
            lines.len()
        );
    }

    lines[idx] = update_sks_line_expression_tag(&lines[idx], clean_tag, allowed_tags);
    let mut out = lines.join(line_ending);
    if trailing_newline {
        out.push_str(line_ending);
    }
    fs::write(&canon_target, out)?;
    Ok(canon_target)
}

/// 在单行 `.sks` 对白末尾安全追加或替换主角表情标签，保留行尾 `//` 注释。
pub fn update_sks_line_expression_tag(
    raw_line: &str,
    new_tag: &str,
    allowed_tags: &[&str],
) -> String {
    let (code_part, comment_part) = split_sks_trailing_comment(raw_line);
    let trimmed_end = code_part.trim_end();

    // 查找最后一个闭合双引号（跳过引号内字符串内容）
    let updated_code = if let Some(last_quote) = trimmed_end.rfind('"') {
        let before_and_quote = &trimmed_end[..=last_quote];
        let after_quote = trimmed_end[last_quote + 1..].trim();
        let mut tokens: Vec<&str> = after_quote.split_whitespace().collect();
        if let Some(pos) = tokens
            .iter()
            .rposition(|tok| allowed_tags.contains(tok))
        {
            tokens[pos] = new_tag;
        } else {
            tokens.push(new_tag);
        }
        format!("{before_and_quote} {}", tokens.join(" "))
    } else {
        let mut tokens: Vec<&str> = trimmed_end.split_whitespace().collect();
        if let Some(last) = tokens.last_mut() {
            if allowed_tags.contains(last) {
                *last = new_tag;
                tokens.join(" ")
            } else {
                format!("{trimmed_end} {new_tag}")
            }
        } else {
            new_tag.to_string()
        }
    };

    if let Some(comment) = comment_part {
        format!("{updated_code} {comment}")
    } else {
        updated_code
    }
}

fn split_sks_trailing_comment(line: &str) -> (&str, Option<&str>) {
    let mut in_quotes = false;
    let mut escape = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if escape {
            escape = false;
            i += 1;
            continue;
        }
        if b == b'\\' && in_quotes {
            escape = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }
        if !in_quotes && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return (&line[..i], Some(line[i..].trim_start()));
        }
        i += 1;
    }
    (line, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TAGS: &[&str] = &["neutral", "neutral_then_away", "happy", "sad"];

    #[test]
    fn sks_expression_tag_append_replace_and_comment_preserved() {
        assert_eq!(
            update_sks_line_expression_tag(r#""窗外下起了小雨。/jp /""#, "neutral", TEST_TAGS),
            r#""窗外下起了小雨。/jp /" neutral"#
        );
        assert_eq!(
            update_sks_line_expression_tag(
                r#""今天天气真不错。/jp /" neutral"#,
                "happy",
                TEST_TAGS
            ),
            r#""今天天气真不错。/jp /" happy"#
        );
        assert_eq!(
            update_sks_line_expression_tag(
                r#"me "稍等一下，我马上过来。" sad // 调试注释"#,
                "neutral_then_away",
                TEST_TAGS
            ),
            r#"me "稍等一下，我马上过来。" neutral_then_away // 调试注释"#
        );
    }

    #[test]
    fn write_expression_tag_modifies_target_line_safely() {
        let dir = std::env::temp_dir().join(format!(
            "saki_expr_tag_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sks = dir.join("test_label.sks");
        fs::write(&sks, "label start\n\"测试台词\" neutral\n\"第二句\"\n").unwrap();

        write_player_expression_tag(&dir, "test_label.sks", 2, "happy", TEST_TAGS).unwrap();
        let after = fs::read_to_string(&sks).unwrap();
        assert_eq!(after, "label start\n\"测试台词\" happy\n\"第二句\"\n");

        // 拒绝非法标签与越界路径
        assert!(
            write_player_expression_tag(&dir, "test_label.sks", 2, "evil_tag", TEST_TAGS).is_err()
        );
        assert!(
            write_player_expression_tag(&dir, "../outside.sks", 1, "neutral", TEST_TAGS).is_err()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_aspect_ratio_setting_handles_presets_custom_and_free() {
        assert!((parse_aspect_ratio_setting("16:9").unwrap() - (16.0 / 9.0)).abs() < 1e-5);
        assert!((parse_aspect_ratio_setting("16_9").unwrap() - (16.0 / 9.0)).abs() < 1e-5);
        assert!((parse_aspect_ratio_setting("16:10").unwrap() - 1.6).abs() < 1e-5);
        assert!((parse_aspect_ratio_setting("16_10").unwrap() - 1.6).abs() < 1e-5);
        assert!((parse_aspect_ratio_setting("5:4").unwrap() - 1.25).abs() < 1e-5);
        assert!((parse_aspect_ratio_setting("5_4").unwrap() - 1.25).abs() < 1e-5);
        assert!((parse_aspect_ratio_setting("4:3").unwrap() - (4.0 / 3.0)).abs() < 1e-5);
        assert!(parse_aspect_ratio_setting("free").is_none());
        assert!(parse_aspect_ratio_setting("FREE").is_none());
        assert!(parse_aspect_ratio_setting("auto").is_none());
        assert!(parse_aspect_ratio_setting("").is_none());
        assert!(parse_aspect_ratio_setting("   ").is_none());
        assert!(parse_aspect_ratio_setting("invalid").is_none());
        assert!(parse_aspect_ratio_setting("0:9").is_none());
    }

    #[test]
    fn dynamic_logical_size_fullscreen_and_windowed_modes() {
        // 1. 全屏 16:10（2560x1600）：即使传入旧顶栏高度或窗口比例设置，也按真实物理屏比例 16:10 输出无黑边零拉伸画布
        let (fs_16_10_w, fs_16_10_h) =
            compute_dynamic_logical_size(1080.0, 2560, 1600, 64.0, true, "16:9");
        assert!((fs_16_10_w - 1728.0).abs() < 1e-3);
        assert!((fs_16_10_h - 1080.0).abs() < 1e-3);

        // 2. 全屏刘海屏（例如 3024x1964 与 3024x1890）：精确匹配物理宽高比，绝不硬编码 16:9
        let (notch_w, notch_h) =
            compute_dynamic_logical_size(1080.0, 3024, 1964, 0.0, true, "5:4");
        let expected_notch_w = 1080.0 * (3024.0 / 1964.0);
        assert!((notch_w - expected_notch_w).abs() < 1e-2);
        assert!((notch_h - 1080.0).abs() < 1e-3);

        let (notch_safe_w, notch_safe_h) =
            compute_dynamic_logical_size(1080.0, 3024, 1890, 0.0, true, "16:9");
        assert!((notch_safe_w - 1728.0).abs() < 1e-3);
        assert!((notch_safe_h - 1080.0).abs() < 1e-3);

        // 3. 窗口态 16:9 / 16:10 / 5:4 预设比例
        let (w_16_9, h_16_9) =
            compute_dynamic_logical_size(1080.0, 1280, 756, 36.0, false, "16:9");
        assert!((w_16_9 - 1920.0).abs() < 1e-3);
        assert!((h_16_9 - 1080.0).abs() < 1e-3);

        let (w_16_10, h_16_10) =
            compute_dynamic_logical_size(1080.0, 1280, 836, 36.0, false, "16:10");
        assert!((w_16_10 - 1728.0).abs() < 1e-3);
        assert!((h_16_10 - 1080.0).abs() < 1e-3);

        let (w_5_4, h_5_4) =
            compute_dynamic_logical_size(1080.0, 1000, 836, 36.0, false, "5:4");
        assert!((w_5_4 - 1350.0).abs() < 1e-3);
        assert!((h_5_4 - 1080.0).abs() < 1e-3);

        // 4. 窗口态 free / 空 / 未识别：按扣除顶栏后的真实内容区比例 target_w / (target_h - top_inset_px)
        let (w_free, h_free) =
            compute_dynamic_logical_size(1080.0, 1400, 1040, 40.0, false, "free");
        assert!((w_free - 1080.0 * 1.4).abs() < 1e-3);
        assert!((h_free - 1080.0).abs() < 1e-3);

        let (w_empty, _) = compute_dynamic_logical_size(1080.0, 1400, 1040, 40.0, false, "");
        assert!((w_empty - 1080.0 * 1.4).abs() < 1e-3);

        let (w_unknown, _) =
            compute_dynamic_logical_size(1080.0, 1400, 1040, 40.0, false, "unknown");
        assert!((w_unknown - 1080.0 * 1.4).abs() < 1e-3);

        // 5. 极端纵横比夹紧至 [base_h * 0.5, base_h * 4.0]
        let (w_narrow, _) =
            compute_dynamic_logical_size(1080.0, 200, 1000, 0.0, true, "16:9");
        assert!((w_narrow - 540.0).abs() < 1e-3);

        let (w_wide, _) =
            compute_dynamic_logical_size(1080.0, 6000, 1000, 0.0, true, "16:9");
        assert!((w_wide - 4320.0).abs() < 1e-3);
    }

    #[test]
    fn pixel_ui_host_window_aspect_follows_vm_settings_dynamically() {
        let dir = std::env::temp_dir().join(format!(
            "saki_pixel_host_aspect_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let game_dir = dir.join("game");
        let saves_dir = dir.join("saves");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&saves_dir).unwrap();
        fs::write(game_dir.join("start.sks"), "label start\n\"测试对白\"\n").unwrap();

        let storage = Box::new(saki_assets::LocalSaveStorage::new(saves_dir.clone()).unwrap());
        let mut vm = GameVm::load_project(dir.clone(), storage).unwrap();
        let host = PixelUiRuntimeHost::new(
            &vm,
            vec![game_dir.clone()],
            dir.clone(),
            &saves_dir,
            false,
            Arc::new(vm.project_config.clone()),
        );

        // 默认 16:9
        vm.ui.settings.aspect_ratio = "16:9".into();
        assert!((host.window_aspect(&vm).unwrap() - (16.0 / 9.0)).abs() < 1e-5);
        assert!((host.keep_window_aspect(&vm).unwrap() - (16.0 / 9.0)).abs() < 1e-5);

        // 动态切换到 16:10 / 5:4，不再写死 16:9
        vm.ui.settings.aspect_ratio = "16:10".into();
        assert!((host.window_aspect(&vm).unwrap() - 1.6).abs() < 1e-5);
        assert!((host.keep_window_aspect(&vm).unwrap() - 1.6).abs() < 1e-5);

        vm.ui.settings.aspect_ratio = "5:4".into();
        assert!((host.window_aspect(&vm).unwrap() - 1.25).abs() < 1e-5);
        assert!((host.keep_window_aspect(&vm).unwrap() - 1.25).abs() < 1e-5);

        // free 模式解除比例锁
        vm.ui.settings.aspect_ratio = "free".into();
        assert!(host.window_aspect(&vm).is_none());
        assert!(host.keep_window_aspect(&vm).is_none());

        // 若 extended.window_resize_mode == "free"，即使比例为 16:10 也解除窗口比例锁
        vm.ui.settings.aspect_ratio = "16:10".into();
        if let Some(ext) = vm.ui.extended.as_mut() {
            ext.settings.window_resize_mode = "free".into();
            assert!((host.window_aspect(&vm).unwrap() - 1.6).abs() < 1e-5);
            assert!(host.keep_window_aspect(&vm).is_none());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[derive(Default)]
    struct MockVideoState {
        status: VideoStatus,
        position_secs: f64,
        resume_result_status: Option<VideoStatus>,
        seek_result_status: Option<VideoStatus>,
        pause_count: usize,
        resume_count: usize,
        seek_calls: Vec<f64>,
        open_calls: Vec<(String, VideoOpenOptions)>,
        loop_start_calls: Vec<f64>,
    }

    struct MockVideoPlayer {
        state: Arc<std::sync::Mutex<MockVideoState>>,
    }

    impl MockVideoPlayer {
        fn new(initial_status: VideoStatus) -> (Self, Arc<std::sync::Mutex<MockVideoState>>) {
            let state = Arc::new(std::sync::Mutex::new(MockVideoState {
                status: initial_status,
                ..MockVideoState::default()
            }));
            (
                Self {
                    state: Arc::clone(&state),
                },
                state,
            )
        }
    }

    impl VideoPlayer for MockVideoPlayer {
        fn open(&mut self, uri: &str, looping: bool) -> anyhow::Result<()> {
            self.open_with_options(
                uri,
                VideoOpenOptions {
                    looping,
                    ..VideoOpenOptions::default()
                },
            )
        }

        fn open_with_options(
            &mut self,
            uri: &str,
            options: VideoOpenOptions,
        ) -> anyhow::Result<()> {
            let mut st = self.state.lock().unwrap();
            st.open_calls.push((uri.to_string(), options));
            st.status = VideoStatus::Playing;
            Ok(())
        }

        fn pause(&mut self) {
            let mut st = self.state.lock().unwrap();
            st.pause_count += 1;
            st.status = VideoStatus::Paused;
        }

        fn resume(&mut self) {
            let mut st = self.state.lock().unwrap();
            st.resume_count += 1;
            st.status = st.resume_result_status.unwrap_or(VideoStatus::Playing);
        }

        fn stop(&mut self) {
            let mut st = self.state.lock().unwrap();
            st.status = VideoStatus::Idle;
        }

        fn seek(&mut self, secs: f64) {
            let mut st = self.state.lock().unwrap();
            st.seek_calls.push(secs);
            if let Some(next) = st.seek_result_status {
                st.status = next;
            }
        }

        fn set_loop_start_secs(&mut self, secs: f64) {
            let mut st = self.state.lock().unwrap();
            st.loop_start_calls.push(secs);
        }

        fn status(&self) -> VideoStatus {
            self.state.lock().unwrap().status
        }

        fn position_secs(&self) -> f64 {
            self.state.lock().unwrap().position_secs
        }

        fn poll_video_frame(&mut self) -> Option<saki_video::VideoFrameData> {
            None
        }

        fn poll_audio_chunks(&mut self) -> Vec<saki_video::VideoAudioChunk> {
            Vec::new()
        }
    }

    fn build_test_pixel_host(test_tag: &str, loop_start_secs: f32) -> (PathBuf, PixelUiRuntimeHost) {
        let dir = std::env::temp_dir().join(format!(
            "saki_pixel_host_{test_tag}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let game_dir = dir.join("game");
        let saves_dir = dir.join("saves");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&saves_dir).unwrap();
        fs::write(game_dir.join("start.sks"), "label start\n\"测试对白\"\n").unwrap();

        let storage = Box::new(saki_assets::LocalSaveStorage::new(saves_dir.clone()).unwrap());
        let vm = GameVm::load_project(dir.clone(), storage).unwrap();
        let mut cfg = vm.project_config.clone();
        cfg.pixel_ui.main_menu.loop_start_secs = loop_start_secs;
        let host = PixelUiRuntimeHost::new(
            &vm,
            vec![game_dir],
            dir.clone(),
            &saves_dir,
            false,
            Arc::new(cfg),
        );
        (dir, host)
    }

    #[test]
    fn wall_frame_interval_and_occlusion_reset_support_high_and_low_fps() {
        let (dir, mut host) = build_test_pixel_host("wall_interval", 4.5);
        let t0 = Instant::now();

        // 1. 首帧返回 0.0，不伪造首帧墙钟间隔
        assert_eq!(host.sample_wall_frame_interval(t0, 1.0 / 60.0), 0.0);

        // 2. 连续 500 FPS 墙钟间隔（2ms）：不应被旧 240 FPS 封顶截断
        let mut t = t0;
        for _ in 0..80 {
            t += std::time::Duration::from_millis(2);
            let interval = host.sample_wall_frame_interval(t, 0.016);
            assert!((interval - 0.002).abs() < 1e-4);
        }
        assert!(
            host.fps_smooth > 350.0,
            "fps_smooth 应突破旧 240 上限并逼近真实 500 FPS，实测 {}",
            host.fps_smooth
        );

        // 3. 遮挡与恢复均清空 last_wall_frame，恢复首帧 frame_interval_secs 必须归零
        host.on_occluded_changed(true);
        assert!(host.window_occluded);
        assert!(host.last_wall_frame.is_none());

        host.on_occluded_changed(false);
        assert!(!host.window_occluded);
        assert!(host.last_wall_frame.is_none());

        let t_resume = t + std::time::Duration::from_secs(10);
        assert_eq!(host.sample_wall_frame_interval(t_resume, 0.016), 0.0);
        let t_after = t_resume + std::time::Duration::from_millis(100);
        let next_interval = host.sample_wall_frame_interval(t_after, 0.016);
        assert!((next_interval - 0.1).abs() < 1e-3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn occlusion_pauses_and_safely_recovers_bg_and_crt_videos() {
        let (dir, mut host) = build_test_pixel_host("occlusion_recover", 6.25);
        let (bg_player, bg_state) = MockVideoPlayer::new(VideoStatus::Playing);
        let (crt_player, crt_state) = MockVideoPlayer::new(VideoStatus::Opening);

        host.bg_video = Box::new(bg_player);
        host.bg_video_open = true;
        host.bg_video_path = Some("/tmp/fake_bg.mp4".to_string());
        host.crt_video = Box::new(crt_player);
        host.crt_video_open = true;
        host.crt_video_path = Some("/tmp/fake_crt.mp4".to_string());

        // 遮挡时应暂停正在播放/打开的 bg_video 与 crt_video 并记录标记
        host.on_occluded_changed(true);
        assert!(host.bg_video_paused_by_occlusion);
        assert!(host.crt_video_paused_by_occlusion);
        assert_eq!(bg_state.lock().unwrap().pause_count, 1);
        assert_eq!(crt_state.lock().unwrap().pause_count, 1);

        // 模拟后台挂起期间底层会话失效，resume() 后仍停留在 Error / Ended
        bg_state.lock().unwrap().resume_result_status = Some(VideoStatus::Error);
        crt_state.lock().unwrap().resume_result_status = Some(VideoStatus::Ended);

        // 切回前台：先 resume()，若仍为 Error/Ended 则安全重开（bg_video 从 loop_start_secs 起播）
        host.on_occluded_changed(false);
        assert!(!host.bg_video_paused_by_occlusion);
        assert!(!host.crt_video_paused_by_occlusion);
        {
            let bg = bg_state.lock().unwrap();
            assert_eq!(bg.resume_count, 1);
            assert_eq!(bg.open_calls.len(), 1);
            assert_eq!(bg.open_calls[0].0, "/tmp/fake_bg.mp4");
            assert!(bg.open_calls[0].1.looping);
            assert!((bg.open_calls[0].1.start_secs - 6.25).abs() < 1e-6);
            assert_eq!(bg.status, VideoStatus::Playing);
        }
        {
            let crt = crt_state.lock().unwrap();
            assert_eq!(crt.resume_count, 1);
            assert_eq!(crt.open_calls.len(), 1);
            assert_eq!(crt.open_calls[0].0, "/tmp/fake_crt.mp4");
            assert!(crt.open_calls[0].1.looping);
            assert!((crt.open_calls[0].1.start_secs - 0.0).abs() < 1e-6);
            assert_eq!(crt.status, VideoStatus::Playing);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_fallback_recovers_ended_or_error_with_debounce_and_skips_when_occluded() {
        let (dir, mut host) = build_test_pixel_host("fallback_recover", 8.5);
        let (bg_player, bg_state) = MockVideoPlayer::new(VideoStatus::Error);
        let (crt_player, crt_state) = MockVideoPlayer::new(VideoStatus::Error);

        host.bg_video = Box::new(bg_player);
        host.bg_video_open = true;
        host.bg_video_path = Some("/tmp/fake_bg_loop.mp4".to_string());
        host.crt_video = Box::new(crt_player);
        host.crt_video_open = true;
        host.crt_video_path = Some("/tmp/fake_crt_loop.mp4".to_string());

        // 1. 遮挡态下不触发宿主兜底重开
        host.window_occluded = true;
        host.recover_bg_video_if_needed();
        host.recover_crt_video_if_needed();
        assert!(bg_state.lock().unwrap().seek_calls.is_empty());
        assert!(bg_state.lock().unwrap().open_calls.is_empty());
        assert!(crt_state.lock().unwrap().open_calls.is_empty());

        // 2. 前台可见且 bg_video 处于 Error：seek + resume 仍失败 -> 触发从 loop_start_secs 安全重开
        host.window_occluded = false;
        bg_state.lock().unwrap().seek_result_status = Some(VideoStatus::Error);
        bg_state.lock().unwrap().resume_result_status = Some(VideoStatus::Error);
        host.recover_bg_video_if_needed();
        {
            let bg = bg_state.lock().unwrap();
            assert_eq!(bg.seek_calls.len(), 1);
            assert!((bg.seek_calls[0] - 8.5).abs() < 1e-6);
            assert_eq!(bg.resume_count, 1);
            assert_eq!(bg.open_calls.len(), 1);
            assert!((bg.open_calls[0].1.start_secs - 8.5).abs() < 1e-6);
            assert_eq!(bg.status, VideoStatus::Playing);
        }

        // 3. 冷却窗口内再次异常不会立刻刷屏重开（防抖生效）
        bg_state.lock().unwrap().status = VideoStatus::Ended;
        host.recover_bg_video_if_needed();
        assert_eq!(bg_state.lock().unwrap().open_calls.len(), 1);

        // 4. 前台可见且 crt_video 处于 Error -> 安全重开一次，冷却窗口内再次异常被防抖拦截
        host.recover_crt_video_if_needed();
        assert_eq!(crt_state.lock().unwrap().open_calls.len(), 1);
        assert_eq!(crt_state.lock().unwrap().status, VideoStatus::Playing);
        crt_state.lock().unwrap().status = VideoStatus::Error;
        host.recover_crt_video_if_needed();
        assert_eq!(crt_state.lock().unwrap().open_calls.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn initial_window_size_reserves_top_bar_and_eliminates_startup_pillarbox() {
        let dir = std::env::temp_dir().join(format!(
            "saki_pixel_host_init_size_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let game_dir = dir.join("game");
        let saves_dir = dir.join("saves");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&saves_dir).unwrap();
        fs::write(game_dir.join("start.sks"), "label start\n\"测试对白\"\n").unwrap();

        let storage = Box::new(saki_assets::LocalSaveStorage::new(saves_dir.clone()).unwrap());
        let mut vm = GameVm::load_project(dir.clone(), storage).unwrap();
        let host = PixelUiRuntimeHost::new(
            &vm,
            vec![game_dir.clone()],
            dir.clone(),
            &saves_dir,
            false,
            Arc::new(vm.project_config.clone()),
        );

        // 16:9 窗口态：内容区 1280×720 + 顶栏 30dp = 1280×750，左右黑边为 0
        vm.ui.settings.fullscreen = false;
        vm.ui.settings.aspect_ratio = "16:9".into();
        let (w169, h169) = host.initial_window_size(&vm);
        assert_eq!((w169, h169), (1280, 750));
        let top_2x = compute_top_bar_height_px_with_dpi(false, [720.0 * 2.0 / 1080.0; 2], 2.0);
        let content_h_2x = (h169 as f32 * 2.0) - top_2x;
        let content_w_2x = w169 as f32 * 2.0;
        assert!(
            ((content_w_2x / content_h_2x) - (16.0 / 9.0)).abs() < 1e-4,
            "2x DPI 启动内容区应严格匹配 16:9，无任何左右黑边"
        );

        // 16:10 与 5:4 窗口态同样精确预留顶栏高度
        vm.ui.settings.aspect_ratio = "16:10".into();
        assert_eq!(host.initial_window_size(&vm), (1152, 750));
        vm.ui.settings.aspect_ratio = "5:4".into();
        assert_eq!(host.initial_window_size(&vm), (900, 750));

        // 全屏态不预留顶栏高度
        vm.ui.settings.fullscreen = true;
        vm.ui.settings.aspect_ratio = "16:9".into();
        assert_eq!(host.initial_window_size(&vm), (1280, 720));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cursor_37dp_alignment_and_top_inset_convergence() {
        // 1. 30×30 主指针必须放大对齐至 37×37 dp；25×40 垂直缩放对齐至 23×37 dp；37×37 保持 37×37 dp
        assert_eq!(
            fit_cursor_logical_size(30, 30, PIXEL_CURSOR_TARGET_LOGICAL_DIM),
            (37, 37)
        );
        assert_eq!(
            fit_cursor_logical_size(25, 40, PIXEL_CURSOR_TARGET_LOGICAL_DIM),
            (23, 37)
        );
        assert_eq!(
            fit_cursor_logical_size(40, 25, PIXEL_CURSOR_TARGET_LOGICAL_DIM),
            (37, 23)
        );
        assert_eq!(
            fit_cursor_logical_size(37, 37, PIXEL_CURSOR_TARGET_LOGICAL_DIM),
            (37, 37)
        );

        let mouse_img = NativeCursorImage {
            width: 30,
            height: 30,
            rgba: vec![255u8; 30 * 30 * 4],
            logical_width: 37,
            logical_height: 37,
            hotspot_x: 0,
            hotspot_y: 0,
        };
        let mac_bmp = saki_app::prepare_native_cursor_bitmap(&mouse_img, 2.0, true).unwrap();
        assert_eq!((mac_bmp.width, mac_bmp.height, mac_bmp.hotspot_x, mac_bmp.hotspot_y), (37, 37, 0, 0));
        let win_150 = saki_app::prepare_native_cursor_bitmap(&mouse_img, 1.5, false).unwrap();
        assert_eq!((win_150.width, win_150.height, win_150.hotspot_x, win_150.hotspot_y), (56, 56, 0, 0));
        let win_200 = saki_app::prepare_native_cursor_bitmap(&mouse_img, 2.0, false).unwrap();
        assert_eq!((win_200.width, win_200.height, win_200.hotspot_x, win_200.hotspot_y), (74, 74, 0, 0));

        // 2. 动态顶栏不动点收敛与全屏零偏移
        let top_2x_1280 = converge_top_bar_height_px(1080.0, 2560, 1500, 2.0, false, "16:9");
        assert!((top_2x_1280 - 60.0).abs() < 1e-3);
        let top_4k_150 = converge_top_bar_height_px(1080.0, 3840, 2160, 1.5, false, "16:9");
        assert!(top_4k_150 > 45.0 && top_4k_150 < 90.0);
        assert_eq!(
            converge_top_bar_height_px(1080.0, 3840, 2160, 1.5, true, "16:9"),
            0.0
        );
    }

    #[test]
    fn top_bar_cutout_extraction_and_pixel_center_mapping() {
        // 1. 构造与 1920×39 bar.png 同构的源图：顶部 20 行仅在 4 处镂空块 alpha == 0
        let (src_w, src_h) = (1920u32, 39u32);
        let mut rgba = vec![255u8; (src_w * src_h * 4) as usize];
        let expected_src = [
            [6u32, 0, 6, 6],
            [1908, 0, 6, 6],
            [0, 6, 6, 6],
            [1914, 6, 6, 6],
        ];
        for [rx, ry, rw, rh] in expected_src {
            for y in ry..(ry + rh) {
                for x in rx..(rx + rw) {
                    let off = ((y * src_w + x) * 4) as usize;
                    rgba[off + 3] = 0;
                }
            }
        }
        let extracted = extract_top_bar_transparent_rects(src_w, src_h, &rgba, 20);
        assert_eq!(
            extracted,
            expected_src.to_vec(),
            "扫描器应从 RGBA 像素自动提取出精确的 4 块顶栏镂空矩形"
        );

        // 若本机存在 Menhera-Maiden 真实 bar.png，额外验证真图扫描结果 100% 吻合
        let real_bar = Path::new("/Library/Afolder/RustProject/Games/Menhera-Maiden/Assets/gui/windows/bar.png");
        if real_bar.is_file() {
            let bytes = fs::read(real_bar).expect("read real bar.png");
            let (rw, rh, r_rgba) = saki_assets::decode_rgba8(&bytes).expect("decode real bar.png");
            assert_eq!((rw, rh), (1920, 39));
            let real_extracted = extract_top_bar_transparent_rects(rw, rh, &r_rgba, 20);
            assert_eq!(real_extracted, expected_src.to_vec());
        }

        let tpl = TopBarCutoutTemplate {
            src_w,
            src_h,
            top_cap: 20,
            rects: extracted,
        };

        // 2. 验证 1692×997 与 2352×1368 物理分辨率下的 4 块裁切坐标与像素中心归属 (p + 0.5) 完全吻合且左右对称
        for &(win_w, win_h, sf) in &[(1692u32, 997u32, 1.0f32), (2352u32, 1368u32, 1.0f32), (2352u32, 1368u32, 1.5f32)] {
            let rects = compute_top_bar_cutout_rects_px(&tpl, 1080.0, win_w, win_h, sf, false, "16:9");
            assert_eq!(rects.len(), 4, "({win_w}x{win_h}@{sf}) 应产出 4 个裁切块");

            // 独立计算精确连续边界，验证每个像素中心 p + 0.5 归属完全一致
            let inset_px = converge_top_bar_height_px(1080.0, win_w, win_h, sf, false, "16:9");
            let (lw, lh) = compute_dynamic_logical_size(1080.0, win_w, win_h, inset_px, false, "16:9");
            let scale = (win_w as f32 / lw).min((win_h as f32 - inset_px) / lh).max(1e-4);
            let bar_h = compute_top_bar_logical_height_with_dpi(false, [scale, scale], sf);
            let dst_top_px = ((20.0 * (lw / 1920.0)).min(bar_h * 0.5) / bar_h) * inset_px;

            for (i, &[sx, sy, sw, sh]) in expected_src.iter().enumerate() {
                let [rx, ry, rw, rh] = rects[i];
                let fx0 = (sx as f32 / 1920.0) * win_w as f32;
                let fx1 = ((sx + sw) as f32 / 1920.0) * win_w as f32;
                let fy0 = (sy as f32 / 20.0) * dst_top_px;
                let fy1 = ((sy + sh) as f32 / 20.0) * dst_top_px;
                assert!(rw > 0 && rh > 0);
                // 区间内首尾像素中心落在连续区间内（或紧邻精确半整数边），区间外紧邻像素中心在外部
                assert!((rx as f32 + 0.5) >= fx0 - 1e-4);
                assert!(((rx + rw - 1) as f32 + 0.5) <= fx1 + 1e-4);
                if rx > 0 {
                    assert!(((rx - 1) as f32 + 0.5) <= fx0 + 1e-4);
                }
                if rx + rw < win_w as i32 {
                    assert!(((rx + rw) as f32 + 0.5) >= fx1 - 1e-4);
                }
                assert!((ry as f32 + 0.5) >= fy0 - 1e-4);
                assert!(((ry + rh - 1) as f32 + 0.5) <= fy1 + 1e-4);
            }

            // 左右严格镜像对称：rects[0] <-> rects[1] (顶行)，rects[2] <-> rects[3] (次行)
            for &(li, ri) in &[(0usize, 1usize), (2usize, 3usize)] {
                let l = rects[li];
                let r = rects[ri];
                assert_eq!(l[1], r[1], "({win_w}x{win_h}@{sf}) 左右镂空 y 必须一致");
                assert_eq!(l[2], r[2], "({win_w}x{win_h}@{sf}) 左右镂空宽度必须对称");
                assert_eq!(l[3], r[3], "({win_w}x{win_h}@{sf}) 左右镂空高度必须一致");
                assert_eq!(
                    l[0] + r[0] + r[2],
                    win_w as i32,
                    "({win_w}x{win_h}@{sf}) 左右镂空距边缘偏移必须镜像对称: l={l:?} r={r:?}"
                );
            }
        }

        // 3. 具体核对 1692×997 与 2352×1368 的水平边界精确值
        let r1692 = compute_top_bar_cutout_rects_px(&tpl, 1080.0, 1692, 997, 1.0, false, "16:9");
        assert_eq!((r1692[0][0], r1692[0][2]), (5, 6));
        assert_eq!((r1692[1][0], r1692[1][2]), (1681, 6));
        assert_eq!((r1692[2][0], r1692[2][2]), (0, 5));
        assert_eq!((r1692[3][0], r1692[3][2]), (1687, 5));

        let r2352 = compute_top_bar_cutout_rects_px(&tpl, 1080.0, 2352, 1368, 1.0, false, "16:9");
        assert_eq!((r2352[0][0], r2352[0][2]), (7, 8));
        assert_eq!((r2352[1][0], r2352[1][2]), (2337, 8));
        assert_eq!((r2352[2][0], r2352[2][2]), (0, 7));
        assert_eq!((r2352[3][0], r2352[3][2]), (2345, 7));

        // 4. 全屏态必须返回空列表
        assert!(
            compute_top_bar_cutout_rects_px(&tpl, 1080.0, 1920, 1080, 1.0, true, "16:9").is_empty()
        );
    }

    #[test]
    fn bg_video_restart_bypasses_seek_debounce_and_masks_stale_position() {
        let dir = std::env::temp_dir().join(format!(
            "saki_pixel_host_bg_restart_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let game_dir = dir.join("game");
        let assets_dir = dir.join("Assets");
        let saves_dir = dir.join("saves");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&assets_dir).unwrap();
        fs::create_dir_all(&saves_dir).unwrap();
        fs::write(game_dir.join("start.sks"), "label start\n\"测试对白\"\n").unwrap();
        let bg_video_file = assets_dir.join("menu_bg.mp4");
        fs::write(&bg_video_file, b"fake mp4").unwrap();

        let storage = Box::new(saki_assets::LocalSaveStorage::new(saves_dir.clone()).unwrap());
        let vm = GameVm::load_project(dir.clone(), storage).unwrap();
        let mut cfg = vm.project_config.clone();
        cfg.pixel_ui.main_menu.bg_video = Some("menu_bg.mp4".into());
        cfg.pixel_ui.main_menu.loop_start_secs = 4.833;
        let mut host = PixelUiRuntimeHost::new(
            &vm,
            vec![assets_dir.clone(), game_dir],
            dir.clone(),
            &saves_dir,
            false,
            Arc::new(cfg),
        );

        let (bg_player, bg_state) = MockVideoPlayer::new(VideoStatus::Playing);
        host.bg_video = Box::new(bg_player);

        // 1. 视频尚未打开时触发 want_bg + want_restart：直接以 start_secs=0.0 打开，不发出多余 seek
        let sync1 = host.sync_bg_video_state(&vm, true, Some(0.0), true, false);
        assert_eq!(sync1, BgVideoRenderSync::Show);
        assert!(host.bg_video_open);
        {
            let bg = bg_state.lock().unwrap();
            assert_eq!(bg.open_calls.len(), 1);
            assert!((bg.open_calls[0].1.start_secs - 0.0).abs() < 1e-6);
            assert!(bg.open_calls[0].1.looping);
            assert!(bg.seek_calls.is_empty());
        }

        // 2. 模拟播放中且刚刚做过一次 seek（处于 180ms 防抖期内），同时视频旧位置高达 6.2s (> 4.833s)
        bg_state.lock().unwrap().position_secs = 6.2;
        host.bg_video_last_seek_at = Some(Instant::now());
        host.bg_video_restart_guard_at = None;
        assert!((host.current_bg_video_pos_secs() - 6.2).abs() < 1e-4);

        // 普通 want_seek 在 180ms 防抖期内应被忽略
        let _ = host.sync_bg_video_state(&vm, true, Some(4.833), false, false);
        assert!(bg_state.lock().unwrap().seek_calls.is_empty());

        // want_restart 必须无视 180ms seek 防抖，立即 seek(0.0) 并清零缓存
        let _ = host.sync_bg_video_state(&vm, true, Some(0.0), true, false);
        assert_eq!(bg_state.lock().unwrap().seek_calls, vec![0.0]);
        assert_eq!(host.bg_video_reported_pos_secs, 0.0);

        // 异步 worker 尚未落地前即使 position_secs 仍残留 6.2s，也不得泄漏给主菜单提前跳过按钮淡入
        assert_eq!(host.current_bg_video_pos_secs(), 0.0);

        // 一旦异步 seek 生效（position_secs 回到 0.04s），立即恢复准确上报真实进度
        bg_state.lock().unwrap().position_secs = 0.04;
        assert!((host.current_bg_video_pos_secs() - 0.04).abs() < 1e-4);

        // 3. 随后用户双击跳过到 loop_start_secs（非 restart）：解除保护窗口并立刻上报 4.833s
        let _ = host.sync_bg_video_state(&vm, true, Some(4.833), false, false);
        {
            let calls = &bg_state.lock().unwrap().seek_calls;
            assert_eq!(calls.len(), 2);
            assert!((calls[0] - 0.0).abs() < 1e-6);
            assert!((calls[1] - 4.833_f32 as f64).abs() < 1e-6);
        }
        bg_state.lock().unwrap().position_secs = 4.833;
        assert!((host.current_bg_video_pos_secs() - 4.833).abs() < 1e-4);

        // 4. 若 bg_video 在 restart 瞬间已处于 Ended/Error 且 seek+resume 仍失败，必须从 0.0s 重开而非 loop_start_secs
        {
            let mut bg = bg_state.lock().unwrap();
            bg.status = VideoStatus::Ended;
            bg.seek_result_status = Some(VideoStatus::Ended);
            bg.resume_result_status = Some(VideoStatus::Ended);
        }
        let _ = host.sync_bg_video_state(&vm, true, Some(0.0), true, false);
        {
            let bg = bg_state.lock().unwrap();
            assert_eq!(bg.open_calls.len(), 2);
            assert!(
                (bg.open_calls[1].1.start_secs - 0.0).abs() < 1e-6,
                "want_bg_video_restart 重开必须从 0.0s 起播而非 loop_start_secs"
            );
            assert_eq!(bg.status, VideoStatus::Playing);
        }

        // 5. 切入局内关闭背景视频：停止并彻底清零状态
        let sync_stop = host.sync_bg_video_state(&vm, false, None, false, false);
        assert_eq!(sync_stop, BgVideoRenderSync::Clear);
        assert!(!host.bg_video_open);
        assert_eq!(host.current_bg_video_pos_secs(), 0.0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loading_prewarms_then_pauses_bg_video_at_zero_and_resumes_on_release() {
        let dir = std::env::temp_dir().join(format!(
            "saki_pixel_host_loading_pause_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let game_dir = dir.join("game");
        let assets_dir = dir.join("Assets");
        let saves_dir = dir.join("saves");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&assets_dir).unwrap();
        fs::create_dir_all(&saves_dir).unwrap();
        fs::write(game_dir.join("start.sks"), "label start\n\"测试对白\"\n").unwrap();
        fs::write(assets_dir.join("menu_bg.mp4"), b"fake mp4").unwrap();

        let storage = Box::new(saki_assets::LocalSaveStorage::new(saves_dir.clone()).unwrap());
        let vm = GameVm::load_project(dir.clone(), storage).unwrap();
        let mut cfg = vm.project_config.clone();
        cfg.pixel_ui.main_menu.bg_video = Some("menu_bg.mp4".into());
        cfg.pixel_ui.main_menu.loop_start_secs = 4.833;
        let mut host = PixelUiRuntimeHost::new(
            &vm,
            vec![assets_dir.clone(), game_dir],
            dir.clone(),
            &saves_dir,
            false,
            Arc::new(cfg),
        );

        let (bg_player, bg_state) = MockVideoPlayer::new(VideoStatus::Idle);
        host.bg_video = Box::new(bg_player);

        // 1. Loading 遮盖首帧：允许打开视频预热首帧（start_secs=0.0），在 bg_video_ready=false 前不得提前暂停
        let sync_open = host.sync_bg_video_state(&vm, true, Some(0.0), true, true);
        assert_eq!(sync_open, BgVideoRenderSync::Show);
        assert!(host.bg_video_open);
        assert!(!host.bg_video_ready);
        assert!(!host.bg_video_paused_by_loading);
        assert_eq!(bg_state.lock().unwrap().pause_count, 0);

        // 2. 首帧解码上传完成（bg_video_ready=true，且位置略走至 0.12s）：立刻 seek(0.0) + pause()，锁定在 0.0s
        host.bg_video_ready = true;
        bg_state.lock().unwrap().position_secs = 0.12;
        let _ = host.sync_bg_video_state(&vm, true, None, false, true);
        assert!(host.bg_video_paused_by_loading);
        assert!(!host.bg_video_paused_by_occlusion);
        {
            let bg = bg_state.lock().unwrap();
            assert_eq!(bg.pause_count, 1);
            assert_eq!(bg.seek_calls, vec![0.0]);
            assert_eq!(bg.status, VideoStatus::Paused);
        }

        // 3. Loading 遮盖后续帧：即使底层位置有残留偏移，current_bg_video_pos_secs() 必须恒为 0.0 且不重复 pause
        bg_state.lock().unwrap().position_secs = 2.4;
        assert_eq!(host.current_bg_video_pos_secs(), 0.0);
        let _ = host.sync_bg_video_state(&vm, true, None, false, true);
        assert_eq!(bg_state.lock().unwrap().pause_count, 1);

        // 遮挡恢复也不得抢跑恢复正由 Loading 暂停的视频
        host.bg_video_paused_by_occlusion = true;
        host.on_occluded_changed(false);
        assert!(host.bg_video_paused_by_loading);
        assert_eq!(bg_state.lock().unwrap().resume_count, 0);

        // 4. Loading 淡出释放瞬间（want_bg_video_paused=false, want_restart=true）：
        //    解除 loading 暂停标记、若位置 > 0.05 先 seek(0.0)、调用 resume() 并激活保护窗口精确从 0.0s 起播
        let _ = host.sync_bg_video_state(&vm, true, Some(0.0), true, false);
        assert!(!host.bg_video_paused_by_loading);
        assert!(host.bg_video_restart_guard_at.is_some());
        {
            let bg = bg_state.lock().unwrap();
            assert_eq!(bg.resume_count, 1);
            assert_eq!(bg.seek_calls, vec![0.0, 0.0]);
            assert_eq!(bg.status, VideoStatus::Playing);
        }
        // 保护窗口内残留旧 PTS（如 2.4s）被屏蔽为 0.0s，异步落地到 0.03s 后准确上报
        assert_eq!(host.current_bg_video_pos_secs(), 0.0);
        bg_state.lock().unwrap().position_secs = 0.03;
        assert!((host.current_bg_video_pos_secs() - 0.03).abs() < 1e-4);

        // 5. 切入局内停播：确保 bg_video_paused_by_loading 彻底清零
        host.bg_video_paused_by_loading = true;
        let sync_stop = host.sync_bg_video_state(&vm, false, None, false, false);
        assert_eq!(sync_stop, BgVideoRenderSync::Clear);
        assert!(!host.bg_video_open);
        assert!(!host.bg_video_paused_by_loading);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pixel_ui_host_fnv1a64_and_cursor_web_overlay_resolution() {
        struct MemStore(HashMap<String, Vec<u8>>);
        impl AssetStore for MemStore {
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

        // 同长度不同内容必须产生不同 FNV-1a 64-bit 哈希，避免视频解包缓存碰撞
        assert_ne!(fnv1a_64(b"video_data_a"), fnv1a_64(b"video_data_b"));
        assert_eq!(fnv1a_64(b"same_video"), fnv1a_64(b"same_video"));

        // read_cursor_asset_bytes 支持 assets/web_overlay/ 与 Assets/web_overlay/
        let mut files = HashMap::new();
        files.insert("assets/web_overlay/gui/mouse.png".to_string(), vec![1, 2, 3]);
        files.insert("Assets/web_overlay/gui/mouse_hover.png".to_string(), vec![4, 5, 6]);
        let store = MemStore(files);
        assert_eq!(
            read_cursor_asset_bytes(&store, &[], "gui/mouse.png"),
            Some(vec![1, 2, 3])
        );
        assert_eq!(
            read_cursor_asset_bytes(&store, &[], "./gui\\mouse_hover.png"),
            Some(vec![4, 5, 6])
        );
    }
}
