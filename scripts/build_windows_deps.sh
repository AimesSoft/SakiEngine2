#!/usr/bin/env bash
set -euo pipefail

# 在 macOS / Linux 上使用 MinGW-w64 (x86_64-w64-mingw32-gcc) 交叉编译 liberika 所需的
# Windows x86_64 静态原生依赖（zlib + dav1d + FFmpeg 8.1.2 LGPL，开启 d3d11va / dxva2 硬件解码）。
# 所有构建产物均输出到 SakiEngine2/.cross_deps/，不修改 liberika 仓库本身。

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# 可通过 LIBERIKA_THIRD_PARTY_SRC 或 LIBERIKA_SRC 指定 liberika/third_party/src 源码目录；
# 未指定时默认回退到同级仓库 $ROOT/../liberika/third_party/src。
LIBERIKA_SRC="${LIBERIKA_THIRD_PARTY_SRC:-${LIBERIKA_SRC:-$ROOT/../liberika/third_party/src}}"
if [ -d "$LIBERIKA_SRC" ]; then
  LIBERIKA_SRC="$(cd "$LIBERIKA_SRC" && pwd)"
fi

TARGET="x86_64-pc-windows-gnu"
CROSS_PREFIX="x86_64-w64-mingw32-"
BUILD_ROOT="$ROOT/.cross_deps/build/$TARGET"
DIST_ROOT="$ROOT/.cross_deps/dist/$TARGET"

ZLIB_SRC="$LIBERIKA_SRC/zlib-1.3.2"
DAV1D_SRC="$LIBERIKA_SRC/dav1d-1.5.1"
FFMPEG_SRC="$LIBERIKA_SRC/FFmpeg-n8.1.2"

ZLIB_DIST="$DIST_ROOT/zlib"
DAV1D_DIST="$DIST_ROOT/dav1d"
FFMPEG_DIST="$DIST_ROOT/ffmpeg"

JOBS="${JOBS:-$(sysctl -n hw.ncpu 2>/dev/null || nproc 2>/dev/null || echo 8)}"

for tool in "${CROSS_PREFIX}gcc" "${CROSS_PREFIX}g++" "${CROSS_PREFIX}ar" "${CROSS_PREFIX}ranlib" "${CROSS_PREFIX}windres" cmake meson ninja nasm pkg-config make; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "[cross-deps] 错误: 缺少交叉编译工具 \`$tool\`，请先安装（macOS: brew install mingw-w64 meson ninja cmake nasm pkg-config）。" >&2
    exit 1
  fi
done

for src_dir in "$ZLIB_SRC" "$DAV1D_SRC" "$FFMPEG_SRC"; do
  if [ ! -d "$src_dir" ]; then
    echo "[cross-deps] 错误: 未找到源码目录: $src_dir（请通过 LIBERIKA_SRC 或 LIBERIKA_THIRD_PARTY_SRC 指向 liberika/third_party/src）" >&2
    exit 1
  fi
done

mkdir -p "$BUILD_ROOT" "$DIST_ROOT"

# ─── 1. zlib 1.3.2 ──────────────────────────────────────────────────────────
if [ -f "$ZLIB_DIST/lib/libzlib.a" ] && [ -f "$ZLIB_DIST/lib/libz.a" ] && [ -f "$ZLIB_DIST/include/zlib.h" ]; then
  echo "[cross-deps] 1/3 复用已构建的 Windows zlib -> $ZLIB_DIST"
else
  echo "[cross-deps] 1/3 交叉编译 Windows x64 zlib 1.3.2..."
  rm -rf "$BUILD_ROOT/zlib" "$ZLIB_DIST"
  cmake -S "$ZLIB_SRC" -B "$BUILD_ROOT/zlib" \
    -G Ninja \
    -DCMAKE_SYSTEM_NAME=Windows \
    -DCMAKE_C_COMPILER="${CROSS_PREFIX}gcc" \
    -DCMAKE_RC_COMPILER="${CROSS_PREFIX}windres" \
    -DCMAKE_AR="$(command -v "${CROSS_PREFIX}ar")" \
    -DCMAKE_RANLIB="$(command -v "${CROSS_PREFIX}ranlib")" \
    -DCMAKE_BUILD_TYPE=Release \
    -DBUILD_SHARED_LIBS=OFF \
    -DZLIB_BUILD_EXAMPLES=OFF \
    -DCMAKE_INSTALL_PREFIX="$ZLIB_DIST"
  cmake --build "$BUILD_ROOT/zlib" -j "$JOBS"
  cmake --install "$BUILD_ROOT/zlib"

  # 统一补齐 libz.a 与 libzlib.a（清理 libz.dll.a 避免误动态链接 libz.dll）
  rm -f "$ZLIB_DIST/lib/libz.dll.a" "$ZLIB_DIST/bin/libz.dll"
  for cand in "$ZLIB_DIST/lib/libzs.a" "$ZLIB_DIST/lib/libzlibstatic.a" "$ZLIB_DIST/lib/libz.a"; do
    if [ -f "$cand" ]; then
      cp "$cand" "$ZLIB_DIST/lib/libz.a" 2>/dev/null || true
      cp "$cand" "$ZLIB_DIST/lib/libzlib.a" 2>/dev/null || true
      break
    fi
  done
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

