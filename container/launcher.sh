#!/bin/sh
# Entry point of the all-in-one image: reports the GPU devices the
# container can see, checks that the bundled ffmpeg runs, then becomes the
# worker. The worker runs its own hardware probes; this only makes a
# missing device or a broken ffmpeg plain in the container log.
#
# Arguments are passed to the worker. The enrolment string is read from
# the file named by SCRYER_TRANSCODE_ENROL_FILE (a mounted secret), never
# from an argument or the environment itself.
set -eu

ffmpeg="${SCRYER_TRANSCODE_FFMPEG:-/usr/lib/jellyfin-ffmpeg/ffmpeg}"
state="${SCRYER_TRANSCODE_STATE:-/var/lib/scryer-transcode/state}"
scratch="${SCRYER_TRANSCODE_SCRATCH:-/scratch}"

say() { printf 'launcher: %s\n' "$*" >&2; }

devices=0
for d in /dev/dri/renderD*; do
    [ -e "$d" ] || continue
    devices=$((devices + 1))
    if [ -r "$d" ] && [ -w "$d" ]; then
        say "render node $d"
    else
        say "render node $d is not readable and writable by uid $(id -u); add the container to its group"
    fi
done
if [ -e /dev/nvidiactl ]; then
    devices=$((devices + 1))
    say "NVIDIA devices present"
fi
if [ "$devices" -eq 0 ]; then
    say "no GPU devices are visible in the container; only software encoders can run"
fi

if [ ! -x "$ffmpeg" ]; then
    say "ffmpeg not found at $ffmpeg"
    exit 78
fi
if ! version="$("$ffmpeg" -hide_banner -version 2>/dev/null | head -n 1)"; then
    say "ffmpeg at $ffmpeg does not run"
    exit 78
fi
say "$version"

set -- --image --ffmpeg "$ffmpeg" --state "$state" --scratch "$scratch" "$@"
# Given on every start: the worker ignores the string it enrolled with and
# enrols again when the file holds a new one.
if [ -n "${SCRYER_TRANSCODE_ENROL_FILE:-}" ]; then
    set -- "$@" --enrol-file "$SCRYER_TRANSCODE_ENROL_FILE"
fi
exec /usr/local/bin/scryer-transcode-worker "$@"
