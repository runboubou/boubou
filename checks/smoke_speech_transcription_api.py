#!/usr/bin/env python3
"""Exercise the installed public combined speech and transcription service."""

import argparse
import http.client
import sys
from pathlib import Path

import smoke_speech_api as speech
import smoke_transcription_api as shared
from smoke_transcription_api import transcribe

require = shared.require
SmokeError = shared.SmokeError


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--boubou", required=True, type=Path)
    parser.add_argument("--cache", required=True, type=Path)
    parser.add_argument("--wav", required=True, type=Path)
    args = parser.parse_args()
    speech.candidate_platform()
    require(args.boubou.is_absolute() and args.wav.is_absolute(), "executable and WAV paths must be absolute")
    require(shared.regular(args.wav), "WAV must be a regular file")
    with args.wav.open("rb") as file:
        wav = file.read(shared.MAX_WAV + 1)
    require(0 < len(wav) <= shared.MAX_WAV, "invalid WAV size")
    cache = shared.cold_cache(args.cache)
    stt = shared.WHISPER
    print("cold combined launch", flush=True)
    with shared.service(args.boubou, cache, False, api="speech,transcription") as (port, key):
        speech.exercise(port, key, stream=False, stt=stt, installed=False, timeout=shared.START_TIMEOUT)
        pocket = shared.inventory(cache)
        require(len(pocket) == 3, "speech fetched additional models")
        transcribe(port, key, wav, stt, timeout=shared.START_TIMEOUT)
        shared.verify_native(args.boubou, cache, speech.POCKET, stt)
        initial = shared.inventory(cache)
        require(len(initial) == len(pocket) + 1, "transcription fetched additional models")
        require(pocket.items() <= initial.items(), "transcription changed Pocket files")
        print("cold public WAV speech, transcription and route checks passed", flush=True)

    def check_inventory():
        require(shared.inventory(cache) == initial, "model inventory changed")
    check_inventory()
    print("cold public listener released", flush=True)
    print("warm offline combined launch", flush=True)
    with shared.service(args.boubou, cache, True, api="transcription,speech") as (port, key):
        check_inventory()
        speech.exercise(port, key, stream=True, stt=stt)
        check_inventory()
        transcribe(port, key, wav, stt, backend="whisper.cpp")
        check_inventory()
        print("warm public streaming PCM, transcription and route checks passed", flush=True)
    check_inventory()
    print("warm public listener released; model inventory unchanged", flush=True)


if __name__ == "__main__":
    try:
        main()
    except (SmokeError, OSError, ValueError, http.client.HTTPException) as error:
        message = str(error) if isinstance(error, SmokeError) else "local operation failed; check the package, cache and service"
        print(f"combined smoke failed: {message}", file=sys.stderr)
        sys.exit(1)
