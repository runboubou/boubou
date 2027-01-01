"""Match the trusted controller's observations to a single workflow attempt.

Usage: release_checks.py private|final|live <SHA-256 of the candidate stable.json>
Each platform reports its app and terminal routes on GITHUB_SHA. No hosted job replaces them.
"""

import json
import os
import re
import sys
import time

import release_offer as channel
from release_source import api, require
from team_ci import statuses, trusted
from trusted_review_gate import MAINTAINERS, REPO, SHA, official, uid

PLATFORMS = {"mac": "macos-arm64", "windows": "windows-x64", "linux": "linux-x64"}
WAIT = 45 * 60


def attempt_url(run, attempt):
    return f"https://github.com/{REPO}/actions/runs/{run}/attempts/{attempt}"


def request(run, job):
    """Called by the controller on jobs of the official release workflow. A withdrawal has no checks."""
    match = re.fullmatch(r"Verify (candidate|live) ([0-9a-f]{64})", job["name"])
    if (not match or run["status"] != "in_progress"
            or job["status"] != "in_progress" or job["run_id"] != run["id"]
            or job["run_attempt"] != run["run_attempt"] or job["head_sha"] != run["head_sha"]
            or not SHA.fullmatch(job["head_sha"])):
        return None
    if match[1] == "live":
        allowed, phases = run["event"] == "release", {"Accept live": "live"}
    else:
        allowed = run["event"] == "workflow_dispatch" and run["head_branch"] == "main"
        phases = {"Accept private": "private", "Accept final": "final"}
    if not allowed:
        return None
    for step in job["steps"]:
        if step["status"] == "in_progress" and step["name"] in phases:
            return dict(run=run["id"], attempt=run["run_attempt"], commit=job["head_sha"],
                        job=job["id"], phase=phases[step["name"]], digest=match[2])
    return None


def verify(request, platform, observed, public, previous=None):
    """Check what the device saw, after its trusted native suite exits successfully."""
    require(observed["request"] == request, "Result belongs to another check")
    record = observed["record"].encode()
    require(channel.sha256(record) == request["digest"], "Unexpected record on the device")
    offer = channel.verified(record, public)
    channel.check(offer)
    require(offer["commit"] == request["commit"] and offer["artifacts"], "Unexpected release")
    commands = channel.verified(observed["commands"].encode(), public)
    target = PLATFORMS[platform]
    require(commands["offer_sha256"] == request["digest"] and observed["copied"] == commands["commands"][target],
            "Wrong install command on the download page")
    script = "install.ps1" if platform == "windows" else "install.sh"
    require(observed.get("script") == commands["scripts"][script], "Wrong hosted install script")
    links = {name: item["url"] for name, item in offer["artifacts"].items()
             if name == target or name.startswith(target + "-")}
    require(observed["links"] == links, "Wrong download links")
    if request["phase"] == "live":
        return

    if request["phase"] == "final":
        require(previous, "Missing private installation identities")
    installed = observed["installed"]
    require(installed.keys() == links.keys() | {"terminal"}, "Missing installation path")
    # release.json records the signed payload, not its envelope. An existing installation can skip
    # activation, so distinguish independent accounts by the certificate used to probe their APIs.
    release = [offer["sequence"], channel.sha256(channel.decode(json.loads(record)["signed"]))]
    certificates = set(previous or ())
    for result in installed.values():
        require(result["version"] == "boubou " + offer["version"] and result["release"] == release,
                "Wrong installed release")
        cert = result["certificate_sha256"]
        require(channel.SHA256.fullmatch(cert) and cert not in certificates, "Missing or reused installation identity")
        certificates.add(cert)
    return certificates


def contexts(channel, digest):
    if channel not in ("private", "final", "live") or not re.fullmatch("[0-9a-f]{64}", digest):
        sys.exit("Expected private, final or live and a lowercase SHA-256 digest.")
    return [f"team-{platform}/release/{channel}/{digest}" for platform in PLATFORMS]


def states(names, latest, url):
    current = [s for s in latest if s.get("target_url") == url]
    found = {name: trusted(name, current) for name in names}
    return {name: status["state"] if status else "missing" for name, status in found.items()}


def verify_qualification(run_id, run_attempt, commit):
    """Require a maintainer's successful qualification of this commit. A later attempt replaces it."""
    require(uid(run_id) and uid(run_attempt) and SHA.fullmatch(commit), "Invalid qualification reference")
    run = api(f"actions/runs/{run_id}")  # GitHub returns the latest attempt.
    expected = {"id": run_id, "run_attempt": run_attempt, "head_sha": commit, "head_branch": "main",
                "event": "workflow_dispatch", "path": ".github/workflows/release.yml",
                "status": "completed", "conclusion": "success"}
    require(expected.items() <= run.items() and official(run["repository"]) and official(run["head_repository"])
            and all((run.get(a) or {}).get("id") in MAINTAINERS for a in ("actor", "triggering_actor")),
            "The qualification does not approve this commit")


def results(names, polls, clock=time.monotonic, sleep=time.sleep, *, wait=WAIT, attempt=None):
    """Each context's newest trusted state once all pass, one fails or time runs out."""
    deadline = clock() + wait
    if attempt is None:
        attempt = os.environ["GITHUB_RUN_ID"], os.environ["GITHUB_RUN_ATTEMPT"]
    url = attempt_url(*attempt)
    for latest in polls:
        found = states(names, latest, url)
        seen = set(found.values())
        if seen == {"success"} or seen & {"failure", "error"} or clock() >= deadline:
            return found
        sleep(15)


def main(channel, digest, *, wait=WAIT, attempt=None):
    names = contexts(channel, digest)
    require(attempt is None or channel == "final" and all(map(uid, attempt)), "Invalid qualification attempt")
    if channel == "final":
        names += contexts("private", digest)  # A prior pass may have been revoked.
    found = results(names, statuses(commit=os.environ["GITHUB_SHA"]), wait=wait, attempt=attempt)
    for name, state in found.items():
        print(f"{name}: {state}")
    if any(state != "success" for state in found.values()):
        sys.exit("Release proof is incomplete.")


if __name__ == "__main__":
    main(*sys.argv[1:])
