"""Verify a tiny unpacked Windows T1 runner without downloads or model imports."""

import hashlib
import io
import tarfile
import unittest
import zipfile
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import boubou_speech
import build_inventory
import build_llama
import build_runtime
from test_wheel_inventory import TERMS, sha256


class InventoryTest(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(TemporaryDirectory()))
        self.enterContext(patch("socket.socket.connect", side_effect=AssertionError))
        self.sources = self.work / "sources"
        self.sources.mkdir()
        self.root = self.work / "runner"
        self.python_sources()
        for folder in ("model", "stt", "tts", "vad"):
            self.install(f"{folder}/file", b"fixture")

    def install(self, name, data):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)

    def python_sources(self):
        files = {
            "python.exe": b"python", "Lib/os.py": b"os", "LICENSE.txt": TERMS,
            "Lib/ctypes/macholib/README.ctypes": b"statement",
            "tcl/tk8.6/license.terms": TERMS, "tcl/tk8.6/demos/license.terms": TERMS,
        }
        for name, data in files.items():
            self.install("py/" + name, data)
        self.install("py/python311._pth", b"Lib\nDLLs\ndeps.zip\nLib\\site-packages\n")
        package = self.sources / "python.tar.gz"
        with tarfile.open(package, "w:gz") as archive:
            for name in ("Lib/site-packages/pip.py", "Lib/ensurepip/install.py", "Scripts/pip.exe",
                         "vcruntime140.dll", "vcruntime140_1.dll"):
                files[name] = b"old"
            for name, data in files.items():
                member = tarfile.TarInfo("python/" + name)
                member.size = len(data)
                archive.addfile(member, io.BytesIO(data))
        self.enterContext(patch.object(build_runtime, "PYTHON_SHA256", sha256(package.read_bytes())))

        package = self.sources / "redist.vsix"
        with zipfile.ZipFile(package, "w") as archive:
            archive.writestr("manifest.json", b'{"version":"14.52.37029"}')
            for name in build_runtime.REDIST:
                data = name.encode()
                folder = "OpenMP" if name == "vcomp140.dll" else "CRT"
                archive.writestr(f"{build_runtime.REDIST_DIR}.{folder}/{name}", data)
                self.install("py/" + name, data)
                if name in build_llama.CRT:
                    self.install("llm/" + name, data)
        self.enterContext(patch.object(build_runtime, "REDIST_SHA256", sha256(package.read_bytes())))
        self.enterContext(patch.dict(build_runtime.REDIST, {n: sha256(n.encode()) for n in build_runtime.REDIST}))

        for key in build_runtime.ARCHIVES:
            name = Path(key).name
            path = "README" if name == "punkt_tab" else "data.json"
            data = name.encode()
            package = self.sources / f"{name}.zip"
            with zipfile.ZipFile(package, "w") as archive:
                archive.writestr(f"{name}/{path}", data)
            self.install(f"py/nltk_data/{key}/{path}", data)
            checksum = sha256(path.encode() + hashlib.sha256(data).digest())
            self.enterContext(patch.dict(build_runtime.ARCHIVES, {key: sha256(package.read_bytes())}))
            self.enterContext(patch.dict(boubou_speech.DATA, {key: checksum}))

    def test_python_selection_and_shared_runtime(self):
        runner = build_inventory.Runner(self.root)
        runner.python(self.sources)
        self.assertEqual(set(runner.entries), {p for p in runner.files if p.startswith(("py/", "llm/"))})
        self.assertEqual(runner.entries["py/python.exe"]["member"], "python/python.exe")
        self.assertEqual(runner.entries["py/python311._pth"]["generated_by"], "build_runtime.py")
        for name in ("vcruntime140.dll", "vcruntime140_1.dll"):
            python = runner.entries["py/" + name]
            server = runner.entries["llm/" + name]
            self.assertEqual(python["owner"], "Visual C++")
            self.assertEqual(python["member"], server["member"])
            self.assertEqual(python["sha256"], server["sha256"])
            self.assertEqual(python["replaces"]["sha256"], sha256(b"old"))
            self.assertNotIn("replaces", server)
        self.assertIn(".OpenMP/", runner.entries["py/vcomp140.dll"]["member"])
        self.assertEqual(runner.entries["py/nltk_data/tokenizers/punkt_tab/README"]["member"], "punkt_tab/README")

    def test_sources_are_pinned_and_exhaustive(self):
        for path in self.sources.iterdir():
            data = path.read_bytes()
            path.write_bytes(data + b"changed")
            with self.subTest(name=path.name), self.assertRaisesRegex(ValueError, "SHA-256"):
                build_inventory.Runner(self.root).python(self.sources)
            path.write_bytes(data)
        extra = self.sources / "old.zip"
        extra.touch()
        with self.assertRaisesRegex(ValueError, "sources"):
            build_inventory.Runner(self.root).python(self.sources)
        extra.unlink()
        (self.sources / "redist.vsix").unlink()
        with self.assertRaisesRegex(ValueError, "sources"):
            build_inventory.Runner(self.root).python(self.sources)
