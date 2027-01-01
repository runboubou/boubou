"""Receive one unsigned CUDA worker for the current Windows release job."""

from dataclasses import dataclass
import os
from pathlib import Path
import re
import time

from release_checks import attempt_url
from release_source import require
from release_store import Bucket, digest
from team_ci import statuses, trusted

WAIT = 45 * 60
PREPARE = "Build the other Windows workers"
RECEIVE = "Receive the unsigned CUDA worker"


@dataclass(frozen=True)
class Build:
    commit: str
    run: int
    attempt: int

    @property
    def context(self):
        return f"team-windows/cuda/{self.commit}/{self.run}/{self.attempt}"

    @property
    def url(self):
        return attempt_url(self.run, self.attempt)

    @property
    def key(self):
        return f"runs/{self.run}/{self.attempt}/{self.commit}/boubou-llama.exe"


def receive(build, polls, bucket, path, clock=time.time, sleep=time.sleep):
    # Preparation overlaps the controller's claim. An offline controller must
    # never delay a hosted build for the length of a full CUDA compile.
    start = clock()
    deadline = start + 30
    for latest in polls:
        status = trusted(build.context, latest)
        if status:
            require(status["target_url"] == build.url, "Wrong CUDA build attempt")
            if status["state"] == "error":
                return False
            if status["state"] == "success":
                receipt = re.fullmatch(r"(primary|backup) ([0-9a-f]{64})", status["description"])
                require(receipt, "Invalid CUDA build receipt")
                require(bucket.get(build.key, path) is not None and digest(path) == receipt[2],
                        "CUDA worker does not match the controller's receipt")
                print(f"Verified the unsigned CUDA worker from the {receipt[1]} builder")
                return True
            claim = re.fullmatch(r"Until ([0-9]+)", status["description"])
            require(status["state"] == "pending" and claim, "CUDA build failed")
            deadline = min(int(claim[1]), start + WAIT)
        if clock() >= deadline:
            return False
        sleep(5)


if __name__ == "__main__":
    env = os.environ
    build = Build(env["GITHUB_SHA"], int(env["GITHUB_RUN_ID"]), int(env["GITHUB_RUN_ATTEMPT"]))
    require(env["CUDA_INBOX"] not in (env["STAGE_BUCKET"], env["DOWNLOAD_BUCKET"]), "Use a separate CUDA inbox")
    path = Path(env["RUNNER_TEMP"]) / "boubou-llama.exe"
    if receive(build, statuses(), Bucket(env["CUDA_INBOX"]), path):
        with open(env["GITHUB_OUTPUT"], "a") as out:
            print("verified=true", file=out)
    else:
        print("No available CUDA builder. Compiling on GitHub.")
