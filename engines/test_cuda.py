"""Run Launch with stock Linux Python. Run the full suite with the pinned Linux interpreter."""

import errno
import hashlib
import json
import os
import re
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from contextlib import contextmanager
from importlib.util import find_spec
from pathlib import Path
from types import ModuleType, SimpleNamespace
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cuda
import lock_models


class PrivateTranscription(unittest.TestCase):
    path = ("hub/models--nvidia--parakeet-tdt-0.6b-v3/snapshots/"
            "541d1f99c6b0c3cd0b11a95167540bb8edefd82b/parakeet-tdt-0.6b-v3.nemo")

    def test_dispatch_requires_exact_arguments_and_preserves_full_mode(self):
        with patch.object(cuda, "serve_transcription") as private, patch.object(cuda, "run") as full:
            cuda.main(["serve-transcription", "/cache", self.path])
            private.assert_called_once_with("/cache", self.path)
            full.assert_not_called()
            for args in (["serve-transcription"], ["serve-transcription", "/cache"],
                         ["serve-transcription", "/cache", self.path, "extra"]):
                with self.assertRaises(ValueError):
                    cuda.main(args)
            cuda.main(["ordinary", "--flag"])
            full.assert_called_once_with("serve", "ordinary", "--flag")

    def test_private_loader_uses_only_opened_asset_and_restores_state(self):
        from unittest.mock import MagicMock

        import numpy as np

        with tempfile.TemporaryDirectory() as cache:
            source = Path(cache) / self.path
            source.parent.mkdir(parents=True)
            source.write_bytes(b"verified fixture")
            listener = MagicMock()
            listener.__enter__.return_value = listener
            nano = MagicMock()
            original = nano.hf_hub_download
            torch = MagicMock()
            server = MagicMock()
            uvicorn = SimpleNamespace(Config=MagicMock(return_value="config"),
                                      Server=MagicMock(return_value=server))
            temp_before = tempfile.tempdir

            def load(model_id, *, device):
                self.assertEqual((model_id, device), ("nvidia/parakeet-tdt-0.6b-v3", "cpu"))
                self.assertEqual(Path(tempfile.tempdir).parent, Path(cache))
                stream = nano.hf_hub_download(repo_id=model_id, filename=source.name)
                self.assertEqual(stream.read(), b"verified fixture")
                for repo, name in (("other", source.name), (model_id, "other.nemo")):
                    with self.assertRaises(ValueError):
                        nano.hf_hub_download(repo_id=repo, filename=name)
                return SimpleNamespace(
                    transcribe_audio=lambda samples, return_timestamps: (["\u2581heard"], [(1, 2)]),
                    sp=SimpleNamespace(DecodeIds=lambda ids: " heard ", IdToPiece=lambda piece: piece))

            nano.from_pretrained.side_effect = load
            with patch.dict(sys.modules, {"nano_parakeet": nano, "torch": torch, "uvicorn": uvicorn}), \
                    patch.object(cuda.voice, "private_channel", return_value=(listener, "private-key")), \
                    patch.object(cuda.voice, "_private_transcription_app", side_effect=lambda key, recognize: (key, recognize)):
                cuda.serve_transcription(cache, self.path)
                app = uvicorn.Config.call_args.args[0]
                self.assertEqual(app[1](np.zeros(16000, np.float32), threading.Event()), ("heard", None))
            torch.set_num_threads.assert_called_once_with(2)
            self.assertIs(nano.hf_hub_download, original)
            self.assertIs(tempfile.tempdir, temp_before)
            self.assertEqual(list(Path(cache).glob("boubou-parakeet-*")), [])
            listener.__exit__.assert_called_once()
            server.run.assert_called_once_with(sockets=[listener])

    @contextmanager
    def recognizer(self, heard, find_speech=lambda samples: []):
        """Yield the service's recognizer around a model that answers a part with words and their seconds."""
        from unittest.mock import MagicMock

        def transcribe_audio(samples, return_timestamps):
            # As on a CPU. On CUDA there is a third value.
            words = heard(samples)
            return [word for word, _ in words], [(round(at / 0.08), round(at / 0.08) + 4) for _, at in words]

        nano = MagicMock()
        nano.from_pretrained.return_value = SimpleNamespace(transcribe_audio=transcribe_audio, sp=SimpleNamespace(
            DecodeIds=" ".join, IdToPiece=lambda word: "\u2581" + word))
        torch = SimpleNamespace(from_numpy=lambda samples: samples, set_num_threads=lambda count: None)
        with tempfile.TemporaryDirectory() as cache:
            source = Path(cache) / self.path
            source.parent.mkdir(parents=True)
            source.write_bytes(b"fixture")
            with patch.dict(sys.modules, {"nano_parakeet": nano, "torch": torch, "uvicorn": MagicMock()}), \
                    patch.object(cuda.voice, "private_channel", return_value=(MagicMock(), "key")), \
                    patch.object(cuda.voice, "speech_finder", return_value=find_speech), \
                    patch.object(cuda.voice, "_private_transcription_app") as private_app:
                cuda.serve_transcription(cache, self.path)
                yield private_app.call_args.args[1]

    def test_recognition_stops_at_the_next_part_once_the_client_left(self):
        import numpy as np

        samples = np.ones(100 * 16000, np.float32)
        last = len(list(cuda.voice.split_at_pauses(samples)))
        for leaves_during in (2, last):
            left, parts = threading.Event(), []

            def heard(part):
                parts.append(part)
                if len(parts) == leaves_during:
                    left.set()
                return [(str(len(parts)), 0)]

            with self.subTest(leaves_during=leaves_during), self.recognizer(heard) as recognize:
                if leaves_during == last:
                    self.assertEqual(recognize(samples, left), (" ".join(map(str, range(1, last + 1))), None))
                else:
                    with self.assertRaises(cuda.voice.Abandoned):
                        recognize(samples, left)
                self.assertEqual(len(parts), leaves_during)

    def test_a_skipped_sentence_is_read_again_until_the_client_left(self):
        import numpy as np

        samples = np.ones(20 * 16000, np.float32)
        for leaves in (False, True):
            left, parts = threading.Event(), []

            def heard(part):
                parts.append(len(part))
                if len(parts) == 2 and leaves:
                    left.set()
                return [("First.", 1), ("Last.", 18)] if len(parts) == 1 else [(f"{len(parts)}.", 0)]

            def find_speech(audio):
                # Seconds 5 to 6 and 10 to 12 of the file. The audio starts half a second before the pause does.
                offset = round(1.4 * 16000) - 8000
                return [(5 * 16000 - offset, 6 * 16000 - offset), (10 * 16000 - offset, 12 * 16000 - offset)]

            with self.subTest(leaves=leaves), self.recognizer(heard, find_speech) as recognize:
                if leaves:
                    with self.assertRaises(cuda.voice.Abandoned):
                        recognize(samples, left)
                    self.assertEqual(parts, [len(samples), 24000])
                else:
                    self.assertEqual(recognize(samples, left), ("First. 2. 3. Last.", None))
                    self.assertEqual(parts, [len(samples), 24000, 40000])

    def test_loading_memory_is_given_back_before_serving(self):
        from unittest.mock import MagicMock

        with tempfile.TemporaryDirectory() as cache:
            source = Path(cache) / self.path
            source.parent.mkdir(parents=True)
            source.write_bytes(b"fixture")
            for libc, trims in ((SimpleNamespace(malloc_trim=lambda pad: steps.append(("trim", pad))), [("trim", 0)]),
                                (SimpleNamespace(), [])):
                steps = []
                nano, uvicorn = MagicMock(), MagicMock()
                nano.from_pretrained.side_effect = lambda *args, **kwargs: steps.append("load")
                uvicorn.Server.return_value.run.side_effect = lambda **kwargs: steps.append("serve")
                with self.subTest(trims=trims), patch("ctypes.CDLL", return_value=libc), \
                        patch.dict(sys.modules, {"nano_parakeet": nano, "torch": MagicMock(), "uvicorn": uvicorn}), \
                        patch.object(cuda.voice, "private_channel", return_value=(MagicMock(), "key")), \
                        patch.object(cuda.voice, "_private_transcription_app"):
                    cuda.serve_transcription(cache, self.path)
                    self.assertEqual(steps, ["load", *trims, "serve"])

    def test_long_recordings_are_cut_at_pauses(self):
        import numpy as np

        rate = 16000
        for seconds in (0, 1, 30):
            whole = np.ones(seconds * rate, np.float32)
            self.assertEqual([len(part) for part in cuda.voice.split_at_pauses(whole)], [len(whole)])
        # Any length gives parts of a useful size that hold every sample once and in order.
        noise = np.random.default_rng(1).uniform(-1, 1, 600 * rate).astype(np.float32)
        for length in (30 * rate + 1, 50 * rate, 81 * rate, 600 * rate):
            parts = list(cuda.voice.split_at_pauses(noise[:length]))
            self.assertTrue(np.array_equal(np.concatenate(parts), noise[:length]))
            self.assertTrue(all(10 * rate <= len(part) <= 30 * rate for part in parts), [len(part) for part in parts])
        # The cut is in the middle of the quietest moment near the end of the part, not in a click beside it.
        spoken = noise[:50 * rate].copy()
        spoken[22 * rate:22 * rate + 4800] *= 0.01
        spoken[24 * rate:24 * rate + 1600] = 0
        first, _ = cuda.voice.split_at_pauses(spoken)
        self.assertAlmostEqual(len(first), 22 * rate + 2400, delta=1)

    def test_tiny_pause_windows_cover_the_recording(self):
        import numpy as np

        rate = 16000
        samples = np.random.default_rng(7).uniform(-1, 1, 600 * rate).astype(np.float32)
        for size in (30 * rate - 1, 30 * rate, 30 * rate + 1, 36 * rate, 42 * rate,
                     60 * rate + 160, 600 * rate):
            parts = list(cuda.voice.split_at_pauses(samples[:size], longest=25 * rate, search=5 * rate))
            self.assertTrue(np.array_equal(np.concatenate(parts), samples[:size]))
            self.assertTrue(all(7 * rate <= len(part) <= 25 * rate for part in parts))
        spoken = samples[:42 * rate].copy()
        spoken[17 * rate:17 * rate + 4800] = 0
        spoken[19 * rate:19 * rate + 1600] = 0
        first, _ = cuda.voice.split_at_pauses(spoken, longest=25 * rate, search=5 * rate)
        self.assertAlmostEqual(len(first), 17 * rate + 2400, delta=1)

    def test_invalid_paths_and_failed_loading_close_listener_and_clean_temp(self):
        from unittest.mock import MagicMock

        with tempfile.TemporaryDirectory() as cache, tempfile.TemporaryDirectory() as outside:
            listener = MagicMock()
            listener.__enter__.return_value = listener
            source = Path(cache) / self.path
            source.parent.mkdir(parents=True)
            outside_file = Path(outside) / "model.nemo"
            outside_file.write_bytes(b"fixture")
            source.symlink_to(outside_file)
            with patch.object(cuda.voice, "private_channel", return_value=(listener, "key")):
                for relative in ("/outside", self.path.replace("541d1f99", "00000000"), self.path):
                    with self.assertRaises(ValueError):
                        cuda.serve_transcription(cache, relative)
                self.assertEqual(listener.__exit__.call_count, 3)
                source.unlink()
                source.mkdir()
                with self.assertRaises((ValueError, IsADirectoryError)):
                    cuda.serve_transcription(cache, self.path)
                self.assertEqual(listener.__exit__.call_count, 4)
                source.rmdir()
                source.write_bytes(b"fixture")
                nano = MagicMock()
                nano.from_pretrained.side_effect = RuntimeError("load failed")
                torch = MagicMock()
                original = nano.hf_hub_download
                temp_before = tempfile.tempdir
                with patch.dict(sys.modules, {"nano_parakeet": nano, "torch": torch, "uvicorn": MagicMock()}):
                    with self.assertRaisesRegex(RuntimeError, "load failed"):
                        cuda.serve_transcription(cache, self.path)
                self.assertIs(nano.hf_hub_download, original)
                self.assertIs(tempfile.tempdir, temp_before)
                self.assertEqual(list(Path(cache).glob("boubou-parakeet-*")), [])
                self.assertEqual(listener.__exit__.call_count, 5)


# The real entry in its own process. Only the model and the web server are stand-ins: the model
# writes its weights like nano-parakeet, reports their path and waits for a line on stdin.
LOADING = r'''
import sys, tempfile
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import MagicMock, patch

sys.path.insert(0, sys.argv[1])
import cuda

def load(model_id, *, device):
    weights = Path(tempfile.mkdtemp(), "model.pt")
    weights.write_bytes(b"weights")
    print(weights, flush=True)
    sys.stdin.readline()
    assert weights.read_bytes() == b"weights"

sys.modules.update(nano_parakeet=SimpleNamespace(from_pretrained=load, hf_hub_download=None),
                   torch=MagicMock(), uvicorn=MagicMock())
with patch.object(cuda.voice, "private_channel", return_value=(MagicMock(), "key")), \
        patch.object(cuda.voice, "_private_transcription_app"):
    cuda.main(["serve-transcription", *sys.argv[2:]])
'''

# The full service's provider and pinned handler in their own process. Only nano-parakeet and torch are stand-ins.
FULL_LOADING = r'''
import sys, tempfile
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, sys.argv[1])
import cuda

usual = Path(tempfile.gettempdir())

def load(path):
    weights = Path(loader.tempfile.mkdtemp(), "model.pt")
    weights.write_bytes(b"weights")
    with tempfile.NamedTemporaryFile() as other:
        assert Path(other.name).parent == usual, other.name
    print(weights, flush=True)
    if sys.stdin.readline() == "fail\n":
        raise RuntimeError("load failed")
    assert weights.read_bytes() == b"weights"
    return "model"

loader = SimpleNamespace(tempfile=tempfile)
nano = SimpleNamespace(_loader=loader, load_nemo_state_dict=load,
                       from_pretrained=lambda model_name, device: nano.load_nemo_state_dict("nemo"))
sys.modules["nano_parakeet"] = nano
with tempfile.TemporaryDirectory(dir=sys.argv[2]) as work:
    _, provider = cuda.arguments("kokoro:82m", *sys.argv[2:], Path(work))
    with provider:
        from speech_to_speech.STT.parakeet_tdt_handler import ParakeetTDTSTTHandler
        sys.modules["torch"] = SimpleNamespace()
        handler = object.__new__(ParakeetTDTSTTHandler)
        handler.device = "cpu"
        handler._setup_nano_parakeet("nvidia/parakeet-tdt-0.6b-v3")
        assert handler.model == "model"
        assert loader.tempfile is tempfile
assert nano.load_nemo_state_dict is load
'''


