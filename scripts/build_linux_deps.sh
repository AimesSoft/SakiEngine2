#!/usr/bin/env bash
set -euo pipefail

# 在 macOS 上使用 zig cc (GLIBC 2.35, 兼容 Ubuntu 22.04+ / Steam Deck / Debian 12+ / Arch / Fedora)
# 交叉编译 liberika 与 SakiEngine2 所需的 Linux x86_64 静态原生依赖与最小 sysroot：
# - 最小 Ubuntu 22.04 (Jammy) 运行库 sysroot + Khronos Vulkan 1.4 头文件（libpulse/alsa/fontconfig/vulkan/libva/libdrm）
# - 静态 PIC 库：zlib 1.3.2 + dav1d 1.5.1 + FFmpeg 8.1.2 LGPL（开启 vaapi / libdrm / vulkan / libdav1d / zlib）
# 所有构建产物均输出到 SakiEngine2/.cross_deps/，不修改 liberika 仓库本身。

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# 可通过 LIBERIKA_THIRD_PARTY_SRC 或 LIBERIKA_SRC 指定 liberika/third_party/src 源码目录；
# 未指定时默认回退到同级仓库 $ROOT/../liberika/third_party/src。
LIBERIKA_SRC="${LIBERIKA_THIRD_PARTY_SRC:-${LIBERIKA_SRC:-$ROOT/../liberika/third_party/src}}"
if [ -d "$LIBERIKA_SRC" ]; then
  LIBERIKA_SRC="$(cd "$LIBERIKA_SRC" && pwd)"
fi

TARGET="x86_64-unknown-linux-gnu"
GLIBC_VER="${LINUX_GLIBC_VERSION:-2.35}"
ZIG_TARGET="x86_64-linux-gnu.${GLIBC_VER}"

BUILD_ROOT="$ROOT/.cross_deps/build/$TARGET"
DIST_ROOT="$ROOT/.cross_deps/dist/$TARGET"
SYSROOT="$ROOT/.cross_deps/sysroot/$TARGET"
TOOL_BIN="$BUILD_ROOT/bin"

ZLIB_SRC="$LIBERIKA_SRC/zlib-1.3.2"
DAV1D_SRC="$LIBERIKA_SRC/dav1d-1.5.1"
FFMPEG_SRC="$LIBERIKA_SRC/FFmpeg-n8.1.2"

ZLIB_DIST="$DIST_ROOT/zlib"
DAV1D_DIST="$DIST_ROOT/dav1d"
FFMPEG_DIST="$DIST_ROOT/ffmpeg"

JOBS="${JOBS:-$(sysctl -n hw.ncpu 2>/dev/null || nproc 2>/dev/null || echo 8)}"

for tool in zig cmake meson ninja nasm pkg-config make curl python3 ar tar zstd; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "[cross-deps-linux] 错误: 缺少交叉编译工具 \`$tool\`，请先安装（macOS: brew install zig meson ninja cmake nasm pkg-config zstd）。" >&2
    exit 1
  fi
done

for src_dir in "$ZLIB_SRC" "$DAV1D_SRC" "$FFMPEG_SRC"; do
  if [ ! -d "$src_dir" ]; then
    echo "[cross-deps-linux] 错误: 未找到源码目录: $src_dir（请通过 LIBERIKA_SRC 或 LIBERIKA_THIRD_PARTY_SRC 指向 liberika/third_party/src）" >&2
    exit 1
  fi
done

LLVM_BIN=""
for cand in /opt/homebrew/opt/llvm/bin /usr/local/opt/llvm/bin /usr/bin; do
  if [ -x "$cand/llvm-nm" ] && [ -x "$cand/llvm-strip" ]; then
    LLVM_BIN="$cand"
    break
  fi
done

mkdir -p "$BUILD_ROOT" "$DIST_ROOT" "$SYSROOT" "$TOOL_BIN"

