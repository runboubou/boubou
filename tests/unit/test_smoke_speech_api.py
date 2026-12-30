"""Check the public speech smoke's fail-closed fixture helpers without a model."""

import contextlib
import io
import json
import struct
import unittest
import wave
from pathlib import Path
from unittest.mock import patch

import smoke_speech_api as smoke
import smoke_transcription_api as shared


class SpeechSmoke(unittest.TestCase):
    def test_catalog_checks_the_default_voice_before_and_after_pull(self):
        for installed in (False, True):
            binding = {"id": "xn", "default_voice": "alba", "voices": ["alba", "marius"],
                       "installed": installed, "loaded": False}
            offer = {"default_backend": "xn", "backends": [binding]}
            models = {smoke.POCKET: {"operations": {"speech": offer}}}
            alba = {"id": "alba", "name": "Alba", "installed": installed,
                    "languages": [{"code": "en", "title": "English"}]}
            other = dict(alba, id="marius", name="Marius")
            with self.subTest(installed=installed), patch.object(shared, "file_models", return_value=models), \
                 patch.object(shared, "json_response", return_value={"voices": [alba, other]}):
                smoke.check_catalog(None, installed=installed)
                with patch.dict(alba, installed=not installed), self.assertRaises(smoke.SmokeError):
                    smoke.check_catalog(None, installed=installed)
                with patch.dict(alba, extra=True), self.assertRaises(smoke.SmokeError):
                    smoke.check_catalog(None, installed=installed)
                with patch.dict(other, installed=0), self.assertRaises(smoke.SmokeError):
                    smoke.check_catalog(None, installed=installed)
                other["installed"] = not installed
                if installed:
                    smoke.check_catalog(None, installed=True)
                else:
                    with self.assertRaises(smoke.SmokeError):
                        smoke.check_catalog(None, installed=False)

    def test_speech_lifecycle_checks_native_files_and_warm_restart(self):
        events = []
        @contextlib.contextmanager
        def service(executable, cache, offline, **kwargs):
            self.assertEqual(kwargs["api"], "speech")
            events.append(("start", offline))
            yield None
            events.append(("stop", offline))
        def exercise(client, *, stream, installed=True, timeout=shared.HTTP_TIMEOUT):
            events.append(("exercise", stream, installed, timeout))
        with patch.object(shared, "service", service), \
             patch.object(smoke, "exercise", exercise), \
             patch.object(smoke, "inventory", return_value={1, 2, 3}), patch.object(shared, "verify_native") as verify:
            smoke.check_speech(Path("/boubou"), Path("/cache"))
            verify.assert_called_once_with(Path("/boubou"), Path("/cache"), smoke.POCKET)
        self.assertEqual(events, [("start", False), ("exercise", False, False, shared.START_TIMEOUT),
                                  ("stop", False),
                                  ("start", True), ("exercise", True, True, shared.HTTP_TIMEOUT),
                                  ("stop", True)])

    def test_speech_rejects_inventory_change_on_shutdown(self):
        @contextlib.contextmanager
        def service(*args, **kwargs):
            yield None
        with patch.object(shared, "service", service), patch.object(smoke, "exercise"), \
             patch.object(smoke, "inventory", side_effect=[{1, 2, 3}, {}]), patch.object(shared, "verify_native"):
            with self.assertRaisesRegex(smoke.SmokeError, "cold shutdown"):
                smoke.check_speech(Path("/boubou"), Path("/cache"))

    def test_host_platform_selection_is_exact(self):
        for system, machine, expected in [("darwin", "arm64", "darwin-arm64"), ("linux", "x86_64", "linux-x64")]:
            with self.subTest(system=system, machine=machine), \
                 patch.object(smoke.sys, "platform", system), patch.object(smoke.platform, "machine", return_value=machine):
                self.assertEqual(smoke.candidate_platform(), expected)
        for system, machine in [("linux", "aarch64"), ("darwin", "x86_64"), ("win32", "x86_64")]:
            with self.subTest(system=system, machine=machine), \
                 patch.object(smoke.sys, "platform", system), patch.object(smoke.platform, "machine", return_value=machine):
                with self.assertRaises(smoke.SmokeError):
                    smoke.candidate_platform()

    def test_speech_ready_line_is_bound_to_local_service_and_cache(self):
        cache = Path("/tmp/owned-cache")
        line = (f"Ready. Serving local at https://127.0.0.1:1234/v1. Apps read the API key from {cache}/serve/key "
                f"and trust the certificate in {cache}/serve/127.0.0.1/certificate.pem.")
        self.assertEqual(shared.ready_port(line, cache), 1234)
        for invalid in [line.replace("127.0.0.1", "192.0.2.1"), line.replace("/serve/key", "/other/key"),
                        line.replace("local", smoke.POCKET), line.replace("https:", "http:"),
                        line.replace("certificate.pem", "other.pem"), line.replace(":1234", ":65536")]:
            with self.assertRaises(smoke.SmokeError):
                shared.ready_port(invalid, cache)

    def test_wav_and_pcm_require_headers_and_non_silence(self):
        wav_bytes = io.BytesIO()
        with wave.open(wav_bytes, "wb") as wav:
            wav.setnchannels(1)
            wav.setsampwidth(2)
            wav.setframerate(24000)
            wav.writeframes(struct.pack("<h", 1000))

        class Response:
            status = 200
            def __init__(self, data, kind):
                self.data = data
                self.chunked = kind == "audio/pcm"
                self.headers = {"Content-Type": kind, "Content-Length": str(len(data)),
                                "Boubou-Backend": "xn", "Boubou-Voice": "alba"}
            def getheader(self, name, default=None):
                return self.headers.get(name, default)
            def read(self, size):
                return self.data[:size]

        with patch.object(shared.ssl, "SSLContext"), patch.object(Path, "read_text"), \
                patch.object(smoke.http.client, "HTTPSConnection") as connection:
            client = shared.Client(Path("/cache"), 1234, "private")
            conn = connection.return_value
            for stream, data, kind in [(False, wav_bytes.getvalue(), "audio/wav"),
                                       (True, struct.pack("<h", 1000), "audio/pcm")]:
                conn.getresponse.return_value = Response(data, kind)
                smoke.speech(client, stream=stream, backend="xn")
                connection.assert_called_with("127.0.0.1", 1234, timeout=shared.HTTP_TIMEOUT, context=client.tls)
                self.assertEqual(conn.request.call_args.kwargs["headers"]["Authorization"], "Bearer private")
                request = json.loads(conn.request.call_args.kwargs["body"])
                self.assertEqual(request["model"], smoke.POCKET)
                self.assertEqual(request.get("backend"), "xn" if stream else None)
                self.assertEqual(request.get("language"), "en" if stream else None)
                self.assertEqual(request.get("voice"), "alba" if stream else None)
            for field, value in [("Boubou-Voice", "default"), ("Boubou-Backend", "torch"),
                                 ("Content-Type", "text/plain"), ("Content-Length", "100")]:
                conn.getresponse.return_value = Response(wav_bytes.getvalue(), "audio/wav")
                conn.getresponse.return_value.headers[field] = value
                with self.subTest(field=field), self.assertRaises(smoke.SmokeError):
                    smoke.speech(client, stream=False, backend="xn")
            for data, chunked in [(b"\0\0", True), (struct.pack("<h", 1000), False)]:
                conn.getresponse.return_value = Response(data, "audio/pcm")
                conn.getresponse.return_value.chunked = chunked
                with self.assertRaises(smoke.SmokeError):
                    smoke.speech(client, stream=True, backend="xn")


if __name__ == "__main__":
    unittest.main()
