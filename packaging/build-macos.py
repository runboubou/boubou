#!/usr/bin/env python3
"""Build native CLI archives from a clean commit: on Apple Silicon, or the Linux one alone on Linux."""

import argparse
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
NOTICES = ROOT / "desktop/packaging/macos/notices.lock"
sys.path.insert(0, str(ROOT / "engines"))
from build_runner import TARGETS, ship_app, sources_digest  # noqa: E402
# CLI candidates carry the app, not the runner or model weights.
MAX_PACKED = 32 * 1024 * 1024
NATIVE_TARGETS = {"darwin-arm64": "aarch64-apple-darwin", "linux-x64": "x86_64-unknown-linux-gnu"}
MAC_WORKERS = {f"boubou-{name}": f"{name}_sha256" for name in ("pocket", "llama", "whisper")}
LICENSES = [
    (
        "llama.cpp-MIT.txt",
        "https://raw.githubusercontent.com/ggml-org/llama.cpp/8642541b255bfb5dc39cd351a178be09013a55d6/LICENSE",
        "94f29bbed6a22c35b992c5c6ebf0e7c92f13b836b90f36f461c9cf2f0f1d010d",
    ),
    (
        "pocket-tts-MIT.txt",
        "https://raw.githubusercontent.com/kyutai-labs/pocket-tts/796abfa0037a4172e9334566b3cfbf6df8eec240/LICENSE",
        "23f18e03dc49df91622fe2a76176497404e46ced8a715d9d2b67a7446571cca3",
    ),
]
# The standalone readers share the same public Pocket model, tokenizer and voice sources.
for name, entry in json.loads((ROOT / "engines/windows/licenses.json").read_text()).items():
    if name.startswith("Pocket TTS "):
        for filename, source in entry["texts"].items():
            notice = f"{name}-{filename}" if filename == "README.md" else filename
            row = (notice, source["url"], source["sha256"])
            if row not in LICENSES:
                LICENSES.append(row)


def output(*argv):
    return subprocess.check_output(argv, cwd=ROOT, text=True).strip()


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()



def fetch_license(path, url, expected):
    subprocess.run(
        ["curl", "-fsSL", "--retry", "5", "--retry-all-errors", "--connect-timeout", "10", "--max-time", "40",
         "--output", str(path), url],
        check=True,
    )
    if sha256(path) != expected:
        raise SystemExit(f"Upstream license checksum mismatch: {path.name}")


def build_macos(program):
    """Build the app and its workers for macOS 15 without host-specific CPU tuning."""
    target = NATIVE_TARGETS["darwin-arm64"]
    names = (program, *MAC_WORKERS)
    subprocess.run(
        ["cargo", "build", "--release", "--locked", "--offline", "--target", target,
         "--target-dir", str(ROOT / "target"), *(flag for name in names for flag in ("--bin", name))],
        cwd=ROOT, check=True,
        env={**os.environ, "MACOSX_DEPLOYMENT_TARGET": "15.0", "CMAKE_OSX_DEPLOYMENT_TARGET": "15.0",
             "GGML_NATIVE": "OFF"},
    )
    release = ROOT / "target" / target / "release"
    for name in names:
        subprocess.run(["lipo", release / name, "-verify_arch", "arm64"], check=True)
        subprocess.run(["codesign", "--verify", "--strict", release / name], check=True)
    return release / program


def reachable_packages(target, package="boubou"):
    """Cargo packages compiled into the binary for this target, other than Boubou itself."""
    metadata = json.loads(output("cargo", "metadata", "--locked", "--offline", "--format-version", "1",
                                 "--filter-platform", target))
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    programs = {package}
    if target == NATIVE_TARGETS["darwin-arm64"]:
        programs.update(MAC_WORKERS)
    roots = [p["id"] for p in metadata["packages"] if p["name"] in programs and not p["source"]]
    if len(roots) != len(programs):
        raise SystemExit(f"Missing local program for {target}")
    seen, pending = set(), roots
    while pending:
        node = pending.pop()
        if node not in seen:
            seen.add(node)
            pending.extend(dep["pkg"] for dep in nodes[node]["deps"])
    return [p for p in metadata["packages"] if p["id"] in seen and p["id"] not in metadata["workspace_members"]]


def pinned_notices():
    """One upstream file can cover several crates or need a distinct name beside other licenses."""
    for row in NOTICES.read_text().splitlines():
        names, expected, url, *filename = row.split()
        for name in names.split(","):
            yield name, expected, url, filename[0] if filename else Path(url).name


