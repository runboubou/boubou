#!/usr/bin/env python3
"""Exercise the installed public transcription service with a synthetic WAV.

Create the WAV with macOS `say -o words.aiff 'Hello. Dinner is ready.'` and
`afconvert -f WAVE -d LEI16@16000 words.aiff words.wav`.
"""

import argparse
import contextlib
import hashlib
import http.client as http_client
import json
import os
from pathlib import Path
import queue
import re
import select
import signal
import socket
import ssl
import stat
import subprocess
import sys
import threading

WHISPER = "whisper-large-v3-turbo"
MAX_WAV = 25 * 1024 * 1024
MAX_REPLY = 1 << 20
START_TIMEOUT = 600
HTTP_TIMEOUT = 180
STOP_TIMEOUT = 20
CERTIFICATE = "127.0.0.1/certificate.pem"


class SmokeError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise SmokeError(message)


def regular(path):
    return stat.S_ISREG(path.lstat().st_mode)


def cold_cache(cache):
    require(cache.is_absolute(), "cache must be absolute")
    home = Path.home()
    defaults = [home / "Library/Caches/boubou", home / "Library/Application Support/boubou/desktop",
                home / ".cache/boubou", home / ".local/share/boubou"]
    for name in ("XDG_CACHE_HOME", "XDG_DATA_HOME"):
        base = Path(os.environ.get(name, ""))
        if base.is_absolute():
            defaults.append(base / "boubou")
    for name in ("location", "previous-cache"):
        location = home / ".local/state/boubou" / name
        if location.exists():
            require(regular(location) and location.stat().st_size <= 4096, "invalid account data location")
            defaults.append(Path(location.read_bytes().decode().removesuffix("\n")))
    resolved = cache.resolve()
    require(resolved != Path(resolved.anchor) and not any(resolved.is_relative_to(path.resolve()) for path in defaults),
            "use an isolated cache, not the default cache")
    cache.mkdir(mode=0o700, exist_ok=True)
    require(cache.is_dir() and not cache.is_symlink() and cache.stat().st_mode & 0o777 == 0o700,
            "cold cache must be a private real directory")
    require(not any(resolved.iterdir()), "native smoke requires an empty cache")
    return resolved


def inventory(cache):
    """An offline restart must leave the same files with the same bytes and identities."""
    root = cache / "qwen" / "hub"
    require(root.is_dir() and not root.is_symlink() and not root.parent.is_symlink(), "model cache is missing or unsafe")
    require(not (cache / "qwen/runtimes").exists(), "unexpected Python runtime")
    result = {}
    for path in root.rglob("*"):
        before = path.lstat()
        if stat.S_ISDIR(before.st_mode):
            continue
        require(stat.S_ISREG(before.st_mode), "cache contains a symlink or non-regular entry")
        with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW), "rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
            after = os.fstat(stream.fileno())
            require(os.path.samestat(before, after) and before.st_mtime_ns == after.st_mtime_ns
                    and before.st_size == after.st_size, "model changed while checking inventory")
        result[path.relative_to(root)] = (before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns, digest)
    require(result, "missing model files")
    return result


def verify_native(executable, cache, *models):
    # Let the Rust binding check its own pinned inventory, including its worker.
    for model in models:
        result = subprocess.run([executable, "--cache-dir", cache, "doctor", model],
                                capture_output=True, env={**os.environ, "PATH": ""}, timeout=HTTP_TIMEOUT)
        require(result.returncode == 0, f"verification failed for {model}")


def ready_port(line, cache):
    match = re.fullmatch(
        r"Ready\. Serving local at https://127\.0\.0\.1:([0-9]{1,5})/v1\. "
        r"Apps read the API key from (.+) and trust the certificate in (.+)\.", line.strip()
    )
    require(match and 0 < int(match[1]) < 65536, "invalid ready line")
    require(Path(match[2]) == cache / "serve/key" and Path(match[3]) == cache / "serve" / CERTIFICATE,
            "ready paths do not match isolated cache")
    return int(match[1])


def private_key(cache):
    folder = cache / "serve"
    require(folder.is_dir() and not folder.is_symlink(), "unsafe key directory")
    fd = os.open(folder / "key", os.O_RDONLY | os.O_NOFOLLOW)
    try:
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid() and info.st_mode & 0o077 == 0, "key file is not owner-only")
        key = os.read(fd, 129).decode("ascii").strip()
    finally:
        os.close(fd)
    require(re.fullmatch(r"[0-9a-fA-F]{32}", key) is not None, "invalid key file")
    return key


