"""Dependency-free checks for the selected speech acceptance fixture."""

import hashlib
import http.server
import importlib.util
import io
import json
import struct
import tempfile
import threading
import unittest
import wave
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

source = Path(__file__).with_name("check_windows_selected_speech.py")
spec = importlib.util.spec_from_file_location("selected_speech_fixture", source)
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)


class DiagnosticTest(unittest.TestCase):
    def test_only_fixed_checks_and_numeric_details_are_reported(self):
        secret = "C:\\private\\secret-token"
        unexpected = fixture.StageFailure("cold readiness", RuntimeError(secret))
        self.assertEqual(fixture.diagnostic(unexpected),
                         "Windows selected-speech acceptance failed at cold readiness: RuntimeError")
        os_error = OSError(13, secret)
        self.assertEqual(fixture.diagnostic(fixture.StageFailure("unpack", os_error)),
                         "Windows selected-speech acceptance failed at unpack: PermissionError errno=13")
        exited = fixture.StageFailure("cold readiness", fixture.ServiceExited(2))
        self.assertEqual(fixture.diagnostic(exited),
                         "Windows selected-speech acceptance failed at cold readiness: "
                         "service exited before readiness returncode=2")
        fixed = fixture.StageFailure("archive", fixture.FixtureError("archive mismatch"))
        self.assertIn("archive mismatch", fixture.diagnostic(fixed))
        for error in (unexpected, os_error, exited, fixed):
            self.assertNotIn(secret, fixture.diagnostic(error))

    def test_acl_diagnostics_and_strict_ace_policy(self):
        fixture.check_ace_policy(0, 0, 16, 0x001f01ff)
        for ace_type, flags, size, mask in (
            (1, 0, 16, 0x001f01ff), (0, 0x10, 16, 0x001f01ff),
            (0, 1, 16, 0x001f01ff), (0, 0, 15, 0x001f01ff),
            (0, 0, 16, 0x10000000), (0, 0, 16, 0x001f01fe),
            (0, 0, 16, 0x801f01ff),
        ):
            with self.subTest(ace_type=ace_type, flags=flags, size=size, mask=mask):
                with self.assertRaises(fixture.FixtureError):
                    fixture.check_ace_policy(ace_type, flags, size, mask)
        error = fixture.AclCheckFailed("API key ACL query failed", 5)
        rendered = fixture.diagnostic(fixture.StageFailure("cold key DACL", error))
        self.assertIn("API key ACL query failed", rendered)
        self.assertIn("winerror=5", rendered)
        self.assertNotIn("api-key", rendered)

    def test_native_acl_query_uses_unicode_and_releases_handles(self):
        def named(path, kind, requested, owner, group, dacl, sacl, descriptor):
            self.assertEqual((path, kind, requested), ("C:\\语音\\api-key", 1, 4))
            dacl._obj.value = 0x1234
            descriptor._obj.value = 0x5678
            return 0

        def control(descriptor, flags, revision):
            flags._obj.value = 0x1000
            return 1

        def acl_info(dacl, info, size, kind):
            self.assertEqual(kind, 2)
            info._obj.ace_count = 1
            return 1

        ace = fixture.AllowedAce(0, 0, 16, 0x001f01ff, 0)

        def get_ace(dacl, index, result):
            result._obj.value = fixture.ctypes.addressof(ace)
            return 1

        def open_token(process, access, result):
            self.assertEqual(access, 8)
            result._obj.value = 0x9876
            return 1

        def token_info(token, kind, buffer, length, size):
            self.assertEqual(kind, 1)
            size._obj.value = fixture.ctypes.sizeof(fixture.TokenUser)
            if buffer is None:
                return 0
            user = fixture.ctypes.cast(buffer, fixture.ctypes.POINTER(fixture.TokenUser)).contents
            user.sid = 0x4321
            return 1

        advapi = SimpleNamespace(
            GetNamedSecurityInfoW=Mock(side_effect=named),
            GetSecurityDescriptorControl=Mock(side_effect=control),
            GetAclInformation=Mock(side_effect=acl_info),
            GetAce=Mock(side_effect=get_ace),
            EqualSid=Mock(return_value=1),
            OpenProcessToken=Mock(side_effect=open_token),
            GetTokenInformation=Mock(side_effect=token_info),
        )
        kernel = SimpleNamespace(GetCurrentProcess=Mock(return_value=0x5555),
                                 CloseHandle=Mock(return_value=1),
                                 LocalFree=Mock(return_value=None))
        with patch.object(fixture.ctypes, "WinDLL", side_effect=[advapi, kernel, advapi, kernel], create=True), \
             patch.object(fixture.ctypes, "get_last_error", return_value=122, create=True):
            fixture.check_acl("C:\\语音\\api-key")
            advapi.EqualSid.return_value = 0
            with self.assertRaisesRegex(fixture.FixtureError, "wrong SID"):
                fixture.check_acl("C:\\语音\\api-key")
        self.assertEqual(kernel.CloseHandle.call_count, 2)
        self.assertEqual(kernel.LocalFree.call_count, 2)
        self.assertEqual(advapi.EqualSid.call_args.args[0].value,
                         fixture.ctypes.addressof(ace) + fixture.AllowedAce.sid_start.offset)

    def test_nested_stages_and_cleanup_preserve_first_failure(self):
        with self.assertRaises(fixture.StageFailure) as result:
            with fixture.stage("outer"):
                with fixture.stage("inner"):
                    raise RuntimeError("private contents")
        self.assertEqual(result.exception.label, "inner")
        temporary = unittest.mock.Mock()
        temporary.name = "/safe/scratch"
        temporary.cleanup.side_effect = OSError("cleanup details")
        with patch.object(fixture.tempfile, "TemporaryDirectory", return_value=temporary):
            with self.assertRaisesRegex(ValueError, "original"):
                with fixture.task_directory():
                    raise ValueError("original")


