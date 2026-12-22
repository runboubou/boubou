"""Build the Windows T1 runner archive and its file range index."""

import argparse
import gzip
import hashlib
import json
import os
import re
import stat
import tarfile
from pathlib import Path
from tempfile import TemporaryDirectory

import build_llama
import build_parakeet
import build_pocket
import build_qwen
import build_runtime
import build_vad
from parakeet import is_reparse_point

COMPONENTS = {"py", "llm", "model", "stt", "tts", "vad"}
SPEECH_COMPONENTS = {"py", "tts"}
TRANSCRIPTION_COMPONENTS = {"py", "stt"}
SPEECH_TRANSCRIPTION_COMPONENTS = {"py", "stt", "tts"}
DEVICE = re.compile(r"CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9]")


def staged_files(root, components=COMPONENTS):
    """Check each directory before descending. Junctions can look like directories."""
    info = root.lstat()
    if not stat.S_ISDIR(info.st_mode) or is_reparse_point(info):
        raise ValueError("Expected a runner directory")
    folders, files = [root], []
    while folders:
        directory = folders.pop()
        seen = set()
        for path in directory.iterdir():
            name = path.name
            relative = path.relative_to(root).as_posix()
            if directory == root and name not in components:
                raise ValueError(f"Unexpected component: {name}")
            # The pinned alphabet excludes streams and short-name aliases. COM1  .md is still a device.
            key = name.upper()
            if (not re.fullmatch(r"[a-zA-Z0-9_+.() -]{1,255}", name)
                    or name.endswith((" ", ".")) or key in seen
                    or DEVICE.fullmatch(key.partition(".")[0].rstrip(" "))):
                raise ValueError(f"Unsafe Windows path: {relative}")
            seen.add(key)
            info = path.lstat()
            if is_reparse_point(info):
                raise ValueError(f"Reparse point: {relative}")
            if stat.S_ISDIR(info.st_mode):
                folders.append(path)
            elif directory != root and stat.S_ISREG(info.st_mode) and info.st_nlink == 1:
                files.append((relative, info))
            else:
                raise ValueError(f"Unexpected runner entry: {relative}")
    if {name.partition("/")[0] for name, _ in files} != components:
        label = ("T1" if components == COMPONENTS else
                 "speech" if components == SPEECH_COMPONENTS else
                 "transcription" if components == TRANSCRIPTION_COMPONENTS else "speech-transcription")
        raise ValueError(f"Missing or empty {label} component")
    return sorted(files)


def check_staged_file(name, original, current):
    if (not stat.S_ISREG(current.st_mode) or is_reparse_point(current) or current.st_nlink != 1
            or not os.path.samestat(original, current) or original.st_size != current.st_size
            or original.st_mtime_ns != current.st_mtime_ns):
        raise ValueError(f"Staged file changed while packing: {name}")


class MemberWriter:
    """Hash the complete gzip member and the archive as gzip writes them."""

    def __init__(self, stream, archive):
        self.stream = stream
        self.archive = archive
        self.digest = hashlib.sha256()

    def write(self, data):
        written = self.stream.write(data)
        if written != len(data):
            raise OSError("Short archive write")
        self.archive.update(data)
        self.digest.update(data)
        return written


def write_member(stream, archive, source, name, size, last, compresslevel=3):
    offset = stream.tell()
    encoded = MemberWriter(stream, archive)
    digest = hashlib.sha256()
    # TarInfo defaults to a regular file, mode 0644, empty owners and Unix time zero.
    info = tarfile.TarInfo(name)
    info.size = size
    with gzip.GzipFile(filename="", mode="wb", fileobj=encoded, compresslevel=compresslevel, mtime=0) as member:
        member.write(info.tobuf(format=tarfile.PAX_FORMAT))
        remaining = size
        while remaining and (chunk := source.read(min(remaining, 1024**2))):
            digest.update(chunk)
            member.write(chunk)
            remaining -= len(chunk)
        if remaining or source.read(1):
            raise ValueError(f"Size changed while packing: {name}")
        member.write(b"\0" * (-size % tarfile.BLOCKSIZE))
        if last:
            # Keep the tar terminator inside the final range so every byte is indexed.
            member.write(b"\0" * (2 * tarfile.BLOCKSIZE))
    return {
        "path": name, "size": size, "sha256": digest.hexdigest(),
        "offset": offset, "compressed_size": stream.tell() - offset,
        "compressed_sha256": encoded.digest.hexdigest(),
    }


