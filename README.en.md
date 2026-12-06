<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-mark-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/images/logo-mark-light.svg">
  <img src="docs/images/logo-mark-light.svg" width="112" alt="SakiEngine2 Logo">
</picture>

<h1>SakiEngine2</h1>

<p><b>A next-generation cross-platform visual novel engine built in pure Rust and <code>wgpu</code>.</b></p>

<p>
  Zero Python, zero CEF, zero Flutter — combining a unified GPU frame graph, dual <code>.sks</code> / <code>.rpy</code> script frontends,<br>
  ahead-of-time compiled native UI, hardware video decoding, and an integrated Studio workbench in a single native binary.
</p>

<p>
  <img alt="Rust 1.92+" src="https://img.shields.io/badge/Rust-1.92%2B-B86B4B?style=flat-square&logo=rust&logoColor=white">
  <img alt="wgpu 29" src="https://img.shields.io/badge/Renderer-wgpu%2029-3B7A8C?style=flat-square">
  <img alt="SKS + Ren'Py" src="https://img.shields.io/badge/Scripts-SKS%20%2B%20Ren'Py-6D6087?style=flat-square">
  <img alt="Desktop & Web" src="https://img.shields.io/badge/Targets-macOS%20%C2%B7%20Win%20%C2%B7%20Linux%20%C2%B7%20Web-528372?style=flat-square">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/License-MIT-5A6B78?style=flat-square"></a>
</p>

<p>
  <a href="README.md">简体中文</a> · <b>English</b>
</p>

<p>
  <a href="https://sakiengine.aimes-soft.com/">Website</a> ·
  <a href="#features">Features</a> ·
  <a href="#showcase">Showcase</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#dual-script-frontends">Dual Scripts</a> ·
  <a href="#white-label-builds--distribution">White-Label Builds</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#relationship-with-sakiengine-v1">SakiEngine v1</a>
</p>

</div>

---

## Showcase

> Every screenshot below is rendered directly offscreen on a native GPU by SakiEngine2's own `saki_ui_native` + `wgpu` pipeline — no embedded browser or WebView.

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/images/hub-projects.png" alt="Hub Project Center"><br>
      <sub><b>Project Hub</b> · Manage both <code>.sks</code> and <code>.rpy</code> projects in one place</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/images/studio-workbench.png" alt="Studio Workbench"><br>
      <sub><b>Studio Workbench</b> · Script tree, live stage viewport, stage inspector &amp; built-in code editor</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <img src="docs/images/studio-localization.png" alt="Localization Workbench"><br>
      <sub><b>Localization Workbench</b> · Side-by-side inline multilingual editing synced with the live stage</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/images/build-publish.png" alt="Cross-Platform Build & Publish"><br>
      <sub><b>Build &amp; Publish</b> · One-click export for macOS, Windows, Linux, and Web (WASM)</sub>
    </td>
  </tr>
</table>

---

## Features

SakiEngine2 represents a generational architectural leap over legacy scripting runtimes, embedded-browser overlays, and the first-generation Flutter engine:

