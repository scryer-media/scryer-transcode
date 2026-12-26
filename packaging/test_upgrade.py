"""Tests of the updater's archive and manifest, on stand-in files."""

from contextlib import redirect_stderr
import importlib.util
import io
import json
from pathlib import Path
import re
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).parents[1]
spec = importlib.util.spec_from_file_location("upgrade", Path(__file__).with_name("upgrade.py"))
upgrade = importlib.util.module_from_spec(spec)
spec.loader.exec_module(upgrade)

RELEASE = "https://github.com/owner/name/releases/download/v1.2.3/"


class Upgrade(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.app = self.root / upgrade.BUNDLE
        for name, text, mode in (("MacOS/tray", "tray", 0o700), ("Info.plist", "plist", 0o600),
                                 ("Resources/a/long.txt", "text!", 0o664)):
            path = self.app / "Contents" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
            path.chmod(mode)
        self.packed = self.root / "fixture-1.2.3-macos-universal.tar.gz"
        self.msi = self.root / "fixture-1.2.3-windows-x64.msi"
        self.msi.write_bytes(b"msi")
        self.link = self.root / "version.rs"
        self.constants(4, 3)

    def constants(self, current, oldest):
        self.link.write_text(f"/// Newest.\npub const PROTOCOL_VERSION: u32 = {current};\n"
                             f"pub const MIN_PROTOCOL_VERSION: u32 = {oldest};\n")

    def manifest(self):
        return json.loads(upgrade.manifest("1.2.3", "owner/name", self.packed, self.msi, self.link))

    def refused(self, fault, act, *arguments):
        with self.assertRaises(upgrade.Refused) as caught:
            act(*arguments)
        self.assertIs(caught.exception.fault, fault)

    def tar(self, *entries):
        with tarfile.open(self.packed, "w:gz") as tar:
            for name, kind in entries:
                entry = tarfile.TarInfo(name)
                entry.type = kind
                entry.linkname = "elsewhere" if kind in (tarfile.SYMTYPE, tarfile.LNKTYPE) else ""
                tar.addfile(entry)

    def test_the_archive_holds_only_folders_and_plain_files(self):
        upgrade.archive(self.app, self.packed)
        with tarfile.open(self.packed) as tar:
            found = [(entry.name, entry.isdir(), entry.mode, entry.uid, entry.uname, entry.pax_headers) for entry in tar]
        base = upgrade.BUNDLE
        self.assertEqual(found, [
            (base, True, 0o755, 0, "", {}),
            (f"{base}/Contents", True, 0o755, 0, "", {}),
            (f"{base}/Contents/Info.plist", False, 0o644, 0, "", {}),
            (f"{base}/Contents/MacOS", True, 0o755, 0, "", {}),
            (f"{base}/Contents/MacOS/tray", False, 0o755, 0, "", {}),
            (f"{base}/Contents/Resources", True, 0o755, 0, "", {}),
            (f"{base}/Contents/Resources/a", True, 0o755, 0, "", {}),
            (f"{base}/Contents/Resources/a/long.txt", False, 0o644, 0, "", {}),
        ])

    def test_an_app_the_updater_would_refuse_is_not_packed(self):
        (self.app / "Contents/link").symlink_to("Info.plist")
        self.refused(upgrade.Fault.NOT_REGULAR, upgrade.archive, self.app, self.packed)
        (self.app / "Contents/link").unlink()
        (self.app / "Contents/folder").symlink_to("MacOS")
        self.refused(upgrade.Fault.NOT_REGULAR, upgrade.archive, self.app, self.packed)
        (self.app / "Contents/folder").unlink()
        (self.app / "Contents/._Info.plist").write_text("fork")
        self.refused(upgrade.Fault.RESOURCE_FORK, upgrade.archive, self.app, self.packed)
        self.refused(upgrade.Fault.NOT_THE_APP, upgrade.archive, self.app / "Contents", self.packed)

    def test_the_manifest(self):
        upgrade.archive(self.app, self.packed)
        hashes = {self.packed.name: "a" * 64, self.msi.name: "b" * 64}
        self.addCleanup(setattr, upgrade, "blake3", upgrade.blake3)
        upgrade.blake3 = lambda path: hashes[path.name]
        held = [
            {"path": f"{upgrade.BUNDLE}/Contents/Info.plist", "size": 5, "executable": False},
            {"path": f"{upgrade.BUNDLE}/Contents/MacOS/tray", "size": 4, "executable": True},
            {"path": f"{upgrade.BUNDLE}/Contents/Resources/a/long.txt", "size": 5, "executable": False},
        ]
        app = {"platform": "darwin", "channel": "app", "asset_name": self.packed.name, "url": RELEASE + self.packed.name,
               "size": self.packed.stat().st_size, "blake3": "a" * 64, "archive": "tar.gz", "members": held}
        self.assertEqual(self.manifest(), {
            "schema": "scryer.transcode.upgrade.manifest.v2", "tag": "v1.2.3", "version": "1.2.3",
            "link": {"current": 4, "min": 3},
            "artifacts": [
                {**app, "arch": "arm64"},
                {**app, "arch": "x86_64"},
                {"platform": "windows", "arch": "x86_64", "channel": "msi", "asset_name": self.msi.name,
                 "url": RELEASE + self.msi.name, "size": 3, "blake3": "b" * 64, "archive": "msi", "members": []},
            ],
        })

    def test_the_hash_is_blake3_of_the_whole_file(self):
        empty = self.root / "empty"
        empty.touch()
        self.assertEqual(upgrade.blake3(empty), "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262")
        with redirect_stderr(io.StringIO()):
            self.refused(upgrade.Fault.NO_HASH, upgrade.blake3, self.root / "none")

    def test_archives_the_updater_would_refuse(self):
        inside, file = f"{upgrade.BUNDLE}/Contents/a", tarfile.REGTYPE
        for fault, *entries in (
            (upgrade.Fault.NOT_REGULAR, (inside, tarfile.SYMTYPE)),
            (upgrade.Fault.NOT_REGULAR, (inside, tarfile.LNKTYPE)),
            (upgrade.Fault.NOT_REGULAR, (inside, tarfile.FIFOTYPE)),
            (upgrade.Fault.DUPLICATE, (inside, file), (inside, file)),
            (upgrade.Fault.RESOURCE_FORK, (f"{upgrade.BUNDLE}/._Contents", file)),
            (upgrade.Fault.UNSAFE_PATH, (f"{upgrade.BUNDLE}/../a", file)),
            (upgrade.Fault.UNSAFE_PATH, (f"{upgrade.BUNDLE}/a\\b", file)),
            (upgrade.Fault.UNSAFE_PATH, ("/absolute", file)),
            (upgrade.Fault.UNSAFE_PATH, ("Another.app/a", file)),
            (upgrade.Fault.NO_FILES, (upgrade.BUNDLE, tarfile.DIRTYPE)),
        ):
            with self.subTest(fault=fault, entries=entries):
                self.tar(*entries)
                self.refused(fault, upgrade.members, self.packed)

    def test_the_link_protocols_come_from_their_constants(self):
        self.assertEqual(upgrade.link_range(self.link), {"current": 4, "min": 3})
        for current, oldest in ((3, 4), (1, 0)):
            self.constants(current, oldest)
            self.refused(upgrade.Fault.WRONG_RANGE, upgrade.link_range, self.link)
        self.link.write_text("pub const PROTOCOL_VERSION: u32 = 2;\n")
        self.refused(upgrade.Fault.NO_CONSTANT, upgrade.link_range, self.link)
        ours = upgrade.link_range(ROOT / "crates/link/src/version.rs")
        self.assertGreaterEqual(ours["current"], ours["min"])

    def test_a_file_of_another_version_and_an_oversized_manifest_are_refused(self):
        upgrade.archive(self.app, self.packed)
        self.refused(upgrade.Fault.WRONG_NAME, upgrade.manifest, "1.2.4", "owner/name", self.packed, self.msi, self.link)
        self.tar(*((f"{upgrade.BUNDLE}/{at:0100}", tarfile.REGTYPE) for at in range(1000)))
        self.refused(upgrade.Fault.TOO_LARGE, upgrade.manifest, "1.2.3", "owner/name", self.packed, self.msi, self.link)

    def test_the_tray_and_the_release_use_these_names(self):
        tray = (ROOT / "crates/tray/src/update.rs").read_text()
        named = dict(re.findall(r'^    (\w+): "([^"]*)",$', tray, re.MULTILINE))
        self.assertEqual(named["manifest_v2_schema"], upgrade.SCHEMA)
        self.assertEqual(named["macos_bundle_name"], upgrade.BUNDLE)
        release = (ROOT / named["release_workflow"]).read_text()
        self.assertIn(named["manifest_v2_asset_name"], release)
        self.assertEqual(named["manifest_v2_signature_asset_name"], named["manifest_v2_asset_name"] + ".sigstore.json")
        package = (ROOT / "packaging/windows/scryer-transcode.wxs").read_text()
        self.assertIn(f'RegistryKey = "{named["windows_registry_key"].replace(chr(92) * 2, chr(92))}"', package)

    def test_the_command_reports_a_refusal(self):
        errors = io.StringIO()
        with redirect_stderr(errors):
            code = upgrade.main(["archive", "--app", str(self.root), "--output", str(self.packed)])
        self.assertEqual(code, 1)
        self.assertIn(upgrade.Fault.NOT_THE_APP.value, errors.getvalue())


if __name__ == "__main__":
    unittest.main()