# ─── 0. 生成无空格的 zig 交叉编译包装脚本（供 CMake / Meson / FFmpeg configure 调用） ───
cat > "$TOOL_BIN/x86_64-linux-gnu-cc" << EOF
#!/usr/bin/env bash
exec zig cc -target ${ZIG_TARGET} -fPIC "\$@"
EOF
cat > "$TOOL_BIN/x86_64-linux-gnu-cxx" << EOF
#!/usr/bin/env bash
exec zig c++ -target ${ZIG_TARGET} -fPIC "\$@"
EOF
cat > "$TOOL_BIN/x86_64-linux-gnu-ar" << EOF
#!/usr/bin/env bash
exec zig ar "\$@"
EOF
cat > "$TOOL_BIN/x86_64-linux-gnu-ranlib" << EOF
#!/usr/bin/env bash
exec zig ranlib "\$@"
EOF
if [ -n "$LLVM_BIN" ]; then
  cat > "$TOOL_BIN/x86_64-linux-gnu-nm" << EOF
#!/usr/bin/env bash
exec "$LLVM_BIN/llvm-nm" "\$@"
EOF
  cat > "$TOOL_BIN/x86_64-linux-gnu-strip" << EOF
#!/usr/bin/env bash
exec "$LLVM_BIN/llvm-strip" "\$@"
EOF
else
  cat > "$TOOL_BIN/x86_64-linux-gnu-nm" << 'EOF'
#!/usr/bin/env bash
exec nm "$@"
EOF
  cat > "$TOOL_BIN/x86_64-linux-gnu-strip" << 'EOF'
#!/usr/bin/env bash
exec zig objcopy --strip-unneeded "$@"
EOF
fi
chmod +x "$TOOL_BIN/"x86_64-linux-gnu-*

# ─── 1. 准备最小 Linux x86_64 Sysroot（Ubuntu 22.04 Jammy .deb + Khronos Vulkan 1.4 头文件） ───
SYSROOT_STAMP="$SYSROOT/.ready-jammy-vk14-v1"
if [ -f "$SYSROOT_STAMP" ]; then
  echo "[cross-deps-linux] 1/4 复用已准备的 Linux x64 sysroot -> $SYSROOT"
else
  echo "[cross-deps-linux] 1/4 拉取并解包最小 Ubuntu 22.04 sysroot 与 Khronos Vulkan 1.4 头文件..."
  rm -rf "$SYSROOT"
  mkdir -p "$SYSROOT" "$BUILD_ROOT/deb_cache"

  python3 - "$SYSROOT" "$BUILD_ROOT/deb_cache" << 'PY'
import gzip
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request

sysroot = os.path.abspath(sys.argv[1])
deb_cache = os.path.abspath(sys.argv[2])

mirrors = []
if os.environ.get("UBUNTU_MIRROR"):
    mirrors.append(os.environ["UBUNTU_MIRROR"].rstrip("/"))
mirrors.extend([
    "http://archive.ubuntu.com/ubuntu",
    "https://mirrors.aliyun.com/ubuntu",
    "https://mirrors.tuna.tsinghua.edu.cn/ubuntu",
])

# 仅拉取引擎动态链接的 7 个 Linux 系统库对应包（均来自 Ubuntu 22.04 Jammy，GLIBC <= 2.35）
wanted_packages = [
    "libpulse0",
    "libpulse-dev",
    "libasound2",
    "libasound2-dev",
    "libfontconfig1",
    "libfontconfig-dev",
    "libva2",
    "libva-drm2",
    "libva-dev",
    "libdrm2",
    "libdrm-dev",
    "libvulkan1",
]

def download_file(urls, dst):
    if os.path.isfile(dst) and os.path.getsize(dst) > 0:
        return
    last_err = None
    for url in urls:
        tmp = dst + ".part"
        try:
            subprocess.run(
                ["curl", "-fL", "--retry", "2", "--connect-timeout", "8", "--max-time", "90", "-sS", "-o", tmp, url],
                check=True,
            )
            os.replace(tmp, dst)
            return
        except Exception as e:
            last_err = e
            if os.path.exists(tmp):
                os.remove(tmp)
    raise RuntimeError(f"下载失败 {urls}: {last_err}")

