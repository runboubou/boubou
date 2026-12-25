"""Prepare the private Windows speech pipeline before importing its backends."""

import asyncio
import hashlib
import hmac
import json
import logging
import os
import stat
import sys
import sysconfig
import tempfile
from functools import cache
from pathlib import Path
from urllib.parse import parse_qsl

import pocket
import vad
from parakeet import is_reparse_point

# Visual Studio 2026 x64 release DLLs, 14.52.37029.0.
REDIST = {
    "msvcp140.dll": "59d325227321d52b9a523ea401ce6787a5d59f78229a0ff3a6f124e5d3445685",
    "msvcp140_1.dll": "1c6522f4d005539109aa040f063659704bfda94a224142f50942573cfbcf7ec9",
    "vcomp140.dll": "294397f642d824a97de354aa625f993a97f34d729eca1bde56d5a897ae574888",
    "vcruntime140.dll": "eb1ee979bf02324712346e5bdbfc59c785388bc50d18cc2688aae4b0734915a0",
    "vcruntime140_1.dll": "a14b4a42a2c6df04d6d53a8340816023d953406f7f3d94996c7cab30c414ff63",
}

# SHA-256 over the sorted relative names and binary file digests in each pinned zip.
DATA = {
    "taggers/averaged_perceptron_tagger_eng": "23ec4dc45dceb41b05388544caa693adfcec99aa1f4f123fd056b7c7b93048ec",
}


def check_redist(root):
    for name, expected in REDIST.items():
        path = root / name
        info = path.lstat()
        if not stat.S_ISREG(info.st_mode) or is_reparse_point(info):
            raise ValueError(f"Invalid Visual C++ library: {name}")
        with path.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
                raise ValueError(f"Visual C++ SHA-256 mismatch: {name}")


def check_data(root):
    for name, expected in DATA.items():
        directory = root / name
        for path in (root, directory.parent, directory):
            info = path.lstat()
            if not stat.S_ISDIR(info.st_mode) or is_reparse_point(info):
                raise ValueError(f"Invalid NLTK directory: {name}")
        # Python 3.11's rglob can descend into Windows junctions. Check each directory first.
        folders, files = [directory], []
        while folders:
            for path in folders.pop().iterdir():
                info = path.lstat()
                if is_reparse_point(info) or not (stat.S_ISDIR(info.st_mode) or stat.S_ISREG(info.st_mode)):
                    raise ValueError(f"Invalid NLTK file: {name}")
                if stat.S_ISDIR(info.st_mode):
                    folders.append(path)
                else:
                    files.append(path)
        digest = hashlib.sha256()
        for path in sorted(files, key=Path.as_posix):
            digest.update(path.relative_to(directory).as_posix().encode())
            with path.open("rb") as stream:
                digest.update(hashlib.file_digest(stream, "sha256").digest())
        if digest.hexdigest() != expected:
            raise ValueError(f"NLTK SHA-256 mismatch: {name}")


@cache
def _compiler_cache():
    return tempfile.TemporaryDirectory(prefix="boubou-torch-", ignore_cleanup_errors=True)


def _missing(name):
    # speech-to-speech asks for this sentence splitter on import. BouBou has its own and does not ship it.
    if name != "punkt_tab":
        raise LookupError(f"Missing bundled NLTK data: {name}")


def _prepare_torch(root):
    # Even under -I, CPU torch adds user Python and NVIDIA tools directories to the DLL search path.
    os.environ.update(PYTHONUSERBASE=str(root), NVTOOLSEXT_PATH=str(root))
    sysconfig.get_config_vars()["userbase"] = str(root)  # May already be cached.
    os.environ.update(HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1",
                      TORCHINDUCTOR_CACHE_DIR=_compiler_cache().name)


