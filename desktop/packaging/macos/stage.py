"""Stage the unsigned Apple silicon app and its native inference workers."""
import argparse
import json
import plistlib
import runpy
import shutil
import subprocess
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
package = runpy.run_path(str(ROOT / "packaging/build-macos.py"))


def bundle(path, identifier, executable, version, **properties):
    contents = path / "Contents"
    (contents / "MacOS").mkdir(parents=True)
    (contents / "Resources").mkdir()
    info = dict(CFBundlePackageType="APPL", CFBundleIdentifier=identifier,
                CFBundleName=path.stem, CFBundleExecutable=executable,
                CFBundleShortVersionString=version.split("-")[0],
                CFBundleVersion=str(int(subprocess.check_output(
                    ["git", "-C", ROOT, "rev-list", "--count", "HEAD"]))),
                LSMinimumSystemVersion="15.0", LSUIElement=True, **properties)
    (contents / "Info.plist").write_bytes(plistlib.dumps(info))
    return contents


def notices(resources):
    """Keep upstream texts offline, including packages missing notices in their archive."""
    licenses = resources / "licenses"
    rust = package["reachable_packages"]("aarch64-apple-darwin", "boubou-desktop")
    dependencies = package["write_licenses"](resources, rust)
    shutil.copyfile(ROOT / "LICENSE", licenses / "BouBou.txt")
    (licenses / "dependencies.json").write_text(json.dumps(dependencies, indent=2))


def stage(output):
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    app = bundle(output / "BouBou.app", "ai.entropy.boubou", "BouBou", version,
                 CFBundleIconFile="BouBou", BouBouVersion=version,
                 NSMicrophoneUsageDescription="BouBou uses your microphone for local voice conversations. Audio stays on this Mac.")
    resources = app / "Resources"
    notices(resources)
    icons = output / "BouBou.iconset"
    icons.mkdir()
    for size in (16, 32, 128, 256, 512):
        for scale in (1, 2):
            suffix = "@2x" if scale == 2 else ""
            subprocess.run(["sips", "-z", str(size * scale), str(size * scale),
                            ROOT / "assets/boubou-logo.png", "--out",
                            icons / f"icon_{size}x{size}{suffix}.png"], check=True,
                           stdout=subprocess.DEVNULL)
    subprocess.run(["iconutil", "-c", "icns", icons, "-o", resources / "BouBou.icns"], check=True)
    shutil.rmtree(icons)
    shutil.copyfile(ROOT / "desktop/windows/boubou.ico", resources / "Menu.ico")

    binary = package["build"]("boubou-desktop", "darwin-arm64")
    shutil.copy2(binary, app / "MacOS/BouBou")
    for name in package["WORKERS"]:
        shutil.copy2(binary.with_name(name), app / "MacOS" / name)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    stage(args.output.resolve())