# 读取 jammy/main 与 jammy-updates/main 的 Packages.gz 索引
pkg_map = {}
for suite in ["jammy", "jammy-updates"]:
    for comp in ["main", "universe"]:
        idx_name = f"Packages_{suite}_{comp}.gz"
        idx_path = os.path.join(deb_cache, idx_name)
        urls = [f"{m}/dists/{suite}/{comp}/binary-amd64/Packages.gz" for m in mirrors]
        download_file(urls, idx_path)
        with gzip.open(idx_path, "rt", encoding="utf-8", errors="replace") as f:
            cur_pkg = None
            cur_file = None
            for line in f:
                if line == "\n":
                    if cur_pkg in wanted_packages and cur_file:
                        pkg_map[cur_pkg] = cur_file
                    cur_pkg = None
                    cur_file = None
                elif line.startswith("Package: "):
                    cur_pkg = line[9:].strip()
                elif line.startswith("Filename: "):
                    cur_file = line[10:].strip()
            if cur_pkg in wanted_packages and cur_file:
                pkg_map[cur_pkg] = cur_file

missing = [p for p in wanted_packages if p not in pkg_map]
if missing:
    raise RuntimeError(f"在 Ubuntu 22.04 索引中未找到包: {missing}")

def extract_deb(deb_path, dest_root):
    with tempfile.TemporaryDirectory() as td:
        subprocess.run(["ar", "x", deb_path], cwd=td, check=True)
        data_tar = None
        for name in os.listdir(td):
            if name.startswith("data.tar"):
                data_tar = os.path.join(td, name)
                break
        if not data_tar:
            raise RuntimeError(f"{deb_path} 中未找到 data.tar.*")
        if data_tar.endswith(".zst"):
            # 用 zstd 解压再交给 tar，兼容 macOS bsdtar
            p1 = subprocess.Popen(["zstd", "-dc", data_tar], stdout=subprocess.PIPE)
            p2 = subprocess.Popen(["tar", "-xf", "-", "-C", dest_root], stdin=p1.stdout)
            p1.stdout.close()
            if p2.wait() != 0 or p1.wait() != 0:
                raise RuntimeError(f"解包 {data_tar} 失败")
        elif data_tar.endswith(".xz"):
            p1 = subprocess.Popen(["xz", "-dc", data_tar], stdout=subprocess.PIPE)
            p2 = subprocess.Popen(["tar", "-xf", "-", "-C", dest_root], stdin=p1.stdout)
            p1.stdout.close()
            if p2.wait() != 0 or p1.wait() != 0:
                raise RuntimeError(f"解包 {data_tar} 失败")
        else:
            subprocess.run(["tar", "-xf", data_tar, "-C", dest_root], check=True)

for pkg in wanted_packages:
    rel_url = pkg_map[pkg]
    deb_name = os.path.basename(rel_url)
    deb_path = os.path.join(deb_cache, deb_name)
    urls = [f"{m}/{rel_url}" for m in mirrors]
    print(f"  -> {pkg} ({deb_name})", flush=True)
    download_file(urls, deb_path)
    extract_deb(deb_path, sysroot)

# 拉取 Khronos Vulkan-Headers v1.4.304（纯头文件，满足 FFmpeg 8.1.2 VK_HEADER_VERSION >= 277 要求）
vk_ver = "1.4.304"
vk_tgz = os.path.join(deb_cache, f"Vulkan-Headers-{vk_ver}.tar.gz")
print(f"  -> Vulkan-Headers v{vk_ver}", flush=True)
download_file(
    [f"https://github.com/KhronosGroup/Vulkan-Headers/archive/refs/tags/v{vk_ver}.tar.gz"],
    vk_tgz,
)
with tempfile.TemporaryDirectory() as td:
    subprocess.run(["tar", "-xzf", vk_tgz, "-C", td], check=True)
    src_inc = os.path.join(td, f"Vulkan-Headers-{vk_ver}", "include")
    dst_inc = os.path.join(sysroot, "usr", "include")
    os.makedirs(dst_inc, exist_ok=True)
    for sub in ["vulkan", "vk_video"]:
        sp = os.path.join(src_inc, sub)
        dp = os.path.join(dst_inc, sub)
        if os.path.isdir(sp):
            if os.path.exists(dp):
                shutil.rmtree(dp)
            shutil.copytree(sp, dp)

