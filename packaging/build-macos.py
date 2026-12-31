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
# Includes the pinned pronunciation dictionaries in boubou-onnx.
MAX_PACKED = 64 * 1024 * 1024
NATIVE_TARGETS = {"darwin-arm64": "aarch64-apple-darwin", "linux-x64": "x86_64-unknown-linux-gnu"}
# The workspace lists the inference programs. Use that same inventory to build,
# license, hash and verify both targets, including the Mac desktop helpers.
WORKERS = {
    binary["name"]: binary["name"].removeprefix("boubou-") + "_sha256"
    for member in tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["members"]
    if member.startswith("engines/")
    for binary in tomllib.loads((ROOT / member / "Cargo.toml").read_text()).get("bin", [])
}
LICENSES = [
    (filename, url, digest)
    for filename, digest, url in (
        line.split() for line in Path(__file__).with_name("native-notices.lock").read_text().splitlines()
    )
]


def output(*argv):
    return subprocess.check_output(argv, cwd=ROOT, encoding="utf-8").strip()


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def curl(*args):
    command = ["curl", "-q", "-fsSL", "--proto", "=https", "--retry", "3", "--retry-all-errors",
               "--connect-timeout", "10", "--max-time", "120", *args]
    try:
        return subprocess.check_output(command)
    except subprocess.CalledProcessError as error:
        # A Windows access violation stops curl itself before --retry can run.
        if error.returncode != 0xC0000005:
            raise
        print("curl crashed. Retrying the pinned download once.", file=sys.stderr)
        return subprocess.check_output(command)


def download(url):
    try:
        return curl(url)
    except subprocess.CalledProcessError:
        # GitHub's raw host sometimes returns 503 throughout the retries.
        # Request the same file at the same revision via its Contents API.
        prefix = "https://raw.githubusercontent.com/"
        if not url.startswith(prefix):
            raise
        owner, repo, revision, path = url[len(prefix):].split("/", 3)
        api = f"https://api.github.com/repos/{owner}/{repo}/contents/{path}?ref={revision}"
        return curl("-H", "Accept: application/vnd.github.raw+json", api)


def fetch_license(path, url, expected):
    data = download(url)
    if hashlib.sha256(data).hexdigest() != expected:
        raise SystemExit(f"Upstream license checksum mismatch: {path.name}")
    path.write_bytes(data)


# jpreprocess-naist-jdic embeds data fetched by its Cargo build script. Check
# the SHA-256 list of the actual eight files, including names and ordering.
NAIST_JDIC = "0f7f51a14668b2d482d4a42bf1edeb19b949c3ba460bb98d8b4db2b1679ba7f0"


def build_and_hash_dictionary(command, env):
    messages = subprocess.check_output([*command, "--message-format=json-render-diagnostics"], cwd=ROOT, env=env)
    folders = [Path(value) for event in map(json.loads, messages.splitlines())
               if event["reason"] == "build-script-executed"
               for name, value in event["env"] if name == "JPREPROCESS_WORKDIR"]
    if len(folders) != 1:
        raise SystemExit("Expected one Japanese dictionary in the native build")
    listing = "".join(f"{sha256(path)}  {path.name}\n" for path in sorted(folders[0].iterdir()))
    return hashlib.sha256(listing.encode()).hexdigest()


def build_workers(command, env):
    if build_and_hash_dictionary(command, env) == NAIST_JDIC:
        return
    # A restored OUT_DIR can prevent jpreprocess from renaming its download.
    # Retry only that package with an empty output directory. A locally
    # generated dictionary has different metadata and must never ship.
    target = command[command.index("--target") + 1]
    folder = command[command.index("--target-dir") + 1]
    print("Japanese dictionary checksum mismatch. Rebuilding jpreprocess-naist-jdic.", file=sys.stderr)
    subprocess.run(["cargo", "clean", "--locked", "--offline", "--target", target, "--target-dir", folder,
                    "-p", "jpreprocess-naist-jdic", *(["--release"] if "--release" in command else [])],
                   cwd=ROOT, env=env, check=True)
    if build_and_hash_dictionary(command, env) != NAIST_JDIC:
        raise SystemExit("Japanese dictionary checksum mismatch")