class Client:
    def __init__(self, cache, port, key):
        self.port = port
        self.tls = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        self.tls.load_verify_locations(cadata=(cache / "serve" / CERTIFICATE).read_text("ascii"))
        self.authorization = f"Bearer {key}"

    @contextlib.contextmanager
    def request(self, method, path, body=None, headers=None, *, timeout=HTTP_TIMEOUT, authenticate=True):
        connection = http_client.HTTPSConnection("127.0.0.1", self.port, timeout=timeout, context=self.tls)
        request_headers = dict(headers or {})
        if authenticate:
            request_headers["Authorization"] = self.authorization
        try:
            connection.request(method, path, body=body, headers=request_headers)
            yield connection.getresponse()
        finally:
            connection.close()


def json_response(client, method, path, expected, body=None, headers=None, *, timeout=HTTP_TIMEOUT, backend=None):
    with client.request(method, path, body, headers, timeout=timeout, authenticate=expected != 401) as response:
        require(response.status == expected, f"expected HTTP {expected}, got {response.status}")
        if backend:
            require(response.getheader("Boubou-Backend") == backend, "unexpected transcription backend")
        data = response.read(MAX_REPLY + 1)
        require(len(data) <= MAX_REPLY, "HTTP response exceeds limit")
    try:
        value = json.loads(data)
    except (ValueError, UnicodeDecodeError):
        raise SmokeError("invalid JSON response") from None
    require(isinstance(value, dict), "invalid JSON response")
    return value


def file_models(client, *, speech, stt, installed):
    json_response(client, "GET", "/v1/capabilities", 401)
    capabilities = json_response(client, "GET", "/v1/capabilities", 200)
    require(capabilities.get("selection") == "request" and capabilities.get("service") == "boubou"
            and capabilities.get("realtime", False) is None and capabilities.get("detection", False) is None
            and capabilities.get("api_version") == 3 and "voice_registration" not in capabilities, "unexpected file capabilities")
    entries = json_response(client, "GET", "/v1/models", 200).get("data", [])
    models = {entry["id"]: entry for entry in entries}
    require(len(models) == len(entries), "duplicate file model")
    requested = {"speech": speech, "transcription": stt}
    for operation, name in requested.items():
        offer = capabilities.get(operation)
        if name:
            require(isinstance(offer, dict) and "model" not in offer and name in models,
                    f"missing {operation} model or an unexpected preset")
        else:
            require(offer is None, f"unexpected {operation} capability")
    for model in entries:
        ops = model["capabilities"]
        require(len(ops) == 1 and requested.get(ops[0]), "unexpected operation in file-only server")
        operation = ops[0]
        offer = model["operations"][operation]
        binding = offer["backends"][0]
        require(offer["default_backend"] == binding["id"] and binding["loaded"] is False,
                "unexpected binding or initial load state")
        if model["id"] == requested[operation]:
            require(binding["installed"] is installed, f"unexpected {operation} installation state")
    if stt:
        require(models[stt]["operations"]["transcription"]["default_backend"] == "whisper.cpp",
                "unexpected Whisper backend")
    return models


def disabled_routes(client):
    for method, path, headers in (
        ("GET", "/v1/audio/voices", {}),
        ("POST", "/v1/audio/speech", {"Content-Length": "0"}),
        ("GET", "/v1/realtime", {"Connection": "Upgrade", "Upgrade": "websocket", "Sec-WebSocket-Version": "13", "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ=="}),
    ):
        error = json_response(client, method, path, 400, headers=headers)
        require((error.get("error") or {}).get("code") == "invalid_request", "disabled route returned the wrong error")
    json_response(client, "GET", "/", 404)


def transcribe(client, wav, stt, *, backend=None, timeout=HTTP_TIMEOUT):
    audio = (b'--fixture\r\nContent-Disposition: form-data; name="file"; filename="speech.wav"\r\n'
             b'Content-Type: audio/wav\r\n\r\n' + wav + b'\r\n')
    fields = {"model": stt, "backend": backend}
    if backend:
        fields["response_format"] = "verbose_json"
    options = b"".join(f'--fixture\r\nContent-Disposition: form-data; name="{name}"\r\n\r\n{value}\r\n'.encode()
                       for name, value in fields.items() if value)
    payload = (audio + options if backend else options + audio) + b"--fixture--\r\n"
    result = json_response(client, "POST", "/v1/audio/transcriptions", 200, payload,
                           {"Content-Type": "multipart/form-data; boundary=fixture"},
                           timeout=timeout, backend=backend or "whisper.cpp")
    text = result.get("text")
    if backend:
        expected = {"whisper.cpp": "en", "onnxruntime": ""}[backend]
        require(result.get("language") == expected and result.get("duration", 0) > 0,
                "unexpected language or duration for the English recording")
    require(isinstance(text, str) and all(word in text.lower() for word in ("hello", "dinner", "ready")),
            "synthetic transcription did not contain expected words")


