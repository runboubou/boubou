"""Exercise the private Pocket entry without loading runtime dependencies."""

import contextlib
import importlib.util
import io
import os
import signal
import sys
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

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


class PocketRunner(unittest.TestCase):
    def test_inherited_listener_and_paths_live_until_server_stops(self):
        listener, key = Listener(), b"private-key"
        model, state, app = object(), object(), object()
        dirs = []

        def load(cache, paths):
            self.assertEqual((cache, paths), ("cache", ("weights", "alba", "tokenizer")))
            self.assertFalse(listener.closed)
            self.assertEqual(os.environ["HF_HUB_OFFLINE"], "1")
            self.assertEqual(os.environ["HF_HUB_DISABLE_TELEMETRY"], "1")
            dirs.append(Path(os.environ["XDG_CACHE_HOME"]).parent)
            self.assertTrue(dirs[0].is_dir())
            return model, state

        def serve(*, sockets):
            self.assertEqual(sockets, [listener])
            self.assertFalse(listener.closed)
            self.assertTrue(dirs[0].is_dir())

        pocket = SimpleNamespace(load=Mock(side_effect=load), private_app=Mock(return_value=app))
        config = Mock(return_value=object())
        server = Mock(return_value=SimpleNamespace(run=Mock(side_effect=serve)))
        old_signal = signal.getsignal(signal.SIGTERM)
        output = io.StringIO()
        with patch.object(mac.voice, "private_channel", return_value=(listener, key)), \
             patch.object(mac.voice, "local_module", return_value=pocket) as module, \
             patch.dict(sys.modules, {"uvicorn": SimpleNamespace(Config=config, Server=server)}), \
             patch.dict(os.environ), contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            mac._serve_speech("cache", "weights", "alba", "tokenizer")
        module.assert_called_once_with("pocket_speech")
        pocket.private_app.assert_called_once_with(key, model, state, mac.voice)
        config.assert_called_once_with(app, log_level="warning")
        self.assertTrue(listener.closed)
        self.assertFalse(dirs[0].exists())
        self.assertEqual(signal.getsignal(signal.SIGTERM), old_signal)
        self.assertEqual(output.getvalue(), "")

    def test_load_failure_closes_listener_and_restores_signal(self):
        listener = Listener()
        dirs = []

        def fail(cache, paths):
            dirs.append(Path(os.environ["XDG_CACHE_HOME"]).parent)
            raise ValueError("bad files")

        pocket = SimpleNamespace(load=fail)
        old_signal = signal.getsignal(signal.SIGTERM)
        with patch.object(mac.voice, "private_channel", return_value=(listener, b"key")), \
             patch.object(mac.voice, "local_module", return_value=pocket), patch.dict(os.environ):
            with self.assertRaisesRegex(ValueError, "bad files"):
                mac._serve_speech("cache", "one", "two", "three")
        self.assertTrue(listener.closed)
        self.assertFalse(dirs[0].exists())
        self.assertEqual(signal.getsignal(signal.SIGTERM), old_signal)

    def test_sigterm_closes_listener_and_restores_handler(self):
        listener = Listener()
        paths = []

        def load(cache, files):
            paths.append(Path(os.environ["XDG_CACHE_HOME"]).parent)
            return object(), object()

        def terminate(*, sockets):
            signal.getsignal(signal.SIGTERM)(signal.SIGTERM, None)

        pocket = SimpleNamespace(load=load, private_app=Mock(return_value=object()))
        server = SimpleNamespace(run=terminate)
        uvicorn = SimpleNamespace(Config=Mock(return_value=object()), Server=Mock(return_value=server))
        old_signal = signal.getsignal(signal.SIGTERM)
        with patch.object(mac.voice, "private_channel", return_value=(listener, b"key")), \
             patch.object(mac.voice, "local_module", return_value=pocket), \
             patch.dict(sys.modules, {"uvicorn": uvicorn}), patch.dict(os.environ):
            with self.assertRaises(SystemExit) as exit:
                mac._serve_speech("cache", "one", "two", "three")
        self.assertEqual(exit.exception.code, 128 + signal.SIGTERM)
        self.assertTrue(listener.closed)
        self.assertFalse(paths[0].exists())
        self.assertEqual(signal.getsignal(signal.SIGTERM), old_signal)

    def test_requires_exactly_three_paths_before_opening_channel(self):
        with patch.object(mac.voice, "private_channel") as channel:
            with self.assertRaises(TypeError):
                mac._serve_speech("cache", "one", "two")
            with self.assertRaises(TypeError):
                mac._serve_speech("cache", "one", "two", "three", "four")
        channel.assert_not_called()


if __name__ == "__main__":
    unittest.main()
