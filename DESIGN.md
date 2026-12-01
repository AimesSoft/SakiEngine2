# SakiEngine2 架构设计稿

> 状态：架构定稿（核心引擎、渲染、媒体、启动器、原生 UI 与纯 Rust 跨平台底座已全部定型，可进入 M1 实操）  
> 目标目录：`SakiEngine2/`（与旧版 `RenpyEngine/` 独立分目录存放，**新引擎彻底不兼容、不引入 CEF**）  
> 适用范围：全新一代纯 Rust 视觉小说引擎，保留 Ren'Py 演出 `.rpy` + 空壳 `screen.rpy` 写法并兼容既有 Ren'Py 老存档，彻底告别 Python / CEF / JS 与 C 窗口/UI 依赖，面向桌面（Win/macOS/Linux/Steam Deck）、Web（WASM）与主机移植。

---

## 1. 设计目标与边界

### 1.1 已确定的核心原则

1. **路线 A（纯 Rust，零 Python 运行时）**
   - 彻底移除 Python 3.12、Cython、SDL2 渲染胶水、`web_overlay.py`（8,397 行）与 `wgpudraw.py`（1,895 行）。
   - 不在 Rust 中嵌入 `RustPython` 试图跑任意 Python；将现有游戏 `configs/*.rpy` 中反复出现的通用机制（自动扫背景、自动立绘光照、自定义转场、影片/过场视频、鉴赏、成就、本地资源服务等）收编为引擎原生声明式能力，同时提供安全表达式求值器兼容剧本中的 `$` 赋值、条件判断与内置函数调用。
2. **完整保留 Ren'Py 演出手感与基础能力**
   - 原样兼容演出 `.rpy`（背景、立绘、`layeredimage`、ATL 与内联 ATL、转场、自动局部溶解、视差出血、隐藏 UI 镜头、三轨音频、`<from pos>` 切轨、`nvl`~`nvl6`、`web text`、`menu`、回滚、快进、自动推进、开发期毫秒热重载）。
   - 对现有空壳 `screens/*.rpy` 提供**声明级兼容**（识别 `screen` 存在性、`tag`/`zorder`/`key`/`on "show"`/`on "hide"`），**不实现** Ren'Py 庞大的 SL2 原生界面排版与 FreeType 控件渲染。
3. **兼容既有 Ren'Py 老存档（`.save` + `persistent`）**
   - 新引擎写入结构化、带版本号、内容寻址的新格式存档。
   - 内置纯 Rust **只读 Pickle (Protocol 2~5) 数据提取器**，无需 Python 即可无损导入老玩家的 `.save` 与 `persistent`，兼容三层节点恢复与历史 CG 缩放迁移规则。
4. **全链路统一 `wgpu` 渲染（彻底零 CEF、零共享纹理 hack）**
   - 旧版魔改 Ren'Py + CEF 继续保留在独立的 `RenpyEngine/` 目录中维护既有发行版；`SakiEngine2/` **完全不包含 CEF、不引入 `wgpu-hal` 跨进程共享纹理**，保持 100% 安全、可移植的 `wgpu 29.0.3` 管线。
   - 引擎核心通过强类型 `UiState` / `UiEvent` / `UiCommand` 驱动自研 `saki_ui_native`，游戏场景、视频（`liberika`）、毛玻璃、原生 GPU 粒子与 UI 跑在**同一个 `wgpu::Device` 与同一帧渲染图**内，产出单二进制（~20 MB）且支持游戏内切换图形后端（DX12 / Vulkan / OpenGL / Metal，WASM 下无缝落到 WebGPU / WebGL2）。
5. **纯 Rust 优先 & 面向 WASM / 主机的可移植边界**
   - 核心运行时全部坚持纯 Rust 依赖（`winit`、`wgpu`、`taffy`、`parley/swash`、`symphonia`、纯 Rust `image` PNG/JPG/WebP 解码），零 FreeType / HarfBuzz / SDL / C++ 依赖；
   - 严禁核心 crate 直接写死 `std::fs`、阻塞 `sleep` 或系统字体假设，通过 6 个薄平台 Trait 隔离平台差异，使桌面 / WASM / 主机共享 95% 以上同一份纯 Rust 代码。

### 1.2 明确裁掉的边界（不做）

- **不兼容 CEF / 网页运行时**（旧项目留在 `RenpyEngine/`，新引擎彻底单轨走 `saki_ui_native`）。
- Ren'Py SL2 原生界面排版渲染（`frame`/`vbox`/`hbox`/`viewport`/`imagemap`/`style` 继承树）。
- 任意 Python 代码执行、第三方 Python 库 `import`、继承 `renpy.Displayable` 写 Python `render()` 或篡改引擎私有内部对象。
- Ren'Py 旧 GL2 自定义 GLSL 片段与旧 FFmpeg `Movie` 管线（统一用 `wgpu` WGSL 与 `liberika` 原生视频纹理替代）。

---

## 2. 总体架构与 Cargo Workspace 规划

复用现有仓库中的 `native_wgpu` 纯渲染核心思想（去掉 ctypes C ABI 与 CEF 共享纹理层 `web_layer.rs`/`linux_dmabuf.rs`）与 `native_steam`，在同一个纯 Rust Workspace 内强类型直连：

