"""Verify the source of a published GitHub Release or a private build on protected main.

Run it before staging and again just before promotion, and require equal results. Any exception is a refusal.
"""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(Path(__file__).resolve().parent))  # python -I leaves it out.
from trusted_review_gate import REPO, SHA, official, uid

VERSION = re.compile(r"(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*)){2}")
COMMENT = re.compile(r"<!--.*?(-->|\Z)", re.DOTALL)


class Refused(ValueError):
    """The evidence does not allow this release. The message never quotes GitHub data."""


def require(condition, message):
    if not condition:
        raise Refused(message)


def api(path):
    return json.loads(subprocess.check_output(
        ["gh", "api", "--hostname", "github.com", f"repos/{REPO}/{path}"], timeout=60))


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT, text=True)


def identity(release, tag):
    """The ID and notes digest of a public stable release of this tag."""
    require(uid(release["id"]), "The release has no valid ID")
    require(release["tag_name"] == tag, "The release does not name the workspace version")
    require(release["draft"] is False and release["prerelease"] is False, "The release is a draft or prerelease")
    notes = release["body"]
    require(isinstance(notes, str) and any(map(str.isalnum, COMMENT.sub("", notes))), "The release has no notes")
    return release["id"], hashlib.sha256(notes.encode()).hexdigest()


def checkout():
    commit = os.environ["GITHUB_SHA"]
    require(SHA.fullmatch(commit) and git("rev-parse", "HEAD").strip() == commit, "The checkout is not GITHUB_SHA")
    version = tomllib.loads(git("show", "HEAD:Cargo.toml"))["workspace"]["package"]["version"]
    require(VERSION.fullmatch(version), "The workspace version is not a stable X.Y.Z")
    return commit, version


def quality(commit):
    runs = api(f"actions/workflows/quality.yml/runs?event=push&branch=main&head_sha={commit}&status=success")
    passed = {"event": "push", "head_branch": "main", "head_sha": commit,
              "status": "completed", "conclusion": "success"}
    require(any(passed.items() <= run.items() and official(run["head_repository"]) for run in runs["workflow_runs"]),
            "Quality has not passed for this commit on main")


def rehearsal():
    commit, version = checkout()
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
    require(os.environ["GITHUB_EVENT_NAME"] == "workflow_dispatch" and official(event["repository"])
            and os.environ["GITHUB_REF"] == "refs/heads/main" and os.environ["GITHUB_REF_PROTECTED"] == "true"
            and event["inputs"]["operation"] == "rehearse" and event["inputs"]["expected"] == commit,
            "Rehearsal requires the exact commit on protected main")
    quality(commit)
    require(api("git/ref/heads/main")["object"]["sha"] == commit, "main changed before rehearsal")
    return {"version": version, "commit": commit}


def source():
    commit, version = checkout()
    tag = f"v{version}"
    require(os.environ["GITHUB_REF"] == f"refs/tags/{tag}", "The workflow ref is not the version's tag")
    require(os.environ["GITHUB_REF_PROTECTED"] == "true", "The version's tag is not protected")

    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
    require(os.environ["GITHUB_EVENT_NAME"] == "release" and event["action"] == "published"
            and official(event["repository"]), "The event is not a release published here")
    published = identity(event["release"], tag)

    quality(commit)
    main = api("git/ref/heads/main")["object"]["sha"]
    require(SHA.fullmatch(main), "main has no valid commit")
    # main is "identical" to or "ahead" of a commit it contains.
    compare = api(f"compare/{commit}...{main}")
    require(compare["status"] in ("identical", "ahead") and compare["merge_base_commit"]["sha"] == commit,
            "main does not contain this commit")

    tag_oid = current(tag, commit, published)
    return {"version": version, "tag": tag, "commit": commit, "release_id": published[0],
            "notes_sha256": published[1], "tag_oid": tag_oid}


def current(tag, commit, published):
    # Read what can still change last.
    require(identity(api(f"releases/{published[0]}"), tag) == published, "The release changed after it was published")
    ref = api(f"git/ref/tags/{tag}")
    target = ref["object"]
    tag_oid = target["sha"]
    require(ref["ref"] == f"refs/tags/{tag}" and SHA.fullmatch(tag_oid), "The tag has no valid object")
    if target["type"] == "tag":
        target = api(f"git/tags/{tag_oid}")["object"]
    require(target["type"] == "commit" and target["sha"] == commit, "The tag does not point to this commit")
    return tag_oid


if __name__ == "__main__":
    try:
        result = rehearsal() if sys.argv[1:] == ["--rehearse"] else source()
        print(json.dumps(result, sort_keys=True, separators=(",", ":")))
    except Refused as error:
        sys.exit(f"Release refused: {error}")
