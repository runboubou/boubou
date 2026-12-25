"""Stage the pinned Silero JIT and Smart Turn CPU graph for Windows T1."""

import argparse
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.request import urlopen

import vad

# Same revisions as bundle_data.py and lock_models.py. No Hub code or caches.
URLS = {
    vad.SILERO: (
        "https://raw.githubusercontent.com/snakers4/silero-vad/"
        "066409f3d9db45a30d21dfcbf9147826ffdd7052/src/silero_vad/data/silero_vad.jit"
    ),
    vad.SMART_TURN: (
        "https://huggingface.co/pipecat-ai/smart-turn-v3/resolve/"
        "f766f81d3cfdf7737ac64aad813d91bbfd56bf93/smart-turn-v3.2-cpu.onnx"
    ),
}


def build(output):
    if os.path.lexists(output):
        raise FileExistsError(f"VAD output already exists: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output.parent, prefix=".vad-") as work:
        stage = Path(work) / "vad"
        stage.mkdir()
        for name, url in URLS.items():
            size, _ = vad.FILES[name]
            with urlopen(url, timeout=120) as response:
                (stage / name).write_bytes(response.read(size + 1))
        vad.verify(stage)
        stage.rename(output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="New directory for both speech detectors")
    build(parser.parse_args().output)
