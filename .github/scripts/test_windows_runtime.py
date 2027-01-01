"""Native Windows signing boundaries, file inventory and per-build hashes."""

from io import BytesIO
import json
from pathlib import Path
import shutil
import struct
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
import zipfile

from test_windows_installer import digest, pe_image, runtime
from verify_signatures import read_policy

SIGNER = {"publisher": "CN=Ours", "root_sha256": "a" * 64, "eku": "1.2.3"}
VENDOR = {"publisher": "CN=Vendor", "issuer_sha256": "b" * 64, "eku": "1.2.3"}


class RuntimeTest(unittest.TestCase):
    def test_only_cuda_toolchain_changes_need_a_new_cmake_tree(self):
        folder = Path(self.enterContext(TemporaryDirectory()))
        for name in ("cl.exe", "c1xx.dll", "c2.dll"):
            (folder / name).touch()
        self.enterContext(patch.object(shutil, "which", return_value=str(folder / "cl.exe")))
        env = {"VCTOOLSVERSION": "14.44", "WINDOWSSDKVERSION": "10.0"}
        current = runtime.cuda_toolchain(env)
        self.assertEqual(current, runtime.cuda_toolchain({**env, "GITHUB_REF": "refs/tags/v1.2.3"}))
        for key in env:
            self.assertNotEqual(current, runtime.cuda_toolchain({**env, key: "new"}))
        with patch.object(runtime, "CUDA_ARCHS", "75"):
            self.assertNotEqual(current, runtime.cuda_toolchain(env))
        with patch.dict(runtime.VENDORS, cuda={"nvcc": {"sha256": "a" * 64}}):
            self.assertNotEqual(current, runtime.cuda_toolchain(env))
        (folder / "c2.dll").write_bytes(b"patch")
        self.assertNotEqual(current, runtime.cuda_toolchain(env))

    def test_both_native_builds_have_complete_policies(self):
        for cuda in (False, True):
            files = runtime.policy(cuda, SIGNER)
            read_policy(json.dumps({"schema_version": 1, "files": files}).encode())
            self.assertEqual({name for name, entry in files.items() if entry["role"] == "worker"},
                             set(runtime.WORKERS))
            self.assertIn("onnxruntime.dll", files)
            self.assertEqual("cublas64_12.dll" in files, cuda)
            self.assertTrue(all(name.endswith((".exe", ".dll")) for name in files))

    def test_signed_inputs_require_the_dictionary_selected_by_cargo(self):
        package = runtime.licenses.NATIVE["build_workers"].__globals__
        folder = Path(self.enterContext(TemporaryDirectory()))
        text = folder / "dict.words"
        text.write_bytes(b"fixture")
        expected = digest(f"{runtime.digest(text)}  dict.words\n".encode())
        message = {"reason": "build-script-executed", "env": [["JPREPROCESS_WORKDIR", str(folder)]]}
        target = ["--target", runtime.licenses.TARGET, "--target-dir", str(folder)]
        command = ["cargo", "build", "--release", *target]
        clean = self.enterContext(patch("subprocess.run"))
        with patch.dict(package, NAIST_JDIC=expected), patch("subprocess.check_output") as cargo:
            cargo.return_value = json.dumps(message).encode()
            package["build_workers"](command, {})
            clean.assert_not_called()
            text.write_bytes(b"changed")
            with self.assertRaisesRegex(SystemExit, "checksum"):
                package["build_workers"](command, {})
            clean.assert_called_once_with(
                ["cargo", "clean", "--locked", "--offline", *target, "-p", "jpreprocess-naist-jdic", "--release"],
                cwd=package["ROOT"], env={}, check=True)
            clean.side_effect = lambda *args, **kwargs: text.write_bytes(b"fixture")
            package["build_workers"](command, {})
            self.assertEqual(cargo.call_count, 5)
            cargo.return_value = b""
            with self.assertRaisesRegex(SystemExit, "Expected one"):
                package["build_workers"](command, {})

    def stage(self):
        self.output = Path(self.enterContext(TemporaryDirectory()))
        self.tree = self.output / "tree"
        self.tree.mkdir()
        vendor, library = pe_image(certificate=True), pe_image(tag=3)
        self.enterContext(patch.object(runtime, "vendors", return_value={
            "vendor.dll": (digest(vendor), [VENDOR]), "library.dll": (digest(library), [])}))
        (self.tree / "vendor.dll").write_bytes(vendor)
        (self.tree / "library.dll").write_bytes(library)
        for index, name in enumerate(runtime.WORKERS):
            (self.tree / name).write_bytes(pe_image(tag=index))
        self.worker = self.tree / next(iter(runtime.WORKERS))

    def plan(self):
        runtime.plan(self.output, cuda=False, signer=SIGNER)

    def test_only_unsigned_workers_and_libraries_are_signed(self):
        self.stage()
        self.plan()
        names = (self.output / "sign.txt").read_text().splitlines()
        self.assertEqual(names, [f"tree/{name}" for name in (*runtime.WORKERS, "library.dll")])
        policy = read_policy((self.output / "policy.json").read_bytes())
        self.assertEqual(policy["vendor.dll"]["signatures"], [VENDOR])
        self.assertEqual(policy["vendor.dll"]["upstream_sha256"], runtime.digest(self.tree / "vendor.dll"))

    def test_unexpected_files_or_programs_stop_the_build(self):
        self.stage()
        for name, data, message in (
            ("extra.dll", pe_image(), "inventory"), ("hidden.txt", pe_image(), "inventory"),
            ("vendor.dll", pe_image(), "signature state"),
            ("vendor.dll", pe_image(certificate=True, tag=1), "Changed upstream"),
            ("library.dll", pe_image(), "Changed upstream"),
            (self.worker.name, pe_image(x86=True), "AMD64"), (self.worker.name, b"text", "AMD64"),
            (self.worker.name, pe_image(certificate=True), "signature state"),
        ):
            path = self.tree / name
            before = path.read_bytes() if path.exists() else None
            path.write_bytes(data)
            with self.subTest(name=name), self.assertRaisesRegex(AssertionError, message):
                self.plan()
            path.write_bytes(before) if before else path.unlink()
        self.worker.unlink()
        with self.assertRaisesRegex(AssertionError, "inventory"):
            self.plan()

    def test_signing_may_only_add_a_signature(self):
        self.stage()
        self.worker.write_bytes(pe_image() + b"xy")
        self.plan()
        signed = self.output / "signed"
        shutil.copytree(self.tree, signed)

        def sign(path, padding=b"", flip=None):
            data = bytearray(path.read_bytes() + padding)
            struct.pack_into("<I", data, 0x98 + 64, 7)
            struct.pack_into("<II", data, 0x98 + 112 + 32, len(data), 16)
            if flip is not None:
                data[flip] ^= 1
            (signed / path.name).write_bytes(data + struct.pack("<IHH8s", 16, 0x200, 2, b"not-sig!"))

        for name in (*runtime.WORKERS, "library.dll"):
            sign(self.tree / name, bytes(6) if name == self.worker.name else b"")
        runtime.compare(self.output, signed, cuda=False)
        for change in ({"flip": 0x201}, {"padding": bytes(5) + b"x"}, {"padding": bytes(14)}):
            sign(self.worker, **{"padding": bytes(6), **change})
            with self.subTest(change=change), self.assertRaisesRegex(AssertionError, "Signing changed"):
                runtime.compare(self.output, signed, cuda=False)
        sign(self.worker, bytes(6))
        (signed / "vendor.dll").write_bytes(pe_image(certificate=True, tag=1))
        with self.assertRaisesRegex(AssertionError, "Changed upstream"):
            runtime.compare(self.output, signed, cuda=False)

    def test_the_receipt_pins_every_worker_and_dll(self):
        self.stage()
        receipt = self.tree / "BUILD.json"
        receipt.write_bytes(runtime.receipt(self.tree, cuda=False))
        entries = json.loads(receipt.read_bytes())
        for name, key in runtime.WORKERS.items():
            self.assertEqual(entries[key], runtime.digest(self.tree / name))
        self.assertEqual(entries["dlls"], {path.name: runtime.digest(path) for path in self.tree.glob("*.dll")})
        self.assertEqual(set(runtime.files(self.tree, cuda=False, signed=False)), set(self.tree.iterdir()))
        self.worker.write_bytes(pe_image(tag=99))
        with self.assertRaisesRegex(AssertionError, "receipt differs"):
            runtime.files(self.tree, cuda=False, signed=False)


class BuildTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.plan = self.root / "plan"
        vendor, library = pe_image(certificate=True), pe_image(tag=90)
        self.enterContext(patch.dict(runtime.VENDORS, libraries={
            "CRT": {"url": "https://example.test/crt.vsix", "prefix": "Contents", "signatures": ["crt"],
                    "files": {"vendor.dll": digest(vendor)}},
        }, cuda={
            "cublas": {"url": "https://example.test/cublas.zip", "files": {"cublas.dll": digest(library)}},
            "nvcc": {"url": "https://example.test/nvcc.zip"},
        }))
        self.packages = {"https://example.test/crt.vsix": ("Contents/vendor.dll", vendor),
                         "https://example.test/cublas.zip": ("cublas/bin/cublas.dll", library),
                         "https://example.test/nvcc.zip": ("nvcc/bin/nvcc.exe", b"compiler"),
                         runtime.CCACHE["url"]: (f"{Path(runtime.CCACHE['url']).stem}/ccache.exe", b"cache")}
        self.imports = self.enterContext(patch("stage.imported_dlls", return_value=[b"cudart64_12.dll", b"cublas64_12.dll"]))
        self.enterContext(patch.object(runtime, "archive", self.archive))
        self.enterContext(patch.object(runtime, "cuda_toolchain", return_value="toolchain"))
        self.enterContext(patch.object(runtime.licenses, "ROOT", self.root))
        self.enterContext(patch.dict(runtime.licenses.NATIVE, build_workers=self.build_workers))
        self.enterContext(patch("subprocess.run", self.run_command))
        self.downloads, self.checked, self.compiled = [], [], []

    def archive(self, item, target):
        self.downloads.append(item["url"])
        data = BytesIO()
        with zipfile.ZipFile(data, "w") as package:
            package.writestr(*self.packages[item["url"]])
        return zipfile.ZipFile(data)

    def build_workers(self, command, env):
        """Stand in for the build that also checks the Japanese dictionary."""
        if Path(runtime.LLAMA).stem not in command:
            self.assertEqual(env["GGML_CCACHE"], "OFF")
        self.checked.append(command)
        self.link(command, [value for flag, value in zip(command, command[1:]) if flag == "--bin"])

    def run_command(self, command, *, env, **kwargs):
        if command[0] != "cargo":
            return
        self.assertEqual(Path(env["CUDA_PATH"], "bin/nvcc.exe").read_bytes(), b"compiler")
        self.assertEqual((env["CMAKE_CUDA_ARCHITECTURES"], env["CCACHE_NAMESPACE"]),
                         (runtime.CUDA_ARCHS, "toolchain"))
        self.compiled.append(command)
        self.link(command, [command[command.index("-p") + 1]])

    def link(self, command, names):
        folder = Path(command[command.index("--target-dir") + 1], runtime.licenses.TARGET,
                      "release" if "--release" in command else "debug")
        folder.mkdir(parents=True, exist_ok=True)
        for name in names:
            tag = list(runtime.WORKERS).index(f"{name}.exe")
            (folder / f"{name}.exe").write_bytes(pe_image(tag=tag))

    def call(self, *args):
        with patch("sys.argv", ["runtime.py", *map(str, args)]):
            runtime.main()

    def staged(self, output):
        return {path.relative_to(output).as_posix(): path.read_bytes()
                for path in output.rglob("*") if path.is_file()}

    def test_a_worker_from_another_pc_completes_the_same_release(self):
        others = [name for name in runtime.WORKERS if name != runtime.LLAMA]
        self.call("prepare", self.plan)
        self.assertEqual(set(self.staged(self.plan)), {f"tree/{name}" for name in (*others, "vendor.dll")})
        self.assertEqual(self.compiled, [])
        self.assertNotIn(Path(runtime.LLAMA).stem, self.checked[0])
        self.assertIn("--release", self.checked[0])

        remote = self.root / "remote"
        self.call("cuda", remote)
        self.assertEqual(set(self.staged(remote)), {runtime.LLAMA, "cublas.dll"})
        self.assertEqual(len(self.checked), 1)
        self.assertEqual(self.compiled[0][-4:], ["-p", "boubou-llama", "--features", "llama-cpp-2/cuda"])
        self.assertIn("--release", self.compiled[0])

        self.downloads.clear()
        self.call("finish", self.plan, "--llama", remote / runtime.LLAMA)
        self.assertEqual(len(self.compiled), 1)
        self.assertEqual(self.downloads, ["https://example.test/cublas.zip"])
        self.assertEqual((self.plan / "sign.txt").read_text().splitlines(),
                         [f"tree/{name}" for name in (*runtime.WORKERS, "cublas.dll")])

        for commands in ([("prepare",), ("finish",)], [("build", "--release", "--cuda")]):
            local = self.root / commands[0][0]
            for command, *flags in commands:
                self.call(command, local, *flags)
            self.assertEqual(self.staged(local), self.staged(self.plan))
        self.assertEqual(self.compiled, self.compiled[:1] * 3)

    def test_a_cpu_build_compiles_all_workers_together(self):
        self.call("build", self.plan)
        self.assertEqual(self.compiled, [])
        self.assertNotIn("--release", self.checked[0])
        self.assertEqual(set(self.staged(self.plan)), {
            "policy.json", "sign.txt", *(f"tree/{name}" for name in (*runtime.WORKERS, "vendor.dll"))})

    def test_an_invalid_worker_from_another_pc_never_reaches_signing(self):
        self.call("prepare", self.plan)
        worker = self.root / "worker.exe"
        for data, message in ((pe_image(certificate=True), "signature state"), (pe_image(x86=True), "AMD64"),
                              (b"text", "AMD64")):
            worker.write_bytes(data)
            with self.subTest(message=message), self.assertRaisesRegex(AssertionError, message):
                self.call("finish", self.plan, "--llama", worker)
        worker.write_bytes(pe_image())
        self.imports.return_value = [b"kernel32.dll"]
        with self.assertRaisesRegex(AssertionError, "CUDA runtime"):
            self.call("finish", self.plan, "--llama", worker)
        worker.unlink()
        with self.assertRaises(FileNotFoundError):
            self.call("finish", self.plan, "--llama", worker)
        self.assertEqual(self.compiled, [])
        self.assertFalse((self.plan / "policy.json").exists() or (self.plan / "sign.txt").exists())


if __name__ == "__main__":
    unittest.main()
