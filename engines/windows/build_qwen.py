"""Stage the pinned Windows T1 Qwen3.5-4B GGUF in a new directory."""

import argparse
import os
import stat
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

import qwen
from parakeet import is_reparse_point


def require_new(output):
    try:
        output.lstat()
    except FileNotFoundError:
        return
    raise FileExistsError(f"Output already exists: {output}")


def publish(stage, output):
    if sys.platform != "linux":
        stage.rename(output)
        return

    # Unlike Windows, Linux rename can replace an empty directory that
    # appeared after the last check. Ask the kernel to refuse replacements.
    import ctypes

    renameat2 = ctypes.CDLL(None, use_errno=True).renameat2
    at_fdcwd, rename_noreplace = -100, 1
    if renameat2(at_fdcwd, os.fsencode(stage), at_fdcwd, os.fsencode(output), rename_noreplace):
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error), output)


def new_output(output):
    if ".." in output.parts:
        # Check each name before following it. Even absent/../model/tmp/..
        # can hide a dangling link at model from a direct lstat.
        for ancestor in reversed(output.parents):
            parent = ancestor.parent.resolve() / ancestor.name
            if os.path.lexists(parent) and not parent.is_dir():
                raise FileExistsError(f"Expected a directory: {parent}")
        # Resolve links before .. and avoid creating model/../model as its own parent.
        parent = output.parent.resolve()
        output = parent.parent if output.name == ".." else parent / output.name
    require_new(output)
    return output


def build(source, output):
    output = new_output(output)
    info = source.lstat()
    if not stat.S_ISREG(info.st_mode) or is_reparse_point(info):
        raise ValueError(f"Expected a regular file: {source.name}")
    if info.st_size != qwen.SIZE:
        raise ValueError(f"Size mismatch: {source.name}")

    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output.parent, prefix=".qwen-") as work:
        stage = Path(work) / "model"
        stage.mkdir()
        with source.open("rb") as stream, (stage / qwen.NAME).open("xb") as target:
            remaining = qwen.SIZE
            while chunk := stream.read(min(remaining + 1, 1024**2)):
                remaining -= len(chunk)
                if remaining < 0:
                    raise ValueError(f"Oversized GGUF: {source.name}")
                target.write(chunk)
        qwen.verify(stage)
        require_new(output)
        publish(stage, output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help=f"Local copy of {qwen.SOURCE}")
    parser.add_argument("output", type=Path, help="New directory for qwen.gguf")
    args = parser.parse_args()
    build(args.source, args.output)
