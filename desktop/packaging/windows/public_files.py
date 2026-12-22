"""Check the Windows files that players would get, before anything is published.

Players get one program, `BouBou-Setup.exe`, with the bytes that verify_signatures.py recorded. The Setup of
Velopack inside it must not be public on its own, because it does not check for an active game. Of all other files,
only the approved runner archive and plain text may be public. This refuses every other format, whatever its name.
"""

import argparse
import json
from pathlib import Path

import release
import stage

RELEASES = "https://github.com/runboubou/boubou/releases/download"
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


def check(folder, target, signatures, runner_index=None):
    """Return the SHA-256 of the Setup that `target` gives to a player.

    `signatures` is the inventory of verify_signatures.py for the approved candidate. `runner_index` is the
    SHA-256 of the approved runner's index, which holds the SHA-256 of its archive.
    """
    url = f"{RELEASES}/v{stage.cargo_version()}/{release.BOUBOU_SETUP}"
    stage.require(target == url, f"The download is {target}, not {url}")
    inventory = json.loads(signatures.read_bytes())
    stage.require(inventory["schema_version"] == 1, "Unknown inventory of signatures")
    signed = {file["path"]: file for file in inventory["files"]}
    setup = signed.get(release.BOUBOU_SETUP)
    stage.require(setup is not None and setup["role"] == "setup", f"No verified {release.BOUBOU_SETUP}")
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
        elif name == INDEX:
            stage.require(digest == runner_index, f"{name} is not the approved runner's index")
        elif name == RUNNER:
            stage.require(INDEX in files and digest == json.loads(files[INDEX].read_bytes())["sha256"],
                          f"{name} is not the approved runner")
        else:
            stage.require(is_text(path), f"{name} must not be public ({roles.get(digest, 'unapproved file')})")
    return setup["sha256"]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("folder", type=Path, help="Exactly the Windows files to publish")
    parser.add_argument("--target", required=True, help="The address behind the player's download button")
    parser.add_argument("--signatures", type=Path, required=True, help="The approved windows-signatures.json")
    parser.add_argument("--runner-index", help="SHA-256 of the approved runner's index.json")
    args = parser.parse_args()
    print(f"{args.target} would serve {check(args.folder, args.target, args.signatures, args.runner_index)}")


if __name__ == "__main__":
    main()
