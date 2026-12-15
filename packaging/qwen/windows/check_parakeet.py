"""Print the SHA-256 of a nonempty transcription without logging its text."""

import argparse
import hashlib
import os
from pathlib import Path
from queue import Queue
from tempfile import TemporaryDirectory
from threading import Event
from unittest.mock import patch

import parakeet


def reference(source, audio):
    import nano_parakeet
    from build_parakeet import verify_source

    # Keep the stock loader, including its temporary checkpoint, only for this comparison.
    with source.open("rb") as stream:
        verify_source(stream)
        with patch.object(nano_parakeet, "hf_hub_download", return_value=stream):
            return nano_parakeet.from_pretrained(device="cpu").transcribe(audio)


def installed(directory, audio):
    from speech_to_speech.STT.parakeet_tdt_handler import ParakeetTDTSTTHandler

    parakeet.install(directory)
    handler = ParakeetTDTSTTHandler(Event(), Queue(), Queue(), setup_kwargs={"device": "cpu"})
    return handler._process_nano_parakeet(audio)


def check(args):
    import soundfile
    import torch

    torch.set_num_threads(2)
    audio, rate = soundfile.read(args.sample, dtype="float32")
    if rate != 16000 or audio.ndim != 1 or not len(audio):
        raise ValueError("Supply a nonempty 16 kHz mono sample")
    text = reference(args.reference, audio) if args.reference else installed(args.bundle, audio)
    if not text.strip():
        raise ValueError("Parakeet returned an empty transcription")
    print(hashlib.sha256(text.encode("utf-8")).hexdigest())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--reference", type=Path, help="Pinned NeMo file for the stock loader")
    mode.add_argument("--bundle", type=Path, help="Converted Windows model directory")
    parser.add_argument("sample", type=Path, help="Synthetic 16 kHz mono WAV")
    args = parser.parse_args()
    with TemporaryDirectory() as cache, patch("socket.socket.connect", side_effect=AssertionError("Network access")):
        os.environ.update(HF_HOME=cache, HF_HUB_CACHE=cache, HF_HUB_OFFLINE="1", TORCH_HOME=cache)
        check(args)
