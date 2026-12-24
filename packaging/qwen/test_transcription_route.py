"""Exercise the extracted transcription route without loading models."""

import asyncio
import importlib.util
import io
import logging
import sys
import threading
import types
from contextlib import contextmanager, nullcontext
import unittest
import wave
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest.mock import Mock, patch

from fastapi import FastAPI
from fastapi.responses import JSONResponse
from fastapi.testclient import TestClient
import soxr

spec = importlib.util.spec_from_file_location("voice", Path(__file__).with_name("voice.py"))
voice = importlib.util.module_from_spec(spec)
spec.loader.exec_module(voice)


class TranscriptionRoute(unittest.TestCase):
    def test_validation_and_injected_transcriber(self):
        def invalid(param, message, code="invalid_request", status=400):
            return JSONResponse({"error": {"type": "invalid_request_error", "code": code,
                                           "param": param, "message": message}}, status_code=status,
                                headers={"Cache-Control": "no-store"})

        def transcribe(recording, response_format, left, hint):
            self.assertEqual(recording.read(), b"audio bytes")
            self.assertEqual(hint, "")
            self.assertEqual(response_format, "json")
            self.assertFalse(left.is_set())
            return {"text": "Park Street."}

        fake = Mock(side_effect=transcribe)
        app = FastAPI()
        voice.register_transcriptions(app, fake, invalid=invalid,
                                      departed=lambda: invalid(None, "departed"),
                                      max_file_bytes=25 * 1024 * 1024)
        with TestClient(app) as client:
            bad = client.post("/v1/audio/transcriptions", content=b"audio bytes",
                              headers={"Content-Type": "audio/wav"})
            self.assertEqual(bad.status_code, 415)
            self.assertEqual(bad.json()["error"]["code"], "unsupported_media_type")
            fake.assert_not_called()
            good = client.post("/v1/audio/transcriptions",
                               files={"file": ("sample.wav", b"audio bytes", "audio/wav")})
            self.assertEqual(good.status_code, 200)
            self.assertEqual(good.json(), {"text": "Park Street."})
            fake.assert_called_once()


