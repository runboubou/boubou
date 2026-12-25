"""Reconcile tiny Windows wheel fixtures with the actual staging rules, without downloads."""

import hashlib
import json
import os
import unittest
import zipfile
from contextlib import contextmanager
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import build_runtime
import build_wheel_inventory as inventory

PURE = "h11-1-py2.py3-none-any.whl"
CPU = "cpu-2+cpu-cp311-cp311-win_amd64.whl"
SKLEARN = "scikit_learn-3-py3-none-any.whl"
TERMS = b"First line\r\nSecond line \xff"
HEADER = "torch/include/ATen/native/Math.h"
LOADER = b'if True:\r\n    libs_path = op.join(op.dirname(__file__), ".libs")\r\n'


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def snapshot(directory):
    return {path.relative_to(directory): path.read_bytes() for path in directory.rglob("*") if path.is_file()}


def replace(path, data):
    if data is None:
        path.unlink()
    else:
        path.write_bytes(data)


class WheelInventoryTest(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(TemporaryDirectory()))
        self.wheels = self.work / "wheels"
        self.wheels.mkdir()
        self.root = self.work / "py"
        self.site = self.root / "Lib/site-packages"
        self.site.mkdir(parents=True)
        self.deps = self.root / "deps.zip"
        self.output = self.work / "review"
        self.lock = self.work / "requirements.lock"
        self.enterContext(patch.object(inventory, "LOCK", self.lock))
        self.files = {
            PURE: {
                "h11/": b"", "h11/__init__.py": b"raise AssertionError",
                "h11/tests/test_h11.py": b"packed test", "h11/vendor/ThirdParty.txt": TERMS,
                "h11-1.dist-info/WHEEL": b"Wheel-Version: 1.0\nTag: py3-none-any\nTag: py2-none-any\n",
                "h11-1.dist-info/METADATA": (
                    b"Metadata-Version: 2.4\nName: H11\nVersion: 1\nLicense-Expression: MIT\n"
                    b"License-File: nested/TERMS\n"
                ),
                "h11-1.dist-info/licenses/nested/TERMS": TERMS,
            },
            CPU: {
                "cpu-2+cpu.dist-info/WHEEL": b"Wheel-Version: 1.0\nTag: cp311-cp311-win_amd64\n",
                "cpu-2+cpu.dist-info/METADATA": b"Metadata-Version: 2.1\nName: cpu\nVersion: 2+cpu\n",
                "cpu/core.DLL": b"dll", "cpu/tool.exe": b"exe", "cpu/COPYING": b"candidate",
                "cpu/vendor/other.dist-info/METADATA": b"vendored",
                "cpu-2+cpu.data/scripts/unused.exe": b"script", "cpu/test.onnx": b"model", "cpu/x.pyc": b"cache",
                "cpu/tests/test_core.py": b"test", "setuptools/cli-arm64.exe": b"arm64",
                build_runtime.ASIO: b"asio", "cpu-2+cpu.dist-info/sboms/cpu.json": b"{}",
                "torch/include/ATen/ATen.h": b"header", HEADER: b"licensed header",
            },
            SKLEARN: {
                "scikit_learn-3.dist-info/WHEEL": b"Wheel-Version: 1.0\nTag: py3-none-any\n",
                "scikit_learn-3.dist-info/METADATA": (
                    b"Metadata-Version: 2.1\nName: scikit-learn\nVersion: 3\n"
                    b"License-File: LICENSE\nLicense-File: OTHER\n"
                ),
                "scikit_learn-3.dist-info/LICENSE": TERMS,
                "scikit_learn-3.dist-info/licenses/OTHER": b"other",
                "sklearn/_distributor_init.py": LOADER, "sklearn/extension.pyd": b"native",
                "sklearn/.libs/vcomp140.dll": b"old", "sklearn/.libs/msvcp140.dll": b"old",
            },
        }
        self.write_wheels()
        with patch("subprocess.run"), zipfile.ZipFile(self.deps, "w") as archive:
            build_runtime.unpack_wheels(self.wheels, self.site, archive)
        build_runtime.stage_scripts(self.site)
        self.enterContext(patch.object(build_runtime, "DEPS_SHA256", sha256(self.deps.read_bytes())))

    def write_wheels(self):
        pins = {
            PURE: "h11[pocket]==1", SKLEARN: "scikit-learn==3",
            CPU: f"cpu @ https://example.invalid/{CPU}".replace("+", "%2B"),
        }
        with self.lock.open("w", encoding="utf-8") as lock:
            for wheel, members in self.files.items():
                path = self.wheels / wheel
                with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as archive:
                    for name, content in members.items():
                        archive.writestr(name, content)
                lock.write(f"{pins[wheel]} --hash=sha256:{sha256(path.read_bytes())}\n")

    def build(self):
        inventory.build(self.wheels, self.root, self.output)

    def reject(self, reason):
        with self.assertRaisesRegex(ValueError, reason):
            self.build()
        self.assertFalse(self.output.exists())
        self.assertFalse(list(self.work.glob(".inventory-*")))

    def test_installed_ownership_and_native_files(self):
        self.build()
        data = json.loads((self.output / "inventory.json").read_bytes())
        self.assertEqual(data["review"], "pending")
        self.assertEqual(data["deps_zip_sha256"], sha256(self.deps.read_bytes()))
        cpu, pure, sklearn = data["distributions"]
        self.assertEqual((cpu["name"], cpu["version"], cpu["wheel"]), ("cpu", "2+cpu", CPU))
        self.assertEqual(cpu["sha256"], sha256((self.wheels / CPU).read_bytes()))
        self.assertEqual([item["member"] for item in pure["installed"] if item["path"] == "deps.zip"],
                         ["h11/__init__.py", "h11/tests/test_h11.py", "h11/vendor/ThirdParty.txt"])
        packed = next(item for item in pure["installed"] if item.get("member") == "h11/__init__.py")
        original = self.files[PURE][packed["member"]]
        self.assertEqual((packed["size"], packed["sha256"]), (len(original), sha256(original)))
        self.assertIn("Lib/site-packages/h11-1.dist-info/METADATA", [item["path"] for item in pure["installed"]])
        self.assertEqual({item["member"] for item in cpu["omitted"]},
                         {"cpu-2+cpu.data/scripts/unused.exe", "cpu/test.onnx", "cpu/x.pyc",
                          "cpu/tests/test_core.py", "setuptools/cli-arm64.exe", "torch/include/ATen/ATen.h",
                          "_sounddevice_data/portaudio-binaries/libportaudio64bit-asio.dll"})
        self.assertEqual({item["member"] for item in sklearn["omitted"]},
                         {"sklearn/.libs/msvcp140.dll", "sklearn/.libs/vcomp140.dll"})
        loader, = [item for item in sklearn["installed"] if "original" in item]
        self.assertEqual(loader["original"]["sha256"], sha256(LOADER))
        self.assertEqual(loader["sha256"], sha256((self.root / loader["path"]).read_bytes()))
        self.assertNotEqual(loader["original"]["sha256"], loader["sha256"])
        self.assertEqual([(i["distribution"], Path(i["path"]).name) for i in data["native_files"]],
                         [("cpu", "core.DLL"), ("cpu", "tool.exe"), ("scikit-learn", "extension.pyd")])
        loose = [i["path"] for d in data["distributions"] for i in d["installed"] if "member" not in i]
        helpers = [i["path"] for i in data["helpers"]]
        self.assertIn("Lib/site-packages/boubou_voice.py", helpers)
        self.assertCountEqual(loose + helpers, [p.relative_to(self.root).as_posix()
                                               for p in self.site.rglob("*") if p.is_file()])

    def test_verbatim_texts_retain_every_attribution_and_reproduce_after_a_move(self):
        before = snapshot(self.work)
        self.build()
        data = json.loads((self.output / "inventory.json").read_bytes())
        cpu, pure, sklearn = data["distributions"]
        self.assertEqual(data["without_license_file"], [{"distribution": "cpu", "native_files": 2}])
        self.assertEqual([i["member"] for i in cpu["notice_candidates"]], ["cpu/COPYING", HEADER])
        self.assertEqual(pure["license_expression"], "MIT")
        self.assertEqual(pure["license_files"][0]["reference"], "nested/TERMS")
        sbom, = cpu["sboms"]
        self.assertEqual((self.output / "texts" / sbom["sha256"]).read_bytes(), b"{}")
        self.assertEqual([i["reference"] for i in sklearn["license_files"]], ["LICENSE", "OTHER"])
        self.assertEqual(sklearn["notice_candidates"], [])
        for item in (pure["license_files"][0], pure["notice_candidates"][0], sklearn["license_files"][0]):
            self.assertEqual(item["sha256"], sha256(TERMS))
        self.assertEqual(snapshot(self.output / "texts"),
                         {Path(sha256(text)): text for text in (TERMS, b"other", b"candidate", b"licensed header", b"{}")})
        first = self.output.rename(self.work / "first")
        self.assertEqual(before, {k: v for k, v in snapshot(self.work).items() if k.parts[0] != "first"})
        self.root = self.root.rename(self.work / "Moved Python")
        self.wheels = self.wheels.rename(self.work / "Moved wheels")
        self.build()
        self.assertEqual(snapshot(self.output), snapshot(first))

    def test_missing_extra_or_corrupt_wheel_and_duplicate_pin(self):
        pins = self.lock.read_bytes()
        self.lock.write_bytes(pins.replace(b"cpu-2%2Bcpu", b"cpu-3%2Bcpu"))
        self.reject("does not match pin")
        self.lock.write_bytes(pins)
        path = self.wheels / PURE
        other = path.rename(self.work / PURE)
        self.reject("Missing wheel")
        extra = other.rename(self.wheels / "unexpected.whl")
        self.reject("Unexpected wheel")
        extra.rename(path)
        path.write_bytes(path.read_bytes() + b"changed")
        self.reject("SHA-256 mismatch")
        self.lock.write_bytes(self.lock.read_bytes() * 2)
        self.reject("duplicate wheel pin")

    def test_hash_pins_do_not_allow_relabeling_wheel_tags(self):
        path = self.wheels / PURE
        for tags in ("py2.py3-none-win32", "py3-none-any", "py2.py3-abi3.none-any"):
            with self.subTest(tags=tags):
                renamed = path.rename(self.wheels / f"h11-1-{tags}.whl")
                self.reject("WHEEL tags")
                renamed.rename(path)
        del self.files[PURE]["h11-1.dist-info/WHEEL"]
        self.write_wheels()
        self.reject("Missing WHEEL")

    def test_invalid_metadata_paths_and_ownership(self):
        for name, content, reason in (
            ("h11-1.dist-info/METADATA", b"Metadata-Version: 2.4\nName: other\nVersion: 1", "metadata mismatch"),
            ("other-1.dist-info/METADATA", b"ambiguous", "ambiguous METADATA"),
            ("other-1.DIST-INFO/metadata", b"alias", "ambiguous METADATA"),
            ("cpu-2+cpu.dist-info/licenses/extra", b"foreign", "ambiguous METADATA"),
            ("h11-1.dist-info/licenses/nested/TERMS", b"", "Empty notice"),
            ("../escape", b"bad", "Unsafe"),
            ("h11/COM1  .md", b"bad", "Unsafe"),
            ("h11/__INIT__.py", b"alias", "duplicate ZIP"),
            ("h11/vendor", b"file and directory", "Ambiguous ZIP"),
            ("cpu/Core.dll", b"dll", "Ambiguous package file"),
            ("cpu/test.onnx", b"model", "Ambiguous package file"),
            ("sklearn/.libs/vcomp140.dll", b"dll", "Unexpected scikit-learn preload"),
            ("sklearn/_distributor_init.py", LOADER, "Unexpected scikit-learn preload"),
            ("boubou_voice.py", b"helper", "Ambiguous package file"),
        ):
            with self.subTest(name=name), patch.dict(self.files[PURE], {name: content}):
                self.write_wheels()
                self.reject(reason)

    def test_scikit_learn_must_own_the_preload_inputs(self):
        del self.files[SKLEARN]["sklearn/.libs/msvcp140.dll"]
        self.write_wheels()
        self.reject("Missing scikit-learn preload")

    def test_file_and_directory_aliases_across_wheels(self):
        for wheel, name in ((CPU, "H11"), (CPU, "H11/extra.py"), (PURE, "cpu/test.onnx/extra.py")):
            with self.subTest(name=name), patch.dict(self.files[wheel], {name: b"extra"}):
                self.write_wheels()
                path = self.site / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b"extra")
                self.reject("Ambiguous")
                path.unlink()

    def test_windows_aliases_at_the_package_roots(self):
        listing = Path.iterdir
        for alias in (self.root / "DEPS.ZIP", self.root / "lib", self.root / "Lib/Site-Packages"):
            def entries(path):
                yield from listing(path)
                if path == alias.parent:
                    yield alias

            with self.subTest(alias=alias), patch.object(Path, "iterdir", entries):
                self.reject("ambiguous package path")

    def test_missing_modern_text_and_ambiguous_legacy_text(self):
        self.files[SKLEARN]["scikit_learn-3.dist-info/licenses/LICENSE"] = TERMS
        self.write_wheels()
        self.reject("ambiguous License-File")
        del self.files[PURE]["h11-1.dist-info/licenses/nested/TERMS"]
        self.files[PURE]["h11-1.dist-info/nested/TERMS"] = TERMS
        self.write_wheels()
        self.reject("License-File.*h11")

    def test_changed_missing_or_unexpected_loose_files(self):
        for name, value, reason in (
            ("sklearn/_distributor_init.py", LOADER, "Changed"),
            ("sklearn/.libs/vcomp140.dll", b"old", "Unexpected"),
            ("cpu/core.DLL", b"bad", "Changed"),
            ("cpu/COPYING", None, "Missing"),
            ("h11-1.dist-info/METADATA", b"wrong", "Changed"),
            ("boubou_voice.py", b"stale", "Changed"),
            ("boubou_runner.py", None, "Missing"),
            ("h11/__init__.py", b"raise AssertionError", "Unexpected"),
            ("extra", b"", "Unexpected"),
        ):
            with self.subTest(name=name):
                path = self.site / name
                old = path.read_bytes() if path.exists() else None
                path.parent.mkdir(parents=True, exist_ok=True)
                replace(path, value)
                self.reject(reason)
                replace(path, old)

    def test_zip_bytes_and_members_are_checked_independently(self):
        self.deps.write_bytes(self.deps.read_bytes() + b"trailing")
        self.reject("SHA-256 mismatch: deps.zip")
        for changes, reason in (
            ({"h11/__init__.py": b"bad"}, "Changed"),
            ({"h11/__init__.py": None}, "Missing"),
            ({"h11/extra": b"x"}, "Unexpected"),
            ({"H11/__init__.py": b"x"}, "duplicate ZIP"),
        ):
            with self.subTest(changes=changes):
                with zipfile.ZipFile(self.deps, "w") as archive:
                    for name, content in (self.files[PURE] | changes).items():
                        if name.startswith(("h11/", "H11/")) and not name.endswith("/") and content is not None:
                            archive.writestr(name, content)
                build_runtime.DEPS_SHA256 = sha256(self.deps.read_bytes())
                self.reject(reason)

    def test_archive_replaced_after_hashing_does_not_publish(self):
        open_path = Path.open
        replacement = self.work / "replacement"
        for target in (self.deps, self.wheels / PURE):
            original = target.read_bytes()
            replacement.write_bytes(original + b"changed")

            @contextmanager
            def swap(path, *args, **kwargs):
                with open_path(path, *args, **kwargs) as stream:
                    yield stream
                if path == target:
                    replacement.replace(path)

            with self.subTest(target=target.name), patch.object(Path, "open", swap):
                self.reject("Archive changed")
            target.write_bytes(original)

    def test_reparse_point_and_interrupted_publication_leave_no_report(self):
        junction = (self.site / "cpu").lstat()
        with patch.object(inventory, "is_reparse_point", side_effect=lambda info: os.path.samestat(info, junction)):
            self.reject("Unexpected package entry: cpu")
        with patch("json.dump", side_effect=KeyboardInterrupt), self.assertRaises(KeyboardInterrupt):
            self.build()
        self.assertFalse(list(self.work.glob(".inventory-*")))
        for directory in (self.wheels, self.root, self.site):
            with self.assertRaises(ValueError):
                inventory.build(self.wheels, self.root, directory / "new")
            self.assertFalse((directory / "new").exists())
        self.output.mkdir()
        with self.assertRaises(FileExistsError):
            self.build()
        self.assertEqual(list(self.output.iterdir()), [])
