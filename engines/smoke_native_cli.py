#!/usr/bin/env python3
"""Verify and relocate a native CLI candidate, optionally exercising warm offline Pocket speech."""

import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unicodedata

from smoke import probe
import smoke_speech_api as pocket
from smoke_transcription_api import SmokeError, cold_cache, require, service

ROOT = Path(__file__).resolve().parents[1]
BUILD = runpy.run_path(str(ROOT / "packaging/build-macos.py"))
sha256 = BUILD["sha256"]
MAX_PACKED = BUILD["MAX_PACKED"]
MAX_UNPACKED = 3 * MAX_PACKED
HEX = r"[0-9a-f]{64}"


def unpack(archive, destination, name):
    require(archive.name == f"{name}.tar.gz", "wrong native archive name")
    require(0 < archive.stat().st_size <= MAX_PACKED, "compressed size exceeds native candidate limit")
    sidecar = archive.with_name(archive.name + ".sha256")
    require(sidecar.read_bytes() == f"{sha256(archive)}  {archive.name}\n".encode(), "archive sidecar mismatch")
    files, directories, seen = set(), set(), set()
    root = destination / name
    root.mkdir()
    total = 0
    with tarfile.open(archive, "r:gz") as tar:
        for member in tar:
            parts = member.name.split("/")
            require(parts[0] == name and not any(p in ("", ".", "..") for p in parts)
                    and not any(ord(c) < 32 or ord(c) == 127 or c == "\\" for c in member.name),
                    f"unsafe archive member: {member.name!r}")
            folded = unicodedata.normalize("NFC", member.name).casefold()
            require(folded not in seen, f"duplicate archive member: {member.name}")
            seen.add(folded)
            if member.isdir():
                require(member.size == 0, f"invalid directory member: {member.name}")
                directories.add("/".join(parts[1:]))
                continue
            require(len(parts) > 1 and member.type in (tarfile.REGTYPE, tarfile.AREGTYPE)
                    and member.sparse is None and 0 <= member.size <= MAX_UNPACKED - total,
                    f"non-regular or oversized archive member: {member.name}")
            total += member.size
            relative = "/".join(parts[1:])
            file = root.joinpath(*parts[1:])
            file.parent.mkdir(parents=True, exist_ok=True)
            executable = relative == "boubou" or relative in BUILD["WORKERS"]
            if executable:
                require(member.mode == 0o755, f"{relative} mode is not 0755")
            with tar.extractfile(member) as stream, file.open("xb") as output:
                shutil.copyfileobj(stream, output)
            if executable:
                file.chmod(0o755)
            files.add(relative)
    parents = {parent.as_posix() for file in files for parent in Path(file).parents} - {"."}
    require(directories <= parents | {""}, "unexpected archive directory")
    require("SHA256SUMS" in files, "missing SHA256SUMS")
    checksums = {}
    for line in (root / "SHA256SUMS").read_text().splitlines():
        match = re.fullmatch(rf"({HEX})  (.+)", line)
        require(match is not None, "invalid checksum entry")
        digest, relative = match.groups()
        require(relative not in checksums, f"duplicate checksum entry: {relative}")
        checksums[relative] = digest
    require(checksums.keys() == files - {"SHA256SUMS"}, "checksum membership mismatch")
    for relative, digest in checksums.items():
        require(sha256(root / relative) == digest, f"checksum mismatch: {relative}")
    return root, checksums


