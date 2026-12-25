"""Exercise the Windows speech-only app factory without model dependencies."""

import asyncio
import logging
import json
import sys
import unittest
from threading import Event
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import ANY, Mock, call, patch

import boubou_speech
import pocket

CONTRACT = Path(__file__).resolve().parents[2] / "server/http/vectors.json"


class SpeechAppTest(unittest.TestCase):
    def test_prepares_and_loads_only_the_cpu_alba_model(self):
        events = Mock()
        model = Mock(sample_rate=24000, has_voice_cloning=False)
        state, app, voice = object(), object(), object()
        model.get_state_for_audio_prompt.return_value = state
        events.load_model.return_value = model
        events.private_app.return_value = app
        modules = {
            "pocket_tts": SimpleNamespace(TTSModel=SimpleNamespace(load_model=events.load_model)),
            "boubou_pocket_api": SimpleNamespace(private_app=events.private_app),
            "boubou_voice": voice,
        }
        directory = Path("relative-tts").absolute()
        key = b"synthetic-key"
        with patch.object(boubou_speech, "prepare", events.prepare), patch.dict(sys.modules, modules):
            self.assertIs(boubou_speech.speech_app("relative-tts", key), app)
        with patch.object(boubou_speech, "prepare"), patch.dict(sys.modules, modules):
            boubou_speech.speech_app("relative-tts", key, voices={"alba": None})
        events.private_app.assert_called_with(key, model, state, voice, voices={"alba": None})
        events.reset_mock()
        with patch.object(boubou_speech, "prepare", events.prepare), patch.dict(sys.modules, modules):
            boubou_speech.speech_app("relative-tts", key)
        self.assertEqual(events.mock_calls, [
            call.prepare(pocket_dir=directory),
            call.load_model(language=pocket.LANGUAGE),
            call.load_model().to("cpu"),
            call.load_model().get_state_for_audio_prompt(directory / "alba.safetensors"),
            call.private_app(key, model, state, voice),
        ])
        self.assertEqual(model.to.call_count, 1)
        self.assertEqual(model.get_state_for_audio_prompt.call_count, 1)
        model.get_state_for_audio_prompt.assert_called_with(directory / "alba.safetensors")

    def test_rejects_bad_sample_rate_and_cloning_before_state_or_app(self):
        for rate, cloning in ((16000, False), (24000, True), (24000, None)):
            with self.subTest(rate=rate, cloning=cloning):
                model = Mock(sample_rate=rate, has_voice_cloning=cloning)
                factory = Mock(return_value=model)
                private_app = Mock()
                modules = {
                    "pocket_tts": SimpleNamespace(TTSModel=SimpleNamespace(load_model=factory)),
                    "boubou_pocket_api": SimpleNamespace(private_app=private_app),
                    "boubou_voice": object(),
                }
                with patch.object(boubou_speech, "prepare"), patch.dict(sys.modules, modules):
                    with self.assertRaisesRegex(ValueError, "Expected 24 kHz Pocket TTS without voice cloning"):
                        boubou_speech.speech_app("relative-tts", b"synthetic-key")
                model.to.assert_called_once_with("cpu")
                model.get_state_for_audio_prompt.assert_not_called()
                private_app.assert_not_called()


class TranscriptionAppTest(unittest.TestCase):
    def test_loads_cpu_model_and_passes_recognizer(self):
        model = Mock()
        model.transcribe.return_value = " recognized "
        factory = Mock(return_value=object())
        threads = Mock()
        loader = Mock(return_value=model)
        modules = {
            "torch": SimpleNamespace(set_num_threads=threads),
            "parakeet": SimpleNamespace(load_model=loader),
            "boubou_voice": SimpleNamespace(_private_transcription_app=factory),
        }
        with patch.object(boubou_speech, "check_redist") as redist, \
             patch.object(boubou_speech, "_prepare_torch") as setup, patch.dict(sys.modules, modules):
            result = boubou_speech.transcription_app("stt", b"key")
        redist.assert_called_once_with(Path(sys.executable).parent)
        setup.assert_called_once_with(Path(sys.executable).parent)
        threads.assert_called_once_with(2)
        loader.assert_called_once_with(Path("stt").absolute())
        self.assertIs(result, factory.return_value)
        key, recognize = factory.call_args.args
        self.assertEqual(key, b"key")
        samples = object()
        self.assertEqual(recognize(samples, None), ("recognized", None))
        model.transcribe.assert_called_once_with(samples)


class PublicSpeechTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.calls = []

        async def private(scope, receive, send):
            self.calls.append((scope, await receive()))
            await send({"type": "http.response.start", "status": 200, "headers": []})
            await send({"type": "http.response.body", "body": b"audio"})

        self.app = boubou_speech.public_speech_app(private, b"synthetic-key", 12345)

    async def request(self, path, *, method="GET", headers=(), body=b""):
        sent = []
        reads = []

        async def receive():
            reads.append(True)
            return {"type": "http.request", "body": body, "more_body": False}

        async def send(message):
            sent.append(message)

        await self.app({"type": "http", "path": path, "method": method,
                        "headers": [(b"host", b"127.0.0.1:12345"), *headers]}, receive, send)
        return sent, reads

    async def test_access_host_origin_and_disabled_routes(self):
        good = [(b"authorization", b"Bearer synthetic-key")]
        for headers in ([], [(b"authorization", b"Bearer wrong")],
                        good + [(b"host", b"127.0.0.1:12345")],
                        good + [(b"origin", b"https://example.invalid")]):
            response, reads = await self.request("/v1/audio/transcriptions", method="POST", headers=headers)
            self.assertIn(response[0]["status"], (401, 403))
            self.assertFalse(reads)
        for method, path in (("POST", "/v1/audio/transcriptions"), ("GET", "/v1/realtime")):
            response, reads = await self.request(path, method=method, headers=good)
            self.assertEqual(response[0]["status"], 400)
            self.assertEqual(json.loads(response[1]["body"])["error"]["code"], "unsupported_profile")
            self.assertFalse(reads)
        self.assertFalse(self.calls)

    async def test_discovery_and_speech_only_delegation(self):
        good = [(b"authorization", b"Bearer synthetic-key")]
        response, _ = await self.request("/v1/capabilities", headers=good)
        capability = json.loads(response[1]["body"])
        self.assertEqual(capability["speech"]["default_voice"], "alba")
        self.assertIsNone(capability["components"]["stt"])
        self.assertIsNone(capability["realtime"])
        response, _ = await self.request("/v1/audio/voices", headers=good)
        self.assertEqual(json.loads(response[1]["body"])["voices"][0]["id"], "alba")
        response, _ = await self.request("/v1/audio/speech", method="POST", headers=good, body=b"{}")
        self.assertEqual(response[0]["status"], 200)
        scope, body = self.calls.pop()
        self.assertNotIn((b"authorization", b"Bearer synthetic-key"), scope["headers"])
        self.assertIn((b"boubou-runner-key", b"synthetic-key"), scope["headers"])
        self.assertEqual(body["body"], b"{}")
        response, _ = await self.request("/", headers=good)
        self.assertEqual(response[0]["status"], 404)
        response, reads = await self.request("/v1/audio/speech", method="POST",
                                             headers=good + [(b"boubou-runner-key", b"fake")])
        self.assertEqual(response[0]["status"], 400)
        self.assertFalse(reads)
        self.assertFalse(self.calls)

    async def test_speech_requests_are_serialized(self):
        entered = asyncio.Event()
        release = asyncio.Event()
        calls = []

        async def private(scope, receive, send):
            calls.append(await receive())
            entered.set()
            await release.wait()
            await send({"type": "http.response.start", "status": 200, "headers": []})
            await send({"type": "http.response.body", "body": b"audio"})

        self.app = boubou_speech.public_speech_app(private, b"synthetic-key", 12345)
        good = [(b"authorization", b"Bearer synthetic-key")]
        first = asyncio.create_task(self.request("/v1/audio/speech", method="POST", headers=good))
        await entered.wait()
        second = asyncio.create_task(self.request("/v1/audio/speech", method="POST", headers=good))
        await asyncio.sleep(0)
        self.assertEqual(len(calls), 1)
        response, _ = await self.request("/v1/capabilities", headers=good)
        self.assertEqual(json.loads(response[1]["body"])["state"], "busy")
        release.set()
        await asyncio.gather(first, second)
        self.assertEqual(len(calls), 2)

    async def test_burst_limits_admission_and_cancellation_releases_it(self):
        speech = "/v1/audio/speech"
        transcription = "/v1/audio/transcriptions"
        good = [(b"authorization", b"Bearer synthetic-key")]

        for profile, active_path, queued_path in (
            ("speech", speech, speech),
            ("transcription", transcription, transcription),
            ("combined", speech, transcription),
            ("combined", transcription, speech),
        ):
            with self.subTest(profile=profile, active=active_path, queued=queued_path):
                entered = asyncio.Event()
                release = asyncio.Event()
                calls = []
                tasks = []

                async def private(scope, receive, send):
                    calls.append((scope["path"], (await receive())["body"]))
                    entered.set()
                    await release.wait()
                    await send({"type": "http.response.start", "status": 200, "headers": []})
                    await send({"type": "http.response.body", "body": b"ok"})

                if profile == "speech":
                    self.app = boubou_speech.public_speech_app(private, b"synthetic-key", 12345)
                elif profile == "transcription":
                    self.app = boubou_speech.public_transcription_app(private, b"synthetic-key", 12345)
                else:
                    self.app = boubou_speech.public_speech_transcription_app(
                        private, private, b"synthetic-key", 12345)

                async def start(path, body):
                    started = asyncio.Event()

                    async def run():
                        started.set()
                        return await self.request(path, method="POST", headers=good, body=body)

                    task = asyncio.create_task(run())
                    tasks.append(task)
                    await started.wait()
                    return task

                try:
                    first = await start(active_path, b"active")
                    await entered.wait()
                    waiters = [await start(queued_path, str(i).encode()) for i in range(8)]
                    response, reads = await self.request(
                        queued_path, method="POST", headers=good, body=b"rejected")
                    self.assertFalse(reads)
                    self.assertEqual(calls, [(active_path, b"active")])
                    self.assertEqual(response[0]["status"], 429)
                    headers = response[0]["headers"]
                    self.assertEqual([v for k, v in headers if k.lower() == b"retry-after"], [b"1"])
                    self.assertIn((b"content-type", b"application/json"), headers)
                    self.assertIn((b"content-length", str(len(response[1]["body"])).encode()), headers)
                    self.assertIn((b"cache-control", b"no-store"), headers)
                    error = json.loads(response[1]["body"])["error"]
                    self.assertEqual((error["code"], error["type"], error["param"]),
                                     ("queue_full", "rate_limit_error", None))
                    status, _ = await self.request("/v1/capabilities", headers=good)
                    self.assertEqual(json.loads(status[1]["body"])["state"], "busy")
                    waiters[0].cancel()
                    with self.assertRaises(asyncio.CancelledError):
                        await waiters[0]
                    replacement = await start(queued_path, b"replacement")
                    release.set()
                    results = await asyncio.gather(first, *waiters[1:], replacement)
                    self.assertTrue(all(result[0][0]["status"] == 200 for result in results))
                    self.assertEqual(calls, [(active_path, b"active")] +
                                     [(queued_path, str(i).encode()) for i in range(1, 8)] +
                                     [(queued_path, b"replacement")])
                    status, _ = await self.request("/v1/capabilities", headers=good)
                    self.assertEqual(json.loads(status[1]["body"])["state"], "idle")
                    response, _ = await self.request(queued_path, method="POST", headers=good, body=b"next")
                    self.assertEqual(response[0]["status"], 200)
                    self.assertEqual(calls[-1], (queued_path, b"next"))
                finally:
                    release.set()
                    for task in tasks:
                        if not task.done():
                            task.cancel()
                    await asyncio.gather(*tasks, return_exceptions=True)

    async def test_body_deadline_and_queue_timeout_release_admission(self):
        started = asyncio.Event()
        blocked = asyncio.Event()
        scope = {"type": "http", "path": "/v1/audio/speech", "method": "POST",
                 "headers": [(b"host", b"127.0.0.1:12345"),
                             (b"authorization", b"Bearer synthetic-key")]}
        sent = []

        async def receive():
            started.set()
            await blocked.wait()

        async def send(message):
            sent.append(message)

        with patch.object(boubou_speech, "SPEECH_BODY_TIMEOUT", 0.1), \
             patch.object(boubou_speech, "SPEECH_QUEUE_TIMEOUT", 0.01):
            first = asyncio.create_task(self.app(scope, receive, send))
            await started.wait()
            queued, _ = await self.request("/v1/audio/speech", method="POST",
                                           headers=[(b"authorization", b"Bearer synthetic-key")])
            self.assertEqual(queued[0]["status"], 503)
            self.assertEqual(json.loads(queued[1]["body"])["error"]["code"], "queue_timeout")
            self.assertEqual(json.loads(queued[1]["body"])["error"]["type"], "server_error")
            self.assertFalse([v for k, v in queued[0]["headers"] if k.lower() == b"retry-after"])
            await first
        self.assertEqual(sent[0]["status"], 408)
        self.assertEqual(json.loads(sent[1]["body"])["error"]["code"], "upload_timeout")
        self.assertEqual(json.loads(sent[1]["body"])["error"]["type"], "invalid_request_error")
        self.assertFalse([v for k, v in sent[0]["headers"] if k.lower() == b"retry-after"])
        response, _ = await self.request("/v1/audio/speech", method="POST",
                                         headers=[(b"authorization", b"Bearer synthetic-key")], body=b"{}")
        self.assertEqual(response[0]["status"], 200)

    async def test_body_deadline_covers_trickled_chunks(self):
        scope = {"type": "http", "path": "/v1/audio/speech", "method": "POST",
                 "headers": [(b"host", b"127.0.0.1:12345"),
                             (b"authorization", b"Bearer synthetic-key")]}
        sent = []

        async def receive():
            await asyncio.sleep(0.01)
            return {"type": "http.request", "body": b"x", "more_body": True}

        async def send(message):
            sent.append(message)

        with patch.object(boubou_speech, "SPEECH_BODY_TIMEOUT", 0.03):
            await self.app(scope, receive, send)
        self.assertEqual(sent[0]["status"], 408)
        self.assertFalse(self.calls)

    async def test_body_limit_and_websocket_closed(self):
        good = [(b"authorization", b"Bearer synthetic-key")]
        response, _ = await self.request("/v1/audio/speech", method="POST", headers=good, body=b"x" * 65537)
        self.assertEqual(response[0]["status"], 413)
        self.assertFalse(self.calls)
        sent = []

        async def send(message):
            sent.append(message)

        await self.app({"type": "websocket"}, None, send)
        self.assertEqual(sent[0]["type"], "websocket.close")
        observed = []

        async def lifespan(scope, receive, send):
            observed.append(scope["type"])

        app = boubou_speech.public_speech_app(lifespan, b"synthetic-key", 12345)
        await app({"type": "lifespan"}, None, send)
        self.assertEqual(observed, ["lifespan"])


class PublicTranscriptionTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.calls = []

        async def private(scope, receive, send):
            self.calls.append((scope, await receive()))
            await send({"type": "http.response.start", "status": 200, "headers": []})
            await send({"type": "http.response.body", "body": b"recognized"})

        self.app = boubou_speech.public_transcription_app(private, b"synthetic-key", 12345)

    request = PublicSpeechTest.request

    async def test_transcription_admission_discovery_and_limits(self):
        good = [(b"authorization", b"Bearer synthetic-key")]
        path = "/v1/audio/transcriptions"
        response, reads = await self.request(path, method="POST")
        self.assertEqual(response[0]["status"], 401)
        self.assertFalse(reads)
        response, _ = await self.request("/v1/capabilities", headers=good)
        result = json.loads(response[1]["body"])
        self.assertEqual(result["components"], {"stt": "parakeet-tdt-0.6b-v3", "llm": None, "tts": None})
        self.assertEqual(result["transcription"]["max_body_bytes"], 26 * 1024 * 1024)
        self.assertIsNone(result["speech"])
        self.assertIsNone(result["realtime"])
        for method, disabled in (("GET", "/v1/audio/voices"), ("POST", "/v1/audio/speech"),
                                 ("GET", "/v1/realtime")):
            response, reads = await self.request(disabled, method=method, headers=good)
            self.assertEqual(response[0]["status"], 400)
            self.assertEqual(json.loads(response[1]["body"])["error"]["code"], "unsupported_profile")
            self.assertFalse(reads)
        response, _ = await self.request(path, method="POST", headers=good, body=b"multipart")
        self.assertEqual(response[0]["status"], 200)
        scope, body = self.calls.pop()
        self.assertIn((b"boubou-runner-key", b"synthetic-key"), scope["headers"])
        self.assertNotIn((b"authorization", b"Bearer synthetic-key"), scope["headers"])
        self.assertEqual(body["body"], b"multipart")
        with patch.object(boubou_speech, "TRANSCRIPTION_MAX_BODY", 3):
            response, _ = await self.request(path, method="POST", headers=good, body=b"four")
        self.assertEqual(response[0]["status"], 413)
        self.assertFalse(self.calls)


class PublicCombinedTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.calls = []
        self.entered = asyncio.Event()
        self.release = asyncio.Event()

        async def speech(scope, receive, send):
            self.calls.append(("speech", scope, await receive()))
            self.entered.set()
            await self.release.wait()
            await send({"type": "http.response.start", "status": 200, "headers": []})
            await send({"type": "http.response.body", "body": b"speech"})

        async def transcription(scope, receive, send):
            self.calls.append(("transcription", scope, await receive()))
            await send({"type": "http.response.start", "status": 200, "headers": []})
            await send({"type": "http.response.body", "body": b"transcription"})

        self.app = boubou_speech.public_speech_transcription_app(speech, transcription, b"synthetic-key", 12345)

    request = PublicSpeechTest.request

    async def test_combined_discovery_admission_and_route_specific_limits(self):
        good = [(b"authorization", b"Bearer synthetic-key")]
        response, reads = await self.request("/v1/audio/transcriptions", method="POST")
        self.assertEqual(response[0]["status"], 401)
        self.assertFalse(reads)
        response, _ = await self.request("/v1/capabilities", headers=good)
        cap = json.loads(response[1]["body"])
        self.assertEqual(cap["components"], {"stt": "parakeet-tdt-0.6b-v3", "llm": None,
                                             "tts": "pocket-tts:english_2026-10"})
        self.assertTrue(cap["speech"]["ready"] and cap["transcription"]["ready"])
        self.assertIsNone(cap["realtime"])
        response, _ = await self.request("/v1/models", headers=good)
        self.assertEqual(json.loads(response[1]["body"])["data"][0]["id"], "boubou")
        response, _ = await self.request("/v1/audio/voices", headers=good)
        self.assertEqual(json.loads(response[1]["body"])["voices"][0]["id"], "alba")
        response, _ = await self.request("/v1/realtime", headers=good)
        self.assertEqual(json.loads(response[1]["body"])["error"]["code"], "unsupported_profile")
        for path, limit in (("/v1/audio/speech", "SPEECH_MAX_BODY"),
                            ("/v1/audio/transcriptions", "TRANSCRIPTION_MAX_BODY")):
            with patch.object(boubou_speech, limit, 3):
                response, _ = await self.request(path, method="POST", headers=good, body=b"four")
            self.assertEqual(response[0]["status"], 413)
            self.assertEqual(json.loads(response[1]["body"])["error"]["message"], "Send at most 3 bytes.")
        self.assertFalse(self.calls)
        self.release.set()
        for path, expected in (("/v1/audio/speech", "speech"),
                               ("/v1/audio/transcriptions", "transcription")):
            response, _ = await self.request(path, method="POST", headers=good, body=b"data")
            self.assertEqual(response[0]["status"], 200)
            name, scope, body = self.calls.pop()
            self.assertEqual(name, expected)
            self.assertIn((b"boubou-runner-key", b"synthetic-key"), scope["headers"])
            self.assertNotIn((b"authorization", b"Bearer synthetic-key"), scope["headers"])
            self.assertEqual(body["body"], b"data")

    async def test_speech_and_transcription_share_one_seat(self):
        good = [(b"authorization", b"Bearer synthetic-key")]
        first = asyncio.create_task(self.request("/v1/audio/speech", method="POST", headers=good))
        await self.entered.wait()
        second = asyncio.create_task(self.request("/v1/audio/transcriptions", method="POST", headers=good))
        try:
            await asyncio.sleep(0)
            self.assertEqual([call[0] for call in self.calls], ["speech"])
            response, _ = await self.request("/v1/capabilities", headers=good)
            self.assertEqual(json.loads(response[1]["body"])["state"], "busy")
        finally:
            self.release.set()
            await asyncio.gather(first, second)
        self.assertEqual([call[0] for call in self.calls], ["speech", "transcription"])


