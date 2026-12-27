#!/usr/bin/env python3
"""Run the public service from an empty cache with no inference workers or Python on PATH."""

import io
import json
from pathlib import Path
import sys
import tempfile
from urllib.parse import urlencode
import wave

from smoke_transcription_api import json_response, require, service


def registration(port, key, readers):
    """Grant and revoke a synthetic recording while offline."""
    model, binding = readers[0]
    sample = io.BytesIO()
    with wave.open(sample, "wb") as audio:
        audio.setparams((1, 2, 24000, 0, "NONE", "not compressed"))
        audio.writeframes(b"\x00\x10\x00\xf0" * 36000)
    fields = {"model": model, "backend": binding["id"], "language": binding["reference_language_codes"][0],
              "text": "Test voice."}
    path = "/v1/audio/voices"
    headers = {"Content-Type": "multipart/form-data; boundary=voice"}

    def enroll(status):
        body = b"".join(f'--voice\r\nContent-Disposition: form-data; name="{k}"\r\n\r\n{v}\r\n'.encode()
                        for k, v in fields.items())
        body += (b'--voice\r\nContent-Disposition: form-data; name="file"; filename="voice.wav"\r\n\r\n'
                 + sample.getvalue() + b"\r\n--voice--\r\n")
        return json_response(port, "POST", path, status, key, body, headers)

    require(enroll(400)["error"]["code"] == "consent_required", "voice consent was not enforced")
    fields["consent"] = "true"
    grant = enroll(201)
    require(grant["model"] == model and grant["voice_key"] and grant["id"], "incomplete voice grant")
    owner = {"Boubou-Voice-Key": grant["voice_key"]}
    route = f"{path}/{grant['id']}"

    def denied(reader, auth):
        payload = json.dumps({"model": reader, "voice": grant["id"], "input": "Hello."}).encode()
        result = json_response(port, "POST", "/v1/audio/speech", 403, key, payload,
                               {**auth, "Content-Type": "application/json"})
        require(result["error"]["code"] == "voice_access_denied", "unexpected voice error")

    denied(model, {})
    second = enroll(201)
    other_key = {"Boubou-Voice-Key": second["voice_key"]}
    denied(model, other_key)
    json_response(port, "DELETE", route, 403, key, headers=other_key)
    json_response(port, "DELETE", f"{path}/{second['id']}", 200, key, headers=other_key)
    for other, _ in readers:
        if other != model:
            denied(other, owner)
    json_response(port, "DELETE", route, 403, key)
    json_response(port, "DELETE", route + "?backend=other", 400, key, headers=owner)
    require(json_response(port, "DELETE", route, 200, key, headers=owner)["deleted"], "revocation failed")
    denied(model, owner)
    json_response(port, "DELETE", route, 403, key, headers=owner)


def voices(port, key, model):
    offer = model["operations"].get("speech")
    if not offer:
        return
    require(offer["backends"][0]["id"] == offer["default_backend"], "unexpected speech backend order")
    for binding in offer["backends"]:
        require(binding["sample_rate_hz"] == 24000 and binding["channels"] == 1
                and type(binding["incremental"]) is bool, "missing speech output properties")
        if binding.get("voice_registration"):
            require(binding["reference_language_codes"] and "voices" not in binding, "invalid private speech metadata")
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
            for model in models["data"]:
                voices(port, key, model)
            readers = [(m["id"], b) for m in models["data"] for b in
                       m["operations"].get("speech", {}).get("backends", []) if b.get("voice_registration")]
            require(readers, "no reference voices available")
            registration(port, key, readers)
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
    print("Offline discovery, voices, Realtime selection and Earshot passed; listener released")


if __name__ == "__main__":
    probe(Path(sys.argv[1]))
