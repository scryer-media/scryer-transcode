#!/bin/sh
# Put everything the image build reads in place, for one architecture.
#
#   container/prepare.sh --arch amd64|arm64 --worker FILE
#
# FILE is the worker's static musl build for that architecture. Gets the
# released ffmpeg (ffmpeg.sh) and the GPU user space's pinned sources
# (fetch.sh), each verified, then lays out bin/ and rootfs/ as the
# Dockerfile describes. Needs what those two scripts need.

set -eu

here=$(cd "$(dirname "$0")" && pwd)
arch=
worker=

while [ $# -gt 0 ]; do
    case "$1" in
        --arch) arch=$2; shift 2 ;;
        --worker) worker=$2; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
case "$arch" in
    amd64) machine=x86_64 ;;
    arm64) machine=aarch64 ;;
    *) echo "usage: prepare.sh --arch amd64|arm64 --worker FILE" >&2; exit 2 ;;
esac
[ -f "$worker" ] || { echo "no worker at $worker" >&2; exit 1; }

sh "$here/ffmpeg.sh" --arch "$arch"
sh "$here/fetch.sh" --arch "$machine"
mkdir -p "$here/bin/$arch" "$here/rootfs/var/lib/scryer-transcode/state" "$here/rootfs/scratch"
cp "$worker" "$here/bin/$arch/scryer-transcode-worker"
cp "$here/../LICENSE" "$here/bin/LICENSE"
