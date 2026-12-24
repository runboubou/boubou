"""The scripts that check a release's files and attach them, with a stand-in for gh."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
MAC, LINUX = "boubou-1.2.3-beta.4-darwin-arm64.tar.gz", "boubou-1.2.3-beta.4-linux-x64.tar.gz"
# It keeps the release in release.json and lists every change in calls.
GH = f"""#!{sys.executable}
import hashlib, json, pathlib, sys
state, calls = pathlib.Path("release.json"), pathlib.Path("calls")
command, tag, *args = sys.argv[2:]
files = [a for a in args if a.startswith("files/")]
assets = [{{"name": pathlib.Path(f).name, "digest": "sha256:" + hashlib.sha256(pathlib.Path(f).read_bytes()).hexdigest()}}
          for f in files]
if command == "view":
    sys.exit(print(state.read_text()) if state.exists() else 1)
calls.open("a").write(" ".join([command, tag, *args]) + "\\n")
if command == "create":
    pathlib.Path("notes").write_text(sys.stdin.read())
    release = {{"isDraft": "--draft" in args, "assets": assets}}
else:
    release = json.loads(state.read_text())
    release["assets"] += assets
    release["isDraft"] = release["isDraft"] and "--draft=false" not in args
state.write_text(json.dumps(release))
"""


def digest(data):
    return hashlib.sha256(data).hexdigest()


class Archives(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.folder = Path(temporary.name)
        for name in (MAC, LINUX):
            self.write(name, name.encode())

    def write(self, name, data):
        (self.folder / name).write_bytes(data)
        (self.folder / f"{name}.sha256").write_text(f"{digest(data)}  {name}\n")

    def check(self, linux=digest(LINUX.encode())):
        return subprocess.run(["bash", ROOT / ".github/scripts/release_archives.sh", self.folder, "1.2.3-beta.4",
                               digest(MAC.encode()), linux], capture_output=True).returncode

    def test_only_the_built_archives_pass(self):
        self.assertEqual(self.check(), 0)
        self.assertNotEqual(self.check(linux=""), 0)
        (self.folder / "extra").touch()
        self.assertNotEqual(self.check(), 0)
        (self.folder / "extra").unlink()
        # Another archive with a matching checksum file is still not the one that was built and checked.
        self.write(LINUX, b"other")
        self.assertNotEqual(self.check(), 0)

    def test_a_damaged_or_missing_archive_fails(self):
        (self.folder / MAC).write_bytes(b"damaged")
        self.assertNotEqual(self.check(), 0)
        (self.folder / MAC).unlink()
        self.assertNotEqual(self.check(), 0)


class Publish(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.work = Path(temporary.name)
        for folder in ("bin", "files", "packaging"):
            (self.work / folder).mkdir()
        (self.work / "bin/gh").write_text(GH)
        (self.work / "bin/gh").chmod(0o755)
        (self.work / "packaging/release-notes.md").write_bytes((ROOT / "packaging/release-notes.md").read_bytes())
        for name in (MAC, LINUX):
            (self.work / "files" / name).write_bytes(name.encode())

    def publish(self, tag="v1.2.3-beta.4"):
        """Whether it succeeded, and what it changed."""
        (self.work / "calls").write_text("")
        result = subprocess.run(
            ["bash", ROOT / ".github/scripts/publish_release.sh", f"files/{MAC}", f"files/{LINUX}"], cwd=self.work,
            env={"PATH": f"{self.work}/bin:{os.environ['PATH']}", "GITHUB_REF_NAME": tag, "GITHUB_REPOSITORY": "o/r"},
            capture_output=True)
        return result.returncode == 0, [line.split()[0] for line in (self.work / "calls").read_text().splitlines()]

    def existing(self, draft, **assets):
        (self.work / "release.json").write_text(json.dumps({"isDraft": draft, "assets": [
            {"name": {"mac": MAC, "linux": LINUX}[key], "digest": f"sha256:{digest(data)}"}
            for key, data in assets.items()]}))

    def release(self):
        return json.loads((self.work / "release.json").read_text())

    def test_a_new_release_is_a_draft_until_every_file_is_attached(self):
        self.assertEqual(self.publish(), (True, ["create", "edit"]))
        create = (self.work / "calls").read_text().splitlines()[0]
        for flag in ("--draft", "--verify-tag", "--generate-notes", "--prerelease"):
            self.assertIn(flag, create.split())
        self.assertFalse(self.release()["isDraft"])
        self.assertEqual([asset["name"] for asset in self.release()["assets"]], [MAC, LINUX])
        notes = (self.work / "notes").read_text()
        self.assertNotIn("VERSION", notes)
        for name in (MAC, LINUX):
            self.assertIn(f"https://github.com/runboubou/boubou/releases/download/v1.2.3-beta.4/{name}.sha256\n", notes)

    def test_a_stable_version_is_no_prerelease(self):
        self.assertEqual(self.publish("v1.2.3"), (True, ["create", "edit"]))
        self.assertNotIn("--prerelease", (self.work / "calls").read_text())

    def test_a_rerun_keeps_identical_files_and_completes_only_a_draft(self):
        self.existing(True, mac=MAC.encode())
        self.assertEqual(self.publish(), (True, ["upload", "edit"]))
        self.assertEqual([asset["name"] for asset in self.release()["assets"]], [MAC, LINUX])
        self.assertEqual(self.publish(), (True, ["edit"]))
        self.existing(False, mac=MAC.encode())
        self.assertEqual(self.publish(), (False, []))

    def test_a_rerun_never_replaces_a_different_file(self):
        for draft in (True, False):
            with self.subTest(draft=draft):
                self.existing(draft, mac=MAC.encode(), linux=b"other")
                before = self.release()
                self.assertEqual(self.publish(), (False, []))
                self.assertEqual(self.release(), before)


if __name__ == "__main__":
    unittest.main()
