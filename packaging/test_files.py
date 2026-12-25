"""Tests of the installers' file list check."""

import importlib.util
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location("files", Path(__file__).with_name("files.py"))
files = importlib.util.module_from_spec(spec)
spec.loader.exec_module(files)


class StagedFolder(unittest.TestCase):
    def stage(self, platform):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        self.names = files.programs(platform) + files._listed()["texts"] + ["ffmpeg/licenses/library/COPYING"]
        for name in self.names:
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("content")
        return root

    def test_complete_folder(self):
        for platform in files.Platform:
            root = self.stage(platform)
            self.assertEqual(files.check(root, platform), [])
            self.assertEqual(sorted(files.programs(platform) + files.texts(root)), sorted(self.names))

    def test_every_platform_names_an_ffmpeg_build(self):
        for platform in files.Platform:
            self.assertTrue(files.ffmpeg_build(platform).startswith(platform.value + "-"))

    def test_every_listed_file_is_needed(self):
        for platform in files.Platform:
            root = self.stage(platform)
            for name in self.names[:-1]:
                path = root / name
                path.write_text("")
                self.assertEqual(files.check(root, platform), [(name, files.Problem.EMPTY)])
                path.unlink()
                self.assertEqual(files.check(root, platform), [(name, files.Problem.MISSING)])
                path.write_text("content")
            (root / self.names[-1]).unlink()
            self.assertEqual(files.check(root, platform), [("ffmpeg/licenses", files.Problem.MISSING)])

    def test_nothing_else_is_let_in(self):
        root = self.stage(files.Platform.MACOS)
        for name in ("makemkvcon", "ffmpeg/makemkvcon", "ffmpeg/ffprobe"):
            path = root / name
            path.write_text("content")
            self.assertEqual(files.check(root, files.Platform.MACOS), [(name, files.Problem.UNLISTED)])
            path.unlink()
        link = root / "ffmpeg/licenses/link"
        link.symlink_to(root / "LICENSE")
        self.assertEqual(files.check(root, files.Platform.MACOS), [("ffmpeg/licenses/link", files.Problem.NOT_A_FILE)])


if __name__ == "__main__":
    unittest.main()