def verify(archive, destination, platform, version, source):
    root, checksums = unpack(archive, destination, BUILD["native_name"](version, platform))
    required = {"boubou", "BUILD.json", "LICENSE", "THIRD_PARTY_NOTICES.txt", *BUILD["WORKERS"]}
    mac = platform == "darwin-arm64"
    require(required <= checksums.keys(), f"missing required files: {sorted(required - checksums.keys())}")
    require(checksums["LICENSE"] == sha256(ROOT / "LICENSE"), "source file mismatch: LICENSE")
    build = json.loads((root / "BUILD.json").read_bytes())
    expected = {
        "channel": "development", "version": version,
        "source_commit": source, "source_url": f"https://github.com/runboubou/boubou/commit/{source}",
        "target": BUILD["NATIVE_TARGETS"][platform], "cargo_lock_sha256": sha256(ROOT / "Cargo.lock"),
        "binary_sha256": checksums["boubou"], "public_distribution_review": "pending",
    }
    expected.update({field: checksums[name] for name, field in BUILD["WORKERS"].items()})
    require(isinstance(build, dict) and all(build.get(key) == value for key, value in expected.items()),
            "native BUILD receipt mismatch")
    models = build.get("models")
    require(isinstance(models, list) and models and all(isinstance(m, str) and m.strip() for m in models)
            and len(set(models)) == len(models) and pocket.POCKET in models, "invalid model inventory")
    mac_fields = {"rustc", "clang", "sdk", "signing", "notarization", "another_mac_acceptance"}
    if mac:
        require(all(build.get(key) for key in mac_fields), "macOS BUILD provenance mismatch")
    else:
        require(not mac_fields & build.keys(), "unexpected macOS provenance in Linux receipt")
    licenses = [{"name": n, "url": u, "sha256": s} for n, u, s in BUILD["LICENSES"]]
    require(build.get("license_sources") == licenses, "license source receipt mismatch")
    for license in licenses:
        relative = f"licenses/{license['name']}"
        required.add(relative)
        require(checksums.get(relative) == license["sha256"], f"license text mismatch: {relative}")
    deps = build.get("dependencies")
    require(isinstance(deps, list) and deps, "missing dependency license receipts")
    packages = set()
    for dep in deps:
        require(isinstance(dep, dict) and all(re.fullmatch(r"[\w.+-]+", str(dep.get(key, "")))
                                             for key in ("name", "version"))
                and isinstance(dep.get("included_license_files"), list), "invalid dependency license receipt")
        package = f"{dep['name']}-{dep['version']}"
        packages.add(package)
        require(dep["included_license_files"], f"missing license for {package}")
        for name in dep["included_license_files"]:
            require(isinstance(name, str) and Path(name).name == name and name not in ("", ".", ".."),
                    "invalid dependency license name")
            required.add(f"licenses/dependencies/{package}/{name}")
    for package, digest, _, filename in BUILD["pinned_notices"]():
        if package in packages:
            relative = f"licenses/dependencies/{package}/{filename}"
            require(checksums.get(relative) == digest, f"license text mismatch: {relative}")
    optional = {"licenses/Rust-COPYRIGHT.html", "licenses/Rust-COPYRIGHT-library.html"}
    require(required <= checksums.keys(), f"missing license texts: {sorted(required - checksums.keys())}")
    require(checksums.keys() <= required | optional, f"unexpected archive files: {sorted(checksums.keys() - required - optional)}")
    for relative in checksums:
        if relative == "THIRD_PARTY_NOTICES.txt" or relative.startswith("licenses/"):
            require((root / relative).stat().st_size > 0, f"empty notice: {relative}")
    return root


def linux_receipt(root):
    """Match the Linux producer's inventory even when the Mac assembled the CLI archive."""
    files = {name: sha256(root / name) for name in ("boubou", *BUILD["WORKERS"])}
    models = json.loads((root / "BUILD.json").read_bytes())["models"]
    files["models.txt"] = hashlib.sha256(("\n".join(models) + "\n").encode()).hexdigest()
    return hashlib.sha256(BUILD["inventory"](files)).hexdigest()


def check_cli(executable, cwd, env, version, models):
    def run(*args):
        return subprocess.check_output([executable, *args], cwd=cwd, env=env, text=True, timeout=30)
    require(run("--version").splitlines() == [f"boubou {version}"], "CLI version mismatch")
    require(run("list").splitlines() == models, "CLI catalog mismatch")
    require("Usage: boubou serve" in run("serve", "--help"), "unexpected serve help")


