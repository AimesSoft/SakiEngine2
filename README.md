<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-mark-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/images/logo-mark-light.svg">
  <img src="docs/images/logo-mark-light.svg" width="112" alt="SakiEngine2 Logo">
</picture>

<h1>SakiEngine2</h1>

<p><b>以纯 Rust 与 <code>wgpu</code> 打造的新一代跨平台视觉小说引擎。</b></p>

<p>
  零 Python、零 CEF、零 Flutter —— 将统一 GPU 帧图渲染、<code>.sks</code> / <code>.rpy</code> 双剧本前端、<br>
  离线编译原生 UI、自研硬件视频解码与 Studio 创作工作台收敛进单个原生二进制。
</p>

<p>
  <img alt="Rust 1.92+" src="https://img.shields.io/badge/Rust-1.92%2B-B86B4B?style=flat-square&logo=rust&logoColor=white">
  <img alt="wgpu 29" src="https://img.shields.io/badge/Renderer-wgpu%2029-3B7A8C?style=flat-square">
  <img alt="SKS + Ren'Py" src="https://img.shields.io/badge/Scripts-SKS%20%2B%20Ren'Py-6D6087?style=flat-square">
  <img alt="Desktop & Web" src="https://img.shields.io/badge/Targets-macOS%20%C2%B7%20Win%20%C2%B7%20Linux%20%C2%B7%20Web-528372?style=flat-square">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/License-MIT-5A6B78?style=flat-square"></a>
</p>

<p>
  <b>简体中文</b> · <a href="README.en.md">English</a>
</p>

<p>
  <a href="https://sakiengine.aimes-soft.com/">官方网站</a> ·
  <a href="#功能特性">功能特性</a> ·
  <a href="#界面预览">界面预览</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#双格式剧本">双格式剧本</a> ·
  <a href="#白标构建与跨平台发布">白标构建</a> ·
  <a href="#架构概览">架构概览</a> ·
  <a href="#与-sakiengine-一代的关系">SakiEngine 一代</a>
</p>

</div>

---

## 界面预览

> 以下全部界面均由 SakiEngine2 内置的 `saki_ui_native` + `wgpu` 渲染管线在原生 GPU 上直接离屏渲染生成（无浏览器内核）。

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/images/hub-projects.png" alt="Hub 项目中心"><br>
      <sub><b>Hub 项目中心</b> · 统一管理 <code>.sks</code> 与 <code>.rpy</code> 双格式工程</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/images/studio-workbench.png" alt="Studio 创作工作台"><br>
      <sub><b>Studio 创作工作台</b> · 脚本树 + 实时舞台预览 + 舞台调试器 + 代码编辑器</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <img src="docs/images/studio-localization.png" alt="多语言翻译工作台"><br>
      <sub><b>多语言翻译工作台</b> · 行内多语种实时同步编辑与定位跳转</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/images/build-publish.png" alt="跨平台构建与发布页"><br>
      <sub><b>跨平台构建与发布</b> · macOS / Windows / Linux / Web WASM 四端一键导出</sub>
    </td>
  </tr>
</table>

---

## 功能特性

相比传统脚本解释器或内嵌浏览器架构，以及基于 Flutter 的一代引擎，SakiEngine2 完成了底层架构的代际跃迁：

