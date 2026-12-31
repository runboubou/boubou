"""Build and inspect two unsigned versions of the app, and BouBou Setup around any of them."""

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
               *licenses.NATIVE["WORKERS"]}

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


def cargo_build(source, target, version, *binaries, **more):
    env = os.environ.copy()
    env.update(CARGO_BUILD_BUILD_DIR=str(target), RUSTC_WRAPPER="", RUSTC_WORKSPACE_WRAPPER="",
               CARGO_PROFILE_DEV_DEBUG="0",
               # These builds have no workers and no signature, which a release must refuse.
               BOUBOU_SETUP_FIXTURE="1", **more)
    return subprocess.run(["cargo", "build", "--frozen", "--target", TARGET, "--target-dir", str(target),
                           # Always both, so that Setup reuses what the programs built.
                           "-p", f"boubou-desktop@{version}", "-p", f"boubou@{version}",
                           *(flag for name in binaries for flag in ("--bin", name)),
                           "--message-format=json-render-diagnostics"],
                          cwd=source, env=env, stdout=subprocess.PIPE, encoding="utf-8", timeout=420)


def build_setup(source, target, version, raw, out):
    """Build BouBou Setup of `version`, as `source` has it, around Velopack's own Setup `raw` of that version."""
    cargo_build(source, target, version, "boubou-setup", BOUBOU_VELOPACK_SETUP=str(raw)).check_returncode()
    exe = target / TARGET / "debug/boubou-setup.exe"
    stage.require_clean_start(exe)
    shutil.copyfile(exe, out)
    before, payload, after = out.read_bytes().partition(raw.read_bytes())
    stage.require(payload, "BouBou Setup does not carry this version")
    stage.require(version.encode() in before + after, "BouBou Setup is of another version than what it carries")


def build_programs(source, target, version, other_version):
    result = cargo_build(source, target, version, *stage.PROGRAMS.values())
    artifacts = []
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") == "compiler-message":
            print(message.get("message", {}).get("rendered") or "", end="", file=sys.stderr)
        if (message.get("reason") == "compiler-artifact" and
                message.get("target", {}).get("kind") == ["bin"] and
                not message.get("profile", {}).get("test")):
            artifacts.append(message)
    result.check_returncode()
    by_name = {artifact["target"]["name"]: artifact for artifact in artifacts}
    stage.require(len(artifacts) == len(by_name) and by_name.keys() == set(stage.PROGRAMS.values()),
                  "Expected exactly one compiler artifact for each program")
    paths = stage.programs(target / TARGET / "debug")
    for role, name in stage.PROGRAMS.items():
        artifact = by_name[name]
        folder, package = ("cli", "boubou") if role == "cli" else ("desktop", "boubou-desktop")
        stage.require(artifact.get("fresh") is False and artifact.get("executable") and
                      Path(artifact["executable"]).resolve() == paths[role].resolve() and
                      Path(artifact["manifest_path"]).resolve() == (source / folder / "Cargo.toml").resolve() and
                      artifact["package_id"].endswith(f"#{package}@{version}"),
                      f"Unexpected {name} compiler artifact")
        if role == "cli-launcher":  # It need not know its version.
            continue
        with paths[role].open("rb") as file:
            with mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ) as data:
                stage.require(data.find(version.encode()) >= 0 and data.find(other_version.encode()) < 0,
                              f"Version literals in {name} differ from build")
    return {"version": version, "programs": stage.digests(paths)}


def build_pair(scratch):
    source, commit = export_source(scratch)
    manifest = (source / "Cargo.toml").read_text(encoding="utf-8")
    lock = (source / "Cargo.lock").read_text(encoding="utf-8")
    tool = stage.prepare_tool(scratch)
    licenses.build(scratch / "licenses")
    receipts = []
    for slot, version, other in zip(SLOTS, VERSIONS, reversed(VERSIONS)):
        set_fixture_version(source, manifest, lock, version)
        receipt = build_programs(source, scratch / "target", version, other)
        directory = scratch / slot
        directory.mkdir()
        stage.pack(stage.programs(scratch / "target" / TARGET / "debug"), directory, version=version, tool=tool,
                   texts=scratch / "licenses")
        # Before the source gets the next version, so that Setup is of the version that it carries.
        build_setup(source, scratch / "target", version, directory / "pack" / stage.SETUP,
                    scratch / f"BouBou-Setup-{slot}.exe")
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
                                             receipt["programs"])
        stage.require((directory / stage.INVENTORY).read_bytes() == stage.inventory_bytes(inventory),
                      "Inventory differs from inspected payload")
        for role in ("setup", *stage.EXECUTABLES):
            stage.require(not inventory["files"][role]["embedded_certificate_present"],
                          f"Expected unsigned {role}")
        records.append(inventory)
    for role in ("desktop", "cli", "full-package", "setup"):
        stage.require(records[0]["files"][role]["sha256"] != records[1]["files"][role]["sha256"],
                      f"Expected distinct {role} fixtures")
    return records
