"""Collect the license texts of a runner that build_inventory.py accepted.

licenses.json is the reviewed list of components, wheels and files whose license text the runner does not
declare. `collect` and `check` refuse a gap that the list does not have, and an entry for other bytes. For the Rust
crates in a wheel they download each crate, and take the texts from it.
`resolved` refuses every entry that still has a text missing. No check here approves redistribution.
"""

import argparse
import functools
import hashlib
import io
import json
import re
import tarfile
import time
import tomllib
import zipfile
from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPException
from pathlib import Path
from urllib.request import urlopen

HERE = Path(__file__).resolve().parent
LIST = HERE / "licenses.json"
INDEX = "components.json"
CRATES = "Rust crates"
RUST = "COPYRIGHT-library.html"  # The Rust project's own list of the notices for its standard library.
NAMES = re.compile(r"licen[cs]e|copying|copyright|notice", re.IGNORECASE)
# What such a file may be called. Nothing here is a program for Windows, or for the tool that signs.
TEXT = re.compile(r"(un)?(licen[cs]es?|copying|copyrights?|notices?)([-_][\w-]+(\.\d+)*(_[\w-]+)?)?"
                  r"(\.(txt|md|html|mit|apache2|bsd-3-clause))?", re.IGNORECASE)


@functools.lru_cache(maxsize=4)  # Entries next to each other share a source. All crates together are 80 MB.
def download(url):
    for wait in (5, 15, 45, None):
        try:
            with urlopen(url, timeout=120) as response:
                return response.read()
        except (OSError, HTTPException):  # GitHub sometimes refuses a burst of requests.
            if wait is None:
                raise
            time.sleep(wait)


def fetch(text):
    data = download(text["url"])
    if member := text.get("member"):
        if text["url"].endswith(".tar.xz"):
            with tarfile.open(fileobj=io.BytesIO(data), mode="r:xz") as archive:
                data = archive.extractfile(member).read()
        else:
            with zipfile.ZipFile(io.BytesIO(data)) as archive:
                data = archive.read(member)
    if hashlib.sha256(data).hexdigest() != text["sha256"]:
        raise ValueError(f"SHA-256 mismatch: {text['url']}")
    return data


def accept(name, data):
    """Refuse everything but a plain text, at a path inside its own part's folder."""
    *folders, last = name.split("/")
    if not (name == INDEX or folders and TEXT.fullmatch(last)):
        raise ValueError(f"Not the name of a license text: {name}")
    if any(not re.fullmatch(r"[\w+-][\w .+-]*", folder, re.ASCII) for folder in folders):
        raise ValueError(f"Unexpected folder: {name}")
    if not data.strip() or b"\0" in data or data.startswith(b"MZ"):
        raise ValueError(f"Not a text: {name}")


def crate(name, version, digest):
    return {"url": f"https://static.crates.io/crates/{name}/{name}-{version}.crate", "sha256": digest}


def sbom_crates(data):
    """The crates from crates.io that a wheel's CycloneDX list names, for all targets."""
    crates = {}
    for part in json.loads(data)["components"]:
        purl = part.get("purl", "")
        # A crate from a folder is part of the wheel's own source.
        if purl.startswith("pkg:cargo/") and "?download_url=file:" not in purl:
            digests = {item["alg"]: item["content"] for item in part.get("hashes", ())}
            crates[f"{part['name']}-{part['version']}"] = crate(part["name"], part["version"], digests.get("SHA-256"))
    return crates


def locked_crates(entry):
    """The crates that a reviewed entry names, with the digests from the Cargo.lock of that version."""
    packages = {f"{package['name']}-{package['version']}": package
                for package in tomllib.loads(fetch(entry["lock"]).decode())["package"]}
    if unknown := set(entry["linked"]) - packages.keys():
        raise ValueError(f"Not in Cargo.lock: {sorted(unknown)}")
    return {name: crate(packages[name]["name"], packages[name]["version"], packages[name]["checksum"])
            for name in entry["linked"]}


def crate_texts(crates):
    """Read the license texts of each crate, at their paths in it."""
    def read(name):
        texts = {}
        with tarfile.open(fileobj=io.BytesIO(fetch(crates[name])), mode="r:gz") as members:
            for member in members:
                root, _, path = member.name.partition("/")
                if member.isreg() and NAMES.search(path.rpartition("/")[2]) and not path.endswith(".rs"):
                    texts[path] = members.extractfile(member).read()
                    accept(f"{root}/{path}", texts[path])
        return texts

    with ThreadPoolExecutor(4) as pool:
        return dict(zip(crates, pool.map(read, crates)))


def without_text(texts):
    """A nested text can be that of a library in the crate."""
    return all("/" in path for path in texts)


def folder(owner):
    """`numpy-2.4.3` for its wheel. A component's own name otherwise."""
    return "-".join(owner.split("-")[:2]) if owner.endswith(".whl") else owner.replace("/", " ")


def supplied_text(review, item):
    data = (review / "texts" / item["sha256"]).read_bytes()
    if hashlib.sha256(data).hexdigest() != item["sha256"]:
        raise ValueError(f"Changed notice: {item['sha256']}")
    return data


def wheel_crates(review, report, reviewed):
    """The Rust crates in each wheel, from its own list of them or from the reviewed one."""
    crates = {}
    for dist in report.get("wheels", report)["distributions"]:
        found = {}
        for sbom in dist["sboms"]:
            found |= sbom_crates(supplied_text(review, sbom))
        if entry := reviewed.get(dist["wheel"], {}).get("crates"):
            found |= locked_crates(entry)
        if found:
            crates[dist["wheel"]] = found
    return crates