```text
SakiEngine2/
├── Cargo.toml                  # Workspace 根目录
├── DESIGN.md                   # 本文档
├── crates/
│   ├── saki_script/               # .rpy 词法/语法解析、AST、ATL、LayeredImage、空壳 screen 声明、安全表达式、内容寻址 NodeID
│   ├── saki_scene/             # SceneLists、增量属性、sticky_positions、自动光照、LayeredImage 求值、ATL 状态机、转场、视差与镜头
│   ├── saki_vm/                # 剧本执行器、调用栈、menu/快进/AFM/历史、NVL1~6 预排版扫描、状态快照回滚、新存档、UiState/UiCommand 契约
│   ├── saki_legacy_save/       # 纯 Rust 只读 Pickle (v2~5) 解析器 + Ren'Py .save/persistent 导入与三层节点恢复 + CG 旧存档迁移
│   ├── saki_renderer/          # 纯安全 wgpu 29.0.3：统一帧图、Scene/Blur/UI Pass、crop/matrixcolor/dissolve/fade/Kawase blur、GPU 粒子、纹理缓存、多后端切换
│   ├── saki_audio/             # 纯 Rust（symphonia + cpal / kira）：music/sound/voice 三轨混音、fade、queue、<from pos> 毫秒切轨、voice sustain、打字机播音联动
│   ├── saki_video/             # 集成自研 Rust 播放内核 liberika（erika crate, features=["wgpu"]）-> 同 wgpu::Device 视频纹理层（OP/ED 与过场叠层视频）
│   ├── saki_assets/            # 散装目录 + .rpa 归档读取、media_parts 合并、project_config.json、自动背景扫描、文件热重载监听
│   ├── saki_steam/             # 复用 native_steam：纯 Rust Steamworks 成就/覆盖层状态同步
│   ├── saki_ui_compiler/       # [开发/构建期] UI 严格编译门禁（ui-check）、受控端口预览服务（ui-dev）、离线烘焙（bake-ui）与 .rs 绑定代码生成
│   ├── saki_ui_native/         # [唯一 UI 运行时] 烘焙皮肤加载 + taffy/parley + 控件/动效/粒子 → 直出 DrawList 给 saki_renderer (wgpu)
│   └── saki_app/               # 窗口、输入、DPI/1280x720 虚拟坐标、快捷键、防变砖后端切换重启、主循环调度、日志与崩溃报告
└── bins/
    ├── saki_runtime/       # 纯 Rust 单轨游戏运行时主程序（零 CEF）
    ├── saki_launcher/      # 启动器：直接基于本引擎（saki_ui_native + LauncherHooks）编译出的 Release 应用，自举验证原生 UI
    └── saki_cli/           # 校验、lint、ui-check/ui-dev/bake-ui、开发启动、旧存档检验、三平台打包工具（逐步替代 distribute.rpy）
```

---

## 3. 剧本语言兼容与路线 A 收编规格

### 3.1 `.rpy` 演出子集（原生直接支持）

| 类别 | 兼容语句与特性 |
|---|---|
| **流程控制** | `label`、`jump`、`call`、`return`、`if`/`elif`/`else`、`while`、`menu`（含 `if <expr>:` 条件选项）、`pause` |
| **对白与字符** | `Character(name, color=..., image=..., default_at=...)`、旁白、角色台词、`nvl`~`nvl6` 与 `nvl* end`、`web text "..." [preset ...] [duration ...]` / `web text hide` |
| **场景与图像** | `scene`、`show`、`hide`、`show layer <layer> at ...`、`at`、`zorder`、行尾 `with`、`image ... = ...`、`Solid(...)`、`Transform(..., xysize/crop/matrixcolor/blend)` |
| **分层图像** | `layeredimage`：`zoom`、`always`、`group`、`attribute ... [default] [if_all/if_any/if_not ...]`、`Null()`、`Transform(..., blend="multiply")` |
| **动画（ATL）** | `transform <name>:` 与 `show/scene ...:` **内联 ATL 块**；`subpixel`、`xpos`/`ypos`/`xanchor`/`yanchor`/`xalign`/`yalign`/`xcenter`/`ycenter`/`xoffset`/`yoffset`/`zoom`/`xzoom`/`yzoom`/`rotate`/`alpha`/`blur`；`linear`/`ease`/`easein`/`easeout`/`pause`/`repeat`（后续可扩展 `parallel`/`time`） |
| **转场** | `dissolve`、`Dissolve(t)`、`fade`、`Fade(out, hold, in, color=...)`、`vpunch`、`hpunch`、`None`、自定义 `CustomWith` / 关键帧 `Motion` |
| **音频** | `play music/sound/voice`（`fadein`/`fadeout`/`loop`/`noloop`）、`stop`、`queue`、`voice "..."`、`voice sustain`、`renpy.music.get_pos` + `<from pos>` 切轨 |
| **声明与配置** | `define`、`default`、`init [offset]`、`persistent.*`、`config.*`（含 Unicode 标识符如 `config.发行构建`） |
| **安全表达式** | `$` 单行赋值与内置调用、布尔/算术/比较/字符串拼接、`str/int/float/bool` |
| **空壳 Screen** | 识别 `screen <name>(...):` 的 `tag`、`zorder`、`key`、`on "show"`/`on "hide"`；忽略 SL2 排版控件 |

