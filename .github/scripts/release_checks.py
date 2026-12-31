"""Require the team's Mac, Windows and Linux proof for one exact release record.

Usage: release_checks.py private|public|live <SHA-256 of the candidate stable.json>
Each platform reports its app and terminal routes on GITHUB_SHA. No hosted job replaces them.
"""

import os
import re
import sys
import time

from team_ci import statuses, trusted

PLATFORMS = "mac", "windows", "linux"
WAIT = 45 * 60


def contexts(channel, digest):
    if channel not in ("private", "public", "live") or not re.fullmatch("[0-9a-f]{64}", digest):
        sys.exit("Expected private, public or live and a lowercase SHA-256 digest.")
    return [f"team-{platform}/release/{channel}/{digest}" for platform in PLATFORMS]


def results(names, polls, clock=time.monotonic, sleep=time.sleep, *, wait=WAIT):
    """Each context's newest trusted state once all pass, one fails or time runs out."""
    deadline = clock() + wait
    for latest in polls:
        found = {name: trusted(name, latest) for name in names}
        states = {name: status["state"] if status else "missing" for name, status in found.items()}
        seen = set(states.values())
        if seen == {"success"} or seen & {"failure", "error"} or clock() >= deadline:
            return states
        sleep(15)


def main(channel, digest, *, wait=WAIT):
    names = contexts(channel, digest)
    if channel == "public":
        names += contexts("private", digest)  # A prior pass may have been revoked.
    states = results(names, statuses(commit=os.environ["GITHUB_SHA"]), wait=wait)
    for name, state in states.items():
        print(f"{name}: {state}")
    if any(state != "success" for state in states.values()):
        sys.exit("Release proof is incomplete.")


if __name__ == "__main__":
    main(*sys.argv[1:])
