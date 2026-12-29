"""Read the controller's result for one platform, check and exact checkout.

The controller reports on a fixed mailbox commit so intermediate statuses do
not appear as PR checks. Only a trusted success replaces a hosted job.
"""

import json
import os
import sys
import time
from urllib.request import Request, urlopen

MAILBOX = "a9120242d55e954349791897f66c39e03524363a"
CONTROLLER = 70309026  # LuozhuZhang
CLAIM, ANSWER = 20, 540


def eligible(pull, sender):
    from trusted_review_gate import MAINTAINERS, official

    return (pull["user"]["id"] in MAINTAINERS and sender in MAINTAINERS
            and official(pull["head"]["repo"]) and pull["base"]["ref"] == "main")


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
            try:
                deadline = min(int(status["description"].split()[-1]), start + ANSWER)
            except (ValueError, IndexError, AttributeError):
                return None
        if clock() >= deadline:
            return None
        sleep(5)


def report(final):
    # An error line comes from the commit itself, and GitHub obeys "##[set-output name=verified;]true" anywhere in a log.
    return "Team check: " + ((final["description"] or final["state"]).replace("#", "") if final else "no answer in time")


if __name__ == "__main__":
    if sys.argv[1] == "voices":
        # Hardware qualification is reported directly on main, not in the PR mailbox.
        sha = os.environ['GITHUB_SHA']
        result = trusted("team-mac/voices", next(statuses(commit=sha)))
        if not result or result["state"] != "success":
            sys.exit(f"Full Realtime qualification on the team's Mac is required for {sha}.")
        print(f"The team's Mac verified both conversations on {sha}.")
        sys.exit(0)
    if os.environ["GITHUB_EVENT_NAME"] == "pull_request":
        with open(os.environ["GITHUB_EVENT_PATH"]) as event:
            data = json.load(event)
        if not eligible(data["pull_request"], data["sender"]["id"]):
            sys.exit(0)

    platform, check = sys.argv[1].split("/")
    final = answer(f"team-{platform}/{os.environ['GITHUB_SHA']}/{check}", statuses())
    print(report(final))
    if final and final["state"] == "success":
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            output.write("verified=true\n")
    else:
        print("A hosted runner checks this commit.")