def prepare(*, pocket_dir=None, vad_dir=None):
    if pocket_dir is not None:
        pocket_dir = pocket.verify(pocket_dir)
    if vad_dir is not None:
        silero, graph = vad.verify(vad_dir)
    root = Path(sys.executable).parent
    data = root / "nltk_data"
    check_data(data)
    check_redist(root)
    _prepare_torch(root)
    os.environ["NLTK_DATA"] = str(data)
    # The SDK reads OPENAI_LOG at import. A debug root logger can also
    # expose model inputs and private HTTP details through inherited levels.
    os.environ.pop("OPENAI_LOG", None)
    for name in ("openai", "httpx2", "httpcore2"):
        logging.getLogger(name).setLevel(logging.WARNING)
    import nltk

    # NLTK_DATA alone still searches system and user directories.
    nltk.data.path[:] = [str(data)]
    nltk.download = _missing
    from speech_to_speech import s2s_pipeline

    # speech-to-speech redirects the compiler cache into site-packages on import.
    os.environ["TORCHINDUCTOR_CACHE_DIR"] = _compiler_cache().name
    if pocket_dir is not None:
        pocket.install(pocket_dir)
    if vad_dir is not None:
        vad.install(silero, graph)
    return s2s_pipeline


def speech_app(directory, key, *, voices=None):
    """Build the private, speech-only CPU app from the three pinned Pocket files."""
    directory = Path(directory).absolute()
    prepare(pocket_dir=directory)
    from pocket_tts import TTSModel
    import boubou_pocket_api
    import boubou_voice

    model = TTSModel.load_model(language=pocket.LANGUAGE)
    model.to("cpu")
    if model.sample_rate != 24000 or model.has_voice_cloning is not False:
        raise ValueError("Expected 24 kHz Pocket TTS without voice cloning")
    state = model.get_state_for_audio_prompt(directory / "alba.safetensors")
    if voices is None:
        return boubou_pocket_api.private_app(key, model, state, boubou_voice)
    return boubou_pocket_api.private_app(key, model, state, boubou_voice, voices=voices)


def transcription_app(directory, key):
    """Build the private CPU transcription app from the installed Parakeet files."""
    root = Path(sys.executable).parent
    check_redist(root)
    _prepare_torch(root)
    import torch
    import parakeet
    import boubou_voice

    torch.set_num_threads(2)
    model = parakeet.load_model(Path(directory).absolute())

    def recognize(samples, left):
        # One call takes the whole recording, so it cannot stop once the client has left.
        return model.transcribe(samples).strip(), None

    return boubou_voice._private_transcription_app(key, recognize)


SPEECH_MAX_WAITERS = 8
SPEECH_QUEUE_TIMEOUT = 30
SPEECH_MAX_BODY = 64 * 1024
TRANSCRIPTION_MAX_BODY = 26 * 1024 * 1024
SPEECH_BODY_TIMEOUT = 15


def public_speech_app(private, key, port):
    """Expose the selected speech API on the owner's loopback listener."""
    return _public_selected_app(private, None, key, port)


def public_transcription_app(private, key, port):
    """Expose the selected transcription API on the owner's loopback listener."""
    return _public_selected_app(None, private, key, port)


def public_speech_transcription_app(speech, transcription, key, port):
    """Expose both selected APIs through one admission queue."""
    return _public_selected_app(speech, transcription, key, port)


# The gateway's paths and methods. Unlike the gateway, this API does not look at WebSocket upgrades
# or at a key offered as a WebSocket protocol.
ROUTES = {
    "/v1/capabilities": "GET",
    "/v1/models": "GET",
    "/v1/audio/voices": "GET",
    "/v1/audio/speech": "POST",
    "/v1/audio/transcriptions": "POST",
    "/v1/realtime": "GET",
}


