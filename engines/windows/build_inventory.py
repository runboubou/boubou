"""Account for every installed file in an unpacked Windows T1 runner offline."""

import argparse
import io
import json
import ntpath
import re
import tarfile
import tomllib
from pathlib import Path
from urllib.parse import unquote

import build_archive
import build_llama
import build_runtime
import build_vad
import build_wheel_inventory as wheels
import parakeet
import pocket
import qwen
import vad

LICENSE_FILES = (
    "llm/LICENSE-LLVM-OpenMP", "llm/LICENSE-llama.cpp", "py/LICENSE.txt",
    "py/tcl/tk8.6/demos/license.terms", "py/tcl/tk8.6/license.terms",
)
# IDLE's history includes a copyright section and Tk ships logo usage terms with the images.
CANDIDATES = (
    "py/Lib/ctypes/macholib/README.ctypes", "py/Lib/idlelib/CREDITS.txt", "py/Lib/idlelib/HISTORY.txt",
    "py/Lib/idlelib/Icons/README.txt", "py/tcl/tk8.6/images/README",
)


def origin(url, digest, revision=None):
    if revision is None:
        revision, = re.findall(r"/([0-9a-f]{40})/", url)
    return {"source": url, "revision": revision, "sha256": digest}


def file_stamp(info):
    # On Unix ctime catches in-place updates that preserve the modification time.
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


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
        with (build_runtime.HERE.parents[1] / "Cargo.toml").open("rb") as stream:
            version = tomllib.load(stream)["workspace"]["package"]["version"]
        self.components["BouBou"] = {"source": "engines", "version": version}
        config = b"Lib\nDLLs\ndeps.zip\nLib\\site-packages\n"
        self.match("py/python311._pth", "BouBou", wheels.fingerprint(io.BytesIO(config)),
                   generated_by="build_runtime.py")

    def redist(self, package, replaced):
        with wheels.checked_archive(package, build_runtime.REDIST_SHA256) as archive:
            # Only these selected VSIX members map into the runner. The rest
            # include packaging metadata outside the runner's path alphabet.
            def windows_name(name):
                # ZipInfo translates backslashes only on Windows.
                return ntpath.normpath(name).rstrip(" .").upper()

            def selected(name):
                key = windows_name(name)
                matches = [item for item in archive.infolist() if windows_name(item.filename) == key]
                if [item.orig_filename for item in matches] != [name]:
                    raise ValueError(f"Missing or ambiguous Visual C++ member: {name}")
                return matches[0]

            version = json.loads(archive.read(selected("manifest.json")))["version"]
            self.components["Visual C++"] = origin(build_runtime.REDIST_URL, build_runtime.REDIST_SHA256, version)
            for name in build_runtime.REDIST:
                folder = "OpenMP" if name == "vcomp140.dll" else "CRT"
                member = f"{build_runtime.REDIST_DIR}.{folder}/{name}"
                with archive.open(selected(member)) as source:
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

    def packages(self, report):
        # Keep each packed member under its wheel. Count the container just once.
        packed = {}
        for dist in report["distributions"]:
            wheel = dist["wheel"]
            for item in dist["installed"]:
                if "member" in item:
                    packed[wheel] = packed.get(wheel, 0) + 1
                    continue
                content = item.copy()
                path = content.pop("path")
                self.record(f"py/{path}", wheel, **content)
                # build_parakeet.convert copies this resource from nano-parakeet.
                if path == f"{wheels.SITE}/nano_parakeet/tokenizer.model":
                    if wheels.canonical(dist["name"]) != "nano-parakeet":
                        raise ValueError("Unexpected owner of the Parakeet tokenizer")
                    self.match("stt/tokenizer.model", wheel, content, member="nano_parakeet/tokenizer.model")
        self.record("py/deps.zip", "BouBou", self.files["py/deps.zip"].st_size,
                    report["deps_zip_sha256"], generated_by="build_runtime.py", packed=packed)
        for item in report["helpers"]:
            name = Path(item["path"]).name
            shared = {"boubou_voice.py": "voice.py", "boubou_actions.py": "boubou_actions.py",
                      "boubou_speech_api.py": "boubou_speech_api.py", "boubou_decision.py": "boubou_decision.py", "boubou_pocket_api.py": "pocket_speech.py"}
            source = shared.get(name, f"windows/{name}")
            self.record("py/" + item["path"], "BouBou", item["size"], item["sha256"],
                        source=f"engines/{source}")

    def server(self):
        build_llama.verify(self.root / "llm")
        release = build_llama.RELEASE.rstrip("/").rsplit("/", 1)[1]
        for url, (_, digest, files, prefix) in build_llama.ARCHIVES.items():
            if url == build_runtime.REDIST_URL:  # Both copies were checked against the VSIX.
                continue
            for name in files:
                owner = "CUDA" if name in build_llama.CUDA else "llama.cpp"
                if name in ("libomp.dll", "LICENSE-LLVM-OpenMP"):
                    owner = "LLVM OpenMP"
                self.components[owner] = origin(url, digest, release)
                self.record(f"llm/{name}", owner, *build_llama.FILES[name], member=prefix + name)
        self.record("llm/LICENSE-llama.cpp", "llama.cpp", *build_llama.FILES["LICENSE-llama.cpp"],
                    source=build_llama.LICENSE_URL)

    def models(self):
        qwen.verify(self.root / "model")
        self.components["Qwen3.5-4B Q4_K_M"] = origin(qwen.SOURCE, qwen.SHA256)
        self.record("model/" + qwen.NAME, "Qwen3.5-4B Q4_K_M", qwen.SIZE, qwen.SHA256)

        model = parakeet.MODEL
        url = f"https://huggingface.co/{model}/resolve/{parakeet.REVISION}/{model.split('/')[1]}.nemo"
        self.components[model] = origin(url, parakeet.SOURCE_SHA256)
        manifest = parakeet.manifest(self.root / "stt")
        self.record("stt/model.safetensors", model, **manifest["files"]["model.safetensors"],
                    converted_by="build_parakeet.py", member="./model_weights.ckpt")
        data = (json.dumps(manifest, indent=2) + "\n").encode()
        self.match("stt/manifest.json", model, wheels.fingerprint(io.BytesIO(data)), generated_by="build_parakeet.py")

        pocket.verify(self.root / "tts")
        for name, (source, revision, size, digest) in pocket.FILES.items():
            owner, reviewed = f"Pocket TTS {name}", digest
            url = f"https://huggingface.co/{pocket.REPO}/resolve/{revision}/languages/{source}"
            if Path(name).stem in pocket.VOICES:  # They share one review.
                owner, reviewed = "Pocket TTS voices", pocket.VOICES_SHA256
                url = url.replace("/resolve/", "/tree/").rpartition("/")[0]
            self.components[owner] = origin(url, reviewed, revision)
            self.record(f"tts/{name}", owner, size, digest)

        vad.verify(self.root / "vad")
        for name, (size, digest) in vad.FILES.items():
            owner = "Silero VAD" if name == vad.SILERO else "Smart Turn"
            self.components[owner] = origin(build_vad.URLS[name], digest)
            self.record(f"vad/{name}", owner, size, digest)

    def finish(self, report, texts):
        if extra := self.files.keys() - self.entries.keys():
            raise ValueError(f"Unexpected installed file: {min(extra)}")
        for component in self.components.values():
            component.update(license_files=[], notice_candidates=[])
        for field, names in (("license_files", LICENSE_FILES), ("notice_candidates", CANDIDATES)):
            for name in names:
                if name not in self.entries:
                    raise ValueError(f"Missing notice: {name}")
                entry = self.entries[name]
                text = wheels.save_notice(texts, name, (self.root / name).read_bytes())
                if text["sha256"] != entry["sha256"]:
                    raise ValueError(f"Changed notice: {name}")
                self.components[entry["owner"]][field].append({"path": name, **text})

        entries = [self.entries[name] for name in self.files]
        return {
            "version": 1, "profile": "T1", "review": "pending", "wheels": report,
            "components": self.components, "entries": entries,
            "without_license_file": [name for name, item in self.components.items() if not item["license_files"]],
            "native_files": [item for item in entries if item["path"].lower().endswith((".dll", ".exe", ".pyd"))],
        }

    def check_unchanged(self):
        current = dict(build_archive.staged_files(self.root))
        if current.keys() != self.files.keys():
            raise ValueError("Runner files changed during inventory")
        for name, info in current.items():
            if file_stamp(self.files[name]) != file_stamp(info):
                raise ValueError(f"Runner file changed during inventory: {name}")


