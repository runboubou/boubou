"""Run from a reviewed copy on the private controller, never from a job checkout."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from release_source import require
from release_store import Bucket, digest
from trusted_review_gate import MAINTAINERS, SHA, official
from team_ci import MAILBOX, trusted
from windows_cuda import Build, PREPARE, RECEIVE, WAIT

WORKFLOW = "actions/workflows/release.yml/runs?status=in_progress&per_page=100"


def active(api):
    for run in api.poll(WORKFLOW)["workflow_runs"]:
        if (run["path"] != ".github/workflows/release.yml" or run["status"] != "in_progress"
                or not official(run["repository"]) or not official(run["head_repository"])
                or not SHA.fullmatch(run["head_sha"])
                or any((run.get(a) or {}).get("id") not in MAINTAINERS for a in ("actor", "triggering_actor"))
                or not (run["event"] == "release" or
                        run["event"] == "workflow_dispatch" and run["head_branch"] == "main")):
            continue
        build = Build(run["head_sha"], run["id"], run["run_attempt"])
        jobs = api.get(f"actions/runs/{build.run}/attempts/{build.attempt}/jobs?per_page=100")["jobs"]
        for job in jobs:
            if (job["name"] == "windows / runtime" and job["status"] == "in_progress"
                    and job["run_id"] == build.run and job["run_attempt"] == build.attempt
                    and job["head_sha"] == build.commit and job["labels"] == ["windows-2025"]
                    and any(step["status"] == "in_progress" and step["name"] in (PREPARE, RECEIVE)
                            for step in job["steps"])):
                yield build


def compile_worker(ssh, host, commit, path, timeout):
    # Only the fixed, reviewed launcher may enter the isolated build account.
    pin = digest(Path(__file__).with_name("windows_cuda_worker.ps1"))
    command = f"""set -eu
cd /c/ProgramData/BouBouCUDA || exit 75
test "$(sha256sum windows_cuda_worker.ps1 | cut -d' ' -f1)" = {pin} || exit 75
bash idle.sh </dev/null >&2 || exit 75
test -x tools/pwsh/pwsh.exe || exit 75
guard=reservations/pc.lock
mkdir "$guard" || exit 75
trap 'rmdir "$guard"' EXIT
tools/pwsh/pwsh.exe -NoProfile -NonInteractive -File ./windows_cuda_worker.ps1 {commit} </dev/null
"""
    with path.open("wb") as output:
        result = subprocess.run([*ssh, host, "bash -s"], input=command.encode(), stdout=output,
                                stderr=subprocess.DEVNULL, timeout=timeout)
    if result.returncode == 124:
        raise subprocess.TimeoutExpired("CUDA builder", timeout)
    if result.returncode in (75, 255):
        return False
    require(not result.returncode and path.stat().st_size, "Isolated CUDA build failed")
    return True


def dispatch(api, ssh, hosts, inbox, build):
    def latest():
        return trusted(build.context, api.get(f"commits/{MAILBOX}/statuses?per_page=100"))

    def post(state, description):
        body = dict(context=build.context, target_url=build.url, state=state, description=description)
        api.send(f"statuses/{MAILBOX}", body).close()

    # A restart must never replace a pending claim or a terminal result.
    if latest():
        return
    base = api.get(f"compare/{build.commit}...main")
    require(base["merge_base_commit"]["sha"] == build.commit, "Release source is not on main")
    deadline = int(time.time()) + WAIT
    post("pending", f"Until {deadline}")
    try:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "boubou-llama.exe"
            for role, host in zip(("primary", "backup"), hosts, strict=True):
                if build not in active(api):
                    return
                # Reserve time to transfer the file. Never launch a task past its claim.
                remaining = deadline - time.time() - 90
                if remaining <= 0:
                    break
                if not compile_worker(ssh, host, build.commit, path, remaining):
                    continue
                if build not in active(api):
                    return
                sha = digest(path)
                inbox.write(build.key, path)
                current = latest()
                if (current and current["state"] == "pending" and current["target_url"] == build.url
                        and time.time() < deadline and build in active(api)):
                    post("success", f"{role} {sha}")
                return
    except subprocess.TimeoutExpired:
        pass
    except Exception:
        post("failure", "CUDA build or handoff failed")
        raise
    post("error", "No available CUDA builder")


def observe(api, ssh, hosts, inbox, say):
    """Use the existing controller's GitHub client and OpenMachine SSH settings."""
    seen = set()
    while True:
        try:
            running = set(active(api))
            seen.intersection_update(running)
            for build in running - seen:
                dispatch(api, ssh, hosts, inbox, build)
                seen.add(build)
        except Exception as error:
            say("Windows CUDA controller:", type(error).__name__)
        time.sleep(15)


if __name__ == "__main__":
    # The private controller supplies authenticated API and SSH clients.
    from controller import GitHub, SSH, say

    primary, backup = sys.argv[1:]
    hosts = primary, backup
    require(primary != backup and all(h.endswith(".openmachine.om") and not h.startswith("-") for h in hosts),
            "Expected two distinct OpenMachine builders")
    observe(GitHub(), SSH, hosts, Bucket(os.environ["CUDA_INBOX"]), say)
