"""Stage one signed channel record, verify its immutable downloads, then switch it last."""

import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile
from urllib.error import HTTPError
from urllib.request import HTTPRedirectHandler, Request, build_opener

import release_checks
import release_offer as channel
from release_source import REPO, qualification, require, source
from release_store import Bucket, digest, receive

STABLE = "stable.json"
IMMUTABLE = "public, max-age=31536000, immutable"


class Direct(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def download(key):
    request = Request(channel.ORIGIN + key, headers={"Cache-Control": "no-cache", "User-Agent": "BouBou-Release"})
    response = build_opener(Direct).open(request, timeout=60)
    require(response.status == 200, "Incomplete download")
    return response


def active():
    try:
        with download(STABLE) as response:
            return response.read(65537)
    except HTTPError as error:
        if error.code != 404:
            raise
        return None  # The origin must still confirm absence before the first write.


def read_back(key, expected, size):
    sha = hashlib.sha256()
    with download(key) as response:
        while block := response.read(min(size + 1, 1024 * 1024)):
            size -= len(block)
            require(size >= 0, f"Public bytes differ for {key}")
            sha.update(block)
    require(size == 0 and sha.hexdigest() == expected, f"Public bytes differ for {key}")


def operation(task):
    if os.environ["GITHUB_EVENT_NAME"] == "release":
        require(task in ("check", "resolve", "fetch", "upload", "promote", "live"), "Unexpected release task")
        return "release"
    require(os.environ["GITHUB_EVENT_NAME"] == "workflow_dispatch" and os.environ["GITHUB_REPOSITORY"] == REPO
            and os.environ["GITHUB_REF"] == "refs/heads/main" and os.environ["GITHUB_REF_PROTECTED"] == "true",
            "Channel operations require protected main")
    if task in ("check", "rehearse") and os.environ.get("OPERATION") == "rehearse":
        return "rehearse"
    if os.environ.get("OPERATION") == "qualify":
        require(task in ("check", "prepare", "seal", "accept"), "Qualification cannot publish")
        return "qualify"
    require(os.environ.get("OPERATION") == "withdraw" and task in ("check", "prepare", "fetch", "promote"),
            "Explicit withdrawal required")
    return "withdraw"


def unchanged(offer):
    identity = json.loads(os.environ["RELEASE_SOURCE"])
    if os.environ["GITHUB_EVENT_NAME"] == "release":
        require(source() == identity, "The release changed")
        # The protected tag did not exist when the authority signed this offer.
        del identity["tag_oid"]
    else:
        require(qualification() == identity, "The qualification changed")
    require(identity.items() <= offer.items(), "The release changed")


def command_path(sha):
    return f"commands/{sha}.json"


def objects(offer):
    for target, item in offer["artifacts"].items():
        yield item["url"].removeprefix(channel.ORIGIN), channel.FILES[target], item


def stage():
    require(os.environ["STAGE_BUCKET"] != os.environ["DOWNLOAD_BUCKET"], "Use a separate private bucket")
    return Bucket(os.environ["STAGE_BUCKET"])


def installers(folder, bucket, identity):
    for platform in ("MAC", "WINDOWS", "LINUX"):
        receive(bucket, os.environ[platform + "_BUNDLE"], folder)
    return channel.receipts(folder, identity, os.environ["GITHUB_RUN_ID"])


def prepare(folder, public, action, private):
    """No production write permissions. The private origin serves the actual channel paths."""
    run = os.environ["GITHUB_RUN_ID"]
    bucket = stage()
    prior = active()
    parent = channel.sha256(prior) if prior is not None else None
    old = None
    if prior is not None:
        old = channel.verified(prior, public, os.environ.get("PREVIOUS_RELEASE_KEY"))
        channel.check(old)
    if action == "qualify":
        identity = json.loads(os.environ["RELEASE_SOURCE"])
        offer = channel.next_offer(identity, installers(folder, bucket, identity), old)
        unchanged(offer)
    else:
        require(old and parent == os.environ["EXPECTED_OFFER"], "The channel changed. Review the current record.")
        offer = channel.withdraw(old)
    offer["previous_sha256"] = parent
    envelope = channel.seal(offer, private)
    sha = channel.sha256(envelope)
    _, commands = channel.read(envelope, public)
    if action == "qualify":
        (folder / "commands.json").write_bytes(channel.seal(commands, private))
    (folder / STABLE).write_bytes(envelope)
    store(bucket, f"candidates/{run}/{sha}/", folder, offer, sha)
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        print(f"candidate={sha}", file=output)


def store(bucket, prefix, folder, offer, sha):
    if offer["artifacts"]:
        for key, name, _ in objects(offer):
            bucket.write(prefix + key, folder / name)
        bucket.write(prefix + command_path(sha), folder / "commands.json")
    bucket.write(prefix + STABLE, folder / STABLE)


def candidate(folder, public, action, *, fetch=False):
    """Every phase consumes exactly what the signing job produced, including on a retry."""
    sha = os.environ["CANDIDATE"]
    require(channel.SHA256.fullmatch(sha), "Invalid candidate digest")
    if action == "release":
        prefix = f"sealed/{int(os.environ['QUALIFY_RUN'])}/{sha}/"
    else:
        prefix = f"candidates/{os.environ['GITHUB_RUN_ID']}/{sha}/"
    if fetch:
        bucket = stage()
        bucket.get(prefix + STABLE, folder / STABLE)
    envelope = (folder / STABLE).read_bytes()
    require(channel.sha256(envelope) == sha, "Unexpected release candidate")
    offer, commands = channel.read(envelope, public)
    if action == "withdraw":
        require(not offer["artifacts"] and offer["previous_sha256"] == os.environ["EXPECTED_OFFER"],
                "Withdrawal does not match the requested record")
        return offer
    require(offer["artifacts"], "A release must include downloads")
    commands_file = folder / "commands.json"
    if fetch:
        bucket.get(prefix + command_path(sha), commands_file)
    require(channel.verified(commands_file.read_bytes(), public) == commands, "Unexpected commands")
    if fetch:
        for key, name, item in objects(offer):
            bucket.get(prefix + key, folder / name)
            path = folder / name
            require(path.stat().st_size == item["size"] and digest(path) == item["sha256"],
                    f"Private bytes differ for {key}")
    return offer


def qualified(digest, run, attempt):
    release_checks.verify_qualification(run, attempt, os.environ["GITHUB_SHA"])
    release_checks.main("final", digest, wait=60, attempt=(run, attempt))


def approval(folder, *, resolve):
    """The private pointer is only a locator. GitHub and the signed bytes are authoritative."""
    who = json.loads(os.environ["RELEASE_SOURCE"])
    key = f"qualified/{who['release_id']}.json"
    pointer = folder / "qualification.json"
    bucket = stage()
    prior = bucket.get(key, pointer)
    if resolve:
        require(prior, "Missing private qualification")
        data = json.loads(pointer.read_bytes())
        sha, run, attempt = data["digest"], data["run"], data["attempt"]
        require(channel.SHA256.fullmatch(sha) and type(run) is int and run > 0
                and type(attempt) is int and attempt > 0, "Invalid qualification")
        qualified(sha, run, attempt)
        with open(os.environ["GITHUB_OUTPUT"], "a") as out:
            print(f"candidate={sha}\nqualify_run={run}\nqualify_attempt={attempt}", file=out)
    else:
        sha = os.environ["CANDIDATE"]
        require(qualification() == who, "The qualification changed")
        release_checks.main("final", sha, wait=60)
        approved = channel.canonical(dict(digest=sha, run=int(os.environ["GITHUB_RUN_ID"]),
                                          attempt=int(os.environ["GITHUB_RUN_ATTEMPT"])))
        if not prior or pointer.read_bytes() != approved:
            pointer.write_bytes(approved)
            bucket.write(key, pointer, previous=prior["ETag"] if prior else None)


def origin(bucket, offer, expected):
    """Read R2 directly. Never infer a write condition from the CDN."""
    with tempfile.TemporaryDirectory() as scratch:
        path = Path(scratch) / STABLE
        result = bucket.get(STABLE, path)
        if result is None:
            require(offer["previous_sha256"] is None, "The previous record disappeared")
            return None
        sha = digest(path)
        if sha == expected:
            return "current"
        require(sha == offer["previous_sha256"] and result["ETag"], "The channel advanced")
        return result["ETag"]


def windows_files(bucket, version):
    prefix = f"windows/{version}/"
    listing = bucket.request("list-objects-v2", "--prefix", prefix, "--no-paginate", "--max-keys", "2")
    require(not listing.get("IsTruncated") and [entry["Key"] for entry in listing.get("Contents", [])]
            == [prefix + channel.FILES["windows-x64"]], "Unexpected public Windows files")


def publish(folder, public, action, *, promote):
    sha = os.environ["CANDIDATE"]
    offer = candidate(folder, public, action)
    bucket = Bucket(os.environ["DOWNLOAD_BUCKET"])
    etag = origin(bucket, offer, sha)
    if action == "release" and etag != "current":
        commands = folder / "commands.json"
        run, attempt = int(os.environ["QUALIFY_RUN"]), int(os.environ["QUALIFY_ATTEMPT"])
        if not promote:
            unchanged(offer)
            qualified(sha, run, attempt)
            for key, name, item in objects(offer):
                path = folder / name
                require(digest(path) == item["sha256"], f"Changed {name}")
                bucket.write(key, path, cache=IMMUTABLE)
            bucket.write(command_path(sha), commands, cache=IMMUTABLE)
        windows_files(bucket, offer["version"])
        for key, _, item in objects(offer):
            read_back(key, item["sha256"], item["size"])
        read_back(command_path(sha), digest(commands), commands.stat().st_size)
        if promote:
            unchanged(offer)
            # A controller can retract a success while we verify public downloads.
            qualified(sha, run, attempt)
    if promote:
        if etag != "current":
            bucket.write(STABLE, folder / STABLE, previous=etag)
        if action == "withdraw":  # No live job follows an emergency withdrawal.
            read_back(STABLE, sha, (folder / STABLE).stat().st_size)
        print(f"Selected channel sequence {offer['sequence']} ({sha})")


def main(task):
    action = operation(task)
    if task == "live":
        sha = os.environ["CANDIDATE"]
        release_checks.main("live", sha)
        require(channel.sha256(active() or b"") == sha, "Unexpected live release")
        return
    public = os.environ["BOUBOU_RELEASE_KEY"]
    if task in ("check", "rehearse"):
        private = os.environ.pop("BOUBOU_SIGNING_KEY").encode()
        if task == "rehearse":
            require(action == "rehearse", "Private rehearsal only")
            # Sign and verify the actual file inventory in memory. It has no offer, sequence or download authority.
            with tempfile.TemporaryDirectory() as tmp:
                files = installers(Path(tmp), stage(), json.loads(os.environ["RELEASE_SOURCE"]))
                require(channel.verified(channel.seal(files, private), public) == files, "Private inventory mismatch")
            return
        channel.verified(channel.seal({}, private), public)
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            print(f"public_key={public}", file=output)
        return
    folder = Path(os.environ["RUNNER_TEMP"]) / "delivery"
    if task in ("prepare", "fetch", "seal", "resolve"):
        folder.mkdir()
    if task == "prepare":
        prepare(folder, public, action, os.environ.pop("BOUBOU_SIGNING_KEY").encode())
    elif task == "seal":
        sha = os.environ["CANDIDATE"]
        offer = candidate(folder, public, action, fetch=True)
        unchanged(offer)
        release_checks.main("private", sha, wait=60)
        store(stage(), f"sealed/{os.environ['GITHUB_RUN_ID']}/{sha}/", folder, offer, sha)
    elif task in ("accept", "resolve"):
        approval(folder, resolve=task == "resolve")
    elif task == "fetch":
        candidate(folder, public, action, fetch=True)
    elif task in ("upload", "promote"):
        publish(folder, public, action, promote=task == "promote")
    else:
        sys.exit("Unknown delivery step")


if __name__ == "__main__":
    main(*sys.argv[1:])
