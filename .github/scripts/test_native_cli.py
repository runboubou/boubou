"""Native candidate archive and build-format regressions, without real runners or weights."""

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
sys.path.insert(0, str(ROOT / "packaging/qwen"))
import smoke_native_cli as smoke

BUILDER = smoke.BUILD["main"].__globals__
MAC = "darwin-arm64"
LINUX = "linux-x64"
SOURCE = "a" * 40
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
LICENSE_TEXT = b"A fixture upstream license\n"
LICENSES = [(name, url, hashlib.sha256(LICENSE_TEXT).hexdigest()) for name, url, _ in BUILDER["LICENSES"]]


def contents(archive):
    with tarfile.open(archive, "r:gz") as tar:
        return {member.name.split("/", 1)[1]: tar.extractfile(member).read()
                for member in tar if member.isfile()}


def sums(files):
    return {f"{hashlib.sha256(data).hexdigest()}  {name}" for name, data in files.items() if name != "SHA256SUMS"}


class ColdLinux(unittest.TestCase):
    def test_cold_mode_rejects_host_locks_archive_and_incompatible_options(self):
        digest = "a" * 64
        base = ["smoke", "/unused", "--cold-linux-pocket"]
        cases = [
            (base, "linux-x64", "requires manifest"),
            (base + ["--manifest-sha256", digest, digest, "--archive-sha256", digest,
                     "--binary-sha256", digest], "darwin-arm64", "Linux x86-64"),
            (base + ["--manifest-sha256", digest, digest, "--archive-sha256", digest,
                     "--binary-sha256", digest], "linux-x64", "producer archive"),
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

    def test_cold_mode_rejects_wrong_binary_before_execution(self):
        digest = "a" * 64
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "boubou").write_bytes(b"binary")
            args = ["smoke", "/archive", "--cold-linux-pocket", "--manifest-sha256", digest, digest,
                    "--archive-sha256", digest, "--binary-sha256", digest]
            with patch.object(sys, "argv", args), \
                 patch.object(smoke.pocket, "candidate_platform", return_value="linux-x64"), \
                 patch.object(smoke, "sha256", side_effect=[digest, "b" * 64]), \
                 patch.object(smoke, "verify", return_value=root), \
                 patch.dict(smoke.BUILD, output=lambda *args: SOURCE), \
                 patch.object(smoke, "check_cli") as cli, \
                 self.assertRaisesRegex(smoke.SmokeError, "producer binary"):
                smoke.main()
            cli.assert_not_called()

    def test_cache_rejects_residue_and_symlink(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cache = root / "cache"
            cache.mkdir(mode=0o700)
            smoke.check_cold_cache(cache)
            (cache / "residue").mkdir()
            with self.assertRaises(smoke.SmokeError):
                smoke.check_cold_cache(cache)
            (cache / "residue").rmdir()
            link = root / "link"
            link.symlink_to(cache)
            with self.assertRaises(smoke.SmokeError):
                smoke.check_cold_cache(link)

    def test_runner_digest_covers_files_modes_and_links_and_rejects_residue(self):
        with tempfile.TemporaryDirectory() as directory:
            cache = Path(directory)
            runtime = {"sha256": "a" * 64}
            installed = cache / "qwen/runtimes" / runtime["sha256"] / "installed"
            (installed / "bin").mkdir(parents=True)
            interpreter = installed / "bin/python3"
            interpreter.write_bytes(b"python")
            link = installed / "link"
            link.symlink_to("bin/python3")
            runtime["tree_sha256"] = smoke.tree_digest(installed)
            smoke.check_installed_runner(cache, runtime)
            interpreter.write_bytes(b"changed")
            with self.assertRaises(smoke.SmokeError):
                smoke.check_installed_runner(cache, runtime)
            interpreter.write_bytes(b"python")
            interpreter.chmod(0o755)
            with self.assertRaises(smoke.SmokeError):
                smoke.check_installed_runner(cache, runtime)
            interpreter.chmod(0o644)
            link.unlink()
            link.symlink_to("bin/other")
            with self.assertRaises(smoke.SmokeError):
                smoke.check_installed_runner(cache, runtime)
            link.unlink()
            link.symlink_to("bin/python3")
            (installed.parent / "runner.tar.gz").touch()
            with self.assertRaises(smoke.SmokeError):
                smoke.check_installed_runner(cache, runtime)


class Candidate(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.work = Path(temporary.name).resolve()
        self.root = self.work / "repo"
        (self.root / "packaging").mkdir(parents=True)
        for name in ("LICENSE", "Cargo.toml", "Cargo.lock", "README.md", "packaging/package.json", "packaging/cli.cjs"):
            shutil.copyfile(ROOT / name, self.root / name)
        self.qwen = self.work / "qwen"
        self.qwen.mkdir()
        runner = self.qwen / "runner.tar.gz"
        runner.write_bytes(b"not a shipped artifact")
        self.runtime = {
            "min_macos": "15.0", "size": runner.stat().st_size, "sha256": smoke.sha256(runner),
            "url": "https://example.test/runner.tar.gz", "sources_sha256": "1" * 64, "tree_sha256": "2" * 64,
            "entries": [{"path": "BUILD.json"}],
        }
        (self.qwen / "runtime.json").write_text(json.dumps(self.runtime))
        (self.qwen / "models.json").write_text('[{"profiles": ["private/owner", "another-private-owner"]}]\n')
        self.binary = self.root / "target/release/boubou"
        self.binary.parent.mkdir(parents=True)
        profiles = " ".join(smoke.catalog(MAC))
        self.binary.write_text(f'''#!/bin/sh
case "$1" in
  --version) echo 'boubou {VERSION}';;
  list) printf '%s\\n' {profiles};;
  run) echo 'Usage: boubou run [OPTIONS]';;
  *) exit 2;;
esac
''')
        self.binary.chmod(0o755)
        self.linux = self.work / "linux"
        (self.linux / "qwen").mkdir(parents=True)
        (self.linux / "boubou").write_bytes(b"\x7fELF\x02" + b"\x00" * 13 + b"\x3e\x00")
        shutil.copyfile(smoke.HERE / "runner-linux-x64.json", self.linux / "qwen/runtime.json")
        shutil.copyfile(self.qwen / "models.json", self.linux / "qwen/models.json")
        self.dep = self.work / "crate"
        self.dep.mkdir()
        (self.dep / "LICENSE-MIT").write_text("Fixture dependency notice\n")
        self.dest = self.root / "target/dist" / SOURCE[:7]
        self.archives = self.dest / "native"
        self.name = BUILDER["native_name"](VERSION, MAC)
        self.archive = self.archives / f"{self.name}.tar.gz"

    def build(self, *args, node=True, host=("darwin", "arm64")):
        real_run = subprocess.run
        real_output = BUILDER["output"]

        def run(argv, *args, **kwargs):
            if argv[0] in {"lipo", "codesign", "cargo"}:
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
        env = {} if node else {"PATH": str(self.work / "no-tools")}
        with patch.dict(BUILDER, ROOT=self.root, LICENSES=LICENSES, output=output, fetch_license=fetch,
                        reachable_packages=lambda target: packages), patch.object(sys, "platform", host[0]), \
             patch.object(sys, "argv", ["build-macos.py", *args]), patch.object(BUILDER["platform"], "machine", return_value=host[1]), \
             patch.object(subprocess, "run", side_effect=run), patch.dict(os.environ, env), redirect_stdout(io.StringIO()):
            BUILDER["main"]()

    def native(self):
        self.build("--format", "native", "--qwen", str(self.qwen), node=False)
        staging = self.work / "staging"
        staging.mkdir()
        return self.verify(staging)

    def verify(self, staging, manifest_digests=None):
        with patch.dict(smoke.BUILD, LICENSES=LICENSES):
            return smoke.verify(self.archive, staging, MAC, VERSION, SOURCE, manifest_digests)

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

    def rejects(self, message, manifest_digests=None):
        with tempfile.TemporaryDirectory(dir=self.work) as destination, self.assertRaisesRegex(smoke.SmokeError, message):
            self.verify(Path(destination), manifest_digests)

    def test_prepare_requires_verified_manifests_runner_and_fresh_destination(self):
        (self.root / "packaging/package.json").unlink()
        root = self.native()
        locks = [smoke.sha256(root / "qwen" / name) for name in ("runtime.json", "models.json")]
        runner = self.qwen / "runner.tar.gz"
        dest = self.work / "prepared"
        def prepare(digests=locks, platform=MAC, source=SOURCE):
            with patch.dict(smoke.BUILD, LICENSES=LICENSES), patch.dict(os.environ, {"PATH": ""}):
                smoke.prepare(self.archive, dest, runner, platform, VERSION, source, digests)
        for digests, platform, source in ((None, MAC, SOURCE), (["0" * 64, locks[1]], MAC, SOURCE),
                                          (locks, LINUX, SOURCE), (locks, MAC, "b" * 40)):
            with self.subTest(digests=digests, platform=platform, source=source), self.assertRaises(smoke.SmokeError):
                prepare(digests, platform, source)
            self.assertFalse(dest.exists())
        original = runner.read_bytes()
        for data in (b"", b"x" * len(original)):
            runner.write_bytes(data)
            with self.assertRaises(smoke.SmokeError):
                prepare()
            self.assertFalse(dest.exists())
        runner.unlink()
        with self.assertRaises(smoke.SmokeError):
            prepare()
        runner.write_bytes(original)
        prepare()
        self.assertTrue((dest / "boubou").is_file())
        self.assertTrue((dest / "qwen/models.json").is_file())
        with self.assertRaises(smoke.SmokeError):
            prepare()

    def test_prepare_rejects_altered_manifests_and_missing_script(self):
        root = self.native()
        locks = [smoke.sha256(root / "qwen" / name) for name in ("runtime.json", "models.json")]
        dest = self.work / "prepared"
        for relative in ("qwen/runtime.json", "qwen/models.json", "qwen/voice.py"):
            with self.subTest(relative=relative):
                file = root / relative
                original = file.read_bytes()
                if relative.endswith(".json"):
                    file.write_bytes(original + b"\n")
                else:
                    file.unlink()
                self.repack(root)
                with patch.dict(smoke.BUILD, LICENSES=LICENSES), self.assertRaises(smoke.SmokeError):
                    smoke.prepare(self.archive, dest, self.qwen / "runner.tar.gz", MAC, VERSION, SOURCE, locks)
                self.assertFalse(dest.exists())
                file.write_bytes(original)

    def test_prepare_and_offline_are_incompatible(self):
        with patch.object(sys, "argv", ["smoke_native_cli.py", "archive", "--offline-cache", "cache",
                                       "--prepare-for-inference", "dest", "runner"]), \
             patch("sys.stderr", new_callable=io.StringIO), self.assertRaises(SystemExit):
            smoke.main()

    def test_native_requires_qwen(self):
        for format in ("native", "both"):
            with self.subTest(format=format), patch("sys.stderr", new_callable=io.StringIO) as stderr:
                with self.assertRaises(SystemExit) as failure:
                    self.build("--format", format, node=False)
                self.assertEqual(failure.exception.code, 2)
                self.assertIn("requires --qwen", stderr.getvalue())

    def test_native_only_without_node_npm_or_npm_manifest(self):
        (self.root / "packaging/package.json").unlink()
        self.dest.mkdir(parents=True)
        npm_archive = self.dest / f"boubou-{VERSION}.tgz"
        npm_archive.write_bytes(b"preserved npm candidate")
        root = self.native()
        self.assertEqual(npm_archive.read_bytes(), b"preserved npm candidate")
        self.assertEqual({p.name for p in self.dest.glob("*.tgz*")}, {npm_archive.name})
        cwd, home = self.work / "unrelated", self.work / "home"
        cwd.mkdir()
        home.mkdir()
        env = {"PATH": "", "HOME": str(home), "BOUBOU_HOME": str(home / "cache"), "BOUBOU_VOICES_DIR": str(home / "voices")}
        smoke.check_cli(root / "boubou", cwd, env, VERSION, smoke.catalog(MAC))
        moved = root.rename(self.work / "BouBou déplacé 原生")
        smoke.check_cli(moved / "boubou", cwd, env, VERSION, smoke.catalog(MAC))

    @unittest.skipUnless(shutil.which("node") and shutil.which("npm"), "requires real npm pack")
    def test_linux_builds_the_same_linux_packages_as_a_mac(self):
        linux = ("--format", "both", "--linux", str(self.linux))
        self.build(*linux, "--qwen", str(self.qwen))
        from_mac = self.work / "from-mac"
        self.dest.rename(from_mac)
        self.build(*linux, host=("linux", "x86_64"))
        built = {p.relative_to(self.dest).as_posix() for p in self.dest.rglob("*gz")}
        packages = {f"boubou-{LINUX}-{VERSION}.tgz", f"native/{BUILDER['native_name'](VERSION, LINUX)}.tar.gz"}
        self.assertEqual(built, {f"boubou-{VERSION}.tgz"} | packages)
        for name in packages:
            self.assertEqual(contents(self.dest / name), contents(from_mac / name))
        with self.assertRaisesRegex(SystemExit, "Apple Silicon"):
            self.build(*linux, "--qwen", str(self.qwen), host=("linux", "x86_64"))

    @unittest.skipUnless(shutil.which("node") and shutil.which("npm"), "requires real npm pack")
    def test_both_preserves_default_npm_file_sets_receipts_and_native_payload(self):
        args = ("--qwen", str(self.qwen), "--linux", str(self.linux))
        self.build(*args)
        npm_only = self.work / "npm-only"
        self.dest.rename(npm_only)
        self.build("--format", "both", *args)
        expected = {f"boubou-{VERSION}.tgz", *(f"boubou-{key}-{VERSION}.tgz" for key in (MAC, LINUX))}
        self.assertEqual({p.name for p in self.dest.glob("*.tgz")}, expected)
        self.assertEqual({p.name for p in self.archives.iterdir()}, {
            BUILDER["native_name"](VERSION, key) + suffix for key in (MAC, LINUX) for suffix in (".tar.gz", ".tar.gz.sha256")})
        for name in expected:
            archive = self.dest / name
            files = contents(archive)
            self.assertEqual(files, contents(npm_only / name))
            self.assertEqual(archive.with_name(name + ".sha256").read_text(), f"{smoke.sha256(archive)}  {name}\n")
            if name == f"boubou-{VERSION}.tgz":
                self.assertEqual(set(files), {"LICENSE", "README.md", "boubou", "cli.cjs", "linux-x64/boubou", "package.json"})
                continue
            key = MAC if MAC in name else LINUX
            self.assertEqual(set(files["SHA256SUMS"].decode().splitlines()), sums(files))
            native_archive = self.archives / (BUILDER["native_name"](VERSION, key) + ".tar.gz")
            staging = self.work / key
            staging.mkdir()
            with patch.dict(smoke.BUILD, LICENSES=LICENSES):
                smoke.verify(native_archive, staging, key, VERSION, SOURCE)
            native = contents(native_archive)
            self.assertEqual(set(native), set(files) - {"package.json"})
            for path in set(native) - {"BUILD.json", "SHA256SUMS"}:
                self.assertEqual(native[path], files[path], path)
            native_build, npm_build = json.loads(native["BUILD.json"]), json.loads(files["BUILD.json"])
            self.assertEqual(native_build.pop("format"), "native")
            self.assertEqual(native_build, {k: v for k, v in npm_build.items() if k not in {"npm", "node"}})

    @unittest.skipUnless(shutil.which("node") and shutil.which("npm"), "requires real npm pack")
    def test_failed_linux_pack_does_not_publish_and_same_input_can_retry(self):
        args = ("--qwen", str(self.qwen), "--linux", str(self.linux))
        pack = BUILDER["pack"]

        def fail_linux(folder, temporary, destination):
            if folder.name == LINUX:
                raise subprocess.CalledProcessError(1, ["npm", "pack", str(folder)])
            return pack(folder, temporary, destination)

        with patch.dict(BUILDER, pack=fail_linux), self.assertRaises(subprocess.CalledProcessError):
            self.build("--format", "both", *args)
        self.assertEqual(list(self.dest.parent.iterdir()), [])
        self.build("--format", "both", *args)
        self.assertEqual(len(list(self.dest.glob("*.tgz.sha256"))), 3)
        self.assertEqual(len(list(self.archives.glob("*.tar.gz.sha256"))), 2)
        with self.assertRaisesRegex(SystemExit, "Candidate already exists"):
            self.build(*args)

    @unittest.skipUnless(shutil.which("node") and shutil.which("npm"), "requires real npm pack")
    def test_default_npm_retry_preserves_existing_native_output(self):
        self.build("--format", "native", "--qwen", str(self.qwen), node=False)
        native = {path.name: path.read_bytes() for path in self.archives.iterdir()}
        args = ("--qwen", str(self.qwen), "--linux", str(self.linux))
        pack = BUILDER["pack"]

        def fail_launcher(folder, temporary, destination):
            if folder.name == "boubou":
                raise subprocess.CalledProcessError(1, ["npm", "pack", str(folder)])
            return pack(folder, temporary, destination)

        with patch.dict(BUILDER, pack=fail_launcher), self.assertRaises(subprocess.CalledProcessError):
            self.build(*args)
        self.assertEqual(list(self.dest.iterdir()), [self.archives])
        self.build(*args)
        self.assertEqual(len(list(self.dest.glob("*.tgz.sha256"))), 3)
        self.assertEqual({path.name: path.read_bytes() for path in self.archives.iterdir()}, native)

    def test_missing_app_or_license_with_rebuilt_sums(self):
        root = self.native()
        for relative, error in (("qwen/voice.py", "missing required files"),
                                ("licenses/dependencies/fixture-1.0.0/LICENSE-MIT", "missing license texts")):
            with self.subTest(relative=relative):
                file = root / relative
                data = file.read_bytes()
                file.unlink()
                self.repack(root)
                self.rejects(error)
                file.write_bytes(data)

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
            ("qwen/voice.py", b"replaced", True, "source file mismatch: qwen/voice.py"),
            ("package.json", b"{}", False, "checksum membership mismatch"),
            ("package.json", b"{}", True, "unexpected archive files"),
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

    def test_manifest_markers_and_receipt_must_match(self):
        root = self.native()
        runtime = root / "qwen/runtime.json"
        build = root / "BUILD.json"
        models = root / "qwen/models.json"
        for path, key, value, error in (
            (runtime, "min_glibc", "2.39", "platform markers mismatch"),
            (build, "format", "npm", "BUILD receipt mismatch"),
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
        recorded = (smoke.sha256(runtime), smoke.sha256(models))
        models.write_text('[{"profile":"different"}]')
        self.repack(root)
        self.rejects("locked manifest mismatch: models.json", recorded)


if __name__ == "__main__":
    unittest.main()
