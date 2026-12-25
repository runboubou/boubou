"""Exercise the Windows executable against real indexes without downloading models."""

import hashlib
import os
import signal
import subprocess
import sys
import time
from pathlib import Path
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "engines/windows"))
from build_archive import write_archive
import pocket
from test_archive import FILES
from check_windows_selected_speech import allocated_console, check_acl, json_response, require


def check(exe, work):
    private = work / "private 语音"
    private.mkdir()

    def stage_runner(name, files, profile="T1"):
        stage, pair = work / f"stage-{name}", private / f"{name}-pair"
        for item, data in files.items():
            path = stage / item
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        write_archive(stage, pair, profile=profile)
        index = pair / "index.json"
        pin = hashlib.sha256(index.read_bytes()).hexdigest()
        return stage.rename(private / f"moved {name}"), index, pin

    runner, index, pin = stage_runner("runner", FILES)
    speech_files = {
        "py/pythonw.exe": b"python",
        **{f"tts/{name}": name.encode() for name in pocket.FILES},
    }
    speech_runner, speech_index, speech_pin = stage_runner("speech", speech_files, profile="speech")

    def command(root=runner, manifest=index, digest=pin):
        return [exe, "verify", root, manifest, "--index-sha256", digest]

    def serve(root=speech_runner, manifest=speech_index, digest=speech_pin,
              model="pocket-tts:english_2026-10", apis="speech"):
        return [exe, "serve", model, "--apis", apis, "--headless", "--local", "--require-key",
                "--runner", root, "--index", manifest, "--index-sha256", digest]

    def run(args, expected):
        result = subprocess.run(args, capture_output=True, stdin=subprocess.DEVNULL, timeout=30)
        if b"private" in result.stdout + result.stderr:
            raise AssertionError("The host printed a private path")
        if result.returncode != expected:
            raise AssertionError(f"Expected status {expected}, received {result.returncode}")
        return result

    def junction(link, target):
        subprocess.run(["cmd", "/d", "/c", "mklink", "/J", link, target],
                       check=True, stdout=subprocess.DEVNULL)
        if not link.samefile(target):
            raise AssertionError("The junction must lead to the original directory")

    def refused(args, *reasons):
        last = run(args, 1).stderr.splitlines()[-1:]
        if last not in ([b"boubou: " + reason.encode()] for reason in reasons):
            raise AssertionError(f"serve must refuse the installation before it starts, not say {last!r}")

    run([exe, "verify", "--help"], 0)
    run([exe, "verify"], 2)
    run(command(), 0)
    run(command() + ["--decision-model", private / "missing"], 1)
    run(command(root=private / "missing"), 1)
    run(command(manifest=private / "missing"), 1)
    run(command() + [runner], 2)
    run(command(digest="0" * 64), 1)
    run(command(digest="private"), 1)
    python = runner / "py/python.exe"
    python.write_bytes(b"PYTHON")
    run(command(), 1)
    python.write_bytes(FILES["py/python.exe"])
    run(command(), 0)

    # Each junction leads to the correct bytes. Reject the redirection itself.
    parent = work / "private parent"
    junction(parent, private)
    run(command(root=parent / runner.name), 1)
    run(command(manifest=parent / "runner-pair/index.json"), 1)
    alias = work / "private root"
    junction(alias, runner)
    run(command(root=alias), 1)
    run(command(), 0)

    # `run` is retired; both bare and help invocations must fail with usage status 2.
    run([exe, "run"], 2)
    run([exe, "run", "--help"], 2)
    run([exe, "run", runner, index, "--index-sha256", pin], 2)

    # Discovery works before the first download. A second CLI leaves this listener alone.
    allocated_console()
    key_path = work / "BouBou" / "api-key"
    with subprocess.Popen([exe, "serve"], env=dict(os.environ, LOCALAPPDATA=str(work)),
                          creationflags=subprocess.CREATE_NEW_PROCESS_GROUP) as service:
        try:
            until = time.monotonic() + 20
            while not key_path.is_file() or key_path.stat().st_size != 65:
                require(service.poll() is None and time.monotonic() < until, "local API did not start")
                time.sleep(0.05)
            check_acl(key_path)
            run([exe, "serve"], 1)
            json_response(2682, "GET", "/v1/models", 401)
            models = json_response(2682, "GET", "/v1/models", 200, key_path.read_text().strip())
            speech = next(item for item in models["data"] if "speech" in item["capabilities"])
            require(not speech["installed"]["speech"] and not speech["loaded"]["speech"],
                    "discovery started or installed a model")
            service.send_signal(signal.CTRL_BREAK_EVENT)
            require(service.wait(timeout=30) == 0, "local API did not stop cleanly")
        finally:
            if service.poll() is None:
                service.kill()

    # The fixed profile still verifies the selected installation before starting a runner.
    run([exe, "serve", "--help"], 0)
    run(serve(model="private"), 2)
    run(serve(apis="private"), 2)
    run(serve() + ["--decision-model", private / "missing"], 2)
    run(serve() + ["--game-folder", private / "games"], 2)

    refused(serve(digest="private"), "Expected a SHA-256 index digest.")
    refused(serve(digest="0" * 64), "The T1 index does not match the trusted digest.")
    refused(serve(manifest=private / "missing"), "Expected a local T1 index.",
            "Cannot open the T1 index.")
    refused(serve(manifest=parent / "speech-pair/index.json"), "Expected a local T1 index.")
    refused(serve(root=runner, manifest=index, digest=pin), "Invalid speech index.")
    refused(serve(root=private / "missing"), "Expected a local T1 runner.",
            "The installed speech runner does not match the index.")
    speech_python = speech_runner / "py/pythonw.exe"
    speech_python.write_bytes(b"PYTHON")
    refused(serve(), "The installed speech runner does not match the index.")
    speech_python.write_bytes(b"python")
    speech_alias = work / "private speech root"
    junction(speech_alias, speech_runner)
    refused(serve(root=parent / speech_runner.name), "Expected a local T1 runner.",
            "The installed speech runner does not match the index.")
    refused(serve(root=speech_alias), "Expected a local T1 runner.",
            "The installed speech runner does not match the index.")

    original = (runner / "py").rename(work / "original")
    junction(runner / "py", original)
    run(command(), 1)

    speech_original = (speech_runner / "py").rename(work / "speech-original")
    junction(speech_runner / "py", speech_original)
    refused(serve(), "The installed speech runner does not match the index.")


if __name__ == "__main__":
    with TemporaryDirectory() as work:
        check(sys.argv[1], Path(work))
