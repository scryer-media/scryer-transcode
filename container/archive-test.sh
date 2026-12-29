#!/bin/sh
# Test archive.sh with a made-up ffmpeg release: what each target's archive
# holds, and that nothing is packed when a check on the ffmpeg or on the Linux
# MakeMKV helper fails, or without FindVUK's key file.
#
#   container/archive-test.sh
#
# Downloads nothing. Signature checks are answered by a stand-in cosign, which
# also checks that it is asked for the one signer; every other check is the
# real one. readelf is a stand-in too, which prints
# what a stand-in helper says of itself. Needs b3sum, sha256sum or shasum, zstd, tar and jq.

set -eu

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fail() {
    echo "FAILED: $1" >&2
    exit 1
}
sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
    else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

version=$(cat "$here/ffmpeg-version")
signer="https://github.com/scryer-media/scryer-ffmpeg/.github/workflows/scryer-release.yml@refs/tags/n$version"
mkdir "$work/tools"
cat > "$work/tools/cosign" <<EOF
#!/bin/sh
[ "\$1" = verify-blob ] || exit 1
[ "\${COSIGN_REFUSES:-}" != 1 ] || { echo "no matching signatures" >&2; exit 1; }
case " \$* " in *" --certificate-identity $signer "*) ;; *) exit 1 ;; esac
case " \$* " in *" --certificate-oidc-issuer https://token.actions.githubusercontent.com "*) ;; *) exit 1 ;; esac
EOF
chmod 0755 "$work/tools/cosign"
# curl fails, so a download would be seen.
printf '#!/bin/sh\nexit 1\n' > "$work/tools/curl"
chmod 0755 "$work/tools/curl"
cat > "$work/tools/readelf" <<'EOF'
#!/bin/sh
sed -n "s/^${1%W}: //p" "$2"
EOF
chmod 0755 "$work/tools/readelf"
PATH="$work/tools:$PATH"
export PATH

# The made-up release: one archive per build and the manifest naming them.
release="$work/release"
mkdir "$release"
for build in linux-x86_64 linux-aarch64 macos-aarch64 windows-x86_64; do
    program=ffmpeg
    [ "$build" != windows-x86_64 ] || program=ffmpeg.exe
    files="$work/staged-$build"
    mkdir -p "$files/licenses/fixturelib"
    echo "a stand-in ffmpeg for $build" > "$files/$program"
    echo "ffmpeg version n$version-scryer" > "$files/version.txt"
    echo "--fixture" > "$files/scryer-configure.txt"
    echo "a licence" > "$files/COPYING.GPLv3"
    echo "a source note" > "$files/SOURCE.txt"
    echo "a library's licence" > "$files/licenses/fixturelib/LICENSE"
    archive="scryer-ffmpeg-$version-$build.tar.zst"
    tar -C "$files" -cf - . | zstd -q -o "$release/$archive"
    jq -n --arg target "$build" --arg archive "$archive" --arg binary "$program" \
        --argjson size "$(wc -c < "$release/$archive")" --arg blake3 "$(b3sum --no-names "$release/$archive")" \
        --arg sha256 "$(sha256_of "$release/$archive")" \
        --argjson binary_size "$(wc -c < "$files/$program")" --arg binary_blake3 "$(b3sum --no-names "$files/$program")" \
        '{target: $target, archive: $archive, size: $size, blake3: $blake3, sha256: $sha256,
          binary: $binary, binary_size: $binary_size, binary_blake3: $binary_blake3}'
done | jq -s --arg version "$version" \
    '{schema: "scryer.ffmpeg.release.v1", version: $version, tag: "n\($version)", artifacts: .}' > "$release/scryer-ffmpeg.json"
echo '{}' > "$release/scryer-ffmpeg.json.sigstore.json"

