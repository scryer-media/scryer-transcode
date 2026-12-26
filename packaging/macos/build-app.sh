#!/usr/bin/env bash
# Assemble Scryer Transcode.app from a staged folder (packaging/stage.sh).
#
# The bundle holds the staged programs as they are:
#
#   Contents/MacOS/scryer-transcode-tray     the menu-bar app
#   Contents/MacOS/scryer-transcode-worker   the worker, beside the tray
#   Contents/MacOS/scryer-optical-freemkv    the worker's FreeMKV helper
#   Contents/MacOS/ffmpeg/ffmpeg             Scryer's ffmpeg, where the worker looks
#   Contents/Resources/                      licences and source notes, same paths
#
# The licences are not beside the programs because macOS code signing takes
# every file under Contents/MacOS for a program.
#
# slices.py compares the programs' architectures and macOS versions with
# Info.plist: a difference is a warning, and with --release an error.
#
# The bundle gets an ad-hoc signature, enough for a local build to run;
# sign-macos.py signs it again for a release. Needs only python3 and macOS's
# own command line tools.
set -euo pipefail

usage() {
  cat >&2 <<'USAGE'
usage: build-app.sh --version X.Y.Z --stage <dir> --output <dir> [--release]

  --version  Version written into the bundle's Info.plist.
  --stage    Folder written by packaging/stage.sh for macOS.
  --output   Folder that gets "Scryer Transcode.app"; an earlier one there is replaced.
  --release  Refuse a program that is not universal as Info.plist states.
USAGE
  exit 2
}

version=""
stage=""
output_dir=""
slices=(check)

while [ $# -gt 0 ]; do
  case "$1" in
    --version) version="${2:-}"; shift 2 || usage ;;
    --stage) stage="${2:-}"; shift 2 || usage ;;
    --output) output_dir="${2:-}"; shift 2 || usage ;;
    --release) slices+=(--release); shift ;;
    -h|--help) usage ;;
    *) echo "unknown argument: $1" >&2; usage ;;
  esac
done
[ -n "$version" ] && [ -n "$stage" ] && [ -n "$output_dir" ] || usage

# The version is put into Info.plist by sed, so only plain numbers pass.
if ! [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "version must be major.minor.patch, got: $version" >&2
  exit 1
fi

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
files="$script_dir/../files.py"
python3 -B "$files" check "$stage" --platform macos
stage="$(cd "$stage" && pwd)"

mkdir -p "$output_dir"
output_dir="$(cd "$output_dir" && pwd)"
bundle="$output_dir/Scryer Transcode.app"
rm -rf "$bundle"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"

while IFS= read -r name; do
  mkdir -p "$(dirname "$bundle/Contents/MacOS/$name")"
  install -m 0755 "$stage/$name" "$bundle/Contents/MacOS/$name"
done < <(python3 -B "$files" programs --platform macos)

while IFS= read -r name; do
  mkdir -p "$(dirname "$bundle/Contents/Resources/$name")"
  install -m 0644 "$stage/$name" "$bundle/Contents/Resources/$name"
done < <(python3 -B "$files" texts "$stage" --platform macos)
install -m 0644 "$script_dir/assets/scryer-transcode.icns" "$bundle/Contents/Resources/scryer-transcode.icns"

sed -e "s/@VERSION@/$version/g" "$script_dir/Info.plist" > "$bundle/Contents/Info.plist"
plutil -lint "$bundle/Contents/Info.plist"
python3 -B "$script_dir/slices.py" "${slices[@]}" "$bundle"

python3 -B "$script_dir/sign-macos.py" app --app "$bundle"
echo "built $bundle"
