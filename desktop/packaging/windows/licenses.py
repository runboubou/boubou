"""Collect the license texts of what the Windows app package installs: BouBou, its Rust crates and Velopack.

licenses.json is the reviewed list of the texts that a crate or a tool does not bring itself, like the runner's list
in packaging/qwen/windows. A gap that it does not have stops the build. No check here approves redistribution.
"""

import argparse
import json
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "packaging/qwen/windows"))
import build_licenses

LIST = Path(__file__).with_name("licenses.json")
TARGET = "x86_64-pc-windows-msvc"
NAMES = re.compile(r"licen[cs]e|copying|copyright|notice", re.IGNORECASE)
# Parts of the package that are not crates. Cargo does not name them, so the list always does.
OTHERS = {"Velopack", "Visual C++ runtime"}


def collect(packages, reviewed, rust, output):
    """Write a folder of texts for each part, and where they come from to components.json."""
    output.mkdir()
    index = {}

    def save(owner, name, data):
        if not data.strip():
            raise ValueError(f"Empty license text: {owner}/{name}")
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
    parser.add_argument("output", type=Path, help="New directory for the texts")
    build(parser.parse_args().output)
