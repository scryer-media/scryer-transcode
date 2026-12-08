#!/bin/sh
# Gather the GPU user space's files for the image from the build stage.
#
#   container/stage.sh PREFIX FFMPEG BASE_LIBDIR STAGE SRC_DIR
#
# PREFIX       where gpu.sh installed the GPU user space (the same path in
#              the image)
# FFMPEG       Scryer's ffmpeg program, as released
# BASE_LIBDIR  the final base image's /usr/lib/<arch>-linux-gnu, copied into
#              the build stage: what the base already has is not copied again
# STAGE        an empty folder; it is copied to / in the image
# SRC_DIR      the sources fetch.sh fetched, for their licence files
#
# Copies ffmpeg unchanged, the VA drivers (Mesa's as links to its
# libgallium), the Quick Sync runtime where it was built, RADV and the
# Vulkan loader, then every shared library they need, found from their
# DT_NEEDED entries: from PREFIX/lib when built here, otherwise from the
# build stage's Debian system folder unless the base image has it. Each
# library is copied under its SONAME as a plain file and stripped. No
# headers, static archives, pkg-config files, CMake files or tools. The
# licence files of every source with code in the image go to
# /usr/share/licenses/<name>, and so does the copyright file of each Debian
# package a library was taken from.

set -eu

prefix=$1 ffmpeg=$2 base=$3 stage=$4 src_dir=$5
multiarch=/usr/lib/$(uname -m)-linux-gnu

[ -d "$stage" ] && [ -z "$(ls -A "$stage")" ] || { echo "$stage must be an empty folder" >&2; exit 1; }
mkdir -p "$stage$prefix/bin" "$stage$prefix/lib/dri" "$stage$multiarch"

copy_elf() {
    # copy_elf SOURCE DEST: dereferenced, stripped, read-only for all.
    cp -L "$1" "$2"
    strip --strip-unneeded "$2"
    chmod 0644 "$2"
}

# ffmpeg is the released file, byte for byte.
cp "$ffmpeg" "$stage$prefix/bin/ffmpeg"
chmod 0755 "$stage$prefix/bin/ffmpeg"
roots="$stage$prefix/bin/ffmpeg"

# The libraries loaded by name at run time (dlopen), which no DT_NEEDED
# entry names. Intel's are built on x86_64 only.
names="lib/libvulkan.so.1 lib/libvulkan_radeon.so"
case "$(uname -m)" in
    x86_64)
        names="$names lib/dri/iHD_drv_video.so lib/libmfx-gen.so.1.2 lib/libmfx-gen/enctools.so"
        mkdir -p "$stage$prefix/lib/libmfx-gen"
        ;;
esac
for f in $names; do
    [ -e "$prefix/$f" ] || { echo "missing $prefix/$f" >&2; exit 1; }
    copy_elf "$prefix/$f" "$stage$prefix/$f"
    roots="$roots $stage$prefix/$f"
done
# Mesa's VA drivers (radeonsi, and d3d12 for WSL2) are names for one object,
# its libgallium in PREFIX/lib: that object is copied once and each name
# links to it, as Mesa installs them. Nothing else of Mesa's DRI and EGL
# build is shipped.
gallium=
for name in radeonsi d3d12; do
    f="$prefix/lib/dri/${name}_drv_video.so"
    [ -L "$f" ] || { echo "$f is not a link to Mesa's libgallium" >&2; exit 1; }
    real=$(readlink -f "$f")
    [ "$(dirname "$real")" = "$prefix/lib" ] || { echo "$f resolves outside $prefix/lib: $real" >&2; exit 1; }
    if [ -z "$gallium" ]; then
        gallium=$(basename "$real")
        copy_elf "$real" "$stage$prefix/lib/$gallium"
        roots="$roots $stage$prefix/lib/$gallium"
    fi
    [ "$(basename "$real")" = "$gallium" ] || { echo "$f is not $gallium" >&2; exit 1; }
    ln -s "../$gallium" "$stage$prefix/lib/dri/${name}_drv_video.so"
done

