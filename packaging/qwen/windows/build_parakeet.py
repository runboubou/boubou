"""Convert the pinned NeMo file into a new Windows T1 model directory."""

import argparse
import hashlib
import json
import tarfile
from pathlib import Path
from tempfile import TemporaryDirectory

import parakeet


def verify_source(stream):
    if hashlib.file_digest(stream, "sha256").hexdigest() != parakeet.SOURCE_SHA256:
        raise ValueError("Parakeet source SHA-256 mismatch")
    stream.seek(0)


def convert(stream, directory):
    import torch
    from nano_parakeet._loader import get_bundled_tokenizer_proto, remap_state_dict
    from safetensors.torch import save_file

    # This NeMo tar member is already a seekable PyTorch checkpoint.
    with tarfile.open(fileobj=stream, mode="r:") as archive:
        with archive.extractfile("./model_weights.ckpt") as checkpoint:
            state = torch.load(checkpoint, map_location="cpu", weights_only=True)
    model = parakeet.bind_weights(remap_state_dict(state))
    save_file(model.state_dict(), directory / "model.safetensors")
    (directory / "tokenizer.model").write_bytes(get_bundled_tokenizer_proto())


def build(source, output):
    if output.exists():
        raise FileExistsError(f"Parakeet output already exists: {output}")
    with source.open("rb") as stream:
        verify_source(stream)
        output.parent.mkdir(parents=True, exist_ok=True)
        with TemporaryDirectory(dir=output.parent, prefix=".parakeet-") as work:
            directory = Path(work) / "model"
            directory.mkdir()
            convert(stream, directory)
            data = json.dumps(parakeet.manifest(directory), indent=2) + "\n"
            (directory / "manifest.json").write_text(data, encoding="utf-8", newline="\n")
            directory.rename(output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="Local parakeet-tdt-0.6b-v3.nemo")
    parser.add_argument("output", type=Path, help="New directory for the converted files")
    args = parser.parse_args()
    build(args.source, args.output)
