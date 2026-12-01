//! 共享实时创作与调试工具箱（供游戏内 `F12` 浮窗与启动器 Unity 式工作台右侧检查器复用）。
//!
//! 包含三大核心模块：
//! - `watcher`: 基于 `notify` 的 150ms 防抖全资产文件监听（区分 `.rpy` / 图片 / 音频 / `ui_src/`）；
//! - `state`: 共享舞台调试器状态与 `.rpy` 指令生成器（`generate_rpy_snippet`）；
//! - `overlay`: 零第三方 GUI 依赖的原生 GPU 绘制与交互面板（基于 `UiDrawCommand` + `TextEngine`）。

pub mod overlay;
pub mod state;
pub mod watcher;

pub use overlay::{DevToolsPanelUi, DevToolsTheme, render_devtools_panel, render_ingame_overlay};
pub use state::{
    DevTab, DevToolsAction, DevToolsState, SnippetKind, apply_devtools_action,
    generate_rpy_snippet, generate_script_snippet, generate_sks_snippet,
};
pub use watcher::{AssetChange, ProjectFileWatcher};
