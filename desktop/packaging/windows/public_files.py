"""Check the Windows files that players would get, before anything is published.

Players get one program, `BouBou-Setup.exe`, with the bytes that verify_signatures.py recorded. The Setup of
Velopack inside it must not be public on its own, because it does not check for an active game. Of all other files,
only the approved runner archive, files approved by digest (such as the Mac installer) and plain text may be public.
This refuses every other format, whatever its name.

The folder must hold everything that will be at the version's address, with the files already uploaded there.
This cannot see a file that the caller leaves out.
"""

import argparse
import json
from pathlib import Path

import release
import stage

DOWNLOADS = "https://dl.runboubou.com/windows"  # One folder for each version
RUNNER, INDEX = "runner.tar.gz", "index.json"  # The names that build_archive.py writes
TEXT = (".json", ".sha256", ".txt")
TEXT_LIMIT = 16 * 1024 * 1024


def is_text(path):
    if path.suffix not in TEXT or path.stat().st_size > TEXT_LIMIT:
        return False
    try:
        return "\0" not in path.read_text(encoding="utf-8")
    except UnicodeDecodeError:
        return False


def check(folder, target, signatures, approved):
    """Return the SHA-256 of the Setup that `target` gives to a player.

    `signatures` is the inventory of verify_signatures.py for the approved candidate. `approved` maps file names to
    the SHA-256 that their build recorded. It must name the Setup, because an older inventory matches an older Setup.
    The runner's index holds the SHA-256 of its archive.
    """
    url = f"{DOWNLOADS}/{stage.cargo_version()}/{release.BOUBOU_SETUP}"
    stage.require(target == url, f"The download is {target}, not {url}")
    inventory = json.loads(signatures.read_bytes())
    stage.require(inventory["schema_version"] == 1, "Unknown inventory of signatures")
    signed = {file["path"]: file for file in inventory["files"]}
    setup = signed.get(release.BOUBOU_SETUP)
    stage.require(setup is not None and setup["role"] == "setup", f"No verified {release.BOUBOU_SETUP}")
    stage.require(setup["sha256"] == approved.get(release.BOUBOU_SETUP),
                  f"The inventory is not for the approved {release.BOUBOU_SETUP}")
    roles = {file["sha256"]: file["role"] for file in inventory["files"]}

    # The listing gives the exact names, also on a file system that ignores case.
    files = {path.relative_to(folder).as_posix(): path for path in sorted(folder.rglob("*"))
             if path.is_symlink() or not path.is_dir()}
    stage.require(release.BOUBOU_SETUP in files, f"{release.BOUBOU_SETUP} is missing from {sorted(files)}")
    for name, path in files.items():
        stage.require(path.is_file() and not path.is_symlink(), f"{name} is not a regular file")
        digest = stage.digest_file(path)
        if name == release.BOUBOU_SETUP:
            stage.require(digest == setup["sha256"], f"{name} is not the verified one, but {roles.get(digest, digest)}")
        elif name == INDEX or name in approved:
            stage.require(digest == approved.get(name) and digest not in roles, f"{name} is not the approved one")
        elif name == RUNNER:
            stage.require(INDEX in files and digest == json.loads(files[INDEX].read_bytes())["sha256"],
                          f"{name} is not the approved runner")
        else:
            stage.require(is_text(path), f"{name} must not be public ({roles.get(digest, 'unapproved file')})")
            if path.suffix == ".sha256":
                # In the format of sha256sum
                subject = files.get(name.removesuffix(".sha256"))
                stage.require(subject is not None and path.read_text(encoding="utf-8").split()
                              == [stage.digest_file(subject), subject.name], f"{name} does not match its file")
    return setup["sha256"]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("folder", type=Path, help="Every file that the release will have")
    parser.add_argument("--target", required=True, help="The address behind the player's download button")
    parser.add_argument("--signatures", type=Path, required=True, help="The approved windows-signatures.json")
    parser.add_argument("--approved", action="append", required=True, metavar="NAME=SHA256",
                        help="A file and the digest from the job that made it. Required for the Setup")
    args = parser.parse_args()
    approved = dict(item.split("=", 1) for item in args.approved)
    print(f"{args.target} would serve {check(args.folder, args.target, args.signatures, approved)}")


if __name__ == "__main__":
    main()
