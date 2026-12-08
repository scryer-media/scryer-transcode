#!/bin/sh
# Build the GPU user space the worker image ships, from the pinned sources
# fetch.sh fetched: shared libraries installed at PREFIX, which is the path
# they have in the image.
#
#   container/gpu.sh --src-dir DIR --prefix DIR --build-root DIR [--jobs N] [NAME]...
#
# NAME is one of the libraries below; with none, the set for the machine:
#
#   all       libdrm libva vulkan_headers vulkan_loader directx_headers mesa
#   x86_64    the same, plus libvpl gmmlib media_driver vpl_gpu_rt (Intel)
#
# Runs in the image's build stage (Dockerfile) with that stage's compiler:
# the C++ libraries then need only the libstdc++ the image's base carries.
# Each library is built in its own process and timed. Needs cmake, ninja,
# pkgconf, python3 (with mako, yaml and packaging, for Mesa), bison, flex
# and glslangValidator. meson runs from its pinned checkout.

set -eu

src_dir=
prefix=
build_root=
jobs=

while [ $# -gt 0 ]; do
    case "$1" in
        --src-dir) src_dir=$2; shift 2 ;;
        --prefix) prefix=$2; shift 2 ;;
        --build-root) build_root=$2; shift 2 ;;
        --jobs) jobs=$2; shift 2 ;;
        --one) break ;;
        -*) echo "unknown option: $1" >&2; exit 2 ;;
        *) break ;;
    esac
done
[ -n "$src_dir" ] && [ -n "$prefix" ] && [ -n "$build_root" ] || {
    echo "usage: gpu.sh --src-dir DIR --prefix DIR --build-root DIR [--jobs N] [NAME]..." >&2
    exit 2
}
[ -n "$jobs" ] || jobs=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)
if [ $# -eq 0 ]; then
    set -- libdrm libva vulkan_headers vulkan_loader directx_headers mesa
    case "$(uname -m)" in
        x86_64) set -- "$@" libvpl gmmlib media_driver vpl_gpu_rt ;;
    esac
fi

mkdir -p "$prefix" "$build_root"

# Unused sections are removable at link time, and source paths in assertion
# strings are relative, so no library carries a path from the build.
CFLAGS_SECTIONS="-ffunction-sections -fdata-sections"
CFLAGS_PATHS="-ffile-prefix-map=$src_dir/= -ffile-prefix-map=$build_root/="
CFLAGS="$CFLAGS_SECTIONS $CFLAGS_PATHS"
CXXFLAGS="$CFLAGS_SECTIONS $CFLAGS_PATHS"
# The libraries find one another, and the drivers find theirs, through a
# RUNPATH of the prefix. Meson and CMake take LDFLAGS from the environment
# on a first configure; the CMake builds also set it as their install
# RUNPATH (cmake_shared).
LDFLAGS="-Wl,-rpath,$prefix/lib -Wl,--enable-new-dtags -Wl,--as-needed -Wl,--gc-sections -Wl,-O1"
export CFLAGS CXXFLAGS LDFLAGS
# Libraries that build on others find them in the prefix only, never in the
# build stage's system.
PKG_CONFIG_LIBDIR="$prefix/lib/pkgconfig"
PKG_CONFIG_PATH=
export PKG_CONFIG_LIBDIR PKG_CONFIG_PATH
# Archives carry no member dates.
ZERO_AR_DATE=1
SOURCE_DATE_EPOCH=0
export ZERO_AR_DATE SOURCE_DATE_EPOCH

need() {
    command -v "$1" >/dev/null 2>&1 || { echo "$2: needs $1, which is not installed" >&2; return 1; }
}
src_of() {
    d="$src_dir/$1"
    [ -d "$d" ] || { echo "$1: no source at $d; run fetch.sh" >&2; return 1; }
    echo "$d"
}
meson() {
    python3 "$src_dir/meson/meson.py" "$@"
}
need_meson() {
    need python3 "$1" && need ninja "$1" || return 1
    [ -f "$src_dir/meson/meson.py" ] || { echo "$1: no meson at $src_dir/meson; run fetch.sh" >&2; return 1; }
}
# Words without spaces only: callers expand these unquoted.
cmake_common() {
    echo -G Ninja -DCMAKE_BUILD_TYPE=Release \
        "-DCMAKE_INSTALL_PREFIX=$prefix" -DCMAKE_INSTALL_LIBDIR=lib
}
cmake_shared() {
    cmake_common
    echo -DBUILD_SHARED_LIBS=ON "-DCMAKE_INSTALL_RPATH=$prefix/lib" -DCMAKE_BUILD_WITH_INSTALL_RPATH=ON
}