### 3.2 现有 `configs/*.rpy` 的引擎原生收编方案

在典型 Ren'Py 工程中原本用 Python 写在 `game/codes/configs/*.rpy` 里的逻辑，按通用性收编为引擎内置能力与声明式配置（如 `saki.config.json` 或声明式配置段）：

1. **自动背景注册**（原 `auto_backgrounds.rpy`）→ 引擎资源配置 `auto_backgrounds: { root, size }`。
2. **立绘自动光照**（原 `auto_lighting.rpy`）→ 引擎声明式光照规则表（配置目标 tag、背景名匹配规则 → 自动附加 `dusk`/`night`/`lighting_none`）。
3. **自定义转场与关键帧震动**（原 `web_withs.rpy`）→ 引擎内建 `CustomWith`（支持关键帧 `Motion` 偏移 + UI/Shader 效果派发 + 按对白计数自动退出）。
4. **过场视频 / 服装面板 / 故事文字 / OP·ED / 开场 Logo**（原 `cinematic_video.rpy`、`outfit_panel.rpy`、`web_story_text.rpy`、`ending_film.rpy`、`opening_splash.rpy`）→ 升格为引擎通用原语：
   - `ui_state_set(key, payload)` / `ui_state_clear(key)`（**自动纳入存档、回滚与读档同步**）；
   - `ui_wait_event(event_type, timeout)`（彻底取代 `while ... renpy.pause(0.25, hard=True)` 轮询）。
5. **鉴赏 / 主菜单主题 / Steam 成就 / 构建标记**（原 `gallery.rpy`、`main_menu_theme.rpy`、`steam/achievement.rpy`、`build_flags.py`）→ 引擎内置标准服务模块。

---

## 4. 核心演出语义对齐要点

确保“写剧本与画面表现和 Ren'Py 一致”的 6 个关键语义约束：

1. **同 `tag` 增量属性合并**：`show hero smile` 在 `hero` 已在场时，仅替换 `expression` 互斥组，保留其他组（衣服、脸红、眼泪、自动光照、特效）。
2. **`layeredimage` 先离屏合成再参与外层渲染**：防止角色半透明或溶解时，服装/表情/身体图层互相透底穿帮；内部 `zoom (1.0/3.0)` 与 `blend="multiply"` 在离屏阶段完成。
3. **`sticky_positions` + `tag_transform` + 内联 ATL 叠加**：同 `tag` 未 `hide` 前继承当前 `at`；`show ...:` 内联 ATL 块叠加在已有变换之上，并按确定性时间轴推进。
4. **自动局部溶解 vs 全屏 `with`**：完整保留 `show_replace_transition` / `show_appearance_transition` / `hide_transition`，无显式 `with` 时仅对单个变化元素的新旧离屏纹理做局部 `dissolve`。
5. **场景来源标记与视差出血**：仅 `scene` 引入的图层标记 `scene_image = true` 并施加覆盖当前视差位移的中心化出血缩放；隐藏 UI 相机独立管理缩放与拖拽，不篡改玩家视差开关。
6. **`nvl`~`nvl6` 预排版扫描**：进入 `nvl2`/`nvl6` 时静态前瞻扫描至对应 `nvl* end`，计算总行数与文本列表提供给 UI 居中排版。

---

## 5. 统一 `wgpu` 渲染管线（FrameGraph）与多后端切换

基于纯净、零 `unsafe wgpu-hal` 共享纹理 hack 的 **`wgpu 29.0.3`**，在同一个 `wgpu::Device` 与 `CommandEncoder` 内完成全部画面合成：

```text
[Pass 1: Scene Pass] ──▶ scene_rt (按需重绘缓存；场景静态时直接复用)
  ├─ LayeredImage 离屏合成缓存 (normal / multiply)
  ├─ 图层与子项绘制：仿射变换、crop UV、alpha、matrixcolor (4x4+offset)、局部 dissolve
  ├─ 全屏转场：Dissolve / Fade(带颜色) / Motion 位移
  ├─ 原生视频纹理层（liberika / erika::renderer::wgpu，共享 wgpu::Device）
  └─ [预留] 场景级后处理 Shader (暗角、色差、胶片、blur)

[Pass 2: Backdrop Pyramid] ──▶ blur_rt (按需；仅存在毛玻璃节点时执行)
  └─ 对 scene_rt 执行 2~3 级降采样 Kawase Blur，供 UI 任意位置零拷贝采样实现真·背景模糊

[Pass 3: UI Pass] ──▶ Swapchain (最终提交，Steam Overlay 天然位于其上)
  └─ 直接由 saki_renderer 执行 6 条极简 UI 绘制原语（图集/九宫格、两态混合、Mask 实时毛玻璃、Parley 字形/打字机、GPU 粒子、Scissor 裁剪）
```

### 5.1 游戏内切换图形后端（类似《荒野大镖客 2》+ 防变砖自动重启）

彻底去掉 CEF 共享纹理绑定后，整套渲染与视频管线均跑在标准 `wgpu` 上，全面支持切换图形后端：

- **支持矩阵**：
  - Windows：`自动（优先 DX12）` / `DirectX 12` / `Vulkan` / `OpenGL`
  - Linux：`自动（优先 Vulkan）` / `Vulkan` / `OpenGL`
  - macOS：固定 `Metal`
