"""Build the unsigned Apple silicon application using the checked Qwen candidate."""
import argparse
import json
import plistlib
import shutil
import subprocess
import runpy
import tarfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
package = runpy.run_path(str(ROOT / "packaging/build-macos.py"))
from build_runner import digest, ship_app, tree_digest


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


def stage(source, output):
    version = json.loads((ROOT / "packaging/package.json").read_text())["version"]
    manifest = json.loads((source / "runtime.json").read_text())
    archive = source / "runner.tar.gz"
    if manifest["min_macos"] != "15.0" or digest(archive) != manifest["sha256"]:
        raise ValueError("Expected the verified macOS 15 runner")
    app = bundle(output / "BouBou.app", "ai.entropy.boubou", "BouBou", version,
                 CFBundleIconFile="BouBou", BouBouVersion=version)
    resources = app / "Resources"
    runtime = bundle(app / "Helpers/BouBou Runtime.app", "ai.entropy.boubou.runtime",
                     "python3.11", version)
    data = runtime / "Resources"
    with tarfile.open(archive) as tar:
        tar.extractall(data, filter="data")
    if tree_digest(data) != manifest["tree_sha256"]:
        raise ValueError("Runner did not extract intact")
    (data / "bin/python3.11").rename(runtime / "MacOS/python3.11")
    (data / "bin/python3").unlink()
    (data / "bin").rmdir()
    dependencies = package["write_licenses"](resources, package["reachable_packages"]("aarch64-apple-darwin"))
    shutil.copyfile(ROOT / "LICENSE", resources / "licenses/BouBou.txt")
    (resources / "licenses/dependencies.json").write_text(json.dumps(dependencies, indent=2))
    qwen = resources / "qwen"
    qwen.mkdir()
    ship_app(qwen)
    shutil.copyfile(source / "models.json", qwen / "models.json")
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

    messages = subprocess.check_output([
        "cargo", "build", "--manifest-path", ROOT / "Cargo.toml", "--release", "--locked",
        "--bin", "boubou-desktop", "--message-format=json-render-diagnostics"], text=True)
    for line in messages.splitlines():
        record = json.loads(line)
        if record["reason"] == "build-script-executed" and record["package_id"].startswith("path+"):
            helper = Path(record["out_dir"]) / "boubou-audio"
            if helper.is_file():
                shutil.copy2(helper, app / "Helpers/boubou-audio")
        if record.get("executable") and record["target"]["name"] == "boubou-desktop":
            shutil.copy2(record["executable"], app / "MacOS/BouBou")
    for path in [app / "Helpers/boubou-audio", app / "MacOS/BouBou", runtime / "MacOS/python3.11"]:
        subprocess.run(["lipo", path, "-verify_arch", "arm64"], check=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    stage(args.candidate.resolve(), args.output.resolve())
