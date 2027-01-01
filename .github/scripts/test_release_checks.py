import contextlib
import io
import os
import unittest
from unittest.mock import patch

import release_checks
from release_source import Refused
from team_ci import CONTROLLER
from trusted_review_gate import MAINTAINERS, REPO, REPO_ID

DIGEST = "d" * 64
SHA = "a" * 40
ATTEMPT = "https://github.com/runboubou/boubou/actions/runs/123/attempts/2"
MAC, WINDOWS, LINUX = NAMES = [f"team-{p}/release/private/{DIGEST}" for p in ("mac", "windows", "linux")]


def status(context, state="success", account=CONTROLLER, url=ATTEMPT):
    return {"context": context, "state": state, "creator": {"id": account}, "target_url": url}


PASSED = [status(name) for name in NAMES]
FINAL = [status(name.replace("private", "final")) for name in NAMES]
OFFICIAL = {"id": REPO_ID, "full_name": REPO}
MAINTAINER = {"id": min(MAINTAINERS)}
QUALIFIED = {"id": 123, "run_attempt": 2, "head_sha": SHA, "head_branch": "main", "event": "workflow_dispatch",
             "path": ".github/workflows/release.yml", "status": "completed", "conclusion": "success",
             "repository": OFFICIAL, "head_repository": OFFICIAL, "actor": MAINTAINER, "triggering_actor": MAINTAINER}


