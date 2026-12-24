"""Verified Pocket TTS 4.0.1 files for Windows T1."""

import hashlib
import os
import stat
from functools import wraps
from inspect import unwrap
from pathlib import Path

from parakeet import is_reparse_point

REPO = "kyutai/pocket-tts-without-voice-cloning"
LANGUAGE = "english_2026-10"
REVISION = "a7056f505a4a8ca72d8b5fb1440071d6f1a35739"
# Source below languages/, revision, bytes and SHA-256. October uses September's tokenizer.
FILES = {
    "model.safetensors": (
        f"{LANGUAGE}/model.safetensors", REVISION, 219029196,
        "4c56cbd171c63e8a26ea61f5d48b8a0cd8f3c51f4652c0ab9a19bfcced8c931d",
    ),
    "alba.safetensors": (
        f"{LANGUAGE}/embeddings/alba.safetensors", REVISION, 6244152,
        "5850f417028fb2bf6de31e5e395e56ee7a21ac0e52ef31aebd4a6a2847d72e9c",
    ),
    "tokenizer.json": (
        "english_2026-09/tokenizer.json", "00eac05ed3d16bdc3f6b5d598874019c34a89214", 245020,
        "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687",
    ),
}


def _info(path):
    try:
        return path.lstat()
    except FileNotFoundError:
        raise FileNotFoundError(f"Missing Pocket TTS input: {path.name}") from None


def verify(directory):
    directory = Path(directory).absolute()
    info = _info(directory)
    if not stat.S_ISDIR(info.st_mode) or is_reparse_point(info):
        raise ValueError("Expected a Pocket TTS directory")
    for name, (_, _, size, digest) in FILES.items():
        path = directory / name
        info = _info(path)
        if not stat.S_ISREG(info.st_mode) or is_reparse_point(info):
            raise ValueError(f"Expected a regular Pocket TTS file: {name}")
        if info.st_size != size:
            raise ValueError(f"Pocket TTS size mismatch: {name}")
        with path.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != digest:
                raise ValueError(f"Pocket TTS SHA-256 mismatch: {name}")
    return directory


def install(directory):
    """Bind the pinned handler to the files verified before pipeline import."""
    from pocket_tts.models import tts_model
    from pocket_tts.modules import text_conditioner
    from speech_to_speech.TTS.pocket_tts_handler import PocketTTSHandler

    os.environ.pop("POCKET_TTS_SAVE_WEIGHTS", None)  # Otherwise Pocket can write into the working directory.
    paths = {
        f"hf://{REPO}/languages/{source}@{revision}": directory / name
        for name, (source, revision, _, _) in FILES.items()
    }

    def local_file(uri):
        # Reject the gated weights locally. Pocket then sets has_voice_cloning=False
        # and requests the public weights, even when a user has cached both.
        if uri not in paths:
            raise ValueError("Unexpected Pocket TTS resource")
        return paths[uri]

    setup = unwrap(PocketTTSHandler.setup)  # Rebinding the files must not stack setup wrappers.

    @wraps(setup)
    def local_setup(self, should_listen, device="cpu", voice="alba", language=LANGUAGE, **kwargs):
        # The pinned handler can bypass Pocket's resolver for other models and audio prompts.
        if (device != "cpu" or voice != "alba" or language not in ("english", LANGUAGE)
                or kwargs.get("model_name") is not None):
            raise ValueError("Windows T1 requires English Pocket TTS with alba on CPU")
        setup(self, should_listen, device=device, voice=voice, language=LANGUAGE, **kwargs)

    tts_model.download_if_necessary = text_conditioner.download_if_necessary = local_file
    PocketTTSHandler.setup = local_setup
