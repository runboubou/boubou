"""Stage Windows native workers and only the pinned DLLs they load.

A build writes a PE-only signing tree. Verify it on a machine that cannot sign,
then bind the final bytes to the desktop through the digest of BUILD.json.
For a release, another PC can run cuda while this one runs prepare. Only finish writes the signing inputs.
"""

import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import shutil
import stat
import struct
import subprocess
from tempfile import TemporaryDirectory
import threading
import zipfile

import licenses
import pe

VENDORS = json.loads(Path(__file__).with_name("vendors.json").read_bytes())
WORKERS = {f"{name}.exe": key for name, key in licenses.NATIVE["WORKERS"].items()}
LLAMA = "boubou-llama.exe"  # The only worker that uses CUDA.
RECEIPT = "BUILD.json"
CUDA_ARCHS = "75;80;86;89;90;100;120"
# CMake's compiler probe uses a new name every time. Only cache the GPU target.
CUDA_LAUNCHER = "$<$<STREQUAL:$<TARGET_PROPERTY:NAME>,ggml-cuda>:{}>"
CCACHE = {
    "url": "https://github.com/ccache/ccache/releases/download/v4.14.4/ccache-4.14.4-windows-x86_64.zip",
    "sha256": "e3084bd3660319dd27d561edb95e33a926b11ca1617985ea50ed8a2ec24fe80e",
}


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def digest(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def vendors(cuda):
    packages = list(VENDORS["libraries"].values())
    if cuda:
        packages.extend(VENDORS["cuda"].values())
    return {name: (sha256, [VENDORS["signers"][key] for key in item.get("signatures", [])])
            for item in packages for name, sha256 in item.get("files", {}).items()}


def check_files(root, names):
    require({path.name for path in root.iterdir()} == set(names), "Unexpected native file inventory")
    for path in root.iterdir():
        info = path.lstat()
        require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1
                and not getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT,
                f"Unexpected link or directory: {path.name}")


def inspect(root, *, cuda, signed):
    """Reject an unexpected CPU, a missing signature, or any changed vendor file."""
    libraries = vendors(cuda)
    for name in (*WORKERS, *libraries):
        path = root / name
        expected, signatures = libraries.get(name, (None, []))
        with path.open("rb") as file:
            image = pe.inspect(file, path.stat().st_size, authenticode=True)
        require(image and image[0] == pe.AMD64, f"{name} is not an AMD64 PE image")
        require(image[1] == (signed or bool(signatures)), f"Unexpected signature state: {name}")
        # CUDA redistributables arrive unsigned. Verify their upstream bytes
        # before signing and compare their contents after signing.
        if expected and (signatures or not signed):
            require(digest(path) == expected, f"Changed upstream library: {name}")


def policy(cuda, signer):
    files = {}
    libraries = vendors(cuda)
    for name in (*WORKERS, *libraries):
        original, signatures = libraries.get(name, (None, []))
        files[name] = {"role": "library", "owner": "vendor", "signatures": signatures,
                       "upstream_sha256": original} if signatures else {
                           "role": "worker" if name in WORKERS else "library",
                           "owner": "boubou", "signatures": [signer]}
    return files


def plan(output, *, cuda, signer):
    tree = output / "tree"
    files = policy(cuda, signer)
    check_files(tree, files)
    inspect(tree, cuda=cuda, signed=False)
    if cuda:
        from stage import imported_dlls

        require({b"cudart64_12.dll", b"cublas64_12.dll"}.issubset(imported_dlls(tree / LLAMA)),
                "The Llama worker does not import the CUDA runtime and cuBLAS")
    (output / "policy.json").write_bytes(json.dumps({"schema_version": 1, "files": files}, indent=2).encode())
    # Microsoft's signing action reads paths relative to this list.
    names = [f"tree/{name}\n" for name in files if files[name]["owner"] == "boubou"]
    (output / "sign.txt").write_text("".join(names), encoding="utf-8", newline="\n")


def signed_content(path):
    """Digest all bytes other than the PE checksum and Authenticode certificate."""
    size = path.stat().st_size
    with path.open("rb") as file:
        # Both trees passed PE inspection. SignTool pads to an eight-byte offset.
        file.seek(0x3C)
        optional = struct.unpack("<I", file.read(4))[0] + 24
        entry = optional + 112 + 4 * 8
        file.seek(0)
        header = bytearray(file.read(entry + 8))
        offset, length = struct.unpack_from("<II", header, entry)
        require(not length or offset + length == size, f"Unexpected signed trailer: {path.name}")
        end = offset or size
        header[optional + 64:optional + 68] = bytes(4)
        header[entry:] = bytes(8)
        sha = hashlib.sha256(header)
        while file.tell() < end:
            part = file.read(min(1024 * 1024, end - file.tell()))
            require(part, f"Truncated program: {path.name}")
            sha.update(part)
        sha.update(bytes(-end % 8))
        return sha.digest()


