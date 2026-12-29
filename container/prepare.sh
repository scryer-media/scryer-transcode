#!/bin/sh
# Put everything the image build reads in place, for one architecture.
#
#   container/prepare.sh --arch amd64|arm64 --worker FILE --helper FILE
#                        --makemkv-helper FILE --notices FILE --key-files DIR
#
# All five are of one release archive for that architecture: --worker the
# worker's static musl build; --helper its FreeMKV helper
# scryer-optical-freemkv and --makemkv-helper its MakeMKV helper
# scryer-optical-makemkv, linked to glibc (makemkv-helper.sh), both of which
# the worker finds beside itself; --notices THIRD-PARTY-NOTICES.txt, the
# licences of the crates the helpers link; and --key-files the folder with
# FindVUK's key file findvuk-keydb.cfg and its findvuk-keydb.txt, the
# archive's own or one findvuk-fetch.sh wrote. Gets the released ffmpeg (ffmpeg.sh), the
# GPU user space's pinned sources (fetch.sh) and MakeMKV's pinned archives
# (makemkv-fetch.sh), each verified, then lays out bin/ and rootfs/ as the
# Dockerfile describes. Needs what those three scripts need.

set -eu

here=$(cd "$(dirname "$0")" && pwd)
arch=
worker=
helper=
makemkv_helper=
notices=
keys=

while [ $# -gt 0 ]; do
    case "$1" in
        --arch) arch=$2; shift 2 ;;
        --worker) worker=$2; shift 2 ;;
        --helper) helper=$2; shift 2 ;;
        --makemkv-helper) makemkv_helper=$2; shift 2 ;;
        --notices) notices=$2; shift 2 ;;
        --key-files) keys=$2; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
case "$arch" in
    amd64) machine=x86_64 ;;
    arm64) machine=aarch64 ;;
    *) echo "usage: prepare.sh --arch amd64|arm64 --worker FILE --helper FILE --makemkv-helper FILE --notices FILE --key-files DIR" >&2; exit 2 ;;
esac
[ -f "$worker" ] || { echo "no worker at $worker" >&2; exit 1; }
[ -f "$helper" ] || { echo "no FreeMKV helper at $helper" >&2; exit 1; }
[ -f "$makemkv_helper" ] || { echo "no MakeMKV helper at $makemkv_helper" >&2; exit 1; }
[ -f "$notices" ] || { echo "no third-party notices at $notices" >&2; exit 1; }
for f in findvuk-keydb.cfg findvuk-keydb.txt; do
    [ -s "$keys/$f" ] || { echo "no $f, or an empty one, in '$keys'" >&2; exit 1; }
done

sh "$here/ffmpeg.sh" --arch "$arch"
sh "$here/fetch.sh" --arch "$machine"
sh "$here/makemkv-fetch.sh"
mkdir -p "$here/bin/$arch" "$here/rootfs/var/lib/scryer-transcode/state" "$here/rootfs/scratch"
cp "$worker" "$here/bin/$arch/scryer-transcode-worker"
cp "$helper" "$here/bin/$arch/scryer-optical-freemkv"
cp "$makemkv_helper" "$here/bin/$arch/scryer-optical-makemkv"
cp "$notices" "$here/bin/$arch/THIRD-PARTY-NOTICES.txt"
cp "$keys/findvuk-keydb.cfg" "$keys/findvuk-keydb.txt" "$here/bin/"
cp "$here/../LICENSE" "$here/bin/LICENSE"
