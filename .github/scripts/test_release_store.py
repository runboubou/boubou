"""The private store that carries release files between jobs, with a stand-in for aws."""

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
import unittest

SCRIPT = Path(__file__).with_name("release_store.py")
LONG = "/".join(["d" * 60] * 5 + ["f.txt"])  # Longer than a plain tar header can hold.
FILES = {"a.txt": b"a", "BouBou Setup.exe": b"setup", "folder/b.txt": b"b", LONG: b"long"}
# It keeps each object in objects/. Like R2, it replaces an object unless the request forbids it.
# While a file named taken exists, another writer gets to every key first.
AWS = f"""#!{sys.executable}
import pathlib, sys, urllib.parse
work = pathlib.Path(__file__).resolve().parents[1]
service, command, *args = sys.argv[1:]
option = lambda name: args[args.index(name) + 1]
if service != "s3api" or option("--bucket") != "stage":
    sys.exit("unexpected request")
item = work / "objects" / urllib.parse.quote(option("--key"), safe="")
if command == "put-object":
    if (work / "interrupted").exists() and option("--key").startswith("runs/"):
        sys.exit("upload interrupted")
    if (work / "taken").exists():
        item.write_bytes(b"taken")
    if item.exists() and "--if-none-match" in args and option("--if-none-match") == "*":
        sys.exit("An error occurred (PreconditionFailed) when calling the PutObject operation")
    item.write_bytes(pathlib.Path(option("--body")).read_bytes())
elif command == "get-object":
    if not item.exists():
        sys.exit("An error occurred (NoSuchKey) when calling the GetObject operation")
    pathlib.Path(args[-1]).write_bytes(item.read_bytes())
else:
    sys.exit("unexpected command")
print("{{}}")
"""


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def files(folder):
    return {path.relative_to(folder).as_posix(): path.read_bytes() for path in folder.rglob("*") if path.is_file()}


