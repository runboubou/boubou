"""Check native CLI archives and the Windows speech prerequisite."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[2]
MAC, LINUX = "boubou-1.2.3-beta.4-darwin-arm64.tar.gz", "boubou-1.2.3-beta.4-linux-x64.tar.gz"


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
