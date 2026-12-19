"""Build a private Windows speech-only runner archive and its range index."""

import argparse
from pathlib import Path
from tempfile import TemporaryDirectory

import build_archive
import build_pocket
import build_qwen
import build_runtime


def build(output):
    output = build_qwen.new_output(output)
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output.parent, prefix=".speech-") as work:
        pair = Path(work) / "pair"
        with TemporaryDirectory(dir=work) as runner:
            root = Path(runner)
            build_runtime.build(root / "py")
            build_pocket.build(root / "tts")
            build_archive.write_archive(root, pair, profile="speech")
        build_qwen.require_new(output)
        build_qwen.publish(pair, output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="New directory for runner.tar.gz and index.json")
    build(parser.parse_args().output)
