"""Exercise the staged Realtime composition without a GPU or model weights."""

import base64
import json
import logging
import os
import secrets
import socket
import subprocess
import sys
import time
import traceback
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing, contextmanager
from dataclasses import replace
from http.client import HTTPConnection
from http.server import HTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Event, Thread
from unittest.mock import Mock, patch


PRIVATE = Path(sys.executable).with_name("python311._pth").is_file()
# Leave room for cleanup inside run_case's 180-second subprocess deadline.
STARTUP_TIMEOUT = 150
LITERAL_READING = "Keep [/red] and [bold as written."
RAW_REPLY = f"**Look up.** {LITERAL_READING} Then come back."
SPOKEN_REPLY = f"Look up. {LITERAL_READING} Then come back."
EXACT = "  Réponds en français, texte brut.\n"
LINK_PIECES = ["private-fixture. One more.", *["Read this aloud."] * 10]
LINK_READING = " ".join(LINK_PIECES) + " "


class RealtimeTest(unittest.TestCase):
    def run_case(self, case):
        import build_runtime
        from test_responses import Fixture, completed_calls, deltas, message

        http = self.enterContext(HTTPServer(("127.0.0.1", 0), Fixture))
        http.mode = 503 if case == "warmup" else 200
        if case == "service":
            http.mode = (deltas(RAW_REPLY), completed_calls(message(RAW_REPLY)))
        http.requests, http.cut, http.resume = [], False, Event()
        if case == "reply":  # The model ends in the middle of this one.
            http.mode = (deltas("OK"), completed_calls(message("OK")))
        else:
            http.resume.set()
        worker = Thread(target=http.serve_forever, args=(0.01,))
        worker.start()
        self.addCleanup(worker.join)
        self.addCleanup(http.shutdown)

        work = Path(self.enterContext(TemporaryDirectory()))
        env = dict(os.environ, OPENAI_LOG="debug", OPENAI_API_KEY="ambient-key", AZURE_OPENAI_AD_TOKEN="ambient-ad",
                   OPENAI_BASE_URL="https://unused.invalid", OPENAI_ADMIN_KEY="ambient-admin",
                   OPENAI_CUSTOM_HEADERS="X-Extra: ambient-key", BOUBOU_REPLY_LANGUAGE="French",
                   FASTAPI_OTEL_AUTO_CONFIGURE="true", OTEL_PROPAGATORS="tracecontext,baggage,b3",
                   OTEL_PYTHON_TRACER_PROVIDER="sdk_tracer_provider",
                   BOUBOU_LINK_KEY="a" * 32, DEBUG_MIMI="1", FIRST_CHUNK_LENGTH_SECONDS="invalid",
                   WEB_CONCURRENCY="invalid", FORWARDED_ALLOW_IPS="*", WEBSOCKETS_MAX_NUM_HEADERS="invalid",
                   TMPDIR=str(work), TEMP=str(work), TMP=str(work))
        # Discovery puts the checkout first. Start a fresh interpreter with
        # python311._pth, or stage the same scripts separately on Linux.
        if not PRIVATE:
            build_runtime.stage_scripts(work)
            env["PYTHONPATH"] = os.pathsep.join([str(work), *sys.path])
        result = subprocess.run(
            [sys.executable, "-I" if PRIVATE else "-P", "-B", str(Path(__file__).resolve()), case,
             str(http.server_port)], cwd=work, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=180,
        )
        if case in ("stuck", "stuck_setup"):
            self.assertEqual(result.returncode, 1, result.stdout)
            self.assertIn(b"retiring model", result.stdout)
        elif case == "stuck_child":
            self.assertEqual(result.returncode, 71, result.stdout)
        else:
            self.assertEqual(result.returncode, 0, result.stdout)
        self.assertNotIn(b"private-fixture", result.stdout)
        responses = "/v1/responses"
        for path, headers, body in http.requests:
            self.assertEqual(body["model"], "qwen")
            self.assertTrue(headers.get("Authorization", "").startswith("Bearer "))
            self.assertFalse("ambient-key" in str(headers))
        if case == "service":
            self.assertEqual([path for path, _, _ in http.requests],
                             [responses] + [responses + "/input_tokens", responses] * 5)
            for (_, _, count), (_, _, sent) in zip(http.requests[1::2], http.requests[2::2]):
                self.assertEqual(count, {k: v for k, v in sent.items() if k not in ("stream", "max_output_tokens")})
            return [body for _, _, body in http.requests[::2]]
        self.assertTrue(all(path == responses for path, _, _ in http.requests))
        return [body for _, _, body in http.requests]

    def test_standalone(self):
        warmup, spoken, text = self.run_case("standalone")
        self.assertFalse(warmup.get("stream"))
        for body, limit in ((spoken, 128), (text, 1024)):
            self.assertTrue(body["stream"])
            self.assertEqual(body["max_output_tokens"], limit)
            system, context, user = body["input"]
            instructions = system["content"][0]["text"]
            self.assertEqual(instructions.count("Always reply in English."), 1)
            self.assertNotIn("French", instructions)
            self.assertEqual(context["content"][0]["text"], "[context, not said by the user] fixture")
            self.assertEqual(user["content"][0]["text"], "private-fixture")
        self.assertIn("Call a tool only when the user asks you", str(spoken["input"]))
        self.assertIn("Keep replies brief by default", str(spoken["input"]))
        # Only the spoken prompt says what the context marks mean.
        for body, count in ((spoken, 1), (text, 0)):
            self.assertEqual(body["input"][0]["content"][0]["text"].count("never read them out"), count)

    def test_link_speech_skips_the_model(self):
        warmup, = self.run_case("linked")
        self.assertFalse(warmup.get("stream"))

    def test_warmup_failure(self):
        self.assertEqual(len(self.run_case("warmup")), 1)

    def test_pocket_failure_after_warmup(self):
        self.assertEqual(len(self.run_case("pocket")), 1)

    def test_model_exits_during_pocket_setup(self):
        self.assertEqual(len(self.run_case("exited")), 1)

    def test_private_service(self):
        warmup, turn, spoken, followup, heard, exact = self.run_case("service")
        self.assertFalse(warmup.get("stream"))
        self.assertTrue(turn["stream"])
        self.assertEqual(turn["input"][-1]["content"][0]["text"], "private-fixture")
        self.assertEqual([item["role"] for item in spoken["input"]], ["system", "user"])
        self.assertEqual(spoken["input"][1]["content"][0]["text"], "private-fixture\n\nReply in English.")
        # A blank message follows the last reply. Without it, the model server would continue that reply.
        # For the second one, the host said that playback stopped after the first of two sentences.
        for body, reply in ((followup, SPOKEN_REPLY), (heard, f"Look up. {LITERAL_READING}")):
            self.assertEqual([item["content"][0]["text"] for item in body["input"][2:3] + body["input"][-1:]],
                             [reply, ""])
        # The last four share a session with exact instructions. Only the isolated one is without rules.
        for body, rules in ((turn, "Text Rules"), (spoken, "Voice Rules"), (followup, "Text Rules")):
            system = body["input"][0]["content"][0]["text"]
            self.assertIn(rules, system)
            self.assertEqual(system.count("Always reply in English."), 1)
        self.assertNotIn("Keep replies brief by default", str(spoken["input"]))
        self.assertEqual([item["content"][0]["text"] for item in exact["input"]], [EXACT, "private-fixture"])

    def test_service_failures(self):
        cases = ("child", "reply", "pipeline", "return", "raise", "partial", "lifespan",
                 "listen", "lost", "shutdown", "stuck", "stuck_child", "stuck_setup")
        # Each case spends about ten seconds importing the runtime in an interpreter of its own.
        with ThreadPoolExecutor(4) as pool:
            results = [pool.submit(self.run_case, case) for case in cases]
        for case, result in zip(cases, results):
            with self.subTest(case=case):
                self.assertEqual(len(result.result()), 2 if case == "reply" else 1)


