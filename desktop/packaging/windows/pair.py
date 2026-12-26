"""Build and inspect two unsigned desktop versions, and BouBou Setup around any of them."""

import copy
import json
import mmap
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tomllib
import zipfile

import licenses
import stage

VERSIONS = ("0.0.10-boubouproof", "0.0.11-boubouproof")
SLOTS = ("A", "B")
TARGET = "x86_64-pc-windows-msvc"


def export_source(scratch):
    commit = subprocess.run(["git", "rev-parse", "HEAD"], cwd=stage.ROOT, check=True,
                            capture_output=True, text=True, timeout=15).stdout.strip()
    stage.require(re.fullmatch(r"[0-9a-f]{40,64}", commit), "Invalid commit identity")
    archive = scratch / "source.zip"
    with archive.open("wb") as out:
        subprocess.run(["git", "archive", "--format=zip", "-0", commit], cwd=stage.ROOT,
                       stdout=out, check=True, timeout=120)
    source = scratch / "src"
    source.mkdir()
    with zipfile.ZipFile(archive) as contents:
        contents.extractall(source)
    return source, commit


def set_fixture_version(source, manifest_template, lock_template, version):
    manifest = tomllib.loads(manifest_template)
    lock = tomllib.loads(lock_template)
    original = manifest["workspace"]["package"]["version"]
    members = {"boubou", "boubou-runtime", "boubou-desktop", "boubou-game-link", "boubou-server",
               "boubou-pocket", "boubou-whisper", "boubou-llama"}

    def member(p):
        return p["name"] in members and "source" not in p

    local = [p for p in lock["package"] if member(p)]
    stage.require(len(local) == len(members) and {p["name"] for p in local} == members
                  and all(p["version"] == original for p in local), "Unexpected local lock entries")
    pattern = r'(?m)^\[workspace\.package\]\s*\n(?:(?!\[).*(?:\n|$))*'
    tables = list(re.finditer(pattern, manifest_template))
    stage.require(len(tables) == 1, "Expected one root package table")
    def replace_version(text):
        updated, count = re.subn(r'(?m)^(version\s*=\s*)"[^"]*"',
                                 lambda m: m.group(1) + json.dumps(version), text)
        stage.require(count == 1, "Expected one package version")
        return updated
    table = tables[0]
    updated_manifest = (manifest_template[:table.start()] + replace_version(table.group())
                        + manifest_template[table.end():])
    blocks = list(re.finditer(r'(?ms)^\[\[package\]\]\s*\n.*?(?=^\[\[package\]\]|\Z)', lock_template))
    updated_lock = lock_template
    for block in reversed(blocks):
        if member(tomllib.loads(block.group())["package"][0]):
            updated_lock = updated_lock[:block.start()] + replace_version(block.group()) + updated_lock[block.end():]
    expected_manifest, expected_lock = copy.deepcopy(manifest), copy.deepcopy(lock)
    expected_manifest["workspace"]["package"]["version"] = version
    for package in expected_lock["package"]:
        if member(package):
            package["version"] = version
    stage.require(tomllib.loads(updated_manifest) == expected_manifest and tomllib.loads(updated_lock) == expected_lock,
                  "Version rewrite changed other metadata")
    (source / "Cargo.toml").write_text(updated_manifest, encoding="utf-8", newline="\n")
    (source / "Cargo.lock").write_text(updated_lock, encoding="utf-8", newline="\n")


def cargo_build(source, target, version, binary, **more):
    env = os.environ.copy()
    env.update(CARGO_BUILD_BUILD_DIR=str(target), RUSTC_WRAPPER="", RUSTC_WORKSPACE_WRAPPER="",
               CARGO_PROFILE_DEV_DEBUG="0", **more)
    return subprocess.run(["cargo", "build", "--frozen", "--target", TARGET, "--target-dir", str(target),
                           "-p", f"boubou-desktop@{version}", "--bin", binary,
                           "--message-format=json-render-diagnostics"],
                          cwd=source, env=env, stdout=subprocess.PIPE, text=True, timeout=420)


