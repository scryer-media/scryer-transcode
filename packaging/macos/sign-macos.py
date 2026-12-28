#!/usr/bin/env python3
"""Sign Scryer Transcode.app or its disk image.

    sign-macos.py app --app APP [--identity ad-hoc|developer-id] [--notarize]
    sign-macos.py dmg --dmg DMG [--identity ad-hoc|developer-id] [--notarize]
    sign-macos.py credentials

The default identity is ad-hoc, so a local build runs without credentials.
`developer-id` reads APPLE_SIGNING_CERT_P12 and APPLE_NOTARY_KEY (both
base64), APPLE_SIGNING_CERT_PASSWORD, APPLE_NOTARY_KEY_ID and
APPLE_NOTARY_ISSUER from the environment, and puts the certificate in a
keychain of its own that is deleted at the end; it is for a CI runner.
`credentials` only checks that all of them work.

Every program files.json lists is signed with the hardened runtime, inside
out. The worker alone gets an entitlement, the one in worker.entitlements: it
loads the library of a MakeMKV the user installed, which another developer
signed. A bundle that lacks one of the programs, or holds an executable the
list does not name, is refused. Afterwards every program's own signature and
entitlements are checked again.
"""

import argparse
import base64
import contextlib
import enum
import hashlib
import importlib.util
import json
import mmap
import os
from pathlib import Path
import plistlib
import re
import secrets
import shlex
import subprocess
import sys
import tempfile
import uuid

spec = importlib.util.spec_from_file_location("installer_files", Path(__file__).parents[1] / "files.py")
installer_files = importlib.util.module_from_spec(spec)
spec.loader.exec_module(installer_files)
spec = importlib.util.spec_from_file_location("slices", Path(__file__).with_name("slices.py"))
slices = importlib.util.module_from_spec(spec)
spec.loader.exec_module(slices)

TEAM = "C66DYXXZXU"
ORG = "Scryer Media LLC"
BUNDLE_ID = "media.scryer.transcode"
# The first four bytes of a Mach-O file, thin or universal.
MACH_O = {bytes.fromhex(m) for m in (
    "feedface", "cefaedfe", "feedfacf", "cffaedfe", "cafebabe", "bebafeca", "cafebabf", "bfbafeca")}
# CS_RUNTIME in a code directory's flags.
RUNTIME_FLAG = 0x10000
# The one program that loads a library another developer signed, and what
# lets it.
WORKER = "scryer-transcode-worker"
WORKER_ENTITLEMENTS = Path(__file__).with_name("worker.entitlements")


class Identity(enum.Enum):
    AD_HOC = "ad-hoc"
    DEVELOPER_ID = "developer-id"


class Refusal(enum.Enum):
    TOOL_FAILED = "a tool failed"
    PROGRAM_MISSING = "a listed program is missing from the bundle"
    PROGRAM_UNLISTED = "the bundle holds an executable files.json does not list"
    LINK_OR_CREDENTIAL = "the bundle holds a link or a credential file"
    NO_RUNTIME = "a program was not signed with the hardened runtime"
    ENTITLEMENTS = "a program's entitlements are not the ones it is to have"
    NOT_DEVELOPER_ID = "a program does not carry the organization's timestamped signature"
    HOME_PATH = "a file may name a home directory (value suppressed)"
    PRIVATE_KEY = "a file may hold a private key (value suppressed)"
    EMAIL = "a property list may hold an email address (value suppressed)"
    CREDENTIALS_MISSING = "all five Apple signing and notarization values are required"
    IDENTITY = "expected exactly one valid Developer ID Application identity of the organization"
    CERTIFICATE = "the certificate is not the organization's, or names more than it should"
    NOTARY_NO_ANSWER = "the notary service gave no answer"
    NOTARY_REFUSED = "Apple did not accept the submission"


class SigningError(Exception):
    def __init__(self, refusal, detail=""):
        super().__init__(f"{refusal.value}: {detail}" if detail else refusal.value)
        self.refusal = refusal


