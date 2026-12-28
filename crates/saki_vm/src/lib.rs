//! 路线 A 视觉小说虚拟机：零 Python 运行时、兼容 Ren'Py `.rpy` 演出脚本、内容寻址存档、
//! 三通道音频、liberika 视频桥接、NVL/NVL2/NVL6 模式、回滚与历史跳转。

pub mod extended;
pub(crate) mod flowchart;
pub mod gallery;
pub mod saki1_migration;
pub mod save;
pub mod ui_contract;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use saki_assets::{
    AssetStore, ChapterContinuationRule, LocalAssetStore, ProjectConfig, ProjectJson, ProjectMeta,
    SaveStorage, parse_saki1_default_game, parse_saki1_game_config,
};
use saki_audio::{AudioChannel, AudioEngine, AudioVolumes};
use saki_script::{
    COMPILED_SCRIPTS_ASSET_PATH, CharacterExpressionLayers, DollarStmt, Expr, MapEvalContext, Node,
    RecognizedConfigStmt, ScriptFile, ScriptFormatFilter, SksSayStmt, Stmt, Value, WebTextAction,
    clean_rich_text, decode_script_bundle, discover_script_rel_paths, eval_expr,
    filter_discoverable_script_paths, normalize_language_tag, parse_rich_text_segments,
    parse_script_file, resolve_localized_text,
};
use saki_scene::{
    AtlRunner, BlendMode, CinematicPresetParams, CinematicVideoState, DisplayableCatalog,
    ImageEntry, LayerSource, MatrixColor, OutfitPanelState, PosCoord, PoseTween, ResolvedLayer,
    SceneObject, SceneState, SksAssetIndex, SquintOverlayState, TransformState, TransitionKind,
    eval_sks_animation_frame_with_canvas, format_duplicate_image_errors,
    lighting_preview_matrixcolor, natural_token_cmp, parse_hex_color,
    parse_sks_transition_with_aliases, relayout_auto_positions_for_canvas, resolve_sks_char_target,
    sks_animation_to_atl_with_canvas, sks_pose_to_transform_for_canvas,
    transforms_pose_differ_for_canvas,
};
use saki_steam::{LocalPlatformServices, PlatformServices};

pub use extended::*;
pub use gallery::*;
pub use saki1_migration::{Saki1MigrationReport, convert_saki1_save_to_snapshot};
pub use save::{LoadedSave, PersistentStore, SaveSnapshot};
pub use saki_scene::is_cg_scene_object;
pub use ui_contract::*;

#[derive(Debug, Clone)]
pub struct CharacterDef {
    pub var_name: String,
    pub display_name: String,
    pub color: String,
}

#[derive(Debug, Clone)]
pub struct HotReloadReport {
    pub reloaded_files: usize,
    pub label_count: usize,
    pub matched_by: String,
    pub file: Option<String>,
    pub line: Option<usize>,
    pub label: Option<String>,
}

#[inline]
fn pause_duration_for_punct(ch: char) -> Option<f32> {
    match ch {
        '，' | ',' | '、' | '；' | ';' | '：' | ':' => Some(0.12),
        '。' | '.' | '！' | '!' | '？' | '?' | '…' | '—' => Some(0.16),
        _ => None,
    }
}

#[inline]
fn is_pause_punct(ch: char) -> bool {
    pause_duration_for_punct(ch).is_some()
}

#[inline]
fn is_closing_punct(ch: char) -> bool {
    matches!(
        ch,
        '”' | '’' | '」' | '』' | '）' | '】' | '》' | '〉' | '"' | '\'' | ')' | ']'
    )
}

/// 判定打字机推进到 `visible_chars` 个字符后是否应触发标点停顿及停顿时长（秒）。
///
/// 规则：
/// 1. 仅在尚未到达句尾（`0 < visible_chars < full_chars.len()`）时可能停顿；
/// 2. `.` / `:` 前后紧邻 ASCII 数字（如 `3.14`、`12:30`）不停顿；
/// 3. 后续字符 `next_ch` 若仍为可停顿标点或跟随型闭符号（如 `？！`、`……！`、`。”`、`！」`），
///    绝不在中间停顿，必须等整串标点与闭符号全部吐完后再统一停顿一次；
/// 4. 闭符号完整吐完后，若回溯跳过连续闭符号紧邻一个可停顿标点（如 `"快跑！"他喊道`），
///    在闭符号后触发一次停顿；
/// 5. 轻停顿（`，,、；;：:`）为 `0.12s`，句末/重停顿（`。.!！?？…—`）为 `0.16s`。
pub fn punctuation_pause_duration(full_chars: &[char], visible_chars: usize) -> Option<f32> {
    if visible_chars == 0 || visible_chars >= full_chars.len() {
        return None;
    }
    let emitted = full_chars[visible_chars - 1];
    let next_ch = full_chars[visible_chars];

    if is_pause_punct(next_ch) || is_closing_punct(next_ch) {
        return None;
    }

    if matches!(emitted, '.' | ':')
        && visible_chars >= 2
        && full_chars[visible_chars - 2].is_ascii_digit()
        && next_ch.is_ascii_digit()
    {
        return None;
    }

    if let Some(dur) = pause_duration_for_punct(emitted) {
        return Some(dur);
    }

    if is_closing_punct(emitted) {
        let mut idx = visible_chars - 1;
        while idx > 0 && is_closing_punct(full_chars[idx]) {
            idx -= 1;
        }
        let anchor = full_chars[idx];
        if !is_closing_punct(anchor) {
            return pause_duration_for_punct(anchor);
        }
    }

    None
}

#[derive(Debug, Clone)]
pub struct DialogueSearchHit {
    pub file: String,
    pub line: usize,
    pub label: Option<String>,
    pub speaker: String,
    pub text: String,
    pub pc: usize,
}

#[derive(Debug, Clone)]
pub struct AssetPreviewItem {
    pub id: String,
    pub label: String,
    pub group: String,
    pub layers: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct LayeredImageCatalogInfo {
    pub name: String,
    pub groups: Vec<(String, Vec<String>)>,
    pub standalone_attrs: Vec<String>,
}

/// 调试面板 Canvas 目录条目（来自 `project_config.script_extensions.canvases`）。
#[derive(Debug, Clone, PartialEq)]
pub struct CanvasCatalogInfo {
    pub id: String,
    pub kind: String,
    pub looping: bool,
    pub blocking: bool,
    pub duration_secs: f32,
    pub layers: Vec<String>,
}

/// 调试面板动画预设目录条目（来自 `animation.sks` / VM 动画表）。
#[derive(Debug, Clone, PartialEq)]
pub struct AnimationCatalogInfo {
    pub name: String,
    pub total_duration: f32,
    pub keyframe_count: usize,
    /// 涉及的主要属性标识（去重保序，如 `["ycenter", "scale"]`）。
    pub properties: Vec<String>,
    /// 简明摘要文案（如 `"0.60s · 2帧 · 纵移/缩放"`）。
    pub summary: String,
    /// 原始动画声明（供舞台与预览卡片实时求值）。
    pub decl: saki_script::SksAnimationDecl,
}

/// 调试面板与 Studio 站位预设目录条目（来自 `poses.sks` / VM 站位表）。
#[derive(Debug, Clone, PartialEq)]
pub struct PoseCatalogInfo {
    pub id: String,
    pub decl: saki_script::ast::SksPoseDecl,
    /// 简明中文/数值摘要（如 `"1.6x · (0.50, 0.80) · center"` 或 `"自适应 · (0.50, 1.00) · bottomCenter"`）。
    pub summary: String,
}

/// 舞台立绘实时几何包围盒与锚点度量（与 `saki_renderer` 虚拟画布布局公式 100% 一致）。
#[derive(Debug, Clone, PartialEq)]
pub struct StageCharacterMetrics {
    pub tag: String,
    pub canvas_size: [f32; 2],
    /// `[x, y, w, h]`：游戏虚拟坐标系下的立绘渲染矩形。
    pub draw_rect: [f32; 4],
    /// `[pos_x, pos_y]`：锚点在虚拟画布上的像素坐标。
    pub anchor_pos: [f32; 2],
    /// `[ax_frac, ay_frac]`：锚点在立绘矩形内的归一化比例（如 `0.5, 0.5`）。
    pub anchor_frac: [f32; 2],
    /// 当前生效的视口高度缩放比（`viewport_height_scale`，或由 `draw_h / canvas_h` 推算）。
    pub current_scale: f32,
    pub base_xcenter: f32,
    pub base_ycenter: f32,
    pub base_scale: f32,
}

#[derive(Debug, Clone)]
pub(crate) enum FlatOp {
    Node {
        node_id: String,
        file: String,
        line: usize,
        stmt: Stmt,
    },
    JumpIfFalse {
        condition: Expr,
        target: usize,
    },
    JumpUncond {
        target: usize,
    },
}

const MAX_ROLLBACK: usize = 100;
/// 历史记录中最多保留的完整 `RollbackSnapshot` 窗口大小（超出窗口的早期条目置为 `None`，
/// 保留 `ui.history` 纯文本记录不受影响，防止长时游玩数千句对白后内存无限膨胀）。
const MAX_HISTORY_SNAPSHOTS: usize = 150;
const PERSISTENT_DEBOUNCE_SECS: f32 = 0.35;

#[derive(Debug, Clone)]
struct RollbackSnapshot {
    pc: usize,
    call_stack: Vec<usize>,
    vars: BTreeMap<String, Value>,
    scene: SceneState,
    dialogue: DialogueState,
    current_music: Option<String>,
    active_looping_sounds: Vec<String>,
    history_len: usize,
}

#[derive(Debug, Clone)]
struct LabelIncomingEdge {
    /// 前驱所在 label 块的起始 PC
    pred_label_start: usize,
    /// 前驱块内跳出前的结束 PC（重放到该位置之前，不含跳出语句本身）
    pred_end_pc: usize,
    /// 若来自 `Stmt::Menu` 选项分支，记录目标 `Jump`/`Call` 之前的内联语句
    inline_prefix: Vec<Stmt>,
    /// 边类型优先级：0 = 显式 Jump/Call/Menu 跳转或同文件可达顺延；1 = 跨文件可达顺延兜底
    kind_priority: u8,
    /// 相对主线入口的方向等级：0 = 主线前向边；1 = 未接入草稿间边；2 = 回跳/同层边；3 = 孤立块跳入主线
    flow_rank: u8,
}

#[derive(Debug, Clone, Default)]
struct LabelFlowGraph {
    static_ops_len: usize,
    incoming: HashMap<usize, Vec<LabelIncomingEdge>>,
}

#[derive(Debug, Clone)]
enum ReplayStep {
    Op(usize),
    Inline(Stmt),
}

pub struct GameVm {
    pub project_root: PathBuf,
    pub project_meta: ProjectMeta,
    pub project_config: ProjectConfig,
    pub assets: Arc<dyn AssetStore>,
    pub save_storage: Box<dyn SaveStorage>,
    pub platform: Box<dyn PlatformServices>,
    pub audio: AudioEngine,
    pub catalog: DisplayableCatalog,
    pub scene: SceneState,
    pub ui: UiState,
    pub persistent: PersistentStore,
    pub characters: HashMap<String, CharacterDef>,
    pub sks_configs: BTreeMap<String, String>,

    ops: Vec<FlatOp>,
    labels: HashMap<String, usize>,
    label_locations: BTreeMap<String, (String, usize, usize)>,
    pc_labels: Vec<(usize, String)>,
    script_files: Vec<String>,
    node_id_to_pc: HashMap<String, usize>,
    file_line_to_pc: HashMap<(String, usize), usize>,
    flowchart_graph: flowchart::FlowchartGraph,
    label_flow_graph: LabelFlowGraph,

    pc: usize,
    call_stack: Vec<usize>,
    vars: BTreeMap<String, Value>,
    initial_vars: BTreeMap<String, Value>,
    waiting_click: bool,
    waiting_transition: bool,
    waiting_canvas: bool,
    waiting_overlay_close: bool,
    pending_scene_transition: bool,
    pending_hide_transition: bool,
    after_rollback: bool,
    toggle_skip_mode: bool,
    hold_skip_mode: bool,
    seeking_next_choice: bool,
    pause_timer: Option<(f32, bool)>,
    pending_post_transition_pause: Option<f32>,
    pending_voice: Option<String>,
    voice_sustain: bool,
    typewriter_accum: f32,
    typewriter_wait_timer: f32,
    typewriter_waits: Vec<(usize, f32)>,
    typewriter_instant_ranges: Vec<(usize, usize)>,
    timed_expression_timer: Option<(String, Option<String>, String, f32)>,
    active_sks_say: Option<SksSayStmt>,
    auto_timer: f32,
    skip_timer: f32,
    current_say_snapshot: Option<RollbackSnapshot>,
    rollback_stack: Vec<RollbackSnapshot>,
    history_snapshots: Vec<Option<RollbackSnapshot>>,
    history_timestamps: Vec<Option<u64>>,
    pending_events: Vec<UiEvent>,
    current_music_spec: Option<String>,
    active_looping_sounds: Vec<String>,
    save_slot_cache: HashMap<String, (save::SaveSlotFileStamp, SaveSlotInfo)>,
    cinematic_nonce: u64,
    dialogue_shake_armed: bool,
    dev_unlock_gallery: bool,
    full_gallery_catalog: GalleryCatalog,
    video_skip_arm_timer: f32,
    gallery_film_active: bool,
    saved_menu_bgm: Option<String>,
    saved_menu_bgm_pos: f64,
    gallery_music_rng: u64,
    ui_sound_paths: HashMap<UiSoundKind, String>,
    canvas_sound_paths: HashMap<String, String>,
    canvas_cue_canvas_id: Option<String>,
    canvas_cue_last_progress: f32,
    main_menu_enter_sound_path: Option<String>,
    main_menu_bgm_path: Option<String>,
    main_menu_bgm_active: bool,
    external_loading_blocking: bool,
    gallery_media_started: bool,
    extended_rt: extended::ExtendedRuntime,
    persistent_dirty: bool,
    persistent_dirty_elapsed: f32,
    image_dim_cache: std::sync::Mutex<HashMap<String, Option<(u32, u32)>>>,
    log_dir_override: Option<PathBuf>,
}

impl GameVm {
    /// 探测独立发布包（`game.sakipak` 或只读 `game/`）的 `ProjectMeta`（用于决定系统存档目录）。
    pub fn peek_standalone_meta(content_root: &std::path::Path) -> ProjectMeta {
        let game_subdir = content_root.join("game");
        let media_subdir = content_root.join("media");
        let mut roots = Vec::new();
        if game_subdir.is_dir() {
            roots.push(game_subdir.clone());
        }
        if media_subdir.is_dir() {
            roots.push(media_subdir);
        }
        roots.push(content_root.to_path_buf());
        let mut assets = LocalAssetStore::with_roots(roots);
        assets.load_virtual_roots_from_project_json();
        Self::meta_from_standalone_store(content_root, &assets)
    }

    fn meta_from_standalone_store(
        content_root: &std::path::Path,
        assets: &dyn AssetStore,
    ) -> ProjectMeta {
        let pj: ProjectJson = assets
            .read_text("project.json")
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let fallback_name = content_root
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|&s| s != "Resources" && s != "game" && !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "SakiGame".into());
        let name = pj
            .name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(fallback_name);
        let display_name = pj
            .display_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| name.clone());
        let game_dir = if content_root.join("game").is_dir() {
            content_root.join("game")
        } else {
            content_root.to_path_buf()
        };
        let push_unique = |out: &mut Vec<String>, raw: &str| {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                out.push(trimmed.to_string());
            }
        };
        let mut legacy_saki1_names = Vec::new();
        for n in &pj.legacy_saki1_names {
            push_unique(&mut legacy_saki1_names, n);
        }
        let mut legacy_app_ids = Vec::new();
        for id in &pj.legacy_app_ids {
            push_unique(&mut legacy_app_ids, id);
        }
        for path in [
            "game_config.txt",
            "Assets/game_config.txt",
            "assets/game_config.txt",
        ] {
            if let Ok(text) = assets.read_text(path) {
                let (cfg_name, cfg_app_id) = parse_saki1_game_config(&text);
                if let Some(n) = cfg_name {
                    push_unique(&mut legacy_saki1_names, &n);
                }
                if let Some(id) = cfg_app_id {
                    push_unique(&mut legacy_app_ids, &id);
                }
            }
        }
        for path in [
            "default_game.txt",
            "Assets/default_game.txt",
            "assets/default_game.txt",
        ] {
            if let Ok(text) = assets.read_text(path) {
                if let Some(n) = parse_saki1_default_game(&text) {
                    push_unique(&mut legacy_saki1_names, &n);
                }
            }
        }
        ProjectMeta {
            name,
            display_name,
            path: content_root.to_path_buf(),
            ui_src_dir: content_root.join("ui_src"),
            ui_baked_dir: game_dir.join("ui_baked"),
            game_dir,
            steam_app_id: assets
                .read_text("steam_appid.txt")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            extra_asset_roots: Vec::new(),
            start_label: pj.start_label,
            legacy_saki1_names,
            legacy_app_ids,
        }
    }

    /// 跨平台纯 `AssetStore` 加载入口（供 Web/WASM 内存分块 `.sakipak` 与独立发布包共用，零磁盘依赖）。
    pub fn load_from_store(
        assets: Arc<dyn AssetStore>,
        save_storage: Box<dyn SaveStorage>,
        audio: AudioEngine,
    ) -> Result<Self> {
        let virtual_root = PathBuf::new();
        let project_meta = Self::meta_from_standalone_store(&virtual_root, assets.as_ref());
        let project_config = ProjectConfig::load_from_store(assets.as_ref()).unwrap_or_default();

        let parsed_files: Vec<ScriptFile> = if assets.exists(COMPILED_SCRIPTS_ASSET_PATH) {
            let bytes = assets.read_bytes(COMPILED_SCRIPTS_ASSET_PATH)?;
            decode_script_bundle(&bytes)?
        } else {
            let all_files = assets.list_files();
            let script_files =
                filter_discoverable_script_paths(&all_files, ScriptFormatFilter::All);

            let mut out = Vec::with_capacity(script_files.len());
            for rel in &script_files {
                let src = assets.read_text(rel)?;
                out.push(parse_script_file(rel, &src)?);
            }
            out
        };

        Self::build_vm(
            virtual_root,
            project_meta,
            project_config,
            assets,
            save_storage,
            audio,
            parsed_files,
            None,
        )
    }

    /// 独立发布模式加载：从 `content_root`（包含 `game.sakipak` 或导出后的 `game/` + `media/`）
    /// 直接通过 `AssetStore` 加载剧本、配置与资产，不依赖 `ui_src/` 与开发工作区。
    pub fn load_standalone(
        content_root: PathBuf,
        save_storage: Box<dyn SaveStorage>,
    ) -> Result<Self> {
        Self::load_standalone_with_log_dir(content_root, save_storage, None)
    }

    /// 独立发布模式加载，允许真实运行时显式注入外部日志目录（如用户下载目录）。
    pub fn load_standalone_with_log_dir(
        content_root: PathBuf,
        save_storage: Box<dyn SaveStorage>,
        log_dir_override: Option<PathBuf>,
    ) -> Result<Self> {
        let game_subdir = content_root.join("game");
        let media_subdir = content_root.join("media");
        let mut roots = Vec::new();
        if game_subdir.is_dir() {
            roots.push(game_subdir);
        }
        if media_subdir.is_dir() {
            roots.push(media_subdir);
        }
        roots.push(content_root.clone());

        let mut store = LocalAssetStore::with_roots(roots);
        store.load_virtual_roots_from_project_json();
        let assets: Arc<dyn AssetStore> = Arc::new(store);
        let project_meta = Self::meta_from_standalone_store(&content_root, assets.as_ref());
        let project_config = ProjectConfig::load_from_store(assets.as_ref()).unwrap_or_default();

        // 优先加载预编译二进制剧本 `scripts.sakibc`（独立发布包不含原始 `.rpy`/`.sks` 文本）；
        // 若不存在则回退到 `.rpy` + `.sks` 双格式扫描以兼容散文件导出包。
        let parsed_files: Vec<ScriptFile> = if assets.exists(COMPILED_SCRIPTS_ASSET_PATH) {
            let bytes = assets.read_bytes(COMPILED_SCRIPTS_ASSET_PATH)?;
            decode_script_bundle(&bytes)?
        } else {
            let all_files = assets.list_files();
            let script_files =
                filter_discoverable_script_paths(&all_files, ScriptFormatFilter::All);

            let mut out = Vec::with_capacity(script_files.len());
            for rel in &script_files {
                let src = assets.read_text(rel)?;
                out.push(parse_script_file(rel, &src)?);
            }
            out
        };

        Self::build_vm(
            content_root,
            project_meta,
            project_config,
            assets,
            save_storage,
            AudioEngine::new(),
            parsed_files,
            log_dir_override,
        )
    }

    pub fn load_project(
        project_root: PathBuf,
        save_storage: Box<dyn SaveStorage>,
    ) -> Result<Self> {
        Self::load_project_with_log_dir(project_root, save_storage, None)
    }

    /// 开发工程模式加载，允许真实运行时显式注入外部日志目录（如用户下载目录）。
    pub fn load_project_with_log_dir(
        project_root: PathBuf,
        save_storage: Box<dyn SaveStorage>,
        log_dir_override: Option<PathBuf>,
    ) -> Result<Self> {
        let project_meta = ProjectMeta::load_or_default(&project_root);
        let game_dir = project_meta.game_dir.clone();
        let _ = LocalAssetStore::join_media_parts(&project_root);
        let _ = LocalAssetStore::join_media_parts(&game_dir);
        for extra in &project_meta.extra_asset_roots {
            if extra.exists() {
                let _ = LocalAssetStore::join_media_parts(extra);
            }
        }
        let project_config =
            ProjectConfig::load_for_game_dir(&game_dir).unwrap_or_default();

        let mut roots = vec![game_dir.clone(), project_root.clone()];
        for extra in &project_meta.extra_asset_roots {
            if extra.exists() {
                roots.push(extra.clone());
                // 若 extra_asset_roots 指向原版 SakiEngine 工程的 `Assets/` 目录，
                // 自动补充其同级 `GameScript/` 以发现 `.sks` 剧本（避免遍历整个上层工程目录）
                if extra
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("assets"))
                {
                    if let Some(sibling_gs) = extra.parent().map(|p| p.join("GameScript")) {
                        if sibling_gs.is_dir() && !roots.contains(&sibling_gs) {
                            roots.push(sibling_gs);
                        }
                    }
                }
            }
        }
        let assets: Arc<dyn AssetStore> = Arc::new(LocalAssetStore::with_roots(roots));

        // 收集并解析所有 `.rpy` 与 `.sks` 剧本文件（只读取项目 `game/` 或 `GameScript/` 下的有效脚本）
        let local_scripts = collect_local_script_files(&game_dir);
        let script_files: Vec<String> = if !local_scripts.is_empty() {
            local_scripts
        } else {
            let all_files = assets.list_files();
            filter_discoverable_script_paths(&all_files, ScriptFormatFilter::All)
        };

        let parsed_files: Vec<ScriptFile> = if script_files.is_empty()
            && assets.exists(COMPILED_SCRIPTS_ASSET_PATH)
        {
            let bytes = assets.read_bytes(COMPILED_SCRIPTS_ASSET_PATH)?;
            decode_script_bundle(&bytes)?
        } else {
            let mut out = Vec::with_capacity(script_files.len());
            for rel in &script_files {
                let full = game_dir.join(rel);
                let src = if full.is_file() {
                    std::fs::read_to_string(&full)?
                } else {
                    String::from_utf8_lossy(&assets.read_bytes(rel)?).into_owned()
                };
                out.push(parse_script_file(rel, &src)?);
            }
            out
        };

        Self::build_vm(
            project_root,
            project_meta,
            project_config,
            assets,
            save_storage,
            AudioEngine::new(),
            parsed_files,
            log_dir_override,
        )
    }

    fn build_vm(
        project_root: PathBuf,
        project_meta: ProjectMeta,
        project_config: ProjectConfig,
        assets: Arc<dyn AssetStore>,
        save_storage: Box<dyn SaveStorage>,
        audio: AudioEngine,
        parsed_files: Vec<ScriptFile>,
        log_dir_override: Option<PathBuf>,
    ) -> Result<Self> {
        let persistent = PersistentStore::load(save_storage.as_ref());

        let mut catalog = DisplayableCatalog::default();
        catalog.register_builtins();
        // 初始化阶段仅枚举一次全量资产文件列表，复用于 SKS 索引、自动背景与鉴赏目录扫描（4 次扫盘 -> 1 次）
        let all_asset_files = assets.list_files();
        let mut sks_assets = SksAssetIndex::try_build_from_file_list(&all_asset_files)
            .map_err(|dups| anyhow::anyhow!(format_duplicate_image_errors(&dups)))?;
        sks_assets.pose_overlays = project_config.character_pose_overlays.clone();
        catalog.sks_assets = sks_assets;

        // 自动扫描 `assets/images/bg` 与 `images/bg` 背景图（等价于原版 `auto_backgrounds.rpy` 的 `xysize=(1280, 720)`）
        for prefix in ["assets/images/bg", "images/bg"] {
            for (img_name, rel_path) in
                LocalAssetStore::discover_auto_backgrounds_from_files(&all_asset_files, prefix)
            {
                catalog.images.entry(img_name).or_insert(ImageEntry {
                    value: Some(Expr::Str(rel_path)),
                    atl: Vec::new(),
                    fit_to_viewport: true,
                });
            }
        }

        let platform = Box::new(LocalPlatformServices::new(None));
        let mut vm = Self {
            project_root,
            project_meta: project_meta.clone(),
            project_config,
            assets,
            save_storage,
            platform,
            audio,
            catalog,
            scene: SceneState::default(),
            ui: UiState::default(),
            persistent,
            characters: HashMap::new(),
            sks_configs: BTreeMap::new(),
            ops: Vec::new(),
            labels: HashMap::new(),
            label_locations: BTreeMap::new(),
            pc_labels: Vec::new(),
            script_files: parsed_files.iter().map(|sf| sf.path.clone()).collect(),
            node_id_to_pc: HashMap::new(),
            file_line_to_pc: HashMap::new(),
            flowchart_graph: flowchart::FlowchartGraph::default(),
            label_flow_graph: LabelFlowGraph::default(),
            pc: 0,
            call_stack: Vec::new(),
            vars: BTreeMap::new(),
            initial_vars: BTreeMap::new(),
            waiting_click: false,
            waiting_transition: false,
            waiting_canvas: false,
            waiting_overlay_close: false,
            pending_scene_transition: false,
            pending_hide_transition: false,
            after_rollback: false,
            toggle_skip_mode: false,
            hold_skip_mode: false,
            seeking_next_choice: false,
            pause_timer: None,
            pending_post_transition_pause: None,
            pending_voice: None,
            voice_sustain: false,
            typewriter_accum: 0.0,
            typewriter_wait_timer: 0.0,
            typewriter_waits: Vec::new(),
            typewriter_instant_ranges: Vec::new(),
            timed_expression_timer: None,
            active_sks_say: None,
            auto_timer: 0.0,
            skip_timer: 0.0,
            current_say_snapshot: None,
            rollback_stack: Vec::new(),
            history_snapshots: Vec::new(),
            history_timestamps: Vec::new(),
            pending_events: Vec::new(),
            current_music_spec: None,
            active_looping_sounds: Vec::new(),
            save_slot_cache: HashMap::new(),
            cinematic_nonce: 0,
            dialogue_shake_armed: false,
            dev_unlock_gallery: false,
            full_gallery_catalog: GalleryCatalog::default(),
            video_skip_arm_timer: 0.0,
            gallery_film_active: false,
            saved_menu_bgm: None,
            saved_menu_bgm_pos: 0.0,
            gallery_music_rng: 0x9e37_79b9_7f4a_7c15,
            ui_sound_paths: HashMap::new(),
            canvas_sound_paths: HashMap::new(),
            canvas_cue_canvas_id: None,
            canvas_cue_last_progress: -1.0,
            main_menu_enter_sound_path: None,
            main_menu_bgm_path: None,
            main_menu_bgm_active: false,
            external_loading_blocking: false,
            gallery_media_started: false,
            extended_rt: extended::ExtendedRuntime::default(),
            persistent_dirty: false,
            persistent_dirty_elapsed: 0.0,
            image_dim_cache: std::sync::Mutex::new(HashMap::new()),
            log_dir_override,
        };

        vm.scene.transition_aliases = vm.project_config.transition_aliases.clone();
        vm.apply_project_config_to_scene();
        vm.ui.speaker_styles = vm.project_config.dialogue_speaker_styles.clone();
        vm.ui.ui_transition = vm.project_config.ui_transition.clone();
        vm.ui.preview_samples = vm.project_config.preview_samples.clone();
        for (k, v) in &vm.project_config.defines {
            vm.vars.entry(k.clone()).or_insert_with(|| save::json_to_value(v));
        }
        vm.ui.game_title = project_meta.display_name.clone();
        vm.compile_scripts(&parsed_files);
        vm.sync_sks_pose_rules();
        vm.restore_persisted_settings();
        vm.init_extended_module();
        vm.init_ui_sounds();
        vm.init_main_menu_bgm();
        vm.init_studio_splash();
        // `pixel_pip` 预设启动即展示开场分段加载页（LoadingKind::Startup），
        // 在加载页完成淡出释放前阻塞主菜单 BGM 与主菜单入场音效，避免加载阶段提前出声。
        vm.external_loading_blocking = vm.project_config.uses_pixel_ui();
        let hidden_unlocked = vm
            .project_config
            .gallery_unlock
            .hidden_flag
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|flag| vm.persistent.data.get(flag).is_some_and(Value::is_truthy))
            .unwrap_or_else(|| vm.project_config.gallery_unlock.unlock_flag.is_none());
        vm.full_gallery_catalog = GalleryCatalog::load_from_store_with_config_and_files(
            vm.assets.as_ref(),
            &vm.project_config,
            hidden_unlocked,
            Some(&all_asset_files),
        );
        vm.rebuild_flowchart_graph();
        vm.sync_flowchart_unlocks();
        vm.backfill_seen_gallery_if_needed();
        vm.sync_unlock_and_theme_state();
        if vm.project_config.lock_light_mode {
            vm.ui.main_menu_theme_light = true;
        }
        vm.refresh_gallery_catalog();
        if vm.ui.is_sks_project {
            vm.ui.gallery.char_expression = vm
                .ui
                .gallery
                .active_character()
                .map(|c| c.default_expression_index())
                .unwrap_or(0);
            vm.sync_gallery_custom_fields();
        }
        vm.sync_dev_log_file_path();
        vm.refresh_main_menu_copyright();
        vm.ui.custom.insert(
            "flowchart_chapter".into(),
            vm.ui.flowchart.chapter_label(),
        );
        // 启动阶段仅扫描当前页轻量元数据（槽位/章名/对白摘要/时间），推迟到进入存/读档界面再按需读取 640×360 PNG 缩略图
        vm.refresh_save_slots_metadata_only();
        vm.refresh_has_continue_save();
        vm.sync_audio_volumes();
        vm.sync_main_menu_bgm();
        if vm.ui.splash.is_none()
            && !vm.external_loading_blocking
            && vm.ui.screen == ActiveScreen::MainMenu
        {
            vm.play_main_menu_enter_sound();
        }
        vm.append_file_log("BOOT", &format!("VM initialized for project {}", vm.ui.game_title));
        Ok(vm)
    }

    pub fn set_dev_unlock_gallery(&mut self, unlocked: bool) {
        self.dev_unlock_gallery = unlocked;
        self.sync_unlock_and_theme_state();
        self.refresh_gallery_catalog();
    }

    pub fn is_waiting_transition(&self) -> bool {
        self.waiting_transition
    }

    pub fn is_waiting_canvas(&self) -> bool {
        self.waiting_canvas
    }

    pub fn has_active_pause(&self) -> bool {
        self.pause_timer.is_some()
    }

    pub(crate) fn main_menu_theme_key(&self) -> &str {
        self.project_config
            .gallery_unlock
            .main_menu_theme_key
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("main_menu_theme")
    }

    fn sanitize_project_prefix(&self) -> String {
        let cleaned: String = self
            .project_meta
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let trimmed = cleaned.trim_matches('_');
        if trimmed.is_empty() {
            "saki".to_string()
        } else {
            trimmed.to_string()
        }
    }

    fn reset_scene_with_aliases(&mut self, scene: SceneState) {
        self.scene = scene;
        self.scene.transition_aliases = self.project_config.transition_aliases.clone();
        self.apply_project_config_to_scene();
    }

    fn resolve_command_alias<'a>(&'a self, raw: &'a str) -> (&'a str, Option<&'a str>) {
        let target = self
            .project_config
            .command_aliases
            .get(raw)
            .map(String::as_str)
            .unwrap_or(raw);
        if let Some((cmd, variant)) = target.split_once(':') {
            (cmd, Some(variant))
        } else {
            (target, None)
        }
    }

    fn resolve_transition_name<'a>(&'a self, raw: &'a str) -> &'a str {
        self.project_config
            .transition_aliases
            .get(raw)
            .map(String::as_str)
            .unwrap_or(raw)
    }

    fn is_dialogue_shake_expr(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Ident(n) => self.resolve_transition_name(n.as_str()) == "dialogue_shake",
            Expr::Call { callee, .. } => {
                let name = expr_dotted_name(callee);
                self.resolve_transition_name(name.as_str()) == "dialogue_shake"
            }
            _ => false,
        }
    }

    fn is_squint_expr(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Ident(n) => self.resolve_transition_name(n.as_str()) == "squint",
            Expr::Call { callee, .. } => {
                let name = expr_dotted_name(callee);
                self.resolve_transition_name(name.as_str()) == "squint"
            }
            _ => false,
        }
    }

    fn lookup_cinematic_clip(&self, clip_id: &str) -> Option<(String, String, f32)> {
        if let Some(cfg) = self.project_config.videos.cinematic_clips.get(clip_id) {
            let preset = if cfg.preset.trim().is_empty() {
                "noise_dark".to_string()
            } else {
                cfg.preset.clone()
            };
            return Some((cfg.path.clone(), preset, cfg.opacity.unwrap_or(0.0)));
        }
        // 允许剧本直接传资产路径
        if (clip_id.contains('/') || clip_id.ends_with(".webm") || clip_id.ends_with(".mp4"))
            && self.assets.exists(clip_id)
        {
            return Some((clip_id.to_string(), "noise_dark".to_string(), 0.0));
        }
        None
    }

    fn splash_timings(&self) -> (f32, f32, f32) {
        if let Some(sp) = self.project_config.splash.as_ref() {
            (
                sp.show_secs.max(0.1),
                sp.fade_secs.max(0.05),
                sp.leave_secs.max(0.05),
            )
        } else {
            (
                STUDIO_SPLASH_SHOW_SECS,
                STUDIO_SPLASH_FADE_SECS,
                STUDIO_SPLASH_LEAVE_SECS,
            )
        }
    }

    pub fn sync_unlock_and_theme_state(&mut self) {
        let unlock_flag = self
            .project_config
            .gallery_unlock
            .unlock_flag
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);
        let hidden_flag = self
            .project_config
            .gallery_unlock
            .hidden_flag
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);
        let theme_key = self.main_menu_theme_key().to_string();
        let default_theme = self
            .project_config
            .gallery_unlock
            .default_theme
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase());

        let stored = self
            .persistent
            .data
            .get(&theme_key)
            .and_then(|v| match v {
                Value::Str(s) if s == "light" || s == "dark" => Some(s.as_str()),
                _ => None,
            })
            .map(str::to_string);

        let hidden_end_real = hidden_flag
            .as_deref()
            .map(|f| self.persistent.data.get(f).is_some_and(Value::is_truthy))
            .unwrap_or_else(|| unlock_flag.is_none());
        let hidden_end = self.dev_unlock_gallery || hidden_end_real;

        let Some(gate_flag) = unlock_flag else {
            // 未配置解锁门控时默认全解锁鉴赏档案与主菜单昼/夜主题切换
            self.ui.gallery.unlocked = true;
            self.ui.gallery.hidden_end_unlocked = hidden_end;
            self.full_gallery_catalog.apply_unlock_state(hidden_end);
            self.ui.gallery.catalog.apply_unlock_state(hidden_end);
            self.ui.main_menu_theme_unlocked = true;
            let default_light = !matches!(default_theme.as_deref(), Some("dark"));
            self.ui.main_menu_theme_light = match stored.as_deref() {
                Some("light") => true,
                Some("dark") => false,
                _ => default_light,
            };
            return;
        };

        let true_end_real = self
            .persistent
            .data
            .get(&gate_flag)
            .is_some_and(Value::is_truthy);
        let true_end = self.dev_unlock_gallery || true_end_real;
        self.ui.gallery.unlocked = true_end;
        self.ui.gallery.hidden_end_unlocked = hidden_end;
        self.full_gallery_catalog.apply_unlock_state(hidden_end);
        self.ui.gallery.catalog.apply_unlock_state(hidden_end);

        let locked_default_light = matches!(default_theme.as_deref(), Some("light"));
        self.ui.main_menu_theme_unlocked = true_end;
        if true_end {
            match stored.as_deref() {
                Some("light") => self.ui.main_menu_theme_light = true,
                Some("dark") => self.ui.main_menu_theme_light = false,
                _ => {
                    if true_end_real {
                        self.ui.main_menu_theme_light = true;
                        self.persistent
                            .data
                            .insert(theme_key, Value::Str("light".into()));
                        let _ = self.persistent.save(self.save_storage.as_ref());
                    } else {
                        self.ui.main_menu_theme_light = locked_default_light;
                    }
                }
            }
        } else {
            self.ui.main_menu_theme_light = locked_default_light;
        }
    }

    pub fn flush_persistent(&self) {
        let _ = self.persistent.save(self.save_storage.as_ref());
    }

    /// 标记持久化设置待防抖落盘（在 `tick` 连续 0.35s 无新修改、或显式刷新/存档/退出/析构时统一写盘）。
    pub fn mark_persistent_dirty(&mut self) {
        self.persistent_dirty = true;
        self.persistent_dirty_elapsed = 0.0;
    }

    /// 若存在待防抖落盘的设置修改，立即同步写入磁盘并清零脏标志。
    pub fn flush_persistent_settings(&mut self) {
        if self.persistent_dirty {
            self.persist_settings();
            self.persistent_dirty = false;
            self.persistent_dirty_elapsed = 0.0;
        }
    }

    /// 静默同步真实窗口全屏状态到 `ui.settings.fullscreen`（绝不发射 `UiEvent::ToggleFullscreen` 防止回环）。
    pub fn sync_window_fullscreen(&mut self, fullscreen: bool) {
        if self.ui.settings.fullscreen != fullscreen {
            self.ui.settings.fullscreen = fullscreen;
            self.mark_persistent_dirty();
        }
    }

    /// 持久化保存全部 `SettingsState`（及扩展设置）字段并即时落盘。
    fn persist_settings(&mut self) {
        self.sync_extended_settings_to_persistent_data();
        self.persistent.settings_saved = Some(self.ui.settings.clone());
        self.persistent.data.insert(
            "script_language".into(),
            Value::Str(self.ui.settings.script_language.clone()),
        );
        self.persistent_dirty = false;
        self.persistent_dirty_elapsed = 0.0;
        self.flush_persistent();
    }

    /// 启动时从 `PersistentStore` 完整恢复全部持久化设置项。
    fn restore_persisted_settings(&mut self) {
        if let Some(saved) = self.persistent.settings_saved.clone() {
            let active_backend = self.ui.settings.active_backend_name.clone();
            let supported = self.ui.settings.supported_backends.clone();
            let default_lang = self.ui.settings.default_script_language.clone();
            let mut restored = saved;
            restored.active_backend_name = active_backend;
            restored.supported_backends = supported;
            restored.backend_restart_pending = false;
            restored.default_script_language = default_lang;
            restored.settings_tab = "system".into();
            restored.help_tab = "controls".into();
            if let Some(norm) = normalize_language_tag(&restored.script_language) {
                restored.script_language = norm.to_string();
            } else {
                restored.script_language = restored.default_script_language.clone();
            }
            restored.dialog_opacity = restored.dialog_opacity.clamp(0.3, 1.0);
            if !restored.auto_forward_time.is_finite() || restored.auto_forward_time <= 0.0 {
                restored.auto_forward_time = 1.5;
            } else if self.project_config.uses_pixel_ui()
                && (restored.auto_forward_time - 15.0).abs() < 0.01
            {
                // 迁移历史默认 15.0s：像素 UI 无独立自动推进滑条，对齐原版 AutoPlayManager 1.5s 阅读停顿
                restored.auto_forward_time = 1.5;
            } else {
                restored.auto_forward_time = restored.auto_forward_time.clamp(0.5, 30.0);
            }
            restored.master_volume = restored.master_volume.clamp(0.0, 1.0);
            restored.music_volume = restored.music_volume.clamp(0.0, 1.0);
            restored.sound_volume = restored.sound_volume.clamp(0.0, 1.0);
            restored.voice_volume = restored.voice_volume.clamp(0.0, 1.0);
            for v in restored.char_voice_volumes.values_mut() {
                *v = v.clamp(0.0, 1.0);
            }
            self.ui.settings = restored;
            self.scene.mouse_parallax_enabled = self.ui.settings.mouse_parallax;
            self.ui.dialogue.auto_mode = self.ui.settings.auto_forward_enabled;
            let sks_chars: Vec<(String, String)> = self
                .catalog
                .sks_characters
                .values()
                .map(|c| (c.id.clone(), c.display_name.clone()))
                .collect();
            for (id, raw_name) in sks_chars {
                let loc = self.localize_text(&raw_name);
                if let Some(def) = self.characters.get_mut(&id) {
                    def.display_name = loc;
                }
            }
            return;
        }
        if let Some(Value::Str(lang)) = self.persistent.data.get("script_language").cloned() {
            if let Some(norm) = normalize_language_tag(&lang) {
                self.ui.settings.script_language = norm.to_string();
            }
        }
    }

    /// 动态配置外部日志目录（传入 `Some(dir)` 时写入 `<dir>/<project>_saki.log`；传入 `None` 时严格回退到 `save_storage` 沙箱）。
    pub fn set_log_dir(&mut self, dir: Option<PathBuf>) {
        self.log_dir_override = dir;
        self.sync_dev_log_file_path();
    }

    /// 探测日志文件保存路径：
    /// 1. 若宿主显式注入了外部日志目录（如真实 `saki_runtime` 传入的用户下载目录），写入 `<dir>/<project>_saki.log`；
    /// 2. 否则严格留在 `save_storage.root_dir()` 内（`saki.log`），绝不逃逸到宿主全局目录；
    /// 3. 若 `save_storage` 为纯内存/无磁盘根目录（如测试 `MemorySaveStorage` 或 Web），返回 `None` 不落盘。
    pub fn log_file_path(&self) -> Option<PathBuf> {
        if let Some(ref dir) = self.log_dir_override {
            let filename = format!("{}_saki.log", self.sanitize_project_prefix());
            return Some(dir.join(filename));
        }
        self.save_storage.root_dir().map(|dir| dir.join("saki.log"))
    }

    fn sync_dev_log_file_path(&mut self) {
        if let Some(path) = self.log_file_path() {
            self.ui.custom.insert(
                "dev_log_file_path".into(),
                format!("当前日志文件: {}", path.display()),
            );
        } else {
            self.ui.custom.remove("dev_log_file_path");
        }
    }

    fn refresh_main_menu_copyright(&mut self) {
        let text = self
            .project_config
            .copyright
            .clone()
            .unwrap_or_default();
        self.ui
            .custom
            .insert("main_menu_copyright".into(), text);
    }

    /// 当 `settings.file_logging` 开启时，追加一行带时间戳的运行日志到磁盘。
    fn append_file_log(&self, category: &str, message: &str) {
        if !self.ui.settings.file_logging {
            return;
        }
        self.write_file_log_line(category, message);
    }

    fn write_file_log_line(&self, category: &str, message: &str) {
        use std::io::Write;
        let Some(path) = self.log_file_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            let _ = writeln!(f, "[{ts}] [{category}] {message}");
        }
    }

    /// 探测项目配置的或通用约定路径的 UI 按键音效并在后台线程预解码常驻缓存（零延迟播放）。
    fn init_ui_sounds(&mut self) {
        let specs: &[(UiSoundKind, &str, &[&str])] = &[
            (
                UiSoundKind::Button,
                "button",
                &[
                    "assets/audio/ui_button.wav",
                    "assets/audio/ui_button.ogg",
                    "assets/audio/ui_button.mp3",
                    "audio/ui_button.wav",
                    "audio/ui_button.ogg",
                    "audio/ui_button.mp3",
                    "Assets/sound/ui_button.wav",
                    "Assets/sound/ui_button.ogg",
                    "Assets/sound/ui_button.mp3",
                    "assets/sound/ui_button.wav",
                    "assets/sound/ui_button.ogg",
                    "assets/sound/ui_button.mp3",
                    "sound/ui_button.wav",
                    "sound/ui_button.ogg",
                    "sound/ui_button.mp3",
                ],
            ),
            (
                UiSoundKind::Hover,
                "hover",
                &[
                    "assets/audio/ui_hover.wav",
                    "assets/audio/ui_hover.ogg",
                    "assets/audio/ui_hover.mp3",
                    "audio/ui_hover.wav",
                    "audio/ui_hover.ogg",
                    "audio/ui_hover.mp3",
                    "Assets/sound/ui_hover.wav",
                    "Assets/sound/ui_hover.ogg",
                    "Assets/sound/ui_hover.mp3",
                    "assets/sound/ui_hover.wav",
                    "assets/sound/ui_hover.ogg",
                    "assets/sound/ui_hover.mp3",
                    "sound/ui_hover.wav",
                    "sound/ui_hover.ogg",
                    "sound/ui_hover.mp3",
                ],
            ),
            (
                UiSoundKind::Switch,
                "switch",
                &[
                    "assets/audio/ui_switch.wav",
                    "assets/audio/ui_switch.ogg",
                    "assets/audio/ui_switch.mp3",
                    "audio/ui_switch.wav",
                    "audio/ui_switch.ogg",
                    "audio/ui_switch.mp3",
                    "Assets/sound/ui_switch.wav",
                    "Assets/sound/ui_switch.ogg",
                    "Assets/sound/ui_switch.mp3",
                    "assets/sound/ui_switch.wav",
                    "assets/sound/ui_switch.ogg",
                    "assets/sound/ui_switch.mp3",
                    "sound/ui_switch.wav",
                    "sound/ui_switch.ogg",
                    "sound/ui_switch.mp3",
                ],
            ),
            (
                UiSoundKind::Slider,
                "slider",
                &[
                    "assets/audio/ui_slider.wav",
                    "assets/audio/ui_slider.ogg",
                    "assets/audio/ui_slider.mp3",
                    "audio/ui_slider.wav",
                    "audio/ui_slider.ogg",
                    "audio/ui_slider.mp3",
                    "Assets/sound/ui_slider.wav",
                    "Assets/sound/ui_slider.ogg",
                    "Assets/sound/ui_slider.mp3",
                    "assets/sound/ui_slider.wav",
                    "assets/sound/ui_slider.ogg",
                    "assets/sound/ui_slider.mp3",
                    "sound/ui_slider.wav",
                    "sound/ui_slider.ogg",
                    "sound/ui_slider.mp3",
                ],
            ),
            (
                UiSoundKind::Confirm,
                "confirm",
                &[
                    "assets/audio/ui_confirm.wav",
                    "assets/audio/ui_confirm.ogg",
                    "assets/audio/ui_confirm.mp3",
                    "audio/ui_confirm.wav",
                    "audio/ui_confirm.ogg",
                    "audio/ui_confirm.mp3",
                    "Assets/sound/ui_confirm.wav",
                    "Assets/sound/ui_confirm.ogg",
                    "Assets/sound/ui_confirm.mp3",
                    "assets/sound/ui_confirm.wav",
                    "assets/sound/ui_confirm.ogg",
                    "assets/sound/ui_confirm.mp3",
                    "sound/ui_confirm.wav",
                    "sound/ui_confirm.ogg",
                    "sound/ui_confirm.mp3",
                ],
            ),
            (
                UiSoundKind::Cancel,
                "cancel",
                &[
                    "assets/audio/ui_cancel.wav",
                    "assets/audio/ui_cancel.ogg",
                    "assets/audio/ui_cancel.mp3",
                    "audio/ui_cancel.wav",
                    "audio/ui_cancel.ogg",
                    "audio/ui_cancel.mp3",
                    "Assets/sound/ui_cancel.wav",
                    "Assets/sound/ui_cancel.ogg",
                    "Assets/sound/ui_cancel.mp3",
                    "assets/sound/ui_cancel.wav",
                    "assets/sound/ui_cancel.ogg",
                    "assets/sound/ui_cancel.mp3",
                    "sound/ui_cancel.wav",
                    "sound/ui_cancel.ogg",
                    "sound/ui_cancel.mp3",
                ],
            ),
            (
                UiSoundKind::Toast,
                "toast",
                &[
                    "assets/audio/ui_toast.wav",
                    "assets/audio/ui_toast.ogg",
                    "assets/audio/ui_toast.mp3",
                    "audio/ui_toast.wav",
                    "audio/ui_toast.ogg",
                    "audio/ui_toast.mp3",
                    "Assets/sound/ui_toast.wav",
                    "Assets/sound/ui_toast.ogg",
                    "Assets/sound/ui_toast.mp3",
                    "assets/sound/ui_toast.wav",
                    "assets/sound/ui_toast.ogg",
                    "assets/sound/ui_toast.mp3",
                    "sound/ui_toast.wav",
                    "sound/ui_toast.ogg",
                    "sound/ui_toast.mp3",
                ],
            ),
        ];
        for &(kind, cfg_key, candidates) in specs {
            let configured = self
                .project_config
                .audio
                .ui_sounds
                .get(cfg_key)
                .filter(|p| !p.trim().is_empty() && self.assets.exists(p))
                .cloned();
            let resolved = configured.or_else(|| {
                candidates
                    .iter()
                    .find(|&&p| self.assets.exists(p))
                    .map(|&p| p.to_string())
            });
            if let Some(found) = resolved {
                self.audio
                    .preload_ui_clip_from_store(self.assets.as_ref(), &found);
                self.ui_sound_paths.insert(kind, found);
            }
        }
        // 演出节拍伴音键（仅当 `saki.config.json -> audio.ui_sounds` 显式配置了对应键且资源存在时加载，零副作用）
        const CANVAS_CUE_KEYS: &[&str] = &[
            "clock_tick",
            "clock_invert",
            "linux_static",
            "impact_crash",
            "linux_key",
            "linux_error",
        ];
        for &cue_key in CANVAS_CUE_KEYS {
            if let Some(path) = self
                .project_config
                .audio
                .ui_sounds
                .get(cue_key)
                .filter(|p| !p.trim().is_empty() && self.assets.exists(p))
                .cloned()
            {
                self.audio
                    .preload_ui_clip_from_store(self.assets.as_ref(), &path);
                self.canvas_sound_paths.insert(cue_key.to_string(), path);
            }
        }
        let configured_enter = self
            .project_config
            .audio
            .ui_sounds
            .get("main_menu_enter")
            .or_else(|| self.project_config.audio.ui_sounds.get("enter"))
            .filter(|p| !p.trim().is_empty() && self.assets.exists(p))
            .cloned();
        let main_in_candidates = [
            "assets/audio/ui_main_enter.wav",
            "assets/audio/ui_main_enter.ogg",
            "assets/audio/ui_main_enter.mp3",
            "audio/ui_main_enter.wav",
            "audio/ui_main_enter.ogg",
            "audio/ui_main_enter.mp3",
            "Assets/sound/ui_main_enter.wav",
            "Assets/sound/ui_main_enter.ogg",
            "Assets/sound/ui_main_enter.mp3",
            "assets/sound/ui_main_enter.wav",
            "assets/sound/ui_main_enter.ogg",
            "assets/sound/ui_main_enter.mp3",
            "sound/ui_main_enter.wav",
            "sound/ui_main_enter.ogg",
            "sound/ui_main_enter.mp3",
        ];
        let enter_resolved = configured_enter.or_else(|| {
            main_in_candidates
                .iter()
                .find(|&&p| self.assets.exists(p))
                .map(|&p| p.to_string())
        });
        if let Some(found) = enter_resolved {
            self.audio
                .preload_ui_clip_from_store(self.assets.as_ref(), &found);
            self.main_menu_enter_sound_path = Some(found);
        }
    }

    /// 播放主菜单入场音效（由 `ProjectConfig.audio.ui_sounds["main_menu_enter"]` 或通用约定路径配置）。
    pub fn play_main_menu_enter_sound(&self) -> bool {
        if self.ui.settings.all_muted {
            return false;
        }
        let Some(path) = self.main_menu_enter_sound_path.as_deref() else {
            return false;
        };
        self.audio
            .play_ui_sound_from_store(self.assets.as_ref(), path, 0.9)
    }

    pub fn main_menu_enter_sound_path(&self) -> Option<&str> {
        self.main_menu_enter_sound_path.as_deref()
    }

    /// 播放 UI 交互音效（Button 1.0 / Hover 0.48 / Switch 0.9 / Slider 0.72 / Confirm 0.95 / Cancel 0.88 / Toast 0.78）。
    /// 当未单独配置 `Confirm` / `Cancel` 音效时自动回退至 `Button`，保证旧项目 100% 向后兼容。
    pub fn play_ui_sound(&self, kind: UiSoundKind) -> bool {
        if self.ui.settings.all_muted {
            return false;
        }
        let path = self.ui_sound_paths.get(&kind).or_else(|| match kind {
            UiSoundKind::Confirm | UiSoundKind::Cancel => {
                self.ui_sound_paths.get(&UiSoundKind::Button)
            }
            _ => None,
        });
        let Some(path) = path else {
            return false;
        };
        let scale = match kind {
            UiSoundKind::Button => 1.0,
            UiSoundKind::Hover => 0.48,
            UiSoundKind::Switch => 0.9,
            UiSoundKind::Slider => 0.72,
            UiSoundKind::Confirm => 0.95,
            UiSoundKind::Cancel => 0.88,
            UiSoundKind::Toast => 0.78,
        };
        self.audio
            .play_ui_sound_from_store(self.assets.as_ref(), path, scale)
    }

    pub fn ui_sound_path(&self, kind: UiSoundKind) -> Option<&str> {
        self.ui_sound_paths.get(&kind).map(String::as_str)
    }

    /// 播放脚本画布演出节拍伴音（仅当 `audio.ui_sounds` 中配置了对应键才触发）。
    pub fn play_canvas_sound(&self, key: &str, scale: f32) -> bool {
        if self.ui.settings.all_muted {
            return false;
        }
        let Some(path) = self.canvas_sound_paths.get(key) else {
            return false;
        };
        self.audio
            .play_ui_sound_from_store(self.assets.as_ref(), path, scale)
    }

    pub fn canvas_sound_path(&self, key: &str) -> Option<&str> {
        self.canvas_sound_paths.get(key).map(String::as_str)
    }

    fn play_canvas_sfx_param(
        &self,
        canvas_id: &str,
        param_key: &str,
        fallback_canvas_key: &str,
        scale: f32,
    ) -> bool {
        if self.ui.settings.all_muted {
            return false;
        }
        let full_key = format!("canvas.{canvas_id}.{param_key}");
        if let Some(raw) = self
            .ui
            .custom
            .get(&full_key)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            if let Some(path) = self.catalog.sks_assets.find_audio("sound", raw) {
                return self
                    .audio
                    .play_ui_sound_from_store(self.assets.as_ref(), path, scale);
            }
            if self.assets.exists(raw) {
                return self
                    .audio
                    .play_ui_sound_from_store(self.assets.as_ref(), raw, scale);
            }
        }
        self.play_canvas_sound(fallback_canvas_key, scale)
    }

    /// 在 `tick` 中检测活跃脚本画布进度单调跨越关键节拍点时自动触发对应伴音（零副作用）。
    fn dispatch_script_canvas_audio_cues(&mut self) {
        let Some(cv) = self.scene.active_canvas.as_ref() else {
            self.canvas_cue_canvas_id = None;
            self.canvas_cue_last_progress = -1.0;
            return;
        };
        let cur_id = cv.id.clone();
        let cur_p = if cv.duration > 0.0 {
            (cv.elapsed / cv.duration).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let prev_p = if self.canvas_cue_canvas_id.as_deref() == Some(cur_id.as_str())
            && cur_p + 0.05 >= self.canvas_cue_last_progress
        {
            self.canvas_cue_last_progress
        } else {
            -1.0
        };
        self.canvas_cue_canvas_id = Some(cur_id.clone());
        self.canvas_cue_last_progress = cur_p;

        if self.is_skipping() {
            return;
        }
        let crossed = |mark: f32| prev_p < mark && cur_p >= mark;
        match cur_id.as_str() {
            "builtin.magnetic_end" => {
                if crossed(0.14) {
                    self.play_canvas_sfx_param(
                        "builtin.magnetic_end",
                        "sfx_static",
                        "magnetic_static",
                        0.42,
                    );
                }
                if crossed(0.35) {
                    self.play_canvas_sfx_param(
                        "builtin.magnetic_end",
                        "sfx_drop",
                        "magnetic_drop",
                        0.85,
                    );
                }
            }
            "builtin.ending_credits" => {
                // 解析 `cgs="shincg3:1|shincg4:1|..."`（兼容 `cg1`..`cg16`），在 [0.145, 0.895) 区间内随进度自动溶解切 CG
                let mut cg_specs: Vec<String> = self
                    .ui
                    .custom
                    .get("canvas.builtin.ending_credits.cgs")
                    .map(|raw| {
                        raw.split('|')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if cg_specs.is_empty() {
                    for idx in 1..=16 {
                        if let Some(s) = self
                            .ui
                            .custom
                            .get(&format!("canvas.builtin.ending_credits.cg{idx}"))
                            .map(|v| v.trim())
                            .filter(|v| !v.is_empty())
                        {
                            cg_specs.push(s.to_string());
                        }
                    }
                }
                if !cg_specs.is_empty() {
                    let is_cuts_mode = self
                        .ui
                        .custom
                        .get("canvas.builtin.ending_credits.style")
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case("cuts"))
                        || self
                            .ui
                            .custom
                            .contains_key("canvas.builtin.ending_credits.cut1");
                    let (cg_start, cg_end, first_diss, next_diss) = if is_cuts_mode {
                        (0.135f32, 0.960f32, 1.2f32, 0.85f32)
                    } else {
                        (0.145f32, 0.905f32, 1.6f32, 1.4f32)
                    };
                    let span = (cg_end - cg_start).max(0.05);
                    let step = span / (cg_specs.len() as f32);
                    for (idx, spec) in cg_specs.iter().enumerate() {
                        let mark = cg_start + (idx as f32) * step;
                        if crossed(mark) {
                            let diss_dur = if idx == 0 { first_diss } else { next_diss };
                            self.apply_ending_credits_cg(spec, diss_dur);
                        }
                    }
                }
            }
            "builtin.clock_shift" if !self.canvas_sound_paths.is_empty() => {
                if crossed(0.28) {
                    self.play_canvas_sound("clock_tick", 0.92);
                }
                if crossed(0.52) {
                    self.play_canvas_sound("clock_invert", 0.96);
                }
            }
            "builtin.linux_boot" if !self.canvas_sound_paths.is_empty() => {
                if crossed(0.01) {
                    self.play_canvas_sound("linux_static", 0.80);
                }
                let impact_mark = self
                    .ui
                    .custom
                    .get("canvas.builtin.linux_boot.impact_at")
                    .and_then(|s| s.trim().parse::<f32>().ok())
                    .filter(|v| v.is_finite())
                    .map(|v| (v - 0.02).clamp(0.05, 0.40))
                    .unwrap_or(0.16);
                if crossed(impact_mark) {
                    self.play_canvas_sound("impact_crash", 0.96);
                }
                if crossed(0.26) {
                    self.play_canvas_sound("linux_error", 0.88);
                }
                let custom_lines = (1..=8)
                    .filter(|i| {
                        self.ui
                            .custom
                            .get(&format!("canvas.builtin.linux_boot.line{i}"))
                            .is_some_and(|s| !s.trim().is_empty())
                    })
                    .count();
                let line_count = if custom_lines > 0 { custom_lines } else { 5 };
                let step = 0.56 / (line_count.max(1) as f32);
                for idx in 0..line_count {
                    let line_start = 0.26 + (idx as f32) * step;
                    if crossed(line_start) {
                        self.play_canvas_sound("linux_key", 0.50);
                    }
                }
            }
            _ => {}
        }
    }

    /// 通用片尾画布 `builtin.ending_credits` 的非阻塞 CG 切换辅助：
    /// 解析 `name:expr` / `name pose expr` / `name`，复用原生 `apply_sks_cg` 多层差分合成与平滑 `Dissolve` 过渡，
    /// 并可选应用片尾暗调低饱和色彩矩阵（默认 `cg_brightness = 0.36`, `cg_saturation = 0.72`）。
    fn apply_ending_credits_cg(&mut self, spec: &str, dissolve_duration: f32) {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return;
        }
        let normalized = trimmed.replace(':', " ");
        let (cg_id, pose, expr) = saki_scene::split_sks_cg_spec(&normalized);
        if cg_id.is_empty() {
            return;
        }
        let cg_brightness = self
            .ui
            .custom
            .get("canvas.builtin.ending_credits.cg_brightness")
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.05, 1.5))
            .unwrap_or(0.36);
        let cg_saturation = self
            .ui
            .custom
            .get("canvas.builtin.ending_credits.cg_saturation")
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 1.5))
            .unwrap_or(0.72);
        let mut ctx = self.eval_ctx();
        self.scene.apply_sks_cg(
            cg_id,
            pose.as_deref(),
            expr.as_deref(),
            None,
            None,
            None,
            &self.catalog,
            &mut ctx,
        );
        if let Some(objs) = self.scene.layers.get_mut("master") {
            for obj in objs.iter_mut().filter(|o| o.is_cg) {
                obj.transform.matrixcolor.tint = [cg_brightness, cg_brightness, cg_brightness, 1.0];
                obj.transform.matrixcolor.saturation = cg_saturation;
            }
        }
        self.scene.trigger_transition(TransitionKind::Dissolve {
            duration: dissolve_duration.clamp(0.2, 2.5),
        });
    }

    /// 探测项目主菜单 BGM（优先使用 `ProjectConfig.audio.main_menu_bgm`，否则探测通用 `main_menu.*`）。
    fn init_main_menu_bgm(&mut self) {
        if let Some(cfg_bgm) = self
            .project_config
            .audio
            .main_menu_bgm
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            if self.assets.exists(cfg_bgm) {
                self.main_menu_bgm_path = Some(cfg_bgm.to_string());
                return;
            }
            if let Some(found) = self.catalog.sks_assets.find_audio("music", cfg_bgm) {
                self.main_menu_bgm_path = Some(found.to_string());
                return;
            }
        }
        let candidates = [
            "assets/audio/main_menu.mp3",
            "assets/audio/main_menu.ogg",
            "assets/audio/main_menu.wav",
            "assets/music/main_menu.mp3",
            "assets/music/main_menu.ogg",
            "assets/music/main_menu.wav",
            "audio/main_menu.mp3",
            "audio/main_menu.ogg",
            "music/main_menu.mp3",
            "music/main_menu.ogg",
        ];
        if let Some(&found) = candidates.iter().find(|&&p| self.assets.exists(p)) {
            self.main_menu_bgm_path = Some(found.to_string());
        } else if let Some(found) = self.catalog.sks_assets.find_audio("music", "main_menu") {
            self.main_menu_bgm_path = Some(found.to_string());
        }
    }

    pub fn main_menu_bgm_path(&self) -> Option<&str> {
        self.main_menu_bgm_path.as_deref()
    }

    pub fn is_main_menu_bgm_active(&self) -> bool {
        self.main_menu_bgm_active
    }

    pub fn is_external_loading_blocking(&self) -> bool {
        self.external_loading_blocking
    }

    /// 供外部加载覆层（如 `pixel_ui` 启动/返主菜单/开始游戏加载页）同步音频阻塞状态。
    /// 阻塞期间禁止主菜单 BGM 起播；从阻塞解除瞬间若处于主菜单且无开场 Logo 遮挡，立即同步起播主菜单 BGM 与入场音效。
    pub fn set_external_loading_blocking(&mut self, blocking: bool) {
        if self.external_loading_blocking == blocking {
            return;
        }
        self.external_loading_blocking = blocking;
        self.sync_main_menu_bgm();
        if !blocking
            && !self.ui.in_game
            && self.ui.screen == ActiveScreen::MainMenu
            && !self.ui.is_splash_blocking()
        {
            self.play_main_menu_enter_sound();
        }
    }

    /// 判断当前上下文是否应播放主菜单 BGM（对齐原版 `shouldPlayMainMenuMusic` 与 `studio_splash.rpy`）：
    /// - 开场 Studio Logo 展示/淡出或外部加载页遮盖期间静默等待；进入揭幕或结束后开始播放；
    /// - 主菜单及从主菜单打开的设置/存读档/帮助页连贯播放不打断；
    /// - 从主菜单进入鉴赏档案时，在用户主动播放音乐/影片前继续保持，播放过媒体后在离开鉴赏前不再重启。
    fn should_play_main_menu_bgm(&self) -> bool {
        if self.main_menu_bgm_path.is_none() {
            return false;
        }
        if self.ui.in_game
            || self.ui.video_playing
            || self.ui.is_splash_blocking()
            || self.external_loading_blocking
        {
            return false;
        }
        match self.ui.screen {
            ActiveScreen::MainMenu
            | ActiveScreen::Settings
            | ActiveScreen::Load
            | ActiveScreen::Save
            | ActiveScreen::Help
            | ActiveScreen::Flowchart => true,
            ActiveScreen::Gallery => !self.gallery_media_started,
            _ => false,
        }
    }

    fn sync_main_menu_bgm(&mut self) {
        if self.ui.screen != ActiveScreen::Gallery {
            self.gallery_media_started = false;
        }
        let want = self.should_play_main_menu_bgm();
        if want {
            let Some(path) = self.main_menu_bgm_path.clone() else {
                return;
            };
            if self.main_menu_bgm_active && self.audio.has_active_music() {
                return;
            }
            self.audio.set_music_track_gain(1.0);
            if self
                .audio
                .play_from_store(
                    self.assets.as_ref(),
                    AudioChannel::Music,
                    &path,
                    true,
                    0.35,
                    0.25,
                    1.0,
                )
                .is_ok()
            {
                self.main_menu_bgm_active = true;
                self.current_music_spec = Some(path);
            }
        } else if self.main_menu_bgm_active {
            self.main_menu_bgm_active = false;
            if self.current_music_spec.as_deref() == self.main_menu_bgm_path.as_deref() {
                self.current_music_spec = None;
                if !self.ui.in_game && !self.ui.gallery.music_playing {
                    self.audio.stop(AudioChannel::Music, 0.25);
                }
            }
        }
    }

    /// 探测项目是否具备开场工作室 Logo（优先读取 `ProjectConfig.splash`，否则按通用路径探测）。
    fn init_studio_splash(&mut self) {
        let (_, fade_secs, _) = self.splash_timings();
        if let Some(cfg) = self.project_config.splash.as_ref() {
            if !cfg.enabled {
                return;
            }
            if let Some(logo) = cfg
                .logo
                .as_deref()
                .filter(|s| !s.trim().is_empty() && self.assets.exists(s))
            {
                self.ui.splash = Some(StudioSplashState {
                    logo_path: logo.to_string(),
                    phase: SplashPhase::Showing,
                    elapsed: 0.0,
                    fade_duration: fade_secs,
                    fade_start_alpha: 1.0,
                    logo_alpha: 0.0,
                    bg_alpha: 1.0,
                });
                return;
            }
        }
        let candidates = [
            "assets/images/studio_logo.png",
            "assets/images/studio_logo.jpg",
            "images/studio_logo.png",
            "images/studio_logo.jpg",
        ];
        let allow_probe =
            self.labels.contains_key("splashscreen") || self.project_config.splash.is_some();
        if allow_probe {
            if let Some(&logo) = candidates.iter().find(|&&p| self.assets.exists(p)) {
                self.ui.splash = Some(StudioSplashState {
                    logo_path: logo.to_string(),
                    phase: SplashPhase::Showing,
                    elapsed: 0.0,
                    fade_duration: fade_secs,
                    fade_start_alpha: 1.0,
                    logo_alpha: 0.0,
                    bg_alpha: 1.0,
                });
            }
        }
    }

    /// 立即跳过并清除开场 Logo（供 `--auto-start` / `--screen` / 编辑器直接跳转等场景使用）。
    pub fn dismiss_splash(&mut self) {
        self.ui.splash = None;
        self.sync_main_menu_bgm();
    }

    /// 推进开场工作室 Logo 状态机（按 `ProjectConfig.splash` 或默认 3.0s 展示 + 700ms 淡入淡出 + 500ms 揭幕）。
    fn tick_studio_splash(&mut self, dt: f32) {
        let (show_secs, fade_secs, leave_secs) = self.splash_timings();
        let hold_end_secs = (show_secs - fade_secs).max(0.1);
        let Some(sp) = self.ui.splash.as_mut() else {
            return;
        };
        sp.elapsed += dt;
        match sp.phase {
            SplashPhase::Showing => {
                let in_t = (sp.elapsed / fade_secs).clamp(0.0, 1.0);
                sp.logo_alpha = css_ease(in_t);
                sp.bg_alpha = 1.0;
                if sp.elapsed >= hold_end_secs {
                    sp.phase = SplashPhase::FadingOut;
                    sp.elapsed = 0.0;
                    sp.fade_duration = fade_secs;
                    sp.fade_start_alpha = sp.logo_alpha;
                }
            }
            SplashPhase::FadingOut => {
                let dur = sp.fade_duration.max(0.05);
                let out_t = (sp.elapsed / dur).clamp(0.0, 1.0);
                sp.logo_alpha = (sp.fade_start_alpha * (1.0 - css_ease(out_t))).clamp(0.0, 1.0);
                sp.bg_alpha = 1.0;
                if sp.elapsed >= dur {
                    sp.phase = SplashPhase::Leaving;
                    sp.elapsed = 0.0;
                    sp.logo_alpha = 0.0;
                }
            }
            SplashPhase::Leaving => {
                let leave_t = (sp.elapsed / leave_secs).clamp(0.0, 1.0);
                sp.logo_alpha = 0.0;
                sp.bg_alpha = (1.0 - css_ease(leave_t)).clamp(0.0, 1.0);
                if sp.elapsed >= leave_secs {
                    self.ui.splash = None;
                }
            }
        }
    }

    pub fn update_gallery_film_progress(&mut self, pos: f32, dur: f32, playing: bool) {
        if self.ui.gallery.viewer_kind.as_deref() == Some("film") {
            self.ui.gallery.film_position = pos.max(0.0);
            if dur > 0.1 {
                self.ui.gallery.film_duration = dur;
            }
            self.ui.gallery.film_playing = playing;
        }
    }

    fn emit_cinematic_video_sync(&mut self) {
        if let Some(cv) = self.scene.cinematic_video.clone() {
            if cv.visible || cv.current_alpha > 0.002 {
                if let Some(full) = self.assets.resolve_disk_path(&cv.path) {
                    self.pending_events.push(UiEvent::PlayCinematicVideo {
                        path: full.to_string_lossy().into_owned(),
                        looping: cv.looping,
                        start_secs: cv.start_secs as f64,
                        playback_rate: cv.playback_rate as f64,
                        nonce: cv.nonce,
                    });
                    return;
                }
            }
        }
        self.pending_events.push(UiEvent::StopCinematicVideo);
    }

    fn emit_anime_video_sync(&mut self) {
        if let Some(anim) = self.scene.anime_overlay.clone() {
            if anim.is_video && !anim.finished {
                if let Some(full) = self.assets.resolve_disk_path(&anim.path) {
                    self.pending_events.push(UiEvent::PlayAnimeVideo {
                        path: full.to_string_lossy().into_owned(),
                        looping: anim.looping,
                        keep: anim.keep,
                        nonce: anim.nonce,
                    });
                    return;
                }
            }
        }
        self.pending_events.push(UiEvent::StopAnimeVideo);
    }

    fn compile_scripts(&mut self, files: &[ScriptFile]) {
        // 第 1 遍：init 阶段声明（define / default / image / layeredimage / transform / python config）
        let mut init_defines: Vec<(i32, String, Expr)> = Vec::new();
        for sf in files {
            for node in &sf.statements {
                match &node.stmt {
                    Stmt::Define {
                        priority,
                        target,
                        value,
                    } => {
                        init_defines.push((*priority + sf.init_offset, target.clone(), value.clone()));
                    }
                    Stmt::Default { target, value } => {
                        let mut ctx = self.eval_ctx();
                        if let Ok(v) = eval_expr(value, &mut ctx) {
                            if let Some(pkey) = target.strip_prefix("persistent.") {
                                self.persistent.data.entry(pkey.to_string()).or_insert(v);
                            } else {
                                self.vars.entry(target.clone()).or_insert(v);
                            }
                        }
                    }
                    Stmt::ImageDef { name, value, atl } => {
                        let key = name.join(" ");
                        self.catalog.images.insert(
                            key,
                            ImageEntry {
                                value: value.clone(),
                                atl: atl.clone(),
                                fit_to_viewport: false,
                            },
                        );
                    }
                    Stmt::LayeredImageDef(decl) => {
                        self.catalog
                            .layered_images
                            .insert(decl.name.clone(), decl.clone());
                    }
                    Stmt::TransformDef { name, atl, .. } => {
                        self.catalog.transforms.insert(name.clone(), atl.clone());
                    }
                    Stmt::PythonBlock { recognized, .. } => {
                        let mut ctx = self.eval_ctx();
                        for rec in recognized {
                            match rec {
                                RecognizedConfigStmt::TagTransform { tag, transform } => {
                                    self.catalog
                                        .tag_transforms
                                        .insert(tag.clone(), transform.clone());
                                }
                                RecognizedConfigStmt::MouseParallaxTagDepth { tag, depth } => {
                                    self.catalog
                                        .parallax_tag_depth
                                        .insert(tag.clone(), *depth as f32);
                                }
                                RecognizedConfigStmt::MouseParallaxNameDepth { name, depth } => {
                                    self.catalog
                                        .parallax_name_depth
                                        .insert(name.clone(), *depth as f32);
                                }
                                RecognizedConfigStmt::BuildField { key, value } => {
                                    if key == "name" {
                                        if let Ok(Value::Str(s)) = eval_expr(value, &mut ctx) {
                                            if self.ui.game_title.is_empty() {
                                                self.ui.game_title = s;
                                            }
                                        }
                                    }
                                }
                                RecognizedConfigStmt::ConfigField { .. } => {}
                            }
                        }
                    }
                    Stmt::SksCharacterDecl(decl) => {
                        self.catalog
                            .sks_characters
                            .insert(decl.id.clone(), decl.clone());
                        let localized_name = self.localize_text(&decl.display_name);
                        self.characters.insert(
                            decl.id.clone(),
                            CharacterDef {
                                var_name: decl.id.clone(),
                                display_name: localized_name,
                                color: "#f2d896".into(),
                            },
                        );
                    }
                    Stmt::SksPoseDecl(decl) => {
                        self.catalog
                            .sks_poses
                            .insert(decl.id.clone(), decl.clone());
                    }
                    Stmt::SksAnimationDecl(decl) => {
                        self.catalog
                            .sks_animations
                            .insert(decl.name.clone(), decl.clone());
                    }
                    Stmt::SksConfigEntry { key, value } => {
                        self.sks_configs.insert(key.clone(), value.clone());
                        if key == "script_default_language" {
                            let norm = normalize_language_tag(value)
                                .unwrap_or("zhs")
                                .to_string();
                            self.ui.settings.default_script_language = norm.clone();
                            self.ui.settings.script_language = norm;
                        } else if (key == "game_title" || key == "title")
                            && self.ui.game_title.is_empty()
                        {
                            self.ui.game_title = value.clone();
                        }
                    }
                    _ => {}
                }
            }
        }

        init_defines.sort_by_key(|(prio, _, _)| *prio);
        for (_, target, value) in init_defines {
            if let Expr::Call {
                callee,
                args,
                kwargs,
            } = &value
            {
                if matches!(callee.as_ref(), Expr::Ident(n) if n == "Character") {
                    let mut ctx = self.eval_ctx();
                    let display_name = args
                        .first()
                        .and_then(|a| eval_expr(a, &mut ctx).ok())
                        .and_then(|v| match v {
                            Value::Str(s) => Some(s),
                            Value::None => Some(String::new()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    let color = kwargs
                        .iter()
                        .find(|(k, _)| k == "who_color" || k == "color")
                        .and_then(|(_, e)| eval_expr(e, &mut ctx).ok())
                        .and_then(|v| match v {
                            Value::Str(s) => Some(s),
                            _ => None,
                        })
                        .unwrap_or_else(|| "#f2d896".into());
                    self.characters.insert(
                        target.clone(),
                        CharacterDef {
                            var_name: target,
                            display_name,
                            color,
                        },
                    );
                    continue;
                }
            }
            let mut ctx = self.eval_ctx();
            if let Ok(v) = eval_expr(&value, &mut ctx) {
                if target == "config.mouse_parallax_name_depths" {
                    if let Value::Dict(ref map) = v {
                        for (k, dv) in map {
                            if let Some(d) = dv.as_f64() {
                                self.catalog.parallax_name_depth.insert(k.clone(), d as f32);
                            }
                        }
                    }
                } else if target == "config.mouse_parallax_tag_depths" {
                    if let Value::Dict(ref map) = v {
                        for (k, dv) in map {
                            if let Some(d) = dv.as_f64() {
                                self.catalog.parallax_tag_depth.insert(k.clone(), d as f32);
                            }
                        }
                    }
                } else if target == "config.tag_transform" {
                    if let Value::Dict(ref map) = v {
                        for (k, dv) in map {
                            if let Value::Str(tf) = dv {
                                self.catalog.tag_transforms.insert(k.clone(), tf.clone());
                            }
                        }
                    }
                }
                self.vars.insert(target, v);
            }
        }

        // 第 2 遍：拍平脚本流并构建 label 与内容寻址 NodeId 索引
        for sf in files {
            self.emit_nodes(&sf.path, &sf.statements);
        }
        self.pc_labels.sort_by_key(|(pc, _)| *pc);
        let has_sks_content = files.iter().any(|sf| {
            sf.path.to_ascii_lowercase().ends_with(".sks")
                || sf.statements.iter().any(|n| {
                    matches!(
                        n.stmt,
                        Stmt::SksCharacterDecl(_)
                            | Stmt::SksPoseDecl(_)
                            | Stmt::SksAnimationDecl(_)
                            | Stmt::SksConfigEntry { .. }
                            | Stmt::SksScene { .. }
                            | Stmt::SksShow { .. }
                            | Stmt::SksSay(_)
                    )
                })
        });
        self.ui.is_sks_project = has_sks_content || !self.catalog.sks_characters.is_empty();
        self.initial_vars = self.vars.clone();
        self.rebuild_label_flow_graph();
        self.rebuild_flowchart_graph();
    }

    fn rebuild_label_flow_graph(&mut self) {
        let static_ops_len = self.ops.len();
        if static_ops_len == 0 {
            self.label_flow_graph = LabelFlowGraph::default();
            return;
        }

        let mut block_starts: Vec<usize> = self
            .pc_labels
            .iter()
            .filter_map(|(pc, _)| (*pc < static_ops_len).then_some(*pc))
            .collect();
        block_starts.sort_unstable();
        block_starts.dedup();
        if block_starts.first().copied() != Some(0) {
            block_starts.insert(0, 0);
        }

        let block_start_for = |pc: usize| -> usize {
            let idx = block_starts.partition_point(|&b| b <= pc);
            if idx == 0 { 0 } else { block_starts[idx - 1] }
        };

        let entry_label_start = self
            .project_meta
            .start_label
            .as_deref()
            .and_then(|l| self.labels.get(l).copied())
            .or_else(|| self.labels.get("start").copied())
            .or_else(|| self.pc_labels.first().map(|(pc, _)| *pc))
            .filter(|&pc| pc < static_ops_len)
            .map(&block_start_for)
            .unwrap_or(0);

        let block_file = |start: usize, end: usize, from_front: bool| -> Option<&str> {
            if from_front {
                for pc in start..end {
                    if let Some(FlatOp::Node { file, .. }) = self.ops.get(pc) {
                        if file != "<menu>" {
                            return Some(file.as_str());
                        }
                    }
                }
            } else {
                for pc in (start..end).rev() {
                    if let Some(FlatOp::Node { file, .. }) = self.ops.get(pc) {
                        if file != "<menu>" {
                            return Some(file.as_str());
                        }
                    }
                }
            }
            None
        };

        let mut incoming: HashMap<usize, Vec<LabelIncomingEdge>> = HashMap::new();
        let mut forward_adj: HashMap<usize, Vec<usize>> = HashMap::new();

        for op_pc in 0..static_ops_len {
            let Some(FlatOp::Node { file, stmt, .. }) = self.ops.get(op_pc) else {
                continue;
            };
            if file == "<menu>" {
                continue;
            }
            let pred_block = block_start_for(op_pc);
            match stmt {
                Stmt::Jump {
                    target,
                    expression: false,
                }
                | Stmt::Call {
                    target,
                    expression: false,
                } => {
                    if let Some(&target_pc) = self.labels.get(target) {
                        if target_pc < static_ops_len {
                            let target_block = block_start_for(target_pc);
                            if pred_block != target_block {
                                incoming
                                    .entry(target_block)
                                    .or_default()
                                    .push(LabelIncomingEdge {
                                        pred_label_start: pred_block,
                                        pred_end_pc: op_pc,
                                        inline_prefix: Vec::new(),
                                        kind_priority: 0,
                                        flow_rank: 0,
                                    });
                                forward_adj.entry(pred_block).or_default().push(target_block);
                            }
                        }
                    }
                }
                Stmt::Menu { items, .. } => {
                    for item in items {
                        let mut targets = Vec::new();
                        let mut prefix = Vec::new();
                        collect_menu_branch_targets(&item.body, &mut prefix, &mut targets);
                        for (target, inline_prefix) in targets {
                            if let Some(&target_pc) = self.labels.get(&target) {
                                if target_pc < static_ops_len {
                                    let target_block = block_start_for(target_pc);
                                    if pred_block != target_block {
                                        incoming.entry(target_block).or_default().push(
                                            LabelIncomingEdge {
                                                pred_label_start: pred_block,
                                                pred_end_pc: op_pc,
                                                inline_prefix,
                                                kind_priority: 0,
                                                flow_rank: 0,
                                            },
                                        );
                                        forward_adj
                                            .entry(pred_block)
                                            .or_default()
                                            .push(target_block);
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        for i in 0..block_starts.len().saturating_sub(1) {
            let prev_start = block_starts[i];
            let next_start = block_starts[i + 1];
            let next_end = block_starts.get(i + 2).copied().unwrap_or(static_ops_len);
            if block_can_fall_through(&self.ops[..static_ops_len], prev_start, next_start) {
                let prev_file = block_file(prev_start, next_start, false);
                let next_file = block_file(next_start, next_end, true);
                let same_file = prev_file.is_some() && prev_file == next_file;
                if same_file {
                    incoming
                        .entry(next_start)
                        .or_default()
                        .push(LabelIncomingEdge {
                            pred_label_start: prev_start,
                            pred_end_pc: next_start,
                            inline_prefix: Vec::new(),
                            kind_priority: 0,
                            flow_rank: 0,
                        });
                    forward_adj.entry(prev_start).or_default().push(next_start);
                } else if next_start != entry_label_start {
                    incoming
                        .entry(next_start)
                        .or_default()
                        .push(LabelIncomingEdge {
                            pred_label_start: prev_start,
                            pred_end_pc: next_start,
                            inline_prefix: Vec::new(),
                            kind_priority: 1,
                            flow_rank: 0,
                        });
                }
            }
        }

        // 从入口 label 做前向 BFS，区分主线前向边与回跳环边/孤立草稿边
        let mut label_dist_from_start: HashMap<usize, usize> = HashMap::new();
        let mut queue: VecDeque<usize> = VecDeque::new();
        label_dist_from_start.insert(entry_label_start, 0);
        queue.push_back(entry_label_start);
        while let Some(u) = queue.pop_front() {
            let d = label_dist_from_start[&u];
            if let Some(nexts) = forward_adj.get(&u) {
                for &v in nexts {
                    if !label_dist_from_start.contains_key(&v) {
                        label_dist_from_start.insert(v, d + 1);
                        queue.push_back(v);
                    }
                }
            }
        }

        let calc_flow_rank = |pred_dist: usize, target_dist: usize| -> u8 {
            if pred_dist < target_dist {
                0
            } else if pred_dist == usize::MAX && target_dist == usize::MAX {
                1
            } else if pred_dist < usize::MAX {
                2
            } else {
                3
            }
        };

        for (&target_block, edges) in &mut incoming {
            let target_dist = label_dist_from_start
                .get(&target_block)
                .copied()
                .unwrap_or(usize::MAX);
            for e in edges.iter_mut() {
                let pred_dist = label_dist_from_start
                    .get(&e.pred_label_start)
                    .copied()
                    .unwrap_or(usize::MAX);
                e.flow_rank = calc_flow_rank(pred_dist, target_dist);
            }
            edges.sort_by_key(|e| {
                let pred_dist = label_dist_from_start
                    .get(&e.pred_label_start)
                    .copied()
                    .unwrap_or(usize::MAX);
                (e.kind_priority, e.flow_rank, pred_dist, e.pred_end_pc)
            });
        }

        self.label_flow_graph = LabelFlowGraph {
            static_ops_len,
            incoming,
        };
    }

    fn rebuild_flowchart_graph(&mut self) {
        if let Some(fc_cfg) = self
            .project_config
            .flowchart
            .as_ref()
            .filter(|fc| !fc.is_empty())
        {
            self.flowchart_graph = flowchart::build_declarative_flowchart(fc_cfg, &self.labels);
        } else {
            self.flowchart_graph = flowchart::analyze_flowchart(
                &self.ops,
                &self.labels,
                &self.label_locations,
                &self.pc_labels,
                self.project_meta.start_label.as_deref(),
                &self.ui.settings.script_language,
                &self.ui.settings.default_script_language,
            );
        }
    }

    fn emit_nodes(&mut self, file: &str, nodes: &[Node]) {
        for node in nodes {
            match &node.stmt {
                Stmt::Define { .. }
                | Stmt::Default { .. }
                | Stmt::ImageDef { .. }
                | Stmt::LayeredImageDef(_)
                | Stmt::TransformDef { .. }
                | Stmt::ScreenDecl(_)
                | Stmt::StyleDecl { .. }
                | Stmt::PythonBlock { .. }
                | Stmt::SksCharacterDecl(_)
                | Stmt::SksPoseDecl(_)
                | Stmt::SksAnimationDecl(_)
                | Stmt::SksConfigEntry { .. }
                | Stmt::Pass => {}
                Stmt::Label { name, body } => {
                    let pc = self.ops.len();
                    self.labels.insert(name.clone(), pc);
                    self.label_locations
                        .insert(name.clone(), (file.to_string(), node.span.line, pc));
                    self.pc_labels.push((pc, name.clone()));
                    self.node_id_to_pc.insert(node.id.clone(), pc);
                    self.file_line_to_pc
                        .insert((file.to_string(), node.span.line), pc);
                    self.emit_nodes(file, body);
                }
                Stmt::If { branches } => {
                    let mut end_jumps = Vec::new();
                    for (cond_opt, body) in branches {
                        let jump_false_idx = if let Some(cond) = cond_opt {
                            let idx = self.ops.len();
                            self.ops.push(FlatOp::JumpIfFalse {
                                condition: cond.clone(),
                                target: 0,
                            });
                            Some(idx)
                        } else {
                            None
                        };
                        self.emit_nodes(file, body);
                        let end_idx = self.ops.len();
                        self.ops.push(FlatOp::JumpUncond { target: 0 });
                        end_jumps.push(end_idx);
                        if let Some(jf) = jump_false_idx {
                            let next_pc = self.ops.len();
                            if let FlatOp::JumpIfFalse { target, .. } = &mut self.ops[jf] {
                                *target = next_pc;
                            }
                        }
                    }
                    let end_pc = self.ops.len();
                    for ej in end_jumps {
                        if let FlatOp::JumpUncond { target } = &mut self.ops[ej] {
                            *target = end_pc;
                        }
                    }
                }
                Stmt::While { condition, body } => {
                    let loop_start = self.ops.len();
                    let jf_idx = self.ops.len();
                    self.ops.push(FlatOp::JumpIfFalse {
                        condition: condition.clone(),
                        target: 0,
                    });
                    self.emit_nodes(file, body);
                    self.ops.push(FlatOp::JumpUncond { target: loop_start });
                    let after = self.ops.len();
                    if let FlatOp::JumpIfFalse { target, .. } = &mut self.ops[jf_idx] {
                        *target = after;
                    }
                }
                other => {
                    let pc = self.ops.len();
                    self.node_id_to_pc.insert(node.id.clone(), pc);
                    self.file_line_to_pc
                        .insert((file.to_string(), node.span.line), pc);
                    self.ops.push(FlatOp::Node {
                        node_id: node.id.clone(),
                        file: file.to_string(),
                        line: node.span.line,
                        stmt: other.clone(),
                    });
                }
            }
        }
    }

    fn eval_ctx(&self) -> MapEvalContext {
        let mut ctx = MapEvalContext::default();
        ctx.vars = self.vars.clone();
        ctx.persistent = self.persistent.data.clone();
        ctx
    }

    fn localize_text(&self, raw: &str) -> String {
        resolve_localized_text(
            raw,
            &self.ui.settings.script_language,
            &self.ui.settings.default_script_language,
        )
    }

    fn resolve_speaker(&self, who: Option<&str>) -> (String, String) {
        let Some(w) = who else {
            return (String::new(), "#f2d896".into());
        };
        if let Some(sks_c) = self.catalog.sks_characters.get(w) {
            return (self.localize_text(&sks_c.display_name), "#f2d896".into());
        }
        if let Some(c) = self.characters.get(w) {
            return (self.localize_text(&c.display_name), c.color.clone());
        }
        (self.localize_text(w), "#f2d896".into())
    }

    fn resolve_audio_spec(&self, channel: &str, raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('<')
            || self.assets.exists(trimmed)
            || self.assets.exists(&format!("assets/{trimmed}"))
        {
            return trimmed.to_string();
        }
        if let Some(found) = self.catalog.sks_assets.find_audio(channel, trimmed) {
            return found.to_string();
        }
        trimmed.to_string()
    }

    /// 将已解析语言的 SKS 富文本拆分为：
    /// `(纯文本, 保留 [size=] 的展示富文本, [w=] 暂停表, [pass] 瞬显字符区间)`。
    fn prepare_sks_rich_dialogue(
        localized: &str,
    ) -> (String, String, Vec<(usize, f32)>, Vec<(usize, usize)>) {
        let segments = parse_rich_text_segments(localized);
        let mut plain = String::with_capacity(localized.len());
        let mut rich = String::with_capacity(localized.len());
        let mut waits: Vec<(usize, f32)> = Vec::new();
        let mut instant_ranges: Vec<(usize, usize)> = Vec::new();
        let mut char_pos = 0usize;

        for seg in segments {
            if let Some(w) = seg.wait_seconds {
                if w > 0.001 {
                    waits.push((char_pos, w));
                }
            }
            if seg.text.is_empty() {
                continue;
            }
            let seg_clean = strip_renpy_text_tags(&seg.text);
            let seg_len = seg_clean.chars().count();
            if seg_len == 0 {
                continue;
            }
            let start = char_pos;
            char_pos += seg_len;
            if seg.instant {
                instant_ranges.push((start, char_pos));
            }
            plain.push_str(&seg_clean);
            if let Some(mult) = seg.size_multiplier {
                if (mult - 1.0).abs() > 0.005 {
                    rich.push_str(&format!("[size={mult:.3}]{seg_clean}[/size]"));
                    continue;
                }
            }
            rich.push_str(&seg_clean);
        }
        (plain, rich, waits, instant_ranges)
    }

    fn collect_bool_vars(vars: &BTreeMap<String, Value>) -> BTreeMap<String, bool> {
        vars.iter()
            .filter_map(|(k, v)| match v {
                Value::Bool(b) => Some((k.clone(), *b)),
                _ => None,
            })
            .collect()
    }

    fn current_exec_label(&self) -> Option<String> {
        if self.ops.is_empty() {
            return None;
        }
        let idx = self
            .pc
            .saturating_sub(1)
            .min(self.ops.len().saturating_sub(1));
        self.label_for_pc(idx).or_else(|| self.label_for_pc(self.pc))
    }

    fn sync_dialogue_style_context_with_label(&mut self, current_label: Option<String>) {
        self.ui.script_bool_vars = Self::collect_bool_vars(&self.vars);
        self.ui.current_label = current_label;
        self.ui.dialogue.use_default_arrow = compute_use_default_arrow_with_context(
            &self.ui.dialogue.speaker_id,
            &self.ui.dialogue.speaker,
            &self.ui.speaker_styles,
            &self.ui.script_bool_vars,
            self.ui.current_label.as_deref(),
        );
    }

    fn sync_dialogue_style_context(&mut self) {
        let current_label = self.current_exec_label();
        self.sync_dialogue_style_context_with_label(current_label);
    }

    fn refresh_active_sks_say_language(&mut self) {
        let Some(s) = self.active_sks_say.clone() else {
            return;
        };
        let (speaker_name, speaker_color) = self.resolve_speaker(s.character.as_deref());
        let localized = self.localize_text(&s.dialogue);
        let (clean_text, rich_text, _, _) = Self::prepare_sks_rich_dialogue(&localized);
        self.ui.dialogue.speaker = speaker_name.clone();
        self.ui.dialogue.speaker_id = s.character.clone().unwrap_or_default();
        self.sync_dialogue_style_context();
        self.ui.dialogue.speaker_color = speaker_color;
        self.ui.dialogue.full_text = clean_text.clone();
        self.ui.dialogue.rich_text = rich_text.clone();
        let total = clean_text.chars().count();
        if self.ui.dialogue.typewriter_done {
            self.ui.dialogue.visible_chars = total;
            self.ui.dialogue.text = clean_text.clone();
        } else {
            self.ui.dialogue.visible_chars = self.ui.dialogue.visible_chars.min(total);
            self.ui.dialogue.text = clean_text
                .chars()
                .take(self.ui.dialogue.visible_chars)
                .collect();
        }
        if let Some(last) = self.ui.dialogue.nvl_entries.last_mut() {
            last.who = speaker_name;
            last.speaker_id = s.character.clone().unwrap_or_default();
            last.text = clean_text;
            last.rich_text = rich_text;
            last.visible_chars = self.ui.dialogue.visible_chars;
        }
    }

    fn clear_sks_line_timers(&mut self) {
        self.typewriter_wait_timer = 0.0;
        self.typewriter_waits.clear();
        self.typewriter_instant_ranges.clear();
        self.timed_expression_timer = None;
        self.active_sks_say = None;
    }

    fn flush_timed_expression_if_pending(&mut self) {
        if let Some((ch, pose, end_expr, _)) = self.timed_expression_timer.take() {
            let mut ctx = self.eval_ctx();
            self.scene.apply_sks_show(
                &ch,
                pose.as_deref(),
                Some(&end_expr),
                None,
                None,
                None,
                &self.catalog,
                &mut ctx,
            );
            self.record_seen_sks_character(&ch, pose.as_deref(), Some(&end_expr));
            self.scene.clear_pending_transition_snapshot();
        }
    }

    pub fn take_events(&mut self) -> Vec<UiEvent> {
        std::mem::take(&mut self.pending_events)
    }

    fn is_skipping(&self) -> bool {
        self.toggle_skip_mode || self.hold_skip_mode
    }

    /// 处于手动/切换快进或「下一个选项」快穿中时为 `true`（跳过转场、停顿、震动并立即展开整句文本）。
    pub(crate) fn is_fast_traversing(&self) -> bool {
        self.is_skipping() || self.seeking_next_choice
    }

    fn sync_skip_mode(&mut self) {
        self.ui.dialogue.skip_mode = self.is_skipping();
    }

    fn can_start_auto_mode(&self) -> bool {
        self.ui.in_game
            && self.ui.screen == ActiveScreen::Dialogue
            && !self.ui.video_playing
            && self.ui.choices.is_empty()
            && !self.is_extended_popup_active()
    }

    pub(crate) fn stop_auto_mode(&mut self) {
        self.ui.dialogue.auto_mode = false;
        self.ui.settings.auto_forward_enabled = false;
        self.auto_timer = 0.0;
    }

    fn effective_auto_forward_delay(&self) -> f32 {
        let raw = self.ui.settings.auto_forward_time;
        if raw.is_finite() && raw > 0.0 {
            raw.clamp(0.5, 30.0)
        } else {
            1.5
        }
    }

    fn localized_quick_toast(&self, kind: &str) -> &'static str {
        let lang = self.ui.settings.script_language.trim().to_ascii_lowercase();
        let is_zhc = matches!(lang.as_str(), "zhc" | "zh-hant" | "zh_tw" | "zh-tw" | "tw");
        let is_en = matches!(lang.as_str(), "en" | "en-us" | "en_us" | "en-gb");
        let is_jp = matches!(lang.as_str(), "jp" | "ja" | "ja-jp" | "ja_jp");
        let is_ko = matches!(lang.as_str(), "ko" | "kr" | "ko-kr" | "ko_kr");
        match kind {
            "quick_save_ok" => {
                if is_zhc {
                    "快速存檔成功"
                } else if is_en {
                    "Quick save completed"
                } else if is_jp {
                    "クイックセーブしました"
                } else if is_ko {
                    "빠른 저장 완료"
                } else {
                    "快速存档成功"
                }
            }
            "quick_save_fail" => {
                if is_zhc {
                    "快速存檔失敗"
                } else if is_en {
                    "Quick save failed"
                } else if is_jp {
                    "クイックセーブに失敗しました"
                } else if is_ko {
                    "빠른 저장 실패"
                } else {
                    "快速存档失败"
                }
            }
            "quick_load_ok" => {
                if is_zhc {
                    "快速讀檔成功"
                } else if is_en {
                    "Quick load completed"
                } else if is_jp {
                    "クイックロードしました"
                } else if is_ko {
                    "빠른 불러오기 완료"
                } else {
                    "快速读档成功"
                }
            }
            "quick_load_empty" => {
                if is_zhc {
                    "沒有快速存檔"
                } else if is_en {
                    "No quick save found"
                } else if is_jp {
                    "クイックセーブがありません"
                } else if is_ko {
                    "빠른 저장이 없습니다"
                } else {
                    "没有快速存档"
                }
            }
            "auto_on" => {
                if is_zhc {
                    "自動播放：已開啟"
                } else if is_en {
                    "Auto Play: ON"
                } else if is_jp {
                    "オート再生：オン"
                } else if is_ko {
                    "자동 재생: 켜짐"
                } else {
                    "自动播放：已开启"
                }
            }
            "auto_off" => {
                if is_zhc {
                    "自動播放：已關閉"
                } else if is_en {
                    "Auto Play: OFF"
                } else if is_jp {
                    "オート再生：オフ"
                } else if is_ko {
                    "자동 재생: 꺼짐"
                } else {
                    "自动播放：已关闭"
                }
            }
            "skip_on" => {
                if is_zhc {
                    "快進模式：已開啟"
                } else if is_en {
                    "Skip Mode: ON"
                } else if is_jp {
                    "スキップ：オン"
                } else if is_ko {
                    "스킵 모드: 켜짐"
                } else {
                    "快进模式：已开启"
                }
            }
            "skip_off" => {
                if is_zhc {
                    "快進模式：已關閉"
                } else if is_en {
                    "Skip Mode: OFF"
                } else if is_jp {
                    "スキップ：オフ"
                } else if is_ko {
                    "스킵 모드: 꺼짐"
                } else {
                    "快进模式：已关闭"
                }
            }
            "hide_ui_on" => {
                if is_zhc {
                    "已隱藏介面"
                } else if is_en {
                    "UI Hidden"
                } else if is_jp {
                    "UI を非表示にしました"
                } else if is_ko {
                    "UI 숨김"
                } else {
                    "已隐藏界面"
                }
            }
            "hide_ui_off" => {
                if is_zhc {
                    "已恢復介面"
                } else if is_en {
                    "UI Restored"
                } else if is_jp {
                    "UI を表示しました"
                } else if is_ko {
                    "UI 복원"
                } else {
                    "已恢复界面"
                }
            }
            _ => {
                if is_zhc {
                    "快速讀檔失敗"
                } else if is_en {
                    "Quick load failed"
                } else if is_jp {
                    "クイックロードに失敗しました"
                } else if is_ko {
                    "빠른 불러오기 실패"
                } else {
                    "快速读档失败"
                }
            }
        }
    }

    pub fn current_pc(&self) -> usize {
        self.pc
    }

    /// 向前扫描接下来若干条指令中将会用到的背景 / 立绘 / CG 图片路径，供渲染器在后台线程提前解码预热。
    pub fn upcoming_scene_asset_paths(&self, max_ops: usize) -> Vec<String> {
        let start_pc = if self.ui.in_game {
            self.pc
        } else {
            self.project_meta
                .start_label
                .as_ref()
                .and_then(|l| self.labels.get(l).copied())
                .or_else(|| self.labels.get("start").copied())
                .unwrap_or(0)
        };
        let mut ctx = self.eval_ctx();
        let mut cur = start_pc;
        let mut visited = 0usize;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        while visited < max_ops && cur < self.ops.len() && out.len() < 8 {
            visited += 1;
            match &self.ops[cur] {
                FlatOp::JumpUncond { target } => {
                    cur = *target;
                    continue;
                }
                FlatOp::JumpIfFalse { .. } => {
                    cur += 1;
                    continue;
                }
                FlatOp::Node { stmt, .. } => {
                    match stmt {
                        Stmt::Jump { target, .. } => {
                            if let Some(&tpc) = self.labels.get(target) {
                                cur = tpc;
                                continue;
                            }
                        }
                        Stmt::Scene {
                            imspec: Some(spec), ..
                        }
                        | Stmt::Show { imspec: spec, .. } => {
                            if let Some((tag, attrs)) = spec.name.split_first() {
                                let (layers, _) =
                                    self.catalog.resolve_displayable(tag, attrs, &mut ctx);
                                for layer in layers {
                                    if let LayerSource::Image(path) = layer.source {
                                        if seen.insert(path.clone()) {
                                            out.push(path);
                                        }
                                    }
                                }
                            }
                        }
                        Stmt::SksScene {
                            background, layers, ..
                        } => {
                            let specs: Vec<&str> = if layers.is_empty() {
                                vec![background.as_str()]
                            } else {
                                layers.iter().map(String::as_str).collect()
                            };
                            for sp in specs {
                                let name = sp.split(':').next().unwrap_or(sp).trim();
                                if let Some(p) = self.catalog.sks_assets.find_background(name) {
                                    let ps = p.to_string();
                                    if seen.insert(ps.clone()) {
                                        out.push(ps);
                                    }
                                }
                            }
                        }
                        Stmt::SksShow {
                            character,
                            pose,
                            expression,
                            ..
                        } => {
                            let res = self
                                .catalog
                                .sks_characters
                                .get(character)
                                .map(|c| c.resource_id.as_str())
                                .unwrap_or(character.as_str());
                            for layer in self.catalog.sks_assets.resolve_character_layers(
                                res,
                                pose.as_deref(),
                                expression.as_deref(),
                            ) {
                                if let LayerSource::Image(p) = layer.source {
                                    if seen.insert(p.clone()) {
                                        out.push(p);
                                    }
                                }
                            }
                        }
                        Stmt::SksCg {
                            character,
                            pose,
                            expression,
                            ..
                        } => {
                            let res = self
                                .catalog
                                .sks_characters
                                .get(character)
                                .map(|c| c.resource_id.as_str())
                                .unwrap_or(character.as_str());
                            for layer in self.catalog.sks_assets.resolve_cg_layers(
                                res,
                                pose.as_deref(),
                                expression.as_deref(),
                            ) {
                                if let LayerSource::Image(p) = layer.source {
                                    if seen.insert(p.clone()) {
                                        out.push(p);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    cur += 1;
                }
            }
        }
        out
    }

    pub fn start_new_game(&mut self) {
        let start_label = self
            .project_meta
            .start_label
            .clone()
            .filter(|l| self.labels.contains_key(l))
            .or_else(|| {
                if self.labels.contains_key("start") {
                    Some("start".into())
                } else {
                    self.labels.keys().next().cloned()
                }
            });
        self.start_from_label(start_label);
    }

    fn start_from_label(&mut self, start_label: Option<String>) {
        self.reset_scene_with_aliases(SceneState::default());
        self.scene.mouse_parallax_enabled = self.ui.settings.mouse_parallax;
        self.call_stack.clear();
        self.vars = self.initial_vars.clone();
        self.current_say_snapshot = None;
        self.rollback_stack.clear();
        self.history_snapshots.clear();
        self.history_timestamps.clear();
        self.ui.history.clear();
        self.ui.choices.clear();
        self.ui.dialogue = DialogueState::default();
        self.sync_dialogue_style_context_with_label(None);
        self.ui.in_game = true;
        self.ui.splash = None;
        self.main_menu_bgm_active = false;
        self.gallery_media_started = false;
        self.ui.screen = ActiveScreen::Dialogue;
        self.ui.return_screen = ActiveScreen::Dialogue;
        self.release_save_thumbnails();
        self.ui.confirm = None;
        self.ui.video_playing = false;
        self.ui.video_skip_hint = None;
        self.gallery_film_active = false;
        self.video_skip_arm_timer = 0.0;
        self.dialogue_shake_armed = false;
        self.waiting_click = false;
        self.waiting_transition = false;
        self.waiting_canvas = false;
        self.waiting_overlay_close = false;
        self.reset_extended_in_game_state();
        self.sync_script_canvas_view();
        self.pending_scene_transition = false;
        self.pending_hide_transition = false;
        self.pending_post_transition_pause = None;
        self.clear_sks_line_timers();
        self.after_rollback = false;
        self.toggle_skip_mode = false;
        self.hold_skip_mode = false;
        self.stop_auto_mode();
        self.sync_skip_mode();
        self.pause_timer = None;
        self.pending_post_transition_pause = None;
        self.clear_sks_line_timers();
        self.pending_voice = None;
        self.voice_sustain = false;
        self.current_music_spec = None;
        self.active_looping_sounds.clear();
        self.audio.set_music_track_gain(1.0);
        self.audio.set_video_gain_scale(1.0);
        self.audio.stop(AudioChannel::Music, 0.3);
        self.audio.stop(AudioChannel::Voice, 0.0);
        self.audio.stop(AudioChannel::Sound, 0.2);
        self.pending_events.push(UiEvent::StopVideo);
        self.pending_events.push(UiEvent::StopCinematicVideo);
        self.pending_events.push(UiEvent::StopAnimeVideo);

        if let Some(lbl) = start_label {
            if let Some(title) = Self::chapter_title_for_label(&lbl) {
                self.ui.chapter_title = title;
            }
            let target_file = self
                .labels
                .get(&lbl)
                .and_then(|&pc| match self.ops.get(pc) {
                    Some(FlatOp::Node { file, .. }) => Some(file.clone()),
                    _ => None,
                });
            self.mark_chapter_continuation_started_for_target(
                Some(&lbl),
                target_file.as_deref(),
            );
            self.unlock_flowchart_for_label(&lbl);
            self.append_file_log("GAME", &format!("start_from_label -> {lbl}"));
            if let Some(&target_pc) = self.labels.get(&lbl) {
                self.pc = target_pc;
                self.sync_dialogue_style_context_with_label(Some(lbl.clone()));
                if let Some(chapter_node_id) = self
                    .flowchart_graph
                    .find_node_by_target_label(&lbl)
                    .filter(|n| n.kind == FlowchartNodeKind::Chapter)
                    .map(|n| n.id.clone())
                    .or_else(|| {
                        self.flowchart_graph
                            .find_node(&lbl)
                            .filter(|n| n.kind == FlowchartNodeKind::Chapter)
                            .map(|n| n.id.clone())
                    })
                {
                    self.unlock_and_autosave_flowchart_node(&chapter_node_id, target_pc, true);
                }
                self.step_until_wait();
            }
        }
    }

    fn sks_character_display_name_for_resource(&self, resource_id: &str) -> Option<String> {
        let lower = resource_id.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        // 优先匹配 key 与 resource_id 相同的声明
        if let Some(decl) = self.catalog.sks_characters.get(&lower) {
            if decl.resource_id.trim().eq_ignore_ascii_case(&lower)
                && !decl.display_name.trim().is_empty()
            {
                return Some(decl.display_name.clone());
            }
        }
        // 否则按 key 字典序稳定选取首个同 resource_id 的声明
        let mut candidates: Vec<(&String, &saki_script::SksCharacterDecl)> = self
            .catalog
            .sks_characters
            .iter()
            .filter(|(_, d)| {
                d.resource_id.trim().eq_ignore_ascii_case(&lower)
                    && !d.display_name.trim().is_empty()
            })
            .collect();
        candidates.sort_by(|(ka, _), (kb, _)| ka.cmp(kb));
        candidates.first().map(|(_, d)| d.display_name.clone())
    }

    /// 基于 `full_gallery_catalog`、`project_config.gallery` 与 `persistent.seen_*` 重建当前可见鉴赏目录，
    /// 并收敛所有下标防止空列表/列表缩容越界。
    pub fn refresh_gallery_catalog(&mut self) {
        let mut catalog = self.full_gallery_catalog.clone();
        let lang = self.ui.settings.script_language.clone();
        let def_lang = self.ui.settings.default_script_language.clone();
        catalog.apply_character_filters_and_titles(
            &self.project_config,
            |raw| resolve_localized_text(raw, &lang, &def_lang),
            |res_id| self.sks_character_display_name_for_resource(res_id),
        );
        if self.project_config.gallery.only_seen && !self.dev_unlock_gallery {
            catalog = catalog.filter_by_seen(&self.persistent);
        }
        self.ui.gallery.catalog = catalog;
        self.ui.gallery.clamp_indices();
        self.sync_gallery_custom_fields();
    }

    fn extract_asset_stem_lower(raw: &str) -> String {
        let norm = raw.trim().replace('\\', "/");
        let fname = norm.rsplit('/').next().unwrap_or(&norm);
        let stem = match fname.rfind('.') {
            Some(dot) => &fname[..dot],
            None => fname,
        };
        stem.trim().to_ascii_lowercase()
    }

    fn record_seen_cg_path_into(persistent: &mut PersistentStore, path: &str) -> bool {
        let stem = Self::extract_asset_stem_lower(path);
        if stem.is_empty() {
            return false;
        }
        let mut changed = false;
        if let Some((prefix, var_tok)) = stem.split_once('-') {
            if !prefix.is_empty() && !var_tok.is_empty() {
                changed |= persistent.seen_cg.insert(prefix.to_string());
                if var_tok != "pose1" && var_tok != "base" {
                    changed |= persistent
                        .seen_cg_variants
                        .entry(prefix.to_string())
                        .or_default()
                        .insert(var_tok.to_string());
                }
                return changed;
            }
        }
        changed |= persistent.seen_cg.insert(stem);
        changed
    }

    fn record_seen_sks_cg_into(
        persistent: &mut PersistentStore,
        catalog: &DisplayableCatalog,
        character: &str,
        pose: Option<&str>,
        expression: Option<&str>,
        resolved_layers: Option<&[ResolvedLayer]>,
    ) -> bool {
        let (_, resource_id, _, _, _) =
            resolve_sks_char_target(character, &catalog.sks_characters);
        let cg_id = resource_id.trim().to_ascii_lowercase();
        let mut changed = false;

        if !cg_id.is_empty() && cg_id != "narrator" {
            if let Some((prefix, var_tok)) = cg_id.split_once('-') {
                if !prefix.is_empty() && !var_tok.is_empty() {
                    changed |= persistent.seen_cg.insert(prefix.to_string());
                    if var_tok != "pose1" && var_tok != "base" {
                        changed |= persistent
                            .seen_cg_variants
                            .entry(prefix.to_string())
                            .or_default()
                            .insert(var_tok.to_string());
                    }
                } else {
                    changed |= persistent.seen_cg.insert(cg_id.clone());
                }
            } else {
                changed |= persistent.seen_cg.insert(cg_id.clone());
            }

            let group_key = cg_id
                .split_once('-')
                .filter(|(p, v)| !p.is_empty() && !v.is_empty())
                .map(|(p, _)| p.to_string())
                .unwrap_or_else(|| cg_id.clone());

            if let Some(p) = pose.map(str::trim).filter(|s| !s.is_empty()) {
                let pl = p.to_ascii_lowercase();
                if pl != "pose1" && pl != "base" {
                    changed |= persistent
                        .seen_cg_variants
                        .entry(group_key.clone())
                        .or_default()
                        .insert(pl);
                }
            }
            if let Some(expr_str) = expression.map(str::trim).filter(|s| !s.is_empty()) {
                let parsed = CharacterExpressionLayers::parse(expr_str);
                for l in &parsed.layers {
                    let el = l.name.trim().to_ascii_lowercase();
                    if !el.is_empty() && el != "pose1" && el != "base" {
                        changed |= persistent
                            .seen_cg_variants
                            .entry(group_key.clone())
                            .or_default()
                            .insert(el);
                    }
                }
            }
        }

        let owned_layers;
        let layers_slice = match resolved_layers {
            Some(ls) => ls,
            None => {
                owned_layers = catalog.sks_assets.resolve_cg_layers(&resource_id, pose, expression);
                &owned_layers
            }
        };
        for layer in layers_slice {
            if let LayerSource::Image(path) = &layer.source {
                let norm = path.replace('\\', "/").to_ascii_lowercase();
                let stripped = norm.strip_prefix("assets/").unwrap_or(&norm);
                if stripped.starts_with("images/cg/") {
                    changed |= Self::record_seen_cg_path_into(persistent, path);
                }
            }
        }
        changed
    }

    fn record_seen_sks_cg(
        &mut self,
        character: &str,
        pose: Option<&str>,
        expression: Option<&str>,
    ) {
        let active_layers: Option<Vec<ResolvedLayer>> = self
            .scene
            .layers
            .get("master")
            .and_then(|objs| objs.iter().find(|o| o.is_cg && !o.hiding))
            .map(|o| o.layers.clone());
        let changed = Self::record_seen_sks_cg_into(
            &mut self.persistent,
            &self.catalog,
            character,
            pose,
            expression,
            active_layers.as_deref(),
        );
        if changed {
            self.mark_persistent_dirty();
        }
    }

    fn record_seen_music_spec_into(persistent: &mut PersistentStore, raw_or_resolved: &str) -> bool {
        let clean = strip_audio_from_prefix(raw_or_resolved).trim();
        let stem = Self::extract_asset_stem_lower(clean);
        if stem.is_empty() {
            return false;
        }
        persistent.seen_music.insert(stem)
    }

    fn record_seen_music_spec(&mut self, raw_or_resolved: &str) {
        if Self::record_seen_music_spec_into(&mut self.persistent, raw_or_resolved) {
            self.mark_persistent_dirty();
        }
    }

    fn record_seen_sks_scene_into(
        persistent: &mut PersistentStore,
        catalog: &DisplayableCatalog,
        background: &str,
        layers: &[String],
    ) -> bool {
        let specs: Vec<&str> = if layers.is_empty() {
            vec![background]
        } else {
            layers.iter().map(String::as_str).collect()
        };
        let mut changed = false;
        for raw_spec in specs {
            let name_only = raw_spec
                .split_once(':')
                .map_or(raw_spec, |(n, _)| n)
                .trim();
            if name_only.is_empty() || parse_hex_color(name_only).is_some() {
                continue;
            }
            if let Some(path) = catalog.sks_assets.find_background(name_only) {
                let norm = path.replace('\\', "/").to_ascii_lowercase();
                let stripped = norm.strip_prefix("assets/").unwrap_or(&norm);
                if stripped.starts_with("images/cg/") {
                    changed |= Self::record_seen_cg_path_into(persistent, path);
                } else {
                    let stem = Self::extract_asset_stem_lower(path);
                    if !stem.is_empty() {
                        changed |= persistent.seen_backgrounds.insert(stem);
                    }
                }
            } else {
                let fallback = Self::extract_asset_stem_lower(name_only);
                if !fallback.is_empty() {
                    changed |= persistent.seen_backgrounds.insert(fallback);
                }
            }
        }
        changed
    }

    fn record_seen_sks_scene(&mut self, background: &str, layers: &[String]) {
        if Self::record_seen_sks_scene_into(
            &mut self.persistent,
            &self.catalog,
            background,
            layers,
        ) {
            self.mark_persistent_dirty();
        }
    }

    fn record_seen_sks_character_into(
        persistent: &mut PersistentStore,
        catalog: &DisplayableCatalog,
        character: &str,
        pose: Option<&str>,
        expression: Option<&str>,
        resolved_layers: Option<&[ResolvedLayer]>,
    ) -> bool {
        let (_, resource_id, _, _, _) =
            resolve_sks_char_target(character, &catalog.sks_characters);
        let res_lower = resource_id.trim().to_ascii_lowercase();
        if res_lower.is_empty()
            || res_lower == "narrator"
            || catalog.sks_assets.is_item(&res_lower)
        {
            return false;
        }
        let mut changed = false;
        let owned_layers;
        let layers_slice = match resolved_layers {
            Some(ls) => ls,
            None => {
                owned_layers =
                    catalog
                        .sks_assets
                        .resolve_character_layers(&res_lower, pose, expression);
                &owned_layers
            }
        };

        let prefix = format!("{res_lower}-");
        let mut saw_pose_from_layer = false;
        let mut saw_expr_from_layer = false;
        for layer in layers_slice {
            if let LayerSource::Image(path) = &layer.source {
                let norm = path.replace('\\', "/").to_ascii_lowercase();
                let stripped = norm.strip_prefix("assets/").unwrap_or(&norm);
                if !stripped.starts_with("images/characters/") {
                    continue;
                }
                let stem = Self::extract_asset_stem_lower(path);
                if let Some(tok) = stem.strip_prefix(&prefix) {
                    if tok.is_empty()
                        || tok.starts_with('-')
                        || tok == "hat"
                        || tok.ends_with("-foreground")
                    {
                        continue;
                    }
                    if tok.starts_with("pose") {
                        changed |= persistent
                            .seen_char_poses
                            .entry(res_lower.clone())
                            .or_default()
                            .insert(tok.to_string());
                        saw_pose_from_layer = true;
                    } else {
                        changed |= persistent
                            .seen_char_expressions
                            .entry(res_lower.clone())
                            .or_default()
                            .insert(tok.to_string());
                        saw_expr_from_layer = true;
                    }
                }
            }
        }

        if let Some(p) = pose.map(str::trim).filter(|s| !s.is_empty()) {
            let pl = p.to_ascii_lowercase();
            if pl.starts_with("pose") && !pl.ends_with("-foreground") {
                changed |= persistent
                    .seen_char_poses
                    .entry(res_lower.clone())
                    .or_default()
                    .insert(pl);
            }
        } else if !saw_pose_from_layer {
            changed |= persistent
                .seen_char_poses
                .entry(res_lower.clone())
                .or_default()
                .insert("pose1".into());
        }

        if let Some(expr_str) = expression.map(str::trim).filter(|s| !s.is_empty()) {
            let parsed = CharacterExpressionLayers::parse(expr_str);
            for l in &parsed.layers {
                let el = l.name.trim().to_ascii_lowercase();
                if !el.is_empty() && l.level <= 1 && !el.starts_with("pose") && el != "hat" {
                    changed |= persistent
                        .seen_char_expressions
                        .entry(res_lower.clone())
                        .or_default()
                        .insert(el);
                }
            }
        }
        let _ = saw_expr_from_layer;
        changed
    }

    fn record_seen_sks_character(
        &mut self,
        character: &str,
        pose: Option<&str>,
        expression: Option<&str>,
    ) {
        let (slot_tag, resource_id, _, _, _) =
            resolve_sks_char_target(character, &self.catalog.sks_characters);
        let obj_state: Option<(Option<String>, Option<String>, Vec<ResolvedLayer>)> = self
            .scene
            .layers
            .get("master")
            .and_then(|objs| {
                objs.iter()
                    .find(|o| {
                        !o.is_scene_bg
                            && !o.is_cg
                            && (o.alias.as_deref().unwrap_or(o.tag.as_str()) == slot_tag.as_str()
                                || o.sks_resource_id.as_deref() == Some(resource_id.as_str()))
                    })
                    .map(|o| (o.sks_pose.clone(), o.sks_expression.clone(), o.layers.clone()))
            });
        let (eff_pose, eff_expr, layers) = match obj_state {
            Some((p, e, ls)) => (
                pose.map(str::to_string).or(p),
                expression.map(str::to_string).or(e),
                Some(ls),
            ),
            None => (
                pose.map(str::to_string),
                expression.map(str::to_string),
                None,
            ),
        };
        if Self::record_seen_sks_character_into(
            &mut self.persistent,
            &self.catalog,
            character,
            eff_pose.as_deref(),
            eff_expr.as_deref(),
            layers.as_deref(),
        ) {
            self.mark_persistent_dirty();
        }
    }

    fn record_seen_film_into(
        persistent: &mut PersistentStore,
        file: &str,
        resolved_rel: &str,
    ) -> bool {
        let mut changed = false;
        let stem_res = Self::extract_asset_stem_lower(resolved_rel);
        if !stem_res.is_empty() {
            changed |= persistent.seen_films.insert(stem_res);
        }
        let stem_raw = Self::extract_asset_stem_lower(file);
        if !stem_raw.is_empty() {
            changed |= persistent.seen_films.insert(stem_raw);
        }
        changed
    }

    fn record_seen_film(&mut self, file: &str, resolved_rel: &str) {
        if Self::record_seen_film_into(&mut self.persistent, file, resolved_rel) {
            self.mark_persistent_dirty();
        }
    }

    fn is_chapter1_or_earlier_script(file: &str, label: Option<&str>) -> bool {
        let file_stem = Self::extract_asset_stem_lower(file);
        let check = |s: &str| -> bool {
            let l = s.trim().to_ascii_lowercase();
            l == "start"
                || l == "prologue"
                || l == "chapter0"
                || l == "chapter_0"
                || l == "chapter1"
                || l == "chapter_1"
                || l.starts_with("cp0_")
                || l.starts_with("cp1_")
        };
        if check(&file_stem) {
            return true;
        }
        if let Some(lbl) = label {
            if check(lbl) {
                return true;
            }
        }
        false
    }

    /// 首次升级时为存量老玩家一次性回填鉴赏已见记录（精准覆盖已读区间或已通关的第 1 章脚本，绝不扫描未读的第二章及以后脚本）。
    pub fn backfill_seen_gallery_if_needed(&mut self) {
        if self.persistent.seen_gallery_backfill_v1 {
            return;
        }
        let persisted_fc_nodes: Vec<String> = match self.persistent.data.get("flowchart_unlocked_nodes")
        {
            Some(Value::List(items)) => items
                .iter()
                .filter_map(|v| match v {
                    Value::Str(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let ch1_completed = self
            .persistent
            .data
            .get("chapter1_completed")
            .is_some_and(Value::is_truthy)
            || self
                .persistent
                .data
                .get("soranouta.chapter1_completed")
                .is_some_and(Value::is_truthy)
            || self
                .persistent
                .data
                .get("achievement.achievement4_cp1end")
                .is_some_and(Value::is_truthy)
            || persisted_fc_nodes
                .iter()
                .any(|n| n == "chapter_end_chapter1");

        let has_evidence =
            !self.persistent.read_nodes.is_empty() || ch1_completed || !persisted_fc_nodes.is_empty();
        if !has_evidence {
            return;
        }

        // 1. 按文件统计 read_nodes 到达的最大 PC
        let mut max_read_pc_by_file: HashMap<String, usize> = HashMap::new();
        for node_id in &self.persistent.read_nodes {
            if let Some(&pc) = self.node_id_to_pc.get(node_id) {
                if let Some(FlatOp::Node { file, .. }) = self.ops.get(pc) {
                    let entry = max_read_pc_by_file.entry(file.clone()).or_insert(0);
                    if pc > *entry {
                        *entry = pc;
                    }
                }
            }
        }

        // 2. 若仅存在 flowchart_unlocked_nodes（无 read_nodes），纳入对应已解锁节点所在 label 起始前/当前 PC
        for nid in &persisted_fc_nodes {
            if let Some(node) = self.flowchart_graph.find_node(nid) {
                if let Some(&lbl_pc) = self.labels.get(&node.target_label) {
                    if let Some(FlatOp::Node { file, .. }) = self.ops.get(lbl_pc) {
                        let entry = max_read_pc_by_file.entry(file.clone()).or_insert(0);
                        if lbl_pc > *entry {
                            *entry = lbl_pc;
                        }
                    }
                }
            }
        }

        // 3. 逐条扫描允许范围内的脚本语句
        let mut tracked_pose: HashMap<String, String> = HashMap::new();
        let mut tracked_expr: HashMap<String, String> = HashMap::new();
        let mut last_file: Option<String> = None;

        fn scan_stmt_for_backfill(
            stmt: &Stmt,
            persistent: &mut PersistentStore,
            catalog: &DisplayableCatalog,
            assets: &dyn AssetStore,
            tracked_pose: &mut HashMap<String, String>,
            tracked_expr: &mut HashMap<String, String>,
        ) {
            match stmt {
                Stmt::SksScene {
                    background, layers, ..
                } => {
                    GameVm::record_seen_sks_scene_into(persistent, catalog, background, layers);
                    tracked_pose.clear();
                    tracked_expr.clear();
                }
                Stmt::SksCg {
                    character,
                    pose,
                    expression,
                    ..
                } => {
                    GameVm::record_seen_sks_cg_into(
                        persistent,
                        catalog,
                        character,
                        pose.as_deref(),
                        expression.as_deref(),
                        None,
                    );
                }
                Stmt::SksShow {
                    character,
                    pose,
                    expression,
                    ..
                } => {
                    let (_, res_id, _, _, _) =
                        resolve_sks_char_target(character, &catalog.sks_characters);
                    let res_lower = res_id.trim().to_ascii_lowercase();
                    let merged_pose = pose
                        .as_deref()
                        .map(str::to_string)
                        .or_else(|| tracked_pose.get(&res_lower).cloned());
                    let merged_expr = expression
                        .as_deref()
                        .map(str::to_string)
                        .or_else(|| tracked_expr.get(&res_lower).cloned());
                    GameVm::record_seen_sks_character_into(
                        persistent,
                        catalog,
                        character,
                        merged_pose.as_deref(),
                        merged_expr.as_deref(),
                        None,
                    );
                    if let Some(p) = merged_pose {
                        tracked_pose.insert(res_lower.clone(), p);
                    }
                    if let Some(e) = merged_expr {
                        tracked_expr.insert(res_lower, e);
                    }
                }
                Stmt::SksSay(s) => {
                    if let Some(ref ch) = s.character {
                        let has_stage_update = s.pose.is_some()
                            || s.expression.is_some()
                            || s.position.is_some()
                            || s.animation.is_some()
                            || s.timed_expression.is_some();
                        if has_stage_update {
                            let (_, res_id, _, _, _) =
                                resolve_sks_char_target(ch, &catalog.sks_characters);
                            let res_lower = res_id.trim().to_ascii_lowercase();
                            let merged_pose = s
                                .pose
                                .as_deref()
                                .map(str::to_string)
                                .or_else(|| tracked_pose.get(&res_lower).cloned());
                            let initial_expr = s
                                .timed_expression
                                .as_ref()
                                .map(|(start, _, _)| start.as_str())
                                .or(s.expression.as_deref())
                                .map(str::to_string)
                                .or_else(|| tracked_expr.get(&res_lower).cloned());
                            GameVm::record_seen_sks_character_into(
                                persistent,
                                catalog,
                                ch,
                                merged_pose.as_deref(),
                                initial_expr.as_deref(),
                                None,
                            );
                            if let Some((_, _, ref end_expr)) = s.timed_expression {
                                GameVm::record_seen_sks_character_into(
                                    persistent,
                                    catalog,
                                    ch,
                                    merged_pose.as_deref(),
                                    Some(end_expr.as_str()),
                                    None,
                                );
                                tracked_expr.insert(res_lower.clone(), end_expr.clone());
                            } else if let Some(e) = initial_expr {
                                tracked_expr.insert(res_lower.clone(), e);
                            }
                            if let Some(p) = merged_pose {
                                tracked_pose.insert(res_lower, p);
                            }
                        }
                    }
                    if let Some(ref tc) = s.tail_character {
                        let (_, res_id, _, _, _) =
                            resolve_sks_char_target(tc, &catalog.sks_characters);
                        let res_lower = res_id.trim().to_ascii_lowercase();
                        let merged_pose = s
                            .tail_pose
                            .as_deref()
                            .map(str::to_string)
                            .or_else(|| tracked_pose.get(&res_lower).cloned());
                        let merged_expr = s
                            .tail_expression
                            .as_deref()
                            .map(str::to_string)
                            .or_else(|| tracked_expr.get(&res_lower).cloned());
                        GameVm::record_seen_sks_character_into(
                            persistent,
                            catalog,
                            tc,
                            merged_pose.as_deref(),
                            merged_expr.as_deref(),
                            None,
                        );
                        if let Some(p) = merged_pose {
                            tracked_pose.insert(res_lower.clone(), p);
                        }
                        if let Some(e) = merged_expr {
                            tracked_expr.insert(res_lower, e);
                        }
                    }
                }
                Stmt::Play { channel, file, .. } | Stmt::Queue { channel, file, .. }
                    if channel == "music" =>
                {
                    if let Expr::Str(raw) = file {
                        let trimmed = raw.trim();
                        let resolved = if trimmed.is_empty()
                            || trimmed.starts_with('<')
                            || assets.exists(trimmed)
                            || assets.exists(&format!("assets/{trimmed}"))
                        {
                            trimmed.to_string()
                        } else {
                            catalog
                                .sks_assets
                                .find_audio("music", trimmed)
                                .map(str::to_string)
                                .unwrap_or_else(|| trimmed.to_string())
                        };
                        GameVm::record_seen_music_spec_into(persistent, &resolved);
                    }
                }
                Stmt::SksMovie { file, .. } => {
                    let resolved = catalog
                        .sks_assets
                        .find_movie(file)
                        .map(str::to_string)
                        .unwrap_or_else(|| file.clone());
                    GameVm::record_seen_film_into(persistent, file, &resolved);
                }
                Stmt::Menu { items, .. } => {
                    for it in items {
                        for n in &it.body {
                            scan_stmt_for_backfill(
                                &n.stmt,
                                persistent,
                                catalog,
                                assets,
                                tracked_pose,
                                tracked_expr,
                            );
                        }
                    }
                }
                _ => {}
            }
        }

        for pc in 0..self.ops.len() {
            let FlatOp::Node { file, stmt, .. } = &self.ops[pc] else {
                continue;
            };
            let lbl = self.label_for_pc(pc);
            let include_by_ch1 =
                ch1_completed && Self::is_chapter1_or_earlier_script(file, lbl.as_deref());
            let include_by_read = max_read_pc_by_file.get(file).is_some_and(|&max_pc| pc <= max_pc);
            if !include_by_ch1 && !include_by_read {
                continue;
            }
            if last_file.as_deref() != Some(file.as_str()) {
                tracked_pose.clear();
                tracked_expr.clear();
                last_file = Some(file.clone());
            }
            scan_stmt_for_backfill(
                stmt,
                &mut self.persistent,
                &self.catalog,
                self.assets.as_ref(),
                &mut tracked_pose,
                &mut tracked_expr,
            );
        }

        self.persistent.seen_gallery_backfill_v1 = true;
        self.flush_persistent();
    }

    fn sync_gallery_custom_fields(&mut self) {
        let g = &self.ui.gallery;
        if let Some(ch) = g.active_character() {
            self.ui
                .custom
                .insert("gallery_char_id".into(), ch.id.clone());
            self.ui.custom.insert(
                "gallery_char_expr_count".into(),
                format!("{} 个差分", ch.expressions.len()),
            );
            if let Some(outfit) = ch.outfits.get(g.char_outfit).or_else(|| ch.outfits.first()) {
                self.ui
                    .custom
                    .insert("gallery_pose_id".into(), outfit.id.clone());
                self.ui
                    .custom
                    .insert("gallery_char_pose_path".into(), outfit.path.clone());
                if let Some(hat) = outfit.overlay_path.as_deref() {
                    self.ui
                        .custom
                        .insert("gallery_char_hat_path".into(), hat.to_string());
                    self.ui.custom.insert(
                        "gallery_char_hat_y_offset".into(),
                        format!("{:.4}", outfit.y_offset),
                    );
                } else {
                    self.ui.custom.remove("gallery_char_hat_path");
                    self.ui.custom.insert("gallery_char_hat_y_offset".into(), "0".into());
                }
            } else {
                self.ui.custom.remove("gallery_pose_id");
                self.ui.custom.remove("gallery_char_pose_path");
                self.ui.custom.remove("gallery_char_hat_path");
                self.ui.custom.insert("gallery_char_hat_y_offset".into(), "0".into());
            }
            if let Some(expr) = ch
                .expressions
                .get(g.char_expression)
                .or_else(|| ch.expressions.first())
            {
                self.ui
                    .custom
                    .insert("gallery_expr_id".into(), expr.id.clone());
                self.ui
                    .custom
                    .insert("gallery_char_expr_path".into(), expr.path.clone());
            } else {
                self.ui.custom.remove("gallery_expr_id");
                self.ui.custom.remove("gallery_char_expr_path");
            }
        } else {
            self.ui.custom.remove("gallery_char_id");
            self.ui
                .custom
                .insert("gallery_char_expr_count".into(), "0 个差分".into());
            self.ui.custom.remove("gallery_pose_id");
            self.ui.custom.remove("gallery_char_pose_path");
            self.ui.custom.remove("gallery_char_hat_path");
            self.ui.custom.insert("gallery_char_hat_y_offset".into(), "0".into());
            self.ui.custom.remove("gallery_expr_id");
            self.ui.custom.remove("gallery_char_expr_path");
        }
        let music_cover = g
            .active_music_entry()
            .filter(|m| !m.cover.is_empty())
            .map(|m| m.cover.clone())
            .unwrap_or_else(|| g.catalog.music_cover.clone());
        if !music_cover.is_empty() {
            self.ui
                .custom
                .insert("gallery_music_cover".into(), music_cover);
        }
        if let Some(vpath) = g.active_viewer_image_path() {
            self.ui
                .custom
                .insert("gallery_viewer_image".into(), vpath);
        } else {
            self.ui.custom.remove("gallery_viewer_image");
        }
        self.ui.custom.insert(
            "gallery_stickers_count".into(),
            g.catalog.stickers.len().to_string(),
        );
        self.ui.custom.insert(
            "gallery_backgrounds_count".into(),
            g.catalog.backgrounds.len().to_string(),
        );
        {
            let items: Vec<serde_json::Value> = g
                .catalog
                .stickers
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    serde_json::json!({
                        "index": i,
                        "id": s.id,
                        "title": s.title,
                        "path": s.path,
                    })
                })
                .collect();
            if let Ok(json) = serde_json::to_string(&items) {
                self.ui.custom.insert("gallery_stickers".into(), json);
            }
        }
        {
            let items: Vec<serde_json::Value> = g
                .catalog
                .backgrounds
                .iter()
                .enumerate()
                .map(|(i, b)| {
                    let variant_count = b.variants.len().max(1);
                    let meta = if b.variants.len() > 1 {
                        format!("{} 个差分", b.variants.len())
                    } else {
                        "单张".into()
                    };
                    serde_json::json!({
                        "index": i,
                        "id": b.id,
                        "title": b.title,
                        "path": b.path,
                        "variant_count": variant_count,
                        "meta": meta,
                    })
                })
                .collect();
            if let Ok(json) = serde_json::to_string(&items) {
                self.ui.custom.insert("gallery_backgrounds".into(), json);
            }
        }
    }

    fn gallery_open_background(&mut self, idx: usize, variant: usize) {
        if let Some(bg) = self.ui.gallery.catalog.backgrounds.get(idx) {
            let clamped = if bg.variants.is_empty() {
                0
            } else {
                variant.min(bg.variants.len() - 1)
            };
            self.ui.gallery.viewer_kind = Some("background".into());
            self.ui.gallery.viewer_index = idx;
            self.ui.gallery.viewer_variant = clamped;
            self.ui.gallery.viewer_ui_hidden = false;
            self.ui.gallery.viewer_zoom = 1.0;
            self.ui.gallery.viewer_pan = [0.0, 0.0];
            self.sync_gallery_custom_fields();
        }
    }

    fn gallery_match_scene_variant_for_time(&self, scene_idx: usize) -> Option<usize> {
        let time = &self.ui.gallery.char_time;
        self.ui
            .gallery
            .catalog
            .scenes
            .get(scene_idx)
            .and_then(|s| s.variants.iter().position(|v| v.time == *time))
    }

    fn gallery_apply_scene_variant(&mut self, scene_idx: usize, variant_idx: usize) {
        let vtime = {
            let Some(sc) = self.ui.gallery.catalog.scenes.get(scene_idx) else {
                return;
            };
            if sc.variants.is_empty() {
                return;
            }
            let clamped = variant_idx.min(sc.variants.len() - 1);
            self.ui.gallery.char_scene_variant = clamped;
            sc.variants[clamped].time.clone()
        };
        if matches!(vtime.as_str(), "day" | "dusk" | "night") {
            self.ui.gallery.char_time = vtime;
        }
    }

    fn gallery_apply_scene_blur_style(&mut self, style: &str) {
        self.ui.gallery.char_scene_blur_style = style.into();
        if self.ui.gallery.char_scene.is_some() && self.ui.gallery.char_scene_blur <= 0.5 {
            self.ui.gallery.char_scene_blur = 45.0;
        }
    }

    fn export_dir(&self) -> PathBuf {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            let dl = PathBuf::from(home).join("Downloads");
            if dl.is_dir() {
                return dl;
            }
        }
        self.save_storage
            .root_dir()
            .unwrap_or_else(std::env::temp_dir)
    }

    fn gallery_export_current_asset(&mut self) {
        let dir = self.export_dir();
        let prefix = self.sanitize_project_prefix();
        if let Some(sticker) = self.ui.gallery.active_viewer_sticker().cloned() {
            if let Ok(bytes) = self.assets.read_bytes(&sticker.path) {
                let dst = dir.join(format!("{prefix}_sticker_{}.gif", sticker.id));
                if std::fs::write(&dst, bytes).is_ok() {
                    self.show_toast(&format!("已导出表情包：{}", dst.display()));
                    return;
                }
            }
            self.show_toast("导出表情包失败");
            return;
        }
        if let Some(bg) = self.ui.gallery.active_viewer_background().cloned() {
            if let Ok(bytes) = self.assets.read_bytes(&bg.path) {
                if let Ok((w, h, rgba)) = saki_assets::decode_rgba8(&bytes) {
                    if let Some(img) = image::RgbaImage::from_raw(w, h, rgba) {
                        let dst = dir.join(format!("{prefix}_bg_{}.png", bg.id));
                        if img.save(&dst).is_ok() {
                            self.show_toast(&format!("已导出 PNG：{}", dst.display()));
                            return;
                        }
                    }
                }
            }
            self.show_toast("导出背景失败");
            return;
        }
        let layers = self.ui.gallery.active_character_layers();
        if layers.is_empty() {
            self.show_toast("当前没有可导出的立绘");
            return;
        }
        let mut canvas: Option<image::RgbaImage> = None;
        for (path, _) in &layers {
            let Ok(bytes) = self.assets.read_bytes(path) else {
                continue;
            };
            let Ok((w, h, rgba)) = saki_assets::decode_rgba8(&bytes) else {
                continue;
            };
            let Some(layer_img) = image::RgbaImage::from_raw(w, h, rgba) else {
                continue;
            };
            if let Some(base) = canvas.as_mut() {
                let bw = base.width();
                let bh = base.height();
                let ox = bw.saturating_sub(w) / 2;
                let oy = bh.saturating_sub(h) / 2;
                image::imageops::overlay(base, &layer_img, ox as i64, oy as i64);
            } else {
                canvas = Some(layer_img);
            }
        }
        if let Some(img) = canvas {
            let char_id = self
                .ui
                .gallery
                .active_character()
                .map(|c| c.id.as_str())
                .unwrap_or("char");
            let pose_id = self
                .ui
                .gallery
                .active_character()
                .and_then(|c| c.outfits.get(self.ui.gallery.char_outfit))
                .map(|o| o.id.as_str())
                .unwrap_or("pose1");
            let expr_id = self
                .ui
                .gallery
                .active_character()
                .and_then(|c| c.expressions.get(self.ui.gallery.char_expression))
                .map(|e| e.id.as_str())
                .unwrap_or("expr");
            let dst = dir.join(format!("{prefix}_{char_id}_{pose_id}_{expr_id}.png"));
            if img.save(&dst).is_ok() {
                self.show_toast(&format!("已保存立绘 PNG：{}", dst.display()));
                return;
            }
        }
        self.show_toast("导出 PNG 失败");
    }

    fn gallery_save_all_stickers(&mut self) {
        if self.ui.gallery.catalog.stickers.is_empty() {
            self.show_toast("暂无可保存的表情包");
            return;
        }
        let dst_dir = self
            .export_dir()
            .join(format!("{}_stickers", self.sanitize_project_prefix()));
        if std::fs::create_dir_all(&dst_dir).is_err() {
            self.show_toast("无法创建导出目录");
            return;
        }
        let mut saved = 0usize;
        for st in &self.ui.gallery.catalog.stickers {
            if let Ok(bytes) = self.assets.read_bytes(&st.path) {
                let dst = dst_dir.join(format!("sticker_{}.gif", st.id));
                if std::fs::write(&dst, bytes).is_ok() {
                    saved += 1;
                }
            }
        }
        self.show_toast(&format!(
            "已保存 {saved} 个表情包到 {}",
            dst_dir.display()
        ));
    }

    fn chapter_title_for_label(label: &str) -> Option<String> {
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower == "epilogue" || lower.starts_with("epilogue_") {
            return Some("终章".into());
        }
        if lower == "start" || lower == "prologue" || lower.starts_with("cp0_") {
            return Some("序章".into());
        }
        if let Some(n) = flowchart::parse_chapter_number(trimmed) {
            if n == 0 {
                return Some("序章".into());
            }
            return Some(format!("第{}章", save::chinese_chapter_number(n)));
        }
        None
    }

    fn canonical_flowchart_graph_key(raw: &str) -> String {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), "chapter_0" | "chapter0") {
            return "prologue".into();
        }
        if let Some(rest) = lower.strip_prefix("chapter_") {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                return format!("chapter{rest}");
            }
        }
        trimmed.to_string()
    }

    fn flowchart_node_ids_for_label(label: &str) -> Vec<String> {
        let trimmed = label.trim();
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), "start" | "prologue" | "chapter_0" | "chapter0") {
            return vec!["prologue".into()];
        }
        if let Some(n) = flowchart::parse_chapter_number(trimmed) {
            if n == 0 {
                if lower.starts_with("cp0_") {
                    return vec!["prologue".into(), trimmed.to_string()];
                }
                return vec!["prologue".into()];
            }
            let ch_id = format!("chapter{n}");
            if lower.starts_with(&format!("cp{n}_")) {
                return vec![ch_id, trimmed.to_string()];
            }
            return vec![ch_id];
        }
        Vec::new()
    }

    fn normalize_flowchart_chapter(&self, ch: &str) -> String {
        let trimmed = ch.trim();
        if trimmed.eq_ignore_ascii_case("epilogue") || trimmed == "终章" {
            return "epilogue".into();
        }
        if let Some(n) = flowchart::parse_chapter_number(trimmed) {
            return flowchart::canonical_chapter(n).0;
        }
        if let Some((id, _)) = self
            .flowchart_graph
            .chapter_order
            .iter()
            .find(|(id, label)| id == trimmed || label == trimmed)
        {
            return id.clone();
        }
        if let Some((id, _)) = flowchart::detect_chapter_identity(trimmed) {
            return id;
        }
        if trimmed.is_empty() {
            "prologue".into()
        } else {
            trimmed.to_string()
        }
    }

    fn open_confirm(
        &mut self,
        title: impl Into<String>,
        message: impl Into<String>,
        detail: impl Into<String>,
        confirm_action: impl Into<String>,
    ) {
        let title = title.into();
        self.ui.custom.insert("confirm_title".into(), title.clone());
        self.ui.confirm = Some(ConfirmModal {
            title,
            message: message.into(),
            detail: detail.into(),
            confirm_action: confirm_action.into(),
        });
    }

    fn select_flowchart_chapter(&mut self, ch: &str) {
        let norm = self.normalize_flowchart_chapter(ch);
        let is_locked = self
            .ui
            .flowchart
            .chapters
            .iter()
            .find(|c| c.id == norm)
            .is_some_and(|c| c.locked)
            || (self.flowchart_graph.is_declarative
                && self
                    .flowchart_graph
                    .is_chapter_locked(&norm, &self.ui.flowchart.unlocked_nodes));
        if is_locked {
            self.show_toast("尚未解锁该篇章");
            return;
        }
        self.ui.flowchart.chapter = norm;
        // 切章后清空旧选中节点，让 refresh_flowchart_view 自动选中该章最新到达/首个已解锁节点
        self.ui.flowchart.selected_node_id = None;
        self.refresh_flowchart_view();
    }

    fn refresh_flowchart_view(&mut self) {
        let view = flowchart::build_flowchart_view(
            &self.flowchart_graph,
            &self.ui.flowchart.chapter,
            &self.ui.flowchart.unlocked_nodes,
            self.ui.flowchart.current_node_id.as_deref(),
            self.ui.flowchart.selected_node_id.as_deref(),
        );
        self.ui.flowchart.chapters = view.chapters;
        self.ui.flowchart.nodes = view.nodes;
        self.ui.flowchart.edges = view.edges;
        self.ui.flowchart.active_layout = view.active_layout;
        self.ui.flowchart.active_macro_text = view.active_macro_text;
        self.ui.flowchart.selected_node_id = view.selected_node_id;
        self.ui.flowchart.selected_code = view.selected_code;
        self.ui.flowchart.selected_state = view.selected_state;
        self.ui.flowchart.selected_title = view.selected_title;
        self.ui.flowchart.selected_recap = view.selected_recap;
        self.ui.flowchart.selected_can_jump = view.selected_can_jump;
        self.ui.flowchart.unlocked_count = view.unlocked_count;
        self.ui.flowchart.total_count = view.total_count;
        self.ui.flowchart.progress_unlocked_padded = view.progress_unlocked_padded;
        self.ui.flowchart.progress_total_padded = view.progress_total_padded;
        self.ui.custom.insert(
            "flowchart_chapter".into(),
            self.ui.flowchart.chapter_label(),
        );
    }

    fn persist_flowchart_unlocked_nodes(&mut self) {
        let list: Vec<Value> = self
            .ui
            .flowchart
            .unlocked_nodes
            .iter()
            .cloned()
            .map(Value::Str)
            .collect();
        self.persistent
            .data
            .insert("flowchart_unlocked_nodes".into(), Value::List(list));
        self.flush_persistent();
        if let Ok(json) = serde_json::to_string(&self.ui.flowchart.unlocked_nodes) {
            self.ui
                .custom
                .insert("flowchart_unlocked_nodes".into(), json);
        }
    }

    fn sync_flowchart_unlocks(&mut self) {
        let mut unlocked = if self.flowchart_graph.is_declarative {
            let mut base = Vec::new();
            for id in &self.flowchart_graph.node_order {
                if let Some(node) = self.flowchart_graph.nodes.get(id) {
                    if node.always_unlocked && !base.iter().any(|x| x == &node.id) {
                        base.push(node.id.clone());
                    }
                }
            }
            base
        } else {
            vec!["prologue".to_string()]
        };
        if let Some(Value::List(items)) = self.persistent.data.get("flowchart_unlocked_nodes") {
            for item in items {
                if let Value::Str(id) = item {
                    if !id.is_empty() && !unlocked.contains(id) {
                        unlocked.push(id.clone());
                    }
                }
            }
        }
        if !self.flowchart_graph.is_declarative {
            let ch1_completed = self
                .persistent
                .data
                .get("chapter1_completed")
                .is_some_and(Value::is_truthy);
            if ch1_completed {
                for id in [
                    "prologue",
                    "cp0_001",
                    "microwave",
                    "ch1_start",
                    "ch1_stargazing",
                    "chapter1",
                ] {
                    if !unlocked.iter().any(|x| x == id) {
                        unlocked.push(id.to_string());
                    }
                }
            }
            for (k, v) in &self.persistent.data {
                if !v.is_truthy() {
                    continue;
                }
                if let Some(rest) = k
                    .strip_prefix("chapter")
                    .and_then(|s| s.strip_suffix("_completed"))
                {
                    if let Ok(num) = rest.parse::<usize>() {
                        let ch_id = flowchart::canonical_chapter(num).0;
                        if !unlocked.iter().any(|x| x == &ch_id) {
                            unlocked.push(ch_id);
                        }
                    }
                }
            }
        }
        for fname in self.save_storage.list_files().unwrap_or_default() {
            let Some(stem) = fname
                .strip_prefix("auto_story_")
                .and_then(|s| s.strip_suffix(".save"))
            else {
                continue;
            };
            if stem.is_empty() {
                continue;
            }
            if let Some(node) = self
                .flowchart_graph
                .find_node(stem)
                .or_else(|| self.flowchart_graph.find_node_by_target_label(stem))
            {
                if !unlocked.iter().any(|x| x == &node.id) {
                    unlocked.push(node.id.clone());
                }
            } else if !unlocked.iter().any(|x| x == stem) {
                unlocked.push(stem.to_string());
            }
        }
        self.ui.flowchart.unlocked_nodes = unlocked;
        let root_title = self
            .flowchart_graph
            .chapter_order
            .first()
            .map(|(_, lbl)| lbl.clone())
            .unwrap_or_else(|| "第0章".into());
        self.ui
            .custom
            .insert("flowchart_root_title".into(), root_title);
        if let Ok(json) = serde_json::to_string(&self.ui.flowchart.unlocked_nodes) {
            self.ui
                .custom
                .insert("flowchart_unlocked_nodes".into(), json);
        }
        self.refresh_flowchart_view();
        if self.flowchart_graph.is_declarative
            && !self
                .ui
                .flowchart
                .chapters
                .iter()
                .any(|c| c.id == self.ui.flowchart.chapter && !c.locked)
        {
            if let Some(first_ch) = self
                .ui
                .flowchart
                .chapters
                .iter()
                .find(|c| !c.locked)
                .or_else(|| self.ui.flowchart.chapters.first())
                .map(|c| c.id.clone())
            {
                self.ui.flowchart.chapter = first_ch;
                self.ui.flowchart.selected_node_id = None;
                self.refresh_flowchart_view();
            }
        }
    }

    fn unlock_and_autosave_flowchart_node(
        &mut self,
        node_id: &str,
        autosave_pc: usize,
        save_autosave: bool,
    ) {
        let trimmed = node_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let newly_unlocked = !self
            .ui
            .flowchart
            .unlocked_nodes
            .iter()
            .any(|x| x == trimmed);
        if newly_unlocked {
            self.ui.flowchart.unlocked_nodes.push(trimmed.to_string());
            self.persist_flowchart_unlocked_nodes();
        }
        let current_changed = self.ui.flowchart.current_node_id.as_deref() != Some(trimmed);
        self.ui.flowchart.current_node_id = Some(trimmed.to_string());
        if newly_unlocked || current_changed {
            self.refresh_flowchart_view();
        }
        if save_autosave {
            let slot_id = format!("auto_story_{trimmed}");
            if newly_unlocked || !self.slot_exists(&slot_id) {
                self.write_autosave_snapshot(&slot_id, autosave_pc);
            }
        }
    }

    fn unlock_flowchart_for_label(&mut self, label: &str) {
        let trimmed = label.trim();
        let mut changed = false;
        let mut current_changed = false;

        if self.flowchart_graph.is_declarative {
            let decl_ids = self.flowchart_graph.node_ids_unlocked_by_label(trimmed);
            for id in &decl_ids {
                if !self.ui.flowchart.unlocked_nodes.iter().any(|x| x == id) {
                    self.ui.flowchart.unlocked_nodes.push(id.clone());
                    changed = true;
                }
            }
            if !trimmed.is_empty()
                && !self
                    .ui
                    .flowchart
                    .unlocked_nodes
                    .iter()
                    .any(|x| x == trimmed)
            {
                self.ui.flowchart.unlocked_nodes.push(trimmed.to_string());
                changed = true;
            }
            if let Some(latest_id) = decl_ids.last() {
                if self.ui.flowchart.current_node_id.as_deref() != Some(latest_id.as_str()) {
                    self.ui.flowchart.current_node_id = Some(latest_id.clone());
                    current_changed = true;
                }
            }
        } else {
            let mapped = Self::flowchart_node_ids_for_label(trimmed);
            for id in &mapped {
                if !self.ui.flowchart.unlocked_nodes.iter().any(|x| x == id) {
                    self.ui.flowchart.unlocked_nodes.push(id.clone());
                    changed = true;
                }
            }
            if mapped.is_empty() && !trimmed.is_empty() {
                let s = trimmed.to_string();
                if !self.ui.flowchart.unlocked_nodes.contains(&s) {
                    self.ui.flowchart.unlocked_nodes.push(s);
                    changed = true;
                }
            }
        }

        if changed {
            self.persist_flowchart_unlocked_nodes();
        }
        if changed || current_changed {
            self.refresh_flowchart_view();
        }
    }

    fn flowchart_node_mapping(&self, node_id: &str) -> Option<(String, String)> {
        let trimmed = node_id.trim();
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), "prologue" | "start" | "chapter_0" | "chapter0") {
            return Some(("start".into(), "序章".into()));
        }
        if let Some(n) = flowchart::parse_chapter_number(trimmed) {
            if n == 0 {
                return Some(("start".into(), "序章".into()));
            }
            let ch_lbl = format!("chapter{n}");
            let cp_lbl = format!("cp{n}_001");
            let target = if self.labels.contains_key(&ch_lbl) {
                ch_lbl
            } else if self.labels.contains_key(&cp_lbl) {
                cp_lbl
            } else {
                ch_lbl
            };
            let title = format!("第{}章", save::chinese_chapter_number(n));
            return Some((target, title));
        }
        None
    }

    fn preview_character_voice(&mut self, character: &str) -> bool {
        let raw_key = character.trim().to_ascii_lowercase();
        let norm_key = raw_key.strip_prefix("voice_").unwrap_or(&raw_key);
        if norm_key.is_empty() {
            return false;
        }
        let char_scale = self.ui.settings.char_voice_volume(norm_key);
        let configured = self
            .project_config
            .audio
            .character_voice_previews
            .get(norm_key)
            .or_else(|| self.project_config.audio.character_voice_previews.get(&raw_key))
            .filter(|p| !p.trim().is_empty() && self.assets.exists(p))
            .cloned();
        let found = configured.or_else(|| {
            let mut prefixes = vec![norm_key.to_string()];
            if let Some(aliases) = self.project_config.audio.character_voice_aliases.get(norm_key) {
                for a in aliases {
                    let al = a.trim().to_ascii_lowercase();
                    if !al.is_empty() && !prefixes.contains(&al) {
                        prefixes.push(al);
                    }
                }
            }
            self.assets.list_files().into_iter().find(|rel| {
                let lower = rel.to_ascii_lowercase();
                let stripped = lower.strip_prefix("assets/").unwrap_or(&lower);
                if !stripped.starts_with("voice/") {
                    return false;
                }
                let fname = stripped.rsplit('/').next().unwrap_or("");
                let is_audio = fname.ends_with(".ogg")
                    || fname.ends_with(".mp3")
                    || fname.ends_with(".wav")
                    || fname.ends_with(".m4a")
                    || fname.ends_with(".flac");
                if !is_audio {
                    return false;
                }
                prefixes.iter().any(|p| {
                    fname.starts_with(&format!("{p}_")) || fname.starts_with(&format!("{p}."))
                })
            })
        });
        let Some(found) = found else {
            return false;
        };
        self.audio
            .play_from_store(
                self.assets.as_ref(),
                AudioChannel::Voice,
                &found,
                false,
                0.0,
                0.0,
                char_scale,
            )
            .is_ok()
    }

    fn enter_gallery(&mut self) {
        if !self.ui.gallery.unlocked {
            self.show_toast("通关 True End 后解锁鉴赏档案");
            return;
        }
        if self.ui.screen != ActiveScreen::Gallery {
            self.saved_menu_bgm = self.current_music_spec.clone();
            self.saved_menu_bgm_pos = self.audio.music_position_secs();
        }
        self.ui.gallery.viewer_kind = None;
        self.ui.gallery.viewer_ui_hidden = false;
        self.gallery_media_started = false;
        self.ui.screen = ActiveScreen::Gallery;
        self.backfill_seen_gallery_if_needed();
        self.refresh_gallery_catalog();
        self.sync_main_menu_bgm();
    }

    fn leave_gallery(&mut self) {
        self.gallery_close_viewer();
        let gallery_used_music = self.ui.gallery.music_playing || self.ui.gallery.music_track.is_some();
        if gallery_used_music {
            self.audio.stop(AudioChannel::Music, 0.25);
            self.ui.gallery.music_playing = false;
            self.ui.gallery.music_track = None;
            self.audio.set_music_track_gain(1.0);
            if self.ui.in_game {
                if let Some(ref bgm) = self.saved_menu_bgm.clone() {
                    let spec = if self.saved_menu_bgm_pos > 0.1 {
                        format!("<from {:.2}>{bgm}", self.saved_menu_bgm_pos)
                    } else {
                        bgm.clone()
                    };
                    let _ = self.audio.play_from_store(
                        self.assets.as_ref(),
                        AudioChannel::Music,
                        &spec,
                        true,
                        0.3,
                        0.2,
                        1.0,
                    );
                }
            }
        }
        self.gallery_media_started = false;
        self.audio.set_video_gain_scale(1.0);
        self.ui.confirm = None;
        self.ui.screen = if self.ui.in_game {
            ActiveScreen::Dialogue
        } else {
            ActiveScreen::MainMenu
        };
        self.sync_main_menu_bgm();
    }

    fn gallery_play_music_at(&mut self, track_idx: usize, mix_idx: usize, from_secs: f64) {
        if track_idx >= self.ui.gallery.catalog.music.len() {
            return;
        }
        self.gallery_media_started = true;
        if self.main_menu_bgm_active {
            self.main_menu_bgm_active = false;
            if self.current_music_spec.as_deref() == self.main_menu_bgm_path.as_deref() {
                self.current_music_spec = None;
            }
        }
        let prev_track = self.ui.gallery.music_track;
        self.ui.gallery.music_track = Some(track_idx);
        let mix_count = self.ui.gallery.catalog.music[track_idx].mixes.len();
        self.ui.gallery.music_mix = if mix_count > 0 {
            mix_idx.min(mix_count - 1)
        } else {
            0
        };
        let Some((path, _label, dur)) = self.ui.gallery.active_music_path_and_label() else {
            return;
        };
        let spec = if from_secs > 0.05 {
            format!("<from {:.2}>{path}", from_secs)
        } else {
            path
        };
        let fade_in = if prev_track == Some(track_idx) && from_secs > 0.05 {
            0.05
        } else {
            0.12
        };
        if self
            .audio
            .play_from_store(
                self.assets.as_ref(),
                AudioChannel::Music,
                &spec,
                false,
                fade_in,
                0.08,
                self.ui.gallery.music_volume,
            )
            .is_ok()
        {
            self.audio.set_music_track_gain(self.ui.gallery.music_volume);
            self.ui.gallery.music_playing = true;
            self.ui.gallery.music_position = from_secs as f32;
            let actual_dur = self.audio.music_duration_secs() as f32;
            self.ui.gallery.music_duration = if actual_dur > 0.1 { actual_dur } else { dur };
        }
    }

    fn gallery_next_music(&mut self, delta: i32) {
        let list = self.ui.gallery.filtered_music_indices();
        if list.is_empty() {
            return;
        }
        let next_idx = if self.ui.gallery.music_shuffle && list.len() > 1 {
            self.gallery_music_rng = self
                .gallery_music_rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let cur = self.ui.gallery.music_track;
            let mut pick = ((self.gallery_music_rng >> 33) as usize) % list.len();
            if Some(list[pick]) == cur {
                pick = (pick + 1) % list.len();
            }
            list[pick]
        } else if let Some(cur) = self.ui.gallery.music_track {
            let pos = list.iter().position(|&i| i == cur).unwrap_or(0);
            let len = list.len() as i32;
            let target = (pos as i32 + delta).rem_euclid(len) as usize;
            list[target]
        } else {
            list[0]
        };
        self.gallery_play_music_at(next_idx, 0, 0.0);
    }

    fn gallery_open_film(&mut self, idx: usize) {
        let Some(film) = self.ui.gallery.catalog.films.get(idx).cloned() else {
            return;
        };
        let Some(full) = self.assets.resolve_disk_path(&film.path) else {
            self.show_toast("未找到影片文件");
            return;
        };
        // 播放影片时停止主菜单 BGM 或暂停鉴赏音乐，避免双音频冲突（对齐 beginGalleryPlayback）
        self.gallery_media_started = true;
        if self.main_menu_bgm_active {
            self.main_menu_bgm_active = false;
            if self.current_music_spec.as_deref() == self.main_menu_bgm_path.as_deref() {
                self.current_music_spec = None;
            }
            self.audio.stop(AudioChannel::Music, 0.25);
        }
        if self.ui.gallery.music_playing {
            self.audio.pause_music();
            self.ui.gallery.music_playing = false;
        }
        self.ui.gallery.viewer_kind = Some("film".into());
        self.ui.gallery.viewer_index = idx;
        self.ui.gallery.viewer_ui_hidden = false;
        self.ui.gallery.film_playing = true;
        self.ui.gallery.film_position = 0.0;
        self.ui.gallery.film_duration = film.duration;
        self.gallery_film_active = true;
        self.audio.set_video_gain_scale(self.ui.gallery.film_volume);
        self.pending_events.push(UiEvent::PlayVideo {
            path: full.to_string_lossy().into_owned(),
            looping: self.ui.gallery.film_repeat,
        });
    }

    fn gallery_close_viewer(&mut self) {
        let was_film = self.ui.gallery.viewer_kind.as_deref() == Some("film");
        self.ui.gallery.viewer_kind = None;
        self.ui.gallery.viewer_ui_hidden = false;
        self.ui.gallery.viewer_zoom = 1.0;
        self.ui.gallery.viewer_pan = [0.0, 0.0];
        if was_film || self.gallery_film_active {
            self.gallery_film_active = false;
            self.ui.gallery.film_playing = false;
            self.ui.gallery.film_position = 0.0;
            self.audio.set_video_gain_scale(1.0);
            self.pending_events.push(UiEvent::StopVideo);
        }
    }

    fn return_to_main_menu_clean(&mut self, toast: Option<&str>) {
        self.ui.confirm = None;
        self.ui.in_game = false;
        self.ui.screen = ActiveScreen::MainMenu;
        self.ui.return_screen = ActiveScreen::MainMenu;
        self.release_save_thumbnails();
        self.ui.choices.clear();
        self.ui.dialogue.hidden = false;
        self.ui.dialogue.scene_zoom_indicator_visible = false;
        self.ui.dialogue.scene_zoom_indicator_timer = 0.0;
        self.ui.dialogue.web_text = None;
        self.ui.dialogue.web_text_preset = None;
        self.ui.dialogue.web_text_elapsed = 0.0;
        self.scene.snap_camera_reset();
        self.ui.video_playing = false;
        self.ui.video_skip_hint = None;
        self.video_skip_arm_timer = 0.0;
        self.gallery_film_active = false;
        self.dialogue_shake_armed = false;
        self.waiting_transition = false;
        self.waiting_canvas = false;
        self.waiting_overlay_close = false;
        self.pending_scene_transition = false;
        self.pending_hide_transition = false;
        self.pending_post_transition_pause = None;
        self.clear_sks_line_timers();
        self.toggle_skip_mode = false;
        self.hold_skip_mode = false;
        self.stop_auto_mode();
        self.sync_skip_mode();
        self.scene.finish_transition();
        self.scene.clear_in_game_effects();
        self.reset_extended_in_game_state();
        self.sync_script_canvas_view();
        self.pending_events.push(UiEvent::StopVideo);
        self.pending_events.push(UiEvent::StopCinematicVideo);
        self.pending_events.push(UiEvent::StopAnimeVideo);
        self.current_music_spec = None;
        self.active_looping_sounds.clear();
        self.main_menu_bgm_active = false;
        self.gallery_media_started = false;
        if self.project_config.uses_pixel_ui() {
            self.external_loading_blocking = true;
        }
        self.audio.set_music_track_gain(1.0);
        self.audio.set_video_gain_scale(1.0);
        self.audio.stop(AudioChannel::Voice, 0.0);
        self.audio.stop(AudioChannel::Sound, 0.2);
        if self.main_menu_bgm_path.is_none()
            || self.external_loading_blocking
            || self.ui.is_splash_blocking()
        {
            self.audio.stop(AudioChannel::Music, 0.3);
        }
        self.sync_unlock_and_theme_state();
        self.refresh_has_continue_save();
        self.refresh_main_menu_copyright();
        self.sync_main_menu_bgm();
        if !self.external_loading_blocking && !self.ui.is_splash_blocking() {
            self.play_main_menu_enter_sound();
        }
        self.flush_persistent();
        self.append_file_log("SCREEN", "return_to_main_menu");
        if let Some(msg) = toast {
            self.show_toast(msg);
        }
    }

    pub fn dispatch(&mut self, cmd: UiCommand, screenshot_png: Option<&[u8]>) {
        match cmd {
            UiCommand::StartGame => self.start_new_game(),
            UiCommand::ContinueGame => {
                let latest = save::find_latest_save_slot(self.save_storage.as_ref());
                if let Some(ref latest_slot) = latest {
                    let latest_in_next = self
                        .project_config
                        .chapter_continuations
                        .iter()
                        .any(|rule| self.save_slot_matches_next_prefixes(latest_slot, rule));
                    if latest_in_next {
                        let _ = self.load_from_slot(latest_slot);
                        return;
                    }
                }
                if let Some(rule) = self.pending_chapter_continuation().cloned() {
                    if !rule.started_flag.trim().is_empty() {
                        self.persistent
                            .data
                            .insert(rule.started_flag.clone(), Value::Bool(true));
                        self.flush_persistent();
                    }
                    self.start_from_label(Some(rule.start_label));
                    self.refresh_has_continue_save();
                    return;
                }
                if let Some(latest_slot) = latest {
                    let _ = self.load_from_slot(&latest_slot);
                } else {
                    self.start_new_game();
                }
            }
            UiCommand::Advance => self.handle_advance(),
            UiCommand::Rollback => self.handle_rollback(),
            UiCommand::Choose(idx) => self.handle_choice(idx),
            UiCommand::ToggleAuto => {
                if self.ui.dialogue.auto_mode {
                    self.stop_auto_mode();
                    let msg = self.localized_quick_toast("auto_off");
                    self.show_toast(msg);
                } else if self.can_start_auto_mode() {
                    self.ui.dialogue.auto_mode = true;
                    self.ui.settings.auto_forward_enabled = true;
                    self.auto_timer = 0.0;
                    self.set_dialogue_hidden(false);
                    self.toggle_skip_mode = false;
                    self.hold_skip_mode = false;
                    self.sync_skip_mode();
                    let msg = self.localized_quick_toast("auto_on");
                    self.show_toast(msg);
                }
            }
            UiCommand::ToggleSkip => {
                self.toggle_skip_mode = !self.toggle_skip_mode;
                self.sync_skip_mode();
                self.skip_timer = 0.0;
                if self.is_skipping() {
                    self.stop_auto_mode();
                    if !self.ui.dialogue.typewriter_done {
                        self.reveal_all_text();
                    }
                    let msg = self.localized_quick_toast("skip_on");
                    self.show_toast(msg);
                } else {
                    let msg = self.localized_quick_toast("skip_off");
                    self.show_toast(msg);
                }
            }
            UiCommand::SetHoldSkip(active) => {
                if self.hold_skip_mode != active {
                    self.hold_skip_mode = active;
                    if active {
                        self.stop_auto_mode();
                        self.skip_timer = 0.06; // 按下立刻响应，无需等完整节拍
                        if !self.ui.dialogue.typewriter_done {
                            self.reveal_all_text();
                        }
                    } else {
                        // 松开 Ctrl/Command 时同步退出可能同时开启的快进，对齐原版行为
                        self.toggle_skip_mode = false;
                    }
                    self.sync_skip_mode();
                }
            }
            UiCommand::JumpToNextChoice => {
                self.jump_to_next_choice();
            }
            UiCommand::ToggleHideUi => {
                let next = !self.ui.dialogue.hidden;
                self.set_dialogue_hidden(next);
                if !self.ui.dialogue.hidden {
                    let msg = self.localized_quick_toast("hide_ui_off");
                    self.show_toast(msg);
                } else {
                    let msg = self.localized_quick_toast("hide_ui_on");
                    self.show_toast(msg);
                }
            }
            UiCommand::ExitHiddenUi => {
                self.exit_hidden_ui();
            }
            UiCommand::HiddenUiScroll { x, y, delta_y } => {
                self.handle_hidden_ui_scroll(x, y, delta_y);
            }
            UiCommand::HiddenUiPinch {
                x,
                y,
                scale_factor,
                pan_dx,
                pan_dy,
            } => {
                self.handle_hidden_ui_pinch(x, y, scale_factor, pan_dx, pan_dy);
            }
            UiCommand::HiddenUiDrag { dx, dy } => {
                self.handle_hidden_ui_drag(dx, dy);
            }
            UiCommand::HiddenUiFling { vx, vy } => {
                self.handle_hidden_ui_fling(vx, vy);
            }
            UiCommand::HiddenUiCancelFling => {
                self.cancel_hidden_ui_fling();
            }
            UiCommand::QuickSave => {
                if !self.ui.in_game {
                    let msg = self.localized_quick_toast("quick_save_fail");
                    self.show_toast(msg);
                } else if self.save_to_slot("quick-1", screenshot_png).is_ok() {
                    let msg = self.localized_quick_toast("quick_save_ok");
                    self.show_toast(msg);
                } else {
                    let msg = self.localized_quick_toast("quick_save_fail");
                    self.show_toast(msg);
                }
            }
            UiCommand::QuickLoad => {
                if !save::save_slot_exists(self.save_storage.as_ref(), "quick-1") {
                    let msg = self.localized_quick_toast("quick_load_empty");
                    self.show_toast(msg);
                } else if self.load_from_slot("quick-1").is_ok() {
                    let msg = self.localized_quick_toast("quick_load_ok");
                    self.show_toast(msg);
                } else {
                    let msg = self.localized_quick_toast("quick_load_fail");
                    self.show_toast(msg);
                }
            }
            UiCommand::OpenScreen(target) => {
                // 切换打开新浮层屏时清空残留 toast，防止跨页压住标题栏
                self.ui.toast = None;
                if matches!(
                    self.ui.screen,
                    ActiveScreen::MainMenu | ActiveScreen::Dialogue
                ) {
                    self.ui.return_screen = self.ui.screen;
                }
                if target != ActiveScreen::Dialogue {
                    self.set_dialogue_hidden(false);
                    self.toggle_skip_mode = false;
                    self.stop_auto_mode();
                    self.sync_skip_mode();
                }
                if target == ActiveScreen::Gallery {
                    self.release_save_thumbnails();
                    self.enter_gallery();
                } else {
                    if self.ui.screen == ActiveScreen::Gallery {
                        self.leave_gallery();
                    }
                    self.ui.screen = target;
                    if matches!(target, ActiveScreen::Save | ActiveScreen::Load) {
                        self.refresh_save_slots();
                    } else {
                        self.release_save_thumbnails();
                    }
                    if target == ActiveScreen::History {
                        self.refresh_history_time_labels();
                    }
                    if target == ActiveScreen::Flowchart {
                        self.sync_flowchart_unlocks();
                        self.ui.custom.insert(
                            "flowchart_chapter".into(),
                            self.ui.flowchart.chapter_label().to_string(),
                        );
                    }
                }
                self.append_file_log("SCREEN", &format!("open -> {}", self.ui.screen.as_str()));
            }
            UiCommand::CloseOverlay => {
                if self.ui.confirm.is_some() {
                    self.ui.confirm = None;
                } else if self.ui.screen == ActiveScreen::MainMenu
                    && self.scene.active_canvas.is_some()
                {
                    let prev_id = self.scene.active_canvas.as_ref().map(|c| c.id.clone());
                    self.scene.clear_script_canvas();
                    self.clear_script_canvas_custom_params(prev_id.as_deref());
                    self.sync_script_canvas_view();
                } else if self.ui.screen == ActiveScreen::Gallery {
                    if self.ui.gallery.viewer_kind.is_some() {
                        self.gallery_close_viewer();
                    } else {
                        self.leave_gallery();
                    }
                } else {
                    self.ui.screen = if self.ui.in_game {
                        ActiveScreen::Dialogue
                    } else {
                        ActiveScreen::MainMenu
                    };
                    self.release_save_thumbnails();
                    if self.waiting_overlay_close && self.ui.screen == ActiveScreen::Dialogue {
                        self.waiting_overlay_close = false;
                        self.step_until_wait();
                    }
                }
            }
            UiCommand::RequestReturnToTitle => {
                self.open_confirm(
                    "返回标题",
                    "确定要返回主菜单吗？",
                    "未保存的当前阅读进度将会丢失。",
                    "return_to_title_now",
                );
            }
            UiCommand::ReturnToTitle => {
                self.return_to_main_menu_clean(None);
            }
            UiCommand::RequestQuit => {
                let msg = if !self.ui.game_title.trim().is_empty() {
                    format!("确定要退出《{}》吗？", self.ui.game_title.trim())
                } else {
                    "确定要退出游戏吗？".into()
                };
                self.open_confirm(
                    "退出程序",
                    msg,
                    "未保存的当前进度将会丢失。",
                    "quit_game_now",
                );
            }
            UiCommand::QuitGame => {
                if self.persistent_dirty {
                    self.flush_persistent_settings();
                } else {
                    let _ = self.persistent.save(self.save_storage.as_ref());
                }
                self.pending_events.push(UiEvent::QuitRequested);
            }
            UiCommand::ConfirmAccept => {
                if let Some(modal) = self.ui.confirm.take() {
                    if let Some(sub) = parse_ui_action(&modal.confirm_action) {
                        self.dispatch(sub, screenshot_png);
                    }
                }
            }
            UiCommand::ConfirmCancel => {
                self.ui.confirm = None;
            }
            UiCommand::SaveSlot(slot_id) => {
                if self.persistent.locked_slots.contains(&slot_id) {
                    self.show_toast(&format!("档位 {slot_id} 已锁定，无法覆盖"));
                } else if self.ui.in_game {
                    if self.save_to_slot(&slot_id, screenshot_png).is_ok() {
                        self.refresh_save_slots_for_current_screen();
                        self.show_toast(&format!("已保存到档位 {slot_id}"));
                    }
                } else {
                    self.show_toast("请先进入游戏再存档");
                }
            }
            UiCommand::LoadSlot(slot_id) => {
                if self.load_from_slot(&slot_id).is_ok() {
                    self.show_toast(&format!("已读取档位 {slot_id}"));
                } else {
                    self.show_toast("该档位为空或无法读取");
                }
            }
            UiCommand::ClickSaveSlot(slot_id) => {
                let slot_name = self
                    .ui
                    .save_slots
                    .iter()
                    .find(|s| s.slot_id == slot_id && s.exists)
                    .map(|s| s.save_name.clone())
                    .filter(|s| !s.trim().is_empty());
                if self.ui.screen == ActiveScreen::Save {
                    if self.persistent.locked_slots.contains(&slot_id) {
                        self.show_toast(&format!("档位 {slot_id} 已锁定，无法覆盖"));
                    } else if self.ui.in_game {
                        if self.slot_exists(&slot_id) {
                            let msg = match slot_name {
                                Some(name) => format!("确定要覆盖档位 {slot_id}「{name}」吗？"),
                                None => format!("确定要覆盖档位 {slot_id} 的存档吗？"),
                            };
                            self.open_confirm(
                                "覆盖存档",
                                msg,
                                "原存档记录将被当前阅读进度替换。",
                                format!("save_slot:{slot_id}"),
                            );
                        } else if self.save_to_slot(&slot_id, screenshot_png).is_ok() {
                            self.refresh_save_slots_for_current_screen();
                            self.show_toast(&format!("已保存到档位 {slot_id}"));
                        }
                    } else {
                        self.show_toast("请先进入游戏再存档");
                    }
                } else if self.slot_exists(&slot_id) {
                    let msg = match slot_name {
                        Some(name) => format!("确定要读取档位 {slot_id}「{name}」吗？"),
                        None => format!("确定要读取档位 {slot_id} 的存档吗？"),
                    };
                    let detail = if self.ui.in_game {
                        "当前未保存的阅读进度将被替换。"
                    } else {
                        "将载入该存档记录的剧情进度。"
                    };
                    self.open_confirm(
                        "读取存档",
                        msg,
                        detail,
                        format!("load_slot:{slot_id}"),
                    );
                } else {
                    self.show_toast("该档位为空");
                }
            }
            UiCommand::ToggleLockSlot(slot_id) => {
                if self.persistent.locked_slots.remove(&slot_id) {
                    self.flush_persistent();
                    self.refresh_save_slots_for_current_screen();
                    self.show_toast(&format!("已解除档位 {slot_id} 锁定"));
                } else if self.slot_exists(&slot_id) {
                    self.persistent.locked_slots.insert(slot_id.clone());
                    self.flush_persistent();
                    self.refresh_save_slots_for_current_screen();
                    self.show_toast(&format!("已锁定档位 {slot_id}"));
                } else {
                    self.show_toast("空档位无法锁定");
                }
            }
            UiCommand::MoveSaveSlot { slot_id, dir } => {
                let Some((page_str, idx_str)) = slot_id.split_once('-') else {
                    return;
                };
                let (Ok(page), Ok(idx)) = (page_str.parse::<usize>(), idx_str.parse::<usize>()) else {
                    return;
                };
                let (cols, per_page) = if self.project_config.uses_pixel_ui() {
                    (3usize, extended::EXTENDED_SLOTS_PER_PAGE)
                } else if let Some(n) = self.project_config.save_slots_per_page {
                    let per_page = n.clamp(1, 30);
                    let cols = if per_page <= 6 { 3usize } else { 4usize };
                    (cols, per_page)
                } else if self.ui.is_sks_project {
                    (4usize, 24usize)
                } else {
                    (3usize, 6usize)
                };
                let rows = (per_page / cols).max(1);
                if idx == 0 || idx > per_page {
                    return;
                }
                let zero = idx - 1;
                let row = zero / cols;
                let col = zero % cols;
                let (target_row, target_col) = match dir.as_str() {
                    "up" => {
                        if row == 0 {
                            self.show_toast("已在最顶行，无法上移");
                            return;
                        }
                        (row - 1, col)
                    }
                    "down" => {
                        if row + 1 >= rows {
                            self.show_toast("已在最底行，无法下移");
                            return;
                        }
                        (row + 1, col)
                    }
                    "left" => {
                        if col == 0 {
                            self.show_toast("已在最左侧，无法左移");
                            return;
                        }
                        (row, col - 1)
                    }
                    "right" => {
                        if col + 1 >= cols {
                            self.show_toast("已在最右侧，无法右移");
                            return;
                        }
                        (row, col + 1)
                    }
                    _ => return,
                };
                let target_idx = target_row * cols + target_col + 1;
                let target_slot_id = format!("{page}-{target_idx}");
                if self.persistent.locked_slots.contains(&slot_id) {
                    self.show_toast("该档位已锁定，无法移动");
                    return;
                }
                if self.persistent.locked_slots.contains(&target_slot_id) {
                    self.show_toast("目标档位已锁定，无法互换");
                    return;
                }
                if !self.slot_exists(&slot_id) {
                    self.show_toast("空档位无法移动");
                    return;
                }
                if save::swap_save_slots(self.save_storage.as_ref(), &slot_id, &target_slot_id)
                    .is_ok()
                {
                    let lock_a = self.persistent.locked_slots.remove(&slot_id);
                    let lock_b = self.persistent.locked_slots.remove(&target_slot_id);
                    if lock_a {
                        self.persistent.locked_slots.insert(target_slot_id.clone());
                    }
                    if lock_b {
                        self.persistent.locked_slots.insert(slot_id.clone());
                    }
                    self.invalidate_slot_cache(&slot_id);
                    self.invalidate_slot_cache(&target_slot_id);
                    self.flush_persistent();
                    self.refresh_save_slots_for_current_screen();
                    self.show_toast(&format!("已将档位 {slot_id} 移至 {target_slot_id}"));
                } else {
                    self.show_toast("移动存档失败");
                }
            }
            UiCommand::RequestDeleteSlot(slot_id) => {
                if self.persistent.locked_slots.contains(&slot_id) {
                    self.show_toast("该档位已锁定，请先解锁后再删除");
                    return;
                }
                if !self.slot_exists(&slot_id) {
                    self.show_toast("该档位为空");
                    return;
                }
                let slot_name = self
                    .ui
                    .save_slots
                    .iter()
                    .find(|s| s.slot_id == slot_id && s.exists)
                    .map(|s| s.save_name.clone())
                    .filter(|s| !s.trim().is_empty());
                let msg = match slot_name {
                    Some(name) => format!("确定要删除档位 {slot_id}「{name}」吗？"),
                    None => format!("确定要删除档位 {slot_id} 的存档吗？"),
                };
                self.open_confirm(
                    "删除存档",
                    msg,
                    "删除后该存档数据将被清空且无法恢复。",
                    format!("delete_slot:{slot_id}"),
                );
            }
            UiCommand::DeleteSlot(slot_id) => {
                if self.persistent.locked_slots.contains(&slot_id) {
                    self.show_toast("该档位已锁定，无法删除");
                    return;
                }
                let deleted = save::delete_save_slot(self.save_storage.as_ref(), &slot_id)
                    .unwrap_or(false);
                self.persistent.locked_slots.remove(&slot_id);
                self.invalidate_slot_cache(&slot_id);
                self.flush_persistent();
                self.refresh_has_continue_save();
                self.refresh_save_slots_for_current_screen();
                if deleted {
                    self.show_toast(&format!("已删除档位 {slot_id}"));
                }
            }
            UiCommand::SetSavePage(page) => {
                if self.project_config.uses_pixel_ui() {
                    let p = page.clamp(1, extended::EXTENDED_MAX_NUMBERED_PAGES);
                    self.ui.save_page = p;
                    if let Some(ext) = self.ui.extended.as_mut() {
                        ext.save_page_tab = p.to_string();
                    }
                } else {
                    self.ui.save_page = page.clamp(1, 10);
                }
                // 翻页前清理上一页缓存的缩略图，避免多页 PNG 在内存中持续累积
                self.save_slot_cache.clear();
                self.refresh_save_slots_for_current_screen();
            }
            UiCommand::SavePageDelta(delta) => {
                if self.project_config.uses_pixel_ui() {
                    let next = (self.ui.save_page as i32 + delta)
                        .clamp(1, extended::EXTENDED_MAX_NUMBERED_PAGES as i32)
                        as usize;
                    self.ui.save_page = next;
                    if let Some(ext) = self.ui.extended.as_mut() {
                        ext.save_page_tab = next.to_string();
                    }
                } else {
                    let next = (self.ui.save_page as i32 + delta).clamp(1, 10) as usize;
                    self.ui.save_page = next;
                }
                self.save_slot_cache.clear();
                self.refresh_save_slots_for_current_screen();
            }
            UiCommand::RequestHistoryJump(idx) => {
                let jumpable = self
                    .history_snapshots
                    .get(idx)
                    .and_then(|s| s.as_ref())
                    .is_some()
                    && self
                        .ui
                        .history
                        .get(idx)
                        .map(|h| h.can_jump)
                        .unwrap_or(false);
                if jumpable {
                    self.open_confirm(
                        "跳转记录",
                        "确定要跳转到这句对话吗？",
                        "当前进度将回退到该条历史记录所在位置。",
                        format!("history_jump_now:{idx}"),
                    );
                } else {
                    self.show_toast("这条历史记录已经不能跳转。");
                }
            }
            UiCommand::HistoryJump(idx) => {
                self.ui.confirm = None;
                if let Some(snap) = self.history_snapshots.get(idx).and_then(|s| s.clone()) {
                    self.truncate_history_to(idx + 1);
                    let mut rebuilt: Vec<RollbackSnapshot> = self.history_snapshots[..idx]
                        .iter()
                        .flatten()
                        .cloned()
                        .collect();
                    if rebuilt.len() > MAX_ROLLBACK {
                        let excess = rebuilt.len() - MAX_ROLLBACK;
                        rebuilt.drain(..excess);
                    }
                    self.rollback_stack = rebuilt;
                    self.restore_rollback_snapshot(snap);
                    self.ui.screen = ActiveScreen::Dialogue;
                    self.show_toast("已回跳至所选历史对白");
                } else {
                    self.show_toast("这条历史记录已经不能跳转。");
                }
            }
            UiCommand::SetHistoryFilter(filter) => {
                self.ui.history_filter = if filter.trim() == "dialogue" {
                    "dialogue".into()
                } else {
                    "all".into()
                };
            }
            UiCommand::ReplayTypewriterPreview => {
                self.ui.preview_replay_seq = self.ui.preview_replay_seq.wrapping_add(1);
                self.play_ui_sound(UiSoundKind::Button);
            }
            UiCommand::PreviewClockShift => {
                if self.ui.screen == ActiveScreen::MainMenu {
                    self.clear_script_canvas_custom_params(Some("builtin.clock_shift"));
                    self.ui
                        .custom
                        .insert("canvas.builtin.clock_shift.from".into(), "23:59:58".into());
                    self.ui
                        .custom
                        .insert("canvas.builtin.clock_shift.pre".into(), "23:59:59".into());
                    self.ui
                        .custom
                        .insert("canvas.builtin.clock_shift.to".into(), "00:00:00".into());
                    self.scene
                        .start_script_canvas("builtin.clock_shift", 3.8, false, true);
                    self.sync_script_canvas_view();
                }
            }
            UiCommand::ToggleMainMenuTheme => {
                if self.project_config.lock_light_mode {
                    self.ui.main_menu_theme_light = true;
                } else if self.ui.main_menu_theme_unlocked {
                    self.ui.main_menu_theme_light = !self.ui.main_menu_theme_light;
                    let theme_str = if self.ui.main_menu_theme_light {
                        "light"
                    } else {
                        "dark"
                    };
                    let theme_key = self.main_menu_theme_key().to_string();
                    self.persistent
                        .data
                        .insert(theme_key, Value::Str(theme_str.into()));
                    self.flush_persistent();
                }
            }
            UiCommand::ReplayVoice(path) => {
                let _ = self.audio.play_from_store(
                    self.assets.as_ref(),
                    AudioChannel::Voice,
                    &path,
                    false,
                    0.0,
                    0.0,
                    1.0,
                );
            }
            UiCommand::SetSettingsTab(tab) => {
                self.ui.settings.settings_tab = tab;
            }
            UiCommand::SetHelpTab(tab) => {
                self.ui.settings.help_tab = tab;
            }
            UiCommand::SetMouseWheelMode(mode) => {
                self.ui.settings.mouse_wheel_mode = if mode == "rollback" {
                    "rollback".into()
                } else {
                    "history".into()
                };
                self.persist_settings();
            }
            UiCommand::RequestResetSettings => {
                self.open_confirm(
                    "恢复默认",
                    "确定要将全部设置恢复为初始默认值吗？",
                    "所有滑块与开关将重置为默认参数并立即生效。",
                    "reset_settings_now",
                );
                // 保持旧版 `custom.confirm_title` 键向后兼容
                self.ui
                    .custom
                    .insert("confirm_title".into(), "恢复默认设置".into());
            }
            UiCommand::ResetSettings => {
                self.ui.confirm = None;
                let active_backend = self.ui.settings.active_backend_name.clone();
                let supported = self.ui.settings.supported_backends.clone();
                let tab = self.ui.settings.settings_tab.clone();
                let help_tab = self.ui.settings.help_tab.clone();
                let backend = self.ui.settings.graphics_backend;
                let default_lang = self.ui.settings.default_script_language.clone();
                self.ui.settings = SettingsState {
                    active_backend_name: active_backend,
                    supported_backends: supported,
                    settings_tab: tab,
                    help_tab,
                    graphics_backend: backend,
                    script_language: default_lang.clone(),
                    default_script_language: default_lang,
                    ..SettingsState::default()
                };
                if let Some(default_bgm) = self.project_config.default_bgm_volume {
                    self.ui.settings.music_volume = default_bgm.clamp(0.0, 1.0);
                }
                self.ui.main_menu_theme_light = true;
                if self.project_config.gallery_unlock.unlock_flag.is_none()
                    || self.ui.main_menu_theme_unlocked
                {
                    let theme_key = self.main_menu_theme_key().to_string();
                    self.persistent
                        .data
                        .insert(theme_key, Value::Str("light".into()));
                }
                self.scene.mouse_parallax_enabled = self.ui.settings.mouse_parallax;
                self.ui.dialogue.auto_mode = self.ui.settings.auto_forward_enabled;
                self.pending_events
                    .push(UiEvent::ToggleFullscreen(self.ui.settings.fullscreen));
                self.pending_events
                    .push(UiEvent::SetAspectRatio(self.ui.settings.aspect_ratio.clone()));
                self.sync_audio_volumes();
                self.sync_dev_log_file_path();
                self.persist_settings();
                self.show_toast("已恢复默认设置");
            }
            UiCommand::SetVolume { channel, value } => {
                let v = value.clamp(0.0, 1.0);
                match channel.as_str() {
                    "master" => self.ui.settings.master_volume = v,
                    "music" => self.ui.settings.music_volume = v,
                    "sound" => self.ui.settings.sound_volume = v,
                    "voice" => self.ui.settings.voice_volume = v,
                    _ => {}
                }
                self.sync_audio_volumes();
                self.mark_persistent_dirty();
            }
            UiCommand::SetTextCps(v) => {
                // 对齐原版 10..=200（200 = 瞬间，兼容旧档 0 = 瞬间）
                let stepped = if v <= 0.5 {
                    0.0
                } else {
                    ((v.clamp(10.0, 200.0) / 5.0).round() * 5.0).clamp(10.0, 200.0)
                };
                self.ui.settings.text_cps = stepped;
                self.mark_persistent_dirty();
            }
            UiCommand::SetDialogOpacity(v) => {
                self.ui.settings.dialog_opacity = v.clamp(0.3, 1.0);
                self.mark_persistent_dirty();
            }
            UiCommand::SetPunctuationPause(enabled) => {
                self.ui.settings.punctuation_pause = enabled;
                self.persist_settings();
            }
            UiCommand::SetAutoForwardEnabled(enabled) => {
                self.ui.settings.auto_forward_enabled = enabled;
                self.ui.dialogue.auto_mode = enabled;
                self.auto_timer = 0.0;
                if enabled {
                    self.toggle_skip_mode = false;
                    self.sync_skip_mode();
                }
                self.persist_settings();
            }
            UiCommand::SetAutoForwardTime(v) => {
                let clamped = v.clamp(0.5, 30.0);
                self.ui.settings.auto_forward_time = if clamped < 1.0 {
                    (clamped * 2.0).round() / 2.0
                } else {
                    clamped.round()
                };
                self.mark_persistent_dirty();
            }
            UiCommand::SetSkipAfterChoices(enabled) => {
                self.ui.settings.skip_after_choices = enabled;
                self.persist_settings();
            }
            UiCommand::SetFullscreen(fs) => {
                self.ui.settings.fullscreen = fs;
                self.pending_events.push(UiEvent::ToggleFullscreen(fs));
                self.persist_settings();
                self.append_file_log("SETTINGS", &format!("fullscreen = {fs}"));
            }
            UiCommand::SetSkipUnseen(skip) => {
                self.ui.settings.skip_unseen = skip;
                self.ui.settings.fast_forward_mode = if skip {
                    "force".into()
                } else {
                    "read".into()
                };
                self.persist_settings();
            }
            UiCommand::SetMouseParallax(enabled) => {
                self.ui.settings.mouse_parallax = enabled;
                self.scene.mouse_parallax_enabled = enabled;
                self.persist_settings();
            }
            UiCommand::SetDialogueBackground(show) => {
                self.ui.settings.dialogue_background = show;
                self.persist_settings();
            }
            UiCommand::SetTypewriterBlur(enabled) => {
                self.ui.settings.typewriter_blur = enabled;
                self.persist_settings();
            }
            UiCommand::SetVoiceSustain(enabled) => {
                self.ui.settings.voice_sustain = enabled;
                self.persist_settings();
            }
            UiCommand::SetWaitVoice(enabled) => {
                self.ui.settings.wait_voice = enabled;
                self.persist_settings();
            }
            UiCommand::SetAllMuted(muted) => {
                self.ui.settings.all_muted = muted;
                self.sync_audio_volumes();
                self.persist_settings();
            }
            UiCommand::SetScriptLanguage(lang) => {
                let norm = normalize_language_tag(&lang)
                    .unwrap_or("zhs")
                    .to_string();
                self.ui.settings.script_language = norm.clone();
                self.persist_settings();
                self.append_file_log("SETTINGS", &format!("script_language = {norm}"));
                let sks_chars: Vec<(String, String)> = self
                    .catalog
                    .sks_characters
                    .values()
                    .map(|c| (c.id.clone(), c.display_name.clone()))
                    .collect();
                for (id, raw_name) in sks_chars {
                    let loc = self.localize_text(&raw_name);
                    if let Some(def) = self.characters.get_mut(&id) {
                        def.display_name = loc;
                    }
                }
                self.refresh_active_sks_say_language();
                self.sync_extended_ui_state();
                self.refresh_gallery_catalog();
                self.rebuild_flowchart_graph();
                self.refresh_flowchart_view();
            }
            UiCommand::SetDialogueFont(font) => {
                self.ui.settings.dialogue_font = match font.trim() {
                    "chill_jinshu" | "song" => "chill_jinshu".into(),
                    _ => "source_han_sans".into(),
                };
                self.persist_settings();
            }
            UiCommand::SetMenuDisplayMode(mode) => {
                let norm = if mode.trim() == "windowed" {
                    "windowed"
                } else {
                    "fullscreen"
                };
                self.ui.settings.menu_display_mode = norm.into();
                if let Some(ext) = self.ui.extended.as_mut() {
                    ext.settings.menu_display_mode = norm.into();
                    self.persist_extended_settings();
                } else {
                    self.persist_settings();
                }
            }
            UiCommand::SetAspectRatio(ratio) => {
                let norm = match ratio.trim() {
                    "16:10" | "16_10" => "16:10".to_string(),
                    "5:4" | "5_4" => "5:4".to_string(),
                    _ => "16:9".to_string(),
                };
                self.ui.settings.aspect_ratio = norm.clone();
                self.pending_events.push(UiEvent::SetAspectRatio(norm.clone()));
                self.persist_settings();
                self.append_file_log("SETTINGS", &format!("aspect_ratio = {norm}"));
            }
            UiCommand::SetFastForwardMode(mode) => {
                let is_force = mode.trim() == "force";
                self.ui.settings.fast_forward_mode = if is_force {
                    "force".into()
                } else {
                    "read".into()
                };
                self.ui.settings.skip_unseen = is_force;
                self.persist_settings();
            }
            UiCommand::SetSpeakerAnimation(enabled) => {
                self.ui.settings.speaker_animation = enabled;
                self.persist_settings();
            }
            UiCommand::SetAutoHideQuickMenu(enabled) => {
                self.ui.settings.auto_hide_quick_menu = enabled;
                self.persist_settings();
            }
            UiCommand::SetMusicEnabled(enabled) => {
                self.ui.settings.music_enabled = enabled;
                self.sync_audio_volumes();
                self.persist_settings();
            }
            UiCommand::SetShowFps(enabled) => {
                self.ui.settings.show_fps = enabled;
                if let Some(ext) = self.ui.extended.as_mut() {
                    ext.settings.show_fps_overlay = enabled;
                    self.persist_extended_settings();
                } else {
                    self.persist_settings();
                }
            }
            UiCommand::SetFileLogging(enabled) => {
                let path = self.log_file_path();
                if enabled {
                    self.ui.settings.file_logging = true;
                    if let Some(ref path) = path {
                        self.write_file_log_line(
                            "LOG",
                            &format!("file_logging enabled -> {}", path.display()),
                        );
                        self.show_toast(&format!("已开启日志记录：{}", path.display()));
                    } else {
                        self.show_toast("已开启日志记录（当前存储模式不写入本地文件）");
                    }
                } else {
                    if self.ui.settings.file_logging {
                        self.write_file_log_line("LOG", "file_logging disabled");
                    }
                    self.ui.settings.file_logging = false;
                    self.show_toast("已关闭文件日志记录");
                }
                self.sync_dev_log_file_path();
                if let Some(ext) = self.ui.extended.as_mut() {
                    ext.settings.windows_file_log = self.ui.settings.file_logging;
                    self.persist_extended_settings();
                } else {
                    self.persist_settings();
                }
            }
            UiCommand::SetCharVoice { character, value } => {
                self.ui.settings.set_char_voice_volume(&character, value);
                self.mark_persistent_dirty();
            }
            UiCommand::PreviewCharVoice(character) => {
                self.preview_character_voice(&character);
            }
            UiCommand::FlowchartSetChapter(ch) | UiCommand::FlowchartSelectChapter(ch) => {
                self.select_flowchart_chapter(&ch);
            }
            UiCommand::FlowchartSelectNode(node_id) => {
                let raw = node_id.trim();
                let graph_key = Self::canonical_flowchart_graph_key(raw);
                if let Some(node) = self.flowchart_graph.find_node(&graph_key).cloned() {
                    let is_unlocked = self
                        .flowchart_graph
                        .is_node_unlocked(&node, &self.ui.flowchart.unlocked_nodes);
                    if !is_unlocked {
                        self.play_ui_sound(UiSoundKind::Cancel);
                        self.show_toast("尚未抵达该节点");
                        return;
                    }
                    self.ui.flowchart.selected_node_id = Some(node.id);
                    self.refresh_flowchart_view();
                } else {
                    self.play_ui_sound(UiSoundKind::Cancel);
                    self.show_toast("尚未抵达该节点");
                }
            }
            UiCommand::FlowchartJumpSelected => {
                if let Some(sel_id) = self.ui.flowchart.selected_node_id.clone() {
                    self.dispatch(UiCommand::FlowchartRequestJump(sel_id), screenshot_png);
                } else {
                    self.play_ui_sound(UiSoundKind::Cancel);
                    self.show_toast("尚未抵达该节点");
                }
            }
            UiCommand::FlowchartRequestJump(node_id) => {
                let raw = node_id.trim();
                let graph_key = Self::canonical_flowchart_graph_key(raw);
                if let Some(node) = self.flowchart_graph.find_node(&graph_key).cloned() {
                    let is_unlocked = self
                        .flowchart_graph
                        .is_node_unlocked(&node, &self.ui.flowchart.unlocked_nodes);
                    if !is_unlocked {
                        self.show_toast("尚未抵达该节点");
                        return;
                    }
                    let detail = if !node.code.is_empty() {
                        format!(
                            "节点编号 {}，将从该节点开端重新开始剧情进度。",
                            node.code
                        )
                    } else {
                        "将从该节点开端重新开始剧情进度。".to_string()
                    };
                    self.open_confirm(
                        "节点跳转",
                        format!("确定要从「{}」继续阅读吗？", node.display_name),
                        detail,
                        format!("flowchart_jump_now:{}", node.id),
                    );
                    return;
                }
                let resolved = self
                    .flowchart_node_mapping(raw)
                    .map(|(l, n)| (l.to_string(), n.to_string()))
                    .or_else(|| {
                        if self.labels.contains_key(raw) {
                            let s = raw.to_string();
                            Some((s.clone(), s))
                        } else {
                            None
                        }
                    });
                if let Some((label, name)) = resolved {
                    self.open_confirm(
                        "节点跳转",
                        format!("确定要从「{name}」继续阅读吗？"),
                        "将从该节点开端重新开始剧情进度。",
                        format!("flowchart_jump_now:{label}"),
                    );
                } else {
                    self.show_toast("未找到对应的剧情节点");
                }
            }
            UiCommand::FlowchartJumpNow(label) => {
                self.ui.confirm = None;
                let raw = label.trim();
                let graph_key = Self::canonical_flowchart_graph_key(raw);
                if let Some(node) = self.flowchart_graph.find_node(&graph_key).cloned() {
                    let slot_candidates = [
                        format!("auto_story_{}", node.id),
                        format!("auto_story_{}", node.target_label),
                    ];
                    for slot_id in slot_candidates {
                        if self.slot_exists(&slot_id) {
                            self.ui.choices.clear();
                            if self.load_from_slot(&slot_id).is_ok() {
                                self.ui.flowchart.chapter = node.chapter_id.clone();
                                self.unlock_and_autosave_flowchart_node(
                                    &node.id,
                                    self.pc.saturating_sub(1),
                                    false,
                                );
                                self.unlock_flowchart_for_label(&node.target_label);
                                return;
                            }
                        }
                    }
                    if self.labels.contains_key(&node.target_label) {
                        self.ui.flowchart.chapter = node.chapter_id.clone();
                        self.ui.flowchart.current_node_id = Some(node.id.clone());
                        self.start_from_label(Some(node.target_label.clone()));
                        if !self
                            .ui
                            .flowchart
                            .unlocked_nodes
                            .iter()
                            .any(|x| x == &node.id)
                        {
                            self.unlock_and_autosave_flowchart_node(
                                &node.id,
                                self.pc.saturating_sub(1),
                                false,
                            );
                        } else {
                            self.refresh_flowchart_view();
                        }
                        return;
                    }
                }
                let target = self
                    .flowchart_node_mapping(raw)
                    .map(|(l, _)| l.to_string())
                    .unwrap_or_else(|| raw.to_string());
                if self.labels.contains_key(&target) {
                    self.start_from_label(Some(target));
                } else {
                    self.append_file_log("ERROR", &format!("flowchart target missing: {target}"));
                    self.show_toast(&format!("目标节点 {target} 未找到"));
                }
            }
            UiCommand::FlowchartResetView => {
                self.ui.flowchart.reset_counter = self.ui.flowchart.reset_counter.wrapping_add(1);
                self.show_toast("已重置流程图视图");
            }
            UiCommand::RequestGraphicsBackend(choice) => {
                if choice == self.ui.settings.graphics_backend {
                    return;
                }
                let (msg, detail) = if self.ui.in_game {
                    (
                        format!(
                            "确定要将图形渲染后端切换为 {} 吗？当前未保存的进度将会丢失。",
                            choice.label()
                        ),
                        "游戏将立即重启以生效；若新后端启动异常，下次启动会自动回退。",
                    )
                } else {
                    (
                        format!(
                            "确定要将图形渲染后端切换为 {} 吗？",
                            choice.label()
                        ),
                        "游戏将立即重启以应用新后端；若新后端不兼容或启动异常，下次启动会自动回退。",
                    )
                };
                self.open_confirm(
                    "切换渲染后端",
                    msg,
                    detail,
                    format!("set_backend_now:{}", choice.slug()),
                );
            }
            UiCommand::SetGraphicsBackend(choice) => {
                self.ui.confirm = None;
                self.ui.settings.graphics_backend = choice;
                self.ui.settings.backend_restart_pending = true;
                self.pending_events
                    .push(UiEvent::RequestBackendSwitch(choice));
                self.show_toast(&format!("图形后端已切换为 {}，即将自动重启动生效", choice.label()));
            }
            UiCommand::SkipSplash => {
                if let Some(sp) = self.ui.splash.as_mut() {
                    if sp.phase == SplashPhase::Showing {
                        sp.phase = SplashPhase::FadingOut;
                        sp.elapsed = 0.0;
                        sp.fade_duration = STUDIO_SPLASH_SKIP_FADE_SECS;
                        sp.fade_start_alpha = sp.logo_alpha;
                    }
                }
            }
            UiCommand::SkipVideo => {
                if self.ui.video_playing {
                    if self.video_skip_arm_timer <= 0.0 && !self.is_skipping() {
                        self.video_skip_arm_timer = 2.6;
                        self.ui.video_skip_hint = Some("再次点击或按键跳过影片".into());
                    } else {
                        self.video_skip_arm_timer = 0.0;
                        self.ui.video_skip_hint = None;
                        self.ui.video_playing = false;
                        self.ui.screen = if self.ui.in_game {
                            ActiveScreen::Dialogue
                        } else {
                            ActiveScreen::MainMenu
                        };
                        self.pending_events.push(UiEvent::StopVideo);
                        if self.ui.in_game {
                            self.step_until_wait();
                        } else {
                            self.sync_main_menu_bgm();
                        }
                    }
                }
            }
            UiCommand::PlayOpVideo => {
                self.trigger_opening_video();
            }
            UiCommand::GallerySetTab(tab) => {
                if matches!(
                    tab.as_str(),
                    "characters" | "stickers" | "cgs" | "backgrounds" | "music" | "films"
                ) {
                    self.gallery_close_viewer();
                    self.ui.gallery.tab = tab;
                    self.sync_gallery_custom_fields();
                }
            }
            UiCommand::GallerySelectChar(id) => {
                let target = id.trim();
                let pos = self
                    .ui
                    .gallery
                    .catalog
                    .characters
                    .iter()
                    .position(|c| c.id == target)
                    .or_else(|| {
                        self.ui
                            .gallery
                            .catalog
                            .characters
                            .iter()
                            .position(|c| c.id.eq_ignore_ascii_case(target))
                    })
                    .or_else(|| {
                        self.ui
                            .gallery
                            .catalog
                            .characters
                            .iter()
                            .position(|c| c.title == target)
                    });
                if let Some(pos) = pos {
                    self.ui.gallery.char_pose = pos;
                    self.ui.gallery.char_outfit = 0;
                    self.ui.gallery.char_expression = self
                        .ui
                        .gallery
                        .catalog
                        .characters
                        .get(pos)
                        .map(|c| {
                            if c.expressions.is_empty() {
                                0
                            } else {
                                c.default_expression_index().min(c.expressions.len() - 1)
                            }
                        })
                        .unwrap_or(0);
                    self.ui.gallery.char_extras.clear();
                    self.ui.gallery.char_detail.clear();
                    self.sync_gallery_custom_fields();
                }
            }
            UiCommand::GallerySelectPose(pose_id) => {
                if let Some(pos) = self
                    .ui
                    .gallery
                    .active_character()
                    .and_then(|c| c.outfits.iter().position(|o| o.id == pose_id || o.title == pose_id))
                {
                    self.ui.gallery.char_outfit = pos;
                    self.sync_gallery_custom_fields();
                }
            }
            UiCommand::GallerySelectExpr(expr_id) => {
                if let Some(pos) = self.ui.gallery.active_character().and_then(|c| {
                    c.expressions
                        .iter()
                        .position(|e| e.id == expr_id || e.title == expr_id)
                }) {
                    self.ui.gallery.char_expression = pos;
                    self.sync_gallery_custom_fields();
                }
            }
            UiCommand::GalleryOpenSticker(idx) => {
                if idx < self.ui.gallery.catalog.stickers.len() {
                    self.ui.gallery.viewer_kind = Some("sticker".into());
                    self.ui.gallery.viewer_index = idx;
                    self.ui.gallery.viewer_variant = 0;
                    self.ui.gallery.viewer_ui_hidden = false;
                    self.ui.gallery.viewer_zoom = 1.0;
                    self.ui.gallery.viewer_pan = [0.0, 0.0];
                    self.sync_gallery_custom_fields();
                }
            }
            UiCommand::GalleryOpenBackground(idx) => {
                self.gallery_open_background(idx, 0);
            }
            UiCommand::GalleryStepPose(delta) => {
                let len = self.ui.gallery.catalog.characters.len();
                if len > 0 {
                    let cur = self.ui.gallery.char_pose as i32;
                    let next = (cur + delta).rem_euclid(len as i32) as usize;
                    self.ui.gallery.char_pose = next;
                    if let Some(ch) = self.ui.gallery.catalog.characters.get(next) {
                        if !ch.outfits.is_empty() {
                            self.ui.gallery.char_outfit %= ch.outfits.len();
                        }
                        if !ch.expressions.is_empty() {
                            self.ui.gallery.char_expression %= ch.expressions.len();
                        }
                        self.ui
                            .gallery
                            .char_extras
                            .retain(|id| ch.extras.iter().any(|e| &e.id == id));
                        if !ch.details.iter().any(|d| d.id == self.ui.gallery.char_detail) {
                            self.ui.gallery.char_detail.clear();
                        }
                    }
                    self.sync_gallery_custom_fields();
                }
            }
            UiCommand::GalleryStepOutfit(delta) => {
                if let Some(len) = self
                    .ui
                    .gallery
                    .active_character()
                    .map(|c| c.outfits.len())
                    .filter(|&n| n > 0)
                {
                    let cur = self.ui.gallery.char_outfit as i32;
                    self.ui.gallery.char_outfit = (cur + delta).rem_euclid(len as i32) as usize;
                    self.sync_gallery_custom_fields();
                }
            }
            UiCommand::GalleryStepExpression(delta) => {
                if let Some(len) = self
                    .ui
                    .gallery
                    .active_character()
                    .map(|c| c.expressions.len())
                    .filter(|&n| n > 0)
                {
                    let cur = self.ui.gallery.char_expression as i32;
                    self.ui.gallery.char_expression = (cur + delta).rem_euclid(len as i32) as usize;
                    self.sync_gallery_custom_fields();
                }
            }
            UiCommand::GallerySetTime(time) => {
                if matches!(time.as_str(), "day" | "dusk" | "night") {
                    self.ui.gallery.char_time = time;
                    if let Some(sc_idx) = self.ui.gallery.char_scene {
                        if let Some(vi) = self.gallery_match_scene_variant_for_time(sc_idx) {
                            self.ui.gallery.char_scene_variant = vi;
                        }
                    }
                    self.sync_gallery_custom_fields();
                }
            }
            UiCommand::GalleryStepScene(delta) => {
                let total = self.ui.gallery.catalog.scenes.len() + 1; // 0 = 无场景
                let cur = self.ui.gallery.char_scene.map(|i| i + 1).unwrap_or(0) as i32;
                let next = (cur + delta).rem_euclid(total as i32) as usize;
                if next == 0 {
                    self.ui.gallery.char_scene = None;
                    self.ui.gallery.char_scene_variant = 0;
                } else {
                    let sc_idx = next - 1;
                    self.ui.gallery.char_scene = Some(sc_idx);
                    self.ui.gallery.char_scene_variant = self
                        .gallery_match_scene_variant_for_time(sc_idx)
                        .unwrap_or(0);
                }
                self.sync_gallery_custom_fields();
            }
            UiCommand::GallerySelectScene(opt_idx) => {
                match opt_idx {
                    None => {
                        self.ui.gallery.char_scene = None;
                        self.ui.gallery.char_scene_variant = 0;
                    }
                    Some(idx) if idx < self.ui.gallery.catalog.scenes.len() => {
                        self.ui.gallery.char_scene = Some(idx);
                        self.ui.gallery.char_scene_variant = self
                            .gallery_match_scene_variant_for_time(idx)
                            .unwrap_or(0);
                    }
                    Some(_) => {}
                }
                self.sync_gallery_custom_fields();
            }
            UiCommand::GalleryStepSceneVariant(delta) => {
                if let Some(sc_idx) = self.ui.gallery.char_scene {
                    let len = self
                        .ui
                        .gallery
                        .catalog
                        .scenes
                        .get(sc_idx)
                        .map(|s| s.variants.len())
                        .unwrap_or(0);
                    if len > 0 {
                        let cur = self.ui.gallery.char_scene_variant as i32;
                        let next = (cur + delta).rem_euclid(len as i32) as usize;
                        self.gallery_apply_scene_variant(sc_idx, next);
                    }
                    self.sync_gallery_custom_fields();
                }
            }
            UiCommand::GallerySelectSceneVariant(idx) => {
                if let Some(sc_idx) = self.ui.gallery.char_scene {
                    self.gallery_apply_scene_variant(sc_idx, idx);
                }
                self.sync_gallery_custom_fields();
            }
            UiCommand::GallerySetSceneBlur(blur) => {
                self.ui.gallery.char_scene_blur = blur.clamp(0.0, 100.0);
            }
            UiCommand::GalleryToggleSceneBlur => {
                if self.ui.gallery.char_scene.is_some() {
                    self.ui.gallery.char_scene_blur = if self.ui.gallery.char_scene_blur > 0.5 {
                        0.0
                    } else {
                        45.0
                    };
                }
            }
            UiCommand::GallerySetSceneBlurStyle(style) => {
                let norm = if style.trim() == "frosted" {
                    "frosted"
                } else {
                    "gaussian"
                };
                self.gallery_apply_scene_blur_style(norm);
            }
            UiCommand::GalleryToggleSceneBlurStyle => {
                let next = if self.ui.gallery.char_scene_blur_style == "frosted" {
                    "gaussian"
                } else {
                    "frosted"
                };
                self.gallery_apply_scene_blur_style(next);
            }
            UiCommand::GalleryStepMotion(delta) => {
                const MOTIONS: &[&str] = &["still", "vertical", "horizontal", "breath"];
                let cur = MOTIONS
                    .iter()
                    .position(|&m| m == self.ui.gallery.char_motion)
                    .unwrap_or(0) as i32;
                let next = (cur + delta).rem_euclid(MOTIONS.len() as i32) as usize;
                self.ui.gallery.char_motion = MOTIONS[next].into();
            }
            UiCommand::GalleryToggleExtra(raw_id) => {
                let resolved_id = self
                    .ui
                    .gallery
                    .active_character()
                    .and_then(|ch| {
                        if ch.extras.iter().any(|e| e.id == raw_id) {
                            Some(raw_id.clone())
                        } else if raw_id == "tears"
                            && ch.extras.iter().any(|e| e.id == "tears_1")
                        {
                            Some("tears_1".to_string())
                        } else {
                            None
                        }
                    });
                if let Some(id) = resolved_id {
                    if let Some(pos) = self.ui.gallery.char_extras.iter().position(|e| e == &id) {
                        self.ui.gallery.char_extras.remove(pos);
                    } else {
                        self.ui.gallery.char_extras.push(id);
                    }
                }
            }
            UiCommand::GalleryStepDetail(delta) => {
                let ids: Vec<String> = self
                    .ui
                    .gallery
                    .active_character()
                    .map(|ch| {
                        let mut v = vec![String::new()];
                        v.extend(ch.details.iter().map(|d| d.id.clone()));
                        v
                    })
                    .unwrap_or_else(|| vec![String::new()]);
                let cur = ids
                    .iter()
                    .position(|id| id == &self.ui.gallery.char_detail)
                    .unwrap_or(0) as i32;
                let next = (cur + delta).rem_euclid(ids.len() as i32) as usize;
                self.ui.gallery.char_detail = ids[next].clone();
            }
            UiCommand::GalleryToggleDistance => {
                if self.ui.gallery.char_zoom > 1.05 {
                    self.ui.gallery.char_zoom = 1.0;
                    self.ui.gallery.char_pan = [0.0, 0.0];
                } else {
                    self.ui.gallery.char_zoom = 1.55;
                    self.ui.gallery.char_pan = [0.0, 120.0];
                }
            }
            UiCommand::GalleryOpenPortraitFullscreen => {
                if !self.ui.gallery.catalog.characters.is_empty() {
                    self.ui.gallery.viewer_kind = Some("portrait".into());
                    self.ui.gallery.viewer_ui_hidden = false;
                    self.ui.gallery.viewer_zoom = 1.0;
                    self.ui.gallery.viewer_pan = [0.0, 0.0];
                }
            }
            UiCommand::GalleryResetCharacter => {
                self.ui.gallery.reset_character();
                self.sync_gallery_custom_fields();
            }
            UiCommand::GalleryCgPageDelta(delta) => {
                let total_pages =
                    ((self.ui.gallery.catalog.cgs.len().max(1) - 1) / GalleryState::PAGE_SIZE) + 1;
                let cur = self.ui.gallery.cg_page as i32;
                self.ui.gallery.cg_page = (cur + delta).rem_euclid(total_pages as i32) as usize;
            }
            UiCommand::GalleryOpenCg(idx) => {
                if let Some(cg) = self.ui.gallery.catalog.cgs.get(idx) {
                    if cg.locked {
                        self.show_toast("达成隐藏结局后解锁该组 CG");
                    } else if !cg.base.is_empty() {
                        self.ui.gallery.viewer_kind = Some("cg".into());
                        self.ui.gallery.viewer_index = idx;
                        self.ui.gallery.viewer_variant = 0;
                        self.ui.gallery.viewer_ui_hidden = false;
                        self.ui.gallery.viewer_zoom = 1.0;
                        self.ui.gallery.viewer_pan = [0.0, 0.0];
                    }
                }
            }
            UiCommand::GalleryCgDiffDelta(delta) => {
                if matches!(
                    self.ui.gallery.viewer_kind.as_deref(),
                    Some("cg" | "background")
                ) {
                    let len = self.ui.gallery.active_viewer_variant_count();
                    if len > 1 {
                        let len_i = len as isize;
                        let cur = (self.ui.gallery.viewer_variant % len) as isize;
                        let delta_i = delta as isize;
                        self.ui.gallery.viewer_variant =
                            ((cur + len_i + (delta_i % len_i)) % len_i) as usize;
                        self.sync_gallery_custom_fields();
                    }
                }
            }
            UiCommand::GalleryMusicFilter(filter) => {
                self.ui.gallery.music_filter = filter;
            }
            UiCommand::GalleryMusicPlayTrack(idx) => {
                if self.ui.gallery.music_track == Some(idx) && self.audio.has_active_music() {
                    if self.ui.gallery.music_playing {
                        self.audio.pause_music();
                        self.ui.gallery.music_playing = false;
                    } else {
                        self.audio.resume_music();
                        self.ui.gallery.music_playing = true;
                    }
                } else {
                    self.gallery_play_music_at(idx, 0, 0.0);
                }
                self.sync_gallery_custom_fields();
            }
            UiCommand::GalleryMusicPlayAll => {
                self.ui.gallery.music_shuffle = false;
                let list = self.ui.gallery.filtered_music_indices();
                if let Some(&first) = list.first() {
                    self.gallery_play_music_at(first, 0, 0.0);
                }
            }
            UiCommand::GalleryMusicShuffleAll => {
                self.ui.gallery.music_shuffle = true;
                self.gallery_next_music(1);
            }
            UiCommand::GalleryMusicTogglePause => {
                if self.ui.gallery.music_track.is_some() && self.audio.has_active_music() {
                    if self.ui.gallery.music_playing {
                        self.audio.pause_music();
                        self.ui.gallery.music_playing = false;
                    } else {
                        self.audio.resume_music();
                        self.ui.gallery.music_playing = true;
                    }
                } else {
                    let list = self.ui.gallery.filtered_music_indices();
                    if let Some(&first) = list.first() {
                        self.gallery_play_music_at(first, 0, 0.0);
                    }
                }
            }
            UiCommand::GalleryMusicNext => {
                self.gallery_next_music(1);
            }
            UiCommand::GalleryMusicPrev => {
                if self.ui.gallery.music_position > 3.0 {
                    self.audio.seek_music(0.0);
                    self.ui.gallery.music_position = 0.0;
                } else {
                    self.gallery_next_music(-1);
                }
            }
            UiCommand::GalleryMusicToggleShuffle => {
                self.ui.gallery.music_shuffle = !self.ui.gallery.music_shuffle;
            }
            UiCommand::GalleryMusicCycleRepeat => {
                self.ui.gallery.music_repeat = match self.ui.gallery.music_repeat.as_str() {
                    "all" => "one".into(),
                    "one" => "off".into(),
                    _ => "all".into(),
                };
            }
            UiCommand::GalleryMusicSeek(ratio) => {
                let dur = self.ui.gallery.music_duration.max(0.0);
                if dur > 0.1 {
                    let target = (ratio.clamp(0.0, 1.0) * dur) as f64;
                    self.audio.seek_music(target);
                    self.ui.gallery.music_position = target as f32;
                }
            }
            UiCommand::GalleryMusicVolume(vol) => {
                let v = vol.clamp(0.0, 1.0);
                self.ui.gallery.music_volume = v;
                self.audio.set_music_track_gain(v);
            }
            UiCommand::GalleryMusicStepMix(delta) => {
                if let Some(track_idx) = self.ui.gallery.music_track {
                    let mix_len = self
                        .ui
                        .gallery
                        .catalog
                        .music
                        .get(track_idx)
                        .map(|t| t.mixes.len())
                        .unwrap_or(0);
                    if mix_len > 1 {
                        let cur = self.ui.gallery.music_mix as i32;
                        let next = (cur + delta).rem_euclid(mix_len as i32) as usize;
                        let pos = self.audio.music_position_secs();
                        let was_playing = self.ui.gallery.music_playing;
                        self.gallery_play_music_at(track_idx, next, pos);
                        if !was_playing {
                            self.audio.pause_music();
                            self.ui.gallery.music_playing = false;
                        }
                    }
                }
            }
            UiCommand::GalleryFilmPageDelta(delta) => {
                let total_pages =
                    ((self.ui.gallery.catalog.films.len().max(1) - 1) / GalleryState::PAGE_SIZE)
                        + 1;
                let cur = self.ui.gallery.film_page as i32;
                self.ui.gallery.film_page = (cur + delta).rem_euclid(total_pages as i32) as usize;
            }
            UiCommand::GalleryOpenFilm(idx) => {
                self.gallery_open_film(idx);
            }
            UiCommand::GalleryFilmTogglePause => {
                if self.ui.gallery.viewer_kind.as_deref() == Some("film") {
                    if self.ui.gallery.film_playing {
                        self.ui.gallery.film_playing = false;
                        self.pending_events.push(UiEvent::PauseVideo);
                    } else {
                        self.ui.gallery.film_playing = true;
                        self.pending_events.push(UiEvent::ResumeVideo);
                    }
                }
            }
            UiCommand::GalleryFilmSeek(ratio) => {
                if self.ui.gallery.viewer_kind.as_deref() == Some("film") {
                    let dur = self.ui.gallery.film_duration.max(0.0);
                    if dur > 0.1 {
                        let target = (ratio.clamp(0.0, 1.0) * dur) as f64;
                        self.ui.gallery.film_position = target as f32;
                        self.pending_events.push(UiEvent::SeekVideo(target));
                    }
                }
            }
            UiCommand::GalleryFilmVolume(vol) => {
                let v = vol.clamp(0.0, 1.0);
                self.ui.gallery.film_volume = v;
                self.audio.set_video_gain_scale(v);
            }
            UiCommand::GalleryFilmToggleRepeat => {
                self.ui.gallery.film_repeat = !self.ui.gallery.film_repeat;
                self.pending_events
                    .push(UiEvent::SetVideoLooping(self.ui.gallery.film_repeat));
            }
            UiCommand::GalleryCloseViewer => {
                self.gallery_close_viewer();
            }
            UiCommand::GalleryToggleViewerUi => {
                if self.ui.gallery.viewer_kind.is_some() {
                    self.ui.gallery.viewer_ui_hidden = !self.ui.gallery.viewer_ui_hidden;
                    if !self.ui.gallery.viewer_ui_hidden
                        && self.ui.gallery.viewer_kind.as_deref() != Some("portrait")
                    {
                        self.ui.gallery.viewer_zoom = 1.0;
                        self.ui.gallery.viewer_pan = [0.0, 0.0];
                    }
                }
            }
            UiCommand::GalleryZoomCamera(delta) => {
                if self.ui.gallery.viewer_kind.as_deref() == Some("portrait") {
                    let base = self.ui.gallery.char_zoom.max(0.1);
                    let min_zoom = 0.55 / base;
                    let max_zoom = 3.0 / base;
                    self.ui.gallery.viewer_zoom =
                        (self.ui.gallery.viewer_zoom + delta).clamp(min_zoom, max_zoom);
                } else if self.ui.gallery.viewer_kind.is_some() {
                    if self.ui.gallery.viewer_ui_hidden {
                        self.ui.gallery.viewer_zoom =
                            (self.ui.gallery.viewer_zoom + delta).clamp(1.0, 3.0);
                        if self.ui.gallery.viewer_zoom <= 1.01 {
                            self.ui.gallery.viewer_pan = [0.0, 0.0];
                        }
                    }
                } else if self.ui.gallery.tab == "characters" {
                    self.ui.gallery.char_zoom =
                        (self.ui.gallery.char_zoom + delta).clamp(0.55, 3.0);
                }
            }
            UiCommand::GalleryPanCamera(dx, dy) => {
                if self.ui.gallery.viewer_kind.as_deref() == Some("portrait") {
                    self.ui.gallery.viewer_pan[0] =
                        (self.ui.gallery.viewer_pan[0] + dx).clamp(-640.0, 640.0);
                    self.ui.gallery.viewer_pan[1] =
                        (self.ui.gallery.viewer_pan[1] + dy).clamp(-480.0, 480.0);
                } else if self.ui.gallery.viewer_kind.is_some() {
                    if self.ui.gallery.viewer_zoom > 1.01 {
                        self.ui.gallery.viewer_pan[0] =
                            (self.ui.gallery.viewer_pan[0] + dx).clamp(-640.0, 640.0);
                        self.ui.gallery.viewer_pan[1] =
                            (self.ui.gallery.viewer_pan[1] + dy).clamp(-360.0, 360.0);
                    }
                } else if self.ui.gallery.tab == "characters" {
                    self.ui.gallery.char_pan[0] =
                        (self.ui.gallery.char_pan[0] + dx).clamp(-480.0, 480.0);
                    self.ui.gallery.char_pan[1] =
                        (self.ui.gallery.char_pan[1] + dy).clamp(-480.0, 480.0);
                }
            }
            UiCommand::GalleryResetCamera => {
                if self.ui.gallery.viewer_kind.as_deref() == Some("portrait") {
                    self.ui.gallery.viewer_zoom = 1.0;
                    self.ui.gallery.viewer_pan = [0.0, 0.0];
                    self.ui.gallery.char_zoom = 1.0;
                    self.ui.gallery.char_pan = [0.0, 0.0];
                } else if self.ui.gallery.viewer_kind.is_some() {
                    self.ui.gallery.viewer_zoom = 1.0;
                    self.ui.gallery.viewer_pan = [0.0, 0.0];
                } else {
                    self.ui.gallery.char_zoom = 1.0;
                    self.ui.gallery.char_pan = [0.0, 0.0];
                }
            }
            UiCommand::PopupConfirm => {
                self.handle_extended_popup_confirm();
            }
            UiCommand::FullscreenTextAdvance => {
                self.handle_extended_fullscreen_text_advance();
            }
            UiCommand::CanvasComplete => {
                self.handle_extended_canvas_complete();
            }
            UiCommand::SetExtendedSetting { key, value } => {
                self.handle_extended_set_setting(&key, &value);
            }
            UiCommand::TriggerPopupSfx => {
                self.trigger_extended_popup_sfx();
            }
            UiCommand::SetSaveTab(tab) => {
                self.handle_extended_set_save_tab(&tab);
            }
            UiCommand::TogglePlaybackLock => {
                self.handle_extended_toggle_playback_lock();
            }
            UiCommand::Custom { action, arg } => {
                let norm_slot = |raw: &str, page: usize| -> String {
                    let s = raw.trim();
                    if s.contains('-') {
                        s.to_string()
                    } else {
                        format!("{page}-{s}")
                    }
                };
                match action.as_str() {
                    "slot_move_up" => {
                        if let Some(slot) = arg.as_deref() {
                            let slot_id = norm_slot(slot, self.ui.save_page);
                            self.dispatch(
                                UiCommand::MoveSaveSlot {
                                    slot_id,
                                    dir: "up".into(),
                                },
                                screenshot_png,
                            );
                        }
                    }
                    "slot_move_down" => {
                        if let Some(slot) = arg.as_deref() {
                            let slot_id = norm_slot(slot, self.ui.save_page);
                            self.dispatch(
                                UiCommand::MoveSaveSlot {
                                    slot_id,
                                    dir: "down".into(),
                                },
                                screenshot_png,
                            );
                        }
                    }
                    "slot_move_left" => {
                        if let Some(slot) = arg.as_deref() {
                            let slot_id = norm_slot(slot, self.ui.save_page);
                            self.dispatch(
                                UiCommand::MoveSaveSlot {
                                    slot_id,
                                    dir: "left".into(),
                                },
                                screenshot_png,
                            );
                        }
                    }
                    "slot_move_right" => {
                        if let Some(slot) = arg.as_deref() {
                            let slot_id = norm_slot(slot, self.ui.save_page);
                            self.dispatch(
                                UiCommand::MoveSaveSlot {
                                    slot_id,
                                    dir: "right".into(),
                                },
                                screenshot_png,
                            );
                        }
                    }
                    "slot_toggle_lock" => {
                        if let Some(slot) = arg.as_deref() {
                            let slot_id = norm_slot(slot, self.ui.save_page);
                            self.dispatch(UiCommand::ToggleLockSlot(slot_id), screenshot_png);
                        }
                    }
                    "slot_delete" => {
                        if let Some(slot) = arg.as_deref() {
                            let slot_id = norm_slot(slot, self.ui.save_page);
                            self.dispatch(UiCommand::RequestDeleteSlot(slot_id), screenshot_png);
                        }
                    }
                    "set_dialogue_font" => {
                        if let Some(v) = arg {
                            self.dispatch(UiCommand::SetDialogueFont(v), screenshot_png);
                        }
                    }
                    "set_menu_display" | "set_menu_display_mode" => {
                        if let Some(v) = arg {
                            self.dispatch(UiCommand::SetMenuDisplayMode(v), screenshot_png);
                        }
                    }
                    "set_aspect_ratio" => {
                        if let Some(v) = arg {
                            self.dispatch(UiCommand::SetAspectRatio(v), screenshot_png);
                        }
                    }
                    "set_ff_mode" | "set_fast_forward_mode" => {
                        if let Some(v) = arg {
                            self.dispatch(UiCommand::SetFastForwardMode(v), screenshot_png);
                        }
                    }
                    "toggle_speaker_anim" => {
                        let next = !self.ui.settings.speaker_animation;
                        self.dispatch(UiCommand::SetSpeakerAnimation(next), screenshot_png);
                    }
                    "toggle_autohide_qm" => {
                        let next = !self.ui.settings.auto_hide_quick_menu;
                        self.dispatch(UiCommand::SetAutoHideQuickMenu(next), screenshot_png);
                    }
                    "toggle_music_enabled" => {
                        let next = !self.ui.settings.music_enabled;
                        self.dispatch(UiCommand::SetMusicEnabled(next), screenshot_png);
                    }
                    "toggle_fps" => {
                        let next = !self.ui.settings.show_fps;
                        self.dispatch(UiCommand::SetShowFps(next), screenshot_png);
                    }
                    "toggle_file_log" => {
                        let next = !self.ui.settings.file_logging;
                        self.dispatch(UiCommand::SetFileLogging(next), screenshot_png);
                    }
                    "set_char_voice" => {
                        if let Some(rest) = arg.as_deref() {
                            if let Some((id, val_str)) = rest.split_once(':') {
                                if let Ok(v) = val_str.trim().parse::<f32>() {
                                    self.dispatch(
                                        UiCommand::SetCharVoice {
                                            character: id.trim().to_string(),
                                            value: v.clamp(0.0, 1.0),
                                        },
                                        screenshot_png,
                                    );
                                }
                            }
                        }
                    }
                    other if other.starts_with("voice_") => {
                        if let Some(v) = arg.as_deref().and_then(|s| s.trim().parse::<f32>().ok()) {
                            self.dispatch(
                                UiCommand::SetCharVoice {
                                    character: other.to_string(),
                                    value: v.clamp(0.0, 1.0),
                                },
                                screenshot_png,
                            );
                        }
                    }
                    "preview_char_voice" => {
                        if let Some(ch) = arg {
                            self.dispatch(UiCommand::PreviewCharVoice(ch), screenshot_png);
                        }
                    }
                    "open_flowchart" => {
                        self.dispatch(
                            UiCommand::OpenScreen(ActiveScreen::Flowchart),
                            screenshot_png,
                        );
                    }
                    "fc_chapter" => {
                        if let Some(ch) = arg {
                            self.dispatch(UiCommand::FlowchartSetChapter(ch), screenshot_png);
                        }
                    }
                    "fc_jump" => {
                        if let Some(node) = arg {
                            self.dispatch(UiCommand::FlowchartRequestJump(node), screenshot_png);
                        }
                    }
                    "fc_reset_view" => {
                        self.dispatch(UiCommand::FlowchartResetView, screenshot_png);
                    }
                    "gal_char" => {
                        if let Some(id) = arg {
                            self.dispatch(UiCommand::GallerySelectChar(id), screenshot_png);
                        }
                    }
                    "gal_pose" => {
                        if let Some(id) = arg {
                            self.dispatch(UiCommand::GallerySelectPose(id), screenshot_png);
                        }
                    }
                    "gal_expr" => {
                        if let Some(id) = arg {
                            self.dispatch(UiCommand::GallerySelectExpr(id), screenshot_png);
                        }
                    }
                    "gal_scene" => {
                        let target = arg.as_deref().map(str::trim).unwrap_or("");
                        if target.is_empty() || target == "none" {
                            self.dispatch(UiCommand::GallerySelectScene(None), screenshot_png);
                        } else {
                            let found = self
                                .ui
                                .gallery
                                .catalog
                                .scenes
                                .iter()
                                .position(|s| s.id == target)
                                .or_else(|| target.parse::<usize>().ok());
                            if let Some(idx) = found {
                                self.dispatch(
                                    UiCommand::GallerySelectScene(Some(idx)),
                                    screenshot_png,
                                );
                            }
                        }
                    }
                    "gal_scene_variant" => {
                        if let Some(raw_id) = arg {
                            let target = raw_id.trim();
                            if !target.is_empty() {
                                let found = self
                                    .ui
                                    .gallery
                                    .char_scene
                                    .and_then(|sc_idx| self.ui.gallery.catalog.scenes.get(sc_idx))
                                    .and_then(|sc| {
                                        sc.variants
                                            .iter()
                                            .position(|v| v.id == target)
                                            .or_else(|| target.parse::<usize>().ok())
                                    });
                                if let Some(idx) = found {
                                    self.dispatch(
                                        UiCommand::GallerySelectSceneVariant(idx),
                                        screenshot_png,
                                    );
                                }
                            }
                        }
                    }
                    "gal_sticker" => {
                        if let Some(raw_id) = arg {
                            let target = raw_id.trim();
                            let found = self
                                .ui
                                .gallery
                                .catalog
                                .stickers
                                .iter()
                                .position(|s| s.id == target)
                                .or_else(|| target.parse::<usize>().ok());
                            if let Some(idx) = found {
                                self.dispatch(UiCommand::GalleryOpenSticker(idx), screenshot_png);
                            }
                        }
                    }
                    "gal_bg" => {
                        if let Some(raw_id) = arg {
                            let target = raw_id.trim();
                            let found = self
                                .ui
                                .gallery
                                .catalog
                                .backgrounds
                                .iter()
                                .enumerate()
                                .find_map(|(i, b)| {
                                    if b.id == target {
                                        Some((i, 0))
                                    } else {
                                        b.variants
                                            .iter()
                                            .position(|v| v.id == target)
                                            .map(|vi| (i, vi))
                                    }
                                })
                                .or_else(|| target.parse::<usize>().ok().map(|i| (i, 0)));
                            if let Some((idx, variant)) = found {
                                self.gallery_open_background(idx, variant);
                            }
                        }
                    }
                    "gal_export_png" => {
                        self.gallery_export_current_asset();
                    }
                    "gal_stickers_save_all" => {
                        self.gallery_save_all_stickers();
                    }
                    "popup_confirm" => {
                        self.handle_extended_popup_confirm();
                    }
                    "fullscreen_text_advance" => {
                        self.handle_extended_fullscreen_text_advance();
                    }
                    "canvas_complete" => {
                        self.handle_extended_canvas_complete();
                    }
                    "trigger_popup_sfx" => {
                        self.trigger_extended_popup_sfx();
                    }
                    "set_extended_setting" | "extended_set_setting" => {
                        if let Some(rest) = arg.as_deref() {
                            if let Some((k, v)) = rest.split_once(':') {
                                self.handle_extended_set_setting(k, v);
                            } else if let Some((k, v)) = rest.split_once('=') {
                                self.handle_extended_set_setting(k, v);
                            }
                        }
                    }
                    "save_tab" | "set_save_tab" => {
                        if let Some(tab) = arg.as_deref() {
                            self.handle_extended_set_save_tab(tab);
                        }
                    }
                    "toggle_playback_lock" => {
                        self.handle_extended_toggle_playback_lock();
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn tick(&mut self, dt: f32) {
        let dt = dt.clamp(0.0, 0.1);
        if self.persistent_dirty {
            self.persistent_dirty_elapsed += dt;
            if self.persistent_dirty_elapsed >= PERSISTENT_DEBOUNCE_SECS {
                self.flush_persistent_settings();
            }
        }
        self.extended_rt.clock_secs += dt;
        self.tick_studio_splash(dt);
        self.sync_main_menu_bgm();
        let had_cinematic = self.scene.cinematic_video.is_some();
        let had_anime_video = self
            .scene
            .anime_overlay
            .as_ref()
            .is_some_and(|a| a.is_video);
        let mut ctx = self.eval_ctx();
        self.scene.tick(dt, &mut ctx);
        self.dispatch_script_canvas_audio_cues();
        self.sync_script_canvas_view();
        if had_cinematic && self.scene.cinematic_video.is_none() {
            self.pending_events.push(UiEvent::StopCinematicVideo);
        }
        if had_anime_video
            && !self
                .scene
                .anime_overlay
                .as_ref()
                .is_some_and(|a| a.is_video && !a.finished)
        {
            self.pending_events.push(UiEvent::StopAnimeVideo);
        }

        if let Some(toast) = self.ui.toast.as_mut() {
            toast.remaining_secs -= dt;
            if toast.remaining_secs <= 0.0 {
                self.ui.toast = None;
            }
        }

        // 隐藏 UI 舞台缩放倍率角标 900ms 自动倒计时隐藏
        if self.ui.dialogue.scene_zoom_indicator_visible {
            if !self.ui.dialogue.hidden
                || self.ui.screen != ActiveScreen::Dialogue
                || self.scene.is_camera_resetting()
            {
                self.ui.dialogue.scene_zoom_indicator_visible = false;
                self.ui.dialogue.scene_zoom_indicator_timer = 0.0;
            } else {
                self.ui.dialogue.scene_zoom_indicator_timer -= dt;
                if self.ui.dialogue.scene_zoom_indicator_timer <= 0.0 {
                    self.ui.dialogue.scene_zoom_indicator_visible = false;
                    self.ui.dialogue.scene_zoom_indicator_timer = 0.0;
                }
            }
        }

        if self.video_skip_arm_timer > 0.0 {
            self.video_skip_arm_timer = (self.video_skip_arm_timer - dt).max(0.0);
            if self.video_skip_arm_timer <= 0.0 {
                self.ui.video_skip_hint = None;
            }
        }

        if self.ui.dialogue.web_text.is_some() {
            self.ui.dialogue.web_text_elapsed += dt;
            if self.ui.dialogue.web_text_elapsed >= self.ui.dialogue.web_text_duration {
                self.ui.dialogue.web_text = None;
                self.ui.dialogue.web_text_preset = None;
                self.ui.dialogue.web_text_elapsed = 0.0;
            }
        }

        if self.ui.screen == ActiveScreen::Gallery {
            if self.ui.gallery.music_track.is_some() {
                if self.audio.has_active_music() {
                    self.ui.gallery.music_position = self.audio.music_position_secs() as f32;
                    let dur = self.audio.music_duration_secs() as f32;
                    if dur > 0.1 {
                        self.ui.gallery.music_duration = dur;
                    }
                } else if self.ui.gallery.music_playing {
                    // 曲目播放完毕：根据循环模式推进
                    match self.ui.gallery.music_repeat.as_str() {
                        "one" => {
                            if let Some(ti) = self.ui.gallery.music_track {
                                let mi = self.ui.gallery.music_mix;
                                self.gallery_play_music_at(ti, mi, 0.0);
                            }
                        }
                        "all" => {
                            self.gallery_next_music(1);
                        }
                        _ => {
                            self.ui.gallery.music_playing = false;
                            self.ui.gallery.music_position = self.ui.gallery.music_duration;
                        }
                    }
                }
            }
            return;
        }

        if self.ui.screen != ActiveScreen::Dialogue || self.ui.video_playing {
            return;
        }

        // 处理阻塞型场景转场（Fade / Dissolve / Flash / Wipe / Blink / Pixel）；快进时立即完成
        if self.waiting_transition {
            if self.is_skipping() {
                self.scene.finish_transition();
                self.waiting_transition = false;
                self.pending_post_transition_pause = None;
                self.sync_extended_ui_state();
                self.step_until_wait();
                return;
            }
            if self.scene.active_transition.is_none() {
                self.waiting_transition = false;
                self.sync_extended_ui_state();
                if let Some(post_dur) = self.pending_post_transition_pause.take() {
                    self.pause_timer = Some((post_dur.max(0.05), false));
                } else {
                    self.step_until_wait();
                }
            }
            return;
        }

        // 处理阻塞型脚本画布（`api canvas.play ... wait=true`）；快进时立即跳过
        if self.waiting_canvas {
            if self.is_skipping() {
                self.scene.finish_script_canvas();
                self.waiting_canvas = false;
                self.sync_script_canvas_view();
                self.step_until_wait();
                return;
            }
            let done = self.scene.active_canvas.as_ref().is_none_or(|c| {
                !c.wait || (c.duration > 0.0 && c.elapsed >= c.duration)
            });
            if done {
                self.waiting_canvas = false;
                self.sync_script_canvas_view();
                self.step_until_wait();
            }
            return;
        }

        // 处理扩展全屏文字演出（`stage.fullscreen_text`）时间轴与阻塞等待
        if self.tick_extended_fullscreen_text(dt) {
            return;
        }

        // 处理 pause 计时器（非硬暂停在快进时跳过；按住 Ctrl/Command 快进连硬暂停也可快速越过）
        let skipping = self.is_skipping();
        if let Some((rem, hard)) = self.pause_timer.as_mut() {
            if self.hold_skip_mode || (!*hard && skipping) {
                self.pause_timer = None;
                self.step_until_wait();
                return;
            }
            *rem -= dt;
            if *rem <= 0.0 {
                self.pause_timer = None;
                self.step_until_wait();
                return;
            }
            return;
        }

        // SKS 时序差分切换计时（`x [start,delay,end]`）
        if let Some((_, _, _, ref mut rem)) = self.timed_expression_timer {
            if skipping {
                *rem = 0.0;
            } else {
                *rem -= dt;
            }
            if *rem <= 0.0 {
                self.flush_timed_expression_if_pending();
            }
        }

        // 打字机逐字推进（text_cps == 0 或 >= 200 表示瞬间显示；原生支持 SKS `[w=]` 停顿、`[pass]` 瞬显段、标点停顿与扩展播控）
        if !self.ui.dialogue.typewriter_done {
            let (effective_cps, allow_instant, allow_punct_pause) =
                self.extended_effective_typewriter_params();
            if allow_instant || self.is_skipping() {
                self.reveal_all_text();
            } else {
                let mut effective_dt = dt;
                if self.typewriter_wait_timer > 0.0 {
                    if effective_dt < self.typewriter_wait_timer {
                        self.typewriter_wait_timer -= effective_dt;
                        effective_dt = 0.0;
                    } else {
                        effective_dt -= self.typewriter_wait_timer;
                        self.typewriter_wait_timer = 0.0;
                    }
                }
                if self.typewriter_wait_timer <= 0.0 {
                let full_chars: Vec<char> = self.ui.dialogue.full_text.chars().collect();
                let total = full_chars.len();
                self.typewriter_accum += effective_dt * effective_cps;
                let mut budget = self.typewriter_accum.floor() as usize;
                let mut changed = false;

                // 先检查当前位置是否命中 `[w=]` 停顿点（确保 `[w=...][pass]...` 先停顿再瞬显）
                if let Some(pos) = self
                    .typewriter_waits
                    .iter()
                    .position(|&(idx, _)| idx <= self.ui.dialogue.visible_chars)
                {
                    let (_, wait_secs) = self.typewriter_waits.remove(pos);
                    self.typewriter_wait_timer = wait_secs;
                    self.typewriter_accum = 0.0;
                    budget = 0;
                } else {
                    // 未命中停顿点时，若处于 `[pass]` 瞬显区间起点，立即跳至区间末端
                    loop {
                        let cur = self.ui.dialogue.visible_chars;
                        if let Some(&(_, end)) = self
                            .typewriter_instant_ranges
                            .iter()
                            .find(|&&(s, e)| cur >= s && cur < e)
                        {
                            self.ui.dialogue.visible_chars = end.min(total);
                            changed = true;
                            continue;
                        }
                        break;
                    }
                }

                if budget > 0 {
                    let mut spent = 0usize;
                    while spent < budget && self.ui.dialogue.visible_chars < total {
                        self.ui.dialogue.visible_chars += 1;
                        spent += 1;
                        changed = true;
                        if let Some(pos) = self
                            .typewriter_waits
                            .iter()
                            .position(|&(idx, _)| idx <= self.ui.dialogue.visible_chars)
                        {
                            let (_, wait_secs) = self.typewriter_waits.remove(pos);
                            self.typewriter_wait_timer = wait_secs;
                            self.typewriter_accum = 0.0;
                            spent = budget;
                            break;
                        }
                        if allow_punct_pause {
                            if let Some(pause_secs) =
                                punctuation_pause_duration(&full_chars, self.ui.dialogue.visible_chars)
                            {
                                self.typewriter_wait_timer = pause_secs;
                                self.typewriter_accum = 0.0;
                                spent = budget;
                                break;
                            }
                        }
                        loop {
                            let cur = self.ui.dialogue.visible_chars;
                            if let Some(&(_, end)) = self
                                .typewriter_instant_ranges
                                .iter()
                                .find(|&&(s, e)| cur >= s && cur < e)
                            {
                                self.ui.dialogue.visible_chars = end.min(total);
                                continue;
                            }
                            break;
                        }
                    }
                    self.typewriter_accum = (self.typewriter_accum - spent as f32).max(0.0);
                }

                if changed {
                    self.ui.dialogue.text = self
                        .ui
                        .dialogue
                        .full_text
                        .chars()
                        .take(self.ui.dialogue.visible_chars)
                        .collect();
                    if let Some(last) = self.ui.dialogue.nvl_entries.last_mut() {
                        last.visible_chars = self.ui.dialogue.visible_chars;
                    }
                    if self.ui.dialogue.visible_chars >= total {
                        self.ui.dialogue.typewriter_done = true;
                    }
                    self.update_extended_mid_line_expression();
                } else if self.ui.dialogue.visible_chars >= total {
                    self.ui.dialogue.typewriter_done = true;
                }
                }
            }
        }

        // 扩展运行时 `cinematic_auto` 900ms 演出自动推进
        self.tick_extended_cinematic_auto(dt);

        // 自动前进模式（对齐原版 AutoPlayManager：等待打字机完成后停留阅读延迟再自动推进；遇到选项/弹窗立即停止）
        if self.ui.dialogue.auto_mode {
            if !self.ui.choices.is_empty() || self.is_extended_popup_active() {
                self.stop_auto_mode();
            } else if self.waiting_click
                && self.ui.dialogue.typewriter_done
                && !self.ui.dialogue.hidden
                && !self.extended_blocks_regular_auto()
            {
                let delay = self.effective_auto_forward_delay();
                self.auto_timer += dt;
                if self.auto_timer >= delay {
                    self.auto_timer = 0.0;
                    self.handle_advance_automated();
                }
            }
        }

        // 快进模式：按住 Ctrl/Command 允许跳过未读与已读文本（对齐 CEF web_keyboard_skip_unseen_enabled）；
        // 切换式快进尊重“跳过未读”设置。
        if self.is_skipping() && self.ui.choices.is_empty() && !self.is_extended_popup_active() {
            let can_skip =
                self.hold_skip_mode || self.ui.settings.skip_unseen || self.ui.dialogue.is_read;
            if can_skip {
                self.skip_timer += dt;
                if self.skip_timer >= 0.055 {
                    self.skip_timer = 0.0;
                    if !self.ui.dialogue.typewriter_done {
                        self.reveal_all_text();
                    } else {
                        self.handle_advance_automated();
                    }
                }
            } else if !self.hold_skip_mode {
                self.toggle_skip_mode = false;
                self.sync_skip_mode();
            }
        }
    }

    pub fn on_video_ended(&mut self) {
        if self.gallery_film_active {
            if !self.ui.gallery.film_repeat {
                self.ui.gallery.film_playing = false;
                self.ui.gallery.film_position = self.ui.gallery.film_duration;
            }
            return;
        }
        if self.ui.video_playing {
            self.ui.video_playing = false;
            self.ui.video_skip_hint = None;
            self.video_skip_arm_timer = 0.0;
            self.ui.screen = if self.ui.in_game {
                ActiveScreen::Dialogue
            } else {
                ActiveScreen::MainMenu
            };
            if self.ui.in_game {
                self.step_until_wait();
            } else {
                self.sync_main_menu_bgm();
            }
        }
    }

    fn handle_advance(&mut self) {
        if self.ui.dialogue.auto_mode {
            self.stop_auto_mode();
        }
        self.handle_advance_automated();
    }

    /// 统一管理对话 UI 隐藏/恢复状态切换：
    /// - 从隐藏 (`true`) 变为恢复 (`false`)：隐藏缩放倍率角标并启动 260ms `easeOutCubic` 镜头平滑复位动画；
    /// - 从显示 (`false`) 变为隐藏 (`true`)：若上次退出后的复位动画仍在进行，立即瞬归 `(1.0, [0, 0])`。
    pub fn set_dialogue_hidden(&mut self, hidden: bool) {
        let was_hidden = self.ui.dialogue.hidden;
        if hidden {
            self.ui.dialogue.hidden = true;
            if !was_hidden {
                if self.scene.is_camera_resetting() {
                    self.scene.snap_camera_reset();
                }
                self.ui.dialogue.scene_zoom_indicator_visible = false;
                self.ui.dialogue.scene_zoom_indicator_timer = 0.0;
            }
        } else {
            self.ui.dialogue.hidden = false;
            self.ui.dialogue.scene_zoom_indicator_visible = false;
            self.ui.dialogue.scene_zoom_indicator_timer = 0.0;
            if was_hidden {
                self.scene.start_camera_reset_anim();
            }
        }
    }

    /// 若当前处于隐藏 UI 状态，退出隐藏（恢复 UI + 启动 260ms 镜头复位 + 隐藏角标）并返回 `true`。
    pub fn exit_hidden_ui(&mut self) -> bool {
        if self.ui.dialogue.hidden {
            self.set_dialogue_hidden(false);
            true
        } else {
            false
        }
    }

    /// 当前是否允许在隐藏 UI 模式下进行舞台缩放/拖拽查看。
    pub fn can_interact_hidden_ui_scene(&self) -> bool {
        self.ui.screen == ActiveScreen::Dialogue
            && self.ui.dialogue.hidden
            && self.project_config.hidden_ui_scene_zoom
            && !self.scene.is_camera_resetting()
            && self.ui.confirm.is_none()
            && !self.ui.video_playing
    }

    fn show_scene_zoom_indicator(&mut self) {
        if self.ui.dialogue.hidden
            && self.project_config.hidden_ui_scene_zoom
            && !self.scene.is_camera_resetting()
        {
            self.ui.dialogue.scene_zoom_indicator_visible = true;
            self.ui.dialogue.scene_zoom_indicator_value = self.scene.camera_zoom;
            self.ui.dialogue.scene_zoom_indicator_timer = 0.90;
        }
    }

    /// 隐藏 UI 状态下处理鼠标滚轮（指针中心指数缩放 + 刷新 900ms 倍率角标）。
    pub fn handle_hidden_ui_scroll(&mut self, x: f32, y: f32, delta_y: f32) -> bool {
        if !self.can_interact_hidden_ui_scene() {
            return false;
        }
        let [cw, ch] = self.scene.virtual_canvas_size;
        let max_zoom = self.project_config.effective_hidden_ui_scene_max_zoom();
        if self.scene.hidden_ui_zoom_at(x, y, delta_y, max_zoom, cw, ch) {
            self.show_scene_zoom_indicator();
            true
        } else {
            false
        }
    }

    /// 隐藏 UI 状态下处理触控板/触屏双指捏合缩放（锚点缩放 + 可选双指同步平移 + 刷新 900ms 倍率角标）。
    pub fn handle_hidden_ui_pinch(
        &mut self,
        x: f32,
        y: f32,
        scale_factor: f32,
        pan_dx: f32,
        pan_dy: f32,
    ) -> bool {
        if !self.can_interact_hidden_ui_scene() {
            return false;
        }
        let [cw, ch] = self.scene.virtual_canvas_size;
        let max_zoom = self.project_config.effective_hidden_ui_scene_max_zoom();
        if self
            .scene
            .hidden_ui_zoom_by_factor(x, y, scale_factor, pan_dx, pan_dy, max_zoom, cw, ch)
        {
            self.show_scene_zoom_indicator();
            true
        } else {
            false
        }
    }

    /// 隐藏 UI 状态下处理左键拖拽平移（边界钳制 + 刷新 900ms 倍率角标）。
    pub fn handle_hidden_ui_drag(&mut self, dx: f32, dy: f32) -> bool {
        if !self.can_interact_hidden_ui_scene() {
            return false;
        }
        let [cw, ch] = self.scene.virtual_canvas_size;
        if self.scene.hidden_ui_pan_by(dx, dy, cw, ch) {
            self.show_scene_zoom_indicator();
            true
        } else {
            false
        }
    }

    /// 隐藏 UI 状态下处理拖拽松手后的惯性滑行速度（逻辑 `px/s`）。
    pub fn handle_hidden_ui_fling(&mut self, vx: f32, vy: f32) -> bool {
        if !self.can_interact_hidden_ui_scene() {
            return false;
        }
        let [cw, ch] = self.scene.virtual_canvas_size;
        self.scene.hidden_ui_fling(vx, vy, cw, ch)
    }

    /// 中断隐藏 UI 舞台拖拽松手惯性滑行（例如重新按下左键时）。
    pub fn cancel_hidden_ui_fling(&mut self) {
        self.scene.cancel_camera_fling();
    }

    pub(crate) fn handle_advance_automated(&mut self) {
        if self.ui.dialogue.hidden {
            self.set_dialogue_hidden(false);
            return;
        }
        if self.ui.video_playing {
            return;
        }
        // 对齐 Ren'Py config.dismiss_blocking_transitions = True：点击或按键立即完成当前场景转场
        if self.waiting_transition {
            self.scene.finish_transition();
            self.waiting_transition = false;
            self.pending_post_transition_pause = None;
            self.sync_extended_ui_state();
            self.step_until_wait();
            return;
        }
        if self.waiting_canvas {
            self.scene.finish_script_canvas();
            self.waiting_canvas = false;
            self.sync_script_canvas_view();
            self.step_until_wait();
            return;
        }
        if self.extended_rt.waiting_fullscreen_text {
            self.complete_extended_fullscreen_text_wait();
            return;
        }
        if self.is_extended_popup_active() {
            return;
        }
        if let Some((_, hard)) = self.pause_timer {
            if !hard {
                self.pause_timer = None;
                self.step_until_wait();
            }
            return;
        }
        if !self.ui.choices.is_empty() {
            return;
        }
        if !self.ui.dialogue.typewriter_done {
            self.reveal_all_text();
            return;
        }
        if self.waiting_click {
            self.flush_timed_expression_if_pending();
            self.waiting_click = false;
            self.after_rollback = false;
            if !self.voice_sustain && !self.ui.settings.voice_sustain {
                self.audio.stop(AudioChannel::Voice, 0.05);
            }
            self.voice_sustain = false;
            self.step_until_wait();
        }
    }

    /// 只读前瞻检测从 `start_pc` 出发是否可达任意 `Stmt::Menu`（对齐原版 `GameManager._hasReachableChoice`）。
    /// 无可达分支选项时点击「下一个选项」保持无操作，不会误跳至结局或主菜单。
    fn has_reachable_choice_from(&self, start_pc: usize) -> bool {
        let mut worklist: Vec<(usize, Vec<usize>, BTreeMap<String, Value>, bool)> = vec![(
            start_pc,
            self.call_stack.clone(),
            self.vars.clone(),
            false,
        )];
        let mut visited: HashSet<(usize, usize, bool)> = HashSet::new();
        let mut budget = 100_000usize;

        while let Some((mut pc, mut stack, mut sim_vars, mut vars_unknown)) = worklist.pop() {
            while pc < self.ops.len() && budget > 0 {
                budget -= 1;
                let stack_top = stack.last().copied().unwrap_or(usize::MAX);
                if !visited.insert((pc, stack_top, vars_unknown)) {
                    break;
                }
                match &self.ops[pc] {
                    FlatOp::JumpUncond { target } => {
                        pc = *target;
                    }
                    FlatOp::JumpIfFalse { condition, target } => {
                        if vars_unknown {
                            worklist.push((*target, stack.clone(), sim_vars.clone(), true));
                            pc += 1;
                        } else {
                            let mut ctx = MapEvalContext::default();
                            ctx.vars = sim_vars.clone();
                            ctx.persistent = self.persistent.data.clone();
                            let truth = eval_expr(condition, &mut ctx)
                                .map(|v| v.is_truthy())
                                .unwrap_or(false);
                            if truth {
                                pc += 1;
                            } else {
                                pc = *target;
                            }
                        }
                    }
                    FlatOp::Node { stmt, .. } => match stmt {
                        Stmt::Menu { items, .. } => {
                            if !items.is_empty() {
                                return true;
                            }
                            pc += 1;
                        }
                        Stmt::Jump { target, .. } => {
                            if let Some(&dest) = self.labels.get(target) {
                                pc = dest;
                            } else {
                                break;
                            }
                        }
                        Stmt::Call { target, .. } => {
                            if let Some(&dest) = self.labels.get(target) {
                                if stack.len() < 32 {
                                    stack.push(pc + 1);
                                }
                                pc = dest;
                            } else {
                                pc += 1;
                            }
                        }
                        Stmt::Return { .. } => {
                            if let Some(ret) = stack.pop() {
                                pc = ret;
                            } else {
                                break;
                            }
                        }
                        Stmt::Dollar { parsed, .. } => {
                            match parsed {
                                DollarStmt::Assign { target, value } => {
                                    let mut ctx = MapEvalContext::default();
                                    ctx.vars = sim_vars.clone();
                                    ctx.persistent = self.persistent.data.clone();
                                    if let Ok(val) = eval_expr(value, &mut ctx) {
                                        if !target.starts_with("persistent.") {
                                            sim_vars.insert(target.clone(), val);
                                        }
                                    } else {
                                        vars_unknown = true;
                                    }
                                }
                                DollarStmt::AugAssign { target, op, value } => {
                                    let mut ctx = MapEvalContext::default();
                                    ctx.vars = sim_vars.clone();
                                    ctx.persistent = self.persistent.data.clone();
                                    let combined = Expr::Binary {
                                        op: *op,
                                        left: Box::new(Expr::Ident(target.clone())),
                                        right: Box::new(value.clone()),
                                    };
                                    if let Ok(val) = eval_expr(&combined, &mut ctx) {
                                        if !target.starts_with("persistent.") {
                                            sim_vars.insert(target.clone(), val);
                                        }
                                    } else {
                                        vars_unknown = true;
                                    }
                                }
                                DollarStmt::Expr(_) => {
                                    vars_unknown = true;
                                }
                            }
                            pc += 1;
                        }
                        Stmt::SksApiCall { .. } => {
                            vars_unknown = true;
                            pc += 1;
                        }
                        _ => {
                            pc += 1;
                        }
                    },
                }
            }
        }
        false
    }

    /// 立即无阻塞连续推进剧情直至下一个分支选项（对齐原版 Flutter `GameManager.jumpToNextChoice`）。
    /// 中间每句对白的场景/立绘/音乐/变量/历史记录均正常执行，仅省略等待与点击；
    /// 若后续无可达分支选项则保持原状返回 `false`。
    pub fn jump_to_next_choice(&mut self) -> bool {
        if !self.ui.in_game
            || self.ui.screen != ActiveScreen::Dialogue
            || self.ui.video_playing
            || self.is_extended_popup_active()
            || self.seeking_next_choice
        {
            return false;
        }
        if !self.ui.choices.is_empty() {
            self.stop_auto_mode();
            self.toggle_skip_mode = false;
            self.hold_skip_mode = false;
            self.sync_skip_mode();
            return true;
        }
        if !self.has_reachable_choice_from(self.pc) {
            return false;
        }

        self.stop_auto_mode();
        self.toggle_skip_mode = false;
        self.hold_skip_mode = false;
        self.sync_skip_mode();

        // 先结算当前句与任何未完成的转场/画布/全屏文本/暂停，再进入快穿循环
        self.flush_timed_expression_if_pending();
        if self.waiting_transition {
            self.scene.finish_transition();
            self.waiting_transition = false;
            self.pending_post_transition_pause = None;
            self.sync_extended_ui_state();
        }
        if self.waiting_canvas {
            self.scene.finish_script_canvas();
            self.waiting_canvas = false;
            self.sync_script_canvas_view();
        }
        if self.extended_rt.waiting_fullscreen_text {
            self.extended_rt.waiting_fullscreen_text = false;
            self.extended_rt.fullscreen_text_sfx_timer = 0.0;
            if let Some(ext) = self.ui.extended.as_mut() {
                if let Some(ft) = ext.fullscreen_text.take() {
                    if let Some(gap_bg) = ft.gap_bg.clone() {
                        self.extended_rt.fullscreen_text_revision =
                            self.extended_rt.fullscreen_text_revision.saturating_add(1);
                        ext.fullscreen_text = Some(
                            ft.into_gap_backdrop(gap_bg, self.extended_rt.fullscreen_text_revision),
                        );
                    }
                }
            }
        }
        self.pause_timer = None;
        self.pending_post_transition_pause = None;
        self.pending_scene_transition = false;
        self.pending_hide_transition = false;
        self.set_dialogue_hidden(false);
        self.audio.stop(AudioChannel::Voice, 0.0);
        self.audio.stop(AudioChannel::Sound, 0.0);
        self.active_looping_sounds.clear();
        self.reveal_all_text();

        self.seeking_next_choice = true;
        let mut steps = 0usize;
        while steps < 100_000 {
            steps += 1;
            if !self.ui.choices.is_empty()
                || self.is_extended_popup_active()
                || self.ui.video_playing
                || !self.ui.in_game
                || self.ui.screen != ActiveScreen::Dialogue
            {
                break;
            }
            let prev_pc = self.pc;
            let prev_stack_len = self.call_stack.len();
            self.waiting_click = false;
            self.after_rollback = false;
            self.step_until_wait();
            if !self.ui.choices.is_empty()
                || self.is_extended_popup_active()
                || self.ui.video_playing
                || !self.ui.in_game
                || self.ui.screen != ActiveScreen::Dialogue
            {
                break;
            }
            if self.pc == prev_pc && self.call_stack.len() == prev_stack_len && !self.waiting_click
            {
                break;
            }
        }
        self.seeking_next_choice = false;

        self.scene.finish_transition();
        self.scene.clear_pending_transition_snapshot();
        self.reveal_all_text();
        self.sync_extended_ui_state();
        self.sync_script_canvas_view();
        self.emit_cinematic_video_sync();
        self.emit_anime_video_sync();
        self.stop_auto_mode();
        self.toggle_skip_mode = false;
        self.hold_skip_mode = false;
        self.sync_skip_mode();

        !self.ui.choices.is_empty() || self.is_extended_popup_active()
    }

    fn reveal_all_text(&mut self) {
        let total = self.ui.dialogue.full_text.chars().count();
        self.ui.dialogue.visible_chars = total;
        self.ui.dialogue.text = self.ui.dialogue.full_text.clone();
        self.ui.dialogue.typewriter_done = true;
        self.typewriter_wait_timer = 0.0;
        self.typewriter_waits.clear();
        self.typewriter_instant_ranges.clear();
        if let Some(last) = self.ui.dialogue.nvl_entries.last_mut() {
            last.visible_chars = total;
        }
        self.update_extended_mid_line_expression();
    }

    fn truncate_history_to(&mut self, len: usize) {
        self.ui.history.truncate(len);
        self.history_snapshots.truncate(len);
        self.history_timestamps.truncate(len);
    }

    fn push_history_snapshot(&mut self, snap: RollbackSnapshot) {
        self.history_snapshots.push(Some(snap));
        self.prune_old_history_snapshots();
    }

    fn prune_old_history_snapshots(&mut self) {
        let len = self.history_snapshots.len();
        if len <= MAX_HISTORY_SNAPSHOTS {
            return;
        }
        let cutoff = len - MAX_HISTORY_SNAPSHOTS;
        for idx in (0..cutoff).rev() {
            let snap_was_some = self.history_snapshots[idx].take().is_some();
            let jump_was_true = self
                .ui
                .history
                .get_mut(idx)
                .map(|entry| {
                    let prev = entry.can_jump;
                    entry.can_jump = false;
                    prev
                })
                .unwrap_or(false);
            if !snap_was_some && !jump_was_true {
                break;
            }
        }
    }

    fn settled_scene_for_snapshot(&self) -> SceneState {
        let mut s = self.scene.clone();
        s.settle_for_snapshot();
        s
    }

    fn handle_rollback(&mut self) {
        self.toggle_skip_mode = false;
        self.ui.dialogue.auto_mode = false;
        self.sync_skip_mode();
        if let Some(snap) = self.rollback_stack.pop() {
            self.truncate_history_to(snap.history_len);
            self.restore_rollback_snapshot(snap);
        }
    }

    fn restore_rollback_snapshot(&mut self, mut snap: RollbackSnapshot) {
        let live_prev_scene = self.scene.clone();
        self.pc = snap.pc;
        self.call_stack = snap.call_stack.clone();
        self.vars = snap.vars.clone();
        self.reset_scene_with_aliases(snap.scene.clone());
        self.scene.snap_camera_reset();
        self.scene.finish_transition();
        self.scene
            .apply_rollback_character_transitions(&live_prev_scene);
        snap.dialogue.visible = !snap.dialogue.full_text.is_empty()
            || !snap.dialogue.nvl_entries.is_empty();
        snap.dialogue.hidden = false;
        snap.dialogue.scene_zoom_indicator_visible = false;
        snap.dialogue.scene_zoom_indicator_timer = 0.0;
        self.ui.dialogue = snap.dialogue.clone();
        self.sync_dialogue_style_context();
        self.stop_auto_mode();
        self.sync_skip_mode();
        self.reveal_all_text();
        self.ui.dialogue.can_rollback = !self.rollback_stack.is_empty();
        self.ui.choices.clear();
        self.waiting_click = true;
        self.waiting_transition = false;
        self.waiting_canvas = false;
        self.waiting_overlay_close = false;
        self.restore_extended_state_after_load_or_rollback();
        self.sync_script_canvas_view();
        self.pending_scene_transition = false;
        self.pending_hide_transition = false;
        self.pending_post_transition_pause = None;
        self.clear_sks_line_timers();
        self.after_rollback = true;
        self.pause_timer = None;
        self.pending_post_transition_pause = None;
        self.clear_sks_line_timers();
        self.current_say_snapshot = Some(snap.clone());
        self.emit_cinematic_video_sync();
        self.emit_anime_video_sync();
        if let Some(bgm) = snap.current_music {
            if self.current_music_spec.as_deref() != Some(bgm.as_str()) {
                let _ = self.audio.play_from_store(
                    self.assets.as_ref(),
                    AudioChannel::Music,
                    &bgm,
                    true,
                    0.3,
                    0.3,
                    1.0,
                );
                self.current_music_spec = Some(bgm);
            }
        } else if self.current_music_spec.is_some() {
            self.audio.stop(AudioChannel::Music, 0.3);
            self.current_music_spec = None;
        }
        self.sync_looping_sounds(snap.active_looping_sounds, true, 0.2);
    }

    fn handle_choice(&mut self, idx: usize) {
        if idx >= self.ui.choices.len() {
            return;
        }
        // 查找当前 PC 前一条 Menu 语句对应的分支 body，动态执行
        let menu_pc = self.pc.saturating_sub(1);
        let chosen_body = if let Some(FlatOp::Node {
            stmt: Stmt::Menu { items, .. },
            ..
        }) = self.ops.get(menu_pc)
        {
            let mut ctx = self.eval_ctx();
            let visible_items = self.filter_visible_menu_items(items, &mut ctx);
            visible_items.get(idx).map(|it| it.body.clone())
        } else {
            None
        };

        self.ui.choices.clear();
        if !self.ui.settings.skip_after_choices {
            self.toggle_skip_mode = false;
            self.sync_skip_mode();
        }
        self.waiting_click = false;
        self.after_rollback = false;
        if let Some(body) = chosen_body {
            // 临时在当前位置展开执行选中分支
            let return_pc = self.pc;
            let branch_start = self.ops.len();
            if let Some(menu_lbl) = self.label_for_pc(menu_pc) {
                self.pc_labels.push((branch_start, menu_lbl));
            }
            self.emit_nodes("<menu>", &body);
            self.ops.push(FlatOp::JumpUncond { target: return_pc });
            self.pc = branch_start;
        }
        self.step_until_wait();
    }

    pub fn step_until_wait(&mut self) {
        let mut guard = 0usize;
        while guard < 512 {
            guard += 1;
            if self.pc >= self.ops.len() {
                self.return_to_main_menu_clean(None);
                break;
            }

            // 对齐 Ren'Py `00sshtransition_ren.py`：
            // 当执行过 `scene` / `hide` 且后续不再是 `scene`/`show`/`hide`/`with`/`window` 时，
            // 自动触发默认转场（`_scene_transition = Fade(0.5, 0.0, 0.5)` / `hide_transition = Dissolve(0.5)`）。
            if self.pending_scene_transition || self.pending_hide_transition {
                let continues_or_ends_ssh = matches!(
                    self.ops.get(self.pc),
                    Some(FlatOp::Node {
                        stmt: Stmt::Scene { .. }
                            | Stmt::Show { .. }
                            | Stmt::Hide { .. }
                            | Stmt::With { .. }
                            | Stmt::Window { .. },
                        ..
                    })
                );
                if !continues_or_ends_ssh {
                    let seen_scene = self.pending_scene_transition;
                    self.pending_scene_transition = false;
                    self.pending_hide_transition = false;
                    if !self.is_fast_traversing() && !self.after_rollback {
                        let kind = if seen_scene {
                            TransitionKind::default_scene()
                        } else {
                            TransitionKind::default_hide()
                        };
                        self.ui.dialogue.visible = false;
                        if self.scene.trigger_transition(kind) {
                            self.waiting_transition = true;
                            break;
                        }
                    } else {
                        self.scene.clear_pending_transition_snapshot();
                    }
                }
            }

            let op = self.ops[self.pc].clone();
            self.pc += 1;

            match op {
                FlatOp::JumpUncond { target } => {
                    self.pc = target;
                }
                FlatOp::JumpIfFalse { condition, target } => {
                    let mut ctx = self.eval_ctx();
                    let truth = eval_expr(&condition, &mut ctx)
                        .map(|v| v.is_truthy())
                        .unwrap_or(false);
                    if !truth {
                        self.pc = target;
                    }
                }
                FlatOp::Node {
                    node_id,
                    stmt,
                    ..
                } => {
                    let should_wait = self.exec_stmt(&node_id, &stmt);
                    if should_wait {
                        break;
                    }
                }
            }
        }
    }

    /// 清空当前对白显示状态（切景/转场时防止上一场景的残留台词与说话人透出到新场景）。
    fn clear_dialogue_display(&mut self) {
        self.ui.dialogue.visible = false;
        self.ui.dialogue.speaker.clear();
        self.ui.dialogue.speaker_id.clear();
        self.ui.dialogue.speaker_color.clear();
        self.ui.dialogue.text.clear();
        self.ui.dialogue.full_text.clear();
        self.ui.dialogue.rich_text.clear();
        self.ui.dialogue.visible_chars = 0;
        self.ui.dialogue.typewriter_done = true;
        self.typewriter_accum = 0.0;
        self.typewriter_wait_timer = 0.0;
        self.typewriter_waits.clear();
        self.typewriter_instant_ranges.clear();
        self.active_sks_say = None;
    }

    fn exec_stmt(&mut self, node_id: &str, stmt: &Stmt) -> bool {
        let exec_pc = self.pc.saturating_sub(1);
        let mut ctx = self.eval_ctx();
        match stmt {
            Stmt::Scene {
                imspec,
                layer,
                with_expr,
                atl,
            } => {
                if let Some(flow_id) = self.flowchart_graph.node_for_pc(exec_pc).map(str::to_string)
                {
                    self.unlock_and_autosave_flowchart_node(&flow_id, exec_pc, true);
                }
                self.scene.apply_scene(
                    imspec.as_ref(),
                    layer.as_deref(),
                    atl,
                    &self.catalog,
                    &mut ctx,
                );
                self.clear_dialogue_display();
                if let Some(we) = with_expr {
                    self.pending_scene_transition = false;
                    self.pending_hide_transition = false;
                    if !self.is_fast_traversing() && !self.after_rollback {
                        if self.scene.trigger_with(we, &mut ctx) {
                            self.ui.dialogue.visible = false;
                            self.waiting_transition = true;
                            self.sync_extended_ui_state();
                            return true;
                        }
                    } else {
                        self.scene.clear_pending_transition_snapshot();
                    }
                } else {
                    self.pending_scene_transition = true;
                }
                self.sync_extended_ui_state();
                false
            }
            Stmt::Show {
                imspec,
                with_expr,
                atl,
            } => {
                self.scene.apply_show(imspec, atl, &self.catalog, &mut ctx);
                if let Some(we) = with_expr {
                    self.pending_scene_transition = false;
                    self.pending_hide_transition = false;
                    if !self.is_fast_traversing() && !self.after_rollback {
                        if self.scene.trigger_with(we, &mut ctx) {
                            self.ui.dialogue.visible = false;
                            self.waiting_transition = true;
                            return true;
                        }
                    } else {
                        self.scene.clear_pending_transition_snapshot();
                    }
                }
                false
            }
            Stmt::ShowLayer { layer, at, atl } => {
                self.scene
                    .apply_show_layer(layer, at, atl, &self.catalog, &mut ctx);
                false
            }
            Stmt::Hide {
                name,
                layer,
                with_expr,
            } => {
                self.scene.apply_hide(name, layer.as_deref());
                if let Some(we) = with_expr {
                    self.pending_scene_transition = false;
                    self.pending_hide_transition = false;
                    if !self.is_fast_traversing() && !self.after_rollback {
                        if self.scene.trigger_with(we, &mut ctx) {
                            self.ui.dialogue.visible = false;
                            self.waiting_transition = true;
                            self.sync_extended_ui_state();
                            return true;
                        }
                    } else {
                        self.scene.clear_pending_transition_snapshot();
                    }
                } else {
                    self.pending_hide_transition = true;
                }
                self.sync_extended_ui_state();
                false
            }
            Stmt::With { expr } => {
                self.pending_scene_transition = false;
                self.pending_hide_transition = false;
                if self.is_dialogue_shake_expr(expr) {
                    if !self.is_fast_traversing() && !self.after_rollback {
                        self.dialogue_shake_armed = true;
                        if self.ui.dialogue.visible {
                            self.ui.dialogue.dialogue_shake_nonce =
                                self.ui.dialogue.dialogue_shake_nonce.wrapping_add(1);
                        }
                    }
                    self.scene.clear_pending_transition_snapshot();
                    return false;
                }
                if !self.is_fast_traversing()
                    && (!self.after_rollback || self.is_squint_expr(expr))
                {
                    if self.scene.trigger_with(expr, &mut ctx) {
                        self.ui.dialogue.visible = false;
                        self.waiting_transition = true;
                        return true;
                    }
                } else {
                    self.scene.clear_pending_transition_snapshot();
                }
                false
            }
            Stmt::Play {
                channel,
                file,
                fadein,
                fadeout,
                looping,
                volume,
            } => {
                if let Ok(Value::Str(raw_spec)) = eval_expr(file, &mut ctx) {
                    let spec = self.resolve_audio_spec(channel, &raw_spec);
                    let ch = parse_channel(channel);
                    let fi = fadein
                        .as_ref()
                        .and_then(|e| eval_expr(e, &mut ctx).ok())
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0) as f32;
                    let fo = fadeout
                        .as_ref()
                        .and_then(|e| eval_expr(e, &mut ctx).ok())
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.2) as f32;
                    let vol = volume
                        .as_ref()
                        .and_then(|e| eval_expr(e, &mut ctx).ok())
                        .and_then(|v| v.as_f64())
                        .unwrap_or(1.0) as f32;
                    let lp = looping.unwrap_or(ch == AudioChannel::Music);
                    let _ = self.audio.play_from_store(
                        self.assets.as_ref(),
                        ch,
                        &spec,
                        lp,
                        fi,
                        fo,
                        vol,
                    );
                    if ch == AudioChannel::Music {
                        let clean = strip_audio_from_prefix(&spec).to_string();
                        self.record_seen_music_spec(&clean);
                        self.current_music_spec = Some(clean);
                    } else if ch == AudioChannel::Sound && lp {
                        self.record_active_looping_sound(&spec);
                    }
                }
                false
            }
            Stmt::Queue {
                channel,
                file,
                looping,
            } => {
                if channel == "music" {
                    if let Ok(Value::Str(raw_spec)) = eval_expr(file, &mut ctx) {
                        let spec = self.resolve_audio_spec(channel, &raw_spec);
                        self.record_seen_music_spec(&spec);
                        let _ = self.audio.queue_from_store(
                            self.assets.as_ref(),
                            &spec,
                            looping.unwrap_or(true),
                            1.0,
                        );
                    }
                }
                false
            }
            Stmt::Stop { channel, fadeout } => {
                let ch = parse_channel(channel);
                let fo = fadeout
                    .as_ref()
                    .and_then(|e| eval_expr(e, &mut ctx).ok())
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0) as f32;
                self.audio.stop(ch, fo);
                if ch == AudioChannel::Music {
                    self.current_music_spec = None;
                } else if ch == AudioChannel::Sound {
                    self.active_looping_sounds.clear();
                }
                false
            }
            Stmt::Voice { file } => {
                if let Ok(Value::Str(raw_path)) = eval_expr(file, &mut ctx) {
                    let resolved = self.resolve_audio_spec("voice", &raw_path);
                    self.pending_voice = Some(resolved);
                }
                false
            }
            Stmt::VoiceSustain => {
                self.voice_sustain = true;
                false
            }
            Stmt::Window { mode } => {
                self.pending_scene_transition = false;
                self.pending_hide_transition = false;
                self.scene.clear_pending_transition_snapshot();
                if mode == "hide" {
                    self.set_dialogue_hidden(true);
                    self.ui.dialogue.visible = false;
                } else {
                    self.set_dialogue_hidden(false);
                }
                false
            }
            Stmt::Pause { duration } => {
                if self.seeking_next_choice || (self.is_skipping() && duration.is_some()) {
                    return false;
                }
                self.ui.dialogue.visible = false;
                let dur = duration
                    .as_ref()
                    .and_then(|e| eval_expr(e, &mut ctx).ok())
                    .and_then(|v| v.as_f64())
                    .map(|f| f as f32);
                if let Some(d) = dur {
                    self.pause_timer = Some((d.max(0.05), false));
                } else {
                    self.waiting_click = true;
                }
                true
            }
            Stmt::NvlMode { mode, end } => {
                if *end || mode == "adv" || mode == "clear" {
                    self.ui.dialogue.nvl_mode = None;
                    self.ui.dialogue.nvl_entries.clear();
                    self.ui.dialogue.nvl_expected_lines.clear();
                    self.ui.dialogue.nvl_expected_line_count = 0;
                } else {
                    self.ui.dialogue.nvl_mode = Some(mode.clone());
                    self.ui.dialogue.nvl_entries.clear();
                    let expected = self.scan_nvl_block_expected_lines(self.pc, mode);
                    self.ui.dialogue.nvl_expected_line_count = expected.len();
                    self.ui.dialogue.nvl_expected_lines = expected;
                }
                false
            }
            Stmt::WebText { action } => {
                match action {
                    WebTextAction::Show {
                        text,
                        preset,
                        duration,
                    } => {
                        let default_dur = match preset.as_str() {
                            "near" => 1.9,
                            "shout" => 1.85,
                            _ => 2.0,
                        };
                        self.ui.dialogue.web_text = Some(strip_renpy_text_tags(text));
                        self.ui.dialogue.web_text_preset = Some(preset.clone());
                        self.ui.dialogue.web_text_duration =
                            duration.map(|d| d as f32).unwrap_or(default_dur).max(0.3);
                        self.ui.dialogue.web_text_elapsed = 0.0;
                    }
                    WebTextAction::Hide => {
                        self.ui.dialogue.web_text = None;
                        self.ui.dialogue.web_text_preset = None;
                        self.ui.dialogue.web_text_elapsed = 0.0;
                    }
                }
                false
            }
            Stmt::Say {
                who,
                what,
                with_expr,
            } => {
                // 将上一句完整展示时的快照推入回滚栈（保留上一句的场景、NVL状态与音乐，而非当前已被 scene/nvl 改变后的状态）
                if let Some(prev_snap) = self.current_say_snapshot.take() {
                    if self.rollback_stack.len() >= MAX_ROLLBACK {
                        self.rollback_stack.remove(0);
                    }
                    self.rollback_stack.push(prev_snap);
                }
                self.ui.dialogue.can_rollback = !self.rollback_stack.is_empty();

                let (speaker_name, speaker_color) = self.resolve_speaker(who.as_deref());

                let clean_text = strip_renpy_text_tags(what);
                let is_read = self.persistent.read_nodes.contains(node_id);
                self.persistent.read_nodes.insert(node_id.to_string());

                self.after_rollback = false;
                self.clear_sks_line_timers();
                self.scene.clear_pending_transition_snapshot();
                self.scene.on_dialogue_shown();
                if self.dialogue_shake_armed {
                    self.dialogue_shake_armed = false;
                    self.ui.dialogue.dialogue_shake_nonce =
                        self.ui.dialogue.dialogue_shake_nonce.wrapping_add(1);
                }
                self.ui.dialogue.visible = true;
                self.set_dialogue_hidden(false);
                self.ui.dialogue.speaker = speaker_name.clone();
                self.ui.dialogue.speaker_id = who.clone().unwrap_or_default();
                self.sync_dialogue_style_context();
                self.ui.dialogue.speaker_color = speaker_color.clone();
                self.ui.dialogue.full_text = clean_text.clone();
                self.ui.dialogue.rich_text = clean_text.clone();
                self.ui.dialogue.visible_chars = 0;
                self.ui.dialogue.text.clear();
                self.ui.dialogue.typewriter_done = clean_text.is_empty();
                self.ui.dialogue.is_read = is_read;
                self.typewriter_accum = 0.0;
                self.typewriter_wait_timer = 0.0;
                self.auto_timer = 0.0;

                if let Some(mode) = self.ui.dialogue.nvl_mode.clone() {
                    let is_float = matches!(mode.as_str(), "nvl3" | "nvl4" | "nvl5");
                    if is_float {
                        self.ui.dialogue.nvl_entries.clear();
                        self.ui.dialogue.nvl_float_seed =
                            self.ui.dialogue.nvl_float_seed.wrapping_add(1);
                    } else {
                        for prev in self.ui.dialogue.nvl_entries.iter_mut() {
                            prev.is_current = false;
                            prev.visible_chars = prev.text.chars().count();
                        }
                    }
                    let (entry_who, entry_text) =
                        self.format_nvl_entry_text(&mode, who.as_deref(), what);
                    if entry_text != self.ui.dialogue.full_text {
                        self.ui.dialogue.full_text = entry_text.clone();
                        self.ui.dialogue.rich_text = entry_text.clone();
                    }
                    self.ui.dialogue.nvl_entries.push(NvlEntry {
                        who: entry_who,
                        speaker_id: who.clone().unwrap_or_default(),
                        who_color: speaker_color,
                        rich_text: entry_text.clone(),
                        text: entry_text,
                        visible_chars: 0,
                        is_current: true,
                    });
                }

                // 快进或快穿到下一选项时立即展开整句文本，确保渲染帧绝不出现空对话框
                if self.is_fast_traversing() {
                    self.reveal_all_text();
                }

                // 播放关联语音
                let voice_played = self.pending_voice.take();
                if !self.seeking_next_choice {
                    if let Some(ref vp) = voice_played {
                        let voice_scale =
                            self.character_voice_scale(who.as_deref(), &speaker_name);
                        let _ = self.audio.play_from_store(
                            self.assets.as_ref(),
                            AudioChannel::Voice,
                            vp,
                            false,
                            0.0,
                            0.0,
                            voice_scale,
                        );
                    }
                }

                // 记录本句完整快照，供后续回滚与履历精准跳转使用
                let mut cur_dialogue_snap = self.ui.dialogue.clone();
                let total_chars = cur_dialogue_snap.full_text.chars().count();
                cur_dialogue_snap.visible_chars = total_chars;
                cur_dialogue_snap.text = cur_dialogue_snap.full_text.clone();
                cur_dialogue_snap.typewriter_done = true;
                if let Some(last) = cur_dialogue_snap.nvl_entries.last_mut() {
                    last.visible_chars = total_chars;
                }
                let hist_idx = self.ui.history.len();
                self.ui.history.push(HistoryEntry {
                    index: hist_idx,
                    speaker: speaker_name,
                    text: clean_text,
                    voice: voice_played,
                    can_jump: true,
                    time_label: "刚刚".into(),
                });
                let cur_snap = RollbackSnapshot {
                    pc: self.pc,
                    call_stack: self.call_stack.clone(),
                    vars: self.vars.clone(),
                    scene: self.settled_scene_for_snapshot(),
                    dialogue: cur_dialogue_snap,
                    current_music: self.current_music_spec.clone(),
                    active_looping_sounds: self.active_looping_sounds.clone(),
                    history_len: hist_idx + 1,
                };
                self.current_say_snapshot = Some(cur_snap.clone());
                self.push_history_snapshot(cur_snap);
                self.history_timestamps.push(Some(current_unix_secs()));

                if let Some(we) = with_expr {
                    if !self.is_fast_traversing() {
                        if self.is_dialogue_shake_expr(we) {
                            self.ui.dialogue.dialogue_shake_nonce =
                                self.ui.dialogue.dialogue_shake_nonce.wrapping_add(1);
                        } else {
                            self.scene.trigger_with(we, &mut ctx);
                            if self.is_squint_expr(we) {
                                self.scene.on_dialogue_shown();
                            }
                        }
                    }
                }

                self.waiting_click = true;
                true
            }
            Stmt::Menu { items, caption, .. } => {
                // 遇到分支选项立即停止自动播放（对齐原版 AutoPlayManager.forceStopOnBlocking）
                self.stop_auto_mode();
                if self.try_intercept_extended_menu(items) {
                    if let Some(flow_id) =
                        self.flowchart_graph.node_for_pc(exec_pc).map(str::to_string)
                    {
                        self.unlock_and_autosave_flowchart_node(&flow_id, exec_pc, true);
                    }
                    return true;
                }
                if let Some((who, text)) = caption {
                    let (speaker, _) = self.resolve_speaker(who.as_deref());
                    let loc = self.localize_text(text);
                    let clean = strip_renpy_text_tags(&clean_rich_text(&loc));
                    self.ui.dialogue.speaker = speaker;
                    self.ui.dialogue.speaker_id = who.clone().unwrap_or_default();
                    self.ui.dialogue.full_text = clean.clone();
                    self.ui.dialogue.rich_text = clean;
                    self.reveal_all_text();
                }
                self.sync_dialogue_style_context();
                let visible_items: Vec<String> = self
                    .filter_visible_menu_items(items, &mut ctx)
                    .into_iter()
                    .map(|it| {
                        let loc = self.localize_text(&it.caption);
                        strip_renpy_text_tags(&clean_rich_text(&loc))
                    })
                    .collect();
                self.ui.choices = visible_items
                    .into_iter()
                    .enumerate()
                    .map(|(i, caption)| ChoiceItem { index: i, caption })
                    .collect();
                if let Some(flow_id) = self.flowchart_graph.node_for_pc(exec_pc).map(str::to_string)
                {
                    self.unlock_and_autosave_flowchart_node(&flow_id, exec_pc, true);
                }
                self.waiting_click = true;
                true
            }
            Stmt::Jump { target, .. } => {
                if let Some(&dest) = self.labels.get(target) {
                    let prev_ch = self
                        .label_for_pc(exec_pc)
                        .and_then(|l| self.flowchart_graph.chapter_for_label(&l).map(str::to_string));
                    let next_ch = self
                        .flowchart_graph
                        .chapter_for_label(target)
                        .map(str::to_string);
                    if let (Some(pch), Some(nch)) = (prev_ch, next_ch) {
                        if pch != nch {
                            if let Some(end_id) = self.flowchart_graph.chapter_end_node_id(&pch) {
                                let safe_pc = self
                                    .current_say_snapshot
                                    .as_ref()
                                    .map(|s| s.pc.saturating_sub(1))
                                    .unwrap_or(exec_pc);
                                self.unlock_and_autosave_flowchart_node(&end_id, safe_pc, true);
                            }
                        }
                    }
                    if let Some(title) = Self::chapter_title_for_label(target) {
                        self.ui.chapter_title = title;
                    }
                    let dest_file = match self.ops.get(dest) {
                        Some(FlatOp::Node { file, .. }) => Some(file.clone()),
                        _ => None,
                    };
                    self.mark_chapter_continuation_started_for_target(
                        Some(target),
                        dest_file.as_deref(),
                    );
                    self.unlock_flowchart_for_label(target);
                    self.pc = dest;
                    false
                } else {
                    self.return_to_main_menu_clean(Some(&format!(
                        "目标段落 {target} 未找到，已返回主菜单"
                    )));
                    true
                }
            }
            Stmt::Call { target, .. } => {
                if let Some(&dest) = self.labels.get(target) {
                    self.unlock_flowchart_for_label(target);
                    self.call_stack.push(self.pc);
                    self.pc = dest;
                }
                false
            }
            Stmt::Return { .. } => {
                if let Some(ret) = self.call_stack.pop() {
                    self.pc = ret;
                    false
                } else {
                    let safe_pc = self
                        .current_say_snapshot
                        .as_ref()
                        .map(|s| s.pc.saturating_sub(1))
                        .unwrap_or(exec_pc);
                    if let Some(ending_id) =
                        self.flowchart_graph.node_for_pc(exec_pc).map(str::to_string)
                    {
                        self.unlock_and_autosave_flowchart_node(&ending_id, safe_pc, true);
                    }
                    if let Some(ch_id) = self
                        .label_for_pc(exec_pc)
                        .and_then(|l| self.flowchart_graph.chapter_for_label(&l).map(str::to_string))
                    {
                        if let Some(end_id) = self.flowchart_graph.chapter_end_node_id(&ch_id) {
                            self.unlock_and_autosave_flowchart_node(&end_id, safe_pc, true);
                        }
                    }
                    self.return_to_main_menu_clean(None);
                    true
                }
            }
            Stmt::Dollar { parsed, .. } => self.exec_dollar(parsed),
            Stmt::SksScene {
                background,
                layers,
                timer,
                transition,
                animation,
                repeat_count,
                fx,
            } => {
                if let Some(flow_id) = self.flowchart_graph.node_for_pc(exec_pc).map(str::to_string)
                {
                    self.unlock_and_autosave_flowchart_node(&flow_id, exec_pc, true);
                }
                self.pending_scene_transition = false;
                self.pending_hide_transition = false;
                self.pending_post_transition_pause = None;
                let (prev_has_bg, prev_has_cg, prev_bg_name) = self.scene.current_sks_scene_info();
                let raw_bg = if !background.trim().is_empty() {
                    background.as_str()
                } else {
                    layers.first().map(String::as_str).unwrap_or("")
                };
                let new_bg_key = raw_bg
                    .split_once(':')
                    .map_or(raw_bg, |(name, _)| name)
                    .trim()
                    .to_ascii_lowercase();
                let is_initial = !prev_has_bg && !prev_has_cg;
                let is_same_bg = prev_bg_name
                    .as_deref()
                    .is_some_and(|p| !new_bg_key.is_empty() && p.eq_ignore_ascii_case(&new_bg_key));
                let prev_is_cg = prev_has_cg
                    || prev_bg_name
                        .as_deref()
                        .is_some_and(|p| p.to_ascii_lowercase().contains("cg"));
                let new_is_cg = new_bg_key.contains("cg");
                self.scene.apply_sks_scene(
                    background,
                    layers,
                    animation.as_deref(),
                    *repeat_count,
                    &self.catalog,
                    &mut ctx,
                );
                self.record_seen_sks_scene(background, layers);
                if let Some(fx_str) = fx.as_deref() {
                    self.scene.apply_sks_fx(fx_str);
                }
                self.sync_extended_ui_state();
                let mut wait_trans = false;
                if self.is_fast_traversing() || self.after_rollback {
                    self.scene.clear_pending_transition_snapshot();
                } else if let Some(tr) = transition.as_deref() {
                    match parse_sks_transition_with_aliases(
                        tr,
                        &self.project_config.transition_aliases,
                    ) {
                        None => self.scene.clear_pending_transition_snapshot(),
                        Some(kind) => {
                            if is_same_bg
                                && !prev_has_cg
                                && matches!(kind, TransitionKind::Dissolve { .. })
                            {
                                self.scene.clear_pending_transition_snapshot();
                            } else if self.scene.trigger_transition(kind) {
                                self.ui.dialogue.visible = false;
                                self.waiting_transition = true;
                                wait_trans = true;
                            }
                        }
                    }
                } else if is_initial || (is_same_bg && !prev_has_cg) {
                    self.scene.clear_pending_transition_snapshot();
                } else {
                    let default_kind = if prev_is_cg && new_is_cg {
                        Some(TransitionKind::Dissolve { duration: 0.8 })
                    } else if self.scene.default_transition.is_some() {
                        self.scene.resolve_default_scene_transition()
                    } else {
                        Some(TransitionKind::Fade {
                            out_time: 0.4,
                            hold_time: 0.0,
                            in_time: 0.4,
                            color: [0.0, 0.0, 0.0, 1.0],
                        })
                    };
                    if let Some(kind) = default_kind {
                        if self.scene.trigger_transition(kind) {
                            self.ui.dialogue.visible = false;
                            self.waiting_transition = true;
                            wait_trans = true;
                        } else {
                            self.scene.clear_pending_transition_snapshot();
                        }
                    } else {
                        self.scene.clear_pending_transition_snapshot();
                    }
                }
                if !is_same_bg || prev_has_cg || wait_trans || timer.is_some() {
                    self.clear_dialogue_display();
                }
                self.sync_extended_ui_state();
                if let Some(t) = *timer {
                    if !self.is_fast_traversing() && t > 0.01 {
                        if wait_trans {
                            self.pending_post_transition_pause = Some(t as f32);
                        } else {
                            self.ui.dialogue.visible = false;
                            self.pause_timer = Some((t as f32, false));
                            return true;
                        }
                    }
                }
                wait_trans
            }
            Stmt::SksShow {
                character,
                pose,
                expression,
                position,
                animation,
                repeat_count,
            } => {
                self.scene.apply_sks_show(
                    character,
                    pose.as_deref(),
                    expression.as_deref(),
                    position.as_deref(),
                    animation.as_deref(),
                    *repeat_count,
                    &self.catalog,
                    &mut ctx,
                );
                self.record_seen_sks_character(character, pose.as_deref(), expression.as_deref());
                self.scene.clear_pending_transition_snapshot();
                false
            }
            Stmt::SksCg {
                character,
                pose,
                expression,
                position,
                transition,
                animation,
                repeat_count,
            } => {
                self.pending_scene_transition = false;
                self.pending_hide_transition = false;
                let (_, prev_has_cg, _) = self.scene.current_sks_scene_info();
                let new_cg_resource_id = self
                    .catalog
                    .sks_characters
                    .get(character)
                    .map(|d| d.resource_id.as_str())
                    .unwrap_or(character);
                let is_same_cg = self
                    .scene
                    .layers
                    .get("master")
                    .and_then(|objs| objs.iter().find(|o| !o.hiding && o.is_cg))
                    .is_some_and(|o| {
                        o.tag.eq_ignore_ascii_case(character)
                            || o.sks_resource_id
                                .as_deref()
                                .is_some_and(|r| r.eq_ignore_ascii_case(new_cg_resource_id))
                    });
                self.scene.apply_sks_cg(
                    character,
                    pose.as_deref(),
                    expression.as_deref(),
                    position.as_deref(),
                    animation.as_deref(),
                    *repeat_count,
                    &self.catalog,
                    &mut ctx,
                );
                self.record_seen_sks_cg(character, pose.as_deref(), expression.as_deref());
                if self.is_fast_traversing() || self.after_rollback {
                    self.scene.clear_pending_transition_snapshot();
                } else if let Some(tr) = transition.as_deref() {
                    if let Some(kind) = parse_sks_transition_with_aliases(
                        tr,
                        &self.project_config.transition_aliases,
                    ) {
                        if self.scene.trigger_transition(kind) {
                            self.ui.dialogue.visible = false;
                            self.waiting_transition = true;
                            self.sync_extended_ui_state();
                            return true;
                        }
                    } else {
                        self.scene.clear_pending_transition_snapshot();
                    }
                } else if !prev_has_cg || !is_same_cg {
                    if self
                        .scene
                        .trigger_transition(TransitionKind::Dissolve { duration: 0.8 })
                    {
                        self.ui.dialogue.visible = false;
                        self.waiting_transition = true;
                        self.sync_extended_ui_state();
                        return true;
                    }
                    self.scene.clear_pending_transition_snapshot();
                } else {
                    self.scene.clear_pending_transition_snapshot();
                }
                self.sync_extended_ui_state();
                false
            }
            Stmt::SksHide {
                character,
                immediate,
            } => {
                let canvas_matched = self
                    .scene
                    .active_canvas
                    .as_ref()
                    .is_some_and(|c| c.id.eq_ignore_ascii_case(character.trim()));
                self.scene
                    .apply_sks_hide(character, *immediate, &self.catalog);
                if canvas_matched {
                    self.scene.clear_script_canvas();
                    self.waiting_canvas = false;
                    self.sync_script_canvas_view();
                } else if self.scene.active_canvas.is_none() && self.ui.script_canvas.is_some() {
                    self.waiting_canvas = false;
                    self.sync_script_canvas_view();
                }
                self.scene.clear_pending_transition_snapshot();
                self.sync_extended_ui_state();
                false
            }
            Stmt::SksMovie { file, timer, .. } => {
                let resolved_rel = self
                    .catalog
                    .sks_assets
                    .find_movie(file)
                    .map(str::to_string)
                    .unwrap_or_else(|| file.clone());
                self.record_seen_film(file, &resolved_rel);
                if let Some(full) = self.assets.resolve_disk_path(&resolved_rel) {
                    self.ui.dialogue.visible = false;
                    self.ui.video_playing = true;
                    self.ui.screen = ActiveScreen::VideoCutscene;
                    self.pending_events.push(UiEvent::PlayVideo {
                        path: full.to_string_lossy().into_owned(),
                        looping: false,
                    });
                    return true;
                }
                if let Some(t) = *timer {
                    if !self.is_fast_traversing() && t > 0.01 {
                        self.pause_timer = Some((t as f32, false));
                        return true;
                    }
                }
                false
            }
            Stmt::SksAnime {
                name,
                looping,
                keep,
                transition,
                timer,
            } => {
                self.scene
                    .apply_sks_anime(name, *looping, *keep, *timer, &self.catalog);
                self.emit_anime_video_sync();
                if let Some(tr) = transition.as_deref() {
                    if !self.is_fast_traversing() && !self.after_rollback {
                        if let Some(kind) = parse_sks_transition_with_aliases(
                            tr,
                            &self.project_config.transition_aliases,
                        ) {
                            if self.scene.trigger_transition(kind) {
                                self.waiting_transition = true;
                                return true;
                            }
                        }
                    }
                }
                self.scene.clear_pending_transition_snapshot();
                false
            }
            Stmt::SksStopAnime => {
                self.scene.stop_sks_anime();
                self.pending_events.push(UiEvent::StopAnimeVideo);
                false
            }
            Stmt::SksCanvas { id } => {
                match id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(cid) => {
                        return self.exec_extended_canvas_play(&[(
                            "id".to_string(),
                            cid.to_string(),
                        )]);
                    }
                    None => {
                        let prev_id = self
                            .scene
                            .active_canvas
                            .as_ref()
                            .map(|c| c.id.clone())
                            .or_else(|| self.ui.script_canvas.as_ref().map(|c| c.id.clone()));
                        self.scene.clear_script_canvas();
                        self.clear_script_canvas_custom_params(prev_id.as_deref());
                        self.waiting_canvas = false;
                        self.sync_script_canvas_view();
                        return false;
                    }
                }
            }
            Stmt::SksFx { filter } => {
                self.scene.apply_sks_fx(filter);
                false
            }
            Stmt::SksShake {
                duration,
                intensity,
                target,
            } => {
                if !self.is_fast_traversing() {
                    self.scene
                        .apply_sks_shake(*duration, *intensity, target.as_deref());
                }
                false
            }
            Stmt::SksApiCall { name, params } => {
                if let Some(should_wait) = self.try_exec_extended_api_call(name, params) {
                    return should_wait;
                }
                let lower = extended::resolve_script_api_name(
                    &self.project_config.script_extensions,
                    name,
                );
                if lower == "chapter.complete" || lower.ends_with(".chapter.complete") {
                    let chapter_id = params
                        .iter()
                        .find(|(k, _)| {
                            k.eq_ignore_ascii_case("id") || k.eq_ignore_ascii_case("chapter")
                        })
                        .or_else(|| params.first())
                        .map(|(_, v)| v.trim().to_string())
                        .filter(|s| !s.is_empty());
                    self.vars
                        .insert(format!("sks.api.{name}"), Value::Bool(true));
                    for (k, v) in params {
                        self.vars
                            .insert(format!("sks.api.{name}.{k}"), Value::Str(v.clone()));
                    }
                    if let Some(id) = chapter_id {
                        self.persistent
                            .data
                            .insert(format!("chapter{id}_completed"), Value::Bool(true));
                        self.mark_persistent_dirty();
                        self.flush_persistent();
                        self.refresh_has_continue_save();
                    }
                } else if lower.contains("achievement") {
                    let ach_id = params
                        .iter()
                        .find(|(k, _)| k == "id" || k == "achievement")
                        .or_else(|| params.first())
                        .map(|(_, v)| v.clone());
                    if lower.contains("unlock") {
                        if let Some(id) = ach_id {
                            let _ = self.platform.unlock_achievement(&id);
                            self.persistent
                                .data
                                .insert(format!("achievement.{id}"), Value::Bool(true));
                            self.flush_persistent();
                        }
                    } else if lower.contains("clear") {
                        if let Some(id) = ach_id {
                            self.persistent.data.remove(&format!("achievement.{id}"));
                            self.flush_persistent();
                        }
                    }
                } else {
                    self.vars
                        .insert(format!("sks.api.{name}"), Value::Bool(true));
                    for (k, v) in params {
                        self.vars
                            .insert(format!("sks.api.{name}.{k}"), Value::Str(v.clone()));
                    }
                }
                false
            }
            Stmt::SksSay(s) => {
                // 条件对白：`... if var true|false`（未声明变量默认 false）
                if let Some((ref var_name, expected)) = s.condition {
                    let actual = self
                        .vars
                        .get(var_name)
                        .or_else(|| self.persistent.data.get(var_name))
                        .map(Value::is_truthy)
                        .unwrap_or(false);
                    if actual != expected {
                        return false;
                    }
                }

                // 推入上一句快照到回滚栈
                if let Some(prev_snap) = self.current_say_snapshot.take() {
                    if self.rollback_stack.len() >= MAX_ROLLBACK {
                        self.rollback_stack.remove(0);
                    }
                    self.rollback_stack.push(prev_snap);
                }
                self.ui.dialogue.can_rollback = !self.rollback_stack.is_empty();

                self.clear_sks_line_timers();

                // 行内角色姿态/表情/站位/动画/时序差分更新
                if let Some(ref ch) = s.character {
                    let has_stage_update = s.pose.is_some()
                        || s.expression.is_some()
                        || s.position.is_some()
                        || s.animation.is_some()
                        || s.timed_expression.is_some();
                    if has_stage_update {
                        let initial_expr = s
                            .timed_expression
                            .as_ref()
                            .map(|(start, _, _)| start.as_str())
                            .or(s.expression.as_deref());
                        self.scene.apply_sks_show(
                            ch,
                            s.pose.as_deref(),
                            initial_expr,
                            s.position.as_deref(),
                            s.animation.as_deref(),
                            s.repeat_count,
                            &self.catalog,
                            &mut ctx,
                        );
                        self.record_seen_sks_character(ch, s.pose.as_deref(), initial_expr);
                        if let Some((_, delay, ref end_expr)) = s.timed_expression {
                            if delay <= 0.0 || self.is_fast_traversing() {
                                self.scene.apply_sks_show(
                                    ch,
                                    s.pose.as_deref(),
                                    Some(end_expr.as_str()),
                                    None,
                                    None,
                                    None,
                                    &self.catalog,
                                    &mut ctx,
                                );
                                self.record_seen_sks_character(
                                    ch,
                                    s.pose.as_deref(),
                                    Some(end_expr.as_str()),
                                );
                            } else {
                                self.timed_expression_timer = Some((
                                    ch.clone(),
                                    s.pose.clone(),
                                    end_expr.clone(),
                                    delay as f32,
                                ));
                            }
                        }
                    }
                }
                // 旁白尾随角色控制：`"..." heroine normal [an ...]`
                if let Some(ref tc) = s.tail_character {
                    self.scene.apply_sks_show(
                        tc,
                        s.tail_pose.as_deref(),
                        s.tail_expression.as_deref(),
                        None,
                        s.tail_animation.as_deref(),
                        s.tail_repeat_count,
                        &self.catalog,
                        &mut ctx,
                    );
                    self.record_seen_sks_character(
                        tc,
                        s.tail_pose.as_deref(),
                        s.tail_expression.as_deref(),
                    );
                }

                let (speaker_name, speaker_color) = self.resolve_speaker(s.character.as_deref());
                let localized = self.localize_text(&s.dialogue);
                let (clean_text, rich_text, waits, instant_ranges) =
                    Self::prepare_sks_rich_dialogue(&localized);
                let is_read = self.persistent.read_nodes.contains(node_id);
                self.persistent.read_nodes.insert(node_id.to_string());

                self.after_rollback = false;
                self.scene.clear_pending_transition_snapshot();
                self.scene.on_dialogue_shown();
                let tag_shake = s
                    .dialogue_tag
                    .as_deref()
                    .is_some_and(|t| t.trim().to_ascii_lowercase().starts_with("shake"));
                if self.dialogue_shake_armed || (tag_shake && !self.is_fast_traversing()) {
                    self.dialogue_shake_armed = false;
                    self.ui.dialogue.dialogue_shake_nonce =
                        self.ui.dialogue.dialogue_shake_nonce.wrapping_add(1);
                }

                self.ui.dialogue.visible = true;
                self.set_dialogue_hidden(false);
                self.ui.dialogue.speaker = speaker_name.clone();
                self.ui.dialogue.speaker_id = s.character.clone().unwrap_or_default();
                self.sync_dialogue_style_context();
                let dialogue_tags = if !s.dialogue_tags.is_empty() {
                    s.dialogue_tags.clone()
                } else if let Some(t) = s.dialogue_tag.as_ref().filter(|x| !x.trim().is_empty()) {
                    vec![t.clone()]
                } else {
                    Vec::new()
                };
                let (playback_mode, protagonist_expr, protagonist_secondary_expr) =
                    extended::resolve_dialogue_playback_and_expression(
                        &self.project_config.dialogue_ext,
                        &self.ui.dialogue.speaker_id,
                        &dialogue_tags,
                    );
                self.ui.dialogue.dialogue_tags = dialogue_tags;
                self.ui.dialogue.playback_mode = playback_mode;
                self.ui.dialogue.protagonist_expression = protagonist_expr;
                self.ui.dialogue.protagonist_secondary_expression = protagonist_secondary_expr;
                self.extended_rt.cinematic_auto_timer = 0.0;
                self.ui.dialogue.speaker_color = speaker_color.clone();
                self.ui.dialogue.full_text = clean_text.clone();
                self.ui.dialogue.rich_text = rich_text.clone();
                self.ui.dialogue.visible_chars = 0;
                self.ui.dialogue.text.clear();
                self.ui.dialogue.typewriter_done = clean_text.is_empty();
                self.ui.dialogue.is_read = is_read;
                self.typewriter_accum = 0.0;
                self.typewriter_wait_timer = 0.0;
                self.typewriter_waits = waits;
                self.typewriter_instant_ranges = instant_ranges;
                self.active_sks_say = Some(s.clone());
                self.auto_timer = 0.0;
                self.sync_extended_ui_state();

                if let Some(mode) = self.ui.dialogue.nvl_mode.clone() {
                    let is_single = matches!(mode.as_str(), "nvl3" | "nvl4" | "nvl5");
                    if is_single {
                        self.ui.dialogue.nvl_entries.clear();
                        self.ui.dialogue.nvl_float_seed =
                            self.ui.dialogue.nvl_float_seed.wrapping_add(1);
                    } else {
                        for prev in self.ui.dialogue.nvl_entries.iter_mut() {
                            prev.is_current = false;
                            prev.visible_chars = prev.text.chars().count();
                        }
                    }
                    let entry_who = if matches!(mode.as_str(), "nvl2" | "nvl6" | "nvl3" | "nvl4" | "nvl5") {
                        String::new()
                    } else {
                        speaker_name.clone()
                    };
                    self.ui.dialogue.nvl_entries.push(NvlEntry {
                        who: entry_who,
                        speaker_id: s.character.clone().unwrap_or_default(),
                        who_color: speaker_color,
                        text: clean_text.clone(),
                        rich_text,
                        visible_chars: 0,
                        is_current: true,
                    });
                }

                // 快进或快穿到下一选项时立即展开整句文本，确保渲染帧绝不出现空对话框
                if self.is_fast_traversing() {
                    self.reveal_all_text();
                }

                let voice_played = self.pending_voice.take();
                if !self.seeking_next_choice {
                    if let Some(ref vp) = voice_played {
                        let voice_scale =
                            self.character_voice_scale(s.character.as_deref(), &speaker_name);
                        let _ = self.audio.play_from_store(
                            self.assets.as_ref(),
                            AudioChannel::Voice,
                            vp,
                            false,
                            0.0,
                            0.0,
                            voice_scale,
                        );
                    }
                }

                let mut cur_dialogue_snap = self.ui.dialogue.clone();
                let total_chars = cur_dialogue_snap.full_text.chars().count();
                cur_dialogue_snap.visible_chars = total_chars;
                cur_dialogue_snap.text = cur_dialogue_snap.full_text.clone();
                cur_dialogue_snap.typewriter_done = true;
                if let Some(last) = cur_dialogue_snap.nvl_entries.last_mut() {
                    last.visible_chars = total_chars;
                }
                let hist_idx = self.ui.history.len();
                self.ui.history.push(HistoryEntry {
                    index: hist_idx,
                    speaker: speaker_name,
                    text: clean_text,
                    voice: voice_played,
                    can_jump: true,
                    time_label: "刚刚".into(),
                });
                let cur_snap = RollbackSnapshot {
                    pc: self.pc,
                    call_stack: self.call_stack.clone(),
                    vars: self.vars.clone(),
                    scene: self.settled_scene_for_snapshot(),
                    dialogue: cur_dialogue_snap,
                    current_music: self.current_music_spec.clone(),
                    active_looping_sounds: self.active_looping_sounds.clone(),
                    history_len: hist_idx + 1,
                };
                self.current_say_snapshot = Some(cur_snap.clone());
                self.push_history_snapshot(cur_snap);
                self.history_timestamps.push(Some(current_unix_secs()));

                self.waiting_click = true;
                true
            }
            _ => false,
        }
    }

    fn exec_dollar(&mut self, stmt: &DollarStmt) -> bool {
        let mut ctx = self.eval_ctx();
        match stmt {
            DollarStmt::Assign { target, value } => {
                // 识别 `current_pos = renpy.music.get_pos(...)`
                let val = if is_renpy_music_get_pos(value) {
                    Value::Float(self.audio.music_position_secs())
                } else {
                    eval_expr(value, &mut ctx).unwrap_or(Value::None)
                };
                if target == "save_name" {
                    if let Value::Str(ref s) = val {
                        self.ui.chapter_title = s.clone();
                    }
                }
                if let Some(pkey) = target.strip_prefix("persistent.") {
                    self.persistent.data.insert(pkey.to_string(), val);
                    self.sync_unlock_and_theme_state();
                    self.flush_persistent();
                } else {
                    self.vars.insert(target.clone(), val);
                    self.sync_dialogue_style_context();
                }
                false
            }
            DollarStmt::AugAssign { target, op, value } => {
                let lhs = Expr::Ident(target.clone());
                let combined = Expr::Binary {
                    op: *op,
                    left: Box::new(lhs),
                    right: Box::new(value.clone()),
                };
                if let Ok(val) = eval_expr(&combined, &mut ctx) {
                    if let Some(pkey) = target.strip_prefix("persistent.") {
                        self.persistent.data.insert(pkey.to_string(), val);
                        self.sync_unlock_and_theme_state();
                        self.flush_persistent();
                    } else {
                        self.vars.insert(target.clone(), val);
                        self.sync_dialogue_style_context();
                    }
                }
                false
            }
            DollarStmt::Expr(expr) => {
                if let Expr::Call {
                    callee,
                    args,
                    kwargs,
                } = expr
                {
                    let name = expr_dotted_name(callee);
                    let (canonical, variant) = {
                        let (c, v) = self.resolve_command_alias(&name);
                        (c.to_string(), v.map(str::to_string))
                    };
                    let eval_arg = |i: usize, ctx: &mut MapEvalContext| -> Option<Value> {
                        args.get(i).and_then(|e| eval_expr(e, ctx).ok())
                    };
                    let eval_kw = |k: &str, ctx: &mut MapEvalContext| -> Option<Value> {
                        kwargs
                            .iter()
                            .find(|(key, _)| key == k)
                            .and_then(|(_, e)| eval_expr(e, ctx).ok())
                    };
                    match canonical.as_str() {
                        "renpy.pause" => {
                            self.ui.dialogue.visible = false;
                            let dur = eval_arg(0, &mut ctx)
                                .and_then(|v| v.as_f64())
                                .unwrap_or(1.0) as f32;
                            let hard = eval_kw("hard", &mut ctx)
                                .map(|v| v.is_truthy())
                                .unwrap_or(false);
                            self.pause_timer = Some((dur.max(0.05), hard));
                            return true;
                        }
                        "renpy.music.play" => {
                            if let Some(Value::Str(spec)) = eval_arg(0, &mut ctx) {
                                let fi = eval_kw("fadein", &mut ctx)
                                    .and_then(|v| v.as_f64())
                                    .unwrap_or(0.0) as f32;
                                let fo = eval_kw("fadeout", &mut ctx)
                                    .and_then(|v| v.as_f64())
                                    .unwrap_or(0.2) as f32;
                                let lp = eval_kw("loop", &mut ctx)
                                    .map(|v| v.is_truthy())
                                    .unwrap_or(true);
                                let _ = self.audio.play_from_store(
                                    self.assets.as_ref(),
                                    AudioChannel::Music,
                                    &spec,
                                    lp,
                                    fi,
                                    fo,
                                    1.0,
                                );
                                self.current_music_spec =
                                    Some(strip_audio_from_prefix(&spec).to_string());
                            }
                            return false;
                        }
                        "renpy.music.stop" => {
                            let fo = eval_kw("fadeout", &mut ctx)
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.0) as f32;
                            self.audio.stop(AudioChannel::Music, fo);
                            self.current_music_spec = None;
                            return false;
                        }
                        "renpy.sound.play" => {
                            if let Some(Value::Str(raw_spec)) = eval_arg(0, &mut ctx) {
                                let spec = self.resolve_audio_spec("sound", &raw_spec);
                                let fi = eval_kw("fadein", &mut ctx)
                                    .and_then(|v| v.as_f64())
                                    .unwrap_or(0.0) as f32;
                                let fo = eval_kw("fadeout", &mut ctx)
                                    .and_then(|v| v.as_f64())
                                    .unwrap_or(0.0) as f32;
                                let lp = eval_kw("loop", &mut ctx)
                                    .map(|v| v.is_truthy())
                                    .unwrap_or(false);
                                let _ = self.audio.play_from_store(
                                    self.assets.as_ref(),
                                    AudioChannel::Sound,
                                    &spec,
                                    lp,
                                    fi,
                                    fo,
                                    1.0,
                                );
                                if lp {
                                    self.record_active_looping_sound(&spec);
                                }
                            }
                            return false;
                        }
                        "renpy.sound.stop" => {
                            let fo = eval_kw("fadeout", &mut ctx)
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.0) as f32;
                            self.audio.stop(AudioChannel::Sound, fo);
                            self.active_looping_sounds.clear();
                            return false;
                        }
                        "opening_film_play" | "renpy.movie_cutscene" => {
                            return self.trigger_opening_video();
                        }
                        "ending_film_play" => {
                            return self.trigger_ending_video();
                        }
                        "ending_film_clear" => {
                            self.ui.video_playing = false;
                            self.ui.video_skip_hint = None;
                            self.video_skip_arm_timer = 0.0;
                            self.pending_events.push(UiEvent::StopVideo);
                            return false;
                        }
                        "cinematic_video_show" => {
                            if let Some(Value::Str(clip_id)) = eval_arg(0, &mut ctx) {
                                if let Some((rel_path, def_preset, def_opacity)) =
                                    self.lookup_cinematic_clip(&clip_id)
                                {
                                    let preset = eval_kw("preset", &mut ctx)
                                        .or_else(|| eval_arg(1, &mut ctx))
                                        .and_then(|v| match v {
                                            Value::Str(s) if !s.is_empty() => Some(s),
                                            _ => None,
                                        })
                                        .unwrap_or(def_preset);
                                    let preset_params = CinematicPresetParams::from_name(&preset);
                                    let opacity = eval_kw("opacity", &mut ctx)
                                        .or_else(|| eval_arg(2, &mut ctx))
                                        .and_then(|v| v.as_f64())
                                        .map(|f| f as f32)
                                        .unwrap_or(if def_opacity > 0.0 {
                                            def_opacity
                                        } else {
                                            preset_params.default_opacity
                                        });
                                    let fade = eval_kw("fade", &mut ctx)
                                        .and_then(|v| v.as_f64())
                                        .map(|f| f as f32)
                                        .unwrap_or(0.36)
                                        .max(0.0);
                                    let looping = eval_kw("loop", &mut ctx)
                                        .map(|v| v.is_truthy())
                                        .unwrap_or(true);
                                    let playback_rate = eval_kw("playback_rate", &mut ctx)
                                        .and_then(|v| v.as_f64())
                                        .map(|f| f as f32)
                                        .unwrap_or(1.0)
                                        .clamp(0.1, 4.0);
                                    let start_secs = eval_kw("start", &mut ctx)
                                        .and_then(|v| v.as_f64())
                                        .map(|f| f as f32)
                                        .unwrap_or(0.0)
                                        .max(0.0);
                                    let instant = self.is_skipping()
                                        || eval_kw("instant", &mut ctx)
                                            .map(|v| v.is_truthy())
                                            .unwrap_or(false);
                                    self.cinematic_nonce = self.cinematic_nonce.wrapping_add(1);
                                    let nonce = self.cinematic_nonce;
                                    self.scene.cinematic_video = Some(CinematicVideoState {
                                        clip_id,
                                        path: rel_path,
                                        preset,
                                        opacity: opacity.clamp(0.0, 1.0),
                                        fade: if instant { 0.0 } else { fade },
                                        looping,
                                        playback_rate,
                                        start_secs,
                                        visible: true,
                                        current_alpha: if instant || fade <= 0.005 { 1.0 } else { 0.0 },
                                        elapsed: 0.0,
                                        nonce,
                                    });
                                    self.emit_cinematic_video_sync();
                                }
                            }
                            return false;
                        }
                        "cinematic_video_hide" => {
                            let fade = eval_kw("fade", &mut ctx)
                                .or_else(|| eval_arg(0, &mut ctx))
                                .and_then(|v| v.as_f64())
                                .map(|f| f as f32)
                                .unwrap_or(0.36)
                                .max(0.0);
                            let instant = self.is_skipping()
                                || eval_kw("instant", &mut ctx)
                                    .map(|v| v.is_truthy())
                                    .unwrap_or(false);
                            if instant || fade <= 0.005 {
                                self.scene.cinematic_video = None;
                                self.pending_events.push(UiEvent::StopCinematicVideo);
                            } else if let Some(cv) = self.scene.cinematic_video.as_mut() {
                                cv.visible = false;
                                cv.fade = fade;
                            }
                            return false;
                        }
                        "cinematic_video_clear" => {
                            self.scene.cinematic_video = None;
                            self.pending_events.push(UiEvent::StopCinematicVideo);
                            return false;
                        }
                        "character_panel_show" => {
                            let arg0_str = eval_arg(0, &mut ctx).and_then(|v| match v {
                                Value::Str(s) => Some(s),
                                _ => None,
                            });
                            let (outfit, arg_offset) = if let Some(v) = variant {
                                (v, 0usize)
                            } else if let Some(kw_panel) = eval_kw("panel", &mut ctx)
                                .or_else(|| eval_kw("outfit", &mut ctx))
                                .and_then(|v| match v {
                                    Value::Str(s) if !s.is_empty() => Some(s),
                                    _ => None,
                                })
                            {
                                (kw_panel, 0usize)
                            } else if let Some(ref a0) = arg0_str
                                && self.project_config.outfit_panels.contains_key(a0)
                            {
                                (a0.clone(), 1usize)
                            } else {
                                let fallback = self
                                    .project_config
                                    .outfit_panels
                                    .keys()
                                    .next()
                                    .cloned()
                                    .unwrap_or_else(|| "default".into());
                                (fallback, 0usize)
                            };
                            let point = eval_kw("point", &mut ctx)
                                .or_else(|| eval_arg(arg_offset, &mut ctx))
                                .and_then(|v| match v {
                                    Value::Str(s) => Some(s),
                                    _ => None,
                                })
                                .unwrap_or_else(|| "shoulders".into());
                            let duration = eval_kw("duration", &mut ctx)
                                .or_else(|| eval_arg(arg_offset + 1, &mut ctx))
                                .and_then(|v| v.as_f64())
                                .map(|f| f as f32)
                                .unwrap_or(5.0);
                            let instant = self.is_skipping()
                                || eval_kw("instant", &mut ctx)
                                    .or_else(|| eval_arg(arg_offset + 2, &mut ctx))
                                    .map(|v| v.is_truthy())
                                    .unwrap_or(false);
                            if let Some(existing) = self
                                .scene
                                .outfit_panel
                                .as_mut()
                                .filter(|p| p.outfit == outfit)
                            {
                                existing.move_to(&point, duration, instant);
                            } else if let Some(cfg) = self.project_config.outfit_panels.get(&outfit) {
                                self.scene.outfit_panel = Some(OutfitPanelState::from_config(
                                    &outfit, cfg, &point, duration, instant,
                                ));
                            }
                            return false;
                        }
                        "character_panel_hide" => {
                            let duration = eval_kw("duration", &mut ctx)
                                .or_else(|| eval_arg(0, &mut ctx))
                                .and_then(|v| v.as_f64())
                                .map(|f| f as f32)
                                .unwrap_or(0.56);
                            if self.is_skipping() || duration <= 0.005 {
                                self.scene.outfit_panel = None;
                            } else if let Some(panel) = self.scene.outfit_panel.as_mut() {
                                panel.begin_hide(duration);
                            }
                            return false;
                        }
                        "clear_in_game_effects" => {
                            self.scene.clear_in_game_effects();
                            self.ui.dialogue.web_text = None;
                            self.ui.dialogue.web_text_preset = None;
                            self.pending_events.push(UiEvent::StopCinematicVideo);
                            return false;
                        }
                        "unlock_achievement" => {
                            if let Some(n) = eval_arg(0, &mut ctx).and_then(|v| v.as_i64()) {
                                let ach_id = format!("ACHIEVEMENT{n}");
                                let _ = self.platform.unlock_achievement(&ach_id);
                                self.persistent
                                    .data
                                    .insert(format!("achievement_{n}"), Value::Bool(true));
                                self.flush_persistent();
                            }
                            return false;
                        }
                        _ => {}
                    }
                }
                false
            }
        }
    }

    fn trigger_story_film(&mut self, candidates: &[&str]) -> bool {
        if self.is_skipping() || self.after_rollback {
            return false;
        }
        for rel in candidates {
            if let Some(full) = self.assets.resolve_disk_path(rel) {
                self.record_seen_film(rel, rel);
                self.ui.video_playing = true;
                self.ui.video_skip_hint = None;
                self.video_skip_arm_timer = 0.0;
                self.gallery_film_active = false;
                self.ui.screen = ActiveScreen::VideoCutscene;
                self.sync_main_menu_bgm();
                self.audio.set_video_gain_scale(1.0);
                self.pending_events.push(UiEvent::PlayVideo {
                    path: full.to_string_lossy().into_owned(),
                    looping: false,
                });
                return true;
            }
        }
        false
    }

    fn trigger_opening_video(&mut self) -> bool {
        let mut candidates: Vec<String> = Vec::new();
        if let Some(path) = self
            .project_config
            .videos
            .opening
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            candidates.push(path.to_string());
        }
        candidates.push("assets/videos/op.webm".into());
        candidates.push("assets/videos/op.mp4".into());
        candidates.push("movies/op.mp4".into());
        let refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
        self.trigger_story_film(&refs)
    }

    fn trigger_ending_video(&mut self) -> bool {
        let mut candidates: Vec<String> = Vec::new();
        if let Some(path) = self
            .project_config
            .videos
            .ending
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            candidates.push(path.to_string());
        }
        candidates.push("assets/videos/ed.webm".into());
        candidates.push("assets/videos/ed.mp4".into());
        candidates.push("movies/ed.mp4".into());
        let refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
        self.trigger_story_film(&refs)
    }

    fn build_save_snapshot_at(&self, pc: usize) -> SaveSnapshot {
        let (node_id, file_path) = match self.ops.get(pc) {
            Some(FlatOp::Node { node_id, file, .. }) => (node_id.clone(), file.clone()),
            _ => (String::new(), String::new()),
        };
        let save_name = if self.ui.is_sks_project {
            let lbl = self.label_for_pc(pc);
            save::format_sks_save_name(&self.ui.chapter_title, lbl.as_deref(), &file_path)
        } else {
            self.ui.chapter_title.clone()
        };
        SaveSnapshot {
            version: 1,
            node_id,
            file_path,
            stmt_index: pc,
            call_stack: self.call_stack.iter().map(|&p| (0, p)).collect(),
            save_name,
            excerpt: save::format_save_excerpt(
                &self.ui.dialogue.speaker,
                &self.ui.dialogue.full_text,
            ),
            timestamp: if self.project_config.save_timestamp_format.as_deref() == Some("ymd_hm") {
                save::now_ymd_hm_timestamp_string()
            } else {
                save::now_timestamp_string()
            },
            vars: self.vars.clone(),
            scene: self.scene.clone(),
            current_music: self.current_music_spec.clone(),
            current_music_pos: self.audio.music_position_secs(),
            active_looping_sounds: self.active_looping_sounds.clone(),
            nvl_mode: self.ui.dialogue.nvl_mode.clone(),
            nvl_entries: self.ui.dialogue.nvl_entries.clone(),
            history: self.ui.history.clone(),
        }
    }

    fn write_autosave_snapshot(&self, slot_id: &str, target_pc: usize) {
        let snap = self.build_save_snapshot_at(target_pc);
        if let Err(err) = save::write_save_slot(self.save_storage.as_ref(), slot_id, &snap, None) {
            self.append_file_log("WARN", &format!("autosave {slot_id} failed: {err}"));
        }
    }

    pub fn save_to_slot(&mut self, slot_id: &str, screenshot_png: Option<&[u8]>) -> Result<()> {
        let snap = self.build_save_snapshot_at(self.pc.saturating_sub(1));
        save::write_save_slot(self.save_storage.as_ref(), slot_id, &snap, screenshot_png)?;
        if !slot_id.starts_with("auto_story_") {
            self.ui.has_continue_save = true;
        }
        if self.persistent_dirty {
            self.flush_persistent_settings();
        } else {
            let _ = self.persistent.save(self.save_storage.as_ref());
        }
        self.append_file_log("SAVE", &format!("saved slot {slot_id}"));
        Ok(())
    }

    pub fn load_from_slot(&mut self, slot_id: &str) -> Result<()> {
        let loaded = save::read_save_slot_with_cg_tags(
            self.save_storage.as_ref(),
            slot_id,
            &self.project_config.legacy_save.legacy_cg_tags,
        )?;
        let preserved_toast = self.ui.toast.clone();
        self.ui.splash = None;
        self.main_menu_bgm_active = false;
        self.gallery_media_started = false;
        self.append_file_log("SAVE", &format!("loading slot {slot_id}"));
        self.rollback_stack.clear();
        self.current_say_snapshot = None;
        self.ui.dialogue.can_rollback = false;
        let native_or_legacy = match loaded {
            LoadedSave::LegacySaki1(saki1) => Ok(saki1_migration::convert_saki1_save_to_snapshot(
                self, &saki1, None,
            )),
            LoadedSave::Native(snap) => Ok(snap),
            LoadedSave::Legacy(legacy) => Err(legacy),
        };
        match native_or_legacy {
            Ok(mut snap) => {
                if !self
                    .project_config
                    .legacy_save
                    .scene_slot_migrations
                    .is_empty()
                {
                    extended::prepare_snapshot_for_load(
                        &mut snap,
                        &self.project_config.legacy_save.scene_slot_migrations,
                    );
                }
                let target_pc = self
                    .node_id_to_pc
                    .get(&snap.node_id)
                    .copied()
                    .unwrap_or(snap.stmt_index.min(self.ops.len().saturating_sub(1)));
                self.pc = target_pc;
                self.call_stack = snap.call_stack.iter().map(|(_, p)| *p).collect();
                self.vars = snap.vars;
                self.reset_scene_with_aliases(snap.scene);
                // 兼容历史 `.save`：自动背景（tag=="bg"）补齐 `fit_to_viewport = true`，CG/layeredimage 保持 false 避免双重缩小；
                // 若当前项目未启用 `auto_lighting` 矩阵滤镜，则清除存档中可能残留的 `auto_lighting_mc`
                let uses_auto_matrix = self.scene.uses_auto_lighting_matrix();
                if self
                    .project_config
                    .auto_lighting
                    .as_ref()
                    .is_some_and(|c| !c.enabled)
                {
                    self.scene.current_scene_lighting = None;
                }
                for objs in self.scene.layers.values_mut() {
                    for obj in objs.iter_mut() {
                        if !uses_auto_matrix {
                            obj.auto_lighting_mc = MatrixColor::default();
                        }
                        if obj.tag == "bg" {
                            for layer in &mut obj.layers {
                                if (layer.zoom - 1.0).abs() < 0.001 {
                                    layer.fit_to_viewport = true;
                                }
                            }
                        }
                    }
                }
                self.scene.finish_transition();
                self.ui.chapter_title = snap.save_name.trim_matches('-').to_string();
                self.ui.dialogue.nvl_mode = snap.nvl_mode;
                self.ui.dialogue.nvl_entries = snap.nvl_entries;
                let expected = self
                    .ui
                    .dialogue
                    .nvl_mode
                    .as_deref()
                    .map(|m| self.find_enclosing_nvl_expected_lines(target_pc, m))
                    .unwrap_or_default();
                self.ui.dialogue.nvl_expected_line_count = expected.len();
                self.ui.dialogue.nvl_expected_lines = expected;
                self.ui.history = snap.history;
                for h in &mut self.ui.history {
                    h.can_jump = false;
                    if h.time_label.is_empty() {
                        h.time_label = "刚刚".into();
                    }
                }
                self.history_snapshots = vec![None; self.ui.history.len()];
                self.history_timestamps = vec![None; self.ui.history.len()];
                let will_reexecute_say = matches!(
                    self.ops.get(target_pc),
                    Some(FlatOp::Node {
                        stmt: Stmt::Say { .. } | Stmt::SksSay(_),
                        ..
                    })
                );
                if will_reexecute_say {
                    if !self.ui.history.is_empty() {
                        self.ui.history.pop();
                        self.history_snapshots.pop();
                        self.history_timestamps.pop();
                    }
                    if self.ui.dialogue.nvl_mode.is_some()
                        && !self.ui.dialogue.nvl_entries.is_empty()
                    {
                        self.ui.dialogue.nvl_entries.pop();
                    }
                }
                self.ui.in_game = true;
                self.ui.screen = ActiveScreen::Dialogue;
                self.scene.snap_camera_reset();
                self.ui.dialogue.hidden = false;
                self.ui.dialogue.scene_zoom_indicator_visible = false;
                self.ui.dialogue.scene_zoom_indicator_timer = 0.0;
                self.release_save_thumbnails();
                self.ui.video_playing = false;
                self.ui.video_skip_hint = None;
                self.gallery_film_active = false;
                self.video_skip_arm_timer = 0.0;
                self.dialogue_shake_armed = false;
                self.waiting_click = false;
                self.waiting_transition = false;
                self.pending_scene_transition = false;
                self.pending_hide_transition = false;
                self.after_rollback = false;
                self.toggle_skip_mode = false;
                self.stop_auto_mode();
                self.sync_skip_mode();
                self.audio.set_music_track_gain(1.0);
                self.audio.set_video_gain_scale(1.0);
                self.pending_events.push(UiEvent::StopVideo);
                self.emit_cinematic_video_sync();
                if let Some(raw_bgm) = snap.current_music {
                    let bgm = strip_audio_from_prefix(&raw_bgm).to_string();
                    let spec = if snap.current_music_pos > 0.1 {
                        format!("<from {:.2}>{bgm}", snap.current_music_pos)
                    } else {
                        bgm.clone()
                    };
                    let _ = self.audio.play_from_store(
                        self.assets.as_ref(),
                        AudioChannel::Music,
                        &spec,
                        true,
                        0.3,
                        0.2,
                        1.0,
                    );
                    self.current_music_spec = Some(bgm);
                } else {
                    self.audio.stop(AudioChannel::Music, 0.2);
                    self.current_music_spec = None;
                }
                self.sync_looping_sounds(snap.active_looping_sounds, true, 0.2);
                let loaded_label = self.label_for_pc(target_pc);
                self.mark_chapter_continuation_started_for_target(
                    loaded_label.as_deref(),
                    Some(&snap.file_path),
                );
                self.restore_extended_state_after_load_or_rollback();
                self.sync_script_canvas_view();
                self.sync_dialogue_style_context_with_label(loaded_label.clone());
                self.step_until_wait();
                if self.pc == target_pc {
                    self.sync_dialogue_style_context_with_label(loaded_label);
                } else {
                    self.sync_dialogue_style_context();
                }
                if self.ui.toast.is_none() {
                    self.ui.toast = preserved_toast;
                }
                Ok(())
            }
            Err(legacy) => {
                // 从老版 Ren'Py 存档定位到对应文件/节点
                self.ui.history.clear();
                self.history_snapshots.clear();
                self.history_timestamps.clear();
                for (k, v) in &legacy.store_vars {
                    self.vars.insert(k.clone(), save::json_to_value(v));
                }
                let start_pc = legacy
                    .current_file
                    .as_deref()
                    .and_then(|f| {
                        self.file_line_to_pc
                            .iter()
                            .find(|((path, _), _)| f.ends_with(path))
                            .map(|(_, &pc)| pc)
                    })
                    .unwrap_or(0);
                self.pc = start_pc;
                let legacy_label = self.label_for_pc(start_pc);
                self.mark_chapter_continuation_started_for_target(
                    legacy_label.as_deref(),
                    legacy.current_file.as_deref(),
                );
                self.ui.in_game = true;
                self.ui.screen = ActiveScreen::Dialogue;
                self.scene.snap_camera_reset();
                self.ui.dialogue.hidden = false;
                self.ui.dialogue.scene_zoom_indicator_visible = false;
                self.ui.dialogue.scene_zoom_indicator_timer = 0.0;
                self.release_save_thumbnails();
                self.waiting_click = false;
                self.waiting_transition = false;
                self.pending_scene_transition = false;
                self.pending_hide_transition = false;
                self.after_rollback = false;
                self.toggle_skip_mode = false;
                self.stop_auto_mode();
                self.sync_skip_mode();
                self.sync_looping_sounds(Vec::new(), true, 0.2);
                self.sync_dialogue_style_context_with_label(legacy_label.clone());
                self.step_until_wait();
                if self.pc == start_pc {
                    self.sync_dialogue_style_context_with_label(legacy_label);
                } else {
                    self.sync_dialogue_style_context();
                }
                if self.ui.toast.is_none() {
                    self.ui.toast = preserved_toast;
                }
                Ok(())
            }
        }
    }

    pub fn refresh_save_slots(&mut self) {
        self.refresh_save_slots_inner(true);
    }

    /// 仅扫描当前存档页的轻量元数据（槽位、章名、对白摘要、时间戳），不读取/解压 `screenshot.png`。
    pub fn refresh_save_slots_metadata_only(&mut self) {
        self.refresh_save_slots_inner(false);
    }

    /// 释放当前 `ui.save_slots` 及 `save_slot_cache` 中驻留的存档缩略图 PNG 字节，
    /// 保留轻量元数据以供非存档界面判断槽位存在性，彻底回收 ~10–25 MB CPU 内存。
    pub fn release_save_thumbnails(&mut self) {
        for slot in &mut self.ui.save_slots {
            slot.thumbnail_png = None;
        }
        self.save_slot_cache.clear();
    }

    pub(crate) fn refresh_save_slots_for_current_screen(&mut self) {
        let include_thumbnails = matches!(self.ui.screen, ActiveScreen::Save | ActiveScreen::Load);
        self.refresh_save_slots_inner(include_thumbnails);
    }

    /// 计算当前项目存读档每页槽位数（优先采用 `saki.config.json` 的 `save_slots_per_page`，未配置时保持原有默认回退）。
    pub fn effective_save_slots_per_page(&self) -> usize {
        if self.project_config.uses_pixel_ui() {
            return extended::EXTENDED_SLOTS_PER_PAGE;
        }
        if let Some(n) = self.project_config.save_slots_per_page {
            return n.clamp(1, 30);
        }
        if self.ui.is_sks_project {
            24
        } else {
            6
        }
    }

    fn refresh_save_slots_inner(&mut self, include_thumbnails: bool) {
        if self.project_config.uses_pixel_ui() {
            self.refresh_extended_save_slots(include_thumbnails);
            return;
        }
        let slots_per_page = self.effective_save_slots_per_page();
        let mut slots = save::list_page_slots_cached_with_thumbnails(
            self.save_storage.as_ref(),
            self.ui.save_page,
            slots_per_page,
            &self.persistent.locked_slots,
            &mut self.save_slot_cache,
            include_thumbnails,
        );
        if self.ui.is_sks_project {
            for slot in &mut slots {
                if slot.exists {
                    slot.save_name = save::wrap_save_name(&slot.save_name);
                }
            }
        }
        self.ui.save_slots = slots;
    }

    fn refresh_history_time_labels(&mut self) {
        let now = current_unix_secs();
        for (i, entry) in self.ui.history.iter_mut().enumerate() {
            if let Some(Some(ts)) = self.history_timestamps.get(i) {
                entry.time_label = format_history_time_label(*ts, now);
            } else if entry.time_label.is_empty() {
                entry.time_label = "刚刚".into();
            }
        }
    }

    fn slot_exists(&self, slot_id: &str) -> bool {
        let existing = self.save_storage.list_files().unwrap_or_default();
        let normal = format!("{slot_id}.save");
        let legacy = format!("{slot_id}-LT1.save");
        let saki1 = save::saki1_slot_filename_for_page_slot(slot_id);
        existing.contains(&normal)
            || existing.contains(&legacy)
            || saki1.is_some_and(|f| existing.contains(&f))
    }

    fn invalidate_slot_cache(&mut self, slot_id: &str) {
        self.save_slot_cache.remove(&format!("{slot_id}.save"));
        self.save_slot_cache.remove(&format!("{slot_id}-LT1.save"));
        if let Some(saki1) = save::saki1_slot_filename_for_page_slot(slot_id) {
            self.save_slot_cache.remove(&saki1);
        }
    }

    fn matches_chapter_rule_next_prefix(rule: &ChapterContinuationRule, text: &str) -> bool {
        let raw = text.trim().replace('\\', "/").to_ascii_lowercase();
        if raw.is_empty() {
            return false;
        }
        let fname = raw.rsplit('/').next().unwrap_or(&raw);
        let stem = fname.split('.').next().unwrap_or(fname);
        for prefix in &rule.next_label_prefixes {
            let p = prefix.trim().to_ascii_lowercase();
            if p.is_empty() {
                continue;
            }
            if raw.starts_with(&p) || fname.starts_with(&p) || stem.starts_with(&p) {
                return true;
            }
            if let Some(n) = flowchart::parse_chapter_number(&p) {
                let ch_id = flowchart::canonical_chapter(n).0;
                if stem == ch_id
                    || stem.starts_with(&format!("{ch_id}_"))
                    || stem.starts_with(&format!("chapter_{n}"))
                    || stem.starts_with(&format!("cp{n}_"))
                {
                    return true;
                }
            }
        }
        false
    }

    fn flowchart_node_matches_next_prefixes(
        &self,
        rule: &ChapterContinuationRule,
        node_id: &str,
    ) -> bool {
        if Self::matches_chapter_rule_next_prefix(rule, node_id) {
            return true;
        }
        if let Some(node) = self.flowchart_graph.find_node(node_id) {
            if Self::matches_chapter_rule_next_prefix(rule, &node.chapter_id)
                || Self::matches_chapter_rule_next_prefix(rule, &node.target_label)
            {
                return true;
            }
        }
        false
    }

    fn save_slot_matches_next_prefixes(
        &self,
        slot_id: &str,
        rule: &ChapterContinuationRule,
    ) -> bool {
        let Ok(loaded) = save::read_save_slot_with_cg_tags(
            self.save_storage.as_ref(),
            slot_id,
            &self.project_config.legacy_save.legacy_cg_tags,
        ) else {
            return false;
        };
        match loaded {
            LoadedSave::Native(snap) => {
                if Self::matches_chapter_rule_next_prefix(rule, &snap.file_path)
                    || Self::matches_chapter_rule_next_prefix(rule, &snap.node_id)
                {
                    return true;
                }
                let pc = self
                    .node_id_to_pc
                    .get(&snap.node_id)
                    .copied()
                    .unwrap_or(snap.stmt_index);
                if let Some(lbl) = self.label_for_pc(pc) {
                    if Self::matches_chapter_rule_next_prefix(rule, &lbl) {
                        return true;
                    }
                }
                false
            }
            LoadedSave::LegacySaki1(saki1) => {
                Self::matches_chapter_rule_next_prefix(rule, &saki1.current_script)
            }
            LoadedSave::Legacy(legacy) => {
                legacy
                    .current_file
                    .as_deref()
                    .is_some_and(|f| Self::matches_chapter_rule_next_prefix(rule, f))
                    || legacy
                        .current_node_hint
                        .as_deref()
                        .is_some_and(|h| Self::matches_chapter_rule_next_prefix(rule, h))
            }
        }
    }

    fn mark_chapter_continuation_started_for_target(
        &mut self,
        label: Option<&str>,
        file_path: Option<&str>,
    ) {
        let mut changed = false;
        for rule in &self.project_config.chapter_continuations {
            if rule.started_flag.trim().is_empty() {
                continue;
            }
            let hit = label.is_some_and(|l| Self::matches_chapter_rule_next_prefix(rule, l))
                || file_path.is_some_and(|f| Self::matches_chapter_rule_next_prefix(rule, f));
            if hit
                && !self
                    .persistent
                    .data
                    .get(&rule.started_flag)
                    .is_some_and(Value::is_truthy)
            {
                self.persistent
                    .data
                    .insert(rule.started_flag.clone(), Value::Bool(true));
                changed = true;
            }
        }
        if changed {
            self.flush_persistent();
        }
    }

    /// 判定是否存在待接力的后续章节（上一章已完成、且尚未进入该后续章节）。
    pub fn pending_chapter_continuation(&self) -> Option<&ChapterContinuationRule> {
        if self.project_config.chapter_continuations.is_empty() {
            return None;
        }
        let save_files = self.save_storage.list_files().unwrap_or_default();
        let persisted_fc_nodes: Vec<&str> = match self.persistent.data.get("flowchart_unlocked_nodes")
        {
            Some(Value::List(items)) => items
                .iter()
                .filter_map(|v| match v {
                    Value::Str(s) if !s.trim().is_empty() => Some(s.trim()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let regular_slot_ids: Vec<String> = save_files
            .iter()
            .filter_map(|f| {
                if f.starts_with("auto_story_") {
                    return None;
                }
                if f.ends_with(".save") {
                    Some(f.trim_end_matches(".save").to_string())
                } else if f.ends_with(".sakisav") {
                    save::page_slot_id_from_saki1_filename(f)
                } else {
                    None
                }
            })
            .collect();

        for rule in &self.project_config.chapter_continuations {
            let start_lbl = rule.start_label.trim();
            if start_lbl.is_empty() || !self.labels.contains_key(start_lbl) {
                continue;
            }

            // 1. 满足任一完成证据
            let completed_by_flag = rule.completed_flags.iter().any(|k| {
                self.persistent
                    .data
                    .get(k)
                    .is_some_and(Value::is_truthy)
            });
            let completed_by_fc = rule
                .completed_flowchart_nodes
                .iter()
                .any(|nid| persisted_fc_nodes.iter().any(|u| *u == nid.as_str()));
            let completed_by_save = rule.completed_save_prefixes.iter().any(|prefix| {
                let p_lower = prefix.trim().to_ascii_lowercase();
                !p_lower.is_empty()
                    && save_files
                        .iter()
                        .any(|f| f.to_ascii_lowercase().starts_with(&p_lower))
            });
            if !(completed_by_flag || completed_by_fc || completed_by_save) {
                continue;
            }

            // 2. 且尚未进入该后续章节
            if !rule.started_flag.trim().is_empty()
                && self
                    .persistent
                    .data
                    .get(&rule.started_flag)
                    .is_some_and(Value::is_truthy)
            {
                continue;
            }
            if persisted_fc_nodes
                .iter()
                .any(|nid| self.flowchart_node_matches_next_prefixes(rule, nid))
            {
                continue;
            }
            if regular_slot_ids
                .iter()
                .any(|slot_id| self.save_slot_matches_next_prefixes(slot_id, rule))
            {
                continue;
            }

            return Some(rule);
        }
        None
    }

    fn refresh_has_continue_save(&mut self) {
        let has_regular_save = self
            .save_storage
            .list_files()
            .unwrap_or_default()
            .iter()
            .any(|f| {
                !f.starts_with("auto_story_")
                    && (f.ends_with(".save")
                        || (f.ends_with(".sakisav")
                            && save::page_slot_id_from_saki1_filename(f).is_some()))
            });
        self.ui.has_continue_save = has_regular_save || self.pending_chapter_continuation().is_some();
    }

    fn sync_script_canvas_view(&mut self) {
        let prev_id = self.ui.script_canvas.as_ref().map(|c| c.id.clone());
        let next_id = self.scene.active_canvas.as_ref().map(|c| c.id.as_str());
        if let Some(pid) = prev_id.as_deref() {
            if next_id != Some(pid) {
                self.clear_script_canvas_custom_params(Some(pid));
            }
        }
        self.ui.script_canvas = self.scene.active_canvas.as_ref().map(|c| {
            let progress = if c.duration > 0.0 {
                (c.elapsed / c.duration).clamp(0.0, 1.0)
            } else {
                0.0
            };
            ScriptCanvasView {
                id: c.id.clone(),
                elapsed: c.elapsed,
                duration: c.duration,
                progress,
            }
        });
        self.sync_extended_ui_state();
    }

    fn character_voice_scale(&self, speaker_id: Option<&str>, speaker_name: &str) -> f32 {
        let sid = speaker_id.unwrap_or_default().trim().to_ascii_lowercase();
        let name = speaker_name.trim();
        let name_lower = name.to_ascii_lowercase();

        // 1. 直接按 speaker_id 或显示名匹配
        if !sid.is_empty() && self.ui.settings.char_voice_volumes.contains_key(&sid) {
            return self.ui.settings.char_voice_volume(&sid);
        }
        if !name_lower.is_empty() && self.ui.settings.char_voice_volumes.contains_key(&name_lower) {
            return self.ui.settings.char_voice_volume(&name_lower);
        }

        // 2. 通过 SKS 角色声明反查 resource_id（如 `x` -> `heroine`）
        if let Some(decl) = self.catalog.sks_characters.get(&sid) {
            let res = decl.resource_id.trim().to_ascii_lowercase();
            if self.ui.settings.char_voice_volumes.contains_key(&res) {
                return self.ui.settings.char_voice_volume(&res);
            }
            let res_base = res.trim_end_matches(|c: char| c.is_ascii_digit());
            if !res_base.is_empty() && self.ui.settings.char_voice_volumes.contains_key(res_base) {
                return self.ui.settings.char_voice_volume(res_base);
            }
        }

        // 3. 通过 ProjectConfig.audio.character_voice_aliases 匹配
        for (vol_key, aliases) in &self.project_config.audio.character_voice_aliases {
            let matched = aliases.iter().any(|a| {
                let al = a.trim().to_ascii_lowercase();
                !al.is_empty() && (al == sid || al == name_lower || a.trim() == name)
            });
            if matched {
                return self.ui.settings.char_voice_volume(vol_key);
            }
        }

        // 4. 兜底：若存在任何已设置音量键为 sid 前缀（如 sid=`heroine1` 匹配 key=`heroine`）
        for (vol_key, &vol) in &self.ui.settings.char_voice_volumes {
            if !vol_key.is_empty() && sid.starts_with(vol_key.as_str()) {
                return vol.clamp(0.0, 1.0);
            }
        }

        1.0
    }

    pub fn show_toast(&mut self, msg: &str) {
        self.ui.toast = Some(ToastNotice {
            message: msg.to_string(),
            remaining_secs: 2.6,
        });
        self.play_ui_sound(UiSoundKind::Toast);
    }

    fn sync_audio_volumes(&self) {
        let effective_music = if self.ui.settings.music_enabled {
            self.ui.settings.music_volume
        } else {
            0.0
        };
        self.audio.set_volumes(AudioVolumes {
            master: self.ui.settings.master_volume,
            music: effective_music,
            sound: self.ui.settings.sound_volume,
            voice: self.ui.settings.voice_volume,
            muted: self.ui.settings.all_muted,
        });
    }

    pub fn op_count(&self) -> usize {
        self.ops.len()
    }

    pub fn label_names(&self) -> Vec<String> {
        let mut names: Vec<_> = self.labels.keys().cloned().collect();
        names.sort();
        names
    }

    /// 根据指令索引查询所属 `label` 名称。
    pub fn label_for_pc(&self, pc: usize) -> Option<String> {
        let idx = self.pc_labels.partition_point(|(lpc, _)| *lpc <= pc);
        if idx == 0 {
            None
        } else {
            Some(self.pc_labels[idx - 1].1.clone())
        }
    }

    fn label_start_pc_for(&self, pc: usize) -> usize {
        let idx = self.pc_labels.partition_point(|(lpc, _)| *lpc <= pc);
        if idx == 0 {
            0
        } else {
            self.pc_labels[idx - 1].0
        }
    }

    /// 返回当前正在执行/停留句的源码定位 `(相对文件路径, 1-based 行号, 所属 label)`。
    pub fn current_source_location(&self) -> Option<(String, usize, Option<String>)> {
        if !self.ui.in_game || self.ops.is_empty() {
            return None;
        }
        let start = self.pc.saturating_sub(1).min(self.ops.len().saturating_sub(1));
        for offset in 0..=16usize {
            let Some(idx) = start.checked_sub(offset) else {
                break;
            };
            if let Some(FlatOp::Node { file, line, .. }) = self.ops.get(idx) {
                return Some((file.clone(), *line, self.label_for_pc(idx)));
            }
        }
        None
    }

    /// 列出项目全部 `.rpy` 剧本文件（相对 `game/` 路径）。
    pub fn list_script_files(&self) -> Vec<String> {
        self.script_files.clone()
    }

    /// 列出全部 `label` 及其源码定位 `(label_name, file, line)`（按源码顺序排序）。
    pub fn list_labels(&self) -> Vec<(String, String, usize)> {
        let mut items: Vec<(usize, String, String, usize)> = self
            .label_locations
            .iter()
            .map(|(name, (file, line, pc))| (*pc, name.clone(), file.clone(), *line))
            .collect();
        items.sort_by_key(|(pc, _, _, _)| *pc);
        items
            .into_iter()
            .map(|(_, name, file, line)| (name, file, line))
            .collect()
    }

    /// 全剧对白全文检索（匹配说话人或正文，忽略大小写）。
    pub fn search_dialogues(&self, query: &str, limit: usize) -> Vec<DialogueSearchHit> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut hits = Vec::new();
        for (pc, op) in self.ops.iter().enumerate() {
            let (file, line, speaker, clean) = match op {
                FlatOp::Node {
                    file,
                    line,
                    stmt: Stmt::Say { who, what, .. },
                    ..
                } => {
                    let (sp, _) = self.resolve_speaker(who.as_deref());
                    (file, *line, sp, strip_renpy_text_tags(what))
                }
                FlatOp::Node {
                    file,
                    line,
                    stmt: Stmt::SksSay(s),
                    ..
                } => {
                    let (sp, _) = self.resolve_speaker(s.character.as_deref());
                    let loc = self.localize_text(&s.dialogue);
                    (
                        file,
                        *line,
                        sp,
                        strip_renpy_text_tags(&clean_rich_text(&loc)),
                    )
                }
                _ => continue,
            };
            if clean.to_ascii_lowercase().contains(&q)
                || speaker.to_ascii_lowercase().contains(&q)
            {
                hits.push(DialogueSearchHit {
                    file: file.clone(),
                    line,
                    label: self.label_for_pc(pc),
                    speaker,
                    text: clean,
                    pc,
                });
                if hits.len() >= limit {
                    break;
                }
            }
        }
        hits
    }

    /// 列出全部背景图名称（`bg ...`、`black`/`white` 与 SKS 背景资源名）。
    pub fn list_catalog_backgrounds(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .catalog
            .images
            .keys()
            .filter(|k| k.starts_with("bg ") || *k == "black" || *k == "white")
            .cloned()
            .collect();
        for k in self.catalog.sks_assets.list_background_names() {
            if !out.contains(&k) {
                out.push(k);
            }
        }
        out.sort();
        out
    }

    /// 列出全部 `layeredimage` 与 SKS 可视角色立绘定义及其 group/attribute 列表。
    pub fn list_catalog_layered_images(&self) -> Vec<LayeredImageCatalogInfo> {
        let mut seen_names: HashSet<String> = HashSet::new();
        let mut out: Vec<LayeredImageCatalogInfo> = self
            .catalog
            .layered_images
            .values()
            .map(|decl| {
                seen_names.insert(decl.name.clone());
                let groups = decl
                    .groups
                    .iter()
                    .map(|g| {
                        let attrs = g.attributes.iter().map(|a| a.name.clone()).collect();
                        (g.name.clone(), attrs)
                    })
                    .collect();
                let standalone_attrs = decl
                    .standalone_attrs
                    .iter()
                    .map(|a| a.name.clone())
                    .collect();
                LayeredImageCatalogInfo {
                    name: decl.name.clone(),
                    groups,
                    standalone_attrs,
                }
            })
            .collect();

        let sks_layers = self.catalog.sks_assets.list_character_layers();
        let mut covered_res_ids: HashSet<String> = HashSet::new();
        let build_sks_info = |name: String, res_id: &str| -> Option<LayeredImageCatalogInfo> {
            let res_lower = res_id.trim().to_ascii_lowercase();
            if res_lower.is_empty() || res_lower == "narrator" {
                return None;
            }
            if let Some(layer_set) = sks_layers.get(&res_lower) {
                let mut groups = Vec::new();
                if !layer_set.poses.is_empty() {
                    groups.push(("pose".to_string(), layer_set.poses.clone()));
                }
                if !layer_set.expressions.is_empty() {
                    groups.push(("expr".to_string(), layer_set.expressions.clone()));
                }
                Some(LayeredImageCatalogInfo {
                    name,
                    groups,
                    standalone_attrs: layer_set.overlays.clone(),
                })
            } else if !self
                .catalog
                .sks_assets
                .resolve_character_layers(res_id, None, None)
                .is_empty()
            {
                Some(LayeredImageCatalogInfo {
                    name,
                    groups: Vec::new(),
                    standalone_attrs: Vec::new(),
                })
            } else {
                None
            }
        };

        for decl in self.catalog.sks_characters.values() {
            if seen_names.contains(&decl.id) {
                continue;
            }
            if let Some(info) = build_sks_info(decl.id.clone(), &decl.resource_id) {
                seen_names.insert(decl.id.clone());
                covered_res_ids.insert(decl.resource_id.trim().to_ascii_lowercase());
                out.push(info);
            }
        }
        for res_id in sks_layers.keys() {
            if covered_res_ids.contains(res_id) || seen_names.contains(res_id) {
                continue;
            }
            if let Some(info) = build_sks_info(res_id.clone(), res_id) {
                seen_names.insert(res_id.clone());
                out.push(info);
            }
        }

        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// 列出全部 CG（合并 `catalog.images`、`full_gallery_catalog.cgs`、`layered_images` 与 `sks_assets.list_cg_groups()`，不受 `only_seen` 过滤影响）。
    pub fn list_catalog_cgs(&self) -> Vec<(String, Vec<String>)> {
        let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for key in self.catalog.images.keys() {
            let low = key.to_ascii_lowercase();
            if low.starts_with("cg") {
                let parts: Vec<&str> = key.split_whitespace().collect();
                if let Some((first, rest)) = parts.split_first() {
                    let entry = grouped.entry((*first).to_string()).or_default();
                    let full = if rest.is_empty() {
                        (*first).to_string()
                    } else {
                        key.clone()
                    };
                    if !entry.contains(&full) {
                        entry.push(full);
                    }
                }
            }
        }
        for cg in &self.full_gallery_catalog.cgs {
            let entry = grouped.entry(cg.id.clone()).or_default();
            let base_is_standalone_variant = cg.variants.iter().any(|v| {
                v.path.as_deref() == Some(cg.base.as_str())
                    && is_standalone_gallery_cg_variant(&cg.id, &v.id)
            });
            if !cg.base.is_empty() && !base_is_standalone_variant && !entry.contains(&cg.id) {
                entry.push(cg.id.clone());
            }
            for var in &cg.variants {
                // 跳过鉴赏目录为单图 CG 自动生成的占位 `"default"` 变体，避免差分面板出现无效重复项
                if var.id.eq_ignore_ascii_case("default")
                    && var.path.as_deref() == Some(cg.base.as_str())
                {
                    continue;
                }
                let name = if is_standalone_gallery_cg_variant(&cg.id, &var.id) {
                    var.id.clone()
                } else {
                    format!("{} {}", cg.id, var.id)
                };
                if !entry.contains(&name) {
                    entry.push(name);
                }
            }
        }
        for decl in self.catalog.layered_images.values() {
            let low = decl.name.to_ascii_lowercase();
            if !(low.starts_with("cg") || low == "hidden_end" || low.starts_with("end")) {
                continue;
            }
            let entry = grouped.entry(decl.name.clone()).or_default();
            if !entry.contains(&decl.name) {
                entry.push(decl.name.clone());
            }
            for grp in &decl.groups {
                for attr in &grp.attributes {
                    let full = format!("{} {}", decl.name, attr.name);
                    if !entry.contains(&full) {
                        entry.push(full);
                    }
                }
            }
        }
        for (group, names) in self.catalog.sks_assets.list_cg_groups() {
            let entry = grouped.entry(group).or_default();
            for full in names {
                if !entry.contains(&full) {
                    entry.push(full);
                }
            }
        }
        saki_scene::merge_letter_suffix_cg_groups(&mut grouped);
        for (group, vals) in &mut grouped {
            vals.sort_by(|a, b| {
                let a_base = a == group;
                let b_base = b == group;
                b_base
                    .cmp(&a_base)
                    .then_with(|| natural_str_cmp(a, b))
            });
        }
        grouped.into_iter().collect()
    }

    /// 解析单个 CG 规格（支持显式 Ren'Py `image`/`layeredimage`、SKS 多层差分/单图与完整鉴赏表回退）的完整预览图层栈。
    pub fn resolve_cg_preview_layers(&self, cg_spec: &str) -> Vec<String> {
        let trimmed = cg_spec.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let prepend_gallery_base_if_needed = |mut layers: Vec<String>| -> Vec<String> {
            // 若命中了鉴赏表中的独立差分透明层且未自动叠底图，从完整未过滤鉴赏表补齐底图避免预览出现孤立五官
            if layers.len() == 1 {
                let only = layers[0].clone();
                for cg in &self.full_gallery_catalog.cgs {
                    if !cg.base.is_empty()
                        && cg.base != only
                        && cg.variants.iter().any(|v| {
                            v.path.as_deref() == Some(only.as_str())
                                && !is_standalone_gallery_cg_variant(&cg.id, &v.id)
                        })
                    {
                        layers.insert(0, cg.base.clone());
                        break;
                    }
                }
            }
            layers
        };

        let first_tok = trimmed.split_whitespace().next().unwrap_or("");
        let is_explicit_rpy = self.catalog.images.contains_key(trimmed)
            || self.catalog.layered_images.contains_key(first_tok);
        if is_explicit_rpy {
            let layers = self.resolve_preview_image_layers(trimmed);
            if !layers.is_empty() {
                return prepend_gallery_base_if_needed(layers);
            }
        }

        // 非显式 Ren'Py 定义优先走 SKS 完整图层栈（底图 + 差分），与运行时 `apply_sks_cg` 完全对齐
        let sks_layers: Vec<String> = self
            .catalog
            .resolve_sks_cg_spec(trimmed)
            .into_iter()
            .filter_map(|l| match l.source {
                LayerSource::Image(p) if !p.is_empty() => Some(p),
                _ => None,
            })
            .collect();
        if !sks_layers.is_empty() {
            return sks_layers;
        }

        if !is_explicit_rpy {
            let layers = self.resolve_preview_image_layers(trimmed);
            if !layers.is_empty() {
                return prepend_gallery_base_if_needed(layers);
            }
        }

        for cg in &self.full_gallery_catalog.cgs {
            if cg.id.eq_ignore_ascii_case(trimmed) {
                return if cg.base.is_empty() {
                    Vec::new()
                } else {
                    vec![cg.base.clone()]
                };
            }
            if let Some((head, rest)) = trimmed.split_once(' ') {
                if head.eq_ignore_ascii_case(&cg.id) {
                    let rest = rest.trim();
                    if let Some(var) = cg.variants.iter().find(|v| v.id.eq_ignore_ascii_case(rest))
                    {
                        let mut out = Vec::new();
                        if !cg.base.is_empty() && !is_standalone_gallery_cg_variant(&cg.id, &var.id)
                        {
                            out.push(cg.base.clone());
                        }
                        if let Some(vp) = &var.path {
                            if !vp.is_empty() && !out.contains(vp) {
                                out.push(vp.clone());
                            }
                        }
                        return out;
                    }
                }
            } else if let Some(var) = cg
                .variants
                .iter()
                .find(|v| v.id.eq_ignore_ascii_case(trimmed))
            {
                if let Some(vp) = &var.path {
                    if !vp.is_empty() {
                        return vec![vp.clone()];
                    }
                }
            }
        }

        Vec::new()
    }

    fn resolve_preview_image_layers(&self, full_name: &str) -> Vec<String> {
        let parts: Vec<String> = full_name.split_whitespace().map(str::to_string).collect();
        let Some((tag, attrs)) = parts.split_first() else {
            return Vec::new();
        };
        let mut ctx = self.eval_ctx();
        let (layers, _) = self.catalog.resolve_displayable(tag, attrs, &mut ctx);
        layers
            .into_iter()
            .filter_map(|l| match l.source {
                LayerSource::Image(p) if !p.is_empty() => Some(p),
                _ => None,
            })
            .collect()
    }

    /// 列出全部背景美术素材及其真实图片图层路径（供工作台可视化缩略图网格展示）。
    pub fn list_catalog_background_previews(&self) -> Vec<AssetPreviewItem> {
        let mut out = Vec::new();
        for name in self.list_catalog_backgrounds() {
            let layers = self.resolve_preview_image_layers(&name);
            if layers.is_empty() {
                continue;
            }
            let label = name.strip_prefix("bg ").unwrap_or(&name).to_string();
            out.push(AssetPreviewItem {
                id: name,
                label,
                group: "bg".into(),
                layers,
            });
        }
        out
    }

    /// 列出全部 CG 美术素材及其完整图层栈（底图 + 差分叠加层，统一复用 `resolve_cg_preview_layers` 且不受 `only_seen` 过滤影响）。
    pub fn list_catalog_cg_previews(&self) -> Vec<AssetPreviewItem> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();

        // 优先从完整未过滤鉴赏目录读取 CG，统一走 `resolve_cg_preview_layers` 解析完整图层栈
        for cg in &self.full_gallery_catalog.cgs {
            let base_is_standalone_variant = cg.variants.iter().any(|v| {
                v.path.as_deref() == Some(cg.base.as_str())
                    && is_standalone_gallery_cg_variant(&cg.id, &v.id)
            });
            if !base_is_standalone_variant && seen.insert(cg.id.clone()) {
                let layers = self.resolve_cg_preview_layers(&cg.id);
                if !layers.is_empty() {
                    out.push(AssetPreviewItem {
                        id: cg.id.clone(),
                        label: if cg.title.is_empty() {
                            cg.id.clone()
                        } else {
                            format!("{} · {}", cg.id, cg.title)
                        },
                        group: cg.id.clone(),
                        layers,
                    });
                }
            }
            for var in &cg.variants {
                if var.id.eq_ignore_ascii_case("default")
                    && var.path.as_deref() == Some(cg.base.as_str())
                {
                    continue;
                }
                let standalone = is_standalone_gallery_cg_variant(&cg.id, &var.id);
                let full_id = if standalone {
                    var.id.clone()
                } else {
                    format!("{} {}", cg.id, var.id)
                };
                if !seen.insert(full_id.clone()) {
                    continue;
                }
                let layers = self.resolve_cg_preview_layers(&full_id);
                if layers.is_empty() {
                    continue;
                }
                out.push(AssetPreviewItem {
                    id: full_id,
                    label: if standalone {
                        var.id.clone()
                    } else {
                        format!("{} · {}", cg.id, var.id)
                    },
                    group: cg.id.clone(),
                    layers,
                });
            }
        }

        // 再补充脚本中定义但未列入鉴赏表的 `cg*` 图像与 SKS CG 资产
        for (group, names) in self.list_catalog_cgs() {
            for name in names {
                if seen.contains(&name) {
                    continue;
                }
                let layers = self.resolve_cg_preview_layers(&name);
                if layers.is_empty() {
                    continue;
                }
                seen.insert(name.clone());
                out.push(AssetPreviewItem {
                    id: name.clone(),
                    label: name,
                    group: group.clone(),
                    layers,
                });
            }
        }
        out
    }

    /// 列出全部角色立绘（按「角色 × 服装」展开，自动排除 `layeredimage cg*` 等 CG 定义），供缩略图画廊直接点选换装上场。
    pub fn list_catalog_character_previews(&self) -> Vec<AssetPreviewItem> {
        let mut out = Vec::new();
        let mut ctx = self.eval_ctx();
        for ch in self.list_catalog_layered_images() {
            let low = ch.name.to_ascii_lowercase();
            if low.starts_with("cg") || low == "hidden_end" || low.starts_with("end") {
                continue;
            }
            // 找到服装分组（如 outfit/cloth/body/base）以展开成多套服装缩略图卡片；否则展示默认单卡
            let outfit_group_idx = ch.groups.iter().position(|(g, attrs)| {
                let gl = g.to_ascii_lowercase();
                (gl.contains("outfit")
                    || gl.contains("cloth")
                    || gl.contains("dress")
                    || gl.contains("costume")
                    || gl.contains("base")
                    || gl.contains("body"))
                    && attrs.iter().filter(|a| !a.ends_with("_none")).count() > 1
            });

            let base_expr_attrs = |skip_idx: Option<usize>| -> Vec<String> {
                let mut attrs = Vec::new();
                for (gi, (gname, list)) in ch.groups.iter().enumerate() {
                    if Some(gi) == skip_idx {
                        continue;
                    }
                    // 仅保留必选底图/表情层；细节/腮红/眼泪/光照/特效等带 `*_none` 的可选层默认不叠加，避免光照剪影遮盖角色本体
                    let has_none = list.iter().any(|a| a.ends_with("_none"));
                    let gl = gname.to_ascii_lowercase();
                    let is_core = gl.contains("face")
                        || gl.contains("expr")
                        || gl.contains("outfit")
                        || gl.contains("cloth")
                        || gl.contains("body")
                        || gl.contains("base")
                        || !has_none;
                    if !is_core {
                        continue;
                    }
                    if let Some(a) = list
                        .iter()
                        .find(|a| *a == "base" || *a == "smile" || *a == "normal" || *a == "default")
                        .or_else(|| list.iter().find(|a| !a.ends_with("_none")))
                    {
                        if !a.ends_with("_none") {
                            attrs.push(a.clone());
                        }
                    }
                }
                attrs
            };

            let resolve_char_paths = |attrs: &[String], ctx: &mut MapEvalContext| -> Vec<String> {
                let (layers, _) = self.catalog.resolve_displayable(&ch.name, attrs, ctx);
                let mut paths: Vec<String> = layers
                    .into_iter()
                    .filter_map(|l| match l.source {
                        LayerSource::Image(p) if !p.is_empty() => Some(p),
                        _ => None,
                    })
                    .collect();
                if paths.is_empty() && !self.catalog.layered_images.contains_key(&ch.name) {
                    let res_id = self
                        .catalog
                        .sks_characters
                        .get(&ch.name)
                        .map(|d| d.resource_id.as_str())
                        .unwrap_or(&ch.name);
                    let (pose, expr) = split_sks_char_attrs(attrs, false);
                    paths = self
                        .catalog
                        .sks_assets
                        .resolve_character_layers(res_id, pose.as_deref(), expr.as_deref())
                        .into_iter()
                        .filter_map(|l| match l.source {
                            LayerSource::Image(p) if !p.is_empty() => Some(p),
                            _ => None,
                        })
                        .collect();
                }
                paths
            };

            if let Some(ogi) = outfit_group_idx {
                let (_, outfits) = &ch.groups[ogi];
                for outfit in outfits {
                    if outfit.ends_with("_none") {
                        continue;
                    }
                    let mut attrs = vec![outfit.clone()];
                    attrs.extend(base_expr_attrs(Some(ogi)));
                    let paths = resolve_char_paths(&attrs, &mut ctx);
                    if paths.is_empty() {
                        continue;
                    }
                    out.push(AssetPreviewItem {
                        id: format!("{} {}", ch.name, outfit),
                        label: format!("{} · {}", ch.name, outfit),
                        group: ch.name.clone(),
                        layers: paths,
                    });
                }
            } else {
                let attrs = base_expr_attrs(None);
                let paths = resolve_char_paths(&attrs, &mut ctx);
                if paths.is_empty() {
                    continue;
                }
                out.push(AssetPreviewItem {
                    id: ch.name.clone(),
                    label: ch.name.clone(),
                    group: ch.name.clone(),
                    layers: paths,
                });
            }
        }
        out
    }

    /// 工作台专用：直接进入首个有效剧情画面（自动跳过开场纯 `renpy.pause`、扩展弹窗拦截、全屏文字或阻塞画布等待，并立刻完成过渡与打字机）。
    pub fn enter_workbench_preview(&mut self) {
        self.start_new_game();
        for _ in 0..16 {
            if self.ui.dialogue.visible
                && !self.ui.dialogue.full_text.is_empty()
                && !self.is_extended_popup_active()
                && !self.extended_rt.waiting_fullscreen_text
            {
                break;
            }
            if self.is_extended_popup_active() {
                self.handle_extended_popup_confirm();
            } else if self.extended_rt.waiting_fullscreen_text {
                self.handle_extended_fullscreen_text_advance();
            } else if self.pause_timer.is_some() {
                self.pause_timer = None;
                self.waiting_click = false;
                self.waiting_transition = false;
                self.after_rollback = true;
                self.step_until_wait();
                self.after_rollback = false;
            } else if self.waiting_canvas {
                self.scene.finish_script_canvas();
                self.waiting_canvas = false;
                self.sync_script_canvas_view();
                self.after_rollback = true;
                self.step_until_wait();
                self.after_rollback = false;
            } else if self.waiting_transition {
                self.tick(2.0);
            } else {
                break;
            }
        }
        self.scene.active_transition = None;
        self.finish_current_typewriter_immediately();
        self.emit_cinematic_video_sync();
        self.emit_anime_video_sync();
    }

    /// 跳转到指定 `.rpy` 脚本中首个有效对白行（无对白则跳至该文件首条可执行语句），供点击左侧脚本树时即时同步预览。
    pub fn jump_to_first_dialogue_in_file(&mut self, file: &str) -> bool {
        let norm_target = file.replace('\\', "/");
        let mut first_say_line: Option<usize> = None;
        let mut first_any_line: Option<usize> = None;
        for op in &self.ops {
            if let FlatOp::Node {
                file: f,
                line,
                stmt,
                ..
            } = op
            {
                if f == &norm_target || f.ends_with(&format!("/{norm_target}")) {
                    if first_any_line.map(|m| *line < m).unwrap_or(true) {
                        first_any_line = Some(*line);
                    }
                    if matches!(stmt, Stmt::Say { .. } | Stmt::SksSay(_))
                        && first_say_line.map(|m| *line < m).unwrap_or(true)
                    {
                        first_say_line = Some(*line);
                    }
                }
            }
        }
        let Some(target_line) = first_say_line.or(first_any_line) else {
            return false;
        };
        let ok = self.jump_to_file_line(&norm_target, target_line);
        if ok {
            self.scene.active_transition = None;
        }
        ok
    }

    /// 列出当前项目配置的后期视频滤镜 `(clip_id, 显示名称)`（未配置时返回通用内置滤镜预设名）。
    pub fn list_cinematic_presets(&self) -> Vec<(String, String)> {
        if !self.project_config.videos.cinematic_clips.is_empty() {
            return self
                .project_config
                .videos
                .cinematic_clips
                .iter()
                .map(|(id, cfg)| {
                    let label = if cfg.preset.trim().is_empty() {
                        id.clone()
                    } else {
                        format!("{id} ({})", cfg.preset)
                    };
                    (id.clone(), label)
                })
                .collect();
        }
        vec![
            ("noise_dark".into(), "暗部噪点 (noise_dark)".into()),
            ("noise_bright".into(), "亮部噪点 (noise_bright)".into()),
            ("glitch".into(), "故障色块 (glitch)".into()),
            ("scanline".into(), "扫描线 (scanline)".into()),
            ("matrix".into(), "数字矩阵 (matrix)".into()),
            ("chromatic".into(), "色散故障 (chromatic)".into()),
            ("scratch_dark".into(), "胶片暗划痕 (scratch_dark)".into()),
            ("scratch_light".into(), "胶片灼痕 (scratch_light)".into()),
            ("smoke".into(), "烟雾弥散 (smoke)".into()),
            ("blood".into(), "血溅特效 (blood)".into()),
        ]
    }

    /// 列出全部可用 BGM 曲目 `(asset_path, 显示标题)`（读取完整未过滤鉴赏目录并复用 `SksAssetIndex::list_audio_files("music")`）。
    pub fn list_music_tracks(&self) -> Vec<(String, String)> {
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for tr in &self.full_gallery_catalog.music {
            if !tr.path.is_empty() {
                seen.entry(tr.path.clone()).or_insert_with(|| tr.title.clone());
            }
            for mix in &tr.mixes {
                if !mix.path.is_empty() {
                    seen.entry(mix.path.clone())
                        .or_insert_with(|| format!("{} · {}", tr.title, mix.label));
                }
            }
        }
        for (path, entry) in &self.project_config.gallery.music {
            seen.entry(path.clone()).or_insert_with(|| {
                if entry.title.is_empty() {
                    path.clone()
                } else {
                    entry.title.clone()
                }
            });
        }
        for (stem, rel) in self.catalog.sks_assets.list_audio_files("music") {
            let title = std::path::Path::new(&rel)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&stem)
                .to_string();
            seen.entry(rel).or_insert(title);
        }
        seen.into_iter().collect()
    }

    /// 列出全部可用音效 `(asset_path, 显示标题)`（复用 `SksAssetIndex::list_audio_files("sound")`，保持自然序排序）。
    pub fn list_sound_tracks(&self) -> Vec<(String, String)> {
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for (stem, rel) in self.catalog.sks_assets.list_audio_files("sound") {
            if !seen.insert(rel.clone()) {
                continue;
            }
            let title = std::path::Path::new(&rel)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&stem)
                .to_string();
            out.push((rel, title));
        }
        out
    }

    /// 解析背景资源的本地化中文/多语种地名（来自 `project_config.hud.locations` 含时段拼接；未配置时返回 `None`）。
    pub fn resolve_background_display_name(&self, bg_name: &str) -> Option<String> {
        let clean = bg_name.trim().strip_prefix("bg ").unwrap_or(bg_name.trim());
        let key = extended::resolve_location_key_from_bg(Some(clean))?;
        let lang = self.ui.settings.script_language.trim();
        let lang = if lang.is_empty() { "zh" } else { lang };
        extended::resolve_location_display_name(&self.project_config.hud, &key, lang)
            .or_else(|| extended::resolve_location_display_name(&self.project_config.hud, &key, "zh"))
    }

    /// 列出项目配置中的全部自定义 ScriptCanvas（`project_config.script_extensions.canvases`）。
    pub fn list_catalog_canvases(&self) -> Vec<CanvasCatalogInfo> {
        self.project_config
            .script_extensions
            .canvases
            .iter()
            .map(|(id, cfg)| CanvasCatalogInfo {
                id: id.clone(),
                kind: cfg.kind.clone(),
                looping: cfg.looping,
                blocking: cfg.blocking,
                duration_secs: cfg.duration_secs,
                layers: cfg.layers.clone(),
            })
            .collect()
    }

    /// 列出当前项目已加载的全部动画预设（来自 `animation.sks` / `catalog.sks_animations`，自然序排列）。
    pub fn list_catalog_animations(&self) -> Vec<AnimationCatalogInfo> {
        let mut items: Vec<AnimationCatalogInfo> = self
            .catalog
            .sks_animations
            .values()
            .map(|decl| {
                let total_duration: f32 = decl
                    .keyframes
                    .iter()
                    .map(|kf| kf.duration.max(0.0) as f32)
                    .sum();
                let keyframe_count = decl.keyframes.len();
                let mut properties: Vec<String> = Vec::new();
                let mut push_prop = |raw: &str| {
                    let lower = raw.to_ascii_lowercase();
                    let canon = match lower.as_str() {
                        "xcenter" | "x" => "xcenter",
                        "ycenter" | "y" => "ycenter",
                        "scale" | "zoom" => "scale",
                        "alpha" => "alpha",
                        "rotation" | "rotate" => "rotation",
                        "reveal" | "reveal_bottom" | "revealbottom" => "reveal",
                        "maskreveal" | "mask_reveal" => "maskReveal",
                        other => other,
                    };
                    if !properties.iter().any(|p| p == canon) {
                        properties.push(canon.to_string());
                    }
                };
                for (k, _) in &decl.preset_properties {
                    push_prop(k);
                }
                for kf in &decl.keyframes {
                    for (k, _) in &kf.properties {
                        push_prop(k);
                    }
                }
                let prop_labels: Vec<&str> = properties
                    .iter()
                    .map(|p| match p.as_str() {
                        "xcenter" => "横移",
                        "ycenter" => "纵移",
                        "scale" => "缩放",
                        "alpha" => "透明",
                        "rotation" => "旋转",
                        "reveal" => "揭示",
                        "maskReveal" => "去蒙版",
                        other => other,
                    })
                    .collect();
                let summary = if prop_labels.is_empty() {
                    format!("{total_duration:.2}s · {keyframe_count}帧")
                } else {
                    format!(
                        "{total_duration:.2}s · {keyframe_count}帧 · {}",
                        prop_labels.join("/")
                    )
                };
                AnimationCatalogInfo {
                    name: decl.name.clone(),
                    total_duration,
                    keyframe_count,
                    properties,
                    summary,
                    decl: decl.clone(),
                }
            })
            .collect();
        items.sort_by(|a, b| natural_token_cmp(&a.name, &b.name));
        items
    }

    /// 列出当前项目已加载的全部站位预设（来自 `poses.sks` / `catalog.sks_poses`，自然序排列）。
    pub fn list_catalog_poses(&self) -> Vec<PoseCatalogInfo> {
        let mut items: Vec<PoseCatalogInfo> = self
            .catalog
            .sks_poses
            .iter()
            .map(|(key, decl)| {
                let id = if decl.id.trim().is_empty() {
                    key.clone()
                } else {
                    decl.id.clone()
                };
                let scale_label = if decl.scale <= 0.0 {
                    "自适应".to_string()
                } else if (decl.scale * 10.0 - (decl.scale * 10.0).round()).abs() < 1e-4 {
                    format!("{:.1}x", decl.scale)
                } else {
                    format!("{:.2}x", decl.scale)
                };
                let anchor_label = if decl.anchor.trim().is_empty() {
                    "bottomCenter"
                } else {
                    decl.anchor.trim()
                };
                let summary = format!(
                    "{scale_label} · ({:.2}, {:.2}) · {anchor_label}",
                    decl.xcenter, decl.ycenter
                );
                PoseCatalogInfo {
                    id,
                    decl: decl.clone(),
                    summary,
                }
            })
            .collect();
        items.sort_by(|a, b| natural_token_cmp(&a.id, &b.id));
        items
    }

    /// 返回当前激活的 Canvas ID（若有）。
    pub fn active_canvas_id(&self) -> Option<&str> {
        self.scene.active_canvas.as_ref().map(|c| c.id.as_str())
    }

    /// 返回舞台上最近可见立绘角色的真实图片图层路径（若舞台无可见角色返回空，供调试面板动画预览卡片复用）。
    pub fn active_stage_character_preview_layers(&self) -> Vec<String> {
        let Some(objs) = self.scene.layers.get("master") else {
            return Vec::new();
        };
        let Some(obj) = objs
            .iter()
            .rev()
            .find(|o| !o.is_scene_bg && !o.is_cg && !o.hiding)
        else {
            return Vec::new();
        };
        obj.layers
            .iter()
            .filter_map(|l| match &l.source {
                LayerSource::Image(p) if !p.is_empty() => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    /// 解析指定角色在给定 pose / 第一层差分 / 第二层叠加差分下的真实图片图层路径（兼容 SKS 与 Ren'Py，供调试面板缩略图复用）。
    pub fn resolve_character_preview_layers(
        &self,
        tag_or_id: &str,
        pose: Option<&str>,
        expr_l1: Option<&str>,
        expr_l2: Option<&str>,
    ) -> Vec<String> {
        let is_rpy = self.catalog.layered_images.contains_key(tag_or_id)
            || self.catalog.images.contains_key(tag_or_id);
        if !is_rpy {
            let (_, res_id, _, _, _) =
                resolve_sks_char_target(tag_or_id, &self.catalog.sks_characters);
            let mut expr_tokens = Vec::new();
            if let Some(e1) = expr_l1.filter(|s| !s.trim().is_empty()) {
                expr_tokens.push(e1);
            }
            if let Some(e2) = expr_l2.filter(|s| !s.trim().is_empty()) {
                expr_tokens.push(e2);
            }
            let expr_joined = if expr_tokens.is_empty() {
                None
            } else {
                Some(expr_tokens.join(" "))
            };
            return self
                .catalog
                .sks_assets
                .resolve_character_layers(&res_id, pose, expr_joined.as_deref())
                .into_iter()
                .filter_map(|l| match l.source {
                    LayerSource::Image(p) if !p.is_empty() => Some(p),
                    _ => None,
                })
                .collect();
        }
        let mut attrs = Vec::new();
        if let Some(p) = pose.filter(|s| !s.trim().is_empty()) {
            attrs.push(p.to_string());
        }
        if let Some(e1) = expr_l1.filter(|s| !s.trim().is_empty()) {
            attrs.push(e1.to_string());
        }
        if let Some(e2) = expr_l2.filter(|s| !s.trim().is_empty()) {
            attrs.push(e2.to_string());
        }
        let mut ctx = self.eval_ctx();
        let (resolved, _) = self.catalog.resolve_displayable(tag_or_id, &attrs, &mut ctx);
        resolved
            .into_iter()
            .filter_map(|l| match l.source {
                LayerSource::Image(p) if !p.is_empty() => Some(p),
                _ => None,
            })
            .collect()
    }

    /// 列出当前全部运行时变量（供变量监视面板展示）。
    pub fn list_vars(&self) -> Vec<(String, String)> {
        self.vars
            .iter()
            .map(|(k, v)| (k.clone(), format_value_compact(v)))
            .collect()
    }

    /// 返回当前 `master` 图层活跃的 tag 列表。
    pub fn dev_active_stage_tags(&self) -> Vec<String> {
        self.scene
            .layers
            .get("master")
            .map(|objs| objs.iter().map(|o| o.tag.clone()).collect())
            .unwrap_or_default()
    }

    /// 返回当前正在播放的 BGM 资产路径/规格（供调试面板同步状态）。
    pub fn current_music_spec(&self) -> Option<&str> {
        self.current_music_spec.as_deref()
    }

    /// 返回当前活跃的循环音效（`play sound ... loop`）资产路径列表。
    pub fn active_looping_sounds(&self) -> &[String] {
        &self.active_looping_sounds
    }

    pub(crate) fn record_active_looping_sound(&mut self, spec: &str) {
        let clean = strip_audio_from_prefix(spec).to_string();
        if !clean.is_empty() && !self.active_looping_sounds.contains(&clean) {
            self.active_looping_sounds.push(clean);
        }
    }

    /// 按目标循环音效集合同步 `AudioChannel::Sound`：
    /// - 集合一致且非空时保持连贯播放不重头打断；
    /// - 集合变化时停止旧音效（同时推进 `sound_gen` 取消在途异步解码）并播放目标循环音效；
    /// - 目标为空且 `clear_if_empty` 为真时停止全部活跃音效（含残留循环音或未播完的单次音效）。
    fn sync_looping_sounds(
        &mut self,
        desired: Vec<String>,
        clear_if_empty: bool,
        fade_secs: f32,
    ) {
        if !desired.is_empty() {
            if self.active_looping_sounds != desired {
                self.audio.stop(AudioChannel::Sound, fade_secs);
                for track in &desired {
                    let _ = self.audio.play_from_store(
                        self.assets.as_ref(),
                        AudioChannel::Sound,
                        track,
                        true,
                        fade_secs,
                        0.0,
                        1.0,
                    );
                }
                self.active_looping_sounds = desired;
            }
        } else if clear_if_empty {
            self.audio.stop(AudioChannel::Sound, fade_secs);
            self.active_looping_sounds.clear();
        }
    }

    /// 计算当前运行时变量的轻量指纹（供调试面板检测变量变化）。
    pub fn vars_fingerprint(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |bytes: &[u8]| {
            for &b in bytes {
                h ^= b as u64;
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        for (k, v) in &self.vars {
            feed(k.as_bytes());
            feed(b"=");
            match v {
                Value::None => feed(b"N"),
                Value::Bool(b) => feed(if *b { b"T" } else { b"F" }),
                Value::Int(i) => feed(&i.to_le_bytes()),
                Value::Float(f) => feed(&f.to_bits().to_le_bytes()),
                Value::Str(s) => {
                    feed(b"S");
                    feed(s.as_bytes());
                }
                Value::List(items) => {
                    feed(b"L");
                    feed(&items.len().to_le_bytes());
                }
                Value::Dict(map) => {
                    feed(b"D");
                    feed(&map.len().to_le_bytes());
                }
            }
            feed(b";");
        }
        h
    }

    /// 直接跳转到指定 `label` 并推进到首句等待点（供调试器与工作台导航使用）。
    /// 跳转前同样沿控制流前驱静默重建舞台与上下文，避免无前导 `scene` 的标签黑屏或残留无关旧场。
    pub fn jump_to_label(&mut self, label: &str) -> bool {
        let Some(&target_pc) = self.labels.get(label) else {
            return false;
        };
        self.ensure_in_game_stage();
        self.ui.splash = None;
        self.main_menu_bgm_active = false;
        self.gallery_media_started = false;
        self.call_stack.clear();
        self.waiting_click = false;
        self.waiting_transition = false;
        self.waiting_canvas = false;
        self.waiting_overlay_close = false;
        self.reset_extended_in_game_state();
        self.sync_script_canvas_view();
        self.pending_scene_transition = false;
        self.pending_hide_transition = false;
        self.pending_post_transition_pause = None;
        self.clear_sks_line_timers();
        self.pause_timer = None;
        self.toggle_skip_mode = false;
        self.ui.dialogue.auto_mode = false;
        self.sync_skip_mode();
        self.ui.choices.clear();
        self.ui.dialogue.visible = false;
        self.audio.stop(AudioChannel::Voice, 0.0);

        self.rebuild_story_state_up_to(target_pc, true, true);

        self.pc = target_pc;
        self.after_rollback = true;
        self.step_until_wait();
        self.after_rollback = false;
        self.finish_current_typewriter_immediately();
        self.emit_cinematic_video_sync();
        self.emit_anime_video_sync();
        true
    }

    /// 跳转到指定 `.rpy` 文件的指定行号，完整静默重放所在 `label` 内的舞台、NVL 块、遮罩、变量、BGM 与语音上下文，
    /// 并重建近期回滚栈，确保跳转后画面精确且继续推进/回退完全连贯。
    pub fn jump_to_file_line(&mut self, file: &str, line: usize) -> bool {
        let norm_target = file.replace('\\', "/");
        let mut best: Option<(usize, usize)> = None; // (dist, pc)
        for ((f, l), &pc) in &self.file_line_to_pc {
            if f == &norm_target || f.ends_with(&format!("/{norm_target}")) {
                let dist = if *l >= line {
                    (*l - line) * 2
                } else {
                    (line - *l) * 2 + 1
                };
                if best.map(|(bd, _)| dist < bd).unwrap_or(true) {
                    best = Some((dist, pc));
                }
            }
        }
        let Some((_, target_pc)) = best else {
            return false;
        };
        self.ensure_in_game_stage();
        self.ui.splash = None;
        self.main_menu_bgm_active = false;
        self.gallery_media_started = false;
        self.waiting_click = false;
        self.waiting_transition = false;
        self.waiting_canvas = false;
        self.waiting_overlay_close = false;
        self.reset_extended_in_game_state();
        self.sync_script_canvas_view();
        self.pending_scene_transition = false;
        self.pending_hide_transition = false;
        self.pending_post_transition_pause = None;
        self.clear_sks_line_timers();
        self.pause_timer = None;
        self.toggle_skip_mode = false;
        self.ui.dialogue.auto_mode = false;
        self.sync_skip_mode();
        self.ui.choices.clear();
        self.audio.stop(AudioChannel::Voice, 0.0);

        self.rebuild_story_state_up_to(target_pc, true, true);

        let prev_hist_len = self.ui.history.len();
        let prev_last_hist = self
            .ui
            .history
            .last()
            .map(|h| (h.speaker.clone(), h.text.clone()));

        self.pc = target_pc;
        self.after_rollback = true;
        self.step_until_wait();
        self.after_rollback = false;
        self.finish_current_typewriter_immediately();

        // 编辑器来回点击同一行预览时不往履历里堆叠重复条目
        if self.ui.history.len() > prev_hist_len {
            if let (Some(prev), Some(curr)) = (prev_last_hist, self.ui.history.last()) {
                if prev.0 == curr.speaker && prev.1 == curr.text {
                    self.truncate_history_to(prev_hist_len);
                }
            }
        }
        self.emit_cinematic_video_sync();
        self.emit_anime_video_sync();
        true
    }

    /// 剧本热重载（保持当前位置）：
    /// 1. 记录当前 `(file, line, label, node_id)` 与快照；
    /// 2. 原子重解析全部 `.rpy` / `.sks`（任一文件语法报错则不破坏当前运行态）；
    /// 3. 重建 `ops`/`labels`/`catalog`/`characters`/`node_id_to_pc`/`file_line_to_pc`；
    /// 4. 三级回定位：`node_id` 精确匹配 -> 同文件最近 `(file, line)` -> 同 `label` 开头；
    /// 5. 若改动了当前句之前同段 `show`/`scene`，从最近场景锚点静默重放到当前句并原地刷新显示。
    pub fn reload_scripts_preserving_position(&mut self) -> Result<HotReloadReport> {
        self.reload_scripts_preserving_position_inner(None)
    }

    /// 剧本实时热重载（内存覆写版）：
    /// 在解析阶段使用编辑器内存中的 `override_src` 覆盖匹配 `override_rel_path` 的脚本，
    /// 其余脚本仍从磁盘/资源读取。若任一文件解析失败（例如未闭合双引号或半截指令），
    /// 提前返回 `Err` 且绝不修改当前 `ops`/`scene`/`ui`/`pc`，完整保留旧预览。
    pub fn reload_scripts_preserving_position_with_override(
        &mut self,
        override_rel_path: &str,
        override_src: &str,
    ) -> Result<HotReloadReport> {
        self.reload_scripts_preserving_position_inner(Some((override_rel_path, override_src)))
    }

    /// 将 `project_config.editor.character_pose_rules` 规范化并同步至 `catalog.sks_assets.pose_rules`
    /// （同时兼容按角色资源 ID 或 `characters.sks` 角色别名配置）。
    pub fn sync_sks_pose_rules(&mut self) {
        let mut expanded: BTreeMap<String, Vec<saki_assets::EditorCharacterPoseRule>> =
            BTreeMap::new();
        for (raw_key, rules) in &self.project_config.editor.character_pose_rules {
            let key_lower = raw_key.trim().to_ascii_lowercase();
            if key_lower.is_empty() || rules.is_empty() {
                continue;
            }
            expanded
                .entry(key_lower.clone())
                .or_default()
                .extend(rules.iter().cloned());
            for (char_id, decl) in &self.catalog.sks_characters {
                if char_id.trim().eq_ignore_ascii_case(&key_lower) {
                    let res_lower = decl.resource_id.trim().to_ascii_lowercase();
                    if !res_lower.is_empty() && res_lower != key_lower {
                        expanded
                            .entry(res_lower)
                            .or_default()
                            .extend(rules.iter().cloned());
                    }
                }
            }
        }
        self.catalog.sks_assets.pose_rules = expanded;
    }

    fn rebuild_gallery_catalog_from_assets(&mut self) {
        let hidden_unlocked = self
            .project_config
            .gallery_unlock
            .hidden_flag
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|flag| self.persistent.data.get(flag).is_some_and(Value::is_truthy))
            .unwrap_or_else(|| self.project_config.gallery_unlock.unlock_flag.is_none());
        let all_files = self.assets.list_files();
        self.full_gallery_catalog = GalleryCatalog::load_from_store_with_config_and_files(
            self.assets.as_ref(),
            &self.project_config,
            hidden_unlocked,
            Some(&all_files),
        );
        self.refresh_gallery_catalog();
    }

    fn clear_image_dim_cache(&self) {
        if let Ok(mut cache) = self.image_dim_cache.lock() {
            cache.clear();
        }
    }

    /// 重新扫描资源索引并校验 `images/` 重名冲突（用于工作台图片增删改热重载）。
    pub fn refresh_sks_asset_index(&mut self) -> Result<()> {
        let mut sks_assets = SksAssetIndex::try_build_from_store(self.assets.as_ref())
            .map_err(|dups| anyhow::anyhow!(format_duplicate_image_errors(&dups)))?;
        sks_assets.pose_overlays = self.project_config.character_pose_overlays.clone();
        self.catalog.sks_assets = sks_assets;
        self.sync_sks_pose_rules();
        self.rebuild_gallery_catalog_from_assets();
        self.clear_image_dim_cache();
        Ok(())
    }

    fn reload_scripts_preserving_position_inner(
        &mut self,
        override_file: Option<(&str, &str)>,
    ) -> Result<HotReloadReport> {
        let was_in_game = self.ui.in_game;
        let old_screen = self.ui.screen;
        let old_snap = self.current_say_snapshot.clone();
        let old_cur_pc = self
            .pc
            .saturating_sub(1)
            .min(self.ops.len().saturating_sub(1));
        let (old_node_id, old_file, old_line, old_label) = if was_in_game && !self.ops.is_empty() {
            let mut found = (None, None, None, self.label_for_pc(old_cur_pc));
            for offset in 0..=16usize {
                let Some(idx) = old_cur_pc.checked_sub(offset) else {
                    break;
                };
                if let Some(FlatOp::Node {
                    node_id,
                    file,
                    line,
                    ..
                }) = self.ops.get(idx)
                {
                    found = (
                        Some(node_id.clone()),
                        Some(file.clone()),
                        Some(*line),
                        self.label_for_pc(idx),
                    );
                    break;
                }
            }
            found
        } else {
            (None, None, None, None)
        };

        // 先全量解析（同时支持 `.rpy` 与 `.sks`），确保任一脚本语法有误时不污染当前 VM 状态
        let game_dir = self.project_meta.game_dir.clone();
        let mut script_files = collect_local_script_files(&game_dir);
        if script_files.is_empty() {
            let all_files = self.assets.list_files();
            script_files = filter_discoverable_script_paths(&all_files, ScriptFormatFilter::All);
        }

        let override_match_idx = override_file
            .and_then(|(ov_rel, _)| find_override_script_index(&script_files, ov_rel));

        let mut parsed_files: Vec<ScriptFile> = Vec::with_capacity(script_files.len());
        for (idx, rel) in script_files.iter().enumerate() {
            let src = if Some(idx) == override_match_idx {
                override_file
                    .map(|(_, s)| s.to_string())
                    .unwrap_or_default()
            } else {
                let full = game_dir.join(rel);
                if full.is_file() {
                    std::fs::read_to_string(&full)?
                } else {
                    self.assets.read_text(rel)?
                }
            };
            parsed_files.push(parse_script_file(rel, &src)?);
        }

        // 原子切换编译结果与索引（磁盘热重载时顺便重读 `saki.config.json` / `saki.editor.json`）
        if override_file.is_none() {
            if let Ok(reloaded_cfg) = ProjectConfig::load_for_game_dir(&game_dir) {
                self.project_config = reloaded_cfg;
                self.scene.transition_aliases = self.project_config.transition_aliases.clone();
                self.apply_project_config_to_scene();
                self.ui.speaker_styles = self.project_config.dialogue_speaker_styles.clone();
            }
        }
        let mut new_catalog = DisplayableCatalog::default();
        new_catalog.register_builtins();
        let mut sks_assets = SksAssetIndex::try_build_from_store(self.assets.as_ref())
            .map_err(|dups| anyhow::anyhow!(format_duplicate_image_errors(&dups)))?;
        sks_assets.pose_overlays = self.project_config.character_pose_overlays.clone();
        new_catalog.sks_assets = sks_assets;
        for prefix in ["assets/images/bg", "images/bg"] {
            for (img_name, rel_path) in self.assets.discover_auto_backgrounds(prefix) {
                new_catalog.images.entry(img_name).or_insert(ImageEntry {
                    value: Some(Expr::Str(rel_path)),
                    atl: Vec::new(),
                    fit_to_viewport: true,
                });
            }
        }
        self.catalog = new_catalog;
        self.characters.clear();
        self.sks_configs.clear();
        self.ops.clear();
        self.labels.clear();
        self.label_locations.clear();
        self.pc_labels.clear();
        self.node_id_to_pc.clear();
        self.file_line_to_pc.clear();
        self.script_files = script_files.clone();
        let prev_vars = self.vars.clone();
        self.vars.clear();
        for (k, v) in &self.project_config.defines {
            self.vars
                .entry(k.clone())
                .or_insert_with(|| save::json_to_value(v));
        }
        self.compile_scripts(&parsed_files);
        self.sync_sks_pose_rules();
        self.rebuild_gallery_catalog_from_assets();
        self.clear_image_dim_cache();
        self.sync_flowchart_unlocks();

        if !was_in_game {
            return Ok(HotReloadReport {
                reloaded_files: parsed_files.len(),
                label_count: self.labels.len(),
                matched_by: "idle".into(),
                file: None,
                line: None,
                label: None,
            });
        }

        // 三级回定位：node_id -> 同文件最近 (file, line) -> 同 label 开头
        let (matched_by, target_pc) = if let Some(ref nid) = old_node_id {
            if let Some(&pc) = self.node_id_to_pc.get(nid) {
                ("node_id".to_string(), pc)
            } else if let (Some(f), Some(l)) = (&old_file, old_line) {
                if let Some(pc) = self.find_nearest_pc_in_file(f, l) {
                    ("file_line".to_string(), pc)
                } else if let Some(pc) = old_label.as_deref().and_then(|lb| self.labels.get(lb).copied()) {
                    ("label".to_string(), pc)
                } else {
                    ("fallback".to_string(), 0)
                }
            } else if let Some(pc) = old_label.as_deref().and_then(|lb| self.labels.get(lb).copied()) {
                ("label".to_string(), pc)
            } else {
                ("fallback".to_string(), 0)
            }
        } else if let (Some(f), Some(l)) = (&old_file, old_line) {
            if let Some(pc) = self.find_nearest_pc_in_file(f, l) {
                ("file_line".to_string(), pc)
            } else if let Some(pc) = old_label.as_deref().and_then(|lb| self.labels.get(lb).copied()) {
                ("label".to_string(), pc)
            } else {
                ("fallback".to_string(), 0)
            }
        } else if let Some(pc) = old_label.as_deref().and_then(|lb| self.labels.get(lb).copied()) {
            ("label".to_string(), pc)
        } else {
            ("fallback".to_string(), 0)
        };

        // 恢复快照并从最近场景锚点静默重放同段 scene/show/hide 到当前句
        if let Some(ref snap) = old_snap {
            self.vars = snap.vars.clone();
            self.call_stack = snap.call_stack.clone();
            self.reset_scene_with_aliases(snap.scene.clone());
        } else {
            self.vars = prev_vars;
        }
        self.rebuild_story_state_up_to(target_pc, false, false);

        // 原地重执行当前句（不制造重复历史条目与回滚条目）
        let prev_hist_len = self.ui.history.len();
        self.current_say_snapshot = None;
        self.waiting_click = false;
        self.waiting_transition = false;
        self.waiting_canvas = false;
        self.waiting_overlay_close = false;
        self.restore_extended_state_after_load_or_rollback();
        self.sync_script_canvas_view();
        self.pending_scene_transition = false;
        self.pending_hide_transition = false;
        self.pending_post_transition_pause = None;
        self.clear_sks_line_timers();
        self.pause_timer = None;
        self.ui.choices.clear();
        self.pc = target_pc;
        self.after_rollback = true;
        self.step_until_wait();
        self.after_rollback = false;
        self.finish_current_typewriter_immediately();

        if prev_hist_len > 0 && self.ui.history.len() > prev_hist_len {
            if let Some(mut newest) = self.ui.history.pop() {
                newest.index = prev_hist_len - 1;
                self.ui.history[prev_hist_len - 1] = newest;
            }
            if self.history_snapshots.len() > prev_hist_len {
                if let Some(mut newest_snap) = self.history_snapshots.pop() {
                    if let Some(ref mut s) = newest_snap {
                        s.history_len = prev_hist_len;
                    }
                    if let Some(slot) = self.history_snapshots.get_mut(prev_hist_len - 1) {
                        *slot = newest_snap;
                    }
                }
            }
            if self.history_timestamps.len() > prev_hist_len {
                if let Some(newest_ts) = self.history_timestamps.pop() {
                    if let Some(slot) = self.history_timestamps.get_mut(prev_hist_len - 1) {
                        *slot = newest_ts;
                    }
                }
            }
            self.truncate_history_to(prev_hist_len);
            if let Some(ref mut cur) = self.current_say_snapshot {
                cur.history_len = prev_hist_len;
            }
        }

        self.ui.screen = old_screen;
        self.emit_cinematic_video_sync();
        self.emit_anime_video_sync();

        let loc = self.current_source_location();
        Ok(HotReloadReport {
            reloaded_files: parsed_files.len(),
            label_count: self.labels.len(),
            matched_by,
            file: loc.as_ref().map(|(f, _, _)| f.clone()),
            line: loc.as_ref().map(|(_, l, _)| *l),
            label: loc.and_then(|(_, _, lb)| lb),
        })
    }

    fn find_nearest_pc_in_file(&self, file: &str, line: usize) -> Option<usize> {
        let mut best: Option<(usize, usize)> = None;
        for ((f, l), &pc) in &self.file_line_to_pc {
            if f == file {
                let dist = l.abs_diff(line);
                if best.map(|(bd, _)| dist < bd).unwrap_or(true) {
                    best = Some((dist, pc));
                }
            }
        }
        best.map(|(_, pc)| pc)
    }

    /// 格式化单条 NVL 台词（与 `Stmt::Say` 中的展示规则一致，供预扫描与状态重放共用）。
    fn format_nvl_entry_text(&self, mode: &str, who: Option<&str>, what: &str) -> (String, String) {
        let speaker_name = match who {
            Some(w) => self
                .characters
                .get(w)
                .map(|c| c.display_name.clone())
                .unwrap_or_else(|| w.to_string()),
            None => String::new(),
        };
        let clean_text = strip_renpy_text_tags(what);
        match mode {
            "nvl2" => {
                let formatted = if !speaker_name.is_empty()
                    && !clean_text.is_empty()
                    && !(clean_text.starts_with('「') && clean_text.ends_with('」'))
                {
                    format!("「{clean_text}」")
                } else {
                    clean_text
                };
                (String::new(), formatted)
            }
            "nvl6" | "nvl3" | "nvl4" | "nvl5" => (String::new(), clean_text),
            _ => (speaker_name, clean_text),
        }
    }

    /// 预扫描 `nvl2` / `nvl6` 块内从 `start_pc` 到对应 `end`/切换模式/标签边界之间的全部台词，
    /// 使渲染端从第一句起就能按最终整块高度垂直居中。
    fn scan_nvl_block_expected_lines(&self, start_pc: usize, mode: &str) -> Vec<String> {
        if !matches!(mode, "nvl2" | "nvl6" | "nvln") {
            return Vec::new();
        }
        let anchor_label = self.label_start_pc_for(start_pc.saturating_sub(1));
        let mut lines = Vec::new();
        let max_scan = (start_pc + 256).min(self.ops.len());
        for idx in start_pc..max_scan {
            if idx > start_pc && self.label_start_pc_for(idx) != anchor_label {
                break;
            }
            match self.ops.get(idx) {
                Some(FlatOp::Node { stmt, .. }) => match stmt {
                    Stmt::NvlMode { .. }
                    | Stmt::Menu { .. }
                    | Stmt::Jump { .. }
                    | Stmt::Call { .. }
                    | Stmt::Return { .. } => break,
                    Stmt::Say { who, what, .. } => {
                        let (_, text) = self.format_nvl_entry_text(mode, who.as_deref(), what);
                        if !text.is_empty() {
                            lines.push(text);
                        }
                    }
                    Stmt::SksSay(s) => {
                        let loc = self.localize_text(&s.dialogue);
                        let text = strip_renpy_text_tags(&clean_rich_text(&loc));
                        if !text.is_empty() {
                            lines.push(text);
                        }
                    }
                    _ => {}
                },
                Some(FlatOp::JumpIfFalse { .. }) | Some(FlatOp::JumpUncond { .. }) | None => {
                    break;
                }
            }
        }
        lines
    }

    /// 读档位于 `nvl2` / `nvl6` / `nvln` 块中段时，回溯找到该块起点并重新计算预扫描行表。
    fn find_enclosing_nvl_expected_lines(&self, pc: usize, mode: &str) -> Vec<String> {
        if !matches!(mode, "nvl2" | "nvl6" | "nvln") {
            return Vec::new();
        }
        let label_start = self.label_start_pc_for(pc);
        let search_end = pc.min(self.ops.len());
        for idx in (label_start..search_end).rev() {
            if let Some(FlatOp::Node {
                stmt: Stmt::NvlMode { mode: m, end },
                ..
            }) = self.ops.get(idx)
            {
                if *end || m == "adv" || m == "clear" {
                    break;
                }
                if m == mode {
                    return self.scan_nvl_block_expected_lines(idx + 1, mode);
                }
            }
        }
        Vec::new()
    }

    /// 沿着从 `label_start` 到 `target_pc` 的可达路径收集指令 PC（兼容 `if/elif/else` 分支目标定位）。
    fn resolve_replay_path(&self, label_start: usize, target_pc: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut idx = label_start;
        let mut guard = 0usize;
        while idx < target_pc && idx < self.ops.len() && guard < 4096 {
            guard += 1;
            match self.ops.get(idx) {
                Some(FlatOp::Node { .. }) => {
                    out.push(idx);
                    idx += 1;
                }
                Some(FlatOp::JumpUncond { target }) => {
                    let t = *target;
                    if t > idx && t <= target_pc {
                        idx = t;
                    } else {
                        idx += 1;
                    }
                }
                Some(FlatOp::JumpIfFalse { condition, target }) => {
                    let t = *target;
                    if t > idx && t <= target_pc {
                        let target_in_else = t
                            .checked_sub(1)
                            .and_then(|end_if| self.ops.get(end_if))
                            .is_some_and(|op| {
                                matches!(
                                    op,
                                    FlatOp::JumpUncond { target: after_else }
                                        if *after_else > target_pc
                                )
                            });
                        // 若 if 分支必然以 Jump/Return 退出（无法落到分支之后），则能够到达 t 之后的执行路径必然跳过了该 if 分支
                        let if_branch_always_exits = t > idx + 1
                            && matches!(self.ops.get(t - 1), Some(FlatOp::JumpUncond { .. }))
                            && !block_can_fall_through(&self.ops, idx + 1, t - 1);
                        if target_in_else || if_branch_always_exits {
                            idx = t;
                        } else {
                            let mut ctx = self.eval_ctx();
                            let truth = eval_expr(condition, &mut ctx)
                                .map(|v| v.is_truthy())
                                .unwrap_or(false);
                            if truth {
                                idx += 1;
                            } else {
                                idx = t;
                            }
                        }
                    } else {
                        idx += 1;
                    }
                }
                None => break,
            }
        }
        out
    }

    fn replay_step_matches<F>(&self, step: &ReplayStep, pred: F) -> bool
    where
        F: Fn(&Self, &Stmt) -> bool,
    {
        match step {
            ReplayStep::Op(pc) => matches!(
                self.ops.get(*pc),
                Some(FlatOp::Node { stmt, .. }) if pred(self, stmt)
            ),
            ReplayStep::Inline(stmt) => pred(self, stmt),
        }
    }

    fn replay_step_is_master_scene(&self, step: &ReplayStep) -> bool {
        self.replay_step_matches(step, |_, stmt| is_master_scene_stmt(stmt))
    }

    fn stmt_is_music_state(&self, stmt: &Stmt) -> bool {
        match stmt {
            Stmt::Play { channel, .. } | Stmt::Stop { channel, .. } => {
                parse_channel(channel) == AudioChannel::Music
            }
            Stmt::Dollar {
                parsed: DollarStmt::Expr(Expr::Call { callee, .. }),
                ..
            } => {
                let name = expr_dotted_name(callee);
                let (canonical, _) = self.resolve_command_alias(&name);
                matches!(canonical, "renpy.music.play" | "renpy.music.stop")
            }
            _ => false,
        }
    }

    fn stmt_is_sound_stop(&self, stmt: &Stmt) -> bool {
        match stmt {
            Stmt::Stop { channel, .. } => parse_channel(channel) == AudioChannel::Sound,
            Stmt::Dollar {
                parsed: DollarStmt::Expr(Expr::Call { callee, .. }),
                ..
            } => {
                let name = expr_dotted_name(callee);
                let (canonical, _) = self.resolve_command_alias(&name);
                canonical == "renpy.sound.stop"
            }
            _ => false,
        }
    }

    fn stmt_is_looping_sound_state(&self, stmt: &Stmt) -> bool {
        match stmt {
            Stmt::Play {
                channel, looping, ..
            } => parse_channel(channel) == AudioChannel::Sound && looping.unwrap_or(false),
            Stmt::Stop { channel, .. } => parse_channel(channel) == AudioChannel::Sound,
            Stmt::Dollar {
                parsed: DollarStmt::Expr(Expr::Call { callee, kwargs, .. }),
                ..
            } => {
                let name = expr_dotted_name(callee);
                let (canonical, _) = self.resolve_command_alias(&name);
                match canonical {
                    "renpy.sound.stop" => true,
                    "renpy.sound.play" => {
                        let mut ctx = self.eval_ctx();
                        kwargs
                            .iter()
                            .find(|(k, _)| k == "loop")
                            .and_then(|(_, e)| eval_expr(e, &mut ctx).ok())
                            .map(|v| v.is_truthy())
                            .unwrap_or(false)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn edge_segment_matches<F>(&self, edge: &LabelIncomingEdge, pred: F) -> bool
    where
        F: Fn(&Self, &Stmt) -> bool,
    {
        if edge.inline_prefix.iter().any(|stmt| pred(self, stmt)) {
            return true;
        }
        self.resolve_replay_path(edge.pred_label_start, edge.pred_end_pc)
            .into_iter()
            .any(|pc| {
                matches!(
                    self.ops.get(pc),
                    Some(FlatOp::Node { stmt, .. }) if pred(self, stmt)
                )
            })
    }

    fn edge_segment_has_master_scene(&self, edge: &LabelIncomingEdge) -> bool {
        self.edge_segment_matches(edge, |_, stmt| is_master_scene_stmt(stmt))
    }

    /// 沿预计算的跨脚本/跨 `label` 前驱图做广度优先回溯，寻找满足 `edge_matches` 的最短、最高优先级前驱链。
    /// 返回 `(命中条件的前驱链, 若无命中时的首个可达前驱链兜底)`。
    fn resolve_upstream_chain_matching<F>(
        &self,
        target_label_start: usize,
        max_kind_priority: u8,
        max_flow_rank: u8,
        max_hops: usize,
        max_expanded: usize,
        mut edge_matches: F,
    ) -> (Option<Vec<LabelIncomingEdge>>, Option<Vec<LabelIncomingEdge>>)
    where
        F: FnMut(&Self, &LabelIncomingEdge) -> bool,
    {
        let mut expanded: HashSet<usize> = HashSet::new();
        expanded.insert(target_label_start);
        let mut queue: VecDeque<(usize, Vec<LabelIncomingEdge>)> = VecDeque::new();
        queue.push_back((target_label_start, Vec::new()));
        let mut fallback_chain: Option<Vec<LabelIncomingEdge>> = None;

        while let Some((curr_label, chain)) = queue.pop_front() {
            let Some(edges) = self.label_flow_graph.incoming.get(&curr_label) else {
                continue;
            };
            for edge in edges {
                if edge.kind_priority > max_kind_priority || edge.flow_rank > max_flow_rank {
                    continue;
                }
                if edge.pred_label_start == target_label_start
                    || chain
                        .iter()
                        .any(|e| e.pred_label_start == edge.pred_label_start)
                {
                    continue;
                }
                let mut next_chain = chain.clone();
                next_chain.push(edge.clone());

                if edge_matches(self, edge) {
                    return (Some(next_chain), fallback_chain);
                }

                if fallback_chain.is_none() {
                    fallback_chain = Some(next_chain.clone());
                }

                if next_chain.len() < max_hops
                    && expanded.len() < max_expanded
                    && expanded.insert(edge.pred_label_start)
                {
                    queue.push_back((edge.pred_label_start, next_chain));
                }
            }
        }

        (None, fallback_chain)
    }

    /// 沿预计算的跨脚本/跨 `label` 前驱图做广度优先回溯，寻找包含主图层 `scene` 的最短、最高优先级前驱链。
    /// 返回 `(找到 scene 的前驱链, 若无任何上游 scene 时的首个可达前驱链兜底)`。
    fn resolve_upstream_chain_for_scene(
        &self,
        target_label_start: usize,
        max_kind_priority: u8,
        max_flow_rank: u8,
    ) -> (Option<Vec<LabelIncomingEdge>>, Option<Vec<LabelIncomingEdge>>) {
        self.resolve_upstream_chain_matching(
            target_label_start,
            max_kind_priority,
            max_flow_rank,
            32,
            256,
            Self::edge_segment_has_master_scene,
        )
    }

    fn apply_replay_music_stmt(
        &self,
        stmt: &Stmt,
        desired_music: &mut Option<(String, bool)>,
        desired_queue_music: &mut Option<(String, bool)>,
    ) {
        match stmt {
            Stmt::Play {
                channel,
                file,
                looping,
                ..
            } if parse_channel(channel) == AudioChannel::Music => {
                let mut ctx = self.eval_ctx();
                if let Ok(Value::Str(raw_spec)) = eval_expr(file, &mut ctx) {
                    let spec = self.resolve_audio_spec(channel, &raw_spec);
                    let clean = strip_audio_from_prefix(&spec).to_string();
                    if !clean.is_empty() {
                        *desired_music = Some((clean, looping.unwrap_or(true)));
                        *desired_queue_music = None;
                    }
                }
            }
            Stmt::Queue {
                channel,
                file,
                looping,
            } if parse_channel(channel) == AudioChannel::Music => {
                let mut ctx = self.eval_ctx();
                if let Ok(Value::Str(raw_spec)) = eval_expr(file, &mut ctx) {
                    let spec = self.resolve_audio_spec(channel, &raw_spec);
                    let clean = strip_audio_from_prefix(&spec).to_string();
                    if !clean.is_empty() {
                        *desired_queue_music = Some((clean, looping.unwrap_or(true)));
                    }
                }
            }
            Stmt::Stop { channel, .. } if parse_channel(channel) == AudioChannel::Music => {
                *desired_music = None;
                *desired_queue_music = None;
            }
            Stmt::Dollar {
                parsed:
                    DollarStmt::Expr(Expr::Call {
                        callee,
                        args,
                        kwargs,
                    }),
                ..
            } => {
                let name = expr_dotted_name(callee);
                let (canonical, _) = self.resolve_command_alias(&name);
                match canonical {
                    "renpy.music.play" => {
                        let mut ctx = self.eval_ctx();
                        if let Some(Value::Str(spec)) =
                            args.first().and_then(|e| eval_expr(e, &mut ctx).ok())
                        {
                            let clean = strip_audio_from_prefix(&spec).to_string();
                            let lp = kwargs
                                .iter()
                                .find(|(k, _)| k == "loop")
                                .and_then(|(_, e)| eval_expr(e, &mut ctx).ok())
                                .map(|v| v.is_truthy())
                                .unwrap_or(true);
                            if !clean.is_empty() {
                                *desired_music = Some((clean, lp));
                                *desired_queue_music = None;
                            }
                        }
                    }
                    "renpy.music.stop" => {
                        *desired_music = None;
                        *desired_queue_music = None;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn apply_replay_looping_sound_stmt(
        &self,
        stmt: &Stmt,
        desired_looping_sounds: &mut Vec<String>,
    ) {
        match stmt {
            Stmt::Play {
                channel,
                file,
                looping,
                ..
            } if parse_channel(channel) == AudioChannel::Sound && looping.unwrap_or(false) => {
                let mut ctx = self.eval_ctx();
                if let Ok(Value::Str(raw_spec)) = eval_expr(file, &mut ctx) {
                    let spec = self.resolve_audio_spec(channel, &raw_spec);
                    let clean = strip_audio_from_prefix(&spec).to_string();
                    if !clean.is_empty() && !desired_looping_sounds.contains(&clean) {
                        desired_looping_sounds.push(clean);
                    }
                }
            }
            Stmt::Stop { channel, .. } if parse_channel(channel) == AudioChannel::Sound => {
                desired_looping_sounds.clear();
            }
            Stmt::Dollar {
                parsed:
                    DollarStmt::Expr(Expr::Call {
                        callee,
                        args,
                        kwargs,
                    }),
                ..
            } => {
                let name = expr_dotted_name(callee);
                let (canonical, _) = self.resolve_command_alias(&name);
                match canonical {
                    "renpy.sound.play" => {
                        let mut ctx = self.eval_ctx();
                        let lp = kwargs
                            .iter()
                            .find(|(k, _)| k == "loop")
                            .and_then(|(_, e)| eval_expr(e, &mut ctx).ok())
                            .map(|v| v.is_truthy())
                            .unwrap_or(false);
                        if lp {
                            if let Some(Value::Str(raw_spec)) =
                                args.first().and_then(|e| eval_expr(e, &mut ctx).ok())
                            {
                                let spec = self.resolve_audio_spec("sound", &raw_spec);
                                let clean = strip_audio_from_prefix(&spec).to_string();
                                if !clean.is_empty() && !desired_looping_sounds.contains(&clean) {
                                    desired_looping_sounds.push(clean);
                                }
                            }
                        }
                    }
                    "renpy.sound.stop" => {
                        desired_looping_sounds.clear();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// 独立于视觉 `scene` 边界，仅沿显式前向控制流（`jump`/`call`/`menu`/同文件顺延，`kind_priority == 0, flow_rank <= 1`）
    /// 回溯进入 `from_label_start` 时的初始 BGM 状态（`play music` / `queue music` / `stop music`）。
    /// 不跨无关文件的字母序顺延（`kind_priority == 1`），也不沿回跳环边（`flow_rank >= 2`）倒灌。
    fn resolve_upstream_music_state(
        &self,
        from_label_start: usize,
    ) -> (Option<(String, bool)>, Option<(String, bool)>) {
        if self.label_flow_graph.static_ops_len == 0 {
            return (None, None);
        }
        let (music_chain, _) = self.resolve_upstream_chain_matching(
            from_label_start,
            0,
            1,
            64,
            512,
            |vm, edge| vm.edge_segment_matches(edge, GameVm::stmt_is_music_state),
        );
        let Some(chain) = music_chain else {
            return (None, None);
        };
        let mut desired_music: Option<(String, bool)> = None;
        let mut desired_queue_music: Option<(String, bool)> = None;
        for edge in chain.iter().rev() {
            for pc in self.resolve_replay_path(edge.pred_label_start, edge.pred_end_pc) {
                if let Some(FlatOp::Node { stmt, .. }) = self.ops.get(pc) {
                    self.apply_replay_music_stmt(
                        stmt,
                        &mut desired_music,
                        &mut desired_queue_music,
                    );
                }
            }
            for stmt in &edge.inline_prefix {
                self.apply_replay_music_stmt(stmt, &mut desired_music, &mut desired_queue_music);
            }
        }
        (desired_music, desired_queue_music)
    }

    /// 独立于视觉 `scene` 边界，沿显式前向控制流（`kind_priority == 0, flow_rank <= 1`）
    /// 回溯进入 `from_label_start` 时仍在持续播放的循环音效列表。
    fn resolve_upstream_looping_sounds(&self, from_label_start: usize) -> Vec<String> {
        if self.label_flow_graph.static_ops_len == 0 {
            return Vec::new();
        }
        let (sound_chain, _) = self.resolve_upstream_chain_matching(
            from_label_start,
            0,
            1,
            64,
            512,
            |vm, edge| vm.edge_segment_matches(edge, GameVm::stmt_is_looping_sound_state),
        );
        let Some(chain) = sound_chain else {
            return Vec::new();
        };
        let mut desired_looping_sounds: Vec<String> = Vec::new();
        for edge in chain.iter().rev() {
            for pc in self.resolve_replay_path(edge.pred_label_start, edge.pred_end_pc) {
                if let Some(FlatOp::Node { stmt, .. }) = self.ops.get(pc) {
                    self.apply_replay_looping_sound_stmt(stmt, &mut desired_looping_sounds);
                }
            }
            for stmt in &edge.inline_prefix {
                self.apply_replay_looping_sound_stmt(stmt, &mut desired_looping_sounds);
            }
        }
        desired_looping_sounds
    }

    /// 检查从 `target_pc` 到同 `label` 下一个等待/跳转/分支点之间的直线指令中，
    /// 是否立即包含显式设置或停止 BGM 的语句（`play music` / `stop music`）。
    fn has_upcoming_local_music_state(&self, target_pc: usize, label_start: usize) -> bool {
        let mut pc = target_pc;
        while pc < self.ops.len() {
            if pc > label_start && self.label_start_pc_for(pc) != label_start {
                break;
            }
            match self.ops.get(pc) {
                Some(FlatOp::Node { stmt, .. }) => {
                    if self.stmt_is_music_state(stmt) {
                        return true;
                    }
                    if matches!(
                        stmt,
                        Stmt::Say { .. }
                            | Stmt::SksSay(_)
                            | Stmt::Menu { .. }
                            | Stmt::Jump { .. }
                            | Stmt::Call { .. }
                            | Stmt::Return { .. }
                            | Stmt::Pause { .. }
                            | Stmt::SksCanvas { .. }
                            | Stmt::SksAnime { .. }
                            | Stmt::SksApiCall { .. }
                    ) {
                        break;
                    }
                }
                Some(FlatOp::JumpIfFalse { .. }) | Some(FlatOp::JumpUncond { .. }) | None => {
                    break;
                }
            }
            pc += 1;
        }
        false
    }

    /// 构建到达 `target_pc` 之前的完整按时间顺序排列的重放步骤序列：
    /// 若当前 `label` 内在所需锚点之前缺少主图层 `scene`，自动沿跨脚本/跨 `label` 前驱边回溯拼接上游路径。
    /// 同时返回重放序列起点所属的 `earliest_label_start`，供持续性音频状态继续向前追溯。
    fn resolve_full_replay_path(
        &self,
        target_pc: usize,
        rebuild_rollback_history: bool,
    ) -> (Vec<ReplayStep>, usize) {
        let label_start = self.label_start_pc_for(target_pc);
        let local_steps: Vec<ReplayStep> = self
            .resolve_replay_path(label_start, target_pc)
            .into_iter()
            .map(ReplayStep::Op)
            .collect();

        let local_say_steps: Vec<usize> = local_steps
            .iter()
            .enumerate()
            .filter_map(|(step_idx, step)| match step {
                ReplayStep::Op(pc)
                    if matches!(
                        self.ops.get(*pc),
                        Some(FlatOp::Node {
                            stmt: Stmt::Say { .. } | Stmt::SksSay(_),
                            ..
                        })
                    ) =>
                {
                    Some(step_idx)
                }
                _ => None,
            })
            .collect();

        let has_local_scene_for_anchor = if rebuild_rollback_history && !local_say_steps.is_empty()
        {
            let keep = local_say_steps.len().saturating_sub(16);
            let needed_anchor = local_say_steps[keep];
            local_steps[..=needed_anchor]
                .iter()
                .any(|s| self.replay_step_is_master_scene(s))
        } else {
            local_steps
                .iter()
                .any(|s| self.replay_step_is_master_scene(s))
        };

        // 若跳转落点在 label 开头或 scene 语句之前（如 jump_to_label / 点击首行），
        // 且从 target_pc 到该 label 首个对白/选项/跳转之前本身就自带主图层 `scene`，
        // 则该 label 为自包含场景，不应因 target_pc 之前的 local_steps 为空而误跨文件回溯无关前驱。
        let has_upcoming_local_scene = if !has_local_scene_for_anchor && local_say_steps.is_empty()
        {
            let mut found = false;
            let mut pc = target_pc;
            while pc < self.ops.len() {
                if pc > label_start && self.label_start_pc_for(pc) != label_start {
                    break;
                }
                match self.ops.get(pc) {
                    Some(FlatOp::Node { stmt, .. }) => {
                        if self.replay_step_is_master_scene(&ReplayStep::Op(pc)) {
                            found = true;
                            break;
                        }
                        if matches!(
                            stmt,
                            Stmt::Say { .. }
                                | Stmt::SksSay(_)
                                | Stmt::Menu { .. }
                                | Stmt::Jump { .. }
                                | Stmt::Call { .. }
                                | Stmt::Return { .. }
                        ) {
                            break;
                        }
                    }
                    Some(FlatOp::JumpIfFalse { .. }) | Some(FlatOp::JumpUncond { .. }) | None => {
                        break;
                    }
                }
                pc += 1;
            }
            found
        } else {
            false
        };

        if has_local_scene_for_anchor
            || has_upcoming_local_scene
            || self.label_flow_graph.static_ops_len == 0
        {
            return (local_steps, label_start);
        }

        let (scene_fwd, fallback_fwd) = self.resolve_upstream_chain_for_scene(label_start, 0, 1);
        let chosen_chain = if let Some(chain) = scene_fwd {
            Some(chain)
        } else {
            let (scene_any_p0, fallback_p0) =
                self.resolve_upstream_chain_for_scene(label_start, 0, 3);
            if let Some(chain) = scene_any_p0 {
                Some(chain)
            } else {
                let (scene_p1, fallback_p1) =
                    self.resolve_upstream_chain_for_scene(label_start, 1, 3);
                scene_p1
                    .or(fallback_fwd)
                    .or(fallback_p0)
                    .or(fallback_p1)
            }
        };

        let Some(chain) = chosen_chain else {
            return (local_steps, label_start);
        };

        let earliest_label_start = chain
            .last()
            .map(|edge| edge.pred_label_start)
            .unwrap_or(label_start);
        let mut full_path = Vec::new();
        for edge in chain.iter().rev() {
            for pc in self.resolve_replay_path(edge.pred_label_start, edge.pred_end_pc) {
                full_path.push(ReplayStep::Op(pc));
            }
            for stmt in &edge.inline_prefix {
                full_path.push(ReplayStep::Inline(stmt.clone()));
            }
        }
        full_path.extend(local_steps);
        (full_path, earliest_label_start)
    }

    /// 沿当前 `label`（并在缺少前置 `scene` 时自动跨脚本/跨 `label` 回溯上游前驱）完整静默重放剧情状态至 `target_pc` 之前：
    /// 包含舞台（`scene`/`show`/`hide`/`show layer`）、NVL 模式及前序条目与预扫描行表、
    /// `squint` / 服饰特写 / 后期影片、变量赋值、当前 BGM（曲目一致时不中断重播）、
    /// 紧邻前置 `voice`，并在 `rebuild_rollback_history` 为真时重建最近 16 句连贯回滚栈。
    fn rebuild_story_state_up_to(
        &mut self,
        target_pc: usize,
        clear_if_no_scene: bool,
        rebuild_rollback_history: bool,
    ) {
        self.ui.dialogue.nvl_mode = None;
        self.ui.dialogue.nvl_entries.clear();
        self.ui.dialogue.nvl_expected_lines.clear();
        self.ui.dialogue.nvl_expected_line_count = 0;
        self.ui.dialogue.web_text = None;
        self.ui.dialogue.web_text_preset = None;
        self.ui.dialogue.web_text_elapsed = 0.0;
        self.ui.dialogue.hidden = false;
        self.ui.dialogue.scene_zoom_indicator_visible = false;
        self.ui.dialogue.scene_zoom_indicator_timer = 0.0;
        self.scene.snap_camera_reset();
        self.ui.choices.clear();
        self.pending_voice = None;
        self.voice_sustain = false;
        self.dialogue_shake_armed = false;
        self.scene.squint_overlay = None;
        self.scene.outfit_panel = None;
        self.scene.cinematic_video = None;

        let (path, earliest_label_start) =
            self.resolve_full_replay_path(target_pc, rebuild_rollback_history);

        // 统计路径内最近 16 条 Say/SksSay 在 `path` 中的步骤序号（注意跨脚本时 PC 不单调，必须按步骤序号比较）
        let say_steps: Vec<usize> = path
            .iter()
            .enumerate()
            .filter_map(|(step_idx, step)| match step {
                ReplayStep::Op(pc)
                    if matches!(
                        self.ops.get(*pc),
                        Some(FlatOp::Node {
                            stmt: Stmt::Say { .. } | Stmt::SksSay(_),
                            ..
                        })
                    ) =>
                {
                    Some(step_idx)
                }
                _ => None,
            })
            .collect();
        let rb_first_say_step = if rebuild_rollback_history && !say_steps.is_empty() {
            let keep = say_steps.len().saturating_sub(16);
            say_steps[keep]
        } else {
            path.len()
        };

        let mut last_scene_step: Option<usize> = None;
        let mut stage_anchor_step: Option<usize> = None;
        for (step_idx, step) in path.iter().enumerate() {
            if self.replay_step_is_master_scene(step) {
                last_scene_step = Some(step_idx);
                if step_idx <= rb_first_say_step {
                    stage_anchor_step = Some(step_idx);
                }
            }
        }
        if clear_if_no_scene {
            self.reset_scene_with_aliases(SceneState::default());
            self.scene.mouse_parallax_enabled = self.ui.settings.mouse_parallax;
        }
        let stage_replay_from_step = if let Some(anchor) = stage_anchor_step.or(last_scene_step) {
            anchor
        } else {
            path.len().saturating_sub(64)
        };

        let audio_prefix_limit = rb_first_say_step.min(path.len());
        let has_music_state_before_anchor = path[..audio_prefix_limit]
            .iter()
            .any(|s| self.replay_step_matches(s, GameVm::stmt_is_music_state));
        let has_sound_stop_before_anchor = path[..audio_prefix_limit]
            .iter()
            .any(|s| self.replay_step_matches(s, GameVm::stmt_is_sound_stop));
        let target_label_start = self.label_start_pc_for(target_pc);
        let has_upcoming_music_state =
            self.has_upcoming_local_music_state(target_pc, target_label_start);

        let (mut desired_music, mut desired_queue_music) = if !has_music_state_before_anchor
            && !(say_steps.is_empty() && has_upcoming_music_state)
        {
            self.resolve_upstream_music_state(earliest_label_start)
        } else {
            (None, None)
        };
        let mut desired_looping_sounds: Vec<String> = if !has_sound_stop_before_anchor {
            self.resolve_upstream_looping_sounds(earliest_label_start)
        } else {
            Vec::new()
        };
        let mut saw_sound_stop = false;
        let mut rebuilt_rollbacks: Vec<RollbackSnapshot> = Vec::new();

        for (step_idx, step) in path.into_iter().enumerate() {
            let (step_pc, stmt) = match step {
                ReplayStep::Op(pc) => {
                    let Some(FlatOp::Node { stmt, .. }) = self.ops.get(pc).cloned() else {
                        continue;
                    };
                    (Some(pc), stmt)
                }
                ReplayStep::Inline(stmt) => (None, stmt),
            };
            match stmt {
                Stmt::Scene {
                    imspec, layer, atl, ..
                } => {
                    self.scene.squint_overlay = None;
                    if step_idx >= stage_replay_from_step {
                        let mut ctx = self.eval_ctx();
                        self.scene.apply_scene(
                            imspec.as_ref(),
                            layer.as_deref(),
                            &atl,
                            &self.catalog,
                            &mut ctx,
                        );
                        self.scene.clear_pending_transition_snapshot();
                    }
                }
                Stmt::Show { imspec, atl, .. } => {
                    if step_idx >= stage_replay_from_step {
                        let mut ctx = self.eval_ctx();
                        self.scene
                            .apply_show(&imspec, &atl, &self.catalog, &mut ctx);
                        self.scene.clear_pending_transition_snapshot();
                    }
                }
                Stmt::ShowLayer { layer, at, atl } => {
                    if step_idx >= stage_replay_from_step {
                        let mut ctx = self.eval_ctx();
                        self.scene
                            .apply_show_layer(&layer, &at, &atl, &self.catalog, &mut ctx);
                    }
                }
                Stmt::Hide { name, layer, .. } => {
                    if step_idx >= stage_replay_from_step {
                        self.scene.apply_hide(&name, layer.as_deref());
                        self.scene.clear_pending_transition_snapshot();
                    }
                }
                Stmt::With { expr } => {
                    if self.is_squint_expr(&expr) {
                        self.scene.squint_overlay = Some(SquintOverlayState::enter());
                    }
                }
                Stmt::Play {
                    channel,
                    file,
                    looping,
                    ..
                } => {
                    let ch = parse_channel(&channel);
                    if ch == AudioChannel::Music {
                        let mut ctx = self.eval_ctx();
                        if let Ok(Value::Str(raw_spec)) = eval_expr(&file, &mut ctx) {
                            let spec = self.resolve_audio_spec(&channel, &raw_spec);
                            let clean = strip_audio_from_prefix(&spec).to_string();
                            if !clean.is_empty() {
                                desired_music = Some((clean, looping.unwrap_or(true)));
                                desired_queue_music = None;
                            }
                        }
                    } else if ch == AudioChannel::Sound && looping.unwrap_or(false) {
                        let mut ctx = self.eval_ctx();
                        if let Ok(Value::Str(raw_spec)) = eval_expr(&file, &mut ctx) {
                            let spec = self.resolve_audio_spec(&channel, &raw_spec);
                            let clean = strip_audio_from_prefix(&spec).to_string();
                            if !clean.is_empty() && !desired_looping_sounds.contains(&clean) {
                                desired_looping_sounds.push(clean);
                            }
                        }
                    }
                }
                Stmt::Queue {
                    channel,
                    file,
                    looping,
                } => {
                    if channel == "music" {
                        let mut ctx = self.eval_ctx();
                        if let Ok(Value::Str(raw_spec)) = eval_expr(&file, &mut ctx) {
                            let spec = self.resolve_audio_spec(&channel, &raw_spec);
                            let clean = strip_audio_from_prefix(&spec).to_string();
                            if !clean.is_empty() {
                                desired_queue_music = Some((clean, looping.unwrap_or(true)));
                            }
                        }
                    }
                }
                Stmt::Stop { channel, .. } => {
                    let ch = parse_channel(&channel);
                    if ch == AudioChannel::Music {
                        desired_music = None;
                        desired_queue_music = None;
                    } else if ch == AudioChannel::Sound {
                        desired_looping_sounds.clear();
                        saw_sound_stop = true;
                    }
                }
                Stmt::Voice { file } => {
                    let mut ctx = self.eval_ctx();
                    if let Ok(Value::Str(raw_path)) = eval_expr(&file, &mut ctx) {
                        self.pending_voice = Some(self.resolve_audio_spec("voice", &raw_path));
                    }
                }
                Stmt::VoiceSustain => {
                    self.voice_sustain = true;
                }
                Stmt::Window { mode } => {
                    self.ui.dialogue.hidden = mode == "hide";
                }
                Stmt::NvlMode { mode, end } => {
                    if end || mode == "adv" || mode == "clear" {
                        self.ui.dialogue.nvl_mode = None;
                        self.ui.dialogue.nvl_entries.clear();
                        self.ui.dialogue.nvl_expected_lines.clear();
                        self.ui.dialogue.nvl_expected_line_count = 0;
                    } else {
                        self.ui.dialogue.nvl_mode = Some(mode.clone());
                        self.ui.dialogue.nvl_entries.clear();
                        let expected = step_pc
                            .map(|pc| self.scan_nvl_block_expected_lines(pc + 1, &mode))
                            .unwrap_or_default();
                        self.ui.dialogue.nvl_expected_line_count = expected.len();
                        self.ui.dialogue.nvl_expected_lines = expected;
                    }
                }
                Stmt::WebText { action } => match action {
                    WebTextAction::Show {
                        text,
                        preset,
                        duration,
                    } => {
                        let default_dur = match preset.as_str() {
                            "near" => 1.9,
                            "shout" => 1.85,
                            _ => 2.0,
                        };
                        self.ui.dialogue.web_text = Some(strip_renpy_text_tags(&text));
                        self.ui.dialogue.web_text_preset = Some(preset);
                        self.ui.dialogue.web_text_duration =
                            duration.map(|d| d as f32).unwrap_or(default_dur).max(0.3);
                        self.ui.dialogue.web_text_elapsed = 0.0;
                    }
                    WebTextAction::Hide => {
                        self.ui.dialogue.web_text = None;
                        self.ui.dialogue.web_text_preset = None;
                        self.ui.dialogue.web_text_elapsed = 0.0;
                    }
                },
                Stmt::Dollar { parsed, .. } => {
                    let mut ctx = self.eval_ctx();
                    match &parsed {
                        DollarStmt::Assign { target, value } => {
                            if !target.starts_with("persistent.") {
                                let val = if is_renpy_music_get_pos(value) {
                                    Value::Float(0.0)
                                } else {
                                    eval_expr(value, &mut ctx).unwrap_or(Value::None)
                                };
                                if target == "save_name" {
                                    if let Value::Str(ref s) = val {
                                        self.ui.chapter_title = s.clone();
                                    }
                                }
                                self.vars.insert(target.clone(), val);
                            }
                        }
                        DollarStmt::AugAssign { target, op, value } => {
                            if !target.starts_with("persistent.") {
                                let combined = Expr::Binary {
                                    op: *op,
                                    left: Box::new(Expr::Ident(target.clone())),
                                    right: Box::new(value.clone()),
                                };
                                if let Ok(val) = eval_expr(&combined, &mut ctx) {
                                    self.vars.insert(target.clone(), val);
                                }
                            }
                        }
                        DollarStmt::Expr(Expr::Call {
                            callee,
                            args,
                            kwargs,
                        }) => {
                            let name = expr_dotted_name(callee);
                            let (canonical, variant) = {
                                let (c, v) = self.resolve_command_alias(&name);
                                (c.to_string(), v.map(str::to_string))
                            };
                            let eval_arg = |i: usize, c: &mut MapEvalContext| -> Option<Value> {
                                args.get(i).and_then(|e| eval_expr(e, c).ok())
                            };
                            let eval_kw = |k: &str, c: &mut MapEvalContext| -> Option<Value> {
                                kwargs
                                    .iter()
                                    .find(|(key, _)| key == k)
                                    .and_then(|(_, e)| eval_expr(e, c).ok())
                            };
                            match canonical.as_str() {
                                "renpy.music.play" => {
                                    if let Some(Value::Str(spec)) = eval_arg(0, &mut ctx) {
                                        let clean = strip_audio_from_prefix(&spec).to_string();
                                        let lp = eval_kw("loop", &mut ctx)
                                            .map(|v| v.is_truthy())
                                            .unwrap_or(true);
                                        if !clean.is_empty() {
                                            desired_music = Some((clean, lp));
                                            desired_queue_music = None;
                                        }
                                    }
                                }
                                "renpy.music.stop" => {
                                    desired_music = None;
                                    desired_queue_music = None;
                                }
                                "renpy.sound.play" => {
                                    let lp = eval_kw("loop", &mut ctx)
                                        .map(|v| v.is_truthy())
                                        .unwrap_or(false);
                                    if lp {
                                        if let Some(Value::Str(raw_spec)) = eval_arg(0, &mut ctx) {
                                            let spec = self.resolve_audio_spec("sound", &raw_spec);
                                            let clean = strip_audio_from_prefix(&spec).to_string();
                                            if !clean.is_empty()
                                                && !desired_looping_sounds.contains(&clean)
                                            {
                                                desired_looping_sounds.push(clean);
                                            }
                                        }
                                    }
                                }
                                "renpy.sound.stop" => {
                                    desired_looping_sounds.clear();
                                    saw_sound_stop = true;
                                }
                                "cinematic_video_show" => {
                                    if let Some(Value::Str(clip_id)) = eval_arg(0, &mut ctx) {
                                        if let Some((rel_path, def_preset, def_opacity)) =
                                            self.lookup_cinematic_clip(&clip_id)
                                        {
                                            let preset = eval_kw("preset", &mut ctx)
                                                .or_else(|| eval_arg(1, &mut ctx))
                                                .and_then(|v| match v {
                                                    Value::Str(s) if !s.is_empty() => Some(s),
                                                    _ => None,
                                                })
                                                .unwrap_or(def_preset);
                                            let preset_params =
                                                CinematicPresetParams::from_name(&preset);
                                            let opacity = eval_kw("opacity", &mut ctx)
                                                .or_else(|| eval_arg(2, &mut ctx))
                                                .and_then(|v| v.as_f64())
                                                .map(|f| f as f32)
                                                .unwrap_or(if def_opacity > 0.0 {
                                                    def_opacity
                                                } else {
                                                    preset_params.default_opacity
                                                });
                                            let looping = eval_kw("loop", &mut ctx)
                                                .map(|v| v.is_truthy())
                                                .unwrap_or(true);
                                            let playback_rate = eval_kw("playback_rate", &mut ctx)
                                                .and_then(|v| v.as_f64())
                                                .map(|f| f as f32)
                                                .unwrap_or(1.0)
                                                .clamp(0.1, 4.0);
                                            let start_secs = eval_kw("start", &mut ctx)
                                                .and_then(|v| v.as_f64())
                                                .map(|f| f as f32)
                                                .unwrap_or(0.0)
                                                .max(0.0);
                                            self.cinematic_nonce =
                                                self.cinematic_nonce.wrapping_add(1);
                                            let nonce = self.cinematic_nonce;
                                            self.scene.cinematic_video = Some(CinematicVideoState {
                                                clip_id,
                                                path: rel_path,
                                                preset,
                                                opacity: opacity.clamp(0.0, 1.0),
                                                fade: 0.0,
                                                looping,
                                                playback_rate,
                                                start_secs,
                                                visible: true,
                                                current_alpha: 1.0,
                                                elapsed: 0.0,
                                                nonce,
                                            });
                                        }
                                    }
                                }
                                "cinematic_video_hide" | "cinematic_video_clear" => {
                                    self.scene.cinematic_video = None;
                                }
                                "character_panel_show" => {
                                    let arg0_str = eval_arg(0, &mut ctx).and_then(|v| match v {
                                        Value::Str(s) => Some(s),
                                        _ => None,
                                    });
                                    let (outfit, arg_offset) = if let Some(v) = variant {
                                        (v, 0usize)
                                    } else if let Some(kw_panel) = eval_kw("panel", &mut ctx)
                                        .or_else(|| eval_kw("outfit", &mut ctx))
                                        .and_then(|v| match v {
                                            Value::Str(s) if !s.is_empty() => Some(s),
                                            _ => None,
                                        })
                                    {
                                        (kw_panel, 0usize)
                                    } else if let Some(ref a0) = arg0_str
                                        && self.project_config.outfit_panels.contains_key(a0)
                                    {
                                        (a0.clone(), 1usize)
                                    } else {
                                        let fallback = self
                                            .project_config
                                            .outfit_panels
                                            .keys()
                                            .next()
                                            .cloned()
                                            .unwrap_or_else(|| "default".into());
                                        (fallback, 0usize)
                                    };
                                    let point = eval_kw("point", &mut ctx)
                                        .or_else(|| eval_arg(arg_offset, &mut ctx))
                                        .and_then(|v| match v {
                                            Value::Str(s) => Some(s),
                                            _ => None,
                                        })
                                        .unwrap_or_else(|| "shoulders".into());
                                    if let Some(existing) = self
                                        .scene
                                        .outfit_panel
                                        .as_mut()
                                        .filter(|p| p.outfit == outfit)
                                    {
                                        existing.move_to(&point, 0.0, true);
                                    } else if let Some(cfg) =
                                        self.project_config.outfit_panels.get(&outfit)
                                    {
                                        self.scene.outfit_panel =
                                            Some(OutfitPanelState::from_config(
                                                &outfit, cfg, &point, 0.0, true,
                                            ));
                                    }
                                }
                                "character_panel_hide" => {
                                    self.scene.outfit_panel = None;
                                }
                                "clear_in_game_effects" => {
                                    self.scene.clear_in_game_effects();
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
                Stmt::Say {
                    who,
                    what,
                    with_expr,
                } => {
                    self.pending_voice = None;
                    self.voice_sustain = false;
                    self.scene.on_dialogue_shown();
                    if self
                        .scene
                        .squint_overlay
                        .as_ref()
                        .is_some_and(|sq| matches!(sq.phase, saki_scene::SquintPhase::Exiting))
                    {
                        self.scene.squint_overlay = None;
                    }
                    if with_expr.as_ref().is_some_and(|we| self.is_squint_expr(we)) {
                        let mut sq = SquintOverlayState::enter();
                        sq.on_dialogue_shown();
                        self.scene.squint_overlay = Some(sq);
                    }

                    let (speaker_name, speaker_color) = match &who {
                        Some(w) => {
                            if let Some(c) = self.characters.get(w) {
                                (c.display_name.clone(), c.color.clone())
                            } else {
                                (w.clone(), "#f2d896".into())
                            }
                        }
                        None => (String::new(), "#f2d896".into()),
                    };
                    let clean_text = strip_renpy_text_tags(&what);
                    let mut display_full = clean_text.clone();

                    if let Some(mode) = self.ui.dialogue.nvl_mode.clone() {
                        let is_float = matches!(mode.as_str(), "nvl3" | "nvl4" | "nvl5");
                        if is_float {
                            self.ui.dialogue.nvl_entries.clear();
                            self.ui.dialogue.nvl_float_seed =
                                self.ui.dialogue.nvl_float_seed.wrapping_add(1);
                        } else {
                            for prev in self.ui.dialogue.nvl_entries.iter_mut() {
                                prev.is_current = false;
                                prev.visible_chars = prev.text.chars().count();
                            }
                        }
                        let (entry_who, entry_text) =
                            self.format_nvl_entry_text(&mode, who.as_deref(), &what);
                        display_full = entry_text.clone();
                        let len = entry_text.chars().count();
                        self.ui.dialogue.nvl_entries.push(NvlEntry {
                            who: entry_who,
                            speaker_id: who.clone().unwrap_or_default(),
                            who_color: speaker_color.clone(),
                            rich_text: entry_text.clone(),
                            text: entry_text,
                            visible_chars: len,
                            is_current: false,
                        });
                    }

                    if rebuild_rollback_history
                        && step_idx >= rb_first_say_step
                        && let Some(pc) = step_pc
                    {
                        let mut rb_dialogue = self.ui.dialogue.clone();
                        let total_chars = display_full.chars().count();
                        rb_dialogue.visible = true;
                        rb_dialogue.hidden = false;
                        rb_dialogue.speaker = speaker_name;
                        rb_dialogue.speaker_id = who.clone().unwrap_or_default();
                        let rb_bool_vars = Self::collect_bool_vars(&self.vars);
                        let rb_label = self.label_for_pc(pc);
                        rb_dialogue.use_default_arrow = compute_use_default_arrow_with_context(
                            &rb_dialogue.speaker_id,
                            &rb_dialogue.speaker,
                            &self.ui.speaker_styles,
                            &rb_bool_vars,
                            rb_label.as_deref(),
                        );
                        rb_dialogue.speaker_color = speaker_color;
                        rb_dialogue.full_text = display_full.clone();
                        rb_dialogue.rich_text = display_full.clone();
                        rb_dialogue.text = display_full;
                        rb_dialogue.visible_chars = total_chars;
                        rb_dialogue.typewriter_done = true;
                        if let Some(last) = rb_dialogue.nvl_entries.last_mut() {
                            last.is_current = true;
                            last.visible_chars = last.text.chars().count();
                        }
                        rebuilt_rollbacks.push(RollbackSnapshot {
                            pc: pc + 1,
                            call_stack: self.call_stack.clone(),
                            vars: self.vars.clone(),
                            scene: self.settled_scene_for_snapshot(),
                            dialogue: rb_dialogue,
                            current_music: desired_music.as_ref().map(|(s, _)| s.clone()),
                            active_looping_sounds: desired_looping_sounds.clone(),
                            history_len: self.ui.history.len(),
                        });
                    }
                }
                Stmt::SksScene {
                    background,
                    layers,
                    animation,
                    repeat_count,
                    fx,
                    ..
                } => {
                    self.scene.squint_overlay = None;
                    if step_idx >= stage_replay_from_step {
                        let mut ctx = self.eval_ctx();
                        self.scene.apply_sks_scene(
                            &background,
                            &layers,
                            animation.as_deref(),
                            repeat_count,
                            &self.catalog,
                            &mut ctx,
                        );
                        if let Some(fx_str) = fx.as_deref() {
                            self.scene.apply_sks_fx(fx_str);
                        }
                        self.scene.clear_pending_transition_snapshot();
                    }
                }
                Stmt::SksShow {
                    character,
                    pose,
                    expression,
                    position,
                    animation,
                    repeat_count,
                } => {
                    if step_idx >= stage_replay_from_step {
                        let mut ctx = self.eval_ctx();
                        self.scene.apply_sks_show(
                            &character,
                            pose.as_deref(),
                            expression.as_deref(),
                            position.as_deref(),
                            animation.as_deref(),
                            repeat_count,
                            &self.catalog,
                            &mut ctx,
                        );
                        self.scene.clear_pending_transition_snapshot();
                    }
                }
                Stmt::SksCg {
                    character,
                    pose,
                    expression,
                    position,
                    animation,
                    repeat_count,
                    ..
                } => {
                    if step_idx >= stage_replay_from_step {
                        let mut ctx = self.eval_ctx();
                        self.scene.apply_sks_cg(
                            &character,
                            pose.as_deref(),
                            expression.as_deref(),
                            position.as_deref(),
                            animation.as_deref(),
                            repeat_count,
                            &self.catalog,
                            &mut ctx,
                        );
                        self.scene.clear_pending_transition_snapshot();
                    }
                }
                Stmt::SksHide {
                    character,
                    immediate: _,
                } => {
                    if step_idx >= stage_replay_from_step {
                        self.scene
                            .apply_sks_hide(&character, true, &self.catalog);
                        self.sync_script_canvas_view();
                        self.scene.clear_pending_transition_snapshot();
                    }
                }
                Stmt::SksFx { filter } => {
                    if step_idx >= stage_replay_from_step {
                        self.scene.apply_sks_fx(&filter);
                    }
                }
                Stmt::SksApiCall { name, params } => {
                    let canonical = extended::resolve_script_api_name(
                        &self.project_config.script_extensions,
                        &name,
                    );
                    if extended::is_replayable_state_api(&canonical) {
                        let _ = self.try_exec_extended_api_call(&name, &params);
                    } else if step_idx >= stage_replay_from_step
                        && extended::is_replayable_stage_api(&canonical)
                    {
                        let _ = self.try_exec_extended_api_call(&name, &params);
                    }
                }
                Stmt::SksAnime {
                    name,
                    looping,
                    keep,
                    timer,
                    ..
                } => {
                    if step_idx >= stage_replay_from_step {
                        self.scene
                            .apply_sks_anime(&name, looping, keep, timer, &self.catalog);
                    }
                }
                Stmt::SksStopAnime => {
                    if step_idx >= stage_replay_from_step {
                        self.scene.stop_sks_anime();
                    }
                }
                Stmt::SksCanvas { id } => {
                    if step_idx >= stage_replay_from_step {
                        match id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                            Some(cid) => {
                                let is_oneshot_blocking = self
                                    .lookup_canvas_preset(cid)
                                    .is_some_and(|p| p.blocking && !p.looping);
                                if is_oneshot_blocking {
                                    self.scene.clear_script_canvas();
                                } else {
                                    self.scene.apply_sks_canvas(Some(cid));
                                }
                            }
                            None => self.scene.clear_script_canvas(),
                        }
                        self.waiting_canvas = false;
                        self.sync_script_canvas_view();
                    }
                }
                Stmt::SksSay(s) => {
                    if let Some((ref var_name, expected)) = s.condition {
                        let actual = self
                            .vars
                            .get(var_name)
                            .or_else(|| self.persistent.data.get(var_name))
                            .map(Value::is_truthy)
                            .unwrap_or(false);
                        if actual != expected {
                            continue;
                        }
                    }
                    self.pending_voice = None;
                    self.voice_sustain = false;
                    if step_idx >= stage_replay_from_step {
                        let mut ctx = self.eval_ctx();
                        if let Some(ref ch) = s.character {
                            let has_update = s.pose.is_some()
                                || s.expression.is_some()
                                || s.position.is_some()
                                || s.animation.is_some()
                                || s.timed_expression.is_some();
                            if has_update {
                                let final_expr = s
                                    .timed_expression
                                    .as_ref()
                                    .map(|(_, _, end)| end.as_str())
                                    .or(s.expression.as_deref());
                                self.scene.apply_sks_show(
                                    ch,
                                    s.pose.as_deref(),
                                    final_expr,
                                    s.position.as_deref(),
                                    s.animation.as_deref(),
                                    s.repeat_count,
                                    &self.catalog,
                                    &mut ctx,
                                );
                            }
                        }
                        if let Some(ref tc) = s.tail_character {
                            self.scene.apply_sks_show(
                                tc,
                                s.tail_pose.as_deref(),
                                s.tail_expression.as_deref(),
                                None,
                                s.tail_animation.as_deref(),
                                s.tail_repeat_count,
                                &self.catalog,
                                &mut ctx,
                            );
                        }
                        self.scene.clear_pending_transition_snapshot();
                    }
                    let (speaker_name, speaker_color) = self.resolve_speaker(s.character.as_deref());
                    let localized = self.localize_text(&s.dialogue);
                    let (clean_text, rich_text, _, _) = Self::prepare_sks_rich_dialogue(&localized);
                    if let Some(mode) = self.ui.dialogue.nvl_mode.clone() {
                        let is_single = matches!(mode.as_str(), "nvl3" | "nvl4" | "nvl5");
                        if is_single {
                            self.ui.dialogue.nvl_entries.clear();
                        } else {
                            for prev in self.ui.dialogue.nvl_entries.iter_mut() {
                                prev.is_current = false;
                                prev.visible_chars = prev.text.chars().count();
                            }
                        }
                        let len = clean_text.chars().count();
                        self.ui.dialogue.nvl_entries.push(NvlEntry {
                            who: speaker_name.clone(),
                            speaker_id: s.character.clone().unwrap_or_default(),
                            who_color: speaker_color.clone(),
                            text: clean_text.clone(),
                            rich_text: rich_text.clone(),
                            visible_chars: len,
                            is_current: false,
                        });
                    }
                    if rebuild_rollback_history
                        && step_idx >= rb_first_say_step
                        && let Some(pc) = step_pc
                    {
                        let mut rb_dialogue = self.ui.dialogue.clone();
                        let total_chars = clean_text.chars().count();
                        rb_dialogue.visible = true;
                        rb_dialogue.hidden = false;
                        rb_dialogue.speaker = speaker_name;
                        rb_dialogue.speaker_id = s.character.clone().unwrap_or_default();
                        let rb_bool_vars = Self::collect_bool_vars(&self.vars);
                        let rb_label = self.label_for_pc(pc);
                        rb_dialogue.use_default_arrow = compute_use_default_arrow_with_context(
                            &rb_dialogue.speaker_id,
                            &rb_dialogue.speaker,
                            &self.ui.speaker_styles,
                            &rb_bool_vars,
                            rb_label.as_deref(),
                        );
                        rb_dialogue.speaker_color = speaker_color;
                        rb_dialogue.full_text = clean_text.clone();
                        rb_dialogue.rich_text = rich_text;
                        rb_dialogue.text = clean_text;
                        rb_dialogue.visible_chars = total_chars;
                        rb_dialogue.typewriter_done = true;
                        if let Some(last) = rb_dialogue.nvl_entries.last_mut() {
                            last.is_current = true;
                            last.visible_chars = last.text.chars().count();
                        }
                        rebuilt_rollbacks.push(RollbackSnapshot {
                            pc: pc + 1,
                            call_stack: self.call_stack.clone(),
                            vars: self.vars.clone(),
                            scene: self.settled_scene_for_snapshot(),
                            dialogue: rb_dialogue,
                            current_music: desired_music.as_ref().map(|(s, _)| s.clone()),
                            active_looping_sounds: desired_looping_sounds.clone(),
                            history_len: self.ui.history.len(),
                        });
                    }
                }
                _ => {}
            }
        }

        // 若某次 `with squint` 的目标句已经在 `target_pc` 之前播完，则直接清空，不把旧遮罩带到后续句
        if self
            .scene
            .squint_overlay
            .as_ref()
            .is_some_and(|sq| sq.dialogues_remaining == 0)
        {
            self.scene.squint_overlay = None;
        }

        // 平滑同步 BGM：曲目一致时保持连贯播放不重头打断，不一致时平滑切曲；
        // 若目标点到下一等待点之间紧接着就有显式 play/stop music，交由随后的 step_until_wait 直接执行。
        if !has_upcoming_music_state {
            if let Some((track, looping)) = desired_music {
                if self.current_music_spec.as_deref() != Some(track.as_str()) {
                    let _ = self.audio.play_from_store(
                        self.assets.as_ref(),
                        AudioChannel::Music,
                        &track,
                        looping,
                        0.25,
                        0.25,
                        1.0,
                    );
                    self.current_music_spec = Some(track);
                    if let Some((q_track, q_loop)) = desired_queue_music {
                        let _ = self.audio.queue_from_store(
                            self.assets.as_ref(),
                            &q_track,
                            q_loop,
                            1.0,
                        );
                    }
                }
            } else if clear_if_no_scene && self.current_music_spec.is_some() {
                self.audio.stop(AudioChannel::Music, 0.25);
                self.current_music_spec = None;
            }
        }
        self.sync_looping_sounds(
            desired_looping_sounds,
            clear_if_no_scene || saw_sound_stop,
            0.15,
        );

        if rebuild_rollback_history {
            self.rollback_stack = rebuilt_rollbacks;
            self.current_say_snapshot = None;
            self.ui.dialogue.can_rollback = !self.rollback_stack.is_empty();
        }

        self.scene.finish_transition();
        self.sync_dialogue_style_context_with_label(self.label_for_pc(target_pc));
    }

    /// 开发者/剧本编辑器点击 `voice` 左侧播放图标时试听语音（不改变当前剧情位置与状态）。
    pub fn dev_play_voice(&mut self, asset_path: &str) -> Result<()> {
        let trimmed = asset_path.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let resolved = self.resolve_audio_spec("voice", trimmed);
        self.audio.play_from_store(
            self.assets.as_ref(),
            AudioChannel::Voice,
            &resolved,
            false,
            0.0,
            0.0,
            1.0,
        )
    }

    fn ensure_in_game_stage(&mut self) {
        if !self.ui.in_game {
            self.ui.in_game = true;
            self.ui.screen = ActiveScreen::Dialogue;
            self.ui.return_screen = ActiveScreen::Dialogue;
            self.scene.mouse_parallax_enabled = self.ui.settings.mouse_parallax;
        }
    }

    fn finish_current_typewriter_immediately(&mut self) {
        let total = self.ui.dialogue.full_text.chars().count();
        self.ui.dialogue.visible_chars = total;
        self.ui.dialogue.text = self.ui.dialogue.full_text.clone();
        self.ui.dialogue.typewriter_done = true;
        if let Some(last) = self.ui.dialogue.nvl_entries.last_mut() {
            last.visible_chars = last.text.chars().count();
        }
    }

    /// 舞台实时注入：切换背景与时段光照（`none` / `dusk` / `night`）及可选转场（保留在场立绘并清除旧 CG）。
    pub fn dev_set_background(
        &mut self,
        bg_name: &str,
        lighting: Option<&str>,
        transition: Option<&str>,
    ) {
        self.ensure_in_game_stage();
        let trimmed = bg_name.trim();
        if trimmed.is_empty() {
            return;
        }
        self.scene.capture_transition_snapshot_if_needed();
        self.scene.squint_overlay = None;

        let eff_lighting = match lighting {
            Some("dusk") => Some("dusk"),
            Some("night") => Some("night"),
            Some(_) => None,
            None => match saki_scene::infer_background_lighting_preset(
                trimmed,
                self.project_config.auto_lighting.as_ref(),
            ) {
                "dusk" => Some("dusk"),
                "night" => Some("night"),
                _ => None,
            },
        };
        self.scene.current_scene_lighting = eff_lighting.map(str::to_string);

        let mut parts: Vec<String> = trimmed.split_whitespace().map(str::to_string).collect();
        let mut ctx = self.eval_ctx();

        let is_rpy_bg = self.catalog.images.contains_key(trimmed)
            || parts.first().map(String::as_str) == Some("bg");

        let (bg_tag, bg_attrs, bg_layers, has_variant_img) = if is_rpy_bg {
            if eff_lighting.is_none()
                && parts.len() > 2
                && matches!(parts.last().map(String::as_str), Some("dusk" | "night"))
            {
                let stripped = parts[..parts.len() - 1].join(" ");
                if self.catalog.images.contains_key(&stripped) {
                    parts.pop();
                }
            }
            let mut has_var = false;
            if let Some(l) = eff_lighting {
                if parts.last().map(String::as_str) == Some(l) {
                    has_var = true;
                } else {
                    let candidate = format!("{} {l}", parts.join(" "));
                    if self.catalog.images.contains_key(&candidate) {
                        parts.push(l.to_string());
                        has_var = true;
                    }
                }
            }
            let tag = parts[0].clone();
            let attrs = parts[1..].to_vec();
            let (layers, _) = self.catalog.resolve_displayable(&tag, &attrs, &mut ctx);
            (tag, attrs, layers, has_var)
        } else if let Some(rgba) = parse_hex_color(trimmed) {
            (
                "bg".to_string(),
                vec![trimmed.to_string()],
                vec![ResolvedLayer {
                    source: LayerSource::Solid(rgba),
                    blend: BlendMode::Normal,
                    zoom: 1.0,
                    fit_to_viewport: true,
                    crop: None,
                    matrixcolor: MatrixColor::default(),
                }],
                false,
            )
        } else {
            // SKS 背景：统一复用 `split_background_time_variant` 与 `infer_background_lighting_preset` 解析时段变体
            let lower = trimmed.to_ascii_lowercase();
            let (base, raw_period) = saki_scene::split_background_time_variant(&lower);
            let inferred = saki_scene::infer_background_lighting_preset(
                &lower,
                self.project_config.auto_lighting.as_ref(),
            );
            let (resolved_name, has_var) = match eff_lighting {
                Some("dusk") => {
                    if (raw_period == Some("dusk") || inferred == "dusk")
                        && self.catalog.sks_assets.find_background(&lower).is_some()
                    {
                        (lower.clone(), true)
                    } else {
                        let mut hit = None;
                        for suffix in ["-yuu", "-dusk", "_dusk", "-sunset", "-evening", "-yuu2"] {
                            let cand = format!("{base}{suffix}");
                            if self.catalog.sks_assets.find_background(&cand).is_some() {
                                hit = Some(cand);
                                break;
                            }
                        }
                        match hit {
                            Some(cand) => (cand, true),
                            None => (trimmed.to_string(), false),
                        }
                    }
                }
                Some("night") => {
                    if (raw_period == Some("night") || inferred == "night")
                        && self.catalog.sks_assets.find_background(&lower).is_some()
                    {
                        (lower.clone(), true)
                    } else {
                        let mut hit = None;
                        for suffix in ["-yoru", "-night", "_night"] {
                            let cand = format!("{base}{suffix}");
                            if self.catalog.sks_assets.find_background(&cand).is_some() {
                                hit = Some(cand);
                                break;
                            }
                        }
                        match hit {
                            Some(cand) => (cand, true),
                            None => (trimmed.to_string(), false),
                        }
                    }
                }
                _ => {
                    if self.catalog.sks_assets.find_background(base).is_some() {
                        (base.to_string(), false)
                    } else {
                        let mut hit = None;
                        for suffix in ["-asa", "-morning", "-day"] {
                            let cand = format!("{base}{suffix}");
                            if self.catalog.sks_assets.find_background(&cand).is_some() {
                                hit = Some(cand);
                                break;
                            }
                        }
                        match hit {
                            Some(cand) => (cand, false),
                            None => (trimmed.to_string(), false),
                        }
                    }
                }
            };
            let layers = if let Some(path) = self.catalog.sks_assets.find_background(&resolved_name)
            {
                vec![ResolvedLayer {
                    source: LayerSource::Image(path.to_string()),
                    blend: BlendMode::Normal,
                    zoom: 1.0,
                    fit_to_viewport: true,
                    crop: None,
                    matrixcolor: MatrixColor::default(),
                }]
            } else {
                let (ls, _) = self.catalog.resolve_displayable(&resolved_name, &[], &mut ctx);
                ls
            };
            ("bg".to_string(), vec![resolved_name], layers, has_var)
        };

        let uses_auto_matrix = self.scene.uses_auto_lighting_matrix();
        let preview_mc = lighting_preview_matrixcolor(eff_lighting);
        let objs = self.scene.layers.entry("master".into()).or_default();
        // 仅替换背景对象并清除旧 CG，完整保留当前在场立绘
        objs.retain(|o| !o.is_scene_bg && !o.is_cg);
        let bg_zorder = objs.iter().map(|o| o.zorder).min().unwrap_or(1).min(1) - 1;

        let mut bg_tf = TransformState::scene_default();
        if !has_variant_img {
            bg_tf.matrixcolor = preview_mc.clone();
        }
        objs.push(SceneObject {
            tag: bg_tag,
            alias: None,
            attributes: bg_attrs,
            layers: bg_layers,
            transform: bg_tf.clone(),
            base_transform: Some(bg_tf),
            atl: None,
            zorder: bg_zorder,
            is_scene_bg: true,
            parallax_depth: 0.22,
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

        // 同步更新在场角色立绘的时段光照
        for o in objs.iter_mut() {
            if o.is_scene_bg || o.is_cg || o.hiding {
                continue;
            }
            let has_lighting_group = self
                .catalog
                .layered_images
                .get(&o.tag)
                .is_some_and(|d| d.groups.iter().any(|g| g.name == "lighting"));
            if has_lighting_group {
                let target_attr = eff_lighting.unwrap_or("lighting_none").to_string();
                o.attributes.retain(|a| {
                    !matches!(
                        a.trim_start_matches('-'),
                        "dusk" | "night" | "lighting_none"
                    )
                });
                o.attributes.push(target_attr);
                let prev_layers = o.layers.clone();
                let (new_layers, _) =
                    self.catalog
                        .resolve_displayable(&o.tag, &o.attributes, &mut ctx);
                o.previous_layers = Some(prev_layers);
                o.local_dissolve_elapsed = 0.0;
                o.local_dissolve_duration = 0.16;
                o.layers = new_layers;
                o.transform.matrixcolor = MatrixColor::default();
            } else if uses_auto_matrix {
                // 自动光照滤镜交由 `auto_lighting_mc` 统一管理，避免覆盖 `transform.matrixcolor` 或双倍叠色
                o.transform.matrixcolor = MatrixColor::default();
            } else {
                // 未启用 `auto_lighting` 矩阵滤镜且角色无 `lighting` 图层组时，不得强行写入时段预览滤镜
                o.auto_lighting_mc = MatrixColor::default();
            }
        }
        objs.sort_by_key(|o| o.zorder);

        self.scene
            .refresh_auto_lighting_on_layer("master", &self.catalog);

        self.apply_dev_transition(transition);
    }

    /// 舞台实时注入：显示/切换角色立绘（骨架/服装/表情/附加项/站位/转场）。
    pub fn dev_set_character(
        &mut self,
        tag: &str,
        attrs: &[String],
        position: Option<&str>,
        transition: Option<&str>,
    ) {
        self.ensure_in_game_stage();
        let is_sks_char = !self.catalog.layered_images.contains_key(tag)
            && !self.catalog.images.contains_key(tag)
            && (self.catalog.sks_characters.contains_key(tag)
                || self
                    .catalog
                    .sks_assets
                    .list_character_layers()
                    .contains_key(&tag.to_ascii_lowercase())
                || !self
                    .catalog
                    .sks_assets
                    .resolve_character_layers(tag, None, None)
                    .is_empty());

        if is_sks_char {
            let (pose, expr) = split_sks_char_attrs(attrs, true);
            let (slot_tag, resource_id, def_pose_id, _, _) =
                resolve_sks_char_target(tag, &self.catalog.sks_characters);
            let default_pose = def_pose_id.as_deref().or_else(|| {
                self.catalog
                    .sks_poses
                    .contains_key("pose")
                    .then_some("pose")
                    .or_else(|| {
                        self.catalog
                            .sks_poses
                            .contains_key("auto_pose")
                            .then_some("auto_pose")
                    })
            });
            let sks_pos_arg = match position.map(str::trim) {
                Some("left") | Some("center") | Some("right") | Some("truecenter") | Some("keep") => {
                    None
                }
                Some("pose") => {
                    if self.catalog.sks_poses.contains_key("pose") {
                        Some("pose")
                    } else {
                        default_pose
                    }
                }
                None | Some("") | Some("default") => default_pose,
                Some(p) => Some(p),
            };

            let mut ctx = self.eval_ctx();
            self.scene.apply_sks_show(
                tag,
                pose.as_deref(),
                expr.as_deref(),
                sks_pos_arg,
                None,
                None,
                &self.catalog,
                &mut ctx,
            );

            let uses_auto_matrix = self.scene.uses_auto_lighting_matrix();
            let canvas_size = self.scene.virtual_canvas_size;
            if let Some(objs) = self.scene.layers.get_mut("master") {
                if let Some(obj) = objs.iter_mut().find(|o| {
                    !o.is_scene_bg
                        && !o.is_cg
                        && (o.alias.as_deref().unwrap_or(o.tag.as_str()) == slot_tag.as_str()
                            || o.sks_resource_id.as_deref() == Some(resource_id.as_str()))
                }) {
                    if let Some(pos) = position.map(str::trim) {
                        if matches!(pos, "left" | "center" | "right" | "truecenter") {
                            let target_x = match pos {
                                "left" => 0.25,
                                "right" => 0.75,
                                _ => 0.5,
                            };
                            obj.auto_position = false;
                            obj.sks_pose_id = Some(pos.to_string());
                            obj.transform.xpos = PosCoord::Fraction(target_x);
                            if pos == "truecenter" {
                                obj.transform.ypos = PosCoord::Fraction(0.5);
                                obj.transform.yanchor = PosCoord::Fraction(0.5);
                            }
                            if let Some(base) = obj.base_transform.as_mut() {
                                base.xpos = PosCoord::Fraction(target_x);
                                if pos == "truecenter" {
                                    base.ypos = PosCoord::Fraction(0.5);
                                    base.yanchor = PosCoord::Fraction(0.5);
                                }
                            }
                            obj.pose_tween = None;
                        }
                    }
                    if let Some(tw) = obj.opacity_tween.take() {
                        obj.transform.alpha = tw.to;
                    }
                    if !uses_auto_matrix {
                        obj.auto_lighting_mc = MatrixColor::default();
                    }
                }
                relayout_auto_positions_for_canvas(objs, canvas_size);
            }
            self.apply_dev_transition(transition);
            return;
        }

        let mut name = vec![tag.to_string()];
        for a in attrs {
            if !a.trim().is_empty() {
                name.push(a.trim().to_string());
            }
        }
        let mut at = Vec::new();
        let mut inline_atl = Vec::new();
        let has_tag_tf = self.catalog.tag_transforms.get(tag).cloned();
        match position {
            Some(pos) if !pos.is_empty() && pos != "keep" && pos != "default" => {
                if let Some(tf) = has_tag_tf {
                    // 保留角色默认缩放与纵轴锚点（如角色的 `pose` 变换），仅叠加水平站位
                    at.push(Expr::Ident(tf));
                    let x_frac = match pos {
                        "left" => Some(0.28),
                        "center" => Some(0.5),
                        "right" => Some(0.72),
                        "truecenter" => Some(0.5),
                        _ => None,
                    };
                    if let Some(xf) = x_frac {
                        inline_atl.push(saki_script::AtlStmt::Properties(vec![(
                            "xcenter".into(),
                            Expr::Float(xf),
                        )]));
                    } else {
                        at.push(Expr::Ident(pos.to_string()));
                    }
                } else {
                    at.push(Expr::Ident(pos.to_string()));
                }
            }
            _ => {
                // 使用角色默认 tag_transform（若角色尚未出场则由 apply_show 自动应用，若已在场则显式重置到默认）
                if let Some(tf) = has_tag_tf {
                    at.push(Expr::Ident(tf));
                }
            }
        }
        let imspec = saki_script::ImageSpec {
            name,
            alias: None,
            at,
            behind: Vec::new(),
            onlayer: None,
            zorder: None,
        };
        let mut ctx = self.eval_ctx();
        self.scene
            .apply_show(&imspec, &inline_atl, &self.catalog, &mut ctx);
        // 未启用 `auto_lighting` 矩阵滤镜且角色无 `lighting` 图层组时，不得写入时段预览色彩滤镜
        if !self.scene.uses_auto_lighting_matrix() {
            if let Some(objs) = self.scene.layers.get_mut("master") {
                if let Some(obj) = objs
                    .iter_mut()
                    .find(|o| !o.is_scene_bg && !o.is_cg && o.tag == tag)
                {
                    obj.auto_lighting_mc = MatrixColor::default();
                }
            }
        }
        self.apply_dev_transition(transition);
    }

    /// 舞台实时注入：预览/切换当前对白行的行尾标签（如主角对话框头像差分或演出标签），不改写磁盘剧本。
    pub fn dev_set_dialogue_tag(
        &mut self,
        tag: Option<&str>,
        managed_tags: &[String],
        preserve_dense_fast_prefix: bool,
    ) {
        self.ensure_in_game_stage();
        let clean_new = tag.map(str::trim).filter(|s| !s.is_empty());
        let is_managed = |tok: &str| {
            managed_tags
                .iter()
                .any(|m| !m.trim().is_empty() && m.trim().eq_ignore_ascii_case(tok.trim()))
        };

        let mut tags = self.ui.dialogue.dialogue_tags.clone();
        let mut replaced = false;
        let mut i = 0usize;
        while i < tags.len() {
            let tok = tags[i].trim().to_string();
            let lower = tok.to_ascii_lowercase();
            if preserve_dense_fast_prefix {
                if let Some(rest) = lower.strip_prefix("dense_fast_") {
                    if is_managed(rest) {
                        if let Some(nt) = clean_new {
                            let nt_lower = nt.to_ascii_lowercase();
                            let is_midline = self
                                .project_config
                                .dialogue_ext
                                .midline_expression_switches
                                .iter()
                                .any(|s| s.tag.trim().eq_ignore_ascii_case(nt));
                            if nt_lower.starts_with("dense_fast") {
                                tags[i] = nt.to_string();
                            } else if is_midline {
                                tags[i] = "dense_fast".to_string();
                                tags.insert(i + 1, nt.to_string());
                                i += 1;
                            } else {
                                tags[i] = format!("dense_fast_{nt}");
                            }
                        } else {
                            tags[i] = "dense_fast".to_string();
                        }
                        replaced = true;
                        i += 1;
                        continue;
                    }
                }
            }
            if is_managed(&tok) {
                if let Some(nt) = clean_new {
                    if !replaced {
                        tags[i] = nt.to_string();
                        replaced = true;
                        i += 1;
                    } else {
                        tags.remove(i);
                    }
                } else {
                    tags.remove(i);
                }
                continue;
            }
            i += 1;
        }
        if !replaced {
            if let Some(nt) = clean_new {
                tags.push(nt.to_string());
            }
        }

        let (playback_mode, primary, secondary) = extended::resolve_dialogue_playback_and_expression(
            &self.project_config.dialogue_ext,
            &self.ui.dialogue.speaker_id,
            &tags,
        );
        self.ui.dialogue.dialogue_tags = tags;
        self.ui.dialogue.playback_mode = playback_mode;
        self.ui.dialogue.protagonist_expression = primary;
        self.ui.dialogue.protagonist_secondary_expression = secondary;
        self.update_extended_mid_line_expression();
        self.sync_extended_ui_state();
        self.scene.settle_for_snapshot();
    }

    /// 舞台实时注入：隐藏单个角色立绘或清空所有角色立绘（保留 SKS 多图层与普通背景）。
    pub fn dev_clear_character(&mut self, tag: Option<&str>) {
        if let Some(t) = tag {
            let is_sks_obj = !self.catalog.layered_images.contains_key(t)
                && (self.catalog.sks_characters.contains_key(t)
                    || self.scene.layers.get("master").is_some_and(|objs| {
                        objs.iter()
                            .any(|o| o.tag == t && o.sks_resource_id.is_some())
                    }));
            if is_sks_obj {
                self.scene.apply_sks_hide(t, true, &self.catalog);
            } else {
                self.scene.apply_hide(&[t.to_string()], None);
            }
        } else if let Some(objs) = self.scene.layers.get_mut("master") {
            objs.retain(|o| o.is_scene_bg && !o.is_cg);
        }
        self.scene.clear_pending_transition_snapshot();
    }

    /// 舞台实时注入：切换 CG 与差分。
    pub fn dev_set_cg(&mut self, cg_name: &str, transition: Option<&str>) {
        self.ensure_in_game_stage();
        let trimmed = cg_name.trim();
        let parts: Vec<String> = trimmed.split_whitespace().map(str::to_string).collect();
        let Some(first) = parts.first() else {
            return;
        };

        let is_rpy_cg = self.catalog.images.contains_key(trimmed)
            || self.catalog.layered_images.contains_key(first);
        if !is_rpy_cg {
            let (cg_id, pose, expr) = saki_scene::split_sks_cg_spec(trimmed);
            let resolve_alias = |key: &str| -> Option<(&str, &str)> {
                if let Some((k, v)) = self.catalog.sks_characters.get_key_value(key) {
                    return Some((k.as_str(), v.resource_id.as_str()));
                }
                self.catalog
                    .sks_characters
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(key))
                    .map(|(k, v)| (k.as_str(), v.resource_id.as_str()))
            };
            let (canonical_cg_target, res_id_owned): (String, String) =
                if let Some((canon_key, mapped)) = resolve_alias(cg_id) {
                    (canon_key.to_string(), mapped.to_string())
                } else if pose.is_none() && expr.is_none() {
                    if let Some((prefix, rest)) = cg_id.split_once('-') {
                        if let Some((_, mapped)) = resolve_alias(prefix) {
                            let rewritten = format!("{mapped}-{rest}");
                            (rewritten.clone(), rewritten)
                        } else {
                            (cg_id.to_string(), cg_id.to_string())
                        }
                    } else {
                        (cg_id.to_string(), cg_id.to_string())
                    }
                } else {
                    (cg_id.to_string(), cg_id.to_string())
                };
            if self.catalog.sks_assets.has_cg(&res_id_owned)
                || self.catalog.sks_assets.is_cg_variant_spec(&res_id_owned)
            {
                if let Some(objs) = self.scene.layers.get_mut("master") {
                    for o in objs.iter_mut() {
                        if o.is_cg {
                            o.sks_pose = None;
                            o.sks_expression = None;
                        }
                    }
                }
                let mut ctx = self.eval_ctx();
                self.scene.apply_sks_cg(
                    &canonical_cg_target,
                    pose.as_deref(),
                    expr.as_deref(),
                    None,
                    None,
                    None,
                    &self.catalog,
                    &mut ctx,
                );
                self.apply_dev_transition(transition);
                return;
            }
        }

        let imspec = saki_script::ImageSpec {
            name: parts,
            alias: None,
            at: Vec::new(),
            behind: Vec::new(),
            onlayer: None,
            zorder: None,
        };
        let mut ctx = self.eval_ctx();
        self.scene
            .apply_scene(Some(&imspec), None, &[], &self.catalog, &mut ctx);
        self.apply_dev_transition(transition);
    }

    /// 舞台实时注入：启用或关闭后期视频滤镜预设。
    pub fn dev_set_cinematic(&mut self, clip_or_preset: Option<&str>, opacity: f32) {
        let Some(raw) = clip_or_preset.filter(|s| !s.is_empty() && *s != "off" && *s != "none")
        else {
            self.scene.cinematic_video = None;
            self.emit_cinematic_video_sync();
            return;
        };
        let resolved = if let Some(hit) = self.lookup_cinematic_clip(raw) {
            Some((raw.to_string(), hit.0, hit.1, hit.2))
        } else {
            self.project_config
                .videos
                .cinematic_clips
                .iter()
                .find(|(_, cfg)| cfg.preset == raw)
                .or_else(|| self.project_config.videos.cinematic_clips.iter().next())
                .map(|(id, cfg)| {
                    (
                        id.clone(),
                        cfg.path.clone(),
                        raw.to_string(),
                        cfg.opacity.unwrap_or(0.0),
                    )
                })
        };
        if let Some((clip_id, rel_path, preset, def_opacity)) = resolved {
            self.ensure_in_game_stage();
            self.cinematic_nonce = self.cinematic_nonce.wrapping_add(1);
            let preset_params = CinematicPresetParams::from_name(&preset);
            let eff_opacity = if opacity > 0.0 {
                opacity.clamp(0.05, 1.0)
            } else if def_opacity > 0.0 {
                def_opacity
            } else {
                preset_params.default_opacity
            };
            self.scene.cinematic_video = Some(CinematicVideoState {
                clip_id,
                path: rel_path,
                preset,
                opacity: eff_opacity,
                fade: 0.15,
                looping: true,
                playback_rate: 1.0,
                start_secs: 0.0,
                visible: true,
                current_alpha: 1.0,
                elapsed: 0.0,
                nonce: self.cinematic_nonce,
            });
            self.emit_cinematic_video_sync();
        }
    }

    /// 舞台实时注入：修改运行时变量或 `persistent.*` 变量。
    pub fn dev_set_var(&mut self, key: &str, raw_value: &str) {
        let val = parse_dev_value(raw_value);
        if let Some(pkey) = key.strip_prefix("persistent.") {
            self.persistent.data.insert(pkey.to_string(), val);
            let _ = self.persistent.save(self.save_storage.as_ref());
            self.sync_unlock_and_theme_state();
            self.refresh_gallery_catalog();
        } else {
            self.vars.insert(key.to_string(), val);
        }
    }

    /// 舞台实时注入：播放指定 BGM 或停止 BGM。
    pub fn dev_play_music(&mut self, path: Option<&str>) {
        match path.filter(|s| !s.trim().is_empty()) {
            Some(spec) => {
                let _ = self.audio.play_from_store(
                    self.assets.as_ref(),
                    AudioChannel::Music,
                    spec,
                    true,
                    0.25,
                    0.25,
                    1.0,
                );
                self.current_music_spec = Some(strip_audio_from_prefix(spec).to_string());
            }
            None => {
                self.audio.stop(AudioChannel::Music, 0.2);
                self.current_music_spec = None;
            }
        }
    }

    /// 舞台实时试听指定 BGM 或停止音乐（支持相对路径或无后缀 SKS 曲目名）。
    pub fn dev_preview_music(&mut self, track: Option<&str>) {
        match track.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                let resolved = self
                    .catalog
                    .sks_assets
                    .find_audio("music", raw)
                    .map(str::to_string)
                    .unwrap_or_else(|| raw.to_string());
                self.dev_play_music(Some(&resolved));
            }
            None => self.dev_play_music(None),
        }
    }

    /// 舞台实时试听指定音效或停止音效（支持相对路径或无后缀 SKS 音效名；不覆写原有循环音效基线）。
    pub fn dev_preview_sound(&mut self, track: Option<&str>, looping: bool) {
        match track.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                let resolved = self
                    .catalog
                    .sks_assets
                    .find_audio("sound", raw)
                    .map(str::to_string)
                    .unwrap_or_else(|| raw.to_string());
                self.audio.stop(AudioChannel::Sound, 0.0);
                let _ = self.audio.play_from_store(
                    self.assets.as_ref(),
                    AudioChannel::Sound,
                    &resolved,
                    looping,
                    0.0,
                    0.0,
                    1.0,
                );
            }
            None => {
                self.audio.stop(AudioChannel::Sound, 0.15);
            }
        }
    }

    /// 应用舞台音效并同步活跃循环音效状态（用于非自动热重载模式下直接反映 `play sound` / `stop sound`）。
    pub fn dev_apply_sound(&mut self, track: Option<&str>, looping: bool) {
        match track.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                let resolved = self
                    .catalog
                    .sks_assets
                    .find_audio("sound", raw)
                    .map(str::to_string)
                    .unwrap_or_else(|| raw.to_string());
                self.audio.stop(AudioChannel::Sound, 0.0);
                let _ = self.audio.play_from_store(
                    self.assets.as_ref(),
                    AudioChannel::Sound,
                    &resolved,
                    looping,
                    0.0,
                    0.0,
                    1.0,
                );
                if looping {
                    self.active_looping_sounds.clear();
                    self.record_active_looping_sound(&resolved);
                }
            }
            None => {
                self.audio.stop(AudioChannel::Sound, 0.15);
                self.active_looping_sounds.clear();
            }
        }
    }

    /// 结束音效试听并恢复试听前的循环音效集合（原本无循环音效时仅停止残留试听音频）。
    pub fn dev_restore_sound_preview(&mut self, orig_looping: &[String]) {
        self.audio.stop(AudioChannel::Sound, 0.1);
        self.active_looping_sounds.clear();
        if !orig_looping.is_empty() {
            self.sync_looping_sounds(orig_looping.to_vec(), true, 0.1);
        }
    }

    /// 舞台实时预览指定 ScriptCanvas（`None` 时清理并隐藏当前 Canvas，绝不阻塞交互）。
    pub fn dev_preview_canvas(&mut self, canvas_id: Option<&str>) {
        match canvas_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(cid) => {
                self.ensure_in_game_stage();
                self.ensure_extended_ui_state();
                let preset = self.lookup_canvas_preset(cid).cloned();
                let is_looping = preset.as_ref().is_some_and(|p| p.looping);
                let duration = if is_looping {
                    0.0
                } else {
                    preset
                        .as_ref()
                        .map(|p| p.duration_secs)
                        .filter(|&d| d > 0.0)
                        .unwrap_or(0.0)
                };
                self.clear_script_canvas_custom_params(Some(cid));
                self.scene.start_script_canvas(cid, duration, false, false);
                self.waiting_canvas = false;
                self.sync_script_canvas_view();
            }
            None => {
                let prev_id = self
                    .scene
                    .active_canvas
                    .as_ref()
                    .map(|c| c.id.clone())
                    .or_else(|| self.ui.script_canvas.as_ref().map(|c| c.id.clone()));
                self.scene.clear_script_canvas();
                self.clear_script_canvas_custom_params(prev_id.as_deref());
                self.waiting_canvas = false;
                self.sync_script_canvas_view();
            }
        }
    }

    fn find_visible_dev_character_idx(&self, preferred_char: Option<&str>) -> Option<usize> {
        let objs = self.scene.layers.get("master")?;
        let preferred_clean = preferred_char.map(str::trim).filter(|s| !s.is_empty());
        if let Some(p) = preferred_clean {
            let (slot, res, _, _, _) = resolve_sks_char_target(p, &self.catalog.sks_characters);
            if let Some(i) = objs.iter().rposition(|o| {
                !o.is_scene_bg
                    && !o.is_cg
                    && !o.hiding
                    && (o.tag.eq_ignore_ascii_case(p)
                        || o.alias.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(p))
                        || o.tag.eq_ignore_ascii_case(&slot)
                        || o.sks_resource_id
                            .as_deref()
                            .is_some_and(|r| r.eq_ignore_ascii_case(&res)))
            }) {
                return Some(i);
            }
        }
        objs.iter()
            .rposition(|o| !o.is_scene_bg && !o.is_cg && !o.hiding)
    }

    fn ensure_dev_preview_character_idx(
        &mut self,
        preferred_char: Option<&str>,
        fallback_attrs: &[String],
        fallback_pos: Option<&str>,
    ) -> Option<(usize, bool)> {
        self.ensure_in_game_stage();
        if let Some(idx) = self.find_visible_dev_character_idx(preferred_char) {
            return Some((idx, false));
        }
        let preferred_clean = preferred_char.map(str::trim).filter(|s| !s.is_empty());
        let catalog_chars = self.list_catalog_layered_images();
        let first_non_cg = catalog_chars
            .iter()
            .find(|c| {
                let low = c.name.to_ascii_lowercase();
                !(low.starts_with("cg") || low == "hidden_end" || low.starts_with("end"))
            })
            .map(|c| c.name.clone());

        let mut candidates: Vec<String> = Vec::new();
        if let Some(p) = preferred_clean {
            candidates.push(p.to_string());
        }
        if let Some(first) = first_non_cg {
            if !candidates.iter().any(|c| c.eq_ignore_ascii_case(&first)) {
                candidates.push(first);
            }
        }

        for candidate in candidates {
            let spawn_attrs: Vec<String> = if !fallback_attrs.is_empty() {
                fallback_attrs.to_vec()
            } else {
                catalog_chars
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(&candidate))
                    .map(|c| {
                        c.groups
                            .iter()
                            .filter_map(|(_, opts)| opts.first().cloned())
                            .collect()
                    })
                    .unwrap_or_default()
            };
            self.dev_set_character(&candidate, &spawn_attrs, fallback_pos, Some("none"));
            if let Some(idx) = self.find_visible_dev_character_idx(Some(&candidate)) {
                return Some((idx, true));
            }
        }
        None
    }

    fn probe_asset_image_dimensions(&self, path: &str) -> Option<(u32, u32)> {
        if let Ok(cache) = self.image_dim_cache.lock() {
            if let Some(cached) = cache.get(path) {
                return *cached;
            }
        }
        let dims = self.assets.read_bytes(path).ok().and_then(|bytes| {
            image::ImageReader::new(std::io::Cursor::new(&bytes))
                .with_guessed_format()
                .ok()
                .and_then(|reader| reader.into_dimensions().ok())
                .or_else(|| {
                    saki_assets::decode_rgba8(&bytes)
                        .ok()
                        .map(|(w, h, _)| (w, h))
                })
                .filter(|&(w, h)| w > 0 && h > 0)
        });
        if let Ok(mut cache) = self.image_dim_cache.lock() {
            cache.insert(path.to_string(), dims);
        }
        dims
    }

    /// 舞台实时预览指定 `poses.sks` 站位预设（按 ID 查找后调用 `dev_preview_pose_decl`）。
    pub fn dev_preview_pose(
        &mut self,
        preferred_char: Option<&str>,
        pose_id: &str,
        smooth: bool,
    ) -> Result<(String, bool), String> {
        let trimmed = pose_id.trim();
        if trimmed.is_empty() {
            return Err("站位 ID 不能为空".to_string());
        }
        let decl = self
            .catalog
            .sks_poses
            .get(trimmed)
            .or_else(|| {
                self.catalog.sks_poses.iter().find_map(|(k, v)| {
                    (k.eq_ignore_ascii_case(trimmed) || v.id.eq_ignore_ascii_case(trimmed))
                        .then_some(v)
                })
            })
            .cloned()
            .ok_or_else(|| format!("未找到站位预设: {trimmed}"))?;
        self.dev_preview_pose_decl(preferred_char, &decl, smooth)
    }

    /// 舞台实时预览指定 `SksPoseDecl` 草稿：
    /// - 若舞台无可见立绘则自动临时上场并标记 `spawned_new = true`；
    /// - 保留原 `obj.base_transform` 供退出预览时无损恢复；
    /// - `smooth == true` 且姿态有变化时挂 0.25s `PoseTween` 平滑过渡，`smooth == false` 时立即落位。
    pub fn dev_preview_pose_decl(
        &mut self,
        preferred_char: Option<&str>,
        decl: &saki_script::ast::SksPoseDecl,
        smooth: bool,
    ) -> Result<(String, bool), String> {
        let (target_idx, spawned_new) = self
            .ensure_dev_preview_character_idx(preferred_char, &[], None)
            .ok_or_else(|| "当前舞台与资源目录均无可用角色立绘".to_string())?;

        let stage_size = self.scene.active_stage_size();
        let (target_tf, _) = sks_pose_to_transform_for_canvas(decl, stage_size);

        let objs = self
            .scene
            .layers
            .get_mut("master")
            .ok_or_else(|| "场景 master 图层不存在".to_string())?;
        let obj = objs
            .get_mut(target_idx)
            .ok_or_else(|| "目标立绘索引无效".to_string())?;

        obj.hiding = false;
        obj.atl = None;
        if let Some(tw) = obj.opacity_tween.take() {
            obj.transform.alpha = tw.to;
        }
        obj.base_transform
            .get_or_insert_with(|| obj.transform.clone());

        if smooth && transforms_pose_differ_for_canvas(&obj.transform, &target_tf, stage_size) {
            obj.transform.alpha = target_tf.alpha;
            obj.transform.rotate = target_tf.rotate;
            obj.transform.reveal_bottom = target_tf.reveal_bottom;
            obj.transform.mask_reveal = target_tf.mask_reveal;
            let from = obj.transform.clone();
            obj.pose_tween = Some(PoseTween {
                from,
                to: target_tf,
                elapsed: 0.0,
                duration: 0.25,
            });
        } else {
            obj.pose_tween = None;
            obj.transform = target_tf;
        }

        Ok((obj.tag.clone(), spawned_new))
    }

    /// 舞台实时播放未保存草稿 `SksAnimationDecl`（支持 `base_pose_override` 指定临时基准站位，且不覆盖 `obj.base_transform`）。
    pub fn dev_preview_animation_decl(
        &mut self,
        preferred_char: Option<&str>,
        decl: &saki_script::ast::SksAnimationDecl,
        repeat_count: Option<i32>,
        base_pose_override: Option<&saki_script::ast::SksPoseDecl>,
    ) -> Result<(String, bool), String> {
        let (target_idx, spawned_new) = self
            .ensure_dev_preview_character_idx(preferred_char, &[], None)
            .ok_or_else(|| "当前舞台与资源目录均无可用角色立绘".to_string())?;

        let stage_size = self.scene.active_stage_size();
        let mut ctx = self.eval_ctx();
        let objs = self
            .scene
            .layers
            .get_mut("master")
            .ok_or_else(|| "场景 master 图层不存在".to_string())?;
        let obj = objs
            .get_mut(target_idx)
            .ok_or_else(|| "目标立绘索引无效".to_string())?;

        obj.hiding = false;
        obj.pose_tween = None;
        if let Some(tw) = obj.opacity_tween.take() {
            obj.transform.alpha = tw.to;
        }
        let saved_base = obj
            .base_transform
            .get_or_insert_with(|| obj.transform.clone())
            .clone();
        let anim_base = match base_pose_override {
            Some(pose_decl) => sks_pose_to_transform_for_canvas(pose_decl, stage_size).0,
            None => saved_base,
        };
        obj.transform = anim_base.clone();
        let atl = sks_animation_to_atl_with_canvas(&anim_base, decl, repeat_count, stage_size);
        let runner = if atl.is_empty() {
            None
        } else {
            let mut r = AtlRunner::new(atl);
            r.tick(0.0, &mut obj.transform, &mut ctx);
            (!r.finished).then_some(r)
        };
        obj.atl = runner;
        Ok((obj.tag.clone(), spawned_new))
    }

    /// 静态定格到 `SksAnimationDecl` 的指定帧（`None` = 初始 `preset_properties`；`Some(i)` = 应用至第 `i` 个关键帧后的状态）。
    pub fn dev_preview_animation_frame_decl(
        &mut self,
        preferred_char: Option<&str>,
        decl: &saki_script::ast::SksAnimationDecl,
        frame_index: Option<usize>,
        base_pose_override: Option<&saki_script::ast::SksPoseDecl>,
    ) -> Result<(String, bool), String> {
        let (target_idx, spawned_new) = self
            .ensure_dev_preview_character_idx(preferred_char, &[], None)
            .ok_or_else(|| "当前舞台与资源目录均无可用角色立绘".to_string())?;

        let stage_size = self.scene.active_stage_size();
        let objs = self
            .scene
            .layers
            .get_mut("master")
            .ok_or_else(|| "场景 master 图层不存在".to_string())?;
        let obj = objs
            .get_mut(target_idx)
            .ok_or_else(|| "目标立绘索引无效".to_string())?;

        obj.hiding = false;
        obj.atl = None;
        obj.pose_tween = None;
        if let Some(tw) = obj.opacity_tween.take() {
            obj.transform.alpha = tw.to;
        }
        let saved_base = obj
            .base_transform
            .get_or_insert_with(|| obj.transform.clone())
            .clone();
        let anim_base = match base_pose_override {
            Some(pose_decl) => sks_pose_to_transform_for_canvas(pose_decl, stage_size).0,
            None => saved_base,
        };
        obj.transform =
            eval_sks_animation_frame_with_canvas(&anim_base, decl, frame_index, stage_size);
        Ok((obj.tag.clone(), spawned_new))
    }

    /// 退出站位预览时恢复角色基准变换（若是预览临时上场的立绘则移除）。
    pub fn dev_restore_pose_preview(&mut self, char_tag: &str, remove_spawned: bool) {
        self.dev_restore_animation_preview(Some(char_tag), remove_spawned);
    }

    /// 查询当前舞台预览立绘在游戏虚拟坐标系下的渲染矩形、锚点位置与基准站位参数（与 `saki_renderer` 公式一致）。
    pub fn dev_get_character_stage_metrics(
        &self,
        preferred_char: Option<&str>,
        base_pose_override: Option<&saki_script::ast::SksPoseDecl>,
    ) -> Option<StageCharacterMetrics> {
        let idx = self.find_visible_dev_character_idx(preferred_char)?;
        let objs = self.scene.layers.get("master")?;
        let obj = objs.get(idx)?;

        let raw_canvas = self.scene.virtual_canvas_size;
        let canvas_w = if raw_canvas[0] > 0.0 {
            raw_canvas[0]
        } else {
            saki_scene::VIRTUAL_WIDTH
        };
        let canvas_h = if raw_canvas[1] > 0.0 {
            raw_canvas[1]
        } else {
            saki_scene::VIRTUAL_HEIGHT
        };

        let mut resolved_source: Option<(f32, f32, f32, bool)> = None;
        for layer in &obj.layers {
            if let LayerSource::Image(p) = &layer.source {
                if let Some((w, h)) = self.probe_asset_image_dimensions(p) {
                    let full_w = w as f32;
                    let full_h = h as f32;
                    let (src_w, src_h) = if let Some([_, _, cw, ch]) = layer.crop {
                        (cw.max(1.0).min(full_w), ch.max(1.0).min(full_h))
                    } else {
                        (full_w, full_h)
                    };
                    resolved_source = Some((src_w, src_h, layer.zoom, layer.fit_to_viewport));
                    break;
                }
            }
        }
        let (src_w, src_h, layer_zoom_val, fit_to_viewport) = resolved_source.unwrap_or_else(|| {
            let first = obj.layers.first();
            (
                512.0,
                1024.0,
                first.map(|l| l.zoom).unwrap_or(1.0),
                first.map(|l| l.fit_to_viewport).unwrap_or(false),
            )
        });

        let layer_tf = self.scene.layer_transforms.get("master").map(|(tf, _)| tf);
        let layer_zoom = layer_tf.map(|tf| tf.zoom).unwrap_or(1.0);
        let layer_xoff = layer_tf.map(|tf| tf.xoffset).unwrap_or(0.0);
        let layer_yoff = layer_tf.map(|tf| tf.yoffset).unwrap_or(0.0);

        let pnorm = self.scene.effective_mouse_parallax_norm();
        let parallax_x = -pnorm[0] * 18.0 * obj.parallax_depth;
        let parallax_y = -pnorm[1] * 10.0 * obj.parallax_depth;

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

        let scale_x =
            fit_scale * layer_zoom_val * obj.transform.zoom * obj.transform.xzoom * layer_zoom;
        let scale_y =
            fit_scale * layer_zoom_val * obj.transform.zoom * obj.transform.yzoom * layer_zoom;
        let draw_w = src_w * scale_x.abs();
        let draw_h = src_h * scale_y.abs();

        let anchor_x = obj.transform.xanchor.resolve(draw_w);
        let anchor_y = obj.transform.yanchor.resolve(draw_h);
        let pos_x = obj.transform.xpos.resolve(canvas_w)
            + obj.transform.xoffset
            + parallax_x
            + layer_xoff;
        let pos_y = obj.transform.ypos.resolve(canvas_h)
            + obj.transform.yoffset
            + parallax_y
            + layer_yoff;

        let rx = pos_x - anchor_x;
        let mut ry = pos_y - anchor_y;
        let rw = draw_w;
        let mut rh = draw_h;
        let reveal_bottom = obj.transform.reveal_bottom.clamp(0.0, 1.0);
        if reveal_bottom > 0.0001 && reveal_bottom < 0.9999 {
            let new_h = rh * reveal_bottom;
            let cut_top = rh - new_h;
            ry += cut_top;
            rh = new_h;
        }

        let ax_frac = match obj.transform.xanchor {
            PosCoord::Fraction(f) => f,
            PosCoord::Pixels(px) => px / draw_w.max(0.0001),
        };
        let ay_frac = match obj.transform.yanchor {
            PosCoord::Fraction(f) => f,
            PosCoord::Pixels(px) => px / draw_h.max(0.0001),
        };

        let current_scale = match obj.transform.viewport_height_scale {
            Some(vhs) if vhs > 0.0 => {
                let extra_y = (layer_zoom_val * obj.transform.zoom * obj.transform.yzoom * layer_zoom)
                    .abs();
                if (extra_y - 1.0).abs() < 1e-5 {
                    vhs
                } else {
                    vhs * extra_y
                }
            }
            _ => draw_h / canvas_h.max(1.0),
        };

        let base_tf = match base_pose_override {
            Some(pose_decl) => sks_pose_to_transform_for_canvas(pose_decl, [canvas_w, canvas_h]).0,
            None => obj
                .base_transform
                .clone()
                .unwrap_or_else(|| obj.transform.clone()),
        };
        let base_xcenter = match base_tf.xpos {
            PosCoord::Fraction(f) => f,
            PosCoord::Pixels(px) => px / canvas_w.max(1.0),
        };
        let base_ycenter = match base_tf.ypos {
            PosCoord::Fraction(f) => f,
            PosCoord::Pixels(px) => px / canvas_h.max(1.0),
        };
        let base_scale = match base_tf.viewport_height_scale {
            Some(vhs) if vhs > 0.0 => vhs,
            Some(_) => 1.0,
            None => {
                let bfit = if fit_to_viewport {
                    (canvas_w / src_w.max(1.0)).max(canvas_h / src_h.max(1.0))
                } else {
                    1.0
                };
                let bh =
                    src_h * (bfit * layer_zoom_val * base_tf.zoom * base_tf.yzoom * layer_zoom).abs();
                bh / canvas_h.max(1.0)
            }
        };

        Some(StageCharacterMetrics {
            tag: obj.tag.clone(),
            canvas_size: [canvas_w, canvas_h],
            draw_rect: [rx, ry, rw, rh],
            anchor_pos: [pos_x, pos_y],
            anchor_frac: [ax_frac, ay_frac],
            current_scale,
            base_xcenter,
            base_ycenter,
            base_scale,
        })
    }

    /// 舞台实时预览指定 `animation.sks` 动画：
    /// - 优先作用于舞台上当前可见角色（若 `preferred_char` 已在场则优先选它，否则选最近出场的可见立绘）；
    /// - 若舞台当前无可见立绘，自动以 `preferred_char` 或目录首个可用角色立绘临时上场演示；
    /// - 每次调用均先从 `base_transform` 复位再起播，确保重复点击立即重播、切换动画无残留形变；
    /// - 返回 `Some((实际演示角色 tag, 是否为预览临时上场))`，无动画或无可用角色时返回 `None` 绝不崩溃。
    pub fn dev_preview_animation(
        &mut self,
        anim_name: &str,
        preferred_char: Option<&str>,
        fallback_attrs: &[String],
        fallback_pos: Option<&str>,
        repeat_count: Option<i32>,
    ) -> Option<(String, bool)> {
        let trimmed = anim_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let anim = self
            .catalog
            .sks_animations
            .get(trimmed)
            .or_else(|| {
                self.catalog
                    .sks_animations
                    .values()
                    .find(|a| a.name.eq_ignore_ascii_case(trimmed))
            })?
            .clone();

        let (target_idx, spawned_new) =
            self.ensure_dev_preview_character_idx(preferred_char, fallback_attrs, fallback_pos)?;

        let stage_size = self.scene.active_stage_size();
        let mut ctx = self.eval_ctx();
        let objs = self.scene.layers.get_mut("master")?;
        let obj = objs.get_mut(target_idx)?;
        obj.hiding = false;
        obj.pose_tween = None;
        if let Some(tw) = obj.opacity_tween.take() {
            obj.transform.alpha = tw.to;
        }
        let base = obj
            .base_transform
            .get_or_insert_with(|| obj.transform.clone())
            .clone();
        obj.transform = base.clone();
        let atl = sks_animation_to_atl_with_canvas(&base, &anim, repeat_count, stage_size);
        let runner = if atl.is_empty() {
            None
        } else {
            let mut r = AtlRunner::new(atl);
            r.tick(0.0, &mut obj.transform, &mut ctx);
            (!r.finished).then_some(r)
        };
        obj.atl = runner;
        Some((obj.tag.clone(), spawned_new))
    }

    /// 退出动画预览或按下复位/Esc 时，还原被预览角色的基准变换（若是为预览临时上场的立绘则一并移除）。
    pub fn dev_restore_animation_preview(
        &mut self,
        target_tag: Option<&str>,
        remove_spawned: bool,
    ) {
        let Some(tag) = target_tag.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        if remove_spawned {
            self.dev_clear_character(Some(tag));
            return;
        }
        if let Some(objs) = self.scene.layers.get_mut("master") {
            if let Some(obj) = objs.iter_mut().find(|o| {
                !o.is_scene_bg
                    && !o.is_cg
                    && (o.tag.eq_ignore_ascii_case(tag)
                        || o.alias.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(tag)))
            }) {
                obj.atl = None;
                obj.pose_tween = None;
                obj.opacity_tween = None;
                if let Some(base) = obj.base_transform.clone() {
                    obj.transform = base;
                }
            }
        }
    }

    /// 仅推进场景对象 ATL 动画与补间（不推进剧情 PC、自动播放或对白打字机），用于工作台暂停态下的实时动画演示。
    pub fn tick_scene_animations_only(&mut self, dt: f32) -> bool {
        let dt = dt.clamp(0.0, 0.1);
        if dt > 0.0 {
            let mut ctx = self.eval_ctx();
            self.scene.tick(dt, &mut ctx);
        }
        self.scene.has_active_atl()
    }

    /// 调试面板操作：安全返回标题主菜单。
    pub fn dev_return_to_title(&mut self) {
        self.return_to_main_menu_clean(Some("已返回标题画面"));
    }

    fn apply_dev_transition(&mut self, transition: Option<&str>) {
        match transition.unwrap_or("none") {
            "dissolve" => {
                self.scene
                    .trigger_transition(TransitionKind::Dissolve { duration: 0.32 });
            }
            "fade" => {
                self.scene.trigger_transition(TransitionKind::Fade {
                    out_time: 0.25,
                    hold_time: 0.0,
                    in_time: 0.25,
                    color: [0.0, 0.0, 0.0, 1.0],
                });
            }
            _ => {
                self.scene.settle_for_snapshot();
            }
        }
    }
}

fn split_trailing_num(s: &str) -> (&str, Option<u64>) {
    let idx = s
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_ascii_digit())
        .last()
        .map(|(i, _)| i);
    match idx {
        Some(i) if i > 0 => match s[i..].parse::<u64>() {
            Ok(n) => (&s[..i], Some(n)),
            Err(_) => (s, None),
        },
        _ => (s, None),
    }
}

fn natural_str_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (pa, na) = split_trailing_num(a);
    let (pb, nb) = split_trailing_num(b);
    pa.cmp(pb)
        .then_with(|| match (na, nb) {
            (Some(x), Some(y)) => x.cmp(&y),
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        })
        .then_with(|| a.cmp(b))
}

fn split_sks_char_attrs(
    attrs: &[String],
    clear_missing_tier2: bool,
) -> (Option<String>, Option<String>) {
    let mut pose: Option<String> = None;
    let mut expr_tokens: Vec<String> = Vec::new();
    let mut has_tier2 = false;
    for a in attrs {
        let t = a.trim();
        if t.is_empty() {
            continue;
        }
        if t.to_ascii_lowercase().starts_with("pose") {
            pose = Some(t.to_string());
        } else {
            if t.starts_with("--") {
                has_tier2 = true;
            }
            expr_tokens.push(t.to_string());
        }
    }
    if clear_missing_tier2 && !has_tier2 {
        expr_tokens.push("--none".to_string());
    }
    let expr = if expr_tokens.is_empty() {
        None
    } else {
        Some(expr_tokens.join(" "))
    };
    (pose, expr)
}

fn is_standalone_gallery_cg_variant(cg_id: &str, var_id: &str) -> bool {
    if var_id.eq_ignore_ascii_case(cg_id) {
        return true;
    }
    let id_l = cg_id.to_ascii_lowercase();
    let var_l = var_id.to_ascii_lowercase();
    var_l
        .strip_prefix(&id_l)
        .and_then(|rest| rest.as_bytes().first())
        .is_some_and(|b| b.is_ascii_alphabetic())
}

fn format_value_compact(v: &Value) -> String {
    match v {
        Value::None => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => format!("{f:.3}"),
        Value::Str(s) => format!("\"{s}\""),
        Value::List(items) => format!("[{} items]", items.len()),
        Value::Dict(map) => format!("{{{} keys}}", map.len()),
    }
}

fn parse_dev_value(raw: &str) -> Value {
    let t = raw.trim();
    if t.eq_ignore_ascii_case("true") {
        return Value::Bool(true);
    }
    if t.eq_ignore_ascii_case("false") {
        return Value::Bool(false);
    }
    if t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("null") {
        return Value::None;
    }
    if let Ok(i) = t.parse::<i64>() {
        return Value::Int(i);
    }
    if let Ok(f) = t.parse::<f64>() {
        return Value::Float(f);
    }
    let unquoted = t
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| t.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(t);
    Value::Str(unquoted.to_string())
}

pub const STUDIO_SPLASH_SHOW_SECS: f32 = 3.0;
pub const STUDIO_SPLASH_FADE_SECS: f32 = 0.7;
pub const STUDIO_SPLASH_HOLD_END_SECS: f32 = STUDIO_SPLASH_SHOW_SECS - STUDIO_SPLASH_FADE_SECS;
pub const STUDIO_SPLASH_SKIP_FADE_SECS: f32 = 0.3;
pub const STUDIO_SPLASH_LEAVE_SECS: f32 = 0.5;

/// CSS `ease` 曲线：`cubic-bezier(0.25, 0.1, 0.25, 1.0)`，与原版 `style.16-studio-splash.css` 1:1 对齐。
fn css_ease(t: f32) -> f32 {
    let x = t.clamp(0.0, 1.0);
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    // 求解 B_x(u) = x（控制点 x1 = 0.25, x2 = 0.25）
    let mut u = x;
    for _ in 0..6 {
        let inv = 1.0 - u;
        let bx = 3.0 * inv * inv * u * 0.25 + 3.0 * inv * u * u * 0.25 + u * u * u;
        let dbx = 3.0 * inv * inv * 0.25
            + 6.0 * inv * u * (0.25 - 0.25)
            + 3.0 * u * u * (1.0 - 0.25);
        if dbx.abs() < 1e-5 {
            break;
        }
        u = (u - (bx - x) / dbx).clamp(0.0, 1.0);
    }
    let inv = 1.0 - u;
    (3.0 * inv * inv * u * 0.1 + 3.0 * inv * u * u * 1.0 + u * u * u).clamp(0.0, 1.0)
}

fn parse_channel(ch: &str) -> AudioChannel {
    match ch {
        "music" => AudioChannel::Music,
        "voice" => AudioChannel::Voice,
        _ => AudioChannel::Sound,
    }
}

/// 剥离 Ren'Py 音频规范开头的 `<from ...>` / `<loop ...>` 标签，仅保留资产路径。
fn strip_audio_from_prefix(spec: &str) -> &str {
    let mut s = spec.trim();
    while s.starts_with('<') {
        if let Some(end) = s.find('>') {
            s = s[end + 1..].trim_start();
        } else {
            break;
        }
    }
    s
}

fn is_renpy_music_get_pos(expr: &Expr) -> bool {
    if let Expr::Call { callee, .. } = expr {
        return expr_dotted_name(callee) == "renpy.music.get_pos";
    }
    false
}

fn expr_dotted_name(expr: &Expr) -> String {
    match expr {
        Expr::Ident(s) => s.clone(),
        Expr::Attr { object, attr } => {
            let base = expr_dotted_name(object);
            if base.is_empty() {
                attr.clone()
            } else {
                format!("{base}.{attr}")
            }
        }
        _ => String::new(),
    }
}

/// 剥离 Ren'Py 内联文本标签（`{w}`、`{p}`、`{color=#...}`、`{/color}` 等），保留可读纯文本。
pub fn strip_renpy_text_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '{' {
            if chars.peek() == Some(&'{') {
                chars.next();
                out.push('{');
                continue;
            }
            for inner in chars.by_ref() {
                if inner == '}' {
                    break;
                }
            }
        } else if c == '}' && chars.peek() == Some(&'}') {
            chars.next();
            out.push('}');
        } else {
            out.push(c);
        }
    }
    out
}

fn collect_local_script_files(game_dir: &std::path::Path) -> Vec<String> {
    discover_script_rel_paths(game_dir, ScriptFormatFilter::All)
}

fn normalize_script_rel_path(path: &str) -> String {
    let mut norm = path.trim().replace('\\', "/");
    while let Some(rest) = norm.strip_prefix("./") {
        norm = rest.to_string();
    }
    while let Some(rest) = norm.strip_prefix('/') {
        norm = rest.to_string();
    }
    norm
}

fn strip_game_script_prefix(norm: &str) -> &str {
    norm.strip_prefix("game/").unwrap_or(norm)
}

fn find_override_script_index(script_files: &[String], override_rel_path: &str) -> Option<usize> {
    let ov_norm = normalize_script_rel_path(override_rel_path);
    if ov_norm.is_empty() {
        return None;
    }
    let ov_no_game = strip_game_script_prefix(&ov_norm);

    if let Some(idx) = script_files
        .iter()
        .position(|rel| normalize_script_rel_path(rel) == ov_norm)
    {
        return Some(idx);
    }
    if let Some(idx) = script_files.iter().position(|rel| {
        let r_norm = normalize_script_rel_path(rel);
        strip_game_script_prefix(&r_norm) == ov_no_game
    }) {
        return Some(idx);
    }
    let ov_suffix = format!("/{ov_no_game}");
    script_files.iter().position(|rel| {
        let r_norm = normalize_script_rel_path(rel);
        let r_no_game = strip_game_script_prefix(&r_norm);
        let r_suffix = format!("/{r_no_game}");
        r_no_game.ends_with(&ov_suffix) || ov_no_game.ends_with(&r_suffix)
    })
}

fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn format_history_time_label(recorded_secs: u64, now_secs: u64) -> String {
    let diff = now_secs.saturating_sub(recorded_secs);
    if diff < 60 {
        return "刚刚".to_string();
    }
    if diff < 3600 {
        return format!("{}分钟前", diff / 60);
    }
    if diff < 86400 {
        return format!("{}小时前", diff / 3600);
    }
    use chrono::{Local, TimeZone};
    match Local.timestamp_opt(recorded_secs as i64, 0).single() {
        Some(dt) => dt.format("%-m/%-d %-H:%M").to_string(),
        None => "刚刚".to_string(),
    }
}

fn is_master_scene_stmt(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::SksScene { .. } => true,
        Stmt::Scene { imspec, layer, .. } => {
            let eff_layer = layer
                .as_deref()
                .or_else(|| imspec.as_ref().and_then(|s| s.onlayer.as_deref()))
                .unwrap_or("master");
            eff_layer == "master"
        }
        _ => false,
    }
}

fn collect_menu_branch_targets(
    nodes: &[Node],
    prefix: &mut Vec<Stmt>,
    out: &mut Vec<(String, Vec<Stmt>)>,
) {
    let base_len = prefix.len();
    for node in nodes {
        match &node.stmt {
            Stmt::Jump {
                target,
                expression: false,
            } => {
                out.push((target.clone(), prefix.clone()));
                break;
            }
            Stmt::Call {
                target,
                expression: false,
            } => {
                out.push((target.clone(), prefix.clone()));
            }
            Stmt::Return { .. } => {
                break;
            }
            Stmt::If { branches } => {
                for (_, body) in branches {
                    collect_menu_branch_targets(body, prefix, out);
                }
            }
            Stmt::While { body, .. } => {
                collect_menu_branch_targets(body, prefix, out);
            }
            Stmt::Menu { items, .. } => {
                for sub in items {
                    collect_menu_branch_targets(&sub.body, prefix, out);
                }
            }
            other => {
                prefix.push(other.clone());
            }
        }
    }
    prefix.truncate(base_len);
}

fn menu_branch_always_terminates(nodes: &[Node]) -> bool {
    for node in nodes {
        match &node.stmt {
            Stmt::Jump { .. } | Stmt::Return { .. } => return true,
            Stmt::If { branches } => {
                let has_else = branches.iter().any(|(cond, _)| cond.is_none());
                if has_else
                    && branches
                        .iter()
                        .all(|(_, body)| menu_branch_always_terminates(body))
                {
                    return true;
                }
            }
            Stmt::Menu { items, .. } => {
                if !items.is_empty()
                    && items
                        .iter()
                        .all(|it| menu_branch_always_terminates(&it.body))
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn block_can_fall_through(ops: &[FlatOp], block_start: usize, block_end: usize) -> bool {
    if block_start >= block_end || block_end > ops.len() {
        return false;
    }
    let len = block_end - block_start;
    let mut visited = vec![false; len];
    let mut stack = vec![block_start];
    while let Some(pc) = stack.pop() {
        if pc == block_end {
            return true;
        }
        if pc < block_start || pc > block_end {
            continue;
        }
        let rel = pc - block_start;
        if visited[rel] {
            continue;
        }
        visited[rel] = true;
        match &ops[pc] {
            FlatOp::JumpUncond { target } => {
                if *target == block_end {
                    return true;
                }
                if *target >= block_start && *target < block_end {
                    stack.push(*target);
                }
            }
            FlatOp::JumpIfFalse { target, .. } => {
                if *target == block_end || pc + 1 == block_end {
                    return true;
                }
                if *target >= block_start && *target < block_end {
                    stack.push(*target);
                }
                if pc + 1 < block_end {
                    stack.push(pc + 1);
                }
            }
            FlatOp::Node { stmt, .. } => match stmt {
                Stmt::Jump { .. } | Stmt::Return { .. } => {}
                Stmt::Menu { items, .. } => {
                    let all_terminate = !items.is_empty()
                        && items
                            .iter()
                            .all(|it| menu_branch_always_terminates(&it.body));
                    if !all_terminate {
                        stack.push(pc + 1);
                    }
                }
                _ => {
                    stack.push(pc + 1);
                }
            },
        }
    }
    false
}

impl Drop for GameVm {
    fn drop(&mut self) {
        self.flush_persistent_settings();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saki_assets::LocalSaveStorage;

    #[test]
    fn strip_tags_and_project_config_extensibility_e2e() {
        assert_eq!(strip_renpy_text_tags("{color=#fff}夜半{/color}十一点。"), "夜半十一点。");

        let base = std::env::temp_dir().join(format!(
            "saki_vm_project_cfg_ext_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("game/codes")).unwrap();
        std::fs::create_dir_all(base.join("game/assets/images/bg")).unwrap();
        std::fs::create_dir_all(base.join("game/assets/images/ch")).unwrap();
        std::fs::create_dir_all(base.join("game/assets/videos")).unwrap();
        std::fs::write(base.join("game/assets/images/bg/room.png"), b"bg").unwrap();
        std::fs::write(base.join("game/assets/images/ch/heroine_base.png"), b"ch").unwrap();
        std::fs::write(base.join("game/assets/videos/noise.webm"), b"vid").unwrap();
        std::fs::write(
            base.join("project.json"),
            r#"{"name":"DemoCfg","display_name":"配置测试作品","start_label":"start"}"#,
        )
        .unwrap();
        std::fs::write(
            base.join("game/saki.config.json"),
            r#"{
                "defines": {
                    "config.review_build": true
                },
                "copyright": "© 2026 Example Studio",
                "gallery_unlock": {
                    "unlock_flag": "demo_true_end_seen",
                    "hidden_flag": "demo_hidden_end_seen",
                    "main_menu_theme_key": "demo_menu_theme",
                    "default_theme": "dark"
                },
                "videos": {
                    "cinematic_clips": {
                        "demo_noise": {
                            "path": "assets/videos/noise.webm",
                            "preset": "noise_dark",
                            "opacity": 0.42
                        }
                    }
                },
                "outfit_panels": {
                    "casual": {
                        "background": "assets/images/bg/room.png",
                        "layers": ["assets/images/ch/heroine_base.png"],
                        "top": 155.0,
                        "height": 381.0,
                        "character_width": 1480.0,
                        "points": { "shoulders": -510.0, "dress": -1032.0 }
                    }
                },
                "command_aliases": {
                    "custom_cinematic_show": "cinematic_video_show",
                    "custom_cinematic_clear": "cinematic_video_clear",
                    "custom_panel_show": "character_panel_show:casual",
                    "custom_panel_hide": "character_panel_hide",
                    "custom_clear_fx": "clear_in_game_effects"
                },
                "transition_aliases": {
                    "custom_squint": "squint",
                    "custom_shake": "dialogue_shake"
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            base.join("game/codes/start.rpy"),
            r#"label start:
    scene bg room
    $ custom_cinematic_show("demo_noise")
    $ custom_panel_show("shoulders", 0.0, True)
    with custom_squint
    "第一句测试对白"
    with custom_shake
    "第二句测试对白"
    $ custom_panel_hide(0.0)
    $ custom_cinematic_clear()
    $ persistent.demo_true_end_seen = True
    $ persistent.demo_hidden_end_seen = True
    "通关后对白"
    return
"#,
        )
        .unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves.clone()).unwrap()),
        )
        .expect("load configured demo project");

        assert_eq!(vm.vars.get("config.review_build"), Some(&Value::Bool(true)));
        assert_eq!(
            vm.ui.custom.get("main_menu_copyright").map(String::as_str),
            Some("© 2026 Example Studio")
        );
        assert!(!vm.ui.gallery.unlocked, "配置了 unlock_flag 时初始应锁定鉴赏");
        assert!(!vm.ui.main_menu_theme_unlocked);
        assert!(!vm.ui.main_menu_theme_light);

        vm.start_new_game();
        while vm.waiting_transition {
            vm.tick(0.2);
        }
        assert_eq!(vm.ui.dialogue.full_text, "第一句测试对白");
        let cv = vm.scene.cinematic_video.as_ref().expect("别名应触发后期视频滤镜");
        assert_eq!(cv.clip_id, "demo_noise");
        assert_eq!(cv.path, "assets/videos/noise.webm");
        let op = vm.scene.outfit_panel.as_ref().expect("别名应触发角色特写条");
        assert_eq!(op.outfit, "casual");
        assert_eq!(op.background, "assets/images/bg/room.png");
        assert!(vm.scene.squint_overlay.is_some(), "transition_aliases 应触发 squint");

        let shake_before = vm.ui.dialogue.dialogue_shake_nonce;
        vm.dispatch(UiCommand::Advance, None);
        vm.dispatch(UiCommand::Advance, None);
        assert_eq!(vm.ui.dialogue.full_text, "第二句测试对白");
        assert!(vm.ui.dialogue.dialogue_shake_nonce > shake_before);

        vm.dispatch(UiCommand::Advance, None);
        vm.dispatch(UiCommand::Advance, None);
        assert_eq!(vm.ui.dialogue.full_text, "通关后对白");
        assert!(vm.scene.outfit_panel.is_none());
        assert!(vm.scene.cinematic_video.is_none());
        vm.sync_unlock_and_theme_state();
        assert!(vm.ui.gallery.unlocked, "触发 unlock_flag 后鉴赏应解锁");
        assert!(vm.ui.gallery.hidden_end_unlocked);
        assert!(vm.ui.main_menu_theme_unlocked);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn real_rpy_project_head_and_walkthrough_if_configured() {
        let Ok(raw_root) = std::env::var("SAKI_TEST_RPY_PROJECT") else {
            return;
        };
        let root = PathBuf::from(raw_root);
        if !root.is_dir() {
            return;
        }
        let tmp_saves = std::env::temp_dir().join(format!(
            "saki_vm_real_rpy_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_saves);
        let storage = Box::new(LocalSaveStorage::new(tmp_saves.clone()).expect("init saves"));
        let mut vm = GameVm::load_project(root, storage).expect("load real rpy project");
        assert!(vm.labels.contains_key("start"));
        vm.start_new_game();
        for _ in 0..40 {
            if !vm.ui.in_game {
                break;
            }
            if vm.waiting_transition || vm.pause_timer.is_some() {
                vm.tick(0.5);
                continue;
            }
            if !vm.ui.choices.is_empty() {
                vm.dispatch(UiCommand::Choose(0), None);
                continue;
            }
            vm.dispatch(UiCommand::Advance, None);
        }
        let _ = std::fs::remove_dir_all(&tmp_saves);
    }


    #[test]
    fn hot_reload_scripts_preserving_position_and_stage_edits() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_hot_reload_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj = base.join("HotProj");
        std::fs::create_dir_all(proj.join("game/codes")).unwrap();
        std::fs::create_dir_all(proj.join("game/saves")).unwrap();
        std::fs::write(
            proj.join("project.json"),
            r#"{"name":"HotProj","display_name":"热重载测试","start_label":"start"}"#,
        )
        .unwrap();
        let script_path = proj.join("game/codes/main.rpy");
        std::fs::write(
            &script_path,
            r##"define y = Character("雨蔓")
image bg room = "#112233"
image bg street = "#445566"
image hero normal = "#aa4444"
image hero happy = "#44aa44"

label start:
    scene bg room
    show hero normal at center
    y "第一句原始对白"
    y "第二句原始对白"
    return
"##,
        )
        .unwrap();

        let storage = Box::new(LocalSaveStorage::new(proj.join("game/saves")).unwrap());
        let mut vm = GameVm::load_project(proj.clone(), storage).unwrap();
        vm.start_new_game();
        for _ in 0..20 {
            vm.tick(0.1);
        }
        assert_eq!(vm.ui.dialogue.full_text, "第一句原始对白");
        let loc1 = vm.current_source_location().unwrap();
        assert_eq!(loc1.0, "codes/main.rpy");
        assert_eq!(loc1.2.as_deref(), Some("start"));
        assert!(
            vm.scene
                .layers
                .get("master")
                .unwrap()
                .iter()
                .any(|o| o.tag == "hero" && o.attributes.contains(&"normal".to_string()))
        );

        // 场景 A：修改当前句台词，同时把上一行立绘从 normal 改为 happy，背景从 room 改为 street
        std::fs::write(
            &script_path,
            r##"define y = Character("雨蔓")
image bg room = "#112233"
image bg street = "#445566"
image hero normal = "#aa4444"
image hero happy = "#44aa44"

label start:
    scene bg street
    show hero happy at left
    y "第一句热重载后的新对白"
    y "第二句原始对白"
    return
"##,
        )
        .unwrap();

        let rep = vm.reload_scripts_preserving_position().unwrap();
        assert_eq!(rep.reloaded_files, 1);
        assert_eq!(vm.ui.dialogue.full_text, "第一句热重载后的新对白");
        assert_eq!(vm.ui.dialogue.text, "第一句热重载后的新对白");
        let master = vm.scene.layers.get("master").unwrap();
        assert!(
            master
                .iter()
                .any(|o| o.tag == "bg" && o.attributes.contains(&"street".to_string())),
            "热重载应从最近 scene 锚点重放并切换背景为 street"
        );
        assert!(
            master
                .iter()
                .any(|o| o.tag == "hero" && o.attributes.contains(&"happy".to_string())),
            "热重载应重放当前句前的 show 并切换立绘为 happy"
        );

        // 场景 B：推进到第二句，在其前方插入空行与注释后再次热重载，验证 node_id 精确回定位
        vm.dispatch(UiCommand::Advance, None);
        assert_eq!(vm.ui.dialogue.full_text, "第二句原始对白");

        std::fs::write(
            &script_path,
            r##"define y = Character("雨蔓")
image bg room = "#112233"
image bg street = "#445566"
image hero normal = "#aa4444"
image hero happy = "#44aa44"

label start:
    scene bg street
    show hero happy at left
    # 新增注释行 1
    # 新增注释行 2
    y "第一句热重载后的新对白"
    y "第二句原始对白"
    return
"##,
        )
        .unwrap();

        let rep2 = vm.reload_scripts_preserving_position().unwrap();
        assert_eq!(rep2.matched_by, "node_id");
        assert_eq!(vm.ui.dialogue.full_text, "第二句原始对白");

        // 场景 C：测试全剧对白搜索、变量修改、Jump 与舞台实时注入 API
        let hits = vm.search_dialogues("热重载后", 10);
        assert_eq!(hits.len(), 1);
        vm.dev_set_var("affinity", "42");
        assert!(vm.list_vars().iter().any(|(k, v)| k == "affinity" && v == "42"));
        assert!(vm.jump_to_label("start"));
        assert_eq!(vm.ui.dialogue.full_text, "第一句热重载后的新对白");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn reload_scripts_with_override_keeps_old_preview_on_syntax_error_and_updates_when_fixed() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_live_override_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
        let start_sks = base.join("GameScript/labels/start.sks");
        std::fs::write(
            &start_sks,
            "label start\n\"初始旧台词\"\n\"第二句台词\"\nreturn\n",
        )
        .unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load sks project");
        vm.start_new_game();
        for _ in 0..20 {
            vm.tick(0.1);
        }
        assert_eq!(vm.ui.dialogue.full_text, "初始旧台词");
        let prev_pc = vm.pc;
        let prev_ops_len = vm.ops.len();

        // 1. 内存覆写包含未闭合双引号（语法错误）：返回 Err，旧舞台与旧台词完全不被破坏
        let broken_src = "label start\n\"正在输入中的未闭合台词\n\"第二句台词\"\nreturn\n";
        let err = vm
            .reload_scripts_preserving_position_with_override(
                "./GameScript\\labels\\start.sks",
                broken_src,
            )
            .expect_err("未闭合引号应触发解析错误");
        assert!(
            !err.to_string().is_empty(),
            "语法错误应返回明确诊断信息"
        );
        assert_eq!(
            vm.ui.dialogue.full_text, "初始旧台词",
            "语法错误时必须保留旧台词预览不变"
        );
        assert_eq!(vm.pc, prev_pc, "语法错误时不得修改当前 pc");
        assert_eq!(vm.ops.len(), prev_ops_len, "语法错误时不得破坏当前 ops");

        // 2. 补齐闭合双引号并修改台词内容后再次内存热重载：返回 Ok 且舞台台词立刻更新（无需落盘）
        let fixed_src = "label start\n\"内存实时预览新台词\"\n\"第二句台词\"\nreturn\n";
        let rep = vm
            .reload_scripts_preserving_position_with_override(
                "GameScript/labels/start.sks",
                fixed_src,
            )
            .expect("修复引号后应成功内存热重载");
        assert_eq!(rep.reloaded_files, 1);
        assert_eq!(vm.ui.dialogue.full_text, "内存实时预览新台词");
        assert_eq!(vm.ui.dialogue.text, "内存实时预览新台词");

        // 磁盘原文件仍然未被改动
        let disk_src = std::fs::read_to_string(&start_sks).unwrap();
        assert!(disk_src.contains("初始旧台词"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn real_rpy_precompiled_sakibc_matches_raw_vm_if_configured() {
        let Ok(raw_root) = std::env::var("SAKI_TEST_RPY_PROJECT") else {
            return;
        };
        let rpy_root = PathBuf::from(raw_root);
        if !rpy_root.join("game/codes").is_dir() {
            return;
        }
        let base = std::env::temp_dir().join(format!(
            "saki_vm_sakibc_parity_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let saves_raw = base.join("saves_raw");
        let saves_bc = base.join("saves_bc");
        let bc_root = base.join("standalone_bc");
        std::fs::create_dir_all(&bc_root).unwrap();

        let vm_raw = GameVm::load_project(
            rpy_root.clone(),
            Box::new(LocalSaveStorage::new(saves_raw).unwrap()),
        )
        .expect("load raw rpy project");

        let game_dir = rpy_root.join("game");
        let mut rpy_files = collect_local_script_files(&game_dir);
        rpy_files.sort();
        let mut parsed = Vec::with_capacity(rpy_files.len());
        for rel in &rpy_files {
            let src = std::fs::read_to_string(game_dir.join(rel)).unwrap();
            parsed.push(parse_script_file(rel, &src).unwrap());
        }
        let (bc_bytes, stats) =
            saki_script::encode_script_bundle(&parsed, &saki_script::BytecodeOptions::default())
                .unwrap();
        assert_eq!(stats.file_count, rpy_files.len());
        std::fs::write(bc_root.join(COMPILED_SCRIPTS_ASSET_PATH), &bc_bytes).unwrap();
        std::fs::write(
            bc_root.join("project.json"),
            r#"{"name":"DemoRpy","display_name":"DemoRpy","engine":"saki_engine2","start_label":"start"}"#,
        )
        .unwrap();

        let vm_bc = GameVm::load_standalone(
            bc_root.clone(),
            Box::new(LocalSaveStorage::new(saves_bc).unwrap()),
        )
        .expect("load standalone scripts.sakibc");

        assert!(vm_bc.assets.exists(COMPILED_SCRIPTS_ASSET_PATH));
        assert!(!vm_bc.assets.list_files().iter().any(|f| f.ends_with(".rpy")));
        assert_eq!(vm_bc.ops.len(), vm_raw.ops.len());
        assert_eq!(vm_bc.labels, vm_raw.labels);
        assert_eq!(vm_bc.node_id_to_pc, vm_raw.node_id_to_pc);
        assert_eq!(vm_bc.file_line_to_pc, vm_raw.file_line_to_pc);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_nvl2_expected_lines_and_coherent_editor_jump() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_nvl2_jump_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("game/codes")).unwrap();
        std::fs::write(
            base.join("project.json"),
            r#"{"name":"Nvl2Demo","display_name":"NVL2 测试","start_label":"start"}"#,
        )
        .unwrap();
        std::fs::write(
            base.join("game/codes/story.rpy"),
            r#"label start:
    with squint
    "我眯起眼睛看向窗外。"
    nvl2
    "欢迎来到测试广播节目。"
    "我是今天的主持人。"
    nvl2 end
    "回到普通对白模式。"
    return
"#,
        )
        .unwrap();
        let tmp_saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(tmp_saves).unwrap()),
        )
        .expect("load nvl2 test project");

        // 1. 跳转到第 2 行 `with squint`，自动落到第 3 行并处于 Entering 入场过渡
        assert!(vm.jump_to_file_line("codes/story.rpy", 2));
        assert!(vm.ui.dialogue.full_text.contains("我眯起眼睛"));
        let sq = vm
            .scene
            .squint_overlay
            .as_ref()
            .expect("应触发 squint 遮罩");
        assert_eq!(sq.phase, saki_scene::SquintPhase::Entering);
        assert_eq!(sq.dialogues_remaining, 0);

        // 2. 推进到下一句（第 5 行 nvl2 第 1 句）：squint 进入 Exiting，且预扫描出整块 2 句
        vm.tick(0.5);
        vm.dispatch(UiCommand::Advance, None);
        if vm.ui.dialogue.nvl_mode.is_none() {
            vm.dispatch(UiCommand::Advance, None);
        }
        assert_eq!(vm.ui.dialogue.nvl_mode.as_deref(), Some("nvl2"));
        assert_eq!(vm.ui.dialogue.nvl_entries.len(), 1);
        assert_eq!(vm.ui.dialogue.nvl_expected_line_count, 2);
        assert_eq!(vm.ui.dialogue.nvl_expected_lines.len(), 2);
        assert_eq!(
            vm.scene.squint_overlay.as_ref().map(|s| s.phase),
            Some(saki_scene::SquintPhase::Exiting)
        );

        // 3. 编辑器直接跳到第 6 行（nvl2 第 2 句）：完整重建第 1 + 第 2 句
        assert!(vm.jump_to_file_line("codes/story.rpy", 6));
        assert_eq!(vm.ui.dialogue.nvl_mode.as_deref(), Some("nvl2"));
        assert_eq!(vm.ui.dialogue.nvl_entries.len(), 2);
        assert_eq!(vm.ui.dialogue.nvl_expected_line_count, 2);

        // 4. 反复跳转第 5 -> 6 -> 8（跳过 nvl2 end）：第 8 行必须是干净的 ADV
        assert!(vm.jump_to_file_line("codes/story.rpy", 5));
        assert_eq!(vm.ui.dialogue.nvl_entries.len(), 1);
        assert!(vm.jump_to_file_line("codes/story.rpy", 8));
        assert_eq!(vm.ui.dialogue.nvl_mode, None);
        assert!(vm.ui.dialogue.nvl_entries.is_empty());
        assert!(vm.ui.dialogue.full_text.contains("普通对白模式"));
        assert!(vm.ui.dialogue.can_rollback);

        // 5. 从第 8 行回退：连贯回到第 6 行 nvl2（完整 2 条）
        vm.dispatch(UiCommand::Rollback, None);
        assert_eq!(vm.ui.dialogue.nvl_mode.as_deref(), Some("nvl2"));
        assert_eq!(vm.ui.dialogue.nvl_entries.len(), 2);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ui_sounds_and_studio_splash_lifecycle() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_splash_sfx_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("game/codes")).unwrap();
        std::fs::create_dir_all(base.join("game/assets/audio")).unwrap();
        std::fs::create_dir_all(base.join("game/assets/images")).unwrap();

        // 生成最小合法 WAV 字节（PCM 16bit mono 44100Hz 0.05s）
        let mut wav = Vec::new();
        let num_samples: u32 = 2205;
        let data_size = num_samples * 2;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_size).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&44100u32.to_le_bytes());
        wav.extend_from_slice(&(44100u32 * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_size.to_le_bytes());
        wav.resize(wav.len() + data_size as usize, 0);

        for name in [
            "ui_button.wav",
            "ui_hover.wav",
            "ui_switch.wav",
            "ui_slider.wav",
            "main_menu.wav",
        ] {
            std::fs::write(base.join("game/assets/audio").join(name), &wav).unwrap();
        }
        std::fs::write(base.join("game/assets/images/studio_logo.png"), b"logo").unwrap();
        std::fs::write(
            base.join("game/saki.config.json"),
            r#"{
                "splash": {
                    "logo": "assets/images/studio_logo.png",
                    "show_secs": 3.0,
                    "fade_secs": 0.7,
                    "leave_secs": 0.5,
                    "skip_double_click": true
                },
                "audio": {
                    "main_menu_bgm": "assets/audio/main_menu.wav"
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            base.join("game/codes/start.rpy"),
            "label start:\n    \"开场对白\"\n    return\n",
        )
        .unwrap();

        let tmp_saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(tmp_saves.clone()).unwrap()),
        )
        .expect("load splash project");

        // 1. 4 个通用约定 UI 音效全部被探测
        assert_eq!(vm.ui_sound_path(UiSoundKind::Button), Some("assets/audio/ui_button.wav"));
        assert_eq!(vm.ui_sound_path(UiSoundKind::Hover), Some("assets/audio/ui_hover.wav"));
        assert_eq!(vm.ui_sound_path(UiSoundKind::Switch), Some("assets/audio/ui_switch.wav"));
        assert_eq!(vm.ui_sound_path(UiSoundKind::Slider), Some("assets/audio/ui_slider.wav"));
        assert!(vm.play_ui_sound(UiSoundKind::Button));

        // 2. 开场 Studio Logo 状态机：Showing (2.3s) -> FadingOut (0.7s) -> Leaving (0.5s) -> None
        assert_eq!(vm.main_menu_bgm_path(), Some("assets/audio/main_menu.wav"));
        let sp0 = vm.ui.splash.as_ref().expect("应启用配置的开场 Logo");
        assert_eq!(sp0.logo_path, "assets/images/studio_logo.png");
        assert_eq!(sp0.phase, SplashPhase::Showing);
        assert!(vm.ui.is_splash_blocking());
        assert!(!vm.is_main_menu_bgm_active());

        for _ in 0..8 {
            vm.tick(0.1);
        }
        assert_eq!(vm.ui.splash.as_ref().unwrap().phase, SplashPhase::Showing);
        assert!(vm.ui.splash.as_ref().unwrap().logo_alpha > 0.99);

        for _ in 0..16 {
            vm.tick(0.1);
        }
        assert_eq!(vm.ui.splash.as_ref().unwrap().phase, SplashPhase::FadingOut);
        assert!(!vm.is_main_menu_bgm_active());

        for _ in 0..8 {
            vm.tick(0.1);
        }
        assert_eq!(vm.ui.splash.as_ref().unwrap().phase, SplashPhase::Leaving);
        assert!(!vm.ui.is_splash_blocking());
        assert!(vm.is_main_menu_bgm_active());

        for _ in 0..6 {
            vm.tick(0.1);
        }
        assert!(vm.ui.splash.is_none());

        // 3. 游戏中与主菜单请求切换图形后端确认弹窗验证
        vm.dispatch(UiCommand::StartGame, None);
        assert!(!vm.is_main_menu_bgm_active());
        vm.dispatch(
            UiCommand::RequestGraphicsBackend(GraphicsBackendChoice::Vulkan),
            None,
        );
        let in_game_modal = vm.ui.confirm.as_ref().expect("游戏中切换后端应弹出确认弹窗");
        assert!(in_game_modal.message.contains("Vulkan"));
        assert!(in_game_modal.message.contains("未保存的进度将会丢失"));
        vm.dispatch(UiCommand::ConfirmCancel, None);
        vm.dispatch(UiCommand::ReturnToTitle, None);
        assert!(vm.is_main_menu_bgm_active());

        vm.dispatch(
            UiCommand::RequestGraphicsBackend(GraphicsBackendChoice::Dx12),
            None,
        );
        vm.dispatch(UiCommand::ConfirmAccept, None);
        assert_eq!(vm.ui.settings.graphics_backend, GraphicsBackendChoice::Dx12);
        assert!(
            vm.take_events()
                .contains(&UiEvent::RequestBackendSwitch(GraphicsBackendChoice::Dx12))
        );

        // 4. 测试双击跳过：0.5s 时跳过，300ms 快速淡出 + 500ms 揭幕
        let mut vm2 = GameVm::load_project(
            base.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(tmp_saves).unwrap()),
        )
        .expect("reload splash project");
        for _ in 0..5 {
            vm2.tick(0.1);
        }
        vm2.dispatch(UiCommand::SkipSplash, None);
        assert_eq!(vm2.ui.splash.as_ref().unwrap().phase, SplashPhase::FadingOut);
        for _ in 0..4 {
            vm2.tick(0.1);
        }
        assert_eq!(vm2.ui.splash.as_ref().unwrap().phase, SplashPhase::Leaving);
        for _ in 0..6 {
            vm2.tick(0.1);
        }
        assert!(vm2.ui.splash.is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pixel_pip_startup_and_return_to_main_menu_gate_main_menu_bgm() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_pixel_pip_loading_bgm_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("game/codes")).unwrap();
        std::fs::create_dir_all(base.join("game/assets/audio")).unwrap();

        let wav = {
            let sr: u32 = 8000;
            let num_samples: u32 = 800;
            let data_size = num_samples * 2;
            let mut b = Vec::with_capacity(44 + data_size as usize);
            b.extend_from_slice(b"RIFF");
            b.extend_from_slice(&(36 + data_size).to_le_bytes());
            b.extend_from_slice(b"WAVEfmt ");
            b.extend_from_slice(&16u32.to_le_bytes());
            b.extend_from_slice(&1u16.to_le_bytes());
            b.extend_from_slice(&1u16.to_le_bytes());
            b.extend_from_slice(&sr.to_le_bytes());
            b.extend_from_slice(&(sr * 2).to_le_bytes());
            b.extend_from_slice(&2u16.to_le_bytes());
            b.extend_from_slice(&16u16.to_le_bytes());
            b.extend_from_slice(b"data");
            b.extend_from_slice(&data_size.to_le_bytes());
            b.resize(44 + data_size as usize, 0);
            b
        };
        std::fs::write(base.join("game/assets/audio/main_menu.wav"), &wav).unwrap();
        std::fs::write(
            base.join("game/saki.config.json"),
            r#"{
                "ui_profile": "pixel_pip",
                "splash": { "enabled": false },
                "audio": {
                    "main_menu_bgm": "assets/audio/main_menu.wav"
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            base.join("game/codes/start.rpy"),
            "label start:\n    \"开场对白\"\n    return\n",
        )
        .unwrap();

        let tmp_saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(tmp_saves).unwrap()),
        )
        .expect("load pixel_pip project");

        // 1. 冷启动进入 pixel_pip 开头加载页：默认阻塞主菜单 BGM，即使持续 tick 也不抢跑
        assert_eq!(vm.main_menu_bgm_path(), Some("assets/audio/main_menu.wav"));
        assert!(vm.is_external_loading_blocking());
        assert!(!vm.is_main_menu_bgm_active());
        for _ in 0..10 {
            vm.tick(0.1);
            assert!(!vm.is_main_menu_bgm_active());
        }

        // 2. 启动加载页释放瞬间解除阻塞，主菜单 BGM 立刻起播
        vm.set_external_loading_blocking(false);
        assert!(!vm.is_external_loading_blocking());
        assert!(vm.is_main_menu_bgm_active());

        // 3. 进入 NewGame 加载页期间再次阻塞主菜单 BGM，主菜单音乐立刻停播
        vm.set_external_loading_blocking(true);
        assert!(!vm.is_main_menu_bgm_active());

        // 4. 开始游戏后从局内返回主菜单：重新激活外部加载阻塞，避免返回加载页期间提前播歌
        vm.dispatch(UiCommand::StartGame, None);
        assert!(vm.ui.in_game);
        vm.set_external_loading_blocking(false);
        vm.dispatch(UiCommand::ReturnToTitle, None);
        assert!(!vm.ui.in_game);
        assert!(vm.is_external_loading_blocking());
        assert!(!vm.is_main_menu_bgm_active());
        for _ in 0..5 {
            vm.tick(0.1);
            assert!(!vm.is_main_menu_bgm_active());
        }

        // 5. 返回主菜单加载页释放后再次同步起播
        vm.set_external_loading_blocking(false);
        assert!(vm.is_main_menu_bgm_active());

        let _ = std::fs::remove_dir_all(&base);
    }


    #[test]
    fn mixed_rpy_and_sks_e2e_features() {
        let base = std::env::temp_dir().join(format!("saki_vm_mixed_e2e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let game = base.join("game");
        let codes = game.join("codes");
        let bg_dir = game.join("images/backgrounds");
        let ch_dir = game.join("images/characters");
        std::fs::create_dir_all(&codes).unwrap();
        std::fs::create_dir_all(&bg_dir).unwrap();
        std::fs::create_dir_all(&ch_dir).unwrap();

        // 1x1 最小合法 PNG 占位图
        const MIN_PNG: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 255,
            255, 63, 0, 5, 254, 2, 254, 167, 53, 129, 132, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ];
        std::fs::write(bg_dir.join("school.png"), MIN_PNG).unwrap();
        std::fs::write(ch_dir.join("hero-pose1-happy.png"), MIN_PNG).unwrap();
        std::fs::write(ch_dir.join("hero-pose1-sad.png"), MIN_PNG).unwrap();
        std::fs::write(ch_dir.join("hero-pose1--mask.png"), MIN_PNG).unwrap();
        std::fs::write(ch_dir.join("alice-pose1-normal.png"), MIN_PNG).unwrap();
        std::fs::write(ch_dir.join("bob-pose1-normal.png"), MIN_PNG).unwrap();

        std::fs::write(
            base.join("project.json"),
            r#"{"name":"MixedTest","display_name":"混合脚本测试","engine":"saki_engine2","start_label":"start"}"#,
        )
        .unwrap();

        // configs/*.sks（自动识别）
        let cfg_dir = game.join("configs");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("configs.sks"),
            "script_default_language = zhs\n",
        )
        .unwrap();
        std::fs::write(
            cfg_dir.join("characters.sks"),
            r#"
hero : "/zhs 勇者/ /en Hero/ /jp 勇者/" : hero at auto_pose
alice : "爱丽丝" : alice at auto_pose
bob : "鲍勃" : bob at auto_pose
"#,
        )
        .unwrap();
        std::fs::write(
            cfg_dir.join("poses.sks"),
            "auto_pose: scale=0.8 xcenter=0.5 ycenter=1.0 anchor=auto\n",
        )
        .unwrap();

        // RPY 入口：跳入 SKS，再由 SKS 跳回 RPY
        std::fs::write(
            codes.join("01_entry.rpy"),
            r#"
label start:
    "来自 RPY 的开场对白"
    jump sks_part

label rpy_end:
    "成功从 SKS 跳回 RPY！"
    return
"#,
        )
        .unwrap();

        // SKS 段落：测试未声明变量条件跳转、两层差分保留/清除、anchor=auto 多人分布、时序差分、富文本 [w=]/[pass]/[size=]、多语言、成就
        std::fs::write(
            codes.join("02_story.sks"),
            r#"
label sks_part
jump bad_branch if unseen_flag true
jump good_branch if unseen_flag false

label bad_branch
"不应进入此分支"

label good_branch
scene school
achievement unlock ach_first
show hero pose1 happy mask
show hero sad
show alice pose1 normal
show bob pose1 normal
hero [happy,0.2,sad] "/zhs 你好[w=0.25][pass]瞬显[/pass][size=1.5]大字[/size]/ /en Hello[size=1.5]Big[/size]/"
show hero --none
nvlm
"影院字幕测试"
endnvlm
jump rpy_end
"#,
        )
        .unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load mixed project");
        vm.ui.settings.text_cps = 40.0;
        vm.start_new_game();

        // 1. RPY 开场
        assert_eq!(vm.ui.dialogue.full_text, "来自 RPY 的开场对白");
        vm.dispatch(UiCommand::Advance, None); // reveal
        vm.dispatch(UiCommand::Advance, None); // jump sks_part -> good_branch -> hero say

        // 2. 验证成就已解锁、条件跳转命中 good_branch、3 角色 anchor=auto 分布 (0.2 / 0.5 / 0.8)
        assert!(vm.platform.is_achievement_unlocked("ach_first"));
        assert_eq!(
            vm.persistent.data.get("achievement.ach_first"),
            Some(&Value::Bool(true))
        );
        let master = vm.scene.layers.get("master").unwrap();
        let chars: Vec<_> = master.iter().filter(|o| !o.is_scene_bg).collect();
        assert_eq!(chars.len(), 3, "应同时存在 3 名自动站位角色");
        assert!((chars[0].transform.xpos.resolve(1280.0) / 1280.0 - 0.2).abs() < 0.01);
        assert!((chars[1].transform.xpos.resolve(1280.0) / 1280.0 - 0.5).abs() < 0.01);
        assert!((chars[2].transform.xpos.resolve(1280.0) / 1280.0 - 0.8).abs() < 0.01);
        assert_eq!(chars[0].transform.viewport_height_scale, Some(0.8));

        // 3. 验证两层差分保留（show hero pose1 happy mask -> show hero sad -> timed start happy 均保留 --mask）
        assert!(
            chars[0]
                .sks_expression
                .as_deref()
                .is_some_and(|e| e.contains("happy") && e.contains("--mask")),
            "应保留第二层 --mask，实际: {:?}",
            chars[0].sks_expression
        );

        // 4. 验证 [w=0.25] 停顿、[pass] 瞬显与 [size=1.5] 富文本保留
        assert_eq!(vm.ui.dialogue.speaker, "勇者");
        assert_eq!(vm.ui.dialogue.full_text, "你好瞬显大字");
        assert!(vm.ui.dialogue.rich_text.contains("[size=1.500]大字[/size]"));
        vm.tick(0.06); // 前 2 字 ("你好") 命中 [w=0.25]
        assert_eq!(vm.ui.dialogue.visible_chars, 2);
        vm.tick(0.10); // 仍在 0.25s 停顿期内，不应继续推进
        assert_eq!(vm.ui.dialogue.visible_chars, 2);
        // 同时测试时序差分 [happy,0.2,sad]：累计再推进 0.18s（总计 0.28s > 0.25s）后应自动切换为 sad 并结束停顿
        vm.tick(0.09);
        vm.tick(0.09);
        let hero_after = vm
            .scene
            .layers
            .get("master")
            .unwrap()
            .iter()
            .find(|o| o.tag == "hero")
            .unwrap();
        assert!(
            hero_after
                .sks_expression
                .as_deref()
                .is_some_and(|e| e.contains("sad")),
            "时序差分应在 0.2s 后切换为 sad，实际: {:?}",
            hero_after.sks_expression
        );
        // 停顿结束后：[pass]瞬显[/pass] 应一次性跳过整个瞬显区间
        assert!(
            vm.ui.dialogue.visible_chars >= 4,
            "[pass] 区间应瞬间显现，当前 visible_chars={}",
            vm.ui.dialogue.visible_chars
        );

        // 5. 实时切换语言到 en，当前句与说话人立即刷新
        vm.dispatch(UiCommand::SetScriptLanguage("en".into()), None);
        assert_eq!(vm.ui.dialogue.speaker, "Hero");
        assert_eq!(vm.ui.dialogue.full_text, "HelloBig");
        assert!(vm.ui.dialogue.rich_text.contains("[size=1.500]Big[/size]"));

        // 6. 推进到下一句：验证 `--none` 清除了第二层差分，并进入 nvlm 影院字幕模式
        vm.dispatch(UiCommand::Advance, None); // reveal if not done
        if vm.ui.dialogue.full_text == "HelloBig" {
            vm.dispatch(UiCommand::Advance, None);
        }
        assert_eq!(vm.ui.dialogue.nvl_mode.as_deref(), Some("nvlm"));
        assert_eq!(vm.ui.dialogue.full_text, "影院字幕测试");
        let hero_cleared = vm
            .scene
            .layers
            .get("master")
            .unwrap()
            .iter()
            .find(|o| o.tag == "hero")
            .unwrap();
        assert!(
            !hero_cleared
                .sks_expression
                .as_deref()
                .unwrap_or_default()
                .contains("mask"),
            "--none 应清除第二层 mask 差分，实际: {:?}",
            hero_cleared.sks_expression
        );

        // 7. 推进跳回 RPY 结尾
        vm.dispatch(UiCommand::Advance, None); // reveal
        vm.dispatch(UiCommand::Advance, None); // endnvlm -> jump rpy_end
        assert_eq!(vm.ui.dialogue.nvl_mode, None);
        assert_eq!(vm.ui.dialogue.full_text, "成功从 SKS 跳回 RPY！");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn real_sks_project_full_load_walkthrough_and_sakibc_parity() {
        let Ok(raw_root) = std::env::var("SAKI_TEST_SKS_PROJECT") else {
            return;
        };
        let sks_root = PathBuf::from(raw_root);
        if !sks_root.is_dir() {
            return;
        }
        let base = std::env::temp_dir().join(format!(
            "saki_vm_sks_parity_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let saves_raw = base.join("saves_raw");
        let saves_bc = base.join("saves_bc");
        let bc_root = base.join("standalone_bc");
        std::fs::create_dir_all(&bc_root).unwrap();

        let mut vm_raw = GameVm::load_project(
            sks_root,
            Box::new(LocalSaveStorage::new(saves_raw).unwrap()),
        )
        .expect("load real SKS project");

        assert!(vm_raw.labels.contains_key("start"));
        assert!(!vm_raw.catalog.sks_characters.is_empty());

        let game_dir = vm_raw.project_meta.game_dir.clone();
        let mut sks_files = collect_local_script_files(&game_dir);
        sks_files.sort();
        let mut parsed = Vec::with_capacity(sks_files.len());
        for rel in &sks_files {
            let src = std::fs::read_to_string(game_dir.join(rel)).unwrap();
            parsed.push(parse_script_file(rel, &src).unwrap());
        }
        let (bc_bytes, stats) =
            saki_script::encode_script_bundle(&parsed, &saki_script::BytecodeOptions::default())
                .unwrap();
        assert_eq!(stats.file_count, sks_files.len());
        std::fs::write(bc_root.join(COMPILED_SCRIPTS_ASSET_PATH), &bc_bytes).unwrap();
        std::fs::write(
            bc_root.join("project.json"),
            r#"{"name":"DemoSks","display_name":"DemoSks","engine":"saki_engine2","start_label":"start"}"#,
        )
        .unwrap();

        let mut vm_bc = GameVm::load_standalone(
            bc_root,
            Box::new(LocalSaveStorage::new(saves_bc).unwrap()),
        )
        .expect("load SKS from scripts.sakibc");
        assert_eq!(vm_bc.labels.len(), vm_raw.labels.len());
        assert_eq!(vm_bc.op_count(), vm_raw.op_count());

        vm_raw.start_new_game();
        vm_bc.start_new_game();
        for _ in 0..40 {
            if !vm_raw.ui.in_game || !vm_bc.ui.in_game {
                break;
            }
            while vm_raw.waiting_transition || vm_raw.pause_timer.is_some() {
                vm_raw.tick(1.0);
                vm_raw.dispatch(UiCommand::Advance, None);
            }
            while vm_bc.waiting_transition || vm_bc.pause_timer.is_some() {
                vm_bc.tick(1.0);
                vm_bc.dispatch(UiCommand::Advance, None);
            }
            if !vm_raw.ui.choices.is_empty() {
                vm_raw.dispatch(UiCommand::Choose(0), None);
                vm_bc.dispatch(UiCommand::Choose(0), None);
                continue;
            }
            assert_eq!(vm_bc.ui.dialogue.speaker, vm_raw.ui.dialogue.speaker);
            assert_eq!(vm_bc.ui.dialogue.full_text, vm_raw.ui.dialogue.full_text);
            vm_raw.dispatch(UiCommand::Advance, None);
            vm_bc.dispatch(UiCommand::Advance, None);
        }

        let _ = std::fs::remove_dir_all(&base);
    }


    #[test]
    fn sks_project_unlocks_theme_and_probes_main_menu_bgm() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_theme_bgm_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(base.join("Assets/music")).unwrap();
        std::fs::write(
            base.join("GameScript/labels/start.sks"),
            "label start\n\"hello\"\nreturn\n",
        )
        .unwrap();
        std::fs::write(base.join("Assets/music/main_menu.mp3"), b"dummy").unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load sks project");

        assert!(
            vm.ui.main_menu_theme_unlocked,
            "未配置解锁门控的项目默认应解锁主菜单昼夜切换"
        );
        assert!(vm.ui.main_menu_theme_light, "未配置解锁门控的项目默认应为浅色主题");
        assert!(
            vm.main_menu_bgm_path()
                .is_some_and(|p| p.to_ascii_lowercase().ends_with("music/main_menu.mp3")),
            "应探测到通用约定 music/main_menu.mp3，实际={:?}",
            vm.main_menu_bgm_path()
        );

        vm.dispatch(UiCommand::ToggleMainMenuTheme, None);
        assert!(!vm.ui.main_menu_theme_light, "切换后应变为深色主题");
        vm.dispatch(UiCommand::ToggleMainMenuTheme, None);
        assert!(vm.ui.main_menu_theme_light, "再次切换应回到浅色主题");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sks_save_16_slots_settings_bindings_binary_id_and_toast_clear() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_sks_bindings_16slots_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
        std::fs::write(
            base.join("saki.config.json"),
            r#"{
                "dialogue_speaker_styles": {
                    "admin_char": { "binary_tag": "admin", "use_default_arrow": true },
                    "err_char": { "binary_tag": "error", "use_default_arrow": true }
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            base.join("GameScript/labels/start.sks"),
            "label start\n\"旁白句子\"\nreturn\n",
        )
        .unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load sks project");

        // 1. `.sks` 项目默认 24 槽位 + 对应标题与提示
        assert!(vm.ui.is_sks_project);
        assert_eq!(vm.ui.save_slots.len(), 24);
        vm.show_toast("残留提示");
        assert!(vm.ui.toast.is_some());
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Save), None);
        assert!(vm.ui.toast.is_none(), "打开新浮层屏应清空残留 toast");
        assert_eq!(vm.ui.resolve_string("save.mode_title"), "保存进度");
        assert_eq!(
            vm.ui.resolve_string("save.footer_hint"),
            "选择一个栏位以覆盖进度"
        );
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Load), None);
        assert_eq!(vm.ui.resolve_string("save.mode_title"), "读取进度");
        assert_eq!(
            vm.ui.resolve_string("save.footer_hint"),
            "选择一个栏位以读取进度"
        );

        // 2. 默认 RPY UiState 保持原 6 槽位和原版文案兼容
        let mut rpy_state = UiState::default();
        rpy_state.screen = ActiveScreen::Save;
        assert_eq!(rpy_state.resolve_string("save.mode_title"), "存档");
        rpy_state.screen = ActiveScreen::Load;
        assert_eq!(rpy_state.resolve_string("save.mode_title"), "读档");

        // 3. 白名单与设置命令：dialog_opacity / punctuation_pause / history.count_label
        for path in [
            "settings.dialog_opacity",
            "settings.dialog_opacity_label",
            "settings.punctuation_pause",
            "save.footer_hint",
            "history.count_label",
            "dialogue.binary_id",
        ] {
            assert!(
                UiState::is_valid_bind_path(path),
                "白名单应包含绑定路径: {path}"
            );
        }
        assert_eq!(
            parse_ui_action("set_dialog_opacity:0.65"),
            Some(UiCommand::SetDialogOpacity(0.65))
        );
        assert_eq!(
            parse_ui_action("set_punctuation_pause:false"),
            Some(UiCommand::SetPunctuationPause(false))
        );
        assert!((vm.ui.settings.dialog_opacity - 0.9).abs() < 1e-4);
        assert_eq!(
            vm.ui.resolve_string("settings.dialog_opacity_label"),
            "当前透明度: 90%"
        );
        assert!(vm.ui.resolve_bool("settings.punctuation_pause"));
        vm.dispatch(UiCommand::SetDialogOpacity(0.65), None);
        vm.dispatch(UiCommand::SetPunctuationPause(false), None);
        assert!((vm.ui.resolve_f32("settings.dialog_opacity") - 0.5).abs() < 1e-4);
        assert_eq!(
            vm.ui.resolve_string("settings.dialog_opacity_label"),
            "当前透明度: 65%"
        );
        assert!(!vm.ui.resolve_bool("settings.punctuation_pause"));

        // 4. 短时间戳 & 带说话人存档摘要
        let ts = save::now_timestamp_string();
        assert_eq!(ts.len(), 11, "短格式时间戳应为 MM-DD HH:MM，实际={ts}");
        assert_eq!(save::format_save_excerpt("同伴", "额。"), "【同伴】「额。」");
        assert_eq!(save::format_save_excerpt("", "旁白"), "旁白");

        // 5. dialogue.binary_id 支持默认规则与 dialogue_speaker_styles 自定义配置
        let encode = |tag: &str| -> String {
            tag.as_bytes()
                .iter()
                .flat_map(|b| {
                    format!("{b:08b}")
                        .chars()
                        .map(|c| if c == '1' { '-' } else { '\\' })
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        vm.ui.dialogue.speaker_id.clear();
        vm.ui.dialogue.speaker.clear();
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("system"));

        vm.ui.dialogue.speaker_id = "admin_char".into();
        vm.ui.dialogue.speaker = "管理员".into();
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("admin"));

        vm.ui.dialogue.speaker_id = "err_char".into();
        vm.ui.dialogue.speaker = "异常体".into();
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("error"));

        vm.ui.dialogue.speaker_id = "heroine".into();
        vm.ui.dialogue.speaker = "主角".into();
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("ai"));

        // 6. history.count_label
        vm.ui.history.push(HistoryEntry {
            index: 0,
            speaker: "主角".into(),
            text: "你好".into(),
            voice: None,
            can_jump: true,
            time_label: "刚刚".into(),
        });
        assert_eq!(vm.ui.resolve_string("history.count_label"), "1 段记录");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn wave1a_bug6_bug7_bug9_and_settings_end_to_end() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_wave1a_e2e_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/backgrounds")).unwrap();
        std::fs::create_dir_all(base.join("Assets/gui")).unwrap();
        std::fs::write(base.join("Assets/images/backgrounds/chapter0.webp"), b"bg").unwrap();
        std::fs::write(base.join("Assets/gui/title.webp"), b"title").unwrap();
        std::fs::write(
            base.join("GameScript/configs/characters.sks"),
            "x \"主角\" heroine\n",
        )
        .unwrap();
        std::fs::write(
            base.join("GameScript/labels/start.sks"),
            r#"label start
api canvas.play id=demo.wait_canvas duration=0.25 wait=true clear=true
scene [chapter0,title:bottom=0.0 left=0.0 zoom=0.3] timer 5.0 fx blur
nvlm
x "第一句[size=1.4]大字[/size]"
x "第二句继续累积"
endnvlm
"恢复普通对话"
return
"#,
        )
        .unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves.clone()).unwrap()),
        )
        .expect("load wave1a test project");

        // === BUG 6: api canvas.play 阻塞开场画布 + UiState::script_canvas ===
        vm.dispatch(UiCommand::StartGame, None);
        assert!(vm.is_waiting_canvas(), "wait=true 的 canvas.play 必须阻塞 VM");
        let cv = vm
            .ui
            .script_canvas
            .as_ref()
            .expect("UiState 应暴露 script_canvas");
        assert_eq!(cv.id, "demo.wait_canvas");
        assert!((cv.duration - 0.25).abs() < 1e-4);

        // 推进 0.1s 仍在播放中，progress 正常增长
        vm.tick(0.1);
        assert!(vm.is_waiting_canvas());
        assert!(vm.ui.script_canvas.as_ref().unwrap().progress > 0.3);

        // 推进到 0.3s 完成并自动清除画布，自动进入下一条 scene timer 5.0 fx blur
        vm.tick(0.1);
        vm.tick(0.1);
        assert!(!vm.is_waiting_canvas());
        assert!(vm.ui.script_canvas.is_none());

        // === BUG 7: scene [chapter0,title:bottom=0.0 left=0.0 zoom=0.3] timer 5.0 fx blur ===
        assert!(vm.has_active_pause(), "timer 5.0 应处于暂停等待");
        assert!(
            vm.scene.scene_filter.is_some(),
            "fx blur 必须在 timer 暂停期间立即生效，不能滞后为 0 帧"
        );
        let bg_objs = &vm.scene.layers["master"];
        assert_eq!(bg_objs.len(), 2);
        match &bg_objs[1].layers[0].source {
            LayerSource::Image(p) => {
                assert!(p.ends_with("gui/title.webp"), "实际路径={p}");
                assert!(vm.assets.exists(p), "解析路径应真实存在: {p}");
            }
            other => panic!("expected Image layer, got {other:?}"),
        }
        assert!(!bg_objs[1].layers[0].fit_to_viewport);
        assert!((bg_objs[1].transform.zoom - 0.3).abs() < 1e-4);

        // 点击跳过 5.0s timer，进入 nvlm 累积模式
        vm.dispatch(UiCommand::Advance, None);
        assert_eq!(vm.ui.dialogue.nvl_mode.as_deref(), Some("nvlm"));
        assert_eq!(vm.ui.dialogue.nvl_entries.len(), 1);
        assert_eq!(vm.ui.dialogue.nvl_entries[0].speaker_id, "x");
        assert!(
            vm.ui.dialogue.nvl_entries[0]
                .rich_text
                .contains("[size=1.400]大字[/size]"),
            "NvlEntry 应保留富文本标记，实际={}",
            vm.ui.dialogue.nvl_entries[0].rich_text
        );

        // 推进到 nvlm 第二句：必须累积为 2 条而非清空
        vm.dispatch(UiCommand::Advance, None); // reveal
        vm.dispatch(UiCommand::Advance, None); // next line
        assert_eq!(vm.ui.dialogue.nvl_mode.as_deref(), Some("nvlm"));
        assert_eq!(
            vm.ui.dialogue.nvl_entries.len(),
            2,
            "nvlm 必须逐句累积，仅 endnvlm 清空"
        );
        assert_eq!(vm.ui.dialogue.nvl_entries[1].text, "第二句继续累积");

        // === BUG 9: 存档锁定 / 禁覆盖 / 4向换位 / 删除确认 / 旧 custom 兼容 ===
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Save), None);
        vm.dispatch(UiCommand::ClickSaveSlot("1-1".into()), None);
        assert!(vm.ui.save_slots[0].exists);
        assert!(vm.ui.has_continue_save);

        // 锁定 1-1 并验证缓存路径下依然保留 is_locked
        vm.dispatch(UiCommand::ToggleLockSlot("1-1".into()), None);
        assert!(vm.persistent.locked_slots.contains("1-1"));
        assert!(vm.ui.save_slots[0].is_locked);
        vm.refresh_save_slots();
        assert!(vm.ui.save_slots[0].is_locked);

        // 锁定槽位禁止覆盖、移动、删除
        vm.dispatch(UiCommand::ClickSaveSlot("1-1".into()), None);
        assert!(
            vm.ui
                .toast
                .as_ref()
                .is_some_and(|t| t.message.contains("已锁定"))
        );
        vm.dispatch(
            UiCommand::MoveSaveSlot {
                slot_id: "1-1".into(),
                dir: "right".into(),
            },
            None,
        );
        assert!(vm.ui.save_slots[0].exists && !vm.ui.save_slots[1].exists);
        vm.dispatch(UiCommand::RequestDeleteSlot("1-1".into()), None);
        assert!(vm.ui.confirm.is_none());

        // 解锁后右移到 1-2，再通过旧 custom:slot_move_down:2 下移到 1-6（4列网格）
        vm.dispatch(UiCommand::ToggleLockSlot("1-1".into()), None);
        assert!(!vm.ui.save_slots[0].is_locked);
        assert_eq!(
            parse_ui_action("move_save_slot:right:1-1"),
            Some(UiCommand::MoveSaveSlot {
                slot_id: "1-1".into(),
                dir: "right".into(),
            })
        );
        vm.dispatch(
            UiCommand::MoveSaveSlot {
                slot_id: "1-1".into(),
                dir: "right".into(),
            },
            None,
        );
        assert!(!vm.ui.save_slots[0].exists);
        assert!(vm.ui.save_slots[1].exists);

        vm.dispatch(
            UiCommand::Custom {
                action: "slot_move_down".into(),
                arg: Some("2".into()),
            },
            None,
        );
        assert!(!vm.ui.save_slots[1].exists);
        assert!(vm.ui.save_slots[5].exists, "4列网格 1-2 下移应到 1-6");

        // 删除确认弹窗 -> 确认真删 -> has_continue_save 更新为 false
        vm.dispatch(UiCommand::RequestDeleteSlot("1-6".into()), None);
        assert_eq!(vm.ui.resolve_string("custom.confirm_title"), "删除存档");
        assert_eq!(
            vm.ui.confirm.as_ref().map(|c| c.confirm_action.as_str()),
            Some("delete_slot:1-6")
        );
        vm.dispatch(UiCommand::ConfirmAccept, None);
        assert!(!vm.ui.save_slots[5].exists);
        assert!(!vm.ui.has_continue_save);

        // === BUG 2 & 3: 设置页全部下拉框、开关、角色语音滑块 ===
        for path in [
            "settings.dialogue_font",
            "settings.menu_display_mode",
            "settings.aspect_ratio",
            "settings.fast_forward_mode",
            "settings.speaker_animation",
            "settings.auto_hide_quick_menu",
            "settings.music_enabled",
            "settings.show_fps",
            "settings.file_logging",
            "settings.char_voice_heroine",
            "settings.char_voice_partner",
            "settings.char_voice_rival",
        ] {
            assert!(
                UiState::is_valid_bind_path(path),
                "白名单缺少设置绑定: {path}"
            );
        }

        vm.dispatch(parse_ui_action("set_dialogue_font:chill_jinshu").unwrap(), None);
        vm.dispatch(parse_ui_action("set_menu_display_mode:windowed").unwrap(), None);
        vm.dispatch(parse_ui_action("set_aspect_ratio:16:10").unwrap(), None);
        vm.dispatch(parse_ui_action("set_fast_forward_mode:force").unwrap(), None);
        vm.dispatch(parse_ui_action("set_speaker_animation:false").unwrap(), None);
        vm.dispatch(parse_ui_action("set_auto_hide_quick_menu:true").unwrap(), None);
        vm.dispatch(parse_ui_action("set_music_enabled:false").unwrap(), None);
        vm.dispatch(parse_ui_action("set_show_fps:true").unwrap(), None);
        vm.dispatch(parse_ui_action("set_file_logging:true").unwrap(), None);
        vm.dispatch(parse_ui_action("set_char_voice:heroine:0.65").unwrap(), None);
        vm.dispatch(parse_ui_action("set_char_voice:partner:0.5").unwrap(), None);
        vm.dispatch(parse_ui_action("set_char_voice:rival:0.25").unwrap(), None);

        assert_eq!(vm.ui.resolve_string("settings.dialogue_font"), "chill_jinshu");
        assert_eq!(vm.ui.resolve_string("settings.menu_display_mode"), "windowed");
        assert_eq!(vm.ui.resolve_string("settings.aspect_ratio"), "16:10");
        assert_eq!(vm.ui.resolve_string("settings.fast_forward_mode"), "force");
        assert!(vm.ui.settings.skip_unseen, "fast_forward_mode=force 必须同步 skip_unseen=true");
        assert!(!vm.ui.resolve_bool("settings.speaker_animation"));
        assert!(vm.ui.resolve_bool("settings.auto_hide_quick_menu"));
        assert!(!vm.ui.resolve_bool("settings.music_enabled"));
        assert!(vm.ui.resolve_bool("settings.show_fps"));
        assert!(vm.ui.resolve_bool("settings.file_logging"));
        assert!((vm.ui.resolve_f32("settings.char_voice_heroine") - 0.65).abs() < 1e-4);
        assert!((vm.ui.resolve_f32("settings.char_voice_partner") - 0.5).abs() < 1e-4);
        assert!((vm.ui.resolve_f32("settings.char_voice_rival") - 0.25).abs() < 1e-4);
        assert!((vm.ui.resolve_f32("custom.voice_heroine") - 0.65).abs() < 1e-4);
        assert!(!vm.ui.resolve_bool("custom.music_enabled"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn wave_a1_settings_persistence_reset_confirm_continue_latest_and_events() {
        let base = std::env::temp_dir().join(format!(
            "saki_wave_a1_persist_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
        std::fs::write(
            base.join("GameScript/configs/characters.sks"),
            "x : \"主角\" : heroine\nl : \"同伴\" : narrator\n",
        )
        .unwrap();
        std::fs::write(
            base.join("GameScript/labels/start.sks"),
            "label start\nx \"第一句对话\"\nl \"第二句对话\"\nreturn\n",
        )
        .unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves.clone()).unwrap()),
        )
        .expect("load project");

        // 修改全套设置项并校验即时落盘与 UiEvent::SetAspectRatio
        vm.dispatch(UiCommand::SetDialogOpacity(0.55), None);
        vm.dispatch(UiCommand::SetTextCps(110.0), None);
        vm.dispatch(UiCommand::SetPunctuationPause(false), None);
        vm.dispatch(UiCommand::SetDialogueFont("chill_jinshu".into()), None);
        vm.dispatch(UiCommand::SetMenuDisplayMode("windowed".into()), None);
        vm.dispatch(UiCommand::SetAspectRatio("16:10".into()), None);
        vm.dispatch(UiCommand::SetFullscreen(true), None);
        vm.dispatch(UiCommand::SetSpeakerAnimation(false), None);
        vm.dispatch(UiCommand::SetAutoHideQuickMenu(true), None);
        vm.dispatch(UiCommand::SetMouseParallax(false), None);
        vm.dispatch(UiCommand::SetMusicEnabled(false), None);
        vm.dispatch(
            UiCommand::SetVolume {
                channel: "music".into(),
                value: 0.33,
            },
            None,
        );
        vm.dispatch(
            UiCommand::SetVolume {
                channel: "sound".into(),
                value: 0.44,
            },
            None,
        );
        vm.dispatch(
            UiCommand::SetVolume {
                channel: "voice".into(),
                value: 0.55,
            },
            None,
        );
        vm.dispatch(
            UiCommand::SetCharVoice {
                character: "heroine".into(),
                value: 0.72,
            },
            None,
        );
        vm.dispatch(
            UiCommand::SetCharVoice {
                character: "partner".into(),
                value: 0.61,
            },
            None,
        );
        vm.dispatch(
            UiCommand::SetCharVoice {
                character: "rival".into(),
                value: 0.48,
            },
            None,
        );
        vm.dispatch(UiCommand::SetMouseWheelMode("rollback".into()), None);
        vm.dispatch(UiCommand::SetFastForwardMode("force".into()), None);
        vm.dispatch(UiCommand::SetShowFps(true), None);
        vm.dispatch(UiCommand::SetScriptLanguage("en".into()), None);

        let events = vm.take_events();
        assert!(
            events.contains(&UiEvent::SetAspectRatio("16:10".into())),
            "SetAspectRatio 必须发出 UiEvent::SetAspectRatio"
        );
        assert!(events.contains(&UiEvent::ToggleFullscreen(true)));

        // text_cps 量程 10..=200 与展示文案校验
        assert_eq!(vm.ui.resolve_string("settings.text_cps"), "当前速度: 110 字符/秒");
        assert!((vm.ui.resolve_f32("settings.text_cps") - (100.0 / 190.0)).abs() < 1e-4);

        // 重启新建 VM 实例，验证全部设置完整恢复
        drop(vm);
        let mut vm2 = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves.clone()).unwrap()),
        )
        .expect("reload project");
        assert!((vm2.ui.settings.dialog_opacity - 0.55).abs() < 1e-4);
        assert!((vm2.ui.settings.text_cps - 110.0).abs() < 1e-4);
        assert!(!vm2.ui.settings.punctuation_pause);
        assert_eq!(vm2.ui.settings.dialogue_font, "chill_jinshu");
        assert_eq!(vm2.ui.settings.menu_display_mode, "windowed");
        assert_eq!(vm2.ui.settings.aspect_ratio, "16:10");
        assert!(vm2.ui.settings.fullscreen);
        assert!(!vm2.ui.settings.speaker_animation);
        assert!(vm2.ui.settings.auto_hide_quick_menu);
        assert!(!vm2.ui.settings.mouse_parallax);
        assert!(!vm2.ui.settings.music_enabled);
        assert!((vm2.ui.settings.music_volume - 0.33).abs() < 1e-4);
        assert!((vm2.ui.settings.sound_volume - 0.44).abs() < 1e-4);
        assert!((vm2.ui.settings.voice_volume - 0.55).abs() < 1e-4);
        assert!((vm2.ui.settings.char_voice_volume("heroine") - 0.72).abs() < 1e-4);
        assert!((vm2.ui.settings.char_voice_volume("partner") - 0.61).abs() < 1e-4);
        assert!((vm2.ui.settings.char_voice_volume("rival") - 0.48).abs() < 1e-4);
        assert_eq!(vm2.ui.settings.mouse_wheel_mode, "rollback");
        assert_eq!(vm2.ui.settings.fast_forward_mode, "force");
        assert!(vm2.ui.settings.show_fps);
        assert_eq!(vm2.ui.settings.script_language, "en");

        // reset_settings 弹确认弹窗 -> ConfirmAccept 重置全部设置 + main_menu_theme_light=true + 持久化
        vm2.ui.main_menu_theme_light = false;
        let reset_cmd = parse_ui_action("reset_settings").expect("parse reset_settings");
        assert_eq!(reset_cmd, UiCommand::RequestResetSettings);
        vm2.dispatch(reset_cmd, None);
        assert_eq!(vm2.ui.resolve_string("custom.confirm_title"), "恢复默认设置");
        assert_eq!(
            vm2.ui.confirm.as_ref().map(|c| c.confirm_action.as_str()),
            Some("reset_settings_now")
        );
        vm2.dispatch(UiCommand::ConfirmAccept, None);
        assert!(vm2.ui.confirm.is_none());
        assert!(vm2.ui.main_menu_theme_light);
        assert_eq!(vm2.ui.settings.aspect_ratio, "16:9");
        assert!(vm2.ui.settings.punctuation_pause);
        assert_eq!(vm2.ui.settings.dialogue_font, "source_han_sans");

        // continue_game 按最新修改时间选取最新存档（而非字母序首档 1-1）
        vm2.dispatch(UiCommand::StartGame, None);
        vm2.dispatch(UiCommand::SaveSlot("1-1".into()), None); // 较旧：第一句对话
        std::thread::sleep(std::time::Duration::from_millis(25));
        vm2.dispatch(UiCommand::Advance, None); // reveal
        vm2.dispatch(UiCommand::Advance, None); // 第二句对话
        assert_eq!(vm2.ui.dialogue.full_text, "第二句对话");
        vm2.dispatch(UiCommand::SaveSlot("2-5".into()), None); // 更新：第二句对话
        vm2.dispatch(UiCommand::ReturnToTitle, None);
        assert_eq!(vm2.ui.screen, ActiveScreen::MainMenu);
        vm2.dispatch(UiCommand::ContinueGame, None);
        assert_eq!(vm2.ui.screen, ActiveScreen::Dialogue);
        assert_eq!(
            vm2.ui.dialogue.full_text, "第二句对话",
            "continue_game 必须读取最新修改时间的 2-5 而非字母序首档 1-1"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn wave_a1_punctuation_pause_shake_tag_use_default_arrow_and_flowchart() {
        let base = std::env::temp_dir().join(format!(
            "saki_wave_a1_gameplay_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
        std::fs::write(
            base.join("saki.config.json"),
            r#"{
                "dialogue_speaker_styles": {
                    "protag": { "use_default_arrow": true },
                    "mentor": { "use_default_arrow": true }
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            base.join("GameScript/configs/characters.sks"),
            "x : \"主角\" : heroine\nprotag : \"第一人称\" : narrator\nmentor : \"导师\" : partner\nrival : \"劲敌\" : rival1\n",
        )
        .unwrap();
        std::fs::write(
            base.join("GameScript/labels/start.sks"),
            r#"label start
"旁白，你好世界"
x "主角说话" shake_6
protag "第一人称说话"
mentor "导师说话"
rival "劲敌说话"
return

label chapter1
x "第一章开始"
return
"#,
        )
        .unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves.clone()).unwrap()),
        )
        .expect("load gameplay test project");

        // 1. 标点停顿测试
        vm.dispatch(UiCommand::SetTextCps(50.0), None); // 0.02s/字
        vm.dispatch(UiCommand::SetPunctuationPause(true), None);
        vm.dispatch(UiCommand::StartGame, None);
        assert_eq!(vm.ui.dialogue.full_text, "旁白，你好世界");
        // 旁白 -> use_default_arrow == true
        assert!(vm.ui.resolve_bool("dialogue.use_default_arrow"));
        assert!(vm.ui.resolve_bool("custom.use_default_arrow"));

        vm.tick(0.06); // 3 字："旁白，" -> 触发 0.16s 标点停顿
        assert_eq!(vm.ui.dialogue.visible_chars, 3);
        vm.tick(0.08); // 仍在停顿期内
        assert_eq!(vm.ui.dialogue.visible_chars, 3, "开启标点停顿后逗号处应停顿");
        vm.tick(0.10); // 停顿结束并推进 1 字
        assert!(vm.ui.dialogue.visible_chars > 3);

        // 2. SKS shake_6 触发对话框震动 + 各角色 use_default_arrow 验证
        let before_shake = vm.ui.dialogue.dialogue_shake_nonce;
        vm.dispatch(UiCommand::Advance, None); // reveal
        vm.dispatch(UiCommand::Advance, None); // x "主角说话" shake_6
        assert_eq!(vm.ui.dialogue.speaker, "主角");
        assert_eq!(
            vm.ui.dialogue.dialogue_shake_nonce,
            before_shake + 1,
            "shake_6 必须触发对话框震动"
        );
        assert!(
            !vm.ui.resolve_bool("dialogue.use_default_arrow"),
            "未配置覆写的角色默认使用循环箭头 (use_default_arrow=false)"
        );

        vm.dispatch(UiCommand::Advance, None);
        vm.dispatch(UiCommand::Advance, None); // protag
        assert!(vm.ui.resolve_bool("dialogue.use_default_arrow"));

        vm.dispatch(UiCommand::Advance, None);
        vm.dispatch(UiCommand::Advance, None); // mentor
        assert!(vm.ui.resolve_bool("dialogue.use_default_arrow"));

        vm.dispatch(UiCommand::Advance, None);
        vm.dispatch(UiCommand::Advance, None); // rival
        assert!(!vm.ui.resolve_bool("dialogue.use_default_arrow"));

        // text_cps == 200 视为瞬间显示
        vm.dispatch(UiCommand::SetTextCps(200.0), None);
        assert_eq!(vm.ui.resolve_string("settings.text_cps"), "当前速度: 瞬间");
        assert!((vm.ui.resolve_f32("settings.text_cps") - 1.0).abs() < 1e-4);

        // 3. Flowchart 完整打通测试
        assert!(UiState::is_valid_bind_path("flowchart.chapter"));
        assert!(UiState::is_valid_bind_path("flowchart.chapter_label"));
        assert!(UiState::is_valid_bind_path("dialogue.use_default_arrow"));
        vm.dispatch(parse_ui_action("open:flowchart").unwrap(), None);
        assert_eq!(vm.ui.screen, ActiveScreen::Flowchart);
        assert_eq!(vm.ui.return_screen, ActiveScreen::Dialogue);
        assert_eq!(vm.ui.resolve_string("flowchart.chapter"), "prologue");
        assert_eq!(vm.ui.resolve_string("flowchart.chapter_label"), "第0章");

        vm.dispatch(parse_ui_action("flowchart_chapter:chapter1").unwrap(), None);
        assert_eq!(vm.ui.resolve_string("flowchart.chapter"), "chapter1");
        assert_eq!(vm.ui.resolve_string("flowchart.chapter_label"), "第一章");
        assert_eq!(vm.ui.resolve_string("custom.flowchart_chapter"), "第一章");

        vm.dispatch(parse_ui_action("flowchart_reset_view").unwrap(), None);
        assert_eq!(vm.ui.flowchart.reset_counter, 1);

        // 通过 custom:fc_jump:chapter1 弹确认框 -> ConfirmAccept 真实跳入 chapter1
        vm.dispatch(parse_ui_action("custom:fc_jump:chapter1").unwrap(), None);
        assert_eq!(
            vm.ui.confirm.as_ref().map(|c| c.confirm_action.as_str()),
            Some("flowchart_jump_now:chapter1")
        );
        vm.dispatch(UiCommand::ConfirmAccept, None);
        assert_eq!(vm.ui.screen, ActiveScreen::Dialogue);
        assert_eq!(vm.ui.dialogue.full_text, "第一章开始");

        // 4. file_logging 真实落盘与关闭（默认必须留在 save_storage 沙箱内，绝不逃逸到下载目录）
        vm.dispatch(UiCommand::SetFileLogging(true), None);
        let log_path = vm
            .log_file_path()
            .expect("使用 LocalSaveStorage 时应返回存档目录内的日志路径");
        assert!(
            log_path.starts_with(&saves),
            "默认 GameVm 日志必须留在 save_storage 目录内，不得逃逸: {}",
            log_path.display()
        );
        assert!(log_path.is_file(), "开启 file_logging 后应创建真实日志文件");
        let log_content = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(log_content.contains("file_logging enabled"));
        vm.dispatch(UiCommand::SetFileLogging(false), None);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn generic_gallery_6_tabs_character_stage_bg_viewer_and_copyright() {
        let defaults = SettingsState::default();
        assert!((defaults.text_cps - 50.0).abs() < f32::EPSILON);
        assert_eq!(defaults.mouse_wheel_mode, "rollback");
        assert!(defaults.music_enabled);

        assert_eq!(save::format_sks_save_name("", Some("start"), ""), "--序章--");
        assert_eq!(save::format_sks_save_name("", Some("cp0_001"), ""), "--第零章--");
        assert_eq!(save::format_sks_save_name("", Some("cp1_003"), ""), "--第一章--");
        assert_eq!(save::format_save_excerpt("主角", "早上好"), "【主角】「早上好」");
        assert_eq!(save::format_save_excerpt("主角", "「早上好」"), "【主角】「早上好」");

        let base = std::env::temp_dir().join(format!(
            "saki_vm_generic_gallery_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/characters/pose")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/characters/emoji")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/backgrounds")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/cg")).unwrap();
        std::fs::create_dir_all(base.join("Assets/stickers")).unwrap();
        std::fs::create_dir_all(base.join("Assets/music")).unwrap();
        std::fs::create_dir_all(base.join("Assets/movies")).unwrap();
        std::fs::create_dir_all(base.join("Assets/voice")).unwrap();

        std::fs::write(
            base.join("project.json"),
            r#"{"name":"GalleryDemo","display_name":"鉴赏示例","start_label":"start"}"#,
        )
        .unwrap();
        std::fs::write(
            base.join("saki.config.json"),
            r#"{
                "copyright": "© 2026 Demo Studio",
                "character_pose_overlays": {
                    "heroine": [{ "poses": ["pose2"], "overlay_suffix": "hat", "y_offset": 0.025 }]
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            base.join("GameScript/configs/characters.sks"),
            "x : \"主角\" : heroine\n",
        )
        .unwrap();
        std::fs::write(
            base.join("GameScript/labels/start.sks"),
            "label start\nx \"hello\"\nreturn\n",
        )
        .unwrap();

        for rel in [
            "Assets/images/characters/pose/heroine-pose1.webp",
            "Assets/images/characters/pose/heroine-pose2.webp",
            "Assets/images/characters/pose/heroine-hat.webp",
            "Assets/images/characters/emoji/heroine-smile.webp",
            "Assets/images/backgrounds/park-asa.webp",
            "Assets/images/backgrounds/park-yoru.webp",
            "Assets/images/cg/cg_intro.webp",
            "Assets/stickers/sticker_001.gif",
            "Assets/music/theme.mp3",
            "Assets/movies/opening.mp4",
        ] {
            std::fs::write(base.join(rel), b"dummy").unwrap();
        }

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load generic gallery project");

        assert!(vm.ui.gallery.unlocked);
        assert_eq!(
            vm.ui.custom.get("main_menu_copyright").map(String::as_str),
            Some("© 2026 Demo Studio")
        );
        let cat = &vm.ui.gallery.catalog;
        assert_eq!(cat.characters.len(), 1);
        assert_eq!(cat.characters[0].outfits.len(), 2);
        assert!(cat.characters[0].outfits[1].overlay_path.is_some());
        assert_eq!(cat.stickers.len(), 1);
        assert_eq!(cat.cgs.len(), 1);
        assert_eq!(cat.backgrounds.len(), 1);
        assert_eq!(cat.backgrounds[0].variants.len(), 2);
        assert_eq!(cat.music.len(), 1);
        assert_eq!(cat.films.len(), 1);

        // 切换 6 个页签，验证无商业残留文案
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Gallery), None);
        for tab in ["characters", "stickers", "cgs", "backgrounds", "music", "films"] {
            vm.dispatch(UiCommand::GallerySetTab(tab.into()), None);
            let hint = vm.ui.resolve_string("gallery.footer_hint");
            assert!(!hint.is_empty());
        }

        // 立绘姿势叠加帽层、场景背景、模糊与缩放重置
        vm.dispatch(UiCommand::GallerySetTab("characters".into()), None);
        vm.dispatch(parse_ui_action("custom:gal_pose:pose2").unwrap(), None);
        let layers = vm.ui.gallery.active_character_layers();
        assert_eq!(layers.len(), 3, "配置了 overlay_suffix 的 pose2 应包含 3 层");
        vm.dispatch(parse_ui_action("custom:gal_scene:park").unwrap(), None);
        assert!(vm.ui.resolve_bool("gallery.has_scene"));
        assert!(vm.ui.resolve_bool("gallery.has_scene_variants"));
        vm.dispatch(UiCommand::GalleryResetCamera, None);
        assert!((vm.ui.gallery.char_zoom - 1.0).abs() < 1e-6);

        // 背景查看器切差分
        vm.dispatch(parse_ui_action("custom:gal_bg:park").unwrap(), None);
        assert_eq!(vm.ui.gallery.viewer_kind.as_deref(), Some("background"));
        vm.dispatch(UiCommand::GalleryCgDiffDelta(1), None);
        assert_eq!(vm.ui.gallery.viewer_variant, 1);
        vm.dispatch(UiCommand::GalleryCloseViewer, None);

        let _ = std::fs::remove_dir_all(&base);
    }


    #[test]
    fn sks_scene_default_fade_and_explicit_transitions_match_flutter() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_sks_default_trans_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/backgrounds")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/gui")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/cg")).unwrap();
        for name in [
            "bl.png",
            "bamboo.png",
            "sky.png",
            "home-asa.png",
            "sun.png",
            "moon.png",
            "chapter0.png",
        ] {
            std::fs::write(base.join("Assets/images/backgrounds").join(name), b"img").unwrap();
        }
        std::fs::write(base.join("Assets/images/gui/title.png"), b"img").unwrap();
        std::fs::write(base.join("Assets/images/cg/cg1-pose1.png"), b"img").unwrap();
        std::fs::write(base.join("Assets/images/cg/cg1-pose2.png"), b"img").unwrap();
        std::fs::write(base.join("Assets/images/cg/cg2-pose1.png"), b"img").unwrap();

        std::fs::write(
            base.join("GameScript/labels/start.sks"),
            r#"label start
scene bl
"after init"
scene bl with diss
"after same diss"
scene bamboo
"after bamboo"
scene sky with eyeopen
"after eyeopen"
scene home asa with diss
"after home asa"
scene sun with none
"at sun"
scene moon with diss
"after moon"
scene [chapter0,title:bottom=0.0 left=0.0] timer 2.0 fx blur
"after chapter0 timer"
cg cg1 pose1
"after cg1"
cg cg1 pose2
"after cg1 diff"
cg cg2 pose1
"after cg2"
return
"#,
        )
        .unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load sks transition test project");

        let advance_line = |vm: &mut GameVm| {
            if !vm.ui.dialogue.typewriter_done {
                vm.dispatch(UiCommand::Advance, None);
            }
            vm.dispatch(UiCommand::Advance, None);
        };
        let tick_085s = |vm: &mut GameVm| {
            for _ in 0..8 {
                vm.tick(0.1);
            }
            vm.tick(0.05);
        };

        // 1. 初始 scene bl -> 不播转场，waiting_transition == false
        vm.start_new_game();
        assert!(vm.scene.active_transition.is_none());
        assert!(!vm.waiting_transition);
        assert!(vm.scene.pending_transition_from.is_none());
        assert_eq!(vm.ui.dialogue.full_text, "after init");

        // 2. 同背景 scene bl with diss -> 不播转场且不残留快照
        advance_line(&mut vm);
        assert!(vm.scene.active_transition.is_none());
        assert!(!vm.waiting_transition);
        assert!(vm.scene.pending_transition_from.is_none());
        assert_eq!(vm.ui.dialogue.full_text, "after same diss");

        // 3. 省略 with 的 scene bamboo -> 自动触发 Fade(0.4, 0.0, 0.4)，推进 0.85s 完成
        advance_line(&mut vm);
        assert!(vm.waiting_transition);
        assert!(!vm.ui.dialogue.visible);
        assert!(
            matches!(
                vm.scene.active_transition.as_ref().map(|t| &t.kind),
                Some(TransitionKind::Fade {
                    out_time,
                    hold_time,
                    in_time,
                    ..
                }) if (*out_time - 0.4).abs() < 1e-4
                    && hold_time.abs() < 1e-4
                    && (*in_time - 0.4).abs() < 1e-4
            ),
            "实际转场={:?}",
            vm.scene.active_transition.as_ref().map(|t| &t.kind)
        );
        tick_085s(&mut vm);
        assert!(!vm.waiting_transition);
        assert!(vm.scene.active_transition.is_none());
        assert!(vm.ui.dialogue.visible);
        assert_eq!(vm.ui.dialogue.full_text, "after bamboo");

        // 4. scene sky with eyeopen -> Blink { duration: 0.8 }
        advance_line(&mut vm);
        assert!(vm.waiting_transition);
        assert!(matches!(
            vm.scene.active_transition.as_ref().map(|t| &t.kind),
            Some(TransitionKind::Blink { duration }) if (*duration - 0.8).abs() < 1e-4
        ));
        tick_085s(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "after eyeopen");

        // 5. scene home asa with diss -> Dissolve { duration: 0.8 }
        advance_line(&mut vm);
        assert!(vm.waiting_transition);
        assert!(matches!(
            vm.scene.active_transition.as_ref().map(|t| &t.kind),
            Some(TransitionKind::Dissolve { duration }) if (*duration - 0.8).abs() < 1e-4
        ));
        tick_085s(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "after home asa");

        // 6. scene sun with none -> 无转场且清理快照；下一句 with diss 以 sun 为旧快照
        advance_line(&mut vm);
        assert!(vm.scene.active_transition.is_none());
        assert!(!vm.waiting_transition);
        assert!(vm.scene.pending_transition_from.is_none());
        assert_eq!(vm.ui.dialogue.full_text, "at sun");

        advance_line(&mut vm);
        assert!(vm.waiting_transition);
        assert!(matches!(
            vm.scene.active_transition.as_ref().map(|t| &t.kind),
            Some(TransitionKind::Dissolve { duration }) if (*duration - 0.8).abs() < 1e-4
        ));
        let from_master = vm
            .scene
            .active_transition
            .as_ref()
            .and_then(|t| t.from_layers.as_ref())
            .and_then(|m| m.get("master"))
            .expect("with diss 应持有旧场景快照");
        assert!(
            from_master
                .iter()
                .any(|o| o.attributes.iter().any(|a| a.eq_ignore_ascii_case("sun"))),
            "sun with none 后下一句 with diss 应以 sun 为旧快照，实际={:?}",
            from_master
                .iter()
                .map(|o| (&o.tag, &o.attributes))
                .collect::<Vec<_>>()
        );
        assert!(
            !from_master
                .iter()
                .any(|o| o.attributes.iter().any(|a| a.eq_ignore_ascii_case("home asa"))),
            "不应泄漏过渡前已失效的 home asa 快照"
        );
        tick_085s(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "after moon");

        // 7. scene [chapter0,title:bottom=0.0 left=0.0] timer 2.0 fx blur -> 先 800ms Fade，再 pause_timer(2.0)，再自动推进对白
        advance_line(&mut vm);
        assert!(vm.waiting_transition);
        assert!(vm.pause_timer.is_none());
        assert_eq!(vm.pending_post_transition_pause, Some(2.0));
        assert!(matches!(
            vm.scene.active_transition.as_ref().map(|t| &t.kind),
            Some(TransitionKind::Fade {
                out_time,
                hold_time,
                in_time,
                ..
            }) if (*out_time - 0.4).abs() < 1e-4
                && hold_time.abs() < 1e-4
                && (*in_time - 0.4).abs() < 1e-4
        ));
        tick_085s(&mut vm);
        assert!(!vm.waiting_transition);
        assert!(vm.scene.active_transition.is_none());
        assert!(
            matches!(vm.pause_timer, Some((rem, false)) if rem > 1.5 && rem <= 2.0),
            "800ms Fade 完成后应进入 2.0s pause_timer，实际={:?}",
            vm.pause_timer
        );
        assert!(!vm.ui.dialogue.visible);
        for _ in 0..21 {
            vm.tick(0.1);
        }
        assert!(vm.pause_timer.is_none());
        assert!(vm.ui.dialogue.visible);
        assert_eq!(vm.ui.dialogue.full_text, "after chapter0 timer");

        // 8. CG 默认转场：首次进入 CG 触发 0.8s Dissolve，同 CG 换差分不阻塞，切不同 CG 再触发 0.8s Dissolve
        advance_line(&mut vm);
        assert!(vm.waiting_transition);
        assert!(matches!(
            vm.scene.active_transition.as_ref().map(|t| &t.kind),
            Some(TransitionKind::Dissolve { duration }) if (*duration - 0.8).abs() < 1e-4
        ));
        tick_085s(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "after cg1");

        advance_line(&mut vm);
        assert!(!vm.waiting_transition);
        assert!(vm.scene.active_transition.is_none());
        assert!(vm.scene.pending_transition_from.is_none());
        assert_eq!(vm.ui.dialogue.full_text, "after cg1 diff");

        advance_line(&mut vm);
        assert!(vm.waiting_transition);
        assert!(matches!(
            vm.scene.active_transition.as_ref().map(|t| &t.kind),
            Some(TransitionKind::Dissolve { duration }) if (*duration - 0.8).abs() < 1e-4
        ));
        tick_085s(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "after cg2");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rollback_history_jump_and_load_slot_never_duplicate_history() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_rollback_history_dedup_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/backgrounds")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/characters/story1/pose")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/characters/story1/emoji")).unwrap();

        std::fs::write(base.join("Assets/images/backgrounds/bl.png"), b"bg").unwrap();
        std::fs::write(
            base.join("Assets/images/characters/story1/pose/heroine-pose1.webp"),
            b"p1",
        )
        .unwrap();
        std::fs::write(
            base.join("Assets/images/characters/story1/pose/heroine-pose2.webp"),
            b"p2",
        )
        .unwrap();
        std::fs::write(
            base.join("Assets/images/characters/story1/emoji/heroine-normal.webp"),
            b"n",
        )
        .unwrap();
        std::fs::write(
            base.join("Assets/images/characters/story1/emoji/heroine-happy.webp"),
            b"h",
        )
        .unwrap();

        std::fs::write(
            base.join("GameScript/configs/characters.sks"),
            "x : \"主角\" : heroine\n",
        )
        .unwrap();
        std::fs::write(
            base.join("GameScript/labels/start.sks"),
            r#"label start
scene bl
show x pose1 normal
nvlm
x "句A"
x pose2 happy "句B"
endnvlm
hide x
x "句C"
return
"#,
        )
        .unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load rollback/history dedup test project");

        let advance_line = |vm: &mut GameVm| {
            if !vm.ui.dialogue.typewriter_done {
                vm.dispatch(UiCommand::Advance, None);
            }
            vm.dispatch(UiCommand::Advance, None);
        };
        let history_texts = |vm: &GameVm| -> Vec<String> {
            vm.ui.history.iter().map(|h| h.text.clone()).collect()
        };
        let assert_arrays_aligned = |vm: &GameVm, expected_len: usize| {
            assert_eq!(vm.ui.history.len(), expected_len);
            assert_eq!(vm.history_snapshots.len(), expected_len);
            assert_eq!(vm.history_timestamps.len(), expected_len);
        };
        let assert_scene_settled = |scene: &SceneState| {
            assert!(scene.active_transition.is_none());
            assert!(scene.pending_transition_from.is_none());
            for objs in scene.layers.values() {
                for obj in objs {
                    assert!(!obj.hiding, "稳态快照不应残留 hiding 对象: {}", obj.tag);
                    assert!(
                        obj.previous_layers.is_none(),
                        "稳态快照不应残留未完成 previous_layers: {}",
                        obj.tag
                    );
                    assert!(obj.pose_tween.is_none(), "稳态快照不应残留 pose_tween");
                    assert!(
                        obj.opacity_tween.is_none(),
                        "稳态快照不应残留 opacity_tween"
                    );
                }
            }
        };

        // 1. 推进 A -> B -> C，验证三数组长度为 3 且为 [A, B, C]
        vm.start_new_game();
        assert_eq!(vm.ui.dialogue.full_text, "句A");
        assert_eq!(vm.ui.dialogue.nvl_mode.as_deref(), Some("nvlm"));
        assert_eq!(vm.ui.dialogue.nvl_entries.len(), 1);
        assert_arrays_aligned(&vm, 1);

        advance_line(&mut vm); // -> 句B（触发 show/pose 切换）
        assert_eq!(vm.ui.dialogue.full_text, "句B");
        assert_eq!(vm.ui.dialogue.nvl_entries.len(), 2);
        assert_arrays_aligned(&vm, 2);
        // 实时舞台在 pose/emoji 切换时产生 previous_layers，但快照必须已稳态化
        let live_char_b = vm.scene.layers["master"]
            .iter()
            .find(|o| !o.is_scene_bg && !o.is_cg)
            .expect("B 句实时舞台应存在立绘");
        assert!(
            live_char_b.previous_layers.is_some(),
            "切 pose/emoji 实时舞台应保留过渡 previous_layers"
        );
        assert_scene_settled(&vm.current_say_snapshot.as_ref().unwrap().scene);
        assert_scene_settled(&vm.history_snapshots[1].as_ref().unwrap().scene);

        advance_line(&mut vm); // -> endnvlm + 非阻塞 hide x + 句C
        assert!(!vm.waiting_transition, "SksHide 不应阻塞对白推进");
        assert_eq!(vm.ui.dialogue.full_text, "句C");
        assert_eq!(vm.ui.dialogue.nvl_mode, None);
        assert!(vm.ui.dialogue.nvl_entries.is_empty());
        assert_eq!(history_texts(&vm), vec!["句A", "句B", "句C"]);
        assert_arrays_aligned(&vm, 3);
        assert_scene_settled(&vm.current_say_snapshot.as_ref().unwrap().scene);
        for snap in vm.history_snapshots.iter().flatten() {
            assert_scene_settled(&snap.scene);
        }
        for snap in &vm.rollback_stack {
            assert_scene_settled(&snap.scene);
        }

        // 2. 回退一次（回 B）再推进回 C，验证零重复且三数组等长
        vm.dispatch(UiCommand::Rollback, None);
        assert_eq!(vm.ui.dialogue.full_text, "句B");
        assert_eq!(vm.ui.dialogue.nvl_mode.as_deref(), Some("nvlm"));
        assert_eq!(vm.ui.dialogue.nvl_entries.len(), 2);
        assert_eq!(history_texts(&vm), vec!["句A", "句B"]);
        assert_arrays_aligned(&vm, 2);

        advance_line(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "句C");
        assert_eq!(history_texts(&vm), vec!["句A", "句B", "句C"]);
        assert_arrays_aligned(&vm, 3);

        // 3. 连续 Rollback 回 A 再推进到 B、C，验证仍为 [A, B, C]
        vm.dispatch(UiCommand::Rollback, None);
        vm.dispatch(UiCommand::Rollback, None);
        assert_eq!(vm.ui.dialogue.full_text, "句A");
        assert!(!vm.ui.dialogue.can_rollback);
        assert!(vm.rollback_stack.is_empty());
        assert_eq!(history_texts(&vm), vec!["句A"]);
        assert_arrays_aligned(&vm, 1);

        advance_line(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "句B");
        advance_line(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "句C");
        assert_eq!(history_texts(&vm), vec!["句A", "句B", "句C"]);
        assert_arrays_aligned(&vm, 3);

        // 4. 从回顾点击第 0 条（HistoryJump(0) 跳回 A）：截断回顾、清空回滚栈，再推进到 B、C
        vm.dispatch(UiCommand::RequestHistoryJump(0), None);
        assert!(vm.ui.confirm.is_some());
        vm.dispatch(UiCommand::ConfirmAccept, None);
        assert_eq!(vm.ui.dialogue.full_text, "句A");
        assert_eq!(vm.ui.history.len(), 1);
        assert_arrays_aligned(&vm, 1);
        assert!(vm.rollback_stack.is_empty());
        assert!(!vm.ui.dialogue.can_rollback);

        advance_line(&mut vm);
        advance_line(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "句C");
        assert_eq!(history_texts(&vm), vec!["句A", "句B", "句C"]);
        assert_arrays_aligned(&vm, 3);

        // 5. 在第 2 句（B）存档到 1-1，推进到 C 后读取 1-1：B 不重复、!can_rollback、再推到 C 后 HistoryJump(2) 精准回跳
        vm.dispatch(UiCommand::Rollback, None);
        assert_eq!(vm.ui.dialogue.full_text, "句B");
        vm.save_to_slot("1-1", None).expect("save slot 1-1 at B");

        advance_line(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "句C");
        assert!(vm.ui.dialogue.can_rollback);
        assert_eq!(history_texts(&vm), vec!["句A", "句B", "句C"]);

        vm.load_from_slot("1-1").expect("load slot 1-1");
        assert_eq!(vm.ui.dialogue.full_text, "句B");
        assert_eq!(vm.ui.dialogue.nvl_mode.as_deref(), Some("nvlm"));
        assert_eq!(
            vm.ui.dialogue.nvl_entries.len(),
            2,
            "读档重执行 B 后 NVL 条目不应重复"
        );
        assert_eq!(history_texts(&vm), vec!["句A", "句B"]);
        assert_arrays_aligned(&vm, 2);
        assert!(!vm.ui.dialogue.can_rollback, "读档后不应残留旧局回滚栈");
        assert!(vm.rollback_stack.is_empty());
        assert!(!vm.ui.history[0].can_jump, "存档恢复的旧历史条目不可跳转");
        assert!(vm.ui.history[1].can_jump, "重执行当句生成的条目可跳转");

        // 推进到 C 后点击历史第 2 条（C）精准跳转回 C
        advance_line(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "句C");
        assert_eq!(history_texts(&vm), vec!["句A", "句B", "句C"]);
        assert_arrays_aligned(&vm, 3);
        assert_scene_settled(&vm.current_say_snapshot.as_ref().unwrap().scene);

        vm.dispatch(UiCommand::RequestHistoryJump(2), None);
        assert!(vm.ui.confirm.is_some());
        vm.dispatch(UiCommand::ConfirmAccept, None);
        assert_eq!(vm.ui.dialogue.full_text, "句C");
        assert_eq!(history_texts(&vm), vec!["句A", "句B", "句C"]);
        assert_arrays_aligned(&vm, 3);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sks_devtools_catalog_and_stage_injection_work() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_devtools_stage_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/backgrounds")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/characters/pose")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/characters/emoji")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/cg/cg_ev")).unwrap();

        std::fs::write(
            base.join("GameScript/configs/characters.sks"),
            "x : \"主角\" : heroine\nnr : \"旁白\" : narrator\n",
        )
        .unwrap();
        std::fs::write(
            base.join("GameScript/labels/start.sks"),
            "label start\nx \"hello\"\nreturn\n",
        )
        .unwrap();
        for rel in [
            "Assets/images/backgrounds/forest.webp",
            "Assets/images/backgrounds/forest-yuu.webp",
            "Assets/images/characters/pose/heroine-pose1.webp",
            "Assets/images/characters/pose/heroine-pose2.webp",
            "Assets/images/characters/emoji/heroine-happy.webp",
            "Assets/images/characters/emoji/heroine-surprised.webp",
            "Assets/images/cg/cg_ev/cg_ev-pose1.webp",
            "Assets/images/cg/cg_ev/cg_ev-happy.webp",
        ] {
            std::fs::write(base.join(rel), b"dummy").unwrap();
        }

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load devtools project");

        assert!(!vm.list_catalog_backgrounds().is_empty());
        let chars = vm.list_catalog_layered_images();
        assert!(!chars.is_empty());
        assert!(!chars.iter().any(|c| c.name == "narrator" || c.name == "nr"));
        assert!(!vm.list_catalog_cgs().is_empty());

        vm.dev_set_character(
            "x",
            &["pose1".into(), "happy".into()],
            Some("left"),
            Some("none"),
        );
        {
            let ch = vm.scene.layers["master"]
                .iter()
                .find(|o| !o.is_scene_bg && !o.is_cg && o.tag == "x")
                .expect("x 应上场");
            assert!(!ch.layers.is_empty());
            assert!(!ch.auto_position);
            assert!((ch.target_x_fraction() - 0.25).abs() < 1e-4);
        }

        vm.dev_set_background("forest", Some("dusk"), Some("none"));
        {
            let bg = vm.scene.layers["master"]
                .iter()
                .find(|o| o.is_scene_bg && !o.is_cg)
                .expect("应存在背景");
            assert_eq!(bg.attributes, vec!["forest-yuu"]);
            assert_eq!(vm.scene.current_scene_lighting.as_deref(), Some("dusk"));
            let ch = vm.scene.layers["master"]
                .iter()
                .find(|o| !o.is_scene_bg && !o.is_cg && o.tag == "x")
                .expect("x 应仍在场");
            assert_eq!(ch.transform.matrixcolor, saki_scene::MatrixColor::default());
            assert_eq!(ch.auto_lighting_mc, saki_scene::MatrixColor::default());
        }

        vm.dev_set_cg("cg_ev happy", Some("none"));
        {
            let cg = vm.scene.layers["master"]
                .iter()
                .find(|o| o.is_cg)
                .expect("应存在 CG 对象");
            assert_eq!(cg.layers.len(), 2);
        }
        vm.dev_set_cg("cg_ev", Some("none"));
        {
            let cg = vm.scene.layers["master"]
                .iter()
                .find(|o| o.is_cg)
                .expect("应存在基础 CG 对象");
            assert_eq!(cg.layers.len(), 1);
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_cross_script_editor_jump_inherits_predecessor_scene_rpy() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_cross_script_scene_rpy_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("game/codes")).unwrap();
        std::fs::create_dir_all(base.join("game/images")).unwrap();
        std::fs::write(
            base.join("project.json"),
            r#"{"name":"CrossScriptRpy","display_name":"跨脚本背景继承测试","start_label":"start"}"#,
        )
        .unwrap();
        std::fs::write(
            base.join("game/codes/01_prev.rpy"),
            r##"image bg morning = "#88ccff"
image bg sunset = "#ff8844"
image bg night = "#111133"
image alice happy = "#ffeecc"

label start:
    scene bg morning
    "清晨的街道。"
    scene bg sunset
    show alice happy
    "前一个脚本后段切到了黄昏。"
    jump ch2
"##,
        )
        .unwrap();
        std::fs::write(
            base.join("game/codes/02_next.rpy"),
            r#"label ch2:
    "新脚本第一句，前面没有写 scene。"
    "新脚本第二句，同样没有 scene。"
    scene bg night
    "新脚本后段才切到夜晚。"
    return
"#,
        )
        .unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load cross-script rpy project");

        let current_bg_attrs = |vm: &GameVm| -> Option<Vec<String>> {
            vm.scene
                .layers
                .get("master")
                .and_then(|objs| objs.iter().find(|o| o.is_scene_bg && !o.is_cg))
                .map(|o| o.attributes.clone())
        };
        let has_alice = |vm: &GameVm| -> bool {
            vm.scene
                .layers
                .get("master")
                .is_some_and(|objs| objs.iter().any(|o| !o.is_scene_bg && o.tag == "alice"))
        };

        // 1. 直接跳到新脚本第 2 行（无前导 scene）：应继承前一个脚本后段的 bg sunset 与立绘 alice
        assert!(vm.jump_to_file_line("codes/02_next.rpy", 2));
        assert!(vm.ui.dialogue.full_text.contains("新脚本第一句"));
        assert_eq!(current_bg_attrs(&vm), Some(vec!["sunset".to_string()]));
        assert!(has_alice(&vm), "应继承前一个脚本的立绘 alice");

        // 2. 点击左侧脚本树（jump_to_first_dialogue_in_file）同样应继承 bg sunset
        assert!(vm.jump_to_first_dialogue_in_file("codes/02_next.rpy"));
        assert_eq!(current_bg_attrs(&vm), Some(vec!["sunset".to_string()]));
        assert!(has_alice(&vm));

        // 3. 点击左侧标签树 / DevTools（jump_to_label）同样应继承 bg sunset
        vm.scene = SceneState::default();
        assert!(vm.jump_to_label("ch2"));
        assert!(vm.ui.dialogue.full_text.contains("新脚本第一句"));
        assert_eq!(current_bg_attrs(&vm), Some(vec!["sunset".to_string()]));
        assert!(has_alice(&vm));

        // 4. 跳到新脚本后段（scene bg night 之后），再回退到新脚本前段，背景应平滑切回 bg sunset
        assert!(vm.jump_to_file_line("codes/02_next.rpy", 5));
        assert!(vm.ui.dialogue.full_text.contains("新脚本后段"));
        assert_eq!(current_bg_attrs(&vm), Some(vec!["night".to_string()]));
        vm.dispatch(UiCommand::Rollback, None);
        assert!(vm.ui.dialogue.full_text.contains("新脚本第二句"));
        assert_eq!(current_bg_attrs(&vm), Some(vec!["sunset".to_string()]));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_cross_script_editor_jump_sks_reverse_alpha_multihop_menu_and_backedge() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_cross_script_scene_sks_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("game/GameScript/labels")).unwrap();
        std::fs::create_dir_all(base.join("game/Assets/images/backgrounds")).unwrap();
        std::fs::write(
            base.join("project.json"),
            r#"{"name":"CrossScriptSks","display_name":"SKS 逆字母序多跳回溯测试","start_label":"start"}"#,
        )
        .unwrap();

        // z_start.sks 字母序靠后（PC 最大），但剧情上是源头；通过 menu 跳到 a_ch2.sks（PC 最小）
        std::fs::write(
            base.join("game/GameScript/labels/z_start.sks"),
            r#"label start
scene #336699
"先进入蓝色天空。"
scene #ff9955
"后段切到暖色夕阳。"
menu
    "进入第二章" ch2
endmenu
"#,
        )
        .unwrap();
        // a_ch2.sks 全程没有 scene，仅过渡一句后跳到 b_ch3
        std::fs::write(
            base.join("game/GameScript/labels/a_ch2.sks"),
            r#"label ch2
"第二章过渡句（没有 scene）。"
jump ch3
"#,
        )
        .unwrap();
        // b_ch3.sks 前面没有 scene，末尾还有一个会回跳到 ch3 的重试环分支
        std::fs::write(
            base.join("game/GameScript/labels/b_ch3.sks"),
            r#"label ch3
"第三章开头（没有 scene）。"
jump ch3_retry if retry_flag true
return
"#,
        )
        .unwrap();
        std::fs::write(
            base.join("game/GameScript/labels/c_retry.sks"),
            r#"label ch3_retry
scene #220000
"失败重试画面。"
jump ch3
"#,
        )
        .unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load cross-script sks project");

        let current_bg_solid = |vm: &GameVm| -> Option<[f32; 4]> {
            vm.scene
                .layers
                .get("master")
                .and_then(|objs| objs.iter().find(|o| o.is_scene_bg && !o.is_cg))
                .and_then(|o| o.layers.first())
                .and_then(|l| match l.source {
                    LayerSource::Solid(rgba) => Some(rgba),
                    _ => None,
                })
        };

        // 1. 跳到 a_ch2.sks 第 2 行（逆字母序 + menu 跳转）：必须命中 #ff9955（不能黑屏）
        assert!(vm.jump_to_file_line("GameScript/labels/a_ch2.sks", 2));
        assert!(vm.ui.dialogue.full_text.contains("第二章过渡句"));
        let bg2 = current_bg_solid(&vm).expect("a_ch2 应继承前驱夕阳背景而非黑屏");
        assert!((bg2[0] - 1.0).abs() < 0.02 && (bg2[1] - 0.6).abs() < 0.02);

        // 2. 跳到 b_ch3.sks 第 2 行（2 跳跨脚本 + 存在回跳环边 ch3_retry -> ch3）：
        //    必须沿主线前向边回溯到 z_start 的 #ff9955，而不是回跳环边 c_retry 的 #220000
        assert!(vm.jump_to_file_line("GameScript/labels/b_ch3.sks", 2));
        assert!(vm.ui.dialogue.full_text.contains("第三章开头"));
        let bg3 = current_bg_solid(&vm).expect("b_ch3 应跨两跳继承夕阳背景而非黑屏");
        assert!(
            (bg3[0] - 1.0).abs() < 0.02 && (bg3[1] - 0.6).abs() < 0.02,
            "应优先沿前向主线边继承 #ff9955，而非回跳环边 #220000，实际: {bg3:?}"
        );

        // 3. jump_to_label("ch3") 同样保持一致
        vm.scene = SceneState::default();
        assert!(vm.jump_to_label("ch3"));
        let bg3_lbl = current_bg_solid(&vm).expect("jump_to_label(ch3) 也应继承夕阳背景");
        assert!((bg3_lbl[0] - 1.0).abs() < 0.02 && (bg3_lbl[1] - 0.6).abs() < 0.02);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_same_file_fallthrough_and_terminated_label_isolation() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_fallthrough_isolation_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("game/codes")).unwrap();
        std::fs::write(
            base.join("project.json"),
            r#"{"name":"FallthroughTest","display_name":"顺延与隔离测试","start_label":"start"}"#,
        )
        .unwrap();
        std::fs::write(
            base.join("game/codes/story.rpy"),
            r##"image bg sunset = "#ff8844"

label start:
    scene bg sunset
    "第一段有背景，末尾自然顺延。"

label part2:
    "第二段无 scene，由第一段顺延进入。"
    jump finish

label orphan_after_jump:
    "紧跟在 jump finish 后面的孤立段落，不应被误顺延继承背景。"
    return

label finish:
    "终点段落由 part2 显式跳转进入。"
    return
"##,
        )
        .unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load fallthrough test project");

        let current_bg_attrs = |vm: &GameVm| -> Option<Vec<String>> {
            vm.scene
                .layers
                .get("master")
                .and_then(|objs| objs.iter().find(|o| o.is_scene_bg && !o.is_cg))
                .map(|o| o.attributes.clone())
        };

        // 同文件自然顺延：part2 继承 start 的 bg sunset
        assert!(vm.jump_to_file_line("codes/story.rpy", 8));
        assert_eq!(current_bg_attrs(&vm), Some(vec!["sunset".to_string()]));

        // 多跳（finish <- part2 <- start）：finish 同样继承 bg sunset
        assert!(vm.jump_to_file_line("codes/story.rpy", 16));
        assert_eq!(current_bg_attrs(&vm), Some(vec!["sunset".to_string()]));

        // 前一段以无条件 jump 结束：orphan_after_jump 不应错误顺延继承 bg sunset
        assert!(vm.jump_to_file_line("codes/story.rpy", 12));
        assert_eq!(current_bg_attrs(&vm), None);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn auto_lighting_soranouta_project_config_loads_and_persists_through_save_load() {
        let real_cfg_path = std::path::Path::new("/Library/Afolder/RustProject/Games/SoraNoUta/saki.config.json");
        if real_cfg_path.is_file() {
            let real_cfg = saki_assets::ProjectConfig::load_from_file(real_cfg_path)
                .expect("load SoraNoUta saki.config.json");
            real_cfg.validate().expect("validate SoraNoUta saki.config.json");
            assert!(real_cfg.auto_lighting.as_ref().is_some_and(|a| a.enabled));
        }

        let base = std::env::temp_dir().join(format!(
            "saki_vm_auto_lighting_save_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/backgrounds")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/characters/pose")).unwrap();
        std::fs::create_dir_all(base.join("Assets/images/characters/emoji")).unwrap();
        std::fs::write(
            base.join("project.json"),
            r#"{"name":"AutoLightTest","display_name":"自动光照存档测试","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        std::fs::write(
            base.join("saki.config.json"),
            r##"{
                "version": 1,
                "auto_lighting": {
                    "enabled": true,
                    "apply_matrix_filter": true,
                    "exclude_tags": ["bookitem"],
                    "dusk_keywords": ["yuu", "sunset"],
                    "night_keywords": ["yoru", "night"],
                    "exact_backgrounds": { "shiokegate17": "dusk", "bl": "none" },
                    "filters": {
                        "dusk": { "hex": "#F9DCD2" },
                        "night": { "hex": "#C7CFE7" }
                    }
                }
            }"##,
        )
        .unwrap();
        std::fs::write(
            base.join("GameScript/configs/characters.sks"),
            "xcp2 : \"雏莺\" : hero1\nbookitem : \"书\" : book\n",
        )
        .unwrap();
        std::fs::write(base.join("GameScript/configs/poses.sks"), "").unwrap();
        std::fs::write(base.join("GameScript/configs/animation.sks"), "").unwrap();
        std::fs::write(base.join("GameScript/configs/configs.sks"), "").unwrap();
        std::fs::write(
            base.join("GameScript/labels/start.sks"),
            "label start\nscene shiokegate17\nshow xcp2 pose1 neutral\n\"黄昏测试\"\nreturn\n",
        )
        .unwrap();
        for rel in [
            "Assets/images/backgrounds/shiokegate17.webp",
            "Assets/images/backgrounds/sky-yoru.webp",
            "Assets/images/backgrounds/bl.webp",
            "Assets/images/characters/pose/hero1-pose1.webp",
            "Assets/images/characters/emoji/hero1-neutral.webp",
        ] {
            std::fs::write(base.join(rel), b"dummy").unwrap();
        }

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves.clone()).unwrap()),
        )
        .expect("load auto lighting test project");
        vm.start_new_game();

        assert_eq!(vm.scene.current_scene_lighting.as_deref(), Some("dusk"));
        let ch = vm.scene.layers["master"]
            .iter()
            .find(|o| !o.is_scene_bg && !o.is_cg && o.tag == "xcp2")
            .expect("xcp2 should be visible");
        assert!((ch.auto_lighting_mc.tint[0] - 249.0 / 255.0).abs() < 1e-5);
        assert_eq!(ch.transform.matrixcolor, saki_scene::MatrixColor::default());

        // Devtools `dev_set_background` 切到夜晚，不应双倍叠写 transform.matrixcolor
        vm.dev_set_background("sky-yoru", Some("night"), Some("none"));
        assert_eq!(vm.scene.current_scene_lighting.as_deref(), Some("night"));
        let ch_night = vm.scene.layers["master"]
            .iter()
            .find(|o| !o.is_scene_bg && !o.is_cg && o.tag == "xcp2")
            .unwrap();
        assert!((ch_night.auto_lighting_mc.tint[2] - 231.0 / 255.0).abs() < 1e-5);
        assert_eq!(ch_night.transform.matrixcolor, saki_scene::MatrixColor::default());

        // 存档/读档往返保留当前时段与对象 auto_lighting_mc
        vm.save_to_slot("0", None).expect("save slot 0");
        vm.dev_set_background("bl", None, Some("none"));
        assert_eq!(vm.scene.current_scene_lighting, None);

        vm.load_from_slot("0").expect("load slot 0");
        assert_eq!(vm.scene.current_scene_lighting.as_deref(), Some("night"));
        let ch_loaded = vm.scene.layers["master"]
            .iter()
            .find(|o| !o.is_scene_bg && !o.is_cg && o.tag == "xcp2")
            .unwrap();
        assert!((ch_loaded.auto_lighting_mc.tint[2] - 231.0 / 255.0).abs() < 1e-5);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn auto_lighting_disabled_or_omitted_never_tints_character_in_script_or_devtools() {
        let menhera_cfg_path = std::path::Path::new(
            "/Library/Afolder/RustProject/SakiEngine2Project/Menhera-Maiden/Menhera-Maiden/saki.config.json",
        );
        if menhera_cfg_path.is_file() {
            let real_cfg = saki_assets::ProjectConfig::load_from_file(menhera_cfg_path)
                .expect("load Menhera-Maiden saki.config.json");
            real_cfg
                .validate()
                .expect("validate Menhera-Maiden saki.config.json");
            let al = real_cfg
                .auto_lighting
                .as_ref()
                .expect("Menhera-Maiden should explicitly declare auto_lighting");
            assert!(!al.enabled);
            assert!(!al.apply_matrix_filter);
            assert_eq!(
                extended::resolve_location_display_name(&real_cfg.hud, "plaza-night", "zh_cn")
                    .as_deref(),
                Some("横东广场・夜晚")
            );
            assert_eq!(
                extended::resolve_location_display_name(&real_cfg.hud, "school-dusk", "zh_cn")
                    .as_deref(),
                Some("学校・黄昏")
            );
            assert_eq!(
                extended::resolve_location_display_name(&real_cfg.hud, "plaza-day", "zh_cn")
                    .as_deref(),
                Some("横东广场・晨")
            );
        }

        let cases: &[(&str, &str, bool)] = &[
            (
                "explicit_disabled",
                r#"{"version":1,"auto_lighting":{"enabled":false,"apply_matrix_filter":false}}"#,
                true,
            ),
            ("omitted", r#"{"version":1}"#, false),
            (
                "matrix_filter_disabled",
                r#"{"version":1,"auto_lighting":{"enabled":true,"apply_matrix_filter":false}}"#,
                false,
            ),
        ];

        for (case_name, cfg_json, expect_lighting_none) in cases {
            let base = std::env::temp_dir().join(format!(
                "saki_vm_auto_lighting_off_{case_name}_{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(base.join("GameScript/configs")).unwrap();
            std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
            std::fs::create_dir_all(base.join("Assets/images/backgrounds")).unwrap();
            std::fs::create_dir_all(base.join("Assets/images/characters/pose")).unwrap();
            std::fs::create_dir_all(base.join("Assets/images/characters/emoji")).unwrap();
            std::fs::write(
                base.join("project.json"),
                r#"{"name":"NoAutoLightTest","display_name":"禁用自动光照测试","start_label":"start","extra_asset_roots":["Assets"]}"#,
            )
            .unwrap();
            std::fs::write(base.join("saki.config.json"), cfg_json).unwrap();
            std::fs::write(
                base.join("GameScript/configs/characters.sks"),
                "aru : \"爱琉\" : aru\n",
            )
            .unwrap();
            std::fs::write(base.join("GameScript/configs/poses.sks"), "").unwrap();
            std::fs::write(base.join("GameScript/configs/animation.sks"), "").unwrap();
            std::fs::write(base.join("GameScript/configs/configs.sks"), "").unwrap();
            std::fs::write(
                base.join("GameScript/labels/start.sks"),
                "label start\nscene plaza-night\nshow aru pose1 happy\n\"夜晚广场\"\nscene school-dusk\nshow aru pose1 happy\n\"黄昏学校\"\nreturn\n",
            )
            .unwrap();
            for rel in [
                "Assets/images/backgrounds/plaza-night.webp",
                "Assets/images/backgrounds/school-dusk.webp",
                "Assets/images/characters/pose/aru-pose1.webp",
                "Assets/images/characters/emoji/aru-happy.webp",
            ] {
                std::fs::write(base.join(rel), b"dummy").unwrap();
            }

            let saves = base.join("saves");
            let mut vm = GameVm::load_project(
                base.clone(),
                Box::new(LocalSaveStorage::new(saves).unwrap()),
            )
            .expect("load project");
            assert!(
                !vm.scene.uses_auto_lighting_matrix(),
                "case {case_name}: uses_auto_lighting_matrix 应为 false"
            );

            vm.start_new_game();
            if *expect_lighting_none {
                assert_eq!(vm.scene.current_scene_lighting, None);
            }
            {
                let ch = vm.scene.layers["master"]
                    .iter()
                    .find(|o| !o.is_scene_bg && !o.is_cg && o.tag == "aru")
                    .expect("aru should be visible on plaza-night");
                assert_eq!(
                    ch.transform.matrixcolor,
                    saki_scene::MatrixColor::default(),
                    "case {case_name}: 剧本执行 plaza-night 不得写入 transform.matrixcolor"
                );
                assert_eq!(
                    ch.auto_lighting_mc,
                    saki_scene::MatrixColor::default(),
                    "case {case_name}: 剧本执行 plaza-night 不得写入 auto_lighting_mc"
                );
            }

            // Studio/DevTools 实时预览切换立绘与背景均不得给立绘加滤镜
            vm.dev_set_character(
                "aru",
                &["pose1".into(), "happy".into()],
                Some("center"),
                Some("none"),
            );
            {
                let ch = vm.scene.layers["master"]
                    .iter()
                    .find(|o| !o.is_scene_bg && !o.is_cg && o.tag == "aru")
                    .unwrap();
                assert_eq!(
                    ch.transform.matrixcolor,
                    saki_scene::MatrixColor::default(),
                    "case {case_name}: dev_set_character 不得给立绘写入 preview 滤镜"
                );
                assert_eq!(ch.auto_lighting_mc, saki_scene::MatrixColor::default());
            }

            for (bg_name, lighting) in [("school-dusk", Some("dusk")), ("plaza-night", Some("night"))] {
                vm.dev_set_background(bg_name, lighting, Some("none"));
                let ch = vm.scene.layers["master"]
                    .iter()
                    .find(|o| !o.is_scene_bg && !o.is_cg && o.tag == "aru")
                    .unwrap();
                assert_eq!(
                    ch.transform.matrixcolor,
                    saki_scene::MatrixColor::default(),
                    "case {case_name}: dev_set_background({bg_name}) 不得给立绘写入滤镜"
                );
                assert_eq!(
                    ch.auto_lighting_mc,
                    saki_scene::MatrixColor::default(),
                    "case {case_name}: dev_set_background({bg_name}) 不得给立绘写入 auto_lighting_mc"
                );
                let bg = vm.scene.layers["master"]
                    .iter()
                    .find(|o| o.is_scene_bg && !o.is_cg)
                    .unwrap();
                assert_eq!(
                    bg.transform.matrixcolor,
                    saki_scene::MatrixColor::default(),
                    "case {case_name}: 自带时段图 {bg_name} 不应叠加二次预览滤镜"
                );
            }

            // 读档恢复时即使存档中曾残留 auto_lighting_mc 也必须归零
            if let Some(ch) = vm.scene.layers.get_mut("master").and_then(|v| {
                v.iter_mut()
                    .find(|o| !o.is_scene_bg && !o.is_cg && o.tag == "aru")
            }) {
                ch.auto_lighting_mc.tint = [0.64, 0.74, 1.0, 1.0];
            }
            vm.save_to_slot("0", None).expect("save slot 0");
            vm.load_from_slot("0").expect("load slot 0");
            let ch_loaded = vm.scene.layers["master"]
                .iter()
                .find(|o| !o.is_scene_bg && !o.is_cg && o.tag == "aru")
                .unwrap();
            assert_eq!(ch_loaded.transform.matrixcolor, saki_scene::MatrixColor::default());
            assert_eq!(ch_loaded.auto_lighting_mc, saki_scene::MatrixColor::default());

            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn slider_settings_debounce_and_flush_on_tick_or_drop() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingSaveStorage {
            files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
            persistent_writes: Arc<AtomicUsize>,
        }

        impl SaveStorage for CountingSaveStorage {
            fn read_file(&self, name: &str) -> saki_assets::Result<Vec<u8>> {
                self.files
                    .lock()
                    .unwrap()
                    .get(name)
                    .cloned()
                    .ok_or_else(|| saki_assets::AssetError::NotFound(name.to_string()))
            }

            fn write_file(&self, name: &str, data: &[u8]) -> saki_assets::Result<()> {
                if name.contains("persistent") {
                    self.persistent_writes.fetch_add(1, Ordering::SeqCst);
                }
                self.files
                    .lock()
                    .unwrap()
                    .insert(name.to_string(), data.to_vec());
                Ok(())
            }

            fn delete_file(&self, name: &str) -> saki_assets::Result<()> {
                self.files.lock().unwrap().remove(name);
                Ok(())
            }

            fn exists(&self, name: &str) -> bool {
                self.files.lock().unwrap().contains_key(name)
            }

            fn list_files(&self) -> saki_assets::Result<Vec<String>> {
                Ok(self.files.lock().unwrap().keys().cloned().collect())
            }
        }

        let base = std::env::temp_dir().join(format!(
            "saki_vm_debounce_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(base.join("game")).unwrap();
        std::fs::write(
            base.join("game/saki.config.json"),
            r#"{"ui_profile": "pixel_pip"}"#,
        )
        .unwrap();
        std::fs::write(
            base.join("game/script.rpy"),
            "label start:\n    \"hi\"\n    return\n",
        )
        .unwrap();

        let files = Arc::new(Mutex::new(HashMap::new()));
        let writes = Arc::new(AtomicUsize::new(0));
        let storage = CountingSaveStorage {
            files: Arc::clone(&files),
            persistent_writes: Arc::clone(&writes),
        };
        let mut vm = GameVm::load_project(base.clone(), Box::new(storage)).expect("load vm");
        vm.ui.screen = ActiveScreen::Settings;
        writes.store(0, Ordering::SeqCst);

        // 连续拖动高频滑块命令，不得立即写盘
        for i in 1..=10 {
            let v = i as f32 * 0.08;
            vm.dispatch(
                UiCommand::SetVolume {
                    channel: "music".into(),
                    value: v,
                },
                None,
            );
            vm.dispatch(UiCommand::SetTextCps(30.0 + i as f32 * 5.0), None);
            vm.dispatch(UiCommand::SetDialogOpacity(0.4 + i as f32 * 0.05), None);
            vm.dispatch(UiCommand::SetAutoForwardTime(i as f32), None);
            vm.dispatch(
                UiCommand::SetCharVoice {
                    character: "heroine".into(),
                    value: v,
                },
                None,
            );
            vm.dispatch(
                UiCommand::SetExtendedSetting {
                    key: "crt_level".into(),
                    value: (i % 10).to_string(),
                },
                None,
            );
            vm.dispatch(
                UiCommand::SetExtendedSetting {
                    key: "crt_animated_level".into(),
                    value: ((i + 1) % 10).to_string(),
                },
                None,
            );
        }
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "高频滑块拖动期间必须防抖，禁止立即写盘"
        );

        // 推进 0.30s（< 0.35s）仍未落盘
        for _ in 0..3 {
            vm.tick(0.1);
        }
        assert_eq!(writes.load(Ordering::SeqCst), 0);

        // 中途再次修改滑块重置防抖计时器
        vm.dispatch(UiCommand::SetDialogOpacity(0.75), None);
        for _ in 0..3 {
            vm.tick(0.1);
        }
        assert_eq!(writes.load(Ordering::SeqCst), 0);

        // 再推进 0.1s（累计 0.40s >= 0.35s），精确触发一次落盘
        vm.tick(0.1);
        assert_eq!(writes.load(Ordering::SeqCst), 1);

        // 再次推进不重复写盘
        vm.tick(0.1);
        assert_eq!(writes.load(Ordering::SeqCst), 1);

        // 验证 Drop 会在防抖窗口尚未结束前安全兜底落盘
        vm.dispatch(
            UiCommand::SetVolume {
                channel: "master".into(),
                value: 0.42,
            },
            None,
        );
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        drop(vm);
        assert_eq!(writes.load(Ordering::SeqCst), 2);

        // 重新加载确认最后一次值（含 Drop 落盘值与 CRT 值）完整持久化
        let vm2 = GameVm::load_project(
            base.clone(),
            Box::new(CountingSaveStorage {
                files: Arc::clone(&files),
                persistent_writes: Arc::clone(&writes),
            }),
        )
        .expect("reload vm");
        assert!((vm2.ui.settings.master_volume - 0.42).abs() < 1e-4);
        assert!((vm2.ui.settings.dialog_opacity - 0.75).abs() < 1e-4);
        assert_eq!(
            vm2.persistent.data.get(extended::KEY_CRT_STATIC_LEVEL),
            Some(&Value::Int(0))
        );
        assert_eq!(
            vm2.persistent.data.get(extended::KEY_CRT_ANIMATED_LEVEL),
            Some(&Value::Int(1))
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sync_window_fullscreen_updates_silently_without_toggle_event() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_sync_fs_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(base.join("game")).unwrap();
        std::fs::write(
            base.join("game/saki.config.json"),
            r#"{"ui_profile": "pixel_pip"}"#,
        )
        .unwrap();
        std::fs::write(
            base.join("game/script.rpy"),
            "label start:\n    \"hi\"\n    return\n",
        )
        .unwrap();
        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load vm");

        let _ = vm.take_events();
        vm.sync_window_fullscreen(true);
        assert!(vm.ui.settings.fullscreen);
        assert!(vm.persistent_dirty);
        let evs = vm.take_events();
        assert!(
            !evs.iter().any(|e| matches!(e, UiEvent::ToggleFullscreen(_))),
            "sync_window_fullscreen 绝不能发射 UiEvent::ToggleFullscreen 造成回环"
        );

        // 相同状态重复同步不标脏
        vm.flush_persistent_settings();
        assert!(!vm.persistent_dirty);
        vm.sync_window_fullscreen(true);
        assert!(!vm.persistent_dirty);

        // 退出全屏静默回写 false 且仍不发事件
        vm.sync_window_fullscreen(false);
        assert!(!vm.ui.settings.fullscreen);
        assert!(vm.persistent_dirty);
        let evs2 = vm.take_events();
        assert!(!evs2.iter().any(|e| matches!(e, UiEvent::ToggleFullscreen(_))));

        drop(vm);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn clock_shift_canvas_play_forwards_custom_params_and_clears_on_end() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_clock_shift_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
        std::fs::write(
            base.join("GameScript/labels/start.sks"),
            r#"label start
api canvas.play id=builtin.clock_shift from=23:59:58 pre=23:59:59 to=00:00:00 duration=3.8 wait=true clear=true
"零点之后的世界。"
api canvas.play id=builtin.clock_shift from=01:02:03 to=04:05:06 duration=0 wait=false keep=true
"手动清理前的对白。"
api canvas.clear
"手动清理后的对白。"
return
"#,
        )
        .unwrap();

        let saves = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load standard SKS project");

        assert!(
            !vm.uses_extended_runtime(),
            "标准 SKS 项目未启用 extended/pixel_ui 时也必须完整支持 api canvas.play"
        );

        vm.dispatch(UiCommand::StartGame, None);
        assert!(vm.is_waiting_canvas(), "wait=true 的 clock_shift 必须阻塞 VM");
        let cv = vm
            .ui
            .script_canvas
            .as_ref()
            .expect("UiState.script_canvas 应激活 builtin.clock_shift");
        assert_eq!(cv.id, "builtin.clock_shift");
        assert!((cv.duration - 3.8).abs() < 1e-4);

        assert_eq!(
            vm.ui
                .custom
                .get("canvas.builtin.clock_shift.from")
                .map(String::as_str),
            Some("23:59:58")
        );
        assert_eq!(
            vm.ui
                .custom
                .get("canvas.builtin.clock_shift.pre")
                .map(String::as_str),
            Some("23:59:59")
        );
        assert_eq!(
            vm.ui
                .custom
                .get("canvas.builtin.clock_shift.to")
                .map(String::as_str),
            Some("00:00:00")
        );
        for ctrl in ["id", "duration", "wait", "clear"] {
            assert!(
                !vm.ui
                    .custom
                    .contains_key(&format!("canvas.builtin.clock_shift.{ctrl}")),
                "控制键 {ctrl} 不应写入 ui.custom"
            );
        }

        // 推进 1.9s（按 0.1s 帧步进，避免 tick 单帧 dt clamp 截断）
        for _ in 0..19 {
            vm.tick(0.1);
        }
        assert!(vm.is_waiting_canvas());
        let p_mid = vm.ui.script_canvas.as_ref().unwrap().progress;
        assert!(
            (p_mid - 0.5).abs() < 0.02,
            "1.9s / 3.8s 进度应约为 0.5，实际={p_mid}"
        );

        // 推进超过 3.8s 后自动清除画布与自定义参数，并继续执行后续对白
        for _ in 0..20 {
            vm.tick(0.1);
        }
        assert!(!vm.is_waiting_canvas(), "超过 3.8s 后应自动解除等待");
        assert!(vm.ui.script_canvas.is_none(), "clear=true 到时后应自动清除画布");
        assert!(
            !vm.ui
                .custom
                .keys()
                .any(|k| k.starts_with("canvas.builtin.clock_shift.")),
            "画布清除后应清理全部 canvas.builtin.clock_shift.* 键"
        );
        assert_eq!(vm.ui.dialogue.full_text, "零点之后的世界。");

        // 推进到下一段：非阻塞画布 + 手动 api canvas.clear 清理参数
        vm.dispatch(UiCommand::Advance, None);
        if vm.ui.dialogue.full_text == "零点之后的世界。" {
            vm.dispatch(UiCommand::Advance, None);
        }
        assert_eq!(vm.ui.dialogue.full_text, "手动清理前的对白。");
        assert_eq!(
            vm.ui
                .custom
                .get("canvas.builtin.clock_shift.from")
                .map(String::as_str),
            Some("01:02:03")
        );
        assert!(
            !vm.ui
                .custom
                .contains_key("canvas.builtin.clock_shift.pre"),
            "再次播放同画布时应清理上一次残留的 pre 参数"
        );

        vm.dispatch(UiCommand::Advance, None);
        if vm.ui.dialogue.full_text == "手动清理前的对白。" {
            vm.dispatch(UiCommand::Advance, None);
        }
        assert_eq!(vm.ui.dialogue.full_text, "手动清理后的对白。");
        assert!(vm.ui.script_canvas.is_none());
        assert!(
            !vm.ui
                .custom
                .keys()
                .any(|k| k.starts_with("canvas.builtin.clock_shift.")),
            "api canvas.clear 应一并清理 canvas.builtin.clock_shift.* 键"
        );

        drop(vm);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn save_thumbnails_load_on_demand_and_release_on_leave() {
        let base = std::env::temp_dir().join(format!(
            "saki_vm_lazy_thumbs_{}_{}",
            std::process::id(),
            current_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let game_dir = base.join("game");
        let saves_dir = base.join("saves");
        std::fs::create_dir_all(&game_dir).unwrap();
        std::fs::write(
            game_dir.join("script.rpy"),
            "label start:\n    \"第一句测试对白。\"\n    \"第二句测试对白。\"\n    return\n",
        )
        .unwrap();

        let fake_png = vec![0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];

        // 先创建并写入一个带缩略图的存档 1-1
        {
            let mut vm = GameVm::load_project(
                base.clone(),
                Box::new(LocalSaveStorage::new(saves_dir.clone()).unwrap()),
            )
            .expect("load project 1");
            vm.start_new_game();
            vm.save_to_slot("1-1", Some(&fake_png)).expect("save 1-1");
        }

        // 重新启动 VM：启动阶段仅扫描元数据，不把 thumbnail_png 读入内存
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(LocalSaveStorage::new(saves_dir).unwrap()),
        )
        .expect("load project 2");
        assert_eq!(vm.ui.screen, ActiveScreen::MainMenu);
        assert!(vm.ui.save_slots[0].exists, "启动时应保留轻量槽位元数据");
        assert!(
            vm.ui.save_slots[0].thumbnail_png.is_none(),
            "启动时不应提前加载存档缩略图 PNG"
        );
        assert!(
            vm.save_slot_cache.is_empty(),
            "启动时不应向带图缓存填充缩略图"
        );

        // 进入读档界面：按需加载当前页缩略图
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Load), None);
        assert_eq!(vm.ui.screen, ActiveScreen::Load);
        assert_eq!(
            vm.ui.save_slots[0].thumbnail_png.as_deref(),
            Some(fake_png.as_slice()),
            "进入读档界面后应按需加载当前页缩略图"
        );
        assert!(
            vm.ui.save_slots[0]
                .thumbnail_path
                .as_deref()
                .is_some_and(|p| p.starts_with("save_thumb://1-1#"))
        );

        // 离开读档界面：立刻释放 CPU 侧缩略图字节与缓存，但保留轻量元数据
        vm.dispatch(UiCommand::CloseOverlay, None);
        assert_eq!(vm.ui.screen, ActiveScreen::MainMenu);
        assert!(vm.ui.save_slots[0].exists);
        assert!(
            vm.ui.save_slots[0].thumbnail_png.is_none(),
            "离开读档界面后应立即释放 thumbnail_png"
        );
        assert!(
            vm.save_slot_cache.is_empty(),
            "离开读档界面后应清空 save_slot_cache"
        );

        // 再次进入并读档成功：切入 Dialogue 后同样释放缩略图
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Load), None);
        assert!(vm.ui.save_slots[0].thumbnail_png.is_some());
        vm.dispatch(UiCommand::LoadSlot("1-1".into()), None);
        assert_eq!(vm.ui.screen, ActiveScreen::Dialogue);
        assert!(vm.ui.save_slots[0].thumbnail_png.is_none());
        assert!(vm.save_slot_cache.is_empty());

        drop(vm);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn history_snapshots_enforces_bounded_window_while_preserving_text_log() {
        let total_lines = MAX_HISTORY_SNAPSHOTS + 60;
        let mut script = String::from("label start:\n");
        for i in 0..total_lines {
            script.push_str(&format!("    \"第{i}句对白\"\n"));
        }
        script.push_str("    return\n");

        let mut store = saki_assets::MemoryAssetStore::new();
        store
            .insert_bytes("script.rpy", script.into_bytes())
            .unwrap();
        let save = Box::new(saki_assets::MemorySaveStorage::default());
        let mut vm =
            GameVm::load_from_store(Arc::new(store), save, AudioEngine::new_software(48_000))
                .unwrap();

        vm.dispatch(UiCommand::StartGame, None);
        for _ in 1..total_lines {
            vm.finish_current_typewriter_immediately();
            vm.dispatch(UiCommand::Advance, None);
        }

        assert_eq!(vm.ui.history.len(), total_lines);
        assert_eq!(vm.history_snapshots.len(), total_lines);

        let cutoff = total_lines - MAX_HISTORY_SNAPSHOTS;
        let live_snapshots = vm.history_snapshots.iter().filter(|s| s.is_some()).count();
        assert_eq!(
            live_snapshots, MAX_HISTORY_SNAPSHOTS,
            "仅应保留最近 {MAX_HISTORY_SNAPSHOTS} 条完整 RollbackSnapshot"
        );

        // 超出窗口的早期条目：快照置为 None、can_jump 为 false，但纯文本内容完好保留
        for idx in 0..cutoff {
            assert!(
                vm.history_snapshots[idx].is_none(),
                "早期条目 #{idx} 的快照应已释放"
            );
            assert!(
                !vm.ui.history[idx].can_jump,
                "早期条目 #{idx} 应标记为不可跳转"
            );
            assert_eq!(vm.ui.history[idx].text, format!("第{idx}句对白"));
        }
        // 窗口内的近期条目：快照完整且可跳转
        for idx in cutoff..total_lines {
            assert!(
                vm.history_snapshots[idx].is_some(),
                "窗口内条目 #{idx} 的快照应保留"
            );
            assert!(vm.ui.history[idx].can_jump);
        }

        // 请求跳转到窗口外早期条目会被安全拒绝，不弹窗、不崩溃
        vm.dispatch(UiCommand::RequestHistoryJump(0), None);
        assert!(vm.ui.confirm.is_none());

        // 跳转到窗口内某条目应正常恢复状态并截断历史
        let jump_target = cutoff + 10;
        vm.dispatch(UiCommand::HistoryJump(jump_target), None);
        assert_eq!(vm.ui.history.len(), jump_target + 1);
        assert_eq!(vm.ui.dialogue.full_text, format!("第{jump_target}句对白"));
    }

    #[test]
    fn bug_b1_auto_play_advances_dialogue_and_stops_at_choice_or_manual_advance() {
        let script = r#"
label start:
    "第一句对白"
    "第二句对白"
    menu:
        "选项甲":
            "选择了甲"
            "甲的下一句"
        "选项乙":
            "选择了乙"
    return
"#;
        let mut store = saki_assets::MemoryAssetStore::new();
        store
            .insert_bytes("script.rpy", script.as_bytes().to_vec())
            .unwrap();
        let save = Box::new(saki_assets::MemorySaveStorage::default());
        let mut vm =
            GameVm::load_from_store(Arc::new(store), save, AudioEngine::new_software(48_000))
                .unwrap();

        assert!(
            (vm.ui.settings.auto_forward_time - 1.5).abs() < 0.01,
            "默认自动播放停顿应为 1.5 秒，实为 {}",
            vm.ui.settings.auto_forward_time
        );

        vm.dispatch(UiCommand::StartGame, None);
        assert_eq!(vm.ui.dialogue.full_text, "第一句对白");

        // 开启自动播放：打字机完成后约 1.5 秒自动推进到第二句
        vm.dispatch(UiCommand::ToggleAuto, None);
        assert!(vm.ui.dialogue.auto_mode);
        for _ in 0..30 {
            vm.tick(0.1);
            if vm.ui.dialogue.full_text == "第二句对白" {
                break;
            }
        }
        assert_eq!(
            vm.ui.dialogue.full_text, "第二句对白",
            "开启自动播放后应在合理时间（~1.5s）内自动推进对白"
        );
        assert!(vm.ui.dialogue.auto_mode);

        // 继续 tick 推进到分支选项：遇到分支选项必须自动停止自动播放
        for _ in 0..30 {
            vm.tick(0.1);
            if !vm.ui.choices.is_empty() {
                break;
            }
        }
        assert_eq!(vm.ui.choices.len(), 2);
        assert!(
            !vm.ui.dialogue.auto_mode,
            "遇到分支选项后 auto_mode 必须自动停止"
        );

        // 选项界面下点击 ToggleAuto 不应开启自动播放
        vm.dispatch(UiCommand::ToggleAuto, None);
        assert!(!vm.ui.dialogue.auto_mode);

        // 选中选项后重新开启自动播放，手动 Advance 应停止自动播放
        vm.dispatch(UiCommand::Choose(0), None);
        assert_eq!(vm.ui.dialogue.full_text, "选择了甲");
        vm.dispatch(UiCommand::ToggleAuto, None);
        assert!(vm.ui.dialogue.auto_mode);
        vm.dispatch(UiCommand::Advance, None);
        assert!(
            !vm.ui.dialogue.auto_mode,
            "手动推进对白时应停止自动播放"
        );
    }

    #[test]
    fn bug_b2_jump_to_next_choice_reaches_menu_and_noop_without_choice() {
        assert_eq!(
            parse_ui_action("jump_to_next_choice"),
            Some(UiCommand::JumpToNextChoice)
        );
        assert_eq!(
            parse_ui_action("next_choice"),
            Some(UiCommand::JumpToNextChoice)
        );

        let script = r#"
label start:
    $ flag = True
    "开场第一句"
    pause 10.0
    "中间第二句"
    if flag:
        "条件分支第三句"
    menu:
        "走向终点":
            "终点第一句"
            "终点第二句"
            return
        "另一分支":
            "另一句"
            return
"#;
        let mut store = saki_assets::MemoryAssetStore::new();
        store
            .insert_bytes("script.rpy", script.as_bytes().to_vec())
            .unwrap();
        let save = Box::new(saki_assets::MemorySaveStorage::default());
        let mut vm =
            GameVm::load_from_store(Arc::new(store), save, AudioEngine::new_software(48_000))
                .unwrap();

        vm.dispatch(UiCommand::StartGame, None);
        assert_eq!(vm.ui.dialogue.full_text, "开场第一句");
        assert!(vm.ui.choices.is_empty());

        // 点击「下一个选项」：跳过中间对白与 pause 10.0，精准停在分支选项处
        vm.dispatch(UiCommand::JumpToNextChoice, None);
        assert_eq!(vm.ui.choices.len(), 2);
        assert_eq!(vm.ui.choices[0].caption, "走向终点");
        assert_eq!(vm.ui.dialogue.full_text, "条件分支第三句");
        assert_eq!(vm.ui.dialogue.text, "条件分支第三句");
        assert!(vm.ui.dialogue.typewriter_done);
        assert!(!vm.ui.dialogue.skip_mode);
        assert!(!vm.ui.dialogue.auto_mode);
        let hist: Vec<&str> = vm.ui.history.iter().map(|h| h.text.as_str()).collect();
        assert_eq!(hist, vec!["开场第一句", "中间第二句", "条件分支第三句"]);

        // 选中无后续分支选项的路线后，再次触发「下一个选项」必须保持原状（无操作、不退回主菜单）
        vm.dispatch(UiCommand::Choose(0), None);
        assert_eq!(vm.ui.dialogue.full_text, "终点第一句");
        let pc_before = vm.current_pc();
        assert!(
            !vm.jump_to_next_choice(),
            "后续无可达选项时 jump_to_next_choice 应返回 false"
        );
        assert_eq!(vm.ui.screen, ActiveScreen::Dialogue);
        assert!(vm.ui.in_game);
        assert_eq!(vm.current_pc(), pc_before);
        assert_eq!(vm.ui.dialogue.full_text, "终点第一句");
    }

    #[test]
    fn bug_d_skip_mode_reveals_full_dialogue_text_immediately_on_every_line() {
        let script = r#"
label start:
    "第一句快进测试文本"
    "第二句快进测试文本"
    pause 2.0
    "第三句快进测试文本"
    "第四句快进测试文本"
    menu:
        "停在这里":
            "结束"
    return
"#;
        let mut store = saki_assets::MemoryAssetStore::new();
        store
            .insert_bytes("script.rpy", script.as_bytes().to_vec())
            .unwrap();
        let save = Box::new(saki_assets::MemorySaveStorage::default());
        let mut vm =
            GameVm::load_from_store(Arc::new(store), save, AudioEngine::new_software(48_000))
                .unwrap();

        vm.dispatch(UiCommand::StartGame, None);
        assert_eq!(vm.ui.dialogue.full_text, "第一句快进测试文本");
        assert_eq!(vm.ui.dialogue.visible_chars, 0);
        assert!(vm.ui.dialogue.text.is_empty());

        // 开启强制快进（允许跳过未读）并点击快进：当前句应立即 100% 完整可见
        vm.dispatch(UiCommand::SetSkipUnseen(true), None);
        vm.dispatch(UiCommand::ToggleSkip, None);
        assert!(vm.ui.dialogue.skip_mode);
        assert_eq!(vm.ui.dialogue.text, "第一句快进测试文本");
        assert_eq!(
            vm.ui.dialogue.visible_chars,
            "第一句快进测试文本".chars().count()
        );
        assert!(vm.ui.dialogue.typewriter_done);

        // 模拟每次 tick 超过 55ms 节拍（此前必现每帧空对话框）：逐句快进时每一帧文本都必须 100% 完整非空
        let mut seen = vec![vm.ui.dialogue.text.clone()];
        for _ in 0..8 {
            vm.tick(0.06);
            assert!(
                vm.ui.dialogue.visible,
                "快进期间（含越过 pause 时）对话框不应闪烁为空/隐藏"
            );
            assert!(
                !vm.ui.dialogue.text.is_empty(),
                "快进推进后的对话框文本绝不可为空"
            );
            assert_eq!(
                vm.ui.dialogue.text, vm.ui.dialogue.full_text,
                "快进每句对白必须立即完整显示全文"
            );
            assert_eq!(
                vm.ui.dialogue.visible_chars,
                vm.ui.dialogue.full_text.chars().count()
            );
            assert!(vm.ui.dialogue.typewriter_done);
            if seen.last() != Some(&vm.ui.dialogue.text) {
                seen.push(vm.ui.dialogue.text.clone());
            }
            if !vm.ui.choices.is_empty() {
                break;
            }
        }
        assert_eq!(
            seen,
            vec![
                "第一句快进测试文本",
                "第二句快进测试文本",
                "第三句快进测试文本",
                "第四句快进测试文本",
            ]
        );
        assert_eq!(vm.ui.choices.len(), 1);
    }

    #[test]
    fn bug_a_quick_save_and_quick_load_toast_persists_and_localizes() {
        let script = r#"
label start:
    "第一句存档点"
    "第二句进度"
    return
"#;
        let mut store = saki_assets::MemoryAssetStore::new();
        store
            .insert_bytes("script.rpy", script.as_bytes().to_vec())
            .unwrap();
        let save = Box::new(saki_assets::MemorySaveStorage::default());
        let mut vm =
            GameVm::load_from_store(Arc::new(store), save, AudioEngine::new_software(48_000))
                .unwrap();

        vm.dispatch(UiCommand::StartGame, None);
        assert_eq!(vm.ui.dialogue.full_text, "第一句存档点");

        // 无快速存档时执行快速读档：弹出“没有快速存档”提示且不破坏当前对白
        vm.dispatch(UiCommand::QuickLoad, None);
        let empty_toast = vm.ui.toast.as_ref().expect("无快速存档应显示 toast");
        assert_eq!(empty_toast.message, "没有快速存档");
        assert!(empty_toast.remaining_secs >= 2.0);
        assert_eq!(vm.ui.dialogue.full_text, "第一句存档点");

        // 快速存档：写入有效 toast
        vm.dispatch(UiCommand::QuickSave, None);
        let save_toast = vm.ui.toast.as_ref().expect("快速存档应显示 toast");
        assert_eq!(save_toast.message, "快速存档成功");
        assert!(save_toast.remaining_secs >= 2.0);

        // 推进到第二句后执行快速读档：恢复第一句的同时，toast 必须保留“快速读档成功”且不被快照覆盖清空
        vm.finish_current_typewriter_immediately();
        vm.dispatch(UiCommand::Advance, None);
        assert_eq!(vm.ui.dialogue.full_text, "第二句进度");

        vm.dispatch(UiCommand::QuickLoad, None);
        assert_eq!(vm.ui.dialogue.full_text, "第一句存档点");
        let load_toast = vm
            .ui
            .toast
            .as_ref()
            .expect("快速读档后 toast 不得被快照恢复清空");
        assert_eq!(load_toast.message, "快速读档成功");
        assert!(load_toast.remaining_secs >= 2.0);

        // 持续约 2.6 秒后自然消失
        for _ in 0..10 {
            vm.tick(0.1);
        }
        assert!(vm.ui.toast.is_some(), "1 秒后 toast 仍应可见");
        for _ in 0..20 {
            vm.tick(0.1);
        }
        assert!(vm.ui.toast.is_none(), "超过 3 秒后 toast 应自动消失");

        // 多语言文案校验（繁 / 英 / 日）
        for (lang, expected_save, expected_load) in [
            ("zhc", "快速存檔成功", "快速讀檔成功"),
            ("en", "Quick save completed", "Quick load completed"),
            ("jp", "クイックセーブしました", "クイックロードしました"),
        ] {
            vm.dispatch(UiCommand::SetScriptLanguage(lang.into()), None);
            vm.dispatch(UiCommand::QuickSave, None);
            assert_eq!(
                vm.ui.toast.as_ref().map(|t| t.message.as_str()),
                Some(expected_save)
            );
            vm.dispatch(UiCommand::QuickLoad, None);
            assert_eq!(
                vm.ui.toast.as_ref().map(|t| t.message.as_str()),
                Some(expected_load)
            );
        }
    }

    #[test]
    fn devtools_sks_pose_music_and_canvas_preview_work() {
        let dir = std::env::temp_dir().join(format!(
            "saki_vm_devtools_preview_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/characters")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/backgrounds")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/music")).unwrap();

        std::fs::write(
            dir.join("GameScript/configs/poses.sks"),
            "center: scale=0 xcenter=0.5 ycenter=1.0 anchor=bottomCenter\n\
             pose: scale=1.35 xcenter=0.5 ycenter=0.72 anchor=center\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "aru : \"阿尔\" : aru at pose\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\ncanvas aru_intro_scan\naru \"完成\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("saki.config.json"),
            r#"{
                "hud": { "locations": { "classroom": { "zh": "教室" } } },
                "script_extensions": {
                    "canvases": {
                        "aru_intro_scan": {
                            "kind": "character_pan",
                            "looping": false,
                            "blocking": true,
                            "duration_secs": 3.5,
                            "layers": ["Assets/images/characters/aru-pose1.png"]
                        },
                        "pixel_rain": {
                            "kind": "pixel_rain",
                            "looping": true,
                            "blocking": false,
                            "duration_secs": 4.0
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        std::fs::write(dir.join("Assets/images/characters/aru-pose1.png"), b"png").unwrap();
        std::fs::write(dir.join("Assets/images/characters/aru-happy.png"), b"png").unwrap();
        std::fs::write(dir.join("Assets/images/backgrounds/classroom.png"), b"png").unwrap();
        std::fs::write(dir.join("Assets/music/rain_theme.m4a"), b"m4a").unwrap();

        let save_dir = dir.join("saves");
        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(save_dir).unwrap()),
        )
        .expect("load project");

        // 1. 背景本地化名称解析
        assert_eq!(
            vm.resolve_background_display_name("classroom").as_deref(),
            Some("教室")
        );

        // 2. 音乐枚举（含 .m4a）与实时试听/停止
        let tracks = vm.list_music_tracks();
        assert!(tracks.iter().any(|(p, _)| p.ends_with("rain_theme.m4a")));
        vm.dev_preview_music(Some("rain_theme"));
        assert!(
            vm.current_music_spec()
                .is_some_and(|s| s.ends_with("rain_theme.m4a"))
        );
        vm.dev_preview_music(None);
        assert_eq!(vm.current_music_spec(), None);

        // 3. Canvas 枚举、实时预览与清理
        let canvases = vm.list_catalog_canvases();
        assert_eq!(canvases.len(), 2);
        vm.dev_preview_canvas(Some("pixel_rain"));
        assert_eq!(vm.active_canvas_id(), Some("pixel_rain"));
        assert!(!vm.waiting_canvas, "调试预览 Canvas 不应阻塞交互");
        vm.dev_preview_canvas(None);
        assert_eq!(vm.active_canvas_id(), None);

        // 4. `canvas <id>` 脚本语法自动读取 script_extensions.canvases 预设参数（阻塞扫镜）
        vm.start_new_game();
        assert_eq!(vm.active_canvas_id(), Some("aru_intro_scan"));
        assert!(vm.waiting_canvas, "canvas aru_intro_scan 应按预设 blocking=true 阻塞");

        // 5. dev_set_character 在 None / "default" / "pose" 时使用 pose 而非 center
        for pos in [None, Some("default"), Some("pose")] {
            vm.dev_set_character("aru", &["pose1".into(), "happy".into()], pos, Some("none"));
            let obj = vm
                .scene
                .layers
                .get("master")
                .unwrap()
                .iter()
                .find(|o| o.tag == "aru")
                .unwrap();
            assert_eq!(obj.sks_pose_id.as_deref(), Some("pose"));
            assert!((obj.transform.viewport_height_scale.unwrap_or(0.0) - 1.35).abs() < 1e-3);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sks_pause_and_scene_fade_clears_stale_dialogue_before_new_scene_line() {
        let dir = std::env::temp_dir().join(format!(
            "saki_vm_scene_fade_stale_dialogue_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/backgrounds")).unwrap();
        std::fs::write(
            dir.join("project.json"),
            r#"{"name":"FadeStaleTest","display_name":"FadeStaleTest","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "//chara//\nsys : \"系统\" : sys\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            r#"label start
scene black
fx snowmosaic intensity:0.25 animation:fade
sys "[pass][    5.402718][/pass] powerd: 进入低功耗休眠待机 (S3)......"
fx clear
pause 1.0
scene bg_950_roof_night with fade
"夜晚的风直往身上灌，冷的不行。"
return
"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("Assets/images/backgrounds/bg_950_roof_night.png"),
            b"png",
        )
        .unwrap();

        assert!(
            UiState::is_valid_bind_path("dialogue.visible"),
            "dialogue.visible 必须在合法绑定白名单内"
        );

        let save_dir = dir.join("saves");
        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(save_dir).unwrap()),
        )
        .expect("load project");

        vm.start_new_game();
        vm.dispatch(UiCommand::Advance, None); // 瞬显第一句
        assert!(vm.ui.dialogue.visible);
        assert!(vm.ui.dialogue.text.contains("进入低功耗休眠待机"));
        assert!(vm.ui.resolve_bool("dialogue.has_speaker"));
        assert_eq!(vm.ui.resolve_string("dialogue.speaker"), "系统");

        // 点击推进 -> fx clear -> pause 1.0
        vm.dispatch(UiCommand::Advance, None);
        assert!(!vm.ui.dialogue.visible, "pause 期间 dialogue.visible 应为 false");
        assert!(
            vm.ui.resolve_string("dialogue.text").is_empty(),
            "dialogue.visible=false 时 resolve_string(dialogue.text) 不得泄漏上一句台词"
        );
        assert!(
            vm.ui.resolve_string("dialogue.rich_text").is_empty(),
            "dialogue.visible=false 时 resolve_string(dialogue.rich_text) 不得泄漏上一句台词"
        );
        assert!(
            vm.ui.resolve_string("dialogue.speaker").is_empty(),
            "dialogue.visible=false 时 resolve_string(dialogue.speaker) 不得泄漏上一句说话人"
        );
        assert!(
            !vm.ui.resolve_bool("dialogue.has_speaker"),
            "dialogue.visible=false 时 dialogue.has_speaker 应为 false"
        );

        // 推进 1.1s 结束 pause 1.0，进入 scene bg_950_roof_night with fade（0.4s out + 0.4s in）
        for _ in 0..11 {
            vm.tick(0.1);
        }
        assert!(vm.waiting_transition, "pause 后应进入 scene fade 转场");
        assert!(!vm.ui.dialogue.visible);
        assert!(
            vm.ui.dialogue.text.is_empty()
                && vm.ui.dialogue.full_text.is_empty()
                && vm.ui.dialogue.rich_text.is_empty()
                && vm.ui.dialogue.speaker.is_empty(),
            "切景进入新场景转场时应立即清空上一场景的对白内容与说话人"
        );

        // 推进 0.6s 至 fade-in 阶段（新场景正在显现）：仍不可见且无旧台词
        for _ in 0..6 {
            vm.tick(0.1);
        }
        assert!(vm.waiting_transition);
        assert!(!vm.ui.dialogue.visible);
        assert!(vm.ui.dialogue.text.is_empty());
        assert!(vm.ui.dialogue.full_text.is_empty());

        // 推进 0.3s 完成 fade-in -> 同步进入新场景第一句台词
        for _ in 0..3 {
            vm.tick(0.1);
        }
        assert!(!vm.waiting_transition);
        assert!(vm.ui.dialogue.visible);
        assert_eq!(vm.ui.dialogue.full_text, "夜晚的风直往身上灌，冷的不行。");
        assert!(
            !vm.ui.dialogue.text.contains("进入低功耗休眠待机"),
            "新场景对白开始时不得残留上一句台词"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chapter_complete_and_continue_game_five_scenarios() {
        let dir = std::env::temp_dir().join(format!(
            "saki_vm_chapter_continuation_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();

        std::fs::write(
            dir.join("saki.config.json"),
            r#"{
                "version": 1,
                "chapter_continuations": [
                    {
                        "completed_flags": ["chapter1_completed", "soranouta.chapter1_completed", "achievement.achievement4_cp1end"],
                        "completed_flowchart_nodes": ["chapter_end_chapter1"],
                        "completed_save_prefixes": ["auto_story_chapter_end_chapter1"],
                        "start_label": "cp2_001",
                        "started_flag": "chapter2_started",
                        "next_label_prefixes": ["cp2_", "chapter2"]
                    }
                ]
            }"#,
        )
        .unwrap();
        std::fs::write(dir.join("GameScript/configs/characters.sks"), "n \"旁白\": narrator\n")
            .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\n\"序章开头\"\njump cp1_001\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/cp1_001.sks"),
            "label cp1_001\n\"第一章开头\"\njump cp1_002\n\nlabel cp1_002\n\"第一章中途\"\napi soranouta.chapter.complete id=1\nreturn\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/cp2_001.sks"),
            "label cp2_001\n\"第二章开头\"\njump cp2_002\n\nlabel cp2_002\n\"第二章推进\"\nreturn\n",
        )
        .unwrap();

        let make_vm = |saves_dir: &std::path::Path| {
            GameVm::load_project(
                dir.clone(),
                Box::new(LocalSaveStorage::new(saves_dir.to_path_buf()).unwrap()),
            )
            .expect("load continuation project")
        };

        // 场景 1：纯新玩家（无存档无通关证据）-> has_continue_save == false，ContinueGame 从 start 开新档
        {
            let saves = dir.join("saves_s1");
            let mut vm = make_vm(&saves);
            assert!(!vm.ui.has_continue_save);
            assert!(vm.pending_chapter_continuation().is_none());
            vm.dispatch(UiCommand::ContinueGame, None);
            assert_eq!(vm.ui.dialogue.full_text, "序章开头");
        }

        // 场景 2：第一章中途玩家（存档停在 cp1_002，未通关）-> ContinueGame 读 cp1_002 存档
        {
            let saves = dir.join("saves_s2");
            let mut vm = make_vm(&saves);
            vm.start_from_label(Some("cp1_002".into()));
            assert_eq!(vm.ui.dialogue.full_text, "第一章中途");
            vm.save_to_slot("1-1", None).unwrap();

            let mut vm2 = make_vm(&saves);
            assert!(vm2.ui.has_continue_save);
            assert!(vm2.pending_chapter_continuation().is_none());
            vm2.dispatch(UiCommand::ContinueGame, None);
            assert_eq!(vm2.ui.dialogue.full_text, "第一章中途");
        }

        // 场景 3a：Steam 第一章通关老玩家（通过 chapter.complete 立即落盘），完全无手动存档 -> has_continue_save == true，ContinueGame 无缝进 cp2_001
        {
            let saves = dir.join("saves_s3a");
            let mut vm = make_vm(&saves);
            vm.start_from_label(Some("cp1_002".into()));
            vm.dispatch(UiCommand::Advance, None); // reveal
            vm.dispatch(UiCommand::Advance, None); // 执行 @api soranouta.chapter.complete id=1 后紧接 return
            assert_eq!(vm.ui.screen, ActiveScreen::MainMenu);
            assert_eq!(
                vm.persistent.data.get("chapter1_completed"),
                Some(&Value::Bool(true)),
                "chapter.complete 必须在 return 前持久化 chapter1_completed=true"
            );
            assert!(vm.ui.has_continue_save);

            let mut vm2 = make_vm(&saves);
            assert_eq!(
                vm2.persistent.data.get("chapter1_completed"),
                Some(&Value::Bool(true))
            );
            assert!(vm2.ui.has_continue_save);
            assert!(vm2.pending_chapter_continuation().is_some());
            vm2.dispatch(UiCommand::ContinueGame, None);
            assert_eq!(vm2.ui.dialogue.full_text, "第二章开头");
            assert_eq!(vm2.ui.chapter_title, "第二章");
            assert_eq!(
                vm2.persistent.data.get("chapter2_started"),
                Some(&Value::Bool(true))
            );
        }

        // 场景 3b：Steam 第一章通关老玩家，快存停在 cp1_002 -> ContinueGame 仍直接跳入 cp2_001
        {
            let saves = dir.join("saves_s3b");
            let mut vm = make_vm(&saves);
            vm.start_from_label(Some("cp1_002".into()));
            vm.save_to_slot("quick-1", None).unwrap();
            vm.persistent
                .data
                .insert("chapter1_completed".into(), Value::Bool(true));
            vm.flush_persistent();

            let mut vm2 = make_vm(&saves);
            assert!(vm2.pending_chapter_continuation().is_some());
            vm2.dispatch(UiCommand::ContinueGame, None);
            assert_eq!(vm2.ui.dialogue.full_text, "第二章开头");
        }

        // 场景 4：已有第二章存档（cp2_002）-> ContinueGame 直接读第二章最新存档
        {
            let saves = dir.join("saves_s4");
            let mut vm = make_vm(&saves);
            vm.persistent
                .data
                .insert("chapter1_completed".into(), Value::Bool(true));
            vm.flush_persistent();
            vm.start_from_label(Some("cp2_002".into()));
            vm.save_to_slot("1-1", None).unwrap();

            let mut vm2 = make_vm(&saves);
            assert!(vm2.pending_chapter_continuation().is_none());
            vm2.dispatch(UiCommand::ContinueGame, None);
            assert_eq!(vm2.ui.dialogue.full_text, "第二章推进");
        }

        // 场景 5：已进入过第二章（chapter2_started=true），之后回到第一章存了最新档（cp1_002）-> ContinueGame 读回第一章最新档
        {
            let saves = dir.join("saves_s5");
            let mut vm = make_vm(&saves);
            vm.persistent
                .data
                .insert("chapter1_completed".into(), Value::Bool(true));
            vm.persistent
                .data
                .insert("chapter2_started".into(), Value::Bool(true));
            vm.flush_persistent();
            vm.start_from_label(Some("cp1_002".into()));
            vm.save_to_slot("1-2", None).unwrap();

            let mut vm2 = make_vm(&saves);
            assert!(vm2.pending_chapter_continuation().is_none());
            vm2.dispatch(UiCommand::ContinueGame, None);
            assert_eq!(vm2.ui.dialogue.full_text, "第一章中途");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gallery_only_seen_tracking_empty_safety_and_chapter1_backfill_without_chapter2_spoilers() {
        let dir = std::env::temp_dir().join(format!(
            "saki_vm_gallery_only_seen_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/characters")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/items")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/backgrounds")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/cg")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/stickers")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/music")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/movies")).unwrap();

        // 写入模拟资源（涵盖第 1 章可见与第 2 章剧透资源）
        for rel in [
            "Assets/images/characters/hero-pose1.webp",
            "Assets/images/characters/hero-pose2.webp",
            "Assets/images/characters/hero-normal.webp",
            "Assets/images/characters/hero-smile.webp",
            "Assets/images/characters/hero-sad.webp",
            "Assets/images/characters/rival-pose1.webp",
            "Assets/images/characters/rival-smirk.webp",
            "Assets/images/characters/secret-pose1.webp",
            "Assets/images/characters/secret-evil.webp",
            "Assets/images/items/letter.webp",
            "Assets/images/backgrounds/park-asa.webp",
            "Assets/images/backgrounds/park-yoru.webp",
            "Assets/images/backgrounds/tower-yoru.webp",
            "Assets/images/cg/cg_ch1-pose1.webp",
            "Assets/images/cg/cg_ch1-1.webp",
            "Assets/images/cg/cg_ch1-2.webp",
            "Assets/images/cg/cg_ch2.webp",
            "Assets/stickers/sticker_001.gif",
            "Assets/music/bgm_ch1.ogg",
            "Assets/music/bgm_ch2.ogg",
            "Assets/movies/op_ch1.mp4",
            "Assets/movies/ed_ch2.mp4",
        ] {
            std::fs::write(dir.join(rel), b"fake").unwrap();
        }

        std::fs::write(
            dir.join("saki.config.json"),
            r#"{
                "version": 1,
                "gallery": {
                    "only_seen": true,
                    "character_titles": {
                        "hero": "/zhs 主角/ /en Hero/"
                    },
                    "exclude_characters": ["secret"]
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "n: \"旁白\": narrator\nh: \"/zhs 备用名/ /en Alt/\": hero\nr: \"/zhs 劲敌/ /en Rival/\": rival\ns: \"秘密角色\": secret\nitem_letter: \"信件\": letter\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/cp1_001.sks"),
            r#"label start
scene park-yoru
play music bgm_ch1
show h
show item_letter
h pose1 smile "第一章对话"
cg cg_ch1 pose1 1
movie op_ch1
"第一章结束"
return
"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/cp2_001.sks"),
            r#"label cp2_001
scene tower-yoru
play music bgm_ch2
show r pose1 smirk
show h pose2 sad
show s pose1 evil
cg cg_ch2
movie ed_ch2
"第二章剧透"
return
"#,
        )
        .unwrap();

        // 1. 纯新玩家：only_seen=true 下鉴赏各分类为空（除 stickers 附赠表情包保留），所有操作不越界
        let saves_fresh = dir.join("saves_fresh");
        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(LocalSaveStorage::new(saves_fresh).unwrap()),
        )
        .unwrap();
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Gallery), None);
        assert!(vm.ui.gallery.catalog.cgs.is_empty());
        assert!(vm.ui.gallery.catalog.music.is_empty());
        assert!(vm.ui.gallery.catalog.backgrounds.is_empty());
        assert!(vm.ui.gallery.catalog.scenes.is_empty());
        assert!(vm.ui.gallery.catalog.films.is_empty());
        assert!(vm.ui.gallery.catalog.characters.is_empty());
        assert_eq!(vm.ui.gallery.catalog.stickers.len(), 1);
        // 空列表安全操作检查
        vm.dispatch(UiCommand::GalleryStepPose(1), None);
        vm.dispatch(UiCommand::GallerySelectChar("hero".into()), None);
        vm.dispatch(UiCommand::GalleryOpenPortraitFullscreen, None);
        assert!(vm.ui.gallery.viewer_kind.is_none());
        vm.dispatch(UiCommand::GalleryOpenCg(0), None);
        vm.dispatch(UiCommand::GalleryCgPageDelta(1), None);
        vm.dispatch(UiCommand::GalleryMusicPlayAll, None);

        // 2. 实时游玩第一章：仅记录触发过的素材（含默认 pose/expr、背景仅 yoru 时段、CG 仅 variant 1）
        vm.dispatch(UiCommand::StartGame, None);
        // 推进完整第一章（h pose1 smile -> cg -> movie -> "第一章结束" -> return）
        for _ in 0..40 {
            if vm.ui.screen == ActiveScreen::MainMenu {
                break;
            }
            if vm.ui.video_playing {
                vm.dispatch(UiCommand::SkipVideo, None);
                vm.dispatch(UiCommand::SkipVideo, None);
            } else if vm.waiting_transition {
                vm.tick(0.1);
            } else {
                vm.dispatch(UiCommand::Advance, None);
            }
        }
        assert_eq!(vm.ui.screen, ActiveScreen::MainMenu, "第一章应推进至 return 返回主菜单");
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Gallery), None);

        assert_eq!(vm.ui.gallery.catalog.cgs.len(), 1);
        assert_eq!(vm.ui.gallery.catalog.cgs[0].id, "cg_ch1");
        assert_eq!(vm.ui.gallery.catalog.cgs[0].variants.len(), 1);
        assert_eq!(vm.ui.gallery.catalog.cgs[0].variants[0].id, "1");

        assert_eq!(vm.ui.gallery.catalog.music.len(), 1);
        assert_eq!(vm.ui.gallery.catalog.music[0].id, "bgm_ch1");

        assert_eq!(vm.ui.gallery.catalog.backgrounds.len(), 1);
        assert_eq!(vm.ui.gallery.catalog.backgrounds[0].id, "park");
        assert_eq!(vm.ui.gallery.catalog.backgrounds[0].variants.len(), 1);
        assert_eq!(vm.ui.gallery.catalog.backgrounds[0].variants[0].id, "park-yoru");
        assert_eq!(vm.ui.gallery.catalog.scenes.len(), 1);
        assert_eq!(vm.ui.gallery.catalog.scenes[0].variants.len(), 1);

        assert_eq!(vm.ui.gallery.catalog.films.len(), 1);
        assert_eq!(vm.ui.gallery.catalog.films[0].id, "op_ch1");

        assert_eq!(vm.ui.gallery.catalog.characters.len(), 1);
        let hero = &vm.ui.gallery.catalog.characters[0];
        assert_eq!(hero.id, "hero");
        assert_eq!(hero.title, "主角");
        assert_eq!(hero.outfits.len(), 1);
        assert_eq!(hero.outfits[0].id, "pose1");
        assert!(hero.expressions.iter().any(|e| e.id == "normal"));
        assert!(hero.expressions.iter().any(|e| e.id == "smile"));
        assert!(!hero.expressions.iter().any(|e| e.id == "sad"));
        assert!(!vm.persistent.seen_char_poses.contains_key("letter"));
        assert!(!vm.persistent.seen_char_poses.contains_key("narrator"));

        // 切英文后角色标题自动更新
        vm.dispatch(UiCommand::SetScriptLanguage("en".into()), None);
        assert_eq!(vm.ui.gallery.catalog.characters[0].title, "Hero");

        // 开发者解锁模式显示全部（排除 exclude_characters 的 secret）
        vm.set_dev_unlock_gallery(true);
        assert_eq!(vm.ui.gallery.catalog.cgs.len(), 2);
        assert_eq!(vm.ui.gallery.catalog.characters.len(), 2);
        assert!(!vm.ui.gallery.catalog.characters.iter().any(|c| c.id == "secret"));
        let rival = vm
            .ui
            .gallery
            .catalog
            .characters
            .iter()
            .find(|c| c.id == "rival")
            .unwrap();
        assert_eq!(rival.title, "Rival");
        vm.set_dev_unlock_gallery(false);
        assert_eq!(vm.ui.gallery.catalog.cgs.len(), 1);

        // 3. Steam 老玩家回填：仅持久化 chapter1_completed=true（未设置 seen_gallery_backfill_v1）
        // 回填必须覆盖第一章素材，并严格排除第二章剧透！
        let saves_legacy = dir.join("saves_legacy");
        let legacy_storage = LocalSaveStorage::new(saves_legacy.clone()).unwrap();
        let mut legacy_persistent = PersistentStore::default();
        legacy_persistent
            .data
            .insert("chapter1_completed".into(), Value::Bool(true));
        legacy_persistent.save(&legacy_storage).unwrap();

        let mut vm_old = GameVm::load_project(
            dir.clone(),
            Box::new(LocalSaveStorage::new(saves_legacy).unwrap()),
        )
        .unwrap();
        assert!(vm_old.persistent.seen_gallery_backfill_v1);
        vm_old.dispatch(UiCommand::OpenScreen(ActiveScreen::Gallery), None);

        assert_eq!(vm_old.ui.gallery.catalog.cgs.len(), 1);
        assert_eq!(vm_old.ui.gallery.catalog.cgs[0].id, "cg_ch1");
        assert!(!vm_old.ui.gallery.catalog.cgs.iter().any(|c| c.id == "cg_ch2"));
        assert_eq!(vm_old.ui.gallery.catalog.music.len(), 1);
        assert_eq!(vm_old.ui.gallery.catalog.music[0].id, "bgm_ch1");
        assert_eq!(vm_old.ui.gallery.catalog.backgrounds.len(), 1);
        assert_eq!(vm_old.ui.gallery.catalog.backgrounds[0].id, "park");
        assert_eq!(vm_old.ui.gallery.catalog.films.len(), 1);
        assert_eq!(vm_old.ui.gallery.catalog.films[0].id, "op_ch1");
        assert_eq!(vm_old.ui.gallery.catalog.characters.len(), 1);
        assert_eq!(vm_old.ui.gallery.catalog.characters[0].id, "hero");
        assert!(!vm_old
            .ui
            .gallery
            .catalog
            .characters
            .iter()
            .any(|c| c.id == "rival"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flowchart_supports_chapter2_chinese_titles_and_excludes_cp2_009_rps_loop() {
        let dir = std::env::temp_dir().join(format!(
            "saki_vm_flowchart_ch2_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();

        std::fs::write(dir.join("GameScript/configs/characters.sks"), "n \"旁白\": narrator\n")
            .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            r#"label start
scene prologue
"序章"
jump cp1_001

label cp1_001
scene chapter1
"第一章"
jump cp2_001

label cp2_001
scene chapter2
"第二章开始"
menu
    "宣布出发" cp2_009
    "留在原地" cp2_009
endmenu

label cp2_009
"第二章猜拳"
menu
    "石头" cp2_009
    "剪刀" cp2_009
    "布" cp2_010
endmenu

label cp2_010
"猜拳胜利"
jump cp3_001

label cp3_001
scene chapter3
"第三章开始"
menu
    "Rock" cp3_001
    "Scissors" cp3_001
    "Paper" cp3_end
endmenu

label cp3_end
return
"#,
        )
        .unwrap();

        let saves = dir.join("saves");
        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .unwrap();

        // 验证章节顺序与中文数字标题
        assert!(vm
            .flowchart_graph
            .chapter_order
            .iter()
            .any(|(id, lbl)| id == "chapter1" && lbl == "第一章"));
        assert!(vm
            .flowchart_graph
            .chapter_order
            .iter()
            .any(|(id, lbl)| id == "chapter2" && lbl == "第二章"));
        assert!(vm
            .flowchart_graph
            .chapter_order
            .iter()
            .any(|(id, lbl)| id == "chapter3" && lbl == "第三章"));

        // 验证 cp2_001 的正常分支保留，cp2_009 与 cp3_001 的猜拳自环菜单均被排除
        let ch2_branches: Vec<&flowchart::FlowNode> = vm
            .flowchart_graph
            .nodes
            .values()
            .filter(|n| n.chapter_id == "chapter2" && n.kind == FlowchartNodeKind::Branch)
            .collect();
        assert_eq!(ch2_branches.len(), 1, "第二章应仅保留 cp2_001 正常分支，排除 cp2_009 猜拳");
        assert_eq!(ch2_branches[0].target_label, "cp2_001");

        let ch3_branches: Vec<&flowchart::FlowNode> = vm
            .flowchart_graph
            .nodes
            .values()
            .filter(|n| n.chapter_id == "chapter3" && n.kind == FlowchartNodeKind::Branch)
            .collect();
        assert!(ch3_branches.is_empty(), "通用英文 Rock/Scissors/Paper 猜拳菜单应被排除");

        // 验证章节切换与 chapter_label / chapter_title 映射
        vm.dispatch(UiCommand::FlowchartSetChapter("第二章".into()), None);
        assert_eq!(vm.ui.resolve_string("flowchart.chapter"), "chapter2");
        assert_eq!(vm.ui.resolve_string("flowchart.chapter_label"), "第二章");

        vm.dispatch(UiCommand::FlowchartSetChapter("chapter_3".into()), None);
        assert_eq!(vm.ui.resolve_string("flowchart.chapter"), "chapter3");
        assert_eq!(vm.ui.resolve_string("flowchart.chapter_label"), "第三章");

        vm.start_from_label(Some("cp2_001".into()));
        assert_eq!(vm.ui.chapter_title, "第二章");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sks_load_from_store_rejects_duplicate_images() {
        let mut store = saki_assets::MemoryAssetStore::new();
        store
            .insert_bytes(
                "GameScript/labels/start.sks",
                b"label start\n\"hello\"\nreturn\n".to_vec(),
            )
            .unwrap();
        store
            .insert_bytes("Assets/images/backgrounds/dup.webp", b"fake-webp".to_vec())
            .unwrap();
        store
            .insert_bytes("Assets/images/items/dup.png", b"fake-png".to_vec())
            .unwrap();

        let save = Box::new(saki_assets::MemorySaveStorage::default());
        let err = match GameVm::load_from_store(
            Arc::new(store),
            save,
            AudioEngine::new_software(48_000),
        ) {
            Ok(_) => panic!("images/ 下存在重名图片时 GameVm::load_from_store 必须返回 Err"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("dup"), "错误信息应包含冲突文件名 dup，实际：{msg}");
        assert!(
            msg.contains("Assets/images/backgrounds/dup.webp"),
            "错误信息应包含第一条冲突路径，实际：{msg}"
        );
        assert!(
            msg.contains("Assets/images/items/dup.png"),
            "错误信息应包含第二条冲突路径，实际：{msg}"
        );
    }

    #[test]
    fn punctuation_pause_rules_cover_normal_combined_closing_and_numeric() {
        // 1. 普通标点："你好，世界" -> 仅在显示完 '，' (visible_chars == 3) 之后停顿，绝不在 '，' 之前停顿
        let normal: Vec<char> = "你好，世界".chars().collect();
        assert_eq!(punctuation_pause_duration(&normal, 1), None);
        assert_eq!(punctuation_pause_duration(&normal, 2), None, "绝不在标点之前停顿");
        assert_eq!(punctuation_pause_duration(&normal, 3), Some(0.12));
        assert_eq!(punctuation_pause_duration(&normal, 4), None);
        assert_eq!(punctuation_pause_duration(&normal, 5), None);

        // 2. 组合标点："什么？！真的吗" 与 "等等……！别走" -> 标点组中间不停顿，整组结束停一次
        let combo1: Vec<char> = "什么？！真的吗".chars().collect();
        assert_eq!(punctuation_pause_duration(&combo1, 2), None);
        assert_eq!(punctuation_pause_duration(&combo1, 3), None, "'？'与'！'之间不得停顿");
        assert_eq!(punctuation_pause_duration(&combo1, 4), Some(0.16), "整组'？！'结束后停顿一次");
        assert_eq!(punctuation_pause_duration(&combo1, 5), None);

        let combo2: Vec<char> = "等等……！别走".chars().collect();
        assert_eq!(punctuation_pause_duration(&combo2, 3), None, "第一个'…'后不得停顿");
        assert_eq!(punctuation_pause_duration(&combo2, 4), None, "'…'与'！'之间不得停顿");
        assert_eq!(punctuation_pause_duration(&combo2, 5), Some(0.16), "整组'……！'结束后停顿一次");

        // 3. 闭引号组合："“快跑！”他喊道" -> '！'与'”'之间不停顿，显示完'”'后补停一次
        let quoted: Vec<char> = "“快跑！”他喊道".chars().collect();
        assert_eq!(punctuation_pause_duration(&quoted, 4), None, "'！'与'”'之间不得停顿");
        assert_eq!(punctuation_pause_duration(&quoted, 5), Some(0.16), "显示完'”'之后停顿一次");
        assert_eq!(punctuation_pause_duration(&quoted, 6), None);

        // 句尾闭引号/标点不触发无意义停顿
        let tail_quoted: Vec<char> = "“快跑！”".chars().collect();
        assert_eq!(punctuation_pause_duration(&tail_quoted, 4), None);
        assert_eq!(punctuation_pause_duration(&tail_quoted, 5), None);

        // 4. 数字内符号："温度36.5度，12:30见" -> 36.5 的 '.' 与 12:30 的 ':' 均不停顿，仅 '，' 停顿
        let numeric: Vec<char> = "温度36.5度，12:30见".chars().collect();
        assert_eq!(numeric[4], '.');
        assert_eq!(numeric[7], '，');
        assert_eq!(numeric[10], ':');
        assert_eq!(punctuation_pause_duration(&numeric, 5), None, "小数点36.5不得停顿");
        assert_eq!(punctuation_pause_duration(&numeric, 8), Some(0.12), "逗号正常轻停顿");
        assert_eq!(punctuation_pause_duration(&numeric, 11), None, "时间冒号12:30不得停顿");
    }

    #[test]
    fn vm_typewriter_punctuation_pause_runtime_sequence() {
        let mut store = saki_assets::MemoryAssetStore::new();
        store
            .insert_bytes(
                "GameScript/labels/start.sks",
                concat!(
                    "label start\n",
                    "\"你好，世界\"\n",
                    "\"什么？！真的吗\"\n",
                    "\"等等……！别走\"\n",
                    "\"“快跑！”他喊道\"\n",
                    "\"温度36.5度，12:30见\"\n",
                    "return\n",
                )
                .as_bytes()
                .to_vec(),
            )
            .unwrap();
        let save = Box::new(saki_assets::MemorySaveStorage::default());
        let mut vm = GameVm::load_from_store(
            Arc::new(store),
            save,
            AudioEngine::new_software(48_000),
        )
        .expect("load punctuation pause vm");

        let advance_next_line = |vm: &mut GameVm| {
            if !vm.ui.dialogue.typewriter_done {
                vm.dispatch(UiCommand::Advance, None);
            }
            vm.dispatch(UiCommand::Advance, None);
        };

        vm.dispatch(UiCommand::SetTextCps(50.0), None); // 0.02s/字
        vm.dispatch(UiCommand::SetPunctuationPause(true), None);
        vm.dispatch(UiCommand::StartGame, None);

        // 句 1："你好，世界" -> 推进 2 字("你好") 不停顿，第 3 字('，')后停顿 0.12s
        vm.tick(0.04);
        assert_eq!(vm.ui.dialogue.visible_chars, 2);
        assert_eq!(vm.ui.dialogue.text, "你好");
        vm.tick(0.02);
        assert_eq!(vm.ui.dialogue.visible_chars, 3);
        assert_eq!(vm.ui.dialogue.text, "你好，");
        vm.tick(0.08);
        assert_eq!(vm.ui.dialogue.visible_chars, 3, "显示完'，'之后应在停顿期内");
        vm.tick(0.08);
        assert!(vm.ui.dialogue.visible_chars > 3, "停顿结束后应继续推进后续字");

        // 句 2："什么？！真的吗" -> 4 字("什么？！") 连续吐完不停在 '？' 与 '！' 之间，之后停 0.16s
        advance_next_line(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "什么？！真的吗");
        vm.tick(0.08); // 4 字预算：'什''么''？''！'
        assert_eq!(vm.ui.dialogue.visible_chars, 4);
        assert_eq!(vm.ui.dialogue.text, "什么？！");
        vm.tick(0.10);
        assert_eq!(vm.ui.dialogue.visible_chars, 4, "组合标点'？！'吐完后应统一停顿 0.16s");

        // 句 3："等等……！别走" -> 5 字("等等……！") 连续吐完，不卡在 '…' 与 '！' 之间
        advance_next_line(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "等等……！别走");
        vm.tick(0.10); // 5 字预算："等等……！"
        assert_eq!(vm.ui.dialogue.visible_chars, 5);
        assert_eq!(vm.ui.dialogue.text, "等等……！");
        vm.tick(0.10);
        assert_eq!(vm.ui.dialogue.visible_chars, 5, "组合标点'……！'吐完后应统一停顿 0.16s");

        // 句 4："“快跑！”他喊道" -> 5 字("“快跑！”") 连续吐完，不卡在 '！' 与 '”' 之间
        advance_next_line(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "“快跑！”他喊道");
        vm.tick(0.10); // 5 字预算："“快跑！”"
        assert_eq!(vm.ui.dialogue.visible_chars, 5);
        assert_eq!(vm.ui.dialogue.text, "“快跑！”");
        vm.tick(0.10);
        assert_eq!(vm.ui.dialogue.visible_chars, 5, "闭引号'”'完整出现后应停顿 0.16s");

        // 句 5："温度36.5度，12:30见" -> 连续推进 8 字("温度36.5度，") 不在 36.5 的 '.' 处中断
        advance_next_line(&mut vm);
        assert_eq!(vm.ui.dialogue.full_text, "温度36.5度，12:30见");
        vm.tick(0.08); // 4 字："温度36"
        vm.tick(0.08); // 再 4 字：".5度，"（跨越小数点 '.' 绝不停顿）
        assert_eq!(vm.ui.dialogue.visible_chars, 8);
        assert_eq!(vm.ui.dialogue.text, "温度36.5度，");
        vm.tick(0.08); // 逗号 0.12s 停顿期内
        assert_eq!(vm.ui.dialogue.visible_chars, 8, "逗号处应正常停顿");
        vm.tick(0.04); // 恰好结束逗号 0.12s 停顿
        vm.tick(0.08); // 4 字："12:3"（跨越时间冒号 ':' 绝不停顿）
        vm.tick(0.04); // 2 字："0见"
        assert_eq!(vm.ui.dialogue.text, "温度36.5度，12:30见");
        assert!(vm.ui.dialogue.typewriter_done);
    }

    #[test]
    fn toggle_auto_skip_hide_ui_emit_localized_toast_and_canvas_cues_load() {
        let mut store = saki_assets::MemoryAssetStore::new();
        // 最小合法 16-bit PCM WAV（单声道 8kHz 2 采样）
        let wav: Vec<u8> = {
            let mut b = Vec::with_capacity(48);
            b.extend_from_slice(b"RIFF");
            b.extend_from_slice(&(40u32).to_le_bytes());
            b.extend_from_slice(b"WAVE");
            b.extend_from_slice(b"fmt ");
            b.extend_from_slice(&(16u32).to_le_bytes());
            b.extend_from_slice(&(1u16).to_le_bytes());
            b.extend_from_slice(&(1u16).to_le_bytes());
            b.extend_from_slice(&(8000u32).to_le_bytes());
            b.extend_from_slice(&(16000u32).to_le_bytes());
            b.extend_from_slice(&(2u16).to_le_bytes());
            b.extend_from_slice(&(16u16).to_le_bytes());
            b.extend_from_slice(b"data");
            b.extend_from_slice(&(4u32).to_le_bytes());
            b.extend_from_slice(&[0u8; 4]);
            b
        };
        store
            .insert_bytes("Assets/sound/ui_confirm.wav", wav.clone())
            .unwrap();
        store
            .insert_bytes("Assets/sound/ui_cancel.wav", wav.clone())
            .unwrap();
        store
            .insert_bytes("Assets/sound/ui_toast.wav", wav.clone())
            .unwrap();
        store
            .insert_bytes("Assets/sound/sfx_clock_tick.wav", wav.clone())
            .unwrap();
        store
            .insert_bytes("Assets/sound/sfx_clock_invert.wav", wav.clone())
            .unwrap();
        store
            .insert_bytes("Assets/sound/sfx_linux_static.wav", wav.clone())
            .unwrap();
        store
            .insert_bytes("Assets/sound/sfx_impact_crash.wav", wav.clone())
            .unwrap();
        store
            .insert_bytes("Assets/sound/sfx_linux_key.wav", wav.clone())
            .unwrap();
        store
            .insert_bytes("Assets/sound/sfx_linux_error.wav", wav.clone())
            .unwrap();
        store
            .insert_bytes(
                "saki.config.json",
                br#"{
                    "ui_transition": "matrix_wipe",
                    "audio": {
                        "ui_sounds": {
                            "clock_tick": "Assets/sound/sfx_clock_tick.wav",
                            "clock_invert": "Assets/sound/sfx_clock_invert.wav",
                            "linux_static": "Assets/sound/sfx_linux_static.wav",
                            "impact_crash": "Assets/sound/sfx_impact_crash.wav",
                            "linux_key": "Assets/sound/sfx_linux_key.wav",
                            "linux_error": "Assets/sound/sfx_linux_error.wav"
                        }
                    }
                }"#
                .to_vec(),
            )
            .unwrap();
        store
            .insert_bytes(
                "script.rpy",
                b"label start:\n    \"Line one.\"\n    \"Line two.\"\n    return\n".to_vec(),
            )
            .unwrap();

        let assets: Arc<dyn AssetStore> = Arc::new(store);
        let saves: Box<dyn SaveStorage> = Box::new(saki_assets::MemorySaveStorage::default());
        let mut vm = GameVm::load_from_store(assets, saves, AudioEngine::new()).unwrap();

        // 1. 验证 ui_transition 与全套新音效/伴音正确加载
        assert_eq!(vm.ui.ui_transition.as_deref(), Some("matrix_wipe"));
        assert_eq!(vm.ui_sound_path(UiSoundKind::Confirm), Some("Assets/sound/ui_confirm.wav"));
        assert_eq!(vm.ui_sound_path(UiSoundKind::Cancel), Some("Assets/sound/ui_cancel.wav"));
        assert_eq!(vm.ui_sound_path(UiSoundKind::Toast), Some("Assets/sound/ui_toast.wav"));
        assert_eq!(vm.canvas_sound_path("clock_tick"), Some("Assets/sound/sfx_clock_tick.wav"));
        assert_eq!(vm.canvas_sound_path("clock_invert"), Some("Assets/sound/sfx_clock_invert.wav"));
        assert_eq!(vm.canvas_sound_path("linux_static"), Some("Assets/sound/sfx_linux_static.wav"));
        assert_eq!(vm.canvas_sound_path("impact_crash"), Some("Assets/sound/sfx_impact_crash.wav"));
        assert_eq!(vm.canvas_sound_path("linux_key"), Some("Assets/sound/sfx_linux_key.wav"));
        assert_eq!(vm.canvas_sound_path("linux_error"), Some("Assets/sound/sfx_linux_error.wav"));

        // 2. 验证 ToggleAuto / ToggleSkip / ToggleHideUi 自动弹出中英双语 Toast
        vm.dispatch(UiCommand::StartGame, None);
        vm.ui.settings.script_language = "zhs".into();
        vm.dispatch(UiCommand::ToggleAuto, None);
        assert!(vm.ui.dialogue.auto_mode);
        assert_eq!(
            vm.ui.toast.as_ref().map(|t| t.message.as_str()),
            Some("自动播放：已开启")
        );
        vm.dispatch(UiCommand::ToggleAuto, None);
        assert!(!vm.ui.dialogue.auto_mode);
        assert_eq!(
            vm.ui.toast.as_ref().map(|t| t.message.as_str()),
            Some("自动播放：已关闭")
        );

        vm.ui.settings.script_language = "en".into();
        vm.dispatch(UiCommand::ToggleSkip, None);
        assert!(vm.ui.dialogue.skip_mode);
        assert_eq!(
            vm.ui.toast.as_ref().map(|t| t.message.as_str()),
            Some("Skip Mode: ON")
        );
        vm.dispatch(UiCommand::ToggleSkip, None);
        assert_eq!(
            vm.ui.toast.as_ref().map(|t| t.message.as_str()),
            Some("Skip Mode: OFF")
        );

        vm.dispatch(UiCommand::ToggleHideUi, None);
        assert!(vm.ui.dialogue.hidden);
        assert_eq!(
            vm.ui.toast.as_ref().map(|t| t.message.as_str()),
            Some("UI Hidden")
        );
        vm.dispatch(UiCommand::ToggleHideUi, None);
        assert!(!vm.ui.dialogue.hidden);
        assert_eq!(
            vm.ui.toast.as_ref().map(|t| t.message.as_str()),
            Some("UI Restored")
        );

        // 3. 验证画布节拍伴音推进不崩溃且单调追踪进度
        vm.scene.start_script_canvas("builtin.clock_shift", 3.8, false, true);
        for _ in 0..40 {
            vm.tick(0.08);
        }
        assert!(vm.canvas_cue_last_progress >= 0.52);

        vm.scene.start_script_canvas("builtin.linux_boot", 6.8, false, true);
        for _ in 0..50 {
            vm.tick(0.08);
        }
        assert!(vm.canvas_cue_last_progress >= 0.40);
    }

    #[test]
    fn settings_short_telemetry_binds_are_valid_and_backwards_compatible() {
        for path in [
            "settings.text_cps",
            "settings.text_cps_short",
            "settings.text_speed_short",
            "settings.auto_forward_time",
            "settings.auto_forward_time_short",
            "settings.auto_speed_short",
        ] {
            assert!(
                UiState::is_valid_bind_path(path),
                "UiState::is_valid_bind_path 应识别 {path}"
            );
        }

        let mut ui = UiState::default();
        ui.settings.text_cps = 50.0;
        ui.settings.auto_forward_time = 1.5;
        assert_eq!(ui.resolve_string("settings.text_cps"), "当前速度: 50 字符/秒");
        assert_eq!(ui.resolve_string("settings.text_cps_short"), "50 cps");
        assert_eq!(ui.resolve_string("settings.text_speed_short"), "50 cps");
        assert_eq!(ui.resolve_string("settings.auto_forward_time"), "1.5 秒");
        assert_eq!(ui.resolve_string("settings.auto_forward_time_short"), "1.5 s");
        assert_eq!(ui.resolve_string("settings.auto_speed_short"), "1.5 s");

        ui.settings.text_cps = 200.0;
        assert_eq!(ui.resolve_string("settings.text_cps"), "当前速度: 瞬间");
        assert_eq!(ui.resolve_string("settings.text_speed_short"), "瞬间");
    }

    #[test]
    fn declarative_flowchart_config_enforces_zero_spoiler_placeholders_and_unlocks() {
        let dir = std::env::temp_dir().join(format!(
            "saki_vm_declarative_fc_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::write(dir.join("GameScript/configs/characters.sks"), "n \"旁白\": narrator\n")
            .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            r#"label prologue
"序幕台词"
jump scene_01

label scene_01
"第一段台词"
jump ch1_entry

label ch1_entry
"第一章台词"
return
"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("saki.config.json"),
            r#"{
                "version": 1,
                "flowchart": {
                    "chapters": [
                        { "id": "prologue", "label": "第0章 · 序幕", "always_visible": true, "order": 0 },
                        { "id": "chapter1", "label": "第1章", "always_visible": false, "order": 1 }
                    ],
                    "nodes": [
                        {
                            "id": "n_start",
                            "chapter": "prologue",
                            "kind": "chapter",
                            "label": "00.00 开场节点",
                            "target_label": "prologue",
                            "always_unlocked": true,
                            "x": 0.0,
                            "y": 10.0
                        },
                        {
                            "id": "n_mid",
                            "chapter": "prologue",
                            "kind": "branch",
                            "label": "00.01 保密剧情标题",
                            "target_label": "scene_01",
                            "unlock_on_labels": ["scene_01"],
                            "show_locked_placeholder": true
                        },
                        {
                            "id": "n_hidden_deep",
                            "chapter": "prologue",
                            "kind": "ending",
                            "label": "00.02 深层保密结局",
                            "target_label": "deep_end",
                            "unlock_on_labels": ["deep_end"],
                            "show_locked_placeholder": false
                        },
                        {
                            "id": "ch1_n0",
                            "chapter": "chapter1",
                            "kind": "chapter",
                            "label": "01.00 第一章机密标题",
                            "target_label": "ch1_entry",
                            "unlock_on_labels": ["ch1_entry"],
                            "show_locked_placeholder": true
                        }
                    ],
                    "edges": [
                        { "from": "n_start", "to": "n_mid" },
                        { "from": "n_mid", "to": "n_hidden_deep" }
                    ]
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("project.json"),
            r#"{ "name": "DeclFlowTest", "start_label": "prologue" }"#,
        )
        .unwrap();

        let saves = dir.join("saves");
        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .unwrap();

        // 1. 初始状态：仅 always_visible 章节 prologue 出现在章节下拉中，chapter1 隐藏
        assert_eq!(vm.ui.flowchart.chapters.len(), 1);
        assert_eq!(vm.ui.flowchart.chapters[0].id, "prologue");
        assert_eq!(vm.ui.flowchart.chapters[0].label, "第0章 · 序幕");

        // 2. n_start 已解锁且保留显式坐标；n_mid 为锁定占位（严禁泄露真实标题/label）；n_hidden_deep 完全隐藏
        assert_eq!(vm.ui.flowchart.nodes.len(), 2);
        let n_start = vm.ui.flowchart.nodes.iter().find(|n| n.id == "n_start").unwrap();
        assert!(n_start.unlocked);
        assert!(n_start.clickable);
        assert_eq!(n_start.display_name, "00.00 开场节点");
        assert!((n_start.x - 0.0).abs() < 1e-3 && (n_start.y - 10.0).abs() < 1e-3);

        let n_mid = vm.ui.flowchart.nodes.iter().find(|n| n.id == "n_mid").unwrap();
        assert!(!n_mid.unlocked);
        assert!(!n_mid.clickable);
        assert_eq!(n_mid.display_name, crate::ui_contract::LOCKED_FLOWCHART_PLACEHOLDER);
        assert!(n_mid.target_label.is_empty(), "锁定占位不得泄露 target_label");
        assert!(n_mid.x > n_start.x, "未显式指定坐标时应走 BFS 自动向右排布");
        assert!(
            vm.ui.flowchart.nodes.iter().all(|n| n.id != "n_hidden_deep"),
            "未解锁且非占位的下游节点应完全隐藏"
        );

        // 3. 尝试点击未解锁节点应被拦截并拒绝弹窗
        vm.dispatch(UiCommand::FlowchartRequestJump("n_mid".into()), None);
        assert!(vm.ui.confirm.is_none());

        // 4. 推进剧情到达 scene_01 后：n_mid 解锁显示真实标题，其下游 n_hidden_deep 因父节点已解锁变为 LOCKED 占位
        vm.dispatch(UiCommand::StartGame, None);
        vm.dispatch(UiCommand::Advance, None); // reveal prologue
        vm.dispatch(UiCommand::Advance, None); // jump scene_01
        let n_mid_after = vm.ui.flowchart.nodes.iter().find(|n| n.id == "n_mid").unwrap();
        assert!(n_mid_after.unlocked);
        assert!(n_mid_after.clickable);
        assert_eq!(n_mid_after.display_name, "00.01 保密剧情标题");
        let n_deep_after = vm.ui.flowchart.nodes.iter().find(|n| n.id == "n_hidden_deep").unwrap();
        assert!(!n_deep_after.unlocked);
        assert_eq!(n_deep_after.display_name, crate::ui_contract::LOCKED_FLOWCHART_PLACEHOLDER);

        // 5. 推进到 ch1_entry 后，chapter1 解锁并出现在章节下拉中
        vm.dispatch(UiCommand::Advance, None); // reveal scene_01
        vm.dispatch(UiCommand::Advance, None); // jump ch1_entry
        assert_eq!(vm.ui.flowchart.chapters.len(), 2);
        assert!(vm.ui.flowchart.chapters.iter().any(|c| c.id == "chapter1"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_config_save_slots_per_page_overrides_default_and_paginates() {
        let dir = std::env::temp_dir().join(format!(
            "saki_vm_save_slots_per_page_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::write(
            dir.join("project.json"),
            r#"{"name": "SlotPageTest", "display_name": "槽位分页测试", "engine": "saki_engine2", "start_label": "start"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("saki.config.json"),
            r#"{"version": 1, "save_slots_per_page": 6}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\n\"测试首句\"\nreturn\n",
        )
        .unwrap();

        let saves = dir.join("saves");
        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load project with save_slots_per_page=6");

        assert!(vm.ui.is_sks_project);
        assert_eq!(vm.effective_save_slots_per_page(), 6);
        assert_eq!(vm.ui.save_page, 1);
        assert_eq!(vm.ui.save_slots.len(), 6);
        let p1_ids: Vec<&str> = vm.ui.save_slots.iter().map(|s| s.slot_id.as_str()).collect();
        assert_eq!(p1_ids, vec!["1-1", "1-2", "1-3", "1-4", "1-5", "1-6"]);
        assert_eq!(
            vm.ui.save_slots.iter().map(|s| s.index_in_page).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5, 6]
        );

        // 切换到第 2 页：返回 6 格，slot_id 为 2-1..=2-6，对应全局 7..=12
        vm.dispatch(UiCommand::SetSavePage(2), None);
        assert_eq!(vm.ui.save_page, 2);
        assert_eq!(vm.ui.save_slots.len(), 6);
        let p2_ids: Vec<&str> = vm.ui.save_slots.iter().map(|s| s.slot_id.as_str()).collect();
        assert_eq!(p2_ids, vec!["2-1", "2-2", "2-3", "2-4", "2-5", "2-6"]);
        assert!(vm.ui.save_slots.iter().all(|s| s.page == 2));

        // 存档写入第 2 页第 1 槽位（全局第 7 格）并验证持久化可见
        vm.dispatch(UiCommand::StartGame, None);
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Save), None);
        vm.dispatch(UiCommand::SaveSlot("2-1".into()), None);
        assert!(vm.ui.save_slots[0].exists);
        assert_eq!(vm.ui.save_slots[0].slot_id, "2-1");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave1a_card_flowchart_settings_history_save_and_confirm_contract() {
        let dir = std::env::temp_dir().join(format!(
            "saki_vm_wave1a_contract_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::write(
            dir.join("project.json"),
            r#"{"name": "Wave1ATest", "display_name": "测试作品", "engine": "saki_engine2", "start_label": "start"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("saki.config.json"),
            r#"{
                "version": 1,
                "save_slots_per_page": 6,
                "preview_samples": ["第一句测试预览。", "第二句测试预览。"],
                "flowchart": {
                    "chapters": [
                        {
                            "id": "prologue",
                            "label": "序章",
                            "always_visible": true,
                            "order": 0,
                            "layout": "cards_row",
                            "macro_tag": "prologue"
                        },
                        {
                            "id": "part_01",
                            "label": "第一篇",
                            "always_visible": true,
                            "order": 1,
                            "layout": "cards_grid",
                            "macro_tag": "part_01"
                        },
                        {
                            "id": "part_02",
                            "label": "保密终篇",
                            "order": 2,
                            "layout": "cards_grid",
                            "macro_tag": "part_02",
                            "locked": true,
                            "unlock_on_labels": ["p2_entry"],
                            "locked_label": "？？",
                            "show_when_locked": true
                        }
                    ],
                    "nodes": [
                        {
                            "id": "p1",
                            "chapter": "prologue",
                            "kind": "chapter",
                            "label": "终端唤醒",
                            "target_label": "start",
                            "always_unlocked": true,
                            "code": "00-1",
                            "kicker": "PROLOGUE :: 01",
                            "recap": "系统自检通过，终端启动。",
                            "node_tag": "NODE_00_1",
                            "preview_kind": "terminal",
                            "preview_lines": ["[0.00] boot", "[0.10] mount", "[0.20] ready"]
                        },
                        {
                            "id": "p2",
                            "chapter": "prologue",
                            "kind": "branch",
                            "label": "保密节点标题",
                            "target_label": "scene_p2",
                            "unlock_on_labels": ["scene_p2"],
                            "show_locked_placeholder": true,
                            "code": "00-2",
                            "kicker": "PROLOGUE :: 02",
                            "recap": "绝不可泄露的未解锁简介",
                            "node_tag": "NODE_00_2",
                            "preview_kind": "image",
                            "preview_image": "bg_secret",
                            "preview_badge": "99:99:99"
                        },
                        {
                            "id": "c1",
                            "chapter": "part_01",
                            "kind": "chapter",
                            "label": "第一篇入口",
                            "target_label": "p1_entry",
                            "always_unlocked": true,
                            "code": "01",
                            "kicker": "CHAPTER 01",
                            "recap": "进入第一篇主线。",
                            "node_tag": "NODE_01_1",
                            "preview_kind": "badge",
                            "preview_badge": "00:00:00"
                        },
                        {
                            "id": "c2",
                            "chapter": "part_02",
                            "kind": "chapter",
                            "label": "终篇开端",
                            "target_label": "p2_entry",
                            "unlock_on_labels": ["p2_entry"],
                            "code": "02",
                            "recap": "进入保密终篇。"
                        }
                    ],
                    "edges": [
                        { "from": "p1", "to": "p2" }
                    ]
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\n\"旁白第一句\"\nhero \"角色对白第二句\"\njump scene_p2\n\nlabel scene_p2\n\"到达第二节点\"\njump p2_entry\n\nlabel p1_entry\n\"第一篇开场\"\nreturn\n\nlabel p2_entry\n\"终篇开场\"\nreturn\n",
        )
        .unwrap();

        let saves = dir.join("saves");
        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(LocalSaveStorage::new(saves).unwrap()),
        )
        .expect("load wave1a project");

        // 1. preview_samples 与卡片式流程图初始状态
        assert_eq!(vm.ui.preview_samples, vec!["第一句测试预览。", "第二句测试预览。"]);
        assert_eq!(vm.ui.flowchart.chapters.len(), 3);
        assert_eq!(vm.ui.flowchart.chapters[0].index_padded, "01");
        assert_eq!(vm.ui.flowchart.chapters[0].layout, "cards_row");
        assert!(vm.ui.flowchart.chapters[0].selected);
        assert_eq!(vm.ui.flowchart.chapters[2].id, "part_02");
        assert!(vm.ui.flowchart.chapters[2].locked);
        assert_eq!(vm.ui.flowchart.chapters[2].label, "？？");
        assert!(vm.ui.flowchart.chapters[2].macro_tag.is_empty());
        assert_eq!(
            vm.ui.resolve_string("flowchart.active_macro_text"),
            "#[cfg(arc = \"prologue\")]"
        );
        assert_eq!(vm.ui.resolve_string("flowchart.progress_unlocked_padded"), "02");
        assert_eq!(vm.ui.resolve_string("flowchart.progress_total_padded"), "04");

        // 锁定节点严格零剧透
        let p2 = vm.ui.flowchart.nodes.iter().find(|n| n.id == "p2").unwrap();
        assert!(!p2.unlocked);
        assert_eq!(p2.code, "00-2");
        assert_eq!(p2.display_name, crate::ui_contract::LOCKED_FLOWCHART_PLACEHOLDER);
        assert!(p2.recap.is_empty());
        assert!(p2.preview_image.is_none());
        assert!(p2.preview_lines.is_empty());
        assert!(p2.preview_badge.is_none());
        assert!(p2.kicker.is_empty());

        // 点击锁定章节 -> Toast 且不切章
        vm.dispatch(parse_ui_action("flowchart_chapter:part_02").unwrap(), None);
        assert_eq!(vm.ui.flowchart.chapter, "prologue");
        assert_eq!(
            vm.ui.toast.as_ref().map(|t| t.message.as_str()),
            Some("尚未解锁该篇章")
        );

        // 点击锁定节点 -> Toast 且保持原选中 p1
        vm.dispatch(parse_ui_action("flowchart_select:p2").unwrap(), None);
        assert_eq!(vm.ui.flowchart.selected_node_id.as_deref(), Some("p1"));
        assert_eq!(
            vm.ui.toast.as_ref().map(|t| t.message.as_str()),
            Some("尚未抵达该节点")
        );

        // 切至已解锁章节 part_01 -> 自动选中 c1，更新宏与详情
        vm.dispatch(parse_ui_action("flowchart_chapter:part_01").unwrap(), None);
        assert_eq!(vm.ui.flowchart.chapter, "part_01");
        assert_eq!(vm.ui.flowchart.selected_node_id.as_deref(), Some("c1"));
        assert_eq!(
            vm.ui.resolve_string("flowchart.active_macro_text"),
            "#[cfg(arc = \"part_01\")]"
        );
        assert_eq!(vm.ui.resolve_string("flowchart.selected_code"), "01");
        assert_eq!(vm.ui.resolve_string("flowchart.selected_title"), "第一篇入口");
        assert_eq!(vm.ui.resolve_string("flowchart.selected_recap"), "进入第一篇主线。");
        assert!(vm.ui.resolve_bool("flowchart.selected_can_jump"));

        // FlowchartJumpSelected 弹出动态标题确认框
        vm.dispatch(parse_ui_action("flowchart_jump_selected").unwrap(), None);
        assert_eq!(vm.ui.resolve_string("confirm.title"), "节点跳转");
        assert!(vm.ui.resolve_string("confirm.message").contains('？'));
        assert!(vm.ui.resolve_bool("confirm.has_detail"));
        vm.dispatch(UiCommand::ConfirmCancel, None);

        // 2. 主菜单 preview_clock_shift 演出自动清除
        assert_eq!(vm.ui.screen, ActiveScreen::MainMenu);
        vm.dispatch(parse_ui_action("preview_clock_shift").unwrap(), None);
        assert_eq!(
            vm.ui.script_canvas.as_ref().map(|c| c.id.as_str()),
            Some("builtin.clock_shift")
        );
        for _ in 0..40 {
            vm.tick(0.1);
        }
        assert!(vm.ui.script_canvas.is_none(), "clock_shift 演示结束后应自动清除");

        // 3. 设置页纯数字绑定 + replay_preview + settings_set:aspect_ratio
        vm.ui.settings.text_cps = 50.0;
        vm.ui.settings.auto_forward_time = 1.5;
        vm.ui.settings.dialog_opacity = 0.65;
        vm.ui.settings.master_volume = 0.8;
        vm.ui.settings.music_volume = 0.7;
        vm.ui.settings.sound_volume = 0.6;
        vm.ui.settings.voice_volume = 0.9;
        vm.ui.settings.punctuation_pause = true;
        vm.ui.settings.all_muted = false;
        vm.ui.settings.fullscreen = false;
        vm.ui.settings.active_backend_name = "DirectX 12".into();
        vm.ui.settings.graphics_backend = GraphicsBackendChoice::Auto;
        assert_eq!(vm.ui.resolve_string("settings.text_cps_num"), "50");
        assert_eq!(vm.ui.resolve_string("settings.auto_forward_num"), "1.5");
        assert_eq!(vm.ui.resolve_string("settings.dialog_opacity_num"), "65");
        assert_eq!(vm.ui.resolve_string("settings.master_volume_num"), "80");
        assert_eq!(vm.ui.resolve_string("settings.music_volume_num"), "70");
        assert_eq!(vm.ui.resolve_string("settings.sound_volume_num"), "60");
        assert_eq!(vm.ui.resolve_string("settings.voice_volume_num"), "90");
        assert_eq!(vm.ui.resolve_string("settings.punct_pause_label"), "ON");
        assert_eq!(
            vm.ui.resolve_string("settings.preview_telemetry"),
            "LIVE PREVIEW · 50 CPS · PAUSE: ON"
        );
        assert_eq!(vm.ui.resolve_string("settings.audio_bus_status"), "ACTIVE");
        assert!(vm.ui.resolve_bool("settings.not_all_muted"));
        assert_eq!(vm.ui.resolve_string("settings.display_mode_short"), "WIN");
        assert_eq!(vm.ui.resolve_string("settings.display_mode_tag"), "WINDOWED");
        assert_eq!(
            vm.ui.resolve_string("settings.backend_active_label"),
            "ACTIVE :: AUTO (DX12)"
        );
        assert_eq!(vm.ui.resolve_string("settings.active_backend_upper"), "DX12");
        assert_eq!(vm.ui.resolve_string("settings.backend_tag"), "BACKEND: DX12");
        assert_eq!(vm.ui.resolve_string("settings.parallax_tag"), "PARALLAX: ON");
        assert_eq!(vm.ui.resolve_string("settings.fps_hud_tag"), "FPS HUD: OFF");

        for (raw, expected_upper) in [
            ("DirectX 12", "DX12"),
            ("Vulkan", "VULKAN"),
            ("Metal", "METAL"),
            ("OpenGL", "OPENGL"),
            ("", "AUTO"),
        ] {
            vm.ui.settings.active_backend_name = raw.into();
            assert_eq!(vm.ui.resolve_string("settings.active_backend_upper"), expected_upper);
            assert_eq!(
                vm.ui.resolve_string("settings.backend_tag"),
                format!("BACKEND: {expected_upper}")
            );
        }
        vm.ui.settings.active_backend_name = "DirectX 12".into();

        vm.ui.settings.text_cps = 200.0;
        assert_eq!(vm.ui.resolve_string("settings.text_cps_num"), "MAX");
        vm.ui.settings.graphics_backend = GraphicsBackendChoice::Dx12;
        assert_eq!(vm.ui.resolve_string("settings.backend_active_label"), "ACTIVE :: DX12");
        vm.dispatch(parse_ui_action("settings_set:aspect_ratio:16:10").unwrap(), None);
        assert_eq!(vm.ui.resolve_string("settings.aspect_ratio"), "16:10");
        assert_eq!(vm.ui.resolve_string("settings.resolution_by_aspect"), "1280 × 800");
        vm.dispatch(parse_ui_action("settings_set:aspect_ratio:5:4").unwrap(), None);
        assert_eq!(vm.ui.resolve_string("settings.resolution_by_aspect"), "1280 × 1024");
        vm.dispatch(parse_ui_action("replay_preview").unwrap(), None);
        assert_eq!(vm.ui.preview_replay_seq, 1);

        // 4. 推进剧情触发 p2_entry 自动解锁锁定章 part_02，同时检验回顾筛选
        vm.dispatch(UiCommand::StartGame, None);
        vm.dispatch(UiCommand::Advance, None); // reveal "旁白第一句"
        vm.dispatch(UiCommand::Advance, None); // next -> hero "角色对白第二句"
        vm.dispatch(UiCommand::Advance, None); // reveal hero line
        vm.dispatch(UiCommand::Advance, None); // jump scene_p2
        vm.dispatch(UiCommand::Advance, None); // reveal scene_p2
        vm.dispatch(UiCommand::Advance, None); // jump p2_entry
        let part2 = vm
            .ui
            .flowchart
            .chapters
            .iter()
            .find(|c| c.id == "part_02")
            .unwrap();
        assert!(!part2.locked, "到达 p2_entry 后锁定章 part_02 应自动解锁");
        assert_eq!(part2.label, "保密终篇");

        // 回顾页双筛选
        assert_eq!(vm.ui.resolve_string("history.filter"), "all");
        assert!(vm.ui.resolve_bool("history.is_all"));
        assert!(!vm.ui.resolve_bool("history.is_dialogue"));
        assert_eq!(
            vm.ui.resolve_string("history.macro_text"),
            "#[cfg(filter = \"all\")]"
        );
        let total_hist = vm.ui.history.len();
        assert!(total_hist >= 2);
        vm.dispatch(parse_ui_action("history_filter:dialogue").unwrap(), None);
        assert!(vm.ui.resolve_bool("history.is_dialogue"));
        assert_eq!(
            vm.ui.resolve_string("history.macro_text"),
            "#[cfg(filter = \"dialogue\")]"
        );
        assert_eq!(vm.ui.filtered_history_count(), 1);
        assert_eq!(vm.ui.resolve_string("history.filtered_count_padded"), "01");
        assert_eq!(vm.ui.resolve_string("history.entries_label"), "01 ENTRIES");

        // 5. 存读档格式化与确认弹窗全覆盖
        assert_eq!(vm.ui.resolve_string("save.page_padded"), "01");
        assert_eq!(vm.ui.resolve_string("save.total_pages_padded"), "05");
        assert_eq!(vm.ui.resolve_string("save.page_counter"), "01 / 05");

        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Save), None);
        vm.dispatch(UiCommand::ClickSaveSlot("1-1".into()), None); // 空槽直接保存
        assert!(vm.ui.confirm.is_none());
        vm.dispatch(UiCommand::ClickSaveSlot("1-1".into()), None); // 已有槽弹覆盖确认
        assert_eq!(vm.ui.resolve_string("confirm.title"), "覆盖存档");
        assert!(vm.ui.resolve_string("confirm.message").contains('？'));
        assert!(vm.ui.resolve_bool("confirm.has_detail"));
        vm.dispatch(UiCommand::ConfirmCancel, None);

        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Load), None);
        vm.dispatch(UiCommand::ClickSaveSlot("1-1".into()), None); // 读档弹确认
        assert_eq!(vm.ui.resolve_string("confirm.title"), "读取存档");
        assert!(vm.ui.resolve_string("confirm.message").contains('？'));
        assert!(vm.ui.resolve_bool("confirm.has_detail"));
        vm.dispatch(UiCommand::ConfirmCancel, None);

        vm.dispatch(UiCommand::RequestDeleteSlot("1-1".into()), None);
        assert_eq!(vm.ui.resolve_string("confirm.title"), "删除存档");
        assert!(vm.ui.resolve_bool("confirm.has_detail"));
        assert!(!vm.ui.resolve_string("confirm.detail").trim().is_empty());
        vm.dispatch(UiCommand::ConfirmCancel, None);

        vm.dispatch(UiCommand::RequestResetSettings, None);
        assert_eq!(vm.ui.resolve_string("confirm.title"), "恢复默认");
        assert_eq!(vm.ui.resolve_string("custom.confirm_title"), "恢复默认设置");
        assert!(vm.ui.resolve_bool("confirm.has_detail"));
        assert!(!vm.ui.resolve_string("confirm.detail").trim().is_empty());
        vm.dispatch(UiCommand::ConfirmCancel, None);

        vm.dispatch(UiCommand::RequestReturnToTitle, None);
        assert_eq!(vm.ui.resolve_string("confirm.title"), "返回标题");
        assert!(vm.ui.resolve_bool("confirm.has_detail"));
        assert!(!vm.ui.resolve_string("confirm.detail").trim().is_empty());
        vm.dispatch(UiCommand::ConfirmCancel, None);

        vm.dispatch(UiCommand::RequestHistoryJump(0), None);
        assert_eq!(vm.ui.resolve_string("confirm.title"), "跳转记录");
        assert!(vm.ui.resolve_bool("confirm.has_detail"));
        assert!(!vm.ui.resolve_string("confirm.detail").trim().is_empty());
        vm.dispatch(UiCommand::ConfirmCancel, None);

        vm.dispatch(
            UiCommand::RequestGraphicsBackend(GraphicsBackendChoice::Vulkan),
            None,
        );
        assert_eq!(vm.ui.resolve_string("confirm.title"), "切换渲染后端");
        assert!(vm.ui.resolve_bool("confirm.has_detail"));
        assert!(!vm.ui.resolve_string("confirm.detail").trim().is_empty());
        vm.dispatch(UiCommand::ConfirmCancel, None);

        vm.dispatch(UiCommand::RequestQuit, None);
        assert_eq!(vm.ui.resolve_string("confirm.title"), "退出程序");
        assert!(vm.ui.resolve_string("confirm.message").contains("测试作品"));
        assert!(vm.ui.resolve_bool("confirm.has_detail"));
        assert_eq!(
            vm.ui.resolve_string("confirm.detail"),
            "未保存的当前进度将会丢失。"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hidden_ui_zoom_drag_click_escape_and_indicator_lifecycle() {
        let mut store = saki_assets::MemoryAssetStore::new();
        store
            .insert_bytes(
                "script.rpy",
                b"label start:\n    \"Line 1\"\n    \"Line 2\"\n    \"Line 3\"\n    return\n"
                    .to_vec(),
            )
            .unwrap();
        let assets: Arc<dyn AssetStore> = Arc::new(store);
        let saves: Box<dyn SaveStorage> = Box::new(saki_assets::MemorySaveStorage::default());
        let mut vm = GameVm::load_from_store(assets, saves, AudioEngine::new()).expect("init vm");
        vm.dispatch(UiCommand::StartGame, None);
        assert_eq!(vm.ui.screen, ActiveScreen::Dialogue);
        assert_eq!(vm.ui.dialogue.full_text, "Line 1");
        assert!(!vm.ui.dialogue.hidden);

        // 1. 进入隐藏 UI，滚轮放大 + 倍率角标显示 + 900ms 自动隐藏
        vm.dispatch(UiCommand::ToggleHideUi, None);
        assert!(vm.ui.dialogue.hidden);
        assert!(!vm.ui.dialogue.scene_zoom_indicator_visible);

        assert!(vm.handle_hidden_ui_scroll(640.0, 360.0, 2.0));
        assert!(vm.scene.camera_zoom > 1.3);
        assert!(vm.ui.dialogue.scene_zoom_indicator_visible);
        assert!((vm.ui.dialogue.scene_zoom_indicator_value - vm.scene.camera_zoom).abs() < 1e-5);

        // 500ms 仍在显示期
        for _ in 0..10 {
            vm.tick(0.05);
        }
        assert!(vm.ui.dialogue.scene_zoom_indicator_visible);
        // 再过 450ms（累计 950ms > 900ms）角标自动隐藏
        for _ in 0..9 {
            vm.tick(0.05);
        }
        assert!(!vm.ui.dialogue.scene_zoom_indicator_visible);

        // 2. 共享手势状态机：左键拖拽 > 2px 仅平移与惯性，绝不恢复 UI，且刷新倍率角标
        let mut gesture = HiddenUiGestureState::new();
        gesture.on_pointer_down([640.0, 360.0]);
        gesture.tick(0.016);
        assert_eq!(
            gesture.on_pointer_move([641.0, 360.5]),
            HiddenUiGestureAction::None,
            "位移 <= 2px 尚未进入拖拽态"
        );
        gesture.tick(0.016);
        let pan_act = gesture.on_pointer_move([680.0, 390.0]);
        match pan_act {
            HiddenUiGestureAction::Pan { dx, dy } => {
                assert!(vm.handle_hidden_ui_drag(dx, dy));
            }
            other => panic!("超过 2px 应输出 Pan，实际 {other:?}"),
        }
        assert!(vm.ui.dialogue.scene_zoom_indicator_visible);
        assert!(vm.ui.dialogue.hidden);
        gesture.tick(0.016);
        match gesture.on_pointer_up([680.0, 390.0]) {
            HiddenUiGestureAction::Fling { vx, vy } => {
                let _ = vm.handle_hidden_ui_fling(vx, vy);
            }
            other => panic!("拖拽松手应输出 Fling 而非恢复 UI，实际 {other:?}"),
        }
        assert!(vm.ui.dialogue.hidden, "拖拽松手后必须保持隐藏 UI 状态");

        // 3. 左键单击（位移 <= 2px）恢复 UI、隐藏角标、启动 260ms 复位动画且绝不推进剧情
        gesture.on_pointer_down([500.0, 300.0]);
        gesture.tick(0.016);
        assert_eq!(
            gesture.on_pointer_move([501.0, 301.0]),
            HiddenUiGestureAction::None
        );
        assert_eq!(
            gesture.on_pointer_up([501.0, 301.0]),
            HiddenUiGestureAction::ExitHiddenUi
        );
        vm.dispatch(UiCommand::ExitHiddenUi, None);
        assert!(!vm.ui.dialogue.hidden);
        assert!(!vm.ui.dialogue.scene_zoom_indicator_visible);
        assert!(vm.scene.is_camera_resetting(), "退出隐藏 UI 后应启动 260ms 平滑复位");
        assert_eq!(vm.ui.dialogue.full_text, "Line 1", "单击恢复 UI 绝不推进剧情");

        // 复位中途再次隐藏 UI：瞬归 1.0×
        vm.tick(0.05);
        assert!(vm.scene.is_camera_resetting());
        vm.dispatch(UiCommand::ToggleHideUi, None);
        assert!(vm.ui.dialogue.hidden);
        assert!(!vm.scene.is_camera_resetting());
        assert!((vm.scene.camera_zoom - 1.0).abs() < 1e-6);
        assert_eq!(vm.scene.camera_pan, [0.0, 0.0]);

        // 4. 隐藏态下双指捏合（UiCommand::HiddenUiPinch）同步缩放+平移并刷新 900ms 角标
        vm.dispatch(
            UiCommand::HiddenUiPinch {
                x: 640.0,
                y: 360.0,
                scale_factor: 1.5,
                pan_dx: 24.0,
                pan_dy: -16.0,
            },
            None,
        );
        assert!((vm.scene.camera_zoom - 1.5).abs() < 1e-4);
        assert!(vm.ui.dialogue.scene_zoom_indicator_visible);
        assert!((vm.ui.dialogue.scene_zoom_indicator_value - 1.5).abs() < 1e-4);

        // 5. 隐藏态下放大后，切离对话屏（OpenScreen）也会统一退出隐藏并触发镜头复位，且非隐藏态捏合被忽略
        assert!(vm.handle_hidden_ui_scroll(640.0, 360.0, 3.0));
        assert!(vm.scene.camera_zoom > 1.5);
        vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Settings), None);
        assert!(!vm.ui.dialogue.hidden);
        assert!(!vm.ui.dialogue.scene_zoom_indicator_visible);
        assert!(vm.scene.is_camera_resetting());
        assert!(!vm.handle_hidden_ui_pinch(640.0, 360.0, 1.8, 0.0, 0.0));
    }

    #[test]
    fn hidden_ui_multi_touch_tracker_and_pinch_command_flow() {
        let mut tracker = MultiTouchTracker::new();
        let mut gesture = HiddenUiGestureState::new();

        // 1. 第一指落下 -> 单指进入隐藏 UI 手势态
        assert_eq!(
            tracker.on_touch(1, TouchPhaseKind::Started, [400.0, 360.0]),
            MultiTouchAction::PointerDown { pos: [400.0, 360.0] }
        );
        gesture.on_pointer_down([400.0, 360.0]);
        assert!(gesture.is_pointer_down());

        // 2. 第二指落下 -> 立即取消未完成的单指手势，切入双指捏合会话
        assert_eq!(
            tracker.on_touch(2, TouchPhaseKind::Started, [800.0, 360.0]),
            MultiTouchAction::CancelPointer
        );
        gesture.reset();
        assert!(!gesture.is_pointer_down());
        assert!(tracker.is_in_pinch_session());

        // 3. 左指外扩至 (300, 360) -> 输出锚点 (600, 360)、倍率 1.25、同步平移 (-50, 0)
        match tracker.on_touch(1, TouchPhaseKind::Moved, [300.0, 360.0]) {
            MultiTouchAction::Pinch {
                anchor,
                scale_factor,
                pan_dx,
                pan_dy,
            } => {
                assert!((anchor[0] - 600.0).abs() < 1e-4);
                assert!((anchor[1] - 360.0).abs() < 1e-4);
                assert!((scale_factor - 1.25).abs() < 1e-4);
                assert!((pan_dx + 50.0).abs() < 1e-4);
                assert!(pan_dy.abs() < 1e-4);
            }
            other => panic!("双指外扩应输出 Pinch，实际 {other:?}"),
        }

        // 4. 抬起第二指后保持捏合会话，单指继续滑动无跳变延续平移（scale_factor = 1.0）
        assert_eq!(
            tracker.on_touch(2, TouchPhaseKind::Ended, [800.0, 360.0]),
            MultiTouchAction::None
        );
        assert!(tracker.is_in_pinch_session());
        match tracker.on_touch(1, TouchPhaseKind::Moved, [320.0, 375.0]) {
            MultiTouchAction::Pinch {
                scale_factor,
                pan_dx,
                pan_dy,
                ..
            } => {
                assert!((scale_factor - 1.0).abs() < 1e-6);
                assert!((pan_dx - 20.0).abs() < 1e-4);
                assert!((pan_dy - 15.0).abs() < 1e-4);
            }
            other => panic!("捏合后单指延续移动应输出纯平移 Pinch，实际 {other:?}"),
        }

        // 5. 抬起最后一指：结束捏合会话且绝不输出 PointerUp（防止误触发单击恢复 UI）
        assert_eq!(
            tracker.on_touch(1, TouchPhaseKind::Ended, [320.0, 375.0]),
            MultiTouchAction::None
        );
        assert!(!tracker.is_in_pinch_session());
        assert_eq!(tracker.active_count(), 0);

        // 6. 新一轮单指轻点恢复正常：PointerDown + PointerUp -> ExitHiddenUi
        assert_eq!(
            tracker.on_touch(3, TouchPhaseKind::Started, [500.0, 300.0]),
            MultiTouchAction::PointerDown { pos: [500.0, 300.0] }
        );
        gesture.on_pointer_down([500.0, 300.0]);
        assert_eq!(
            tracker.on_touch(3, TouchPhaseKind::Ended, [500.5, 300.5]),
            MultiTouchAction::PointerUp { pos: [500.5, 300.5] }
        );
        assert_eq!(
            gesture.on_pointer_up([500.5, 300.5]),
            HiddenUiGestureAction::ExitHiddenUi
        );
    }

    #[test]
    fn dialogue_speaker_style_rules_vars_labels_rollback_reset_and_rebuild() {
        let encode = |tag: &str| -> String {
            tag.as_bytes()
                .iter()
                .flat_map(|b| {
                    format!("{b:08b}")
                        .chars()
                        .map(|c| if c == '1' { '-' } else { '\\' })
                        .collect::<Vec<_>>()
                })
                .collect()
        };

        let mut store = saki_assets::MemoryAssetStore::new();
        let config_json = r#"{
            "version": 1,
            "defines": {
                "init_keep_flag": true
            },
            "dialogue_speaker_styles": {
                "guide": {
                    "binary_tag": "ai",
                    "use_default_arrow": false,
                    "rules": [
                        {
                            "when_vars": { "flag_exposed": true, "flag_override_only_tag": true },
                            "binary_tag": "root"
                        },
                        {
                            "when_vars": { "flag_exposed": true },
                            "binary_tag": "admin",
                            "use_default_arrow": true
                        },
                        {
                            "when_label_prefixes": ["arc2_"],
                            "exclude_label_prefixes": ["arc2_flashback"],
                            "binary_tag": "admin",
                            "use_default_arrow": true
                        }
                    ]
                }
            }
        }"#;
        store
            .insert_bytes("saki.config.json", config_json.as_bytes().to_vec())
            .unwrap();
        store
            .insert_bytes(
                "GameScript/configs/characters.sks",
                b"guide : \"Guide\" : guide\n".to_vec(),
            )
            .unwrap();
        let sks_script = r#"label start
guide "揭示前对白"
bool flag_exposed true
guide "揭示后对白"
bool flag_override_only_tag true
guide "部分覆写对白"
guide "第四句用于重建验证"
return

label arc1_001
guide "第一章默认样式"
return

label arc2_001
guide "第二章冷跳兜底"
return

label arc2_flashback_001
guide "第二章回忆排除分支"
return
"#;
        store
            .insert_bytes(
                "GameScript/labels/story.sks",
                sks_script.as_bytes().to_vec(),
            )
            .unwrap();

        let assets: Arc<dyn AssetStore> = Arc::new(store);
        let saves: Box<dyn SaveStorage> = Box::new(saki_assets::MemorySaveStorage::default());
        let mut vm = GameVm::load_from_store(assets, saves, AudioEngine::new()).expect("init vm");

        // 1. when_vars 未命中 -> 命中 -> 首条规则部分覆写继承基础 use_default_arrow
        vm.dispatch(UiCommand::StartGame, None);
        assert_eq!(vm.ui.dialogue.full_text, "揭示前对白");
        assert_eq!(vm.ui.current_label.as_deref(), Some("start"));
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("ai"));
        assert!(!vm.ui.resolve_bool("dialogue.use_default_arrow"));

        vm.dispatch(UiCommand::Advance, None); // reveal
        vm.dispatch(UiCommand::Advance, None); // bool flag_exposed true + "揭示后对白"
        assert_eq!(vm.ui.dialogue.full_text, "揭示后对白");
        assert_eq!(vm.ui.script_bool_vars.get("flag_exposed"), Some(&true));
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("admin"));
        assert!(vm.ui.resolve_bool("dialogue.use_default_arrow"));

        // 存档（flag_exposed=true）
        vm.save_to_slot("1-1", None).expect("save slot 1-1");

        // 推进到“部分覆写对白”：同时满足两条规则，首条命中仅覆写 binary_tag="root"，use_default_arrow 回退为基础 false
        vm.dispatch(UiCommand::Advance, None); // reveal
        vm.dispatch(UiCommand::Advance, None); // bool flag_override_only_tag true + "部分覆写对白"
        assert_eq!(vm.ui.dialogue.full_text, "部分覆写对白");
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("root"));
        assert!(!vm.ui.resolve_bool("dialogue.use_default_arrow"));

        // 2. Rollback 逐步回退：身份标签与箭头随快照变量精确恢复
        vm.dispatch(UiCommand::Rollback, None);
        assert_eq!(vm.ui.dialogue.full_text, "揭示后对白");
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("admin"));
        assert!(vm.ui.resolve_bool("dialogue.use_default_arrow"));

        vm.dispatch(UiCommand::Rollback, None);
        assert_eq!(vm.ui.dialogue.full_text, "揭示前对白");
        assert_ne!(vm.ui.script_bool_vars.get("flag_exposed"), Some(&true));
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("ai"));
        assert!(!vm.ui.resolve_bool("dialogue.use_default_arrow"));

        // 3. 读档恢复（从 flag_exposed=false 状态读回 flag_exposed=true 存档）
        vm.load_from_slot("1-1").expect("load slot 1-1");
        assert_eq!(vm.ui.dialogue.full_text, "揭示后对白");
        assert_eq!(vm.ui.script_bool_vars.get("flag_exposed"), Some(&true));
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("admin"));
        assert!(vm.ui.resolve_bool("dialogue.use_default_arrow"));

        // 4. start_from_label 重置运行期 bool 变量（不残留上一周目变量），保留 initial_vars 与 persistent
        vm.persistent
            .data
            .insert("persist_marker".into(), Value::Bool(true));
        vm.start_from_label(Some("start".into()));
        assert_eq!(vm.ui.dialogue.full_text, "揭示前对白");
        assert!(
            !vm.vars.contains_key("flag_exposed"),
            "start_from_label 必须清除上一周目残留的脚本变量"
        );
        assert_eq!(vm.vars.get("init_keep_flag"), Some(&Value::Bool(true)));
        assert_eq!(
            vm.persistent.data.get("persist_marker"),
            Some(&Value::Bool(true))
        );
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("ai"));
        assert!(!vm.ui.resolve_bool("dialogue.use_default_arrow"));

        // 5. when_label_prefixes 与 exclude_label_prefixes（流程图冷跳兜底与分支隔离）
        vm.start_from_label(Some("arc1_001".into()));
        assert_eq!(vm.ui.current_label.as_deref(), Some("arc1_001"));
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("ai"));
        assert!(!vm.ui.resolve_bool("dialogue.use_default_arrow"));

        vm.start_from_label(Some("arc2_001".into()));
        assert_eq!(vm.ui.current_label.as_deref(), Some("arc2_001"));
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("admin"));
        assert!(vm.ui.resolve_bool("dialogue.use_default_arrow"));

        vm.start_from_label(Some("arc2_flashback_001".into()));
        assert_eq!(vm.ui.current_label.as_deref(), Some("arc2_flashback_001"));
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("ai"));
        assert!(!vm.ui.resolve_bool("dialogue.use_default_arrow"));

        // 6. rebuild_story_state_up_to 重建回退栈时每条快照的 use_default_arrow 准确无误（SksSay）
        vm.start_from_label(Some("arc1_001".into()));
        // 跳转到第 7 行：`guide "第四句用于重建验证"`（前面依次经历 揭示前[false]、揭示后[true]、部分覆写[false]）
        assert!(vm.jump_to_file_line("GameScript/labels/story.sks", 7));
        assert_eq!(vm.ui.dialogue.full_text, "第四句用于重建验证");
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("root"));
        assert!(!vm.ui.resolve_bool("dialogue.use_default_arrow"));
        assert_eq!(vm.rollback_stack.len(), 3);
        assert!(
            !vm.rollback_stack[0].dialogue.use_default_arrow,
            "重放第 1 句（flag_exposed=false）快照应为 false"
        );
        assert!(
            vm.rollback_stack[1].dialogue.use_default_arrow,
            "重放第 2 句（flag_exposed=true）快照应为 true"
        );
        assert!(
            !vm.rollback_stack[2].dialogue.use_default_arrow,
            "重放第 3 句（命中首条仅覆写 tag 规则）快照应为 false"
        );

        // 连续回退验证重建后的快照可无误还原
        vm.dispatch(UiCommand::Rollback, None);
        assert_eq!(vm.ui.dialogue.full_text, "部分覆写对白");
        assert!(!vm.ui.resolve_bool("dialogue.use_default_arrow"));
        vm.dispatch(UiCommand::Rollback, None);
        assert_eq!(vm.ui.dialogue.full_text, "揭示后对白");
        assert!(vm.ui.resolve_bool("dialogue.use_default_arrow"));
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("admin"));
        vm.dispatch(UiCommand::Rollback, None);
        assert_eq!(vm.ui.dialogue.full_text, "揭示前对白");
        assert!(!vm.ui.resolve_bool("dialogue.use_default_arrow"));
        assert_eq!(vm.ui.resolve_string("dialogue.binary_id"), encode("ai"));
    }

    #[test]
    fn rebuild_story_state_up_to_sets_use_default_arrow_for_rpy_say_snapshots() {
        let mut store = saki_assets::MemoryAssetStore::new();
        let config_json = r#"{
            "version": 1,
            "dialogue_speaker_styles": {
                "g": {
                    "binary_tag": "ai",
                    "use_default_arrow": false,
                    "rules": [
                        {
                            "when_vars": { "flag_exposed": true },
                            "binary_tag": "admin",
                            "use_default_arrow": true
                        }
                    ]
                }
            }
        }"#;
        store
            .insert_bytes("saki.config.json", config_json.as_bytes().to_vec())
            .unwrap();
        let rpy_script = r#"define g = Character("Guide")
label start:
    g "Line before"
    $ flag_exposed = True
    g "Line after"
    g "Target line"
    return
"#;
        store
            .insert_bytes("script.rpy", rpy_script.as_bytes().to_vec())
            .unwrap();

        let assets: Arc<dyn AssetStore> = Arc::new(store);
        let saves: Box<dyn SaveStorage> = Box::new(saki_assets::MemorySaveStorage::default());
        let mut vm = GameVm::load_from_store(assets, saves, AudioEngine::new()).expect("init vm");

        assert!(vm.jump_to_file_line("script.rpy", 6));
        assert_eq!(vm.ui.dialogue.full_text, "Target line");
        assert!(vm.ui.resolve_bool("dialogue.use_default_arrow"));
        assert_eq!(vm.rollback_stack.len(), 2);
        assert!(!vm.rollback_stack[0].dialogue.use_default_arrow);
        assert!(vm.rollback_stack[1].dialogue.use_default_arrow);
    }

    #[test]
    fn file_logging_respects_save_storage_sandbox_and_explicit_log_dir() {
        let dir_name = format!("saki_vm_log_sandbox_{}", std::process::id());
        let base = std::env::temp_dir().join(&dir_name);
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(base.join("GameScript/labels")).unwrap();
        std::fs::write(
            base.join("project.json"),
            r#"{"name":"LogSandboxProj","display_name":"Log Sandbox","start_label":"start"}"#,
        )
        .unwrap();
        std::fs::write(
            base.join("GameScript/labels/start.sks"),
            "label start\n\"hello\"\nreturn\n",
        )
        .unwrap();

        // 1. 默认 LocalSaveStorage：日志严格留在 saves 目录内，不得写入宿主 ~/Downloads
        let saves_dir = base.join("saves");
        let mut vm = GameVm::load_project(
            base.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(saves_dir.clone()).unwrap()),
        )
        .unwrap();
        assert_eq!(vm.log_file_path(), Some(saves_dir.join("saki.log")));
        vm.dispatch(UiCommand::SetFileLogging(true), None);
        assert!(saves_dir.join("saki.log").is_file());
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            let escaped = PathBuf::from(home)
                .join("Downloads")
                .join(format!("{dir_name}_saki.log"));
            assert!(
                !escaped.exists(),
                "默认 GameVm 绝不允许在宿主 Downloads 目录创建日志: {}",
                escaped.display()
            );
        }

        // 2. 显式注入外部日志目录（模拟真实 saki_runtime 注入下载目录）：落盘到 <custom_dir>/<prefix>_saki.log，含启动 BOOT 日志
        let explicit_dir = base.join("explicit_downloads");
        std::fs::create_dir_all(&explicit_dir).unwrap();
        let vm_injected = GameVm::load_project_with_log_dir(
            base.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(saves_dir.clone()).unwrap()),
            Some(explicit_dir.clone()),
        )
        .unwrap();
        let injected_log = explicit_dir.join(format!("{dir_name}_saki.log"));
        assert_eq!(vm_injected.log_file_path(), Some(injected_log.clone()));
        assert!(
            injected_log.is_file(),
            "持久化 file_logging=true 且显式注入 log_dir 时，BOOT 日志应直接落盘到注入目录"
        );
        let injected_content = std::fs::read_to_string(&injected_log).unwrap();
        assert!(injected_content.contains("[BOOT]"));

        // 3. 纯内存 MemorySaveStorage（root_dir() == None）：不返回磁盘路径、不写盘、清空 dev_log_file_path
        let mut mem_assets = saki_assets::MemoryAssetStore::default();
        mem_assets
            .insert_bytes(
                "project.json",
                br#"{"name":"MemLogSandbox","display_name":"Mem Sandbox","start_label":"start"}"#
                    .to_vec(),
            )
            .unwrap();
        mem_assets
            .insert_bytes(
                "GameScript/labels/start.sks",
                b"label start\n\"hello\"\nreturn\n".to_vec(),
            )
            .unwrap();
        let mut mem_vm = GameVm::load_from_store(
            Arc::new(mem_assets),
            Box::new(saki_assets::MemorySaveStorage::default()),
            AudioEngine::new_software(48_000),
        )
        .unwrap();
        assert_eq!(mem_vm.log_file_path(), None);
        assert!(!mem_vm.ui.custom.contains_key("dev_log_file_path"));
        mem_vm.dispatch(UiCommand::SetFileLogging(true), None);
        assert!(mem_vm.ui.settings.file_logging);
        assert_eq!(mem_vm.log_file_path(), None);
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            let escaped = PathBuf::from(home)
                .join("Downloads")
                .join("MemLogSandbox_saki.log");
            assert!(
                !escaped.exists(),
                "纯内存存储绝不允许向宿主 Downloads 写日志: {}",
                escaped.display()
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn editor_jump_between_unrelated_scenes_stops_and_syncs_looping_sounds() {
        fn make_const_wav(sample_rate: u32, duration_ms: u32, amp: f32) -> Vec<u8> {
            let channels: u16 = 2;
            let total_frames = (sample_rate as usize * duration_ms as usize) / 1000;
            let data_bytes = total_frames * channels as usize * 2;
            let mut buf = Vec::with_capacity(44 + data_bytes);
            buf.extend_from_slice(b"RIFF");
            buf.extend_from_slice(&((36 + data_bytes) as u32).to_le_bytes());
            buf.extend_from_slice(b"WAVE");
            buf.extend_from_slice(b"fmt ");
            buf.extend_from_slice(&16u32.to_le_bytes());
            buf.extend_from_slice(&1u16.to_le_bytes());
            buf.extend_from_slice(&channels.to_le_bytes());
            buf.extend_from_slice(&sample_rate.to_le_bytes());
            buf.extend_from_slice(&(sample_rate * channels as u32 * 2).to_le_bytes());
            buf.extend_from_slice(&(channels * 2).to_le_bytes());
            buf.extend_from_slice(&16u16.to_le_bytes());
            buf.extend_from_slice(b"data");
            buf.extend_from_slice(&(data_bytes as u32).to_le_bytes());
            let sample = (amp.clamp(-0.95, 0.95) * i16::MAX as f32) as i16;
            let le = sample.to_le_bytes();
            for _ in 0..(total_frames * channels as usize) {
                buf.extend_from_slice(&le);
            }
            buf
        }

        fn wait_sound_count(vm: &GameVm, expected: usize) -> bool {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
            while std::time::Instant::now() < deadline {
                if vm.audio.active_sound_count() == expected {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            vm.audio.active_sound_count() == expected
        }

        let mut store = saki_assets::MemoryAssetStore::default();
        store
            .insert_bytes(
                "project.json",
                br#"{"name":"LoopSfxJumpTest","display_name":"Loop SFX Jump Test","start_label":"rain_scene","extra_asset_roots":["Assets"]}"#
                    .to_vec(),
            )
            .unwrap();
        store
            .insert_bytes("Assets/sound/rain.wav", make_const_wav(48_000, 200, 0.4))
            .unwrap();
        store
            .insert_bytes("Assets/sound/wind.wav", make_const_wav(48_000, 200, 0.3))
            .unwrap();

        // a_rain.sks: 末尾故意不写 return/jump，验证自包含场景 b_sunny.sks 不会被误跨文件回溯串入雨声
        store
            .insert_bytes(
                "GameScript/labels/a_rain.sks",
                b"label rain_scene\nscene #112233\nplay sound rain loop\n\"\xE9\x9B\xA8\xE4\xB8\x80\xE7\x9B\xB4\xE5\x9C\xA8\xE4\xB8\x8B\xE3\x80\x82\"\n\"\xE4\xBB\x8D\xE7\x84\xB6\xE5\x9C\xA8\xE4\xB8\x8B\xE9\x9B\xA8\xE3\x80\x82\"\n"
                    .to_vec(),
            )
            .unwrap();
        // b_sunny.sks: 毫不相干的晴天场景，没有任何循环音效
        store
            .insert_bytes(
                "GameScript/labels/b_sunny.sks",
                b"label sunny_scene\nscene #ffeeaa\n\"\xE9\x98\xB3\xE5\x85\x89\xE6\x98\x8E\xE5\xAA\x9A\xEF\xBC\x8C\xE6\xB2\xA1\xE6\x9C\x89\xE9\x9B\xA8\xE5\xA3\xB0\xE3\x80\x82\"\nreturn\n"
                    .to_vec(),
            )
            .unwrap();
        // c_wind.sks: 另一个带不同循环音效的场景，且后段显式 stop sound
        store
            .insert_bytes(
                "GameScript/labels/c_wind.sks",
                b"label wind_scene\nscene #99bbcc\nplay sound wind loop\n\"\xE5\xB1\xB1\xE9\xA1\xB6\xE9\xA3\x8E\xE5\xBE\x88\xE5\xA4\xA7\xE3\x80\x82\"\nstop sound\n\"\xE8\xBF\x9B\xE5\xB1\x8B\xE5\x90\x8E\xE9\xA3\x8E\xE5\xA3\xB0\xE5\x81\x9C\xE4\xBA\x86\xE3\x80\x82\"\nreturn\n"
                    .to_vec(),
            )
            .unwrap();

        let mut vm = GameVm::load_from_store(
            Arc::new(store),
            Box::new(saki_assets::MemorySaveStorage::default()),
            AudioEngine::new_software(48_000),
        )
        .expect("load loop sfx test project");

        // 1. 进入雨天场景，确认 rain 循环音效已记录且真正在 AudioEngine 中播放
        assert!(vm.jump_to_file_line("GameScript/labels/a_rain.sks", 4));
        assert_eq!(vm.active_looping_sounds().len(), 1);
        assert!(vm.active_looping_sounds()[0].ends_with("rain.wav"));
        assert!(wait_sound_count(&vm, 1), "进入雨天场景后应有 1 条活跃循环音效");

        // 2. 编辑器按行跳转到毫不相干的晴天场景：循环雨声必须立即停止
        assert!(vm.jump_to_file_line("GameScript/labels/b_sunny.sks", 3));
        assert!(vm.ui.dialogue.full_text.contains("阳光明媚"));
        assert!(vm.active_looping_sounds().is_empty());
        assert_eq!(vm.audio.active_sound_count(), 0);
        // 排干 0.15s 淡出缓冲后验证混音彻底静音
        let mut drain = vec![0.0f32; 48_000 / 4 * 2];
        vm.audio.render_mixed_stereo(&mut drain);
        let mut check_silence = vec![0.0f32; 1_024 * 2];
        vm.audio.render_mixed_stereo(&mut check_silence);
        assert!(
            check_silence.iter().all(|&s| s == 0.0),
            "跳到无音效场景后淡出完毕应彻底静音"
        );

        // 3. 回到雨天场景后，通过 jump_to_label 跳转到无关场景 sunny_scene：同样必须停止雨声
        assert!(vm.jump_to_label("rain_scene"));
        assert!(wait_sound_count(&vm, 1));
        assert!(vm.jump_to_label("sunny_scene"));
        assert!(vm.ui.dialogue.full_text.contains("阳光明媚"));
        assert!(vm.active_looping_sounds().is_empty());
        assert_eq!(vm.audio.active_sound_count(), 0);

        // 4. 回到雨天场景后，通过左侧脚本树 jump_to_first_dialogue_in_file 跳转到 b_sunny.sks：同样停止雨声
        assert!(vm.jump_to_label("rain_scene"));
        assert!(wait_sound_count(&vm, 1));
        assert!(vm.jump_to_first_dialogue_in_file("GameScript/labels/b_sunny.sks"));
        assert!(vm.ui.dialogue.full_text.contains("阳光明媚"));
        assert!(vm.active_looping_sounds().is_empty());
        assert_eq!(vm.audio.active_sound_count(), 0);

        // 5. 从雨天场景跳转到带不同循环音效的 c_wind.sks：停掉雨声并切换为风声
        assert!(vm.jump_to_label("rain_scene"));
        assert!(wait_sound_count(&vm, 1));
        assert!(vm.jump_to_file_line("GameScript/labels/c_wind.sks", 4));
        assert_eq!(vm.active_looping_sounds().len(), 1);
        assert!(vm.active_looping_sounds()[0].ends_with("wind.wav"));
        assert!(wait_sound_count(&vm, 1));

        // 6. 跳到 c_wind.sks 中 stop sound 之后的对白，风声停止；再 Rollback 回退则风声恢复
        assert!(vm.jump_to_file_line("GameScript/labels/c_wind.sks", 6));
        assert!(vm.active_looping_sounds().is_empty());
        assert_eq!(vm.audio.active_sound_count(), 0);
        vm.dispatch(UiCommand::Rollback, None);
        assert!(vm.ui.dialogue.full_text.contains("山顶风很大"));
        assert_eq!(vm.active_looping_sounds().len(), 1);
        assert!(vm.active_looping_sounds()[0].ends_with("wind.wav"));
        assert!(wait_sound_count(&vm, 1));

        // 7. 存档与读档同步循环音效：在晴天存档，跳到雨天后再读晴天档，雨声应停止；反之读雨天档恢复雨声
        assert!(vm.jump_to_label("sunny_scene"));
        vm.save_to_slot("sunny", None).unwrap();
        assert!(vm.jump_to_label("rain_scene"));
        assert!(wait_sound_count(&vm, 1));
        vm.save_to_slot("rain", None).unwrap();

        vm.load_from_slot("sunny").unwrap();
        assert!(vm.active_looping_sounds().is_empty());
        assert_eq!(vm.audio.active_sound_count(), 0);

        vm.load_from_slot("rain").unwrap();
        assert_eq!(vm.active_looping_sounds().len(), 1);
        assert!(vm.active_looping_sounds()[0].ends_with("rain.wav"));
        assert!(wait_sound_count(&vm, 1));
    }

    #[test]
    fn only_seen_preserves_full_cg_preview_layers_music_list_and_hot_reload_sync() {
        let tmp = std::env::temp_dir().join(format!(
            "saki_vm_only_seen_cg_preview_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let assets_cg = tmp.join("Assets/images/cg");
        let assets_bgm = tmp.join("Assets/bgm");
        let assets_audio_bgm = tmp.join("Assets/audio/bgm");
        let configs_dir = tmp.join("GameScript/configs");
        let labels_dir = tmp.join("GameScript/labels");
        std::fs::create_dir_all(&assets_cg).unwrap();
        std::fs::create_dir_all(&assets_bgm).unwrap();
        std::fs::create_dir_all(&assets_audio_bgm).unwrap();
        std::fs::create_dir_all(&configs_dir).unwrap();
        std::fs::create_dir_all(&labels_dir).unwrap();

        std::fs::write(
            tmp.join("saki.config.json"),
            r#"{
                "title": "OnlySeenCgPreviewTest",
                "gallery": { "only_seen": true },
                "gallery_unlock": { "hidden_flag": "hidden_unlocked" }
            }"#,
        )
        .unwrap();
        std::fs::write(
            configs_dir.join("characters.sks"),
            "cg4_alias : \"CG4\" : shincg4\n",
        )
        .unwrap();
        std::fs::write(
            labels_dir.join("start.sks"),
            "label start\n    \"hello\"\n",
        )
        .unwrap();

        std::fs::write(assets_cg.join("shincg4-pose1.webp"), b"RIFF0000WEBP").unwrap();
        std::fs::write(assets_cg.join("shincg4-8.webp"), b"RIFF0000WEBP").unwrap();
        std::fs::write(assets_cg.join("cg004a.webp"), b"RIFF0000WEBP").unwrap();
        std::fs::write(assets_cg.join("cg004b.webp"), b"RIFF0000WEBP").unwrap();
        std::fs::write(assets_bgm.join("night_theme.m4a"), b"M4A0").unwrap();
        std::fs::write(assets_audio_bgm.join("rain_loop.ogg"), b"OggS").unwrap();

        let save_dir = tmp.join("saves");
        let mut vm = GameVm::load_project(
            tmp.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(save_dir).unwrap()),
        )
        .expect("load project");

        // 1. gallery.only_seen = true 且未解锁时，可见鉴赏目录为空，但编辑器预览与目录不受污染
        assert!(vm.ui.gallery.catalog.cgs.is_empty());
        assert!(vm.ui.gallery.catalog.music.is_empty());

        let expected_shincg4_8 = vec![
            "Assets/images/cg/shincg4-pose1.webp".to_string(),
            "Assets/images/cg/shincg4-8.webp".to_string(),
        ];
        assert_eq!(vm.resolve_cg_preview_layers("shincg4 8"), expected_shincg4_8);
        assert_eq!(
            vm.resolve_cg_preview_layers("CG4_ALIAS 8"),
            expected_shincg4_8
        );

        let previews = vm.list_catalog_cg_previews();
        let shincg4_8_item = previews
            .iter()
            .find(|item| item.id == "shincg4 8")
            .expect("list_catalog_cg_previews 必须包含未解锁的 shincg4 8");
        assert_eq!(shincg4_8_item.layers, expected_shincg4_8);

        let cg004a_item = previews
            .iter()
            .find(|item| item.id == "cg004a")
            .expect("list_catalog_cg_previews 应包含字母后缀独立变体 cg004a");
        assert_eq!(cg004a_item.layers, vec!["Assets/images/cg/cg004a.webp"]);
        let cg004b_item = previews
            .iter()
            .find(|item| item.id == "cg004b")
            .expect("list_catalog_cg_previews 应包含字母后缀独立变体 cg004b");
        assert_eq!(cg004b_item.layers, vec!["Assets/images/cg/cg004b.webp"]);

        // list_catalog_cgs 与 list_music_tracks 同样读 full_gallery_catalog 与 SksAssetIndex，不受 only_seen 过滤影响
        let cgs = vm.list_catalog_cgs();
        assert!(cgs.iter().any(|(g, specs)| g == "shincg4" && specs.iter().any(|s| s == "shincg4 8")));
        let tracks = vm.list_music_tracks();
        assert!(tracks.iter().any(|(p, _)| p.ends_with("night_theme.m4a")));
        assert!(tracks.iter().any(|(p, _)| p.ends_with("rain_loop.ogg")));

        // 2. dev_set_cg 支持大小写不敏感的 sks_characters 别名，且在舞台合成完整双层
        vm.dev_set_cg("CG4_ALIAS 8", Some("none"));
        let cg_obj = vm
            .scene
            .layers
            .get("master")
            .and_then(|objs| objs.iter().find(|o| o.is_cg))
            .expect("dev_set_cg 应上场 CG");
        let stage_layers: Vec<String> = cg_obj
            .layers
            .iter()
            .filter_map(|l| match &l.source {
                LayerSource::Image(p) => Some(p.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(stage_layers, expected_shincg4_8);

        // 3. 新增 CG 图片并触发 refresh_sks_asset_index：同步刷新 full_gallery_catalog 与预览列表
        std::fs::write(assets_cg.join("shincg5.webp"), b"RIFF0000WEBP").unwrap();
        vm.refresh_sks_asset_index().expect("refresh index");
        assert!(vm.full_gallery_catalog.cgs.iter().any(|c| c.id == "shincg5"));
        assert!(
            vm.list_catalog_cg_previews()
                .iter()
                .any(|item| item.id == "shincg5")
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ending_credits_canvas_advances_cgs_and_clears_on_end() {
        let tmp = std::env::temp_dir().join(format!(
            "saki_vm_ending_credits_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let assets_cg = tmp.join("Assets/images/cg");
        let labels_dir = tmp.join("GameScript/labels");
        let configs_dir = tmp.join("GameScript/configs");
        std::fs::create_dir_all(&assets_cg).unwrap();
        std::fs::create_dir_all(&labels_dir).unwrap();
        std::fs::create_dir_all(&configs_dir).unwrap();
        std::fs::write(assets_cg.join("cg_a.webp"), b"RIFF0000WEBP").unwrap();
        std::fs::write(assets_cg.join("cg_b.webp"), b"RIFF0000WEBP").unwrap();
        std::fs::write(
            tmp.join("project.json"),
            r#"{"name":"EdTest","engine":"saki2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        std::fs::write(
            labels_dir.join("start.sks"),
            "label start\napi canvas.play id=builtin.ending_credits duration=10.0 wait=true clear=true title=\"TEST\" cgs=\"cg_a|cg_b\" credits=\"RoleA::Alice|RoleB::Bob\"\n\"after\"\nreturn\n",
        )
        .unwrap();

        let mut vm = GameVm::load_project(
            tmp.clone(),
            Box::new(LocalSaveStorage::new(tmp.join("saves")).unwrap()),
        )
        .expect("load vm");
        vm.start_new_game();
        assert!(vm.is_waiting_canvas(), "ending_credits 应阻塞 VM");
        assert_eq!(vm.active_canvas_id(), Some("builtin.ending_credits"));

        // 推进到标题阶段（1.0s，进度 0.10）：尚未切换到第一张 CG
        for _ in 0..10 {
            vm.tick(0.1);
        }
        assert!(
            vm.scene
                .layers
                .get("master")
                .is_none_or(|objs| !objs.iter().any(|o| o.is_cg))
        );

        // 再推进 1.0s（总计 2.0s，跨过 0.145）：自动切换为第一张 CG cg_a 并附带 Dissolve 转场
        for _ in 0..10 {
            vm.tick(0.1);
        }
        let has_cg_a = vm
            .scene
            .layers
            .get("master")
            .is_some_and(|objs| objs.iter().any(|o| o.is_cg && o.tag == "cg_a"));
        assert!(has_cg_a, "跨过 0.145 后应自动上场第一张 CG cg_a");
        assert!(
            vm.scene.active_transition.is_some(),
            "切换 CG 时应附带平滑 Dissolve 转场"
        );

        // 再推进 3.5s（总计 5.5s，跨过第二槽位 0.52）：自动切换为 cg_b
        for _ in 0..35 {
            vm.tick(0.1);
        }
        let has_cg_b = vm
            .scene
            .layers
            .get("master")
            .is_some_and(|objs| objs.iter().any(|o| o.is_cg && o.tag == "cg_b"));
        assert!(has_cg_b, "跨过第二槽位后应自动切换为第二张 CG cg_b");

        // 再推进 5.0s（总计 10.5s > 10.0s）：解除阻塞、清理参数并前进到下一句
        for _ in 0..50 {
            vm.tick(0.1);
        }
        assert!(!vm.is_waiting_canvas(), "播完后应自动解除画布阻塞");
        assert!(
            !vm.ui
                .custom
                .contains_key("canvas.builtin.ending_credits.cgs"),
            "结束后应清理自定义画布参数"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn editor_jump_preserves_inherited_bgm_and_looping_sfx_across_scenes_and_multihop_labels() {
        let mut store = saki_assets::MemoryAssetStore::default();
        store
            .insert_bytes(
                "project.json",
                br#"{"name":"CrossSceneAudioJumpTest","display_name":"Cross Scene Audio Jump Test","start_label":"ch1","extra_asset_roots":["Assets"]}"#
                    .to_vec(),
            )
            .unwrap();
        // 最小有效 WAV（避免依赖外部文件）
        let make_wav = || -> Vec<u8> {
            let sr = 48_000u32;
            let frames = 2_400u32;
            let data_bytes = frames * 2;
            let mut wav = Vec::with_capacity(44 + data_bytes as usize);
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
            wav.extend_from_slice(b"WAVE");
            wav.extend_from_slice(b"fmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes());
            wav.extend_from_slice(&sr.to_le_bytes());
            wav.extend_from_slice(&(sr * 2).to_le_bytes());
            wav.extend_from_slice(&2u16.to_le_bytes());
            wav.extend_from_slice(&16u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&data_bytes.to_le_bytes());
            for _ in 0..frames {
                wav.extend_from_slice(&2000i16.to_le_bytes());
            }
            wav
        };
        store
            .insert_bytes("Assets/music/theme_a.wav", make_wav())
            .unwrap();
        store
            .insert_bytes("Assets/music/theme_retry.wav", make_wav())
            .unwrap();
        store
            .insert_bytes("Assets/sound/rain.wav", make_wav())
            .unwrap();

        // ch1: 播放 theme_a 与循环雨声，显式跳转到 ch2 / ch_mid / ch_stop
        store
            .insert_bytes(
                "GameScript/labels/01_ch1.sks",
                b"label ch1\nscene #112233\nplay music theme_a\nplay sound rain loop\n\"ch1 intro\"\njump ch2 if route_b false\njump ch_mid if route_c true\njump ch_stop\n"
                    .to_vec(),
            )
            .unwrap();

        // ch2: 复现 cp2_018 临界点——前 9 句无 scene，第 10 句前切 scene，随后 15 句后跨过 16 句回滚窗口锚点
        let mut ch2 = String::from("label ch2\n");
        for i in 1..=9 {
            ch2.push_str(&format!("\"before scene line {i}\"\n"));
        }
        ch2.push_str("scene #445566\n");
        for i in 10..=26 {
            ch2.push_str(&format!("\"after scene line {i}\"\n"));
        }
        ch2.push_str("stop music\n");
        ch2.push_str("\"after stop music\"\n");
        ch2.push_str("jump ch2_retry if retry_flag true\n");
        ch2.push_str("return\n");
        store
            .insert_bytes("GameScript/labels/02_ch2.sks", ch2.into_bytes())
            .unwrap();

        // ch2_retry: 回跳环边（flow_rank = 2），播放不同曲目并回跳 ch2，绝不应污染 ch2 的主线 BGM
        store
            .insert_bytes(
                "GameScript/labels/03_retry.sks",
                b"label ch2_retry\nscene #990000\nplay music theme_retry\n\"retry\"\njump ch2\n"
                    .to_vec(),
            )
            .unwrap();

        // ch_mid -> ch_leaf: 跨多跳纯切场 label（中间仅有 scene，无 play music）
        store
            .insert_bytes(
                "GameScript/labels/04_mid.sks",
                b"label ch_mid\nscene #223344\n\"mid scene only\"\njump ch_leaf\n".to_vec(),
            )
            .unwrap();
        store
            .insert_bytes(
                "GameScript/labels/05_leaf.sks",
                b"label ch_leaf\nscene #556677\n\"leaf scene only\"\nreturn\n".to_vec(),
            )
            .unwrap();

        // ch_stop -> ch_after_stop: 上游显式 stop music 后再跳转，不应越过 stop music 复活 ch1 的 theme_a
        store
            .insert_bytes(
                "GameScript/labels/06_stop.sks",
                b"label ch_stop\nstop music\nstop sound\nscene #111111\n\"stopped\"\njump ch_after_stop\n"
                    .to_vec(),
            )
            .unwrap();
        store
            .insert_bytes(
                "GameScript/labels/07_after_stop.sks",
                b"label ch_after_stop\nscene #222222\n\"still silent\"\nreturn\n".to_vec(),
            )
            .unwrap();

        let mut vm = GameVm::load_from_store(
            Arc::new(store),
            Box::new(saki_assets::MemorySaveStorage::default()),
            AudioEngine::new_software(48_000),
        )
        .expect("load cross-scene audio jump test project");

        // 1. 跳到 ch2 第 24 句（行号：1 label + 9 say + 1 scene + 15 say = 26）与第 25 句（行号 27，跨过 16 句回滚窗口）
        assert!(vm.jump_to_file_line("GameScript/labels/02_ch2.sks", 26));
        assert!(vm.ui.dialogue.full_text.contains("after scene line 24"));
        assert!(
            vm.current_music_spec()
                .is_some_and(|s| s.ends_with("theme_a.wav")),
            "第 24 句应继承 theme_a，实际: {:?}",
            vm.current_music_spec()
        );
        assert!(
            vm.active_looping_sounds()
                .iter()
                .any(|s| s.ends_with("rain.wav")),
            "第 24 句应继承循环雨声"
        );

        // 2. 紧接着点击第 25 句（行号 27）与第 26 句（行号 28）：BGM 与循环音效必须保持不断，且不被回跳环边 theme_retry 覆盖
        assert!(vm.jump_to_file_line("GameScript/labels/02_ch2.sks", 27));
        assert!(vm.ui.dialogue.full_text.contains("after scene line 25"));
        assert!(
            vm.current_music_spec()
                .is_some_and(|s| s.ends_with("theme_a.wav")),
            "跨过局部 scene 的 16 句锚点后（第 25 句）绝不应停掉继承自上游的 BGM，实际: {:?}",
            vm.current_music_spec()
        );
        assert!(
            vm.active_looping_sounds()
                .iter()
                .any(|s| s.ends_with("rain.wav")),
            "跨过局部 scene 锚点后也应保留显式前驱继承的循环音效"
        );

        assert!(vm.jump_to_file_line("GameScript/labels/02_ch2.sks", 28));
        assert!(vm.ui.dialogue.full_text.contains("after scene line 26"));
        assert!(
            vm.current_music_spec()
                .is_some_and(|s| s.ends_with("theme_a.wav"))
        );

        // 3. 跳到 stop music 之后的第 27 句（行号 30）：音乐停止；执行 Rollback 回退到第 26 句：应恢复 theme_a
        assert!(vm.jump_to_file_line("GameScript/labels/02_ch2.sks", 30));
        assert!(vm.ui.dialogue.full_text.contains("after stop music"));
        assert_eq!(vm.current_music_spec(), None, "stop music 之后应静音");
        vm.dispatch(UiCommand::Rollback, None);
        assert!(vm.ui.dialogue.full_text.contains("after scene line 26"));
        assert!(
            vm.current_music_spec()
                .is_some_and(|s| s.ends_with("theme_a.wav")),
            "回滚到 stop music 之前应通过快照恢复继承的 theme_a，实际: {:?}",
            vm.current_music_spec()
        );

        // 4. 跨多跳纯切场 label（ch1 -> ch_mid -> ch_leaf）：jump_to_file_line 与 jump_to_label 均应继承 theme_a
        assert!(vm.jump_to_file_line("GameScript/labels/05_leaf.sks", 3));
        assert!(vm.ui.dialogue.full_text.contains("leaf scene only"));
        assert!(
            vm.current_music_spec()
                .is_some_and(|s| s.ends_with("theme_a.wav")),
            "多跳纯 scene 中间段不应截断上游 BGM，实际: {:?}",
            vm.current_music_spec()
        );
        assert!(vm.jump_to_label("ch_leaf"));
        assert!(
            vm.current_music_spec()
                .is_some_and(|s| s.ends_with("theme_a.wav")),
            "jump_to_label 到多跳纯 scene 目标也应继承上游 BGM"
        );

        // 5. 上游已显式 stop music / stop sound：跳到后续 label 必须保持静音，不得越过 stop 复活更早曲目
        assert!(vm.jump_to_file_line("GameScript/labels/07_after_stop.sks", 3));
        assert!(vm.ui.dialogue.full_text.contains("still silent"));
        assert_eq!(
            vm.current_music_spec(),
            None,
            "上游已 stop music 时不应越过它复活更早的 theme_a"
        );
        assert!(
            vm.active_looping_sounds().is_empty(),
            "上游已 stop sound 时不应复活更早的循环雨声"
        );
    }

    #[test]
    fn soranouta_cp2_018_editor_jump_keeps_sukuu_bgm_across_line_172_to_174_and_after() {
        let proj = std::path::Path::new("/Library/Afolder/RustProject/Games/SoraNoUta");
        if !proj.join("GameScript/labels/cp2_018.sks").is_file() {
            return;
        }
        let saves = std::env::temp_dir().join(format!(
            "saki_vm_soranouta_bgm_jump_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&saves);
        let mut vm = GameVm::load_project(
            proj.to_path_buf(),
            Box::new(LocalSaveStorage::new(saves.clone()).unwrap()),
        )
        .expect("load SoraNoUta project");

        assert!(vm.jump_to_file_line("GameScript/labels/cp2_018.sks", 172));
        assert!(
            vm.current_music_spec()
                .is_some_and(|s| s.to_ascii_lowercase().contains("sukuu")),
            "cp2_018.sks:172 应播放 sukuu，实际: {:?}",
            vm.current_music_spec()
        );

        assert!(vm.jump_to_file_line("GameScript/labels/cp2_018.sks", 174));
        assert!(
            vm.current_music_spec()
                .is_some_and(|s| s.to_ascii_lowercase().contains("sukuu")),
            "cp2_018.sks:174 切换后必须继续播放 sukuu，实际: {:?}",
            vm.current_music_spec()
        );

        assert!(vm.jump_to_file_line("GameScript/labels/cp2_018.sks", 180));
        assert!(
            vm.current_music_spec()
                .is_some_and(|s| s.to_ascii_lowercase().contains("sukuu")),
            "cp2_018.sks:180 后续片段必须继续播放 sukuu，实际: {:?}",
            vm.current_music_spec()
        );

        // 跳到 stop music（第 330 行）之后的对白应停止音乐，回滚后恢复 sukuu
        assert!(vm.jump_to_file_line("GameScript/labels/cp2_018.sks", 333));
        assert_eq!(
            vm.current_music_spec(),
            None,
            "cp2_018.sks:330 stop music 之后应静音"
        );

        let _ = std::fs::remove_dir_all(&saves);
    }
}
