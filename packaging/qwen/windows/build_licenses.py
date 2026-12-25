"""Collect the license texts of a runner that build_inventory.py accepted.

licenses.json is the reviewed list of components, wheels and files whose license text the runner does not
declare. `collect` and `check` refuse a gap that the list does not have, and an entry for other bytes.
`resolved` refuses every entry that still has a text missing. No check here approves redistribution.
"""

import argparse
import functools
import hashlib
import io
import json
import time
import zipfile
from pathlib import Path
from urllib.request import urlopen

HERE = Path(__file__).resolve().parent
LIST = HERE / "licenses.json"
INDEX = "components.json"


@functools.cache
def download(url):
    for wait in (5, 15, 45, None):
        try:
            with urlopen(url, timeout=120) as response:
                return response.read()
        except OSError:  # GitHub sometimes refuses a burst of requests.
            if wait is None:
                raise
            time.sleep(wait)


def fetch(text):
    data = download(text["url"])
    if member := text.get("member"):
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            data = archive.read(member)
    if hashlib.sha256(data).hexdigest() != text["sha256"]:
        raise ValueError(f"SHA-256 mismatch: {text['url']}")
    return data


def folder(owner):
    """`numpy-2.4.3` for its wheel. A component's own name otherwise."""
    return "-".join(owner.split("-")[:2]) if owner.endswith(".whl") else owner.replace("/", " ")


def check(report, reviewed):
    """Compare the list with the report of the whole runner, or with that of its wheels alone."""
    whole = "components" in report
    found, gaps = {}, set()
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
                    if name.endswith(".whl") or name.startswith("py/Lib/site-packages/")}

    problems = [f"No license text, and not in {LIST.name}: {name}" for name in sorted(gaps - reviewed.keys())]
    for name, item in reviewed.items():
        if name not in found:
            problems.append(f"In {LIST.name}, but not in the runner: {name}")
        elif found[name] != item["sha256"]:
            problems.append(f"Reviewed for other bytes: {name}")
        elif not any(item.get(key) for key in ("supplied", "texts", "missing")):
            problems.append(f"Neither a text nor a reason: {name}")
    if problems:
        raise ValueError("\n".join(problems))


def collect(review, reviewed, output, license_file):
    """Write each component's texts to a folder of its own, and their sources to components.json."""
    report = json.loads((review / "inventory.json").read_bytes())
    check(report, reviewed)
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
            data = (review / "texts" / text["sha256"]).read_bytes()
            if hashlib.sha256(data).hexdigest() != text["sha256"]:
                raise ValueError(f"Changed notice: {text['sha256']}")
            save(owner, text.get("member") or text["path"], data)
        index[folder(owner)] = {key: item[key] for key in ("source", "revision", "version", "sha256") if key in item}
    save("BouBou", "LICENSE", license_file.read_bytes())

    installed = {entry["path"]: entry["owner"] for entry in report["entries"]}
    for name, item in reviewed.items():
        owner, file = (name, "") if name in owners else (installed[name], name.rpartition("/")[2] + "/")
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
        check(json.loads((args.review / "inventory.json").read_bytes()), reviewed)
    for gap in missing(reviewed):
        print(f"Still missing: {gap}")


if __name__ == "__main__":
    main()