class ParakeetFolders(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()

    def folder(self, name, *, age=0, lock=False):
        folder = self.root / f"boubou-parakeet-{name}"
        (folder / "tmp").mkdir(parents=True)
        (folder / "tmp/model.pt").write_bytes(b"weights")
        if lock:
            (folder / "lock").touch()
        os.utime(folder, (time.time() - age,) * 2)
        return folder

    def folders(self):
        return set(self.root.glob("boubou-parakeet-*"))

    def start(self, script=LOADING, last=PrivateTranscription.path, **options):
        child = self.enterContext(subprocess.Popen(
            [sys.executable, "-I", "-B", "-c", script, str(Path(cuda.__file__).parent), str(self.root),
             last], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, **options))
        self.addCleanup(child.kill)
        weights = Path(child.stdout.readline().strip())
        self.assertEqual(weights.name, "model.pt")
        return child, weights.parents[1]

    def test_a_start_removes_a_killed_load_and_keeps_a_live_one(self):
        source = self.root / PrivateTranscription.path
        source.parent.mkdir(parents=True)
        source.write_bytes(b"fixture")
        killed, left = self.start()
        killed.send_signal(signal.SIGKILL)
        killed.wait(timeout=10)
        self.assertEqual(self.folders(), {left})

        live, kept = self.start()
        self.assertEqual(self.folders(), {kept})
        # A load can take longer than the limit for folders without a lock.
        os.utime(kept, (0, 0))
        second, own = self.start()
        self.assertEqual(self.folders(), {kept, own})
        for child in (second, live):
            child.communicate("\n", timeout=30)
            self.assertEqual(child.returncode, 0)
        self.assertEqual(self.folders(), set())

    def test_the_full_service_loads_in_the_same_folders(self):
        source = self.root / PrivateTranscription.path
        source.parent.mkdir(parents=True)
        source.write_bytes(b"fixture")
        manifest = self.root / "models.json"
        manifest.write_text(json.dumps([
            {"path": f"hub/{repo}/snapshots/1/{name}", "profiles": ["kokoro:82m"]}
            for repo, name in ((cuda.LLM, "model.gguf"), ("models--kokoro", "config.json"))]))
        full = (FULL_LOADING, str(manifest))

        # Each mode removes what a killed load of the other left.
        for first, second in ((full, full), (full, ()), ((), full)):
            killed, left = self.start(*first)
            killed.send_signal(signal.SIGKILL)
            killed.wait(timeout=10)
            self.assertEqual(self.folders(), {left})
            child, own = self.start(*second)
            self.assertEqual(self.folders(), {own})
            child.communicate("\n", timeout=30)
            self.assertEqual(child.returncode, 0)
            self.assertEqual(self.folders(), set())

        failed, _ = self.start(*full, stderr=subprocess.PIPE)
        _, errors = failed.communicate("fail\n", timeout=30)
        self.assertEqual(failed.returncode, 1)
        self.assertIn("RuntimeError: load failed", errors)
        self.assertEqual(self.folders(), set())

    def test_the_full_service_gives_back_loading_memory_once_after_the_load(self):
        from speech_to_speech.STT.parakeet_tdt_handler import ParakeetTDTSTTHandler

        def from_pretrained(model_name, device):
            nano.load_nemo_state_dict("nemo")
            steps.append("load")
            return "model"

        nano = SimpleNamespace(_loader=SimpleNamespace(tempfile=tempfile), from_pretrained=from_pretrained,
                               load_nemo_state_dict=lambda path: steps.append("unpack"))
        for libc, trims in ((SimpleNamespace(malloc_trim=lambda pad: steps.append(("trim", pad))), [("trim", 0)]),
                            (SimpleNamespace(), [])):
            steps = []
            handler = object.__new__(ParakeetTDTSTTHandler)
            handler.device = "cpu"
            with self.subTest(trims=trims), patch("ctypes.CDLL", return_value=libc), \
                    patch.dict(sys.modules, {"nano_parakeet": nano, "torch": SimpleNamespace()}):
                with cuda.parakeet_in_cache(self.root):
                    handler._setup_nano_parakeet("nvidia/parakeet-tdt-0.6b-v3")
                self.assertEqual(handler.model, "model")
                self.assertEqual(steps, ["unpack", "load", *trims])
                self.assertIs(nano.from_pretrained, from_pretrained)

    def test_folders_without_a_lock_are_removed_after_an_hour(self):
        self.folder("old", age=3700)
        recent = self.folder("recent", age=3500)
        with cuda.parakeet_folder(self.root) as work:
            self.assertEqual(self.folders(), {recent, Path(work)})

    def test_only_real_folders_with_the_prefix_are_removed(self):
        with tempfile.TemporaryDirectory() as outside:
            target = Path(outside, "target")
            target.mkdir()
            for name in ("keep", "lock"):
                (target / name).touch()
            os.utime(target, (0, 0))
            link = self.root / "boubou-parakeet-link"
            link.symlink_to(target)
            file = self.root / "boubou-parakeet-file"
            file.touch()
            os.utime(file, (0, 0))
            other = self.folder("x", age=3700).rename(self.root / "parakeet-x")
            linked_lock = self.folder("linked-lock", age=3700)
            (linked_lock / "lock").symlink_to(target / "lock")
            crashed = self.folder("crashed", lock=True)
            (crashed / "out").symlink_to(target)
            cuda.remove_crashed(self.root, cuda.PARAKEET_LOADING, 3600)
            self.assertEqual(self.folders(), {link, file, linked_lock})
            self.assertTrue(other.is_dir())
            self.assertEqual({path.name for path in target.iterdir()}, {"keep", "lock"})

    def test_a_failed_delete_does_not_stop_the_start(self):
        crashed = self.folder("crashed", lock=True)
        with patch("os.unlink", side_effect=PermissionError) as unlink:
            work = Path(self.enterContext(cuda.parakeet_folder(self.root)))
        unlink.assert_called()
        self.assertEqual(self.folders(), {crashed, work})

    def test_a_file_system_without_locks_leaves_the_folder_to_the_age_rule(self):
        with patch("fcntl.flock", side_effect=OSError(errno.ENOLCK, "No locks available")) as flock, \
                cuda.parakeet_folder(self.root) as work:
            flock.assert_called_once()
            self.assertFalse(Path(work, "lock").exists())
            cuda.remove_crashed(self.root, cuda.PARAKEET_LOADING, 3600)
            self.assertEqual(self.folders(), {Path(work)})

    def test_another_start_never_finds_a_new_folder_free(self):
        rename = os.rename

        def interrupted(*names):
            cuda.remove_crashed(self.root, cuda.PARAKEET_LOADING, 3600)
            rename(*names)
            cuda.remove_crashed(self.root, cuda.PARAKEET_LOADING, 3600)

        with patch("os.rename", interrupted), cuda.parakeet_folder(self.root) as work:
            self.assertEqual(self.folders(), {Path(work)})
            self.assertEqual([path.name for path in Path(work).iterdir()], ["lock"])


# Stand-ins for the libraries that a Kokoro runner imports before its models load. The last one waits.
STARTING = {
    "espeakng_loader.py": "def get_data_path(): return '/espeak-ng-data'\n",
    "misaki/espeak.py": "class EspeakWrapper:\n    set_data_path = print\n",
    "phonemizer/backend/espeak/api.py": "import shutil, tempfile\n",
    "speech_to_speech/__init__.py": """
import sys, weakref
from phonemizer.backend.espeak import api

class Espeak: pass

library = Espeak()
copy = api.tempfile.mkdtemp()
weakref.finalize(library, lambda: api.shutil.rmtree(copy))
print("starting", flush=True)
sys.stdin.readline()
sys.exit("over")
""",
}


class RunnerFolders(unittest.TestCase):
    """The real Linux entry in its own process, up to its first import from the pipeline."""

    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.temporary = self.root / "tmp"
        self.temporary.mkdir()
        for name, source in STARTING.items():
            file = self.root / "libraries" / name
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(source)
        (self.root / "models.json").write_text(json.dumps([
            {"path": f"hub/{repo}/snapshots/1/{name}", "profiles": ["kokoro:82m"]}
            for repo, name in ((cuda.LLM, "model.gguf"), ("models--kokoro", "config.json"))]))

    def start(self):
        """Start a runner and return it with the folders that are new."""
        before = set(self.temporary.iterdir())
        key, write = os.pipe()
        os.write(write, b"a" * 64)
        os.close(write)
        with os.fdopen(key), socket.create_server(("127.0.0.1", 0)) as listener:
            runner = self.enterContext(subprocess.Popen(
                [sys.executable, "-B", cuda.__file__, "kokoro:82m", str(self.root), str(self.root / "models.json")],
                env={**os.environ, "PYTHONPATH": str(self.root / "libraries"), "TMPDIR": str(self.temporary),
                     "BOUBOU_RUNNER_FD": str(key), "BOUBOU_RUNNER_SOCKET": str(listener.fileno())},
                pass_fds=(key, listener.fileno()), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, text=True))
        self.addCleanup(runner.kill)
        while line := runner.stdout.readline():
            if line == "starting\n":
                return runner, set(self.temporary.iterdir()) - before
        self.fail(runner.stderr.read())

    def test_a_start_removes_what_a_stopped_or_killed_start_left_and_keeps_others(self):
        # An older version made it, so nothing tells whether its runner still works.
        unknown = self.temporary / "boubou-qwen-unknown"
        unknown.mkdir()
        os.utime(unknown, (0, 0))
        for number in (signal.SIGTERM, signal.SIGKILL):
            with self.subTest(number=number):
                killed, left = self.start()
                killed.send_signal(number)
                killed.wait(timeout=10)
                # The copy of the espeak library is in the runner's folder too.
                self.assertEqual(len(left), 1)
                self.assertEqual(set(self.temporary.iterdir()), {unknown} | left)
                live, kept = self.start()
                self.assertEqual(set(self.temporary.iterdir()), {unknown} | kept)
                second, own = self.start()
                self.assertEqual(set(self.temporary.iterdir()), {unknown} | kept | own)
                for runner in (second, live):
                    _, errors = runner.communicate("\n", timeout=30)
                    self.assertEqual(errors, "over\n")
                self.assertEqual(set(self.temporary.iterdir()), {unknown})


# Stands in for a library. SIGTERM arrives during its import, which swallows the exception as NumPy's does.
SWALLOWS = """
import signal
try:
    signal.raise_signal(signal.SIGTERM)
except SystemExit:
    pass
"""


class EarlyStop(unittest.TestCase):
    """The real entries in their own processes. Only the libraries named here are stand-ins."""

    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        (self.root / "libraries").mkdir()
        (self.root / "tmp").mkdir()

    def check(self, library, script, mode, paths):
        (self.root / "libraries" / f"{library}.py").write_text(SWALLOWS)
        for path in paths:
            file = self.root / "cache" / path
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_bytes(b"fixture")
        key, write = os.pipe()
        os.write(write, b"a" * 64)
        os.close(write)
        with os.fdopen(key), socket.create_server(("127.0.0.1", 0)) as listener:
            runner = subprocess.run(
                [sys.executable, "-B", str(Path(cuda.__file__).with_name(script)), mode,
                 str(self.root / "cache"), *paths],
                env={**os.environ, "PYTHONPATH": str(self.root / "libraries"), "TMPDIR": str(self.root / "tmp"),
                     "BOUBOU_RUNNER_FD": str(key), "BOUBOU_RUNNER_SOCKET": str(listener.fileno())},
                pass_fds=(key, listener.fileno()), capture_output=True, text=True, timeout=30)
        self.assertEqual(runner.returncode, 128 + signal.SIGTERM, runner.stderr)
        self.assertEqual(list((self.root / "tmp").iterdir()), [])

    def test_parakeet(self):
        self.check("nano_parakeet", "cuda.py", "serve-transcription", [PrivateTranscription.path])

    def test_parakeet_after_the_load(self):
        (self.root / "libraries/nano_parakeet.py").write_text(
            "hf_hub_download = None\ndef from_pretrained(*args, **kwargs): pass\n")
        (self.root / "libraries/torch.py").write_text("def set_num_threads(count): pass\n")
        self.check("soundfile", "cuda.py", "serve-transcription", [PrivateTranscription.path])

    def test_whisper_on_a_mac(self):
        self.check("mlx_audio", "mac.py", "serve-transcription", [
            f"hub/{repo}/snapshots/{'a' * 40}/{count}-{index}"
            for repo, count in (("models--mlx-community--whisper-large-v3-turbo", 2),
                                ("models--openai--whisper-large-v3", 8))
            for index in range(count)])

    def test_pocket(self):
        pocket = cuda.voice.local_module("pocket_speech")
        paths = [pocket.relative_path(uri).as_posix() for uri in (pocket.WEIGHTS, pocket.ALBA, pocket.TOKENIZER)]
        for script in ("pocket_speech.py", "mac.py"):
            with self.subTest(script=script):
                self.check("pocket_tts", script, "serve-speech", paths)

    def test_the_previous_handler_returns(self):
        previous = signal.getsignal(signal.SIGTERM)
        with cuda.voice.exit_on_term():
            self.assertIsNot(signal.getsignal(signal.SIGTERM), previous)
        self.assertIs(signal.getsignal(signal.SIGTERM), previous)


class SpeechFields(unittest.TestCase):
    """The speech-only service, which checks a request in the same place as every other service."""

    def setUp(self):
        from starlette.testclient import TestClient

        self.read = []

        async def pcm(text, speaker):
            self.read.append(text)
            yield b"\0\0"

        pocket = cuda.voice.local_module("pocket_speech")
        with patch.object(pocket, "pcm_source", lambda *_: (pcm, lambda: True)):
            app = pocket.private_app(b"key", None, None, cuda.voice)
        self.client = TestClient(app, headers={"boubou-runner-key": "key", "content-type": "application/json"})

    def post(self, field, value):
        """Send the value as the JSON text it is given in."""
        return self.client.post("/v1/audio/speech", content=f'{{"input":"Hello.","{field}":{value}}}'.encode())

    def test_a_reading_control_that_does_nothing_is_refused_by_name(self):
        hint = (("null", '""', '" \\t"', '"auto"'), ('"en"', '"Auto"', '"auto,en"'))
        blank = (("null", '""', '" \\t"'), ('"happy"', '"auto"'))
        unset = (("null",), ("0", "0.7", "1", '""'))
        for field, (accepted, refused) in {
            "language": hint, "lang_code": hint, "emotion": blank, "style": blank,
            "sample_rate": (("null", "24000", "24000.0"), ("16000", "24000.5", '"24000"', "0")),
            "volume": (("null", "1", "1.0"), ("0", "0.5", '"1"')),
            "pitch": (("null", "0", "0.0", "-0.0"), ("1", "-2.5", '"0"', '""')),
            "temperature": unset, "top_p": unset, "seed": unset,
        }.items():
            for value in accepted:
                with self.subTest(field=field, value=value):
                    self.assertEqual(self.post(field, value).status_code, 200)
                    self.assertEqual(self.read.pop(), "Hello.")
            wrong = ("true", "false", "[]", "[null]", "{}", '{"a":1}', "9" * 400, "[" * 800 + "]" * 800)
            for value, code in [(value, "unsupported_parameter") for value in (*refused, *wrong)] + [
                    (value, "invalid_request") for value in ("NaN", "Infinity", "1e999")]:
                with self.subTest(field=field, value=value[:20]):
                    reply = self.post(field, value)
                    self.assertEqual(reply.status_code, 400)
                    error = reply.json()["error"]
                    self.assertEqual((error["type"], error["code"], error["param"]),
                                     ("invalid_request_error", code, field))
                    self.assertFalse(self.read)

    def test_other_fields_are_still_ignored(self):
        for field in ("metadata", "made_up"):
            for value in ("null", '"loud"', "2", '{"language":"en"}'):
                with self.subTest(field=field, value=value):
                    self.assertEqual(self.post(field, value).status_code, 200)
                    self.assertEqual(self.read.pop(), "Hello.")


class KokoroText(unittest.TestCase):
    """The pinned Kokoro handler in the full service, up to the call into the model. The runner has no
    voice for Chinese, Japanese or Hindi, and an English one says "Chinese letter" for each character."""

    def setUp(self):
        from queue import Queue
        import numpy as np
        from speech_to_speech.api.openai_realtime import server
        from speech_to_speech.pipeline.cancel_scope import CancelScope
        from speech_to_speech.STT.base_stt_handler import BaseSTTHandler
        from speech_to_speech.TTS.kokoro_handler import KokoroTTSHandler
        from starlette.testclient import TestClient

        self.spoken, read, prompts, stop = [], Queue(), Queue(), threading.Event()

        def pipeline(text, voice, speed):
            self.spoken.append((voice, text))
            yield "", "", np.full(2400, 0.5, dtype=np.float32)

        class Kokoro(KokoroTTSHandler):
            def setup(self):
                self.backend, self.device, self.blocksize, self.speed = "kokoro", "cpu", 512, 1.0
                self.voice = self._initial_voice = "af_heart"
                self.lang_code = self._initial_lang_code = "a"
                self.pipeline = pipeline

        self.voice = Kokoro(stop, read, Queue())
        self.line = Queue()
        model = SimpleNamespace(stop_event=stop, queue_in=prompts, queue_out=Queue(), process=None, _generate=None)
        self.unit = SimpleNamespace(
            handlers=[BaseSTTHandler(stop, Queue(), Queue()), model,
                      SimpleNamespace(queue_in=model.queue_out, queue_out=read), self.voice],
            text_prompt_queue=prompts, output_queue=self.voice.queue_out, session=None, cancel_scope=CancelScope())
        # The Qwen3-TTS handler imports PyTorch, which CI does not install.
        if not find_spec("torch"):
            sys.modules["torch"] = SimpleNamespace(Tensor=type("Tensor", (), {}))
            self.addCleanup(sys.modules.pop, "torch")
        with patch.object(server, "create_app", server.create_app):
            cuda.voice.order_replies(self.unit, self.line)
            cuda.voice.read_aloud()
            self.client = TestClient(server.create_app(pool=[self.unit], stop_event=stop))

    def test_a_stop_right_after_a_conversation_ends_the_question_whether_it_is_over(self):
        """The gateway asks as soon as the client leaves. The server cannot end before that answer."""
        from concurrent.futures import ThreadPoolExecutor
        from speech_to_speech.api.openai_realtime.pipeline_unit import NotifyingQueue, OutputSignal
        from speech_to_speech.api.openai_realtime.service import RealtimeService

        ending, release = threading.Event(), threading.Event()

        def end_session():
            ending.set()
            release.wait(5)

        # Kokoro takes about half a second to end a session. The other workers are not needed here.
        self.voice.on_session_end = end_session
        signal = OutputSignal()
        self.unit.output_queue = self.voice.queue_out = NotifyingQueue(signal=signal)
        self.unit.__dict__.update(
            index=0, input_queue=self.voice.queue_in, text_output_queue=NotifyingQueue(signal=signal),
            output_signal=signal, response_playing=threading.Event(), should_listen=threading.Event(),
            service=RealtimeService(text_prompt_queue=self.unit.text_prompt_queue))
        worker = threading.Thread(target=self.voice.run)
        worker.start()
        self.addCleanup(worker.join, 5)
        self.addCleanup(self.voice.stop_event.set)
        self.addCleanup(release.set)
        with self.client, ThreadPoolExecutor(1) as gateway:
            with self.client.websocket_connect("/v1/realtime") as conversation:
                self.assertEqual(conversation.receive_json()["type"], "session.created")
            self.assertTrue(ending.wait(5))
            answer = gateway.submit(self.client.get, "/private/idle")
            time.sleep(0.2)
            self.assertFalse(answer.done())
            self.voice.stop_event.set()
            release.set()
            self.assertEqual(answer.result(timeout=2).status_code, 503)

    def say(self, text, language=None, key="reply", **fields):
        from speech_to_speech.pipeline.messages import TTSInput

        self.spoken.clear()
        item = TTSInput(text=text, tts_language_code=language, response_key=key, **fields)
        audio = list(self.voice.process(item))
        self.assertEqual(item.text, text)
        return audio, [text for _, text in self.spoken]

    def test_a_conversation_leaves_out_what_the_voice_cannot_read(self):
        from speech_to_speech.pipeline.messages import AUDIO_RESPONSE_DONE, EndOfResponse

        with self.assertLogs(cuda.voice.__name__, "WARNING") as logs:
            # A detected reply language must not load a voice that the runner lacks.
            for number, language in enumerate((None, "en", "zh", "ja")):
                key = f"reply-{number}"
                self.assertEqual(self.say("你好，请开门。", language, key), ([], []))
                self.assertEqual(self.say("こんにちは、カタカナ。", language, key), ([], []))
                audio, spoken = self.say("Sure. 你好，请开门。", language, key)
                self.assertTrue(audio)
                self.assertEqual([re.findall(r"\w+", text) for text in spoken], [["Sure"]])
                self.assertEqual(list(self.voice.process(EndOfResponse(response_key=key))), [AUDIO_RESPONSE_DONE])
                self.assertEqual(self.say("Hello again.", None, "next")[1], ["Hello again."])
        self.assertEqual(len(logs.output), 4)
        self.assertFalse(re.search(r"[\u3000-\u9fff]|Sure", str(logs.output)))

    def test_a_conversation_leaves_out_every_script_that_the_voice_cannot_read(self):
        for number, text in enumerate((
                "안녕하세요.", "안녕하세요.", "Привет, мир!", "за\u0301мок и\u0306.", "مَرْحَبًا؟", "สวัสดีครับ ที่นี่", "नमस्ते, क्या हाल है?",
                "Η Αθήνα είναι η πόλη.", "שָׁלוֹם", "Բարև", "გამარჯობა", "வணக்கம்", "か\u3099")):
            with self.subTest(text=text), self.assertLogs(cuda.voice.__name__, "WARNING") as logs:
                self.assertEqual(self.say(text, "ko", f"reply-{number}"), ([], []))
                (spoken,) = self.say(f"Sure, 3 €. {text}", None, f"reply-{number}")[1]
                self.assertRegex(spoken, r"^Sure, 3 €\. [\s.,!?؟]*$")
                self.assertEqual(self.say("Hello again.", None, f"next-{number}")[1], ["Hello again."])
            self.assertEqual(len(logs.output), 1)
            self.assertNotRegex(str(logs.output), "Sure|[^\0-\x7f]")
        # A single Greek letter is a symbol, which the voice names.
        with self.assertNoLogs(cuda.voice.__name__, "WARNING"):
            for text in ("¿Qué tal? 12 €, cafe\u0301, Łódź, 5 µm, 1ª, ½, x², Ⅳ, Ｂ２, ①.", "Good 👍🏽 ❤️ 👩‍💻 1️⃣!", "٣ or ३ ฿?",
                         "The value of π is 3.14.", "Δx is 2 Ω and α is 5°.", "Turn 5 μΩ by Δθ, not π.", "12."):
                self.assertEqual(self.say(text)[1], [text])

    def test_an_exact_line_fails(self):
        from speech_to_speech.api.openai_realtime.service import RealtimeService
        from speech_to_speech.pipeline.events import ResponseFailedEvent
        from speech_to_speech.pipeline.messages import AUDIO_RESPONSE_DONE, GenerateResponseRequest

        service = RealtimeService(text_prompt_queue=self.unit.text_prompt_queue)
        config = service._state(service.register()).runtime_config
        for number, line in enumerate(("你好，请开门。", "Open the door, 小明, and come in.", "Привет.", "Say नमस्ते to her.")):
            self.line.put(line)
            self.unit.text_prompt_queue.put(
                GenerateResponseRequest(runtime_config=config, response=None, response_key=f"line-{number}"))
            with self.assertLogs(cuda.voice.__name__, "WARNING"):
                self.assertFalse(list(self.unit.handlers[1].process(self.unit.text_prompt_queue.get_nowait())))
                said = []
                while self.voice.queue_in.qsize():
                    said += self.voice.process(self.voice.queue_in.get_nowait())
            self.assertIsInstance(said[0], ResponseFailedEvent)
            self.assertEqual(said[1:], [AUDIO_RESPONSE_DONE])
        self.assertFalse(self.spoken)

    def test_an_http_reading_is_refused_only_without_anything_to_read(self):
        worker = threading.Thread(target=self.voice.run)
        worker.start()
        self.addCleanup(worker.join, 5)
        self.addCleanup(self.voice.stop_event.set)

        def post(text):
            self.spoken.clear()
            return self.client.post("/v1/audio/speech", json={"input": text, "response_format": "pcm"})

        for text in ("你好，请开门。", "こんにちは！", "안녕하세요.", "Привет!", "नमस्ते।", "สวัสดี"):
            reply = post(text)
            self.assertEqual((reply.status_code, reply.json()["error"]["code"], reply.json()["error"]["param"]),
                             (400, "invalid_input", "input"))
            self.assertFalse(self.spoken)
            # Nothing says what a reading leaves out, so one with a few such words is read as it is.
            for text in ("Say 你好 to greet a friend.", "Say Привет to greet a friend.", "π", "Hello again."):
                self.assertEqual(post(text).status_code, 200)
                self.assertEqual(self.spoken, [("af_heart", text)])


class QwenNumbers(unittest.TestCase):
    """The pinned Qwen3-TTS handler in the full service, up to the call into the model."""

    def setUp(self):
        # The handler imports PyTorch, which CI does not install.
        if not find_spec("torch"):
            sys.modules["torch"] = SimpleNamespace(Tensor=type("Tensor", (), {}))
            self.addCleanup(sys.modules.pop, "torch")

    def spoken(self, text, configured, recognized=None, http=False):
        """What the model gets for `text`, and what the terminal shows."""
        import numpy as np
        from queue import Queue
        from speech_to_speech.api.openai_realtime import server
        from speech_to_speech.pipeline.cancel_scope import CancelScope
        from speech_to_speech.pipeline.console import console
        from speech_to_speech.pipeline.messages import TTSInput
        from speech_to_speech.STT.base_stt_handler import BaseSTTHandler
        from speech_to_speech.TTS import qwen3_tts_handler
        from starlette.testclient import TestClient

        asked = []

        def generate(text, language, max_new_tokens, **options):
            asked.append((text, max_new_tokens))
            yield np.full(1600, 0.5, dtype=np.float32), 16000, None

        class Qwen(qwen3_tts_handler.Qwen3TTSHandler):
            def setup(self):
                self.speaker = self._initial_speaker = "Aiden"
                self.language, self.backend, self.model_name = configured, "faster", "CustomVoice"
                self.ref_text = self.ref_audio = self.instruct = None
                self.streaming_chunk_size, self.max_new_tokens, self.blocksize = 4, 1536, 512
                self.non_streaming_mode = False
                self.model = SimpleNamespace(config=SimpleNamespace(tts_model_type="custom_voice"),
                                             generate_custom_voice_streaming=generate)

        read, prompts, stop = Queue(), Queue(), threading.Event()
        voice = Qwen(stop, read, Queue())
        model = SimpleNamespace(stop_event=stop, queue_in=prompts, queue_out=Queue(), process=None, _generate=None)
        unit = SimpleNamespace(
            handlers=[BaseSTTHandler(stop, Queue(), Queue()), model,
                      SimpleNamespace(queue_in=model.queue_out, queue_out=read), voice],
            text_prompt_queue=prompts, output_queue=voice.queue_out, session=None, cancel_scope=CancelScope())
        with patch.object(server, "create_app", server.create_app), \
                patch.object(console, "print") as shown:
            cuda.voice.order_replies(unit, Queue())
            cuda.voice.read_aloud()
            client = TestClient(server.create_app(pool=[unit], stop_event=stop))
            if http:
                worker = threading.Thread(target=voice.run)
                worker.start()
                self.addCleanup(worker.join, 5)
                self.addCleanup(stop.set)
                self.assertEqual(client.post("/v1/audio/speech", json={"input": text}).status_code, 200)
            else:
                self.assertTrue(list(voice.process(
                    TTSInput(text=text, tts_language_code=recognized, response_key="reply"))))
        shown.assert_called_once_with(f"[green]ASSISTANT: {text}")
        # The limit on the length of the sound follows the longer text.
        ((said, limit),) = asked
        self.assertEqual(limit, voice._estimate_max_new_tokens(said))
        return said

    def test_only_english_speech_gets_digit_words(self):
        text, words = "Call 555-0142 or 555-0143.", (
            "Call five five five, zero one four two or five five five, zero one four three.")
        self.assertEqual(self.spoken(text, "english"), words)
        self.assertEqual(self.spoken(text, "english", http=True), words)
        # A Whisper entry follows the language it recognized. A typed message and a reading have none.
        self.assertEqual(self.spoken(text, "auto", "en"), words)
        for configured, recognized, http in (
                ("auto", "es", False), ("auto", None, False), ("auto", None, True), ("german", "en", False)):
            with self.subTest(configured=configured, recognized=recognized, http=http):
                self.assertEqual(self.spoken(text, configured, recognized, http), text)


class SharedVoice(unittest.TestCase):
    """`serve --share-voice` in the full service of mac.py, with the pinned Qwen3-TTS handler, up to the
    call into the models."""

    LIVE = {"Boubou-Shared-Voice": "live"}

    def setUp(self):
        # The handler imports PyTorch, which CI does not install. MLX runs on Macs only.
        if not find_spec("torch"):
            sys.modules["torch"] = SimpleNamespace(Tensor=type("Tensor", (), {}))
            self.addCleanup(sys.modules.pop, "torch")
        self.cleared = Mock()
        for name in ("mlx", "mlx.core", "mlx_audio", "mlx_audio.tts", "mlx_audio.tts.utils"):
            sys.modules[name] = ModuleType(name)
            self.addCleanup(sys.modules.pop, name)
        sys.modules["mlx"].core = sys.modules["mlx.core"]
        sys.modules["mlx.core"].clear_cache = self.cleared
        sys.modules["mlx_audio.tts.utils"].load_model = self.load

    def keep(self):
        """Clone a voice and share it."""
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = Path(folder.name).resolve()
        self.library, self.work, self.temporary = root / "library", root / "real", root / "temporary"
        for path in (self.library, self.work, self.temporary):
            path.mkdir()
        # As on macOS, where the temporary folder is behind a link.
        (root / "work").symlink_to(self.work)
        self.wav, self.words = self.library / "granny.wav", self.library / "granny.json"
        self.wav.write_bytes(b"RIFF a private recording")
        self.words.write_text(json.dumps({"text": "Private words.", "language": "de"}))
        return {"id": "shared-1a2b3c4d", "code": "de", "language": "german",
                "files": [self.pin(self.wav), self.pin(self.words)]}, root / "work"

    def pin(self, path):
        """The same as `Pinned::files` in Rust."""
        now = path.lstat()
        return {"path": str(path), "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
                "version": [now.st_ino, now.st_size, *divmod(now.st_mtime_ns, 10**9),
                            *divmod(now.st_ctime_ns, 10**9)]}

    def load(self, path):
        self.assertEqual(path, "base weights")
        self.encoder = SimpleNamespace(encoder_cache=["empty"],
                                       encoder_transformer=SimpleNamespace(make_cache=lambda: ["empty"]))
        self.decoder = SimpleNamespace(state=None)
        self.decoder.reset_streaming_state = lambda: setattr(self.decoder, "state", None)
        self.base = SimpleNamespace(config=SimpleNamespace(tts_model_type="base"), _icl_cache={},
                                    speech_tokenizer=SimpleNamespace(encoder_model=self.encoder, decoder=self.decoder),
                                    generate=self.clone, sample_rate=24000)
        return self.base

    def speak(self, text, *how):
        self.asked.append((text, *how))
        for _ in range(self.parts):
            yield SimpleNamespace(audio=self.sound, sample_rate=24000, token_count=12 / self.parts)
            self.during(text)

    def clone(self, text, ref_audio, ref_text, lang_code, **options):
        self.base._icl_cache[ref_audio] = ref_text
        self.encoder.encoder_cache, self.decoder.state = ["recording"], "speech"
        self.assertEqual(Path(ref_audio).stat().st_mode & 0o777, 0o600)
        return self.speak(text, "clone", Path(ref_audio).read_bytes(), ref_text, lang_code)

    def start(self):
        import mac
        import numpy as np
        from queue import Queue
        from speech_to_speech.api.openai_realtime import server
        from speech_to_speech.pipeline.cancel_scope import CancelScope
        from speech_to_speech.STT.base_stt_handler import BaseSTTHandler
        from speech_to_speech.TTS import qwen3_tts_handler
        from starlette.testclient import TestClient

        self.shared = mac.voice.Shared(*self.keep())
        self.parts = 1
        self.asked, self.during, self.sound = [], lambda text: None, np.full(24000, 0.5, dtype=np.float32)

        class Qwen(qwen3_tts_handler.Qwen3TTSHandler):
            def setup(self, model, scope):
                self.model, self.cancel_scope = model, scope
                self.speaker = self._initial_speaker = "Aiden"
                self.language, self.backend, self.model_name = "english", "mlx", "CustomVoice"
                self.ref_text = self.ref_audio = self.instruct = None
                self._initial_ref_audio = self._initial_ref_spk = self._initial_ref_rvq = None
                self.gen_kwargs, self.streaming_chunk_size, self.max_new_tokens = {}, 4, 1536
                self.xvec_only = self.parity_mode = False
                self.blocksize, self._mlx_ref_audio_cache, self._mlx_temp_ref_audio_files = 512, {}, set()

        self.stock = SimpleNamespace(
            config=SimpleNamespace(tts_model_type="custom_voice"),
            generate_custom_voice=lambda text, speaker, language, **_: self.speak(text, speaker, language))
        stop, scope, prompts = threading.Event(), CancelScope(), Queue()
        self.voice = Qwen(stop, Queue(), Queue(), (self.stock, scope))
        model = SimpleNamespace(stop_event=stop, queue_in=prompts, queue_out=Queue(), process=None, _generate=None)
        unit = SimpleNamespace(
            handlers=[BaseSTTHandler(stop, Queue(), Queue()), model,
                      SimpleNamespace(queue_in=model.queue_out, queue_out=self.voice.queue_in), self.voice],
            text_prompt_queue=prompts, output_queue=self.voice.queue_out, session=None, cancel_scope=scope)
        voices = {"voices": [{"id": name.lower(), "name": name} for name in ("Aiden", "Vivian")]}
        for change in (patch.multiple(mac, CLONER="qwen3-tts:0.6b-base", weights={"base": "base weights"}),
                       patch.object(mac.voice, "shared", self.shared),
                       patch.object(tempfile, "tempdir", str(self.temporary))):
            change.start()
            self.addCleanup(change.stop)
        create_app = server.create_app

        def ordered(pool, **options):
            mac.voice.order_replies(unit)
            return create_app(pool=pool, **options)

        with patch.object(server, "create_app", ordered), \
                patch.dict(os.environ, BOUBOU_PUBLIC_VOICES=json.dumps(voices)):
            mac.configure_server()
            self.app = server.create_app(pool=[unit], stop_event=stop)
        worker = threading.Thread(target=self.voice.run)
        worker.start()
        self.addCleanup(worker.join, 5)
        self.addCleanup(stop.set)
        self.answering = threading.Event()

        async def noticed(scope, receive, send):
            async def sent(message):
                await send(message)
                self.answering.set()
            await self.app(scope, receive, sent)

        self.client = TestClient(noticed)

    def read(self, text="Hello there.", headers=LIVE, **fields):
        return self.client.post("/v1/audio/speech", headers=headers,
                                json={"input": text, "voice": "shared-1a2b3c4d", **fields})

    def refused(self, reply):
        self.assertEqual(reply.status_code, 409, reply.text)
        self.assertEqual(reply.json(), {"error": {
            "type": "conflict_error", "code": "voice_unavailable", "param": "voice",
            "message": "This voice is no longer available. Choose another from /v1/audio/voices."}})

    def cleared_up(self):
        """Nothing of the recording or its words is left in the runner's memory or on the disk."""
        deadline = time.monotonic() + 5
        while self.shared.kept and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertFalse(self.shared.kept)
        self.assertIsNone(self.shared.clone)
        self.assertEqual([*self.work.iterdir(), *self.temporary.iterdir()], [])
        self.assertIs(self.voice.model, self.stock)
        self.assertEqual((self.voice.speaker, self.voice.language), ("Aiden", "english"))
        self.assertEqual((self.voice.ref_audio, self.voice.ref_text, self.voice._mlx_ref_audio_cache),
                         (None, None, {}))
        if hasattr(self, "base"):
            self.assertEqual((self.base._icl_cache, self.encoder.encoder_cache, self.decoder.state),
                             ({}, ["empty"], None))

    def test_it_reads_in_its_language_and_leaves_nothing_behind(self):
        self.start()
        self.assertEqual(self.read(voice="vivian").status_code, 200)
        for stream in (False, True):
            self.cleared.reset_mock()
            reply = self.read("The first sentence. The second sentence.", stream=stream, strict_voice=True)
            self.assertEqual((reply.status_code, reply.headers["Boubou-Voice"]), (200, "shared-1a2b3c4d"))
            self.assertGreater(len(reply.content), 44)
            # The client has the whole reading, so everything is already gone.
            self.assertFalse(self.shared.kept)
            self.cleared.assert_called_once_with()
            self.cleared_up()
        self.assertEqual(self.read(voice="vivian").status_code, 200)
        self.assertEqual(self.read(voice="aiden").status_code, 200)
        clone = ("clone", b"RIFF a private recording", "Private words.", "german")
        self.assertEqual(self.asked, [
            ("Hello there.", "Vivian", "auto"), *[("The first sentence.", *clone), ("The second sentence.", *clone)] * 2,
            ("Hello there.", "Vivian", "auto"), ("Hello there.", "Aiden", "auto")])

    def test_without_the_gateways_word_its_id_is_unknown(self):
        self.start()
        for headers in ({}, {"Boubou-Shared-Voice": "yes"}):
            for voice in ("shared-1a2b3c4d", "never-listed", "granny"):
                reply = self.read(headers=headers, voice=voice)
                self.assertEqual((reply.status_code, reply.headers["Boubou-Voice"]), (200, "aiden"))
                reply = self.read(headers=headers, voice=voice, strict_voice=True)
                self.assertEqual((reply.status_code, reply.json()["error"]["code"]), (400, "voice_not_found"))
        # Its real name stays unknown to the clients that may use it.
        self.assertEqual(self.read(voice="granny", strict_voice=True).json()["error"]["code"], "voice_not_found")
        self.assertEqual({how for _, how, _ in self.asked}, {"Aiden"})
        self.assertFalse(hasattr(self, "base"))

    def test_changed_files_end_it_before_any_audio(self):
        def again(path):
            """The same bytes in another file."""
            copy = path.with_name("copy")
            copy.write_bytes(path.read_bytes())
            copy.replace(path)

        def link():
            self.wav.rename(self.library / "real.wav")
            self.wav.symlink_to(self.library / "real.wav")

        changes = {
            "recorded again": lambda: self.wav.write_bytes(b"RIFF another recording!!"),
            "the same recording in another file": lambda: again(self.wav),
            "the same words in another file": lambda: again(self.words),
            "changed words": lambda: self.words.write_text('{"text": "Other words.", "language": "en"}'),
            "renamed": lambda: self.wav.rename(self.library / "grandma.wav"),
            "missing": lambda: self.words.unlink(),
            "behind a link": link,
        }
        for name, change in changes.items():
            for fields in ({}, {"stream": True}, {"strict_voice": True}):
                with self.subTest(name, **fields):
                    self.start()
                    change()
                    self.refused(self.read(**fields))
                    self.cleared_up()
                    self.assertEqual(self.asked, [])
                    # It stays refused, and other voices still read.
                    self.refused(self.read(**fields))
                    self.assertEqual(self.read(voice="aiden").status_code, 200)

    def test_only_the_checked_bytes_are_read(self):
        """The identity can match while the content does not, as when the files change after the check."""
        self.start()
        self.shared.files[1]["sha256"] = "0" * 64
        self.refused(self.read())
        self.cleared_up()
        self.assertEqual(self.asked, [])

    def test_a_change_between_two_sentences_stops_the_reading(self):
        for stream in (False, True):
            with self.subTest(stream=stream):
                self.start()

                def during(text):
                    if stream:
                        self.assertTrue(self.answering.wait(5))
                    self.wav.write_bytes(b"RIFF another recording!!")

                self.during = during
                if stream:
                    # The connection breaks off, so no client takes the first sentence for the whole text.
                    with self.assertRaisesRegex(RuntimeError, "^The reading failed.$"):
                        self.read("The first sentence. The second sentence.", stream=True)
                else:
                    self.refused(self.read("The first sentence. The second sentence."))
                self.cleared_up()
                self.assertEqual([text for text, *_ in self.asked], ["The first sentence."])
                self.refused(self.read())

    def test_a_failed_reading_leaves_nothing_behind(self):
        def fail(text):
            raise ValueError("Private words. granny")

        self.start()
        self.during = fail
        with self.assertLogs() as logs:
            reply = self.read()
        self.assertEqual((reply.status_code, reply.json()["error"]["code"]), (500, "inference_failed"))
        self.assertNotRegex("".join(logs.output) + reply.text, "rivate|granny|library|shared.wav")
        self.cleared_up()
        # The voice itself is still the same.
        self.during = lambda text: None
        self.assertEqual(self.read().status_code, 200)

    def test_a_departed_client_leaves_nothing_behind(self):
        import asyncio

        self.start()
        speaking, left = threading.Event(), threading.Event()

        def during(text):
            speaking.set()
            left.wait(5)

        self.during = during
        body = json.dumps({"input": "The first sentence. The second sentence.", "voice": "shared-1a2b3c4d", "stream": True}).encode()

        async def leave():
            messages = [{"type": "http.request", "body": body, "more_body": False}]

            async def receive():
                if messages:
                    return messages.pop()
                await asyncio.to_thread(speaking.wait, 5)
                return {"type": "http.disconnect"}

            async def send(message):
                pass

            await self.app({"type": "http", "method": "POST", "path": "/v1/audio/speech", "query_string": b"",
                            "headers": [(b"content-type", b"application/json"), (b"boubou-shared-voice", b"live")]},
                           receive, send)

        asyncio.run(asyncio.wait_for(leave(), 10))
        left.set()
        self.cleared_up()
        self.assertEqual([text for text, *_ in self.asked], ["The first sentence."])
        self.during = lambda text: None
        self.assertEqual(self.read(voice="aiden").status_code, 200)
        self.assertEqual(self.asked[-1], ("Hello there.", "Aiden", "auto"))

    def test_what_cannot_be_cleared_is_never_read_again(self):
        import mac

        self.start()
        self.cleared.side_effect = RuntimeError
        self.refused(self.read())
        self.refused(self.read())
        self.assertEqual(len(self.asked), 1)
        # Only Boubou, which then replaces the runner, can still clear it for certain.
        with patch.object(mac.voice, "IDLE_PATIENCE", 0.2):
            self.assertEqual(self.forget(), 503)
        self.cleared.side_effect = None
        self.assertEqual(self.read(voice="aiden").status_code, 200)
        self.cleared_up()
        self.assertEqual(self.forget(), 204)

    def forget(self):
        """Withdraw the voice as the gateway does, and return the runner's answer."""
        from starlette.testclient import TestClient

        return TestClient(self.app).post("/private/forget").status_code

    def withdraw_during(self, text):
        """While the voice speaks, withdraw the shared one and keep what the runner answers."""
        if not self.shared.gone:
            self.withdrawing = threading.Thread(target=lambda: self.answers.append(self.forget()))
            self.withdrawing.start()
            deadline = time.monotonic() + 5
            while not self.shared.gone and time.monotonic() < deadline:
                time.sleep(0.01)

    def withdrawn(self):
        self.withdrawing.join(5)
        self.assertEqual(self.answers, [204])
        # The runner has answered, so everything is already gone.
        self.assertFalse(self.shared.kept)
        self.cleared_up()

    def test_withdrawing_it_stops_its_reading_in_a_sentence_or_after_one(self):
        for parts in (1, 100):
            for stream in (False, True):
                with self.subTest(parts=parts, stream=stream):
                    self.start()
                    self.answers, heard = [], []
                    self.parts = parts

                    def during(text):
                        heard.append(text)
                        if stream:
                            self.assertTrue(self.answering.wait(5))
                        self.withdraw_during(text)
                        time.sleep(0.01)

                    self.during = during
                    text = "The first sentence. The second sentence."
                    if stream:
                        with self.assertRaisesRegex(RuntimeError, "^The reading failed.$"):
                            self.read(text, stream=True)
                    else:
                        self.refused(self.read(text))
                    self.withdrawn()
                    self.assertEqual([text for text, *_ in self.asked], ["The first sentence."])
                    self.assertLess(len(heard), 50)
                    # No request gets it again, and other voices still read.
                    self.refused(self.read(strict_voice=True))
                    self.parts = 1
                    self.assertEqual(self.read(voice="aiden").status_code, 200)

    def test_withdrawing_it_waits_for_no_client(self):
        import asyncio

        self.start()
        body = json.dumps({"input": "The first sentence. The second sentence.", "voice": "shared-1a2b3c4d",
                           "stream": True}).encode()

        async def stuck():
            messages, blocked = [{"type": "http.request", "body": body, "more_body": False}], asyncio.Event()

            async def receive():
                return messages.pop() if messages else await asyncio.Event().wait()

            async def send(message):
                if message.get("body"):
                    blocked.set()
                    await asyncio.Event().wait()

            reading = asyncio.create_task(self.app(
                {"type": "http", "method": "POST", "path": "/v1/audio/speech", "query_string": b"",
                 "headers": [(b"content-type", b"application/json"), (b"boubou-shared-voice", b"live")]},
                receive, send))
            await asyncio.wait_for(blocked.wait(), 5)
            # The voice fills its queue and waits.
            await asyncio.sleep(0.3)
            self.assertTrue(self.shared.kept)
            started = time.monotonic()
            answer = await asyncio.to_thread(self.forget)
            self.assertLess(time.monotonic() - started, 2)
            reading.cancel()
            return answer

        self.assertEqual(asyncio.run(stuck()), 204)
        self.cleared_up()

    def test_withdrawing_it_disturbs_no_other_reading(self):
        self.start()
        self.answers = []
        whole = self.read("The first sentence. The second sentence.", voice="vivian").content
        self.during = self.withdraw_during
        reply = self.read("The first sentence. The second sentence.", voice="vivian")
        self.assertEqual((reply.status_code, reply.content), (200, whole))
        self.withdrawing.join(5)
        self.assertEqual(self.answers, [204])

    def test_withdrawing_it_while_its_files_are_opened_waits_until_they_are_cleared(self):
        import mac

        self.start()
        lstat, early = os.lstat, []

        def opening(path):
            if not self.shared.gone and not early:
                self.answers = []
                self.withdraw_during("")
                self.withdrawing.join(0.3)
                early.extend(self.answers or ["none"])
            return lstat(path)

        with patch.object(mac.voice.os, "lstat", opening):
            self.refused(self.read())
        self.withdrawn()
        self.assertEqual(early, ["none"])
        self.assertEqual(self.asked, [])

    def test_a_later_runner_refuses_a_withdrawn_voice(self):
        self.start()
        self.refused(self.read(headers={"Boubou-Shared-Voice": "withdrawn"}))
        self.assertFalse(self.shared.kept)
        self.assertEqual(self.asked, [])

    def test_a_stop_ends_the_wait_for_clearing(self):
        self.start()
        self.shared.kept = True
        self.voice.stop_event.set()
        started = time.monotonic()
        self.assertEqual(self.forget(), 503)
        self.assertLess(time.monotonic() - started, 2)


class Options(unittest.TestCase):
    def test_phonon_speaks_each_sentence_with_a_short_silence_after_it(self):
        with tempfile.TemporaryDirectory() as folder, patch.dict(os.environ):
            root = Path(folder)
            (root / "work").mkdir()
            (root / "models.json").write_text(json.dumps([
                {"path": f"hub/{repo}/snapshots/pinned/{name}", "profiles": ["phonon:31m-en"]}
                for repo, name in ((cuda.LLM, "model.gguf"), ("models--gradium--phonon-31m-en", "config.json"))]))
            options, _ = cuda.arguments("phonon:31m-en", root / "cache", root / "models.json", root / "work")
        self.assertEqual(options[options.index("--stream_batch_sentences") + 1], "1")
        self.assertEqual(options[options.index("--phonon_tts_max_trailing_silence_ms") + 1], "120")

    def test_a_kokoro_preset_starts_with_its_voice_and_a_chosen_one_still_wins(self):
        option, model = cuda.voice.option, "kokoro:82m"
        mlx = "models--mlx-community--"
        for prepare, repo, suffix, others in (
                (cuda.voice.arguments, mlx + "Kokoro-82M-bf16", "safetensors",
                 [(mlx + "parakeet-tdt-0.6b-v3", "config.json"), (mlx + "Qwen3.5-4B-4bit", "config.json")]),
                (lambda *args: cuda.arguments(*args)[0], "models--hexgrad--Kokoro-82M", "pt",
                 [(cuda.LLM, "model.gguf")])):
            with self.subTest(repo), tempfile.TemporaryDirectory() as folder, patch.dict(os.environ), \
                    patch.object(cuda.voice, "__file__", str(Path(folder, "voice.py"))):
                root = Path(folder)
                (root / "models.json").write_text(json.dumps([
                    {"path": f"hub/{name}/snapshots/pinned/{file}", "profiles": [model]}
                    for name, file in [*others, (repo, "config.json")]]))
                voices = root / f"cache/hub/{repo}/snapshots/pinned/voices"
                voices.mkdir(parents=True)
                for name in ("af_sky", "bf_emma", "ef_dora"):
                    (voices / f"{name}.{suffix}").touch()

                def start(**preset):
                    preset = {"id": model, "tts": model, "stt": "parakeet-tdt-0.6b-v3", "llm": "Qwen3.5-4B-4bit", **preset}
                    (root / "runtimes.json").write_text(json.dumps([preset]))
                    with tempfile.TemporaryDirectory(dir=root) as work:
                        return prepare(model, root / "cache", root / "models.json", Path(work))

                plain = start()
                self.assertEqual(plain.count("--kokoro_voice"), 1)
                self.assertEqual(Path(option(plain, "--kokoro-voice")).name, f"af_heart.{suffix}")
                for name, language in (("af_sky", "a"), ("bf_emma", "b")):
                    options = start(voice=name)
                    self.assertEqual(Path(option(options, "--kokoro-voice")).name, f"{name}.{suffix}")
                    self.assertEqual(option(options, "--kokoro-lang-code"), language)
                    # run() puts the options of --voice after these.
                    self.assertEqual(option([*options, "--kokoro_voice", "am_adam"], "--kokoro-voice"), "am_adam")
                # No preset hears Spanish, and the last file is missing.
                for name in ("ef_dora", "af_missing"):
                    with self.assertRaisesRegex(ValueError, f"{model} cannot start with the voice {name}"):
                        start(voice=name)

    def test_a_preset_voice_reaches_each_engine_that_has_it(self):
        def start(tts, name, path="model"):
            speech = cuda.TTS[tts.split(":")[0]](path)
            return cuda.voice.preset_voice({"id": tts, "tts": tts, "voice": name}, speech)

        pocket = "pocket-tts:english_2026-10", "languages/english_2026-10/embeddings/alba.safetensors"
        self.assertEqual(start("qwen3-tts:0.6b-customvoice", "Ryan"), ["--qwen3_tts_speaker", "Ryan"])
        self.assertEqual(start("phonon:31m-en", "Old Mortlake"), ["--phonon_tts_voice", "Old Mortlake"])
        self.assertEqual(start(pocket[0], "alba", pocket[1]), [])
        # The preset does not download this voice, and MMS has only one.
        for tts, name, path in ((pocket[0], "marius", pocket[1]), ("mms-tts:eng", "alba", "model")):
            with self.assertRaisesRegex(ValueError, f"{tts} cannot start with the voice {name}"):
                start(tts, name, path)


class ModelMetadata(unittest.TestCase):
    def test_every_advertised_profile_and_voice_has_assets(self):
        catalog = lock_models.CATALOG
        sources = lock_models.SOURCES
        owners = {source["profile"] for source in [*sources["mac"], *sources["shared"]] if "profile" in source}
        owners |= {f"pocket-tts:{config}" for config in lock_models.POCKET_CONFIGS}
        self.assertLessEqual(set(lock_models.WHISPER_PROFILES), owners)
        owners |= set(lock_models.WHISPER_PROFILES.values())
        self.assertEqual(sorted(catalog["profiles"]), sorted(owners))
        runtimes = json.loads((Path(lock_models.__file__).parent / "runtimes.json").read_text())
        self.assertLessEqual({preset["tts"] for preset in runtimes}, owners)

        for name in ("profiles", "kokoro", "supertonic", "pocket"):
            self.assertEqual(len(catalog[name]), len(set(catalog[name])), name)
        for name, key in (("phonon", "name"), ("phonon", "id"), ("pocket_languages", "config")):
            values = [entry[key] for entry in catalog[name]]
            self.assertEqual(len(values), len(set(values)), (name, key))
        # Every stock config has a language, and starts with a voice that Boubou offers.
        self.assertEqual({config.split("_")[0] for config in lock_models.POCKET_CONFIGS}, set(lock_models.POCKET_VOICES))
        self.assertLessEqual(set(lock_models.POCKET_VOICES.values()), set(catalog["pocket"]))

        def files(group, profile):
            return set().union(*(lock_models.file_names(source) for source in sources[group]
                                 if source.get("profile") == profile))

        self.assertLessEqual({f"voice_styles/{voice}.json" for voice in catalog["supertonic"]},
                             files("shared", "supertonic:3"))
        self.assertLessEqual({f"voices/{voice['id']}.safetensors" for voice in catalog["phonon"]},
                             files("shared", "phonon:31m-en"))
        self.assertLessEqual({f"voices/{voice}.safetensors" for voice in catalog["kokoro"]},
                             files("mac", "kokoro:82m"))
        # Without Whisper, Linux hears no Hindi, Japanese or Mandarin.
        self.assertEqual({f"voices/{voice}.pt" for voice in catalog["kokoro"] if voice[0] not in "hjz"},
                         {name for name in files("linux", "kokoro:82m") if name.startswith("voices/")})

    def test_every_source_is_pinned_and_spelled_correctly(self):
        groups = {name: group for name, group in lock_models.SOURCES.items()
                  if name not in ("revisions", "whisper_profiles")}
        for name, group in groups.items():
            repos = [source["repo"] for source in group]
            self.assertEqual(len(repos), len(set(repos)), name)
            for source in group:
                self.assertEqual("voices" in source, "voice_file" in source)
                if "voices" in source:
                    self.assertIn("files", source)
                if "files" in source:
                    self.assertTrue(lock_models.file_names(source), source["repo"])
                self.assertLessEqual(set(source), {"repo", "profile", "files", "voices", "voice_file", "component",
                                                   "attribution"}, source["repo"])
        used = {source["repo"] for group in groups.values() for source in group}
        self.assertEqual(used | {lock_models.POCKET}, set(lock_models.REVISIONS))
        for repo, revision in lock_models.REVISIONS.items():
            self.assertRegex(revision, r"\A[0-9a-f]{40}\Z", repo)

    def test_mac_whisper_components_preserve_records_and_clone_owners(self):
        control = {"path": "other/voice", "url": "voice-url", "size": 1, "sha256": "voice-hash",
                   "profile": "kokoro:82m"}
        originals = []

        def snapshot(repo, revision, directory, profile, only=None):
            if repo not in ("mlx-community/whisper-large-v3-turbo", "openai/whisper-large-v3"):
                return iter([])
            records = [{"path": f"{directory}/{name}", "url": f"https://example.invalid/{repo}/{name}",
                        "size": 1, "sha256": "digest"} for name in sorted(only)]
            originals.extend(records)
            return iter(records)

        with patch.object(lock_models, "snapshot", side_effect=snapshot):
            files = lock_models.with_cloning(lock_models.with_whisper_profiles([control]))

        profiles = list(lock_models.WHISPER_PROFILES.values())
        expected = [{**{k: v for k, v in control.items() if k != "profile"},
                     "profiles": ["kokoro:82m", lock_models.WHISPER_PROFILES["kokoro:82m"]]}]
        expected.extend({**record, "profiles": [*profiles, lock_models.CLONE]} for record in originals)
        self.assertEqual([{k: v for k, v in file.items() if k != "components"} for file in files], expected)
        self.assertEqual(len(originals), 12)
        self.assertEqual({file["path"].split("/")[1] for file in originals},
                         {"models--mlx-community--whisper-large-v3-turbo", "models--openai--whisper-large-v3"})
        self.assertNotIn("components", files[0])
        for file in files[1:]:
            if file["path"].endswith("/README.md"):
                self.assertNotIn("components", file)
            else:
                self.assertEqual(file["components"], ["stt"])

    def test_cuda_and_pocket_components_preserve_records_and_owners(self):
        pocket = lock_models.POCKET
        configs = ("english_2026-10", "english_2026-09")
        revision = lock_models.POCKET_VOICE_REVISION

        def entry(path, profile=None):
            item = {"path": path, "url": "https://example.invalid/" + path, "size": 1, "sha256": "digest"}
            if profile:
                item["profile"] = profile
            return item

        def snapshot(repo, rev, directory, profile, only=None):
            if repo == pocket:
                return iter(entry(f"{directory}/{name}", profile) for name in sorted(only))
            return iter([entry(f"{directory}/fixture", profile)])

        text = f"weights_path: hf://{pocket}/shared/model@shared-rev\n"
        with (patch.object(lock_models, "snapshot", side_effect=snapshot),
              patch.object(lock_models, "pocket_configs", return_value={config: text for config in configs}),
              patch.object(lock_models, "POCKET_CONFIGS", configs),
              patch.object(lock_models, "POCKET_PRESETS", ("alba", "marius"))):
            pocket_files = list(lock_models.pocket())

        voice_dir = f"hub/models--{pocket.replace('/', '--')}/snapshots/{revision}"
        model_dir = f"hub/models--{pocket.replace('/', '--')}/snapshots/shared-rev"
        license_dir = f"licenses/{pocket}/{revision}"
        expected_pocket = []
        for config in sorted(configs):
            base = f"pocket-tts:{config}"
            expected_pocket.extend([
                entry(f"{voice_dir}/languages/{config}/embeddings/alba.safetensors", base),
                entry(f"{voice_dir}/languages/{config}/embeddings/marius.safetensors", base + "/marius"),
            ])
        expected_pocket.extend(entry(f"{model_dir}/shared/model", f"pocket-tts:{config}") for config in configs)
        expected_pocket.extend(entry(f"{license_dir}/README.md", f"pocket-tts:{config}") for config in configs)
        self.assertEqual([{k: v for k, v in item.items() if k != "components"} for item in pocket_files],
                         expected_pocket)
        self.assertTrue(all(item.get("components") == ["tts"] for item in pocket_files[:-len(configs)]))
        self.assertTrue(all("components" not in item for item in pocket_files[-len(configs):]))

        extra = entry("other/unclassified", "other:voice")
        with (patch.object(lock_models, "snapshot", side_effect=snapshot),
              patch.object(lock_models, "shared", return_value=[*pocket_files, extra])):
            files = lock_models.cuda()

        everyone = sorted({item["profile"] for item in expected_pocket + [extra]
                           if "/" not in item["profile"]} | {"kokoro:82m"})
        revisions = lock_models.REVISIONS
        expected_cuda = [
            entry(f"hub/models--nvidia--parakeet-tdt-0.6b-v3/snapshots/{revisions['nvidia/parakeet-tdt-0.6b-v3']}/fixture"),
            entry(f"hub/models--unsloth--Qwen3.5-4B-GGUF/snapshots/{revisions['unsloth/Qwen3.5-4B-GGUF']}/fixture"),
            entry(f"hub/models--hexgrad--Kokoro-82M/snapshots/{revisions['hexgrad/Kokoro-82M']}/fixture",
                  "kokoro:82m"),
            entry(f"licenses/Qwen/Qwen3.5-4B/{revisions['Qwen/Qwen3.5-4B']}/fixture"),
            *expected_pocket,
            extra,
        ]
        for item in expected_cuda:
            profile = item.pop("profile", None)
            item["profiles"] = [profile] if profile else everyone
        self.assertEqual([{k: v for k, v in item.items() if k != "components"} for item in files], expected_cuda)
        self.assertEqual([item["components"] for item in files[:3]], [["stt"], ["llm"], ["tts"]])
        self.assertNotIn("components", files[3])
        self.assertEqual(files[4:-1], [
            {**{k: v for k, v in item.items() if k != "profile"},
             "profiles": [item["profile"]], **({"components": item["components"]} if "components" in item else {})}
            for item in pocket_files
        ])
        self.assertNotIn("components", files[-1])


# Each invocation is a real child with its own listening socket. Record synthetic
# requests outside its working directory so the test can check cleanup.
SERVER = r'''
import json, os, select, sys, time
from http.server import BaseHTTPRequestHandler
from pathlib import Path
from socketserver import UnixStreamServer

record = Path(sys.argv[sys.argv.index("-m") + 1])
host = sys.argv[sys.argv.index("--host") + 1]
assert sys.dont_write_bytecode
assert host.endswith(".sock") and "--port" not in sys.argv
assert sys.argv[sys.argv.index("--cache-ram") + 1] == "0"
assert not any("PRIVATE" in value for value in [*sys.argv, *os.environ.values()])
assert os.environ["CUDA_VISIBLE_DEVICES"] == "0"
assert os.environ["CUDA_CACHE_PATH"].endswith("/.nv/ComputeCache") and "HOME" not in os.environ
work = Path.cwd()
assert work.stat().st_mode & 0o777 == 0o700
record.write_text(json.dumps([os.getpid(), str(work), host]) + "\n")
print("PRIVATE " + str(record), file=sys.stderr, flush=True)
if record.name == "moved":
    work.rename(record.parent / "original")
    work.mkdir(mode=0o700)
    (work / "keep").touch()
    sys.exit(7)
if record.name == "exit":
    sys.exit(7)

class Handler(BaseHTTPRequestHandler):
    def reply(self, body, status=200):
        self.send_response_only(status)
        if status == 307:
            self.send_header("Location", "http://localhost/redirected")
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(body).encode())

    def do_GET(self):
        if self.path == "/props":
            with record.open("a") as log:
                print(json.dumps([self.path, dict(self.headers), None]), file=log)
            if record.name == "no-props":
                return self.reply({"error": {"message": "PRIVATE"}}, 404)
            return self.reply({"default_generation_settings": {"n_ctx": 8192}, "total_slots": 1})
        assert self.path == "/health"
        assert not work.exists()
        if record.name == "stalled":
            time.sleep(20)
        if record.name == "redirect":
            return self.reply("PRIVATE", 307)
        if record.name == "broken":
            return self.reply({"status": "PRIVATE"})
        if not hasattr(self.server, "loaded"):
            self.server.loaded = True
            return self.reply({}, 503)
        self.reply({"status": "ok"})

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        with record.open("a") as log:
            print(json.dumps([self.path, dict(self.headers), body]), file=log)
        # Like the pinned model's template, refuse a conversation without a user message or with a
        # later system message. Also refuse one that ends with a reply, which llama-server would continue.
        items = body.get("input", body.get("messages"))
        if not isinstance(items, str) and (not any(item.get("role") == "user" for item in items)
                                           or any(item.get("role") == "system" for item in items[1:])
                                           or items[-1].get("role") == "assistant"):
            return self.reply({"error": {"message": "PRIVATE"}}, 500)
        if self.path == "/v1/responses/input_tokens":
            if record.name == "count-error":
                return self.reply({"error": {"message": "PRIVATE"}}, 500)
            if "slow count" in str(body) and select.select([self.connection], [], [], 1.5)[0]:
                return
            # One token per code point of the canonical body, never per UTF-8 byte.
            tokens = len(json.dumps(body, ensure_ascii=False, sort_keys=True))
            return self.reply({"object": "response.input_tokens", "input_tokens": tokens})
        if record.name == "bad-warmup":
            return self.reply({"error": {"message": "PRIVATE"}}, 400)
        if record.name == "failed-warmup":
            return self.reply({"status": "failed", "error": {"message": "PRIVATE"}})
        if record.name == "post-redirect":
            return self.reply("PRIVATE", 307)
        if body.get("stream"):
            if "drop reply" in str(body):
                return
            # A request joins turns without an answer in one item.
            if "slow reply" in str(items[-1]) and "Next words" not in str(items[-1]):
                # Like llama-server, stop working for a client that has left.
                if select.select([self.connection], [], [], 1.5)[0]:
                    return
            self.send_response_only(200)
            self.send_header("Content-Type", "text/event-stream")
            if "broken chunk" in str(body):
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()
                self.wfile.write(b"PRIVATE\r\n")
                return
            self.end_headers()
            if "fail reply" in str(body):
                self.wfile.write(b'data: {"type":"error","message":"PRIVATE"}\n\n')
            elif record.name == "action" and "json_schema" in body:
                response = {"status": "completed", "output": [{
                    "type": "message", "id": "msg_action", "role": "assistant", "status": "completed",
                    "content": [{"type": "output_text", "text": '{"follow":{}}', "annotations": []}],
                }], "usage": {"input_tokens": 100, "output_tokens": 5, "total_tokens": 105}}
                self.wfile.write(("data: " + json.dumps({"type": "response.completed", "response": response}) + "\n\n").encode())
            elif record.name == "sentences":
                call = {"type": "function_call", "id": "f", "call_id": "c", "status": "completed",
                        "name": body["tools"][0]["name"], "arguments": "{}"}
                usage = {"input_tokens": 9, "output_tokens": 9, "total_tokens": 18}
                for event in (*({"type": "response.output_text.delta", "delta": char}
                                for char in "Sure. I will look. Dr. Li has it! One"),
                              {"type": "response.output_item.done", "output_index": 0, "item": call},
                              {"type": "response.completed", "response": {
                                  "status": "completed", "output": [call], "usage": usage}}):
                    self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
            elif record.name in ("limited", "partial"):
                # A reply of 300 tokens or a private call of 600. Like b11960, stop it early where needed and still
                # report completed.
                settings = ("stream", "temperature", "max_output_tokens")
                prompt = {key: value for key, value in body.items() if key not in settings}
                tokens = len(json.dumps(prompt, ensure_ascii=False, sort_keys=True))
                used = min(600 if "json_schema" in body else 300, body.get("max_output_tokens", 8192), 8192 - tokens)
                text = "Hi" if record.name == "limited" else "Hi </l"
                if "json_schema" in body:
                    text = json.dumps({"follow": {"note": "a" * 600}})
                    if "Which way?" in str(items[-1]):
                        text = '{"?":"Take the second' + (' street."}' if used == 600 else "")
                item = {"type": "message", "id": "m", "role": "assistant", "status": "completed",
                        "content": [{"type": "output_text", "text": text, "annotations": []}]}
                if body.get("tools"):
                    item = {"type": "function_call", "id": "f", "call_id": "c", "status": "completed",
                            "name": body["tools"][0]["name"], "arguments": "{}"}
                else:
                    delta = {"type": "response.output_text.delta", "delta": text}
                    self.wfile.write(("data: " + json.dumps(delta) + "\n\n").encode())
                usage = {"input_tokens": tokens, "output_tokens": used, "total_tokens": tokens + used}
                for event in ({"type": "response.output_item.done", "output_index": 0, "item": item},
                              {"type": "response.completed", "response": {
                                  "status": "completed", "output": [item], "usage": usage}}):
                    if "Report the cut" in str(body) and used < 300 and "response" in event:
                        event["type"] = "response.incomplete"
                        event["response"].update(status="incomplete",
                                                 incomplete_details={"reason": "max_output_tokens"})
                    self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
            elif record.name == "examples":
                # What server/http/realtime-examples.json lets the model write.
                script = json.loads(record.with_suffix(".json").read_text())
                if call := script.get("call"):
                    item = {"type": "function_call", "id": "f", "call_id": "call_1", "status": "completed",
                            "name": call["name"], "arguments": json.dumps(call["arguments"])}
                else:
                    item = {"type": "message", "id": "m", "role": "assistant", "status": "completed",
                            "content": [{"type": "output_text", "text": script["text"], "annotations": []}]}
                    delta = {"type": "response.output_text.delta", "delta": script["text"]}
                    self.wfile.write(("data: " + json.dumps(delta) + "\n\n").encode())
                if script.get("unfinished"):
                    select.select([self.connection], [], [], 5)
                    return
                for event in ({"type": "response.output_item.done", "output_index": 0, "item": item},
                              {"type": "response.completed", "response": {"status": "completed", "output": [item]}}):
                    self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
            elif record.name == "remembered":
                # Name the words that this reply answers.
                text = "reply" + str(items[-1]["content"]).partition("words")[2].partition("'")[0]
                item = {"type": "message", "id": f"m{len(items)}", "role": "assistant", "status": "completed",
                        "content": [{"type": "output_text", "text": text, "annotations": []}]}
                for event in ({"type": "response.output_text.delta", "delta": text},
                              {"type": "response.output_item.done", "output_index": 0, "item": item},
                              {"type": "response.completed", "response": {"status": "completed", "output": [item]}}):
                    self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
            else:
                self.wfile.write(b'data: {"type":"response.output_text.delta","delta":"Hi"}\n\n'
                                 b'data: {"type":"response.completed","response":{"status":"completed"}}\n\n')
            return
        if "slow summary" in str(body) and select.select([self.connection], [], [], 1.5)[0]:
            return
        text = '{"user_summary":"asked","assistant_summary":"said"}'
        if self.path == "/v1/chat/completions":
            message = {"role": "assistant", "content": text}
            result = {"choices": [{"message": message, "finish_reason": "stop"}]}
        else:
            message = {"type": "message", "role": "assistant", "id": "m", "status": "completed",
                       "content": [{"type": "output_text", "text": text, "annotations": []}]}
            result = {"status": "completed", "output": [message]}
        if record.name in ("cut-warmup", "filtered-warmup", "empty-warmup"):
            # Newer servers than b11960 also report a Responses reply that they stopped at its limit.
            reason = ("content_filter",) * 2 if record.name == "filtered-warmup" else ("max_output_tokens", "length")
            if "choices" in result:
                result["choices"][0]["finish_reason"] = reason[1]
            else:
                result.update(status="incomplete", incomplete_details={"reason": reason[0]})
                message["status"] = "incomplete"
            if record.name == "empty-warmup":
                message["content"] = "" if "choices" in result else []
        if record.name == "missing-output":
            del message["content"]
        if record.name == "conflicting-error":
            result["error"] = {"message": "PRIVATE"}
        self.reply(result)

with UnixStreamServer(host, Handler) as server:
    server.serve_forever()
'''


class Fixture(unittest.TestCase):
    def setUp(self):
        self.dir = Path(self.enterContext(tempfile.TemporaryDirectory(dir="/tmp")))
        self.enterContext(patch.object(cuda.voice, "RUNNER", self.dir))
        exe = self.dir / "llama-b11960/llama-server"
        exe.parent.mkdir()
        # A shebang gets one argument. Keep the verified interpreter tree unchanged.
        exe.write_text(f"#!{sys.executable} -IBS\n" + SERVER)
        exe.chmod(0o700)
        long = self.dir / ("long," * 26)
        long.mkdir()
        self.enterContext(patch.object(tempfile, "tempdir", str(long)))
        self.enterContext(patch.dict(os.environ, TMPDIR=str(long), CUDA_VISIBLE_DEVICES="0",
                                     LLAMA_ARG_HOST="PRIVATE", BOUBOU_LINK_KEY="PRIVATE", BOUBOU_RUNNER_FD="PRIVATE",
                                     OPENAI_API_KEY="PRIVATE", OPENAI_ORG_ID="PRIVATE", OPENAI_PROJECT_ID="PRIVATE",
                                     OPENAI_ADMIN_KEY="PRIVATE",
                                     OPENAI_CUSTOM_HEADERS="Authorization: PRIVATE\nX-Provider-Key: PRIVATE",
                                     OPENAI_BASE_URL="https://PRIVATE.invalid", HTTPS_PROXY="http://PRIVATE.invalid"))

    def child(self, name):
        pid, work, host = json.loads((self.dir / name).read_text().splitlines()[0])
        return pid, Path(work) / host


class Launch(Fixture):
    def test_failed_directory_open_leaves_no_directory(self):
        work = self.dir / "empty"
        work.mkdir()
        with (patch.object(cuda, "mkdtemp", return_value=str(work)),
              patch.object(os, "open", side_effect=OSError("PRIVATE")),
              self.assertRaises(cuda.ModelError), cuda.model_socket(self.dir / "unused")):
            self.fail("Model accepted without a private directory")
        self.assertFalse(work.exists())

    def test_failed_bind_leaves_a_replacement_directory_alone(self):
        with self.assertRaises(cuda.ModelError), cuda.model_socket(self.dir / "moved"):
            self.fail("Model accepted before binding")
        _, node = self.child("moved")
        marker = node.parent / "keep"
        self.assertTrue(marker.is_file())
        marker.unlink()
        node.parent.rmdir()

    def test_independent_launches_and_replaced_socket(self):
        with cuda.model_socket(self.dir / "old") as (old, _), cuda.model_socket(self.dir / "new") as (new, _):
            pid, node = self.child("old")
            other, second = self.child("new")
            self.assertNotEqual(node, second)
            self.assertFalse(node.parent.exists())
            self.assertFalse(second.parent.exists())
            # Reusing the name must neither receive traffic nor lose files
            # when the original launch is cleaned up.
            node.parent.mkdir(mode=0o700)
            self.addCleanup(node.parent.rmdir)
            with socket.socket(socket.AF_UNIX) as replacement:
                replacement.bind(str(node))
                self.addCleanup(node.unlink)
                replacement.listen()
                os.kill(pid, signal.SIGKILL)
                os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT)
                with socket.socket(socket.AF_UNIX) as conn:
                    conn.connect(new)
                    self.assertEqual(conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED), other)
                with socket.socket(socket.AF_UNIX) as conn, self.assertRaises(ConnectionRefusedError):
                    conn.connect(old)
        self.assertTrue(node.is_socket())
        for child in (pid, other):
            with self.assertRaises(ChildProcessError):
                os.waitpid(child, os.WNOHANG)

    def test_unrelated_listener_gets_no_probe(self):
        node = self.dir / "other.sock"
        with socket.socket(socket.AF_UNIX) as other:
            other.bind(str(node))
            other.listen()
            with self.assertRaises(cuda.ModelError):
                cuda.ready_socket(SimpleNamespace(pid=-1, poll=lambda: None), str(node))
            other.settimeout(1)
            with other.accept()[0] as peer:
                self.assertEqual(peer.recv(1), b"")

    def test_failed_or_stalled_start_is_private_and_reaped(self):
        with patch.object(cuda, "START_TIMEOUT", 1):
            for mode in ("exit", "redirect", "broken", "stalled"):
                with self.subTest(mode):
                    with self.assertRaises(cuda.ModelError) as error, cuda.model_socket(self.dir / mode):
                        self.fail("Model accepted before readiness")
                    self.assertEqual(str(error.exception), "Could not start the packaged language model.")
                    pid, node = self.child(mode)
                    self.assertFalse(node.parent.exists())
                    with self.assertRaises(ChildProcessError):
                        os.waitpid(pid, os.WNOHANG)


