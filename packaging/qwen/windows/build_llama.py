"""Stage the llama.cpp b11960 Windows x64 CUDA 13.4 server in a new directory."""

import argparse
import hashlib
import os
import shutil
import stat
import zipfile
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.request import urlopen

from boubou_speech import REDIST
from build_runtime import REDIST_DIR, REDIST_SHA256, REDIST_URL
from parakeet import is_reparse_point

RELEASE = "https://github.com/ggml-org/llama.cpp/releases/download/b11960/"
LICENSE_URL = "https://raw.githubusercontent.com/ggml-org/llama.cpp/8642541b255bfb5dc39cd351a178be09013a55d6/LICENSE"

# b11960 chooses a CPU variant at startup. Omit RPC and unrelated tools.
SERVER = {
    "llama-server.exe": (9216, "81f65c6681d66099e5d48757aa2c050ba958dc43816e584f0bb4181eb7c910d8"),
    "llama-server-impl.dll": (10076672, "0b329dcfdece6a43f34d0554dec5ca0cc2efe6ee23d5aabd8141c51487668564"),
    "llama-common.dll": (8337920, "34370fd48c31112b2ebe4e7bb234747c1a9b39325a29e61302659c525a6049d9"),
    "llama.dll": (3695616, "af13ed8cb1454a80689dbd390310995b6c4b23333e096152453fe6d0fef17356"),
    "mtmd.dll": (2142720, "e82d563ae9dad225a3d15d0f189e046909713e26759ae9a046f89430bc845bd3"),
    "ggml.dll": (78848, "d2e63157b90c0fd15f010fb2952d032d9f3296b8406b78ff0950211cc144705b"),
    "ggml-base.dll": (805888, "200cd9b6f0a7934c2e1c85e55289d5498332713321b03e83eb2ae3da5eeb6137"),
    "ggml-cuda.dll": (154973184, "360f61809aee426aca61469beec077528d179511060478f58b6dffdb5f47c4fa"),
    "ggml-cpu-alderlake.dll": (1416704, "8ae4c14de9eeb5528e42cff69ed8485e6cd0e3f8601837add873a9d12199ca95"),
    "ggml-cpu-cannonlake.dll": (1612800, "779a9d0ede6215fba8a00fb680c1295dd62836f9d8a124437d48f9c086fc1f07"),
    "ggml-cpu-cascadelake.dll": (1585664, "71f6275d8aa7df86545975e02510e10280abfcc274ae419dee898746a5b2ce1b"),
    "ggml-cpu-cooperlake.dll": (1595392, "c0b3f9445cbd4490504c13d06e89b25bdbe9dea73784fc62c0c10ae7069de6cb"),
    "ggml-cpu-haswell.dll": (1422336, "0bc8209ebe520b43d8549db7d45ca87382df88c3a8b238f3dda42d96e2af178e"),
    "ggml-cpu-icelake.dll": (1592832, "81f86f655c82dfe330f9ee269b97a2b21352e5e876bd385d48bc61d9a6ca230b"),
    "ggml-cpu-ivybridge.dll": (1303552, "52f262a610ac189d0375472c66c46b7b366d618916ed67a2b119e69023c3f943"),
    "ggml-cpu-piledriver.dll": (1296384, "340c9dc4c5618fa4f89e6311c31f2f472d3277a87858c79b3c44890b0e92d1e7"),
    "ggml-cpu-sandybridge.dll": (1292800, "6251d2dc50745bad1d0f16ea95a4484ef5d8c7cb49b5a4a33af85d199c08be61"),
    "ggml-cpu-sapphirerapids.dll": (1872384, "cdfdc20cb7f953f87e61ab90e234c864df4e2c2615f5651bd83a4cf27fdc4e3d"),
    "ggml-cpu-skylakex.dll": (1606656, "da5c7c86df8409c08fb748ed5596eba65285ead7747581daa124a7fff2f65704"),
    "ggml-cpu-sse42.dll": (918016, "00efeb321bb728616cde5719bab06ea575679f7ca4967367faa70fd5ca1c8ba6"),
    "ggml-cpu-x64.dll": (910848, "af7233344eec5587d531b4e875ec5bf2b1aa62c2be57b657f69cca503f0db918"),
    "ggml-cpu-zen4.dll": (1602560, "4ebbee0eb0c5a4e9e3c3b437d7a2876ede8f1d3e00526dad33db50f39f46e831"),
    "libomp.dll": (768000, "a12116ba72d1d6820407cf30be23da04ce79d6bb8a71a5ee71759c5a1faa6f1c"),
    "LICENSE-LLVM-OpenMP": (19741, "fdad1758a9e1f9d5a81e18879b3406772115edc92c24bfa36b70c654f325e8e4"),
}
CUDA = {
    "cublas64_13.dll": (54942320, "1119dbca0a808e0c8850bb4221e330daf0b5ddb348d62d37b6ac533854723df9"),
    "cublasLt64_13.dll": (492752496, "0f5bc315fef706b5626248ebd74e8a48a9e82fa2f0cad38330f5f70984913107"),
    "cudart64_13.dll": (551024, "05bfafcb97bd53b0089568a96e1e5bd6921637bd0853ff7f5342bd31a6a16890"),
}
CRT = {
    "msvcp140.dll": (652136, REDIST["msvcp140.dll"]),
    "vcruntime140.dll": (176488, REDIST["vcruntime140.dll"]),
    "vcruntime140_1.dll": (50544, REDIST["vcruntime140_1.dll"]),
}
FILES = {
    **SERVER, **CUDA, **CRT,
    "LICENSE-llama.cpp": (1078, "94f29bbed6a22c35b992c5c6ebf0e7c92f13b836b90f36f461c9cf2f0f1d010d"),
}
# Source bytes, SHA-256, selected files and directory inside each archive.
ARCHIVES = {
    RELEASE + "llama-b11960-bin-win-cuda-13.4-x64.zip": (
        164986387, "31c75ea62b80f0816c855ea783ef68757bc2d48028edaa57d904e4982bddea4a", SERVER, "",
    ),
    RELEASE + "cudart-llama-bin-win-cuda-13.4-x64.zip": (
        423535356, "738f8c251ac22b70c3ae6f83a10cf222725df0395246a2cf58f32bdb85fbe668", CUDA, "",
    ),
    REDIST_URL: (3380682, REDIST_SHA256, CRT, f"{REDIST_DIR}.CRT/"),
}


