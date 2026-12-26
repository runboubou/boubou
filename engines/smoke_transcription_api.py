#!/usr/bin/env python3
"""Exercise the installed public transcription service with a synthetic WAV.

Create the WAV with macOS `say -o words.aiff 'Hello. Dinner is ready.'` and
`afconvert -f WAVE -d LEI16@16000 words.aiff words.wav`.
"""

import argparse
import contextlib
import hashlib
import http.client as http_client
import ipaddress
import json
import os
import platform as host_platform
from pathlib import Path
import queue
import re
import select
import signal
import socket
import stat
import subprocess
import sys
import threading

WHISPER = "whisper-large-v3-turbo"
LINUX_PROFILE = "pocket-tts:english_2026-10"
PARAKEET = "hub/models--nvidia--parakeet-tdt-0.6b-v3/snapshots/541d1f99c6b0c3cd0b11a95167540bb8edefd82b/parakeet-tdt-0.6b-v3.nemo"
PARAKEET_SIZE = 2509332480
PARAKEET_SHA256 = "3cbdc85877e668ca7b82d0d56770eb1fac76691f55d6b97545e8d61ca588d10d"
MAX_WAV = 25 * 1024 * 1024
MAX_REPLY = 65536
START_TIMEOUT = 600
HTTP_TIMEOUT = 180
STOP_TIMEOUT = 20


class SmokeError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise SmokeError(message)


def regular(path):
    return stat.S_ISREG(path.lstat().st_mode)


def read_json(path):
    require(regular(path), "manifest is not a regular file")
    with path.open("rb") as file:
        return json.load(file)


def linux_selected_models(manifest):
    require(isinstance(manifest, list), "invalid model manifest")
    matches = [item for item in manifest if isinstance(item, dict) and item.get("path") == PARAKEET]
    require(len(matches) == 1, "manifest must contain exactly one pinned Parakeet file")
    item = matches[0]
    owners = item.get("profiles", [])
    owner = item.get("profile")
    require(isinstance(owners, list) and all(isinstance(value, str) for value in owners), "invalid model profiles")
    require(owner is None or isinstance(owner, str), "invalid model profile")
    require((owner is None or owner == LINUX_PROFILE) and
            (not owners or LINUX_PROFILE in owners) and
            (owner == LINUX_PROFILE or LINUX_PROFILE in owners), "Parakeet profile ownership mismatch")
    require(item.get("components") == ["stt"], "invalid STT component tags")
    require(type(item.get("size")) is int and item["size"] == PARAKEET_SIZE and
            item.get("sha256") == PARAKEET_SHA256, "Parakeet receipt mismatch")
    return {PARAKEET: (PARAKEET_SIZE, PARAKEET_SHA256)}


def walk(root):
    """Return real files and directories without following links, relative to root."""
    files, directories = {}, set()
    def visit(directory):
        with os.scandir(directory) as entries:
            for entry in entries:
                path = Path(entry.path)
                relative = path.relative_to(root).as_posix()
                info = entry.stat(follow_symlinks=False)
                if stat.S_ISDIR(info.st_mode):
                    directories.add(relative)
                    visit(path)
                elif stat.S_ISREG(info.st_mode):
                    files[relative] = (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns)
                else:
                    raise SmokeError("cache contains a symlink or non-regular entry")
    visit(root)
    return files, directories


def cold_cache(cache, runtime=None, *, platform="darwin-arm64"):
    require(platform in ("darwin-arm64", "linux-x64"), "unsupported candidate platform")
    require(cache.is_absolute(), "cache must be absolute")
    if platform == "darwin-arm64":
        cache.mkdir(mode=0o700, exist_ok=True)
    require(cache.is_dir() and not cache.is_symlink(), "cache must be an existing absolute real directory")
    resolved = cache.resolve(strict=True)
    defaults = [Path.home() / "Library/Caches/boubou", Path.home() / ".cache/boubou"]
    if os.environ.get("XDG_CACHE_HOME"):
        defaults.append(Path(os.environ["XDG_CACHE_HOME"]) / "boubou")
    require(resolved != Path(resolved.anchor) and all(resolved != path.resolve() for path in defaults), "use an isolated cache, not the default cache")
    if platform == "darwin-arm64":
        require(not any(resolved.iterdir()), "native smoke requires an empty cache")
        return resolved
    digest = runtime.get("sha256")
    size = runtime.get("size")
    require(isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest) and type(size) is int and size > 0, "invalid runner manifest")
    glibc = runtime.get("min_glibc")
    require(isinstance(glibc, str) and re.fullmatch(r"[0-9]+(?:\.[0-9]+){1,2}", glibc)
            and "min_macos" not in runtime, "invalid Linux runner manifest")
    files, directories = walk(resolved)
    archive = f"qwen/runtimes/{digest}/runner.tar.gz"
    allowed_dirs = {"qwen", "qwen/runtimes", f"qwen/runtimes/{digest}"}
    require(directories <= allowed_dirs and set(files) <= {archive}, "cold cache contains unexpected files or directories")
    if archive in files:
        require(files[archive][2] == size, "staged runner archive has incorrect size")
        checksum = hashlib.sha256()
        with (resolved / archive).open("rb") as file:
            for block in iter(lambda: file.read(1024 * 1024), b""):
                checksum.update(block)
        require(checksum.hexdigest() == digest, "staged runner archive failed verification")
    return resolved


