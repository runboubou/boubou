"""Stage the private Windows x64 Python and CPU speech packages in a new directory."""

import argparse
import hashlib
import shutil
import subprocess
import sys
import tarfile
import zipfile
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.request import urlopen

from boubou_speech import check_data

HERE = Path(__file__).resolve().parent
PYTHON = (
    "https://github.com/astral-sh/python-build-standalone/releases/download/20261026/"
    "cpython-3.11.18%2B20261026-x86_64-pc-windows-msvc-install_only_stripped.tar.gz"
)
PYTHON_SHA256 = "67215a7bf1643e33d01b17ee3f1e91a8b0b39163746855ee02594bf0608f68b4"
NLTK = "https://raw.githubusercontent.com/nltk/nltk_data/550b6625bcef1f2abff2ff770a5a0d272c9c6b2a/packages/"
ARCHIVES = {
    "tokenizers/punkt_tab": "e57f64187974277726a3417ca6f181ec5403676c717672eef6a748a7b20e0106",
    "taggers/averaged_perceptron_tagger_eng": "6025f530624335c67d6547d44757b357b4e79bae030a0383e9887a92c1718f0b",
}


def download(url, expected, path):
    with urlopen(url, timeout=120) as response, path.open("wb") as stream:
        shutil.copyfileobj(response, stream)
    with path.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
            raise ValueError(f"SHA-256 mismatch: {url}")


def unpack_wheels(wheels, site):
    # The lock already includes Windows dependencies. pip would evaluate markers on the build host.
    subprocess.run([
        sys.executable, "-I", "-m", "pip", "--isolated", "--disable-pip-version-check", "download",
        "--platform", "win_amd64", "--python-version", "3.11", "--implementation", "cp", "--abi", "cp311",
        "--only-binary=:all:", "--require-hashes", "--no-deps", "-r", HERE / "requirements.lock", "-d", wheels,
    ], check=True)
    for wheel in wheels.iterdir():
        if wheel.suffix != ".whl":
            raise ValueError(f"Expected a Windows wheel: {wheel.name}")
        with zipfile.ZipFile(wheel) as archive:
            # These wheels store all imports at the root. Skip numba's script, SymPy's
            # man page and ONNX Runtime's example models. No console scripts are needed.
            archive.extractall(site, (name for name in archive.namelist()
                                      if ".data/" not in name and not name.endswith((".pyc", ".onnx"))))


def build(output):
    if output.exists():
        raise FileExistsError(f"Runtime output already exists: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output.parent, prefix=".runtime-") as work:
        stage = Path(work)
        python = stage / "python.tar.gz"
        download(PYTHON, PYTHON_SHA256, python)
        with tarfile.open(python) as archive:
            skip = ("python/Lib/site-packages/", "python/Lib/ensurepip/", "python/Scripts/")
            members = (m for m in archive if m.isfile() and not m.name.startswith(skip))
            archive.extractall(stage, members, filter="data")
        root = stage / "python"
        site = root / "Lib/site-packages"
        unpack_wheels(stage / "wheels", site)
        # Ignore PYTHONPATH, the registry, user packages and executable .pth files.
        (root / "python311._pth").write_bytes(b"Lib\nDLLs\nLib\\site-packages\n")
        for script in ("boubou_speech.py", "parakeet.py"):
            shutil.copyfile(HERE / script, site / script)
        data = root / "nltk_data"
        for name, digest in ARCHIVES.items():
            package = stage / "nltk.zip"
            download(NLTK + name + ".zip", digest, package)
            with zipfile.ZipFile(package) as archive:
                archive.extractall(data / Path(name).parent)
        check_data(data)
        root.rename(output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="New directory for the private Python")
    build(parser.parse_args().output)