class SharedContractTest(unittest.IsolatedAsyncioTestCase):
    async def test_answers_like_the_gateway(self):
        """The gateway runs the same list. Cross-origin access and OPTIONS differ on purpose."""
        async def private(scope, receive, send):
            self.fail("A refused request reached the runner")

        key = b"synthetic-key"
        apps = {
            "speech": boubou_speech.public_speech_app(private, key, 12345),
            "transcription": boubou_speech.public_transcription_app(private, key, 12345),
            "speech,transcription": boubou_speech.public_speech_transcription_app(private, private, key, 12345),
        }
        requests = json.loads(CONTRACT.read_text("utf-8"))
        for request, apis in ((request, apis) for request in requests for apis in request["apis"]):
            with self.subTest(request["name"], apis=apis):
                fill = lambda text: text.replace("{key}", key.decode()).encode()
                path, _, query = fill(request["path"]).partition(b"?")
                sent = []

                async def receive():
                    self.fail("A refusal waited for the body")

                async def send(message):
                    sent.append(message)

                await apps[apis]({
                    "type": "http", "method": request["method"], "path": path.decode(), "query_string": query,
                    "headers": [(b"host", b"127.0.0.1:12345"),
                                *((name.lower().encode(), fill(value)) for name, value in request["headers"])],
                }, receive, send)
                headers = dict(sent[0]["headers"])
                body = json.loads(sent[1]["body"])
                self.assertEqual(sent[0]["status"], request["status"])
                for name in ("Allow", "Retry-After", "WWW-Authenticate"):
                    expected = request["reply_headers"].get(name)
                    self.assertEqual(headers.get(name.lower().encode()), expected and expected.encode())
                if "body" in request:
                    self.assertEqual(body, request["body"])
                else:
                    self.assertEqual({name: body["error"][name] for name in ("code", "type")}, request["error"])
                    self.assertIsNone(body["error"]["param"])


