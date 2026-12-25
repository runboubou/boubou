"""Portable tests for private candidate and model staging."""

import hashlib
import json
from pathlib import Path
import socket
import tempfile
import time
import unittest
import wave
from unittest.mock import patch

import smoke_transcription_deadline as assay
import smoke_transcription_api as shared


def receipt(path, content, **fields):
    return {"path": path, "size": len(content), "sha256": hashlib.sha256(content).hexdigest(), **fields}


class Fixtures(unittest.TestCase):
    def test_pcm_fingerprint_and_invalid_inputs(self):
        import array
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "fixture.wav"

            def write(samples, *, channels=1, rate=16000):
                with wave.open(str(path), "wb") as wav:
                    wav.setnchannels(channels)
                    wav.setsampwidth(2)
                    wav.setframerate(rate)
                    wav.writeframes(samples)

            write(b"\x00\x40\x00\xc0")
            data, digest = assay.fixture_wav(path)
            self.assertEqual(data, path.read_bytes())
            self.assertEqual(digest, hashlib.sha256(array.array("f", [0.5, -0.5]).tobytes()).hexdigest())
            for samples, channels, rate in ((b"\0\0", 1, 16000),
                                             (b"\0\x40" * 2, 2, 16000),
                                             (b"\0\x40", 1, 8000)):
                write(samples, channels=channels, rate=rate)
                with self.assertRaises(shared.SmokeError):
                    assay.fixture_wav(path)


class RecoveryDeadline(unittest.TestCase):
    def run_observations(self, observations):
        clock = [100.0]
        observations = iter(observations)

        def capability(*_args):
            elapsed, state = next(observations)
            clock[0] = 100.0 + elapsed
            return state

        with patch.object(assay.time, "monotonic", side_effect=lambda: clock[0]), \
                patch.object(assay.time, "sleep", side_effect=lambda delay: clock.__setitem__(0, clock[0] + delay)), \
                patch.object(assay, "capability", side_effect=capability):
            assay.wait_recovery(1, "key", "profile", "platform", "mode", 100.0)

    def test_last_accepted_unavailable_and_late_recovery(self):
        self.run_observations([(12.05, "unavailable"), (359.0, "idle")])

    def test_unavailable_just_after_tolerance_is_rejected(self):
        with self.assertRaisesRegex(shared.SmokeError, "unavailable state timed out"):
            self.run_observations([(12.051, "unavailable")])

    def test_late_idle_without_unavailable_is_rejected(self):
        with self.assertRaisesRegex(shared.SmokeError, "unavailable state timed out"):
            self.run_observations([(12.051, "idle")])

    def test_busy_past_tolerance_is_rejected(self):
        with self.assertRaisesRegex(shared.SmokeError, "unavailable state timed out"):
            self.run_observations([(12.051, "busy")])


