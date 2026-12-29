#!/bin/sh
# Collect what a desktop installer holds, for macOS or Windows, in one folder.
#
#   packaging/stage.sh --target TARGET --binaries DIR --notices FILE
#                      --key-files DIR --out DIR [--ffmpeg-from DIR]
#
# TARGET is universal-apple-darwin (both architectures, joined by
# macos/universal.sh), aarch64-apple-darwin for a local macOS build, or
# x86_64-pc-windows-msvc. --binaries holds the built scryer-transcode-tray,
# scryer-transcode-worker and scryer-optical-freemkv (.exe for Windows).
# --notices is the licences of all three programs' crates
# (container/third-party-notices.py). --key-files is the folder
# container/findvuk-fetch.sh wrote: FindVUK's community key file and its
# source and date. --out must be new or empty; it gets
# those files, LICENSE, and Scryer's ffmpeg release for the platform in
# ffmpeg/, with its licences and source notes.
#
# The ffmpeg is got and verified by container/ffmpeg.sh, at the version
# container/ffmpeg-version names and in the build files.json's ffmpeg_builds
# names for the platform; there is no option to stage another.
# --ffmpeg-from takes that release's files from a folder instead of
# downloading them; every check still runs. What is staged is checked against
# files.json last. Runs on Linux and macOS; needs python3 and what
# container/ffmpeg.sh needs.

set -eu
umask 022

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
target=
binaries=
notices=
keys=
out=
from=

while [ $# -gt 0 ]; do
    case "$1" in
        --target|--binaries|--notices|--key-files|--out|--ffmpeg-from)
            [ $# -ge 2 ] || { echo "$1 needs a value" >&2; exit 2; } ;;
    esac
    case "$1" in
        --target) target=$2; shift 2 ;;
        --binaries) binaries=$2; shift 2 ;;
        --notices) notices=$2; shift 2 ;;
        --key-files) keys=$2; shift 2 ;;
        --out) out=$2; shift 2 ;;
        --ffmpeg-from) from=$2; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
case "$target" in
    universal-apple-darwin|aarch64-apple-darwin) platform=macos exe= ;;
    x86_64-pc-windows-msvc) platform=windows exe=.exe ;;
    *) echo "unsupported target: $target" >&2; exit 2 ;;
esac
[ -n "$out" ] || { echo "needs --out" >&2; exit 2; }
if [ -d "$out" ] && [ -n "$(ls -A "$out")" ]; then
    echo "$out is not empty" >&2
    exit 1
fi
for f in "$binaries/scryer-transcode-tray$exe" "$binaries/scryer-transcode-worker$exe" \
         "$binaries/scryer-optical-freemkv$exe" "$notices" \
         "$keys/findvuk-keydb.cfg" "$keys/findvuk-keydb.txt"; do
    [ -s "$f" ] || { echo "no file, or an empty one, at '$f'" >&2; exit 1; }
done

mkdir -p "$out"
for name in scryer-transcode-tray scryer-transcode-worker scryer-optical-freemkv; do
    cp "$binaries/$name$exe" "$out/$name$exe"
    chmod 0755 "$out/$name$exe"
done
cp "$root/LICENSE" "$out/LICENSE"
cp "$notices" "$out/THIRD-PARTY-NOTICES.txt"
cp "$keys/findvuk-keydb.cfg" "$keys/findvuk-keydb.txt" "$out/"
chmod 0644 "$out/findvuk-keydb.cfg" "$out/findvuk-keydb.txt"
build=$(python3 -B "$here/files.py" ffmpeg --platform "$platform")
set -- --target "$build" --out "$out/ffmpeg"
[ -z "$from" ] || set -- "$@" --from "$from"
sh "$root/container/ffmpeg.sh" "$@"

python3 -B "$here/files.py" check "$out" --platform "$platform"
echo "staged $target in $out"
