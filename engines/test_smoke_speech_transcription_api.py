"""Check combined smoke receipts and discovery without loading models."""

import hashlib
import unittest
from unittest.mock import patch

import smoke_speech_api as speech
import smoke_speech_transcription_api as combined
import smoke_transcription_api as shared


class CombinedSmoke(unittest.TestCase):
    def records(self):
        digest = hashlib.sha256(b"a").hexdigest()
        return [{"path": path, "size": 1, "sha256": digest, "profiles": [speech.PROFILE],
                 "components": ["tts"]} for path in sorted(speech.EXPECTED)]

    def test_linux_inventory_uses_exact_disjoint_parakeet_receipt(self):
        pocket = self.records()
        parakeet = {"path": shared.PARAKEET, "size": shared.PARAKEET_SIZE,
                    "sha256": shared.PARAKEET_SHA256, "profiles": [speech.PROFILE],
                    "components": ["stt"]}
        expected = combined.linux_models(pocket + [parakeet])
        self.assertEqual(len(expected), 4)
        self.assertEqual(expected[shared.PARAKEET], (shared.PARAKEET_SIZE, shared.PARAKEET_SHA256))
        for bad in ([*pocket], [*pocket, parakeet, parakeet],
                    [*pocket, {**parakeet, "sha256": "a" * 64}],
                    [*pocket, {**parakeet, "components": ["tts"]}],
                    [*pocket, {**parakeet, "profiles": ["other"]}]):
            with self.subTest(records=bad), self.assertRaises(combined.SmokeError):
                combined.linux_models(bad)
        with patch.object(speech, "selected_models", return_value={shared.PARAKEET: (1, "a"), "b": (1, "b"), "c": (1, "c")}):
            with self.assertRaises(combined.SmokeError):
                combined.linux_models(pocket + [parakeet])

    def test_both_file_models_are_discoverable_before_either_loads(self):
        for host, backend, stt in [("linux-x64", "torch", "parakeet-tdt-0.6b-v3"),
                                   ("darwin-arm64", "xn", "whisper-large-v3-turbo")]:
            capability = {"service": "boubou", "selection": "request", "voice_registration": False,
                          "realtime": None, "detection": None, "speech": {"model": speech.PROFILE},
                          "transcription": {} if stt == shared.WHISPER else {"model": stt}}
            binding = {"id": backend, "loaded": False, "installed": False, "default_voice": "alba", "voices": ["alba"]}
            model = {"id": speech.PROFILE, "capabilities": ["speech"], "loaded": {"speech": False},
                     "operations": {"speech": {"default_backend": backend, "backends": [binding]}}}
            models = [model]
            for name in ((stt, "whisper-base") if stt == shared.WHISPER else (stt,)):
                entry = {"id": name, "capabilities": ["transcription"], "loaded": {"transcription": False}}
                if stt == shared.WHISPER:
                    whisper = {"id": "whisper.cpp", "loaded": False, "installed": False}
                    entry["operations"] = {"transcription": {"default_backend": "whisper.cpp", "backends": [whisper]}}
                models.append(entry)

            def respond(port, method, path, status, *args, **kwargs):
                if status == 401:
                    return {}
                if path == "/v1/capabilities":
                    return capability
                if path == "/v1/models":
                    return {"data": models}
                if path == f"/v1/audio/voices?model={speech.PROFILE}":
                    return {"voices": [{"id": "alba", "name": "Alba", "languages": [{"code": "en", "title": "English"}]}]}
                if path == "/v1/audio/speech":
                    if b'"voice"' in args[1]:
                        return {"error": {"code": "invalid_request", "param": "voice"}}
                    return {"error": {"code": "unsupported_backend", "param": "backend"}}
                return {"error": {"code": "unsupported_profile"}}

            def exercise():
                speech.exercise(1234, "key", stream=False, installed=False, stt=stt)

            with self.subTest(host=host), patch.object(speech, "candidate_platform", return_value=host), \
                 patch.object(shared, "json_response", side_effect=respond), \
                 patch.object(shared, "http", return_value=(404, b"")), patch.object(speech, "speech") as synthesize:
                exercise()
                for field, value in [("speech", {}), ("transcription", {"model": "other"}), ("realtime", {})]:
                    with patch.dict(capability, {field: value}), self.assertRaises(combined.SmokeError):
                        exercise()
                with patch.dict(binding, loaded=True), self.assertRaises(combined.SmokeError):
                    exercise()
                with patch.dict(models[1]["loaded"], transcription=True), self.assertRaises(combined.SmokeError):
                    exercise()
                if stt == shared.WHISPER:
                    with patch.dict(whisper, installed=True), self.assertRaises(combined.SmokeError):
                        exercise()
                    models.pop()
                    with self.assertRaises(combined.SmokeError):
                        exercise()
                models.pop(1)
                with self.assertRaises(combined.SmokeError):
                    exercise()
                synthesize.assert_called_once()

    def test_the_recording_names_its_recognizer_and_requires_the_expected_words(self):
        with patch.object(shared, "json_response", return_value={"text": "Hello. Dinner is ready."}) as send:
            combined.transcribe(1234, "key", b"wav", "whisper-large-v3-turbo")
            payload = send.call_args.args[5]
            self.assertIn(b'name="model"\r\n\r\nwhisper-large-v3-turbo\r\n', payload)
            self.assertIn(b'\r\n\r\nwav\r\n', payload)
            combined.transcribe(1234, "key", b"wav", "whisper-base", backend="whisper.cpp")
            payload = send.call_args.args[5]
            self.assertLess(payload.index(b'name="file"'), payload.index(b'name="model"'))
            self.assertIn(b'name="backend"\r\n\r\nwhisper.cpp\r\n', payload)
            self.assertEqual(send.call_args.kwargs["backend"], "whisper.cpp")
            send.return_value = {"text": "Hello."}
            with self.assertRaises(combined.SmokeError):
                combined.transcribe(1234, "key", b"wav", "parakeet-tdt-0.6b-v3")


if __name__ == "__main__":
    unittest.main()
