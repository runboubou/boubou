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
from pathlib import Path, PurePosixPath
import queue
import re
import select
import signal
import socket
import stat
import subprocess
import sys
import threading

PROFILE = "qwen3-tts:0.6b-customvoice-whisper"
LINUX_PROFILE = "pocket-tts:english_2026-10"
PARAKEET = "hub/models--nvidia--parakeet-tdt-0.6b-v3/snapshots/541d1f99c6b0c3cd0b11a95167540bb8edefd82b/parakeet-tdt-0.6b-v3.nemo"
PARAKEET_SIZE = 2509332480
PARAKEET_SHA256 = "3cbdc85877e668ca7b82d0d56770eb1fac76691f55d6b97545e8d61ca588d10d"
MAX_WAV = 25 * 1024 * 1024
MAX_REPLY = 65536
START_TIMEOUT = 600
HTTP_TIMEOUT = 180
STOP_TIMEOUT = 20
READY = re.compile(
    rf"Ready\. Serving {re.escape(PROFILE)} at http://([^/:\s]+):([0-9]+)/v1\. "
    r"Apps read the API key from (.+)\."
)


class SmokeError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise SmokeError(message)


def regular(path):
    return stat.S_ISREG(path.lstat().st_mode)


def read_json(path):
    require(regular(path), "package manifest is not a regular file")
    with path.open("rb") as file:
        return json.load(file)


def package(executable, *, platform="darwin-arm64"):
    require(platform in ("darwin-arm64", "linux-x64"), "unsupported candidate platform")
    # npm's .bin/boubou points to boubou/cli.cjs; Node resolves the platform
    # package from its own node_modules or the containing node_modules.
    launcher = executable.resolve(strict=True)
    require(regular(launcher) and launcher.name == "cli.cjs", "expected the installed npm launcher")
    own = read_json(launcher.parent / "package.json")
    require(own.get("name") == "boubou" and isinstance(own.get("version"), str) and own["version"], "invalid launcher package")
    name = f"boubou-{platform}"
    for node_modules in (launcher.parent / "node_modules", launcher.parent.parent):
        native = node_modules / name
        if not (native / "package.json").is_file():
            continue
        metadata = read_json(native / "package.json")
        require(metadata.get("name") == name and metadata.get("version") == own["version"], "platform package does not match launcher")
        require(regular(native / "boubou"), "missing packaged native executable")
        return native / "qwen"
    raise SmokeError(f"missing candidate {platform} platform package")


def selected_models(manifest, *, receipts=False):
    require(isinstance(manifest, list), "invalid model manifest")
    selected = {}
    for item in manifest:
        require(isinstance(item, dict), "invalid model record")
        owners = item.get("profiles", [])
        owner = item.get("profile")
        require(isinstance(owners, list) and all(isinstance(value, str) for value in owners), "invalid model profiles")
        require(owner is None or isinstance(owner, str), "invalid model profile")
        # Rust independently enforces the exact pinned paths before the runner becomes ready.
        applies = (owner is None or owner == PROFILE) and (not owners or PROFILE in owners)
        if not applies or "stt" not in (item.get("components") or []):
            continue
        require(item.get("components") == ["stt"], "invalid STT component tags")
        path = item.get("path")
        require(isinstance(path, str), "invalid model path")
        parts = PurePosixPath(path)
        require(not parts.is_absolute() and parts.parts and parts.parts[0] == "hub" and all(part not in ("", ".", "..") for part in path.split("/")), "unsafe model path")
        require(path not in selected and isinstance(item.get("size"), int) and item["size"] > 0 and re.fullmatch(r"[0-9a-f]{64}", item.get("sha256", "")), "invalid or duplicate model record")
        selected[path] = (item["size"], item["sha256"]) if receipts else item["size"]
    require(len(selected) == 10, "manifest must select exactly ten STT files")
    return selected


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