# Data files the libraries read: RADV's ICD manifest (the loader searches
# PREFIX/share first) and libdrm's AMD GPU name table.
mkdir -p "$stage$prefix/share/vulkan/icd.d" "$stage$prefix/share/libdrm"
cp "$prefix"/share/vulkan/icd.d/radeon_icd.*.json "$stage$prefix/share/vulkan/icd.d/"
cp "$prefix/share/libdrm/amdgpu.ids" "$stage$prefix/share/libdrm/"
chmod 0644 "$stage$prefix"/share/vulkan/icd.d/* "$stage$prefix/share/libdrm/amdgpu.ids"

# DT_NEEDED closure.
queue=$roots
seen=" "
while [ -n "$queue" ]; do
    next=
    for obj in $queue; do
        for lib in $(objdump -p "$obj" | awk '$1 == "NEEDED" { print $2 }'); do
            case "$seen" in *" $lib "*) continue ;; esac
            seen="$seen$lib "
            if [ -e "$prefix/lib/$lib" ]; then
                dest="$stage$prefix/lib/$lib"
                [ -e "$dest" ] || copy_elf "$prefix/lib/$lib" "$dest"
            elif [ -e "$base/$lib" ]; then
                continue
            elif [ -e "$multiarch/$lib" ]; then
                dest="$stage$multiarch/$lib"
                copy_elf "$multiarch/$lib" "$dest"
                # A library taken from the build stage's Debian comes with
                # its package's copyright file.
                pkg=$(dpkg -S "$(readlink -f "$multiarch/$lib")" | head -n 1 | cut -d: -f1)
                [ -f "/usr/share/doc/$pkg/copyright" ] || { echo "$lib: no copyright file for package $pkg" >&2; exit 1; }
                mkdir -p "$stage/usr/share/licenses/$pkg"
                cp "/usr/share/doc/$pkg/copyright" "$stage/usr/share/licenses/$pkg/copyright"
            else
                echo "$obj needs $lib, which is nowhere" >&2
                exit 1
            fi
            next="$next $dest"
        done
    done
    queue=$next
done

# Licence files of the sources with code in the image: the shipped
# libraries, and the DirectX GUID archive linked into Mesa's d3d12 driver.
licensed="libdrm libva vulkan-loader directx-headers mesa"
case "$(uname -m)" in
    x86_64) licensed="$licensed gmmlib media-driver vpl-gpu-rt" ;;
esac
for lib in $licensed; do
    dir="$src_dir/$lib"
    [ -d "$dir" ] || { echo "$lib: no source at $dir" >&2; exit 1; }
    dest="$stage/usr/share/licenses/$lib"
    mkdir -p "$dest"
    for f in "$dir"/*; do
        [ -f "$f" ] || continue
        case "$(basename "$f" | tr '[:lower:]' '[:upper:]')" in
            LICENSE*|LICENCE*|COPYING*|NOTICE*) cp "$f" "$dest/" ;;
        esac
    done
    case "$lib" in
        # Mesa states its licences in docs/license.rst, with the texts in
        # licenses/; the Vulkan loader keeps its texts in LICENSES/.
        mesa) cp "$dir/docs/license.rst" "$dest/"; cp -R "$dir/licenses" "$dest/licenses" ;;
        vulkan-loader) cp -R "$dir/LICENSES" "$dest/LICENSES" ;;
        # libdrm carries its licence in each file's header: the first
        # comment of its main header is that text.
        libdrm) sed -n '1,/\*\//p' "$dir/xf86drm.h" > "$dest/LICENSE" ;;
    esac
    [ -n "$(ls -A "$dest")" ] || { echo "$lib: no licence file at $dir" >&2; exit 1; }
done
find "$stage/usr/share/licenses" -type d -exec chmod 0755 {} +
find "$stage/usr/share/licenses" -type f -exec chmod 0644 {} +

# Nothing setuid or setgid, nothing writable by others.
chmod -R u-s,g-s,go-w "$stage"
find "$stage" -type f -exec ls -l {} + | awk '{ print $5, $9 }' | sed "s|$stage||" | sort -k2
find "$stage" -type l -exec ls -l {} + | awk '{ print $9, $10, $11 }' | sed "s|$stage||" | sort