def run(*args, data=None, with_stderr=False):
    """Run a tool and return its output. Its arguments never reach an error:
    one of them is the import password."""
    result = subprocess.run(args, input=data, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if result.returncode:
        if args[0] in ("codesign", "spctl") or args[:2] == ("xcrun", "stapler"):
            print(result.stderr.decode(errors="replace")[:1500], file=sys.stderr)
        raise SigningError(Refusal.TOOL_FAILED, f"{args[0]} {args[1]} ({result.returncode})")
    return result.stdout + result.stderr if with_stderr else result.stdout


def programs():
    return installer_files.programs(installer_files.Platform.MACOS)


def check_programs(app):
    """The bundle's programs, refused unless they are exactly the listed ones."""
    folder = app / "Contents/MacOS"
    listed = [folder / name for name in programs()]
    for path in listed:
        if path.is_symlink() or not path.is_file():
            raise SigningError(Refusal.PROGRAM_MISSING, path.relative_to(app).as_posix())
    for path in app.rglob("*"):
        if path.is_symlink():
            raise SigningError(Refusal.LINK_OR_CREDENTIAL, path.relative_to(app).as_posix())
        if not path.is_file() or path in listed:
            continue
        with path.open("rb") as stream:
            executable = stream.read(4) in MACH_O
        if executable or path.stat().st_mode & 0o111 or folder in path.parents:
            raise SigningError(Refusal.PROGRAM_UNLISTED, path.relative_to(app).as_posix())
    return listed


def identifier(program):
    """The tray is the bundle's own program; the others get a name below it."""
    return f"{BUNDLE_ID}.{program.name}"


def entitled(program):
    """The entitlements a program is to be signed with."""
    if program.name != WORKER:
        return {}
    with WORKER_ENTITLEMENTS.open("rb") as stream:
        return plistlib.load(stream)


def sign_app(app, arguments, identity):
    listed = check_programs(app)
    sign = ["codesign", *arguments, "--force", "--options", "runtime"]
    with (app / "Contents/Info.plist").open("rb") as stream:
        main = app / "Contents/MacOS" / plistlib.load(stream)["CFBundleExecutable"]
    if entitled(main):
        raise SigningError(Refusal.ENTITLEMENTS, main.name)
    for program in listed:
        if program != main:
            extra = ["--entitlements", WORKER_ENTITLEMENTS] if entitled(program) else []
            run(*sign, *extra, "--identifier", identifier(program), program)
    # Signing the bundle signs its main program and seals the rest.
    run(*sign, "--identifier", BUNDLE_ID, app)
    verify_app(app, identity)


def signature_problem(details, identity):
    """What is wrong with one program's signature, from `codesign -d` output."""
    flags = re.search(r"^CodeDirectory .*\bflags=0x([0-9a-f]+)", details, re.M)
    if not flags or not int(flags.group(1), 16) & RUNTIME_FLAG:
        return Refusal.NO_RUNTIME
    if identity is Identity.DEVELOPER_ID:
        wanted = (f"Authority=Developer ID Application: {ORG} ({TEAM})", f"TeamIdentifier={TEAM}")
        lines = details.splitlines()
        if any(line not in lines for line in wanted) or not re.search(r"^Timestamp=", details, re.M):
            return Refusal.NOT_DEVELOPER_ID
    return None


def verify_app(app, identity):
    for program in check_programs(app):
        run("codesign", "--verify", "--strict", program)
        # codesign verifies every slice, but shows one unless it is named.
        for choice in [["--architecture", cut.name] for cut in slices.architectures(program)] or [[]]:
            details = run("codesign", "--display", "--verbose=2", *choice, program, with_stderr=True)
            problem = signature_problem(details.decode(errors="replace"), identity)
            if problem:
                raise SigningError(problem, " ".join([program.name, *choice[1:]]))
            held = run("codesign", "--display", "--entitlements", "-", "--xml", *choice, program)
            if (plistlib.loads(held) if held.strip() else {}) != entitled(program):
                raise SigningError(Refusal.ENTITLEMENTS, " ".join([program.name, *choice[1:]]))
    run("codesign", "--verify", "--deep", "--strict", app)
    print(f"{len(programs())} programs and the bundle are signed ({identity.value})", flush=True)


def check_subject(subject):
    expected = {
        "UID": TEAM, "OU": TEAM, "O": ORG, "C": "US",
        "CN": f"Developer ID Application: {ORG} ({TEAM})",
    }
    fields = subject.removeprefix("subject=").strip().split(",")
    if sorted(fields) != sorted(f"{k}={v}" for k, v in expected.items()):
        raise SigningError(Refusal.CERTIFICATE)


def developer_id(chain):
    label = f"Developer ID Application: {ORG} ({TEAM})"
    valid = run("security", "find-identity", "-v", "-p", "codesigning", chain).decode()
    matches = re.findall(r'^\s*\d+\) ([A-F0-9]{40}) "([^"]+)"', valid, re.M)
    if len(matches) != 1 or matches[0][1] != label:
        raise SigningError(Refusal.IDENTITY)
    fingerprint = matches[0][0]
    pem = run("security", "find-certificate", "-c", label, "-p", chain)
    der = run("openssl", "x509", "-outform", "DER", data=pem)
    if hashlib.sha1(der).hexdigest().upper() != fingerprint:
        raise SigningError(Refusal.CERTIFICATE)
    run("openssl", "x509", "-noout", "-checkend", "0", data=pem)
    subject = run("openssl", "x509", "-noout", "-subject", "-nameopt", "RFC2253", data=pem).decode()
    check_subject(subject.splitlines()[0])
    details = run("openssl", "x509", "-text", "-noout", data=pem)
    if b"@" in details or b"Subject Alternative Name" in details:
        raise SigningError(Refusal.CERTIFICATE)
    return fingerprint


def privacy(app):
    """Refuse a bundle that would publish a home path, a key or an address."""
    # Bytes application-updater embeds: a system-wide installation prefix, and
    # that prefix as the two overlapping 16-byte halves an optimized build
    # compares it by.
    prefix = os.fsencode(Path("/home") / "linuxbrew" / ".linuxbrew") + b"/"
    head, tail = prefix[:16], prefix[-16:]
    # Two roots of the Blu-ray Java player's own file tree, which a build may
    # lay end to end: neither is a path on any machine.
    player = b"/home" + b"/persistent"
    for path in app.rglob("*"):
        name = path.relative_to(app).as_posix()
        if path.is_symlink() or path.suffix.lower() in {".key", ".pem", ".p8", ".p12", ".pfx"}:
            raise SigningError(Refusal.LINK_OR_CREDENTIAL, name)
        if not path.is_file() or not path.stat().st_size:
            continue
        executable = app / "Contents/MacOS" in path.parents
        with path.open("rb") as stream, mmap.mmap(stream.fileno(), 0, access=mmap.ACCESS_READ) as data:
            for match in re.finditer(rb"(?:/Users|/home)/(?!runner/|Shared/)[\w.-]+/", data):
                start = match.start()
                if executable and data[start:start + len(prefix)] == prefix:
                    continue
                if executable and data[start:start + len(player)] == player:
                    continue
                if executable and data[start:start + 16] == head and tail in (
                        data[max(start - 16, 0):start], data[start + 16:start + 32]):
                    continue
                raise SigningError(Refusal.HOME_PATH, name)
            if re.search(rb"-----BEGIN (?:[A-Z]+ )?PRIVATE KEY-----\s+[A-Za-z0-9+/]{32}", data):
                raise SigningError(Refusal.PRIVATE_KEY, name)
            if path.suffix == ".plist" and re.search(rb"[\w.+-]+@[\w.-]+\.\w+", data):
                raise SigningError(Refusal.EMAIL, name)


def notarize(submitted, auth):
    tool = ["xcrun", "notarytool"]
    response = subprocess.run([*tool, "submit", submitted, *auth, "--wait", "--timeout", "45m",
                               "--output-format", "json"], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if not response.stdout:
        raise SigningError(Refusal.NOTARY_NO_ANSWER)
    result = json.loads(response.stdout)
    submission = str(uuid.UUID(result["id"]))
    print(f"Apple submission {submission}", flush=True)
    if response.returncode or result.get("status") != "Accepted":
        log = json.loads(run(*tool, "log", submission, *auth))
        for issue in (log.get("issues") or [])[:20]:
            print("Apple issue", issue.get("code"), issue.get("severity"), issue.get("docUrl"))
        raise SigningError(Refusal.NOTARY_REFUSED)
    print("Apple accepted the submission", flush=True)


def staple(item):
    run("xcrun", "stapler", "staple", item)
    run("xcrun", "stapler", "validate", item)


@contextlib.contextmanager
def developer_id_keychain(scratch):
    """codesign's arguments and notarytool's, for as long as the keychain lives."""
    names = ["SIGNING_CERT_P12", "SIGNING_CERT_PASSWORD", "NOTARY_KEY", "NOTARY_KEY_ID", "NOTARY_ISSUER"]
    values = [os.environ.pop("APPLE_" + name, "") for name in names]
    if not all(values):
        raise SigningError(Refusal.CREDENTIALS_MISSING)
    p12, password, key, key_id, issuer = values
    cert = scratch / "identity.p12"
    private = scratch / "AuthKey.p8"
    cert.write_bytes(base64.b64decode(p12))
    private.write_bytes(base64.b64decode(key))
    auth = ["--key", private, "--key-id", key_id, "--issuer", issuer]
    chain = scratch / "build.keychain-db"
    token = secrets.token_hex(32)
    original = shlex.split(run("security", "list-keychains", "-d", "user").decode())
    run("security", "create-keychain", "-p", token, chain)
    try:
        run("security", "list-keychains", "-d", "user", "-s", chain, *original)
        run("security", "unlock-keychain", "-p", token, chain)
        run("security", "import", cert, "-k", chain, "-P", password, "-T", "/usr/bin/codesign")
        run("security", "set-key-partition-list", "-S", "apple-tool:,apple:", "-s", "-k", token, chain)
        fingerprint = developer_id(chain)
        run("xcrun", "notarytool", "history", *auth, "--output-format", "json")
        print("Developer ID and notary credentials work", flush=True)
        yield ["--keychain", chain, "--sign", fingerprint, "--timestamp"], auth
    finally:
        try:
            run("security", "list-keychains", "-d", "user", "-s", *original)
        finally:
            run("security", "delete-keychain", chain)


@contextlib.contextmanager
def signer(identity, scratch):
    if identity is Identity.AD_HOC:
        yield ["--sign", "-", "--timestamp=none"], None
    else:
        with developer_id_keychain(scratch) as arguments:
            yield arguments


def app_command(app, identity, wants_notary, scratch):
    with signer(identity, scratch) as (arguments, auth):
        if identity is Identity.DEVELOPER_ID:
            privacy(app)
        sign_app(app, arguments, identity)
        if wants_notary:
            archive = scratch / "app.zip"
            run("ditto", "-c", "-k", "--keepParent", app, archive)
            notarize(archive, auth)
            staple(app)
            run("spctl", "--assess", "--type", "execute", app)
            verify_app(app, identity)


def dmg_command(dmg, identity, wants_notary, scratch):
    with signer(identity, scratch) as (arguments, auth):
        run("codesign", *arguments, "--force", dmg)
        run("codesign", "--verify", dmg)
        if wants_notary:
            notarize(dmg, auth)
            staple(dmg)
            run("spctl", "--assess", "--type", "open", "--context", "context:primary-signature", dmg)
        print(f"the disk image is signed ({identity.value})", flush=True)


def parse(argv):
    parser = argparse.ArgumentParser(description="Sign Scryer Transcode.app or its disk image.")
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("app", "dmg"):
        command = commands.add_parser(name)
        command.add_argument(f"--{name}", dest="path", type=Path, required=True)
        command.add_argument("--identity", type=Identity, default=Identity.AD_HOC)
        command.add_argument("--notarize", action="store_true")
    commands.add_parser("credentials")
    args = parser.parse_args(argv)
    if args.command != "credentials" and args.notarize and args.identity is Identity.AD_HOC:
        parser.error("--notarize needs --identity developer-id")
    return args


def main(argv):
    args = parse(argv)
    with tempfile.TemporaryDirectory() as directory:
        scratch = Path(directory)
        try:
            if args.command == "credentials":
                with developer_id_keychain(scratch):
                    pass
            elif args.command == "app":
                app_command(args.path, args.identity, args.notarize, scratch)
            else:
                dmg_command(args.path, args.identity, args.notarize, scratch)
        except SigningError as error:
            print(f"signing stopped: {error}", file=sys.stderr)
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
