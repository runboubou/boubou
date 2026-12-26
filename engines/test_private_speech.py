"""Exercise the private worker that reads one shared voice, with a fake Qwen3-TTS model."""

import hashlib
import importlib.util
import io
import json
import os
import struct
import sys
import unittest
import wave
from pathlib import Path
from tempfile import TemporaryDirectory
from types import ModuleType, SimpleNamespace
from unittest.mock import Mock, patch

import numpy as np
from fastapi.testclient import TestClient

spec = importlib.util.spec_from_file_location("mac", Path(__file__).with_name("mac.py"))
mac = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mac)

KEY = b"a" * 64
ID = "shared-0123456789abcdef"
WORDS = "Private reference words."


class Model:
    """Qwen3-TTS Base as MLX Audio loads it, with what it keeps of a recording."""

    sample_rate = 24000

    def __init__(self, parts=((), (0.5, -2.0), (1.0,)), error=None):
        self.parts, self.error, self.readings, self.reset = parts, error, [], False
        self._icl_cache = {"recording": "codes"}
        encoder = SimpleNamespace(encoder_cache="heard", encoder_transformer=SimpleNamespace(make_cache=lambda: "fresh"))
        self.speech_tokenizer = SimpleNamespace(
            encoder_model=encoder, decoder=SimpleNamespace(reset_streaming_state=lambda: setattr(self, "reset", True)))

    def generate(self, **options):
        self.readings.append(dict(options, recording=Path(options["ref_audio"]).read_bytes()))
        if self.error:
            raise self.error
        for samples in self.parts:
            yield SimpleNamespace(audio=np.array(samples, dtype=np.float32))

    def forgot(self):
        return (self._icl_cache == {} and self.reset
                and self.speech_tokenizer.encoder_model.encoder_cache == "fresh")


class SharedVoice(unittest.TestCase):
    def setUp(self):
        self.folder = Path(self.enterContext(TemporaryDirectory()))
        self.work = self.folder / "work"
        self.work.mkdir()
        self.recording = self.folder / "grandmother.wav"
        self.recording.write_bytes(b"RIFF private recording")
        self.words = self.folder / "grandmother.json"
        self.words.write_text(json.dumps({"text": WORDS, "language": "en"}))
        self.pinned = {"id": ID, "code": "en", "language": "english",
                       "files": [self.entry(self.recording), self.entry(self.words)]}
        mlx = ModuleType("mlx")
        mlx.core = SimpleNamespace(clear_cache=Mock())
        self.enterContext(patch.dict(sys.modules, {"mlx": mlx, "mlx.core": mlx.core}))

    @staticmethod
    def entry(path):
        now = os.lstat(path)
        return {"path": str(path), "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
                "version": [now.st_ino, now.st_size, *divmod(now.st_mtime_ns, 10**9), *divmod(now.st_ctime_ns, 10**9)]}

    def client(self, model):
        self.shared = mac.voice.Shared(self.pinned, self.work)
        app = mac.shared_voice_app(KEY, model, self.shared)
        return self.enterContext(TestClient(app, headers={"boubou-runner-key": KEY.decode()}))

    def speak(self, client, voice=ID, sharing="live", **fields):
        headers = {"boubou-shared-voice": sharing} if sharing else {}
        return client.post("/v1/audio/speech", json={"input": "Hello there.", "voice": voice, **fields},
                           headers=headers)

    def assert_private(self, response):
        for secret in (WORDS, self.recording.name, str(self.folder), "private recording"):
            self.assertNotIn(secret, response.text)

    def assert_forgotten(self, model):
        self.assertTrue(model.forgot())
        self.assertFalse(self.shared.copy.exists())
        self.assertTrue(self.shared.gone)
        self.assertFalse(self.shared.kept)

    def test_reads_the_shared_voice_once_as_24_khz_audio(self):
        samples = struct.pack("<3h", 16383, -32767, 32767)
        for stream, response_format in ((False, "wav"), (True, "pcm")):
            with self.subTest(stream=stream):
                model = Model()
                client = self.client(model)
                response = self.speak(client, stream=stream, response_format=response_format)
                self.assertEqual(response.status_code, 200)
                self.assertEqual(response.headers["boubou-voice"], ID)
                if stream:
                    self.assertEqual(response.content, samples)
                else:
                    with wave.open(io.BytesIO(response.content)) as audio:
                        self.assertEqual((audio.getframerate(), audio.getnchannels(), audio.getsampwidth()),
                                         (24000, 1, 2))
                        self.assertEqual(audio.readframes(audio.getnframes()), samples)
                (reading,) = model.readings
                # The model reads a private copy of the checked bytes, never the library's own file.
                self.assertNotEqual(reading["ref_audio"], str(self.recording))
                self.assertEqual((reading["text"], reading["ref_text"], reading["lang_code"], reading["recording"]),
                                 ("Hello there.", WORDS, "english", self.recording.read_bytes()))
                self.assert_forgotten(model)
                self.assertEqual(client.get("/private/idle").status_code, 204)
                again = self.speak(client)
                self.assertEqual((again.status_code, again.json()["error"]["code"]), (409, "voice_unavailable"))
                self.assertEqual(len(model.readings), 1)

    def test_refuses_any_other_request_without_opening_the_voice(self):
        model = Model()
        client = self.client(model)
        stranger = self.enterContext(TestClient(client.app))
        refused = [
            (stranger.post("/v1/audio/speech", json={"input": "Hi.", "voice": ID},
                           headers={"boubou-shared-voice": "live"}), 403, None),
            # Boubou's readiness probe.
            (client.post("/v1/audio/speech", content=b"", headers={"content-type": "application/octet-stream"}),
             415, "unsupported_media_type"),
            (self.speak(client, sharing=None), 409, "voice_unavailable"),
            (self.speak(client, voice="default"), 409, "voice_unavailable"),
            (self.speak(client, voice="vivian"), 409, "voice_unavailable"),
            (self.speak(client, voice="vivian", strict_voice=True), 400, "voice_not_found"),
            (self.speak(client, voice=ID.upper(), sharing=None), 409, "voice_unavailable"),
        ]
        for response, status, code in refused:
            with self.subTest(status=status, code=code):
                self.assertEqual(response.status_code, status)
                if code:
                    self.assertEqual(response.json()["error"]["code"], code)
                self.assert_private(response)
        self.assertEqual(model.readings, [])
        self.assertFalse(self.shared.copy.exists())
        self.assertFalse(self.shared.kept)

    def test_a_failed_reading_names_nothing_and_forgets_the_voice(self):
        model = Model(error=RuntimeError(f"cannot read {self.recording} saying {WORDS}"))
        client = self.client(model)
        response = self.speak(client)
        self.assertEqual((response.status_code, response.json()["error"]["code"]), (500, "inference_failed"))
        self.assert_private(response)
        self.assert_forgotten(model)
        self.assertEqual(self.speak(client).status_code, 409)

        model = Model(parts=((float("nan"),),))
        response = self.speak(self.client(model))
        self.assertEqual(response.status_code, 500)
        self.assert_forgotten(model)

    def test_a_changed_file_is_never_read(self):
        self.words.write_text(json.dumps({"text": "Someone else's words.", "language": "en"}))
        model = Model()
        response = self.speak(self.client(model))
        self.assertEqual((response.status_code, response.json()["error"]["code"]), (409, "voice_unavailable"))
        self.assert_private(response)
        self.assertEqual(model.readings, [])
        self.assertFalse(self.shared.copy.exists())

    def test_idle_fails_while_the_model_may_still_hold_the_voice(self):
        model = Model()
        del model.speech_tokenizer
        client = self.client(model)
        self.assertEqual(self.speak(client).status_code, 200)
        self.assertFalse(self.shared.copy.exists())
        self.assertTrue(self.shared.kept)
        with patch.object(mac.voice, "IDLE_PATIENCE", 0.1):
            self.assertEqual(client.get("/private/idle").status_code, 503)
        self.assertEqual(self.speak(client).status_code, 409)


