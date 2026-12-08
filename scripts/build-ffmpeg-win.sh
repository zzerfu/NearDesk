#!/usr/bin/env bash
# 构建 NearDesk 专用的裁剪版 FFmpeg（Windows x64 / LGPL）。
#
# 只保留串流编码链路必需的最小集合：
#   - 输入：rawvideo 解复用 + RGBA 解包
#   - 处理：swscale 缩放 + RGBA -> NV12 转换
#   - 编码：h264_nvenc / h264_amf / h264_qsv / h264_mf
#   - 输出：flv 封装到 pipe
# 其余解码器、封装格式、滤镜、网络协议全部裁掉。
#
# 该脚本在 MSYS2 MINGW64 环境下运行（GitHub Actions 的 windows-latest 或本机 MSYS2）。
# 产物：vendor/ffmpeg/ffmpeg.exe
set -euo pipefail

FFMPEG_VERSION="${FFMPEG_VERSION:-7.1.1}"
ROOT_DIR="${ROOT_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
WORK_DIR="${WORK_DIR:-$ROOT_DIR/build-ffmpeg}"
OUT_DIR="${OUT_DIR:-$ROOT_DIR/vendor/ffmpeg}"
PREFIX="${PREFIX:-$WORK_DIR/prefix}"
# 头文件与 pkg-config 必须装进工具链前缀，configure 才会找到 ffnvcodec / AMF
MINGW_PREFIX="${MINGW_PREFIX:-/mingw64}"

mkdir -p "$WORK_DIR" "$OUT_DIR"

log() { printf '\n=== %s ===\n' "$*"; }

log "环境"
gcc --version | head -1
make --version | head -1 || true
echo "ffmpeg version: $FFMPEG_VERSION"
echo "prefix: $PREFIX"

# ---------------------------------------------------------------- 依赖头文件

log "安装 nv-codec-headers（NVENC 编译期头文件，运行时由驱动提供 DLL）"
if [ ! -d "$WORK_DIR/nv-codec-headers" ]; then
    git clone --depth 1 --branch n12.2.72.0 https://github.com/FFmpeg/nv-codec-headers.git \
        "$WORK_DIR/nv-codec-headers" ||
        git clone --depth 1 https://github.com/FFmpeg/nv-codec-headers.git "$WORK_DIR/nv-codec-headers"
fi
make -C "$WORK_DIR/nv-codec-headers" install PREFIX="$MINGW_PREFIX" >/dev/null
test -f "$MINGW_PREFIX/lib/pkgconfig/ffnvcodec.pc" && echo "ffnvcodec.pc 就绪"

log "安装 AMF 头文件（AMD 编织器编译期头文件，运行时由驱动提供 DLL）"
if [ ! -d "$WORK_DIR/AMF" ]; then
    git clone --depth 1 https://github.com/GPUOpen-LibrariesAndSDKs/AMF.git "$WORK_DIR/AMF"
fi
# FFmpeg 以 "AMF/core/Version.h" 查找，因此目录名必须是 AMF
mkdir -p "$MINGW_PREFIX/include"
rm -rf "$MINGW_PREFIX/include/AMF"
cp -r "$WORK_DIR/AMF/amf/public/include" "$MINGW_PREFIX/include/AMF"
test -f "$MINGW_PREFIX/include/AMF/core/Version.h" && echo "AMF 头文件就绪"

# ---------------------------------------------------------------- 源码

log "获取 FFmpeg $FFMPEG_VERSION"
SRC_DIR="$WORK_DIR/ffmpeg-$FFMPEG_VERSION"
if [ ! -d "$SRC_DIR" ]; then
    TARBALL="$WORK_DIR/ffmpeg-$FFMPEG_VERSION.tar.xz"
    if [ ! -f "$TARBALL" ]; then
        curl -fsSL --retry 3 -o "$TARBALL" \
            "https://ffmpeg.org/releases/ffmpeg-$FFMPEG_VERSION.tar.xz" ||
            curl -fsSL --retry 3 -o "$TARBALL" \
                "https://github.com/FFmpeg/FFmpeg/archive/refs/tags/n$FFMPEG_VERSION.tar.gz"
    fi
    mkdir -p "$SRC_DIR"
    tar -xf "$TARBALL" -C "$SRC_DIR" --strip-components=1
fi
test -x "$SRC_DIR/configure" && echo "源码就绪"

# ---------------------------------------------------------------- 配置

# 硬件编码器按"能编则编"降级：先全量，缺哪个依赖就去掉哪个。
CONFIGURE_BASE=(
    --prefix="$PREFIX"
    --arch=x86_64
    --target-os=mingw32
    --cross-prefix=
    --pkg-config-flags=--static
    --disable-everything
    --disable-doc
    --disable-network
    --disable-avdevice
    --disable-autodetect
    --disable-debug
    --disable-shared
    --enable-static
    --disable-programs
    --enable-ffmpeg
    --enable-protocol=pipe,file
    --enable-demuxer=rawvideo
    --enable-decoder=rawvideo
    --enable-swscale
    --enable-avfilter
    --enable-filter=scale,format,null
    --enable-muxer=flv
    --enable-mediafoundation
    --enable-d3d11va
    --enable-d3d12va
    # MSYS2 把 oneVPL 头文件放在 include/vpl/，而 configure 直接找 mfxvideo.h
    --extra-cflags="-O2 -I$MINGW_PREFIX/include/vpl"
    --extra-ldflags=-static
)

