"""Exercise the extracted transcription route without loading models."""

import importlib.util
import unittest
from pathlib import Path
from unittest.mock import Mock

from fastapi import FastAPI
from fastapi.responses import JSONResponse
from fastapi.testclient import TestClient

spec = importlib.util.spec_from_file_location("voice", Path(__file__).with_name("voice.py"))
voice = importlib.util.module_from_spec(spec)
spec.loader.exec_module(voice)


class TranscriptionRoute(unittest.TestCase):
    def test_validation_and_injected_transcriber(self):
        def invalid(param, message, code="invalid_request", status=400):
            return JSONResponse({"error": {"type": "invalid_request_error", "code": code,
                                           "param": param, "message": message}}, status_code=status,
                                headers={"Cache-Control": "no-store"})

        def transcribe(recording, response_format, left):
            self.assertEqual(recording.read(), b"audio bytes")
            self.assertEqual(response_format, "json")
            self.assertFalse(left.is_set())
            return {"text": "Park Street."}

        fake = Mock(side_effect=transcribe)
        app = FastAPI()
        voice.register_transcriptions(app, fake, invalid=invalid,
                                      departed=lambda: invalid(None, "departed"),
                                      max_file_bytes=25 * 1024 * 1024)
        with TestClient(app) as client:
            bad = client.post("/v1/audio/transcriptions", content=b"audio bytes",
                              headers={"Content-Type": "audio/wav"})
            self.assertEqual(bad.status_code, 415)
            self.assertEqual(bad.json()["error"]["code"], "unsupported_media_type")
            fake.assert_not_called()
            good = client.post("/v1/audio/transcriptions",
                               files={"file": ("sample.wav", b"audio bytes", "audio/wav")})
            self.assertEqual(good.status_code, 200)
            self.assertEqual(good.json(), {"text": "Park Street."})
            fake.assert_called_once()


if __name__ == "__main__":
    unittest.main()
