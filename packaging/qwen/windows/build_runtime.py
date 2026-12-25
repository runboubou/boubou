"""Stage the private Windows x64 Python and CPU speech packages in a new directory."""

import argparse
import hashlib
import shutil
import stat
import subprocess
import sys
import tarfile
import zipfile
from contextlib import ExitStack
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.request import urlopen

from boubou_speech import REDIST, check_data, check_redist
from parakeet import is_reparse_point

HERE = Path(__file__).resolve().parent
PYTHON = (
    "https://github.com/astral-sh/python-build-standalone/releases/download/20261026/"
    "cpython-3.11.18%2B20261026-x86_64-pc-windows-msvc-install_only_stripped.tar.gz"
)
PYTHON_SHA256 = "67215a7bf1643e33d01b17ee3f1e91a8b0b39163746855ee02594bf0608f68b4"
# Visual Studio 18.13.1 catalog, Microsoft.VC.14.52.CRT.Redist.X64.base 14.52.37029.
REDIST_SHA256 = "40d09d7e3ee369b84c7fb47cb76e773c54f2614e24d72fbcbf38a3821f67f86b"
REDIST_URL = (
    "https://download.visualstudio.microsoft.com/download/pr/aad09a18-fd5d-45d3-91e5-9fc87e932d9f/"
    f"{REDIST_SHA256}/Microsoft.VC.14.52.CRT.Redist.X64.base.vsix"
)
REDIST_DIR = "Contents/VC/Redist/MSVC/14.52.37025/x64/Microsoft.VC145"
NLTK = "https://raw.githubusercontent.com/nltk/nltk_data/550b6625bcef1f2abff2ff770a5a0d272c9c6b2a/packages/"
ARCHIVES = {
    "tokenizers/punkt_tab": "e57f64187974277726a3417ca6f181ec5403676c717672eef6a748a7b20e0106",
    "taggers/averaged_perceptron_tagger_eng": "6025f530624335c67d6547d44757b357b4e79bae030a0383e9887a92c1718f0b",
}
# Whole import packages only. Some pure wheels still open files relative to __file__.
ZIP_PACKAGES = {
    "accelerate", "anyio", "einops", "fastapi", "filelock", "h11", "httpcore", "httpcore2", "httpx",
    "httpx2", "idna", "mpmath", "narwhals", "openai", "packaging", "pydantic", "pygments", "rich", "starlette",
    "tzdata", "uvicorn",
}
# PyTorch's C++ headers are for compiling extensions. These also hold licenses or
# copyright lines for code in its DLLs that its LICENSE and NOTICE files omit.
HEADERS = "torch/include/"
NOTICE_HEADERS = {
    "torch/include/ATen/core/MT19937RNGEngine.h", "torch/include/ATen/native/Distributions.h",
    "torch/include/ATen/native/Math.h", "torch/include/c10/util/BFloat16-math.h",
    "torch/include/libittnotify.h",
}
# Programs and libraries for x86 and ARM64. An x64 Windows PC never loads them, so do not ship and sign them.
OTHER_CPUS = {
    *(f"_sounddevice_data/portaudio-binaries/libportaudio{cpu}{asio}.dll"
      for cpu in ("32bit", "arm64") for asio in ("", "-asio")),
    *(f"setuptools/{kind}{cpu}.exe" for kind in ("cli", "gui") for cpu in ("", "-32", "-arm64")),
}
# sounddevice loads this build of PortAudio only if SD_ENABLE_ASIO is set. BouBou never sets it.
# The file holds code of Steinberg's ASIO SDK, and the wheel has no license text for that.
ASIO = "_sounddevice_data/portaudio-binaries/libportaudio64bit-asio.dll"
DEPS_SHA256 = "870dbf6e122be75a9cf84acc83569c1a1cf7c893b7182600ba73625f68ffe850"


def download(url, expected, path):
    with urlopen(url, timeout=120) as response, path.open("wb") as stream:
        shutil.copyfileobj(response, stream)
    with path.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
            raise ValueError(f"SHA-256 mismatch: {url}")


def stage_crt(root):
    package = root.parent / "redist.vsix"
    download(REDIST_URL, REDIST_SHA256, package)
    with zipfile.ZipFile(package) as archive:
        # Replace Python's older vcruntime pair. Only read the five release DLLs.
        for name in REDIST:
            folder = "OpenMP" if name == "vcomp140.dll" else "CRT"
            (root / name).write_bytes(archive.read(f"{REDIST_DIR}.{folder}/{name}"))


def check_dependencies(root):
    path = root / "deps.zip"
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or is_reparse_point(info):
        raise ValueError("Expected a regular file: deps.zip")
    with path.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != DEPS_SHA256:
            raise ValueError("SHA-256 mismatch: deps.zip")


