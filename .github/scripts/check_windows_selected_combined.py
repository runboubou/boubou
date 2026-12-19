#!/usr/bin/env python3
"""Exercise the installed Windows combined speech and transcription CLI."""

import argparse
import ctypes
import io
import json
import struct
import subprocess
import sys
import wave
from pathlib import Path

import check_windows_selected_speech as shared
import check_windows_selected_transcription as stt


def exercise(port, key, *, stream):
    phase = "offline" if stream else "cold"
    with shared.stage(f"{phase} authenticated capabilities"):
        shared.json_response(port, "GET", "/v1/capabilities", 401)
        cap = shared.json_response(port, "GET", "/v1/capabilities", 200, key)
        shared.require(cap["profile_id"] == "pocket-tts:english_2026-10"
                       and cap["components"] == {"stt": "parakeet-tdt-0.6b-v3", "llm": None,
                                                  "tts": "pocket-tts:english_2026-10"}
                       and cap["speech"]["ready"] and cap["transcription"]["ready"]
                       and cap["realtime"] is None, "unexpected capabilities")
        voices = shared.json_response(port, "GET", "/v1/audio/voices", 200, key)
        shared.require(voices["voices"] == [{"id": "alba", "name": "Alba",
                                             "languages": [{"code": "en", "title": "English"}]}],
                       "unexpected voices")
        error = shared.json_response(port, "GET", "/v1/realtime", 400, key)
        shared.require(error["error"]["code"] == "unsupported_profile", "Realtime not disabled")
        for path in ("/", "/docs", "/openapi.json"):
            shared.json_response(port, "GET", path, 404, key)
    with shared.stage(f"{phase} authenticated synthesis"):
        payload = json.dumps({"input": "Hello, dinner is ready.", "voice": "alba",
                              "response_format": "pcm" if stream else "wav", "stream": stream}).encode()
        status, kind, audio = shared.response(port, "POST", "/v1/audio/speech", key=key, body=payload)
        shared.require(status == 200 and kind == ("audio/pcm" if stream else "audio/wav"),
                       "speech request failed")
        if stream:
            frames = audio
        else:
            with wave.open(io.BytesIO(audio), "rb") as wav:
                shared.require(wav.getnchannels() == 1 and wav.getsampwidth() == 2 and wav.getframerate() == 24000
                               and wav.getcomptype() == "NONE" and wav.getnframes() > 0, "unexpected WAV format")
                frames = wav.readframes(wav.getnframes())
        shared.require(frames and len(frames) % 2 == 0
                       and any(abs(value[0]) > 32 for value in struct.iter_unpack("<h", frames)),
                       "speech audio is empty or silent")
        if stream:
            buffer = io.BytesIO()
            with wave.open(buffer, "wb") as wav:
                wav.setnchannels(1)
                wav.setsampwidth(2)
                wav.setframerate(24000)
                wav.writeframes(frames)
            audio = buffer.getvalue()
    with shared.stage(f"{phase} authenticated transcription"):
        body, content_type = stt.multipart(audio, "verbose_json" if stream else "json")
        status, kind, data = shared.response(port, "POST", "/v1/audio/transcriptions", key=key,
                                             body=body, content_type=content_type)
        shared.require(status == 200 and kind == "application/json", "transcription request failed")
        stt.recognized(data)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("python", type=Path)
    parser.add_argument("tts", type=Path)
    parser.add_argument("stt", type=Path)
    args = parser.parse_args()
    shared.require(sys.platform == "win32", "Windows is required")
    shared.require(all(p.is_absolute() for p in (args.exe, args.python, args.tts, args.stt)),
                   "absolute inputs required")
    shared.require(args.exe.is_file() and all(p.is_dir() for p in (args.python, args.tts, args.stt)),
                   "missing input")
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
                for name, source in (("py", args.python), ("tts", args.tts), ("stt", args.stt)):
                    shared.copy_tree(source, staged / name)
                shared.inventory(staged / "tts")
                stt.inventory(staged / "stt")
            with shared.stage("archive"):
                pair = work / "pair"
                shared.build_archive.write_archive(staged, pair, profile="speech-transcription")
            with shared.stage("unpack"):
                root = work / "Moved 语音"
                pin = shared.unpack(pair, root, profile="speech-transcription")
                speech_before = shared.inventory(root / "tts")
                stt_before = stt.inventory(root / "stt")
                temp = work / "temp"
                temp.mkdir()
            command = [str(args.exe), "serve", "pocket-tts:english_2026-10", "--apis", "speech,transcription",
                       "--headless", "--local", "--require-key", "--runner", str(root), "--index",
                       str(pair / "index.json"), "--index-sha256", pin]
            for label, selection, parse_error in (("CLI speech index mismatch", "speech", False),
                                                   ("CLI transcription index mismatch", "transcription", False),
                                                   ("CLI duplicate APIs", "speech,speech,transcription", True)):
                with shared.stage(label):
                    invalid = [*command[:4], selection, *command[5:]]
                    result = subprocess.run(invalid, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                            stderr=subprocess.DEVNULL, timeout=60,
                                            creationflags=subprocess.CREATE_NEW_PROCESS_GROUP)
                    shared.require((result.returncode == 2 if parse_error else result.returncode != 0)
                                   and b"Ready:" not in result.stdout, "invalid selection was accepted")
            for offline, apis in ((False, "speech,transcription"), (True, "transcription,speech")):
                shared.run_service(args.exe, root, pair / "index.json", pin, temp, offline=offline,
                                   apis=apis, callback=exercise)
                with shared.stage("offline inventory" if offline else "cold inventory"):
                    shared.require(shared.inventory(root / "tts") == speech_before, "Pocket inventory changed")
                    shared.require(stt.inventory(root / "stt") == stt_before, "Parakeet inventory changed")
                print("offline combined speech, transcription and cleanup passed" if offline else
                      "combined speech, transcription and cleanup passed", flush=True)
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