- **单后端实例化与串行回退（避坑硬约束）**：
  - `wgpu::Instance::new()` **严禁混传 `Backends::VULKAN | Backends::GL`**（规避 Linux NVIDIA Wayland 下 EGL 提前初始化导致 panic 的已知坑）。
  - 自动模式严格按优先级**逐个单独实例化**（如 Linux 先仅用 `Backends::VULKAN`，明确探测失败后才销毁并改用 `Backends::GL`）；手动指定模式只实例化唯一选定后端。
- **WGSL 跨后端兼容约束**：所有引擎内置 Shader 仅使用标准 Vertex + Fragment Shader（不强制 Compute）并遵守 OpenGL/WebGL 兼容子集（uniform 16 字节对齐、避免 Vulkan/Metal 专有扩展），一套 WGSL 通吃 Metal / DX12 / Vulkan / OpenGL。
- **游戏内切换与防变砖流程**：
  - 为避免同进程硬切图形 API 导致 Windows `SetPixelFormat` 冲突、驱动状态残留与 Steam Overlay 失效，采用 **「写入 `pending_backend` 试运行标记 → 自动写临时现场快照 → 0.5 秒安全自动重启并恢复当前画面」**；
  - 新进程成功呈现首帧后将 `pending_backend` 转正；若目标后端在老旧驱动下初始化失败或闪退，自动回退至上一可用后端并给出提示，绝不变砖。
  - 同时保留命令行应急参数 `--backend=vulkan|dx12|opengl|metal`。

> 性能优势：鼠标视差、ATL 动画、转场、粒子、毛玻璃全在 `wgpu` 内部单进程闭环，无跨进程纹理拷贝与浏览器重绘功耗。

---

## 6. 音频、视频与启动器设计

### 6.1 音频（`saki_audio` — 纯 Rust 音频栈）
- 使用纯 Rust 生态（`symphonia` 解码 OGG/MP3/WAV/FLAC + `cpal` 独立混音线程，或基于 `kira`）；
- 统一管理 `music` / `sound` / `voice` 三轨、独立/总音量与静音、`fadein`/`fadeout`、`loop`/`queue`、`<from pos>` 毫秒精确跳转切轨、`voice sustain`，并支持与 UI 打字机进度联动触发语音。

### 6.2 视频（`saki_video` — 集成自研 Rust 内核 `liberika`）
- 直接复用自研 Rust 播放内核 **`liberika`（`erika` crate，`AimesSoft/liberika`，MPL-2.0）**，启用精简特性：`default-features = false, features = ["wgpu"]`（关闭游戏运行时不需要的 `libass`、`embedded-fallback-font` 与 `artcnn-r8f64` 以控制包体积）；
- **关键版本对齐**：`erika` 绑定 `wgpu = "=29.0.3"`，因此 `saki_renderer` 直接从旧 `native_wgpu`（`wgpu 0.20`）一步升级对齐到 **`wgpu 29.0.3`**，共享同一个 `wgpu::Device` / `wgpu::Queue`；
- 直接复用 `liberika` 的三平台硬件解码 + 软解回退（macOS VideoToolbox、Windows D3D11VA、Linux NVDEC/VA-API + glibc 2.35 基线）、音频主时钟同步与 `erika::renderer::wgpu`（`VideoRenderPipeline`）YCbCr→RGB 渲染路径，将视频帧零拷贝合入 Pass 1 场景纹理层；
- 同时覆盖 **OP/ED 全屏影片** 与 **剧情过场叠层视频**（支持透明度、淡入淡出与混合模式），不再受限于 CEF 的 VP9 WebM，常规 MP4/MKV/WebM 均原生支持。

### 6.3 启动器（`bins/saki_launcher` — 引擎自举 Release 应用）
- **不再维护 Ren'Py + React 启动器，也不额外引入 GPUI 等第二套 UI 栈**；
- 启动器本身直接基于 `SakiEngine2`（`saki_ui_native` + `LauncherHooks`）编译成独立 Release 可执行文件：
  - 界面遵循同一套 `UI_AUTHORING_SPEC` 用 HTML+CSS 规范设计 → `saki_ui_compiler` 校验烘焙 → `saki_ui_native` 在 `wgpu` 上自绘（自带流畅动效与毛玻璃，零 CEF 巨包，体量轻、冷启动快）；
  - 项目列表、配置编辑器（`saki.config.json` 音乐/CG 改名与开关）、Steam 成就读取/精准清除、图标生成、开发启动与三平台发行打包全部通过第 9.6 节的强类型扩展机制（`LauncherHooks` Trait）挂载进 Rust 业务逻辑；
  - 启动器天然充当 `saki_ui_compiler` + `saki_ui_native` 的**首个真实自举验收工程（Dogfooding）**，在下一款游戏立项前就把全套原生 UI 控件（滚动列表、搜索输入框 IME、网格、复选框、毛玻璃）与编译门禁在三平台踩实。

---

## 7. 存档、回滚与旧 Ren'Py 存档兼容

### 7.1 回滚与新存档格式

