#!/usr/bin/env python3
"""The architectures in Scryer Transcode.app, and the macOS each is built for.

    slices.py check APP [--release]
    slices.py label APP

The app's Info.plist states one macOS version per architecture, in
LSMinimumSystemVersionByArchitecture. `check` compares every program
files.json lists with it: a slice for each of those architectures, built for
exactly that macOS version, and no other slice. Differences are warnings, so
an app for one architecture can be built locally; with --release they are
errors. `label` prints the disk image's name for what the app runs on:
`universal` when every program has every slice, `arm64` when every program
has that one.
"""

import argparse
import enum
import importlib.util
from pathlib import Path
import plistlib
import struct
import sys

spec = importlib.util.spec_from_file_location("installer_files", Path(__file__).parents[1] / "files.py")
installer_files = importlib.util.module_from_spec(spec)
spec.loader.exec_module(installer_files)

FAT_MAGIC, FAT_MAGIC_64, MACH_MAGIC_64 = 0xCAFEBABE, 0xCAFEBABF, 0xFEEDFACF
LC_VERSION_MIN_MACOSX, LC_BUILD_VERSION = 0x24, 0x32
# Far above any real program's; larger counts are a damaged file.
MAX_SLICES, MAX_COMMAND_BYTES = 32, 16 << 20


class Architecture(enum.Enum):
    """Named as lipo, codesign and Info.plist name them; valued as Mach-O does."""
    arm64 = 0x0100000C
    x86_64 = 0x01000007


class Problem(enum.Enum):
    NOT_MACH_O = "is not a macOS program"
    MISSING = "is missing"
    UNEXPECTED = "is not one the app states"
    WRONG_MACOS = "is built for another macOS version than the app states"


class NotMachO(Exception):
    pass


def _read(stream, offset, size):
    stream.seek(offset)
    data = stream.read(size)
    if len(data) != size:
        raise NotMachO
    return data


def _slice(stream, offset):
    """One slice's CPU type and its macOS version, None when it names none."""
    magic, cpu, _, _, count, size, _, _ = struct.unpack("<8I", _read(stream, offset, 32))
    if magic != MACH_MAGIC_64 or size > MAX_COMMAND_BYTES:
        raise NotMachO
    commands, at = _read(stream, offset + 32, size), 0
    for _ in range(count):
        if at + 8 > size:
            raise NotMachO
        command, length = struct.unpack_from("<2I", commands, at)
        if length < 8 or at + length > size:
            raise NotMachO
        if command in (LC_BUILD_VERSION, LC_VERSION_MIN_MACOSX):
            field = 12 if command == LC_BUILD_VERSION else 8
            if length < field + 4:
                raise NotMachO
            version, = struct.unpack_from("<I", commands, at + field)
            return cpu, (version >> 16, version >> 8 & 0xFF, version & 0xFF)
        at += length
    return cpu, None


def slices(path):
    """Every slice of a program, as (CPU type, macOS version) pairs."""
    with path.open("rb") as stream:
        magic, count = struct.unpack(">2I", _read(stream, 0, 8))
        if magic not in (FAT_MAGIC, FAT_MAGIC_64):
            return [_slice(stream, 0)]
        if not 0 < count <= MAX_SLICES:
            raise NotMachO
        form = struct.Struct(">5I" if magic == FAT_MAGIC else ">2I2Q2I")
        entries = [form.unpack(_read(stream, 8 + at * form.size, form.size)) for at in range(count)]
        return [_slice(stream, entry[2]) for entry in entries]


def architectures(path):
    """The app's architectures a file has slices for; none when it is no program."""
    try:
        found = {cpu for cpu, _ in slices(path)}
    except NotMachO:
        return []
    return [architecture for architecture in Architecture if architecture.value in found]


def stated(app):
    """The macOS version the app states for each architecture."""
    with (app / "Contents/Info.plist").open("rb") as stream:
        versions = plistlib.load(stream)["LSMinimumSystemVersionByArchitecture"]
    return {Architecture[name]: tuple((*map(int, text.split(".")), 0, 0)[:3]) for name, text in versions.items()}


def compare(found, wanted):
    """How a program's slices differ, as (architecture or CPU type, Problem, version) triples."""
    problems = [(architecture, Problem.MISSING, None) for architecture in wanted
                if architecture.value not in {cpu for cpu, _ in found}]
    by_cpu = {architecture.value: architecture for architecture in wanted}
    for cpu, version in found:
        if cpu not in by_cpu:
            problems.append((cpu, Problem.UNEXPECTED, version))
        elif version != wanted[by_cpu[cpu]]:
            problems.append((by_cpu[cpu], Problem.WRONG_MACOS, version))
    return problems


def _text(version):
    if version is None:
        return "none named"
    return ".".join(map(str, version if version[2] else version[:2]))


def describe(app):
    """One line for every difference between the app's programs and its Info.plist."""
    wanted = stated(app)
    lines = []
    for name in installer_files.programs(installer_files.Platform.MACOS):
        try:
            problems = compare(slices(app / "Contents/MacOS" / name), wanted)
        except NotMachO:
            lines.append(f"{name} {Problem.NOT_MACH_O.value}")
            continue
        for which, problem, version in problems:
            label = which.name if isinstance(which, Architecture) else f"CPU type {which:#x}"
            line = f"{name}: the {label} slice {problem.value}"
            if problem is Problem.WRONG_MACOS:
                line += f" ({_text(version)}, stated {_text(wanted[which])})"
            lines.append(line)
    return lines


def label(app):
    """`universal`, `arm64`, or None when the programs share no such set."""
    everywhere = set(Architecture)
    for name in installer_files.programs(installer_files.Platform.MACOS):
        everywhere &= set(architectures(app / "Contents/MacOS" / name))
    if everywhere == set(Architecture):
        return "universal"
    return "arm64" if Architecture.arm64 in everywhere else None


def main(argv):
    parser = argparse.ArgumentParser(description="The architectures in Scryer Transcode.app.")
    commands = parser.add_subparsers(dest="command", required=True)
    check = commands.add_parser("check")
    check.add_argument("app", type=Path)
    check.add_argument("--release", action="store_true")
    commands.add_parser("label").add_argument("app", type=Path)
    args = parser.parse_args(argv)
    if args.command == "label":
        text = label(args.app)
        if text is None:
            print("the app's programs do not all run on Apple silicon", file=sys.stderr)
            return 1
        print(text)
        return 0
    lines = describe(args.app)
    for line in lines:
        print(f"{'error' if args.release else 'warning'}: {line}", file=sys.stderr)
    return 1 if lines and args.release else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
