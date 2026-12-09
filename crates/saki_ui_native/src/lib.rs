//! 纯 Rust 自研原生 UI 引擎（零第三方 GUI 框架，无浏览器运行时）。
//!
//! 直接消费 `saki_ui_compiler` 产出的 `ui_baked/ui_manifest.sakiui`（向下兼容 `ui_manifest.json`）+ 2x 烘焙皮肤，
//! 驱动原生交互控件、160ms 悬停平滑插值与父子发光传递、完整进/出转场与分层编排动效、
//! 鼠标追随柔光光斑、GPU 粒子与 `parley + harfrust + swash` 大陆简体精排。

pub mod pixel_ui;
pub mod particles;
pub mod text;

mod anim;
mod bindings;
mod frame;
mod geom;
mod input;
mod loader;
mod render;
mod screens;
mod theme;
mod types;
mod widgets;
#[cfg(test)]
mod tests;

pub(crate) use loader::canonical_font_alias;
pub use theme::CustomColorRemap;
pub use types::{CustomListItem, CustomUiData, UiFrameOutput};

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::time::SystemTime;

use saki_assets::AssetStore;
use saki_renderer::{TextureKey, UiDrawCommand};
use saki_ui_compiler::UiManifest;
use saki_vm::{NvlEntry, UiSoundKind};

use crate::particles::ParticleSystem;
use crate::text::TextEngine;
use crate::types::{
    ClickFlash, DialogueVisualMode, GalleryLayerTransition, HitTarget, HoverAnim, LeavingNvl,
    LeavingScreen, MagneticBarRail, MatrixSliderRipple, OpenDropdown, TabGliderState,
    TypewriterFadeTracker,
};

pub struct NativeUiRuntime {
    pub manifest: Arc<UiManifest>,
    pub baked_dir: PathBuf,
    pub asset_roots: Vec<PathBuf>,
    pub text: TextEngine,

    ui_store_prefix: Option<String>,
    known_store_files: HashSet<String>,
    asset_store: Option<Arc<dyn AssetStore>>,
    image_path_cache: HashMap<String, Option<TextureKey>>,
    #[cfg(not(target_arch = "wasm32"))]
    manifest_file_path: Option<PathBuf>,
    #[cfg(not(target_arch = "wasm32"))]
    manifest_mtime: Option<SystemTime>,
    mouse_pos: [f32; 2],
    hover_light_pos: [f32; 2],
    hover_light_alpha: f32,
    mouse_down: bool,
    hovered_uid: Option<String>,
    pressed_uid: Option<String>,
    dragging_slider: Option<(String, String, [f32; 4], bool)>, // (uid, model, rect, is_matrix)
    last_slider_ratio: f32,
    last_slider_cmd_ratio: f32,
    open_dropdown: Option<OpenDropdown>,
    pending_sounds: Vec<UiSoundKind>,
    last_hover_sound_clock: Option<f32>,
    last_slider_sound_clock: Option<f32>,
    was_splash_blocking: bool,
    focused_input_model: Option<String>,
    ime_preedit: String,
    scroll_offsets: HashMap<String, f32>,
    hover_blend: HashMap<String, f32>,
    hover_anim: HashMap<String, HoverAnim>,
    press_anim: HashMap<String, f32>,
    click_flashes: Vec<ClickFlash>,
    toggle_anim: HashMap<String, (f32, f32, bool)>,
    deferred_tooltips: Vec<UiDrawCommand>,
    hit_targets: Vec<HitTarget>,
    scroll_regions: Vec<(String, [f32; 4], f32)>, // (uid, rect, max_scroll)
    particles: Option<ParticleSystem>,
    particles_emitted_this_frame: bool,
    gallery_viewer_rendered_this_frame: bool,
    last_frame_dt: f32,

    last_screen: String,
    screen_elapsed: f32,
    history_pending_scroll_bottom: bool,
    last_history_filter: String,
    leaving_screen: Option<LeavingScreen>,
    curtain_timer: Option<(f32, f32)>, // (elapsed, total_duration)
    matrix_wipe_timer: Option<(f32, f32)>, // (elapsed, total_duration) for 20x12 matrix_wipe
    magnetic_bar_rails: HashMap<String, MagneticBarRail>,
    tab_gliders: HashMap<String, TabGliderState>,
    last_screen_glider_x: HashMap<String, f32>,
    last_tab_cache_key: String,
    prev_tab_cmds: Vec<UiDrawCommand>,
    leaving_tab_cmds: Option<(Vec<UiDrawCommand>, f32, f32)>,
    matrix_slider_ripples: HashMap<String, MatrixSliderRipple>,
    auto_hide_fade_alpha: HashMap<String, f32>,