class ReleaseStore(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.work = Path(temporary.name).resolve()
        self.source, self.dest = self.work / "source", self.work / "dest"
        self.objects, self.output = self.work / "objects", self.work / "output"
        for folder in ("bin", "objects", "tmp"):
            (self.work / folder).mkdir()
        (self.work / "bin/aws").write_text(AWS)
        (self.work / "bin/aws").chmod(0o755)
        for name, data in FILES.items():
            (self.source / name).parent.mkdir(parents=True, exist_ok=True)
            (self.source / name).write_bytes(data)
        (self.source / "folder/b.txt").chmod(0o755)
        self.output.write_text("kept=1\n")

    def store(self, *args, event="release", script=SCRIPT, **values):
        return subprocess.run([sys.executable, "-B", script, *args], cwd=self.work, capture_output=True, text=True, env={
            "PATH": f"{self.work}/bin:{os.environ['PATH']}", "TMPDIR": str(self.work / "tmp"),
            "STAGE_BUCKET": "stage", "AWS_ENDPOINT_URL_S3": f"https://{'a' * 32}.r2.cloudflarestorage.com",
            "AWS_ACCESS_KEY_ID": "dummy", "AWS_SECRET_ACCESS_KEY": "dummy",
            "GITHUB_EVENT_NAME": event, "RUNNER_OS": "Linux", "GITHUB_REF_NAME": "v1.2.3" if event == "release" else "main",
            "GITHUB_RUN_ID": "123", "GITHUB_OUTPUT": str(self.output),
            "GITHUB_EVENT_PATH": str(self.work / "event.json"), **values})

    def dispatch(self, operation, expected):
        (self.work / "event.json").write_text(json.dumps({"inputs": {"operation": operation, "expected": expected}}))

    def checkout(self, version):
        """Commit a workspace holding the script. Return the script and the commit."""
        root = self.work / "checkout"
        script = root / ".github/scripts/release_store.py"
        script.parent.mkdir(parents=True)
        shutil.copy(SCRIPT, script)
        (root / "Cargo.toml").write_text(f'[workspace.package]\nversion = "{version}"\n')
        git = ["git", "-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"]
        for command in (["init", "-q"], ["add", "."], ["commit", "-qm", version]):
            subprocess.run([*git, *command], cwd=root, check=True)
        return script, subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()

    def put(self, *names):
        self.output.write_text("kept=1\n")
        result = self.store("put", self.source, *names)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertRegex(self.output.read_text(), r"\Akept=1\ndigest=[0-9a-f]{64}\n\Z")
        return re.search(r"digest=(\w+)", self.output.read_text())[1]

    def get(self, digest):
        result = self.store("get", digest, self.dest)
        self.assertEqual(result.returncode, 0, result.stderr)

    def item(self, digest):
        [item] = [path for path in self.objects.iterdir() if digest in path.name]
        return item

    def test_only_the_named_files_come_back(self):
        for names, expected in ((("a.txt", "folder"), ("a.txt", "folder/b.txt")), ((".",), FILES)):
            with self.subTest(names=names):
                self.dest = self.work / f"dest{len(expected)}"
                digest = self.put(*names)
                self.assertEqual(sha256(self.item(digest).read_bytes()), digest)
                self.get(digest)
                self.assertEqual(files(self.dest), {name: FILES[name] for name in expected})
                self.assertTrue(os.access(self.dest / "folder/b.txt", os.X_OK))
                self.assertFalse(os.access(self.dest / "a.txt", os.X_OK))

    def test_a_changed_file_leaves_the_first_archive_alone(self):
        first = self.put("a.txt")
        self.assertEqual(self.put("a.txt"), first)
        (self.source / "a.txt").write_bytes(b"changed")
        self.assertNotEqual(self.put("a.txt"), first)
        self.get(first)
        self.assertEqual(files(self.dest), {"a.txt": b"a"})

    def test_private_builds_transfer_the_installer_without_reserving_a_version(self):
        self.dispatch("rehearse", "a" * 40)
        result = self.store("put", self.source, "--reserve", "a.txt", event="workflow_dispatch", GITHUB_SHA="a" * 40,
                            GITHUB_REF="refs/heads/main", GITHUB_REF_PROTECTED="true")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(list(self.objects.glob("versions*")))
        self.get(re.search(r"digest=(\w+)", self.output.read_text())[1])
        self.assertEqual(files(self.dest), {"a.txt": b"a"})

    def test_qualification_pins_the_committed_version_across_runs(self):
        script, commit = self.checkout("1.2.3")
        # A received file must not choose the version.
        (script.parents[2] / "Cargo.toml").write_text('[workspace.package]\nversion = "9.9.9"\n')
        self.dispatch("qualify", commit)
        command = ("put", self.source, "folder", "--reserve", "a.txt")
        options = {"event": "workflow_dispatch", "script": script, "GITHUB_SHA": commit,
                   "GITHUB_REF": "refs/heads/main", "GITHUB_REF_PROTECTED": "true"}
        for run in ("123", "124"):
            result = self.store(*command, GITHUB_RUN_ID=run, **options)
            self.assertEqual(result.returncode, 0, result.stderr)
        (self.source / "a.txt").write_bytes(b"different")
        self.assertNotEqual(self.store(*command, **options).returncode, 0)
        [lock] = self.objects.glob("versions*")
        self.assertEqual(lock.name, "versions%2Fv1.2.3%2FLinux.json")
        self.assertEqual(json.loads(lock.read_bytes()), {"a.txt": sha256(b"a")})

    def test_qualification_refuses_anything_but_the_expected_commit_on_protected_main(self):
        script, commit = self.checkout("1.2.3")
        valid = {"GITHUB_SHA": commit, "GITHUB_REF": "refs/heads/main", "GITHUB_REF_PROTECTED": "true"}
        for expected, change in (("b" * 40, {}), (commit, {"GITHUB_REF": "refs/heads/other"}),
                                 (commit, {"GITHUB_REF_PROTECTED": "false"})):
            with self.subTest(expected=expected, **change):
                self.dispatch("qualify", expected)
                result = self.store("put", self.source, "--reserve", "a.txt", event="workflow_dispatch",
                                    script=script, **{**valid, **change})
                self.assertIn("Qualification requires", result.stderr)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(list(self.objects.iterdir()), [])
                self.assertEqual(self.output.read_text(), "kept=1\n")

    def test_only_an_uploaded_bundle_reserves_its_final_files_together(self):
        names = ("--reserve", "a.txt", "folder/b.txt")
        failure = self.work / "interrupted"
        failure.touch()
        self.assertNotEqual(self.store("put", self.source, *names).returncode, 0)
        self.assertEqual(list(self.objects.iterdir()), [])
        failure.unlink()
        self.put(*names)
        self.assertEqual(len(list(self.objects.glob("versions*"))), 1)
        os.utime(self.source / "a.txt", (1, 1))
        self.get(self.put("BouBou Setup.exe", *names))
        self.assertEqual(files(self.dest)["folder/b.txt"], b"b")
        (self.source / "folder/b.txt").write_bytes(b"different")
        self.assertNotEqual(self.store("put", self.source, *names).returncode, 0)

    def test_put_never_replaces_another_object(self):
        self.put("a.txt")
        self.output.write_text("kept=1\n")
        (self.work / "taken").touch()
        self.assertNotEqual(self.store("put", self.source, "folder").returncode, 0)
        self.assertEqual(self.output.read_text(), "kept=1\n")
        self.assertIn(b"taken", [path.read_bytes() for path in self.objects.iterdir()])

    def test_put_refuses_links_and_files_outside_the_folder(self):
        (self.work / "secret").write_bytes(b"secret")
        (self.source / "link").symlink_to("a.txt")
        (self.source / "linked").symlink_to("folder")
        (self.source / "deep").mkdir()
        (self.source / "deep/link").symlink_to("../a.txt")
        for names in ((), ("missing",), ("../secret",), (str(self.work / "secret"),), ("link",), ("linked/b.txt",),
                      ("deep",), (".",)):
            with self.subTest(names=names):
                self.assertNotEqual(self.store("put", self.source, *names).returncode, 0)
                self.assertEqual(self.output.read_text(), "kept=1\n")
                self.assertEqual(list(self.objects.iterdir()), [])
        self.put("a.txt")

    def test_get_refuses_a_swapped_or_missing_archive(self):
        first, second = self.put("a.txt"), self.put("folder")
        # The swapped archive is itself valid, so only the digest tells them apart.
        self.item(first).write_bytes(self.item(second).read_bytes())
        self.assertNotEqual(self.store("get", first, self.dest).returncode, 0)
        self.assertNotEqual(self.store("get", sha256(b"missing"), self.dest).returncode, 0)
        self.assertEqual(files(self.dest), {})
        self.get(second)

    def test_get_adds_to_a_folder_without_replacing_files(self):
        digest = self.put("a.txt", "folder")
        self.dest.mkdir()
        (self.dest / "other").write_bytes(b"other")
        self.get(digest)
        self.assertEqual(files(self.dest), {"a.txt": b"a", "folder/b.txt": b"b", "other": b"other"})
        (self.dest / "a.txt").write_bytes(b"mine")
        self.assertNotEqual(self.store("get", digest, self.dest).returncode, 0)
        self.assertEqual((self.dest / "a.txt").read_bytes(), b"mine")

    def test_get_never_writes_through_a_link_in_the_folder(self):
        digest = self.put("folder")
        outside = self.work / "outside"
        outside.mkdir()
        self.dest.mkdir()
        (self.dest / "folder").symlink_to(outside)
        self.assertNotEqual(self.store("get", digest, self.dest).returncode, 0)
        self.assertEqual(list(outside.iterdir()), [])

    def test_get_refuses_unsafe_members_even_with_a_matching_digest(self):
        known = self.put("a.txt")
        template = self.item(known)
        self.get(known)
        escape = self.work / "escape"
        for name, kind in (("../escape", tarfile.REGTYPE), (str(escape), tarfile.REGTYPE),
                           ("C:/escape", tarfile.REGTYPE), ("C:escape", tarfile.REGTYPE),
                           ("link", tarfile.SYMTYPE), ("link", tarfile.LNKTYPE)):
            with self.subTest(name=name, kind=kind):
                archive = io.BytesIO()
                with tarfile.open(fileobj=archive, mode="w") as tar:
                    tar.addfile(tarfile.TarInfo("target"))
                    member = tarfile.TarInfo(name)
                    member.type = kind
                    member.linkname = "" if kind == tarfile.REGTYPE else "target"
                    tar.addfile(member)
                digest = sha256(archive.getvalue())
                template.with_name(template.name.replace(known, digest)).write_bytes(archive.getvalue())
                dest = self.work / f"unsafe-{digest}"
                self.assertNotEqual(self.store("get", digest, dest).returncode, 0)
                self.assertFalse(escape.exists())
                self.assertFalse(os.path.lexists(dest / "link"))


if __name__ == "__main__":
    unittest.main()