def cold_cache(cache, runtime, *, platform="darwin-arm64"):
    require(platform in ("darwin-arm64", "linux-x64"), "unsupported candidate platform")
    require(cache.is_absolute() and cache.is_dir() and not cache.is_symlink(), "cache must be an existing absolute real directory")
    resolved = cache.resolve(strict=True)
    defaults = [Path.home() / "Library/Caches/boubou", Path.home() / ".cache/boubou"]
    if os.environ.get("XDG_CACHE_HOME"):
        defaults.append(Path(os.environ["XDG_CACHE_HOME"]) / "boubou")
    require(resolved != Path(resolved.anchor) and all(resolved != path.resolve() for path in defaults), "use an isolated cache, not the default cache")
    digest = runtime.get("sha256")
    size = runtime.get("size")
    require(isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest) and type(size) is int and size > 0, "invalid runner manifest")
    if platform == "darwin-arm64":
        require("min_macos" in runtime and "min_glibc" not in runtime, "invalid Apple Silicon runner manifest")
    else:
        glibc = runtime.get("min_glibc")
        require(isinstance(glibc, str) and re.fullmatch(r"[0-9]+(?:\.[0-9]+){1,2}", glibc) and "min_macos" not in runtime, "invalid Linux runner manifest")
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


def inventory(cache, expected, *, receipts=False):
    qwen = cache / "qwen"
    require(qwen.is_dir() and not qwen.is_symlink(), "model cache is missing or unsafe")
    hub = qwen / "hub"
    require(hub.is_dir() and not hub.is_symlink(), "model cache is missing or unsafe")
    files, _ = walk(hub)
    actual = {f"hub/{path}": info for path, info in files.items()}
    require(set(actual) == set(expected), "model inventory does not match the pinned STT files")
    if receipts:
        for path, (size, digest) in expected.items():
            require(actual[path][2] == size, "model file size differs from manifest")
            checksum = hashlib.sha256()
            with (cache / "qwen" / path).open("rb") as file:
                for block in iter(lambda: file.read(1024 * 1024), b""):
                    checksum.update(block)
            require(checksum.hexdigest() == digest, "model file digest differs from manifest")
    else:
        require(all(actual[path][2] == size for path, size in expected.items()), "model file size differs from manifest")
    return actual