# 合并 /lib -> /usr/lib 并把所有绝对符号链接改写为 sysroot 内相对路径
lib_dir = os.path.join(sysroot, "usr", "lib", "x86_64-linux-gnu")
os.makedirs(lib_dir, exist_ok=True)
top_lib = os.path.join(sysroot, "lib", "x86_64-linux-gnu")
if os.path.isdir(top_lib):
    for entry in os.listdir(top_lib):
        sp = os.path.join(top_lib, entry)
        dp = os.path.join(lib_dir, entry)
        if not os.path.lexists(dp):
            shutil.copy2(sp, dp, follow_symlinks=False)

for root_dir, dirs, files in os.walk(sysroot):
    for name in list(files) + list(dirs):
        full = os.path.join(root_dir, name)
        if os.path.islink(full):
            target = os.readlink(full)
            if os.path.isabs(target):
                # 例如 /lib/x86_64-linux-gnu/libasound.so.2 -> 映射到 sysroot 内相对路径
                cand = os.path.join(sysroot, target.lstrip("/"))
                if not os.path.lexists(cand) and target.startswith("/lib/"):
                    cand = os.path.join(sysroot, "usr", target.lstrip("/"))
                rel_target = os.path.relpath(cand, os.path.dirname(full))
                os.unlink(full)
                os.symlink(rel_target, full)

# 补齐无版本号的 .so 链接（如 libvulkan.so -> libvulkan.so.1）
for base in ["libvulkan", "libpulse", "libasound", "libfontconfig", "libva", "libva-drm", "libdrm"]:
    plain = os.path.join(lib_dir, f"{base}.so")
    if not os.path.lexists(plain):
        cands = sorted(
            f for f in os.listdir(lib_dir)
            if f.startswith(f"{base}.so.")
        )
        if cands:
            os.symlink(cands[0], plain)

# 写入干净的重定位 pkg-config (.pc) 文件（仅声明动态链接所需的头/库，不牵连无关静态私有依赖）
pc_dir = os.path.join(lib_dir, "pkgconfig")
os.makedirs(pc_dir, exist_ok=True)
usr_prefix = os.path.join(sysroot, "usr")

pc_files = {
    "libpulse.pc": f"""prefix={usr_prefix}
libdir={lib_dir}
includedir=${{prefix}}/include

Name: libpulse
Description: PulseAudio Client Interface
Version: 15.99.1
Libs: -L${{libdir}} -lpulse
Cflags: -I${{includedir}}
""",
    "alsa.pc": f"""prefix={usr_prefix}
libdir={lib_dir}
includedir=${{prefix}}/include

Name: alsa
Description: Advanced Linux Sound Architecture (ALSA)
Version: 1.2.6.1
Libs: -L${{libdir}} -lasound
Cflags: -I${{includedir}}
""",
    "fontconfig.pc": f"""prefix={usr_prefix}
libdir={lib_dir}
includedir=${{prefix}}/include

Name: Fontconfig
Description: Font configuration and customization library
Version: 2.13.1
Libs: -L${{libdir}} -lfontconfig
Cflags: -I${{includedir}}
""",
    "vulkan.pc": f"""prefix={usr_prefix}
libdir={lib_dir}
includedir=${{prefix}}/include

Name: vulkan
Description: Vulkan Loader
Version: {vk_ver}
Libs: -L${{libdir}} -lvulkan
Cflags: -I${{includedir}}
""",
    "libva.pc": f"""prefix={usr_prefix}
libdir={lib_dir}
includedir=${{prefix}}/include

Name: libva
Description: Userspace Video Acceleration (VA) interface
Version: 1.14.0
Libs: -L${{libdir}} -lva
Cflags: -I${{includedir}}
""",
    "libva-drm.pc": f"""prefix={usr_prefix}
libdir={lib_dir}
includedir=${{prefix}}/include

Name: libva-drm
Description: Userspace Video Acceleration (VA) DRM interface
Version: 1.14.0
Requires: libva
Libs: -L${{libdir}} -lva-drm
Cflags: -I${{includedir}}
""",
    "libdrm.pc": f"""prefix={usr_prefix}
libdir={lib_dir}
includedir=${{prefix}}/include

Name: libdrm
Description: Userspace interface to kernel DRM services
Version: 2.4.113
Libs: -L${{libdir}} -ldrm
Cflags: -I${{includedir}} -I${{includedir}}/libdrm
""",
}