- **回滚**：每条交互检查点将 `VmSnapshot`（节点内容 ID、调用栈、变量表、场景树纯数据描述、音乐状态、NVL 行、自定义 UI 效果状态）压入回滚栈，零对象引用污染。
- **新存档格式**：仍沿用 `.save` ZIP 容器（含 `json` 元信息、`screenshot.png` 与新的 `state.json`/`state.cbor` + `format_version: 2`），槽位锁定与重命名兼容现有 `web_overlay_save_meta.json`。
- **内容寻址节点 ID**：继承 `save_diagnostics` 思路，所有语句按内容与局部上下文生成稳定语义指纹，改剧本不炸档。

### 7.2 兼容既有 Ren'Py 老存档（`saki_legacy_save`）

无需嵌入 Python，在读档时自动检测 ZIP 内是否存在 `state.json`（新格式）或 `log`（旧 Ren'Py Pickle）：

1. **只读 Pickle 解析器（Protocol 2~5）**：纯数据栈机，遇到 `GLOBAL`/`STACK_GLOBAL`（如 `renpy.execution.Context`、`SceneListEntry`、`Transform` 等约 21 个类）不执行任何代码，只构建通用 AST 数据对象。
2. **`persistent` 迁移**：解压 `zlib` + 解析 Pickle，提取结局进度（如 `end1_seen` 等持久标记）、主题、偏好设置与 `_seen_ever` 导入 `persistent.json`。
3. **`.save` 恢复管线**：
   - 节点定位：优先读取 snapshot v2 语义锚点；无 snapshot 时结合 `context.current` 文件名与 `_history_list` 末尾对白轨迹反查精确定位。
   - 场景恢复：从 `scene_lists.layers` 提取 `tag`、属性名元组、`zorder`、`scene_image`、`at_list`，**内置旧版 CG 缩放与 `scene` 语义兼容迁移规则**。
   - 同步恢复 `save_name`、音乐、NVL 累积行、历史记录与自定义 Web 效果状态。

---

## 8. 引擎工作量与里程碑预估

### 8.1 代码量估算

- **复用参考已有 Rust**（借鉴 `native_wgpu` 纯渲染核心 ~2,000 行，彻底去除 CEF 共享纹理与 C FFI + 直接复用 `native_steam` ~271 行）：约 **2,300 行**
- **净新增核心引擎（不含 UI）**（`saki_script` 3.9–5.5k + `saki_scene` 3.4–4.9k + `saki_vm` 2.7–3.9k + `saki_legacy_save` 1.3–1.8k + `saki_renderer` 扩展 1.9–2.8k + `saki_audio` 1.0–1.6k + `saki_assets/app` 1.5–2.3k）：约 **1.6 万 – 2.3 万行**
- **原生 UI 运行时（`saki_ui_native`）**：约 **2,500 – 4,500 行**（离线烘焙方案，零第三方 GUI 框架）
- **开发期 UI 编译器与烘焙工具（`saki_ui_compiler`：`ui-check` / `ui-dev` / `bake-ui` / `.rs` 代码生成）**：约 **1,500 – 2,500 行**（仅开发/构建期运行，绝不进入游戏发行包）
- **配套单元测试与回归测试**：约 **5,000 – 8,000 行**
- **具体单个游戏项目本身需手写的 `.rs`**：标准功能约 **0 行**（剧情写 `.rpy`、UI 皮肤写规范 HTML+CSS 由编译器自动生成绑定 `.rs` 与烘焙资源；仅复杂专属交互需实现编译器自动生成的 Hook Trait）

### 8.2 分阶段里程碑

- **M1（纯 Rust 最小闭环跑通 `WebViewDemo` 核心演出）**：Workspace 建架 + 窗口/输入 + 纯安全 `saki_renderer` (`wgpu 29.0.3`) + 基础 `.rpy` 解析执行 + `saki_audio` + 最小原生对白 UI 骨架（~5k–6.5k 净新增，零 CEF）。
- **M2（演出核心完备 + 媒体闭环）**：`layeredimage`、ATL 含内联块、自动局部溶解、`nvl`~`nvl6`、视差出血与隐藏 UI 相机、`<from pos>` 切轨、自动光照、`saki_video` 集成 `liberika`、游戏内多后端防变砖切换。
- **M3（完整剧本运行时 + 老存档验收）**：`menu`/回滚/历史跳转、新结构化存档、`saki_legacy_save` 真实老档（`.save` + `persistent`）导入验收、鉴赏/Steam 成就、送审标记。
- **M4（UI 编译器生态与启动器自举落地）**：完成 `UI_AUTHORING_SPEC` + `saki_ui_compiler`（`ui-check` / `ui-dev` / `bake-ui` / `.rs` 代码生成）+ 完整 `saki_ui_native`（九宫格/Kawase 毛玻璃/GPU 粒子/8 类控件）+ 编译 Release 版 `saki_launcher` 自举验收 + 打包 CLI。

---

## 9. UI 架构：AI 协作规范设计 → 离线烘焙 → 自绘 `wgpu` 后端

### 9.1 核心思想：静态颜值靠 HTML+CSS 烘焙，动态表现靠引擎运行时

