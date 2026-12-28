"""Native candidate archive regressions, without real workers or weights."""

import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
from contextlib import redirect_stdout
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "engines"))
import smoke_native_cli as smoke

BUILDER = smoke.BUILD["main"].__globals__
MAC = "darwin-arm64"
LINUX = "linux-x64"
MODELS = [smoke.pocket.POCKET, "whisper-base"]
SOURCE = "a" * 40
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
LICENSE_TEXT = b"A fixture upstream license\n"
LICENSES = [(name, url, hashlib.sha256(LICENSE_TEXT).hexdigest()) for name, url, _ in BUILDER["LICENSES"]]


def contents(archive):
    with tarfile.open(archive, "r:gz") as tar:
        return {member.name.split("/", 1)[1]: tar.extractfile(member).read()
                for member in tar if member.isfile()}


class ColdLinux(unittest.TestCase):
    def test_worker_licenses_follow_normal_and_build_dependencies(self):
        packages = [dict(id=name, name=name, version="1.2.3") for name in ("app", "worker", "lib", "dev")]
        metadata = json.dumps({"packages": packages, "workspace_members": ["app", "worker"]})
        tree = "app v1.2.3\nlib v1.2.3\n\nworker v1.2.3\nlib v1.2.3 (*)"
        with patch.dict(BUILDER, output=lambda *args: metadata if "metadata" in args else tree):
            self.assertEqual(BUILDER["reachable_packages"]("x86_64-unknown-linux-gnu"), [packages[2]])

    def test_cold_mode_rejects_host_locks_archive_and_incompatible_options(self):
        digest = "a" * 64
        base = ["smoke", "/unused", "--cold-linux-pocket"]
        cases = [
            (base, "linux-x64", "requires archive"),
            (base + ["--archive-sha256", digest, "--linux-sha256", digest], "darwin-arm64", "Linux x86-64"),
            (base + ["--archive-sha256", digest, "--linux-sha256", digest], "linux-x64", "producer archive"),
        ]
        for argv, host, message in cases:
            with self.subTest(message=message), patch.object(sys, "argv", argv), \
                 patch.object(smoke.pocket, "candidate_platform", return_value=host), \
                 patch.object(smoke, "sha256", return_value="b" * 64), \
                 self.assertRaisesRegex(smoke.SmokeError, message):
                smoke.main()
        with patch.object(sys, "argv", base + ["--offline-cache", "/cache"]), \
             redirect_stdout(io.StringIO()), patch("sys.stderr", new_callable=io.StringIO), \
             self.assertRaises(SystemExit):
            smoke.main()

    def test_cold_mode_rejects_wrong_worker_inventory_before_execution(self):
        digest = "a" * 64
        args = ["smoke", "/archive", "--cold-linux-pocket", "--archive-sha256", digest, "--linux-sha256", digest]
        with patch.object(sys, "argv", args), \
             patch.object(smoke.pocket, "candidate_platform", return_value="linux-x64"), \
             patch.object(smoke, "sha256", return_value=digest), \
             patch.object(smoke, "verify"), patch.object(smoke, "linux_receipt", return_value="b" * 64), \
             patch.dict(smoke.BUILD, output=lambda *args: SOURCE), \
             patch.object(smoke, "check_cli") as cli, \
             self.assertRaisesRegex(smoke.SmokeError, "producer inventory"):
            smoke.main()
        cli.assert_not_called()

    def test_cache_rejects_residue_and_symlink(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cache = root / "cache"
            smoke.cold_cache(cache)
            (cache / "residue").mkdir()
            with self.assertRaises(smoke.SmokeError):
                smoke.cold_cache(cache)
            (cache / "residue").rmdir()
            link = root / "link"
            link.symlink_to(cache)
            with self.assertRaises(smoke.SmokeError):
                smoke.cold_cache(link)


class Candidate(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.work = Path(temporary.name).resolve()
        self.root = self.work / "repo"
        (self.root / "packaging").mkdir(parents=True)
        for name in ("LICENSE", "Cargo.toml", "Cargo.lock", "README.md"):
            shutil.copyfile(ROOT / name, self.root / name)
        self.binary = self.root / "target/aarch64-apple-darwin/release/boubou"
        self.binary.parent.mkdir(parents=True)
        models = " ".join(MODELS)
        self.binary.write_text(f'''#!/bin/sh
case "$1" in
  --version) echo 'boubou {VERSION}';;
  list) printf '%s\\n' {models};;
  serve) echo 'Usage: boubou serve [OPTIONS]';;
  *) exit 2;;
esac
''')
        self.binary.chmod(0o755)
        for name in BUILDER["WORKERS"]:
            self.binary.with_name(name).write_text(name)
        self.linux = self.work / "linux"
        self.linux.mkdir()
        for name in ("boubou", *BUILDER["WORKERS"]):
            (self.linux / name).write_bytes(b"\x7fELF\x02" + b"\x00" * 13 + b"\x3e\x00" + name.encode())
        (self.linux / "models.txt").write_text("\n".join(MODELS) + "\n")
        BUILDER["checksums"](self.linux)
        self.dep = self.work / "crate"
        self.dep.mkdir()
        (self.dep / "LICENSE-MIT").write_text("Fixture dependency notice\n")
        self.dest = self.root / "target/dist" / SOURCE[:7]
        self.name = BUILDER["native_name"](VERSION, MAC)
        self.archive = self.dest / f"{self.name}.tar.gz"

    def build(self, *args, host=("darwin", "arm64")):
        real_run = subprocess.run
        real_output = BUILDER["output"]

        def run(argv, *args, **kwargs):
            if argv[0] in {"lipo", "codesign"}:
                return subprocess.CompletedProcess(argv, 0)
            return real_run(argv, *args, **kwargs)

        def output(*argv):
            if argv[:2] == ("git", "status"):
                return ""
            if argv[:2] == ("git", "rev-parse"):
                return SOURCE
            if argv[:3] == ("rustc", "--print", "sysroot"):
                return str(self.work / "sysroot")
            if argv[0] in {"rustc", "xcrun"}:
                return "fixture-tool-version"
            if argv == (str(self.linux / "boubou"), "--version"):
                return f"boubou {VERSION}"
            return real_output(*argv)

        def fetch(path, url, digest):
            path.write_bytes(LICENSE_TEXT)

        packages = [{"manifest_path": str(self.dep / "Cargo.toml"), "name": "fixture", "version": "1.0.0", "license": "MIT"}]
        with patch.dict(BUILDER, ROOT=self.root, LICENSES=LICENSES, output=output, fetch_license=fetch,
                        build_workers=lambda command, env: None,
                        reachable_packages=lambda target: packages), patch.object(sys, "platform", host[0]), \
             patch.object(sys, "argv", ["build-macos.py", *args]), patch.object(BUILDER["platform"], "machine", return_value=host[1]), \
             patch.object(subprocess, "run", side_effect=run), redirect_stdout(io.StringIO()):
            BUILDER["main"]()

    def native(self):
        self.build()
        staging = self.work / "staging"
        staging.mkdir()
        return self.verify(staging)

    def verify(self, staging):
        with patch.dict(smoke.BUILD, LICENSES=LICENSES):
            return smoke.verify(self.archive, staging, MAC, VERSION, SOURCE)

    def repack(self, tree, *, rebuild=True, extra=None):
        if rebuild:
            BUILDER["checksums"](tree)
        with tarfile.open(self.archive, "w:gz") as tar:
            for path in sorted(p for p in tree.rglob("*") if p.is_file()):
                tar.add(path, arcname=f"{self.name}/{path.relative_to(tree).as_posix()}", recursive=False)
            if extra is not None:
                info, data = extra
                tar.addfile(info, data)
        self.archive.with_name(self.archive.name + ".sha256").write_text(
            f"{smoke.sha256(self.archive)}  {self.archive.name}\n")

    def rejects(self, message):
        with tempfile.TemporaryDirectory(dir=self.work) as destination, self.assertRaisesRegex(smoke.SmokeError, message):
            self.verify(Path(destination))

    def test_prepare_requires_producer_digest_and_fresh_destination(self):
        self.native()
        dest = self.work / "prepared"
        digest = smoke.sha256(self.archive)

        def prepare(expected=digest, platform=MAC, source=SOURCE):
            with patch.dict(smoke.BUILD, LICENSES=LICENSES), patch.dict(os.environ, {"PATH": ""}):
                smoke.prepare(self.archive, dest, platform, VERSION, source, expected)

        for expected, platform, source in ((None, MAC, SOURCE), ("0" * 64, MAC, SOURCE),
                                           (digest, LINUX, SOURCE), (digest, MAC, "b" * 40)):
            with self.subTest(expected=expected, platform=platform, source=source), self.assertRaises(smoke.SmokeError):
                prepare(expected, platform, source)
            self.assertFalse(dest.exists())
        prepare()
        self.assertTrue(os.access(dest / "boubou", os.X_OK))
        receipt = json.loads((dest / "BUILD.json").read_text())
        for name, field in BUILDER["WORKERS"].items():
            worker = dest / name
            self.assertTrue(os.access(worker, os.X_OK), name)
            self.assertEqual(receipt[field], smoke.sha256(worker))
        self.assertFalse((dest / "qwen").exists())
        with self.assertRaises(smoke.SmokeError):
            prepare()

    def test_prepare_and_offline_are_incompatible(self):
        with patch.object(sys, "argv", ["smoke_native_cli.py", "archive", "--offline-cache", "cache",
                                       "--prepare-for-inference", "dest"]), \
             patch("sys.stderr", new_callable=io.StringIO), self.assertRaises(SystemExit):
            smoke.main()

    def test_the_unpacked_cli_runs_anywhere(self):
        root = self.native()
        cwd, home = self.work / "unrelated", self.work / "home"
        cwd.mkdir()
        home.mkdir()
        env = {"PATH": "", "HOME": str(home), "BOUBOU_HOME": str(home / "cache"), "BOUBOU_VOICES_DIR": str(home / "voices")}
        smoke.check_cli(root / "boubou", cwd, env, VERSION, MODELS)
        moved = root.rename(self.work / "BouBou déplacé 原生")
        smoke.check_cli(moved / "boubou", cwd, env, VERSION, MODELS)

    def test_linux_builds_the_same_archive_as_a_mac(self):
        linux = ("--linux", str(self.linux))
        self.build(*linux)
        names = {key: f"{BUILDER['native_name'](VERSION, key)}.tar.gz" for key in (MAC, LINUX)}
        self.assertEqual({p.name for p in self.dest.iterdir()},
                         {name + suffix for name in names.values() for suffix in ("", ".sha256")})
        from_mac = self.work / "from-mac"
        self.dest.rename(from_mac)
        self.build(*linux, host=("linux", "x86_64"))
        self.assertEqual({p.name for p in self.dest.iterdir()}, {names[LINUX], f"{names[LINUX]}.sha256"})
        self.assertEqual(contents(self.dest / names[LINUX]), contents(from_mac / names[LINUX]))
        with patch.dict(smoke.BUILD, LICENSES=LICENSES):
            extracted = smoke.verify(self.dest / names[LINUX], self.work, LINUX, VERSION, SOURCE)
        self.assertFalse((extracted / "qwen").exists())
        self.assertEqual(smoke.linux_receipt(extracted), smoke.sha256(self.linux / "SHA256SUMS"))
        with self.assertRaisesRegex(SystemExit, "Apple Silicon"):
            self.build(host=("linux", "x86_64"))

    def test_a_failed_build_leaves_nothing_and_a_finished_one_is_kept(self):
        args = ("--linux", str(self.linux))
        pack = BUILDER["pack_native"]

        def fail_linux(folder, *rest):
            if folder.name == LINUX:
                raise OSError("disk full")
            return pack(folder, *rest)

        with patch.dict(BUILDER, pack_native=fail_linux), self.assertRaises(OSError):
            self.build(*args)
        self.assertEqual(list(self.dest.parent.iterdir()), [])
        self.build(*args)
        self.assertEqual(len(list(self.dest.glob("*.tar.gz.sha256"))), 2)
        with self.assertRaisesRegex(SystemExit, "Candidate already exists"):
            self.build(*args)

    def test_missing_app_or_license_with_rebuilt_sums(self):
        (self.dep / "license").write_text("Lowercase license\n")
        root = self.native()
        receipt = json.loads((root / "BUILD.json").read_text())
        self.assertEqual(receipt["dependencies"][0]["included_license_files"], ["LICENSE-MIT", "license"])
        for relative, error in (("LICENSE", "missing required files"),
                                ("licenses/dependencies/fixture-1.0.0/LICENSE-MIT", "missing license texts")):
            with self.subTest(relative=relative):
                file = root / relative
                data = file.read_bytes()
                file.unlink()
                self.repack(root)
                self.rejects(error)
                file.write_bytes(data)

    def test_a_shared_notice_keeps_its_pinned_digest_even_after_repacking(self):
        lock = self.work / "notices.lock"
        digest = hashlib.sha256(LICENSE_TEXT).hexdigest()
        lock.write_text(f"other-1,fixture-1.0.0 {digest} https://example.test/LICENSE vendor-MIT.txt\n")
        with patch.dict(BUILDER, NOTICES=lock):
            root = self.native()
            (root / "licenses/dependencies/fixture-1.0.0/vendor-MIT.txt").write_bytes(b"replaced")
            self.repack(root)
            self.rejects("license text mismatch")

    def test_unsafe_duplicate_and_nonregular_members(self):
        root = self.native()
        for name, kind, message in (
            (f"{self.name}/../escape", tarfile.REGTYPE, "unsafe"),
            ("/absolute", tarfile.REGTYPE, "unsafe"),
            (f"{self.name}/qwen\\escape", tarfile.REGTYPE, "unsafe"),
            (f"{self.name}/boubou", tarfile.REGTYPE, "duplicate"),
            (f"{self.name}/BOUBOU", tarfile.REGTYPE, "duplicate"),
            (f"{self.name}/link", tarfile.SYMTYPE, "non-regular"),
            (f"{self.name}/hardlink", tarfile.LNKTYPE, "non-regular"),
            (f"{self.name}/fifo", tarfile.FIFOTYPE, "non-regular"),
        ):
            with self.subTest(name=name):
                info = tarfile.TarInfo(name)
                info.type = kind
                self.repack(root, extra=(info, None))
                self.rejects(message)

    def test_changed_binary_app_and_unexpected_file(self):
        root = self.native()
        for relative, data, rebuild, error in (
            ("boubou", b"replaced", False, "checksum mismatch: boubou"),
            ("boubou", b"replaced", True, "BUILD receipt mismatch"),
            *((name, b"replaced", True, "BUILD receipt mismatch") for name in BUILDER["WORKERS"]),
            ("LICENSE", b"replaced", True, "source file mismatch: LICENSE"),
            ("extra.json", b"{}", False, "checksum membership mismatch"),
            ("extra.json", b"{}", True, "unexpected archive files"),
        ):
            with self.subTest(relative=relative, rebuild=rebuild):
                path = root / relative
                original = path.read_bytes() if path.exists() else None
                BUILDER["checksums"](root)
                path.write_bytes(data)
                self.repack(root, rebuild=rebuild)
                self.rejects(error)
                if original is None:
                    path.unlink()
                else:
                    path.write_bytes(original)

    def test_wrong_mode_wrong_sidecar_and_compressed_limit(self):
        root = self.native()
        executable = root / "boubou"
        executable.chmod(0o644)
        self.repack(root)
        self.rejects("mode is not 0755")
        executable.chmod(0o755)
        self.repack(root)
        sidecar = self.archive.with_name(self.archive.name + ".sha256")
        sidecar.write_text(sidecar.read_text().replace(self.archive.name, "other.tar.gz"))
        self.rejects("sidecar mismatch")
        with self.archive.open("wb") as archive:
            archive.truncate(smoke.MAX_PACKED + 1)
        self.rejects("compressed size exceeds")
        with self.assertRaisesRegex(SystemExit, "the limit is"):
            BUILDER["finish_archive"](self.archive, self.work)

    def test_provenance_and_inventory_must_match(self):
        root = self.native()
        build = root / "BUILD.json"
        for path, key, value, error in (
            (build, "models", ["different"], "invalid model inventory"),
            (build, "target", "x86_64-unknown-linux-gnu", "BUILD receipt mismatch"),
            (build, "source_commit", "b" * 40, "BUILD receipt mismatch"),
            (build, "version", "other", "BUILD receipt mismatch"),
        ):
            with self.subTest(key=key):
                original = path.read_bytes()
                path.write_text(json.dumps({**json.loads(original), key: value}))
                self.repack(root)
                self.rejects(error)
                path.write_bytes(original)


if __name__ == "__main__":
    unittest.main()
