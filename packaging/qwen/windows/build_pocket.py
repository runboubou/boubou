"""Download the three public Pocket TTS files into a new Windows T1 directory."""

import argparse
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.request import urlopen

import pocket


def build(output):
    if os.path.lexists(output):
        raise FileExistsError(f"Pocket TTS output already exists: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output.parent, prefix=".pocket-") as work:
        stage = Path(work) / "tts"
        stage.mkdir()
        for name, (source, revision, size, _) in pocket.FILES.items():
            url = f"https://huggingface.co/{pocket.REPO}/resolve/{revision}/languages/{source}"
            with urlopen(url, timeout=120) as response, (stage / name).open("xb") as stream:
                remaining = size
                while chunk := response.read(min(remaining + 1, 1024**2)):
                    remaining -= len(chunk)
                    if remaining < 0:
                        raise ValueError(f"Oversized Pocket TTS file: {name}")
                    stream.write(chunk)
        pocket.verify(stage)
        stage.rename(output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="New directory for the voice, model and tokenizer")
    build(parser.parse_args().output)
