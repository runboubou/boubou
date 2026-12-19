"""Dependency-free checks for the selected transcription acceptance fixture."""

import hashlib
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import check_windows_selected_speech as shared
import check_windows_selected_transcription as fixture


class TranscriptionFixtureTest(unittest.TestCase):
    def test_multipart_and_normalized_recognition(self):
        body, content_type = fixture.multipart(b"WAV-BYTES", "verbose_json")
        self.assertEqual(content_type, "multipart/form-data; boundary=boubou-synthetic-wav")
        self.assertIn(b'name="response_format"\r\n\r\nverbose_json', body)
        self.assertIn(b'name="file"; filename="sample.wav"', body)
        self.assertIn(b"Content-Type: audio/wav\r\n\r\nWAV-BYTES\r\n", body)
        self.assertTrue(body.endswith(b"--boubou-synthetic-wav--\r\n"))
        fixture.recognized(b'{"text":"Hello, DINNER is ready!"}')
        with self.assertRaises(shared.FixtureError):
            fixture.recognized(b'{"text":"dinner is not served"}')

    def test_exercise_routes_and_response_formats(self):
        calls = []

        def json_response(port, method, path, status, key=None):
            calls.append((method, path, status, key))
            if path == "/v1/capabilities" and status == 200:
                return {"components": {"stt": "parakeet-tdt-0.6b-v3", "llm": None, "tts": None},
                        "transcription": {"ready": True}, "speech": None, "realtime": None}
            return {"error": {"code": "unsupported_profile"}}

        def response(port, method, path, *, key=None, body=None, content_type="application/json"):
            calls.append((method, path, content_type, body))
            if content_type == "application/json":
                return 415, "application/json", b"{}"
            if content_type == "multipart/form-data; boundary=broken":
                return 400, "application/json", b"{}"
            return 200, "application/json", b'{"text":"Dinner is ready."}'

        with patch.object(shared, "json_response", side_effect=json_response), \
             patch.object(shared, "response", side_effect=response):
            fixture.exercise(1234, "synthetic", stream=False, wav=b"WAV")
            fixture.exercise(1234, "synthetic", stream=True, wav=b"WAV")
        uploads = [call for call in calls if len(call) == 4 and
                   isinstance(call[2], str) and call[2].startswith("multipart/") and
                   call[2] != "multipart/form-data; boundary=broken"]
        self.assertEqual(len(uploads), 2)
        self.assertTrue(all(call[0:2] == ("POST", "/v1/audio/transcriptions") for call in uploads))
        self.assertIn(b"\r\n\r\njson\r\n", uploads[0][3])
        self.assertIn(b"\r\n\r\nverbose_json\r\n", uploads[1][3])

    def test_transcription_unpack_checks_pins_and_profile(self):
        files = {"model.safetensors": b"model", "tokenizer.model": b"token"}
        pins = {name: hashlib.sha256(data).hexdigest() for name, data in files.items()}
        with tempfile.TemporaryDirectory() as temporary, patch.dict(shared.parakeet.SHA256, pins, clear=True):
            work = Path(temporary)
            root = work / "stage"
            (root / "py").mkdir(parents=True)
            (root / "py" / "pythonw.exe").write_bytes(b"python")
            (root / "stt").mkdir()
            for name, data in files.items():
                (root / "stt" / name).write_bytes(data)
            (root / "stt" / "manifest.json").write_text(json.dumps(shared.parakeet.manifest(root / "stt")))
            pair = work / "pair"
            shared.build_archive.write_archive(root, pair, profile="transcription")
            installed = work / "installed"
            shared.unpack(pair, installed, profile="transcription")
            self.assertEqual(set(fixture.inventory(installed / "stt")), set(files) | {"manifest.json"})
            with self.assertRaises(shared.FixtureError):
                shared.unpack(pair, work / "wrong-profile")
            with patch.dict(shared.parakeet.SHA256, {"model.safetensors": "0" * 64}):
                with self.assertRaises(shared.FixtureError):
                    shared.unpack(pair, work / "wrong-pin", profile="transcription")


if __name__ == "__main__":
    unittest.main()
