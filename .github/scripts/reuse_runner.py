"""Reuse the newest published Mac runner while its sources are unchanged."""

import argparse
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
# #99 added the builder and smoke script to the digest without changing the runner's contents.
# This exact transition accepts beta.9's existing proof; any later builder change requires a build.
REUSE_BUILDER = "e2647ed112eb4fda115411bb9a0ce0139a96577b"
LEGACY_RUNNER = "41e327889bf5f96d30056b964424883deb79ec6aeeaf308a91e9f275292a46ec"
LEGACY_URL = "https://github.com/runboubou/boubou/releases/download/v0.1.0-beta.9/boubou-qwen-runner-0.1.0-beta.9-darwin-arm64.tar.gz"


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT)


def available(commit):
    if len(commit) != 40 or any(c not in "0123456789abcdef" for c in commit):
        raise ValueError("Invalid source commit")
    if subprocess.run(["git", "cat-file", "-e", f"{commit}^{{commit}}"], cwd=ROOT,
                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode:
        subprocess.run(["git", "fetch", "--quiet", "--depth=1", "origin", commit], cwd=ROOT, check=True)


def blob(ref, path):
    return git("rev-parse", f"{ref}:{path}").decode().strip()


def api(path):
    repository = os.environ["GITHUB_REPOSITORY"]
    return json.loads(subprocess.check_output(["gh", "api", f"repos/{repository}/{path}"]))


def successful(run, workflow, commit=None):
    # A pull request from a fork runs its own copy of the workflow, so its success proves nothing.
    return (run.get("conclusion") == "success" and run.get("status") == "completed"
            and run.get("path") == f".github/workflows/{workflow}"
            and (run["head_repository"] or {}).get("id") == run["repository"]["id"]
            and (commit is None or run.get("head_sha") == commit))


def published_release(build):
    commit, version = build["source_commit"], build["version"]
    available(commit)
    runs = api(f"actions/workflows/release.yml/runs?head_sha={commit}&status=success")["workflow_runs"]
    return any(successful(run, "release.yml", commit) and run.get("head_branch") == f"v{version}"
               and run.get("event") == "push" for run in runs)


def compatible_runner(manifest, full, legacy, builder, same_smoke):
    return (manifest.get("sources_sha256") == full or
            (manifest.get("sources_sha256") == legacy and builder == REUSE_BUILDER
             and same_smoke and manifest.get("sha256") == LEGACY_RUNNER
             and manifest.get("url") == LEGACY_URL))


def runner(published, output):
    build = json.loads((published / "BUILD.json").read_text())
    if not published_release(build):
        return False
    module_path = ROOT / "packaging/qwen/build_runner.py"
    sys.path.insert(0, str(module_path.parent))
    spec = importlib.util.spec_from_file_location("build_runner", module_path)
    builder = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(builder)
    target = builder.TARGETS["Darwin", "arm64"]
    legacy = {key: value for key, value in target.items() if key != "tools"}
    manifest_path = published / "qwen/runtime.json"
    manifest = json.loads(manifest_path.read_text())
    if not compatible_runner(manifest, builder.sources_digest(target), builder.sources_digest(legacy),
                             blob("HEAD", "packaging/qwen/build_runner.py"),
                             blob("HEAD", "packaging/qwen/smoke.py") ==
                             blob(build["source_commit"], "packaging/qwen/smoke.py")):
        return False
    # Keep URL, digest and all provenance exactly as the verified package published them.
    builder.download(manifest["url"], manifest["sha256"], output / "runner.tar.gz")
    if (output / "runner.tar.gz").stat().st_size != manifest["size"]:
        raise ValueError("Reused runner has the wrong size")
    shutil.copyfile(manifest_path, output / "runtime.json")
    builder.ship_app(output)
    print(f"Reusing the immutable runner verified by v{build['version']}", file=sys.stderr)
    return True


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("published", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    try:
        reused = runner(args.published, args.output)
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"Cannot reuse the published runner: {error}", file=sys.stderr)
        # A partial runner is not handed to another build.
        if (args.output / "runner.tar.gz").exists():
            return 2
        reused = False
    return 0 if reused else 1


if __name__ == "__main__":
    sys.exit(main())
