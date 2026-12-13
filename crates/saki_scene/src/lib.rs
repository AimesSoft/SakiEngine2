//! 场景图层、LayeredImage 增量合成、ATL 动画状态机、SKS 场景语义、转场与鼠标视差。

pub mod sks_scene;

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use saki_assets::{AutoLightingConfig, AutoLightingFilterSpec};
use saki_script::{
    AtlStmt, BinOp, CharacterExpressionLayers, EvalContext, Expr, ImageSpec, LayeredImageDecl,
    SksAnimationDecl, SksCharacterDecl, SksPoseDecl, Value, eval_expr,
};

pub use sks_scene::{
    AnimeOverlayState, DuplicateImageAsset, FilterAnimKind, RelayoutTargetBehavior,
    SceneFilterKind, SceneFilterState, ShakeState, SksAssetIndex, SksCgGroupInfo,
    SksCharacterLayerSet, eval_sks_animation_frame_with_canvas, format_duplicate_image_errors,
    merge_letter_suffix_cg_groups, merge_sks_expression, natural_token_cmp, parse_sks_transition,
    parse_sks_transition_with_aliases, relayout_auto_positions,
    relayout_auto_positions_for_canvas, relayout_auto_positions_for_canvas_with_behavior,
    resolve_sks_char_target, sks_animation_to_atl, sks_animation_to_atl_with_canvas,
    sks_pose_to_transform, sks_pose_to_transform_for_canvas, split_sks_cg_spec,
};

