"""Check a relocated Windows llama.cpp server without a model or CUDA toolkit."""

import argparse
import ctypes
import os
import re
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory

import build_llama
from check_runtime import loaded_modules


def check_devices(root, report):
    log = report.stderr
    cuda = [Path(p) for p in re.findall(r"load_backend: loaded CUDA backend from (.+)", log)]
    cpu = [Path(p) for p in re.findall(r"load_backend: loaded CPU backend from (.+)", log)]
    variants = {root / name for name in build_llama.SERVER if name.startswith("ggml-cpu-")}
    if cuda != [root / "ggml-cuda.dll"] or len(cpu) != 1 or cpu[0] not in variants:
        raise ValueError(f"Expected bundled CUDA and CPU backends: {log}")
    # A missing backend can also produce a successful exit with no devices.
    if report.stdout.splitlines() == ["Available devices:", "  (none)"]:
        if not re.search(r"ggml_cuda_init: (failed to initialize CUDA:|found 0 CUDA devices)", log):
            raise ValueError(f"Missing CUDA initialization result: {log}")
        print("CUDA backend loaded. No CUDA device available.")
    elif "  CUDA0:" not in report.stdout or not re.search(r"ggml_cuda_init: found [1-9]\d* CUDA devices", log):
        raise ValueError(f"Unexpected CUDA device report: {report.stdout} {log}")
    return cpu[0]


def check_libraries(root, cpu):
    # The test interpreter may already have its own Visual C++ libraries.
    before = {p for p in loaded_modules() if p.parent != root and p.name.lower() in build_llama.CRT}
    # Load all three NVIDIA libraries explicitly. ggml-cuda does not import cudart.
    # Search only beside each DLL and in System32.
    for name in (*build_llama.CRT, *build_llama.CUDA, "llama-server-impl.dll", "ggml-cuda.dll", cpu.name):
        ctypes.WinDLL(str(root / name), winmode=0x100 | 0x800)
    expected = {root / name for name in build_llama.FILES
                if name.endswith(".dll") and not name.startswith("ggml-cpu-")} | {cpu}
    names = {name.lower() for name in build_llama.FILES if name.endswith(".dll")}
    loaded = {p for p in loaded_modules() if p.name.lower() in names} - before
    if loaded != expected:
        raise ValueError(f"Missing or unexpected native libraries: {loaded ^ expected}")


def check(directory):
    # Match the loader's paths without resolving links that verify must reject.
    root = build_llama.verify(os.path.abspath(directory))
    with TemporaryDirectory() as work:
        env = {"SystemRoot": os.environ["SystemRoot"], "PATH": "", "APPDATA": work, "PROGRAMDATA": work,
               "TEMP": work, "TMP": work}

        def run(*options):
            return subprocess.run([root / "llama-server.exe", *options], cwd=root, env=env, timeout=60,
                                  check=True, capture_output=True, encoding="utf-8")

        version = run("--version")
        if "version: 0.8.0-dev (build 11960, commit 8642541b2)" not in version.stderr.splitlines():
            raise ValueError(f"Unexpected llama.cpp version: {version.stderr}")
        print(version.stderr.strip())
        # b11960 exits from --list-devices without waiting for its logger. Look up
        # the CPU buffer to load the backends, then drain the log before that exit.
        report = run("--verbose", "--override-tensor", "smoke=CPU", "--log-disable", "--list-devices")
        cpu = check_devices(root, report)
        print(report.stdout.strip())
        check_libraries(root, cpu)
    build_llama.verify(root)
    print("Verified the server libraries and both backend paths.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="Directory containing the staged llama-server.exe")
    check(parser.parse_args().directory)
