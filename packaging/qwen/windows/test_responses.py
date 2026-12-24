"""Exercise the pinned Windows Responses handler without model weights."""

import asyncio
import json
import logging
import os
import re
import secrets
import select
import socket
import subprocess
import sys
import time
import traceback
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from dataclasses import replace
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from queue import Queue
from threading import Event, Thread
from unittest.mock import AsyncMock, Mock, patch

sys.path.append(str(Path(__file__).resolve().parents[1]))
import boubou_responses
import launch_llama


def event(kind, **fields):
    data = json.dumps({"type": kind, **fields})
    return f"event: {kind}\ndata: {data}\n\n".encode()


def terminal(kind="completed", **fields):
    if kind == "completed":
        fields.setdefault("usage", USAGE)
    return event("response." + kind, response={"status": kind, **fields})


def completed_calls(*calls):
    items = (event("response.output_item.done", output_index=i, item=call) for i, call in enumerate(calls))
    return b"".join(items) + terminal(output=calls)


def deltas(*parts):
    return b"".join(event("response.output_text.delta", delta=part) for part in parts)


def message(text):
    return {"type": "message", "id": "msg_a", "status": "completed", "role": "assistant",
            "content": [{"type": "output_text", "text": text, "annotations": []}]}


USAGE = {"input_tokens": 20, "output_tokens": 8, "total_tokens": 28}
CALL = {"type": "function_call", "id": "fc_a", "call_id": "call_a", "status": "completed",
        "name": "lookup", "arguments": '{"label":"blue"}'}
TOOL = {"type": "function", "name": "lookup", "parameters": {"type": "object"}}
ASK = {"conversation": "none", "tools": [], "input": [
    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Remember this."}]}
]}
ITEM = event("response.output_item.done", output_index=0, item=CALL)
COMPLETE = terminal(output=[CALL])
DONE = b"data: [DONE]\n\n"


def turn(config=None, **overrides):
    from speech_to_speech.api.openai_realtime.runtime_config import RuntimeConfig
    from speech_to_speech.pipeline.messages import GenerateResponseRequest

    return GenerateResponseRequest(runtime_config=config or RuntimeConfig(), response={
        "instructions": "fixture input", "output_modalities": ["text"], **overrides,
    })