def build(program, key, *extra, **environment):
    """Build the app and every worker without tuning them for the build machine."""
    target = NATIVE_TARGETS[key]
    names = (program, *extra, *WORKERS)
    build_workers(
        ["cargo", "build", "--release", "--locked", "--offline", "--target", target,
         "--target-dir", str(ROOT / "target"), *(flag for name in names for flag in ("--bin", name))],
        env={**os.environ, "MACOSX_DEPLOYMENT_TARGET": "15.0", "CMAKE_OSX_DEPLOYMENT_TARGET": "15.0",
             "GGML_NATIVE": "OFF", **environment},
    )
    release = ROOT / "target" / target / "release"
    if key == "darwin-arm64":
        for name in names:
            subprocess.run(["lipo", release / name, "-verify_arch", "arm64"], check=True)
            subprocess.run(["codesign", "--verify", "--strict", release / name], check=True)
    return release / program


def build_linux(folder):
    binary = build("boubou", "linux-x64")
    folder.mkdir()
    for name in ("boubou", *WORKERS):
        shutil.copy2(binary.with_name(name), folder / name)
    # A Mac can assemble this archive too, but only a Linux host can query the CLI.
    (folder / "models.txt").write_text(output(str(binary), "list") + "\n")
    checksums(folder)


def reachable_packages(target, package="boubou", *extra, features=()):
    """Cargo packages compiled into the binary for this target, other than Boubou itself."""
    flags = ["--features", ",".join(features)] if features else []
    # When assembling a Linux archive on a Mac, Cargo resolves build tools for the host.
    metadata = json.loads(output("cargo", "metadata", "--locked", "--offline", "--format-version", "1",
                                 "--filter-platform", target, "--filter-platform", "host-tuple", *flags))
    # Metadata also resolves feature combinations enabled only by tests.
    # Ask Cargo for the normal and build edges of the packaged binaries.
    programs = [arg for name in (package, *extra, *WORKERS) for arg in ("-p", name)]
    tree = output("cargo", "tree", "--locked", "--offline", "--target", target,
                  "--prefix", "none", "--edges", "normal,build", *programs, *flags)
    selected = {tuple(line.split()[:2]) for line in tree.splitlines() if line.strip()}
    packages = [p for p in metadata["packages"] if (p["name"], "v" + p["version"]) in selected]
    if len(packages) != len(selected):
        raise SystemExit(f"Missing or ambiguous Cargo package for {target}")
    return [p for p in packages if p["id"] not in metadata["workspace_members"]]


def pinned_notices():
    """One upstream file can cover several crates or need a distinct name beside other licenses."""
    for row in NOTICES.read_text().splitlines():
        names, expected, url, *filename = row.split()
        for name in names.split(","):
            yield name, expected, url, filename[0] if filename else Path(url).name


def cargo_licenses(packages):
    """A sibling crate can already carry the pinned text, as whisper-rs does for its sys crate."""
    texts = {}
    for package in packages:
        path = Path(package["manifest_path"]).with_name("LICENSE")
        if path.is_file():
            data = path.read_bytes()
            texts[hashlib.sha256(data).hexdigest()] = data
    return texts


def write_licenses(folder, packages):
    """Upstream and dependency license texts for one binary; returns BUILD.json's dependency list."""
    (folder / "licenses").mkdir()
    for filename, url, expected in LICENSES:
        fetch_license(folder / "licenses" / filename, url, expected)
    dependencies = []
    notices = list(pinned_notices())
    fetched = cargo_licenses(packages)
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
                    text.write_bytes(fetched[expected])
                else:
                    fetch_license(text, url, expected)
                    fetched[expected] = text.read_bytes()
        if not any(p.is_file() and p.stat().st_size for p in target.iterdir()):
            raise ValueError(f"Missing offline notice for {target.name}")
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


