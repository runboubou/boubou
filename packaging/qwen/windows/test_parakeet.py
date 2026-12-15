"""Use a tiny NeMo archive and the tokenizer in the pinned nano-parakeet wheel."""

import hashlib
import io
import json
import tarfile
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import nano_parakeet
import torch
from safetensors.torch import load_file, save

import build_parakeet
import parakeet


class TinyParakeet(torch.nn.Module):
    def __init__(self):
        super().__init__()
        self.decoder = torch.nn.Module()
        self.decoder.embed = torch.nn.Embedding(2, 2)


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


if __name__ == "__main__":
    unittest.main()