def check_reservations():
    import boubou_realtime

    def reject(sock):
        with unittest.TestCase().assertRaises(ValueError):
            boubou_realtime.serve(sock, Event())
        assert sock.fileno() == -1

    reject(socket.socket())
    udp = socket.socket(type=socket.SOCK_DGRAM)
    udp.bind(("127.0.0.1", 0))
    reject(udp.dup())
    with patch.object(socket.socket, "type", socket.SOCK_STREAM):
        reject(udp)
    if socket.has_ipv6:
        reject(socket.socket(socket.AF_INET6))
    with patch.object(socket.socket, "getsockname", return_value=("0.0.0.0", 1234)):
        reject(socket.socket())
    listener = socket.socket()
    listener.bind(("127.0.0.1", 0))
    listener.listen()
    with socket.create_connection(listener.getsockname(), timeout=5):
        reject(listener.accept()[0])
    reject(listener)


def check_channel(address, key, link):
    from websockets.exceptions import InvalidStatus
    from websockets.sync.client import connect

    path = "/v1/realtime"
    url = f"ws://127.0.0.1:{address[1]}"
    header = ("BouBou-Runner-Key", key.decode())
    check = unittest.TestCase()
    for route in ("/", "/docs", "/v1/pool", "/v1/responses", "/v1/realtime/calls", path):
        with closing(HTTPConnection(*address, timeout=5)) as http:
            method = "POST" if route.endswith(("calls", "responses")) else "GET"
            http.request(method, route, headers={header[0]: header[1]})
            with http.getresponse() as response:
                assert response.status == 403 and not response.read()
    for route, headers in ((path, []), (path, [(header[0], link)]), (path, [header, header]),
                           ("/v1/pool", [header]), ("/v1/%72ealtime", [header])):
        with check.assertRaises(InvalidStatus) as error, connect(url + route, proxy=None, additional_headers=headers):
            raise AssertionError("Unexpected upgrade")
        assert error.exception.response.status_code == 403
    forwarded = [header, ("X-Forwarded-For", "192.0.2.1"), ("X-Forwarded-Proto", "https")]
    with connect(url + path, proxy=None, additional_headers=forwarded, subprotocols=["realtime"]) as ws:
        assert ws.subprotocol == "realtime" and json.loads(ws.recv(5))["type"] == "session.created"
        with connect(url + path, proxy=None, additional_headers=[header]) as busy:
            assert json.loads(busy.recv(5))["error"]["type"] == "session_limit_reached"

        said = []

        def answer(request, kind=None, *, readings=0):
            ws.send(json.dumps(request))
            assert json.loads(ws.recv(5))["type"] == "response.created"
            deltas = []
            captions = []
            said.clear()
            pcm_bytes = 0
            while True:
                event = json.loads(ws.recv(5))
                if event["type"] == kind:
                    deltas.append(event["delta"])
                if event["type"] == "response.output_audio.delta":
                    pcm_bytes += len(base64.b64decode(event["delta"]))
                if event["type"] == "response.output_audio_transcript.done":
                    captions.append(event["transcript"])
                    said.append(event["item_id"])
                if event["type"] == "response.done":
                    assert event["response"]["status"] == "completed"
                    assert pcm_bytes == readings * 1536 * 2
                    if kind == "response.output_audio_transcript.delta":
                        assert captions == [SPOKEN_REPLY]
                        assert event["response"]["output"][0]["content"][0]["transcript"] == SPOKEN_REPLY
                        assert event["response"]["usage"]["output_tokens"] == 8
                    return deltas

        message = {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "private-fixture"}]}
        ask = {"type": "response.create", "response": {
            "conversation": "none", "input": [message], "tools": [], "output_modalities": ["text"],
        }}
        assert "".join(answer(ask, "response.output_text.delta")) == RAW_REPLY
        audio = {"output": {"format": {"type": "audio/pcm", "rate": 24000}}}
        settings = {"type": "realtime", "audio": audio, "exact_instructions": True, "app_reply_length": True}
        # Pocket speaks only English here.
        ws.send(json.dumps({"type": "session.update", "session": {**settings, "reply_language": "fr"}}))
        error = json.loads(ws.recv(5))["error"]
        assert (error["code"], error["param"]) == ("invalid_value", "session.reply_language"), error
        ws.send(json.dumps({"type": "session.update", "session": {**settings, "reply_language": "en"}}))
        receipt = json.loads(ws.recv(5))
        assert receipt["reply_language_confirmed"] is True and receipt["session"]["reply_language"] == "en"
        assert receipt["type"] == "session.updated" and receipt["exact_instructions_confirmed"] is True
        # The spoken reply below has three sentences. A runner that cuts them must not confirm this.
        assert receipt["app_reply_length_confirmed"] is True
        spoken = {"type": "response.create", "response": {"input": [message], "output_modalities": ["audio"]}}
        assert "".join(answer(spoken, "response.output_audio_transcript.delta", readings=2)) == SPOKEN_REPLY
        item, = said
        followup = {"type": "response.create", "response": {"output_modalities": ["text"]}}
        assert "".join(answer(followup, "response.output_text.delta")) == RAW_REPLY
        ws.send(json.dumps({"type": "conversation.item.truncate", "item_id": item, "content_index": 0,
                            "audio_end_ms": 64}))
        assert "".join(answer(followup, "response.output_text.delta")) == RAW_REPLY
        ask["response"]["instructions"] = EXACT
        assert "".join(answer(ask, "response.output_text.delta")) == RAW_REPLY
        speak = {"type": "boubou.link.speak", "event_id": "line", "text": LINK_READING, "key": link}
        # Pocket takes a line of several sentences as one input for each.
        answer(speak, readings=len(LINK_PIECES))


