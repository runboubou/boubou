"""Exercise the private inherited transcription runner without model weights."""

import builtins
import http.client
import importlib.util
import io
import os
import select
import socket
import subprocess
import sys
import threading
import time
import unittest
import wave
from pathlib import Path
from tempfile import TemporaryDirectory
from types import ModuleType, SimpleNamespace
from unittest.mock import Mock, patch

from fastapi.testclient import TestClient

spec = importlib.util.spec_from_file_location("mac", Path(__file__).with_name("mac.py"))
mac = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mac)


class Listener:
    def __init__(self):
        self.closed = False

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.closed = True


class TranscriptionRunner(unittest.TestCase):
    @staticmethod
    def files(root):
        groups = (("models--mlx-community--whisper-large-v3-turbo", 2),
                  ("models--openai--whisper-large-v3", 8))
        paths = []
        for group, count in groups:
            for i in range(count):
                path = Path("hub", group, "snapshots", "a" * 40, f"{count}-{i}.bin")
                target = root / path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(str(path).encode())
                paths.append(str(path))
        return paths

    @staticmethod
    def recording():
        out = io.BytesIO()
        with wave.open(out, "wb") as audio:
            audio.setnchannels(1)
            audio.setsampwidth(2)
            audio.setframerate(16000)
            audio.writeframes(b"\x00\x20" * 160)
        return out.getvalue()

    def test_inherited_listener_and_explicit_files_live_until_shutdown(self):
        listener, key = Listener(), b"private-key"
        targets = []
        model = SimpleNamespace(generate=Mock(return_value=SimpleNamespace(text=" Hello ", language="en")))
        actual_import = builtins.__import__

        def guarded(name, *args, **kwargs):
            if name.startswith(("mlx_audio.tts", "mlx_lm", "speech_to_speech")):
                raise AssertionError(f"unexpected model or pipeline import: {name}")
            return actual_import(name, *args, **kwargs)

        with TemporaryDirectory() as temp:
            root = Path(temp)
            paths = self.files(root)
            extra = root / "hub" / "unselected-tts"
            extra.write_text("never linked")

            def load(path):
                directory = Path(path)
                targets.append(directory)
                self.assertEqual({p.name for p in directory.iterdir()}, {Path(p).name for p in paths})
                self.assertTrue(all(p.is_symlink() and p.read_bytes() for p in directory.iterdir()))
                self.assertFalse(listener.closed)
                self.assertEqual(os.environ["HF_HUB_OFFLINE"], "1")
                return model

            def serve(*, sockets):
                self.assertEqual(sockets, [listener])
                self.assertTrue(targets[0].is_dir())
                with TestClient(config.call_args.args[0]) as client:
                    response = client.post("/v1/audio/transcriptions", headers={"boubou-runner-key": key.decode()},
                                           files={"file": ("sample.wav", self.recording(), "audio/wav")})
                    self.assertEqual(response.status_code, 200)
                    self.assertEqual(response.json(), {"text": "Hello"})
                    hinted = client.post("/v1/audio/transcriptions", headers={"boubou-runner-key": key.decode()},
                                         files={"file": ("sample.wav", self.recording(), "audio/wav")},
                                         data={"language": "th", "response_format": "verbose_json"})
                    self.assertEqual((hinted.status_code, hinted.json()["language"]), (200, ""))

            load_model = Mock(side_effect=load)
            generate = ModuleType("mlx_audio.stt.generate")
            generate.load_model = load_model
            config = Mock(side_effect=lambda app, **kwargs: SimpleNamespace(app=app, options=kwargs))
            server = Mock(return_value=SimpleNamespace(run=Mock(side_effect=serve)))
            fake_uvicorn = SimpleNamespace(Config=config, Server=server)
            modules = {"mlx_audio": ModuleType("mlx_audio"), "mlx_audio.stt": ModuleType("mlx_audio.stt"),
                       "mlx_audio.stt.generate": generate, "uvicorn": fake_uvicorn}
            with patch.dict(sys.modules, modules), patch.dict(os.environ, BOUBOU_LANGUAGE_CODES="fr th"), \
                 patch.object(mac.voice, "private_channel", return_value=(listener, key)), \
                 patch("builtins.__import__", side_effect=guarded):
                mac._serve_transcription(str(root), *paths)
            load_model.assert_called_once()
            self.assertEqual(config.call_args.kwargs, {"log_level": "warning"})
            self.assertEqual([call.kwargs for call in model.generate.call_args_list],
                             [{"verbose": False}, {"verbose": False, "language": "th"}])
            self.assertTrue(listener.closed)
            self.assertFalse(targets[0].exists())

    def test_invalid_paths_never_load_or_serve(self):
        def missing(root, paths):
            return paths[:-1]

        def duplicate(root, paths):
            return paths[:-1] + [paths[0]]

        def traversal(root, paths):
            return ["../" + paths[0], *paths[1:]]

        def absolute(root, paths):
            return [str(root / paths[0]), *paths[1:]]

        def other_repo(root, paths):
            return [paths[0].replace("mlx-community", "untrusted"), *paths[1:]]

        def collision(root, paths):
            return [*paths[:-1], str(Path(paths[-1]).with_name(Path(paths[0]).name))]

        def split_revision(root, paths):
            return [paths[0], paths[1].replace("a" * 40, "b" * 40), *paths[2:]]

        def symlink_file(root, paths):
            target = root / paths[0]
            target.unlink()
            target.symlink_to(root / paths[1])
            return paths

        def symlink_directory(root, paths):
            directory = (root / paths[0]).parent
            moved = directory.with_name("moved")
            directory.rename(moved)
            directory.symlink_to(moved, target_is_directory=True)
            return paths

        for mutate in (missing, duplicate, traversal, absolute, other_repo, collision,
                       split_revision, symlink_file, symlink_directory):
            with self.subTest(case=mutate.__name__), TemporaryDirectory() as temp:
                root = Path(temp)
                paths = mutate(root, self.files(root))
                listener = Listener()
                loader, server = Mock(), Mock()
                generate = ModuleType("mlx_audio.stt.generate")
                generate.load_model = loader
                modules = {"mlx_audio": ModuleType("mlx_audio"), "mlx_audio.stt": ModuleType("mlx_audio.stt"),
                           "mlx_audio.stt.generate": generate, "uvicorn": SimpleNamespace(Server=server)}
                with patch.dict(sys.modules, modules), patch.dict(os.environ), \
                     patch.object(mac.voice, "private_channel", return_value=(listener, b"key")):
                    with self.assertRaises((ValueError, OSError)):
                        mac._serve_transcription(str(root), *paths)
                loader.assert_not_called()
                server.assert_not_called()
                self.assertTrue(listener.closed)

    def test_real_inherited_socket_and_uvicorn(self):
        child_code = """
import os, runpy, sys, types, uvicorn
assert uvicorn.__version__ == "0.54.0"
def load_model(path):
    assert os.path.isdir(path)
    os.write(int(os.environ.pop("TEST_READY")), b"R")
    assert os.read(int(os.environ.pop("TEST_RELEASE")), 1) == b"G"
    return types.SimpleNamespace(generate=lambda samples, verbose: types.SimpleNamespace(text="Hello", language="en"))
module = types.ModuleType("mlx_audio.stt.generate")
module.load_model = load_model
sys.modules.update({"mlx_audio": types.ModuleType("mlx_audio"),
                    "mlx_audio.stt": types.ModuleType("mlx_audio.stt"),
                    "mlx_audio.stt.generate": module})
script = sys.argv[1]
sys.argv = sys.argv[1:]
runpy.run_path(script, run_name="__main__")
"""
        with TemporaryDirectory() as temp, socket.socket() as listener:
            root = Path(temp)
            cache, scratch = root / "models", root / "scratch"
            cache.mkdir()
            scratch.mkdir()
            paths = self.files(cache)
            listener.bind(("127.0.0.1", 0))
            address = listener.getsockname()
            key = b"a" * 64
            key_read, key_write = os.pipe()
            ready_read, ready_write = os.pipe()
            release_read, release_write = os.pipe()
            os.write(key_write, key)
            os.close(key_write)
            env = dict(os.environ, BOUBOU_RUNNER_FD=str(key_read), BOUBOU_RUNNER_SOCKET=str(listener.fileno()),
                       TEST_READY=str(ready_write), TEST_RELEASE=str(release_read), TMPDIR=str(scratch))
            with TemporaryDirectory() as logs:
                log_path = Path(logs, "child.log")
                with log_path.open("w+b") as log:
                    child = None
                    try:
                        child = subprocess.Popen(
                            [sys.executable, "-c", child_code, str(Path(mac.__file__)), "serve-transcription",
                             str(cache), *paths],
                            env=env, pass_fds=(key_read, listener.fileno(), ready_write, release_read),
                            stdout=log, stderr=subprocess.STDOUT)
                    finally:
                        os.close(key_read)
                        os.close(ready_write)
                        os.close(release_read)
                        if child is None:
                            os.close(ready_read)
                            os.close(release_write)
                    try:
                        readable, _, _ = select.select([ready_read], [], [], 10)
                        self.assertTrue(readable, "model load did not begin within 10 seconds")
                        self.assertEqual(os.read(ready_read, 1), b"R")
                        with socket.socket() as probe:
                            probe.settimeout(1)
                            self.assertNotEqual(probe.connect_ex(address), 0, "socket listened before model loaded")
                        os.write(release_write, b"G")
                        deadline = time.monotonic() + 10
                        while True:
                            with socket.socket() as probe:
                                probe.settimeout(0.2)
                                if probe.connect_ex(address) == 0:
                                    break
                            self.assertIsNone(child.poll(), "runner exited before listening")
                            self.assertLess(time.monotonic(), deadline, "runner did not listen within 10 seconds")
                            threading.Event().wait(0.02)

                        boundary = "boubou-test"
                        body = (f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; "
                                f"filename=\"sample.wav\"\r\nContent-Type: audio/wav\r\n\r\n").encode()
                        body += self.recording() + f"\r\n--{boundary}--\r\n".encode()
                        connection = http.client.HTTPConnection(*address, timeout=5)
                        try:
                            connection.request("POST", "/v1/audio/transcriptions", body,
                                               {"Content-Type": f"multipart/form-data; boundary={boundary}"})
                            response = connection.getresponse()
                            self.assertEqual(response.status, 403)
                            response.read()
                            connection.request("POST", "/v1/audio/transcriptions", body,
                                               {"Content-Type": f"multipart/form-data; boundary={boundary}",
                                                "Boubou-Runner-Key": key.decode()})
                            response = connection.getresponse()
                            self.assertEqual(response.status, 200)
                            self.assertEqual(response.read(), b'{"text":"Hello"}')
                            for path in ("/v1/audio/speech", "/v1/realtime"):
                                connection.request("POST", path, headers={"Boubou-Runner-Key": key.decode()})
                                response = connection.getresponse()
                                self.assertEqual(response.status, 404)
                                response.read()
                        finally:
                            connection.close()
                    except Exception as error:
                        log.flush()
                        log.seek(0)
                        raise AssertionError(f"inherited runner failed: {error}\n{log.read().decode(errors='replace')}") from error
                    finally:
                        os.close(ready_read)
                        os.close(release_write)
                        if child.poll() is None:
                            child.terminate()
                        try:
                            child.wait(timeout=8)
                        except subprocess.TimeoutExpired:
                            child.kill()
                            child.wait(timeout=5)
                            self.fail("runner did not stop after SIGTERM")
                    self.assertEqual(child.returncode, 128 + 15)
                    self.assertEqual(list(scratch.iterdir()), [])

    def test_cleanup_if_model_load_fails(self):
        listener, targets = Listener(), []
        with TemporaryDirectory() as temp:
            root = Path(temp)
            paths = self.files(root)

            def fail(path):
                targets.append(Path(path))
                raise RuntimeError("load failed")

            generate = ModuleType("mlx_audio.stt.generate")
            generate.load_model = Mock(side_effect=fail)
            modules = {"mlx_audio": ModuleType("mlx_audio"), "mlx_audio.stt": ModuleType("mlx_audio.stt"),
                       "mlx_audio.stt.generate": generate, "uvicorn": SimpleNamespace()}
            with patch.dict(sys.modules, modules), patch.dict(os.environ), \
                 patch.object(mac.voice, "private_channel", return_value=(listener, b"key")):
                with self.assertRaisesRegex(RuntimeError, "load failed"):
                    mac._serve_transcription(str(root), *paths)
            self.assertTrue(listener.closed)
            self.assertFalse(targets[0].exists())


if __name__ == "__main__":
    unittest.main()
