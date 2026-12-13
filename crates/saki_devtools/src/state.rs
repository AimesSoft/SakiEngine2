//! 共享舞台调试器状态、结构化演出编辑动作与 `.sks` / `.rpy` 指令生成器。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use chrono::Local;
use saki_assets::{EditorCharacterPoseRule, EditorConfig, EditorCustomTabKind};
use saki_vm::{
    AnimationCatalogInfo, CanvasCatalogInfo, GameVm, LayeredImageCatalogInfo, PoseCatalogInfo,
};

/// 舞台调试器顶部分页（九大内置板块 + 项目 JSON 自定义扩展 Tab）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevTab {
    /// 当前角色（切换对白说话人 / 旁白）
    Speaker,
    /// 差分（立绘姿势 + 第一层表情 + 第二层叠加差分）
    Expression,
    /// 站位（`poses.sks` 全部站位预设 + 16:9 迷你舞台预览）
    Pose,
    /// 背景（可视化缩略图网格 + 本地化地名）
    Background,
    /// 音乐（实时试听 + 曲目卡片网格）
    Music,
    /// 音效（实时试听 + 循环开关 + 音效卡片网格）
    Sound,
    /// 画布（扫镜 / 像素雨 / 暗角纱幕等自定义画布实时预览）
    Canvas,
    /// 动画（`animation.sks` 全部预设 + 当前立绘实时演示）
    Animation,
    /// 日志
    Logs,
    /// 项目自定义扩展 Tab（索引指向 `DevToolsState::custom_tabs`）
    Custom(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PoseFilter {
    #[default]
    All,
    Center,
    Zoom,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnippetKind {
    Speaker,
    Character,
    Pose,
    Background,
    Cg,
    Music,
    Sound,
    Canvas,
    Animation,
    Cinematic,
    CustomTab(usize),
}

/// 与 `saki_code_editor::SksStudioEdit` 一一对应的结构化剧本编辑指令，
/// 供双击卡片或点击底部「插入当前行」直接改写/前置替换插入剧本并自动重载。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StudioEditOp {
    /// 切换当前对话行说话人；`None` 表示切换为旁白（剥离引号前角色前缀）。
    SwitchSpeaker { char_id: Option<String> },
    /// 切换角色姿势与差分（说话人匹配则原地改写当前对话行，否则向上替换同演出块内 `show` 或前置插入 `show`）。
    SwitchExpression {
        char_id: String,
        aliases: Vec<String>,
        pose: Option<String>,
        expr_layer1: Option<String>,
        clear_layer1: bool,
        expr_layer2: Option<String>,
        clear_layer2: bool,
        default_pos: Option<String>,
    },
    /// 在当前对白/旁白行尾安全追加、替换或清除指定标签组内的标签（如主角对话框头像差分）。
    SetDialogueTag {
        tag: Option<String>,
        managed_tags: Vec<String>,
        preserve_dense_fast_prefix: bool,
        midline_switch_tags: Vec<String>,
    },
    /// 在当前演出位置前置插入一条 `.sks` 指令（用于项目自定义指令预设 Tab）。
    InsertCommand { command: String },
    /// 切换当前 CG / CG 差分（向上替换同演出块内 `cg` 行并保留尾部参数，否则在当前对话前插入 `cg`）。
    SwitchCg { cg_spec: String },
    /// 切换背景（向上替换同演出块内 `scene`/`movie` 并保留尾部参数，否则在当前对话前插入 `scene`）。
    SwitchBackground { bg_name: String },
    /// 切换背景音乐（`None` 表示 `stop music`）。
    SwitchMusic { music_name: Option<String> },
    /// 切换/插入音效（`None` 表示 `stop sound`；`looping` 为 `true` 时附加 `loop`）。
    SwitchSound {
        sound_name: Option<String>,
        looping: bool,
    },
    /// 切换画布特效/覆盖层（`None` 表示 `hide canvas`）。
    SwitchCanvas { canvas_id: Option<String> },
    /// 切换站位：优先原地改写当前/锚定说话人对话行或同演出块内 `show` 行的 `at <pose_id>`，
    /// 仅当同演出块无可用说话人行或 `show` 行时才前置插入 `show`。
    SwitchPose {
        pose_id: String,
        char_id: Option<String>,
        aliases: Vec<String>,
        attrs: Vec<String>,
        explicit_char: bool,
    },
    /// 切换/插入角色动画：优先原地改写当前/锚定说话人对话行或同演出块内 `show` 行的 `an <anim_name>`，
    /// 仅当同演出块无可用说话人行或 `show` 行时才前置插入 `show`。
    SwitchAnimation {
        anim_name: String,
        char_id: Option<String>,
        aliases: Vec<String>,
        attrs: Vec<String>,
        default_pos: Option<String>,
        explicit_char: bool,
    },
}

/// 当前舞台上可见立绘角色的实时状态快照，用于「差分」Tab 标注在场状态与切角色时无损恢复差分/站位。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageCharSnapshot {
    pub tag: String,
    pub resource_id: Option<String>,
    pub pose: Option<String>,
    pub expression: Option<String>,
    pub pose_id: Option<String>,
    pub attributes: Vec<String>,
    pub auto_position: bool,
    pub x_milli: i32,
    pub zorder: i32,
}

/// 「当前角色」可视化网格卡片条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeakerCardInfo {
    /// 角色 ID（如 `"aru"` / `"lh"` / `"x"`）。
    pub id: String,
    /// 界面显示名（来自 `characters.sks` 或 `CharacterDef`）。
    pub display_name: String,
    /// 关联立绘资源 ID（无立绘或 `"narrator"` 时为空）。
    pub resource_id: String,
    /// 共享同一角色/槽位的全部别名 ID。
    pub aliases: Vec<String>,
    /// 默认定位姿势 ID（来自 `characters.sks`）。
    pub default_pose_id: Option<String>,
    /// 角色头像缩略图图层路径（已按绘制顺序排列）。
    pub portrait_layers: Vec<String>,
}

/// 「背景」可视化网格卡片条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundCardInfo {
    /// 脚本背景 ID（如 `"room"` / `"station-night"` / `"bg home"`）。
    pub id: String,
    /// 本地化中文地名（来自 `project_config.hud.locations`）或清洁资源名。
    pub display_name: String,
    /// 真实图片资源路径（供缩略图渲染）。
    pub image_path: Option<String>,
}

/// 项目自定义编辑器扩展 Tab 中的已解析卡片条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCustomTabItem {
    pub tag: String,
    pub label: String,
    pub preview_path: Option<String>,
    pub split_preview_paths: Option<[String; 2]>,
    pub command: Option<String>,
}

/// 项目自定义编辑器扩展 Tab 的已解析运行时状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCustomTab {
    pub id: String,
    pub title: String,
    pub kind: EditorCustomTabKind,
    pub insert_after: Option<String>,
    pub allow_clear: bool,
    pub clear_label: String,
    pub clear_preview_path: Option<String>,
    pub items: Vec<ResolvedCustomTabItem>,
    pub managed_tags: Vec<String>,
    pub midline_switch_tags: Vec<String>,
    /// 当前面板选中的条目 tag；`None` 表示选中了「默认 / 清除」卡或尚未选中。
    pub selected_tag: Option<String>,
    /// 当前舞台实时激活的条目 tag（用于在卡片右上角标注绿色圆点）。
    pub active_stage_tag: Option<String>,
}

#[derive(Debug, Clone)]
pub enum DevToolsAction {
    /// 双击可视化卡片或点击「插入当前行」触发的结构化剧本改写/插入动作。
    ApplyStudioEdit(StudioEditOp),
    /// 自定义 Tab（主角差分 / 对白标签）单击实时预览当前对话框头像或行尾标签。
    PreviewDialogueTag {
        tab_idx: usize,
        tag: Option<String>,
        managed_tags: Vec<String>,
        preserve_dense_fast_prefix: bool,
    },
    /// 音乐卡片单击实时试听（`None` 为停止音乐）。
    PreviewMusic(Option<String>),
    /// 切换 Tab 或按 Esc 时还原试听前的原 BGM。
    RestoreMusicPreview,
    /// 音效卡片单击实时试听（`track = None` 为停止音效）。
    PreviewSound {
        track: Option<String>,
        looping: bool,
    },
    /// 切换 Tab、按 Esc 或关闭抽屉时停止试听音效并还原原循环音效。
    RestoreSoundPreview,
    /// 画布卡片单击实时舞台预览（`None` 为隐藏画布）。
    PreviewCanvas(Option<String>),
    /// 切换 Tab 或按 Esc 时还原预览前的原画布。
    RestoreCanvasPreview,
    /// 动画卡片单击/重播：用当前舞台立绘（或当前/默认角色立绘）实时播放动画预设。
    PreviewAnimation {
        name: String,
        char_tag: Option<String>,
        attrs: Vec<String>,
        position: String,
    },
    /// 切换 Tab、按 Esc 或点击复位时停止动画预览并还原角色基准姿态。
    RestoreAnimationPreview,
    /// 站位卡片单击：在当前舞台实时预览指定 `poses.sks` 站位预设。
    PreviewPose {
        pose_id: String,
        char_tag: Option<String>,
    },
    /// 切换 Tab、按 Esc、关闭抽屉或点击复位时还原站位预览。
    RestorePosePreview,
    /// 在 Studio 工作台打开站位编辑器（`None` 为新建，`Some(id)` 为编辑已有站位）。
    OpenPoseEditor { pose_id: Option<String> },
    /// 在 Studio 工作台打开动画编辑器（`None` 为新建，`Some(name)` 为编辑已有动画）。
    OpenAnimationEditor { anim_name: Option<String> },
    ApplyBackground {
        name: String,
        lighting: String,
        transition: String,
    },
    ApplyCharacter {
        tag: String,
        attrs: Vec<String>,
        position: String,
        transition: String,
    },
    ClearCharacter(Option<String>),
    ApplyCg {
        name: String,
        transition: String,
    },
    ApplyCinematic {
        clip_id: Option<String>,
        opacity: f32,
    },
    PlayMusic(String),
    StopMusic,
    PlaySound {
        path: String,
        looping: bool,
    },
    StopSound,
    JumpLabel(String),
    SetVar {
        key: String,
        value: String,
    },
    HotReload,
    ReturnToTitle,
    ToggleAutoReload(bool),
    CopySnippet(String),
    InsertSnippet {
        snippet: String,
        auto_save_reload: bool,
    },
    CloseDrawer,
}

#[derive(Debug, Clone)]
pub struct DevToolsState {
    pub open: bool,
    pub tab: DevTab,
    pub snippet_kind: SnippetKind,

    // 1. 当前角色（Speaker）目录与状态
    pub speakers: Vec<SpeakerCardInfo>,
    /// 当前在面板选中的说话人 ID（`None` = 旁白）。
    pub selected_speaker_id: Option<String>,
    /// 当前游戏舞台对白实际说话人 ID（`None` = 旁白）。
    pub active_stage_speaker_id: Option<String>,

    // 2. 差分（Expression）目录与状态
    pub characters: Vec<LayeredImageCatalogInfo>,
    pub char_display_names: BTreeMap<String, String>,
    pub char_resource_ids: BTreeMap<String, String>,
    pub char_aliases: BTreeMap<String, Vec<String>>,
    pub char_default_poses: BTreeMap<String, String>,
    pub char_idx: usize,
    pub char_group_selections: BTreeMap<String, usize>,
    pub char_standalone_selected: BTreeSet<String>,
    /// 当前生效定位姿势 ID（SKS 默认 `"pose"` 或角色 `default_pose_id`，绝不默认 `"center"`）。
    pub char_position: String,
    pub transition: String, // "none" | "dissolve" | "fade"
    pub char_manual_override: bool,

    // 2.5 站位（Pose）目录与预览状态
    pub poses: Vec<PoseCatalogInfo>,
    pub selected_pose: Option<String>,
    pub pose_search: String,
    pub pose_search_focused: bool,
    pub pose_filter: PoseFilter,
    pub pose_preview_active: bool,
    pub pose_preview_char_tag: Option<String>,
    pub pose_preview_spawned: bool,

    // 3. 背景（Background）目录与状态
    pub backgrounds: Vec<String>,
    pub backgrounds_info: Vec<BackgroundCardInfo>,
    pub bg_idx: usize,
    pub bg_lighting: String, // "none" | "dusk" | "night"
    pub active_stage_bg: Option<String>,

    // 4. 音乐（Music）目录与试听状态
    pub music_tracks: Vec<(String, String)>,
    pub music_idx: usize,
    /// `true` 表示当前选中首卡「停止音乐」。
    pub music_stop_selected: bool,
    /// 当前游戏舞台正在播放的 BGM 规格。
    pub active_stage_music: Option<String>,
    /// 试听音乐前记录的原始曲目（`Some(orig)` 表示正在试听中，切换 Tab / Esc 时还原）。
    pub music_preview_original: Option<Option<String>>,

    // 4.5 音效（Sound）目录与试听状态
    pub sound_tracks: Vec<(String, String)>,
    pub sound_idx: usize,
    /// `true` 表示当前选中首卡「停止音效」。
    pub sound_stop_selected: bool,
    /// 是否以循环模式（`play sound <name> loop`）试听与写入音效。
    pub sound_looping: bool,
    /// 音效名称搜索关键字。
    pub sound_search: String,
    /// 音效搜索框是否聚焦。
    pub sound_search_focused: bool,
    /// 当前游戏舞台正在活跃播放的循环音效列表。
    pub active_stage_sounds: Vec<String>,
    /// 试听音效前记录的原始循环音效集合（`Some(orig)` 表示正在试听中，切换 Tab / Esc 时还原）。
    pub sound_preview_original: Option<Vec<String>>,

    // 5. 画布（Canvas）目录与预览状态
    pub canvases: Vec<CanvasCatalogInfo>,
    /// 当前面板选中的 Canvas ID（`None` = 隐藏 Canvas）。
    pub selected_canvas_id: Option<String>,
    /// 当前游戏舞台激活的 Canvas ID。
    pub active_stage_canvas: Option<String>,
    /// 预览 Canvas 前记录的原始 Canvas（`Some(orig)` 表示正在预览中，切换 Tab / Esc 时还原）。
    pub canvas_preview_original: Option<Option<String>>,

    // 6. 动画（Animation）目录与实时演示状态
    pub animations: Vec<AnimationCatalogInfo>,
    /// 当前选中的动画预设名称。
    pub selected_animation_name: Option<String>,
    /// 动画分类筛选（`"all" | "move" | "scale" | "alpha" | "other"`）。
    pub anim_filter: String,
    /// 动画名称搜索关键字。
    pub anim_search: String,
    /// 动画搜索框是否聚焦。
    pub anim_search_focused: bool,
    /// 当前动画预览目标 `(char_tag, spawned_for_preview)`，用于切换 Tab / Esc / 复位时干净还原。
    pub anim_preview_target: Option<(String, bool)>,

    // 兼容保留字段（CG / 后期滤镜 / 标签 / 变量）
    pub cgs: Vec<(String, Vec<String>)>,
    pub cg_group_idx: usize,
    pub cg_variant_idx: usize,
    pub cinematics: Vec<(String, String)>,
    pub active_cinematic: Option<String>,
    pub cinematic_opacity: f32,
    pub labels: Vec<(String, String, usize)>,
    pub vars: Vec<(String, String)>,
    pub selected_var_key: Option<String>,
    pub var_edit_buf: String,
    pub var_input_focused: bool,

    pub logs: Vec<String>,
    pub insert_auto_reload: bool,
    pub script_syntax_sks: bool,
    pub last_status: String,
    pub scroll_offsets: Vec<f32>,
    /// 项目级编辑器 JSON 扩展配置（来自 `saki.config.json` 的 `editor` 字段与/或 `saki.editor.json`）。
    pub editor_config: EditorConfig,
    /// 已解析的项目自定义扩展 Tab 列表。
    pub custom_tabs: Vec<ResolvedCustomTab>,

    /// 当前舞台上实际可见的角色（`None` 表示场上当前无立绘，但保留 `characters` 候选目录）。
    pub active_stage_char: Option<String>,
    /// 当前舞台上所有可见立绘角色的实时快照（含非说话人角色）。
    pub visible_stage_chars: Vec<StageCharSnapshot>,
    /// 当前舞台上实际可见的 CG（`None` 表示场上当前无 CG，但保留 `cgs` 候选目录）。
    pub active_stage_cg: Option<String>,
    /// 最近一次同步的舞台实况签名，避免每帧重复计算或覆盖用户操作。
    pub last_stage_signature: String,
    /// 最近一次同步的脚本游标与说话人指纹（仅当切行/步进/改说话人变化时才重置手动选中的差分角色）。
    pub last_stage_cursor_key: String,
    /// 最近一次同步的说话人指纹（热重载时用于判断是否仍停留在同一说话人语境下）。
    pub last_stage_speaker_key: String,
}

