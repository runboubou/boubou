"""The Linux payload, with stand-ins for the build, licenses, readelf and ldd."""

import hashlib
import io
import json
import os
from pathlib import Path
import runpy
import tarfile
import tempfile
import tomllib
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
STAGE = runpy.run_path(str(ROOT / "desktop/packaging/linux/stage.py"))["stage"]
PACKAGE = STAGE.__globals__["package"]
READELF = """
      [Requesting program interpreter: /lib64/ld-linux-x86-64.so.2]
 0x0000000000000001 (NEEDED)             Shared library: [libgcc_s.so.1]
 0x0000000000000001 (NEEDED)             Shared library: [libc.so.6]
 0x0000000000000001 (NEEDED)             Shared library: [libonnxruntime.so.1]
 0x000000000000001d (RUNPATH)            Library runpath: [$ORIGIN/lib]

Version needs section '.gnu.version_r' contains 1 entry:
 Addr: 0x0000000000000f10  Offset: 0x000f10  Link: 7 (.dynstr)
  000000: Version: 1  File: libc.so.6  Cnt: 3
  0x0010:   Name: GLIBC_2.35  Flags: none  Version: 4
  0x0020:   Name: GLIBC_2.39  Flags: WEAK  Version: 3
  0x0030:   Name: GLIBC_2.4  Flags: none  Version: 2
"""


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


class LinuxStage(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.work = Path(temporary.name)
        self.workers = list(PACKAGE["WORKERS"])
        for folder in ("bin", "release"):
            (self.work / folder).mkdir()
        for name in ("boubou-desktop", "boubou", *self.workers):
            self.program(f"release/{name}", name)
        self.program("bin/readelf", f"#!/bin/sh\ncat <<'EOF'{READELF}EOF\n")
        self.ldd("libc.so.6 => /lib/libc.so.6")

    def program(self, name, text):
        (self.work / name).write_text(text)
        (self.work / name).chmod(0o755)

    def ldd(self, line):
        self.program("bin/ldd", f"#!/bin/sh\necho '{line}'\n")

    def stage(self, name):
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode="w:gz") as tar:
            tar.add(self.work / "release/boubou-onnx", f"{STAGE.__globals__['ORT']}/lib/libonnxruntime.so.1.24.2")

        def build(program, key, *extra, **environment):
            self.assertEqual(environment["ORT_PREFER_DYNAMIC_LINK"], "1")
            self.assertTrue((Path(environment["ORT_LIB_PATH"]) / "libonnxruntime.so").is_file())
            self.assertEqual((program, key, extra), ("boubou-desktop", "linux-x64", ("boubou",)))
            return self.work / "release" / program

        def reachable_packages(target, *programs):
            self.assertEqual((target, programs), ("x86_64-unknown-linux-gnu", ("boubou-desktop", "boubou")))
            return ["crate"]

        def write_licenses(folder, packages):
            (folder / "licenses/dependencies/crate-1").mkdir(parents=True)
            (folder / "licenses/dependencies/crate-1/LICENSE").write_text("Crate license")
            return packages

        output = self.work / name
        with patch.dict(PACKAGE, build=build, reachable_packages=reachable_packages, write_licenses=write_licenses,
                        download=lambda _: buffer.getvalue()), \
             patch.dict(STAGE.__globals__, ORT_SHA256=hashlib.sha256(buffer.getvalue()).hexdigest()), \
             patch.dict(os.environ, BOUBOU_RELEASE_KEY="A" * 43, PATH=f"{self.work}/bin:{os.environ['PATH']}"):
            STAGE(output)
        return output

    def test_the_archive_holds_the_complete_inventoried_payload(self):
        output = self.stage("one")
        archive = output / "BouBou-linux-x64.tar.gz"
        with tarfile.open(archive) as tar:
            self.assertEqual(next(m.name for m in tar if m.isfile()), "BouBou/inventory.json")
            tar.extractall(self.work / "extracted", filter="data")
        folder = self.work / "extracted/BouBou"
        files = {path.relative_to(folder).as_posix(): path for path in folder.rglob("*") if path.is_file()}
        programs = {"BouBou", "boubou-cli", *self.workers}
        self.assertEqual(set(files), programs | {"lib/libonnxruntime.so.1",
            "boubou.png", "inventory.json", "licenses/BouBou.txt", "licenses/dependencies.json",
            "licenses/dependencies/crate-1/LICENSE"})
        self.assertEqual({name for name, path in files.items() if os.access(path, os.X_OK)}, programs)
        self.assertEqual((files["BouBou"].read_text(), files["boubou-cli"].read_text()), ("boubou-desktop", "boubou"))

        inventory = files.pop("inventory.json")
        version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
        self.assertEqual(json.loads(inventory.read_text()),
                         {"version": version, "files": {name: digest(path) for name, path in files.items()}})
        receipt = json.loads((output / "linux-x64.json").read_text())
        needed = receipt.pop("requirements")
        self.assertEqual(receipt, {"version": version, "name": archive.name, "size": archive.stat().st_size,
                                   "sha256": digest(archive), "inventory_sha256": digest(inventory)})
        self.assertEqual(needed, dict.fromkeys(programs | {"lib/libonnxruntime.so.1"}, {
            "loader": "/lib64/ld-linux-x86-64.so.2",
            "libraries": {"libgcc_s.so.1": [], "libonnxruntime.so.1": [], "libc.so.6": ["GLIBC_2.4", "GLIBC_2.35"]},
            "weak": {"libc.so.6": ["GLIBC_2.39"]}}))

        again = self.stage("two")
        for name in ("BouBou-linux-x64.tar.gz", "linux-x64.json"):
            self.assertEqual((again / name).read_bytes(), (output / name).read_bytes())

    def test_an_unresolved_dependency_stops_the_build(self):
        for line in ("libmissing.so.1 => not found", "undefined symbol: missing (./BouBou)"):
            with self.subTest(line), self.assertRaisesRegex(SystemExit, "unresolved dependencies"):
                self.ldd(line)
                self.stage(line.split()[0])
            self.assertFalse(list(self.work.glob("*/*.tar.gz")))


if __name__ == "__main__":
    unittest.main()