def compare(planned, signed, *, cuda):
    files = json.loads((planned / "policy.json").read_bytes())["files"]
    check_files(signed, files)
    inspect(signed, cuda=cuda, signed=True)
    for name, entry in files.items():
        if entry["owner"] == "boubou":
            require(signed_content(planned / "tree" / name) == signed_content(signed / name),
                    f"Signing changed {name}")


def receipt(root, *, cuda):
    return json.dumps({
        **{key: digest(root / name) for name, key in WORKERS.items()},
        "dlls": {name: digest(root / name) for name in vendors(cuda)},
    }, sort_keys=True, indent=2).encode() + b"\n"


def files(root, *, cuda, signed):
    names = [*WORKERS, *vendors(cuda), RECEIPT]
    check_files(root, names)
    inspect(root, cuda=cuda, signed=signed)
    require((root / RECEIPT).read_bytes() == receipt(root, cuda=cuda), "Worker receipt differs from staged bytes")
    return [root / name for name in names]


def archive(item, target):
    subprocess.run(["curl.exe", "-fsSL", "--retry", "3", "--retry-all-errors", "--connect-timeout", "20",
                    "--max-time", "600", "-o", str(target), item["url"]], check=True)
    require(digest(target) == item["sha256"], "Unexpected runtime component digest")
    return zipfile.ZipFile(target)


def cuda_toolchain(env):
    # CMake retains the compiler path and target list even when Cargo reruns build.rs.
    compiler = Path(shutil.which("cl.exe"))
    inputs = [VENDORS["cuda"], CUDA_ARCHS, CUDA_LAUNCHER, CCACHE, env["VCTOOLSVERSION"], env["WINDOWSSDKVERSION"],
              *[digest(compiler.with_name(name)) for name in ("cl.exe", "c1xx.dll", "c2.dll")]]
    return hashlib.sha256(json.dumps(inputs, sort_keys=True).encode()).hexdigest()[:16]


def cuda_progress(cache, env, done):
    while not done.wait(120):
        print("CUDA compilation in progress", flush=True)
        subprocess.run([cache, "--show-log-stats"], env=env)


def copy_libraries(items, output):
    with TemporaryDirectory() as temp:
        for item in items.values():
            if "files" in item:
                prefix = item.get("prefix", f"{Path(item['url']).stem}/bin")
                with archive(item, Path(temp) / "library.zip") as package:
                    for name in item["files"]:
                        (output / name).write_bytes(package.read(f"{prefix}/{name}"))


def cargo(target, *args, release):
    return ["cargo", "build", "--locked", "--target", licenses.TARGET, "--target-dir", str(target),
            *(["--release"] if release else []), *args]


def copy_workers(target, names, output, *, release):
    folder = target / licenses.TARGET / ("release" if release else "debug")
    for name in names:
        shutil.copyfile(folder / name, output / name)


def prepare(output, *, release, cuda):
    """Stage everything except the CUDA worker and its DLLs."""
    tree = output / "tree"
    tree.mkdir(parents=True)
    copy_libraries(VENDORS["libraries"], tree)
    names = [name for name in WORKERS if not cuda or name != LLAMA]
    target = licenses.ROOT / "target"
    bins = [flag for name in names for flag in ("--bin", Path(name).stem)]
    env = os.environ.copy()
    if cuda:
        # Whisper must not populate the CUDA cache before the authenticated restore.
        env["GGML_CCACHE"] = "OFF"
    licenses.NATIVE["build_workers"](cargo(target, *bins, release=release), env)
    copy_workers(target, names, tree, release=release)


