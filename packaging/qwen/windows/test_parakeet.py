"""Use a tiny NeMo archive and the tokenizer in the pinned nano-parakeet wheel."""

import hashlib
import io
import json
import os
import stat
import tarfile
import unittest
from pathlib import Path
from queue import Queue
from tempfile import TemporaryDirectory
from threading import Event
from unittest.mock import patch

import nano_parakeet
import numpy as np
import torch
from nano_parakeet.model import RelPositionalEncoding
from safetensors.torch import load_file, save
from speech_to_speech.STT import parakeet_tdt_handler

import build_parakeet
import parakeet


class TinyParakeet(torch.nn.Module):
    def __init__(self):
        super().__init__()
        self.decoder = torch.nn.Module()
        self.decoder.embed = torch.nn.Embedding(2, 2)
        self.encoder = torch.nn.Module()
        self.encoder.pos_enc = RelPositionalEncoding(2)

    def warmup(self):
        self.warmed = True

    def transcribe(self, audio):
        return self.sp.decode(self.sp.encode("sample"))


class ParakeetTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.source = self.root / "source.nemo"
        self.output = self.root / "model"
        self.weight = torch.arange(4, dtype=torch.float32).reshape(2, 2)
        checkpoint = io.BytesIO()
        torch.save({"decoder.prediction.embed.weight": self.weight}, checkpoint)
        with tarfile.open(self.source, "w") as archive:
            member = tarfile.TarInfo("./model_weights.ckpt")
            member.size = checkpoint.tell()
            checkpoint.seek(0)
            archive.addfile(member, checkpoint)
        digest = hashlib.sha256(self.source.read_bytes()).hexdigest()
        self.enterContext(patch.object(parakeet, "SOURCE_SHA256", digest))
        self.enterContext(patch.object(nano_parakeet, "ParakeetTDT", TinyParakeet))
        converted = save({"decoder.embed.weight": self.weight})
        self.enterContext(patch.dict(parakeet.SHA256, {"model.safetensors": hashlib.sha256(converted).hexdigest()}))

    def test_repeatable_build(self):
        other = self.root / "second"
        build_parakeet.build(self.source, self.output)
        build_parakeet.build(self.source, other)
        state = load_file(self.output / "model.safetensors")
        torch.testing.assert_close(state["decoder.embed.weight"], self.weight)
        manifest = json.loads((self.output / "manifest.json").read_bytes())
        self.assertEqual(manifest["source_sha256"], parakeet.SOURCE_SHA256)
        self.assertEqual(set(manifest["files"]), {"model.safetensors", "tokenizer.model"})
        for name, record in manifest["files"].items():
            data = (self.output / name).read_bytes()
            self.assertEqual(record, {"size": len(data), "sha256": hashlib.sha256(data).hexdigest()})
            self.assertEqual(data, (other / name).read_bytes())
        self.assertEqual((self.output / "manifest.json").read_bytes(), (other / "manifest.json").read_bytes())

    def test_bad_source_is_rejected_before_opening_archive(self):
        with self.source.open("r+b") as stream:
            stream.write(b"x")
        with patch("tarfile.open", side_effect=AssertionError), self.assertRaisesRegex(ValueError, "SHA-256"):
            build_parakeet.build(self.source, self.output)
        self.assertFalse(self.output.exists())

    def test_failed_or_interrupted_write_never_publishes(self):
        for error in (OSError("disk full"), KeyboardInterrupt()):
            def fail(state, path):
                path.write_bytes(b"partial")
                raise error

            with patch("safetensors.torch.save_file", fail), self.assertRaises(type(error)):
                build_parakeet.build(self.source, self.output)
            self.assertEqual(list(self.root.iterdir()), [self.source])

    def test_existing_build_survives(self):
        self.output.mkdir()
        previous = self.output / "model.safetensors"
        previous.write_bytes(b"previous")
        with self.assertRaises(FileExistsError):
            build_parakeet.build(self.source, self.output)
        self.assertEqual(previous.read_bytes(), b"previous")

    def test_incomplete_output_is_rejected_before_publication(self):
        def truncate(state, path):
            path.write_bytes(b"partial")

        with patch("safetensors.torch.save_file", truncate), self.assertRaisesRegex(ValueError, "model.safetensors"):
            build_parakeet.build(self.source, self.output)
        self.assertEqual(list(self.root.iterdir()), [self.source])

    def test_handler_loads_relocated_files_offline(self):
        build_parakeet.build(self.source, self.output)
        self.source.unlink()
        moved = self.output.rename(self.root / "Moved runner")
        cache = self.root / "empty"
        cache.mkdir()
        with (
            patch.dict(os.environ, HF_HOME=str(cache), HF_HUB_CACHE=str(cache)),
            patch.object(parakeet_tdt_handler, "warm_language_detector", return_value=None),
            patch.object(nano_parakeet, "from_pretrained"),
            patch.object(nano_parakeet, "hf_hub_download", side_effect=AssertionError),
            patch("socket.socket.connect", side_effect=AssertionError),
            patch("tempfile.mkdtemp", side_effect=AssertionError),
            patch("torch.load", side_effect=AssertionError),
        ):
            parakeet.install(moved)
            handler = parakeet_tdt_handler.ParakeetTDTSTTHandler(
                Event(), Queue(), Queue(), setup_kwargs={"device": "cpu"}
            )
            self.assertEqual(handler._process_nano_parakeet(np.zeros(16000, np.float32)), "sample")
            model = handler.model
            self.assertTrue(model.warmed)
            self.assertFalse(model.training)
            torch.testing.assert_close(model.decoder.embed.weight, self.weight)
            torch.testing.assert_close(model.encoder.pos_enc.pe, RelPositionalEncoding(2).pe)
            self.assertEqual(list(cache.iterdir()), [])
            with self.assertRaises(ValueError):
                nano_parakeet.from_pretrained("another/model", device="cpu")
            with self.assertRaises(ValueError):
                nano_parakeet.from_pretrained(parakeet.MODEL, device="cuda")
            handler.cleanup()

    def test_missing_and_damaged_files(self):
        build_parakeet.build(self.source, self.output)
        for name in ("manifest.json", "model.safetensors", "tokenizer.model"):
            path = self.output / name
            data = path.read_bytes()
            path.unlink()
            with self.subTest(name=name), self.assertRaises(FileNotFoundError):
                parakeet.load_model(self.output)
            path.write_bytes(b"{}")
            with self.subTest(name=name), self.assertRaises(ValueError):
                parakeet.load_model(self.output)
            path.write_bytes(data)

    def test_rejects_symlink(self):
        build_parakeet.build(self.source, self.output)
        path = self.output / "model.safetensors"
        real = path.rename(self.root / path.name)
        try:
            path.symlink_to(real)
        except OSError:
            self.skipTest("Could not create the symlink fixture")
        try:
            path.lstat()  # Wine can report success without creating the link.
        except FileNotFoundError:
            self.skipTest("The filesystem did not create the symlink")
        with self.assertRaisesRegex(ValueError, "regular"):
            parakeet.load_model(self.output)

    def test_rejects_windows_reparse_points(self):
        with patch.object(Path, "lstat") as lstat:
            lstat.return_value.st_file_attributes = stat.FILE_ATTRIBUTE_REPARSE_POINT | stat.FILE_ATTRIBUTE_DIRECTORY
            lstat.return_value.st_mode = stat.S_IFDIR
            with self.assertRaisesRegex(ValueError, "directory"):
                parakeet.load_model(self.output)
            lstat.return_value.st_file_attributes = stat.FILE_ATTRIBUTE_REPARSE_POINT
            lstat.return_value.st_mode = stat.S_IFREG
            with self.assertRaisesRegex(ValueError, "regular"):
                parakeet.regular_file(self.output / "model.safetensors")

    def test_weight_layout_and_storage(self):
        name = "decoder.embed.weight"
        model = parakeet.bind_weights({name: self.weight})
        self.assertEqual(model.decoder.embed.weight.data_ptr(), self.weight.data_ptr())
        for state in ({}, {"other": self.weight}, {name: self.weight[0]}, {name: self.weight.half()}):
            with self.assertRaises(ValueError):
                parakeet.bind_weights(state)


if __name__ == "__main__":
    unittest.main()
