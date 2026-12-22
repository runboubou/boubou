from functools import partial
import gzip
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from io import BytesIO
import json
from pathlib import Path
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
from threading import Thread
import unittest
from unittest.mock import patch
from urllib.parse import urlsplit
from urllib.request import ProxyHandler, build_opener
import zipfile

from test_windows_installer import APP, Fixture, VERSION, digest, pe_image, stage
import public_files

SETUP = "BouBou-Setup.exe"
PATH = f"runboubou/boubou/releases/download/v{VERSION}"
TARGET = f"https://github.com/{PATH}/{SETUP}"


def zipped(name, data):
    out = BytesIO()
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as archive:
        archive.writestr(name, data)
    return out.getvalue()


def tarred(name, data):
    out = BytesIO()
    with tarfile.open(fileobj=out, mode="w:gz") as archive:
        info = tarfile.TarInfo(name)
        info.size = len(data)
        archive.addfile(info, BytesIO(data))
    return out.getvalue()


class PublicFiles(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.enterContext(patch.object(stage, "cargo_version", return_value=VERSION))
        proof = Fixture(self.root)
        proof.pack(proof.entries.items())
        proof.bundle()
        self.velopack, self.package = proof.setup.read_bytes(), proof.package.read_bytes()
        self.setup = pe_image(certificate=True) + self.velopack
        self.signatures = self.root / "windows-signatures.json"
        # The fields of verify_signatures.py that matter here.
        self.signatures.write_text(json.dumps({"schema_version": 1, "files": [
            {"path": name, "role": role, "sha256": digest(data)} for name, role, data in (
                (SETUP, "setup", self.setup), (stage.SETUP, "velopack-setup", self.velopack),
                (APP, "desktop", proof.app))]}))
        self.runner = tarred("py/python.exe", pe_image(tag=9))
        self.index = json.dumps({"version": 1, "sha256": digest(self.runner)}).encode()
        # A release's address, so that a web server on `site` answers for GitHub.
        self.site = self.root / "site"
        self.public = self.site / PATH
        self.public.mkdir(parents=True)
        for name, data in ((SETUP, self.setup), ("runner.tar.gz", self.runner), ("index.json", self.index),
                           (f"{SETUP}.sha256", f"{digest(self.setup)}  {SETUP}\n".encode())):
            (self.public / name).write_bytes(data)
        self.approved = {SETUP: digest(self.setup), "index.json": digest(self.index)}

    def check(self, target=TARGET):
        return public_files.check(self.public, target, self.signatures, self.approved)

    def refuse(self, message, **more):
        with self.assertRaisesRegex(AssertionError, message):
            self.check(**more)

    def test_the_player_downloads_the_verified_setup(self):
        approved = self.check()
        handler = partial(SimpleHTTPRequestHandler, directory=self.site)
        with patch.object(SimpleHTTPRequestHandler, "log_message"), \
                ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
            Thread(target=server.serve_forever, daemon=True).start()
            try:
                address = f"http://127.0.0.1:{server.server_port}{urlsplit(TARGET).path}"
                with build_opener(ProxyHandler({})).open(address, timeout=10) as response:
                    received = response.read()
            finally:
                server.shutdown()
        self.assertEqual(received, self.setup)
        self.assertEqual(digest(received), approved)

    def test_setup_alone_is_enough(self):
        for name in ("runner.tar.gz", "index.json", f"{SETUP}.sha256"):
            (self.public / name).unlink()
        self.assertEqual(self.check(), digest(self.setup))

    def test_a_whole_release_may_hold_the_approved_mac_files(self):
        image, runner = b"koly" + bytes(508), tarred("py/python", b"\xcf\xfa\xed\xfe")
        for name, data in (("BouBou.dmg", image), ("qwen-darwin-arm64.tar.gz", runner),
                           ("BouBou.dmg.sha256", f"{digest(image)}  BouBou.dmg\n".encode()),
                           ("macos-arm64.json", b"{}")):
            (self.public / name).write_bytes(data)
        self.refuse("BouBou.dmg must not be public")
        self.approved |= {"BouBou.dmg": digest(image), "qwen-darwin-arm64.tar.gz": digest(runner)}
        self.assertEqual(self.check(), digest(self.setup))
        (self.public / "BouBou.dmg").write_bytes(image + b"x")
        self.refuse("BouBou.dmg is not the approved one")
        # Even an approved digest does not make the inner Setup public.
        (self.public / "BouBou.dmg").write_bytes(self.velopack)
        self.approved["BouBou.dmg"] = digest(self.velopack)
        self.refuse("BouBou.dmg is not the approved one")

    def test_a_published_checksum_must_match_its_file(self):
        path = self.public / f"{SETUP}.sha256"
        for text in (f"{'0' * 64}  {SETUP}\n", f"{digest(self.setup)}  other.exe\n", ""):
            with self.subTest(text=text):
                path.write_text(text)
                self.refuse("BouBou-Setup.exe.sha256 does not match its file")
        path.write_text(f"{digest(self.setup)}  {SETUP}\n")
        path.rename(self.public / "other.exe.sha256")
        self.refuse("other.exe.sha256 does not match its file")

    def test_a_missing_or_renamed_setup_is_refused(self):
        path = self.public / SETUP
        for name in ("boubou-setup.exe", "BouBou-Setup.EXE", "BouBou-Setup (1).exe", "windows/BouBou-Setup.exe"):
            with self.subTest(name=name):
                other = self.public / name
                other.parent.mkdir(exist_ok=True)
                path.rename(other)
                self.refuse("BouBou-Setup.exe is missing")
                other.rename(path)
        path.unlink()
        self.refuse("BouBou-Setup.exe is missing")

    def test_a_substituted_setup_is_refused(self):
        for data, message in ((self.velopack, "but velopack-setup"), (self.setup + b"x", "not the verified one"),
                              (b"", "not the verified one")):
            with self.subTest(message=message, size=len(data)):
                (self.public / SETUP).write_bytes(data)
                self.refuse(message)
        (self.public / SETUP).unlink()
        (self.root / "elsewhere").write_bytes(self.setup)
        (self.public / SETUP).symlink_to(self.root / "elsewhere")
        self.refuse("not a regular file")

    def test_links_are_refused(self):
        for target in (self.root, self.root / "missing"):
            with self.subTest(target=target):
                link = self.public / "more"
                link.symlink_to(target)
                self.refuse("more is not a regular file")
                link.unlink()

    def test_no_other_program_is_public_under_any_name_or_format(self):
        ole = bytes.fromhex("d0cf11e0a1b11ae1") + bytes(504)
        for name, data in (
            (stage.SETUP, self.velopack), ("notes.txt", self.velopack), ("setup.json", self.velopack),
            ("boubou-setup.exe", self.setup), (f"old/{SETUP}", self.setup), ("BouBou", pe_image()),
            ("old.sha256", pe_image(x86=True)), ("BouBou.msi", ole), ("msi.txt", ole),
            ("BouBouApp-full.nupkg", self.package), ("BouBouApp-win-Portable.zip", zipped(APP, pe_image())),
            ("portable.json", zipped(APP, pe_image())), ("BouBou.msix", zipped(APP, pe_image())),
            ("setup.7z", b"7z\xbc\xaf\x27\x1c" + bytes(26)), ("setup.gz", gzip.compress(self.velopack)),
            ("extra.tar.gz", tarred(stage.SETUP, self.velopack)), ("install.cmd", b"start x\r\n"),
            ("install.ps1", b"Start-Process x\r\n"), ("ascii.txt", b"MZ\0\0"),
        ):
            with self.subTest(name=name):
                path = self.public / name
                path.parent.mkdir(exist_ok=True)
                path.write_bytes(data)
                self.refuse(r"must not be public \((velopack-setup|setup|unapproved file)\)")
                path.unlink()
        self.check()
        (self.public / "large.txt").write_text("x" * 1000)
        with patch.object(public_files, "TEXT_LIMIT", 999):
            self.refuse("large.txt must not be public")

    def test_only_the_approved_runner_may_hold_programs(self):
        other = tarred(stage.SETUP, self.velopack)
        (self.public / "runner.tar.gz").write_bytes(other)
        self.refuse("runner.tar.gz is not the approved runner")
        (self.public / "index.json").write_text(json.dumps({"version": 1, "sha256": digest(other)}))
        self.refuse("index.json is not the approved one")
        del self.approved["index.json"]
        self.refuse("index.json is not the approved one")
        (self.public / "index.json").unlink()
        self.refuse("runner.tar.gz is not the approved runner")

    def test_the_download_must_be_this_version_of_setup(self):
        for target in (
            TARGET.replace(SETUP, stage.SETUP), TARGET.replace(SETUP, SETUP.lower()), TARGET + "?x=1", TARGET + "/",
            TARGET.replace("https", "http"), TARGET.replace("github.com", "example.com"), "",
            TARGET.replace(VERSION, "1.2.2"), TARGET.replace(f"download/v{VERSION}", "latest/download"),
        ):
            with self.subTest(target=target):
                self.refuse("The download is", target=target)

    def test_the_evidence_must_name_a_verified_setup(self):
        inventory = json.loads(self.signatures.read_text())
        for change in ({"schema_version": 2}, {"files": inventory["files"][1:]},
                       {"files": [dict(inventory["files"][0], role="desktop")]}):
            with self.subTest(change=change):
                self.signatures.write_text(json.dumps(inventory | change))
                self.refuse("Unknown inventory|No verified BouBou-Setup.exe")

    def test_an_inventory_of_another_build_is_refused(self):
        self.approved[SETUP] = digest(b"this build")
        self.refuse("not for the approved BouBou-Setup.exe")

    def test_the_command_stops_the_job(self):
        target = TARGET.replace(VERSION, "0.0.0-other")
        result = subprocess.run([sys.executable, "-B", public_files.__file__, self.public, "--target", target,
                                 "--signatures", self.signatures, "--approved", f"{SETUP}={digest(self.setup)}"],
                                capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 1)
        self.assertIn("The download is", result.stderr)


if __name__ == "__main__":
    unittest.main()