for fname, content in pc_files.items():
    with open(os.path.join(pc_dir, fname), "w", encoding="utf-8") as f:
        f.write(content)

print(f"[cross-deps-linux] sysroot 准备完成: {sysroot}")
PY
  touch "$SYSROOT_STAMP"
fi

SYSROOT_INC="$SYSROOT/usr/include"
SYSROOT_LIB="$SYSROOT/usr/lib/x86_64-linux-gnu"
SYSROOT_PC="$SYSROOT_LIB/pkgconfig"

# ─── 2. zlib 1.3.2 (静态 PIC) ────────────────────────────────────────────────
if [ -f "$ZLIB_DIST/lib/libz.a" ] && [ -f "$ZLIB_DIST/include/zlib.h" ]; then
  echo "[cross-deps-linux] 2/4 复用已构建的 Linux zlib -> $ZLIB_DIST"
else
  echo "[cross-deps-linux] 2/4 交叉编译 Linux x64 zlib 1.3.2 ($ZIG_TARGET)..."
  rm -rf "$BUILD_ROOT/zlib" "$ZLIB_DIST"
  cmake -S "$ZLIB_SRC" -B "$BUILD_ROOT/zlib" \
    -G Ninja \
    -DCMAKE_SYSTEM_NAME=Linux \
    -DCMAKE_SYSTEM_PROCESSOR=x86_64 \
    -DCMAKE_C_COMPILER="$TOOL_BIN/x86_64-linux-gnu-cc" \
    -DCMAKE_AR="$TOOL_BIN/x86_64-linux-gnu-ar" \
    -DCMAKE_RANLIB="$TOOL_BIN/x86_64-linux-gnu-ranlib" \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
    -DBUILD_SHARED_LIBS=OFF \
    -DZLIB_BUILD_SHARED=OFF \
    -DZLIB_BUILD_STATIC=ON \
    -DZLIB_BUILD_TESTING=OFF \
    -DCMAKE_INSTALL_PREFIX="$ZLIB_DIST"
  cmake --build "$BUILD_ROOT/zlib" -j "$JOBS"
  cmake --install "$BUILD_ROOT/zlib"
  rm -f "$ZLIB_DIST/lib/"libz.so*
  mkdir -p "$ZLIB_DIST/lib/pkgconfig"
  cat > "$ZLIB_DIST/lib/pkgconfig/zlib.pc" << EOF
prefix=$ZLIB_DIST
exec_prefix=\${prefix}
libdir=\${exec_prefix}/lib
includedir=\${prefix}/include

Name: zlib
Description: zlib compression library
Version: 1.3.2
Libs: -L\${libdir} -lz
Cflags: -I\${includedir}
EOF
fi

# ─── 3. dav1d 1.5.1 (静态 PIC) ───────────────────────────────────────────────
if [ -f "$DAV1D_DIST/lib/libdav1d.a" ] && [ -f "$DAV1D_DIST/include/dav1d/dav1d.h" ]; then
  echo "[cross-deps-linux] 3/4 复用已构建的 Linux dav1d -> $DAV1D_DIST"