def check_offline(executable, cwd, env, cache):
    link = cwd / "boubou"
    link.symlink_to(executable)
    for command, stream in ((executable, False), (link, True)):
        with service(command, cache, True, api="speech", env=env, cwd=cwd) as (port, key):
            pocket.exercise(port, key, stream=stream)
        print(f"Offline {'restart PCM' if stream else 'WAV'} passed; listener released", flush=True)


def prepare(archive, destination, platform, version, source, expected):
    require(platform == "darwin-arm64", "inference preparation requires Apple Silicon")
    require(sha256(archive) == expected, "producer archive digest mismatch")
    require(not destination.is_symlink() and not destination.exists(), "destination already exists or is a symlink")
    parent = destination.parent.resolve(strict=True)
    destination = parent / destination.name
    require(not destination.is_relative_to(ROOT.resolve()), "destination must be outside the checkout")
    with tempfile.TemporaryDirectory(prefix=".boubou-native-", dir=parent) as temporary:
        root = verify(archive, Path(temporary), platform, version, source)
        root.rename(destination)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    operations = parser.add_mutually_exclusive_group()
    operations.add_argument("--offline-cache", type=Path, help="already warmed Pocket model cache")
    operations.add_argument("--prepare-for-inference", type=Path, metavar="DEST",
                            help="verify and unpack the archive in a new folder")
    operations.add_argument("--cold-linux-pocket", action="store_true")
    parser.add_argument("--archive-sha256")
    parser.add_argument("--linux-sha256", help="Linux producer inventory digest")
    args = parser.parse_args()
    platform = pocket.candidate_platform()
    if args.cold_linux_pocket:
        require(platform == "linux-x64", "cold Pocket smoke requires Linux x86-64")
        require(all(re.fullmatch(HEX, digest or "") for digest in (args.archive_sha256, args.linux_sha256)),
                "cold Pocket smoke requires archive and Linux inventory digests")
    if args.archive_sha256 and not args.prepare_for_inference:
        require(sha256(args.archive) == args.archive_sha256, "producer archive digest mismatch")
    require((args.linux_sha256 is not None) == (platform == "linux-x64"),
            "Linux producer inventory digest required only on Linux")
    source = BUILD["output"]("git", "rev-parse", "HEAD")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    if args.prepare_for_inference:
        prepare(args.archive, args.prepare_for_inference, platform, version, source, args.archive_sha256)
        return
    with tempfile.TemporaryDirectory(prefix="boubou-native-") as temporary:
        work = Path(temporary).resolve()
        root = verify(args.archive, work, platform, version, source)
        if platform == "linux-x64":
            require(linux_receipt(root) == args.linux_sha256, "producer inventory mismatch")
        cwd, home, cache, voices = (work / name for name in ("cwd", "home", "cache", "voices"))
        for path in (cwd, home, voices):
            path.mkdir()
        env = {"PATH": "", "HOME": str(home), "BOUBOU_HOME": str(cache), "BOUBOU_VOICES_DIR": str(voices)}
        if not args.cold_linux_pocket:
            cache.mkdir()
        else:
            tmp = work / "tmp"
            tmp.mkdir(mode=0o700)
            env.update(TMPDIR=str(tmp), CUDA_VISIBLE_DEVICES="")
        models = json.loads((root / "BUILD.json").read_bytes())["models"]
        check_cli(root / "boubou", cwd, env, version, models)
        moved = root.rename(work / "BouBou déplacé 原生")
        check_cli(moved / "boubou", cwd, env, version, models)
        probe(moved / "boubou")
        print(f"{args.archive.name}: verified archive and CLI before/after relocation", flush=True)
        if args.offline_cache is not None:
            check_offline(moved / "boubou", cwd, env, args.offline_cache.resolve(strict=True))
        if args.cold_linux_pocket:
            pocket.check_speech(moved / "boubou", cold_cache(cache), cwd=cwd, env=env, cold_timeout=1800)


if __name__ == "__main__":
    try:
        main()
    except (SmokeError, OSError, tarfile.TarError, ValueError, subprocess.SubprocessError, http.client.HTTPException) as error:
        sys.exit(f"Native CLI smoke failed: {error}")