impl Default for DevToolsState {
    fn default() -> Self {
        Self {
            open: false,
            tab: DevTab::Speaker,
            snippet_kind: SnippetKind::Speaker,
            speakers: Vec::new(),
            selected_speaker_id: None,
            active_stage_speaker_id: None,
            characters: Vec::new(),
            char_display_names: BTreeMap::new(),
            char_resource_ids: BTreeMap::new(),
            char_aliases: BTreeMap::new(),
            char_default_poses: BTreeMap::new(),
            char_idx: 0,
            char_group_selections: BTreeMap::new(),
            char_standalone_selected: BTreeSet::new(),
            char_position: "default".into(),
            transition: "dissolve".into(),
            char_manual_override: false,
            poses: Vec::new(),
            selected_pose: None,
            pose_search: String::new(),
            pose_search_focused: false,
            pose_filter: PoseFilter::All,
            pose_preview_active: false,
            pose_preview_char_tag: None,
            pose_preview_spawned: false,
            backgrounds: Vec::new(),
            backgrounds_info: Vec::new(),
            bg_idx: 0,
            bg_lighting: "none".into(),
            active_stage_bg: None,
            music_tracks: Vec::new(),
            music_idx: 0,
            music_stop_selected: false,
            active_stage_music: None,
            music_preview_original: None,
            sound_tracks: Vec::new(),
            sound_idx: 0,
            sound_stop_selected: false,
            sound_looping: false,
            sound_search: String::new(),
            sound_search_focused: false,
            active_stage_sounds: Vec::new(),
            sound_preview_original: None,
            canvases: Vec::new(),
            selected_canvas_id: None,
            active_stage_canvas: None,
            canvas_preview_original: None,
            animations: Vec::new(),
            selected_animation_name: None,
            anim_filter: "all".into(),
            anim_search: String::new(),
            anim_search_focused: false,
            anim_preview_target: None,
            cgs: Vec::new(),
            cg_group_idx: 0,
            cg_variant_idx: 0,
            cinematics: Vec::new(),
            active_cinematic: None,
            cinematic_opacity: 0.36,
            labels: Vec::new(),
            vars: Vec::new(),
            selected_var_key: None,
            var_edit_buf: String::new(),
            var_input_focused: false,
            logs: Vec::new(),
            insert_auto_reload: true,
            script_syntax_sks: false,
            last_status: String::new(),
            scroll_offsets: vec![0.0; 9],
            editor_config: EditorConfig::default(),
            custom_tabs: Vec::new(),
            active_stage_char: None,
            visible_stage_chars: Vec::new(),
            active_stage_cg: None,
            last_stage_signature: String::new(),
            last_stage_cursor_key: String::new(),
            last_stage_speaker_key: String::new(),
        }
    }
}

impl DevToolsState {
    pub fn push_log(&mut self, msg: impl Into<String>) {
        let ts = Local::now().format("%H:%M:%S");
        let text = msg.into();
        self.last_status = text.clone();
        self.logs.push(format!("[{ts}] {text}"));
        if self.logs.len() > 200 {
            self.logs.remove(0);
        }
    }

    pub fn set_tab(&mut self, tab: DevTab) {
        self.tab = tab;
        self.snippet_kind = match tab {
            DevTab::Speaker => SnippetKind::Speaker,
            DevTab::Expression => {
                if self.is_expression_cg_mode() {
                    SnippetKind::Cg
                } else {
                    SnippetKind::Character
                }
            }
            DevTab::Pose => SnippetKind::Pose,
            DevTab::Background => SnippetKind::Background,
            DevTab::Music => SnippetKind::Music,
            DevTab::Sound => SnippetKind::Sound,
            DevTab::Canvas => SnippetKind::Canvas,
            DevTab::Animation => SnippetKind::Animation,
            DevTab::Logs => self.snippet_kind,
            DevTab::Custom(idx) => SnippetKind::CustomTab(idx),
        };
    }

    /// 返回当前可见的完整有序 Tab 列表（内置 9 个 Tab + 按 `insert_after` 插入的项目自定义 Tab）。
    pub fn visible_tabs(&self) -> Vec<(DevTab, String)> {
        let mut list: Vec<(DevTab, String, String)> = vec![
            (DevTab::Speaker, "当前角色".into(), "speaker".into()),
            (DevTab::Expression, "差分".into(), "expression".into()),
            (DevTab::Pose, "站位".into(), "pose".into()),
            (DevTab::Background, "背景".into(), "background".into()),
            (DevTab::Music, "音乐".into(), "music".into()),
            (DevTab::Sound, "音效".into(), "sound".into()),
            (DevTab::Canvas, "画布".into(), "canvas".into()),
            (DevTab::Animation, "动画".into(), "animation".into()),
            (DevTab::Logs, "日志".into(), "logs".into()),
        ];
        for (idx, ct) in self.custom_tabs.iter().enumerate() {
            let anchor = ct
                .insert_after
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let insert_pos = if let Some(anchor_id) = anchor {
                list.iter()
                    .position(|(_, _, key)| key.eq_ignore_ascii_case(anchor_id))
                    .map(|p| p + 1)
                    .unwrap_or_else(|| list.len().saturating_sub(1))
            } else {
                // 默认插入在「日志」之前
                list.len().saturating_sub(1)
            };
            list.insert(insert_pos, (DevTab::Custom(idx), ct.title.clone(), ct.id.clone()));
        }
        list.into_iter().map(|(t, label, _)| (t, label)).collect()
    }

    pub fn ensure_scroll_capacity(&mut self) {
        let needed = 9 + self.custom_tabs.len();
        if self.scroll_offsets.len() < needed {
            self.scroll_offsets.resize(needed, 0.0);
        }
    }

    pub fn scroll_offset(&self, idx: usize) -> f32 {
        self.scroll_offsets.get(idx).copied().unwrap_or(0.0)
    }

    pub fn scroll_offset_mut(&mut self, idx: usize) -> &mut f32 {
        if idx >= self.scroll_offsets.len() {
            self.scroll_offsets.resize(idx + 1, 0.0);
        }
        &mut self.scroll_offsets[idx]
    }

    pub fn sync_from_vm(&mut self, vm: &GameVm) {
        let prev_manual_char = self
            .char_manual_override
            .then(|| self.active_character_tag().map(str::to_string))
            .flatten();
        let prev_speaker_key = self.last_stage_speaker_key.clone();

        self.editor_config = vm.project_config.editor.clone();
        let prev_custom_selections: BTreeMap<String, Option<String>> = self
            .custom_tabs
            .iter()
            .map(|t| (t.id.clone(), t.selected_tag.clone()))
            .collect();
        self.custom_tabs = build_resolved_custom_tabs(vm, &prev_custom_selections);
        self.ensure_scroll_capacity();
        if let DevTab::Custom(idx) = self.tab {
            if idx >= self.custom_tabs.len() {
                self.set_tab(DevTab::Speaker);
            }
        }

        let scripts = vm.list_script_files();
        if !scripts.is_empty() {
            let sks_count = scripts
                .iter()
                .filter(|f| f.to_ascii_lowercase().ends_with(".sks"))
                .count();
            self.script_syntax_sks = sks_count * 2 >= scripts.len();
        } else if !vm.catalog.sks_characters.is_empty() || !vm.catalog.sks_poses.is_empty() {
            self.script_syntax_sks = true;
        }

        // 1. 同步背景及本地化地名/真实图片路径
        self.backgrounds = vm.list_catalog_backgrounds();
        let preview_map: BTreeMap<String, String> = vm
            .list_catalog_background_previews()
            .into_iter()
            .filter_map(|item| {
                let first = item.layers.into_iter().next()?;
                Some((item.id, first))
            })
            .collect();
        self.backgrounds_info = self
            .backgrounds
            .iter()
            .map(|bg_id| {
                let clean = bg_id.strip_prefix("bg ").unwrap_or(bg_id.as_str());
                let display_name = vm
                    .resolve_background_display_name(bg_id)
                    .unwrap_or_else(|| clean.to_string());
                let image_path = preview_map
                    .get(bg_id)
                    .cloned()
                    .or_else(|| vm.catalog.sks_assets.find_background(clean).map(str::to_string));
                BackgroundCardInfo {
                    id: bg_id.clone(),
                    display_name,
                    image_path,
                }
            })
            .collect();
        if self.bg_idx >= self.backgrounds.len() {
            self.bg_idx = 0;
        }

        // 2. 同步立绘角色目录与元信息（显示名、资源 ID、别名、默认 pose）
        self.characters = vm
            .list_catalog_layered_images()
            .into_iter()
            .filter(|c| {
                let low = c.name.to_ascii_lowercase();
                !(low.starts_with("cg")
                    || low == "hidden_end"
                    || low.starts_with("end")
                    || vm.catalog.sks_assets.has_cg(&c.name))
            })
            .collect();
        if self.char_idx >= self.characters.len() {
            self.char_idx = 0;
        }

        self.char_display_names.clear();
        self.char_resource_ids.clear();
        self.char_aliases.clear();
        self.char_default_poses.clear();

        let project_fallback_pose = if vm.catalog.sks_poses.contains_key("pose") {
            "pose".to_string()
        } else if vm.catalog.sks_poses.contains_key("auto_pose") {
            "auto_pose".to_string()
        } else {
            "pose".to_string()
        };

        for ch in &self.characters {
            let decl = vm.catalog.sks_characters.get(&ch.name).or_else(|| {
                vm.catalog
                    .sks_characters
                    .values()
                    .find(|d| d.resource_id.eq_ignore_ascii_case(&ch.name))
            });
            let res_id = decl
                .map(|d| d.resource_id.clone())
                .unwrap_or_else(|| ch.name.clone());
            let disp = decl
                .map(|d| d.display_name.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    vm.characters
                        .get(&ch.name)
                        .map(|c| c.display_name.trim().to_string())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| ch.name.clone());
            let def_pose = decl
                .and_then(|d| d.default_pose_id.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| project_fallback_pose.clone());

            let mut alias_set: BTreeSet<String> = BTreeSet::new();
            alias_set.insert(ch.name.clone());
            if !res_id.trim().is_empty() {
                alias_set.insert(res_id.clone());
            }
            let target_slot = decl.and_then(|d| d.slot_id.as_deref());
            for other in vm.catalog.sks_characters.values() {
                let same_res = !res_id.is_empty()
                    && !other.resource_id.eq_ignore_ascii_case("narrator")
                    && other.resource_id.eq_ignore_ascii_case(&res_id);
                let same_slot = target_slot.is_some() && other.slot_id.as_deref() == target_slot;
                if same_res || same_slot {
                    alias_set.insert(other.id.clone());
                }
            }

            self.char_display_names.insert(ch.name.clone(), disp);
            self.char_resource_ids.insert(ch.name.clone(), res_id);
            self.char_default_poses.insert(ch.name.clone(), def_pose);
            self.char_aliases
                .insert(ch.name.clone(), alias_set.into_iter().collect());
        }
        self.normalize_char_group_selections();
        self.ensure_valid_expr_selection_for_active_pose();
        if self.script_syntax_sks
            && (self.char_position.is_empty() || self.char_position == "default")
        {
            self.char_position = self.default_pose_for_active_char().to_string();
        }

        // 3. 同步「当前角色」卡片目录（按显示名/ID 去重分组，过滤纯旁白）
        self.speakers = build_speaker_catalog(vm);

        // 4. 同步 CG / 后期滤镜 / 音乐 / Canvas / Labels
        self.cgs = vm.list_catalog_cgs();
        if self.cg_group_idx >= self.cgs.len() {
            self.cg_group_idx = 0;
            self.cg_variant_idx = 0;
        } else if let Some((_, vars)) = self.cgs.get(self.cg_group_idx) {
            if self.cg_variant_idx >= vars.len() {
                self.cg_variant_idx = 0;
            }
        }

        self.cinematics = vm.list_cinematic_presets();
        self.active_cinematic = vm
            .scene
            .cinematic_video
            .as_ref()
            .filter(|c| c.visible)
            .map(|c| c.clip_id.clone());

        self.music_tracks = vm.list_music_tracks();
        if self.music_idx >= self.music_tracks.len() {
            self.music_idx = 0;
        }

        self.sound_tracks = vm.list_sound_tracks();
        if self.sound_idx >= self.sound_tracks.len() {
            self.sound_idx = 0;
        }
        if self.sound_tracks.is_empty() {
            self.sound_stop_selected = true;
        }

        self.canvases = vm.list_catalog_canvases();

        self.poses = vm.list_catalog_poses();

        self.animations = vm.list_catalog_animations();
        if let Some(sel) = self.selected_animation_name.as_deref() {
            if !self
                .animations
                .iter()
                .any(|a| a.name.eq_ignore_ascii_case(sel))
            {
                self.selected_animation_name = self.animations.first().map(|a| a.name.clone());
            }
        } else {
            self.selected_animation_name = self.animations.first().map(|a| a.name.clone());
        }

        self.labels = vm.list_labels();
        // 热重载若仍在同一说话人语境下，保留用户手动选定的非说话人差分目标，避免写完 `show B ...` 重载后瞬间弹回当前说话人
        let cur_speaker_key = stage_speaker_key(vm);
        let preserve_manual_idx = if !prev_speaker_key.is_empty() && cur_speaker_key == prev_speaker_key {
            prev_manual_char.as_deref().and_then(|name| {
                self.characters
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(name))
            })
        } else {
            None
        };
        if let Some(ci) = preserve_manual_idx {
            self.char_idx = ci;
            self.char_manual_override = true;
            self.last_stage_cursor_key = stage_cursor_key(vm);
            self.last_stage_speaker_key = cur_speaker_key;
        }
        self.last_stage_signature.clear();
        self.sync_stage_from_vm(vm);

