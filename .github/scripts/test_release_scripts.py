"""The scripts that check a release's files and attach them, with a stand-in for gh."""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import textwrap
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[2]
MAC, LINUX = "boubou-1.2.3-beta.4-darwin-arm64.tar.gz", "boubou-1.2.3-beta.4-linux-x64.tar.gz"
RECEIPT, INSTALLER = "macos-arm64.json", "BouBou.dmg"
# It keeps the release in release.json and lists every change in calls.
GH = f"""#!{sys.executable}
import hashlib, json, pathlib, sys
state, calls = pathlib.Path("release.json"), pathlib.Path("calls")
command, tag, *args = sys.argv[2:]
files = [a for a in args if a.startswith("release/")]
assets = [{{"name": pathlib.Path(f).name, "digest": "sha256:" + hashlib.sha256(pathlib.Path(f).read_bytes()).hexdigest()}}
          for f in files]
if command == "view":
    sys.exit(print(state.read_text()) if state.exists() else 1)
calls.open("a").write(" ".join([command, tag, *args]) + "\\n")
if command == "create":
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
        for folder in ("bin", "release"):
            (self.work / folder).mkdir()
        (self.work / "bin/gh").write_text(GH)
        (self.work / "bin/gh").chmod(0o755)
        for name in (RECEIPT, INSTALLER):
            (self.work / "release" / name).write_bytes(name.encode())

    def publish(self, tag="v1.2.3-beta.4"):
        """Whether it succeeded, and what it changed."""
        (self.work / "calls").write_text("")
        result = subprocess.run(
            ["bash", ROOT / ".github/scripts/publish_release.sh", f"release/{RECEIPT}", f"release/{INSTALLER}"],
            cwd=self.work,
            env={"PATH": f"{self.work}/bin:{os.environ['PATH']}", "GITHUB_REF_NAME": tag, "GITHUB_REPOSITORY": "o/r"},
            capture_output=True)
        return result.returncode == 0, [line.split()[0] for line in (self.work / "calls").read_text().splitlines()]

    def existing(self, draft, **assets):
        (self.work / "release.json").write_text(json.dumps({"isDraft": draft, "assets": [
            {"name": {"receipt": RECEIPT, "installer": INSTALLER, "mac": MAC}[key], "digest": f"sha256:{digest(data)}"}
            for key, data in assets.items()]}))

    def release(self):
        return json.loads((self.work / "release.json").read_text())

    def test_a_new_release_is_a_draft_until_every_file_is_attached(self):
        self.assertEqual(self.publish(), (True, ["create", "edit"]))
        create = (self.work / "calls").read_text().splitlines()[0]
        for flag in ("--draft", "--verify-tag", "--generate-notes", "--prerelease"):
            self.assertIn(flag, create.split())
        self.assertFalse(self.release()["isDraft"])
        self.assertEqual([asset["name"] for asset in self.release()["assets"]], [RECEIPT, INSTALLER])

    def test_a_stable_version_is_no_prerelease(self):
        self.assertEqual(self.publish("v1.2.3"), (True, ["create", "edit"]))
        self.assertNotIn("--prerelease", (self.work / "calls").read_text())

    def test_a_rerun_keeps_identical_files_and_completes_only_a_draft(self):
        self.existing(True, receipt=RECEIPT.encode())
        self.assertEqual(self.publish(), (True, ["upload", "edit"]))
        self.assertEqual([asset["name"] for asset in self.release()["assets"]], [RECEIPT, INSTALLER])
        self.assertEqual(self.publish(), (True, ["edit"]))
        self.existing(False, receipt=RECEIPT.encode())
        self.assertEqual(self.publish(), (False, []))

    def test_an_old_draft_with_a_native_archive_stays_private(self):
        self.existing(True, mac=MAC.encode())
        self.assertEqual(self.publish(), (False, []))
        self.assertTrue(self.release()["isDraft"])

    def test_a_rerun_never_replaces_a_different_file(self):
        for draft in (True, False):
            with self.subTest(draft=draft):
                self.existing(draft, receipt=RECEIPT.encode(), installer=b"other")
                before = self.release()
                self.assertEqual(self.publish(), (False, []))
                self.assertEqual(self.release(), before)


class ReleaseJob(unittest.TestCase):
    def test_release_can_read_the_voice_check_on_the_tagged_commit(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        verify = re.search(r"\n  verify:\n((?:    .*\n)+)", workflow)[1]
        self.assertIn("statuses: read", verify)

    def commands(self, step):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        return textwrap.dedent(re.search(rf"- name: {step}\n.*?run: \|\n(.*?)(?:\n {{2,6}}\S|\Z)", workflow, re.S)[1])

    def test_tag_requires_successful_push_checks_on_the_tagged_commit(self):
        version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
        sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
        command = self.commands("Check that the tag names the version on main")
        stub = """
        gh() {
          case "$2" in
            "repos/o/r/compare/$SHA...main") echo ahead ;;
            "repos/o/r/actions/workflows/quality.yml/runs?event=push&branch=main&head_sha=$SHA&status=success") echo "$PASSES" ;;
            *) return 1 ;;
          esac
        }
        """
        for count in ("0", "1"):
            env = dict(os.environ, SHA=sha, PASSES=count, GITHUB_REF_NAME=f"v{version}", GITHUB_REPOSITORY="o/r")
            result = subprocess.run(["bash", "-ec", stub + command], cwd=ROOT, env=env, capture_output=True)
            self.assertEqual(result.returncode == 0, count == "1", result.stderr)

    def test_a_release_checks_but_withholds_the_archives(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        with tempfile.TemporaryDirectory() as temporary:
            temporary = Path(temporary)
            checkout = temporary / "checkout"
            subprocess.run(["git", "checkout-index", "--all", f"--prefix={checkout}/"], cwd=ROOT, check=True)
            (checkout / "release").mkdir()
            # A download adds its files to whatever the folder already holds.
            archives = checkout / re.search(r"name: boubou-native-cli\n +path: (\S+)", workflow)[1]
            archives.mkdir(exist_ok=True)
            for name in (MAC, LINUX):
                (archives / name).write_bytes(name.encode())
                (archives / f"{name}.sha256").write_text(f"{digest(name.encode())}  {name}\n")
            (temporary / "gh").write_text(GH)
            (temporary / "gh").chmod(0o755)
            env = {"PATH": f"{temporary}:{os.environ['PATH']}", "GITHUB_REF_NAME": "v1.2.3-beta.4",
                   "GITHUB_REPOSITORY": "o/r", "MAC_ARCHIVE": digest(MAC.encode()),
                   "LINUX_ARCHIVE": digest(LINUX.encode()), "MAC_SHA": ""}
            for step in ("Check the command-line archives", "Publish the checked release assets"):
                result = subprocess.run(["bash", "-e", "-c", self.commands(step)], cwd=checkout, env=env,
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            release = json.loads((checkout / "release.json").read_text())
        self.assertFalse(release["isDraft"])
        self.assertEqual(release["assets"], [])


class WindowsSpeechEvidence(unittest.TestCase):
    WORKFLOW = ".github/workflows/windows-native-speech.yml"

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.work = Path(temporary.name)
        self.git("init", "-q")
        self.speech = (ROOT / self.WORKFLOW).read_text()
        self.first = self.commit(self.WORKFLOW, self.speech)

    def git(self, *args):
        return subprocess.check_output(["git", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false",
                                        *args], cwd=self.work, text=True).strip()

    def commit(self, name, text=""):
        (self.work / name).parent.mkdir(parents=True, exist_ok=True)
        (self.work / name).write_text(text)
        self.git("add", ".")
        self.git("commit", "-qm", name)
        return self.git("rev-parse", "HEAD")

    def check(self, commit="", event="push"):
        """Whether it passed when only this commit has a successful run, and the commits it asked about."""
        installer = (ROOT / ".github/workflows/windows-installer.yml").read_text()
        step = re.search(r"- name: Require the real Windows models.*?run: \|\n(.*?)\n\n", installer, re.S)[1]
        stub = """
        gh() {
          echo "$2" >> calls
          case "$2" in
            *"head_sha=$PASSED&"*) echo "{\\"workflow_runs\\": [{\\"event\\": \\"$EVENT\\", \\"html_url\\": \\"run\\"}]}" ;;
            *) echo '{"workflow_runs": []}' ;;
          esac | jq -r "$4"
        }
        """
        (self.work / "calls").write_text("")
        env = dict(os.environ, PASSED=commit, EVENT=event, GITHUB_REPOSITORY="o/r")
        result = subprocess.run(["bash", "-ec", stub + textwrap.dedent(step)], cwd=self.work, env=env, capture_output=True)
        asked = re.findall(r"^repos/o/r/actions/workflows/windows-native-speech\.yml/runs\?head_sha=(\w+)&status=success$",
                           (self.work / "calls").read_text(), re.M)
        return result.returncode == 0, asked

    def test_the_last_relevant_commit_or_the_tag_must_have_passed(self):
        relevant = self.commit("engines/a.rs")
        for name in ("engines/README.md", "server/examples/a.py", "tests/unit/test.py"):
            self.commit(name)
        tag = self.commit("docs/a.md")
        self.assertEqual(self.check(relevant), (True, [relevant]))
        self.assertEqual(self.check(relevant, "workflow_dispatch"), (True, [relevant]))
        self.assertEqual(self.check(tag), (True, [relevant, tag]))
        self.assertEqual(self.check(self.first), (False, [relevant, tag]))
        self.assertEqual(self.check(relevant, "pull_request"), (False, [relevant, tag]))

    def test_comments_and_other_events_do_not_change_the_push_paths(self):
        speech = self.speech.replace("      - '!server", "    # Exclusions\n      - '!server")
        speech = speech.replace("  workflow_dispatch:", "  pull_request:\n    paths:\n      - 'docs/**'")
        self.commit(self.WORKFLOW, speech)
        relevant = self.commit("tests/smoke/api.py")
        self.commit("engines/audio/README.md")
        self.commit("docs/a.md")
        self.assertEqual(self.check(relevant), (True, [relevant]))

    def test_an_unreadable_path_list_asks_for_no_run(self):
        for old, new in (("- 'engines/**'", "- engines/**"), ("    paths:", "    paths-ignore:"),
                         ("  workflow_dispatch:", "      - 'server/examples/client.py'\n  workflow_dispatch:"),
                         (f"- '{self.WORKFLOW}'", "- '.github/workflows/other.yml'")):
            with self.subTest(new=new):
                self.assertIn(old, self.speech)
                tag = self.commit(self.WORKFLOW, self.speech.replace(old, new))
                self.assertEqual(self.check(tag), (False, []))


if __name__ == "__main__":
    unittest.main()
