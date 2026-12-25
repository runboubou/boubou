"""Dependency-free checks for the combined Windows acceptance fixture."""

import hashlib
import io
import json
import struct
import tempfile
import unittest
import wave
from pathlib import Path
from unittest.mock import patch

import check_windows_selected_combined as fixture
import check_windows_selected_speech as shared
import check_windows_selected_transcription as stt


class CombinedFixtureTest(unittest.TestCase):
    def test_speech_audio_is_forwarded_to_transcription_on_same_service(self):
        frames = struct.pack("<hhh", 0, 100, -100)
        buffer = io.BytesIO()
        with wave.open(buffer, "wb") as wav:
            wav.setnchannels(1)
            wav.setsampwidth(2)
            wav.setframerate(24000)
            wav.writeframes(frames)
        cold_wav = buffer.getvalue()
        calls = []

        def json_response(port, method, path, status, key=None):
            calls.append((port, method, path, key))
            if path == "/v1/capabilities" and status == 200:
                return {"profile_id": "pocket-tts:english_2026-10", "components": {
                    "stt": "parakeet-tdt-0.6b-v3", "llm": None, "tts": "pocket-tts:english_2026-10"},
                    "speech": {"ready": True}, "transcription": {"ready": True}, "realtime": None}
            if path == "/v1/audio/voices":
                return {"voices": [{"id": "alba", "name": "Alba",
                                    "languages": [{"code": "en", "title": "English"}]}]}
            return {"error": {"code": "unsupported_profile"}}

        def response(port, method, path, *, key=None, body=None, content_type="application/json"):
            calls.append((port, method, path, key, body, content_type))
            if path == "/v1/audio/speech":
                request = json.loads(body)
                self.assertEqual(request["input"], "Hello, dinner is ready.")
                return (200, "audio/pcm", frames) if request["stream"] else (200, "audio/wav", cold_wav)
            self.assertEqual(path, "/v1/audio/transcriptions")
            self.assertEqual(content_type, "multipart/form-data; boundary=boubou-synthetic-wav")
            self.assertIn(cold_wav, body)
            return 200, "application/json", b'{"text":"Dinner is ready."}'

        with patch.object(shared, "json_response", side_effect=json_response), \
             patch.object(shared, "response", side_effect=response):
            fixture.exercise(1234, "synthetic", stream=False)
            fixture.exercise(1234, "synthetic", stream=True)
        uploads = [call for call in calls if len(call) == 6 and call[2] == "/v1/audio/transcriptions"]
        self.assertEqual(len(uploads), 2)
        self.assertTrue(all(call[0] == 1234 and call[3] == "synthetic" for call in uploads))
        self.assertIn(b'\r\n\r\njson\r\n', uploads[0][4])
        self.assertIn(b'\r\n\r\nverbose_json\r\n', uploads[1][4])

    def test_combined_unpack_checks_both_pins_and_profile(self):
        speech = {"model.safetensors": b"tts", "alba.safetensors": b"alba", "eve.safetensors": b"eve",
                  "tokenizer.json": b"tts-token"}
        transcription = {"model.safetensors": b"stt", "tokenizer.model": b"stt-token"}
        speech_pins = {name: ("unused", "revision", len(value), hashlib.sha256(value).hexdigest())
                       for name, value in speech.items()}
        stt_pins = {name: hashlib.sha256(value).hexdigest() for name, value in transcription.items()}
        with tempfile.TemporaryDirectory() as temporary, \
             patch.dict(shared.pocket.FILES, speech_pins, clear=True), \
             patch.dict(shared.parakeet.SHA256, stt_pins, clear=True):
            work = Path(temporary)
            root = work / "stage"
            (root / "py").mkdir(parents=True)
            (root / "py" / "pythonw.exe").write_bytes(b"python")
            for name, files in (("tts", speech), ("stt", transcription)):
                (root / name).mkdir()
                for filename, data in files.items():
                    (root / name / filename).write_bytes(data)
            (root / "stt" / "manifest.json").write_text(json.dumps(shared.parakeet.manifest(root / "stt")))
            pair = work / "pair"
            shared.build_archive.write_archive(root, pair, profile="speech-transcription")
            installed = work / "installed"
            shared.unpack(pair, installed, profile="speech-transcription")
            self.assertEqual(set(shared.inventory(installed / "tts")), set(speech))
            self.assertEqual(set(stt.inventory(installed / "stt")), set(transcription) | {"manifest.json"})
            for profile in ("speech", "transcription"):
                with self.subTest(profile=profile), self.assertRaises(shared.FixtureError):
                    shared.unpack(pair, work / ("wrong-" + profile), profile=profile)
            with patch.dict(shared.parakeet.SHA256, {"model.safetensors": "0" * 64}):
                with self.assertRaises(shared.FixtureError):
                    shared.unpack(pair, work / "wrong-pin", profile="speech-transcription")


if __name__ == "__main__":
    unittest.main()