def inventory(files):
    return "".join(f"{digest}  {path}\n" for path, digest in sorted(files.items())).encode()


def checksums(folder):
    sums = folder / "SHA256SUMS"
    files = {p.relative_to(folder).as_posix(): sha256(p) for p in folder.rglob("*") if p.is_file() and p != sums}
    sums.write_bytes(inventory(files))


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


def stage_platform(folder, key, executable):
    folder.mkdir()
    target = NATIVE_TARGETS[key]
    shutil.copy2(executable, folder / "boubou")
    (folder / "boubou").chmod(0o755)
    shutil.copy2(ROOT / "LICENSE", folder / "LICENSE")
    dependencies = write_licenses(folder, reachable_packages(target))
    (folder / "THIRD_PARTY_NOTICES.txt").write_text(
        "Third-party license texts are under licenses/. Dependency versions and declared licenses are in BUILD.json. BouBou downloads and verifies model weights on first use. Public distribution review remains pending.\n"
    )
    native = {}
    for name, field in WORKERS.items():
        worker = folder / name
        shutil.copy2(executable.with_name(name), worker)
        worker.chmod(0o755)
        native[field] = sha256(worker)
    native["models"] = (output(str(folder / "boubou"), "list") if key == "darwin-arm64"
                        else executable.with_name("models.txt").read_text()).splitlines()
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
        "--linux", type=Path, metavar="DIR",
        help="include a Linux CLI and workers from --build-linux",
    )
    parser.add_argument("--build-linux", type=Path, metavar="DIR",
                        help="compile the Linux CLI and workers for packaging with --linux")
    args = parser.parse_args()
    if args.build_linux:
        if args.linux or (sys.platform, platform.machine()) != ("linux", "x86_64"):
            parser.error("--build-linux requires Linux x86-64 and no other options")
        return build_linux(args.build_linux)
    on_mac = sys.platform == "darwin" and platform.machine() == "arm64"
    if not on_mac and not args.linux:
        raise SystemExit("Build the Mac archive on an Apple Silicon Mac. Another computer takes --linux alone.")
    if output("git", "status", "--porcelain"):
        raise SystemExit(
            "Commit the reviewed packaging candidate before building its archive."
        )
    platforms = {}
    if on_mac:
        binary = build("boubou", "darwin-arm64")
        platforms["darwin-arm64"] = binary
    else:
        binary = args.linux / "boubou"
    version = output(str(binary), "--version").split()[1]
    source = output("git", "rev-parse", "HEAD")
    if tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"] != version:
        raise SystemExit("Cargo and binary versions must match.")
    destination = ROOT / "target/dist" / source[:7]
    if args.linux:
        platforms["linux-x64"] = args.linux / "boubou"
    if destination.exists():
        raise SystemExit(f"Candidate already exists; preserve its receipt: {destination}")
    if args.linux:
        for name in ("boubou", *WORKERS):
            with (args.linux / name).open("rb") as executable:
                header = executable.read(20)
            # ELF64, x86-64 (e_machine 0x3E).
            if header[:5] != b"\x7fELF\x02" or header[18:20] != b"\x3e\x00":
                raise SystemExit(f"Expected an x86-64 Linux executable: {name}")
    provenance = {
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
        for key, executable in platforms.items():
            folder = temporary / key
            receipt = stage_platform(folder, key, executable)
            toolchain = mac_build if key == "darwin-arm64" else cargo_lock
            write_build(folder, {**provenance, **toolchain, **receipt})
            packed.append(pack_native(folder, temporary, staged, native_name(version, key)))
        staged.rename(destination)
        for archive, checksum in packed:
            print(f"Development candidate: {destination / archive.relative_to(staged)}")
            print(f"SHA-256: {checksum}")


if __name__ == "__main__":
    main()