- **设计 & 预览期（AI 友好，浏览器所见即所得）**：开发者与 AI 按统一的 `data-saki-*` 规范编写标准 HTML + CSS 皮肤（充分发挥 AI 在现代 CSS 渐变、阴影、花边、SVG、配色与构图上的绝对优势），直接在浏览器里预览截图迭代到定稿。
- **构建期离线烘焙（`saki bake-ui`）**：仅在开发/构建阶段调用无头浏览器按 2x/3x DPR 离线烘焙，产出高清图集（`ui_atlas_2x.webp/.png`）、九宫格切片、异形毛玻璃遮罩（`mask.png`）与精确几何/样式清单（`ui_manifest.json`）。**发行包完全不携带浏览器、HTML 或 JS。**
- **运行期统一渲染（零第三方 GUI 框架）**：不引入 `Vello`、`Iced`、`Slint`、`GPUI`、`egui`、`Skia` 等第三方渲染框架；**UI 绘制后端直接使用引擎自己的 `saki_renderer`（`wgpu`）**，仅配合两个零渲染绑定的纯算法 Rust 库：
  - **`taffy`**：负责动态列表/网格/窗口自适应布局；
  - **`parley` + `swash` + `fontique`**：负责中文断行、字距、多字体回退与字形图集光栅化。

> 附注：**启动器（`saki_launcher`）也直接使用本套 `saki_ui_native` 引擎架构编译为 Release 应用**（不另起第二套 UI 框架），既彻底统一技术栈，又提前为下一款游戏完成原生 UI 控件、编译门禁与热重载链路的自举验证。

### 9.2 离线烘焙规范（`data-saki-*` 契约要点）

| 规范标注 | 烘焙期行为（`bake-ui`） | 运行期行为（`saki_ui_native`） |
|---|---|---|
| `data-saki-bake="bitmap"` | 按 2x/3x DPR 导出固定尺寸位图进图集（适合主菜单装饰、标题 Logo、固定按钮） | `DrawQuad` 直接绘制，高分屏清晰 |
| `data-saki-bake="slice9"` + `data-saki-slice="t r b l"` | 自动切出九宫格（或三段拉伸）图集区域 | `DrawSlice9` 随内容动态伸缩，圆角花纹零变形 |
| `data-saki-slot="dialogue\|speaker\|..."` | 烘焙底板时隐藏占位文字，调用 `getBoundingClientRect()` / `getComputedStyle()` 导出精确槽位框与字体样式 | `Parley` 实时矢量排版渲染，支持多语言、任意分辨率清晰、逐字打字机与逐字模糊（`char-blur`） |
| `data-saki-backdrop="blur(R) ..."` | **双层导出**：背景透明只烘表面渐变/描边为 `fg.png`；元素纯白填充导出精确异形形状为 `mask.png` | `wgpu` 用 `mask.png` 裁切实时模糊的游戏底图 `blur_rt`，再叠加 `fg.png`，实现真·穿透场景毛玻璃 |
| `data-saki-states="idle,hover,active,selected,disabled"` | 自动切换对应状态 class 烘出多态纹理 | 运行时在状态纹理间做 120ms 交叉淡入淡出（复用 `dissolve` 管线）+ 微缩放/位移反馈 |
| `data-saki-enter` / `leave` / `stagger` / `loop` | 不烘动画帧，只将动画类型、时长、缓动、错峰间隔写入 `ui_manifest.json` | 引擎内置动画状态机驱动（淡入/滑入/缩放/裁剪展开/错峰入场/呼吸/扫光 Shader） |
| `data-saki-particles="preset"` | 记录所在 Z 层级、区域框与发射参数，不烘死图 | 由 `wgpu` Instanced GPU 粒子管线插在任意场景/UI 层级间实时渲染（零 CPU 负担） |

### 9.3 `saki_ui_native` 四层结构与 6 条统一绘制原语

```text
saki_ui_native (~2,500–4,500 行纯 Rust，零第三方 GUI 框架)
├── 1. Skin Loader        加载 ui_manifest.json + 2x 图集 + 九宫格 + mask.png（支持开发期热重载）
├── 2. Layout & Text      taffy（弹性容器/网格）+ parley/swash（中文排版、字形图集、逐字打字机进度）
├── 3. Widget & Anim      命中测试、8 类基础控件交互（按钮/滑块/开关/滚动/网格/输入框 IME/手柄焦点）+ 动效状态机
└── 4. DrawList Emitter   生成 6 条绘制原语，直接交由 saki_renderer 在同一 CommandEncoder 内提交 GPU
```

`saki_renderer` 只需支撑 **6 条极简 UI 绘制原语**（全为标准 Vertex + Fragment Shader，不强制 Compute，三平台及 Steam Deck 兼容性极高）：

1. **`DrawQuad` / `DrawSlice9`**：烘焙图集、九宫格、存档缩略图、直嵌游戏立绘/CG/视频纹理（直接复用场景纹理管线）；
2. **`DrawStateBlend`**：控件 `idle` ↔ `hover` ↔ `active` 两态纹理交叉淡入淡出（直接复用 `dissolve` 管线）；
3. **`DrawMaskedBackdrop`**：采样 Pass 2 的 `blur_rt` + `mask.png` 裁切 + tint 叠色，实现任意形状实时毛玻璃；
4. **`DrawGlyphRun`**：`Parley`/`Swash` 字形图集绘制 + `text-shadow` + 顶点级逐字淡入/位移/模糊（`typewriter_blur`）；
5. **`DrawParticles`**：Instanced Quad GPU 粒子批次（萤火虫、浮尘、雨雪、星尘等），支持穿插在背景、立绘与 UI 任意层间；
6. **`PushClip` / `PopClip`**：`wgpu` 原生 `set_scissor_rect`（用于滚动列表与文本区域裁剪）。

