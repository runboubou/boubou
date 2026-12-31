"""Native Windows signing boundaries, file inventory and per-build hashes."""

import json
from pathlib import Path
import shutil
import struct
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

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


if __name__ == "__main__":
    unittest.main()