- **纯 Rust 零重型运行时**：彻底移除 Python、CEF / WebView、Flutter 与 SDL2 依赖，桌面运行时与启动器均编译为轻量原生二进制，冷启动与内存占用显著降低。
- **统一 `wgpu` 帧图渲染**：场景层、立绘离屏合成、视频纹理、Kawase 毛玻璃、GPU 粒子与全部 UI 共享同一个 `wgpu::Device` 零拷贝渲染，原生支持 Metal / DX12 / Vulkan / OpenGL 与浏览器端 WebGPU / WebGL2。
- **原生双剧本前端（`.sks` + `.rpy`）**：同时原生解析与执行 SakiEngine `.sks` 剧本与 Ren'Py `.rpy` 演出子集（含分层立绘、ATL 变换、转场、NVL、回滚与热重载），并内置 `.sks` ⇄ `.rpy` 双向转换与静态检查工具。
- **HTML/CSS 离线编译为纯 Rust 原生 UI**：开发者使用熟悉的 HTML/CSS 与声明式 `data-saki-*` 绑定编写游戏界面；构建期经 `saki_ui_compiler` 静态门禁检查并离线烘焙，运行期由 `saki_ui_native`（基于 `taffy` + `parley` + `swash`）直接输出 `wgpu` 实例化 DrawList，彻底告别内嵌浏览器。
- **自研 `liberika` 硬件视频解码**：集成 [AimesSoft/liberika](https://github.com/AimesSoft/liberika) 播放内核，支持 OP/ED 与过场叠层视频直出 GPU 纹理；Web 导出自动装配 `liberika` WASM 浏览器视频运行时。
- **纯 Rust 老存档无损迁移**：内置只读 Pickle（Protocol 2–5）解析器与二进制迁移器，无需安装 Python 即可直接导入 Ren'Py `.save` / `persistent` 以及 SakiEngine 一代 `.sakisav` / `.sakidata` / `.sakiread` 玩家存档。
- **一体化 Studio 创作工作台**：启动器本身基于本引擎原生 UI 自举构建，内置 60fps 实时舞台预览、立绘/背景/CG/转场调试器、语法高亮剧本编辑器、行内多语言翻译工作台、美术素材库与毫秒级文件监听热重载。
- **四端一键导出与 `.sakipak` 封包**：支持导出 macOS arm64、Windows x64、Linux x64 与 Web（WASM）发行包，可选 `.sakipak` 单文件封包或散文件目录，Web 端支持流式加载与 Cache API 缓存。
- **编译期白标定制 & 可选 Steamworks 集成**：通过环境变量或打包脚本参数即可替换应用名称、Studio 名称、Bundle ID、图标与关于信息；可选动态加载 [`native_steam`](native_steam/README.md) 桥接库实现 Steam 成就、Overlay、Steam Deck 检测与 Timeline 状态同步。

---

## 双格式剧本

SakiEngine2 同时将 `.sks` 与 `.rpy` 编译到同一套字节码与虚拟机（`saki_vm`），你可以按团队习惯自由选择，或随时使用 `saki_cli convert` 互转。

### `.sks` 格式（原生行内多语言）

```text
// GameScript/labels/prologue.sks
label prologue
scene rooftop_dusk with diss

"/zhs 放学后的微风，总比钟声更早带来黄昏的气息。/ /en The after-school breeze brings dusk before the bell fades./ /jp 放課後の風は、チャイムより早く夕暮れを運んでくる。/"

haruka "/zhs 你看西边的云层，最后一缕橘光正退回山脊后。/ /en Look west—the last amber light is fading behind the hills./ /jp 西の雲を見て、最後の琥珀色が山の向こうへ沈んでいくよ。/"

menu
"/zhs 留在天台等待第一颗星/ /en Wait for the first star on the roof/ /jp 屋上で一番星を待つ/" route_rooftop
"/zhs 前往旧天文台校准星图/ /en Calibrate charts at the observatory/ /jp 旧天文台で星図を合わせる/" route_observatory
endmenu
```

### `.rpy` 格式（Ren'Py 演出子集）

```renpy
# game/codes/script.rpy
define aoi = Character("苍", color="#8be9fd")
image bg rainy_street = "images/bg/rainy_street_night.png"

label start:
    scene bg rainy_street with dissolve
    "午夜零点，骤雨初歇。霓虹灯在积水的路面上拉出长长的倒影。"
    aoi "欢迎收听 FM 88.4《雨后电台》，今晚陪伴你的是值班主播苍。"

    menu:
        "先放一首轻柔的钢琴曲暖场":
            jump warm_piano
        "立刻念出今晚的第一封来信":
            jump read_letter
```

---

## 快速开始

### 环境要求

- **Rust**：`1.92+`（Edition 2024）
- **图形接口**：支持 Metal（macOS）、DX12 / Vulkan（Windows）、Vulkan / OpenGL（Linux）或 WebGPU / WebGL2（Web）

### 方式一：完整视频解码构建（默认启用 `liberika` / FFmpeg 8）

桌面端默认启用 `crates/saki_video` 的 `video-liberika` 特性以提供硬件视频解码能力：

- **Linux（自动使用系统 FFmpeg 8）**：安装 FFmpeg 8 开发库（`libav*-dev`、`libsw*-dev`）与 `pkg-config` 后可直接编译：

```bash
cargo build --release -p saki_launcher -p saki_runtime -p saki_cli
```

- **macOS / Windows（使用静态预编译 FFmpeg 8 + zlib + dav1d）**：通过 [AimesSoft/liberika](https://github.com/AimesSoft/liberika) 的 `cargo run -p xtask -- deps build --profile lgpl`（或本仓库交叉依赖脚本 `scripts/build_windows_deps.sh` / `scripts/build_linux_deps.sh`）准备好预编译目录，设置环境变量后构建：

```bash
export ERIKA_FFMPEG_DIR="/path/to/dist/ffmpeg"
export ERIKA_ZLIB_DIR="/path/to/dist/zlib"
export ERIKA_DAV1D_DIR="/path/to/dist/dav1d"

cargo build --release -p saki_launcher -p saki_runtime -p saki_cli
```

运行启动器与创作工作台：

```bash
./target/release/saki_launcher
```

### 方式二：无 FFmpeg 快速构建（Web WASM 或关闭视频特性）

- **Web WASM 运行时（仅需 Rust，开箱即编，无需 FFmpeg）**：

```bash
rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown -p saki_web_runtime
```

- **桌面端快速免 FFmpeg 编译**：如果暂不需要原生视频解码，可将 `crates/saki_video/Cargo.toml` 中的 `default = ["video-liberika"]` 改为 `default = []`，随后直接运行：

```bash
cargo build --release -p saki_launcher -p saki_runtime -p saki_cli
```

（若只需验证 `saki_video` 无视频后端分支，也可直接运行 `cargo check -p saki_video --no-default-features`。）

### 常用 `saki_cli` 命令

```bash
# 静态检查工程内的 .sks / .rpy 剧本
saki_cli lint <project_dir> [--only rpy|sks]

# .sks 与 .rpy 工程双向转换（支持 --dry-run 预览）
saki_cli convert <input_file_or_dir> --to sks|rpy [--out <path>] [--lang all|zhs] [--dry-run]

# 静态检查 HTML/CSS 原生 UI 源码（拦截不支持的脚本/规则）
saki_cli ui-check <project_or_ui_src>

# 启动本地实时 UI 热更新预览服务器
saki_cli ui-dev <project_dir> [--port 4318]

# 离线烘焙 UI 清单与皮肤资源（无 Chrome 时自动降级或使用 --no-chrome）
saki_cli bake-ui <project_dir> [--out <dir>] [--out-rs <file>] [--no-chrome]

# 校验老存档或从 SakiEngine 一代无损迁移存档
saki_cli inspect-save <file.save|.sakisav|.sakidata|.sakiread>
saki_cli migrate-saki1 <project_dir> [--saves-dir <dir>] [--from-dir <dir>] [--dry-run]

# 导出单平台发行包（支持 .sakipak 封包或散文件）
saki_cli export <project_dir> --target macos-arm64|windows-x64|linux-x64|web [--out <dir>] [--pack|--loose]
```

---

## 白标构建与跨平台发布

### 1. 跨平台交叉编译引擎模板

仓库内置统一交叉编译脚本，可在 macOS / Linux 上构建各平台运行时并同步到 `runtime_templates/`：

```bash
./scripts/cross_build.sh macos-arm64
./scripts/cross_build.sh windows-x64
./scripts/cross_build.sh linux-x64
./scripts/cross_build.sh web
# 或一次性构建全四平台
./scripts/cross_build.sh all
```

### 2. 白标打包（macOS `.app` 与 Windows 便携版 `.zip`）

支持在编译与打包期替换品牌名称、Studio 标题、Bundle ID、版本号、图标与版权说明（命令行参数与 `SAKI_BRAND_*` 环境变量均可配置）：

```bash
# 打包白标 macOS .app（--build 自动携带品牌信息重新编译并烘焙启动器 UI）
./scripts/package_macos_app.sh --build \
  --name "MyNovelEngine" \
  --studio-name "MyNovel Studio" \
  --bundle-id "com.example.mynovel" \
  --version "1.0.0" \
  --icon path/to/brand-icon.png \
  --about "Copyright (c) 2026 Example Studio"

# 打包白标 Windows x64 便携 ZIP（自动静态链接 MinGW 运行时并注入 .exe 图标）
./scripts/package_windows_zip.sh \
  --name "MyNovelEngine" \
  --studio-name "MyNovel Studio" \
  --version "1.0.0" \
  --icon path/to/brand-icon.png \
  --about "Copyright (c) 2026 Example Studio"
```

### 3. 可选 Steamworks 集成

为遵守 Valve Steamworks SDK 分发协议，本开源仓库不包含 `libsteam_api.dylib` / `libsteam_api.so` / `steam_api64.dll` 等专有二进制。不放入时引擎照常构建运行；需要启用 Steam 成就、Overlay 与 Timeline 桥接时，请阅读 [`native_steam/README.md`](native_steam/README.md) 本地编译预编译库，或在打包/运行时传入 `--steam-dir` / `SAKI_STEAM_PREBUILT_DIR`。

---

## 架构概览

SakiEngine2 采用高内聚、平台无关的分层 Cargo Workspace 设计，桌面端与 Web 端共享 95% 以上核心代码：

### 可执行程序 (`bins/`)

| 包名 | 职责 |
|---|---|
| `bins/saki_launcher` | Hub 项目中心、Studio 创作工作台、多语言翻译器、美术素材库与多端发布界面（基于本引擎 `saki_ui_native` 自举构建） |
| `bins/saki_runtime` | 纯 Rust 独立游戏运行时主程序（用于玩家端发行包） |
| `bins/saki_cli` | 命令行工具集：`lint` / `convert` / `ui-check` / `ui-dev` / `bake-ui` / `gen-spec` / `inspect-save` / `migrate-saki1` / `export` / `embed-exe-icon` |

### 核心 Crates (`crates/`)

| Crate | 职责 |
|---|---|
| `saki_script` | `.sks` 与 `.rpy` 双格式解析器、AST、ATL、分层图像、行内多语言、安全表达式、字节码编译与双向转换 |
| `saki_scene` | 场景树、立绘增量属性合并、自动光照、分层图像离屏求值、ATL 动画状态机、转场、视差与镜头 |
| `saki_vm` | 剧本虚拟机、调用栈、分支选项、快进/自动/历史、回滚快照、新版存档与 `UiState` / `UiCommand` 强类型契约 |
| `saki_renderer` | 纯安全 `wgpu 29` 统一帧图渲染器：Scene / Blur / Video / Particle / UI Pass、离屏合成与多后端切换 |
| `saki_ui_compiler` | 开发与构建期 HTML/CSS 静态检查（`ui-check`）、本地热更新预览（`ui-dev`）、离线烘焙（`bake-ui`）与 Rust 绑定生成 |
| `saki_ui_native` | 纯 Rust 原生 UI 运行时：加载烘焙清单、经 `taffy` 排版与 `parley`/`swash` 文本塑形直接输出 `wgpu` DrawList |
| `saki_assets` | 项目元数据、散文件 / `.rpa` / `.sakipak` 资源抽象、存档存储接口与自动资源索引 |
| `saki_audio` | 纯 Rust 三轨音频混音（`symphonia` + `cpal`）：BGM / 音效 / 语音、淡入淡出、`<from pos>` 毫秒切轨与视频伴音混流 |
| `saki_video` | 视频播放抽象层与自研 [liberika](https://github.com/AimesSoft/liberika) 硬件视频解码适配（NV12 / RGBA8 纹理直出） |
| `saki_legacy_save` | 纯 Rust 只读 Pickle（v2–v5）解析器、Ren'Py 老存档导入与 SakiEngine 一代存档无损自动迁移 |
| `saki_devtools` | 文件监听热重载（`notify`）、舞台实时调试状态、变量检查与演出热注入 |
| `saki_code_editor` | 基于 `ropey` 的纯 Rust 内置剧本代码编辑器，支持语法高亮、行号、单语言/原文切换与双向行定位 |
| `saki_app` | 跨平台窗口与事件循环（`winit`）、DPI 与虚拟坐标映射、快捷键、菜单栏与白标品牌配置 |
| `saki_steam` | 运行时动态加载 `native_steam` 的纯 Rust Steamworks 桥接层（可选零强依赖） |
| `saki_web_packer` | Web 发行包构建器：资产分片打包、清单生成与 `liberika` Web 运行时装配 |
| `saki_web_runtime` | 编译至 `wasm32-unknown-unknown` 的浏览器端游戏运行时（WebGPU / WebGL2 + Web Audio Worklet） |

更多架构细节请参阅 [`DESIGN.md`](DESIGN.md)。

---

## 与 SakiEngine 一代的关系

SakiEngine2 是 [AimesSoft/SakiEngine](https://github.com/AimesSoft/SakiEngine)（Flutter 一代）的纯 Rust 次世代重构版本：

- **原生兼容 `.sks` 剧本体系**：完整延续 `GameScript/` + `Assets/` 工程结构、多层立绘差分、站位配置与 `/zhs .../ /en .../ /jp .../` 行内多语言写法。
- **一代存档无损自动迁移**：内置 `saki_legacy_save` 与 `saki_cli migrate-saki1`，自动发现并迁移一代玩家的手动档（`.sakisav`）、快存、流程图自动档、已读记录（`.sakiread`）、变量与设置（`.sakidata`），让老玩家无缝升级至纯 Rust 原生版本。

---

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。
