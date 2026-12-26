"""Tests of the slice check on made-up Mach-O files."""

from contextlib import redirect_stderr, redirect_stdout
import importlib.util
import io
from pathlib import Path
import shutil
import struct
import tempfile
import unittest

spec = importlib.util.spec_from_file_location("slices", Path(__file__).with_name("slices.py"))
slices = importlib.util.module_from_spec(spec)
spec.loader.exec_module(slices)

ARM, INTEL = slices.Architecture.arm64, slices.Architecture.x86_64
RIGHT = {ARM: (26, 0, 0), INTEL: (13, 0, 0)}


def thin(cpu, version, command=slices.LC_BUILD_VERSION):
    packed = version[0] << 16 | version[1] << 8 | version[2]
    # Another command first, as in a real file.
    commands = struct.pack("<2I8x", 0x1B, 16)
    if command == slices.LC_BUILD_VERSION:
        commands += struct.pack("<6I", command, 24, 1, packed, 0, 0)
    else:
        commands += struct.pack("<4I", command, 16, packed, 0)
    return struct.pack("<8I", slices.MACH_MAGIC_64, cpu, 0, 2, 2, len(commands), 0, 0) + commands


def fat(*parts, wide=False):
    entries, body, start = b"", b"", 4096
    for part in parts:
        cpu, = struct.unpack_from("<I", part, 4)
        entries += struct.pack(">2I2Q2I" if wide else ">5I", cpu, 0, start + len(body), len(part), 12, *[0] * wide)
        body += part.ljust(4096, b"\0")
    magic = slices.FAT_MAGIC_64 if wide else slices.FAT_MAGIC
    return (struct.pack(">2I", magic, len(parts)) + entries).ljust(start, b"\0") + body


def universal(versions=RIGHT, **options):
    return fat(*(thin(architecture.value, version) for architecture, version in versions.items()), **options)


class Slices(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.app = Path(directory.name) / "Fixture.app"
        for name in slices.installer_files.programs(slices.installer_files.Platform.MACOS):
            path = self.app / "Contents/MacOS" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(universal())
        self.ffmpeg = self.app / "Contents/MacOS/ffmpeg/ffmpeg"
        shutil.copy(Path(__file__).with_name("Info.plist"), self.app / "Contents/Info.plist")

    def run_main(self, *arguments):
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            code = slices.main([*arguments[:1], str(self.app), *arguments[1:]])
        return code, out.getvalue().strip(), err.getvalue()

    def test_the_apps_rule(self):
        self.assertEqual(slices.stated(self.app), RIGHT)

    def test_universal_app(self):
        for content in (universal(), universal(wide=True)):
            self.ffmpeg.write_bytes(content)
            self.assertEqual(self.run_main("check", "--release"), (0, "", ""))
            self.assertEqual(self.run_main("label"), (0, "universal", ""))

    def test_older_version_command(self):
        self.ffmpeg.write_bytes(thin(INTEL.value, (10, 14, 1), slices.LC_VERSION_MIN_MACOSX))
        self.assertEqual(slices.slices(self.ffmpeg), [(INTEL.value, (10, 14, 1))])

    def test_differences_stop_a_release_and_warn_locally(self):
        for content, line in [
            (thin(ARM.value, (26, 0, 0)), "ffmpeg/ffmpeg: the x86_64 slice is missing"),
            (universal({ARM: (26, 0, 0), INTEL: (26, 0, 0)}), "ffmpeg/ffmpeg: the x86_64 slice is built for another "
             "macOS version than the app states (26.0, stated 13.0)"),
            (universal({ARM: (13, 0, 0), INTEL: (13, 0, 0)}), "ffmpeg/ffmpeg: the arm64 slice is built for another "
             "macOS version than the app states (13.0, stated 26.0)"),
            (fat(universal()[4096:8192], universal()[8192:], thin(7, (13, 0, 0))),
             "ffmpeg/ffmpeg: the CPU type 0x7 slice is not one the app states"),
            (b"#!/bin/sh\necho script\n", "ffmpeg/ffmpeg is not a macOS program"),
            (b"", "ffmpeg/ffmpeg is not a macOS program"),
        ]:
            self.ffmpeg.write_bytes(content)
            self.assertEqual(self.run_main("check"), (0, "", f"warning: {line}\n"))
            self.assertEqual(self.run_main("check", "--release"), (1, "", f"error: {line}\n"))

    def test_label_is_what_every_program_runs_on(self):
        self.ffmpeg.write_bytes(thin(ARM.value, (26, 0, 0)))
        self.assertEqual(self.run_main("label")[:2], (0, "arm64"))
        self.ffmpeg.write_bytes(thin(INTEL.value, (13, 0, 0)))
        self.assertEqual(self.run_main("label")[:2], (1, ""))

    def test_damaged_files(self):
        whole = universal()
        endless = bytearray(thin(ARM.value, (26, 0, 0)))
        struct.pack_into("<I", endless, 36, 0)
        for content in (whole[:6], whole[:20], whole[:4100], struct.pack(">2I", slices.FAT_MAGIC, 1 << 30), endless):
            self.ffmpeg.write_bytes(content)
            with self.assertRaises(slices.NotMachO):
                slices.slices(self.ffmpeg)
            self.assertEqual(slices.architectures(self.ffmpeg), [])


if __name__ == "__main__":
    unittest.main()
