#!/usr/bin/env python3
"""Check a download of FindVUK's key file and unpack it.

    findvuk-check.py ZIP OUT

ZIP is the export as its site publishes it: one member, keydb.cfg. OUT gets
the member's bytes, unchanged. Prints the member's date and how many discs the
file has entries for. The download is not pinned, so what is checked is that it
is a whole key file of the known form: its size, UTF-8 lines of bounded length
that are each a disc's entry, a global key's or a comment, and a floor of discs
well below what the site has. The helper reads at most MAX_BYTES
(freemkv-keysources, MAX_KEYDB_BYTES).

A refusal names the file, a size or count, and a line's number, never what a
line holds. OUT is written as the lines are checked: after a refusal it is
incomplete, and the caller drops it (findvuk-fetch.sh).
"""

import datetime
import enum
from pathlib import Path
import re
import sys
import zipfile
import zlib

MEMBER = "keydb.cfg"
MIN_BYTES = 4 << 20
MAX_BYTES = 128 << 20
MAX_LINE_BYTES = 64 << 10
MIN_DISCS = 100_000
READ_BYTES = 1 << 20

DISC = re.compile(r"0x([0-9A-Fa-f]{40}) = .*\| [DIMUV] \|")
GLOBAL = re.compile(r"\| (?:DK|PK|HC|HC2) \|")
CONTROL = re.compile(r"[\x00-\x08\x0a-\x1f\x7f]")


class Problem(enum.Enum):
    NOT_A_ZIP = "is not a whole ZIP archive"
    OTHER_MEMBERS = f"does not hold {MEMBER} alone"
    NO_DATE = f"has no valid date for {MEMBER}"
    TOO_SMALL = f"unpacks to fewer than {MIN_BYTES} bytes"
    TOO_LARGE = f"unpacks to more than {MAX_BYTES} bytes"
    TOO_FEW_DISCS = f"has entries for fewer than {MIN_DISCS} discs"
    LONG_LINE = f"has a line over {MAX_LINE_BYTES} bytes"
    NOT_UTF8 = "has a line that is not UTF-8"
    CONTROL_CHARACTER = "has a line with a control character"
    UNKNOWN_LINE = "has a line of another form"
    CUT_OFF = "ends inside a line"


class Refused(Exception):
    def __init__(self, problem, line=None):
        super().__init__(problem.value if line is None else f"{problem.value}: line {line}")
        self.problem = problem


def lines(member, out):
    """Each line of the member without its ending, written to out as it is read."""
    size, count, rest = 0, 0, b""
    while chunk := member.read(READ_BYTES):
        size += len(chunk)
        if size > MAX_BYTES:
            raise Refused(Problem.TOO_LARGE)
        out.write(chunk)
        *whole, rest = (rest + chunk).split(b"\n")
        for line in whole:
            count += 1
            yield count, line.removesuffix(b"\r")
        if len(rest) > MAX_LINE_BYTES:
            raise Refused(Problem.LONG_LINE, count + 1)
    if rest:
        raise Refused(Problem.CUT_OFF, count + 1)
    if size < MIN_BYTES:
        raise Refused(Problem.TOO_SMALL)


def disc_of(number, line):
    """The disc a line is the entry of, or None for a line that is no disc's."""
    if len(line) > MAX_LINE_BYTES:
        raise Refused(Problem.LONG_LINE, number)
    try:
        text = line.decode("utf-8")
    except UnicodeDecodeError:
        raise Refused(Problem.NOT_UTF8, number) from None
    if CONTROL.search(text):
        raise Refused(Problem.CONTROL_CHARACTER, number)
    if entry := DISC.match(text):
        return bytes.fromhex(entry[1])
    if not text.strip() or text.startswith((";", "#")) or GLOBAL.match(text):
        return None
    raise Refused(Problem.UNKNOWN_LINE, number)


def unpack(archive, out):
    """Check the archive, write its key file, and return its date and disc count."""
    try:
        with zipfile.ZipFile(archive) as packed:
            members = packed.infolist()
            if [m.filename for m in members] != [MEMBER]:
                raise Refused(Problem.OTHER_MEMBERS)
            try:
                date = datetime.date(*members[0].date_time[:3])
            except ValueError:
                raise Refused(Problem.NO_DATE) from None
            with packed.open(members[0]) as member, open(out, "wb") as unpacked:
                discs = {disc_of(number, line) for number, line in lines(member, unpacked)}
    # An encrypted member is a RuntimeError, another compression a
    # NotImplementedError, which is one too.
    except (zipfile.BadZipFile, zlib.error, EOFError, RuntimeError):
        raise Refused(Problem.NOT_A_ZIP) from None
    discs.discard(None)
    if len(discs) < MIN_DISCS:
        raise Refused(Problem.TOO_FEW_DISCS)
    return date, len(discs)


def main():
    if len(sys.argv) != 3:
        sys.exit("usage: findvuk-check.py ZIP OUT")
    archive, out = map(Path, sys.argv[1:])
    try:
        date, discs = unpack(archive, out)
    except Refused as refused:
        sys.exit(f"{archive}: {archive.stat().st_size} bytes: {refused}")
    print(date.isoformat(), discs)


if __name__ == "__main__":
    main()
