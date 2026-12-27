"""Pack the signed Windows desktop, and lay out every signed file for verify_signatures.py."""

import argparse
import json
from pathlib import Path
import shutil
import struct
import zipfile

import stage
import runtime

BOUBOU_SETUP = "BouBou-Setup.exe"
# As the Azure portal shows our certificate profile. The EKU is the profile's own and changes only if the profile is
# recreated. Every Public Trust customer of the service also has 1.3.6.1.4.1.311.97.1.0, so that one proves nothing.
SIGNER = {
    "publisher": 'CN="Entropy AI Labs, Inc.", O="Entropy AI Labs, Inc.", L=Dover, S=Delaware, C=US',
    "eku": "1.3.6.1.4.1.311.97.395915312.985088951.526028294.574190804",
    "root_sha256": "5367f20c7ade0e2bca790915056d086b720c33c1fa2a2661acf787e3292e1270",
}


def pack(exe, texts, output, signing, workers, *, cuda):
    """Write Velopack's signed Setup and full package to the new directory `output`."""
    output.mkdir()
    setup, package = stage.run_velopack(exe, output, version=stage.cargo_version(),
                                        tool=stage.prepare_tool(output), texts=texts, signing=signing,
                                        native=runtime.files(workers, cuda=cuda, signed=True))
    for file in (setup, package):
        file.rename(output / file.name)
    for name in ("app", "pack", "temp", "tool"):
        shutil.rmtree(output / name)
    (output / "vpk.nupkg").unlink()


def embedded_package(setup):
    """The full package inside Velopack's Setup. A signature follows it, so it does not end the file."""
    data = setup.read_bytes()
    marker = data.find(stage.BUNDLE_MARKER)
    stage.require(marker >= 16, "Expected a Setup bundle marker")
    offset, length = struct.unpack_from("<qq", data, marker - 16)
    stage.require(marker < offset and 0 < length <= len(data) - offset, "Invalid Setup bundle range")
    return data[offset:offset + length]


def lay_out(boubou_setup, packed, texts, output, signer, workers, *, cuda):
    """Check that the three layers hold the same files. Write the tree and the policy for it to `output`."""
    version = stage.cargo_version()
    setup, package = packed / stage.SETUP, packed / f"{stage.PACKAGE}-{version}-full.nupkg"
    stage.require(setup.read_bytes() in boubou_setup.read_bytes(), "BouBou Setup does not carry this Velopack Setup")
    stage.require(embedded_package(setup) == package.read_bytes(), "Velopack's Setup carries another package")
    native = runtime.files(workers, cuda=cuda, signed=True)
    stage.verify_candidate(package, version, texts, native=native)
    tree = output / "tree"
    tree.mkdir(parents=True)
    shutil.copyfile(boubou_setup, tree / BOUBOU_SETUP)
    shutil.copyfile(setup, tree / stage.SETUP)
    roles = {BOUBOU_SETUP: "setup", stage.SETUP: "velopack-setup"}
    with zipfile.ZipFile(package) as archive:
        for role in ("desktop", "updater-uninstaller", "launcher-stub"):
            member, installed = stage.MEMBERS[role]
            name = Path(installed).name
            (tree / name).write_bytes(archive.read(member))
            roles[name] = role
    files = runtime.policy(cuda, signer)
    for name in files:
        shutil.copyfile(workers / name, tree / name)
    files.update({name: {"role": role, "owner": "boubou", "signatures": [signer]} for name, role in roles.items()})
    policy = {"schema_version": 1, "files": files}
    (output / "policy.json").write_text(json.dumps(policy, indent=2) + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--workers", type=Path, required=True)
    commands = parser.add_subparsers(dest="command", required=True)
    command = commands.add_parser("pack")
    command.add_argument("exe", type=Path)
    command.add_argument("licenses", type=Path, help="The output of licenses.py")
    command.add_argument("output", type=Path)
    command.add_argument("--azure", type=Path, required=True, help="Azure Artifact Signing metadata file")
    command = commands.add_parser("lay-out")
    command.add_argument("setup", type=Path, help="The signed BouBou Setup")
    command.add_argument("packed", type=Path, help="The output of `pack`")
    command.add_argument("licenses", type=Path, help="The output of licenses.py")
    command.add_argument("output", type=Path)
    args = parser.parse_args()
    if args.command == "pack":
        pack(args.exe.resolve(), args.licenses.resolve(), args.output.resolve(),
             ["--azureTrustedSignFile", str(args.azure.resolve())], args.workers, cuda=True)
    else:
        lay_out(args.setup, args.packed, args.licenses, args.output, SIGNER, args.workers, cuda=True)


if __name__ == "__main__":
    main()
