"""Build a relocatable, hash-locked Qwen runner for this computer: Apple Silicon or x86-64 Linux, with CUDA or for the CPU."""

import argparse
import csv
import hashlib
import gzip
import io
import json
import os
import platform
import shutil
import subprocess
import tarfile
import tempfile
from pathlib import Path
from urllib.request import urlopen

import bundle_data

HERE = Path(__file__).resolve().parent
RELEASE = "https://github.com/astral-sh/python-build-standalone/releases/download/20261026/"
# Boubou's own scripts, page and voice data ship beside the binary, not in the runner,
# so changing them never rebuilds or re-downloads the runner. They find the runner from its interpreter.
APP = ["voice.py", "boubou_actions.py", "boubou_decision.py", "pocket_speech.py", "mac.py", "cuda.py", "runtimes.json", "clone.html", "voices"]
LINUX_PYTHON = {
    "python": RELEASE + "cpython-3.11.18%2B20261026-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz",
    "python_sha256": "17c4978a36c496dc53c08899ef8dad1ad2734f6325f08d6033a1e66419e0af26",
}
# Phonemize an unlisted word as Kokoro does: spaCy's English model, then espeak-ng.
# KittenTTS phonemizes with the same espeak-ng data through its ONNX runtime.
CONVERSATION = """import tempfile
from pathlib import Path
from misaki import en, espeak
from omnivoice import VoiceClonePrompt
from speech_to_speech.LLM.chat import Chat, make_user_message
assert VoiceClonePrompt.load(str(runner["VOICES"] / "omnivoice.prompt")).ref_text
assert len((runner["VOICES"] / "chattts.txt").read_text().strip()) == 859
runner["preserve_qwen_user_turns"]()
chat = Chat(8)
for text in ("Tell me a long story.", "Stop. What is the capital of France?"):
    chat.add_item(make_user_message(text))
assert [message["role"] for message in chat.to_transformers_chat()] == ["user", "user"]
assert len(chat.buffer) == 2
runner["read_aloud"]()
with tempfile.TemporaryDirectory() as work:
    runner["link_espeak_data"](Path(work))
    assert en.G2P(fallback=espeak.EspeakFallback(british=False))("Boubou")[0]
"""
TARGETS = {
    ("Darwin", "arm64"): {
        "python": RELEASE + "cpython-3.11.18%2B20261026-aarch64-apple-darwin-install_only_stripped.tar.gz",
        "python_sha256": "f3e1cd83a7f1d70e58b0d69102c18bd6867d2f973068dc5cbfd5822e445c66df",
        "lock": "requirements-macos.lock",
        # The build checks the runner with these scripts from this folder.
        "entries": ["voice.py", "mac.py"],
        # Pull requests reuse the runner of main while this digest holds, so it also covers how the runner
        # is built and checked.
        "tools": ["build_runner.py", "smoke.py"],
        "imports": "kittenml.kittentts_legacy.onnx_model, mlx.core, omnivoice, pocket_tts, sounddevice, speech_to_speech.cli",
        "device": "mlx.core.default_device()",
        # Kokoro reads Mandarin with jieba and pypinyin, and Japanese with fugashi and unidic-lite.
        # An interrupted Chinese reply keeps the half sentence heard in its history.
        "check": CONVERSATION + "entries[0]['read_japanese']()\nfrom misaki import ja, zh\n"
                 "assert zh.ZHG2P()('你好')[0] and ja.JAG2P()('こんにちは')[0]\n"
                 "runner['keep_heard_wide_text']()\n"
                 "from speech_to_speech.api.openai_realtime.handlers import response\n"
                 "assert response._heard_transcript([['你好，我是小猫。', 100, 100]], 50) == '你好，我'",
        "host": {"min_macos": "15.0"},
    },
    ("Linux", "x86_64"): {
        **LINUX_PYTHON,
        "lock": "requirements-linux.lock",
        "entries": ["voice.py", "cuda.py"],
        # PortAudio is not installed with sounddevice here; Boubou owns audio and never imports it.
        "imports": "kittenml.kittentts_legacy.onnx_model, kokoro, nano_parakeet, omnivoice, pocket_tts, speech_to_speech.cli, torch",
        # Upstream's lighter CUDA setup serves the language model with llama.cpp, which uses PyTorch's CUDA libraries.
        "llama": ("https://github.com/ggml-org/llama.cpp/releases/download/b11960/llama-b11960-bin-ubuntu-cuda-13.4-x64.tar.gz",
                  "0cf758b28483593a5a15e0d2c9b686c40840d1f8be9b5bb2417f04a053113907"),
        "check": CONVERSATION,
        "device": "'CUDA', torch.version.cuda",
        # CUDA 13 needs driver 580.65.06 or later. Ubuntu 24.04's glibc 2.39 is the oldest tested.
        # `needed_driver` in src/modular.rs has the driver for llama.cpp's exact CUDA version.
        "host": {"min_nvidia_driver": "580.65.06", "min_glibc": "2.39"},
    },
    # `boubou serve --apis` without `realtime` needs no NVIDIA card, so it gets a runner without the CUDA libraries.
    ("Linux", "x86_64", "cpu"): {
        **LINUX_PYTHON,
        "lock": "requirements-linux-cpu.lock",
        "data": bundle_data.silero,
        "entries": ["voice.py", "cuda.py", "pocket_speech.py"],
        "imports": "nano_parakeet, numpy, pocket_tts, torch, uvicorn",
        "check": "assert runner['speech_finder']()(numpy.zeros(16000)) == []\n"
                 "runner['_private_transcription_app']('key', None)",
        "device": "'CPU', torch.__version__",
        "host": {"min_glibc": "2.39"},
    },
}
# Each manifest of the Linux package, the published manifest it is copied from, and that runner's target.
LINUX_RUNNERS = {
    "runtime.json": (HERE / "runner-linux-x64.json", TARGETS["Linux", "x86_64"]),
    "runtime-cpu.json": (HERE / "runner-linux-x64-cpu.json", TARGETS["Linux", "x86_64", "cpu"]),
}


