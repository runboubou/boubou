"""Build the private, unsigned Windows Setup fixture, not a release package."""

import hashlib
import json
import mmap
import os
from pathlib import Path
import shutil
import stat
import struct
import subprocess
import time
import tomllib
from urllib.request import urlopen
from xml.dom import minidom
import xml.etree.ElementTree as ET
import zipfile

import licenses
import pe
import runtime

ROOT = Path(__file__).resolve().parents[3]
APP = "boubou-desktop.exe"
CLI = "boubou-cli.exe"
# Copied out of the package as `boubou.exe` for the user's PATH. It starts the CLI.
LAUNCHER = "boubou-launcher.exe"
# Velopack replaces the folder of this name, so it is not `BouBou`, where the desktop keeps its data.
PACKAGE = "BouBouApp"
# The name in the Start menu and Installed apps.
TITLE = "BouBou"
SETUP = f"{PACKAGE}-win-Setup.exe"
STUB = f"{TITLE}.exe"
INVENTORY = "setup-payload-inventory.json"
TOOL_VERSION = "1.2.161"
TOOL_SOURCE = "92d6a1c91716729d449034df5c50307dcce39493"
TOOL_URL = (f"https://github.com/velopack/velopack/releases/download/{TOOL_VERSION}/"
            f"vpk.{TOOL_VERSION}.nupkg")
TOOL_SIZE = 146_884_263
TOOL_SHA256 = "2b56ce117f803fc70c103cb423bd040e395e40370f6ff6e10818e9ff9c26a323"
UPDATE_SHA256 = "acefb4a2cb46cc77ed3c2364db17f8bd2a25e2197cfeae56cd85e88a7ac21ac5"
TOOL_DLL = "tools/net10.0/any/vpk.dll"

# SetupBundle.cs in TOOL_SOURCE: two little-endian Int64s immediately before this
# marker point to the full nupkg appended to the unsigned Setup image.
BUNDLE_MARKER = hashlib.sha256(b"squirrel bundle").digest()
NUSPEC = f"{PACKAGE}.nuspec"
RELS = "_rels/.rels"
TYPES = "[Content_Types].xml"
MEMBERS = {
    "desktop": (f"lib/app/{APP}", f"current/{APP}"),
    "cli": (f"lib/app/{CLI}", f"current/{CLI}"),
    "cli-launcher": (f"lib/app/{LAUNCHER}", f"current/{LAUNCHER}"),
    "updater-uninstaller": ("lib/app/Squirrel.exe", "Update.exe"),
    "launcher-stub": (f"lib/app/{TITLE}_ExecutionStub.exe", STUB),
    "package-manifest": (NUSPEC, None),
    "app-manifest": ("lib/app/sq.version", "current/sq.version"),
    "opc-content-types": (TYPES, None),
    "opc-relationships": (RELS, None),
}
EXECUTABLES = [role for role, (member, _) in MEMBERS.items() if member.endswith(".exe")]
# The Cargo program behind each of BouBou's own members.
PROGRAMS = {"desktop": "boubou-desktop", "cli": "boubou", "cli-launcher": "boubou-launcher"}


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def receive_tool(source, target, size, sha256):
    deadline = time.monotonic() + 180
    digest = hashlib.sha256()
    remaining = size
    with target.open("xb") as out:
        while block := source.read1(min(1024 * 1024, remaining + 1)):
            if time.monotonic() >= deadline:
                raise TimeoutError("Velopack tool download deadline expired")
            remaining -= len(block)
            require(remaining >= 0, "Velopack tool archive is too large")
            digest.update(block)
            out.write(block)
    require(remaining == 0 and digest.hexdigest() == sha256,
            "Velopack tool archive length or SHA-256 differs from the pin")