        // 若 selected_pose 为空或已不在 poses 目录中，优先选中当前舞台角色站位，否则回退首个站位
        let selected_valid = self
            .selected_pose
            .as_deref()
            .is_some_and(|sel| self.poses.iter().any(|p| p.id.eq_ignore_ascii_case(sel)));
        if !selected_valid {
            let stage_pose = vm
                .scene
                .layers
                .get("master")
                .and_then(|objs| {
                    objs.iter()
                        .rev()
                        .find(|o| !o.hiding && !o.is_scene_bg && !o.is_cg)
                        .and_then(|o| o.sks_pose_id.as_deref())
                })
                .or_else(|| {
                    let pos = self.char_position.trim();
                    (!pos.is_empty() && pos != "default").then_some(pos)
                })
                .and_then(|pid| {
                    self.poses
                        .iter()
                        .find(|p| p.id.eq_ignore_ascii_case(pid))
                        .map(|p| p.id.clone())
                });
            self.selected_pose = stage_pose.or_else(|| self.poses.first().map(|p| p.id.clone()));
        }
    }

    /// 根据 VM 当前实时场景（说话人/背景/光照/立绘/站位/CG/BGM/Canvas/变量）同步舞台调试器状态。
    /// 仅当实况签名变化时更新，且绝不覆盖用户的 `transition` 选项；
    /// SKS 角色优先读取 `obj.sks_pose_id`，彻底杜绝将 `at pose` 误覆写为 `"center"`。
    pub fn sync_stage_from_vm(&mut self, vm: &GameVm) {
        let master_objs = vm
            .scene
            .layers
            .get("master")
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let is_cg_tag = |tag: &str| {
            let low = tag.to_ascii_lowercase();
            low.starts_with("cg")
                || low == "hidden_end"
                || self.cgs.iter().any(|(g, vars)| {
                    g.eq_ignore_ascii_case(tag) || vars.iter().any(|v| v.eq_ignore_ascii_case(tag))
                })
        };

        let cg_obj = master_objs.iter().rfind(|o| {
            !o.hiding && (o.is_cg || saki_vm::is_cg_scene_object(o) || is_cg_tag(&o.tag))
        });

        let bg_obj = master_objs
            .iter()
            .find(|o| {
                !o.hiding
                    && !o.is_cg
                    && !saki_vm::is_cg_scene_object(o)
                    && !is_cg_tag(&o.tag)
                    && o.tag == "bg"
            })
            .or_else(|| {
                master_objs.iter().find(|o| {
                    !o.hiding
                        && !o.is_cg
                        && !saki_vm::is_cg_scene_object(o)
                        && !is_cg_tag(&o.tag)
                        && (o.is_scene_bg || o.tag.starts_with("bg_"))
                })
            });

        let visible_chars: Vec<_> = master_objs
            .iter()
            .filter(|o| {
                !o.hiding
                    && !o.is_scene_bg
                    && !o.is_cg
                    && !saki_vm::is_cg_scene_object(o)
                    && !is_cg_tag(&o.tag)
            })
            .collect();

        let mut sig = String::with_capacity(320);
        let _ = write!(
            sig,
            "g={};pc={};sp={}:{};l={:?};m={:?};se={:?};cv={:?};vf={};dt={:?};pe={:?};",
            vm.ui.in_game as u8,
            vm.current_pc(),
            vm.ui.dialogue.speaker_id,
            vm.ui.dialogue.speaker,
            vm.scene.current_scene_lighting.as_deref(),
            vm.current_music_spec(),
            vm.active_looping_sounds(),
            vm.active_canvas_id(),
            vm.vars_fingerprint(),
            vm.ui.dialogue.dialogue_tags,
            vm.ui.dialogue.protagonist_expression.as_deref(),
        );
        if let Some(bg) = bg_obj {
            let _ = write!(
                sig,
                "bg={}:{}:{:?};",
                bg.tag,
                bg.attributes.join(" "),
                bg.first_image_path(),
            );
        }
        if let Some(cg) = cg_obj {
            let _ = write!(
                sig,
                "cg={}:{:?}:{:?}:{:?}:{};",
                cg.tag,
                cg.sks_resource_id.as_deref(),
                cg.sks_pose.as_deref(),
                cg.sks_expression.as_deref(),
                cg.attributes.join(" "),
            );
        }
        for ch in &visible_chars {
            let xq = (ch.target_x_fraction() * 1000.0).round() as i32;
            let _ = write!(
                sig,
                "ch={}:{:?}:{:?}:{:?}:{:?}:{}:{}:{};",
                ch.tag,
                ch.sks_resource_id.as_deref(),
                ch.sks_pose.as_deref(),
                ch.sks_expression.as_deref(),
                ch.sks_pose_id.as_deref(),
                ch.attributes.join(" "),
                ch.auto_position as u8,
                xq,
            );
        }
        if let Some(c) = vm.scene.cinematic_video.as_ref().filter(|c| c.visible) {
            let _ = write!(sig, "cin={};", c.clip_id);
        }
        if let Some(f) = vm.scene.scene_filter.as_ref() {
            let _ = write!(sig, "fx={:?}:{:.2};", f.kind, f.intensity);
        }

        if sig == self.last_stage_signature {
            return;
        }
        self.last_stage_signature = sig;

        // 缓存全部在场立绘快照，供差分 Tab 角色选择器标记「在场」以及切角色时无损恢复差分/站位
        self.visible_stage_chars = visible_chars
            .iter()
            .map(|ch| StageCharSnapshot {
                tag: ch.tag.clone(),
                resource_id: ch.sks_resource_id.clone(),
                pose: ch.sks_pose.clone(),
                expression: ch.sks_expression.clone(),
                pose_id: ch.sks_pose_id.clone(),
                attributes: ch.attributes.clone(),
                auto_position: ch.auto_position,
                x_milli: (ch.target_x_fraction() * 1000.0).round() as i32,
                zorder: ch.zorder,
            })
            .collect();

        let cursor_key = stage_cursor_key(vm);
        let speaker_key = stage_speaker_key(vm);
        let cursor_changed = cursor_key != self.last_stage_cursor_key;
        self.last_stage_cursor_key = cursor_key;
        self.last_stage_speaker_key = speaker_key;
        if cursor_changed {
            self.char_manual_override = false;
        }

        // 0. 同步当前对白说话人
        let resolved_speaker = resolve_active_speaker_id(
            &self.speakers,
            &vm.ui.dialogue.speaker_id,
            &vm.ui.dialogue.speaker,
        );
        self.active_stage_speaker_id = resolved_speaker.clone();
        if cursor_changed || !self.char_manual_override {
            self.selected_speaker_id = resolved_speaker;
        }

        // 1. 同步背景与时段光照
        let mut derived_lighting = match vm.scene.current_scene_lighting.as_deref() {
            Some("dusk") => "dusk",
            Some("night") => "night",
            _ => "",
        };
        if let Some(bg) = bg_obj {
            let mut candidates: Vec<String> = Vec::new();
            if bg.tag == "bg" && !bg.attributes.is_empty() {
                let joined = bg.attributes.join(" ");
                candidates.push(joined.clone());
                candidates.push(format!("bg {joined}"));
                let (base_joined, _) = saki_scene::split_background_time_variant(&joined);
                if base_joined != joined {
                    candidates.push(format!("bg {base_joined}"));
                    candidates.push(base_joined.to_string());
                }
                if derived_lighting.is_empty() {
                    let preset = saki_scene::infer_background_lighting_preset(
                        &joined,
                        vm.project_config.auto_lighting.as_ref(),
                    );
                    if preset != "none" {
                        derived_lighting = preset;
                    }
                }
            } else {
                candidates.push(bg.tag.clone());
                if !bg.attributes.is_empty() {
                    candidates.push(format!("{} {}", bg.tag, bg.attributes.join(" ")));
                }
            }
            if let Some(img_path) = bg.first_image_path() {
                if let Some(stem) = std::path::Path::new(img_path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                {
                    candidates.push(stem.to_string());
                    candidates.push(format!("bg {stem}"));
                    if derived_lighting.is_empty() {
                        let preset = saki_scene::infer_background_lighting_preset(
                            stem,
                            vm.project_config.auto_lighting.as_ref(),
                        );
                        if preset != "none" {
                            derived_lighting = preset;
                        }
                    }
                }
            }
            if let Some(idx) = candidates.iter().find_map(|cand| {
                self.backgrounds
                    .iter()
                    .position(|b| b.eq_ignore_ascii_case(cand))
            }) {
                self.bg_idx = idx;
                self.active_stage_bg = self.backgrounds.get(idx).cloned();
            } else {
                self.active_stage_bg = candidates.into_iter().next();
            }
        } else {
            self.active_stage_bg = None;
        }
        self.bg_lighting = if derived_lighting.is_empty() {
            "none".into()
        } else {
            derived_lighting.into()
        };

        // 2. 同步在场立绘角色、图层属性与站位
        let active_char = self
            .active_stage_speaker_id
            .as_deref()
            .and_then(|sp_id| {
                let sp_res = self
                    .speakers
                    .iter()
                    .find(|s| s.id.eq_ignore_ascii_case(sp_id))
                    .map(|s| s.resource_id.as_str())
                    .filter(|r| !r.is_empty());
                visible_chars.iter().copied().find(|o| {
                    o.tag.eq_ignore_ascii_case(sp_id)
                        || sp_res.is_some_and(|r| {
                            o.sks_resource_id
                                .as_deref()
                                .is_some_and(|or| or.eq_ignore_ascii_case(r))
                        })
                })
            })
            .or_else(|| visible_chars.iter().copied().max_by_key(|o| o.zorder));

        // 先刷新舞台当前默认主立绘名称（供未手动覆盖时的默认目标使用）
        self.active_stage_char = active_char.map(|ch_obj| {
            self.match_character_index_for_stage(vm, &ch_obj.tag, ch_obj.sks_resource_id.as_deref())
                .map(|ci| self.characters[ci].name.clone())
                .unwrap_or_else(|| ch_obj.tag.clone())
        });

        if self.char_manual_override && self.char_idx < self.characters.len() {
            // 用户在当前对话行上手动指定了非说话人差分目标：绝不弹回当前说话人！
            // 若该目标角色已在舞台上，仅同步其当前的姿势/表情/站位；若尚未上场则保持用户当前选中项不动。
            let manual_name = self.characters[self.char_idx].name.clone();
            if let Some(snap) = self.find_stage_snapshot_for_char(&manual_name).cloned() {
                self.apply_stage_snapshot_to_active_char(&snap, Some(vm));
            }
        } else if let Some(ch_obj) = active_char {
            let matched_idx =
                self.match_character_index_for_stage(vm, &ch_obj.tag, ch_obj.sks_resource_id.as_deref());
            if let Some(ci) = matched_idx {
                self.char_idx = ci;
                if let Some(snap) = self
                    .visible_stage_chars
                    .iter()
                    .find(|s| {
                        s.tag.eq_ignore_ascii_case(&ch_obj.tag)
                            && s.resource_id.as_deref() == ch_obj.sks_resource_id.as_deref()
                    })
                    .cloned()
                {
                    self.apply_stage_snapshot_to_active_char(&snap, Some(vm));
                }
            }
        } else {
            // 场上无立绘时，若当前说话人拥有立绘则自动跟随其目录，方便直接点差分上场
            if let Some(sp_id) = self.active_stage_speaker_id.as_deref() {
                if let Some(ci) = self.find_character_index_for_speaker(sp_id) {
                    if self.char_idx != ci {
                        self.char_idx = ci;
                        self.normalize_char_group_selections();
                    }
                }
            }
            if self.script_syntax_sks {
                self.char_position = self.default_pose_for_active_char().to_string();
            }
        }

        // 3. 同步在场 CG
        if let Some(cg) = cg_obj {
            let cg_id = cg
                .sks_resource_id
                .as_deref()
                .or_else(|| {
                    (cg.tag == "bg")
                        .then(|| cg.attributes.first().map(String::as_str))
                        .flatten()
                })
                .unwrap_or(&cg.tag);
            if let Some(gi) = self.cgs.iter().position(|(g, vars)| {
                g.eq_ignore_ascii_case(cg_id)
                    || g.eq_ignore_ascii_case(&cg.tag)
                    || vars
                        .iter()
                        .any(|v| v.eq_ignore_ascii_case(cg_id) || v.eq_ignore_ascii_case(&cg.tag))
            }) {
                let (group_name, vars) = &self.cgs[gi];
                let mut candidates = Vec::new();
                if let (Some(p), Some(e)) =
                    (cg.sks_pose.as_deref(), cg.sks_expression.as_deref())
                {
                    candidates.push(format!("{cg_id} {p} {e}"));
                }
                if let Some(e) = cg.sks_expression.as_deref() {
                    candidates.push(format!("{cg_id} {e}"));
                    if !group_name.eq_ignore_ascii_case(cg_id) {
                        candidates.push(format!("{group_name} {e}"));
                    }
                }
                if let Some(p) = cg.sks_pose.as_deref() {
                    candidates.push(format!("{cg_id} {p}"));
                }
                if !cg.attributes.is_empty() {
                    candidates.push(format!("{} {}", cg_id, cg.attributes.join(" ")));
                    if cg.tag == "bg" {
                        candidates.push(cg.attributes.join(" "));
                    }
                    for a in &cg.attributes {
                        candidates.push(format!("{cg_id} {a}"));
                        candidates.push(a.clone());
                    }
                }
                candidates.push(cg_id.to_string());

                let vi = candidates
                    .iter()
                    .find_map(|c| vars.iter().position(|v| v.eq_ignore_ascii_case(c)))
                    .unwrap_or(0);
                self.cg_group_idx = gi;
                self.cg_variant_idx = vi;
                self.active_stage_cg = vars.get(vi).cloned().or_else(|| Some(cg_id.to_string()));
            } else {
                let mut fallback = cg_id.to_string();
                if let Some(e) = cg.sks_expression.as_deref().filter(|s| !s.trim().is_empty()) {
                    fallback.push(' ');
                    fallback.push_str(e.trim());
                }
                self.active_stage_cg = Some(fallback);
            }
        } else {
            self.active_stage_cg = None;
        }
        if self.tab == DevTab::Expression {
            self.snippet_kind = if self.active_stage_cg.is_some() {
                SnippetKind::Cg
            } else {
                SnippetKind::Character
            };
        }

        // 4. 同步后期滤镜、BGM、Canvas 与运行时变量
        self.active_cinematic = vm
            .scene
            .cinematic_video
            .as_ref()
            .filter(|c| c.visible)
            .map(|c| c.clip_id.clone());

        self.active_stage_music = vm.current_music_spec().map(str::to_string);
        if self.music_preview_original.is_none() {
            if let Some(spec) = vm.current_music_spec() {
                let spec_stem = path_stem_str(spec);
                if let Some(mi) = self.music_tracks.iter().position(|(p, _)| {
                    let p_stem = path_stem_str(p);
                    p.eq_ignore_ascii_case(spec)
                        || p.to_ascii_lowercase().ends_with(&spec.to_ascii_lowercase())
                        || p_stem.eq_ignore_ascii_case(spec_stem)
                }) {
                    self.music_idx = mi;
                    self.music_stop_selected = false;
                }
            } else {
                self.music_stop_selected = true;
            }
        }

        self.active_stage_sounds = vm.active_looping_sounds().to_vec();
        if self.sound_preview_original.is_none() {
            if let Some(first_spec) = self.active_stage_sounds.first() {
                let spec_stem = path_stem_str(first_spec);
                let spec_logical = sound_logical_name(first_spec);
                if let Some(si) = self.sound_tracks.iter().position(|(p, _)| {
                    let p_stem = path_stem_str(p);
                    let p_logical = sound_logical_name(p);
                    p.eq_ignore_ascii_case(first_spec)
                        || p.to_ascii_lowercase()
                            .ends_with(&first_spec.to_ascii_lowercase())
                        || p_logical.eq_ignore_ascii_case(&spec_logical)
                        || p_stem.eq_ignore_ascii_case(spec_stem)
                }) {
                    self.sound_idx = si;
                    self.sound_stop_selected = false;
                }
            } else if self.sound_tracks.is_empty() {
                self.sound_stop_selected = true;
            }
        }

        self.active_stage_canvas = vm.active_canvas_id().map(str::to_string);
        if self.canvas_preview_original.is_none() {
            self.selected_canvas_id = self.active_stage_canvas.clone();
        }

        if !self.pose_preview_active && !self.poses.is_empty() {
            let stage_pose = active_char
                .and_then(|o| o.sks_pose_id.as_deref())
                .and_then(|pid| {
                    self.poses
                        .iter()
                        .find(|p| p.id.eq_ignore_ascii_case(pid))
                        .map(|p| p.id.clone())
                });
            if let Some(pid) = stage_pose {
                self.selected_pose = Some(pid);
            } else if self
                .selected_pose
                .as_deref()
                .is_none_or(|sel| !self.poses.iter().any(|p| p.id.eq_ignore_ascii_case(sel)))
            {
                self.selected_pose = self.poses.first().map(|p| p.id.clone());
            }
        }

        self.ensure_valid_expr_selection_for_active_pose();

        // 4.5 同步项目自定义扩展 Tab（主角差分 / 对白标签）的当前舞台激活状态
        sync_custom_tabs_from_vm(&mut self.custom_tabs, vm);

        self.refresh_vars_from_vm(vm);
    }

    pub fn refresh_vars_from_vm(&mut self, vm: &GameVm) {
        self.vars = vm.list_vars();
    }

    fn match_character_index_for_stage(
        &self,
        vm: &GameVm,
        obj_tag: &str,
        sks_resource_id: Option<&str>,
    ) -> Option<usize> {
        if let Some(res_id) = sks_resource_id {
            self.characters
                .iter()
                .position(|c| {
                    vm.catalog.sks_characters.get(&c.name).is_some_and(|d| {
                        d.slot_id.as_deref().unwrap_or(d.id.as_str()) == obj_tag
                            && d.resource_id.eq_ignore_ascii_case(res_id)
                    })
                })
                .or_else(|| {
                    self.characters.iter().position(|c| {
                        vm.catalog
                            .sks_characters
                            .get(&c.name)
                            .is_some_and(|d| d.resource_id.eq_ignore_ascii_case(res_id))
                    })
                })
                .or_else(|| {
                    self.characters
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case(res_id))
                })
        } else {
            self.characters
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(obj_tag))
        }
    }

    /// 查找指定立绘角色在当前舞台上的实时快照（按 tag / resource_id / 别名匹配）。
    pub fn find_stage_snapshot_for_char(&self, char_name: &str) -> Option<&StageCharSnapshot> {
        let res_id = self
            .char_resource_ids
            .get(char_name)
            .map(String::as_str)
            .filter(|r| !r.is_empty());
        let aliases = self.char_aliases.get(char_name);
        self.visible_stage_chars
            .iter()
            .find(|s| {
                s.tag.eq_ignore_ascii_case(char_name)
                    && res_id.is_none_or(|r| {
                        s.resource_id
                            .as_deref()
                            .is_none_or(|sr| sr.eq_ignore_ascii_case(r))
                    })
            })
            .or_else(|| {
                res_id.and_then(|r| {
                    self.visible_stage_chars.iter().find(|s| {
                        s.resource_id
                            .as_deref()
                            .is_some_and(|sr| sr.eq_ignore_ascii_case(r))
                    })
                })
            })
            .or_else(|| {
                aliases.and_then(|al| {
                    self.visible_stage_chars.iter().find(|s| {
                        al.iter().any(|a| {
                            s.tag.eq_ignore_ascii_case(a)
                                || s.resource_id
                                    .as_deref()
                                    .is_some_and(|sr| sr.eq_ignore_ascii_case(a))
                        })
                    })
                })
            })
    }

    pub fn is_character_on_stage(&self, char_name: &str) -> bool {
        self.find_stage_snapshot_for_char(char_name).is_some()
    }

    pub fn is_character_current_speaker(&self, char_name: &str) -> bool {
        let Some(sp_id) = self.active_stage_speaker_id.as_deref() else {
            return false;
        };
        if char_name.eq_ignore_ascii_case(sp_id) {
            return true;
        }
        if self
            .char_aliases
            .get(char_name)
            .is_some_and(|al| al.iter().any(|a| a.eq_ignore_ascii_case(sp_id)))
        {
            return true;
        }
        self.speakers
            .iter()
            .find(|s| s.id.eq_ignore_ascii_case(sp_id))
            .is_some_and(|sp| {
                !sp.resource_id.is_empty()
                    && self
                        .char_resource_ids
                        .get(char_name)
                        .is_some_and(|r| r.eq_ignore_ascii_case(&sp.resource_id))
            })
    }

    fn apply_stage_snapshot_to_active_char(
        &mut self,
        snap: &StageCharSnapshot,
        vm: Option<&GameVm>,
    ) {
        if self.char_idx >= self.characters.len() {
            return;
        }
        self.normalize_char_group_selections();
        self.char_standalone_selected.clear();

        let ch_info = &self.characters[self.char_idx];
        if snap.resource_id.is_some() {
            if let Some(pose_val) = snap.pose.as_deref() {
                if let Some((_, opts)) = ch_info.groups.iter().find(|(g, _)| g == "pose") {
                    if let Some(pi) = opts.iter().position(|o| o.eq_ignore_ascii_case(pose_val)) {
                        self.char_group_selections.insert("pose".into(), pi);
                    }
                }
            }
            if let Some(expr_str) = snap.expression.as_deref() {
                for tok in expr_str.split_whitespace() {
                    if let Some(sa) = ch_info
                        .standalone_attrs
                        .iter()
                        .find(|s| s.eq_ignore_ascii_case(tok))
                    {
                        self.char_standalone_selected.insert(sa.clone());
                    } else if let Some((_, opts)) = ch_info.groups.iter().find(|(g, _)| g == "expr")
                    {
                        if let Some(ei) = opts.iter().position(|o| o.eq_ignore_ascii_case(tok)) {
                            self.char_group_selections.insert("expr".into(), ei);
                        }
                    }
                }
            }
        } else {
            for (gname, opts) in &ch_info.groups {
                if let Some(idx) = opts.iter().position(|o| {
                    snap.attributes.iter().any(|a| a.eq_ignore_ascii_case(o))
                }) {
                    self.char_group_selections.insert(gname.clone(), idx);
                }
            }
            for attr in &snap.attributes {
                if let Some(sa) = ch_info
                    .standalone_attrs
                    .iter()
                    .find(|s| s.eq_ignore_ascii_case(attr))
                {
                    self.char_standalone_selected.insert(sa.clone());
                }
            }
        }

        // SKS 角色优先读取 snap.pose_id（绝不因 x_frac ≈ 0.5 误覆写为 "center"）
        if snap.resource_id.is_some() {
            self.char_position = snap
                .pose_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    self.active_character_tag()
                        .and_then(|t| self.char_default_poses.get(t).cloned())
                })
                .or_else(|| {
                    if let Some(vm) = vm {
                        if vm.catalog.sks_poses.contains_key("pose") {
                            Some("pose".into())
                        } else if vm.catalog.sks_poses.contains_key("auto_pose") {
                            Some("auto_pose".into())
                        } else {
                            Some("pose".into())
                        }
                    } else {
                        Some(self.default_pose_for_active_char().to_string())
                    }
                })
                .unwrap_or_else(|| "pose".into());
        } else {
            let x_frac = snap.x_milli as f32 / 1000.0;
            self.char_position = if snap.auto_position {
                "default".into()
            } else if (x_frac - 0.25).abs() <= 0.08 {
                "left".into()
            } else if (x_frac - 0.75).abs() <= 0.08 {
                "right".into()
            } else if (x_frac - 0.5).abs() <= 0.05 {
                "center".into()
            } else {
                "default".into()
            };
        }
    }

    /// 在差分面板中显式切换到任意立绘角色（不改变当前句子的说话人）；
    /// 若该角色已在舞台上，则自动还原其当前姿势、差分与站位，避免丢失已有状态。
    pub fn select_expression_character(&mut self, idx: usize) {
        if idx >= self.characters.len() {
            return;
        }
        self.char_idx = idx;
        self.char_manual_override = true;
        self.snippet_kind = SnippetKind::Character;
        let char_name = self.characters[idx].name.clone();
        if let Some(snap) = self.find_stage_snapshot_for_char(&char_name).cloned() {
            self.apply_stage_snapshot_to_active_char(&snap, None);
        } else {
            self.normalize_char_group_selections();
            self.char_standalone_selected.clear();
            if self.script_syntax_sks {
                self.char_position = self.default_pose_for_active_char().to_string();
            }
        }
        self.ensure_valid_expr_selection_for_active_pose();
    }

    /// 返回当前面板操作（站位/动画/代码生成）的有效目标角色：
    /// 若用户在当前句显式切换了非说话人目标则优先返回该目标，否则优先返回舞台当前主立绘。
    pub fn effective_target_char_tag(&self) -> Option<&str> {
        if self.char_manual_override {
            self.active_character_tag()
                .or(self.active_stage_char.as_deref())
        } else {
            self.active_stage_char
                .as_deref()
                .or_else(|| self.active_character_tag())
        }
    }

    pub fn find_character_index_for_speaker(&self, speaker_id: &str) -> Option<usize> {
        let sp_res = self
            .speakers
            .iter()
            .find(|s| s.id.eq_ignore_ascii_case(speaker_id))
            .map(|s| s.resource_id.as_str())
            .filter(|r| !r.is_empty());
        self.characters
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(speaker_id))
            .or_else(|| {
                self.characters.iter().position(|c| {
                    self.char_aliases
                        .get(&c.name)
                        .is_some_and(|al| al.iter().any(|a| a.eq_ignore_ascii_case(speaker_id)))
                })
            })
            .or_else(|| {
                sp_res.and_then(|r| {
                    self.characters.iter().position(|c| {
                        self.char_resource_ids
                            .get(&c.name)
                            .is_some_and(|cr| cr.eq_ignore_ascii_case(r))
                    })
                })
            })
    }

    pub fn normalize_char_group_selections(&mut self) {
        let Some(ch) = self.characters.get(self.char_idx) else {
            self.char_group_selections.clear();
            self.char_standalone_selected.clear();
            return;
        };
        let valid_groups: BTreeSet<String> = ch.groups.iter().map(|(g, _)| g.clone()).collect();
        self.char_group_selections
            .retain(|k, _| valid_groups.contains(k));
        for (gname, attrs) in &ch.groups {
            let entry = self.char_group_selections.entry(gname.clone()).or_insert(0);
            if *entry >= attrs.len() {
                *entry = 0;
            }
        }
        let valid_extras: BTreeSet<String> = ch.standalone_attrs.iter().cloned().collect();
        self.char_standalone_selected
            .retain(|a| valid_extras.contains(a));
    }

    pub fn active_character_tag(&self) -> Option<&str> {
        self.characters.get(self.char_idx).map(|c| c.name.as_str())
    }

    pub fn active_character_display_name(&self) -> String {
        let Some(tag) = self.active_character_tag() else {
            return "无立绘".into();
        };
        self.char_display_names
            .get(tag)
            .cloned()
            .unwrap_or_else(|| tag.to_string())
    }

    pub fn active_character_resource_id(&self) -> Option<&str> {
        let tag = self.active_character_tag()?;
        self.char_resource_ids
            .get(tag)
            .map(String::as_str)
            .or(Some(tag))
    }

    /// 返回当前立绘角色默认定位姿势 ID（优先 `characters.sks` 的 `default_pose_id`，否则 `"pose"`，绝不返回 `"center"`）。
    pub fn default_pose_for_active_char(&self) -> &str {
        self.active_character_tag()
            .and_then(|t| self.char_default_poses.get(t))
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("pose")
    }

    /// 返回当前角色用于 SKS 生成与舞台预览的有效定位姿势 ID（若未显式指定则回退默认 `pose`）。
    pub fn effective_sks_pose_id_for_active_char(&self) -> String {
        let pos = self.char_position.trim();
        if pos.is_empty() || pos == "default" || pos == "keep" {
            self.default_pose_for_active_char().to_string()
        } else {
            pos.to_string()
        }
    }

    pub fn selected_char_pose(&self) -> Option<String> {
        let ch = self.characters.get(self.char_idx)?;
        let (gname, list) = ch.groups.iter().find(|(g, _)| {
            matches!(g.as_str(), "pose" | "base" | "body" | "outfit")
        })?;
        if list.is_empty() {
            return None;
        }
        let idx = self
            .char_group_selections
            .get(gname)
            .copied()
            .unwrap_or(0)
            .min(list.len() - 1);
        let val = &list[idx];
        if val.ends_with("_none") || val == "none" {
            None
        } else {
            Some(val.clone())
        }
    }

    /// 查找当前选中角色 + 当前姿势命中的 JSON 姿势规则（匹配角色 ID、资源 ID 与全部别名）。
    pub fn active_character_pose_rule(&self) -> Option<&EditorCharacterPoseRule> {
        let ch = self.characters.get(self.char_idx)?;
        let pose = self.selected_char_pose();
        let mut keys: Vec<&str> = Vec::with_capacity(4);
        keys.push(ch.name.as_str());
        if let Some(res) = self.char_resource_ids.get(&ch.name) {
            keys.push(res.as_str());
        }
        if let Some(aliases) = self.char_aliases.get(&ch.name) {
            for a in aliases {
                keys.push(a.as_str());
            }
        }
        self.editor_config
            .match_pose_rule(&keys, pose.as_deref())
    }

    /// 当前角色与姿势是否配置为「无需选择第一层表情」（如更换头角度自带五官的 pose4）。
    pub fn active_pose_skips_expression(&self) -> bool {
        self.active_character_pose_rule()
            .is_some_and(|r| r.no_expression)
    }

    /// 当前角色与姿势是否允许第二层叠加差分（`--overlay`）。
    pub fn active_pose_allows_overlays(&self) -> bool {
        self.active_character_pose_rule()
            .is_none_or(|r| !r.no_expression || r.allow_overlays)
    }

    /// 当 `no_expression == true` 且项目显式配置了占位表情（如 `"empty"`）时返回该表情名。
    pub fn active_pose_emit_expression(&self) -> Option<&str> {
        self.active_character_pose_rule()
            .and_then(|r| r.emit_expression.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// 返回当前姿势规则下允许展示的第一层表情列表 `(原始索引, 表情名)`。
    pub fn visible_expr_layer1_for_active_pose(&self) -> Option<(String, Vec<(usize, String)>)> {
        if self.active_pose_skips_expression() {
            return None;
        }
        let ch = self.characters.get(self.char_idx)?;
        let (gname, list) = ch.groups.iter().find(|(g, _)| {
            matches!(g.as_str(), "expr" | "expression" | "face")
        })?;
        let rule = self.active_character_pose_rule();
        let filtered: Vec<(usize, String)> = list
            .iter()
            .enumerate()
            .filter(|(_, name)| rule.is_none_or(|r| r.allows_expression(name)))
            .map(|(idx, name)| (idx, name.clone()))
            .collect();
        Some((gname.clone(), filtered))
    }

    /// 切换姿势或同步状态后，确保当前选中的第一层/第二层差分满足 JSON 姿势规则。
    pub fn ensure_valid_expr_selection_for_active_pose(&mut self) {
        let Some(rule) = self.active_character_pose_rule().cloned() else {
            return;
        };
        if rule.no_expression {
            if !rule.allow_overlays {
                self.char_standalone_selected.clear();
            }
            return;
        }
        let Some(ch) = self.characters.get(self.char_idx) else {
            return;
        };
        let Some((gname, list)) = ch.groups.iter().find(|(g, _)| {
            matches!(g.as_str(), "expr" | "expression" | "face")
        }) else {
            return;
        };
        if list.is_empty() {
            return;
        }
        let cur_idx = self
            .char_group_selections
            .get(gname)
            .copied()
            .unwrap_or(0)
            .min(list.len() - 1);
        if !rule.allows_expression(&list[cur_idx]) {
            let preferred = rule
                .default_expression
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|def| {
                    list.iter()
                        .position(|e| e.eq_ignore_ascii_case(def) && rule.allows_expression(e))
                })
                .or_else(|| list.iter().position(|e| rule.allows_expression(e)));
            if let Some(new_idx) = preferred {
                self.char_group_selections.insert(gname.clone(), new_idx);
            }
        }
    }

    pub fn selected_char_expr_layer1(&self) -> Option<String> {
        if self.active_pose_skips_expression() {
            return self.active_pose_emit_expression().map(str::to_string);
        }
        let ch = self.characters.get(self.char_idx)?;
        let (gname, list) = ch.groups.iter().find(|(g, _)| {
            matches!(g.as_str(), "expr" | "expression" | "face")
        })?;
        if list.is_empty() {
            return None;
        }
        let idx = self
            .char_group_selections
            .get(gname)
            .copied()
            .unwrap_or(0)
            .min(list.len() - 1);
        let rule = self.active_character_pose_rule();
        let val = if rule.is_some_and(|r| !r.allows_expression(&list[idx])) {
            list.iter()
                .find(|e| rule.is_none_or(|r| r.allows_expression(e)))?
        } else {
            &list[idx]
        };
        if val.ends_with("_none") || val == "none" {
            None
        } else {
            Some(val.clone())
        }
    }

    pub fn selected_char_expr_layer2(&self) -> Option<String> {
        if !self.active_pose_allows_overlays() {
            return None;
        }
        self.char_standalone_selected.iter().next().cloned()
    }

    pub fn active_character_attrs(&self) -> Vec<String> {
        let Some(ch) = self.characters.get(self.char_idx) else {
            return Vec::new();
        };
        let rule = self.active_character_pose_rule();
        let skip_expr = rule.is_some_and(|r| r.no_expression);
        let allow_overlays = rule.is_none_or(|r| !r.no_expression || r.allow_overlays);
        let emit_expr = rule
            .and_then(|r| r.emit_expression.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut attrs = Vec::new();
        for (gname, list) in &ch.groups {
            if list.is_empty() {
                continue;
            }
            let is_expr_group = matches!(gname.as_str(), "expr" | "expression" | "face");
            if is_expr_group && skip_expr {
                if let Some(emitted) = emit_expr {
                    attrs.push(emitted.to_string());
                }
                continue;
            }
            let idx = self
                .char_group_selections
                .get(gname)
                .copied()
                .unwrap_or(0)
                .min(list.len() - 1);
            let attr = if is_expr_group && rule.is_some_and(|r| !r.allows_expression(&list[idx])) {
                match list
                    .iter()
                    .find(|e| rule.is_none_or(|r| r.allows_expression(e)))
                {
                    Some(v) => v,
                    None => continue,
                }
            } else {
                &list[idx]
            };
            if !attr.ends_with("_none") && attr != "none" {
                attrs.push(attr.clone());
            }
        }
        if allow_overlays {
            for extra in &self.char_standalone_selected {
                attrs.push(extra.clone());
            }
        }
        attrs
    }

    pub fn active_background_name(&self) -> Option<&str> {
        self.backgrounds.get(self.bg_idx).map(String::as_str)
    }

    pub fn active_cg_name(&self) -> Option<&str> {
        self.cgs
            .get(self.cg_group_idx)
            .and_then(|(_, vars)| vars.get(self.cg_variant_idx))
            .map(String::as_str)
    }

    pub fn active_music_path(&self) -> Option<&str> {
        if self.music_stop_selected {
            return None;
        }
        self.music_tracks
            .get(self.music_idx)
            .map(|(p, _)| p.as_str())
    }

    pub fn active_music_stem(&self) -> Option<String> {
        self.active_music_path().map(|p| path_stem_str(p).to_string())
    }

    pub fn active_sound_path(&self) -> Option<&str> {
        if self.sound_stop_selected {
            return None;
        }
        self.sound_tracks
            .get(self.sound_idx)
            .map(|(p, _)| p.as_str())
    }

    pub fn active_sound_name(&self) -> Option<String> {
        self.active_sound_path().map(sound_logical_name)
    }

    /// 当前「差分」面板是否应展示 CG 差分模式（当舞台当前处于 CG 场景时自动启用）。
    pub fn is_expression_cg_mode(&self) -> bool {
        self.active_stage_cg.is_some()
    }

    /// 返回当前选中的 CG 分组名称（如 `"cg_cp1_1"` / `"shincg9"` / `"cg004"`）。
    pub fn active_cg_group_name(&self) -> Option<&str> {
        self.cgs.get(self.cg_group_idx).map(|(g, _)| g.as_str())
    }

    /// 返回当前选中的 CG 分组下的全部差分变体规格列表。
    pub fn active_cg_variants(&self) -> &[String] {
        self.cgs
            .get(self.cg_group_idx)
            .map(|(_, vars)| vars.as_slice())
            .unwrap_or(&[])
    }

    /// 判断给定 CG 分组是否为当前舞台正在展示的 CG。
    pub fn is_cg_group_on_stage(&self, group: &str) -> bool {
        let Some(active) = self.active_stage_cg.as_deref() else {
            return false;
        };
        if active.eq_ignore_ascii_case(group) {
            return true;
        }
        if active
            .split_whitespace()
            .next()
            .is_some_and(|head| head.eq_ignore_ascii_case(group))
        {
            return true;
        }
        self.cgs.iter().any(|(g, vars)| {
            g.eq_ignore_ascii_case(group)
                && vars.iter().any(|v| v.eq_ignore_ascii_case(active))
        })
    }

    /// 构造当前 CG 差分对应的 `StudioEditOp::SwitchCg`。
    pub fn build_cg_edit_op(&self) -> Option<StudioEditOp> {
        let spec = self
            .active_cg_name()
            .or(self.active_stage_cg.as_deref())?
            .trim();
        if spec.is_empty() {
            return None;
        }
        Some(StudioEditOp::SwitchCg {
            cg_spec: spec.to_string(),
        })
    }

    /// 构造当前立绘差分对应的 `StudioEditOp::SwitchExpression`。
    pub fn build_expression_edit_op(&self, clear_layer2: bool) -> Option<StudioEditOp> {
        let ch = self.characters.get(self.char_idx)?;
        let char_id = ch.name.clone();
        let aliases = self
            .char_aliases
            .get(&char_id)
            .cloned()
            .unwrap_or_else(|| vec![char_id.clone()]);
        let pose = self.selected_char_pose();
        let clear_layer1 = self.active_pose_skips_expression();
        let expr_layer1 = self.selected_char_expr_layer1();
        let expr_layer2 = if clear_layer2 {
            None
        } else {
            self.selected_char_expr_layer2()
        };
        // 若该角色已在舞台上，前置插入 `show` 时不强行覆写其既有站位；未在场时才附带默认站位出场
        let default_pos = if self.is_character_on_stage(&char_id) {
            None
        } else {
            Some(self.effective_sks_pose_id_for_active_char())
        };
        Some(StudioEditOp::SwitchExpression {
            char_id,
            aliases,
            pose,
            expr_layer1,
            clear_layer1,
            expr_layer2,
            clear_layer2,
            default_pos,
        })
    }

    /// 构造指定自定义扩展 Tab 的结构化剧本编辑动作。
    pub fn build_custom_tab_edit_op(&self, tab_idx: usize) -> Option<StudioEditOp> {
        let tab = self.custom_tabs.get(tab_idx)?;
        match tab.kind {
            EditorCustomTabKind::ProtagonistAvatar => Some(StudioEditOp::SetDialogueTag {
                tag: tab.selected_tag.clone(),
                managed_tags: tab.managed_tags.clone(),
                preserve_dense_fast_prefix: true,
                midline_switch_tags: tab.midline_switch_tags.clone(),
            }),
            EditorCustomTabKind::DialogueTag => Some(StudioEditOp::SetDialogueTag {
                tag: tab.selected_tag.clone(),
                managed_tags: tab.managed_tags.clone(),
                preserve_dense_fast_prefix: false,
                midline_switch_tags: tab.midline_switch_tags.clone(),
            }),
            EditorCustomTabKind::CommandPresets => {
                let tag = tab.selected_tag.as_deref()?;
                let item = tab
                    .items
                    .iter()
                    .find(|it| it.tag.eq_ignore_ascii_case(tag))?;
                let cmd = item
                    .command
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(item.tag.trim());
                if cmd.is_empty() {
                    None
                } else {
                    Some(StudioEditOp::InsertCommand {
                        command: cmd.to_string(),
                    })
                }
            }
        }
    }

    /// 构造站位切换的结构化编辑动作（默认优先挂载到当前说话人差分后面，手动锁非说话人时定向改写该角色）。
    pub fn build_pose_edit_op(&self, pose_id: String) -> StudioEditOp {
        let target_tag = self.effective_target_char_tag().map(str::to_string);
        let aliases = target_tag
            .as_deref()
            .and_then(|t| self.char_aliases.get(t).cloned())
            .unwrap_or_else(|| target_tag.clone().into_iter().collect());
        let attrs = if target_tag
            .as_deref()
            .is_some_and(|t| self.active_character_tag().is_some_and(|a| a.eq_ignore_ascii_case(t)))
        {
            self.active_character_attrs()
        } else {
            Vec::new()
        };
        let explicit_char = self.char_manual_override
            && target_tag
                .as_deref()
                .is_some_and(|t| !self.is_character_current_speaker(t));
        StudioEditOp::SwitchPose {
            pose_id,
            char_id: target_tag,
            aliases,
            attrs,
            explicit_char,
        }
    }

    /// 构造动画切换的结构化编辑动作（默认优先挂载到当前说话人差分与站位后面，手动锁非说话人时定向改写该角色）。
    pub fn build_animation_edit_op(&self, anim_name: String) -> StudioEditOp {
        let target_tag = self.effective_target_char_tag().map(str::to_string);
        let aliases = target_tag
            .as_deref()
            .and_then(|t| self.char_aliases.get(t).cloned())
            .unwrap_or_else(|| target_tag.clone().into_iter().collect());
        let matches_active = target_tag
            .as_deref()
            .is_some_and(|t| self.active_character_tag().is_some_and(|a| a.eq_ignore_ascii_case(t)));
        let attrs = if matches_active {
            self.active_character_attrs()
        } else {
            Vec::new()
        };
        let default_pos = target_tag.as_deref().and_then(|t| {
            if self.is_character_on_stage(t) {
                None
            } else if matches_active {
                let p = self.effective_sks_pose_id_for_active_char();
                (!p.is_empty()).then_some(p)
            } else {
                self.char_default_poses.get(t).cloned()
            }
        });
        let explicit_char = self.char_manual_override
            && target_tag
                .as_deref()
                .is_some_and(|t| !self.is_character_current_speaker(t));
        StudioEditOp::SwitchAnimation {
            anim_name,
            char_id: target_tag,
            aliases,
            attrs,
            default_pos,
            explicit_char,
        }
    }

    /// 构造当前 Tab 选中项对应的结构化剧本编辑动作（供底部「插入当前行」按钮调用）。
    pub fn current_studio_edit_op(&self) -> Option<StudioEditOp> {
        match self.tab {
            DevTab::Speaker => Some(StudioEditOp::SwitchSpeaker {
                char_id: self.selected_speaker_id.clone(),
            }),
            DevTab::Expression => {
                if self.is_expression_cg_mode() {
                    self.build_cg_edit_op()
                } else {
                    self.build_expression_edit_op(false)
                }
            }
            DevTab::Pose => self
                .selected_pose
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|pose_id| self.build_pose_edit_op(pose_id.to_string())),
            DevTab::Background => self.active_background_name().map(|bg| {
                let clean = bg.strip_prefix("bg ").unwrap_or(bg).to_string();
                StudioEditOp::SwitchBackground { bg_name: clean }
            }),
            DevTab::Music => Some(StudioEditOp::SwitchMusic {
                music_name: self.active_music_stem(),
            }),
            DevTab::Sound => Some(StudioEditOp::SwitchSound {
                sound_name: self.active_sound_name(),
                looping: self.sound_looping,
            }),
            DevTab::Canvas => Some(StudioEditOp::SwitchCanvas {
                canvas_id: self.selected_canvas_id.clone(),
            }),
            DevTab::Animation => self
                .selected_animation_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|anim_name| self.build_animation_edit_op(anim_name.to_string())),
            DevTab::Logs => None,
            DevTab::Custom(idx) => self.build_custom_tab_edit_op(idx),
        }
    }

    pub fn tab_index(&self) -> usize {
        match self.tab {
            DevTab::Speaker => 0,
            DevTab::Expression => 1,
            DevTab::Pose => 2,
            DevTab::Background => 3,
            DevTab::Music => 4,
            DevTab::Sound => 5,
            DevTab::Canvas => 6,
            DevTab::Animation => 7,
            DevTab::Logs => 8,
            DevTab::Custom(idx) => 9 + idx,
        }
    }
}