def ship_app(destination):
    """Place Boubou's own files beside a runner manifest, where `boubou` runs them."""
    for name in APP:
        if (HERE / name).is_dir():
            shutil.copytree(HERE / name, destination / name, dirs_exist_ok=True)
        else:
            shutil.copy2(HERE / name, destination / name)


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def download(url, sha256, path):
    with urlopen(url, timeout=120) as response, path.open("wb") as f:
        shutil.copyfileobj(response, f)
    if digest(path) != sha256:
        raise ValueError(f"Checksum mismatch: {url}")


def address(sha256, published):
    """Where the package's users get the runner. Without an address they need the archive itself."""
    return f"https://dl.runboubou.com/runners/{sha256}.tar.gz" if published else None


def sources_digest(target):
    """Hash what goes into this host's runner, so a published runner older than its sources is caught."""
    names = [target["lock"], "bundle_data.py", *target.get("tools", ())]
    pins = [target["python"], target["python_sha256"], *target.get("llama", ())]
    content = hashlib.sha256("\n".join(pins).encode())
    for name in names:
        content.update(f"\n{name}\n".encode())
        content.update((HERE / name).read_bytes())
    return content.hexdigest()


def tree_digest(root):
    """Hash one sorted line per entry, as Boubou does to verify the installed runner without its archive."""
    lines = []
    for folder, directories, files in os.walk(root):
        for name in directories + files:
            path = Path(folder, name)
            relative = path.relative_to(root).as_posix()
            if "\t" in relative or "\n" in relative:
                raise ValueError(f"Unsupported file name: {relative!r}")
            if path.is_symlink():
                lines.append(f"{relative}\tlink\t{os.readlink(path)}\n")
            elif path.is_dir():
                lines.append(f"{relative}\tdir\n")
            else:
                kind = "exec" if path.stat().st_mode & 0o111 else "file"
                lines.append(f"{relative}\t{kind}\t{digest(path)}\n")
    return hashlib.sha256("".join(sorted(lines)).encode()).hexdigest()


def forget_records(root, removed):
    """Drop removed entry scripts from each RECORD. Their hashes cover a build-time shebang, which
    would otherwise change the runner on every build."""
    for record in root.glob("lib/python*/site-packages/*.dist-info/RECORD"):
        site = record.parent.parent
        # pip writes CRLF rows; keep every other row byte for byte.
        lines = record.read_bytes().decode().splitlines(keepends=True)
        kept = [line for line in lines if Path(os.path.normpath(site / next(csv.reader([line]))[0])) not in removed]
        if len(kept) != len(lines):
            record.write_bytes("".join(kept).encode())


def indexed_archive(root, archive):
    """One gzip member per tar entry: ordinary full extraction plus verified file-range updates."""
    root = root.resolve()
    entries = []
    with archive.open("wb") as stream, tarfile.open(fileobj=io.BytesIO(), mode="w") as metadata:
        # Only gettarinfo is used; the archive bytes are written by the gzip streams below.
        for path in sorted(root.rglob("*")):
            relative = path.relative_to(root).as_posix()
            if path.is_symlink() and (os.readlink(path).startswith("/") or not path.resolve(strict=True).is_relative_to(root)):
                raise ValueError(f"Non-relocatable link: {relative}")
            metadata.inodes.clear()
            info = metadata.gettarinfo(str(path), arcname=relative)
            info.uid = info.gid = info.mtime = 0
            info.uname = info.gname = ""
            entry = {"path": relative}
            if info.isdir():
                entry["kind"] = "dir"
            elif info.issym():
                entry.update(kind="link", target=info.linkname)
            elif info.isfile():
                entry.update(kind="file", size=info.size, sha256=digest(path), executable=bool(info.mode & 0o111))
            else:
                raise ValueError(f"Unsupported runner entry: {relative}")
            offset = stream.tell()
            with gzip.GzipFile(filename="", mode="wb", fileobj=stream, mtime=0, compresslevel=3) as member:
                member.write(info.tobuf(format=tarfile.PAX_FORMAT))
                if info.isfile():
                    with path.open("rb") as source:
                        shutil.copyfileobj(source, member)
                    member.write(b"\0" * (-info.size % 512))
            if info.isfile():
                entry.update(offset=offset, compressed_size=stream.tell() - offset)
            entries.append(entry)
        with gzip.GzipFile(filename="", mode="wb", fileobj=stream, mtime=0) as member:
            member.write(b"\0" * 1024)
    return entries


