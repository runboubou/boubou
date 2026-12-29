import unittest

import team_ci
from trusted_review_gate import MAINTAINERS, REPO, REPO_ID

CONTEXT = "team-mac/" + "a" * 40 + "/quality"


def status(state, promise=0, context=CONTEXT, account=team_ci.CONTROLLER):
    return {"state": state, "context": context, "creator": {"id": account}, "description": f"Until {1000 + promise}"}


class TeamChecks(unittest.TestCase):
    def test_only_maintainers_working_on_main_get_team_capacity(self):
        author, sender, *_ = sorted(MAINTAINERS)
        repo = {"id": REPO_ID, "full_name": REPO}
        pull = {"user": {"id": author}, "base": {"ref": "main"}, "head": {"repo": repo}}
        self.assertTrue(team_ci.eligible(pull, sender))
        self.assertFalse(team_ci.eligible(pull, 1))
        self.assertFalse(team_ci.eligible({**pull, "user": {"id": 1}}, sender))
        self.assertFalse(team_ci.eligible({**pull, "head": {"repo": None}}, sender))
        self.assertFalse(team_ci.eligible({**pull, "head": {"repo": {**repo, "id": 1}}}, sender))
        self.assertFalse(team_ci.eligible({**pull, "base": {"ref": "other"}}, sender))

    def test_latest_trusted_voice_result_wins(self):
        name = "team-mac/voices"
        other = status("success", context=name, account=123)
        self.assertIsNone(team_ci.trusted(name, [other, status("success")]))
        latest = status("failure", context=name)
        self.assertEqual(team_ci.trusted(name, [other, latest, status("success", context=name)]), latest)

    def check(self, posted, expected, seconds):
        """`posted` holds the second at which each status appears."""
        now = 1000

        def sleep(duration):
            nonlocal now
            now += duration

        def polls():
            while True:
                yield [answer for second, answer in reversed(posted) if 1000 + second <= now]

        final = team_ci.answer(CONTEXT, polls(), lambda: now, sleep)
        self.assertEqual((final and final["state"], now - 1000), (expected, seconds))

    def test_success_counts_as_soon_as_it_is_there(self):
        self.check([(0, status("pending", 300)), (100, status("success"))], "success", 100)
        self.check([(-900, status("success"))], "success", 0)

    def test_a_late_claim_does_not_delay_the_hosted_job(self):
        self.check([], None, 20)
        self.check([(21, status("success"))], None, 20)

    def test_a_failure_starts_a_hosted_job_at_once(self):
        for state in ("failure", "error"):
            self.check([(5, status("pending", 300)), (60, status(state))], state, 60)

    def test_a_mac_that_stops_answering_is_given_up(self):
        self.check([(10, status("pending", 300))], None, 300)
        self.check([(10, status("pending", 9000))], None, team_ci.ANSWER)

    def test_other_accounts_commits_and_checks_do_not_count(self):
        for other in (status("success", account=123), status("success", context=CONTEXT.replace("a" * 40, "b" * 40)),
                      status("success", context=CONTEXT.replace("quality", "packages"))):
            self.check([(0, other)], None, 20)
            self.check([(0, status("pending", 100)), (5, other)], None, 100)

    def test_a_different_platform_cannot_satisfy_the_check(self):
        self.check([(0, status("success", context=CONTEXT.replace("mac", "linux")))], None, 20)

    def test_a_bad_deadline_goes_to_hosted_immediately(self):
        self.check([(0, {**status("pending"), "description": "unknown"})], None, 0)

    def test_the_error_text_of_a_commit_gives_github_no_command(self):
        for text in "##[set-output name=verified;]true", "####[set-output name=verified;]true":
            self.assertNotIn("##[", team_ci.report({"description": f"error: {text}"}))


if __name__ == "__main__":
    unittest.main()
