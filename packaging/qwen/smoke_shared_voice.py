#!/usr/bin/env python3
"""Share a cloned voice from the installed Apple Silicon package, and read with it over the public API."""

import argparse
import contextlib
import http.client
import io
import json
import os
import re
import signal
import socket
import struct
import subprocess
import sys
import time
import wave
from pathlib import Path
from tempfile import TemporaryDirectory

import smoke_transcription_api as api

PROFILE = "qwen3-tts:0.6b-customvoice"
NAME = "smoke-private"
# What the clone says. Qwen3-TTS needs real speech to clone: a tone can come out silent.
WORDS = "Good evening, everybody. The garden is quiet tonight, and the long table is set for eight people."
SHARING = re.compile(r"Sharing a private voice as (shared-[0-9a-f]{8}) \(English, read by Qwen3-TTS\)\.")
require, SmokeError = api.require, api.SmokeError


@contextlib.contextmanager
def serve(executable, folder, *options):
    """Run `boubou serve` on a terminal and yield its port, its key and a function that returns what it wrote."""
    with socket.socket() as free:
        free.bind(("127.0.0.1", 0))
        port = free.getsockname()[1]
    env = dict(os.environ, BOUBOU_NO_UPDATE_CHECK="1", BOUBOU_UPDATE_CHECKED="1")
    keyboard, terminal = os.openpty()
    try:
        with open(folder / "log", "w+b") as log:
            process = subprocess.Popen(
                [str(executable), "--voices-dir", str(folder / "voices"), "serve", PROFILE, "--require-key",
                 "--local", "--port", str(port), *options],
                stdin=terminal, stdout=log, stderr=log, env=env, start_new_session=True)
            wrote = lambda: (folder / "log").read_text("utf-8", "replace")
            try:
                deadline = time.monotonic() + api.START_TIMEOUT
                while "Ready. " not in wrote():
                    require(process.poll() is None, "service failed before it was ready")
                    require(time.monotonic() < deadline, "startup timed out")
                    time.sleep(0.5)
                yield port, api.private_key(Path(env["BOUBOU_HOME"])), wrote
                require(process.poll() is None, "service exited before shutdown")
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=api.STOP_TIMEOUT)
                    except subprocess.TimeoutExpired:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.wait()
                        raise SmokeError("service required SIGKILL during cleanup") from None
    finally:
        os.close(keyboard)
        os.close(terminal)


def read(port, key, text, voice, status=200):
    """Return the WAV of a reading, or the error if `status` names one."""
    body = json.dumps({"input": text, "voice": voice, "response_format": "wav", "strict_voice": True}).encode()
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=api.HTTP_TIMEOUT)
    try:
        connection.request("POST", "/v1/audio/speech", body=body, headers={
            "Authorization": f"Bearer {key}", "Content-Type": "application/json"})
        response = connection.getresponse()
        data = response.read()
    finally:
        connection.close()
    require(response.status == status, f"a reading answered {response.status} instead of {status}")
    if status != 200:
        return json.loads(data)["error"]
    require(response.getheader("Boubou-Voice") == voice, "another voice read the text")
    with wave.open(io.BytesIO(data), "rb") as wav:
        frames = wav.readframes(wav.getnframes())
    require(any(abs(sample) > 1000 for sample, in struct.iter_unpack("<h", frames)), "the reading is silent")
    return data


def voices(port, key):
    return api.json_response(port, "GET", "/v1/audio/voices", 200, key)["voices"]


def check(executable):
    # The temporary folder is behind a link on macOS. The library is not.
    with TemporaryDirectory() as directory:
        folder = Path(directory).resolve()
        library = folder / "voices"
        library.mkdir(mode=0o700)
        with serve(executable, folder) as (port, key, _):
            public = voices(port, key)
            recording = read(port, key, WORDS, "ryan")
        clone = library / f"{NAME}.wav"
        clone.write_bytes(recording)
        (library / f"{NAME}.json").write_text(json.dumps({"text": WORDS, "language": "en"}))
        print("recorded a voice to clone", flush=True)

        with serve(executable, folder, "--share-voice", NAME) as (port, key, wrote):
            deadline = time.monotonic() + 10
            while not (sharing := SHARING.search(wrote())) and time.monotonic() < deadline:
                time.sleep(0.1)
            require(sharing is not None, "the terminal does not say what it shares")
            shared = sharing[1]
            api.json_response(port, "GET", "/v1/audio/voices", 401)
            require(voices(port, key) == [*public, {
                "id": shared, "name": "Shared voice", "languages": [{"code": "en", "title": "English"}],
            }], "unexpected voice list")
            sentence = "Hello. Dinner is ready."
            for _ in range(2):
                api.transcribe(port, key, read(port, key, sentence, shared))
            read(port, key, sentence, "ryan")
            print("the shared voice read a sentence, and transcription understood it", flush=True)
            clone.write_bytes(recording[:-2] + b"\1\0")
            for _ in range(2):
                error = read(port, key, sentence, shared, 409)
                require(error["code"] == "voice_unavailable", "a changed voice returned the wrong error")
            api.transcribe(port, key, read(port, key, sentence, "ryan"))
            for private in (NAME, str(library), WORDS):
                require(private not in wrote(), "the terminal shows something private")
        print("a changed recording ended the sharing, and other readings and transcription went on", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("boubou", type=Path, help="the installed boubou executable; BOUBOU_HOME names its cache")
    check(parser.parse_args().boubou)


if __name__ == "__main__":
    try:
        main()
    except (SmokeError, OSError, ValueError, http.client.HTTPException) as error:
        print(f"shared voice smoke failed: {error}", file=sys.stderr)
        sys.exit(1)
