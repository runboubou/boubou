"""Build the unsigned Apple silicon application using the checked Qwen candidate."""
import argparse
import csv
import json
import plistlib
import runpy
import shutil
import subprocess
import tarfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
package = runpy.run_path(str(ROOT / "packaging/build-macos.py"))
from build_runner import digest, ship_app, tree_digest  # noqa: E402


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


def notices(resources, data):
    """Keep upstream texts offline, including packages missing notices in their archive."""
    licenses = resources / "licenses"
    rust = package["reachable_packages"]("aarch64-apple-darwin")
    dependencies = package["write_licenses"](resources, rust)
    shutil.copyfile(ROOT / "LICENSE", licenses / "BouBou.txt")
    shutil.copyfile(data / "lib/python3.11/LICENSE.txt", licenses / "Python.txt")
    shutil.copytree(data / "licenses", licenses, dirs_exist_ok=True)
    shutil.copyfile(data / "silero/LICENSE", licenses / "silero.txt")
    site = data / "lib/python3.11/site-packages"
    names = ("license", "licence", "notice", "copying", "copyright", "thirdparty", "third-party", "third_party")
    for record in sorted(site.glob("*.dist-info/RECORD")):
        name = record.parent.name.removesuffix(".dist-info")
        folder = licenses / "Python" / name
        folder.mkdir(parents=True)
        with record.open(newline="") as stream:
            for entry, *_ in csv.reader(stream):
                path = Path(entry)
                if not path.name.lower().startswith(names):
                    continue
                if path.is_absolute() or ".." in path.parts:
                    raise ValueError(f"Invalid notice path in {name}")
                (folder / path.parent).mkdir(parents=True, exist_ok=True)
                shutil.copyfile(site / path, folder / path)
        if name == "espeakng_loader-0.2.4":
            shutil.copyfile(data / "licenses/espeakng-loader/LICENSE", folder / "LICENSE")

    for crate in rust:
        source = Path(crate["manifest_path"]).parent / "license"
        if source.is_file():
            shutil.copyfile(source, licenses / "dependencies" / f"{crate['name']}-{crate['version']}" / "license")
    for row in Path(__file__).with_name("notices.lock").read_text().splitlines():
        name, expected, url = row.split()
        folder = licenses / "Python" / name
        if not folder.exists():
            folder = licenses / "dependencies" / name
        if folder.exists():
            package["fetch_license"](folder / Path(url).name, url, expected)

    for category in ("Python", "dependencies"):
        for folder in (licenses / category).iterdir():
            if not any(p.is_file() and p.stat().st_size for p in folder.rglob("*")):
                raise ValueError(f"Missing offline notice for {folder.name}")
    for dep in dependencies:
        folder = licenses / "dependencies" / f"{dep['name']}-{dep['version']}"
        dep["included_license_files"] = sorted(path.name for path in folder.iterdir())
    (licenses / "dependencies.json").write_text(json.dumps(dependencies, indent=2))


def stage(source, output):
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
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
    notices(resources, data)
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
