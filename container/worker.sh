#!/bin/sh
# Build the worker for the image, for this machine's architecture.
#
#   container/worker.sh --out FILE
#
# The image's worker is linked to glibc, unlike the static musl build in the
# release archives: it loads MakeMKV's library, libmmbd, at run time, which a
# static program cannot. It is built inside the Debian 13 image the
# Dockerfile names, so it needs no newer glibc than the distroless base has.
# The compiler is the one rust-toolchain.toml names, from this machine.
#
# Runs on Linux. Needs cargo, rustc and a container engine: docker, or the one
# CONTAINER_ENGINE names. The AWS_LC_SYS_* settings are the caller's, and
# must be set.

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
for name in USE_SYSTEM STATIC SMALL CMAKE_BUILDER PREBUILT_NASM; do
    printenv "AWS_LC_SYS_$name" > /dev/null || { echo "AWS_LC_SYS_$name is not set" >&2; exit 1; }
done
[ "$(uname -s)" = Linux ] || { echo "runs on Linux only" >&2; exit 1; }
case "$(uname -m)" in
    x86_64) target=x86_64-unknown-linux-gnu ;;
    aarch64) target=aarch64-unknown-linux-gnu ;;
    *) echo "unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac
debian=$(sed -n 's/^ARG DEBIAN=//p' "$here/Dockerfile")
[ -n "$debian" ] || { echo "the Dockerfile names no Debian image" >&2; exit 1; }

cd "$repository"
rust=$(rustc --print sysroot)
cargo_home=${CARGO_HOME:-$HOME/.cargo}
cargo fetch --locked --target "$target"
mkdir -p "$(dirname "$out")"
folder=$(cd "$(dirname "$out")" && pwd)

"${CONTAINER_ENGINE:-docker}" run --rm \
    -v "$repository:/source:ro" -v "$rust:/rust:ro" \
    -v "$cargo_home/registry:/cargo/registry:ro" -v "$cargo_home/git:/cargo/git:ro" -v "$folder:/out" \
    -e AWS_LC_SYS_USE_SYSTEM -e AWS_LC_SYS_STATIC -e AWS_LC_SYS_SMALL \
    -e AWS_LC_SYS_CMAKE_BUILDER -e AWS_LC_SYS_PREBUILT_NASM \
    -e CARGO_TERM_COLOR -e CARGO_INCREMENTAL -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target \
    -e TARGET="$target" -e NAME="$(basename "$out")" \
    "docker.io/library/$debian" sh -euc '
        export DEBIAN_FRONTEND=noninteractive PATH="/rust/bin:$PATH"
        apt-get -qq update
        apt-get -qq install -y --no-install-recommends build-essential cmake > /dev/null
        cd /source
        cargo build --locked --offline --release -p scryer-transcode-worker --target "$TARGET"
        worker="/target/$TARGET/release/scryer-transcode-worker"
        readelf -l "$worker" | grep -q "Requesting program interpreter" || { echo "the worker is not linked to glibc" >&2; exit 1; }
        install -m 0755 "$worker" "/out/$NAME"
        echo "needs $(objdump -T "$worker" | grep -o "GLIBC_[0-9.]*" | sort -Vu | tail -n 1); $(ldd --version | head -n 1)"
    '
