"""Replay server/http/realtime-examples.json over a WebSocket of the runner, with stand-ins for its models.
The tests of the macOS and Linux runners both run this in its own process, because it changes the whole runner.
The argument is the voice.py of the Mac runner, or the cuda.py of the Linux one."""

import asyncio
import base64
import json
import runpy
import sys
import tempfile
from contextlib import ExitStack
from pathlib import Path
from queue import Queue
from threading import Event, Thread
from time import sleep
from types import SimpleNamespace
from unittest.mock import MagicMock, Mock, patch

import numpy as np

HERE = Path(__file__).resolve().parent
KEY = b"test-runner-key"
# 0.2 seconds of speech at 24 kHz.
SPEECH = base64.b64encode(np.full(4800, 1000, "<i2").tobytes()).decode()

sys.path.insert(0, str(HERE))


def linux_model(cuda, stack):
    """The pinned handler of the Linux runner, with a scripted llama-server."""
    from test_cuda import SERVER
    from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler

    folder = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/tmp")))
    cuda.voice.RUNNER = folder
    server = folder / "llama-b11960/llama-server"
    server.parent.mkdir()
    server.write_text(f"#!{sys.executable} -IBS\n" + SERVER)
    server.chmod(0o700)
    stack.enter_context(patch.dict("os.environ", CUDA_VISIBLE_DEVICES="0"))  # SERVER expects it.
    stack.enter_context(cuda.local_model(folder / "examples"))

    def connect(stop, prompts, replies, **shared):
        return ResponsesApiModelHandler(stop, prompts, replies, setup_kwargs=dict(
            base_url=cuda.MODEL_URL, model_name="qwen", stream_batch_sentences=1, **shared))

    return connect, lambda reply: (folder / "examples.json").write_text(json.dumps(reply))


def mac_model(voice, stack):
    """The pinned handler of the Mac runner, with a scripted MLX model."""
    from speech_to_speech.LLM import language_model

    reply = {}

    def template(messages, tokenize, **options):
        prompt = "".join(f"<{message['role']}>{message['content']}" for message in messages) + "<assistant>"
        return {"input_ids": list(prompt)} if tokenize else prompt

    def tokens(*args, **options):
        text = reply.get("text")
        if call := reply.get("call"):  # As Qwen writes it.
            fields = "".join(f"<parameter={name}>\n{value}\n</parameter>\n"
                             for name, value in call["arguments"].items())
            text = f"<tool_call>\n<function={call['name']}>\n{fields}</function>\n</tool_call>"
        yield SimpleNamespace(text=text, finish_reason=None if reply.get("unfinished") else "stop")
        for _ in range(500 if reply.get("unfinished") else 0):
            sleep(0.01)
            yield SimpleNamespace(text="", finish_reason=None)

    class Model(language_model.LanguageModelHandler):
        def _load_model(self, *args):
            self.model = SimpleNamespace(args=SimpleNamespace(max_position_embeddings=262_144))
            self.tokenizer = SimpleNamespace(apply_chat_template=template, encode=list)
            self.gen_kwargs = {"max_new_tokens": 1024}

        def warmup(self):
            pass

    def connect(stop, prompts, replies, **shared):
        return Model(stop, prompts, replies, setup_kwargs=dict(device="cpu", backend="mlx", **shared))

    def say(new):
        reply.clear()
        reply.update(new)

    # No model here can read a prompt. test_prompt_cache.py has one that can.
    voice.KeptPrompt.read = lambda kept, generate, chat, once, *args, **options: generate(*args, **options)
    stack.enter_context(patch.object(language_model, "mlx_stream_generate", tokens, create=True))
    stack.enter_context(patch("torch.mps.empty_cache"))
    return connect, say


