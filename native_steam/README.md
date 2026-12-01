# SakiEngine2 Native Steamworks Bridge (`native_steam`)

本目录包含 SakiEngine2 的 Steamworks 原生桥接动态库（`libsaki_native_steam`）源码，通过纯 C ABI 供 `crates/saki_steam` 在运行时动态加载，实现成就查询/解锁/清除、Steam Overlay、Big Picture / Steam Deck 检测与 Timeline 状态同步。

> **English Note**: This open-source repository intentionally excludes Valve's proprietary Steamworks redistributable binaries (`libsteam_api.dylib`, `libsteam_api.so`, `steam_api64.dll`) and prebuilt artifacts under `native_steam/prebuilt/`. Build them locally with `./build_prebuilt.sh` or supply your own prebuilt directory at runtime/packaging time.

---

## 为何仓库不包含预编译 Steamworks 二进制

- `libsteam_api.dylib`、`libsteam_api.so`、`steam_api64.dll` 属于 Valve 专有闭源分发组件（受 Steamworks SDK 许可协议约束），不适合随开源仓库直接分发。
- 未提供 Steam 原生库时，SakiEngine2 仍可正常运行与构建，仅跳过 Steamworks 联网/成就桥接能力。

---

## 如何在本地启用 Steamworks

### 1. 本地编译预编译产物（推荐）

在 `native_steam/` 目录下执行构建脚本（需已安装 Rust 工具链，macOS 通用构建需 `aarch64-apple-darwin` 与 `x86_64-apple-darwin` target）：

```bash
cd native_steam
./build_prebuilt.sh
```

脚本会编译 `libsaki_native_steam` 并将对应的 Valve `steam_api` 运行时库一并输出到 `native_steam/prebuilt/<platform>/`（该目录已在根目录 `.gitignore` 中忽略，不会被提交到 Git）。

### 2. 通过环境变量加载外部预编译库

如果预编译产物存放在仓库外，可在启动引擎或启动器前设置以下环境变量（按优先级从高到低生效）：

- `SAKI_NATIVE_STEAM_LIB`：直接指定 `libsaki_native_steam` 动态库文件的完整路径（如 `/path/to/libsaki_native_steam.dylib`）。
- `SAKI_STEAM_PREBUILT_DIR`：指定预编译根目录，引擎会自动查找 `<SAKI_STEAM_PREBUILT_DIR>/<platform>/<lib_name>`（其中 `<platform>` 为 `macos` / `linux` / `windows`）。

示例：

```bash
export SAKI_STEAM_PREBUILT_DIR="/path/to/steam_prebuilt"
```

### 3. 打包分发时传入 `--steam-dir`

使用打包/发布脚本或 CLI 打包游戏产物时，可通过 `--steam-dir <dir>` 参数指定包含 `<platform>/` 预编译库的目录，将其随发行包一并打入 `native_steam/<platform>/`（macOS `.app` 中为 `Contents/Resources/native_steam/macos/`）。
