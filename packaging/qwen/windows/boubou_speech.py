"""Prepare the private Windows speech pipeline before importing its backends."""

import hashlib
import logging
import os
import stat
import sys
import sysconfig
import tempfile
from functools import cache
from pathlib import Path

import pocket
import vad
from parakeet import is_reparse_point

# Visual Studio 2026 x64 release DLLs, 14.52.37029.0.
REDIST = {
    "msvcp140.dll": "59d325227321d52b9a523ea401ce6787a5d59f78229a0ff3a6f124e5d3445685",
    "msvcp140_1.dll": "1c6522f4d005539109aa040f063659704bfda94a224142f50942573cfbcf7ec9",
    "vcomp140.dll": "294397f642d824a97de354aa625f993a97f34d729eca1bde56d5a897ae574888",
    "vcruntime140.dll": "eb1ee979bf02324712346e5bdbfc59c785388bc50d18cc2688aae4b0734915a0",
    "vcruntime140_1.dll": "a14b4a42a2c6df04d6d53a8340816023d953406f7f3d94996c7cab30c414ff63",
}

# SHA-256 over the sorted relative names and binary file digests in each pinned zip.
DATA = {
    "tokenizers/punkt_tab": "c8826dbc8b867cb5d9482ebf7adb19a9fb1de4f206056eb936be31c2c974bcf8",
    "taggers/averaged_perceptron_tagger_eng": "23ec4dc45dceb41b05388544caa693adfcec99aa1f4f123fd056b7c7b93048ec",
}


def check_redist(root):
    for name, expected in REDIST.items():
        path = root / name
        info = path.lstat()
        if not stat.S_ISREG(info.st_mode) or is_reparse_point(info):
            raise ValueError(f"Invalid Visual C++ library: {name}")
        with path.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
                raise ValueError(f"Visual C++ SHA-256 mismatch: {name}")


def check_data(root):
    for name, expected in DATA.items():
        directory = root / name
        for path in (root, directory.parent, directory):
            info = path.lstat()
            if not stat.S_ISDIR(info.st_mode) or is_reparse_point(info):
                raise ValueError(f"Invalid NLTK directory: {name}")
        # Python 3.11's rglob can descend into Windows junctions. Check each directory first.
        folders, files = [directory], []
        while folders:
            for path in folders.pop().iterdir():
                info = path.lstat()
                if is_reparse_point(info) or not (stat.S_ISDIR(info.st_mode) or stat.S_ISREG(info.st_mode)):
                    raise ValueError(f"Invalid NLTK file: {name}")
                if stat.S_ISDIR(info.st_mode):
                    folders.append(path)
                else:
                    files.append(path)
        digest = hashlib.sha256()
        for path in sorted(files, key=Path.as_posix):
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


def prepare(*, pocket_dir=None, vad_dir=None):
    if pocket_dir is not None:
        pocket_dir = pocket.verify(pocket_dir)
    if vad_dir is not None:
        silero, graph = vad.verify(vad_dir)
    root = Path(sys.executable).parent
    data = root / "nltk_data"
    check_data(data)
    check_redist(root)
    # Even under -I, CPU torch adds user Python and NVIDIA tools directories to the DLL search path.
    os.environ.update(PYTHONUSERBASE=str(root), NVTOOLSEXT_PATH=str(root))
    sysconfig.get_config_vars()["userbase"] = str(root)  # May already be cached.
    os.environ.update(NLTK_DATA=str(data), HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1",
                      TORCHINDUCTOR_CACHE_DIR=_compiler_cache().name)
    # The SDK reads OPENAI_LOG at import. A debug root logger can also
    # expose model inputs and private HTTP details through inherited levels.
    os.environ.pop("OPENAI_LOG", None)
    for name in ("openai", "httpx", "httpcore"):
        logging.getLogger(name).setLevel(logging.WARNING)
    import nltk

    # NLTK_DATA alone still searches system and user directories.
    nltk.data.path[:] = [str(data)]
    nltk.download = _missing
    from speech_to_speech import s2s_pipeline

    # 1.1.0 redirects the compiler cache into site-packages on import.
    os.environ["TORCHINDUCTOR_CACHE_DIR"] = _compiler_cache().name
    if pocket_dir is not None:
        pocket.install(pocket_dir)
    if vad_dir is not None:
        vad.install(silero, graph)
    return s2s_pipeline