def digest_file(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def programs(folder):
    """BouBou's programs in Cargo's output `folder`, by their roles in the package."""
    return {role: folder / f"{name}.exe" for role, name in PROGRAMS.items()}


def digests(paths):
    return {role: digest_file(path) for role, path in paths.items()}


def require_receipt(paths, receipt):
    """Require both hosts to pin these workers. Only a debug build surely keeps the pin as one text."""
    pin = digest_file(receipt).encode()
    for role in ("desktop", "cli"):
        require(pin in paths[role].read_bytes(), f"The {role} does not pin the worker receipt")


def verify_manifest(xml, version):
    # TOOL_SOURCE's bundle.rs consumes local names at any depth and assigns
    # character/CDATA events separately. Only accept the pinned fixture shape:
    # one metadata container, unique scalar fields, and no nested elements.
    ns = "http://schemas.microsoft.com/packaging/2010/07/nuspec.xsd"
    expected = {
        "id": PACKAGE, "title": TITLE, "description": TITLE, "authors": TITLE,
        "version": version, "channel": "win", "mainExe": APP, "os": "win",
        "rid": "win-x64", "shortcutLocations": "StartMenuRoot",
        "shortcutAumid": f"velopack.{PACKAGE}", "machineArchitecture": "x64",
    }
    empty = {"dependencies", "runtimeDependencies"}
    # Velopack reads the manifest as UTF-8 rather than autodetecting XML encodings.
    try:
        text = xml.decode("utf-8")
    except UnicodeDecodeError as error:
        raise AssertionError("Expected a UTF-8 manifest") from error
    require("\0" not in text, "Expected a UTF-8 manifest without NUL characters")
    with minidom.parseString(text) as document:
        # Parsing text ignores the declaration for decoding but retains its value.
        require(document.encoding is None or document.encoding.lower() == "utf-8",
                "Expected a UTF-8 manifest declaration or no encoding declaration")
        root = document.documentElement
        require(document.doctype is None and (root.namespaceURI, root.localName) == (ns, "package"),
                "Unexpected manifest package")
        children = [node for node in root.childNodes if node.nodeType == node.ELEMENT_NODE]
        require(len(children) == 1 and (children[0].namespaceURI, children[0].localName) == (ns, "metadata"),
                "Unexpected manifest metadata")

        seen = set()
        for item in children[0].childNodes:
            if item.nodeType != item.ELEMENT_NODE:
                continue
            key = item.localName
            message = f"Unexpected manifest {key.lower()}"
            require(item.namespaceURI == ns and key not in seen and (key in expected or key in empty),
                    message)
            nodes = item.childNodes
            require(not item.hasAttributes() and
                    (not nodes or (len(nodes) == 1 and nodes[0].nodeType == item.TEXT_NODE)), message)
            text = nodes[0].data if nodes else ""
            require(text == expected[key] if key in expected else not text.strip(" \t\r\n"), message)
            seen.add(key)
        for key in expected:
            require(key in seen, f"Missing manifest {key.lower()}")


def describe(file, size, path, *, executable=False, installed_path=None, image_size=None):
    try:
        info = pe.inspect(file, size if image_size is None else image_size)
    except ValueError as error:
        raise AssertionError(f"{path}: {error}") from error
    if executable:
        require(info is not None and info[0] == pe.AMD64, f"{path} is not an AMD64 PE image")
    else:
        require(info is None, f"Unexpected executable content in {path}")
    file.seek(0)
    entry = {"path": path, "size": size, "sha256": hashlib.file_digest(file, "sha256").hexdigest()}
    if info is not None:
        entry.update(pe_machine=info[0], embedded_certificate_present=info[1])
    if installed_path is not None:
        entry["installed_path"] = installed_path
    return entry


def verify_candidate(path, version, texts, inputs=None, native=()):
    """`texts` is the folder that licenses.py wrote.

    `inputs` has the digests of BouBou's programs. Without it, the executables are signed, so theirs are others."""
    licenses.verify(texts)
    # Velopack installs `lib/app` as `current`.
    installed_texts = {f"licenses/{path.relative_to(texts).as_posix()}": path
                       for path in texts.rglob("*") if path.is_file()}
    require(installed_texts, "There are no license texts to compare with")
    with zipfile.ZipFile(path) as archive:
        members = archive.infolist()
        names = [item.orig_filename for item in members]
        expected = sorted([name for name, _ in MEMBERS.values()] + [f"lib/app/{name}" for name in installed_texts]
                          + [f"lib/app/{path.name}" for path in native])
        require(sorted(names) == expected,
                f"Unexpected full package members: {sorted(set(names) ^ set(expected)) or names}")
        by_name = dict(zip(names, members))
        files = {}
        for name, item in by_name.items():
            mode = stat.S_IFMT(item.external_attr >> 16)
            require(mode in (0, stat.S_IFREG) and item.filename == name and not item.extra
                    and not item.external_attr & (stat.FILE_ATTRIBUTE_DIRECTORY | stat.FILE_ATTRIBUTE_REPARSE_POINT),
                    f"Unexpected full package member attributes: {name}")
        for name, source in [*installed_texts.items(), *((path.name, path) for path in native)]:
            item = by_name[f"lib/app/{name}"]
            require(item.file_size == source.stat().st_size, f"Changed size: {name}")
            with archive.open(item) as file:
                files[name] = describe(file, item.file_size, item.filename, installed_path=f"current/{name}",
                                       executable=name.endswith((".dll", ".exe")))
            kind = "license text" if name in installed_texts else "worker file"
            require(files[name]["sha256"] == digest_file(source), f"Changed {kind}: {name}")
        for role, (name, installed_path) in MEMBERS.items():
            item = by_name[name]
            executable = role in EXECUTABLES
            if not executable:
                require(item.file_size <= 64 * 1024, f"Oversized package metadata: {name}")
            with archive.open(item) as file:
                entry = describe(file, item.file_size, name, executable=executable, installed_path=installed_path)
                files[role] = entry
                if executable:
                    continue
                file.seek(0)
                data = file.read()
                if role in ("package-manifest", "app-manifest"):
                    verify_manifest(data, version)
                elif name == RELS:
                    rels = ET.fromstring(data)
                    ns = "{http://schemas.openxmlformats.org/package/2006/relationships}"
                    require(rels.tag == ns + "Relationships" and len(rels) == 1
                            and rels[0].tag == ns + "Relationship" and rels[0].attrib == {
                                "Type": "http://schemas.microsoft.com/packaging/2010/07/manifest",
                                "Target": f"/{NUSPEC}", "Id": "R1",
                            }, "Unexpected full package manifest relationship")
                else:
                    require(ET.fromstring(data).tag ==
                            "{http://schemas.openxmlformats.org/package/2006/content-types}Types",
                            "Unexpected full package content types")
        known = {} if inputs is None else inputs | {"updater-uninstaller": UPDATE_SHA256}
        for role, digest in known.items():
            entry = files[role]
            require(entry["sha256"] == digest, f"Full package {entry['path']} differs from its input")
        return files


def verify_embedded_package(setup, package):
    with setup.open("rb") as image, package.open("rb") as full:
        size, length = os.fstat(image.fileno()).st_size, os.fstat(full.fileno()).st_size
        offset = size - length
        require(length > 0 and offset >= 16 + len(BUNDLE_MARKER), "Invalid Setup bundle size")
        with mmap.mmap(image.fileno(), 0, access=mmap.ACCESS_READ) as mapped:
            marker = mapped.find(BUNDLE_MARKER, 0, offset)
            require(marker >= 16 and mapped.find(BUNDLE_MARKER, marker + 1, offset) == -1,
                    "Expected one Setup bundle marker in the native image")
            require(struct.unpack_from("<qq", mapped, marker - 16) == (offset, length),
                    "Setup bundle range does not match the appended full package")
        image.seek(offset)
        while block := full.read(1024 * 1024):
            require(image.read(len(block)) == block, "Setup bundle bytes differ from the full package")
    return offset


def payload_inventory(setup, package, scratch, version, texts, inputs, native=()):
    files = verify_candidate(package, version, texts, inputs, native)
    image_size = verify_embedded_package(setup, package)
    with setup.open("rb") as file:
        entry = describe(file, os.fstat(file.fileno()).st_size, setup.relative_to(scratch).as_posix(),
                         executable=True, image_size=image_size)
    require(not entry["embedded_certificate_present"], "Expected an unsigned Setup fixture")
    files["setup"] = entry
    with package.open("rb") as file:
        files["full-package"] = describe(
            file, os.fstat(file.fileno()).st_size, package.relative_to(scratch).as_posix(),
            installed_path=f"packages/{PACKAGE}-{version}-full.nupkg")
    inventory = {
        "schema": 1,
        "scope": "private-unsigned-setup-proof",
        "review_status": "review-pending",
        "package": PACKAGE,
        "version": version,
        "tool": {"name": "Velopack", "version": TOOL_VERSION, "source_commit": TOOL_SOURCE,
                 "url": TOOL_URL, "size": TOOL_SIZE, "sha256": TOOL_SHA256},
        "files": files,
    }
    return inventory


def inventory_bytes(inventory):
    return (json.dumps(inventory, indent=2, sort_keys=True) + "\n").encode()


def write_inventory(setup, package, scratch, version, texts, inputs, native=()):
    inventory = payload_inventory(setup, package, scratch, version, texts, inputs, native)
    (scratch / INVENTORY).write_bytes(inventory_bytes(inventory))
    return inventory


def prepare_tool(scratch):
    tool_archive = scratch / "vpk.nupkg"
    with urlopen(TOOL_URL, timeout=15) as source:
        receive_tool(source, tool_archive, TOOL_SIZE, TOOL_SHA256)
    tool = scratch / "tool"
    with zipfile.ZipFile(tool_archive) as archive:
        archive.getinfo(TOOL_DLL)
        archive.extractall(tool)
    return tool


def imported_dlls(exe):
    # The host names the workers' CRT files to verify them. Check PE imports
    # instead of treating the inventory (or an embedded package) as a dependency.
    vswhere = Path(os.environ["ProgramFiles(x86)"], "Microsoft Visual Studio/Installer/vswhere.exe")
    tools = subprocess.check_output(
        [vswhere, "-utf8", "-latest", "-products", "*", "-requires", "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
         "-find", r"VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe"], encoding="utf-8",
    ).splitlines()
    require(tools, "MSVC dumpbin is required to inspect Windows imports")
    imports = subprocess.check_output([tools[-1], "/nologo", "/dependents", exe]).lower()
    dlls = [line.strip() for line in imports.splitlines() if line.endswith(b".dll")]
    require(dlls, f"Cannot read {exe.name} imports")
    return dlls


def require_clean_start(exe):
    require(not any(name.startswith((b"vcruntime", b"msvcp140")) for name in imported_dlls(exe)),
            f"{exe.name} needs the Visual C++ runtime, which a clean Windows PC does not have")


def run_velopack(paths, scratch, *, version, tool, texts, signing=(), native=()):
    """Return Velopack's Setup and full package. `signing` holds its options for signing them."""
    for path in paths.values():
        require_clean_start(path)
    source_dir, output, temp = (scratch / name for name in ("app", "pack", "temp"))
    for folder in (source_dir, output, temp):
        folder.mkdir()
    for role, path in paths.items():
        shutil.copyfile(path, source_dir / Path(MEMBERS[role][1]).name)
    for path in native:
        shutil.copyfile(path, source_dir / path.name)
    licenses.verify(texts)  # Velopack signs the programs that it finds in this folder.
    shutil.copytree(texts, source_dir / "licenses")
    env = {key: value for key, value in os.environ.items() if not key.upper().startswith("VPK_")}
    env.update(TEMP=str(temp), TMP=str(temp))
    subprocess.run(["dotnet", tool / TOOL_DLL, "--skip-updates", "pack", "--packId", PACKAGE,
                    "--packTitle", TITLE, "--packAuthors", TITLE, "--packVersion", version,
                    "--packDir", source_dir, "--mainExe", APP, "--runtime", "win-x64",
                    "--shortcuts", "StartMenuRoot", "--delta", "None", "--noPortable",
                    "--outputDir", output, *signing],
                   cwd=scratch, env=env, check=True, timeout=600 if signing else 120)
    package = output / f"{PACKAGE}-{version}-full.nupkg"
    require(list(output.glob("*.nupkg")) == [package], f"Expected only the full package {package.name}")
    return output / SETUP, package


def pack(paths, scratch, *, version, tool, texts, native=()):
    setup, package = run_velopack(paths, scratch, version=version, tool=tool, texts=texts, native=native)
    return write_inventory(setup, package, scratch, version, texts, digests(paths), native)


def cargo_version():
    return tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]


def build(folder, scratch, workers):
    """Pack the debug programs in Cargo's output `folder` with their workers."""
    paths = programs(folder)
    require_receipt(paths, workers / runtime.RECEIPT)
    texts = scratch / "licenses"
    licenses.build(texts)
    return pack(paths, scratch, version=cargo_version(), tool=prepare_tool(scratch), texts=texts,
                native=runtime.files(workers, cuda=False, signed=False))