class PrivateTranscriptionApp(unittest.TestCase):
    key = b"secret-key"

    @staticmethod
    def recording(frames=b"\x00\x20" * 160):
        out = io.BytesIO()
        with wave.open(out, "wb") as audio:
            audio.setnchannels(1)
            audio.setsampwidth(2)
            audio.setframerate(16000)
            audio.writeframes(frames)
        return out.getvalue()

    def test_authentication_precedes_body_read(self):
        recognize = Mock()
        app = voice._private_transcription_app(self.key, recognize)

        async def rejected(headers):
            sent = []

            async def receive():
                self.fail("unauthorized request read its body")

            async def send(message):
                sent.append(message)

            await app({"type": "http", "method": "POST", "path": "/v1/audio/transcriptions",
                       "headers": headers}, receive, send)
            self.assertEqual(sent[0]["status"], 403)

        for headers in ([], [(b"boubou-runner-key", b"wrong")],
                        [(b"boubou-runner-key", self.key), (b"boubou-runner-key", self.key)]):
            with self.subTest(headers=headers):
                asyncio.run(rejected(headers))
        recognize.assert_not_called()

    def test_factory_does_not_import_pipeline_or_mlx(self):
        import builtins

        actual_import = builtins.__import__

        def guarded(name, *args, **kwargs):
            if name == "mlx" or name.startswith(("mlx.", "mlx_audio", "speech_to_speech")):
                raise AssertionError(f"unexpected model or pipeline import: {name}")
            return actual_import(name, *args, **kwargs)

        with patch("builtins.__import__", side_effect=guarded):
            voice._private_transcription_app(self.key, Mock())

    def test_upload_validation_and_formats(self):
        recognize = Mock(return_value=(" Park Street. ", "en-auto"))
        app = voice._private_transcription_app(self.key, recognize)
        headers = {"boubou-runner-key": self.key.decode()}
        with TestClient(app) as client:
            bad = client.post("/v1/audio/transcriptions", headers=headers, content=b"bad")
            self.assertEqual((bad.status_code, bad.json()["error"]["code"]), (415, "unsupported_media_type"))
            bad = client.post("/v1/audio/transcriptions", headers=headers,
                              files={"file": ("bad.wav", b"bad", "audio/wav")})
            self.assertEqual((bad.status_code, bad.json()["error"]["code"]), (400, "invalid_audio"))
            recognize.assert_not_called()
            for fmt, expected in (("json", {"text": "Park Street."}),
                                  ("text", "Park Street."),
                                  ("verbose_json", {"task": "transcribe", "language": "en",
                                                    "duration": 0.01, "text": "Park Street."})):
                response = client.post("/v1/audio/transcriptions", headers=headers, data={"response_format": fmt},
                                       files={"file": ("sample.wav", self.recording(), "audio/wav")})
                self.assertEqual(response.status_code, 200)
                self.assertEqual(response.text if fmt == "text" else response.json(), expected)
            self.assertEqual(recognize.call_count, 3)
            self.assertEqual(len(recognize.call_args.args[0]), 160)
            for path in ("/v1/audio/speech", "/v1/realtime", "/docs", "/openapi.json", "/redoc"):
                self.assertEqual(client.post(path, headers=headers).status_code, 404)

    def test_language_hint_reaches_only_a_recognizer_with_codes(self):
        def ask(client, *fields):
            files = [("file", ("a.wav", self.recording())), *((name, (None, value)) for name, value in fields)]
            response = client.post("/v1/audio/transcriptions", files=files,
                                   headers={"boubou-runner-key": self.key.decode()})
            error = response.json().get("error")
            return (response.status_code, error["code"], error["param"]) if error else response.json()

        several = [(("languages", "en"),), (("languages[]", "en"), ("languages[]", "de")),
                   (("language", " "), ("languages", "en"))]
        for codes in ((), ("fr", "th", "yue")):
            recognize = Mock(return_value=("Bonjour.", "fr"))
            with self.subTest(codes=codes), TestClient(voice._private_transcription_app(
                    self.key, recognize, codes)) as client:
                for value in ("xx", "auto", "th-TH", "thai", "fr,th", "fr th"):
                    self.assertEqual(ask(client, ("language", value)), (400, "unsupported_parameter", "language"))
                if not codes:
                    self.assertEqual(ask(client, ("language", "fr")), (400, "unsupported_parameter", "language"))
                self.assertEqual(ask(client, ("language", "fr"), ("language", "fr")),
                                 (400, "invalid_request", "language"))
                for fields in several:
                    self.assertEqual(ask(client, *fields), (400, "unsupported_parameter", fields[-1][0]))
                    self.assertEqual(ask(client, *fields[-1:], ("language", "fr")),
                                     (400, "invalid_request", fields[-1][0]))
                recognize.assert_not_called()
                verbose = ("response_format", "verbose_json")
                for value in ("fr", " TH ", "Yue\n") if codes else ():
                    self.assertEqual(ask(client, ("language", value), verbose)["language"], "")
                    self.assertEqual(recognize.call_args.kwargs, {"language": value.strip().lower()})
                # The next file is detected afresh, and blank fields change nothing.
                for fields in ((), (("language", " "), ("languages", ""), ("languages[]", " "), ("languages[]", ""))):
                    self.assertEqual(ask(client, *fields, verbose)["language"], "fr")
                    self.assertEqual(recognize.call_args.kwargs, {})

    def test_silence_has_no_words(self):
        recognize = Mock(return_value=("Thank you.", "en"))
        app = voice._private_transcription_app(self.key, recognize)
        headers = {"boubou-runner-key": self.key.decode()}
        second = bytes(2 * 16000)
        with TestClient(app) as client:
            def post(frames, fmt):
                response = client.post("/v1/audio/transcriptions", headers=headers, data={"response_format": fmt},
                                       files={"file": ("sample.wav", self.recording(frames), "audio/wav")})
                self.assertEqual(response.status_code, 200)
                return response.text if fmt == "text" else response.json()

            for seconds in (6, 30, 600):
                with self.subTest(seconds=seconds):
                    self.assertEqual(post(second * seconds, "json"), {"text": ""})
            self.assertEqual(post(second, "text"), "")
            self.assertEqual(post(second, "verbose_json"),
                             {"task": "transcribe", "language": "", "duration": 1.0, "text": ""})
            recognize.assert_not_called()
            # One smallest step, up or down, is sound. So are words after a long silence.
            for frames in (b"\x01\x00", b"\xff\xff", second * 30 + b"\x00\x20" * 160):
                recognize.reset_mock()
                self.assertEqual(post(frames, "json"), {"text": "Thank you."})
                recognize.assert_called_once()
                self.assertEqual(len(recognize.call_args.args[0]), len(frames) // 2)

    def test_malformed_recognizer_result_returns_sanitized_error(self):
        for result in ((123, "en"), ("words", 123), ("words",), None):
            with self.subTest(result=result):
                app = voice._private_transcription_app(self.key, Mock(return_value=result))
                with TestClient(app) as client:
                    response = client.post(
                        "/v1/audio/transcriptions", headers={"boubou-runner-key": self.key.decode()},
                        files={"file": ("sample.wav", self.recording(), "audio/wav")})
                self.assertEqual(response.status_code, 500)
                self.assertEqual(response.json(), {"error": {
                    "type": "server_error", "code": "inference_failed", "param": None,
                    "message": "Recognition failed. Check the speech recognizer before trying again."}})

    def test_concurrent_requests_serialize_recognition(self):
        entered, release, second_decoded = threading.Event(), threading.Event(), threading.Event()
        calls = []
        decode_count = 0
        count_lock = threading.Lock()
        original = voice._transcription_decoder

        def decoder(*args):
            decode = original(*args)

            def tracked(*args):
                nonlocal decode_count
                samples = decode(*args)
                with count_lock:
                    decode_count += 1
                    if decode_count == 2:
                        second_decoded.set()
                return samples
            return tracked

        def recognize(samples, left):
            calls.append(len(samples))
            if len(calls) == 1:
                entered.set()
                if not release.wait(5):
                    raise AssertionError("first request was not released")
            return "ok", "en"

        with patch.object(voice, "_transcription_decoder", side_effect=decoder):
            app = voice._private_transcription_app(self.key, recognize)

        def post():
            with TestClient(app) as client:
                return client.post("/v1/audio/transcriptions", headers={"boubou-runner-key": self.key.decode()},
                                   files={"file": ("sample.wav", self.recording(), "audio/wav")})

        with ThreadPoolExecutor(max_workers=2) as pool:
            first = pool.submit(post)
            try:
                self.assertTrue(entered.wait(5))
                second = pool.submit(post)
                self.assertTrue(second_decoded.wait(5))
                self.assertEqual(calls, [160])
            finally:
                release.set()
            self.assertEqual(first.result(timeout=5).status_code, 200)
            self.assertEqual(second.result(timeout=5).status_code, 200)
        self.assertEqual(calls, [160, 160])

    def test_idle_is_confirmed_only_after_an_abandoned_recognition_returns(self):
        entered, release = threading.Event(), threading.Event()

        def recognize(samples, left):
            entered.set()
            if not release.wait(5):
                raise AssertionError("recognizer was not released")
            return "late", "en"

        app = voice._private_transcription_app(self.key, recognize)
        body = (b'--x\r\nContent-Disposition: form-data; name="file"; filename="a.wav"\r\n\r\n'
                + self.recording() + b"\r\n--x--\r\n")

        async def ask(method, path, headers=(), sent=b"", leave=None):
            incoming, outgoing = asyncio.Queue(), asyncio.Queue()
            incoming.put_nowait({"type": "http.request", "body": sent, "more_body": False})
            scope = {"type": "http", "method": method, "path": path, "query_string": b"",
                     "headers": [(b"boubou-runner-key", self.key), *headers], "asgi": {"spec_version": "2.3"}}
            answer = asyncio.create_task(app(scope, incoming.get, outgoing.put))
            if leave:
                await asyncio.to_thread(leave.wait, 5)
                incoming.put_nowait({"type": "http.disconnect"})
                return answer
            await answer
            return (await outgoing.get())["status"]

        async def check():
            self.assertEqual(await ask("GET", "/private/idle"), 204)
            media = [(b"content-type", b"multipart/form-data; boundary=x")]
            abandoned = await ask("POST", "/v1/audio/transcriptions", media, body, leave=entered)
            with patch.object(voice, "IDLE_PATIENCE", 0.1):
                self.assertEqual(await ask("GET", "/private/idle"), 503)
            # It answers as soon as the recognizer returns.
            confirmed = asyncio.create_task(ask("GET", "/private/idle"))
            await asyncio.sleep(0.1)
            self.assertFalse(confirmed.done())
            release.set()
            self.assertEqual(await asyncio.wait_for(confirmed, 5), 204)
            await asyncio.wait_for(abandoned, 5)

        asyncio.run(check())
        with TestClient(app) as client:
            self.assertEqual(client.get("/private/idle").status_code, 403)

    def test_a_recognizer_that_stops_when_the_client_leaves_reports_no_failure(self):
        entered = threading.Event()

        def recognize(samples, left):
            if entered.is_set():
                return "next", "en"
            entered.set()
            if not left.wait(5):
                raise AssertionError("the recognizer was not told that the client left")
            raise voice.Abandoned

        app = voice._private_transcription_app(self.key, recognize)
        body = (b'--x\r\nContent-Disposition: form-data; name="file"; filename="a.wav"\r\n\r\n'
                + self.recording() + b"\r\n--x--\r\n")

        async def leave():
            incoming, outgoing = asyncio.Queue(), asyncio.Queue()
            incoming.put_nowait({"type": "http.request", "body": body})
            scope = {"type": "http", "method": "POST", "path": "/v1/audio/transcriptions", "query_string": b"",
                     "headers": [(b"boubou-runner-key", self.key),
                                 (b"content-type", b"multipart/form-data; boundary=x")],
                     "asgi": {"spec_version": "2.3"}}
            answer = asyncio.create_task(app(scope, incoming.get, outgoing.put))
            self.assertTrue(await asyncio.to_thread(entered.wait, 5))
            incoming.put_nowait({"type": "http.disconnect"})
            await asyncio.wait_for(answer, 10)
            return (await outgoing.get())["status"]

        self.assertEqual(asyncio.run(leave()), 400)
        with TestClient(app, headers={"boubou-runner-key": self.key.decode()}) as client:
            self.assertEqual(client.get("/private/idle").status_code, 204)
            result = client.post("/v1/audio/transcriptions", files={"file": ("a.wav", self.recording())})
            self.assertEqual(result.json(), {"text": "next"})

    def test_abandoned_request_waiting_for_recognizer_does_not_start(self):
        entered, release, decoded = threading.Event(), threading.Event(), threading.Event()
        abandoned = threading.Event()
        original = voice._transcription_decoder
        captured = {}

        def decoder(*args):
            decode = original(*args)

            def tracked(recording, left):
                samples = decode(recording, left)
                if left is abandoned:
                    decoded.set()
                return samples
            return tracked

        def register(app, transcribe, **kwargs):
            captured["transcribe"] = transcribe

        def recognize(samples, left):
            entered.set()
            if not release.wait(5):
                raise AssertionError("recognizer was not released")
            return "ok", "en"

        with patch.object(voice, "_transcription_decoder", side_effect=decoder), \
             patch.object(voice, "register_transcriptions", side_effect=register):
            voice._private_transcription_app(self.key, recognize)
        transcribe = captured["transcribe"]

        with ThreadPoolExecutor(max_workers=2) as pool:
            first = pool.submit(transcribe, io.BytesIO(self.recording()), "json", threading.Event())
            try:
                self.assertTrue(entered.wait(5))
                second = pool.submit(transcribe, io.BytesIO(self.recording()), "json", abandoned)
                self.assertTrue(decoded.wait(5))
                abandoned.set()
            finally:
                release.set()
            self.assertEqual(first.result(timeout=5), {"text": "ok"})
            with self.assertRaises(voice.Abandoned):
                second.result(timeout=5)


class FullServiceTranscription(unittest.TestCase):
    @contextmanager
    def service(self, *, match=True, whisper=True, recognizer=None, platform="linux"):
        import numpy as np

        from speech_to_speech.api.openai_realtime import server
        from speech_to_speech.pipeline.messages import Transcription, TranscriptionFailure
        from speech_to_speech.STT.base_stt_handler import BaseSTTHandler

        class Processor:
            def batch_decode(self, ids, **kwargs):
                return [" marker "]

        class WhisperSTTHandler(BaseSTTHandler):
            def __init__(self):
                self.model = types.SimpleNamespace(
                    name_or_path="tiny" if match else "other",
                    config=types.SimpleNamespace(max_target_positions=448),
                    generation_config=types.SimpleNamespace(eos_token_id=99))
                self.processor = Processor()
                self.gen_kwargs = {"max_new_tokens": 128, "language": "en"}
                self.start_language = self.last_language = "en"
                self.calls, self.outcomes = [], []

            def process(self, item):
                self.calls.append((item.audio.copy(), dict(self.gen_kwargs)))
                outcome = self.outcomes.pop(0) if self.outcomes else "ok"
                if isinstance(outcome, tuple):
                    entered, release = outcome
                    entered.set()
                    if not release.wait(5):
                        raise RuntimeError("test timed out")
                    outcome = "ok"
                if outcome == "raise":
                    raise RuntimeError("private diagnostic")
                if outcome == "failure":
                    yield TranscriptionFailure(message="private diagnostic")
                    return
                if outcome == "missing":
                    return
                if outcome == "log":
                    logging.getLogger(type(self).__module__).error("private diagnostic")
                    yield Transcription(text=" ", language_code="en-auto")
                    return
                if outcome == "other_log":
                    thread = threading.Thread(target=logging.getLogger(type(self).__module__).error,
                                              args=("other thread",))
                    thread.start()
                    thread.join()
                ids = np.array([[1] * 130 + ([99] if outcome != "eos" else [98])])
                text = self.processor.batch_decode(ids)[0]
                if outcome in ("first", "middle", "last"):
                    text = f" {outcome} repeat "
                yield Transcription(text=text, language_code="en-auto")

        class OtherHandler(BaseSTTHandler):
            def __init__(self):
                self.calls = []

            def process(self, item):
                self.calls.append((item.audio.copy(), {}))
                yield Transcription(text=" other ", language_code="en-auto")

        class Qwen3TTSHandler:
            pass

        whisper_module = types.ModuleType("speech_to_speech.STT.whisper_stt_handler")
        whisper_module.WhisperSTTHandler = WhisperSTTHandler
        tts_module = types.ModuleType("speech_to_speech.TTS.qwen3_tts_handler")
        tts_module.Qwen3TTSHandler = Qwen3TTSHandler
        modules = {"speech_to_speech.STT.whisper_stt_handler": whisper_module,
                   "speech_to_speech.TTS.qwen3_tts_handler": tts_module}
        ears = recognizer if recognizer is not None else WhisperSTTHandler() if whisper else OtherHandler()
        output = object()
        mouth = types.SimpleNamespace(queue_out=output, process=lambda item: iter(()))
        unit = types.SimpleNamespace(handlers=[ears, mouth], output_queue=output, session=None)
        with patch.dict(sys.modules, modules), patch.object(server, "create_app", lambda **kwargs: FastAPI()), \
                patch.object(voice, "sys", Mock(wraps=sys, platform=platform)):
            voice.read_aloud(whisper_model="tiny")
            app = server.create_app(pool=[unit], stop_event=threading.Event())
            with TestClient(app) as client:
                yield client, ears

    @contextmanager
    def parakeet(self):
        from queue import Queue
        from importlib import import_module

        sdk = import_module("speech_to_speech.STT.parakeet_tdt_handler")

        class Model:
            sp = types.SimpleNamespace(IdToPiece=lambda piece: piece,
                                       DecodeIds=lambda pieces: "".join(pieces).replace("\u2581", " "))

            def __init__(self):
                self.calls, self.outcomes = [], []

            def tokens(self, audio):
                """An outcome is a text, or words with the seconds where each starts and ends."""
                heard = self.transcribe(audio)
                if isinstance(heard, str):
                    heard = [(word, 0, 0) for word in heard.split()]
                return [("\u2581" + word, round(start / 0.08), round(end / 0.08)) for word, start, end in heard]

            def transcribe_audio(self, audio, return_timestamps):
                tokens = self.tokens(audio)
                # As on CUDA. On a CPU there are two values.
                return [piece for piece, _, _ in tokens], [(start, end) for _, start, end in tokens], 0

            def chunk(self, audio, verbose):
                tokens = [types.SimpleNamespace(text=piece.replace("\u2581", " "), start=start * 0.08, end=end * 0.08)
                          for piece, start, end in self.tokens(audio)]
                return types.SimpleNamespace(text="".join(token.text for token in tokens),
                                             sentences=[types.SimpleNamespace(tokens=tokens)] if tokens else [])

            def transcribe(self, audio):
                self.calls.append(audio.copy())
                outcome = self.outcomes.pop(0) if self.outcomes else "marker"
                if callable(outcome):
                    outcome = outcome()
                if isinstance(outcome, BaseException):
                    raise outcome
                return outcome

        model = Model()

        def setup(handler, name):
            handler.backend = "nano_parakeet"
            handler.model = model

        with patch.object(sdk, "warm_language_detector"), patch.object(
                sdk.ParakeetTDTSTTHandler, "_setup_nano_parakeet", setup):
            ears = sdk.ParakeetTDTSTTHandler(
                threading.Event(), Queue(), Queue(),
                setup_kwargs={"device": "cpu", "enable_live_transcription": True})
        model.calls.clear()
        ears._detect_language_from_text = Mock(return_value="en")
        # The recognizer leaves out no speech unless a test says so.
        # SciPy looks for the class.
        torch = types.SimpleNamespace(from_numpy=lambda samples: samples, Tensor=type("Tensor", (), {}))
        with patch.object(voice, "speech_finder", return_value=lambda samples: []) as finder, \
                patch.dict(sys.modules, {"torch": torch}):
            model.finder = finder
            yield ears, model

    @staticmethod
    @contextmanager
    def mlx(ears):
        mlx = types.ModuleType("mlx")
        mlx.core = Mock(array=lambda samples, dtype: samples)
        ears.backend, ears.model_name = "mlx", "/models/parakeet-tdt-0.6b-v3"
        ears.model.decode_chunk = ears.model.chunk
        with patch.dict(sys.modules, {"mlx": mlx, "mlx.core": mlx.core}):
            yield mlx

    @staticmethod
    def post(client, samples, fmt="json", rate=16000):
        import soundfile
        data = io.BytesIO()
        soundfile.write(data, samples, rate, format="WAV", subtype="PCM_16")
        return client.post("/v1/audio/transcriptions", files={"file": ("sample.wav", data.getvalue())},
                           data={"response_format": fmt})

    def test_parakeet_threshold_coverage_and_quiet_repetitions(self):
        import numpy as np

        with self.parakeet() as (ears, model), self.service(recognizer=ears) as (client, _):
            streaming = ears.streaming_handler
            streaming.fixed_sentences = ["live words"]
            streaming.fixed_end_time = 1.25
            streaming.last_transcribed_length = 12345
            for size in (479999, 480000, 480001, 1280001):
                model.calls.clear()
                samples = ((np.arange(size, dtype=np.int32) % 30001 + 1) / 32768).astype(np.float32)
                samples[-1] = 0.25
                response = self.post(client, samples, "verbose_json")
                self.assertEqual(response.status_code, 200, response.text)
                self.assertEqual(response.json()["text"], " ".join(["marker"] * len(model.calls)))
                self.assertEqual(response.json()["duration"], round(size / 16000, 3))
                self.assertEqual(len(model.calls) == 1, size <= 480000)
                self.assertTrue(all(len(call) <= 480000 for call in model.calls))
                np.testing.assert_array_equal(np.concatenate(model.calls), samples)
            model.calls.clear()
            samples = np.full(50 * 16000, 0.125, np.float32)
            samples[22 * 16000:22 * 16000 + 4800] = 0
            result = self.post(client, samples, "verbose_json")
            self.assertEqual(result.json()["text"], "marker marker")
            self.assertLess(abs(len(model.calls[0]) - (22 * 16000 + 2400)), 4800)
            self.assertIs(ears.streaming_handler, streaming)
            self.assertEqual(streaming.fixed_sentences, ["live words"])
            self.assertEqual(streaming.fixed_end_time, 1.25)
            self.assertEqual(streaming.last_transcribed_length, 12345)
            self.assertTrue(ears.enable_live_transcription)
            self.assertFalse(ears.processing_final)
            self.assertIsNone(ears.last_language)
            from speech_to_speech.pipeline.messages import VADAudio
            model.calls.clear()
            list(ears.process(VADAudio(audio=samples, mode="final")))
            self.assertEqual(len(model.calls), 1)
            self.assertEqual(len(model.calls[0]), len(samples))
            self.assertTrue(ears.enable_live_transcription)

    def test_parakeet_sparse_silence_and_limit(self):
        import numpy as np

        with self.parakeet() as (ears, model), self.service(recognizer=ears) as (client, _):
            samples = np.zeros(600 * 16000, np.float32)
            for index, start in enumerate((0, 300, 594), 1):
                samples[start * 16000:(start + 6) * 16000] = index / 8
            def marker():
                value = float(model.calls[-1].max())
                return {0.125: "first", 0.25: "middle", 0.375: "last"}[value]

            model.outcomes[:] = [marker] * 3
            result = self.post(client, samples, "verbose_json")
            self.assertEqual(result.json(), {"task": "transcribe", "language": "en", "duration": 600.0,
                                             "text": "first middle last"})
            model.calls.clear()
            control = np.concatenate([np.full(6 * 16000, i / 8, np.float32) for i in (1, 2, 3)])
            model.outcomes[:] = ["control"]
            self.assertEqual(self.post(client, control, "verbose_json").json(),
                             {"task": "transcribe", "language": "en", "duration": 18.0, "text": "control"})
            model.calls.clear()
            self.assertEqual(self.post(client, np.zeros_like(samples)).json(), {"text": ""})
            self.assertFalse(model.calls)
            response = self.post(client, np.zeros(9600001, np.float32))
            self.assertEqual((response.status_code, response.json()["error"]["code"]), (413, "audio_too_long"))
            self.assertEqual(self.post(client, np.full(1600, 0.125, np.float32)).json(), {"text": "marker"})

    def test_parakeet_overrides_remain_single_call(self):
        import numpy as np

        for field, value in (("backend", "mlx"), ("model_name", "other")):
            with self.parakeet() as (ears, model):
                setattr(ears, field, value)
                if field == "backend":
                    ears._process_mlx_final = lambda audio: model.transcribe(audio)
                with self.service(recognizer=ears) as (client, _):
                    response = self.post(client, np.full(42 * 16000, 0.125, np.float32))
                    self.assertEqual(response.status_code, 200, response.text)
                    self.assertEqual(len(model.calls), 1)

    def test_parakeet_mac_cuts_long_recordings_and_releases_buffers(self):
        import numpy as np

        samples = np.full(50 * 16000, 0.125, np.float32)
        with self.parakeet() as (ears, model), self.mlx(ears) as mlx:
            ears.streaming_handler.fixed_sentences = ["live words"]
            with self.service(recognizer=ears, platform="darwin") as (client, _):
                response = self.post(client, samples)
                self.assertEqual(response.json(), {"text": "marker marker"})
            np.testing.assert_array_equal(np.concatenate(model.calls), samples)
            self.assertEqual(mlx.core.clear_cache.call_count, 2)
            self.assertEqual(ears.streaming_handler.fixed_sentences, ["live words"])

    # Five sentences of a 30-second part, each spoken for 1.5 seconds. The recognizer passed over the fourth.
    SPOKEN = [(1, 2.5), (6, 7.5), (11, 12.5), (17, 18.5), (24, 25.5)]
    HEARD = [("One", 1, 1.5), ("begins.", 1.6, 2.4), ("Two", 6, 6.5), ("goes.", 6.6, 7.4),
             ("Three", 11, 11.5), ("stays.", 11.6, 12.4), ("Five", 24, 24.5), ("ends.", 24.6, 25.4)]

    @staticmethod
    def part(spoken, seconds=30):
        """A recording with a level for each sentence, over noise, and what finds those levels."""
        import numpy as np

        samples = np.full(round(seconds * 16000), 1 / 64, np.float32)
        for index, (start, end) in enumerate(spoken, 2):
            samples[round(start * 16000):round(end * 16000)] = index / 16

        def find(audio):
            loud = np.flatnonzero(np.diff(np.concatenate([[False], audio > 0.1, [False]]).astype(int)))
            return [(int(start), int(end)) for start, end in loud.reshape(-1, 2)]

        return samples, find

    def test_parakeet_reads_a_skipped_sentence_again(self):
        import numpy as np

        samples, find = self.part(self.SPOKEN)
        for platform in ("linux", "darwin"):
            with self.subTest(platform=platform), self.parakeet() as (ears, model), \
                    (self.mlx(ears) if platform == "darwin" else nullcontext()) as mlx:
                model.finder.return_value = find
                with self.service(recognizer=ears, platform=platform) as (client, _):
                    model.outcomes[:] = [self.HEARD, "Four is back."]
                    ears._detect_language_from_text.side_effect = ["en", "nl"]
                    self.assertEqual(self.post(client, samples, "verbose_json").json(), {
                        "task": "transcribe", "language": "en", "duration": 30.0,
                        "text": "One begins. Two goes. Three stays. Four is back. Five ends."})
                    whole, again = model.calls
                    np.testing.assert_array_equal(whole, samples)
                    # The sentence with a quarter of a second on each side.
                    np.testing.assert_array_equal(again, samples[round(16.75 * 16000):round(18.75 * 16000)])
                    if mlx:
                        self.assertEqual(mlx.core.clear_cache.call_count, 2)
                    # A text of its own gives an otherwise empty part its language.
                    model.outcomes[:] = ["", "Alone."]
                    ears._detect_language_from_text.side_effect = ["fr"]
                    alone, _ = self.part([(3, 4.5)], 8)
                    result = self.post(client, alone, "verbose_json").json()
                    self.assertEqual((result["text"], result["language"]), ("Alone.", "fr"))

    def test_parakeet_reads_nothing_again_without_skipped_speech(self):
        dense = [(f"word{index}", index * 0.4, index * 0.4 + 0.3) for index in range(75)]
        unfinished = [("Three", 11, 11.5), ("stays", 11.6, 12.4)]
        cases = {
            "every sentence heard": (self.SPOKEN, [*self.HEARD[:6], ("Four.", 17, 18), *self.HEARD[6:]]),
            "no pause to look at": (self.SPOKEN, dense),
            "a hesitation within a sentence": (self.SPOKEN, [*self.HEARD[:4], *unfinished, *self.HEARD[6:]]),
            "a short sound": ([(1, 2.5), (6, 7.5), (11, 12.5), (17, 17.6), (24, 25.5)], self.HEARD),
            "noise without speech": (self.SPOKEN[:3] + self.SPOKEN[4:], self.HEARD),
            "the end of a word": ([(1, 2.5), (6, 7.5), (11, 14), (24, 25.5)], self.HEARD),
        }
        for name, (spoken, heard) in cases.items():
            samples, find = self.part(spoken)
            finder = Mock(side_effect=find)
            with self.subTest(name), self.parakeet() as (ears, model):
                model.finder.return_value = finder
                with self.service(recognizer=ears) as (client, _):
                    model.outcomes[:] = [heard]
                    self.assertEqual(self.post(client, samples).json(), {"text": " ".join(word[0] for word in heard)})
                    self.assertEqual(len(model.calls), 1)
                    self.assertEqual(finder.called, name != "no pause to look at")

    def test_parakeet_words_have_the_times_of_their_letters(self):
        import numpy as np

        # The full stop comes a second late.
        tokens = [("\u2581Lu", 1, 2), ("cy", 3, 3), (".", 15, 16), ("\u2581reads", 20, 22)]
        with self.parakeet() as (_, model):
            model.tokens = lambda audio: tokens
            expected = "Lucy. reads", [["Lucy.", 1280, 3840], ["reads", 25600, 28160]]
            self.assertEqual(voice.read_parakeet(model, np.zeros(16000, np.float32)), expected)
            # Text that these words do not spell stays as it is.
            find = Mock(return_value=[(6400, 24000)])
            self.assertEqual(voice.add_skipped_speech(np.ones(32000), "Lucy  reads", expected[1], find, None),
                             "Lucy  reads")
            find.assert_not_called()

    def test_speech_finder_loads_its_own_packaged_detector_at_the_first_use(self):
        import numpy as np

        model = object()
        timestamps = Mock(return_value=[{"start": 512, "end": 1024}])
        threads = [2]

        def load(*args, **options):
            # Silero does this when it is imported.
            threads[0] = 1
            return model, (timestamps, None)

        torch = types.SimpleNamespace(from_numpy=lambda samples: samples, Tensor=type("Tensor", (), {}),
                                      hub=Mock(load=Mock(side_effect=load)), get_num_threads=lambda: threads[0],
                                      set_num_threads=lambda count: threads.__setitem__(0, count))
        with patch.dict(sys.modules, {"torch": torch}):
            find = voice.speech_finder()
            torch.hub.load.assert_not_called()
            for _ in range(2):
                self.assertEqual(find(np.zeros(1600, np.float32)), [(512, 1024)])
                self.assertEqual(threads, [2])
            torch.hub.load.assert_called_once_with(str(voice.RUNNER / "silero"), "silero_vad", source="local")
            self.assertIs(timestamps.call_args.args[1], model)

    def test_parakeet_rereads_are_bounded_and_ignore_empty_ones(self):
        import numpy as np

        # Two sentences less than a second apart are one stretch. Of the ten that remain, eight are read.
        spoken = [(0.5, 1.5), (1.8, 2.8), *((start, start + 1) for start in np.arange(5, 30, 2.5))]
        samples, find = self.part(spoken)
        with self.parakeet() as (ears, model):
            model.finder.return_value = find
            with self.service(recognizer=ears) as (client, _):
                model.outcomes[:] = ["", "a", ".", "", "b", "c", "d", "e", "f"]
                self.assertEqual(self.post(client, samples).json(), {"text": "a b c d e f"})
                self.assertEqual(len(model.calls), 9)
                self.assertEqual(len(model.calls[1]), round(2.8 * 16000))
                self.assertLess(sum(map(len, model.calls[1:])), len(samples))

    def test_parakeet_failed_reread_is_atomic_and_departure_stops_rereads(self):
        import soundfile

        samples, find = self.part(self.SPOKEN)
        with self.parakeet() as (ears, model):
            model.finder.return_value = find
            with self.service(recognizer=ears) as (client, _), patch.object(voice, "IDLE_PATIENCE", 0):
                model.outcomes[:] = [self.HEARD, RuntimeError("private diagnostic")]
                result = self.post(client, samples)
                self.assertEqual((result.status_code, result.json()["error"]["code"]), (500, "inference_failed"))
                self.assertNotIn("begins", result.text)
                self.assertNotIn("private", result.text)
                model.calls.clear()
                entered, release = threading.Event(), threading.Event()

                def blocked():
                    entered.set()
                    if not release.wait(5):
                        raise RuntimeError("test timed out")
                    return "abandoned"

                # All five sentences are to be read again. The client leaves during the first.
                model.outcomes[:] = ["", blocked]
                audio = io.BytesIO()
                soundfile.write(audio, samples, 16000, format="WAV", subtype="PCM_16")
                body = (b'--boundary\r\nContent-Disposition: form-data; name="file"; filename="a.wav"\r\n'
                        b'Content-Type: audio/wav\r\n\r\n' + audio.getvalue() + b'\r\n--boundary--\r\n')
                self.assert_abandoned(client, body, entered, release)
                self.assertEqual(len(model.calls), 2)

    def test_parakeet_language_and_empty_results(self):
        import numpy as np

        samples = np.full(50 * 16000, 0.125, np.float32)
        with self.parakeet() as (ears, model), self.service(recognizer=ears) as (client, _):
            for codes, texts, expected in (
                (["en", "en"], ["first", "last"], "en"),
                (["en", "fr"], ["first", "last"], ""),
                (["en", None], ["first", "last"], ""),
                (["en"], ["first", ""], "en"),
                (["en", RuntimeError("private diagnostic")], ["first", "last"], ""),
            ):
                model.outcomes[:] = texts
                ears._detect_language_from_text.side_effect = codes
                result = self.post(client, samples, "verbose_json")
                self.assertEqual(result.status_code, 200, result.text)
                self.assertEqual(result.json()["language"], expected)
                self.assertEqual(result.json()["text"], " ".join(filter(None, texts)))
            ears._detect_language_from_text.side_effect = None

            def other_thread_error():
                thread = threading.Thread(target=logging.getLogger(type(ears).__module__).error,
                                          args=("other thread",))
                thread.start()
                thread.join()
                return ""

            model.outcomes[:] = [other_thread_error]
            self.assertEqual(self.post(client, samples[:1600]).json(), {"text": ""})
            self.assertIsNone(ears.last_language)

    def test_parakeet_late_failure_is_atomic_and_recovers(self):
        import numpy as np
        from speech_to_speech.pipeline.messages import Transcription, TranscriptionFailure

        samples = np.full(60 * 16000, 0.125, np.float32)
        with self.parakeet() as (ears, model), self.service(recognizer=ears) as (client, _):
            handler = type(ears)
            process = handler.process
            for failure in ("sdk", "raise", "failure", "failure_with_text", "missing"):
                model.calls.clear()
                model.outcomes[:] = ["first", RuntimeError("private diagnostic")] if failure == "sdk" else ["first"]
                calls = []

                def scripted(reader, item):
                    calls.append(1)
                    if len(calls) == 2 and failure != "sdk":
                        if failure == "raise":
                            raise RuntimeError("private diagnostic")
                        if failure == "failure_with_text":
                            yield Transcription(text="partial", language_code="en")
                        if failure in ("failure", "failure_with_text"):
                            yield TranscriptionFailure(message="private diagnostic")
                        return
                    yield from process(reader, item)

                with patch.object(handler, "process", scripted):
                    result = self.post(client, samples)
                self.assertEqual(result.status_code, 500)
                self.assertEqual(result.json()["error"]["code"], "inference_failed")
                self.assertNotIn("first", result.text)
                self.assertNotIn("partial", result.text)
                self.assertNotIn("private", result.text)
                self.assertEqual(len(calls), 2)
                model.outcomes.clear()
                self.assertEqual(self.post(client, samples[:1600]).json(), {"text": "marker"})

    def assert_abandoned(self, client, body, entered, release):
        async def exercise():
            incoming, outgoing = asyncio.Queue(), asyncio.Queue()
            scope = {"type": "http", "method": "POST", "path": "/v1/audio/transcriptions",
                     "query_string": b"", "headers": [(b"content-type", b"multipart/form-data; boundary=boundary")],
                     "asgi": {"spec_version": "2.3"}}
            incoming.put_nowait({"type": "http.request", "body": body})
            task = asyncio.create_task(client.app(scope, incoming.get, outgoing.put))
            try:
                self.assertTrue(await asyncio.to_thread(entered.wait, 5))
                incoming.put_nowait({"type": "http.disconnect"})
                self.assertEqual((await asyncio.to_thread(client.get, "/private/idle")).status_code, 503)
            finally:
                release.set()
            await asyncio.wait_for(task, 5)
            self.assertEqual((await outgoing.get())["status"], 400)
            self.assertEqual((await asyncio.to_thread(client.get, "/private/idle")).status_code, 204)

        asyncio.run(exercise())

    def test_parakeet_departure_keeps_owner_and_skips_remaining_windows(self):
        import numpy as np
        import soundfile

        with self.parakeet() as (ears, model), self.service(recognizer=ears) as (client, _), \
                patch.object(voice, "IDLE_PATIENCE", 0):
            entered, release = threading.Event(), threading.Event()

            def blocked():
                entered.set()
                if not release.wait(5):
                    raise RuntimeError("test timed out")
                return "abandoned"

            model.outcomes[:] = ["first", blocked]
            audio = io.BytesIO()
            soundfile.write(audio, np.full(100 * 16000, 0.125, np.float32), 16000,
                            format="WAV", subtype="PCM_16")
            body = (b'--boundary\r\nContent-Disposition: form-data; name="file"; filename="a.wav"\r\n'
                    b'Content-Type: audio/wav\r\n\r\n' + audio.getvalue() + b'\r\n--boundary--\r\n')

            self.assert_abandoned(client, body, entered, release)
            self.assertEqual(len(model.calls), 2)
            self.assertEqual(self.post(client, np.full(1600, 0.125, np.float32)).json(), {"text": "marker"})

    def test_windows_formats_silence_and_limits(self):
        import numpy as np

        with self.service() as (client, ears):
            original = ears.processor
            for size in (30 * 16000 - 1, 30 * 16000, 30 * 16000 + 1, 36 * 16000,
                         42 * 16000, 60 * 16000 + 160, 600 * 16000):
                ears.calls.clear()
                samples = np.full(size, 0.125, dtype=np.float32)
                response = self.post(client, samples, "verbose_json")
                self.assertEqual(response.status_code, 200, response.text)
                self.assertEqual(response.json()["duration"], round(size / 16000, 3))
                self.assertEqual(response.json()["language"], "")
                self.assertEqual(response.json()["text"], " ".join(["marker"] * len(ears.calls)))
                self.assertTrue(np.array_equal(np.concatenate([c[0] for c in ears.calls]), samples))
                self.assertTrue(all(len(c[0]) <= (30 if size <= 30 * 16000 else 25) * 16000
                                    and c[1]["max_new_tokens"] == 444
                                    and c[1]["force_unique_generate_call"] for c in ears.calls))
                if size <= 30 * 16000:
                    self.assertEqual(len(ears.calls), 1)
            self.assertEqual(ears.gen_kwargs["max_new_tokens"], 128)
            self.assertIs(ears.processor, original)
            list(ears.process(types.SimpleNamespace(audio=np.ones(10), mode="final")))
            self.assertEqual(ears.calls[-1][1], {"max_new_tokens": 128, "language": "en"})
            ears.calls.clear()
            samples = np.zeros(36 * 16000, np.float32)
            samples[30 * 16000:] = 1 / 32768
            response = self.post(client, samples, "text")
            self.assertEqual(response.text, "marker")
            self.assertTrue(all(np.any(call[0]) for call in ears.calls))
            ears.calls.clear()
            for rate in (2000, 16000):
                response = self.post(client, np.zeros(600 * rate + 1, np.float32), rate=rate)
                self.assertEqual((response.status_code, response.json()["error"]["code"]), (413, "audio_too_long"))
                self.assertFalse(ears.calls)

    def test_sparse_markers_and_resampling(self):
        import numpy as np

        with self.service() as (client, ears):
            samples = np.zeros(600 * 16000, np.float32)
            for start in (0, 300, 594):
                samples[start * 16000:(start + 6) * 16000] = 1 / 32768
            ears.outcomes[:] = ["first", "middle", "last"]
            result = self.post(client, samples, "verbose_json")
            self.assertEqual(result.json(), {"task": "transcribe", "language": "", "duration": 600.0,
                                             "text": "first repeat middle repeat last repeat"})
            self.assertEqual(len(ears.calls), 3)
            ears.calls.clear()
            stereo = np.full((42 * 8000, 2), 0.125, np.float32)
            result = self.post(client, stereo, rate=8000)
            self.assertEqual(result.json(), {"text": " ".join("marker" for _ in ears.calls)})
            joined = np.concatenate([call[0] for call in ears.calls])
            self.assertEqual(len(joined), 42 * 16000)
            self.assertTrue(np.allclose(joined[1000:-1000], 0.125, atol=1e-4))

    def test_late_failures_are_atomic_and_next_file_succeeds(self):
        import numpy as np

        with self.service() as (client, ears):
            samples = np.full(36 * 16000, 0.125, np.float32)
            for failure in ("raise", "failure", "missing", "log", "eos"):
                ears.calls.clear()
                ears.outcomes[:] = ["ok", failure]
                result = self.post(client, samples)
                self.assertEqual(result.status_code, 500)
                self.assertEqual(result.json()["error"]["code"], "inference_failed")
                self.assertNotIn("marker", result.text)
                self.assertNotIn("private", result.text)
                self.assertEqual(len(ears.calls), 2)
                ears.outcomes[:] = ["other_log"]
                self.assertEqual(self.post(client, samples[:1600]).json(), {"text": "marker"})
            ears.outcomes[:] = ["first", "middle"]
            response = self.post(client, samples, "text")
            self.assertEqual(response.text, "first repeat middle repeat")

    def test_departure_during_a_window_keeps_ownership_until_return(self):
        import numpy as np
        import soundfile

        with self.service() as (client, ears), patch.object(voice, "IDLE_PATIENCE", 0):
            entered, release = threading.Event(), threading.Event()
            ears.outcomes[:] = ["ok", (entered, release)]
            audio = io.BytesIO()
            soundfile.write(audio, np.full(60 * 16000, 0.125, np.float32), 16000,
                            format="WAV", subtype="PCM_16")
            body = (b'--boundary\r\nContent-Disposition: form-data; name="file"; filename="a.wav"\r\n'
                    b'Content-Type: audio/wav\r\n\r\n' + audio.getvalue() + b'\r\n--boundary--\r\n')

            self.assert_abandoned(client, body, entered, release)
            self.assertEqual(len(ears.calls), 2)
            self.assertEqual(self.post(client, np.full(1600, 0.125, np.float32)).json(), {"text": "marker"})

    def test_other_handlers_and_overridden_models_remain_single_call(self):
        import numpy as np

        for match, whisper in ((False, True), (True, False)):
            with self.service(match=match, whisper=whisper) as (client, ears):
                response = self.post(client, np.full(42 * 16000, 0.125, np.float32))
                self.assertEqual(response.status_code, 200)
                self.assertEqual(len(ears.calls), 1)
                self.assertEqual(len(ears.calls[0][0]), 42 * 16000)
                if whisper:
                    self.assertEqual(ears.calls[0][1]["max_new_tokens"], 128)


if __name__ == "__main__":
    unittest.main()
