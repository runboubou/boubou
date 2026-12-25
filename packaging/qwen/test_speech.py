"""Drive the packaged HTTP handler and the pipeline's real queues without loading weights."""

import asyncio
import io
import json
import logging
import os
import runpy
import sys
import time
import wave
from concurrent.futures import ThreadPoolExecutor
from contextlib import redirect_stdout
from functools import partial
from pathlib import Path
from queue import Queue
from tempfile import TemporaryDirectory
from threading import Event, Thread
from types import ModuleType, SimpleNamespace
from unittest.mock import Mock, patch

os.environ.setdefault("NLTK_DATA", str(Path(sys.executable).resolve().parents[1] / "nltk_data"))

import numpy as np
import soundfile
from rich.color import ColorSystem
from speech_to_speech.api.openai_realtime import server
from speech_to_speech.pipeline import AUDIO_RESPONSE_DONE, CancelScope, EndOfResponse, TTSInput
from speech_to_speech.pipeline.console import console
from speech_to_speech.pipeline.events import ResponseFailedEvent
from speech_to_speech.pipeline.messages import Transcription, TranscriptionFailure, VADAudio
from speech_to_speech.STT.base_stt_handler import BaseSTTHandler
from speech_to_speech.STT.mlx_audio_whisper_handler import MLXAudioWhisperSTTHandler
from speech_to_speech.STT.whisper_stt_handler import WhisperSTTHandler
from speech_to_speech.TTS.kitten_tts_handler import KittenTTSHandler
from speech_to_speech.TTS.qwen3_tts_handler import Qwen3TTSHandler

RUNNER_KEY = b"a" * 64


def check_transcript():
    cases = ("Keep [bold]x[/bold] as written.", "Keep [/red] as written.", "Keep :smile: as written.")
    failures = []
    output = io.StringIO()
    with patch.object(console, "_file", output), patch.object(console, "quiet", False), \
            patch.object(console, "_width", 1000), patch.object(console, "_color_system", None):
        for color, role in (("yellow", "USER"), ("green", "ASSISTANT")):
            for text in cases:
                output.seek(0)
                output.truncate()
                console.print(f"[{color}]{role}: {text}")
                actual = output.getvalue()
                expected = f"{role}: {text}\n"
                if actual != expected:
                    failures.append((role, text, expected, actual))
    assert not failures, failures

    with patch.dict(os.environ, {"TERM": "xterm"}), patch.object(console, "_file", output), \
            patch.object(console, "quiet", False), patch.object(console, "no_color", False), \
            patch.object(console, "_width", 1000), patch.object(console, "_force_terminal", True), \
            patch.object(console, "_color_system", ColorSystem.STANDARD):
        for color, code, role in (("yellow", "33", "USER"), ("green", "32", "ASSISTANT")):
            output.seek(0)
            output.truncate()
            console.print(f"[{color}]{role}: [bold]x[/bold] :smile:")
            assert output.getvalue() == f"\x1b[{code}m{role}: [bold]x[/bold] :smile:\x1b[0m\n"

    with patch.object(console, "_file", output), patch.object(console, "quiet", False), \
            patch.object(console, "_width", 1000), patch.object(console, "_color_system", None):
        output.seek(0)
        output.truncate()
        console.print("[bold]ordinary[/bold]", end="!")
        console.print("[yellow]USER: ", "[bold]multi[/bold]", end="?")
        console.print("ordinary [/red]", end=".")
        assert output.getvalue() == "ordinary!USER:  multi?ordinary [/red]."


def check_clone_whisper(load_whisper):
    with TemporaryDirectory() as directory:
        root = Path(directory)
        cache, work = root / "cache", root / "work"
        work.mkdir()
        names = ("whisper-large-v3-turbo", "whisper-large-v3")
        found = {name: Path(name) for name in names}
        for name, unique in zip(names, ("weights.safetensors", "tokenizer.json")):
            snapshot = cache / found[name]
            snapshot.mkdir(parents=True)
            (snapshot / unique).write_text(name)
            (snapshot / "config.json").write_text(name)
            (snapshot / "README.md").write_text(name)

        loader = Mock(return_value=object())
        generate = ModuleType("mlx_audio.stt.generate")
        generate.load_model = loader
        with patch.dict(sys.modules, {"mlx_audio": ModuleType("mlx_audio"),
                                      "mlx_audio.stt": ModuleType("mlx_audio.stt"),
                                      "mlx_audio.stt.generate": generate,
                                      "mlx_audio.tts": None, "mlx_audio.tts.utils": None,
                                      "mlx_lm": None, "speech_to_speech.LLM": None}):
            model = load_whisper(cache, found, work)

        target = work / "whisper"
        loader.assert_called_once_with(str(target))
        assert model is loader.return_value
        assert (target / "weights.safetensors").read_text() == names[0]
        assert (target / "tokenizer.json").read_text() == names[1]
        assert (target / "config.json").read_text() == names[0]
        assert (target / "README.md").read_text() == names[0]

        other_work = root / "injected"
        other_work.mkdir()
        injected = Mock(return_value=object())
        with patch.dict(sys.modules, {"mlx_audio": None, "mlx_audio.stt": None,
                                      "mlx_audio.stt.generate": None}):
            model = load_whisper(cache, found, other_work, load_model=injected)
        injected.assert_called_once_with(str(other_work / "whisper"))
        assert model is injected.return_value
        assert (other_work / "whisper" / "config.json").read_text() == names[0]


def record(folder, name, pitch=200):
    with wave.open(str(folder / f"{name}.wav"), "wb") as wav:
        wav.setparams((1, 2, 16000, 0, "NONE", "NONE"))
        tone = np.sin(np.arange(48000) * (2 * np.pi * pitch / 16000))
        wav.writeframes((tone * 8000).astype("<i2").tobytes())
    (folder / f"{name}.json").write_text(json.dumps({"text": "Hello.", "language": "en"}))


class Qwen(Qwen3TTSHandler):
    """Run the pinned CustomVoice handler up to the call into the model."""

    def setup(self, language):
        self.speaker = self._initial_speaker = "Ryan"
        self.language, self.backend, self.model_name = language, "mlx", "CustomVoice"
        self.ref_text = self.ref_audio = self.instruct = None
        self.gen_kwargs, self.streaming_chunk_size, self.max_new_tokens = {}, 4, 1536
        self.model = SimpleNamespace(config=SimpleNamespace(tts_model_type="custom_voice"),
                                     generate_custom_voice=self.generate)

    def generate(self, speaker, language, **options):
        yield speaker, language

    def _stream(self, blocks, **options):
        yield from blocks


class Kitten(KittenTTSHandler):
    def setup(self):
        self.voice = "Kiki"

    def process(self, sentence):
        if sentence.text == "Empty this time.":
            yield np.empty(0, dtype="<i2")
        elif sentence.text == "Odd this time.":
            yield b"\x01"
        else:
            yield self._resolve_voice(sentence), "english"


async def check_access(app):
    async def unexpected_read():
        raise AssertionError("An unauthenticated request reached the runner")

    field = b"boubou-runner-key"
    valid = (field, RUNNER_KEY)
    old = (field, b"b" * 64)
    public = (b"authorization", b"Bearer public")
    for path in ("/v1/audio/speech", "/v1/audio/transcriptions", "/v1/realtime", "/v1/pool"):
        kind = "websocket" if path == "/v1/realtime" else "http"
        for headers in ([], [public], [old], [valid, old], [old, valid], [valid, (field.upper(), RUNNER_KEY)]):
            events = asyncio.Queue()
            await app({"type": kind, "path": path, "method": "POST", "headers": headers,
                       "query_string": b"key=" + RUNNER_KEY}, unexpected_read, events.put)
            if kind == "websocket":
                assert events.get_nowait() == {"type": "websocket.close", "code": 1008}
            else:
                status = events.get_nowait()
                assert status["status"] == 403 and RUNNER_KEY not in str(status).encode()
                assert events.get_nowait()["body"] == b""
            assert events.empty()


