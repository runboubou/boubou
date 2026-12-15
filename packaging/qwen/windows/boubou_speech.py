"""Prepare the private Windows speech pipeline before importing its backends."""

import hashlib
import os
import stat
import sys
import tempfile
from functools import cache
from pathlib import Path

from parakeet import is_reparse_point

# SHA-256 over the sorted relative names and binary file digests in each pinned zip.
DATA = {
    "tokenizers/punkt_tab": "c8826dbc8b867cb5d9482ebf7adb19a9fb1de4f206056eb936be31c2c974bcf8",
    "taggers/averaged_perceptron_tagger_eng": "23ec4dc45dceb41b05388544caa693adfcec99aa1f4f123fd056b7c7b93048ec",
}


def check_data(root):
    for name, expected in DATA.items():
        directory = root / name
        for path in (root, directory.parent, directory):
            info = path.lstat()
            if not stat.S_ISDIR(info.st_mode) or is_reparse_point(info):
                raise ValueError(f"Invalid NLTK directory: {name}")
        digest = hashlib.sha256()
        for path in sorted(directory.rglob("*"), key=Path.as_posix):
            info = path.lstat()
            if is_reparse_point(info) or not (stat.S_ISDIR(info.st_mode) or stat.S_ISREG(info.st_mode)):
                raise ValueError(f"Invalid NLTK file: {name}")
            if stat.S_ISREG(info.st_mode):
                digest.update(path.relative_to(directory).as_posix().encode())
                with path.open("rb") as stream:
                    digest.update(hashlib.file_digest(stream, "sha256").digest())
        if digest.hexdigest() != expected:
            raise ValueError(f"NLTK SHA-256 mismatch: {name}")


@cache
def _compiler_cache():
    return tempfile.TemporaryDirectory(prefix="boubou-torch-", ignore_cleanup_errors=True)


def _missing(name):
    raise LookupError(f"Missing bundled NLTK data: {name}")


def prepare():
    data = Path(sys.executable).parent / "nltk_data"
    check_data(data)
    os.environ.update(NLTK_DATA=str(data), HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1",
                      TORCHINDUCTOR_CACHE_DIR=_compiler_cache().name)
    import nltk

    # NLTK_DATA alone still searches system and user directories.
    nltk.data.path[:] = [str(data)]
    nltk.download = _missing
    from speech_to_speech import s2s_pipeline

    # 1.1.0 redirects the compiler cache into site-packages on import.
    os.environ["TORCHINDUCTOR_CACHE_DIR"] = _compiler_cache().name
    return s2s_pipeline