def start(voice, connect_model, heard):
    """The runner's app with its real stages, and a function that ends their threads. `heard` is what speech
    recognition returns."""
    import torch
    from speech_to_speech.api.openai_realtime import server
    from speech_to_speech.api.openai_realtime.pipeline_unit import NotifyingQueue, OutputSignal, PipelineUnit
    from speech_to_speech.api.openai_realtime.service import RealtimeService
    from speech_to_speech.LLM.lm_output_processor import LMOutputProcessor
    from speech_to_speech.pipeline.cancel_scope import CancelScope
    from speech_to_speech.pipeline.messages import Transcription
    from speech_to_speech.pipeline.speculative_turns import SpeculativeTurnTracker
    from speech_to_speech.STT.base_stt_handler import BaseSTTHandler
    from speech_to_speech.STT.transcription_notifier import TranscriptionNotifier
    from speech_to_speech.TTS.kitten_tts_handler import KittenTTSHandler
    from speech_to_speech.VAD.vad_handler import VADHandler

    class Ears(BaseSTTHandler):
        def setup(self):
            self.speculative_turns = turns

        def process(self, audio):
            yield Transcription(text=heard.get_nowait(), turn_id=audio.turn_id, turn_revision=audio.turn_revision)

    class Voice(KittenTTSHandler):
        def setup(self):
            self.voice, self.blocksize, self.cancel_scope, self.speculative_turns = "startup", 512, scope, turns

        def _resolve_voice(self, item):
            return self.voice

        def _generate_chunks(self, text, voice):
            yield np.full(1500 * len(text), 0.25, np.float32)

    stop, listen, scope, turns, signal = Event(), Event(), CancelScope(), SpeculativeTurnTracker(), OutputSignal()
    listen.set()
    audio, recorded, words, prompts, replies, sentences = (Queue() for _ in range(6))
    output, text = NotifyingQueue(signal=signal), NotifyingQueue(signal=signal)
    service = RealtimeService(text_prompt_queue=prompts, should_listen=listen, speculative_turns=turns)
    shared = {"cancel_scope": scope, "speculative_turns": turns}
    with patch.object(torch.hub, "load", return_value=(Mock(), None)):
        detector = VADHandler(stop, audio, recorded, setup_kwargs=dict(
            should_listen=listen, speculative_turns=turns, text_output_queue=text, smart_turn=False))
    processor = LMOutputProcessor(stop, replies, sentences, setup_kwargs=dict(text_output_queue=text, **shared))
    processor._observe_assistant_language = lambda text: None  # Keep language detection out of this test.
    handlers = [detector, Ears(stop, recorded, words),
                TranscriptionNotifier(stop, words, prompts, setup_kwargs={"text_output_queue": text}),
                connect_model(stop, prompts, replies, **shared), processor, Voice(stop, sentences, output)]
    app = server.create_app(pool=[PipelineUnit(
        index=0, service=service, cancel_scope=scope, should_listen=listen, response_playing=Event(),
        input_queue=audio, output_queue=output, text_output_queue=text, text_prompt_queue=prompts,
        handlers=handlers, output_signal=signal)], stop_event=stop)
    threads = [Thread(target=handler.run, daemon=True) for handler in handlers]
    for thread in threads:
        thread.start()

    def end():
        stop.set()
        for thread in threads:
            thread.join(10)

    return app, end


class Connection:
    """One WebSocket client, without a network."""

    def __init__(self, app):
        self.sent, self.received = asyncio.Queue(), asyncio.Queue()
        self.sent.put_nowait({"type": "websocket.connect"})
        self.task = asyncio.create_task(app({
            "type": "websocket", "path": "/v1/realtime", "raw_path": b"/v1/realtime", "root_path": "", "scheme": "ws",
            "query_string": b"", "headers": [(b"boubou-runner-key", KEY)], "subprotocols": [],
            "client": ("127.0.0.1", 1), "server": ("127.0.0.1", 2)}, self.sent.get, self.received.put))

    def send(self, event):
        self.sent.put_nowait({"type": "websocket.receive", "text": json.dumps(event)})

    async def next(self, seconds=5):
        message = await asyncio.wait_for(self.received.get(), seconds)
        return json.loads(message["text"]) if message["type"] == "websocket.send" else message

    async def close(self):
        self.sent.put_nowait({"type": "websocket.disconnect", "code": 1000})
        await asyncio.wait_for(self.task, 5)


