"""Test Windows runtime staging without downloads or model files."""

import hashlib
import io
import os
import stat
import tarfile
import unittest
import zipfile
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch

import build_runtime
import check_runtime


class RuntimeBuildTest(unittest.TestCase):
    def setUp(self):
        self.parent = Path(self.enterContext(TemporaryDirectory()))
        self.output = self.parent / "runtime"
        self.model = self.parent / "mul_1.onnx"

    def mock_inputs(self, *, missing=None):
        python = io.BytesIO()
        with tarfile.open(fileobj=python, mode="w:gz") as archive:
            archive.addfile(tarfile.TarInfo("python/python.exe"))
            archive.addfile(tarfile.TarInfo("python/vcruntime140.dll"))
        redist = io.BytesIO()
        files = {}
        with zipfile.ZipFile(redist, "w") as archive:
            for name in build_runtime.REDIST:
                files[name] = hashlib.sha256(name.encode()).hexdigest()
                if name != missing:
                    folder = "OpenMP" if name == "vcomp140.dll" else "CRT"
                    archive.writestr(f"{build_runtime.REDIST_DIR}.{folder}/{name}", name)
            archive.writestr("debug_nonredist/vcruntime140d.dll", "debug")
        for package, key in ((python, "PYTHON_SHA256"), (redist, "REDIST_SHA256")):
            self.enterContext(patch.object(build_runtime, key, hashlib.sha256(package.getvalue()).hexdigest()))
            package.seek(0)
        self.enterContext(patch("build_runtime.urlopen", side_effect=[python, redist]))
        self.enterContext(patch.dict(build_runtime.REDIST, files))
        self.enterContext(patch.object(build_runtime, "ARCHIVES", {}))
        self.enterContext(patch("build_runtime.check_data"))

        # Expect the same bytes regardless of wheel order, timestamps or compression.
        self.packed = {"h11/__init__.py": b"", "openai/__init__.py": b"version = 1", "openai/py.typed": b""}
        deps = io.BytesIO()
        with zipfile.ZipFile(deps, "w") as archive:
            for name, data in self.packed.items():
                entry = zipfile.ZipInfo(name)
                entry.create_system = 3
                archive.writestr(entry, data)
        self.enterContext(patch.object(build_runtime, "DEPS_SHA256", hashlib.sha256(deps.getvalue()).hexdigest()))

        def wheels(command, check):
            folder = command[-1]
            folder.mkdir()
            with zipfile.ZipFile(folder / "openai-test.whl", "w", zipfile.ZIP_DEFLATED) as archive:
                archive.writestr("openai/py.typed", b"")
                archive.writestr("openai/__init__.py", self.packed["openai/__init__.py"])
                archive.writestr("openai-test.dist-info/METADATA", b"Version: 1")
                archive.writestr("openai-test.dist-info/licenses/LICENSE", b"notice")
            with zipfile.ZipFile(folder / "h11-test.whl", "w") as archive:
                archive.writestr("h11/__init__.py", b"")
            with zipfile.ZipFile(folder / "scikit_learn-test.whl", "w") as archive:
                loader = 'if True:\n    libs_path = op.join(op.dirname(__file__), ".libs")'
                archive.writestr("sklearn/_distributor_init.py", loader)
                archive.writestr("sklearn/example.pyd", "native")
                archive.writestr("sklearn/.libs/msvcp140.dll", "old")
                archive.writestr("sklearn/.libs/vcomp140.dll", "old")
            with zipfile.ZipFile(folder / "onnxruntime-test.whl", "w") as archive:
                archive.writestr("onnxruntime/datasets/mul_1.onnx", "test graph")
            with zipfile.ZipFile(folder / "torch-test.whl", "w") as archive:
                for name in ("torch/__init__.py", "torch/include/ATen/ATen.h", *build_runtime.NOTICE_HEADERS):
                    archive.writestr(name, name)

        self.enterContext(patch("subprocess.run", side_effect=wheels))

    def test_bad_python_is_rejected_before_extraction(self):
        with (
            patch("build_runtime.urlopen", return_value=io.BytesIO(b"truncated")),
            patch("tarfile.open", side_effect=AssertionError),
            self.assertRaisesRegex(ValueError, "SHA-256"),
        ):
            build_runtime.build(self.output)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_interrupted_wheel_download_does_not_publish(self):
        self.mock_inputs()
        with patch("subprocess.run", side_effect=KeyboardInterrupt), self.assertRaises(KeyboardInterrupt):
            build_runtime.build(self.output)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_relocated_private_zip(self):
        self.mock_inputs()
        build_runtime.build(self.output)
        root = self.output.rename(self.parent / "Moved 语音")
        self.assertEqual((root / "python311._pth").read_bytes(), b"Lib\nDLLs\ndeps.zip\nLib\\site-packages\n")
        with zipfile.ZipFile(root / "deps.zip") as archive:
            self.assertEqual(archive.namelist(), list(self.packed))
            for name, data in self.packed.items():
                self.assertEqual(archive.read(name), data)
        site = root / "Lib/site-packages"
        self.assertFalse((site / "openai").exists())
        self.assertFalse((site / "h11").exists())
        self.assertEqual((site / "sklearn/example.pyd").read_bytes(), b"native")
        self.assertEqual((site / "openai-test.dist-info/METADATA").read_bytes(), b"Version: 1")
        self.assertEqual((site / "openai-test.dist-info/licenses/LICENSE").read_bytes(), b"notice")

    def test_interrupted_zip_does_not_publish(self):
        self.mock_inputs()

        def interrupt(wheels, site, deps):
            deps.writestr("h11/__init__.py", b"")
            raise KeyboardInterrupt

        with patch("build_runtime.unpack_wheels", interrupt), self.assertRaises(KeyboardInterrupt):
            build_runtime.build(self.output, self.model)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_wrong_zip_digest_does_not_publish(self):
        self.mock_inputs()
        with patch("build_runtime.DEPS_SHA256", "bad"), self.assertRaisesRegex(ValueError, "SHA-256.*deps.zip"):
            build_runtime.build(self.output, self.model)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_check_rejects_damaged_or_missing_zip(self):
        self.mock_inputs()
        build_runtime.build(self.output)
        path = self.output / "deps.zip"
        check_runtime.check_dependencies(self.output)
        path.write_bytes(path.read_bytes().replace(b"version = 1", b"version = 0"))
        with self.assertRaisesRegex(ValueError, "SHA-256.*deps.zip"):
            check_runtime.check_dependencies(self.output)
        path.unlink()
        with self.assertRaises(FileNotFoundError):
            check_runtime.check_dependencies(self.output)

    def test_check_rejects_links_and_special_files_before_opening_the_zip(self):
        for mode, flags in ((stat.S_IFLNK, 0), (stat.S_IFIFO, 0), (stat.S_IFREG, stat.FILE_ATTRIBUTE_REPARSE_POINT)):
            info = SimpleNamespace(st_mode=mode, st_file_attributes=flags)
            with (
                self.subTest(mode=mode, flags=flags),
                patch.object(Path, "lstat", return_value=info),
                patch.object(Path, "open", side_effect=AssertionError("Opened a non-regular archive")),
                self.assertRaisesRegex(ValueError, "deps.zip"),
            ):
                check_runtime.check_dependencies(self.output)

    def test_only_app_local_release_dlls(self):
        self.mock_inputs()
        build_runtime.build(self.output)
        names = {"msvcp140.dll", "msvcp140_1.dll", "vcomp140.dll", "vcruntime140.dll", "vcruntime140_1.dll"}
        self.assertEqual(set(self.output.rglob("*.dll")), {self.output / name for name in names})
        for name in names:
            self.assertEqual((self.output / name).read_bytes(), name.encode())
        self.assertEqual(list(self.parent.iterdir()), [self.output])

    def test_bad_redist_download_is_rejected(self):
        self.mock_inputs()
        with patch("build_runtime.REDIST_SHA256", "bad"), self.assertRaisesRegex(ValueError, "SHA-256.*Microsoft"):
            build_runtime.build(self.output)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_missing_dll_does_not_publish(self):
        self.mock_inputs(missing="msvcp140_1.dll")
        with self.assertRaisesRegex(KeyError, "msvcp140_1.dll"):
            build_runtime.build(self.output)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_damaged_staged_dll_does_not_publish(self):
        self.mock_inputs()
        stage = build_runtime.stage_crt

        def damage(root):
            stage(root)
            (root / "msvcp140_1.dll").write_bytes(b"partial")

        with patch("build_runtime.stage_crt", damage), self.assertRaisesRegex(ValueError, "SHA-256.*msvcp140_1.dll"):
            build_runtime.build(self.output)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_graph_stays_outside_the_runtime(self):
        self.mock_inputs()
        build_runtime.build(self.output, self.model)
        self.assertFalse(list(self.output.rglob("*.onnx")))
        self.assertEqual(self.model.read_bytes(), b"test graph")

    def test_downloads_stay_for_the_inventory(self):
        self.mock_inputs()
        build_runtime.build(self.output, downloads=self.parent / "kept")
        self.assertEqual({path.relative_to(self.parent).as_posix() for path in self.parent.glob("kept/*/*")}, {
            "kept/sources/python.tar.gz", "kept/sources/redist.vsix",
            *(f"kept/wheels/{name}-test.whl" for name in ("h11", "onnxruntime", "openai", "scikit_learn", "torch"))})
        self.assertEqual({path.name for path in self.parent.iterdir()}, {"kept", self.output.name})

    def test_torch_headers_stay_out_except_those_with_licenses(self):
        self.mock_inputs()
        build_runtime.build(self.output)
        site = self.output / "Lib/site-packages"
        self.assertEqual({path.relative_to(site).as_posix() for path in site.glob("torch/**/*") if path.is_file()},
                         {"torch/__init__.py", *build_runtime.NOTICE_HEADERS})

    def test_staged_runner_and_shared_voice_helper(self):
        self.mock_inputs()
        build_runtime.build(self.output)
        site = self.output / "Lib/site-packages"
        self.assertEqual((site / "boubou_runner.py").read_bytes(),
                         (build_runtime.HERE / "boubou_runner.py").read_bytes())
        self.assertEqual((site / "boubou_voice.py").read_bytes(),
                         (Path(__file__).resolve().parents[1] / "voice.py").read_bytes())
        self.assertEqual((site / "boubou_pocket_api.py").read_bytes(),
                         (Path(__file__).resolve().parents[1] / "pocket_speech.py").read_bytes())

    def test_interrupted_publication_cleans_up_both_outputs(self):
        self.mock_inputs()
        with patch.object(Path, "rename", side_effect=KeyboardInterrupt), self.assertRaises(KeyboardInterrupt):
            build_runtime.build(self.output, self.model)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_graph_cannot_collide_with_the_runtime_or_an_existing_file(self):
        self.model.write_bytes(b"previous")
        with patch("build_runtime.urlopen", side_effect=AssertionError):
            with self.assertRaises(FileExistsError):
                build_runtime.build(self.output, self.model)
            for output, graph in (
                (self.output, self.output),
                (self.output, self.output / "model.onnx"),
                (self.output / "runner", self.output),
                (self.output / ".." / "runner", self.output),
            ):
                with self.assertRaises(ValueError):
                    build_runtime.build(output, graph)
        self.assertEqual(self.model.read_bytes(), b"previous")
        self.assertEqual(list(self.parent.iterdir()), [self.model])

    def test_loaded_libraries_must_come_from_beside_python(self):
        local = {self.output / name for name in build_runtime.REDIST}
        other = self.parent / "msvcp140_1.dll"
        missing = local - {self.output / other.name}
        with patch("check_runtime.loaded_modules", return_value=local):
            check_runtime.check_loaded_redist(self.output)
        for modules in (missing, missing | {other}, local | {other}):
            with patch("check_runtime.loaded_modules", return_value=modules), self.assertRaises(AssertionError):
                check_runtime.check_loaded_redist(self.output)

    def test_existing_stage_survives(self):
        self.output.mkdir()
        python = self.output / "python.exe"
        python.write_bytes(b"installed")
        with patch("build_runtime.urlopen", side_effect=AssertionError), self.assertRaises(FileExistsError):
            build_runtime.build(self.output)
        self.assertEqual(python.read_bytes(), b"installed")

    def test_nltk_rejects_a_junction_before_listing_it(self):
        junction = self.output / "taggers/averaged_perceptron_tagger_eng/english"
        junction.mkdir(parents=True)
        lstat = Path.lstat

        def metadata(path):
            if path == junction:
                return SimpleNamespace(st_mode=stat.S_IFDIR, st_file_attributes=stat.FILE_ATTRIBUTE_REPARSE_POINT)
            return lstat(path)

        with (
            patch.object(Path, "lstat", metadata),
            patch("os.scandir", wraps=os.scandir) as scan,
            patch("os.listdir", wraps=os.listdir) as listing,
            self.assertRaisesRegex(ValueError, "Invalid NLTK"),
        ):
            build_runtime.check_data(self.output)
        for call in scan.call_args_list + listing.call_args_list:
            self.assertNotEqual(Path(call.args[0]), junction)