def unpack_wheels(wheels, site, deps):
    # The lock already includes Windows dependencies. pip would evaluate markers on the build host.
    subprocess.run([
        sys.executable, "-I", "-m", "pip", "--isolated", "--disable-pip-version-check", "download",
        "--platform", "win_amd64", "--python-version", "3.11", "--implementation", "cp", "--abi", "cp311",
        "--only-binary=:all:", "--require-hashes", "--no-deps", "-r", HERE / "requirements.lock", "-d", wheels,
    ], check=True)
    for wheel in sorted(wheels.iterdir(), key=lambda path: path.name):
        if wheel.suffix != ".whl":
            raise ValueError(f"Expected a Windows wheel: {wheel.name}")
        with zipfile.ZipFile(wheel) as archive:
            # These wheels store all imports at the root. Skip numba's script, SymPy's
            # man page and ONNX Runtime's example models. No console scripts are needed.
            for name in sorted(archive.namelist()):
                if ".data/" in name or name.endswith(("/", ".pyc", ".onnx")) or name in OTHER_CPUS or name == ASIO:
                    continue
                if name.startswith(HEADERS) and name not in NOTICE_HEADERS:
                    continue
                if name.partition("/")[0] in ZIP_PACKAGES:
                    # ZipInfo fixes the timestamp and stores bytes without a host-specific compressor.
                    entry = zipfile.ZipInfo(name)
                    entry.create_system = 3  # Same ZIP header on Windows and Linux.
                    deps.writestr(entry, archive.read(name))
                elif "/tests/" not in name:  # Only the packages' own test tools import these.
                    archive.extract(name, site)

    # scikit-learn preloads its own older DLLs by absolute path, even with an app-local CRT.
    init = site / "sklearn/_distributor_init.py"
    source = init.read_bytes()
    old = b'    libs_path = op.join(op.dirname(__file__), ".libs")'
    if source.count(old) != 1:
        raise ValueError("Unexpected scikit-learn DLL loader")
    init.write_bytes(source.replace(old, b"    import sys\r\n    libs_path = op.dirname(sys.executable)"))
    for name in ("msvcp140.dll", "vcomp140.dll"):
        (init.parent / ".libs" / name).unlink()


def stage_scripts(site):
    for script in (
        "boubou_runner.py", "boubou_realtime.py", "boubou_responses.py", "boubou_speech.py",
        "parakeet.py", "pocket.py", "vad.py",
        "launch_llama.py", "cuda_device.py", "qwen.py", "build_llama.py", "build_runtime.py",
    ):
        shutil.copyfile(HERE / script, site / script)
    shutil.copyfile(HERE.parent / "voice.py", site / "boubou_voice.py")
    shutil.copyfile(HERE.parent / "pocket_speech.py", site / "boubou_pocket_api.py")
    for name in ("boubou_actions.py", "boubou_decision.py"):
        shutil.copyfile(HERE.parent / name, site / name)


def build(output, test_model=None, downloads=None):
    if output.exists():
        raise FileExistsError(f"Runtime output already exists: {output}")
    if downloads is not None:
        downloads.mkdir()
    if test_model is not None:
        # mkdir can create a parent that resolve() drops at a later "..".
        for path, other in ((output, test_model), (test_model, output)):
            target = other.resolve()
            if any(part.resolve().is_relative_to(target) for part in (path, *path.parents)):
                raise ValueError("The test model and runtime paths must not overlap")
        if test_model.exists():
            raise FileExistsError(f"Test model already exists: {test_model}")
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output.parent, prefix=".runtime-") as work, ExitStack() as cleanup:
        stage = Path(work)
        python = stage / "python.tar.gz"
        download(PYTHON, PYTHON_SHA256, python)
        with tarfile.open(python) as archive:
            skip = ("python/Lib/site-packages/", "python/Lib/ensurepip/", "python/Scripts/")
            members = (m for m in archive if m.isfile() and not m.name.startswith(skip))
            archive.extractall(stage, members, filter="data")
        root = stage / "python"
        site = root / "Lib/site-packages"
        with zipfile.ZipFile(root / "deps.zip", "x") as deps:
            unpack_wheels(stage / "wheels", site, deps)
        check_dependencies(root)
        stage_crt(root)
        # Ignore PYTHONPATH, the registry, user packages and executable .pth files.
        (root / "python311._pth").write_bytes(b"Lib\nDLLs\ndeps.zip\nLib\\site-packages\n")
        stage_scripts(site)
        data = root / "nltk_data"
        for name, digest in ARCHIVES.items():
            package = stage / f"{Path(name).name}.zip"
            download(NLTK + name + ".zip", digest, package)
            with zipfile.ZipFile(package) as archive:
                archive.extractall(data / Path(name).parent)
        check_data(data)
        check_redist(root)
        if test_model is not None:
            wheel, = (stage / "wheels").glob("onnxruntime-*.whl")
            with zipfile.ZipFile(wheel) as archive:
                model = archive.read("onnxruntime/datasets/mul_1.onnx")
            with test_model.open("xb") as stream:
                cleanup.callback(test_model.unlink, missing_ok=True)
                stream.write(model)
        if downloads is not None:
            # The layout that build_inventory.py reads.
            (stage / "wheels").rename(downloads / "wheels")
            sources = downloads / "sources"
            sources.mkdir()
            for path in (python, stage / "redist.vsix", *(stage / f"{Path(name).name}.zip" for name in ARCHIVES)):
                path.rename(sources / path.name)
        root.rename(output)
        cleanup.pop_all()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="New directory for the private Python")
    parser.add_argument("--test-model", type=Path, help="Save the ONNX wheel's test graph to a new file outside Python")
    parser.add_argument("--downloads", type=Path,
                        help="Keep the wheels and archives in this new directory, for build_inventory.py")
    args = parser.parse_args()
    build(args.output, args.test_model, args.downloads)
