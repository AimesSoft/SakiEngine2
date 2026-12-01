#!/usr/bin/env bash
set -euo pipefail

# SakiEngine2 统一跨平台交叉编译脚本
# 用法:
#   ./scripts/cross_build.sh windows-x64 [--runtime-only]
#   ./scripts/cross_build.sh linux-x64 [--runtime-only]
#   ./scripts/cross_build.sh macos-arm64 [--runtime-only]
#   ./scripts/cross_build.sh web
#   ./scripts/cross_build.sh all

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SAKI_APP_BUNDLE="${SAKI_APP_BUNDLE:-$ROOT/SakiEngine2.app}"
TARGET_ARG="${1:-windows-x64}"
RUNTIME_ONLY=0
if [ "${2:-}" = "--runtime-only" ]; then
  RUNTIME_ONLY=1
fi

export_brand_env() {
  local var
  local active=()
  for var in \
    SAKI_BRAND_NAME \
    SAKI_BRAND_STUDIO_NAME \
    SAKI_BRAND_BUNDLE_ID \
    SAKI_BRAND_VERSION \
    SAKI_BRAND_ABOUT \
    SAKI_BRAND_ICON; do
    if [ -n "${!var:-}" ]; then
      export "$var=${!var}"
      active+=("$var")
    fi
  done
  if [ "${#active[@]}" -gt 0 ]; then
    echo "[cross-build] 透传白标环境变量: ${active[*]}"
  fi
}

export_brand_env

sync_template() {
  local plat="$1"
  local src_bin="$2"
  local bin_name="$3"

  mkdir -p "$ROOT/runtime_templates/$plat"
  cp "$src_bin" "$ROOT/runtime_templates/$plat/$bin_name"
  chmod +x "$ROOT/runtime_templates/$plat/$bin_name" 2>/dev/null || true
  echo "[cross-build] 已更新模板: runtime_templates/$plat/$bin_name"

  if [ -n "$SAKI_APP_BUNDLE" ] && [ -d "$SAKI_APP_BUNDLE/Contents/Resources" ]; then
    mkdir -p "$SAKI_APP_BUNDLE/Contents/Resources/runtime_templates/$plat"
    cp "$src_bin" "$SAKI_APP_BUNDLE/Contents/Resources/runtime_templates/$plat/$bin_name"
    chmod +x "$SAKI_APP_BUNDLE/Contents/Resources/runtime_templates/$plat/$bin_name" 2>/dev/null || true
    echo "[cross-build] 已同步至 App 包: $SAKI_APP_BUNDLE/Contents/Resources/runtime_templates/$plat/$bin_name"
  fi
}

build_macos_arm64() {
  echo "[cross-build] 开始编译 macOS arm64 (Release)..."
  (
    cd "$ROOT"
    if [ "$RUNTIME_ONLY" -eq 1 ]; then
      cargo build --release --target aarch64-apple-darwin -p saki_runtime
    else
      cargo build --release --target aarch64-apple-darwin -p saki_cli -p saki_runtime -p saki_launcher
    fi
  )
  sync_template "macos-arm64" "$ROOT/target/aarch64-apple-darwin/release/saki_runtime" "saki_runtime"
}