def check_service(case, options):
    import boubou_realtime

    if case == "service":
        check_reservations()

    class Listener(socket.socket):
        def listen(self, backlog):
            if case == "listen":
                raise OSError("private-fixture")
            return super().listen(backlog)

    sock = Listener()
    sock.bind(("127.0.0.1", 0))
    address = sock.getsockname()
    owner, release, shutdown, blocked = Event(), Event(), Event(), Event()
    key = options["runner_key"]
    application = boubou_realtime.application
    make_server = boubou_realtime._server
    workers, cleaned = [], []
    check = unittest.TestCase()

    def listening():
        return sock.getsockopt(socket.SOL_SOCKET, socket.SO_ACCEPTCONN)

    def observe_server(*args):
        nonlocal server
        server = make_server(*args)
        return server

    @contextmanager
    def observed(**kwargs):
        nonlocal runner
        assert not listening()
        with application(**kwargs) as runner:
            assert not listening()
            app = runner.app

            async def channel(scope, receive, send):
                if scope["type"] == "websocket":
                    assert scope["client"][0] == "127.0.0.1" and scope["scheme"] == "ws"

                async def forward(event):
                    if (case == "lost" and event["type"] == "websocket.send"
                            and json.loads(event["text"])["type"] == "session.updated"):
                        # A full write buffer blocks the send and defers the transport's close.
                        connection, = server.server_state.connections
                        connection.pause_writing()
                        connection.transport.close = Mock()
                        blocked.set()
                    if event["type"] == "lifespan.startup.complete":
                        assert not listening() and len(workers) == 6
                        assert all(thread.is_alive() for thread in workers)
                        if case == "lifespan":
                            raise RuntimeError("private-fixture")
                    if event["type"] == "lifespan.shutdown.complete":
                        shutdown.set()
                        if case == "shutdown":
                            raise RuntimeError("private-fixture")
                    await send(event)

                await app(scope, receive, forward)

            runner = replace(runner, app=channel)
            if case in ("return", "raise", "stuck", "stuck_child"):
                def work():
                    release.wait()
                    if case == "raise":
                        raise RuntimeError("private-fixture")

                runner.unit.handlers[0].run = work
            try:
                yield runner
            finally:
                cleaned.append(sock.fileno() == -1 and runner.stop_event.is_set()
                               and all(thread.ident is not None and not thread.is_alive() for thread in workers))

    def launch(*args, **kwargs):
        thread = Thread(*args, **kwargs)
        if runner is not None:
            if case == "partial" and kwargs["args"][0] is runner.unit.handlers[3]:
                thread.start = Mock(side_effect=RuntimeError("private-fixture"))
            else:
                # Thread.start() may return before the target gets its first timeslice.
                workers.append(thread)
        return thread

    def wait_for(ready, timeout):
        deadline = time.monotonic() + timeout
        while not ready():
            assert not service.done() and time.monotonic() < deadline
            time.sleep(0.01)

    runner = server = None
    with (patch.object(boubou_realtime, "application", observed), patch.object(boubou_realtime, "Thread", launch),
          patch.object(boubou_realtime, "_server", observe_server),
          ThreadPoolExecutor(1) as pool):
        service = pool.submit(boubou_realtime.serve, sock, owner, **options)
        try:
            startup_failure = case in ("partial", "lifespan", "listen", "warmup", "stuck_setup")
            if not startup_failure:
                wait_for(listening, STARTUP_TIMEOUT)
                from websockets.exceptions import ConnectionClosed
                from websockets.sync.client import connect

                if case == "service":
                    check_channel(address, key, options["link_key"])
                    wait_for(lambda: runner.unit.session is None, 5)
                with connect(f"ws://127.0.0.1:{address[1]}/v1/realtime", proxy=None,
                             additional_headers={"boubou-runner-key": key.decode()}) as ws:
                    assert json.loads(ws.recv(5))["type"] == "session.created"
                    if case in ("service", "shutdown", "stuck"):
                        owner.set()
                    elif case in ("child", "stuck_child"):
                        runner.model_process.poll.return_value = 0
                    elif case == "reply":
                        ws.send(json.dumps({"type": "response.create", "response": {
                            "output_modalities": ["text"], "input": [{
                                "type": "message", "role": "user",
                                "content": [{"type": "input_text", "text": "private-fixture"}]}]}}))
                        while json.loads(ws.recv(5))["type"] != "response.output_text.delta":
                            pass
                        # The app can react to the broken reply before the watchdog sees the exit.
                        owner.set()
                        runner.model_process.poll.return_value = 0
                    elif case == "pipeline":
                        runner.stop_event.set()
                    elif case == "lost":
                        listener, = server.servers
                        ws.send(json.dumps({"type": "session.update", "session": {"type": "realtime"}}))
                        assert blocked.wait(5)
                        listener.get_loop().call_soon_threadsafe(listener.close)
                    else:
                        release.set()
                    with check.assertRaises(ConnectionClosed):
                        while ws.recv(5):
                            assert case == "reply"
            if case == "service":
                service.result(timeout=10)
            else:
                with check.assertRaises(RuntimeError) as error:
                    service.result(timeout=STARTUP_TIMEOUT if startup_failure else 10)
                assert "private-fixture" not in "".join(traceback.format_exception(error.exception))
                status = getattr(error.exception, "exit_status", 1)
                assert status == (71 if case in ("child", "reply") else 1), status
        finally:
            owner.set()
            release.set()
    assert sock.fileno() == -1
    if server is not None:
        assert not server.server_state.connections
    with socket.socket() as probe:
        probe.settimeout(0.2)
        assert probe.connect_ex(address) != 0
    assert shutdown.is_set() == (case not in ("warmup", "partial", "lifespan"))
    if case != "warmup":
        assert cleaned == [True] and len(workers) == (3 if case == "partial" else 6)


