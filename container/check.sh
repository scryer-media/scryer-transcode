#!/bin/sh
# Start the image's programs, without a disc, a drive or a registration.
#
#   container/check.sh IMAGE ARCH
#
# IMAGE is a local or a published image; ARCH is amd64 or arm64, this
# machine's own. Starts the worker, ffmpeg and makemkvcon, and loads
# MakeMKV's library into the worker's MakeMKV helper. Nothing has a network or can write.
# Needs docker, or the container engine CONTAINER_ENGINE names.

set -eu

[ $# -eq 2 ] || { echo "needs IMAGE and ARCH" >&2; exit 2; }
image=$1 arch=$2
start() {
    # start PROGRAM [ENGINE OPTION...] -- [ARGUMENT...]
    program=$1; shift
    options=
    while [ "$1" != -- ]; do options="$options $1"; shift; done
    shift
    # shellcheck disable=SC2086
    "${CONTAINER_ENGINE:-docker}" run --rm --network none --read-only --platform "linux/$arch" \
        $options --entrypoint "$program" "$image" "$@"
}

start /usr/local/bin/scryer-transcode-worker -- --version
start /opt/scryer/bin/ffmpeg -- -hide_banner -version

# Without arguments makemkvcon prints its usage and exits 1.
status=0
usage=$(start /usr/bin/makemkvcon -- 2>&1) || status=$?
printf '%s\n' "$usage" | sed -n 1,5p
case "$status:$usage" in
    1:"Use: makemkvcon "*) ;;
    *) echo "makemkvcon did not start (exit $status)" >&2; exit 1 ;;
esac

# The loader resolves the helper with MakeMKV's library, and the libcurl
# makemkvcon loads, added, symbols included, as `ldd -r` does, and starts
# nothing. A static helper, which cannot load a library, prints no such list.
loaded=$(start /usr/local/bin/scryer-optical-makemkv \
    -e LD_TRACE_LOADED_OBJECTS=1 -e LD_WARN=yes -e LD_BIND_NOW=yes \
    -e LD_PRELOAD=/usr/bin/../lib/libmmbd.so.0:libcurl.so.4 -- 2>&1) || true
printf '%s\n' "$loaded"
for library in libmmbd.so.0 libcurl.so.4; do
    printf '%s\n' "$loaded" | grep -q "/$library (0x" || { echo "the MakeMKV helper cannot load $library" >&2; exit 1; }
done
if printf '%s\n' "$loaded" | grep -E 'not found|undefined symbol|cannot be preloaded' >&2; then
    echo "a library does not resolve" >&2
    exit 1
fi
