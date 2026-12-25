"""Reconcile the locked Windows wheels with a staged T1 private Python offline."""

import argparse
import hashlib
import json
import os
import re
import stat
import zipfile
from contextlib import contextmanager
from email.parser import Parser
from itertools import product
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.parse import unquote

import build_qwen
import build_runtime
from build_archive import DEVICE
from parakeet import is_reparse_point

LOCK = build_runtime.HERE / "requirements.lock"
SITE = "Lib/site-packages"
LOADER = "sklearn/_distributor_init.py"
REMOVED = {"sklearn/.libs/msvcp140.dll", "sklearn/.libs/vcomp140.dll"}
NOTICE = re.compile(r"licen[cs]e|copying|notice|copyright|third[-_. ]?party", re.IGNORECASE)


def canonical(name):
    return re.sub(r"[-_.]+", "-", name).lower()


def check_path(path, directory=False):
    info = path.lstat()
    expected = stat.S_ISDIR if directory else stat.S_ISREG
    if not expected(info.st_mode) or is_reparse_point(info):
        raise ValueError(f"Unexpected package entry: {path.name}")
    return info


@contextmanager
def checked_file(path, digest):
    # Read the members through the same handle that supplied the pinned bytes.
    before = check_path(path)
    with path.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != digest:
            raise ValueError(f"SHA-256 mismatch: {path.name}")
        stream.seek(0)
        yield stream
    after = check_path(path)
    if (not os.path.samestat(before, after) or before.st_size != after.st_size
            or before.st_mtime_ns != after.st_mtime_ns):
        raise ValueError(f"Archive changed while reading: {path.name}")


@contextmanager
def checked_archive(path, digest):
    with checked_file(path, digest) as stream, zipfile.ZipFile(stream) as archive:
        yield archive


def locked_wheels(wheels):
    """Accept just the two pin formats used by the T1 lock, including the CPU wheel URLs."""
    pins = {}
    for line in LOCK.read_text(encoding="utf-8").splitlines():
        if not line or line.startswith("#"):
            continue
        match = re.fullmatch(
            r"(([\w.-]+)(?:\[pocket\])?(?:==([\w.+]+)| @ (https://\S+))) --hash=sha256:([0-9a-f]{64})",
            line, re.ASCII,
        )
        if not match or canonical(match[2]) in pins:
            raise ValueError(f"Invalid or duplicate wheel pin: {line}")
        requirement, name, version, url, digest = match.groups()
        pins[canonical(name)] = requirement, version, url, digest
    if not pins:
        raise ValueError("Empty wheel lock")

    check_path(wheels, directory=True)
    for path in sorted(wheels.iterdir(), key=lambda p: p.name):
        wheel = re.fullmatch(r"([\w.]+)-([\w.+]+)-[\w.]+-[\w.]+-[\w.]+\.whl", path.name, re.ASCII)
        if not wheel or canonical(wheel[1]) not in pins:
            raise ValueError(f"Unexpected wheel: {path.name}")
        requirement, version, url, digest = pins.pop(canonical(wheel[1]))
        if (url and unquote(url.rsplit("/", 1)[-1]) != path.name) or (version and version != wheel[2]):
            raise ValueError(f"Wheel does not match pin: {path.name}")
        with checked_archive(path, digest) as archive:
            yield archive, path.name, requirement, digest
    if pins:
        raise ValueError(f"Missing wheel: {min(pins)}")


def members(archive, *, allow_directories=False, folders=None):
    files = []
    seen = set()
    if folders is None:
        folders = {}
    for entry in archive.infolist():
        name = entry.filename
        parts = name.removesuffix("/").split("/")
        kind = stat.S_IFDIR if entry.is_dir() else stat.S_IFREG
        key = name.removesuffix("/").upper()
        if (entry.orig_filename != name or key in seen
                or stat.S_IFMT(entry.external_attr >> 16) not in (0, kind)
                or (entry.is_dir() and (not allow_directories or entry.file_size))
                or any(not re.fullmatch(r"[a-zA-Z0-9_+.() -]{1,255}", part)
                       or part.endswith((" ", ".")) or DEVICE.fullmatch(part.upper().partition(".")[0].rstrip(" "))
                       for part in parts)):
            raise ValueError(f"Unsafe or duplicate ZIP entry: {name}")
        seen.add(key)
        # A ZIP can name directories only implicitly, or also use their names as files.
        folder = name.rpartition("/")[0]
        while folder:
            if folders.setdefault(folder.upper(), folder) != folder:
                raise ValueError(f"Ambiguous ZIP directory: {folder}")
            folder = folder.rpartition("/")[0]
        if not entry.is_dir():
            files.append(name)
    for name in files:
        if name.upper() in folders:
            raise ValueError(f"Ambiguous ZIP file: {name}")
    return sorted(files)