fn stage_cursor_key(vm: &GameVm) -> String {
    format!(
        "g={};pc={};sp={}:{}",
        vm.ui.in_game as u8,
        vm.current_pc(),
        vm.ui.dialogue.speaker_id,
        vm.ui.dialogue.speaker,
    )
}

fn stage_speaker_key(vm: &GameVm) -> String {
    format!(
        "g={};sp={}:{}",
        vm.ui.in_game as u8,
        vm.ui.dialogue.speaker_id,
        vm.ui.dialogue.speaker,
    )
}

fn path_stem_str(path: &str) -> &str {
    std::path::Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
}

/// 将音效资产路径提取为 `.sks` `play sound <name>` 逻辑名（保留子目录相对名并去掉音频扩展名）。
pub fn sound_logical_name(path: &str) -> String {
    let norm = path.trim().replace('\\', "/");
    let low = norm.to_ascii_lowercase();
    let mut start = 0usize;
    if low.starts_with("assets/") {
        start += "assets/".len();
    }
    let rest_low = &low[start..];
    for prefix in ["audio/sound/", "audio/sfx/", "sound/", "sfx/"] {
        if rest_low.starts_with(prefix) {
            start += prefix.len();
            break;
        }
    }
    let tail = &norm[start..];
    let stripped = match tail.rfind('.') {
        Some(dot) if tail[..dot].rfind('/').map_or(true, |slash| dot > slash) => &tail[..dot],
        _ => tail,
    };
    if stripped.is_empty() {
        path_stem_str(&norm).to_string()
    } else {
        stripped.to_string()
    }
}

