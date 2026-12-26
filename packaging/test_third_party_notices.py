"""Tests of container/third-party-notices.py on made-up cargo metadata."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).parents[1] / "container/third-party-notices.py"
HELPER = "scryer-optical-freemkv"


class Notices(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.packages, self.nodes, self.members = [], {}, []

    def crate(self, name, needs=(), files=("LICENSE",), folder=None, source="registry+fixture", **fields):
        folder = self.root / (folder or name)
        folder.mkdir(parents=True)
        for file in files:
            (folder / file).write_text(f"{file} of {name}\n")
        self.packages.append({"id": name, "name": name, "version": "1.0.0", "license": "MIT", "source": source,
                              "manifest_path": str(folder / "Cargo.toml"), **fields})
        self.nodes[name] = [(needed, None) if isinstance(needed, str) else needed for needed in needs]
        if source is None:
            self.members.append(name)

    def workspace(self):
        self.crate("scryer-transcode-tray", ["of-tray", "shared", ("of-build", "build")], source=None)
        self.crate("scryer-transcode-worker", ["of-worker", "shared", ("of-test", "dev")], source=None)
        self.crate(HELPER, ["of-helper", "shared"], source=None)
        for name in ("of-tray", "of-worker", "of-helper", "of-build", "of-test"):
            self.crate(name)
        self.crate("shared", ["below"])
        self.crate("below", files=("LICENSE-MIT", "NOTICE"), repository="https://example.invalid/below")

    def write(self, *programs):
        metadata = self.root / "metadata.json"
        metadata.write_text(json.dumps({
            "packages": self.packages, "workspace_members": self.members,
            "resolve": {"nodes": [{"id": name, "deps": [
                {"pkg": pkg, "dep_kinds": [{"kind": kind}]} for pkg, kind in needs]}
                for name, needs in self.nodes.items()]}}))
        out = self.root / "notices.txt"
        result = subprocess.run([sys.executable, "-B", SCRIPT, metadata, out, *programs], capture_output=True, text=True)
        return result, out.read_text() if result.returncode == 0 else None

    def crates(self, text):
        lines = text.splitlines()
        return [lines[at + 1].split()[0] for at, line in enumerate(lines) if line == "=" * 78]

    def test_default_is_the_helper_alone_in_the_known_form(self):
        self.workspace()
        _, text = self.write()
        rule = "=" * 78
        self.assertEqual(text, f"""Third-party software in {HELPER}

{rule}
below 1.0.0
License: MIT
Source: https://example.invalid/below

--- LICENSE-MIT

LICENSE-MIT of below

--- NOTICE

NOTICE of below

{rule}
of-helper 1.0.0
License: MIT

--- LICENSE

LICENSE of of-helper

{rule}
shared 1.0.0
License: MIT

--- LICENSE

LICENSE of shared

""")

    def test_every_named_program(self):
        self.workspace()
        _, text = self.write("scryer-transcode-tray", "scryer-transcode-worker", HELPER)
        self.assertEqual(self.crates(text), ["below", "of-helper", "of-tray", "of-worker", "shared"])

    def test_unknown_program(self):
        self.workspace()
        result, _ = self.write("scryer-transcode-tray", "other")
        self.assertEqual(result.returncode, 1)
        self.assertIn("other", result.stderr)

    def test_crate_without_a_licence_file(self):
        for terms, accepted in [("MIT", True), ("Zlib OR Apache-2.0 OR MIT", True), ("MIT/Apache-2.0", True),
                                ("Apache-2.0", False), ("MIT AND Zlib", False), (None, False)]:
            with self.subTest(terms=terms):
                self.setUp()
                self.crate(HELPER, ["bare"], source=None)
                self.crate("bare", files=(), license=terms, authors=["An Author"])
                result, text = self.write(HELPER)
                self.assertEqual(result.returncode, 0 if accepted else 1)
                if accepted:
                    self.assertIn("Authors: An Author", text)
                    self.assertIn("Permission is hereby granted", text)
                # The archives' notices never use the standard text.
                self.assertEqual(self.write()[0].returncode, 1)

    def test_git_crate_takes_its_repository_licence(self):
        self.crate(HELPER, ["inner"], source=None)
        self.crate("inner", files=(), folder="checkout/group/inner", source="git+https://example.invalid/r")
        (self.root / "checkout/.git").mkdir()
        (self.root / "LICENSE").write_text("outside the repository\n")
        self.packages[-1]["license"] = "Apache-2.0"
        self.assertEqual(self.write(HELPER)[0].returncode, 1)
        (self.root / "checkout/group/LICENSE-APACHE").write_text("of the group\n")
        _, text = self.write(HELPER)
        self.assertIn("--- LICENSE-APACHE\n\nof the group\n", text)


if __name__ == "__main__":
    unittest.main()
