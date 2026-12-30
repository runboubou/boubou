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
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
import threading

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests" / "smoke"))
import smoke_speech_api as speech
import smoke_transcription_api as api
from smoke import reference
from smoke_transcription_api import require

WHISPER = "whisper-base"
PARAKEET = "parakeet-tdt-0.6b-v3"


def check_acl(path):
    def query(function, *args):
        size = ctypes.c_uint32()
        function(*args, None, 0, ctypes.byref(size))
        data = ctypes.create_string_buffer(size.value)
        require(size.value and function(*args, data, len(data), ctypes.byref(size)),
                "could not inspect API file permissions")
        return data

    advapi = ctypes.windll.advapi32
    # GetCurrentProcessToken() is the Windows SDK pseudo-handle -4. TokenUser starts with a SID pointer.
    user = query(advapi.GetTokenInformation, ctypes.c_void_p(-4), 1)
    sid = ctypes.c_void_p.from_buffer(user)
    me = ctypes.string_at(sid, advapi.GetLengthSid(sid))

    # GetFileSecurityW returns a self-relative descriptor. Inspect the raw owner and protected DACL
    # because .NET file rules can discard inheritance flags stored on a file.
    security = query(advapi.GetFileSecurityW, str(path), 5)  # Owner and DACL
    _, _, control, owner, _, _, dacl = struct.unpack_from("<BBHIIII", security)
    private = "API file is not private to this user"
    # SE_SELF_RELATIVE | SE_DACL_PROTECTED | SE_DACL_PRESENT
    require(control & 0x9004 == 0x9004 and owner and dacl and security[owner:owner + len(me)] == me, private)
    _, _, _, count, _ = struct.unpack_from("<BBHHH", security, dacl)
    # One ACCESS_ALLOWED_ACE, no flags, exact size, FILE_ALL_ACCESS and the process user's SID.
    expected = struct.pack("<BBHI", 0, 0, 8 + len(me), 0x1f01ff) + me
    require(count == 1 and security[dacl + 8:dacl + 8 + len(expected)] == expected, private)


def local_client(cache, port):
    key_file = cache / "serve/key"
    check_acl(key_file)
    check_acl(cache / "serve" / api.CERTIFICATE)
    key = key_file.read_bytes()
    require(re.fullmatch(rb"[0-9a-f]{64}\n", key), "invalid key file")
    return api.Client(cache, port, key[:-1].decode())


@contextmanager
def service(exe, cache, apis, offline=False):
    command = [exe, "--cache-dir", cache, "serve", "--headless", "--port", "0"]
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
        port = api.ready_port(lines.get(timeout=60), cache)
        require(not (cache / "serve/connection.json").exists(), "custom port published a default connection")
        yield local_client(cache, port)
        process.send_signal(signal.CTRL_BREAK_EVENT)
        require(process.wait(timeout=30) == 0, "service did not stop cleanly")
        with socket.socket() as probe:
            # A refused connection on Windows can take just over two seconds.
            probe.settimeout(5)
            require(probe.connect_ex(("127.0.0.1", port)) == 10061, "listener survived shutdown")
    finally:
        if process.poll() is None:
            process.kill()
            process.wait(timeout=15)
        reader.join(timeout=5)
        process.stderr.close()


def inventory(cache):
    root = cache / "models" / "hub"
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
    with service(exe, cache, "speech") as client:
        audio = speech.exercise(client, stream=False, timeout=api.START_TIMEOUT)
    pocket = inventory(cache)
    require(len(pocket) == 3, "unexpected files alongside Pocket")
    pull(WHISPER)
    pull(PARAKEET)
    with service(exe, cache, "transcription") as client:
        api.file_models(client, speech=None, stt=WHISPER, installed=True)
        api.disabled_routes(client)
        api.transcribe(client, audio, WHISPER, timeout=api.START_TIMEOUT)
        api.transcribe(client, audio, PARAKEET, backend="onnxruntime", timeout=api.START_TIMEOUT)
    api.verify_native(exe, cache, speech.POCKET, WHISPER, PARAKEET)
    before = inventory(cache)
    require(pocket.items() <= before.items(), "transcription changed speech assets")
    with service(exe, cache, "speech,transcription", offline=True) as client:
        speech.exercise(client, stream=True, stt=WHISPER)
        api.transcribe(client, audio, WHISPER, backend="whisper.cpp")
        api.transcribe(client, audio, PARAKEET, backend="onnxruntime")
    require(inventory(cache) == before, "offline restart changed model inventory")


@contextmanager
def console():
    """CTRL_BREAK_EVENT needs a console even on a non-interactive runner."""
    kernel = ctypes.windll.kernel32
    allocated = not kernel.GetConsoleProcessList((ctypes.c_ulong * 1)(), 1)
    if allocated:
        require(kernel.AllocConsole(), "cannot allocate test console")
    try:
        yield
    finally:
        if allocated:
            kernel.FreeConsole()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("workers", type=Path)
    parser.add_argument("--models", action="store_true")
    args = parser.parse_args()
    with console(), TemporaryDirectory(prefix="relocated 语音 ") as folder:
        base = Path(folder).resolve()
        exe, cache = base / "private" / "boubou.exe", base / "cache"
        shutil.copytree(args.workers, exe.parent)
        shutil.copyfile(args.exe, exe)
        with service(exe, cache, "speech", offline=True) as client:
            speech.check_catalog(client, installed=False)
        with service(exe, cache, None, offline=True) as client:
            models = api.json_response(client, "GET", "/v1/models", 200)["data"]
            readers = [(model["id"], binding) for model in models
                       for binding in model["operations"].get("speech", {}).get("backends", [])
                       if binding.get("reference_language_codes")]
            require(readers, "no reference voices available")
            for model, binding in readers:
                reference(client, model, binding)
            other = subprocess.run([exe, "--cache-dir", cache, "serve", "--port", str(client.port), "--offline"],
                                   capture_output=True, timeout=15)
            require(other.returncode == 1, "second server did not reject the occupied port")
            api.json_response(client, "GET", "/v1/models", 200)
        require({path.name for path in cache.iterdir()} == {"serve"}, "discovery created model files")
        if args.models:
            exercise(exe, cache)
    print("Windows service checks passed" + (" with real Pocket, Whisper and Parakeet" if args.models else ""))


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        # Never print a subprocess command, key path, sample or transcript.
        raise SystemExit(str(error) if isinstance(error, api.SmokeError) else type(error).__name__) from None