fn is_pure_narrator(id: &str, display_name: &str, resource_id: &str) -> bool {
    let id_l = id.trim().to_ascii_lowercase();
    let dn = display_name.trim();
    let res_l = resource_id.trim().to_ascii_lowercase();
    id_l == "nr"
        || id_l == "narrator"
        || dn == "旁白"
        || dn.eq_ignore_ascii_case("narrator")
        || (dn.is_empty() && (res_l.is_empty() || res_l == "narrator"))
}

fn build_speaker_catalog(vm: &GameVm) -> Vec<SpeakerCardInfo> {
    let mut cards: Vec<SpeakerCardInfo> = Vec::new();
    if !vm.catalog.sks_characters.is_empty() {
        // 先收集同 resource_id / slot_id 的全部别名
        let mut by_res_aliases: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut by_slot_aliases: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for decl in vm.catalog.sks_characters.values() {
            let res_l = decl.resource_id.trim().to_ascii_lowercase();
            if !res_l.is_empty() && res_l != "narrator" {
                by_res_aliases
                    .entry(res_l)
                    .or_default()
                    .insert(decl.id.clone());
            }
            if let Some(slot) = decl.slot_id.as_deref().filter(|s| !s.trim().is_empty()) {
                by_slot_aliases
                    .entry(slot.to_ascii_lowercase())
                    .or_default()
                    .insert(decl.id.clone());
            }
        }

        // 按 (display_name, resource_id) 去重分组（纯旁白角色已由固定首卡承担）
        let mut groups: BTreeMap<(String, String), Vec<&saki_script::SksCharacterDecl>> =
            BTreeMap::new();
        for decl in vm.catalog.sks_characters.values() {
            if is_pure_narrator(&decl.id, &decl.display_name, &decl.resource_id) {
                continue;
            }
            let dn_key = decl.display_name.trim().to_string();
            let res_key = decl.resource_id.trim().to_ascii_lowercase();
            let key = if res_key.is_empty() || res_key == "narrator" {
                (dn_key, String::new())
            } else {
                (dn_key, res_key)
            };
            groups.entry(key).or_default().push(decl);
        }

        for ((dn, res_l), mut decls) in groups {
            decls.sort_by(|a, b| {
                let a_match_res = !res_l.is_empty() && a.id.eq_ignore_ascii_case(&res_l);
                let b_match_res = !res_l.is_empty() && b.id.eq_ignore_ascii_case(&res_l);
                let a_match_slot = a
                    .slot_id
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&a.id));
                let b_match_slot = b
                    .slot_id
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&b.id));
                b_match_res
                    .cmp(&a_match_res)
                    .then_with(|| b_match_slot.cmp(&a_match_slot))
                    .then_with(|| a.id.len().cmp(&b.id.len()))
                    .then_with(|| a.id.cmp(&b.id))
            });
            let primary = decls[0];
            let mut aliases: BTreeSet<String> = decls.iter().map(|d| d.id.clone()).collect();
            if !res_l.is_empty() {
                if let Some(set) = by_res_aliases.get(&res_l) {
                    aliases.extend(set.iter().cloned());
                }
            }
            if let Some(slot) = primary.slot_id.as_deref() {
                if let Some(set) = by_slot_aliases.get(&slot.to_ascii_lowercase()) {
                    aliases.extend(set.iter().cloned());
                }
            }

            let portrait_layers = if !res_l.is_empty() {
                vm.resolve_character_preview_layers(&primary.id, None, None, None)
            } else {
                Vec::new()
            };

            let display_name = if dn.is_empty() {
                primary.id.clone()
            } else {
                dn
            };
            cards.push(SpeakerCardInfo {
                id: primary.id.clone(),
                display_name,
                resource_id: if res_l.is_empty() {
                    String::new()
                } else {
                    primary.resource_id.clone()
                },
                aliases: aliases.into_iter().collect(),
                default_pose_id: primary.default_pose_id.clone(),
                portrait_layers,
            });
        }
    } else {
        // Ren'Py 回退：收集 `vm.characters` + `layered_images`
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for (id, cdef) in &vm.characters {
            if is_pure_narrator(id, &cdef.display_name, "") {
                continue;
            }
            seen.insert(id.clone());
            let portrait_layers = if vm.catalog.layered_images.contains_key(id)
                || vm.catalog.images.contains_key(id)
            {
                vm.resolve_character_preview_layers(id, None, None, None)
            } else {
                Vec::new()
            };
            cards.push(SpeakerCardInfo {
                id: id.clone(),
                display_name: if cdef.display_name.trim().is_empty() {
                    id.clone()
                } else {
                    cdef.display_name.clone()
                },
                resource_id: id.clone(),
                aliases: vec![id.clone()],
                default_pose_id: None,
                portrait_layers,
            });
        }
        for decl in vm.catalog.layered_images.values() {
            let low = decl.name.to_ascii_lowercase();
            if seen.contains(&decl.name)
                || low.starts_with("cg")
                || low == "hidden_end"
                || low.starts_with("end")
            {
                continue;
            }
            let portrait_layers =
                vm.resolve_character_preview_layers(&decl.name, None, None, None);
            cards.push(SpeakerCardInfo {
                id: decl.name.clone(),
                display_name: decl.name.clone(),
                resource_id: decl.name.clone(),
                aliases: vec![decl.name.clone()],
                default_pose_id: None,
                portrait_layers,
            });
        }
    }

    // 有立绘头像的角色优先靠前，同类按 ID 稳定排序
    cards.sort_by(|a, b| {
        b.portrait_layers
            .is_empty()
            .cmp(&a.portrait_layers.is_empty())
            .reverse()
            .then_with(|| a.id.cmp(&b.id))
    });
    cards
}

fn resolve_active_speaker_id(
    speakers: &[SpeakerCardInfo],
    speaker_id: &str,
    speaker_name: &str,
) -> Option<String> {
    let sid = speaker_id.trim();
    let sname = speaker_name.trim();
    if sid.is_empty() && sname.is_empty() {
        return None;
    }
    if !sid.is_empty() {
        if is_pure_narrator(sid, sname, "") {
            return None;
        }
        if let Some(card) = speakers.iter().find(|s| {
            s.id.eq_ignore_ascii_case(sid)
                || s.aliases.iter().any(|a| a.eq_ignore_ascii_case(sid))
        }) {
            return Some(card.id.clone());
        }
        return Some(sid.to_string());
    }
    if is_pure_narrator("", sname, "") {
        return None;
    }
    speakers
        .iter()
        .find(|s| s.display_name == sname)
        .map(|s| s.id.clone())
}

/// 按当前项目/打开文件的脚本格式自动生成 `.rpy` 或 `.sks` 指令。
pub fn generate_script_snippet(state: &DevToolsState) -> String {
    if state.script_syntax_sks {
        generate_sks_snippet(state)
    } else {
        generate_rpy_snippet(state)
    }
}

