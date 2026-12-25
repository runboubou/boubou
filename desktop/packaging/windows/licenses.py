"""Collect the license texts of what the Windows app package installs: BouBou, Velopack and the Rust crates in both.

licenses.json is the reviewed list of the texts that a crate or a tool does not bring itself, like the runner's list
in engines/windows. A gap that it does not have stops the build. No check here approves redistribution.

`build` runs code of the crates on its machine. The job that signs therefore takes the texts only through `unpack`.
"""

import argparse
import json
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tarfile

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "engines/windows"))
import build_licenses
from build_licenses import NAMES, accept

LIST = Path(__file__).with_name("licenses.json")
TARGET = "x86_64-pc-windows-msvc"
# Parts of the package that are not crates. Cargo does not name them, so the list always does.
OTHERS = {"Velopack"}
# What users accept for the files of Microsoft, Intel and NVIDIA in the app and the runner.
TERMS = Path(__file__).with_name("LICENSE-windows.txt")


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
        if build_licenses.without_text(path.relative_to(folder).as_posix() for path in texts):
            gaps.add(name)
    crates = {}
    for item in reviewed.values():
        if "crates" in item:
            crates |= build_licenses.locked_crates(item["crates"])
    crates = {name: pin for name, pin in crates.items() if name not in index}  # BouBou can use the same crate.
    for name, texts in build_licenses.crate_texts(crates).items():
        for path, data in texts.items():
            save(name, path, data)
        index[name] = crates[name]
        if build_licenses.without_text(texts):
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
    save("BouBou", TERMS.name, TERMS.read_bytes())
    save("Rust standard library", rust.name, rust.read_bytes())
    (output / build_licenses.INDEX).write_text(json.dumps(index, indent=2) + "\n", encoding="utf-8", newline="\n")


def build(output):
    subprocess.run(["cargo", "fetch", "--locked", "--target", TARGET], cwd=ROOT, check=True, timeout=300)
    packages = runpy.run_path(str(ROOT / "packaging/build-macos.py"))["reachable_packages"](TARGET, "boubou-desktop")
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
