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
from unittest.mock import patch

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

    def test_acl_diagnostics_and_child_only_unicode_path(self):
        path = Path("C:/scratch/语音/api-key")
        categories = {
            10: "API key ACL query failed",
            11: "API key DACL is not protected",
            12: "API key DACL has the wrong ACE count",
            13: "API key ACE has the wrong SID",
            14: "API key ACE is not an explicit non-inheriting Allow",
            15: "API key ACE has the wrong access mask",
            99: "API key ACL check failed",
        }
        with patch.object(fixture.subprocess, "run") as run:
            run.return_value.returncode = 0
            fixture.check_acl(path)
            kwargs = run.call_args.kwargs
            self.assertEqual(kwargs["env"]["BOUBOU_TEST_KEY_PATH"], str(path))
            self.assertNotIn("input", kwargs)
            script = run.call_args.args[0][-1]
            self.assertIn("GetAccessRules($true, $true", script)
            self.assertIn("-band [int64]4294967295", script)
            for code, message in categories.items():
                with self.subTest(code=code):
                    run.return_value.returncode = code
                    with self.assertRaises(fixture.AclCheckFailed) as result:
                        fixture.check_acl(path)
                    rendered = fixture.diagnostic(fixture.StageFailure("cold key DACL", result.exception))
                    self.assertIn(message, rendered)
                    self.assertIn(f"returncode={code}", rendered)
                    self.assertNotIn(str(path), rendered)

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
        data = {"model.safetensors": b"model", "alba.safetensors": b"alba", "tokenizer.json": b"token"}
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

    def test_copy_refuses_symlink(self):
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            source = work / "source"
            source.mkdir()
            try:
                (source / "link").symlink_to(work, target_is_directory=True)
            except OSError:
                self.skipTest("symlink creation unavailable")
            with self.assertRaisesRegex(RuntimeError, "reparse point"):
                fixture.copy_tree(source, work / "copy")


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
