#!/usr/bin/env python3
"""Run the public service from an empty cache with no inference workers or Python on PATH."""

import io
from pathlib import Path
import sys
import tempfile
from urllib.parse import urlencode
import wave

from smoke_transcription_api import json_response, require, service


def reference(port, key, model, binding, *, valid_mp3=False):
    """Probe a broken WAV or three seconds of silent MP3 with an empty cache."""
    fields = {"model": model, "backend": binding["id"], "input": "Read this.",
              "language": binding["reference_language_codes"][0], "reference_text": "Test voice."}
    body = b"".join(f'--voice\r\nContent-Disposition: form-data; name="{k}"\r\n\r\n{v}\r\n'.encode()
                    for k, v in fields.items())
    body += b'--voice\r\nContent-Disposition: form-data; name="file"; filename="sample.wav"\r\n\r\n'
    headers = {"Content-Type": "multipart/form-data; boundary=voice"}
    body += (bytes.fromhex("fffb94c0") + bytes(380)) * 125 if valid_mp3 else b"RIFF"
    body += b"\r\n--voice--\r\n"
    error = json_response(port, "POST", "/v1/audio/speech", 503 if valid_mp3 else 400, key, body, headers)["error"]
    if valid_mp3:
        # The worker pool checks host memory before looking for the offline model.
        require(error["code"] in ("insufficient_capacity", "missing_files", "runner_unavailable"),
                f"unexpected model preparation error for MP3: {error['code']}")
    else:
        require(error["code"] == "invalid_audio" and error["param"] == "file", "unexpected reference refusal")


def voices(port, key, model):
    offer = model["operations"].get("speech")
    if not offer:
        return
    require(offer["backends"][0]["id"] == offer["default_backend"], "unexpected speech backend order")
    for binding in offer["backends"]:
        require(binding["sample_rate_hz"] == 24000 and binding["channels"] == 1
                and type(binding["incremental"]) is bool, "missing speech output properties")
        if binding.get("reference_language_codes"):
            require("voices" not in binding and "default_voice" not in binding, "unexpected built-in voices")
            reference(port, key, model["id"], binding)
            continue
        query = urlencode({"model": model["id"], "backend": binding["id"]})
        entries = json_response(port, "GET", f"/v1/audio/voices?{query}", 200, key, backend=binding["id"])["voices"]
        ids = [v["id"] for v in entries]
        require(ids == binding["voices"] and len(set(ids)) == len(ids)
                and binding["default_voice"] in ids, "missing or repeated built-in voice")
        languages = set()
        for entry in entries:
            codes = [language["code"] for language in entry["languages"]]
            require(codes and all(codes) and len(set(codes)) == len(codes), "invalid voice language list")
            languages.update(codes)
        require(languages == set(binding["language_codes"]), "voice and model languages disagree")


def probe(executable):
    with tempfile.TemporaryDirectory(prefix="boubou-service-") as directory:
        cache = Path(directory).resolve() / "cache"
        with service(executable.resolve(strict=True), cache, True, api=None, cwd=directory) as (port, key):
            json_response(port, "GET", "/v1/models", 401)
            models = json_response(port, "GET", "/v1/models", 200, key)
            ids = [model["id"] for model in models["data"]]
            require("earshot:1.2" in ids and "whisper-base" in ids, "missing native models")
            references = [(model["id"], binding) for model in models["data"]
                          for binding in model["operations"].get("speech", {}).get("backends", [])
                          if binding.get("reference_language_codes")]
            require(references, "no reference models available")
            for model in models["data"]:
                voices(port, key, model)
            capabilities = json_response(port, "GET", "/v1/capabilities", 200, key)
            require(capabilities["api_version"] == 3 and "voice_registration" not in capabilities,
                    "unexpected API revision")
            require(capabilities["speech"]["reference_input_formats"] == ["wav", "flac", "mp3", "ogg", "m4a"]
                    and capabilities["speech"]["formats"] == ["wav", "pcm"], "unexpected speech formats")
            require(capabilities["realtime"]["max_message_bytes"] == 2 << 20, "unexpected Realtime message limit")
            json_response(port, "POST", "/v1/audio/voices", 405, key)
            json_response(port, "DELETE", "/v1/audio/voices/old", 404, key)
            headers = {"Connection": "Upgrade", "Upgrade": "websocket",
                       "Sec-WebSocket-Version": "13", "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ=="}
            endpoint = "/v1/realtime?stt=whisper-base&stt_backend=unavailable"
            refusal = json_response(port, "GET", endpoint, 400, key, headers=headers)["error"]
            require(refusal["code"] == "unsupported_backend" and refusal["param"] == "stt_backend",
                    "Realtime did not reject the backend before upgrade")
            data = io.BytesIO()
            with wave.open(data, "wb") as audio:
                audio.setparams((1, 2, 16000, 0, "NONE", "not compressed"))
                audio.writeframes(bytes(32000))
            payload = (b'--b\r\nContent-Disposition: form-data; name="model"\r\n\r\nearshot:1.2\r\n'
                       b'--b\r\nContent-Disposition: form-data; name="file"; filename="silence.wav"\r\n\r\n'
                       + data.getvalue() + b"\r\n--b--\r\n")
            detected = json_response(port, "POST", "/v1/audio/detections", 200, key, payload,
                                     {"Content-Type": "multipart/form-data; boundary=b"}, backend="earshot")
            require(detected == {"model": "earshot:1.2", "segments": []}, "unexpected silence result")
            require(not (cache / "qwen").exists(), "discovery or detection prepared a model")
            reference(port, key, *references[0], valid_mp3=True)
    print("Offline discovery, voices, Realtime selection and Earshot passed; listener released")


if __name__ == "__main__":
    probe(Path(sys.argv[1]))
