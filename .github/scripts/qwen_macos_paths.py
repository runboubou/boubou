#!/usr/bin/env python3
"""Conservatively classify the exact pull-request merge checked out by Actions."""

import os
import subprocess
import sys

PREFIXES = (b"src/modular/windows/", b"packaging/qwen/windows/")


def git(*args):
    return subprocess.check_output(["git", *args], stderr=subprocess.DEVNULL)


def windows_only(merge, base, head):
    if git("rev-parse", "--is-shallow-repository").strip() != b"false":
        return False
    if git("rev-list", "--parents", "-1", "HEAD").split() != [s.encode("ascii") for s in (merge, base, head)]:
        return False
    bases = git("merge-base", "--all", base, head).split()
    if len(bases) != 1:
        return False
    for left, right in ((bases[0].decode("ascii"), head), (base, merge)):
        paths = git("diff-tree", "-r", "--no-commit-id", "--name-only", "-z", "--no-renames", "--ignore-submodules=none", left, right, "--")
        if not paths or not paths.endswith(b"\0"):
            return False
        if not all(path and path.startswith(PREFIXES) for path in paths[:-1].split(b"\0")):
            return False
    return True


def main():
    try:
        result = windows_only(os.environ["GITHUB_SHA"], os.environ["BASE_SHA"], os.environ["HEAD_SHA"])
    except (KeyError, UnicodeError, OSError, subprocess.SubprocessError):
        result = False
    print(f"windows_only={'true' if result else 'false'}")


if __name__ == "__main__":
    main()
