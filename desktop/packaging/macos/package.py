"""Sign the command line, workers, app and disk image in order. Local builds require --ad-hoc."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import subprocess
import tempfile

def run(*command):
    subprocess.run(command, check=True, stdin=subprocess.DEVNULL)


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def notarize(path, profile, output):
    # Preserve the submission ID even if Apple has not finished when the job times out.
    with tempfile.TemporaryDirectory() as tmp:
        upload = path
        if path.is_dir():
            upload = Path(tmp) / "submission.zip"
            run("ditto", "-c", "-k", "--keepParent", path, upload)
        credentials = ["--keychain-profile", profile, "--output-format", "json"]
        with (output / f"notary-{path.name}.json").open("x") as receipt:
            subprocess.run(["xcrun", "notarytool", "submit", upload, *credentials],
                           check=True, stdout=receipt, timeout=1800)
        submission = json.loads(Path(receipt.name).read_text())["id"]
        with (output / f"notary-{path.name}-result.json").open("x") as result:
            subprocess.run(["xcrun", "notarytool", "wait", submission, "--timeout", "3600s",
                            *credentials], stdout=result, timeout=3660)
        if json.loads(Path(result.name).read_text()).get("status") != "Accepted":
            raise ValueError(f"Check Apple's result for {submission} before retrying")
    run("xcrun", "stapler", "staple", path)
    run("xcrun", "stapler", "validate", path)


def package(app, output, identity, profile):
    output.mkdir(parents=True)
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    # Local ad-hoc signatures have no Team ID for hardened library validation.
    options = ["--options", "runtime", "--timestamp"] if profile else []
    if profile and not identity.startswith("Developer ID Application:"):
        raise ValueError("A Developer ID Application identity is required")

    def sign(path):
        records_audio = path == app or path.name == "boubou-cli"
        entitlement = ["--entitlements", Path(__file__).with_name("BouBou.entitlements")] if records_audio else []
        run("codesign", "--force", *options, *entitlement, "--sign", identity, path)

    # The input archive is pinned by the trusted build job. Sign exactly the programs it staged.
    programs = sorted((app / "Contents/MacOS").iterdir())
    helpers = [path for path in programs if path.name != "BouBou"]
    workers = [path for path in helpers if path.name != "boubou-cli"]
    if len(programs) != len(workers) + 2 or not workers:
        raise ValueError("Missing desktop, command line or inference workers")
    if any(path.is_symlink() or not path.is_file() or not os.access(path, os.X_OK) for path in programs):
        raise ValueError("Every bundled program must be an executable file")
    for helper in helpers:
        sign(helper)
        run("codesign", "--verify", "--strict", helper)
    sign(app)
    if profile:
        notarize(app, profile, output)
        run("spctl", "--assess", "--type", "execute", app)
    run("codesign", "--verify", "--deep", "--strict", app)
    files = {str(path.relative_to(app)): digest(path) for path in programs}

    image = output / ("BouBou.dmg" if profile else "BouBou-local.dmg")
    import dmgbuild
    with tempfile.TemporaryDirectory(dir=app.parent) as tmp:
        # Set Finder's view in the image, without opening Finder or requesting Automation.
        arrow = Path(tmp) / "arrow.png"
        run("sips", "-s", "format", "png", Path(__file__).with_name("arrow.svg"), "--out", arrow)
        dmgbuild.build_dmg(str(image), "BouBou", settings={
            "format": "UDZO", "files": [str(app)], "symlinks": {"Applications": "/Applications"},
            "background": str(arrow), "window_rect": ((160, 140), (660, 360)),
            "icon_locations": {app.name: (180, 176), "Applications": (480, 176)},
            "icon_size": 128, "text_size": 13,
        })
    if profile:
        run("codesign", "--timestamp", "--sign", identity, image)
        notarize(image, profile, output)
        run("codesign", "--verify", "--strict", image)
        run("spctl", "--assess", "--type", "open", "--context", "context:primary-signature", image)
    run("hdiutil", "verify", image)
    sha = digest(image)
    (output / f"{image.name}.sha256").write_text(f"{sha}  {image.name}\n")
    inventory = dict(version=info["BouBouVersion"], build=info["CFBundleVersion"],
                     name=image.name, size=image.stat().st_size, sha256=sha,
                     publisher=identity, executables=files)
    (output / "macos-arm64.json").write_text(json.dumps(inventory, indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", type=Path)
    parser.add_argument("output", type=Path)
    signing = parser.add_mutually_exclusive_group(required=True)
    signing.add_argument("--ad-hoc", action="store_true")
    signing.add_argument("--notary-profile")
    args = parser.parse_args()
    package(args.app.resolve(), args.output.resolve(),
            "-" if args.ad_hoc else os.environ["SIGN_IDENTITY"], args.notary_profile)
