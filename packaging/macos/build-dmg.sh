#!/usr/bin/env bash
# Put an assembled Scryer Transcode.app in the disk image people download.
#
# dmgbuild writes the window layout directly, so the result does not depend on
# a logged-in Finder. It is installed from dmgbuild-requirements.txt, pinned by
# hash, unless --venv names a virtualenv that has it.
#
# --plain writes the image with hdiutil alone: the app and a link to
# /Applications, without the background and icon positions. It downloads
# nothing and is for local builds; releases do not use it.
#
# The app is copied as it is. Signing the image is a later step, because the
# signature covers the finished image.
set -euo pipefail

usage() {
  cat >&2 <<'USAGE'
usage: build-dmg.sh --app <path/to/Scryer Transcode.app> --output <file.dmg> [--venv <dir> | --plain]

  --app     The assembled bundle.
  --output  Disk image to write; an existing file is replaced.
  --venv    Virtualenv for the pinned dmgbuild; made there when absent.
            Default: a temporary one.
  --plain   Local builds: hdiutil only, no window layout.
USAGE
  exit 2
}

app=""
output=""
venv=""
plain=false

while [ $# -gt 0 ]; do
  case "$1" in
    --app) app="${2:-}"; shift 2 || usage ;;
    --output) output="${2:-}"; shift 2 || usage ;;
    --venv) venv="${2:-}"; shift 2 || usage ;;
    --plain) plain=true; shift ;;
    -h|--help) usage ;;
    *) echo "unknown argument: $1" >&2; usage ;;
  esac
done
[ -n "$app" ] && [ -n "$output" ] || usage

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
assets_dir="$script_dir/assets"
while IFS= read -r name; do
  if [ ! -x "$app/Contents/MacOS/$name" ]; then
    echo "bundle is missing Contents/MacOS/$name: $app" >&2
    exit 1
  fi
done < <(python3 -B "$script_dir/../files.py" programs --platform macos)

app="$(cd "$(dirname "$app")" && pwd)/$(basename "$app")"
output="$(cd "$(dirname "$output")" && pwd)/$(basename "$output")"

scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT

if [ "$plain" = true ]; then
  mkdir "$scratch/image"
  ditto "$app" "$scratch/image/$(basename "$app")"
  ln -s /Applications "$scratch/image/Applications"
  hdiutil create -quiet -ov -fs HFS+ -format UDZO -volname "Scryer Transcode" \
    -srcfolder "$scratch/image" "$output"
else
  [ -n "$venv" ] || venv="$scratch/venv"
  if [ ! -x "$venv/bin/dmgbuild" ]; then
    python3 -m venv "$venv"
    "$venv/bin/python" -m pip install --quiet --require-hashes \
      -r "$script_dir/dmgbuild-requirements.txt"
  fi
  rm -f "$output"
  "$venv/bin/dmgbuild" \
    --settings "$script_dir/dmg-settings.py" \
    -D "app=$app" \
    -D "assets=$assets_dir" \
    "Scryer Transcode" \
    "$output"
fi

test -s "$output"
echo "built $output"
