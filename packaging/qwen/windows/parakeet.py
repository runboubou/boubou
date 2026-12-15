"""Parakeet TDT 0.6B v3 files for the Windows T1 runner."""

import hashlib
import stat

MODEL = "nvidia/parakeet-tdt-0.6b-v3"
REVISION = "541d1f99c6b0c3cd0b11a95167540bb8edefd82b"
SOURCE_SHA256 = "3cbdc85877e668ca7b82d0d56770eb1fac76691f55d6b97545e8d61ca588d10d"
SHA256 = {
    "tokenizer.model": "eacec2b0a77f336d4a2ca4a25a7047575d3c2b74de47e997f4c205126ed3135e",
    "model.safetensors": "684668f8bb85ccf7fb66f1cbb6c9a89af1db2bd874fe88423b990ac41a15fd89",
}


def regular_file(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode):
        raise ValueError(f"Expected a regular Parakeet file: {path.name}")
    return info


def manifest(directory):
    files = {}
    for name, expected in SHA256.items():
        path = directory / name
        size = regular_file(path).st_size
        with path.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        if digest != expected:
            raise ValueError(f"Parakeet SHA-256 mismatch: {name}")
        files[name] = {"size": size, "sha256": digest}
    return {"model": MODEL, "revision": REVISION, "source_sha256": SOURCE_SHA256, "files": files}


def bind_weights(state):
    """Validate the exact tensor layout without allocating another set of weights."""
    import nano_parakeet
    import torch

    with torch.device("meta"):
        model = nano_parakeet.ParakeetTDT()
    expected = model.state_dict()
    # PyTorch can fill in missing batch counters and assign=True preserves even a wrong dtype.
    if state.keys() != expected.keys():
        raise ValueError("Missing or unexpected Parakeet weights")
    for key, tensor in state.items():
        if tensor.shape != expected[key].shape or tensor.dtype != expected[key].dtype:
            raise ValueError(f"Incompatible Parakeet tensor: {key}")
    model.load_state_dict(state, strict=True, assign=True)
    return model
