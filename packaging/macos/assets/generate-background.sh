#!/usr/bin/env bash
# Draw dmg-background.tiff, the picture behind the disk image's two icons.
#
#   generate-background.sh --wordmark <scryer-wordmark-simple.svg> [--output <file.tiff>]
#
# Not run in CI: the result is committed, so a release depends on no
# rasterizer. The Scryer wordmark is an input; "TRANSCODE" is set below it in
# a font macOS ships. Needs ImageMagick and rsvg-convert, and macOS's tiffutil.
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
wordmark=""
output="$script_dir/dmg-background.tiff"
while [ $# -gt 1 ]; do
  case "$1" in
    --wordmark) wordmark="$2"; shift 2 ;;
    --output) output="$2"; shift 2 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done
[ $# -eq 0 ] && [ -f "$wordmark" ] || { echo "needs --wordmark <svg>" >&2; exit 2; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
ink='#2d3850'

# Only the wordmark's shape is used; the ink is one dark colour, because
# Finder writes the icon names in black and the picture has to be light.
rsvg-convert -w 2400 "$wordmark" -o "$work/wordmark.png"
printf '%s' '<svg xmlns="http://www.w3.org/2000/svg" width="2400" height="300"><text x="100" y="220"' \
  ' font-family="Avenir Next" font-weight="600" font-size="200" letter-spacing="75">TRANSCODE</text></svg>' |
  rsvg-convert -o "$work/transcode.png"

draw() {
  local scale="$1" out="$2"
  local width=$((600 * scale)) height=$((400 * scale))
  # The arrow runs between the icon positions in dmg-settings.py, (140,210)
  # and (460,210); the two files change together.
  local ax=$((240 * scale)) ay=$((210 * scale)) bx=$((330 * scale)) tip=$((362 * scale))
  local shaft=$((5 * scale)) head=$((16 * scale))
  magick -size "${width}x${height}" xc:none -fill "$ink" \
    -draw "polygon $ax,$((ay - shaft)) $bx,$((ay - shaft)) $bx,$((ay - head)) $tip,$ay $bx,$((ay + head)) $bx,$((ay + shaft)) $ax,$((ay + shaft))" \
    -channel A -evaluate multiply 0.30 +channel "$work/arrow.png"
  magick "$work/wordmark.png" -trim +repage -filter Lanczos -resize "x$((20 * scale))" \
    -fill "$ink" -colorize 100 -channel A -evaluate multiply 0.65 +channel "$work/name.png"
  magick "$work/transcode.png" -trim +repage -filter Lanczos -resize "x$((9 * scale))" \
    -fill "$ink" -colorize 100 -channel A -evaluate multiply 0.65 +channel "$work/product.png"
  magick -size "${width}x${height}" gradient:'#ffffff-#eef1f6' \
    "$work/arrow.png" -compose over -composite \
    "$work/name.png" -gravity north -geometry "+0+$((36 * scale))" -composite \
    "$work/product.png" -gravity north -geometry "+0+$((64 * scale))" -composite \
    -alpha off -strip "$out"
}

draw 1 "$work/background.png"
draw 2 "$work/background@2x.png"
# One file with both sizes is how Finder finds the Retina picture.
tiffutil -cathidpicheck "$work/background.png" "$work/background@2x.png" -out "$output"
echo "wrote $output"
