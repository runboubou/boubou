"""Build the unsigned Linux x86-64 payload that the graphical and terminal installs share.

Run on Linux with Cargo's dependencies fetched and readelf and ldd on PATH. OUTPUT receives:

BouBou/                  the desktop, CLI and workers side by side, with the icon, licenses and
                         inventory.json, which lists the SHA-256 of every other file
BouBou-linux-x64.tar.gz  that folder
linux-x64.json           hashes to sign, and the libraries and symbol versions each program needs
"""
import argparse
import gzip
import hashlib
import io
import json
import os
import re
import runpy
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
package = runpy.run_path(str(ROOT / "packaging/build-macos.py"))


LIBRARY = "lib/libonnxruntime.so.1"
ORT = "onnxruntime-linux-x64-1.24.2"
ORT_SHA256 = "43725474ba5663642e17684717946693850e2005efbd724ac72da278fead25e6"


def programs(folder):
    # ort-sys's static Linux archive needs glibc 2.38. Microsoft's CPU build
    # at the same commit runs on 2.35. The app never downloads a runtime.
    archive = package["download"](f"https://github.com/microsoft/onnxruntime/releases/download/v1.24.2/{ORT}.tgz")
    if hashlib.sha256(archive).hexdigest() != ORT_SHA256:
        raise SystemExit("ONNX Runtime checksum mismatch")
    library = folder / LIBRARY
    library.parent.mkdir()
    with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as tar:
        with tar.extractfile(f"{ORT}/lib/libonnxruntime.so.1.24.2") as source, library.open("xb") as output:
            shutil.copyfileobj(source, output)

    # The build linker needs an unversioned name. Ship only the SONAME.
    with tempfile.TemporaryDirectory() as work:
        (Path(work) / "libonnxruntime.so").symlink_to(library.resolve())
        binary = package["build"]("boubou-desktop", "linux-x64", "boubou",
                                  ORT_LIB_PATH=work, ORT_PREFER_DYNAMIC_LINK="1")
    names = {"BouBou": "boubou-desktop", "boubou-cli": "boubou", **{name: name for name in package["WORKERS"]}}
    for name, built in names.items():
        shutil.copy2(binary.with_name(built), folder / name)
    return [*names, LIBRARY]


def notices(folder):
    packages = package["reachable_packages"]("x86_64-unknown-linux-gnu", "boubou-desktop", "boubou")
    dependencies = package["write_licenses"](folder, packages)
    shutil.copyfile(ROOT / "LICENSE", folder / "licenses/BouBou.txt")
    (folder / "licenses/dependencies.json").write_text(json.dumps(dependencies, indent=2) + "\n")


def requirements(program):
    """What the loader needs for this program. Libraries opened later, such as CUDA, are not listed."""
    env = {**os.environ, "LC_ALL": "C"}
    linked = subprocess.run(["ldd", "-r", program], env=env, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if linked.returncode or re.search("not found|undefined symbol", linked.stdout):
        raise SystemExit(f"{program.name} has unresolved dependencies:\n{linked.stdout}")
    report = subprocess.check_output(
        ["readelf", "--wide", "--program-headers", "--dynamic", "--version-info", program], env=env, text=True)
    libraries = {name: [] for name in re.findall(r"\(NEEDED\).*\[(.+)\]", report)}
    # An older library without a weak version still loads.
    weak = {}
    for line in report.splitlines():
        if match := re.search(r" File: (\S+) +Cnt:", line):
            library = match[1]
        elif match := re.search(r" Name: (\S+) +Flags: (.*?) +Version:", line):
            (weak if "WEAK" in match[2] else libraries).setdefault(library, []).append(match[1])
    for versions in (*libraries.values(), *weak.values()):
        versions.sort(key=lambda name: [int(part) if part.isdigit() else part for part in re.split(r"(\d+)", name)])
    loader = re.search(r"program interpreter: (.+)\]", report)
    if program.name == "boubou-onnx" and ("libonnxruntime.so.1" not in libraries or "$ORIGIN/lib" not in report):
        raise SystemExit("The Linux ONNX worker must use its private library")
    return {"loader": loader[1] if loader else None, "libraries": libraries, "weak": weak}


def pack(folder, archive):
    """The same files at the same commit give the same bytes."""
    committed = int(package["output"]("git", "log", "-1", "--format=%ct"))

    def normalize(entry):
        entry.uid = entry.gid = 0
        entry.uname = entry.gname = ""
        entry.mtime = committed
        entry.mode = 0o755 if entry.isdir() or entry.mode & 0o100 else 0o644
        return entry

    with gzip.GzipFile(archive, "wb", mtime=committed) as stream, tarfile.open(fileobj=stream, mode="w") as tar:
        tar.add(folder, folder.name, recursive=False, filter=normalize)
        # Interrupted updates can reclaim complete files only after the
        # inventory proves they belong to this release.
        for path in sorted(folder.iterdir(), key=lambda p: (p.name != "inventory.json", p.name)):
            tar.add(path, f"{folder.name}/{path.name}", filter=normalize)


def stage(output):
    if not os.environ.get("BOUBOU_RELEASE_KEY"):
        raise SystemExit("Set BOUBOU_RELEASE_KEY to the release authority's Ed25519 public key")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    folder = output / "BouBou"
    folder.mkdir(parents=True)
    needed = {name: requirements(folder / name) for name in programs(folder)}
    shutil.copyfile(ROOT / "assets/boubou-logo.png", folder / "boubou.png")
    notices(folder)

    sha256 = package["sha256"]
    files = {path.relative_to(folder).as_posix(): sha256(path) for path in folder.rglob("*") if path.is_file()}
    inventory = folder / "inventory.json"
    inventory.write_text(json.dumps({"version": version, "files": dict(sorted(files.items()))}, indent=2) + "\n")
    archive = output / "BouBou-linux-x64.tar.gz"
    pack(folder, archive)
    receipt = dict(version=version, name=archive.name, size=archive.stat().st_size, sha256=sha256(archive),
                   inventory_sha256=sha256(inventory), requirements=needed)
    (output / "linux-x64.json").write_text(json.dumps(receipt, indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    stage(args.output.resolve())
