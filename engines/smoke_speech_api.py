#!/usr/bin/env python3
"""Exercise the installed Apple Silicon or Linux x86-64 public Pocket speech service."""

import argparse
import hashlib
import http.client
import io
import json
import os
import platform
import re
import stat
import struct
import sys
import wave
from pathlib import Path

import pocket_speech as pocket
import smoke_transcription_api as shared

PROFILE = "pocket-tts:english_2026-10"
MAX_AUDIO = 12 * 1024 * 1024
EXPECTED = {pocket.relative_path(uri).as_posix() for uri in (pocket.WEIGHTS, pocket.ALBA, pocket.TOKENIZER)}
require = shared.require
SmokeError = shared.SmokeError


def selected_models(manifest):
    require(isinstance(manifest, list), "invalid model manifest")
    selected = {}
    for item in manifest:
        require(isinstance(item, dict), "invalid model record")
        owners, owner = item.get("profiles", []), item.get("profile")
        require(isinstance(owners, list) and all(isinstance(value, str) for value in owners), "invalid model profiles")
        require(owner is None or isinstance(owner, str), "invalid model profile")
        if not ((owner is None or owner == PROFILE) and (not owners or PROFILE in owners)):
            continue
        tags, path = item.get("components"), item.get("path")
        require(isinstance(path, str), "invalid model path")
        if path not in EXPECTED and not (isinstance(tags, list) and "tts" in tags):
            continue
        require(path in EXPECTED and tags == ["tts"] and path not in selected, "unexpected or duplicate Pocket asset")
        size, digest = item.get("size"), item.get("sha256")
        require(type(size) is int and size > 0 and isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest), "invalid Pocket asset receipt")
        selected[path] = (size, digest)
    require(set(selected) == EXPECTED and len(selected) == 3, "manifest does not contain the three pinned Pocket assets")
    return selected


def inventory(cache, expected):
    root = cache / "qwen" / "hub"
    require(root.is_dir() and not root.is_symlink() and not root.parent.is_symlink(), "model cache is missing or unsafe")
    files, _ = shared.walk(root)
    files = {f"hub/{path}": info for path, info in files.items()}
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


