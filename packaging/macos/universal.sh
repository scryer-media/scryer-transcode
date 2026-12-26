#!/usr/bin/env bash
# Join each program's Apple silicon and Intel build into one universal program.
#
#   universal.sh --arm64 <dir> --x86-64 <dir> --out <dir>
#
# Each folder holds the built scryer-transcode-tray, scryer-transcode-worker
# and scryer-optical-freemkv of its architecture. --out must be new or empty.
# The ffmpeg is universal as its release publishes it.
set -euo pipefail

usage() {
  echo "usage: universal.sh --arm64 <dir> --x86-64 <dir> --out <dir>" >&2
  exit 2
}

arm64=""
x86_64=""
out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --arm64) arm64="${2:-}"; shift 2 || usage ;;
    --x86-64) x86_64="${2:-}"; shift 2 || usage ;;
    --out) out="${2:-}"; shift 2 || usage ;;
    *) usage ;;
  esac
done
[ -n "$arm64" ] && [ -n "$x86_64" ] && [ -n "$out" ] || usage
if [ -d "$out" ] && [ -n "$(ls -A "$out")" ]; then
  echo "$out is not empty" >&2
  exit 1
fi

mkdir -p "$out"
for name in scryer-transcode-tray scryer-transcode-worker scryer-optical-freemkv; do
  # Naming the architectures refuses a build that is not what its folder says.
  lipo -create -arch arm64 "$arm64/$name" -arch x86_64 "$x86_64/$name" -output "$out/$name"
done
echo "joined the programs in $out"
