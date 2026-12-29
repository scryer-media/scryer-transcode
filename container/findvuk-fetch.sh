#!/bin/sh
# Get FindVUK's community key file, which every release ships with the worker.
#
#   container/findvuk-fetch.sh [--out DIR] [--from ZIP]
#
# Writes into DIR, default container/findvuk:
#
#   findvuk-keydb.cfg   the key file, as its site publishes it, unpacked: the
#                       FreeMKV helper seeks in it and cannot read a packed one
#   findvuk-keydb.txt   where it is from, its date, how many discs it has
#                       entries for, and its BLAKE3
#
# The site makes a new file as entries arrive, so none is pinned: the
# download is checked instead (findvuk-check.py), and one that fails leaves
# nothing in DIR and ends this with an error. --from takes the ZIP archive
# from a file instead of downloading it, with the same checks. The worker
# itself never downloads one. Needs curl, python3 and b3sum.

set -eu
umask 022

here=$(cd "$(dirname "$0")" && pwd)
site=https://fvonline-db.bplaced.net/
out="$here/findvuk"
from=

while [ $# -gt 0 ]; do
    case "$1" in
        --out|--from) [ $# -ge 2 ] || { echo "$1 needs a value" >&2; exit 2; } ;;
    esac
    case "$1" in
        --out) out=$2; shift 2 ;;
        --from) from=$2; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

mkdir -p "$out"
rm -f "$out/findvuk-keydb.cfg" "$out/findvuk-keydb.txt"
work=$(mktemp -d "$out/.fetch.XXXXXX")
trap 'rm -rf "$work"' EXIT
trap 'exit 1' HUP INT TERM

if [ -n "$from" ]; then
    source="a file given to findvuk-fetch.sh"
    archive=$from
    [ -f "$archive" ] || { echo "no file at '$archive'" >&2; exit 1; }
else
    source=$site
    archive="$work/keydb.zip"
    get() {
        curl -fsS --proto '=https' --tlsv1.2 --retry 3 --connect-timeout 30 \
            --speed-limit 1000 --speed-time 60 "$@"
    }
    # The page answers with where the current export is, which is followed
    # only on the same site.
    export=$(get -o /dev/null -w '%{redirect_url}' "${site}fv_download.php?lang=eng") ||
        { echo "$site did not answer for its key file" >&2; exit 1; }
    case "$export" in
        "$site"*) ;;
        *) echo "$site did not name an export of its own" >&2; exit 1 ;;
    esac
    get --max-filesize 67108864 -o "$archive" "$export" ||
        { echo "the key file could not be downloaded from $site" >&2; exit 1; }
fi

checked=$(python3 -I "$here/findvuk-check.py" "$archive" "$work/findvuk-keydb.cfg")
blake3=$(b3sum --no-names "$work/findvuk-keydb.cfg")
cat > "$work/findvuk-keydb.txt" <<EOF
FindVUK's community key file, findvuk-keydb.cfg
Source: $source
Date: ${checked% *}
Disc entries: ${checked#* }
BLAKE3: $blake3
EOF
mv "$work/findvuk-keydb.txt" "$work/findvuk-keydb.cfg" "$out/"
echo "findvuk-keydb.cfg of ${checked% *}, ${checked#* } discs, BLAKE3 $blake3"
