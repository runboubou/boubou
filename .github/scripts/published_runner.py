"""Point a freshly built runner's manifest at the identical runner a release already published, if there is one."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
from urllib.request import Request, urlopen

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "packaging/qwen"))
from build_runner import digest, download

ASSET = re.compile(r"boubou-qwen-runner-[0-9A-Za-z.-]+-darwin-arm64\.tar\.gz")
TAIL = 1024


class RunnerError(ValueError):
    """A published runner is not what GitHub or this build says it is."""


def releases(repository):
    pages = json.loads(subprocess.check_output(
        ["gh", "api", "--paginate", "--slurp", f"repos/{repository}/releases?per_page=100"]))
    return [release for page in pages for release in page]


def find(releases, repository, sha256, size):
    """The public address of the newest release asset with exactly these bytes, by GitHub's own record, or None."""
    for release in releases:
        if release["draft"]:
            continue
        for asset in release["assets"]:
            if not ASSET.fullmatch(asset["name"]) or asset.get("digest") != f"sha256:{sha256}":
                continue
            url = f"https://github.com/{repository}/releases/download/{release['tag_name']}/{asset['name']}"
            if asset["state"] != "uploaded" or asset["size"] != size or asset["browser_download_url"] != url:
                raise RunnerError(f"GitHub's record of {url} is inconsistent")
            return url
    return None


def check_range(url, archive):
    """Boubou resumes a download with a range request, so the address must answer one correctly."""
    size = archive.stat().st_size
    start = size - TAIL
    with urlopen(Request(url, headers={"Range": f"bytes={start}-{size - 1}"}), timeout=120) as response:
        if response.status != 206 or response.headers.get("Content-Range") != f"bytes {start}-{size - 1}/{size}":
            raise RunnerError(f"{url} does not support range requests")
        content = response.read(TAIL + 1)
    with archive.open("rb") as built:
        built.seek(start)
        if content != built.read():
            raise RunnerError(f"{url} returned the wrong range")


def publish(output, repository, releases):
    """Rewrite only the URL. The digests and source identity stay those of this build. Without an identical runner,
    keep the address where this version's release will put this one."""
    archive, manifest = output / "runner.tar.gz", output / "runtime.json"
    runtime = json.loads(manifest.read_text())
    if digest(archive) != runtime["sha256"] or archive.stat().st_size != runtime["size"]:
        raise RunnerError("The built runner does not match its manifest")
    url = find(releases, repository, runtime["sha256"], runtime["size"])
    if url is None:
        return None
    check_range(url, archive)
    with tempfile.TemporaryDirectory(dir=output) as temporary:
        download(url, runtime["sha256"], Path(temporary) / "runner.tar.gz")
    runtime["url"] = url
    manifest.write_text(json.dumps(runtime, indent=2) + "\n")
    return url


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="directory that build_runner.py filled")
    args = parser.parse_args()
    repository = os.environ["GITHUB_REPOSITORY"]
    print(publish(args.output.resolve(), repository, releases(repository)) or "")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        sys.exit(f"Cannot use a published runner: {error}")
