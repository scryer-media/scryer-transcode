#!/bin/sh
# Build MakeMKV's open-source part and gather MakeMKV's files for the image.
#
#   container/makemkv.sh ARCHIVES FFMPEG_SOURCE BASE_LIBDIR STAGE JOBS
#
# ARCHIVES       the folder makemkv-fetch.sh filled
# FFMPEG_SOURCE  a folder with Debian's ffmpeg source package, as
#                `apt-get source --download-only` leaves it
# BASE_LIBDIR    the final base image's /usr/lib/<arch>-linux-gnu, copied
#                into the build stage
# STAGE          an empty or new folder; it is copied to / in the image
#
# Runs in a Debian build stage, without network, beside needed.sh. Stages
# makemkvcon and its data files byte for byte as released, where MakeMKV's
# own installer puts them, and from the makemkv-oss source:
#
#   libmakemkv.so.1, libdriveio.so.0   what makemkvcon links
#   libmmbd.so.0                       the library the worker loads to read a
#                                      disc's menus and samples
#   mmgplsrv, mmccextr                 the helper programs makemkvcon starts
#                                      for DVD navigation and closed captions
#
# and from the build stage's Debian libcurl.so.4, which makemkvcon looks for
# by name for its network access.
#
# The graphical interface is not built. libmakemkv links libavcodec for its
# audio conversions: a static one with only audio codecs is built for it
# here, so no ffmpeg library is shipped beside it.

set -eu

archives=$1 ffmpeg_source=$2 base_libdir=$3 root=$4 jobs=$5
. "$(dirname "$0")/needed.sh"

case "$(uname -m)" in
    x86_64) arch=amd64 ;;
    aarch64) arch=arm64 ;;
    *) echo "unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac
mkdir -p "$root"
[ -z "$(ls -A "$root")" ] || { echo "$root must be an empty folder" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "${work:?}"' EXIT
unpack() {
    # unpack NAME ARCHIVE: into $work/NAME, without its top folder.
    [ -f "$2" ] || { echo "$1: expected one archive, found: $2" >&2; exit 1; }
    mkdir "$work/$1"
    tar -xf "$2" -C "$work/$1" --strip-components 1 --no-same-owner
}
unpack bin "$(echo "$archives"/makemkv-bin-*.tar.gz)"
unpack oss "$(echo "$archives"/makemkv-oss-*.tar.gz)"
unpack ffmpeg "$(echo "$ffmpeg_source"/ffmpeg_*.orig.tar.xz)"

(
    cd "$work/ffmpeg"
    ./configure --prefix="$work/libav" --enable-static --disable-shared --enable-pic \
        --disable-autodetect --disable-asm --disable-debug --disable-programs --disable-doc \
        --disable-everything --disable-avformat --disable-avdevice --disable-avfilter \
        --disable-swscale --disable-swresample --disable-network \
        --enable-decoder=aac,ac3,dca,eac3,flac,mlp,mp2,mp3,truehd \
        --enable-encoder=flac --enable-parser=mlp
    make -j "$jobs"
    make install
) > "$work/ffmpeg.log" 2>&1 || { tail -n 40 "$work/ffmpeg.log" >&2; exit 1; }

# MakeMKV's UTF-16 conversion writes integers through pointers of another
# type, which the compiler may otherwise assume never happens.
flags="-O2 -fno-strict-aliasing"
(
    cd "$work/oss"
    PKG_CONFIG_PATH="$work/libav/lib/pkgconfig" CFLAGS=$flags CXXFLAGS=$flags \
        ./configure --prefix=/usr --disable-gui
    make -j "$jobs" out/libdriveio.so.0 out/libmakemkv.so.1 out/libmmbd.so.0 out/mmgplsrv out/mmccextr
) > "$work/oss.log" 2>&1 || { tail -n 40 "$work/oss.log" >&2; exit 1; }

# From its own folder, makemkvcon looks for its data in ../share/MakeMKV,
# and the worker for libmmbd in ../lib.
licenses="$root/usr/share/licenses/makemkv"
install -d "$root/usr/bin" "$root/usr/lib" "$root/usr/share/MakeMKV" "$licenses"
install -m 0755 "$work/bin/bin/$arch/makemkvcon" "$work/oss/out/mmgplsrv" "$work/oss/out/mmccextr" "$root/usr/bin/"
install -m 0644 "$work/oss/out/libdriveio.so.0" "$work/oss/out/libmakemkv.so.1" "$work/oss/out/libmmbd.so.0" "$root/usr/lib/"
install -m 0644 "$work"/bin/src/share/* "$root/usr/share/MakeMKV/"

copy_debian libcurl.so.4 "$root"
copy_needed "$root/usr/lib" "$root/usr/lib" "$base_libdir" "$root" \
    "$root/usr/lib/$(uname -m)-linux-gnu/libcurl.so.4" "$root/usr/bin/makemkvcon" "$root/usr/bin/mmgplsrv" "$root/usr/bin/mmccextr" "$root/usr/lib/libmmbd.so.0"

# MakeMKV's licence, the licences of its open-source part and of the
# libavcodec inside libmakemkv, and where the sources are.
install -m 0644 "$work/bin/src/eula_en_linux.txt" "$licenses/eula_en_linux.txt"
install -m 0644 "$work/oss/License.txt" "$licenses/License.txt"
install -m 0644 "$work/oss/mmccextr/License.txt" "$licenses/mmccextr-License.txt"
install -m 0644 "$work/ffmpeg/COPYING.LGPLv2.1" "$licenses/ffmpeg-COPYING.LGPLv2.1"
install -m 0644 "$work/ffmpeg/LICENSE.md" "$licenses/ffmpeg-LICENSE.md"
oss=$(basename "$archives"/makemkv-oss-*.tar.gz)
dsc=$(basename "$ffmpeg_source"/ffmpeg_*.dsc .dsc)
cat > "$licenses/SOURCE.txt" <<END
libmakemkv.so.1, libdriveio.so.0, libmmbd.so.0, mmgplsrv and mmccextr are
built from $oss:
  https://www.makemkv.com/download/$oss
  https://www.makemkv.com/download/old/$oss (once a later release is out)
libmakemkv.so.1 contains libavcodec and libavutil, built from the upstream
archive in Debian's source package ffmpeg, version ${dsc#ffmpeg_}:
  https://sources.debian.org/src/ffmpeg/
container/makemkv.sh in the worker's source is the build script.
END

find "$root" -type d -exec chmod 0755 {} +
find "$root/usr/share" -type f -exec chmod 0644 {} +
find "$root" -type f -exec ls -l {} + | awk '{ print $1, $5, $9 }' | sed "s|$root||" | sort -k3