def inventory(cache, expected):
    root = cache / "qwen" / "hub"
    require(root.is_dir() and not root.is_symlink() and not root.parent.is_symlink(), "model cache is missing or unsafe")
    files, _ = walk(root)
    files = {f"hub/{path}": info for path, info in files.items()}
    if expected is None:
        require(files and not (cache / "qwen/runtimes").exists(), "unexpected native model cache")
        return files
    require(set(files) == set(expected), "model inventory differs from the expected pinned files")
    result = {}
    for path, (size, digest) in expected.items():
        info = files[path]
        require(info[2] == size, "model size differs from manifest")
        fd = os.open(cache / "qwen" / path, os.O_RDONLY | os.O_NOFOLLOW)
        try:
            before = os.fstat(fd)
            require(stat.S_ISREG(before.st_mode) and (before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns) == info, "model changed while checking inventory")
            checksum = hashlib.sha256()
            with os.fdopen(fd, "rb", closefd=False) as file:
                for block in iter(lambda: file.read(1024 * 1024), b""):
                    checksum.update(block)
            after = os.fstat(fd)
            require((after.st_dev, after.st_ino, after.st_size, after.st_mtime_ns) == info, "model changed while checking inventory")
        finally:
            os.close(fd)
        actual = checksum.hexdigest()
        require(actual == digest, "model digest differs from manifest")
        result[path] = (*info, actual)
    return result


def verify_native(executable, cache, *models):
    # Let the Rust binding check its own pinned inventory, including its worker.
    for model in models:
        result = subprocess.run([executable, "--cache-dir", cache, "doctor", model],
                                capture_output=True, env={**os.environ, "PATH": ""}, timeout=HTTP_TIMEOUT)
        require(result.returncode == 0, f"verification failed for {model}")


def ready_port(line, cache, profile):
    pattern = re.compile(
        rf"Ready\. Serving {re.escape(profile)} at http://([^/:\s]+):([0-9]+)/v1\. "
        r"Apps read the API key from (.+)\."
    )
    match = pattern.search(line)
    require(match is not None, "invalid ready line")
    host, port, key_path = match.groups()
    try:
        loopback = ipaddress.ip_address(host).is_loopback
        number = int(port)
    except ValueError:
        raise SmokeError("ready address is invalid") from None
    require(loopback and host == "127.0.0.1" and 0 < number < 65536, "ready address is not local loopback")
    require(Path(key_path) == cache / "serve" / "key", "ready key path does not match isolated cache")
    require(line[match.end():].strip() == "" and not re.search(r"https?://", line[:match.start()]), "unexpected addresses in ready line")
    return number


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


def http(port, method, path, key=None, body=None, headers=None, *, timeout=HTTP_TIMEOUT, backend=None):
    require(0 < port < 65536 and path.startswith("/"), "invalid loopback request")
    connection = http_client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    request_headers = dict(headers or {})
    if key is not None:
        request_headers["Authorization"] = f"Bearer {key}"
    try:
        connection.request(method, path, body=body, headers=request_headers)
        response = connection.getresponse()
        if backend:
            require(response.getheader("Boubou-Backend") == backend, "unexpected transcription backend")
        data = response.read(MAX_REPLY + 1)
        require(len(data) <= MAX_REPLY, "HTTP response exceeds limit")
        return response.status, data
    finally:
        connection.close()


