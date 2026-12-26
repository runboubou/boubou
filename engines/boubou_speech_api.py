"""Private worker channel and speech endpoint used by the Mac voice editor and Python readers."""

import hashlib
import json
import os
import re
from contextlib import contextmanager
from pathlib import Path


def private_channel():
    """Consume the launcher's pipe before loading models or starting llama.cpp."""
    import socket

    try:
        with os.fdopen(int(os.environ.pop("BOUBOU_RUNNER_FD")), "rb") as pipe:
            key = pipe.read(65)
        listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
        listener.set_inheritable(False)
        if (re.fullmatch(b"[0-9a-f]{64}", key) and listener.family == socket.AF_INET
                and listener.type == socket.SOCK_STREAM and listener.getsockname()[0] == "127.0.0.1"
                and listener.getsockname()[1]):
            return listener, key
        listener.close()
    except (KeyError, TypeError, ValueError, OverflowError, OSError):
        pass
    raise RuntimeError("Cannot open the private voice channel. Start the model with Boubou.")


@contextmanager
def exit_on_term(work=None):
    """End the process at once on SIGTERM, after removing its temporary folder `work`.

    An import can swallow a SystemExit from a signal handler and go on, as NumPy's does."""
    import shutil
    import signal

    def stop(number, frame):
        if work:
            shutil.rmtree(work, ignore_errors=True)
        os._exit(128 + number)

    previous = signal.signal(signal.SIGTERM, stop)
    try:
        yield
    finally:
        signal.signal(signal.SIGTERM, previous)


def runner_access(key):
    """Check the raw header list before FastAPI reads a body or claims a session."""
    from hmac import compare_digest

    def protect(app):
        async def dispatch(scope, receive, send):
            if scope["type"] in ("http", "websocket"):
                name = b"boubou-runner-key"
                given = [value for field, value in scope["headers"] if field.lower() == name]
                if len(given) != 1 or not compare_digest(given[0], key):
                    if scope["type"] == "websocket":
                        return await send({"type": "websocket.close", "code": 1008})
                    await send({"type": "http.response.start", "status": 403,
                                "headers": [(b"content-length", b"0")]})
                    return await send({"type": "http.response.body", "body": b""})
                scope["headers"] = [(k, v) for k, v in scope["headers"] if k.lower() != name]
            return await app(scope, receive, send)
        return dispatch
    return protect


# Seconds a reading may go without new audio before the runner gives up. The gateway cannot see
# this progress before a reply starts.
INFERENCE_IDLE = 300


class Stalled(RuntimeError):
    """The voice made no progress for INFERENCE_IDLE seconds."""


# Seconds an admitted request waits for an earlier conversation or reading to release the voice.
IDLE_PATIENCE = 10


class Unsettled(RuntimeError):
    """The voice was still in use after IDLE_PATIENCE seconds."""


class VoiceUnavailable(RuntimeError):
    """The shared voice was withdrawn, or one of its files changed or cannot be read."""