### 9.4 交互控件分工与换皮工作流

- **视觉件与交互解耦**：滑块（轨道/手柄）、开关、滚动条、输入框底板等强交互控件的**视觉外观**仍由 HTML+CSS 规范烘焙提供；**拖拽、惯性滚动、文本光标、中文 IME 组合输入与手柄/键盘焦点导航**由 `saki_ui_native` 统一接管。
- **零重编换皮**：纯外观调整（CSS 配色、圆角、阴影、毛玻璃半径、动效时长、粒子参数）只更新 `ui_baked/`，不改变生成的 `.rs` 逻辑代码，支持开发期直接热重载。

### 9.5 严格编译门禁与受控端口预览（防“预览撒谎”）

为防止人工或 AI 写出无法翻译/无法烘焙的 HTML、CSS 或 JS，UI 源码（如 `ui_src/*.saki.html` + `*.css`）**禁止裸开预览**，必须全部经过 `saki_ui_compiler` 唯一门禁：

```text
ui_src/（无手写 <script>，无裸网页入口）
   │
   ▼  ① saki ui-check（纯 Rust：HTML 解析 + lightningcss，~20ms）
      ├─ 存在不可翻译写法 / 类型错误 → 阻断预览与烘焙，终端+浏览器红屏精确报「文件:行:列 + 原因 + 允许值」
      └─ 校验通过 ──▶
           ├─ ② saki ui-dev --port 4173（受控预览服务）
           │    注入模拟场景背景 + Mock UiState（对白/NVL1~6/选项/存档/悬停/按下）+ 可点击交互与内置入场动效预览
           │    支持将烘焙产物同步热加载到原生 wgpu 预览小窗做像素复核
           └─ ③ saki bake-ui / saki dev（离线烘焙 + 强类型 .rs 代码生成）
```

按节点角色实施**分层白名单静态检查**：

| 节点角色 | 允许范围 | 编译直接报错拦截 |
|---|---|---|
| **全局硬约束** | 项目内相对路径资源、合法 `data-saki-*` 契约 | 任何 `<script>`、内联 `on*` 事件、`javascript:`、外部 `http(s)://` 字体或图片、未登记的动画名/粒子预设名/字段路径 |
| **静态烘焙件**（`bitmap` / `slice9`） | 几乎全部静态视觉 CSS（渐变、多层 `box-shadow`、`clip-path`、`::before`/`::after`、SVG 装饰、滤镜） | 裸写 `@keyframes`/`animation`、未声明进 `data-saki-states` 的 `:hover`/`:active`、未标 `data-saki-backdrop` 却裸写 `backdrop-filter`、`slice9` 缺失合法四边距 |
| **动态文本槽**（`data-saki-slot`） | 仅允许 `Parley` 运行时 100% 可还原的排版白名单（`font-*`/`color`/`letter-spacing`/`line-height`/`text-align`/`text-shadow`/`padding`/`opacity`） | `background-clip: text`、`-webkit-text-stroke`、竖排 `writing-mode`、`filter: drop-shadow`、未声明嵌套子树 |
| **动态布局与强交互控件** | `taffy` 完整支持的属性（`flex`/`grid`/`gap`/`padding`/`margin`/尺寸约束）及规范子部件（如 `slider` 必含 `track`/`fill`/`thumb`） | `float`、`display: table`、`position: sticky`、`column-count`、缺少必需子部件的强交互控件 |

### 9.6 功能自动挂载契约与开发启动编译流水线

引擎预先公开固定的强类型能力表（`UiState` 状态、`UiCommand` 动作、`UiModel` 双向绑定设置）。HTML 通过 **5 种声明式挂载属性**把外观节点与引擎功能焊死，并在编译期完成全量类型检查：

1. **数据与显隐挂载**：`data-saki-bind="dialogue.who"`、`data-saki-visible="dialogue.has_speaker"`、`data-saki-selected="playback.auto"` → 编译生成强类型字段读取；字段拼错编译期直接报错。
2. **动作挂载**：`data-saki-action="StartGame"` / `"ToggleAuto"` → 点击命中时自动向 `saki_vm` 派发对应 `UiCommand` 枚举；预览沙箱同步模拟页面跳转与状态切换。
3. **双向强交互控件挂载**：`data-saki-widget="slider|toggle|input|scroll"` + `data-saki-model="settings.music_volume"` → 视觉部件由 CSS 烘焙，拖拽/滚动/光标/中文 IME 与设置双向同步由编译器自动接线。
4. **动态列表/网格模板挂载**：`data-saki-for="slot in saves.slots"`（选项、存档 6 格、历史、鉴赏）→ HTML 仅写 1 个样例项，预览期填 Mock 数据排版、烘焙期只烘 1 份模板切片、编译后生成 `for` 循环绑定每个 `slot.index` 动作与 GPU 缩略图纹理。
5. **游戏专属扩展挂载**：
   - 轻量自定义状态与事件（零手写 Rust）：`data-saki-visible="vars.radio_open"`、`data-saki-action="SetPersistent('theme', 'light')"`、`data-saki-action="EmitEvent('tune_up')"`；
   - 复杂专属交互（强类型 Trait）：`data-saki-action="Custom('on_knob_drag')"` → 编译器自动生成对应 Rust Hook Trait，游戏侧实现后即自动接通，漏实现直接过不了 `cargo build`。

