"""Exercise a relocated Windows CLI, with real model tests only when requested."""

import argparse
from contextlib import contextmanager
import ctypes
import hashlib
import os
from pathlib import Path
import queue
import re
import shutil
import signal
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
import threading

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "engines"))
import smoke_speech_api as speech
import smoke_transcription_api as api
from smoke import registration
from smoke_transcription_api import require

WHISPER = "whisper-base"
PARAKEET = "parakeet-tdt-0.6b-v3"


def check_acl(path):
    # Check SID, scope and the complete mask independently of the Rust writer.
    result = subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", """
        $ErrorActionPreference = 'Stop'
        $acl = Get-Acl -LiteralPath $env:KEY_FILE
        $rules = $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])
        $me = [Security.Principal.WindowsIdentity]::GetCurrent().User
        if ($acl.GetOwner([Security.Principal.SecurityIdentifier]) -ne $me -or
            !$acl.AreAccessRulesProtected -or $rules.Count -ne 1) {exit 1}
        $r = $rules[0]
        if ($r.IdentityReference -ne $me -or $r.AccessControlType -ne 'Allow' -or $r.IsInherited -or
            $r.InheritanceFlags -ne 'None' -or $r.PropagationFlags -ne 'None' -or
            [int]$r.FileSystemRights -ne 0x1f01ff) {exit 1}
    """], env={**os.environ, "KEY_FILE": str(path)}, capture_output=True, timeout=30)
    require(result.returncode == 0, "API key is not private to this user")


@contextmanager
def service(exe, cache, apis, offline=False):
    command = [exe, "--cache-dir", cache, "serve", "--headless", "--require-key",
               "--port", "0"]
    if apis:
        command.extend(["--apis", apis])
    if offline:
        command.append("--offline")
    env = dict(os.environ, PATH="")
    process = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                               stderr=subprocess.PIPE, creationflags=subprocess.CREATE_NEW_PROCESS_GROUP)
    lines = queue.Queue()

    def read():
        for line in process.stderr:
            if line.startswith(b"Ready. Serving"):
                lines.put(line.decode("utf-8", "replace").rstrip())
        lines.put("")

    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    try:
        line = lines.get(timeout=60)
        key_file = cache / "api-key"
        match = re.fullmatch(r"Ready\. Serving local at http://127\.0\.0\.1:([0-9]+)/v1\. "
                             r"Apps read the API key from (.+)\.", line)
        require(match and Path(match[2]) == key_file, "invalid readiness message")
        port = int(match[1])
        require(0 < port <= 65535, "invalid ready port")
        check_acl(key_file)
        key = key_file.read_bytes()
        require(re.fullmatch(rb"[0-9a-f]{64}\n", key), "invalid key file")
        yield port, key[:-1].decode()
        process.send_signal(signal.CTRL_BREAK_EVENT)
        require(process.wait(timeout=30) == 0, "service did not stop cleanly")
        with socket.socket() as probe:
            probe.settimeout(2)
            require(probe.connect_ex(("127.0.0.1", port)) == 10061, "listener survived shutdown")
    finally:
        if process.poll() is None:
            process.kill()
            process.wait(timeout=15)
        reader.join(timeout=5)
        process.stderr.close()


def inventory(cache):
    root = cache / "qwen" / "hub"
    files = {}
    for path in root.rglob("*"):
        require(not path.is_symlink(), "linked model asset")
        if path.is_file():
            with path.open("rb") as reader:
                files[path.relative_to(root)] = (path.stat().st_mtime_ns, hashlib.file_digest(reader, "sha256").digest())
    return files


def exercise(exe, cache):
    # A Windows file API opens only previously verified local models.
    def pull(model):
        result = subprocess.run([exe, "--cache-dir", cache, "pull", model],
                                capture_output=True, env=dict(os.environ, PATH=""), timeout=api.START_TIMEOUT)
        require(result.returncode == 0, f"failed to prepare {model}")

    pull(speech.POCKET)
    with service(exe, cache, "speech") as (port, key):
        audio = speech.exercise(port, key, stream=False, timeout=api.START_TIMEOUT)
    pocket = inventory(cache)
    require(len(pocket) == 3, "unexpected files alongside Pocket")
    pull(WHISPER)
    pull(PARAKEET)
    with service(exe, cache, "transcription") as (port, key):
        api.file_models(port, key, speech=None, stt=WHISPER, installed=True)
        api.disabled_routes(port, key)
        api.transcribe(port, key, audio, WHISPER, timeout=api.START_TIMEOUT)
        api.transcribe(port, key, audio, PARAKEET, backend="onnxruntime", timeout=api.START_TIMEOUT)
    api.verify_native(exe, cache, speech.POCKET, WHISPER, PARAKEET)
    before = inventory(cache)
    require(pocket.items() <= before.items(), "transcription changed speech assets")
    with service(exe, cache, "speech,transcription", offline=True) as (port, key):
        speech.exercise(port, key, stream=True, stt=WHISPER)
        api.transcribe(port, key, audio, WHISPER, backend="whisper.cpp")
        api.transcribe(port, key, audio, PARAKEET, backend="onnxruntime")
    require(inventory(cache) == before, "offline restart changed model inventory")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("workers", type=Path)
    parser.add_argument("--models", action="store_true")
    args = parser.parse_args()
    kernel = ctypes.windll.kernel32
    allocated = not kernel.GetConsoleProcessList((ctypes.c_ulong * 1)(), 1)
    if allocated:
        require(kernel.AllocConsole(), "cannot allocate test console")
    try:
        with TemporaryDirectory(prefix="relocated 语音 ") as folder:
            base = Path(folder).resolve()
            exe, cache = base / "private" / "boubou.exe", base / "cache"
            shutil.copytree(args.workers, exe.parent)
            shutil.copyfile(args.exe, exe)
            with service(exe, cache, "speech", offline=True) as (port, key):
                api.file_models(port, key, speech=speech.POCKET, stt=None, installed=False)
            with service(exe, cache, None, offline=True) as (port, key):
                models = api.json_response(port, "GET", "/v1/models", 200, key)["data"]
                readers = [(model["id"], binding) for model in models
                           for binding in model["operations"].get("speech", {}).get("backends", [])
                           if binding.get("voice_registration")]
                require(readers, "no reference voices available")
                registration(port, key, readers)
                other = subprocess.run([exe, "--cache-dir", cache, "serve", "--port", str(port), "--offline"],
                                       capture_output=True, timeout=15)
                require(other.returncode == 1, "second server did not reject the occupied port")
                api.json_response(port, "GET", "/v1/models", 200, key)
            require({path.name for path in cache.iterdir()} == {"api-key"}, "discovery created model files")
            if args.models:
                exercise(exe, cache)
    finally:
        if allocated:
            kernel.FreeConsole()
    print("Windows service checks passed" + (" with real Pocket, Whisper and Parakeet" if args.models else ""))


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        # Never print a subprocess command, key path, sample or transcript.
        raise SystemExit(str(error) if isinstance(error, api.SmokeError) else type(error).__name__) from None