def write_licenses(folder, packages):
    """Upstream and dependency license texts for one binary; returns BUILD.json's dependency list."""
    (folder / "licenses").mkdir()
    for filename, url, expected in LICENSES:
        fetch_license(folder / "licenses" / filename, url, expected)
    dependencies = []
    notices = list(pinned_notices())
    fetched = {}
    for package in packages:
        directory = Path(package["manifest_path"]).parent
        license_files = {
            p for p in directory.iterdir()
            if p.name.upper().startswith(("LICENSE", "COPYING", "NOTICE")) and p.is_file()
        }
        if package.get("license_file") and (directory / package["license_file"]).is_file():
            license_files.add(directory / package["license_file"])
        target = folder / "licenses/dependencies" / f"{package['name']}-{package['version']}"
        target.mkdir(parents=True)
        for path in sorted(license_files):
            shutil.copy2(path, target / path.name)
        # Some crates, including Earshot, omit upstream license files from the archive.
        for name, expected, url, filename in notices:
            if name == target.name:
                text = target / filename
                if expected in fetched:
                    shutil.copyfile(fetched[expected], text)
                else:
                    fetch_license(text, url, expected)
                    fetched[expected] = text
        dependencies.append({
            "name": package["name"],
            "version": package["version"],
            "license": package.get("license"),
            "included_license_files": sorted(p.name for p in target.iterdir()),
        })
    sysroot = Path(output("rustc", "--print", "sysroot"))
    for file in ["COPYRIGHT.html", "COPYRIGHT-library.html"]:
        source_file = sysroot / "share/doc/rust" / file
        if source_file.is_file():
            shutil.copy2(source_file, folder / "licenses" / f"Rust-{file}")
    return sorted(dependencies, key=lambda p: (p["name"], p["version"]))


def checksums(folder):
    sums = folder / "SHA256SUMS"
    files = sorted(p for p in folder.rglob("*") if p.is_file() and p != sums)
    (folder / "SHA256SUMS").write_text(
        "".join(f"{sha256(p)}  {p.relative_to(folder).as_posix()}\n" for p in files)
    )


def finish_archive(path, destination):
    if path.stat().st_size > MAX_PACKED:
        raise SystemExit(
            f"{path.name} is {path.stat().st_size} bytes; the limit is {MAX_PACKED}. Download large files at run time."
        )
    archive = destination / path.name
    checksum = sha256(path)
    os.replace(path, archive)
    (destination / f"{archive.name}.sha256").write_text(f"{checksum}  {archive.name}\n")
    return archive, checksum


def native_name(version, key):
    return f"boubou-{version}-{key}"


def pack_native(folder, temporary, destination, name):
    path = temporary / (name + ".tar.gz")
    with tarfile.open(path, "w:gz") as archive:
        archive.add(folder, arcname=name, recursive=False)
        for file in sorted(p for p in folder.rglob("*") if p.is_file()):
            archive.add(file, arcname=f"{name}/{file.relative_to(folder).as_posix()}", recursive=False)
    return finish_archive(path, destination)


def stage_platform(folder, key, executable, qwen):
    folder.mkdir()
    target = NATIVE_TARGETS[key]
    shutil.copy2(executable, folder / "boubou")
    (folder / "boubou").chmod(0o755)
    shutil.copy2(ROOT / "LICENSE", folder / "LICENSE")
    if qwen:
        (folder / "qwen").mkdir()
        for file in ["runtime.json", "models.json"]:
            shutil.copyfile(qwen / file, folder / "qwen" / file)
        ship_app(folder / "qwen", key)
    dependencies = write_licenses(folder, reachable_packages(target))
    (folder / "THIRD_PARTY_NOTICES.txt").write_text(
        "Third-party license texts are under licenses/. Dependency versions and declared licenses are in BUILD.json. BouBou downloads and verifies model weights on first use. Public distribution review remains pending.\n"
    )
    native = {}
    if key == "darwin-arm64":
        for name, field in MAC_WORKERS.items():
            worker = folder / name
            shutil.copy2(executable.with_name(name), worker)
            worker.chmod(0o755)
            native[field] = sha256(worker)
        native["models"] = output(str(folder / "boubou"), "list").splitlines()
    return {
        **native,
        "target": target,
        "binary_sha256": sha256(folder / "boubou"),
        "license_sources": [{"name": n, "url": u, "sha256": s} for n, u, s in LICENSES],
        "dependencies": dependencies,
    }


