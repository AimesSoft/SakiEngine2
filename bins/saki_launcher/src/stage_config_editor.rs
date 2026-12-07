//! Studio 工作台「站位 / 动画新建与编辑浮窗」及「16:9 实时舞台可视化拖拽 Gizmo」。
//!
//! 设计原则：
//! - 零第三方 GUI 依赖，纯 `UiDrawCommand` 原生渲染，与 `DevToolsTheme` 四套主题实时同步；
//! - 非遮挡右侧浮窗布局，完整暴露 16:9 实时舞台并支持包围盒平移拖拽、四角手柄缩放、滚轮微调；
//! - 遵循 `let-layout-explain`：用分组、3×3 锚点宫格、滑块/步进器、关键帧条目与舞台反馈直接表达。

use saki_app::{AppKey, AppModifiers};
use saki_devtools::DevToolsTheme;
use saki_renderer::UiDrawCommand;
use saki_script::ast::{SksAnimKeyframe, SksAnimationDecl, SksPoseDecl};
use saki_script::{
    SKS_ANIM_WARPERS, format_sks_animation_block, format_sks_float, format_sks_pose_line,
    format_sks_signed_delta, validate_sks_config_id,
};
use saki_ui_native::text::TextEngine;
use saki_vm::StageCharacterMetrics;

const FONT_UI: &str = "PingFang SC";
const FONT_CODE: &str = "Menlo, SF Mono, PingFang SC, Hiragino Sans GB";

const POSE_ANCHOR_GRID: [[(&str, &str); 3]; 3] = [
    [
        ("topLeft", "左上"),
        ("topCenter", "中上"),
        ("topRight", "右上"),
    ],
    [
        ("centerLeft", "左中"),
        ("center", "居中"),
        ("centerRight", "右中"),
    ],
    [
        ("bottomLeft", "左下"),
        ("bottomCenter", "中下"),
        ("bottomRight", "右下"),
    ],
];

const ANIM_PROP_SPECS: [AnimPropSpec; 5] = [
    AnimPropSpec {
        key: "xcenter",
        short: "x",
        min: -1.0,
        max: 1.0,
        step: 0.02,
        fine_step: 0.005,
    },
    AnimPropSpec {
        key: "ycenter",
        short: "y",
        min: -1.0,
        max: 1.0,
        step: 0.02,
        fine_step: 0.005,
    },
    AnimPropSpec {
        key: "scale",
        short: "s",
        min: -1.5,
        max: 1.5,
        step: 0.05,
        fine_step: 0.01,
    },
    AnimPropSpec {
        key: "alpha",
        short: "a",
        min: -1.0,
        max: 1.0,
        step: 0.05,
        fine_step: 0.01,
    },
    AnimPropSpec {
        key: "rotation",
        short: "r",
        min: -3.14,
        max: 3.14,
        step: 0.05,
        fine_step: 0.01,
    },
];

const STAGE_SNAP_TOLERANCE: f64 = 0.008;
const CORNER_HANDLE_VISUAL_SIZE: f32 = 10.0;
const CORNER_HANDLE_HIT_SIZE: f32 = 16.0;

#[derive(Debug, Clone, Copy)]
struct AnimPropSpec {
    key: &'static str,
    short: &'static str,
    min: f64,
    max: f64,
    step: f64,
    fine_step: f64,
}

/// 编辑器向 `LauncherApp` 发出的结构化控制事件。
#[derive(Debug, Clone, PartialEq)]
pub enum StageConfigEditorEvent {
    PreviewPose {
        decl: SksPoseDecl,
    },
    PreviewAnimationFrame {
        decl: SksAnimationDecl,
        frame_index: Option<usize>,
        base_pose_id: Option<String>,
    },
    PlayAnimation {
        decl: SksAnimationDecl,
        repeat_count: Option<i32>,
        base_pose_id: Option<String>,
    },
    StopAnimation {
        decl: SksAnimationDecl,
        frame_index: Option<usize>,
        base_pose_id: Option<String>,
    },
    SavePose {
        original_id: Option<String>,
        decl: SksPoseDecl,
        insert_into_script: bool,
    },
    DeletePose {
        id: String,
    },
    SaveAnimation {
        original_name: Option<String>,
        decl: SksAnimationDecl,
        insert_into_script: bool,
    },
    DeleteAnimation {
        name: String,
    },
    Closed {
        was_pose: bool,
    },
}

#[derive(Debug, Clone, Copy)]
struct EditorPalette {
    bg: [f32; 4],
    header_bg: [f32; 4],
    footer_bg: [f32; 4],
    card: [f32; 4],
    card_hov: [f32; 4],
    input_bg: [f32; 4],
    code_bg: [f32; 4],
    border: [f32; 4],
    border_strong: [f32; 4],
    text: [f32; 4],
    text_bright: [f32; 4],
    muted: [f32; 4],
    code: [f32; 4],
    accent: [f32; 4],
    accent_hov: [f32; 4],
    accent_border: [f32; 4],
    accent_text: [f32; 4],
    primary: [f32; 4],
    primary_hov: [f32; 4],
    primary_border: [f32; 4],
    primary_text: [f32; 4],
    btn: [f32; 4],
    btn_hov: [f32; 4],
    danger: [f32; 4],
    danger_hov: [f32; 4],
    danger_border: [f32; 4],
    danger_text: [f32; 4],
    slider_track: [f32; 4],
    slider_fill: [f32; 4],
    scrollbar: [f32; 4],
    gizmo_accent: [f32; 4],
    gizmo_guide: [f32; 4],
    gizmo_guide_snap: [f32; 4],
    gizmo_handle_fill: [f32; 4],
    gizmo_pill_bg: [f32; 4],
    gizmo_pill_text: [f32; 4],
    corner_radius: f32,
}

fn palette(theme: DevToolsTheme) -> EditorPalette {
    match theme {
        DevToolsTheme::Dark => EditorPalette {
            bg: [0.102, 0.102, 0.108, 0.98],
            header_bg: [0.125, 0.125, 0.132, 1.0],
            footer_bg: [0.086, 0.086, 0.092, 1.0],
            card: [0.145, 0.145, 0.153, 1.0],
            card_hov: [0.188, 0.192, 0.205, 1.0],
            input_bg: [0.075, 0.075, 0.082, 1.0],
            code_bg: [0.082, 0.084, 0.090, 1.0],
            border: [0.21, 0.21, 0.225, 1.0],
            border_strong: [0.30, 0.30, 0.32, 1.0],
            text: [0.84, 0.84, 0.86, 1.0],
            text_bright: [0.95, 0.95, 0.97, 1.0],
            muted: [0.56, 0.56, 0.60, 1.0],
            code: [0.62, 0.82, 0.96, 1.0],
            accent: [0.18, 0.24, 0.30, 1.0],
            accent_hov: [0.22, 0.29, 0.36, 1.0],
            accent_border: [0.25, 0.62, 1.0, 0.95],
            accent_text: [0.95, 0.97, 1.0, 1.0],
            primary: [0.055, 0.388, 0.612, 1.0],
            primary_hov: [0.075, 0.467, 0.733, 1.0],
            primary_border: [0.15, 0.52, 0.78, 1.0],
            primary_text: [0.96, 0.97, 0.98, 1.0],
            btn: [0.165, 0.165, 0.175, 1.0],
            btn_hov: [0.22, 0.225, 0.24, 1.0],
            danger: [0.22, 0.13, 0.13, 1.0],
            danger_hov: [0.38, 0.16, 0.16, 1.0],
            danger_border: [0.68, 0.28, 0.28, 1.0],
            danger_text: [0.95, 0.64, 0.64, 1.0],
            slider_track: [0.22, 0.22, 0.24, 1.0],
            slider_fill: [0.24, 0.60, 0.96, 1.0],
            scrollbar: [1.0, 1.0, 1.0, 0.24],
            gizmo_accent: [0.28, 0.70, 1.0, 0.95],
            gizmo_guide: [1.0, 1.0, 1.0, 0.18],
            gizmo_guide_snap: [0.35, 0.85, 0.65, 0.72],
            gizmo_handle_fill: [0.08, 0.10, 0.13, 0.95],
            gizmo_pill_bg: [0.07, 0.08, 0.10, 0.86],
            gizmo_pill_text: [0.95, 0.96, 0.98, 1.0],
            corner_radius: 2.0,
        },
        DevToolsTheme::Light => EditorPalette {
            bg: [0.957, 0.945, 0.910, 0.99],
            header_bg: [0.933, 0.918, 0.878, 1.0],
            footer_bg: [0.933, 0.918, 0.878, 1.0],
            card: [0.980, 0.973, 0.949, 1.0],
            card_hov: [0.902, 0.933, 0.929, 1.0],
            input_bg: [0.992, 0.988, 0.976, 1.0],
            code_bg: [0.925, 0.902, 0.843, 1.0],
            border: [0.810, 0.790, 0.735, 1.0],
            border_strong: [0.169, 0.271, 0.247, 1.0],
            text: [0.118, 0.208, 0.188, 1.0],
            text_bright: [0.082, 0.155, 0.140, 1.0],
            muted: [0.310, 0.390, 0.370, 1.0],
            code: [0.137, 0.361, 0.412, 1.0],
            accent: [0.855, 0.922, 0.933, 1.0],
            accent_hov: [0.785, 0.880, 0.895, 1.0],
            accent_border: [0.200, 0.510, 0.590, 1.0],
            accent_text: [0.100, 0.310, 0.360, 1.0],
            primary: [0.173, 0.447, 0.510, 1.0],
            primary_hov: [0.137, 0.361, 0.412, 1.0],
            primary_border: [0.118, 0.208, 0.188, 1.0],
            primary_text: [0.980, 0.973, 0.949, 1.0],
            btn: [0.980, 0.973, 0.949, 1.0],
            btn_hov: [0.902, 0.933, 0.929, 1.0],
            danger: [0.965, 0.895, 0.895, 1.0],
            danger_hov: [0.930, 0.820, 0.820, 1.0],
            danger_border: [0.722, 0.290, 0.290, 1.0],
            danger_text: [0.722, 0.250, 0.250, 1.0],
            slider_track: [0.835, 0.816, 0.765, 1.0],
            slider_fill: [0.173, 0.447, 0.510, 1.0],
            scrollbar: [0.169, 0.271, 0.247, 0.26],
            gizmo_accent: [0.173, 0.560, 0.640, 0.96],
            gizmo_guide: [1.0, 1.0, 1.0, 0.24],
            gizmo_guide_snap: [0.173, 0.720, 0.560, 0.85],
            gizmo_handle_fill: [0.980, 0.973, 0.949, 0.96],
            gizmo_pill_bg: [0.118, 0.208, 0.188, 0.88],
            gizmo_pill_text: [0.980, 0.973, 0.949, 1.0],
            corner_radius: 0.0,
        },
        DevToolsTheme::MisarinLight => EditorPalette {
            bg: [0.935, 0.935, 0.945, 0.99],
            header_bg: [0.960, 0.960, 0.968, 1.0],
            footer_bg: [0.960, 0.960, 0.968, 1.0],
            card: [0.978, 0.978, 0.985, 1.0],
            card_hov: [0.915, 0.915, 0.928, 1.0],
            input_bg: [1.0, 1.0, 1.0, 1.0],
            code_bg: [0.965, 0.965, 0.972, 1.0],
            border: [0.737, 0.737, 0.776, 1.0],
            border_strong: [0.094, 0.094, 0.110, 1.0],
            text: [0.094, 0.094, 0.110, 1.0],
            text_bright: [0.06, 0.06, 0.08, 1.0],
            muted: [0.369, 0.369, 0.408, 1.0],
            code: [0.094, 0.094, 0.110, 1.0],
            accent: [0.860, 0.860, 0.885, 1.0],
            accent_hov: [0.815, 0.815, 0.848, 1.0],
            accent_border: [0.094, 0.094, 0.110, 1.0],
            accent_text: [0.094, 0.094, 0.110, 1.0],
            primary: [0.094, 0.094, 0.110, 1.0],
            primary_hov: [0.200, 0.200, 0.228, 1.0],
            primary_border: [0.094, 0.094, 0.110, 1.0],
            primary_text: [0.978, 0.978, 0.985, 1.0],
            btn: [0.978, 0.978, 0.985, 1.0],
            btn_hov: [0.905, 0.905, 0.920, 1.0],
            danger: [0.945, 0.945, 0.955, 1.0],
            danger_hov: [0.875, 0.875, 0.895, 1.0],
            danger_border: [0.094, 0.094, 0.110, 1.0],
            danger_text: [0.094, 0.094, 0.110, 1.0],
            slider_track: [0.810, 0.810, 0.840, 1.0],
            slider_fill: [0.140, 0.140, 0.165, 1.0],
            scrollbar: [0.094, 0.094, 0.110, 0.24],
            gizmo_accent: [0.96, 0.96, 0.98, 0.95],
            gizmo_guide: [1.0, 1.0, 1.0, 0.22],
            gizmo_guide_snap: [1.0, 1.0, 1.0, 0.80],
            gizmo_handle_fill: [0.094, 0.094, 0.110, 0.95],
            gizmo_pill_bg: [0.094, 0.094, 0.110, 0.88],
            gizmo_pill_text: [0.978, 0.978, 0.985, 1.0],
            corner_radius: 3.0,
        },
        DevToolsTheme::MisarinDark => EditorPalette {
            bg: [0.157, 0.157, 0.157, 0.98],
            header_bg: [0.196, 0.196, 0.196, 1.0],
            footer_bg: [0.196, 0.196, 0.196, 1.0],
            card: [0.205, 0.205, 0.205, 1.0],
            card_hov: [0.245, 0.245, 0.245, 1.0],
            input_bg: [0.118, 0.118, 0.118, 1.0],
            code_bg: [0.118, 0.118, 0.118, 1.0],
            border: [0.337, 0.337, 0.337, 1.0],
            border_strong: [0.918, 0.918, 0.918, 0.85],
            text: [0.918, 0.918, 0.918, 1.0],
            text_bright: [0.96, 0.96, 0.96, 1.0],
            muted: [0.620, 0.620, 0.620, 1.0],
            code: [0.918, 0.918, 0.918, 1.0],
            accent: [0.255, 0.255, 0.255, 1.0],
            accent_hov: [0.305, 0.305, 0.305, 1.0],
            accent_border: [0.918, 0.918, 0.918, 0.92],
            accent_text: [0.96, 0.96, 0.96, 1.0],
            primary: [0.918, 0.918, 0.918, 1.0],
            primary_hov: [0.820, 0.820, 0.820, 1.0],
            primary_border: [0.918, 0.918, 0.918, 1.0],
            primary_text: [0.118, 0.118, 0.118, 1.0],
            btn: [0.205, 0.205, 0.205, 1.0],
            btn_hov: [0.265, 0.265, 0.265, 1.0],
            danger: [0.205, 0.205, 0.205, 1.0],
            danger_hov: [0.280, 0.280, 0.280, 1.0],
            danger_border: [0.680, 0.680, 0.680, 1.0],
            danger_text: [0.94, 0.94, 0.94, 1.0],
            slider_track: [0.30, 0.30, 0.30, 1.0],
            slider_fill: [0.918, 0.918, 0.918, 1.0],
            scrollbar: [0.918, 0.918, 0.918, 0.28],
            gizmo_accent: [0.93, 0.93, 0.93, 0.95],
            gizmo_guide: [1.0, 1.0, 1.0, 0.18],
            gizmo_guide_snap: [1.0, 1.0, 1.0, 0.80],
            gizmo_handle_fill: [0.14, 0.14, 0.14, 0.95],
            gizmo_pill_bg: [0.10, 0.10, 0.10, 0.88],
            gizmo_pill_text: [0.95, 0.95, 0.95, 1.0],
            corner_radius: 3.0,
        },
    }
}

