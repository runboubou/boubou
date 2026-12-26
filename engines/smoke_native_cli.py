#!/usr/bin/env python3
"""Verify and relocate a native CLI candidate, optionally exercising warm offline Pocket speech."""

import argparse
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

from build_runner import HERE, TARGETS, app_files, tree_digest
import smoke_speech_api as pocket
from smoke_transcription_api import SmokeError, require, service

ROOT = HERE.parent
BUILD = runpy.run_path(str(ROOT / "packaging/build-macos.py"))
sha256 = BUILD["sha256"]
MAX_PACKED = BUILD["MAX_PACKED"]
MAX_UNPACKED = 4 * MAX_PACKED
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
            executable = relative == "boubou" or relative in BUILD["MAC_WORKERS"]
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


def verify(archive, destination, platform, version, source, manifest_digests=None):
    root, checksums = unpack(archive, destination, BUILD["native_name"](version, platform))
    required = {"boubou", "BUILD.json", "LICENSE", "THIRD_PARTY_NOTICES.txt", "qwen/runtime.json", "qwen/models.json"}
    if platform == "darwin-arm64":
        required.update(BUILD["MAC_WORKERS"])
    locked = {"LICENSE": ROOT / "LICENSE"}
    for name in app_files(platform):
        path = HERE / name
        for file in (p for p in path.rglob("*") if p.is_file()) if path.is_dir() else [path]:
            locked[f"qwen/{file.relative_to(HERE).as_posix()}"] = file
    if platform == "linux-x64":
        locked["qwen/runtime.json"] = HERE / "runner-linux-x64.json"
    required.update(locked)
    require(required <= checksums.keys(), f"missing required files: {sorted(required - checksums.keys())}")
    for relative, file in locked.items():
        require(checksums[relative] == sha256(file), f"source file mismatch: {relative}")
    if manifest_digests is not None:
        for name, digest in zip(("runtime.json", "models.json"), manifest_digests, strict=True):
            require(checksums[f"qwen/{name}"] == digest, f"locked manifest mismatch: {name}")
    runtime = json.loads((root / "qwen/runtime.json").read_bytes())
    model_files = json.loads((root / "qwen/models.json").read_bytes())
    host = TARGETS[("Darwin", "arm64") if platform == "darwin-arm64" else ("Linux", "x86_64")]["host"]
    markers = {"min_macos", "min_nvidia_driver", "min_glibc"}
    require(isinstance(runtime, dict) and {key: runtime[key] for key in markers & runtime.keys()} == host,
            "runner platform markers mismatch")
    require(type(runtime.get("size")) is int and runtime["size"] > 0
            and str(runtime.get("url", "")).startswith("https://")
            and all(re.fullmatch(HEX, str(runtime.get(key, ""))) for key in ("sha256", "tree_sha256", "sources_sha256"))
            and isinstance(runtime.get("entries"), list) and runtime["entries"], "invalid runner manifest")
    require(isinstance(model_files, list) and model_files and all(isinstance(item, dict) for item in model_files),
            "invalid model manifest")
    build = json.loads((root / "BUILD.json").read_bytes())
    expected = {
        "channel": "development", "version": version,
        "source_commit": source, "source_url": f"https://github.com/runboubou/boubou/commit/{source}",
        "target": BUILD["NATIVE_TARGETS"][platform], "cargo_lock_sha256": sha256(ROOT / "Cargo.lock"),
        "binary_sha256": checksums["boubou"], "public_distribution_review": "pending",
    }
    if platform == "darwin-arm64":
        expected.update({field: checksums[name] for name, field in BUILD["MAC_WORKERS"].items()})
    require(isinstance(build, dict) and all(build.get(key) == value for key, value in expected.items()),
            "native BUILD receipt mismatch")
    mac_fields = {"rustc", "clang", "sdk", "signing", "notarization", "another_mac_acceptance",
                  "models", *BUILD["MAC_WORKERS"].values()}
    if platform == "darwin-arm64":
        require(all(build.get(key) for key in mac_fields) and build["models"] == catalog(platform),
                "macOS BUILD provenance or catalog mismatch")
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
        if platform == "darwin-arm64":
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


def catalog(platform):
    if platform == "darwin-arm64":
        return [pocket.PROFILE, "whisper-large-v3-turbo", "whisper-base", "Qwen3.5-4B-Q4_K_M"]
    return json.loads((HERE / "catalog.json").read_bytes())["profiles"]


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
        with service(command, cache, True, profile=None, api="speech", env=env, cwd=cwd) as (port, key):
            pocket.exercise(port, key, stream=stream)
        print(f"Offline {'restart PCM' if stream else 'WAV'} passed; listener released", flush=True)


def check_cold_cache(cache):
    require(not cache.is_symlink() and cache.is_dir()
            and cache.stat().st_mode & 0o777 == 0o700 and not any(cache.iterdir()),
            "cold cache must be a private empty real directory")


