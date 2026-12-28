#!/bin/sh
# Check what a program linked to glibc needs of the machine it runs on.
#
#   container/glibc-check.sh FILE x86_64|aarch64
#
# FILE has to be started by glibc's loader for that architecture, need no
# library but glibc's own and libgcc_s, and need no newer glibc than
# container/glibc-version names. Reads the file only, on any machine. Needs
# readelf.

set -eu

[ $# -eq 2 ] || { echo "needs FILE and an architecture" >&2; exit 2; }
file=$1
case "$2" in
    x86_64) loader=/lib64/ld-linux-x86-64.so.2 ;;
    aarch64) loader=/lib/ld-linux-aarch64.so.1 ;;
    *) echo "unsupported architecture: $2" >&2; exit 2 ;;
esac
glibc=$(cat "$(dirname "$0")/glibc-version")
fail() { echo "$(basename "$file") $1" >&2; exit 1; }

readelf -lW "$file" | grep -qF "Requesting program interpreter: $loader]" || fail "is not linked to glibc for $2"
needed=$(readelf -dW "$file" | sed -n 's/.*(NEEDED).*\[\(.*\)\].*/\1/p')
others=$(printf '%s\n' "$needed" | grep -Ev '^(libc|libm|libdl|libpthread|librt)\.so\.[0-9]+$|^ld-linux-.*\.so\.[0-9]+$|^libgcc_s\.so\.1$' || true)
[ -z "$others" ] || fail "needs a library it should not: $others"
# GLIBC_ABI_* names mark features later glibc versions added, and sort last.
versions=$(readelf -VW "$file" | grep -o 'GLIBC_[0-9A-Z_.]*' | sort -Vu)
[ -n "$versions" ] || fail "names no glibc version"
newest=$(printf '%s\n' "$versions" "GLIBC_$glibc" | sort -V | tail -n 1)
[ "$newest" = "GLIBC_$glibc" ] || fail "needs $newest, newer than glibc $glibc"
echo "$(basename "$file"): needs $(printf '%s\n' "$versions" | tail -n 1) of at most GLIBC_$glibc, and $(printf '%s' "$needed" | tr '\n' ' ')"