def failed(received, status=500, code="inference_failed"):
    head = received.get_nowait()
    headers = dict(head["headers"])
    assert head["status"] == status and headers[b"cache-control"] == b"no-store"
    assert headers[b"content-type"] == b"application/json" and b"boubou-voice" not in headers
    body = received.get_nowait()
    assert not body.get("more_body") and received.empty()
    error = json.loads(body["body"])["error"]
    assert error["type"] == "server_error" and error["code"] == code
    assert error["param"] is None and error["message"] and "PRIVATE" not in str(body)


@patch("speech_to_speech.TTS.qwen3_tts_handler.PIPELINE_SR", 24000)  # As speak_at_24k() sets it.
async def check_failures(voice, post, unit, name):
    """Run the pinned worker, including Qwen's own exception handling and end marker."""
    calls = []
    samples = np.full(128, 4096, dtype="<i2")
    complete = samples.tobytes()

    def generate(text, speaker, **options):
        calls.append((text, speaker))
        if text == "Failed this time.":
            raise RuntimeError("PRIVATE model error")
        if text == "Empty this time.":
            return
        yield samples.astype(np.float32) / 32768, 24000, None
        if text == "Partial this time.":
            raise RuntimeError("PRIVATE model error")

    def slow(*args, **options):
        time.sleep(0.05)
        yield from generate(*args, **options)

    voice.model.generate_custom_voice = generate
    voice.blocksize = len(samples)
    voice._stream = Qwen3TTSHandler._stream.__get__(voice)
    worker = Thread(target=voice.run)
    worker.start()
    try:
        for stream in (False, True):
            for parts in (["Failed this time."], ["Partial this time."], ["Speak this first.", "Failed this time."],
                          ["Speak this first.", "Empty this time."]):
                calls.clear()
                task, _, received = post(input=" ".join([*parts, "Skip this one."]), voice=name,
                                         response_format="pcm", stream=stream)
                if stream and parts != ["Failed this time."]:
                    try:
                        await task
                    except RuntimeError as error:
                        assert "PRIVATE" not in str(error)
                    head, body = received.get_nowait(), received.get_nowait()
                    assert head["status"] == 200 and dict(head["headers"])[b"boubou-voice"] == name.lower().encode()
                    assert body["body"] == complete and body["more_body"] and received.empty()
                else:
                    await task
                    failed(received)
                task, _, received = post(input="Next.", response_format="pcm")
                await task
                assert received.get_nowait()["status"] == 200 and received.get_nowait()["body"] == complete
                speaker = "Ryan" if name == "Default" else name
                assert calls == [(text, speaker) for text in parts] + [("Next.", "Ryan")], calls
                assert unit.output_queue.empty()
        # Each sentence is read on its own, although the later ones are queued while the first is read.
        calls.clear()
        parts = ["This is the first.", "This is the second.", "This is the third.", "This is the fourth."]
        with patch.object(voice.model, "generate_custom_voice", slow):
            task, _, received = post(input=" ".join(parts), response_format="pcm")
            await task
        assert received.get_nowait()["status"] == 200 and calls == [(text, "Ryan") for text in parts], calls
        # Text that looks like Rich markup is read as written, once.
        for stream in (False, True):
            calls.clear()
            text = "Keep [/red] and [bold] as written."
            task, _, received = post(input=text, response_format="pcm", stream=stream)
            await task
            head = received.get_nowait()
            audio = b"".join(received.get_nowait()["body"] for _ in range(received.qsize()))
            assert head["status"] == 200 and audio == complete and calls == [(text, "Ryan")], calls
    finally:
        voice.stop_event.set()
        await asyncio.to_thread(worker.join, 3)
        assert not worker.is_alive()


def multipart(*parts):
    """Encode (name, value) text fields and (name, filename, bytes) file parts."""
    boundary = b"boubou-test-boundary"
    body = b""
    for name, *rest in parts:
        body += b"--" + boundary + b"\r\n"
        if len(rest) == 1:
            body += f'Content-Disposition: form-data; name="{name}"\r\n\r\n'.encode() + rest[0].encode()
        else:
            disposition = f'Content-Disposition: form-data; name="{name}"; filename="{rest[0]}"\r\n'
            body += disposition.encode() + b"Content-Type: application/octet-stream\r\n\r\n" + rest[1]
        body += b"\r\n"
    return b"multipart/form-data; boundary=" + boundary, body + b"--" + boundary + b"--\r\n"


def wav_bytes(frames, rate=16000, channels=1):
    out = io.BytesIO()
    with wave.open(out, "wb") as wav:
        wav.setparams((channels, 2, rate, 0, "NONE", "NONE"))
        # Channels differ so a downmix that keeps one of them is caught.
        wav.writeframes(np.tile(np.arange(1000, 1000 + 2000 * channels, 2000, dtype="<i2"), frames).tobytes())
    return out.getvalue()


async def post_file(app, media, body):
    incoming, outgoing = asyncio.Queue(), asyncio.Queue()
    scope = {"type": "http", "method": "POST", "path": "/v1/audio/transcriptions", "query_string": b"",
             "headers": [(b"boubou-runner-key", RUNNER_KEY)], "asgi": {"spec_version": "2.3"}}
    if media is not None:
        scope["headers"].append((b"content-type", media))
    incoming.put_nowait({"type": "http.request", "body": body})
    await asyncio.wait_for(app(scope, incoming.get, outgoing.put), 10)
    head, content = outgoing.get_nowait(), b""
    while not outgoing.empty():
        content += outgoing.get_nowait()["body"]
    return head, content


