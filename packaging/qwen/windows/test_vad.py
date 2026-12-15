"""Exercise Windows speech detection with two tiny files and no downloads."""

import hashlib
import io
import stat
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch

import build_vad
import vad


class VadTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.output = self.root / "vad"
        self.enterContext(patch.dict(vad.FILES, {
            name: (len(name), hashlib.sha256(name.encode()).hexdigest()) for name in vad.FILES
        }))
        self.download = self.enterContext(patch("build_vad.urlopen"))
        self.download.side_effect = [io.BytesIO(name.encode()) for name in vad.FILES]

    def test_move_both_files_and_refuse_overwrite(self):
        build_vad.build(self.output)
        with self.assertRaises(FileExistsError):
            build_vad.build(self.output)
        self.assertEqual(self.download.call_count, 2)
        moved = self.output.rename(self.root / "Moved 语音")
        self.assertEqual({path.name for path in moved.iterdir()}, {"silero.jit", "smart-turn.onnx"})
        self.assertEqual(vad.verify(moved), (b"silero.jit", moved / "smart-turn.onnx"))

    def test_failed_second_download_leaves_no_stage(self):
        for response, error in (
            (KeyboardInterrupt(), KeyboardInterrupt),
            (io.BytesIO(b""), ValueError),
            (io.BytesIO(b"smart-turn.onnx!"), ValueError),
            (io.BytesIO(b"smart-turn.onnX"), ValueError),
        ):
            self.download.side_effect = [io.BytesIO(b"silero.jit"), response]
            with self.subTest(response=response), self.assertRaises(error):
                build_vad.build(self.output)
            self.assertEqual(list(self.root.iterdir()), [])

    def test_links_and_windows_reparse_points(self):
        build_vad.build(self.output)
        lstat = Path.lstat
        for target in (self.output, *self.output.iterdir()):
            for mode, flags in ((stat.S_IFLNK, 0), (target.stat().st_mode, stat.FILE_ATTRIBUTE_REPARSE_POINT)):
                def metadata(path):
                    if path == target:
                        return SimpleNamespace(st_mode=mode, st_file_attributes=flags)
                    return lstat(path)

                with patch.object(Path, "lstat", metadata), self.assertRaisesRegex(ValueError, "VAD"):
                    vad.verify(self.output)