else
  echo "[cross-deps-linux] 3/4 交叉编译 Linux x64 dav1d 1.5.1 ($ZIG_TARGET)..."
  rm -rf "$BUILD_ROOT/dav1d" "$DAV1D_DIST"
  CROSS_INI="$BUILD_ROOT/linux-x64-meson.ini"
  cat > "$CROSS_INI" << EOF
[binaries]
c = '$TOOL_BIN/x86_64-linux-gnu-cc'
cpp = '$TOOL_BIN/x86_64-linux-gnu-cxx'
ar = '$TOOL_BIN/x86_64-linux-gnu-ar'
strip = '$TOOL_BIN/x86_64-linux-gnu-strip'
nasm = '$(command -v nasm)'

[host_machine]
system = 'linux'
cpu_family = 'x86_64'
cpu = 'x86_64'
endian = 'little'
EOF
  meson setup "$BUILD_ROOT/dav1d" "$DAV1D_SRC" \
    --cross-file "$CROSS_INI" \
    --prefix="$DAV1D_DIST" \
    --libdir=lib \
    --buildtype=release \
    --default-library=static \
    -Db_staticpic=true \
    -Denable_tools=false \
    -Denable_examples=false \
    -Denable_tests=false \
    -Denable_docs=false \
    -Dlogging=true
  ninja -C "$BUILD_ROOT/dav1d" -j "$JOBS"
  ninja -C "$BUILD_ROOT/dav1d" install
fi

# ─── 4. FFmpeg 8.1.2 (LGPL 静态 PIC + vaapi + libdrm + vulkan + libdav1d + zlib) ───
if [ -f "$FFMPEG_DIST/lib/libavformat.a" ] && [ -f "$FFMPEG_DIST/lib/libavcodec.a" ] && [ -f "$FFMPEG_DIST/include/libavformat/avformat.h" ]; then
  echo "[cross-deps-linux] 4/4 复用已构建的 Linux FFmpeg 8.1.2 -> $FFMPEG_DIST"
else
  echo "[cross-deps-linux] 4/4 交叉编译 Linux x64 FFmpeg 8.1.2 (vaapi/drm/vulkan/dav1d/zlib)..."
  rm -rf "$BUILD_ROOT/ffmpeg" "$FFMPEG_DIST"
  mkdir -p "$BUILD_ROOT/ffmpeg"

  PKG_SHIM="$BUILD_ROOT/linux-x64-pkg-config"
  cat > "$PKG_SHIM" << EOF