ENCODERS_FULL="h264_nvenc,h264_amf,h264_qsv,h264_mf,h264_d3d12va"
ENCODERS_NO_QSV="h264_nvenc,h264_amf,h264_mf,h264_d3d12va"
ENCODERS_CORE="h264_nvenc,h264_amf,h264_mf"
ENCODERS_NO_AMF="h264_nvenc,h264_mf"
ENCODERS_MF_ONLY="h264_mf"

log "pkg-config 可用依赖"
pkg-config --list-all 2>/dev/null | grep -Ei "vpl|ffnvcodec|amf" || echo "(无匹配)"
pkg-config --libs --static vpl 2>/dev/null || echo "vpl 静态链接信息不可用"

configure_with() {
    local encoders="$1"; shift
    log "configure: encoders=$encoders $*"
    ( cd "$SRC_DIR" && ./configure "${CONFIGURE_BASE[@]}" \
        --enable-encoder="$encoders" "$@" ) > "$WORK_DIR/configure.log" 2>&1
}

if ! configure_with "$ENCODERS_FULL" --enable-ffnvcodec --enable-nvenc --enable-amf --enable-libvpl; then
    log "全量配置失败，回退：去掉 QSV"
    tail -40 "$WORK_DIR/configure.log" || true
    grep -A20 "libvpl" "$SRC_DIR/ffbuild/config.log" 2>/dev/null | head -40 || true
    if ! configure_with "$ENCODERS_NO_QSV" --enable-ffnvcodec --enable-nvenc --enable-amf; then
        log "再次回退：去掉 D3D12 编码器"
        tail -40 "$WORK_DIR/configure.log" || true
        if ! configure_with "$ENCODERS_CORE" --enable-ffnvcodec --enable-nvenc --enable-amf; then
            log "再次回退：去掉 AMF"
            tail -40 "$WORK_DIR/configure.log" || true
            if ! configure_with "$ENCODERS_NO_AMF" --enable-ffnvcodec --enable-nvenc; then
                log "最终回退：仅 MediaFoundation"
                tail -40 "$WORK_DIR/configure.log" || true
                configure_with "$ENCODERS_MF_ONLY"
            fi
        fi
    fi
fi

log "配置摘要"
grep -E "^Enabled (encoders|muxers|demuxers|protocols):" -A2 "$SRC_DIR/ffbuild/config.mak" 2>/dev/null || true
grep -E "^# (Enabled|Disabled) (encoders|muxers|demuxers|protocols|filters)" "$SRC_DIR/ffbuild/config.log" 2>/dev/null | tail -20 || true

# ---------------------------------------------------------------- 编译

log "编译"
JOBS="${JOBS:-$(nproc 2>/dev/null || echo 4)}"
make -C "$SRC_DIR" -j"$JOBS" ffmpeg.exe

log "瘦身与产出"
cp "$SRC_DIR/ffmpeg.exe" "$OUT_DIR/ffmpeg.exe"
strip -s "$OUT_DIR/ffmpeg.exe" || true
ls -la "$OUT_DIR/ffmpeg.exe"
printf 'size_mb: '; du -m "$OUT_DIR/ffmpeg.exe" | cut -f1

log "运行时依赖检查（应只有系统 DLL）"
objdump -p "$OUT_DIR/ffmpeg.exe" | grep "DLL Name" | sort -u

log "编码器自检"
"$OUT_DIR/ffmpeg.exe" -hide_banner -encoders 2>/dev/null | grep -E "h264_(nvenc|amf|qsv|mf)" || true
"$OUT_DIR/ffmpeg.exe" -hide_banner -muxers 2>/dev/null | grep -E " flv " || true

# 随包发布许可证与源码指引，满足 LGPL 分发要求。
cp "$SRC_DIR/COPYING.LGPLv2.1" "$OUT_DIR/LICENSE.txt" 2>/dev/null ||
    cp "$SRC_DIR/COPYING.LGPLv3" "$OUT_DIR/LICENSE.txt" 2>/dev/null || true
cat > "$OUT_DIR/SOURCE.txt" <<'TXT'
NearDesk 附带的是自行裁剪编译的 FFmpeg 可执行文件（LGPL-2.1-or-later）。

构建配置、编译脚本与完整源码获取方式：
  https://github.com/zzerfu/NearDesk/blob/main/scripts/build-ffmpeg-win.sh
  https://ffmpeg.org/releases/

FFmpeg is a trademark of Fabrice Bellard, originator of the FFmpeg project.
TXT

ls -la "$OUT_DIR"
echo "完成：$OUT_DIR/ffmpeg.exe"