def check_application(runner, key, link):
    import boubou_voice
    import openai
    import torch
    from fastapi.testclient import TestClient
    from speech_to_speech.LLM import base_openai_compatible_language_model as llm
    from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler
    from speech_to_speech.pipeline.messages import AUDIO_RESPONSE_DONE, GenerateResponseRequest, TTSInput
    from speech_to_speech.pipeline.transcript_logging import transcript_for_log
    from starlette.websockets import WebSocketDisconnect

    unit = runner.unit
    vad, stt, notifier, model, processor, tts = unit.handlers
    assert openai.azure_ad_token is None
    assert not [name for name in os.environ if name.startswith("OPENAI_")]
    assert "FASTAPI_OTEL_AUTO_CONFIGURE" not in os.environ
    assert "BOUBOU_DECISION_MODEL" not in os.environ
    assert torch.get_num_threads() == 1
    assert vad.vad == "silero" and vad.iterator.min_silence_samples == 30 * 16000
    assert vad.smart_turn_analyzer is not None
    if link:  # Its host installed no files to recognize speech with.
        assert not list(stt.process(None)) and not hasattr(stt, "backend")
    else:
        assert stt.backend == "nano_parakeet" and stt.device == "cpu" and stt.sample_rate == 16000
    assert tts.device == "cpu"
    assert (tts.voice, tts.language) == ("alba", "english_2026-10")
    assert vad.sample_rate == 16000 and tts.sample_rate == 24000
    assert isinstance(model, ResponsesApiModelHandler) and model.stream and not model.enable_lang_prompt
    assert model.queue_in is notifier.queue_out is unit.text_prompt_queue
    assert model.queue_out is processor.queue_in
    assert model.cancel_scope is unit.cancel_scope is tts.cancel_scope
    assert model.speculative_turns is unit.service.speculative_turns is vad.speculative_turns
    assert all(handler.stop_event is runner.stop_event for handler in unit.handlers)
    assert not runner.stop_event.is_set() and not model.client.is_closed()
    assert llm.PROVIDER_FAILURE_FALLBACK == ""
    assert "private-fixture" not in transcript_for_log("private-fixture")
    logging.getLogger("pocket_tts.models.text_chunking").warning("private-fixture")

    def read(item):
        # The fixture supplies 64 ms of 24 kHz audio to the real Pocket handler.
        blocks = list(tts.process(item))
        assert [len(block) for block in blocks] == [768, 768]
        return b"".join(block.tobytes() for block in blocks)

    with TestClient(runner.app) as client:
        header = ("boubou-runner-key", key.decode())
        assert client.get("/v1/pool").status_code == 403
        assert client.get("/v1/pool", headers=[header, header]).status_code == 403
        assert client.get("/v1/pool", headers=[header]).json()["size"] == 1
        for path in ("/docs", "/docs/oauth2-redirect", "/redoc", "/openapi.json"):
            assert client.get(path).status_code == 403
            assert client.get(path, headers=[header]).status_code == 404
        # speech-to-speech mounts both proxy routes even when forwarding is disabled.
        assert client.post("/v1/responses", headers=[header]).status_code == 501
        try:
            with client.websocket_connect("/v1/realtime", headers={"boubou-runner-key": link or "wrong"}):
                raise AssertionError("Accepted a wrong runner key")
        except WebSocketDisconnect as error:
            assert error.code == 1008 and unit.session is None

        with client.websocket_connect("/v1/realtime", headers={header[0]: header[1]}) as ws:
            created = ws.receive_json()
            assert created["type"] == "session.created"
            assert created["session"].get("decision_model", "disabled") == "disabled"
            detection = created["session"]["audio"]["input"]["turn_detection"]
            assert (detection["type"], detection["silence_duration_ms"]) == ("server_vad", 30_000)
            session = unit.session.session_id
            state = unit.service._state(session)
            with patch.object(boubou_voice, "local_module") as loader:
                ws.send_json({"type": "session.update", "session": {
                    "type": "realtime", "decision_model": "enabled", "tools": [], "tool_choice": "auto",
                }})
                event = ws.receive_json()
                if link:
                    loader.assert_called_once_with("boubou_decision")
                    directory, device = loader.return_value.Decider.call_args.args
                    assert directory == str(Path.cwd() / "Action 语音")
                    assert sys.platform != "win32" or device == "cpu"
                    assert event["type"] == "session.updated" and event["decision_model_confirmed"] is True
                    assert event["long_reply_confirmed"] == {"maximum_characters": 4096}
                    assert event["session"]["decision_model"] == "enabled"
                else:
                    loader.assert_not_called()
                    assert event["type"] == "error" and event["error"]["code"] == "decision_model_unavailable"
            state.generation_done_tool_calls["reply"] = {"call"}
            assert not unit.service.response.maybe_start_tool_followup_prefetch(session)
            state.generation_done_tool_calls.clear()
            ws.send_json({"type": "boubou.input_audio_boundary"})
            speak = {"type": "boubou.link.speak", "event_id": "line", "text": LINK_READING}
            for wrong in ("a" * 32, key.decode()):
                ws.send_json(dict(speak, key=wrong))
                assert ws.receive_json()["type"] == "error"
            assert unit.text_prompt_queue.empty()
            assert not list(vad.process(unit.input_queue.get_nowait()))
            if link:
                output = {"format": {"type": "audio/pcm", "rate": 24000}}
                ws.send_json({"type": "session.update", "session": {"type": "realtime", "audio": {"output": output}}})
                assert ws.receive_json()["type"] == "session.updated"
                ws.send_json(dict(speak, key=link))
                assert ws.receive_json()["type"] == "response.created"
                item = unit.text_prompt_queue.get_nowait()
                assert isinstance(item, TTSInput) and item.text == speak["text"]
                assert not list(model.process(item))
                pieces = [tts.queue_in.get_nowait() for _ in LINK_PIECES]
                assert [piece.text for piece in pieces] == LINK_PIECES
                assert {piece.response_key for piece in pieces} == {item.response_key}
                audio = b"".join(map(read, pieces))
                assert list(tts.process(tts.queue_in.get_nowait())) == [AUDIO_RESPONSE_DONE]
                events = unit.service.encode_audio_chunk(session, audio, item.response_key)
                events += unit.service.finish_audio_output(session, item.response_key)
                deltas = (e.delta for e in events if e.type == "response.output_audio.delta")
                assert sum(len(base64.b64decode(delta)) for delta in deltas) == len(LINK_PIECES) * 1536 * 2
                return

            read(TTSInput(text="private-fixture"))
            read(TTSInput(text=LITERAL_READING))
            for mode in ("audio", "text"):
                messages = [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}
                            for text in ("[context, not said by the user] fixture", "private-fixture")]
                request = GenerateResponseRequest(runtime_config=state.runtime_config, language_code="fr", response={
                    "conversation": "none", "input": messages, "tools": [], "output_modalities": [mode],
                })
                unit.text_prompt_queue.put(request)
                *_, end = model.process(model.queue_in.get_nowait())
                assert end.status == "completed" and not end.error
                assert list(tts.process(end)) == [AUDIO_RESPONSE_DONE]
            check_settings(ws, unit.service, session)
            check_running_call(ws)


