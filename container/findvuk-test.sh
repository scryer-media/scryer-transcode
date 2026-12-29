#!/bin/sh
# Test findvuk-fetch.sh with made-up key files: what it writes, and that a
# file that fails a check, or no answer from the site, leaves nothing.
#
#   container/findvuk-test.sh
#
# Downloads nothing: curl is a stand-in. Needs python3 and b3sum.

set -eu

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fail() {
    echo "FAILED: $1" >&2
    exit 1
}
site=https://fvonline-db.bplaced.net/
mkdir "$work/tools"
# curl answers as the site does: the page names EXPORT, which is GOOD's bytes.
cat > "$work/tools/curl" <<'EOF'
#!/bin/sh
[ -n "${EXPORT:-}" ] || exit 22
case " $* " in *" --proto =https "*) ;; *) exit 1 ;; esac
out= url=
while [ $# -gt 0 ]; do
    case "$1" in -o) out=$2; shift ;; https://*) url=$1 ;; esac
    shift
done
case "$url" in
    */fv_download.php*) printf '%s' "$EXPORT" ;;
    "$EXPORT") cp "$GOOD" "$out" ;;
    *) exit 1 ;;
esac
EOF
chmod 0755 "$work/tools/curl"
PATH="$work/tools:$PATH"
GOOD="$work/good.zip"
export PATH GOOD
python3 -I "$here/findvuk-synthetic.py" "$GOOD"

accepted() {
    # accepted WHAT SOURCE [OPTION...]
    what=$1 source=$2
    shift 2
    rm -rf "$work/out"
    sh "$here/findvuk-fetch.sh" --out "$work/out" "$@" > /dev/null 2> "$work/log" || { cat "$work/log" >&2; fail "$what was refused"; }
    [ "$(ls -A "$work/out" | tr '\n' ' ')" = "findvuk-keydb.cfg findvuk-keydb.txt " ] || fail "$what left other files"
    python3 -I -c 'import sys, zipfile; sys.stdout.buffer.write(zipfile.ZipFile(sys.argv[1]).read("keydb.cfg"))' "$GOOD" |
        cmp - "$work/out/findvuk-keydb.cfg" >&2 || fail "$what was changed"
    {
        echo "FindVUK's community key file, findvuk-keydb.cfg"
        echo "Source: $source"
        echo "Date: 2000-01-01"
        echo "Disc entries: 100000"
        echo "BLAKE3: $(b3sum --no-names "$work/out/findvuk-keydb.cfg")"
    } | diff -u - "$work/out/findvuk-keydb.txt" >&2 || fail "$what was described wrongly"
}
refused() {
    # refused WHAT SAYING [OPTION...]
    what=$1 saying=$2
    shift 2
    # One that is there from before does not stay either.
    mkdir -p "$work/refused"
    echo old > "$work/refused/findvuk-keydb.cfg"
    if sh "$here/findvuk-fetch.sh" --out "$work/refused" "$@" > /dev/null 2> "$work/log"; then fail "$what was accepted"; fi
    grep -qF -- "$saying" "$work/log" || { cat "$work/log" >&2; fail "$what was refused for another reason"; }
    # What a line holds is never told.
    if grep -qE 'SYNTHETIC|0x[0-9A-F]' "$work/log"; then fail "$what was told with a line of the file"; fi
    [ -z "$(ls -A "$work/refused")" ] || fail "$what left a file"
}

accepted "a good file" "a file given to findvuk-fetch.sh" --from "$GOOD"
EXPORT="${site}export/keydb_eng.zip"
export EXPORT
accepted "a good download" "$site"
EXPORT=https://elsewhere.invalid/keydb_eng.zip
refused "an export on another site" "did not name an export of its own"
EXPORT=
refused "a site that does not answer" "did not answer"
refused "a file that is not there" "no file at" --from "$work/not-there"

# bad KIND: the good file with one thing wrong, in KIND.zip.
bad() {
    python3 -I - "$GOOD" "$work/$1.zip" "$1" <<'EOF'
import sys, zipfile
good, out, kind = sys.argv[1:]
with zipfile.ZipFile(good) as packed:
    member = packed.infolist()[0]
    text = packed.read(member)
row = text.splitlines(keepends=True)[1]
name, more = "keydb.cfg", {}
match kind:
    case "other-member":
        name = "readme.cfg"
    case "second-member":
        more = {"extra.cfg": b"extra"}
    case "small":
        text = text[:text.index(b"\n", 1 << 20) + 1]
    case "large":
        text += (b";" + b" " * 60000 + b"\n") * ((128 << 20) // 60000)
    case "few":
        # Large enough by its lines, with one disc fewer than the floor.
        text = text[:text.rindex(b"\r\n", 0, -2) + 2] + row
    case "form":
        text += b"<html>not a key file</html>\r\n"
    case "short-hash":
        text += row.replace(b"0x00", b"0x", 1)
    case "no-field":
        text += row.split(b" | ")[0] + b"\r\n"
    case "long-line":
        text += b"; " + b"x" * (64 << 10) + b"\r\n"
    case "not-utf8":
        text += b"; \xff\r\n"
    case "control":
        text += b"; \x1b[0m\r\n"
    case "cut-off":
        text = text[:-20]
    case _:
        sys.exit(f"no such kind: {kind}")
member = zipfile.ZipInfo(name, member.date_time)
member.compress_type = zipfile.ZIP_DEFLATED
with zipfile.ZipFile(out, "w") as packed:
    packed.writestr(member, text)
    for name, content in more.items():
        packed.writestr(name, content)
EOF
}
while read -r kind saying; do
    bad "$kind"
    refused "$kind" "$saying" --from "$work/$kind.zip"
done <<'EOF'
other-member does not hold keydb.cfg alone
second-member does not hold keydb.cfg alone
small unpacks to fewer than
large unpacks to more than
few has entries for fewer than 100000 discs
form has a line of another form: line 100002
short-hash has a line of another form: line 100002
no-field has a line of another form: line 100002
long-line has a line over 65536 bytes: line 100002
not-utf8 has a line that is not UTF-8: line 100002
control has a line with a control character: line 100002
cut-off ends inside a line: line 100001
EOF
echo "<html>try again later</html>" > "$work/page.zip"
refused "a page in place of the archive" "is not a whole ZIP archive" --from "$work/page.zip"
head -c "$(($(wc -c < "$GOOD") / 2))" "$GOOD" > "$work/half.zip"
refused "half an archive" "is not a whole ZIP archive" --from "$work/half.zip"
echo "findvuk-fetch.sh: every check passed"
