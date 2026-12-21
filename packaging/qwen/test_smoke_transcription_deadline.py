"""Portable tests for private candidate and model staging."""

import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import smoke_transcription_deadline as assay
import smoke_transcription_api as shared


def receipt(path, content, **fields):
    return {"path": path, "size": len(content), "sha256": hashlib.sha256(content).hexdigest(), **fields}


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