def check_settings(ws, service, session):
    def update(**settings):
        ws.send_json({"type": "session.update", "session": {"type": "realtime", "audio": {"input": settings}}})
        return ws.receive_json()

    def interruption():
        return service.session_min_interruption_words(session), service.session_false_interruption_timeout_s(session)

    assert interruption() == (0, 2)
    chosen = {"type": "server_vad", "min_interruption_words": 2, "false_interruption_timeout_ms": 900}
    event = update(turn_detection=chosen)
    assert event["type"] == "session.updated", event
    detection = event["session"]["audio"]["input"]["turn_detection"]
    assert {name: detection[name] for name in chosen} == chosen
    assert interruption() == (2, 0.9)
    # Parakeet covers English, but it does not follow the choice of a language.
    error = update(transcription={"language": "en"})["error"]
    assert (error["code"], error["param"]) == ("unsupported_parameter", "session.audio.input.transcription.language")


def check_running_call(ws):
    for item in ({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Look it up."}]},
                 {"type": "function_call", "name": "lookup", "call_id": "running", "arguments": "{}"}):
        ws.send_json({"type": "conversation.item.create", "item": item})
        assert ws.receive_json()["type"] == "conversation.item.created"
    ws.send_json({"type": "response.create"})  # The call holds back no reply.
    assert ws.receive_json()["type"] == "response.created"


def exercise(case, port):
    import boubou_realtime
    import boubou_speech
    import boubou_voice
    import launch_llama
    import parakeet
    import pocket
    import vad

    root = Path.cwd()
    os.environ.pop("BOUBOU_DECISION_MODEL", None)
    if case == "linked":
        os.environ["BOUBOU_DECISION_MODEL"] = str(root / "Action 语音")
    else:
        (root / "stt").mkdir()
    site = Path(sys.executable).parent / "Lib/site-packages" if PRIVATE else root
    for module in (boubou_realtime, boubou_voice, boubou_speech, launch_llama):
        assert Path(module.__file__).parent == site
    sys.argv[:] = [str(root / "runner.py"), "--log_transcripts"]
    (root / "runner.args").write_text("--num_pipelines 3 --enable_llm_proxy --log_transcripts --device cuda")
    logging.basicConfig(level=logging.DEBUG, force=True)
    key = secrets.token_hex(32).encode()
    link = secrets.token_hex(16) if case in ("linked", "service") else None
    options = dict(server_dir=root / "server", model_dir=root / "model", parakeet_dir=root / "stt",
                   pocket_dir=root / "tts", vad_dir=root / "vad", luid=42, node=2, runner_key=key, link_key=link)
    check = unittest.TestCase()
    if case == "standalone":
        for field, invalid in (("runner_key", [key.decode(), key[:-1], b"F" * 64, key + b"\n"]),
                               ("link_key", [b"a" * 32, "", "a" * 64, "F" * 32, "a" * 32 + "\n"])):
            for value in invalid:
                with check.assertRaises(ValueError), boubou_realtime.application(**{**options, field: value}):
                    raise AssertionError("Invalid key accepted")
    process = Mock()
    process.poll.return_value = None
    if case.startswith("stuck"):
        boubou_realtime.SHUTDOWN_TIMEOUT = 2
        process.kill.side_effect = lambda: print("retiring model", flush=True)
    original = boubou_speech.prepare
    with ExitStack() as patches:
        if not PRIVATE:
            # Only the Windows interpreter ships the redistributable and NLTK data.
            patches.enter_context(patch.object(boubou_speech, "check_redist"))
            patches.enter_context(patch.object(boubou_speech, "check_data"))
            patches.enter_context(patch("nltk.data.find"))
        graph = root / "vad" / vad.SMART_TURN
        patches.enter_context(patch.object(vad, "verify", return_value=(b"silero", graph)))
        verify = patches.enter_context(patch.object(pocket, "verify", return_value=root / "tts"))
        load = patches.enter_context(patch.object(parakeet, "load_model"))

        client = analyzer = None
        readings = []

        def prepare(**kwargs):
            nonlocal client, analyzer
            pipeline = original(**kwargs)
            import openai
            import torch

            client = patches.enter_context(patch.object(openai, "OpenAI", wraps=openai.OpenAI))
            patches.enter_context(patch("torch.jit.load"))
            analyzer = patches.enter_context(patch("speech_to_speech.VAD.smart_turn.SmartTurnAnalyzer"))
            patches.enter_context(patch("speech_to_speech.STT.parakeet_tdt_handler.warm_language_detector"))
            voice = patches.enter_context(patch("pocket_tts.TTSModel.load_model"))
            voice.return_value.sample_rate = 24000

            def read(state, text, **kwargs):
                readings.append(text)
                yield torch.zeros(1536)

            voice.return_value.generate_audio_stream.side_effect = read
            if case in ("pocket", "stuck_setup"):
                voice.side_effect = ValueError("private-fixture")
            elif case == "exited":
                def exit_during_setup(**kwargs):
                    process.poll.return_value = 1
                    return voice.return_value

                voice.side_effect = exit_during_setup
            pipeline.set_log_transcripts(True)
            return pipeline

        patches.enter_context(patch.object(boubou_speech, "prepare", prepare))

        @contextmanager
        def launch(server_dir, model_dir, *, luid, node, _supervision=None):
            assert (server_dir, model_dir, luid, node) == (root / "server", root / "model", 42, 2)
            if _supervision is not None:
                _supervision.process = process
            try:
                yield launch_llama.Server(f"http://127.0.0.1:{port}/v1", secrets.token_hex(32), process)
            finally:
                assert client.call_args.kwargs["http_client"].is_closed
                if case == "stuck_setup":
                    # Pocket failed after warmup. Block cleanup before application() can yield.
                    Event().wait(8)
                if _supervision is not None:
                    _supervision.note_exit()
                process.poll.return_value = 0

        patches.enter_context(patch.object(launch_llama, "launch", launch))
        if case in ("pocket", "exited"):
            with check.assertRaises(RuntimeError) as error:
                with boubou_realtime.application(**options):
                    raise AssertionError("Accepted a startup failure")
            assert "private-fixture" not in "".join(traceback.format_exception(error.exception))
        elif case in ("standalone", "linked"):
            with boubou_realtime.application(**options) as runner:
                assert runner.model_process is process
                check_application(runner, key, link)
            assert runner.stop_event.is_set()
            assert not hasattr(runner.unit.handlers[1], "model")
            if case == "standalone":
                assert readings == ["private-fixture", LITERAL_READING]
        else:
            check_service(case, options)
            if case == "service":
                assert readings == [f"Look up. {LITERAL_READING}", "Then come back.", *LINK_PIECES]
        with check.assertRaisesRegex(RuntimeError, "fresh runner"), boubou_realtime.application(**options):
            raise AssertionError("Reused the interpreter")
        assert process.poll() == 0
        verify.assert_called_once_with(root / "tts")
        if case == "linked":
            load.assert_not_called()
        else:
            load.assert_called_once_with(root / "stt")
        analyzer.assert_called_once_with(model_path=str(graph), threshold=0.5, cpu_count=1)
        # The root logger is at DEBUG here. These would log model inputs and private HTTP details.
        for name in ("openai", "httpx2", "httpcore2"):
            check.assertEqual(logging.getLogger(name).getEffectiveLevel(), logging.WARNING, name)


if __name__ == "__main__":
    exercise(*sys.argv[1:])
