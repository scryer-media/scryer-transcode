#!/bin/sh
# Build the Linux worker's MakeMKV helper, scryer-optical-makemkv, for this
# machine's architecture.
#
#   container/makemkv-helper.sh --out FILE
#
# One build serves the release archives and the image. It is linked to glibc,
# unlike the static musl worker that starts it, because it loads MakeMKV's
# library, libmmbd, at run time, which a static program cannot. It needs no
# newer glibc than container/glibc-version names, the version Scryer's ffmpeg
# needs too.
#
# This machine's own compiler and linker build it, against the headers and
# libraries of that older glibc: a sysroot unpacked from the packages
# sysroot.txt pins, in container/sysroot. A symbol only a newer glibc has
# fails the link, and the finished helper is checked as well (glibc-check.sh).
#
# Runs on Debian or Ubuntu. Needs cargo, gcc, binutils, dpkg-deb and curl.

set -eu

here=$(cd "$(dirname "$0")" && pwd)
repository=$(cd "$here/.." && pwd)
out=

while [ $# -gt 0 ]; do
    case "$1" in
        --out) out=$2; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
[ -n "$out" ] || { echo "needs --out" >&2; exit 2; }
[ -z "${RUSTFLAGS:-}${CARGO_ENCODED_RUSTFLAGS:-}" ] || { echo "RUSTFLAGS would replace the flags set here" >&2; exit 1; }
[ "$(uname -s)" = Linux ] || { echo "runs on Linux only" >&2; exit 1; }
machine=$(uname -m)
case "$machine" in
    x86_64|aarch64) target=$machine-unknown-linux-gnu ;;
    *) echo "unsupported architecture: $machine" >&2; exit 1 ;;
esac

# The sysroot.
debs="$here/sysroot/debs"
sysroot="$here/sysroot/$machine"
rm -rf "${sysroot:?}"
mkdir -p "$debs" "$sysroot"
grep "^$machine " "$here/sysroot.txt" | while read -r _ path sha256; do
    file=$(basename "$path")
    if [ ! -f "$debs/$file" ]; then
        curl -fsSL --proto '=https' --tlsv1.2 --retry 5 --connect-timeout 30 \
            --speed-limit 1000 --speed-time 60 \
            -o "$debs/$file.part" "https://archive.debian.org/debian/$path"
        mv "$debs/$file.part" "$debs/$file"
    fi
    got=$(sha256sum "$debs/$file" | cut -d' ' -f1)
    [ "$got" = "$sha256" ] || { echo "$file: SHA-256 is $got, expected $sha256" >&2; exit 1; }
    dpkg-deb -x "$debs/$file" "$sysroot"
done
# The packages' absolute links would lead to this machine's own libraries.
find "$sysroot" -type l -lname '/*' | while read -r link; do
    ln -sfn "$sysroot$(readlink "$link")" "$link"
done
# The compiler looks beside itself for libraries and start files before it
# looks in the sysroot, so the sysroot's folder is named to it first.
libraries="$sysroot/usr/lib/$machine-linux-gnu"
ln -s "$sysroot/lib/$machine-linux-gnu/libgcc_s.so.1" "$libraries/libgcc_s.so"

# These reach the target's code only, not the build scripts.
cd "$repository"
lower=$(echo "$target" | tr - _)
upper=$(echo "$lower" | tr '[:lower:]' '[:upper:]')
env "CFLAGS_$lower=--sysroot=$sysroot" \
    "CARGO_TARGET_${upper}_RUSTFLAGS=-Clink-arg=--sysroot=$sysroot -Clink-arg=-B$libraries -Clink-arg=-L$libraries" \
    cargo build --locked --release -p scryer-optical-makemkv --target "$target"
helper="${CARGO_TARGET_DIR:-target}/$target/release/scryer-optical-makemkv"

sh "$here/glibc-check.sh" "$helper" "$machine"
mkdir -p "$(dirname "$out")"
install -m 0755 "$helper" "$out"