class CombinedServerTest(unittest.TestCase):
    def test_loads_transcription_first_and_stops_before_speech(self):
        stop = Event()
        order = []

        def load_transcription(directory, key):
            order.append(("transcription", directory, key))
            stop.set()
            return object()

        with patch.object(boubou_speech, "transcription_app", side_effect=load_transcription), \
             patch.object(boubou_speech, "speech_app") as speech:
            boubou_speech.serve_speech_transcription(Mock(), stop, Path("tts"), Path("stt"), b"key")
        self.assertEqual(order, [("transcription", Path("stt"), b"key")])
        speech.assert_not_called()

    def test_both_factories_complete_before_public_wrapper(self):
        stop = Event()
        events = Mock()
        speech, transcription = object(), object()
        events.transcription.return_value = transcription
        events.speech.return_value = speech

        def serve(sock, stopped, key, make_private, make_public, label):
            apps = make_private()
            self.assertEqual(apps, (speech, transcription))
            self.assertEqual(label, "speech and transcription")
            make_public(apps, key, 12345)

        with patch.object(boubou_speech, "transcription_app", events.transcription), \
             patch.object(boubou_speech, "speech_app", events.speech), \
             patch.object(boubou_speech, "public_speech_transcription_app", events.public), \
             patch.object(boubou_speech, "_serve_selected", side_effect=serve):
            boubou_speech.serve_speech_transcription(Mock(), stop, Path("tts"), Path("stt"), b"key")
        self.assertEqual(events.mock_calls, [
            call.transcription(Path("stt"), b"key"),
            call.speech(Path("tts"), b"key", voices={"alba": None}),
            call.public(speech, transcription, b"key", 12345),
        ])