    last_settings_tab: String,
    last_help_tab: String,
    last_gallery_tab: String,
    tab_elapsed: f32,

    dialogue_hide_t: f32,
    zoom_indicator_t: f32,
    zoom_indicator_last_value: f32,
    last_dialogue_mode: DialogueVisualMode,
    dialogue_mode_elapsed: f32,
    nvl_cached_entries: Vec<NvlEntry>,
    nvl_cached_expected_lines: Vec<String>,
    leaving_nvl: Option<LeavingNvl>,
    adv_delay_after_nvl: f32,
    last_dialogue_shake_nonce: u64,
    dialogue_shake_elapsed: f32,
    last_nvl_float_seed: u64,
    nvl_float_elapsed: f32,
    gallery_stage_rect: Option<[f32; 4]>,
    frame_seq: u64,
    gal_char_trans: GalleryLayerTransition,
    gal_stage_bg_trans: GalleryLayerTransition,
    gal_viewer_trans: GalleryLayerTransition,
    gal_music_cover_trans: GalleryLayerTransition,
    flowchart_canvas_rect: Option<[f32; 4]>,
    flowchart_pan: [f32; 2],
    flowchart_zoom: f32,
    flowchart_view_initialized: bool,
    flowchart_last_reset_counter: u64,
    flowchart_last_chapter: String,
    was_choices_visible: bool,
    choice_elapsed: f32,
    leaving_choice: Option<(f32, f32)>,

    was_confirm_visible: bool,
    confirm_elapsed: f32,
    leaving_confirm: Option<(f32, f32)>,

    // Toast 独立计时与进出场动画状态
    toast_elapsed: f32,
    last_toast_text: Option<String>,
    leaving_toast: Option<(String, f32)>,

    // QuickMenu 自动隐藏收缩状态（0.0 = 展开，1.0 = 收缩）
    qm_hide_timer: f32,
    qm_slide_t: f32,

    // 说话人名块从左到右擦除动画（0.0..=1.0, 150ms）
    last_speaker_text: String,
    speaker_wipe_t: f32,

    // 设置页 TypewriterPreview 实时循环打字机预览状态
    tw_preview_quote_idx: usize,
    tw_preview_chars: usize,
    tw_preview_char_accum: f32,
    tw_preview_pause_timer: f32,
    tw_preview_hold_timer: f32,
    tw_preview_last_cps: f32,
    tw_preview_last_lang: String,
    tw_preview_last_punct_pause: bool,
    tw_preview_last_auto_time: f32,
    tw_preview_last_replay_seq: u64,
    tw_preview_active: bool,
    dialogue_tw_fade: TypewriterFadeTracker,
    tw_preview_fade: TypewriterFadeTracker,

    // 音频电平矩阵活跃保活、卡片流程图呼吸点保活、画幅线框平滑缩放与操作页键帽交互回显
    audio_meter_active: bool,
    flowchart_cards_breathing_active: bool,
    aspect_wireframe_cur: [f32; 2],
    aspect_wireframe_start: [f32; 2],
    aspect_wireframe_target: [f32; 2],
    aspect_wireframe_elapsed: f32,
    aspect_wireframe_init: bool,
    aspect_wireframe_last_seq: u64,
    controls_key_echo: String,
    keycap_flash: HashMap<String, f32>,
    keycap_targets: HashMap<String, (String, String)>,

    // 实时 FPS 指数平滑统计
    ema_fps: f32,

    // 主菜单与全局深浅色平滑过渡状态（450ms ease_in_out_cubic 背景/控件交叉淡入，400ms 图标 360° 旋转）
    theme_initialized: bool,
    theme_is_light: bool,
    theme_anim_from: f32,
    theme_anim_to: f32,
    theme_anim_elapsed: f32,
    theme_blend_t: f32,
    theme_icon_elapsed: f32,
    theme_icon_to_dark: bool,
    custom_color_remap: Option<CustomColorRemap>,

    textures_prefetched: bool,
    warmed_texture_screens: HashSet<String>,
    warmed_glyph_screens: HashSet<String>,
    warmed_glyph_target_size: (u32, u32),
    dlg_arrow_default_key: Option<TextureKey>,
    dlg_arrow_alt_key: Option<TextureKey>,
    /// 本帧是否渲染了 `.inline-block-cursor` 呼吸闪烁方块光标（供外层驱动持续重绘）。
    inline_block_cursor_active: bool,

    clock: f32,
}
