"""Check the public speech smoke's fail-closed fixture helpers without a model."""

import contextlib
import hashlib
import io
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
            events.append(("start", offline))
            yield 1234, "key"
            events.append(("stop", offline))
        def exercise(port, key, *, stream):
            events.append(("exercise", stream))
        with patch.object(shared, "service", service), \
             patch.object(smoke, "exercise", exercise), \
             patch.object(smoke, "inventory", return_value={"model": "same"}):
            smoke.check_speech(Path("/boubou"), Path("/cache"), {}, check_runner=lambda: events.append(("runner",)))
        self.assertEqual(events, [("start", False), ("exercise", False), ("stop", False), ("runner",),
                                  ("start", True), ("exercise", True), ("stop", True), ("runner",)])

    def test_speech_rejects_inventory_change_on_shutdown(self):
        @contextlib.contextmanager
        def service(*args, **kwargs):
            yield 1234, "key"
        with patch.object(shared, "service", service), patch.object(smoke, "exercise"), \
             patch.object(smoke, "inventory", side_effect=[1, 1, 2]):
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

    def test_speech_ready_line_is_bound_to_profile_and_cache(self):
        cache = Path("/tmp/owned-cache")
        line = f"Ready. Serving {smoke.PROFILE} at http://127.0.0.1:1234/v1. Apps read the API key from {cache}/serve/key."
        self.assertEqual(shared.ready_port(line, cache, smoke.PROFILE), 1234)
        for invalid in [line.replace("127.0.0.1", "192.0.2.1"), line.replace("/serve/key", "/other/key")]:
            with self.assertRaises(smoke.SmokeError):
                shared.ready_port(invalid, cache, smoke.PROFILE)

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
                self.data, self.kind = data, kind
            def getheader(self, name, default=None):
                return {"Content-Type": self.kind, "Boubou-Voice": "default"}.get(name, default)
            def read(self, size):
                return self.data[:size]

        class Connection:
            response = None
            def __init__(self, host, port, timeout):
                assert host == "127.0.0.1" and timeout == shared.HTTP_TIMEOUT
            def request(self, *args, **kwargs):
                pass
            def getresponse(self):
                return self.response
            def close(self):
                pass

        with patch.object(smoke.http.client, "HTTPConnection", Connection):
            for stream, data, kind in [(False, wav_bytes.getvalue(), "audio/wav"),
                                       (True, struct.pack("<h", 1000), "audio/pcm")]:
                Connection.response = Response(data, kind)
                smoke.speech(1234, "private", stream=stream)
            Connection.response = Response(b"\0\0", "audio/pcm")
            with self.assertRaises(smoke.SmokeError):
                smoke.speech(1234, "private", stream=True)
            Connection.response = Response(wav_bytes.getvalue(), "text/plain")
            with self.assertRaises(smoke.SmokeError):
                smoke.speech(1234, "private", stream=False)


if __name__ == "__main__":
    unittest.main()
