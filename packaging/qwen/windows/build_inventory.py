"""Account for every installed file in an unpacked Windows T1 runner offline."""

import io
import json
import re
import tarfile
import tomllib
from pathlib import Path
from urllib.parse import unquote

import build_archive
import build_llama
import build_runtime
import build_wheel_inventory as wheels


def origin(url, digest, version=None):
    if version is None:
        version = re.search(r"/([0-9a-f]{40})/", url)[1]
    return {"source": url, "revision": version, "sha256": digest}


class Runner:
    def __init__(self, root):
        self.root = root
        self.files = dict(build_archive.staged_files(root))
        self.entries = {}
        self.components = {}

    def record(self, path, owner, size, sha256, **details):
        """Give a verified installed file exactly one owner."""
        if path in self.entries:
            raise ValueError(f"Ambiguous installed file: {path}")
        if path not in self.files:
            raise ValueError(f"Missing installed file: {path}")
        if self.files[path].st_size != size:
            raise ValueError(f"Size mismatch: {path}")
        self.entries[path] = {"path": path, "owner": owner, "size": size, "sha256": sha256, **details}

    def match(self, path, owner, content, **details):
        self.record(path, owner, **content, **details)
        build_llama.verify_file(self.root / path, content["size"], content["sha256"])

    def python(self, sources):
        wheels.check_path(sources, directory=True)
        archives = {Path(key).name + ".zip" for key in build_runtime.ARCHIVES}
        if {path.name for path in sources.iterdir()} != {"python.tar.gz", "redist.vsix", *archives}:
            raise ValueError("Missing or unexpected runtime sources")

        url = build_runtime.PYTHON
        version = unquote(url.rsplit("/", 1)[1].split("-")[1])
        self.components["CPython"] = origin(url, build_runtime.PYTHON_SHA256, version)
        # Match the selection in build_runtime.build. The two older DLLs are
        # source records only. Their installed paths belong to the VSIX.
        skip = ("python/Lib/site-packages/", "python/Lib/ensurepip/", "python/Scripts/")
        replaced = {}
        with (
            wheels.checked_file(sources / "python.tar.gz", build_runtime.PYTHON_SHA256) as stream,
            tarfile.open(fileobj=stream, mode="r:gz") as archive,
        ):
            for member in archive:
                if not member.isfile() or member.name.startswith(skip):
                    continue
                prefix, _, name = member.name.partition("/")
                if prefix != "python" or name in replaced:
                    raise ValueError(f"Unexpected Python member: {member.name}")
                with archive.extractfile(member) as source:
                    content = wheels.fingerprint(source)
                if name in ("vcruntime140.dll", "vcruntime140_1.dll"):
                    replaced[name] = {"owner": "CPython", "member": member.name, **content}
                else:
                    self.match(f"py/{name}", "CPython", content, member=member.name)

        self.redist(sources / "redist.vsix", replaced)
        self.nltk(sources)
        with (build_runtime.HERE.parents[2] / "Cargo.toml").open("rb") as stream:
            version = tomllib.load(stream)["package"]["version"]
        self.components["BouBou"] = {"source": "packaging/qwen", "version": version}
        config = b"Lib\nDLLs\ndeps.zip\nLib\\site-packages\n"
        self.match("py/python311._pth", "BouBou", wheels.fingerprint(io.BytesIO(config)),
                   generated_by="build_runtime.py")

    def redist(self, package, replaced):
        with wheels.checked_archive(package, build_runtime.REDIST_SHA256) as archive:
            version = json.loads(archive.read("manifest.json"))["version"]
            self.components["Visual C++"] = origin(build_runtime.REDIST_URL, build_runtime.REDIST_SHA256, version)
            for name in build_runtime.REDIST:
                folder = "OpenMP" if name == "vcomp140.dll" else "CRT"
                member = f"{build_runtime.REDIST_DIR}.{folder}/{name}"
                if [n for n in archive.namelist() if n.upper() == member.upper()] != [member]:
                    raise ValueError(f"Missing or ambiguous Visual C++ library: {name}")
                with archive.open(member) as source:
                    content = wheels.fingerprint(source)
                details = {"replaces": replaced[name]} if name in replaced else {}
                self.match(f"py/{name}", "Visual C++", content, member=member, **details)
                if name in build_llama.CRT:
                    self.match(f"llm/{name}", "Visual C++", content, member=member)
        build_runtime.check_redist(self.root / "py")

    def nltk(self, sources):
        for key, digest in build_runtime.ARCHIVES.items():
            parent, name = key.split("/")
            owner = f"NLTK {name}"
            self.components[owner] = origin(build_runtime.NLTK + key + ".zip", digest)
            with wheels.checked_archive(sources / f"{name}.zip", digest) as archive:
                for member in wheels.members(archive, allow_directories=True):
                    with archive.open(member) as source:
                        self.match(f"py/nltk_data/{parent}/{member}", owner, wheels.fingerprint(source),
                                   member=member)
        build_runtime.check_data(self.root / "py/nltk_data")