class ArchiveTest(unittest.TestCase):
    def test_speech_archive_round_trip_and_index_refusal(self):
        data = {"model.safetensors": b"model", "alba.safetensors": b"alba", "eve.safetensors": b"eve",
                "tokenizer.json": b"token"}
        pins = {name: ("unused", "revision", len(value), hashlib.sha256(value).hexdigest())
                for name, value in data.items()}
        with tempfile.TemporaryDirectory() as temporary, patch.dict(fixture.pocket.FILES, pins, clear=True):
            work = Path(temporary)
            stage = work / "stage"
            (stage / "py").mkdir(parents=True)
            (stage / "py" / "pythonw.exe").write_bytes(b"python")
            (stage / "tts").mkdir()
            for name, value in data.items():
                (stage / "tts" / name).write_bytes(value)
            pair = work / "pair"
            fixture.build_archive.write_archive(stage, pair, profile="speech")
            installed = work / "installed"
            pin = fixture.unpack(pair, installed)
            self.assertEqual(pin, hashlib.sha256((pair / "index.json").read_bytes()).hexdigest())
            self.assertEqual(set(fixture.inventory(installed / "tts")), set(data))
            index = json.loads((pair / "index.json").read_text())
            index["profile"] = "T1"
            (pair / "index.json").write_text(json.dumps(index))
            with self.assertRaisesRegex(RuntimeError, "unexpected index profile"):
                fixture.unpack(pair, work / "refused")

    def test_inputs_return_to_their_places_after_a_failure(self):
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            for name in ("python", "pocket"):
                (work / name).mkdir()
                (work / name / "file").write_text(name)
            scratch = work / "scratch"
            scratch.mkdir()
            with self.assertRaisesRegex(ValueError, "packing"):
                with fixture.assembled(scratch, py=work / "python", tts=work / "pocket") as staged:
                    self.assertEqual({p.relative_to(staged).as_posix() for p in staged.rglob("*")},
                                     {"py", "py/file", "tts", "tts/file"})
                    raise ValueError("packing")
            self.assertEqual([(work / name / "file").read_text() for name in ("python", "pocket")],
                             ["python", "pocket"])


class HttpTest(unittest.TestCase):
    def test_wav_and_pcm_requests_and_discovery(self):
        requests = []
        frames = struct.pack("<hhh", 0, 100, -100)
        buffer = io.BytesIO()
        with wave.open(buffer, "wb") as wav:
            wav.setnchannels(1)
            wav.setsampwidth(2)
            wav.setframerate(24000)
            wav.writeframes(frames)
        wav_data = buffer.getvalue()

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def answer(self):
                key = self.headers.get("Authorization")
                if key is None:
                    code, kind, body = 401, "application/json", b"{}"
                elif key != "Bearer synthetic-key":
                    code, kind, body = 403, "application/json", b"{}"
                elif self.path == "/v1/capabilities":
                    code, kind = 200, "application/json"
                    body = json.dumps({
                        "components": {"stt": None, "llm": None, "tts": "pocket-tts:english_2026-10"},
                        "speech": {"ready": True, "default_voice": "alba"},
                        "transcription": None, "realtime": None,
                    }).encode()
                elif self.path == "/v1/audio/voices":
                    code, kind = 200, "application/json"
                    body = json.dumps({"voices": [{"id": "alba", "name": "Alba",
                                                  "languages": [{"code": "en", "title": "English"}]}]}).encode()
                elif self.path == "/v1/audio/transcriptions":
                    code, kind, body = 400, "application/json", b'{"error":{"code":"unsupported_profile"}}'
                elif self.path == "/v1/audio/speech":
                    request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                    requests.append(request)
                    code = 200
                    kind = "audio/pcm" if request["stream"] else "audio/wav"
                    body = frames if request["stream"] else wav_data
                else:
                    code, kind, body = 404, "application/json", b"{}"
                self.send_response(code)
                self.send_header("Content-Type", kind)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            do_GET = answer
            do_POST = answer

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        worker = threading.Thread(target=server.serve_forever)
        worker.start()
        try:
            fixture.exercise(server.server_port, "synthetic-key", stream=False)
            fixture.exercise(server.server_port, "synthetic-key", stream=True)
        finally:
            server.shutdown()
            worker.join()
            server.server_close()
        self.assertEqual([item["stream"] for item in requests], [False, True])
        self.assertTrue(all(item["input"] == "Hello, dinner is ready." for item in requests))


if __name__ == "__main__":
    unittest.main()
