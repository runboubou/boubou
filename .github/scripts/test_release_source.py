"""The proof that a checkout is a published release, against a real local commit and a table of GitHub answers."""

import copy
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import release_source
from trusted_review_gate import MAINTAINERS, REPO, REPO_ID

OTHER, TAG_OBJECT, TIP = "b" * 40, "c" * 40, "d" * 40
REPOSITORY = {"id": REPO_ID, "full_name": REPO}
NOTES = "Fixes.\r\n$(touch pwned) `id` é"
RELEASE, REF, OBJECT, MAIN = "releases/7", "git/ref/tags/v1.2.3", f"git/tags/{TAG_OBJECT}", "git/ref/heads/main"
# It answers from table.json and refuses any other call.
GH = f"""#!{sys.executable}
import json, pathlib, sys
*command, path = sys.argv[1:]
assert command == ["api", "--hostname", "github.com"]
print(json.dumps(json.loads(pathlib.Path(__file__).with_name("table.json").read_text())[path]))
"""


class Source(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.environ = {
            **os.environ, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1",
            "GITHUB_EVENT_NAME": "release", "GITHUB_EVENT_PATH": str(self.root / "event.json"),
            "GITHUB_REF": "refs/tags/v1.2.3", "GITHUB_REF_PROTECTED": "true",
            "GITHUB_RUN_ID": "5", "GITHUB_RUN_ATTEMPT": "2"}
        self.git("init", "-q")
        self.commit("1.2.3")
        release = {"id": 7, "tag_name": "v1.2.3", "draft": False, "prerelease": False, "body": NOTES}
        self.event = {"action": "published", "repository": REPOSITORY, "release": release}
        self.runs = f"actions/workflows/quality.yml/runs?event=push&branch=main&head_sha={self.sha}&status=success"
        self.compare = f"compare/{self.sha}...{TIP}"
        self.table = {
            RELEASE: copy.deepcopy(release),
            REF: {"ref": "refs/tags/v1.2.3", "object": {"type": "commit", "sha": self.sha}},
            OBJECT: {"object": {"type": "commit", "sha": self.sha}},
            MAIN: {"object": {"type": "commit", "sha": TIP}},
            self.compare: {"status": "ahead", "merge_base_commit": {"sha": self.sha}},
            self.runs: {"workflow_runs": [{
                "event": "push", "head_branch": "main", "head_sha": self.sha, "status": "completed",
                "conclusion": "success", "head_repository": REPOSITORY}]}}
        self.expected = {"version": "1.2.3", "tag": "v1.2.3", "commit": self.sha, "release_id": 7,
                         "notes_sha256": hashlib.sha256(NOTES.encode()).hexdigest(), "tag_oid": self.sha}

    def git(self, *args):
        return subprocess.check_output(["git", "-c", "user.name=t", "-c", "user.email=t@example.com", *args],
                                       cwd=self.root, env=self.environ, text=True).strip()

    def commit(self, version):
        (self.root / "Cargo.toml").write_text(f'[workspace.package]\nversion = "{version}"\n')
        self.git("add", "Cargo.toml")
        self.git("commit", "-qm", version)
        self.sha = self.environ["GITHUB_SHA"] = self.git("rev-parse", "HEAD")

    def source(self, check=release_source.source):
        (self.root / "event.json").write_text(json.dumps(self.event))
        with patch.dict(os.environ, self.environ), patch.object(release_source, "ROOT", self.root), \
             patch.object(release_source, "api", self.table.__getitem__):
            return check()

    def refuses(self, message):
        with self.assertRaisesRegex(release_source.Refused, message):
            self.source()

    def test_rehearsal_only_accepts_the_requested_green_commit_on_protected_main(self):
        self.environ.update(GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_REF="refs/heads/main")
        inputs = {"operation": "rehearse", "expected": self.sha}
        self.event = {"repository": REPOSITORY, "inputs": inputs}
        self.table[MAIN]["object"]["sha"] = self.sha
        self.assertEqual(self.source(release_source.rehearsal), {"commit": self.sha, "version": "1.2.3"})
        self.refuses("tag")
        for target, key, value in ((inputs, "expected", OTHER), (inputs, "operation", "withdraw"),
                                   (self.environ, "GITHUB_REF_PROTECTED", "false"),
                                   (self.environ, "GITHUB_REF", "refs/heads/other"),
                                   (self.table[MAIN]["object"], "sha", TIP),
                                   (self.table[self.runs], "workflow_runs", [])):
            with self.subTest(key), patch.dict(target, {key: value}), self.assertRaises(release_source.Refused):
                self.source(release_source.rehearsal)

    def qualify(self):
        """Turn the fixture into a qualification that one maintainer started and another reran."""
        self.environ.update(GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_REF="refs/heads/main")
        self.event = {"repository": REPOSITORY, "inputs": {
            "operation": "qualify", "expected": self.sha, "draft_id": "7",
            "notes_sha256": self.expected["notes_sha256"]}}
        actor, rerunner, *_ = sorted(MAINTAINERS)
        run = {"head_sha": self.sha, "actor": {"id": actor}, "triggering_actor": {"id": rerunner}}
        # Reading the draft, its tag or another attempt would raise KeyError.
        self.table = {k: self.table[k] for k in (MAIN, self.runs, self.compare)}
        self.table["actions/runs/5/attempts/2"] = run
        del self.expected["tag_oid"]
        return self.event["inputs"], run

    def test_qualification_survives_later_merges_but_still_binds_the_intended_release(self):
        inputs, run = self.qualify()
        self.assertEqual(self.source(release_source.qualification), self.expected)
        for target, key, value, message in [
                (inputs, "operation", "rehearse", "exact commit"), (inputs, "expected", OTHER, "exact commit"),
                (self.environ, "GITHUB_REF_PROTECTED", "false", "exact commit"),
                (self.table[self.compare], "status", "diverged", "main does not"),
                (self.table[self.runs], "workflow_runs", [], "Quality"),
                *((inputs, "draft_id", value, "valid ID")
                  for value in ("", "0", "07", "-7", "7\n", "7/../8", "\u0667")),
                *((inputs, "notes_sha256", value, "digest") for value in ("", "A" * 64, "a" * 63, "a" * 64 + "\n")),
                (run, "head_sha", OTHER, "maintainers"),
                (run, "actor", {"id": 1}, "maintainers"), (run, "triggering_actor", {"id": 1}, "maintainers")]:
            with self.subTest(key=key, value=value), patch.dict(target, {key: value}), \
                 self.assertRaisesRegex(release_source.Refused, message):
                self.source(release_source.qualification)

    def test_lightweight_and_annotated_tags_name_the_commit(self):
        self.assertEqual(self.source(), self.expected)
        self.table[REF]["object"] = {"type": "tag", "sha": TAG_OBJECT}
        self.assertEqual(self.source(), {**self.expected, "tag_oid": TAG_OBJECT})

    def test_changed_live_evidence_is_refused(self):
        run = self.table[self.runs]["workflow_runs"][0]
        cases = [(self.table[RELEASE], key, value, message) for key, value, message in [
                     ("id", 8, "changed"), ("body", NOTES + ".", "changed"), ("body", None, "no notes"),
                     ("tag_name", "v1.2.4", "does not name"), ("draft", True, "draft"), ("prerelease", True, "draft")]]
        cases += [(run, key, value, "Quality") for key, value in [
                     ("event", "pull_request"), ("head_branch", "other"), ("head_sha", OTHER),
                     ("conclusion", "failure"),
                     ("head_repository", {"id": 1, "full_name": REPO})]]
        cases += [(self.table[self.runs], "workflow_runs", [], "Quality"),
                  (self.table[self.compare], "status", "diverged", "main does not"),
                  (self.table[self.compare], "status", "behind", "main does not"),
                  (self.table[self.compare], "merge_base_commit", {"sha": OTHER}, "main does not"),
                  (self.table[MAIN]["object"], "sha", "main", "main has no"),
                  (self.table[REF], "ref", "refs/tags/v1.2.30", "valid object"),
                  (self.table[REF]["object"], "sha", OTHER, "does not point"),
                  (self.table[REF], "object", {"type": "tag", "sha": "../../x"}, "valid object")]
        for target, key, value, message in cases:
            with self.subTest(key=key, value=value), patch.dict(target, {key: value}):
                self.refuses(message)

    def test_annotated_tag_to_anything_but_the_commit_is_refused(self):
        self.table[REF]["object"] = {"type": "tag", "sha": TAG_OBJECT}
        for target in ({"type": "commit", "sha": OTHER}, {"type": "tag", "sha": self.sha}):
            with self.subTest(target=target):
                self.table[OBJECT]["object"] = target
                self.refuses("does not point")

    def test_untrusted_event_is_refused(self):
        release = self.event["release"]
        for target, key, value, message in [
                (self.event, "action", "edited", "not a release"),
                (self.event, "repository", {"id": 1, "full_name": REPO}, "not a release"),
                (release, "id", "7/../8", "valid ID"), (release, "id", True, "valid ID"),
                (release, "id", 0, "valid ID"),
                (release, "tag_name", "v1.2.3-beta.1", "does not name"), (release, "prerelease", True, "draft"),
                (release, "prerelease", None, "draft"), (release, "body", "Other notes", "changed")]:
            with self.subTest(key=key, value=value), patch.dict(target, {key: value}):
                self.refuses(message)

    def test_notes_may_be_short_but_not_empty(self):
        for body in (" \r\n", "\u200b", "---", "<!-- Write notes here -->", "<!-- unclosed"):
            with self.subTest(body=body):
                self.event["release"]["body"] = self.table[RELEASE]["body"] = body
                self.refuses("no notes")
        self.event["release"]["body"] = self.table[RELEASE]["body"] = "修复"
        self.assertEqual(self.source()["notes_sha256"], hashlib.sha256("修复".encode()).hexdigest())

    def test_wrong_workflow_context_is_refused(self):
        for key, value, message in [
                ("GITHUB_EVENT_NAME", "push", "not a release"), ("GITHUB_REF", "refs/heads/v1.2.3", "workflow ref"),
                ("GITHUB_REF_PROTECTED", "false", "not protected"), ("GITHUB_SHA", OTHER, "checkout"),
                ("GITHUB_SHA", "HEAD", "checkout")]:
            with self.subTest(key=key, value=value), patch.dict(self.environ, {key: value}):
                self.refuses(message)

    def test_only_a_committed_stable_version_is_released(self):
        (self.root / "Cargo.toml").write_text('[workspace.package]\nversion = "9.9.9"\n')
        self.assertEqual(self.source(), self.expected)
        for version in ("1.2.3-beta.1", "1.2.3+build", "01.2.3", "1.2", "1.2.3\\n"):
            with self.subTest(version=version):
                self.commit(version)
                self.environ["GITHUB_REF"] = f"refs/tags/v{version}"
                self.refuses("stable")

    def test_command_prints_only_compact_json(self):
        scripts = self.root / ".github/scripts"
        scripts.mkdir(parents=True)
        for name in ("release_source.py", "trusted_review_gate.py"):
            shutil.copy(Path(release_source.__file__).with_name(name), scripts)
        tools = self.root / "tools"
        tools.mkdir()
        (tools / "gh").write_text(GH)
        (tools / "gh").chmod(0o755)
        self.environ["PATH"] = f"{tools}{os.pathsep}{os.environ['PATH']}"

        def run(*arguments):
            (self.root / "event.json").write_text(json.dumps(self.event))
            table = {f"repos/{REPO}/{path}": answer for path, answer in self.table.items()}
            (tools / "table.json").write_text(json.dumps(table))
            return subprocess.run([sys.executable, "-I", "-B", scripts / "release_source.py", *arguments],
                                  cwd=tools, env=self.environ, capture_output=True, text=True)

        result = run()
        self.assertEqual((result.returncode, result.stderr), (0, ""))
        self.assertEqual(result.stdout, json.dumps(self.expected, sort_keys=True, separators=(",", ":")) + "\n")
        self.assertFalse(list(self.root.rglob("pwned")))
        self.table[RELEASE]["body"] = "::set-output name=x::y"
        result = run()
        self.assertEqual((result.returncode, result.stdout), (1, ""))
        self.assertEqual(result.stderr, "Release refused: The release changed after it was published\n")
        self.qualify()
        result = run("--qualify")
        self.assertEqual((result.returncode, result.stderr), (0, ""))
        self.assertEqual(json.loads(result.stdout), self.expected)


if __name__ == "__main__":
    unittest.main()