def check(root, target):
    """Import everything with a runner that was moved or installed, offline, and Boubou's scripts from this folder."""
    script = f"""import runpy, sys, {target["imports"]}
runner = runpy.run_path(sys.argv[1])
entries = [runpy.run_path(entry) for entry in sys.argv[2:]]
{target["check"]}
print({target["device"]})
"""
    subprocess.run([root / "bin/python3", "-I", "-B", "-c", script, *(HERE / name for name in target["entries"])],
                   cwd=root.parent, check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="a runner already here from the same sources is kept, not built again")
    parser.add_argument("--published", action="store_true",
                        help="name the archive's address on dl.runboubou.com, for a package without it")
    parser.add_argument("--check", action="store_true", help="OUTPUT is an installed runner: only import everything with it")
    parser.add_argument("--cpu", action="store_true", help="build the CPU runner, on x86-64 Linux only")
    args = parser.parse_args()
    target = TARGETS.get((platform.system(), platform.machine(), *["cpu"] * args.cpu))
    if target is None:
        parser.error("build on an Apple Silicon Mac or x86-64 Linux; --cpu only on Linux")
    output = args.output.resolve()
    if args.check:
        check(output, target)
        return
    output.mkdir(parents=True, exist_ok=True)
    # The metadata is written last and must describe a completed build.
    archive = output / "runner.tar.gz"
    metadata = output / "runtime.json"
    if archive.exists() or metadata.exists():
        manifest = json.loads(metadata.read_text())
        if (manifest["sources_sha256"], manifest["sha256"]) != (sources_digest(target), digest(archive)):
            parser.error("use a fresh output directory")
        metadata.write_text(json.dumps({**manifest, "url": address(manifest["sha256"], args.published)}, indent=2) + "\n")
        ship_app(output)
        print(f"Kept {archive} (sha256 {manifest['sha256']})")
        return
    with tempfile.TemporaryDirectory(dir=output) as tmp:
        stage = Path(tmp)
        cpython = stage / "cpython.tar.gz"
        download(target["python"], target["python_sha256"], cpython)
        with tarfile.open(cpython) as tar:
            tar.extractall(stage, filter="data")
        root = stage / "python"
        python = root / "bin/python3"
        # ChatTTS, EnCodec, SoX, jieba and unidic-lite publish only pure-Python sdists. The verified
        # interpreter's setuptools builds them.
        subprocess.run([python, "-I", "-B", "-m", "pip", "install", "--isolated", "--only-binary=:all:",
                        "--no-binary=chattts,encodec,sox,jieba,unidic-lite", "--no-build-isolation",
                        "--require-hashes", "--no-deps", "--no-compile", "-r", HERE / target["lock"]], check=True)
        subprocess.run([python, "-I", "-B", "-m", "pip", "check"], check=True)
        shutil.copy2(HERE / target["lock"], root)
        if "llama" in target:
            llama = stage / "llama.tar.gz"
            download(*target["llama"], llama)
            with tarfile.open(llama) as tar:
                tar.extractall(root, filter="data")
        provenance = target.get("data", bundle_data.install)(root)
        provenance.update(python_url=target["python"], python_sha256=target["python_sha256"],
                          wheel_lock_sha256=digest(root / target["lock"]))
        (root / "BUILD.json").write_text(json.dumps(provenance, indent=2) + "\n")
        for path in root.rglob("__pycache__"):
            shutil.rmtree(path)
        # Only the interpreter is executed. Generated entry scripts have build-time shebangs.
        removed = set()
        for path in (root / "bin").iterdir():
            if not (path.name == "python3" or path.name == "python3.11"):
                if path.is_file() or path.is_symlink():
                    path.unlink()
                    removed.add(path)
        forget_records(root, removed)
        moved = stage / "relocated runtime"
        root.rename(moved)
        check(moved, target)
        bundle = stage / "runner.tar.gz"
        entries = indexed_archive(moved, bundle)
        # Boubou checks the installed tree against this digest on every start, instead of re-reading the archive.
        sha256 = digest(bundle)
        result = {"url": address(sha256, args.published), "size": bundle.stat().st_size, "sha256": sha256,
                  "tree_sha256": tree_digest(moved), "sources_sha256": sources_digest(target),
                  "entries": entries, **target["host"]}
        bundle.rename(archive)
        metadata.write_text(json.dumps(result, indent=2) + "\n")
        ship_app(output)
        print(f"Built {archive} ({result['size']} bytes, sha256 {result['sha256']})")


if __name__ == "__main__":
    main()