echo "a stand-in worker" > "$work/worker"
echo "a stand-in helper" > "$work/helper"
# helper NAME LOADER LIBRARY GLIBC: a stand-in MakeMKV helper, as readelf tells
# of a program with that loader, library and newest glibc symbol.
helper() {
    {
        [ -z "$2" ] || echo "-l:       [Requesting program interpreter: $2]"
        echo "-d:  0x0000000000000001 (NEEDED)             Shared library: [$3]"
        echo "-d:  0x0000000000000001 (NEEDED)             Shared library: [libc.so.6]"
        echo "-V:   0x0010:   Name: GLIBC_2.17  Flags: none  Version: 3"
        echo "-V:   0x0020:   Name: $4  Flags: none  Version: 2"
    } > "$work/$1"
}
glibc=$(cat "$here/glibc-version")
intel=/lib64/ld-linux-x86-64.so.2
arm=/lib/ld-linux-aarch64.so.1
helper makemkv-x86_64 "$intel" libgcc_s.so.1 "GLIBC_$glibc"
helper makemkv-aarch64 "$arm" libgcc_s.so.1 "GLIBC_$glibc"
echo "made-up notices" > "$work/notices"
mkdir "$work/keys"
echo "; a made-up key file" > "$work/keys/findvuk-keydb.cfg"
echo "made-up source and date" > "$work/keys/findvuk-keydb.txt"
pack() {
    # pack TARGET RELEASE OUT [MAKEMKV HELPER]
    target=$1 from=$2 to=$3 makemkv=${4:-}
    case "$target" in *-linux-musl) makemkv=${makemkv:-$work/makemkv-${target%%-*}} ;; esac
    set --
    [ -z "$makemkv" ] || set -- --makemkv-helper "$makemkv"
    sh "$here/archive.sh" --version 1.2.3 --target "$target" --worker "$work/worker" --helper "$work/helper" \
        --notices "$work/notices" --key-files "${KEYS:-$work/keys}" --ffmpeg-from "$from" --out "$to" "$@"
}

# What each archive holds.
for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl aarch64-apple-darwin \
              x86_64-pc-windows-msvc aarch64-pc-windows-msvc; do
    exe=
    case "$target" in *-windows-*) exe=.exe ;; esac
    said=$(pack "$target" "$release" "$work/out" 2> "$work/log") || { cat "$work/log" >&2; fail "$target was not packed"; }
    name="scryer-transcode-worker-1.2.3-$target"
    {
        printf '%s\n' "$name/LICENSE" "$name/THIRD-PARTY-NOTICES.txt" \
            "$name/findvuk-keydb.cfg" "$name/findvuk-keydb.txt" \
            "$name/scryer-optical-freemkv$exe" "$name/scryer-transcode-worker$exe"
        case "$target" in *-linux-*) echo "$name/scryer-optical-makemkv" ;; esac
        [ "$target" = aarch64-pc-windows-msvc ] || printf '%s\n' "$name/ffmpeg/COPYING.GPLv3" "$name/ffmpeg/SOURCE.txt" \
            "$name/ffmpeg/ffmpeg$exe" "$name/ffmpeg/licenses/fixturelib/LICENSE" \
            "$name/ffmpeg/scryer-configure.txt" "$name/ffmpeg/version.txt"
    } | LC_ALL=C sort > "$work/want"
    tar -tzf "$work/out/$name.tar.gz" | grep -v '/$' | LC_ALL=C sort > "$work/got"
    diff -u "$work/want" "$work/got" >&2 || fail "$target's archive holds other files"
    # Only the programs run.
    tar -tvzf "$work/out/$name.tar.gz" | grep '^-' | grep '^-rwxr-xr-x' | awk '{ print $NF }' | LC_ALL=C sort > "$work/got"
    grep -E "/(scryer-transcode-worker|scryer-optical-freemkv|scryer-optical-makemkv|ffmpeg)$exe\$" "$work/want" | diff -u - "$work/got" >&2 || fail "$target's modes"
    tar -xOzf "$work/out/$name.tar.gz" "$name/findvuk-keydb.cfg" | cmp - "$work/keys/findvuk-keydb.cfg" >&2 ||
        fail "$target's key file is another file"
    case "$target" in
        *-linux-*)
            tar -xOzf "$work/out/$name.tar.gz" "$name/scryer-optical-makemkv" | cmp - "$work/makemkv-${target%%-*}" >&2 ||
                fail "$target's MakeMKV helper is another file" ;;
    esac
    case "$target" in
        aarch64-pc-windows-msvc) wanted="$target: ships without ffmpeg" ;;
        *) wanted="$target: ships Scryer ffmpeg $version" ;;
    esac
    case "$said" in "$wanted"*) ;; *) fail "$target said: $said" ;; esac
