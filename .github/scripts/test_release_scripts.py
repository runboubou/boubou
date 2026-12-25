"""The scripts that check and publish a release, with stand-ins for the storage, its address and gh."""

import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[2]
MAC, LINUX = "boubou-1.2.3-beta.4-darwin-arm64.tar.gz", "boubou-1.2.3-beta.4-linux-x64.tar.gz"
PUBLIC = "https://dl.runboubou.com/"
# The storage is the folder `bucket`. `aws` and `gh` list every change in `calls`, `gh` keeps the release in release.json.
STAND_INS = {"aws": """
if sys.argv[1] == "s3api":
    key = sys.argv[sys.argv.index("--prefix") + 1]
    sys.exit(1) if pathlib.Path("offline").exists() else print(key if (bucket / key).exists() else "None")
else:
    *options, source, target = sys.argv[3:]
    target = bucket / target.removeprefix("s3://downloads/")
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(sys.stdin.buffer.read() if source == "-" else pathlib.Path(source).read_bytes())
    change(target.relative_to(bucket), *options)
""", "curl": """
file = bucket / next(a for a in sys.argv if a.startswith(PUBLIC)).removeprefix(PUBLIC)
if not file.exists():
    sys.exit(22)
if "-o" not in sys.argv:
    sys.stdout.buffer.write(file.read_bytes())
""", "gh": """
state = pathlib.Path("release.json")
if sys.argv[2] == "view":
    sys.exit(not state.exists())
state.write_text(json.dumps(sys.argv[3:]))
change("release")
"""}
STAND_IN = f"""#!{sys.executable}
import json, pathlib, sys
PUBLIC, bucket = {PUBLIC!r}, pathlib.Path("bucket")
def change(*what):
    with open("calls", "a") as calls:
        print(*what, file=calls)
"""


def stand_in(folder):
    folder.mkdir()
    for name, script in STAND_INS.items():
        (folder / name).write_text(STAND_IN + script)
        (folder / name).chmod(0o755)
    return {"PATH": f"{folder}:{os.environ['PATH']}", "R2_BUCKET": "downloads"}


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


