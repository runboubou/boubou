"""Exercise the pinned Windows Responses handler without model weights."""

import json
import logging
import os
import secrets
import socket
import subprocess
import sys
import traceback
import unittest
from dataclasses import replace
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from queue import Queue
from threading import Event, Thread
from unittest.mock import Mock, patch

import boubou_responses
import launch_llama


class Fixture(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append((self.path, self.headers, body))
        mode = self.server.mode
        if mode in ("drop", "partial", "bad-status", "bad-chunk"):
            self.close_connection = True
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
        elif isinstance(mode, dict):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            data = b"data: " + json.dumps(mode).encode() + b"\n\n"
        elif body.get("stream"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            data = b'data: {"type":"response.output_text.delta","delta":"OK"}\n\n'
            end = b'data: {"type":"response.completed","response":{"status":"completed"}}\n\n'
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
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class ResponsesTest(unittest.TestCase):
    def setUp(self):
        self.http = self.enterContext(HTTPServer(("127.0.0.1", 0), Fixture))
        self.http.requests = []
        self.http.mode = 200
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
        from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler
        from speech_to_speech.pipeline.cancel_scope import CancelScope
        from speech_to_speech.pipeline.speculative_turns import SpeculativeTurnTracker

        scope, turns = CancelScope(), SpeculativeTurnTracker()
        proxy = self.server.base_url.removesuffix("/v1")
        with (
            patch.dict(os.environ, OPENAI_BASE_URL=proxy + "/other", OPENAI_API_KEY="ambient-key",
                       OPENAI_ORG_ID="ambient-org", OPENAI_PROJECT_ID="ambient-project",
                       OPENAI_CUSTOM_HEADERS="X-Extra: ambient-header", BOUBOU_LINK_KEY="voice-key",
                       HTTP_PROXY=proxy, ALL_PROXY=proxy, NO_PROXY="", SSL_CERT_FILE="missing.pem"),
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
                end, = events
            self.assertTrue(self.http.unbuffered)
            self.assertEqual((delta.text, end.status), ("OK", "completed"))
            self.assertNotIn(self.server.api_key, repr(vars(model)))
            self.assertNotIn(self.server.api_key, os.environ.values())
        self.assertTrue(client.is_closed())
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

    def test_failed_warmup_closes_client_without_replay(self):
        import openai

        for mode in (429, 503, 307, "drop", "html", "bad-status", "bad-chunk",
                     b'{"object":"response","status":"failed","output":[]}',
                     b'{"object":"response","status":"incomplete","output":[]}', b'{"error":{}}', b"junk"):
            with self.subTest(mode=mode):
                self.http.mode = mode
                self.http.requests.clear()
                with (
                    patch.object(openai, "OpenAI", wraps=openai.OpenAI) as create,
                    self.assertRaises(openai.APIConnectionError) as error,
                ):
                    with self.handler():
                        self.fail("Accepted a failed warmup")
                self.assertEqual(len(self.http.requests), 1)
                self.assertTrue(create.call_args.kwargs["http_client"].is_closed)
                self.assertNotIn(self.server.api_key, "".join(traceback.format_exception(error.exception)))

    def test_stream_failures_never_replay(self):
        import httpx
        import openai

        with self.handler() as model:
            for mode in (503, 307, "drop", "partial"):
                self.http.mode = mode
                self.http.requests.clear()
                error = httpx.RemoteProtocolError if mode == "partial" else openai.APIConnectionError
                with self.subTest(mode=mode), self.assertRaises(error):
                    list(model._iter_events(model._request("one turn", {})))
                self.assertEqual([body["input"] for _, _, body in self.http.requests], ["one turn"])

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
        import openai

        url = self.server.base_url
        for other in (url.replace("127.0.0.1", "localhost"), url + "/", url + "?x", "http://127.0.0.1:0/v1"):
            with self.assertRaises(ValueError), boubou_responses.handler(replace(self.server, base_url=other),
                                                                        Event(), Queue(), Queue()):
                self.fail("Accepted a different server")
        with self.handler() as model:
            with self.assertRaises(openai.APIConnectionError):
                model.client.models.list()
            with self.assertRaises(openai.APIConnectionError):
                model.client.responses.create(model="other", input="wrong model")
            with self.assertRaises(openai.APIConnectionError):
                model.client.with_options(base_url=url + "/extra").responses.create(model="qwen", input="wrong route")
        self.assertEqual(len(self.http.requests), 1)

    def test_dead_child_prevents_connect(self):
        import openai

        with self.handler() as model, patch("socket.create_connection", side_effect=AssertionError) as connect:
            self.server.process.poll.return_value = 0
            with self.assertRaises(openai.APIConnectionError):
                model._request("late", {})
            connect.assert_not_called()
            self.assertTrue(model.client.is_closed())

    def test_exit_during_connect_sends_no_http(self):
        import openai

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
            with self.assertRaises(openai.APIConnectionError):
                model._request("late", {})
            send.assert_not_called()
            self.assertTrue(model.client.is_closed())
        self.assertEqual(len(self.http.requests), 1)

    @unittest.skipUnless(Path(sys.executable).with_name("python311._pth").is_file(), "Needs the private Python")
    def test_installed_handler(self):
        # Discovery puts the source directory on sys.path. Run the file directly
        # with python311._pth to exercise only the installed modules.
        result = subprocess.run(
            [sys.executable, "-I", "-B", __file__, "ResponsesTest.test_warmup_and_stream"],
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
