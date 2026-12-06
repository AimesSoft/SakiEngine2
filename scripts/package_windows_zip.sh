#!/usr/bin/env bash
set -euo pipefail

# 通用白标 Windows x64 交叉编译与便携打包脚本
# 含启动器、游戏运行时、CLI、2x 烘焙 UI、可选 Steamworks 原生库与跨平台导出模板，可输出 ZIP 或纯目录。

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TRIPLE="x86_64-pc-windows-gnu"
WIN_RELEASE="$ROOT/target/$TRIPLE/release"

DEFAULT_VERSION="$(awk '
  /^\[workspace\.package\]/ { in_section=1; next }
  /^\[/ { if (in_section) exit }
  in_section && /^[[:space:]]*version[[:space:]]*=/ {
    if (match($0, /"[^"]+"/)) {
      print substr($0, RSTART + 1, RLENGTH - 2)
      exit
    }
  }
' "$ROOT/Cargo.toml" 2>/dev/null || true)"
DEFAULT_VERSION="${DEFAULT_VERSION:-0.2.0}"

BRAND_NAME="${SAKI_BRAND_NAME:-SakiEngine2}"
BRAND_STUDIO_NAME="${SAKI_BRAND_STUDIO_NAME:-}"
BRAND_BUNDLE_ID="${SAKI_BRAND_BUNDLE_ID:-com.aimessoft.sakiengine2}"
BRAND_VERSION="${SAKI_BRAND_VERSION:-$DEFAULT_VERSION}"
BRAND_ABOUT="${SAKI_BRAND_ABOUT:-}"
BRAND_ICON="${SAKI_BRAND_ICON:-}"
BRAND_ICO=""
STEAM_DIR="${SAKI_STEAM_PREBUILT_DIR:-$ROOT/native_steam/prebuilt}"
OUT_DIR="$ROOT/dist"
STAGE_NAME=""
LAUNCHER_EXE_NAME="saki_launcher.exe"
NO_ZIP=0
DO_BUILD=0
SKIP_CROSS_TEMPLATES=0

usage() {
  cat << 'EOF'
用法: ./scripts/package_windows_zip.sh [选项]

选项（也可通过对应环境变量设置，命令行优先）:
  --name <name>                 应用名称（环境变量: SAKI_BRAND_NAME，默认: SakiEngine2）
  --studio-name <name>          工作台名称（环境变量: SAKI_BRAND_STUDIO_NAME，默认: "${SAKI_BRAND_NAME} Studio"）
  --bundle-id <id>              Bundle ID（环境变量: SAKI_BRAND_BUNDLE_ID，默认: com.aimessoft.sakiengine2）
  --version <ver>               版本号（环境变量: SAKI_BRAND_VERSION，默认自动读取 Cargo.toml [workspace.package].version，兜底 0.2.0）
  --about <text>                关于/版权文本（环境变量: SAKI_BRAND_ABOUT，默认空）
  --icon <path>                 品牌图标 .png 或 .ico（环境变量: SAKI_BRAND_ICON；.png 会透传给 build.rs 打入窗口图标）
  --ico <path>                  显式指定 .ico 文件用于注入 Windows .exe 图标（优先于 --icon）
  --steam-dir <dir>             Steamworks 预编译目录（环境变量: SAKI_STEAM_PREBUILT_DIR，默认: $ROOT/native_steam/prebuilt）
  --out-dir <dir>               输出目录（默认: $ROOT/dist）
  --stage-name <name>           便携目录与 ZIP 名称（默认: ${SAKI_BRAND_NAME}-windows-x64）
  --launcher-exe-name <name>    Windows 启动器可执行文件名（默认: saki_launcher.exe）
  --build                       打包前强制重编本机 saki_cli 与 Windows x64 Release 二进制
  --no-zip                      仅输出便携目录，不打包 ZIP
  --skip-cross-templates        跳过自动补齐跨平台导出模板（默认会自动检查并补齐 macos-arm64 / linux-x64 / web，仅本地快速调试时使用）
  -h, --help                    显示此帮助信息
EOF
}

resolve_path() {
  local p="$1"
  if [ -z "$p" ]; then
    echo ""
  elif [[ "$p" = /* ]]; then
    echo "$p"
  else
    echo "$(pwd)/$p"
  fi
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --name)
      BRAND_NAME="$2"; shift 2 ;;
    --name=*)
      BRAND_NAME="${1#*=}"; shift ;;
    --studio-name)
      BRAND_STUDIO_NAME="$2"; shift 2 ;;
    --studio-name=*)
      BRAND_STUDIO_NAME="${1#*=}"; shift ;;
    --bundle-id)
      BRAND_BUNDLE_ID="$2"; shift 2 ;;
    --bundle-id=*)
      BRAND_BUNDLE_ID="${1#*=}"; shift ;;
    --version)
      BRAND_VERSION="$2"; shift 2 ;;
    --version=*)
      BRAND_VERSION="${1#*=}"; shift ;;
    --about)
      BRAND_ABOUT="$2"; shift 2 ;;
    --about=*)
      BRAND_ABOUT="${1#*=}"; shift ;;
    --icon)
      BRAND_ICON="$2"; shift 2 ;;
    --icon=*)
      BRAND_ICON="${1#*=}"; shift ;;
    --ico)
      BRAND_ICO="$2"; shift 2 ;;
    --ico=*)
      BRAND_ICO="${1#*=}"; shift ;;
    --steam-dir)
      STEAM_DIR="$2"; shift 2 ;;
    --steam-dir=*)
      STEAM_DIR="${1#*=}"; shift ;;
    --out-dir)
      OUT_DIR="$2"; shift 2 ;;
    --out-dir=*)
      OUT_DIR="${1#*=}"; shift ;;
    --stage-name)
      STAGE_NAME="$2"; shift 2 ;;
    --stage-name=*)
      STAGE_NAME="${1#*=}"; shift ;;
    --launcher-exe-name)
      LAUNCHER_EXE_NAME="$2"; shift 2 ;;
    --launcher-exe-name=*)
      LAUNCHER_EXE_NAME="${1#*=}"; shift ;;
    --build)
      DO_BUILD=1; shift ;;
    --no-zip)
      NO_ZIP=1; shift ;;
    --skip-cross-templates)
      SKIP_CROSS_TEMPLATES=1; shift ;;
    -h|--help)
      usage; exit 0 ;;
    *)
      echo "[pkg-win] 未知参数: $1" >&2
      usage >&2
      exit 1 ;;
  esac
done

if [ -z "$BRAND_STUDIO_NAME" ]; then
  BRAND_STUDIO_NAME="${BRAND_NAME} Studio"
fi
if [ -z "$STAGE_NAME" ]; then
  STAGE_NAME="${BRAND_NAME}-windows-x64"
fi
case "$LAUNCHER_EXE_NAME" in
  *.exe|*.EXE) ;;
  *) LAUNCHER_EXE_NAME="${LAUNCHER_EXE_NAME}.exe" ;;
esac

[ -n "$BRAND_ICON" ] && BRAND_ICON="$(resolve_path "$BRAND_ICON")"
[ -n "$BRAND_ICO" ] && BRAND_ICO="$(resolve_path "$BRAND_ICO")"
[ -n "$STEAM_DIR" ] && STEAM_DIR="$(resolve_path "$STEAM_DIR")"
OUT_DIR="$(resolve_path "$OUT_DIR")"

PNG_ICON_FOR_BUILD=""
EXE_EMBED_ICON=""

if [ -n "$BRAND_ICO" ]; then
  if [ ! -f "$BRAND_ICO" ]; then
    echo "[pkg-win] 错误: --ico 指向的文件不存在: $BRAND_ICO" >&2
    exit 1
  fi
  EXE_EMBED_ICON="$BRAND_ICO"
fi

if [ -n "$BRAND_ICON" ]; then
  if [ ! -f "$BRAND_ICON" ]; then
    echo "[pkg-win] 错误: --icon 指向的文件不存在: $BRAND_ICON" >&2
    exit 1
  fi
  icon_ext_lower="$(printf '%s' "${BRAND_ICON##*.}" | tr '[:upper:]' '[:lower:]')"
  case "$icon_ext_lower" in
    png)
      PNG_ICON_FOR_BUILD="$BRAND_ICON"
      if [ -z "$EXE_EMBED_ICON" ]; then
        EXE_EMBED_ICON="$BRAND_ICON"
      fi
      ;;
    ico)
      if [ -z "$EXE_EMBED_ICON" ]; then
        EXE_EMBED_ICON="$BRAND_ICON"
      fi
      ;;
    *)
      echo "[pkg-win] 错误: --icon 仅支持 .png 或 .ico 文件: $BRAND_ICON" >&2
      exit 1
      ;;
  esac
fi

if [ -z "$EXE_EMBED_ICON" ] && [ -f "$ROOT/launcher_ui_src/icon.png" ]; then
  EXE_EMBED_ICON="$ROOT/launcher_ui_src/icon.png"
fi

STAGE_DIR="$OUT_DIR/$STAGE_NAME"
ZIP_PATH="$OUT_DIR/$STAGE_NAME.zip"

# 确保本机 saki_cli 可用于 ui-check / bake-ui / embed-exe-icon / verify-template
if [ "$DO_BUILD" -eq 1 ] || [ ! -x "$ROOT/target/release/saki_cli" ]; then
  echo "[pkg-win] 0/4 编译本机 Release saki_cli..."
  (
    cd "$ROOT"
    export SAKI_BRAND_NAME="$BRAND_NAME"
    export SAKI_BRAND_BUNDLE_ID="$BRAND_BUNDLE_ID"
    cargo build --release -p saki_cli
  )
fi

echo "[pkg-win] 1/4 校验并烘焙最新启动器 UI..."
"$ROOT/target/release/saki_cli" ui-check "$ROOT/launcher_ui_src"
"$ROOT/target/release/saki_cli" bake-ui "$ROOT" \
  --ui-src "$ROOT/launcher_ui_src" \
  --out "$ROOT/launcher_ui_baked" \
  --out-rs "$ROOT/bins/saki_launcher/src/generated_ui.rs"

NEED_WIN_BUILD=0
if [ "$DO_BUILD" -eq 1 ]; then
  NEED_WIN_BUILD=1
elif [ "$BRAND_NAME" != "SakiEngine2" ] || [ "$BRAND_STUDIO_NAME" != "SakiEngine2 Studio" ] || [ "$BRAND_BUNDLE_ID" != "com.aimessoft.sakiengine2" ] || [ -n "$BRAND_ABOUT" ] || [ -n "$PNG_ICON_FOR_BUILD" ]; then
  NEED_WIN_BUILD=1
elif [ ! -f "$WIN_RELEASE/saki_launcher.exe" ] || [ ! -f "$WIN_RELEASE/saki_runtime.exe" ] || [ ! -f "$WIN_RELEASE/saki_cli.exe" ]; then
  NEED_WIN_BUILD=1
elif ! "$ROOT/target/release/saki_cli" verify-template "$WIN_RELEASE/saki_runtime.exe" >/dev/null 2>&1; then
  NEED_WIN_BUILD=1
fi

if [ "$NEED_WIN_BUILD" -eq 1 ]; then
  echo "[pkg-win] 2/4 交叉编译 Windows x64 Release 二进制（白标: ${BRAND_NAME} / ${BRAND_BUNDLE_ID}）..."
  (
    export SAKI_BRAND_NAME="$BRAND_NAME"
    export SAKI_BRAND_STUDIO_NAME="$BRAND_STUDIO_NAME"
    export SAKI_BRAND_BUNDLE_ID="$BRAND_BUNDLE_ID"
    export SAKI_BRAND_VERSION="$BRAND_VERSION"
    export SAKI_BRAND_ABOUT="$BRAND_ABOUT"
    if [ -n "$PNG_ICON_FOR_BUILD" ]; then
      export SAKI_BRAND_ICON="$PNG_ICON_FOR_BUILD"
    else
      unset SAKI_BRAND_ICON || true
    fi
    export SAKI_APP_BUNDLE=""
    "$ROOT/scripts/cross_build.sh" windows-x64
  )
else
  echo "[pkg-win] 2/4 复用已指纹校验通过的 Windows x64 Release 二进制: $WIN_RELEASE"
fi

run_cross_template_build() {
  local tgt="$1"
  (
    cd "$ROOT"
    export SAKI_APP_BUNDLE=""
    export SAKI_BRAND_NAME="$BRAND_NAME"
    export SAKI_BRAND_STUDIO_NAME="$BRAND_STUDIO_NAME"
    export SAKI_BRAND_BUNDLE_ID="$BRAND_BUNDLE_ID"
    export SAKI_BRAND_VERSION="$BRAND_VERSION"
    export SAKI_BRAND_ABOUT="$BRAND_ABOUT"
    if [ -n "$PNG_ICON_FOR_BUILD" ]; then
      export SAKI_BRAND_ICON="$PNG_ICON_FOR_BUILD"
    else
      unset SAKI_BRAND_ICON || true
    fi
    if [ "$tgt" = "web" ]; then
      "$ROOT/scripts/cross_build.sh" web
    else
      "$ROOT/scripts/cross_build.sh" "$tgt" --runtime-only
    fi
  )
}

template_is_fresh() {
  local tgt="$1"
  local tgt_dir="$ROOT/runtime_templates/$tgt"
  [ -d "$tgt_dir" ] || return 1
  if [ "$tgt" = "web" ]; then
    [ -f "$tgt_dir/index.html" ] && [ -f "$tgt_dir/saki_web.js" ] && [ -f "$tgt_dir/audio_worklet.js" ] || return 1
  fi
  "$ROOT/target/release/saki_cli" verify-template "$tgt_dir" >/dev/null 2>&1
}

echo "[pkg-win] 3/4 组装便携 Windows 目录: $STAGE_DIR"
mkdir -p "$OUT_DIR"
rm -rf "$STAGE_DIR"
if [ "$NO_ZIP" -eq 0 ]; then
  rm -f "$ZIP_PATH"
fi
mkdir -p "$STAGE_DIR"

cp "$WIN_RELEASE/saki_launcher.exe" "$STAGE_DIR/$LAUNCHER_EXE_NAME"
cp "$WIN_RELEASE/saki_runtime.exe" "$STAGE_DIR/saki_runtime.exe"
cp "$WIN_RELEASE/saki_cli.exe" "$STAGE_DIR/saki_cli.exe"

# 注入品牌图标到 Windows 启动器 PE 资源
if [ -n "$EXE_EMBED_ICON" ]; then
  echo "[pkg-win] 正在注入 Windows 启动器图标: $EXE_EMBED_ICON -> $LAUNCHER_EXE_NAME"
  "$ROOT/target/release/saki_cli" embed-exe-icon "$STAGE_DIR/$LAUNCHER_EXE_NAME" "$EXE_EMBED_ICON"
fi

# 默认自动补齐开箱即用跨平台导出模板（macos-arm64 / linux-x64 / web；windows-x64 复用同级 saki_runtime.exe）
REQUIRED_CROSS_TARGETS=("macos-arm64" "linux-x64" "web")
if [ "$SKIP_CROSS_TEMPLATES" -eq 0 ]; then
  echo "[pkg-win] 检查并自动补齐跨平台导出模板 (${REQUIRED_CROSS_TARGETS[*]})..."
  for tgt_name in "${REQUIRED_CROSS_TARGETS[@]}"; do
    if [ "$tgt_name" = "macos-arm64" ] && ! template_is_fresh "macos-arm64"; then
      if [ -f "$ROOT/target/release/saki_runtime" ] && "$ROOT/target/release/saki_cli" verify-template "$ROOT/target/release/saki_runtime" >/dev/null 2>&1; then
        mkdir -p "$ROOT/runtime_templates/macos-arm64"
        cp "$ROOT/target/release/saki_runtime" "$ROOT/runtime_templates/macos-arm64/saki_runtime"
        chmod +x "$ROOT/runtime_templates/macos-arm64/saki_runtime"
        echo "[pkg-win] 已从本机 target/release/saki_runtime 同步最新 macos-arm64 模板。"
      fi
    fi
    if template_is_fresh "$tgt_name"; then
      echo "[pkg-win] 运行时模板已是最新: ${tgt_name}"
    else
      echo "[pkg-win] 跨平台运行时模板 '${tgt_name}' 缺失或已过期，正在自动调用 cross_build.sh 补齐..."
      run_cross_template_build "$tgt_name"
      if ! template_is_fresh "$tgt_name"; then
        echo "[pkg-win] 错误: 自动构建跨平台模板 '${tgt_name}' 后指纹校验仍未通过！" >&2
        "$ROOT/target/release/saki_cli" verify-template "$ROOT/runtime_templates/$tgt_name" >&2 || true
        exit 1
      fi
      echo "[pkg-win] 跨平台运行时模板自动补齐并校验通过: ${tgt_name}"
    fi
  done
else
  echo "[pkg-win] 已启用 --skip-cross-templates，跳过自动补齐跨平台模板（仅打入当前已存在模板）。"
fi

# 拷入 macOS / Linux / Web 运行时模板，Windows 本机导出直接复用同级 saki_runtime.exe（避免重复 50MB）
if [ -f "$ROOT/runtime_templates/macos-arm64/saki_runtime" ]; then
  mkdir -p "$STAGE_DIR/runtime_templates/macos-arm64"
  cp "$ROOT/runtime_templates/macos-arm64/saki_runtime" "$STAGE_DIR/runtime_templates/macos-arm64/saki_runtime"
  chmod +x "$STAGE_DIR/runtime_templates/macos-arm64/saki_runtime"
elif [ -f "$ROOT/target/release/saki_runtime" ]; then
  mkdir -p "$STAGE_DIR/runtime_templates/macos-arm64"
  cp "$ROOT/target/release/saki_runtime" "$STAGE_DIR/runtime_templates/macos-arm64/saki_runtime"
  chmod +x "$STAGE_DIR/runtime_templates/macos-arm64/saki_runtime"
fi
if [ -f "$ROOT/runtime_templates/linux-x64/saki_runtime" ]; then
  mkdir -p "$STAGE_DIR/runtime_templates/linux-x64"
  cp "$ROOT/runtime_templates/linux-x64/saki_runtime" "$STAGE_DIR/runtime_templates/linux-x64/saki_runtime"
  chmod +x "$STAGE_DIR/runtime_templates/linux-x64/saki_runtime"
fi
if [ -d "$ROOT/runtime_templates/web" ]; then
  mkdir -p "$STAGE_DIR/runtime_templates/web"
  cp -R "$ROOT/runtime_templates/web/"* "$STAGE_DIR/runtime_templates/web/"
fi

if [ "$SKIP_CROSS_TEMPLATES" -eq 0 ]; then
  echo "[pkg-win] 便携包全平台运行时模板最终校验:"
  "$ROOT/target/release/saki_cli" verify-template "$STAGE_DIR/saki_runtime.exe"
  "$ROOT/target/release/saki_cli" verify-template "$STAGE_DIR/runtime_templates"
fi

cp -R "$ROOT/launcher_ui_baked" "$STAGE_DIR/launcher_ui_baked"
find "$STAGE_DIR" -name '.DS_Store' -delete

# Steamworks Windows 动态库（优雅跳过缺失或空目录）
steam_win_dir=""
if [ -d "$STEAM_DIR/windows" ]; then
  steam_win_dir="$STEAM_DIR/windows"
elif [ -d "$STEAM_DIR" ]; then
  steam_win_dir="$STEAM_DIR"
fi

steam_dlls=()
if [ -n "$steam_win_dir" ]; then
  shopt -s nullglob
  steam_dlls=("$steam_win_dir"/*.dll)
  shopt -u nullglob
fi

if [ "${#steam_dlls[@]}" -gt 0 ]; then
  mkdir -p "$STAGE_DIR/native_steam/windows"
  cp "${steam_dlls[@]}" "$STAGE_DIR/native_steam/windows/"
  echo "[pkg-win] 已打包 ${#steam_dlls[@]} 个 Windows Steam 动态库（来源: ${steam_win_dir}）。"
else
  echo "[pkg-win] 提示: 未在 $STEAM_DIR 找到 Windows Steam .dll，已跳过 Steam 库打包。"
fi

{
  echo "${BRAND_NAME} (v${BRAND_VERSION}) — Windows x64 独立便携版"
  echo "============================================"
  if [ -n "$BRAND_ABOUT" ]; then
    echo "$BRAND_ABOUT"
    echo ""
  fi
  cat << EOF
目录说明：
- ${LAUNCHER_EXE_NAME}    图形启动器与创作工作台（${BRAND_STUDIO_NAME}）
- saki_runtime.exe        纯 Rust 游戏运行时（wgpu DX12/Vulkan + liberika 硬件视频解码）
- saki_cli.exe            命令行工具（UI 校验/烘焙、剧本预编译导出、Steam 成就查询）
- launcher_ui_baked/      预烘焙 2x 高清启动器 UI 皮肤与布局清单
- native_steam/windows/   可选 Steamworks 原生动态库（若已随包提供）
- runtime_templates/      免编译跨平台导出模板（支持 Windows x64 / macOS arm64 / Linux / Web）

使用方法：
1. 解压整个文件夹后，直接双击 \`${LAUNCHER_EXE_NAME}\` 即可启动。
2. 将游戏工程目录放在同级 \`Examples/\` 或 \`Games/\` 下（或通过启动器「打开项目目录」定位）。
3. 导出独立游戏无需安装 Rust 或 Visual Studio，直接在「构建与发布」页面一键导出。
EOF
} > "$STAGE_DIR/README-Windows.txt"

if [ "$NO_ZIP" -eq 1 ]; then
  echo "[pkg-win] 4/4 已启用 --no-zip，跳过压缩。"
  echo "[pkg-win] 便携目录已就绪: $STAGE_DIR"
  ls -lh "$STAGE_DIR/"
  exit 0
fi

echo "[pkg-win] 4/4 压缩为 ZIP (UTF-8 编码兼容 Windows 资源管理器): $ZIP_PATH"
python3 - "$OUT_DIR" "$STAGE_NAME" "$ZIP_PATH" << 'PY'
import os, sys, zipfile
dist_dir, stage_name, zip_path = sys.argv[1], sys.argv[2], sys.argv[3]
stage_root = os.path.join(dist_dir, stage_name)
with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
    for root, dirs, files in os.walk(stage_root):
        dirs.sort()
        files.sort()
        for fname in files:
            if fname == ".DS_Store":
                continue
            full = os.path.join(root, fname)
            rel = os.path.relpath(full, dist_dir).replace(os.sep, "/")
            zf.write(full, rel)
PY

echo "[pkg-win] 打包完成！"
ls -lh "$ZIP_PATH"
ls -lh "$STAGE_DIR/"
