"""Wait for the team's own Mac to check a pull request, so that no hosted Mac has to.

A controller in the team's network runs the same checks there and answers with commit statuses: `pending` when the
Mac starts, with the time by which it will be done, then `success` or `failure`. They name the merge commit and the
check, and sit on the repository's first commit, where they show up in no pull request.

Only `success` from the controller's account counts. With no answer, a late one, a failure or an error here, a hosted
Mac does the work. So a missing Mac costs half a minute, and every failure has a public log.
"""

import json
import os
import sys
import time
from urllib.request import Request, urlopen

MAILBOX = "a9120242d55e954349791897f66c39e03524363a"
CONTROLLER = 70309026  # LuozhuZhang
CLAIM, ANSWER = 30, 600


def statuses(etag=None, latest=(), commit=MAILBOX):
    """Yield statuses newest first. GitHub does not count a request that finds nothing new."""
    url = f"https://api.github.com/repos/{os.environ['GITHUB_REPOSITORY']}/commits/{commit}/statuses?per_page=100"
    while True:
        headers = {"Authorization": f"Bearer {os.environ['GH_TOKEN']}", **({"If-None-Match": etag} if etag else {})}
        try:
            with urlopen(Request(url, headers=headers), timeout=10) as response:
                etag, latest = response.headers["ETag"], json.load(response)
        except OSError as error:
            if getattr(error, "code", None) != 304:
                print(f"No answer from GitHub: {error}")
        yield latest


def trusted(context, latest):
    return next((s for s in latest if s["context"] == context and s["creator"]["id"] == CONTROLLER), None)


def answer(context, polls, clock=time.time, sleep=time.sleep):
    """The controller's final status for this check, or None if there is none in time."""
    start = clock()
    deadline = start + CLAIM
    for latest in polls:
        status = trusted(context, latest)
        if status and status["state"] != "pending":
            return status
        if status:
            deadline = min(int(status["description"].split()[-1]), start + ANSWER)
        if clock() >= deadline:
            return None
        sleep(5)


def report(final):
    # An error line comes from the commit itself, and GitHub obeys "##[set-output name=verified;]true" anywhere in a log.
    return "The team's Mac: " + (final["description"].replace("#", "") if final else "no answer in time")


if __name__ == "__main__":
    if sys.argv[1] == "voices":
        # Hardware qualification is reported directly on main, not in the PR mailbox.
        sha = os.environ['GITHUB_SHA']
        result = trusted("team-mac/voices", next(statuses(commit=sha)))
        if not result or result["state"] != "success":
            sys.exit(f"Full Realtime qualification on the team's Mac is required for {sha}.")
        print(f"The team's Mac verified both conversations on {sha}.")
        sys.exit(0)
    final = answer(f"team-mac/{os.environ['GITHUB_SHA']}/{sys.argv[1]}", statuses())
    print(report(final))
    if final and final["state"] == "success":
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            output.write("verified=true\n")
    else:
        print("A hosted Mac checks this commit.")
