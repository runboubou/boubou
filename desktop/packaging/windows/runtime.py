"""Choose what to sign in the Windows runner, and check that signing changed nothing else.

`plan` copies every executable file of `py` and `llm` to a tree of its own, with a policy for
verify_signatures.py and the list of files for us to sign. A vendor's signature stays only if
vendors.json names that file. Any other signed file, and a file for another processor, stops the release.
"""

import argparse
import json
from pathlib import Path
import shutil
import struct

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


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    command = commands.add_parser("plan")
    command.add_argument("runner", type=Path, help="The folder that holds `py` and `llm`")
    command.add_argument("output", type=Path)
    command = commands.add_parser("compare")
    command.add_argument("planned", type=Path, help="The output of `plan`")
    command.add_argument("signed", type=Path, help="The same folder after signing")
    args = parser.parse_args()
    if args.command == "plan":
        plan(args.runner, args.output, vendors(), release.SIGNER)
    else:
        compare(args.planned, args.signed)


if __name__ == "__main__":
    main()
