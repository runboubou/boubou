#!/usr/bin/env python3
"""Prepare verified, private inputs for packaged transcription characterization."""

import hashlib
import os
from pathlib import Path, PurePosixPath
import re
import stat

import smoke_native_cli as native
import smoke_transcription_api as shared

require = shared.require


def full_models(manifest, profile):
    """Select the same profile-owned and unowned files as full preparation."""
    require(isinstance(manifest, list), "invalid model manifest")
    selected = {}
    for item in manifest:
        require(isinstance(item, dict), "invalid model record")
        owner, owners = item.get("profile"), item.get("profiles", [])
        require(owner is None or isinstance(owner, str), "invalid model profile")
        require(isinstance(owners, list) and all(isinstance(value, str) for value in owners), "invalid model profiles")
        if (owner is not None and owner != profile) or (owners and profile not in owners):
            continue
        path, size, digest = item.get("path"), item.get("size"), item.get("sha256")
        require(isinstance(path, str) and path and not PurePosixPath(path).is_absolute()
                and all(part not in ("", ".", "..") for part in path.split("/"))
                and "\\" not in path and not any(ord(c) < 32 or ord(c) == 127 for c in path), "unsafe model path")
        require(path not in selected and type(size) is int and size > 0
                and isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest), "invalid or duplicate model receipt")
        selected[path] = (size, digest)
    require(selected, "no model files selected")
    return selected


def copy_verified(source, destination, size, digest):
    """Copy a regular file, hashing the copied bytes against its receipt."""
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(source, flags)
    try:
        require(stat.S_ISREG(os.fstat(fd).st_mode), "source is not a regular file")
        checksum = hashlib.sha256()
        copied = 0
        with os.fdopen(fd, "rb", closefd=False) as src, destination.open("xb") as dst:
            while block := src.read(1024 * 1024):
                copied += len(block)
                require(copied <= size, "source size mismatch")
                checksum.update(block)
                dst.write(block)
        require(copied == size and checksum.hexdigest() == digest, "source size or digest mismatch")
    finally:
        os.close(fd)


def stage(archive, runner, seed, workspace, *, platform, version, source, manifest_digests, mode):
    """Verify a candidate and stage its runner and selected seed files in a fresh workspace."""
    require(mode in ("transcription", "full"), "invalid service mode")
    require(platform in ("darwin-arm64", "linux-x64"), "unsupported candidate platform")
    require(len(manifest_digests) == 2 and all(isinstance(d, str) and re.fullmatch(r"[0-9a-f]{64}", d) for d in manifest_digests), "both manifest digests are required")
    require(workspace.is_absolute() and workspace.is_dir() and not workspace.is_symlink()
            and not any(workspace.iterdir()), "workspace must be a fresh real directory")
    require(seed.is_absolute() and seed.is_dir() and not seed.is_symlink(), "seed must be a real directory")
    candidate_dir = workspace / "candidate"
    candidate_dir.mkdir(mode=0o700)
    candidate = native.verify(archive, candidate_dir, platform, version, source, manifest_digests)
    runtime = shared.read_json(candidate / "qwen/runtime.json")
    manifest = shared.read_json(candidate / "qwen/models.json")
    profile = shared.PROFILE if platform == "darwin-arm64" and mode == "transcription" else shared.LINUX_PROFILE
    if mode == "full":
        models = full_models(manifest, profile)
    elif platform == "darwin-arm64":
        models = shared.selected_models(manifest, receipts=True)
    else:
        models = shared.linux_selected_models(manifest)
    cache = workspace / "cache"
    cache.mkdir(mode=0o700)
    shared.cold_cache(cache, runtime, platform=platform)
    runner_target = cache / "qwen" / "runtimes" / runtime["sha256"] / "runner.tar.gz"
    runner_target.parent.mkdir(parents=True)
    copy_verified(runner, runner_target, runtime["size"], runtime["sha256"])
    seed_qwen = seed / "qwen"
    require(stat.S_ISDIR(seed_qwen.lstat().st_mode), "seed qwen directory is not real")
    for relative, (size, digest) in models.items():
        current = seed_qwen
        for part in relative.split("/")[:-1]:
            current = current / part
            require(stat.S_ISDIR(current.lstat().st_mode), "model path contains a symlink or non-directory")
        target = cache / "qwen" / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        copy_verified(current / relative.split("/")[-1], target, size, digest)
    for name in ("home", "work", "voices", "tmp", "evidence"):
        (workspace / name).mkdir(mode=0o700)
    return candidate, cache, profile
