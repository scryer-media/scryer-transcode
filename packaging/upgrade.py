#!/usr/bin/env python3
"""What the tray's updater reads from a release.

    upgrade.py archive --app "Scryer Transcode.app" --output FILE.tar.gz
    upgrade.py manifest --version X.Y.Z --repository OWNER/NAME --app FILE.tar.gz
                        --msi FILE.msi --link FILE.rs --output FILE.json

`archive` packs an app as the updater unpacks it: folders and regular files
only, without owners, extended attributes or resource forks. The app must be
signed first, since nothing in it changes afterwards.

`manifest` writes scryer-transcode-upgrade-manifest.v2.json: the MSI for
Windows x64 and the app's archive for both macOS architectures, each with its
address in the release `v<version>`, size and BLAKE3, and for the archive every
file in it. `link` is the link protocols the release's worker speaks, read
from the source file that defines them. crates/tray/src/update.rs reads the
manifest, with the application-updater crate's rules, which are checked here
before it is written. Needs b3sum.
"""

import argparse
import enum
import gzip
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import subprocess
import sys
import tarfile

SCHEMA = "scryer.transcode.upgrade.manifest.v2"
BUNDLE = "Scryer Transcode.app"
# The most the updater reads.
MAX_MANIFEST_BYTES = 256 * 1024
LINK_CONSTANTS = {"current": "PROTOCOL_VERSION", "min": "MIN_PROTOCOL_VERSION"}


class Fault(enum.Enum):
    NOT_THE_APP = f"is not a folder named {BUNDLE}"
    NOT_REGULAR = "is neither a folder nor a regular file"
    RESOURCE_FORK = "is a resource fork's file"
    UNSAFE_PATH = "is not a plain path inside the app"
    DUPLICATE = "is in the archive twice"
    NO_FILES = "holds no files"
    WRONG_NAME = "does not carry the version in its name"
    NO_CONSTANT = "does not define the link protocol constant once"
    WRONG_RANGE = "defines no valid range of link protocols"
    NO_HASH = "could not be hashed by b3sum"
    TOO_LARGE = "is larger than the updater reads"


class Refused(Exception):
    def __init__(self, subject, fault):
        super().__init__(f"{subject} {fault.value}")
        self.fault = fault


def archive(app, output):
    """Pack `app`; the entries depend on nothing but its files."""
    if app.name != BUNDLE or app.is_symlink() or not app.is_dir():
        raise Refused(app, Fault.NOT_THE_APP)
    entries = [app]
    for folder, folders, files in os.walk(app):
        entries += (Path(folder) / name for name in folders + files)
    with output.open("wb") as raw, gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as packed, \
            tarfile.open(fileobj=packed, mode="w", format=tarfile.PAX_FORMAT) as tar:
        for path in sorted(entries):
            name = path.relative_to(app.parent).as_posix()
            state = path.lstat()
            if path.name.startswith("._"):
                raise Refused(name, Fault.RESOURCE_FORK)
            entry = tarfile.TarInfo(name)
            entry.mtime = int(state.st_mtime)
            if stat.S_ISDIR(state.st_mode):
                entry.type, entry.mode = tarfile.DIRTYPE, 0o755
                tar.addfile(entry)
            elif stat.S_ISREG(state.st_mode):
                entry.size, entry.mode = state.st_size, 0o755 if state.st_mode & 0o111 else 0o644
                with path.open("rb") as stream:
                    tar.addfile(entry, stream)
            else:
                raise Refused(name, Fault.NOT_REGULAR)


