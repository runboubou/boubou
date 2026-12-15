"""Verified Silero and Smart Turn v3.2 CPU inputs for Windows T1."""

import hashlib
import io
import os
import stat
from functools import wraps
from inspect import signature, unwrap
from pathlib import Path
from types import FunctionType, SimpleNamespace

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


def install(silero, graph):
    """Bind only VADHandler.setup from speech-to-speech 1.1.0 to the verified inputs."""
    # 1DS checks the environment on import. Windows TraceLogging needs the API.
    os.environ["ORT_DISABLE_TELEMETRY"] = "1"
    import onnxruntime
    import torch
    from speech_to_speech.VAD.vad_handler import VADHandler

    onnxruntime.disable_telemetry_events()

    def load(repo, model, *, trust_repo, skip_validation):
        if (repo, model, trust_repo, skip_validation) != ("snakers4/silero-vad:master", "silero_vad", True, True):
            raise ValueError("Unexpected Silero model")
        # Torch 2.11 on Windows cannot open all Unicode paths. Each iterator needs its own state.
        return torch.jit.load(io.BytesIO(silero), map_location="cpu").eval(), None

    # In 1.1.0 setup uses torch only for this Hub call. Give that method a private
    # binding, leaving torch.hub and the handler's streaming methods untouched.
    setup = unwrap(VADHandler.setup)
    parameters = signature(setup)
    local_torch = SimpleNamespace(hub=SimpleNamespace(load=load))
    local = FunctionType(setup.__code__, {**setup.__globals__, "torch": local_torch})

    @wraps(setup)
    def local_setup(*args, **kwargs):
        bound = parameters.bind(*args, **kwargs)
        bound.apply_defaults()
        options = bound.arguments
        if options["vad"] != "silero" or not options["smart_turn"]:
            raise ValueError("Windows T1 requires Silero and Smart Turn")
        path = options["smart_turn_model_path"]
        if path is not None and Path(path).absolute() != graph:
            raise ValueError("Expected the bundled Smart Turn CPU graph")
        # Smart Turn reopens the graph by path, possibly long after prepare().
        verify(graph.parent)
        options["smart_turn_model_path"] = str(graph)
        local(**options)

    VADHandler.setup = local_setup