#!/usr/bin/env bash
export PKG_CONFIG_LIBDIR="$DAV1D_DIST/lib/pkgconfig:$ZLIB_DIST/lib/pkgconfig:$SYSROOT_PC"
export PKG_CONFIG_PATH=""
exec pkg-config "\$@"
EOF
  chmod +x "$PKG_SHIM"

  (
    cd "$BUILD_ROOT/ffmpeg"
    "$FFMPEG_SRC/configure" \
      --prefix="$FFMPEG_DIST" \
      --enable-cross-compile \
      --arch=x86_64 \
      --target-os=linux \
      --cc="$TOOL_BIN/x86_64-linux-gnu-cc" \
      --cxx="$TOOL_BIN/x86_64-linux-gnu-cxx" \
      --ar="$TOOL_BIN/x86_64-linux-gnu-ar" \
      --ranlib="$TOOL_BIN/x86_64-linux-gnu-ranlib" \
      --nm="$TOOL_BIN/x86_64-linux-gnu-nm" \
      --strip="$TOOL_BIN/x86_64-linux-gnu-strip" \
      --pkg-config="$PKG_SHIM" \
      --x86asmexe="$(command -v nasm)" \
      --extra-cflags="-fPIC -I$ZLIB_DIST/include -I$DAV1D_DIST/include -I$SYSROOT_INC -I$SYSROOT_INC/libdrm" \
      --extra-ldflags="-L$ZLIB_DIST/lib -L$DAV1D_DIST/lib -L$SYSROOT_LIB -Wl,--allow-shlib-undefined" \
      --enable-pic \
      --disable-gpl \
      --enable-version3 \
      --enable-static \
      --disable-shared \
      --disable-programs \
      --disable-doc \
      --disable-debug \
      --disable-network \
      --disable-autodetect \
      --enable-vaapi \
      --enable-libdrm \
      --enable-vulkan \
      --enable-zlib \
      --enable-libdav1d \
      --enable-decoder=libdav1d \
      --enable-hwaccel=h264_vaapi,hevc_vaapi,vp8_vaapi,vp9_vaapi,av1_vaapi,mpeg2_vaapi,mjpeg_vaapi \
      --enable-protocol=file \
      --enable-demuxer=asf,mov,matroska,mpegts,mpegps,mpegvideo,avi,flv,h264,hevc,av1,ivf,mp3,aac,flac,wav,ogg,ac3,eac3,dts,truehd,mlp,mjpeg,vc1,ass,srt,webvtt \
      --enable-parser=hevc,h264,av1,vp9,aac,ac3,dca,mlp,opus,vorbis,flac,mpegaudio,mpegvideo,mpeg4video,mjpeg,vc1,dvdsub,dvbsub \
      --enable-decoder=wmv1,wmv2,wmv3,vc1,wmav1,wmav2,wmapro,wmalossless,hevc,h264,av1,vp8,vp9,mpeg1video,mpeg2video,mpeg4,mjpeg,flv,theora,aac,ac3,eac3,dca,truehd,mlp,opus,vorbis,flac,mp3,pcm_s16le,pcm_s24le,pcm_s32le,ass,srt,webvtt,pgssub,dvdsub,dvbsub \
      --enable-encoder=gif \
      --enable-muxer=gif
    # glibc >= 2.32 已移除 <sys/sysctl.h>，但 zig 合成的 libc stub 仍导出历史兼容符号导致 check_func sysctl 误判为 1；
    # 修正 config.h 与原生 Ubuntu 22.04+ 一致（Linux 走 sysconf / sched_getaffinity）。
    python3 -c '
p = "config.h"
s = open(p, "r", encoding="utf-8").read().replace("#define HAVE_SYSCTL 1", "#define HAVE_SYSCTL 0")
open(p, "w", encoding="utf-8").write(s)
'
    make -j"$JOBS"
    make install
  )
fi

echo "[cross-deps-linux] Linux x64 原生依赖与 sysroot 全部就绪: $DIST_ROOT"

# 自动重定位 .pc 文件中的 .cross_deps 绝对路径（兼容仓库移动或复用历史 .cross_deps 缓存）
python3 - "$ROOT/.cross_deps" "$SYSROOT" "$DIST_ROOT" << 'PY'
import os, re, sys
cross_deps_root = os.path.abspath(sys.argv[1])
roots = sys.argv[2:]
pat = re.compile(r"[^\s=:\"'`]+/\.cross_deps(?=/|$)")
updated = 0
for r in roots:
    if not os.path.isdir(r):
        continue
    for dirpath, _, filenames in os.walk(r):
        for fname in filenames:
            if not fname.endswith(".pc"):
                continue
            p = os.path.join(dirpath, fname)
            try:
                raw = open(p, "r", encoding="utf-8").read()
            except Exception:
                continue
            new = pat.sub(cross_deps_root, raw)
            if new != raw:
                with open(p, "w", encoding="utf-8") as f:
                    f.write(new)
                updated += 1
if updated:
    print(f"[cross-deps-linux] 已自动重定位 {updated} 个 pkg-config (.pc) 文件路径 -> {cross_deps_root}")
PY

ls -lh "$FFMPEG_DIST/lib/"*.a "$DAV1D_DIST/lib/"*.a "$ZLIB_DIST/lib/"*.a