def check_installed_runner(cache, runtime):
    root = cache
    for part in ("qwen", "runtimes", runtime["sha256"], "installed"):
        root = root / part
        require(not root.is_symlink() and root.is_dir(), "runner directory is missing or a symlink")
    engine = root.parent
    require({p.name for p in engine.parent.iterdir()} == {runtime["sha256"]},
            "unexpected runtime directory or residue")
    require({p.name for p in engine.iterdir()} == {"installed"}, "runtime archive or installation residue remains")
    require((root / "bin/python3").is_file(), "installed interpreter is missing")
    require(tree_digest(root) == runtime["tree_sha256"], "installed runner tree digest mismatch")


def check_cold(executable, cwd, env, cache):
    runtime = json.loads((executable.parent / "qwen/runtime.json").read_bytes())
    expected = pocket.selected_models(json.loads((executable.parent / "qwen/models.json").read_bytes()))
    check_cold_cache(cache)
    pocket.check_speech(executable, cache, expected, env=env, cwd=cwd,
                        check_runner=lambda: check_installed_runner(cache, runtime), cold_timeout=1800)


def prepare(archive, destination, runner, platform, version, source, manifest_digests):
    require(platform == "darwin-arm64", "inference preparation requires Apple Silicon")
    require(manifest_digests is not None and len(manifest_digests) == 2
            and all(re.fullmatch(HEX, digest) for digest in manifest_digests),
            "inference preparation requires both manifest digests")
    require(not destination.is_symlink() and not destination.exists(), "destination already exists or is a symlink")
    parent = destination.parent.resolve(strict=True)
    destination = parent / destination.name
    require(not destination.is_relative_to(ROOT.resolve()), "destination must be outside the checkout")
    with tempfile.TemporaryDirectory(prefix=".boubou-native-", dir=parent) as temporary:
        root = verify(archive, Path(temporary), platform, version, source, manifest_digests)
        if runner is not None:
            runtime = json.loads((root / "qwen/runtime.json").read_bytes())
            require(runner.is_file() and runner.stat().st_size == runtime["size"]
                    and sha256(runner) == runtime["sha256"], "runner size or SHA-256 mismatch")
        root.rename(destination)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--manifest-sha256", nargs=2, metavar=("RUNTIME", "MODELS"))
    operations = parser.add_mutually_exclusive_group()
    operations.add_argument("--offline-cache", type=Path, help="already warmed Pocket model cache on Apple Silicon")
    operations.add_argument("--prepare-for-inference", nargs="+", type=Path, metavar="PATH",
                            help="unpack to DEST and verify the optional Python RUNNER archive")
    operations.add_argument("--cold-linux-pocket", action="store_true")
    parser.add_argument("--archive-sha256")
    parser.add_argument("--binary-sha256")
    args = parser.parse_args()
    platform = pocket.candidate_platform()
    if args.cold_linux_pocket:
        require(platform == "linux-x64", "cold Pocket smoke requires Linux x86-64")
        require(args.manifest_sha256 is not None
                and all(re.fullmatch(HEX, digest) for digest in args.manifest_sha256)
                and all(re.fullmatch(HEX, digest or "") for digest in (args.archive_sha256, args.binary_sha256)),
                "cold Pocket smoke requires manifest, archive and binary digests")
        require(sha256(args.archive) == args.archive_sha256, "producer archive digest mismatch")
    else:
        require(args.archive_sha256 is None and args.binary_sha256 is None,
                "producer digests require cold Linux Pocket mode")
    require(args.offline_cache is None or platform == "darwin-arm64", "offline smoke requires Apple Silicon")
    source = BUILD["output"]("git", "rev-parse", "HEAD")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    if args.prepare_for_inference:
        destination, *runner = args.prepare_for_inference
        if len(runner) > 1:
            parser.error("--prepare-for-inference expects DEST [RUNNER]")
        prepare(args.archive, destination, runner[0] if runner else None, platform, version, source, args.manifest_sha256)
        return
    with tempfile.TemporaryDirectory(prefix="boubou-native-") as temporary:
        work = Path(temporary).resolve()
        root = verify(args.archive, work, platform, version, source, args.manifest_sha256)
        if args.cold_linux_pocket:
            require(sha256(root / "boubou") == args.binary_sha256, "producer binary digest mismatch")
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
        models = catalog(platform)
        check_cli(root / "boubou", cwd, env, version, models)
        moved = root.rename(work / "BouBou déplacé 原生")
        check_cli(moved / "boubou", cwd, env, version, models)
        print(f"{args.archive.name}: verified archive and CLI before/after relocation", flush=True)
        if args.offline_cache is not None:
            check_offline(moved / "boubou", cwd, env, args.offline_cache.resolve(strict=True))
        if args.cold_linux_pocket:
            cache.mkdir(mode=0o700)
            check_cold(moved / "boubou", cwd, env, cache)


if __name__ == "__main__":
    try:
        main()
    except (SmokeError, OSError, tarfile.TarError, ValueError, subprocess.SubprocessError, http.client.HTTPException) as error:
        sys.exit(f"Native CLI smoke failed: {error}")