class Case:
    """What the names of one case stand for, and how its events compare, as "reading" in the file says."""

    def __init__(self, connection):
        self.connection, self.values, self.playing = connection, {}, None

    def fill(self, value):
        """A client event with the values that the server gave."""
        if isinstance(value, dict):
            return {key: self.fill(item) for key, item in value.items()}
        if isinstance(value, list):
            return [self.fill(item) for item in value]
        if isinstance(value, str) and value.startswith("$"):
            return SPEECH if value == "$speech" else self.values[value]
        return value

    def match(self, shown, got, path):
        if isinstance(shown, dict):
            assert isinstance(got, dict), f"{path} is {got!r}"
            for key, value in shown.items():
                assert key in got, f"{path}.{key} is missing"
                self.match(value, got[key], f"{path}.{key}")
        elif isinstance(shown, list):
            assert isinstance(got, list) and len(got) == len(shown), f"{path} is {got!r}"
            for index, value in enumerate(shown):
                self.match(value, got[index], f"{path}[{index}]")
        elif shown == "$audio":
            pcm = base64.b64decode(got, validate=True)
            assert pcm and len(pcm) % 2 == 0, f"{path} is no PCM"
        elif isinstance(shown, str) and shown.startswith("$"):
            assert isinstance(got, str) and got, f"{path} is {got!r}"
            assert self.values.setdefault(shown, got) == got, f"{path} is not the earlier {shown}"
            assert list(self.values.values()).count(got) == 1, f"{path} is also another value than {shown}"
        elif path.endswith(".arguments"):
            assert json.loads(got) == json.loads(shown), f"{path} is {got!r}"
        else:
            assert type(got) is type(shown) and got == shown, f"{path} is {got!r}, not {shown!r}"

    async def next(self, seconds=5):
        """The next event that is not more audio of the same item."""
        while True:
            event = await self.connection.next(seconds)
            if self.playing is None or event["type"] != self.playing["type"]:
                self.playing = None
                return event
            self.match(self.playing, event, event["type"])

    async def expect(self, shown):
        event = await self.next()
        assert event["type"] == shown["type"], f"{event} arrived instead of {shown['type']}"
        delta = shown.get("delta")
        if delta == "$audio":
            self.playing = shown
        elif delta is not None:
            while event["delta"] != delta and delta.startswith(event["delta"]):
                more = await self.connection.next()
                self.match({**shown, "delta": more.get("delta")}, more, "a further " + shown["type"])
                event["delta"] += more["delta"]
        self.match(shown, event, event["type"])


async def replay(app, case, say, heard):
    connection = Connection(app)
    run = Case(connection)
    assert (await connection.next())["type"] == "websocket.accept"
    steps = case["steps"]
    if "server" not in steps[0]:
        steps = [{"server": [{"type": "session.created"}]}, *steps]
    for number, step in enumerate(steps):
        (kind, content), = step.items()
        try:
            if kind == "model":
                say(content)
            elif kind == "recognizer":
                heard.put(content)
            elif kind == "client":
                for event in content:
                    connection.send(run.fill(event))
            else:
                assert kind == "server", kind
                for event in content:
                    await run.expect(event)
        except (AssertionError, TimeoutError) as error:
            raise AssertionError(f"{case['name']}, step {number}: {error or 'an event is missing'}") from None
    try:
        raise AssertionError(f"{case['name']}: {await run.next(0.2)} arrived after the end")
    except TimeoutError:
        pass
    await connection.close()


async def replay_all(app, say, heard):
    from speech_to_speech.api.openai_realtime import websocket_router

    async with app.router.lifespan_context(app):
        for case in json.loads((HERE.parent / "server/http/realtime-examples.json").read_text("utf-8"))["cases"]:
            await replay(app, case, say, heard)
            await asyncio.wait_for(asyncio.gather(*websocket_router._release_tasks), 5)


def main(path):
    linux = Path(path).name == "cuda.py"
    if linux:  # Its tests run without torch. SciPy looks for the class.
        sys.modules["torch"] = MagicMock(Tensor=type("Tensor", (), {}))
        import cuda
        voice = cuda.voice
    else:
        voice = SimpleNamespace(**runpy.run_path(path))
    # As run() in voice.py changes the runner, except for its models and prompts.
    voice.keep_heard_wide_text()
    voice.disable_tool_prefetch()
    voice.drop_failure_text()
    voice.speak_by_sentence()
    voice.wait_for_speech(KEY)
    voice.end_input_on_request()
    voice._send_at_24k()
    with ExitStack() as stack:
        connect_model, say = linux_model(cuda, stack) if linux else mac_model(voice, stack)
        heard = Queue()
        app, end = start(voice, connect_model, heard)
        stack.callback(end)
        asyncio.run(replay_all(app, say, heard))


if __name__ == "__main__":
    main(sys.argv[1])
