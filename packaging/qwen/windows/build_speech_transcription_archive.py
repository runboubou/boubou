"""Build a private Windows speech and transcription runner archive and range index."""

import argparse
from pathlib import Path
from tempfile import TemporaryDirectory

import build_archive
import build_parakeet
import build_pocket
import build_qwen
import build_runtime


def build(source, output):
    output = build_qwen.new_output(output)
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output.parent, prefix=".speech-transcription-") as work:
        pair = Path(work) / "pair"
        with TemporaryDirectory(dir=work) as runner:
            root = Path(runner)
            build_runtime.build(root / "py")
            build_pocket.build(root / "tts")
            build_parakeet.build(source, root / "stt")
            build_archive.write_archive(root, pair, profile="speech-transcription")
        build_qwen.require_new(output)
        build_qwen.publish(pair, output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="Local parakeet-tdt-0.6b-v3.nemo")
    parser.add_argument("output", type=Path, help="New directory for runner.tar.gz and index.json")
    args = parser.parse_args()
    build(args.source, args.output)