# libdrm, with libdrm_amdgpu for Mesa's AMD drivers. Intel's drivers carry
# their own DRM code and need the core library only.
build_libdrm() {
    need_meson libdrm || return 1
    s=$(src_of libdrm) || return 1
    b="$build_root/libdrm"
    meson setup "$b" "$s" --buildtype=release --default-library=shared \
        "--prefix=$prefix" --libdir=lib \
        -Dintel=disabled -Dradeon=disabled -Damdgpu=enabled -Dnouveau=disabled \
        -Dvmwgfx=disabled -Domap=disabled -Dexynos=disabled -Dfreedreno=disabled \
        -Dtegra=disabled -Dvc4=disabled -Detnaviv=disabled -Dcairo-tests=disabled \
        -Dman-pages=disabled -Dvalgrind=disabled -Dtests=false -Dudev=false \
        "-Dc_args=$CFLAGS_SECTIONS $CFLAGS_PATHS"
    ninja -C "$b" -j "$jobs"
    ninja -C "$b" install
}

# VA-API: libva.so.2 and libva-drm.so.2, which ffmpeg needs to start. Its
# driver folder is PREFIX/lib/dri.
build_libva() {
    need_meson libva || return 1
    s=$(src_of libva) || return 1
    b="$build_root/libva"
    meson setup "$b" "$s" --buildtype=release "--prefix=$prefix" --libdir=lib \
        -Dwith_x11=no -Dwith_glx=no -Dwith_wayland=no -Dwith_win32=no \
        -Denable_docs=false \
        "-Dc_args=$CFLAGS_SECTIONS $CFLAGS_PATHS"
    ninja -C "$b" -j "$jobs"
    ninja -C "$b" install
}

# Vulkan headers, for the loader's build only.
build_vulkan_headers() {
    need cmake vulkan_headers || return 1
    s=$(src_of vulkan-headers) || return 1
    b="$build_root/vulkan-headers"
    # shellcheck disable=SC2046
    cmake -S "$s" -B "$b" $(cmake_common) -DVULKAN_HEADERS_ENABLE_TESTS=OFF -DVULKAN_HEADERS_ENABLE_MODULE=OFF
    cmake --install "$b"
}

# The Vulkan loader (libvulkan.so.1) ffmpeg opens at run time. No window
# system: ffmpeg uses Vulkan for video only.
build_vulkan_loader() {
    need cmake vulkan_loader && need ninja vulkan_loader || return 1
    s=$(src_of vulkan-loader) || return 1
    b="$build_root/vulkan-loader"
    # shellcheck disable=SC2046
    cmake -S "$s" -B "$b" $(cmake_shared) "-DCMAKE_PREFIX_PATH=$prefix" \
        -DBUILD_WSI_XCB_SUPPORT=OFF -DBUILD_WSI_XLIB_SUPPORT=OFF \
        -DBUILD_WSI_XLIB_XRANDR_SUPPORT=OFF -DBUILD_WSI_WAYLAND_SUPPORT=OFF \
        -DBUILD_TESTS=OFF \
        "-DFALLBACK_DATA_DIRS=$prefix/share:/usr/local/share:/usr/share"
    cmake --build "$b" -j "$jobs"
    cmake --install "$b"
}

# Direct3D 12 headers for Mesa's d3d12 driver, and the small DirectX-Guids
# archive it links static. Nothing installed here is shipped.
build_directx_headers() {
    need_meson directx_headers || return 1
    s=$(src_of directx-headers) || return 1
    b="$build_root/directx-headers"
    meson setup "$b" "$s" --buildtype=release --default-library=static \
        "--prefix=$prefix" --libdir=lib -Dbuild-test=false \
        "-Dcpp_args=$CFLAGS_SECTIONS $CFLAGS_PATHS"
    ninja -C "$b" -j "$jobs"
    ninja -C "$b" install
}

