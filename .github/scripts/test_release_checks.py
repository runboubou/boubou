import contextlib
import io
import os
import unittest
from unittest.mock import patch

import release_checks
from team_ci import CONTROLLER

DIGEST = "d" * 64
SHA = "a" * 40
ATTEMPT = "https://github.com/runboubou/boubou/actions/runs/123/attempts/2"
MAC, WINDOWS, LINUX = NAMES = [f"team-{p}/release/private/{DIGEST}" for p in ("mac", "windows", "linux")]


def status(context, state="success", account=CONTROLLER, url=ATTEMPT):
    return {"context": context, "state": state, "creator": {"id": account}, "target_url": url}


PASSED = [status(name) for name in NAMES]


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
        others = (status(LINUX, account=1), status(LINUX.replace("private", "public")),
                  status(LINUX.replace(DIGEST, "e" * 64)), status(LINUX + "0"), status("team-linux/voices"))
        for other in others:
            self.check([(0, PASSED[0]), (0, PASSED[1]), (0, other)], False, release_checks.WAIT)

    def test_reruns_ignore_prior_success_and_failure(self):
        for url in ATTEMPT[:-1] + "1", ATTEMPT.replace("/123/", "/456/"), None:
            old = [(0, status(LINUX, url=url))]
            self.check(old + [(0, PASSED[0]), (0, PASSED[1])], False, release_checks.WAIT)
            self.check([(0, status(LINUX, "failure", url=url))] + [(30, s) for s in PASSED], True, 30)

    def run_gate(self, latest, *arguments):
        with (patch.dict(os.environ, GITHUB_SHA=SHA), contextlib.redirect_stdout(io.StringIO()),
              patch.object(release_checks, "statuses", return_value=iter([latest])) as statuses):
            release_checks.main(*arguments)
        statuses.assert_called_once_with(commit=SHA)

    def test_the_command_reads_the_release_commit_and_fails_without_proof(self):
        self.run_gate(PASSED, "private", DIGEST)
        with self.assertRaisesRegex(SystemExit, "incomplete"):
            self.run_gate([status(LINUX, "failure"), *PASSED], "private", DIGEST)

    def test_public_proof_cannot_override_a_revoked_private_pass(self):
        public = [status(name.replace("private", "public")) for name in NAMES]
        self.run_gate(public + PASSED, "public", DIGEST)
        with self.assertRaisesRegex(SystemExit, "incomplete"):
            self.run_gate([status(MAC, "failure"), *public, *PASSED], "public", DIGEST)

    def test_a_malformed_request_is_refused(self):
        for channel, digest in ("stable", DIGEST), ("private", ""), ("private", "D" * 64), ("private", DIGEST + "\n"):
            with self.assertRaises(SystemExit):
                release_checks.contexts(channel, digest)


if __name__ == "__main__":
    unittest.main()
