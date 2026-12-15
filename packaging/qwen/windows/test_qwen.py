"""Exercise Windows GGUF staging and offline verification with a tiny local file."""

import hashlib
import io
import os
import stat
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch

import build_qwen
import qwen


class QwenTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.source = self.root / "source.gguf"
        self.output = self.root / "model"
        self.data = b"GGUF fixture"
        self.source.write_bytes(self.data)
        self.enterContext(patch.multiple(qwen, SIZE=len(self.data), SHA256=hashlib.sha256(self.data).hexdigest()))
        self.enterContext(patch("socket.socket.connect", side_effect=AssertionError))

    def test_move_without_source_and_recheck_before_use(self):
        build_qwen.build(self.source, self.output)
        self.source.write_bytes(b"changed")
        self.source.unlink()
        moved = self.output.rename(self.root / "Moved 模型")
        model = moved / "qwen.gguf"
        self.assertEqual(list(moved.iterdir()), [model])
        self.assertEqual(qwen.verify(moved), model)
        self.assertEqual(model.read_bytes(), self.data)
        extra = moved / "llama-server.exe"
        extra.touch()
        with self.assertRaisesRegex(ValueError, "Unexpected"):
            qwen.verify(moved)
        extra.unlink()
        for data, error in ((self.data[:-1], "Size"), (self.data.upper(), "SHA-256")):
            model.write_bytes(data)
            with self.assertRaisesRegex(ValueError, error):
                qwen.verify(moved)
        model.unlink()
        with self.assertRaises(FileNotFoundError):
            qwen.verify(moved)

    def test_wrong_truncated_or_oversized_input_never_publishes(self):
        for data, error in ((self.data.upper(), "SHA-256"), (self.data[:-1], "Size"), (self.data + b"!", "Size")):
            self.source.write_bytes(data)
            with self.subTest(data=data), self.assertRaisesRegex(ValueError, error):
                build_qwen.build(self.source, self.output)
            self.assertEqual(list(self.root.iterdir()), [self.source])

    def open_source(self, stream):
        original = Path.open
        return patch.object(Path, "open", lambda path, mode: stream if path == self.source else original(path, mode))

    def test_size_changes_during_copy(self):
        with self.open_source(io.BytesIO(self.data[:-1])), self.assertRaisesRegex(ValueError, "Size"):
            build_qwen.build(self.source, self.output)
        self.assertEqual(list(self.root.iterdir()), [self.source])

        # A growing input must stop at the pinned size plus one byte.
        chunk = 1024**2
        with self.source.open("r+b") as source:
            source.truncate(chunk + len(self.data))
        stream = io.BytesIO(b"x" * chunk + self.data * 10)
        with (
            patch.object(qwen, "SIZE", chunk + len(self.data)),
            self.open_source(stream),
            patch.object(stream, "read", wraps=stream.read) as read,
            self.assertRaisesRegex(ValueError, "Oversized"),
        ):
            build_qwen.build(self.source, self.output)
        self.assertEqual([call.args for call in read.call_args_list], [(chunk,), (len(self.data) + 1,)])
        self.assertEqual(list(self.root.iterdir()), [self.source])

    def test_interruption_leaves_no_directory_and_allows_retry(self):
        alias = self.output / ".." / self.output.name
        for output in (self.output, alias, self.output / "tmp" / ".."):
            stream = io.BytesIO()
            with (
                self.subTest(output=output),
                self.open_source(stream),
                patch.object(stream, "read", side_effect=[b"partial", KeyboardInterrupt()]),
                self.assertRaises(KeyboardInterrupt),
            ):
                build_qwen.build(self.source, output)
            self.assertEqual(list(self.root.iterdir()), [self.source])
        build_qwen.build(self.source, alias)
        qwen.verify(self.output)

    def test_existing_directory_survives_even_if_created_during_build(self):
        with patch("qwen.verify", side_effect=lambda stage: self.output.mkdir()), self.assertRaises(FileExistsError):
            build_qwen.build(self.source, self.output)
        self.assertEqual(list(self.output.iterdir()), [])
        previous = self.output / "qwen.gguf"
        previous.write_bytes(b"previous")
        with self.assertRaises(FileExistsError):
            build_qwen.build(self.source, self.output)
        self.assertEqual(previous.read_bytes(), b"previous")

    @unittest.skipUnless(sys.platform == "linux", "Linux rename can replace an empty directory")
    def test_rename_preserves_a_directory_created_after_the_last_check(self):
        self.output.mkdir()
        # Both checks saw an absent destination before the other writer won.
        with patch("build_qwen.require_new"), self.assertRaises(FileExistsError):
            build_qwen.build(self.source, self.output)
        self.assertEqual(list(self.output.iterdir()), [])

    @unittest.skipUnless(os.name == "posix", "POSIX resolves symbolic links before ..")
    def test_parent_link_and_dangling_destination(self):
        nested = self.root / "nested"
        (nested / "child").mkdir(parents=True)
        shortcut = self.root / "shortcut"
        shortcut.symlink_to(nested / "child", target_is_directory=True)
        output = shortcut / ".." / "model"
        dangling = nested / "model"
        dangling.symlink_to(self.root / "missing", target_is_directory=True)
        hidden = nested / "absent" / ".." / "model" / "tmp" / ".."
        for path in (dangling, output, output / "tmp" / "..", hidden):
            with self.subTest(path=path), self.assertRaises(FileExistsError):
                build_qwen.build(self.source, path)
            self.assertTrue(dangling.is_symlink())
            self.assertFalse(dangling.exists())
        dangling.unlink()
        build_qwen.build(self.source, output)
        qwen.verify(nested / "model")
        self.assertFalse(self.output.exists())

    def test_links_and_windows_reparse_points(self):
        build_qwen.build(self.source, self.output)
        lstat = Path.lstat
        for target in (self.source, self.output, self.output / "qwen.gguf"):
            for mode, flags in ((stat.S_IFLNK, 0), (target.stat().st_mode, stat.FILE_ATTRIBUTE_REPARSE_POINT)):
                def metadata(path):
                    if path == target:
                        return SimpleNamespace(st_mode=mode, st_file_attributes=flags)
                    return lstat(path)

                with patch.object(Path, "lstat", metadata), self.assertRaises(ValueError):
                    if target == self.source:
                        build_qwen.build(self.source, self.root / "other")
                    else:
                        qwen.verify(self.output)
