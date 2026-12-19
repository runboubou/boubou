#!/usr/bin/env python3
"""Exercise the installed Windows transcription-only CLI with a synthetic WAV."""

import argparse
import ctypes
import hashlib
import json
import re
import stat
import subprocess
import sys
import wave
from pathlib import Path

import check_windows_selected_speech as shared


def inventory(directory):
    shared.require({path.name for path in directory.iterdir()} ==
                   {"manifest.json", "model.safetensors", "tokenizer.model"}, "unexpected Parakeet files")
    result = {}
    for path in directory.iterdir():
        info = path.lstat()
        shared.require(stat.S_ISREG(info.st_mode) and not getattr(info, "st_file_attributes", 0) & 0x400,
                       "Parakeet input is not a regular file")
        with path.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        if path.name in shared.parakeet.SHA256:
            shared.require(digest == shared.parakeet.SHA256[path.name], "Parakeet file does not match pin")
        result[path.name] = (info.st_size, info.st_mtime_ns, digest)
    shared.require(json.loads((directory / "manifest.json").read_bytes()) == shared.parakeet.manifest(directory),
                   "Parakeet manifest mismatch")
    return result


def multipart(wav, response_format):
    boundary = "boubou-synthetic-wav"
    body = (f"--{boundary}\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\n"
            f"{response_format}\r\n--{boundary}\r\n"
            'Content-Disposition: form-data; name="file"; filename="sample.wav"\r\n'
            "Content-Type: audio/wav\r\n\r\n").encode("ascii")
    return body + wav + f"\r\n--{boundary}--\r\n".encode("ascii"), f"multipart/form-data; boundary={boundary}"


def recognized(data):
    result = json.loads(data)
    text = result.get("text")
    shared.require(isinstance(text, str), "transcription response is invalid")
    words = set(re.findall(r"[a-z]+", text.lower()))
    shared.require({"dinner", "ready"} <= words, "transcription did not match synthetic phrase")


def exercise(port, key, *, stream, wav):
    phase = "offline" if stream else "cold"
    with shared.stage(f"{phase} authenticated capabilities"):
        shared.json_response(port, "GET", "/v1/capabilities", 401)
        cap = shared.json_response(port, "GET", "/v1/capabilities", 200, key)
        shared.require(cap["components"] == {"stt": "parakeet-tdt-0.6b-v3", "llm": None, "tts": None}
                       and cap["transcription"]["ready"] and cap["speech"] is None
                       and cap["realtime"] is None, "unexpected capabilities")
        for method, path in (("GET", "/v1/audio/voices"), ("POST", "/v1/audio/speech"),
                             ("GET", "/v1/realtime")):
            error = shared.json_response(port, method, path, 400, key)
            shared.require(error["error"]["code"] == "unsupported_profile", "operation not disabled")
        for path in ("/", "/docs", "/openapi.json"):
            shared.json_response(port, "GET", path, 404, key)
        status, _, _ = shared.response(port, "POST", "/v1/audio/transcriptions", key=key, body=b"{}")
        shared.require(status == 415, "invalid media accepted")
        status, _, _ = shared.response(port, "POST", "/v1/audio/transcriptions", key=key, body=b"invalid",
                                       content_type="multipart/form-data; boundary=broken")
        shared.require(status == 400, "malformed multipart accepted")
    with shared.stage(f"{phase} authenticated transcription"):
        body, content_type = multipart(wav, "verbose_json" if stream else "json")
        status, kind, data = shared.response(port, "POST", "/v1/audio/transcriptions", key=key,
                                             body=body, content_type=content_type)
        shared.require(status == 200 and kind == "application/json", "transcription request failed")
        recognized(data)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("python", type=Path)
    parser.add_argument("stt", type=Path)
    parser.add_argument("wav", type=Path)
    args = parser.parse_args()
    shared.require(sys.platform == "win32", "Windows is required")
    shared.require(all(p.is_absolute() for p in (args.exe, args.python, args.stt, args.wav)),
                   "absolute inputs required")
    shared.require(args.exe.is_file() and args.python.is_dir() and args.stt.is_dir() and args.wav.is_file(),
                   "missing input")
    shared.require(args.wav.stat().st_size <= 25 * 1024 * 1024, "synthetic WAV too large")
    with wave.open(str(args.wav), "rb") as sample:
        shared.require(sample.getnchannels() == 1 and sample.getsampwidth() == 2 and sample.getnframes() > 0,
                       "invalid synthetic WAV")
    wav = args.wav.read_bytes()
    drive = Path(shared.tempfile.gettempdir()).anchor
    get_drive_type = ctypes.windll.kernel32.GetDriveTypeW
    get_drive_type.argtypes = [ctypes.c_wchar_p]
    get_drive_type.restype = ctypes.c_uint
    shared.require(drive and get_drive_type(drive) == 3, "a local fixed temporary volume is required")
    with shared.stage("console"):
        allocated = shared.allocated_console()
    try:
        with shared.task_directory() as work:
            with shared.stage("stage inputs"):
                staged = work / "stage"
                staged.mkdir()
                shared.copy_tree(args.python, staged / "py")
                shared.copy_tree(args.stt, staged / "stt")
                inventory(staged / "stt")
            with shared.stage("archive"):
                pair = work / "pair"
                shared.build_archive.write_archive(staged, pair, profile="transcription")
            with shared.stage("unpack"):
                root = work / "Moved 语音"
                pin = shared.unpack(pair, root, profile="transcription")
                before = inventory(root / "stt")
                temp = work / "temp"
                temp.mkdir()
            command = [str(args.exe), "serve", "pocket-tts:english_2026-10", "--apis", "transcription",
                       "--headless", "--local", "--require-key", "--runner", str(root), "--index",
                       str(pair / "index.json"), "--index-sha256", pin]
            for label, invalid in (("CLI wrong profile", [*command[:4], "speech", *command[5:]]),
                                   ("CLI bad index pin", [*command[:-1], "0" * 64])):
                with shared.stage(label):
                    result = subprocess.run(invalid, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                            stderr=subprocess.DEVNULL, timeout=60,
                                            creationflags=subprocess.CREATE_NEW_PROCESS_GROUP)
                    shared.require(result.returncode != 0 and b"Ready:" not in result.stdout,
                                   "invalid index was accepted")
            for offline in (False, True):
                shared.run_service(args.exe, root, pair / "index.json", pin, temp, offline=offline,
                                   apis="transcription",
                                   callback=lambda port, key, *, stream: exercise(port, key, stream=stream, wav=wav))
                with shared.stage("offline inventory" if offline else "cold inventory"):
                    shared.require(inventory(root / "stt") == before, "Parakeet inventory changed")
                print("offline transcription and cleanup passed" if offline else
                      "transcription and cleanup passed", flush=True)
    finally:
        failed = sys.exc_info()[0] is not None
        try:
            if allocated:
                ctypes.windll.kernel32.FreeConsole()
        except Exception:
            if not failed:
                raise


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(shared.diagnostic(error), file=sys.stderr)
        sys.exit(1)
