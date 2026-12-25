"""Verify the Windows T1 Qwen3.5-4B Q4_K_M model offline and print its path."""

import argparse
import stat
from pathlib import Path

from build_llama import verify_file
from parakeet import is_reparse_point

# Git LFS pointer at the same revision as the Linux lock in ../model-sources.json.
SOURCE = (
    "https://huggingface.co/unsloth/Qwen3.5-4B-GGUF/resolve/"
    "e87f176479d0855a907a41277aca2f8ee7a09523/Qwen3.5-4B-Q4_K_M.gguf"
)
SIZE = 2_740_937_888
SHA256 = "00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4"
NAME = "qwen.gguf"


def verify(directory):
    """Return the absolute model path only after checking the installed bytes."""
    root = Path(directory).absolute()
    info = root.lstat()
    if not stat.S_ISDIR(info.st_mode) or is_reparse_point(info):
        raise ValueError("Expected a Qwen model directory")
    if any(path.name != NAME for path in root.iterdir()):
        raise ValueError("Unexpected files in the Qwen model directory")
    model = root / NAME
    verify_file(model, SIZE, SHA256)
    return model


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="Directory containing the staged qwen.gguf")
    print(verify(parser.parse_args().directory))