def check(review, reviewed):
    """Compare the list with the report of the whole runner, or with that of its wheels alone.

    Return the report, the crates in each wheel, all these crates and their texts.
    """
    report = json.loads((review / "inventory.json").read_bytes())
    wheels = wheel_crates(review, report, reviewed)
    crates = {name: pin for found in wheels.values() for name, pin in found.items()}
    texts = crate_texts(crates)
    whole = "components" in report
    found = {f"{name}.crate": pin["sha256"] for name, pin in crates.items()}
    gaps = {f"{name}.crate" for name in crates if without_text(texts[name])}
    for dist in (report["wheels"] if whole else report)["distributions"]:
        found[dist["wheel"]] = dist["sha256"]
        found |= {f"py/{item['path']}": item["sha256"] for item in dist["installed"] if "member" not in item}
        if not dist["license_files"]:
            gaps.add(dist["wheel"])
    if whole:
        found |= {entry["path"]: entry["sha256"] for entry in report["entries"]}
        found |= {name: component.get("sha256") for name, component in report["components"].items()}
        gaps |= set(report["without_license_file"]) - {"BouBou"}  # Its text is this repository's LICENSE.
    else:
        reviewed = {name: item for name, item in reviewed.items()
                    if name.endswith((".whl", ".crate")) or name.startswith("py/Lib/site-packages/")}

    problems = [f"No license text, and not in {LIST.name}: {name}" for name in sorted(gaps - reviewed.keys())]
    for name in sorted(wheels):
        item = reviewed.get(name, {})
        if RUST not in item.get("texts", {}) and not item.get("missing"):
            problems.append(f"It holds Rust's standard library, but its {RUST} is not in {LIST.name}: {name}")
    for name, item in reviewed.items():
        if name not in found:
            problems.append(f"In {LIST.name}, but not in the runner: {name}")
        elif found[name] != item["sha256"]:
            problems.append(f"Reviewed for other bytes: {name}")
        elif not any(item.get(key) for key in ("supplied", "texts", "missing", "crates")):
            problems.append(f"Neither a text nor a reason: {name}")
    if problems:
        raise ValueError("\n".join(problems))
    return report, wheels, crates, texts


def collect(review, reviewed, output, license_file):
    """Write each component's texts to a folder of its own, and their sources to components.json."""
    report, wheels, crates, rust = check(review, reviewed)
    output.mkdir()
    index = {}

    def save(owner, name, data):
        path = output / folder(owner) / name
        if not data.strip() or path.exists():
            raise ValueError(f"Empty or ambiguous license text: {folder(owner)}/{name}")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)

    owners = report["components"] | {
        dist["wheel"]: {**dist, "source": dist["requirement"]} for dist in report["wheels"]["distributions"]}
    supplied = {}
    for owner, item in owners.items():
        texts = item["license_files"] + item["notice_candidates"]
        supplied[owner] = {text.get("member") for text in texts}
        for text in texts:
            save(owner, text.get("member") or text["path"], supplied_text(review, text))
        index[folder(owner)] = {key: item[key] for key in ("source", "revision", "version", "sha256") if key in item}
        if owner in wheels:
            index[folder(owner)]["crates"] = sorted(wheels[owner])
    save("BouBou", "LICENSE", license_file.read_bytes())
    if crates:
        index[CRATES] = {"crates": crates}
        supplied[CRATES] = set()
    for name, texts in rust.items():
        for path, data in texts.items():
            save(CRATES, f"{name}/{path}", data)

    installed = {entry["path"]: entry["owner"] for entry in report["entries"]}
    installed |= {f"{name}.crate": CRATES for name in crates}
    for name, item in reviewed.items():
        owner, file = (name, "") if name in owners else (
            installed[name], name.rpartition("/")[2].removesuffix(".crate") + "/")
        if absent := set(item.get("supplied", ())) - supplied[owner]:
            raise ValueError(f"Missing notice: {min(absent)}")
        details = index[folder(owner)]
        for text, pin in item.get("texts", {}).items():
            save(owner, file + text, fetch(pin))
            details.setdefault("texts", {})[file + text] = pin
        if reason := item.get("missing"):
            details.setdefault("missing", {})[file.rstrip("/") or folder(owner)] = reason
    (output / INDEX).write_text(json.dumps(index, indent=2) + "\n", encoding="utf-8", newline="\n")


def missing(reviewed):
    return [f"{name}: {item['missing']}" for name, item in reviewed.items() if item.get("missing")]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    command = commands.add_parser("collect")
    command.add_argument("review", type=Path, help="The output of build_inventory.py")
    command.add_argument("output", type=Path, help="New directory for the texts")
    command = commands.add_parser("check")
    command.add_argument("review", type=Path, help="The output of build_inventory.py or build_wheel_inventory.py")
    command = commands.add_parser("resolved")
    command.add_argument("lists", type=Path, nargs="+", help="Reviewed lists")
    args = parser.parse_args()
    if args.command == "resolved":
        if gaps := [gap for path in args.lists for gap in missing(json.loads(path.read_bytes()))]:
            raise SystemExit("License texts are still missing:\n" + "\n".join(gaps))
        return
    reviewed = json.loads(LIST.read_bytes())
    if args.command == "collect":
        collect(args.review, reviewed, args.output, HERE.parents[2] / "LICENSE")
    else:
        check(args.review, reviewed)
    for gap in missing(reviewed):
        print(f"Still missing: {gap}")


if __name__ == "__main__":
    main()
