"""Check combined smoke receipts and discovery without loading models."""

import hashlib
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import smoke_speech_api as speech
import smoke_speech_transcription_api as combined
import smoke_transcription_api as shared


class CombinedSmoke(unittest.TestCase):
    def records(self):
        digest = hashlib.sha256(b"a").hexdigest()
        pocket = [{"path": path, "size": 1, "sha256": digest, "profiles": [speech.PROFILE],
                   "components": ["tts"]} for path in sorted(speech.EXPECTED)]
        whisper = [{"path": f"hub/whisper/{index}", "size": 1, "sha256": digest,
                    "profiles": [shared.PROFILE], "components": ["stt"]} for index in range(10)]
        return pocket + whisper

    def test_receipts_are_disjoint_and_inventory_checks_all_thirteen(self):
        records = self.records()
        expected = combined.selected_models(records)
        self.assertEqual(len(expected), 13)
        self.assertEqual(len(shared.selected_models(records)), 10)
        self.assertTrue(all(size == 1 for size in shared.selected_models(records).values()))
        self.assertEqual(shared.selected_models(records, receipts=True),
                         {record["path"]: (1, record["sha256"]) for record in records[3:]})
        with TemporaryDirectory() as directory:
            cache = Path(directory)
            for path in expected:
                file = cache / "qwen" / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes(b"a")
            snapshot = speech.inventory(cache, expected)
            self.assertEqual(len(snapshot), 13)
            (cache / "qwen" / records[-1]["path"]).write_bytes(b"b")
            with self.assertRaises(combined.SmokeError):
                speech.inventory(cache, expected)
        for invalid in [records[:-1], records + [records[0]], records + [records[3]]]:
            with self.subTest(count=len(invalid)), self.assertRaises(combined.SmokeError):
                combined.selected_models(invalid)
        with patch.object(speech, "selected_models", return_value={str(i): (1, "a") for i in range(3)}):
            with patch.object(shared, "selected_models", return_value={str(i): (1, "a") for i in range(10)}):
                with self.assertRaises(combined.SmokeError):
                    combined.selected_models(records)

    def test_exercise_requires_both_explicit_ready_capabilities(self):
        capability = {"profile_id": speech.PROFILE,
                      "components": {"stt": "whisper-large-v3-turbo", "llm": None, "tts": speech.PROFILE},
                      "realtime": None, "speech": {"ready": True}, "transcription": {"ready": True}}
        voices = {"voices": [{"id": "default", "name": "Alba", "languages": [{"code": "en", "title": "English"}]}]}
        def response(port, method, path, expected, key=None, **kwargs):
            if expected == 401:
                return {"error": {"code": "invalid_api_key"}}
            if path == "/v1/capabilities":
                return capability
            if path == "/v1/models":
                return {"data": [{"id": "boubou"}]}
            if path == "/v1/audio/voices":
                return voices
            return {"error": {"code": "unsupported_profile"}}
        with patch.object(shared, "json_response", side_effect=response), \
             patch.object(shared, "http", return_value=(404, b"")), \
             patch.object(speech, "speech") as synthesize, \
             patch.object(shared, "transcribe") as transcribe:
            checks = []
            combined.exercise(1234, "secret", b"wav", stream=True, check_inventory=lambda: checks.append(True))
            synthesize.assert_called_once_with(1234, "secret", stream=True)
            transcribe.assert_called_once_with(1234, "secret", b"wav")
            self.assertEqual(len(checks), 2)
            for key, value in [("speech", {}), ("transcription", {}), ("realtime", "enabled")]:
                with self.subTest(field=key):
                    saved = capability[key]
                    capability[key] = value
                    with self.assertRaises(combined.SmokeError):
                        combined.exercise(1234, "secret", b"wav", stream=False, check_inventory=lambda: None)
                    capability[key] = saved


if __name__ == "__main__":
    unittest.main()
