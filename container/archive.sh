#!/bin/sh
# Pack one worker release archive. Nothing else makes one.
#
#   container/archive.sh --version VERSION --target TARGET --worker FILE
#                        --helper FILE [--makemkv-helper FILE]
#                        --notices FILE --key-files DIR --out DIR
#                        [--ffmpeg-from DIR]
#
# TARGET is the worker's Rust target. Writes
# DIR/scryer-transcode-worker-VERSION-TARGET.tar.gz, which holds one folder of
# that name with:
#
#   scryer-transcode-worker    the worker (.exe for Windows)
#   scryer-optical-freemkv     its FreeMKV helper (.exe for Windows)
#   scryer-optical-makemkv     Linux only: its MakeMKV helper
#   findvuk-keydb.cfg          FindVUK's community key file, which the worker
#                              gives its FreeMKV helper after the operator's
#   findvuk-keydb.txt          its source, date and BLAKE3
#   LICENSE                    the worker's licence
#   THIRD-PARTY-NOTICES.txt    --notices, the helpers' crates' licences
#   ffmpeg/                    Scryer's ffmpeg release for the platform, whole:
#                              ffmpeg (ffmpeg.exe), COPYING.GPLv3, SOURCE.txt,
#                              licenses/, version.txt, scryer-configure.txt
#
# The worker looks for ffmpeg/ffmpeg beside itself
# (crates/worker/src/discover.rs). The ffmpeg is got and verified by
# ffmpeg.sh, at the version container/ffmpeg-version names; one that fails
# any of its checks ends this with no archive written, and there is no option
# to pack another. --ffmpeg-from takes the ffmpeg release's files from a
# folder instead of downloading them; every check still runs.
#
# --key-files is the folder findvuk-fetch.sh wrote.
#
# --makemkv-helper is needed for Linux and refused for the others, whose
# worker is its own MakeMKV helper. It is linked to glibc (makemkv-helper.sh),
# and one that needs a newer glibc than glibc-version names is not packed
# (glibc-check.sh).
#
# Windows on Arm has no Scryer ffmpeg build: its archive has no ffmpeg/. The
# Linux builds are packed with the static musl workers too, though they need
# glibc 2.28 or later and libva where they run; the worker finds out at start
# whether the host runs its ffmpeg.
#
# The one line on standard output says what the archive carries. Needs tar,
# what ffmpeg.sh needs and, for Linux, readelf.

set -eu
umask 022

here=$(cd "$(dirname "$0")" && pwd)
version=
target=
worker=
helper=
makemkv_helper=
notices=
keys=
out=
from=

while [ $# -gt 0 ]; do
    case "$1" in
        --version) version=$2; shift 2 ;;
        --target) target=$2; shift 2 ;;
        --worker) worker=$2; shift 2 ;;
        --helper) helper=$2; shift 2 ;;
        --makemkv-helper) makemkv_helper=$2; shift 2 ;;
        --notices) notices=$2; shift 2 ;;
        --key-files) keys=$2; shift 2 ;;
        --out) out=$2; shift 2 ;;
        --ffmpeg-from) from=$2; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
if ! printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$'; then
    echo "version $version is not <major>.<minor>.<patch>" >&2
    exit 2
fi
[ -n "$out" ] || { echo "needs --out" >&2; exit 2; }
exe=
machine=
case "$target" in
    x86_64-unknown-linux-musl) build=linux-x86_64 machine=x86_64 ;;
    aarch64-unknown-linux-musl) build=linux-aarch64 machine=aarch64 ;;
    aarch64-apple-darwin) build=macos-aarch64 ;;
    x86_64-pc-windows-msvc) build=windows-x86_64 exe=.exe ;;
    aarch64-pc-windows-msvc) build='' exe=.exe ;;
    *) echo "unsupported target: $target" >&2; exit 2 ;;
esac
for f in "$worker" "$helper" "$notices" "$keys/findvuk-keydb.cfg" "$keys/findvuk-keydb.txt"; do
    [ -s "$f" ] || { echo "no file, or an empty one, at '$f'" >&2; exit 1; }
done
if [ -n "$machine" ]; then
    [ -s "$makemkv_helper" ] || { echo "no MakeMKV helper, or an empty one, at '$makemkv_helper'" >&2; exit 1; }
    sh "$here/glibc-check.sh" "$makemkv_helper" "$machine" >&2
elif [ -n "$makemkv_helper" ]; then
    echo "$target has no MakeMKV helper" >&2
    exit 2
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
name="scryer-transcode-worker-$version-$target"
dir="$work/$name"
mkdir "$dir"
cp "$worker" "$dir/scryer-transcode-worker$exe"
cp "$helper" "$dir/scryer-optical-freemkv$exe"
[ -z "$machine" ] || cp "$makemkv_helper" "$dir/scryer-optical-makemkv"
cp "$here/../LICENSE" "$dir/LICENSE"
cp "$notices" "$dir/THIRD-PARTY-NOTICES.txt"
cp "$keys/findvuk-keydb.cfg" "$keys/findvuk-keydb.txt" "$dir/"

if [ -n "$build" ]; then
    set -- --target "$build" --out "$dir/ffmpeg"
    [ -z "$from" ] || set -- "$@" --from "$from"
    sh "$here/ffmpeg.sh" "$@" >&2
    # The GPL's terms for passing the binary on: its licence, and where its
    # source is.
    for f in "ffmpeg$exe" COPYING.GPLv3 SOURCE.txt; do
        [ -s "$dir/ffmpeg/$f" ] || { echo "the ffmpeg release has no $f" >&2; exit 1; }
    done
    [ -d "$dir/ffmpeg/licenses" ] || { echo "the ffmpeg release has no licenses folder" >&2; exit 1; }
    says="ships Scryer ffmpeg $(cat "$here/ffmpeg-version")"
else
    says="ships without ffmpeg: Scryer's ffmpeg has no build for Windows on Arm, so this worker reads no discs and needs --ffmpeg to encode"
fi

# Only the programs run; a workflow artifact keeps no modes to copy.
find "$dir" -type d -exec chmod 0755 {} +
find "$dir" -type f -exec chmod 0644 {} +
chmod 0755 "$dir/scryer-transcode-worker$exe" "$dir/scryer-optical-freemkv$exe"
[ -z "$machine" ] || chmod 0755 "$dir/scryer-optical-makemkv"
[ -z "$build" ] || chmod 0755 "$dir/ffmpeg/ffmpeg$exe"

# The archive takes its name once it is whole.
tar -C "$work" -czf "$work/$name.tar.gz" "$name"
mkdir -p "$out"
cp "$work/$name.tar.gz" "$out/.$name.tar.gz.part"
mv "$out/.$name.tar.gz.part" "$out/$name.tar.gz"
echo "$target: $says"