def metadata(archive, wheel, files):
    name, version, *tags = wheel.removesuffix(".whl").split("-")
    directory = f"{name}-{version}.dist-info"
    path = f"{directory}/METADATA"
    roots = {member.partition("/")[0] for member in files}
    if path not in files or {root for root in roots if root.lower().endswith(".dist-info")} != {directory}:
        raise ValueError(f"Missing or ambiguous METADATA: {wheel}")
    headers = Parser().parsestr(archive.read(path).decode("utf-8"), headersonly=True)
    if (headers.defects or len(headers.get_all("Name", [])) != 1
            or len(headers.get_all("Metadata-Version", [])) != 1
            or not re.fullmatch(r"[0-9]+\.[0-9]+", headers["Metadata-Version"])
            or len(headers.get_all("License-Expression", [])) > 1
            or canonical(headers["Name"]) != canonical(name) or headers.get_all("Version") != [version]):
        raise ValueError(f"Wheel metadata mismatch: {wheel}")

    # A hash pins the bytes, but a version pin does not name the wheel file.
    # WHEEL lists one Tag per combination, even for compressed tags like py2.py3.
    descriptor = f"{directory}/WHEEL"
    if descriptor not in files:
        raise ValueError(f"Missing WHEEL: {wheel}")
    info = Parser().parsestr(archive.read(descriptor).decode("utf-8"), headersonly=True)
    expanded = ["-".join(tag) for tag in product(*(part.split(".") for part in tags))]
    if info.defects or sorted(info.get_all("Tag", [])) != sorted(expanded):
        raise ValueError(f"WHEEL tags do not match filename: {wheel}")
    preload = REMOVED | {LOADER}
    if canonical(name) == "scikit-learn":
        if not preload.issubset(files):
            raise ValueError("Missing scikit-learn preload files")
    elif not preload.isdisjoint(files):
        raise ValueError(f"Unexpected scikit-learn preload files: {wheel}")
    return headers, directory


def save_notice(texts, name, data):
    if not data.strip():
        raise ValueError(f"Empty notice: {name}")
    digest = hashlib.sha256(data).hexdigest()
    target = texts / digest
    if not target.exists():
        target.write_bytes(data)
    return {"size": len(data), "sha256": digest}


def notices(archive, files, headers, directory, texts):
    def collect(member):
        return {"member": member, **save_notice(texts, member, archive.read(member))}

    folders = [f"{directory}/licenses"]
    # Older metadata occurs both in the modern layout and directly under .dist-info.
    if tuple(map(int, headers["Metadata-Version"].split("."))) < (2, 4):
        folders.append(directory)
    declared = []
    for reference in headers.get_all("License-File", []):
        matches = [f"{folder}/{reference}" for folder in folders if f"{folder}/{reference}" in files]
        if len(matches) != 1:
            raise ValueError(f"Missing or ambiguous License-File in {directory}: {reference}")
        declared.append({"reference": reference, **collect(matches[0])})
    resolved = {item["member"] for item in declared}
    candidates = [
        collect(name) for name in files
        if name not in resolved
        and (NOTICE.search(name.rsplit("/", 1)[-1]) or name in build_runtime.NOTICE_HEADERS)
    ]
    return declared, candidates


def fingerprint(stream):
    digest = hashlib.sha256()
    size = 0
    while chunk := stream.read(1024**2):
        digest.update(chunk)
        size += len(chunk)
    return {"size": size, "sha256": digest.hexdigest()}


def expect(expected, name, content, packed=False):
    # A loose copy can shadow an import in deps.zip. Give each Windows path one owner.
    if name.upper() in expected:
        raise ValueError(f"Ambiguous package file: {name}")
    if content is None:
        # An omitted member still has a single owner and must stay absent.
        expected[name.upper()] = None
        return
    expected[name.upper()] = name, packed, content
    location = {"path": "deps.zip", "member": name} if packed else {"path": f"{SITE}/{name}"}
    return {**location, **content}


def omission(name):
    if name in REMOVED:
        return "app-local runtime"
    if ".data/" in name:
        return "wheel data"
    if name.endswith(".pyc"):
        return "bytecode"
    if name.endswith(".onnx"):
        return "example model"
    if name in build_runtime.OTHER_CPUS:
        return "other processor"
    if name == build_runtime.ASIO:
        return "ASIO SDK"
    if name.startswith(build_runtime.HEADERS) and name not in build_runtime.NOTICE_HEADERS:
        return "C++ header"
    if "/tests/" in name and name.partition("/")[0] not in build_runtime.ZIP_PACKAGES:
        return "package test"


def installed_files(archive, files, expected):
    installed, omitted = [], []
    for name in files:
        with archive.open(name) as stream:
            source = fingerprint(stream)
        if reason := omission(name):
            expect(expected, name, None)
            omitted.append({"member": name, "reason": reason, **source})
        elif name == LOADER:
            # Reproduce the one preload edit in build_runtime.unpack_wheels.
            original = archive.read(name)
            old = b'    libs_path = op.join(op.dirname(__file__), ".libs")'
            if original.count(old) != 1:
                raise ValueError("Unexpected scikit-learn DLL loader")
            edited = original.replace(old, b"    import sys\r\n    libs_path = op.dirname(sys.executable)")
            content = {"size": len(edited), "sha256": hashlib.sha256(edited).hexdigest()}
            installed.append({**expect(expected, name, content), "original": source})
        else:
            packed = name.partition("/")[0] in build_runtime.ZIP_PACKAGES
            installed.append(expect(expected, name, source, packed))
    return installed, omitted