# The pinned threads with only the language model, in a process group of their own like the real runner.
# Its s2s_pipeline.py needs torch, so this repeats how that module starts and stops them.
WATCHED = r'''
import signal, sys, tempfile, time
from pathlib import Path
from queue import Queue
from threading import Event

sys.path.insert(0, sys.argv[1])
import cuda
from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler
from speech_to_speech.utils.thread_manager import ThreadManager

root, mode = Path(sys.argv[2]), sys.argv[3]
cuda.voice.RUNNER = root
with tempfile.TemporaryDirectory(dir=root, prefix=mode + "-") as work, cuda.local_model(root / mode, Path(work)):
    prompts = Queue()
    model = ResponsesApiModelHandler(Event(), prompts, Queue(), setup_kwargs=dict(
        base_url=cuda.MODEL_URL, model_name="qwen"))
    if mode == "failed-start":
        time.sleep(1)
        raise RuntimeError("Another model failed")
    if mode == "reply":
        def process(prompt):
            model._request([{"role": "user", "content": prompt}], {})
            return ()

        model.process = process
        prompts.put("slow reply")
    threads = ThreadManager([model])

    def stop(*_):
        time.sleep(0.3)  # A busy runner hears of the stop only after the model is gone.
        threads.stop()

    signal.signal(signal.SIGTERM, stop)
    threads.start()
    print("started", flush=True)
    threads.wait()
'''


