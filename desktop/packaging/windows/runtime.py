"""Choose what to sign in the Windows runner, and check that signing changed nothing else.

`plan` copies every executable file of `py` and `llm` to a tree of its own, with a policy for
verify_signatures.py and the list of files for us to sign. A vendor's signature stays only if
vendors.json names that file. Any other signed file, and a file for another processor, stops the release.
`lay` puts the signed files into a runner, and `pack` writes its archive and index.
"""

import argparse
import json
from pathlib import Path
import shutil
import struct
import sys

import pe
import release
import stage

VENDORS = Path(__file__).with_name("vendors.json")


def vendors():
    table = json.loads(VENDORS.read_text(encoding="utf-8"))
    return {name: [table["signers"][key] for key in keys] for name, keys in table["files"].items()}


def plan(runner, output, known, signer):
    output.mkdir()
    files, ours = {}, []
    for part in ("llm", "py"):
        for path in sorted((runner / part).rglob("*")):
            if not path.is_file():
                continue
            name = path.relative_to(runner).as_posix()
            with path.open("rb") as file:
                try:
                    image = pe.inspect(file, path.stat().st_size, authenticode=True)
                except ValueError as error:
                    raise AssertionError(f"{name}: {error}") from error
            if image is None:
                stage.require(path.suffix.lower() not in (".dll", ".exe", ".pyd"), f"{name} is no PE image")
                continue
            machine, signed = image
            stage.require(machine == pe.AMD64, f"{name} is for another processor")
            stage.require(signed == (name in known),
                          f"{name} has a signature that vendors.json does not list" if signed
                          else f"{name} lost its vendor's signature")
            files[name] = {"role": f"runtime-{part}", "owner": "vendor", "signatures": known[name],
                           "upstream_sha256": stage.digest_file(path)} if signed else {
                               "role": f"runtime-{part}", "owner": "boubou", "signatures": [signer]}
            if not signed:
                ours.append(name)
            copy = output / "tree" / name
            copy.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, copy)
    stage.require(not known.keys() - files.keys(), f"Missing vendor files: {sorted(known.keys() - files.keys())}")
    policy = {"schema_version": 1, "files": files}
    (output / "policy.json").write_text(json.dumps(policy, indent=2) + "\n", encoding="utf-8", newline="\n")
    # Microsoft's signing action reads paths relative to this list.
    (output / "sign.txt").write_text("".join(f"tree/{name}\n" for name in ours), encoding="utf-8", newline="\n")
    print(f"{len(ours)} files to sign, {len(files) - len(ours)} with a vendor's signature")


def without_signature(data):
    """Clear what Authenticode adds: the checksum, the certificate table's place and the table itself."""
    data = bytearray(data)
    optional = struct.unpack_from("<I", data, 0x3C)[0] + 24
    entry = optional + 112 + 4 * 8
    offset, _ = struct.unpack_from("<II", data, entry)
    data[optional + 64:optional + 68] = bytes(4)
    data[entry:entry + 8] = bytes(8)
    return bytes(data[:offset] if offset else data)


def compare(planned, signed):
    """Every file we signed must be the planned one plus a signature."""
    names = (planned / "sign.txt").read_text(encoding="utf-8").splitlines()
    for name in names:
        before, after = (without_signature((root / name).read_bytes()) for root in (planned, signed))
        padding = after[len(before):]
        stage.require(after.startswith(before) and len(padding) < 8 and not any(padding),
                      f"Signing changed {name}")
    print(f"{len(names)} signed files hold the planned bytes")


def lay(planned, signed, runner):
    """Replace each file of a new build that has the planned bytes with its signed copy."""
    names = (planned / "sign.txt").read_text(encoding="utf-8").splitlines()
    for name in names:
        path = runner / name.removeprefix("tree/")
        stage.require(path.read_bytes() == (planned / name).read_bytes(), f"This build differs from the plan: {name}")
        shutil.copyfile(signed / name, path)
    print(f"{len(names)} signed files are in the runner")


def pack(signed, runner, output):
    """Write the archive and index of a complete runner whose executable files are exactly the signed ones."""
    stage.require((runner / "py/licenses/components.json").is_file(), "The runner has no license texts")
    found = set()
    for path in sorted(path for part in ("llm", "py") for path in (runner / part).rglob("*") if path.is_file()):
        with path.open("rb") as file:
            image = pe.inspect(file, path.stat().st_size, authenticode=True)
        if image is not None:
            name = path.relative_to(runner).as_posix()
            copy = signed / "tree" / name
            stage.require(copy.is_file() and path.read_bytes() == copy.read_bytes(), f"{name} is not the signed file")
            found.add(name)
    checked = {path.relative_to(signed / "tree").as_posix() for path in (signed / "tree").rglob("*") if path.is_file()}
    stage.require(found == checked, f"Missing signed files: {sorted(checked - found)}")

    sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "packaging/qwen/windows"))
    import build_archive

    build_archive.write_archive(runner, output)
    print(f"{len(found)} checked programs and libraries. Index SHA-256: {stage.digest_file(output / 'index.json')}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    command = commands.add_parser("plan")
    command.add_argument("runner", type=Path, help="The folder that holds `py` and `llm`")
    command.add_argument("output", type=Path)
    command = commands.add_parser("compare")
    command.add_argument("planned", type=Path, help="The output of `plan`")
    command.add_argument("signed", type=Path, help="The same folder after signing")
    command = commands.add_parser("lay")
    command.add_argument("planned", type=Path)
    command.add_argument("signed", type=Path)
    command.add_argument("runner", type=Path, help="A new build of `py` and `llm`")
    command = commands.add_parser("pack")
    command.add_argument("signed", type=Path)
    command.add_argument("runner", type=Path, help="The folder with all six components")
    command.add_argument("output", type=Path)
    args = parser.parse_args()
    if args.command == "plan":
        plan(args.runner, args.output, vendors(), release.SIGNER)
    elif args.command == "compare":
        compare(args.planned, args.signed)
    elif args.command == "lay":
        lay(args.planned, args.signed, args.runner)
    else:
        pack(args.signed, args.runner, args.output)


if __name__ == "__main__":
    main()
