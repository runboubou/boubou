"""Check combined smoke receipts and discovery without loading models."""

import unittest
from unittest.mock import patch

import smoke_speech_transcription_api as combined
import smoke_transcription_api as shared


class CombinedSmoke(unittest.TestCase):
    def test_the_recording_names_its_recognizer_and_requires_the_expected_words(self):
        with patch.object(shared, "json_response", return_value={
            "text": "Hello. Dinner is ready.", "language": "en", "duration": 2
        }) as send:
            combined.transcribe(1234, "key", b"wav", "whisper-large-v3-turbo")
            payload = send.call_args.args[5]
            self.assertIn(b'name="model"\r\n\r\nwhisper-large-v3-turbo\r\n', payload)
            self.assertIn(b'\r\n\r\nwav\r\n', payload)
            combined.transcribe(1234, "key", b"wav", "whisper-base", backend="whisper.cpp")
            payload = send.call_args.args[5]
            self.assertLess(payload.index(b'name="file"'), payload.index(b'name="model"'))
            self.assertIn(b'name="backend"\r\n\r\nwhisper.cpp\r\n', payload)
            self.assertIn(b'name="response_format"\r\n\r\nverbose_json\r\n', payload)
            self.assertEqual(send.call_args.kwargs["backend"], "whisper.cpp")
            send.return_value["language"] = ""
            combined.transcribe(1234, "key", b"wav", "parakeet-tdt-0.6b-v3", backend="onnxruntime")
            self.assertEqual(send.call_args.kwargs["backend"], "onnxruntime")
            send.return_value = {"text": "Hello."}
            with self.assertRaises(combined.SmokeError):
                combined.transcribe(1234, "key", b"wav", "whisper-base")


if __name__ == "__main__":
    unittest.main()