def _public_selected_app(speech, transcription, key, port):
    authority = f"127.0.0.1:{port}".encode("ascii")
    seat = asyncio.Lock()
    admitted = 0

    async def reply(send, status, value, *, extra_headers=()):
        body = json.dumps(value, separators=(",", ":")).encode("utf-8")
        await send({"type": "http.response.start", "status": status, "headers": [
            (b"content-type", b"application/json"), (b"content-length", str(len(body)).encode()),
            (b"cache-control", b"no-store"), *extra_headers,
        ]})
        await send({"type": "http.response.body", "body": body})

    async def error(send, status, code, message, *, extra_headers=()):
        await reply(send, status, {"error": {
            "type": ("rate_limit_error" if code == "queue_full" else
                     "authentication_error" if code == "invalid_api_key" else
                     "server_error" if status >= 500 else "invalid_request_error"),
            "code": code, "param": None, "message": message,
        }}, extra_headers=((b"retry-after", b"1"),) if code == "queue_full" else extra_headers)

    async def dispatch(scope, receive, send):
        nonlocal admitted
        if scope["type"] == "websocket":
            return await send({"type": "websocket.close", "code": 1008})
        if scope["type"] != "http":
            # Neither private factory installs a custom lifespan handler.
            return await (speech if speech is not None else transcription)(scope, receive, send)

        headers = scope["headers"]
        values = lambda name: [v for k, v in headers if k.lower() == name]
        hosts, origins = values(b"host"), values(b"origin")
        if hosts != [authority] or len(origins) > 1 or (
            origins and origins[0] != b"http://" + authority
        ):
            return await error(send, 403, "invalid_request", "Use the local service address.")
        path, method = scope["path"], scope["method"]
        if path not in ROUTES:
            return await error(send, 404, "not_found", "Check the API path and access key.")
        if method != ROUTES[path]:
            return await error(send, 405, "method_not_allowed", "Use the method in the Allow header.",
                               extra_headers=((b"allow", ROUTES[path].encode()),))

        # Count even empty or malformed credentials. A valid key cannot excuse a second one.
        auth = [part for value in values(b"authorization") for part in value.split(b",")]
        in_url = [name for name, _ in parse_qsl(scope.get("query_string", b""), keep_blank_values=True)
                  if name == b"key"]
        if len(auth) + len(in_url) > 1 or values(b"boubou-runner-key"):
            return await error(send, 400, "ambiguous_credentials", "Send the API key only once.")
        if in_url:
            return await error(send, 400, "key_in_url", "Remove the key from the URL. Use a Bearer header.")
        scheme, _, token = (auth or [b""])[0].partition(b" ")
        if scheme.lower() != b"bearer" or not hmac.compare_digest(token.lstrip(b" "), key):
            return await error(send, 401, "invalid_api_key", "Use the service API key.",
                               extra_headers=((b"www-authenticate", b"Bearer"),))

        disabled = ((speech is None and path in ("/v1/audio/voices", "/v1/audio/speech"))
                    or (transcription is None and path == "/v1/audio/transcriptions")
                    or path == "/v1/realtime")
        if disabled:
            label = ("speech and transcription" if speech is not None and transcription is not None
                     else "transcription" if transcription is not None else "speech")
            return await error(send, 400, "unsupported_profile", f"This service only supports {label}.")
        if path == "/v1/models":
            return await reply(send, 200, {"object": "list", "data": [{"id": "boubou", "object": "model",
                                                                        "created": 0, "owned_by": "boubou"}]})
        if path == "/v1/audio/voices":
            return await reply(send, 200, {"voices": [{
                "id": "alba", "name": "Alba", "languages": [{"code": "en", "title": "English"}],
            }]})
        if path == "/v1/capabilities":
            if transcription is not None:
                result = {
                    "object": "boubou.capabilities", "api_version": 1,
                    "state": "busy" if admitted else "idle", "profile": "modular",
                    "profile_id": "pocket-tts:english_2026-10", "model": "boubou",
                    "components": {"stt": "parakeet-tdt-0.6b-v3", "llm": None, "tts": None},
                    "queue": {"max_waiters": SPEECH_MAX_WAITERS,
                              "max_wait_seconds": SPEECH_QUEUE_TIMEOUT},
                    "speech": None, "realtime": None,
                    "transcription": {
                        "ready": True, "input_formats": ["wav", "flac", "ogg", "mp3"],
                        "formats": ["json", "text", "verbose_json"], "stream": False,
                        "language_hint": False, "max_file_bytes": 25 * 1024 * 1024,
                        "max_body_bytes": TRANSCRIPTION_MAX_BODY, "max_seconds": 600,
                    },
                }
                if speech is not None:
                    result["components"]["tts"] = "pocket-tts:english_2026-10"
                    result["speech"] = {
                        "ready": True, "formats": ["wav", "pcm"], "sample_rate_hz": 24000,
                        "stream": True, "strict_voice": True, "voice_selection": False,
                        "default_voice": "alba", "max_input_chars": 4096,
                        "max_body_bytes": SPEECH_MAX_BODY,
                    }
                return await reply(send, 200, result)
            return await reply(send, 200, {
                "object": "boubou.capabilities", "api_version": 1,
                "state": "busy" if admitted else "idle", "profile": "modular",
                "profile_id": "pocket-tts:english_2026-10", "model": "boubou",
                "components": {"stt": None, "llm": None, "tts": "pocket-tts:english_2026-10"},
                "queue": {"max_waiters": SPEECH_MAX_WAITERS,
                          "max_wait_seconds": SPEECH_QUEUE_TIMEOUT},
                "speech": {"ready": True, "formats": ["wav", "pcm"], "sample_rate_hz": 24000,
                           "stream": True, "strict_voice": True, "voice_selection": False,
                           "default_voice": "alba", "max_input_chars": 4096,
                           "max_body_bytes": SPEECH_MAX_BODY},
                "transcription": None, "realtime": None,
            })
        is_transcription = path == "/v1/audio/transcriptions"
        private = transcription if is_transcription else speech

        if admitted >= 1 + SPEECH_MAX_WAITERS:
            return await error(send, 429, "queue_full", "Wait for the current request to finish.")
        admitted += 1
        acquired = False
        try:
            try:
                async with asyncio.timeout(SPEECH_QUEUE_TIMEOUT):
                    await seat.acquire()
                    acquired = True
            except TimeoutError:
                return await error(send, 503, "queue_timeout", "Wait for the current request to finish.")

            body = bytearray()
            try:
                async with asyncio.timeout(SPEECH_BODY_TIMEOUT):
                    while True:
                        message = await receive()
                        if message["type"] == "http.disconnect":
                            return
                        if is_transcription and message["type"] != "http.request":
                            return await error(send, 400, "invalid_request", "Send a complete upload.")
                        chunk = message.get("body", b"")
                        limit = TRANSCRIPTION_MAX_BODY if is_transcription else SPEECH_MAX_BODY
                        if len(body) + len(chunk) > limit:
                            return await error(send, 413, "body_too_large", f"Send at most {limit} bytes.")
                        body.extend(chunk)
                        if not message.get("more_body", False):
                            break
            except TimeoutError:
                return await error(send, 408, "upload_timeout", "Finish the upload within 15 seconds.")

            forwarded = dict(scope)
            forwarded["headers"] = [(k, v) for k, v in headers if k.lower() != b"authorization"]
            forwarded["headers"].append((b"boubou-runner-key", key))
            first = True

            async def replay():
                nonlocal first
                if first:
                    first = False
                    return {"type": "http.request", "body": bytes(body), "more_body": False}
                return await receive()

            return await private(forwarded, replay, send)
        finally:
            if acquired:
                seat.release()
            admitted -= 1

    return dispatch