pub const VIRTUAL_WIDTH: f32 = 1280.0;
pub const VIRTUAL_HEIGHT: f32 = 720.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlendMode {
    Normal,
    Multiply,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LayerSource {
    Image(String),
    Solid([f32; 4]),
    Video(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedLayer {
    pub source: LayerSource,
    pub blend: BlendMode,
    pub zoom: f32,
    /// 是否按视口大小自动适配（仅自动扫描背景 `bg/*` 与纯色 `Solid`、`Transform(..., xysize=(1280,720))` 为 true；`layeredimage` 与显式 `image` 为 false，防止双重缩放）。
    #[serde(default)]
    pub fit_to_viewport: bool,
    /// 源图像像素裁切矩形 `[x, y, w, h]`（来自 `Transform(..., crop=(x, y, w, h))`）。
    #[serde(default)]
    pub crop: Option<[f32; 4]>,
    /// 图层级色彩矩阵（来自 `Transform(..., matrixcolor=...)`）。
    #[serde(default)]
    pub matrixcolor: MatrixColor,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatrixColor {
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub tint: [f32; 4],
}

impl Default for MatrixColor {
    fn default() -> Self {
        Self {
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            tint: [1.0, 1.0, 1.0, 1.0],
        }
    }
}

/// Ren'Py 双坐标语义：整数为像素，浮点（或对齐）为画布比例。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum PosCoord {
    Pixels(f32),
    Fraction(f32),
}

impl PosCoord {
    pub fn resolve(self, axis_size: f32) -> f32 {
        match self {
            PosCoord::Pixels(px) => px,
            PosCoord::Fraction(f) => f * axis_size,
        }
    }

    pub fn as_f32_raw(self) -> f32 {
        match self {
            PosCoord::Pixels(px) => px,
            PosCoord::Fraction(f) => f,
        }
    }

    pub fn from_value(v: &Value) -> Self {
        match v {
            Value::Int(i) => PosCoord::Pixels(*i as f32),
            Value::Float(f) => PosCoord::Fraction(*f as f32),
            _ => PosCoord::Fraction(0.5),
        }
    }
}

fn default_reveal_bottom() -> f32 {
    1.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransformState {
    pub xpos: PosCoord,
    pub ypos: PosCoord,
    pub xanchor: PosCoord,
    pub yanchor: PosCoord,
    pub xoffset: f32,
    pub yoffset: f32,
    pub zoom: f32,
    pub xzoom: f32,
    pub yzoom: f32,
    /// SKS `poses.sks` 视口高度比例缩放：`Some(0.0)` 为 aspect-fit，`Some(s > 0.0)` 为渲染高度 = `VIRTUAL_HEIGHT * s`，`None` 走 Ren'Py 原图 `zoom`。
    #[serde(default)]
    pub viewport_height_scale: Option<f32>,
    pub alpha: f32,
    /// 旋转角度（弧度制，正值顺时针，例如 `π ≈ 3.141593` 表示上下倒挂翻转）。
    pub rotate: f32,
    #[serde(default)]
    pub blur: f32,
    pub crop: Option<[f32; 4]>,
    pub matrixcolor: MatrixColor,
    /// 纯色剪影蒙版颜色（RGBA 0..1，用于 `stage.mask` 如 `#FF66CC`；`None` 表示不启用剪影蒙版）。
    #[serde(default)]
    pub silhouette_color: Option<[f32; 4]>,
    /// 剪影去蒙版揭示进度（`0.0` = 全剪影，`1.0` = 还原原图；对应 `animation.sks` 中的 `maskReveal`）。
    #[serde(default)]
    pub mask_reveal: f32,
    /// 自底向上裁切揭示进度（默认 `1.0` 完整显示，`0.0` 完全裁切；对应 `animation.sks` 中的 `reveal`）。
    #[serde(default = "default_reveal_bottom")]
    pub reveal_bottom: f32,
}

impl Default for TransformState {
    fn default() -> Self {
        Self {
            xpos: PosCoord::Fraction(0.5),
            ypos: PosCoord::Fraction(1.0),
            xanchor: PosCoord::Fraction(0.5),
            yanchor: PosCoord::Fraction(1.0),
            xoffset: 0.0,
            yoffset: 0.0,
            zoom: 1.0,
            xzoom: 1.0,
            yzoom: 1.0,
            viewport_height_scale: None,
            alpha: 1.0,
            rotate: 0.0,
            blur: 0.0,
            crop: None,
            matrixcolor: MatrixColor::default(),
            silhouette_color: None,
            mask_reveal: 0.0,
            reveal_bottom: 1.0,
        }
    }
}

impl TransformState {
    pub fn scene_default() -> Self {
        Self {
            xpos: PosCoord::Fraction(0.5),
            ypos: PosCoord::Fraction(0.5),
            xanchor: PosCoord::Fraction(0.5),
            yanchor: PosCoord::Fraction(0.5),
            ..Self::default()
        }
    }

    pub fn apply_property(&mut self, name: &str, value: &Value) {
        let f = value.as_f64().unwrap_or(0.0) as f32;
        match name {
            "xpos" => self.xpos = PosCoord::from_value(value),
            "ypos" => self.ypos = PosCoord::from_value(value),
            "xanchor" => self.xanchor = PosCoord::from_value(value),
            "yanchor" => self.yanchor = PosCoord::from_value(value),
            "xalign" => {
                self.xpos = PosCoord::Fraction(f);
                self.xanchor = PosCoord::Fraction(f);
            }
            "yalign" => {
                self.ypos = PosCoord::Fraction(f);
                self.yanchor = PosCoord::Fraction(f);
            }
            "xcenter" => {
                self.xpos = PosCoord::from_value(value);
                self.xanchor = PosCoord::Fraction(0.5);
            }
            "ycenter" => {
                self.ypos = PosCoord::from_value(value);
                self.yanchor = PosCoord::Fraction(0.5);
            }
            "align" => {
                if let Value::List(items) = value {
                    if items.len() >= 2 {
                        let ax = items[0].as_f64().unwrap_or(0.5) as f32;
                        let ay = items[1].as_f64().unwrap_or(0.5) as f32;
                        self.xpos = PosCoord::Fraction(ax);
                        self.xanchor = PosCoord::Fraction(ax);
                        self.ypos = PosCoord::Fraction(ay);
                        self.yanchor = PosCoord::Fraction(ay);
                    }
                }
            }
            "pos" => {
                if let Value::List(items) = value {
                    if items.len() >= 2 {
                        self.xpos = PosCoord::from_value(&items[0]);
                        self.ypos = PosCoord::from_value(&items[1]);
                    }
                }
            }
            "anchor" => {
                if let Value::List(items) = value {
                    if items.len() >= 2 {
                        self.xanchor = PosCoord::from_value(&items[0]);
                        self.yanchor = PosCoord::from_value(&items[1]);
                    }
                }
            }
            "xoffset" => self.xoffset = f,
            "yoffset" => self.yoffset = f,
            "offset" => {
                if let Value::List(items) = value {
                    if items.len() >= 2 {
                        self.xoffset = items[0].as_f64().unwrap_or(0.0) as f32;
                        self.yoffset = items[1].as_f64().unwrap_or(0.0) as f32;
                    }
                }
            }
            "zoom" => self.zoom = f,
            "xzoom" => self.xzoom = f,
            "yzoom" => self.yzoom = f,
            "viewport_height_scale" => self.viewport_height_scale = Some(f.max(0.0)),
            "alpha" => self.alpha = f.clamp(0.0, 1.0),
            "rotate" | "rotation" => self.rotate = f,
            "blur" => self.blur = f.max(0.0),
            "mask_reveal" | "maskReveal" | "maskreveal" => self.mask_reveal = f.clamp(0.0, 1.0),
            "reveal_bottom" | "reveal" | "revealBottom" => self.reveal_bottom = f.clamp(0.0, 1.0),
            "silhouette_color" => match value {
                Value::Str(s) => self.silhouette_color = parse_hex_color(s),
                Value::None => self.silhouette_color = None,
                _ => {}
            },
            "crop" => {
                if let Value::List(items) = value {
                    if items.len() >= 4 {
                        self.crop = Some([
                            items[0].as_f64().unwrap_or(0.0) as f32,
                            items[1].as_f64().unwrap_or(0.0) as f32,
                            items[2].as_f64().unwrap_or(1.0) as f32,
                            items[3].as_f64().unwrap_or(1.0) as f32,
                        ]);
                    }
                }
            }
            "matrixcolor" => {
                if let Value::Str(s) = value {
                    self.matrixcolor = parse_matrixcolor_tag(s);
                }
            }
            _ => {}
        }
    }

    /// 仅把 `properties` 列表实际涉及的变换字段从 `src` 增量回写到 `self`，避免只动画部分属性（如 `ypos`）时覆盖外部并发驱动的 `xpos`/`alpha`/`silhouette_color` 等状态。
    pub fn copy_properties_from(
        &mut self,
        src: &TransformState,
        properties: &[(String, Expr)],
    ) {
        for (name, _) in properties {
            match name.as_str() {
                "xpos" => self.xpos = src.xpos,
                "ypos" => self.ypos = src.ypos,
                "xanchor" => self.xanchor = src.xanchor,
                "yanchor" => self.yanchor = src.yanchor,
                "xalign" => {
                    self.xpos = src.xpos;
                    self.xanchor = src.xanchor;
                }
                "yalign" => {
                    self.ypos = src.ypos;
                    self.yanchor = src.yanchor;
                }
                "xcenter" => {
                    self.xpos = src.xpos;
                    self.xanchor = src.xanchor;
                }
                "ycenter" => {
                    self.ypos = src.ypos;
                    self.yanchor = src.yanchor;
                }
                "align" => {
                    self.xpos = src.xpos;
                    self.xanchor = src.xanchor;
                    self.ypos = src.ypos;
                    self.yanchor = src.yanchor;
                }
                "pos" => {
                    self.xpos = src.xpos;
                    self.ypos = src.ypos;
                }
                "anchor" => {
                    self.xanchor = src.xanchor;
                    self.yanchor = src.yanchor;
                }
                "xoffset" => self.xoffset = src.xoffset,
                "yoffset" => self.yoffset = src.yoffset,
                "offset" => {
                    self.xoffset = src.xoffset;
                    self.yoffset = src.yoffset;
                }
                "zoom" => self.zoom = src.zoom,
                "xzoom" => self.xzoom = src.xzoom,
                "yzoom" => self.yzoom = src.yzoom,
                "viewport_height_scale" => self.viewport_height_scale = src.viewport_height_scale,
                "alpha" => self.alpha = src.alpha,
                "rotate" | "rotation" => self.rotate = src.rotate,
                "blur" => self.blur = src.blur,
                "mask_reveal" | "maskReveal" | "maskreveal" => self.mask_reveal = src.mask_reveal,
                "reveal_bottom" | "reveal" | "revealBottom" => {
                    self.reveal_bottom = src.reveal_bottom
                }
                "silhouette_color" => self.silhouette_color = src.silhouette_color,
                "crop" => self.crop = src.crop,
                "matrixcolor" => self.matrixcolor = src.matrixcolor.clone(),
                _ => {}
            }
        }
    }

    pub fn lerp(&self, target: &TransformState, t: f32) -> TransformState {
        self.lerp_with_canvas(target, t, [VIRTUAL_WIDTH, VIRTUAL_HEIGHT])
    }

    pub fn lerp_with_canvas(
        &self,
        target: &TransformState,
        t: f32,
        canvas_size: [f32; 2],
    ) -> TransformState {
        let canvas_w = if canvas_size[0] > 0.0 {
            canvas_size[0]
        } else {
            VIRTUAL_WIDTH
        };
        let canvas_h = if canvas_size[1] > 0.0 {
            canvas_size[1]
        } else {
            VIRTUAL_HEIGHT
        };
        let mix = |a: f32, b: f32| a + (b - a) * t;
        let lerp_coord = |a: PosCoord, b: PosCoord, axis: f32| -> PosCoord {
            match (a, b) {
                (PosCoord::Pixels(pa), PosCoord::Pixels(pb)) => PosCoord::Pixels(mix(pa, pb)),
                (PosCoord::Fraction(fa), PosCoord::Fraction(fb)) => PosCoord::Fraction(mix(fa, fb)),
                _ => PosCoord::Pixels(mix(a.resolve(axis), b.resolve(axis))),
            }
        };
        TransformState {
            xpos: lerp_coord(self.xpos, target.xpos, canvas_w),
            ypos: lerp_coord(self.ypos, target.ypos, canvas_h),
            xanchor: lerp_coord(self.xanchor, target.xanchor, canvas_w),
            yanchor: lerp_coord(self.yanchor, target.yanchor, canvas_h),
            xoffset: mix(self.xoffset, target.xoffset),
            yoffset: mix(self.yoffset, target.yoffset),
            zoom: mix(self.zoom, target.zoom),
            xzoom: mix(self.xzoom, target.xzoom),
            yzoom: mix(self.yzoom, target.yzoom),
            viewport_height_scale: match (self.viewport_height_scale, target.viewport_height_scale)
            {
                (Some(a), Some(b)) => Some(mix(a, b)),
                (None, Some(b)) => Some(b),
                (Some(a), None) => Some(a),
                (None, None) => None,
            },
            alpha: mix(self.alpha, target.alpha),
            rotate: mix(self.rotate, target.rotate),
            blur: mix(self.blur, target.blur),
            crop: match (self.crop, target.crop) {
                (Some(a), Some(b)) => Some([
                    mix(a[0], b[0]),
                    mix(a[1], b[1]),
                    mix(a[2], b[2]),
                    mix(a[3], b[3]),
                ]),
                (_, Some(b)) => Some(b),
                (Some(a), None) => Some(a),
                (None, None) => None,
            },
            matrixcolor: MatrixColor {
                brightness: mix(self.matrixcolor.brightness, target.matrixcolor.brightness),
                contrast: mix(self.matrixcolor.contrast, target.matrixcolor.contrast),
                saturation: mix(self.matrixcolor.saturation, target.matrixcolor.saturation),
                tint: [
                    mix(self.matrixcolor.tint[0], target.matrixcolor.tint[0]),
                    mix(self.matrixcolor.tint[1], target.matrixcolor.tint[1]),
                    mix(self.matrixcolor.tint[2], target.matrixcolor.tint[2]),
                    mix(self.matrixcolor.tint[3], target.matrixcolor.tint[3]),
                ],
            },
            silhouette_color: match (self.silhouette_color, target.silhouette_color) {
                (Some(a), Some(b)) => Some([
                    mix(a[0], b[0]),
                    mix(a[1], b[1]),
                    mix(a[2], b[2]),
                    mix(a[3], b[3]),
                ]),
                (Some(a), None) => {
                    if t >= 1.0 {
                        None
                    } else {
                        Some(a)
                    }
                }
                (None, Some(b)) => Some(b),
                (None, None) => None,
            },
            mask_reveal: mix(self.mask_reveal, target.mask_reveal).clamp(0.0, 1.0),
            reveal_bottom: mix(self.reveal_bottom, target.reveal_bottom).clamp(0.0, 1.0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtlRunner {
    pub program: Vec<AtlStmt>,
    pub pc: usize,
    pub elapsed: f32,
    pub duration: f32,
    pub warper: String,
    pub start_state: Option<TransformState>,
    pub end_state: Option<TransformState>,
    pub repeats_remaining: Option<i32>,
    pub finished: bool,
}

impl AtlRunner {
    pub fn new(program: Vec<AtlStmt>) -> Self {
        Self {
            program,
            pc: 0,
            elapsed: 0.0,
            duration: 0.0,
            warper: "linear".into(),
            start_state: None,
            end_state: None,
            repeats_remaining: None,
            finished: false,
        }
    }

    /// 按画布比例同步平移活跃 ATL 状态（`start_state`/`end_state` 及 `program` 中的水平位置字面量），防止自动站位重排后活跃动画把角色拉回旧槽位。
    pub fn offset_xpos(&mut self, delta_fraction: f32, canvas_w: f32) {
        if delta_fraction.abs() <= 1e-6 {
            return;
        }
        let canvas_w = if canvas_w > 0.0 {
            canvas_w
        } else {
            VIRTUAL_WIDTH
        };
        let shift_coord = |coord: &mut PosCoord| match coord {
            PosCoord::Fraction(f) => *f += delta_fraction,
            PosCoord::Pixels(px) => *px += delta_fraction * canvas_w,
        };
        if let Some(start) = self.start_state.as_mut() {
            shift_coord(&mut start.xpos);
        }
        if let Some(end) = self.end_state.as_mut() {
            shift_coord(&mut end.xpos);
        }
        let shift_props = |props: &mut Vec<(String, Expr)>| {
            for (k, expr) in props.iter_mut() {
                match k.as_str() {
                    "xalign" => match expr {
                        Expr::Float(v) => *v += delta_fraction as f64,
                        Expr::Int(i) => *expr = Expr::Float(*i as f64 + delta_fraction as f64),
                        _ => {}
                    },
                    "xpos" | "xcenter" => match expr {
                        Expr::Float(v) => *v += delta_fraction as f64,
                        Expr::Int(i) => {
                            if *i == 0 || *i == 1 {
                                *expr = Expr::Float(*i as f64 + delta_fraction as f64);
                            } else {
                                *i += (delta_fraction * canvas_w).round() as i64;
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        };
        for stmt in &mut self.program {
            match stmt {
                AtlStmt::Properties(props) => shift_props(props),
                AtlStmt::Interpolate { properties, .. } => shift_props(properties),
                AtlStmt::Pause(_) | AtlStmt::Repeat(_) => {}
            }
        }
    }

    pub fn tick(&mut self, dt: f32, state: &mut TransformState, ctx: &mut dyn EvalContext) {
        if self.finished || self.program.is_empty() {
            return;
        }
        let mut remaining_dt = dt.max(0.0);
        let mut guard = 0usize;
        while !self.finished && guard < 64 {
            guard += 1;
            if self.pc >= self.program.len() {
                self.finished = true;
                break;
            }
            match self.program[self.pc].clone() {
                AtlStmt::Properties(props) => {
                    for (k, expr) in &props {
                        if let Ok(v) = eval_expr(expr, ctx) {
                            state.apply_property(k, &v);
                        }
                    }
                    self.pc += 1;
                }
                AtlStmt::Pause(dur_expr) => {
                    if self.duration <= 0.0 {
                        self.duration = eval_expr(&dur_expr, ctx)
                            .ok()
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0) as f32;
                        self.elapsed = 0.0;
                    }
                    let need = (self.duration - self.elapsed).max(0.0);
                    if remaining_dt >= need {
                        remaining_dt -= need;
                        self.elapsed = 0.0;
                        self.duration = 0.0;
                        self.pc += 1;
                    } else {
                        self.elapsed += remaining_dt;
                        break;
                    }
                }
                AtlStmt::Interpolate {
                    warper,
                    duration,
                    properties,
                } => {
                    if self.start_state.is_none() {
                        let dur = eval_expr(&duration, ctx)
                            .ok()
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0) as f32;
                        let mut target = state.clone();
                        for (k, expr) in &properties {
                            if let Ok(v) = eval_expr(expr, ctx) {
                                target.apply_property(k, &v);
                            }
                        }
                        if dur <= 0.0 {
                            state.copy_properties_from(&target, &properties);
                            self.pc += 1;
                            continue;
                        }
                        self.start_state = Some(state.clone());
                        self.end_state = Some(target);
                        self.duration = dur;
                        self.elapsed = 0.0;
                        self.warper = warper;
                    }
                    let need = (self.duration - self.elapsed).max(0.0);
                    if remaining_dt >= need {
                        remaining_dt -= need;
                        if let Some(end) = self.end_state.take() {
                            state.copy_properties_from(&end, &properties);
                        }
                        self.start_state = None;
                        self.duration = 0.0;
                        self.elapsed = 0.0;
                        self.pc += 1;
                    } else {
                        self.elapsed += remaining_dt;
                        let raw_t = (self.elapsed / self.duration).clamp(0.0, 1.0);
                        let eased = apply_warper(&self.warper, raw_t);
                        if let (Some(start), Some(end)) = (&self.start_state, &self.end_state) {
                            let lerped = start.lerp(end, eased);
                            state.copy_properties_from(&lerped, &properties);
                        }
                        break;
                    }
                }
                AtlStmt::Repeat(count_expr) => {
                    let should_loop = if let Some(expr) = count_expr {
                        let rem = self.repeats_remaining.get_or_insert_with(|| {
                            eval_expr(&expr, ctx)
                                .ok()
                                .and_then(|v| v.as_i64())
                                .unwrap_or(1) as i32
                        });
                        if *rem > 0 {
                            *rem -= 1;
                            true
                        } else {
                            false
                        }
                    } else {
                        true
                    };
                    if should_loop {
                        self.pc = 0;
                        self.start_state = None;
                        self.end_state = None;
                        self.duration = 0.0;
                        self.elapsed = 0.0;
                        if remaining_dt <= 0.0 {
                            break;
                        }
                    } else {
                        self.pc += 1;
                    }
                }
            }
        }
    }
}

pub fn apply_warper(name: &str, t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    match name {
        "linear" => t,
        "ease" => 0.5 - (std::f32::consts::PI * t).cos() * 0.5,
        "easein" | "easein_quad" => t * t,
        "easeout" | "easeout_quad" => 1.0 - (1.0 - t) * (1.0 - t),
        "ease_quad" => {
            if t < 0.5 {
                2.0 * t * t
            } else {
                1.0 - (-2.0 * t + 2.0).powi(2) * 0.5
            }
        }
        "easein_cubic" => t * t * t,
        "easeout_cubic" => 1.0 - (1.0 - t).powi(3),
        "ease_cubic" => {
            if t < 0.5 {
                4.0 * t * t * t
            } else {
                1.0 - (-2.0 * t + 2.0).powi(3) * 0.5
            }
        }
        "easein_quint" => t.powi(5),
        "easeout_quint" => 1.0 - (1.0 - t).powi(5),
        "ease_quint" => {
            if t < 0.5 {
                16.0 * t.powi(5)
            } else {
                1.0 - (-2.0 * t + 2.0).powi(5) * 0.5
            }
        }
        _ => 0.5 - (std::f32::consts::PI * t).cos() * 0.5,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoseTween {
    pub from: TransformState,
    pub to: TransformState,
    pub elapsed: f32,
    pub duration: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpacityTween {
    pub from: f32,
    pub to: f32,
    pub elapsed: f32,
    pub duration: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SceneObject {
    pub tag: String,
    pub alias: Option<String>,
    pub attributes: Vec<String>,
    pub layers: Vec<ResolvedLayer>,
    pub transform: TransformState,
    /// 该对象最近一次由 `tag_transform` / 显式 `at` 建立的基准变换（供内联 ATL `zoom` 按 Ren'Py 嵌套乘法语义合成，不覆盖旧存档兼容）。
    #[serde(default)]
    pub base_transform: Option<TransformState>,
    pub atl: Option<AtlRunner>,
    pub zorder: i32,
    pub is_scene_bg: bool,
    pub parallax_depth: f32,
    /// 局部显隐/换装交叉溶解：旧图层在 `fade_progress` (0..1) 内淡出
    pub previous_layers: Option<Vec<ResolvedLayer>>,
    pub local_dissolve_elapsed: f32,
    pub local_dissolve_duration: f32,
    pub hiding: bool,
    /// SKS `anchor=auto` 多角色智能站位标记
    #[serde(default)]
    pub auto_position: bool,
    /// SKS `cg` 全屏插画标记
    #[serde(default)]
    pub is_cg: bool,
    /// SKS 角色当前资源 ID、姿态与多层差分（用于仅改第一层时保留第二层）
    #[serde(default)]
    pub sks_resource_id: Option<String>,
    #[serde(default)]
    pub sks_pose: Option<String>,
    #[serde(default)]
    pub sks_expression: Option<String>,
    /// SKS 角色当前生效的定位姿势 ID（来自 `poses.sks`，如 `"pose"` / `"auto_pose"` / `"left"`）
    #[serde(default)]
    pub sks_pose_id: Option<String>,
    #[serde(default)]
    pub pose_tween: Option<PoseTween>,
    #[serde(default)]
    pub opacity_tween: Option<OpacityTween>,
    /// 由自动场景光照系统计算的环境滤镜（独立于 `transform.matrixcolor`，不覆盖 ATL/手动调色，且随转场快照与存档保留）。
    #[serde(default)]
    pub auto_lighting_mc: MatrixColor,
}

impl SceneObject {
    /// 返回首个图片图层的资源路径（若有）。
    pub fn first_image_path(&self) -> Option<&str> {
        self.layers.iter().find_map(|l| match &l.source {
            LayerSource::Image(p) if !p.is_empty() => Some(p.as_str()),
            _ => None,
        })
    }

    /// 返回对象当前目标水平位置占画布宽度的比例（0.0..=1.0，默认 `1280` 画布宽）。
    pub fn target_x_fraction(&self) -> f32 {
        self.target_x_fraction_for_canvas(VIRTUAL_WIDTH)
    }

    /// 按指定虚拟画布宽度返回对象当前目标水平位置占画布宽度的比例（0.0..=1.0）。
    pub fn target_x_fraction_for_canvas(&self, canvas_width: f32) -> f32 {
        let w = if canvas_width > 0.0 {
            canvas_width
        } else {
            VIRTUAL_WIDTH
        };
        let xpos = self
            .pose_tween
            .as_ref()
            .map(|t| t.to.xpos)
            .unwrap_or(self.transform.xpos);
        match xpos {
            PosCoord::Fraction(f) => f,
            PosCoord::Pixels(px) => px / w,
        }
    }

    /// 读取当前剪影蒙版颜色（`None` 表示未启用）。
    pub fn silhouette_color(&self) -> Option<[f32; 4]> {
        self.transform.silhouette_color
    }

    /// 读取当前剪影去蒙版揭示进度（`0.0` = 全剪影，`1.0` = 原图）。
    pub fn mask_reveal(&self) -> f32 {
        self.transform.mask_reveal
    }

    /// 读取当前自底向上揭示进度（`0.0` = 裁切隐藏，`1.0` = 完整显示）。
    pub fn reveal_bottom(&self) -> f32 {
        self.transform.reveal_bottom
    }

    /// 设置或清除对象剪影蒙版颜色（同时重置 `mask_reveal` 为 `0.0`，并同步基准变换与补间目标）。
    pub fn set_silhouette_color(&mut self, color: Option<[f32; 4]>) {
        self.transform.silhouette_color = color;
        self.transform.mask_reveal = 0.0;
        if let Some(base) = self.base_transform.as_mut() {
            base.silhouette_color = color;
            base.mask_reveal = 0.0;
        }
        if let Some(tw) = self.pose_tween.as_mut() {
            tw.from.silhouette_color = color;
            tw.to.silhouette_color = color;
            tw.from.mask_reveal = 0.0;
            tw.to.mask_reveal = 0.0;
        }
    }

    /// 清除对象剪影蒙版。
    pub fn clear_silhouette_mask(&mut self) {
        self.set_silhouette_color(None);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TransitionKind {
    Dissolve {
        duration: f32,
    },
    Fade {
        out_time: f32,
        hold_time: f32,
        in_time: f32,
        color: [f32; 4],
    },
    /// SKS 旋转扇形擦除 (`with wipe`)
    Wipe {
        duration: f32,
    },
    /// SKS 睁眼转场 (`with blink` / `eyeopen` / `eye`，不遮挡 UI)
    Blink {
        duration: f32,
    },
    /// SKS 像素化过渡 (`with pixel`)
    Pixel {
        duration: f32,
    },
    Vpunch,
    Hpunch,
    /// 通用眯眼/眨眼过场 (`squint`)
    Squint {
        duration: f32,
        close_ratio: f32,
        blur_px: f32,
    },
    BodyJolt {
        duration: f32,
    },
    DialogueShake {
        duration: f32,
    },
    CgNodWalk {
        duration: f32,
    },
    Flash {
        duration: f32,
        color: [f32; 4],
    },
}

/// 后期叠层视频滤镜预设参数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CinematicPresetParams {
    /// 0 = opaque, 1 = light luma key, 2 = dark luma key (1 - luma)
    pub key_mode: u32,
    pub threshold: f32,
    pub softness: f32,
    pub default_opacity: f32,
    /// 0 = original, 1 = black, 2 = warm, 3 = cold, 4 = mono
    pub tint_mode: u32,
    pub contrast: f32,
    pub brightness: f32,
    pub saturation: f32,
    pub grayscale: f32,
    pub scanline_opacity: f32,
    pub vignette_opacity: f32,
    pub glitch_drift: bool,
}

impl CinematicPresetParams {
    pub fn from_name(name: &str) -> Self {
        match name {
            "noise_dark" => Self {
                key_mode: 1,
                threshold: 0.03,
                softness: 0.62,
                default_opacity: 0.34,
                tint_mode: 4,
                contrast: 1.32,
                brightness: 0.86,
                saturation: 1.0,
                grayscale: 0.0,
                scanline_opacity: 0.34,
                vignette_opacity: 1.0,
                glitch_drift: false,
            },
            "noise_bright" => Self {
                key_mode: 0,
                threshold: 0.0,
                softness: 1.0,
                default_opacity: 0.18,
                tint_mode: 4,
                contrast: 1.16,
                brightness: 1.08,
                saturation: 1.0,
                grayscale: 1.0,
                scanline_opacity: 0.58,
                vignette_opacity: 1.0,
                glitch_drift: false,
            },
            "glitch" => Self {
                key_mode: 1,
                threshold: 0.04,
                softness: 0.56,
                default_opacity: 0.52,
                tint_mode: 0,
                contrast: 1.28,
                brightness: 1.0,
                saturation: 1.42,
                grayscale: 0.0,
                scanline_opacity: 0.34,
                vignette_opacity: 1.0,
                glitch_drift: true,
            },
            "scanline" => Self {
                key_mode: 1,
                threshold: 0.04,
                softness: 0.48,
                default_opacity: 0.28,
                tint_mode: 0,
                contrast: 1.35,
                brightness: 1.0,
                saturation: 0.82,
                grayscale: 0.0,
                scanline_opacity: 0.58,
                vignette_opacity: 1.0,
                glitch_drift: false,
            },
            "matrix" => Self {
                key_mode: 1,
                threshold: 0.06,
                softness: 0.54,
                default_opacity: 0.32,
                tint_mode: 3,
                contrast: 1.4,
                brightness: 1.0,
                saturation: 1.0,
                grayscale: 0.0,
                scanline_opacity: 0.34,
                vignette_opacity: 1.0,
                glitch_drift: false,
            },
            "chromatic" => Self {
                key_mode: 1,
                threshold: 0.025,
                softness: 0.62,
                default_opacity: 0.48,
                tint_mode: 0,
                contrast: 1.38,
                brightness: 1.0,
                saturation: 1.72,
                grayscale: 0.0,
                scanline_opacity: 0.34,
                vignette_opacity: 1.0,
                glitch_drift: true,
            },
            "scratch_dark" => Self {
                key_mode: 2,
                threshold: 0.04,
                softness: 0.72,
                default_opacity: 0.36,
                tint_mode: 1,
                contrast: 1.16,
                brightness: 1.0,
                saturation: 1.0,
                grayscale: 0.0,
                scanline_opacity: 0.16,
                vignette_opacity: 1.0,
                glitch_drift: false,
            },
            "scratch_light" => Self {
                key_mode: 1,
                threshold: 0.72,
                softness: 0.28,
                default_opacity: 0.24,
                tint_mode: 2,
                contrast: 1.08,
                brightness: 1.0,
                saturation: 1.0,
                grayscale: 0.0,
                scanline_opacity: 0.16,
                vignette_opacity: 1.0,
                glitch_drift: false,
            },
            "blood" => Self {
                key_mode: 1,
                threshold: 0.003,
                softness: 0.08,
                default_opacity: 0.82,
                tint_mode: 0,
                contrast: 1.2,
                brightness: 1.0,
                saturation: 1.35,
                grayscale: 0.0,
                scanline_opacity: 0.08,
                vignette_opacity: 0.18,
                glitch_drift: false,
            },
            "smoke" => Self {
                key_mode: 1,
                threshold: 0.54,
                softness: 0.28,
                default_opacity: 0.32,
                tint_mode: 4,
                contrast: 1.12,
                brightness: 1.02,
                saturation: 1.0,
                grayscale: 0.0,
                scanline_opacity: 0.08,
                vignette_opacity: 0.18,
                glitch_drift: false,
            },
            _ => Self {
                key_mode: 1,
                threshold: 0.03,
                softness: 0.62,
                default_opacity: 0.34,
                tint_mode: 4,
                contrast: 1.32,
                brightness: 0.86,
                saturation: 1.0,
                grayscale: 0.0,
                scanline_opacity: 0.34,
                vignette_opacity: 1.0,
                glitch_drift: false,
            },
        }
    }
}

/// 后期叠层视频滤镜运行时状态（随存档/回滚持久化）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CinematicVideoState {
    pub clip_id: String,
    pub path: String,
    pub preset: String,
    pub opacity: f32,
    pub fade: f32,
    pub looping: bool,
    pub playback_rate: f32,
    pub start_secs: f32,
    pub visible: bool,
    pub current_alpha: f32,
    pub elapsed: f32,
    pub nonce: u64,
}

impl CinematicVideoState {
    pub fn effective_opacity(&self) -> f32 {
        (self.opacity * self.current_alpha).clamp(0.0, 1.0)
    }

    pub fn tick(&mut self, dt: f32) -> bool {
        self.elapsed += dt;
        let target = if self.visible { 1.0 } else { 0.0 };
        if self.fade <= 0.005 {
            self.current_alpha = target;
        } else {
            let step = dt / self.fade;
            if self.current_alpha < target {
                self.current_alpha = (self.current_alpha + step).min(target);
            } else if self.current_alpha > target {
                self.current_alpha = (self.current_alpha - step).max(target);
            }
        }
        self.visible || self.current_alpha > 0.002
    }
}

/// 角色服饰/特写条状态（数据由 `ProjectConfig.outfit_panels` 驱动）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutfitPanelState {
    pub visible: bool,
    pub outfit: String,
    pub point: String,
    pub background: String,
    pub layers: Vec<String>,
    pub top: f32,
    pub height: f32,
    pub character_width: f32,
    pub start_y: f32,
    pub target_y: f32,
    pub current_y: f32,
    pub move_elapsed: f32,
    pub move_duration: f32,
    pub fade_alpha: f32,
    pub fade_target: f32,
    pub fade_duration: f32,
    /// 可选自定义点位映射（点位名 -> y 偏移），未命中时回退 `point_y`。
    #[serde(default)]
    pub points: BTreeMap<String, f32>,
}

impl OutfitPanelState {
    pub fn point_y(point: &str) -> f32 {
        match point {
            "dress" => -1032.0,
            "stockings" => -1572.0,
            "shoes" => -2522.0,
            _ => -510.0,
        }
    }

    pub fn resolve_point_y(&self, point: &str) -> f32 {
        self.points
            .get(point)
            .copied()
            .unwrap_or_else(|| Self::point_y(point))
    }

    pub fn from_config(
        outfit: &str,
        cfg: &saki_assets::OutfitPanelConfig,
        point: &str,
        duration: f32,
        instant: bool,
    ) -> Self {
        let actual_point = if point.is_empty() {
            cfg.default_point.as_deref().unwrap_or("shoulders")
        } else {
            point
        };
        let y = cfg
            .points
            .get(actual_point)
            .copied()
            .unwrap_or_else(|| Self::point_y(actual_point));
        Self {
            visible: true,
            outfit: outfit.to_string(),
            point: actual_point.to_string(),
            background: cfg.background.clone(),
            layers: cfg.layers.clone(),
            top: cfg.top,
            height: cfg.height,
            character_width: cfg.character_width,
            start_y: y,
            target_y: y,
            current_y: y,
            move_elapsed: if instant { duration } else { 0.0 },
            move_duration: if instant { 0.0 } else { duration.max(0.01) },
            fade_alpha: if instant { 1.0 } else { 0.0 },
            fade_target: 1.0,
            fade_duration: if instant { 0.0 } else { 0.56 },
            points: cfg.points.clone(),
        }
    }

    pub fn new_show(outfit: &str, point: &str, duration: f32, instant: bool) -> Self {
        let cfg = saki_assets::OutfitPanelConfig::default();
        Self::from_config(outfit, &cfg, point, duration, instant)
    }

    pub fn move_to(&mut self, point: &str, duration: f32, instant: bool) {
        let y = self.resolve_point_y(point);
        self.point = point.to_string();
        self.visible = true;
        self.fade_target = 1.0;
        self.fade_duration = if instant { 0.0 } else { 0.56 };
        if instant || duration <= 0.005 {
            self.start_y = y;
            self.target_y = y;
            self.current_y = y;
            self.move_elapsed = 0.0;
            self.move_duration = 0.0;
            self.fade_alpha = 1.0;
        } else {
            self.start_y = self.current_y;
            self.target_y = y;
            self.move_elapsed = 0.0;
            self.move_duration = duration;
        }
    }

    pub fn begin_hide(&mut self, duration: f32) {
        self.visible = false;
        self.fade_target = 0.0;
        self.fade_duration = duration.max(0.0);
        if duration <= 0.005 {
            self.fade_alpha = 0.0;
        }
    }

    pub fn tick(&mut self, dt: f32) -> bool {
        if self.move_duration > 0.001 && self.move_elapsed < self.move_duration {
            self.move_elapsed = (self.move_elapsed + dt).min(self.move_duration);
            let t = (self.move_elapsed / self.move_duration).clamp(0.0, 1.0);
            // 近似 cubic-bezier(0.2, 0.76, 0.16, 1)
            let eased = 1.0 - (1.0 - t).powf(2.6);
            self.current_y = self.start_y + (self.target_y - self.start_y) * eased;
        } else {
            self.current_y = self.target_y;
        }
        if self.fade_duration <= 0.005 {
            self.fade_alpha = self.fade_target;
        } else {
            let step = dt / self.fade_duration;
            if self.fade_alpha < self.fade_target {
                self.fade_alpha = (self.fade_alpha + step).min(self.fade_target);
            } else if self.fade_alpha > self.fade_target {
                self.fade_alpha = (self.fade_alpha - step).max(self.fade_target);
            }
        }
        self.visible || self.fade_alpha > 0.002
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SquintPhase {
    Entering,
    Holding { dialogues_remaining: u8 },
    Exiting,
}

fn default_squint_unit() -> f32 {
    1.0
}

/// 持久化眯眼遮罩（0.46s 上下滑入+淡入 -> 维持 1 句对白 -> 0.38s 反向滑出+淡出，换 scene 立即清除）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SquintOverlayState {
    pub phase: SquintPhase,
    pub elapsed: f32,
    pub enter_duration: f32,
    pub exit_duration: f32,
    pub opacity: f32,
    pub feather_px: f32,
    /// 当前尚需保留的对白句数（独立于 phase，避免进入首句对白时打断入场过渡）。
    #[serde(default)]
    pub dialogues_remaining: u8,
    /// 退出动画起始时的滑入进度与透明度，确保中途切句也能从当前状态平滑反向退出。
    #[serde(default = "default_squint_unit")]
    pub exit_start_progress: f32,
    #[serde(default = "default_squint_unit")]
    pub exit_start_alpha: f32,
}

impl SquintOverlayState {
    pub fn enter() -> Self {
        Self {
            phase: SquintPhase::Entering,
            elapsed: 0.0,
            enter_duration: 0.46,
            exit_duration: 0.38,
            opacity: 0.72,
            feather_px: 72.0,
            dialogues_remaining: 1,
            exit_start_progress: 1.0,
            exit_start_alpha: 1.0,
        }
    }

    pub fn tick(&mut self, dt: f32) -> bool {
        match self.phase {
            SquintPhase::Entering => {
                self.elapsed += dt;
                if self.elapsed >= self.enter_duration {
                    self.phase = SquintPhase::Holding {
                        dialogues_remaining: self.dialogues_remaining,
                    };
                    self.elapsed = 0.0;
                }
                true
            }
            SquintPhase::Holding { .. } => true,
            SquintPhase::Exiting => {
                self.elapsed += dt;
                self.elapsed < self.exit_duration
            }
        }
    }

    pub fn on_dialogue_shown(&mut self) {
        if matches!(self.phase, SquintPhase::Exiting) {
            return;
        }
        // `with squint` 紧接的第一句对白只扣减保留句数，绝不跳过 `Entering` 入场过渡。
        if self.dialogues_remaining > 0 {
            self.dialogues_remaining -= 1;
            if matches!(self.phase, SquintPhase::Holding { .. }) {
                self.phase = SquintPhase::Holding {
                    dialogues_remaining: self.dialogues_remaining,
                };
            }
        } else {
            let (cur_prog, cur_alpha) = self.sample();
            self.exit_start_progress = cur_prog;
            self.exit_start_alpha = cur_alpha;
            self.phase = SquintPhase::Exiting;
            self.elapsed = 0.0;
        }
    }

    /// 返回 `(progress 0..1, alpha 0..1)`
    pub fn sample(&self) -> (f32, f32) {
        match self.phase {
            SquintPhase::Entering => {
                let t = (self.elapsed / self.enter_duration.max(0.01)).clamp(0.0, 1.0);
                let prog = apply_warper("easeout_cubic", t);
                let a = apply_warper("easeout_cubic", (t * 1.2).min(1.0));
                (prog, a)
            }
            SquintPhase::Holding { .. } => (1.0, 1.0),
            SquintPhase::Exiting => {
                // 退出为入场的反向：上下羽化黑幕同步向上/向下滑出画面并平滑淡出
                let t = (self.elapsed / self.exit_duration.max(0.01)).clamp(0.0, 1.0);
                let rev_prog = 1.0 - apply_warper("ease_quad", t);
                let rev_alpha = 1.0 - apply_warper("ease_quad", (t * 1.15).min(1.0));
                (
                    (self.exit_start_progress * rev_prog).clamp(0.0, 1.0),
                    (self.exit_start_alpha * rev_alpha).clamp(0.0, 1.0),
                )
            }
        }
    }
}

impl TransitionKind {
    /// 默认 `scene` 转场为 `fade = Fade(0.5, 0.0, 0.5)`。
    pub fn default_scene() -> Self {
        Self::Fade {
            out_time: 0.5,
            hold_time: 0.0,
            in_time: 0.5,
            color: [0.0, 0.0, 0.0, 1.0],
        }
    }

    /// 对齐 `config.hide_transition = "dissolve"`：默认 `hide` 转场为 `Dissolve(0.5)`。
    pub fn default_hide() -> Self {
        Self::Dissolve { duration: 0.5 }
    }

    /// 场景级转场（Fade / Dissolve / Flash）在播放期间阻塞下一条对白弹出，点击或快进可立即打断完成；
    /// 镜头震动与眯眼（Squint / BodyJolt / DialogueShake / Vpunch / Hpunch）与对白同步叠加，不阻塞。
    pub fn is_blocking(&self) -> bool {
        matches!(
            self,
            Self::Dissolve { .. }
                | Self::Fade { .. }
                | Self::Wipe { .. }
                | Self::Blink { .. }
                | Self::Pixel { .. }
                | Self::Flash { .. }
        )
    }

    pub fn total_duration(&self) -> f32 {
        match self {
            Self::Dissolve { duration } => *duration,
            Self::Fade {
                out_time,
                hold_time,
                in_time,
                ..
            } => out_time + hold_time + in_time,
            Self::Wipe { duration } => *duration,
            Self::Blink { duration } => *duration,
            Self::Pixel { duration } => *duration,
            Self::Vpunch | Self::Hpunch => 0.35,
            Self::Squint { duration, .. } => *duration,
            Self::BodyJolt { duration } => *duration,
            Self::DialogueShake { duration } => *duration,
            Self::CgNodWalk { duration } => *duration,
            Self::Flash { duration, .. } => *duration,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveTransition {
    pub kind: TransitionKind,
    pub elapsed: f32,
    pub total_duration: f32,
    /// 转场开始前的旧场景图层快照（用于精确渲染 Fade 前半段淡出与 Dissolve 交叉溶解）。
    #[serde(skip)]
    pub from_layers: Option<BTreeMap<String, Vec<SceneObject>>>,
}

impl ActiveTransition {
    pub fn progress(&self) -> f32 {
        if self.total_duration <= 0.0 {
            1.0
        } else {
            (self.elapsed / self.total_duration).clamp(0.0, 1.0)
        }
    }

    pub fn is_done(&self) -> bool {
        self.elapsed >= self.total_duration
    }
}

/// 静态注册表（从 `.rpy` 的 `image`/`layeredimage`/`transform`、`.sks` 的 `configs/*.sks` 与目录自动扫描构建）。
#[derive(Debug, Clone, Default)]
pub struct DisplayableCatalog {
    pub images: HashMap<String, ImageEntry>,
    pub layered_images: HashMap<String, LayeredImageDecl>,
    pub transforms: HashMap<String, Vec<AtlStmt>>,
    pub tag_transforms: HashMap<String, String>,
    pub parallax_tag_depth: HashMap<String, f32>,
    pub parallax_name_depth: HashMap<String, f32>,
    /// 历史兼容字段：运行时自动扫描背景已统一写入 `images` 与 `sks_assets`，本表仅供旧调用方或单测兼容保留。
    pub auto_backgrounds: HashMap<String, String>,
    pub sks_characters: HashMap<String, SksCharacterDecl>,
    pub sks_poses: HashMap<String, SksPoseDecl>,
    pub sks_animations: HashMap<String, SksAnimationDecl>,
    pub sks_assets: SksAssetIndex,
}

#[derive(Debug, Clone)]
pub struct ImageEntry {
    pub value: Option<Expr>,
    pub atl: Vec<AtlStmt>,
    pub fit_to_viewport: bool,
}

impl DisplayableCatalog {
    pub fn register_builtins(&mut self) {
        self.transforms.insert(
            "left".into(),
            vec![AtlStmt::Properties(vec![
                ("xalign".into(), Expr::Float(0.2)),
                ("yalign".into(), Expr::Float(1.0)),
            ])],
        );
        self.transforms.insert(
            "center".into(),
            vec![AtlStmt::Properties(vec![
                ("xalign".into(), Expr::Float(0.5)),
                ("yalign".into(), Expr::Float(1.0)),
            ])],
        );
        self.transforms.insert(
            "right".into(),
            vec![AtlStmt::Properties(vec![
                ("xalign".into(), Expr::Float(0.8)),
                ("yalign".into(), Expr::Float(1.0)),
            ])],
        );
        self.transforms.insert(
            "truecenter".into(),
            vec![AtlStmt::Properties(vec![
                ("xalign".into(), Expr::Float(0.5)),
                ("yalign".into(), Expr::Float(0.5)),
            ])],
        );
        self.transforms.insert(
            "reset".into(),
            vec![AtlStmt::Properties(vec![
                ("xalign".into(), Expr::Float(0.5)),
                ("yalign".into(), Expr::Float(1.0)),
                ("xoffset".into(), Expr::Float(0.0)),
                ("yoffset".into(), Expr::Float(0.0)),
                ("zoom".into(), Expr::Float(1.0)),
                ("alpha".into(), Expr::Float(1.0)),
            ])],
        );
        self.images.insert(
            "black".into(),
            ImageEntry {
                value: Some(Expr::Str("#000000".into())),
                atl: Vec::new(),
                fit_to_viewport: true,
            },
        );
        self.images.insert(
            "white".into(),
            ImageEntry {
                value: Some(Expr::Str("#ffffff".into())),
                atl: Vec::new(),
                fit_to_viewport: true,
            },
        );
    }

    pub fn resolve_displayable(
        &self,
        tag: &str,
        attrs: &[String],
        ctx: &mut dyn EvalContext,
    ) -> (Vec<ResolvedLayer>, Option<Vec<AtlStmt>>) {
        // 1. 精确 image 名称匹配，如 "bg office" / "cg1" / "black"
        let full_key = if attrs.is_empty() {
            tag.to_string()
        } else {
            format!("{tag} {}", attrs.join(" "))
        };
        if let Some(entry) = self.images.get(&full_key) {
            let layers = self.eval_image_expr(
                entry.value.as_ref(),
                &full_key,
                entry.fit_to_viewport,
                ctx,
            );
            let atl = if entry.atl.is_empty() {
                None
            } else {
                Some(entry.atl.clone())
            };
            return (layers, atl);
        }

        // 2. LayeredImage 增量图层解析
        if let Some(decl) = self.layered_images.get(tag) {
            let layers = self.resolve_layered(decl, attrs, ctx);
            return (layers, None);
        }

        // 3. 历史兼容自动背景映射 (仅当调用方显式填充 `auto_backgrounds` 时生效)
        if !self.auto_backgrounds.is_empty() {
            if tag == "bg" && !attrs.is_empty() {
                let bg_name = attrs.join("_");
                if let Some(path) = self.auto_backgrounds.get(&bg_name) {
                    return (
                        vec![ResolvedLayer {
                            source: LayerSource::Image(path.clone()),
                            blend: BlendMode::Normal,
                            zoom: 1.0,
                            fit_to_viewport: true,
                            crop: None,
                            matrixcolor: MatrixColor::default(),
                        }],
                        None,
                    );
                }
                let bg_space = attrs.join(" ");
                if let Some(path) = self.auto_backgrounds.get(&bg_space) {
                    return (
                        vec![ResolvedLayer {
                            source: LayerSource::Image(path.clone()),
                            blend: BlendMode::Normal,
                            zoom: 1.0,
                            fit_to_viewport: true,
                            crop: None,
                            matrixcolor: MatrixColor::default(),
                        }],
                        None,
                    );
                }
            }

            // 4. 退回按文件名直接尝试
            if let Some(path) = self.auto_backgrounds.get(&full_key.replace(' ', "_")) {
                return (
                    vec![ResolvedLayer {
                        source: LayerSource::Image(path.clone()),
                        blend: BlendMode::Normal,
                        zoom: 1.0,
                        fit_to_viewport: true,
                        crop: None,
                        matrixcolor: MatrixColor::default(),
                    }],
                    None,
                );
            }
        }

        // 4.5. SKS 多层 CG 差分规格优先走完整图层栈（底图 + 差分），防止退化成孤立透明差分层
        if self.is_sks_cg_variant_or_alias_spec(&full_key) {
            let cg_layers = self.resolve_sks_cg_spec(&full_key);
            if !cg_layers.is_empty() {
                return (cg_layers, None);
            }
        }

        // 4.6. SKS 背景资源索引回退（例如 `bamboo` / `home-yuu` / `bg home`，且绝不误返回孤立 CG 差分层）
        if let Some(path) = self
            .sks_assets
            .find_background_strict_or_non_cg_variant(&full_key)
        {
            return (
                vec![ResolvedLayer {
                    source: LayerSource::Image(path.to_string()),
                    blend: BlendMode::Normal,
                    zoom: 1.0,
                    fit_to_viewport: true,
                    crop: None,
                    matrixcolor: MatrixColor::default(),
                }],
                None,
            );
        }

        // 5. 纯色 fallback（例如 `#000000`）
        if let Some(rgba) = parse_hex_color(tag) {
            return (
                vec![ResolvedLayer {
                    source: LayerSource::Solid(rgba),
                    blend: BlendMode::Normal,
                    zoom: 1.0,
                    fit_to_viewport: true,
                    crop: None,
                    matrixcolor: MatrixColor::default(),
                }],
                None,
            );
        }

        (Vec::new(), None)
    }

    fn is_sks_cg_variant_or_alias_spec(&self, full_key: &str) -> bool {
        if self.sks_assets.is_cg_variant_spec(full_key) {
            return true;
        }
        let trimmed = full_key.trim();
        let (head, pose, expr) = split_sks_cg_spec(trimmed);
        if head.is_empty() {
            return false;
        }
        if let Some(decl) = self.sks_characters.get(head).or_else(|| {
            self.sks_characters
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(head))
                .map(|(_, v)| v)
        }) {
            let mut rewritten = decl.resource_id.clone();
            if let Some(p) = pose {
                rewritten.push(' ');
                rewritten.push_str(&p);
            }
            if let Some(e) = expr {
                rewritten.push(' ');
                rewritten.push_str(&e);
            }
            if self.sks_assets.is_cg_variant_spec(&rewritten) {
                return true;
            }
        }
        false
    }

    /// 结合 `sks_characters` 别名表与 `sks_assets` 解析完整 SKS CG 图层栈（底图 + 差分）。
    pub fn resolve_sks_cg_spec(&self, cg_spec: &str) -> Vec<ResolvedLayer> {
        self.sks_assets
            .resolve_cg_spec_with_aliases(cg_spec, &self.sks_characters)
    }

    fn eval_image_expr(
        &self,
        expr: Option<&Expr>,
        fallback_name: &str,
        fit_to_viewport: bool,
        ctx: &mut dyn EvalContext,
    ) -> Vec<ResolvedLayer> {
        let Some(expr) = expr else {
            if let Some(rgba) = parse_hex_color(fallback_name) {
                return vec![ResolvedLayer {
                    source: LayerSource::Solid(rgba),
                    blend: BlendMode::Normal,
                    zoom: 1.0,
                    fit_to_viewport: true,
                    crop: None,
                    matrixcolor: MatrixColor::default(),
                }];
            }
            return Vec::new();
        };

        // 识别 Null() / Solid("#hex") / Movie(play="...") / Transform(inner, xysize=..., crop=..., blend=..., matrixcolor=...)
        if let Expr::Call {
            callee,
            args,
            kwargs,
        } = expr
        {
            if let Expr::Ident(fn_name) = callee.as_ref() {
                if fn_name == "Null" {
                    return Vec::new();
                }
                if fn_name == "Solid" {
                    let color_s = args
                        .first()
                        .and_then(|a| eval_expr(a, ctx).ok())
                        .and_then(|v| match v {
                            Value::Str(s) => Some(s),
                            _ => None,
                        })
                        .unwrap_or_else(|| "#000000".into());
                    let rgba = parse_hex_color(&color_s).unwrap_or([0.0, 0.0, 0.0, 1.0]);
                    return vec![ResolvedLayer {
                        source: LayerSource::Solid(rgba),
                        blend: BlendMode::Normal,
                        zoom: 1.0,
                        fit_to_viewport: true,
                        crop: None,
                        matrixcolor: MatrixColor::default(),
                    }];
                }
                if fn_name == "Movie" {
                    let play_path = kwargs
                        .iter()
                        .find(|(k, _)| k == "play")
                        .map(|(_, v)| v)
                        .or_else(|| args.first())
                        .and_then(|e| eval_expr(e, ctx).ok())
                        .and_then(|v| match v {
                            Value::Str(s) => Some(s),
                            _ => None,
                        });
                    if let Some(p) = play_path {
                        return vec![ResolvedLayer {
                            source: LayerSource::Video(p),
                            blend: BlendMode::Normal,
                            zoom: 1.0,
                            fit_to_viewport,
                            crop: None,
                            matrixcolor: MatrixColor::default(),
                        }];
                    }
                }
                if fn_name == "Transform" {
                    let mut layers = self.eval_image_expr(args.first(), fallback_name, fit_to_viewport, ctx);
                    let mut has_xysize = false;
                    let mut crop_rect: Option<[f32; 4]> = None;
                    let mut is_multiply = false;
                    let mut mc = MatrixColor::default();
                    let mut has_mc = false;
                    let mut zoom_mul = 1.0f32;
                    for (k, v_expr) in kwargs {
                        match k.as_str() {
                            "xysize" => {
                                has_xysize = true;
                            }
                            "crop" => {
                                if let Ok(Value::List(items)) = eval_expr(v_expr, ctx) {
                                    if items.len() >= 4 {
                                        crop_rect = Some([
                                            items[0].as_f64().unwrap_or(0.0) as f32,
                                            items[1].as_f64().unwrap_or(0.0) as f32,
                                            items[2].as_f64().unwrap_or(0.0) as f32,
                                            items[3].as_f64().unwrap_or(0.0) as f32,
                                        ]);
                                    }
                                }
                            }
                            "blend" => {
                                if let Ok(Value::Str(s)) = eval_expr(v_expr, ctx) {
                                    if s.eq_ignore_ascii_case("multiply") {
                                        is_multiply = true;
                                    }
                                }
                            }
                            "gl_blend_func" => {
                                is_multiply = true;
                            }
                            "matrixcolor" => {
                                if let Ok(Value::Str(s)) = eval_expr(v_expr, ctx) {
                                    mc = parse_matrixcolor_tag(&s);
                                    has_mc = true;
                                }
                            }
                            "zoom" => {
                                if let Ok(v) = eval_expr(v_expr, ctx) {
                                    if let Some(f) = v.as_f64() {
                                        zoom_mul *= f as f32;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    for layer in &mut layers {
                        if has_xysize {
                            layer.fit_to_viewport = true;
                        }
                        if let Some(cr) = crop_rect {
                            layer.crop = Some(cr);
                        }
                        if is_multiply {
                            layer.blend = BlendMode::Multiply;
                        }
                        if has_mc {
                            layer.matrixcolor = combine_matrixcolor(&layer.matrixcolor, &mc);
                        }
                        layer.zoom *= zoom_mul;
                    }
                    return layers;
                }
            }
        }

        if let Ok(Value::Str(s)) = eval_expr(expr, ctx) {
            if let Some(rgba) = parse_hex_color(&s) {
                return vec![ResolvedLayer {
                    source: LayerSource::Solid(rgba),
                    blend: BlendMode::Normal,
                    zoom: 1.0,
                    fit_to_viewport: true,
                    crop: None,
                    matrixcolor: MatrixColor::default(),
                }];
            }
            return vec![ResolvedLayer {
                source: LayerSource::Image(s),
                blend: BlendMode::Normal,
                zoom: 1.0,
                fit_to_viewport,
                crop: None,
                matrixcolor: MatrixColor::default(),
            }];
        }
        Vec::new()
    }

    fn resolve_layered(
        &self,
        decl: &LayeredImageDecl,
        active_attrs: &[String],
        ctx: &mut dyn EvalContext,
    ) -> Vec<ResolvedLayer> {
        let base_zoom = decl
            .zoom
            .as_ref()
            .and_then(|z| eval_expr(z, ctx).ok())
            .and_then(|v| v.as_f64())
            .unwrap_or(1.0) as f32;

        // 先收集每个 group 选中的有效属性集合（用于 if_all / if_any / if_not 判断）
        let mut effective: Vec<String> = Vec::new();
        for g in &decl.groups {
            let mut chosen: Option<&str> = None;
            for a in active_attrs {
                if g.attributes.iter().any(|ga| ga.name == *a) {
                    chosen = Some(a.as_str());
                }
            }
            if chosen.is_none() {
                if let Some(def) = g.attributes.iter().find(|ga| ga.is_default) {
                    chosen = Some(def.name.as_str());
                }
            }
            if let Some(c) = chosen {
                if !effective.iter().any(|e| e == c) {
                    effective.push(c.to_string());
                }
            }
        }
        for a in active_attrs {
            if !effective.contains(a) {
                effective.push(a.clone());
            }
        }

        let matches_cond = |if_all: &[String], if_any: &[String], if_not: &[String]| -> bool {
            if !if_all.iter().all(|req| effective.contains(req)) {
                return false;
            }
            if !if_any.is_empty() && !if_any.iter().any(|req| effective.contains(req)) {
                return false;
            }
            if if_not.iter().any(|forbid| effective.contains(forbid)) {
                return false;
            }
            true
        };

        let mut layers = Vec::new();
        for expr in &decl.always {
            for mut layer in self.eval_image_expr(Some(expr), "", false, ctx) {
                if let LayerSource::Image(ref path) = layer.source {
                    if path.contains("multiply") || path.contains("shadow") {
                        layer.blend = BlendMode::Multiply;
                    }
                }
                layer.zoom *= base_zoom;
                layers.push(layer);
            }
        }

        for g in &decl.groups {
            // 必须同时匹配属性名与 if_all/if_any/if_not 条件（否则 group lighting 里多个同名 attribute dusk 会只命中最后一条！）
            let chosen_attr = g
                .attributes
                .iter()
                .rev()
                .find(|ga| {
                    active_attrs.contains(&ga.name)
                        && matches_cond(&ga.if_all, &ga.if_any, &ga.if_not)
                })
                .or_else(|| {
                    g.attributes
                        .iter()
                        .find(|ga| ga.is_default && matches_cond(&ga.if_all, &ga.if_any, &ga.if_not))
                });
            if let Some(attr) = chosen_attr {
                if let Some(disp) = &attr.displayable {
                    for mut layer in self.eval_image_expr(Some(disp), "", false, ctx) {
                        if g.name.contains("shadow") || g.name.contains("lighting") {
                            layer.blend = BlendMode::Multiply;
                        } else if let LayerSource::Image(ref path) = layer.source {
                            if path.contains("multiply") {
                                layer.blend = BlendMode::Multiply;
                            }
                        }
                        layer.zoom *= base_zoom;
                        layers.push(layer);
                    }
                }
            }
        }

        for attr in &decl.standalone_attrs {
            let active = active_attrs.contains(&attr.name) || attr.is_default;
            if active && matches_cond(&attr.if_all, &attr.if_any, &attr.if_not) {
                if let Some(disp) = &attr.displayable {
                    for mut layer in self.eval_image_expr(Some(disp), "", false, ctx) {
                        layer.zoom *= base_zoom;
                        layers.push(layer);
                    }
                }
            }
        }

        layers
    }

    pub fn merge_layered_attributes(
        &self,
        tag: &str,
        existing: &[String],
        incoming: &[String],
    ) -> Vec<String> {
        let mut result = existing.to_vec();
        let decl = self.layered_images.get(tag);
        for raw in incoming {
            if let Some(neg) = raw.strip_prefix('-') {
                result.retain(|a| a != neg);
                continue;
            }
            if let Some(decl) = decl {
                // 如果 incoming 属于某个 group，剔除该 group 的旧属性
                for g in &decl.groups {
                    if g.attributes.iter().any(|ga| ga.name == *raw) {
                        result.retain(|old| !g.attributes.iter().any(|ga| ga.name == *old));
                    }
                }
            }
            if !result.contains(raw) {
                result.push(raw.clone());
            }
        }
        result
    }
}

/// SKS `canvas` / `api canvas.play` 结构化项目画布状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScriptCanvasState {
    pub id: String,
    pub duration: f32,
    pub elapsed: f32,
    pub wait: bool,
    pub clear_on_end: bool,
    pub revision: u64,
}

fn default_transition_speed_multiplier() -> f32 {
    1.0
}

pub const DEFAULT_CG_DIFF_DISSOLVE_DURATION: f32 = 0.45;

fn default_cg_diff_dissolve_duration() -> f32 {
    DEFAULT_CG_DIFF_DISSOLVE_DURATION
}

fn default_scene_canvas_size() -> [f32; 2] {
    [VIRTUAL_WIDTH, VIRTUAL_HEIGHT]
}

/// 隐藏 UI 退出后的舞台镜头平滑复位动画状态（260ms `easeOutCubic`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraResetAnim {
    pub from_zoom: f32,
    pub from_pan: [f32; 2],
    pub elapsed: f32,
    pub duration: f32,
}

/// 隐藏 UI 舞台拖拽松手后的惯性滑行状态（逻辑画布 `px/s`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraFlingState {
    pub velocity: [f32; 2],
}

/// 镜头非单位变换判定阈值。
const CAMERA_TRANSFORM_EPS: f32 = 0.001;
/// 退出隐藏 UI 后镜头平滑复位时长（秒，对齐原引擎 260ms `easeOutCubic`）。
pub const CAMERA_RESET_ANIM_DURATION: f32 = 0.26;
/// 拖拽松手触发惯性滑行的最小速度阈值（逻辑 `px/s`）。
pub const CAMERA_FLING_MIN_START_SPEED: f32 = 50.0;
/// 惯性滑行停止速度阈值（逻辑 `px/s`）。
pub const CAMERA_FLING_STOP_SPEED: f32 = 10.0;
/// 惯性滑行指数阻尼衰减率（每秒）。
const CAMERA_FLING_DECAY_RATE: f32 = 5.5;

/// 完整可序列化场景状态（进存档与回滚快照）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SceneState {
    pub layers: BTreeMap<String, Vec<SceneObject>>,
    pub active_transition: Option<ActiveTransition>,
    /// 本轮 `scene`/`show`/`hide` 尚未触发 `with`（或默认转场）前的旧图层快照。
    #[serde(skip)]
    pub pending_transition_from: Option<BTreeMap<String, Vec<SceneObject>>>,
    pub mouse_parallax_enabled: bool,
    pub mouse_norm: [f32; 2],
    pub mouse_target: [f32; 2],
    pub camera_zoom: f32,
    pub camera_pan: [f32; 2],
    /// 退出隐藏 UI 后的 260ms 平滑复位动画（不进存档）。
    #[serde(skip)]
    pub camera_reset_anim: Option<CameraResetAnim>,
    /// 隐藏 UI 舞台拖拽松手后的惯性滑行状态（不进存档）。
    #[serde(skip)]
    pub camera_fling: Option<CameraFlingState>,
    pub next_zorder: i32,
    /// 自动场景光照（`dusk` / `night` / `None`，复刻 `auto_lighting.rpy`）
    #[serde(default)]
    pub current_scene_lighting: Option<String>,
    /// 图层级变换（来自 `show layer master at ...`）
    #[serde(default)]
    pub layer_transforms: BTreeMap<String, (TransformState, Option<AtlRunner>)>,
    /// 后期叠层视频滤镜（`cinematic_video_show/hide/clear`）
    #[serde(default)]
    pub cinematic_video: Option<CinematicVideoState>,
    /// 角色服饰/特写条（`character_panel_show/hide`）
    #[serde(default)]
    pub outfit_panel: Option<OutfitPanelState>,
    /// 通用羽化眯眼遮罩（`squint`）
    #[serde(default)]
    pub squint_overlay: Option<SquintOverlayState>,
    /// SKS `fx` 场景滤镜（`dreamy`/`blur`/`nostalgic`/`snowmosaic`）
    #[serde(default)]
    pub scene_filter: Option<SceneFilterState>,
    /// SKS `anime` 全屏 WebP 动图叠加层
    #[serde(default)]
    pub anime_overlay: Option<AnimeOverlayState>,
    /// SKS `shake` 场景/背景震动状态
    #[serde(default)]
    pub shake_state: Option<ShakeState>,
    /// SKS `canvas` / `api canvas.play` 当前激活的项目画布状态
    #[serde(default)]
    pub active_canvas: Option<ScriptCanvasState>,
    /// 递增画布修订号，确保同一画布重播时外层可感知重启
    #[serde(default)]
    canvas_revision: u64,
    /// 递增 `anime` 修订号，确保同一 `anime` 视频重播时宿主层感知重启
    #[serde(default)]
    anime_nonce: u64,
    /// 项目级自定义转场别名映射（`旧转场名 -> 通用转场名`，由 `ProjectConfig.transition_aliases` 注入）
    #[serde(skip)]
    pub transition_aliases: BTreeMap<String, String>,
    /// 项目级默认场景转场名称（如 `"pixel"` / `"fade"` / `"diss"`；`None` 走引擎默认 `TransitionKind::default_scene()`）。
    #[serde(default)]
    pub default_transition: Option<String>,
    /// 场景转场播放速度倍率（默认 `1.0`；`> 1.0` 加快，`< 1.0` 放慢）。
    #[serde(default = "default_transition_speed_multiplier")]
    pub transition_speed_multiplier: f32,
    /// 同 CG 切换差分时的非阻塞局部溶解时长（秒；默认 `0.45`，`0.0` 表示禁用局部溶图）。
    #[serde(default = "default_cg_diff_dissolve_duration")]
    pub cg_diff_dissolve_duration: f32,
    /// 虚拟逻辑画布尺寸 `[width, height]`（默认 `[1280.0, 720.0]`；供 `poses.sks`/`animation.sks` 与自动站位换算）。
    #[serde(default = "default_scene_canvas_size")]
    pub virtual_canvas_size: [f32; 2],
    /// 可选画中画舞台视口 `[x, y, w, h]`（虚拟画布坐标；`None` 表示整幅虚拟画布）。
    #[serde(default)]
    pub stage_viewport: Option<[f32; 4]>,
    /// 项目级自动光照规则与滤镜参数（运行时由 `ProjectConfig.auto_lighting` 注入）。
    #[serde(skip)]
    pub auto_lighting_config: Option<AutoLightingConfig>,
}

impl Default for SceneState {
    fn default() -> Self {
        let mut layers = BTreeMap::new();
        layers.insert("master".into(), Vec::new());
        Self {
            layers,
            active_transition: None,
            pending_transition_from: None,
            mouse_parallax_enabled: true,
            mouse_norm: [0.0, 0.0],
            mouse_target: [0.0, 0.0],
            camera_zoom: 1.0,
            camera_pan: [0.0, 0.0],
            camera_reset_anim: None,
            camera_fling: None,
            next_zorder: 1,
            current_scene_lighting: None,
            layer_transforms: BTreeMap::new(),
            cinematic_video: None,
            outfit_panel: None,
            squint_overlay: None,
            scene_filter: None,
            anime_overlay: None,
            shake_state: None,
            active_canvas: None,
            canvas_revision: 0,
            anime_nonce: 0,
            transition_aliases: BTreeMap::new(),
            default_transition: None,
            transition_speed_multiplier: default_transition_speed_multiplier(),
            cg_diff_dissolve_duration: default_cg_diff_dissolve_duration(),
            virtual_canvas_size: default_scene_canvas_size(),
            stage_viewport: None,
            auto_lighting_config: None,
        }
    }
}

impl SceneState {
    pub fn capture_transition_snapshot_if_needed(&mut self) {
        if self.pending_transition_from.is_none() {
            self.pending_transition_from = Some(self.layers.clone());
        }
    }

    pub fn clear_pending_transition_snapshot(&mut self) {
        self.pending_transition_from = None;
    }

    pub fn finish_transition(&mut self) {
        self.active_transition = None;
        self.pending_transition_from = None;
    }

    /// 配置项目级默认转场名称（如 `Some("pixel".into())`；传 `None` 或空串恢复引擎默认）。
    pub fn set_default_transition(&mut self, name: Option<String>) {
        self.default_transition = name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
    }

    /// 按 `default_transition` 与 `transition_aliases` 解析当前项目默认场景转场。
    pub fn resolve_default_scene_transition(&self) -> Option<TransitionKind> {
        if let Some(name) = self.default_transition.as_deref() {
            parse_sks_transition_with_aliases(name, &self.transition_aliases)
        } else {
            Some(TransitionKind::default_scene())
        }
    }

    /// 配置场景转场播放速度倍率（有效正值；默认 `1.0`）。
    pub fn set_transition_speed_multiplier(&mut self, multiplier: f32) {
        if multiplier.is_finite() && multiplier > 0.0 {
            self.transition_speed_multiplier = multiplier.clamp(0.05, 32.0);
        }
    }

    /// 配置同 CG 切换差分时的非阻塞局部溶解时长（秒；传 `None` 恢复默认 `0.45`，传 `0.0` 禁用）。
    pub fn set_cg_diff_dissolve_duration(&mut self, secs: Option<f32>) {
        self.cg_diff_dissolve_duration = match secs {
            Some(v) if v.is_finite() => v.clamp(0.0, 5.0),
            _ => DEFAULT_CG_DIFF_DISSOLVE_DURATION,
        };
    }

    /// 配置虚拟画布逻辑尺寸（默认 `[1280.0, 720.0]`；忽略非正值）。
    pub fn set_virtual_canvas_size(&mut self, width: f32, height: f32) {
        if width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0 {
            self.virtual_canvas_size = [width, height];
        }
    }

    /// 配置可选画中画舞台视口 `[x, y, w, h]`（虚拟画布坐标）。
    pub fn set_stage_viewport(&mut self, viewport: Option<[f32; 4]>) {
        self.stage_viewport = viewport.filter(|vp| {
            vp.iter().all(|v| v.is_finite()) && vp[2] > 0.0 && vp[3] > 0.0
        });
    }

    /// 注入项目级自动光照配置（`ProjectConfig.auto_lighting`）。
    pub fn set_auto_lighting_config(&mut self, config: Option<AutoLightingConfig>) {
        self.auto_lighting_config = config;
    }

    /// 是否开启了自动光照且允许对角色立绘施加渲染期色彩矩阵滤镜。
    pub fn uses_auto_lighting_matrix(&self) -> bool {
        self.auto_lighting_config
            .as_ref()
            .is_some_and(|c| c.enabled && c.apply_matrix_filter)
    }

    /// 将当前场景光照名称解析为对应的渲染期 `MatrixColor`（默认沿用《夜航船》精确正片叠底色值 `#F9DCD2` / `#C7CFE7`）。
    pub fn resolve_auto_lighting_matrixcolor(&self, lighting: Option<&str>) -> MatrixColor {
        let Some(raw_key) = lighting.map(str::trim).filter(|s| !s.is_empty()) else {
            return MatrixColor::default();
        };
        let key_lower = raw_key.to_ascii_lowercase();
        if matches!(key_lower.as_str(), "none" | "day" | "lighting_none") {
            return MatrixColor::default();
        }
        if let Some(cfg) = self.auto_lighting_config.as_ref() {
            if let Some(spec) = cfg
                .filters
                .get(raw_key)
                .or_else(|| {
                    cfg.filters
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(raw_key))
                        .map(|(_, v)| v)
                })
            {
                return matrixcolor_from_auto_lighting_spec(spec);
            }
        }
        default_nightboat_matrixcolor(&key_lower)
    }

    fn should_apply_auto_lighting_to_object(
        &self,
        obj: &SceneObject,
        catalog: &DisplayableCatalog,
    ) -> bool {
        if !self.uses_auto_lighting_matrix() || obj.is_scene_bg || obj.is_cg {
            return false;
        }
        let has_lighting_group = catalog
            .layered_images
            .get(&obj.tag)
            .is_some_and(|d| d.groups.iter().any(|g| g.name == "lighting"));
        if has_lighting_group {
            return false;
        }
        let Some(cfg) = self.auto_lighting_config.as_ref() else {
            return false;
        };
        let keys = object_lighting_identity_keys(obj);
        if cfg
            .exclude_tags
            .iter()
            .any(|ex| keys.iter().any(|k| k.eq_ignore_ascii_case(ex.trim())))
        {
            return false;
        }
        if !cfg.target_tags.is_empty()
            && !cfg
                .target_tags
                .iter()
                .any(|tg| keys.iter().any(|k| k.eq_ignore_ascii_case(tg.trim())))
        {
            return false;
        }
        true
    }

    /// 刷新指定图层全部在场对象的 `auto_lighting_mc`（用于 `dev_set_background`、`show bg` 原位切图与旧存档迁移）。
    pub fn refresh_auto_lighting_on_layer(&mut self, layer: &str, catalog: &DisplayableCatalog) {
        let mc = if self.uses_auto_lighting_matrix() {
            self.resolve_auto_lighting_matrixcolor(self.current_scene_lighting.as_deref())
        } else {
            MatrixColor::default()
        };
        let mut flags = Vec::new();
        if let Some(objs) = self.layers.get(layer) {
            flags.extend(
                objs.iter()
                    .map(|o| self.should_apply_auto_lighting_to_object(o, catalog)),
            );
        }
        if let Some(objs) = self.layers.get_mut(layer) {
            for (o, apply) in objs.iter_mut().zip(flags) {
                o.auto_lighting_mc = if apply {
                    mc.clone()
                } else {
                    MatrixColor::default()
                };
            }
        }
    }

    /// 返回当前生效的背景舞台逻辑尺寸 `[w, h]`（若配置了 `stage_viewport` 则取其宽高，否则取 `virtual_canvas_size`）。
    pub fn active_stage_size(&self) -> [f32; 2] {
        if let Some([_, _, w, h]) = self.stage_viewport {
            if w > 0.0 && h > 0.0 {
                return [w, h];
            }
        }
        self.virtual_canvas_size
    }

    /// 按槽位名/角色名/资源 ID 设置单个在场角色立绘的纯色剪影蒙版（如 `stage.mask target=slot:heroine color=#FF66CC`）。
    /// 返回是否命中至少一个对象。
    pub fn set_silhouette_color(&mut self, target: &str, color: [f32; 4]) -> bool {
        self.apply_silhouette_color_inner(target, Some(color), None)
    }

    /// 按槽位名/角色名/资源 ID 清除单个在场角色立绘的纯色剪影蒙版（如 `stage.mask.clear target=slot:heroine`）。
    /// 返回是否命中至少一个对象。
    pub fn clear_silhouette_color(&mut self, target: &str) -> bool {
        self.apply_silhouette_color_inner(target, None, None)
    }

    /// 结合 `DisplayableCatalog`（支持 `characters.sks` 别名到槽位解析）设置或清除在场角色剪影蒙版。
    pub fn set_sks_silhouette_color(
        &mut self,
        target: &str,
        color: Option<[f32; 4]>,
        catalog: &DisplayableCatalog,
    ) -> bool {
        self.apply_silhouette_color_inner(target, color, Some(catalog))
    }

    fn apply_silhouette_color_inner(
        &mut self,
        raw_target: &str,
        color: Option<[f32; 4]>,
        catalog: Option<&DisplayableCatalog>,
    ) -> bool {
        let trimmed = raw_target.trim();
        if trimmed.is_empty() {
            return false;
        }
        let (has_slot_prefix, norm_target) = if let Some(rest) = trimmed
            .strip_prefix("slot:")
            .or_else(|| trimmed.strip_prefix("SLOT:"))
        {
            (true, rest.trim())
        } else {
            (false, trimmed)
        };
        if norm_target.is_empty() {
            return false;
        }

        let (resolved_slot, resolved_res) = if let Some(cat) = catalog {
            let (slot, res, _, _, _) = resolve_sks_char_target(norm_target, &cat.sks_characters);
            (Some(slot), Some(res))
        } else {
            (None, None)
        };

        let Some(objs) = self.layers.get_mut("master") else {
            return false;
        };

        // 1. 优先精确匹配槽位 / 标签（避免 `slot:heroine_shadow_1` 误伤共享 `resource_id="heroine"` 的其他槽位）
        let mut matched = false;
        for obj in objs.iter_mut() {
            if obj.is_scene_bg || obj.is_cg {
                continue;
            }
            let key = obj.alias.as_deref().unwrap_or(obj.tag.as_str());
            let slot_hit = key.eq_ignore_ascii_case(norm_target)
                || key.eq_ignore_ascii_case(trimmed)
                || (!has_slot_prefix
                    && resolved_slot
                        .as_deref()
                        .is_some_and(|s| key.eq_ignore_ascii_case(s)));
            if slot_hit {
                obj.set_silhouette_color(color);
                matched = true;
            }
        }
        if matched || has_slot_prefix {
            return matched;
        }

        // 2. 非显式 `slot:` 目标且未命中槽位名时，回退按 `sks_resource_id` 匹配
        for obj in objs.iter_mut() {
            if obj.is_scene_bg || obj.is_cg {
                continue;
            }
            let res_hit = obj.sks_resource_id.as_deref().is_some_and(|r| {
                r.eq_ignore_ascii_case(norm_target)
                    || resolved_res
                        .as_deref()
                        .is_some_and(|rr| r.eq_ignore_ascii_case(rr))
            });
            if res_hit {
                obj.set_silhouette_color(color);
                matched = true;
            }
        }
        matched
    }

    /// 将所有图层对象收束至当前静态终态，用于生成存档/回滚稳态快照。
    pub fn settle_for_snapshot(&mut self) {
        self.active_transition = None;
        self.pending_transition_from = None;
        self.snap_camera_reset();
        let mut empty_ctx = saki_script::MapEvalContext::default();
        for objs in self.layers.values_mut() {
            let before_len = objs.len();
            objs.retain(|o| !o.hiding);
            if objs.len() != before_len {
                relayout_auto_positions_for_canvas(objs, self.virtual_canvas_size);
            }
            for o in objs.iter_mut() {
                if let Some(tween) = o.pose_tween.take() {
                    apply_pose_geometry(&mut o.transform, &tween.to);
                }
                if let Some(tween) = o.opacity_tween.take() {
                    o.transform.alpha = tween.to;
                }
                o.previous_layers = None;
                o.local_dissolve_elapsed = 0.0;
                o.local_dissolve_duration = 0.0;
                if let Some(mut runner) = o.atl.take() {
                    let is_infinite = runner
                        .program
                        .iter()
                        .any(|s| matches!(s, AtlStmt::Repeat(None)));
                    if is_infinite {
                        if let Some(base) = &o.base_transform {
                            apply_pose_geometry(&mut o.transform, base);
                        }
                        runner.pc = 0;
                        runner.elapsed = 0.0;
                        runner.duration = 0.0;
                        runner.start_state = None;
                        runner.end_state = None;
                        o.atl = Some(runner);
                    } else {
                        for _ in 0..16 {
                            if runner.finished || runner.program.is_empty() {
                                break;
                            }
                            runner.tick(10.0, &mut o.transform, &mut empty_ctx);
                        }
                    }
                }
            }
        }
    }

    /// 返回当前场景是否存在仍在运行的立绘/对象 ATL 动画或补间（用于工作台暂停态下的动画实时预览）。
    pub fn has_active_atl(&self) -> bool {
        self.layers.values().any(|objs| {
            objs.iter().any(|o| {
                o.atl.as_ref().is_some_and(|r| !r.finished)
                    || o.pose_tween.is_some()
                    || o.opacity_tween.is_some()
            })
        })
    }

    /// 在同背景回滚时，为前后角色与同 CG 差分叠加局部溶解与站位/姿态补间过渡。
    pub fn apply_rollback_character_transitions(&mut self, live_prev: &SceneState) {
        if self.current_sks_scene_info().2 != live_prev.current_sks_scene_info().2 {
            return;
        }
        let Some(prev_objs) = live_prev.layers.get("master") else {
            return;
        };
        let cg_rollback_dur = self.cg_diff_dissolve_duration.min(0.35);
        let Some(cur_objs) = self.layers.get_mut("master") else {
            return;
        };
        for o in cur_objs.iter_mut() {
            if o.is_cg {
                if cg_rollback_dur > 0.001 {
                    if let Some(old) = prev_objs.iter().find(|p| {
                        p.is_cg
                            && !p.hiding
                            && (p.tag == o.tag
                                || (o.sks_resource_id.is_some()
                                    && p.sks_resource_id == o.sks_resource_id))
                    }) {
                        if old.layers != o.layers {
                            o.previous_layers = Some(old.layers.clone());
                            o.local_dissolve_elapsed = 0.0;
                            o.local_dissolve_duration = cg_rollback_dur;
                        }
                    }
                }
                continue;
            }
            if o.is_scene_bg {
                continue;
            }
            let Some(old) = prev_objs
                .iter()
                .find(|p| !p.is_scene_bg && !p.is_cg && !p.hiding && p.tag == o.tag)
            else {
                continue;
            };
            if old.layers != o.layers {
                o.previous_layers = Some(old.layers.clone());
                o.local_dissolve_elapsed = 0.0;
                o.local_dissolve_duration = 0.25;
            }
            if transforms_pose_differ(&old.transform, &o.transform) {
                let target_alpha = o.transform.alpha;
                o.pose_tween = Some(PoseTween {
                    from: old.transform.clone(),
                    to: o.transform.clone(),
                    elapsed: 0.0,
                    duration: 0.25,
                });
                o.transform = old.transform.clone();
                if (old.transform.alpha - target_alpha).abs() > 1e-4 {
                    o.opacity_tween = Some(OpacityTween {
                        from: old.transform.alpha,
                        to: target_alpha,
                        elapsed: 0.0,
                        duration: 0.25,
                    });
                }
            }
        }
    }

    pub fn on_dialogue_shown(&mut self) {
        if let Some(sq) = self.squint_overlay.as_mut() {
            sq.on_dialogue_shown();
        }
    }

    pub fn clear_in_game_effects(&mut self) {
        self.cinematic_video = None;
        self.outfit_panel = None;
        self.squint_overlay = None;
        self.scene_filter = None;
        self.anime_overlay = None;
        self.shake_state = None;
        self.active_canvas = None;
    }

    pub fn apply_show_layer(
        &mut self,
        layer: &str,
        at: &[Expr],
        inline_atl: &[AtlStmt],
        catalog: &DisplayableCatalog,
        ctx: &mut dyn EvalContext,
    ) {
        let mut transform = TransformState::scene_default();
        let mut combined_atl: Vec<AtlStmt> = Vec::new();
        for at_expr in at {
            if let Expr::Ident(tf_name) = at_expr {
                if let Some(tf_atl) = catalog.transforms.get(tf_name) {
                    combined_atl.extend(tf_atl.clone());
                }
            }
        }
        if !inline_atl.is_empty() {
            combined_atl.extend(inline_atl.iter().cloned());
        }
        let mut runner = if combined_atl.is_empty() {
            None
        } else {
            let mut r = AtlRunner::new(combined_atl);
            r.tick(0.0, &mut transform, ctx);
            Some(r)
        };
        if runner.as_ref().is_some_and(|r| r.finished) {
            runner = None;
        }
        self.layer_transforms
            .insert(layer.to_string(), (transform, runner));
    }

    pub fn apply_scene(
        &mut self,
        imspec: Option<&ImageSpec>,
        layer: Option<&str>,
        inline_atl: &[AtlStmt],
        catalog: &DisplayableCatalog,
        ctx: &mut dyn EvalContext,
    ) {
        self.capture_transition_snapshot_if_needed();
        self.squint_overlay = None;
        if matches!(
            self.active_transition.as_ref().map(|t| &t.kind),
            Some(TransitionKind::Squint { .. })
        ) {
            self.active_transition = None;
        }
        let layer_name = layer
            .or_else(|| imspec.and_then(|s| s.onlayer.as_deref()))
            .unwrap_or("master")
            .to_string();
        if layer_name == "master" {
            self.current_scene_lighting = None;
        }
        self.layers.insert(layer_name.clone(), Vec::new());
        if let Some(spec) = imspec {
            self.apply_show_inner(spec, &layer_name, inline_atl, true, catalog, ctx);
        }
    }

    pub fn apply_show(
        &mut self,
        imspec: &ImageSpec,
        inline_atl: &[AtlStmt],
        catalog: &DisplayableCatalog,
        ctx: &mut dyn EvalContext,
    ) {
        self.capture_transition_snapshot_if_needed();
        let layer_name = imspec.onlayer.as_deref().unwrap_or("master").to_string();
        self.apply_show_inner(imspec, &layer_name, inline_atl, false, catalog, ctx);
    }

    fn apply_show_inner(
        &mut self,
        imspec: &ImageSpec,
        layer_name: &str,
        inline_atl: &[AtlStmt],
        is_scene_bg: bool,
        catalog: &DisplayableCatalog,
        ctx: &mut dyn EvalContext,
    ) {
        if imspec.name.is_empty() {
            return;
        }
        let tag = imspec.name[0].clone();
        if tag == "bg" {
            self.current_scene_lighting = derive_scene_lighting(&imspec.name);
        }
        let mut incoming_attrs = imspec.name[1..].to_vec();
        // 自动光照（`auto_lighting.rpy`）：仅当该 layeredimage 定义了 lighting 组时才注入，避免影响无 lighting 组的普通立绘
        let has_lighting_group = catalog
            .layered_images
            .get(&tag)
            .is_some_and(|d| d.groups.iter().any(|g| g.name == "lighting"));
        if has_lighting_group {
            let has_manual = incoming_attrs.iter().any(|a| {
                !a.starts_with('-') && matches!(a.as_str(), "dusk" | "night" | "lighting_none")
            });
            if !has_manual {
                let target = self
                    .current_scene_lighting
                    .clone()
                    .unwrap_or_else(|| "lighting_none".into());
                incoming_attrs.retain(|a| {
                    !matches!(
                        a.trim_start_matches('-'),
                        "dusk" | "night" | "lighting_none"
                    )
                });
                incoming_attrs.push(target);
            }
        }
        let key_tag = imspec.alias.clone().unwrap_or_else(|| tag.clone());

        let objs = self.layers.entry(layer_name.to_string()).or_default();
        let existing_idx = objs.iter().position(|o| {
            o.alias.as_deref().unwrap_or(o.tag.as_str()) == key_tag.as_str()
        });

        let merged_attrs = if let Some(idx) = existing_idx {
            if catalog.layered_images.contains_key(&tag) {
                catalog.merge_layered_attributes(&tag, &objs[idx].attributes, &incoming_attrs)
            } else if incoming_attrs.is_empty() {
                objs[idx].attributes.clone()
            } else {
                incoming_attrs
            }
        } else {
            incoming_attrs
        };

        let (layers, def_atl) = catalog.resolve_displayable(&tag, &merged_attrs, ctx);

        let tag_tf_atl = catalog
            .tag_transforms
            .get(&tag)
            .and_then(|tf_name| catalog.transforms.get(tf_name));
        let tag_tf_sets_zoom = tag_tf_atl.is_some_and(|stmts| atl_sets_zoom(stmts));
        let all_at_builtin_align = !imspec.at.is_empty()
            && imspec.at.iter().all(|e| {
                matches!(
                    e,
                    Expr::Ident(n) if matches!(n.as_str(), "left" | "center" | "right" | "truecenter")
                )
            });

        // 1. 先解析基准变换（来自粘滞旧基态、`tag_transform` 或显式 `at`），严格遵循 Ren'Py 嵌套变换语义：
        //    - 无 `at` 且已在场：沿用对象基准变换（确保内联 ATL 如 `show heroine cat:\n zoom 1.0\n ease 0.2 zoom 1.2`
        //      以 `pose`/`pose_close` 的基准缩放相乘，而不是覆写成 1.0/1.2 撑爆屏幕！）
        //    - 显式 `at left/center/right` 且角色注册了带缩放的 `tag_transform`（如角色的 `pose`）：
        //      先应用 `tag_transform` 保留默认缩放与纵轴锚点，再仅覆盖水平站位 `xcenter`。
        let mut transform: TransformState;
        let base_transform: TransformState;
        let mut base_atl: Vec<AtlStmt> = Vec::new();
        if let Some(d_atl) = def_atl {
            base_atl.extend(d_atl);
        }

        if imspec.at.is_empty() {
            if let Some(idx) = existing_idx {
                let prev_base = objs[idx]
                    .base_transform
                    .clone()
                    .unwrap_or_else(|| objs[idx].transform.clone());
                if inline_atl.is_empty() {
                    // 纯换表情/差分：完整保留粘滞变换（含正在进行的或上次定格的 transform）
                    transform = objs[idx].transform.clone();
                    base_transform = prev_base;
                } else {
                    // 叠加内联 ATL：以基准变换为底，再按乘法合成内联 `zoom`
                    transform = prev_base.clone();
                    base_transform = prev_base;
                }
            } else {
                transform = if is_scene_bg {
                    TransformState::scene_default()
                } else {
                    TransformState::default()
                };
                if let Some(tf_atl) = tag_tf_atl {
                    base_atl.extend(tf_atl.clone());
                }
                if !inline_atl.is_empty() && !base_atl.is_empty() {
                    let mut pre = AtlRunner::new(std::mem::take(&mut base_atl));
                    pre.tick(0.0, &mut transform, ctx);
                }
                base_transform = transform.clone();
            }
        } else {
            transform = if is_scene_bg {
                TransformState::scene_default()
            } else {
                TransformState::default()
            };
            if all_at_builtin_align && tag_tf_sets_zoom {
                if let Some(tf_atl) = tag_tf_atl {
                    base_atl.extend(tf_atl.clone());
                }
                for at_expr in &imspec.at {
                    if let Expr::Ident(pos_name) = at_expr {
                        let x_frac = match pos_name.as_str() {
                            "left" => 0.25,
                            "right" => 0.75,
                            _ => 0.5,
                        };
                        base_atl.push(AtlStmt::Properties(vec![(
                            "xcenter".into(),
                            Expr::Float(x_frac),
                        )]));
                    }
                }
            } else {
                for at_expr in &imspec.at {
                    if let Expr::Ident(tf_name) = at_expr {
                        if let Some(tf_atl) = catalog.transforms.get(tf_name) {
                            base_atl.extend(tf_atl.clone());
                        }
                    }
                }
            }
            if !inline_atl.is_empty() && !base_atl.is_empty() {
                let mut pre = AtlRunner::new(std::mem::take(&mut base_atl));
                pre.tick(0.0, &mut transform, ctx);
            }
            base_transform = transform.clone();
        }

        // 2. 合并最终 ATL 序列：若有内联 ATL，对其中的 `zoom` 乘以基准缩放系数（Ren'Py 嵌套 Transform 语义）
        let mut combined_atl = base_atl;
        if !inline_atl.is_empty() {
            combined_atl.extend(scale_atl_zoom(inline_atl, base_transform.zoom));
        }

        let mut runner = if combined_atl.is_empty() {
            None
        } else {
            let mut r = AtlRunner::new(combined_atl);
            // 立即执行首帧同步属性设置（dt=0）
            r.tick(0.0, &mut transform, ctx);
            Some(r)
        };
        if runner.as_ref().is_some_and(|r| r.finished) {
            runner = None;
        }
        // 首次出场或显式 `at` 且无内联 ATL 时，首帧同步属性设置完毕后的状态才是基准变换（如 `pose` 的 `zoom=0.4`）
        let final_base_transform = if inline_atl.is_empty()
            && (existing_idx.is_none() || !imspec.at.is_empty())
        {
            transform.clone()
        } else {
            base_transform
        };

        let full_name = if merged_attrs.is_empty() {
            tag.clone()
        } else {
            format!("{tag} {}", merged_attrs.join(" "))
        };
        let parallax_depth = catalog
            .parallax_name_depth
            .get(&full_name)
            .or_else(|| catalog.parallax_tag_depth.get(&tag))
            .copied()
            .unwrap_or(if is_scene_bg { 0.45 } else { 1.0 });

        let explicit_zorder = imspec
            .zorder
            .as_ref()
            .and_then(|z| eval_expr(z, ctx).ok())
            .and_then(|v| v.as_i64())
            .map(|i| i as i32);

        let zorder = explicit_zorder.unwrap_or_else(|| {
            if is_scene_bg {
                0
            } else {
                self.next_zorder += 1;
                self.next_zorder
            }
        });

        let replaced_transform = !imspec.at.is_empty() || !inline_atl.is_empty();
        if let Some(idx) = existing_idx {
            let prev_layers = objs[idx].layers.clone();
            objs[idx].attributes = merged_attrs;
            objs[idx].previous_layers = Some(prev_layers);
            objs[idx].local_dissolve_elapsed = 0.0;
            objs[idx].local_dissolve_duration = 0.16;
            objs[idx].layers = layers;
            objs[idx].transform = transform;
            objs[idx].base_transform = Some(final_base_transform);
            if replaced_transform || runner.is_some() {
                objs[idx].atl = runner;
            }
            objs[idx].hiding = false;
            objs[idx].parallax_depth = parallax_depth;
            if let Some(z) = explicit_zorder {
                objs[idx].zorder = z;
                objs.sort_by_key(|o| o.zorder);
            }
        } else {
            let obj = SceneObject {
                tag: tag.clone(),
                alias: imspec.alias.clone(),
                attributes: merged_attrs,
                layers,
                transform,
                base_transform: Some(final_base_transform),
                atl: runner,
                zorder,
                is_scene_bg,
                parallax_depth,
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
            objs.push(obj);
            objs.sort_by_key(|o| o.zorder);
        }

        let updated_bg_path = if tag == "bg" {
            self.layers
                .get(layer_name)
                .and_then(|v| v.iter().find(|o| o.tag == "bg"))
                .and_then(|o| o.first_image_path().map(str::to_string))
        } else {
            None
        };
        if tag == "bg" {
            let joined = imspec.name.join(" ");
            self.current_scene_lighting = derive_scene_lighting_with_config(
                &joined,
                updated_bg_path.as_deref(),
                self.auto_lighting_config.as_ref(),
            );
            if self.uses_auto_lighting_matrix() {
                self.refresh_auto_lighting_on_layer(layer_name, catalog);
            }
        } else {
            let lighting_mc = self.resolve_auto_lighting_matrixcolor(self.current_scene_lighting.as_deref());
            let target_idx = self.layers.get(layer_name).and_then(|v| {
                v.iter().position(|o| o.alias.as_deref().unwrap_or(o.tag.as_str()) == key_tag.as_str())
            });
            if let Some(i) = target_idx {
                let apply = self
                    .layers
                    .get(layer_name)
                    .and_then(|v| v.get(i))
                    .is_some_and(|o| self.should_apply_auto_lighting_to_object(o, catalog));
                if let Some(o) = self.layers.get_mut(layer_name).and_then(|v| v.get_mut(i)) {
                    o.auto_lighting_mc = if apply { lighting_mc } else { MatrixColor::default() };
                }
            }
        }
    }

    /// SKS `scene` 命令：支持 `#hex`、单背景、多图层 `[l1,l2]`、`an`/`repeat`，切场清场并同步清空滤镜。
    pub fn apply_sks_scene(
        &mut self,
        background: &str,
        extra_layers: &[String],
        animation: Option<&str>,
        repeat_count: Option<i32>,
        catalog: &DisplayableCatalog,
        ctx: &mut dyn EvalContext,
    ) {
        self.capture_transition_snapshot_if_needed();
        self.squint_overlay = None;
        self.scene_filter = None;
        self.current_scene_lighting = None;
        let mut new_objs = Vec::new();
        let mut primary_bg_name: Option<String> = None;
        let mut primary_bg_asset_path: Option<String> = None;

        let specs: Vec<&str> = if extra_layers.is_empty() {
            vec![background]
        } else {
            extra_layers.iter().map(String::as_str).collect()
        };

        for (layer_idx, raw_spec) in specs.into_iter().enumerate() {
            let (name_only, params_part) = match raw_spec.split_once(':') {
                Some((n, p)) => (n.trim(), Some(p.trim())),
                None => (raw_spec.trim(), None),
            };
            if name_only.is_empty() {
                continue;
            }
            let has_layer_params = params_part.is_some_and(|p| !p.is_empty());
            let fit_to_viewport = !has_layer_params;

            let resolved_layers = if let Some(rgba) = parse_hex_color(name_only) {
                vec![ResolvedLayer {
                    source: LayerSource::Solid(rgba),
                    blend: BlendMode::Normal,
                    zoom: 1.0,
                    fit_to_viewport,
                    crop: None,
                    matrixcolor: MatrixColor::default(),
                }]
            } else if let Some(path) = catalog.sks_assets.find_background(name_only) {
                if layer_idx == 0 {
                    primary_bg_asset_path = Some(path.to_string());
                }
                vec![ResolvedLayer {
                    source: LayerSource::Image(path.to_string()),
                    blend: BlendMode::Normal,
                    zoom: 1.0,
                    fit_to_viewport,
                    crop: None,
                    matrixcolor: MatrixColor::default(),
                }]
            } else {
                // 兼容在混合工程里引用 RPY 定义的 `image bg ...`
                let parts: Vec<String> = name_only.split_whitespace().map(str::to_string).collect();
                if let Some((tag, attrs)) = parts.split_first() {
                    let (mut ls, _) = catalog.resolve_displayable(tag, attrs, ctx);
                    for l in &mut ls {
                        l.fit_to_viewport = fit_to_viewport;
                    }
                    if layer_idx == 0 && primary_bg_asset_path.is_none() {
                        primary_bg_asset_path = ls.iter().find_map(|l| match &l.source {
                            LayerSource::Image(p) if !p.is_empty() => Some(p.clone()),
                            _ => None,
                        });
                    }
                    ls
                } else {
                    Vec::new()
                }
            };
            if layer_idx == 0 {
                primary_bg_name = Some(name_only.to_string());
            }

            let mut transform = TransformState::scene_default();
            let mut parallax_depth = 0.22f32;
            if let Some(params) = params_part.filter(|p| !p.is_empty()) {
                transform.viewport_height_scale = Some(1.0);
                for tok in params.split_whitespace() {
                    let Some((k, v)) = tok.split_once('=') else {
                        continue;
                    };
                    let Ok(val) = v.trim().parse::<f32>() else {
                        continue;
                    };
                    match k.trim().to_ascii_lowercase().as_str() {
                        "left" => {
                            transform.xpos = PosCoord::Fraction(val);
                            transform.xanchor = PosCoord::Fraction(0.0);
                        }
                        "right" => {
                            transform.xpos = PosCoord::Fraction(1.0 - val);
                            transform.xanchor = PosCoord::Fraction(1.0);
                        }
                        "top" => {
                            transform.ypos = PosCoord::Fraction(val);
                            transform.yanchor = PosCoord::Fraction(0.0);
                        }
                        "bottom" => {
                            transform.ypos = PosCoord::Fraction(1.0 - val);
                            transform.yanchor = PosCoord::Fraction(1.0);
                        }
                        "zoom" | "scale" if val > 0.0 => {
                            transform.zoom = val;
                        }
                        "height" if val > 0.0 => {
                            transform.viewport_height_scale = Some(val);
                        }
                        "width" if val > 0.0 => {
                            transform.xzoom = val;
                        }
                        "parallax" => {
                            parallax_depth = val;
                        }
                        _ => {}
                    }
                }
            }

            let base_transform = transform.clone();
            let stage_size = self.active_stage_size();
            let runner = animation
                .and_then(|an_name| catalog.sks_animations.get(an_name))
                .map(|anim| {
                    let atl = sks_animation_to_atl_with_canvas(
                        &base_transform,
                        anim,
                        repeat_count,
                        stage_size,
                    );
                    let mut r = AtlRunner::new(atl);
                    r.tick(0.0, &mut transform, ctx);
                    r
                })
                .filter(|r| !r.finished);

            new_objs.push(SceneObject {
                tag: if layer_idx == 0 {
                    "bg".into()
                } else {
                    format!("bg_layer_{layer_idx}")
                },
                alias: None,
                attributes: vec![name_only.to_string()],
                layers: resolved_layers,
                transform,
                base_transform: Some(base_transform),
                atl: runner,
                zorder: layer_idx as i32,
                is_scene_bg: true,
                parallax_depth,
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
            });
        }

        self.current_scene_lighting = primary_bg_name.as_deref().and_then(|name| {
            derive_scene_lighting_with_config(
                name,
                primary_bg_asset_path.as_deref(),
                self.auto_lighting_config.as_ref(),
            )
        });
        self.layers.insert("master".into(), new_objs);
    }

    /// 返回当前 `master` 图层是否存在背景、是否存在 CG，以及规范化后的主背景标识 `(has_bg, has_cg, bg_name)`。
    pub fn current_sks_scene_info(&self) -> (bool, bool, Option<String>) {
        let Some(objs) = self.layers.get("master") else {
            return (false, false, None);
        };
        inspect_sks_layers_info(objs)
    }

    /// 返回当前视觉帧应展示的 `master` 图层切片：
    /// 当存在活跃转场且处于旧场景展示阶段（`render_old_scene_only == true`）且保留了 `from_layers` 时返回旧图层，
    /// 否则返回当前 `layers["master"]`。
    pub fn visual_master_layers(&self) -> Option<&[SceneObject]> {
        if self.transition_effects().render_old_scene_only {
            if let Some(tr) = &self.active_transition {
                if let Some(from) = &tr.from_layers {
                    return from.get("master").map(Vec::as_slice);
                }
                return None;
            }
        }
        self.layers.get("master").map(Vec::as_slice)
    }

    /// 判断当前 `master` 图层是否为需要 25.5:9 画中画裁剪的普通非 CG 背景图场景。
    pub fn has_pip_stage_background(&self) -> bool {
        self.layers
            .get("master")
            .is_some_and(|objs| layers_have_pip_stage_background(objs))
    }

    /// SKS `show` 命令或角色对白行内隐式立绘更新：支持 `characters.sks` 别名、`slot:`、`poses.sks`、`anchor=auto` 智能分布与两层差分保留。
    #[allow(clippy::too_many_arguments)]
    pub fn apply_sks_show(
        &mut self,
        character: &str,
        pose: Option<&str>,
        expression: Option<&str>,
        position: Option<&str>,
        animation: Option<&str>,
        repeat_count: Option<i32>,
        catalog: &DisplayableCatalog,
        ctx: &mut dyn EvalContext,
    ) {
        self.capture_transition_snapshot_if_needed();
        let (slot_tag, resource_id, def_pose_id, def_anim, def_anim_rep) =
            resolve_sks_char_target(character, &catalog.sks_characters);
        if resource_id.eq_ignore_ascii_case("narrator") {
            return;
        }

        let has_explicit_slot = catalog
            .sks_characters
            .get(character)
            .and_then(|d| d.slot_id.as_ref())
            .is_some()
            || catalog
                .sks_characters
                .values()
                .any(|d| d.resource_id == resource_id && d.slot_id.as_deref() == Some(slot_tag.as_str()));
        let objs = self.layers.entry("master".into()).or_default();
        let existing_idx = objs
            .iter()
            .position(|o| {
                o.alias.as_deref().unwrap_or(o.tag.as_str()) == slot_tag.as_str() && !o.is_scene_bg
            })
            .or_else(|| {
                if has_explicit_slot {
                    None
                } else {
                    objs.iter().position(|o| {
                        !o.is_scene_bg
                            && !o.is_cg
                            && o.sks_resource_id.as_deref() == Some(resource_id.as_str())
                    })
                }
            });

        // 保留既有 pose 与第二层差分（当仅修改第一层时）；若目标姿势配置为 `no_expression` 则剥离旧第一层表情
        let prev_pose = existing_idx.and_then(|i| objs[i].sks_pose.as_deref());
        let prev_expr = existing_idx.and_then(|i| objs[i].sks_expression.as_deref());
        let final_pose = pose.map(str::to_string).or_else(|| prev_pose.map(str::to_string));
        let effective_pose_str = final_pose.as_deref().unwrap_or("pose1");
        let active_pose_rule = catalog
            .sks_assets
            .pose_rule_for(&resource_id, effective_pose_str);
        let final_expr = if let Some(rule) = active_pose_rule.filter(|r| r.no_expression) {
            if !rule.allow_overlays {
                None
            } else {
                merge_sks_expression(prev_expr, expression).and_then(|raw| {
                    let parsed = CharacterExpressionLayers::parse(&raw);
                    let kept: Vec<String> = parsed
                        .layers
                        .into_iter()
                        .filter(|l| l.level >= 2)
                        .map(|l| format!("{}{}", "-".repeat(l.level), l.name))
                        .collect();
                    if kept.is_empty() {
                        None
                    } else {
                        Some(kept.join(" "))
                    }
                })
            }
        } else {
            merge_sks_expression(prev_expr, expression)
        };

        let layers = catalog.sks_assets.resolve_character_layers(
            &resource_id,
            final_pose.as_deref(),
            final_expr.as_deref(),
        );

        let canvas_size = self.virtual_canvas_size;
        let pose_id = position.or(def_pose_id.as_deref());
        let fallback_default_pose_id = || -> Option<String> {
            def_pose_id.clone().or_else(|| {
                if catalog.sks_poses.contains_key("auto_pose") {
                    Some("auto_pose".to_string())
                } else if catalog.sks_poses.contains_key("pose") {
                    Some("pose".to_string())
                } else {
                    None
                }
            })
        };
        let active_existing_idx = existing_idx.filter(|&i| !objs[i].hiding);
        let resolved_pose_id: Option<String> = if let Some(p) = position {
            Some(p.to_string())
        } else if let Some(idx) = active_existing_idx {
            objs[idx]
                .sks_pose_id
                .clone()
                .or_else(fallback_default_pose_id)
        } else {
            fallback_default_pose_id()
        };
        let (mut transform, mut auto_position) = if let Some(pid) = pose_id {
            if let Some(pdecl) = catalog.sks_poses.get(pid) {
                sks_pose_to_transform_for_canvas(pdecl, canvas_size)
            } else {
                (TransformState::default(), false)
            }
        } else if let Some(idx) = active_existing_idx {
            (
                objs[idx]
                    .base_transform
                    .clone()
                    .unwrap_or_else(|| objs[idx].transform.clone()),
                objs[idx].auto_position,
            )
        } else if let Some(auto_p) = catalog
            .sks_poses
            .get("auto_pose")
            .or_else(|| catalog.sks_poses.get("pose"))
        {
            sks_pose_to_transform_for_canvas(auto_p, canvas_size)
        } else {
            let mut tf = TransformState::default();
            tf.viewport_height_scale = Some(0.0);
            (tf, true)
        };

        // 仅当显式指定了新 position 或首次出场（或隐藏复活）时更新基准位置；否则继承在场未隐藏角色的旧基准
        if position.is_none() {
            if let Some(idx) = active_existing_idx {
                if let Some(base) = objs[idx].base_transform.clone() {
                    transform = base;
                    auto_position = objs[idx].auto_position;
                }
            }
        }

        // 在场未隐藏的角色切换站位/表情/动画时保留既有剪影蒙版（确保 `silhouette_unmask` 在 `at pose` 上平滑去蒙版）
        if let Some(idx) = existing_idx {
            if !objs[idx].hiding {
                transform.silhouette_color = objs[idx].transform.silhouette_color;
                transform.mask_reveal = objs[idx].transform.mask_reveal;
            } else {
                transform.silhouette_color = None;
                transform.mask_reveal = 0.0;
            }
        }

        let base_transform = transform;
        let eff_anim = animation.or(def_anim.as_deref());
        let eff_rep = repeat_count.or(def_anim_rep);

        if let Some(idx) = existing_idx {
            let old_tf = objs[idx].transform.clone();
            let prev_layers = objs[idx].layers.clone();
            let was_hiding = objs[idx].hiding;
            let had_opacity_tween = objs[idx].opacity_tween.is_some();
            let target_key = objs[idx]
                .alias
                .as_deref()
                .unwrap_or(objs[idx].tag.as_str())
                .to_string();

            if layers != prev_layers {
                objs[idx].previous_layers = Some(prev_layers);
                objs[idx].local_dissolve_elapsed = 0.0;
                objs[idx].local_dissolve_duration = 0.30;
            }
            objs[idx].layers = layers;
            objs[idx].hiding = false;
            objs[idx].auto_position = auto_position;
            objs[idx].base_transform = Some(base_transform);
            objs[idx].pose_tween = None;
            objs[idx].atl = None;
            objs[idx].sks_resource_id = Some(resource_id);
            objs[idx].sks_pose = final_pose;
            objs[idx].sks_expression = final_expr;
            objs[idx].sks_pose_id = resolved_pose_id;
            objs[idx].auto_lighting_mc = MatrixColor::default();

            let relayout_behavior = if was_hiding {
                RelayoutTargetBehavior::SnapTransform(&target_key)
            } else {
                RelayoutTargetBehavior::UpdateBaseOnly(&target_key)
            };
            relayout_auto_positions_for_canvas_with_behavior(objs, canvas_size, relayout_behavior);

            let final_base = objs[idx]
                .base_transform
                .clone()
                .unwrap_or_else(|| objs[idx].transform.clone());
            let mut transform = final_base.clone();

            let pose_changed = transforms_pose_differ_for_canvas(&old_tf, &final_base, canvas_size);
            let resolved_anim = eff_anim.and_then(|an_name| catalog.sks_animations.get(an_name));
            // 动画本身带有非零几何起点预设（如 xcenter+0.20 滑移、scale+0.40 缩回）时，
            // 由动画自身完整接管从预设起点到目标基准态的过渡，不能先挂隐式 pose_tween 再推迟 atl，
            // 否则会出现先滑到目标位、0.30s 后又闪回动画起点重播一次的双重位移 bug。
            let anim_has_geom_preset = resolved_anim.is_some_and(sks_animation_has_geometry_preset);
            let use_pose_tween = pose_changed && !was_hiding && !anim_has_geom_preset;

            let runner = resolved_anim.and_then(|anim| {
                let atl = sks_animation_to_atl_with_canvas(
                    &final_base,
                    anim,
                    eff_rep,
                    canvas_size,
                );
                if atl.is_empty() {
                    return None;
                }
                let mut r = AtlRunner::new(atl);
                if !use_pose_tween {
                    r.tick(0.0, &mut transform, ctx);
                }
                (!r.finished).then_some(r)
            });

            let target_alpha = if use_pose_tween {
                final_base.alpha
            } else {
                transform.alpha
            };
            if use_pose_tween {
                objs[idx].pose_tween = Some(PoseTween {
                    from: old_tf.clone(),
                    to: final_base,
                    elapsed: 0.0,
                    duration: 0.30,
                });
                objs[idx].transform = old_tf.clone();
            } else {
                objs[idx].transform = transform;
                if was_hiding || had_opacity_tween {
                    objs[idx].transform.alpha = old_tf.alpha;
                }
                objs[idx].pose_tween = None;
            }
            if was_hiding {
                objs[idx].opacity_tween = Some(OpacityTween {
                    from: old_tf.alpha,
                    to: target_alpha,
                    elapsed: 0.0,
                    duration: 0.30,
                });
                objs[idx].transform.alpha = old_tf.alpha;
            }
            objs[idx].atl = runner;
        } else {
            self.next_zorder += 1;
            let zorder = self.next_zorder;
            objs.push(SceneObject {
                tag: slot_tag.clone(),
                alias: None,
                attributes: Vec::new(),
                layers,
                transform: base_transform.clone(),
                base_transform: Some(base_transform),
                atl: None,
                zorder,
                is_scene_bg: false,
                parallax_depth: 0.65,
                previous_layers: None,
                local_dissolve_elapsed: 0.0,
                local_dissolve_duration: 0.0,
                hiding: false,
                auto_position,
                is_cg: false,
                sks_resource_id: Some(resource_id),
                sks_pose: final_pose,
                sks_expression: final_expr,
                sks_pose_id: resolved_pose_id,
                pose_tween: None,
                opacity_tween: None,
                auto_lighting_mc: MatrixColor::default(),
            });
            objs.sort_by_key(|o| o.zorder);

            relayout_auto_positions_for_canvas_with_behavior(
                objs,
                canvas_size,
                RelayoutTargetBehavior::SnapTransform(&slot_tag),
            );

            if let Some(new_idx) = objs
                .iter()
                .position(|o| o.zorder == zorder && o.tag == slot_tag)
            {
                let final_base = objs[new_idx]
                    .base_transform
                    .clone()
                    .unwrap_or_else(|| objs[new_idx].transform.clone());
                let mut transform = final_base.clone();
                let runner = eff_anim
                    .and_then(|an_name| catalog.sks_animations.get(an_name))
                    .and_then(|anim| {
                        let atl = sks_animation_to_atl_with_canvas(
                            &final_base,
                            anim,
                            eff_rep,
                            canvas_size,
                        );
                        if atl.is_empty() {
                            return None;
                        }
                        let mut r = AtlRunner::new(atl);
                        r.tick(0.0, &mut transform, ctx);
                        (!r.finished).then_some(r)
                    });
                let target_alpha = transform.alpha;
                transform.alpha = 0.0;
                objs[new_idx].transform = transform;
                objs[new_idx].atl = runner;
                objs[new_idx].opacity_tween = Some(OpacityTween {
                    from: 0.0,
                    to: target_alpha,
                    elapsed: 0.0,
                    duration: 0.30,
                });
            }
        }

        if self.uses_auto_lighting_matrix() {
            let lighting_mc =
                self.resolve_auto_lighting_matrixcolor(self.current_scene_lighting.as_deref());
            let target_idx = self
                .layers
                .get("master")
                .and_then(|v| v.iter().position(|o| o.tag == slot_tag));
            if let Some(i) = target_idx {
                let apply = self
                    .layers
                    .get("master")
                    .and_then(|v| v.get(i))
                    .is_some_and(|o| self.should_apply_auto_lighting_to_object(o, catalog));
                if let Some(o) = self.layers.get_mut("master").and_then(|v| v.get_mut(i)) {
                    o.auto_lighting_mc = if apply {
                        lighting_mc
                    } else {
                        MatrixColor::default()
                    };
                }
            }
        }
    }

    /// SKS `cg` 命令：全屏铺满 CG 展示与差分切换，清除先前普通 CG 槽位并支持动画与转场。
    #[allow(clippy::too_many_arguments)]
    pub fn apply_sks_cg(
        &mut self,
        character: &str,
        pose: Option<&str>,
        expression: Option<&str>,
        position: Option<&str>,
        animation: Option<&str>,
        repeat_count: Option<i32>,
        catalog: &DisplayableCatalog,
        ctx: &mut dyn EvalContext,
    ) {
        self.capture_transition_snapshot_if_needed();
        let (_, resource_id, _, _, _) =
            resolve_sks_char_target(character, &catalog.sks_characters);
        let objs = self.layers.entry("master".into()).or_default();
        let existing_cg_idx = objs.iter().position(|o| o.is_cg);

        let same_cg = existing_cg_idx.is_some_and(|i| {
            objs[i].sks_resource_id.as_deref() == Some(resource_id.as_str())
                || objs[i].tag == character
        });
        let prev_pose = if same_cg {
            existing_cg_idx.and_then(|i| objs[i].sks_pose.as_deref())
        } else {
            None
        };
        let prev_expr = if same_cg {
            existing_cg_idx.and_then(|i| objs[i].sks_expression.as_deref())
        } else {
            None
        };
        let final_pose = pose.map(str::to_string).or_else(|| prev_pose.map(str::to_string));
        let final_expr = merge_sks_expression(prev_expr, expression);

        let layers = catalog.sks_assets.resolve_cg_layers(
            &resource_id,
            final_pose.as_deref(),
            final_expr.as_deref(),
        );

        let canvas_size = self.virtual_canvas_size;
        let mut transform = if let Some(pid) = position {
            catalog
                .sks_poses
                .get(pid)
                .map(|p| sks_pose_to_transform_for_canvas(p, canvas_size).0)
                .unwrap_or_else(TransformState::scene_default)
        } else {
            TransformState::scene_default()
        };
        let base_transform = transform.clone();
        let runner = animation
            .and_then(|an_name| catalog.sks_animations.get(an_name))
            .map(|anim| {
                let atl = sks_animation_to_atl_with_canvas(
                    &base_transform,
                    anim,
                    repeat_count,
                    canvas_size,
                );
                let mut r = AtlRunner::new(atl);
                r.tick(0.0, &mut transform, ctx);
                r
            })
            .filter(|r| !r.finished);

        if let Some(idx) = existing_cg_idx {
            let prev_layers = objs[idx].layers.clone();
            objs[idx].tag = character.to_string();
            // 仅同 CG 切不同差分且启用了局部溶解时挂接平滑溶图；跨不同 CG 由 VM 触发全局 Dissolve，避免双重溶解
            if same_cg && layers != prev_layers && self.cg_diff_dissolve_duration > 0.001 {
                objs[idx].previous_layers = Some(prev_layers);
                objs[idx].local_dissolve_elapsed = 0.0;
                objs[idx].local_dissolve_duration = self.cg_diff_dissolve_duration;
            } else {
                objs[idx].previous_layers = None;
                objs[idx].local_dissolve_elapsed = 0.0;
                objs[idx].local_dissolve_duration = 0.0;
            }
            objs[idx].layers = layers;
            objs[idx].transform = transform;
            objs[idx].base_transform = Some(base_transform);
            objs[idx].atl = runner;
            objs[idx].sks_resource_id = Some(resource_id);
            objs[idx].sks_pose = final_pose;
            objs[idx].sks_expression = final_expr;
        } else {
            // 新 CG 出现时清除旧立绘（与 SakiEngine CG 独占前景语义一致）
            objs.retain(|o| o.is_scene_bg);
            self.next_zorder += 1;
            let zorder = self.next_zorder;
            objs.push(SceneObject {
                tag: character.to_string(),
                alias: None,
                attributes: Vec::new(),
                layers,
                transform,
                base_transform: Some(base_transform),
                atl: runner,
                zorder,
                is_scene_bg: true,
                parallax_depth: 0.22,
                previous_layers: None,
                local_dissolve_elapsed: 0.0,
                local_dissolve_duration: 0.0,
                hiding: false,
                auto_position: false,
                is_cg: true,
                sks_resource_id: Some(resource_id),
                sks_pose: final_pose,
                sks_expression: final_expr,
                sks_pose_id: None,
                pose_tween: None,
                opacity_tween: None,
                auto_lighting_mc: MatrixColor::default(),
            });
            objs.sort_by_key(|o| o.zorder);
        }
    }

    /// SKS `hide <char> [immediate]`：按角色别名或槽位移除立绘/CG 并重排自动站位；
    /// 若目标名匹配当前激活的 `active_canvas`（如 `hide memory_veil`），同步清除画布。
    pub fn apply_sks_hide(
        &mut self,
        character: &str,
        immediate: bool,
        catalog: &DisplayableCatalog,
    ) {
        self.capture_transition_snapshot_if_needed();
        if self
            .active_canvas
            .as_ref()
            .is_some_and(|c| c.id.eq_ignore_ascii_case(character.trim()))
        {
            self.active_canvas = None;
        }
        let (slot_tag, resource_id, _, _, _) =
            resolve_sks_char_target(character, &catalog.sks_characters);
        let has_explicit_slot = catalog
            .sks_characters
            .get(character)
            .and_then(|d| d.slot_id.as_ref())
            .is_some();
        let canvas_size = self.virtual_canvas_size;
        if let Some(objs) = self.layers.get_mut("master") {
            let matches_target = |o: &SceneObject| -> bool {
                if character.eq_ignore_ascii_case("cg") {
                    o.is_cg
                } else {
                    let key = o.alias.as_deref().unwrap_or(o.tag.as_str());
                    key == slot_tag.as_str()
                        || key == character
                        || (!has_explicit_slot
                            && o.sks_resource_id.as_deref() == Some(resource_id.as_str()))
                }
            };
            if immediate {
                objs.retain(|o| !matches_target(o));
                relayout_auto_positions_for_canvas(objs, canvas_size);
            } else {
                for obj in objs.iter_mut() {
                    if matches_target(obj) && !obj.hiding {
                        obj.hiding = true;
                        obj.opacity_tween = Some(OpacityTween {
                            from: obj.transform.alpha,
                            to: 0.0,
                            elapsed: 0.0,
                            duration: 0.25,
                        });
                    }
                }
            }
        }
    }

    pub fn apply_sks_fx(&mut self, filter_str: &str) {
        let trimmed = filter_str.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("clear")
        {
            self.scene_filter = None;
        } else {
            self.scene_filter = SceneFilterState::parse(trimmed);
        }
    }

    pub fn apply_sks_shake(
        &mut self,
        duration: Option<f64>,
        intensity: Option<f64>,
        target: Option<&str>,
    ) {
        self.shake_state = Some(ShakeState {
            duration: duration.unwrap_or(0.5).max(0.05) as f32,
            elapsed: 0.0,
            intensity: intensity.unwrap_or(8.0).max(0.5) as f32,
            target: target.unwrap_or("background").to_ascii_lowercase(),
        });
    }

    pub fn apply_sks_anime(
        &mut self,
        name: &str,
        looping: bool,
        keep: bool,
        timer: Option<f64>,
        catalog: &DisplayableCatalog,
    ) {
        let path = catalog
            .sks_assets
            .find_anime(name)
            .map(str::to_string)
            .unwrap_or_else(|| format!("images/{name}.webp"));
        let is_video = sks_scene::is_video_path(&path);
        self.anime_nonce = self.anime_nonce.wrapping_add(1).max(1);
        self.anime_overlay = Some(AnimeOverlayState {
            name: name.to_string(),
            path,
            is_video,
            looping,
            keep,
            elapsed: 0.0,
            timer: timer.map(|t| t as f32),
            finished: false,
            nonce: self.anime_nonce,
        });
    }

    pub fn stop_sks_anime(&mut self) {
        self.anime_overlay = None;
    }

    pub fn start_script_canvas(
        &mut self,
        id: impl Into<String>,
        duration: f32,
        wait: bool,
        clear_on_end: bool,
    ) {
        let id_str = id.into();
        if id_str.trim().is_empty() {
            self.active_canvas = None;
            return;
        }
        self.canvas_revision = self.canvas_revision.saturating_add(1);
        self.active_canvas = Some(ScriptCanvasState {
            id: id_str,
            duration: duration.max(0.0),
            elapsed: 0.0,
            wait,
            clear_on_end,
            revision: self.canvas_revision,
        });
    }

    pub fn clear_script_canvas(&mut self) {
        self.active_canvas = None;
    }

    pub fn finish_script_canvas(&mut self) {
        if let Some(canvas) = self.active_canvas.as_mut() {
            if canvas.clear_on_end {
                self.active_canvas = None;
            } else {
                canvas.elapsed = canvas.duration;
                canvas.wait = false;
            }
        }
    }

    pub fn apply_sks_canvas(&mut self, id: Option<&str>) {
        match id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(cid) => self.start_script_canvas(cid, 0.0, false, false),
            None => self.clear_script_canvas(),
        }
    }

    pub fn apply_hide(&mut self, name: &[String], layer: Option<&str>) {
        let Some(tag) = name.first() else { return };
        self.capture_transition_snapshot_if_needed();
        let layer_name = layer.unwrap_or("master");
        if let Some(objs) = self.layers.get_mut(layer_name) {
            objs.retain(|o| o.alias.as_deref().unwrap_or(o.tag.as_str()) != tag.as_str());
        }
    }

    pub fn trigger_transition(&mut self, kind: TransitionKind) -> bool {
        if let TransitionKind::Squint { duration, .. } = kind {
            let mut sq = SquintOverlayState::enter();
            if duration > 0.01 {
                sq.enter_duration = duration;
            }
            self.squint_overlay = Some(sq);
            self.pending_transition_from = None;
            return false;
        }
        let blocking = kind.is_blocking();
        let total_duration = kind.total_duration().max(0.01);
        let from_layers = self
            .pending_transition_from
            .take()
            .or_else(|| Some(self.layers.clone()));
        self.active_transition = Some(ActiveTransition {
            kind,
            elapsed: 0.0,
            total_duration,
            from_layers,
        });
        blocking
    }

    /// 解析并触发 `with` 转场表达式；返回是否为需要等待结束的阻塞型场景转场。
    pub fn trigger_with(&mut self, expr: &Expr, ctx: &mut dyn EvalContext) -> bool {
        if let Some(kind) = parse_transition_expr_with_aliases(expr, ctx, &self.transition_aliases)
        {
            self.trigger_transition(kind)
        } else {
            self.pending_transition_from = None;
            false
        }
    }

    pub fn set_mouse_position(&mut self, norm_x: f32, norm_y: f32) {
        self.mouse_target = [norm_x.clamp(-1.0, 1.0), norm_y.clamp(-1.0, 1.0)];
    }

    /// 严格钳制左上角仿射平移偏移，确保任意缩放倍率下舞台边缘均不出现黑边，
    /// 且 `zoom <= 1.0` 时平移恒归 `[0.0, 0.0]`。
    pub fn clamp_camera_pan(
        pan: [f32; 2],
        zoom: f32,
        canvas_w: f32,
        canvas_h: f32,
    ) -> [f32; 2] {
        if !zoom.is_finite() || zoom <= 1.0001 {
            return [0.0, 0.0];
        }
        let cw = if canvas_w.is_finite() && canvas_w > 0.0 {
            canvas_w
        } else {
            VIRTUAL_WIDTH
        };
        let ch = if canvas_h.is_finite() && canvas_h > 0.0 {
            canvas_h
        } else {
            VIRTUAL_HEIGHT
        };
        let min_x = (cw * (1.0 - zoom)).min(0.0);
        let min_y = (ch * (1.0 - zoom)).min(0.0);
        let px = if pan[0].is_finite() { pan[0] } else { 0.0 };
        let py = if pan[1].is_finite() { pan[1] } else { 0.0 };
        [px.clamp(min_x, 0.0), py.clamp(min_y, 0.0)]
    }

    /// 是否存在非单位镜头变换（含复位动画尚未结束期间）。
    pub fn has_camera_transform(&self) -> bool {
        self.camera_reset_anim.is_some()
            || (self.camera_zoom - 1.0).abs() > CAMERA_TRANSFORM_EPS
            || self.camera_pan[0].abs() > CAMERA_TRANSFORM_EPS
            || self.camera_pan[1].abs() > CAMERA_TRANSFORM_EPS
    }

    /// 当前是否正处于退出隐藏 UI 后的镜头平滑复位动画期间。
    pub fn is_camera_resetting(&self) -> bool {
        self.camera_reset_anim.is_some()
    }

    /// 获取当前帧有效的归一化鼠标视差坐标：
    /// 镜头存在缩放/平移或正在复位期间强制归零，完全复位至 `1.0×` 后自动恢复。
    pub fn effective_mouse_parallax_norm(&self) -> [f32; 2] {
        if !self.mouse_parallax_enabled || self.has_camera_transform() {
            [0.0, 0.0]
        } else {
            self.mouse_norm
        }
    }

    /// 立即中断拖拽松手惯性滑行。
    pub fn cancel_camera_fling(&mut self) {
        self.camera_fling = None;
    }

    /// 立即将镜头瞬归 `(1.0, [0.0, 0.0])` 并取消一切复位动画与惯性滑行。
    pub fn snap_camera_reset(&mut self) {
        self.camera_zoom = 1.0;
        self.camera_pan = [0.0, 0.0];
        self.camera_reset_anim = None;
        self.camera_fling = None;
    }

    /// 退出隐藏 UI 时启动 260ms `easeOutCubic` 平滑复位动画（若已为单位变换则直接瞬归并返回 `false`）。
    pub fn start_camera_reset_anim(&mut self) -> bool {
        self.camera_fling = None;
        if (self.camera_zoom - 1.0).abs() > CAMERA_TRANSFORM_EPS
            || self.camera_pan[0].abs() > CAMERA_TRANSFORM_EPS
            || self.camera_pan[1].abs() > CAMERA_TRANSFORM_EPS
        {
            self.camera_reset_anim = Some(CameraResetAnim {
                from_zoom: self.camera_zoom,
                from_pan: self.camera_pan,
                elapsed: 0.0,
                duration: CAMERA_RESET_ANIM_DURATION,
            });
            true
        } else {
            self.snap_camera_reset();
            false
        }
    }

    /// 隐藏 UI 下以虚拟画布坐标 `(anchor_x, anchor_y)` 为锚点应用乘法缩放因子 `scale_factor`
    /// 并叠加同步平移增量 `(pan_dx, pan_dy)`（供滚轮、触控板双指捏合与触屏双指缩放+平移复用）：
    /// - 变换前位于 `(anchor_x, anchor_y)` 的场景点，在倍率未撞界时变换后严格落于 `(anchor_x + pan_dx, anchor_y + pan_dy)`；
    /// - 缩放倍率钳制到 `[1.0, max_zoom]`，平移严格走边界钳制防黑边；
    /// - 中断拖拽惯性滑行；处于 260ms 复位动画中或输入无效/无变化时返回 `false`。
    pub fn hidden_ui_zoom_by_factor(
        &mut self,
        anchor_x: f32,
        anchor_y: f32,
        scale_factor: f32,
        pan_dx: f32,
        pan_dy: f32,
        max_zoom: f32,
        canvas_w: f32,
        canvas_h: f32,
    ) -> bool {
        self.camera_fling = None;
        if self.camera_reset_anim.is_some()
            || !scale_factor.is_finite()
            || scale_factor <= 0.0
        {
            return false;
        }
        let dx = if pan_dx.is_finite() { pan_dx } else { 0.0 };
        let dy = if pan_dy.is_finite() { pan_dy } else { 0.0 };
        let has_scale = (scale_factor - 1.0).abs() >= 1e-5;
        let has_pan = dx.abs() >= 1e-4 || dy.abs() >= 1e-4;
        if !has_scale && !has_pan {
            return false;
        }
        let max_z = if max_zoom.is_finite() {
            max_zoom.max(1.0)
        } else {
            3.0
        };
        let old_s = if self.camera_zoom.is_finite() {
            self.camera_zoom.clamp(1.0, max_z)
        } else {
            1.0
        };
        if !has_scale && old_s <= 1.001 {
            self.camera_pan = [0.0, 0.0];
            return false;
        }
        let new_s = (old_s * scale_factor).clamp(1.0, max_z);

        let ax = if anchor_x.is_finite() { anchor_x } else { 0.0 };
        let ay = if anchor_y.is_finite() { anchor_y } else { 0.0 };
        let scene_x = (ax - self.camera_pan[0]) / old_s;
        let scene_y = (ay - self.camera_pan[1]) / old_s;
        let raw_pan = [ax + dx - scene_x * new_s, ay + dy - scene_y * new_s];
        self.camera_zoom = new_s;
        self.camera_pan = Self::clamp_camera_pan(raw_pan, new_s, canvas_w, canvas_h);
        true
    }

    /// 隐藏 UI 下以鼠标指针虚拟画布坐标 `(local_x, local_y)` 为锚点执行指数缩放：
    /// - `wheel_delta_y > 0`（滚轮向上）放大，`wheel_delta_y < 0`（滚轮向下）缩小；
    /// - 对齐 `saki_app` 的 `PixelDelta / 36.0` 语义，折算回逻辑像素 `scroll_px = wheel_delta_y * 36.0`，
    ///   采用原引擎精确公式 `scale_change = (scroll_px / 200.0).exp()`；
    /// - 严格保持指针处场景坐标不变并走边界钳制防黑边。
    pub fn hidden_ui_zoom_at(
        &mut self,
        local_x: f32,
        local_y: f32,
        wheel_delta_y: f32,
        max_zoom: f32,
        canvas_w: f32,
        canvas_h: f32,
    ) -> bool {
        self.camera_fling = None;
        if self.camera_reset_anim.is_some()
            || !wheel_delta_y.is_finite()
            || wheel_delta_y.abs() < 1e-4
        {
            return false;
        }
        let scroll_px = wheel_delta_y * 36.0;
        let scale_change = (scroll_px / 200.0).exp();
        self.hidden_ui_zoom_by_factor(
            local_x,
            local_y,
            scale_change,
            0.0,
            0.0,
            max_zoom,
            canvas_w,
            canvas_h,
        )
    }

    /// 隐藏 UI 下按逻辑像素增量 `(dx, dy)` 平移舞台并严格边界钳制。
    pub fn hidden_ui_pan_by(
        &mut self,
        dx: f32,
        dy: f32,
        canvas_w: f32,
        canvas_h: f32,
    ) -> bool {
        self.camera_fling = None;
        if self.camera_reset_anim.is_some() {
            return false;
        }
        if !self.camera_zoom.is_finite() || self.camera_zoom <= 1.001 {
            self.camera_pan = [0.0, 0.0];
            return false;
        }
        let dx = if dx.is_finite() { dx } else { 0.0 };
        let dy = if dy.is_finite() { dy } else { 0.0 };
        let raw = [self.camera_pan[0] + dx, self.camera_pan[1] + dy];
        self.camera_pan = Self::clamp_camera_pan(raw, self.camera_zoom, canvas_w, canvas_h);
        true
    }

    /// 隐藏 UI 拖拽松手后注入惯性速度（逻辑 `px/s`），速率 `>= 50.0` 时启动减速滑行。
    pub fn hidden_ui_fling(
        &mut self,
        vx: f32,
        vy: f32,
        canvas_w: f32,
        canvas_h: f32,
    ) -> bool {
        if self.camera_reset_anim.is_some()
            || !self.camera_zoom.is_finite()
            || self.camera_zoom <= 1.001
            || !vx.is_finite()
            || !vy.is_finite()
        {
            self.camera_fling = None;
            return false;
        }
        self.camera_pan =
            Self::clamp_camera_pan(self.camera_pan, self.camera_zoom, canvas_w, canvas_h);
        if vx.hypot(vy) < CAMERA_FLING_MIN_START_SPEED {
            self.camera_fling = None;
            return false;
        }
        self.camera_fling = Some(CameraFlingState { velocity: [vx, vy] });
        true
    }

    pub fn tick(&mut self, dt: f32, ctx: &mut dyn EvalContext) {
        let dt = dt.clamp(0.0, 0.1);
        // 1. 推进镜头平滑复位动画（260ms easeOutCubic）与拖拽松手惯性滑行
        if let Some(mut anim) = self.camera_reset_anim {
            anim.elapsed += dt;
            let p = if anim.duration > 0.0 {
                (anim.elapsed / anim.duration).clamp(0.0, 1.0)
            } else {
                1.0
            };
            if p >= 1.0 {
                self.camera_zoom = 1.0;
                self.camera_pan = [0.0, 0.0];
                self.camera_reset_anim = None;
            } else {
                let eased = 1.0 - (1.0 - p).powi(3);
                self.camera_zoom = anim.from_zoom + (1.0 - anim.from_zoom) * eased;
                self.camera_pan = [
                    anim.from_pan[0] + (0.0 - anim.from_pan[0]) * eased,
                    anim.from_pan[1] + (0.0 - anim.from_pan[1]) * eased,
                ];
                self.camera_reset_anim = Some(anim);
            }
        } else if let Some(mut fling) = self.camera_fling {
            if !self.camera_zoom.is_finite() || self.camera_zoom <= 1.001 {
                self.camera_pan = [0.0, 0.0];
                self.camera_fling = None;
            } else {
                let [cw, ch] = self.virtual_canvas_size;
                let target = [
                    self.camera_pan[0] + fling.velocity[0] * dt,
                    self.camera_pan[1] + fling.velocity[1] * dt,
                ];
                let clamped = Self::clamp_camera_pan(target, self.camera_zoom, cw, ch);
                self.camera_pan = clamped;
                if (clamped[0] - target[0]).abs() > 1e-4 {
                    fling.velocity[0] = 0.0;
                }
                if (clamped[1] - target[1]).abs() > 1e-4 {
                    fling.velocity[1] = 0.0;
                }
                let decay = (-CAMERA_FLING_DECAY_RATE * dt).exp();
                fling.velocity[0] *= decay;
                fling.velocity[1] *= decay;
                if fling.velocity[0].hypot(fling.velocity[1]) < CAMERA_FLING_STOP_SPEED {
                    self.camera_fling = None;
                } else {
                    self.camera_fling = Some(fling);
                }
            }
        }

        // 2. 平滑鼠标视差（镜头缩放/平移或复位未结束期间强制暂停归零，复位回到 1.0× 后恢复）
        if self.has_camera_transform() {
            self.mouse_norm = [0.0, 0.0];
        } else {
            let smooth = (dt * 6.0).min(1.0);
            self.mouse_norm[0] += (self.mouse_target[0] - self.mouse_norm[0]) * smooth;
            self.mouse_norm[1] += (self.mouse_target[1] - self.mouse_norm[1]) * smooth;
        }

        let canvas_size = self.virtual_canvas_size;
        for objs in self.layers.values_mut() {
            let mut removed_any = false;
            for obj in objs.iter_mut() {
                let mut atl_dt = dt;
                if let Some(tween) = obj.pose_tween.as_mut() {
                    tween.elapsed += dt;
                    let p = if tween.duration > 0.0 {
                        (tween.elapsed / tween.duration).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    if p >= 1.0 {
                        let excess = (tween.elapsed - tween.duration).max(0.0);
                        let target = tween.to.clone();
                        apply_pose_geometry(&mut obj.transform, &target);
                        obj.pose_tween = None;
                        atl_dt = excess;
                    } else {
                        let eased = ease_in_out_cubic(p);
                        let lerped = tween.from.lerp_with_canvas(&tween.to, eased, canvas_size);
                        apply_pose_geometry(&mut obj.transform, &lerped);
                    }
                }
                if obj.pose_tween.is_none() {
                    if let Some(runner) = obj.atl.as_mut() {
                        runner.tick(atl_dt, &mut obj.transform, ctx);
                        if runner.finished {
                            obj.atl = None;
                        }
                    }
                }
                if let Some(tween) = obj.opacity_tween.as_mut() {
                    tween.elapsed += dt;
                    let p = if tween.duration > 0.0 {
                        (tween.elapsed / tween.duration).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    if p >= 1.0 {
                        obj.transform.alpha = tween.to;
                        obj.opacity_tween = None;
                    } else {
                        let eased = ease_in_out_cubic(p);
                        obj.transform.alpha = tween.from + (tween.to - tween.from) * eased;
                    }
                }
                if obj.previous_layers.is_some() {
                    // CG 大图首次切差分时若触发主线程同步解码，首帧 dt 可能含卡顿峰值（0.10–0.15s），
                    // 对首步推进做 1/30s 软钳制，避免吞掉前段溶图观感
                    let step = if obj.is_cg && obj.local_dissolve_elapsed == 0.0 {
                        dt.min(1.0 / 30.0)
                    } else {
                        dt
                    };
                    obj.local_dissolve_elapsed += step;
                    if obj.local_dissolve_elapsed >= obj.local_dissolve_duration {
                        obj.previous_layers = None;
                    }
                }
            }
            let before_len = objs.len();
            objs.retain(|o| !(o.hiding && o.opacity_tween.is_none()));
            if objs.len() != before_len {
                removed_any = true;
            }
            if removed_any {
                relayout_auto_positions_for_canvas(objs, canvas_size);
            }
        }

        for (tf, runner_opt) in self.layer_transforms.values_mut() {
            if let Some(runner) = runner_opt.as_mut() {
                runner.tick(dt, tf, ctx);
                if runner.finished {
                    *runner_opt = None;
                }
            }
        }

        if let Some(tr) = self.active_transition.as_mut() {
            let speed = if self.transition_speed_multiplier.is_finite()
                && self.transition_speed_multiplier > 0.0
            {
                self.transition_speed_multiplier
            } else {
                1.0
            };
            tr.elapsed += dt * speed;
            if tr.is_done() {
                self.active_transition = None;
            }
        }

        if let Some(sq) = self.squint_overlay.as_mut() {
            if !sq.tick(dt) {
                self.squint_overlay = None;
            }
        }

        if let Some(cv) = self.cinematic_video.as_mut() {
            if !cv.tick(dt) {
                self.cinematic_video = None;
            }
        }

        if let Some(op) = self.outfit_panel.as_mut() {
            if !op.tick(dt) {
                self.outfit_panel = None;
            }
        }

        if let Some(flt) = self.scene_filter.as_mut() {
            flt.tick(dt);
        }

        if let Some(anim) = self.anime_overlay.as_mut() {
            if !anim.tick(dt) {
                self.anime_overlay = None;
            }
        }

        if let Some(sh) = self.shake_state.as_mut() {
            if !sh.tick(dt) {
                self.shake_state = None;
            }
        }

        if let Some(canvas) = self.active_canvas.as_mut() {
            canvas.elapsed += dt;
            if canvas.duration > 0.0 && canvas.elapsed >= canvas.duration {
                if canvas.clear_on_end {
                    self.active_canvas = None;
                } else {
                    canvas.elapsed = canvas.duration;
                    canvas.wait = false;
                }
            }
        }
    }

    /// 计算当前全局画面抖动/黑幕/溶解/眯眼/身体震颤效果参数（供渲染器读取）。
    pub fn transition_effects(&self) -> TransitionFrameEffects {
        let mut out = TransitionFrameEffects {
            dissolve_alpha: 1.0,
            ..Default::default()
        };
        if let Some(sq) = &self.squint_overlay {
            let (prog, alpha) = sq.sample();
            out.squint_progress = prog;
            out.squint_alpha = alpha * sq.opacity;
            out.squint_feather_px = sq.feather_px;
        }
        if let Some(sh) = &self.shake_state {
            let off = sh.sample_offset();
            out.shake_offset[0] += off[0];
            out.shake_offset[1] += off[1];
            out.shake_target_bg_only = sh.target == "background";
        }
        let Some(tr) = &self.active_transition else {
            return out;
        };
        let p = tr.progress();
        match &tr.kind {
            TransitionKind::Dissolve { .. } => {
                out.has_dissolve = true;
                out.dissolve_alpha = p;
            }
            TransitionKind::Wipe { .. } => {
                // 扇形擦除：前半段遮盖旧场景，中点切换新场景，后半段揭示新场景
                out.wipe_progress = p;
                if p < 0.5 {
                    out.render_old_scene_only = true;
                }
            }
            TransitionKind::Blink { .. } => {
                // 睁眼转场：从全黑闭眼上下拉开显示新场景（不遮挡 UI）
                out.blink_progress = p;
                out.render_old_scene_only = p < 0.5;
            }
            TransitionKind::Pixel { .. } => {
                // 像素化转场：前半段对旧场景升马赛克，中点切换新场景后半段降马赛克清晰化
                out.pixel_progress = p;
                if p < 0.5 {
                    out.render_old_scene_only = true;
                }
            }
            TransitionKind::Fade {
                out_time,
                hold_time,
                in_time,
                color,
            } => {
                let t = tr.elapsed;
                let overlay_a = if t < *out_time {
                    out.render_old_scene_only = true;
                    if *out_time > 0.0 {
                        (t / *out_time).clamp(0.0, 1.0)
                    } else {
                        1.0
                    }
                } else if t < *out_time + *hold_time {
                    1.0
                } else {
                    let rem = t - (*out_time + *hold_time);
                    if *in_time > 0.0 {
                        (1.0 - rem / *in_time).clamp(0.0, 1.0)
                    } else {
                        0.0
                    }
                };
                out.fade_color = [color[0], color[1], color[2], overlay_a];
            }
            TransitionKind::Vpunch => {
                let amp = (1.0 - p) * 18.0;
                out.shake_offset = [0.0, (p * std::f32::consts::TAU * 4.0).sin() * amp];
            }
            TransitionKind::Hpunch => {
                let amp = (1.0 - p) * 18.0;
                out.shake_offset = [(p * std::f32::consts::TAU * 4.0).sin() * amp, 0.0];
            }
            TransitionKind::Squint { .. } => {}
            TransitionKind::BodyJolt { .. } => {
                // body_jolt 7 关键帧震动与暗角闪光
                const FRAMES: &[(f32, f32, f32, f32)] = &[
                    (0.00, 0.00, 0.00, 0.00),
                    (0.08, -22.0, 5.0, 1.00),
                    (0.18, 16.0, -4.0, 0.75),
                    (0.32, -9.0, 2.0, 0.45),
                    (0.50, 5.0, -1.0, 0.24),
                    (0.72, -2.0, 0.0, 0.10),
                    (1.00, 0.00, 0.00, 0.00),
                ];
                let (x, y, intensity) = sample_keyframes_3(FRAMES, p);
                out.shake_offset = [x, y];
                out.jolt_flash = intensity * 0.38;
            }
            TransitionKind::DialogueShake { .. } => {
                // 对话框独立抖动由 UI 层驱动，不抖动背景场景
            }
            TransitionKind::CgNodWalk { .. } => {
                // cg_nod_walk 6 关键帧步伐起伏
                const FRAMES: &[(f32, f32, f32, f32)] = &[
                    (0.00, 0.0, 0.0, 0.0),
                    (0.24, 0.0, 10.0, 0.0),
                    (0.46, 0.0, -2.0, 0.0),
                    (0.68, 0.0, 8.0, 0.0),
                    (0.86, 0.0, -1.0, 0.0),
                    (1.00, 0.0, 0.0, 0.0),
                ];
                let (x, y, _) = sample_keyframes_3(FRAMES, p);
                out.shake_offset = [x, y];
            }
            TransitionKind::Flash { color, .. } => {
                let a = (1.0 - p).powi(2);
                out.fade_color = [color[0], color[1], color[2], a];
            }
        }
        out
    }
}

fn sample_keyframes_3(frames: &[(f32, f32, f32, f32)], progress: f32) -> (f32, f32, f32) {
    let p = progress.clamp(0.0, 1.0);
    for idx in 1..frames.len() {
        if p <= frames[idx].0 {
            let prev = frames[idx - 1];
            let next = frames[idx];
            let span = (next.0 - prev.0).max(0.0001);
            let local = (p - prev.0) / span;
            let eased = apply_warper("ease_quad", local);
            return (
                prev.1 + (next.1 - prev.1) * eased,
                prev.2 + (next.2 - prev.2) * eased,
                prev.3 + (next.3 - prev.3) * eased,
            );
        }
    }
    let last = frames[frames.len() - 1];
    (last.1, last.2, last.3)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TransitionFrameEffects {
    pub has_dissolve: bool,
    pub dissolve_alpha: f32,
    pub render_old_scene_only: bool,
    pub fade_color: [f32; 4],
    pub shake_offset: [f32; 2],
    pub shake_target_bg_only: bool,
    pub squint_progress: f32,
    pub squint_alpha: f32,
    pub squint_feather_px: f32,
    pub jolt_flash: f32,
    /// SKS 扇形擦除进度 (0..=1，0 表示未启用)
    pub wipe_progress: f32,
    /// SKS 睁眼转场进度 (0..=1，0 表示未启用)
    pub blink_progress: f32,
    /// SKS 像素化转场进度 (0..=1，0 表示未启用)
    pub pixel_progress: f32,
}

/// 判断资产名或属性名是否表示全屏 CG（`cg<数字>...`，兼容带目录路径与扩展名）。
pub fn is_cg_asset_name(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let file = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s).trim();
    let lower = stem.to_ascii_lowercase();
    lower.starts_with("cg") && lower.len() >= 3 && lower.as_bytes()[2].is_ascii_digit()
}

/// 判断单个场景对象是否属于全屏 CG（显式 `is_cg == true`，或作为背景加载了 `cg<数字>` 资产）。
pub fn is_cg_scene_object(o: &SceneObject) -> bool {
    if o.hiding {
        return false;
    }
    if o.is_cg {
        return true;
    }
    if o.is_scene_bg || o.tag == "bg" || o.tag.starts_with("bg_") {
        if o.attributes.iter().any(|a| is_cg_asset_name(a)) {
            return true;
        }
        if o.layers.iter().any(|l| match &l.source {
            LayerSource::Image(p) => is_cg_asset_name(p),
            _ => false,
        }) {
            return true;
        }
    }
    false
}

/// 判断给定图层对象切片中是否存在未隐藏的 CG 对象。
pub fn layers_have_cg(objs: &[SceneObject]) -> bool {
    objs.iter().any(is_cg_scene_object)
}

/// 从给定图层对象切片推导 `(has_bg, has_cg, bg_name)`（供当前图层与转场旧快照复用）。
pub fn inspect_sks_layers_info(objs: &[SceneObject]) -> (bool, bool, Option<String>) {
    let has_cg = objs.iter().any(|o| !o.hiding && o.is_cg);
    let is_bg_obj = |o: &&SceneObject| {
        !o.hiding && !o.is_cg && (o.is_scene_bg || o.tag == "bg" || o.tag.starts_with("bg_"))
    };
    let primary_bg = objs
        .iter()
        .find(|o| is_bg_obj(o) && o.tag == "bg")
        .or_else(|| objs.iter().find(|o| is_bg_obj(o)));
    let has_bg = primary_bg.is_some();
    let bg_name = primary_bg.and_then(|o| {
        if !o.attributes.is_empty() && (o.tag == "bg" || o.tag.starts_with("bg_")) {
            let joined = o.attributes.join(" ").trim().to_ascii_lowercase();
            if !joined.is_empty() {
                return Some(joined);
            }
        }
        if let Some(first_layer) = o.layers.first() {
            if let LayerSource::Image(path) = &first_layer.source {
                if let Some(stem) = std::path::Path::new(path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                {
                    let norm = stem.trim().to_ascii_lowercase();
                    if !norm.is_empty() {
                        return Some(norm);
                    }
                }
            }
        }
        if !o.attributes.is_empty() {
            let joined = o.attributes.join(" ").trim().to_ascii_lowercase();
            if !joined.is_empty() {
                return Some(joined);
            }
        }
        if o.tag != "bg" && !o.tag.starts_with("bg_") {
            Some(o.tag.trim().to_ascii_lowercase())
        } else {
            None
        }
    });
    (has_bg, has_cg, bg_name)
}

/// 判断给定图层对象切片是否为需要 25.5:9 画中画裁剪的「普通背景图场景」：
/// - 存在激活 CG -> `false`（全画布展示）；
/// - 仅纯色背景（`LayerSource::Solid` 或 `#RRGGBB`）或无背景 -> `false`（全画布展示）；
/// - 存在普通非 CG 背景图 -> `true`。
pub fn layers_have_pip_stage_background(objs: &[SceneObject]) -> bool {
    if layers_have_cg(objs) {
        return false;
    }
    let is_bg_obj = |o: &&SceneObject| {
        !o.hiding && !o.is_cg && (o.is_scene_bg || o.tag == "bg" || o.tag.starts_with("bg_"))
    };
    for o in objs.iter().filter(is_bg_obj) {
        if !o.layers.is_empty() {
            let has_image = o.layers.iter().any(|l| {
                matches!(&l.source, LayerSource::Image(p) if !p.trim().is_empty())
            });
            if has_image {
                return true;
            }
            continue;
        }
        let attr_name = o
            .attributes
            .first()
            .map(String::as_str)
            .unwrap_or(o.tag.as_str())
            .trim();
        if !attr_name.is_empty()
            && !attr_name.starts_with('#')
            && parse_hex_color(attr_name).is_none()
            && !is_cg_asset_name(attr_name)
        {
            return true;
        }
    }
    false
}

fn object_lighting_identity_keys(obj: &SceneObject) -> Vec<String> {
    let mut keys = Vec::with_capacity(3);
    keys.push(obj.tag.to_ascii_lowercase());
    if let Some(a) = obj.alias.as_deref() {
        keys.push(a.to_ascii_lowercase());
    }
    if let Some(r) = obj.sks_resource_id.as_deref() {
        keys.push(r.to_ascii_lowercase());
    }
    keys
}

fn matrixcolor_from_auto_lighting_spec(spec: &AutoLightingFilterSpec) -> MatrixColor {
    MatrixColor {
        brightness: spec.brightness,
        contrast: spec.contrast,
        saturation: spec.saturation,
        tint: spec.resolved_tint(),
    }
}

/// 内置夜航船默认精确正片叠底色值（黄昏 `#F9DCD2`、夜晚 `#C7CFE7`）。
fn default_nightboat_matrixcolor(lighting_lower: &str) -> MatrixColor {
    match lighting_lower {
        "dusk" => MatrixColor {
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            tint: [249.0 / 255.0, 220.0 / 255.0, 210.0 / 255.0, 1.0],
        },
        "night" => MatrixColor {
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            tint: [199.0 / 255.0, 207.0 / 255.0, 231.0 / 255.0, 1.0],
        },
        _ => MatrixColor::default(),
    }
}

fn token_matches_keyword_any_segment(token_lower: &str, kw_lower: &str) -> bool {
    if kw_lower.is_empty() {
        return false;
    }
    if !kw_lower.is_ascii() {
        return token_lower.contains(kw_lower);
    }
    for space_part in token_lower.split_whitespace() {
        for seg in space_part.split(['_', '-', '/']) {
            if seg == kw_lower {
                return true;
            }
            if let Some(rest) = seg.strip_prefix(kw_lower) {
                if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                    return true;
                }
            }
        }
    }
    false
}

/// 夜晚词严格仅匹配末尾分词段（可带纯数字编号如 `night2` / `yoru`），避免 `night_market_day` 被误判为夜晚。
fn token_matches_keyword_last_segment(token_lower: &str, kw_lower: &str) -> bool {
    if kw_lower.is_empty() {
        return false;
    }
    if !kw_lower.is_ascii() {
        return token_lower.contains(kw_lower);
    }
    for space_part in token_lower.split_whitespace() {
        if let Some(last) = space_part.split(['_', '-', '/']).next_back() {
            if last == kw_lower {
                return true;
            }
            if let Some(rest) = last.strip_prefix(kw_lower) {
                if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                    return true;
                }
            }
        }
    }
    false
}

/// 根据背景名称与实际资源路径结合 `AutoLightingConfig` 推导当前场景时段（如 `Some("dusk")` / `Some("night")` / `None`）。
pub fn derive_scene_lighting_with_config(
    raw_name: &str,
    resolved_asset_path: Option<&str>,
    cfg: Option<&AutoLightingConfig>,
) -> Option<String> {
    if let Some(c) = cfg {
        if !c.enabled {
            return None;
        }
    }
    let trimmed = raw_name.trim();
    if trimmed.is_empty() || parse_hex_color(trimmed).is_some() {
        return None;
    }

    let raw_lower = trimmed.to_ascii_lowercase();
    let stripped_bg = raw_lower.strip_prefix("bg ").unwrap_or(&raw_lower).trim();
    let normalized_dash = stripped_bg
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-");

    let mut candidates: Vec<String> = Vec::with_capacity(4);
    if !stripped_bg.is_empty() {
        candidates.push(stripped_bg.to_string());
    }
    if !normalized_dash.is_empty() && normalized_dash != stripped_bg {
        candidates.push(normalized_dash);
    }
    let stem_lower = resolved_asset_path.and_then(|p| {
        std::path::Path::new(p)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
    });
    if let Some(stem) = stem_lower.as_ref() {
        if !stem.is_empty() && !candidates.iter().any(|c| c == stem) {
            candidates.push(stem.clone());
        }
    }

    // Priority 1: `exact_backgrounds` 显式映射或排除
    if let Some(c) = cfg {
        for cand in &candidates {
            if let Some(mapped) = c
                .exact_backgrounds
                .get(cand)
                .or_else(|| {
                    c.exact_backgrounds
                        .iter()
                        .find(|(k, _)| k.trim().to_ascii_lowercase() == *cand)
                        .map(|(_, v)| v)
                })
            {
                let v = mapped.trim();
                let vl = v.to_ascii_lowercase();
                if vl.is_empty() || matches!(vl.as_str(), "none" | "day" | "lighting_none") {
                    return None;
                }
                return Some(v.to_string());
            }
        }
    }

    // CG/道具回退路径防护：除非 `exact_backgrounds` 显式声明，否则不误触发环境滤镜
    if let Some(path) = resolved_asset_path {
        let p_norm = path.replace('\\', "/").to_ascii_lowercase();
        if p_norm.contains("/images/cg/")
            || p_norm.contains("/images/items/")
            || p_norm.starts_with("images/cg/")
            || p_norm.starts_with("images/items/")
        {
            return None;
        }
    }

    const DEFAULT_DUSK: &[&str] = &["sunset", "dusk", "evening", "夕阳", "黄昏", "傍晚"];
    const DEFAULT_NIGHT: &[&str] = &["night", "夜晚", "夜幕", "深夜", "夜间"];

    let dusk_kws: Vec<String> = match cfg {
        Some(c) if !c.dusk_keywords.is_empty() => c
            .dusk_keywords
            .iter()
            .map(|k| k.trim().to_ascii_lowercase())
            .filter(|k| !k.is_empty())
            .collect(),
        _ => DEFAULT_DUSK.iter().map(|s| (*s).to_string()).collect(),
    };
    let night_kws: Vec<String> = match cfg {
        Some(c) if !c.night_keywords.is_empty() => c
            .night_keywords
            .iter()
            .map(|k| k.trim().to_ascii_lowercase())
            .filter(|k| !k.is_empty())
            .collect(),
        _ => DEFAULT_NIGHT.iter().map(|s| (*s).to_string()).collect(),
    };

    // Priority 2: 黄昏
    for kw in &dusk_kws {
        for cand in &candidates {
            if token_matches_keyword_any_segment(cand, kw) {
                return Some("dusk".into());
            }
        }
    }

    // Priority 3: 夜晚（仅匹配末尾词段以免疫 `night_market_day`）
    for kw in &night_kws {
        for cand in &candidates {
            if token_matches_keyword_last_segment(cand, kw) {
                return Some("night".into());
            }
        }
    }

    // Priority 4: 自定义时段关键词
    if let Some(c) = cfg {
        for (period, kws) in &c.custom_keywords {
            for kw in kws {
                let kl = kw.trim().to_ascii_lowercase();
                for cand in &candidates {
                    if token_matches_keyword_any_segment(cand, &kl) {
                        return Some(period.clone());
                    }
                }
            }
        }
    }

    None
}

pub fn derive_scene_lighting(name_parts: &[String]) -> Option<String> {
    if name_parts.first().map(String::as_str) != Some("bg") {
        return None;
    }
    let joined = name_parts.join(" ");
    derive_scene_lighting_with_config(&joined, None, None)
}

/// 拆分背景名/文件名 stem 末尾的时段后缀，统一覆盖：
/// `-yuu`/`-yuu2`/`-yoru`/`-asa`/`-dusk`/`-sunset`/`-evening`/`-night`/`-morning`/`-day`
/// 及其下划线（`_`）与空格（ ）变体（大小写不敏感）。
///
/// 返回 `(base_stem, Some("morning" | "dusk" | "night" | "day"))`；无已知时段后缀时返回 `(trimmed_stem, None)`。
pub fn split_background_time_variant(stem: &str) -> (&str, Option<&'static str>) {
    let trimmed = stem.trim();
    if trimmed.is_empty() {
        return ("", None);
    }
    let lower = trimmed.to_ascii_lowercase();
    const SUFFIX_TABLE: &[(&str, &str)] = &[
        ("-yuu2", "dusk"),
        ("_yuu2", "dusk"),
        (" yuu2", "dusk"),
        ("-morning", "morning"),
        ("_morning", "morning"),
        (" morning", "morning"),
        ("-evening", "dusk"),
        ("_evening", "dusk"),
        (" evening", "dusk"),
        ("-sunset", "dusk"),
        ("_sunset", "dusk"),
        (" sunset", "dusk"),
        ("-night", "night"),
        ("_night", "night"),
        (" night", "night"),
        ("-dusk", "dusk"),
        ("_dusk", "dusk"),
        (" dusk", "dusk"),
        ("-yoru", "night"),
        ("_yoru", "night"),
        (" yoru", "night"),
        ("-yuu", "dusk"),
        ("_yuu", "dusk"),
        (" yuu", "dusk"),
        ("-asa", "morning"),
        ("_asa", "morning"),
        (" asa", "morning"),
        ("-day", "day"),
        ("_day", "day"),
        (" day", "day"),
    ];
    for &(suffix, period) in SUFFIX_TABLE {
        if lower.ends_with(suffix) && trimmed.len() > suffix.len() {
            let base = trimmed[..trimmed.len() - suffix.len()].trim_end();
            if !base.is_empty() {
                return (base, Some(period));
            }
        }
    }
    (trimmed, None)
}

/// 统一推断背景名对应的标准光照预设（返回 `"none" | "dusk" | "night"`），
/// 供 `saki_vm`、`gallery.rs`、`saki_devtools` 共享，消除各处手写后缀表不一致问题。
///
/// 优先级：
/// 1. 若传入已启用的 `AutoLightingConfig`，优先遵循 `exact_backgrounds`（含显式排除 `"none"`/`"day"`）与项目自定义关键词；
/// 2. 否则按 [`split_background_time_variant`] 统一后缀表匹配（覆盖 `-yuu`/`-yuu2`/`-yoru`/`-asa`/`-dusk`/`-sunset`/`-evening`/`-night`/`-morning` 及下划线/空格变体）；
/// 3. 最后兜底调用内置中英文默认关键词规则（如 `夕阳`/`黄昏`/`夜晚`/`深夜`）。
pub fn infer_background_lighting_preset(
    bg_name: &str,
    config: Option<&AutoLightingConfig>,
) -> &'static str {
    let trimmed = bg_name.trim();
    if trimmed.is_empty() || parse_hex_color(trimmed).is_some() {
        return "none";
    }

    if let Some(cfg) = config {
        if cfg.enabled {
            let raw_lower = trimmed.to_ascii_lowercase();
            let stripped_bg = raw_lower.strip_prefix("bg ").unwrap_or(&raw_lower).trim();
            let normalized_dash = stripped_bg
                .split_whitespace()
                .collect::<Vec<_>>()
                .join("-");
            for cand in [stripped_bg, normalized_dash.as_str()] {
                if cand.is_empty() {
                    continue;
                }
                if let Some(mapped) = cfg.exact_backgrounds.get(cand).or_else(|| {
                    cfg.exact_backgrounds
                        .iter()
                        .find(|(k, _)| k.trim().to_ascii_lowercase() == cand)
                        .map(|(_, v)| v)
                }) {
                    return match mapped.trim().to_ascii_lowercase().as_str() {
                        "dusk" => "dusk",
                        "night" => "night",
                        _ => "none",
                    };
                }
            }
            if let Some(period) = derive_scene_lighting_with_config(trimmed, None, Some(cfg)) {
                return match period.trim().to_ascii_lowercase().as_str() {
                    "dusk" => "dusk",
                    "night" => "night",
                    _ => "none",
                };
            }
        }
    }

    match split_background_time_variant(trimmed).1 {
        Some("dusk") => return "dusk",
        Some("night") => return "night",
        Some("morning") | Some("day") => return "none",
        _ => {}
    }

    match derive_scene_lighting_with_config(trimmed, None, None)
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("dusk") => "dusk",
        Some("night") => "night",
        _ => "none",
    }
}

pub fn parse_transition_expr(expr: &Expr, ctx: &mut dyn EvalContext) -> Option<TransitionKind> {
    parse_transition_expr_with_aliases(expr, ctx, &BTreeMap::new())
}

pub fn parse_transition_expr_with_aliases(
    expr: &Expr,
    ctx: &mut dyn EvalContext,
    aliases: &BTreeMap<String, String>,
) -> Option<TransitionKind> {
    fn resolve_alias<'a>(raw: &'a str, aliases: &'a BTreeMap<String, String>) -> &'a str {
        aliases.get(raw).map(String::as_str).unwrap_or(raw)
    }
    match expr {
        Expr::None => None,
        Expr::Ident(name) => match resolve_alias(name.as_str(), aliases) {
            "None" | "NoneType" => None,
            "dissolve" | "diss" => Some(TransitionKind::Dissolve { duration: 0.5 }),
            "fade" => Some(TransitionKind::Fade {
                out_time: 0.5,
                hold_time: 0.0,
                in_time: 0.5,
                color: [0.0, 0.0, 0.0, 1.0],
            }),
            "wipe" => Some(TransitionKind::Wipe { duration: 1.2 }),
            "blink" | "eyeopen" | "eye" => Some(TransitionKind::Blink { duration: 0.8 }),
            "pixel" => Some(TransitionKind::Pixel { duration: 0.8 }),
            "vpunch" => Some(TransitionKind::Vpunch),
            "hpunch" => Some(TransitionKind::Hpunch),
            "squint" => Some(TransitionKind::Squint {
                duration: 0.46,
                close_ratio: 1.0 / 3.0,
                blur_px: 0.0,
            }),
            "body_jolt" => Some(TransitionKind::BodyJolt { duration: 0.28 }),
            "dialogue_shake" => Some(TransitionKind::DialogueShake { duration: 0.36 }),
            "cg_nod_walk" => Some(TransitionKind::CgNodWalk { duration: 1.12 }),
            "flash" => Some(TransitionKind::Flash {
                duration: 0.4,
                color: [1.0, 1.0, 1.0, 1.0],
            }),
            _ => Some(TransitionKind::Dissolve { duration: 0.4 }),
        },
        Expr::Call {
            callee,
            args,
            kwargs,
        } => {
            let raw_name = match callee.as_ref() {
                Expr::Ident(n) => n.as_str(),
                _ => return Some(TransitionKind::Dissolve { duration: 0.4 }),
            };
            let name = resolve_alias(raw_name, aliases);
            let mut arg_f = |i: usize, def: f32| -> f32 {
                args.get(i)
                    .and_then(|e| eval_expr(e, ctx).ok())
                    .and_then(|v| v.as_f64())
                    .map(|f| f as f32)
                    .unwrap_or(def)
            };
            match name {
                "Dissolve" => Some(TransitionKind::Dissolve {
                    duration: arg_f(0, 0.5),
                }),
                "Fade" => {
                    let out_time = arg_f(0, 0.5);
                    let hold_time = arg_f(1, 0.0);
                    let in_time = arg_f(2, 0.5);
                    let color = kwargs
                        .iter()
                        .find(|(k, _)| k == "color")
                        .and_then(|(_, e)| eval_expr(e, ctx).ok())
                        .and_then(|v| match v {
                            Value::Str(s) => parse_hex_color(&s),
                            _ => None,
                        })
                        .unwrap_or([0.0, 0.0, 0.0, 1.0]);
                    Some(TransitionKind::Fade {
                        out_time,
                        hold_time,
                        in_time,
                        color,
                    })
                }
                "squint" => Some(TransitionKind::Squint {
                    duration: arg_f(0, 0.46),
                    close_ratio: 1.0 / 3.0,
                    blur_px: 0.0,
                }),
                "body_jolt" => Some(TransitionKind::BodyJolt {
                    duration: arg_f(0, 0.28),
                }),
                "dialogue_shake" => Some(TransitionKind::DialogueShake {
                    duration: arg_f(0, 0.36),
                }),
                "cg_nod_walk" => Some(TransitionKind::CgNodWalk {
                    duration: arg_f(0, 1.12),
                }),
                _ => Some(TransitionKind::Dissolve { duration: 0.4 }),
            }
        }
        _ => None,
    }
}

pub fn parse_hex_color(s: &str) -> Option<[f32; 4]> {
    let hex = s.trim().strip_prefix('#')?;
    let parse_byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            Some([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0])
        }
        6 => Some([
            parse_byte(0)? as f32 / 255.0,
            parse_byte(2)? as f32 / 255.0,
            parse_byte(4)? as f32 / 255.0,
            1.0,
        ]),
        8 => Some([
            parse_byte(0)? as f32 / 255.0,
            parse_byte(2)? as f32 / 255.0,
            parse_byte(4)? as f32 / 255.0,
            parse_byte(6)? as f32 / 255.0,
        ]),
        _ => None,
    }
}

pub fn combine_matrixcolor(a: &MatrixColor, b: &MatrixColor) -> MatrixColor {
    MatrixColor {
        brightness: a.brightness + b.brightness,
        contrast: a.contrast * b.contrast,
        saturation: a.saturation * b.saturation,
        tint: [
            a.tint[0] * b.tint[0],
            a.tint[1] * b.tint[1],
            a.tint[2] * b.tint[2],
            a.tint[3] * b.tint[3],
        ],
    }
}

/// 生成舞台调试光照（`dusk` 暖橙 / `night` 冷蓝 / 默认还原）的预览色彩矩阵。
pub fn lighting_preview_matrixcolor(lighting: Option<&str>) -> MatrixColor {
    match lighting {
        Some("dusk") => MatrixColor {
            brightness: -0.02,
            contrast: 1.04,
            saturation: 1.08,
            tint: [1.0, 0.80, 0.62, 1.0],
        },
        Some("night") => MatrixColor {
            brightness: -0.06,
            contrast: 1.05,
            saturation: 0.82,
            tint: [0.64, 0.74, 1.0, 1.0],
        },
        _ => MatrixColor::default(),
    }
}

fn parse_matrixcolor_tag(s: &str) -> MatrixColor {
    let mut mc = MatrixColor::default();
    if let Some(rest) = s.strip_prefix("__mc__:") {
        for part in rest.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                match k {
                    "sat" => {
                        if let Ok(f) = v.parse::<f32>() {
                            mc.saturation *= f;
                        }
                    }
                    "bri" => {
                        if let Ok(f) = v.parse::<f32>() {
                            mc.brightness += f;
                        }
                    }
                    "con" => {
                        if let Ok(f) = v.parse::<f32>() {
                            mc.contrast *= f;
                        }
                    }
                    "tint" => {
                        if let Some(hex) = parse_hex_color(v) {
                            mc.tint = [
                                mc.tint[0] * hex[0],
                                mc.tint[1] * hex[1],
                                mc.tint[2] * hex[2],
                                mc.tint[3] * hex[3],
                            ];
                        }
                    }
                    _ => {}
                }
            }
        }
        return mc;
    }
    if let Some(hex) = parse_hex_color(s) {
        mc.tint = hex;
    }
    mc
}

fn atl_sets_zoom(stmts: &[AtlStmt]) -> bool {
    stmts.iter().any(|s| match s {
        AtlStmt::Properties(props) => props
            .iter()
            .any(|(k, _)| matches!(k.as_str(), "zoom" | "xzoom" | "yzoom")),
        AtlStmt::Interpolate { properties, .. } => properties
            .iter()
            .any(|(k, _)| matches!(k.as_str(), "zoom" | "xzoom" | "yzoom")),
        _ => false,
    })
}

fn scale_atl_zoom(stmts: &[AtlStmt], base_zoom: f32) -> Vec<AtlStmt> {
    if (base_zoom - 1.0).abs() <= 1e-4 {
        return stmts.to_vec();
    }
    let scale_props = |props: &[(String, Expr)]| -> Vec<(String, Expr)> {
        props
            .iter()
            .map(|(k, expr)| {
                if k == "zoom" {
                    (
                        k.clone(),
                        Expr::Binary {
                            op: BinOp::Mul,
                            left: Box::new(Expr::Float(base_zoom as f64)),
                            right: Box::new(expr.clone()),
                        },
                    )
                } else {
                    (k.clone(), expr.clone())
                }
            })
            .collect()
    };
    stmts
        .iter()
        .map(|s| match s {
            AtlStmt::Properties(props) => AtlStmt::Properties(scale_props(props)),
            AtlStmt::Interpolate {
                warper,
                duration,
                properties,
            } => AtlStmt::Interpolate {
                warper: warper.clone(),
                duration: duration.clone(),
                properties: scale_props(properties),
            },
            other => other.clone(),
        })
        .collect()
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

fn pos_coord_differs(a: PosCoord, b: PosCoord, axis: f32) -> bool {
    match (a, b) {
        (PosCoord::Fraction(fa), PosCoord::Fraction(fb)) => (fa - fb).abs() > 1e-4,
        (PosCoord::Pixels(pa), PosCoord::Pixels(pb)) => (pa - pb).abs() > 1e-4,
        _ => (a.resolve(axis) - b.resolve(axis)).abs() > 1e-4,
    }
}

pub fn transforms_pose_differ(a: &TransformState, b: &TransformState) -> bool {
    transforms_pose_differ_for_canvas(a, b, [VIRTUAL_WIDTH, VIRTUAL_HEIGHT])
}

pub fn transforms_pose_differ_for_canvas(
    a: &TransformState,
    b: &TransformState,
    canvas_size: [f32; 2],
) -> bool {
    let cw = if canvas_size[0] > 0.0 {
        canvas_size[0]
    } else {
        VIRTUAL_WIDTH
    };
    let ch = if canvas_size[1] > 0.0 {
        canvas_size[1]
    } else {
        VIRTUAL_HEIGHT
    };
    let vhs_diff = match (a.viewport_height_scale, b.viewport_height_scale) {
        (Some(va), Some(vb)) => (va - vb).abs() > 1e-4,
        (None, None) => false,
        _ => true,
    };
    pos_coord_differs(a.xpos, b.xpos, cw)
        || pos_coord_differs(a.ypos, b.ypos, ch)
        || pos_coord_differs(a.xanchor, b.xanchor, cw)
        || pos_coord_differs(a.yanchor, b.yanchor, ch)
        || (a.zoom - b.zoom).abs() > 1e-4
        || (a.xzoom - b.xzoom).abs() > 1e-4
        || (a.yzoom - b.yzoom).abs() > 1e-4
        || (a.xoffset - b.xoffset).abs() > 1e-4
        || (a.yoffset - b.yoffset).abs() > 1e-4
        || vhs_diff
}

fn sks_animation_has_geometry_preset(anim: &saki_script::SksAnimationDecl) -> bool {
    anim.preset_properties.iter().any(|(k, delta)| {
        delta.abs() > 1e-6
            && matches!(
                k.to_ascii_lowercase().as_str(),
                "xcenter" | "x" | "ycenter" | "y" | "scale"
            )
    })
}

fn apply_pose_geometry(dst: &mut TransformState, src: &TransformState) {
    dst.xpos = src.xpos;
    dst.ypos = src.ypos;
    dst.xanchor = src.xanchor;
    dst.yanchor = src.yanchor;
    dst.xoffset = src.xoffset;
    dst.yoffset = src.yoffset;
    dst.zoom = src.zoom;
    dst.xzoom = src.xzoom;
    dst.yzoom = src.yzoom;
    dst.viewport_height_scale = src.viewport_height_scale;
}

#[cfg(test)]
mod tests {
    use super::*;
    use saki_script::{LayeredAttribute, LayeredGroup, MapEvalContext};

    #[test]
    fn atl_interpolation_and_sticky_positions() {
        let mut catalog = DisplayableCatalog::default();
        catalog.register_builtins();
        catalog.layered_images.insert(
            "heroine".into(),
            LayeredImageDecl {
                name: "heroine".into(),
                zoom: Some(Expr::Float(0.9)),
                always: vec![Expr::Str("images/ch/heroine_base.png".into())],
                groups: vec![LayeredGroup {
                    name: "face".into(),
                    attributes: vec![
                        LayeredAttribute {
                            name: "neutral".into(),
                            is_default: true,
                            if_all: vec![],
                            if_any: vec![],
                            if_not: vec![],
                            displayable: Some(Expr::Str("images/ch/heroine_neutral.png".into())),
                        },
                        LayeredAttribute {
                            name: "happy".into(),
                            is_default: false,
                            if_all: vec![],
                            if_any: vec![],
                            if_not: vec![],
                            displayable: Some(Expr::Str("images/ch/heroine_happy.png".into())),
                        },
                    ],
                }],
                standalone_attrs: vec![],
            },
        );

        let mut ctx = MapEvalContext::default();
        let mut scene = SceneState::default();
        scene.apply_show(
            &ImageSpec {
                name: vec!["heroine".into(), "neutral".into()],
                at: vec![Expr::Ident("left".into())],
                alias: None,
                behind: vec![],
                onlayer: None,
                zorder: None,
            },
            &[AtlStmt::Interpolate {
                warper: "ease".into(),
                duration: Expr::Float(1.0),
                properties: vec![("yoffset".into(), Expr::Float(-100.0))],
            }],
            &catalog,
            &mut ctx,
        );

        // 走到一半 0.5s
        for _ in 0..10 {
            scene.tick(0.05, &mut ctx);
        }
        let obj = &scene.layers["master"][0];
        assert!((obj.transform.yoffset - (-50.0)).abs() < 2.0);
        assert_eq!(obj.transform.xpos, PosCoord::Fraction(0.2));

        // 切换表情不写 `at`，粘滞位置应保留在 left (0.2)
        scene.apply_show(
            &ImageSpec {
                name: vec!["heroine".into(), "happy".into()],
                at: vec![],
                alias: None,
                behind: vec![],
                onlayer: None,
                zorder: None,
            },
            &[],
            &catalog,
            &mut ctx,
        );
        let obj2 = &scene.layers["master"][0];
        assert_eq!(obj2.transform.xpos, PosCoord::Fraction(0.2));
        assert_eq!(obj2.attributes, vec!["happy".to_string()]);
        assert_eq!(obj2.layers.len(), 2);
    }

    #[test]
    fn inline_atl_zoom_and_builtin_align_preserve_tag_transform() {
        let mut catalog = DisplayableCatalog::default();
        catalog.register_builtins();
        catalog.transforms.insert(
            "pose".into(),
            vec![AtlStmt::Properties(vec![
                ("zoom".into(), Expr::Float(0.4)),
                ("xcenter".into(), Expr::Float(0.5)),
                ("ycenter".into(), Expr::Float(1.08)),
            ])],
        );
        catalog.transforms.insert(
            "pose_close".into(),
            vec![AtlStmt::Properties(vec![
                ("zoom".into(), Expr::Float(0.48)),
                ("xcenter".into(), Expr::Float(0.5)),
                ("ycenter".into(), Expr::Float(1.3)),
            ])],
        );
        catalog.tag_transforms.insert("heroine".into(), "pose".into());
        catalog.layered_images.insert(
            "heroine".into(),
            LayeredImageDecl {
                name: "heroine".into(),
                zoom: None,
                always: vec![Expr::Str("heroine/base.png".into())],
                groups: vec![],
                standalone_attrs: vec![],
            },
        );

        let mut ctx = MapEvalContext::default();
        let mut scene = SceneState::default();

        // 1. 显式 `at center` / `at left` 应保留 `tag_transform` 的 zoom=0.4 与 ycenter=1.08
        scene.apply_show(
            &ImageSpec {
                name: vec!["heroine".into()],
                at: vec![Expr::Ident("left".into())],
                alias: None,
                behind: vec![],
                onlayer: None,
                zorder: None,
            },
            &[],
            &catalog,
            &mut ctx,
        );
        let o0 = &scene.layers["master"][0];
        assert!((o0.transform.zoom - 0.4).abs() < 1e-4, "zoom={}", o0.transform.zoom);
        assert_eq!(o0.transform.xpos, PosCoord::Fraction(0.25));
        assert_eq!(o0.transform.ypos, PosCoord::Fraction(1.08));

        // 2. 切到 pose_close (zoom=0.48) 再叠加内联 ATL `zoom 1.0 -> ease 0.2 zoom 1.2`
        scene.apply_show(
            &ImageSpec {
                name: vec!["heroine".into()],
                at: vec![Expr::Ident("pose_close".into())],
                alias: None,
                behind: vec![],
                onlayer: None,
                zorder: None,
            },
            &[],
            &catalog,
            &mut ctx,
        );
        scene.apply_show(
            &ImageSpec {
                name: vec!["heroine".into()],
                at: vec![],
                alias: None,
                behind: vec![],
                onlayer: None,
                zorder: None,
            },
            &[
                AtlStmt::Properties(vec![("zoom".into(), Expr::Float(1.0))]),
                AtlStmt::Interpolate {
                    warper: "ease".into(),
                    duration: Expr::Float(0.2),
                    properties: vec![("zoom".into(), Expr::Float(1.2))],
                },
            ],
            &catalog,
            &mut ctx,
        );
        for _ in 0..10 {
            scene.tick(0.05, &mut ctx);
        }
        let o1 = &scene.layers["master"][0];
        assert!(
            (o1.transform.zoom - 0.576).abs() < 1e-3,
            "期望 0.48*1.2=0.576，实际 {}",
            o1.transform.zoom
        );

        // 3. 紧接着第二段内联 ATL `zoom 1.2 -> ease 0.2 zoom 1.0` 应回到 0.48 而非叠乘到 0.6912
        scene.apply_show(
            &ImageSpec {
                name: vec!["heroine".into()],
                at: vec![],
                alias: None,
                behind: vec![],
                onlayer: None,
                zorder: None,
            },
            &[
                AtlStmt::Properties(vec![("zoom".into(), Expr::Float(1.2))]),
                AtlStmt::Interpolate {
                    warper: "ease".into(),
                    duration: Expr::Float(0.2),
                    properties: vec![("zoom".into(), Expr::Float(1.0))],
                },
            ],
            &catalog,
            &mut ctx,
        );
        for _ in 0..10 {
            scene.tick(0.05, &mut ctx);
        }
        let o2 = &scene.layers["master"][0];
        assert!(
            (o2.transform.zoom - 0.48).abs() < 1e-3,
            "期望回到 0.48*1.0=0.48，实际 {}",
            o2.transform.zoom
        );
    }

    #[test]
    fn test_squint_overlay_smooth_enter_and_reversed_exit() {
        let mut sq = SquintOverlayState::enter();
        assert_eq!(sq.phase, SquintPhase::Entering);
        assert_eq!(sq.sample(), (0.0, 0.0));

        // 紧接的第一句对白到来：不应打断 Entering 滑入+淡入过渡
        sq.on_dialogue_shown();
        assert_eq!(sq.phase, SquintPhase::Entering);
        assert_eq!(sq.dialogues_remaining, 0);

        // 入场中段（0.23s / 0.46s）：上下同时滑入且同步淡入
        assert!(sq.tick(0.23));
        assert_eq!(sq.phase, SquintPhase::Entering);
        let (p_mid_in, a_mid_in) = sq.sample();
        assert!(
            p_mid_in > 0.3 && p_mid_in < 0.95,
            "入场中段 progress 应平滑递增: {p_mid_in}"
        );
        assert!(
            a_mid_in > 0.3 && a_mid_in < 0.99,
            "入场中段 alpha 应平滑淡入: {a_mid_in}"
        );

        // 入场结束后进入 Holding
        assert!(sq.tick(0.30));
        assert_eq!(sq.phase, SquintPhase::Holding { dialogues_remaining: 0 });
        assert_eq!(sq.sample(), (1.0, 1.0));

        // 下一句对白到来：进入 Exiting，反向滑出且淡出
        sq.on_dialogue_shown();
        assert_eq!(sq.phase, SquintPhase::Exiting);
        assert!(sq.tick(0.19));
        let (p_mid_out, a_mid_out) = sq.sample();
        assert!(
            p_mid_out > 0.1 && p_mid_out < 0.9,
            "退出中段 progress 应反向滑出: {p_mid_out}"
        );
        assert!(
            a_mid_out > 0.05 && a_mid_out < 0.85,
            "退出中段 alpha 应同步淡出: {a_mid_out}"
        );

        // 退出结束返回 false，由 SceneState 自动移除遮罩
        assert!(!sq.tick(0.25));
    }

    #[test]
    fn sks_same_resource_reuses_stage_slot_without_splitting() {
        use saki_script::{SksCharacterDecl, SksPoseDecl};

        let mut catalog = DisplayableCatalog::default();
        catalog.sks_characters.insert(
            "x".into(),
            SksCharacterDecl {
                id: "x".into(),
                display_name: "主角".into(),
                resource_id: "heroine".into(),
                default_pose_id: Some("auto_pose".into()),
                slot_id: None,
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        catalog.sks_poses.insert(
            "auto_pose".into(),
            SksPoseDecl {
                id: "auto_pose".into(),
                scale: 0.9,
                xcenter: 0.5,
                ycenter: 0.5,
                anchor: "auto".into(),
            },
        );

        let mut ctx = MapEvalContext::default();
        let mut scene = SceneState::default();

        // 1. 先按资源 ID 出场：`show heroine pose1 happy`
        scene.apply_sks_show(
            "heroine",
            Some("pose1"),
            Some("happy"),
            None,
            None,
            None,
            &catalog,
            &mut ctx,
        );
        assert_eq!(scene.layers["master"].len(), 1);
        assert_eq!(scene.layers["master"][0].transform.xpos, PosCoord::Fraction(0.5));

        // 2. 再按角色别名切换表情：`x smug` — 应复用同一主角对象，绝不分裂出第二个角色
        scene.apply_sks_show(
            "x",
            None,
            Some("smug"),
            None,
            None,
            None,
            &catalog,
            &mut ctx,
        );
        let objs = &scene.layers["master"];
        assert_eq!(objs.len(), 1, "同资源角色应复用同一舞台槽位，不应分裂为 2 人");
        assert_eq!(objs[0].sks_resource_id.as_deref(), Some("heroine"));
        assert_eq!(objs[0].sks_pose.as_deref(), Some("pose1"));
        assert_eq!(objs[0].sks_expression.as_deref(), Some("smug"));
        assert_eq!(objs[0].transform.xpos, PosCoord::Fraction(0.5));

        // 3. 若声明了显式不同 slot:，则应保持独立槽位不合并
        catalog.sks_characters.insert(
            "x_clone".into(),
            SksCharacterDecl {
                id: "x_clone".into(),
                display_name: "主角分身".into(),
                resource_id: "heroine".into(),
                default_pose_id: Some("auto_pose".into()),
                slot_id: Some("right_slot".into()),
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        scene.apply_sks_show(
            "x_clone",
            Some("pose2"),
            Some("sad"),
            None,
            None,
            None,
            &catalog,
            &mut ctx,
        );
        assert_eq!(scene.layers["master"].len(), 2);
    }

    #[test]
    fn sks_scene_layer_params_gui_fallback_canvas_lifecycle_and_show_clears_stale_atl() {
        use saki_assets::{AssetError, AssetStore};
        use saki_script::{SksAnimKeyframe, SksAnimationDecl};
        use std::path::PathBuf;

        struct MemStore(Vec<String>);
        impl AssetStore for MemStore {
            fn read_bytes(&self, _: &str) -> Result<Vec<u8>, AssetError> {
                Ok(Vec::new())
            }
            fn exists(&self, p: &str) -> bool {
                self.0.iter().any(|f| f == p)
            }
            fn list_files(&self) -> Vec<String> {
                self.0.clone()
            }
            fn resolve_disk_path(&self, _: &str) -> Option<PathBuf> {
                None
            }
        }

        let store = MemStore(vec![
            "Assets/images/backgrounds/chapter0.webp".into(),
            "Assets/gui/title.webp".into(),
            "Assets/images/characters/heroine-pose1.webp".into(),
            "Assets/images/characters/heroine-happy.webp".into(),
            "Assets/images/characters/heroine-sad.webp".into(),
        ]);

        let mut catalog = DisplayableCatalog::default();
        catalog.sks_assets = SksAssetIndex::build_from_store(&store);
        assert_eq!(
            catalog.sks_assets.find_background("title"),
            Some("Assets/gui/title.webp")
        );

        catalog.sks_characters.insert(
            "x".into(),
            SksCharacterDecl {
                id: "x".into(),
                display_name: "主角".into(),
                resource_id: "heroine".into(),
                default_pose_id: None,
                slot_id: None,
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        catalog.sks_animations.insert(
            "hop".into(),
            SksAnimationDecl {
                name: "hop".into(),
                profile: "character".into(),
                preset_properties: Vec::new(),
                keyframes: vec![SksAnimKeyframe {
                    kind: "ease".into(),
                    duration: 1.0,
                    properties: vec![("ycenter".into(), -0.05)],
                }],
            },
        );

        let mut scene = SceneState::default();
        let mut ctx = MapEvalContext::default();

        // 1. 多图层参数解析 + gui/ 回退
        scene.apply_sks_scene(
            "chapter0",
            &[
                "chapter0".into(),
                "title:bottom=0.0 left=0.0 zoom=0.3".into(),
            ],
            None,
            None,
            &catalog,
            &mut ctx,
        );
        let objs = &scene.layers["master"];
        assert_eq!(objs.len(), 2);
        assert!(objs[0].layers[0].fit_to_viewport);
        assert_eq!(
            objs[1].layers[0].source,
            LayerSource::Image("Assets/gui/title.webp".into())
        );
        assert!(!objs[1].layers[0].fit_to_viewport);
        assert_eq!(objs[1].transform.viewport_height_scale, Some(1.0));
        assert_eq!(objs[1].transform.xpos, PosCoord::Fraction(0.0));
        assert_eq!(objs[1].transform.xanchor, PosCoord::Fraction(0.0));
        assert_eq!(objs[1].transform.ypos, PosCoord::Fraction(1.0));
        assert_eq!(objs[1].transform.yanchor, PosCoord::Fraction(1.0));
        assert!((objs[1].transform.zoom - 0.3).abs() < 1e-5);

        // 2. 切表情且无新 an 动画时清空旧 atl
        scene.apply_sks_show(
            "x",
            Some("pose1"),
            Some("happy"),
            None,
            Some("hop"),
            None,
            &catalog,
            &mut ctx,
        );
        let x_obj = scene.layers["master"]
            .iter()
            .find(|o| !o.is_scene_bg)
            .unwrap();
        assert!(x_obj.atl.is_some(), "带 an 动画应挂载 atl");

        scene.apply_sks_show(
            "x",
            None,
            Some("sad"),
            None,
            None,
            None,
            &catalog,
            &mut ctx,
        );
        let x_obj2 = scene.layers["master"]
            .iter()
            .find(|o| !o.is_scene_bg)
            .unwrap();
        assert!(x_obj2.atl.is_none(), "无新动画切表情时必须清空旧 atl");

        // 3. ScriptCanvasState 生命周期
        scene.start_script_canvas("demo.wait_canvas", 0.25, true, true);
        let rev1 = scene.active_canvas.as_ref().unwrap().revision;
        assert!(rev1 >= 1);
        scene.tick(0.1, &mut ctx);
        assert!(scene.active_canvas.is_some());
        assert!((scene.active_canvas.as_ref().unwrap().elapsed - 0.1).abs() < 1e-4);
        scene.tick(0.1, &mut ctx);
        scene.tick(0.1, &mut ctx);
        assert!(
            scene.active_canvas.is_none(),
            "clear_on_end=true 到时后应自动清除"
        );

        scene.start_script_canvas("demo.wait_canvas", 1.0, true, false);
        let rev2 = scene.active_canvas.as_ref().unwrap().revision;
        assert!(rev2 > rev1);
        scene.finish_script_canvas();
        let kept = scene.active_canvas.as_ref().unwrap();
        assert!(!kept.wait);
        assert!((kept.elapsed - 1.0).abs() < 1e-4);
        scene.clear_script_canvas();
        assert!(scene.active_canvas.is_none());
    }

    #[test]
    fn blink_locks_old_scene_on_first_frame_and_current_sks_scene_info_tracks_bg_and_cg() {
        use saki_assets::{AssetError, AssetStore};
        use std::path::PathBuf;

        struct MemStore(Vec<String>);
        impl AssetStore for MemStore {
            fn read_bytes(&self, _: &str) -> Result<Vec<u8>, AssetError> {
                Ok(Vec::new())
            }
            fn exists(&self, p: &str) -> bool {
                self.0.iter().any(|f| f == p)
            }
            fn list_files(&self) -> Vec<String> {
                self.0.clone()
            }
            fn resolve_disk_path(&self, _: &str) -> Option<PathBuf> {
                None
            }
        }

        let store = MemStore(vec![
            "Assets/images/backgrounds/bl.webp".into(),
            "Assets/images/backgrounds/home-asa.webp".into(),
            "Assets/images/cg/cg1-pose1.webp".into(),
        ]);
        let mut catalog = DisplayableCatalog::default();
        catalog.sks_assets = SksAssetIndex::build_from_store(&store);
        let mut ctx = MapEvalContext::default();
        let mut scene = SceneState::default();

        // 1. 初始空场景
        assert_eq!(scene.current_sks_scene_info(), (false, false, None));

        // 2. 连续两句 apply_sks_scene("bl", ...) 应准确返回同背景匹配信息
        scene.apply_sks_scene("bl", &[], None, None, &catalog, &mut ctx);
        let (has_bg1, has_cg1, bg1) = scene.current_sks_scene_info();
        assert!(has_bg1);
        assert!(!has_cg1);
        assert_eq!(bg1.as_deref(), Some("bl"));
        let is_same_bg = bg1.as_deref() == Some("bl");
        assert!(is_same_bg);

        scene.apply_sks_scene("bl", &[], None, None, &catalog, &mut ctx);
        let (has_bg2, has_cg2, bg2) = scene.current_sks_scene_info();
        assert!(has_bg2);
        assert!(!has_cg2);
        assert_eq!(bg2.as_deref(), Some("bl"));
        assert_eq!(bg1, bg2);

        // 3. 带空格背景名 "home asa" 也能与脚本保持一致
        scene.apply_sks_scene("home asa", &[], None, None, &catalog, &mut ctx);
        let (has_bg3, has_cg3, bg3) = scene.current_sks_scene_info();
        assert!(has_bg3);
        assert!(!has_cg3);
        assert_eq!(bg3.as_deref(), Some("home asa"));

        // 4. 叠加 CG 后 has_cg 变为 true，且仍保留背景信息
        scene.apply_sks_cg("cg1", Some("pose1"), None, None, None, None, &catalog, &mut ctx);
        let (has_bg4, has_cg4, bg4) = scene.current_sks_scene_info();
        assert!(has_bg4);
        assert!(has_cg4);
        assert_eq!(bg4.as_deref(), Some("home asa"));

        // 5. Blink 转场 elapsed == 0.0 时 render_old_scene_only 必须为 true，防止首帧闪烁
        assert!(scene.trigger_transition(TransitionKind::Blink { duration: 0.8 }));
        let fx0 = scene.transition_effects();
        assert!((fx0.blink_progress - 0.0).abs() < 1e-6);
        assert!(fx0.render_old_scene_only);
        for _ in 0..5 {
            scene.tick(0.09, &mut ctx);
        }
        let fx1 = scene.transition_effects();
        assert!(fx1.blink_progress >= 0.5);
        assert!(!fx1.render_old_scene_only);
    }

    #[test]
    fn sks_show_pose_tween_fade_in_hide_fade_out_and_settle_for_snapshot() {
        use saki_assets::{AssetError, AssetStore};
        use saki_script::{SksAnimKeyframe, SksAnimationDecl, SksCharacterDecl, SksPoseDecl};
        use std::path::PathBuf;

        struct MemStore(Vec<String>);
        impl AssetStore for MemStore {
            fn read_bytes(&self, _: &str) -> Result<Vec<u8>, AssetError> {
                Ok(Vec::new())
            }
            fn exists(&self, p: &str) -> bool {
                self.0.iter().any(|f| f == p)
            }
            fn list_files(&self) -> Vec<String> {
                self.0.clone()
            }
            fn resolve_disk_path(&self, _: &str) -> Option<PathBuf> {
                None
            }
        }

        let store = MemStore(vec![
            "Assets/images/backgrounds/bl.webp".into(),
            "Assets/images/characters/heroine-pose1.webp".into(),
            "Assets/images/characters/heroine-happy.webp".into(),
            "Assets/images/characters/heroine-sad.webp".into(),
            "Assets/images/characters/partner-pose1.webp".into(),
            "Assets/images/characters/partner-serious.webp".into(),
        ]);
        let mut catalog = DisplayableCatalog::default();
        catalog.sks_assets = SksAssetIndex::build_from_store(&store);
        catalog.sks_characters.insert(
            "x".into(),
            SksCharacterDecl {
                id: "x".into(),
                display_name: "主角".into(),
                resource_id: "heroine".into(),
                default_pose_id: Some("heroine_pose".into()),
                slot_id: None,
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        catalog.sks_characters.insert(
            "s".into(),
            SksCharacterDecl {
                id: "s".into(),
                display_name: "同伴".into(),
                resource_id: "partner".into(),
                default_pose_id: Some("heroine_pose".into()),
                slot_id: None,
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        catalog.sks_poses.insert(
            "heroine_pose".into(),
            SksPoseDecl {
                id: "heroine_pose".into(),
                scale: 1.3,
                xcenter: 0.5,
                ycenter: 0.7,
                anchor: "auto".into(),
            },
        );
        catalog.sks_poses.insert(
            "heroine_pose_zoom".into(),
            SksPoseDecl {
                id: "heroine_pose_zoom".into(),
                scale: 1.8,
                xcenter: 0.5,
                ycenter: 0.9,
                anchor: "auto".into(),
            },
        );
        catalog.sks_animations.insert(
            "jump".into(),
            SksAnimationDecl {
                name: "jump".into(),
                profile: "character".into(),
                preset_properties: Vec::new(),
                keyframes: vec![
                    SksAnimKeyframe {
                        kind: "ease".into(),
                        duration: 0.12,
                        properties: vec![("ycenter".into(), -0.05)],
                    },
                    SksAnimKeyframe {
                        kind: "ease".into(),
                        duration: 0.12,
                        properties: vec![("ycenter".into(), 0.0)],
                    },
                ],
            },
        );

        let mut ctx = MapEvalContext::default();
        let mut scene = SceneState::default();
        scene.apply_sks_scene("bl", &[], None, None, &catalog, &mut ctx);

        fn find_char<'a>(sc: &'a SceneState, tag: &str) -> Option<&'a SceneObject> {
            sc.layers
                .get("master")
                .and_then(|v| v.iter().find(|o| !o.is_scene_bg && o.tag == tag))
        }

        // 1. 首次 show 300ms 淡入
        scene.apply_sks_show("x", Some("pose1"), Some("happy"), None, None, None, &catalog, &mut ctx);
        {
            let x = find_char(&scene, "x").unwrap();
            assert!((x.transform.alpha - 0.0).abs() < 1e-6);
            assert!(x.opacity_tween.is_some());
            assert!(x.pose_tween.is_none());
            assert!(x.previous_layers.is_none());
            assert_eq!(x.transform.xpos, PosCoord::Fraction(0.5));
        }
        for _ in 0..3 {
            scene.tick(0.05, &mut ctx);
        }
        {
            let x = find_char(&scene, "x").unwrap();
            assert!(x.transform.alpha > 0.4 && x.transform.alpha < 0.6);
            assert!(x.opacity_tween.is_some());
        }
        for _ in 0..3 {
            scene.tick(0.05, &mut ctx);
        }
        {
            let x = find_char(&scene, "x").unwrap();
            assert!((x.transform.alpha - 1.0).abs() < 1e-5);
            assert!(x.opacity_tween.is_none());
        }

        // 2. 多角色自动站位：新增角色 s 直接定位 0.75 淡入，老角色 x 平滑 500ms 滑移到 0.25
        scene.apply_sks_show("s", Some("pose1"), Some("serious"), None, None, None, &catalog, &mut ctx);
        {
            let x = find_char(&scene, "x").unwrap();
            let s = find_char(&scene, "s").unwrap();
            assert_eq!(s.transform.xpos, PosCoord::Fraction(0.75));
            assert!(s.pose_tween.is_none());
            assert!((s.transform.alpha - 0.0).abs() < 1e-6);
            assert!(s.opacity_tween.is_some());

            assert_eq!(x.transform.xpos, PosCoord::Fraction(0.5));
            let pt = x.pose_tween.as_ref().expect("老角色应挂上 0.50s 站位滑移补间");
            assert!((pt.duration - 0.50).abs() < 1e-5);
            assert_eq!(pt.to.xpos, PosCoord::Fraction(0.25));
        }
        for _ in 0..5 {
            scene.tick(0.05, &mut ctx);
        }
        {
            let x = find_char(&scene, "x").unwrap();
            let x_val = x.transform.xpos.as_f32_raw();
            assert!(x_val > 0.30 && x_val < 0.45, "0.25s 时 x 应平滑滑至中段: {x_val}");
        }
        for _ in 0..5 {
            scene.tick(0.05, &mut ctx);
        }
        {
            let x = find_char(&scene, "x").unwrap();
            let s = find_char(&scene, "s").unwrap();
            assert_eq!(x.transform.xpos, PosCoord::Fraction(0.25));
            assert!(x.pose_tween.is_none());
            assert!((s.transform.alpha - 1.0).abs() < 1e-5);
            assert!(s.opacity_tween.is_none());
        }

        // 3. 切至 heroine_pose_zoom + 表情 sad，再切回 heroine_pose + an jump：先 300ms 平滑补间再播 jump
        scene.apply_sks_show(
            "x",
            None,
            Some("sad"),
            Some("heroine_pose_zoom"),
            None,
            None,
            &catalog,
            &mut ctx,
        );
        {
            let x = find_char(&scene, "x").unwrap();
            assert!(x.previous_layers.is_some());
            assert!((x.local_dissolve_duration - 0.30).abs() < 1e-5);
            assert!(x.pose_tween.is_some());
        }
        for _ in 0..6 {
            scene.tick(0.05, &mut ctx);
        }
        {
            let x = find_char(&scene, "x").unwrap();
            assert!(x.previous_layers.is_none());
            assert!(x.pose_tween.is_none());
            assert_eq!(x.transform.viewport_height_scale, Some(1.8));
            assert_eq!(x.transform.ypos, PosCoord::Fraction(0.9));
        }

        scene.apply_sks_show(
            "x",
            None,
            Some("sad"),
            Some("heroine_pose"),
            Some("jump"),
            None,
            &catalog,
            &mut ctx,
        );
        {
            let x = find_char(&scene, "x").unwrap();
            assert!(x.previous_layers.is_none(), "同图层不应重播溶解");
            assert!(x.pose_tween.is_some());
            assert!(x.atl.is_some());
            assert_eq!(x.transform.viewport_height_scale, Some(1.8));
        }
        // 补间走一半（0.15s）：未完成 pose_tween 前不推进 jump
        for _ in 0..3 {
            scene.tick(0.05, &mut ctx);
        }
        {
            let x = find_char(&scene, "x").unwrap();
            let vhs = x.transform.viewport_height_scale.unwrap();
            assert!(vhs > 1.35 && vhs < 1.75, "补间中段 scale={vhs}");
            let yv = x.transform.ypos.as_f32_raw();
            assert!(yv > 0.72 && yv < 0.88, "pose_tween 未完时不提前播 jump: y={yv}");
            assert!(x.pose_tween.is_some());
        }
        // 走完剩下 0.15s：pose_tween 完成到 1.3 / 0.7，随后开始 jump
        for _ in 0..3 {
            scene.tick(0.05, &mut ctx);
        }
        {
            let x = find_char(&scene, "x").unwrap();
            assert!(x.pose_tween.is_none());
            assert!((x.transform.viewport_height_scale.unwrap() - 1.3).abs() < 1e-4);
            assert!((x.transform.ypos.as_f32_raw() - 0.7).abs() < 1e-4);
            assert!(x.atl.is_some());
        }
        // 再走 0.10s：jump 正在上跳 (ypos < 0.7)
        scene.tick(0.10, &mut ctx);
        {
            let x = find_char(&scene, "x").unwrap();
            assert!(x.transform.ypos.as_f32_raw() < 0.69, "pose_tween 结束后应接续 jump");
        }
        for _ in 0..4 {
            scene.tick(0.05, &mut ctx);
        }
        {
            let x = find_char(&scene, "x").unwrap();
            assert!(x.atl.is_none());
            assert!((x.transform.ypos.as_f32_raw() - 0.7).abs() < 1e-4);
        }

        // 4. 非立即 hide 250ms 淡出自动移除并触发重排
        scene.apply_sks_hide("s", false, &catalog);
        {
            let s = find_char(&scene, "s").unwrap();
            let x = find_char(&scene, "x").unwrap();
            assert!(s.hiding);
            assert!(s.opacity_tween.is_some());
            assert_eq!(x.transform.xpos, PosCoord::Fraction(0.25));
        }
        for _ in 0..2 {
            scene.tick(0.06, &mut ctx);
        }
        {
            let s = find_char(&scene, "s").unwrap();
            assert!(s.transform.alpha > 0.05 && s.transform.alpha < 0.95);
            assert_eq!(find_char(&scene, "x").unwrap().transform.xpos, PosCoord::Fraction(0.25));
        }
        for _ in 0..3 {
            scene.tick(0.05, &mut ctx);
        }
        assert!(find_char(&scene, "s").is_none(), "250ms 淡出完毕应移除隐藏对象");
        {
            let x = find_char(&scene, "x").unwrap();
            let pt = x.pose_tween.as_ref().expect("移除 s 后 x 应启动 0.50s 居中滑移");
            assert_eq!(pt.to.xpos, PosCoord::Fraction(0.5));
        }
        for _ in 0..10 {
            scene.tick(0.05, &mut ctx);
        }
        assert_eq!(find_char(&scene, "x").unwrap().transform.xpos, PosCoord::Fraction(0.5));

        // 5. settle_for_snapshot 清空残留动画态 & apply_rollback_character_transitions 恢复过渡
        let live_prev = scene.clone();
        scene.apply_sks_show("s", Some("pose1"), Some("serious"), None, None, None, &catalog, &mut ctx);
        scene.apply_sks_hide("s", false, &catalog);
        scene.apply_sks_show(
            "x",
            None,
            Some("happy"),
            Some("heroine_pose_zoom"),
            Some("jump"),
            None,
            &catalog,
            &mut ctx,
        );
        scene.trigger_transition(TransitionKind::Dissolve { duration: 0.5 });

        let mut settled = scene.clone();
        settled.settle_for_snapshot();
        assert!(settled.active_transition.is_none());
        assert!(settled.pending_transition_from.is_none());
        assert!(find_char(&settled, "s").is_none(), "快照应清除 hiding 对象");
        {
            let x = find_char(&settled, "x").unwrap();
            assert!(x.pose_tween.is_none());
            assert!(x.opacity_tween.is_none());
            assert!(x.previous_layers.is_none());
            assert!(x.atl.is_none());
            assert_eq!(x.transform.xpos, PosCoord::Fraction(0.5));
            assert!((x.transform.viewport_height_scale.unwrap() - 1.8).abs() < 1e-4);
            assert!((x.transform.alpha - 1.0).abs() < 1e-5);
        }

        // 回滚过渡：从 live_prev（sad + heroine_pose）回滚/切换到 settled（happy + heroine_pose_zoom）
        settled.apply_rollback_character_transitions(&live_prev);
        {
            let x = find_char(&settled, "x").unwrap();
            assert!(x.previous_layers.is_some());
            assert!((x.local_dissolve_duration - 0.25).abs() < 1e-5);
            assert!(x.pose_tween.is_some());
            assert!((x.pose_tween.as_ref().unwrap().duration - 0.25).abs() < 1e-5);
        }
    }

    #[test]
    fn apply_sks_scene_resolves_single_cg_from_images_cg_with_bg_priority() {
        use saki_assets::{AssetError, AssetStore};
        use std::path::PathBuf;

        struct MemStore(Vec<String>);
        impl AssetStore for MemStore {
            fn read_bytes(&self, _: &str) -> Result<Vec<u8>, AssetError> {
                Ok(Vec::new())
            }
            fn exists(&self, p: &str) -> bool {
                self.0.iter().any(|f| f == p)
            }
            fn list_files(&self) -> Vec<String> {
                self.0.clone()
            }
            fn resolve_disk_path(&self, _: &str) -> Option<PathBuf> {
                None
            }
        }

        let dup_store = MemStore(vec![
            "images/backgrounds/conflict.webp".into(),
            "images/cg/conflict.webp".into(),
        ]);
        let dup_err = SksAssetIndex::try_build_from_store(&dup_store)
            .expect_err("跨目录重名图片必须报错");
        assert_eq!(dup_err.len(), 1);
        assert_eq!(dup_err[0].stem, "conflict");
        assert_eq!(
            dup_err[0].paths,
            vec![
                "images/backgrounds/conflict.webp".to_string(),
                "images/cg/conflict.webp".to_string(),
            ]
        );

        let store = MemStore(vec![
            "images/backgrounds/school.webp".into(),
            "images/cg/jojo.webp".into(),
            "images/cg/cg_cp0_q1.webp".into(),
            "images/custom/food/kurokajitsu.webp".into(),
            "images/story/heroine-pose1.webp".into(),
            "images/story/heroine-happy.webp".into(),
            "images/art/ending-1.webp".into(),
        ]);
        let mut catalog = DisplayableCatalog::default();
        catalog.sks_assets = SksAssetIndex::try_build_from_store(&store)
            .expect("无重名图片应构建成功");
        let mut ctx = MapEvalContext::default();
        let mut scene = SceneState::default();

        // 1. 标准 backgrounds/ 与自定义子目录均可在 scene 中直接命中
        scene.apply_sks_scene("school", &[], None, None, &catalog, &mut ctx);
        let school_objs = &scene.layers["master"];
        assert_eq!(school_objs.len(), 1);
        assert!(school_objs[0].is_scene_bg);
        assert_eq!(school_objs[0].layers.len(), 1);
        assert_eq!(
            school_objs[0].layers[0].source,
            LayerSource::Image("images/backgrounds/school.webp".into())
        );
        assert!(school_objs[0].layers[0].fit_to_viewport);

        // 2. 仅存在于 images/cg/ 的单张 CG：`scene jojo with diss` 路径
        scene.apply_sks_scene("jojo", &[], None, None, &catalog, &mut ctx);
        if let Some(tr) = parse_sks_transition("diss") {
            scene.trigger_transition(tr);
        }
        let jojo_objs = &scene.layers["master"];
        assert_eq!(jojo_objs.len(), 1);
        assert_eq!(jojo_objs[0].tag, "bg");
        assert!(jojo_objs[0].is_scene_bg);
        assert_eq!(jojo_objs[0].layers.len(), 1);
        assert_eq!(
            jojo_objs[0].layers[0].source,
            LayerSource::Image("images/cg/jojo.webp".into())
        );
        assert!(jojo_objs[0].layers[0].fit_to_viewport);

        // 3. `cg_cp0_q1` 与任意子目录 `kurokajitsu` 同样正常创建全屏背景对象
        scene.apply_sks_scene("cg_cp0_q1", &[], None, None, &catalog, &mut ctx);
        let q1_objs = &scene.layers["master"];
        assert_eq!(q1_objs.len(), 1);
        assert!(q1_objs[0].is_scene_bg);
        assert_eq!(
            q1_objs[0].layers[0].source,
            LayerSource::Image("images/cg/cg_cp0_q1.webp".into())
        );
        assert!(q1_objs[0].layers[0].fit_to_viewport);

        scene.apply_sks_scene("kurokajitsu", &[], None, None, &catalog, &mut ctx);
        let custom_bg_objs = &scene.layers["master"];
        assert_eq!(
            custom_bg_objs[0].layers[0].source,
            LayerSource::Image("images/custom/food/kurokajitsu.webp".into())
        );

        // 4. show 与 cg 同样自动命中 images/ 任意子目录中的多层立绘与插画
        scene.apply_sks_show(
            "heroine",
            Some("pose1"),
            Some("happy"),
            None,
            None,
            None,
            &catalog,
            &mut ctx,
        );
        let heroine_obj = scene.layers["master"]
            .iter()
            .find(|o| o.tag == "heroine")
            .expect("heroine 应出场");
        let heroine_paths: Vec<&str> = heroine_obj
            .layers
            .iter()
            .filter_map(|l| match &l.source {
                LayerSource::Image(p) => Some(p.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            heroine_paths,
            vec![
                "images/story/heroine-pose1.webp",
                "images/story/heroine-happy.webp",
            ]
        );

        scene.apply_sks_cg("ending", Some("1"), None, None, None, None, &catalog, &mut ctx);
        let cg_obj = scene.layers["master"]
            .iter()
            .find(|o| o.is_cg)
            .expect("ending CG 应出场");
        assert_eq!(
            cg_obj.layers[0].source,
            LayerSource::Image("images/art/ending-1.webp".into())
        );
        assert!(cg_obj.layers[0].fit_to_viewport);
    }

    #[test]
    fn apply_sks_scene_resolves_items_fallback_to_image_layer() {
        use saki_assets::{AssetError, AssetStore};
        use std::path::PathBuf;

        struct MemStore(Vec<String>);
        impl AssetStore for MemStore {
            fn read_bytes(&self, _: &str) -> Result<Vec<u8>, AssetError> {
                Ok(Vec::new())
            }
            fn exists(&self, p: &str) -> bool {
                self.0.iter().any(|f| f == p)
            }
            fn list_files(&self) -> Vec<String> {
                self.0.clone()
            }
            fn resolve_disk_path(&self, _: &str) -> Option<PathBuf> {
                None
            }
        }

        let store = MemStore(vec![
            "images/items/kurokajitsu.webp".into(),
            "images/items/xiayo-water.webp".into(),
        ]);
        let mut catalog = DisplayableCatalog::default();
        catalog.sks_assets = SksAssetIndex::build_from_store(&store);
        let mut ctx = MapEvalContext::default();
        let mut scene = SceneState::default();

        // 1. 直接写物件名 `kurokajitsu` 解析为全屏图片图层而非空图层
        scene.apply_sks_scene("kurokajitsu", &[], None, None, &catalog, &mut ctx);
        let kuro_objs = &scene.layers["master"];
        assert_eq!(kuro_objs.len(), 1);
        assert_eq!(kuro_objs[0].tag, "bg");
        assert!(kuro_objs[0].is_scene_bg);
        assert_eq!(kuro_objs[0].layers.len(), 1);
        assert_eq!(
            kuro_objs[0].layers[0].source,
            LayerSource::Image("images/items/kurokajitsu.webp".into())
        );
        assert!(kuro_objs[0].layers[0].fit_to_viewport);

        // 2. 带空格物件名 `xiayo water` 通过连字符规范化命中 `images/items/xiayo-water.webp`
        scene.apply_sks_scene("xiayo water", &[], None, None, &catalog, &mut ctx);
        let water_objs = &scene.layers["master"];
        assert_eq!(water_objs.len(), 1);
        assert_eq!(water_objs[0].tag, "bg");
        assert!(water_objs[0].is_scene_bg);
        assert_eq!(water_objs[0].layers.len(), 1);
        assert_eq!(
            water_objs[0].layers[0].source,
            LayerSource::Image("images/items/xiayo-water.webp".into())
        );
        assert!(water_objs[0].layers[0].fit_to_viewport);
    }

    #[test]
    fn silhouette_mask_reveal_rotation_resource_slot_and_scene_config() {
        use saki_script::{SksAnimKeyframe, SksAnimationDecl, SksCharacterDecl, SksPoseDecl};

        let mut catalog = DisplayableCatalog::default();
        catalog.sks_characters.insert(
            "slot_a".into(),
            SksCharacterDecl {
                id: "slot_a".into(),
                display_name: "角色甲".into(),
                resource_id: "res_1".into(),
                default_pose_id: Some("pose".into()),
                slot_id: Some("slot_a".into()),
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        catalog.sks_characters.insert(
            "slot_a_unknown".into(),
            SksCharacterDecl {
                id: "slot_a_unknown".into(),
                display_name: "神秘角色".into(),
                resource_id: "res_1".into(),
                default_pose_id: Some("pose".into()),
                slot_id: Some("slot_a".into()),
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        catalog.sks_characters.insert(
            "slot_a_alt".into(),
            SksCharacterDecl {
                id: "slot_a_alt".into(),
                display_name: "角色甲".into(),
                resource_id: "res_2".into(),
                default_pose_id: Some("pose".into()),
                slot_id: Some("slot_a".into()),
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        catalog.sks_characters.insert(
            "heroine".into(),
            SksCharacterDecl {
                id: "heroine".into(),
                display_name: "角色乙".into(),
                resource_id: "heroine".into(),
                default_pose_id: Some("pose".into()),
                slot_id: Some("heroine".into()),
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        catalog.sks_characters.insert(
            "heroine_shadow_1".into(),
            SksCharacterDecl {
                id: "heroine_shadow_1".into(),
                display_name: "".into(),
                resource_id: "heroine".into(),
                default_pose_id: Some("pose".into()),
                slot_id: Some("heroine_shadow_1".into()),
                default_animation: None,
                default_animation_repeat: None,
            },
        );

        catalog.sks_poses.insert(
            "pose".into(),
            SksPoseDecl {
                id: "pose".into(),
                scale: 2.7,
                xcenter: 0.5,
                ycenter: 1.42,
                anchor: "center".into(),
            },
        );
        catalog.sks_poses.insert(
            "stage_right".into(),
            SksPoseDecl {
                id: "stage_right".into(),
                scale: 2.7,
                xcenter: 0.58,
                ycenter: 1.42,
                anchor: "center".into(),
            },
        );

        catalog.sks_animations.insert(
            "silhouette_unmask".into(),
            SksAnimationDecl {
                name: "silhouette_unmask".into(),
                profile: "saki".into(),
                preset_properties: vec![],
                keyframes: vec![SksAnimKeyframe {
                    kind: "ease".into(),
                    duration: 0.65,
                    properties: vec![("maskReveal".into(), 1.0)],
                }],
            },
        );
        catalog.sks_animations.insert(
            "reveal_from_bottom".into(),
            SksAnimationDecl {
                name: "reveal_from_bottom".into(),
                profile: "saki".into(),
                preset_properties: vec![("reveal".into(), 0.0)],
                keyframes: vec![SksAnimKeyframe {
                    kind: "linear".into(),
                    duration: 1.2,
                    properties: vec![("reveal".into(), 1.0)],
                }],
            },
        );
        catalog.sks_animations.insert(
            "silhouette_from_top".into(),
            SksAnimationDecl {
                name: "silhouette_from_top".into(),
                profile: "saki".into(),
                preset_properties: vec![
                    ("rotation".into(), 3.141593),
                    ("ycenter".into(), -0.45),
                ],
                keyframes: vec![SksAnimKeyframe {
                    kind: "ease".into(),
                    duration: 0.45,
                    properties: vec![("ycenter".into(), 0.0)],
                }],
            },
        );

        // 1. resolve_sks_char_target 按 resource_id 反查复用 slot_id（防止 res_1/res_2 与 slot_a 产生重影）
        let (slot1, res1, _, _, _) = resolve_sks_char_target("res_1", &catalog.sks_characters);
        assert_eq!(slot1, "slot_a");
        assert_eq!(res1, "res_1");
        let (slot2, res2, _, _, _) = resolve_sks_char_target("res_2", &catalog.sks_characters);
        assert_eq!(slot2, "slot_a");
        assert_eq!(res2, "res_2");

        let mut ctx = MapEvalContext::default();
        let mut scene = SceneState::default();
        scene.set_virtual_canvas_size(1920.0, 1080.0);
        scene.set_stage_viewport(Some([75.96, 88.94, 1768.08, 624.03]));
        scene.set_default_transition(Some("pixel".into()));
        scene.set_transition_speed_multiplier(2.0);
        assert_eq!(
            scene.resolve_default_scene_transition(),
            Some(TransitionKind::Pixel { duration: 0.8 })
        );
        assert_eq!(scene.active_stage_size(), [1768.08, 624.03]);

        // 2. 先出 slot_a，再出 res_2 复用同一槽位不重影
        scene.apply_sks_show("slot_a", Some("pose1"), Some("normal"), None, None, None, &catalog, &mut ctx);
        scene.apply_sks_show("res_2", Some("pose1"), Some("happysmile"), None, None, None, &catalog, &mut ctx);
        let slot_a_objs: Vec<&SceneObject> = scene.layers["master"]
            .iter()
            .filter(|o| o.tag == "slot_a" || o.sks_resource_id.as_deref() == Some("res_2"))
            .collect();
        assert_eq!(slot_a_objs.len(), 1, "res_2 必须复用 slot:slot_a 而非新建重影槽位");
        assert_eq!(slot_a_objs[0].sks_resource_id.as_deref(), Some("res_2"));

        // 3. 粉色剪影蒙版 + 独立槽位隔离 + silhouette_unmask 平滑插值 mask_reveal
        let pink = parse_hex_color("#FF66CC").unwrap();
        scene.apply_sks_show("heroine", Some("pose1"), Some("neutral"), Some("pose"), None, None, &catalog, &mut ctx);
        scene.apply_sks_show(
            "heroine_shadow_1",
            Some("pose1"),
            Some("neutral"),
            Some("stage_right"),
            Some("silhouette_from_top"),
            None,
            &catalog,
            &mut ctx,
        );
        assert!(scene.set_silhouette_color("slot:heroine", pink));

        let heroine = scene.layers["master"].iter().find(|o| o.tag == "heroine").unwrap();
        let shadow1 = scene.layers["master"].iter().find(|o| o.tag == "heroine_shadow_1").unwrap();
        assert_eq!(heroine.silhouette_color(), Some(pink));
        assert_eq!(heroine.mask_reveal(), 0.0);
        assert_eq!(shadow1.silhouette_color(), None, "slot:heroine 不应误伤 slot:heroine_shadow_1");
        assert!((shadow1.transform.rotate - 3.141593).abs() < 1e-4, "rotation 应为弧度制 π");

        // 触发 silhouette_unmask，剪影色应保留且 mask_reveal 随 tick 从 0 -> 1 平滑过渡
        scene.apply_sks_show(
            "heroine",
            Some("pose1"),
            Some("neutral"),
            Some("pose"),
            Some("silhouette_unmask"),
            None,
            &catalog,
            &mut ctx,
        );
        for _ in 0..4 {
            scene.tick(0.08, &mut ctx);
        }
        let heroine_mid = scene.layers["master"].iter().find(|o| o.tag == "heroine").unwrap();
        assert_eq!(heroine_mid.silhouette_color(), Some(pink));
        assert!(
            heroine_mid.mask_reveal() > 0.2 && heroine_mid.mask_reveal() < 0.9,
            "mask_reveal 中段应在 0..1 之间，实际 {}",
            heroine_mid.mask_reveal()
        );
        for _ in 0..10 {
            scene.tick(0.08, &mut ctx);
        }
        let heroine_end = scene.layers["master"].iter().find(|o| o.tag == "heroine").unwrap();
        assert!((heroine_end.mask_reveal() - 1.0).abs() < 1e-4);

        // clear_silhouette_color 清除蒙版并复位 mask_reveal
        assert!(scene.clear_silhouette_color("slot:heroine"));
        let heroine_cleared = scene.layers["master"].iter().find(|o| o.tag == "heroine").unwrap();
        assert_eq!(heroine_cleared.silhouette_color(), None);
        assert_eq!(heroine_cleared.mask_reveal(), 0.0);

        // hide heroine_shadow_1 只移除 heroine_shadow_1，不影响共享 resource_id="heroine" 的 slot:heroine
        scene.apply_sks_hide("heroine_shadow_1", true, &catalog);
        assert!(scene.layers["master"].iter().any(|o| o.tag == "heroine"));
        assert!(!scene.layers["master"].iter().any(|o| o.tag == "heroine_shadow_1"));

        // 4. reveal_from_bottom 从 0.0 线性插值到 1.0
        scene.apply_sks_show(
            "heroine",
            Some("pose1"),
            Some("neutral"),
            Some("pose"),
            Some("reveal_from_bottom"),
            None,
            &catalog,
            &mut ctx,
        );
        let heroine_r0 = scene.layers["master"].iter().find(|o| o.tag == "heroine").unwrap();
        assert!((heroine_r0.reveal_bottom() - 0.0).abs() < 1e-4);
        for _ in 0..6 {
            scene.tick(0.1, &mut ctx);
        }
        let heroine_r_mid = scene.layers["master"].iter().find(|o| o.tag == "heroine").unwrap();
        assert!(
            (heroine_r_mid.reveal_bottom() - 0.5).abs() < 0.05,
            "reveal_bottom 半程应接近 0.5，实际 {}",
            heroine_r_mid.reveal_bottom()
        );
        for _ in 0..8 {
            scene.tick(0.1, &mut ctx);
        }
        let heroine_r_end = scene.layers["master"].iter().find(|o| o.tag == "heroine").unwrap();
        assert!((heroine_r_end.reveal_bottom() - 1.0).abs() < 1e-4);

        // 5. hide memory_veil 同步清除 active_canvas
        scene.apply_sks_canvas(Some("memory_veil"));
        assert!(scene.active_canvas.is_some());
        scene.apply_sks_hide("memory_veil", false, &catalog);
        assert!(scene.active_canvas.is_none());

        // 6. transition_speed_multiplier = 2.0 使 0.8s pixel 转场在 0.4s 完成
        scene.trigger_transition(TransitionKind::Pixel { duration: 0.8 });
        for _ in 0..4 {
            scene.tick(0.08, &mut ctx);
        }
        assert!(scene.active_transition.is_some());
        scene.tick(0.09, &mut ctx);
        assert!(scene.active_transition.is_none());
    }

    #[test]
    fn auto_lighting_derives_sks_and_rpy_time_of_day_and_applies_nightboat_filters() {
        use saki_assets::{AssetError, AssetStore};
        use saki_script::{LayeredGroup, SksCharacterDecl};
        use std::path::PathBuf;

        struct MemStore(Vec<String>);
        impl AssetStore for MemStore {
            fn read_bytes(&self, _: &str) -> Result<Vec<u8>, AssetError> {
                Ok(Vec::new())
            }
            fn exists(&self, p: &str) -> bool {
                self.0.iter().any(|f| f == p)
            }
            fn list_files(&self) -> Vec<String> {
                self.0.clone()
            }
            fn resolve_disk_path(&self, _: &str) -> Option<PathBuf> {
                None
            }
        }

        let cfg = AutoLightingConfig {
            enabled: true,
            apply_matrix_filter: true,
            target_tags: Vec::new(),
            exclude_tags: vec!["bookitem".into(), "book".into()],
            dusk_keywords: vec!["yuu".into(), "sunset".into(), "dusk".into(), "黄昏".into()],
            night_keywords: vec!["yoru".into(), "night".into(), "夜晚".into()],
            custom_keywords: BTreeMap::new(),
            exact_backgrounds: BTreeMap::from([
                ("shiokegate17".into(), "dusk".into()),
                ("bl".into(), "none".into()),
            ]),
            filters: BTreeMap::from([
                (
                    "dusk".into(),
                    AutoLightingFilterSpec {
                        hex: Some("#F9DCD2".into()),
                        ..Default::default()
                    },
                ),
                (
                    "night".into(),
                    AutoLightingFilterSpec {
                        hex: Some("#C7CFE7".into()),
                        ..Default::default()
                    },
                ),
            ]),
        };
        let cfg_ref = Some(&cfg);

        // 1. SKS 与 Ren'Py 背景名匹配、抗误判及 CG 防护
        assert_eq!(derive_scene_lighting_with_config("home yuu2", None, cfg_ref).as_deref(), Some("dusk"));
        assert_eq!(derive_scene_lighting_with_config("home-yuu", None, cfg_ref).as_deref(), Some("dusk"));
        assert_eq!(derive_scene_lighting_with_config("schoolgate2-yuu", None, cfg_ref).as_deref(), Some("dusk"));
        assert_eq!(derive_scene_lighting_with_config("shiokegate17", None, cfg_ref).as_deref(), Some("dusk"));
        assert_eq!(derive_scene_lighting_with_config("sky yoru", None, cfg_ref).as_deref(), Some("night"));
        assert_eq!(derive_scene_lighting_with_config("stone-yoru", None, cfg_ref).as_deref(), Some("night"));
        assert_eq!(derive_scene_lighting_with_config("lab-yoru", None, cfg_ref).as_deref(), Some("night"));
        assert_eq!(derive_scene_lighting_with_config("stone-asa", None, cfg_ref), None);
        assert_eq!(derive_scene_lighting_with_config("schoolgate", None, cfg_ref), None);
        assert_eq!(derive_scene_lighting_with_config("bl", None, cfg_ref), None);
        assert_eq!(derive_scene_lighting_with_config("#ffffff", None, cfg_ref), None);
        assert_eq!(derive_scene_lighting_with_config("bg night_market night_market_01_day", None, cfg_ref), None);
        assert_eq!(
            derive_scene_lighting_with_config("cg_cp0_q1", Some("Assets/images/cg/cg_cp0_q1.webp"), cfg_ref),
            None
        );

        // 2. SKS 切场 + 出场着色 + 排除物件 + 转场快照隔离 + 含 group lighting 不双倍叠加
        let store = MemStore(vec![
            "Assets/images/backgrounds/schoolgate-yuu.webp".into(),
            "Assets/images/backgrounds/schoolgate.webp".into(),
            "Assets/images/backgrounds/sky-yoru.webp".into(),
            "Assets/images/characters/hero1-pose1.webp".into(),
            "Assets/images/characters/hero1-neutral.webp".into(),
            "Assets/images/characters/book-pose1.webp".into(),
        ]);
        let mut catalog = DisplayableCatalog::default();
        catalog.sks_assets = SksAssetIndex::build_from_store(&store);
        catalog.sks_characters.insert(
            "x".into(),
            SksCharacterDecl {
                id: "x".into(),
                display_name: "主角".into(),
                resource_id: "hero1".into(),
                default_pose_id: Some("pose".into()),
                slot_id: None,
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        catalog.sks_characters.insert(
            "bookitem".into(),
            SksCharacterDecl {
                id: "bookitem".into(),
                display_name: String::new(),
                resource_id: "book".into(),
                default_pose_id: None,
                slot_id: None,
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        catalog.layered_images.insert(
            "yuman".into(),
            LayeredImageDecl {
                name: "yuman".into(),
                zoom: None,
                always: Vec::new(),
                groups: vec![LayeredGroup {
                    name: "lighting".into(),
                    attributes: Vec::new(),
                }],
                standalone_attrs: Vec::new(),
            },
        );

        let mut scene = SceneState::default();
        scene.set_auto_lighting_config(Some(cfg));
        let mut ctx = MapEvalContext::default();

        scene.apply_sks_scene("schoolgate-yuu", &[], None, None, &catalog, &mut ctx);
        assert_eq!(scene.current_scene_lighting.as_deref(), Some("dusk"));

        scene.apply_sks_show("x", Some("pose1"), Some("neutral"), None, None, None, &catalog, &mut ctx);
        scene.apply_sks_show("bookitem", Some("pose1"), None, None, None, None, &catalog, &mut ctx);

        let hero = scene.layers["master"].iter().find(|o| o.tag == "x").unwrap();
        assert!((hero.auto_lighting_mc.tint[0] - 249.0 / 255.0).abs() < 1e-5);
        assert!((hero.auto_lighting_mc.tint[1] - 220.0 / 255.0).abs() < 1e-5);
        assert!((hero.auto_lighting_mc.tint[2] - 210.0 / 255.0).abs() < 1e-5);
        assert_eq!(hero.transform.matrixcolor, MatrixColor::default());

        let book = scene.layers["master"].iter().find(|o| o.tag == "bookitem").unwrap();
        assert_eq!(book.auto_lighting_mc, MatrixColor::default());

        // 切回白天应通过转场快照保留旧黄昏立绘，并把当前场景时段清空
        scene.clear_pending_transition_snapshot();
        scene.apply_sks_scene("schoolgate", &[], None, None, &catalog, &mut ctx);
        assert_eq!(scene.current_scene_lighting, None);
        let snap_hero = scene
            .pending_transition_from
            .as_ref()
            .unwrap()
            .get("master")
            .unwrap()
            .iter()
            .find(|o| o.tag == "x")
            .unwrap();
        assert!((snap_hero.auto_lighting_mc.tint[0] - 249.0 / 255.0).abs() < 1e-5);

        // 切换至夜晚底图
        scene.apply_sks_scene("sky yoru", &[], None, None, &catalog, &mut ctx);
        assert_eq!(scene.current_scene_lighting.as_deref(), Some("night"));
        scene.apply_sks_show("x", Some("pose1"), Some("neutral"), None, None, None, &catalog, &mut ctx);
        let night_hero = scene.layers["master"].iter().find(|o| o.tag == "x").unwrap();
        assert!((night_hero.auto_lighting_mc.tint[0] - 199.0 / 255.0).abs() < 1e-5);
        assert!((night_hero.auto_lighting_mc.tint[1] - 207.0 / 255.0).abs() < 1e-5);
        assert!((night_hero.auto_lighting_mc.tint[2] - 231.0 / 255.0).abs() < 1e-5);

        // 含 `group lighting` 的 layeredimage 不再重复叠加矩阵滤镜
        let mut r_obj = night_hero.clone();
        r_obj.tag = "yuman".into();
        assert!(!scene.should_apply_auto_lighting_to_object(&r_obj, &catalog));
    }

    #[test]
    fn sks_show_records_and_preserves_sks_pose_id() {
        let mut catalog = DisplayableCatalog::default();
        catalog.sks_poses.insert(
            "center".into(),
            SksPoseDecl {
                id: "center".into(),
                scale: 0.0,
                xcenter: 0.5,
                ycenter: 1.0,
                anchor: "bottomCenter".into(),
            },
        );
        catalog.sks_poses.insert(
            "pose".into(),
            SksPoseDecl {
                id: "pose".into(),
                scale: 1.3,
                xcenter: 0.5,
                ycenter: 0.7,
                anchor: "center".into(),
            },
        );
        catalog.sks_poses.insert(
            "left".into(),
            SksPoseDecl {
                id: "left".into(),
                scale: 1.2,
                xcenter: 0.25,
                ycenter: 0.7,
                anchor: "center".into(),
            },
        );
        catalog.sks_characters.insert(
            "aru".into(),
            SksCharacterDecl {
                id: "aru".into(),
                display_name: "阿尔".into(),
                resource_id: "aru".into(),
                default_pose_id: Some("pose".into()),
                slot_id: None,
                default_animation: None,
                default_animation_repeat: None,
            },
        );

        let mut scene = SceneState::default();
        let mut ctx = MapEvalContext::default();

        // 1. 首次出场未显式传 position -> 记录默认 default_pose_id ("pose")
        scene.apply_sks_show("aru", Some("pose1"), Some("happy"), None, None, None, &catalog, &mut ctx);
        let obj = scene.layers["master"].iter().find(|o| o.tag == "aru").unwrap();
        assert_eq!(obj.sks_pose_id.as_deref(), Some("pose"));

        // 2. 显式切到 left -> 更新 sks_pose_id = Some("left")
        scene.apply_sks_show("aru", Some("pose1"), Some("sad"), Some("left"), None, None, &catalog, &mut ctx);
        let obj = scene.layers["master"].iter().find(|o| o.tag == "aru").unwrap();
        assert_eq!(obj.sks_pose_id.as_deref(), Some("left"));

        // 3. 在场角色仅切换差分且 position=None -> 必须保留原有 sks_pose_id ("left")
        scene.apply_sks_show("aru", None, Some("happy"), None, None, None, &catalog, &mut ctx);
        let obj = scene.layers["master"].iter().find(|o| o.tag == "aru").unwrap();
        assert_eq!(obj.sks_pose_id.as_deref(), Some("left"));
    }

    #[test]
    fn sks_show_with_geometric_preset_animation_skips_pose_tween_without_flicker() {
        use saki_script::{SksAnimKeyframe, SksAnimationDecl, SksCharacterDecl, SksPoseDecl};

        let mut catalog = DisplayableCatalog::default();
        catalog.sks_poses.insert(
            "cp2center".into(),
            SksPoseDecl {
                id: "cp2center".into(),
                scale: 1.3,
                xcenter: 0.5,
                ycenter: 0.7,
                anchor: "center".into(),
            },
        );
        catalog.sks_poses.insert(
            "cp2left2".into(),
            SksPoseDecl {
                id: "cp2left2".into(),
                scale: 1.3,
                xcenter: 0.3,
                ycenter: 0.7,
                anchor: "center".into(),
            },
        );
        catalog.sks_poses.insert(
            "cp2right2".into(),
            SksPoseDecl {
                id: "cp2right2".into(),
                scale: 1.3,
                xcenter: 0.7,
                ycenter: 0.7,
                anchor: "center".into(),
            },
        );
        catalog.sks_characters.insert(
            "xcp2".into(),
            SksCharacterDecl {
                id: "xcp2".into(),
                display_name: "夏悠".into(),
                resource_id: "xiayo2".into(),
                default_pose_id: Some("cp2center".into()),
                slot_id: None,
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        catalog.sks_characters.insert(
            "xk".into(),
            SksCharacterDecl {
                id: "xk".into(),
                display_name: "萧可".into(),
                resource_id: "shioke".into(),
                default_pose_id: Some("cp2right2".into()),
                slot_id: None,
                default_animation: None,
                default_animation_repeat: None,
            },
        );
        catalog.sks_animations.insert(
            "cp2from_center_to_left2".into(),
            SksAnimationDecl {
                name: "cp2from_center_to_left2".into(),
                profile: "saki".into(),
                preset_properties: vec![("xcenter".into(), 0.20)],
                keyframes: vec![SksAnimKeyframe {
                    kind: "ease".into(),
                    duration: 0.25,
                    properties: vec![("xcenter".into(), 0.0)],
                }],
            },
        );
        catalog.sks_animations.insert(
            "cp2enter_right2".into(),
            SksAnimationDecl {
                name: "cp2enter_right2".into(),
                profile: "saki".into(),
                preset_properties: vec![("xcenter".into(), 0.20)],
                keyframes: vec![SksAnimKeyframe {
                    kind: "ease".into(),
                    duration: 0.30,
                    properties: vec![("xcenter".into(), 0.0)],
                }],
            },
        );
        catalog.sks_animations.insert(
            "cp2grow".into(),
            SksAnimationDecl {
                name: "cp2grow".into(),
                profile: "saki".into(),
                preset_properties: vec![],
                keyframes: vec![SksAnimKeyframe {
                    kind: "ease".into(),
                    duration: 0.20,
                    properties: vec![("ycenter".into(), 0.15), ("scale".into(), 0.40)],
                }],
            },
        );
        catalog.sks_animations.insert(
            "cp2shrink".into(),
            SksAnimationDecl {
                name: "cp2shrink".into(),
                profile: "saki".into(),
                preset_properties: vec![("scale".into(), 0.40), ("ycenter".into(), 0.15)],
                keyframes: vec![SksAnimKeyframe {
                    kind: "ease".into(),
                    duration: 0.20,
                    properties: vec![("scale".into(), 0.0), ("ycenter".into(), 0.0)],
                }],
            },
        );

        let mut scene = SceneState::default();
        let mut ctx = MapEvalContext::default();

        // 1. 夏悠已在场居中，并完成出场淡入
        scene.apply_sks_show(
            "xcp2",
            Some("pose1"),
            Some("tameiki2"),
            Some("cp2center"),
            None,
            None,
            &catalog,
            &mut ctx,
        );
        for _ in 0..8 {
            scene.tick(0.05, &mut ctx);
        }
        {
            let x = scene.layers["master"].iter().find(|o| o.tag == "xcp2").unwrap();
            assert!((x.transform.xpos.as_f32_raw() - 0.5).abs() < 1e-4);
            assert!(x.pose_tween.is_none());
            assert!(x.atl.is_none());
        }

        // 2. 连续执行：夏悠左移 + 萧可右侧入场
        scene.apply_sks_show(
            "xcp2",
            Some("pose1"),
            Some("ciallo"),
            Some("cp2left2"),
            Some("cp2from_center_to_left2"),
            None,
            &catalog,
            &mut ctx,
        );
        scene.apply_sks_show(
            "xk",
            Some("pose1"),
            Some("unhappy"),
            Some("cp2right2"),
            Some("cp2enter_right2"),
            None,
            &catalog,
            &mut ctx,
        );

        let mut prev_x = {
            let x = scene.layers["master"].iter().find(|o| o.tag == "xcp2").unwrap();
            assert!(
                x.pose_tween.is_none(),
                "带非零几何起点预设的动画不得额外挂载隐式 pose_tween"
            );
            assert!(x.atl.is_some());
            let x0 = x.transform.xpos.as_f32_raw();
            assert!(
                (x0 - 0.5).abs() < 1e-4,
                "第 0 帧应无缝停在 preset 起点 0.5，实际 {x0}"
            );
            x0
        };

        // 推进 0.60s（覆盖 0.25s 位移 + 原 0.30s pose_tween 冲突点）：必须单调左移到 0.3，无闪回
        for step in 1..=12 {
            scene.tick(0.05, &mut ctx);
            let x = scene.layers["master"].iter().find(|o| o.tag == "xcp2").unwrap();
            let cur_x = x.transform.xpos.as_f32_raw();
            assert!(
                cur_x <= prev_x + 1e-4,
                "第 {step} 帧出现闪回跳变：prev_x={prev_x}, cur_x={cur_x}"
            );
            assert!(
                cur_x >= 0.3 - 1e-4 && cur_x <= 0.5 + 1e-4,
                "第 {step} 帧越界：cur_x={cur_x}"
            );
            if step >= 5 {
                assert!(
                    (cur_x - 0.3).abs() < 1e-4,
                    "0.25s 后应稳定在 cp2left2(0.3)，第 {step} 帧 cur_x={cur_x}"
                );
                assert!(x.atl.is_none(), "0.25s 后位移动画应已结束");
            }
            prev_x = cur_x;
        }

        // 3. 放大停留后再执行带几何起点预设的 cp2shrink：同样不得先 pose_tween 缩回再闪回放大重播
        scene.apply_sks_show(
            "xcp2",
            Some("pose1"),
            Some("smile"),
            Some("cp2center"),
            None,
            None,
            &catalog,
            &mut ctx,
        );
        scene.settle_for_snapshot();
        scene.apply_sks_show(
            "xcp2",
            Some("pose1"),
            Some("smile"),
            Some("cp2center"),
            Some("cp2grow"),
            None,
            &catalog,
            &mut ctx,
        );
        for _ in 0..6 {
            scene.tick(0.05, &mut ctx);
        }
        {
            let x = scene.layers["master"].iter().find(|o| o.tag == "xcp2").unwrap();
            assert!((x.transform.viewport_height_scale.unwrap() - 1.7).abs() < 1e-4);
            assert!((x.transform.ypos.as_f32_raw() - 0.85).abs() < 1e-4);
        }

        scene.apply_sks_show(
            "xcp2",
            Some("pose1"),
            Some("smile"),
            Some("cp2center"),
            Some("cp2shrink"),
            None,
            &catalog,
            &mut ctx,
        );
        let mut prev_scale = {
            let x = scene.layers["master"].iter().find(|o| o.tag == "xcp2").unwrap();
            assert!(x.pose_tween.is_none());
            let s0 = x.transform.viewport_height_scale.unwrap();
            assert!((s0 - 1.7).abs() < 1e-4, "cp2shrink 第 0 帧应无缝衔接 1.7，实际 {s0}");
            s0
        };
        for step in 1..=10 {
            scene.tick(0.05, &mut ctx);
            let x = scene.layers["master"].iter().find(|o| o.tag == "xcp2").unwrap();
            let cur_scale = x.transform.viewport_height_scale.unwrap();
            assert!(
                cur_scale <= prev_scale + 1e-4,
                "cp2shrink 第 {step} 帧出现放大回弹：prev={prev_scale}, cur={cur_scale}"
            );
            if step >= 4 {
                assert!((cur_scale - 1.3).abs() < 1e-4);
            }
            prev_scale = cur_scale;
        }
    }

    fn build_auto_position_regression_catalog() -> DisplayableCatalog {
        use saki_script::SksAnimKeyframe;
        let mut catalog = DisplayableCatalog::default();
        catalog.sks_poses.insert(
            "auto_pose".into(),
            SksPoseDecl {
                id: "auto_pose".into(),
                scale: 1.3,
                xcenter: 0.5,
                ycenter: 0.7,
                anchor: "auto".into(),
            },
        );
        catalog.sks_poses.insert(
            "xiayo1pose".into(),
            SksPoseDecl {
                id: "xiayo1pose".into(),
                scale: 1.3,
                xcenter: 0.5,
                ycenter: 0.7,
                anchor: "auto".into(),
            },
        );
        catalog.sks_poses.insert(
            "fixed_left".into(),
            SksPoseDecl {
                id: "fixed_left".into(),
                scale: 1.3,
                xcenter: 0.2,
                ycenter: 0.7,
                anchor: "center".into(),
            },
        );
        for (id, res) in [("ls", "ls_res"), ("lg", "lg_res"), ("x", "x_res")] {
            catalog.sks_characters.insert(
                id.into(),
                SksCharacterDecl {
                    id: id.into(),
                    display_name: id.into(),
                    resource_id: res.into(),
                    default_pose_id: None,
                    slot_id: None,
                    default_animation: None,
                    default_animation_repeat: None,
                },
            );
        }
        catalog.sks_animations.insert(
            "jump".into(),
            SksAnimationDecl {
                name: "jump".into(),
                profile: "saki".into(),
                preset_properties: vec![],
                keyframes: vec![
                    SksAnimKeyframe {
                        kind: "ease".into(),
                        duration: 0.10,
                        properties: vec![("ycenter".into(), -0.06)],
                    },
                    SksAnimKeyframe {
                        kind: "ease".into(),
                        duration: 0.10,
                        properties: vec![("ycenter".into(), 0.0)],
                    },
                ],
            },
        );
        catalog.sks_animations.insert(
            "shake".into(),
            SksAnimationDecl {
                name: "shake".into(),
                profile: "saki".into(),
                preset_properties: vec![],
                keyframes: vec![
                    SksAnimKeyframe {
                        kind: "ease".into(),
                        duration: 0.05,
                        properties: vec![("xcenter".into(), 0.02)],
                    },
                    SksAnimKeyframe {
                        kind: "ease".into(),
                        duration: 0.05,
                        properties: vec![("xcenter".into(), -0.02)],
                    },
                    SksAnimKeyframe {
                        kind: "ease".into(),
                        duration: 0.05,
                        properties: vec![("xcenter".into(), 0.0)],
                    },
                ],
            },
        );
        catalog
    }

    #[test]
    fn sks_auto_position_three_chars_with_jump_no_overlap_and_preserve_fade_in() {
        let catalog = build_auto_position_regression_catalog();
        let mut ctx = MapEvalContext::default();

        // 路径 1：实时逐帧推进（复现 cp0_001.sks:371-383，ls -> lg an jump -> x an jump）
        let mut live = SceneState::default();
        live.apply_sks_show("ls", None, None, Some("xiayo1pose"), None, None, &catalog, &mut ctx);
        live.tick(0.05, &mut ctx);
        live.apply_sks_show(
            "lg",
            None,
            None,
            Some("xiayo1pose"),
            Some("jump"),
            None,
            &catalog,
            &mut ctx,
        );
        // 推进 0.05s：jump 正在播，但 lg 的淡入 alpha 不得被 jump 覆盖为 1.0
        live.tick(0.05, &mut ctx);
        {
            let lg = live.layers["master"].iter().find(|o| o.tag == "lg").unwrap();
            assert!(
                lg.transform.alpha < 0.5,
                "新出场角色 lg 的 opacity_tween 淡入不得被 jump 覆盖成 1.0，实际 alpha={}",
                lg.transform.alpha
            );
            assert!(
                (lg.transform.xpos.as_f32_raw() - 0.75).abs() < 1e-4,
                "第 2 个自动站位角色 lg 出场即应落在 0.75，实际 {}",
                lg.transform.xpos.as_f32_raw()
            );
        }

        live.apply_sks_show(
            "x",
            None,
            None,
            Some("xiayo1pose"),
            Some("jump"),
            None,
            &catalog,
            &mut ctx,
        );
        live.tick(0.05, &mut ctx);
        {
            let x = live.layers["master"].iter().find(|o| o.tag == "x").unwrap();
            assert!(
                x.transform.alpha < 0.5,
                "新出场角色 x 的 opacity_tween 淡入不得被 jump 覆盖成 1.0，实际 alpha={}",
                x.transform.alpha
            );
            assert!(
                (x.transform.xpos.as_f32_raw() - 0.80).abs() < 1e-4,
                "第 3 个自动站位角色 x 出场即应落在 0.80，实际 {}",
                x.transform.xpos.as_f32_raw()
            );
        }

        // 继续推进至 0.85s（16 * 0.05 = 0.80s），所有 pose_tween/opacity_tween/jump 均收束
        for _ in 0..16 {
            live.tick(0.05, &mut ctx);
        }
        let get_x = |s: &SceneState, tag: &str| {
            s.layers["master"]
                .iter()
                .find(|o| o.tag == tag)
                .unwrap()
                .transform
                .xpos
                .as_f32_raw()
        };
        assert!((get_x(&live, "ls") - 0.20).abs() < 1e-4, "ls 应为 0.20，实际 {}", get_x(&live, "ls"));
        assert!((get_x(&live, "lg") - 0.50).abs() < 1e-4, "lg 应为 0.50，实际 {}", get_x(&live, "lg"));
        assert!((get_x(&live, "x") - 0.80).abs() < 1e-4, "x 应为 0.80，实际 {}", get_x(&live, "x"));

        // 路径 2：连续入场后直接 settle_for_snapshot()
        let mut snap = SceneState::default();
        snap.apply_sks_show("ls", None, None, Some("xiayo1pose"), None, None, &catalog, &mut ctx);
        snap.apply_sks_show(
            "lg",
            None,
            None,
            Some("xiayo1pose"),
            Some("jump"),
            None,
            &catalog,
            &mut ctx,
        );
        snap.apply_sks_show(
            "x",
            None,
            None,
            Some("xiayo1pose"),
            Some("jump"),
            None,
            &catalog,
            &mut ctx,
        );
        snap.settle_for_snapshot();
        assert!((get_x(&snap, "ls") - 0.20).abs() < 1e-4, "snapshot ls 应为 0.20，实际 {}", get_x(&snap, "ls"));
        assert!((get_x(&snap, "lg") - 0.50).abs() < 1e-4, "snapshot lg 应为 0.50，实际 {}", get_x(&snap, "lg"));
        assert!((get_x(&snap, "x") - 0.80).abs() < 1e-4, "snapshot x 应为 0.80，实际 {}", get_x(&snap, "x"));
    }

    #[test]
    fn sks_auto_position_second_char_with_xcenter_shake_stays_at_target_slot() {
        let catalog = build_auto_position_regression_catalog();
        let mut ctx = MapEvalContext::default();
        let mut scene = SceneState::default();

        scene.apply_sks_show("ls", None, None, Some("xiayo1pose"), None, None, &catalog, &mut ctx);
        scene.settle_for_snapshot();
        scene.apply_sks_show(
            "lg",
            None,
            None,
            Some("xiayo1pose"),
            Some("shake"),
            None,
            &catalog,
            &mut ctx,
        );

        let mut saw_right = false;
        let mut saw_left = false;
        for step in 1..=12 {
            scene.tick(0.025, &mut ctx);
            let lg = scene.layers["master"].iter().find(|o| o.tag == "lg").unwrap();
            let x = lg.transform.xpos.as_f32_raw();
            assert!(
                (0.73 - 1e-4..=0.77 + 1e-4).contains(&x),
                "第 {step} 帧 lg 应围绕目标槽位 0.75 震动，不得偏回 0.50，实际 x={x}"
            );
            if x > 0.75 + 0.005 {
                saw_right = true;
            }
            if x < 0.75 - 0.005 {
                saw_left = true;
            }
        }
        assert!(saw_right && saw_left, "shake 应在 0.75 两侧产生水平震动");
        let lg = scene.layers["master"].iter().find(|o| o.tag == "lg").unwrap();
        assert!(lg.atl.is_none(), "0.30s 后 0.15s shake 应已结束");
        assert!(
            (lg.transform.xpos.as_f32_raw() - 0.75).abs() < 1e-4,
            "shake 结束后 lg 应停在 0.75，实际 {}",
            lg.transform.xpos.as_f32_raw()
        );
    }

    #[test]
    fn sks_auto_position_relayout_shifts_active_looping_jump_and_shake() {
        let catalog = build_auto_position_regression_catalog();
        let mut ctx = MapEvalContext::default();

        // 1. 无限循环 jump
        let mut scene_jump = SceneState::default();
        scene_jump.apply_sks_show(
            "ls",
            None,
            None,
            Some("xiayo1pose"),
            Some("jump"),
            Some(0),
            &catalog,
            &mut ctx,
        );
        scene_jump.tick(0.05, &mut ctx);
        scene_jump.apply_sks_show(
            "lg",
            None,
            None,
            Some("xiayo1pose"),
            None,
            None,
            &catalog,
            &mut ctx,
        );
        // 推进 0.50s 结束 pose_tween
        for _ in 0..10 {
            scene_jump.tick(0.05, &mut ctx);
        }
        // 继续播循环 jump 若干帧，ls 必须稳定停在 0.25 绝不闪回 0.50
        for step in 1..=10 {
            scene_jump.tick(0.05, &mut ctx);
            let ls = scene_jump.layers["master"].iter().find(|o| o.tag == "ls").unwrap();
            assert!(ls.pose_tween.is_none());
            assert!(ls.atl.is_some(), "repeat 0 循环动画应保持活跃");
            let x = ls.transform.xpos.as_f32_raw();
            assert!(
                (x - 0.25).abs() < 1e-4,
                "循环 jump 第 {step} 帧 ls 不得闪回 0.50，期望 0.25 实际 {x}"
            );
        }

        // 2. 无限循环 shake（含 xcenter 绝对目标帧）
        let mut scene_shake = SceneState::default();
        scene_shake.apply_sks_show(
            "ls",
            None,
            None,
            Some("xiayo1pose"),
            Some("shake"),
            Some(0),
            &catalog,
            &mut ctx,
        );
        scene_shake.tick(0.025, &mut ctx);
        scene_shake.apply_sks_show(
            "lg",
            None,
            None,
            Some("xiayo1pose"),
            None,
            None,
            &catalog,
            &mut ctx,
        );
        // 推进 0.50s 结束 pose_tween
        for _ in 0..10 {
            scene_shake.tick(0.05, &mut ctx);
        }
        // 继续播循环 shake 若干帧，ls 必须围绕新槽位 0.25 震动，绝不闪回 0.50
        let mut saw_right = false;
        let mut saw_left = false;
        for step in 1..=12 {
            scene_shake.tick(0.025, &mut ctx);
            let ls = scene_shake.layers["master"].iter().find(|o| o.tag == "ls").unwrap();
            assert!(ls.pose_tween.is_none());
            assert!(ls.atl.is_some());
            let x = ls.transform.xpos.as_f32_raw();
            assert!(
                (0.23 - 1e-4..=0.27 + 1e-4).contains(&x),
                "循环 shake 第 {step} 帧 ls 应围绕 0.25 震动而非闪回 0.50，实际 x={x}"
            );
            if x > 0.25 + 0.005 {
                saw_right = true;
            }
            if x < 0.25 - 0.005 {
                saw_left = true;
            }
        }
        assert!(saw_right && saw_left, "平移后的循环 shake 仍应在 0.25 两侧正常震动");
    }

    #[test]
    fn sks_auto_position_existing_char_reshow_with_auto_pose_no_spurious_pose_tween() {
        let catalog = build_auto_position_regression_catalog();
        let mut ctx = MapEvalContext::default();
        let mut scene = SceneState::default();

        scene.apply_sks_show("ls", None, None, Some("xiayo1pose"), None, None, &catalog, &mut ctx);
        scene.apply_sks_show("lg", None, None, Some("xiayo1pose"), None, None, &catalog, &mut ctx);
        scene.settle_for_snapshot();
        {
            let ls = scene.layers["master"].iter().find(|o| o.tag == "ls").unwrap();
            assert!((ls.transform.xpos.as_f32_raw() - 0.25).abs() < 1e-4);
        }

        // 已在场的自动站位角色 ls（当前 0.25）再次执行 show ls at xiayo1pose an jump
        scene.apply_sks_show(
            "ls",
            None,
            None,
            Some("xiayo1pose"),
            Some("jump"),
            None,
            &catalog,
            &mut ctx,
        );
        {
            let ls = scene.layers["master"].iter().find(|o| o.tag == "ls").unwrap();
            assert!(
                ls.pose_tween.is_none(),
                "已在场自动站位角色重申相同自动站位 pose 时不应产生空转 pose_tween"
            );
            assert!(ls.atl.is_some(), "jump 动画应立即挂载");
            assert!((ls.transform.xpos.as_f32_raw() - 0.25).abs() < 1e-4);
        }

        // 仅推进 0.05s：jump 应立刻产生垂直位移，而不是被 0.30s 空转 pose_tween 卡住
        scene.tick(0.05, &mut ctx);
        let ls = scene.layers["master"].iter().find(|o| o.tag == "ls").unwrap();
        assert!(
            ls.transform.ypos.as_f32_raw() < 0.70 - 0.01,
            "jump 应在 0.05s 内立刻生效，实际 ypos={}",
            ls.transform.ypos.as_f32_raw()
        );
        assert!((ls.transform.xpos.as_f32_raw() - 0.25).abs() < 1e-4);
    }

    #[test]
    fn sks_hide_revival_within_fadeout_window_uses_default_auto_position() {
        let catalog = build_auto_position_regression_catalog();
        let mut ctx = MapEvalContext::default();

        // 场景 A：固定站位角色 hide（非 immediate）后在 0.10s 淡出窗口内不带 at 重新 show
        let mut revival = SceneState::default();
        revival.apply_sks_show("ls", None, None, Some("fixed_left"), None, None, &catalog, &mut ctx);
        revival.settle_for_snapshot();
        {
            let ls = revival.layers["master"].iter().find(|o| o.tag == "ls").unwrap();
            assert!(!ls.auto_position);
            assert!((ls.transform.xpos.as_f32_raw() - 0.20).abs() < 1e-4);
        }
        revival.apply_sks_hide("ls", false, &catalog);
        revival.tick(0.10, &mut ctx);
        {
            let ls = revival.layers["master"].iter().find(|o| o.tag == "ls").unwrap();
            assert!(ls.hiding, "0.10s 时角色应仍在 0.25s 淡出窗口内");
            assert!(ls.transform.alpha > 0.0 && ls.transform.alpha < 1.0);
        }
        revival.apply_sks_show("ls", None, None, None, None, None, &catalog, &mut ctx);
        {
            let ls = revival.layers["master"].iter().find(|o| o.tag == "ls").unwrap();
            assert!(!ls.hiding);
            assert!(
                ls.auto_position,
                "淡出窗口内不带 at 复活时应走默认 auto_position=true，而非继承退场前固定站位"
            );
            assert_eq!(ls.sks_pose_id.as_deref(), Some("auto_pose"));
            assert!(ls.pose_tween.is_none());
            assert!((ls.transform.xpos.as_f32_raw() - 0.50).abs() < 1e-4);
            assert!(
                (ls.base_transform.as_ref().unwrap().xpos.as_f32_raw() - 0.50).abs() < 1e-4
            );
            assert!(ls.opacity_tween.is_some());
        }

        // 场景 B：等淡出彻底结束后再不带 at 重新 show，二者终态语义应完全一致
        let mut respawn = SceneState::default();
        respawn.apply_sks_show("ls", None, None, Some("fixed_left"), None, None, &catalog, &mut ctx);
        respawn.settle_for_snapshot();
        respawn.apply_sks_hide("ls", false, &catalog);
        for _ in 0..4 {
            respawn.tick(0.08, &mut ctx);
        }
        assert!(
            respawn.layers["master"].iter().all(|o| o.tag != "ls"),
            "超过 0.25s 后隐藏对象应已被移除"
        );
        respawn.apply_sks_show("ls", None, None, None, None, None, &catalog, &mut ctx);

        revival.settle_for_snapshot();
        respawn.settle_for_snapshot();
        let ls_a = revival.layers["master"].iter().find(|o| o.tag == "ls").unwrap();
        let ls_b = respawn.layers["master"].iter().find(|o| o.tag == "ls").unwrap();
        assert_eq!(ls_a.auto_position, ls_b.auto_position);
        assert_eq!(ls_a.sks_pose_id, ls_b.sks_pose_id);
        assert!((ls_a.transform.xpos.as_f32_raw() - ls_b.transform.xpos.as_f32_raw()).abs() < 1e-4);
    }

    #[test]
    fn hidden_ui_zoom_at_exponential_formula_and_pointer_anchor_invariant() {
        let mut sc = SceneState::default();
        let (w, h) = (1280.0, 720.0);
        let anchor = (420.0, 260.0);

        // 向上滚 1 格：约 exp(36/200) ≈ 1.1972×（位于 1.18–1.25× 区间）
        assert!(sc.hidden_ui_zoom_at(anchor.0, anchor.1, 1.0, 3.0, w, h));
        let expected_s1 = (36.0f32 / 200.0).exp();
        assert!((sc.camera_zoom - expected_s1).abs() < 1e-5);
        assert!((1.18..=1.25).contains(&sc.camera_zoom));

        // 锚点不变量：指针处场景点缩放前后屏幕坐标保持不变
        let scene_pt_before = (
            (anchor.0 - sc.camera_pan[0]) / sc.camera_zoom,
            (anchor.1 - sc.camera_pan[1]) / sc.camera_zoom,
        );
        assert!((scene_pt_before.0 - anchor.0).abs() < 1e-3);
        assert!((scene_pt_before.1 - anchor.1).abs() < 1e-3);

        // 在另一锚点继续放大，再验证该新锚点处场景坐标不变
        let anchor2 = (820.0, 410.0);
        let scene_pt2_before = (
            (anchor2.0 - sc.camera_pan[0]) / sc.camera_zoom,
            (anchor2.1 - sc.camera_pan[1]) / sc.camera_zoom,
        );
        assert!(sc.hidden_ui_zoom_at(anchor2.0, anchor2.1, 2.0, 3.0, w, h));
        let screen_pt2_after = (
            scene_pt2_before.0 * sc.camera_zoom + sc.camera_pan[0],
            scene_pt2_before.1 * sc.camera_zoom + sc.camera_pan[1],
        );
        assert!(
            (screen_pt2_after.0 - anchor2.0).abs() < 1e-3
                && (screen_pt2_after.1 - anchor2.1).abs() < 1e-3,
            "指针锚点缩放前后应不动：before={anchor2:?} after={screen_pt2_after:?}"
        );

        // 向下滚足够多格缩回 1.0×，偏移严格归 [0, 0]
        assert!(sc.hidden_ui_zoom_at(anchor2.0, anchor2.1, -20.0, 3.0, w, h));
        assert!((sc.camera_zoom - 1.0).abs() < 1e-6);
        assert_eq!(sc.camera_pan, [0.0, 0.0]);
    }

    #[test]
    fn hidden_ui_zoom_by_factor_pins_two_finger_midpoint_and_clamps_bounds() {
        let mut sc = SceneState::default();
        let (w, h) = (1280.0, 720.0);

        // 双指初始位于 (400, 360) 与 (800, 360)，中点 (600, 360)、间距 400
        // 左指外扩至 (300, 360)，右指不动 (800, 360) -> 新中点 (550, 360)、新间距 500
        // scale_factor = 1.25，中点位移 (-50, 0)
        assert!(sc.hidden_ui_zoom_by_factor(600.0, 360.0, 1.25, -50.0, 0.0, 3.0, w, h));
        assert!((sc.camera_zoom - 1.25).abs() < 1e-5);
        // 右指下方的场景点 (800, 360) 应严格停在屏幕 (800, 360)
        let f2_screen_x = 800.0 * sc.camera_zoom + sc.camera_pan[0];
        let f1_screen_x = 400.0 * sc.camera_zoom + sc.camera_pan[0];
        assert!((f2_screen_x - 800.0).abs() < 1e-3);
        assert!((f1_screen_x - 300.0).abs() < 1e-3);

        // 纯双指平行平移（scale_factor = 1.0）
        let pan_before = sc.camera_pan;
        assert!(sc.hidden_ui_zoom_by_factor(550.0, 360.0, 1.0, 30.0, -20.0, 3.0, w, h));
        assert!((sc.camera_zoom - 1.25).abs() < 1e-5);
        assert!((sc.camera_pan[0] - (pan_before[0] + 30.0)).abs() < 1e-3);
        assert!((sc.camera_pan[1] - (pan_before[1] - 20.0)).abs() < 1e-3);

        // 缩回 1.0× 时偏移归零，且纯平移不再返回 true
        assert!(sc.hidden_ui_zoom_by_factor(640.0, 360.0, 0.5, 0.0, 0.0, 3.0, w, h));
        assert!((sc.camera_zoom - 1.0).abs() < 1e-6);
        assert_eq!(sc.camera_pan, [0.0, 0.0]);
        assert!(!sc.hidden_ui_zoom_by_factor(640.0, 360.0, 1.0, 20.0, 10.0, 3.0, w, h));

        // 异常输入（NaN / 非正倍率 / 无操作）直接拒绝
        assert!(!sc.hidden_ui_zoom_by_factor(640.0, 360.0, f32::NAN, 0.0, 0.0, 3.0, w, h));
        assert!(!sc.hidden_ui_zoom_by_factor(640.0, 360.0, 0.0, 0.0, 0.0, 3.0, w, h));
        assert!(!sc.hidden_ui_zoom_by_factor(640.0, 360.0, 1.0, 0.0, 0.0, 3.0, w, h));
    }

    #[test]
    fn hidden_ui_camera_pan_clamps_strictly_to_prevent_letterbox_bars() {
        let mut sc = SceneState::default();
        let (w, h) = (1280.0, 720.0);

        // s = 1.0 时偏移恒为 [0, 0]
        assert!(!sc.hidden_ui_pan_by(120.0, -80.0, w, h));
        assert_eq!(sc.camera_pan, [0.0, 0.0]);

        // 放大至上限 3.0×，拖到四个极端角落严格停在 [W*(1-s), 0] × [H*(1-s), 0]
        assert!(sc.hidden_ui_zoom_at(640.0, 360.0, 50.0, 3.0, w, h));
        assert!((sc.camera_zoom - 3.0).abs() < 1e-5);

        let min_x = w * (1.0 - 3.0);
        let min_y = h * (1.0 - 3.0);
        assert!(sc.hidden_ui_pan_by(9999.0, 9999.0, w, h));
        assert_eq!(sc.camera_pan, [0.0, 0.0]);

        assert!(sc.hidden_ui_pan_by(-9999.0, -9999.0, w, h));
        assert!((sc.camera_pan[0] - min_x).abs() < 1e-3);
        assert!((sc.camera_pan[1] - min_y).abs() < 1e-3);

        assert!(sc.hidden_ui_pan_by(9999.0, 0.0, w, h));
        assert_eq!(sc.camera_pan[0], 0.0);
        assert!((sc.camera_pan[1] - min_y).abs() < 1e-3);

        assert!(sc.hidden_ui_pan_by(-9999.0, 9999.0, w, h));
        assert!((sc.camera_pan[0] - min_x).abs() < 1e-3);
        assert_eq!(sc.camera_pan[1], 0.0);
    }

    #[test]
    fn hidden_ui_camera_reset_anim_260ms_ease_out_cubic_and_interrupt_snap() {
        let mut sc = SceneState::default();
        let mut ctx = MapEvalContext::default();
        sc.camera_zoom = 2.5;
        sc.camera_pan = [-600.0, -300.0];

        assert!(sc.start_camera_reset_anim());
        assert!(sc.is_camera_resetting());

        // 130ms（进度 0.5）：easeOutCubic(0.5) = 1 - 0.5^3 = 0.875
        sc.tick(0.065, &mut ctx);
        sc.tick(0.065, &mut ctx);
        let expected_zoom_half = 2.5 + (1.0 - 2.5) * 0.875;
        let expected_pan_x_half = -600.0 * (1.0 - 0.875);
        assert!(
            (sc.camera_zoom - expected_zoom_half).abs() < 1e-3,
            "130ms 时 zoom 应按 easeOutCubic(0.5) 插值至 {expected_zoom_half}, 实际 {}",
            sc.camera_zoom
        );
        assert!((sc.camera_pan[0] - expected_pan_x_half).abs() < 1e-2);
        assert!(sc.is_camera_resetting());

        // 再推进 130ms（总计 260ms）：严格复位完成
        sc.tick(0.065, &mut ctx);
        sc.tick(0.065, &mut ctx);
        assert!(!sc.is_camera_resetting());
        assert!((sc.camera_zoom - 1.0).abs() < 1e-6);
        assert_eq!(sc.camera_pan, [0.0, 0.0]);

        // 复位中途再次进入隐藏 UI：立即瞬归 (1.0, 0, 0)
        sc.camera_zoom = 2.0;
        sc.camera_pan = [-240.0, -120.0];
        assert!(sc.start_camera_reset_anim());
        sc.tick(0.05, &mut ctx);
        assert!(sc.is_camera_resetting());
        sc.snap_camera_reset();
        assert!(!sc.is_camera_resetting());
        assert_eq!(sc.camera_zoom, 1.0);
        assert_eq!(sc.camera_pan, [0.0, 0.0]);
    }

    #[test]
    fn hidden_ui_camera_fling_decays_and_stops_on_edge_collision() {
        let mut sc = SceneState::default();
        let mut ctx = MapEvalContext::default();
        let (w, h) = (1280.0, 720.0);
        sc.camera_zoom = 2.0;
        sc.camera_pan = [-500.0, -200.0];

        // 速率 < 50 px/s 不启动惯性
        assert!(!sc.hidden_ui_fling(30.0, 20.0, w, h));
        assert!(sc.camera_fling.is_none());

        // 速率 >= 50 px/s 启动惯性，持续衰减并在 < 10 px/s 自动停止
        assert!(sc.hidden_ui_fling(-400.0, 0.0, w, h));
        assert!(sc.camera_fling.is_some());
        let start_x = sc.camera_pan[0];
        for _ in 0..100 {
            sc.tick(0.016, &mut ctx);
        }
        assert!(sc.camera_pan[0] < start_x, "惯性应向负 X 方向滑行");
        assert!(sc.camera_fling.is_none(), "惯性衰减到 < 10 px/s 后应停止");

        // 撞边测试：靠近左边界 pan_x = -5，向正方向猛甩应撞边停在 0.0 且 X 轴速度清零
        sc.camera_pan = [-5.0, -200.0];
        assert!(sc.hidden_ui_fling(800.0, -300.0, w, h));
        sc.tick(0.05, &mut ctx);
        assert_eq!(sc.camera_pan[0], 0.0);
        let fling = sc.camera_fling.expect("Y 轴尚未停止");
        assert_eq!(fling.velocity[0], 0.0, "X 轴撞边后速度必须归零");
        assert!(fling.velocity[1] < 0.0, "Y 轴应继续沿原方向滑行");
    }

    #[test]
    fn hidden_ui_camera_pauses_mouse_parallax_until_reset_completes() {
        let mut sc = SceneState::default();
        let mut ctx = MapEvalContext::default();
        sc.mouse_parallax_enabled = true;
        sc.set_mouse_position(0.8, -0.6);

        // 正常 1.0× 时鼠标视差正常生效
        for _ in 0..10 {
            sc.tick(0.05, &mut ctx);
        }
        assert!(sc.effective_mouse_parallax_norm()[0] > 0.5);

        // 缩放期间鼠标视差立即暂停/归零
        assert!(sc.hidden_ui_zoom_at(640.0, 360.0, 2.0, 3.0, 1280.0, 720.0));
        assert!(sc.has_camera_transform());
        assert_eq!(sc.effective_mouse_parallax_norm(), [0.0, 0.0]);
        sc.tick(0.05, &mut ctx);
        assert_eq!(sc.mouse_norm, [0.0, 0.0]);

        // 退出隐藏 UI 启动 260ms 复位动画：复位尚未结束期间视差保持归零
        assert!(sc.start_camera_reset_anim());
        sc.tick(0.08, &mut ctx);
        assert!(sc.has_camera_transform());
        assert_eq!(sc.effective_mouse_parallax_norm(), [0.0, 0.0]);

        // 复位完全回到 1.0× 后自动恢复鼠标视差
        for _ in 0..5 {
            sc.tick(0.05, &mut ctx);
        }
        assert!(!sc.has_camera_transform());
        sc.tick(0.08, &mut ctx);
        assert!(
            sc.effective_mouse_parallax_norm()[0] > 0.1,
            "复位完成后应恢复鼠标视差，实际 {:?}",
            sc.effective_mouse_parallax_norm()
        );
    }

    #[test]
    fn split_background_time_variant_and_infer_lighting_preset_unify_all_suffixes() {
        assert_eq!(split_background_time_variant("park-asa"), ("park", Some("morning")));
        assert_eq!(split_background_time_variant("park_morning"), ("park", Some("morning")));
        assert_eq!(split_background_time_variant("home-yuu"), ("home", Some("dusk")));
        assert_eq!(split_background_time_variant("home-yuu2"), ("home", Some("dusk")));
        assert_eq!(split_background_time_variant("home_dusk"), ("home", Some("dusk")));
        assert_eq!(split_background_time_variant("home-sunset"), ("home", Some("dusk")));
        assert_eq!(split_background_time_variant("home_evening"), ("home", Some("dusk")));
        assert_eq!(split_background_time_variant("sky-yoru"), ("sky", Some("night")));
        assert_eq!(split_background_time_variant("sky_night"), ("sky", Some("night")));
        assert_eq!(split_background_time_variant("bg park dusk"), ("bg park", Some("dusk")));
        assert_eq!(split_background_time_variant("bg park night"), ("bg park", Some("night")));
        assert_eq!(split_background_time_variant("night_market_01_day"), ("night_market_01", Some("day")));
        assert_eq!(split_background_time_variant("schoolgate"), ("schoolgate", None));

        // 无配置时的统一预设推断
        assert_eq!(infer_background_lighting_preset("home-yuu", None), "dusk");
        assert_eq!(infer_background_lighting_preset("home-yuu2", None), "dusk");
        assert_eq!(infer_background_lighting_preset("home_sunset", None), "dusk");
        assert_eq!(infer_background_lighting_preset("home-evening", None), "dusk");
        assert_eq!(infer_background_lighting_preset("sky-yoru", None), "night");
        assert_eq!(infer_background_lighting_preset("sky_night", None), "night");
        assert_eq!(infer_background_lighting_preset("bg park night", None), "night");
        assert_eq!(infer_background_lighting_preset("park-asa", None), "none");
        assert_eq!(infer_background_lighting_preset("park-morning", None), "none");
        assert_eq!(infer_background_lighting_preset("bg night_market night_market_01_day", None), "none");
        assert_eq!(infer_background_lighting_preset("黄昏街道", None), "dusk");
        assert_eq!(infer_background_lighting_preset("深夜走廊", None), "night");

        // 显式 AutoLightingConfig 优先尊重 exact_backgrounds 映射与排除
        let cfg = AutoLightingConfig {
            enabled: true,
            exact_backgrounds: BTreeMap::from([
                ("shiokegate17".into(), "dusk".into()),
                ("home-yuu".into(), "none".into()),
            ]),
            ..Default::default()
        };
        assert_eq!(infer_background_lighting_preset("shiokegate17", Some(&cfg)), "dusk");
        assert_eq!(infer_background_lighting_preset("home-yuu", Some(&cfg)), "none");
        assert_eq!(infer_background_lighting_preset("sky-yoru", Some(&cfg)), "night");
    }

    #[test]
    fn resolve_displayable_expands_sks_cg_variant_spec_with_base_layer() {
        use saki_assets::{AssetError, AssetStore};
        use std::path::PathBuf;

        struct MemStore(Vec<String>);
        impl AssetStore for MemStore {
            fn read_bytes(&self, _: &str) -> Result<Vec<u8>, AssetError> {
                Ok(Vec::new())
            }
            fn exists(&self, p: &str) -> bool {
                self.0.iter().any(|f| f == p)
            }
            fn list_files(&self) -> Vec<String> {
                self.0.clone()
            }
            fn resolve_disk_path(&self, _: &str) -> Option<PathBuf> {
                None
            }
        }

        let store = MemStore(vec![
            "Assets/images/cg/shincg4/shincg4-pose1.webp".into(),
            "Assets/images/cg/shincg4/shincg4-8.webp".into(),
        ]);
        let mut catalog = DisplayableCatalog::default();
        catalog.sks_assets = SksAssetIndex::try_build_from_store(&store).expect("no dup");
        let mut ctx = MapEvalContext::default();

        let (layers, _) = catalog.resolve_displayable("shincg4", &["8".to_string()], &mut ctx);
        let paths: Vec<&str> = layers
            .iter()
            .filter_map(|l| match &l.source {
                LayerSource::Image(p) => Some(p.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            paths,
            vec![
                "Assets/images/cg/shincg4/shincg4-pose1.webp",
                "Assets/images/cg/shincg4/shincg4-8.webp",
            ]
        );
    }

    #[test]
    fn sks_cg_diff_uses_smooth_dissolve_caps_first_spike_and_supports_rollback_and_anime_video() {
        use saki_assets::AssetStore;
        use std::path::PathBuf;
        struct MemStore(Vec<String>);
        impl AssetStore for MemStore {
            fn exists(&self, p: &str) -> bool {
                self.0.iter().any(|x| x == p)
            }
            fn read_bytes(&self, p: &str) -> Result<Vec<u8>, saki_assets::AssetError> {
                Err(saki_assets::AssetError::NotFound(p.to_string()))
            }
            fn list_files(&self) -> Vec<String> {
                self.0.clone()
            }
            fn resolve_disk_path(&self, _: &str) -> Option<PathBuf> {
                None
            }
        }

        let store = MemStore(vec![
            "Assets/images/cg/cg_cp0_q2/cgq2-pose1.webp".into(),
            "Assets/images/cg/cg_cp0_q2/cgq2-4.webp".into(),
            "Assets/images/cg/cg_cp0_q2/cgq2-7.webp".into(),
            "Assets/movies/smoke.mp4".into(),
            "Assets/images/cg/cg_cp0_q2/cg_igiari.webp".into(),
        ]);
        let mut catalog = DisplayableCatalog::default();
        catalog.sks_assets = SksAssetIndex::try_build_from_store(&store).expect("no dup");
        let mut ctx = MapEvalContext::default();
        let mut scene = SceneState::default();

        // 1. 首次出现 CG 不挂 local_dissolve
        scene.apply_sks_cg("cgq2", None, Some("4"), None, None, None, &catalog, &mut ctx);
        let prev_live = scene.clone();
        {
            let cg = scene.layers["master"].iter().find(|o| o.is_cg).unwrap();
            assert!(cg.previous_layers.is_none());
        }

        // 2. 同 CG 切不同差分：默认 0.45s 局部溶图
        scene.apply_sks_cg("cgq2", None, Some("7"), None, None, None, &catalog, &mut ctx);
        {
            let cg = scene.layers["master"].iter().find(|o| o.is_cg).unwrap();
            assert!(cg.previous_layers.is_some());
            assert!((cg.local_dissolve_duration - 0.45).abs() < 1e-5);
        }

        // 3. 首帧遇到同步解码卡顿峰值 dt=0.15s 时，首步被软钳制在 1/30s，不会直接吞掉溶图
        scene.tick(0.15, &mut ctx);
        {
            let cg = scene.layers["master"].iter().find(|o| o.is_cg).unwrap();
            assert!(cg.previous_layers.is_some());
            assert!(cg.local_dissolve_elapsed <= (1.0 / 30.0) + 1e-4);
        }

        // 4. 重复切相同差分不应重播溶解
        scene.tick(0.5, &mut ctx);
        scene.apply_sks_cg("cgq2", None, Some("7"), None, None, None, &catalog, &mut ctx);
        {
            let cg = scene.layers["master"].iter().find(|o| o.is_cg).unwrap();
            assert!(cg.previous_layers.is_none());
        }

        // 5. 同 CG 差分回滚也应挂载平滑溶图
        let mut rolled_back = prev_live;
        rolled_back.apply_rollback_character_transitions(&scene);
        {
            let cg = rolled_back.layers["master"].iter().find(|o| o.is_cg).unwrap();
            assert!(cg.previous_layers.is_some());
            assert!((cg.local_dissolve_duration - 0.35).abs() < 1e-5);
        }

        // 6. anime 支持视频路径与动图路径自动分流 is_video
        scene.apply_sks_anime("smoke", true, true, None, &catalog);
        let anim_v = scene.anime_overlay.as_ref().unwrap();
        assert_eq!(anim_v.path, "Assets/movies/smoke.mp4");
        assert!(anim_v.is_video);
        scene.apply_sks_anime("cg_igiari", false, false, None, &catalog);
        let anim_w = scene.anime_overlay.as_ref().unwrap();
        assert_eq!(anim_w.path, "Assets/images/cg/cg_cp0_q2/cg_igiari.webp");
        assert!(!anim_w.is_video);
    }
}