# Mesa's VA-API drivers and RADV: radeonsi for AMD GPUs, and d3d12 for WSL2,
# where VA-API reaches the GPU through Direct3D 12 (/dev/dxg). Shaders
# compile with ACO and NIR, so no LLVM.
#
# Under WSL2 libva opens the vgem DRM node, and Mesa reaches d3d12 from it
# only through its software KMS winsys, which Mesa builds only alongside its
# DRI frontend, and that only with EGL or GBM. So EGL is built, surfaceless
# only, and the VA drivers become names for the one libgallium the DRI build
# makes; nothing of EGL, GBM or OpenGL is shipped, only that object
# (stage.sh). d3d12 is video only. No X11, Wayland, GLX, GLES, zink or
# software rasteriser, no shader cache (nothing written at run time), no
# driconf XML, no tools. Video codecs: the decoders library sources hold,
# and the HEVC and AV1 encoders; never H.264 encode.
#
# d3d12 opens libd3d12.so and libdxcore.so by name at run time; under WSL2
# they are the host's, in /usr/lib/wsl/lib, which the container engine
# mounts. That folder is added to the RUNPATH of Mesa's objects, so no
# loader configuration is needed; elsewhere that folder does not exist and
# is passed over.
build_mesa() {
    need_meson mesa && need glslangValidator mesa || return 1
    need bison mesa && need flex mesa || return 1
    s=$(src_of mesa) || return 1
    b="$build_root/mesa"
    LDFLAGS="$LDFLAGS -Wl,-rpath,/usr/lib/wsl/lib" meson setup "$b" "$s" \
        --buildtype=release "--prefix=$prefix" --libdir=lib \
        -Dplatforms= -Dgallium-drivers=radeonsi,d3d12 -Dvulkan-drivers=amd \
        -Dgallium-va=enabled -Dva-libs-path="$prefix/lib/dri" \
        -Dvideo-codecs=h264dec,h265dec,h265enc,av1dec,av1enc,vp9dec,mpeg12dec,vc1dec \
        -Dopengl=false -Dgles1=disabled -Dgles2=disabled -Dglx=disabled -Degl=enabled \
        -Dgbm=disabled -Dglvnd=disabled \
        -Dllvm=disabled -Damd-use-llvm=false -Dgallium-rusticl=false -Dmicrosoft-clc=disabled \
        -Dgallium-d3d12-video=enabled -Dgallium-d3d12-graphics=disabled \
        -Dgallium-mediafoundation=disabled \
        -Dshader-cache=disabled -Dxmlconfig=disabled -Dexpat=disabled \
        -Dzstd=disabled -Dzlib=disabled -Dvalgrind=disabled -Dlibunwind=disabled \
        -Dlmsensors=disabled -Ddisplay-info=disabled -Dspirv-tools=disabled \
        -Dintel-rt=disabled -Dintel-elk=false -Dperfetto=false -Dallow-fallback-for= \
        -Dbuild-tests=false -Dtools= -Dvulkan-layers= -Dhtml-docs=disabled \
        "-Dvulkan-icd-dir=$prefix/share/vulkan/icd.d" \
        "-Dc_args=$CFLAGS_SECTIONS $CFLAGS_PATHS" "-Dcpp_args=$CFLAGS_SECTIONS $CFLAGS_PATHS"
    ninja -C "$b" -j "$jobs"
    ninja -C "$b" install
}

# The Quick Sync API: headers and the dispatcher library the GPU runtime's
# build looks for. ffmpeg carries its own dispatcher; nothing installed here
# is shipped.
build_libvpl() {
    need cmake libvpl && need ninja libvpl || return 1
    s=$(src_of libvpl) || return 1
    b="$build_root/libvpl"
    # shellcheck disable=SC2046
    cmake -S "$s" -B "$b" $(cmake_common) -DBUILD_SHARED_LIBS=OFF \
        -DBUILD_TESTS=OFF -DBUILD_EXAMPLES=OFF -DINSTALL_EXAMPLES=OFF
    cmake --build "$b" -j "$jobs"
    cmake --install "$b"
}

