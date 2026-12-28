#!/bin/sh
# Fetch MakeMKV's pinned release archives (makemkv.txt).
#
#   container/makemkv-fetch.sh [--out DIR]
#
# Downloads each archive into DIR, default container/makemkv, and fails
# unless its SHA-256 is the recorded one. An archive already there is
# checked, not fetched again. Both hold every architecture. Needs curl, and
# sha256sum or shasum.

set -eu

here=$(cd "$(dirname "$0")" && pwd)
out="$here/makemkv"

while [ $# -gt 0 ]; do
    case "$1" in
        --out) out=$2; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
    else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

mkdir -p "$out"
grep -v '^[[:space:]]*\(#\|$\)' "$here/makemkv.txt" | while read -r file sha256 _; do
    if [ ! -f "$out/$file" ]; then
        # A release that a later one has replaced moves to old/. A transfer
        # that stalls is given up on after a minute under 1 kB/s.
        for folder in download download/old; do
            if curl -fsSL --proto '=https' --tlsv1.2 --retry 3 --connect-timeout 30 \
                --speed-limit 1000 --speed-time 60 \
                -o "$out/$file.part" "https://www.makemkv.com/$folder/$file"; then
                mv "$out/$file.part" "$out/$file"
                break
            fi
        done
        [ -f "$out/$file" ] || { echo "$file: could not be downloaded" >&2; exit 1; }
    fi
    got=$(sha256_of "$out/$file")
    if [ "$got" != "$sha256" ]; then
        echo "$file: SHA-256 is $got, expected $sha256" >&2
        exit 1
    fi
    echo "$file $got"
done