@contextlib.contextmanager
def service(executable, cache, offline, *, api="transcription", env=None, cwd=None, start_timeout=START_TIMEOUT):
    args = [str(executable), "--cache-dir", str(cache), "serve"]
    if api is not None:
        args.extend(["--apis", api])
    args.extend(["--headless", "--port", "0"])
    if offline:
        args.append("--offline")
    env = (os.environ if env is None else env).copy()
    env.update(BOUBOU_HOME=str(cache))
    env["PATH"] = ""
    process = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, env=env, cwd=cwd, start_new_session=True)
    events = queue.Queue()
    finish_reading = threading.Event()
    def read_stderr():
        pending = b""
        try:
            while not finish_reading.is_set():
                if not select.select([process.stderr], [], [], 0.1)[0]:
                    continue
                chunk = os.read(process.stderr.fileno(), 4096)
                if not chunk:
                    break
                pending += chunk
                while b"\n" in pending:
                    line, pending = pending.split(b"\n", 1)
                    if b"Ready. Serving" in line:
                        try:
                            events.put_nowait(ready_port(line.decode("utf-8", "replace"), cache))
                        except SmokeError:
                            events.put_nowait(None)
                if len(pending) > 16384:
                    pending = pending[-16384:]
        finally:
            events.put_nowait(None)
    reader = threading.Thread(target=read_stderr, daemon=True)
    reader.start()
    port = None
    try:
        try:
            port = events.get(timeout=start_timeout)
        except queue.Empty:
            raise SmokeError("startup timed out") from None
        require(port is not None, "service failed before a valid ready line")
        yield Client(cache, port, private_key(cache))
    finally:
        forced = False
        premature = process.poll() is not None
        if not premature:
            process.terminate()
            try:
                process.wait(timeout=STOP_TIMEOUT)
            except subprocess.TimeoutExpired:
                forced = True
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
        finish_reading.set()
        reader.join(timeout=2)
        process.stderr.close()
        if port is not None:
            with socket.socket() as probe:
                probe.settimeout(2)
                require(probe.connect_ex(("127.0.0.1", port)) != 0, "listener remains after shutdown")
        require(not forced, "service required SIGKILL during cleanup")
        require(process.returncode == 0, "service did not exit cleanly")
        require(port is None or not premature, "service exited before shutdown")
        require(events.empty() or list(events.queue) == [None], "multiple ready lines were observed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--boubou", required=True, type=Path, help="absolute path of boubou in an unpacked archive")
    parser.add_argument("--cache", required=True, type=Path, help="absolute isolated cold cache directory")
    parser.add_argument("--wav", required=True, type=Path, help="absolute synthetic WAV path")
    args = parser.parse_args()
    require(args.boubou.is_absolute() and args.wav.is_absolute(), "executable and WAV paths must be absolute")
    require(regular(args.wav), "WAV must be a regular file")
    with args.wav.open("rb") as file:
        wav = file.read(MAX_WAV + 1)
    require(0 < len(wav) <= MAX_WAV, "invalid WAV size")
    cache = cold_cache(args.cache)
    for offline in (False, True):
        print("warm offline launch" if offline else "cold launch", flush=True)
        with service(args.boubou, cache, offline) as client:
            if offline:
                require(inventory(cache) == initial, "model inventory changed after warm restart")
            file_models(client, speech=None, stt=WHISPER, installed=offline)
            disabled_routes(client)
            transcribe(client, wav, WHISPER, backend="whisper.cpp" if offline else None, timeout=START_TIMEOUT)
            if not offline:
                verify_native(args.boubou, cache, WHISPER)
                initial = inventory(cache)
                require(len(initial) == 1, "unexpected files alongside Whisper")
            require(inventory(cache) == initial, "model inventory changed during requests")
        require(inventory(cache) == initial, "model inventory changed during shutdown")
        print("public transcription and route checks passed, listener released", flush=True)


if __name__ == "__main__":
    try:
        main()
    except (SmokeError, OSError, ValueError, http_client.HTTPException) as error:
        # Do not expose runner diagnostics, credentials, response bodies, or fixture content.
        message = str(error) if isinstance(error, SmokeError) else "local operation failed; check the package, cache and service"
        print(f"transcription smoke failed: {message}", file=sys.stderr)
        sys.exit(1)