/// 根据当前舞台调试器状态生成可直接复制/插入 `.sks` 剧本的演出指令。
pub fn generate_sks_snippet(state: &DevToolsState) -> String {
    let with_suffix = match state.transition.as_str() {
        "dissolve" => " with diss",
        "fade" => " with fade",
        "wipe" => " with wipe",
        "blink" => " with blink",
        "pixel" => " with pixel",
        _ => "",
    };

    match state.snippet_kind {
        SnippetKind::Speaker => match state.selected_speaker_id.as_deref() {
            Some(id) if !id.trim().is_empty() => format!("{id} \"…\""),
            _ => "\"…\"".into(),
        },
        SnippetKind::Character => {
            if let Some(tag) = state.active_character_tag() {
                let attrs = state.active_character_attrs();
                let mut cmd = format!("show {tag}");
                if !attrs.is_empty() {
                    cmd.push(' ');
                    cmd.push_str(&attrs.join(" "));
                }
                let pos = state.effective_sks_pose_id_for_active_char();
                if !pos.is_empty() {
                    cmd.push_str(" at ");
                    cmd.push_str(&pos);
                }
                cmd
            } else {
                "// 未选中立绘角色".into()
            }
        }
        SnippetKind::Pose => match state
            .selected_pose
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(pose_id) => {
                if let Some(tag) = state.effective_target_char_tag() {
                    let mut cmd = format!("show {tag}");
                    if state
                        .active_character_tag()
                        .is_some_and(|t| t.eq_ignore_ascii_case(tag))
                    {
                        let attrs = state.active_character_attrs();
                        if !attrs.is_empty() {
                            cmd.push(' ');
                            cmd.push_str(&attrs.join(" "));
                        }
                    }
                    cmd.push_str(" at ");
                    cmd.push_str(pose_id);
                    cmd
                } else {
                    format!("show char at {pose_id}")
                }
            }
            None => "// 未选中站位".into(),
        },
        SnippetKind::Background => {
            if let Some(bg) = state.active_background_name() {
                let clean = bg.strip_prefix("bg ").unwrap_or(bg);
                format!("scene {clean}{with_suffix}")
            } else {
                "scene #000000".into()
            }
        }
        SnippetKind::Cg => {
            if let Some(cg) = state.active_cg_name() {
                format!("cg {cg}{with_suffix}")
            } else {
                "// 未选中 CG".into()
            }
        }
        SnippetKind::Music => {
            if let Some(path) = state.active_music_path() {
                let stem = path_stem_str(path);
                format!("play music {stem}")
            } else {
                "stop music".into()
            }
        }
        SnippetKind::Sound => {
            if let Some(name) = state.active_sound_name() {
                if state.sound_looping {
                    format!("play sound {name} loop")
                } else {
                    format!("play sound {name}")
                }
            } else {
                "stop sound".into()
            }
        }
        SnippetKind::Canvas => match state.selected_canvas_id.as_deref() {
            Some(id) if !id.trim().is_empty() => format!("canvas {id}"),
            _ => "hide canvas".into(),
        },
        SnippetKind::Animation => match state.selected_animation_name.as_deref() {
            Some(anim) if !anim.trim().is_empty() => {
                if let Some(tag) = state.effective_target_char_tag() {
                    let attrs = if state
                        .active_character_tag()
                        .is_some_and(|t| t.eq_ignore_ascii_case(tag))
                    {
                        state.active_character_attrs()
                    } else {
                        Vec::new()
                    };
                    let mut cmd = format!("show {tag}");
                    if !attrs.is_empty() {
                        cmd.push(' ');
                        cmd.push_str(&attrs.join(" "));
                    }
                    let pos = state.effective_sks_pose_id_for_active_char();
                    if !pos.is_empty() {
                        cmd.push_str(" at ");
                        cmd.push_str(&pos);
                    }
                    cmd.push_str(" an ");
                    cmd.push_str(anim);
                    cmd
                } else {
                    format!("an {anim}")
                }
            }
            _ => "// 当前项目未定义动画预设".into(),
        },
        SnippetKind::Cinematic => {
            if let Some(clip) = &state.active_cinematic {
                format!("fx {clip}")
            } else {
                "fx none".into()
            }
        }
        SnippetKind::CustomTab(idx) => generate_custom_tab_snippet(state, idx),
    }
}

/// 根据当前舞台调试器状态生成可直接复制/插入剧本的标准 `.rpy` 演出指令。
pub fn generate_rpy_snippet(state: &DevToolsState) -> String {
    let with_suffix = match state.transition.as_str() {
        "dissolve" => " with dissolve",
        "fade" => " with fade",
        _ => "",
    };

    match state.snippet_kind {
        SnippetKind::Speaker => match state.selected_speaker_id.as_deref() {
            Some(id) if !id.trim().is_empty() => format!("{id} \"…\""),
            _ => "\"…\"".into(),
        },
        SnippetKind::Character => {
            if let Some(tag) = state.active_character_tag() {
                let attrs = state.active_character_attrs();
                let mut cmd = format!("show {tag}");
                if !attrs.is_empty() {
                    cmd.push(' ');
                    cmd.push_str(&attrs.join(" "));
                }
                if !state.char_position.is_empty()
                    && state.char_position != "keep"
                    && state.char_position != "default"
                {
                    cmd.push_str(" at ");
                    cmd.push_str(&state.char_position);
                }
                cmd.push_str(with_suffix);
                cmd
            } else {
                "# 未选中立绘角色".into()
            }
        }
        SnippetKind::Pose => match state
            .selected_pose
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(pose_id) => {
                if let Some(tag) = state
                    .active_stage_char
                    .as_deref()
                    .or_else(|| state.active_character_tag())
                {
                    format!("show {tag} at {pose_id}")
                } else {
                    format!("show char at {pose_id}")
                }
            }
            None => "# 未选中站位".into(),
        },
        SnippetKind::Background => {
            if let Some(bg) = state.active_background_name() {
                let mut cmd = format!("scene {bg}");
                if matches!(state.bg_lighting.as_str(), "dusk" | "night")
                    && !bg.split_whitespace().any(|t| t == state.bg_lighting)
                {
                    cmd.push(' ');
                    cmd.push_str(&state.bg_lighting);
                }
                cmd.push_str(with_suffix);
                cmd
            } else {
                "scene black".into()
            }
        }
        SnippetKind::Cg => {
            if let Some(cg) = state.active_cg_name() {
                format!("scene {cg}{with_suffix}")
            } else {
                "# 未选中 CG".into()
            }
        }
        SnippetKind::Music => {
            if let Some(path) = state.active_music_path() {
                format!("play music \"{path}\" fadein 0.5")
            } else {
                "stop music fadeout 0.5".into()
            }
        }
        SnippetKind::Sound => {
            if let Some(path) = state.active_sound_path() {
                if state.sound_looping {
                    format!("play sound \"{path}\" loop")
                } else {
                    format!("play sound \"{path}\"")
                }
            } else {
                "stop sound".into()
            }
        }
        SnippetKind::Canvas => match state.selected_canvas_id.as_deref() {
            Some(id) if !id.trim().is_empty() => format!("canvas {id}"),
            _ => "hide canvas".into(),
        },
        SnippetKind::Animation => match state.selected_animation_name.as_deref() {
            Some(anim) if !anim.trim().is_empty() => {
                if let Some(tag) = state
                    .active_stage_char
                    .as_deref()
                    .or_else(|| state.active_character_tag())
                {
                    format!("show {tag} at {anim}")
                } else {
                    format!("at {anim}")
                }
            }
            _ => "# 未选中动画".into(),
        },
        SnippetKind::Cinematic => {
            if let Some(clip) = &state.active_cinematic {
                format!(
                    "$ cinematic_video_show(\"{clip}\", opacity={:.2})",
                    state.cinematic_opacity
                )
            } else {
                "$ cinematic_video_clear()".into()
            }
        }
        SnippetKind::CustomTab(idx) => generate_custom_tab_snippet(state, idx),
    }
}

fn generate_custom_tab_snippet(state: &DevToolsState, tab_idx: usize) -> String {
    let Some(tab) = state.custom_tabs.get(tab_idx) else {
        return "// 自定义扩展 Tab 未加载".into();
    };
    match tab.kind {
        EditorCustomTabKind::ProtagonistAvatar | EditorCustomTabKind::DialogueTag => {
            match tab
                .selected_tag
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(tag) => tag.to_string(),
                None => format!("// {}（清除行尾标签）", tab.clear_label),
            }
        }
        EditorCustomTabKind::CommandPresets => {
            if let Some(sel) = tab.selected_tag.as_deref() {
                if let Some(item) = tab.items.iter().find(|it| it.tag.eq_ignore_ascii_case(sel)) {
                    if let Some(cmd) = item
                        .command
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return cmd.to_string();
                    }
                    return item.tag.clone();
                }
            }
            "// 未选中指令预设".into()
        }
    }
}

fn expand_preview_template(tpl: &str, token: &str) -> String {
    tpl.replace("{expr}", token).replace("{tag}", token)
}

fn build_resolved_custom_tabs(
    vm: &GameVm,
    prev_selections: &BTreeMap<String, Option<String>>,
) -> Vec<ResolvedCustomTab> {
    let dlg_ext = &vm.project_config.dialogue_ext;
    let midline_tags: Vec<String> = dlg_ext
        .midline_expression_switches
        .iter()
        .map(|s| s.tag.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut out = Vec::new();
    for cfg in &vm.project_config.editor.custom_tabs {
        let id = cfg.id.trim().to_string();
        let title = cfg.title.trim().to_string();
        if id.is_empty() || title.is_empty() {
            continue;
        }
        let template = cfg
            .preview_template
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if matches!(cfg.kind, EditorCustomTabKind::ProtagonistAvatar)
                    || cfg
                        .source
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case("dialogue_ext.protagonist_expressions"))
                {
                    dlg_ext
                        .protagonist_avatar_template
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                } else {
                    None
                }
            });

        let mut items: Vec<ResolvedCustomTabItem> = Vec::new();
        if cfg
            .source
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("dialogue_ext.protagonist_expressions"))
        {
            for expr in &dlg_ext.protagonist_expressions {
                let tag = expr.tag.trim().to_string();
                if tag.is_empty() {
                    continue;
                }
                let label = if expr.label.trim().is_empty() {
                    tag.clone()
                } else {
                    expr.label.trim().to_string()
                };
                let split_preview_paths = expr.split_preview.as_ref().and_then(|[l, r]| {
                    template.map(|tpl| {
                        [
                            expand_preview_template(tpl, l.trim()),
                            expand_preview_template(tpl, r.trim()),
                        ]
                    })
                });
                let preview_path = if split_preview_paths.is_none() {
                    template.map(|tpl| expand_preview_template(tpl, &tag))
                } else {
                    None
                };
                items.push(ResolvedCustomTabItem {
                    tag,
                    label,
                    preview_path,
                    split_preview_paths,
                    command: None,
                });
            }
        }

        // 合并/覆盖显式声明的 items
        for raw in &cfg.items {
            let tag = raw.tag.trim().to_string();
            if tag.is_empty() {
                continue;
            }
            let label = if raw.label.trim().is_empty() {
                tag.clone()
            } else {
                raw.label.trim().to_string()
            };
            let split_preview_paths = raw.split_preview.as_ref().and_then(|[l, r]| {
                if let Some(tpl) = template {
                    Some([
                        expand_preview_template(tpl, l.trim()),
                        expand_preview_template(tpl, r.trim()),
                    ])
                } else {
                    Some([l.trim().to_string(), r.trim().to_string()])
                }
            });
            let preview_path = raw
                .preview
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    if split_preview_paths.is_none() {
                        template.map(|tpl| expand_preview_template(tpl, &tag))
                    } else {
                        None
                    }
                });
            let item = ResolvedCustomTabItem {
                tag: tag.clone(),
                label,
                preview_path,
                split_preview_paths,
                command: raw.command.clone(),
            };
            if let Some(existing) = items
                .iter_mut()
                .find(|it| it.tag.eq_ignore_ascii_case(&tag))
            {
                *existing = item;
            } else {
                items.push(item);
            }
        }

        let managed_tags: Vec<String> = items.iter().map(|it| it.tag.clone()).collect();
        let clear_label = cfg
            .clear_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if matches!(cfg.kind, EditorCustomTabKind::ProtagonistAvatar) {
                    "默认 / 旁白".into()
                } else {
                    "默认 / 无".into()
                }
            });
        let clear_preview_path = cfg
            .clear_preview
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                if matches!(cfg.kind, EditorCustomTabKind::ProtagonistAvatar) {
                    dlg_ext
                        .narrator_avatar
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                } else {
                    None
                }
            });

        let selected_tag = prev_selections
            .get(&id)
            .cloned()
            .unwrap_or_else(|| {
                if cfg.allow_clear {
                    None
                } else {
                    items.first().map(|it| it.tag.clone())
                }
            });

        out.push(ResolvedCustomTab {
            id,
            title,
            kind: cfg.kind.clone(),
            insert_after: cfg.insert_after.clone(),
            allow_clear: cfg.allow_clear,
            clear_label,
            clear_preview_path,
            items,
            managed_tags,
            midline_switch_tags: if matches!(cfg.kind, EditorCustomTabKind::ProtagonistAvatar) {
                midline_tags.clone()
            } else {
                Vec::new()
            },
            selected_tag,
            active_stage_tag: None,
        });
    }
    out
}

fn sync_custom_tabs_from_vm(tabs: &mut [ResolvedCustomTab], vm: &GameVm) {
    let dialogue_tags = &vm.ui.dialogue.dialogue_tags;
    let protagonist_expr = vm.ui.dialogue.protagonist_expression.as_deref();

    for tab in tabs.iter_mut() {
        match tab.kind {
            EditorCustomTabKind::ProtagonistAvatar => {
                // 1. 优先精确匹配当前行尾标签（含 `fuzu_then_avert` 等复合标签，以及 `dense_fast_<expr>`）
                let mut matched: Option<String> = None;
                for raw in dialogue_tags {
                    let t = raw.trim();
                    if let Some(found) = tab
                        .items
                        .iter()
                        .find(|it| it.tag.eq_ignore_ascii_case(t))
                    {
                        matched = Some(found.tag.clone());
                        break;
                    }
                    let lower = t.to_ascii_lowercase();
                    if let Some(rest) = lower.strip_prefix("dense_fast_") {
                        if let Some(found) = tab
                            .items
                            .iter()
                            .find(|it| it.tag.eq_ignore_ascii_case(rest))
                        {
                            matched = Some(found.tag.clone());
                            break;
                        }
                    }
                }
                // 2. 无显式标签时，舞台激活绿点反映 VM 实际展示的主角默认表情（如主角默认 `fuzu`）；
                //    若面板开启了 `allow_clear`，无显式行尾标签时保持 `selected_tag = None`（选中「默认 / 旁白」），
                //    保证点击「默认 / 旁白」后再点「插入当前行」能干净清除行尾标签而非误写回默认名。
                let mut active = matched.clone();
                if active.is_none() {
                    if let Some(expr) = protagonist_expr.map(str::trim).filter(|s| !s.is_empty()) {
                        if let Some(found) = tab
                            .items
                            .iter()
                            .find(|it| it.tag.eq_ignore_ascii_case(expr))
                        {
                            active = Some(found.tag.clone());
                        }
                    }
                }
                tab.active_stage_tag = active.clone();
                tab.selected_tag = if matched.is_some() || !tab.allow_clear {
                    active
                } else {
                    None
                };
            }
            EditorCustomTabKind::DialogueTag => {
                let matched = dialogue_tags.iter().find_map(|raw| {
                    let t = raw.trim();
                    tab.items
                        .iter()
                        .find(|it| it.tag.eq_ignore_ascii_case(t))
                        .map(|it| it.tag.clone())
                });
                tab.active_stage_tag = matched.clone();
                tab.selected_tag = matched;
            }
            EditorCustomTabKind::CommandPresets => {}
        }
    }
}

