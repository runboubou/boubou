"""Drive the packaged HTTP handler and the pipeline's real queues without loading weights."""

import asyncio
import io
import json
import os
import runpy
import sys
import wave
from pathlib import Path
from queue import Queue
from tempfile import TemporaryDirectory
from threading import Event
from types import SimpleNamespace
from unittest.mock import Mock, patch

os.environ.setdefault("NLTK_DATA", str(Path(sys.executable).resolve().parents[1] / "nltk_data"))

import numpy as np
from speech_to_speech.api.openai_realtime import server
from speech_to_speech.api.openai_realtime.utils import StreamingPcm16Resampler
from speech_to_speech.baseHandler import BaseHandler
from speech_to_speech.pipeline import AUDIO_RESPONSE_DONE, CancelScope, EndOfResponse, TTSInput
from speech_to_speech.STT.base_stt_handler import BaseSTTHandler

RUNNER_KEY = b"a" * 64


def record(folder, name, pitch=200):
    with wave.open(str(folder / f"{name}.wav"), "wb") as wav:
        wav.setparams((1, 2, 16000, 0, "NONE", "NONE"))
        tone = np.sin(np.arange(48000) * (2 * np.pi * pitch / 16000))
        wav.writeframes((tone * 8000).astype("<i2").tobytes())
    (folder / f"{name}.json").write_text(json.dumps({"text": "Hello.", "language": "en"}))


class Voice(BaseHandler):
    _initial_speaker, language, model, ref_text = "Aiden", "english", None, None
    speaker = _initial_speaker

    def _model_type(self):
        return "custom_voice"

    def process(self, sentence):
        yield self.speaker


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


