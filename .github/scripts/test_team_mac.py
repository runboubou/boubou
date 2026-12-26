import unittest

import team_mac

CONTEXT = "team-mac/" + "a" * 40 + "/quality"


def status(state, promise=0, context=CONTEXT, account=team_mac.CONTROLLER):
    return {"state": state, "context": context, "creator": {"id": account}, "description": f"Until {1000 + promise}"}


class TeamMacTests(unittest.TestCase):
    def test_latest_trusted_voice_result_wins(self):
        name = "team-mac/voices"
        other = status("success", context=name, account=123)
        self.assertIsNone(team_mac.trusted(name, [other, status("success")]))
        latest = status("failure", context=name)
        self.assertEqual(team_mac.trusted(name, [other, latest, status("success", context=name)]), latest)

    def check(self, posted, expected, seconds):
        """`posted` holds the second at which each status appears."""
        now = 1000

        def sleep(duration):
            nonlocal now
            now += duration

        def polls():
            while True:
                yield [answer for second, answer in reversed(posted) if 1000 + second <= now]

        final = team_mac.answer(CONTEXT, polls(), lambda: now, sleep)
        self.assertEqual((final and final["state"], now - 1000), (expected, seconds))

    def test_success_counts_as_soon_as_it_is_there(self):
        self.check([(0, status("pending", 300)), (100, status("success"))], "success", 100)
        self.check([(-900, status("success"))], "success", 0)

    def test_without_a_claim_a_hosted_mac_starts_after_half_a_minute(self):
        self.check([], None, 30)
        self.check([(31, status("success"))], None, 30)

    def test_a_failure_starts_a_hosted_mac_at_once(self):
        for state in ("failure", "error"):
            self.check([(5, status("pending", 300)), (60, status(state))], state, 60)

    def test_a_mac_that_stops_answering_is_given_up(self):
        self.check([(10, status("pending", 300))], None, 300)
        self.check([(10, status("pending", 9000))], None, team_mac.ANSWER)

    def test_other_accounts_commits_and_checks_do_not_count(self):
        for other in (status("success", account=123), status("success", context=CONTEXT.replace("a", "b")),
                      status("success", context=CONTEXT.replace("quality", "packages"))):
            self.check([(0, other)], None, 30)
            self.check([(0, status("pending", 100)), (5, other)], None, 100)

    def test_the_error_text_of_a_commit_gives_github_no_command(self):
        for text in "##[set-output name=verified;]true", "####[set-output name=verified;]true":
            self.assertNotIn("##[", team_mac.report({"description": f"error: {text}"}))


if __name__ == "__main__":
    unittest.main()