async def check_transcriptions(app, unit):
    """Drive the real route with a stand-in recognizer that records every call."""
    ears = next(h for h in unit.handlers if isinstance(h, BaseSTTHandler))
    heard, outcome = [], [Transcription(text=" Park Street. ", language_code="en-auto")]

    def recognize(item):
        heard.append(item)
        if isinstance(outcome, Exception):
            raise outcome
        yield from outcome() if callable(outcome) else outcome

    ears.process = recognize
    # The route must listen on the recognizer's own module logger, not the base class's.
    ears.__class__ = type("Ears", (BaseSTTHandler,), {"__module__": "boubou_test_ears"})
    post = partial(post_file, app)

    recording = ("file", "a.wav", wav_bytes(1600))

    async def refused(param, code="invalid_request", status=400, *parts, media=None, body=None):
        if body is None:
            media, body = multipart(*parts)
        head, content = await post(media, body)
        headers = dict(head["headers"])
        assert head["status"] == status and headers.get(b"cache-control") == b"no-store", (parts, head)
        error = json.loads(content)["error"]
        kind = "server_error" if status >= 500 else "invalid_request_error"
        assert error["type"] == kind and error["code"] == code and error["param"] == param, (parts, error)
        assert error["message"]
        if status < 500:
            assert not heard, parts

    text_body = multipart(recording)[1]
    mixed = multipart()[0].replace(b"multipart/form-data", b"Multipart/Form-Data")
    for media in (None, b"application/json", b"application/x-www-form-urlencoded", b"text/plain", mixed):
        await refused(None, "unsupported_media_type", 415, media=media, body=text_body)
    nameless = b"--boubou-test-boundary\r\nContent-Disposition: form-data\r\n\r\nx\r\n--boubou-test-boundary--\r\n"
    for media, body in ((multipart()[0], nameless), (b"multipart/form-data", text_body)):
        await refused(None, "invalid_request", 400, media=media, body=body)
    await refused("file", "invalid_request", 400, media=multipart()[0], body=b"")
    await refused("file")
    await refused("file", "invalid_request", 400, ("file", "a.wav"))
    await refused("file", "invalid_request", 400, recording, recording)
    for key, value in (("model", "boubou"), ("response_format", "json"), ("language", ""), ("stream", "false")):
        await refused(key, "invalid_request", 400, recording, (key, value), (key, value))
        await refused(key, "invalid_request", 400, recording, (key, "x.txt", value.encode()))
    for value in ("srt", "vtt", "JSON", "diarized_json", ""):
        await refused("response_format", "invalid_format", 400, recording, ("response_format", value))
    await refused("language", "unsupported_parameter", 400, recording, ("language", "en"))
    await refused("prompt", "unsupported_parameter", 400, recording, ("prompt", "Park Street"))
    for value in ("0.2", "1", "-0.5", "inf"):
        expected = "invalid_request" if value == "inf" else "unsupported_parameter"
        await refused("temperature", expected, 400, recording, ("temperature", value))
    for value in ("", "zero", "nan"):
        await refused("temperature", "invalid_request", 400, recording, ("temperature", value))
    await refused("stream", "unsupported_parameter", 400, recording, ("stream", "true"))
    for value in ("True", "1", "", "yes"):
        await refused("stream", "invalid_request", 400, recording, ("stream", value))
    for key in ("timestamp_granularities[]", "timestamp_granularities", "include[]", "include", "chunking_strategy",
                "known_speaker_names[]", "known_speaker_names", "known_speaker_references[]",
                "known_speaker_references"):
        await refused(key, "unsupported_parameter", 400, recording, (key, "word"), (key, "segment"))
    await refused("file", "invalid_audio", 400, ("file", "a.wav", b"RIFF not really audio"))
    await refused("file", "empty_audio", 400, ("file", "a.wav", wav_bytes(0)))

    # Limits: 25 MiB of file, 600 decoded seconds, 192 kHz and 8 channels, each checked before recognition.
    largest = wav_bytes(6553589, 48000, 2)
    assert len(largest) == 25 * 1024 * 1024
    await refused("file", "file_too_large", 413, ("file", "a.wav", largest + b"\0"))
    limit = 600 * 2000
    reads = []
    read = soundfile.SoundFile.read

    def counted(source, frames=-1, *args, **kwargs):
        block = read(source, frames, *args, **kwargs)
        reads.append((frames * source.channels, len(block)))
        return block

    unknown = bytearray(wav_bytes(limit + 1, 2000))
    # A WAV header with no length, as a streaming writer leaves it.
    unknown[4:8] = unknown[40:44] = b"\xff\xff\xff\xff"
    # The limit counts decoded frames, not the length soundfile reports.
    with patch.object(soundfile.SoundFile, "read", counted), \
            patch.object(soundfile.SoundFile, "frames", property(lambda source: 1)):
        for body in (wav_bytes(limit + 1, 2000), bytes(unknown), wav_bytes(2 * limit, 2000, 3)):
            reads.clear()
            await refused("file", "audio_too_long", 413, ("file", "long.wav", body))
            # Decoding stops at the block that passes the limit, and no block exceeds 1 Mi samples.
            assert all(0 < asked <= 1 << 20 for asked, _ in reads), reads
            assert sum(got for _, got in reads) <= limit + (1 << 20), reads
    await refused("file", "invalid_audio", 400, ("file", "a.wav", wav_bytes(10, 192001)))
    await refused("file", "invalid_audio", 400, ("file", "a.wav", wav_bytes(10, 16000, 9)))
    # One frame at 48 kHz rounds to no samples at 16 kHz.
    await refused("file", "empty_audio", 400, ("file", "a.wav", wav_bytes(1, 48000)))
    for body, frames, level in ((largest, 2184530, 2000), (wav_bytes(limit, 2000), 600 * 16000, 1000),
                                (wav_bytes(192, 192000), 16, None), (wav_bytes(1600, 16000, 8), 1600, 8000)):
        heard.clear()
        head, content = await post(*multipart(("file", "a.wav", body)))
        assert head["status"] == 200, content
        assert len(heard) == 1 and abs(len(heard[0].audio) - frames) <= 1, len(heard[0].audio)
        if level:
            # Resampling rings for a few hundred samples at each end.
            edge = min(1000, frames // 8)
            middle = heard[0].audio[edge:-edge] * 32768
            assert np.allclose(middle, level, atol=1), (frames, middle.min(), middle.max())

    # An MP3 longer than one decoding block decodes as it would in one read.
    tone = (0.3 * np.sin(np.arange(70 * 16000) * (2 * np.pi * 440 / 16000))).astype(np.float32)
    mp3 = io.BytesIO()
    soundfile.write(mp3, tone, 16000, format="MP3")
    whole = soundfile.read(io.BytesIO(mp3.getvalue()), dtype="float32")[0]
    heard.clear()
    head, content = await post(*multipart(("file", "a.mp3", mp3.getvalue())))
    assert head["status"] == 200, content
    assert len(heard[0].audio) == len(whole) > 1 << 20
    assert np.allclose(heard[0].audio, whole, atol=1e-6), np.abs(heard[0].audio - whole).max()

    # Neutral settings and unrelated metadata, even repeated, are accepted in any order.
    stereo = ("file", "b.wav", wav_bytes(4800, 48000, 2))
    for parts, expected, level in (
        ((recording,), {"text": "Park Street."}, 1000),
        ((("model", "whisper-1"), ("language", " "), ("prompt", ""), ("temperature", "0.0"), ("stream", "false"),
          ("response_format", "json"), ("tags[]", "a"), ("tags[]", "b"), recording), {"text": "Park Street."}, 1000),
        ((recording, ("response_format", "verbose_json")),
         {"task": "transcribe", "language": "en", "duration": 0.1, "text": "Park Street."}, 1000),
        ((stereo, ("response_format", "text")), "Park Street.", 2000),
        ((stereo, ("response_format", "verbose_json")),
         {"task": "transcribe", "language": "en", "duration": 0.1, "text": "Park Street."}, 2000),
    ):
        heard.clear()
        head, content = await post(*multipart(*parts))
        assert head["status"] == 200, (parts, content)
        assert (content.decode() if isinstance(expected, str) else json.loads(content)) == expected
        assert len(heard) == 1 and heard[0].mode == "final" and len(heard[0].audio) == 1600
        audio = heard[0].audio
        assert audio.dtype == np.float32 and np.allclose(audio[200:-200], level / 32768, atol=1e-4), parts

    log = logging.getLogger("boubou_test_ears")

    def logged(text, thread=False):
        # Shipped recognizers log a failure and then yield empty text.
        if thread:
            other = Thread(target=log.error, args=("Realtime session",))
            other.start()
            other.join()
        else:
            log.error("PRIVATE")
        yield Transcription(text=text)

    # A failure is never reported as silence, and the next request still works.
    for failure in (RuntimeError("PRIVATE"), [TranscriptionFailure(message="PRIVATE")],
                    [Transcription(text="Park Street."), TranscriptionFailure(message="PRIVATE")],
                    lambda: logged(" ")):
        outcome = failure
        heard.clear()
        await refused(None, "inference_failed", 500, recording)
        assert len(heard) == 1
    # A logged side failure, such as language detection, keeps the text.
    outcome = lambda: logged("Park Street.")
    assert json.loads((await post(*multipart(recording)))[1]) == {"text": "Park Street."}
    # Another thread's error is not this request's failure.
    outcome = lambda: logged("", thread=True)
    assert json.loads((await post(*multipart(recording)))[1]) == {"text": ""}
    outcome = []
    heard.clear()
    assert json.loads((await post(*multipart(recording)))[1]) == {"text": ""}
    verbose = multipart(recording, ("response_format", "verbose_json"))
    assert json.loads((await post(*verbose))[1]) == {"task": "transcribe", "language": "", "duration": 0.1,
                                                     "text": ""}
    outcome = [Transcription(text=" Park Street. ", language_code="en-auto")]
    heard.clear()
    assert json.loads((await post(*multipart(recording)))[1]) == {"text": "Park Street."}

    # Digital silence has no words and never reaches the recognizer, which may invent some.
    heard.clear()
    silence = io.BytesIO()
    with wave.open(silence, "wb") as wav:
        wav.setparams((1, 2, 16000, 0, "NONE", "NONE"))
        wav.writeframes(bytes(2 * 6 * 16000))
    silent = multipart(("file", "a.wav", silence.getvalue()), ("response_format", "verbose_json"))
    assert json.loads((await post(*silent))[1]) == {"task": "transcribe", "language": "", "duration": 6.0, "text": ""}
    assert not heard

    # A voice still in use after the wait is reported before recognition, and the next request works.
    heard.clear()
    unit.session = object()
    with patch.object(VOICE, "IDLE_PATIENCE", 0.2):
        await refused(None, "runner_unavailable", 503, recording)
    unit.session = None
    assert not heard
    assert json.loads((await post(*multipart(recording)))[1]) == {"text": "Park Street."}

    # A client that leaves stops the work before recognition: while decoding, or while waiting for
    # the voice. The next request is recognized as usual.
    async def abandon(media, body, after=0, more=False):
        incoming, outgoing = asyncio.Queue(), asyncio.Queue()
        scope = {"type": "http", "method": "POST", "path": "/v1/audio/transcriptions", "query_string": b"",
                 "headers": [(b"boubou-runner-key", RUNNER_KEY), (b"content-type", media)],
                 "asgi": {"spec_version": "2.3"}}
        incoming.put_nowait({"type": "http.request", "body": body, "more_body": more})
        asyncio.get_running_loop().call_later(after, incoming.put_nowait, {"type": "http.disconnect"})
        await asyncio.wait_for(app(scope, incoming.get, outgoing.put), 3)
        # Nobody reads this answer. It shows the route stopped for the departure, not another reason.
        return outgoing.get_nowait()["status"]

    def slow(source, *args, **kwargs):
        reads.append(1)
        time.sleep(0.3)
        return read(source, *args, **kwargs)

    reads.clear()
    heard.clear()
    # Leaving partway through the upload is an ordinary departure, not a failure.
    media, body = multipart(recording)
    assert await abandon(media, body[:len(body) // 2], more=True) == 400
    assert not heard
    with patch.object(soundfile.SoundFile, "read", slow):
        assert await abandon(*multipart(("file", "a.wav", wav_bytes(1600)))) == 400
    assert len(reads) == 1 and not heard, reads
    unit.session = object()
    with patch.object(VOICE, "IDLE_PATIENCE", 5):
        started = time.monotonic()
        # Decoding is over by the time the client leaves.
        assert await abandon(*multipart(recording), after=0.5) == 400
        assert 0.5 <= time.monotonic() - started < 2
    unit.session = None
    assert not heard
    assert json.loads((await post(*multipart(recording)))[1]) == {"text": "Park Street."}


def pipeline(stop, ears, voice, scope):
    model = SimpleNamespace(stop_event=stop, queue_in=Queue(), queue_out=Queue(), process=None, _generate=None)
    processor = SimpleNamespace(queue_in=model.queue_out, queue_out=voice.queue_in)
    return SimpleNamespace(handlers=[ears, model, processor, voice], service=SimpleNamespace(),
                           text_prompt_queue=model.queue_in, output_queue=voice.queue_out,
                           session=None, cancel_scope=scope)


class Tiny(WhisperSTTHandler):
    """Run the pinned handler up to the call into the model, configured as the whisper-tiny profile."""

    def setup(self):
        self.start_language = self.last_language = "en"
        self.gen_kwargs = {"language": "en", "max_new_tokens": 128}
        self.processor = SimpleNamespace(batch_decode=lambda ids, **options: [" Park Street. "])
        self.model = SimpleNamespace(name_or_path="tiny", config=SimpleNamespace(max_target_positions=448),
                                     generation_config=SimpleNamespace(eos_token_id=99),
                                     generate=lambda features, **options: [[1, 99]])

    def prepare_model_inputs(self, audio):
        return audio


def check_language_codes():
    """The gateway's tests hold its list to the one in the API description. Here that is the pinned model's."""
    from mlx_audio.stt.models.whisper.tokenizer import LANGUAGES

    spec = json.loads((Path(__file__).resolve().parents[2] / "docs/openapi.json").read_text())
    get = spec["paths"]["/capabilities"]["get"]["responses"]["200"]["content"]["application/json"]
    codes = get["examples"]["transcription_only"]["value"]["transcription"]["language_codes"]
    assert sorted(codes) == sorted(LANGUAGES), set(codes) ^ set(LANGUAGES)


async def check_languages(read_aloud):
    """A file reports only what the pinned Whisper handlers detected in it."""
    stop = Event()

    def serve(ears, codes=""):
        unit = pipeline(stop, ears, Kitten(stop, Queue(), Queue()), CancelScope())
        with patch.object(server, "create_app", server.create_app), \
                patch.dict(os.environ, BOUBOU_LANGUAGE_CODES=codes):
            read_aloud(whisper_model="tiny")
            assert "BOUBOU_LANGUAGE_CODES" not in os.environ
            return server.create_app(pool=[unit], stop_event=stop)

    async def transcribe(app, hint="", size=1600):
        head, content = await post_file(app, *multipart(("file", "a.wav", wav_bytes(size)), ("language", hint),
                                                        ("response_format", "verbose_json")))
        if head["status"] == 400:
            return json.loads(content)["error"]["code"]
        assert head["status"] == 200, content
        answer = json.loads(content)
        assert answer["text"] == "Park Street.", answer
        return answer["language"]

    result = SimpleNamespace(text=" Park Street. ")
    model = SimpleNamespace(_processor=object(), generate=lambda audio, **options: result)
    generate = ModuleType("mlx_audio.stt.generate")
    generate.load_model = lambda name: model

    def whisper(language):
        with patch.dict(sys.modules, {"mlx_audio": ModuleType("mlx_audio"),
                                      "mlx_audio.stt": ModuleType("mlx_audio.stt"),
                                      "mlx_audio.stt.generate": generate}):
            return MLXAudioWhisperSTTHandler(stop, Queue(), Queue(), setup_kwargs={"language": language})

    # The handler knows no Thai. Each case is both a first file and one after a French file.
    wrong = []
    for detected, expected in (("th", "th"), (None, ""), ("", ""), ("de", "de")):
        app = serve(whisper("auto"))
        for before in ("", "fr"):
            if before:
                result.language = before
                assert await transcribe(app) == before
            result.language = detected
            if (language := await transcribe(app)) != expected:
                wrong.append((detected, before, language))
    del result.language
    if language := await transcribe(serve(whisper("auto"))):
        wrong.append(("no attribute", "", language))
    # A configured language is not a detection.
    result.language = "fr"
    if language := await transcribe(serve(whisper("fr"))):
        wrong.append(("configured", "", language))
    if language := await transcribe(serve(Tiny(stop, Queue(), Queue()))):
        wrong.append(("whisper-tiny", "", language))
    assert not wrong, wrong

    # A conversation still replaces a language outside the list with its own last one, not a file's.
    ears = whisper("auto")
    app = serve(ears)

    def converse(detected):
        result.language = detected
        (said,) = ears.process(VADAudio(audio=np.ones(1600, np.float32), mode="final"))
        return said.language_code

    assert converse("th") == "en-auto"
    assert converse("fr") == "fr-auto"
    result.language = "de"
    assert await transcribe(app) == "de"
    assert converse("th") == converse(None) == "fr-auto"

    # A hint reaches every call into the model for its own file, and nothing after it.
    told = []
    model.generate = lambda audio, **options: told.append((len(audio), options.get("language"))) or result
    app = serve(ears, "de th")
    for hint in ("th", " DE "):
        assert await transcribe(app, hint, 95 * 16000) == ""
        assert sum(size for size, _ in told) == 95 * 16000, told
        assert {language for _, language in told} == {hint.strip().lower()}, told
        told.clear()
        result.language = "fr"
        assert await transcribe(app) == "fr" and told == [(1600, None)], told
        told.clear()
        assert converse("de") == "de-auto" and converse("th") == "de-auto", "a hint reached a conversation"
        assert [language for _, language in told] == [None, None], told
        told.clear()
    assert (ears.start_language, ears.last_language) == ("auto", "de")
    # Without codes, and for another recognizer even with them, a hint is refused before recognition.
    apps = (app, serve(whisper("auto")), serve(Tiny(stop, Queue(), Queue()), "de th"))
    told.clear()  # Loading warms the model up.
    for refusing in apps:
        hint = "fr" if refusing is app else "th"
        assert await transcribe(refusing, hint) == "unsupported_parameter"
    assert not told, told


async def confirmed(app, key=RUNNER_KEY):
    """Ask, as the gateway does, whether the last visit is over."""
    incoming, outgoing = asyncio.Queue(), asyncio.Queue()
    incoming.put_nowait({"type": "http.request", "body": b"", "more_body": False})
    scope = {"type": "http", "method": "GET", "path": "/private/idle", "query_string": b"",
             "headers": [(b"boubou-runner-key", key)] if key else [], "asgi": {"spec_version": "2.3"}}
    await asyncio.wait_for(app(scope, incoming.get, outgoing.put), 3)
    return (await outgoing.get())["status"]


async def check_idle(app, unit):
    """The gateway hears that a visit is over only once the runner has let go of it."""
    assert await confirmed(app, None) == 403
    assert await confirmed(app) == 204
    unit.session = object()
    with patch.object(VOICE, "IDLE_PATIENCE", 0.1):
        assert await confirmed(app) == 503
    asyncio.get_running_loop().call_later(0.2, setattr, unit, "session", None)
    started = time.monotonic()
    assert await confirmed(app) == 204
    assert 0.1 <= time.monotonic() - started < 2


async def check(handler, names, folder, language):
    stop, scope = Event(), CancelScope()
    voice = handler(stop, Queue(), Queue(), (language,) if handler is Qwen else ())
    startup = ("Ryan" if handler is Qwen else "Kiki", language)
    default, named_voices = names[0], len(names) > 1
    reading = "auto" if language == "english" else language
    voice.cancel_scope = scope
    unit = pipeline(stop, BaseSTTHandler(stop, Queue(), Queue()), voice, scope)
    app = server.create_app(pool=[unit], stop_event=stop)
    await check_access(app)
    if handler is Kitten:
        await check_transcriptions(app, unit)
    assert unit.session is None and voice.queue_in.empty()
    await check_idle(app, unit)

    # A direct voice input may have neither a Realtime response key nor a generation.
    for fields in ({}, {"response_key": "direct"}, {"cancel_generation": scope.generation}):
        assert list(voice.process(TTSInput(text="Hello.", **fields))) == [startup]
        assert voice.cancel_scope is scope
    # A reply is plain text. The pinned voices print it as Rich markup, which must not fail it.
    assert list(voice.process(TTSInput(text="Hello [/red] [bold.", response_key="direct"))) == [startup]
    if handler is Qwen and language == "english":
        text = "Keep [bold]x[/bold] and :smile: as written."
        output = io.StringIO()
        with patch.object(console, "_file", output), patch.object(console, "quiet", False), \
                patch.object(console, "_width", 1000), patch.object(console, "_color_system", None):
            assert list(voice.process(TTSInput(text=text, response_key="direct"))) == [startup]
        assert output.getvalue() == f"ASSISTANT: {text}\n", repr(output.getvalue())
    scope.cancel()
    scope.reset()
    assert not list(voice.process(TTSInput(text="Old.", cancel_generation=0)))
    if handler is Qwen:
        # Qwen logs a failed generation and stops. A Realtime reply reports it after any audio already read,
        # skips its other sentences and still ends. The next reply is read as usual.
        original = voice.model.generate_custom_voice

        def broken(*args, **kwargs):
            if partial:
                yield from original(*args, **kwargs)
            raise RuntimeError("PRIVATE model error")

        for partial in (False, True):
            key = f"failed-{partial}"
            voice.model.generate_custom_voice = broken
            try:
                said = list(voice.process(TTSInput(text="Failed.", response_key=key)))
                assert not list(voice.process(TTSInput(text="Skipped.", response_key=key)))
            finally:
                voice.model.generate_custom_voice = original
            assert said[:-1] == ([startup] if partial else []), said
            assert isinstance(said[-1], ResponseFailedEvent) and said[-1].response_key == key, said
            assert "PRIVATE" not in said[-1].message
            assert list(voice.process(EndOfResponse(response_key=key))) == [AUDIO_RESPONSE_DONE]
            assert list(voice.process(TTSInput(text="Hello.", response_key="next"))) == [startup]

        # A sentence that uses all the voice tokens a piece of speech can have was cut before its end.
        # A short sentence has a lower limit with room to spare.
        def measured(max_tokens, **options):
            limits.append(max_tokens)
            yield SimpleNamespace(token_count=4)
            yield SimpleNamespace(token_count=max_tokens - 4 - unused)

        # The CUDA voice yields audio at 24 kHz, 1920 samples a token.
        def cuda(max_new_tokens, **options):
            limits.append(max_new_tokens)
            for tokens in (4, max_new_tokens - 4 - unused):
                yield np.zeros(tokens * 1920, dtype=np.float32), 24000, {}

        # Mac clones in other languages use models that set their own length.
        for backend, text, unused, own, cut in (
                ("mlx", "Word " * 1000, 0, False, True), ("mlx", "Word " * 1000, 1, False, False),
                ("mlx", "Hello.", 0, False, False), ("mlx", "Word " * 1000, -1000, True, False),
                ("ggml", "Word " * 1000, 0, False, True), ("ggml", "Word " * 1000, 1, False, False),
                ("ggml", "Hello.", 0, False, False), ("ggml", "Hello.", 1, False, False)):
            limits, key = [], f"{backend}-{text[:5]}-{unused}"
            voice.model.ignores_max_tokens = own
            voice.model.generate_custom_voice, voice.model.generate_custom_voice_streaming = measured, cuda
            voice.backend, voice.non_streaming_mode = backend, False
            try:
                said = list(voice.process(TTSInput(text=text, response_key=key)))
            finally:
                voice.model.generate_custom_voice, voice.backend = original, "mlx"
                del voice.model.ignores_max_tokens, voice.model.generate_custom_voice_streaming
            # An exact line also fails at the lower limit.
            assert voice._boubou_cut == (unused == 0), (key, voice._boubou_cut)
            assert limits == [360 if text == "Hello." else 1536], limits
            assert len(said) == 2 + cut and isinstance(said[-1], ResponseFailedEvent) == cut, said
            assert list(voice.process(EndOfResponse(response_key=key))) == [AUDIO_RESPONSE_DONE]

    def post(raw=None, media=b"application/json", **fields):
        incoming, outgoing = asyncio.Queue(), asyncio.Queue()
        scope = {"type": "http", "method": "POST", "path": "/v1/audio/speech", "query_string": b"",
                 "headers": [(b"boubou-runner-key", RUNNER_KEY)], "asgi": {"spec_version": "2.3"}}
        if media is not None:
            scope["headers"].append((b"content-type", media))
        incoming.put_nowait({"type": "http.request", "body": raw or json.dumps(fields).encode()})
        return asyncio.create_task(app(scope, incoming.get, outgoing.put)), incoming, outgoing

    async def take():
        return await asyncio.to_thread(voice.queue_in.get, timeout=3)

    def emit(sentence, block):
        voice.queue_out.put(voice.output_for_queue(block, sentence))

    def reported(head, name):
        assert head["status"] == 200
        assert [value for k, value in head["headers"] if k.lower() == b"boubou-voice"] == [name.lower().encode()]

    async def refused(param, code="invalid_request", status=400, **fields):
        task, _, received = post(input="Hello.", **fields)
        # A request let through would wait for audio here. Name it instead of timing out.
        await asyncio.wait({task}, timeout=3)
        assert task.done() and voice.queue_in.empty(), fields
        head = received.get_nowait()
        headers = dict(head["headers"])
        assert head["status"] == status and headers[b"cache-control"] == b"no-store"
        assert headers[b"content-type"] == b"application/json" and b"boubou-voice" not in headers
        error = json.loads(received.get_nowait()["body"])["error"]
        assert error["type"] == "invalid_request_error" and error["code"] == code
        assert error["param"] == param and error["message"] and received.empty()
        return error

    for media in (None, b"text/plain", b"application/octet-stream", b"text/foo+json"):
        await refused(None, "unsupported_media_type", 415, media=media, strict_voice=True)
    missing = await refused("voice", "voice_not_found", strict_voice=True)
    unlisted = "Ryan" if default == "Default" else "default"
    for name in ("", " \t", "private", "typo", "Aiden", unlisted, "Kiki", f" {default} "):
        assert await refused("voice", "voice_not_found", voice=name, strict_voice=True, stream=True) == missing
    for value in (None, 0, 1, [], {}):
        await refused("voice", voice=value)
        await refused("strict_voice", voice=startup[0], strict_voice=value)
    await refused("voice", voice=False, strict_voice=True)
    await refused("strict_voice", strict_voice="false")
    await refused("voice", raw=br'{"input":"Hi.","voice":"private","vo\u0069ce":"Vivian"}')
    await refused("strict_voice", raw=b'{"input":"Hi.","strict_voice":true,"strict_voice":false}')
    await refused("strict_voice", raw=b'{"input":"Hi.","strict_voice":true,"strict_voice":true}')

    # Check the whole request before any text reaches the voice.
    def body(**fields):
        return json.dumps({"input": "Hello.", **fields}).encode()

    text = '{"input":"Hi."}'
    for raw in (text.encode("utf-16"), text.encode("utf-16-le"), text.encode("utf-32"),
                b"\xef\xbb\xbf" + text.encode(), b'{"input":"\xe9"}', b'["Hi."]', b'"Hi."', b"{"):
        await refused(None, raw=raw)
    # Overflowing numbers count as non-finite too, even in fields Boubou otherwise ignores.
    for key, value in (("speed", "NaN"), ("speed", "Infinity"), ("speed", "-Infinity"), ("speed", "1e999"),
                       ("metadata", '{"a":[1,{"b":-1e400}]}'), ("extra", "[NaN]")):
        await refused(key, raw=f'{{"input":"Hi.","{key}":{value}}}'.encode())
    # Deeply nested values are read too, and refused only for their own problem.
    await refused("extra", raw=b'{"input":"Hi.","extra":%sNaN%s}' % (b"[" * 800, b"]" * 800))
    await refused("input", "invalid_input", raw=b'{"extra":%s%s}' % (b"[" * 800, b"]" * 800))
    await refused("input", "invalid_input", raw=b'{"response_format":"wav"}')
    for key, value in (("input", "Hi."), ("response_format", "wav"), ("stream", False), ("model", "boubou"),
                       ("speed", 1), ("instructions", "")):
        fields = f'"{key}":{json.dumps(value)}'
        await refused(key, raw=f'{{"input":"Hi.",{fields},{fields}}}'.encode())
    for value in (None, 1, ["Hi."], {"text": "Hi."}):
        await refused("input", raw=body(input=value))
    for value in ("", " \t\n", "　"):
        await refused("input", "invalid_input", raw=body(input=value))
    await refused("input", "invalid_input", raw=b'{"input":"Hi \\ud800."}')
    # Code points count, not bytes, and surrounding space counts too.
    for value in ("a" * 4097, f" {'a' * 4095} ", "\U0001f600" * 4097):
        await refused("input", "input_too_long", 413, raw=body(input=value))
    for value in ("mp3", "WAV", "opus", ""):
        await refused("response_format", "invalid_format", response_format=value)
    for value in (None, 1, ["wav"]):
        await refused("response_format", response_format=value)
    for value in (None, "true", 1):
        await refused("stream", stream=value)
    for value in (None, 1, {"id": "boubou"}):
        await refused("model", model=value)
    for value in (0.5, 1.25, 4, 0):
        await refused("speed", "unsupported_parameter", speed=value)
    for value in (None, True, "1"):
        await refused("speed", speed=value)
    await refused("instructions", "unsupported_parameter", instructions="Speak cheerfully.")
    for value in (None, 1, ["Hi."]):
        await refused("instructions", instructions=value)
    for value in ("sse", "SSE", ""):
        await refused("stream_format", "unsupported_parameter", stream_format=value)
    for value in (None, 1, True, ["audio"]):
        await refused("stream_format", stream_format=value)
    # test_cuda.py checks more values of these on the speech-only service.
    for key, value in (("language", "en"), ("lang_code", "a"), ("emotion", "happy"), ("style", "cheerful"),
                       ("sample_rate", 16000), ("volume", 0.5), ("pitch", 2), ("temperature", 0.7),
                       ("top_p", 0.9), ("seed", 1)):
        await refused(key, "unsupported_parameter", **{key: value})

    # Neutral controls keep a buffered reading, up to the longest input.
    for value in ("\U0001f600" * 4096, f" {'a' * 4094} "):
        task, _, received = post(raw=body(input=value, speed=1.0, instructions=" ", stream_format="audio",
                                           model="tts-1", metadata={"input": None}, language="auto",
                                           lang_code="", emotion=" ", style=None, sample_rate=24000, volume=1.0,
                                           pitch=0, temperature=None, top_p=None, seed=None))
        sentence = await take()
        assert sentence.text.strip() == value.strip()
        emit(sentence, np.ones(160, dtype="<i2"))
        emit(await take(), AUDIO_RESPONSE_DONE)
        await task
        head = await received.get()
        assert head["status"] == 200 and b"content-length" in dict(head["headers"])
        while not received.empty():
            received.get_nowait()

    task, client, _ = post(input="Already skipped.", stream=True)
    client.put_nowait({"type": "http.disconnect"})
    await task
    assert voice.queue_in.empty()

    first, last = np.arange(161, dtype="<i2"), np.arange(-162, 0, dtype="<i2").tobytes()
    expected = first.tobytes() + last
    if named_voices:
        # A reading must stay on the same built-in speaker across changes to the folder.
        def rename():
            for suffix in ("wav", "json"):
                (folder / f"new.{suffix}").rename(folder / f"renamed.{suffix}")

        for name, speaker, change in (
            ("private", "Ryan", lambda: record(folder, "private", 500)),
            ("new", "Ryan", lambda: record(folder, "new")),
            ("renamed", "Ryan", rename),
            ("ViViAn", "Vivian", lambda: record(folder, "vivian")),
            ("typo", "Ryan", lambda: (folder / "ryan.json").write_text("{")),
        ):
            task, _, received = post(input="This is the first. This is the second.", voice=name, stream=True)
            for index, sentence in enumerate((await take(), await take())):
                if index:
                    change()
                assert list(voice.process(sentence)) == [(speaker, reading) if speaker == "Vivian" else startup]
                assert voice.ref_audio is None and voice.ref_text is None
                emit(sentence, first)
            emit(await take(), AUDIO_RESPONSE_DONE)
            await task
            reported(await received.get(), speaker)
    for fields in ({"stream": True, "response_format": "pcm"}, {"stream": True},
                   {"stream": False, "response_format": "pcm"}, {}):
        name = ("Vivian" if fields.get("stream") else "Serena") if named_voices else default
        media = b"Application/JSON; charset=utf-8" if fields.get("stream") else b"application/vnd.test+json"
        task, _, received = post(input="Hello.", voice=name.swapcase(), strict_voice=True, media=media,
                                 model="boubou", metadata={"voice": None, "strict_voice": 0}, **fields)
        sentence, end = await take(), await take()
        assert isinstance(end, EndOfResponse)
        assert list(voice.process(sentence)) == [(name, reading) if named_voices else startup]
        emit(sentence, first)
        streaming = fields.get("stream")
        if streaming:
            # The rest of the audio does not exist when the client starts playing.
            head = await received.get()
            body = (await received.get())["body"]
            assert len(body) > 44 and b"content-length" not in dict(head["headers"])
        emit(sentence, last)
        emit(end, AUDIO_RESPONSE_DONE)
        await task
        if not streaming:
            head, body = await received.get(), b""
        while not received.empty():
            body += received.get_nowait()["body"]
        headers = dict(head["headers"])
        reported(head, name)
        if not streaming:
            assert int(headers[b"content-length"]) == len(body)
        if fields.get("response_format") == "pcm":
            assert headers[b"content-type"] == b"audio/pcm" and body == expected
        else:
            assert headers[b"content-type"] == b"audio/wav"
            with wave.open(io.BytesIO(body)) as wav:
                assert wav.getparams()[:3] == (1, 2, 24000)
                assert wav.readframes(wav.getnframes()) == expected

    # Neither a strict error nor the last reading changes the next default or Realtime voice.
    assert await refused("voice", "voice_not_found", voice="private", strict_voice=True) == missing
    assert list(voice.process(TTSInput(text="Hello."))) == [startup]
    for fields in ({"voice": " \n"}, {"voice": "private", "strict_voice": False}, {"voice": "Kiki"}):
        task, _, received = post(input="Hello.", **fields)
        sentence = await take()
        assert list(voice.process(sentence)) == [startup]
        emit(sentence, first)
        emit(await take(), AUDIO_RESPONSE_DONE)
        await task
        reported(await received.get(), default)

    for stream, started in ((False, False), (True, False), (True, True)):
        task, client, received = post(input="This is one. This is two.", stream=stream)
        sentence, waiting, end = await take(), await take(), await take()
        if started:
            emit(sentence, first)
            assert (await received.get())["status"] == 200
            assert (await received.get())["body"].startswith(b"RIFF")
        client.put_nowait({"type": "http.disconnect"})
        await task
        assert unit.cancel_scope.is_stale(sentence.cancel_generation)
        assert not voice.should_process_input(waiting)
        # A late block and end marker must neither leak to Realtime nor end the next reading.
        task, _, received = post(input="Next.", response_format="pcm")
        next_sentence, next_end = await take(), await take()
        assert voice.should_process_input(next_sentence)
        assert list(voice.process(next_sentence)) == [startup]
        emit(sentence, first)
        voice.queue_out.put(ResponseFailedEvent(response_key=sentence.response_key, message="PRIVATE"))
        emit(end, AUDIO_RESPONSE_DONE)
        emit(next_sentence, first)
        emit(next_sentence, last)
        emit(next_end, AUDIO_RESPONSE_DONE)
        await task
        reported(await received.get(), default)
        assert (await received.get())["body"] == expected
        assert unit.output_queue.empty()

    # The voice can still be busy with a sentence after its client leaves. It is idle once it
    # has passed that reading's end marker.
    task, client, _ = post(input="One.", stream=True)
    await take()
    end = await take()
    client.put_nowait({"type": "http.disconnect"})
    await task
    with patch.object(VOICE, "IDLE_PATIENCE", 0.1):
        assert await confirmed(app) == 503
    for block in voice.process(end):
        emit(end, block)
    assert await confirmed(app) == 204 and unit.output_queue.empty()

    # A Realtime session can claim the pipeline before the old HTTP connection finishes closing.
    task, client, _ = post(input="Skipped.", stream=True)
    await take()
    end = await take()
    unit.session = object()
    unit.cancel_scope.cancel()
    unit.cancel_scope.reset()
    current = unit.cancel_scope.generation
    client.put_nowait({"type": "http.disconnect"})
    await task
    emit(end, AUDIO_RESPONSE_DONE)
    assert unit.cancel_scope.generation == current and unit.output_queue.empty()
    unit.session = None

    # A worker can take another sentence before the HTTP task reads a failure.
    # Some speakers report it directly to the queue, others yield no usable PCM.
    for text in (["Failed", "Empty", "Odd"] if handler is Kitten else ["Failed"]):
        task, _, received = post(input=f"Speak this first. {text} this time. Skip this one.")
        initial, broken, skipped, end = await take(), await take(), await take(), await take()
        emit(initial, first)
        if text == "Failed":
            voice.queue_out.put(ResponseFailedEvent(response_key=broken.response_key, message="PRIVATE"))
        else:
            for block in voice.process(broken):
                emit(broken, block)
        assert not list(voice.process(skipped))
        emit(end, AUDIO_RESPONSE_DONE)
        await task
        failed(received)

    task, _, received = post(input="Empty this time.", stream=True)
    await take()
    emit(await take(), AUDIO_RESPONSE_DONE)
    await task
    failed(received)

    # Leaving partway through the body is an ordinary departure, not a failure.
    incoming, received = asyncio.Queue(), asyncio.Queue()
    scope = {"type": "http", "method": "POST", "path": "/v1/audio/speech", "query_string": b"",
             "headers": [(b"boubou-runner-key", RUNNER_KEY), (b"content-type", b"application/json")],
             "asgi": {"spec_version": "2.3"}}
    incoming.put_nowait({"type": "http.request", "body": b'{"input":', "more_body": True})
    incoming.put_nowait({"type": "http.disconnect"})
    await asyncio.wait_for(app(scope, incoming.get, received.put), 3)
    assert received.get_nowait()["status"] == 400 and voice.queue_in.empty()

    # A voice still in use after the wait is reported before any text reaches it.
    with patch.object(VOICE, "IDLE_PATIENCE", 0.2):
        unit.session = object()
        for stream in (False, True):
            task, _, received = post(input="Waiting.", stream=stream)
            await task
            failed(received, 503, "runner_unavailable")
            assert voice.queue_in.empty()
        unit.session = None
        # So is one still reading for another request, which goes on undisturbed.
        task, _, received = post(input="First.", response_format="pcm")
        sentence, end = await take(), await take()
        waiting, _, refusal = post(input="Waiting.", stream=True)
        await waiting
        failed(refusal, 503, "runner_unavailable")
        assert voice.queue_in.empty()
        emit(sentence, first)
        emit(end, AUDIO_RESPONSE_DONE)
        await task
        assert (await received.get())["status"] == 200
    # A conversation that ends during the wait leaves the voice to the reading.
    with patch.object(VOICE, "IDLE_PATIENCE", 3):
        unit.session = object()
        task, _, received = post(input="Patient.", response_format="pcm")
        await asyncio.sleep(0.3)
        assert voice.queue_in.empty()
        unit.session = None
        sentence, end = await take(), await take()
        emit(sentence, first)
        emit(end, AUDIO_RESPONSE_DONE)
        await task
        assert (await received.get())["status"] == 200

    # An error no route answers itself still gets the error shape, without its details.
    async def broken():
        raise RuntimeError("PRIVATE")
    app.add_api_route("/v1/broken", broken, methods=["POST"])
    received = asyncio.Queue()
    request = {"type": "http", "method": "POST", "path": "/v1/broken", "query_string": b"",
               "headers": [(b"boubou-runner-key", RUNNER_KEY)], "asgi": {"spec_version": "2.3"}}
    try:
        await app(request, asyncio.Queue().get, received.put)
    except RuntimeError:
        pass  # Starlette re-raises after replying so the server can log it.
    failed(received)

    # A voice that makes no progress times out. Once audio has gone out, the stream is cut short instead.
    with patch.object(VOICE, "INFERENCE_IDLE", 1):
        for stream, started in ((False, False), (True, False), (False, True), (True, True)):
            task, _, received = post(input="Slow.", stream=stream)
            sentence, end = await take(), await take()
            if started:
                emit(sentence, first)
            await asyncio.wait({task}, timeout=5)
            assert task.done()
            if stream and started:
                assert isinstance(task.exception(), RuntimeError)
                assert (await received.get())["status"] == 200
                while not received.empty():
                    assert received.get_nowait().get("more_body")
            else:
                await task
                failed(received, 504, "runner_timeout")
            assert unit.cancel_scope.is_stale(sentence.cancel_generation)
        # Each block of audio resets the clock, so a reading longer than the limit finishes.
        task, _, received = post(input="Slow.", response_format="pcm")
        sentence, end = await take(), await take()
        for block in (first, last, first):
            await asyncio.sleep(0.4)
            emit(sentence, block)
        await asyncio.sleep(0.4)
        emit(end, AUDIO_RESPONSE_DONE)
        await task
        assert (await received.get())["status"] == 200
    task, _, received = post(input="Hello.", stream="false")
    await task
    assert (await received.get())["status"] == 400 and voice.queue_in.empty()
    if handler is Qwen and language == "english":
        with redirect_stdout(io.StringIO()) as output:
            await check_failures(voice, post, unit, "Vivian" if named_voices else default)
        assert "Partial this time." not in output.getvalue() and "Next." not in output.getvalue()


def check_kokoro_voice(local_kokoro_voices, model):
    """A voice loaded on one thread speaks on another. Only the real MLX ties a lazy load to its thread."""
    import mlx.core as mx
    from mlx_audio.tts.models.kokoro.pipeline import KokoroPipeline

    (model / "voices").mkdir(parents=True)
    mx.save_safetensors(str(model / "voices/ef_dora.safetensors"), {"voice": mx.random.normal((510, 1, 256))})
    with patch.object(KokoroPipeline, "load_single_voice", KokoroPipeline.load_single_voice):
        local_kokoro_voices(model)
        pack = KokoroPipeline.load_single_voice(SimpleNamespace(voices={}), "ef_dora")
    with ThreadPoolExecutor(1) as speaker:
        total = speaker.submit(lambda: (pack[5] * 2).sum().item()).result(timeout=20)
    assert np.isfinite(total), total


def check_own_voice(entry, folder):
    """A chosen voice that leaves the library fails its replies. No other voice speaks for it."""
    script = entry["configure_server"].__globals__
    voice = Qwen(Event(), Queue(), Queue(), ("english",))
    voice.process, voice._mlx_ref_audio_cache = Mock(return_value=iter(())), {}
    sentence = TTSInput(text="Hello.", response_key="reply", cancel_generation=3)
    base = object()
    with patch.dict(script, OWN="private", CLONES=str(folder), CLONER="base", weights={"base": base}, one_voice=Mock()), \
            patch.object(server, "create_app", Mock()):
        entry["configure_server"]()
        server.create_app([SimpleNamespace(handlers=[voice])])
        process = voice.process
        assert list(process(sentence)) == [] and voice.model is base
        assert (voice.ref_audio, voice.ref_text) == (str((folder / "private.wav").resolve()), "Hello.")
        script["weights"].pop("base")
        (unreadable,) = process(sentence)
        (folder / "private.wav").unlink()
        script["weights"]["base"] = base
        (missing,) = process(sentence)
        for event in (unreadable, missing):
            assert isinstance(event, ResponseFailedEvent) and "private" not in event.message
            assert (event.response_key, event.cancel_generation) == ("reply", 3)


def check_started_voice(entry, folder):
    """The model and recording that pipeline options name speak, though the library holds a clone."""
    script = entry["configure_server"].__globals__
    voice = Qwen(Event(), Queue(), Queue(), ("english",))
    voice.process, voice._mlx_ref_audio_cache = Mock(return_value=iter(())), {}
    voice.model = SimpleNamespace(config=SimpleNamespace(tts_model_type="voice_design"))
    voice.ref_audio, voice.ref_text = "mine.wav", "Mine."
    start, stock = (voice.model, "mine.wav", "Mine."), object()
    with patch.dict(script, OWN=None, CLONES=str(folder), CLONER="base", one_voice=Mock(),
                    weights={"base": object(), "custom_voice": stock}), patch.object(server, "create_app", Mock()):
        entry["configure_server"]()
        server.create_app([SimpleNamespace(handlers=[voice])])
        process = voice.process
        for speaker, expected in ((None, start), ("Ryan", (stock, None, "Mine.")), (None, start)):
            assert list(process(SimpleNamespace(speaker=speaker))) == []
            assert (voice.model, voice.ref_audio, voice.ref_text) == expected, speaker


if __name__ == "__main__":
    # `serve` names no voice, reader or folder. A folder alone must not give one to a visitor.
    with TemporaryDirectory() as directory, patch.dict(os.environ, BOUBOU_VOICES=directory):
        for name in ("BOUBOU_LINK_KEY", "BOUBOU_CLONER", "BOUBOU_VOICE", "BOUBOU_VOXCPM", "BOUBOU_OMNIVOICE"):
            os.environ.pop(name, None)
        entry = runpy.run_path(sys.argv[1])
        VOICE = entry["voice"]
        named = "configure_server" in entry
        if named:
            assert all(entry[key] is None for key in ("CLONER", "OWN", "VOXCPM", "OMNIVOICE"))
            check_clone_whisper(entry["load_clone_whisper"])
            record(Path(directory), "private")
            record(Path(directory), "ryan")
            lookup = Mock(wraps=entry["cloned"])
            entry["configure_server"].__globals__["cloned"] = lookup
        entry["voice"].wait_for_speech(RUNNER_KEY)
        check_transcript()
        if "local_kokoro_voices" in entry:
            check_kokoro_voice(entry["local_kokoro_voices"], Path(directory, "kokoro"))
            check_language_codes()
        asyncio.run(asyncio.wait_for(check_languages(entry["voice"].read_aloud), timeout=20))

        def launch(handler, names, *languages):
            catalog = {"voices": [{"id": name.lower(), "name": name} for name in names]}
            os.environ["BOUBOU_PUBLIC_VOICES"] = json.dumps(catalog)
            with patch.object(server, "create_app", server.create_app):
                entry["voice"].read_aloud()
                assert "BOUBOU_PUBLIC_VOICES" not in os.environ
                for language in languages:
                    case = check(handler, names, Path(directory), language)
                    asyncio.run(asyncio.wait_for(case, timeout=20))

        launch(Kitten, ["Kiki"], "english")
        # An external model's default is a public ID, never a speaker named "Default".
        launch(Qwen, ["Default"], "english")
        if named:
            # A subset deliberately omits one of Qwen's built-in speakers.
            launch(Qwen, ["Ryan", "Vivian", "Serena"], "english", "german")
            lookup.assert_not_called()
            record(Path(directory), "private")
            check_started_voice(entry, Path(directory))
            check_own_voice(entry, Path(directory))
