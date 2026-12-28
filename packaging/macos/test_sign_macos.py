"""Signing policy tests. No keychain, network or real credentials."""

from contextlib import redirect_stdout
import importlib.util
import io
import json
from pathlib import Path
import plistlib
import subprocess
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("sign_macos", Path(__file__).with_name("sign-macos.py"))
sign = importlib.util.module_from_spec(spec)
spec.loader.exec_module(sign)

WORKER_HOLDS = plistlib.dumps({"com.apple.security.cs.disable-library-validation": True})


def tool(details):
    """A stand-in for `run`: `details` for a signature, and for a program's
    entitlements the ones it is to have."""
    def answer(*args, **_):
        if "--display" in args and "--entitlements" in args:
            return WORKER_HOLDS if args[-1].name == sign.WORKER else b""
        return details(args).encode()
    return answer


RUNTIME = "CodeDirectory v=20500 size=1 flags=0x10000(runtime) hashes=1+0 location=embedded\n"
SIGNED = RUNTIME + (f"Authority=Developer ID Application: {sign.ORG} ({sign.TEAM})\n"
                    f"Timestamp=1 Jan 2026 at 00:00:00\nTeamIdentifier={sign.TEAM}\n")


class SigningPolicy(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.app = Path(directory.name) / "Fixture.app"
        for name in sign.programs():
            path = self.app / "Contents/MacOS" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"#!/bin/sh\n")
            path.chmod(0o755)
        (self.app / "Contents/Resources").mkdir()
        (self.app / "Contents/Info.plist").write_bytes(plistlib.dumps({"CFBundleExecutable": sign.programs()[0]}))

    def refused(self, refusal, call, *args):
        with self.assertRaises(sign.SigningError) as caught:
            call(*args)
        self.assertIs(caught.exception.refusal, refusal)
        return str(caught.exception)

    def test_every_program_is_signed_and_the_bundle_last(self):
        with patch.object(sign, "run", side_effect=tool(lambda _: RUNTIME)) as run, redirect_stdout(io.StringIO()):
            sign.sign_app(self.app, ["--sign", "-"], sign.Identity.AD_HOC)
        calls = [call.args for call in run.call_args_list if "--force" in call.args]
        folder = self.app / "Contents/MacOS"
        self.assertEqual({args[-1] for args in calls},
                         {folder / name for name in sign.programs()[1:]} | {self.app})
        self.assertEqual(calls[-1][-1], self.app)
        for args in calls:
            self.assertIn("runtime", args)
            self.assertEqual("--entitlements" in args, args[-1].name == sign.WORKER)
        shown = [call.args[-1] for call in run.call_args_list
                 if "--display" in call.args and "--entitlements" not in call.args]
        self.assertEqual(shown, [folder / name for name in sign.programs()])

    def test_only_the_worker_holds_an_entitlement_and_only_its_own(self):
        self.assertEqual(plistlib.loads(WORKER_HOLDS), sign.entitled(Path(sign.WORKER)))
        for name in sign.programs():
            if name != sign.WORKER:
                self.assertEqual(sign.entitled(Path(name)), {})
        more = plistlib.dumps({**plistlib.loads(WORKER_HOLDS), "com.apple.security.cs.allow-jit": True})
        for wrong, holds in [(sign.WORKER, b""), (sign.WORKER, more), (sign.programs()[0], WORKER_HOLDS)]:
            def answer(*args, wrong=wrong, holds=holds, **_):
                if "--entitlements" in args:
                    return holds if args[-1].name == wrong else tool(None)(*args)
                return RUNTIME.encode()
            with patch.object(sign, "run", side_effect=answer):
                self.assertIn(wrong, self.refused(
                    sign.Refusal.ENTITLEMENTS, sign.verify_app, self.app, sign.Identity.AD_HOC))

    def test_the_signature_of_every_slice_is_read(self):
        both = list(sign.slices.Architecture)
        for bad in both:
            with patch.object(sign.slices, "architectures", return_value=both), \
                    patch.object(sign, "run", side_effect=tool(
                        lambda args: RUNTIME if bad.name in args else SIGNED)):
                self.assertIn(bad.name, self.refused(
                    sign.Refusal.NOT_DEVELOPER_ID, sign.verify_app, self.app, sign.Identity.DEVELOPER_ID))

    def test_missing_program(self):
        for name in sign.programs():
            path = self.app / "Contents/MacOS" / name
            content = path.read_bytes()
            path.unlink()
            self.refused(sign.Refusal.PROGRAM_MISSING, sign.check_programs, self.app)
            path.write_bytes(content)

    def test_unlisted_executables(self):
        for name, content, mode in [
            ("Contents/MacOS/other", b"", 0o644),
            ("Contents/Resources/library.dylib", bytes.fromhex("cffaedfe"), 0o644),
            ("Contents/Resources/universal", bytes.fromhex("cafebabe"), 0o644),
            ("Contents/Resources/script", b"#!/bin/sh\n", 0o755),
        ]:
            path = self.app / name
            path.write_bytes(content)
            path.chmod(mode)
            self.refused(sign.Refusal.PROGRAM_UNLISTED, sign.check_programs, self.app)
            path.unlink()
        sign.check_programs(self.app)

    def test_links_are_refused(self):
        (self.app / "Contents/Resources/link").symlink_to("/")
        self.refused(sign.Refusal.LINK_OR_CREDENTIAL, sign.check_programs, self.app)

    def test_signature_details(self):
        ad_hoc, real = sign.Identity.AD_HOC, sign.Identity.DEVELOPER_ID
        self.assertIsNone(sign.signature_problem(RUNTIME, ad_hoc))
        self.assertIsNone(sign.signature_problem(SIGNED, real))
        no_runtime = SIGNED.replace("0x10000(runtime)", "0x20002(adhoc,linker-signed)")
        for details in ("", no_runtime):
            self.assertIs(sign.signature_problem(details, ad_hoc), sign.Refusal.NO_RUNTIME)
        for details in (RUNTIME, SIGNED.replace("Timestamp=", "Signed Time="), SIGNED.replace(sign.TEAM, "OTHERTEAM1")):
            self.assertIs(sign.signature_problem(details, real), sign.Refusal.NOT_DEVELOPER_ID)

    def test_organization_only(self):
        subject = (f"subject=UID={sign.TEAM},CN=Developer ID Application: {sign.ORG} ({sign.TEAM}),"
                   f"OU={sign.TEAM},O={sign.ORG},C=US")
        sign.check_subject(subject)
        for invalid in (subject.replace(sign.TEAM, "OTHERTEAM1"), subject.replace(sign.ORG, "Other"),
                        subject + ",emailAddress=person@example.invalid", subject + ",GN=person"):
            self.refused(sign.Refusal.CERTIFICATE, sign.check_subject, invalid)

    def test_missing_credential_stops_before_any_tool(self):
        with patch.dict(sign.os.environ, {}, clear=True), patch.object(sign, "run") as run:
            with self.assertRaises(sign.SigningError) as caught:
                with sign.developer_id_keychain(Path(self.app)):
                    pass
            self.assertIs(caught.exception.refusal, sign.Refusal.CREDENTIALS_MISSING)
            run.assert_not_called()

    def test_ad_hoc_cannot_be_notarized(self):
        with patch("sys.stderr", io.StringIO()), self.assertRaises(SystemExit):
            sign.parse(["app", "--app", "x", "--notarize"])

    def test_private_data(self):
        sign.privacy(self.app)
        resources = self.app / "Contents/Resources"
        home = str(Path("/Users") / "example" / "src").encode() + b"/"
        for name, content, refusal in [
            ("key.p8", b"", sign.Refusal.LINK_OR_CREDENTIAL),
            ("key.p12", b"", sign.Refusal.LINK_OR_CREDENTIAL),
            ("a.plist", b"person@example.invalid", sign.Refusal.EMAIL),
            ("notes", b"x" * (1024 * 1024 - 3) + home, sign.Refusal.HOME_PATH),
            ("material", b"-----BEGIN PRIVATE KEY-----\n" + b"x" * 64, sign.Refusal.PRIVATE_KEY),
        ]:
            path = resources / name
            path.write_bytes(content)
            self.assertNotIn("example/", self.refused(refusal, sign.privacy, self.app))
            path.unlink()

    def test_updater_prefix_exempts_no_other_home_path(self):
        tray = self.app / "Contents/MacOS" / sign.programs()[0]
        brew = Path("/home") / "linuxbrew"
        prefix = str(brew / ".linuxbrew").encode() + b"/"
        head, tail = prefix[:16], prefix[-16:]
        for allowed in (b"x" * (1024 * 1024 - 16) + prefix, tail + head, head + tail):
            tray.write_bytes(allowed)
            sign.privacy(self.app)
        for other in (prefix + b"\0" + str(brew / "Documents").encode() + b"/", prefix[:-1] + b"-other/",
                      head + b"Documents/", str(Path("/home") / "example").encode() + b"/"):
            tray.write_bytes(other)
            self.refused(sign.Refusal.HOME_PATH, sign.privacy, self.app)
        tray.write_bytes(b"")
        (self.app / "Contents/Resources/text").write_bytes(prefix)
        self.refused(sign.Refusal.HOME_PATH, sign.privacy, self.app)

    def test_player_roots_laid_end_to_end_exempt_no_other_home_path(self):
        worker = self.app / "Contents/MacOS" / sign.programs()[-1]
        roots = b"/home" + b"/persistent"
        worker.write_bytes(b"x" * 64 + roots + b"BDMV/index.bdmv")
        sign.privacy(self.app)
        home = b"/home"
        for refused in (home + b"/persisten/", home + b"/other/persistent/"):
            worker.write_bytes(refused)
            self.refused(sign.Refusal.HOME_PATH, sign.privacy, self.app)
        worker.write_bytes(b"")
        (self.app / "Contents/Resources/text").write_bytes(roots + b"BDMV/")
        self.refused(sign.Refusal.HOME_PATH, sign.privacy, self.app)

    def test_notarization_needs_explicit_acceptance(self):
        submission = "00000000-0000-4000-8000-000000000001"
        for status, code in [("Accepted", 0), ("Invalid", 0), ("In Progress", 1), ("Accepted", 1)]:
            answer = json.dumps({"id": submission, "status": status}).encode()
            result = subprocess.CompletedProcess([], code, stdout=answer, stderr=b"")
            with patch.object(subprocess, "run", return_value=result), \
                    patch.object(sign, "run", return_value=b'{"issues":[]}') as log, \
                    redirect_stdout(io.StringIO()):
                if status == "Accepted" and code == 0:
                    sign.notarize("fixture.dmg", [])
                    log.assert_not_called()
                else:
                    self.refused(sign.Refusal.NOTARY_REFUSED, sign.notarize, "fixture.dmg", [])
                    log.assert_called_once_with("xcrun", "notarytool", "log", submission)


if __name__ == "__main__":
    unittest.main()
