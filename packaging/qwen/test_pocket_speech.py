"""Exercise the isolated Pocket loader without importing the real SDK."""

import os
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from types import ModuleType, SimpleNamespace
from unittest.mock import patch

import pocket_speech as pocket


class PocketSpeechLoader(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory())) / "qwen"
        self.root.mkdir()
        self.paths = [pocket.relative_path(uri).as_posix() for uri in (pocket.WEIGHTS, pocket.ALBA, pocket.TOKENIZER)]
        for path in self.paths:
            file = self.root / path
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_bytes(b"Rust-verified fixture")
        self.calls = []
        self.state = object()
        self.model = SimpleNamespace(sample_rate=24000, has_voice_cloning=False)
        self.model.to = lambda device: self.calls.append(("device", device))
        self.model.get_state_for_audio_prompt = self.voice_state
        tts = ModuleType("pocket_tts.models.tts_model")
        text = ModuleType("pocket_tts.modules.text_conditioner")
        def default_resolver(uri):
            self.fail("default SDK resolver was called")
        tts.download_if_necessary = text.download_if_necessary = default_resolver
        self.tts, self.text = tts, text
        sdk = ModuleType("pocket_tts")
        sdk.TTSModel = SimpleNamespace(load_model=self.load_model)
        models = ModuleType("pocket_tts.models")
        models.tts_model = tts
        modules = ModuleType("pocket_tts.modules")
        modules.text_conditioner = text
        self.enterContext(patch.dict(sys.modules, {
            "pocket_tts": sdk,
            "pocket_tts.models": models,
            "pocket_tts.models.tts_model": tts,
            "pocket_tts.modules": modules,
            "pocket_tts.modules.text_conditioner": text,
        }))
        self.enterContext(patch.dict(os.environ, {"POCKET_TTS_SAVE_WEIGHTS": "1"}))

    def load_model(self, *, language):
        self.calls.append(("language", language))
        self.calls.append(("tokenizer", self.text.download_if_necessary(pocket.TOKENIZER)))
        gated = f"hf://kyutai/pocket-tts/languages/{pocket.LANGUAGE}/model.safetensors@db04f0e653473e5c7333c69686ac92b7460b0c1d"
        with self.assertRaises(ValueError):
            self.tts.download_if_necessary(gated)
        self.calls.append(("weights", self.tts.download_if_necessary(pocket.WEIGHTS)))
        return self.model

    def voice_state(self, path):
        self.calls.append(("voice", path))
        return self.state

    def test_only_exact_resources_and_cpu_alba_are_loaded(self):
        model, state = pocket.load(self.root, self.paths)
        self.assertIs(model, self.model)
        self.assertIs(state, self.state)
        self.assertEqual(self.calls, [
            ("language", pocket.LANGUAGE),
            ("tokenizer", self.root / pocket.relative_path(pocket.TOKENIZER)),
            ("weights", self.root / pocket.relative_path(pocket.WEIGHTS)),
            ("device", "cpu"),
            ("voice", self.root / pocket.relative_path(pocket.ALBA)),
        ])
        self.assertEqual(os.environ["HF_HUB_OFFLINE"], "1")
        self.assertEqual(os.environ["HF_HUB_DISABLE_TELEMETRY"], "1")
        self.assertNotIn("POCKET_TTS_SAVE_WEIGHTS", os.environ)
        for resolver in (self.tts.download_if_necessary, self.text.download_if_necessary):
            for uri in (pocket.WEIGHTS, pocket.ALBA, pocket.TOKENIZER):
                self.assertEqual(resolver(uri), self.root / pocket.relative_path(uri))
            with self.assertRaises(ValueError):
                resolver("hf://example.invalid/anything")

    def test_wrong_duplicate_absolute_and_traversal_paths_rejected_before_loading(self):
        invalid = [self.paths[:2], self.paths + [self.paths[0]],
                   [self.paths[0], self.paths[0], self.paths[2]],
                   ["/" + self.paths[0], *self.paths[1:]],
                   ["../" + self.paths[0], *self.paths[1:]],
                   [self.paths[0].replace("hub/", "hub/../hub/"), *self.paths[1:]]]
        for paths in invalid:
            with self.subTest(paths=paths), self.assertRaises(ValueError):
                pocket.load(self.root, paths)
            self.assertEqual(self.calls, [])

    def test_symlinked_file_directory_and_root_rejected(self):
        file = self.root / self.paths[0]
        saved = file.with_name("saved")
        file.rename(saved)
        file.symlink_to(saved)
        with self.assertRaises(ValueError):
            pocket.load(self.root, self.paths)
        file.unlink()
        saved.rename(file)
        hub = self.root / "hub"
        saved_hub = self.root / "saved-hub"
        hub.rename(saved_hub)
        hub.symlink_to(saved_hub, target_is_directory=True)
        with self.assertRaises(ValueError):
            pocket.load(self.root, self.paths)
        hub.unlink()
        saved_hub.rename(hub)
        alias = self.root.parent / "alias"
        alias.symlink_to(self.root, target_is_directory=True)
        with self.assertRaises(ValueError):
            pocket.load(alias, self.paths)
        self.assertEqual(self.calls, [])

    def test_non_regular_file_is_rejected_without_opening_it(self):
        file = self.root / self.paths[0]
        file.unlink()
        os.mkfifo(file)
        with self.assertRaises(ValueError):
            pocket.load(self.root, self.paths)
        self.assertEqual(self.calls, [])

    def test_missing_file_is_rejected_before_loading(self):
        (self.root / self.paths[1]).unlink()
        with self.assertRaises(FileNotFoundError):
            pocket.load(self.root, self.paths)
        self.assertEqual(self.calls, [])

    def test_rejects_wrong_sample_rate_or_cloning_model_before_state(self):
        for rate, cloning in [(16000, False), (24000, True)]:
            with self.subTest(rate=rate, cloning=cloning):
                self.calls.clear()
                self.model.sample_rate = rate
                self.model.has_voice_cloning = cloning
                with self.assertRaises(ValueError):
                    pocket.load(self.root, self.paths)
                self.assertFalse(any(call[0] == "voice" for call in self.calls))


if __name__ == "__main__":
    unittest.main()
