//! 自动生成给 AI 阅读的 `UI_AUTHORING_SPEC.md` 权威规范文档，以及一键“复制给 AI”提示词。

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;

pub fn generate_ui_authoring_spec(
    ui_src_dir: &Path,
    project_name: &str,
    preview_url: &str,
) -> Result<PathBuf> {
    fs::create_dir_all(ui_src_dir)?;
    let spec_path = ui_src_dir.join("UI_AUTHORING_SPEC.md");
    let dir_display = ui_src_dir.display();

    let content = format!(
        r#"# SakiEngine2 (Pure Rust) — HTML + CSS UI 编写规范

> **本文件由 SakiEngine2 启动器自动生成，专供 AI / 美术前端在编写本游戏 UI 前阅读。**
> - 当前项目：**{project_name}**
> - UI 源码目录：`{dir_display}`
> - 实时热更新预览端口：`{preview_url}`
>
> **核心铁律**：本引擎运行时**不含浏览器/CEF/JS**。你在这里编写的 `.saki.html` + `.css` 会经过 `saki_ui_compiler` 严格检查，再编译为强类型 Rust 绑定代码 + 离线 2x PNG 烘焙皮肤，由引擎自研原生 UI (`taffy` + `parley` + `wgpu`) 1:1 渲染。凡预览端口通过校验的效果，进游戏 100% 一致；凡原生不支持的写法，预览端口会立刻红屏报错，请按报错提示修正。

---

## 1. 画布与文件约定

- 基准逻辑画布固定为 **`1280 × 720`**（运行时自动 DPI 缩放）。
- HTML 文件命名：`screens.saki.html`（或按界面拆分 `main_menu.saki.html`、`dialogue.saki.html` 等），CSS 文件命名：`style.css`（支持多个 `.css`）。
- 每个界面根节点必须标注 `data-saki-screen="<screen_id>"`：
  - 游戏标准界面 ID：`main_menu`、`dialogue`、`settings`、`save`、`load`、`history`、`help`、`choice`、`confirm`
  - 启动器专用界面 ID：`launcher`
- 每次保存文件后，`{preview_url}` 会在 50ms 内自动重新校验并刷新预览。

---

## 2. 五大功能挂载属性（无需一行 JS！）

| 机制 | HTML 属性 | 说明 |
|------|-----------|------|
| **1. 状态只读绑定** | `data-saki-bind="<path>"`<br>`data-saki-visible="<cond>"`<br>`data-saki-selected="<cond>"` | 把引擎每帧推送的 `UiState` 字段自动渲染到文本、可见性或选中态（支持 `!cond`、`path == 'val'`、`path != 'val'`） |
| **2. 命令动作派发** | `data-saki-action="<cmd>"` | 点击按钮时向引擎 VM 派发强类型 `UiCommand`，编译期校验合法性 |
| **3. 交互控件双向绑定** | `data-saki-widget="<type>"`<br>`data-saki-model="<path>"` | 支持 `button`、`slider`、`toggle`、`checkbox`、`dropdown`、`scroll`、`grid`、`input`、`typewriter` |
| **4. 列表模板展开** | `data-saki-for="<list>"` | 由引擎按集合长度复制子节点模板，子节点可用 `item.<field>` 与 `{{{{item.index}}}}` / `{{{{item.slot_id}}}}` |
| **5. 高级逻辑扩展** | `data-saki-custom="<hook_id>"` | 挂载到 Rust 侧强类型 `CustomUiHooks` Trait（用于启动器终端、项目卡片等复杂交互） |

### 合法 `data-saki-bind` / `data-saki-visible` 路径表

- 全局：`game.title`、`game.chapter`、`screen`、`in_game`、`has_continue_save`、`video.playing`
- 对白：`dialogue.visible`、`dialogue.speaker`、`dialogue.text`、`dialogue.has_speaker`、`dialogue.is_read`、`dialogue.is_nvl`、`dialogue.is_adv`、`dialogue.nvl_mode`、`dialogue.web_text`、`dialogue.auto_mode`、`dialogue.skip_mode`、`dialogue.can_rollback`、`dialogue.hidden`（ADV 对话框容器推荐使用 `data-saki-visible="dialogue.is_adv"` 或 `dialogue.visible`，`dialogue.hidden` 仅代表玩家/脚本手动隐藏 UI）
- 选项与弹窗：`choices.visible`、`confirm.visible`、`confirm.message`、`toast.visible`、`toast.message`
- 存档：`save.page`、`save.page_label`、`save.mode_title`
- 设置：`settings.fullscreen`、`settings.master_volume`、`settings.music_volume`、`settings.sound_volume`、`settings.voice_volume`、`settings.text_cps`、`settings.auto_forward_time`、`settings.skip_unseen`、`settings.mouse_parallax`、`settings.graphics_backend`、`settings.active_backend_name`、`settings.active_backend_upper`、`settings.backend_tag`、`settings.backend_active_label`、`settings.backend_restart_pending`、`settings.tab`
- 扩展键：`custom.<任意键名>`（由 Rust `CustomUiHooks` 注入）

### 合法 `data-saki-action` 命令表

- 游戏流程：`start_game`、`continue_game`、`advance`、`rollback`、`choose:{{{{item.index}}}}`、`play_op_video`、`skip_video`
- 快捷控制：`toggle_auto`、`toggle_skip`、`toggle_hide_ui`、`quick_save`、`quick_load`
- 界面切换：`open:main_menu`、`open:dialogue`、`open:settings`、`open:save`、`open:load`、`open:history`、`open:help`、`close_overlay`
- 确认与退出：`return_to_title`、`quit_game`、`confirm_accept`、`confirm_cancel`
- 存档与历史：`save_page:1`..`save_page:10`、`save_slot:{{{{item.slot_id}}}}`、`load_slot:{{{{item.slot_id}}}}`、`history_jump:{{{{item.index}}}}`
- 设置切换：`settings_tab:display`、`settings_tab:audio`、`settings_tab:text`、`set_backend:auto`、`set_backend:metal`、`set_backend:vulkan`、`set_backend:dx12`、`set_backend:opengl`
- 自定义 Hook：`custom:<action>` 或 `custom:<action>:<arg>`

### 合法 `data-saki-for` 数据源

- `choices`（字段：`item.index`、`item.caption`）
- `history`（字段：`item.index`、`item.speaker`、`item.text`）
- `save_slots`（字段：`item.slot_id`、`item.save_name`、`item.excerpt`、`item.timestamp`）
- `nvl_entries`（字段：`item.who`、`item.text`）
- `custom.<list_name>`

---

## 3. 四层 CSS 白名单与烘焙特性

1. **皮肤层（自动 2x PNG 烘焙）**：装饰面板、纸张撕边、复杂渐变、边框与微纹理，给元素加 `data-saki-bake="skin"`（或 `data-saki-bake="states"` 自动烘焙常态+悬停态、`data-saki-bake="slice9"` 九宫格）。
2. **毛玻璃层（实时 GPU Kawase 模糊）**：加 `data-saki-backdrop="blur"`，配合半透明 `background: rgba(...)`，原生端实时采样游戏画面模糊。
3. **布局层（`taffy` 子集）**：支持 `position: absolute | relative`、`top/right/bottom/left`、`width/height`、`display: flex | grid`、`flex-direction`、`justify-content`、`align-items`、`gap`、`padding`、`margin`、`overflow-y: auto`、`border-radius`、`border`、`opacity`。**禁止** `position: sticky`。
4. **动态文本层（`parley` 原生排版）**：支持 `font-family`（本地 `@font-face`）、`font-size`、`font-weight`、`line-height`、`letter-spacing`、`color`、`text-align`、`text-shadow`（光晕）。**禁止** `background-clip: text`、`mix-blend-mode`。
5. **内置动效与 GPU 粒子**（禁止手写 `@keyframes`）：
   - `data-saki-anim`：`fade-in`、`fade-out`、`slide-up`、`slide-down`、`slide-left`、`scale-pop`、`char-blur`、`stagger`、`float`、`pulse`
   - `data-saki-particles`：`dust`、`stars`、`snow`、`rain`、`embers`

### 严格禁止项（触发即编译报错）
- ❌ 任何 `<script>` 标签、内联 `onclick="..."` 等 `on*` 属性、`javascript:` 协议
- ❌ 任何 `http://` / `https://` 远程图片、字体或 CSS（必须完全离线本地相对路径）
- ❌ 任何 `@keyframes`（改用 `data-saki-anim`）
- ❌ `<iframe>` / `<canvas>` / `<object>` / `<embed>`

---

## 4. 最小可运行示例

```html
<section class="screen-main" data-saki-screen="main_menu" data-saki-particles="dust">
  <div class="menu-panel" data-saki-backdrop="blur" data-saki-anim="fade-in">
    <h1 class="title" data-saki-bind="game.title">示例作品</h1>
    <button class="btn" data-saki-action="start_game" data-saki-widget="button">开始游戏</button>
    <button class="btn" data-saki-action="open:settings" data-saki-widget="button">系统设置</button>
  </div>
</section>
```
"#
    );

    fs::write(&spec_path, content)?;
    Ok(spec_path)
}

/// 生成给用户一键“复制给 AI”的完整上下文提示词。
pub fn build_ai_handoff_prompt(
    project_name: &str,
    ui_src_dir: &Path,
    spec_path: &Path,
    preview_url: &str,
) -> String {
    format!(
        "请帮我为 SakiEngine2 项目「{project_name}」编写/修改游戏 HTML + CSS UI。\n\
         1. 请先完整阅读自动生成的编写规范文档：{}\n\
         2. 所有 UI 源码请直接写入该目录：{}\n\
         3. 实时热更新预览服务已启动：{preview_url}（你每次保存文件，端口都会自动执行静态编译器校验并实时更新预览；如果出现红屏编译报错，请按报错提示修正直到 0 error）。\n\
         4. 严禁编写任何 <script>、内联事件或 @keyframes，所有功能请通过规范中的 data-saki-* 属性挂载，这样启动游戏时会自动烘焙并编译成纯 Rust 原生界面。",
        spec_path.display(),
        ui_src_dir.display(),
    )
}