def json_response(port, method, path, expected, key=None, body=None, headers=None, *, timeout=HTTP_TIMEOUT, backend=None):
    status, data = http(port, method, path, key, body, headers, timeout=timeout, backend=backend)
    require(status == expected, f"expected HTTP {expected}, got {status}")
    try:
        value = json.loads(data)
    except (ValueError, UnicodeDecodeError):
        raise SmokeError("invalid JSON response") from None
    require(isinstance(value, dict), "invalid JSON response")
    return value


def file_models(port, key, *, speech, stt, installed):
    json_response(port, "GET", "/v1/capabilities", 401)
    capabilities = json_response(port, "GET", "/v1/capabilities", 200, key)
    require(capabilities.get("selection") == "request" and capabilities.get("service") == "boubou"
            and capabilities.get("realtime", False) is None and capabilities.get("detection", False) is None
            and capabilities.get("voice_registration") is False, "unexpected file capabilities")
    entries = json_response(port, "GET", "/v1/models", 200, key).get("data", [])
    models = {entry["id"]: entry for entry in entries}
    require(len(models) == len(entries), "duplicate file model")
    for operation, name in (("speech", speech), ("transcription", stt)):
        if name:
            offer = capabilities.get(operation)
            require(isinstance(offer, dict) and name in models and
                    (("model" not in offer) if name == WHISPER else offer.get("model") == name),
                    f"missing {operation} model")
        else:
            require(capabilities.get(operation, False) is None, f"unexpected {operation} capability")
    if stt == WHISPER:
        require("whisper-base" in models, "second Whisper checkpoint not listed")
    for name, model in models.items():
        operation = "speech" if name == speech else "transcription"
        require((name in (speech, stt) or stt == WHISPER) and model.get("capabilities") == [operation]
                and model.get("loaded", {}).get(operation) is False, f"unexpected initial {operation} state")
        if stt == WHISPER and operation == "transcription":
            offer = model.get("operations", {}).get(operation, {})
            bindings = offer.get("backends") or []
            require(offer.get("default_backend") == "whisper.cpp" and bindings
                    and bindings[0].get("id") == "whisper.cpp" and bindings[0].get("loaded") is False
                    and bindings[0].get("installed") is (installed and name == stt), "unexpected Whisper state")
    return models


def exercise(port, key, wav, *, profile, stt):
    json_response(port, "GET", "/v1/capabilities", 401)
    capability = json_response(port, "GET", "/v1/capabilities", 200, key)
    components = capability.get("components") or {}
    require(capability.get("profile_id") == profile and components.get("stt") == stt and components.get("llm", False) is None and components.get("tts", False) is None and capability.get("speech", False) is None and capability.get("realtime", False) is None and (capability.get("transcription") or {}).get("ready") is True, "unexpected transcription capabilities")
    models = json_response(port, "GET", "/v1/models", 200, key)
    require(any(item.get("id") == "boubou" for item in models.get("data", []) if isinstance(item, dict)), "public model is not listed")
    disabled_routes(port, key)
    transcribe(port, key, wav)


def disabled_routes(port, key):
    for method, path, headers in (
        ("GET", "/v1/audio/voices", {}),
        ("POST", "/v1/audio/speech", {"Content-Length": "0"}),
        ("GET", "/v1/realtime", {"Connection": "Upgrade", "Upgrade": "websocket", "Sec-WebSocket-Version": "13", "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ=="}),
    ):
        error = json_response(port, method, path, 400, key, headers=headers)
        require((error.get("error") or {}).get("code") == "unsupported_profile", "disabled route returned the wrong error")
    status, _ = http(port, "GET", "/")
    require(status == 404, "phone page is unexpectedly available")


def transcribe(port, key, wav, stt=None, *, backend=None, timeout=HTTP_TIMEOUT):
    audio = (b'--fixture\r\nContent-Disposition: form-data; name="file"; filename="speech.wav"\r\n'
             b'Content-Type: audio/wav\r\n\r\n' + wav + b'\r\n')
    fields = {"model": stt, "backend": backend}
    options = b"".join(f'--fixture\r\nContent-Disposition: form-data; name="{name}"\r\n\r\n{value}\r\n'.encode()
                       for name, value in fields.items() if value)
    payload = (audio + options if backend else options + audio) + b"--fixture--\r\n"
    result = json_response(port, "POST", "/v1/audio/transcriptions", 200, key, payload,
                           {"Content-Type": "multipart/form-data; boundary=fixture"},
                           timeout=timeout, backend="whisper.cpp" if stt == WHISPER else backend)
    text = result.get("text")
    require(isinstance(text, str) and all(word in text.lower() for word in ("hello", "dinner", "ready")),
            "synthetic transcription did not contain expected words")


