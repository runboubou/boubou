"""Verified Silero and Smart Turn v3.2 CPU inputs for Windows T1."""

import hashlib
import stat
from pathlib import Path

from parakeet import is_reparse_point

SILERO = "silero.jit"
SMART_TURN = "smart-turn.onnx"
FILES = {
    SILERO: (2272526, "e1122837f4154c511485fe0b9c64455f7b929c96fbb8d79fbdb336383ebd3720"),
    SMART_TURN: (8679182, "2bb026316b14a660486a75b1733cd3fbab8c2fd0314dc9af7be49f8cca967e4f"),
}


def _read(path):
    size, digest = FILES[path.name]
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or is_reparse_point(info):
        raise ValueError(f"Expected a regular VAD file: {path.name}")
    if info.st_size != size:
        raise ValueError(f"VAD size mismatch: {path.name}")
    data = path.read_bytes()
    if hashlib.sha256(data).hexdigest() != digest:
        raise ValueError(f"VAD SHA-256 mismatch: {path.name}")
    return data


def verify(directory):
    directory = Path(directory).absolute()
    info = directory.lstat()
    if not stat.S_ISDIR(info.st_mode) or is_reparse_point(info):
        raise ValueError("Expected a VAD directory")
    graph = directory / SMART_TURN
    _read(graph)
    return _read(directory / SILERO), graph
