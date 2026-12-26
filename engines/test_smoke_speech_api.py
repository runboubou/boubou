"""Check the public speech smoke's fail-closed fixture helpers without a model."""

import contextlib
import hashlib
import io
import json
import struct
import unittest
import wave
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import smoke_speech_api as smoke
import smoke_transcription_api as shared


class SpeechSmoke(unittest.TestCase):
    def test_speech_lifecycle_checks_inventory_and_runner_after_shutdown(self):
        events = []
        @contextlib.contextmanager
        def service(executable, cache, offline, **kwargs):
            self.assertIsNone(kwargs["profile"])
            self.assertEqual(kwargs["api"], "speech")
            events.append(("start", offline))
            yield 1234, "key"
            events.append(("stop", offline))
        def exercise(port, key, *, stream, installed=True, timeout=shared.HTTP_TIMEOUT):
            events.append(("exercise", stream, installed, timeout))
        with patch.object(shared, "service", service), \
             patch.object(smoke, "exercise", exercise), \
             patch.object(smoke, "inventory", return_value=smoke.EXPECTED):
            smoke.check_speech(Path("/boubou"), Path("/cache"), {}, check_runner=lambda: events.append(("runner",)))
        self.assertEqual(events, [("start", False), ("exercise", False, False, shared.START_TIMEOUT),
                                  ("stop", False), ("runner",),
                                  ("start", True), ("exercise", True, True, shared.HTTP_TIMEOUT),
                                  ("stop", True), ("runner",)])

    def test_speech_rejects_inventory_change_on_shutdown(self):
        @contextlib.contextmanager
        def service(*args, **kwargs):
            yield 1234, "key"
        with patch.object(shared, "service", service), patch.object(smoke, "exercise"), \
             patch.object(smoke, "inventory", side_effect=[smoke.EXPECTED, {}]):
            with self.assertRaisesRegex(smoke.SmokeError, "cold shutdown"):
                smoke.check_speech(Path("/boubou"), Path("/cache"), {})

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

    def records(self):
        digest = hashlib.sha256(b"a").hexdigest()
        return [{"path": path, "size": 1, "sha256": digest, "profiles": [smoke.PROFILE],
                 "components": ["tts"]} for path in sorted(smoke.EXPECTED)]

    def test_inventory_requires_exact_pinned_regular_unchanged_files(self):
        records = self.records()
        selected = smoke.selected_models(records)
        with TemporaryDirectory() as directory:
            cache = Path(directory)
            for path in selected:
                file = cache / "qwen" / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes(b"a")
            first = smoke.inventory(cache, selected)
            self.assertEqual(len(first), 3)
            target = cache / "qwen" / next(iter(selected))
            target.write_bytes(b"b")
            with self.assertRaises(smoke.SmokeError):
                smoke.inventory(cache, selected)
            target.unlink()
            target.symlink_to(cache / "qwen" / next(iter(list(selected)[1:])))
            with self.assertRaises(smoke.SmokeError):
                smoke.inventory(cache, selected)

    def test_manifest_rejects_missing_extra_duplicate_and_bad_tags(self):
        records = self.records()
        cases = [records[:-1], records + [records[0]],
                 records + [{**records[0], "path": "hub/extra"}],
                 [{**records[0], "components": ["tts", "stt"]}, *records[1:]],
                 [{**records[0], "profiles": ["other"]}, *records[1:]]]
        for case in cases:
            with self.subTest(case=case), self.assertRaises(smoke.SmokeError):
                smoke.selected_models(case)

    def test_speech_ready_line_is_bound_to_local_service_and_cache(self):
        cache = Path("/tmp/owned-cache")
        line = f"Ready. Serving local at http://127.0.0.1:1234/v1. Apps read the API key from {cache}/serve/key."
        self.assertEqual(shared.ready_port(line, cache, "local"), 1234)
        for invalid in [line.replace("127.0.0.1", "192.0.2.1"), line.replace("/serve/key", "/other/key"),
                        line.replace("local", smoke.PROFILE)]:
            with self.assertRaises(smoke.SmokeError):
                shared.ready_port(invalid, cache, "local")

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

        with patch.object(smoke.http.client, "HTTPConnection") as connection:
            client = connection.return_value
            for stream, data, kind in [(False, wav_bytes.getvalue(), "audio/wav"),
                                       (True, struct.pack("<h", 1000), "audio/pcm")]:
                client.getresponse.return_value = Response(data, kind)
                smoke.speech(1234, "private", stream=stream, backend="xn")
                connection.assert_called_with("127.0.0.1", 1234, timeout=shared.HTTP_TIMEOUT)
                request = json.loads(client.request.call_args.kwargs["body"])
                self.assertEqual(request["model"], smoke.PROFILE)
                self.assertEqual(request.get("backend"), "xn" if stream else None)
                self.assertEqual(request.get("voice"), "alba" if stream else None)
            for field, value in [("Boubou-Voice", "default"), ("Boubou-Backend", "torch"),
                                 ("Content-Type", "text/plain"), ("Content-Length", "100")]:
                client.getresponse.return_value = Response(wav_bytes.getvalue(), "audio/wav")
                client.getresponse.return_value.headers[field] = value
                with self.subTest(field=field), self.assertRaises(smoke.SmokeError):
                    smoke.speech(1234, "private", stream=False, backend="xn")
            for data, chunked in [(b"\0\0", True), (struct.pack("<h", 1000), False)]:
                client.getresponse.return_value = Response(data, "audio/pcm")
                client.getresponse.return_value.chunked = chunked
                with self.assertRaises(smoke.SmokeError):
                    smoke.speech(1234, "private", stream=True, backend="xn")


if __name__ == "__main__":
    unittest.main()