def members(path):
    """Every file in an archive of the app, sorted as the updater requires."""
    found = {}
    with tarfile.open(path, "r:gz") as tar:
        for entry in tar:
            name = entry.name
            parts = PurePosixPath(name).parts
            if "\\" in name or name.startswith("/") or ".." in parts or not parts or parts[0] != BUNDLE:
                raise Refused(name, Fault.UNSAFE_PATH)
            if parts[-1].startswith("._"):
                raise Refused(name, Fault.RESOURCE_FORK)
            if entry.isdir():
                continue
            if entry.type not in (tarfile.REGTYPE, tarfile.AREGTYPE):
                raise Refused(name, Fault.NOT_REGULAR)
            name = "/".join(parts)
            if name in found:
                raise Refused(name, Fault.DUPLICATE)
            found[name] = {"path": name, "size": entry.size, "executable": bool(entry.mode & 0o111)}
    if not found:
        raise Refused(path.name, Fault.NO_FILES)
    # The updater compares paths as UTF-8 bytes.
    return [found[name] for name in sorted(found, key=str.encode)]


def link_range(source):
    """The link protocols a worker speaks, from the constants that define them."""
    text = source.read_text(encoding="utf-8")
    values = {}
    for field, constant in LINK_CONSTANTS.items():
        found = re.findall(rf"^pub const {constant}: u32 = ([0-9]+);$", text, re.MULTILINE)
        if len(found) != 1:
            raise Refused(f"{source.name}: {constant}", Fault.NO_CONSTANT)
        values[field] = int(found[0])
    if not 1 <= values["min"] <= values["current"]:
        raise Refused(source.name, Fault.WRONG_RANGE)
    return values


def blake3(path):
    """The lowercase hex BLAKE3 of a whole file."""
    done = subprocess.run(["b3sum", "--no-names", "--", str(path)], stdout=subprocess.PIPE, text=True, check=False)
    digest = done.stdout.strip()
    if done.returncode != 0 or not re.fullmatch(r"[0-9a-f]{64}", digest):
        raise Refused(path.name, Fault.NO_HASH)
    return digest


def manifest(version, repository, app, msi, link):
    tag = f"v{version}"

    def artifact(platform, arch, channel, path, form, held):
        if f"-{version}-" not in path.name:
            raise Refused(path.name, Fault.WRONG_NAME)
        return {"platform": platform, "arch": arch, "channel": channel, "asset_name": path.name,
                "url": f"https://github.com/{repository}/releases/download/{tag}/{path.name}",
                "size": path.stat().st_size, "blake3": blake3(path), "archive": form, "members": held}

    held = members(app)
    artifacts = [artifact("darwin", arch, "app", app, "tar.gz", held) for arch in ("arm64", "x86_64")]
    artifacts.append(artifact("windows", "x86_64", "msi", msi, "msi", []))
    artifacts.sort(key=lambda entry: (entry["platform"], entry["arch"], entry["channel"]))
    whole = {"schema": SCHEMA, "tag": tag, "version": version, "link": link_range(link), "artifacts": artifacts}
    raw = (json.dumps(whole, indent=2, ensure_ascii=False) + "\n").encode()
    if len(raw) > MAX_MANIFEST_BYTES:
        raise Refused("the manifest", Fault.TOO_LARGE)
    return raw


def plain_version(text):
    if not re.fullmatch(r"(0|[1-9][0-9]*)([.](0|[1-9][0-9]*)){2}", text):
        raise argparse.ArgumentTypeError("must be major.minor.patch")
    return text


def main(argv):
    parser = argparse.ArgumentParser(description="What the tray's updater reads from a release.")
    commands = parser.add_subparsers(dest="command", required=True)
    pack = commands.add_parser("archive")
    pack.add_argument("--app", type=Path, required=True)
    write = commands.add_parser("manifest")
    write.add_argument("--version", type=plain_version, required=True)
    write.add_argument("--repository", required=True)
    for name in ("--app", "--msi", "--link"):
        write.add_argument(name, type=Path, required=True)
    for command in (pack, write):
        command.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        if args.command == "archive":
            archive(args.app, args.output)
        else:
            args.output.write_bytes(manifest(args.version, args.repository, args.app, args.msi, args.link))
    except (Refused, OSError, tarfile.TarError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
