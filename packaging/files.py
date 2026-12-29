#!/usr/bin/env python3
"""What the desktop installers hold, and the check that a folder holds it.

    files.py check DIR --platform macos|windows
    files.py programs --platform macos|windows
    files.py texts DIR --platform macos|windows
    files.py ffmpeg --platform macos|windows

files.json is the one list both installers are made from. Its paths are the
paths in the staged folder stage.sh writes: `programs` run (Windows adds
.exe), `texts` are licences, source notes and FindVUK's key file with its
source and date, which the worker reads, and every file below a
`text_folders` folder is a licence too. The Windows installer keeps this
layout; build-app.sh moves the texts to Contents/Resources, because macOS
code signing takes every file under Contents/MacOS for a program. The worker
looks for the key file in both places (crates/optical/src/reader/freemkv.rs).

`check` refuses a folder that lacks a listed file, holds an empty one, or
holds anything the list does not name. `programs` prints the programs and
`texts` every text in DIR, one path per line. `ffmpeg` prints the
build of the scryer-ffmpeg release the platform's installer holds, which
`ffmpeg_builds` names.
"""

import argparse
import enum
import json
from pathlib import Path, PurePosixPath
import sys

LIST = Path(__file__).with_name("files.json")


class Platform(enum.Enum):
    MACOS = "macos"
    WINDOWS = "windows"


class Problem(enum.Enum):
    MISSING = "is missing"
    EMPTY = "is empty"
    UNLISTED = "is not in files.json"
    NOT_A_FILE = "is a link or a special file"


def _listed():
    return json.loads(LIST.read_text(encoding="utf-8"))


def programs(platform):
    suffix = ".exe" if platform is Platform.WINDOWS else ""
    return [name + suffix for name in _listed()["programs"]]


def ffmpeg_build(platform):
    return _listed()["ffmpeg_builds"][platform.value]


def _in_text_folder(name):
    return any(PurePosixPath(folder) in PurePosixPath(name).parents for folder in _listed()["text_folders"])


def _entries(root):
    """Every path below root that is not a folder, links included."""
    return sorted(p for p in root.rglob("*") if p.is_symlink() or not p.is_dir())


def texts(root):
    """The texts in a staged folder: the listed ones, then the folders'."""
    found = [p.relative_to(root).as_posix() for p in _entries(root)]
    return _listed()["texts"] + [name for name in found if _in_text_folder(name)]


def check(root, platform):
    """Every way the folder differs from the list, as (path, Problem) pairs."""
    listed = _listed()
    wanted = programs(platform) + listed["texts"]
    found = {p.relative_to(root).as_posix(): p for p in _entries(root)}
    problems = [(name, Problem.MISSING) for name in wanted if name not in found]
    for folder in listed["text_folders"]:
        if not any(PurePosixPath(folder) in PurePosixPath(name).parents for name in found):
            problems.append((folder, Problem.MISSING))
    for name, path in found.items():
        if path.is_symlink() or not path.is_file():
            problems.append((name, Problem.NOT_A_FILE))
        elif name not in wanted and not _in_text_folder(name):
            problems.append((name, Problem.UNLISTED))
        elif name in wanted and path.stat().st_size == 0:
            problems.append((name, Problem.EMPTY))
    return problems


def main():
    parser = argparse.ArgumentParser(description="The desktop installers' file list.")
    parser.add_argument("command", choices=["check", "programs", "texts", "ffmpeg"])
    parser.add_argument("dir", nargs="?", type=Path)
    parser.add_argument("--platform", required=True, type=Platform)
    args = parser.parse_args()
    if args.command == "programs":
        print("\n".join(programs(args.platform)))
        return 0
    if args.command == "ffmpeg":
        print(ffmpeg_build(args.platform))
        return 0
    if args.dir is None or not args.dir.is_dir():
        parser.error(f"{args.command} needs a folder")
    if args.command == "texts":
        print("\n".join(texts(args.dir)))
        return 0
    problems = check(args.dir, args.platform)
    for name, problem in problems:
        print(f"{name} {problem.value}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