@contextlib.contextmanager
def service(executable, cache, offline, *, profile=None, api="transcription", env=None, cwd=None, include_pid=False, on_spawn=None, start_timeout=START_TIMEOUT):
    args = [str(executable), "--cache-dir", str(cache), "serve"]
    if profile is not None:
        args.append(profile)
    if api is not None:
        args.extend(["--apis", api])
    args.extend(["--headless", "--require-key", "--local", "--port", "0"])
    if offline:
        args.append("--offline")
    env = (os.environ if env is None else env).copy()
    env.update(BOUBOU_HOME=str(cache))
    if sys.platform == "darwin":
        env["PATH"] = ""
    process = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, env=env, cwd=cwd, start_new_session=True)
    if on_spawn is not None:
        on_spawn(process.pid)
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
                            events.put_nowait(ready_port(line.decode("utf-8", "replace"), cache, profile or "local"))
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
        key = private_key(cache)
        yield (port, key, process.pid) if include_pid else (port, key)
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
        require(port is None or not premature, "service exited before shutdown")
        require(events.empty() or list(events.queue) == [None], "multiple ready lines were observed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--boubou", required=True, type=Path, help="absolute path of boubou in an unpacked archive")
    parser.add_argument("--cache", required=True, type=Path, help="absolute isolated cold cache directory")
    parser.add_argument("--wav", required=True, type=Path, help="absolute synthetic WAV path")
    parser.add_argument("--platform", choices=("darwin-arm64", "linux-x64"), default="darwin-arm64")
    args = parser.parse_args()
    require(args.boubou.is_absolute() and args.wav.is_absolute(), "executable and WAV paths must be absolute")
    require(regular(args.wav), "WAV must be a regular file")
    with args.wav.open("rb") as file:
        wav = file.read(MAX_WAV + 1)
    require(0 < len(wav) <= MAX_WAV, "invalid WAV size")
    linux = args.platform == "linux-x64"
    if linux:
        require(host_platform.system() == "Linux" and host_platform.machine() == "x86_64", "Linux x86-64 is required")
        qwen = args.boubou.resolve(strict=True).parent / "qwen"
        expected = linux_selected_models(read_json(qwen / "models.json"))
        cache = cold_cache(args.cache, read_json(qwen / "runtime.json"), platform=args.platform)
    else:
        require(host_platform.system() == "Darwin" and host_platform.machine() == "arm64", "Apple silicon is required")
        expected = None
        cache = cold_cache(args.cache)
    for offline in (False, True):
        print("warm offline launch" if offline else "cold launch", flush=True)
        with service(args.boubou, cache, offline, profile=LINUX_PROFILE if linux else None) as (port, key):
            if offline:
                require(inventory(cache, expected) == initial, "model inventory changed after warm restart")
            if linux:
                if not offline:
                    initial = inventory(cache, expected)
                exercise(port, key, wav, profile=LINUX_PROFILE, stt="parakeet-tdt-0.6b-v3")
            else:
                file_models(port, key, speech=None, stt=WHISPER, installed=offline)
                disabled_routes(port, key)
                transcribe(port, key, wav, WHISPER, backend="whisper.cpp" if offline else None, timeout=START_TIMEOUT)
                if not offline:
                    verify_native(args.boubou, cache, WHISPER)
                    initial = inventory(cache, expected)
                    require(len(initial) == 1, "unexpected files alongside Whisper")
            require(inventory(cache, expected) == initial, "model inventory changed during requests")
        require(inventory(cache, expected) == initial, "model inventory changed during shutdown")
        print("public transcription and route checks passed, listener released", flush=True)


if __name__ == "__main__":
    try:
        main()
    except (SmokeError, OSError, ValueError, http_client.HTTPException) as error:
        # Do not expose runner diagnostics, credentials, response bodies, or fixture content.
        message = str(error) if isinstance(error, SmokeError) else "local operation failed; check the package, cache and service"
        print(f"transcription smoke failed: {message}", file=sys.stderr)
        sys.exit(1)
