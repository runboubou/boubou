"""Check a relocated Windows llama.cpp server and optionally load the T1 model."""

import argparse
import ctypes
import os
import re
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory

import build_llama
import launch_llama
from check_runtime import loaded_modules
from cuda_device import cuda_uuid


def check_devices(root, report, *, selected=False):
    log = report.stderr
    cuda = [Path(p) for p in re.findall(r"load_backend: loaded CUDA backend from (.+)", log)]
    cpu = [Path(p) for p in re.findall(r"load_backend: loaded CPU backend from (.+)", log)]
    variants = {root / name for name in build_llama.SERVER if name.startswith("ggml-cpu-")}
    if cuda != [root / "ggml-cuda.dll"] or len(cpu) != 1 or cpu[0] not in variants:
        raise ValueError("Expected bundled CUDA and CPU backends")
    lines = report.stdout.splitlines()
    if selected:
        # b11960 logs the physical count but lists logical devices on stdout.
        init = re.findall(r"ggml_cuda_init: (.*)", log)
        if (len(init) != 1 or not re.fullmatch(r"found 1 CUDA devices \(Total VRAM: [0-9]+ MiB\):", init[0])
                or len(lines) != 2 or lines[0] != "Available devices:"
                or not re.fullmatch(r"  CUDA0: \S.* \([0-9]+ MiB, [0-9]+ MiB free\)", lines[1])):
            raise ValueError("Expected exactly one visible CUDA device (CUDA0)")
        print("Verified one visible CUDA device (CUDA0).")
    # A missing backend can also produce a successful exit with no devices.
    elif lines == ["Available devices:", "  (none)"]:
        if not re.search(r"ggml_cuda_init: (failed to initialize CUDA:|found 0 CUDA devices)", log):
            raise ValueError("Missing CUDA initialization result")
        print("CUDA backend loaded. No CUDA device available.")
    elif "  CUDA0:" not in report.stdout or not re.search(r"ggml_cuda_init: found [1-9]\d* CUDA devices", log):
        raise ValueError("Unexpected CUDA device report")
    else:
        print("CUDA backend loaded with available devices.")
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


def check(directory, *, luid=None, node=None):
    # Match the loader's paths without resolving links that verify must reject.
    root = build_llama.verify(os.path.abspath(directory))
    with TemporaryDirectory() as work:
        env = {"SystemRoot": os.environ["SystemRoot"], "PATH": "", "APPDATA": work, "PROGRAMDATA": work,
               "TEMP": work, "TMP": work}
        selected = luid is not None or node is not None
        if selected:
            env["CUDA_VISIBLE_DEVICES"] = cuda_uuid(luid, node)

        def run(*options):
            try:
                return subprocess.run([root / "llama-server.exe", *options], cwd=root, env=env, timeout=60,
                                      check=True, capture_output=True, encoding="utf-8")
            except (OSError, UnicodeError, subprocess.SubprocessError):
                raise ValueError("Could not run the llama.cpp server check") from None

        version = run("--version")
        expected = "version: 0.8.0-dev (build 11960, commit 8642541b2)"
        if expected not in version.stderr.splitlines():
            raise ValueError("Unexpected llama.cpp version")
        print(expected)
        # b11960 exits from --list-devices without waiting for its logger. Look up
        # the CPU buffer to load the backends, then drain the log before that exit.
        report = run("--verbose", "--override-tensor", "smoke=CPU", "--log-disable", "--list-devices")
        cpu = check_devices(root, report, selected=selected)
        check_libraries(root, cpu)
    build_llama.verify(root)
    print("Verified the server libraries and both backend paths.")


class _Parser(argparse.ArgumentParser):
    def error(self, message=None):
        # argparse's default diagnostics can echo a malformed device identifier.
        super().error("Supply a server directory. Pair --luid and --node together for GPU checks, including --model.")


def main(argv=None):
    parser = _Parser(description=__doc__, allow_abbrev=False)
    parser.add_argument("directory", type=Path, help="Directory containing the staged llama-server.exe")
    parser.add_argument("--model", action="append", default=[], type=Path, metavar="DIR",
                        help="Load the staged qwen.gguf on the selected GPU and check full offload")
    parser.add_argument("--luid", action="append", default=[], help="DXGI LUID as 16 hex digits, high part first")
    parser.add_argument("--node", action="append", default=[], help="Zero-based adapter node (0 to 31)")
    args = parser.parse_args(argv)
    if not args.luid and not args.node and not args.model:
        return check(args.directory)
    if (len(args.luid) != 1 or len(args.node) != 1 or len(args.model) > 1
            or not re.fullmatch(r"[0-9a-fA-F]{16}", args.luid[0]) or not re.fullmatch(r"[0-9]{1,2}", args.node[0])):
        parser.error()
    luid, node = int(args.luid[0], 16), int(args.node[0])
    if not args.model:
        return check(args.directory, luid=luid, node=node)
    try:
        build_llama.verify(os.path.abspath(args.directory))
    except (OSError, ValueError):
        raise SystemExit("The server files are not the pinned upstream files") from None
    try:
        with launch_llama.launch(args.directory, args.model[0], luid=luid, node=node):
            print("Verified Windows T1 on CUDA0 with full offload and authenticated access.")
    except RuntimeError as error:
        raise SystemExit(str(error)) from None


if __name__ == "__main__":
    main()
