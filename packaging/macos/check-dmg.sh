#!/usr/bin/env bash
# Mount a built disk image read-only and check the app in it: every program
# files.json lists is there, the signature holds, the worker and ffmpeg start.
# A program that lacks an architecture Info.plist states, or is built for
# another macOS version, is a warning; with --release it is an error.
# --notarized also asks Gatekeeper and checks both stapled tickets.
set -euo pipefail

notarized=false
slices=(check)
while [ $# -gt 1 ]; do
  case "$1" in
    --notarized) notarized=true; shift ;;
    --release) slices+=(--release); shift ;;
    *) break ;;
  esac
done
[ $# -eq 1 ] || { echo "usage: check-dmg.sh [--release] [--notarized] <file.dmg>" >&2; exit 2; }
dmg="$1"
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

mount_point="$(mktemp -d)"
trap 'hdiutil detach -quiet "$mount_point" || true; rmdir "$mount_point"' EXIT
hdiutil attach -quiet -readonly -nobrowse -mountpoint "$mount_point" "$dmg"

app="$mount_point/Scryer Transcode.app"
test "$(readlink "$mount_point/Applications")" = /Applications
while IFS= read -r name; do
  test -x "$app/Contents/MacOS/$name"
  codesign --verify --strict "$app/Contents/MacOS/$name"
done < <(python3 -B "$script_dir/../files.py" programs --platform macos)
codesign --verify --deep --strict "$app"
python3 -B "$script_dir/slices.py" "${slices[@]}" "$app"
"$app/Contents/MacOS/scryer-transcode-worker" --version
ffmpeg_version="$("$app/Contents/MacOS/ffmpeg/ffmpeg" -hide_banner -version)"
echo "${ffmpeg_version%%$'\n'*}"
if [ "$notarized" = true ]; then
  xcrun stapler validate "$dmg"
  xcrun stapler validate "$app"
  spctl --assess --type execute "$app"
fi
echo "checked $(basename "$dmg")"
