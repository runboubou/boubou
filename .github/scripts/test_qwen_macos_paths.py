import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import qwen_macos_paths as scope


class CensusTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.git("init", "-q")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.test")
        self.put("seed", "seed")
        self.commit()
        self.initial = self.sha()
        self.git("checkout", "-qb", "head")

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.root, stderr=subprocess.PIPE).decode().strip()

    def put(self, name, value):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(value)

    def commit(self):
        self.git("add", "-A")
        self.git("commit", "-qm", "fixture")

    def sha(self):
        return self.git("rev-parse", "HEAD")

    def merge(self, base_edits=None):
        head = self.sha()
        self.git("checkout", "-q", "--detach", self.initial)
        if base_edits:
            base_edits()
            self.commit()
        base = self.sha()
        self.git("merge", "--no-ff", "-qm", "merge", head)
        return self.sha(), base, head

    def decide(self, revisions):
        with patch.object(scope, "git", side_effect=lambda *args: subprocess.check_output(["git", *args], cwd=self.root, stderr=subprocess.DEVNULL)):
            try:
                return scope.windows_only(*revisions)
            except subprocess.SubprocessError:
                return False

    def test_allowed_multiple_commits_rename_delete_and_unusual_names(self):
        self.put("src/modular/windows/old", "old")
        self.put("src/modular/windows/delete", "delete")
        self.commit()
        (self.root / "src/modular/windows/old").rename(self.root / "src/modular/windows/new")
        (self.root / "src/modular/windows/delete").unlink()
        self.put("packaging/qwen/windows/space \tnewline\n", "new")
        self.commit()
        self.assertTrue(self.decide(self.merge()))

    def test_mixed_and_prefix_boundaries(self):
        for path in ("src/link/writer.rs", "Cargo.toml", "docs/readme.md", "src/modular/windows.rs", "src/modular/windows-extra/x", "src/modular/Windows/x"):
            with self.subTest(path=path):
                self.git("checkout", "-q", "head")
                self.git("reset", "--hard", "-q", self.initial)
                self.put("src/modular/windows/a", "a")
                if path == "src/modular/Windows/x":
                    # The working tree may alias Windows and windows; stage the
                    # exact spelling directly rather than letting git add fold it.
                    self.git("config", "core.ignorecase", "true")
                    self.git("add", "-A")
                    blob = self.git("hash-object", "-w", "seed")
                    self.git("update-index", "--add", "--cacheinfo", f"100644,{blob},{path}")
                    self.git("commit", "-qm", "fixture")
                    names = self.git("ls-tree", "-r", "--name-only", "HEAD").splitlines()
                    self.assertIn("src/modular/windows/a", names)
                    self.assertIn(path, names)
                else:
                    self.put(path, "shared")
                    self.commit()
                self.assertFalse(self.decide(self.merge()))

    def test_identical_shared_edit_on_both_branches(self):
        self.put("src/modular/windows/a", "a")
        self.put("shared", "same")
        self.commit()
        self.assertFalse(self.decide(self.merge(lambda: self.put("shared", "same"))))

    def test_base_only_shared_edit(self):
        self.put("src/modular/windows/a", "a")
        self.commit()
        self.assertTrue(self.decide(self.merge(lambda: self.put("shared", "base"))))

    def test_cross_boundary_rename_and_shared_deletion(self):
        self.put("shared", "old")
        self.commit()
        self.initial = self.sha()
        (self.root / "shared").rename(self.root / "moved")
        self.put("src/modular/windows/a", "a")
        self.commit()
        self.assertFalse(self.decide(self.merge()))

    def test_base_moves_windows_file_into_shared_code(self):
        original = "one\ntwo\nthree\nfour\nfive\n"
        self.put("src/modular/windows/a", original)
        self.commit()
        self.initial = self.sha()
        self.put("src/modular/windows/a", original + "head\n")
        self.commit()

        def move():
            (self.root / "src/modular/windows/a").rename(self.root / "shared")

        self.assertFalse(self.decide(self.merge(move)))

    def test_rename_into_and_out_of_windows(self):
        for source, target in (("shared", "src/modular/windows/a"), ("src/modular/windows/a", "shared")):
            with self.subTest(source=source):
                self.git("checkout", "-q", "head")
                self.git("reset", "--hard", "-q", self.initial)
                self.put(source, "original")
                self.commit()
                base = self.sha()
                target_path = self.root / target
                target_path.parent.mkdir(parents=True, exist_ok=True)
                (self.root / source).rename(target_path)
                self.commit()
                old_initial = self.initial
                self.initial = base
                self.assertFalse(self.decide(self.merge()))
                self.initial = old_initial

    def test_wrong_parents_merge_and_missing_objects(self):
        self.put("src/modular/windows/a", "a")
        self.commit()
        merge, base, head = self.merge()
        for revisions in ((head, base, head), (merge, head, base), (merge, base, self.initial), (merge, base, "0" * 40)):
            self.assertFalse(self.decide(revisions))

    def test_empty_integration_delta(self):
        self.put("src/modular/windows/a", "same")
        self.commit()
        self.assertFalse(self.decide(self.merge(lambda: self.put("src/modular/windows/a", "same"))))

    def test_shallow_and_ambiguous_merge_base_fail_closed(self):
        with patch.object(scope, "git", side_effect=[b"true\n"]):
            self.assertFalse(scope.windows_only("a", "b", "c"))
        with patch.object(scope, "git", side_effect=[b"false\n", b"a b c\n", b"one\ntwo\n"]):
            self.assertFalse(scope.windows_only("a", "b", "c"))

    def test_failed_optional_fetch_cannot_produce_positive_output(self):
        output = self.root / "output"
        env = os.environ | {"GITHUB_OUTPUT": str(output), "GITHUB_SHA": self.initial, "BASE_SHA": self.initial, "HEAD_SHA": self.initial}
        script = Path(scope.__file__).resolve()
        result = subprocess.run(["bash", "-c", 'set -euo pipefail; git fetch --quiet --no-tags --no-recurse-submodules --unshallow origin "$GITHUB_SHA"; python3 -I -B "$1" >> "$GITHUB_OUTPUT"', "bash", str(script)], cwd=self.root, env=env, capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(output.exists() and b"windows_only=true" in output.read_bytes())


if __name__ == "__main__":
    unittest.main()
