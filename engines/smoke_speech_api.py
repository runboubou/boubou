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


def speech(port, key, *, stream):
    body = json.dumps({"model": "boubou", "input": "Hello. Dinner is ready.", "voice": "default",
                       "response_format": "pcm" if stream else "wav", "stream": stream}).encode()
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=shared.HTTP_TIMEOUT)
    try:
        conn.request("POST", "/v1/audio/speech", body=body,
                     headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json"})
        response = conn.getresponse()
        require(response.status == 200, "speech request failed")
        require(response.getheader("Content-Type", "").split(";", 1)[0].lower() == ("audio/pcm" if stream else "audio/wav"), "unexpected speech content type")
        require(response.getheader("Boubou-Voice") == "default", "unexpected selected voice")
        data = response.read(MAX_AUDIO + 1)
        require(len(data) <= MAX_AUDIO, "speech response exceeds limit")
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


def exercise(port, key, *, stream):
    shared.json_response(port, "GET", "/v1/capabilities", 401)
    capability = shared.json_response(port, "GET", "/v1/capabilities", 200, key)
    components = capability.get("components") or {}
    require(capability.get("profile_id") == PROFILE and components == {"stt": None, "llm": None, "tts": PROFILE}
            and capability.get("transcription", False) is None and capability.get("realtime", False) is None
            and (capability.get("speech") or {}).get("ready") is True
            and capability["speech"].get("default_voice") == "default"
            and capability["speech"].get("voice_selection") is False, "unexpected speech capabilities")
    models = shared.json_response(port, "GET", "/v1/models", 200, key)
    require(any(isinstance(item, dict) and item.get("id") == "boubou" for item in models.get("data", [])), "public model is not listed")
    voices = shared.json_response(port, "GET", "/v1/audio/voices", 200, key)
    require(voices.get("voices") == [{"id": "default", "name": "Alba", "languages": [{"code": "en", "title": "English"}]}], "unexpected voice catalog")
    for method, path, headers in (
        ("POST", "/v1/audio/transcriptions", {"Content-Length": "0"}),
        ("GET", "/v1/realtime", {"Connection": "Upgrade", "Upgrade": "websocket", "Sec-WebSocket-Version": "13", "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ=="}),
    ):
        error = shared.json_response(port, method, path, 400, key, headers=headers)
        require((error.get("error") or {}).get("code") == "unsupported_profile", "disabled route returned the wrong error")
    body = json.dumps({"input": "Hello.", "voice": "not-a-voice", "strict_voice": True}).encode()
    error = shared.json_response(port, "POST", "/v1/audio/speech", 400, key, body, {"Content-Type": "application/json"})
    require((error.get("error") or {}).get("code") == "voice_not_found", "strict voice was not rejected")
    speech(port, key, stream=stream)


def candidate_platform():
    host = (sys.platform, platform.machine())
    require(host in (("darwin", "arm64"), ("linux", "x86_64")), "Apple Silicon macOS or x86-64 Linux is required")
    return "darwin-arm64" if host[0] == "darwin" else "linux-x64"


def check_speech(executable, cache, expected, *, env=None, cwd=None, check_runner=None, cold_timeout=shared.START_TIMEOUT):
    print("cold speech launch", flush=True)
    with shared.service(executable, cache, False, profile=PROFILE, api="speech", env=env, cwd=cwd, start_timeout=cold_timeout) as (port, key):
        initial = inventory(cache, expected)
        print("cold inventory: 3 pinned Pocket model files verified", flush=True)
        exercise(port, key, stream=False)
        require(inventory(cache, expected) == initial, "model inventory changed after cold requests")
        print("cold public WAV and route checks passed", flush=True)
    require(inventory(cache, expected) == initial, "model inventory changed during cold shutdown")
    if check_runner is not None:
        check_runner()
    print("cold public listener released", flush=True)
    print("warm offline speech launch", flush=True)
    with shared.service(executable, cache, True, profile=PROFILE, api="speech", env=env, cwd=cwd) as (port, key):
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
    require(args.boubou.is_absolute(), "executable must be an absolute path")
    qwen = args.boubou.resolve(strict=True).parent / "qwen"
    expected = selected_models(shared.read_json(qwen / "models.json"))
    cache = shared.cold_cache(args.cache, shared.read_json(qwen / "runtime.json"), platform=target)
    check_speech(args.boubou, cache, expected)


if __name__ == "__main__":
    try:
        main()
    except (SmokeError, OSError, ValueError, http.client.HTTPException) as error:
        message = str(error) if isinstance(error, SmokeError) else "local operation failed; check the package, cache and service"
        print(f"speech smoke failed: {message}", file=sys.stderr)
        sys.exit(1)
