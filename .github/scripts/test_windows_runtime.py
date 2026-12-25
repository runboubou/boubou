import json
from pathlib import Path
import shutil
import struct
import sys
from tempfile import TemporaryDirectory
import unittest

from test_windows_installer import pe_image

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "desktop/packaging/windows"))
import runtime

SIGNER = {"publisher": "CN=Ours", "root_sha256": "a" * 64, "eku": "1.2.3"}
KNOWN = {"llm/vendor.dll": [{"publisher": "CN=Vendor", "issuer_sha256": "b" * 64, "eku": "1.2.3"}]}


class RuntimeTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.runner, self.output = self.root / "runner", self.root / "plan"
        for name, data in (("py/python.exe", pe_image()), ("py/Lib/x.pyd", pe_image(tag=1)),
                           ("py/Lib/x.py", b"import y"), ("py/licenses/components.json", b"{}"),
                           ("llm/vendor.dll", pe_image(certificate=True)),
                           ("model/weights.dll", b"not looked at")):
            path = self.runner / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)

    def plan(self):
        runtime.plan(self.runner, self.output, KNOWN, SIGNER)

    def test_unsigned_files_are_ours_and_listed_vendors_keep_theirs(self):
        self.plan()
        self.assertEqual((self.output / "sign.txt").read_text().splitlines(), ["tree/py/Lib/x.pyd", "tree/py/python.exe"])
        files = json.loads((self.output / "policy.json").read_text())["files"]
        self.assertEqual({name: file["owner"] for name, file in files.items()},
                         {"py/python.exe": "boubou", "py/Lib/x.pyd": "boubou", "llm/vendor.dll": "vendor"})
        self.assertEqual(files["py/python.exe"]["signatures"], [SIGNER])
        self.assertEqual(files["llm/vendor.dll"]["signatures"], KNOWN["llm/vendor.dll"])
        copies = {path.relative_to(self.output / "tree").as_posix()
                  for path in (self.output / "tree").rglob("*") if path.is_file()}
        self.assertEqual(copies, files.keys())

    def test_unexpected_files_stop_the_release(self):
        for name, data, message in (
            ("py/new.dll", pe_image(certificate=True), "signature that vendors.json does not list"),
            ("llm/vendor.dll", pe_image(), "lost its vendor's signature"),
            ("py/old.exe", pe_image(x86=True), "another processor"), ("py/bad.pyd", b"text", "no PE image"),
            ("py/hidden.dat", pe_image(certificate=True), "does not list"),
        ):
            path = self.runner / name
            before = path.read_bytes() if path.exists() else None
            path.write_bytes(data)
            with self.subTest(name=name), self.assertRaisesRegex(AssertionError, message):
                with TemporaryDirectory(dir=self.root) as scratch:
                    runtime.plan(self.runner, Path(scratch) / "plan", KNOWN, SIGNER)
            path.write_bytes(before) if before else path.unlink()
        (self.runner / "llm/vendor.dll").unlink()
        with self.assertRaisesRegex(AssertionError, "Missing vendor files"):
            self.plan()

    def test_signing_may_only_add_a_signature(self):
        # SignTool pads a file whose size is no multiple of eight before it adds the signature.
        (self.runner / "py/Lib/x.pyd").write_bytes(pe_image(tag=1) + b"xy")
        self.plan()
        signed = self.root / "signed"

        def sign(name, padding=b"", flip=None):
            data = bytearray((self.output / name).read_bytes() + padding)
            struct.pack_into("<I", data, 0x98 + 64, 7)
            struct.pack_into("<II", data, 0x98 + 112 + 32, len(data), 16)
            if flip is not None:
                data[flip] ^= 1
            path = signed / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data + b"a new signature!")

        sign("tree/py/python.exe")
        sign("tree/py/Lib/x.pyd", bytes(6))
        runtime.compare(self.output, signed)
        for change in ({"flip": 0x201}, {"flip": 0x99}, {"padding": bytes(5) + b"x"}, {"padding": bytes(14)}):
            sign("tree/py/Lib/x.pyd", **{"padding": bytes(6), **change})
            with self.subTest(change=change), self.assertRaisesRegex(AssertionError, "Signing changed tree/py/Lib/x.pyd"):
                runtime.compare(self.output, signed)

    def test_the_archive_holds_exactly_the_signed_files(self):
        self.plan()
        signed = self.root / "signed"
        shutil.copytree(self.output / "tree", signed / "tree")
        for name in ("py/python.exe", "py/Lib/x.pyd"):
            path = signed / "tree" / name
            path.write_bytes(path.read_bytes() + b"signature")
        with self.assertRaisesRegex(AssertionError, "py/Lib/x.pyd is not the signed file"):
            runtime.pack(signed, self.runner, self.root / "pair")
        runtime.lay(self.output, signed, self.runner)
        for name in ("stt", "tts", "vad"):
            (self.runner / name).mkdir()
            (self.runner / name / "weights").write_bytes(b"weights")
        runtime.pack(signed, self.runner, self.root / "pair")
        index = json.loads((self.root / "pair/index.json").read_text())
        entries = {entry["path"]: entry["sha256"] for entry in index["entries"]}
        self.assertEqual(entries["py/python.exe"], runtime.stage.digest_file(signed / "tree/py/python.exe"))
        (self.runner / "py/extra.dat").write_bytes(pe_image())
        with self.assertRaisesRegex(AssertionError, "py/extra.dat is not the signed file"):
            runtime.pack(signed, self.runner, self.root / "second")
        (self.runner / "py/extra.dat").unlink()
        shutil.rmtree(self.runner / "py/licenses")
        with self.assertRaisesRegex(AssertionError, "no license texts"):
            runtime.pack(signed, self.runner, self.root / "second")
        self.runner.joinpath("py/licenses").mkdir()
        self.runner.joinpath("py/licenses/components.json").write_bytes(b"{}")
        (self.runner / "py/python.exe").unlink()
        with self.assertRaisesRegex(AssertionError, "Missing signed files: .*py/python.exe"):
            runtime.pack(signed, self.runner, self.root / "second")
        with self.assertRaisesRegex(AssertionError, "differs from the plan: tree/py/Lib/x.pyd"):
            runtime.lay(self.output, signed, self.runner)

    def test_the_vendor_table_is_a_valid_policy(self):
        from verify_signatures import read_policy

        files = {name: {"role": "x", "owner": "vendor", "signatures": signatures, "upstream_sha256": "c" * 64}
                 for name, signatures in runtime.vendors().items()}
        self.assertEqual(len(read_policy(json.dumps({"schema_version": 1, "files": files}).encode())), 25)


if __name__ == "__main__":
    unittest.main()