def serve_speech(sock, stop, directory, key):
    """Run the private speech app until its owner stops this process."""
    _serve_selected(sock, stop, key, lambda: speech_app(directory, key, voices={"alba": None}),
                    public_speech_app, "speech")


def serve_transcription(sock, stop, directory, key):
    """Run the private transcription app until its owner stops this process."""
    _serve_selected(sock, stop, key, lambda: transcription_app(directory, key),
                    public_transcription_app, "transcription")


def serve_speech_transcription(sock, stop, pocket_directory, parakeet_directory, key):
    """Load both models before serving their shared selected API."""
    def make_private():
        transcription = transcription_app(parakeet_directory, key)
        if stop.is_set():
            return None
        speech = speech_app(pocket_directory, key, voices={"alba": None})
        return speech, transcription

    def make_public(apps, key, port):
        return public_speech_transcription_app(*apps, key, port)

    _serve_selected(sock, stop, key, make_private, make_public, "speech and transcription")


def _serve_selected(sock, stop, key, make_private, make_public, service_label):
    if stop.is_set():
        return
    disabled = logging.root.manager.disable
    logging.disable(logging.CRITICAL)
    try:
        private = make_private()
        if stop.is_set():
            return
        app = make_public(private, key, sock.getsockname()[1])
        import uvicorn

        class Server(uvicorn.Server):
            async def on_tick(self, counter):
                if stop.is_set():
                    self.should_exit = True
                return await super().on_tick(counter)

        config = uvicorn.Config(
            app, workers=1, ws="none", proxy_headers=False, forwarded_allow_ips=[],
            log_config=None, access_log=False, server_header=False, timeout_graceful_shutdown=2,
        )
        server = Server(config)
        server.run(sockets=[sock])
        if not stop.is_set() and (not server.started or not server.should_exit):
            raise RuntimeError
    except (Exception, SystemExit):
        raise RuntimeError(f"The Windows {service_label} service failed") from None
    finally:
        logging.disable(disabled)
