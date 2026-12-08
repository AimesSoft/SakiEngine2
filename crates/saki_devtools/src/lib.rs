//! 共享实时创作与调试工具箱（供游戏内 `F12` 浮窗与启动器工作台右下角五大可视化预览面板复用）。
//!
//! 包含三大核心模块：
//! - `watcher`: 基于 `notify` 的 150ms 防抖全资产文件监听（区分 `.rpy`/`.sks` / 图片 / 音频 / `ui_src/`）；
//! - `state`: 共享舞台调试器状态、结构化编辑指令（`StudioEditOp`）与 `.sks` / `.rpy` 代码生成器；
//! - `overlay`: 零第三方 GUI 依赖的原生 GPU 绘制与交互面板（当前角色 / 差分 / 背景 / 音乐 / Canvas + 日志）。

pub mod overlay;
pub mod state;
pub mod watcher;

pub use overlay::{DevToolsPanelUi, DevToolsTheme, render_devtools_panel, render_ingame_overlay};
pub use state::{
    BackgroundCardInfo, DevTab, DevToolsAction, DevToolsState, PoseFilter, SnippetKind,
    SpeakerCardInfo, StageCharSnapshot, StudioEditOp, apply_devtools_action, generate_rpy_snippet,
    generate_script_snippet, generate_sks_snippet,
};
pub use watcher::{AssetChange, ProjectFileWatcher};
