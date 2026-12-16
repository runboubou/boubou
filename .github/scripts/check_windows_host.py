"""Exercise the Windows executable against a real index without downloading models."""

import hashlib
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "packaging/qwen/windows"))
from build_archive import write_archive
from test_archive import FILES


def check(exe, work):
    private = work / "private 语音"
    private.mkdir()
    stage, pair = work / "stage", private / "pair"
    for name, data in FILES.items():
        path = stage / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
    write_archive(stage, pair)
    index = pair / "index.json"
    pin = hashlib.sha256(index.read_bytes()).hexdigest()
    runner = stage.rename(private / "moved runner")

    def command(root=runner, manifest=index, digest=pin):
        return [exe, "verify", root, manifest, "--index-sha256", digest]

    def run(args, expected):
        result = subprocess.run(args, capture_output=True)
        if b"private" in result.stdout + result.stderr:
            raise AssertionError("The host printed a private path")
        if result.returncode != expected:
            raise AssertionError(f"Expected status {expected}, received {result.returncode}")

    def junction(link, target):
        subprocess.run(["cmd", "/d", "/c", "mklink", "/J", link, target],
                       check=True, stdout=subprocess.DEVNULL)
        if not link.samefile(target):
            raise AssertionError("The junction must lead to the original directory")

    run(command(), 0)
    run(command() + ["--decision-model", private / "missing"], 1)
    run(command() + [runner], 2)
    run(command(digest="0" * 64), 1)
    python = runner / "py/python.exe"
    python.write_bytes(b"PYTHON")
    run(command(), 1)
    python.write_bytes(FILES["py/python.exe"])
    run(command(), 0)

    # Each junction leads to the correct bytes. Reject the redirection itself.
    parent = work / "private parent"
    junction(parent, private)
    run(command(root=parent / runner.name), 1)
    run(command(manifest=parent / "pair/index.json"), 1)
    alias = work / "private root"
    junction(alias, runner)
    run(command(root=alias), 1)
    run(command(), 0)
    original = (runner / "py").rename(work / "original")
    junction(runner / "py", original)
    run(command(), 1)


if __name__ == "__main__":
    with TemporaryDirectory() as work:
        check(sys.argv[1], Path(work))