class Pipeline(Fixture):
    def test_only_a_model_that_ends_by_itself_ends_the_runner_with_its_status(self):
        environment = {name: value for name, value in os.environ.items() if "PRIVATE" not in value}
        for mode, status in (("idle", 71), ("reply", 71), ("stop", 0), ("stop-group", 0), ("failed-start", 1)):
            with self.subTest(mode):
                runner = self.enterContext(subprocess.Popen(
                    [sys.executable, "-I", "-B", "-c", WATCHED, str(Path(cuda.__file__).parent), str(self.dir), mode],
                    env=environment, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                    start_new_session=True))
                self.addCleanup(runner.kill)
                started = runner.stdout.readline()
                self.assertEqual(started, "" if mode == "failed-start" else "started\n")
                if mode == "reply":
                    deadline = time.monotonic() + 10
                    while "slow reply" not in (self.dir / mode).read_text():
                        self.assertLess(time.monotonic(), deadline)
                        time.sleep(0.01)
                elif started:
                    time.sleep(1)  # Nothing ends by itself.
                    self.assertIsNone(runner.poll())
                if status == 71:
                    os.kill(self.child(mode)[0], signal.SIGTERM if mode == "idle" else signal.SIGKILL)
                elif mode == "stop":
                    runner.terminate()
                elif mode == "stop-group":
                    os.killpg(runner.pid, signal.SIGTERM)
                _, errors = runner.communicate(timeout=20)
                self.assertEqual(runner.returncode, status, errors)
                self.assertEqual("The packaged language model stopped." in errors, status == 71)
                self.assertEqual(list(self.dir.glob(mode + "-*")), [])

    def test_lost_model_stops_retries_and_late_requests(self):
        from queue import Queue
        from threading import Event
        from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler

        with cuda.local_model(self.dir / "lost"):
            model = ResponsesApiModelHandler(Event(), Queue(), Queue(), setup_kwargs=dict(
                base_url=cuda.MODEL_URL, model_name="qwen", compact_history=True))
            pid, _ = self.child("lost")
            copy = model.client.with_options(max_retries=0)

            def stop(**kwargs):
                os.kill(pid, signal.SIGKILL)
                os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT)

            http = model.client._client
            with patch.object(http, "send", wraps=http.send) as send:
                with patch.object(model.client, "_sleep_for_retry", side_effect=stop) as retry:
                    with self.assertRaises(cuda.ModelError):
                        model._request([{"role": "user", "content": "drop reply"}], {})
                    retry.assert_called_once()
                    with self.assertRaises(cuda.ModelError):
                        model.compactor([{"role": "user", "content": "Private history"}])
                with self.assertRaises(cuda.ModelError):
                    copy.responses.create(model="qwen", input="Late request")
                send.assert_called_once()
            model.cleanup()

    def test_in_flight_connection_cannot_send_to_the_next_launch(self):
        from concurrent.futures import ThreadPoolExecutor
        from threading import Event
        import httpcore2
        import httpx2

        connect = httpcore2.SyncBackend.connect_unix_socket
        paused, resume = Event(), Event()

        def delayed(backend, path, **kwargs):
            paused.set()
            self.assertTrue(resume.wait(5))
            # Force descriptor reuse even when other threads opened files.
            return connect(backend, new, **kwargs)

        with ThreadPoolExecutor(1) as pool, patch.object(httpcore2.SyncBackend, "connect_unix_socket", delayed):
            with cuda.llama_server(self.dir / "old") as (http, _):
                late = pool.submit(http.post, "http://localhost/v1/responses", json={"input": "Late request"})
                self.assertTrue(paused.wait(5))
            with cuda.model_socket(self.dir / "new") as (new, _):
                resume.set()
                with self.assertRaises(httpx2.ConnectError):
                    late.result(5)
        self.assertNotIn("Late request", (self.dir / "new").read_text())

    def test_private_provider(self):
        from queue import Queue
        from threading import Event
        from openai import OpenAI
        from speech_to_speech.LLM import base_openai_compatible_language_model as llm
        from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler
        from speech_to_speech.LLM.chat_completions_language_model import ChatCompletionsApiModelHandler

        def handler(cls=ResponsesApiModelHandler):
            return cls(Event(), Queue(), Queue(), setup_kwargs=dict(
                base_url=cuda.MODEL_URL, api_key="PRIVATE", model_name="qwen", compact_history=True, stream=False))

        for cls in (ResponsesApiModelHandler, ChatCompletionsApiModelHandler):
            for mode in ("bad-warmup", "post-redirect", "failed-warmup", "missing-output", "conflicting-error",
                         "filtered-warmup", "empty-warmup"):
                with self.subTest(handler=cls.__name__, mode=mode), self.assertLogs(level="DEBUG") as logs:
                    with self.assertRaises(cuda.ModelError) as error, cuda.local_model(self.dir / mode):
                        handler(cls)
                    self.assertNotIn("PRIVATE", str(error.exception) + "\n".join(logs.output))
                    self.assertEqual(len((self.dir / mode).read_text().splitlines()), 2)
            # A greeting that reaches the 64 tokens of the pinned warm-up is still one.
            with self.subTest(handler=cls.__name__, mode="cut-warmup"), cuda.local_model(self.dir / "cut-warmup"):
                handler(cls).cleanup()
        with cuda.local_model(self.dir / "pool"):
            first = handler()
            with patch.object(OpenAI, "request", return_value=None), self.assertRaises(cuda.ModelError):
                handler()
            first.cleanup()
        with cuda.local_model(self.dir / "unused"):
            with patch.object(cuda, "llama_server", side_effect=AssertionError):
                custom = llm.OpenAI(api_key="explicit", base_url="http://localhost:1/v1",
                                    http_client=llm.DefaultHttpx2Client())
                self.assertIs(type(custom), OpenAI)
                self.assertEqual(custom.api_key, "explicit")
                self.assertEqual(str(custom.base_url), "http://localhost:1/v1/")
                custom.close()
        for cls in (ResponsesApiModelHandler, ChatCompletionsApiModelHandler):
            record = self.dir / cls.__name__
            with self.assertLogs(level="DEBUG") as logs, cuda.local_model(record):
                model = handler(cls)
                model._request([{"role": "user", "content": "Private text"}], {})
                summary = model.compactor([{"role": "user", "content": "Private history"}])
                self.assertEqual(summary.user_summary, "asked")
                self.assertEqual(model.client.with_options(max_retries=0).admin_api_key, "")
                model.cleanup()
            for value in ("Private text", "Private history", "/proc/self/fd/", "http://localhost", "PRIVATE"):
                self.assertNotIn(value, "\n".join(logs.output))
            self.assertIs(llm.OpenAI, OpenAI)
            lines = record.read_text().splitlines()[1:]
            path = "/v1/responses" if cls is ResponsesApiModelHandler else "/v1/chat/completions"
            self.assertEqual([json.loads(line)[0] for line in lines], [path] * 3)
            self.assertNotIn("PRIVATE", "".join(lines))
            self.assertIn("Private text", lines[1])

    def test_a_changed_runner_is_named_before_the_model_starts(self):
        from speech_to_speech.LLM import base_openai_compatible_language_model as llm

        handler = llm.BaseOpenAICompatibleHandler
        for owner, name in ((llm, "_StreamInterrupted"), (handler, "_turn_is_cancelled"),
                            (handler, "_streaming_client"), (handler, "_iter_stream_chunks_interruptibly"),
                            (handler, "_send_warmup")):
            with self.subTest(name), patch.object(owner, name), patch.object(cuda, "llama_server") as start:
                delattr(owner, name)
                with self.assertRaisesRegex(cuda.ModelError, f"^The runner's {name} changed.$"):
                    self.enterContext(cuda.local_model(self.dir / "unused"))
                start.assert_not_called()

    def test_a_stopped_stream_never_looks_complete(self):
        from contextlib import nullcontext
        from threading import Event
        from speech_to_speech.LLM import base_openai_compatible_language_model as llm
        from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler
        from speech_to_speech.pipeline.cancel_scope import CancelScope

        with cuda.local_model(self.dir / "unused"):
            for reason in ("shutdown", "cancel", "abandoned"):
                for read in (0, 1, 2):  # Before the request, between two events and after the last one.
                    with self.subTest(reason=reason, read=read):
                        model = object.__new__(ResponsesApiModelHandler)
                        model.stop_event, model.cancel_scope, abandoned = Event(), CancelScope(), Event()
                        turn = SimpleNamespace(prefetch_transaction=None, gen=model.cancel_scope.generation)
                        requests, events = [], []

                        def request():
                            requests.append(True)
                            return nullcontext(iter(("first", "last")))

                        def stop():
                            {"shutdown": model.stop_event.set, "cancel": model.cancel_scope.cancel,
                             "abandoned": abandoned.set}[reason]()

                        stream = model._iter_stream_chunks_interruptibly(request, turn, abandoned=abandoned.is_set)
                        for _ in range(read):
                            events.append(next(stream))
                        stop()
                        with self.assertRaises(llm._StreamInterrupted):
                            next(stream)
                        self.assertEqual((events, len(requests)), (["first", "last"][:read], min(read, 1)))

    def test_another_provider_streams_and_stops(self):
        from http.server import BaseHTTPRequestHandler, HTTPServer
        from queue import Queue
        from threading import Event
        from speech_to_speech.api.openai_realtime.service import RealtimeService
        from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler
        from speech_to_speech.pipeline.cancel_scope import CancelScope
        from speech_to_speech.pipeline.messages import AUDIO_RESPONSE_DONE, GenerateResponseRequest

        scope, keys, ended = CancelScope(), [], []

        class Provider(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                keys.append(self.headers["Authorization"])
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream" if body.get("stream") else "application/json")
                self.end_headers()
                if not body.get("stream"):
                    return self.wfile.write(b'{"status":"completed","output":[]}')
                if "Cancel this" in str(body):
                    scope.cancel()
                self.wfile.write(b'data: {"type":"response.output_text.delta","delta":"Hi"}\n\n')
                self.wfile.write(b'data: {"type":"response.completed","response":{"status":"completed"}}\n\n')

        os.environ.pop("OPENAI_CUSTOM_HEADERS")  # The SDK sends these to the user's own provider.
        server = HTTPServer(("127.0.0.1", 0), Provider)
        self.addCleanup(server.server_close)
        worker = threading.Thread(target=server.serve_forever)
        worker.start()
        self.addCleanup(worker.join)
        self.addCleanup(server.shutdown)
        prompts, generated, sentences = Queue(), Queue(), Queue()
        service = RealtimeService(text_prompt_queue=prompts)
        config = service._state(service.register()).runtime_config
        with cuda.local_model(self.dir / "unused"), patch.object(cuda, "llama_server", side_effect=AssertionError):
            model = ResponsesApiModelHandler(Event(), prompts, generated, setup_kwargs=dict(
                base_url=f"http://127.0.0.1:{server.server_port}/v1", api_key="", model_name="other",
                cancel_scope=scope))
            self.addCleanup(model.cleanup)
            stream = model._iter_stream_events

            def events(response):
                yield from stream(response)
                ended.append(True)

            model._iter_stream_events = events
            speaker = SimpleNamespace(queue_in=sentences, process=lambda item: iter((AUDIO_RESPONSE_DONE,)))
            cuda.voice.order_replies(SimpleNamespace(
                handlers=[model, SimpleNamespace(queue_in=generated, queue_out=sentences), speaker],
                text_prompt_queue=prompts, cancel_scope=scope))
            for instructions, words, complete in (
                    ("Say hi", ["Hi"], 1), ("Cancel this", [], 1), ("Say hi", ["Hi"], 2)):
                scope.new_response()
                prompts.put(GenerateResponseRequest(runtime_config=config, response={
                    "instructions": instructions, "output_modalities": ["text"]}))
                *chunks, end = model.process(prompts.get_nowait())
                list(speaker.process(end))
                self.assertIsNone(end.error)
                self.assertEqual(([chunk.text for chunk in chunks], len(ended)), (words, complete))
        self.assertEqual(keys, ["Bearer none"] * 4)

    def test_isolated_stream_and_cancelled_retry(self):
        from queue import Queue
        from threading import Event
        from speech_to_speech.api.openai_realtime.service import RealtimeService
        from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler
        from speech_to_speech.pipeline.cancel_scope import CancelScope
        from speech_to_speech.pipeline.messages import AUDIO_RESPONSE_DONE, EndOfResponse, GenerateResponseRequest

        record = self.dir / "stream"
        prompts, generated, sentences = Queue(), Queue(), Queue()
        service = RealtimeService(text_prompt_queue=prompts)
        config = service._state(service.register()).runtime_config
        scope = CancelScope()
        with cuda.local_model(record), self.assertLogs(level="DEBUG") as logs:
            model = ResponsesApiModelHandler(Event(), prompts, generated, setup_kwargs=dict(
                base_url=cuda.MODEL_URL, model_name="qwen", cancel_scope=scope))
            processor = SimpleNamespace(queue_in=generated, queue_out=sentences)
            speaker = SimpleNamespace(queue_in=sentences, process=lambda item: iter((AUDIO_RESPONSE_DONE,)))
            cuda.voice.order_replies(SimpleNamespace(handlers=[model, processor, speaker],
                                                     text_prompt_queue=prompts, cancel_scope=scope))

            def run(instructions, **options):
                scope.new_response()
                response = dict(instructions=instructions, output_modalities=["text"], **options)
                prompts.put(GenerateResponseRequest(runtime_config=config, response=response))
                *chunks, end = model.process(prompts.get_nowait())
                self.assertIsInstance(end, EndOfResponse)
                self.assertEqual(list(speaker.process(end)), [AUDIO_RESPONSE_DONE])
                if end.error:
                    self.assertNotIn("PRIVATE", end.error)
                elif not scope.is_stale(end.cancel_generation):
                    self.assertEqual(chunks[0].text, "Hi")
                return end.error

            isolated = dict(conversation="none", tools=[], input=[{"type": "message", "role": "user",
                            "content": [{"type": "input_text", "text": "Private notes"}]}])
            self.assertIsNone(run("Normal reply"))
            self.assertTrue(run("fail reply"))
            self.assertTrue(run("broken chunk"))
            with patch.object(model.client, "_sleep_for_retry", side_effect=lambda **kw: scope.cancel()) as retry:
                self.assertTrue(run("drop reply", **isolated))
                retry.assert_not_called()
                self.assertIsNone(run("drop reply"))  # Cancelled, not failed.
                retry.assert_called_once()
            self.assertIsNone(run("Next reply", **isolated))
            model.cleanup()
        for value in ("Private notes", "Normal reply", "broken chunk", "Next reply", "/proc/self/fd/",
                      "http://localhost", "PRIVATE"):
            self.assertNotIn(value, "\n".join(logs.output))
        lines = record.read_text().splitlines()[1:]
        self.assertEqual(len(lines), 7)  # Warm-up and one POST per turn.
        self.assertNotIn("PRIVATE", "".join(lines))


# Messages of the Reachy Mini conversation app 1.3.1, recorded with its simulated robot. Prompts, tools and the picture
# are shortened; the app's own picture is over the event limit of `boubou serve`. From _get_session_config() and its
# callers in src/reachy_mini_conversation_app/huggingface_realtime.py of
# https://github.com/pollen-robotics/reachy_mini_conversation_app at 2679150eefca398121e6d8685977dd139aee73b0,
# Apache License 2.0.
REACHY_MINI = {
    "setup": {"kind": "session.update", "session": {
        "type": "realtime", "instructions": "You are Reachy Mini.",
        "audio": {"input": {"format": {"type": "audio/pcm", "rate": None},
                            "transcription": {"model": "gpt-4o-transcribe", "language": "auto"},
                            "turn_detection": {"type": "server_vad", "interrupt_response": True}},
                  "output": {"format": {"type": "audio/pcm", "rate": None}, "voice": "Aiden"}},
        "tools": [{"type": "function", "name": "camera", "description": "Take a picture.", "parameters": {
            "type": "object", "properties": {"question": {"type": "string"}}, "required": ["question"]}}],
        "tool_choice": "auto"}},
    "greeting": {"kind": "conversation.item.create", "item": {"type": "message", "role": "user", "content": [
        {"type": "input_text", "text": "Start the conversation now with a brief greeting."}]}},
    "tool result": {"kind": "conversation.item.create", "item": {
        "type": "function_call_output", "call_id": "call_1", "output": '{"image_attached": true}'}},
    "picture": {"kind": "conversation.item.create", "item": {"type": "message", "role": "user", "content": [
        {"type": "input_image", "image_url": "data:image/jpeg;base64,/9j/2Q=="}]}},
    "reply": {"kind": "response.create"},
    "stop": {"kind": "response.cancel"},
}
# BOUBOU_REALTIME_VOICES of a Qwen3-TTS runner that starts with Vivian, shortened.
QWEN_VOICES = {"vivian": "Vivian", "aiden": "Aiden"}


class Context(Fixture):
    """Realtime events against the fake server: one token per code point of the canonical
    request body and an 8,192-token context."""

    def test_the_server_counts_a_request_and_reports_its_context(self):
        from queue import Queue
        from threading import Event
        from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler

        for mode, context in (("context", 8192), ("no-props", cuda.CONTEXT_TOKENS), ("count-error", 8192)):
            with self.subTest(mode), cuda.local_model(self.dir / mode):
                model = ResponsesApiModelHandler(Event(), Queue(), Queue(), setup_kwargs=dict(
                    base_url=cuda.MODEL_URL, model_name="qwen"))
                request = {"model": "qwen", "input": "字字"}
                if mode == "count-error":
                    with self.assertRaises(cuda.ModelError) as error:
                        model.client.count_tokens(**request)
                    self.assertNotIn("PRIVATE", str(error.exception))
                else:
                    self.assertEqual(model.client.count_tokens(**request),
                                     len(json.dumps(request, ensure_ascii=False, sort_keys=True)))
                self.assertEqual(model.client.context_tokens(), context)
                model.cleanup()

    def connect(self, mode="context", load=None, instructions=None, tracker=None, *, link=False, limit=20,
                voices=None):
        from queue import Queue
        from threading import Event
        from unittest.mock import AsyncMock, Mock
        from speech_to_speech.api.openai_realtime import websocket_router
        from speech_to_speech.api.openai_realtime.service import RealtimeService
        from speech_to_speech.LLM import base_openai_compatible_language_model as llm
        from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler
        from speech_to_speech.LLM.lm_output_processor import LMOutputProcessor
        from speech_to_speech.pipeline.cancel_scope import CancelScope
        from speech_to_speech.pipeline.messages import AUDIO_RESPONSE_DONE

        # Spoken replies are split into sentences with downloaded data. The fake server sends one.
        self.enterContext(patch.object(llm, "sent_tokenize", lambda text: [text]))
        self.record = self.dir / mode
        prompts, generated, sentences = Queue(), Queue(), Queue()
        self.service = RealtimeService(text_prompt_queue=prompts, default_instructions=instructions,
                                       speculative_turns=tracker)
        scope = CancelScope()
        self.enterContext(cuda.local_model(self.record))
        self.model = ResponsesApiModelHandler(Event(), prompts, generated, setup_kwargs=dict(
            base_url=cuda.MODEL_URL, model_name="qwen", cancel_scope=scope, speculative_turns=tracker,
            compact_history=True, request_timeout_s=limit))
        self.addCleanup(self.model.cleanup)
        self.spoken = []  # What reached the voice.
        self.speaker = SimpleNamespace(queue_in=sentences,
                                       process=lambda item: self.spoken.append(item) or iter((AUDIO_RESPONSE_DONE,)))
        self.processor = LMOutputProcessor(Event(), generated, sentences, setup_kwargs={"speculative_turns": tracker})
        self.unit = SimpleNamespace(index=0, service=self.service, text_prompt_queue=prompts, cancel_scope=scope,
                                    handlers=[self.model, self.processor, self.speaker], input_queue=Queue(),
                                    output_queue=Queue(), text_output_queue=Queue(), response_playing=Event(),
                                    should_listen=Event(), output_signal=Mock())
        cuda.voice.order_replies(self.unit, SimpleNamespace(get=lambda: None) if link else None, voices)
        self.session = self.service.register()
        self.state = self.service._state(self.session)
        self.prompts, self.wire = prompts, AsyncMock(discard_pending_audio=Mock(return_value=0))
        self.unit.session = SimpleNamespace(session_id=self.session, transport=self.wire, released_at=None,
                                            pending_output_item=None, pending_text_output_items=[])
        negotiate = cuda.voice.actions.negotiate(websocket_router._dispatch_client_event, load or Mock(), link=link)
        self.route = negotiate if link else cuda.voice._order_preparations(
            cuda.voice.keep_startup_voice(cuda.voice.fit_context(negotiate), voices=voices))

    def finish_summary(self, chat):
        """A summary that outlives the server logs its error during another test."""
        if chat._compact_thread:
            chat._compact_thread.join(5)

    def send(self, kind, **fields):
        """Dispatch one client event and return the events sent back."""
        import asyncio

        self.wire.reset_mock()
        raw = {"type": kind, "event_id": "client", **fields}
        async def dispatch():
            await self.route(self.unit, self.session, raw, self.wire)
            pending = asyncio.all_tasks() - {asyncio.current_task()}
            if pending:
                await asyncio.wait_for(asyncio.gather(*pending), 5)

        asyncio.run(dispatch())
        return [event for call in self.wire.send_events.await_args_list for event in call.args[0]]

    def accept(self, kind, reply, **fields):
        self.assertEqual([event.type for event in self.send(kind, **fields)], [reply] if reply else [])

    def refuse(self, kind, param, **fields):
        (event,) = self.send(kind, **fields)
        self.assertEqual((event.type, event.error.type, event.error.code, event.error.param, event.error.event_id),
                         ("error", "invalid_request_error", "input_too_long", param, "client"))
        self.assertIn("context", event.error.message)

    def posts(self, path):
        # The server may still be writing the last line.
        lines = self.record.read_text().rpartition("\n")[0].splitlines()[1:]
        return [body for sent, _, body in map(json.loads, lines) if sent == path]

    def reply(self, fails=None):
        """Generate the queued reply and end it as the send loop would. It must succeed, or log
        the exception named in `fails`."""
        from speech_to_speech.pipeline.messages import AUDIO_RESPONSE_DONE, EndOfResponse

        with self.assertLogs(level="ERROR") if fails else self.assertNoLogs(level="ERROR") as logs:
            *chunks, end = self.model.process(self.prompts.get_nowait())
        self.assertIsInstance(end, EndOfResponse)
        if fails:
            self.assertTrue(end.error)
            self.assertIn(f"({fails})", "".join(logs.output))
        else:
            self.assertIsNone(end.error)
            self.assertEqual([chunk.text for chunk in chunks], ["Hi"])
        self.assertEqual(list(self.speaker.process(end)), [AUDIO_RESPONSE_DONE])  # Releases the reply slot.
        self.service.finish_response(self.session)

    def events(self):
        """Generate the queued reply and return the events the app gets for it."""
        from speech_to_speech.pipeline.events import PipelineEvent
        from speech_to_speech.pipeline.messages import EndOfResponse

        events, terminal = [], None
        for output in self.model.process(self.prompts.get_nowait()):
            while not self.unit.text_output_queue.empty():
                events += self.service.dispatch_pipeline_event(self.session, self.unit.text_output_queue.get_nowait())
            for event in self.processor.process(output):
                if isinstance(event, PipelineEvent):
                    events += self.service.dispatch_pipeline_event(self.session, event)
                elif isinstance(event, EndOfResponse):
                    terminal = event
        list(self.speaker.process(terminal))
        return events + self.service.finish_response(self.session, response_key=terminal.response_key)

    def automatic(self, text):
        from speech_to_speech.pipeline.events import TranscriptionCompletedEvent

        self.service.dispatch_pipeline_event(self.session, TranscriptionCompletedEvent(transcript=text))

    def test_an_invalid_detection_setting_is_refused_before_counting(self):
        self.connect()

        def update(padding):
            return self.send("session.update", session={"type": "realtime", "instructions": "Changed.", "audio": {
                "input": {"turn_detection": {"type": "server_vad", "prefix_padding_ms": padding}}}})

        before, counted = self.state.runtime_config.session.model_dump(), len(self.posts("/v1/responses/input_tokens"))
        (event,) = update(30001)
        self.assertEqual(
            (event.type, event.error.type, event.error.code, event.error.param, event.error.event_id),
            ("error", "invalid_request_error", "invalid_value",
             "session.audio.input.turn_detection.prefix_padding_ms", "client"))
        self.assertEqual(self.state.runtime_config.session.model_dump(), before)
        self.assertEqual(len(self.posts("/v1/responses/input_tokens")), counted)
        self.assertEqual([event.type for event in update(300)], ["session.updated"])
        self.assertGreater(len(self.posts("/v1/responses/input_tokens")), counted)

    def test_a_setting_that_the_runner_cannot_read_is_named(self):
        self.connect()
        detection, unread = "session.audio.input.turn_detection", "unknown_or_invalid_event"

        def update(**settings):
            return self.send("session.update", session={"type": "realtime", "instructions": "Changed.", **settings})

        def detect(**settings):
            return update(audio={"input": {"turn_detection": settings}})

        def refused(events, param, error_type):
            (event,) = events
            self.assertEqual(
                (event.type, event.error.type, event.error.code, event.error.param, event.error.event_id),
                ("error", error_type, "invalid_value", param, "client"))
            self.assertEqual(self.state.runtime_config.session.model_dump(), before)
            self.assertTrue(self.prompts.empty())

        before = self.state.runtime_config.session.model_dump()
        for field, wrong, error_type in (
                ("create_response", "maybe", unread), ("interrupt_response", 2, unread),
                ("min_interruption_words", -1, "invalid_request_error"),
                ("false_interruption_timeout_ms", 0, "invalid_request_error")):
            refused(detect(type="server_vad", **{field: wrong}), f"{detection}.{field}", error_type)
        refused(detect(threshold=0.7), detection + ".type", unread)
        refused(update(max_output_tokens=2.5), "session.max_output_tokens", unread)
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Hello."))
        refused(self.send("response.create", response={"max_output_tokens": 2.5}), "response.max_output_tokens", unread)

        for events in (
                detect(type="server_vad", create_response="yes", interrupt_response=0, min_interruption_words=0,
                       false_interruption_timeout_ms=1),
                update(max_output_tokens="100")):
            self.assertEqual([event.type for event in events], ["session.updated"])
        self.assertEqual(self.state.runtime_config.session.max_output_tokens, 100)
        self.accept("response.create", "response.created", response={"max_output_tokens": 60.0})
        self.reply()

    def test_an_audio_setting_that_does_nothing_is_refused_and_a_reply_continues(self):
        self.connect()
        self.service.stt_supported_languages = {"en"}

        def refuse(kind, param, body):
            (event,) = self.send(kind, **{param.split(".")[0]: body})
            self.assertEqual(
                (event.type, event.error.type, event.error.code, event.error.param, event.error.event_id),
                ("error", "invalid_request_error", "unsupported_parameter", param, "client"))

        before = self.state.runtime_config.session.model_dump()
        for field, value in (
                ("turn_detection.type", {"type": "semantic_vad"}), ("noise_reduction", {"type": "near_field"}),
                ("transcription.language", {"language": "xx"})):
            refuse("session.update", "session.audio.input." + field,
                   {"type": "realtime", "instructions": "Changed.", "audio": {"input": {field.split(".")[0]: value}}})
            self.assertEqual(self.state.runtime_config.session.model_dump(), before)

        slow = {"audio": {"output": {"speed": 0.5}}}
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Hello."))
        refuse("response.create", "response.audio.output.speed", slow)
        self.assertTrue(self.prompts.empty())
        self.accept("response.create", "response.created")
        refuse("response.create", "response.audio.output.speed", slow)
        (second,) = self.send("response.create")
        self.assertEqual((second.error.code, second.error.type, second.error.event_id),
                         (*("conversation_already_has_active_response",) * 2, "client"))
        self.assertTrue(self.state.in_response or self.state.response_pending)
        self.reply()

    def test_a_session_chooses_how_many_words_interrupt_a_reply(self):
        self.connect()
        chosen = {"type": "server_vad", "min_interruption_words": 2, "false_interruption_timeout_ms": 900}
        (updated,) = self.send("session.update", session={
            "type": "realtime", "audio": {"input": {"turn_detection": chosen}}})
        detection = updated.session.audio.input.turn_detection.model_dump()
        self.assertEqual({key: detection[key] for key in chosen}, chosen)
        self.assertEqual(self.service.session_min_interruption_words(self.session), 2)

    def test_link_checks_the_selected_request_and_recovers_after_an_overflow(self):
        self.connect(link=True)
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Where?"))
        with patch.object(self.model.client, "count_tokens", return_value=8192) as count, \
             patch.object(self.model.client, "context_tokens", return_value=8192):
            for tokens, limit, expected in [(7936, 257, "failed"), (7937, None, "failed"), (7935, 257, "completed"),
                                            (7936, None, "completed"), (7600, None, "completed")]:
                count.return_value = tokens
                response = {"tools": [], "tool_choice": "none"}
                if limit is not None:
                    response["max_output_tokens"] = limit
                self.accept("response.create", "response.created", response=response)
                events = self.events()
                done = next(e.response for e in events if e.type == "response.done")
                self.assertEqual(done.status, expected)
                if expected == "failed":
                    self.assertFalse(done.output)
                    self.assertEqual(done.status_details.error.type, "input_too_long")
                    self.assertEqual(len(self.posts("/v1/responses")), 1)  # Warm-up only.
                else:
                    self.assertEqual(self.posts("/v1/responses")[-1]["max_output_tokens"], limit or 8192 - tokens)
        self.assertEqual(count.call_count, 5)

    def test_link_uses_exactly_the_budget_that_the_app_chose(self):
        self.connect(link=True)
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Where?"))
        ask = {"conversation": "none", "output_modalities": ["text"], "input": [self.user("Notes")]}
        with patch.object(self.model.client, "count_tokens") as count, \
             patch.object(self.model.client, "context_tokens", return_value=32768):
            for budget, total in ((None, 32768), ({"total_tokens": 4000}, 4000), ({}, 32768)):
                if budget is not None:
                    receipt, = self.send("session.update", session={"type": "realtime", "context_budget": budget})
                    self.assertEqual(receipt.context_budget_confirmed,
                                     {"total_tokens": total, "maximum_tokens": 32768})
                for extra in ({}, ask):
                    for tokens, expected in ((total - 256, "completed"), (total - 255, "failed"), (900, "completed")):
                        count.return_value = tokens
                        self.accept("response.create", "response.created",
                                    response={"tools": [], "tool_choice": "none", **extra})
                        self.assertEqual(self.events()[-1].response.status, expected, (budget, tokens))
                        if expected == "completed":
                            self.assertEqual(self.posts("/v1/responses")[-1]["max_output_tokens"], total - tokens)
                        elif not extra:  # The turn that did not fit is gone.
                            self.accept("conversation.item.create", "conversation.item.created",
                                        item=self.user("Where?"))

    def test_a_public_session_uses_exactly_the_budget_that_the_app_chose(self):
        self.connect()
        ask = {"conversation": "none", "output_modalities": ["text"]}
        named = {"tools": [self.NOTE], "tool_choice": "required"}
        chat = self.state.runtime_config.chat.copy(deep=True)
        with patch.object(self.model.client, "count_tokens", return_value=900) as count, \
             patch.object(self.model.client, "context_tokens", return_value=32768):
            for budget, total in ((None, None), ({"total_tokens": 4000}, 4000), ({"total_tokens": 32768}, 32768),
                                  ({}, None)):
                self.state.runtime_config.session.max_output_tokens, count.return_value = None, 900
                if budget is not None:
                    receipt, = self.send("session.update", session={"type": "realtime", "context_budget": budget})
                    self.assertEqual(receipt.context_budget_confirmed,
                                     {"total_tokens": total or 32768, "maximum_tokens": 32768})
                for extra in ({}, ask, named, "speech"):
                    for limit, reserve in ((None, 256), (100, 100), ("inf", 256)):
                        with self.subTest(budget=budget, extra=extra, limit=limit):
                            self.state.runtime_config.chat = chat.copy(deep=True)
                            self.state.runtime_config.session.max_output_tokens = limit
                            most = (total or 32768) - reserve
                            count.return_value = most + 1
                            if extra == "speech":
                                self.automatic("Where?")
                                error, = (event.error for event in self.events() if event.type == "error")
                                self.assertEqual(error.code, "input_too_long")
                                count.return_value = most
                                self.automatic("Where?")
                            else:
                                response = {"input": [self.user("Where?")], **extra}
                                self.refuse("response.create", "response", response=response)
                                count.return_value = most
                                self.accept("response.create", "response.created", response=response)
                            self.events()
                            sent = self.posts("/v1/responses")[-1].get("max_output_tokens")
                            fixed = limit if limit == 100 else 256 if extra is named and limit is None else None
                            self.assertEqual(sent, fixed or total and reserve)
            # Without a number, a reply can use what the prompt leaves of the budget.
            self.state.runtime_config.session.max_output_tokens, count.return_value = None, 900
            self.accept("session.update", "session.updated", session={
                "type": "realtime", "context_budget": {"total_tokens": 4000}})
            for later in (4000, 2000):  # A later update does not change a queued reply.
                self.accept("response.create", "response.created", response={"input": [self.user("Where?")]})
                self.accept("session.update", "session.updated", session={
                    "type": "realtime", "context_budget": {"total_tokens": later}})
                self.events()
                self.assertEqual(self.posts("/v1/responses")[-1]["max_output_tokens"], 3100)
            before = self.state.runtime_config.session.model_dump()
            count.return_value = 1500
            self.refuse("session.update", "session", session={
                "type": "realtime", "context_budget": {"total_tokens": 1700}, "instructions": "must not stick"})
            event, = self.send("session.update", session={
                "type": "realtime", "context_budget": {"total_tokens": 32769}, "instructions": "must not stick"})
            self.assertEqual((event.error.param, event.error.minimum, event.error.maximum),
                             ("session.context_budget.total_tokens", 257, 32768))
            self.assertEqual(self.state.runtime_config.session.model_dump(), before)
            count.return_value = 20
            for limit in (100, "100", 100.0):  # The runner reads all three as 100.
                self.accept("session.update", "session.updated", session={
                    "type": "realtime", "context_budget": {"total_tokens": 150}, "max_output_tokens": limit})
                event, = self.send("session.update", session={
                    "type": "realtime", "context_budget": {"total_tokens": 100}, "max_output_tokens": limit})
                self.assertEqual((event.error.code, event.error.param), ("invalid_value", "session.max_output_tokens"))

    def test_a_selected_reply_stays_within_the_budget_of_the_session(self):
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        self.connect(load=Mock(return_value=decider))
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "decision_model": "enabled", "context_budget": {"total_tokens": 4000}})
        self.accept("session.update", "session.updated", session={"type": "realtime", "tools": [self.NOTE]})
        chat = self.state.runtime_config.chat.copy(deep=True)
        with patch.object(self.model.client, "count_tokens", return_value=3000) as count:
            for score, limit, sent in ((0.1, None, 1000), (0.1, "inf", 1000), (0.9, None, 256), (0.9, "inf", 1000)):
                with self.subTest(score=score, limit=limit):
                    self.state.runtime_config.chat = chat.copy(deep=True)
                    decider.score.return_value = score, 0
                    response = {"input": [self.user("Follow me")], **({"max_output_tokens": limit} if limit else {})}
                    count.return_value = 3745
                    self.refuse("response.create", "response", response=response)
                    count.return_value = 3000
                    self.accept("response.create", "response.created", response=response)
                    self.events()
                    self.assertEqual(self.posts("/v1/responses")[-1]["max_output_tokens"], sent)

    def test_link_computes_the_smallest_budget_from_the_reply_room(self):
        self.connect(link=True)
        for limit, total, minimum in ((None, 33002, 257), (None, 256, 257), (100, 1, 2), ("inf", 256, 257)):
            session = {"type": "realtime", "context_budget": {"total_tokens": total}}
            if limit is not None:
                session["max_output_tokens"] = limit
            event, = self.send("session.update", session=session)
            self.assertEqual((event.error.minimum, event.error.maximum), (minimum, 8192))
        self.accept("session.update", "session.updated", session={"type": "realtime", "max_output_tokens": 100})
        event, = self.send("session.update", session={"type": "realtime", "context_budget": {"total_tokens": 101}})
        self.assertEqual(event.context_budget_confirmed, {"total_tokens": 101, "maximum_tokens": 8192})

    def test_link_uses_the_reply_limit_of_the_session_and_reports_each_cut(self):
        self.connect("limited", link=True)
        ask = {"conversation": "none", "output_modalities": ["text"], "input": [self.user("Notes")]}
        event, = self.send("session.update", session={"type": "realtime", "max_output_tokens": 8192})
        self.assertEqual((event.error.param, event.error.maximum), ("session.max_output_tokens", 8191))
        for limit, status in ((60, "incomplete"), (2000, "completed")):
            receipt, = self.send("session.update", session={"type": "realtime", "max_output_tokens": limit})
            self.assertIs(receipt.max_output_tokens_confirmed, True)
            self.accept("conversation.item.create", "conversation.item.created", item=self.user("Where?"))
            # A reply that speaks, such as one to a held question or an action result, and an isolated request.
            for kind, extra in (("output_audio_transcript", {}), ("output_text", ask)):
                with self.subTest(limit=limit, kind=kind):
                    self.accept("response.create", "response.created",
                                response={"tools": [], "tool_choice": "none", **extra})
                    *events, done = self.events()
                    self.assertEqual(self.posts("/v1/responses")[-1]["max_output_tokens"], limit)
                    self.assertEqual([e.delta for e in events if e.type == f"response.{kind}.delta"], ["Hi"])
                    self.assertEqual((done.type, done.response.status), ("response.done", status))
                    if status == "incomplete":
                        self.assertEqual(done.response.status_details.reason, "max_output_tokens")

    def test_link_refuses_an_impossible_limit_of_one_message(self):
        self.connect(link=True)
        self.accept("session.update", "session.updated", session={"type": "realtime", "max_output_tokens": 60})
        self.link_items(f"{self.STATE} old " + "x" * 3000, "Old words")
        self.link_reply()
        ask = {"conversation": "none", "output_modalities": ["text"], "input": [self.user("Notes")]}
        for budget, total in ((None, 8192), ({"total_tokens": 7000}, 7000)):
            if budget:
                self.accept("session.update", "session.updated", session={"type": "realtime", "context_budget": budget})
            for fields in ({}, ask):
                with self.subTest(total=total, fields=fields):
                    self.link_items("Tell me everything.")
                    before, counted = self.link_history(), len(self.posts("/v1/responses/input_tokens"))
                    event, = self.send("response.create", response={
                        "tools": [], "tool_choice": "none", **fields, "max_output_tokens": total})
                    self.assertEqual((event.error.code, event.error.param, event.error.maximum, event.error.event_id),
                                     ("invalid_value", "response.max_output_tokens", total - 1, "client"))
                    self.assertEqual(self.link_history(), before)
                    self.assertEqual(len(self.posts("/v1/responses/input_tokens")), counted)
                    # The next reply works, and only a reply that sets its own limit leaves the session's.
                    for own, limit in ((1500, 1500), (None, 60)):
                        sent = self.link_reply(**fields, **({"max_output_tokens": own} if own else {}))
                        self.assertEqual(self.replies()[-1]["max_output_tokens"], limit)
                        self.assertEqual("Old words" in sent, fields is not ask)
        # A large limit that fits only without the older turns keeps its value.
        self.link_items("Tell me everything.")
        self.assertNotIn("Old words", self.link_reply(max_output_tokens=6000))
        self.assertEqual(self.replies()[-1]["max_output_tokens"], 6000)

    def test_link_recovers_from_a_limit_that_leaves_no_room_for_a_prompt(self):
        self.connect("limited", link=True)
        receipt, = self.send("session.update", session={"type": "realtime", "max_output_tokens": 8191})
        self.assertIs(receipt.max_output_tokens_confirmed, True)
        ask = {"conversation": "none", "output_modalities": ["text"], "input": [self.user("Hi")]}
        for fields in ({}, ask):
            with self.subTest(fields=fields):
                # Only the reply with its own limit fits. The next one uses the session's limit again.
                for own, status in ((None, "input_too_long"), (60, "incomplete"), (None, "input_too_long")):
                    before = self.link_history()
                    if not fields:
                        self.link_items("Hi")
                    self.link_reply(status, **fields, **({"max_output_tokens": own} if own else {}))
                    if own:
                        self.assertEqual(self.replies()[-1]["max_output_tokens"], own)
                    else:
                        self.assertEqual(self.link_history(), before)

    def test_link_keeps_the_words_of_a_cut_answer_that_a_decision_chose(self):
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        decider.score.return_value = (0.9, 0)
        for link, limit, asked, status, text in (
                (True, 60, "Which way?", "incomplete", "Take the second"),
                (True, 60, "Report the cut. Which way?", "incomplete", "Take the second"),
                (True, 2000, "Which way?", "completed", "Take the second street."),
                (True, 60, "Follow me", "failed", None),  # A cut action.
                (True, None, "Which way?", "failed", None), (False, 60, "Which way?", "failed", None)):
            with self.subTest(link=link, limit=limit, asked=asked):
                self.connect("limited", load=Mock(return_value=decider), link=link)
                self.accept("session.update", "session.updated", session={
                    "type": "realtime", "tools": [], "decision_model": "enabled",
                    **({"max_output_tokens": limit} if limit else {})})
                self.accept("conversation.item.create", "conversation.item.created", item=self.user(asked))
                self.accept("response.create", "response.created", response={
                    "tools": [self.NOTE], "tool_choice": "auto"})
                *events, done = self.events()
                self.assertIn("json_schema", self.posts("/v1/responses")[-1])
                self.assertEqual(done.response.status, status)
                self.assertFalse([e for e in events if "function_call" in e.type])
                if text:
                    self.assertEqual("".join(e.delta for e in events if e.type.endswith("transcript.delta")), text)
                if status == "incomplete":
                    self.assertEqual(done.response.status_details.reason, "max_output_tokens")

    def link_items(self, *items):
        """Add input under client IDs, as the Rust host does. Return the IDs."""
        ids = []
        for item in items:
            self.added = getattr(self, "added", 0) + 1
            ids.append(f"i{self.added}")
            item = self.user(item) if isinstance(item, str) else item
            self.accept("conversation.item.create", "conversation.item.created", item={**item, "id": ids[-1]})
        return ids

    def link_reply(self, expected="completed", counts=None, **response):
        """Ask for a Link reply. Return the request that reached the model as text, or None after an overflow."""
        counted, sent = len(self.posts("/v1/responses/input_tokens")), len(self.replies())
        self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none", **response})
        done = self.events()[-1].response
        counted = self.posts("/v1/responses/input_tokens")[counted:]
        if counts is not None:
            self.assertEqual(len(counted), counts)
        if expected == "input_too_long":
            self.assertEqual((done.status, done.output, done.status_details.error.type), ("failed", [], expected))
            self.assertEqual(len(self.replies()), sent)
            return None
        self.assertEqual(done.status, expected)
        self.call = next((item.call_id for item in done.output if item.type == "function_call"), None)
        generated = self.replies()[-1]
        # The model gets the request that was counted last.
        self.assertEqual(counted[-1], {key: value for key, value in generated.items()
                                       if key not in ("stream", "temperature", "max_output_tokens")})
        return json.dumps(generated["input"], ensure_ascii=False)

    def replies(self):
        """The generation requests, without the warm-up."""
        return [body for body in self.posts("/v1/responses") if body.get("stream")]

    def link_history(self):
        return [item.id for item in self.state.runtime_config.chat.copy().buffer]

    STATE, EVENT = cuda.voice.CONTEXT_MARK, cuda.voice.EVENT_MARK

    def test_link_keeps_every_turn_that_fits(self):
        self.connect("remembered", link=True)
        count, requests = self.model.client.count_tokens, len(self.posts("/v1/responses"))
        turns = cuts = first = 0
        with patch.object(self.model.client, "count_tokens", side_effect=lambda **body: count(**body) * 2 // 5):
            while cuts < 2:
                self.link_items(f"{self.STATE} state<{turns}>", f"words<{turns}>")
                sent = self.link_reply()
                kept = range(int(re.search(r"state<(\d+)>", sent)[1]), turns + 1)
                for name, there in ("state", kept), ("words", kept), ("reply", kept[:-1]):
                    self.assertEqual([int(n) for n in re.findall(name + r"<(\d+)>", sent)], list(there))
                turns += 1
                if kept[0] != first:
                    # A cut makes room for a quarter of the context, however short the turns are.
                    self.assertGreater(kept[0] - first, (turns - first) // 5)
                    self.assertGreater(turns, 41)
                    cuts, first = cuts + 1, kept[0]
        # One count for each turn, one more for each cut and no request for a summary.
        self.assertEqual(len(self.posts("/v1/responses/input_tokens")), turns + cuts)
        self.assertEqual(len(self.posts("/v1/responses")), requests + turns)
        self.assertIsNone(self.state.runtime_config.chat._compact_thread)

    def test_only_a_countable_model_ignores_the_number_of_messages(self):
        from queue import Queue
        from threading import Event
        from unittest.mock import Mock
        import httpx2
        from speech_to_speech.api.openai_realtime.service import RealtimeService
        from speech_to_speech.LLM.chat import make_user_message

        class Client(Mock):
            def count_tokens(self, **request):
                """The packaged model server's client has this method."""

        for link, countable, kept in ((True, True, 61), (True, False, 60), (False, True, 61), (False, False, 60)):
            with self.subTest(link=link, countable=countable):
                queues = [Queue() for _ in range(3)]
                service = RealtimeService(text_prompt_queue=queues[0], chat_size=30)
                model, processor, voice = (
                    Mock(queue_in=q, queue_out=out, stream=countable or not link, checks_call_stream=True,
                         client=Client() if countable else Mock(), stop_event=Event(),
                         request_timeout=httpx2.Timeout(1)) for q, out in zip(queues, (*queues[1:], Queue())))
                cuda.voice.order_replies(
                    SimpleNamespace(handlers=[model, processor, voice], service=service, cancel_scope=Mock(),
                                    text_prompt_queue=queues[0]), Mock() if link else None)
                chat = service._state(service.register()).runtime_config.chat
                for i in range(61):
                    chat.add_item(make_user_message(str(i)))
                self.assertEqual(len(chat.buffer), kept)

    def test_a_client_that_also_streams_is_wrapped_once(self):
        from queue import Queue
        from threading import Event
        from unittest.mock import Mock

        wrapped = []

        class Client(SimpleNamespace):
            def __setattr__(self, name, value):
                wrapped.append((self.name, name))
                super().__setattr__(name, value)

        first, second = (Client(name=name, _prepare_request=Mock(), _sleep_for_retry=Mock())
                         for name in ("first", "second"))
        for streaming, expected in (first, ["first"]), (second, ["first", "second"]):
            with self.subTest(streaming=streaming.name):
                wrapped.clear()
                queues = [Queue() for _ in range(4)]
                model, processor, voice = (Mock(queue_in=q, queue_out=out, stream=True, stop_event=Event())
                                           for q, out in zip(queues, queues[1:]))
                model.client, model._streaming_client = first, lambda: streaming
                cuda.voice.order_replies(SimpleNamespace(handlers=[model, processor, voice], cancel_scope=Mock(),
                                                         text_prompt_queue=queues[0]))
                self.assertEqual([client for client, name in wrapped if name == "_prepare_request"], expected)

    def test_link_drops_the_oldest_whole_turns_when_a_request_does_not_fit(self):
        for spoken in (False, True):  # Reviewed speech puts the words before the state.
            with self.subTest(spoken=spoken):
                self.connect(link=True, instructions="Guide the user.")
                cuts = first = 0
                for i in range(40):
                    turn = (f"{self.STATE} state<{i}> " + "x" * 600, f"words<{i}>")
                    self.link_items(*(reversed(turn) if spoken else turn))
                    sent = self.link_reply()
                    states, words = ([int(n) for n in re.findall(name + r"<(\d+)>", sent)]
                                     for name in ("state", "words"))
                    self.assertEqual(states, words)
                    self.assertEqual(words, list(range(words[0], i + 1)))
                    self.assertIn("Guide the user.", sent)
                    cuts, first = cuts + (words[0] != first), words[0]
                    users = [item for item in self.state.runtime_config.chat.buffer if item.type == "message"
                             and item.role == "user"]
                    self.assertEqual(len(users), 2 * len(words))
                # Each cut leaves room for more than one turn.
                self.assertGreater(cuts, 1)
                self.assertLess(cuts, 20)
                self.assertEqual(len(self.posts("/v1/responses/input_tokens")), 40 + cuts)

    def test_link_forgets_only_a_turn_that_cannot_fit(self):
        self.connect(link=True)
        self.link_items(f"{self.STATE} old state", "Old words")
        self.link_reply()
        before = self.link_history()
        big = "y" * 9000
        for turn in ((f"{self.STATE} {big}", "What now?"), ("What now?", f"{self.STATE} {big}"),
                     (f"{self.STATE} now", big), (f"{self.EVENT} bell {big}",)):
            with self.subTest(turn=[text[:20] for text in turn]):
                self.link_items(*turn)
                self.link_reply("input_too_long", counts=2)
                self.assertEqual(self.link_history(), before)
                self.assertFalse(self.state.in_response or self.state.response_pending)
        self.link_items(f"{self.STATE} new state", "New words")
        sent = self.link_reply(counts=1)
        for text in ("old state", "Old words", "new state", "New words"):
            self.assertIn(text, sent)
        self.assertNotIn("yyy", sent)

    def test_link_does_not_keep_an_unanswered_turn(self):
        self.connect(link=True)
        # The user moved on before the first reply, so two turns wait in a row.
        self.link_items(f"{self.STATE} first " + "y" * 9000, "First words")
        self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
        self.prompts.get_nowait()
        self.service.finish_response(self.session, status="cancelled", reason="client_cancelled")
        ids = self.link_items(f"{self.STATE} second", "Second words")
        sent = self.link_reply(counts=2)
        self.assertNotIn("First words", sent)
        self.assertIn("second", sent)
        self.assertEqual(self.link_history()[:2], ids)
        # The first turn never got as far as a request.
        self.link_items(f"{self.STATE} third " + "y" * 9000, "Third words")
        ids = self.link_items(f"{self.STATE} fourth", "Fourth words")
        self.assertNotIn("Third words", self.link_reply())
        self.assertEqual(self.link_history()[:2], ids)
        turns = self.state.runtime_config._boubou_turns
        self.assertEqual([turns[item] for item in ids], [ids[0]] * 2)

    TOOL = {"type": "function", "name": "follow", "parameters": {"type": "object", "properties": {}}}

    def link_call(self, state="port"):
        """An old turn, then a turn whose reply is a call. Return the old and current IDs."""
        self.connect("limited", link=True)
        old = self.link_items(f"{self.STATE} old " + "x" * 4000, "Old words")
        self.link_reply()
        asked = self.link_items(f"{self.STATE} {state}", "Follow me")
        self.link_reply(tools=[self.TOOL], tool_choice="auto")
        return old, asked

    def output(self, text):
        return {"type": "function_call_output", "call_id": self.call, "output": text}

    def test_link_keeps_a_call_with_a_result_that_waits_for_its_reply(self):
        old, asked = self.link_call()
        result = self.link_items(self.output("refused " + "z" * 4500))
        # The reply to the result comes after the reply to an event.
        event, = self.link_items(f"{self.EVENT} bell " + "b" * 1500)
        for request in ("event", "result"):
            with self.subTest(request=request):
                sent = self.link_reply()
                for text in ("port", "Follow me", "refused", "bell"):
                    self.assertIn(text, sent)
                self.assertNotIn("Old words", sent)
        current = cuda.voice.actions.link_turn(self.state.runtime_config, self.STATE, self.EVENT)[1]
        self.assertEqual(current, asked[0])
        history = self.link_history()
        self.assertFalse(set(old) & set(history))
        self.assertLessEqual({*asked, *result, event}, set(history))
        # A result that cannot fit takes its whole turn with it, so no request is left to repeat.
        old, asked = self.link_call()
        before = self.link_history()
        self.link_items(self.output("done " + "z" * 9000))
        self.link_reply("input_too_long")
        self.assertEqual(self.link_history(), before[:before.index(asked[0])])

    def test_link_keeps_a_waiting_result_behind_two_events(self):
        old, asked = self.link_call()
        result = self.link_items(self.output("refused: door locked"))
        self.link_items(f"{self.EVENT} first " + "b" * 2500)
        self.assertIn("door locked", self.link_reply())
        second = self.link_items(f"{self.EVENT} second " + "b" * 5000)
        for request in ("event", "result"):
            with self.subTest(request=request):
                sent = self.link_reply()
                for text in ("Follow me", "door locked", "second"):
                    self.assertIn(text, sent)
                self.assertNotIn("first", sent)
        self.assertLessEqual({*asked, *result, *second}, set(self.link_history()))

    def test_link_keeps_a_correction_behind_an_event_with_the_request_it_answers(self):
        # The second case fits only when the event is not counted as part of the turn.
        for state, event, result in ((3000, 3000, 800), (300, 4000, 3600)):
            with self.subTest(state=state):
                old, asked = self.link_call("port " + "x" * state)
                self.link_items(self.output("refused: door locked"))
                bell = self.link_items(f"{self.EVENT} bell " + "b" * event)
                self.link_reply()
                self.link_reply(tools=[self.TOOL], tool_choice="auto")
                self.link_items(self.output("done " + "z" * result))
                sent = self.link_reply()
                for text in ("port", "Follow me", "door locked", "done z"):
                    self.assertIn(text, sent)
                self.assertNotIn("bell", sent)
                self.assertLessEqual(set(asked), set(self.link_history()))
                self.assertFalse({*old, *bell} & set(self.link_history()))

    def test_link_drops_a_result_before_it_fails_an_event(self):
        for state, result in (("port " + "x" * 5500, "started"), ("port", "done " + "z" * 9000)):
            with self.subTest(result=result[:10]):
                old, asked = self.link_call(state)
                self.link_items(self.output(result))
                event = self.link_items(f"{self.EVENT} bell " + "b" * 2500)
                sent = self.link_reply()
                self.assertIn("bell", sent)
                self.assertNotIn("Follow me", sent)
                self.assertEqual(self.link_history()[:1], event)
                self.assertFalse({*old, *asked} & set(self.link_history()))

    def test_link_drops_a_call_with_a_result_that_came_after_a_newer_turn(self):
        self.link_call()
        words = self.link_items(f"{self.STATE} newer " + "n" * 3000, "Newer words")
        self.link_items(self.output("done " + "z" * 5000))
        sent = self.link_reply()
        self.assertIn("Newer words", sent)
        for text in ("Follow me", "done zz", "function_call", "context, not said by the user] {"):
            self.assertNotIn(text, sent)
        self.assertEqual(self.link_history()[:2], words)
        self.assertFalse({"function_call", "function_call_output"} & {
            item.type for item in self.state.runtime_config.chat.buffer})

    def test_link_fits_the_request_that_a_decision_selected(self):
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        decider.score.return_value = (0.9, 0)
        self.connect("action", load=Mock(return_value=decider), link=True)
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "decision_model": "enabled"})
        self.link_items(f"{self.STATE} old " + "x" * 7000, "Old words")
        self.link_reply()
        self.link_items(f"{self.STATE} port", "Follow me")
        self.accept("response.create", "response.created", response={"tools": [self.TOOL], "tool_choice": "auto"})
        self.assertEqual(self.events()[-1].response.output[0].type, "function_call")
        self.assertEqual(decider.score.call_args.args[:3], ("Follow me", [("user", "Old words")], "port"))
        generated = self.posts("/v1/responses")[-1]
        self.assertIn("json_schema", generated)
        self.assertNotIn("Old words", json.dumps(generated))
        self.assertIn("port", json.dumps(generated))

    def test_link_changes_no_history_after_a_cancel_or_a_failed_count(self):
        for stop in ("cancel", "fail"):
            with self.subTest(stop):
                self.connect(link=True)
                self.link_items(f"{self.STATE} old " + "x" * 4500, "Old words")
                self.link_reply()
                self.link_items(f"{self.STATE} new " + "y" * 4500, "New words")
                before = self.link_history()
                count, calls = self.model.client.count_tokens, []

                def interrupted(**request):
                    calls.append(count(**request))
                    if len(calls) == 2:
                        if stop == "fail":
                            raise RuntimeError("PRIVATE")
                        self.unit.cancel_scope.cancel()
                    return calls[-1]

                with patch.object(self.model.client, "count_tokens", side_effect=interrupted):
                    self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
                    *_, end = self.model.process(self.prompts.get_nowait())
                list(self.speaker.process(end))
                self.service.finish_response(self.session)
                self.assertGreater(calls[0], 8192 - 256)
                self.assertLess(calls[1], 8192 - 256)
                self.assertNotIn("too long", str(end.error))
                self.assertIsNone(getattr(end, "_boubou_app_error", None))
                self.assertEqual(self.link_history(), before)
                self.link_items(f"{self.STATE} next", "Next words")
                self.assertIn("Next words", self.link_reply())

    def test_link_counts_few_requests(self):
        # The estimate and then every halving can fail.
        self.connect(link=True)
        for i in range(59):
            self.link_items(f"{self.EVENT} bell<{i}>")
        ids = self.link_items(f"{self.EVENT} last")
        with patch.object(self.model.client, "count_tokens", return_value=8192) as count:
            self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
            self.assertEqual(self.events()[-1].response.status_details.error.type, "input_too_long")
        self.assertLessEqual(count.call_count, 8)
        self.assertEqual(len(self.link_history()), 59)
        self.assertNotIn(ids[0], self.link_history())

    def ask(self, text):
        return dict(conversation="none", output_modalities=["text"], tools=[], input=[self.user(text)])

    def test_link_waits_for_a_model_that_is_slower_than_the_read_timeout(self):
        self.connect(link=True, limit=1)
        self.model.client.context_tokens()  # Read once.
        http = self.model.client._client
        with patch.object(http, "send", wraps=http.send) as send:
            self.link_items("A slow reply")
            self.link_reply()
            self.link_reply(**self.ask("A slow reply"))
            self.model.compactor([self.user("Old words")])
        # Counting and history summaries, which have no deadline of the host, keep their own limits.
        self.assertEqual([call.args[0].extensions["timeout"]["read"] for call in send.call_args_list],
                         [5, None, 5, None, 1])
        self.assertEqual({call.args[0].extensions["timeout"]["connect"] for call in send.call_args_list}, {1, 5})
        # A cancel must never reach a socket that the next request uses.
        self.assertEqual({call.args[0].headers["Connection"] for call in send.call_args_list}, {"close"})
        self.assertEqual(len(self.replies()), 2)
        # A connection that really fails is still a failure.
        self.accept("response.create", "response.created", response=self.ask("drop reply"))
        with self.assertLogs(level="ERROR"):
            self.assertEqual(self.events()[-1].response.status, "failed")
        self.assertEqual(len(self.replies()), 3)

    def test_public_realtime_keeps_the_read_timeout(self):
        self.connect(limit=1)
        self.accept("response.create", "response.created", response=self.ask("A slow reply"))
        with self.assertLogs(level="ERROR"):
            events = self.events()
        self.assertEqual(events[-1].response.status, "failed")
        self.assertEqual([event.error.message for event in events if event.type == "error"],
                         ["The packaged language model request failed."])
        self.assertEqual(len(self.replies()), 1)

    def reachy_mini(self, *kinds, **changes):
        """Send these messages of REACHY_MINI in order. Return all events sent back."""
        return [event for kind in kinds for event in self.send(**{**REACHY_MINI[kind], **changes})]

    def test_a_refused_voice_or_language_of_the_reachy_mini_app_also_loses_its_instructions_and_tools(self):
        # This runner offers no voice to choose.
        for voice, language, refused in (("Aiden", "auto", "session.audio.output.voice"), (None, "auto", None),
                                         (None, "fr", "session.audio.input.transcription.language")):
            with self.subTest(voice=voice, language=language):
                self.connect(instructions="You are Boubou.")
                # As with Parakeet, which takes no language code.
                self.service.stt_supported_languages = set()
                cuda.voice.name_refused_language(self.service)
                setup = json.loads(json.dumps(REACHY_MINI["setup"]))
                setup["session"]["audio"]["input"]["transcription"]["language"] = language
                if voice is None:
                    del setup["session"]["audio"]["output"]["voice"]
                # The app does not wait for an answer to its setup.
                setup = self.send(**setup)
                rest = self.reachy_mini("greeting", "reply")
                self.assertEqual([event.type for event in setup + rest],
                                 ["error" if refused else "session.updated", "conversation.item.created",
                                  "response.created"])
                self.assertEqual(self.events()[-1].response.status, "completed")
                request = self.replies()[-1]
                self.assertIn("Start the conversation now", str(request))
                self.assertEqual("You are Reachy Mini." in str(request), refused is None)
                self.assertEqual([tool["name"] for tool in request.get("tools") or []],
                                 [] if refused else ["camera"])
                if refused:
                    self.assertEqual(setup[0].error.param, refused)
                    self.assertIn("You are Boubou.", str(request))

    def test_the_reachy_mini_app_chooses_an_offered_voice_with_its_instructions_and_tools(self):
        from speech_to_speech.pipeline.messages import TTSInput

        self.connect(instructions="You are Boubou.", voices=QWEN_VOICES)
        (setup,) = self.reachy_mini("setup")
        self.assertEqual((setup.type, setup.session.audio.output.voice), ("session.updated", "aiden"))
        self.assertEqual([event.type for event in self.reachy_mini("greeting", "reply")],
                         ["conversation.item.created", "response.created"])
        self.assertEqual(self.events()[-1].response.status, "completed")
        request = self.replies()[-1]
        self.assertIn("You are Reachy Mini.", str(request))
        self.assertEqual([tool["name"] for tool in request.get("tools") or []], ["camera"])
        # The engine gets its own name and the session keeps the ID. The next session has the startup voice.
        for session, engine in ((self.session, "Aiden"), (self.service.register(), None)):
            config = self.service._state(session).runtime_config
            list(self.speaker.process(TTSInput(text="Hello.", runtime_config=config, tts_language_code=None)))
            self.assertEqual(cuda.voice._session_voice(self.spoken[-1].runtime_config), engine)
        self.assertEqual(cuda.voice._session_voice(self.state.runtime_config), "aiden")

    def test_a_session_chooses_only_an_offered_voice_and_only_before_its_conversation_starts(self):
        self.connect(voices=QWEN_VOICES)

        def output(voice):
            return {"audio": {"output": {"format": {"type": "audio/pcm", "rate": None}, "voice": voice}}}

        def refused(code, param, kind="session.update", **settings):
            """The whole event is refused, and nothing changes."""
            field, before = kind.split(".")[0], self.state.runtime_config.session.model_dump()
            body = {"type": "realtime", **settings} if field == "session" else settings
            (event,) = self.send(kind, **{field: {"instructions": "Never apply.", **body}})
            self.assertEqual((event.type, event.error.code, event.error.param, event.error.event_id),
                             ("error", code, param, "client"))
            self.assertEqual(self.state.runtime_config.session.model_dump(), before)
            self.assertTrue(self.prompts.empty())
            return event.error.message

        def chosen(voice):
            (event,) = self.send("session.update", session={"type": "realtime", **output(voice)})
            self.assertEqual(event.type, "session.updated")
            return event.session.audio.output.voice

        # An unoffered name, a path or a private voice. The message lists only offered IDs.
        for name in ("Luna", "/tmp/voice.wav", "shared-1a2b3c4d", ""):
            with self.subTest(name=name):
                message = refused("invalid_value", "session.audio.output.voice", **output(name))
                self.assertIn("vivian, aiden", message)
                self.assertTrue(not name or name not in message)
        for value in ({"id": "aiden"}, False):
            refused("unsupported_parameter", "session.audio.output.voice", **output(value))
        refused("unsupported_parameter", "session.voice", voice="aiden")
        refused("unsupported_parameter", "response.audio.output.voice", "response.create", **output("aiden"))

        # The setup can choose again. ASCII case does not matter, and an update without the field keeps the voice.
        self.assertEqual(chosen("AIDEN"), "aiden")
        self.assertEqual(chosen("Vivian"), "vivian")
        (event,) = self.send("session.update", session={"type": "realtime", "instructions": "Hello."})
        self.assertEqual(event.session.audio.output.voice, "vivian")

        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Hello."))
        self.assertIn("conversation has started",
                      refused("invalid_value", "session.audio.output.voice", **output("aiden")))
        self.assertEqual(chosen("VIVIAN"), "vivian")

    def refuse_picture(self, kind, param, **fields):
        """The whole event is refused, and nothing changes."""
        def state():
            return (self.state.runtime_config.chat.copy(deep=True).buffer, list(self.state.deferred_items),
                    self.prompts.qsize(), len(self.posts("/v1/responses/input_tokens")))

        before = state()
        (event,) = self.send(kind, **fields)
        self.assertEqual(
            (event.type, event.error.type, event.error.code, event.error.param, event.error.event_id),
            ("error", "invalid_request_error", "unsupported_parameter", param, "client"))
        self.assertEqual(event.error.message, "BouBou cannot see pictures. Send text instead.")
        self.assertEqual(state(), before)

    def test_a_refused_picture_of_the_reachy_mini_app_does_not_disturb_later_replies(self):
        """The app's own 1280x720 picture is over 64 KiB, so `boubou serve` closes the session with code 1009 instead.
        Only a smaller one gets here."""
        from openai.types.realtime import RealtimeConversationItemFunctionCall

        self.connect()
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("What do you see?"))
        self.state.runtime_config.chat.add_ordered_function_call(RealtimeConversationItemFunctionCall(
            type="function_call", call_id="call_1", name="camera", arguments='{"question": "What do you see?"}'))
        self.assertEqual([event.type for event in self.reachy_mini("tool result")], ["conversation.item.created"])
        self.refuse_picture(**REACHY_MINI["picture"], param="item.content[0].type")
        picture = REACHY_MINI["picture"]["item"]
        self.assertEqual([event.type for event in self.reachy_mini("reply")], ["response.created"])
        self.refuse_picture("conversation.item.create", "item.content[0].type", item=picture)  # During a reply.
        self.assertEqual(self.events()[-1].response.status, "completed")
        self.assertIn("image_attached", str(self.replies()[-1]))
        for conversation in ("auto", "none", "auto"):
            self.accept("conversation.item.create", "conversation.item.created", item=self.user("Thank you."))
            self.accept("response.create", "response.created", response={"conversation": conversation})
            self.assertEqual(self.events()[-1].response.status, "completed")
        self.assertEqual(len(self.replies()), 4)
        self.assertNotIn("input_image", str(self.posts("/v1/responses")))

    def test_a_picture_is_refused_wherever_it_can_be_sent(self):
        self.connect()
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Hello"))
        text, picture = self.user("What is this?"), REACHY_MINI["picture"]["item"]
        both = {**text, "content": text["content"] + picture["content"]}
        self.refuse_picture("conversation.item.create", "item.content[1].type", item=both)
        for role in ("system", "assistant"):
            self.refuse_picture("conversation.item.create", "item.content[0].type", item={**picture, "role": role})
        for conversation in ("none", "auto"):
            self.refuse_picture("response.create", "response.input[1].content[1].type", response={
                "conversation": conversation, "input": [text, both]})
        self.accept("response.create", "response.created", response={"conversation": "none", "input": [text]})
        self.assertEqual(self.events()[-1].response.status, "completed")
        # The pinned runner itself refuses the kinds of content that it does not know, also in a tool result.
        for item in ({**text, "content": [{"type": "input_file", "file_id": "file_1"}]},
                     {"type": "function_call_output", "call_id": "call_1", "output": picture["content"]}):
            (event,) = self.send("conversation.item.create", item=item)
            self.assertEqual((event.type, event.error.type), ("error", "unknown_or_invalid_event"))

    def test_a_host_with_typed_turns_only_loads_no_recognizer(self):
        from queue import Queue
        from threading import Event
        from types import SimpleNamespace
        from speech_to_speech.backend_registry import STT_BACKENDS
        from speech_to_speech.STT.base_stt_handler import BaseSTTHandler

        context = SimpleNamespace(stop_event=Event(), queue_in=Queue(), queue_out=Queue())
        with patch.dict(STT_BACKENDS):
            cuda.voice.leave_out_recognition()
            for name in ("parakeet-tdt", "whisper", "mlx-audio-whisper"):
                handler = STT_BACKENDS[name].create_handler(context, {"model_name": "absent"})
                self.assertIsInstance(handler, BaseSTTHandler)
                self.assertEqual((handler.queue_in, handler.queue_out), (context.queue_in, context.queue_out))
                self.assertEqual(list(handler.process(object())), [])

    def test_only_a_language_model_that_the_owner_chose_gets_pictures(self):
        import asyncio
        from contextlib import nullcontext
        from unittest.mock import AsyncMock, Mock

        linux = ["--llm_backend", "responses-api", "--model_name", "qwen", "--responses_api_base_url", cuda.MODEL_URL]
        mac = ["--llm_backend", "mlx-lm", "--model_name", "packaged"]
        other = ("--responses_api_base_url", "http://127.0.0.1:1")
        changes = ("preserve_qwen_user_turns", "note_stopped_requests", "keep_heard_wide_text", "disable_tool_prefetch",
                   "drop_failure_text", "speak_by_sentence", "use_listener", "set_spoken_rules", "end_input_on_request",
                   "speak_at_24k", "read_aloud", "set_reply_language", "wait_for_speech")
        for options, extra, pictures in (
                (linux, (), False), (linux, ("--tts", "kokoro"), False), (linux, other, True),
                (linux, ("--llm-backend", "chat-completions"), False), (linux, ("--model-name=other",), False),
                (linux, ("--llm_is_vlm",), False), (linux, ("--llm-backend", "chat-completions", *other), True),
                (linux, ("--llm-backend", "transformers"), False),
                (linux, ("--llm-backend", "transformers", "--llm_is_vlm"), True),
                (mac, (), False), (mac, ("--model_name", "other"), False), (mac, other, False),
                (mac, ("--llm_is_vlm",), True), (mac, ("--llm-is-vlm", "--tts", "kokoro"), True),
                (mac, ("--llm_is_vlm", "true"), True), (mac, ("--llm_is_vlm", "false"), False),
                (mac, ("--llm-is-vlm=False",), False), (mac, ("--llm-backend", "responses-api"), True),
                (mac, ("--llm-backend", "responses-api", *other), True)):
            with self.subTest(options=options, extra=extra), patch.dict(os.environ), \
                    patch.object(sys, "pycache_prefix", sys.pycache_prefix), \
                    patch.dict(sys.modules, {"speech_to_speech.s2s_pipeline": Mock()}), \
                    patch.multiple(cuda.voice, private_channel=lambda: (nullcontext(), b"a" * 64),
                                   **{name: Mock() for name in changes}):
                cuda.voice.run("serve", "test", "cache", "manifest", *extra,
                               prepare=lambda *_: (list(options), nullcontext()))
                self.assertIs(cuda.voice.wait_for_speech.call_args.kwargs["pictures"], pictures)
        dispatch, picture = AsyncMock(), {"type": REACHY_MINI["picture"]["kind"], "item": REACHY_MINI["picture"]["item"]}
        asyncio.run(cuda.voice.keep_startup_voice(dispatch, pictures=True)("unit", "session", picture, "wire"))
        dispatch.assert_awaited_once_with("unit", "session", picture, "wire", transport_kind="websocket")

    def test_the_reachy_mini_app_stops_a_reply_by_its_id_and_asks_at_once(self):
        self.connect()
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Tell me a story."))
        created, = self.reachy_mini("reply")
        cancelled = self.reachy_mini("stop", response_id=created.response.id)
        self.assertEqual([(event.type, event.response.id, event.response.status) for event in cancelled],
                         [("response.done", created.response.id, "cancelled")])
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("What is two plus two?"))
        self.assertEqual([event.type for event in self.reachy_mini("reply")], ["response.created"])
        self.assertEqual(self.events()[-1].response.status, "completed")
        self.assertIn("What is two plus two?", str(self.replies()[-1]))

    def stop_silent_reply(self, stop, *, counting=False):
        """Stop a reply that still waits for its count or the model's first byte.
        Return the seconds until the worker is free."""
        from concurrent.futures import ThreadPoolExecutor

        sent = (lambda: self.posts("/v1/responses/input_tokens")) if counting else self.replies
        self.link_items("A slow count" if counting else "A slow reply")
        self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
        with ThreadPoolExecutor(1) as worker, self.assertNoLogs(level="ERROR"):
            reply = worker.submit(lambda: list(self.model.process(self.prompts.get_nowait())))
            while not sent():
                time.sleep(0.01)
            time.sleep(0.05)  # The request is written. The worker reads.
            started = time.monotonic()
            stop()
            outputs = reply.result(5)
            seconds = time.monotonic() - started
        for end in outputs:
            self.assertIsNone(end.error)
            list(self.speaker.process(end))
        self.assertEqual(len(sent()), 1)
        return seconds

    def test_a_cancel_ends_a_silent_request_and_the_next_reply_works(self):
        for link in (True, False):
            with self.subTest(link=link), patch("openai._base_client.SyncAPIClient._sleep_for_retry") as retry:
                self.connect(link=link)
                sent = []
                self.assertLess(self.stop_silent_reply(lambda: sent.extend(self.send("response.cancel"))), 1)
                self.assertEqual([(event.type, event.response.status) for event in sent],
                                 [("response.done", "cancelled")])
                retry.assert_not_called()
                self.link_items("Next words")
                self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
                self.assertEqual(self.events()[-1].response.status, "completed")
                self.assertEqual(len(self.replies()), 2)

    def test_a_cancel_ends_a_silent_count(self):
        self.connect(link=True)
        self.assertLess(self.stop_silent_reply(lambda: self.send("response.cancel"), counting=True), 1)
        self.assertEqual(self.replies(), [])

    def test_a_cancel_ends_a_summary_that_holds_the_model(self):
        from concurrent.futures import ThreadPoolExecutor

        self.connect(link=True)
        with ThreadPoolExecutor(1) as worker:
            summary = worker.submit(self.model.compactor, [self.user("A slow summary")])
            while "A slow summary" not in str(self.posts("/v1/responses")):
                time.sleep(0.01)
            time.sleep(0.05)  # The worker reads.
            self.accept("conversation.item.create", "conversation.item.created", item=self.user("Hello"))
            self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
            started = time.monotonic()
            self.send("response.cancel")
            self.assertIsInstance(summary.exception(5), cuda.ModelError)
            self.assertLess(time.monotonic() - started, 1)
        self.assertEqual(self.model.compactor([self.user("Old words")]).user_summary, "asked")

    def test_a_lost_connection_or_shutdown_ends_a_silent_request(self):
        import asyncio
        from unittest.mock import AsyncMock
        from speech_to_speech.api.openai_realtime import websocket_router

        async def disconnect():
            with patch.object(websocket_router, "_release_unit_after_drain", AsyncMock()):
                websocket_router._release_session(self.unit, self.session)

        for stop in (lambda: asyncio.run(disconnect()), lambda: self.model.stop_event.set()):
            self.connect(link=True)
            self.assertLess(self.stop_silent_reply(stop), 1)

    def test_a_cancel_while_the_model_connects_sends_no_prompt(self):
        import httpcore2

        self.connect(link=True)
        self.model.client.context_tokens()  # Read once.
        self.link_items("Hello")
        connect = httpcore2.SyncBackend.connect_unix_socket

        def cancelled(*args, **kwargs):
            stream = connect(*args, **kwargs)
            if self.posts("/v1/responses/input_tokens"):  # The next request is the reply.
                self.unit.cancel_scope.cancel()
            return stream

        self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
        with patch.object(httpcore2.SyncBackend, "connect_unix_socket", cancelled):
            end, = self.model.process(self.prompts.get_nowait())
        self.assertIsNone(end.error)
        self.assertEqual(self.replies(), [])
        list(self.speaker.process(end))
        self.service.finish_response(self.session)
        self.link_reply()

    def test_link_ask_never_changes_the_history(self):
        self.connect(link=True)
        self.link_items(f"{self.STATE} port", "Words")
        self.link_reply()
        before = self.link_history()
        ask = {"conversation": "none", "output_modalities": ["text"], "instructions": "Summarize."}
        self.link_reply("input_too_long", counts=1, input=[self.user("y" * 9000)], **ask)
        self.assertNotIn("port", self.link_reply(counts=1, input=[self.user("Notes")], **ask))
        self.assertEqual(self.link_history(), before)

    def finished(self, status, limit):
        """End the queued reply, whose request must carry `limit`, and return its output."""
        *_, done = self.events()
        self.assertEqual(self.posts("/v1/responses")[-1].get("max_output_tokens"), limit)
        self.assertEqual(done.response.status, status)
        if status == "incomplete":
            self.assertEqual(done.response.status_details.reason, "max_output_tokens")
        self.assertLessEqual({item.status for item in done.response.output}, {status})
        return done.response.output

    def test_a_reply_stops_at_its_limit_and_reports_the_cut(self):
        self.connect("limited")
        chat = self.state.runtime_config.chat
        text = {"output_modalities": ["text"], "input": [self.user("Hello")]}
        # A natural end on the last allowed token looks the same as a cut.
        for session, own, limit, status in ((None, 299, 299, "incomplete"), (None, 300, 300, "incomplete"),
                                            (None, 301, 301, "completed"), (None, None, None, "completed"),
                                            (20, None, 20, "incomplete"), (20, 301, 301, "completed"),
                                            (400, 20, 20, "incomplete"), (20, "inf", None, "completed")):
            with self.subTest(session=session, own=own):
                self.accept("session.update", "session.updated", session={
                    "type": "realtime", "max_output_tokens": session or "inf"})
                before = len(chat.buffer)
                self.accept("response.create", "response.created", response={
                    **text, **({"max_output_tokens": own} if own else {})})
                self.finished(status, limit)
                self.assertEqual(len(chat.buffer) - before, 2 if status == "completed" else 1)
        self.accept("session.update", "session.updated", session={"type": "realtime", "max_output_tokens": 20})
        self.automatic("Hello")
        self.finished("incomplete", 20)

    def test_a_cut_reply_that_resumes_after_noise_is_still_incomplete(self):
        from speech_to_speech.pipeline.events import PipelineEvent, SpeechStartedEvent, SpeechStoppedEvent
        from speech_to_speech.pipeline.messages import EndOfResponse

        self.connect("limited")
        self.accept("session.update", "session.updated", session={"type": "realtime", "audio": {"input": {
            "turn_detection": {"type": "server_vad", "min_interruption_words": 2}}}})
        for limit, status in ((20, "incomplete"), (301, "completed")):
            with self.subTest(limit=limit):
                self.accept("response.create", "response.created", response={
                    "input": [self.user("Hello")], "output_modalities": ["audio"], "max_output_tokens": limit})
                for output in self.model.process(self.prompts.get_nowait()):
                    for event in self.processor.process(output):
                        if isinstance(event, PipelineEvent):
                            self.service.dispatch_pipeline_event(self.session, event)
                        elif isinstance(event, EndOfResponse):
                            terminal = event
                        else:
                            self.service.encode_audio_chunk(self.session, bytes(3200), event.response_key)
                # The model is done, but its last sound is not.
                started = self.service.dispatch_pipeline_event(
                    self.session, SpeechStartedEvent(turn_id="noise", interrupt_response=True))
                self.assertEqual([event.response.status for event in started if event.type == "response.done"],
                                 ["cancelled"])
                self.assertFalse(self.service.response.note_interrupting_event(
                    self.session, SpeechStoppedEvent(turn_id="noise", discarded=True)))
                self.assertIsNotNone(self.service.response.resume_suspended(self.session))
                list(self.speaker.process(terminal))
                *_, done = self.service.finish_response(self.session, response_key=terminal.response_key)
                self.assertEqual(done.response.status, status)
                if status == "incomplete":
                    self.assertEqual(done.response.status_details.reason, "max_output_tokens")

    def test_a_reply_waits_for_open_calls_only_right_after_another_result(self):
        from openai.types.realtime import RealtimeConversationItemFunctionCall

        self.connect("remembered")
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Look both up."))
        for call in ("one", "two"):  # As a reply that makes both calls leaves them.
            self.state.runtime_config.chat.add_ordered_function_call(RealtimeConversationItemFunctionCall(
                type="function_call", call_id=call, name="lookup", arguments="{}"))
        self.accept("response.create", "response.created", response={"conversation": "auto"})
        self.unit.cancel_scope.cancel()
        self.service.finish_response(self.session, status="cancelled")
        self.prompts.get_nowait()
        self.accept("conversation.item.create", "conversation.item.created", item={
            "type": "function_call_output", "call_id": "one", "output": "Done."})
        (refused,) = self.send("response.create")
        self.assertEqual(refused.error.type, "function_call_output_pending")
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("And now?"))
        self.accept("response.create", "response.created", response={"output_modalities": ["text"]})
        self.events()
        self.assertIn("Still running: lookup({})", json.dumps(self.posts("/v1/responses")[-1]))

    def test_a_reply_cut_inside_a_tag_is_incomplete(self):
        for link in (False, True):
            self.connect("partial", link=link)
            for modality in ("text", "audio"):
                with self.subTest(link=link, modality=modality):
                    self.accept("response.create", "response.created", response={
                        "input": [self.user("Hello")], "output_modalities": [modality], "max_output_tokens": 20})
                    (item,) = self.finished("incomplete", 20)
                    self.assertEqual((item.content[0].text or item.content[0].transcript).strip(), "Hi")
            # A whole reply must not end inside possible tool markup.
            self.accept("response.create", "response.created", response={
                "input": [self.user("Hello")], "output_modalities": ["text"], "max_output_tokens": 301})
            with self.assertLogs(level="ERROR"):
                *_, done = self.events()
            self.assertEqual(done.response.status, "failed")

    def test_a_session_update_does_not_change_the_limit_of_a_queued_reply(self):
        self.connect("limited")
        for later in (301, "inf", 10):
            with self.subTest(later=later):
                self.accept("session.update", "session.updated", session={"type": "realtime", "max_output_tokens": 20})
                self.accept("response.create", "response.created", response={
                    "input": [self.user("Hello")], "output_modalities": ["text"]})
                self.accept("session.update", "session.updated", session={
                    "type": "realtime", "max_output_tokens": later})
                self.finished("incomplete", 20)

    def test_a_reply_that_fills_the_context_is_incomplete(self):
        self.connect("limited")
        response = {"conversation": "none", "output_modalities": ["text"], "input": [self.user("a")]}
        self.accept("response.create", "response.created", response=response)
        self.finished("completed", None)
        used = len(json.dumps(self.posts("/v1/responses/input_tokens")[-1], ensure_ascii=False, sort_keys=True)) - 1
        for room, status in ((299, "incomplete"), (300, "incomplete"), (301, "completed")):
            with self.subTest(room=room):
                response["input"] = [self.user("a" * (8192 - used - room))]
                self.accept("response.create", "response.created", response=response)
                self.finished(status, None)

    def test_a_cut_call_is_never_proposed(self):
        self.connect("limited")
        tool = {"type": "function", "name": "follow", "parameters": {"type": "object", "properties": {}}}
        for limit, status, proposed in ((20, "incomplete", 0), (301, "completed", 1)):
            self.accept("response.create", "response.created", response={
                "input": [self.user("Follow me")], "tools": [tool], "output_modalities": ["text"],
                "max_output_tokens": limit})
            self.assertEqual(len(self.finished(status, limit)), proposed)

    NOTE = {"type": "function", "name": "follow", "parameters": {
        "type": "object", "properties": {"note": {"type": "string"}}, "additionalProperties": False}}

    def called(self, status, limit):
        """End the queued private reply, whose request must carry `limit`. Only a completed one gives its call,
        and each reports exactly what the server counted for it."""
        events = self.events()
        sent = self.posts("/v1/responses")[-1]
        self.assertIn("json_schema", sent)
        self.assertEqual(sent.get("max_output_tokens"), limit)
        done = events[-1].response
        self.assertEqual(done.status, status)
        calls = [json.loads(event.arguments) for event in events
                 if event.type == "response.function_call_arguments.done"]
        self.assertEqual(calls, [{"note": "a" * 600}] if status == "completed" else [])
        self.assertEqual(sum(item.type == "function_call" for item in done.output), len(calls))
        settings = ("stream", "temperature", "max_output_tokens")
        prompt = {key: value for key, value in sent.items() if key not in settings}
        tokens = len(json.dumps(prompt, ensure_ascii=False, sort_keys=True))
        self.assertEqual((done.usage.input_tokens, done.usage.output_tokens),
                         (tokens, min(600, limit or 8192, 8192 - tokens)))

    def test_a_call_without_counts_reports_none(self):
        self.connect("remembered")
        self.accept("response.create", "response.created", response={
            "input": [self.user("Follow me")], "tools": [self.NOTE], "tool_choice": "required"})
        done = self.events()[-1].response
        self.assertEqual((done.status, done.usage.input_tokens, done.usage.output_tokens), ("failed", 0, 0))

    def test_a_cancel_after_the_counts_keeps_them_out_of_the_next_reply(self):
        self.connect("limited")
        total = self.service.total_usage
        response = {"input": [self.user("Follow me")], "tools": [self.NOTE], "tool_choice": "required",
                    "output_modalities": ["text"]}
        cancelled = []

        def cancel(*_):
            cancelled.extend(self.send("response.cancel"))
            raise ValueError("Incomplete tool decision")

        self.accept("response.create", "response.created", response={**response, "max_output_tokens": 100})
        with patch.object(cuda.voice.actions, "cut_answer", cancel):
            *outputs, end = self.model.process(self.prompts.get_nowait())
        self.assertIsNone(end.error)
        late = [event for output in outputs for item in self.processor.process(output)
                for event in self.service.dispatch_pipeline_event(self.session, item)]
        list(self.speaker.process(end))
        self.assertEqual([event.response.status for event in cancelled if event.type == "response.done"], ["cancelled"])
        self.assertEqual(late, [])
        self.assertEqual(total.output_tokens, 100)
        self.accept("response.create", "response.created", response={**response, "max_output_tokens": 2000})
        self.called("completed", 2000)
        self.assertEqual(total.output_tokens, 700)

    def test_a_function_uses_exactly_the_requested_limit(self):
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        decider.score.return_value = (0.9, 0)
        self.connect("limited", load=Mock(return_value=decider))
        config = self.state.runtime_config
        named = {"type": "function", "name": "follow"}
        for choice, decision in (("required", "disabled"), (named, "disabled"), ("auto", "enabled")):
            for fields in ({"tools": [], "tool_choice": "auto"}, {"decision_model": decision},
                           {"tools": [self.NOTE], "tool_choice": choice}):
                self.accept("session.update", "session.updated", session={"type": "realtime", **fields})
            for limit, sent, status in ((None, 256, "failed"), (100, 100, "failed"), (600, 600, "failed"),
                                        (2000, 2000, "completed"), ("inf", None, "completed")):
                for typed in (True, False):
                    with self.subTest(choice=choice, limit=limit, typed=typed):
                        before = config.chat.copy(deep=True)
                        config.session.max_output_tokens = 300 if typed and limit else limit
                        if typed:
                            self.accept("response.create", "response.created", response={
                                "input": [self.user("Follow me")], "output_modalities": ["text"],
                                **({"max_output_tokens": limit} if limit else {})})
                        else:
                            self.automatic("Follow me")
                        self.called(status, sent)
                        config.chat = before

    def test_a_function_call_needs_room_in_the_context(self):
        self.connect("limited")
        chat = self.state.runtime_config.chat.copy(deep=True)

        def request(size, limit):
            self.state.runtime_config.chat = chat.copy(deep=True)
            return {"input": [self.user("a" * size)], "tools": [self.NOTE], "tool_choice": "required",
                    "output_modalities": ["text"], "max_output_tokens": limit}

        self.accept("response.create", "response.created", response=request(1, 2000))
        self.called("completed", 2000)
        used = len(json.dumps(self.posts("/v1/responses/input_tokens")[-1], ensure_ascii=False, sort_keys=True)) - 1
        # It fitted when a call kept only 256 tokens free.
        self.refuse("response.create", "response", response=request(8192 - used - 1999, 2000))
        self.accept("response.create", "response.created", response=request(8192 - used - 2000, 2000))
        self.called("completed", 2000)
        for room, status in ((256, "failed"), (600, "failed"), (601, "completed")):
            with self.subTest(room=room):
                self.accept("response.create", "response.created", response=request(8192 - used - room, "inf"))
                self.called(status, None)
        self.refuse("response.create", "response", response=request(8192 - used - 255, "inf"))

    def test_a_long_function_call_still_follows_its_schema(self):
        self.connect("limited")
        tool = {**self.NOTE, "parameters": {
            "type": "object", "properties": {"note": {"type": "string", "maxLength": 599}}}}
        self.accept("response.create", "response.created", response={
            "input": [self.user("Follow me")], "tools": [tool], "tool_choice": "required",
            "output_modalities": ["text"], "max_output_tokens": 2000})
        self.called("failed", 2000)

    def test_a_link_function_uses_the_limit_that_was_reserved(self):
        self.connect("limited", link=True)
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "context_budget": {"total_tokens": 4000}})
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Follow me"))
        chat = self.state.runtime_config.chat.copy(deep=True)
        with patch.object(self.model.client, "count_tokens") as count:
            for limit, tokens, sent, status in (
                    (None, 3744, 256, "failed"), (100, 3900, 100, "failed"), (2000, 2000, 2000, "completed"),
                    ("inf", 3400, 600, "failed"), ("inf", 1000, 3000, "completed")):
                with self.subTest(limit=limit, tokens=tokens):
                    count.return_value = tokens
                    self.state.runtime_config.chat = chat.copy(deep=True)
                    self.accept("response.create", "response.created", response={
                        "tools": [self.NOTE], "tool_choice": "required",
                        **({"max_output_tokens": limit} if limit else {})})
                    self.called(status, sent)
            count.return_value = 2001
            self.state.runtime_config.chat = chat.copy(deep=True)
            self.accept("response.create", "response.created", response={
                "tools": [self.NOTE], "tool_choice": "required", "max_output_tokens": 2000})
            self.assertEqual(self.events()[-1].response.status_details.error.type, "input_too_long")

    def test_a_cut_link_answer_is_incomplete(self):
        self.connect("limited", link=True)
        response = {"conversation": "none", "output_modalities": ["text"], "tools": [], "tool_choice": "none",
                    "instructions": "Summarize."}
        used = 0
        for room, limit, status in ((None, 20, "incomplete"), (None, 301, "completed"),
                                    (299, None, "incomplete"), (301, None, "completed")):
            with self.subTest(room=room, limit=limit):
                self.accept("response.create", "response.created", response={
                    **response, "input": [self.user("a" * (8192 - used - room if room else 1))],
                    **({"max_output_tokens": limit} if limit else {})})
                self.finished(status, limit or room)
                used = used or len(json.dumps(self.posts("/v1/responses/input_tokens")[-1],
                                              ensure_ascii=False, sort_keys=True)) - 1

    def heard(self, text, status="completed"):
        """An automatic reply to speech. Return the IDs of the items that the app is told are gone."""
        self.automatic(text)
        events = self.events()
        self.assertEqual(events[-1].response.status, status)
        errors = [(event.error.code, event.error.param) for event in events if event.type == "error"]
        self.assertEqual(errors, [("input_too_long", "response")] if status == "failed" else [])
        return [event.item_id for event in events if event.type == "conversation.item.deleted"]

    def test_a_public_conversation_keeps_every_message_until_the_app_replaces_them(self):
        self.connect("remembered")
        count, requests = self.model.client.count_tokens, len(self.posts("/v1/responses"))
        with patch.object(self.model.client, "count_tokens", side_effect=lambda **body: count(**body) // 4):
            for i in range(61):
                text = "My cat is Miso." if i == 0 else f"words<{i}>"
                self.accept("conversation.item.create", "conversation.item.created", item=self.user(text, f"u{i}"))
                self.accept("response.create", "response.created", response={"output_modalities": ["text"]})
                self.assertEqual(self.events()[-1].response.status, "completed")
                sent = str(self.posts("/v1/responses")[-1]["input"])
                self.assertIn("My cat is Miso.", sent)
                self.assertEqual([int(n) for n in re.findall(r"words<(\d+)>", sent)], list(range(1, i + 1)))
            self.assertEqual(len(self.posts("/v1/responses")), requests + 61)  # None was for a summary.

            # The app summarizes in a request of its own, then replaces the old items.
            chat = self.state.runtime_config.chat
            old = [item.id for item in chat.buffer][:-2]
            self.accept("response.create", "response.created", response=self.ask("Summarize: ..."))
            self.assertEqual(self.events()[-1].response.status, "completed")
            for item in old:
                self.accept("conversation.item.delete", "conversation.item.deleted", item_id=item)
            self.accept("conversation.item.create", "conversation.item.created", item=self.user("Summary: Miso", "s1"))
            self.assertEqual(self.heard("And now?"), [])
            sent = str(self.posts("/v1/responses")[-1]["input"])
            self.assertEqual(re.findall(r"words<\d+>", sent), ["words<60>"])
            self.assertNotIn("My cat", sent)
            self.assertIn("Summary: Miso", sent)

    def test_speech_past_the_context_drops_the_oldest_whole_turns(self):
        from speech_to_speech.LLM.chat import RealtimeConversationItemFunctionCall

        self.connect()
        chat = self.state.runtime_config.chat
        first = cuts = 0
        for i in range(16):
            before = [item.id for item in chat.buffer]
            note = f"note{i}"
            self.accept("conversation.item.create", "conversation.item.created", item=self.user(f"<{note}>", note))
            deleted = self.heard(f"<words{i}>" + "a" * 800)
            sent = str(self.posts("/v1/responses")[-1]["input"])
            kept = [n for n in range(16) if f"<words{n}>" in sent]
            self.assertEqual(kept, list(range(kept[0], i + 1)))
            self.assertEqual([n for n in range(16) if f"<note{n}>" in sent], kept)
            self.assertEqual(deleted, [item for item in before if item not in {item.id for item in chat.buffer}])
            self.assertEqual(bool(deleted), kept[0] != first)
            first, cuts = kept[0], cuts + bool(deleted)
            if i:  # The app acts at once and asks for no reply to the result.
                chat.add_ordered_function_call(RealtimeConversationItemFunctionCall(
                    type="function_call", id=f"f{i}", call_id=f"call{i}", name="lookup", arguments="{}"))
                self.accept("conversation.item.create", "conversation.item.created", item={
                    "type": "function_call_output", "call_id": f"call{i}", "output": "found"})
            calls, results = ([item.call_id for item in chat.buffer if item.type == kind]
                              for kind in ("function_call", "function_call_output"))
            self.assertEqual(calls, results)
        self.assertGreater(cuts, 1)

        # Speech that cannot fit even alone fails and removes nothing. The next small one is answered.
        before = list(chat.buffer)
        self.assertEqual(self.heard("b" * 9000, "failed"), [])
        self.assertEqual(chat.buffer[:-1], before)
        self.assertTrue(self.heard("c" * 4000))
        self.assertNotIn("bbb", str(self.posts("/v1/responses")[-1]))

        # An app can turn this off.
        self.accept("session.update", "session.updated", session={"type": "realtime", "truncation": "disabled"})
        before = list(chat.buffer)
        self.assertEqual(self.heard("d" * 4500, "failed"), [])
        self.assertEqual(chat.buffer[:-1], before)
        self.accept("session.update", "session.updated", session={"type": "realtime", "truncation": None})
        self.assertTrue(self.heard("Hello"))

    def test_automatic_boundaries_and_same_connection_recovery(self):
        self.connect()
        self.accept("session.update", "session.updated", session={"type": "realtime", "truncation": "disabled"})
        for context, failed in ((357, False), (356, False), (355, True), (357, False)):
            with self.subTest(context=context):
                self.automatic("Hello")
                with patch.object(self.model.client, "count_tokens", return_value=100) as count, \
                     patch.object(self.model.client, "context_tokens", return_value=context):
                    events = self.events()
                count.assert_called_once()
                done = next(event for event in events if event.type == "response.done")
                self.assertEqual(done.response.status, "failed" if failed else "completed")
                errors = [event for event in events if event.type == "error"]
                if failed:
                    error, = errors
                    self.assertEqual((error.error.type, error.error.code, error.error.param),
                                     ("response_failed", "input_too_long", "response"))
                    self.assertEqual(done.response.output, [])
                    self.assertEqual(sum(event.type == "response.created" for event in events), 1)
                else:
                    self.assertEqual(errors, [])
                self.assertFalse(self.state.pending_response_keys)
        self.assertIn("Hello", json.dumps(self.state.runtime_config.chat.to_responses_api_chat()))

    def test_automatic_uses_enqueued_settings_and_counts_the_generated_body(self):
        self.connect(instructions="Original rules")
        self.automatic("Hello 字")
        self.state.runtime_config.session.instructions = "Changed rules"
        before = len(self.posts("/v1/responses/input_tokens"))
        events = self.events()
        self.assertEqual(events[-1].response.status, "completed")
        count = self.posts("/v1/responses/input_tokens")[before]
        generation = self.posts("/v1/responses")[-1]
        self.assertEqual(count, {key: value for key, value in generation.items()
                                 if key not in ("stream", "temperature", "max_output_tokens")})
        self.assertIn("Original rules", json.dumps(count))
        self.assertNotIn("Changed rules", json.dumps(count))

    def test_automatic_decision_counts_only_selected_policy(self):
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        self.connect("action", load=Mock(return_value=decider))
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "decision_model": "enabled"})
        tool = {"type": "function", "name": "follow", "description": "Follow",
                "parameters": {"type": "object", "properties": {}, "additionalProperties": False}}
        self.accept("session.update", "session.updated", session={"type": "realtime", "tools": [tool]})
        for probability in (0.1, 0.9):
            with self.subTest(probability=probability):
                decider.score.return_value = (probability, 0)
                decider.score.reset_mock()
                self.automatic("Follow me")
                counts = len(self.posts("/v1/responses/input_tokens"))
                events = self.events()
                self.assertEqual(events[-1].response.status, "completed")
                decider.score.assert_called_once()
                self.assertEqual(len(self.posts("/v1/responses/input_tokens")), counts + 1)
                count = self.posts("/v1/responses/input_tokens")[-1]
                sent = self.posts("/v1/responses")[-1]
                self.assertEqual(count, {key: value for key, value in sent.items()
                                         if key not in ("stream", "temperature", "max_output_tokens")})
                self.assertEqual("json_schema" in count, probability > 0.5)

    def test_automatic_count_failure_is_not_an_overflow(self):
        self.connect()
        self.automatic("Hello")
        with patch.object(self.model.client, "count_tokens", side_effect=RuntimeError("PRIVATE")):
            events = self.events()
        error, = [event for event in events if event.type == "error"]
        self.assertNotEqual(error.error.code, "input_too_long")
        self.assertNotIn("PRIVATE", error.error.message)
        self.assertEqual(events[-1].response.status, "failed")
        self.assertEqual(events[-1].response.output, [])

    def test_automatic_revision_during_count_discards_old_terminal(self):
        from concurrent.futures import ThreadPoolExecutor
        from threading import Event
        from speech_to_speech.pipeline.events import SpeechStartedEvent, TranscriptionCompletedEvent
        from speech_to_speech.pipeline.messages import EndOfResponse
        from speech_to_speech.pipeline.speculative_turns import SpeculativeTurnTracker

        tracker = SpeculativeTurnTracker()
        self.connect(tracker=tracker)
        turn, revision = tracker.start_turn()
        self.service.dispatch_pipeline_event(self.session, SpeechStartedEvent(turn_id=turn, turn_revision=revision))
        self.service.dispatch_pipeline_event(self.session, TranscriptionCompletedEvent(
            transcript="First", turn_id=turn, turn_revision=revision))
        request = self.prompts.get_nowait()
        entered, release = Event(), Event()

        def count(**body):
            entered.set()
            if not release.wait(5):
                raise AssertionError("count timed out")
            return 100

        with patch.object(self.model.client, "count_tokens", side_effect=count), \
             patch.object(self.model.client, "context_tokens", return_value=1), \
             ThreadPoolExecutor(max_workers=1) as pool:
            future = pool.submit(lambda: list(self.model.process(request)))
            try:
                self.assertTrue(entered.wait(3))
                tracker.segment_finalized(100)
                reopened, newer, is_reopen = tracker.speech_started(101)
                self.assertEqual((reopened, is_reopen), (turn, True))
                self.service.dispatch_pipeline_event(self.session, SpeechStartedEvent(
                    turn_id=turn, turn_revision=newer, reopened=True))
                self.service.dispatch_pipeline_event(self.session, TranscriptionCompletedEvent(
                    transcript="Corrected", turn_id=turn, turn_revision=newer))
            finally:
                release.set()
            outputs = future.result(timeout=5)
        self.assertEqual(len(outputs), 1)
        terminal, = list(self.processor.process(outputs[0]))
        self.assertIsInstance(terminal, EndOfResponse)
        self.assertTrue(terminal.cleanup_only)
        list(self.speaker.process(terminal))
        self.service.close_response_key(self.session, terminal.response_key)
        events = self.events()
        self.assertEqual(events[-1].response.status, "completed")
        history = json.dumps(self.state.runtime_config.chat.to_responses_api_chat())
        self.assertIn("Corrected", history)
        self.assertNotIn("First", history)

    def test_automatic_cancel_during_count_discards_late_error(self):
        from concurrent.futures import ThreadPoolExecutor
        from queue import Queue
        from threading import Event
        from unittest.mock import Mock
        from speech_to_speech.api.openai_realtime.websocket_router import _generation_is_discardable
        from speech_to_speech.pipeline.events import PipelineEvent
        from speech_to_speech.pipeline.messages import EndOfResponse

        self.connect()
        self.unit.output_queue, self.unit.text_output_queue = Queue(), Queue()
        self.unit.response_playing = Event()
        self.wire.discard_pending_audio = Mock(return_value=0)
        self.automatic("Hello")
        request = self.prompts.get_nowait()
        entered, release = Event(), Event()

        def count(**body):
            entered.set()
            if not release.wait(5):
                raise AssertionError("count timed out")
            raise RuntimeError("PRIVATE late error")

        with patch.object(self.model.client, "count_tokens", side_effect=count), \
             ThreadPoolExecutor(max_workers=1) as pool:
            future = pool.submit(lambda: list(self.model.process(request)))
            try:
                self.assertTrue(entered.wait(3))
                self.send("response.cancel")
            finally:
                release.set()
            outputs = future.result(timeout=5)
        self.assertEqual(len(outputs), 1)
        processed = list(self.processor.process(outputs[0]))
        for event in processed:
            if isinstance(event, PipelineEvent):
                self.assertTrue(_generation_is_discardable(self.unit, event.cancel_generation))
        terminal = next(event for event in processed if isinstance(event, EndOfResponse))
        list(self.speaker.process(terminal))
        self.unit.cancel_scope.response_done(terminal.cancel_generation)
        self.automatic("Try again")
        self.assertEqual(self.events()[-1].response.status, "completed")

    def test_automatic_cancel_during_score_skips_count_and_recovers(self):
        import time
        from concurrent.futures import ThreadPoolExecutor
        from queue import Queue
        from threading import Event
        from unittest.mock import Mock
        from speech_to_speech.pipeline.messages import EndOfResponse

        decider = Mock(threshold=0.5)
        self.connect(load=Mock(return_value=decider))
        self.unit.output_queue, self.unit.text_output_queue = Queue(), Queue()
        self.unit.response_playing = Event()
        self.wire.discard_pending_audio = Mock(return_value=0)
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "decision_model": "enabled"})
        tool = {"type": "function", "name": "follow", "parameters": {"type": "object", "properties": {}}}
        self.accept("session.update", "session.updated", session={"type": "realtime", "tools": [tool]})
        self.automatic("Follow")
        request = self.prompts.get_nowait()
        entered, stopped = Event(), Event()

        def score(*args):
            cancelled = args[-1]
            self.assertFalse(cancelled())
            entered.set()
            for _ in range(60):
                if cancelled():
                    stopped.set()
                    raise RuntimeError("Decision cancelled")
                time.sleep(0.05)

        with patch.object(decider, "score", side_effect=score), \
             patch.object(self.model.client, "count_tokens") as count, \
             ThreadPoolExecutor(max_workers=1) as pool:
            future = pool.submit(lambda: list(self.model.process(request)))
            self.assertTrue(entered.wait(3))
            self.send("response.cancel")
            outputs = future.result(timeout=5)
            self.assertTrue(stopped.is_set())
            count.assert_not_called()
        terminal = next(event for event in self.processor.process(outputs[-1]) if isinstance(event, EndOfResponse))
        list(self.speaker.process(terminal))
        self.unit.cancel_scope.response_done(terminal.cancel_generation)
        decider.score.return_value = (0.1, 0)
        self.automatic("Hello")
        self.assertEqual(self.events()[-1].response.status, "completed")

    def test_automatic_reserves_for_native_and_required_choices(self):
        self.connect("action")
        tool = {"type": "function", "name": "follow", "parameters": {
            "type": "object", "properties": {}, "additionalProperties": False}}
        self.accept("session.update", "session.updated", session={"type": "realtime", "tools": [tool]})
        session = self.state.runtime_config.session
        for choice, requested, reserve in (("auto", 64, 64), ("auto", 1024, 1024),
                                           ("auto", None, 256), ("required", 64, 64),
                                           ("required", 1024, 1024), ("required", None, 256),
                                           ("required", "inf", 256)):
            with self.subTest(choice=choice, requested=requested):
                session.tool_choice = choice
                session.max_output_tokens = requested
                self.automatic("Hello")
                with patch.object(self.model.client, "count_tokens", return_value=100), \
                     patch.object(self.model.client, "context_tokens", return_value=99 + reserve):
                    events = self.events()
                error, = [event for event in events if event.type == "error"]
                self.assertEqual(error.error.code, "input_too_long")
                self.assertIn(f"plus {reserve} for the reply", error.error.message)
                self.assertEqual(events[-1].response.output, [])

    def test_bare_explicit_create_after_speech_is_not_recounted(self):
        self.connect()
        self.automatic("Hello")
        self.assertEqual(self.events()[-1].response.status, "completed")
        self.accept("response.create", "response.created")
        before = len(self.posts("/v1/responses/input_tokens"))
        self.assertEqual(self.events()[-1].response.status, "completed")
        self.assertEqual(len(self.posts("/v1/responses/input_tokens")), before)

    @staticmethod
    def user(text, item_id=None):
        item = {"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}
        return {**item, "id": item_id} if item_id else item

    def test_each_event_is_refused_before_it_changes_the_session(self):
        self.connect()
        config = self.state.runtime_config
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Hello", "u1"))
        before = config.session.model_dump(), config.chat.to_responses_api_chat()
        long = "a" * 10000
        tool = {"type": "function", "name": "lookup", "description": long,
                "parameters": {"type": "object", "properties": {}}}
        cases = (
            ("session.update", "session", {"session": {"type": "realtime", "instructions": long}}),
            ("session.update", "session", {"session": {"type": "realtime", "tools": [tool]}}),
            ("conversation.item.create", "item", {"item": self.user(long)}),
            ("response.create", "response", {"response": {"input": [self.user(long)]}}),
            ("response.create", "response", {"response": {"instructions": long}}),
            ("response.create", "response", {"response": {"conversation": "none", "input": [self.user(long)],
                                                          "output_modalities": ["text"]}}),
            ("response.create", "response", {"response": {"tools": [tool], "tool_choice": "required"}}),
        )
        for case, (kind, param, fields) in enumerate(cases):
            with self.subTest(case=case, kind=kind):
                self.refuse(kind, param, **fields)
                self.assertEqual((config.session.model_dump(), config.chat.to_responses_api_chat()), before)
                self.assertTrue(self.prompts.empty())
                self.assertFalse(self.state.in_response or self.state.response_pending)
        self.assertEqual(len(self.posts("/v1/responses/input_tokens")), 8)
        self.assertEqual(len(self.posts("/v1/responses")), 1)  # The warm-up only: no reply or call started.
        # The same connection accepts smaller events and replies with the earlier item intact.
        self.accept("session.update", "session.updated", session={"type": "realtime", "instructions": "Be brief."})
        self.accept("response.create", "response.created", response={"output_modalities": ["text"]})
        self.reply()
        sent = json.dumps(self.posts("/v1/responses")[-1]["input"])
        self.assertIn("Hello", sent)
        self.assertIn("Be brief.", sent)

    def test_small_events_are_refused_when_the_history_fills_the_context(self):
        self.connect()
        part = "b" * 3000  # About 3 KB on the socket, far below the 64 KiB event limit.
        for _ in range(2):
            self.accept("conversation.item.create", "conversation.item.created", item=self.user(part))
        self.refuse("conversation.item.create", "item", item=self.user(part))
        self.refuse("response.create", "response", response={"max_output_tokens": 4000, "output_modalities": ["text"]})  # The reply counts too.
        self.accept("response.create", "response.created", response={"max_output_tokens": 100, "output_modalities": ["text"]})
        # While that reply runs, a new item waits for it and still counts toward the next request.
        self.accept("conversation.item.create", None, item=self.user("c" * 1000))
        self.refuse("conversation.item.create", "item", item=self.user("d" * 1500))
        self.assertEqual(len(self.state.deferred_items), 1)
        self.reply()
        self.assertEqual(self.state.deferred_items, [])
        history = json.dumps(self.state.runtime_config.chat.to_responses_api_chat())
        self.assertIn("c" * 1000, history)
        self.assertNotIn("d" * 1500, history)

    def test_settings_that_shape_no_request_apply_when_the_history_is_over_budget(self):
        from openai.types.realtime import ConversationItemCreateEvent
        from speech_to_speech.LLM.chat import add_supported_item

        self.connect()
        # Speech turns skip the check, so the history can already overflow.
        item = ConversationItemCreateEvent.model_validate(
            {"type": "conversation.item.create", "item": self.user("a" * 9000, "s1")}).item
        add_supported_item(self.state.runtime_config.chat, item)
        self.refuse("session.update", "session", session={"type": "realtime", "instructions": "Be brief."})
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "audio": {"input": {"turn_detection": None}}})
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "audio": {"output": {"format": {"type": "audio/pcm", "rate": 24000}}}})
        self.assertEqual(self.state.runtime_config.session.audio.output.format.rate, 24000)
        self.assertEqual(self.state.runtime_config.session.instructions, None)
        self.accept("conversation.item.delete", "conversation.item.deleted", item_id="s1")

    def keep_heard_words(self):
        """Install what finds the heard words, as the runner does, until the test ends."""
        from speech_to_speech.api.openai_realtime.handlers import response

        for owner, *names in ((response, "_split_transcript", "_log_heard"),
                              (response.ResponseHandler, "_record_audio_text", "retain_audio", "_samples_per_char")):
            for name in names:
                self.enterContext(patch.object(owner, name, getattr(owner, name)))
        cuda.voice.keep_heard_wide_text()

    def test_a_stopped_reply_ends_in_history_where_it_was_heard(self):
        from speech_to_speech.api.openai_realtime import websocket_router
        from speech_to_speech.api.openai_realtime.handlers import response
        from speech_to_speech.pipeline.events import PipelineEvent
        from speech_to_speech.pipeline.messages import EndOfResponse

        self.keep_heard_words()
        speech = bytes(2 * 2 * response.PIPELINE_SAMPLE_RATE)  # Two seconds. Another test can change the rate.
        self.enterContext(patch.object(websocket_router, "_dispatch_client_event", cuda.voice.trust_heard_position(
            websocket_router._dispatch_client_event)))
        for link in (False, True):
            with self.subTest(link=link):
                self.connect("remembered", link=link)
                self.link_items("words one two three four five six seven eight nine")
                self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
                for output in self.model.process(self.prompts.get_nowait()):
                    for event in self.processor.process(output):
                        if isinstance(event, PipelineEvent):
                            self.service.dispatch_pipeline_event(self.session, event)
                        elif isinstance(event, EndOfResponse):
                            list(self.speaker.process(event))
                        else:
                            self.service.encode_audio_chunk(self.session, speech, event.response_key)
                self.service.finish_response(self.session)
                chat = self.state.runtime_config.chat
                *_, said = chat.copy().buffer
                self.assertEqual(said.content[0].text, "reply one two three four five six seven eight nine")
                before = chat.to_responses_api_chat()
                self.accept("conversation.item.truncate", None, item_id="unknown", content_index=0, audio_end_ms=0)
                self.assertEqual(chat.to_responses_api_chat(), before)
                with self.assertLogs(level="DEBUG") as logs:
                    self.accept("conversation.item.truncate", None, item_id=said.id, content_index=0,
                                audio_end_ms=1000)
                self.assertIn("kept in history", "\n".join(logs.output))
                self.assertNotIn("one two", "\n".join(logs.output))
                self.link_items("Go on.")
                self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
                self.prompted()
                answer, = (item for item in self.replies()[-1]["input"] if item["role"] == "assistant")
                self.assertEqual(answer["content"][0]["text"], "reply one two three four")

    def note_stops(self):
        """Install what adds the note, as the runner does, until the test ends."""
        from speech_to_speech.LLM import chat

        for owner, name in ((chat, "_append_user_message"), (chat, "_append_user_input"),
                            (chat.Chat, "_model_history_locked"), (chat.Chat, "copy")):
            self.enterContext(patch.object(owner, name, getattr(owner, name)))
        cuda.voice.preserve_qwen_user_turns()
        cuda.voice.note_stopped_requests()

    def noticing_stops(self, link=False):
        """The sessions that connect in this context notice when their client stops a reply."""
        from speech_to_speech.api.openai_realtime import websocket_router

        return patch.object(websocket_router, "_dispatch_client_event", cuda.voice.trust_heard_position(
            cuda.voice.notice_stops(websocket_router._dispatch_client_event, link=link)))

    def ends_turns(self, silence):
        self.accept("session.update", "session.updated", session={"type": "realtime", "audio": {"input": {
            "turn_detection": {"type": "server_vad", "silence_duration_ms": silence}}}})

    def start_speech(self, turn):
        """The user starts to speak. The send loop then cancels the reply."""
        from speech_to_speech.pipeline.events import SpeechStartedEvent

        events = self.service.dispatch_pipeline_event(self.session, SpeechStartedEvent(turn_id=turn, turn_revision=0))
        self.unit.cancel_scope.cancel()
        return events

    def end_speech(self, turn, text):
        from speech_to_speech.pipeline.events import SpeechStoppedEvent, TranscriptionCompletedEvent

        for event in (SpeechStoppedEvent(turn_id=turn, turn_revision=0),
                      TranscriptionCompletedEvent(transcript=text, turn_id=turn, turn_revision=0)):
            self.service.dispatch_pipeline_event(self.session, event)

    def speak_reply(self, stop=False):
        """Send two seconds of the queued reply to the client, which can stop it then. Return the ID of its item."""
        from speech_to_speech.api.openai_realtime.handlers import response
        from speech_to_speech.pipeline.events import PipelineEvent
        from speech_to_speech.pipeline.messages import EndOfResponse

        for output in self.model.process(self.prompts.get_nowait()):
            for event in self.processor.process(output):
                if isinstance(event, PipelineEvent):
                    self.service.dispatch_pipeline_event(self.session, event)
                elif isinstance(event, EndOfResponse):
                    list(self.speaker.process(event))
                else:
                    self.service.encode_audio_chunk(
                        self.session, bytes(4 * response.PIPELINE_SAMPLE_RATE), event.response_key)
                    if stop:
                        self.send("response.cancel")
                        stop = False
        self.service.finish_response(self.session)
        return list(self.state.assistant_audio_segments)[-1]

    def asked_next(self, *messages):
        """Ask for a reply to these messages. Return the text of every message that the model got."""
        self.link_items(*messages)
        self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
        return self.got()

    def got(self):
        self.prompted()
        return [part["text"] for item in self.replies()[-1]["input"][1:] for part in item.get("content") or ()]

    def test_the_model_is_told_which_request_the_user_stopped(self):
        note, plain = cuda.voice.STOPPED_NOTE, {"tools": [], "tool_choice": "none"}
        self.end_input_on_request()
        self.note_stops()

        def speech():
            return self.start_speech("t2")

        def marked():
            return self.send("response.cancel", event_id=cuda.voice.STOPPED)

        def cancel():
            return self.send("response.cancel")

        cases = [
            # Link, how the request came, what ended the reply, whether the user stopped it.
            (False, "typed", cancel, True), (False, "typed", marked, True), (False, "typed", speech, False),
            (True, "typed", cancel, False), (True, "typed", marked, True),
            # After a pause that server VAD took for the end of the turn, a cancel can mean that the user goes on.
            (False, 500, cancel, False), (False, 500, speech, False), (False, 500, marked, True),
            # A released key ends the request, so the next hold stops it.
            (False, 30_000, cancel, True), (False, 30_000, speech, True), (False, 30_000, marked, True)]
        for link, asked, stop, stopped in cases:
            with self.subTest(link=link, asked=asked, stop=stop.__name__), self.noticing_stops(link):
                self.connect("remembered", link=link, instructions="You are Mara.")
                if asked == "typed":
                    self.link_items("Open the gate.")
                    self.accept("response.create", "response.created", response=plain)
                else:
                    self.ends_turns(asked)
                    self.start_speech("t1")
                    self.end_speech("t1", "Open the gate.")
                events = [event.model_dump_json() for event in stop()]
                if not self.prompts.empty():
                    for end in self.model.process(self.prompts.get_nowait()):
                        list(self.speaker.process(end))
                self.assertNotIn("The user stopped", "".join(events))
                if stop is speech:
                    self.end_speech("t2", "Follow me.")
                    sent = self.got()
                else:
                    sent = self.asked_next("Follow me.")
                # Without a stop, the two still reach the model as one message.
                self.assertEqual(sent, ["Open the gate.", note, "Follow me."] if stopped
                                 else ["Open the gate.\nFollow me."])

    def test_a_request_that_was_answered_or_heard_gets_no_note(self):
        note, plain = cuda.voice.STOPPED_NOTE, {"tools": [], "tool_choice": "none"}
        self.keep_heard_words()
        self.note_stops()
        self.enterContext(self.noticing_stops())

        def begin():
            self.connect("remembered", instructions="You are Mara.")
            self.ends_turns(30_000)
            self.link_items("Open the gate.")
            self.accept("response.create", "response.created", response=plain)

        # Audio was sent, before a cancel or whole. Only 0 ms says that nobody heard it.
        for stop in (True, False):
            for played, stopped in ((0, True), (1, False), (1000, False)):
                with self.subTest(stop=stop, played=played):
                    begin()
                    item = self.speak_reply(stop)
                    self.accept("conversation.item.truncate", None, item_id=item, content_index=0, audio_end_ms=played)
                    sent = self.asked_next("Follow me.")
                    self.assertEqual(note in sent, stopped, sent)
        with self.subTest("an action"):
            begin()
            self.send("response.cancel")
            self.link_items({"type": "function_call", "call_id": "c1", "name": "open", "arguments": "{}"},
                            {"type": "function_call_output", "call_id": "c1", "output": "Done."})
            self.assertNotIn(note, self.asked_next("Follow me."))
        with self.subTest("a complete reply to a typed request, with pauses that end turns"):
            begin()
            self.ends_turns(500)
            item = self.speak_reply()
            self.accept("conversation.item.truncate", None, item_id=item, content_index=0, audio_end_ms=0)
            self.assertIn(note, self.asked_next("Follow me."))
        # Before the client reports a position, the runner can already have taken the older reply for unheard.
        for played, removed in ((1, False), (1500, False), (1500, True)):
            with self.subTest("an older reply still played", played=played, removed=removed):
                begin()
                item = self.speak_reply()
                if removed:
                    self.service.response._truncate_audio_item(self.session, item, 0, "estimate")
                self.link_items("Tell a story.")
                self.accept("response.create", "response.created", response=plain)
                self.send("response.cancel")
                self.accept("conversation.item.truncate", None, item_id=item, content_index=0, audio_end_ms=played)
                sent = self.asked_next("Follow me.")
                self.assertEqual(sent[-2:], [note, "Follow me."])
                self.assertTrue(sent[-3].endswith("Tell a story."), sent)
        with self.subTest("a written reply that was read"):
            self.connect("remembered", instructions="You are Mara.")
            self.link_items("Open the gate.")
            self.accept("response.create", "response.created", response={**plain, "output_modalities": ["text"]})
            self.state.pending_text_outputs.append("Fine.")
            self.assertIsNone(cuda.voice._running_request(self.state))
            self.state.pending_text_outputs.clear()
            self.assertIsNotNone(cuda.voice._running_request(self.state))

    def test_each_stopped_request_keeps_one_note(self):
        note, plain = cuda.voice.STOPPED_NOTE, {"tools": [], "tool_choice": "none"}
        self.note_stops()
        self.enterContext(self.noticing_stops())
        self.connect("remembered", instructions="You are Mara.")
        chat = self.state.runtime_config.chat

        def stop(*items):
            self.link_items(*items)
            self.accept("response.create", "response.created", response=plain)
            self.send("response.cancel")
            self.send("response.cancel")  # Nothing runs any more.

        stop("Open the gate.")
        self.assertNotIn(note, str(chat.to_responses_api_chat()))
        stop()  # The same request again.
        state = f"{self.STATE} The gate is shut."
        stop(state, "Close the gate.")
        both = ["Open the gate.", note, state, "Close the gate.", note, "Follow me."]
        self.assertEqual(self.asked_next("Follow me."), both)
        # Later prompts start with this one, and both forms of the history agree.
        self.assertEqual(self.asked_next("And now?")[:len(both)], both)
        self.assertEqual([message["content"] for message in chat.to_transformers_chat()][:len(both)], both)
        # The history has the user's own words only.
        self.assertNotIn(note, str(chat.copy().buffer))
        # A note goes with its request.
        self.accept("conversation.item.delete", "conversation.item.deleted", item_id="i1")
        self.assertEqual(self.asked_next("Go on.")[:4], both[2:])
        # A request that is asked again is cancelled only if the user stops that reply too.
        stop("Where is Tom?")
        self.accept("response.create", "response.created", response=plain)
        self.start_speech("t1")
        for end in self.model.process(self.prompts.get_nowait()):
            list(self.speaker.process(end))
        self.end_speech("t1", "Or Ann?")
        self.assertEqual(self.got()[-1], "Where is Tom?\nOr Ann?")

    def test_the_result_of_an_earlier_call_does_not_answer_a_stopped_request(self):
        from speech_to_speech.LLM.chat import RealtimeConversationItemFunctionCall

        note, plain = cuda.voice.STOPPED_NOTE, {"tools": [], "tool_choice": "none"}
        self.note_stops()
        self.enterContext(self.noticing_stops())

        def call(call_id):
            return {"type": "function_call", "call_id": call_id, "name": "look", "arguments": "{}"}

        def called(call_id):
            """The runner's own call, which the history has at once."""
            self.state.runtime_config.chat.add_ordered_function_call(
                RealtimeConversationItemFunctionCall(**call(call_id)))

        for own in (False, True):
            for acted in (False, True):
                with self.subTest(own=own, acted=acted):
                    self.connect("remembered", instructions="You are Mara.")
                    self.link_items("Weather?")
                    called("c1") if own else self.link_items(call("c1"))
                    self.link_items("Open the gate.")
                    self.accept("response.create", "response.created", response=plain)
                    if acted:
                        called("c2")
                    self.send("response.cancel")
                    for call_id in ("c1", "c2")[:1 + acted]:
                        self.link_items({"type": "function_call_output", "call_id": call_id, "output": "Rain."})
                    # The reply to the result, and the next one after it.
                    for sent in (self.asked_next(), self.asked_next("Follow me.")):
                        self.assertEqual(note in sent, not acted, sent)

    def test_an_empty_chat_still_counts_instructions_and_tools(self):
        self.connect()
        config = self.state.runtime_config
        self.assertEqual(config.chat.to_responses_api_chat(), [])
        before = config.session.model_dump()
        tool = {"type": "function", "name": "lookup", "description": "a" * 10000,
                "parameters": {"type": "object", "properties": {}}}
        self.refuse("session.update", "session", session={"type": "realtime", "tools": [tool]})
        self.assertEqual(config.session.model_dump(), before)

    def test_an_oversized_first_update_leaves_the_session_usable(self):
        self.connect(instructions=cuda.voice.PROMPT)
        config = self.state.runtime_config
        before = config.session.model_dump()
        long = "a" * 10000
        tool = {"type": "function", "name": "lookup", "description": long,
                "parameters": {"type": "object", "properties": {}}}
        for change in ({"instructions": long}, {"tools": [tool]}, {"tools": [tool], "tool_choice": "required"}):
            with self.subTest(change=list(change)):
                self.refuse("session.update", "session", session={"type": "realtime", **change})
                self.assertEqual(config.session.model_dump(), before)
        # A small message still gets a reply. The blank message was only counted.
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Hi"))
        self.accept("response.create", "response.created", response={"output_modalities": ["text"]})
        self.reply()
        system, message = self.posts("/v1/responses")[-1]["input"]
        self.assertIn(cuda.voice.PROMPT, system["content"][0]["text"])
        self.assertEqual(message["content"][0]["text"], "Hi")

    def test_updates_before_the_first_message_are_counted(self):
        self.connect(instructions=cuda.voice.PROMPT)
        tool = {"type": "function", "name": "lookup", "description": "Find a word.",
                "parameters": {"type": "object", "properties": {}}}
        with self.assertNoLogs(level="WARNING"):  # A failed count would apply them with a warning.
            for change in ({"instructions": "Be brief."}, {"tools": [tool]}, {"tool_choice": "required"}):
                self.accept("session.update", "session.updated", session={"type": "realtime", **change})
        self.assertEqual(len(self.posts("/v1/responses/input_tokens")), 3)
        self.assertEqual(self.state.runtime_config.chat.to_responses_api_chat(), [])

    def test_a_history_without_a_user_message_is_counted(self):
        self.connect(instructions=cuda.voice.PROMPT)
        with self.assertNoLogs(level="WARNING"):
            for item in ({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Hello"}]},
                         {"type": "function_call", "id": "fc1", "call_id": "call1", "name": "lookup", "arguments": "{}"},
                         {"type": "function_call_output", "id": "fo1", "call_id": "call1", "output": "Done."}):
                self.accept("conversation.item.create", "conversation.item.created", item=item)
            self.refuse("session.update", "session", session={"type": "realtime", "instructions": "a" * 10000})
            # This reply gets the call and its result as user messages, so the count adds no blank one.
            self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
        count = self.posts("/v1/responses/input_tokens")[-1]
        self.reply()
        self.assertEqual(count["input"], self.posts("/v1/responses")[-1]["input"])

    def test_a_system_message_after_some_turns_reaches_the_model(self):
        note = {"type": "message", "role": "system", "content": [{"type": "input_text", "text": "The bridge is shut."}]}
        for link in (False, True):
            self.connect("remembered", link=link, instructions="Guide the user.")
            def ask(text):
                self.accept("conversation.item.create", "conversation.item.created", item=self.user(text))
                self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
                self.prompted()  # The model gets the request that was counted.
                return self.replies()[-1]["input"]

            ask("Hello")
            self.accept("conversation.item.create", "conversation.item.created", item=note)
            with self.subTest(link=link):
                *_, marked, last = ask("Can I cross?")
                self.assertEqual((marked, last), (
                    self.user("[System message]\nThe bridge is shut.\n[/System message]"), self.user("Can I cross?")))

    def test_each_sentence_is_spoken_on_its_own_and_before_a_call(self):
        from speech_to_speech.LLM import base_openai_compatible_language_model as llm, utils
        from speech_to_speech.pipeline.messages import EndOfResponse, LLMResponseChunk

        self.enterContext(patch.object(utils, "sent_tokenize_preserving_markdown_code", str))
        self.enterContext(patch.object(llm, "sent_tokenize_preserving_markdown_code", None))
        with self.assertRaisesRegex(RuntimeError, "sentence splitter changed"):
            cuda.voice.speak_by_sentence()
        llm.sent_tokenize_preserving_markdown_code = str
        cuda.voice.speak_by_sentence()
        self.connect("sentences")
        self.model.stream_batch_sentences = 1
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Look it up."))
        tool = {"type": "function", "name": "lookup", "parameters": {"type": "object", "properties": {}}}
        self.accept("response.create", "response.created", response={"output_modalities": ["audio"], "tools": [tool]})
        said = []
        for output in self.model.process(self.prompts.get_nowait()):
            if isinstance(output, EndOfResponse):
                self.assertIsNone(output.error)
                list(self.speaker.process(output))
            elif isinstance(output, LLMResponseChunk):
                said += [tool.name for tool in output.tools] or [output.text]
        self.assertEqual(said, ["Sure. I will look.", "Dr. Li has it!", "One", "lookup"])

    def test_a_failed_reply_sends_an_error_and_no_text(self):
        from speech_to_speech.LLM import base_openai_compatible_language_model as llm

        self.enterContext(patch.object(llm, "PROVIDER_FAILURE_FALLBACK", llm.PROVIDER_FAILURE_FALLBACK))
        cuda.voice.drop_failure_text()
        self.connect()
        for mode in ("text", "audio"):
            with self.subTest(mode=mode):
                self.accept("conversation.item.create", "conversation.item.created", item=self.user("fail reply", "u1"))
                self.accept("response.create", "response.created", response={"output_modalities": [mode]})
                events = self.events()
                self.assertEqual([event.type for event in events], ["error", "response.done"])
                self.assertEqual(events[0].error.type, "response_failed")
                self.assertEqual((events[1].response.status, events[1].response.output), ("failed", []))
                # The fake server fails every request that still contains these words.
                self.accept("conversation.item.delete", "conversation.item.deleted", item_id="u1")
        # The same connection answers the next message.
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Hello"))
        self.accept("response.create", "response.created", response={"output_modalities": ["text"]})
        *_, done = self.events()
        self.assertEqual((done.response.status, done.response.output[0].content[0].text), ("completed", "Hi"))

    def test_the_assistant_can_speak_first(self):
        self.connect(instructions=cuda.voice.PROMPT)
        chat, blank = self.state.runtime_config.chat, self.user("")
        hello = {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Hello"}]}
        # On one connection: a new session, then only an assistant message, then a real user message.
        for item, added in ((None, [blank]), (hello, [blank]), (self.user("Hi"), [])):
            with self.subTest(item=item):
                if item:
                    self.accept("conversation.item.create", "conversation.item.created", item=item)
                history = chat.to_responses_api_chat()
                self.accept("response.create", "response.created",
                            response={"instructions": "Greet the player.", "output_modalities": ["text"]})
                events = self.events()
                # The app sees only the reply. The blank message is in the prompt, not in the history.
                self.assertEqual({event.type.split(".")[0] for event in events}, {"response"})
                self.assertEqual(events[-1].response.status, "completed")
                system, *sent = self.posts("/v1/responses")[-1]["input"]
                self.assertIn("Greet the player.", system["content"][0]["text"])
                self.assertEqual(sent, history + added)
                self.assertEqual(chat.to_responses_api_chat(), history)

    def test_a_reply_right_after_a_reply_is_a_new_one(self):
        from unittest.mock import Mock

        follow = {"type": "function", "name": "follow", "parameters": {
            "type": "object", "properties": {}, "additionalProperties": False}}
        text = {"output_modalities": ["text"]}
        replies = (
            ({"tool_choice": "none"}, False), ({"tool_choice": "auto"}, False),
            ({"conversation": "none", "instructions": "Name everyone.", "tools": [], "tool_choice": "none"}, False),
            ({"tool_choice": "required"}, True), ({"tool_choice": {"type": "function", "name": "follow"}}, True))
        for assisted, status in ((False, "completed"), (False, "incomplete"), (True, "completed")):
            self.connect("action", load=Mock(return_value=Mock()), instructions="You are Mara.")
            if assisted:
                self.accept("session.update", "session.updated", session={
                    "type": "realtime", "tools": [], "decision_model": "enabled"})
            self.accept("session.update", "session.updated", session={"type": "realtime", "tools": [follow]})
            said = {"type": "message", "role": "assistant", "status": status,
                    "content": [{"type": "output_text", "text": "I am Mara, and"}]}
            for item in (self.user("Who are you?"), said):
                self.accept("conversation.item.create", "conversation.item.created", item=item)
            history = self.state.runtime_config.chat.to_responses_api_chat()
            for response, called in replies:
                with self.subTest(assisted=assisted, status=status, response=response):
                    self.accept("response.create", "response.created", response={**text, **response})
                    done = self.events()[-1].response
                    self.assertEqual((done.status, [item.type for item in done.output]),
                                     ("completed", ["function_call" if called else "message"]))
                    generated = self.posts("/v1/responses")[-1]
                    self.assertEqual(generated["input"][1:], history + [self.user("")])
                    self.assertEqual(self.posts("/v1/responses/input_tokens")[-1]["input"], generated["input"])
                    if called:
                        self.accept("conversation.item.delete", "conversation.item.deleted", item_id=done.output[0].id)

    def test_a_reply_to_speech_keeps_its_own_prompt(self):
        from unittest.mock import Mock

        # The pinned package passes this function for spoken input, which is a user message.
        audio, turn = object(), Mock(runtime_config=Mock(), response=None)
        sent, = cuda.voice.actions.responses(Mock(), lambda *args, **options: iter([options]), [], "none",
                                             lambda: False, None, None, turn, {}, serialize_fn=audio)
        self.assertIs(sent["serialize_fn"], audio)

    def test_each_event_is_counted_in_the_mode_of_its_reply(self):
        from speech_to_speech.LLM.text_prompt import build_text_system_prompt
        from speech_to_speech.LLM.voice_prompt import build_voice_system_prompt

        self.connect(instructions="Be brief.")
        modes = {build_text_system_prompt("Be brief."): "text", build_voice_system_prompt("Be brief."): "audio"}

        def mode(path="/v1/responses/input_tokens"):
            return modes[self.posts(path)[-1]["input"][0]["content"][0]["text"]]

        for chosen, modalities in (("audio", None), ("text", ["text"]), ("audio", ["audio"])):
            if modalities:  # The first round has a session that never chose.
                self.accept("session.update", "session.updated", session={
                    "type": "realtime", "output_modalities": modalities})
                self.assertEqual(mode(), chosen)
            self.accept("conversation.item.create", "conversation.item.created", item=self.user("Hello"))
            self.assertEqual(mode(), chosen)
            # A reply ignores the session's choice. Without its own it speaks.
            for fields, spoken in (({}, "audio"), ({"response": {}}, "audio"),
                                   ({"response": {"output_modalities": ["text"]}}, "text"),
                                   ({"response": {"output_modalities": ["audio"]}}, "audio")):
                with self.subTest(session=modalities, **fields):
                    self.accept("response.create", "response.created", **fields)
                    self.assertEqual(mode(), spoken)
                    self.accept("conversation.item.create", None, item=self.user("One more thing"))
                    self.assertEqual(mode(), chosen)  # It waits for the running reply and belongs to the next one.
                    self.reply()
                    self.assertEqual(mode("/v1/responses"), spoken)

    def test_a_message_in_a_text_session_fits_like_the_same_message_in_a_reply(self):
        self.connect(instructions=cuda.voice.PROMPT)
        text = {"output_modalities": ["text"]}
        self.accept("session.update", "session.updated", session={"type": "realtime", **text})
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("a", "u1"))
        used = len(json.dumps(self.posts("/v1/responses/input_tokens")[-1], ensure_ascii=False, sort_keys=True))
        self.accept("conversation.item.delete", "conversation.item.deleted", item_id="u1")
        fits = "a" * (8192 - 256 - used + 1)  # Fills the context up to the room kept for the reply.
        self.refuse("conversation.item.create", "item", item=self.user(fits + "a"))
        self.refuse("response.create", "response", response={**text, "input": [self.user(fits + "a")]})
        self.assertEqual(self.state.runtime_config.chat.to_responses_api_chat(), [])
        self.accept("conversation.item.create", "conversation.item.created", item=self.user(fits))
        self.accept("response.create", "response.created", response=text)
        self.reply()

    def test_a_refused_decision_model_update_does_not_load_the_model(self):
        from unittest.mock import Mock

        load = Mock(return_value=Mock())
        self.connect(load=load)
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Hello", "u1"))
        enable = {"type": "realtime", "tools": [], "tool_choice": "auto", "decision_model": "enabled"}
        self.refuse("session.update", "session", session={**enable, "instructions": "z" * 20000})
        load.assert_not_called()
        self.accept("session.update", "session.updated", session=enable)
        self.assertEqual(load.call_count, 1)

    def test_multibyte_text_is_counted_by_the_server_not_by_bytes(self):
        self.connect()
        wide = "字" * 3000 + "😀"
        self.assertGreater(len(wide.encode()), 8192)  # More UTF-8 bytes than the context holds tokens.
        self.accept("conversation.item.create", "conversation.item.created", item=self.user(wide))
        self.assertEqual(self.posts("/v1/responses/input_tokens")[-1]["input"][-1]["content"][-1]["text"], wide)
        self.refuse("conversation.item.create", "item", item=self.user("字" * 6000))
        self.accept("response.create", "response.created", response={"output_modalities": ["text"]})
        self.reply()
        self.assertEqual(self.posts("/v1/responses")[-1]["input"][-1]["content"][-1]["text"], wide)

    def test_the_count_is_the_reply_request_without_generation_settings(self):
        self.connect()
        tool = {"type": "function", "name": "lookup", "description": "Find a word.",
                "parameters": {"type": "object", "properties": {"word": {"type": "string"}}}}
        self.accept("session.update", "session.updated", session={"type": "realtime", "tools": [tool]})
        for item in (self.user("Look up cat.", "u1"),
                     {"type": "function_call", "id": "fc1", "call_id": "call1", "name": "lookup",
                      "arguments": '{"word":"cat"}'},
                     {"type": "function_call_output", "id": "fo1", "call_id": "call1", "output": "A small animal."}):
            self.accept("conversation.item.create", "conversation.item.created", item=item)
        replies = (
            {},  # The session's tools and native choice.
            {"tools": [], "tool_choice": "none"},  # Tool results as app data, without tools.
            {"tool_choice": "required"},  # A forced call's private prompt.
            {"tool_choice": {"type": "function", "name": "lookup"}},
            {"conversation": "none", "input": [self.user("Private notes")], "output_modalities": ["text"]},
            {"conversation": "none", "input": [], "output_modalities": ["text"]},
            {"conversation": "none", "output_modalities": ["text"]},  # Reads the conversation.
        )
        for asked in (True, False):
            if not asked:
                self.accept("conversation.item.delete", "conversation.item.deleted", item_id="u1")
            for response in replies:
                with self.subTest(asked=asked, response=response):
                    self.accept("response.create", "response.created", response=response)
                    count = self.posts("/v1/responses/input_tokens")[-1]
                    # The fake server never calls a tool, so a forced call fails. Its request is still recorded.
                    forced = response.get("tool_choice") not in (None, "none")
                    self.reply(fails="ValueError" if forced else None)
                    generation = self.posts("/v1/responses")[-1]
                    self.assertEqual(count, {key: value for key, value in generation.items()
                                             if key not in ("stream", "max_output_tokens", "temperature")})
                    # One blank message replaces a missing user message. It is never an extra one.
                    texts = [item["content"][0]["text"] for item in generation["input"] if item.get("role") == "user"]
                    self.assertEqual(texts.count(""), 0 if any(texts) else 1)

    def keep_prompt_rules(self, rule="Always reply in English.", *, kokoro=False):
        """Install the prompt rules as the runner does, until the test ends."""
        from speech_to_speech.LLM import base_openai_compatible_language_model as llm, text_prompt, voice_prompt
        from speech_to_speech.LLM.chat import Chat

        for name in ("to_responses_api_chat", "to_transformers_chat"):
            self.enterContext(patch.object(Chat, name, getattr(Chat, name)))
        builders = [(module, name, getattr(module, name)) for module, name in (
            (text_prompt, "build_text_system_prompt"), (voice_prompt, "build_voice_system_prompt"))]
        for module, name, build in builders:
            self.enterContext(patch.object(module, name, build))
        cuda.voice.set_reply_language(rule, kokoro=kokoro)
        for module, name, _ in builders:
            self.enterContext(patch.object(llm, name, getattr(module, name)))

    def prompted(self):
        """Generate the queued reply and return its system message. The model gets the request that was counted."""
        self.assertEqual(self.events()[-1].response.status, "completed")
        generated = self.replies()[-1]
        self.assertEqual(self.posts("/v1/responses/input_tokens")[-1], {
            key: value for key, value in generated.items() if key not in ("stream", "temperature", "max_output_tokens")})
        self.asked = json.dumps(generated["input"][1:], ensure_ascii=False)
        return generated["input"][0]["content"][0]["text"]

    def test_exact_instructions_are_the_whole_system_message_of_an_isolated_text_reply(self):
        self.keep_prompt_rules()
        text = {"output_modalities": ["text"]}
        isolated = {"conversation": "none", "input": [self.user("Notes")]}
        ask = {**isolated, **text}
        others = ({}, text, isolated, {"instructions": "Rhyme."}, {"instructions": "Rhyme.", **text})
        for link in (False, True):
            self.connect(link=link, instructions="You are Mara.")

            def system(response):
                self.accept("response.create", "response.created", response=response)
                return self.prompted()

            def choose(exact):
                (receipt,) = self.send("session.update", session={"type": "realtime", "exact_instructions": exact})
                self.assertIs(receipt.exact_instructions_confirmed, True)

            self.accept("conversation.item.create", "conversation.item.created", item=self.user("port"))
            before = [system(response) for response in (*others, ask)]
            for prompt in before:
                self.assertEqual(prompt.count("Always reply in English."), 1)
            choose(True)
            for instructions in ("  Réponds en français, texte brut.\n",
                                 'Return only JSON like {"room": 41}. Keep {session_prompt} and {}.'):
                with self.subTest(link=link, instructions=instructions):
                    self.assertEqual(system({**ask, "instructions": instructions}), instructions)
                    self.assertNotIn("port", self.asked)
                    self.assertIn("Notes", self.asked)
            # A request without its own uses the session's.
            self.assertEqual(system(ask), "You are Mara.")
            self.assertEqual([system(response) for response in others], before[:-1])
            # A queued request keeps the prompt that was counted.
            self.accept("response.create", "response.created", response=ask)
            choose(False)
            self.assertEqual(self.prompted(), "You are Mara.")
            self.assertEqual([system(response) for response in (*others, ask)], before)
            self.accept("response.create", "response.created", response=ask)
            choose(True)
            self.assertEqual(self.prompted(), before[-1])
            # The next connection starts without it.
            self.service.unregister(self.session)
            self.session = self.unit.session.session_id = self.service.register()
            self.state = self.service._state(self.session)
            self.assertEqual(system(ask), before[-1])

    def test_a_message_that_no_kokoro_voice_can_read_asks_for_english_in_its_own_turn(self):
        rule, korean = cuda.voice.KOKORO_RULE, "한국의 수도에 대해 두 문장으로 알려 주세요."
        text = {"output_modalities": ["text"]}
        self.keep_prompt_rules(rule, kokoro=True)
        from speech_to_speech.LLM import chat
        for name in ("_append_user_message", "_append_user_input"):
            self.enterContext(patch.object(chat, name, getattr(chat, name)))
        cuda.voice.preserve_qwen_user_turns()

        def users():
            """Every user message of the last request, which was also the one counted."""
            return [part["text"] for item in self.replies()[-1]["input"] if item.get("role") == "user"
                    for part in item["content"]]

        def ask(*messages, **response):
            for message in messages:
                self.accept("conversation.item.create", "conversation.item.created", item=self.user(message))
            self.accept("response.create", "response.created", response=response)
            self.assertIn(rule, system := self.prompted())
            systems.add(system)
            return users()

        for link in (False, True):
            systems = set()
            self.connect("remembered", link=link, instructions="You are Mara.")
            self.assertEqual(ask("Hola, ¿qué tal?"), ["Hola, ¿qué tal?"])
            self.assertEqual(ask(korean), ["Hola, ¿qué tal?", f"{korean}\n\nReply in English."])
            # The next turn starts from the plain history, and the system message never changes.
            self.assertEqual(ask("And its river?"), ["Hola, ¿qué tal?", korean, "And its river?"])
            self.assertEqual(len(systems), 1)
            self.assertNotIn("Reply in English.", self.state.runtime_config.chat.to_responses_api_chat().__repr__())
            # What the app adds is not the user's message, in either order.
            context, event = f"{self.STATE} {korean}", f"{self.EVENT} The door opened."
            self.assertEqual(ask(korean, event, context)[-3:], [f"{korean}\n\nReply in English.", event, context])
            self.assertEqual(ask("Open it.", context)[-2:], ["Open it.", context])
            # A written reply follows the same rule, and so does an isolated one about its own input.
            self.assertEqual(ask(korean, **text)[-1], f"{korean}\n\nReply in English.")
            isolated = {"conversation": "none", **text}
            self.assertEqual(ask(**isolated, input=[self.user("Notes")]), ["Notes"])
            self.assertEqual(ask(**isolated, input=[self.user("Привет!")]), ["Привет!\n\nReply in English."])
            # Exact instructions leave out both rules.
            receipt, = self.send("session.update", session={"type": "realtime", "exact_instructions": True})
            self.assertIs(receipt.exact_instructions_confirmed, True)
            self.accept("response.create", "response.created", response={**isolated, "input": [self.user(korean)]})
            self.assertEqual(self.prompted(), "You are Mara.")
            self.assertEqual(users(), [korean])
        self.connect("remembered", instructions="You are Mara.")
        for spoken, other in (
                (korean, True), ("Τι είναι αυτό;", True), ("สวัสดีครับ", True), ("كيف حالك؟", True), ("VS Code 설치 방법을 알려줘", True),
                ("Kubernetes 설치해줘", True), ("iPhone 15 Pro Max 가격 알려줘", True), ("Visual Studio Code 설치해줘", True),
                ("https://example.com/watch?v=a-b 이 영상 요약해줘", True), ("Что такое machine learning?", True),
                ("ما هو Kubernetes؟", True), ("Machine learning คืออะไร", True), ("大谷翔平 선수 소개해줘", True),
                ("Hola, me llamo Александр Петров.", False),
                ("What does 안녕하세요 mean?", False), ("What is π?", False), ("π?", False), ("12 + 30 = ?", False),
                ("Was kann ich in Berlin sehen?", False), ("Cafe\u0301, naïve, Łódź?", False)):
            with self.subTest(spoken=spoken):
                self.automatic(spoken)  # Recognized speech.
                self.prompted()
                self.assertEqual(users()[-1], f"{spoken}\n\nReply in English." if other else spoken)

    def test_a_message_whose_script_shows_its_language_asks_for_it_in_its_own_turn(self):
        same = ("Reply in the language of the message above, unless the user or your instructions have "
                "asked for another language.")
        chinese = "北京的冬天冷吗？"
        self.keep_prompt_rules(cuda.voice.KOKORO_RULE, kokoro=True)

        def ask(*items, **response):
            for item in items:
                self.accept("conversation.item.create", "conversation.item.created", item=self.user(item))
            self.accept("response.create", "response.created", response=response)
            system = self.prompted()
            return system, [part["text"] for item in self.replies()[-1]["input"] if item.get("role") == "user"
                            for part in item["content"]]

        for link in (False, True):
            self.connect("remembered", link=link, instructions="Always answer in English.")
            system, sent = ask("What is Seoul like?")
            self.assertEqual(sent, ["What is Seoul like?"])
            # The app's instructions keep their place, and the rule gives way to them.
            self.assertIn("Always answer in English.", system)
            self.assertEqual(ask(chinese), (system, [*sent, f"{chinese}\n\n{same}"]))
            self.assertEqual(ask("And its river?"), (system, [*sent, chinese, "And its river?"]))
            self.assertNotIn(same, str(self.state.runtime_config.chat.to_responses_api_chat()))
            # What the app adds is not the user's message.
            context, event = f"{self.STATE} {chinese}", f"{self.EVENT} 门开了。"
            self.assertEqual("\n".join(ask("Open it.", context, event)[1]).count(same), 0)
            self.assertIn(f"{chinese}\n\n{same}", "\n".join(ask(chinese, event, context)[1]))
            # One reply's own instructions replace the session's.
            system, sent = ask(chinese, instructions="Rhyme in French.")
            self.assertIn("Rhyme in French.", system)
            self.assertEqual(sent[-1], f"{chinese}\n\n{same}")
            self.send("session.update", session={"type": "realtime", "exact_instructions": True})
            self.assertEqual(ask(conversation="none", output_modalities=["text"], input=[self.user(chinese)]),
                             ("Always answer in English.", [chinese]))
        self.connect("remembered", instructions="You are Mara.")
        for spoken, shown in (
                ("你好，请介绍一下北京。", True), ("東京はどこですか。", True), ("東京駅", True), ("नमस्ते, आप कैसे हैं?", True),
                ("请把 hello 翻译成英文", True), ("如何安装 Visual Studio Code？", True), ("iPhone 15 怎么样？", True),
                ("VS Code कैसे इंस्टॉल करें?", True), ("hello 是什么意思？", True), ("用Python写一个程序", True),
                ("https://example.com/a-b 总结一下", True), ("请问안녕하세요是什么意思？", True),
                ("react native 和 flutter 哪个更适合新手学习？", True), ("pip install 报错怎么办", True),
                ("sudo apt install 是什么意思，为什么会报错", True), ("deep learning とは何ですか？", True),
                ("machine learning क्या है? मुझे हिंदी में समझाइए", True), ("is 和 are 有什么区别？", True),
                ("请把 what is this 翻译成中文", True), ("WHO 是什么组织？", True),
                ("https://example.com/what-is-ai 总结一下", True),
                ("What does 你好 mean?", False), ("What does “我今天很高兴认识你，我们去公园吧” mean?", False),
                ("¿Qué significa 我今天很高兴认识你?", False), ("Translate this into English: 我今天很高兴认识你。", False),
                ("How do I say नमस्ते दोस्त आप कैसे हैं आज यहाँ?", False), ("Hello 你好", False),
                ("Does 我今天很高兴认识你 sound natural?", False), ("Is “我今天很高兴认识你” correct Chinese?", False),
                ("What's 我今天很高兴认识你?", False), ("Explain 我今天很高兴认识你", False),
                ("I think 我今天很高兴认识你 is wrong.", False), ("Traduce 我今天很高兴认识你 al español", False),
                ("12 + 30 = ?", False)):
            with self.subTest(spoken=spoken):
                self.automatic(spoken)
                self.prompted()
                self.assertEqual(self.replies()[-1]["input"][-1]["content"][-1]["text"],
                                 f"{spoken}\n\n{same}" if shown else spoken)

    def test_a_reply_to_a_tool_result_repeats_the_kokoro_rule_beside_the_users_message(self):
        self.keep_prompt_rules(cuda.voice.KOKORO_RULE, kokoro=True)
        for message, line in (("따라와 주세요.", "Reply in English."), ("请跟我来。", cuda.voice.SAME_LANGUAGE)):
            self.connect("action", instructions="You are Mara.")
            self.accept("session.update", "session.updated", session={"type": "realtime", "tools": [self.NOTE]})
            self.accept("conversation.item.create", "conversation.item.created", item=self.user(message))
            self.accept("response.create", "response.created", response={"tool_choice": "required"})
            call, = (event for event in self.events() if event.type == "response.function_call_arguments.done")
            self.assertIn(f"{message}\\n\\n{line}", json.dumps(self.replies()[-1], ensure_ascii=False))
            self.accept("conversation.item.create", "conversation.item.created", item={
                "type": "function_call_output", "call_id": call.call_id, "output": "완료"})
            self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
            self.prompted()
            sent = [item["content"][0]["text"] for item in self.replies()[-1]["input"] if item.get("role") == "user"]
            self.assertEqual(sent[0], f"{message}\n\n{line}")
            self.assertEqual(sum(line in text for text in sent), 1)

    def check_chosen_language(self, rule, *, kokoro):
        from speech_to_speech.pipeline.events import TranscriptionCompletedEvent
        from speech_to_speech.pipeline.messages import TTSInput

        chinese, line, text = "北京的冬天冷吗？", "Reply in Spanish.", {"output_modalities": ["text"]}
        isolated = {"conversation": "none", "input": [self.user(chinese)], **text}

        def choose(**settings):
            receipt, = self.send("session.update", session={"type": "realtime", **settings})
            self.assertEqual(receipt.type, "session.updated")
            return receipt

        def sent(generate=self.prompted):
            """The system message and the user messages of the queued reply, which are also the ones counted."""
            generate()
            system, *rest = self.replies()[-1]["input"]
            return system["content"][0]["text"], [
                part["text"] for item in rest if item.get("role") == "user" for part in item["content"]]

        def ask(*items, **response):
            for item in items:
                self.accept("conversation.item.create", "conversation.item.created", item=self.user(item))
            self.accept("response.create", "response.created", response=response)
            return sent()

        self.keep_prompt_rules(rule, kokoro=kokoro)
        for link in (False, True):
            with self.subTest(link=link):
                self.connect("remembered", link=link, instructions="You are Mara. Always answer in Korean.")
                self.service.reply_languages = ["en", "es"]
                voiced, process = [], self.processor.process

                def track(output):
                    for item in process(output):
                        if isinstance(item, TTSInput):
                            voiced.append(item.tts_language_code)
                        yield item

                self.processor.process = track
                requests = ({}, text, {"instructions": "Rhyme."}, {"conversation": "none"}, isolated)
                ask(chinese)
                before = [ask(**response) for response in requests]
                self.assertEqual(set(voiced), {None})
                choose(reply_language="es")
                voiced.clear()
                after = [ask(**response) for response in requests]
                for (old, _), (system, users) in zip(before, after):
                    self.assertEqual(system, old.replace(f"- {rule}", "- Always reply in Spanish."))
                    self.assertEqual(users[0], f"{chinese}\n\n{line}")
                    self.assertEqual("".join(users).count("Reply in "), 1)
                self.assertEqual(voiced, ["es"] * 3)  # Text needs no voice.
                # An update without the field keeps it. Only the latest words of the user get the line.
                choose(tools=[])
                context = f"{self.STATE} It is night."
                self.assertEqual(ask("And in summer?", context),
                                 (after[0][0], [chinese, f"And in summer?\n\n{line}\n{context}"]))
                self.assertNotIn(line, str(self.state.runtime_config.chat.to_responses_api_chat()))
                # It also wins over the language that was heard, for the prompt and the voice.
                self.model.enable_lang_prompt = True
                self.service.dispatch_pipeline_event(self.session, TranscriptionCompletedEvent(
                    transcript=chinese, language_code="zh"))
                system, users = sent()
                self.assertEqual((system, users[-1], voiced[-1]), (after[0][0], f"{chinese}\n\n{line}", "es"))
                self.model.enable_lang_prompt = False
                # Exact instructions stay exact. All other replies keep the language.
                receipt = choose(exact_instructions=True)
                self.assertEqual((receipt.session.reply_language, receipt.session.exact_instructions), ("es", True))
                self.assertEqual(ask(**isolated), ("You are Mara. Always answer in Korean.", [chinese]))
                system, users = ask("Hello.")
                self.assertEqual((system, users[-1]), (after[0][0], f"Hello.\n\n{line}"))
                choose(exact_instructions=False)
                # A queued reply keeps the prompt that was counted.
                self.accept("response.create", "response.created", response=isolated)
                choose(reply_language=None)  # Counts the request after this one.
                self.assertEqual(sent(self.events), after[-1])
                # Without the setting, all is as before.
                self.assertEqual(ask(**isolated), before[-1])
                self.assertEqual(ask()[0], before[0][0])

    def test_a_chosen_reply_language_takes_the_place_of_the_rule(self):
        self.check_chosen_language("Always reply in English.", kokoro=False)

    def test_a_chosen_reply_language_takes_the_place_of_the_english_rule_of_kokoro(self):
        self.check_chosen_language("Always reply in English.", kokoro=True)

    def test_a_chosen_reply_language_takes_the_place_of_the_rule_that_follows_the_user(self):
        self.check_chosen_language(cuda.voice.KOKORO_RULE, kokoro=True)

    def test_a_reply_language_that_makes_the_request_too_long_is_refused(self):
        self.keep_prompt_rules()
        self.connect(instructions="You are Mara.")
        self.service.reply_languages = ["en", "es"]
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Hello."))

        def count(**request):
            text = json.dumps(request)
            return 10 ** 6 if "Always reply in Spanish." in text and "Hello.\\n\\nReply in Spanish." in text else 100

        with patch.object(self.model.client, "count_tokens", side_effect=count):
            for code in ("es", " ES "):
                self.refuse("session.update", "session", session={"type": "realtime", "reply_language": code})
            self.accept("session.update", "session.updated", session={"type": "realtime", "reply_language": "en"})
            self.accept("response.create", "response.created")
        self.assertEqual(self.events()[-1].response.status, "completed")
        self.assertIn("Always reply in English.", self.replies()[-1]["input"][0]["content"][0]["text"])

    def test_a_reply_to_a_tool_result_keeps_the_chosen_language(self):
        self.keep_prompt_rules()
        self.connect("action", instructions="You are Mara.")
        self.service.reply_languages = ["en", "es"]
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [self.NOTE], "reply_language": "es"})
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Follow me."))
        self.accept("response.create", "response.created", response={"tool_choice": "required"})
        call, = (event for event in self.events() if event.type == "response.function_call_arguments.done")
        self.assertIn("Follow me.\\n\\nReply in Spanish.", json.dumps(self.replies()[-1]))
        self.accept("conversation.item.create", "conversation.item.created", item={
            "type": "function_call_output", "call_id": call.call_id, "output": "done"})
        self.accept("response.create", "response.created", response={"tools": [], "tool_choice": "none"})
        self.assertTrue(self.prompted().endswith("\n- Always reply in Spanish.\n"))
        users = [item["content"][0]["text"] for item in self.replies()[-1]["input"] if item.get("role") == "user"]
        self.assertEqual(users[0], "Follow me.\n\nReply in Spanish.")
        self.assertEqual("".join(users).count("Reply in Spanish."), 1)

    def test_only_a_rule_that_asks_kokoro_for_english_is_repeated(self):
        """The default profile, the only one here, always asks for English."""
        english = "Always reply in English."
        for rule, kokoro, repeated in (
                (english, False, False), ("Reply in the language of the user's latest message.", False, False),
                ("Always reply in Korean.", True, False), (english, True, True)):
            with self.subTest(rule=rule, kokoro=kokoro):
                self.keep_prompt_rules(rule, kokoro=kokoro)
                self.connect(instructions="You are Mara.")
                self.automatic("안녕하세요.")
                self.prompted()
                self.assertEqual(self.replies()[-1]["input"][-1]["content"][0]["text"],
                                 "안녕하세요.\n\nReply in English." if repeated else "안녕하세요.")
                # A fixed language stays, also the one of Linux, where Kokoro has no Chinese voice.
                self.connect(instructions="You are Mara.")
                self.automatic("你好。")
                self.prompted()
                self.assertEqual(self.replies()[-1]["input"][-1]["content"][0]["text"], "你好。")
        # The app's own exact instructions are not the runner's rule.
        self.connect(instructions=english)
        self.send("session.update", session={"type": "realtime", "exact_instructions": True})
        self.accept("response.create", "response.created", response={
            "conversation": "none", "output_modalities": ["text"], "input": [self.user("안녕하세요.")]})
        self.assertEqual(self.prompted(), english)
        self.assertEqual(self.replies()[-1]["input"][-1]["content"][0]["text"], "안녕하세요.")

    def test_link_keeps_the_settings_of_one_app_from_the_next(self):
        self.keep_prompt_rules()
        self.connect(link=True)
        ask = {"conversation": "none", "output_modalities": ["text"], "input": [self.user("Notes")]}

        def app(**settings):
            """A new connection's complete receipt and the complete requests that the model gets."""
            self.service.unregister(self.session)
            self.session = self.unit.session.session_id = self.service.register()
            self.state = self.service._state(self.session)
            receipt, = self.send("session.update", session={"type": "realtime", **settings})
            receipt = receipt.model_dump(exclude={"event_id": True, "session": {"id"}})
            self.accept("conversation.item.create", "conversation.item.created", item=self.user("port"))
            before = len(self.replies())
            for response in ({}, ask, {"max_output_tokens": "inf"}):
                self.accept("response.create", "response.created", response={
                    "tools": [], "tool_choice": "none", **response})
                self.prompted()
            return receipt, self.replies()[before:]

        classic = {"instructions": "Speak briefly."}
        guide = {"instructions": "Use short lines.", "context_budget": {"total_tokens": 4000}, "max_output_tokens": 60}
        reader = {"instructions": "Read in full.", "context_budget": {"total_tokens": 33_002},
                  "max_output_tokens": 2000, "exact_instructions": True, "app_reply_length": True}
        with patch.object(self.model.client, "context_tokens", return_value=262_144):
            old, first, second = app(**classic), app(**guide), app(**reader)
            for (receipt, sent), settings in ((old, classic), (first, guide), (second, reader)):
                confirmed = {name.removesuffix("_confirmed") for name in receipt if name.endswith("_confirmed")}
                self.assertEqual(confirmed - {"host_deadlines", "long_reply"}, settings.keys() - {"instructions"})
                prompts = [request["input"][0]["content"][0]["text"] for request in sent]
                self.assertEqual(prompts[1] == settings["instructions"], settings is reader)
                self.assertEqual(cuda.voice.UPSTREAM_LENGTH_RULE in prompts[0], settings is not reader)
            self.assertEqual(app(**guide), first)
            self.assertEqual(app(**classic), old)

    def test_app_reply_length_leaves_out_one_rule_of_spoken_replies(self):
        from unittest.mock import Mock

        self.keep_prompt_rules()
        rule = cuda.voice.UPSTREAM_LENGTH_RULE
        text = {"output_modalities": ["text"]}
        lookup = {"type": "function", "name": "lookup", "parameters": {"type": "object", "properties": {}}}
        decider = Mock(threshold=0.5)
        decider.score.return_value = (0.1, 0)

        def create(response):
            self.accept("response.create", "response.created", response=response)

        def speech(_):
            self.automatic("Hello")

        def choose(chosen):
            (receipt,) = self.send("session.update", session={"type": "realtime", "app_reply_length": chosen})
            self.assertIs(receipt.app_reply_length_confirmed, True)

        spoken = [(create, {}), (create, {"tools": [lookup]}), (speech, None),
                  (create, {"conversation": "none", "input": [self.user("Notes")]})]
        written = [(create, text), (create, {**text, "conversation": "none", "input": [self.user("Notes")]})]
        for link, assisted in ((False, False), (True, False), (False, True)):
            with self.subTest(link=link, assisted=assisted):
                self.connect(link=link, instructions="Tell a long story.", load=Mock(return_value=decider))
                if assisted:
                    self.accept("session.update", "session.updated", session={
                        "type": "realtime", "tools": [], "decision_model": "enabled"})

                def prompts(requests):
                    result = []
                    for ask, response in requests:
                        self.accept("conversation.item.create", "conversation.item.created", item=self.user("port"))
                        ask(response)
                        result.append(self.prompted())
                    return result

                decider.score.reset_mock()
                before, plain = prompts(spoken), prompts(written)
                self.assertEqual(bool(decider.score.called), assisted)
                self.assertEqual([prompt.count(rule) for prompt in before + plain], [1] * 4 + [0] * 2)
                choose(True)
                self.assertEqual(prompts(spoken), [prompt.replace(rule, "") for prompt in before])
                self.assertEqual(prompts(written), plain)
                # A queued request keeps the prompt that was counted.
                for ask, response in (spoken[0], spoken[2]):
                    for chosen in (False, True):
                        ask(response)
                        choose(chosen)
                        self.assertEqual(rule in self.prompted(), chosen)
                # The next connection starts without it.
                self.service.unregister(self.session)
                self.session = self.unit.session.session_id = self.service.register()
                self.state = self.service._state(self.session)
                create({})
                self.assertIn(rule, self.prompted())

    def test_a_reply_beside_a_queued_isolated_one_keeps_its_own_prompt(self):
        from speech_to_speech.LLM.chat import make_user_message
        from speech_to_speech.pipeline.messages import GenerateResponseRequest

        self.keep_prompt_rules()
        self.connect(instructions="You are Mara.")
        self.accept("session.update", "session.updated", session={"type": "realtime", "exact_instructions": True})
        config = self.state.runtime_config
        ask = {"conversation": "none", "input": [self.user("Notes")], "output_modalities": ["text"]}
        for order in ((None, ask), (ask, None), (ask, {"output_modalities": ["audio"]}, ask)):
            for number, response in enumerate(order):
                config.chat.add_item(make_user_message("Hello"))
                self.prompts.put(GenerateResponseRequest(
                    runtime_config=config, response=response, response_key=f"r{number}"))
            for response in order:
                *_, end = self.model.process(self.prompts.get_nowait())
                self.assertIsNone(end.error)
                list(self.speaker.process(end))
                prompt = self.replies()[-1]["input"][0]["content"][0]["text"]
                with self.subTest(order=order, response=response):
                    if response is ask:
                        self.assertEqual(prompt, "You are Mara.")
                    else:
                        self.assertIn("Voice Rules", prompt)
                        self.assertIn("Always reply in English.", prompt)

    def test_updates_and_no_eligible_user_count_without_tools(self):
        from unittest.mock import Mock

        self.connect(load=Mock(return_value=Mock()))
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "tool_choice": "auto", "decision_model": "enabled"})
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Hello", "u1"))
        tool = {"type": "function", "name": "lookup", "description": "Find a word.",
                "parameters": {"type": "object", "properties": {}}}
        self.accept("session.update", "session.updated", session={"type": "realtime", "tools": [tool]})
        count = self.posts("/v1/responses/input_tokens")[-1]
        self.assertEqual((count["tools"], count["tool_choice"]), ([], "none"))
        # Only a user message can lead to a call. Without one, the assistant speaks from the counted request.
        self.accept("conversation.item.delete", "conversation.item.deleted", item_id="u1")
        self.accept("response.create", "response.created", response={"output_modalities": ["text"]})
        self.reply()
        self.assertEqual(self.posts("/v1/responses")[-1]["input"],
                         self.posts("/v1/responses/input_tokens")[-1]["input"])

    def test_assisted_rejection_recovery_and_successful_call(self):
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        decider.score.side_effect = [(0.9, 0), (0.1, 0), (0.9, 0)]
        self.connect("action", load=Mock(return_value=decider))
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "decision_model": "enabled"})
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Earlier", "u1"))
        large = {"type": "function", "name": "follow", "description": "Follow the user.",
                 "parameters": {"type": "object", "description": "a!" * 18000,
                                "properties": {}, "additionalProperties": False}}
        small = {**large, "parameters": {"type": "object", "properties": {}, "additionalProperties": False}}
        response = {"input": [self.user("Follow me")], "tools": [large], "tool_choice": "auto",
                    "output_modalities": ["text"], "max_output_tokens": 128}
        self.assertLess(len(json.dumps({"type": "response.create", "response": response}).encode()), 65536)
        cfg = self.state.runtime_config
        before = (cfg.session.model_dump(), cfg.chat.to_responses_api_chat(), dict(cfg._boubou_handled),
                  self.state.current_response_id)
        counts = len(self.posts("/v1/responses/input_tokens"))
        self.refuse("response.create", "response", response=response)
        self.assertEqual(len(self.posts("/v1/responses/input_tokens")), counts + 1)
        self.assertIn("a!" * 18000, json.dumps(self.posts("/v1/responses/input_tokens")[-1]))
        self.assertEqual((cfg.session.model_dump(), cfg.chat.to_responses_api_chat(), dict(cfg._boubou_handled),
                          self.state.current_response_id), before)
        self.assertTrue(self.prompts.empty())
        self.assertFalse(self.state.in_response or self.state.response_pending)
        self.assertEqual(len(self.posts("/v1/responses")), 1)

        self.accept("response.create", "response.created", response={
            "input": [self.user("Hello instead")], "tools": [large], "output_modalities": ["text"]})
        events = self.events()
        self.assertEqual(events[-1].response.status, "completed")
        count = self.posts("/v1/responses/input_tokens")[-1]
        generation = self.posts("/v1/responses")[-1]
        self.assertEqual((count["tools"], count["tool_choice"]), ([], "none"))
        self.assertNotIn("a!" * 100, json.dumps(generation))
        self.assertNotIn("Follow me", json.dumps(generation))

        self.accept("response.create", "response.created", response={
            "input": [self.user("Follow now")], "tools": [small], "output_modalities": ["text"]})
        events = self.events()
        call, = [event for event in events if event.type == "response.function_call_arguments.done"]
        done = events[-1]
        self.assertEqual(done.response.status, "completed")
        self.assertEqual(done.response.output[0].call_id, call.call_id)
        self.accept("conversation.item.create", "conversation.item.created", item={
            "type": "function_call_output", "call_id": call.call_id, "output": "Acknowledged"})
        self.assertTrue(self.prompts.empty())
        self.assertEqual(decider.score.call_count, 3)

    def test_inherited_large_tool_rejection_can_retry_the_prior_item(self):
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        decider.score.return_value = (0.9, 0)
        self.connect("action", load=Mock(return_value=decider))
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "decision_model": "enabled"})
        large = {"type": "function", "name": "follow", "parameters": {
            "type": "object", "description": "a!" * 18000, "properties": {}}}
        small = {"type": "function", "name": "follow", "parameters": {"type": "object", "properties": {}}}
        self.accept("session.update", "session.updated", session={"type": "realtime", "tools": [large]})
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Follow", "u1"))
        decider.score.assert_not_called()
        for fields in ({}, {"response": {}}):
            self.refuse("response.create", "response", **fields)
        self.accept("response.create", "response.created", response={"tools": [small], "output_modalities": ["text"]})
        events = self.events()
        self.assertEqual(events[-1].response.status, "completed")
        self.assertTrue(any(event.type == "response.function_call_arguments.done" for event in events))
        self.assertEqual(decider.score.call_count, 3)

    def test_selected_ordinary_count_body_is_frozen_until_generation(self):
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        decider.score.return_value = (0.1, 0)
        self.connect(load=Mock(return_value=decider))
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "decision_model": "enabled"})
        tool = {"type": "function", "name": "follow", "parameters": {
            "type": "object", "properties": {}, "additionalProperties": False}}
        self.accept("response.create", "response.created", response={
            "input": [self.user("Hello")], "tools": [tool], "output_modalities": ["text"], "max_output_tokens": 128})
        count = self.posts("/v1/responses/input_tokens")[-1]
        self.model._extra_body = {"changed_after_count": True}
        self.reply()
        generation = self.posts("/v1/responses")[-1]
        self.assertEqual(generation["max_output_tokens"], 128)
        self.assertEqual(count, {key: value for key, value in generation.items()
                                 if key not in ("stream", "temperature", "max_output_tokens")})
        self.assertEqual((count["tools"], count["tool_choice"]), ([], "none"))
        decider.score.assert_called_once()

    def test_assisted_count_matches_generation_with_history_and_preference(self):
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        decider.score.return_value = (0.9, 1)
        self.connect("action", load=Mock(return_value=decider), instructions="Be helpful.")
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "decision_model": "enabled"})
        for item in (self.user("Earlier"),
                     {"type": "function_call", "id": "fc1", "call_id": "old", "name": "follow", "arguments": "{}"},
                     {"type": "function_call_output", "call_id": "old", "output": "Earlier result"},
                     self.user("跟随我")):
            self.accept("conversation.item.create", "conversation.item.created", item=item)
        tools = [{"type": "function", "name": name, "description": description,
                  "parameters": {"type": "object", "properties": {}, "additionalProperties": False}}
                 for name, description in (("other", "Other action"), ("follow", "Follow action"))]
        self.accept("response.create", "response.created", response={
            "tools": tools, "tool_choice": "auto", "output_modalities": ["text"], "max_output_tokens": 1024})
        count = self.posts("/v1/responses/input_tokens")[-1]
        self.model._extra_body = {"changed_after_count": True}
        events = self.events()
        self.assertEqual(events[-1].response.status, "completed")
        generation = self.posts("/v1/responses")[-1]
        self.assertEqual(count, {key: value for key, value in generation.items()
                                 if key not in ("stream", "temperature", "max_output_tokens")})
        self.assertEqual(generation["max_output_tokens"], 1024)
        body = json.dumps(count, ensure_ascii=False)
        self.assertIn("Earlier result", body)
        self.assertIn("跟随我", body)
        self.assertIn("Be helpful.", body)
        self.assertLess(body.index("Follow action"), body.index("Other action"))
        self.assertNotIn('"call_id": "old"', body)
        self.assertNotIn("tools", count)
        decider.score.assert_called_once()

    def test_selected_reserve_boundaries_and_negative_large_instructions(self):
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        decider.score.return_value = (0.9, 0)
        self.connect("action", load=Mock(return_value=decider))
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "decision_model": "enabled"})
        tool = {"type": "function", "name": "follow", "parameters": {
            "type": "object", "properties": {}, "additionalProperties": False}}
        def response(length, reserve):
            return {"input": [self.user("x" * length)], "tools": [tool],
                    "output_modalities": ["text"], "max_output_tokens": reserve}

        self.refuse("response.create", "response", response=response(9000, 128))
        count = self.posts("/v1/responses/input_tokens")[-1]
        used = len(json.dumps(count, ensure_ascii=False, sort_keys=True))
        exact = 9000 + 8192 - 128 - used
        self.refuse("response.create", "response", response=response(exact + 1, 128))
        self.accept("response.create", "response.created", response=response(exact, 128))
        events = self.events()
        self.assertEqual(events[-1].response.status, "completed")
        call = next(event for event in events if event.type == "response.function_call_arguments.done")
        self.accept("conversation.item.create", "conversation.item.created", item={
            "type": "function_call_output", "call_id": call.call_id, "output": "Done"})

        decider.score.return_value = (0.1, 0)
        self.refuse("response.create", "response", response={
            "input": [self.user("Small talk")], "tools": [tool], "instructions": "z" * 10000,
            "output_modalities": ["text"]})

    def test_selected_decision_and_count_failures_are_sanitized(self):
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        decider.score.side_effect = RuntimeError("PRIVATE decision")
        self.connect("count-error", load=Mock(return_value=decider))
        with self.assertLogs(level="WARNING"):
            self.accept("session.update", "session.updated", session={
                "type": "realtime", "tools": [], "decision_model": "enabled"})
        tool = {"type": "function", "name": "follow", "parameters": {"type": "object", "properties": {}}}
        response = {"input": [self.user("Follow")], "tools": [tool], "output_modalities": ["text"]}
        with self.assertLogs(level="WARNING") as logs:
            (error,) = self.send("response.create", response=response)
        self.assertEqual((error.type, error.error.code, error.error.event_id),
                         ("error", "decision_model_unavailable", "client"))
        self.assertNotIn("PRIVATE", str(error) + "".join(logs.output))
        self.assertTrue(self.prompts.empty())
        self.assertEqual(len(self.posts("/v1/responses")), 1)

        decider.score.side_effect = None
        decider.score.return_value = (0.1, 0)
        with self.assertLogs(level="WARNING") as logs:
            self.accept("response.create", "response.created", response=response)
        self.assertNotIn("PRIVATE", "".join(logs.output))
        self.assertEqual(self.events()[-1].response.status, "completed")
        self.assertEqual(decider.score.call_count, 2)

    def test_a_long_description_is_reported_to_the_app(self):
        from unittest.mock import Mock

        error = cuda.voice.local_module("boubou_decision").DescriptionTooLong("follow", 66, 64)
        tool = {"type": "function", "name": "follow", "description": "PRIVATE",
                "parameters": {"type": "object", "properties": {}}}
        for reply in ("explicit", "automatic", "link"):
            with self.subTest(reply):
                decider = Mock(threshold=0.5)
                decider.score.side_effect = error
                self.connect(load=Mock(return_value=decider), link=reply == "link")
                self.accept("session.update", "session.updated", session={
                    "type": "realtime", "tools": [], "decision_model": "enabled"})
                self.accept("session.update", "session.updated", session={"type": "realtime", "tools": [tool]})
                if reply == "explicit":
                    events = self.send("response.create", response={"input": [self.user("Follow")]})
                    kind = "invalid_request_error"
                else:
                    if reply == "link":
                        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Follow"))
                        self.accept("response.create", "response.created", response={})
                    else:
                        self.automatic("Follow")
                    events, kind = self.events(), "response_failed"
                    self.assertEqual((events[-1].response.status, events[-1].response.output), ("failed", []))
                shown, = (event.error for event in events if event.type == "error")
                self.assertEqual((shown.type, shown.code, shown.param, shown.message),
                                 (kind, "invalid_value", "response.tools", str(error)))
                self.assertEqual(len(self.posts("/v1/responses")), 1)  # Warm-up only.
                # A choice that skips the decision model still works on the same connection.
                self.accept("response.create", "response.created", response={
                    "input": [self.user("Hello")], "tool_choice": "none", "output_modalities": ["text"]})
                self.assertEqual(self.events()[-1].response.status, "completed")
                decider.score.assert_called_once()

    def test_a_long_message_is_reported_to_the_app(self):
        from unittest.mock import Mock

        error = cuda.voice.local_module("boubou_decision").MessageTooLong(257, 256)
        tool = {"type": "function", "name": "follow", "parameters": {"type": "object", "properties": {}}}
        for reply in ("explicit", "automatic", "link"):
            with self.subTest(reply):
                decider = Mock(threshold=0.5)
                decider.score.side_effect = error
                self.connect(load=Mock(return_value=decider), link=reply == "link")
                self.accept("session.update", "session.updated", session={
                    "type": "realtime", "tools": [], "decision_model": "enabled"})
                self.accept("session.update", "session.updated", session={"type": "realtime", "tools": [tool]})
                chat = self.state.runtime_config.chat
                if reply == "explicit":
                    events = self.send("response.create", response={"input": [self.user("PRIVATE")]})
                    kind = "invalid_request_error"
                    self.assertEqual([event.type for event in events], ["error"])
                    self.assertEqual((events[0].error.event_id, chat.buffer), ("client", []))
                    self.accept("conversation.item.create", "conversation.item.created", item=self.user("PRIVATE"))
                else:
                    if reply == "link":
                        self.accept("conversation.item.create", "conversation.item.created", item=self.user("PRIVATE"))
                        self.accept("response.create", "response.created", response={})
                    else:
                        self.automatic("PRIVATE")
                    events, kind = self.events(), "response_failed"
                    self.assertEqual((events[-1].response.status, events[-1].response.output), ("failed", []))
                    self.assertEqual([item.role for item in chat.buffer], ["user"])
                shown, = (event.error for event in events if event.type == "error")
                self.assertEqual((shown.type, shown.code, shown.param, shown.message),
                                 (kind, "invalid_value", "response.input", str(error)))
                self.assertEqual(len(self.posts("/v1/responses")), 1)  # Warm-up only.
                # The message can still be answered without the decision model.
                self.accept("response.create", "response.created", response={
                    "tool_choice": "none", "output_modalities": ["text"]})
                self.assertEqual(self.events()[-1].response.status, "completed")
                self.assertIn("PRIVATE", json.dumps(self.posts("/v1/responses")[-1]))
                decider.score.assert_called_once()
                # The next short message is scored again.
                decider.score.side_effect, decider.score.return_value = None, (0.1, 0)
                self.accept("conversation.item.create", "conversation.item.created", item=self.user("Hello"))
                self.accept("response.create", "response.created", response={"output_modalities": ["text"]})
                self.assertEqual(self.events()[-1].response.status, "completed")
                self.assertEqual(decider.score.call_count, 2)
                self.accept("response.create", "response.created", response={
                    "input": [self.user("PRIVATE")], "tool_choice": {"type": "function", "name": "follow"},
                    "output_modalities": ["text"]})
                self.assertEqual(decider.score.call_count, 2)

    def test_score_failure_preserves_provable_overflow_and_retry(self):
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        decider.score.side_effect = RuntimeError("PRIVATE score")
        self.connect(load=Mock(return_value=decider))
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "decision_model": "enabled", "context_budget": {"total_tokens": 4000}})
        tool = {"type": "function", "name": "follow", "parameters": {"type": "object", "properties": {}}}
        def response(text):
            return {"input": [self.user(text, "retry")], "tools": [tool],
                    "output_modalities": ["text"], "max_output_tokens": 128}

        before = len(self.posts("/v1/responses/input_tokens"))
        self.refuse("response.create", "response", response=response("a!" * 6000))
        self.assertEqual(len(self.posts("/v1/responses/input_tokens")), before + 1)
        self.assertEqual(decider.score.call_count, 1)
        # The model's context holds this request. The session's budget does not.
        with patch.object(self.model.client, "count_tokens", return_value=3873):
            self.refuse("response.create", "response", response=response("Follow"))
        with self.assertLogs(level="WARNING"):
            (error,) = self.send("response.create", response=response("Follow"))
        self.assertEqual((error.error.code, error.error.event_id), ("decision_model_unavailable", "client"))
        with patch.object(self.model.client, "count_tokens", side_effect=RuntimeError("PRIVATE count")) as count:
            with self.assertLogs(level="WARNING") as logs:
                (error,) = self.send("response.create", response=response("Follow"))
        self.assertEqual(error.error.code, "decision_model_unavailable")
        count.assert_called_once()
        self.assertNotIn("PRIVATE", str(error) + "".join(logs.output))
        self.assertEqual(decider.score.call_count, 4)
        self.assertTrue(self.prompts.empty())
        self.assertEqual(len(self.posts("/v1/responses")), 1)
        decider.score.side_effect = None
        decider.score.return_value = (0.1, 0)
        self.accept("response.create", "response.created", response=response("Follow"))
        self.assertEqual(self.events()[-1].response.status, "completed")
        self.assertEqual(decider.score.call_count, 5)

    def test_preparation_failures_log_only_exception_types(self):
        import asyncio
        from unittest.mock import AsyncMock, Mock

        decider = Mock(threshold=0.5)
        decider.score.return_value = (0.1, 0)
        self.connect(load=Mock(return_value=decider))
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "decision_model": "enabled"})
        tool = {"type": "function", "name": "follow", "parameters": {"type": "object", "properties": {}}}
        raw = {"type": "response.create", "event_id": "client",
               "response": {"input": [self.user("Follow")], "tools": [tool], "output_modalities": ["text"]}}

        async def run(route):
            await route(self.unit, self.session, raw, self.wire)
            tasks = asyncio.all_tasks() - {asyncio.current_task()}
            await asyncio.wait_for(asyncio.gather(*tasks), 5)

        # A preparation failure followed by a failed transport must not leak either message.
        self.wire.reset_mock()
        self.wire.send_events.side_effect = OSError("PRIVATE transport")
        with patch.object(cuda.voice.actions, "snapshot", side_effect=ValueError("PRIVATE service")):
            with self.assertLogs(level="WARNING") as logs:
                asyncio.run(run(self.route))
        self.assertEqual(self.wire.send_events.await_count, 1)
        self.assertIn("ValueError", "".join(logs.output))
        self.assertIn("OSError", "".join(logs.output))
        self.assertNotIn("PRIVATE", "".join(logs.output))

        # Once handed to the SDK, a transport failure cannot send a second error.
        self.wire.reset_mock()
        self.wire.send_events.side_effect = None
        dispatch = AsyncMock(side_effect=OSError("PRIVATE accepted transport"))
        with self.assertLogs(level="WARNING") as logs:
            asyncio.run(run(cuda.voice._order_preparations(cuda.voice.fit_context(dispatch))))
        dispatch.assert_awaited_once()
        self.wire.send_events.assert_not_awaited()
        self.assertIn("OSError", "".join(logs.output))
        self.assertNotIn("PRIVATE", "".join(logs.output))

    def test_preparation_uses_submission_snapshot_before_task_entry(self):
        import asyncio
        from unittest.mock import Mock
        from speech_to_speech.LLM.chat import make_user_message

        decider = Mock(threshold=0.5)
        decider.score.return_value = (0.1, 0)
        self.connect(load=Mock(return_value=decider))
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "decision_model": "enabled"})
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Follow", "u1"))
        cfg, owner = self.state.runtime_config, self.unit.session
        original = cfg.chat.copy(deep=True)
        tool = {"type": "function", "name": "follow", "parameters": {"type": "object", "properties": {}}}

        async def scenario():
            for change in ("revise", "withdraw", "cancel", "released", "settings", "handled", "same"):
                with self.subTest(change=change):
                    cfg.chat = original.copy(deep=True)
                    cfg.session.instructions = None
                    owner.released_at = None
                    before = dict(cfg._boubou_handled)
                    self.wire.reset_mock()
                    decider.score.reset_mock()
                    await self.route(self.unit, self.session, {
                        "type": "response.create", "event_id": "client",
                        "response": {"tools": [tool], "output_modalities": ["text"]},
                    }, self.wire)
                    task, = [t for t in asyncio.all_tasks() if t.get_coro().__name__ == "run_prepare"]
                    if change == "revise":
                        self.assertTrue(cfg.chat.replace_user_message_text("u1", "Never mind"))
                    elif change == "withdraw":
                        cfg.chat.add_item(make_user_message("Do not follow"))
                    elif change == "cancel":
                        self.unit.cancel_scope.cancel()
                    elif change == "released":
                        owner.released_at = 1
                    elif change == "settings":
                        cfg.session.instructions = "New rules"
                    elif change == "handled":
                        cfg._boubou_handled = {"other": 1}
                        before = dict(cfg._boubou_handled)
                    await asyncio.wait_for(task, 5)
                    emitted = [event.type for call in self.wire.send_events.await_args_list for event in call.args[0]]
                    if change == "same":
                        self.assertEqual(emitted, ["response.created"])
                        decider.score.assert_called_once()
                        self.assertFalse(self.prompts.empty())
                    else:
                        self.assertNotIn("response.created", emitted)
                        decider.score.assert_not_called()
                        self.assertTrue(self.prompts.empty())
                        self.assertEqual(cfg._boubou_handled, before)

        asyncio.run(scenario())

    def check_preparation_ownership(self, stage, change):
        import asyncio
        from queue import Queue
        from threading import Event
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        decider.score.return_value = (0.1, 0)
        self.connect("action", load=Mock(return_value=decider))
        self.unit.output_queue, self.unit.text_output_queue = Queue(), Queue()
        self.unit.response_playing = Event()
        self.wire.discard_pending_audio = Mock(return_value=0)
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "decision_model": "enabled"})
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("Follow", "u1"))
        tool = {"type": "function", "name": "follow", "parameters": {"type": "object", "properties": {}}}
        response = {"tools": [tool], "output_modalities": ["text"]}
        entered, release = Event(), Event()
        cancelled = []

        def score(*args):
            cancelled.append(args[-1]())
            return 0.1, 0

        original = score if stage == "score" else self.model.client.count_tokens

        def blocked(*args, **kwargs):
            entered.set()
            if not release.wait(5):
                raise AssertionError("preparation barrier timed out")
            if change == "count_error":
                raise RuntimeError("PRIVATE late count failure")
            return original(*args, **kwargs)

        async def scenario():
            async def dispatch(kind, **fields):
                await self.route(self.unit, self.session, {"type": kind, "event_id": "client", **fields}, self.wire)

            self.wire.reset_mock()
            target = decider if stage == "score" else self.model.client
            method = "score" if stage == "score" else "count_tokens"
            owner = self.unit.session
            with patch.object(target, method, side_effect=blocked):
                try:
                    await dispatch("response.create", response=response)
                    self.assertTrue(await asyncio.to_thread(entered.wait, 3), "preparation did not reach barrier")
                    pending = [task for task in asyncio.all_tasks() if task.get_coro().__name__ == "run_prepare"]
                    self.assertEqual(len(pending), 1)
                    if change in ("cancel", "count_error"):
                        await dispatch("response.cancel")
                    elif change == "released":
                        owner.released_at = 1
                    elif change == "replaced":
                        self.unit.session = SimpleNamespace(session_id=self.session, transport=self.wire, released_at=None)
                    elif change == "transcript":
                        self.state.runtime_config.chat.replace_user_message_text("u1", "Changed transcript")
                    self.assertTrue(self.prompts.empty())
                finally:
                    release.set()
                await asyncio.wait_for(asyncio.gather(*pending), 5)
            if stage == "score" and change == "cancel":
                self.assertEqual(cancelled, [True])

            emitted = [event for call in self.wire.send_events.await_args_list for event in call.args[0]]
            self.assertNotIn("response.created", [event.type for event in emitted])
            self.assertTrue(self.prompts.empty())
            self.assertFalse(self.state.in_response or self.state.response_pending)
            self.assertEqual(len(self.posts("/v1/responses")), 1)

            self.unit.session = owner
            owner.released_at = None
            self.wire.reset_mock()
            await dispatch("response.create", response={**response, "input": [self.user("Try again")]})
            pending = asyncio.all_tasks() - {asyncio.current_task()}
            await asyncio.wait_for(asyncio.gather(*pending), 5)
            emitted = [event for call in self.wire.send_events.await_args_list for event in call.args[0]]
            self.assertEqual([event.type for event in emitted], ["response.created"])
            self.assertEqual(self.events()[-1].response.status, "completed")

        asyncio.run(scenario())

    def test_ordered_cancellation_and_deferred_counts(self):
        import asyncio
        from threading import Event
        from unittest.mock import Mock

        tool = {"type": "function", "name": "follow", "parameters": {
            "type": "object", "properties": {}, "additionalProperties": False}}
        self.note_stops()
        for case in ("score", "count", "retry", "released", "replaced", "control"):
            with self.subTest(case=case):
                decider = Mock(threshold=0.5)
                decider.score.return_value = (0.1, 0)
                self.connect("action", load=Mock(return_value=decider))
                self.accept("session.update", "session.updated", session={
                    "type": "realtime", "tools": [], "decision_model": "enabled"})
                self.accept("conversation.item.create", "conversation.item.created", item=self.user("Prior", "u1"))
                cfg, owner = self.state.runtime_config, self.unit.session
                before = cfg.chat.to_responses_api_chat(), dict(cfg._boubou_handled)
                entered, release, entered_count, release_count = (Event() for _ in range(4))
                original_count = self.model.client.count_tokens

                def score(*args):
                    entered.set()
                    if not release.wait(5):
                        raise AssertionError("score barrier timed out")
                    return (0.1, 0)

                def count(**body):
                    text = json.dumps(body)
                    if ((case == "count" and "Old input" in text)
                            or (case == "retry" and "Retry input" in text)
                            or (case in ("released", "replaced", "control") and "Deferred setting" in text)):
                        entered_count.set()
                        if not release_count.wait(5):
                            raise AssertionError("count barrier timed out")
                    return original_count(**body)

                async def scenario():
                    async def dispatch(kind, **fields):
                        await self.route(self.unit, self.session, {
                            "type": kind, "event_id": "client", **fields}, self.wire)

                    def emitted():
                        return [event.type for call in self.wire.send_events.await_args_list for event in call.args[0]]

                    async def barrier(event):
                        self.assertTrue(await asyncio.to_thread(event.wait, 3), "barrier not reached")

                    self.wire.reset_mock()
                    with patch.object(decider, "score", side_effect=score), \
                         patch.object(self.model.client, "count_tokens", side_effect=count):
                        try:
                            await dispatch("response.create", response={
                                "input": [self.user("Old input")], "tools": [tool], "output_modalities": ["text"]})
                            pending = asyncio.all_tasks() - {asyncio.current_task()}
                            await barrier(entered)
                            if case == "count":
                                release.set()
                                await barrier(entered_count)
                            if case != "retry":
                                await asyncio.wait_for(dispatch("session.update", session={
                                    "type": "realtime", "instructions": "Deferred setting"}), 1)
                            await asyncio.wait_for(dispatch("response.cancel"), 1)
                            self.assertEqual(emitted(), [])
                            self.assertTrue(self.prompts.empty())
                            if case == "retry":
                                await asyncio.wait_for(dispatch("response.create", response={
                                    "input": [self.user("Retry input")], "tools": [],
                                    "tool_choice": "none", "output_modalities": ["text"]}), 1)
                                release.set()
                                await barrier(entered_count)
                                await asyncio.wait_for(dispatch("response.cancel"), 1)
                            elif case in ("released", "replaced", "control"):
                                release.set()
                                await barrier(entered_count)
                                if case == "released":
                                    owner.released_at = 1
                                    self.unit.cancel_scope.cancel()
                                elif case == "replaced":
                                    self.unit.session = SimpleNamespace(
                                        session_id=self.session, transport=self.wire, released_at=None)
                            release.set()
                            release_count.set()
                            results = await asyncio.wait_for(asyncio.gather(*pending, return_exceptions=True), 5)
                            for result in results:
                                if case == "released" and isinstance(result, asyncio.CancelledError):
                                    continue
                                if isinstance(result, BaseException):
                                    raise result
                        finally:
                            release.set()
                            release_count.set()

                    expected = [] if case in ("retry", "released", "replaced") else ["session.updated"]
                    self.assertEqual(emitted(), expected)
                    self.assertEqual((cfg.chat.to_responses_api_chat(), dict(cfg._boubou_handled)), before)
                    self.assertTrue(self.prompts.empty())
                    self.assertFalse(self.state.in_response or self.state.response_pending)
                    self.assertEqual(len(self.posts("/v1/responses")), 1)
                    self.unit.session = owner
                    owner.released_at = None
                    self.wire.reset_mock()
                    await dispatch("response.create", response={
                        "input": [self.user("Fresh input")], "tools": [], "tool_choice": "none",
                        "output_modalities": ["text"]})
                    pending = asyncio.all_tasks() - {asyncio.current_task()}
                    if pending:
                        await asyncio.wait_for(asyncio.gather(*pending), 5)
                    self.assertEqual(emitted(), ["response.created"])
                    self.assertEqual(self.events()[-1].response.status, "completed")
                    sent = json.dumps(self.posts("/v1/responses")[-1])
                    self.assertIn("Fresh input", sent)
                    self.assertNotIn("Old input", sent)
                    self.assertNotIn("Retry input", sent)
                    self.assertEqual(sent.count("The user stopped"), 1)

                asyncio.run(scenario())

    def test_a_cancel_after_five_updates_does_not_wait_for_their_counts(self):
        import asyncio
        from queue import Queue
        from threading import Event
        from unittest.mock import Mock

        decider = Mock(threshold=0.5)
        decider.score.return_value = (0.1, 0)
        self.connect("action", load=Mock(return_value=decider))
        self.unit.output_queue, self.unit.text_output_queue = Queue(), Queue()
        self.unit.response_playing = Event()
        self.wire.discard_pending_audio = Mock(return_value=0)
        self.accept("session.update", "session.updated", session={
            "type": "realtime", "tools": [], "decision_model": "enabled"})
        tool = {"type": "function", "name": "follow", "parameters": {"type": "object", "properties": {}}}
        release, original = Event(), self.model.client.count_tokens

        def count(**body):
            if "Setting 1" in json.dumps(body):
                release.wait(4)
            return original(**body)

        def emitted():
            return [event for call in self.wire.send_events.await_args_list for event in call.args[0]]

        async def scenario():
            async def dispatch(kind, **fields):
                await self.route(self.unit, self.session, {"type": kind, "event_id": "client", **fields}, self.wire)

            async def app():
                await dispatch("response.create", response={
                    "input": [self.user("Old input")], "tools": [tool], "output_modalities": ["text"]})
                for number in range(1, 6):
                    await dispatch("session.update", session={
                        "type": "realtime", "instructions": f"Setting {number}"})
                await dispatch("response.cancel")
                await dispatch("response.create", response={
                    "input": [self.user("Fresh input")], "tools": [], "output_modalities": ["text"]})

            self.wire.reset_mock()
            with patch.object(self.model.client, "count_tokens", side_effect=count):
                try:
                    sending = asyncio.create_task(app())
                    async with asyncio.timeout(3):
                        while len(emitted()) < 2:
                            await asyncio.sleep(0.01)
                    created, done = emitted()
                    self.assertEqual((created.type, done.type, done.response.status),
                                     ("response.created", "response.done", "cancelled"))
                    self.assertEqual(done.response.id, created.response.id)
                    self.assertTrue(self.prompts.empty())
                finally:
                    release.set()
                await sending
                await asyncio.gather(*asyncio.all_tasks() - {asyncio.current_task()})
            self.assertEqual([event.type for event in emitted()[2:]],
                             ["session.updated"] * 5 + ["response.created"])
            self.assertEqual([event.session.instructions for event in emitted()[2:7]],
                             [f"Setting {number}" for number in range(1, 6)])

        asyncio.run(scenario())
        self.assertEqual(self.events()[-1].response.status, "completed")
        self.assertIn("Fresh input", json.dumps(self.posts("/v1/responses")[-1]))

    def test_cancel_during_scoring_does_not_create_a_response(self):
        self.check_preparation_ownership("score", "cancel")

    def test_cancel_during_count_ignores_late_failure(self):
        with self.assertNoLogs(level="WARNING"):
            self.check_preparation_ownership("count", "count_error")

    def test_released_session_during_scoring_cannot_create_a_response(self):
        self.check_preparation_ownership("score", "released")

    def test_replaced_session_during_count_cannot_create_a_response(self):
        self.check_preparation_ownership("count", "replaced")

    def test_changed_transcript_during_scoring_cannot_create_a_response(self):
        self.check_preparation_ownership("score", "transcript")

    def test_a_request_waits_for_a_history_summary_unless_something_else_changes(self):
        import asyncio
        import time
        from threading import Event
        from unittest.mock import Mock
        from speech_to_speech.LLM.chat import make_user_message

        tool = {"type": "function", "name": "follow", "parameters": {
            "type": "object", "properties": {}, "additionalProperties": False}}
        raw = {"type": "response.create", "event_id": "client", "response": {
            "input": [self.user("Follow me")], "tools": [tool], "output_modalities": ["text"]}}
        created, refused, quiet = ["response.created"], ["error"], []
        for change, expected in (
            ("none", created), ("late swap", created), ("add", refused), ("delete", refused),
            ("delete after swap", refused), ("settings", refused), ("speech", refused),
            ("cancel", quiet), ("released", quiet),
        ):
            with self.subTest(change=change):
                decider = Mock(threshold=0.5)
                decider.score.return_value = (0.9, 0)
                self.connect("action", load=Mock(return_value=decider))
                self.accept("session.update", "session.updated", session={
                    "type": "realtime", "tools": [], "decision_model": "enabled"})
                cfg = self.state.runtime_config
                chat = cfg.chat
                chat.size = 30  # As for a vision model on a Mac. This one sets no limit.
                self.addCleanup(self.finish_summary, chat)
                last = f"u{chat.size}"
                for n in range(chat.size + 1):
                    self.accept("conversation.item.create", "conversation.item.created",
                                item=self.user(f"Old line {n}", f"u{n}"))
                self.accept("response.create", "response.created", response={
                    "tools": [], "output_modalities": ["text"]})
                entered, release = Event(), Event()
                create, swap = self.model.client.responses.create, chat._apply_compaction

                def held(**request):
                    if not request.get("stream"):  # Only the summary.
                        entered.set()
                        if not release.wait(5):
                            raise AssertionError("summary barrier timed out")
                    return create(**request)

                def late(*args):
                    time.sleep(0.2)  # The model is free by now, but the old turns are still in the history.
                    swap(*args)

                async def scenario():
                    self.wire.reset_mock()
                    await self.route(self.unit, self.session, raw, self.wire)
                    task, = asyncio.all_tasks() - {asyncio.current_task()}
                    if change == "add":
                        chat.add_item(make_user_message("Wait"))
                    elif change == "delete":
                        chat.delete_item(last)
                    elif change == "settings":
                        cfg.session.instructions = "New rules"
                    elif change == "speech":
                        self.automatic("Wait")
                    elif change == "cancel":
                        await self.route(self.unit, self.session, {"type": "response.cancel"}, self.wire)
                        await asyncio.wait_for(task, 3)  # The summary still runs.
                    elif change == "released":
                        self.unit.session.released_at = 1
                    release.set()
                    if change == "delete after swap":
                        chat._compact_thread.join(5)  # The request cannot look in between.
                        chat.delete_item(last)
                    await asyncio.wait_for(task, 5)

                with patch.object(self.model.client.responses, "create", side_effect=held), \
                     patch.object(chat, "_apply_compaction", late if change == "late swap" else swap):
                    try:
                        self.events()  # The end of this reply starts the summary.
                        self.assertTrue(entered.wait(3), "summary did not start")
                        asyncio.run(scenario())
                    finally:
                        release.set()

                emitted = [event for call in self.wire.send_events.await_args_list for event in call.args[0]]
                self.assertEqual([event.type for event in emitted], expected)
                if expected is not created:
                    for event in emitted:
                        self.assertEqual((event.error.code, event.error.param, event.error.event_id),
                                         ("invalid_value", "response", "client"))
                    decider.score.assert_not_called()
                    continue
                count = self.posts("/v1/responses/input_tokens")[-1]
                self.assertEqual(self.events()[-1].response.status, "completed")
                generation = self.posts("/v1/responses")[-1]
                self.assertEqual(count, {key: value for key, value in generation.items()
                                         if key not in ("stream", "temperature", "max_output_tokens")})
                sent = json.dumps(generation)
                self.assertNotIn("Old line 0", sent)
                for text in ("asked", "said", f"Old line {chat.size}", "Follow me"):
                    self.assertIn(text, sent)
                decider.score.assert_called_once()

    def end_input_on_request(self):
        """Install the hook until the test ends. Return the real voice detector, without its model."""
        from unittest.mock import MagicMock, Mock
        from speech_to_speech.api.openai_realtime import websocket_router
        from speech_to_speech.api.openai_realtime.runtime_config import RuntimeConfig
        from speech_to_speech.api.openai_realtime.service import RealtimeService
        from speech_to_speech.LLM.audio_input_notifier import AudioInputNotifier
        from speech_to_speech.STT.transcription_notifier import TranscriptionNotifier

        torch = MagicMock()
        torch.hub.load.return_value = Mock(), None
        self.enterContext(patch.dict(sys.modules, torch=torch))
        from speech_to_speech.VAD.vad_handler import VADHandler

        for owner, name in ((websocket_router, "_dispatch_client_event"), (VADHandler, "process"),
                            (VADHandler, "on_session_end"), (RealtimeService, "dispatch_pipeline_event"),
                            (RealtimeService, "unregister"), (RealtimeService, "handle_audio_commit"),
                            (RealtimeService, "build_session_created"), (RealtimeService, "build_session_updated"),
                            (RuntimeConfig, "create_response_enabled"), (RuntimeConfig, "apply_session_update"),
                            (TranscriptionNotifier, "process_pipeline_event"),
                            (AudioInputNotifier, "process_pipeline_event")):
            self.enterContext(patch.object(owner, name, getattr(owner, name)))
        cuda.voice.end_input_on_request()
        return VADHandler

    def connect_speech(self, detector, load=None):
        """Connect with turn detection off and scripted recognition. Return the two steps that follow a commit."""
        from queue import Queue
        from threading import Event
        from speech_to_speech.pipeline.messages import PIPELINE_END, Transcription
        from speech_to_speech.pipeline.speculative_turns import SpeculativeTurnTracker
        from speech_to_speech.STT.base_stt_handler import BaseSTTHandler
        from speech_to_speech.STT.transcription_notifier import TranscriptionNotifier

        class Ears(BaseSTTHandler):
            def setup(self, results):
                self.results, self.speculative_turns = iter(results), tracker

            def process(self, audio):
                result = next(self.results)
                if isinstance(result, Exception):
                    raise result
                yield Transcription(text=result, turn_id=audio.turn_id, turn_revision=audio.turn_revision)

        tracker, listen, recorded, heard, text = SpeculativeTurnTracker(), Event(), Queue(), Queue(), Queue()
        listen.set()
        self.connect("action" if load else "context", load, tracker=tracker)
        self.unit.input_queue = Queue()
        vad = detector(Event(), self.unit.input_queue, recorded, setup_kwargs=dict(
            should_listen=listen, speculative_turns=tracker, text_output_queue=text, smart_turn=False))

        def publish():
            events = []
            while not text.empty():
                events += self.service.dispatch_pipeline_event(self.session, text.get_nowait())
            return [event.type for event in events]

        def record():
            self.unit.input_queue.put(PIPELINE_END)
            vad.run()
            return publish()

        def transcribe(*results):
            Ears(Event(), recorded, heard, setup_args=(results,)).run()
            TranscriptionNotifier(Event(), heard, Queue(), setup_kwargs={"text_output_queue": text}).run()
            return publish()

        self.accept("session.update", "session.updated", session={
            "type": "realtime", "audio": {"input": {"turn_detection": None}}})
        return record, transcribe

    def test_speech_keeps_its_pitch_length_and_treble(self):
        checked = subprocess.run([sys.executable, "-I", "-B", Path(__file__).with_name("speech_receipts.py"),
                                  cuda.voice.__file__], capture_output=True, text=True, timeout=120)
        self.assertEqual(checked.returncode, 0, checked.stderr)

    def test_the_published_example_messages_are_what_a_session_sends(self):
        checked = subprocess.run([sys.executable, "-I", "-B", Path(__file__).with_name("realtime_examples.py"),
                                  cuda.__file__], capture_output=True, text=True, timeout=120)
        self.assertEqual(checked.returncode, 0, checked.stderr)

    def test_a_session_reports_the_audio_settings_in_use(self):
        from queue import Queue
        from threading import Event
        import audio_receipts
        from speech_to_speech.api.openai_realtime.handlers import audio
        from speech_to_speech.arguments_classes.vad_arguments import VADHandlerArguments
        from speech_to_speech.pipeline.speculative_turns import SpeculativeTurnTracker

        for owner, name in ((audio, "StreamingPcm16Resampler"), (audio.AudioHandler, "encode_audio_chunk")):
            self.enterContext(patch.object(owner, name, getattr(owner, name)))
        cuda.voice._send_at_24k()
        detector, tracker, packaged = self.end_input_on_request(), SpeculativeTurnTracker(), VADHandlerArguments()
        self.connect(tracker=tracker)
        self.unit.input_queue = Queue()
        vad = detector(Event(), self.unit.input_queue, Queue(), setup_kwargs=dict(
            should_listen=Event(), speculative_turns=tracker, smart_turn=False, thresh=packaged.thresh,
            min_silence_ms=packaged.min_silence_ms, speech_pad_ms=packaged.speech_pad_ms))

        def update(audio):
            (event,) = self.send("session.update", session={"type": "realtime", "audio": audio})
            return event

        audio_receipts.check(self.service, self.session, vad, update)

    def test_a_turn_the_client_ends_has_the_published_limits(self):
        import base64

        spec = json.loads((Path(__file__).parents[1] / "server/http/openapi.json").read_text("utf-8"))
        published = spec["components"]["schemas"]["RealtimeCapability"]["properties"]
        longest, shortest = (published[name]["const"] for name in ("max_turn_seconds", "min_input_ms"))
        detector = self.end_input_on_request()
        for rate, audio_format in ((16000, None), (24000, {"type": "audio/pcm", "rate": 24000})):
            for samples, code in (((shortest - 1) * rate // 1000, "input_audio_buffer_commit_empty"),
                                  (shortest * rate // 1000, None), (longest * rate, None),
                                  (longest * rate + 1, "input_audio_buffer_too_long")):
                with self.subTest(rate=rate, samples=samples):
                    self.connect_speech(detector)
                    self.accept("session.update", "session.updated", session={
                        "type": "realtime", "audio": {"input": {"format": audio_format}}})
                    audio = base64.b64encode(b"\1\0" * samples).decode()
                    sent = self.send("input_audio_buffer.append", audio=audio)
                    if code != "input_audio_buffer_too_long":
                        sent += self.send("input_audio_buffer.commit")
                    self.assertEqual([event.error.code for event in sent], [code] if code else [])

    def test_a_reply_waits_for_the_transcript_of_committed_speech(self):
        import asyncio
        import base64
        from unittest.mock import Mock

        audio = base64.b64encode(b"\1\0" * 2048).decode()
        tool = {"type": "function", "name": "follow", "parameters": {
            "type": "object", "properties": {}, "additionalProperties": False}}
        text = {"output_modalities": ["text"]}
        detector = self.end_input_on_request()
        self.note_stops()
        for case in ("commit", "committed", "decision", "long", "empty", "failed", "cancel", "disconnect"):
            with self.subTest(case=case):
                decider = Mock(threshold=0.5)
                decider.score.return_value = (0.9, 0)
                record, transcribe = self.connect_speech(
                    detector, Mock(return_value=decider) if case == "decision" else None)
                if case == "decision":
                    self.accept("session.update", "session.updated", session={
                        "type": "realtime", "tools": [], "decision_model": "enabled"})
                self.accept("conversation.item.create", "conversation.item.created", item=self.user("Earlier."))

                def counts():
                    return self.posts("/v1/responses/input_tokens")

                async def send(kind, **fields):
                    await asyncio.wait_for(self.route(self.unit, self.session, {
                        "type": kind, "event_id": "client", **fields}, self.wire), 1)

                def sent():
                    return [event for call in self.wire.send_events.await_args_list for event in call.args[0]]

                async def settle():
                    await asyncio.wait_for(asyncio.gather(
                        *asyncio.all_tasks() - {asyncio.current_task()}, return_exceptions=True), 5)

                async def scenario():
                    self.wire.reset_mock()
                    counted = len(counts())
                    await send("input_audio_buffer.append", audio=audio)
                    await send("input_audio_buffer.commit")
                    if case != "commit":
                        self.assertIn("input_audio_buffer.committed", record())
                    await send("response.create", response={**text, "tools": [tool]} if case == "decision" else text)
                    await asyncio.sleep(0.05)
                    self.assertEqual((sent(), len(counts()), self.prompts.empty()), ([], counted, True))
                    if case == "commit":
                        record()
                    elif case in ("cancel", "disconnect"):
                        if case == "cancel":
                            await send("response.cancel")
                        else:  # The router cancels the scope of a released session.
                            self.unit.session.released_at = 1
                            self.unit.cancel_scope.cancel()
                        await settle()
                        self.assertFalse(hasattr(self.unit.session, "_boubou_preparation_cleanup"))
                        transcribe("Withdrawn.")
                        self.assertEqual((sent(), len(counts()), self.prompts.empty()), ([], counted, True))
                        if case == "disconnect":
                            return
                        await send("input_audio_buffer.append", audio=audio)
                        await send("input_audio_buffer.commit")
                        await send("response.create", response=text)
                        record()
                    result = {"long": "a" * 9000, "empty": "", "failed": RuntimeError("PRIVATE")}.get(
                        case, "New words.")
                    self.assertEqual(transcribe(result)[-1], "conversation.item.input_audio_transcription." + (
                        "failed" if case == "failed" else "completed"))
                    await settle()

                asyncio.run(scenario())
                if case == "disconnect":
                    continue
                event, = sent()
                if case == "long":  # The words are counted before the reply starts.
                    self.assertEqual((event.type, event.error.code), ("error", "input_too_long"))
                    self.assertTrue(self.prompts.empty())
                    continue
                self.assertEqual(event.type, "response.created")
                self.assertEqual(self.events()[-1].response.status, "completed")
                self.assertTrue(self.prompts.empty())
                for path in ("/v1/responses/input_tokens", "/v1/responses"):
                    body = json.dumps(self.posts(path)[-1]["input"])
                    self.assertIn("Earlier.", body)
                    self.assertEqual("New words." in body, case not in ("empty", "failed"), path)
                    self.assertEqual(body.count("The user stopped"), case == "cancel", path)

    def test_a_reply_as_large_as_the_context_is_refused_by_name(self):
        self.connect()
        self.accept("session.update", "session.updated", session={"type": "realtime", "max_output_tokens": 100})
        config = self.state.runtime_config
        before = config.session.model_dump(), config.chat.to_responses_api_chat()
        tool = {"type": "function", "name": "lookup", "parameters": {"type": "object", "properties": {}}}
        for kind, field, fields in (
                ("session.update", "session", {"type": "realtime", "instructions": "Rhyme."}),
                ("response.create", "response", {"input": [self.user("Hello")]}),
                ("response.create", "response", {"conversation": "none", "input": [self.user("Hello")]}),
                ("response.create", "response", {"tools": [tool], "tool_choice": "required"})):
            for size in (8192, 30000):
                with self.subTest(kind=kind, size=size, fields=fields):
                    event, = self.send(kind, **{field: {**fields, "max_output_tokens": size}})
                    self.assertEqual((event.type, event.error.code, event.error.param, event.error.event_id),
                                     ("error", "invalid_value", field + ".max_output_tokens", "client"))
                    self.assertIn("8192", event.error.message)
                    self.assertEqual((config.session.model_dump(), config.chat.to_responses_api_chat()), before)
                    self.assertTrue(self.prompts.empty())
        self.refuse("response.create", "response", response={"max_output_tokens": 8191})
        self.accept("response.create", "response.created", response={"input": [self.user("Hello")]})
        self.reply()
        self.assertEqual(self.posts("/v1/responses")[-1]["max_output_tokens"], 100)

    def test_a_failed_count_applies_the_event(self):
        self.connect("count-error")
        with self.assertLogs(level="WARNING") as logs:
            self.accept("conversation.item.create", "conversation.item.created", item=self.user("e" * 10000))
        self.assertIn("without a context check", "\n".join(logs.output))
        self.assertNotIn("PRIVATE", "\n".join(logs.output))
        self.assertEqual(len(self.posts("/v1/responses/input_tokens")), 1)  # No retry.

    def test_the_launch_context_applies_when_the_server_reports_none(self):
        self.connect("no-props")
        self.accept("conversation.item.create", "conversation.item.created", item=self.user("e" * 10000))
        self.refuse("response.create", "response", response={"max_output_tokens": 30000})
        self.assertEqual(len(self.posts("/props")), 1)  # Read once.

    def test_link_and_models_that_cannot_count_skip_the_check(self):
        import asyncio
        from unittest.mock import AsyncMock
        from speech_to_speech.api.openai_realtime import server, websocket_router

        for link_key in (None, "0" * 32):
            with (patch.object(server, "create_app", server.create_app),
                  patch.object(websocket_router, "create_app", websocket_router.create_app),
                  patch.object(websocket_router, "_dispatch_client_event", websocket_router._dispatch_client_event),
                  patch.object(cuda.voice, "link_speech"), patch.object(cuda.voice, "print_literally"),
                  patch.object(cuda.voice, "notice_stops", wraps=cuda.voice.notice_stops) as stops,
                  patch.object(cuda.voice, "fit_context", wraps=cuda.voice.fit_context) as guard):
                cuda.voice.wait_for_speech(b"a" * 64, link_key)
            self.assertIs(stops.call_args.kwargs["link"], bool(link_key))
            self.assertEqual(guard.call_count, 0 if link_key else 1)
        # The macOS MLX model has no client. Windows has one that cannot count.
        prompts, dispatch = object(), AsyncMock()
        raw = {"type": "conversation.item.create", "item": self.user("f" * 100000)}
        for model in (SimpleNamespace(queue_in=prompts),
                      SimpleNamespace(queue_in=prompts, client=SimpleNamespace(), stream=True, _tool_call=None)):
            unit = SimpleNamespace(text_prompt_queue=prompts, handlers=[model])
            asyncio.run(cuda.voice.fit_context(dispatch)(unit, "session", raw, "wire"))
            dispatch.assert_awaited_once_with(unit, "session", raw, "wire", transport_kind="websocket")
            dispatch.reset_mock()


if __name__ == "__main__":
    unittest.main()
