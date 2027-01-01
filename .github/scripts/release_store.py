"""Pass exact release files between trusted jobs through private R2 storage."""

import argparse
import hashlib
import json
import os
from pathlib import Path, PureWindowsPath
import re
import shutil
import subprocess
import tarfile
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[2]


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


class Bucket:
    def __init__(self, name):
        self.name = name
        self.endpoint = os.environ["AWS_ENDPOINT_URL_S3"]
        if not re.fullmatch(r"https://[0-9a-f]{32}(?:\.(?:eu|fedramp))?\.r2\.cloudflarestorage\.com", self.endpoint):
            raise ValueError("Expected the account's R2 endpoint")
        if not name or not os.environ.get("AWS_ACCESS_KEY_ID") or not os.environ.get("AWS_SECRET_ACCESS_KEY"):
            raise ValueError("Missing R2 configuration")

    def request(self, operation, *args):
        command = ["aws", "s3api", operation, "--endpoint-url", self.endpoint, "--region", "auto",
                   "--bucket", self.name, "--output", "json", "--no-cli-pager", *args]
        # R2 has its own supported checksum algorithms. Verify the actual bytes independently.
        env = dict(os.environ, AWS_EC2_METADATA_DISABLED="true", AWS_REQUEST_CHECKSUM_CALCULATION="when_required",
                   AWS_RESPONSE_CHECKSUM_VALIDATION="when_required")
        result = subprocess.run(command, env=env, capture_output=True, text=True, timeout=900)
        if result.returncode:
            if operation == "get-object" and "(NoSuchKey)" in result.stderr:
                return None
            raise RuntimeError(f"R2 {operation} failed: {result.stderr.strip()}")
        return json.loads(result.stdout)

    def get(self, key, path):
        return self.request("get-object", "--key", key, path)

    def write(self, key, path, *, previous=None, cache="no-store"):
        """Create once or replace a known revision. A lost reply may have committed the write."""
        if path.stat().st_size >= 5 * 1024**3:
            raise ValueError("The release file exceeds the R2 single upload limit")
        condition = ("--if-match", previous) if previous else ("--if-none-match", "*")
        mime = "application/json" if key.endswith(".json") else "application/octet-stream"
        try:
            self.request("put-object", "--key", key, "--body", path, "--content-type", mime,
                         "--cache-control", cache, *condition)
        except (RuntimeError, subprocess.TimeoutExpired):
            with tempfile.TemporaryDirectory() as tmp:
                copy = Path(tmp) / "copy"
                if self.get(key, copy) is None or digest(copy) != digest(path):
                    raise


def reserved_version():
    """The version tag this run may pin final bytes for, or None for a private build."""
    event = os.environ["GITHUB_EVENT_NAME"]
    if event == "release":
        return os.environ["GITHUB_REF_NAME"]
    if event != "workflow_dispatch":
        return None
    inputs = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())["inputs"]
    if inputs["operation"] != "qualify":
        return None
    commit = os.environ["GITHUB_SHA"]
    if (os.environ["GITHUB_REF"] != "refs/heads/main" or os.environ["GITHUB_REF_PROTECTED"] != "true"
            or inputs["expected"] != commit):
        raise ValueError("Qualification requires the exact commit on protected main")
    # Received files share the checkout, so read the version from the commit itself.
    manifest = subprocess.check_output(["git", "show", f"{commit}:Cargo.toml"], cwd=ROOT, encoding="utf-8")
    return f"v{tomllib.loads(manifest)['workspace']['package']['version']}"


def transfer(bucket, source, names, *, reserve=()):
    """Only declared regular files may cross a build or signing boundary."""
    version = reserved_version() if reserve else None
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "files.tar"
        with tarfile.open(path, "w", dereference=True) as archive:
            source = source.resolve()
            for name in (*names, *reserve):
                entry = source / name
                for file in [entry, *sorted(entry.rglob("*"))]:
                    relative = file.relative_to(source)
                    if ".." in relative.parts or file.resolve() != source / relative:
                        raise ValueError(f"Invalid release path: {relative}")
                    if file.is_dir():
                        continue
                    if not file.is_file():
                        raise ValueError(f"Expected a regular file: {relative}")
                    archive.add(file, arcname=relative.as_posix(), recursive=False)
            if not archive.members:
                raise ValueError("No release files")
        sha = digest(path)
        bucket.write(f"runs/{os.environ['GITHUB_RUN_ID']}/{sha}.tar", path)
        if version:
            # Pin the platform's final bytes in one write after staging succeeds. Retry
            # comparisons exclude tar headers and evidence containing the run ID.
            hashes = {}
            with tarfile.open(path, "r:") as archive:
                for name in reserve:
                    with archive.extractfile(name) as stream:
                        hashes[name] = hashlib.file_digest(stream, "sha256").hexdigest()
            lock = Path(tmp) / "files.json"
            lock.write_bytes(json.dumps(hashes, sort_keys=True).encode())
            bucket.write(f"versions/{version}/{os.environ['RUNNER_OS']}.json", lock)
        return sha


def receive(bucket, sha, destination):
    if not re.fullmatch("[0-9a-f]{64}", sha):
        raise ValueError("Missing release transfer digest")
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "files.tar"
        if bucket.get(f"runs/{os.environ['GITHUB_RUN_ID']}/{sha}.tar", path) is None or digest(path) != sha:
            raise ValueError("Release transfer does not match the producing job")
        with tarfile.open(path, "r:") as archive:
            for member in archive:
                target = destination / member.name
                if (not member.isfile() or "\\" in member.name or ".." in Path(member.name).parts
                        or PureWindowsPath(member.name).anchor
                        or target.resolve() != destination.resolve() / member.name):
                    raise ValueError("Invalid release file")
                target.parent.mkdir(parents=True, exist_ok=True)
                with archive.extractfile(member) as src, target.open("xb") as dst:
                    shutil.copyfileobj(src, dst)
                if member.mode & 0o111:
                    target.chmod(0o755)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(required=True, dest="action")
    put = commands.add_parser("put")
    put.add_argument("source", type=Path)
    put.add_argument("names", nargs="*")
    put.add_argument("--reserve", nargs="+", default=[], help="Final downloads to pin for this version and include")
    get = commands.add_parser("get")
    get.add_argument("sha")
    get.add_argument("destination", type=Path)
    args = parser.parse_args()
    stage = Bucket(os.environ["STAGE_BUCKET"])
    if args.action == "put":
        sha = transfer(stage, args.source, args.names, reserve=args.reserve)
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            print(f"digest={sha}", file=output)
    else:
        receive(stage, args.sha, args.destination)