build_windows_x64() {
  local triple="x86_64-pc-windows-gnu"
  if ! rustup target list --installed | grep -qx "$triple"; then
    echo "[cross-build] 安装 Rust 目标 $triple..."
    rustup target add "$triple"
  fi

  # 1. 确保 Windows x64 静态原生依赖 (zlib + dav1d + FFmpeg 8.1.2) 已构建
  "$ROOT/scripts/build_windows_deps.sh"

  local dist="$ROOT/.cross_deps/dist/$triple"
  local mingw_sysroot gcc_ver mingw_inc
  mingw_sysroot="$(x86_64-w64-mingw32-gcc -print-sysroot)"
  gcc_ver="$(x86_64-w64-mingw32-gcc -dumpversion)"
  mingw_inc="$mingw_sysroot/x86_64-w64-mingw32/include"

  export ERIKA_FFMPEG_DIR="$dist/ffmpeg"
  export ERIKA_ZLIB_DIR="$dist/zlib"
  export ERIKA_DAV1D_DIR="$dist/dav1d"
  export CC_x86_64_pc_windows_gnu="x86_64-w64-mingw32-gcc"
  export CXX_x86_64_pc_windows_gnu="x86_64-w64-mingw32-g++"
  export AR_x86_64_pc_windows_gnu="x86_64-w64-mingw32-ar"
  export RANLIB_x86_64_pc_windows_gnu="x86_64-w64-mingw32-ranlib"
  export BINDGEN_EXTRA_CLANG_ARGS_x86_64_pc_windows_gnu="--target=x86_64-pc-windows-gnu -isystem $mingw_inc/c++/$gcc_ver -isystem $mingw_inc/c++/$gcc_ver/x86_64-w64-mingw32 -isystem $mingw_inc/c++/$gcc_ver/backward -isystem $mingw_inc"

  echo "[cross-build] 开始交叉编译 Windows x64 ($triple, Release)..."
  (
    cd "$ROOT"
    if [ "$RUNTIME_ONLY" -eq 1 ]; then
      cargo build --release --target "$triple" -p saki_runtime
    else
      cargo build --release --target "$triple" -p saki_cli -p saki_runtime -p saki_launcher
    fi
  )

  local out_dir="$ROOT/target/$triple/release"
  # 剥离多余符号表以显著缩小 Windows 体积
  if command -v x86_64-w64-mingw32-strip >/dev/null 2>&1; then
    local strip_bins=("$out_dir/saki_runtime.exe")
    if [ "$RUNTIME_ONLY" -eq 0 ]; then
      strip_bins+=("$out_dir/saki_launcher.exe" "$out_dir/saki_cli.exe")
    fi
    for exe in "${strip_bins[@]}"; do
      x86_64-w64-mingw32-strip --strip-unneeded "$exe" 2>/dev/null || true
    done
  fi

  sync_template "windows-x64" "$out_dir/saki_runtime.exe" "saki_runtime.exe"

  # 校验静态链接纯净度：严禁依赖外部 MinGW DLL（libstdc++-6 / libgcc_s_seh-1 / libwinpthread-1）
  if command -v x86_64-w64-mingw32-objdump >/dev/null 2>&1; then
    local bins=("$out_dir/saki_runtime.exe")
    if [ "$RUNTIME_ONLY" -eq 0 ]; then
      bins+=("$out_dir/saki_launcher.exe" "$out_dir/saki_cli.exe")
    fi
    for exe in "${bins[@]}"; do
      local bad
      bad="$(x86_64-w64-mingw32-objdump -p "$exe" | grep -iE "DLL Name:.*(libstdc\+\+|libgcc|libwinpthread)" || true)"
      if [ -n "$bad" ]; then
        echo "[cross-build] 警告: $exe 仍存在非系统 MinGW DLL 依赖:" >&2
        echo "$bad" >&2
        exit 1
      fi
    done
    echo "[cross-build] PE 依赖校验通过：零外部 MinGW DLL 依赖（仅依赖 Windows 系统原生 DLL）。"
  fi
}