**开发启动双产物流水线（兼顾强类型安全与改样式热重载）**：

```text
saki dev Games/<Project>
  ├─ 1. 计算 ui_src/ 内容哈希（未改动 0ms 跳过）
  ├─ 2. 执行 ui-check（HTML 结构 + CSS 分层白名单 + bind/action 强类型校验）
  ├─ 3. 双产物输出（逻辑与外观解耦）：
  │      ├─ 结构与功能挂载 ──▶ 生成强类型 Rust 代码 (target/generated_ui/screens.rs)
  │      └─ 纯外观与视觉参数 ──▶ 烘焙资源 (ui_baked/atlas_2x + mask + ui_manifest.json)
  └─ 4. 启动游戏：仅改 CSS/配色/阴影/毛玻璃/动画参数时 screens.rs 字节不变，免重编 Rust 直接热重载；
                  修改功能绑定结构时仅增量重编薄层 screens.rs（1~2 秒）即带着全部功能启动。
```

---

## 10. 窗口、输入与跨平台移植底座（纯 Rust，面向桌面 / WASM / 主机）

为了最大化支持 **Web（WASM）与主机移植**，窗口与系统边界彻底放弃 `SDL2/SDL3` 等 C 依赖，全面采用纯 Rust 底座 + 平台 Trait 隔离：

### 10.1 窗口与输入选型：`winit`（纯 Rust）
- **桌面（Windows / macOS / Linux / Steam Deck）与 Web（WASM）**：统一使用纯 Rust **`winit`**（原生支持桌面、`wasm32` Canvas、Android、iOS，且为 `wgpu 29` 第一梯队搭档）。
  - 桌面手柄：纯 Rust `gilrs`（配 Steam Input）；
  - 桌面文件弹窗 / macOS 原生菜单（供启动器与日志导出）：纯 Rust `rfd` / `muda`（仅 `#[cfg(not(target_arch = "wasm32"))]` 启用）。
- **主循环设计（WASM 强制要求）**：彻底杜绝阻塞式 `std::thread::sleep` 或主线程死等异步，统一采用事件驱动非阻塞帧回调（`on_event` + `tick(dt)` + `render()`），桌面由 `winit` 事件循环驱动、WASM 由 `requestAnimationFrame` 驱动。
- **M1 前置实测项**：搭建空窗原型时，优先在 Steam Deck（XWayland / Game Mode）与 Windows 上实测 `winit` + `wgpu 29` 的 Steam Overlay 注入与中文 IME 候选框位置。

### 10.2 六大跨平台边界抽象（桌面 / WASM / 主机共享 95%+ 核心代码）

所有核心 crate（`saki_script`、`saki_scene`、`saki_vm`、`saki_legacy_save`、`saki_ui_native`）只依赖以下 6 个薄 Trait，不直接调用操作系统 API：

| 平台边界 Trait | 桌面（Win/macOS/Linux） | Web（WASM） | 未来主机（Switch / PS / Xbox） |
|---|---|---|---|
| **`PlatformHost`**（窗口/输入/时钟） | `winit` + `gilrs` | `winit` (`wasm32` Canvas + Web Gamepad) | 仅替换几百行主机 SDK 窗口/手柄壳 |
| **`wgpu` 图形后端** | DX12 / Vulkan / Metal / OpenGL | WebGPU / WebGL2（天然复用 OpenGL 兼容子集 WGSL） | 对应主机图形后端（Vulkan/DX12/适配层） |
| **`AssetStore`**（资源加载） | 本地目录 / `.rpa` 归档 | 打包资产 / 异步 `fetch` 预加载 | 主机 VFS / ROMFS |
| **`SaveStorage`**（存档与设置） | 本地用户存档目录 | IndexedDB / OPFS | 主机平台存档槽 / 云存档 API |
| **`AudioSink`**（音频输出） | 纯 Rust `symphonia` 解码 + `cpal` | 纯 Rust `symphonia` 解码 + Web Audio (`cpal`) | 纯 Rust `symphonia` 混音输出 PCM 接主机音频 API |
| **`VideoPlayer` / `PlatformServices`** | `liberika`（硬解/FFmpeg）+ `saki_steam`（可选 feature） | `liberika` WASM WebCodecs 后端（零 FFmpeg）+ 本地成就 | 对接主机原生硬件视频解码 + 主机奖杯/成就 API |

> 字体与图片解码硬约束：全部字体随资源打包并用纯 Rust `parley` + `swash` + `fontique` 光栅化（零 FreeType/HarfBuzz、不依赖系统字体）；图片解码使用纯 Rust `image`（含纯 Rust `image-webp`，零 `libwebp` C 依赖）。

> **至此架构设计全部闭环**，下一步可直接启动 M1：搭建 `SakiEngine2` Cargo Workspace 骨架并验证纯 Rust `winit` + `wgpu 29.0.3` 最小演出闭环。