class Fixture(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append((self.path, self.headers, body))
        mode = self.server.mode
        if self.path == "/v1/responses/input_tokens" and isinstance(mode, tuple):
            mode = b'{"object":"response.input_tokens","input_tokens":%d}' % getattr(self.server, "counted", 42)
        if self.path == "/v1/responses/input_tokens" and mode == "length":  # One token per character.
            mode = json.dumps({"object": "response.input_tokens", "input_tokens": len(json.dumps(body))}).encode()
        if mode in ("drop", "partial", "bad-status", "bad-chunk"):
            self.close_connection = True
        if mode in ("slow", "lost", "slow count"):
            # Like llama-server, stop working for a client that has left.
            if self.path == ("/v1/responses/input_tokens" if mode == "slow count" else "/v1/responses") and (
                    mode == "lost" or select.select([self.connection], [], [], 1.5)[0]):
                self.close_connection = True
                return
            mode = (deltas("OK"), terminal()) if body.get("stream") else b'{"input_tokens":42}'
        if mode == "drop":  # The complete POST arrived, but the client gets no response.
            return
        if mode in ("bad-status", "bad-chunk"):
            detail = self.headers["Authorization"].encode()
            if mode == "bad-status":
                self.wfile.write(b"HTTP/1.1 invalid " + detail + b"\r\n\r\n")
            else:
                mime = b"text/event-stream" if body.get("stream") else b"application/json"
                self.wfile.write(b"HTTP/1.1 200 OK\r\nContent-Type: " + mime
                                 + b"\r\nTransfer-Encoding: chunked\r\n\r\n" + detail + b"\r\n")
            return
        if mode in (307, 429, 503):
            self.send_response(mode)
            self.send_header("Location", "/elsewhere")
            self.send_header("x-should-retry", "true")
            data = self.headers["Authorization"].encode()  # Never include this in diagnostics.
        elif isinstance(mode, dict) or (body.get("stream") and isinstance(mode, bytes)):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            data = mode if isinstance(mode, bytes) else b"data: " + json.dumps(mode).encode() + b"\n\n"
        elif body.get("stream"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            data = b'data: {"type":"response.output_text.delta","delta":"OK"}\n\n'
            end = terminal()
            if isinstance(mode, tuple):
                data, end = mode
            elif mode == "pending":
                data, end = ITEM + data, COMPLETE
            self.send_header("Content-Length", str(len(data) + len(end)))
            self.end_headers()
            self.wfile.write(data)
            if mode != "partial":
                self.server.unbuffered = self.server.resume.wait(5)
                self.wfile.write(end)
            return
        else:
            self.send_response(200)
            self.send_header("Content-Type", "text/html" if mode == "html" else "application/json; charset=utf-8")
            data = mode if isinstance(mode, bytes) else b'{"object":"response","status":"completed","output":[]}'
        self.send_header("Content-Length", str(len(data) + int(self.server.cut)))
        self.end_headers()
        self.wfile.write(data)


class ResponsesTest(unittest.TestCase):
    def setUp(self):
        self.http = self.enterContext(HTTPServer(("127.0.0.1", 0), Fixture))
        self.http.requests = []
        self.http.mode = 200
        self.http.cut = False
        self.http.resume = Event()
        worker = Thread(target=self.http.serve_forever, args=(0.01,))
        worker.start()
        self.addCleanup(worker.join)
        self.addCleanup(self.http.shutdown)
        process = Mock()
        process.poll.return_value = None
        self.server = launch_llama.Server(f"http://127.0.0.1:{self.http.server_port}/v1", secrets.token_hex(32), process)

    def handler(self, **context):
        return boubou_responses.handler(self.server, Event(), Queue(), Queue(), **context)

    def test_warmup_and_stream(self):
        import httpx2
        from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler
        from speech_to_speech.pipeline.cancel_scope import CancelScope
        from speech_to_speech.pipeline.speculative_turns import SpeculativeTurnTracker

        scope, turns = CancelScope(), SpeculativeTurnTracker()
        proxy = self.server.base_url.removesuffix("/v1")
        with (
            patch.dict(os.environ, OPENAI_BASE_URL=proxy + "/other", OPENAI_API_KEY="ambient-key",
                       OPENAI_ORG_ID="ambient-org", OPENAI_PROJECT_ID="ambient-project",
                       OPENAI_ADMIN_KEY="ambient-admin", BOUBOU_LINK_KEY="voice-key",
                       OPENAI_CUSTOM_HEADERS="Authorization: ambient\nX-Extra: ambient-header",
                       HTTP_PROXY=proxy, ALL_PROXY=proxy, NO_PROXY="", SSL_CERT_FILE="missing.pem"),
            patch("httpx2.Client.send", autospec=True, side_effect=httpx2.Client.send) as send,
            self.handler(cancel_scope=scope, speculative_turns=turns) as model,
        ):
            self.assertIsInstance(model, ResponsesApiModelHandler)
            self.assertIs(model.cancel_scope, scope)
            self.assertIs(model.speculative_turns, turns)
            client = model.client
            with model._request("fixture input", {}) as stream:
                events = model._iter_events(stream)
                delta = next(events)
                self.http.resume.set()
                usage, end = events
            self.assertTrue(self.http.unbuffered)
            self.assertEqual((delta.text, usage.output_tokens, end.status), ("OK", 8, "completed"))
            self.assertNotIn(self.server.api_key, repr(vars(model)))
            self.assertNotIn(self.server.api_key, os.environ.values())
        self.assertTrue(client.is_closed())
        self.assertEqual(client.admin_api_key, "")
        # Only the warm-up may wait for the driver to compile GPU code.
        self.assertEqual([call.args[1].extensions["timeout"]["read"] for call in send.call_args_list], [300, 20])
        warmup, turn = self.http.requests
        self.assertFalse(warmup[2].get("stream"))
        self.assertTrue(turn[2]["stream"])
        self.assertEqual(turn[2]["input"], "fixture input")
        for path, headers, body in self.http.requests:
            self.assertEqual((path, body["model"]), ("/v1/responses", "qwen"))
            self.assertEqual(headers.get_all("Authorization"), ["Bearer " + self.server.api_key])
            self.assertEqual(headers["Connection"], "close")
            self.assertNotIn(self.server.api_key, repr(body))
            for name in ("OpenAI-Organization", "OpenAI-Project", "X-Extra"):
                self.assertNotIn(name, headers)

    def test_selected_request_count_uses_the_same_local_model_and_actual_reply_limit(self):
        from boubou_actions import preview

        self.enterContext(patch.dict(os.environ, OPENAI_CUSTOM_HEADERS="X-Extra: ambient-header"))
        with self.handler() as model:
            self.http.mode = b'{"object":"response.input_tokens","input_tokens":8120}'
            request = turn(tools=[TOOL], max_output_tokens=96, output_modalities=["audio"])
            config = request.runtime_config
            body, reserve = preview(model, config.chat, config, request.response, False, selected=([TOOL], "auto"))
            current = Mock(wants_audio=True, response=request.response, runtime_config=config)
            self.assertEqual(model.link_context(body, current, dict(body), "auto", reserve), ((8120, 8192), 96))
            config.session.context_budget = {"total_tokens": 4000}
            self.assertEqual(model.link_context(body, current, dict(body), "auto", reserve), ((8120, 4000), 96))
            path, headers, sent = self.http.requests[-1]
            self.assertEqual(path, "/v1/responses/input_tokens")
            self.assertEqual(headers["Authorization"], "Bearer " + self.server.api_key)
            self.assertNotIn("X-Extra", headers)
            self.assertEqual(sent["input"], body["input"])
            self.assertEqual(sent["tools"][0]["name"], TOOL["name"])
            self.assertNotIn("max_output_tokens", sent)
            self.http.mode = b'{"object":"response.input_tokens","input_tokens":3000}'
            request.response.max_output_tokens = "inf"  # The rest of the budget, not of the context.
            self.assertEqual(model.link_context(body, current, dict(body), "auto", reserve), ((3000, 4000), 1000))
            self.http.mode = b'{"object":"response.input_tokens","input_tokens":-1}'
            with self.assertRaises(ValueError):
                model.link_context(body, current, dict(body), "auto", reserve)

    def test_link_drops_old_turns_and_forgets_only_a_turn_that_cannot_fit(self):
        import voice
        from speech_to_speech.LLM.chat import make_user_message
        from speech_to_speech.api.openai_realtime.service import RealtimeService
        from speech_to_speech.pipeline.cancel_scope import CancelScope
        from speech_to_speech.pipeline.messages import GenerateResponseRequest

        self.http.mode = "length"
        self.http.resume.set()
        prompts, generated, scope = Queue(), Queue(), CancelScope()
        service = RealtimeService(text_prompt_queue=prompts, chat_size=30)  # The runner's own default.
        with boubou_responses.handler(self.server, Event(), prompts, generated, cancel_scope=scope) as model:
            speaker = Mock(queue_in=Queue(), process=lambda item: iter((item,)))
            unit = Mock(handlers=[model, Mock(queue_in=generated, queue_out=speaker.queue_in), speaker],
                        text_prompt_queue=prompts, cancel_scope=scope, service=service)
            voice.order_replies(unit, Mock(get=lambda: None))
            config = service._state(service.register()).runtime_config
            for requested, room in ((None, 256), ("inf", 256), (16, 16), (2000, 2000)):
                self.assertEqual(unit.service.context_limits(config, Mock(max_output_tokens=requested)),
                                 (8192, 8192, room))

            def reply(*texts, **response):
                """Return the end of the reply, the number of counts and the generated body, if any."""
                for text in texts:
                    config.chat.add_item(make_user_message(text))
                scope.new_response()
                self.http.requests.clear()
                prompts.put(GenerateResponseRequest(runtime_config=config, response_key=str(object()), response={
                    "output_modalities": ["audio"], "tools": [], "tool_choice": "none", **response}))
                *_, end = model.process(prompts.get_nowait())
                list(speaker.process(end))
                if end.history is not None:  # As the service does once the reply ends.
                    end.history.write(end.response_key)
                    end.history.clean_up(end.response_key)
                    config.chat.finalize_provisional_generation(end.response_key)
                counts = [body for path, _, body in self.http.requests if path.endswith("/input_tokens")]
                bodies = [body for path, _, body in self.http.requests if path.endswith("/responses")]
                if bodies:
                    self.assertEqual(bodies[0]["input"], counts[-1]["input"])
                    if self.http.mode == "length":
                        self.assertLessEqual(len(json.dumps(counts[-1])) + 128, 8192)
                return end, len(counts), json.dumps(bodies[0]) if bodies else None

            for i in range(41):  # Every turn stays while the server counts few tokens.
                self.http.mode = deltas(f"reply<{i}>"), terminal(output=[message(f"reply<{i}>")])
                end, counts, sent = reply(f"{voice.CONTEXT_MARK} state<{i}>", f"words<{i}>")
                self.assertEqual((end.error, counts), (None, 1))
                for name, count in ("state", i + 1), ("words", i + 1), ("reply", i):
                    self.assertEqual([int(n) for n in re.findall(name + r"<(\d+)>", sent)], list(range(count)))
            config.chat.reset()
            self.http.mode = "length"
            for i in range(25):
                end, counts, sent = reply(f"{voice.CONTEXT_MARK} state<{i}> " + "x" * 500, f"words<{i}>")
                self.assertIsNone(end.error)
                self.assertLessEqual(counts, 2)
                self.assertIn(f"state<{i}>", sent)
                self.assertEqual(re.findall(r"state<(\d+)>", sent), re.findall(r"words<(\d+)>", sent))
            before = list(config.chat.buffer)
            end, _, sent = reply(f"{voice.CONTEXT_MARK} " + "y" * 9000, "What now?")
            self.assertEqual(end._boubou_app_error, ("input_too_long", "response"))
            self.assertIsNone(sent)
            self.assertEqual(config.chat.buffer, before)
            end, counts, sent = reply(**ASK)
            self.assertEqual((end.error, counts), (None, 1))
            self.assertNotIn("words<", sent)
            end, counts, sent = reply(f"{voice.CONTEXT_MARK} small", "And now?")
            self.assertEqual((end.error, counts), (None, 1))
            self.assertIn("words<24>", sent)

    @contextmanager
    def speech(self, *, link):
        """The handler behind the runner's reply queue, with a read timeout of one second."""
        import httpx2
        import voice
        from speech_to_speech.api.openai_realtime.runtime_config import RuntimeConfig
        from speech_to_speech.pipeline.cancel_scope import CancelScope

        prompts, generated, scope, config = Queue(), Queue(), CancelScope(), RuntimeConfig()
        self.http.resume.set()
        with boubou_responses.handler(self.server, Event(), prompts, generated, cancel_scope=scope) as model:
            model.request_timeout = httpx2.Timeout(1)
            speaker = Mock(queue_in=Queue(), process=lambda item: iter((item,)))
            unit = Mock(handlers=[model, Mock(queue_in=generated, queue_out=speaker.queue_in), speaker],
                        service=Mock(_conns={}), text_prompt_queue=prompts, cancel_scope=scope)
            voice.order_replies(unit, Mock(get=lambda: None) if link else None)
            self.http.requests.clear()
            self.http.mode = "slow"

            def reply(**fields):
                scope.new_response()
                request = turn(config, **fields)
                request.response_key = str(object())
                prompts.put(request)
                outputs = list(model.process(prompts.get_nowait()))
                for end in outputs[-1:]:
                    list(speaker.process(end))
                return outputs

            reply.config = config
            yield model, scope, reply
        self.http.mode = 200

    def test_a_public_session_cannot_choose_a_context_budget(self):
        import voice
        from speech_to_speech.api.openai_realtime import websocket_router
        from speech_to_speech.api.openai_realtime.service import RealtimeService
        from speech_to_speech.pipeline.cancel_scope import CancelScope

        prompts, generated, scope = Queue(), Queue(), CancelScope()
        service, wire = RealtimeService(text_prompt_queue=prompts), AsyncMock()
        with boubou_responses.handler(self.server, Event(), prompts, generated, cancel_scope=scope) as model:
            speaker = Mock(queue_in=Queue(), process=lambda item: iter((item,)))
            unit = Mock(handlers=[model, Mock(queue_in=generated, queue_out=speaker.queue_in), speaker],
                        service=service, text_prompt_queue=prompts, cancel_scope=scope)
            voice.order_replies(unit, None)
            route = voice.actions.negotiate(websocket_router._dispatch_client_event, Mock())
            asyncio.run(route(unit, service.register(), {"type": "session.update", "session": {
                "type": "realtime", "context_budget": {"total_tokens": 4000}}}, wire))
        (refused,), = wire.send_events.await_args.args
        self.assertEqual((refused.error.code, refused.error.param), ("unsupported_parameter", "session.context_budget"))

    def sent(self):
        return [path for path, _, _ in self.http.requests if path == "/v1/responses"]

    def test_link_reserves_the_limit_that_generation_sends(self):
        with self.speech(link=True) as (_, _, reply):
            self.http.mode = deltas("OK"), terminal()
            for fields, default in ((dict(output_modalities=["audio"]), 128), (dict(tools=[TOOL]), 256), (ASK, 1024)):
                for requested in (None, 16, 2000, "inf"):
                    with self.subTest(fields=fields, requested=requested):
                        fields = dict(fields, max_output_tokens=requested)
                        needed = requested if type(requested) is int else default
                        self.http.counted = 8193 - needed
                        self.http.requests.clear()
                        self.assertEqual(reply(**fields)[-1]._boubou_app_error, ("input_too_long", "response"))
                        self.assertEqual(self.sent(), [])
                        for counted in (8192 - needed, 42):
                            self.http.counted = counted
                            self.http.requests.clear()
                            self.assertIsNone(reply(**fields)[-1].error)
                            _, (_, _, body) = self.http.requests
                            self.assertEqual(body["max_output_tokens"],
                                             8192 - counted if requested == "inf" else needed)

    def test_a_system_message_after_some_turns_is_sent_as_a_marked_user_message(self):
        from boubou_actions import preview
        from openai.types.realtime import RealtimeConversationItemSystemMessage
        from speech_to_speech.LLM.chat import make_user_message

        def item(role, text):
            return {"type": "message", "role": role, "content": [{"type": "input_text", "text": text}]}

        for link in (True, False):
            with self.subTest(link=link), self.speech(link=link) as (model, _, reply):
                chat = reply.config.chat
                self.http.mode = deltas("OK"), terminal()
                chat.add_item(make_user_message("Can I cross?"))
                chat.add_item(RealtimeConversationItemSystemMessage(**item("system", "The bridge is shut.")))
                counted, _ = preview(model, chat.copy(), reply.config, None, False, selected=([], "none"))
                self.assertIsNone(reply(tools=[])[-1].error)
                expected = [item("user", "Can I cross?"),
                            item("user", "[System message]\nThe bridge is shut.\n[/System message]")]
                self.assertEqual(counted["input"], expected)
                # Only Link counts each request before it generates.
                self.assertEqual([path for path, _, _ in self.http.requests],
                                 ["/v1/responses/input_tokens"] * link + ["/v1/responses"])
                for _, _, body in self.http.requests:
                    self.assertEqual(body["input"][1:], expected)

    def test_a_function_uses_exactly_the_requested_limit(self):
        from speech_to_speech.LLM.chat import make_user_message

        arguments = json.dumps({"label": "a" * 600})
        call = message('{"lookup":' + arguments + "}")
        named = {"type": "function", "name": "lookup"}
        for link in (True, False):
            with self.speech(link=link) as (_, _, reply):
                config = reply.config
                config.chat.add_item(make_user_message("Look it up."))
                decider = Mock(threshold=0.5, score=Mock(return_value=(0.9, 0)))
                config._boubou_decider = lambda: decider
                chat = config.chat.copy(deep=True)

                def ask(choice, limit, counted, used):
                    config.chat = chat.copy(deep=True)
                    config._boubou_handled = {}
                    config.session.decision_model = "enabled" if choice == "auto" else "disabled"
                    self.http.counted = counted
                    usage = {"input_tokens": counted, "output_tokens": used, "total_tokens": counted + used}
                    self.http.mode = b"", event("response.output_item.done", output_index=0, item=call) + terminal(
                        output=[call], usage=usage)
                    self.http.requests.clear()
                    *chunks, end = reply(tools=[TOOL], tool_choice=choice, max_output_tokens=limit)
                    body = next((body for path, _, body in self.http.requests if path == "/v1/responses"), None)
                    return [tool.arguments for chunk in chunks for tool in getattr(chunk, "tools", None) or []], end, body

                for choice in ("required", named, "auto"):
                    for limit, cap in ((None, 256), (100, 100), (2000, 2000), ("inf", 8150)):
                        for used in (min(cap - 1, 600), cap):
                            with self.subTest(link=link, choice=choice, limit=limit, used=used):
                                calls, end, body = ask(choice, limit, 42, used)
                                self.assertIn("json_schema", body)
                                # Without a count, the model stops at the end of the context by itself.
                                self.assertEqual(body.get("max_output_tokens"), cap if link or limit != "inf" else None)
                                self.assertEqual((calls, bool(end.error)), (([], True) if used == cap
                                                                            else ([arguments], False)))
                        if link:
                            reserve = cap if limit != "inf" else 256
                            calls, end, body = ask(choice, limit, 8193 - reserve, 8)
                            self.assertEqual((calls, end._boubou_app_error, body),
                                             ([], ("input_too_long", "response"), None))
                    if not link:
                        # Nothing is counted here, so the context can end before the requested limit.
                        for used in (1191, 1192):
                            with self.subTest(choice=choice, used=used):
                                calls, end, _ = ask(choice, 2000, 7000, used)
                                self.assertEqual((calls, bool(end.error)), (([], True) if used == 1192
                                                                            else ([arguments], False)))

    def test_link_keeps_the_words_of_a_cut_answer_that_a_decision_chose(self):
        from speech_to_speech.LLM.chat import make_user_message

        cut = message('{"?":"Turn left. Then take the')
        usage = {"input_tokens": 42, "output_tokens": 60, "total_tokens": 102}
        for link in (True, False):
            with self.speech(link=link) as (_, _, reply):
                decider = Mock(threshold=0.5, score=Mock(return_value=(0.9, 0)))
                reply.config._boubou_decider = lambda: decider
                reply.config.session.decision_model = "enabled"
                reply.config.session.max_output_tokens = 60
                self.http.mode = b"", terminal(output=[cut], usage=usage)
                for modality, text in (("audio", "Turn left."), ("text", "Turn left. Then take the")):
                    with self.subTest(link=link, modality=modality):
                        reply.config.chat.add_item(make_user_message("Which way?"))
                        *chunks, end = reply(tools=[TOOL], tool_choice="auto", output_modalities=[modality])
                        self.assertEqual((bool(end.error), end.status), (not link, "incomplete" if link else "completed"))
                        if link:
                            self.assertEqual(end.reason, "max_output_tokens")
                            self.assertEqual("".join(getattr(chunk, "text", "") for chunk in chunks), text)

    def test_a_message_too_long_for_the_decision_model_fails_only_its_own_turn(self):
        import voice
        from speech_to_speech.LLM.chat import make_user_message

        error = voice.local_module("boubou_decision").MessageTooLong(257, 256)
        with self.speech(link=True) as (_, _, reply):
            decider = Mock(threshold=0.5, score=Mock(side_effect=error))
            reply.config._boubou_decider = lambda: decider
            reply.config.session.decision_model = "enabled"
            self.http.mode = deltas("OK"), terminal()
            reply.config.chat.add_item(make_user_message("PRIVATE"))
            end, = reply(tools=[TOOL], tool_choice="auto")
            self.assertEqual((end.error, end._boubou_app_error), (str(error), ("invalid_value", "response.input")))
            self.assertEqual((self.sent(), len(reply.config.chat.buffer)), ([], 1))
            decider.score.side_effect, decider.score.return_value = None, (0.1, 0)
            reply.config.chat.add_item(make_user_message("Hello."))
            self.assertIsNone(reply(tools=[TOOL], tool_choice="auto")[-1].error)
            self.assertEqual((len(self.sent()), decider.score.call_count), (1, 2))

    def test_only_link_waits_longer_than_the_read_timeout(self):
        with self.speech(link=True) as (_, _, reply):
            for number, fields in enumerate((dict(output_modalities=["audio"]), ASK), 1):
                text, *_, end = reply(**fields)
                self.assertEqual((text.text, end.error, len(self.sent())), ("OK", None, number))
            self.http.mode = "lost"  # A connection that really fails is still a failure.
            self.assertEqual(reply(**ASK)[-1].error, "Language model generation failed: Connection error.")
        with self.speech(link=False) as (_, _, reply):
            self.assertEqual(reply(**ASK)[-1].error, "Language model generation timed out after 20.0s.")
            self.assertEqual(len(self.sent()), 1)

    def test_a_stop_ends_a_silent_request(self):
        for link in (True, False):
            for stop in ("cancel", "shutdown"):
                with self.subTest(link=link, stop=stop), self.speech(link=link) as (model, scope, reply):
                    with ThreadPoolExecutor(1) as worker:
                        pending = worker.submit(reply)
                        while not self.sent():
                            time.sleep(0.01)
                        time.sleep(0.05)  # The worker reads.
                        started = time.monotonic()
                        scope.cancel() if stop == "cancel" else model.stop_event.set()
                        for end in pending.result(5):
                            self.assertIsNone(end.error)
                        self.assertLess(time.monotonic() - started, 1)
                    self.assertEqual(len(self.sent()), 1)
                    if stop == "cancel":
                        self.http.mode = deltas("OK"), terminal()
                        text, *_, end = reply()
                        self.assertEqual((text.text, end.error, len(self.sent())), ("OK", None, 2))

    def test_a_cancel_ends_a_silent_count(self):
        with self.speech(link=True) as (_, scope, reply), ThreadPoolExecutor(1) as worker:
            self.http.mode = "slow count"
            pending = worker.submit(reply)
            while not self.http.requests:
                time.sleep(0.01)
            time.sleep(0.05)  # The worker reads.
            started = time.monotonic()
            scope.cancel()
            for end in pending.result(5):
                self.assertIsNone(end.error)
            self.assertLess(time.monotonic() - started, 1)
            self.assertEqual([path for path, _, _ in self.http.requests], ["/v1/responses/input_tokens"])

    def test_limits_follow_the_resolved_turn_on_the_wire(self):
        from speech_to_speech.api.openai_realtime.runtime_config import RuntimeConfig
        from speech_to_speech.pipeline.messages import GenerateResponseRequest

        config = RuntimeConfig(session={"type": "realtime", "instructions": "fixture", "tools": [TOOL]})
        with self.handler() as model:
            warmup, = self.http.requests
            self.assertEqual(warmup[2]["max_output_tokens"], 64)
            self.http.mode = terminal()

            def check(request, limit):
                self.http.requests.clear()
                *_, end = model.process(request)
                self.assertEqual((end.status, end.error), ("completed", None))
                (_, _, body), = self.http.requests
                self.assertEqual(body.get("max_output_tokens"), limit)

            check(GenerateResponseRequest(runtime_config=config), 256)
            check(turn(), 128)
            check(turn(tools=[TOOL]), 256)
            check(turn(config, tools=[]), 128)
            check(turn(config, tool_choice="none"), 128)
            check(turn(config, conversation="none", input=[]), 256)
            check(turn(config, **ASK), 1024)
            check(turn(config, **ASK, output_modalities=["audio"]), 128)
            check(turn(config), 256)
            config.session.tool_choice = "none"
            check(turn(config), 128)
            check(turn(config, tool_choice="auto"), 256)

            config.session.max_output_tokens = 32
            check(GenerateResponseRequest(runtime_config=config), 32)
            check(turn(config, **ASK), 32)
            check(turn(config, max_output_tokens=16), 16)
            check(turn(config, max_output_tokens=64), 64)
            check(turn(config, max_output_tokens="inf"), None)
            check(turn(config), 32)
            for number in (16, 2000):
                check(turn(tools=[TOOL], max_output_tokens=number), number)
                check(turn(max_output_tokens=number, output_modalities=["audio"]), number)
                check(turn(max_output_tokens=number, **ASK), number)
            config.session.max_output_tokens = "inf"
            check(turn(config), None)
            check(turn(config, max_output_tokens=2000), 2000)

    def test_missing_tool_validator_stops_startup(self):
        with patch.dict(sys.modules, {"jsonschema": None}), self.assertRaises(ImportError):
            with self.handler():
                self.fail("Started without the tool validator")
        self.assertFalse(self.http.requests)

    def test_every_sentence_is_spoken_and_stored(self):
        # 300 code points each.
        english, chinese = "We sat by the river and " * 12 + "then we ate.", "雪" * 299 + "。"
        self.assertEqual((len(english), len(chinese)), (300, 300))
        with self.handler() as model:
            for raw, expected in (
                ("  Right here  ", ["Right here"]),
                ("The gate is open. The sky is clear. We can go now.",
                 ["The gate is open.", "The sky is clear.", "We can go now."]),
                ("Okay. I will open the door. Then we go in.", ["Okay. I will open the door.", "Then we go in."]),
                ("你好。请开门！真的吗？好的。", ["你好。请开门！", "真的吗？", "好的。"]),
                ("1. Yes. 2. No. 3. Maybe so.", ["1. Yes. 2. No. 3. Maybe so."]),
                ("I need **one. Two. Three.** Then we can go.", ["I need one. Two. Three.", "Then we can go."]),
                ("Room No. **3** is free. The _team_ is there", ["Room No. 3 is free.", "The team is there"]),
                ("Things to buy:\n- Milk and eggs.\n- Bread and butter", ["Things to buy:\nMilk and eggs.",
                                                                       "Bread and butter"]),
                ("Yes.\n#2 is free.", ["Yes.\n#2 is free."]),
                ("The gate is open. It costs $3.", ["The gate is open.", "It costs $3."]),
                ("Type `2 ** 3` in here.", ["Type 2 ** 3 in here."]),
                ("Okay. " + "é" * 160 + " is long.", ["Okay. " + "é" * 160 + " is long."]),
                (english + " Then we slept well.", [english, "Then we slept well."]),
                (chinese + "然后回家。", [chinese, "然后回家。"]),
            ):
                for parts in ((raw,), tuple(raw)):
                    with self.subTest(raw=raw[:12], deltas=len(parts)):
                        self.http.mode = deltas(*parts) + completed_calls(message(raw))
                        *chunks, usage, end = model.process(turn(output_modalities=["audio"]))
                        self.assertEqual([c.text for c in chunks], expected)
                        self.assertEqual((usage.input_tokens, usage.output_tokens), (20, 8))
                        self.assertEqual(end.status, "completed")
                        self.assertTrue(end.history.complete)
                        saved, = end.history.items
                        heard = " ".join(expected)
                        self.assertEqual(saved.content[0].text, heard)
                        self.assertEqual(saved.response_item.model_dump(exclude_unset=True), message(heard))
                        self.assertEqual(end.history.item_order, (saved.id,))

    def test_first_sentence_streams_before_the_rest_of_the_response(self):
        with self.handler() as model:
            self.http.mode = (deltas("**Look up", " there.", "** The s"),
                              deltas("ky is clear.") + terminal())
            reply = model.process(turn(output_modalities=["audio"]))
            first = next(reply)
            self.http.resume.set()
            second, usage, end = reply
            self.assertTrue(self.http.unbuffered)
            self.assertEqual((first.text, second.text), ("Look up there.", "The sky is clear."))
            self.assertEqual(usage.output_tokens, 8)
            self.assertEqual(end.history.items[0].content[0].text, "Look up there. The sky is clear.")
            self.assertEqual(len(self.http.requests), 2)

    def test_text_and_isolated_memory_keep_the_original_deltas(self):
        parts = ("**One. Two. Three.**\n", "雪🍎" * 100)
        with self.handler() as model:
            self.http.mode = deltas(*parts) + completed_calls(message("".join(parts)))
            for options, limit in (({}, 128), (ASK, 1024)):
                a, b, _, end = model.process(turn(**options))
                self.assertEqual((a.text, b.text), parts)
                self.assertEqual(self.http.requests[-1][2]["max_output_tokens"], limit)
                if options:
                    self.assertIsNone(end.history)
                else:
                    self.assertEqual(end.history.items[0].content[0].text, "".join(parts))
            self.assertEqual(len(self.http.requests), 3)

    def test_speech_and_late_tools_survive_the_next_request(self):
        from openai.types.realtime.conversation_item import RealtimeConversationItemFunctionCallOutput

        raw = "**Look up there.** The sky is clear."
        heard = "Look up there. The sky is clear."
        first = dict(CALL, arguments=' { "label": "' + "雪🍎" * 100 + '" } ')
        second = dict(CALL, id="fc_b", call_id="call_b", arguments='{"label":"red"}')
        counts = {"input_tokens": 130, "output_tokens": 255}
        with self.handler() as model:
            self.http.mode = (
                deltas(raw) + event("response.output_item.done", output_index=0, item=message(raw))
                + event("response.function_call_arguments.delta", output_index=1, delta=first["arguments"])
                + event("response.output_item.done", output_index=2, item=second)
                + event("response.output_item.done", output_index=1, item=first)
                + terminal(output=[message(raw), first, second], usage=counts) + DONE
            )
            request = turn(output_modalities=["audio"], tools=[TOOL])
            one, two, b, a, usage, end = model.process(request)
            self.assertEqual((one.text, two.text), ("Look up there.", "The sky is clear."))
            self.assertEqual((usage.input_tokens, usage.output_tokens), (130, 255))
            self.assertEqual(self.http.requests[-1][2]["max_output_tokens"], 256)
            self.assertTrue(end.history.complete)
            self.assertEqual(end.history.item_order, (end.history.items[0].id, a.tools[0].id, b.tools[0].id))
            for chunk, original in ((a, first), (b, second)):
                call, = chunk.tools
                self.assertEqual((chunk.text, call.arguments), ("", original["arguments"]))
                self.assertNotEqual(call.call_id, original["call_id"])
                self.assertEqual(chunk.history.items[-1].call_id, call.call_id)
                self.assertEqual(chunk.history.items[0].content[0].text, heard)

            end.history.write(end.response_key)
            end.history.clean_up(end.response_key)
            chat = request.runtime_config.chat
            chat.finalize_provisional_generation(end.response_key)
            for chunk in (b, a):
                chat.add_item(RealtimeConversationItemFunctionCallOutput(
                    type="function_call_output", call_id=chunk.tools[0].call_id, output="seven",
                ))
            self.http.mode = deltas("Next") + terminal()
            text, _, end = model.process(turn(request.runtime_config, output_modalities=["audio"]))
            self.assertEqual((text.text, end.error), ("Next", None))
            saved, fa, ra, fb, rb = self.http.requests[-1][2]["input"][-5:]
            self.assertEqual((saved, fa, fb), (message(heard), first, second))
            self.assertEqual((ra["call_id"], rb["call_id"]), ("call_a", "call_b"))
            self.assertEqual(len(self.http.requests), 3)

    def test_speech_spans_messages_and_preserves_tool_positions(self):
        from openai.types.realtime.conversation_item import RealtimeConversationItemFunctionCallOutput

        with self.handler() as model:
            for middle in ([], [CALL]):
                with self.subTest(tool=bool(middle)):
                    items = [message("Red."), *middle, dict(message("Green"), id="msg_b"),
                             dict(message("Blue."), id="msg_c")]
                    self.http.mode = b"".join(
                        (deltas(item["content"][0]["text"]) if item["type"] == "message" else b"")
                        + event("response.output_item.done", output_index=i, item=item) for i, item in enumerate(items)
                    ) + terminal(output=items)
                    request = turn(output_modalities=["audio"], tools=[TOOL])
                    *chunks, _, end = model.process(request)
                    self.assertEqual([c.text for c in chunks if c.text], ["Red.", "Green", "Blue."])
                    end.history.write(end.response_key)
                    end.history.clean_up(end.response_key)
                    chat = request.runtime_config.chat
                    chat.finalize_provisional_generation(end.response_key)
                    self.assertEqual(end.history.item_order, tuple(item.id for item in chat.buffer))
                    if middle:
                        call, = chunks[-1].tools
                        chat.add_item(RealtimeConversationItemFunctionCallOutput(
                            type="function_call_output", call_id=call.call_id, output="seven",
                        ))
                    self.http.mode = deltas("Next") + terminal()
                    list(model.process(turn(request.runtime_config)))
                    sent = self.http.requests[-1][2]["input"][1:]
                    if middle:
                        result = sent.pop(2)
                        self.assertEqual((result["type"], result["call_id"]), ("function_call_output", "call_a"))
                    self.assertEqual(sent, items)

    def test_overlapping_speech_uses_each_message_once_in_the_next_request(self):
        from openai.types.realtime.conversation_item import RealtimeConversationItemFunctionCallOutput

        with self.handler() as model:
            for second, expected in (("Green is good. Blue is too.", ["Red.", "Green is good.", "Blue is too."]),
                                     ("雪" * 160 + ".", ["Red.", "雪" * 160 + "."])):
                items = [message("Red."), CALL, dict(message(second), id="msg_b")]

                def delta(index, text):
                    return event("response.output_text.delta", item_id=items[index]["id"],
                                 output_index=index, content_index=0, delta=text)

                for order in ((0, 1, 2), (2, 1, 0)):
                    with self.subTest(order=order, length=len(second)):
                        self.http.mode = (
                            delta(0, "R") + delta(2, second[:1]) + delta(0, "ed.") + delta(2, second[1:])
                            + b"".join(event("response.output_item.done", output_index=i, item=items[i]) for i in order)
                            + terminal(output=items)
                        )
                        request = turn(output_modalities=["audio"], tools=[TOOL])
                        *chunks, tool, usage, end = model.process(request)
                        self.assertEqual([c.text for c in chunks], expected)
                        self.assertEqual(usage.output_tokens, 8)
                        self.assertTrue(end.history.complete)
                        self.assertEqual(tool.history.items, end.history.items)
                        end.history.write(end.response_key)
                        end.history.clean_up(end.response_key)
                        chat = request.runtime_config.chat
                        chat.finalize_provisional_generation(end.response_key)
                        chat.add_item(RealtimeConversationItemFunctionCallOutput(
                            type="function_call_output", call_id=tool.tools[0].call_id, output="seven",
                        ))
                        self.http.mode = deltas("Next") + terminal()
                        list(model.process(turn(request.runtime_config)))
                        first, call, result, *rest = self.http.requests[-1][2]["input"][1:]
                        self.assertEqual((first, call), (items[0], CALL))
                        self.assertEqual((result["type"], result["call_id"]), ("function_call_output", "call_a"))
                        self.assertEqual(rest, [items[2]])

    def test_unclosed_overlapping_speech_does_not_release_a_call(self):
        items = [message("Red."), CALL, dict(message("Green."), id="msg_b")]
        with self.handler() as model:
            self.http.mode = (
                event("response.output_text.delta", output_index=0, delta="Red.")
                + event("response.output_text.delta", output_index=2, delta="Green.")
                + event("response.output_item.done", output_index=1, item=CALL)
                + event("response.output_item.done", output_index=2, item=items[2])
                + terminal(output=items)
            )
            self.assert_no_call(model, turn(output_modalities=["audio"], tools=[TOOL]))

    def test_speech_does_not_hide_unconfirmed_or_incomplete_endings(self):
        from speech_to_speech.LLM.base_openai_compatible_language_model import PROVIDER_FAILURE_FALLBACK
        from speech_to_speech.pipeline.messages import LLMResponseChunk

        with self.handler() as model:
            # What is heard at once, and what a token limit adds once it has cut the reply.
            for raw, expected, rest in (
                ("One is here. Two is here! Three is here. Fo", ["One is here.", "Two is here!", "Three is here."], []),
                ("One is here. Two is here.", ["One is here."], ["Two is here."]),
                ("One is here. Yes. No! Two is not", ["One is here."], ["Yes. No!"]),
                ("One is here. Ask Dr.", ["One is here."], []),
                ("One is here. It costs $3.", ["One is here."], []),
                ("One is here. **Yes. No! Two", ["One is here."], ["Yes. No!"]),
                ("雪。雪。雪", [], ["雪。雪。"]),
                ("雪" * 300, [], []),
            ):
                for tail, incomplete in (
                    (ITEM + COMPLETE + DONE, True),  # Exhausted the requested eight tokens.
                    (ITEM + terminal("incomplete", incomplete_details={"reason": "max_output_tokens"},
                                     usage=USAGE), True),
                    (event("response.output_item.done", output_index=0, item=message(raw))
                     + terminal("incomplete", incomplete_details={"reason": "max_output_tokens"}), True),
                    (ITEM + terminal(output=[CALL], usage={"output_tokens": 0}), False),
                    (ITEM + terminal("failed"), False),
                    (ITEM + COMPLETE + terminal("failed"), False),
                    (ITEM + DONE, False),
                    (completed_calls(dict(CALL, arguments="{")), False),
                ):
                    with self.subTest(raw=raw[:12], tail=tail[-48:]):
                        self.http.mode = deltas(raw) + tail
                        request = turn(output_modalities=["audio"], tools=[TOOL],
                                       max_output_tokens=8 if incomplete else 256)
                        chunks = self.assert_no_call(model, request, incomplete=incomplete)
                        texts = [c.text for c in chunks if isinstance(c, LLMResponseChunk)]
                        if incomplete:
                            self.assertEqual(texts, expected + rest)
                        else:
                            self.assertEqual(texts, expected or [PROVIDER_FAILURE_FALLBACK])

            # Even a complete-looking reply and call can precede a broken HTTP end.
            raw = "One is here. Unfinished"
            self.http.mode = deltas(raw) + completed_calls(message(raw), CALL) + DONE
            self.http.cut = True
            chunks = self.assert_no_call(model, turn(output_modalities=["audio"], tools=[TOOL]))
            self.assertEqual([c.text for c in chunks], ["One is here."])

    def test_cancellation_stops_the_rest_and_releases_no_late_call(self):
        from speech_to_speech.pipeline.cancel_scope import CancelScope

        scope = CancelScope()
        with self.handler(cancel_scope=scope) as model:
            self.http.mode = (deltas("One is here. Two is here. Three is here. Four is") + ITEM,
                              deltas(" here. Five is here.") + COMPLETE)
            reply = model.process(turn(output_modalities=["audio"], tools=[TOOL]))
            self.assertEqual([next(reply).text for _ in range(3)], ["One is here.", "Two is here.", "Three is here."])
            scope.cancel()
            self.http.resume.set()
            end, = reply
            self.assertTrue(scope.is_stale(end.cancel_generation))
            self.assertFalse(end.history.items)
            scope.new_response()
            self.http.mode = deltas("Fresh reply") + terminal()
            text, _, end = model.process(turn(output_modalities=["audio"]))
            self.assertEqual((text.text, end.error), ("Fresh reply", None))
            self.assertTrue(end.history.complete)
            self.assertEqual(len(self.http.requests), 3)

    def test_failed_warmup_closes_client_without_replay(self):
        import openai

        for mode in (429, 503, 307, "drop", "html", "bad-status", "bad-chunk",
                     b'{"object":"response","status":"failed","output":[]}',
                     b'{"object":"response","status":"incomplete","output":[]}',
                     b'{"object":"response","status":"incomplete","output":[],'
                     b'"incomplete_details":{"reason":"content_filter"}}', b'{"error":{}}', b"junk"):
            with self.subTest(mode=mode):
                self.http.mode = mode
                self.http.requests.clear()
                with (
                    patch.object(openai, "OpenAI", wraps=openai.OpenAI) as create,
                    self.assertRaises((openai.APIConnectionError, RuntimeError)) as error,
                ):
                    with self.handler():
                        self.fail("Accepted a failed warmup")
                self.assertEqual(len(self.http.requests), 1)
                self.assertTrue(create.call_args.kwargs["http_client"].is_closed)
                self.assertNotIn(self.server.api_key, "".join(traceback.format_exception(error.exception)))

    def test_a_greeting_cut_at_its_limit_is_a_warmup(self):
        self.http.mode = (b'{"object":"response","status":"incomplete","output":[],'
                          b'"incomplete_details":{"reason":"max_output_tokens"}}')
        with self.handler():
            self.assertEqual(len(self.http.requests), 1)

    def test_a_changed_runner_is_named_before_any_request(self):
        from speech_to_speech.LLM import base_openai_compatible_language_model as llm

        base = llm.BaseOpenAICompatibleHandler
        for owner, name in ((llm, "_StreamInterrupted"), (llm, "DefaultHttpx2Client"), (base, "_consume_events"),
                            (base, "_iter_stream_chunks_interruptibly"), (base, "_send_warmup"),
                            (base, "_streaming_client"), (base, "_turn_is_cancelled")):
            with self.subTest(name), patch.object(owner, name):
                delattr(owner, name)
                with self.assertRaisesRegex(RuntimeError, f"^The runner's {name} changed.$"), self.handler():
                    self.fail("Accepted a changed runner")
        self.assertEqual(self.http.requests, [])

    def test_a_stopped_stream_never_looks_complete(self):
        from speech_to_speech.LLM import base_openai_compatible_language_model as llm
        from speech_to_speech.pipeline.cancel_scope import CancelScope

        for wants_audio in (False, True):
            for reason in ("shutdown", "cancel"):
                for read in (0, 1, 3, 4):  # Before the request, at two of the three events and after the last one.
                    self.http.mode, scope = 200, CancelScope()
                    with (self.subTest(wants_audio=wants_audio, reason=reason, read=read),
                          self.handler(cancel_scope=scope) as model, self.assertRaises(llm._StreamInterrupted)):
                        self.http.requests.clear()
                        self.http.mode = event("response.created", response={}) + deltas("OK") + terminal()
                        seen = []
                        current = Mock(gen=scope.generation, prefetch_transaction=None, wants_audio=wants_audio)

                        def stop():
                            model.stop_event.set() if reason == "shutdown" else scope.cancel()

                        def stop_later(events):
                            for item in events:
                                seen.append(item.type)
                                if len(seen) == read:
                                    stop()
                                yield item
                            stop()

                        if not read:
                            stop()
                        stream = model._iter_stream_chunks_interruptibly(
                            lambda: model._request("one turn", {}), current)
                        stream._iterator = stop_later(stream._iterator)
                        for item in model._iter_stream_events(stream, current):
                            self.assertNotIsInstance(item, llm.ProviderResponseEnd)
                    self.assertEqual((len(seen), len(self.http.requests)), (min(read, 3), int(read > 0)))

    def test_stream_failures_never_replay(self):
        import openai

        with self.handler() as model:
            for mode in (503, 307, "drop", "partial"):
                self.http.mode = mode
                self.http.requests.clear()
                error = openai.APIConnectionError if mode == "drop" else RuntimeError
                with self.subTest(mode=mode), self.assertRaises(error):
                    list(model._iter_events(model._request("one turn", {})))
                self.assertEqual([body["input"] for _, _, body in self.http.requests], ["one turn"])

    def assert_no_call(self, model, request, *, incomplete=False):
        from speech_to_speech.pipeline.messages import EndOfResponse, LLMResponseChunk

        before = len(self.http.requests)
        if incomplete:
            *chunks, end = model.process(request)
            self.assertEqual((end.status, end.reason, end.error), ("incomplete", "max_output_tokens", None))
        else:
            with self.assertLogs("speech_to_speech", "ERROR") as logs:
                *chunks, end = model.process(request)
            self.assertTrue(end.error)
            self.assertNotIn(self.server.api_key, end.error + str(logs.output))
        self.assertIsInstance(end, EndOfResponse)
        self.assertFalse(any(isinstance(c, EndOfResponse) for c in chunks))
        if request.response.conversation == "none":
            self.assertIsNone(end.history)
        else:
            self.assertFalse(end.history.complete)
            self.assertFalse(end.history.items)
        self.assertFalse(any(c.tools for c in chunks if isinstance(c, LLMResponseChunk)))
        self.assertFalse(request.runtime_config.chat.has_pending_tool_calls())
        self.assertFalse(request.runtime_config.chat.tool_output_call_ids())
        self.assertEqual(len(self.http.requests), before + 1)
        return chunks

    def assert_rejected(self, model, data, status=None, *, cut=False):
        from speech_to_speech.LLM.base_openai_compatible_language_model import ProviderResponseEnd, ToolCall

        self.http.requests.clear()
        self.http.mode = data
        self.http.cut = cut
        with model._request("fixture input", {"tools": [TOOL], "max_output_tokens": 256}) as stream:
            if status:
                end, = model._iter_events(stream)
                self.assertIsInstance(end, ProviderResponseEnd)
                self.assertEqual((end.status, end.error), (status, None))
            else:
                events = []
                with self.assertRaises(RuntimeError):
                    events.extend(model._iter_events(stream))
                self.assertFalse(any(isinstance(e, (ToolCall, ProviderResponseEnd)) for e in events))
        self.assertEqual(len(self.http.requests), 1)

        request = turn(tools=[TOOL])
        self.assert_no_call(model, request, incomplete=status == "incomplete")

        self.http.cut = False
        self.http.mode = event("response.output_text.delta", delta="OK") + terminal() + DONE
        text, usage, end = model.process(turn(request.runtime_config))
        self.assertEqual((text.text, end.status, end.error), ("OK", "completed", None))
        self.assertEqual(usage.output_tokens, 8)
        self.assertTrue(end.history.complete)
        self.assertEqual(len(self.http.requests), 3)

    def test_calls_must_match_an_enabled_function_on_this_request(self):
        from speech_to_speech.api.openai_realtime.runtime_config import RuntimeConfig

        other = dict(TOOL, name="Lookup")
        config = RuntimeConfig(session={"type": "realtime", "tools": [TOOL, other]})
        with self.handler() as model:
            self.http.mode = ITEM + COMPLETE
            for case, request in (
                ("no tools", turn()),
                ("empty override", turn(config, tools=[])),
                ("isolated", turn(config, **ASK)),
                ("different case", turn(config, tools=[other])),
                ("missing function type", turn(config, tools=[{"name": "lookup", "parameters": {}}])),
                ("duplicate", turn(config, tools=[TOOL, TOOL])),
                ("disabled", turn(config, tool_choice="none")),
                ("forced other", turn(config, tool_choice={"type": "function", "name": "Lookup"})),
            ):
                with self.subTest(case=case):
                    self.assert_no_call(model, request)
            self.http.mode = completed_calls(dict(CALL, namespace="other"))
            self.assert_no_call(model, turn(config))
            self.http.mode = ITEM + COMPLETE
            config.session.tool_choice = "none"
            self.assert_no_call(model, turn(config))
            for choice in ("auto", "required", {"type": "function", "name": "lookup"}):
                with self.subTest(choice=choice):
                    chunk, _, end = model.process(turn(config, tool_choice=choice))
                    self.assertEqual(self.http.requests[-1][2]["tool_choice"], choice)
                    self.assertEqual([call.name for call in chunk.tools], ["lookup"])
                    self.assertTrue(end.history.complete)

    def test_arguments_must_be_one_unambiguous_json_object(self):
        with self.handler() as model:
            for arguments in (
                "", "{", '{"label":[1}', "{}{}", "{} trailing", '["blue"]', '"{}"', "null", "true", "1",
                '{"label":"blue","label":"red"}', r'{"a":[{"x":1,"\u0078":2}]}',
                '{"a":NaN}', '{"a":[Infinity]}', '{"a":-Infinity}', '{"a":{"x":1e999}}',
                r'{"label":"\ud800"}', r'{"\udfff":0}', '{"n":1e-999999999}', '{"n":1' + "0" * 309 + '}',
            ):
                with self.subTest(arguments=arguments):
                    self.assert_rejected(model, completed_calls(dict(CALL, arguments=arguments)))

    def test_parameter_schema_comes_from_the_turn(self):
        from speech_to_speech.api.openai_realtime.runtime_config import RuntimeConfig

        config = RuntimeConfig(session={"type": "realtime", "tools": [TOOL]})
        strict = dict(TOOL, parameters={
            "type": "object", "required": ["label"], "additionalProperties": False,
            "properties": {"label": {"$ref": "#/$defs/color"}},
            "$defs": {"color": {"type": "string", "enum": ["red", "blue"]}},
        })
        with self.handler() as model:
            for arguments in ('{}', '{"label":"red","extra":0}', '{"label":7}'):
                with self.subTest(arguments=arguments):
                    self.http.mode = completed_calls(dict(CALL, arguments=arguments))
                    self.assert_no_call(model, turn(config, tools=[strict]))
            # An overlapping override must not change the first stream's schema.
            green = dict(CALL, arguments='{"label":"green"}')
            self.http.mode = event("response.output_text.delta", delta="OK") + completed_calls(green)
            original = model.process(turn(config))
            self.assertEqual(next(original).text, "OK")
            self.assert_no_call(model, turn(config, tools=[strict]))
            chunk, _, end = original
            self.assertEqual(chunk.tools[0].arguments, green["arguments"])
            self.assertTrue(end.history.complete)
            self.http.mode = ITEM + COMPLETE
            chunk, _, end = model.process(turn(config, tools=[strict]))
            self.assertEqual(chunk.tools[0].arguments, CALL["arguments"])
            self.assertTrue(end.history.complete)

    def test_parameter_values_use_the_offered_schema(self):
        local = {
            "$id": "https://json-schema.org/draft/2020-12/meta/validation",
            "$ref": "#/properties/maxItems",
            "properties": {"maxItems": {"const": "local"}},
        }
        dynamic = {
            "$id": "https://json-schema.org/draft/2020-12/schema", "$ref": "#/$defs/nested",
            "$defs": {"nested": {
                "$id": "https://example.invalid/nested", "$dynamicRef": "#meta",
                "$defs": {"value": {"$dynamicAnchor": "meta", "const": "local"}},
            }},
        }
        with self.handler() as model:
            for constraint, valid, invalid in (
                ({"type": "integer"}, "2.0", ("true", '"2"', "1.0000000000000001", "1e-500")),
                ({"minimum": 0, "maximum": 1}, "1e-500", ("-1e-500", "1.0000000000000001")),
                ({"multipleOf": 0.1}, "0.3", ("0.31",)),
                ({"const": {"$ref": "note"}}, '{"$ref":"note"}', ("{}",)),
                ({"enum": [{"$schema": "example"}]}, '{"$schema":"example"}', ("{}",)),
                (local, '"local"', ("2",)),
                (dynamic, '"local"', ("{}", "false")),
                ({"$ref": "#/properties/n/definitions/a~1b~0c/prefixItems/%30",
                  "definitions": {"a/b~c": {"prefixItems": [{"const": 7}]}}},
                 "7", ("8",)),
            ):
                tool = dict(TOOL, parameters={"type": "object", "properties": {"n": constraint}})
                for value in (*invalid, valid):
                    with self.subTest(constraint=constraint, value=value):
                        arguments = '{"n":' + value + '}'
                        self.http.mode = completed_calls(dict(CALL, arguments=arguments))
                        if value != valid:
                            self.assert_no_call(model, turn(tools=[tool]))
                            continue
                        chunk, _, end = model.process(turn(tools=[tool]))
                        self.assertEqual(chunk.tools[0].arguments, arguments)
                        self.assertTrue(end.history.complete)

    def test_reference_names_must_be_unique_within_their_scope(self):
        def part(identifier, value):
            return {"$id": identifier, "$ref": "#label", "$defs": {"v": {"$anchor": "label", "const": value}}}

        schema = {
            "$id": "https://example.invalid/root", "type": "object",
            "properties": {"a": part("https://example.invalid/first", 1), "b": part("second", 2)},
        }
        with self.handler() as model:
            self.http.mode = completed_calls(dict(CALL, arguments='{"a":1,"b":2}'))
            chunk, _, end = model.process(turn(tools=[dict(TOOL, parameters=schema)]))
            self.assertEqual(len(chunk.tools), 1)
            self.assertTrue(end.history.complete)
            for alias in ("first", "https://example.invalid/first#"):
                schema["properties"]["b"]["$id"] = alias
                # Neither definition may win when both have the same ID.
                for value in (1, 2):
                    with self.subTest(alias=alias, value=value):
                        args = json.dumps({"a": value, "b": value})
                        self.http.mode = completed_calls(dict(CALL, arguments=args))
                        self.assert_no_call(model, turn(tools=[dict(TOOL, parameters=schema)]))

    def test_invalid_or_external_schemas_fail_offline(self):
        with self.handler() as model, patch("urllib.request.urlopen", side_effect=AssertionError) as retrieve:
            self.http.mode = ITEM + COMPLETE
            for schema in (
                None, True, {"required": ["label", "label"]}, {"$ref": "#/$defs/missing"},
                {"$ref": "file:///schema.json"}, {"$dynamicRef": "https://example.invalid/schema"},
                {"$ref": "https://json-schema.org/draft/2020-12/schema"},
                {"$defs": {"a": {"$id": "same"}, "b": {"$id": "same"}}},
                {"$ref": "#x", "$defs": {"a": {"$anchor": "x"}, "b": {"$dynamicAnchor": "x"}}},
                {"$ref": "#/examples/0", "examples": [True], "additionalProperties": True},
                {"$ref": "#/prefixItems/-1", "prefixItems": [True]},
                {"$ref": "#/prefixItems/%2D1", "prefixItems": [True]},
                {"$ref": "#/prefixItems/+0", "prefixItems": [True]},
                {"$ref": "#/prefixItems/00", "prefixItems": [True]},
                {"$ref": "#/$defs/~2", "$defs": {"~2": {}}},
                {"$ref": "#/$defs/%xz", "$defs": {"%xz": {}}},
                {"allOf": [{"$schema": "http://json-schema.org/draft-07/schema#"}]},
                {"$ref": "#/examples/0", "examples": [{"$schema": "http://json-schema.org/draft-07/schema#"}]},
            ):
                with self.subTest(schema=schema):
                    self.assert_no_call(model, turn(tools=[dict(TOOL, parameters=schema)]))
            retrieve.assert_not_called()

    def test_invalid_batch_and_unicode_recovery(self):
        from speech_to_speech.api.openai_realtime.runtime_config import RuntimeConfig

        number = dict(TOOL, name="count", parameters={"type": "object", "properties": {"n": {"type": "integer"}}})
        config = RuntimeConfig(session={"type": "realtime", "tools": [TOOL, number]})
        first = dict(CALL, arguments=' { "label": "' + "雪🍎" * 100 + r'\ud83c\udf05 }" } ')
        second = dict(CALL, id="fc_b", call_id="call_b", name="count", arguments='{"n":2}')
        with self.handler() as model:
            bad = dict(second, arguments=json.dumps({"n": self.server.api_key}))
            self.http.mode = completed_calls(first, bad)
            self.assert_no_call(model, turn(config))
            self.http.mode = completed_calls(first, second)
            a, b, usage, end = model.process(turn(config))
            self.assertTrue(end.history.complete)
            self.assertEqual(usage.output_tokens, 8)
            self.assertEqual([a.tools[0].arguments, b.tools[0].arguments], [first["arguments"], second["arguments"]])
            self.assertEqual(end.history.item_order, (a.tools[0].id, b.tools[0].id))
            self.assertEqual(len(self.http.requests), 3)

    def test_refused_calls_keep_their_usage(self):
        other = dict(CALL, id="fc_b", call_id="call_b", name="other")
        with self.handler() as model:
            for calls in ((other,), (CALL, other)):
                with self.subTest(calls=len(calls)):
                    self.http.mode = completed_calls(*calls)
                    chunk, usage, end = model.process(turn(tools=[TOOL]))
                    self.assertEqual((chunk.tools, usage.input_tokens, usage.output_tokens), ([], 20, 8))
                    self.assertTrue(end.error)

    def test_untrustworthy_usage_discards_calls(self):
        with self.handler() as model:
            missing = event("response.completed", response={"status": "completed", "output": [CALL]})
            self.assert_rejected(model, ITEM + missing)
            for usage in (None, [], {}, {"input_tokens": 20}, {"output_tokens": 8, "total_tokens": 28},
                          dict(USAGE, total_tokens=29), dict(USAGE, total_tokens=28.0),
                          dict(USAGE, input_tokens="20"), dict(USAGE, input_tokens=-1, total_tokens=7)):
                with self.subTest(usage=usage):
                    self.assert_rejected(model, ITEM + terminal(output=[CALL], usage=usage))
            for used in (None, False, True, 0, -1, "8", 8.0, 0.5):
                with self.subTest(used=used):
                    usage = {"input_tokens": 20, "output_tokens": used}
                    self.assert_rejected(model, ITEM + terminal(output=[CALL], usage=usage))
            duplicate = COMPLETE.replace(b'"output_tokens":', b'"output_tokens": 256, "output_tokens":')
            self.assert_rejected(model, ITEM + duplicate)

    def test_server_cannot_change_the_requested_limit(self):
        with self.handler() as model:
            # The eight reported tokens would exhaust the server's lower limit.
            self.assert_rejected(model, ITEM + terminal(output=[CALL], max_output_tokens=8))
            # A full event lets the SDK coerce "256" to the requested integer.
            response = {"id": "a", "object": "response", "model": "qwen", "created_at": 1, "output": [],
                        "status": "in_progress", "parallel_tool_calls": False, "tools": [], "tool_choice": "auto"}
            for reported in (8, "256", 256.0):
                with self.subTest(reported=reported):
                    created = event("response.created", sequence_number=1,
                                    response=dict(response, max_output_tokens=reported))
                    self.assert_rejected(model, created + ITEM + terminal(id="a", output=[CALL]))
            for limit in (8, 9):
                self.http.mode = ITEM + terminal(output=[CALL], max_output_tokens=limit)
                *chunks, usage, end = model.process(turn(tools=[TOOL], max_output_tokens=limit))
                self.assertEqual((len(chunks), usage.output_tokens), (int(limit > 8), 8))
                self.assertEqual(end.status, "completed" if limit > 8 else "incomplete")
                self.assertIsNone(end.error)

    def test_completion_must_agree_with_other_output_counts(self):
        def completion(predicted, reasoning):
            usage = dict(USAGE, output_tokens_details={"reasoning_tokens": reasoning})
            response = {"status": "completed", "output": [CALL], "usage": usage}
            return ITEM + event("response.completed", response=response, timings={"predicted_n": predicted})

        with self.handler() as model:
            for predicted, reasoning in ((256, 0), (8.0, 0), (8, 256), (8, "0")):
                with self.subTest(predicted=predicted, reasoning=reasoning):
                    self.assert_rejected(model, completion(predicted, reasoning))

            self.http.mode = completion(8, 0)
            chunk, usage, end = model.process(turn(tools=[TOOL], max_output_tokens=9))
            self.assertEqual((len(chunk.tools), usage.output_tokens, end.status), (1, 8, "completed"))
            self.assertTrue(end.history.complete)

    def test_exhausted_budget_discards_even_confirmed_calls(self):
        with self.handler() as model:
            for arguments in ("{", CALL["arguments"]):
                call = dict(CALL, arguments=arguments)
                item = event("response.output_item.done", output_index=0, item=call)
                for requested, used in ((None, 256), (1, 1), (24, 24), (24, 25)):
                    with self.subTest(arguments=arguments, requested=requested, used=used):
                        self.http.requests.clear()
                        counts = {"input_tokens": 20, "output_tokens": used}
                        self.http.mode = item + terminal(output=[call], usage=counts)
                        request = turn(tools=[TOOL], max_output_tokens=requested)
                        usage, end = model.process(request)
                        self.assertEqual(usage.output_tokens, used)
                        self.assertEqual((end.status, end.reason, end.error), ("incomplete", "max_output_tokens", None))
                        self.assertFalse(end.history.complete)
                        self.assertFalse(end.history.items)
                        (_, _, body), = self.http.requests
                        self.assertEqual(body["max_output_tokens"], requested or 256)

            self.http.mode = event("response.output_text.delta", delta="OK") + terminal()
            text, _, end = model.process(turn(request.runtime_config, **ASK))
            self.assertEqual((text.text, end.status, end.error), ("OK", "completed", None))
            self.assertIsNone(end.history)
            self.assertEqual(len(self.http.requests), 2)
            self.assertEqual(self.http.requests[-1][2]["max_output_tokens"], 1024)

    def test_a_reply_that_fills_the_context_is_incomplete(self):
        with self.handler() as model:
            for requested, used, status in (("inf", 8191, "completed"), ("inf", 8192, "incomplete"),
                                            (2000, 8192, "incomplete")):
                with self.subTest(requested=requested, used=used):
                    self.http.mode = ITEM + terminal(
                        output=[CALL], usage={"input_tokens": 7000, "output_tokens": used - 7000})
                    *calls, _, end = model.process(turn(tools=[TOOL], max_output_tokens=requested))
                    self.assertEqual((end.status, end.error, len(calls)), (status, None, int(status == "completed")))
                    self.assertEqual(len(end.history.items), len(calls))

    def test_a_reply_cut_inside_a_tag_is_incomplete(self):
        from speech_to_speech.LLM.base_openai_compatible_language_model import PROVIDER_FAILURE_FALLBACK
        from speech_to_speech.pipeline.messages import LLMResponseChunk

        def texts(chunks):
            return "".join(c.text for c in chunks if isinstance(c, LLMResponseChunk))

        with self.handler() as model:
            for modality in ("text", "audio"):
                for fields in ({"tools": [TOOL]}, ASK):
                    for partial in ("<", "</l", "<tool_ca"):
                        with self.subTest(modality=modality, fields=fields, partial=partial):
                            raw = "Hi. " + partial
                            self.http.mode = deltas("Hi. ", partial) + completed_calls(message(raw), CALL)
                            settings = dict(fields, output_modalities=[modality])
                            chunks = self.assert_no_call(
                                model, turn(**settings, max_output_tokens=8), incomplete=True)
                            self.assertEqual(texts(chunks).strip(), "Hi.")
                            # A whole reply must not end inside possible tool markup.
                            chunks = self.assert_no_call(model, turn(**settings, max_output_tokens=9))
                            self.assertEqual(texts(chunks).replace(PROVIDER_FAILURE_FALLBACK, "").strip(), "Hi.")

    def test_interleaved_text_streams_keep_their_own_limits(self):
        message = {"type": "message", "id": "msg_a", "status": "completed", "role": "assistant",
                   "content": [{"type": "output_text", "text": "OK", "annotations": []}]}
        with self.handler() as model:
            self.http.mode = (event("response.output_text.delta", delta="OK")
                              + event("response.output_item.done", output_index=0, item=message)
                              + terminal(output=[message]))
            for plain, isolated in ((8, 9), (9, 8)):
                with self.subTest(plain=plain, isolated=isolated):
                    self.http.requests.clear()
                    request = turn(max_output_tokens=plain)
                    reply = model.process(request)
                    ask = model.process(turn(request.runtime_config, max_output_tokens=isolated, **ASK))
                    self.assertEqual(next(reply).text, "OK")
                    self.assertEqual(next(ask).text, "OK")
                    for stream, limit in ((reply, plain), (ask, isolated)):
                        usage, end = stream
                        self.assertEqual(usage.output_tokens, 8)
                        self.assertEqual(end.status, "completed" if limit > 8 else "incomplete")
                        self.assertIsNone(end.error)
                        if stream is reply:
                            self.assertEqual(end.history.complete, limit > 8)
                            self.assertEqual(len(end.history.items), int(limit > 8))
                        else:
                            self.assertIsNone(end.history)
                    self.assertEqual([body["max_output_tokens"] for _, _, body in self.http.requests],
                                     [plain, isolated])

    def test_missing_or_conflicting_endings_discard_calls(self):
        failed = terminal("failed", error={"message": self.server.api_key})
        incomplete = terminal("incomplete", incomplete_details={"reason": "max_output_tokens"})
        created = event("response.created", response={"id": "a", "status": "in_progress"})
        with self.handler() as model:
            for case, data in (
                ("empty", b""),
                ("text only", event("response.output_text.delta", delta="OK")),
                ("item only", ITEM),
                ("end marker", ITEM + DONE),
                ("wrong status", ITEM + terminal(status="failed", output=[CALL])),
                ("missing status", ITEM + event("response.completed", response={"output": [CALL], "usage": USAGE})),
                ("error on success", ITEM + terminal(error={"message": self.server.api_key}, output=[CALL])),
                ("incomplete on success", ITEM + terminal(incomplete_details={}, output=[CALL])),
                ("changed ID", created + ITEM + terminal(id="b", output=[CALL])),
                ("blank ID", ITEM + terminal(id="", output=[CALL])),
                ("wrong object", ITEM + terminal(object="error", output=[CALL])),
                ("early failure", event("response.created", response={"status": "failed"}) + ITEM + COMPLETE),
                ("event name", ITEM + COMPLETE.replace(b"event: response.completed", b"event: response.failed")),
                ("two event names", ITEM + b"event: response.failed\n" + COMPLETE),
                ("two statuses", ITEM + COMPLETE.replace(b'"status":', b'"status":"failed","status":', 1)),
                ("two types", ITEM + b'data: {"type":"response.failed",' + COMPLETE.split(b"data: {", 1)[1]),
                ("missing type", ITEM + b'data: {"status":"failed"}\n\n' + COMPLETE),
                ("duplicate", ITEM + COMPLETE + COMPLETE),
                ("late failure", ITEM + COMPLETE + failed),
                ("partial failure", ITEM + COMPLETE + failed[:-1]),
                ("late success", ITEM + incomplete + COMPLETE),
                ("cancelled", ITEM + event("response.cancelled") + COMPLETE),
                ("late item", COMPLETE + ITEM),
                ("after marker", ITEM + COMPLETE + DONE + failed),
                ("partial after marker", ITEM + COMPLETE + DONE + failed[:-1]),
            ):
                with self.subTest(case=case):
                    self.assert_rejected(model, data)
            for data in (ITEM, ITEM + COMPLETE, ITEM + COMPLETE + DONE):
                with self.subTest(cut_after=len(data)):
                    self.assert_rejected(model, data, cut=True)
            self.assert_rejected(model, ITEM + failed, "failed")
            self.assert_rejected(model, ITEM + event("error", message=self.server.api_key), "failed")
            self.assert_rejected(model, ITEM + incomplete, "incomplete")

    def test_completed_output_must_confirm_each_streamed_call_once(self):
        other = dict(CALL, id="fc_b", call_id="call_b")
        second = event("response.output_item.done", output_index=1, item=other)
        with self.handler() as model:
            for case, data in (
                ("missing output", ITEM + terminal()),
                ("missing call", ITEM + terminal(output=[])),
                ("missing item", COMPLETE),
                ("extra call", ITEM + terminal(output=[CALL, other])),
                ("reordered", ITEM + second + terminal(output=[other, CALL])),
                ("duplicate index", ITEM + ITEM + COMPLETE),
                ("duplicate output", ITEM + terminal(output=[CALL, CALL])),
                ("wrong index", second + terminal(output=[other])),
            ):
                with self.subTest(case=case):
                    self.assert_rejected(model, data)
            # A sequence number makes the SDK validate and coerce the index.
            for index in (False, "0", 0.0):
                with self.subTest(index=index):
                    item = event("response.output_item.done", sequence_number=1, output_index=index, item=CALL)
                    self.assert_rejected(model, item + COMPLETE)
            for key in ("id", "call_id", "name", "arguments", "status"):
                with self.subTest(changed=key):
                    self.assert_rejected(model, ITEM + terminal(output=[{**CALL, key: "different"}]))
                with self.subTest(missing=key):
                    partial = {k: v for k, v in CALL.items() if k != key}
                    item = event("response.output_item.done", output_index=0, item=partial)
                    self.assert_rejected(model, item + terminal(output=[partial]))
            for key in ("id", "call_id"):
                with self.subTest(duplicate=key):
                    duplicate = {**other, key: CALL[key]}
                    repeated = event("response.output_item.done", output_index=1, item=duplicate)
                    self.assert_rejected(model, ITEM + repeated + terminal(output=[CALL, duplicate]))

    def test_completed_turn_must_agree_with_announced_calls_and_other_items(self):
        started = dict(CALL, status="in_progress", arguments="")
        added = event("response.output_item.added", output_index=0, item=started)
        message = {"type": "message", "id": "msg_a", "status": "completed", "role": "assistant",
                   "content": [{"type": "output_text", "text": "OK", "annotations": []}]}
        text = event("response.output_item.done", output_index=1, item=message)
        incomplete = dict(message, status="incomplete")
        with self.handler() as model:
            for case, data in (
                ("abandoned call", added + terminal(output=[])),
                ("late start", ITEM + added + COMPLETE),
                ("two starts", added + added + ITEM + COMPLETE),
                ("invalid output", ITEM + terminal(output=[CALL, None])),
                ("incomplete message", ITEM + terminal(output=[CALL, incomplete])),
                ("reused ID", ITEM + terminal(output=[CALL, dict(message, id=CALL["id"])])),
            ):
                with self.subTest(case=case):
                    self.assert_rejected(model, data)
            for field in ("id", "call_id", "name", "namespace"):
                with self.subTest(changed=field):
                    changed = event("response.output_item.added", output_index=0, item={**started, field: "other"})
                    self.assert_rejected(model, changed + ITEM + COMPLETE)
            self.http.mode = added + ITEM + text + terminal(output=[CALL, message])
            request = turn(tools=[TOOL], max_output_tokens=9)
            chunk, _, end = model.process(request)
            call, = chunk.tools
            self.assertTrue(end.history.complete)
            end.history.write(end.response_key)
            end.history.clean_up(end.response_key)
            first, second = request.runtime_config.chat.buffer
            self.assertEqual((first.id, second.type), (call.id, "message"))

    def test_completed_calls_keep_provider_order_and_follow_up_ids(self):
        from openai.types.realtime.conversation_item import RealtimeConversationItemFunctionCallOutput
        from speech_to_speech.LLM.base_openai_compatible_language_model import ToolCall

        other = dict(CALL, id="fc_b", call_id="call_b", arguments='{"label":"red"}')
        with self.handler() as model:
            self.http.mode = (
                event("response.created", response={"id": "resp_a", "status": "in_progress"})
                + event("response.output_item.done", output_index=1, item=other) + ITEM
                + terminal(id="resp_a", output=[CALL, other], usage={"input_tokens": 20, "output_tokens": 8})
            )
            with model._request("fixture input", {"tools": [TOOL]}) as stream:
                usage, first, second, end = model._iter_events(stream)
            self.assertIsInstance(first, ToolCall)
            self.assertEqual([first.response_item.call_id, second.response_item.call_id], ["call_b", "call_a"])
            self.assertEqual(end.history_item_order, [second.item.id, first.item.id])
            self.assertEqual((usage.input_tokens, usage.output_tokens, end.status), (20, 8, "completed"))

            self.http.mode = ITEM + COMPLETE
            request = turn(tools=[TOOL])
            chunk, _, end = model.process(request)
            call, = chunk.tools
            self.assertEqual((call.name, call.arguments), (CALL["name"], CALL["arguments"]))
            self.assertNotEqual(call.call_id, CALL["call_id"])
            self.assertEqual(chunk.history.items[0].call_id, call.call_id)
            self.assertTrue(end.history.complete)
            self.assertEqual(end.history.item_order, (call.id,))
            end.history.write(end.response_key)
            end.history.clean_up(end.response_key)
            chat = request.runtime_config.chat
            chat.finalize_provisional_generation(end.response_key)
            chat.add_item(RealtimeConversationItemFunctionCallOutput(
                type="function_call_output", call_id=call.call_id, output="seven",
            ))
            self.http.mode = event("response.output_text.delta", delta="OK") + terminal()
            text, _, end = model.process(turn(request.runtime_config))
            self.assertEqual((text.text, end.input_tool_call_ids, end.error), ("OK", [call.call_id], None))
            sent, result = self.http.requests[-1][2]["input"][-2:]
            self.assertEqual(sent, CALL)
            self.assertEqual((result["call_id"], result["output"]), ("call_a", "seven"))
            self.assertEqual(len(self.http.requests), 4)

    def test_cancellation_discards_pending_call(self):
        from speech_to_speech.pipeline.cancel_scope import CancelScope

        scope = CancelScope()
        with self.handler(cancel_scope=scope) as model:
            self.http.mode = "pending"
            messages = model.process(turn(tools=[TOOL]))
            self.assertEqual(next(messages).text, "OK")
            scope.cancel()
            self.http.resume.set()
            end, = messages
            self.assertTrue(self.http.unbuffered)
            self.assertTrue(scope.is_stale(end.cancel_generation))
            self.assertFalse(end.history.items)
            scope.new_response()
            self.http.mode = ITEM + COMPLETE
            chunk, _, end = model.process(turn(tools=[TOOL]))
            self.assertEqual(len(chunk.tools), 1)
            self.assertTrue(end.history.complete)
            self.assertEqual(len(self.http.requests), 3)

    def test_stream_errors_keep_server_details_out_of_diagnostics(self):
        from speech_to_speech.api.openai_realtime.runtime_config import RuntimeConfig
        from speech_to_speech.pipeline.messages import EndOfResponse, GenerateResponseRequest

        prompt = "private fixture input"
        request = GenerateResponseRequest(runtime_config=RuntimeConfig(), response={
            "instructions": prompt, "output_modalities": ["text"],
        })
        message = f"{prompt} {self.server.api_key}"
        with self.handler() as model:
            for event in (
                "bad-chunk",
                {"error": {"message": message}},
                {"type": "error", "message": message, "sequence_number": 1},
                {"type": "response.failed", "response": {"status": "failed", "error": {"message": message}}},
            ):
                with self.subTest(event=event if isinstance(event, str) else event.get("type")):
                    self.http.mode = event
                    self.http.requests.clear()
                    with self.assertLogs("speech_to_speech", "ERROR") as logs:
                        *_, end = model.process(request)
                    self.assertIsInstance(end, EndOfResponse)
                    self.assertTrue(end.error)
                    for detail in (end.error, *logs.output):
                        self.assertFalse(prompt in detail or self.server.api_key in detail)
                    self.assertEqual(len(self.http.requests), 1)

    def test_only_the_launch_endpoint_and_model(self):
        url = self.server.base_url
        for other in (url.replace("127.0.0.1", "localhost"), url + "/", url + "?x", "http://127.0.0.1:0/v1"):
            with self.assertRaises(ValueError), boubou_responses.handler(replace(self.server, base_url=other),
                                                                        Event(), Queue(), Queue()):
                self.fail("Accepted a different server")
        with self.handler() as model:
            with self.assertRaises(ValueError):
                model.client.models.list()
            with self.assertRaises(ValueError):
                model.client.responses.create(model="other", input="wrong model")
            with self.assertRaises(ValueError):
                model.client.with_options(base_url=url + "/extra").responses.create(model="qwen", input="wrong route")
        self.assertEqual(len(self.http.requests), 1)

    def test_dead_child_prevents_connect(self):
        with self.handler() as model, patch("socket.create_connection", side_effect=AssertionError) as connect:
            self.server.process.poll.return_value = 0
            with self.assertRaises(RuntimeError):
                model._request("late", {})
            connect.assert_not_called()
            self.assertTrue(model.client.is_closed())

    def test_exit_during_connect_sends_no_http(self):
        connect = socket.create_connection

        def replaced(*args, **kwargs):
            sock = connect(*args, **kwargs)
            self.server.process.poll.return_value = 1
            return sock

        with (
            self.handler() as model,
            patch("socket.create_connection", replaced),
            patch.object(socket.socket, "send", side_effect=AssertionError) as send,
        ):
            with self.assertRaises(RuntimeError):
                model._request("late", {})
            send.assert_not_called()
            self.assertTrue(model.client.is_closed())
        self.assertEqual(len(self.http.requests), 1)

    @unittest.skipUnless(Path(sys.executable).with_name("python311._pth").is_file(), "Needs the private Python")
    def test_installed_handler(self):
        # Discovery puts the source directory on sys.path. Run the file directly
        # with python311._pth to exercise only the installed modules.
        result = subprocess.run(
            [sys.executable, "-I", "-B", __file__, "ResponsesTest.test_warmup_and_stream",
             "ResponsesTest.test_invalid_batch_and_unicode_recovery"],
            env={**os.environ, "OPENAI_LOG": "debug"}, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertNotIn(b"fixture input", result.stdout)
        self.assertNotIn(b"/v1/responses", result.stdout)


if __name__ == "__main__":
    import boubou_speech

    boubou_speech.prepare()
    logging.basicConfig(level=logging.DEBUG, force=True)
    unittest.main()
