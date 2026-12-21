"""Build the private, unsigned Windows Setup fixture, not a release package."""

import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import time
import tomllib
from urllib.request import urlopen
import xml.etree.ElementTree as ET
import zipfile

ROOT = Path(__file__).resolve().parents[3]
APP = "boubou-desktop.exe"
PACKAGE = "BouBouSetupProof"
TOOL_VERSION = "1.2.161"
# Velopack source: 92d6a1c91716729d449034df5c50307dcce39493
TOOL_URL = (f"https://github.com/velopack/velopack/releases/download/{TOOL_VERSION}/"
            f"vpk.{TOOL_VERSION}.nupkg")
TOOL_SIZE = 146_884_263
TOOL_SHA256 = "2b56ce117f803fc70c103cb423bd040e395e40370f6ff6e10818e9ff9c26a323"
UPDATE_SHA256 = "acefb4a2cb46cc77ed3c2364db17f8bd2a25e2197cfeae56cd85e88a7ac21ac5"
TOOL_DLL = "tools/net10.0/any/vpk.dll"


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def receive_tool(source, target, size, sha256):
    deadline = time.monotonic() + 180
    digest = hashlib.sha256()
    remaining = size
    with target.open("xb") as out:
        while block := source.read1(min(1024 * 1024, remaining + 1)):
            if time.monotonic() >= deadline:
                raise TimeoutError("Velopack tool download deadline expired")
            remaining -= len(block)
            require(remaining >= 0, "Velopack tool archive is too large")
            digest.update(block)
            out.write(block)
    require(remaining == 0 and digest.hexdigest() == sha256,
            "Velopack tool archive length or SHA-256 differs from the pin")


def digest_file(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def verify_manifest(xml, version):
    metadata = ET.fromstring(xml).find("{*}metadata")
    require(metadata is not None, "Missing Velopack manifest metadata")
    for key, expected in {"id": PACKAGE, "title": PACKAGE, "version": version,
                          "mainExe": APP, "shortcutLocations": "StartMenuRoot"}.items():
        found = metadata.findall(f"{{*}}{key}")
        require(len(found) == 1 and found[0].text == expected, f"Unexpected manifest {key}")
    for item in metadata:
        key = item.tag.rsplit("}", 1)[-1].lower()
        if key in ("dependencies", "runtimedependencies") or "feed" in key or "updateurl" in key:
            require(not (len(item) or (item.text or "").strip()), f"Unexpected manifest {key}")


def verify_candidate(path, version, app_sha256):
    prefix = "lib/app/"
    with zipfile.ZipFile(path) as archive:
        names = archive.namelist()
        nuspec = f"{PACKAGE}.nuspec"
        require([name for name in names if name.endswith(".nuspec")] == [nuspec],
                f"Expected one root manifest {nuspec}")
        payload = sorted(n for n in names if n.startswith(prefix) and n != prefix)
        require(payload == sorted(prefix + n for n in
                                  (APP, "Squirrel.exe", "sq.version", f"{PACKAGE}_ExecutionStub.exe")),
                f"Unexpected full package payload: {payload}")
        # Velopack 1.2.161 BundleZip::extract_lib_contents_to_path first copies
        # the root nuspec to current/sq.version, then overwrites it with lib/app/sq.version.
        # The unsigned Setup embeds this full package verbatim, with no channel override.
        verify_manifest(archive.read(nuspec), version)
        manifest = archive.read(prefix + "sq.version")
        verify_manifest(manifest, version)
        for name, expected in ((APP, app_sha256), ("Squirrel.exe", UPDATE_SHA256)):
            with archive.open(prefix + name) as file:
                require(hashlib.file_digest(file, "sha256").hexdigest() == expected,
                        f"Full package {name} differs from its input")
        return hashlib.sha256(manifest).hexdigest()


def build(exe, scratch):
    version = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
    require(exe.name == APP, f"Expected the built {APP}")
    app_sha256 = digest_file(exe)
    tool_archive = scratch / "vpk.nupkg"
    with urlopen(TOOL_URL, timeout=15) as source:
        receive_tool(source, tool_archive, TOOL_SIZE, TOOL_SHA256)
    tool = scratch / "tool"
    with zipfile.ZipFile(tool_archive) as archive:
        archive.getinfo(TOOL_DLL)
        archive.extractall(tool)
    source_dir, output, temp = (scratch / name for name in ("app", "pack", "temp"))
    for folder in (source_dir, output, temp):
        folder.mkdir()
    shutil.copyfile(exe, source_dir / APP)
    env = {key: value for key, value in os.environ.items() if not key.upper().startswith("VPK_")}
    env.update(TEMP=str(temp), TMP=str(temp))
    subprocess.run(["dotnet", tool / TOOL_DLL, "--skip-updates", "pack", "--packId", PACKAGE,
                    "--packTitle", PACKAGE, "--packVersion", version, "--packDir", source_dir,
                    "--mainExe", APP, "--runtime", "win-x64", "--shortcuts", "StartMenuRoot",
                    "--delta", "None", "--noPortable", "--outputDir", output],
                   cwd=scratch, env=env, check=True, timeout=120)
    candidates = list(output.glob("*.nupkg"))
    require(len(candidates) == 1 and candidates[0].name.endswith("-full.nupkg"),
            f"Expected exactly one full package, got {candidates}")
    manifest_sha256 = verify_candidate(candidates[0], version, app_sha256)
    setup = output / f"{PACKAGE}-win-Setup.exe"
    require(setup.is_file(), f"Pack did not produce {setup.name}")
    return setup, version, app_sha256, manifest_sha256