async def check(named_voices, folder):
    stop, scope = Event(), CancelScope()
    voice = Voice(stop, Queue(), Queue())
    voice.cancel_scope = scope
    model = SimpleNamespace(stop_event=stop, queue_in=Queue(), queue_out=Queue(), process=None, _generate=None)
    processor = SimpleNamespace(queue_in=model.queue_out, queue_out=voice.queue_in)
    unit = SimpleNamespace(handlers=[BaseSTTHandler(stop, Queue(), Queue()), model, processor, voice],
                           text_prompt_queue=model.queue_in, output_queue=voice.queue_out,
                           session=None, cancel_scope=scope)
    app = server.create_app(pool=[unit], stop_event=stop)
    await check_access(app)
    assert unit.session is None and voice.queue_in.empty()

    # A direct voice input may have neither a Realtime response key nor a generation.
    for fields in ({}, {"response_key": "direct"}, {"cancel_generation": scope.generation}):
        assert list(voice.process(TTSInput(text="Hello.", **fields))) == ["Aiden"]
        assert voice.cancel_scope is scope
    scope.cancel()
    scope.reset()
    assert not list(voice.process(TTSInput(text="Old.", cancel_generation=0)))

    def post(**fields):
        incoming, outgoing = asyncio.Queue(), asyncio.Queue()
        scope = {"type": "http", "method": "POST", "path": "/v1/audio/speech", "query_string": b"",
                 "headers": [(b"content-type", b"application/json"), (b"boubou-runner-key", RUNNER_KEY)],
                 "asgi": {"spec_version": "2.3"}}
        incoming.put_nowait({"type": "http.request", "body": json.dumps(fields).encode()})
        return asyncio.create_task(app(scope, incoming.get, outgoing.put)), incoming, outgoing

    async def take():
        return await asyncio.to_thread(voice.queue_in.get, timeout=3)

    def emit(sentence, block):
        voice.queue_out.put(voice.output_for_queue(block, sentence))

    task, client, _ = post(input="Already skipped.", stream=True)
    client.put_nowait({"type": "http.disconnect"})
    await task
    assert voice.queue_in.empty()

    first, last = np.arange(161, dtype="<i2"), np.arange(-162, 0, dtype="<i2").tobytes()
    converter = StreamingPcm16Resampler(16000, 24000)
    expected = converter.push(first.tobytes() + last) + converter.flush()
    if named_voices:
        # A reading must stay on the same built-in speaker across changes to the folder.
        def rename():
            for suffix in ("wav", "json"):
                (folder / f"new.{suffix}").rename(folder / f"renamed.{suffix}")

        for name, speaker, change in (
            ("private", "Aiden", lambda: record(folder, "private", 500)),
            ("new", "Aiden", lambda: record(folder, "new")),
            ("renamed", "Aiden", rename),
            ("ViViAn", "Vivian", lambda: record(folder, "vivian")),
            ("typo", "Aiden", lambda: (folder / "aiden.json").write_text("{")),
        ):
            task, _, received = post(input="First. Second.", voice=name, stream=True)
            for index in range(2):
                sentence = await take()
                if index:
                    change()
                assert list(voice.process(sentence)) == [speaker]
                assert voice.ref_audio is None and voice.ref_text is None
                emit(sentence, first)
            emit(await take(), AUDIO_RESPONSE_DONE)
            await task
            assert (await received.get())["status"] == 200
    for fields in ({"stream": True, "response_format": "pcm"}, {"stream": True},
                   {"stream": False, "response_format": "pcm"}, {}):
        task, _, received = post(input="Hello.", voice="vivian", **fields)
        sentence, end = await take(), await take()
        assert isinstance(end, EndOfResponse)
        if named_voices:
            assert list(voice.process(sentence)) == ["Vivian"]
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
        if not streaming:
            assert int(headers[b"content-length"]) == len(body)
        if fields.get("response_format") == "pcm":
            assert headers[b"content-type"] == b"audio/pcm" and body == expected
        else:
            assert headers[b"content-type"] == b"audio/wav"
            with wave.open(io.BytesIO(body)) as wav:
                assert wav.getparams()[:3] == (1, 2, 24000)
                assert wav.readframes(wav.getnframes()) == expected

    for stream, started in ((False, False), (True, False), (True, True)):
        task, client, received = post(input="One. Two.", stream=stream)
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
        if named_voices:
            assert list(voice.process(next_sentence)) == ["Aiden"]
        emit(sentence, first)
        emit(end, AUDIO_RESPONSE_DONE)
        emit(next_sentence, first)
        emit(next_sentence, last)
        emit(next_end, AUDIO_RESPONSE_DONE)
        await task
        assert (await received.get())["status"] == 200
        assert (await received.get())["body"] == expected
        assert unit.output_queue.empty()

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

    task, _, received = post(input="Empty.", stream=True)
    await take()
    emit(await take(), AUDIO_RESPONSE_DONE)
    await task
    assert (await received.get())["status"] == 500
    task, _, received = post(input="Hello.", stream="false")
    await task
    assert (await received.get())["status"] == 400 and voice.queue_in.empty()


if __name__ == "__main__":
    with TemporaryDirectory() as directory, patch.dict(os.environ, BOUBOU_VOICES=directory,
            BOUBOU_CLONER="base", BOUBOU_VOICE="private", BOUBOU_VOXCPM="vox", BOUBOU_OMNIVOICE="omni"):
        os.environ.pop("BOUBOU_LINK_KEY", None)
        entry = runpy.run_path(sys.argv[1])
        named = "configure_server" in entry
        if named:
            assert all(entry[key] is None for key in ("CLONES", "CLONER", "OWN", "VOXCPM", "OMNIVOICE"))
            record(Path(directory), "private")
            record(Path(directory), "aiden")
            lookup = Mock(wraps=entry["cloned"])
            entry["configure_server"].__globals__["cloned"] = lookup
        entry["voice"].wait_for_speech(RUNNER_KEY)
        entry["voice"].read_aloud()
        asyncio.run(asyncio.wait_for(check(named, Path(directory)), timeout=20))
        if named:
            lookup.assert_not_called()
