#!/usr/bin/env bash
set -euo pipefail

# 通用白标 macOS .app 打包脚本
# 支持环境变量与命令行参数覆盖品牌名称、Bundle ID、版本号、About 信息、图标及 Steamworks 预编译目录。

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RELEASE_DIR="$ROOT/target/release"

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
BRAND_ICNS=""
STEAM_DIR="${SAKI_STEAM_PREBUILT_DIR:-$ROOT/native_steam/prebuilt}"
OUT_DIR="$ROOT"
DO_BUILD=0
STRICT_TEMPLATES=0
SKIP_CROSS_TEMPLATES=0

usage() {
  cat << 'EOF'
用法: ./scripts/package_macos_app.sh [选项]

选项（也可通过对应环境变量设置，命令行优先）:
  --name <name>           应用名称（环境变量: SAKI_BRAND_NAME，默认: SakiEngine2）
  --studio-name <name>    工作台名称（环境变量: SAKI_BRAND_STUDIO_NAME，默认: "${SAKI_BRAND_NAME} Studio"）
  --bundle-id <id>        CFBundleIdentifier（环境变量: SAKI_BRAND_BUNDLE_ID，默认: com.aimessoft.sakiengine2）
  --version <ver>         CFBundleShortVersionString（环境变量: SAKI_BRAND_VERSION，默认自动读取 Cargo.toml [workspace.package].version，兜底 0.2.0）
  --about <text>          关于/版权文本（环境变量: SAKI_BRAND_ABOUT，非空时写入 NSHumanReadableCopyright 与 Credits.html）
  --icon <path>           品牌图标 .png、.icns 或 Apple .icon 文档包（环境变量: SAKI_BRAND_ICON；默认自动使用 launcher_ui_src/SakiEngine2.icon 通过 actool 编译深浅色自适应图标）
  --icns <path>           直接指定现成 .icns 文件作为 App 包图标
  --steam-dir <dir>       Steamworks 预编译目录（环境变量: SAKI_STEAM_PREBUILT_DIR，默认: $ROOT/native_steam/prebuilt）
  --out-dir <dir>         输出目录（默认: 仓库根目录，输出 $OUT_DIR/${SAKI_BRAND_NAME}.app）
  --build                 打包前自动携带全部 SAKI_BRAND_* 执行 cargo build --release 并烘焙启动器 UI
  --strict-templates      严格校验 runtime_templates/*，存在任何过期或无指纹模板时立即中止打包
  --skip-cross-templates  跳过自动补齐跨平台导出模板（默认会自动检查并补齐 windows-x64 / linux-x64 / web，仅本地快速调试时使用）
  -h, --help              显示此帮助信息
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
    --icns)
      BRAND_ICNS="$2"; shift 2 ;;
    --icns=*)
      BRAND_ICNS="${1#*=}"; shift ;;
    --steam-dir)
      STEAM_DIR="$2"; shift 2 ;;
    --steam-dir=*)
      STEAM_DIR="${1#*=}"; shift ;;
    --out-dir)
      OUT_DIR="$2"; shift 2 ;;
    --out-dir=*)
      OUT_DIR="${1#*=}"; shift ;;
    --build)
      DO_BUILD=1; shift ;;
    --strict-templates)
      STRICT_TEMPLATES=1; shift ;;
    --skip-cross-templates)
      SKIP_CROSS_TEMPLATES=1; shift ;;
    -h|--help)
      usage; exit 0 ;;
    *)
      echo "[package] 未知参数: $1" >&2
      usage >&2
      exit 1 ;;
  esac
done

if [ -z "$BRAND_STUDIO_NAME" ]; then
  BRAND_STUDIO_NAME="${BRAND_NAME} Studio"
fi

[ -n "$BRAND_ICON" ] && BRAND_ICON="$(resolve_path "$BRAND_ICON")"
[ -n "$BRAND_ICNS" ] && BRAND_ICNS="$(resolve_path "$BRAND_ICNS")"
[ -n "$STEAM_DIR" ] && STEAM_DIR="$(resolve_path "$STEAM_DIR")"
OUT_DIR="$(resolve_path "$OUT_DIR")"

# 区分用于 build.rs 的 PNG 图标、macOS Icon Composer 文档 (.icon) 与传统 .icns 来源
PNG_ICON_FOR_BUILD=""
ICON_DOC_SRC=""
ICNS_SRC=""
PNG_FOR_ICNS=""

if [ -n "$BRAND_ICNS" ]; then
  if [ ! -f "$BRAND_ICNS" ]; then
    echo "[package] 错误: --icns 指向的文件不存在: $BRAND_ICNS" >&2
    exit 1
  fi
  ICNS_SRC="$BRAND_ICNS"
fi

if [ -n "$BRAND_ICON" ]; then
  if [ ! -e "$BRAND_ICON" ]; then
    echo "[package] 错误: --icon 指向的路径不存在: $BRAND_ICON" >&2
    exit 1
  fi
  icon_ext_lower="$(printf '%s' "${BRAND_ICON##*.}" | tr '[:upper:]' '[:lower:]')"
  case "$icon_ext_lower" in
    png)
      PNG_ICON_FOR_BUILD="$BRAND_ICON"
      if [ -z "$ICNS_SRC" ]; then
        PNG_FOR_ICNS="$BRAND_ICON"
      fi
      ;;
    icns)
      if [ -z "$ICNS_SRC" ]; then
        ICNS_SRC="$BRAND_ICON"
      fi
      ;;
    icon)
      if [ ! -d "$BRAND_ICON" ]; then
        echo "[package] 错误: --icon .icon 必须是 Icon Composer 目录包: $BRAND_ICON" >&2
        exit 1
      fi
      ICON_DOC_SRC="$BRAND_ICON"
      ;;
    *)
      echo "[package] 错误: --icon 仅支持 .png、.icns 或 .icon: $BRAND_ICON" >&2
      exit 1
      ;;
  esac
fi

if [ -z "$ICON_DOC_SRC" ] && [ -z "$ICNS_SRC" ] && [ -z "$PNG_FOR_ICNS" ]; then
  if [ -d "$ROOT/launcher_ui_src/SakiEngine2.icon" ]; then
    ICON_DOC_SRC="$ROOT/launcher_ui_src/SakiEngine2.icon"
  fi
  if [ -f "$ROOT/launcher_ui_src/icon.icns" ]; then
    ICNS_SRC="$ROOT/launcher_ui_src/icon.icns"
  elif [ -f "$ROOT/launcher_ui_src/icon.png" ]; then
    PNG_FOR_ICNS="$ROOT/launcher_ui_src/icon.png"
  fi
fi

APP="$OUT_DIR/${BRAND_NAME}.app"

run_cargo_build() {
  (
    cd "$ROOT"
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
    cargo build --release "$@"
  )
}

generate_icns_from_png() {
  local png_src="$1"
  local icns_dst="$2"
  local tmp_dir iconset_dir
  tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/saki_iconset.XXXXXX")"
  iconset_dir="$tmp_dir/icon.iconset"
  mkdir -p "$iconset_dir"
  # 清理临时目录
  local sizes=(
    "16:icon_16x16.png"
    "32:icon_16x16@2x.png"
    "32:icon_32x32.png"
    "64:icon_32x32@2x.png"
    "128:icon_128x128.png"
    "256:icon_128x128@2x.png"
    "256:icon_256x256.png"
    "512:icon_256x256@2x.png"
    "512:icon_512x512.png"
    "1024:icon_512x512@2x.png"
  )
  local entry sz fname
  for entry in "${sizes[@]}"; do
    sz="${entry%%:*}"
    fname="${entry#*:}"
    sips -z "$sz" "$sz" "$png_src" --out "$iconset_dir/$fname" >/dev/null
  done
  iconutil -c icns "$iconset_dir" -o "$icns_dst"
  rm -rf "$tmp_dir"
}

compile_icon_doc() {
  local doc_src="$1"
  local res_dst="$2"
  local tmp_dir
  tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/saki_icondoc.XXXXXX")"
  cp -R "$doc_src" "$tmp_dir/AppIcon.icon"
  if xcrun actool "$tmp_dir/AppIcon.icon" \
      --compile "$res_dst" \
      --platform macosx \
      --minimum-deployment-target 13.0 \
      --app-icon AppIcon \
      --output-partial-info-plist "$tmp_dir/AssetCatalog.plist" \
      --output-format human-readable-text \
      --errors --warnings >/dev/null; then
    if [ -f "$res_dst/AppIcon.icns" ] && [ ! -f "$res_dst/icon.icns" ]; then
      cp "$res_dst/AppIcon.icns" "$res_dst/icon.icns"
    fi
    rm -rf "$tmp_dir"
    return 0
  fi
  rm -rf "$tmp_dir"
  return 1
}

if [ "$DO_BUILD" -eq 1 ]; then
  echo "[package] 0/4 编译本机 Release CLI（白标: ${BRAND_NAME} / ${BRAND_BUNDLE_ID}）..."
  run_cargo_build -p saki_cli
fi

if [ ! -x "$RELEASE_DIR/saki_cli" ]; then
  echo "[package] 错误: 未找到 $RELEASE_DIR/saki_cli，请先编译或传入 --build。" >&2
  exit 1
fi

echo "[package] 1/4 使用 Release CLI 校验并烘焙启动器 UI..."
"$RELEASE_DIR/saki_cli" ui-check "$ROOT/launcher_ui_src"
"$RELEASE_DIR/saki_cli" bake-ui "$ROOT" \
  --ui-src "$ROOT/launcher_ui_src" \
  --out "$ROOT/launcher_ui_baked" \
  --out-rs "$ROOT/bins/saki_launcher/src/generated_ui.rs"

if [ "$DO_BUILD" -eq 1 ]; then
  echo "[package] 1.5/4 编译 Release 二进制 (saki_cli / saki_runtime / saki_launcher)..."
  run_cargo_build -p saki_cli -p saki_runtime -p saki_launcher
fi

for bin in saki_launcher saki_runtime saki_cli; do
  if [ ! -x "$RELEASE_DIR/$bin" ]; then
    echo "[package] 错误: 未找到 $RELEASE_DIR/${bin}，请先编译或传入 --build。" >&2
    exit 1
  fi
done

echo "[package] 2/4 组装 macOS Bundle: $APP"
mkdir -p "$OUT_DIR"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" \
  "$APP/Contents/Resources/fonts" \
  "$APP/Contents/Resources/runtime_templates/macos-arm64"

cp "$RELEASE_DIR/saki_launcher" "$APP/Contents/MacOS/saki_launcher"
cp "$RELEASE_DIR/saki_runtime" "$APP/Contents/MacOS/saki_runtime"
cp "$RELEASE_DIR/saki_cli" "$APP/Contents/MacOS/saki_cli"
cp "$RELEASE_DIR/saki_runtime" "$APP/Contents/Resources/runtime_templates/macos-arm64/saki_runtime"
chmod +x "$APP/Contents/MacOS/"* "$APP/Contents/Resources/runtime_templates/macos-arm64/saki_runtime"

# 同步回写仓库内 macos-arm64 运行时模板，确保与刚编译的 Release 二进制一致
mkdir -p "$ROOT/runtime_templates/macos-arm64"
cp "$RELEASE_DIR/saki_runtime" "$ROOT/runtime_templates/macos-arm64/saki_runtime"
chmod +x "$ROOT/runtime_templates/macos-arm64/saki_runtime"
echo "[package] 已同步本机运行时模板 -> $ROOT/runtime_templates/macos-arm64/saki_runtime"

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
  "$RELEASE_DIR/saki_cli" verify-template "$tgt_dir" >/dev/null 2>&1
}

# 默认自动补齐开箱即用全平台跨平台导出模板（windows-x64 / linux-x64 / web），确保打包即全端可用
REQUIRED_CROSS_TARGETS=("windows-x64" "linux-x64" "web")
if [ "$SKIP_CROSS_TEMPLATES" -eq 0 ]; then
  echo "[package] 检查并自动补齐全平台跨平台导出模板 (${REQUIRED_CROSS_TARGETS[*]})..."
  for tgt_name in "${REQUIRED_CROSS_TARGETS[@]}"; do
    if template_is_fresh "$tgt_name"; then
      echo "[package] 运行时模板已是最新: ${tgt_name}"
    else
      echo "[package] 跨平台运行时模板 '${tgt_name}' 缺失或已过期，正在自动调用 cross_build.sh 补齐..."
      run_cross_template_build "$tgt_name"
      if ! template_is_fresh "$tgt_name"; then
        echo "[package] 错误: 自动构建跨平台模板 '${tgt_name}' 后指纹校验仍未通过！" >&2
        "$RELEASE_DIR/saki_cli" verify-template "$ROOT/runtime_templates/$tgt_name" >&2 || true
        exit 1
      fi
      echo "[package] 跨平台运行时模板自动补齐并校验通过: ${tgt_name}"
    fi
  done
else
  echo "[package] 已启用 --skip-cross-templates，跳过自动补齐跨平台模板（仅打入当前已存在模板）。"
fi

# 校验并打入工作区 runtime_templates/ 下所有跨平台模板（含必选三端与可选扩展目标如 macos-x64）
STALE_TEMPLATES=()
if [ -d "$ROOT/runtime_templates" ]; then
  for tgt_dir in "$ROOT/runtime_templates"/*; do
    [ -d "$tgt_dir" ] || continue
    tgt_name="$(basename "$tgt_dir")"
    if [ "$tgt_name" != "macos-arm64" ]; then
      if "$RELEASE_DIR/saki_cli" verify-template "$tgt_dir"; then
        echo "[package] 运行时模板校验通过: ${tgt_name}"
      else
        if [ "$tgt_name" = "web" ]; then
          rebuild_cmd="./scripts/cross_build.sh web"
        else
          rebuild_cmd="./scripts/cross_build.sh ${tgt_name} --runtime-only"
        fi
        echo "==================================================================" >&2
        echo "[package] 警告: 跨平台运行时模板 '${tgt_name}' 已过期或缺少构建指纹！" >&2
        echo "[package] 建议先执行重编命令同步最新模板: ${rebuild_cmd}" >&2
        echo "==================================================================" >&2
        STALE_TEMPLATES+=("$tgt_name")
      fi
      rm -rf "$APP/Contents/Resources/runtime_templates/$tgt_name"
      cp -R "$tgt_dir" "$APP/Contents/Resources/runtime_templates/$tgt_name"
    fi
  done
fi

if [ "$STRICT_TEMPLATES" -eq 1 ] && [ "${#STALE_TEMPLATES[@]}" -gt 0 ]; then
  echo "[package] 错误: 已启用 --strict-templates，检测到过期/无指纹模板 (${STALE_TEMPLATES[*]})，已中止打包。" >&2
  exit 1
fi

if [ "$SKIP_CROSS_TEMPLATES" -eq 0 ]; then
  echo "[package] 全平台内置运行时模板最终校验:"
  "$RELEASE_DIR/saki_cli" verify-template "$APP/Contents/Resources/runtime_templates"
fi

cp -R "$ROOT/launcher_ui_baked" "$APP/Contents/Resources/launcher_ui_baked"

# Steamworks macOS 动态库（安全处理目录不存在或无 .dylib）
steam_macos_dir=""
if [ -d "$STEAM_DIR/macos" ]; then
  steam_macos_dir="$STEAM_DIR/macos"
elif [ -d "$STEAM_DIR" ]; then
  steam_macos_dir="$STEAM_DIR"
fi

steam_dylibs=()
if [ -n "$steam_macos_dir" ]; then
  shopt -s nullglob
  steam_dylibs=("$steam_macos_dir"/*.dylib)
  shopt -u nullglob
fi

if [ "${#steam_dylibs[@]}" -gt 0 ]; then
  mkdir -p "$APP/Contents/Resources/native_steam/macos"
  cp "${steam_dylibs[@]}" "$APP/Contents/Resources/native_steam/macos/"
  echo "[package] 已打包 ${#steam_dylibs[@]} 个 macOS Steam 动态库（来源: ${steam_macos_dir}）。"
else
  echo "[package] 提示: 未在 $STEAM_DIR 找到 macOS Steam .dylib，已跳过 Steam 库打包。"
fi

# 图标处理（优先使用 Apple Icon Composer .icon 编译 Assets.car + AppIcon.icns 以原生适配深浅色与 Liquid Glass）
APP_ICON_FILE="icon.icns"
APP_ICON_NAME=""
if [ -n "$ICON_DOC_SRC" ] && xcrun --find actool >/dev/null 2>&1; then
  echo "[package] 正在通过 actool 编译 Apple 深浅色自适应图标: $ICON_DOC_SRC"
  if compile_icon_doc "$ICON_DOC_SRC" "$APP/Contents/Resources"; then
    APP_ICON_NAME="AppIcon"
    APP_ICON_FILE="AppIcon.icns"
    echo "[package] 已生成 Assets.car 与 AppIcon.icns（原生支持 macOS 浅色 / 深色 / Liquid Glass）。"
  else
    echo "[package] 警告: actool 编译 .icon 失败，回退至静态 icon.icns。" >&2
  fi
fi

if [ -z "$APP_ICON_NAME" ]; then
  if [ -n "$ICNS_SRC" ]; then
    cp "$ICNS_SRC" "$APP/Contents/Resources/icon.icns"
    echo "[package] 已复制 App 图标: $ICNS_SRC"
  elif [ -n "$PNG_FOR_ICNS" ]; then
    echo "[package] 正在通过 sips + iconutil 从 PNG 生成 icon.icns: $PNG_FOR_ICNS"
    generate_icns_from_png "$PNG_FOR_ICNS" "$APP/Contents/Resources/icon.icns"
  fi
fi

echo "[package] 3/4 写入 Info.plist 与 Credits.html..."
python3 - "$APP/Contents/Info.plist" "$APP/Contents/Resources/Credits.html" \
  "$BRAND_NAME" "$BRAND_BUNDLE_ID" "$BRAND_VERSION" "$BRAND_ABOUT" \
  "$APP_ICON_FILE" "$APP_ICON_NAME" << 'PY'
import html
import os
import sys
from xml.sax.saxutils import escape as xml_escape

plist_path, credits_path, brand_name, bundle_id, version, about, icon_file, icon_name = sys.argv[1:9]

copyright_entry = ""
if about.strip():
    copyright_entry = (
        "  <key>NSHumanReadableCopyright</key>\n"
        f"  <string>{xml_escape(about)}</string>\n"
    )

icon_name_entry = ""
if icon_name.strip():
    icon_name_entry = (
        "  <key>CFBundleIconName</key>\n"
        f"  <string>{xml_escape(icon_name)}</string>\n"
    )

plist_content = f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>zh_CN</string>
  <key>CFBundleDisplayName</key>
  <string>{xml_escape(brand_name)}</string>
  <key>CFBundleExecutable</key>
  <string>saki_launcher</string>
  <key>CFBundleIconFile</key>
  <string>{xml_escape(icon_file)}</string>
{icon_name_entry}  <key>CFBundleIdentifier</key>
  <string>{xml_escape(bundle_id)}</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>{xml_escape(brand_name)}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>{xml_escape(version)}</string>
  <key>CFBundleVersion</key>
  <string>1</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSDocumentsFolderUsageDescription</key>
  <string>SakiEngine2 需要访问您打开的游戏工程目录及其中的剧本与资源文件。</string>
  <key>NSDesktopFolderUsageDescription</key>
  <string>SakiEngine2 需要访问您位于桌面的游戏工程目录及其中的剧本与资源文件。</string>
  <key>NSDownloadsFolderUsageDescription</key>
  <string>SakiEngine2 需要访问您位于下载目录的游戏工程与资源文件。</string>
{copyright_entry}</dict>
</plist>
"""

with open(plist_path, "w", encoding="utf-8") as f:
    f.write(plist_content)

if about.strip():
    credits_html = f"""<!DOCTYPE html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8">
  <style>
    body {{
      font-family: -apple-system, BlinkMacSystemFont, "Helvetica Neue", sans-serif;
      font-size: 11px;
      text-align: center;
      color: #666666;
      margin: 4px 0;
    }}
  </style>
</head>
<body>
  <p>{html.escape(about)}</p>
</body>
</html>
"""
    with open(credits_path, "w", encoding="utf-8") as f:
        f.write(credits_html)
elif os.path.exists(credits_path):
    os.remove(credits_path)
PY

find "$APP" -name '.DS_Store' -delete

echo "[package] 4/4 Ad-hoc 签名 ${BRAND_NAME}.app..."
codesign --force --deep --sign - "$APP"
LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
if [ -x "$LSREGISTER" ]; then
  "$LSREGISTER" -f "$APP" >/dev/null 2>&1 || true
fi
echo "[package] 完成: $APP"
ls -lh "$APP/Contents/MacOS/"
