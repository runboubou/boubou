"""Pack the Windows T1 runner and its file range index."""

import gzip
import hashlib
import json
import re
import stat
import tarfile
from pathlib import PureWindowsPath

from parakeet import is_reparse_point

COMPONENTS = {"py", "llm", "model", "stt", "tts", "vad"}


def staged_files(root):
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
            if directory == root and name not in COMPONENTS:
                raise ValueError(f"Unexpected component: {name}")
            # Only the pinned filenames' alphabet. Exclude short-name aliases (~) and streams (:).
            if (not re.fullmatch(r"[a-zA-Z0-9_+.() -]{1,255}", name)
                    or name.endswith((" ", ".")) or PureWindowsPath(name).is_reserved()
                    or name.lower() in seen):
                raise ValueError(f"Unsafe Windows path: {relative}")
            seen.add(name.lower())
            info = path.lstat()
            if is_reparse_point(info):
                raise ValueError(f"Reparse point: {relative}")
            if stat.S_ISDIR(info.st_mode):
                folders.append(path)
            elif directory != root and stat.S_ISREG(info.st_mode) and info.st_nlink == 1:
                files.append((relative, info.st_size))
            else:
                raise ValueError(f"Unexpected runner entry: {relative}")
    if {name.partition("/")[0] for name, _ in files} != COMPONENTS:
        raise ValueError("Missing or empty T1 component")
    return sorted(files)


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


def write_member(stream, archive, root, name, size, last):
    offset = stream.tell()
    encoded = MemberWriter(stream, archive)
    digest = hashlib.sha256()
    # TarInfo defaults to a regular file, mode 0644, empty owners and Unix time zero.
    info = tarfile.TarInfo(name)
    info.size = size
    with gzip.GzipFile(filename="", mode="wb", fileobj=encoded, compresslevel=3, mtime=0) as member:
        member.write(info.tobuf(format=tarfile.PAX_FORMAT))
        with (root / name).open("rb") as source:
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


def write_archive(root, output):
    """Write the pair to a new scratch directory beside the staged runner."""
    files = staged_files(root)
    output.mkdir()
    archive = hashlib.sha256()
    entries = []
    with (output / "runner.tar.gz").open("xb") as stream:
        for i, (name, size) in enumerate(files):
            entries.append(write_member(stream, archive, root, name, size, i == len(files) - 1))
        index = {
            "version": 1, "profile": "T1", "size": stream.tell(), "sha256": archive.hexdigest(),
            "installed_size": sum(size for _, size in files), "entries": entries,
        }
    with (output / "index.json").open("x", encoding="utf-8", newline="\n") as stream:
        json.dump(index, stream, indent=2)
        stream.write("\n")