# Intel's graphics memory management library, for the iHD driver and the
# Quick Sync runtime.
build_gmmlib() {
    need cmake gmmlib && need ninja gmmlib || return 1
    s=$(src_of gmmlib) || return 1
    b="$build_root/gmmlib"
    # shellcheck disable=SC2046
    cmake -S "$s" -B "$b" $(cmake_shared) -DBUILD_TYPE=Release
    cmake --build "$b" -j "$jobs"
    cmake --install "$b"
}

# Intel's iHD VA-API driver, installed in libva's driver folder. No H.264
# encoder of any kind, so AVC encode (VME and VDEnc) is left out; no C for
# Media runtime (cmrtlib), which ffmpeg does not use.
build_media_driver() {
    need cmake media_driver && need ninja media_driver || return 1
    s=$(src_of media-driver) || return 1
    b="$build_root/media-driver"
    # shellcheck disable=SC2046
    cmake -S "$s" -B "$b" $(cmake_shared) \
        -DBUILD_CMRTLIB=OFF -DMEDIA_BUILD_FATAL_WARNINGS=OFF -DINSTALL_DRIVER_SYSCONF=OFF \
        -DAVC_Encode_VME_Supported=no -DAVC_Encode_VDEnc_Supported=no \
        "-DLIBVA_DRIVERS_PATH=$prefix/lib/dri"
    cmake --build "$b" -j "$jobs"
    cmake --install "$b"
}

# Intel's Quick Sync GPU runtime (libmfx-gen), which the dispatcher in
# ffmpeg loads. No H.264 encoder, and so no MPEG-2 or VP9 encoder, both
# built on the H.264 encoder's VA-API structures (ffmpeg enables neither as
# a Quick Sync encoder); no OpenCL. The video processing library includes
# the encoding tools' headers but reaches them only through the MPEG-2
# encoder's target, so that include folder is passed directly.
build_vpl_gpu_rt() {
    need cmake vpl_gpu_rt && need ninja vpl_gpu_rt || return 1
    s=$(src_of vpl-gpu-rt) || return 1
    b="$build_root/vpl-gpu-rt"
    # shellcheck disable=SC2046
    CXXFLAGS="$CXXFLAGS -I$s/_studio/shared/enctools/include" cmake -S "$s" -B "$b" $(cmake_shared) \
        -DBUILD_TESTS=OFF -DBUILD_TOOLS=OFF -DBUILD_TUTORIALS=OFF -DENABLE_OPENCL=OFF \
        -DENABLE_ITT=OFF -DENABLE_TEXTLOG=OFF -DENABLE_STAT=OFF \
        -DMFX_ENABLE_H264_VIDEO_ENCODE=OFF -DMFX_ENABLE_MVC_VIDEO_ENCODE=OFF \
        -DMFX_ENABLE_MPEG2_VIDEO_ENCODE=OFF -DMFX_ENABLE_VP9_VIDEO_ENCODE=OFF
    cmake --build "$b" -j "$jobs"
    cmake --install "$b"
}

# One library per process, so set -e stops at its first failing step.
if [ "$1" = --one ]; then
    "build_$2"
    exit 0
fi

status=0
for name in "$@"; do
    case "$name" in
        libdrm|libva|vulkan_headers|vulkan_loader|directx_headers|mesa) ;;
        libvpl|gmmlib|media_driver|vpl_gpu_rt) ;;
        *) echo "unknown library: $name" >&2; exit 2 ;;
    esac
    start=$(date +%s)
    if sh "$0" --src-dir "$src_dir" --prefix "$prefix" --build-root "$build_root" \
            --jobs "$jobs" --one "$name"; then
        echo "TIME $name $(( $(date +%s) - start ))s ok"
    else
        echo "TIME $name $(( $(date +%s) - start ))s FAILED"
        status=1
    fi
done
exit $status