class Listener:
    closed = False

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.closed = True


class ServeClone(unittest.TestCase):
    def test_editor_is_offline_before_importing_mlx_audio(self):
        folder = Path(self.enterContext(TemporaryDirectory()))
        manifest = folder / "models.json"
        manifest.write_text("[]")
        with patch.dict(os.environ, {"HF_HUB_OFFLINE": "0", "BOUBOU_KEY": "fixture"}), \
             patch.dict(sys.modules, {"mlx_audio": None}):
            with self.assertRaisesRegex(ModuleNotFoundError, "mlx_audio"):
                mac.clone("qwen3-tts:clone", folder, manifest)
            self.assertEqual(os.environ["HF_HUB_OFFLINE"], "1")

    def test_loads_only_the_verified_base_weights_and_serves_the_inherited_socket(self):
        folder = Path(self.enterContext(TemporaryDirectory()))
        manifest = folder / "manifest.json"
        base = "hub/models--Qwen--Qwen3-TTS-12Hz-0.6B-Base/snapshots/" + "1" * 40
        manifest.write_text(json.dumps([
            {"path": f"{base}/model.safetensors", "profiles": ["qwen3-tts:0.6b-base"]},
            {"path": "hub/models--Qwen--Qwen3-TTS-12Hz-1.7B-Base/snapshots/" + "2" * 40 + "/model.safetensors",
             "profiles": ["qwen3-tts:1.7b-base"]},
        ]))
        pinned = {"id": ID, "code": "en", "language": "english", "files": []}
        listener, model, app, served = Listener(), object(), object(), []
        load = Mock(return_value=model)
        utils = SimpleNamespace(load_model=load)

        def serve(*, sockets):
            self.assertEqual(sockets, [listener])
            self.assertFalse(listener.closed)
            self.assertNotIn("BOUBOU_SHARED_VOICE", os.environ)
            self.assertEqual(os.environ["HF_HUB_OFFLINE"], "1")
            served.append(Path(os.environ["XDG_CACHE_HOME"]).parent)

        config = Mock(return_value=object())
        uvicorn = SimpleNamespace(Config=config, Server=Mock(return_value=SimpleNamespace(run=serve)))
        with patch.object(mac.voice, "private_channel", return_value=(listener, KEY)), \
             patch.object(mac, "CLONER", "qwen3-tts:0.6b-base"), \
             patch.object(mac, "shared_voice_app", return_value=app) as build, \
             patch.dict(sys.modules, {"uvicorn": uvicorn, "mlx_audio": ModuleType("mlx_audio"),
                                      "mlx_audio.tts": ModuleType("mlx_audio.tts"), "mlx_audio.tts.utils": utils}), \
             patch.dict(os.environ, {"BOUBOU_SHARED_VOICE": json.dumps(pinned)}):
            mac._serve_clone(str(folder), str(manifest))
        load.assert_called_once_with(str(folder.resolve() / base))
        (key, given, shared), _ = build.call_args
        self.assertEqual((key, given, shared.id, shared.language), (KEY, model, ID, "english"))
        self.assertEqual(shared.copy.parent, served[0].resolve())
        config.assert_called_once_with(app, log_level="warning")
        self.assertTrue(listener.closed)
        self.assertFalse(served[0].exists())


if __name__ == "__main__":
    unittest.main()