def speech(port, key, *, stream, backend, timeout=shared.HTTP_TIMEOUT):
    request = {"model": PROFILE, "input": "Hello. Dinner is ready.",
               "response_format": "pcm" if stream else "wav", "stream": stream}
    if stream:
        request.update(voice="alba", backend=backend)
    body = json.dumps(request).encode()
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        conn.request("POST", "/v1/audio/speech", body=body,
                     headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json"})
        response = conn.getresponse()
        require(response.status == 200, "speech request failed")
        require(response.getheader("Content-Type", "").split(";", 1)[0].lower() == ("audio/pcm" if stream else "audio/wav"), "unexpected speech content type")
        require(response.getheader("Boubou-Backend") == backend, "unexpected speech backend")
        require(response.getheader("Boubou-Voice") == "alba", "unexpected selected voice")
        data = response.read(MAX_AUDIO + 1)
        require(len(data) <= MAX_AUDIO, "speech response exceeds limit")
        if stream:
            require(response.chunked, "streamed speech requires a complete chunked transfer")
        else:
            require(response.getheader("Content-Length") == str(len(data)), "incomplete speech transfer")
    finally:
        conn.close()
    if not stream:
        try:
            with wave.open(io.BytesIO(data), "rb") as wav:
                require(wav.getnchannels() == 1 and wav.getsampwidth() == 2 and wav.getframerate() == 24000 and wav.getcomptype() == "NONE" and wav.getnframes() > 0, "unexpected WAV format")
                frames = wav.readframes(wav.getnframes())
                require(len(frames) == wav.getnframes() * 2, "truncated WAV")
        except (wave.Error, EOFError):
            raise SmokeError("invalid WAV response") from None
    else:
        frames = data
    require(bool(frames) and len(frames) % 2 == 0 and any(abs(sample[0]) > 32 for sample in struct.iter_unpack("<h", frames)), "speech audio is empty or silent")


def exercise(port, key, *, stream, stt=None, installed=True, timeout=shared.HTTP_TIMEOUT):
    shared.json_response(port, "GET", "/v1/capabilities", 401)
    capability = shared.json_response(port, "GET", "/v1/capabilities", 200, key)
    require(capability.get("selection") == "request" and capability.get("service") == "boubou"
            and (capability.get("speech") or {}).get("model") == PROFILE
            and capability.get("transcription", False) == ({"model": stt} if stt else None)
            and capability.get("realtime", False) is None and capability.get("detection", False) is None
            and capability.get("voice_registration") is False, "unexpected file capabilities")
    entries = shared.json_response(port, "GET", "/v1/models", 200, key).get("data", [])
    models = {entry.get("id"): entry for entry in entries}
    expected = {PROFILE: "speech"}
    if stt:
        expected[stt] = "transcription"
    require(len(entries) == len(expected) and models.keys() == expected.keys(), "unexpected file models")
    for name, operation in expected.items():
        require(models[name].get("capabilities") == [operation]
                and models[name].get("loaded", {}).get(operation) is False, f"unexpected initial {operation} state")
    offer = models[PROFILE].get("operations", {}).get("speech", {})
    backend = "xn" if candidate_platform() == "darwin-arm64" else "torch"
    bindings = offer.get("backends") or []
    require(offer.get("default_backend") == backend and bindings and bindings[0].get("id") == backend
            and bindings[0].get("default_voice") == "alba" and bindings[0].get("voices") == ["alba"]
            and bindings[0].get("installed") is installed and bindings[0].get("loaded") is False,
            "unexpected Pocket binding or initial state")
    query = f"model={PROFILE}" + (f"&backend={backend}" if stream else "")
    voices = shared.json_response(port, "GET", f"/v1/audio/voices?{query}", 200, key)
    require(voices.get("voices") == [{"id": "alba", "name": "Alba", "languages": [{"code": "en", "title": "English"}]}],
            "unexpected voice catalog")
    headers = {"Connection": "Upgrade", "Upgrade": "websocket", "Sec-WebSocket-Version": "13",
               "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ=="}
    shared.json_response(port, "GET", "/v1/realtime", 401, headers=headers)
    error = shared.json_response(port, "GET", "/v1/realtime", 400, key, headers=headers)
    require((error.get("error") or {}).get("code") == "unsupported_profile", "Realtime was not disabled")
    if not stt:
        error = shared.json_response(port, "POST", "/v1/audio/transcriptions", 400, key)
        require((error.get("error") or {}).get("code") == "unsupported_profile", "transcription was not disabled")
    require(shared.http(port, "GET", "/")[0] == 404, "phone page is unexpectedly available")
    for field, code in (("voice", "invalid_request"), ("backend", "unsupported_backend")):
        body = json.dumps({"model": PROFILE, "input": "Hello.", field: "missing"}).encode()
        reply = shared.json_response(port, "POST", "/v1/audio/speech", 400, key, body, {"Content-Type": "application/json"})
        error = reply.get("error") or {}
        require(error.get("code") == code and error.get("param") == field, f"invalid {field} was not rejected")
    speech(port, key, stream=stream, backend=backend, timeout=timeout)


def candidate_platform():
    host = (sys.platform, platform.machine())
    require(host in (("darwin", "arm64"), ("linux", "x86_64")), "Apple Silicon macOS or x86-64 Linux is required")
    return "darwin-arm64" if host[0] == "darwin" else "linux-x64"


def check_speech(executable, cache, expected, *, env=None, cwd=None, check_runner=None, cold_timeout=shared.START_TIMEOUT):
    print("cold speech launch", flush=True)
    with shared.service(executable, cache, False, profile=None, api="speech", env=env, cwd=cwd) as (port, key):
        exercise(port, key, stream=False, installed=False, timeout=cold_timeout)
        initial = inventory(cache, expected)
        print("cold inventory: 3 pinned Pocket model files verified", flush=True)
        print("cold public WAV and route checks passed", flush=True)
    require(inventory(cache, expected) == initial, "model inventory changed during cold shutdown")
    if check_runner is not None:
        check_runner()
    print("cold public listener released", flush=True)
    print("warm offline speech launch", flush=True)
    with shared.service(executable, cache, True, profile=None, api="speech", env=env, cwd=cwd) as (port, key):
        require(inventory(cache, expected) == initial, "model inventory changed after warm restart")
        exercise(port, key, stream=True)
        require(inventory(cache, expected) == initial, "model inventory changed after warm requests")
        print("warm public streaming PCM and route checks passed", flush=True)
    require(inventory(cache, expected) == initial, "model inventory changed during warm shutdown")
    if check_runner is not None:
        check_runner()
    print("warm public listener released; model inventory unchanged", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--boubou", required=True, type=Path)
    parser.add_argument("--cache", required=True, type=Path)
    args = parser.parse_args()
    target = candidate_platform()
    require(args.boubou.is_absolute() and args.cache.is_absolute(), "executable and cache paths must be absolute")
    qwen = args.boubou.resolve(strict=True).parent / "qwen"
    expected = selected_models(shared.read_json(qwen / "models.json"))
    if target == "darwin-arm64":
        args.cache.mkdir(mode=0o700, exist_ok=True)
    cache = shared.cold_cache(args.cache, shared.read_json(qwen / "runtime.json"), platform=target)
    check_speech(args.boubou, cache, expected, env={**os.environ, "PATH": ""} if target == "darwin-arm64" else None)
    if target == "darwin-arm64":
        require(not (cache / "qwen/runtimes").exists(), "standalone Pocket cached a Python runner")


if __name__ == "__main__":
    try:
        main()
    except (SmokeError, OSError, ValueError, http.client.HTTPException) as error:
        message = str(error) if isinstance(error, SmokeError) else "local operation failed; check the package, cache and service"
        print(f"speech smoke failed: {message}", file=sys.stderr)
        sys.exit(1)