class SpeechServerTest(unittest.TestCase):
    def test_owner_stop_and_unexpected_exit(self):
        sock, app, directory, key = Mock(), object(), Path("tts"), b"synthetic-key"
        sock.getsockname.return_value = ("127.0.0.1", 12345)

        for case in ("stop_before", "stop_during_load", "owner_stop", "unexpected", "never_started"):
            with self.subTest(case=case):
                stop = Event()
                if case == "stop_before":
                    stop.set()

                def load(*args, **kwargs):
                    if case == "stop_during_load":
                        stop.set()
                    return app

                make_app = Mock(side_effect=load)
                config = Mock(return_value=object())
                servers = []

                class Server:
                    def __init__(self, value):
                        self.started = False
                        self.should_exit = False
                        self.sockets = None
                        servers.append(self)

                    async def on_tick(self, counter):
                        return self.should_exit

                    def run(self, *, sockets):
                        self.sockets = sockets
                        self.started = case != "never_started"
                        if case == "owner_stop":
                            stop.set()
                            self.tick = asyncio.run(self.on_tick(0))

                module = SimpleNamespace(Server=Server, Config=config)
                old_disabled = logging.root.manager.disable
                with patch.object(boubou_speech, "speech_app", make_app), patch.dict(sys.modules, {"uvicorn": module}):
                    if case in ("unexpected", "never_started"):
                        with self.assertRaisesRegex(RuntimeError, "^The Windows speech service failed$"):
                            boubou_speech.serve_speech(sock, stop, directory, key)
                    else:
                        boubou_speech.serve_speech(sock, stop, directory, key)
                self.assertEqual(logging.root.manager.disable, old_disabled)
                if case == "stop_before":
                    make_app.assert_not_called()
                else:
                    make_app.assert_called_once_with(directory, key, voices={"alba": None})
                if case in ("stop_before", "stop_during_load"):
                    config.assert_not_called()
                else:
                    self.assertEqual(servers[0].sockets, [sock])
                    config.assert_called_once_with(
                        ANY, workers=1, ws="none", proxy_headers=False, forwarded_allow_ips=[],
                        log_config=None, access_log=False, server_header=False, timeout_graceful_shutdown=2,
                    )
                if case == "owner_stop":
                    self.assertTrue(servers[0].tick)


if __name__ == "__main__":
    unittest.main()
