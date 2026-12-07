use std::collections::{BTreeMap, HashMap};

use saki_renderer::{UiCompositeLayer, UiDrawCommand};
use saki_vm::{NvlEntry, UiCommand, UiState};

use crate::anim::ease_in_out_cubic;

/// 供启动器等高级宿主注入 `data-saki-for="custom.<list>"` 列表数据项。
#[derive(Debug, Clone, Default)]
pub struct CustomListItem {
    pub id: String,
    pub fields: BTreeMap<String, String>,
    pub selected: bool,
    pub accent_color: Option<[f32; 4]>,
}

/// 每一帧外层传入的自定义 UI 数据（供启动器或游戏特有面板使用）。
#[derive(Debug, Clone, Default)]
pub struct CustomUiData {
    pub lists: HashMap<String, Vec<CustomListItem>>,
    pub inputs: HashMap<String, String>,
}

/// 供外部读取文本输入变化或自定义事件的输出包。
#[derive(Debug, Default)]
pub struct UiFrameOutput {
    pub draw_commands: Vec<UiDrawCommand>,
    pub commands: Vec<UiCommand>,
    pub input_changes: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub(crate) struct DropdownMeta {
    pub(crate) font_family: String,
    pub(crate) font_size: f32,
    pub(crate) font_weight: u16,
    pub(crate) border_radius: f32,
    pub(crate) background: [f32; 4],
    pub(crate) border_color: [f32; 4],
    pub(crate) color: [f32; 4],
    pub(crate) hover_color: Option<[f32; 4]>,
    pub(crate) active_color: Option<[f32; 4]>,
}

#[derive(Debug, Clone)]
pub(crate) struct DropdownOption {
    pub(crate) label: String,
    pub(crate) action: String,
    pub(crate) selected: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct OpenDropdown {
    pub(crate) uid: String,
    pub(crate) model: String,
    pub(crate) trigger_rect: [f32; 4],
    pub(crate) menu_rect: [f32; 4],
    pub(crate) meta: DropdownMeta,
    pub(crate) open_elapsed: f32,
    pub(crate) seen_this_frame: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct HoverAnim {
    pub(crate) t: f32,
    pub(crate) entering: bool,
    pub(crate) enter_dur: f32,
    pub(crate) exit_dur: f32,
}

impl HoverAnim {
    /// 返回方向感知扫白进度：入场采用 `ease_out_expo` 爆发加速，退场采用线性快退（零拖尾）。
    pub(crate) fn sweep_curve(self) -> f32 {
        if self.entering {
            crate::anim::ease_out_expo(self.t)
        } else {
            self.t.clamp(0.0, 1.0)
        }
    }

    pub(crate) fn is_active(self) -> bool {
        self.t > 0.001 && self.t < 0.999
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ClickFlash {
    pub(crate) rect: [f32; 4],
    pub(crate) elapsed: f32,
    pub(crate) duration: f32,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MagneticBarRail {
    pub(crate) cur_x: f32,
    pub(crate) cur_w: f32,
    pub(crate) cur_a: f32,
    pub(crate) target_x: f32,
    pub(crate) target_w: f32,
    pub(crate) target_a: f32,
}

impl MagneticBarRail {
    pub(crate) fn is_animating(&self) -> bool {
        (self.cur_x - self.target_x).abs() > 0.25
            || (self.cur_w - self.target_w).abs() > 0.25
            || (self.cur_a - self.target_a).abs() > 0.008
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TabGliderState {
    pub(crate) cur_x: f32,
    pub(crate) cur_w: f32,
    pub(crate) start_x: f32,
    pub(crate) start_w: f32,
    pub(crate) target_x: f32,
    pub(crate) target_w: f32,
    pub(crate) elapsed: f32,
    pub(crate) duration: f32,
    pub(crate) pulse_elapsed: f32,
    pub(crate) initialized: bool,
    pub(crate) last_frame_seq: u64,
}

impl TabGliderState {
    pub(crate) fn new(x: f32, w: f32, frame_seq: u64) -> Self {
        Self {
            cur_x: x,
            cur_w: w,
            start_x: x,
            start_w: w,
            target_x: x,
            target_w: w,
            elapsed: 0.31,
            duration: 0.31,
            pulse_elapsed: 1.0,
            initialized: true,
            last_frame_seq: frame_seq,
        }
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.elapsed < self.duration || self.pulse_elapsed < 0.44
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MatrixSliderRipple {
    pub(crate) last_filled: Option<usize>,
    pub(crate) cell_anim: [f32; 20],
}

impl Default for MatrixSliderRipple {
    fn default() -> Self {
        Self {
            last_filled: None,
            cell_anim: [0.0; 20],
        }
    }
}

impl MatrixSliderRipple {
    pub(crate) fn is_animating(&self) -> bool {
        self.cell_anim.iter().any(|&t| t > 0.0 && t < 0.22)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct HitTarget {
    pub(crate) node_uid: String,
    pub(crate) rect: [f32; 4],
    pub(crate) clip: Option<[f32; 4]>,
    pub(crate) action: Option<String>,
    pub(crate) widget: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) classes: Vec<String>,
    pub(crate) selected: bool,
    pub(crate) dropdown_meta: Option<DropdownMeta>,
}

#[derive(Debug, Clone)]
pub(crate) struct LeavingScreen {
    pub(crate) screen_id: String,
    pub(crate) elapsed: f32,
    pub(crate) duration: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DialogueVisualMode {
    Hidden,
    Adv,
    NvlVeil,
    Nvl2,
    NvlFloat,
}

impl DialogueVisualMode {
    pub(crate) fn is_nvl(self) -> bool {
        matches!(self, Self::NvlVeil | Self::Nvl2)
    }

    pub(crate) fn from_state(state: &UiState) -> Self {
        if !state.dialogue.visible {
            return Self::Hidden;
        }
        if let Some(mode) = state.dialogue.nvl_mode.as_deref() {
            if state.dialogue.nvl_entries.is_empty() {
                return Self::Hidden;
            }
            if matches!(mode, "nvl2" | "nvl6" | "nvln") {
                Self::Nvl2
            } else if matches!(mode, "nvl3" | "nvl4" | "nvl5" | "nvlm") {
                Self::NvlFloat
            } else {
                Self::NvlVeil
            }
        } else {
            Self::Adv
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LeavingNvl {
    pub(crate) mode: DialogueVisualMode,
    pub(crate) entries: Vec<NvlEntry>,
    pub(crate) expected_lines: Vec<String>,
    pub(crate) elapsed: f32,
    pub(crate) duration: f32,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct GalleryLayerTransition {
    pub(crate) scope_key: String,
    pub(crate) variant_key: String,
    pub(crate) current_layers: Vec<UiCompositeLayer>,
    pub(crate) prev_layers: Option<Vec<UiCompositeLayer>>,
    pub(crate) elapsed: f32,
    pub(crate) duration: f32,
    pub(crate) last_frame_seq: u64,
}

impl GalleryLayerTransition {
    pub(crate) fn reset(&mut self) {
        self.scope_key.clear();
        self.variant_key.clear();
        self.current_layers.clear();
        self.prev_layers = None;
        self.elapsed = 0.0;
        self.duration = 0.0;
        self.last_frame_seq = 0;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn step_and_resolve(
        &mut self,
        dt: f32,
        scope_key: &str,
        variant_key: &str,
        layers: Vec<UiCompositeLayer>,
        duration: f32,
        ease_cubic: bool,
        frame_seq: u64,
    ) -> (Vec<UiCompositeLayer>, Vec<UiCompositeLayer>, f32) {
        if self.last_frame_seq == frame_seq
            && self.scope_key == scope_key
            && self.variant_key == variant_key
            && self.current_layers == layers
        {
            return self.resolve_output(ease_cubic);
        }
        self.last_frame_seq = frame_seq;

        let dt = dt.max(0.0);
        if self.scope_key != scope_key || self.variant_key.is_empty() {
            self.scope_key.clear();
            self.scope_key.push_str(scope_key);
            self.variant_key.clear();
            self.variant_key.push_str(variant_key);
            self.current_layers = layers;
            self.prev_layers = None;
            self.elapsed = duration;
            self.duration = duration;
            return (Vec::new(), self.current_layers.clone(), 1.0);
        }

        if self.variant_key != variant_key {
            self.variant_key.clear();
            self.variant_key.push_str(variant_key);
            if self.current_layers != layers && !self.current_layers.is_empty() {
                self.prev_layers = Some(std::mem::replace(&mut self.current_layers, layers));
                self.elapsed = 0.0;
                self.duration = duration.max(1e-4);
            } else {
                self.current_layers = layers;
                self.prev_layers = None;
                self.elapsed = duration;
                self.duration = duration;
            }
        } else if self.current_layers != layers {
            self.current_layers = layers;
        }

        if self.prev_layers.is_some() {
            self.elapsed += dt;
            let dur = self.duration.max(1e-4);
            if (self.elapsed / dur).clamp(0.0, 1.0) >= 1.0 {
                self.prev_layers = None;
            }
        }

        self.resolve_output(ease_cubic)
    }

    fn resolve_output(&self, ease_cubic: bool) -> (Vec<UiCompositeLayer>, Vec<UiCompositeLayer>, f32) {
        if let Some(prev) = self.prev_layers.as_ref() {
            let dur = self.duration.max(1e-4);
            let p = (self.elapsed / dur).clamp(0.0, 1.0);
            let blend_t = if ease_cubic { ease_in_out_cubic(p) } else { p };
            (prev.clone(), self.current_layers.clone(), blend_t)
        } else {
            (Vec::new(), self.current_layers.clone(), 1.0)
        }
    }
}

pub(crate) const THEME_TRANSITION_SECS: f32 = 0.45;
pub(crate) const THEME_ICON_SECS: f32 = 0.40;

/// 打字机逐字淡入/去模糊时间追踪器：按字符首次露出时的 UI 时钟时间戳驱动独立平滑锐化，
/// 避免标点停顿期间因 `visible_chars` 冻结而把标点卡死在半透明糊字状态，
/// 并在正常打完最后一字进入 `typewriter_done == true` 时让尾字自然完成剩余淡入而不硬切。
#[derive(Debug, Clone, Default)]
pub(crate) struct TypewriterFadeTracker {
    source_key: String,
    source_index: usize,
    reveal_times: Vec<f32>,
}

impl TypewriterFadeTracker {
    pub(crate) fn reset(&mut self) {
        self.source_key.clear();
        self.source_index = 0;
        self.reveal_times.clear();
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync(
        &mut self,
        source_key: &str,
        source_index: usize,
        visible_chars: usize,
        typewriter_done: bool,
        skip_mode: bool,
        enabled: bool,
        clock: f32,
        dt: f32,
    ) {
        let changed_source = self.source_key != source_key
            || self.source_index != source_index
            || visible_chars < self.reveal_times.len();
        if changed_source {
            self.source_key.clear();
            self.source_key.push_str(source_key);
            self.source_index = source_index;
            self.reveal_times.clear();
        }

        let settled_t = clock - crate::text::TYPEWRITER_CHAR_FADE_SECS;

        if !enabled || skip_mode {
            self.reveal_times.clear();
            self.reveal_times.resize(visible_chars, settled_t);
            return;
        }

        let prev = self.reveal_times.len();
        if visible_chars > prev {
            let added = visible_chars - prev;
            // 快进/瞬显/读档/回滚/中途点击瞬间全显：直接标记为已完成，绝不闪糊
            let instant_jump = typewriter_done && (changed_source || added > 4);
            if instant_jump {
                self.reveal_times.clear();
                self.reveal_times.resize(visible_chars, settled_t);
            } else if added == 1 {
                let min_t = self.reveal_times.last().copied().unwrap_or(f32::NEG_INFINITY);
                self.reveal_times.push(clock.max(min_t));
            } else {
                let min_t = self.reveal_times.last().copied().unwrap_or(f32::NEG_INFINITY);
                let step = (dt.clamp(0.008, 0.033) / added as f32).min(0.014);
                for i in 0..added {
                    let back = (added - 1 - i) as f32 * step;
                    self.reveal_times.push((clock - back).max(min_t));
                }
            }
        }
    }

    pub(crate) fn has_active_fade(&self, clock: f32) -> bool {
        self.reveal_times
            .last()
            .is_some_and(|&t| (clock - t) < crate::text::TYPEWRITER_CHAR_FADE_SECS)
    }

    pub(crate) fn fade_state(
        &self,
        clock: f32,
        prefix_chars: usize,
    ) -> Option<crate::text::TypewriterFadeState<'_>> {
        if !self.has_active_fade(clock) {
            return None;
        }
        Some(crate::text::TypewriterFadeState {
            reveal_times: &self.reveal_times,
            clock,
            prefix_chars,
        })
    }
}

/// 单节点递归渲染后向上反馈的流式布局增量（虚拟未缩放坐标）：
/// - `dx`：该节点因动态内容正向撑宽而产生的右缘增量（供父级向紧邻流式兄弟顺推）；
/// - `dy`：该节点因垂直列表展开或条件隐藏折叠产生的纵向位移增量。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct NodeLayoutDelta {
    pub(crate) dx: f32,
    pub(crate) dy: f32,
}

#[derive(Clone, Copy)]
pub(crate) struct RenderCtx {
    pub(crate) offset: [f32; 2],
    pub(crate) origin: [f32; 2],
    pub(crate) scale: [f32; 2],
    pub(crate) clip: Option<[f32; 4]>,
    pub(crate) alpha_mul: f32,
    pub(crate) anim_elapsed: f32,
    pub(crate) stagger_index: usize,
    pub(crate) interactive: bool,
    pub(crate) dark_sks: bool,
    pub(crate) dark_sks_t: f32,
    pub(crate) skip_root_particles: bool,
    pub(crate) in_mm_theme_btn: bool,
    pub(crate) windowed_overlay: bool,
    pub(crate) inherited_hover_t: f32,
    pub(crate) inherited_hover_color: Option<[f32; 4]>,
    pub(crate) inherited_hover_text_glow: Option<[f32; 4]>,
    pub(crate) inherited_hover_invert_clip: Option<[f32; 4]>,
    pub(crate) tab_glider_invert_clip: Option<[f32; 4]>,
    pub(crate) keycap_inverted: bool,
    pub(crate) inherited_selected: bool,
    pub(crate) inherited_active_color: Option<[f32; 4]>,
    pub(crate) inherited_active_text_glow: Option<[f32; 4]>,
    pub(crate) sibling_hover_t: f32,
    pub(crate) pixel_scale: [f32; 2],
    pub(crate) pill_width_override: Option<f32>,
    pub(crate) item_height_override: Option<f32>,
    /// 当前物理目标反算到 UI 虚拟坐标系的完整可见范围（16:9 下为 `[0, 0, 1280, 720]`，16:10 Contain 下为 `[0, -40, 1280, 800]`），
    /// 供全幅背景图与纯色浮层底板无缝外扩铺满整屏、消除边缘缝隙。
    pub(crate) full_rect: [f32; 4],
    pub(crate) in_quick_menu: bool,
    pub(crate) thumb_max_dim: Option<u32>,
    /// 当前节点在屏幕坐标系中允许水平展开的安全边界 `[min_x, max_x]`（由父容器结合兄弟停靠墙计算传入）。
    pub(crate) avail_h_bounds: Option<[f32; 2]>,
    /// 父级 `width_auto` 容器已为当前动态内容正向撑宽（允许内部未显式标注 `width_auto` 的动态文本叶节点顺滑撑宽）。
    pub(crate) in_expanded_auto_box: bool,
}

impl RenderCtx {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_offset_and_clip(
        self,
        offset: [f32; 2],
        origin: [f32; 2],
        scale: [f32; 2],
        clip: Option<[f32; 4]>,
        alpha_mul: f32,
        anim_elapsed: f32,
    ) -> Self {
        Self {
            offset,
            origin,
            scale,
            clip,
            alpha_mul,
            anim_elapsed,
            ..self
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_list_item(
        self,
        offset: [f32; 2],
        origin: [f32; 2],
        scale: [f32; 2],
        clip: Option<[f32; 4]>,
        alpha_mul: f32,
        anim_elapsed: f32,
        stagger_index: usize,
        thumb_max_dim: Option<u32>,
    ) -> Self {
        Self {
            stagger_index,
            skip_root_particles: false,
            inherited_hover_t: 0.0,
            inherited_hover_color: None,
            inherited_hover_text_glow: None,
            inherited_hover_invert_clip: None,
            keycap_inverted: false,
            inherited_selected: false,
            inherited_active_color: None,
            inherited_active_text_glow: None,
            sibling_hover_t: 0.0,
            pill_width_override: None,
            item_height_override: None,
            thumb_max_dim,
            avail_h_bounds: None,
            in_expanded_auto_box: false,
            ..self.with_offset_and_clip(offset, origin, scale, clip, alpha_mul, anim_elapsed)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_deferred_tooltip(
        self,
        offset: [f32; 2],
        origin: [f32; 2],
        scale: [f32; 2],
        alpha_mul: f32,
        anim_elapsed: f32,
        stagger_index: usize,
        in_mm_theme_btn: bool,
        sibling_hover_t: f32,
        in_quick_menu: bool,
    ) -> Self {
        Self {
            stagger_index,
            interactive: false,
            skip_root_particles: false,
            in_mm_theme_btn,
            inherited_hover_t: 0.0,
            inherited_hover_color: None,
            inherited_hover_text_glow: None,
            inherited_hover_invert_clip: None,
            keycap_inverted: false,
            inherited_selected: false,
            inherited_active_color: None,
            inherited_active_text_glow: None,
            sibling_hover_t,
            pill_width_override: None,
            item_height_override: None,
            in_quick_menu,
            avail_h_bounds: None,
            in_expanded_auto_box: false,
            ..self.with_offset_and_clip(offset, origin, scale, None, alpha_mul, anim_elapsed)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_child(
        self,
        offset: [f32; 2],
        origin: [f32; 2],
        scale: [f32; 2],
        clip: Option<[f32; 4]>,
        alpha_mul: f32,
        anim_elapsed: f32,
        stagger_index: usize,
        in_mm_theme_btn: bool,
        in_quick_menu: bool,
    ) -> Self {
        Self {
            stagger_index,
            skip_root_particles: false,
            in_mm_theme_btn,
            item_height_override: None,
            in_quick_menu,
            avail_h_bounds: None,
            in_expanded_auto_box: false,
            ..self.with_offset_and_clip(offset, origin, scale, clip, alpha_mul, anim_elapsed)
        }
    }
}