# ─── 2. dav1d 1.5.1 ─────────────────────────────────────────────────────────
if [ -f "$DAV1D_DIST/lib/libdav1d.a" ] && [ -f "$DAV1D_DIST/include/dav1d/dav1d.h" ]; then
  echo "[cross-deps] 2/3 复用已构建的 Windows dav1d -> $DAV1D_DIST"
else
  echo "[cross-deps] 2/3 交叉编译 Windows x64 dav1d 1.5.1..."
  rm -rf "$BUILD_ROOT/dav1d" "$DAV1D_DIST"
  CROSS_INI="$BUILD_ROOT/mingw64-meson.ini"
  cat > "$CROSS_INI" << EOF
[binaries]
c = '$(command -v "${CROSS_PREFIX}gcc")'
cpp = '$(command -v "${CROSS_PREFIX}g++")'
ar = '$(command -v "${CROSS_PREFIX}ar")'
strip = '$(command -v "${CROSS_PREFIX}strip")'
windres = '$(command -v "${CROSS_PREFIX}windres")'
nasm = '$(command -v nasm)'

[host_machine]
system = 'windows'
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
    -Denable_tools=false \
    -Denable_examples=false \
    -Denable_tests=false \
    -Denable_docs=false \
    -Dlogging=true
  ninja -C "$BUILD_ROOT/dav1d" -j "$JOBS"
  ninja -C "$BUILD_ROOT/dav1d" install
fi

# ─── 3. FFmpeg 8.1.2 (LGPL + d3d11va + dxva2 + libdav1d + zlib) ─────────────
if [ -f "$FFMPEG_DIST/lib/libavformat.a" ] && [ -f "$FFMPEG_DIST/lib/libavcodec.a" ] && [ -f "$FFMPEG_DIST/include/libavformat/avformat.h" ]; then
  echo "[cross-deps] 3/3 复用已构建的 Windows FFmpeg 8.1.2 -> $FFMPEG_DIST"
else
  echo "[cross-deps] 3/3 交叉编译 Windows x64 FFmpeg 8.1.2 (d3d11va/dxva2/dav1d/zlib)..."
  rm -rf "$BUILD_ROOT/ffmpeg" "$FFMPEG_DIST"
  mkdir -p "$BUILD_ROOT/ffmpeg"

  PKG_SHIM="$BUILD_ROOT/mingw64-pkg-config"
  cat > "$PKG_SHIM" << EOF
#!/usr/bin/env bash
export PKG_CONFIG_LIBDIR="$DAV1D_DIST/lib/pkgconfig:$ZLIB_DIST/lib/pkgconfig"
export PKG_CONFIG_PATH=""
exec pkg-config --static "\$@"
EOF
  chmod +x "$PKG_SHIM"

  (
    cd "$BUILD_ROOT/ffmpeg"
    "$FFMPEG_SRC/configure" \
      --prefix="$FFMPEG_DIST" \
      --enable-cross-compile \
      --cross-prefix="$CROSS_PREFIX" \
      --arch=x86_64 \
      --target-os=mingw32 \
      --pkg-config="$PKG_SHIM" \
      --x86asmexe="$(command -v nasm)" \
      --extra-cflags="-I$ZLIB_DIST/include -I$DAV1D_DIST/include" \
      --extra-ldflags="-L$ZLIB_DIST/lib -L$DAV1D_DIST/lib" \
      --disable-gpl \
      --enable-version3 \
      --enable-static \
      --disable-shared \
      --disable-programs \
      --disable-doc \
      --disable-debug \
      --disable-network \
      --disable-autodetect \
      --enable-d3d11va \
      --enable-dxva2 \
      --enable-zlib \
      --enable-libdav1d \
      --enable-decoder=libdav1d \
      --enable-protocol=file \
      --enable-demuxer=asf,mov,matroska,mpegts,mpegps,mpegvideo,avi,flv,h264,hevc,av1,ivf,mp3,aac,flac,wav,ogg,ac3,eac3,dts,truehd,mlp,mjpeg,vc1,ass,srt,webvtt \
      --enable-parser=hevc,h264,av1,vp9,aac,ac3,dca,mlp,opus,vorbis,flac,mpegaudio,mpegvideo,mpeg4video,mjpeg,vc1,dvdsub,dvbsub \
      --enable-decoder=wmv1,wmv2,wmv3,vc1,wmav1,wmav2,wmapro,wmalossless,hevc,h264,av1,vp8,vp9,mpeg1video,mpeg2video,mpeg4,mjpeg,flv,theora,aac,ac3,eac3,dca,truehd,mlp,opus,vorbis,flac,mp3,pcm_s16le,pcm_s24le,pcm_s32le,ass,srt,webvtt,pgssub,dvdsub,dvbsub \
      --enable-encoder=gif \
      --enable-muxer=gif
    make -j"$JOBS"
    make install
  )
fi

echo "[cross-deps] Windows x64 原生依赖全部就绪: $DIST_ROOT"
ls -lh "$FFMPEG_DIST/lib/"*.a "$DAV1D_DIST/lib/"*.a "$ZLIB_DIST/lib/"*.a
