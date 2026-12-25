"""Collect the license texts of what the Windows app package installs: BouBou, its Rust crates and Velopack.

licenses.json is the reviewed list of the texts that a crate or a tool does not bring itself, like the runner's list
in packaging/qwen/windows. A gap that it does not have stops the build. No check here approves redistribution.

`build` runs code of the crates on its machine. The job that signs therefore takes the texts only through `unpack`.
"""

import argparse
import json
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys
import tarfile

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "packaging/qwen/windows"))
import build_licenses

LIST = Path(__file__).with_name("licenses.json")
TARGET = "x86_64-pc-windows-msvc"
NAMES = re.compile(r"licen[cs]e|copying|copyright|notice", re.IGNORECASE)
# What such a file may be called. Nothing here is a program for Windows, or for the tool that signs.
TEXT = re.compile(r"(un)?(licen[cs]es?|copying|copyrights?|notices?)([-_][\w-]+(\.\d+)*)?(\.(txt|md|html))?", re.IGNORECASE)
# Parts of the package that are not crates. Cargo does not name them, so the list always does.
OTHERS = {"Velopack", "Visual C++ runtime"}


def accept(name, data):
    """Refuse everything but a plain text, at a path inside its own part's folder."""
    *folders, last = name.split("/")
    if not (name == build_licenses.INDEX or folders and TEXT.fullmatch(last)):
        raise ValueError(f"Not the name of a license text: {name}")
    if any(not re.fullmatch(r"[\w+-][\w .+-]*", folder, re.ASCII) for folder in folders):
        raise ValueError(f"Unexpected folder: {name}")
    if not data.strip() or b"\0" in data or data.startswith(b"MZ"):
        raise ValueError(f"Not a text: {name}")


def verify(texts):
    """Refuse a folder that holds anything but license texts."""
    for path in texts.rglob("*"):
        if path.is_symlink() or not path.is_dir() and not path.is_file():
            raise ValueError(f"Not a file: {path.name}")
        if path.is_file():
            accept(path.relative_to(texts).as_posix(), path.read_bytes())


def unpack(archive, output):
    """Write the texts of an archive from another job to the new directory `output`, and nothing else."""
    output.mkdir()
    with tarfile.open(archive, "r:") as members:
        for member in members:
            if member.isdir():
                continue
            root, _, name = member.name.partition("/")
            if root != "licenses" or not member.isreg():
                raise ValueError(f"Unexpected archive member: {member.name}")
            data = members.extractfile(member).read()
            accept(name, data)
            path = output / name
            path.parent.mkdir(parents=True, exist_ok=True)
            with path.open("xb") as file:
                file.write(data)


def collect(packages, reviewed, rust, output):
    """Write a folder of texts for each part, and where they come from to components.json."""
    output.mkdir()
    index = {}

    def save(owner, name, data):
        accept(f"{owner}/{name}", data)
        path = output / owner / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)

    gaps = set(OTHERS)
    for package in packages:
        name = f"{package['name']}-{package['version']}"
        folder = Path(package["manifest_path"]).parent
        texts = [path for path in sorted(folder.rglob("*")) if path.is_file() and NAMES.search(path.name)
                 and path.suffix != ".rs"]
        for path in texts:
            save(name, path.relative_to(folder).as_posix(), path.read_bytes())
        index[name] = {key: package[key] for key in ("source", "license")}
        if all(path.parent != folder for path in texts):  # A nested text can be that of a library in the crate.
            gaps.add(name)
    if gaps != reviewed.keys():
        raise ValueError(f"No license text, and not in {LIST.name}: {sorted(gaps - reviewed.keys())}\n"
                         f"In {LIST.name}, but not needed: {sorted(reviewed.keys() - gaps)}")
    for name, item in reviewed.items():
        if not item.get("texts") and not item.get("missing"):
            raise ValueError(f"Neither a text nor a reason: {name}")
        for text, pin in item.get("texts", {}).items():
            save(name, text, build_licenses.fetch(pin))
        index[name] = index.get(name, {}) | item
    save("BouBou", "LICENSE", (ROOT / "LICENSE").read_bytes())
    save("Rust standard library", rust.name, rust.read_bytes())
    (output / build_licenses.INDEX).write_text(json.dumps(index, indent=2) + "\n", encoding="utf-8", newline="\n")


def build(output):
    subprocess.run(["cargo", "fetch", "--locked", "--target", TARGET], cwd=ROOT, check=True, timeout=300)
    packages = runpy.run_path(str(ROOT / "packaging/build-macos.py"))["reachable_packages"](TARGET)
    sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], cwd=ROOT, text=True).strip()
    collect(packages, json.loads(LIST.read_bytes()), Path(sysroot, "share/doc/rust/COPYRIGHT-library.html"), output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    command = commands.add_parser("build")
    command.add_argument("output", type=Path, help="New directory for the texts")
    command = commands.add_parser("unpack")
    command.add_argument("archive", type=Path, help="A tar archive of the output of `build`, named licenses")
    command.add_argument("output", type=Path, help="New directory for the texts")
    args = parser.parse_args()
    if args.command == "build":
        build(args.output)
    else:
        unpack(args.archive, args.output)