def build_cuda(output, *, release):
    """Write the CUDA worker and the pinned DLLs it loads."""
    env = os.environ.copy()
    target = licenses.ROOT / "target" / cuda_toolchain(env)
    with ExitStack() as cleanup:
        source = Path(cleanup.enter_context(TemporaryDirectory()))
        # A random path defeats both CMake and nvcc cache hits. Remove only our own extraction.
        # Leave Cargo to create and mark its own target directory for clean and retry.
        toolkit = target.with_suffix(".cuda")
        try:
            toolkit.mkdir(parents=True)
        except FileExistsError:
            raise SystemExit(f"CUDA toolkit in use. If no build is running, move {toolkit} aside and retry.") from None
        cleanup.callback(shutil.rmtree, toolkit)
        for item in VENDORS["cuda"].values():
            with archive(item, source / "cuda.zip") as package:
                package.extractall(source)
            component = source / Path(item["url"]).stem
            shutil.copytree(component, toolkit, dirs_exist_ok=True)
            for name in item.get("files", {}):
                shutil.copyfile(toolkit / "bin" / name, output / name)
        cache = toolkit / "ccache.exe"
        with archive(CCACHE, source / "ccache.zip") as package:
            cache.write_bytes(package.read(f"{Path(CCACHE['url']).stem}/ccache.exe"))
        env.setdefault("CCACHE_DIR", str(target / "ccache"))
        env.setdefault("CCACHE_STATSLOG", str(source / "cuda.log"))
        # nvcc -E can omit code for later architectures. Hash dependencies from the actual compile.
        env.update(CUDA_PATH=str(toolkit), PATH=f"{toolkit / 'bin'};{env['PATH']}",
                   CMAKE_CUDA_ARCHITECTURES=CUDA_ARCHS, GGML_CCACHE="OFF",
                   CMAKE_CUDA_COMPILER_LAUNCHER=CUDA_LAUNCHER.format(cache.as_posix()),
                   CCACHE_COMPILERCHECK="content", CCACHE_DEPEND="1", CCACHE_NAMESPACE=target.name)
        done = threading.Event()
        progress = threading.Thread(target=cuda_progress, args=(cache, env, done), daemon=True)
        progress.start()
        cleanup.callback(progress.join)
        cleanup.callback(done.set)
        subprocess.run(cargo(target, "-p", Path(LLAMA).stem, "--features", "llama-cpp-2/cuda", release=release),
                       cwd=licenses.ROOT, env=env, check=True)
        subprocess.run([cache, "--show-log-stats"], env=env, check=True)
    copy_workers(target, [LLAMA], output, release=release)


def finish(output, *, release, cuda, llama=None):
    """Add the CUDA worker, from another PC if given, then check everything to sign."""
    from signer import SIGNER

    tree = output / "tree"
    if llama:
        shutil.copyfile(llama, tree / LLAMA)
        copy_libraries(VENDORS["cuda"], tree)
    elif cuda:
        build_cuda(tree, release=release)
    plan(output, cuda=cuda, signer=SIGNER)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="command", required=True)
    builder = actions.add_parser("build")
    builder.add_argument("output", type=Path)
    builder.add_argument("--release", action="store_true")
    first = actions.add_parser("prepare", help="build a release without its CUDA worker")
    first.add_argument("output", type=Path)
    worker = actions.add_parser("cuda", help="build only the release CUDA worker, with its DLLs")
    worker.add_argument("output", type=Path)
    last = actions.add_parser("finish", help="complete a prepared release and write its signing inputs")
    last.add_argument("output", type=Path)
    last.add_argument("--llama", type=Path, help="CUDA worker from another PC. Built here if omitted.")
    diff = actions.add_parser("compare")
    diff.add_argument("planned", type=Path)
    diff.add_argument("signed", type=Path)
    bind = actions.add_parser("receipt")
    bind.add_argument("tree", type=Path)
    bind.add_argument("--unsigned", action="store_true")
    for action in (builder, diff, bind):
        action.add_argument("--cuda", action="store_true")
    args = parser.parse_args()
    if args.command == "build":
        prepare(args.output, release=args.release, cuda=args.cuda)
        finish(args.output, release=args.release, cuda=args.cuda)
    elif args.command == "prepare":
        prepare(args.output, release=True, cuda=True)
    elif args.command == "cuda":
        args.output.mkdir(parents=True)
        build_cuda(args.output, release=True)
    elif args.command == "finish":
        finish(args.output, release=True, cuda=True, llama=args.llama)
    elif args.command == "compare":
        compare(args.planned, args.signed, cuda=args.cuda)
    else:
        check_files(args.tree, [*WORKERS, *vendors(args.cuda)])
        inspect(args.tree, cuda=args.cuda, signed=not args.unsigned)
        (args.tree / RECEIPT).write_bytes(receipt(args.tree, cuda=args.cuda))


if __name__ == "__main__":
    main()