def archive_files(directory):
    wheels.check_path(directory, directory=True)
    return {path.name: file_stamp(wheels.check_path(path)) for path in directory.iterdir()}


def build(wheel_dir, sources, root, output):
    with wheels.publish_inventory(output, wheel_dir, sources, root) as report:
        archives = {folder: archive_files(folder) for folder in (wheel_dir, sources)}
        runner = Runner(root)
        runner.python(sources)
        packages = wheels.inventory(wheel_dir, root / "py", report)
        runner.packages(packages)
        runner.server()
        runner.models()
        wheels.write_inventory(report, runner.finish(packages, report / "texts"))

        # A long verification and JSON write can outlive an input file or a whole directory.
        runner.check_unchanged()
        for folder, original in archives.items():
            if archive_files(folder) != original:
                raise ValueError(f"Archive files changed during inventory: {folder.name}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("wheels", type=Path, help="Directory containing exactly the locked wheels")
    parser.add_argument("sources", type=Path, help="Directory with the pinned Python, VSIX and NLTK archives")
    parser.add_argument("runner_root", type=Path, help="Unpacked T1 directory with all six components")
    parser.add_argument("output", type=Path, help="New directory for the review inventory")
    args = parser.parse_args()
    build(args.wheels, args.sources, args.runner_root, args.output)
