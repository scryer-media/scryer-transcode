#!/usr/bin/env python3
"""Write a made-up key file, packed as FindVUK packs its own.

    findvuk-synthetic.py ZIP

For tests and for packages that ship nowhere: `findvuk-fetch.sh --from ZIP`
accepts it, so they need nothing from FindVUK's site. Its discs and keys are
counters, which open nothing. The bytes are the same every time.
"""

import sys
import zipfile

DISCS = 100_000


def rows():
    yield "; made-up entries, no disc's\r\n"
    for n in range(1, DISCS + 1):
        yield f"0x{n:040X} = SYNTHETIC_{n} (Synthetic {n}) | D | 2000-01-01 | V | 0x{n:032X} | U | 1-0x{n:032X}\r\n"


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: findvuk-synthetic.py ZIP")
    member = zipfile.ZipInfo("keydb.cfg", (2000, 1, 1, 0, 0, 0))
    member.compress_type = zipfile.ZIP_DEFLATED
    with zipfile.ZipFile(sys.argv[1], "w") as packed:
        packed.writestr(member, "".join(rows()))


if __name__ == "__main__":
    main()
