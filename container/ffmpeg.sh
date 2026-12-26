#!/bin/sh
# Get the released Scryer ffmpeg the image and the worker archives carry, and
# verify it.
#
#   container/ffmpeg.sh [--version VERSION] [--arch amd64|arm64 | --target TARGET]
#                       [--out DIR] [--from DIR]
#
# VERSION defaults to the one container/ffmpeg-version names; the release is
# tag n<VERSION> of scryer-media/scryer-ffmpeg on GitHub. --arch names one of
# the image's architectures, by default the machine's; --target one of the
# release's builds instead: linux-x86_64, linux-aarch64, macos-aarch64,
# macos-x86_64, macos-universal or
# windows-x86_64. Writes the release archive's files (ffmpeg, or ffmpeg.exe
# for Windows, its licences and source notes) to DIR, which must be new or
# empty; it defaults to container/ffmpeg/<arch>, and must be given with
# --target.
#
# Nothing is trusted before it is checked:
#
#   - scryer-ffmpeg.json, the release's manifest, must carry a Sigstore
#     signature (scryer-ffmpeg.json.sigstore.json) made by that repository's
#     release workflow at that version's tag;
#   - the manifest must name this version and tag;
#   - the archive must have the size, BLAKE3 and SHA-256 the manifest
#     records, and the ffmpeg inside it the size and BLAKE3.
#
# --from DIR takes the three release files from a folder instead of
# downloading them; every check still runs. Needs cosign, b3sum, sha256sum
# or shasum, zstd, tar and jq, and curl unless --from is given.

set -eu

here=$(cd "$(dirname "$0")" && pwd)
repository=scryer-media/scryer-ffmpeg
workflow=.github/workflows/scryer-release.yml
version=
arch=
target=
out=
from=

while [ $# -gt 0 ]; do
    case "$1" in
        --version) version=$2; shift 2 ;;
        --arch) arch=$2; shift 2 ;;
        --target) target=$2; shift 2 ;;
        --out) out=$2; shift 2 ;;
        --from) from=$2; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
[ -n "$version" ] || version=$(cat "$here/ffmpeg-version")
if ! printf '%s\n' "$version" | grep -Eq '^[0-9]+(\.[0-9]+)*-scryer\.[0-9]+$'; then
    echo "version $version is not <base>-scryer.<n>" >&2
    exit 1
fi
tag="n$version"
program=ffmpeg
if [ -n "$target" ]; then
    [ -z "$arch" ] || { echo "--arch and --target exclude each other" >&2; exit 2; }
    [ -n "$out" ] || { echo "--target needs --out" >&2; exit 2; }
    case "$target" in
        linux-x86_64|linux-aarch64|macos-aarch64|macos-x86_64|macos-universal) ;;
        windows-x86_64) program=ffmpeg.exe ;;
        *) echo "unsupported target: $target" >&2; exit 2 ;;
    esac
else
    [ -n "$arch" ] || arch=$(uname -m)
    case "$arch" in
        amd64|x86_64) arch=amd64 target=linux-x86_64 ;;
        arm64|aarch64) arch=arm64 target=linux-aarch64 ;;
        *) echo "unsupported architecture: $arch" >&2; exit 2 ;;
    esac
    [ -n "$out" ] || out="$here/ffmpeg/$arch"
fi
if [ -d "$out" ] && [ -n "$(ls -A "$out")" ]; then
    echo "$out is not empty" >&2
    exit 1
fi
for t in cosign b3sum zstd tar jq; do
    command -v "$t" >/dev/null 2>&1 || { echo "needs $t, which is not installed" >&2; exit 1; }
done
sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
    else shasum -a 256 "$1" | cut -d' ' -f1; fi
}
size_of() {
    wc -c < "$1" | tr -d ' '
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
get() {
    if [ -n "$from" ]; then
        cp "$from/$1" "$work/$1"
    else
        curl -fsSL --proto '=https' --tlsv1.2 -o "$work/$1" \
            "https://github.com/$repository/releases/download/$tag/$1"
    fi
}

# The manifest, and who signed it. The signer is fixed here; nothing in the
# manifest chooses it.
get scryer-ffmpeg.json
get scryer-ffmpeg.json.sigstore.json
cosign verify-blob --bundle "$work/scryer-ffmpeg.json.sigstore.json" \
    --certificate-identity "https://github.com/$repository/$workflow@refs/tags/$tag" \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com \
    "$work/scryer-ffmpeg.json" > /dev/null
manifest="$work/scryer-ffmpeg.json"
field() {
    jq -er "$1" "$manifest"
}
[ "$(field .schema)" = scryer.ffmpeg.release.v1 ] || { echo "unknown manifest schema: $(field .schema)" >&2; exit 1; }
[ "$(field .version)" = "$version" ] && [ "$(field .tag)" = "$tag" ] || {
    echo "the manifest is for $(field .tag), not $tag" >&2
    exit 1
}
entry=".artifacts[] | select(.target == \"$target\")"
[ "$(jq "[$entry] | length" "$manifest")" = 1 ] || { echo "the release has no $target build" >&2; exit 1; }
archive=$(field "$entry | .archive")
case "$archive" in
    */*|.*|"") echo "unexpected archive name: $archive" >&2; exit 1 ;;
esac

# The archive, against the verified manifest.
get "$archive"
[ "$(size_of "$work/$archive")" = "$(field "$entry | .size")" ] || { echo "$archive has the wrong size" >&2; exit 1; }
[ "$(b3sum --no-names "$work/$archive")" = "$(field "$entry | .blake3")" ] || { echo "$archive has the wrong BLAKE3" >&2; exit 1; }
[ "$(sha256_of "$work/$archive")" = "$(field "$entry | .sha256")" ] || { echo "$archive has the wrong SHA-256" >&2; exit 1; }

# Its files: regular files and folders only, nothing outside the folder.
mkdir "$work/files"
if zstd -dc "$work/$archive" | tar -tvf - | grep -Ev '^[-d]' | grep -q .; then
    echo "$archive holds something other than files and folders" >&2
    exit 1
fi
if zstd -dc "$work/$archive" | tar -tf - | grep -E '^/|(^|/)\.\.(/|$)' | grep -q .; then
    echo "$archive holds a path outside its folder" >&2
    exit 1
fi
zstd -dc "$work/$archive" | tar -xf - -C "$work/files"
binary=$(field "$entry | .binary")
[ "$binary" = "$program" ] && [ -f "$work/files/$program" ] || { echo "$archive has no $program" >&2; exit 1; }
[ "$(size_of "$work/files/$program")" = "$(field "$entry | .binary_size")" ] || { echo "$program has the wrong size" >&2; exit 1; }
[ "$(b3sum --no-names "$work/files/$program")" = "$(field "$entry | .binary_blake3")" ] || { echo "$program has the wrong BLAKE3" >&2; exit 1; }

mkdir -p "$out"
cp -R "$work/files/." "$out/"
chmod 0755 "$out/$program"
echo "ffmpeg $version ($target) in $out"