def reconcile(root, expected):
    def check(name, stream, packed=False):
        item = expected.pop(name.upper(), None)
        if not item or item[:2] != (name, packed):
            raise ValueError(f"Unexpected installed file: {name}")
        if fingerprint(stream) != item[2]:
            raise ValueError(f"Changed installed file: {name}")

    site = root / SITE
    for directory in (root, root / "Lib", site):
        check_path(directory, directory=True)
    for path in (root / "Lib", site, root / "deps.zip"):
        aliases = [p.name for p in path.parent.iterdir() if p.name.rstrip(" .").upper() == path.name.upper()]
        if aliases != [path.name]:
            raise ValueError(f"Missing or ambiguous package path: {path.name}")
    with checked_archive(root / "deps.zip", build_runtime.DEPS_SHA256) as archive:
        for name in members(archive):
            with archive.open(name) as stream:
                check(name, stream, packed=True)

    folders = [site]
    while folders:
        seen = set()
        for path in folders.pop().iterdir():
            info = path.lstat()
            name = path.relative_to(site).as_posix()
            if is_reparse_point(info) or path.name.endswith((" ", ".")) or path.name.upper() in seen:
                raise ValueError(f"Unexpected package entry: {name}")
            seen.add(path.name.upper())
            if stat.S_ISDIR(info.st_mode):
                folders.append(path)
            elif stat.S_ISREG(info.st_mode):
                with path.open("rb") as stream:
                    check(name, stream)
            else:
                raise ValueError(f"Unexpected package entry: {name}")
    for item in expected.values():
        if item is not None:
            raise ValueError(f"Missing installed file: {item[0]}")


def inventory(wheels, root, report):
    texts = report / "texts"
    texts.mkdir()
    # Loose files and deps.zip share Windows package paths across all wheels.
    folders = {}
    expected, distributions, native, undeclared = {}, [], [], []
    for archive, wheel, requirement, digest in locked_wheels(wheels):
        files = members(archive, allow_directories=True, folders=folders)
        headers, directory = metadata(archive, wheel, files)
        name = headers["Name"]
        declared, candidates = notices(archive, files, headers, directory, texts)
        sboms = [{"member": member, **save_notice(texts, member, archive.read(member))}
                 for member in files if member.startswith(f"{directory}/sboms/")]
        installed, omitted = installed_files(archive, files, expected)
        distributions.append({
            "name": name, "version": headers["Version"], "requirement": requirement,
            "wheel": wheel, "sha256": digest, "metadata_version": headers["Metadata-Version"],
            "license_expression": headers.get("License-Expression"), "license_files": declared,
            "notice_candidates": candidates, "sboms": sboms, "installed": installed, "omitted": omitted,
        })
        binaries = [
            item for item in installed if item.get("member", item["path"]).lower().endswith((".dll", ".pyd", ".exe"))
        ]
        native.extend({"distribution": name, **item} for item in binaries)
        if not declared:
            undeclared.append({"distribution": name, "native_files": len(binaries)})

    helpers = []
    with TemporaryDirectory(dir=report.parent) as scripts:
        build_runtime.stage_scripts(Path(scripts))
        for path in sorted(Path(scripts).iterdir(), key=lambda p: p.name):
            with path.open("rb") as stream:
                helpers.append(expect(expected, path.name, fingerprint(stream)))
    # A later wheel can also put a directory at an earlier file's path.
    for key in folders:
        if key in expected:
            raise ValueError(f"Ambiguous package file: {folders[key]}")
    reconcile(root, expected)
    return {
        "version": 1, "profile": "T1", "review": "pending", "deps_zip_sha256": build_runtime.DEPS_SHA256,
        "without_license_file": undeclared, "distributions": distributions,
        "native_files": native, "helpers": helpers,
    }


@contextmanager
def publish_inventory(output, *inputs):
    output = build_qwen.new_output(output)
    if any(output.resolve().is_relative_to(path.resolve()) for path in inputs):
        raise ValueError("Keep the inventory outside its inputs")
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output.parent, prefix=".inventory-") as work:
        report = Path(work) / "report"
        report.mkdir()
        yield report
        build_qwen.require_new(output)
        build_qwen.publish(report, output)


def write_inventory(report, data):
    with (report / "inventory.json").open("x", encoding="utf-8", newline="\n") as stream:
        json.dump(data, stream, indent=2)
        stream.write("\n")


def build(wheels, root, output):
    with publish_inventory(output, wheels, root) as report:
        write_inventory(report, inventory(wheels, root, report))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("wheels", type=Path, help="Directory containing exactly the locked wheels")
    parser.add_argument("private_py", type=Path, help="Staged py/ directory containing deps.zip and Lib")
    parser.add_argument("output", type=Path, help="New directory for the review inventory")
    args = parser.parse_args()
    build(args.wheels, args.private_py, args.output)