@patch.dict(os.environ, GITHUB_RUN_ID="123", GITHUB_RUN_ATTEMPT="2")
class ReleaseChecks(unittest.TestCase):
    def check(self, posted, passes, seconds):
        """`posted` holds the second at which each status appears."""
        now = 0

        def sleep(duration):
            nonlocal now
            now += duration

        def polls():
            while True:
                yield [answer for second, answer in reversed(posted) if second <= now]

        states = release_checks.results(NAMES, polls(), lambda: now, sleep)
        self.assertEqual((set(states.values()) == {"success"}, now), (passes, seconds))

    def test_all_three_platforms_must_pass(self):
        self.check([(0, s) for s in PASSED], True, 0)
        self.check([(0, PASSED[0]), (0, PASSED[1]), (60, PASSED[2])], True, 60)
        for absent in PASSED:
            self.check([(0, s) for s in PASSED if s != absent], False, release_checks.WAIT)

    def test_only_the_newest_trusted_state_counts(self):
        old = [(0, s) for s in PASSED]
        for state in "failure", "error":
            self.check(old + [(0, status(LINUX, state))], False, 0)
        self.check(old + [(0, status(LINUX, "pending"))], False, release_checks.WAIT)
        self.check([(0, status(LINUX, "failure"))] + old, True, 0)
        self.check(old + [(0, status(LINUX, "failure", account=1))], True, 0)

    def test_nothing_else_replaces_a_missing_proof(self):
        others = (status(LINUX, account=1), status(LINUX.replace("private", "final")),
                  status(LINUX.replace(DIGEST, "e" * 64)), status(LINUX + "0"), status("team-linux/voices"))
        for other in others:
            self.check([(0, PASSED[0]), (0, PASSED[1]), (0, other)], False, release_checks.WAIT)

    def test_reruns_ignore_prior_success_and_failure(self):
        for url in ATTEMPT[:-1] + "1", ATTEMPT.replace("/123/", "/456/"), None:
            old = [(0, status(LINUX, url=url))]
            self.check(old + [(0, PASSED[0]), (0, PASSED[1])], False, release_checks.WAIT)
            self.check([(0, status(LINUX, "failure", url=url))] + [(30, s) for s in PASSED], True, 30)

    def run_gate(self, latest, *arguments, **options):
        with (patch.dict(os.environ, GITHUB_SHA=SHA), contextlib.redirect_stdout(io.StringIO()),
              patch.object(release_checks, "statuses", return_value=iter([latest])) as statuses):
            release_checks.main(*arguments, **options)
        statuses.assert_called_once_with(commit=SHA)

    def test_the_command_reads_the_release_commit_and_fails_without_proof(self):
        self.run_gate(PASSED, "private", DIGEST)
        with self.assertRaisesRegex(SystemExit, "incomplete"):
            self.run_gate([status(LINUX, "failure"), *PASSED], "private", DIGEST)

    def test_final_proof_cannot_override_a_revoked_private_pass(self):
        self.run_gate(FINAL + PASSED, "final", DIGEST)
        with self.assertRaisesRegex(SystemExit, "incomplete"):
            self.run_gate([status(MAC, "failure"), *FINAL, *PASSED], "final", DIGEST)

    def test_a_release_reads_only_its_qualification_attempt(self):
        with patch.dict(os.environ, GITHUB_RUN_ID="456", GITHUB_RUN_ATTEMPT="1"):
            self.run_gate(FINAL + PASSED, "final", DIGEST, wait=0, attempt=(123, 2))
            for options in {}, {"attempt": (123, 1)}, {"attempt": (456, 1)}:
                with self.subTest(options), self.assertRaisesRegex(SystemExit, "incomplete"):
                    self.run_gate(FINAL + PASSED, "final", DIGEST, wait=0, **options)
        for channel, attempt in ("live", (123, 2)), ("final", (0, 2)), ("final", ("123", "2")), ("final", (123, True)):
            with self.subTest(channel, attempt=attempt), self.assertRaisesRegex(Refused, "Invalid"):
                release_checks.main(channel, DIGEST, attempt=attempt)

    def test_only_the_expected_trigger_requests_each_phase(self):
        dispatch = dict(id=123, run_attempt=2, head_sha=SHA, head_branch="main", event="workflow_dispatch",
                        status="in_progress")
        release = dispatch | dict(head_branch="v1.2.3", event="release")
        for name, step, phase, run, others in (
                ("candidate", "Accept private", "private", dispatch, [release, dispatch | {"head_branch": "topic"}]),
                ("candidate", "Accept final", "final", dispatch, [release, dispatch | {"head_branch": "topic"}]),
                ("live", "Accept live", "live", release, [dispatch])):
            job = dict(id=42, run_id=123, run_attempt=2, head_sha=SHA, status="in_progress",
                       name=f"Verify {name} {DIGEST}", steps=[dict(name=step, status="in_progress")])
            with self.subTest(step):
                self.assertEqual(release_checks.request(run, job), dict(
                    run=123, attempt=2, commit=SHA, job=42, phase=phase, digest=DIGEST))
                for other in others:
                    self.assertIsNone(release_checks.request(other, job))
                self.assertIsNone(release_checks.request(run, job | {"run_attempt": 1}))
                self.assertIsNone(release_checks.request(run, job | {"name": f"Verify and publish {DIGEST}"}))

    def test_only_the_latest_successful_maintainer_run_qualifies(self):
        with patch.object(release_checks, "api", return_value=QUALIFIED) as api:
            release_checks.verify_qualification(123, 2, SHA)
            api.assert_called_once_with("actions/runs/123")
        fork, stranger = {"id": 1, "full_name": REPO}, {"id": 1}
        for changed in (dict(id=456), dict(run_attempt=3), dict(head_sha="b" * 40), dict(head_branch="topic"),
                        dict(event="release"), dict(path=".github/workflows/team.yml"), dict(status="in_progress"),
                        dict(conclusion="failure"), dict(repository=fork), dict(head_repository=fork),
                        dict(actor=stranger), dict(triggering_actor=stranger), dict(triggering_actor=None)):
            with (self.subTest(changed), patch.object(release_checks, "api", return_value=QUALIFIED | changed),
                  self.assertRaisesRegex(Refused, "does not approve this commit$")):
                release_checks.verify_qualification(123, 2, SHA)
        for reference in (0, 2, SHA), ("123", 2, SHA), (123, True, SHA), (123, 2, "main"):
            with (self.subTest(reference), patch.object(release_checks, "api") as api,
                  self.assertRaisesRegex(Refused, "Invalid")):
                release_checks.verify_qualification(*reference)
            api.assert_not_called()

    def test_a_malformed_request_is_refused(self):
        for channel, digest in ("public", DIGEST), ("private", ""), ("private", "D" * 64), ("private", DIGEST + "\n"):
            with self.assertRaises(SystemExit):
                release_checks.contexts(channel, digest)


if __name__ == "__main__":
    unittest.main()