build_linux_x64() {
  local triple="x86_64-unknown-linux-gnu"
  local glibc_ver="${LINUX_GLIBC_VERSION:-2.35}"
  if ! rustup target list --installed | grep -qx "$triple"; then
    echo "[cross-build] 安装 Rust 目标 $triple..."
    rustup target add "$triple"
  fi
  if ! command -v zig >/dev/null 2>&1 || ! command -v cargo-zigbuild >/dev/null 2>&1; then
    echo "[cross-build] 错误: 交叉编译 Linux x64 需要 zig 与 cargo-zigbuild（macOS: brew install zig && cargo install cargo-zigbuild）。" >&2
    exit 1
  fi

  # 1. 确保 Linux x64 最小 sysroot (Ubuntu 22.04 + Vulkan 1.4 头文件) 与静态依赖 (zlib + dav1d + FFmpeg 8.1.2) 已构建
  "$ROOT/scripts/build_linux_deps.sh"

  local dist="$ROOT/.cross_deps/dist/$triple"
  local sysroot="$ROOT/.cross_deps/sysroot/$triple"
  local zig_lib
  zig_lib="$(zig env | python3 -c 'import re,sys; m=re.search(r"lib_dir = \"([^\"]+)\"", sys.stdin.read()); print(m.group(1) if m else "")')"
  if [ -z "$zig_lib" ] || [ ! -d "$zig_lib/libc/include/generic-glibc" ]; then
    echo "[cross-build] 错误: 无法定位 zig libc 头文件目录: $zig_lib" >&2
    exit 1
  fi

  export ERIKA_USE_SYSTEM_LIBS=0
  export ERIKA_FFMPEG_DIR="$dist/ffmpeg"
  export ERIKA_ZLIB_DIR="$dist/zlib"
  export ERIKA_DAV1D_DIR="$dist/dav1d"
  export PKG_CONFIG_ALLOW_CROSS=1
  export PKG_CONFIG_LIBDIR="$sysroot/usr/lib/x86_64-linux-gnu/pkgconfig"
  export PKG_CONFIG_PATH=""
  export BINDGEN_EXTRA_CLANG_ARGS_x86_64_unknown_linux_gnu="--target=x86_64-unknown-linux-gnu -isystem $zig_lib/libc/include/x86_64-linux-gnu -isystem $zig_lib/libc/include/generic-glibc -isystem $zig_lib/libc/include/x86_64-linux-any -isystem $zig_lib/libc/include/any-linux-any -isystem $sysroot/usr/include"
  export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-Wl,--allow-shlib-undefined -C link-arg=-Wl,-rpath,\$ORIGIN -L native=$sysroot/usr/lib/x86_64-linux-gnu"

  echo "[cross-build] 开始交叉编译 Linux x64 (${triple}.${glibc_ver}, Release)..."
  (
    cd "$ROOT"
    if [ "$RUNTIME_ONLY" -eq 1 ]; then
      cargo zigbuild --release --target "${triple}.${glibc_ver}" -p saki_runtime
    else
      cargo zigbuild --release --target "${triple}.${glibc_ver}" -p saki_cli -p saki_runtime -p saki_launcher
    fi
  )

  local out_dir="$ROOT/target/$triple/release"
  local strip_bin=""
  for cand in /opt/homebrew/opt/llvm/bin/llvm-strip /usr/local/opt/llvm/bin/llvm-strip llvm-strip; do
    if command -v "$cand" >/dev/null 2>&1; then
      strip_bin="$cand"
      break
    fi
  done
  local bins=("$out_dir/saki_runtime")
  if [ "$RUNTIME_ONLY" -eq 0 ]; then
    bins+=("$out_dir/saki_launcher" "$out_dir/saki_cli")
  fi
  if [ -n "$strip_bin" ]; then
    for bin in "${bins[@]}"; do
      "$strip_bin" --strip-unneeded "$bin" 2>/dev/null || true
    done
  fi

  sync_template "linux-x64" "$out_dir/saki_runtime" "saki_runtime"

  # 校验 ELF 动态依赖与 GLIBC 最高版本 <= LINUX_GLIBC_VERSION
  local readelf_bin=""
  for cand in /opt/homebrew/opt/llvm/bin/llvm-readelf /usr/local/opt/llvm/bin/llvm-readelf readelf; do
    if command -v "$cand" >/dev/null 2>&1; then
      readelf_bin="$cand"
      break
    fi
  done
  if [ -n "$readelf_bin" ]; then
    python3 - "$readelf_bin" "$glibc_ver" "${bins[@]}" << 'PY'
import re, subprocess, sys
readelf, max_ver_str = sys.argv[1], sys.argv[2]
max_ver = tuple(int(x) for x in max_ver_str.split("."))
for path in sys.argv[3:]:
    dyn = subprocess.check_output([readelf, "-d", path], text=True, errors="replace")
    needed = re.findall(r"\(NEEDED\)\s+Shared library:\s+\[([^\]]+)\]", dyn)
    ver_out = subprocess.check_output([readelf, "-V", path], text=True, errors="replace")
    glibc_vers = sorted({
        tuple(int(x) for x in m.split("."))
        for m in re.findall(r"GLIBC_(\d+\.\d+(?:\.\d+)?)", ver_out)
    })
    highest = ".".join(str(x) for x in glibc_vers[-1]) if glibc_vers else "none"
    print(f"[cross-build] ELF 校验 {path}: GLIBC<={highest} | NEEDED={needed}")
    if glibc_vers and glibc_vers[-1][:len(max_ver)] > max_ver:
        print(f"[cross-build] 警告: {path} 引用了高于 {max_ver_str} 的 GLIBC 符号 ({highest})!", file=sys.stderr)
        sys.exit(1)
PY
  fi
}

