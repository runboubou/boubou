"""Failure cases for staging. No downloads or model files are needed."""

import hashlib
import io
import tarfile
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import build_runtime


class RuntimeBuildTest(unittest.TestCase):
    def setUp(self):
        self.parent = Path(self.enterContext(TemporaryDirectory()))
        self.output = self.parent / "runtime"

    def test_bad_python_is_rejected_before_extraction(self):
        with (
            patch("build_runtime.urlopen", return_value=io.BytesIO(b"truncated")),
            patch("tarfile.open", side_effect=AssertionError),
            self.assertRaisesRegex(ValueError, "SHA-256"),
        ):
            build_runtime.build(self.output)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_interrupted_wheel_download_does_not_publish(self):
        python = io.BytesIO()
        with tarfile.open(fileobj=python, mode="w:gz") as archive:
            archive.addfile(tarfile.TarInfo("python/python.exe"))
        digest = hashlib.sha256(python.getvalue()).hexdigest()
        python.seek(0)
        with (
            patch("build_runtime.urlopen", return_value=python),
            patch.object(build_runtime, "PYTHON_SHA256", digest),
            patch("subprocess.run", side_effect=KeyboardInterrupt),
            self.assertRaises(KeyboardInterrupt),
        ):
            build_runtime.build(self.output)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_existing_stage_survives(self):
        self.output.mkdir()
        python = self.output / "python.exe"
        python.write_bytes(b"installed")
        with patch("build_runtime.urlopen", side_effect=AssertionError), self.assertRaises(FileExistsError):
            build_runtime.build(self.output)
        self.assertEqual(python.read_bytes(), b"installed")
