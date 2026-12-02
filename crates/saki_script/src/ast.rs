//! Ren'Py 演出 `.rpy` + 空壳 `screen` 声明的 AST 与内容寻址节点 ID。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceSpan {
    pub file: String,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScriptFile {
    pub path: String,
    pub init_offset: i32,
    pub statements: Vec<Node>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    /// 基于文件、语句内容与出现序号生成的稳定内容寻址 ID（跨脚本改动不炸档）。
    pub id: String,
    pub span: SourceSpan,
    pub stmt: Stmt,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Stmt {
    Label {
        name: String,
        body: Vec<Node>,
    },
    Say {
        who: Option<String>,
        what: String,
        with_expr: Option<Expr>,
    },
    Scene {
        imspec: Option<ImageSpec>,
        layer: Option<String>,
        with_expr: Option<Expr>,
        atl: Vec<AtlStmt>,
    },
    Show {
        imspec: ImageSpec,
        with_expr: Option<Expr>,
        atl: Vec<AtlStmt>,
    },
    ShowLayer {
        layer: String,
        at: Vec<Expr>,
        atl: Vec<AtlStmt>,
    },
    Hide {
        name: Vec<String>,
        layer: Option<String>,
        with_expr: Option<Expr>,
    },
    With {
        expr: Expr,
    },
    Play {
        channel: String,
        file: Expr,
        fadein: Option<Expr>,
        fadeout: Option<Expr>,
        looping: Option<bool>,
        volume: Option<Expr>,
    },
    Stop {
        channel: String,
        fadeout: Option<Expr>,
    },
    Queue {
        channel: String,
        file: Expr,
        looping: Option<bool>,
    },
    Voice {
        file: Expr,
    },
    VoiceSustain,
    Window {
        mode: String,
    },
    Pause {
        duration: Option<Expr>,
    },
    Jump {
        target: String,
        expression: bool,
    },
    Call {
        target: String,
        expression: bool,
    },
    Return {
        expr: Option<Expr>,
    },
    If {
        branches: Vec<(Option<Expr>, Vec<Node>)>,
    },
    While {
        condition: Expr,
        body: Vec<Node>,
    },
    Menu {
        name: Option<String>,
        caption: Option<(Option<String>, String)>,
        items: Vec<MenuItem>,
    },
    Define {
        priority: i32,
        target: String,
        value: Expr,
    },
    Default {
        target: String,
        value: Expr,
    },
    ImageDef {
        name: Vec<String>,
        value: Option<Expr>,
        atl: Vec<AtlStmt>,
    },
    TransformDef {
        name: String,
        params: Vec<String>,
        atl: Vec<AtlStmt>,
    },
    LayeredImageDef(LayeredImageDecl),
    NvlMode {
        /// "nvl", "nvl2", "nvl3", "nvl4", "nvl5", "nvl6", "adv", "clear"
        mode: String,
        end: bool,
    },
    WebText {
        action: WebTextAction,
    },
    /// 单行 `$ ...` 安全表达式或赋值
    Dollar {
        code: String,
        parsed: DollarStmt,
    },
    /// `init [prio] python:` / `python:` 块：路线 A 下不执行任意 Python，仅做声明性配置识别
    PythonBlock {
        priority: i32,
        early: bool,
        raw: String,
        recognized: Vec<RecognizedConfigStmt>,
    },
    /// 空壳 `screen` 声明兼容（忽略 SL2 控件渲染）
    ScreenDecl(ScreenDecl),
    /// 忽略的 `style` 块
    StyleDecl {
        name: String,
    },
    Pass,

    // ==================== SKS 统一 IR 扩展语句 ====================
    /// SKS 对白 / 旁白（支持行内立绘属性、时序差分、条件对白与旁白尾控）
    SksSay(SksSayStmt),
    /// SKS `scene`（支持多图层 `[l1,l2]`、`#hex`、`timer`、`with`、`an`、`repeat`、`fx`）
    SksScene {
        background: String,
        layers: Vec<String>,
        timer: Option<f64>,
        transition: Option<String>,
        animation: Option<String>,
        repeat_count: Option<i32>,
        #[serde(default)]
        fx: Option<String>,
    },
    /// SKS `show`（支持多层差分、`at`、`an`、`repeat`）
    SksShow {
        character: String,
        pose: Option<String>,
        expression: Option<String>,
        position: Option<String>,
        animation: Option<String>,
        repeat_count: Option<i32>,
    },
    /// SKS `cg`（全屏铺满 CG 展示与差分切换）
    SksCg {
        character: String,
        pose: Option<String>,
        expression: Option<String>,
        position: Option<String>,
        transition: Option<String>,
        animation: Option<String>,
        repeat_count: Option<i32>,
    },
    /// SKS `hide <char> [immediate]`
    SksHide {
        character: String,
        immediate: bool,
    },
    /// SKS `movie <file> ...`
    SksMovie {
        file: String,
        timer: Option<f64>,
        layers: Vec<String>,
        transition: Option<String>,
        animation: Option<String>,
        repeat_count: Option<i32>,
    },
    /// SKS `anime <name> [loop] [keep] [with ...] [timer ...]`
    SksAnime {
        name: String,
        looping: bool,
        keep: bool,
        transition: Option<String>,
        timer: Option<f64>,
    },
    /// SKS `stop anime`
    SksStopAnime,
    /// SKS `canvas <id>`（`Some(id)`）或 `hide canvas`（`None`）
    SksCanvas {
        id: Option<String>,
    },
    /// SKS `fx <filter_string>`
    SksFx {
        filter: String,
    },
    /// SKS `shake [duration] [intensity] [target]`
    SksShake {
        duration: Option<f64>,
        intensity: Option<f64>,
        target: Option<String>,
    },
    /// SKS `api <name> k=v ...` / `achievement <action> <id>`
    SksApiCall {
        name: String,
        params: Vec<(String, String)>,
    },
    /// SKS `configs/characters.sks` 声明
    SksCharacterDecl(SksCharacterDecl),
    /// SKS `configs/poses.sks` 声明
    SksPoseDecl(SksPoseDecl),
    /// SKS `configs/animation.sks` 声明
    SksAnimationDecl(SksAnimationDecl),
    /// SKS `configs/configs.sks` 配置键值
    SksConfigEntry {
        key: String,
        value: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SksSayStmt {
    pub character: Option<String>,
    pub dialogue: String,
    pub pose: Option<String>,
    pub expression: Option<String>,
    pub position: Option<String>,
    pub animation: Option<String>,
    pub repeat_count: Option<i32>,
    /// 时序差分切换：`(start_expr, delay_secs, end_expr)`
    pub timed_expression: Option<(String, f64, String)>,
    pub inline_api_token: Option<String>,
    pub dialogue_tag: Option<String>,
    /// 行尾完整非角色控制标签列表（顺序保留；`dialogue_tag` 为首项以保持向后兼容）。
    #[serde(default)]
    pub dialogue_tags: Vec<String>,
    pub tail_character: Option<String>,
    pub tail_pose: Option<String>,
    pub tail_expression: Option<String>,
    pub tail_animation: Option<String>,
    pub tail_repeat_count: Option<i32>,
    /// SKS 条件对白：`(variable_name, expected_bool)`
    pub condition: Option<(String, bool)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SksCharacterDecl {
    pub id: String,
    pub display_name: String,
    pub resource_id: String,
    pub default_pose_id: Option<String>,
    pub slot_id: Option<String>,
    pub default_animation: Option<String>,
    pub default_animation_repeat: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SksPoseDecl {
    pub id: String,
    pub scale: f64,
    pub xcenter: f64,
    pub ycenter: f64,
    pub anchor: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SksAnimKeyframe {
    /// `"ease"` / `"linear"` / `"easein"` / `"easeout"` / `"hold"`
    pub kind: String,
    pub duration: f64,
    /// 属性偏移表，例如 `[("ycenter", -0.05), ("scale", 0.3)]`
    pub properties: Vec<(String, f64)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SksAnimationDecl {
    pub name: String,
    pub profile: String,
    pub preset_properties: Vec<(String, f64)>,
    pub keyframes: Vec<SksAnimKeyframe>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageSpec {
    pub name: Vec<String>,
    pub at: Vec<Expr>,
    pub alias: Option<String>,
    pub behind: Vec<String>,
    pub onlayer: Option<String>,
    pub zorder: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MenuItem {
    pub caption: String,
    pub condition: Option<Expr>,
    pub body: Vec<Node>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WebTextAction {
    Show {
        text: String,
        preset: String,
        duration: Option<f64>,
    },
    Hide,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayeredImageDecl {
    pub name: String,
    pub zoom: Option<Expr>,
    pub always: Vec<Expr>,
    pub groups: Vec<LayeredGroup>,
    pub standalone_attrs: Vec<LayeredAttribute>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayeredGroup {
    pub name: String,
    pub attributes: Vec<LayeredAttribute>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayeredAttribute {
    pub name: String,
    pub is_default: bool,
    pub if_all: Vec<String>,
    pub if_any: Vec<String>,
    pub if_not: Vec<String>,
    pub displayable: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AtlStmt {
    Properties(Vec<(String, Expr)>),
    Interpolate {
        warper: String,
        duration: Expr,
        properties: Vec<(String, Expr)>,
    },
    Pause(Expr),
    Repeat(Option<Expr>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScreenDecl {
    pub name: String,
    pub params: Vec<String>,
    pub tag: Option<String>,
    pub zorder: Option<i32>,
    pub keys: Vec<(String, String)>,
    pub on_show: Vec<String>,
    pub on_hide: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RecognizedConfigStmt {
    TagTransform { tag: String, transform: String },
    MouseParallaxTagDepth { tag: String, depth: f64 },
    MouseParallaxNameDepth { name: String, depth: f64 },
    BuildField { key: String, value: Expr },
    ConfigField { key: String, value: Expr },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DollarStmt {
    Assign { target: String, value: Expr },
    AugAssign { target: String, op: BinOp, value: Expr },
    Expr(Expr),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Expr {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Ident(String),
    Attr {
        object: Box<Expr>,
        attr: String,
    },
    Index {
        object: Box<Expr>,
        index: Box<Expr>,
    },
    List(Vec<Expr>),
    Tuple(Vec<Expr>),
    Dict(Vec<(Expr, Expr)>),
    Unary {
        op: UnaryOp,
        operand: Box<Expr>,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<Expr>,
        kwargs: Vec<(String, Expr)>,
    },
    Ternary {
        condition: Box<Expr>,
        then_expr: Box<Expr>,
        else_expr: Box<Expr>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOp {
    Not,
    Neg,
    Pos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    FloorDiv,
    Mod,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
    In,
    NotIn,
}

/// 生成确定性语句语义指纹（对齐 `save_diagnostics.py` 的 statement_identity 思路）。
pub fn statement_identity(stmt: &Stmt) -> String {
    match stmt {
        Stmt::Label { name, .. } => format!("Label:{name}"),
        Stmt::Say { who, what, .. } => format!("Say:{}:{what}", who.as_deref().unwrap_or("")),
        Stmt::Scene { imspec, .. } => format!(
            "Scene:{}",
            imspec
                .as_ref()
                .map(|s| s.name.join(" "))
                .unwrap_or_default()
        ),
        Stmt::Show { imspec, .. } => format!("Show:{}", imspec.name.join(" ")),
        Stmt::ShowLayer { layer, .. } => format!("ShowLayer:{layer}"),
        Stmt::Hide { name, .. } => format!("Hide:{}", name.join(" ")),
        Stmt::With { expr } => format!("With:{expr:?}"),
        Stmt::Play { channel, file, .. } => format!("Play:{channel}:{file:?}"),
        Stmt::Stop { channel, .. } => format!("Stop:{channel}"),
        Stmt::Queue { channel, file, .. } => format!("Queue:{channel}:{file:?}"),
        Stmt::Voice { file } => format!("Voice:{file:?}"),
        Stmt::VoiceSustain => "VoiceSustain".into(),
        Stmt::Window { mode } => format!("Window:{mode}"),
        Stmt::Pause { duration } => format!("Pause:{duration:?}"),
        Stmt::Jump { target, .. } => format!("Jump:{target}"),
        Stmt::Call { target, .. } => format!("Call:{target}"),
        Stmt::Return { .. } => "Return".into(),
        Stmt::If { branches } => format!("If:{}", branches.len()),
        Stmt::While { condition, .. } => format!("While:{condition:?}"),
        Stmt::Menu { items, .. } => {
            let caps: Vec<&str> = items.iter().map(|i| i.caption.as_str()).collect();
            format!("Menu:{}", caps.join("|"))
        }
        Stmt::Define { target, .. } => format!("Define:{target}"),
        Stmt::Default { target, .. } => format!("Default:{target}"),
        Stmt::ImageDef { name, .. } => format!("Image:{}", name.join(" ")),
        Stmt::TransformDef { name, .. } => format!("Transform:{name}"),
        Stmt::LayeredImageDef(d) => format!("LayeredImage:{}", d.name),
        Stmt::NvlMode { mode, end } => format!("Nvl:{mode}:{end}"),
        Stmt::WebText { action } => format!("WebText:{action:?}"),
        Stmt::Dollar { code, .. } => format!("Dollar:{code}"),
        Stmt::PythonBlock { priority, .. } => format!("Python:{priority}"),
        Stmt::ScreenDecl(s) => format!("Screen:{}", s.name),
        Stmt::StyleDecl { name } => format!("Style:{name}"),
        Stmt::Pass => "Pass".into(),
        Stmt::SksSay(s) => format!(
            "SksSay:{}:{}",
            s.character.as_deref().unwrap_or(""),
            s.dialogue
        ),
        Stmt::SksScene { background, .. } => format!("SksScene:{background}"),
        Stmt::SksShow {
            character,
            pose,
            expression,
            ..
        } => format!(
            "SksShow:{character}:{}:{}",
            pose.as_deref().unwrap_or(""),
            expression.as_deref().unwrap_or("")
        ),
        Stmt::SksCg {
            character,
            pose,
            expression,
            ..
        } => format!(
            "SksCg:{character}:{}:{}",
            pose.as_deref().unwrap_or(""),
            expression.as_deref().unwrap_or("")
        ),
        Stmt::SksHide { character, .. } => format!("SksHide:{character}"),
        Stmt::SksMovie { file, .. } => format!("SksMovie:{file}"),
        Stmt::SksAnime { name, .. } => format!("SksAnime:{name}"),
        Stmt::SksStopAnime => "SksStopAnime".into(),
        Stmt::SksCanvas { id } => format!("SksCanvas:{}", id.as_deref().unwrap_or("hide")),
        Stmt::SksFx { filter } => format!("SksFx:{filter}"),
        Stmt::SksShake {
            duration,
            intensity,
            target,
        } => format!(
            "SksShake:{duration:?}:{intensity:?}:{}",
            target.as_deref().unwrap_or("")
        ),
        Stmt::SksApiCall { name, .. } => format!("SksApi:{name}"),
        Stmt::SksCharacterDecl(c) => format!("SksChar:{}", c.id),
        Stmt::SksPoseDecl(p) => format!("SksPose:{}", p.id),
        Stmt::SksAnimationDecl(a) => format!("SksAnim:{}", a.name),
        Stmt::SksConfigEntry { key, .. } => format!("SksConfig:{key}"),
    }
}

pub fn make_node_id(file: &str, identity: &str, occurrence: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(file.as_bytes());
    hasher.update(b"\0");
    hasher.update(identity.as_bytes());
    hasher.update(b"\0");
    hasher.update(occurrence.to_le_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..16].to_string()
}