class SocketAndTrace(unittest.TestCase):
    def exchange(self, reply):
        left, right = socket.socketpair()
        self.addCleanup(left.close)
        self.addCleanup(right.close)
        right.sendall(reply)
        right.shutdown(socket.SHUT_WR)
        return left

    def test_no_reply_rejects_headers_and_eof(self):
        for payload in (b"", b"HTTP/1.1 200 OK\r\n"):
            sock = self.exchange(payload)
            with self.assertRaises(shared.SmokeError):
                assay.no_reply(sock)

    def test_response_requires_complete_single_bounded_reply(self):
        body = b'{"text":"hello"}'
        prefix = b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\n"
        self.assertEqual(assay.response(self.exchange(prefix + body), time.monotonic() + 1), "hello")
        for reply in (prefix + body[:-1], prefix + body + prefix + body,
                      b"HTTP/1.1 200 OK\r\n\r\n" + body,
                      b"HTTP/1.1 500 Error\r\nContent-Length: 16\r\n\r\n" + body):
            with self.assertRaises(shared.SmokeError):
                assay.response(self.exchange(reply), time.monotonic() + 1)

    def test_timeout_requires_the_gateways_own_answer(self):
        def answer(status, body):
            return self.exchange(b"HTTP/1.1 %s\r\nContent-Length: %d\r\n\r\n%s" % (status, len(body), body))

        timeout = b'{"error":{"code":"runner_timeout"}}'
        assay.timed_out(answer(b"504 Gateway Timeout", timeout), time.monotonic() + 1)
        for status, body in ((b"200 OK", b'{"text":"hello"}'), (b"503 Service Unavailable", timeout),
                             (b"504 Gateway Timeout", b'{"error":{"code":"runner_unavailable"}}')):
            with self.assertRaises(shared.SmokeError):
                assay.timed_out(answer(status, body), time.monotonic() + 1)

    def test_response_has_absolute_deadline(self):
        left, right = socket.socketpair()
        self.addCleanup(left.close)
        self.addCleanup(right.close)
        with self.assertRaises(shared.SmokeError):
            assay.response(left, time.monotonic() - 1)

    def test_cleanup_rejects_forced_kill(self):
        with tempfile.TemporaryDirectory() as temporary, \
             patch.object(assay, "trace", return_value=([], [{"pid": 123}])), \
             patch.object(assay, "group_gone", side_effect=[False, True]), \
             patch.object(assay.time, "monotonic", side_effect=[0, 21, 21, 21]), \
             patch.object(assay.os, "killpg") as kill:
            with self.assertRaises(shared.SmokeError):
                assay.cleanup_groups(Path(temporary), 50)
            kill.assert_called_once()

    def test_marker_check_excludes_other_fixture(self):
        assay.markers("Hello, dinner is ready.", ["hello", "dinner"], ["purple"])
        with self.assertRaises(shared.SmokeError):
            assay.markers("hello dinner purple", ["hello", "dinner"], ["purple"])

    def test_trace_rejects_replay_and_surviving_worker(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            def emit(index, kind, generation, label=None, **extra):
                event = dict(event=kind, generation=generation, fixture=label,
                             pid=100 + index, monotonic_ns=index, **extra)
                (directory / f"event-{index}.json").write_text(json.dumps(event))
            emit(1, "boot", "old", ppid=50, sid=50)
            emit(2, "enter", "old", "A")
            emit(3, "boot", "new", ppid=50, sid=50, prior_group_gone=True)
            emit(4, "enter", "new", "B")
            assay.check_trace(directory, 50, "old", final=True)
            emit(5, "enter", "new", "A")
            with self.assertRaises(shared.SmokeError):
                assay.check_trace(directory, 50, "old", final=True)
            (directory / "event-5.json").unlink()
            emit(3, "boot", "new", ppid=50, sid=50, prior_group_gone=False)
            with self.assertRaises(shared.SmokeError):
                assay.check_trace(directory, 50, "old", final=True)


class Staging(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.workspace = self.root / "workspace"
        self.workspace.mkdir()
        self.seed = self.root / "seed"
        (self.seed / "qwen/hub").mkdir(parents=True)
        (self.seed / "qwen/hub/model").write_bytes(b"model")
        self.runner = self.root / "runner.tar.gz"
        self.runner.write_bytes(b"runner")
        self.runtime = {"size": 6, "sha256": hashlib.sha256(b"runner").hexdigest(), "min_glibc": "2.39"}
        self.records = [receipt("hub/model", b"model", profiles=[shared.LINUX_PROFILE]),
                        receipt("licenses/license", b"license")]
        (self.seed / "qwen/licenses").mkdir()
        (self.seed / "qwen/licenses/license").write_bytes(b"license")
        self.locks = ("a" * 64, "b" * 64)

    def verify(self, archive, destination, platform, version, source, locks):
        self.assertEqual((archive, platform, version, source, locks),
                         (self.root / "native.tar.gz", "linux-x64", "1", "c" * 40, self.locks))
        candidate = destination / "verified"
        (candidate / "qwen").mkdir(parents=True)
        (candidate / "qwen/runtime.json").write_text(json.dumps(self.runtime))
        (candidate / "qwen/models.json").write_text(json.dumps(self.records))
        (candidate / "boubou").write_bytes(b"binary")
        return candidate

    def stage(self):
        with patch.object(assay.native, "verify", side_effect=self.verify):
            return assay.stage(self.root / "native.tar.gz", self.runner, self.seed, self.workspace,
                               platform="linux-x64", version="1", source="c" * 40,
                               manifest_digests=self.locks, mode="full")

    def test_copies_verified_runner_and_selected_models(self):
        candidate, cache, profile = self.stage()
        self.assertEqual(profile, shared.LINUX_PROFILE)
        self.assertEqual((candidate / "boubou").read_bytes(), b"binary")
        self.assertEqual((cache / "qwen/hub/model").read_bytes(), b"model")
        self.assertNotEqual((cache / "qwen/hub/model").stat().st_ino, (self.seed / "qwen/hub/model").stat().st_ino)
        self.assertEqual((cache / "qwen/licenses/license").read_bytes(), b"license")
        self.assertEqual((cache / "qwen/runtimes" / self.runtime["sha256"] / "runner.tar.gz").read_bytes(), b"runner")

    def test_rejects_bad_runner_or_model_digest_and_symlink(self):
        for failure in ("runner", "model", "directory", "file"):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as work:
                self.workspace = Path(work)
                model = self.seed / "qwen/hub/model"
                if failure == "runner":
                    self.runner.write_bytes(b"broken")
                elif failure == "model":
                    model.write_bytes(b"wrong")
                elif failure == "directory":
                    (self.seed / "qwen/hub").rename(self.seed / "qwen/real")
                    (self.seed / "qwen/hub").symlink_to("real")
                else:
                    model.unlink()
                    model.symlink_to(self.runner)
                with self.assertRaises((shared.SmokeError, OSError)):
                    self.stage()
                if failure == "runner":
                    self.runner.write_bytes(b"runner")
                elif failure == "directory":
                    (self.seed / "qwen/hub").unlink()
                    (self.seed / "qwen/real").rename(self.seed / "qwen/hub")
                else:
                    model.unlink()
                    model.write_bytes(b"model")

    def test_candidate_failure_prevents_staging(self):
        with patch.object(assay.native, "verify", side_effect=shared.SmokeError("bad candidate")):
            with self.assertRaises(shared.SmokeError):
                assay.stage(self.root / "native.tar.gz", self.runner, self.seed, self.workspace,
                            platform="linux-x64", version="1", source="c" * 40,
                            manifest_digests=self.locks, mode="full")
        self.assertFalse((self.workspace / "cache").exists())

    def test_full_selection_rejects_unsafe_and_conflicting_receipts(self):
        for path in ("../escape", "/absolute", "hub//model", "hub/./model", "hub\\model"):
            with self.subTest(path=path), self.assertRaises(shared.SmokeError):
                assay.full_models([receipt(path, b"x")], shared.LINUX_PROFILE)
        with self.assertRaises(shared.SmokeError):
            assay.full_models([self.records[0], receipt("hub/model", b"other")], shared.LINUX_PROFILE)
        records = [receipt("smart-turn/data", b"x"), receipt("ignored", b"x", profile="other"),
                   receipt("ignored2", b"x", profile=shared.LINUX_PROFILE, profiles=["other"])]
        self.assertEqual(set(assay.full_models(records, shared.LINUX_PROFILE)), {"smart-turn/data"})

    def test_service_can_expose_cli_pid_without_changing_default(self):
        import os
        import socket
        import sys

        executable = self.root / "fake-service"
        executable.write_text(f"#!{sys.executable}\nimport sys,time\n"
                              "print('Ready. Serving', file=sys.stderr, flush=True)\n"
                              "time.sleep(30)\n")
        executable.chmod(0o755)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        with patch.object(shared, "ready_port", return_value=port), \
             patch.object(shared, "private_key", return_value="key"):
            with shared.service(executable, self.root, True, include_pid=True) as result:
                self.assertEqual(result[:2], (port, "key"))
                self.assertEqual(os.getsid(result[2]), result[2])
            with shared.service(executable, self.root, True) as result:
                self.assertEqual(result, (port, "key"))

    def test_service_api_argument_is_optional_without_starting_process(self):
        for api, expected in ((None, False), ("transcription", True)):
            with self.subTest(api=api), patch.object(shared.subprocess, "Popen", side_effect=RuntimeError("stop")) as popen:
                with self.assertRaises(RuntimeError):
                    with shared.service(Path("/candidate/boubou"), self.root, True, api=api):
                        pass
                args = popen.call_args.args[0]
                self.assertEqual("--apis" in args, expected)
                if expected:
                    self.assertEqual(args[args.index("--apis") + 1], api)


if __name__ == "__main__":
    unittest.main()