def write_build(folder, build):
    (folder / "BUILD.json").write_text(json.dumps(build, indent=2) + "\n")
    checksums(folder)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--qwen", type=Path, metavar="DIR",
        help="include reviewed runtime.json and models.json from a Qwen candidate build",
    )
    parser.add_argument(
        "--linux", type=Path, metavar="DIR",
        help="include an x86-64 Linux release build (DIR/boubou) and its Qwen manifests (DIR/qwen)",
    )
    args = parser.parse_args()
    on_mac = sys.platform == "darwin" and platform.machine() == "arm64"
    if not on_mac and (args.qwen or not args.linux):
        raise SystemExit("Build the Mac archive on an Apple Silicon Mac. Another computer takes --linux alone.")
    if on_mac and not args.qwen:
        parser.error("a Mac build requires --qwen")
    if output("git", "status", "--porcelain"):
        raise SystemExit(
            "Commit the reviewed packaging candidate before building its archive."
        )
    platforms = {}
    if on_mac:
        binary = build_macos("boubou")
        platforms["darwin-arm64"] = (binary, args.qwen)
    else:
        binary = args.linux / "boubou"
    version = output(str(binary), "--version").split()[1]
    source = output("git", "rev-parse", "HEAD")
    if tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"] != version:
        raise SystemExit("Cargo and binary versions must match.")
    destination = ROOT / "target/dist" / source[:7]
    if args.linux:
        platforms["linux-x64"] = (args.linux / "boubou", args.linux / "qwen")
    if destination.exists():
        raise SystemExit(f"Candidate already exists; preserve its receipt: {destination}")
    if args.qwen:
        runtime = json.loads((args.qwen / "runtime.json").read_text())
        # An archive leaves out the runner (about 650 MB); users download it on first pull.
        if not str(runtime.get("url") or "").startswith("https://"):
            raise SystemExit("Build the Qwen runner with --url; CLI candidates cannot carry it.")
        runner = args.qwen / "runner.tar.gz"
        if runner.stat().st_size != runtime["size"] or sha256(runner) != runtime["sha256"]:
            raise SystemExit("Qwen archive does not match its release manifest")
    if args.linux:
        with (args.linux / "boubou").open("rb") as executable:
            header = executable.read(20)
        # An ELF64 executable for x86-64 (e_machine 0x3E).
        if header[:5] != b"\x7fELF\x02" or header[18:20] != b"\x3e\x00":
            raise SystemExit("The Linux build must be an x86-64 executable.")
        runtime = json.loads((args.linux / "qwen/runtime.json").read_text())
        if not str(runtime.get("url") or "").startswith("https://"):
            raise SystemExit("The Linux Qwen runner must be published at an HTTPS URL.")
        # The Linux runner is rebuilt only when its sources change, so check it is current.
        if runtime.get("sources_sha256") != sources_digest(TARGETS["Linux", "x86_64"]):
            raise SystemExit(
                "The published Linux runner is older than its sources. Rebuild and publish it "
                "as engines/README.md describes."
            )
    build = {
        "version": version,
        "channel": "development",
        "source_commit": source,
        "source_url": f"https://github.com/runboubou/boubou/commit/{source}",
        "public_distribution_review": "pending",
    }
    cargo_lock = {"cargo_lock_sha256": sha256(ROOT / "Cargo.lock")}
    mac_build = on_mac and {
        "rustc": output("rustc", "--version"),
        "clang": output("xcrun", "clang", "--version").splitlines()[0],
        "sdk": output("xcrun", "--show-sdk-version"),
        **cargo_lock,
        "signing": "development/ad-hoc; no Developer ID",
        "notarization": "NOT RUN",
        "another_mac_acceptance": "NOT RUN",
    }
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".boubou-package-", dir=destination.parent) as temporary:
        temporary = Path(temporary)
        staged = temporary / "output"
        staged.mkdir()
        packed = []
        for key, (executable, qwen) in platforms.items():
            folder = temporary / key
            receipt = stage_platform(folder, key, executable, qwen)
            toolchain = mac_build if key == "darwin-arm64" else cargo_lock
            write_build(folder, {**build, **toolchain, **receipt})
            packed.append(pack_native(folder, temporary, staged, native_name(version, key)))
        staged.rename(destination)
        for archive, checksum in packed:
            print(f"Development candidate: {destination / archive.relative_to(staged)}")
            print(f"SHA-256: {checksum}")


if __name__ == "__main__":
    main()