/// 统一执行舞台调试操作并返回简短反馈文案（供 `saki_runtime` 与 `saki_launcher` 共享）。
pub fn apply_devtools_action(
    action: &DevToolsAction,
    vm: &mut GameVm,
    state: &mut DevToolsState,
) -> Option<String> {
    match action {
        DevToolsAction::ApplyStudioEdit(op) => {
            match op {
                StudioEditOp::SwitchSpeaker { char_id } => {
                    let msg = match char_id {
                        Some(id) => format!("切换当前角色: {id}"),
                        None => "切换当前角色: 旁白".into(),
                    };
                    state.push_log(msg.clone());
                    Some(msg)
                }
                StudioEditOp::SwitchExpression {
                    char_id,
                    pose,
                    expr_layer1,
                    expr_layer2,
                    clear_layer2,
                    default_pos,
                    ..
                } => {
                    let mut attrs = Vec::new();
                    if let Some(p) = pose {
                        attrs.push(p.clone());
                    }
                    if let Some(e1) = expr_layer1 {
                        attrs.push(e1.clone());
                    }
                    if !clear_layer2 {
                        if let Some(e2) = expr_layer2 {
                            attrs.push(e2.clone());
                        }
                    }
                    vm.dev_set_character(
                        char_id,
                        &attrs,
                        default_pos.as_deref().or(Some("keep")),
                        Some("none"),
                    );
                    let msg = format!("应用差分: {char_id} {}", attrs.join(" "));
                    state.push_log(msg.clone());
                    Some(msg)
                }
                StudioEditOp::SwitchCg { cg_spec } => {
                    vm.dev_set_cg(cg_spec, Some("none"));
                    let msg = format!("应用 CG 差分: {cg_spec}");
                    state.push_log(msg.clone());
                    Some(msg)
                }
                StudioEditOp::SwitchBackground { bg_name } => {
                    vm.dev_set_background(bg_name, None, Some("none"));
                    let msg = format!("应用背景: {bg_name}");
                    state.push_log(msg.clone());
                    Some(msg)
                }
                StudioEditOp::SwitchMusic { music_name } => {
                    state.music_preview_original = None;
                    vm.dev_preview_music(music_name.as_deref());
                    let msg = match music_name {
                        Some(m) => format!("应用音乐: {m}"),
                        None => "应用: 停止音乐".into(),
                    };
                    state.push_log(msg.clone());
                    Some(msg)
                }
                StudioEditOp::SwitchSound {
                    sound_name,
                    looping,
                } => {
                    state.sound_preview_original = None;
                    vm.dev_apply_sound(sound_name.as_deref(), *looping);
                    let msg = match sound_name {
                        Some(s) if *looping => format!("应用音效: {s} (循环)"),
                        Some(s) => format!("应用音效: {s}"),
                        None => "应用: 停止音效".into(),
                    };
                    state.push_log(msg.clone());
                    Some(msg)
                }
                StudioEditOp::SwitchCanvas { canvas_id } => {
                    state.canvas_preview_original = None;
                    vm.dev_preview_canvas(canvas_id.as_deref());
                    let msg = match canvas_id {
                        Some(id) => format!("应用画布: {id}"),
                        None => "应用: 隐藏画布".into(),
                    };
                    state.push_log(msg.clone());
                    Some(msg)
                }
                StudioEditOp::SwitchPose {
                    pose_id, char_id, ..
                } => {
                    state.pose_preview_active = false;
                    state.pose_preview_char_tag = None;
                    state.pose_preview_spawned = false;
                    state.selected_pose = Some(pose_id.clone());
                    let pref = char_id
                        .as_deref()
                        .or_else(|| state.effective_target_char_tag());
                    let _ = vm.dev_preview_pose(pref, pose_id, true);
                    let msg = format!("应用站位: {pose_id}");
                    state.push_log(msg.clone());
                    Some(msg)
                }
                StudioEditOp::SwitchAnimation {
                    anim_name,
                    char_id,
                    attrs,
                    default_pos,
                    ..
                } => {
                    state.anim_preview_target = None;
                    state.selected_animation_name = Some(anim_name.clone());
                    let pref = char_id
                        .as_deref()
                        .or_else(|| state.effective_target_char_tag());
                    let _ = vm.dev_preview_animation(
                        anim_name,
                        pref,
                        attrs,
                        default_pos.as_deref(),
                        None,
                    );
                    let msg = format!("应用动画: {anim_name}");
                    state.push_log(msg.clone());
                    Some(msg)
                }
                StudioEditOp::SetDialogueTag {
                    tag,
                    managed_tags,
                    preserve_dense_fast_prefix,
                    ..
                } => {
                    vm.dev_set_dialogue_tag(
                        tag.as_deref(),
                        managed_tags,
                        *preserve_dense_fast_prefix,
                    );
                    let msg = match tag.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(t) => format!("应用行尾标签: {t}"),
                        None => "清除行尾标签（恢复默认）".into(),
                    };
                    state.push_log(msg.clone());
                    Some(msg)
                }
                StudioEditOp::InsertCommand { command } => {
                    let msg = format!("插入指令: {command}");
                    state.push_log(msg.clone());
                    Some(msg)
                }
            }
        }
        DevToolsAction::PreviewDialogueTag {
            tab_idx,
            tag,
            managed_tags,
            preserve_dense_fast_prefix,
        } => {
            if let Some(tab) = state.custom_tabs.get_mut(*tab_idx) {
                tab.selected_tag = tag.clone();
            }
            vm.dev_set_dialogue_tag(
                tag.as_deref(),
                managed_tags,
                *preserve_dense_fast_prefix,
            );
            let msg = match tag.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(t) => format!("预览对话框头像/标签: {t}"),
                None => "预览: 默认 / 旁白".into(),
            };
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::PreviewMusic(track) => {
            if state.music_preview_original.is_none() {
                state.music_preview_original = Some(vm.current_music_spec().map(str::to_string));
            }
            vm.dev_preview_music(track.as_deref());
            let msg = match track {
                Some(t) => format!("试听音乐: {}", path_stem_str(t)),
                None => "试听: 停止音乐".into(),
            };
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::RestoreMusicPreview => {
            if let Some(orig) = state.music_preview_original.take() {
                vm.dev_preview_music(orig.as_deref());
                let msg = "已还原原 BGM".to_string();
                state.push_log(msg.clone());
                Some(msg)
            } else {
                None
            }
        }
        DevToolsAction::PreviewSound { track, looping } => {
            if state.sound_preview_original.is_none() {
                state.sound_preview_original = Some(vm.active_looping_sounds().to_vec());
            }
            vm.dev_preview_sound(track.as_deref(), *looping);
            let msg = match track {
                Some(t) if *looping => format!("试听音效: {} (循环)", path_stem_str(t)),
                Some(t) => format!("试听音效: {}", path_stem_str(t)),
                None => "试听: 停止音效".into(),
            };
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::RestoreSoundPreview => {
            if let Some(orig) = state.sound_preview_original.take() {
                vm.dev_restore_sound_preview(&orig);
                let msg = "已停止音效试听".to_string();
                state.push_log(msg.clone());
                Some(msg)
            } else {
                None
            }
        }
        DevToolsAction::PreviewCanvas(canvas_id) => {
            if state.canvas_preview_original.is_none() {
                state.canvas_preview_original = Some(vm.active_canvas_id().map(str::to_string));
            }
            vm.dev_preview_canvas(canvas_id.as_deref());
            let msg = match canvas_id {
                Some(id) => format!("预览画布: {id}"),
                None => "预览: 隐藏画布".into(),
            };
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::RestoreCanvasPreview => {
            if let Some(orig) = state.canvas_preview_original.take() {
                vm.dev_preview_canvas(orig.as_deref());
                let msg = "已还原原画布".to_string();
                state.push_log(msg.clone());
                Some(msg)
            } else {
                None
            }
        }
        DevToolsAction::PreviewAnimation {
            name,
            char_tag,
            attrs,
            position,
        } => {
            let prev_spawned = state.anim_preview_target.clone();
            let pos_opt = (!position.trim().is_empty()).then_some(position.as_str());
            if let Some((actual_tag, newly_spawned)) =
                vm.dev_preview_animation(name, char_tag.as_deref(), attrs, pos_opt, None)
            {
                let was_spawned = newly_spawned
                    || prev_spawned
                        .as_ref()
                        .is_some_and(|(t, sp)| *sp && t.eq_ignore_ascii_case(&actual_tag));
                state.anim_preview_target = Some((actual_tag.clone(), was_spawned));
                let msg = format!("演示动画: {name} ({actual_tag})");
                state.push_log(msg.clone());
                Some(msg)
            } else {
                let msg = if state.characters.is_empty() {
                    format!("当前项目无可用立绘，无法舞台演示动画: {name}")
                } else {
                    format!("未找到动画预设: {name}")
                };
                state.push_log(msg.clone());
                Some(msg)
            }
        }
        DevToolsAction::RestoreAnimationPreview => {
            if let Some((tag, spawned)) = state.anim_preview_target.take() {
                vm.dev_restore_animation_preview(Some(tag.as_str()), spawned);
                let msg = "已复位动画预览".to_string();
                state.push_log(msg.clone());
                Some(msg)
            } else {
                None
            }
        }
        DevToolsAction::PreviewPose { pose_id, char_tag } => {
            let prev_spawned = state.pose_preview_spawned;
            let prev_tag = state.pose_preview_char_tag.clone();
            match vm.dev_preview_pose(char_tag.as_deref(), pose_id, true) {
                Ok((actual_tag, newly_spawned)) => {
                    let was_spawned = newly_spawned
                        || (prev_spawned
                            && prev_tag
                                .as_deref()
                                .is_some_and(|t| t.eq_ignore_ascii_case(&actual_tag)));
                    state.pose_preview_active = true;
                    state.pose_preview_char_tag = Some(actual_tag.clone());
                    state.pose_preview_spawned = was_spawned;
                    state.selected_pose = Some(pose_id.clone());
                    let msg = format!("预览站位: {pose_id} ({actual_tag})");
                    state.push_log(msg.clone());
                    Some(msg)
                }
                Err(err) => {
                    state.push_log(err.clone());
                    Some(err)
                }
            }
        }
        DevToolsAction::RestorePosePreview => {
            if state.pose_preview_active {
                state.pose_preview_active = false;
                let spawned = state.pose_preview_spawned;
                state.pose_preview_spawned = false;
                if let Some(tag) = state.pose_preview_char_tag.take() {
                    vm.dev_restore_pose_preview(&tag, spawned);
                    let msg = "已复位站位预览".to_string();
                    state.push_log(msg.clone());
                    Some(msg)
                } else {
                    None
                }
            } else {
                None
            }
        }
        DevToolsAction::OpenPoseEditor { .. } | DevToolsAction::OpenAnimationEditor { .. } => None,
        DevToolsAction::ApplyBackground {
            name,
            lighting,
            transition,
        } => {
            vm.dev_set_background(name, Some(lighting.as_str()), Some(transition.as_str()));
            let msg = format!("已切换背景: {name}");
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::ApplyCharacter {
            tag,
            attrs,
            position,
            transition,
        } => {
            vm.dev_set_character(tag, attrs, Some(position.as_str()), Some(transition.as_str()));
            let msg = format!("已切换立绘: {tag} {}", attrs.join(" "));
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::ClearCharacter(tag) => {
            vm.dev_clear_character(tag.as_deref());
            let msg = match tag {
                Some(t) => format!("已隐藏立绘: {t}"),
                None => "已清空舞台角色立绘".into(),
            };
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::ApplyCg { name, transition } => {
            vm.dev_set_cg(name, Some(transition.as_str()));
            let msg = format!("已切换 CG: {name}");
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::ApplyCinematic { clip_id, opacity } => {
            vm.dev_set_cinematic(clip_id.as_deref(), *opacity);
            state.active_cinematic = clip_id.clone();
            let msg = match clip_id {
                Some(id) => format!("已启用后期滤镜: {id}"),
                None => "已关闭后期滤镜".into(),
            };
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::PlayMusic(path) => {
            vm.dev_preview_music(Some(path.as_str()));
            let msg = format!("播放 BGM: {path}");
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::StopMusic => {
            vm.dev_preview_music(None);
            let msg = "已停止 BGM".to_string();
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::PlaySound { path, looping } => {
            vm.dev_preview_sound(Some(path.as_str()), *looping);
            let msg = format!("播放音效: {path}");
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::StopSound => {
            vm.dev_preview_sound(None, false);
            let msg = "已停止音效".to_string();
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::JumpLabel(label) => {
            if vm.jump_to_label(label) {
                state.refresh_vars_from_vm(vm);
                let msg = format!("已跳转至 label {label}");
                state.push_log(msg.clone());
                Some(msg)
            } else {
                let msg = format!("未找到 label: {label}");
                state.push_log(msg.clone());
                Some(msg)
            }
        }
        DevToolsAction::SetVar { key, value } => {
            vm.dev_set_var(key, value);
            state.refresh_vars_from_vm(vm);
            let msg = format!("已设置变量 {key} = {value}");
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::HotReload => match vm.reload_scripts_preserving_position() {
            Ok(rep) => {
                state.music_preview_original = None;
                state.sound_preview_original = None;
                state.canvas_preview_original = None;
                state.pose_preview_active = false;
                state.pose_preview_char_tag = None;
                state.pose_preview_spawned = false;
                state.sync_from_vm(vm);
                let loc = match (&rep.file, rep.line) {
                    (Some(f), Some(l)) => format!("{f}:{l}"),
                    _ => "主菜单".into(),
                };
                let msg = format!(
                    "热重载完成：{} 个脚本 ({}) @ {loc}",
                    rep.reloaded_files, rep.matched_by
                );
                state.push_log(msg.clone());
                Some(msg)
            }
            Err(e) => {
                let msg = format!("热重载失败: {e}");
                state.push_log(msg.clone());
                Some(msg)
            }
        },
        DevToolsAction::ReturnToTitle => {
            state.music_preview_original = None;
            state.sound_preview_original = None;
            state.canvas_preview_original = None;
            state.pose_preview_active = false;
            state.pose_preview_char_tag = None;
            state.pose_preview_spawned = false;
            vm.dev_return_to_title();
            let msg = "已返回标题画面".to_string();
            state.push_log(msg.clone());
            Some(msg)
        }
        DevToolsAction::ToggleAutoReload(enabled) => {
            state.insert_auto_reload = *enabled;
            None
        }
        DevToolsAction::CloseDrawer => {
            state.open = false;
            None
        }
        DevToolsAction::CopySnippet(_) | DevToolsAction::InsertSnippet { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_generation_formats_clean_rpy_and_sks_statements() {
        let mut st = DevToolsState::default();
        st.characters.push(LayeredImageCatalogInfo {
            name: "hero".into(),
            groups: vec![
                ("base".into(), vec!["base1".into(), "base2".into()]),
                ("expr".into(), vec!["normal".into(), "smile".into()]),
            ],
            standalone_attrs: vec!["blush".into(), "tears".into()],
        });
        st.char_group_selections.insert("base".into(), 1);
        st.char_group_selections.insert("expr".into(), 1);
        st.char_standalone_selected.insert("blush".into());
        st.char_position = "center".into();
        st.transition = "dissolve".into();
        st.snippet_kind = SnippetKind::Character;
        assert_eq!(
            generate_rpy_snippet(&st),
            "show hero base2 smile blush at center with dissolve"
        );

        st.backgrounds.push("bg home".into());
        st.bg_lighting = "dusk".into();
        st.snippet_kind = SnippetKind::Background;
        assert_eq!(generate_rpy_snippet(&st), "scene bg home dusk with dissolve");

        st.music_tracks
            .push(("assets/music/theme.mp3".into(), "主题曲".into()));
        st.snippet_kind = SnippetKind::Music;
        assert_eq!(
            generate_rpy_snippet(&st),
            "play music \"assets/music/theme.mp3\" fadein 0.5"
        );

        // SKS 语法验证
        st.script_syntax_sks = true;
        st.char_position = "default".into();
        st.snippet_kind = SnippetKind::Character;
        assert_eq!(
            generate_script_snippet(&st),
            "show hero base2 smile blush at pose",
            "SKS 默认站位必须输出 at pose 而非 at center"
        );

        st.char_default_poses
            .insert("hero".into(), "char_center".into());
        assert_eq!(
            generate_script_snippet(&st),
            "show hero base2 smile blush at char_center"
        );

        st.snippet_kind = SnippetKind::Background;
        assert_eq!(generate_script_snippet(&st), "scene home with diss");
        st.snippet_kind = SnippetKind::Music;
        assert_eq!(generate_script_snippet(&st), "play music theme");
        st.music_stop_selected = true;
        assert_eq!(generate_script_snippet(&st), "stop music");

        st.snippet_kind = SnippetKind::Canvas;
        st.selected_canvas_id = Some("pixel_rain".into());
        assert_eq!(generate_script_snippet(&st), "canvas pixel_rain");
        st.selected_canvas_id = None;
        assert_eq!(generate_script_snippet(&st), "hide canvas");

        st.snippet_kind = SnippetKind::Speaker;
        st.selected_speaker_id = Some("hero".into());
        assert_eq!(generate_script_snippet(&st), "hero \"…\"");
        st.selected_speaker_id = None;
        assert_eq!(generate_script_snippet(&st), "\"…\"");

        st.set_tab(DevTab::Pose);
        st.selected_pose = Some("close_up".into());
        assert_eq!(
            generate_script_snippet(&st),
            "show hero base2 smile blush at close_up"
        );
        assert_eq!(
            st.current_studio_edit_op(),
            Some(StudioEditOp::SwitchPose {
                pose_id: "close_up".into(),
                char_id: Some("hero".into()),
                aliases: vec!["hero".into()],
                attrs: vec!["base2".into(), "smile".into(), "blush".into()],
                explicit_char: false,
            })
        );
        st.set_tab(DevTab::Animation);
        st.selected_animation_name = Some("bounce".into());
        assert_eq!(
            st.current_studio_edit_op(),
            Some(StudioEditOp::SwitchAnimation {
                anim_name: "bounce".into(),
                char_id: Some("hero".into()),
                aliases: vec!["hero".into()],
                attrs: vec!["base2".into(), "smile".into(), "blush".into()],
                default_pos: Some("char_center".into()),
                explicit_char: false,
            })
        );
        st.set_tab(DevTab::Pose);
        st.characters.clear();
        st.active_stage_char = None;
        assert_eq!(generate_script_snippet(&st), "show char at close_up");
    }

    #[test]
    fn sks_pose_id_never_overwritten_to_center_on_sync() {
        let dir = std::env::temp_dir().join(format!(
            "saki_devtools_pose_sync_{}",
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
             pose: scale=1.3 xcenter=0.5 ycenter=0.7 anchor=center\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "nr : \"旁白\" : narrator\n\
             aru : \"阿尔\" : aru at pose\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\nshow aru pose1 happy at pose\naru \"你好\"\n",
        )
        .unwrap();
        // 写入 1x1 占位 png 文件名以供资源扫描索引
        let tiny_png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        std::fs::write(dir.join("Assets/images/characters/aru-pose1.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/characters/aru-happy.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/characters/aru-sad.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/characters/aru--blush.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/images/backgrounds/room.png"), tiny_png).unwrap();
        std::fs::write(dir.join("Assets/music/theme.m4a"), b"fake").unwrap();

        let save_dir = dir.join("saves");
        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(save_dir).unwrap()),
        )
        .expect("load synthetic sks project");

        let mut st = DevToolsState::default();
        st.sync_from_vm(&vm);
        assert!(st.script_syntax_sks);
        assert_eq!(st.speakers.len(), 1);
        assert_eq!(st.speakers[0].id, "aru");
        assert!(
            st.music_tracks.iter().any(|(p, _)| p.ends_with("theme.m4a")),
            "应扫描到 Assets/music/*.m4a"
        );

        // 通过 dev_set_character(None / "default" / "pose") 上场，确认 sks_pose_id == Some("pose") 且 scale == 1.3
        vm.dev_set_character("aru", &["pose1".into(), "happy".into()], None, Some("none"));
        let obj = vm
            .scene
            .layers
            .get("master")
            .unwrap()
            .iter()
            .find(|o| o.tag == "aru")
            .expect("aru on stage");
        assert_eq!(obj.sks_pose_id.as_deref(), Some("pose"));
        assert!(
            (obj.transform.viewport_height_scale.unwrap_or(0.0) - 1.3).abs() < 1e-3,
            "默认站位应使用 poses.sks 的 pose (scale=1.3) 而非 center (scale=0)"
        );

        // sync_stage_from_vm 绝不能因 xcenter=0.5 && !auto_position 把 char_position 覆写为 "center"
        st.sync_stage_from_vm(&vm);
        assert_eq!(st.char_position, "pose");
        st.snippet_kind = SnippetKind::Character;
        let snippet = generate_script_snippet(&st);
        assert!(
            snippet.ends_with(" at pose") && !snippet.contains("at center"),
            "生成片段应保留 at pose: {snippet}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sks_project_sync_stage_from_vm_tracks_live_progress_and_preserves_transition() {
        let Some(raw) = std::env::var_os("SAKI_TEST_SKS_PROJECT") else {
            return;
        };
        let project = std::path::PathBuf::from(raw);
        if !project.join("GameScript").is_dir() {
            return;
        }
        let save_dir =
            std::env::temp_dir().join(format!("saki_dev_sync_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&save_dir);
        let mut vm = GameVm::load_project(
            project,
            Box::new(saki_assets::LocalSaveStorage::new(save_dir.clone()).unwrap()),
        )
        .expect("load SKS project");

        let mut st = DevToolsState::default();
        st.transition = "none".into();
        st.sync_from_vm(&vm);
        assert!(!st.backgrounds.is_empty());
        assert!(!st.characters.is_empty());
        assert!(!st.cgs.is_empty());
        assert_eq!(st.active_stage_char, None);
        assert_eq!(st.active_stage_cg, None);
        assert_eq!(st.transition, "none");

        vm.dev_set_character(
            "x",
            &["pose2".into(), "happy".into()],
            Some("left"),
            Some("none"),
        );
        vm.dev_set_background("bamboo", Some("dusk"), Some("none"));
        st.sync_stage_from_vm(&vm);

        assert_eq!(st.transition, "none", "sync_stage_from_vm 不得覆盖用户转场偏好");
        assert_eq!(st.active_background_name(), Some("bamboo-yuu"));
        assert_eq!(st.bg_lighting, "dusk");
        assert_eq!(st.active_stage_char.as_deref(), Some("x"));
        assert_eq!(st.active_character_tag(), Some("x"));
        assert_eq!(st.char_position, "left");
        assert!(
            st.active_character_attrs().contains(&"pose2".to_string())
                && st.active_character_attrs().contains(&"happy".to_string()),
            "应同步当前角色的 pose 与表情: {:?}",
            st.active_character_attrs()
        );

        vm.dev_clear_character(None);
        st.sync_stage_from_vm(&vm);
        assert_eq!(st.active_stage_char, None);
        assert!(!st.characters.is_empty());
        assert!(st.active_character_tag().is_some());

        vm.dev_set_cg("cg_cp1_1 happy", Some("none"));
        st.sync_stage_from_vm(&vm);
        assert_eq!(st.active_stage_cg.as_deref(), Some("cg_cp1_1 happy"));
        assert_eq!(st.active_cg_name(), Some("cg_cp1_1 happy"));

        let _ = std::fs::remove_dir_all(&save_dir);
    }

    #[test]
    fn non_speaker_expression_override_survives_preview_and_reload_until_cursor_advances() {
        let dir = std::env::temp_dir().join(format!(
            "saki_devtools_non_speaker_expr_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/characters")).unwrap();

        std::fs::write(
            dir.join("GameScript/configs/poses.sks"),
            "pose: scale=1.2 xcenter=0.5 ycenter=0.7 anchor=center\n\
             left: scale=1.2 xcenter=0.25 ycenter=0.7 anchor=center\n\
             right: scale=1.2 xcenter=0.75 ycenter=0.7 anchor=center\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "nr : \"旁白\" : narrator\n\
             aru : \"阿尔\" : aru at left\n\
             lin : \"林寒\" : lin at right\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\n\
             show aru pose1 happy at left\n\
             show lin pose1 calm at right\n\
             aru \"第一句由阿尔说话。\"\n\
             lin \"第二句轮到林寒说话。\"\n",
        )
        .unwrap();
        let tiny_png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        for fname in [
            "aru-pose1.png",
            "aru-happy.png",
            "aru-sad.png",
            "lin-pose1.png",
            "lin-calm.png",
            "lin-angry.png",
        ] {
            std::fs::write(dir.join("Assets/images/characters").join(fname), tiny_png).unwrap();
        }
        std::fs::write(
            dir.join("project.json"),
            r#"{"name":"NonSpeakerTest","display_name":"NonSpeakerTest","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();

        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(dir.join("saves")).unwrap()),
        )
        .unwrap();
        vm.start_new_game();

        let mut st = DevToolsState::default();
        st.sync_from_vm(&vm);
        assert_eq!(st.active_stage_speaker_id.as_deref(), Some("aru"));
        assert_eq!(st.active_character_tag(), Some("aru"));

        // 1. 当前是 aru 说话，用户手动切换到非说话人 lin 的差分面板：应自动还原 lin 当前舞台状态（calm @ right）
        let lin_idx = st
            .characters
            .iter()
            .position(|c| c.name == "lin")
            .expect("lin char");
        st.select_expression_character(lin_idx);
        assert!(st.char_manual_override);
        assert_eq!(st.active_character_tag(), Some("lin"));
        assert_eq!(st.selected_char_expr_layer1().as_deref(), Some("calm"));
        assert_eq!(st.char_position, "right");
        assert!(st.is_character_on_stage("lin"));

        // 2. 点击预览 lin 的 angry 差分，执行 ApplyCharacter + sync_stage_from_vm 后绝不能弹回 aru！
        let angry_idx = st.characters[lin_idx]
            .groups
            .iter()
            .find(|(g, _)| g == "expr")
            .unwrap()
            .1
            .iter()
            .position(|e| e == "angry")
            .unwrap();
        st.char_group_selections.insert("expr".into(), angry_idx);
        apply_devtools_action(
            &DevToolsAction::ApplyCharacter {
                tag: "lin".into(),
                attrs: st.active_character_attrs(),
                position: "keep".into(),
                transition: "none".into(),
            },
            &mut vm,
            &mut st,
        );
        st.sync_stage_from_vm(&vm);
        assert!(st.char_manual_override, "同句预览不得重置手动选择");
        assert_eq!(st.active_character_tag(), Some("lin"), "预览后不得弹回当前说话人 aru");
        assert_eq!(st.selected_char_expr_layer1().as_deref(), Some("angry"));
        assert_eq!(st.char_position, "right", "应保持 lin 原有站位 right");

        // 3. 构造编辑指令应精确指向 lin 且不在场站位字段为 None（保留既有站位）
        let op = st.build_expression_edit_op(false).unwrap();
        assert!(matches!(
            op,
            StudioEditOp::SwitchExpression {
                ref char_id,
                ref expr_layer1,
                default_pos: None,
                ..
            } if char_id == "lin" && expr_layer1.as_deref() == Some("angry")
        ));

        // 4. 模拟保存并热重载（同一说话人语境）后仍保留手动选中的 lin
        st.sync_from_vm(&vm);
        assert!(st.char_manual_override);
        assert_eq!(st.active_character_tag(), Some("lin"));

        // 5. 推进到下一句对话（pc / 说话人变化）后，自动清除手动覆盖并跟随新句说话人
        assert!(vm.jump_to_file_line("GameScript/labels/start.sks", 5));
        st.sync_stage_from_vm(&vm);
        assert!(!st.char_manual_override);
        assert_eq!(st.active_stage_speaker_id.as_deref(), Some("lin"));
        assert_eq!(st.active_character_tag(), Some("lin"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_editor_extensions_pose_no_expression_and_protagonist_avatar_tab() {
        let dir = std::env::temp_dir().join(format!(
            "saki_devtools_json_ext_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("GameScript/configs")).unwrap();
        std::fs::create_dir_all(dir.join("GameScript/labels")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/characters/pose")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/images/characters/emoji")).unwrap();
        std::fs::create_dir_all(dir.join("Assets/gui/player")).unwrap();

        std::fs::write(
            dir.join("project.json"),
            r#"{"name":"JsonExtTest","display_name":"JsonExtTest","engine":"saki_engine2","start_label":"start","extra_asset_roots":["Assets"]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("saki.config.json"),
            r#"{
              "version": 1,
              "ui_profile": "pixel_pip",
              "dialogue_ext": {
                "protagonist_speaker_id": "me",
                "protagonist_display_names": ["我"],
                "protagonist_default_expression": "fuzu",
                "protagonist_avatar_template": "Assets/gui/player/{expr}.png",
                "narrator_avatar": "Assets/gui/player/narrator.png",
                "protagonist_expressions": [
                  { "tag": "fuzu", "label": "平常" },
                  { "tag": "happy", "label": "开心" },
                  { "tag": "sad", "label": "难过" },
                  { "tag": "fuzu_then_avert", "label": "平常→移开", "split_preview": ["fuzu", "avert"] }
                ],
                "midline_expression_switches": [
                  { "tag": "fuzu_then_avert", "from_expr": "fuzu", "to_expr": "avert", "trigger_chars": ["啊"] }
                ]
              },
              "editor": {
                "character_pose_rules": {
                  "shioke": [
                    {
                      "poses": ["pose4"],
                      "no_expression": true,
                      "allow_overlays": false,
                      "note": "pose4 已切换头角度，无需选择表情"
                    },
                    {
                      "poses": ["pose1"],
                      "excluded_expressions": ["empty"]
                    }
                  ]
                },
                "custom_tabs": [
                  {
                    "id": "protagonist_avatar",
                    "title": "主角差分",
                    "kind": "protagonist_avatar",
                    "insert_after": "expression",
                    "source": "dialogue_ext.protagonist_expressions",
                    "allow_clear": true,
                    "clear_label": "默认 / 旁白",
                    "clear_preview": "Assets/gui/player/narrator.png"
                  }
                ]
              }
            }"#,
        )
        .unwrap();

        std::fs::write(
            dir.join("GameScript/configs/characters.sks"),
            "//chara//\nme : \"我\" : narrator\nxk : \"萧可\" : shioke at cp2center\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/configs/poses.sks"),
            "//pos//\ncp2center: scale=1.3 xcenter=0.5 ycenter=0.7 anchor=center\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("GameScript/labels/start.sks"),
            "label start\nshow xk pose1 happy at cp2center\nxk \"你好\"\nme \"（测试主角头像）\" sad\n\"旁白句\"\n",
        )
        .unwrap();

        let tiny_png = [
            0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
        ];
        for f in [
            "Assets/images/characters/pose/shioke-pose1.png",
            "Assets/images/characters/pose/shioke-pose4.png",
            "Assets/images/characters/pose/shioke-pose4-foreground.png",
            "Assets/images/characters/emoji/shioke-empty.png",
            "Assets/images/characters/emoji/shioke-happy.png",
            "Assets/images/characters/emoji/shioke-unhappy.png",
            "Assets/gui/player/fuzu.png",
            "Assets/gui/player/happy.png",
            "Assets/gui/player/sad.png",
            "Assets/gui/player/avert.png",
            "Assets/gui/player/narrator.png",
        ] {
            std::fs::write(dir.join(f), &tiny_png).unwrap();
        }

        let mut vm = GameVm::load_project(
            dir.clone(),
            Box::new(saki_assets::LocalSaveStorage::new(dir.join("saves")).unwrap()),
        )
        .unwrap();
        vm.start_new_game();
        assert!(vm.jump_to_file_line("GameScript/labels/start.sks", 3));

        let mut st = DevToolsState::default();
        st.sync_from_vm(&vm);

        // 1. pose1 下排除 empty 表情
        let (_, vis_p1) = st.visible_expr_layer1_for_active_pose().unwrap();
        assert!(vis_p1.iter().all(|(_, name)| name != "empty"));
        assert!(vis_p1.iter().any(|(_, name)| name == "happy"));

        // 2. 切到 pose4（no_expression: true）：隐藏表情网格，不发多余表情，运行时图层不叠错脸
        let p4_idx = st.characters[st.char_idx]
            .groups
            .iter()
            .find(|(g, _)| g == "pose")
            .unwrap()
            .1
            .iter()
            .position(|p| p == "pose4")
            .unwrap();
        st.char_group_selections.insert("pose".into(), p4_idx);
        st.ensure_valid_expr_selection_for_active_pose();
        st.set_tab(DevTab::Expression);

        assert!(st.active_pose_skips_expression());
        assert!(st.visible_expr_layer1_for_active_pose().is_none());
        assert_eq!(st.active_character_attrs(), vec!["pose4".to_string()]);
        assert_eq!(generate_sks_snippet(&st), "show xk pose4 at cp2center");
        let edit_op = st.build_expression_edit_op(false).unwrap();
        assert!(matches!(
            edit_op,
            StudioEditOp::SwitchExpression {
                ref char_id,
                pose: Some(ref p),
                expr_layer1: None,
                clear_layer1: true,
                ..
            } if char_id == "xk" && p == "pose4"
        ));

        // 验证运行时对 pose4 既不自动回退默认表情，也不叠加历史第一层表情
        let p4_layers_none = vm
            .catalog
            .sks_assets
            .resolve_character_layers("shioke", Some("pose4"), None);
        assert_eq!(p4_layers_none.len(), 2);
        assert!(p4_layers_none.iter().all(|l| {
            let dbg = format!("{:?}", l.source);
            !dbg.contains("happy") && !dbg.contains("empty")
        }));
        let p4_layers_with_old = vm
            .catalog
            .sks_assets
            .resolve_character_layers("shioke", Some("pose4"), Some("happy"));
        assert_eq!(p4_layers_with_old.len(), 2);

        // 3. 验证「主角差分」自定义 Tab 插入在「差分」之后并自动加载 4 个表情（含 split_preview）
        let tabs = st.visible_tabs();
        let expr_pos = tabs.iter().position(|(t, _)| *t == DevTab::Expression).unwrap();
        assert_eq!(tabs[expr_pos + 1], (DevTab::Custom(0), "主角差分".to_string()));
        assert_eq!(st.custom_tabs[0].items.len(), 4);
        assert_eq!(
            st.custom_tabs[0].items[3].split_preview_paths,
            Some([
                "Assets/gui/player/fuzu.png".to_string(),
                "Assets/gui/player/avert.png".to_string()
            ])
        );

        // 4. 跳到主角对白行 `me "..." sad`，自定义 Tab 自动高亮 sad
        assert!(vm.jump_to_file_line("GameScript/labels/start.sks", 4));
        st.sync_stage_from_vm(&vm);
        assert_eq!(st.custom_tabs[0].active_stage_tag.as_deref(), Some("sad"));
        assert_eq!(st.custom_tabs[0].selected_tag.as_deref(), Some("sad"));

        // 5. 单击预览 `happy`，实时更新 VM 对话框头像为 Assets/gui/player/happy.png
        st.set_tab(DevTab::Custom(0));
        let managed = st.custom_tabs[0].managed_tags.clone();
        apply_devtools_action(
            &DevToolsAction::PreviewDialogueTag {
                tab_idx: 0,
                tag: Some("happy".into()),
                managed_tags: managed.clone(),
                preserve_dense_fast_prefix: true,
            },
            &mut vm,
            &mut st,
        );
        st.sync_stage_from_vm(&vm);
        assert_eq!(
            vm.ui
                .extended
                .as_ref()
                .and_then(|e| e.active_player_avatar.as_deref()),
            Some("Assets/gui/player/happy.png")
        );
        assert_eq!(generate_sks_snippet(&st), "happy");

        // 6. 单击「默认 / 旁白」清除标签：舞台回落默认头像 fuzu，selected_tag 保持 None 以便写回清除标签
        apply_devtools_action(
            &DevToolsAction::PreviewDialogueTag {
                tab_idx: 0,
                tag: None,
                managed_tags: managed,
                preserve_dense_fast_prefix: true,
            },
            &mut vm,
            &mut st,
        );
        st.sync_stage_from_vm(&vm);
        assert_eq!(
            vm.ui
                .extended
                .as_ref()
                .and_then(|e| e.active_player_avatar.as_deref()),
            Some("Assets/gui/player/fuzu.png")
        );
        assert_eq!(st.custom_tabs[0].selected_tag, None);
        assert!(matches!(
            st.current_studio_edit_op(),
            Some(StudioEditOp::SetDialogueTag { tag: None, .. })
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
