#!/usr/bin/env python3
"""Exercise the installed public combined speech and transcription service."""

import argparse
import http.client
import platform
import sys
from pathlib import Path

import smoke_speech_api as speech
import smoke_transcription_api as shared

require = shared.require
SmokeError = shared.SmokeError


def selected_models(manifest, *, platform_name="darwin-arm64"):
    require(platform_name in ("darwin-arm64", "linux-x64"), "unsupported candidate platform")
    pocket = speech.selected_models(manifest)
    stt = (shared.linux_selected_models(manifest) if platform_name == "linux-x64"
           else shared.selected_models(manifest, receipts=True))
    count = 1 if platform_name == "linux-x64" else 10
    require(len(pocket) == 3 and len(stt) == count and not (pocket.keys() & stt.keys()), "combined model inventories overlap or are incomplete")
    return {**pocket, **stt}


def exercise(port, key, wav, *, stream, check_inventory, stt="whisper-large-v3-turbo"):
    shared.json_response(port, "GET", "/v1/capabilities", 401)
    capability = shared.json_response(port, "GET", "/v1/capabilities", 200, key)
    require(capability.get("profile_id") == speech.PROFILE
            and capability.get("components") == {"stt": stt, "llm": None, "tts": speech.PROFILE}
            and capability.get("realtime", False) is None
            and (capability.get("speech") or {}).get("ready") is True
            and (capability.get("transcription") or {}).get("ready") is True,
            "unexpected combined capabilities")
    models = shared.json_response(port, "GET", "/v1/models", 200, key)
    require(any(isinstance(item, dict) and item.get("id") == "boubou" for item in models.get("data", [])), "public model is not listed")
    voices = shared.json_response(port, "GET", "/v1/audio/voices", 200, key)
    require(voices.get("voices") == [{"id": "default", "name": "Alba", "languages": [{"code": "en", "title": "English"}]}], "unexpected voice catalog")
    headers = {"Connection": "Upgrade", "Upgrade": "websocket", "Sec-WebSocket-Version": "13", "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ=="}
    shared.json_response(port, "GET", "/v1/realtime", 401, headers=headers)
    error = shared.json_response(port, "GET", "/v1/realtime", 400, key, headers=headers)
    require((error.get("error") or {}).get("code") == "unsupported_profile", "Realtime returned the wrong error")
    status, _ = shared.http(port, "GET", "/")
    require(status == 404, "phone page is unexpectedly available")
    speech.speech(port, key, stream=stream)
    check_inventory()
    shared.transcribe(port, key, wav)
    check_inventory()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--boubou", required=True, type=Path)
    parser.add_argument("--cache", required=True, type=Path)
    parser.add_argument("--wav", required=True, type=Path)
    parser.add_argument("--platform", choices=("darwin-arm64", "linux-x64"), default="darwin-arm64")
    args = parser.parse_args()
    if args.platform == "linux-x64":
        require(sys.platform == "linux" and platform.machine() == "x86_64", "Linux x86-64 is required")
    else:
        require(sys.platform == "darwin" and platform.machine() == "arm64", "Apple Silicon macOS is required")
    require(args.boubou.is_absolute() and args.wav.is_absolute(), "executable and WAV paths must be absolute")
    require(shared.regular(args.wav), "WAV must be a regular file")
    with args.wav.open("rb") as file:
        wav = file.read(shared.MAX_WAV + 1)
    require(0 < len(wav) <= shared.MAX_WAV, "invalid WAV size")
    qwen = args.boubou.resolve(strict=True).parent / "qwen"
    expected = selected_models(shared.read_json(qwen / "models.json"), platform_name=args.platform)
    cache = shared.cold_cache(args.cache, shared.selected_runner(qwen, args.platform), platform=args.platform)
    linux = args.platform == "linux-x64"
    stt = "parakeet-tdt-0.6b-v3" if linux else "whisper-large-v3-turbo"
    print("cold combined launch", flush=True)
    with shared.service(args.boubou, cache, False, profile=speech.PROFILE, api="speech,transcription") as (port, key):
        initial = speech.inventory(cache, expected)
        print("cold inventory: " + ("3 Pocket and 1 Parakeet" if linux else "3 Pocket and 10 Whisper") + " model files verified", flush=True)
        def check_inventory():
            require(speech.inventory(cache, expected) == initial, "model inventory changed")
        exercise(port, key, wav, stream=False, check_inventory=check_inventory, stt=stt)
        print("cold public WAV speech, transcription and route checks passed", flush=True)
    check_inventory()
    print("cold public listener released", flush=True)
    print("warm offline combined launch", flush=True)
    with shared.service(args.boubou, cache, True, profile=speech.PROFILE, api="transcription,speech") as (port, key):
        check_inventory()
        exercise(port, key, wav, stream=True, check_inventory=check_inventory, stt=stt)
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
