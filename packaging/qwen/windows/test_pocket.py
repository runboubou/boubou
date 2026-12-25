"""Exercise Pocket staging and preflight with tiny, local responses."""

import hashlib
import io
import os
import shutil
import stat
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import Mock, patch

import boubou_speech
import build_pocket
import pocket


class PocketTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.output = self.root / "tts"
        files = {
            name: (source, revision, len(name), hashlib.sha256(name.encode()).hexdigest())
            for name, (source, revision, _, _) in pocket.FILES.items()
        }
        self.enterContext(patch.dict(pocket.FILES, files))
        self.download = self.enterContext(patch("build_pocket.urlopen"))
        self.download.side_effect = lambda url, timeout: io.BytesIO(url.rsplit("/", 1)[1].encode())

    def test_only_the_public_files_after_relocation(self):
        build_pocket.build(self.output)
        moved = self.output.rename(self.root / "Moved 语音")
        pocket.verify(moved)
        self.assertEqual({p.name for p in moved.iterdir()},
                         {"model.safetensors", "tokenizer.json", *(f"{name}.safetensors" for name in pocket.VOICES)})
        self.assertEqual(self.download.call_count, len(pocket.FILES))
        for call in self.download.call_args_list:
            self.assertTrue(call.args[0].startswith("https://huggingface.co/kyutai/pocket-tts-without-voice-cloning/"))
        moved.rename(self.output)
        with self.assertRaises(FileExistsError):
            build_pocket.build(self.output)
        self.assertEqual(self.download.call_count, len(pocket.FILES))
        pocket.verify(self.output)

    def test_interrupted_or_bad_download_does_not_publish(self):
        for response, error in (
            (KeyboardInterrupt(), KeyboardInterrupt),
            (io.BytesIO(b""), ValueError),
            (io.BytesIO(b"x" * len("tokenizer.json")), ValueError),
        ):
            self.download.side_effect = [io.BytesIO(b"model.safetensors"), response,
                                         *(io.BytesIO(f"{name}.safetensors".encode()) for name in pocket.VOICES)]
            with self.subTest(response=response), self.assertRaises(error):
                build_pocket.build(self.output)
            self.assertEqual(list(self.root.iterdir()), [])

    def test_oversized_download_stops_after_one_extra_byte(self):
        response = io.BytesIO(b"x" * 1000)
        read = response.read
        self.download.side_effect = [response]
        with patch.object(response, "read", wraps=read) as requests, self.assertRaisesRegex(ValueError, "Oversized"):
            build_pocket.build(self.output)
        requests.assert_called_once_with(len("model.safetensors") + 1)
        self.assertEqual(list(self.root.iterdir()), [])

    def test_missing_truncated_or_changed_file_stops_before_pipeline_import(self):
        build_pocket.build(self.output)
        other = shutil.copytree(self.output, self.root / "cache")
        with (
            patch.dict(os.environ, HF_HOME=str(other), HF_HUB_CACHE=str(other)),
            patch("boubou_speech.check_data", side_effect=AssertionError("Reached pipeline preparation")),
        ):
            for name in pocket.FILES:
                path = self.output / name
                path.unlink()
                with self.subTest(name=name), self.assertRaisesRegex(FileNotFoundError, f"Pocket TTS.*{name}"):
                    boubou_speech.prepare(pocket_dir=self.output)
                for data, reason in ((b"", "size"), (b"x" * len(name), "SHA-256")):
                    path.write_bytes(data)
                    with self.subTest(name=name, reason=reason), self.assertRaisesRegex(ValueError, f"{reason}.*{name}"):
                        boubou_speech.prepare(pocket_dir=self.output)
                shutil.copyfile(other / name, path)

    def test_links_and_windows_reparse_points(self):
        build_pocket.build(self.output)
        lstat = Path.lstat
        for target in (self.output, self.output / "model.safetensors"):
            for mode, flags in ((stat.S_IFLNK, 0), (target.stat().st_mode, stat.FILE_ATTRIBUTE_REPARSE_POINT)):
                def metadata(path):
                    if path == target:
                        return SimpleNamespace(st_mode=mode, st_file_attributes=flags)
                    return lstat(path)

                with patch.object(Path, "lstat", metadata), self.assertRaisesRegex(ValueError, "Pocket TTS"):
                    pocket.verify(self.output)

    def test_rebinding_keeps_one_handler_and_only_the_latest_files(self):
        class Handler:
            def setup(self, should_listen, **kwargs):
                self.options, self.voice, self.voice_state = kwargs, kwargs["voice"], "state of alba"
                self.model = SimpleNamespace(get_state_for_audio_prompt=Mock(side_effect="state of {}".format))

            def _synthesize_input(self, tts_input):
                yield self.voice_state

        model, tokenizer = SimpleNamespace(), SimpleNamespace()
        modules = {
            "pocket_tts.models": SimpleNamespace(tts_model=model),
            "pocket_tts.modules": SimpleNamespace(text_conditioner=tokenizer),
            "speech_to_speech.TTS.pocket_tts_handler": SimpleNamespace(PocketTTSHandler=Handler),
        }
        build_pocket.build(self.output)
        with patch.dict(sys.modules, modules), patch.dict(os.environ, POCKET_TTS_SAVE_WEIGHTS="1"):
            original, synthesize = Handler.setup, Handler._synthesize_input
            pocket.install(pocket.verify(self.output))
            moved = self.output.rename(self.root / "Moved")
            pocket.install(pocket.verify(moved))
            self.assertIs(Handler.setup.__wrapped__, original)
            self.assertIs(Handler._synthesize_input.__wrapped__, synthesize)
            self.assertNotEqual(os.environ.get("POCKET_TTS_SAVE_WEIGHTS"), "1")
        handler = Handler()
        handler.setup(None, language="english")
        self.assertEqual(handler.options, dict(language="english_2026-10", device="cpu", voice="alba"))

        def speaker(output):
            audio = output and SimpleNamespace(output=output)
            config = SimpleNamespace(session=SimpleNamespace(audio=audio))
            return list(handler._synthesize_input(SimpleNamespace(runtime_config=config)))

        # Each session has its own settings. One that names no voice, or another one, gets the startup voice.
        for asked, name in (("eve", "eve"), (None, "alba"), ("eve", "eve"), ("other", "alba"), ("alba", "alba")):
            self.assertEqual(speaker(SimpleNamespace(voice=asked)), [f"state of {name}"])
        handler.model.get_state_for_audio_prompt.assert_called_once_with("eve")  # Later lines use it again.
        for name in pocket.VOICES:
            self.assertEqual(speaker(SimpleNamespace(voice=name)), [f"state of {name}"])
        self.assertEqual(speaker(None), ["state of alba"])
        self.assertEqual(list(handler._synthesize_input(SimpleNamespace(runtime_config=None))), ["state of alba"])
        for option in (dict(voice="other"), dict(voice="eve"), dict(device="cuda"), dict(language="french"), dict(model_name="other")):
            with self.assertRaises(ValueError):
                handler.setup(None, **option)
        self.assertIs(model.download_if_necessary, tokenizer.download_if_necessary)
        for name, (source, revision, _, _) in pocket.FILES.items():
            uri = f"hf://{pocket.REPO}/languages/{source}@{revision}"
            self.assertEqual(model.download_if_necessary(uri), moved / name)
            with self.assertRaises(ValueError):
                model.download_if_necessary(uri.replace("-without-voice-cloning", ""))