def ready_port(line, cache, profile=PROFILE):
    pattern = READY if profile == PROFILE else re.compile(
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


def http(port, method, path, key=None, body=None, headers=None):
    require(0 < port < 65536 and path.startswith("/"), "invalid loopback request")
    connection = http_client.HTTPConnection("127.0.0.1", port, timeout=HTTP_TIMEOUT)
    request_headers = dict(headers or {})
    if key is not None:
        request_headers["Authorization"] = f"Bearer {key}"
    try:
        connection.request(method, path, body=body, headers=request_headers)
        response = connection.getresponse()
        data = response.read(MAX_REPLY + 1)
        require(len(data) <= MAX_REPLY, "HTTP response exceeds limit")
        return response.status, data
    finally:
        connection.close()


def json_response(port, method, path, expected, key=None, body=None, headers=None):
    status, data = http(port, method, path, key, body, headers)
    require(status == expected, "unexpected HTTP status")
    try:
        value = json.loads(data)
    except (ValueError, UnicodeDecodeError):
        raise SmokeError("invalid JSON response") from None
    require(isinstance(value, dict), "invalid JSON response")
    return value


def exercise(port, key, wav, *, profile=PROFILE, stt="whisper-large-v3-turbo"):
    json_response(port, "GET", "/v1/capabilities", 401)
    capability = json_response(port, "GET", "/v1/capabilities", 200, key)
    components = capability.get("components") or {}
    require(capability.get("profile_id") == profile and components.get("stt") == stt and components.get("llm", False) is None and components.get("tts", False) is None and capability.get("speech", False) is None and capability.get("realtime", False) is None and (capability.get("transcription") or {}).get("ready") is True, "unexpected transcription capabilities")
    models = json_response(port, "GET", "/v1/models", 200, key)
    require(any(item.get("id") == "boubou" for item in models.get("data", []) if isinstance(item, dict)), "public model is not listed")
    for method, path, headers in (
        ("GET", "/v1/audio/voices", {}),
        ("POST", "/v1/audio/speech", {"Content-Length": "0"}),
        ("GET", "/v1/realtime", {"Connection": "Upgrade", "Upgrade": "websocket", "Sec-WebSocket-Version": "13", "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ=="}),
    ):
        error = json_response(port, method, path, 400, key, headers=headers)
        require((error.get("error") or {}).get("code") == "unsupported_profile", "disabled route returned the wrong error")
    status, _ = http(port, "GET", "/")
    require(status == 404, "phone page is unexpectedly available")
    transcribe(port, key, wav)


def transcribe(port, key, wav):
    boundary = b"boubou-synthetic-test"
    payload = (b"--" + boundary + b'\r\nContent-Disposition: form-data; name="file"; filename="speech.wav"\r\nContent-Type: audio/wav\r\n\r\n' + wav + b"\r\n--" + boundary + b"--\r\n")
    result = json_response(port, "POST", "/v1/audio/transcriptions", 200, key, payload, {"Content-Type": "multipart/form-data; boundary=boubou-synthetic-test"})
    text = result.get("text")
    require(isinstance(text, str) and all(word in text.lower() for word in ("hello", "dinner", "ready")), "synthetic transcription did not contain expected words")


@contextlib.contextmanager
def service(executable, cache, offline, *, profile=PROFILE, api="transcription", env=None, cwd=None, include_pid=False, on_spawn=None, start_timeout=START_TIMEOUT):
    args = [str(executable), "--cache-dir", str(cache), "serve", profile]
    if api is not None:
        args.extend(["--apis", api])
    args.extend(["--headless", "--require-key", "--local", "--port", "0"])
    if offline:
        args.append("--offline")
    env = (os.environ if env is None else env).copy()
    env.update(BOUBOU_HOME=str(cache), BOUBOU_NO_UPDATE_CHECK="1", BOUBOU_UPDATE_CHECKED="1")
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
                            events.put_nowait(ready_port(line.decode("utf-8", "replace"), cache, profile))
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
    parser.add_argument("--boubou", required=True, type=Path, help="absolute installed npm boubou executable")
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
    qwen = package(args.boubou, platform=args.platform)
    manifest = read_json(qwen / "models.json")
    expected = linux_selected_models(manifest) if linux else selected_models(manifest)
    cache = cold_cache(args.cache, read_json(qwen / "runtime.json"), platform=args.platform)
    profile = LINUX_PROFILE if linux else PROFILE
    stt = "parakeet-tdt-0.6b-v3" if linux else "whisper-large-v3-turbo"
    print("cold launch", flush=True)
    with service(args.boubou, cache, False, profile=profile) as (port, key):
        initial = inventory(cache, expected, receipts=linux)
        print(f"cold inventory: {len(expected)} pinned model files", flush=True)
        exercise(port, key, wav, profile=profile, stt=stt)
        require(inventory(cache, expected, receipts=linux) == initial, "model inventory changed after cold requests")
        print("cold public transcription and route checks passed", flush=True)
    require(inventory(cache, expected, receipts=linux) == initial, "model inventory changed during cold shutdown")
    print("cold listener released", flush=True)
    print("warm offline launch", flush=True)
    with service(args.boubou, cache, True, profile=profile) as (port, key):
        require(inventory(cache, expected, receipts=linux) == initial, "model inventory changed after warm restart")
        exercise(port, key, wav, profile=profile, stt=stt)
        require(inventory(cache, expected, receipts=linux) == initial, "model inventory changed after warm requests")
        print("warm public transcription and route checks passed", flush=True)
    require(inventory(cache, expected, receipts=linux) == initial, "model inventory changed during warm shutdown")
    print("warm listener released; model inventory unchanged", flush=True)


if __name__ == "__main__":
    try:
        main()
    except (SmokeError, OSError, ValueError, http_client.HTTPException) as error:
        # Do not expose runner diagnostics, credentials, response bodies, or fixture content.
        message = str(error) if isinstance(error, SmokeError) else "local operation failed; check the package, cache and service"
        print(f"transcription smoke failed: {message}", file=sys.stderr)
        sys.exit(1)