class Shared:
    """The private voice that the person shares through this worker, as both files were when Boubou started it.

    Only the voice's thread opens and closes it. After one failure, or once the person withdraws it, it stays
    `gone`. While it is `kept`, something of it can be in memory or on the disk. No error names a file."""

    def __init__(self, pinned, work):
        self.id, self.code, self.language = pinned["id"], pinned["code"], pinned["language"]
        self.files = pinned["files"]
        # The voice looks its recording up by the resolved path. macOS keeps temporary files behind a link.
        self.copy = Path(work).resolve() / "shared.wav"
        self.clone, self.kept, self.gone = None, False, False

    def open(self):
        """Return a copy of the recording, its words and its language, if both files are still the same.

        The copy holds the bytes that were checked, so it is the same voice until `close`."""
        # Before looking at `gone`. Whoever sets `gone` and then sees nothing kept knows that nothing follows.
        self.kept = True
        try:
            if self.gone:
                raise VoiceUnavailable
            for file in self.files:
                now = os.lstat(file["path"])
                if file["version"] != [now.st_ino, now.st_size, *divmod(now.st_mtime_ns, 10**9),
                                       *divmod(now.st_ctime_ns, 10**9)]:
                    raise VoiceUnavailable
            if not self.clone:
                recording, words = (Path(file["path"]).read_bytes() for file in self.files)
                if [hashlib.sha256(read).hexdigest() for read in (recording, words)] != [
                        file["sha256"] for file in self.files]:
                    raise VoiceUnavailable
                with open(os.open(self.copy, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as copy:
                    copy.write(recording)
                self.clone = str(self.copy), json.loads(words)["text"], self.code
            return self.clone
        except Exception:
            self.gone = True
            raise VoiceUnavailable from None

    def close(self, cleared):
        """Forget the words and delete the copy. `cleared` says whether the models forgot the voice too."""
        self.clone = None
        try:
            self.copy.unlink(missing_ok=True)
        except OSError:
            cleared = False
        if cleared:
            self.kept = False
        else:
            # Never read again what cannot be cleared.
            self.gone = True


def register_idle(app, wait_for_idle):
    """Confirm to the gateway that the last owner's work is over. `wait_for_idle` waits up to
    IDLE_PATIENCE seconds and says whether it is. Only the gateway can ask: it never relays this path.
    """
    import asyncio

    from fastapi import Response

    @app.get("/private/idle")
    async def idle():
        return Response(status_code=204 if await asyncio.to_thread(wait_for_idle) else 503)


def _only(*values):
    """Accept these JSON values alone. A boolean is not a number."""
    return lambda value: not isinstance(value, bool) and value in values


def _blank(value):
    return isinstance(value, str) and not value.strip()


def _hint(value):
    return _blank(value) or value == "auto"


# Reading controls that no voice applies: the field, the test and what it accepts. An absent or null field passes.
SPEECH_RULES = (
    ("language", _hint, '"auto", blank or omitted'),
    ("lang_code", _hint, '"auto", blank or omitted'),
    ("emotion", _blank, "blank or omitted"),
    ("style", _blank, "blank or omitted"),
    ("sample_rate", _only(24000), "24000 or omitted"),
    ("volume", _only(1), "1 or omitted"),
    ("pitch", _only(0), "0 or omitted"),
    ("temperature", _only(), "omitted"),
    ("top_p", _only(), "omitted"),
    ("seed", _only(), "omitted"),
)


def register_speech(app, voices, pcm, *, invalid, departed, wait_for_idle, readable=lambda text: True,
                    shared=None, backend=None):
    import asyncio
    import math
    import struct
    from contextlib import aclosing

    from fastapi import Request
    from fastapi.responses import StreamingResponse
    from starlette.requests import ClientDisconnect

    default = next(iter(voices))
    # A reading takes at most this many Unicode code points.
    MAX_INPUT_CHARS = 4096

    def unsettled():
        return invalid(None, f"The voice was still finishing earlier work after a {IDLE_PATIENCE}-second wait. "
                       "Try again later.", "runner_unavailable", 503)

    def unavailable():
        return invalid("voice", "This voice is no longer available. Choose another from /v1/audio/voices.",
                       "voice_unavailable", 409)

    def wav_header(size):
        # A live WAV has no final length yet. Readers play it through the end of the HTTP body.
        riff, data = (0xffffffff, 0xffffffff) if size is None else (36 + size, size)
        return struct.pack("<4sI8sIHHIIHH4sI", b"RIFF", riff, b"WAVEfmt ", 16, 1, 1,
                           24000, 48000, 2, 16, b"data", data)

    class Speech(StreamingResponse):
        def __init__(self, chunks, wanted, stream):
            super().__init__(chunks, media_type=f"audio/{wanted}")
            self.streaming = stream

        # Starlette cancels this task on disconnect, even before the first sound.
        # Wait for audio before committing a 200, and close the generator on a failed send.
        async def stream_response(self, send):
            async with aclosing(self.body_iterator) as chunks:
                error, first = None, b""
                try:
                    if self.streaming:
                        first = await anext(chunks, b"")
                    else:
                        first = b"".join([part async for part in chunks])
                except Unsettled:
                    error = unsettled()
                except VoiceUnavailable:
                    error = unavailable()
                except Stalled:
                    error = invalid(None, f"The voice made no progress for {INFERENCE_IDLE} seconds. "
                                    "Ask the owner to check the voice model.", "runner_timeout", 504)
                except Exception:
                    pass
                if not first:
                    error = error or invalid(None, "The reading failed. Check the voice model before trying "
                                             "again.", "inference_failed", 500)
                    await send({"type": "http.response.start", "status": error.status_code,
                                "headers": error.raw_headers})
                    return await send({"type": "http.response.body", "body": error.body})
                if self.media_type == "audio/wav":
                    first = wav_header(None if self.streaming else len(first)) + first
                if not self.streaming:
                    self.headers["content-length"] = str(len(first))

                async def body():
                    yield first
                    try:
                        async for part in chunks:
                            yield part
                    except Exception:
                        # Let the server close the connection without a final chunk.
                        raise RuntimeError("The reading failed.") from None

                self.body_iterator = body()
                await super().stream_response(send)

    @app.post("/v1/audio/speech")
    async def speech(request: Request):
        media = request.headers.get("content-type", "").partition(";")[0].strip().lower()
        if not re.fullmatch(r"application/(?:[^/,\s]+\+)?json", media):
            return invalid(None, "Send speech with Content-Type: application/json.", "unsupported_media_type", 415)
        # A dict would silently discard repeated controls. Only the outer
        # object selects a voice, whatever fields SDK metadata may contain.
        # json.loads would also detect UTF-16 and UTF-32.
        def finite(value):
            # A loop, because the parser accepts lists nested deeper than a recursive check can go.
            left = [value]
            while left:
                value = left.pop()
                if isinstance(value, float) and not math.isfinite(value):
                    return False
                if isinstance(value, tuple):
                    left.extend(item for _, item in value)
                elif isinstance(value, list):
                    left.extend(value)
            return True

        try:
            body = (await request.body()).decode("utf-8")
            pairs = json.loads(body, object_pairs_hook=tuple)
        except ClientDisconnect:
            return departed()
        except (ValueError, RecursionError):
            pairs = None
        if not isinstance(pairs, tuple):
            return invalid(None, "Send a JSON object encoded as UTF-8.")
        fields = {}
        for key, value in pairs:
            if key in fields:
                return invalid(key, f"Send {key} only once.")
            # NaN, Infinity and numbers like 1e999 that overflow to infinity.
            if not finite(value):
                return invalid(key, f"Send only finite numbers in {key}.")
            fields[key] = value
        text = fields.get("input")
        if text is None and "input" not in fields:
            return invalid("input", "Put the text to read in input.", "invalid_input")
        if not isinstance(text, str):
            return invalid("input", "Put the text to read in input as a string.")
        if not text.strip():
            return invalid("input", "Put the text to read in input.", "invalid_input")
        if len(text) > MAX_INPUT_CHARS:
            return invalid("input", f"Send at most {MAX_INPUT_CHARS} characters in input.",
                           "input_too_long", 413)
        if any("\ud800" <= c <= "\udfff" for c in text):
            return invalid("input", "Send input as valid Unicode text.", "invalid_input")
        if not readable(text):
            return invalid("input", "This voice cannot read the writing system of this text.", "invalid_input")
        wanted = fields.get("response_format", "wav")
        if not isinstance(wanted, str):
            return invalid("response_format", "Set response_format to wav or pcm.")
        if wanted not in ("wav", "pcm"):
            return invalid("response_format", "Set response_format to wav or pcm.", "invalid_format")
        stream = fields.get("stream", False)
        if not isinstance(stream, bool):
            return invalid("stream", "Set stream to true or false.")
        if not isinstance(fields.get("model", ""), str):
            return invalid("model", "Set model to boubou or omit it.")
        # These controls would change the reading, so refuse them instead of ignoring them.
        speed, instructions = fields.get("speed", 1), fields.get("instructions", "")
        if isinstance(speed, bool) or not isinstance(speed, (int, float)):
            return invalid("speed", "Set speed to 1 or omit it.")
        if speed != 1:
            return invalid("speed", "Only speed 1 is supported.", "unsupported_parameter")
        if not isinstance(instructions, str):
            return invalid("instructions", "Omit instructions.")
        if instructions.strip():
            return invalid("instructions", "Speech instructions are not supported.", "unsupported_parameter")
        stream_format = fields.get("stream_format", "audio")
        if not isinstance(stream_format, str):
            return invalid("stream_format", "Omit stream_format or set it to audio.")
        if stream_format != "audio":
            return invalid("stream_format", "Use stream: true for audio streaming.", "unsupported_parameter")
        for field, accepts, expected in SPEECH_RULES:
            value = fields.get(field)
            if value is not None and not accepts(value):
                return invalid(field, f"{field} must be {expected}.", "unsupported_parameter")

        name, strict = fields.get("voice", ""), fields.get("strict_voice", False)
        if not isinstance(name, str):
            return invalid("voice", "Set voice to a listed ID string.")
        if not isinstance(strict, bool):
            return invalid("strict_voice", "Set strict_voice to true or false.")
        selected = name.lower() if name.isascii() else ""
        # The gateway sends this header for clients with the key. To others the ID is unknown.
        sharing = request.headers.get("boubou-shared-voice")
        if shared and selected == shared.id and sharing == "live":
            if shared.gone:
                return unavailable()
            speaker = shared.id
        elif selected not in voices:
            if strict:
                return invalid("voice", "Choose a listed voice.", "voice_not_found")
            # Keep the startup language as well as its speaker on fallback.
            selected, speaker = default, None
        elif selected == "default":
            # This ID denotes the configured voice, even for an external model.
            speaker = None
        else:
            speaker = voices[selected]
        await asyncio.to_thread(wait_for_idle)
        response = Speech(pcm(text, speaker), wanted, stream)
        response.headers["Boubou-Voice"] = selected
        if backend:
            response.headers["Boubou-Backend"] = backend
        return response
