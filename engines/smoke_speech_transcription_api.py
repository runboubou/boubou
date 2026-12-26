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


def linux_models(manifest):
    pocket = speech.selected_models(manifest)
    stt = shared.linux_selected_models(manifest)
    require(not (pocket.keys() & stt.keys()), "combined model inventories overlap")
    return {**pocket, **stt}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--boubou", required=True, type=Path)
    parser.add_argument("--cache", required=True, type=Path)
    parser.add_argument("--wav", required=True, type=Path)
    parser.add_argument("--platform", choices=("darwin-arm64", "linux-x64"), default="darwin-arm64")
    args = parser.parse_args()
    require(args.platform == speech.candidate_platform(), "candidate does not match this host")
    require(args.boubou.is_absolute() and args.wav.is_absolute(), "executable and WAV paths must be absolute")
    require(shared.regular(args.wav), "WAV must be a regular file")
    with args.wav.open("rb") as file:
        wav = file.read(shared.MAX_WAV + 1)
    require(0 < len(wav) <= shared.MAX_WAV, "invalid WAV size")
    if args.platform == "linux-x64":
        qwen = args.boubou.resolve(strict=True).parent / "qwen"
        expected = linux_models(shared.read_json(qwen / "models.json"))
        cache = shared.cold_cache(args.cache, shared.read_json(qwen / "runtime.json"), platform=args.platform)
        pocket_files = {path: expected[path] for path in speech.EXPECTED}
        stt = "parakeet-tdt-0.6b-v3"
    else:
        expected = pocket_files = None
        cache = shared.cold_cache(args.cache)
        stt = shared.WHISPER
    print("cold combined launch", flush=True)
    with shared.service(args.boubou, cache, False, profile=None, api="speech,transcription") as (port, key):
        speech.exercise(port, key, stream=False, stt=stt, installed=False, timeout=shared.START_TIMEOUT)
        pocket = speech.inventory(cache, pocket_files)
        require(len(pocket) == len(speech.EXPECTED), "speech fetched additional models")
        transcribe(port, key, wav, stt, timeout=shared.START_TIMEOUT)
        if expected is None:
            shared.verify_native(args.boubou, cache, speech.PROFILE, stt)
        initial = speech.inventory(cache, expected)
        require(len(initial) == len(pocket) + 1, "transcription fetched additional models")
        require(pocket.items() <= initial.items(), "transcription changed Pocket files")
        print("cold public WAV speech, transcription and route checks passed", flush=True)

    def check_inventory():
        require(speech.inventory(cache, expected) == initial, "model inventory changed")
    check_inventory()
    print("cold public listener released", flush=True)
    print("warm offline combined launch", flush=True)
    with shared.service(args.boubou, cache, True, profile=None, api="transcription,speech") as (port, key):
        check_inventory()
        speech.exercise(port, key, stream=True, stt=stt)
        check_inventory()
        transcribe(port, key, wav, stt, backend="whisper.cpp" if stt == shared.WHISPER else None)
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