build_web() {
  local triple="wasm32-unknown-unknown"
  if ! rustup target list --installed | grep -qx "$triple"; then
    echo "[cross-build] 安装 Rust 目标 $triple..."
    rustup target add "$triple"
  fi
  if ! command -v wasm-bindgen >/dev/null 2>&1; then
    echo "[cross-build] 错误: 未检测到 wasm-bindgen CLI，请先安装: cargo install wasm-bindgen-cli --version 0.2.130 --locked" >&2
    exit 1
  fi

  echo "[cross-build] 开始编译 Web/WASM 运行时 ($triple, Release)..."
  (
    cd "$ROOT"
    cargo build --release --target "$triple" -p saki_web_runtime
  )

  local web_tpl="$ROOT/runtime_templates/web"
  rm -rf "$web_tpl/pkg"
  mkdir -p "$web_tpl/pkg"

  wasm-bindgen \
    --target web \
    --no-typescript \
    --out-dir "$web_tpl/pkg" \
    --out-name saki_web_runtime \
    "$ROOT/target/$triple/release/saki_web_runtime.wasm"

  # 若安装了 wasm-opt，进一步压缩 WASM 体积
  if command -v wasm-opt >/dev/null 2>&1; then
    wasm-opt -Os "$web_tpl/pkg/saki_web_runtime_bg.wasm" -o "$web_tpl/pkg/saki_web_runtime_bg.wasm"
  fi

  # 同步 Web 外壳（加载页、Cache API 预下载器、Web Audio Worklet 与 liberika 桥）
  cp "$ROOT/web_template/index.html" "$web_tpl/index.html"
  cp "$ROOT/web_template/saki_web.js" "$web_tpl/saki_web.js"
  cp "$ROOT/web_template/audio_worklet.js" "$web_tpl/audio_worklet.js"

  # 装配 liberika (erika_web) 浏览器视频运行时（可选通过 LIBERIKA_WEB_DIR 指定本地构建产物，否则走缓存/下载）
  local liberika_dst="$web_tpl/liberika"
  local local_liberika_web="${LIBERIKA_WEB_DIR:-}"
  local cached_zip="$ROOT/.cross_deps/liberika_web/liberika-web-nofont-0.3.8.zip"
  if [ -n "$local_liberika_web" ] && [ -f "$local_liberika_web/index.js" ] && [ -f "$local_liberika_web/media.wasm" ]; then
    rm -rf "$liberika_dst"
    mkdir -p "$liberika_dst"
    cp -R "$local_liberika_web/"* "$liberika_dst/"
    rm -f "$liberika_dst/index.html"
    echo "[cross-build] 已从 LIBERIKA_WEB_DIR ($local_liberika_web) 同步视频运行时。"
  else
    if [ ! -f "$cached_zip" ] && command -v gh >/dev/null 2>&1; then
      mkdir -p "$(dirname "$cached_zip")"
      echo "[cross-build] 正在拉取 liberika-web-nofont-0.3.8.zip..."
      gh release download v0.3.8 --repo AimesSoft/liberika -p "liberika-web-nofont-0.3.8.zip" -D "$(dirname "$cached_zip")" --clobber
    fi
    if [ -f "$cached_zip" ]; then
      rm -rf "$liberika_dst"
      mkdir -p "$liberika_dst"
      unzip -qo "$cached_zip" -d "$liberika_dst"
      rm -f "$liberika_dst/index.html"
      echo "[cross-build] 已装配 liberika Web 视频运行时 (v0.3.8 nofont)。"
    else
      echo "[cross-build] 警告: 未找到 liberika-web 包，Web 视频播放将不可用。" >&2
    fi
  fi

  echo "[cross-build] 已更新模板: runtime_templates/web/"
  ls -lh "$web_tpl/pkg/saki_web_runtime_bg.wasm"

  if [ -n "$SAKI_APP_BUNDLE" ] && [ -d "$SAKI_APP_BUNDLE/Contents/Resources" ]; then
    rm -rf "$SAKI_APP_BUNDLE/Contents/Resources/runtime_templates/web"
    mkdir -p "$SAKI_APP_BUNDLE/Contents/Resources/runtime_templates/web"
    cp -R "$web_tpl/"* "$SAKI_APP_BUNDLE/Contents/Resources/runtime_templates/web/"
    echo "[cross-build] 已同步至 App 包: $SAKI_APP_BUNDLE/Contents/Resources/runtime_templates/web/"
  fi
}

case "$TARGET_ARG" in
  windows-x64|win64|windows)
    build_windows_x64
    ;;
  linux-x64|linux)
    build_linux_x64
    ;;
  macos-arm64|macos)
    build_macos_arm64
    ;;
  web|wasm|web-wasm)
    build_web
    ;;
  all)
    build_macos_arm64
    build_windows_x64
    build_linux_x64
    build_web
    ;;
  *)
    echo "用法: $0 <windows-x64|linux-x64|macos-arm64|web|all> [--runtime-only]" >&2
    exit 1
    ;;
esac
