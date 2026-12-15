"""Exercise Windows speech detection with two tiny files and no downloads."""

import hashlib
import io
import os
import shutil
import stat
import unittest
from pathlib import Path
from queue import Queue
from tempfile import TemporaryDirectory
from threading import Event
from types import SimpleNamespace
from unittest.mock import ANY, patch

import boubou_speech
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

    def test_bad_inputs_stop_before_pipeline_preparation(self):
        build_vad.build(self.output)
        cache = shutil.copytree(self.output, self.root / "cache")
        with (
            patch.dict(os.environ, TORCH_HOME=str(cache), HF_HUB_CACHE=str(cache)),
            patch("boubou_speech.check_data", side_effect=AssertionError),
        ):
            for name in vad.FILES:
                path = self.output / name
                path.unlink()
                with self.assertRaisesRegex(FileNotFoundError, name):
                    boubou_speech.prepare(vad_dir=self.output)
                for data, reason in ((b"", "size"), (b"x" * len(name), "SHA-256")):
                    path.write_bytes(data)
                    with self.assertRaisesRegex(ValueError, f"{reason}.*{name}"):
                        boubou_speech.prepare(vad_dir=self.output)
                path.write_bytes(name.encode())

    def test_only_the_relocated_files_reach_the_handler(self):
        import torch
        from speech_to_speech.pipeline.speculative_turns import SpeculativeTurnTracker
        from speech_to_speech.VAD.vad_handler import VADHandler

        def create(**options):
            return VADHandler(Event(), Queue(), Queue(), setup_args=(Event(), SpeculativeTurnTracker(), 0.7),
                              setup_kwargs=options)

        build_vad.build(self.output)
        original = VADHandler.setup
        with (
            patch.dict(os.environ, ORT_DISABLE_TELEMETRY="0"),
            patch.object(VADHandler, "setup", original),
            patch.object(torch.hub, "load", side_effect=AssertionError) as hub,
            patch.object(torch.jit, "load") as jit,
            patch("speech_to_speech.VAD.smart_turn.SmartTurnAnalyzer") as analyzer,
        ):
            vad.install(*vad.verify(self.output))
            self.assertEqual(os.environ["ORT_DISABLE_TELEMETRY"], "1")
            moved = self.output.rename(self.root / "Moved 语音")
            with patch("onnxruntime.disable_telemetry_events") as disable:
                vad.install(*vad.verify(moved))
                disable.assert_called_once_with()
            self.assertIs(VADHandler.setup.__wrapped__, original)
            for options in (dict(vad="firered"), dict(smart_turn=False), dict(smart_turn_model_path="other")):
                with self.assertRaises(ValueError):
                    create(**options)
            handler = create()
            # A later handler must not load a changed graph or reuse an incomplete installation.
            for name in vad.FILES:
                path = moved / name
                path.unlink()
                with self.subTest(missing=name), self.assertRaises(FileNotFoundError):
                    create()
                path.write_bytes(b"x" * len(name))
                with self.subTest(changed=name), self.assertRaisesRegex(ValueError, "SHA-256"):
                    create()
                path.write_bytes(name.encode())
            self.assertEqual(handler.iterator.threshold, 0.7)
            self.assertIs(torch.hub.load, hub)
            hub.assert_not_called()
            analyzer.assert_called_once_with(model_path=str(moved / vad.SMART_TURN), threshold=0.5, cpu_count=1)
            jit.assert_called_once_with(ANY, map_location="cpu")
            self.assertEqual(jit.call_args.args[0].read(), b"silero.jit")
            self.assertIs(handler.iterator.model, jit.return_value.eval.return_value)