def build_setup(source, target, version, raw, out):
    """Build BouBou Setup around Velopack's own Setup `raw`."""
    cargo_build(source, target, version, "boubou-setup", BOUBOU_VELOPACK_SETUP=str(raw)).check_returncode()
    exe = target / TARGET / "debug/boubou-setup.exe"
    stage.require_clean_start(exe)
    shutil.copyfile(exe, out)
    stage.require(raw.read_bytes() in out.read_bytes(), "BouBou Setup does not carry this version")


def build_desktop(source, target, version, other_version):
    result = cargo_build(source, target, version, "boubou-desktop")
    exe = target / TARGET / "debug" / stage.APP
    artifacts = []
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") == "compiler-message":
            print(message.get("message", {}).get("rendered") or "", end="", file=sys.stderr)
        if (message.get("reason") == "compiler-artifact" and
                Path(message.get("manifest_path", "")).resolve() == (source / "desktop/Cargo.toml").resolve() and
                message.get("target", {}).get("name") == "boubou-desktop" and
                message.get("target", {}).get("kind") == ["bin"] and
                not message.get("profile", {}).get("test")):
            artifacts.append(message)
    result.check_returncode()
    stage.require(len(artifacts) == 1, "Expected exactly one desktop compiler artifact")
    artifact = artifacts[0]
    stage.require(artifact.get("fresh") is False and artifact.get("executable") and
                  Path(artifact["executable"]).resolve() == exe.resolve() and
                  artifact["package_id"].endswith(f"#boubou-desktop@{version}"),
                  "Unexpected desktop compiler artifact")
    with exe.open("rb") as file:
        with mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ) as data:
            stage.require(data.find(version.encode()) >= 0 and data.find(other_version.encode()) < 0,
                          "Desktop version literals differ from build")
    return {"version": version, "sha256": stage.digest_file(exe)}


def build_pair(scratch):
    source, commit = export_source(scratch)
    manifest = (source / "Cargo.toml").read_text(encoding="utf-8")
    lock = (source / "Cargo.lock").read_text(encoding="utf-8")
    tool = stage.prepare_tool(scratch)
    licenses.build(scratch / "licenses")
    receipts = []
    for slot, version, other in zip(SLOTS, VERSIONS, reversed(VERSIONS)):
        set_fixture_version(source, manifest, lock, version)
        receipt = build_desktop(source, scratch / "target", version, other)
        directory = scratch / slot
        directory.mkdir()
        stage.pack(scratch / "target" / TARGET / "debug" / stage.APP, directory, version=version, tool=tool,
                   texts=scratch / "licenses")
        receipts.append(receipt)
    return commit, receipts


def verify_pair(scratch, receipts):
    stage.require(len(receipts) == 2 and [r["version"] for r in receipts] == list(VERSIONS),
                  "Unexpected fixture versions")
    stage.require(tuple(int(v.split("-", 1)[0].split(".")[-1]) for v in VERSIONS) == (10, 11),
                  "Expected ordered fixture versions")
    records = []
    for slot, version, receipt in zip(SLOTS, VERSIONS, receipts):
        directory = scratch / slot
        setup = directory / "pack" / stage.SETUP
        package = directory / "pack" / f"{stage.PACKAGE}-{version}-full.nupkg"
        inventory = stage.payload_inventory(setup, package, directory, version, scratch / "licenses",
                                             receipt["sha256"])
        stage.require((directory / stage.INVENTORY).read_bytes() == stage.inventory_bytes(inventory),
                      "Inventory differs from inspected payload")
        for role in ("setup", "desktop", "updater-uninstaller", "launcher-stub"):
            stage.require(not inventory["files"][role]["embedded_certificate_present"],
                          f"Expected unsigned {role}")
        records.append(inventory)
    for role in ("desktop", "full-package", "setup"):
        stage.require(records[0]["files"][role]["sha256"] != records[1]["files"][role]["sha256"],
                      f"Expected distinct {role} fixtures")
    return records