done
got=$(tar -xOzf "$work/out/scryer-transcode-worker-1.2.3-aarch64-apple-darwin.tar.gz" \
    scryer-transcode-worker-1.2.3-aarch64-apple-darwin/ffmpeg/ffmpeg)
[ "$got" = "a stand-in ffmpeg for macos-aarch64" ] || fail "another platform's ffmpeg was packed"

# What fails a check is not packed, and no archive is left.
refused() {
    # refused WHAT RELEASE SAYING [MAKEMKV HELPER [TARGET]]
    if pack "${5:-x86_64-unknown-linux-musl}" "$2" "$work/refused" "${4:-}" > /dev/null 2> "$work/log"; then fail "$1 was packed"; fi
    grep -q "$3" "$work/log" || { cat "$work/log" >&2; fail "$1 was refused for another reason"; }
    [ -z "$(ls -A "$work/refused" 2>/dev/null)" ] || fail "$1 left an archive"
}
COSIGN_REFUSES=1
export COSIGN_REFUSES
refused "a manifest with a wrong signature" "$release" "no matching signatures"
unset COSIGN_REFUSES

archive="scryer-ffmpeg-$version-linux-x86_64.tar.zst"
cp -R "$release" "$work/tampered"
size=$(wc -c < "$release/$archive")
{ head -c "$((size - 1))" "$release/$archive"; printf 'x'; } > "$work/tampered/$archive"
refused "an archive with other bytes" "$work/tampered" "wrong BLAKE3"

cp -R "$release" "$work/other-binary"
jq '.artifacts[].binary_blake3 = ("0" * 64)' "$release/scryer-ffmpeg.json" > "$work/other-binary/scryer-ffmpeg.json"
refused "an ffmpeg with other bytes" "$work/other-binary" "ffmpeg has the wrong BLAKE3"

cp -R "$release" "$work/older"
jq '.version = "9.1-scryer.1" | .tag = "n9.1-scryer.1"' "$release/scryer-ffmpeg.json" > "$work/older/scryer-ffmpeg.json"
refused "another release's manifest" "$work/older" "the manifest is for"

mkdir "$work/none"
refused "a release that is not there" "$work/none" "scryer-ffmpeg.json"

# Nor is an archive made without FindVUK's key file, or without its source.
for missing in findvuk-keydb.cfg findvuk-keydb.txt; do
    KEYS="$work/without-$missing"
    cp -R "$work/keys" "$KEYS"
    : > "$KEYS/$missing"
    refused "an empty $missing" "$release" "no file, or an empty one, at '$KEYS/$missing'"
    rm "$KEYS/$missing"
    refused "an archive without $missing" "$release" "no file, or an empty one, at '$KEYS/$missing'"
done
unset KEYS

# Nor is a MakeMKV helper that could not load the library, or not everywhere
# the ffmpeg runs.
helper static "" libgcc_s.so.1 "GLIBC_$glibc"
refused "a static MakeMKV helper" "$release" "is not linked to glibc for x86_64" "$work/static"
helper musl /lib/ld-musl-x86_64.so.1 libgcc_s.so.1 "GLIBC_$glibc"
refused "a MakeMKV helper linked to musl" "$release" "is not linked to glibc for x86_64" "$work/musl"
refused "another architecture's MakeMKV helper" "$release" "is not linked to glibc for x86_64" "$work/makemkv-aarch64"
helper newer "$intel" libgcc_s.so.1 "GLIBC_${glibc%.*}.$((${glibc#*.} + 1))"
refused "a MakeMKV helper that needs a newer glibc" "$release" "newer than glibc $glibc" "$work/newer"
helper abi "$intel" libgcc_s.so.1 GLIBC_ABI_DT_RELR
refused "a MakeMKV helper that needs a newer loader" "$release" "newer than glibc $glibc" "$work/abi"
helper library "$intel" libssl.so.3 "GLIBC_$glibc"
refused "a MakeMKV helper that needs another library" "$release" "needs a library it should not: libssl.so.3" "$work/library"
refused "a Linux archive without a MakeMKV helper" "$release" "no MakeMKV helper" "$work/not-there"
refused "a MakeMKV helper for macOS" "$release" "has no MakeMKV helper" "$work/makemkv-aarch64" aarch64-apple-darwin
echo "archive.sh: every check passed"
