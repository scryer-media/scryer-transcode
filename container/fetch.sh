#!/bin/sh
# Fetch the pinned sources of the image's GPU user space (sources.txt).
#
#   container/fetch.sh [--src-dir DIR] [--arch x86_64|aarch64]
#
# Clones each source for the architecture at its tag (shallow, no
# submodules) into DIR/<name>, default container/src, and fails unless the
# tree's commit is the recorded one. An existing clone is checked, not
# fetched again. The architecture defaults to the machine's (uname -m).

set -eu

here=$(cd "$(dirname "$0")" && pwd)
src_dir="$here/src"
arch=

while [ $# -gt 0 ]; do
    case "$1" in
        --src-dir) src_dir=$2; shift 2 ;;
        --arch) arch=$2; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
[ -n "$arch" ] || arch=$(uname -m)
case "$arch" in
    arm64) arch=aarch64 ;;
    amd64) arch=x86_64 ;;
esac
case "$arch" in
    x86_64|aarch64) ;;
    *) echo "unsupported architecture: $arch" >&2; exit 2 ;;
esac

mkdir -p "$src_dir"
grep -v '^[[:space:]]*\(#\|$\)' "$here/sources.txt" | while read -r name url tag commit arches _; do
    case ",$arches," in *",all,"*|*",$arch,"*) ;; *) continue ;; esac
    dir="$src_dir/$name"
    if [ ! -d "$dir/.git" ]; then
        git -c advice.detachedHead=false clone --quiet --depth 1 --no-recurse-submodules --branch "$tag" "$url" "$dir"
    fi
    got=$(git -C "$dir" rev-parse HEAD)
    if [ "$got" != "$commit" ]; then
        echo "$name: $tag is $got, expected $commit" >&2
        exit 1
    fi
    echo "$name $tag $got"
done
