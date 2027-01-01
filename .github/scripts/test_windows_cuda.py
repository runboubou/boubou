"""Exercise both ends of the CUDA handoff without contacting a builder or publishing a status."""

from pathlib import Path
from itertools import repeat
import subprocess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, patch

from release_source import Refused
from team_ci import CONTROLLER, MAILBOX
from trusted_review_gate import REPO, REPO_ID
import windows_cuda as cuda
import windows_cuda_controller as controller

BUILD = cuda.Build("a" * 40, 123, 2)
HOSTS = ("first", "second")


class Handoff(unittest.TestCase):
    def setUp(self):
        self.path = Path(self.enterContext(TemporaryDirectory())) / "worker.exe"
        repo = {"id": REPO_ID, "full_name": REPO}
        self.run = dict(repository=repo, head_repository=repo, actor={"id": CONTROLLER},
                        triggering_actor={"id": CONTROLLER}, head_sha=BUILD.commit, event="release",
                        path=".github/workflows/release.yml", id=BUILD.run, run_attempt=BUILD.attempt,
                        status="in_progress")
        self.job = dict(run_id=BUILD.run, run_attempt=BUILD.attempt, head_sha=BUILD.commit,
                        name="windows / runtime", labels=["windows-2025"], status="in_progress",
                        steps=[dict(name=cuda.PREPARE, status="in_progress")])
        self.posts, self.objects, self.calls = [], {}, []
        self.api = Mock()
        self.api.poll.return_value = {"workflow_runs": [self.run]}
        self.api.get.side_effect = {
            "actions/runs/123/attempts/2/jobs?per_page=100": {"jobs": [self.job]},
            f"commits/{MAILBOX}/statuses?per_page=100": self.posts,
            f"compare/{BUILD.commit}...main": {"merge_base_commit": {"sha": BUILD.commit}},
        }.__getitem__
        self.api.send.side_effect = self.post
        self.bucket = Mock()
        self.bucket.write.side_effect = lambda key, path: self.objects.update({key: path.read_bytes()})
        self.bucket.get.side_effect = lambda key, path: path.write_bytes(self.objects[key]) if key in self.objects else None

    def post(self, url, body):
        self.assertEqual(url, "statuses/" + MAILBOX)
        self.posts.insert(0, dict(creator={"id": CONTROLLER}, **body))
        return Mock()

    def dispatch(self, *codes):
        results = iter(codes)

        def ssh(command, *, input, stdout, **options):
            self.calls.append(command[1])
            self.assertIn(BUILD.commit.encode(), input)
            stdout.write(b"unsigned")
            return subprocess.CompletedProcess(command, next(results))

        with patch("subprocess.run", ssh):
            controller.dispatch(self.api, ["ssh"], HOSTS, self.bucket, BUILD)

    def receive(self, *posts):
        return cuda.receive(BUILD, repeat(posts or self.posts), self.bucket, self.path, sleep=Mock(),
                            clock=iter([0, 31]).__next__)

    def test_only_the_active_release_job_can_request_work(self):
        self.assertEqual(list(controller.active(self.api)), [BUILD])
        for changes in ({"event": "pull_request"}, {"path": ".github/workflows/quality.yml"},
                        {"repository": {"id": 1}}, {"head_repository": None}, {"actor": {"id": 1}},
                        {"triggering_actor": None}, {"event": "workflow_dispatch", "head_branch": "topic"}):
            with patch.dict(self.run, changes):
                self.assertFalse(list(controller.active(self.api)))
        for changes in ({"name": "windows / sign-runtime"}, {"status": "completed"}, {"run_id": 12},
                        {"run_attempt": 1}, {"head_sha": "b" * 40}, {"labels": ["self-hosted"]},
                        {"steps": [dict(name="Build the non-CUDA workers", status="in_progress")]}, {"steps": []}):
            with patch.dict(self.job, changes):
                self.assertFalse(list(controller.active(self.api)))
        self.run.update(event="workflow_dispatch", head_branch="main")
        self.job["steps"][0]["name"] = cuda.RECEIVE
        self.assertEqual(list(controller.active(self.api)), [BUILD])

    def test_primary_delivers_one_file_once(self):
        self.dispatch(0)
        self.dispatch()
        self.assertEqual(self.calls, ["first"])
        self.assertEqual(self.objects, {f"runs/123/2/{BUILD.commit}/boubou-llama.exe": b"unsigned"})
        self.assertTrue(self.receive())
        self.assertEqual(self.path.read_bytes(), b"unsigned")

    def test_a_busy_primary_uses_the_backup(self):
        self.dispatch(75, 0)
        self.assertEqual(self.calls, list(HOSTS))
        self.assertTrue(self.receive())
        self.assertTrue(self.posts[0]["description"].startswith("backup "))

    def test_unavailable_hosts_or_an_expired_claim_use_hosted(self):
        self.dispatch(255, 75)
        self.assertFalse(self.receive())
        for pending, seconds in (([], 30), (self.posts[1:], cuda.WAIT)):
            now = 0

            def sleep(n):
                nonlocal now
                now += n

            self.assertFalse(cuda.receive(BUILD, repeat(pending), self.bucket, self.path, lambda: now, sleep))
            self.assertEqual(now, seconds)
        self.bucket.get.assert_not_called()
        self.bucket.write.assert_not_called()

    def test_a_slow_task_expires_before_starting_another_compile(self):
        self.dispatch(124)
        self.assertEqual(self.calls, ["first"])
        self.assertFalse(self.receive())
        self.assertFalse(self.objects)

    def test_no_receipt_after_cancellation_or_revocation(self):
        with patch.object(controller, "active", side_effect=[[BUILD], []]):
            self.dispatch(0)
        self.assertFalse(self.objects)
        self.posts.clear()
        self.bucket.write.side_effect = lambda *_: self.posts[0].update(state="failure")
        self.dispatch(0)
        with self.assertRaises(Refused):
            self.receive()

    def test_interrupted_claim_is_not_replayed_and_a_failed_build_cannot_sign(self):
        with self.assertRaises(Refused):
            self.dispatch(1)
        with self.assertRaises(Refused):
            self.receive()
        self.posts.pop(0)
        self.dispatch()
        self.assertEqual(self.calls, ["first"])
        self.assertFalse(self.objects)

    def test_bad_evidence_stops_the_release_before_signing(self):
        self.dispatch(0)
        good = self.posts[0]
        for change in (dict(description="primary bad"), dict(description="other " + "a" * 64),
                       dict(target_url=cuda.attempt_url(123, 1)), dict(state="failure")):
            with self.assertRaises(Refused):
                self.receive({**good, **change}, good)
        for change in (dict(context=cuda.Build(BUILD.commit, 123, 1).context),
                       dict(context=cuda.Build("b" * 40, 123, 2).context), dict(creator={"id": 1})):
            self.assertFalse(self.receive({**good, **change}))
        self.bucket.get.assert_not_called()
        self.objects[BUILD.key] = b"changed"
        with self.assertRaises(Refused):
            self.receive()
        self.objects.clear()
        with self.assertRaises(Refused):
            self.receive()