def verify_file(path, size, digest):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or is_reparse_point(info):
        raise ValueError(f"Expected a regular file: {path.name}")
    if info.st_size != size:
        raise ValueError(f"Size mismatch: {path.name}")
    with path.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != digest:
            raise ValueError(f"SHA-256 mismatch: {path.name}")


def verify(directory):
    root = Path(directory).absolute()
    info = root.lstat()
    if not stat.S_ISDIR(info.st_mode) or is_reparse_point(info):
        raise ValueError("Expected a llama.cpp directory")
    # ggml searches for backends at startup. Reject extra files, too.
    extra = {path.name for path in root.iterdir()} - FILES.keys()
    if extra:
        raise ValueError(f"Unexpected llama.cpp files: {sorted(extra)}")
    for name, (size, digest) in FILES.items():
        verify_file(root / name, size, digest)
    return root


def download(url, path, size, digest):
    with urlopen(url, timeout=120) as response, path.open("xb") as stream:
        remaining = size
        while chunk := response.read(min(remaining + 1, 1024**2)):
            remaining -= len(chunk)
            if remaining < 0:
                raise ValueError(f"Oversized download: {path.name}")
            stream.write(chunk)
    verify_file(path, size, digest)


def build(output):
    # Creating the parents of llama/../llama would publish an empty directory.
    # Leave the final name untouched so lexists also catches dangling links.
    if ".." in output.parts:
        parent = output.parent.resolve()
        output = parent.parent if output.name == ".." else parent / output.name
    if os.path.lexists(output):
        raise FileExistsError(f"llama.cpp output already exists: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output.parent, prefix=".llama-") as work:
        stage = Path(work) / "llama"
        stage.mkdir()
        for url, (size, digest, files, prefix) in ARCHIVES.items():
            package = Path(work) / url.rsplit("/", 1)[1]
            download(url, package, size, digest)
            with zipfile.ZipFile(package) as archive:
                for name in files:
                    with archive.open(prefix + name) as source, (stage / name).open("xb") as target:
                        shutil.copyfileobj(source, target)
            package.unlink()
        download(LICENSE_URL, stage / "LICENSE-llama.cpp", *FILES["LICENSE-llama.cpp"])
        verify(stage)
        stage.rename(output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="New directory for llama-server.exe and its libraries")
    build(parser.parse_args().output)