#[derive(Debug, Clone)]
pub struct PoseEditorState {
    pub original_id: Option<String>,
    pub initial_draft: SksPoseDecl,
    pub draft: SksPoseDecl,
    pub existing_ids: Vec<String>,
    pub confirm_delete: bool,
}

impl PoseEditorState {
    pub fn validate(&self) -> Result<(), String> {
        let trimmed = self.draft.id.trim();
        validate_sks_config_id(trimmed)?;
        let is_dup = self.existing_ids.iter().any(|existing| {
            existing.eq_ignore_ascii_case(trimmed)
                && self
                    .original_id
                    .as_deref()
                    .is_none_or(|orig| !orig.eq_ignore_ascii_case(existing))
        });
        if is_dup {
            return Err(format!("已存在同名站位 `{trimmed}`"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct AnimationEditorState {
    pub original_name: Option<String>,
    pub draft: SksAnimationDecl,
    pub existing_names: Vec<String>,
    pub available_poses: Vec<String>,
    pub base_pose_id: Option<String>,
    pub base_pose_dropdown_open: bool,
    pub base_pose_dropdown_scroll: f32,
    /// `None` = 初始态（`preset_properties`）；`Some(i)` = 第 `i` 个关键帧。
    pub selected_frame: Option<usize>,
    pub is_playing: bool,
    pub loop_playback: bool,
    pub kf_scroll: f32,
    pub confirm_delete: bool,
}

impl AnimationEditorState {
    pub fn validate(&self) -> Result<(), String> {
        let trimmed = self.draft.name.trim();
        validate_sks_config_id(trimmed)?;
        let is_dup = self.existing_names.iter().any(|existing| {
            existing.eq_ignore_ascii_case(trimmed)
                && self
                    .original_name
                    .as_deref()
                    .is_none_or(|orig| !orig.eq_ignore_ascii_case(existing))
        });
        if is_dup {
            return Err(format!("已存在同名动画 `{trimmed}`"));
        }
        Ok(())
    }

    pub fn total_duration(&self) -> f64 {
        self.draft
            .keyframes
            .iter()
            .map(|kf| kf.duration.max(0.0))
            .sum()
    }

    pub fn is_selected_hold(&self) -> bool {
        self.selected_frame
            .and_then(|idx| self.draft.keyframes.get(idx))
            .is_some_and(|kf| kf.kind.eq_ignore_ascii_case("hold"))
    }

    fn selected_props(&self) -> Option<&Vec<(String, f64)>> {
        match self.selected_frame {
            None => Some(&self.draft.preset_properties),
            Some(idx) => self.draft.keyframes.get(idx).map(|kf| &kf.properties),
        }
    }

    fn selected_props_mut(&mut self) -> Option<&mut Vec<(String, f64)>> {
        match self.selected_frame {
            None => Some(&mut self.draft.preset_properties),
            Some(idx) => self.draft.keyframes.get_mut(idx).map(|kf| &mut kf.properties),
        }
    }

    pub fn get_selected_prop(&self, key: &str) -> Option<f64> {
        self.selected_props()?
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| *v)
    }

    pub fn set_selected_prop(&mut self, key: &str, value: f64) -> bool {
        if self.is_selected_hold() {
            return false;
        }
        let Some(props) = self.selected_props_mut() else {
            return false;
        };
        let rounded = round3(value);
        if let Some((_, v)) = props.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
            *v = rounded;
        } else {
            props.push((key.to_string(), rounded));
        }
        true
    }

    pub fn remove_selected_prop(&mut self, key: &str) -> bool {
        let Some(props) = self.selected_props_mut() else {
            return false;
        };
        let before = props.len();
        props.retain(|(k, _)| !k.eq_ignore_ascii_case(key));
        props.len() != before
    }

    fn extra_props_in_selected(&self) -> Vec<String> {
        let Some(props) = self.selected_props() else {
            return Vec::new();
        };
        props
            .iter()
            .filter(|(k, _)| !ANIM_PROP_SPECS.iter().any(|s| s.key.eq_ignore_ascii_case(k)))
            .map(|(k, v)| format!("{k}{}", format_sks_signed_delta(*v)))
            .collect()
    }
}

#[derive(Debug, Clone)]
enum EditorMode {
    Closed,
    Pose(PoseEditorState),
    Animation(AnimationEditorState),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumericField {
    PoseScale,
    PoseXCenter,
    PoseYCenter,
    AnimDuration,
    AnimProp(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveInput {
    Id,
    Numeric(NumericField),
}

#[derive(Debug, Clone)]
enum ActiveDrag {
    Slider {
        field: NumericField,
        track_rect: [f32; 4],
        min: f64,
        max: f64,
    },
    StageMove {
        start_pointer: [f32; 2],
        start_x: f64,
        start_y: f64,
    },
    StageScale {
        anchor_screen: [f32; 2],
        start_dist: f32,
        start_scale: f64,
        base_scale: f64,
        is_pose: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
enum HitAction {
    Close,
    FocusId,
    // Pose controls
    PoseAnchor(String),
    PoseToggleAuto,
    PoseReset,
    PoseQuickValue { field: NumericField, value: f64 },
    // Animation controls
    AnimToggleBasePoseDropdown,
    AnimSelectBasePose(Option<String>),
    AnimTogglePlay,
    AnimToggleLoop,
    AnimSelectFrame(Option<usize>),
    AnimMoveFrameUp(usize),
    AnimMoveFrameDown(usize),
    AnimDeleteFrame(usize),
    AnimAddKeyframe,
    AnimAddHold,
    AnimSetWarper(String),
    AnimClearProp(usize),
    // Shared numeric controls
    Slider {
        field: NumericField,
        track_rect: [f32; 4],
        min: f64,
        max: f64,
    },
    Step {
        field: NumericField,
        delta: f64,
        min: f64,
        max: f64,
    },
    FocusNumeric(NumericField),
    // Footer
    Delete,
    Cancel,
    Save { insert: bool },
}

#[derive(Debug, Clone)]
struct HitRegion {
    rect: [f32; 4],
    action: HitAction,
    is_dropdown: bool,
}

#[derive(Debug, Clone, Copy)]
struct StageGizmoGeom {
    bbox_screen: [f32; 4],
    anchor_screen: [f32; 2],
    corners: [[f32; 2]; 4],
}

pub struct StageConfigEditor {
    mode: EditorMode,
    theme: DevToolsTheme,
    shift_held: bool,
    pointer: [f32; 2],
    last_panel_rect: [f32; 4],
    kf_list_rect: [f32; 4],
    kf_max_scroll: f32,
    dropdown_rect: [f32; 4],
    dropdown_max_scroll: f32,
    hits: Vec<HitRegion>,
    active_input: Option<ActiveInput>,
    numeric_buf: String,
    active_drag: Option<ActiveDrag>,
    hovered_stage_corner: Option<usize>,
    hovered_stage_bbox: bool,
    snapped_x: bool,
    snapped_y: bool,
}

impl Default for StageConfigEditor {
    fn default() -> Self {
        Self::new()
    }
}

impl StageConfigEditor {
    pub fn new() -> Self {
        Self {
            mode: EditorMode::Closed,
            theme: DevToolsTheme::Dark,
            shift_held: false,
            pointer: [0.0, 0.0],
            last_panel_rect: [784.0, 44.0, 488.0, 668.0],
            kf_list_rect: [0.0; 4],
            kf_max_scroll: 0.0,
            dropdown_rect: [0.0; 4],
            dropdown_max_scroll: 0.0,
            hits: Vec::new(),
            active_input: None,
            numeric_buf: String::new(),
            active_drag: None,
            hovered_stage_corner: None,
            hovered_stage_bbox: false,
            snapped_x: false,
            snapped_y: false,
        }
    }

    pub fn set_theme(&mut self, theme: DevToolsTheme) {
        self.theme = theme;
    }

    pub fn set_shift_held(&mut self, shift: bool) {
        self.shift_held = shift;
    }

    pub fn is_open(&self) -> bool {
        !matches!(self.mode, EditorMode::Closed)
    }

    pub fn is_anim_mode(&self) -> bool {
        matches!(self.mode, EditorMode::Animation(_))
    }

    pub fn is_text_input_focused(&self) -> bool {
        self.active_input.is_some()
    }

    #[cfg(test)]
    pub fn pose_draft(&self) -> Option<&SksPoseDecl> {
        match &self.mode {
            EditorMode::Pose(st) => Some(&st.draft),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn animation_draft(&self) -> Option<&SksAnimationDecl> {
        match &self.mode {
            EditorMode::Animation(st) => Some(&st.draft),
            _ => None,
        }
    }

    pub fn active_base_pose_id(&self) -> Option<&str> {
        match &self.mode {
            EditorMode::Animation(st) => st.base_pose_id.as_deref(),
            _ => None,
        }
    }

    pub fn sync_playback_finished(&mut self) {
        if let EditorMode::Animation(st) = &mut self.mode {
            if st.is_playing && !st.loop_playback {
                st.is_playing = false;
            }
        }
    }

    /// 计算右侧不遮挡 16:9 实时舞台的浮窗矩形。
    pub fn panel_rect(vp_rect: [f32; 4], logical_w: f32, logical_h: f32) -> [f32; 4] {
        let min_x = vp_rect[0] + vp_rect[2];
        let max_avail_w = (logical_w - min_x - 8.0).max(320.0);
        let w = 488.0f32.min(max_avail_w);
        let x = (logical_w - w - 8.0).max(min_x);
        let y = 44.0f32;
        let h = (logical_h - y - 8.0).clamp(480.0, 668.0);
        [x, y, w, h]
    }

    pub fn is_hovered_interactive(&self) -> bool {
        if !self.is_open() {
            return false;
        }
        if self.active_drag.is_some() || self.hovered_stage_corner.is_some() || self.hovered_stage_bbox {
            return true;
        }
        let [mx, my] = self.pointer;
        self.hits.iter().any(|h| point_in_rect(mx, my, h.rect))
    }

    /// 打开站位新建/编辑浮窗，并立即发出一次实时舞台预览事件。
    pub fn open_pose_editor(
        &mut self,
        existing: Option<&SksPoseDecl>,
        existing_ids: Vec<String>,
    ) -> Vec<StageConfigEditorEvent> {
        let (original_id, draft) = match existing {
            Some(p) => (Some(p.id.clone()), p.clone()),
            None => (
                None,
                SksPoseDecl {
                    id: suggest_unique_id("pose", &existing_ids),
                    scale: 1.0,
                    xcenter: 0.5,
                    ycenter: 1.0,
                    anchor: "bottomCenter".to_string(),
                },
            ),
        };
        let preview_decl = draft.clone();
        self.mode = EditorMode::Pose(PoseEditorState {
            original_id,
            initial_draft: draft.clone(),
            draft,
            existing_ids,
            confirm_delete: false,
        });
        self.active_input = None;
        self.numeric_buf.clear();
        self.active_drag = None;
        self.snapped_x = false;
        self.snapped_y = false;
        vec![StageConfigEditorEvent::PreviewPose { decl: preview_decl }]
    }

    /// 打开动画新建/编辑浮窗，并立即定格预览当前选中帧。
    pub fn open_animation_editor(
        &mut self,
        existing: Option<&SksAnimationDecl>,
        existing_names: Vec<String>,
        available_poses: Vec<String>,
    ) -> Vec<StageConfigEditorEvent> {
        let (original_name, draft, selected_frame) = match existing {
            Some(a) => {
                let sel = if a.keyframes.is_empty() {
                    None
                } else {
                    Some(0)
                };
                (Some(a.name.clone()), a.clone(), sel)
            }
            None => (
                None,
                SksAnimationDecl {
                    name: suggest_unique_id("anim", &existing_names),
                    profile: "saki".to_string(),
                    preset_properties: Vec::new(),
                    keyframes: vec![
                        SksAnimKeyframe {
                            kind: "ease".to_string(),
                            duration: 0.25,
                            properties: vec![("ycenter".to_string(), -0.05)],
                        },
                        SksAnimKeyframe {
                            kind: "ease".to_string(),
                            duration: 0.25,
                            properties: vec![("ycenter".to_string(), 0.0)],
                        },
                    ],
                },
                Some(0),
            ),
        };
        let preview_decl = draft.clone();
        self.mode = EditorMode::Animation(AnimationEditorState {
            original_name,
            draft,
            existing_names,
            available_poses,
            base_pose_id: None,
            base_pose_dropdown_open: false,
            base_pose_dropdown_scroll: 0.0,
            selected_frame,
            is_playing: false,
            loop_playback: false,
            kf_scroll: 0.0,
            confirm_delete: false,
        });
        self.active_input = None;
        self.numeric_buf.clear();
        self.active_drag = None;
        self.snapped_x = false;
        self.snapped_y = false;
        vec![StageConfigEditorEvent::PreviewAnimationFrame {
            decl: preview_decl,
            frame_index: selected_frame,
            base_pose_id: None,
        }]
    }

    pub fn close(&mut self) -> Vec<StageConfigEditorEvent> {
        let was_pose = match self.mode {
            EditorMode::Closed => return Vec::new(),
            EditorMode::Pose(_) => true,
            EditorMode::Animation(_) => false,
        };
        self.mode = EditorMode::Closed;
        self.active_input = None;
        self.numeric_buf.clear();
        self.active_drag = None;
        self.hits.clear();
        self.hovered_stage_corner = None;
        self.hovered_stage_bbox = false;
        self.snapped_x = false;
        self.snapped_y = false;
        vec![StageConfigEditorEvent::Closed { was_pose }]
    }

    /// 关闭浮窗但不发送 `Closed` 还原事件（用于保存/删除成功并热重载后的清理）。
    pub fn dismiss_after_commit(&mut self) {
        self.mode = EditorMode::Closed;
        self.active_input = None;
        self.numeric_buf.clear();
        self.active_drag = None;
        self.hits.clear();
        self.hovered_stage_corner = None;
        self.hovered_stage_bbox = false;
        self.snapped_x = false;
        self.snapped_y = false;
    }

    fn compute_stage_gizmo_geom(
        vp_rect: [f32; 4],
        metrics: Option<&StageCharacterMetrics>,
    ) -> Option<StageGizmoGeom> {
        let m = metrics?;
        let cw = m.canvas_size[0].max(1.0);
        let ch = m.canvas_size[1].max(1.0);
        let sx = vp_rect[0] + (m.draw_rect[0] / cw) * vp_rect[2];
        let sy = vp_rect[1] + (m.draw_rect[1] / ch) * vp_rect[3];
        let sw = (m.draw_rect[2] / cw) * vp_rect[2];
        let sh = (m.draw_rect[3] / ch) * vp_rect[3];
        let ax = vp_rect[0] + (m.anchor_pos[0] / cw) * vp_rect[2];
        let ay = vp_rect[1] + (m.anchor_pos[1] / ch) * vp_rect[3];

        // 角手柄可视/命中位置内收至舞台安全边距，确保立绘放大超界时依然可抓角缩放
        let pad = 7.0;
        let min_x = vp_rect[0] + pad;
        let max_x = vp_rect[0] + vp_rect[2] - pad;
        let min_y = vp_rect[1] + pad;
        let max_y = vp_rect[1] + vp_rect[3] - pad;
        let x0 = sx.clamp(min_x, max_x);
        let y0 = sy.clamp(min_y, max_y);
        let x1 = (sx + sw).clamp(min_x, max_x);
        let y1 = (sy + sh).clamp(min_y, max_y);

        Some(StageGizmoGeom {
            bbox_screen: [sx, sy, sw, sh],
            anchor_screen: [ax, ay],
            corners: [[x0, y0], [x1, y0], [x0, y1], [x1, y1]],
        })
    }

    fn hit_test_stage_corner(vx: f32, vy: f32, geom: &StageGizmoGeom) -> Option<usize> {
        let half = CORNER_HANDLE_HIT_SIZE * 0.5;
        for (i, [cx, cy]) in geom.corners.iter().enumerate() {
            if (vx - cx).abs() <= half && (vy - cy).abs() <= half {
                return Some(i);
            }
        }
        None
    }

    fn emit_preview_event(&self) -> Option<StageConfigEditorEvent> {
        match &self.mode {
            EditorMode::Closed => None,
            EditorMode::Pose(st) => Some(StageConfigEditorEvent::PreviewPose {
                decl: st.draft.clone(),
            }),
            EditorMode::Animation(st) => Some(StageConfigEditorEvent::PreviewAnimationFrame {
                decl: st.draft.clone(),
                frame_index: st.selected_frame,
                base_pose_id: st.base_pose_id.clone(),
            }),
        }
    }

    fn current_numeric_value(&self, field: NumericField) -> Option<f64> {
        match (&self.mode, field) {
            (EditorMode::Pose(st), NumericField::PoseScale) => Some(st.draft.scale),
            (EditorMode::Pose(st), NumericField::PoseXCenter) => Some(st.draft.xcenter),
            (EditorMode::Pose(st), NumericField::PoseYCenter) => Some(st.draft.ycenter),
            (EditorMode::Animation(st), NumericField::AnimDuration) => st
                .selected_frame
                .and_then(|idx| st.draft.keyframes.get(idx))
                .map(|kf| kf.duration),
            (EditorMode::Animation(st), NumericField::AnimProp(prop_idx)) => {
                let spec = ANIM_PROP_SPECS.get(prop_idx)?;
                Some(st.get_selected_prop(spec.key).unwrap_or(0.0))
            }
            _ => None,
        }
    }

    fn apply_numeric_value(&mut self, field: NumericField, value: f64) -> bool {
        let rounded = round3(value);
        match (&mut self.mode, field) {
            (EditorMode::Pose(st), NumericField::PoseScale) => {
                let clamped = rounded.clamp(0.0, 3.0);
                if (st.draft.scale - clamped).abs() > 1e-6 {
                    st.draft.scale = clamped;
                    return true;
                }
            }
            (EditorMode::Pose(st), NumericField::PoseXCenter) => {
                let clamped = rounded.clamp(-0.25, 1.25);
                if (st.draft.xcenter - clamped).abs() > 1e-6 {
                    st.draft.xcenter = clamped;
                    return true;
                }
            }
            (EditorMode::Pose(st), NumericField::PoseYCenter) => {
                let clamped = rounded.clamp(-0.25, 1.50);
                if (st.draft.ycenter - clamped).abs() > 1e-6 {
                    st.draft.ycenter = clamped;
                    return true;
                }
            }
            (EditorMode::Animation(st), NumericField::AnimDuration) => {
                let clamped = rounded.clamp(0.02, 3.0);
                if let Some(idx) = st.selected_frame {
                    if let Some(kf) = st.draft.keyframes.get_mut(idx) {
                        if (kf.duration - clamped).abs() > 1e-6 {
                            kf.duration = clamped;
                            st.is_playing = false;
                            return true;
                        }
                    }
                }
            }
            (EditorMode::Animation(st), NumericField::AnimProp(prop_idx)) => {
                if let Some(spec) = ANIM_PROP_SPECS.get(prop_idx) {
                    let clamped = rounded.clamp(spec.min, spec.max);
                    st.is_playing = false;
                    return st.set_selected_prop(spec.key, clamped);
                }
            }
            _ => {}
        }
        false
    }

    fn commit_active_numeric_input(&mut self) -> Vec<StageConfigEditorEvent> {
        let mut events = Vec::new();
        if let Some(ActiveInput::Numeric(field)) = self.active_input.clone() {
            let trimmed = self.numeric_buf.trim();
            if let Ok(parsed) = trimmed.parse::<f64>() {
                if parsed.is_finite() && self.apply_numeric_value(field, parsed) {
                    if let Some(ev) = self.emit_preview_event() {
                        events.push(ev);
                    }
                }
            }
            self.active_input = None;
            self.numeric_buf.clear();
        }
        events
    }

    fn reset_confirm_delete(&mut self) {
        match &mut self.mode {
            EditorMode::Pose(st) => st.confirm_delete = false,
            EditorMode::Animation(st) => st.confirm_delete = false,
            EditorMode::Closed => {}
        }
    }

    pub fn on_pointer_move(
        &mut self,
        vx: f32,
        vy: f32,
        vp_rect: [f32; 4],
        metrics: Option<&StageCharacterMetrics>,
    ) -> (bool, Vec<StageConfigEditorEvent>) {
        self.pointer = [vx, vy];
        if !self.is_open() {
            return (false, Vec::new());
        }

        let mut events = Vec::new();

        if let Some(drag) = self.active_drag.clone() {
            match drag {
                ActiveDrag::Slider {
                    field,
                    track_rect,
                    min,
                    max,
                } => {
                    let t = ((vx - track_rect[0]) / track_rect[2].max(1.0)).clamp(0.0, 1.0) as f64;
                    let raw = min + t * (max - min);
                    let snapped = match field {
                        NumericField::PoseXCenter | NumericField::PoseYCenter
                            if (raw - 0.5).abs() <= STAGE_SNAP_TOLERANCE =>
                        {
                            0.5
                        }
                        NumericField::AnimProp(_) if raw.abs() <= STAGE_SNAP_TOLERANCE => 0.0,
                        _ => (raw * 100.0).round() / 100.0,
                    };
                    if self.apply_numeric_value(field, snapped) {
                        if let Some(ev) = self.emit_preview_event() {
                            events.push(ev);
                        }
                    }
                }
                ActiveDrag::StageMove {
                    start_pointer,
                    start_x,
                    start_y,
                } => {
                    let dx = ((vx - start_pointer[0]) / vp_rect[2].max(1.0)) as f64;
                    let dy = ((vy - start_pointer[1]) / vp_rect[3].max(1.0)) as f64;
                    match &mut self.mode {
                        EditorMode::Pose(st) => {
                            let mut nx = (start_x + dx).clamp(-0.25, 1.25);
                            let mut ny = (start_y + dy).clamp(-0.25, 1.50);
                            self.snapped_x = (nx - 0.5).abs() <= STAGE_SNAP_TOLERANCE;
                            if self.snapped_x {
                                nx = 0.5;
                            }
                            self.snapped_y = (ny - 0.5).abs() <= STAGE_SNAP_TOLERANCE;
                            if self.snapped_y {
                                ny = 0.5;
                            }
                            st.draft.xcenter = round3(nx);
                            st.draft.ycenter = round3(ny);
                            events.push(StageConfigEditorEvent::PreviewPose {
                                decl: st.draft.clone(),
                            });
                        }
                        EditorMode::Animation(st) => {
                            if !st.is_selected_hold() {
                                let mut nx = (start_x + dx).clamp(-1.0, 1.0);
                                let mut ny = (start_y + dy).clamp(-1.0, 1.0);
                                self.snapped_x = nx.abs() <= STAGE_SNAP_TOLERANCE;
                                if self.snapped_x {
                                    nx = 0.0;
                                }
                                self.snapped_y = ny.abs() <= STAGE_SNAP_TOLERANCE;
                                if self.snapped_y {
                                    ny = 0.0;
                                }
                                st.is_playing = false;
                                st.set_selected_prop("xcenter", nx);
                                st.set_selected_prop("ycenter", ny);
                                events.push(StageConfigEditorEvent::PreviewAnimationFrame {
                                    decl: st.draft.clone(),
                                    frame_index: st.selected_frame,
                                    base_pose_id: st.base_pose_id.clone(),
                                });
                            }
                        }
                        EditorMode::Closed => {}
                    }
                }
                ActiveDrag::StageScale {
                    anchor_screen,
                    start_dist,
                    start_scale,
                    base_scale,
                    is_pose,
                } => {
                    let cur_dist =
                        ((vx - anchor_screen[0]).hypot(vy - anchor_screen[1])).max(4.0);
                    let ratio = (cur_dist / start_dist.max(8.0)) as f64;
                    if is_pose {
                        if let EditorMode::Pose(st) = &mut self.mode {
                            let next = (start_scale * ratio).clamp(0.1, 3.0);
                            st.draft.scale = (next * 100.0).round() / 100.0;
                            events.push(StageConfigEditorEvent::PreviewPose {
                                decl: st.draft.clone(),
                            });
                        }
                    } else if let EditorMode::Animation(st) = &mut self.mode {
                        if !st.is_selected_hold() {
                            let target_eff = (start_scale * ratio).clamp(0.05, 4.0);
                            let delta = (target_eff - base_scale).clamp(-1.5, 1.5);
                            let rounded = (delta * 100.0).round() / 100.0;
                            st.is_playing = false;
                            st.set_selected_prop("scale", rounded);
                            events.push(StageConfigEditorEvent::PreviewAnimationFrame {
                                decl: st.draft.clone(),
                                frame_index: st.selected_frame,
                                base_pose_id: st.base_pose_id.clone(),
                            });
                        }
                    }
                }
            }
            return (true, events);
        }

        // 非拖拽态：更新舞台 Gizmo 悬停高亮
        self.hovered_stage_corner = None;
        self.hovered_stage_bbox = false;
        let in_vp = point_in_rect(vx, vy, vp_rect);
        if in_vp {
            if let Some(geom) = Self::compute_stage_gizmo_geom(vp_rect, metrics) {
                self.hovered_stage_corner = Self::hit_test_stage_corner(vx, vy, &geom);
                if self.hovered_stage_corner.is_none() {
                    self.hovered_stage_bbox = point_in_rect(vx, vy, geom.bbox_screen);
                }
            }
        }
        let in_panel = point_in_rect(vx, vy, self.last_panel_rect)
            || (self.is_dropdown_open() && point_in_rect(vx, vy, self.dropdown_rect));
        (in_vp || in_panel, events)
    }

    pub fn on_pointer_down(
        &mut self,
        vx: f32,
        vy: f32,
        vp_rect: [f32; 4],
        metrics: Option<&StageCharacterMetrics>,
    ) -> (bool, Vec<StageConfigEditorEvent>) {
        self.pointer = [vx, vy];
        if !self.is_open() {
            return (false, Vec::new());
        }

        let mut events = self.commit_active_numeric_input();

        // 1. 优先命中下拉菜单（若已展开）
        if self.is_dropdown_open() {
            let dd_hit = self
                .hits
                .iter()
                .rev()
                .find(|h| h.is_dropdown && point_in_rect(vx, vy, h.rect))
                .map(|h| h.action.clone());
            if let Some(action) = dd_hit {
                self.handle_hit_action(action, vx, &mut events);
                return (true, events);
            }
            if let EditorMode::Animation(st) = &mut self.mode {
                st.base_pose_dropdown_open = false;
            }
            if point_in_rect(vx, vy, self.dropdown_rect) {
                return (true, events);
            }
        }

        // 2. 命中浮窗内控件
        let hit = self
            .hits
            .iter()
            .rev()
            .find(|h| !h.is_dropdown && point_in_rect(vx, vy, h.rect))
            .map(|h| h.action.clone());

        if let Some(action) = hit {
            if !matches!(action, HitAction::Delete) {
                self.reset_confirm_delete();
            }
            if !matches!(action, HitAction::FocusId | HitAction::FocusNumeric(_)) {
                self.active_input = None;
            }
            self.handle_hit_action(action, vx, &mut events);
            return (true, events);
        }

        if point_in_rect(vx, vy, self.last_panel_rect) {
            self.active_input = None;
            self.reset_confirm_delete();
            return (true, events);
        }

        // 3. 命中 16:9 舞台区域 -> 进入四角缩放或位置平移拖拽（绝不穿透推进游戏对白）
        if point_in_rect(vx, vy, vp_rect) {
            self.active_input = None;
            self.reset_confirm_delete();

            if let Some(geom) = Self::compute_stage_gizmo_geom(vp_rect, metrics) {
                if Self::hit_test_stage_corner(vx, vy, &geom).is_some() {
                    let start_dist = ((vx - geom.anchor_screen[0])
                        .hypot(vy - geom.anchor_screen[1]))
                    .max(12.0);
                    let m_cur_scale = metrics.map(|m| m.current_scale as f64).unwrap_or(1.0);
                    let m_base_scale = metrics
                        .map(|m| m.base_scale.max(0.1) as f64)
                        .unwrap_or(1.0);
                    match &self.mode {
                        EditorMode::Pose(st) => {
                            let start_scale = if st.draft.scale > 0.0001 {
                                st.draft.scale
                            } else {
                                m_cur_scale.max(0.1)
                            };
                            self.active_drag = Some(ActiveDrag::StageScale {
                                anchor_screen: geom.anchor_screen,
                                start_dist,
                                start_scale,
                                base_scale: start_scale,
                                is_pose: true,
                            });
                            return (true, events);
                        }
                        EditorMode::Animation(st) => {
                            if !st.is_selected_hold() {
                                let cur_delta = st.get_selected_prop("scale").unwrap_or(0.0);
                                let start_eff = (m_base_scale + cur_delta).max(0.1);
                                self.active_drag = Some(ActiveDrag::StageScale {
                                    anchor_screen: geom.anchor_screen,
                                    start_dist,
                                    start_scale: start_eff,
                                    base_scale: m_base_scale,
                                    is_pose: false,
                                });
                            }
                            return (true, events);
                        }
                        EditorMode::Closed => {}
                    }
                }
            }

            // 舞台平移拖拽
            match &self.mode {
                EditorMode::Pose(st) => {
                    self.active_drag = Some(ActiveDrag::StageMove {
                        start_pointer: [vx, vy],
                        start_x: st.draft.xcenter,
                        start_y: st.draft.ycenter,
                    });
                }
                EditorMode::Animation(st) => {
                    if !st.is_selected_hold() {
                        let start_x = st.get_selected_prop("xcenter").unwrap_or(0.0);
                        let start_y = st.get_selected_prop("ycenter").unwrap_or(0.0);
                        self.active_drag = Some(ActiveDrag::StageMove {
                            start_pointer: [vx, vy],
                            start_x,
                            start_y,
                        });
                    }
                }
                EditorMode::Closed => {}
            }
            return (true, events);
        }

        (false, events)
    }

    pub fn on_pointer_up(&mut self) -> (bool, Vec<StageConfigEditorEvent>) {
        if self.active_drag.take().is_some() {
            self.snapped_x = false;
            self.snapped_y = false;
            return (true, Vec::new());
        }
        (false, Vec::new())
    }

    pub fn on_scroll(
        &mut self,
        vx: f32,
        vy: f32,
        delta_y: f32,
        vp_rect: [f32; 4],
        metrics: Option<&StageCharacterMetrics>,
    ) -> (bool, Vec<StageConfigEditorEvent>) {
        if !self.is_open() {
            return (false, Vec::new());
        }
        let mut events = Vec::new();

        // 1. 基准站位下拉滚动
        if self.is_dropdown_open() && point_in_rect(vx, vy, self.dropdown_rect) {
            if let EditorMode::Animation(st) = &mut self.mode {
                st.base_pose_dropdown_scroll = (st.base_pose_dropdown_scroll - delta_y * 22.0)
                    .clamp(0.0, self.dropdown_max_scroll);
            }
            return (true, events);
        }

        // 2. 关键帧列表滚动
        if self.is_anim_mode() && point_in_rect(vx, vy, self.kf_list_rect) {
            if let EditorMode::Animation(st) = &mut self.mode {
                st.kf_scroll = (st.kf_scroll - delta_y * 24.0).clamp(0.0, self.kf_max_scroll);
            }
            return (true, events);
        }

        // 3. 16:9 舞台内滚轮平滑缩放（默认 ±0.05，按住 Shift ±0.01）
        if point_in_rect(vx, vy, vp_rect) {
            let step = if self.shift_held { 0.01 } else { 0.05 };
            let dir = if delta_y > 0.0 {
                1.0
            } else if delta_y < 0.0 {
                -1.0
            } else {
                0.0
            };
            if dir != 0.0 {
                match &mut self.mode {
                    EditorMode::Pose(st) => {
                        let cur = if st.draft.scale > 0.0001 {
                            st.draft.scale
                        } else {
                            metrics.map(|m| m.current_scale as f64).unwrap_or(1.0)
                        };
                        let next = (cur + dir * step).clamp(0.05, 3.0);
                        st.draft.scale = round3(next);
                        events.push(StageConfigEditorEvent::PreviewPose {
                            decl: st.draft.clone(),
                        });
                    }
                    EditorMode::Animation(st) => {
                        if !st.is_selected_hold() {
                            let cur = st.get_selected_prop("scale").unwrap_or(0.0);
                            let next = (cur + dir * step).clamp(-1.5, 1.5);
                            st.is_playing = false;
                            st.set_selected_prop("scale", next);
                            events.push(StageConfigEditorEvent::PreviewAnimationFrame {
                                decl: st.draft.clone(),
                                frame_index: st.selected_frame,
                                base_pose_id: st.base_pose_id.clone(),
                            });
                        }
                    }
                    EditorMode::Closed => {}
                }
            }
            return (true, events);
        }

        // 浮窗其余区域吞掉滚轮，防止滚动穿透到下方代码编辑器
        if point_in_rect(vx, vy, self.last_panel_rect) {
            return (true, events);
        }

        (false, events)
    }

    pub fn on_key(
        &mut self,
        key: AppKey,
        modifiers: AppModifiers,
    ) -> (bool, Vec<StageConfigEditorEvent>) {
        if !self.is_open() {
            return (false, Vec::new());
        }
        let cmd = modifiers.super_key || modifiers.ctrl;

        // Cmd/Ctrl + S 直接保存当前浮窗草稿
        if cmd && matches!(&key, AppKey::Char(c) if c.eq_ignore_ascii_case("s")) {
            let mut events = self.commit_active_numeric_input();
            self.trigger_save(false, &mut events);
            return (true, events);
        }

        if let Some(active) = self.active_input.clone() {
            match key {
                AppKey::Escape => {
                    self.active_input = None;
                    self.numeric_buf.clear();
                    return (true, Vec::new());
                }
                AppKey::Enter => {
                    let events = match active {
                        ActiveInput::Id => {
                            self.active_input = None;
                            Vec::new()
                        }
                        ActiveInput::Numeric(_) => self.commit_active_numeric_input(),
                    };
                    return (true, events);
                }
                AppKey::Backspace => {
                    match active {
                        ActiveInput::Id => match &mut self.mode {
                            EditorMode::Pose(st) => {
                                st.draft.id.pop();
                            }
                            EditorMode::Animation(st) => {
                                st.draft.name.pop();
                            }
                            EditorMode::Closed => {}
                        },
                        ActiveInput::Numeric(_) => {
                            self.numeric_buf.pop();
                        }
                    }
                    return (true, Vec::new());
                }
                _ => {
                    return (true, Vec::new());
                }
            }
        }

        match key {
            AppKey::Escape => {
                if self.is_dropdown_open() {
                    if let EditorMode::Animation(st) = &mut self.mode {
                        st.base_pose_dropdown_open = false;
                    }
                    return (true, Vec::new());
                }
                let events = self.close();
                (true, events)
            }
            AppKey::Space if self.is_anim_mode() => {
                let mut events = Vec::new();
                self.handle_hit_action(HitAction::AnimTogglePlay, 0.0, &mut events);
                (true, events)
            }
            _ => (false, Vec::new()),
        }
    }

    pub fn on_text_commit(&mut self, text: &str) -> (bool, Vec<StageConfigEditorEvent>) {
        if !self.is_open() {
            return (false, Vec::new());
        }
        let Some(active) = self.active_input.clone() else {
            return (false, Vec::new());
        };
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return (true, Vec::new());
        }
        match active {
            ActiveInput::Id => match &mut self.mode {
                EditorMode::Pose(st) => {
                    st.draft.id.push_str(&clean);
                }
                EditorMode::Animation(st) => {
                    st.draft.name.push_str(&clean);
                }
                EditorMode::Closed => {}
            },
            ActiveInput::Numeric(_) => {
                for ch in clean.chars() {
                    if ch.is_ascii_digit() || ch == '.' || ch == '-' || ch == '+' {
                        self.numeric_buf.push(ch);
                    }
                }
            }
        }
        (true, Vec::new())
    }

    pub fn on_paste(&mut self, clip: &str) -> (bool, Vec<StageConfigEditorEvent>) {
        self.on_text_commit(clip)
    }

    fn is_dropdown_open(&self) -> bool {
        matches!(
            &self.mode,
            EditorMode::Animation(st) if st.base_pose_dropdown_open
        )
    }

    fn trigger_save(&mut self, insert: bool, events: &mut Vec<StageConfigEditorEvent>) {
        match &self.mode {
            EditorMode::Pose(st) => {
                if st.validate().is_ok() {
                    let mut decl = st.draft.clone();
                    decl.id = decl.id.trim().to_string();
                    events.push(StageConfigEditorEvent::SavePose {
                        original_id: st.original_id.clone(),
                        decl,
                        insert_into_script: insert,
                    });
                }
            }
            EditorMode::Animation(st) => {
                if st.validate().is_ok() {
                    let mut decl = st.draft.clone();
                    decl.name = decl.name.trim().to_string();
                    events.push(StageConfigEditorEvent::SaveAnimation {
                        original_name: st.original_name.clone(),
                        decl,
                        insert_into_script: insert,
                    });
                }
            }
            EditorMode::Closed => {}
        }
    }

    fn handle_hit_action(
        &mut self,
        action: HitAction,
        click_x: f32,
        events: &mut Vec<StageConfigEditorEvent>,
    ) {
        match action {
            HitAction::Close | HitAction::Cancel => {
                events.extend(self.close());
            }
            HitAction::FocusId => {
                self.active_input = Some(ActiveInput::Id);
            }
            HitAction::FocusNumeric(field) => {
                if let Some(v) = self.current_numeric_value(field) {
                    self.numeric_buf = format_sks_float(v);
                    self.active_input = Some(ActiveInput::Numeric(field));
                }
            }
            HitAction::PoseAnchor(anchor) => {
                if let EditorMode::Pose(st) = &mut self.mode {
                    st.draft.anchor = anchor;
                    events.push(StageConfigEditorEvent::PreviewPose {
                        decl: st.draft.clone(),
                    });
                }
            }
            HitAction::PoseToggleAuto => {
                if let EditorMode::Pose(st) = &mut self.mode {
                    if st.draft.anchor.eq_ignore_ascii_case("auto") {
                        st.draft.anchor = "bottomCenter".to_string();
                    } else {
                        st.draft.anchor = "auto".to_string();
                    }
                    events.push(StageConfigEditorEvent::PreviewPose {
                        decl: st.draft.clone(),
                    });
                }
            }
            HitAction::PoseReset => {
                if let EditorMode::Pose(st) = &mut self.mode {
                    st.draft = st.initial_draft.clone();
                    events.push(StageConfigEditorEvent::PreviewPose {
                        decl: st.draft.clone(),
                    });
                }
            }
            HitAction::PoseQuickValue { field, value } => {
                if self.apply_numeric_value(field, value) {
                    if let Some(ev) = self.emit_preview_event() {
                        events.push(ev);
                    }
                }
            }
            HitAction::Slider {
                field,
                track_rect,
                min,
                max,
            } => {
                let t = ((click_x - track_rect[0]) / track_rect[2].max(1.0)).clamp(0.0, 1.0) as f64;
                let val = ((min + t * (max - min)) * 100.0).round() / 100.0;
                if self.apply_numeric_value(field, val) {
                    if let Some(ev) = self.emit_preview_event() {
                        events.push(ev);
                    }
                }
                self.active_drag = Some(ActiveDrag::Slider {
                    field,
                    track_rect,
                    min,
                    max,
                });
            }
            HitAction::Step {
                field,
                delta,
                min,
                max,
            } => {
                if let Some(cur) = self.current_numeric_value(field) {
                    let next = (cur + delta).clamp(min, max);
                    if self.apply_numeric_value(field, next) {
                        if let Some(ev) = self.emit_preview_event() {
                            events.push(ev);
                        }
                    }
                }
            }
            HitAction::AnimToggleBasePoseDropdown => {
                if let EditorMode::Animation(st) = &mut self.mode {
                    st.base_pose_dropdown_open = !st.base_pose_dropdown_open;
                    st.base_pose_dropdown_scroll = 0.0;
                }
            }
            HitAction::AnimSelectBasePose(pose_id) => {
                if let EditorMode::Animation(st) = &mut self.mode {
                    st.base_pose_id = pose_id;
                    st.base_pose_dropdown_open = false;
                    if st.is_playing {
                        events.push(StageConfigEditorEvent::PlayAnimation {
                            decl: st.draft.clone(),
                            repeat_count: if st.loop_playback { Some(-1) } else { Some(1) },
                            base_pose_id: st.base_pose_id.clone(),
                        });
                    } else {
                        events.push(StageConfigEditorEvent::PreviewAnimationFrame {
                            decl: st.draft.clone(),
                            frame_index: st.selected_frame,
                            base_pose_id: st.base_pose_id.clone(),
                        });
                    }
                }
            }
            HitAction::AnimTogglePlay => {
                if let EditorMode::Animation(st) = &mut self.mode {
                    st.is_playing = !st.is_playing;
                    if st.is_playing {
                        events.push(StageConfigEditorEvent::PlayAnimation {
                            decl: st.draft.clone(),
                            repeat_count: if st.loop_playback { Some(-1) } else { Some(1) },
                            base_pose_id: st.base_pose_id.clone(),
                        });
                    } else {
                        events.push(StageConfigEditorEvent::StopAnimation {
                            decl: st.draft.clone(),
                            frame_index: st.selected_frame,
                            base_pose_id: st.base_pose_id.clone(),
                        });
                    }
                }
            }
            HitAction::AnimToggleLoop => {
                if let EditorMode::Animation(st) = &mut self.mode {
                    st.loop_playback = !st.loop_playback;
                    if st.is_playing {
                        events.push(StageConfigEditorEvent::PlayAnimation {
                            decl: st.draft.clone(),
                            repeat_count: if st.loop_playback { Some(-1) } else { Some(1) },
                            base_pose_id: st.base_pose_id.clone(),
                        });
                    }
                }
            }
            HitAction::AnimSelectFrame(frame_idx) => {
                if let EditorMode::Animation(st) = &mut self.mode {
                    st.selected_frame = frame_idx;
                    st.is_playing = false;
                    events.push(StageConfigEditorEvent::PreviewAnimationFrame {
                        decl: st.draft.clone(),
                        frame_index: st.selected_frame,
                        base_pose_id: st.base_pose_id.clone(),
                    });
                }
            }
            HitAction::AnimMoveFrameUp(idx) => {
                if let EditorMode::Animation(st) = &mut self.mode {
                    if idx > 0 && idx < st.draft.keyframes.len() {
                        st.draft.keyframes.swap(idx - 1, idx);
                        if st.selected_frame == Some(idx) {
                            st.selected_frame = Some(idx - 1);
                        } else if st.selected_frame == Some(idx - 1) {
                            st.selected_frame = Some(idx);
                        }
                        st.is_playing = false;
                        events.push(StageConfigEditorEvent::PreviewAnimationFrame {
                            decl: st.draft.clone(),
                            frame_index: st.selected_frame,
                            base_pose_id: st.base_pose_id.clone(),
                        });
                    }
                }
            }
            HitAction::AnimMoveFrameDown(idx) => {
                if let EditorMode::Animation(st) = &mut self.mode {
                    if idx + 1 < st.draft.keyframes.len() {
                        st.draft.keyframes.swap(idx, idx + 1);
                        if st.selected_frame == Some(idx) {
                            st.selected_frame = Some(idx + 1);
                        } else if st.selected_frame == Some(idx + 1) {
                            st.selected_frame = Some(idx);
                        }
                        st.is_playing = false;
                        events.push(StageConfigEditorEvent::PreviewAnimationFrame {
                            decl: st.draft.clone(),
                            frame_index: st.selected_frame,
                            base_pose_id: st.base_pose_id.clone(),
                        });
                    }
                }
            }
            HitAction::AnimDeleteFrame(idx) => {
                if let EditorMode::Animation(st) = &mut self.mode {
                    if idx < st.draft.keyframes.len() {
                        st.draft.keyframes.remove(idx);
                        st.selected_frame = match st.selected_frame {
                            None => None,
                            Some(sel) if st.draft.keyframes.is_empty() => None,
                            Some(sel) if sel == idx => Some(idx.min(st.draft.keyframes.len() - 1)),
                            Some(sel) if sel > idx => Some(sel - 1),
                            Some(sel) => Some(sel),
                        };
                        st.is_playing = false;
                        events.push(StageConfigEditorEvent::PreviewAnimationFrame {
                            decl: st.draft.clone(),
                            frame_index: st.selected_frame,
                            base_pose_id: st.base_pose_id.clone(),
                        });
                    }
                }
            }
            HitAction::AnimAddKeyframe => {
                if let EditorMode::Animation(st) = &mut self.mode {
                    let insert_at = match st.selected_frame {
                        Some(idx) if idx < st.draft.keyframes.len() => idx + 1,
                        _ => st.draft.keyframes.len(),
                    };
                    st.draft.keyframes.insert(
                        insert_at,
                        SksAnimKeyframe {
                            kind: "ease".to_string(),
                            duration: 0.3,
                            properties: Vec::new(),
                        },
                    );
                    st.selected_frame = Some(insert_at);
                    st.is_playing = false;
                    events.push(StageConfigEditorEvent::PreviewAnimationFrame {
                        decl: st.draft.clone(),
                        frame_index: st.selected_frame,
                        base_pose_id: st.base_pose_id.clone(),
                    });
                }
            }
            HitAction::AnimAddHold => {
                if let EditorMode::Animation(st) = &mut self.mode {
                    let insert_at = match st.selected_frame {
                        Some(idx) if idx < st.draft.keyframes.len() => idx + 1,
                        _ => st.draft.keyframes.len(),
                    };
                    st.draft.keyframes.insert(
                        insert_at,
                        SksAnimKeyframe {
                            kind: "hold".to_string(),
                            duration: 0.2,
                            properties: Vec::new(),
                        },
                    );
                    st.selected_frame = Some(insert_at);
                    st.is_playing = false;
                    events.push(StageConfigEditorEvent::PreviewAnimationFrame {
                        decl: st.draft.clone(),
                        frame_index: st.selected_frame,
                        base_pose_id: st.base_pose_id.clone(),
                    });
                }
            }
            HitAction::AnimSetWarper(warper) => {
                if let EditorMode::Animation(st) = &mut self.mode {
                    if let Some(idx) = st.selected_frame {
                        if let Some(kf) = st.draft.keyframes.get_mut(idx) {
                            kf.kind = warper;
                            st.is_playing = false;
                            events.push(StageConfigEditorEvent::PreviewAnimationFrame {
                                decl: st.draft.clone(),
                                frame_index: st.selected_frame,
                                base_pose_id: st.base_pose_id.clone(),
                            });
                        }
                    }
                }
            }
            HitAction::AnimClearProp(prop_idx) => {
                if let (EditorMode::Animation(st), Some(spec)) =
                    (&mut self.mode, ANIM_PROP_SPECS.get(prop_idx))
                {
                    if st.remove_selected_prop(spec.key) {
                        st.is_playing = false;
                        events.push(StageConfigEditorEvent::PreviewAnimationFrame {
                            decl: st.draft.clone(),
                            frame_index: st.selected_frame,
                            base_pose_id: st.base_pose_id.clone(),
                        });
                    }
                }
            }
            HitAction::Delete => match &mut self.mode {
                EditorMode::Pose(st) => {
                    if let Some(orig) = st.original_id.clone() {
                        if st.confirm_delete {
                            events.push(StageConfigEditorEvent::DeletePose { id: orig });
                        } else {
                            st.confirm_delete = true;
                        }
                    }
                }
                EditorMode::Animation(st) => {
                    if let Some(orig) = st.original_name.clone() {
                        if st.confirm_delete {
                            events.push(StageConfigEditorEvent::DeleteAnimation { name: orig });
                        } else {
                            st.confirm_delete = true;
                        }
                    }
                }
                EditorMode::Closed => {}
            },
            HitAction::Save { insert } => {
                self.trigger_save(insert, events);
            }
        }
    }

    /// 在 16:9 实时舞台 `vp_rect` 上绘制极淡参考线、包围盒、锚点准星、四角缩放手柄与顶部状态胶囊。
    pub fn render_stage_gizmo(
        &mut self,
        vp_rect: [f32; 4],
        metrics: Option<&StageCharacterMetrics>,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> Vec<UiDrawCommand> {
        if !self.is_open() {
            return Vec::new();
        }
        let pal = palette(self.theme);
        let mut cmds = Vec::new();

        cmds.push(UiDrawCommand::PushClip(vp_rect));

        // 1. 极淡 3×3 三分线与中心十字参考线
        let [vx, vy, vw, vh] = vp_rect;
        for frac in [1.0 / 3.0, 2.0 / 3.0] {
            let gx = vx + vw * frac;
            let gy = vy + vh * frac;
            push_quad(&mut cmds, [gx, vy, 1.0, vh], pal.gizmo_guide, [0.0; 4], 0.0, 0.0);
            push_quad(&mut cmds, [vx, gy, vw, 1.0], pal.gizmo_guide, [0.0; 4], 0.0, 0.0);
        }
        let cx = vx + vw * 0.5;
        let cy = vy + vh * 0.5;
        let cx_color = if self.snapped_x {
            pal.gizmo_guide_snap
        } else {
            [pal.gizmo_guide[0], pal.gizmo_guide[1], pal.gizmo_guide[2], pal.gizmo_guide[3] * 1.4]
        };
        let cy_color = if self.snapped_y {
            pal.gizmo_guide_snap
        } else {
            [pal.gizmo_guide[0], pal.gizmo_guide[1], pal.gizmo_guide[2], pal.gizmo_guide[3] * 1.4]
        };
        push_quad(&mut cmds, [cx, vy, 1.0, vh], cx_color, [0.0; 4], 0.0, 0.0);
        push_quad(&mut cmds, [vx, cy, vw, 1.0], cy_color, [0.0; 4], 0.0, 0.0);

        // 2. 舞台强调色细边框
        push_quad(
            &mut cmds,
            vp_rect,
            [0.0; 4],
            pal.gizmo_accent,
            1.5,
            0.0,
        );

        // 3. 立绘包围盒、锚点准星与四角 10×10 缩放手柄
        let is_anim_hold = matches!(&self.mode, EditorMode::Animation(st) if st.is_selected_hold());
        if let Some(geom) = Self::compute_stage_gizmo_geom(vp_rect, metrics) {
            let box_fill = if self.hovered_stage_bbox
                || matches!(self.active_drag, Some(ActiveDrag::StageMove { .. }))
            {
                [pal.gizmo_accent[0], pal.gizmo_accent[1], pal.gizmo_accent[2], 0.08]
            } else {
                [0.0; 4]
            };
            push_quad(
                &mut cmds,
                geom.bbox_screen,
                box_fill,
                pal.gizmo_accent,
                1.5,
                0.0,
            );

            // 锚点十字准星
            let [ax, ay] = geom.anchor_screen;
            push_quad(
                &mut cmds,
                [ax - 9.0, ay - 0.75, 18.0, 1.5],
                pal.gizmo_accent,
                [0.0; 4],
                0.0,
                0.0,
            );
            push_quad(
                &mut cmds,
                [ax - 0.75, ay - 9.0, 1.5, 18.0],
                pal.gizmo_accent,
                [0.0; 4],
                0.0,
                0.0,
            );
            push_quad(
                &mut cmds,
                [ax - 3.0, ay - 3.0, 6.0, 6.0],
                pal.gizmo_handle_fill,
                pal.gizmo_accent,
                1.5,
                3.0,
            );

            // 四角缩放手柄（hold 帧不显示缩放手柄，避免误导）
            if !is_anim_hold {
                let half = CORNER_HANDLE_VISUAL_SIZE * 0.5;
                for (idx, [hx, hy]) in geom.corners.iter().enumerate() {
                    let active = self.hovered_stage_corner == Some(idx)
                        || matches!(self.active_drag, Some(ActiveDrag::StageScale { .. }));
                    let fill = if active {
                        pal.gizmo_accent
                    } else {
                        pal.gizmo_handle_fill
                    };
                    push_quad(
                        &mut cmds,
                        [
                            hx - half,
                            hy - half,
                            CORNER_HANDLE_VISUAL_SIZE,
                            CORNER_HANDLE_VISUAL_SIZE,
                        ],
                        fill,
                        pal.gizmo_accent,
                        1.5,
                        1.0,
                    );
                }
            }
        }

        // 4. 顶部左上角紧凑状态胶囊
        let pill_text = self.stage_status_capsule_text();
        let pill_w = (pill_text.chars().count() as f32 * 7.2 + 22.0).clamp(110.0, vw - 16.0);
        let pill_rect = [vx + 8.0, vy + 8.0, pill_w, 22.0];
        push_quad(
            &mut cmds,
            pill_rect,
            pal.gizmo_pill_bg,
            pal.gizmo_accent,
            1.0,
            pal.corner_radius,
        );
        draw_text(
            &mut cmds,
            text,
            &pill_text,
            [pill_rect[0] + 8.0, pill_rect[1], pill_rect[2] - 16.0, pill_rect[3]],
            FONT_UI,
            11.0,
            500,
            "left",
            pal.gizmo_pill_text,
            true,
            pixel_scale,
        );

        cmds.push(UiDrawCommand::PopClip);
        cmds
    }

    fn stage_status_capsule_text(&self) -> String {
        match &self.mode {
            EditorMode::Closed => String::new(),
            EditorMode::Pose(st) => {
                let scale_str = if st.draft.scale <= 0.0001 {
                    "自适应".to_string()
                } else {
                    format!("{:.2}", st.draft.scale)
                };
                format!(
                    "站位预览 · scale {} · ({:.2}, {:.2})",
                    scale_str, st.draft.xcenter, st.draft.ycenter
                )
            }
            EditorMode::Animation(st) => {
                if st.is_playing {
                    return format!("动画播放 · {}", st.draft.name.trim());
                }
                match st.selected_frame {
                    None => {
                        let summary = compact_props_summary(&st.draft.preset_properties);
                        format!("初始态 · {summary}")
                    }
                    Some(idx) => {
                        if let Some(kf) = st.draft.keyframes.get(idx) {
                            if kf.kind.eq_ignore_ascii_case("hold") {
                                format!("动画帧 #{} · hold {:.2}s", idx + 1, kf.duration)
                            } else {
                                let summary = compact_props_summary(&kf.properties);
                                format!("动画帧 #{} · {summary}", idx + 1)
                            }
                        } else {
                            "动画预览".to_string()
                        }
                    }
                }
            }
        }
    }

    /// 绘制右侧非遮挡配置编辑浮窗并刷新交互命中表。
    pub fn render_panel(
        &mut self,
        panel_rect: [f32; 4],
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> Vec<UiDrawCommand> {
        self.last_panel_rect = panel_rect;
        self.hits.clear();
        self.kf_list_rect = [0.0; 4];
        self.kf_max_scroll = 0.0;
        self.dropdown_rect = [0.0; 4];
        self.dropdown_max_scroll = 0.0;

        if !self.is_open() {
            return Vec::new();
        }

        let pal = palette(self.theme);
        let mut cmds = Vec::new();

        // 浮窗本体与外框
        push_quad(
            &mut cmds,
            panel_rect,
            pal.bg,
            pal.border_strong,
            1.0,
            pal.corner_radius,
        );

        let mode_clone = self.mode.clone();
        match mode_clone {
            EditorMode::Closed => {}
            EditorMode::Pose(st) => {
                self.render_pose_panel(panel_rect, &st, &pal, &mut cmds, text, pixel_scale);
            }
            EditorMode::Animation(st) => {
                self.render_animation_panel(panel_rect, &st, &pal, &mut cmds, text, pixel_scale);
            }
        }

        cmds
    }

    fn render_header(
        &mut self,
        panel_rect: [f32; 4],
        title: &str,
        pal: &EditorPalette,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let [px, py, pw, _] = panel_rect;
        let h = 36.0;
        push_quad(cmds, [px, py, pw, h], pal.header_bg, [0.0; 4], 0.0, 0.0);
        push_quad(cmds, [px, py + h - 1.0, pw, 1.0], pal.border, [0.0; 4], 0.0, 0.0);
        draw_text(
            cmds,
            text,
            title,
            [px + 14.0, py, pw - 56.0, h],
            FONT_UI,
            13.5,
            600,
            "left",
            pal.text_bright,
            true,
            pixel_scale,
        );

        let close_r = [px + pw - 34.0, py + 6.0, 24.0, 24.0];
        let close_hov = point_in_rect(self.pointer[0], self.pointer[1], close_r);
        push_quad(
            cmds,
            close_r,
            if close_hov { pal.btn_hov } else { [0.0; 4] },
            if close_hov { pal.border } else { [0.0; 4] },
            if close_hov { 1.0 } else { 0.0 },
            pal.corner_radius,
        );
        draw_text(
            cmds,
            text,
            "×",
            close_r,
            FONT_UI,
            15.0,
            500,
            "center",
            pal.text,
            true,
            pixel_scale,
        );
        self.push_hit(close_r, HitAction::Close, false);
        py + h
    }

    fn render_id_row(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        value: &str,
        validation: &Result<(), String>,
        pal: &EditorPalette,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        // 顶部单行：左侧 ID 标签 + 右侧仅在非法/重名时出现的红色报错
        draw_text(
            cmds,
            text,
            "ID",
            [x, y, 40.0, 16.0],
            FONT_UI,
            11.0,
            600,
            "left",
            pal.muted,
            true,
            pixel_scale,
        );
        if let Err(err) = validation {
            draw_text(
                cmds,
                text,
                err,
                [x + 42.0, y, w - 42.0, 16.0],
                FONT_UI,
                10.5,
                500,
                "right",
                pal.danger_text,
                true,
                pixel_scale,
            );
        }

        let input_r = [x, y + 18.0, w, 28.0];
        let focused = matches!(self.active_input, Some(ActiveInput::Id));
        let border = if validation.is_err() {
            pal.danger_border
        } else if focused {
            pal.accent_border
        } else {
            pal.border
        };
        push_quad(
            cmds,
            input_r,
            pal.input_bg,
            border,
            if focused || validation.is_err() { 1.5 } else { 1.0 },
            pal.corner_radius,
        );
        let display = if focused {
            format!("{value}|")
        } else if value.is_empty() {
            "例如 close_up".to_string()
        } else {
            value.to_string()
        };
        let txt_color = if value.is_empty() && !focused {
            pal.muted
        } else {
            pal.text_bright
        };
        cmds.push(UiDrawCommand::PushClip(input_r));
        draw_text(
            cmds,
            text,
            &display,
            [input_r[0] + 8.0, input_r[1], input_r[2] - 16.0, input_r[3]],
            FONT_CODE,
            12.0,
            400,
            "left",
            txt_color,
            true,
            pixel_scale,
        );
        cmds.push(UiDrawCommand::PopClip);
        self.push_hit(input_r, HitAction::FocusId, false);
        y + 48.0
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pose_panel(
        &mut self,
        panel_rect: [f32; 4],
        st: &PoseEditorState,
        pal: &EditorPalette,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        let [px, py, pw, ph] = panel_rect;
        let pad = 14.0;
        let ix = px + pad;
        let iw = pw - pad * 2.0;

        let title = if st.original_id.is_some() {
            "编辑站位"
        } else {
            "新建站位"
        };
        let mut y = self.render_header(panel_rect, title, pal, cmds, text, pixel_scale) + 10.0;

        let validation = st.validate();
        y = self.render_id_row(ix, y, iw, &st.draft.id, &validation, pal, cmds, text, pixel_scale)
            + 12.0;

        // ─── 锚点选择区（3×3 宫格 + auto 切换） ───
        let is_auto = st.draft.anchor.eq_ignore_ascii_case("auto");
        draw_text(
            cmds,
            text,
            "锚点",
            [ix, y, 44.0, 22.0],
            FONT_UI,
            11.5,
            600,
            "left",
            pal.muted,
            true,
            pixel_scale,
        );
        draw_text(
            cmds,
            text,
            st.draft.anchor.trim(),
            [ix + 46.0, y, iw - 128.0, 22.0],
            FONT_CODE,
            11.0,
            500,
            "left",
            pal.code,
            true,
            pixel_scale,
        );
        let auto_r = [ix + iw - 74.0, y, 74.0, 22.0];
        self.render_pill_button(
            auto_r,
            "auto 自动",
            is_auto,
            pal,
            cmds,
            text,
            pixel_scale,
            HitAction::PoseToggleAuto,
        );
        y += 28.0;

        let gap = 6.0;
        let cell_w = (iw - gap * 2.0) / 3.0;
        let cell_h = 26.0;
        for (row_idx, row) in POSE_ANCHOR_GRID.iter().enumerate() {
            let cy = y + row_idx as f32 * (cell_h + gap);
            for (col_idx, (anchor_id, label)) in row.iter().enumerate() {
                let cx = ix + col_idx as f32 * (cell_w + gap);
                let cell_r = [cx, cy, cell_w, cell_h];
                let selected = !is_auto && st.draft.anchor.eq_ignore_ascii_case(anchor_id);
                let hov = point_in_rect(self.pointer[0], self.pointer[1], cell_r);
                let bg = if selected {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    pal.card
                };
                let border = if selected {
                    pal.accent_border
                } else {
                    pal.border
                };
                let fg = if selected {
                    pal.accent_text
                } else if is_auto {
                    pal.muted
                } else {
                    pal.text
                };
                push_quad(
                    cmds,
                    cell_r,
                    bg,
                    border,
                    if selected { 1.5 } else { 1.0 },
                    pal.corner_radius,
                );
                draw_text(
                    cmds,
                    text,
                    label,
                    cell_r,
                    FONT_UI,
                    11.5,
                    if selected { 600 } else { 400 },
                    "center",
                    fg,
                    true,
                    pixel_scale,
                );
                self.push_hit(cell_r, HitAction::PoseAnchor((*anchor_id).to_string()), false);
            }
        }
        y += 3.0 * cell_h + 2.0 * gap + 14.0;

        // ─── 三大核心数值滑块 + 步进器 + 快捷胶囊 ───
        y = self.render_pose_param_block(
            ix,
            y,
            iw,
            "缩放 (scale)",
            NumericField::PoseScale,
            st.draft.scale,
            0.0,
            3.0,
            if self.shift_held { 0.01 } else { 0.05 },
            &[
                ("自适应(0)", 0.0),
                ("1.0", 1.0),
                ("1.3", 1.3),
                ("1.6", 1.6),
                ("1.8", 1.8),
            ],
            pal,
            cmds,
            text,
            pixel_scale,
        ) + 10.0;

        y = self.render_pose_param_block(
            ix,
            y,
            iw,
            "水平 (xcenter)",
            NumericField::PoseXCenter,
            st.draft.xcenter,
            -0.25,
            1.25,
            if self.shift_held { 0.005 } else { 0.02 },
            &[("0.25", 0.25), ("0.50", 0.50), ("0.75", 0.75)],
            pal,
            cmds,
            text,
            pixel_scale,
        ) + 10.0;

        y = self.render_pose_param_block(
            ix,
            y,
            iw,
            "垂直 (ycenter)",
            NumericField::PoseYCenter,
            st.draft.ycenter,
            -0.25,
            1.50,
            if self.shift_held { 0.005 } else { 0.02 },
            &[
                ("0.50", 0.50),
                ("0.70", 0.70),
                ("0.85", 0.85),
                ("1.00", 1.00),
            ],
            pal,
            cmds,
            text,
            pixel_scale,
        ) + 14.0;

        // ─── SKS 实时单行预览 ───
        let footer_h = 46.0;
        let preview_h = 34.0;
        let preview_y = y.min(py + ph - footer_h - preview_h - 10.0);
        let preview_r = [ix, preview_y, iw, preview_h];
        push_quad(cmds, preview_r, pal.code_bg, pal.border, 1.0, pal.corner_radius);
        let preview_line = format_sks_pose_line(&st.draft);
        cmds.push(UiDrawCommand::PushClip(preview_r));
        draw_text(
            cmds,
            text,
            &preview_line,
            [preview_r[0] + 8.0, preview_r[1], preview_r[2] - 16.0, preview_r[3]],
            FONT_CODE,
            11.0,
            400,
            "left",
            pal.code,
            true,
            pixel_scale,
        );
        cmds.push(UiDrawCommand::PopClip);

        // ─── 底部按钮栏 ───
        self.render_footer(
            panel_rect,
            true,
            st.original_id.is_some(),
            st.confirm_delete,
            validation.is_ok(),
            pal,
            cmds,
            text,
            pixel_scale,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pose_param_block(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        label: &str,
        field: NumericField,
        value: f64,
        min: f64,
        max: f64,
        step: f64,
        presets: &[(&str, f64)],
        pal: &EditorPalette,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> f32 {
        let block_h = 74.0;
        let block_r = [x, y, w, block_h];
        push_quad(cmds, block_r, pal.card, pal.border, 1.0, pal.corner_radius);

        let inner_x = x + 10.0;
        let inner_w = w - 20.0;

        // 行 1：标题 + 步进器 [−] [数值] [+]
        let r1_y = y + 6.0;
        draw_text(
            cmds,
            text,
            label,
            [inner_x, r1_y, inner_w - 134.0, 22.0],
            FONT_UI,
            11.5,
            600,
            "left",
            pal.text_bright,
            true,
            pixel_scale,
        );
        self.render_stepper_group(
            inner_x + inner_w - 128.0,
            r1_y,
            128.0,
            22.0,
            field,
            value,
            min,
            max,
            step,
            false,
            pal,
            cmds,
            text,
            pixel_scale,
        );

        // 行 2：水平滑块
        let slider_y = y + 32.0;
        self.render_slider(
            [inner_x, slider_y, inner_w, 14.0],
            field,
            value,
            min,
            max,
            pal,
            cmds,
        );

        // 行 3：快捷数值胶囊
        let pill_y = y + 50.0;
        let mut px = inner_x;
        for (plabel, pval) in presets {
            let pw = (plabel.chars().count() as f32 * 7.6 + 14.0).max(40.0);
            if px + pw > inner_x + inner_w + 1.0 {
                break;
            }
            let active = (value - *pval).abs() < 0.002;
            self.render_pill_button(
                [px, pill_y, pw, 18.0],
                plabel,
                active,
                pal,
                cmds,
                text,
                pixel_scale,
                HitAction::PoseQuickValue {
                    field,
                    value: *pval,
                },
            );
            px += pw + 6.0;
        }

        y + block_h
    }

    #[allow(clippy::too_many_arguments)]
    fn render_animation_panel(
        &mut self,
        panel_rect: [f32; 4],
        st: &AnimationEditorState,
        pal: &EditorPalette,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        let [px, py, pw, ph] = panel_rect;
        let pad = 14.0;
        let ix = px + pad;
        let iw = pw - pad * 2.0;

        let title = if st.original_name.is_some() {
            "编辑动画"
        } else {
            "新建动画"
        };
        let mut y = self.render_header(panel_rect, title, pal, cmds, text, pixel_scale) + 8.0;

        let validation = st.validate();
        y = self.render_id_row(ix, y, iw, &st.draft.name, &validation, pal, cmds, text, pixel_scale)
            + 8.0;

        // ─── 预览与播控栏 ───
        let ctrl_h = 28.0;
        let base_label = match st.base_pose_id.as_deref() {
            Some(pid) => format!("基准: {pid} ▾"),
            None => "基准: 当前站位 ▾".to_string(),
        };
        let base_btn_w = (iw - 196.0).max(120.0);
        let base_btn_r = [ix, y, base_btn_w, ctrl_h];
        self.render_pill_button(
            base_btn_r,
            &base_label,
            st.base_pose_dropdown_open || st.base_pose_id.is_some(),
            pal,
            cmds,
            text,
            pixel_scale,
            HitAction::AnimToggleBasePoseDropdown,
        );

        let play_r = [ix + base_btn_w + 6.0, y, 74.0, ctrl_h];
        let play_label = if st.is_playing { "■ 停止" } else { "▶ 播放" };
        self.render_action_button(
            play_r,
            play_label,
            st.is_playing,
            false,
            true,
            pal,
            cmds,
            text,
            pixel_scale,
            HitAction::AnimTogglePlay,
        );

        let loop_r = [play_r[0] + play_r[2] + 6.0, y, 52.0, ctrl_h];
        self.render_pill_button(
            loop_r,
            "循环",
            st.loop_playback,
            pal,
            cmds,
            text,
            pixel_scale,
            HitAction::AnimToggleLoop,
        );

        let dur_r = [loop_r[0] + loop_r[2] + 6.0, y, (ix + iw - (loop_r[0] + loop_r[2] + 6.0)).max(44.0), ctrl_h];
        push_quad(cmds, dur_r, pal.code_bg, pal.border, 1.0, pal.corner_radius);
        draw_text(
            cmds,
            text,
            &format!("{:.2}s", st.total_duration()),
            dur_r,
            FONT_CODE,
            11.0,
            600,
            "center",
            pal.code,
            true,
            pixel_scale,
        );
        y += ctrl_h + 8.0;

        // ─── 关键帧列表（含初始态 + 可滚动关键帧 + 底部新增按钮） ───
        let kf_list_h = 108.0;
        let kf_list_r = [ix, y, iw, kf_list_h];
        self.kf_list_rect = kf_list_r;
        push_quad(cmds, kf_list_r, pal.input_bg, pal.border, 1.0, pal.corner_radius);

        let row_h = 26.0;
        let total_rows = 1 + st.draft.keyframes.len();
        let content_h = total_rows as f32 * row_h + 4.0;
        let max_scroll = (content_h - kf_list_h).max(0.0);
        self.kf_max_scroll = max_scroll;
        let scroll = st.kf_scroll.clamp(0.0, max_scroll);

        cmds.push(UiDrawCommand::PushClip(kf_list_r));
        let mut ry = kf_list_r[1] + 2.0 - scroll;

        // 第 0 项：初始态
        let preset_r = [kf_list_r[0] + 2.0, ry, kf_list_r[2] - 4.0, row_h - 2.0];
        if preset_r[1] + preset_r[3] >= kf_list_r[1] && preset_r[1] <= kf_list_r[1] + kf_list_r[3] {
            let sel = st.selected_frame.is_none();
            let hov = point_in_rect(self.pointer[0], self.pointer[1], preset_r);
            let bg = if sel {
                pal.accent
            } else if hov {
                pal.card_hov
            } else {
                [0.0; 4]
            };
            push_quad(
                cmds,
                preset_r,
                bg,
                if sel { pal.accent_border } else { [0.0; 4] },
                if sel { 1.0 } else { 0.0 },
                pal.corner_radius,
            );
            draw_text(
                cmds,
                text,
                "初始态",
                [preset_r[0] + 8.0, preset_r[1], 56.0, preset_r[3]],
                FONT_UI,
                11.5,
                600,
                "left",
                if sel { pal.accent_text } else { pal.text_bright },
                true,
                pixel_scale,
            );
            let summary = compact_props_summary(&st.draft.preset_properties);
            draw_text(
                cmds,
                text,
                &summary,
                [preset_r[0] + 68.0, preset_r[1], preset_r[2] - 76.0, preset_r[3]],
                FONT_CODE,
                10.5,
                400,
                "left",
                pal.muted,
                true,
                pixel_scale,
            );
            self.push_hit(
                intersect_rect(preset_r, kf_list_r),
                HitAction::AnimSelectFrame(None),
                false,
            );
        }
        ry += row_h;

        // 后续关键帧条目
        for (idx, kf) in st.draft.keyframes.iter().enumerate() {
            let row_r = [kf_list_r[0] + 2.0, ry, kf_list_r[2] - 4.0, row_h - 2.0];
            if row_r[1] + row_r[3] >= kf_list_r[1] && row_r[1] <= kf_list_r[1] + kf_list_r[3] {
                let sel = st.selected_frame == Some(idx);
                let hov = point_in_rect(self.pointer[0], self.pointer[1], row_r);
                let bg = if sel {
                    pal.accent
                } else if hov {
                    pal.card_hov
                } else {
                    [0.0; 4]
                };
                push_quad(
                    cmds,
                    row_r,
                    bg,
                    if sel { pal.accent_border } else { [0.0; 4] },
                    if sel { 1.0 } else { 0.0 },
                    pal.corner_radius,
                );
                let head = format!("#{} {} {:.2}s", idx + 1, kf.kind, kf.duration);
                draw_text(
                    cmds,
                    text,
                    &head,
                    [row_r[0] + 8.0, row_r[1], 116.0, row_r[3]],
                    FONT_CODE,
                    11.0,
                    if sel { 600 } else { 400 },
                    "left",
                    if sel { pal.accent_text } else { pal.text_bright },
                    true,
                    pixel_scale,
                );
                if !kf.kind.eq_ignore_ascii_case("hold") {
                    let summary = compact_props_summary(&kf.properties);
                    draw_text(
                        cmds,
                        text,
                        &summary,
                        [row_r[0] + 126.0, row_r[1], (row_r[2] - 208.0).max(20.0), row_r[3]],
                        FONT_CODE,
                        10.5,
                        400,
                        "left",
                        pal.muted,
                        true,
                        pixel_scale,
                    );
                }

                // 选中条目本体（左侧宽区）
                let select_r = intersect_rect(
                    [row_r[0], row_r[1], row_r[2] - 74.0, row_r[3]],
                    kf_list_r,
                );
                self.push_hit(select_r, HitAction::AnimSelectFrame(Some(idx)), false);

                // 右侧 [↑] [↓] [×] 小按钮
                let btn_y = row_r[1] + 2.0;
                let btn_h = row_r[3] - 4.0;
                let del_r = [row_r[0] + row_r[2] - 22.0, btn_y, 20.0, btn_h];
                let dn_r = [del_r[0] - 22.0, btn_y, 20.0, btn_h];
                let up_r = [dn_r[0] - 22.0, btn_y, 20.0, btn_h];
                self.render_tiny_icon_btn(
                    up_r,
                    "↑",
                    idx > 0,
                    false,
                    pal,
                    cmds,
                    text,
                    pixel_scale,
                    intersect_rect(up_r, kf_list_r),
                    HitAction::AnimMoveFrameUp(idx),
                );
                self.render_tiny_icon_btn(
                    dn_r,
                    "↓",
                    idx + 1 < st.draft.keyframes.len(),
                    false,
                    pal,
                    cmds,
                    text,
                    pixel_scale,
                    intersect_rect(dn_r, kf_list_r),
                    HitAction::AnimMoveFrameDown(idx),
                );
                self.render_tiny_icon_btn(
                    del_r,
                    "×",
                    true,
                    true,
                    pal,
                    cmds,
                    text,
                    pixel_scale,
                    intersect_rect(del_r, kf_list_r),
                    HitAction::AnimDeleteFrame(idx),
                );
            }
            ry += row_h;
        }

        // 滚动条指示
        if max_scroll > 0.5 {
            let thumb_h = (kf_list_h * (kf_list_h / content_h)).clamp(18.0, kf_list_h - 6.0);
            let thumb_y = kf_list_r[1] + 2.0 + (scroll / max_scroll) * (kf_list_h - thumb_h - 4.0);
            push_quad(
                cmds,
                [kf_list_r[0] + kf_list_r[2] - 5.0, thumb_y, 3.0, thumb_h],
                pal.scrollbar,
                [0.0; 4],
                0.0,
                1.5,
            );
        }
        cmds.push(UiDrawCommand::PopClip);
        y += kf_list_h + 6.0;

        // 列表下方操作：[+ 关键帧] [+ 停顿]
        let add_kf_r = [ix, y, 86.0, 24.0];
        self.render_pill_button(
            add_kf_r,
            "+ 关键帧",
            false,
            pal,
            cmds,
            text,
            pixel_scale,
            HitAction::AnimAddKeyframe,
        );
        let add_hold_r = [ix + 92.0, y, 76.0, 24.0];
        self.render_pill_button(
            add_hold_r,
            "+ 停顿",
            false,
            pal,
            cmds,
            text,
            pixel_scale,
            HitAction::AnimAddHold,
        );

        let extras = st.extra_props_in_selected();
        if !extras.is_empty() {
            let extra_txt = format!("保留: {}", extras.join(" "));
            draw_text(
                cmds,
                text,
                &extra_txt,
                [ix + 174.0, y, iw - 174.0, 24.0],
                FONT_CODE,
                10.0,
                400,
                "right",
                pal.muted,
                true,
                pixel_scale,
            );
        }
        y += 30.0;

        // ─── 选中帧参数编辑区 ───
        let footer_h = 44.0;
        let preview_h = 62.0;
        let param_area_bottom = py + ph - footer_h - preview_h - 14.0;
        let param_area_h = (param_area_bottom - y).max(120.0);
        let param_r = [ix, y, iw, param_area_h];
        push_quad(cmds, param_r, pal.card, pal.border, 1.0, pal.corner_radius);

        let mut cy = y + 8.0;
        let cx = ix + 10.0;
        let cw = iw - 20.0;

        if let Some(idx) = st.selected_frame {
            if let Some(kf) = st.draft.keyframes.get(idx) {
                // 缓动曲线胶囊
                let w_gap = 5.0;
                let w_btn_w = (cw - w_gap * (SKS_ANIM_WARPERS.len() as f32 - 1.0))
                    / SKS_ANIM_WARPERS.len() as f32;
                for (wi, warper) in SKS_ANIM_WARPERS.iter().enumerate() {
                    let wr = [cx + wi as f32 * (w_btn_w + w_gap), cy, w_btn_w, 22.0];
                    let active = kf.kind.eq_ignore_ascii_case(warper);
                    self.render_pill_button(
                        wr,
                        warper,
                        active,
                        pal,
                        cmds,
                        text,
                        pixel_scale,
                        HitAction::AnimSetWarper((*warper).to_string()),
                    );
                }
                cy += 28.0;

                // 时长滑块 + 步进器
                draw_text(
                    cmds,
                    text,
                    "时长 (s)",
                    [cx, cy, 56.0, 22.0],
                    FONT_UI,
                    11.0,
                    600,
                    "left",
                    pal.muted,
                    true,
                    pixel_scale,
                );
                self.render_slider(
                    [cx + 60.0, cy + 4.0, (cw - 196.0).max(80.0), 14.0],
                    NumericField::AnimDuration,
                    kf.duration,
                    0.02,
                    3.0,
                    pal,
                    cmds,
                );
                self.render_stepper_group(
                    cx + cw - 128.0,
                    cy,
                    128.0,
                    22.0,
                    NumericField::AnimDuration,
                    kf.duration,
                    0.02,
                    3.0,
                    if self.shift_held { 0.01 } else { 0.05 },
                    false,
                    pal,
                    cmds,
                    text,
                    pixel_scale,
                );
                cy += 28.0;
            }
        }

        // 5 项相对偏移属性（初始态或非 hold 关键帧显示）
        if !st.is_selected_hold() {
            let prop_row_h = 30.0;
            for (pi, spec) in ANIM_PROP_SPECS.iter().enumerate() {
                if cy + prop_row_h > param_r[1] + param_r[3] - 2.0 {
                    break;
                }
                let present_val = st.get_selected_prop(spec.key);
                let val = present_val.unwrap_or(0.0);
                let active = present_val.is_some();

                draw_text(
                    cmds,
                    text,
                    spec.key,
                    [cx, cy, 60.0, 22.0],
                    FONT_CODE,
                    11.0,
                    if active { 600 } else { 400 },
                    "left",
                    if active { pal.text_bright } else { pal.muted },
                    true,
                    pixel_scale,
                );

                let slider_x = cx + 62.0;
                let slider_w = (cw - 216.0).max(70.0);
                self.render_slider(
                    [slider_x, cy + 4.0, slider_w, 14.0],
                    NumericField::AnimProp(pi),
                    val,
                    spec.min,
                    spec.max,
                    pal,
                    cmds,
                );

                let step_x = slider_x + slider_w + 8.0;
                self.render_stepper_group(
                    step_x,
                    cy,
                    120.0,
                    22.0,
                    NumericField::AnimProp(pi),
                    val,
                    spec.min,
                    spec.max,
                    if self.shift_held {
                        spec.fine_step
                    } else {
                        spec.step
                    },
                    true,
                    pal,
                    cmds,
                    text,
                    pixel_scale,
                );

                let clear_r = [cx + cw - 20.0, cy + 1.0, 20.0, 20.0];
                self.render_tiny_icon_btn(
                    clear_r,
                    "×",
                    active,
                    false,
                    pal,
                    cmds,
                    text,
                    pixel_scale,
                    clear_r,
                    HitAction::AnimClearProp(pi),
                );
                cy += prop_row_h;
            }
        }

        // ─── SKS 实时块预览 ───
        let preview_y = py + ph - footer_h - preview_h - 6.0;
        let preview_r = [ix, preview_y, iw, preview_h];
        push_quad(cmds, preview_r, pal.code_bg, pal.border, 1.0, pal.corner_radius);
        let block = format_sks_animation_block(&st.draft);
        let preview_lines: Vec<&str> = block.lines().collect();
        cmds.push(UiDrawCommand::PushClip(preview_r));
        for (li, line) in preview_lines.iter().take(4).enumerate() {
            let txt = if li == 3 && preview_lines.len() > 4 {
                format!("{line}  …")
            } else {
                (*line).to_string()
            };
            draw_text(
                cmds,
                text,
                &txt,
                [
                    preview_r[0] + 8.0,
                    preview_r[1] + 4.0 + li as f32 * 13.5,
                    preview_r[2] - 16.0,
                    13.5,
                ],
                FONT_CODE,
                10.5,
                400,
                "left",
                pal.code,
                true,
                pixel_scale,
            );
        }
        cmds.push(UiDrawCommand::PopClip);

        // ─── 底部按钮栏 ───
        self.render_footer(
            panel_rect,
            false,
            st.original_name.is_some(),
            st.confirm_delete,
            validation.is_ok(),
            pal,
            cmds,
            text,
            pixel_scale,
        );

        // ─── 基准站位下拉弹层（最顶层绘制） ───
        if st.base_pose_dropdown_open {
            let item_h = 24.0;
            let total_items = 1 + st.available_poses.len();
            let dd_h = (total_items as f32 * item_h + 6.0).min(190.0);
            let dd_r = [base_btn_r[0], base_btn_r[1] + base_btn_r[3] + 2.0, base_btn_r[2].max(180.0), dd_h];
            self.dropdown_rect = dd_r;
            let dd_content_h = total_items as f32 * item_h + 6.0;
            let dd_max = (dd_content_h - dd_h).max(0.0);
            self.dropdown_max_scroll = dd_max;
            let dd_scroll = st.base_pose_dropdown_scroll.clamp(0.0, dd_max);

            push_quad(cmds, dd_r, pal.bg, pal.border_strong, 1.0, pal.corner_radius);
            cmds.push(UiDrawCommand::PushClip(dd_r));
            let mut iy = dd_r[1] + 3.0 - dd_scroll;
            let all_opts: Vec<(Option<String>, String)> = std::iter::once((None, "当前站位".to_string()))
                .chain(
                    st.available_poses
                        .iter()
                        .map(|p| (Some(p.clone()), p.clone())),
                )
                .collect();

            for (opt_val, opt_label) in all_opts {
                let item_r = [dd_r[0] + 3.0, iy, dd_r[2] - 6.0, item_h - 2.0];
                if item_r[1] + item_r[3] >= dd_r[1] && item_r[1] <= dd_r[1] + dd_r[3] {
                    let selected = st.base_pose_id == opt_val;
                    let hov = point_in_rect(self.pointer[0], self.pointer[1], item_r);
                    let bg = if selected {
                        pal.accent
                    } else if hov {
                        pal.card_hov
                    } else {
                        [0.0; 4]
                    };
                    push_quad(cmds, item_r, bg, [0.0; 4], 0.0, pal.corner_radius);
                    draw_text(
                        cmds,
                        text,
                        &opt_label,
                        [item_r[0] + 8.0, item_r[1], item_r[2] - 16.0, item_r[3]],
                        if opt_val.is_some() { FONT_CODE } else { FONT_UI },
                        11.5,
                        if selected { 600 } else { 400 },
                        "left",
                        if selected { pal.accent_text } else { pal.text },
                        true,
                        pixel_scale,
                    );
                    self.push_hit(
                        intersect_rect(item_r, dd_r),
                        HitAction::AnimSelectBasePose(opt_val),
                        true,
                    );
                }
                iy += item_h;
            }
            cmds.push(UiDrawCommand::PopClip);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_slider(
        &mut self,
        rect: [f32; 4],
        field: NumericField,
        value: f64,
        min: f64,
        max: f64,
        pal: &EditorPalette,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let [sx, sy, sw, sh] = rect;
        let track_h = 4.0;
        let track_y = sy + (sh - track_h) * 0.5;
        let frac = ((value - min) / (max - min).max(1e-6)).clamp(0.0, 1.0) as f32;

        push_quad(
            cmds,
            [sx, track_y, sw, track_h],
            pal.slider_track,
            [0.0; 4],
            0.0,
            2.0,
        );

        // 若区间跨 0（如偏移量 -1..+1），从 0 点向当前值填充；否则从左端填充
        if min < 0.0 && max > 0.0 {
            let zero_frac = ((0.0 - min) / (max - min)) as f32;
            let fx0 = sx + sw * zero_frac.min(frac);
            let fw = (sw * (frac - zero_frac).abs()).max(1.0);
            push_quad(cmds, [fx0, track_y, fw, track_h], pal.slider_fill, [0.0; 4], 0.0, 2.0);
        } else {
            let fw = (sw * frac).max(0.0);
            if fw > 0.5 {
                push_quad(cmds, [sx, track_y, fw, track_h], pal.slider_fill, [0.0; 4], 0.0, 2.0);
            }
        }

        let thumb_size = 12.0;
        let thumb_x = (sx + sw * frac - thumb_size * 0.5).clamp(sx, sx + sw - thumb_size);
        let thumb_y = sy + (sh - thumb_size) * 0.5;
        let dragging_this = matches!(self.active_drag, Some(ActiveDrag::Slider { field: f, .. }) if f == field);
        let hov = point_in_rect(self.pointer[0], self.pointer[1], rect);
        push_quad(
            cmds,
            [thumb_x, thumb_y, thumb_size, thumb_size],
            if dragging_this || hov {
                pal.text_bright
            } else {
                pal.slider_fill
            },
            pal.border_strong,
            1.0,
            thumb_size * 0.5,
        );

        self.push_hit(
            rect,
            HitAction::Slider {
                field,
                track_rect: rect,
                min,
                max,
            },
            false,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_stepper_group(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        field: NumericField,
        value: f64,
        min: f64,
        max: f64,
        step: f64,
        signed: bool,
        pal: &EditorPalette,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        let btn_w = 22.0;
        let minus_r = [x, y, btn_w, h];
        let val_r = [x + btn_w + 3.0, y, (w - btn_w * 2.0 - 6.0).max(40.0), h];
        let plus_r = [val_r[0] + val_r[2] + 3.0, y, btn_w, h];

        self.render_pill_button(
            minus_r,
            "−",
            false,
            pal,
            cmds,
            text,
            pixel_scale,
            HitAction::Step {
                field,
                delta: -step,
                min,
                max,
            },
        );

        let focused = matches!(self.active_input, Some(ActiveInput::Numeric(f)) if f == field);
        let hov = point_in_rect(self.pointer[0], self.pointer[1], val_r);
        push_quad(
            cmds,
            val_r,
            pal.input_bg,
            if focused {
                pal.accent_border
            } else if hov {
                pal.border_strong
            } else {
                pal.border
            },
            if focused { 1.5 } else { 1.0 },
            pal.corner_radius,
        );
        let val_str = if focused {
            format!("{}|", self.numeric_buf)
        } else if signed {
            format_sks_signed_delta(value)
        } else {
            format_sks_float(value)
        };
        draw_text(
            cmds,
            text,
            &val_str,
            val_r,
            FONT_CODE,
            11.0,
            500,
            "center",
            if focused { pal.text_bright } else { pal.text },
            true,
            pixel_scale,
        );
        self.push_hit(val_r, HitAction::FocusNumeric(field), false);

        self.render_pill_button(
            plus_r,
            "+",
            false,
            pal,
            cmds,
            text,
            pixel_scale,
            HitAction::Step {
                field,
                delta: step,
                min,
                max,
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_footer(
        &mut self,
        panel_rect: [f32; 4],
        show_reset: bool,
        show_delete: bool,
        confirm_delete: bool,
        can_save: bool,
        pal: &EditorPalette,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) {
        let [px, py, pw, ph] = panel_rect;
        let fh = 44.0;
        let fy = py + ph - fh;
        push_quad(cmds, [px, fy, pw, fh], pal.footer_bg, [0.0; 4], 0.0, 0.0);
        push_quad(cmds, [px, fy, pw, 1.0], pal.border, [0.0; 4], 0.0, 0.0);

        let by = fy + 9.0;
        let bh = 26.0;
        let mut lx = px + 14.0;

        if show_reset {
            let r = [lx, by, 50.0, bh];
            self.render_action_button(
                r,
                "重置",
                false,
                false,
                true,
                pal,
                cmds,
                text,
                pixel_scale,
                HitAction::PoseReset,
            );
            lx += 56.0;
        }
        if show_delete {
            let w = if confirm_delete { 70.0 } else { 50.0 };
            let r = [lx, by, w, bh];
            self.render_action_button(
                r,
                if confirm_delete { "确认删除" } else { "删除" },
                false,
                true,
                true,
                pal,
                cmds,
                text,
                pixel_scale,
                HitAction::Delete,
            );
        }

        // 右侧：[取消] [保存] [保存并插入]
        let save_ins_w = 82.0;
        let save_w = 54.0;
        let cancel_w = 54.0;
        let gap = 6.0;

        let save_ins_r = [px + pw - 14.0 - save_ins_w, by, save_ins_w, bh];
        let save_r = [save_ins_r[0] - gap - save_w, by, save_w, bh];
        let cancel_r = [save_r[0] - gap - cancel_w, by, cancel_w, bh];

        self.render_action_button(
            cancel_r,
            "取消",
            false,
            false,
            true,
            pal,
            cmds,
            text,
            pixel_scale,
            HitAction::Cancel,
        );
        self.render_action_button(
            save_r,
            "保存",
            false,
            false,
            can_save,
            pal,
            cmds,
            text,
            pixel_scale,
            HitAction::Save { insert: false },
        );
        self.render_action_button(
            save_ins_r,
            "保存并插入",
            true,
            false,
            can_save,
            pal,
            cmds,
            text,
            pixel_scale,
            HitAction::Save { insert: true },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pill_button(
        &mut self,
        rect: [f32; 4],
        label: &str,
        active: bool,
        pal: &EditorPalette,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
        action: HitAction,
    ) {
        let hov = point_in_rect(self.pointer[0], self.pointer[1], rect);
        let bg = if active {
            if hov { pal.accent_hov } else { pal.accent }
        } else if hov {
            pal.btn_hov
        } else {
            pal.btn
        };
        let border = if active { pal.accent_border } else { pal.border };
        let fg = if active { pal.accent_text } else { pal.text };
        push_quad(cmds, rect, bg, border, 1.0, pal.corner_radius);
        draw_text(
            cmds,
            text,
            label,
            rect,
            FONT_UI,
            11.0,
            if active { 600 } else { 400 },
            "center",
            fg,
            true,
            pixel_scale,
        );
        self.push_hit(rect, action, false);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_action_button(
        &mut self,
        rect: [f32; 4],
        label: &str,
        primary: bool,
        danger: bool,
        enabled: bool,
        pal: &EditorPalette,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
        action: HitAction,
    ) {
        let hov = enabled && point_in_rect(self.pointer[0], self.pointer[1], rect);
        let (bg, border, fg) = if !enabled {
            (pal.card, pal.border, pal.muted)
        } else if danger {
            (
                if hov { pal.danger_hov } else { pal.danger },
                pal.danger_border,
                pal.danger_text,
            )
        } else if primary {
            (
                if hov { pal.primary_hov } else { pal.primary },
                pal.primary_border,
                pal.primary_text,
            )
        } else {
            (
                if hov { pal.btn_hov } else { pal.btn },
                pal.border,
                pal.text_bright,
            )
        };
        push_quad(cmds, rect, bg, border, 1.0, pal.corner_radius);
        draw_text(
            cmds,
            text,
            label,
            rect,
            FONT_UI,
            11.5,
            if primary || danger { 600 } else { 500 },
            "center",
            fg,
            true,
            pixel_scale,
        );
        if enabled {
            self.push_hit(rect, action, false);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_tiny_icon_btn(
        &mut self,
        rect: [f32; 4],
        label: &str,
        enabled: bool,
        danger: bool,
        pal: &EditorPalette,
        cmds: &mut Vec<UiDrawCommand>,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
        hit_rect: [f32; 4],
        action: HitAction,
    ) {
        let hov = enabled && point_in_rect(self.pointer[0], self.pointer[1], hit_rect);
        let bg = if hov {
            if danger { pal.danger_hov } else { pal.btn_hov }
        } else {
            [0.0; 4]
        };
        let fg = if !enabled {
            [pal.muted[0], pal.muted[1], pal.muted[2], 0.45]
        } else if danger && hov {
            pal.danger_text
        } else {
            pal.text
        };
        if hov {
            push_quad(cmds, rect, bg, pal.border, 1.0, pal.corner_radius);
        }
        draw_text(
            cmds,
            text,
            label,
            rect,
            FONT_UI,
            11.0,
            600,
            "center",
            fg,
            true,
            pixel_scale,
        );
        if enabled && hit_rect[2] > 0.0 && hit_rect[3] > 0.0 {
            self.push_hit(hit_rect, action, false);
        }
    }

    fn push_hit(&mut self, rect: [f32; 4], action: HitAction, is_dropdown: bool) {
        if rect[2] > 0.0 && rect[3] > 0.0 {
            self.hits.push(HitRegion {
                rect,
                action,
                is_dropdown,
            });
        }
    }
}

fn suggest_unique_id(prefix: &str, existing: &[String]) -> String {
    for n in 1..=999 {
        let candidate = format!("{prefix}_{n}");
        if !existing.iter().any(|e| e.eq_ignore_ascii_case(&candidate)) {
            return candidate;
        }
    }
    format!("{prefix}_custom")
}

fn compact_props_summary(props: &[(String, f64)]) -> String {
    if props.is_empty() {
        return "—".to_string();
    }
    props
        .iter()
        .map(|(k, v)| {
            let short = ANIM_PROP_SPECS
                .iter()
                .find(|s| s.key.eq_ignore_ascii_case(k))
                .map(|s| s.short)
                .unwrap_or(k.as_str());
            format!("{short}{}", format_sks_signed_delta(*v))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn round3(v: f64) -> f64 {
    let r = (v * 1000.0).round() / 1000.0;
    if r == 0.0 { 0.0 } else { r }
}

fn point_in_rect(x: f32, y: f32, r: [f32; 4]) -> bool {
    r[2] > 0.0 && r[3] > 0.0 && x >= r[0] && x <= r[0] + r[2] && y >= r[1] && y <= r[1] + r[3]
}

fn intersect_rect(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
}

fn push_quad(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    color: [f32; 4],
    border_color: [f32; 4],
    border_width: f32,
    radius: f32,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    cmds.push(UiDrawCommand::Quad {
        rect,
        uv: [0.0, 0.0, 1.0, 1.0],
        color,
        border_color,
        border_width,
        radius,
        texture: None,
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    cmds: &mut Vec<UiDrawCommand>,
    text: &mut TextEngine,
    content: &str,
    rect: [f32; 4],
    font_family: &str,
    font_size: f32,
    font_weight: u16,
    align: &str,
    color: [f32; 4],
    v_center: bool,
    pixel_scale: [f32; 2],
) {
    if content.is_empty() || rect[2] <= 2.0 || rect[3] <= 2.0 {
        return;
    }
    let glyphs = text.layout_text(
        content,
        rect,
        [0.0; 4],
        font_family,
        font_size,
        font_weight,
        font_size * 1.32,
        0.0,
        align,
        color,
        None,
        None,
        v_center,
        true,
        pixel_scale,
    );
    if !glyphs.is_empty() {
        cmds.push(UiDrawCommand::GlyphRun { glyphs });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_metrics() -> StageCharacterMetrics {
        StageCharacterMetrics {
            tag: "hero".to_string(),
            canvas_size: [1280.0, 720.0],
            draw_rect: [440.0, 120.0, 400.0, 600.0],
            anchor_pos: [640.0, 720.0],
            anchor_frac: [0.5, 1.0],
            current_scale: 1.0,
            base_xcenter: 0.5,
            base_ycenter: 1.0,
            base_scale: 1.0,
        }
    }

    #[test]
    fn pose_editor_validates_id_and_updates_via_stage_drag_and_wheel() {
        let vp = [192.0, 42.0, 592.0, 333.0];
        let mut ed = StageConfigEditor::new();
        let open_evs = ed.open_pose_editor(None, vec!["pose_1".into(), "close_up".into()]);
        assert_eq!(open_evs.len(), 1);
        assert_eq!(ed.pose_draft().unwrap().id, "pose_2");

        // 舞台内位置平移拖拽（向右移 10% 舞台宽度、向上移 10% 舞台高度）
        let metrics = sample_metrics();
        let start_x = vp[0] + vp[2] * 0.5;
        let start_y = vp[1] + vp[3] * 0.5;
        let (consumed, _) = ed.on_pointer_down(start_x, start_y, vp, Some(&metrics));
        assert!(consumed);
        let (moved, evs) = ed.on_pointer_move(
            start_x + vp[2] * 0.1,
            start_y - vp[3] * 0.1,
            vp,
            Some(&metrics),
        );
        assert!(moved);
        assert!(matches!(
            evs.last(),
            Some(StageConfigEditorEvent::PreviewPose { .. })
        ));
        let draft = ed.pose_draft().unwrap();
        assert!((draft.xcenter - 0.6).abs() < 0.01);
        assert!((draft.ycenter - 0.9).abs() < 0.01);

        // 拖回 0.50 附近应吸附到 0.50
        let _ = ed.on_pointer_move(start_x + vp[2] * 0.004, start_y, vp, Some(&metrics));
        assert!((ed.pose_draft().unwrap().xcenter - 0.5).abs() < 1e-6);
        let (up_consumed, _) = ed.on_pointer_up();
        assert!(up_consumed);

        // 舞台内滚轮缩放：默认 +0.05，按住 Shift +0.01
        let (_, evs_wheel) = ed.on_scroll(start_x, start_y, 1.0, vp, Some(&metrics));
        assert!(matches!(
            evs_wheel.last(),
            Some(StageConfigEditorEvent::PreviewPose { decl }) if (decl.scale - 1.05).abs() < 1e-6
        ));
        ed.set_shift_held(true);
        let (_, evs_fine) = ed.on_scroll(start_x, start_y, 1.0, vp, Some(&metrics));
        assert!(matches!(
            evs_fine.last(),
            Some(StageConfigEditorEvent::PreviewPose { decl }) if (decl.scale - 1.06).abs() < 1e-6
        ));
    }

    #[test]
    fn pose_editor_corner_handle_drag_rescales_proportionally() {
        let vp = [192.0, 42.0, 592.0, 333.0];
        let metrics = sample_metrics();
        let geom = StageConfigEditor::compute_stage_gizmo_geom(vp, Some(&metrics)).unwrap();

        let mut ed = StageConfigEditor::new();
        let _ = ed.open_pose_editor(None, vec![]);
        let [hx, hy] = geom.corners[0]; // 左上角手柄
        let (consumed, _) = ed.on_pointer_down(hx, hy, vp, Some(&metrics));
        assert!(consumed);

        // 沿远离锚点方向拉大 1.5 倍距离
        let [ax, ay] = geom.anchor_screen;
        let nx = ax + (hx - ax) * 1.5;
        let ny = ay + (hy - ay) * 1.5;
        let (_, evs) = ed.on_pointer_move(nx, ny, vp, Some(&metrics));
        assert!(matches!(
            evs.last(),
            Some(StageConfigEditorEvent::PreviewPose { decl }) if (decl.scale - 1.5).abs() < 0.05
        ));
    }

    #[test]
    fn animation_editor_preserves_advanced_props_and_supports_stage_drag() {
        let vp = [192.0, 42.0, 592.0, 333.0];
        let metrics = sample_metrics();
        let existing = SksAnimationDecl {
            name: "reveal_rise".to_string(),
            profile: "saki".to_string(),
            preset_properties: vec![("reveal".to_string(), -1.0)],
            keyframes: vec![SksAnimKeyframe {
                kind: "ease".to_string(),
                duration: 0.4,
                properties: vec![
                    ("maskReveal".to_string(), 1.0),
                    ("ycenter".to_string(), -0.05),
                ],
            }],
        };

        let mut ed = StageConfigEditor::new();
        let open_evs = ed.open_animation_editor(
            Some(&existing),
            vec!["reveal_rise".into()],
            vec!["pose".into(), "cp2zoom".into()],
        );
        assert!(matches!(
            open_evs.first(),
            Some(StageConfigEditorEvent::PreviewAnimationFrame {
                frame_index: Some(0),
                ..
            })
        ));

        // 舞台拖拽更新选中关键帧的 xcenter / ycenter 增量，同时完整保留 maskReveal 与 preset.reveal
        let sx = vp[0] + vp[2] * 0.5;
        let sy = vp[1] + vp[3] * 0.5;
        let _ = ed.on_pointer_down(sx, sy, vp, Some(&metrics));
        let (_, evs) = ed.on_pointer_move(sx + vp[2] * 0.12, sy - vp[3] * 0.10, vp, Some(&metrics));
        assert!(matches!(
            evs.last(),
            Some(StageConfigEditorEvent::PreviewAnimationFrame { .. })
        ));
        let _ = ed.on_pointer_up();

        let draft = ed.animation_draft().unwrap();
        assert_eq!(draft.preset_properties, vec![("reveal".to_string(), -1.0)]);
        assert!(draft.keyframes[0]
            .properties
            .iter()
            .any(|(k, v)| k == "maskReveal" && (*v - 1.0).abs() < 1e-6));
        assert!(draft.keyframes[0]
            .properties
            .iter()
            .any(|(k, v)| k == "xcenter" && (*v - 0.12).abs() < 0.01));
        assert!(draft.keyframes[0]
            .properties
            .iter()
            .any(|(k, v)| k == "ycenter" && (*v - (-0.15)).abs() < 0.01));
    }

    #[test]
    fn pose_editor_render_and_click_save_emits_save_event() {
        let vp = [192.0, 42.0, 592.0, 333.0];
        let panel_r = StageConfigEditor::panel_rect(vp, 1280.0, 720.0);
        assert!(panel_r[0] >= vp[0] + vp[2], "浮窗不得遮挡 16:9 舞台");

        let mut ed = StageConfigEditor::new();
        let _ = ed.open_pose_editor(None, vec![]);
        let mut text = TextEngine::new();
        let cmds = ed.render_panel(panel_r, &mut text, [1.0, 1.0]);
        assert!(!cmds.is_empty());

        let save_hit = ed
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::Save { insert: true }))
            .expect("应渲染「保存并插入」按钮")
            .rect;
        let (consumed, evs) = ed.on_pointer_down(
            save_hit[0] + save_hit[2] * 0.5,
            save_hit[1] + save_hit[3] * 0.5,
            vp,
            None,
        );
        assert!(consumed);
        assert!(matches!(
            evs.as_slice(),
            [StageConfigEditorEvent::SavePose {
                original_id: None,
                insert_into_script: true,
                ..
            }]
        ));
    }

    #[test]
    fn pose_editor_duplicate_id_blocks_save_and_two_click_delete_works() {
        let vp = [192.0, 42.0, 592.0, 333.0];
        let panel_r = StageConfigEditor::panel_rect(vp, 1280.0, 720.0);
        let existing = SksPoseDecl {
            id: "close_up".into(),
            scale: 1.6,
            xcenter: 0.5,
            ycenter: 0.8,
            anchor: "center".into(),
        };
        let mut ed = StageConfigEditor::new();
        let _ = ed.open_pose_editor(
            Some(&existing),
            vec!["pose".into(), "close_up".into()],
        );
        let mut text = TextEngine::new();
        let _ = ed.render_panel(panel_r, &mut text, [1.0, 1.0]);

        // 改名为已存在的 "pose" -> 校验失败，保存按钮不可点击
        let id_hit = ed
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::FocusId))
            .unwrap()
            .rect;
        let _ = ed.on_pointer_down(id_hit[0] + 10.0, id_hit[1] + 10.0, vp, None);
        for _ in 0..8 {
            let _ = ed.on_key(AppKey::Backspace, AppModifiers::default());
        }
        let _ = ed.on_text_commit("pose");
        let _ = ed.on_key(AppKey::Enter, AppModifiers::default());
        let _ = ed.render_panel(panel_r, &mut text, [1.0, 1.0]);
        assert!(
            !ed.hits
                .iter()
                .any(|h| matches!(h.action, HitAction::Save { .. })),
            "重名 ID 时保存按钮必须禁用"
        );

        // 两次点击删除才发出 DeletePose
        let del_hit = ed
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::Delete))
            .unwrap()
            .rect;
        let (_, evs1) = ed.on_pointer_down(del_hit[0] + 10.0, del_hit[1] + 10.0, vp, None);
        assert!(evs1.is_empty(), "首次点击删除仅进入确认态");
        let _ = ed.render_panel(panel_r, &mut text, [1.0, 1.0]);
        let del_hit2 = ed
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::Delete))
            .unwrap()
            .rect;
        let (_, evs2) = ed.on_pointer_down(del_hit2[0] + 10.0, del_hit2[1] + 10.0, vp, None);
        assert!(matches!(
            evs2.as_slice(),
            [StageConfigEditorEvent::DeletePose { id }] if id == "close_up"
        ));
    }

    #[test]
    fn animation_editor_inline_numeric_edit_and_keyframe_ops() {
        let vp = [192.0, 42.0, 592.0, 333.0];
        let panel_r = StageConfigEditor::panel_rect(vp, 1280.0, 720.0);
        let mut ed = StageConfigEditor::new();
        let _ = ed.open_animation_editor(None, vec![], vec!["pose".into()]);
        let mut text = TextEngine::new();
        let _ = ed.render_panel(panel_r, &mut text, [1.0, 1.0]);

        // 新增一个停顿帧
        let hold_hit = ed
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::AnimAddHold))
            .unwrap()
            .rect;
        let _ = ed.on_pointer_down(hold_hit[0] + 10.0, hold_hit[1] + 8.0, vp, None);
        assert_eq!(ed.animation_draft().unwrap().keyframes.len(), 3);
        assert_eq!(ed.animation_draft().unwrap().keyframes[1].kind, "hold");

        // 点击时长输入框直接输入 0.45 并回车
        let _ = ed.render_panel(panel_r, &mut text, [1.0, 1.0]);
        let dur_hit = ed
            .hits
            .iter()
            .find(|h| matches!(h.action, HitAction::FocusNumeric(NumericField::AnimDuration)))
            .unwrap()
            .rect;
        let _ = ed.on_pointer_down(dur_hit[0] + 8.0, dur_hit[1] + 8.0, vp, None);
        for _ in 0..4 {
            let _ = ed.on_key(AppKey::Backspace, AppModifiers::default());
        }
        let _ = ed.on_text_commit("0.45");
        let (_, evs) = ed.on_key(AppKey::Enter, AppModifiers::default());
        assert!(matches!(
            evs.last(),
            Some(StageConfigEditorEvent::PreviewAnimationFrame { .. })
        ));
        assert!((ed.animation_draft().unwrap().keyframes[1].duration - 0.45).abs() < 1e-6);

        // Esc 关闭编辑器并发出 Closed { was_pose: false }
        let (consumed, close_evs) = ed.on_key(AppKey::Escape, AppModifiers::default());
        assert!(consumed);
        assert!(!ed.is_open());
        assert!(matches!(
            close_evs.as_slice(),
            [StageConfigEditorEvent::Closed { was_pose: false }]
        ));
    }
}