class Downloads(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.env = stand_in(self.work / "bin")
        (self.work / "file").write_text("new")

    def run_script(self, *args):
        """The script's exit status, and what it changed."""
        (self.work / "calls").write_text("")
        result = subprocess.run(["bash", ROOT / ".github/scripts/downloads.sh", *args], cwd=self.work, env=self.env,
                                capture_output=True, text=True)
        return result.returncode, [line.split()[0] for line in (self.work / "calls").read_text().splitlines()]

    def test_a_file_is_uploaded_once_and_never_replaced(self):
        upload = ("upload", "mac/1.2.3/BouBou.dmg", "file")
        self.assertEqual(self.run_script(*upload), (0, ["mac/1.2.3/BouBou.dmg"]))
        self.assertEqual(self.run_script(*upload), (0, []))
        (self.work / "file").write_text("other")
        self.assertEqual(self.run_script(*upload), (1, []))
        self.assertEqual((self.work / "bucket/mac/1.2.3/BouBou.dmg").read_text(), "new")
        # Without an answer about what is there, nothing is written.
        (self.work / "offline").touch()
        self.assertEqual(self.run_script("upload", "mac/1.2.4/BouBou.dmg", "file"), (1, []))

    def test_only_a_version_that_is_there_becomes_the_current_one(self):
        self.assertEqual(self.run_script("point", "windows", "1.2.3")[1], [])
        for version, channel in (("1.2.3", "stable"), ("1.2.4-beta.1", "beta"), ("1.2.2", "stable")):
            self.run_script("upload", f"windows/{version}/BouBou-Setup.exe", "file")
            self.assertEqual(self.run_script("point", "windows", version), (0, [f"windows/{channel}.json"]))
            self.assertIn("--cache-control no-store", (self.work / "calls").read_text())
            pointer = json.loads((self.work / f"bucket/windows/{channel}.json").read_text())
            self.assertEqual(pointer, {"version": version})
        self.assertNotEqual(self.run_script("point", "linux", "1.2.3")[0], 0)


class ReleaseJob(unittest.TestCase):
    def test_a_release_uploads_the_downloads_and_withholds_the_archives(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()

        def commands(step):
            return textwrap.dedent(re.search(rf"- name: {step}\n.*?run: \|\n(.*?)(?:\n {{6}}\S|\Z)", workflow, re.S)[1])

        def manifest(runner):
            return json.dumps({"url": f"{PUBLIC}runners/{digest(runner)}.tar.gz"}).encode()

        with tempfile.TemporaryDirectory() as temporary:
            temporary = Path(temporary)
            checkout = temporary / "checkout"
            subprocess.run(["git", "checkout-index", "--all", f"--prefix={checkout}/"], cwd=ROOT, check=True)
            shutil.copy(ROOT / ".github/scripts/downloads.sh", checkout / ".github/scripts")
            for folder in ("candidate", "installer", "bucket/runners"):
                (checkout / folder).mkdir(parents=True)
            # A download adds its files to whatever the folder already holds.
            archives = checkout / re.search(r"name: boubou-native-cli\n +path: (\S+)", workflow)[1]
            archives.mkdir(exist_ok=True)
            runners = {MAC: {"runtime.json": b"mac runner"},
                       LINUX: {"runtime.json": b"linux runner", "runtime-cpu.json": b"cpu runner"}}
            for name, files in runners.items():
                with tarfile.open(archives / name, "w:gz") as archive:
                    for file, runner in files.items():
                        info = tarfile.TarInfo(f"{name.removesuffix('.tar.gz')}/qwen/{file}")
                        info.size = len(manifest(runner))
                        archive.addfile(info, io.BytesIO(manifest(runner)))
                (archives / f"{name}.sha256").write_text(f"{digest((archives / name).read_bytes())}  {name}\n")
            for runner in runners[LINUX].values():
                (checkout / f"bucket/runners/{digest(runner)}.tar.gz").write_bytes(runner)
            (checkout / "candidate/runner.tar.gz").write_bytes(b"mac runner")
            (checkout / "candidate/runtime.json").write_bytes(manifest(b"mac runner"))
            (checkout / "installer/BouBou.dmg").write_bytes(b"installer")
            env = {**stand_in(temporary / "bin"), "GITHUB_REF_NAME": "v1.2.3-beta.4", "GITHUB_REPOSITORY": "o/r",
                   "GITHUB_ENV": str(temporary / "env"), "MAC_SHA": digest(b"installer"),
                   "MAC_ARCHIVE": digest((archives / MAC).read_bytes()),
                   "LINUX_ARCHIVE": digest((archives / LINUX).read_bytes()), "RUNNER_SHA": digest(b"mac runner")}
            for step in ("Check the command-line archives", "Check the runners",
                         "Upload what people download, then publish the release"):
                result = subprocess.run(["bash", "-e", "-c", commands(step)], cwd=checkout, env=env,
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            changes = [line.split()[0] for line in (checkout / "calls").read_text().splitlines()]
            release = json.loads((checkout / "release.json").read_text())
            self.assertEqual((temporary / "env").read_text(), f"RUNNER_SHA={digest(b'mac runner')}\n")
        # The pointer moves last, and no file is attached to the release.
        self.assertEqual(changes, [f"runners/{digest(b'mac runner')}.tar.gz", "mac/1.2.3-beta.4/BouBou.dmg", "release",
                                   "mac/beta.json"])
        self.assertEqual(release, ["v1.2.3-beta.4", "--repo", "o/r", "--verify-tag", "--generate-notes", "--notes",
                                   f"[Download for Mac]({PUBLIC}mac/1.2.3-beta.4/BouBou.dmg)", "--prerelease"])


if __name__ == "__main__":
    unittest.main()