def write_archive(root, output, *, profile="T1", compresslevel=3):
    """Write the pair to a new scratch directory beside the staged runner."""
    profiles = {"T1": COMPONENTS, "speech": SPEECH_COMPONENTS, "transcription": TRANSCRIPTION_COMPONENTS,
                "speech-transcription": SPEECH_TRANSCRIPTION_COMPONENTS}
    if profile not in profiles:
        raise ValueError("Unsupported runner profile")
    files = staged_files(root, profiles[profile])
    if profile in ("speech", "speech-transcription"):
        paths = {name for name, _ in files}
        if ("py/pythonw.exe" not in paths
                or {path for path in paths if path.startswith("tts/")}
                != {f"tts/{name}" for name in build_pocket.pocket.FILES}):
            raise ValueError("Expected the speech interpreter and three Pocket files")
    if profile in ("transcription", "speech-transcription"):
        paths = {name for name, _ in files}
        if ("py/pythonw.exe" not in paths
                or {path for path in paths if path.startswith("stt/")}
                != {"stt/manifest.json", "stt/model.safetensors", "stt/tokenizer.model"}):
            raise ValueError("Expected the transcription interpreter and three Parakeet files")
    output.mkdir()
    archive = hashlib.sha256()
    entries = []
    with (output / "runner.tar.gz").open("xb") as stream:
        for i, (name, info) in enumerate(files):
            path = root / name
            # Packing can take minutes. Check the path before opening it and the
            # actual file handle before and after streaming its contents.
            check_staged_file(name, info, path.lstat())
            with path.open("rb") as source:
                check_staged_file(name, info, os.fstat(source.fileno()))
                entries.append(write_member(stream, archive, source, name, info.st_size, i == len(files) - 1,
                                            compresslevel))
                check_staged_file(name, info, os.fstat(source.fileno()))
        index = {
            "version": 1, "profile": profile, "size": stream.tell(), "sha256": archive.hexdigest(),
            "installed_size": sum(info.st_size for _, info in files), "entries": entries,
        }
    with (output / "index.json").open("x", encoding="utf-8", newline="\n") as stream:
        json.dump(index, stream, indent=2)
        stream.write("\n")


def build(gguf, nemo, output):
    output = build_qwen.new_output(output)
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output.parent, prefix=".t1-") as work:
        pair = Path(work) / "pair"
        # Remove the large staged tree before committing the pair. If interrupted,
        # the outer cleanup gets another chance to finish the removal.
        with TemporaryDirectory(dir=work, prefix="") as runner:
            root = Path(runner)
            build_qwen.build(gguf, root / "model")
            build_parakeet.build(nemo, root / "stt")
            build_runtime.build(root / "py")
            build_llama.build(root / "llm")
            build_pocket.build(root / "tts")
            build_vad.build(root / "vad")
            write_archive(root, pair)
        build_qwen.require_new(output)
        build_qwen.publish(pair, output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gguf", type=Path, help="Local Qwen3.5-4B-Q4_K_M.gguf")
    parser.add_argument("nemo", type=Path, help="Local parakeet-tdt-0.6b-v3.nemo")
    parser.add_argument("output", type=Path, help="New directory for runner.tar.gz and index.json")
    args = parser.parse_args()
    build(args.gguf, args.nemo, args.output)
