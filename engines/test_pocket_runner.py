"""Exercise the private Pocket entry without loading runtime dependencies."""

import os
import signal
import socket
import subprocess
import sys
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

import pocket_speech as pocket

voice_module = pocket._local_voice()


class Listener:
    def __init__(self):
        self.closed = False

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.closed = True


class PocketExecutable(unittest.TestCase):
    def test_exact_arguments_rejected_before_loading_voice_or_channel(self):
        for args in ([], ["other", "cache", "one", "two", "three"],
                     ["serve-speech", "cache", "one", "two"],
                     ["serve-speech", "cache", "one", "two", "three", "extra"]):
            with self.subTest(args=args), patch.object(pocket, "_local_voice") as voice:
                with self.assertRaises(SystemExit):
                    pocket.main(args)
                voice.assert_not_called()

    def test_executable_rejects_bad_argv_in_isolated_python(self):
        result = subprocess.run(
            [sys.executable, "-I", "-B", pocket.__file__, "serve-speech", "cache"],
            capture_output=True, text=True, timeout=5,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Expected serve-speech", result.stderr)

    def test_real_channel_rejects_invalid_key_before_loading(self):
        read_fd, write_fd = os.pipe()
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        socket_fd = listener.detach()
        os.write(write_fd, b"invalid")
        os.close(write_fd)
        with patch.dict(os.environ, {"BOUBOU_RUNNER_FD": str(read_fd), "BOUBOU_RUNNER_SOCKET": str(socket_fd)}), \
             patch.object(pocket, "_local_voice", return_value=voice_module), patch.object(pocket, "load") as load:
            with self.assertRaisesRegex(RuntimeError, "Cannot open the private voice channel"):
                pocket.main(["serve-speech", "cache", "one", "two", "three"])
            load.assert_not_called()
        with self.assertRaises(OSError):
            os.fstat(socket_fd)

    def test_explicit_sibling_import(self):
        voice = pocket._local_voice()
        self.assertEqual(Path(voice.__file__).resolve(), Path(pocket.__file__).resolve().with_name("voice.py"))

    def test_real_inherited_fds_are_consumed_before_loading_and_closed(self):
        read_fd, write_fd = os.pipe()
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        socket_fd = listener.detach()
        key = b"a" * 64
        os.write(write_fd, key)
        os.close(write_fd)
        temp_dirs = []
        model, state, app = object(), object(), object()

        def load(cache, paths):
            self.assertEqual((cache, paths), ("cache", ("one", "two", "three")))
            self.assertNotIn("BOUBOU_RUNNER_FD", os.environ)
            self.assertNotIn("BOUBOU_RUNNER_SOCKET", os.environ)
            self.assertEqual(os.environ["HF_HUB_OFFLINE"], "1")
            self.assertEqual(os.environ["HF_HUB_DISABLE_TELEMETRY"], "1")
            temp_dirs.append(Path(os.environ["XDG_CACHE_HOME"]).parent)
            self.assertTrue(temp_dirs[0].is_dir())
            return model, state

        def serve(*, sockets):
            self.assertEqual(sockets[0].fileno(), socket_fd)
            self.assertTrue(temp_dirs[0].is_dir())

        uvicorn = SimpleNamespace(Config=Mock(return_value=object()),
                                  Server=Mock(return_value=SimpleNamespace(run=serve)))
        previous = signal.getsignal(signal.SIGTERM)
        with patch.dict(os.environ, {"BOUBOU_RUNNER_FD": str(read_fd), "BOUBOU_RUNNER_SOCKET": str(socket_fd)}), \
             patch.object(pocket, "_local_voice", return_value=voice_module), \
             patch.object(pocket, "load", side_effect=load), \
             patch.object(pocket, "private_app", return_value=app) as make_app, \
             patch.dict(sys.modules, {"uvicorn": uvicorn}):
            pocket.main(["serve-speech", "cache", "one", "two", "three"])
        make_app.assert_called_once_with(key, model, state, voice_module, voices={"alba": None})
        uvicorn.Config.assert_called_once_with(app, log_level="warning")
        self.assertFalse(temp_dirs[0].exists())
        self.assertEqual(signal.getsignal(signal.SIGTERM), previous)
        with self.assertRaises(OSError):
            os.fstat(read_fd)
        with self.assertRaises(OSError):
            os.fstat(socket_fd)

    def test_channel_failure_prevents_loading_and_load_failure_cleans_up(self):
        voice = SimpleNamespace(private_channel=Mock(side_effect=RuntimeError("channel")),
                                exit_on_term=voice_module.exit_on_term)
        with patch.object(pocket, "_local_voice", return_value=voice), patch.object(pocket, "load") as load:
            with self.assertRaisesRegex(RuntimeError, "channel"):
                pocket.main(["serve-speech", "cache", "one", "two", "three"])
            load.assert_not_called()

        listener, temp_dirs = Listener(), []
        voice.private_channel = Mock(return_value=(listener, b"key"))
        def fail(*args):
            temp_dirs.append(Path(os.environ["XDG_CACHE_HOME"]).parent)
            raise ValueError("load failed")
        previous = signal.getsignal(signal.SIGTERM)
        with patch.dict(os.environ), patch.object(pocket, "_local_voice", return_value=voice), \
             patch.object(pocket, "load", side_effect=fail):
            with self.assertRaisesRegex(ValueError, "load failed"):
                pocket.main(["serve-speech", "cache", "one", "two", "three"])
        self.assertTrue(listener.closed)
        self.assertFalse(temp_dirs[0].exists())
        self.assertEqual(signal.getsignal(signal.SIGTERM), previous)

    def test_sigterm_cleans_up(self):
        listener, temp_dirs = Listener(), []
        voice = SimpleNamespace(private_channel=Mock(return_value=(listener, b"key")),
                                exit_on_term=voice_module.exit_on_term)
        def load(*args):
            temp_dirs.append(Path(os.environ["XDG_CACHE_HOME"]).parent)
            return object(), object()
        def terminate(*, sockets):
            signal.getsignal(signal.SIGTERM)(signal.SIGTERM, None)
        uvicorn = SimpleNamespace(Config=Mock(return_value=object()),
                                  Server=Mock(return_value=SimpleNamespace(run=terminate)))
        previous = signal.getsignal(signal.SIGTERM)
        with patch.dict(os.environ), patch.object(pocket, "_local_voice", return_value=voice), \
             patch.object(pocket, "load", side_effect=load), patch.object(pocket, "private_app"), \
             patch.dict(sys.modules, {"uvicorn": uvicorn}):
            with self.assertRaises(SystemExit) as exit:
                pocket.main(["serve-speech", "cache", "one", "two", "three"])
        self.assertEqual(exit.exception.code, 128 + signal.SIGTERM)
        self.assertTrue(listener.closed)
        self.assertFalse(temp_dirs[0].exists())
        self.assertEqual(signal.getsignal(signal.SIGTERM), previous)


if __name__ == "__main__":
    unittest.main()
