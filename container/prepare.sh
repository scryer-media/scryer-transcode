#!/bin/sh
# Put everything the image build reads in place, for one architecture.
#
#   container/prepare.sh --arch amd64|arm64 --worker FILE --helper FILE
#                        --notices FILE
#
# --worker is the worker's static musl build for that architecture,
# --helper its FreeMKV helper scryer-optical-freemkv from the same release
# archive, which the worker finds beside itself, and --notices that
# archive's THIRD-PARTY-NOTICES.txt, the licences of the crates the helper
# links. Gets the
# released ffmpeg (ffmpeg.sh) and the GPU user space's pinned sources
# (fetch.sh), each verified, then lays out bin/ and rootfs/ as the
# Dockerfile describes. Needs what those two scripts need.

set -eu

here=$(cd "$(dirname "$0")" && pwd)
arch=
worker=
helper=
notices=

while [ $# -gt 0 ]; do
    case "$1" in
        --arch) arch=$2; shift 2 ;;
        --worker) worker=$2; shift 2 ;;
        --helper) helper=$2; shift 2 ;;
        --notices) notices=$2; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
case "$arch" in
    amd64) machine=x86_64 ;;
    arm64) machine=aarch64 ;;
    *) echo "usage: prepare.sh --arch amd64|arm64 --worker FILE --helper FILE --notices FILE" >&2; exit 2 ;;
esac
[ -f "$worker" ] || { echo "no worker at $worker" >&2; exit 1; }
[ -f "$helper" ] || { echo "no FreeMKV helper at $helper" >&2; exit 1; }
[ -f "$notices" ] || { echo "no third-party notices at $notices" >&2; exit 1; }

sh "$here/ffmpeg.sh" --arch "$arch"
sh "$here/fetch.sh" --arch "$machine"
mkdir -p "$here/bin/$arch" "$here/rootfs/var/lib/scryer-transcode/state" "$here/rootfs/scratch"
cp "$worker" "$here/bin/$arch/scryer-transcode-worker"
cp "$helper" "$here/bin/$arch/scryer-optical-freemkv"
cp "$notices" "$here/bin/$arch/THIRD-PARTY-NOTICES.txt"
cp "$here/../LICENSE" "$here/bin/LICENSE"