- **Pure Rust, Zero Heavy Runtimes**: No Python interpreter, no CEF / WebView, no Flutter engine, and no SDL2 glue. Both the launcher and game runtime ship as compact native binaries with fast cold startup and low memory footprint.
- **Unified `wgpu` Frame Graph**: Scene layers, offscreen layered-character compositing, video textures, Kawase backdrop blur, GPU particles, and all UI share a single `wgpu::Device` with zero-copy composition across Metal, DX12, Vulkan, OpenGL, and browser WebGPU / WebGL2.
- **Native Dual Script Frontends (`.sks` + `.rpy`)**: Parses and executes both SakiEngine `.sks` scripts and the Ren'Py `.rpy` staging subset (layered images, ATL transforms, transitions, NVL, rollback, and live hot-reload), plus bidirectional `.sks` ⇄ `.rpy` conversion and static linting.
- **HTML/CSS Compiled AOT to Pure Rust Native UI**: Author game interfaces in standard HTML/CSS with declarative `data-saki-*` bindings. At build time, `saki_ui_compiler` validates and bakes the UI; at runtime, `saki_ui_native` (`taffy` + `parley` + `swash`) emits batched `wgpu` draw commands directly without any browser engine.
- **Hardware Video Decoding via `liberika`**: Powered by [AimesSoft/liberika](https://github.com/AimesSoft/liberika) for hardware-accelerated OP/ED and overlay cutscenes straight onto GPU textures, with automatic WASM video runtime bundling on Web exports.
- **Lossless Legacy Save Migration in Pure Rust**: Includes a pure Rust read-only Pickle (Protocol 2–5) parser and binary migrator to import Ren'Py `.save` / `persistent` files and SakiEngine v1 `.sakisav` / `.sakidata` / `.sakiread` saves without Python.
- **All-in-One Studio Workbench**: The launcher itself is bootstrapped on `saki_ui_native`, offering a 60fps embedded stage preview, character/background/CG/transition inspector, syntax-highlighted script editor, inline localization panel, asset browser, and millisecond file-watcher hot reload.
- **4-Target Export & `.sakipak` Packaging**: Build standalone releases for macOS arm64, Windows x64, Linux x64, and Web (WASM) as single-file `.sakipak` archives or loose directories, with Cache API asset caching on the Web.
- **Compile-Time White-Labeling & Optional Steamworks**: Customize app name, studio title, bundle ID, icon, and copyright notices at build/package time. Optional dynamic loading via [`native_steam`](native_steam/README.md) enables Steam achievements, Overlay, Steam Deck detection, and Timeline integration.

---

## Dual Script Frontends

Both `.sks` and `.rpy` compile down to the same bytecode representation and execute on `saki_vm`. Pick whichever syntax fits your team, or convert projects anytime with `saki_cli convert`.

### `.sks` Format (Native Inline Localization)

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

### `.rpy` Format (Ren'Py Staging Subset)

```renpy
# game/codes/script.rpy
define aoi = Character("Aoi", color="#8be9fd")
image bg rainy_street = "images/bg/rainy_street_night.png"

label start:
    scene bg rainy_street with dissolve
    "Midnight strikes as the downpour eases. Neon reflections stretch across the wet pavement."
    aoi "You're tuned in to FM 88.4 AfterRain Radio. I'm Aoi, keeping you company tonight."

    menu:
        "Start with a quiet piano track":
            jump warm_piano
        "Read tonight's first listener letter":
            jump read_letter
```

---

## Quick Start

### Prerequisites

- **Rust**: `1.92+` (Edition 2024)
- **Graphics API**: Metal (macOS), DX12 / Vulkan (Windows), Vulkan / OpenGL (Linux), or WebGPU / WebGL2 (Web)

### Option 1: Full Build with Hardware Video Decoding (`liberika` / FFmpeg 8)

Desktop builds enable the `video-liberika` feature in `crates/saki_video` by default:

- **Linux (System FFmpeg 8)**: Install FFmpeg 8 development packages (`libav*-dev`, `libsw*-dev`) and `pkg-config`, then build directly:

```bash
cargo build --release -p saki_launcher -p saki_runtime -p saki_cli
```

- **macOS / Windows (Bundled Static FFmpeg 8 + zlib + dav1d)**: Build the prebuilt native dependencies via [AimesSoft/liberika](https://github.com/AimesSoft/liberika) (`cargo run -p xtask -- deps build --profile lgpl`) or the bundled scripts (`scripts/build_windows_deps.sh` / `scripts/build_linux_deps.sh`), then export their paths:

```bash
export ERIKA_FFMPEG_DIR="/path/to/dist/ffmpeg"
export ERIKA_ZLIB_DIR="/path/to/dist/zlib"
export ERIKA_DAV1D_DIR="/path/to/dist/dav1d"

cargo build --release -p saki_launcher -p saki_runtime -p saki_cli
```

Launch the Hub and Studio workbench:

```bash
./target/release/saki_launcher
```

### Option 2: Fast Build Without FFmpeg (Web WASM or Video Disabled)

- **Web WASM Runtime (Pure Rust, zero FFmpeg dependencies)**:

```bash
rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown -p saki_web_runtime
```

- **Desktop Build Without FFmpeg**: If you want to compile and explore the desktop engine without setting up FFmpeg, change `default = ["video-liberika"]` to `default = []` in `crates/saki_video/Cargo.toml` and run:

```bash
cargo build --release -p saki_launcher -p saki_runtime -p saki_cli
```

(To verify the no-video stub layer in isolation, run `cargo check -p saki_video --no-default-features`.)

### Common `saki_cli` Commands

```bash
# Lint .sks / .rpy scripts in a project
saki_cli lint <project_dir> [--only rpy|sks]

# Convert between .sks and .rpy (supports --dry-run)
saki_cli convert <input_file_or_dir> --to sks|rpy [--out <path>] [--lang all|zhs] [--dry-run]

# Validate HTML/CSS native UI sources
saki_cli ui-check <project_or_ui_src>

# Start the live-reloading UI preview server
saki_cli ui-dev <project_dir> [--port 4318]

# Bake UI manifests and skins ahead of time
saki_cli bake-ui <project_dir> [--out <dir>] [--out-rs <file>] [--no-chrome]

# Inspect legacy saves or migrate SakiEngine v1 save data losslessly
saki_cli inspect-save <file.save|.sakisav|.sakidata|.sakiread>
saki_cli migrate-saki1 <project_dir> [--saves-dir <dir>] [--from-dir <dir>] [--dry-run]

# Export a standalone build for any target platform
saki_cli export <project_dir> --target macos-arm64|windows-x64|linux-x64|web [--out <dir>] [--pack|--loose]
```

---

## White-Label Builds & Distribution

### 1. Cross-Compiling Runtime Templates

Use the unified cross-compilation script to build runtime binaries and sync them into `runtime_templates/`:

```bash
./scripts/cross_build.sh macos-arm64
./scripts/cross_build.sh windows-x64
./scripts/cross_build.sh linux-x64
./scripts/cross_build.sh web
# Or build all four targets at once
./scripts/cross_build.sh all
```

### 2. White-Label Packaging (macOS `.app` & Windows Portable `.zip`)

Customize branding via CLI flags or `SAKI_BRAND_*` environment variables:

```bash
# Package a white-label macOS .app (--build compiles with branding and bakes launcher UI)
./scripts/package_macos_app.sh --build \
  --name "MyNovelEngine" \
  --studio-name "MyNovel Studio" \
  --bundle-id "com.example.mynovel" \
  --version "1.0.0" \
  --icon path/to/brand-icon.png \
  --about "Copyright (c) 2026 Example Studio"

# Package a white-label Windows x64 portable ZIP (static MinGW runtime + embedded .exe icon)
./scripts/package_windows_zip.sh \
  --name "MyNovelEngine" \
  --studio-name "MyNovel Studio" \
  --version "1.0.0" \
  --icon path/to/brand-icon.png \
  --about "Copyright (c) 2026 Example Studio"
```

### 3. Optional Steamworks Integration

To respect Valve's Steamworks SDK license, proprietary binaries (`libsteam_api.dylib`, `libsteam_api.so`, `steam_api64.dll`) are intentionally excluded from this repository. SakiEngine2 builds and runs cleanly without them. When Steam features are needed, follow [`native_steam/README.md`](native_steam/README.md) to build the native bridge locally and pass `--steam-dir` or `SAKI_STEAM_PREBUILT_DIR`.

---

## Architecture

SakiEngine2 is structured as a modular, platform-agnostic Cargo Workspace where desktop and Web builds share over 95% of the same pure Rust codebase.

### Binaries (`bins/`)

| Package | Responsibility |
|---|---|
| `bins/saki_launcher` | Project Hub, Studio workbench, localization editor, asset browser, and multi-platform publisher (bootstrapped on `saki_ui_native`) |
| `bins/saki_runtime` | Standalone pure Rust game runtime binary for end-user distributions |
| `bins/saki_cli` | CLI toolkit: `lint`, `convert`, `ui-check`, `ui-dev`, `bake-ui`, `gen-spec`, `inspect-save`, `migrate-saki1`, `export`, and `embed-exe-icon` |

### Core Crates (`crates/`)

| Crate | Responsibility |
|---|---|
| `saki_script` | `.sks` & `.rpy` parsers, AST, ATL, layered images, inline localization, safe expressions, bytecode compiler, and bidirectional converter |
| `saki_scene` | Scene graph, incremental character attributes, auto-lighting, offscreen layered-image evaluation, ATL state machine, transitions, parallax & camera |
| `saki_vm` | Script VM, call stack, choice menus, skip/auto/history, rollback snapshots, save system, and typed `UiState` / `UiCommand` contract |
| `saki_renderer` | Safe `wgpu 29` unified frame graph: Scene / Blur / Video / Particle / UI passes, offscreen compositing, and multi-backend selection |
| `saki_ui_compiler` | Build-time HTML/CSS validator (`ui-check`), live preview server (`ui-dev`), offline baker (`bake-ui`), and Rust binding codegen |
| `saki_ui_native` | Pure Rust native UI runtime loading baked manifests via `taffy` layout and `parley`/`swash` text shaping directly into `wgpu` draw lists |
| `saki_assets` | Project metadata, loose / `.rpa` / `.sakipak` virtual asset stores, save storage traits, and automatic resource indexing |
| `saki_audio` | Pure Rust 3-channel audio mixer (`symphonia` + `cpal`): music/sound/voice, fades, `<from pos>` seeking, and video audio mixing |
| `saki_video` | Platform video player trait and [liberika](https://github.com/AimesSoft/liberika) hardware decoding adapter (direct NV12 / RGBA8 frames) |
| `saki_legacy_save` | Pure Rust read-only Pickle (v2–v5) parser, Ren'Py save importer, and lossless SakiEngine v1 save migration |
| `saki_devtools` | File-watcher hot reload (`notify`), live stage inspector state, variable viewer, and live script injection |
| `saki_code_editor` | Pure Rust script editor built on `ropey` with syntax highlighting, single-language/raw view switching, and bidirectional line sync |
| `saki_app` | Cross-platform windowing & input (`winit`), DPI / virtual coordinate mapping, shortcuts, menu bar, and white-label brand config |
| `saki_steam` | Optional runtime-loaded Steamworks bridge wrapping `native_steam` with zero hard link-time dependency |
| `saki_web_packer` | Web distribution packer for chunked assets, manifests, and `liberika` Web video runtime assembly |
| `saki_web_runtime` | Browser runtime targeting `wasm32-unknown-unknown` (WebGPU / WebGL2 + Web Audio Worklet) |

See [`DESIGN.md`](DESIGN.md) for deeper technical architecture notes.

---

## Relationship with SakiEngine v1

SakiEngine2 is the pure Rust next-generation successor to [AimesSoft/SakiEngine](https://github.com/AimesSoft/SakiEngine) (originally built with Flutter):

- **Native `.sks` Compatibility**: Preserves the `GameScript/` + `Assets/` project layout, layered character expressions, pose configs, and `/zhs .../ /en .../ /jp .../` inline localization syntax.
- **Lossless Save Migration**: Built-in `saki_legacy_save` and `saki_cli migrate-saki1` automatically detect and migrate v1 manual saves (`.sakisav`), quicksaves, flowchart autosaves, read history (`.sakiread`), variables, and settings (`.sakidata`).

---

## License

Released under the [MIT License](LICENSE).
